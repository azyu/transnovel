use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine};
use rand::Rng;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::time::{SystemTime, UNIX_EPOCH};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

use crate::commands::settings::{upsert_setting, Setting, API_LOG_FENCE_KEY};
use crate::db::get_pool;
use crate::services::credential_store::{
    delete_chunked, read_chunked, write_chunked, CredentialStore, CredentialStoreError,
    KeyringStore,
};
use crate::services::gemini::redact_key;
use crate::services::settings_view;
use sqlx::{Pool, Sqlite, SqliteConnection};
use std::fmt;
use std::future::Future;
use std::sync::OnceLock;
use tokio::sync::watch;

const OPENAI_CLIENT_ID: &str = "app_EMoamEEZ73f0CkXaXp7hrann";
const OPENAI_AUTH_URL: &str = "https://auth.openai.com/oauth/authorize";
const OPENAI_TOKEN_URL: &str = "https://auth.openai.com/oauth/token";
const OPENAI_REDIRECT_URI: &str = "http://localhost:1455/auth/callback";
const OPENAI_SCOPES: &str = "openid profile email offline_access";
const CALLBACK_PORT: u16 = 1455;
const OAUTH_TIMEOUT_SECS: u64 = 300;

struct PkceCodes {
    code_verifier: String,
    code_challenge: String,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct OAuthTokens {
    pub access_token: String,
    pub refresh_token: String,
    pub expires_in: u64,
    pub email: Option<String>,
}

#[derive(Debug, Deserialize)]
struct TokenResponse {
    access_token: Option<String>,
    refresh_token: Option<String>,
    #[allow(dead_code)]
    id_token: Option<String>,
    expires_in: Option<u64>,
    #[allow(dead_code)]
    token_type: Option<String>,
    error: Option<String>,
}

fn generate_pkce() -> PkceCodes {
    let mut bytes = [0u8; 64];
    rand::rng().fill_bytes(&mut bytes);

    let code_verifier = URL_SAFE_NO_PAD.encode(bytes);
    let digest = Sha256::digest(code_verifier.as_bytes());
    let code_challenge = URL_SAFE_NO_PAD.encode(digest);

    PkceCodes {
        code_verifier,
        code_challenge,
    }
}

fn generate_state() -> String {
    let mut bytes = [0u8; 32];
    rand::rng().fill_bytes(&mut bytes);
    URL_SAFE_NO_PAD.encode(bytes)
}

fn build_authorize_url(pkce: &PkceCodes, state: &str) -> String {
    format!(
        "{}?response_type=code&client_id={}&redirect_uri={}&scope={}&code_challenge={}&code_challenge_method=S256&state={}&codex_cli_simplified_flow=true",
        OPENAI_AUTH_URL,
        urlencoding(OPENAI_CLIENT_ID),
        urlencoding(OPENAI_REDIRECT_URI),
        urlencoding(OPENAI_SCOPES),
        urlencoding(&pkce.code_challenge),
        urlencoding(state),
    )
}

fn urlencoding(s: &str) -> String {
    s.replace(' ', "%20")
        .replace(':', "%3A")
        .replace('/', "%2F")
        .replace('+', "%2B")
}

/// Start the full OAuth PKCE flow: open browser, wait for callback, exchange code.
pub async fn start_oauth_flow() -> Result<OAuthTokens, String> {
    let pkce = generate_pkce();
    let state = generate_state();
    let authorize_url = build_authorize_url(&pkce, &state);

    // Bind callback server before opening browser
    let listener = TcpListener::bind(format!("127.0.0.1:{}", CALLBACK_PORT))
        .await
        .map_err(|e| {
            format!(
                "포트 {}를 열 수 없습니다. Codex CLI 등 다른 프로그램이 사용 중일 수 있습니다: {}",
                CALLBACK_PORT, e
            )
        })?;

    // Open browser to authorization URL
    open::that(&authorize_url).map_err(|e| format!("브라우저 열기 실패: {}", e))?;

    // Wait for callback with timeout
    let code = tokio::time::timeout(
        std::time::Duration::from_secs(OAUTH_TIMEOUT_SECS),
        wait_for_callback(&listener, &state),
    )
    .await
    .map_err(|_| "인증 시간이 초과되었습니다. 다시 시도해주세요.".to_string())?
    .map_err(|e| format!("콜백 처리 실패: {}", e))?;

    // Exchange authorization code for tokens
    exchange_code_for_tokens(&code, &pkce).await
}

async fn wait_for_callback(listener: &TcpListener, expected_state: &str) -> Result<String, String> {
    loop {
        let (stream, _) = listener
            .accept()
            .await
            .map_err(|e| format!("연결 수신 실패: {}", e))?;
        if let Some(code) = read_callback(stream, expected_state).await? {
            return Ok(code);
        }
    }
}

async fn read_callback(
    mut stream: tokio::net::TcpStream,
    expected_state: &str,
) -> Result<Option<String>, String> {
    let mut buf = vec![0u8; 4096];
    let n = stream
        .read(&mut buf)
        .await
        .map_err(|e| format!("요청 읽기 실패: {}", e))?;

    let request = String::from_utf8_lossy(&buf[..n]);

    // Parse GET /auth/callback?code=XXX&state=YYY HTTP/1.1
    let first_line = request.lines().next().unwrap_or_default();
    let path = first_line.split_whitespace().nth(1).unwrap_or_default();

    let query = path.split('?').nth(1).unwrap_or_default();
    let params: std::collections::HashMap<&str, &str> = query
        .split('&')
        .filter_map(|pair| {
            let mut parts = pair.splitn(2, '=');
            Some((parts.next()?, parts.next()?))
        })
        .collect();

    // A cancelled browser tab can still redirect to the port used by the next sign-in.
    // Neither its authorization code nor its error belongs to the new login.
    if params.get("state").copied() != Some(expected_state) {
        let error_html = "HTTP/1.1 400 Bad Request\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<html><body><h2>인증 실패</h2><p>state 불일치</p></body></html>";
        let _ = stream.write_all(error_html.as_bytes()).await;
        let _ = stream.shutdown().await;
        return Ok(None);
    }

    if let Some(error) = params.get("error") {
        let desc = params.get("error_description").unwrap_or(&"");
        let error_html = format!(
            "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\n\r\n<html><body><h2>인증 실패</h2><p>{}: {}</p></body></html>",
            error, desc
        );
        let _ = stream.write_all(error_html.as_bytes()).await;
        let _ = stream.shutdown().await;
        return Err(format!("OAuth 오류: {}: {}", error, desc));
    }

    let code = params
        .get("code")
        .ok_or("콜백에서 인증 코드를 찾을 수 없습니다.")?
        .to_string();

    // Send success response
    let success_html = "HTTP/1.1 200 OK\r\nContent-Type: text/html; charset=utf-8\r\nConnection: close\r\n\r\n<html><head><style>body{font-family:system-ui;display:flex;align-items:center;justify-content:center;min-height:100vh;margin:0;background:#0f172a;color:#e2e8f0}div{text-align:center}h2{color:#34d399;margin-bottom:8px}</style></head><body><div><h2>인증 완료!</h2><p>이 창을 닫아도 됩니다.</p></div></body></html>";
    let _ = stream.write_all(success_html.as_bytes()).await;
    let _ = stream.shutdown().await;

    Ok(Some(code))
}

async fn exchange_code_for_tokens(
    code: &str,
    pkce: &PkceCodes,
) -> Result<OAuthTokens, String> {
    exchange_code_for_tokens_at(Client::builder(), OPENAI_TOKEN_URL, code, pkce).await
}

async fn exchange_code_for_tokens_at(
    client_builder: reqwest::ClientBuilder,
    token_url: &str,
    code: &str,
    pkce: &PkceCodes,
) -> Result<OAuthTokens, String> {
    let client = client_builder
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;

    let form = [
        ("grant_type", "authorization_code"),
        ("code", code),
        ("client_id", OPENAI_CLIENT_ID),
        ("redirect_uri", OPENAI_REDIRECT_URI),
        ("code_verifier", &pkce.code_verifier),
    ];

    let response = client
        .post(token_url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&form)
        .send()
        .await
        .map_err(|e| format!("토큰 교환 요청 실패: {}", e))?;

    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(token_endpoint_error("토큰 교환 실패", status, &body));
    }
    let token_resp: TokenResponse =
        serde_json::from_str(&body).map_err(|_| "토큰 응답 파싱 실패".to_string())?;
    if token_resp.error.is_some() {
        return Err(token_endpoint_error("토큰 교환 오류", status, &body));
    }

    let access_token = token_resp
        .access_token
        .ok_or("응답에 access_token이 없습니다.")?;
    let refresh_token = token_resp
        .refresh_token
        .ok_or("응답에 refresh_token이 없습니다.")?;
    let expires_in = token_resp.expires_in.unwrap_or(3600);
    let email = token_resp.id_token.as_deref().and_then(extract_email_from_jwt);

    Ok(OAuthTokens {
        access_token,
        refresh_token,
        expires_in,
        email,
    })
}

/// Refresh an expired access token using a refresh token.
pub async fn refresh_access_token(refresh_token: &str) -> Result<OAuthTokens, String> {
    refresh_access_token_at(Client::builder(), OPENAI_TOKEN_URL, refresh_token).await
}

async fn refresh_access_token_at(
    client_builder: reqwest::ClientBuilder,
    token_url: &str,
    refresh_token: &str,
) -> Result<OAuthTokens, String> {
    let client = client_builder
        .timeout(std::time::Duration::from_secs(30))
        .build()
        .map_err(|e| e.to_string())?;

    let form = [
        ("grant_type", "refresh_token"),
        ("refresh_token", refresh_token),
        ("client_id", OPENAI_CLIENT_ID),
    ];

    let response = client
        .post(token_url)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .form(&form)
        .send()
        .await
        .map_err(|e| format!("토큰 갱신 요청 실패: {}", e))?;

    let status = response.status();
    let body = response.text().await.unwrap_or_default();
    if !status.is_success() {
        return Err(format!(
            "{}. 다시 로그인해주세요.",
            token_endpoint_error("토큰 갱신 실패", status, &body)
        ));
    }
    let token_resp: TokenResponse =
        serde_json::from_str(&body).map_err(|_| "토큰 갱신 응답 파싱 실패".to_string())?;
    if token_resp.error.is_some() {
        return Err(format!(
            "{}. 다시 로그인해주세요.",
            token_endpoint_error("토큰 갱신 오류", status, &body)
        ));
    }

    let access_token = token_resp
        .access_token
        .ok_or("갱신 응답에 access_token이 없습니다.")?;
    // OpenAI rotates refresh tokens — always store the new one
    let new_refresh_token = token_resp.refresh_token.unwrap_or(refresh_token.to_string());
    let expires_in = token_resp.expires_in.unwrap_or(3600);

    Ok(OAuthTokens {
        access_token,
        refresh_token: new_refresh_token,
        expires_in,
        email: None, // refresh flow doesn't return id_token
    })
}

/// Describes a failed token endpoint response by its status and OAuth error code only.
///
/// The body and `error_description` are free text that can echo the request, including the code,
/// the PKCE verifier or a refresh token, so they never reach errors or logs.
fn token_endpoint_error(action: &str, status: reqwest::StatusCode, body: &str) -> String {
    let code = serde_json::from_str::<serde_json::Value>(body)
        .ok()
        .and_then(|json| json.get("error")?.as_str().map(str::to_string))
        .filter(|code| {
            !code.is_empty()
                && code.len() <= 64
                && code.chars().all(|c| c.is_ascii_lowercase() || c == '_')
        });
    match code {
        Some(code) => format!("{action} ({status}): {code}"),
        None => format!("{action} ({status})"),
    }
}

fn now_epoch_secs() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_secs()
}

fn settings_key_refresh(provider_id: &str) -> String {
    format!("openai_oauth_{}_refresh_token", provider_id)
}

fn settings_key_expires(provider_id: &str) -> String {
    format!("openai_oauth_{}_expires_at", provider_id)
}

fn settings_key_email(provider_id: &str) -> String {
    format!("openai_oauth_{}_email", provider_id)
}

/// Extract email from a JWT id_token by decoding its payload (no signature verification needed).
fn extract_email_from_jwt(id_token: &str) -> Option<String> {
    let parts: Vec<&str> = id_token.split('.').collect();
    if parts.len() < 2 {
        return None;
    }
    // JWT payload is base64url-encoded; pad if necessary
    let payload = parts[1];
    let decoded = URL_SAFE_NO_PAD.decode(payload).ok()?;
    let json: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    json.get("email")
        .and_then(|v| v.as_str())
        .map(|s| s.to_string())
}

/// Map an opaque sub prefix to a human-friendly provider label.
fn friendly_label_from_sub(sub: &str) -> Option<String> {
    let provider = sub.split('|').next()?;
    let label = match provider {
        "windowslive" => "Microsoft",
        "google-oauth2" => "Google",
        "apple" => "Apple",
        "github" => "GitHub",
        "auth0" => "Auth0",
        _ => return None,
    };
    Some(format!("{} 계정", label))
}

fn is_friendly_provider_label(value: &str) -> bool {
    matches!(value, "Microsoft 계정" | "Google 계정" | "Apple 계정" | "GitHub 계정" | "Auth0 계정")
}

/// Extract email or name from a JWT token by decoding its payload (no signature verification needed).
fn extract_identity_from_jwt(token: &str) -> Option<String> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() < 2 {
        return None;
    }
    let payload = parts[1];
    // Try decoding with and without padding since JWT base64url can vary
    let decoded = URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| {
            // Try with padding
            let padded = match payload.len() % 4 {
                2 => format!("{}==", payload),
                3 => format!("{}=", payload),
                _ => payload.to_string(),
            };
            URL_SAFE_NO_PAD.decode(&padded)
        })
        .ok()?;
    let json: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    // Try email, then name
    json.get("email")
        .or_else(|| json.get("name"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.contains('|'))
        .map(|s| s.to_string())
}

fn extract_friendly_label_from_jwt(token: &str) -> Option<String> {
    let parts: Vec<&str> = token.split('.').collect();
    if parts.len() < 2 {
        return None;
    }
    let payload = parts[1];
    let decoded = URL_SAFE_NO_PAD
        .decode(payload)
        .or_else(|_| {
            let padded = match payload.len() % 4 {
                2 => format!("{}==", payload),
                3 => format!("{}=", payload),
                _ => payload.to_string(),
            };
            URL_SAFE_NO_PAD.decode(&padded)
        })
        .ok()?;
    let json: serde_json::Value = serde_json::from_slice(&decoded).ok()?;
    json.get("sub")
        .and_then(|v| v.as_str())
        .and_then(friendly_label_from_sub)
}

/// Fetch user identity from OpenAI OIDC userinfo endpoint.
pub async fn fetch_userinfo_email(access_token: &str) -> Option<String> {
    let client = Client::builder()
        .timeout(std::time::Duration::from_secs(5))
        .build()
        .ok()?;

    let resp = client
        .get("https://auth.openai.com/userinfo")
        .header("Authorization", format!("Bearer {}", access_token))
        .send()
        .await
        .ok()?;

    if !resp.status().is_success() {
        return None;
    }

    let json: serde_json::Value = resp.json().await.ok()?;
    json.get("email")
        .or_else(|| json.get("name"))
        .and_then(|v| v.as_str())
        .filter(|s| !s.contains('|'))
        .map(|s| s.to_string())
}

/// Caches the identity that `access_token` returned, only while the credential store still holds
/// that token. A sign-in, refresh, sign-out or reset during the identity request changes or removes
/// the token, and the late identity is not written.
///
/// Returns the access token that is current now, or `None` if the provider is signed out.
pub(crate) async fn cache_identity_with(
    store: &dyn CredentialStore,
    pool: &Pool<Sqlite>,
    provider_id: &str,
    access_token: &str,
    identity: Option<&str>,
) -> Result<Option<String>, String> {
    let mut tx = begin_write(pool).await?;
    let current = load_credentials(store, &mut tx, provider_id)
        .await
        .map_err(|error| error.to_string())?
        .map(|credentials| credentials.access_token);
    if let Some(identity) = identity.filter(|_| current.as_deref() == Some(access_token)) {
        upsert_setting(&mut *tx, &settings_key_email(provider_id), identity).await?;
    }
    commit(tx).await?;
    Ok(current)
}

/// Sign-in state of a provider at the time its identity was read.
#[derive(Debug, PartialEq)]
pub enum OAuthAccount {
    SignedIn { email: Option<String> },
    SignedOut,
}

/// Get the stored email for a provider, fetching from userinfo if not cached. If the token changes
/// during the request, the identity is read again with the current token.
pub async fn get_or_fetch_email(
    provider_id: &str,
    access_token: String,
) -> Result<OAuthAccount, String> {
    get_or_fetch_email_with(
        &KeyringStore,
        get_pool()?,
        provider_id,
        access_token,
        |token| async move { fetch_userinfo_email(&token).await },
    )
    .await
}

async fn get_or_fetch_email_with<F, Fut>(
    store: &dyn CredentialStore,
    pool: &Pool<Sqlite>,
    provider_id: &str,
    mut access_token: String,
    fetch: F,
) -> Result<OAuthAccount, String>
where
    F: Fn(String) -> Fut,
    Fut: Future<Output = Option<String>>,
{
    loop {
        // Skip a stored value that is an opaque ID or a provider-only fallback label.
        if let Some(email) = get_stored_email(pool, provider_id).await? {
            if !email.contains('|') && !is_friendly_provider_label(&email) {
                return Ok(OAuthAccount::SignedIn { email: Some(email) });
            }
        }
        // Last resort: show the login provider instead of an opaque subject id.
        let identity = match extract_identity_from_jwt(&access_token) {
            Some(identity) => Some(identity),
            None => fetch(access_token.clone())
                .await
                .or_else(|| extract_friendly_label_from_jwt(&access_token)),
        };
        let current =
            cache_identity_with(store, pool, provider_id, &access_token, identity.as_deref())
                .await?;
        match current {
            None => return Ok(OAuthAccount::SignedOut),
            Some(current) if current != access_token => access_token = current,
            Some(_) => {
                if identity.is_none() {
                    eprintln!("[openai_oauth] identity fetch failed for provider {provider_id}");
                }
                return Ok(OAuthAccount::SignedIn { email: identity });
            }
        }
    }
}

async fn get_stored_email(
    pool: &Pool<Sqlite>,
    provider_id: &str,
) -> Result<Option<String>, String> {
    let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
    select_setting(&mut conn, &settings_key_email(provider_id)).await
}

/// Serializes token refreshes in this process. Reset All and an update restart hold it, so
/// neither runs while a refresh may have rotated the token and not stored it yet.
pub(crate) async fn lock_token_updates() -> tokio::sync::MutexGuard<'static, ()> {
    static UPDATES: OnceLock<tokio::sync::Mutex<()>> = OnceLock::new();
    UPDATES.get_or_init(Default::default).lock().await
}

/// The OAuth secrets of one provider, kept as one chunked credential store secret.
#[derive(Serialize, Deserialize)]
struct StoredCredentials {
    access_token: String,
    refresh_token: String,
}

impl From<&OAuthTokens> for StoredCredentials {
    fn from(tokens: &OAuthTokens) -> Self {
        Self {
            access_token: tokens.access_token.clone(),
            refresh_token: tokens.refresh_token.clone(),
        }
    }
}

const NO_REFRESH_TOKEN: &str = "리프레시 토큰이 없습니다. 다시 로그인해주세요.";
const SIGNED_OUT_DURING_REFRESH: &str =
    "토큰을 갱신하는 동안 로그아웃되었습니다. 다시 로그인해주세요.";
const INVALID_PROVIDER: &str = "로그인할 프로바이더를 찾을 수 없습니다.";
const LOGIN_SUPERSEDED: &str =
    "로그인이 취소되었거나 더 최근 로그인으로 대체되었습니다. 다시 로그인해주세요.";

/// The webview owns the sender. Removing it also cancels the login when the webview closes.
#[derive(Default)]
pub struct PendingLogin {
    cancel: OnceLock<watch::Sender<()>>,
}

impl tauri::Resource for PendingLogin {}

impl PendingLogin {
    /// Subscribe before releasing the resource table lock. Only the receiver goes into the
    /// future so dropping the webview cannot leave the callback listener waiting.
    pub fn begin(
        &self,
        login: impl Future<Output = Result<OAuthTokens, String>>,
    ) -> Result<impl Future<Output = Result<OAuthTokens, String>>, String> {
        let (cancel, mut cancelled) = watch::channel(());
        self.cancel
            .set(cancel)
            .map_err(|_| LOGIN_SUPERSEDED.to_string())?;
        Ok(async move {
            tokio::select! {
                biased;
                _ = cancelled.changed() => Err(LOGIN_SUPERSEDED.to_string()),
                result = login => result,
            }
        })
    }

    pub async fn cancel(&self) {
        if let Some(cancel) = self.cancel.get() {
            cancel.send_replace(());
            // A subsequent login can bind the same port as soon as cancellation returns.
            cancel.closed().await;
        }
    }
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase", deny_unknown_fields)]
pub struct NewOAuthProvider {
    pub id: String,
    pub name: String,
    pub base_url: String,
}

/// A new provider has no settings row or login ticket. The originating webview owns the
/// credentials until it consumes this resource, either to save the matching provider or cancel.
pub struct OAuthDraft {
    provider_id: String,
    tokens: OAuthTokens,
    expires_at: u64,
    reset_fence: Option<String>,
}

impl tauri::Resource for OAuthDraft {}

impl OAuthDraft {
    pub async fn start(
        pool: &Pool<Sqlite>,
        provider_id: String,
        login: impl Future<Output = Result<OAuthTokens, String>>,
    ) -> Result<Self, String> {
        // Only fresh UUIDs can name new accounts. A store chunk has a colon-delimited suffix.
        if uuid::Uuid::try_parse(&provider_id).is_err() {
            return Err(INVALID_PROVIDER.to_string());
        }
        // Reset All replaces this row in its deletion transaction. Snapshot it before opening
        // the browser so a login that spans the reset cannot recreate a provider afterwards.
        let reset_fence = {
            let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
            select_setting(&mut conn, API_LOG_FENCE_KEY).await?
        };
        let tokens = login.await?;
        Ok(Self {
            provider_id,
            expires_at: now_epoch_secs() + tokens.expires_in,
            tokens,
            reset_fence,
        })
    }

    pub fn email(&self) -> Option<String> {
        self.tokens.email.clone()
    }

    pub async fn save(
        &self,
        store: &dyn CredentialStore,
        pool: &Pool<Sqlite>,
        provider: &NewOAuthProvider,
    ) -> Result<(), OAuthError> {
        if provider.id != self.provider_id {
            return Err(OAuthError::Auth(INVALID_PROVIDER.to_string()));
        }
        // A crash between the keychain write and COMMIT must leave Reset All an account to
        // clean up. The marker also blocks token reads and identifies this save attempt.
        let marker = settings_key_deleting(&self.provider_id);
        let owner = uuid::Uuid::new_v4().to_string();
        let mut tx = begin_write(pool).await?;
        self.check_available(store, &mut tx, None).await?;
        upsert_setting(&mut *tx, &marker, &owner).await?;
        commit(tx).await?;

        // A competing sign-in or reset may have won between transactions. Only a save that
        // still owns an empty account may write credentials or compensate for a failed write.
        let mut tx = begin_write(pool).await?;
        let providers = self.check_available(store, &mut tx, Some(&owner)).await?;
        let result = self.save_reserved(store, tx, provider, providers).await;
        if result.is_err() {
            let mut cleanup = begin_write(pool).await?;
            if select_setting(&mut cleanup, &marker).await?.as_deref() == Some(owner.as_str()) {
                delete_chunked(store, &credential_account(&self.provider_id))?;
                delete_settings(&mut cleanup, &[marker]).await?;
            }
            commit(cleanup).await?;
        }
        result
    }

    async fn check_available(
        &self,
        store: &dyn CredentialStore,
        conn: &mut SqliteConnection,
        owner: Option<&str>,
    ) -> Result<Vec<serde_json::Value>, OAuthError> {
        let id = self.provider_id.as_str();
        let marker = settings_key_deleting(id);
        if select_setting(conn, API_LOG_FENCE_KEY).await? != self.reset_fence
            || select_setting(conn, &marker).await?.as_deref() != owner
        {
            return Err(OAuthError::Auth(LOGIN_SUPERSEDED.to_string()));
        }
        let current: Option<String> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'llm_providers'")
                .fetch_optional(&mut *conn)
                .await
                .map_err(|e| e.to_string())?;
        let providers = settings_view::stored_providers(current.as_deref())?;
        if providers.iter().any(|p| p["id"] == id)
            || oauth_setting_keys(conn).await?.iter().any(|key| {
                *key != marker && provider_id_from_settings_key(key).as_deref() == Some(id)
            })
            || store.get(&credential_account(id))?.is_some()
        {
            return Err(OAuthError::Auth(INVALID_PROVIDER.to_string()));
        }
        Ok(providers)
    }

    async fn save_reserved(
        &self,
        store: &dyn CredentialStore,
        mut tx: sqlx::Transaction<'static, Sqlite>,
        provider: &NewOAuthProvider,
        mut providers: Vec<serde_json::Value>,
    ) -> Result<(), OAuthError> {
        let id = self.provider_id.as_str();
        providers.push(serde_json::json!({
            "id": id,
            "type": OAUTH_PROVIDER_TYPE,
            "name": provider.name,
            "baseUrl": provider.base_url,
            "apiKey": "",
        }));
        let json = serde_json::to_string(&providers).map_err(|e| e.to_string())?;
        upsert_setting(&mut *tx, "llm_providers", &json).await?;
        record_token_metadata(&mut tx, id, self.expires_at, self.tokens.email.as_deref()).await?;

        delete_settings(&mut tx, &[settings_key_deleting(id)]).await?;
        write_credentials(store, id, &StoredCredentials::from(&self.tokens))?;
        commit(tx).await?;
        Ok(())
    }
}

/// Records a new sign-in attempt and returns its ticket. A newer attempt, sign-out or reset
/// replaces or deletes the ticket, and [`complete_login`] then discards the late result.
pub async fn begin_login(provider_id: &str) -> Result<String, String> {
    begin_login_with(get_pool()?, provider_id).await
}

pub(crate) async fn begin_login_with(
    pool: &Pool<Sqlite>,
    provider_id: &str,
) -> Result<String, String> {
    // Reset All finds sign-ins through their ticket rows, so the ticket key must name the provider.
    if provider_id_from_settings_key(&settings_key_login(provider_id)).as_deref()
        != Some(provider_id)
    {
        return Err(INVALID_PROVIDER.to_string());
    }
    let mut tx = begin_write(pool).await?;
    // The provider must still be a saved OAuth provider: a reset that committed after the provider
    // was saved deleted it, and a sign-in for it would store credentials nothing refers to.
    let saved = select_setting(&mut tx, "llm_providers")
        .await?
        .and_then(|json| serde_json::from_str::<Vec<serde_json::Value>>(&json).ok())
        .is_some_and(|providers| {
            providers.iter().any(|p| {
                p.get("id").and_then(|v| v.as_str()) == Some(provider_id)
                    && p.get("type").and_then(|v| v.as_str()) == Some(OAUTH_PROVIDER_TYPE)
            })
        });
    if !saved {
        return Err(INVALID_PROVIDER.to_string());
    }
    let ticket = generate_state();
    upsert_setting(&mut *tx, &settings_key_login(provider_id), &ticket).await?;
    commit(tx).await?;
    Ok(ticket)
}

/// Stores the tokens of the sign-in attempt `ticket`: the secrets go to the OS credential store,
/// expiry and email to settings.
pub async fn complete_login(
    provider_id: &str,
    ticket: &str,
    tokens: &OAuthTokens,
) -> Result<(), String> {
    complete_login_with(&KeyringStore, get_pool()?, provider_id, ticket, tokens)
        .await
        .map_err(|error| error.to_string())
}

pub(crate) async fn complete_login_with(
    store: &dyn CredentialStore,
    pool: &Pool<Sqlite>,
    provider_id: &str,
    ticket: &str,
    tokens: &OAuthTokens,
) -> Result<(), OAuthError> {
    let mut tx = begin_write(pool).await?;
    if select_setting(&mut tx, &settings_key_login(provider_id)).await? != Some(ticket.to_string())
    {
        return Err(OAuthError::Auth(LOGIN_SUPERSEDED.to_string()));
    }
    write_credentials(store, provider_id, &StoredCredentials::from(tokens))?;
    // Without an email in `tokens`, the row would keep the identity of the previous account.
    delete_settings(&mut tx, &[settings_key_email(provider_id)]).await?;
    record_tokens(&mut tx, provider_id, tokens).await?;
    // A new sign-in replaces a sign-out that could not finish deleting the old entry.
    delete_settings(
        &mut tx,
        &[
            settings_key_login(provider_id),
            settings_key_deleting(provider_id),
        ],
    )
    .await?;
    remove_legacy_secrets(&mut tx, provider_id).await?;
    commit(tx).await?;
    Ok(())
}

/// Ensure the token for a provider is valid. Refreshes if expired.
/// Returns a valid access_token.
pub async fn ensure_valid_token(provider_id: &str) -> Result<String, String> {
    ensure_valid_token_typed(provider_id)
        .await
        .map_err(|error| error.to_string())
}

/// Like [`ensure_valid_token`], keeping credential store failures apart from sign-in failures.
pub async fn ensure_valid_token_typed(provider_id: &str) -> Result<String, OAuthError> {
    ensure_valid_token_detached(
        KeyringStore,
        get_pool()?.clone(),
        provider_id.to_owned(),
        |refresh_token| async move { refresh_access_token(&refresh_token).await },
    )
    .await
}

/// Runs [`ensure_valid_token_with`] in its own task under [`lock_token_updates`]. Stopping a
/// translation drops the caller, and must not abandon a refresh that may have rotated the token.
async fn ensure_valid_token_detached<S, F, Fut>(
    store: S,
    pool: Pool<Sqlite>,
    provider_id: String,
    refresh: F,
) -> Result<String, OAuthError>
where
    S: CredentialStore + 'static,
    F: FnOnce(String) -> Fut + Send + 'static,
    Fut: Future<Output = Result<OAuthTokens, String>> + Send + 'static,
{
    let updates = lock_token_updates().await;
    tokio::spawn(async move {
        let _updates = updates;
        ensure_valid_token_with(&store, &pool, &provider_id, refresh).await
    })
    .await
    .map_err(|_| OAuthError::Auth("OAuth 토큰 갱신 작업이 중단되었습니다.".to_string()))?
}

/// Returns a valid access token, refreshing it when it expires.
///
/// The pair and its expiry are read inside one write transaction, so a concurrent sign-in or
/// refresh cannot change them between the two reads. The refresh request runs without the lock.
/// Its result is stored only if the store still holds the original token pair. A sign-out,
/// reset, sign-in or another refresh in the meantime wins.
pub(crate) async fn ensure_valid_token_with<F, Fut>(
    store: &dyn CredentialStore,
    pool: &Pool<Sqlite>,
    provider_id: &str,
    refresh: F,
) -> Result<String, OAuthError>
where
    F: FnOnce(String) -> Fut,
    Fut: Future<Output = Result<OAuthTokens, String>>,
{
    let mut tx = begin_write(pool).await?;
    let credentials = load_credentials(store, &mut tx, provider_id).await?;
    let expires_at = select_setting(&mut tx, &settings_key_expires(provider_id))
        .await?
        .and_then(|value| value.parse::<u64>().ok());
    commit(tx).await?;
    let Some(credentials) = credentials else {
        return Err(OAuthError::Auth(NO_REFRESH_TOKEN.to_string()));
    };

    // Check if token is still valid (with 60s buffer)
    if let Some(expires_at) = expires_at {
        if now_epoch_secs() + 60 < expires_at && !credentials.access_token.is_empty() {
            return Ok(credentials.access_token);
        }
    }

    let used = credentials.refresh_token;
    if used.is_empty() {
        return Err(OAuthError::Auth(NO_REFRESH_TOKEN.to_string()));
    }
    let result = refresh(used.clone()).await;

    let mut tx = begin_write(pool).await?;
    if select_setting(&mut tx, &settings_key_deleting(provider_id))
        .await?
        .is_some()
    {
        return Err(OAuthError::Auth(SIGNED_OUT_DURING_REFRESH.to_string()));
    }
    match read_credentials(store, provider_id)? {
        None => return Err(OAuthError::Auth(SIGNED_OUT_DURING_REFRESH.to_string())),
        Some(current)
            if current.refresh_token != used
                || current.access_token != credentials.access_token =>
        {
            // Another refresh or a sign-in stored a newer pair. With rotation, the token used here
            // may already be revoked, so a failure here is expected and the stored pair wins.
            return if current.access_token.is_empty() {
                Err(OAuthError::Auth(NO_REFRESH_TOKEN.to_string()))
            } else {
                Ok(current.access_token)
            };
        }
        Some(_) => {}
    }
    let tokens = result.map_err(|error| OAuthError::Auth(redact_key(&error, &used)))?;
    write_credentials(store, provider_id, &StoredCredentials::from(&tokens))?;
    record_tokens(&mut tx, provider_id, &tokens).await?;
    remove_legacy_secrets(&mut tx, provider_id).await?;
    commit(tx).await?;

    Ok(tokens.access_token)
}

/// Remove the provider's OAuth credentials (sign-out).
pub async fn sign_out(provider_id: &str) -> Result<(), String> {
    sign_out_with(&KeyringStore, get_pool()?, provider_id).await
}

/// Signs out in two transactions.
///
/// The first commits a deletion marker and removes the settings copies of the secrets. A partial
/// store delete in the second cannot roll those copies back, and token reads stop migrating them,
/// also after a restart. The second removes the store entry, confirms it is gone, and only then
/// deletes the remaining rows and the marker. A failure leaves the marker for a retry.
pub(crate) async fn sign_out_with(
    store: &dyn CredentialStore,
    pool: &Pool<Sqlite>,
    provider_id: &str,
) -> Result<(), String> {
    let mut tx = begin_write(pool).await?;
    mark_deleting(&mut tx, provider_id).await?;
    commit(tx).await?;

    let mut tx = begin_write(pool).await?;
    delete_chunked(store, &credential_account(provider_id)).map_err(|error| error.to_string())?;
    delete_settings(
        &mut tx,
        &[
            settings_key_expires(provider_id),
            settings_key_email(provider_id),
            settings_key_deleting(provider_id),
        ],
    )
    .await?;
    commit(tx).await
}

/// Deletes the credentials of every OAuth provider in settings, including providers that left only
/// `openai_oauth_<id>_*` rows behind, the same way as [`sign_out_with`]: the first transaction
/// marks every provider and removes every settings copy of a secret, so nothing is left to migrate
/// before `reset_all` deletes the settings table.
///
/// The second transaction finds the providers again while it holds the write lock, so a provider
/// that signed in between the two transactions also loses its store entry and rows.
pub(crate) async fn delete_all_credentials_with(
    store: &dyn CredentialStore,
    pool: &Pool<Sqlite>,
) -> Result<(), String> {
    let mut tx = begin_write(pool).await?;
    let provider_ids = oauth_provider_ids(&mut tx).await?;
    for provider_id in &provider_ids {
        mark_deleting(&mut tx, provider_id).await?;
    }
    commit(tx).await?;

    let mut tx = begin_write(pool).await?;
    for provider_id in oauth_provider_ids(&mut tx).await? {
        if !provider_ids.contains(&provider_id) {
            mark_deleting(&mut tx, &provider_id).await?;
        }
        delete_chunked(store, &credential_account(&provider_id))
            .map_err(|error| error.to_string())?;
    }
    let keys = oauth_setting_keys(&mut tx).await?;
    delete_settings(&mut tx, &keys).await?;
    commit(tx).await
}

/// Every OAuth provider in `llm_providers`, plus providers that left only `openai_oauth_<id>_*`
/// rows behind.
async fn oauth_provider_ids(
    conn: &mut SqliteConnection,
) -> Result<std::collections::BTreeSet<String>, String> {
    let mut provider_ids = std::collections::BTreeSet::new();
    if let Some(json) = select_setting(&mut *conn, "llm_providers").await? {
        let providers: Vec<serde_json::Value> = serde_json::from_str(&json).unwrap_or_default();
        provider_ids.extend(
            providers
                .iter()
                .filter(|p| p.get("type").and_then(|v| v.as_str()) == Some(OAUTH_PROVIDER_TYPE))
                .filter_map(|p| p.get("id").and_then(|v| v.as_str()))
                .map(str::to_string),
        );
    }
    provider_ids.extend(
        oauth_setting_keys(conn)
            .await?
            .iter()
            .filter_map(|key| provider_id_from_settings_key(key)),
    );
    Ok(provider_ids)
}

/// Records that the provider's credentials are being deleted and removes every settings copy of
/// its secrets, together with a pending sign-in ticket.
async fn mark_deleting(conn: &mut SqliteConnection, provider_id: &str) -> Result<(), String> {
    upsert_setting(&mut *conn, &settings_key_deleting(provider_id), "1").await?;
    delete_settings(conn, &[settings_key_login(provider_id)]).await?;
    remove_legacy_secrets(conn, provider_id).await
}

async fn oauth_setting_keys(conn: &mut SqliteConnection) -> Result<Vec<String>, String> {
    sqlx::query_scalar("SELECT key FROM settings WHERE key LIKE 'openai_oauth_%'")
        .fetch_all(conn)
        .await
        .map_err(|e| e.to_string())
}

/// Error from an OAuth token lookup. `Store` failures are recoverable after the user unlocks or
/// allows the credential store; `Auth` failures need a new sign-in.
#[derive(Debug)]
pub enum OAuthError {
    Store(CredentialStoreError),
    Auth(String),
}

impl fmt::Display for OAuthError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Store(error) => write!(f, "{error}"),
            Self::Auth(message) => f.write_str(message),
        }
    }
}

impl From<CredentialStoreError> for OAuthError {
    fn from(error: CredentialStoreError) -> Self {
        Self::Store(error)
    }
}

impl From<String> for OAuthError {
    fn from(message: String) -> Self {
        Self::Auth(message)
    }
}

const OAUTH_PROVIDER_TYPE: &str = "openai-oauth";

fn credential_account(provider_id: &str) -> String {
    format!("openai-oauth:{provider_id}")
}

fn settings_key_login(provider_id: &str) -> String {
    format!("openai_oauth_{}_login_ticket", provider_id)
}

/// Marks a provider whose credential store entry is being deleted.
fn settings_key_deleting(provider_id: &str) -> String {
    format!("openai_oauth_{}_deleting", provider_id)
}

fn provider_id_from_settings_key(key: &str) -> Option<String> {
    let rest = key.strip_prefix("openai_oauth_")?;
    [
        "_refresh_token",
        "_expires_at",
        "_email",
        "_login_ticket",
        "_deleting",
    ]
    .iter()
    .find_map(|suffix| rest.strip_suffix(suffix))
    .filter(|id| !id.is_empty())
    .map(str::to_string)
}

fn write_credentials(
    store: &dyn CredentialStore,
    provider_id: &str,
    credentials: &StoredCredentials,
) -> Result<(), CredentialStoreError> {
    let json = serde_json::to_string(credentials).map_err(|_| CredentialStoreError::Invalid)?;
    write_chunked(store, &credential_account(provider_id), &json)
}

fn read_credentials(
    store: &dyn CredentialStore,
    provider_id: &str,
) -> Result<Option<StoredCredentials>, CredentialStoreError> {
    read_chunked(store, &credential_account(provider_id))?
        .map(|json| serde_json::from_str(&json).map_err(|_| CredentialStoreError::Invalid))
        .transpose()
}

/// Reads the provider's OAuth secrets inside the caller's write transaction.
///
/// A provider marked for deletion has no credentials, so a sign-out that failed halfway never
/// brings secrets back. The credential store wins over settings: settings rows that remain next to
/// a store entry come from a cleanup that failed after a verified write, so they are older. Rows
/// without a store entry come from versions before the credential store; they move to the store,
/// and settings lose them only after the store returns the written value. A store failure leaves
/// settings unchanged.
async fn load_credentials(
    store: &dyn CredentialStore,
    conn: &mut SqliteConnection,
    provider_id: &str,
) -> Result<Option<StoredCredentials>, OAuthError> {
    if select_setting(&mut *conn, &settings_key_deleting(provider_id))
        .await?
        .is_some()
    {
        return Ok(None);
    }
    let legacy_refresh = select_setting(&mut *conn, &settings_key_refresh(provider_id))
        .await?
        .unwrap_or_default();
    let legacy_access = select_setting(&mut *conn, "llm_providers")
        .await?
        .and_then(|json| provider_api_key(&json, provider_id))
        .unwrap_or_default();
    let has_legacy = !legacy_refresh.is_empty() || !legacy_access.is_empty();

    let credentials = match read_credentials(store, provider_id)? {
        Some(credentials) => credentials,
        None if has_legacy => {
            let credentials = StoredCredentials {
                access_token: legacy_access,
                refresh_token: legacy_refresh,
            };
            write_credentials(store, provider_id, &credentials)?;
            credentials
        }
        None => return Ok(None),
    };
    if has_legacy {
        remove_legacy_secrets(conn, provider_id).await?;
    }
    Ok(Some(credentials))
}

/// Starts a write transaction. OAuth credential changes run inside one, so sign-in, refresh,
/// sign-out and reset do not interleave their store and settings writes.
async fn begin_write(pool: &Pool<Sqlite>) -> Result<sqlx::Transaction<'static, Sqlite>, String> {
    pool.begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())
}

async fn commit(tx: sqlx::Transaction<'static, Sqlite>) -> Result<(), String> {
    tx.commit().await.map_err(|e| e.to_string())
}

async fn select_setting(conn: &mut SqliteConnection, key: &str) -> Result<Option<String>, String> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(conn)
        .await
        .map_err(|e| e.to_string())?;
    Ok(value.filter(|v| !v.is_empty()))
}

async fn delete_settings(conn: &mut SqliteConnection, keys: &[String]) -> Result<(), String> {
    for key in keys {
        sqlx::query("DELETE FROM settings WHERE key = ?")
            .bind(key)
            .execute(&mut *conn)
            .await
            .map_err(|e| e.to_string())?;
    }
    Ok(())
}

async fn record_tokens(
    conn: &mut SqliteConnection,
    provider_id: &str,
    tokens: &OAuthTokens,
) -> Result<(), String> {
    record_token_metadata(
        conn,
        provider_id,
        now_epoch_secs() + tokens.expires_in,
        tokens.email.as_deref(),
    )
    .await
}

async fn record_token_metadata(
    conn: &mut SqliteConnection,
    provider_id: &str,
    expires_at: u64,
    email: Option<&str>,
) -> Result<(), String> {
    upsert_setting(
        &mut *conn,
        &settings_key_expires(provider_id),
        &expires_at.to_string(),
    )
    .await?;
    // Store email if present (from initial auth, not refresh)
    if let Some(email) = email {
        upsert_setting(&mut *conn, &settings_key_email(provider_id), email).await?;
    }
    Ok(())
}

/// Deletes the settings copies that versions before the credential store kept.
async fn remove_legacy_secrets(
    conn: &mut SqliteConnection,
    provider_id: &str,
) -> Result<(), String> {
    delete_settings(conn, &[settings_key_refresh(provider_id)]).await?;
    clear_provider_api_key(conn, provider_id).await
}

fn is_oauth_provider(provider: &serde_json::Value) -> bool {
    provider.get("type").and_then(|v| v.as_str()) == Some(OAUTH_PROVIDER_TYPE)
}

/// Clears the provider's `apiKey` in `llm_providers`.
async fn clear_provider_api_key(
    conn: &mut SqliteConnection,
    provider_id: &str,
) -> Result<(), String> {
    let Some(json) = select_setting(&mut *conn, "llm_providers").await? else {
        return Ok(());
    };
    let Ok(mut providers) = serde_json::from_str::<Vec<serde_json::Value>>(&json) else {
        return Ok(());
    };
    let mut changed = false;
    for provider in &mut providers {
        let is_target = provider.get("id").and_then(|v| v.as_str()) == Some(provider_id);
        let has_key = provider
            .get("apiKey")
            .and_then(|v| v.as_str())
            .is_some_and(|key| !key.is_empty());
        if is_target && is_oauth_provider(provider) && has_key {
            provider["apiKey"] = serde_json::Value::String(String::new());
            changed = true;
        }
    }
    if changed {
        let updated = serde_json::to_string(&providers).map_err(|e| e.to_string())?;
        upsert_setting(&mut *conn, "llm_providers", &updated).await?;
    }
    Ok(())
}

/// Hides the OpenAI OAuth secrets that versions before the credential store kept in settings from
/// a settings read. The rows stay in the database until the migration moves them.
pub(crate) fn hide_legacy_oauth_secrets(settings: &mut Vec<Setting>) {
    settings.retain(|s| !(s.key.starts_with("openai_oauth_") && s.key.ends_with("_refresh_token")));
    for setting in settings.iter_mut().filter(|s| s.key == "llm_providers") {
        setting.value = preserve_oauth_api_keys(&setting.value, None);
    }
}

/// Keeps the stored `apiKey` of every OpenAI OAuth provider when the frontend saves `llm_providers`.
///
/// The backend owns that field: the frontend may hold a stale token loaded before a migration, and
/// writing it back would put a secret into settings again. A legacy value that is not migrated yet
/// stays until the migration removes it.
pub(crate) fn preserve_oauth_api_keys(incoming: &str, current: Option<&str>) -> String {
    let Ok(mut providers) = serde_json::from_str::<Vec<serde_json::Value>>(incoming) else {
        return incoming.to_string();
    };
    let current: Vec<serde_json::Value> = current
        .and_then(|json| serde_json::from_str(json).ok())
        .unwrap_or_default();

    let mut changed = false;
    for provider in providers.iter_mut().filter(|p| is_oauth_provider(p)) {
        let id = provider.get("id").and_then(|v| v.as_str());
        let kept = current
            .iter()
            .filter(|c| is_oauth_provider(c))
            .find(|c| id.is_some() && c.get("id").and_then(|v| v.as_str()) == id)
            .and_then(|c| c.get("apiKey"))
            .and_then(|v| v.as_str())
            .unwrap_or_default()
            .to_string();
        if provider.get("apiKey").and_then(|v| v.as_str()) != Some(kept.as_str()) {
            provider["apiKey"] = serde_json::Value::String(kept);
            changed = true;
        }
    }
    if !changed {
        return incoming.to_string();
    }
    serde_json::to_string(&providers).unwrap_or_else(|_| incoming.to_string())
}

/// The access token that versions before the credential store kept in `llm_providers`.
fn provider_api_key(providers_json: &str, provider_id: &str) -> Option<String> {
    let providers: Vec<serde_json::Value> =
        serde_json::from_str(providers_json).unwrap_or_default();
    providers
        .iter()
        .filter(|p| is_oauth_provider(p))
        .find(|p| p.get("id").and_then(|v| v.as_str()) == Some(provider_id))
        .and_then(|p| p.get("apiKey"))
        .and_then(|v| v.as_str())
        .filter(|v| !v.is_empty())
        .map(str::to_string)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn cancelling_a_pending_login_or_dropping_the_webview_releases_the_callback_port() {
        for close_webview in [false, true] {
            let mut resources = tauri::ResourceTable::default();
            let id = resources.add(PendingLogin::default());
            let (ready, waiting) = tokio::sync::oneshot::channel();
            let login = resources
                .get::<PendingLogin>(id)
                .unwrap()
                .begin(async move {
                    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
                    ready.send(listener.local_addr().unwrap()).unwrap();
                    wait_for_callback(&listener, "test-state").await?;
                    panic!("no browser callback expected");
                })
                .unwrap();
            let task = tokio::spawn(login);
            let address = waiting.await.unwrap();
            assert!(TcpListener::bind(address).await.is_err());
            let timeout = std::time::Duration::from_secs(2);
            if close_webview {
                drop(resources);
            } else {
                let pending = resources.take::<PendingLogin>(id).unwrap();
                tokio::time::timeout(timeout, pending.cancel())
                    .await
                    .unwrap();
                let _reopened = TcpListener::bind(address)
                    .await
                    .expect("port released on cancel");
            }
            let result = tokio::time::timeout(timeout, task).await.unwrap().unwrap();
            assert_eq!(result.unwrap_err(), LOGIN_SUPERSEDED);
            let _reopened = TcpListener::bind(address)
                .await
                .expect("port released on close");
        }
    }

    #[tokio::test]
    async fn stale_browser_callbacks_do_not_complete_or_abort_the_next_login() {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move { wait_for_callback(&listener, "new").await });
        for (query, status) in [
            ("state=old&code=stale", "400"),
            ("state=old&error=access_denied", "400"),
            ("code=missing-state", "400"),
            ("state=new&code=fresh", "200"),
        ] {
            let mut stream = tokio::net::TcpStream::connect(address).await.unwrap();
            let request = format!("GET /auth/callback?{query} HTTP/1.1\r\n\r\n");
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut response = String::new();
            stream.read_to_string(&mut response).await.unwrap();
            assert!(response.starts_with(&format!("HTTP/1.1 {status}")));
        }
        assert_eq!(task.await.unwrap().unwrap(), "fresh");
    }

    #[test]
    fn test_generate_pkce() {
        let pkce = generate_pkce();
        // Verifier should be 86 chars (64 bytes base64url encoded)
        assert_eq!(pkce.code_verifier.len(), 86);
        // Challenge should be 43 chars (32 bytes SHA256 base64url encoded)
        assert_eq!(pkce.code_challenge.len(), 43);
        // Verify the challenge matches the verifier
        let digest = Sha256::digest(pkce.code_verifier.as_bytes());
        let expected_challenge = URL_SAFE_NO_PAD.encode(digest);
        assert_eq!(pkce.code_challenge, expected_challenge);
    }

    #[test]
    fn test_generate_state() {
        let state = generate_state();
        assert_eq!(state.len(), 43); // 32 bytes base64url encoded
        // Each call should produce a different value
        let state2 = generate_state();
        assert_ne!(state, state2);
    }

    #[test]
    fn test_build_authorize_url() {
        let pkce = PkceCodes {
            code_verifier: "test_verifier".to_string(),
            code_challenge: "test_challenge".to_string(),
        };
        let state = "test_state";
        let url = build_authorize_url(&pkce, state);

        assert!(url.starts_with("https://auth.openai.com/oauth/authorize?"));
        assert!(url.contains("response_type=code"));
        assert!(url.contains("client_id=app_EMoamEEZ73f0CkXaXp7hrann"));
        assert!(url.contains("code_challenge=test_challenge"));
        assert!(url.contains("code_challenge_method=S256"));
        assert!(url.contains("state=test_state"));
    }

    #[test]
    fn test_settings_keys() {
        assert_eq!(
            settings_key_refresh("abc-123"),
            "openai_oauth_abc-123_refresh_token"
        );
        assert_eq!(
            settings_key_expires("abc-123"),
            "openai_oauth_abc-123_expires_at"
        );
    }

    #[test]
    fn jwt_identity_does_not_fall_back_to_provider_label() {
        let header = URL_SAFE_NO_PAD.encode(r#"{"alg":"RS256"}"#);
        let payload = URL_SAFE_NO_PAD.encode(r#"{"sub":"windowslive|user123"}"#);
        let token = format!("{}.{}.sig", header, payload);

        assert_eq!(extract_identity_from_jwt(&token), None);
        assert_eq!(
            extract_friendly_label_from_jwt(&token),
            Some("Microsoft 계정".to_string())
        );
    }

    #[test]
    fn detects_friendly_provider_labels_as_non_concrete_identity() {
        assert!(is_friendly_provider_label("Microsoft 계정"));
        assert!(!is_friendly_provider_label("user@example.com"));
    }
}

#[cfg(test)]
mod credential_tests {
    use super::*;
    use crate::services::credential_store::fake::FakeStore;
    use sqlx::sqlite::SqlitePoolOptions;

    const PROVIDER: &str = "provider-oauth";
    const LEGACY_ACCESS: &str = "fake-legacy-access-154";
    const LEGACY_REFRESH: &str = "fake-legacy-refresh-154";
    const NEW_ACCESS: &str = "fake-new-access-154";
    const NEW_REFRESH: &str = "fake-new-refresh-154";
    const GEMINI_KEY: &str = "fake-gemini-key-154";

    async fn read_setting(pool: &Pool<Sqlite>, key: &str) -> Result<Option<String>, String> {
        let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
        select_setting(&mut conn, key).await
    }

    async fn memory_pool() -> Pool<Sqlite> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("memory pool");
        sqlx::raw_sql(include_str!("../db/migrations/001_initial.sql"))
            .execute(&pool)
            .await
            .expect("initial migration");
        pool
    }

    fn providers_json(oauth_api_key: &str) -> String {
        serde_json::json!([
            {"id": PROVIDER, "type": "openai-oauth", "name": "ChatGPT", "baseUrl": "https://chatgpt.com", "apiKey": oauth_api_key},
            {"id": "provider-gemini", "type": "gemini", "name": "Gemini", "baseUrl": "", "apiKey": GEMINI_KEY}
        ])
        .to_string()
    }

    async fn put(pool: &Pool<Sqlite>, key: &str, value: &str) {
        sqlx::query("INSERT OR REPLACE INTO settings (key, value) VALUES (?, ?)")
            .bind(key)
            .bind(value)
            .execute(pool)
            .await
            .expect("seed setting");
    }

    async fn seed_legacy(pool: &Pool<Sqlite>, expires_at: u64) {
        put(pool, "llm_providers", &providers_json(LEGACY_ACCESS)).await;
        put(pool, &settings_key_refresh(PROVIDER), LEGACY_REFRESH).await;
        put(
            pool,
            &settings_key_expires(PROVIDER),
            &expires_at.to_string(),
        )
        .await;
    }

    async fn all_settings(pool: &Pool<Sqlite>) -> String {
        let rows: Vec<(String, String)> = sqlx::query_as("SELECT key, value FROM settings")
            .fetch_all(pool)
            .await
            .expect("read settings");
        rows.iter()
            .map(|(k, v)| format!("{k}={v}"))
            .collect::<Vec<_>>()
            .join("\n")
    }

    fn assert_no_secret(text: &str, secrets: &[&str]) {
        for secret in secrets {
            assert!(!text.contains(secret), "secret {secret} found in: {text}");
        }
    }

    fn stored(store: &FakeStore) -> Option<serde_json::Value> {
        stored_for(store, PROVIDER)
    }

    fn stored_for(store: &FakeStore, provider_id: &str) -> Option<serde_json::Value> {
        read_chunked(store, &credential_account(provider_id))
            .expect("read store")
            .map(|json| serde_json::from_str(&json).expect("stored json"))
    }

    async fn sign_in(
        store: &FakeStore,
        pool: &Pool<Sqlite>,
        provider_id: &str,
        tokens: &OAuthTokens,
    ) -> Result<(), OAuthError> {
        let ticket = begin_login_with(pool, provider_id).await?;
        complete_login_with(store, pool, provider_id, &ticket, tokens).await
    }

    fn tokens(access: &str, refresh: &str) -> OAuthTokens {
        OAuthTokens {
            access_token: access.to_string(),
            refresh_token: refresh.to_string(),
            expires_in: 3600,
            email: None,
        }
    }

    async fn expire(pool: &Pool<Sqlite>) {
        put(pool, &settings_key_expires(PROVIDER), "1").await;
    }

    fn new_tokens() -> OAuthTokens {
        OAuthTokens {
            access_token: NEW_ACCESS.to_string(),
            refresh_token: NEW_REFRESH.to_string(),
            expires_in: 3600,
            email: Some("user@example.com".to_string()),
        }
    }

    async fn no_refresh(_: String) -> Result<OAuthTokens, String> {
        panic!("refresh must not run while the access token is valid")
    }

    fn valid_until() -> u64 {
        now_epoch_secs() + 3600
    }

    #[tokio::test]
    async fn sign_in_stores_tokens_only_in_the_credential_store() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;

        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("store tokens");

        let entry = stored(&store).expect("store entry");
        assert_eq!(entry["access_token"], NEW_ACCESS);
        assert_eq!(entry["refresh_token"], NEW_REFRESH);
        let settings = all_settings(&pool).await;
        assert_no_secret(&settings, &[NEW_ACCESS, NEW_REFRESH]);
        assert!(
            settings.contains(GEMINI_KEY),
            "unrelated key lost: {settings}"
        );
        assert!(settings.contains(&settings_key_expires(PROVIDER)));
    }

    #[tokio::test]
    async fn migration_moves_legacy_secrets_after_a_verified_write() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        seed_legacy(&pool, valid_until()).await;

        let token = ensure_valid_token_with(&store, &pool, PROVIDER, no_refresh)
            .await
            .expect("migrated token");

        assert_eq!(token, LEGACY_ACCESS);
        let entry = stored(&store).expect("store entry");
        assert_eq!(entry["access_token"], LEGACY_ACCESS);
        assert_eq!(entry["refresh_token"], LEGACY_REFRESH);
        let settings = all_settings(&pool).await;
        assert_no_secret(&settings, &[LEGACY_ACCESS, LEGACY_REFRESH]);
        assert!(
            settings.contains(GEMINI_KEY),
            "unrelated key lost: {settings}"
        );
        assert!(
            settings.contains("\"name\":\"ChatGPT\""),
            "provider lost: {settings}"
        );
    }

    #[tokio::test]
    async fn failed_store_write_keeps_legacy_secrets_and_hides_them_from_errors() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        seed_legacy(&pool, valid_until()).await;
        let before = all_settings(&pool).await;

        for flag in [&store.fail_set, &store.drop_writes] {
            FakeStore::switch(flag, true);
            let error = ensure_valid_token_with(&store, &pool, PROVIDER, no_refresh)
                .await
                .expect_err("write failure must surface");
            FakeStore::switch(flag, false);

            assert!(matches!(error, OAuthError::Store(_)), "{error:?}");
            assert_no_secret(
                &format!("{error} {error:?}"),
                &[LEGACY_ACCESS, LEGACY_REFRESH],
            );
            assert!(store.is_empty());
            assert_eq!(all_settings(&pool).await, before);
        }
    }

    #[tokio::test]
    async fn locked_store_fails_closed_and_recovers_after_unlock() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        seed_legacy(&pool, valid_until()).await;
        let before = all_settings(&pool).await;
        FakeStore::switch(&store.locked, true);

        let error = ensure_valid_token_with(&store, &pool, PROVIDER, no_refresh)
            .await
            .expect_err("locked store must surface");

        assert!(matches!(
            error,
            OAuthError::Store(CredentialStoreError::Unavailable)
        ));
        assert_no_secret(
            &format!("{error} {error:?}"),
            &[LEGACY_ACCESS, LEGACY_REFRESH],
        );
        assert_eq!(all_settings(&pool).await, before);

        FakeStore::switch(&store.locked, false);
        let token = ensure_valid_token_with(&store, &pool, PROVIDER, no_refresh)
            .await
            .expect("token after unlock");
        assert_eq!(token, LEGACY_ACCESS);
        assert_no_secret(&all_settings(&pool).await, &[LEGACY_ACCESS, LEGACY_REFRESH]);
    }

    #[tokio::test]
    async fn locked_store_blocks_sign_in_without_writing_settings() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        FakeStore::switch(&store.locked, true);

        let ticket = begin_login_with(&pool, PROVIDER).await.expect("begin");
        let error = complete_login_with(&store, &pool, PROVIDER, &ticket, &new_tokens())
            .await
            .expect_err("locked store must surface");

        assert_no_secret(&error.to_string(), &[NEW_ACCESS, NEW_REFRESH]);
        assert_no_secret(&all_settings(&pool).await, &[NEW_ACCESS, NEW_REFRESH]);
        assert!(read_setting(&pool, &settings_key_expires(PROVIDER))
            .await
            .unwrap()
            .is_none());
    }

    #[tokio::test]
    async fn credentials_survive_a_restart() {
        let dir = std::env::temp_dir().join(format!("transnovel-154-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url = format!("sqlite:{}", dir.join("novels.db").display());
        let store = FakeStore::default();

        let first = SqlitePoolOptions::new()
            .connect_with(crate::db::sqlite_connect_options(&url).expect("options"))
            .await
            .expect("first pool");
        sqlx::raw_sql(include_str!("../db/migrations/001_initial.sql"))
            .execute(&first)
            .await
            .expect("initial migration");
        put(&first, "llm_providers", &providers_json("")).await;
        sign_in(&store, &first, PROVIDER, &new_tokens())
            .await
            .expect("sign in");
        first.close().await;

        let second = SqlitePoolOptions::new()
            .connect_with(crate::db::sqlite_connect_options(&url).expect("options"))
            .await
            .expect("second pool");
        let token = ensure_valid_token_with(&store, &second, PROVIDER, no_refresh).await;
        let settings = all_settings(&second).await;
        second.close().await;
        std::fs::remove_dir_all(&dir).expect("remove temp dir");

        assert_eq!(token.expect("token after restart"), NEW_ACCESS);
        assert_no_secret(&settings, &[NEW_ACCESS, NEW_REFRESH]);
    }

    #[tokio::test]
    async fn refresh_rotates_tokens_in_the_store() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("sign in");
        put(&pool, &settings_key_expires(PROVIDER), "1").await;

        let token = ensure_valid_token_with(&store, &pool, PROVIDER, |refresh_token| async move {
            assert_eq!(refresh_token, NEW_REFRESH);
            Ok(OAuthTokens {
                access_token: "fake-rotated-access-154".to_string(),
                refresh_token: "fake-rotated-refresh-154".to_string(),
                expires_in: 3600,
                email: None,
            })
        })
        .await
        .expect("refreshed token");

        assert_eq!(token, "fake-rotated-access-154");
        let entry = stored(&store).expect("store entry");
        assert_eq!(entry["refresh_token"], "fake-rotated-refresh-154");
        let settings = all_settings(&pool).await;
        assert_no_secret(
            &settings,
            &["fake-rotated-access-154", "fake-rotated-refresh-154"],
        );
        let expires: u64 = read_setting(&pool, &settings_key_expires(PROVIDER))
            .await
            .unwrap()
            .unwrap()
            .parse()
            .unwrap();
        assert!(expires > now_epoch_secs());
    }

    #[tokio::test]
    async fn refresh_with_a_failing_store_does_not_fall_back_to_settings() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("sign in");
        put(&pool, &settings_key_expires(PROVIDER), "1").await;
        FakeStore::switch(&store.fail_set, true);

        let error = ensure_valid_token_with(&store, &pool, PROVIDER, |_| async {
            Ok(OAuthTokens {
                access_token: "fake-rotated-access-154".to_string(),
                refresh_token: "fake-rotated-refresh-154".to_string(),
                expires_in: 3600,
                email: None,
            })
        })
        .await
        .expect_err("store failure must surface");

        assert!(matches!(error, OAuthError::Store(_)));
        assert_no_secret(
            &error.to_string(),
            &["fake-rotated-access-154", "fake-rotated-refresh-154"],
        );
        assert_no_secret(
            &all_settings(&pool).await,
            &[
                "fake-rotated-access-154",
                "fake-rotated-refresh-154",
                NEW_REFRESH,
            ],
        );
    }

    #[tokio::test]
    async fn refresh_failure_message_hides_the_refresh_token() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("sign in");
        put(&pool, &settings_key_expires(PROVIDER), "1").await;

        let error = ensure_valid_token_with(&store, &pool, PROVIDER, |refresh_token| async move {
            Err(format!(
                "토큰 갱신 실패 (400): invalid_grant {refresh_token}"
            ))
        })
        .await
        .expect_err("refresh failure");

        assert!(matches!(error, OAuthError::Auth(_)));
        assert_no_secret(&error.to_string(), &[NEW_REFRESH]);
        assert!(error.to_string().contains("invalid_grant"));
    }

    #[tokio::test]
    async fn oauth_reads_and_sign_out_leave_unrelated_provider_keys_untouched() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        let providers = providers_json("");
        put(&pool, "llm_providers", &providers).await;
        let id = "provider-gemini";
        assert!(ensure_valid_token_with(&store, &pool, id, no_refresh)
            .await
            .is_err());
        assert!(store.is_empty(), "a non-OAuth API key was migrated");
        sign_out_with(&store, &pool, id).await.unwrap();
        assert_eq!(
            read_setting(&pool, "llm_providers").await.unwrap(),
            Some(providers)
        );
    }

    #[tokio::test]
    async fn sign_out_removes_the_store_entry_and_settings_rows() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("sign in");

        FakeStore::switch(&store.fail_delete, true);
        sign_out_with(&store, &pool, PROVIDER)
            .await
            .expect_err("delete failure must surface");
        assert!(stored(&store).is_some());
        assert!(all_settings(&pool)
            .await
            .contains(&settings_key_expires(PROVIDER)));

        FakeStore::switch(&store.fail_delete, false);
        sign_out_with(&store, &pool, PROVIDER)
            .await
            .expect("sign out");

        assert!(store.is_empty(), "left: {:?}", store.values());
        let settings = all_settings(&pool).await;
        assert_no_secret(&settings, &[NEW_ACCESS, NEW_REFRESH, "user@example.com"]);
        assert!(!settings.contains(&settings_key_expires(PROVIDER)));
        assert!(settings.contains(GEMINI_KEY));
    }

    #[tokio::test]
    async fn sign_out_keeps_db_references_until_the_store_entry_is_gone() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("sign in");
        let before = all_settings(&pool).await;

        // A keychain delete can report success and leave the item in place.
        FakeStore::switch(&store.ignore_deletes, true);
        let error = sign_out_with(&store, &pool, PROVIDER)
            .await
            .expect_err("false success must surface");
        assert_no_secret(&error, &[NEW_ACCESS, NEW_REFRESH]);
        let marked = format!("{before}\n{}=1", settings_key_deleting(PROVIDER));
        let mut after: Vec<_> = all_settings(&pool)
            .await
            .lines()
            .map(str::to_string)
            .collect();
        let mut expected: Vec<_> = marked.lines().map(str::to_string).collect();
        after.sort();
        expected.sort();
        assert_eq!(after, expected, "only the deletion marker may be added");
        assert!(stored(&store).is_some());

        FakeStore::switch(&store.locked, true);
        sign_out_with(&store, &pool, PROVIDER)
            .await
            .expect_err("locked store must surface");
        assert!(all_settings(&pool)
            .await
            .contains(&settings_key_expires(PROVIDER)));

        let restarted = store.reopen();
        sign_out_with(&restarted, &pool, PROVIDER)
            .await
            .expect("retry after restart");
        assert!(restarted.is_empty(), "left: {:?}", restarted.values());
        assert!(!all_settings(&pool)
            .await
            .contains(&settings_key_expires(PROVIDER)));
    }

    #[tokio::test]
    async fn delete_all_credentials_covers_listed_and_orphaned_providers() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("sign in");
        // The orphan signed in while it was a saved provider, then left `llm_providers`.
        let with_orphan = serde_json::json!([
            {"id": PROVIDER, "type": "openai-oauth", "apiKey": ""},
            {"id": "provider-orphan", "type": "openai-oauth", "apiKey": ""}
        ])
        .to_string();
        put(&pool, "llm_providers", &with_orphan).await;
        sign_in(
            &store,
            &pool,
            "provider-orphan",
            &tokens("fake-orphan-access-154", "fake-orphan-refresh-154"),
        )
        .await
        .expect("orphan sign in");
        put(&pool, "llm_providers", &providers_json("")).await;

        FakeStore::matching(&store.fail_delete_matching, Some("provider-orphan"));
        delete_all_credentials_with(&store, &pool)
            .await
            .expect_err("partial failure must surface");
        FakeStore::matching(&store.fail_delete_matching, None);
        assert!(stored_for(&store, "provider-orphan").is_some());
        assert!(all_settings(&pool)
            .await
            .contains(&settings_key_expires("provider-orphan")));

        FakeStore::switch(&store.ignore_deletes, true);
        delete_all_credentials_with(&store, &pool)
            .await
            .expect_err("false success must surface");
        FakeStore::switch(&store.ignore_deletes, false);
        assert!(all_settings(&pool)
            .await
            .contains(&settings_key_expires("provider-orphan")));

        delete_all_credentials_with(&store.reopen(), &pool)
            .await
            .expect("delete all");
        assert!(store.is_empty(), "left: {:?}", store.values());
    }

    #[tokio::test]
    async fn refresh_finishing_after_sign_out_or_reset_does_not_restore_credentials() {
        for reset in [false, true] {
            let pool = memory_pool().await;
            let store = FakeStore::default();
            put(&pool, "llm_providers", &providers_json("")).await;
            sign_in(&store, &pool, PROVIDER, &new_tokens())
                .await
                .expect("sign in");
            expire(&pool).await;
            let (s, p) = (&store, &pool);

            let error = ensure_valid_token_with(s, p, PROVIDER, move |_| async move {
                if reset {
                    delete_all_credentials_with(s, p).await.expect("reset");
                } else {
                    sign_out_with(s, p, PROVIDER).await.expect("sign out");
                }
                Ok(tokens("fake-late-access-154", "fake-late-refresh-154"))
            })
            .await
            .expect_err("a refresh after sign-out must not succeed");

            assert!(matches!(error, OAuthError::Auth(_)), "{error:?}");
            assert!(store.is_empty(), "restored: {:?}", store.values());
            let settings = all_settings(&pool).await;
            assert_no_secret(
                &settings,
                &["fake-late-access-154", "fake-late-refresh-154"],
            );
            assert!(
                !settings.contains(&settings_key_expires(PROVIDER)),
                "{settings}"
            );
        }
    }

    #[tokio::test]
    async fn login_finishing_after_sign_out_reset_or_a_newer_login_is_discarded() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;

        let stale = begin_login_with(&pool, PROVIDER).await.expect("begin");
        sign_out_with(&store, &pool, PROVIDER)
            .await
            .expect("sign out");
        complete_login_with(&store, &pool, PROVIDER, &stale, &new_tokens())
            .await
            .expect_err("login after sign-out");
        assert!(store.is_empty(), "stored: {:?}", store.values());

        let older = begin_login_with(&pool, PROVIDER)
            .await
            .expect("begin older");
        let newer = begin_login_with(&pool, PROVIDER)
            .await
            .expect("begin newer");
        complete_login_with(&store, &pool, PROVIDER, &newer, &new_tokens())
            .await
            .expect("newer login");
        complete_login_with(
            &store,
            &pool,
            PROVIDER,
            &older,
            &tokens("fake-old-access-154", "fake-old-refresh-154"),
        )
        .await
        .expect_err("older login");
        assert_eq!(stored(&store).unwrap()["refresh_token"], NEW_REFRESH);

        let pending = begin_login_with(&pool, PROVIDER).await.expect("begin");
        delete_all_credentials_with(&store, &pool)
            .await
            .expect("reset credentials");
        complete_login_with(
            &store,
            &pool,
            PROVIDER,
            &pending,
            &tokens("fake-reset-access-154", "fake-reset-refresh-154"),
        )
        .await
        .expect_err("login after reset");
        assert!(store.is_empty(), "stored: {:?}", store.values());
    }

    #[tokio::test]
    async fn concurrent_refresh_keeps_the_pair_that_was_stored_first() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("sign in");
        expire(&pool).await;
        let (s, p) = (&store, &pool);

        let token = ensure_valid_token_with(s, p, PROVIDER, move |refresh_token| async move {
            assert_eq!(refresh_token, NEW_REFRESH);
            let winner = ensure_valid_token_with(s, p, PROVIDER, move |_| async move {
                Ok(tokens("fake-winner-access-154", "fake-winner-refresh-154"))
            })
            .await
            .expect("winner refresh");
            assert_eq!(winner, "fake-winner-access-154");
            Ok(tokens("fake-loser-access-154", "fake-loser-refresh-154"))
        })
        .await
        .expect("the slower refresh returns the stored pair");

        assert_eq!(token, "fake-winner-access-154");
        assert_eq!(
            stored(&store).unwrap()["refresh_token"],
            "fake-winner-refresh-154"
        );
    }

    #[tokio::test]
    async fn concurrent_refresh_preserves_new_access_when_refresh_token_is_unchanged() {
        for failed in [false, true] {
            let pool = memory_pool().await;
            let store = FakeStore::default();
            put(&pool, "llm_providers", &providers_json("")).await;
            sign_in(&store, &pool, PROVIDER, &new_tokens())
                .await
                .unwrap();
            expire(&pool).await;
            let (s, p) = (&store, &pool);
            let token = ensure_valid_token_with(s, p, PROVIDER, move |_| async move {
                ensure_valid_token_with(s, p, PROVIDER, |_| async {
                    Ok(tokens("first-access-154", NEW_REFRESH))
                })
                .await
                .unwrap();
                if failed {
                    Err("late rejection".into())
                } else {
                    Ok(tokens("late-access-154", NEW_REFRESH))
                }
            })
            .await
            .unwrap();
            assert_eq!(token, "first-access-154");
            assert_eq!(stored(&store).unwrap()["access_token"], "first-access-154");
        }
    }

    #[tokio::test]
    async fn rotation_failure_after_a_concurrent_refresh_uses_the_stored_pair() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("sign in");
        expire(&pool).await;
        let (s, p) = (&store, &pool);

        let token = ensure_valid_token_with(s, p, PROVIDER, move |_| async move {
            ensure_valid_token_with(s, p, PROVIDER, move |_| async move {
                Ok(tokens("fake-winner-access-154", "fake-winner-refresh-154"))
            })
            .await
            .expect("winner refresh");
            Err("토큰 갱신 실패 (400 Bad Request): invalid_grant".to_string())
        })
        .await
        .expect("rotation failure resolved by the stored pair");

        assert_eq!(token, "fake-winner-access-154");
    }

    async fn block_legacy_cleanup(pool: &Pool<Sqlite>, on: bool) {
        let sql = if on {
            "CREATE TRIGGER block_legacy_cleanup BEFORE DELETE ON settings
             WHEN OLD.key = 'openai_oauth_provider-oauth_refresh_token'
             BEGIN SELECT RAISE(ABORT, 'injected cleanup failure'); END;"
        } else {
            "DROP TRIGGER block_legacy_cleanup"
        };
        sqlx::raw_sql(sql).execute(pool).await.expect("trigger");
    }

    #[tokio::test]
    async fn failed_legacy_cleanup_never_replaces_a_newer_stored_pair() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        seed_legacy(&pool, valid_until()).await;
        block_legacy_cleanup(&pool, true).await;

        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect_err("cleanup failure must surface");
        assert_eq!(stored(&store).unwrap()["refresh_token"], NEW_REFRESH);

        block_legacy_cleanup(&pool, false).await;
        let restarted = store.reopen();
        let token = ensure_valid_token_with(&restarted, &pool, PROVIDER, no_refresh)
            .await
            .expect("token after restart");

        assert_eq!(token, NEW_ACCESS);
        assert_eq!(stored(&restarted).unwrap()["refresh_token"], NEW_REFRESH);
        assert_no_secret(&all_settings(&pool).await, &[LEGACY_ACCESS, LEGACY_REFRESH]);
    }

    #[tokio::test]
    async fn refresh_uses_the_stored_pair_when_legacy_rows_were_left_behind() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("sign in");
        // An earlier run stored the new pair, then failed to remove the old rows.
        put(&pool, "llm_providers", &providers_json(LEGACY_ACCESS)).await;
        put(&pool, &settings_key_refresh(PROVIDER), LEGACY_REFRESH).await;
        expire(&pool).await;

        let token = ensure_valid_token_with(
            &store.reopen(),
            &pool,
            PROVIDER,
            |refresh_token| async move {
                assert_eq!(
                    refresh_token, NEW_REFRESH,
                    "refresh used a stale legacy token"
                );
                Ok(tokens(
                    "fake-rotated-access-154",
                    "fake-rotated-refresh-154",
                ))
            },
        )
        .await
        .expect("refresh");

        assert_eq!(token, "fake-rotated-access-154");
        assert_no_secret(
            &all_settings(&pool).await,
            &[LEGACY_ACCESS, LEGACY_REFRESH, "fake-rotated-refresh-154"],
        );
    }

    #[tokio::test]
    async fn windows_sized_pair_signs_in_and_recovers_from_a_partial_write() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        store
            .max_entry_bytes
            .store(2560, std::sync::atomic::Ordering::SeqCst);
        put(&pool, "llm_providers", &providers_json("")).await;
        let jwt = format!("eyJ.{}.sig", "j".repeat(2492));
        assert_eq!(jwt.len(), 2500);
        let refresh = "r".repeat(64);
        sign_in(&store, &pool, PROVIDER, &tokens(&jwt, &refresh))
            .await
            .expect("sign in");
        assert!(store.values().iter().all(|(_, v)| v.len() <= 2560));
        assert_no_secret(&all_settings(&pool).await, &[&jwt, &refresh]);

        expire(&pool).await;
        let rotated = jwt.replace('j', "k");
        let next = tokens(&rotated, &"s".repeat(64));
        FakeStore::matching(&store.fail_set_matching, Some(":1"));
        let error = ensure_valid_token_with(&store, &pool, PROVIDER, {
            let next = next.clone();
            move |_| async move { Ok(next) }
        })
        .await
        .expect_err("partial write");
        assert!(matches!(error, OAuthError::Store(_)), "{error:?}");
        assert_no_secret(&error.to_string(), &[&jwt, &rotated]);
        assert_no_secret(&all_settings(&pool).await, &[&jwt, &rotated, &refresh]);
        assert_eq!(stored(&store).unwrap()["access_token"], jwt.as_str());

        let restarted = store.reopen();
        let token = ensure_valid_token_with(&restarted, &pool, PROVIDER, {
            let refresh = refresh.clone();
            move |used| async move {
                assert_eq!(used, refresh);
                Ok(next)
            }
        })
        .await
        .expect("retry after restart");
        assert_eq!(token, rotated);
        assert_eq!(
            stored(&restarted).unwrap()["access_token"],
            rotated.as_str()
        );
        assert!(restarted.values().iter().all(|(_, v)| !v.contains("jjjj")));
    }

    #[test]
    fn frontend_provider_writes_cannot_change_oauth_api_keys() {
        let incoming = serde_json::json!([
            {"id": PROVIDER, "type": "openai-oauth", "apiKey": "fake-stale-access-154"},
            {"id": "provider-new", "type": "openai-oauth", "apiKey": "fake-other-154"},
            {"id": "provider-gemini", "type": "gemini", "apiKey": "fake-gemini-new-154"}
        ])
        .to_string();

        let kept = preserve_oauth_api_keys(&incoming, Some(&providers_json("")));
        let kept: Vec<serde_json::Value> = serde_json::from_str(&kept).expect("json");

        assert_eq!(kept[0]["apiKey"], "");
        assert_eq!(kept[1]["apiKey"], "");
        assert_eq!(kept[2]["apiKey"], "fake-gemini-new-154");

        let legacy = preserve_oauth_api_keys(&incoming, Some(&providers_json(LEGACY_ACCESS)));
        assert!(
            legacy.contains(LEGACY_ACCESS),
            "unmigrated value must stay: {legacy}"
        );
        assert_eq!(preserve_oauth_api_keys("not json", None), "not json");
    }

    #[tokio::test]
    async fn reset_leaves_no_legacy_secret_to_migrate_before_settings_are_deleted() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        seed_legacy(&pool, valid_until()).await;

        delete_all_credentials_with(&store, &pool)
            .await
            .expect("credential reset");
        // reset_all deletes the settings table later; a token read can run in between.
        let result = ensure_valid_token_with(&store, &pool, PROVIDER, no_refresh).await;

        assert!(
            result.is_err(),
            "reset credentials still usable: {result:?}"
        );
        assert!(
            store.is_empty(),
            "migrated after reset: {:?}",
            store.values()
        );
        assert_no_secret(&all_settings(&pool).await, &[LEGACY_ACCESS, LEGACY_REFRESH]);
    }

    /// File database with a short busy timeout, so a writer blocked by the credential lock fails
    /// fast instead of waiting five seconds.
    async fn shared_pool() -> (Pool<Sqlite>, std::path::PathBuf) {
        let dir = std::env::temp_dir().join(format!("transnovel-154-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let url = format!("sqlite:{}", dir.join("novels.db").display());
        let options = crate::db::sqlite_connect_options(&url)
            .expect("options")
            .busy_timeout(std::time::Duration::from_millis(200));
        let pool = SqlitePoolOptions::new()
            .max_connections(4)
            .connect_with(options)
            .await
            .expect("pool");
        sqlx::raw_sql(include_str!("../db/migrations/001_initial.sql"))
            .execute(&pool)
            .await
            .expect("initial migration");
        put(&pool, "llm_providers", &providers_json("")).await;
        (pool, dir)
    }

    /// Runs a sign-in from another client while the reader is inside the credential store.
    fn sign_in_during_read(
        store: &FakeStore,
        pool: &Pool<Sqlite>,
        account: &str,
        ticket: String,
        tokens: OAuthTokens,
    ) -> std::sync::Arc<std::sync::Mutex<Option<bool>>> {
        let outcome = std::sync::Arc::new(std::sync::Mutex::new(None));
        let (writer, writer_pool, seen) = (store.reopen(), pool.clone(), outcome.clone());
        store.after_get(account, move || {
            let stored = tokio::task::block_in_place(|| {
                tokio::runtime::Handle::current().block_on(complete_login_with(
                    &writer,
                    &writer_pool,
                    PROVIDER,
                    &ticket,
                    &tokens,
                ))
            });
            *seen.lock().unwrap() = Some(stored.is_ok());
        });
        outcome
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn token_read_never_sees_a_manifest_whose_chunks_were_replaced() {
        let (pool, dir) = shared_pool().await;
        let store = FakeStore::default();
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("sign in");
        let ticket = begin_login_with(&pool, PROVIDER).await.expect("begin");
        let outcome = sign_in_during_read(
            &store,
            &pool,
            &credential_account(PROVIDER),
            ticket,
            tokens("fake-other-access-154", "fake-other-refresh-154"),
        );

        let token = ensure_valid_token_with(&store, &pool, PROVIDER, no_refresh).await;
        pool.close().await;
        std::fs::remove_dir_all(&dir).expect("remove temp dir");

        assert_eq!(
            *outcome.lock().unwrap(),
            Some(false),
            "the concurrent sign-in must wait for the read to finish"
        );
        assert_eq!(token.expect("coherent read"), NEW_ACCESS);
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn token_read_never_pairs_an_old_token_with_a_new_expiry() {
        let (pool, dir) = shared_pool().await;
        let store = FakeStore::default();
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("sign in");
        expire(&pool).await;
        let ticket = begin_login_with(&pool, PROVIDER).await.expect("begin");
        let last_chunk = format!("{}:a:0", credential_account(PROVIDER));
        let outcome = sign_in_during_read(
            &store,
            &pool,
            &last_chunk,
            ticket,
            tokens("fake-other-access-154", "fake-other-refresh-154"),
        );

        let token = ensure_valid_token_with(&store, &pool, PROVIDER, |_| async {
            Ok(tokens(
                "fake-rotated-access-154",
                "fake-rotated-refresh-154",
            ))
        })
        .await;
        pool.close().await;
        std::fs::remove_dir_all(&dir).expect("remove temp dir");

        assert_eq!(
            *outcome.lock().unwrap(),
            Some(false),
            "the concurrent sign-in must wait for the read to finish"
        );
        let token = token.expect("token");
        assert_ne!(
            token, NEW_ACCESS,
            "expired token returned with the new expiry"
        );
    }

    #[tokio::test]
    async fn partial_sign_out_never_brings_legacy_secrets_back() {
        // Case 1: a stored pair with legacy rows left behind; the chunk delete fails after the
        // manifest is gone.
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("sign in");
        put(&pool, "llm_providers", &providers_json(LEGACY_ACCESS)).await;
        put(&pool, &settings_key_refresh(PROVIDER), LEGACY_REFRESH).await;
        FakeStore::matching(&store.fail_delete_matching, Some(":a:0"));
        sign_out_with(&store, &pool, PROVIDER)
            .await
            .expect_err("partial delete must surface");

        let restarted = store.reopen();
        let result = ensure_valid_token_with(&restarted, &pool, PROVIDER, no_refresh).await;
        assert!(
            result.is_err(),
            "signed-out credentials came back: {result:?}"
        );
        assert_no_secret(&all_settings(&pool).await, &[LEGACY_ACCESS, LEGACY_REFRESH]);
        assert!(stored(&restarted).is_none());

        sign_out_with(&restarted, &pool, PROVIDER)
            .await
            .expect("retry after restart");
        assert!(restarted.is_empty(), "left: {:?}", restarted.values());
        let settings = all_settings(&pool).await;
        assert!(
            !settings.contains("openai_oauth_provider-oauth_"),
            "{settings}"
        );

        // Case 2: legacy rows only; the store delete fails outright.
        let pool = memory_pool().await;
        let store = FakeStore::default();
        seed_legacy(&pool, valid_until()).await;
        FakeStore::switch(&store.fail_delete, true);
        sign_out_with(&store, &pool, PROVIDER)
            .await
            .expect_err("delete failure must surface");
        let restarted = store.reopen();
        let result = ensure_valid_token_with(&restarted, &pool, PROVIDER, no_refresh).await;
        assert!(
            result.is_err(),
            "signed-out legacy credentials came back: {result:?}"
        );
        assert!(restarted.is_empty(), "migrated: {:?}", restarted.values());
        assert_no_secret(&all_settings(&pool).await, &[LEGACY_ACCESS, LEGACY_REFRESH]);
    }

    #[tokio::test]
    async fn token_endpoint_errors_show_only_status_and_error_code() {
        use crate::services::mock_http::{reveals, serve_once};
        const BODY_SECRET: &str = "fake-endpoint-echo-154";
        let cases = [
            (
                400,
                "application/json",
                format!(
                    r#"{{"error":"invalid_grant","error_description":"refresh token {BODY_SECRET} revoked"}}"#
                ),
                Some("invalid_grant"),
            ),
            (
                500,
                "text/html",
                format!("<html>{BODY_SECRET}</html>"),
                None,
            ),
            (
                200,
                "application/json",
                format!(r#"{{"error":"invalid_grant","error_description":"{BODY_SECRET}"}}"#),
                Some("invalid_grant"),
            ),
            (
                200,
                "application/json",
                format!(r#"{{"error":"{BODY_SECRET} <b>","access_token":"x"}}"#),
                None,
            ),
            (200, "text/plain", format!("not json {BODY_SECRET}"), None),
        ];
        for (status, content_type, body, code) in cases {
            let (base, _request) = serve_once(status, content_type, &body).await;
            let refresh_error = refresh_access_token_at(
                reqwest::Client::builder().no_proxy(),
                &format!("{base}/oauth/token"),
                "fake-sent-refresh-154",
            )
            .await
            .expect_err("refresh failure");

            let (base, _request) = serve_once(status, content_type, &body).await;
            let pkce = PkceCodes {
                code_verifier: "fake-verifier-154".to_string(),
                code_challenge: "fake-challenge-154".to_string(),
            };
            let exchange_error = exchange_code_for_tokens_at(
                reqwest::Client::builder().no_proxy(),
                &format!("{base}/oauth/token"),
                "fake-code-154",
                &pkce,
            )
            .await
            .expect_err("exchange failure");

            for error in [&refresh_error, &exchange_error] {
                for secret in [
                    BODY_SECRET,
                    "fake-sent-refresh-154",
                    "fake-verifier-154",
                    "fake-code-154",
                ] {
                    assert!(!reveals(error, secret), "{status} {body}: {error}");
                }
                if let Some(code) = code {
                    assert!(error.contains(code), "lost error code: {error}");
                }
            }
        }
    }

    #[tokio::test]
    async fn rotated_pair_lost_after_server_rotation_recovers_by_signing_in_again() {
        use crate::services::mock_http::{reveals, serve_once};
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .expect("sign in");
        expire(&pool).await;

        // The token endpoint rotates: it accepts the stored refresh token once, then revokes it.
        let rotation = tokens("fake-rotated-access-154", "fake-rotated-refresh-154");
        FakeStore::switch(&store.fail_set, true);
        let error =
            ensure_valid_token_with(
                &store,
                &pool,
                PROVIDER,
                move |_| async move { Ok(rotation) },
            )
            .await
            .expect_err("rotated pair could not be stored");
        FakeStore::switch(&store.fail_set, false);
        assert!(matches!(error, OAuthError::Store(_)), "{error:?}");
        assert_eq!(stored(&store).unwrap()["refresh_token"], NEW_REFRESH);
        assert_no_secret(
            &all_settings(&pool).await,
            &[
                "fake-rotated-access-154",
                "fake-rotated-refresh-154",
                NEW_REFRESH,
            ],
        );

        let revoked = format!(
            r#"{{"error":"invalid_grant","error_description":"Refresh token {NEW_REFRESH} was revoked"}}"#
        );
        let (base, _request) = serve_once(400, "application/json", &revoked).await;
        let url = format!("{base}/oauth/token");
        let error = ensure_valid_token_with(
            &store.reopen(),
            &pool,
            PROVIDER,
            |refresh_token| async move {
                refresh_access_token_at(reqwest::Client::builder().no_proxy(), &url, &refresh_token)
                    .await
            },
        )
        .await
        .expect_err("revoked refresh token");
        assert!(
            matches!(error, OAuthError::Auth(_)),
            "status must ask for sign-in: {error:?}"
        );
        assert!(!reveals(&error.to_string(), NEW_REFRESH), "{error}");
        assert!(error.to_string().contains("invalid_grant"), "{error}");
        assert_no_secret(&all_settings(&pool).await, &[NEW_REFRESH, NEW_ACCESS]);

        sign_in(
            &store,
            &pool,
            PROVIDER,
            &tokens("fake-relogin-access-154", "fake-relogin-refresh-154"),
        )
        .await
        .expect("sign in again");
        let token = ensure_valid_token_with(&store.reopen(), &pool, PROVIDER, no_refresh)
            .await
            .expect("token after sign-in");
        assert_eq!(token, "fake-relogin-access-154");
    }

    #[tokio::test]
    async fn settings_edits_preserve_only_the_current_oauth_credentials() {
        let pool = memory_pool().await;
        let initial = serde_json::json!([
            {"id":"p", "type":"openai-oauth", "apiKey":"current"},
            {"id":"other", "type":"custom", "baseUrl":"https://example.invalid", "apiKey":"original"},
            {"id":"deleted", "type":"openai-oauth", "apiKey":"removed"}
        ]);
        put(&pool, "llm_providers", &initial.to_string()).await;
        let edits = serde_json::json!([
            {"id":"other", "type":"custom", "baseUrl":"https://example.invalid", "apiKey":"edited"},
            {"id":"p", "type":"openai-oauth", "apiKey":"stale", "name":"renamed"},
            {"id":"added", "type":"openai-oauth", "apiKey":""}
        ]);
        crate::commands::settings::set_setting_with_pool(
            &pool,
            "llm_providers",
            &edits.to_string(),
        )
        .await
        .unwrap();
        let saved = read_setting(&pool, "llm_providers").await.unwrap().unwrap();
        let saved: Vec<serde_json::Value> = serde_json::from_str(&saved).unwrap();
        assert_eq!(saved.len(), 3);
        assert_eq!(saved[0]["apiKey"], "edited");
        assert_eq!(saved[1]["apiKey"], "current");
        assert_eq!(saved[1]["name"], "renamed");
        assert_eq!(saved[2]["id"], "added");
        assert_eq!(saved[2]["apiKey"], "");
    }

    #[tokio::test]
    async fn failed_settings_write_keeps_the_rotated_pair_and_the_next_refresh_uses_it() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .unwrap();
        expire(&pool).await;
        let before = all_settings(&pool).await;
        sqlx::query(
            "CREATE TRIGGER reject_expiry BEFORE UPDATE ON settings
             WHEN NEW.key LIKE '%_expires_at' BEGIN SELECT RAISE(ABORT, 'write failed'); END",
        )
        .execute(&pool)
        .await
        .unwrap();

        ensure_valid_token_with(&store, &pool, PROVIDER, |_| async {
            Ok(tokens("fake-access-2", "fake-refresh-2"))
        })
        .await
        .expect_err("the settings write fails");
        assert_eq!(all_settings(&pool).await, before);
        // The provider has revoked the older refresh token already.
        assert_eq!(stored(&store).unwrap()["refresh_token"], "fake-refresh-2");

        sqlx::query("DROP TRIGGER reject_expiry")
            .execute(&pool)
            .await
            .unwrap();
        let token = ensure_valid_token_with(&store, &pool, PROVIDER, |used| async move {
            assert_eq!(used, "fake-refresh-2");
            Ok(tokens("fake-access-3", "fake-refresh-3"))
        })
        .await
        .unwrap();
        assert_eq!(token, "fake-access-3");
    }

    #[tokio::test]
    async fn a_dropped_caller_does_not_abandon_a_refresh_and_the_next_caller_waits_for_it() {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &new_tokens())
            .await
            .unwrap();
        expire(&pool).await;

        let (sent, request) = tokio::sync::oneshot::channel();
        let (answer, answered) = tokio::sync::oneshot::channel::<()>();
        let caller = tokio::spawn(ensure_valid_token_detached(
            store.reopen(),
            pool.clone(),
            PROVIDER.to_string(),
            |_| async move {
                sent.send(()).unwrap();
                answered.await.unwrap();
                Ok(tokens("fake-access-2", "fake-refresh-2"))
            },
        ));
        request.await.unwrap();
        caller.abort();
        assert!(caller.await.unwrap_err().is_cancelled());

        let next = tokio::spawn(ensure_valid_token_detached(
            store.reopen(),
            pool.clone(),
            PROVIDER.to_string(),
            no_refresh,
        ));
        tokio::time::sleep(std::time::Duration::from_millis(50)).await;
        assert!(!next.is_finished());
        answer.send(()).unwrap();

        assert_eq!(next.await.unwrap().unwrap(), "fake-access-2");
        assert_eq!(stored(&store).unwrap()["refresh_token"], "fake-refresh-2");
    }

    const EMAIL_A: &str = "a@example.com";
    const EMAIL_B: &str = "b@example.com";

    /// Signs in with the token pair `access`, `fake-refresh-179` and no email, so the identity has
    /// to be fetched.
    async fn signed_in_without_email(access: &str) -> (Pool<Sqlite>, FakeStore) {
        let pool = memory_pool().await;
        let store = FakeStore::default();
        put(&pool, "llm_providers", &providers_json("")).await;
        sign_in(&store, &pool, PROVIDER, &tokens(access, "fake-refresh-179"))
            .await
            .expect("sign in");
        (pool, store)
    }

    async fn cached_email(pool: &Pool<Sqlite>) -> Option<String> {
        read_setting(pool, &settings_key_email(PROVIDER))
            .await
            .unwrap()
    }

    fn signed_in_as(email: &str) -> OAuthAccount {
        OAuthAccount::SignedIn {
            email: Some(email.to_string()),
        }
    }

    #[tokio::test]
    async fn identity_response_after_a_sign_in_with_another_account_is_discarded() {
        // The second sign-in returns its email, or leaves it to the identity request.
        for email_of_b in [Some(EMAIL_B.to_string()), None] {
            let (pool, store) = signed_in_without_email("fake-access-a-179").await;
            let (s, p, email_of_b) = (&store, &pool, &email_of_b);

            let account = get_or_fetch_email_with(
                s,
                p,
                PROVIDER,
                "fake-access-a-179".to_string(),
                |token| async move {
                    if token == "fake-access-b-179" {
                        return Some(EMAIL_B.to_string());
                    }
                    let b = OAuthTokens {
                        email: email_of_b.clone(),
                        ..tokens("fake-access-b-179", "fake-refresh-b-179")
                    };
                    sign_in(s, p, PROVIDER, &b).await.expect("sign in with B");
                    Some(EMAIL_A.to_string())
                },
            )
            .await
            .expect("status");

            assert_eq!(cached_email(p).await.as_deref(), Some(EMAIL_B));
            assert_eq!(account, signed_in_as(EMAIL_B));
            assert_eq!(stored(s).unwrap()["access_token"], "fake-access-b-179");
            assert_no_secret(
                &all_settings(p).await,
                &[
                    "fake-access-a-179",
                    "fake-access-b-179",
                    "fake-refresh-b-179",
                ],
            );
        }
    }

    #[tokio::test]
    async fn sign_in_without_an_email_drops_the_identity_of_the_previous_account() {
        let (pool, store) = signed_in_without_email("fake-access-a-179").await;
        put(&pool, &settings_key_email(PROVIDER), EMAIL_A).await;

        sign_in(
            &store,
            &pool,
            PROVIDER,
            &tokens("fake-access-b-179", "fake-refresh-b-179"),
        )
        .await
        .expect("sign in with B");

        let account = get_or_fetch_email_with(
            &store,
            &pool,
            PROVIDER,
            "fake-access-b-179".to_string(),
            |_| async { Some(EMAIL_B.to_string()) },
        )
        .await
        .expect("status");
        assert_eq!(account, signed_in_as(EMAIL_B));
    }

    #[tokio::test]
    async fn an_unusable_cached_identity_does_not_erase_the_one_of_a_newer_sign_in() {
        let (pool, store) = signed_in_without_email("fake-access-a-179").await;
        put(&pool, &settings_key_email(PROVIDER), "google-oauth2|a").await;
        let (s, p) = (&store, &pool);

        let account = get_or_fetch_email_with(
            s,
            p,
            PROVIDER,
            "fake-access-a-179".to_string(),
            |_| async move {
                let b = OAuthTokens {
                    email: Some(EMAIL_B.to_string()),
                    ..tokens("fake-access-b-179", "fake-refresh-b-179")
                };
                sign_in(s, p, PROVIDER, &b).await.expect("sign in with B");
                None
            },
        )
        .await
        .expect("status");

        assert_eq!(cached_email(p).await.as_deref(), Some(EMAIL_B));
        assert_eq!(account, signed_in_as(EMAIL_B));
    }

    #[tokio::test]
    async fn identity_is_cached_when_the_token_is_refreshed_during_the_request() {
        let (pool, store) = signed_in_without_email("fake-access-a-179").await;
        let (s, p) = (&store, &pool);

        let account = get_or_fetch_email_with(
            s,
            p,
            PROVIDER,
            "fake-access-a-179".to_string(),
            |token| async move {
                if token == "fake-access-a-179" {
                    expire(p).await;
                    ensure_valid_token_with(s, p, PROVIDER, |_| async {
                        Ok(tokens("fake-access-a2-179", "fake-refresh-a2-179"))
                    })
                    .await
                    .expect("refresh");
                }
                Some(EMAIL_A.to_string())
            },
        )
        .await
        .expect("status");

        assert_eq!(account, signed_in_as(EMAIL_A));
        assert_eq!(cached_email(p).await.as_deref(), Some(EMAIL_A));
    }

    #[tokio::test]
    async fn identity_response_after_a_sign_out_or_reset_reports_signed_out() {
        for (reset, partial) in [(false, false), (false, true), (true, false), (true, true)] {
            let (pool, store) = signed_in_without_email("fake-access-a-179").await;
            let (s, p) = (&store, &pool);
            FakeStore::switch(&s.fail_delete, partial);

            let account = get_or_fetch_email_with(
                s,
                p,
                PROVIDER,
                "fake-access-a-179".to_string(),
                |_| async move {
                    let deleted = if reset {
                        delete_all_credentials_with(s, p).await
                    } else {
                        sign_out_with(s, p, PROVIDER).await
                    };
                    assert_eq!(deleted.is_err(), partial);
                    Some(EMAIL_A.to_string())
                },
            )
            .await
            .expect("status");

            assert_eq!(cached_email(p).await, None);
            assert_eq!(
                account,
                OAuthAccount::SignedOut,
                "reset={reset} partial={partial}"
            );
        }
    }
}
