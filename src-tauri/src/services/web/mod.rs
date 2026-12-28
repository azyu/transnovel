mod api;
mod events;
#[cfg(test)]
mod tests;

use super::translation_control::TranslationGate;
use axum::{
    body::Bytes,
    extract::Request,
    http::{header, HeaderValue, StatusCode, Uri},
    middleware::{self, Next},
    response::{IntoResponse, Response},
    routing::{get, post},
    Router,
};
use serde::Serialize;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use subtle::ConstantTimeEq;
use tauri::{AppHandle, Manager};
use tokio::{net::TcpListener, sync::Mutex, task::JoinHandle};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

#[derive(Clone, Serialize)]
pub struct ServerInfo {
    bind: IpAddr,
    listen: u16,
    code: String,
}

struct Running {
    info: ServerInfo,
    shutdown: CancellationToken,
    task: JoinHandle<()>,
}

#[derive(Default)]
pub struct WebServer(Mutex<Option<Running>>);

pub fn address(bind: &str, listen: u16) -> Result<SocketAddr, String> {
    if listen == 0 {
        return Err("포트는 1부터 65535까지 지정하세요.".into());
    }
    let ip = bind.parse().map_err(|_| "바인딩할 IP 주소를 확인하세요.")?;
    Ok(SocketAddr::new(ip, listen))
}

fn parse_args(args: impl IntoIterator<Item = String>) -> Result<Option<SocketAddr>, String> {
    let mut args = args.into_iter().peekable();
    let mut bind = None;
    let mut listen = None;
    while let Some(arg) = args.next() {
        let (key, value) = arg
            .split_once('=')
            .map_or((arg.as_str(), None), |(k, v)| (k, Some(v)));
        match key {
            "--" => break,
            "--listen" if listen.is_none() => {
                let port = value
                    .map(String::from)
                    .or_else(|| args.next_if(|s| !s.starts_with("--")));
                listen = Some(
                    port.as_deref()
                        .unwrap_or("8787")
                        .parse::<u16>()
                        .map_err(|_| "--listen 포트는 1부터 65535까지 지정하세요.")?,
                );
            }
            "--bind" if bind.is_none() => {
                bind = Some(
                    value
                        .map(String::from)
                        .or_else(|| args.next())
                        .ok_or("--bind 뒤에 IP 주소를 지정하세요.")?,
                );
            }
            "--listen" | "--bind" => return Err("웹 서버 옵션을 중복 지정했습니다.".into()),
            _ => {}
        }
    }
    match (listen, bind) {
        (None, None) => Ok(None),
        (None, Some(_)) => Err("--bind 옵션에는 --listen 옵션이 필요합니다.".into()),
        (Some(port), ip) => address(ip.as_deref().unwrap_or("127.0.0.1"), port).map(Some),
    }
}

pub async fn start_from_args(app: &AppHandle) -> Result<(), String> {
    let args = std::env::args_os()
        .skip(1)
        .map(|arg| arg.to_string_lossy().into_owned());
    if let Some(addr) = parse_args(args)? {
        app.state::<WebServer>().start(app, addr).await?;
    }
    Ok(())
}

impl WebServer {
    pub async fn status(&self) -> Option<ServerInfo> {
        self.0
            .lock()
            .await
            .as_ref()
            .filter(|server| !server.task.is_finished())
            .map(|server| server.info.clone())
    }

    pub async fn start<R: tauri::Runtime>(
        &self,
        app: &AppHandle<R>,
        addr: SocketAddr,
    ) -> Result<ServerInfo, String> {
        crate::db::get_pool()?;
        let ui = Self::browser_ui(app)?;
        self.listen(addr, ui, app.state::<TranslationGate>().inner().clone())
            .await
    }

    fn browser_ui<R: tauri::Runtime>(app: &AppHandle<R>) -> Result<Router, String> {
        let assets = Arc::new(app.asset_resolver());
        let index = assets
            .get_for_scheme("index.html".into(), false)
            .ok_or("웹 화면을 찾을 수 없습니다. pnpm build를 실행하세요.")?;
        let index = Bytes::from(index.bytes);
        let ui = Router::new()
            .route(
                "/",
                get(move || async move {
                    ([(header::CONTENT_TYPE, "text/html; charset=utf-8")], index)
                }),
            )
            .fallback(get(move |uri: Uri| async move {
                let Some(path) = asset_path(uri.path()) else {
                    return StatusCode::NOT_FOUND.into_response();
                };
                // Tauri substitutes index.html for missing embedded assets, even for JS paths.
                if !tauri::is_dev() && !assets.iter().any(|(key, _)| key == uri.path()) {
                    return StatusCode::NOT_FOUND.into_response();
                }
                match assets.get_for_scheme(path.into(), false) {
                    Some(asset) => {
                        ([(header::CONTENT_TYPE, asset.mime_type)], asset.bytes).into_response()
                    }
                    None => StatusCode::NOT_FOUND.into_response(),
                }
            }));
        Ok(ui)
    }

    async fn listen(
        &self,
        addr: SocketAddr,
        ui: Router,
        gate: TranslationGate,
    ) -> Result<ServerInfo, String> {
        let mut running = self.0.lock().await;
        if running
            .as_ref()
            .is_some_and(|server| !server.task.is_finished())
        {
            return Err("이미 웹 서버가 실행 중입니다.".into());
        }
        let listener = TcpListener::bind(addr)
            .await
            .map_err(|e| format!("{addr}에서 웹 서버를 시작할 수 없습니다. {e}"))?;
        let info = ServerInfo {
            bind: addr.ip(),
            listen: listener.local_addr().map_err(|e| e.to_string())?.port(),
            code: Uuid::new_v4().simple().to_string(),
        };
        let shutdown = CancellationToken::new();
        let auth: Arc<str> = format!("Bearer {}", info.code).into();
        let state = api::WebState {
            gate,
            shutdown: shutdown.clone(),
        };
        let router = ui
            .route(
                "/api",
                post(api::invoke)
                    .layer(middleware::from_fn(move |request: Request, next: Next| {
                        let auth = auth.clone();
                        async move {
                            let headers = request.headers();
                            if !headers
                                .get(header::AUTHORIZATION)
                                .is_some_and(|h| bool::from(h.as_bytes().ct_eq(auth.as_bytes())))
                            {
                                return StatusCode::UNAUTHORIZED.into_response();
                            }
                            if headers
                                .get("sec-fetch-site")
                                .is_some_and(|h| h != "same-origin")
                            {
                                return StatusCode::FORBIDDEN.into_response();
                            }
                            next.run(request).await
                        }
                    }))
                    .with_state(state),
            )
            .layer(middleware::from_fn(security_headers));
        let signal = shutdown.clone().cancelled_owned();
        let task = tokio::spawn(async move {
            if let Err(error) = axum::serve(listener, router)
                .with_graceful_shutdown(signal)
                .await
            {
                log::error!("Web server stopped: {error}");
            }
        });
        log::info!("Listening on {}:{}", info.bind, info.listen);
        *running = Some(Running {
            info: info.clone(),
            shutdown,
            task,
        });
        Ok(info)
    }

    pub async fn stop(&self) {
        let mut running = self.0.lock().await;
        if let Some(mut server) = running.take() {
            server.shutdown.cancel();
            if tokio::time::timeout(std::time::Duration::from_secs(2), &mut server.task)
                .await
                .is_err()
            {
                server.task.abort();
            }
        }
    }
}

// In development Tauri resolves these paths against frontendDist on disk.
fn asset_path(path: &str) -> Option<&str> {
    if path == "/app-icon.png" {
        return Some("app-icon.png");
    }
    let file = path.strip_prefix("/assets/")?;
    let (stem, ext) = file.rsplit_once('.')?;
    (!stem.is_empty()
        && stem
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || b == b'-' || b == b'_')
        && matches!(ext, "js" | "css" | "png" | "svg" | "woff2"))
    .then_some(&path[1..])
}

async fn security_headers(request: Request, next: Next) -> Response {
    let mut response = next.run(request).await;
    let headers = response.headers_mut();
    headers.insert(header::CACHE_CONTROL, HeaderValue::from_static("no-store"));
    headers.insert(
        header::X_CONTENT_TYPE_OPTIONS,
        HeaderValue::from_static("nosniff"),
    );
    headers.insert(
        header::REFERRER_POLICY,
        HeaderValue::from_static("no-referrer"),
    );
    headers.insert(header::CONTENT_SECURITY_POLICY, HeaderValue::from_static(
        "default-src 'self'; style-src 'self' 'unsafe-inline'; img-src 'self' data:; frame-ancestors 'none'; object-src 'none'; base-uri 'none'; form-action 'none'"));
    response
}
