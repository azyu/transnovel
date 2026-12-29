use super::*;
use crate::services::translation_control::Owner;
use serde_json::json;

#[test]
fn listener_requires_opt_in_and_defaults_to_loopback() {
    let parse = |args: &str| parse_args(args.split_whitespace().map(String::from));
    assert_eq!(parse("").unwrap(), None);
    assert_eq!(parse("-psn_0_123 -- --listen 9000").unwrap(), None);
    assert_eq!(
        parse("--listen").unwrap(),
        Some("127.0.0.1:8787".parse().unwrap())
    );
    assert_eq!(
        parse("--listen 8123 --bind 0.0.0.0").unwrap(),
        Some("0.0.0.0:8123".parse().unwrap())
    );
    assert_eq!(
        parse("--bind=::1 --listen=9090").unwrap(),
        Some("[::1]:9090".parse().unwrap())
    );
    for bad in [
        "--listen 0",
        "--listen -1",
        "--listen 65536",
        "--listen nope",
        "--bind 0.0.0.0",
        "--listen 8080 --bind",
        "--listen --bind invalid",
        "--listen 80 --listen 88",
    ] {
        assert!(parse(bad).is_err(), "{bad}");
    }
}

#[test]
fn only_build_assets_are_resolved() {
    assert_eq!(
        asset_path("/assets/index-0_Bq.js"),
        Some("assets/index-0_Bq.js")
    );
    assert_eq!(asset_path("/app-icon.png"), Some("app-icon.png"));
    for path in [
        "/.env",
        "/config.yaml",
        "/assets/../../secret.js",
        "/assets/%2e%2e%2fsecret.js",
        "/assets/a.js.map",
        "/assets/secret.db",
        "/assets/x\\y.js",
        "/assets/subdir/a.css",
    ] {
        assert!(asset_path(path).is_none(), "{path}");
    }
}

#[tokio::test]
async fn failed_bind_does_not_start_a_server_or_choose_another_port() {
    let occupied = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let web = WebServer::default();
    let address = occupied.local_addr().unwrap();
    let result = web
        .listen(address, Router::new(), TranslationGate::default())
        .await;
    assert!(result.is_err());
    assert!(web.status().await.is_none());
    drop(occupied);
    let info = web
        .listen(address, Router::new(), TranslationGate::default())
        .await
        .unwrap();
    assert_eq!(info.listen, address.port());
    web.stop().await;
}

#[cfg(feature = "custom-protocol")]
#[tokio::test]
async fn embedded_browser_assets_are_served_without_spa_fallback() {
    let app = tauri::test::mock_builder()
        .build(tauri::generate_context!())
        .unwrap();
    let web = WebServer::default();
    let ui = WebServer::browser_ui(app.handle()).unwrap();
    let info = web
        .listen(
            "127.0.0.1:0".parse().unwrap(),
            ui,
            TranslationGate::default(),
        )
        .await
        .unwrap();
    let client = reqwest::Client::builder().no_proxy().build().unwrap();
    let get = |path: &str| {
        client
            .get(format!("http://127.0.0.1:{}{path}", info.listen))
            .send()
    };
    let index = get("/").await.unwrap();
    assert_eq!(index.status(), StatusCode::OK);
    assert!(index.headers()[header::CONTENT_SECURITY_POLICY]
        .to_str()
        .unwrap()
        .contains("frame-ancestors 'none'"));
    let html = index.text().await.unwrap();
    let script = html
        .split('"')
        .find(|path| path.starts_with("/assets/") && path.ends_with(".js"))
        .unwrap();
    let asset = get(script).await.unwrap();
    assert_eq!(asset.status(), StatusCode::OK);
    assert!(asset.headers()[header::CONTENT_TYPE]
        .to_str()
        .unwrap()
        .contains("javascript"));
    for path in ["/assets/missing.js", "/.env", "/config.yaml", "/api"] {
        assert!(
            get(path).await.unwrap().status().is_client_error(),
            "{path}"
        );
    }
    web.stop().await;
}

#[tokio::test]
async fn listener_checks_auth_before_parsing_and_rotates_access_on_restart() {
    let web = WebServer::default();
    let gate = TranslationGate::default();
    let addr = "127.0.0.1:0".parse().unwrap();
    let info = web.listen(addr, Router::new(), gate.clone()).await.unwrap();
    assert!(web.status().await.is_some());
    assert!(web.listen(addr, Router::new(), gate.clone()).await.is_err());
    // An idle connection to the stopped server can still be in the pool after the restart.
    let client = reqwest::Client::builder()
        .no_proxy()
        .pool_max_idle_per_host(0)
        .build()
        .unwrap();
    let endpoint = format!("http://127.0.0.1:{}/api", info.listen);
    let post = |command: &str| {
        client
            .post(&endpoint)
            .json(&json!({"command":command}))
            .bearer_auth(&info.code)
    };
    let unauthorized = client
        .post(&endpoint)
        .body("bad json")
        .send()
        .await
        .unwrap();
    assert_eq!(unauthorized.status(), StatusCode::UNAUTHORIZED);
    assert_eq!(unauthorized.headers()[header::CACHE_CONTROL], "no-store");
    assert!(!unauthorized
        .headers()
        .contains_key(header::ACCESS_CONTROL_ALLOW_ORIGIN));
    assert_eq!(
        post("connect").send().await.unwrap().status(),
        StatusCode::OK
    );
    assert_eq!(
        post("connect")
            .header("Sec-Fetch-Site", "cross-site")
            .send()
            .await
            .unwrap()
            .status(),
        StatusCode::FORBIDDEN
    );
    for name in [
        "get_api_keys",
        "get_api_logs",
        "reset_all",
        "open_url",
        "web_server_status",
        "set_setting",
        "save_llm_settings",
        "export_novel",
    ] {
        let denied = post(name).send().await.unwrap();
        assert_eq!(denied.status(), StatusCode::UNPROCESSABLE_ENTITY, "{name}");
        assert!(!denied.text().await.unwrap().contains(name));
    }
    let job_id = Uuid::new_v4();
    let job = gate.begin(Owner::Browser(job_id)).unwrap();
    let stop = |id: Uuid| {
        client
            .post(&endpoint)
            .bearer_auth(&info.code)
            .json(&json!({"command":"stop_translation","jobId":id.to_string()}))
    };
    assert_eq!(
        stop(Uuid::new_v4()).send().await.unwrap().status(),
        StatusCode::CONFLICT
    );
    assert!(!gate.stopped());
    assert_eq!(stop(job_id).send().await.unwrap().status(), StatusCode::OK);
    assert!(gate.stopped());
    drop(job);
    let download: serde_json::Value = client.post(&endpoint).bearer_auth(&info.code)
        .json(&json!({"command":"download_chapter","request":{
            "title":"A/B","subtitle":null,"paragraphs":[{"original":"原文","translated":"<script>"}],
            "format":"html","include_original":true
        }})).send().await.unwrap().json().await.unwrap();
    assert_eq!(download["filename"], "A_B.html");
    let html = download["content"].as_str().unwrap();
    assert!(html.contains("原文") && html.contains("&lt;script&gt;"));
    web.stop().await;
    assert!(web.status().await.is_none());
    let rebound = SocketAddr::new(info.bind, info.listen);
    let next = web.listen(rebound, Router::new(), gate).await.unwrap();
    assert!(info.code != next.code);
    assert_eq!(
        post("connect").send().await.unwrap().status(),
        StatusCode::UNAUTHORIZED
    );
    web.stop().await;
}
