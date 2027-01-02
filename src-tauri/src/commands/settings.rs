use serde::{Deserialize, Serialize};
use sqlx::{Pool, Row, Sqlite};
use tauri::Manager;

use crate::db::get_pool;
use crate::services::background_translation::{
    end_background_translations, is_background_translation_running,
};
use crate::services::codex::{CodexClient, CODEX_MODELS_CLIENT_VERSION};
use crate::services::credential_store::{CredentialStore, KeyringStore};
use crate::services::llm_config;
use crate::services::openai_oauth;
use crate::services::settings_view;
use crate::services::translation_control::{Owner, TranslationGate};
use crate::services::work_lease;

/// An `api_keys` row without the key itself, which stays in the backend.
#[derive(Debug, Serialize, Deserialize)]
pub struct ApiKey {
    pub id: i64,
    pub key_type: String,
    pub is_active: bool,
    pub daily_usage: i32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Setting {
    pub key: String,
    pub value: String,
}

/// The settings view for the frontend: needed keys only, no credentials.
#[tauri::command]
pub async fn get_settings() -> Result<Vec<Setting>, String> {
    let config_path = llm_config::config_file_path().ok();
    frontend_settings_with_pool(get_pool()?, config_path.as_deref()).await
}

/// The effective settings including stored credentials. Backend use only; IPC returns
/// `get_settings`.
pub(crate) async fn load_settings() -> Result<Vec<Setting>, String> {
    let settings = settings_or_defaults(get_pool()?).await?;
    llm_config::load_effective_settings(settings)
}

async fn frontend_settings_with_pool(
    pool: &Pool<Sqlite>,
    config_path: Option<&std::path::Path>,
) -> Result<Vec<Setting>, String> {
    frontend_settings(pool, config_path).await
}

async fn frontend_settings<'e, E>(
    executor: E,
    config_path: Option<&std::path::Path>,
) -> Result<Vec<Setting>, String>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let (settings, revision) = settings_snapshot(executor).await?;
    let mut settings = llm_config::load_effective_settings_at_path(settings, config_path)?;
    add_reset_revision(&mut settings, revision);
    Ok(settings_view::for_frontend(settings))
}

fn add_reset_revision(view: &mut Vec<Setting>, revision: Option<String>) {
    if let Some(value) = revision {
        view.push(Setting {
            key: "reset_revision".into(),
            value,
        });
    }
}

async fn settings_or_defaults(pool: &Pool<Sqlite>) -> Result<Vec<Setting>, String> {
    Ok(settings_snapshot(pool).await?.0)
}

async fn settings_snapshot<'e, E>(executor: E) -> Result<(Vec<Setting>, Option<String>), String>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let (mut settings, revision) = read_settings_rows(executor).await?;
    if settings.is_empty() {
        settings = get_default_settings();
    }
    Ok((settings, revision))
}

/// Read the revision and the values in one SQLite snapshot so a reset cannot split them.
async fn read_settings_rows<'e, E>(executor: E) -> Result<(Vec<Setting>, Option<String>), String>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    let rows = sqlx::query("SELECT key, value FROM settings")
        .fetch_all(executor)
        .await
        .map_err(|e| e.to_string())?;

    let mut settings: Vec<Setting> = rows
        .iter()
        .map(|row| Setting {
            key: row.get("key"),
            value: row.get("value"),
        })
        .collect();
    // Internal rows are not settings; without them a reset database reads the defaults.
    let revision = settings
        .iter()
        .find(|s| s.key == API_LOG_FENCE_KEY)
        .and_then(|s| s.value.parse::<i64>().ok())
        .map(|value| value.to_string());
    settings.retain(|s| {
        s.key != API_LOG_FENCE_KEY && s.key != "reset_revision" && !work_lease::is_lease_key(&s.key)
    });
    openai_oauth::hide_legacy_oauth_secrets(&mut settings);
    Ok((settings, revision))
}

fn get_default_settings() -> Vec<Setting> {
    vec![
        Setting {
            key: "model".into(),
            value: "gemini-2.0-flash".into(),
        },
        Setting {
            key: "temperature".into(),
            value: "1.0".into(),
        },
        Setting {
            key: "top_p".into(),
            value: "0.95".into(),
        },
    ]
}

#[tauri::command]
pub async fn set_setting(
    key: String,
    value: String,
    reset_revision: Option<String>,
) -> Result<(), String> {
    save_setting(get_pool()?, &key, &value, reset_revision.as_deref()).await
}

/// Saves the edits of the LLM settings screen and returns the settings view after them.
#[tauri::command]
pub async fn save_llm_settings(
    changes: LlmChanges,
    reset_revision: Option<String>,
) -> Result<Vec<Setting>, String> {
    let config_path = llm_config::config_file_path().ok();
    save_llm_changes(
        get_pool()?,
        &changes,
        reset_revision.as_deref(),
        config_path.as_deref(),
    )
    .await
}

/// The edits of one LLM settings screen. The lists hold changes and not the complete lists: another
/// app instance can have changed the stored lists after the screen loaded them.
#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct LlmChanges {
    #[serde(default)]
    providers: ListChanges,
    #[serde(default)]
    models: ListChanges,
    /// A model that the user selected. Without it, the stored selection stays while its model exists.
    active_model_id: Option<String>,
    use_streaming: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(rename_all = "camelCase")]
struct ListChanges {
    /// Added and edited entries.
    changed: Vec<serde_json::Value>,
    removed_ids: Vec<String>,
}

impl ListChanges {
    fn is_empty(&self) -> bool {
        self.changed.is_empty() && self.removed_ids.is_empty()
    }
}

/// Test shorthand: for the two lists, `value` holds the added and edited entries.
#[cfg(test)]
pub(crate) async fn set_setting_with_pool(
    pool: &Pool<Sqlite>,
    key: &str,
    value: &str,
) -> Result<(), String> {
    let revision =
        current_reset_revision(&mut *pool.acquire().await.map_err(|e| e.to_string())?).await?;
    if key != "llm_providers" && key != "llm_models" {
        return save_setting(pool, key, value, revision.as_deref()).await;
    }
    let list = ListChanges {
        changed: serde_json::from_str(value).map_err(|e| e.to_string())?,
        removed_ids: Vec::new(),
    };
    let mut changes = LlmChanges::default();
    if key == "llm_providers" {
        changes.providers = list;
    } else {
        changes.models = list;
    }
    save_llm_changes(pool, &changes, revision.as_deref(), None)
        .await
        .map(drop)
}

pub(crate) async fn current_reset_revision(
    conn: &mut sqlx::SqliteConnection,
) -> Result<Option<String>, String> {
    sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(API_LOG_FENCE_KEY)
        .fetch_optional(conn)
        .await
        .map_err(|e| e.to_string())
}

/// Starts a settings write for values that were read at `reset_revision`.
async fn begin_settings_write(
    pool: &Pool<Sqlite>,
    reset_revision: Option<&str>,
) -> Result<sqlx::Transaction<'static, Sqlite>, String> {
    // Another instance can finish Reset All while a settings tab has a debounced save pending.
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())?;
    if current_reset_revision(&mut tx).await?.as_deref() != reset_revision {
        return Err("다른 창에서 초기화했습니다. 설정을 다시 열어주세요.".into());
    }
    Ok(tx)
}

async fn save_setting(
    pool: &Pool<Sqlite>,
    key: &str,
    value: &str,
    reset_revision: Option<&str>,
) -> Result<(), String> {
    if key == API_LOG_FENCE_KEY || key == "reset_revision" || work_lease::is_lease_key(key) {
        return Err("내부 설정은 변경할 수 없습니다.".into());
    }
    if key == "llm_providers" || key == "llm_models" {
        return Err("프로바이더와 모델 목록은 변경된 항목으로만 저장할 수 있습니다.".into());
    }
    let mut tx = begin_settings_write(pool, reset_revision).await?;
    upsert_setting(&mut *tx, key, value).await?;
    tx.commit().await.map_err(|e| e.to_string())
}

/// Applies the edits to the stored values in one transaction. The references between providers,
/// models and the active model are settled here, because only this transaction sees the current
/// values:
/// - A deleted provider takes its models with it.
/// - An added or edited model whose provider no longer exists is dropped.
/// - The active model is the selected one if it exists, or else the stored one, or else the first
///   added model, or else the first model.
async fn save_llm_changes(
    pool: &Pool<Sqlite>,
    changes: &LlmChanges,
    reset_revision: Option<&str>,
    config_path: Option<&std::path::Path>,
) -> Result<Vec<Setting>, String> {
    let mut tx = begin_settings_write(pool, reset_revision).await?;
    let rows: Vec<(String, String)> = sqlx::query_as(
        "SELECT key, value FROM settings
         WHERE key IN ('llm_providers', 'llm_models', 'active_model_id')",
    )
    .fetch_all(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    let stored = |key: &str| rows.iter().find(|(k, _)| k == key).map(|(_, v)| v.as_str());
    let to_json =
        |entries: &[serde_json::Value]| serde_json::to_string(entries).map_err(|e| e.to_string());

    let mut providers = stored("llm_providers").map(str::to_string);
    if !changes.providers.is_empty() {
        let current = stored("llm_providers");
        let changed = to_json(&changes.providers.changed)?;
        let changed = settings_view::merge_provider_api_keys(&changed, current)?;
        let changed = openai_oauth::preserve_oauth_api_keys(&changed, current);
        let removed = &changes.providers.removed_ids;
        let merged = settings_view::apply_list_changes(&changed, removed, current)?;
        upsert_setting(&mut *tx, "llm_providers", &merged).await?;
        providers = Some(merged);
    }

    let touches_models = !changes.models.is_empty()
        || !changes.providers.removed_ids.is_empty()
        || changes.active_model_id.is_some();
    if touches_models {
        // `None` for an unreadable provider list: no reference can be checked against it.
        let provider_ids = settings_view::stored_providers(providers.as_deref())
            .ok()
            .map(|entries| settings_view::entry_ids(&entries));
        let provider_missing = |model: &serde_json::Value| {
            let id = model["providerId"].as_str();
            matches!((&provider_ids, id), (Some(ids), Some(id)) if !ids.iter().any(|p| p == id))
        };
        let current = stored("llm_models");
        let mut json = current.map(str::to_string);
        let mut added = Vec::new();
        if !changes.models.is_empty() {
            let mut changed = changes.models.changed.clone();
            // An entry without an id stays here, so that `apply_list_changes` refuses the save.
            let has_id =
                |model: &serde_json::Value| model["id"].as_str().is_some_and(|id| !id.is_empty());
            changed.retain(|model| !has_id(model) || !provider_missing(model));
            let known = settings_view::entry_ids(
                &current
                    .and_then(|json| serde_json::from_str::<Vec<_>>(json).ok())
                    .unwrap_or_default(),
            );
            added = settings_view::entry_ids(&changed);
            added.retain(|id| !known.contains(id));
            let changed = settings_view::keep_legacy_models(&to_json(&changed)?, current)?;
            let removed = &changes.models.removed_ids;
            json = Some(settings_view::apply_list_changes(
                &changed, removed, current,
            )?);
        }
        // An unreadable model list stays as it is: it can hold legacy keys.
        let models = json
            .as_deref()
            .map(serde_json::from_str::<Vec<serde_json::Value>>)
            .transpose()
            .ok()
            .map(Option::unwrap_or_default);
        if let Some(mut models) = models {
            let removed = &changes.providers.removed_ids;
            models.retain(|model| {
                !provider_missing(model)
                    || !removed.iter().any(|id| model["providerId"] == id.as_str())
            });
            let merged = to_json(&models)?;
            if current != Some(merged.as_str()) {
                upsert_setting(&mut *tx, "llm_models", &merged).await?;
            }
            let ids = settings_view::entry_ids(&models);
            let exists = |id: &&str| ids.iter().any(|model| model == id);
            let previous = stored("active_model_id").unwrap_or_default();
            let active = changes
                .active_model_id
                .as_deref()
                .filter(exists)
                .or(Some(previous).filter(exists))
                .or(added.first().map(String::as_str).filter(exists))
                .or(ids.first().map(String::as_str))
                .unwrap_or_default();
            if active != previous {
                upsert_setting(&mut *tx, "active_model_id", active).await?;
            }
        }
    }

    if let Some(use_streaming) = changes.use_streaming {
        let value = if use_streaming { "true" } else { "false" };
        upsert_setting(&mut *tx, "use_streaming", value).await?;
    }
    // Read the view before the commit, so an error always means that nothing was stored.
    let view = frontend_settings(&mut *tx, config_path).await?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(view)
}

pub(crate) async fn upsert_setting<'e, E>(executor: E, key: &str, value: &str) -> Result<(), String>
where
    E: sqlx::Executor<'e, Database = Sqlite>,
{
    sqlx::query(
        "INSERT INTO settings (key, value, updated_at) VALUES (?, ?, CURRENT_TIMESTAMP)
         ON CONFLICT(key) DO UPDATE SET value = excluded.value, updated_at = CURRENT_TIMESTAMP",
    )
    .bind(key)
    .bind(value)
    .execute(executor)
    .await
    .map_err(|e| e.to_string())?;

    Ok(())
}

// --- OpenAI OAuth Commands ---

#[derive(Debug, Serialize)]
pub struct OpenAIOAuthStatus {
    pub authenticated: bool,
    pub email: Option<String>,
}

const INVALID_LOGIN: &str = "로그인 정보를 다시 확인해 주세요.";

#[tauri::command]
pub fn prepare_openai_oauth_login(webview: tauri::Webview) -> Result<tauri::ResourceId, String> {
    Ok(webview
        .resources_table()
        .add(openai_oauth::PendingLogin::default()))
}

fn login_flow(
    webview: &tauri::Webview,
    draft_id: tauri::ResourceId,
) -> Result<impl std::future::Future<Output = Result<openai_oauth::OAuthTokens, String>>, String> {
    webview
        .resources_table()
        .get::<openai_oauth::PendingLogin>(draft_id)
        .map_err(|_| INVALID_LOGIN.to_string())?
        .begin(openai_oauth::start_oauth_flow())
}

#[tauri::command]
pub async fn start_openai_oauth_draft(
    webview: tauri::Webview,
    draft_id: tauri::ResourceId,
    provider_id: String,
) -> Result<OpenAIOAuthStatus, String> {
    let login = login_flow(&webview, draft_id)?;
    let draft = openai_oauth::OAuthDraft::start(get_pool()?, provider_id, login).await?;
    let email = draft.email();
    let mut resources = webview.resources_table();
    resources
        .get::<openai_oauth::PendingLogin>(draft_id)
        .map_err(|_| INVALID_LOGIN.to_string())?;
    resources.replace(draft_id, draft);
    Ok(OpenAIOAuthStatus {
        authenticated: true,
        email,
    })
}

#[tauri::command]
pub async fn finish_openai_oauth_draft(
    webview: tauri::Webview,
    draft_id: tauri::ResourceId,
    provider: Option<openai_oauth::NewOAuthProvider>,
) -> Result<(), String> {
    if provider.is_none() {
        let pending = webview
            .resources_table()
            .take::<openai_oauth::PendingLogin>(draft_id);
        if let Ok(pending) = pending {
            pending.cancel().await;
            return Ok(());
        }
    }
    let draft = webview
        .resources_table()
        .take::<openai_oauth::OAuthDraft>(draft_id)
        .map_err(|_| INVALID_LOGIN.to_string())?;
    if let Some(provider) = provider {
        draft
            .save(&KeyringStore, get_pool()?, &provider)
            .await
            .map_err(|error| error.to_string())?;
    }
    Ok(())
}

#[tauri::command]
pub async fn start_openai_oauth(
    webview: tauri::Webview,
    draft_id: tauri::ResourceId,
    provider_id: String,
) -> Result<OpenAIOAuthStatus, String> {
    let login = login_flow(&webview, draft_id)?;
    let ticket = openai_oauth::begin_login(&provider_id).await?;
    let tokens = login.await?;
    webview
        .resources_table()
        .take::<openai_oauth::PendingLogin>(draft_id)
        .map_err(|_| INVALID_LOGIN.to_string())?;
    let email = tokens.email.clone();
    openai_oauth::complete_login(&provider_id, &ticket, &tokens).await?;

    Ok(OpenAIOAuthStatus {
        authenticated: true,
        email,
    })
}

#[tauri::command]
pub async fn check_openai_oauth_status(provider_id: String) -> Result<OpenAIOAuthStatus, String> {
    load_settings().await?;

    // Try to get a valid token (auto-refreshes if expired)
    match openai_oauth::ensure_valid_token_typed(&provider_id).await {
        Ok(access_token) => {
            let account = openai_oauth::get_or_fetch_email(&provider_id, access_token).await?;
            Ok(match account {
                openai_oauth::OAuthAccount::SignedIn { email } => OpenAIOAuthStatus {
                    authenticated: true,
                    email,
                },
                openai_oauth::OAuthAccount::SignedOut => OpenAIOAuthStatus {
                    authenticated: false,
                    email: None,
                },
            })
        }
        Err(openai_oauth::OAuthError::Store(error)) => Err(error.to_string()),
        Err(openai_oauth::OAuthError::Auth(_)) => Ok(OpenAIOAuthStatus {
            authenticated: false,
            email: None,
        }),
    }
}

#[tauri::command]
pub async fn sign_out_openai_oauth(provider_id: String) -> Result<(), String> {
    openai_oauth::sign_out(&provider_id).await
}

#[tauri::command]
pub async fn refresh_openai_token(provider_id: String) -> Result<(), String> {
    openai_oauth::ensure_valid_token(&provider_id).await?;
    Ok(())
}

#[tauri::command]
pub async fn fetch_openai_oauth_models(
    provider_id: String,
) -> Result<Vec<OpenRouterModel>, String> {
    let access_token = openai_oauth::ensure_valid_token(&provider_id).await?;
    let client = CodexClient::new(access_token, None);
    let models = client.list_models(CODEX_MODELS_CLIENT_VERSION).await?;

    Ok(models
        .into_iter()
        .map(|model| {
            let context_length = model
                .resolved_context_window()
                .and_then(|length| u32::try_from(length).ok())
                .unwrap_or(0);

            OpenRouterModel {
                id: model.slug,
                name: model.display_name,
                context_length,
            }
        })
        .collect())
}

#[tauri::command]
pub async fn get_api_keys() -> Result<Vec<ApiKey>, String> {
    get_api_keys_with_pool(get_pool()?).await
}

async fn get_api_keys_with_pool(pool: &Pool<Sqlite>) -> Result<Vec<ApiKey>, String> {
    let rows = sqlx::query(
        "SELECT id, key_type, is_active, daily_usage FROM api_keys WHERE is_active = 1",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    Ok(rows
        .iter()
        .map(|row| ApiKey {
            id: row.get("id"),
            key_type: row.get("key_type"),
            is_active: row.get("is_active"),
            daily_usage: row.get("daily_usage"),
        })
        .collect())
}

#[tauri::command]
pub async fn add_api_key(key_type: String, api_key: String) -> Result<ApiKey, String> {
    add_api_key_with_pool(get_pool()?, key_type, api_key).await
}

async fn add_api_key_with_pool(
    pool: &Pool<Sqlite>,
    key_type: String,
    api_key: String,
) -> Result<ApiKey, String> {
    let result = sqlx::query(
        "INSERT INTO api_keys (key_type, api_key, is_active, daily_usage) VALUES (?, ?, 1, 0)",
    )
    .bind(&key_type)
    .bind(&api_key)
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;

    Ok(ApiKey {
        id: result.last_insert_rowid(),
        key_type,
        is_active: true,
        daily_usage: 0,
    })
}

#[tauri::command]
pub async fn remove_api_key(id: i64) -> Result<(), String> {
    let pool = get_pool()?;

    sqlx::query("DELETE FROM api_keys WHERE id = ?")
        .bind(id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

    Ok(())
}

#[tauri::command]
pub async fn open_url(url: String) -> Result<(), String> {
    open::that(&url).map_err(|e| format!("브라우저 열기 실패: {}", e))?;
    Ok(())
}

#[derive(Debug, Serialize)]
pub struct GeminiModel {
    pub name: String,
    pub display_name: String,
    pub description: String,
    pub input_token_limit: u32,
    pub output_token_limit: u32,
}

#[derive(Debug, Deserialize)]
struct GeminiModelsResponse {
    models: Option<Vec<GeminiModelInfo>>,
}

#[derive(Debug, Deserialize)]
struct GeminiModelInfo {
    name: String,
    #[serde(rename = "displayName")]
    display_name: Option<String>,
    description: Option<String>,
    #[serde(rename = "supportedGenerationMethods")]
    supported_generation_methods: Option<Vec<String>>,
    #[serde(rename = "inputTokenLimit")]
    input_token_limit: Option<u32>,
    #[serde(rename = "outputTokenLimit")]
    output_token_limit: Option<u32>,
}

/// Lists Gemini models with the stored key of `provider_id`.
#[tauri::command]
pub async fn fetch_gemini_models(provider_id: String) -> Result<Vec<GeminiModel>, String> {
    let (api_key, _) = model_list_key(&provider_id, &["gemini"]).await?;
    fetch_gemini_models_from(
        reqwest::Client::builder(),
        crate::services::gemini::GEMINI_API_BASE,
        &api_key,
    )
    .await
}

/// The stored key of `provider_id` for a model list request, with the destination for it.
async fn model_list_key(
    provider_id: &str,
    provider_types: &[&str],
) -> Result<(String, Option<String>), String> {
    let settings = load_settings().await?;
    settings_view::resolve_model_list_key(&settings, provider_id, provider_types)
}

async fn fetch_gemini_models_from(
    client_builder: reqwest::ClientBuilder,
    base_url: &str,
    api_key: &str,
) -> Result<Vec<GeminiModel>, String> {
    use crate::services::gemini::{api_key_header, http_client, redact_key, GEMINI_API_KEY_HEADER};

    let client = http_client(client_builder.timeout(std::time::Duration::from_secs(10)))?;
    let url = format!("{}/models", base_url);

    let response = client
        .get(&url)
        .header(GEMINI_API_KEY_HEADER, api_key_header(api_key)?)
        .send()
        .await
        .map_err(|e| format!("API 요청 실패: {}", e))?;

    if !response.status().is_success() {
        let error_text = response.text().await.unwrap_or_default();
        return Err(format!("API 오류: {}", redact_key(&error_text, api_key)));
    }

    let models_response: GeminiModelsResponse = response
        .json()
        .await
        .map_err(|e| format!("응답 파싱 실패: {}", e))?;

    let models: Vec<GeminiModel> = models_response
        .models
        .unwrap_or_default()
        .into_iter()
        .filter(|m| {
            m.supported_generation_methods
                .as_ref()
                .map(|methods| methods.contains(&"generateContent".to_string()))
                .unwrap_or(false)
        })
        .filter(|m| {
            let name = m.name.to_lowercase();
            name.contains("gemini") && !name.contains("aqa") && !name.contains("embedding")
        })
        .map(|m| {
            let model_id = m.name.replace("models/", "");
            GeminiModel {
                name: model_id.clone(),
                display_name: m.display_name.unwrap_or(model_id),
                description: m.description.unwrap_or_default(),
                input_token_limit: m.input_token_limit.unwrap_or(0),
                output_token_limit: m.output_token_limit.unwrap_or(0),
            }
        })
        .collect();

    reject_model_echo(
        api_key,
        models.iter().flat_map(|model| {
            [
                model.name.as_str(),
                model.display_name.as_str(),
                model.description.as_str(),
            ]
        }),
    )?;
    Ok(models)
}

fn reject_model_echo<'a>(
    key: &str,
    mut fields: impl Iterator<Item = &'a str>,
) -> Result<(), String> {
    let key = key.trim();
    if !key.is_empty() && fields.any(|field| field.contains(key)) {
        return Err("모델 목록에 인증 정보가 포함되어 있습니다.".into());
    }
    Ok(())
}

fn checked_model_list(
    models: Vec<OpenRouterModel>,
    key: &str,
) -> Result<Vec<OpenRouterModel>, String> {
    reject_model_echo(
        key,
        models
            .iter()
            .flat_map(|model| [model.id.as_str(), model.name.as_str()]),
    )?;
    Ok(models)
}

fn format_model_name(id: &str) -> String {
    let name = id.replace("-", " ").replace("_", " ");

    let words: Vec<String> = name
        .split_whitespace()
        .map(|w| {
            let mut chars = w.chars();
            match chars.next() {
                None => String::new(),
                Some(first) => first.to_uppercase().chain(chars).collect(),
            }
        })
        .collect();

    words.join(" ")
}

#[derive(Debug, Serialize)]
pub struct OpenRouterModel {
    pub id: String,
    pub name: String,
    pub context_length: u32,
}

#[derive(Debug, Deserialize)]
struct OpenRouterModelsResponse {
    data: Option<Vec<OpenRouterModelInfo>>,
}

#[derive(Debug, Deserialize)]
struct OpenRouterModelInfo {
    id: String,
    name: Option<String>,
    context_length: Option<u32>,
}

fn build_openai_compatible_models_url(base_url: &str) -> String {
    format!(
        "{}{}",
        base_url.trim_end_matches("/v1").trim_end_matches('/'),
        "/v1/models"
    )
}

#[derive(Debug, Deserialize)]
struct OpenAICompatibleModelsResponse {
    data: Option<Vec<OpenAICompatibleModelInfo>>,
}

#[derive(Debug, Deserialize)]
struct OpenAICompatibleModelInfo {
    id: String,
}

fn map_openai_compatible_models(response: OpenAICompatibleModelsResponse) -> Vec<OpenRouterModel> {
    response
        .data
        .unwrap_or_default()
        .into_iter()
        .map(|m| OpenRouterModel {
            id: m.id.clone(),
            name: format_model_name(&m.id),
            context_length: 0,
        })
        .collect()
}

#[tauri::command]
pub async fn fetch_openrouter_models(provider_id: String) -> Result<Vec<OpenRouterModel>, String> {
    let (api_key, _) = model_list_key(&provider_id, &["openrouter"]).await?;
    fetch_openrouter_models_from(reqwest::Client::builder(), OPENROUTER_MODELS_URL, &api_key).await
}

const OPENROUTER_MODELS_URL: &str = "https://openrouter.ai/api/v1/models";

/// A model list failure without the URL: reqwest appends it to its errors, and a base URL can
/// carry credentials. Provider response bodies are left out too, since they can echo the key.
fn model_list_error(action: &str, error: reqwest::Error) -> String {
    format!("{action}: {}", error.without_url())
}

async fn fetch_openrouter_models_from(
    client_builder: reqwest::ClientBuilder,
    url: &str,
    api_key: &str,
) -> Result<Vec<OpenRouterModel>, String> {
    let client = client_builder
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    let response = client
        .get(url)
        .header("Authorization", format!("Bearer {}", api_key))
        .send()
        .await
        .map_err(|e| model_list_error("API 요청 실패", e))?;

    if !response.status().is_success() {
        return Err(format!("API 오류: HTTP {}", response.status().as_u16()));
    }

    let models_response: OpenRouterModelsResponse = response
        .json()
        .await
        .map_err(|e| model_list_error("응답 파싱 실패", e))?;

    let mut models: Vec<OpenRouterModel> = models_response
        .data
        .unwrap_or_default()
        .into_iter()
        .filter(|m| {
            let id = m.id.to_lowercase();
            (id.contains("claude")
                || id.contains("gpt")
                || id.contains("gemini")
                || id.contains("llama")
                || id.contains("deepseek")
                || id.contains("mistral")
                || id.contains("qwen"))
                && !id.contains("free")
                && !id.contains(":extended")
        })
        .map(|m| OpenRouterModel {
            id: m.id.clone(),
            name: m.name.unwrap_or_else(|| format_model_name(&m.id)),
            context_length: m.context_length.unwrap_or(0),
        })
        .collect();

    models.sort_by(|a, b| {
        let score_a = get_openrouter_model_score(&a.id);
        let score_b = get_openrouter_model_score(&b.id);
        score_b.cmp(&score_a)
    });

    checked_model_list(models, api_key)
}

#[tauri::command]
pub async fn fetch_openai_compatible_models(
    provider_id: String,
) -> Result<Vec<OpenRouterModel>, String> {
    let (api_key, base_url) = model_list_key(&provider_id, &["openai", "custom"]).await?;
    fetch_openai_compatible_models_from(
        reqwest::Client::builder(),
        &base_url.unwrap_or_default(),
        &api_key,
    )
    .await
}

async fn fetch_openai_compatible_models_from(
    client_builder: reqwest::ClientBuilder,
    base_url: &str,
    api_key: &str,
) -> Result<Vec<OpenRouterModel>, String> {
    let client = client_builder
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    let response = client
        .get(build_openai_compatible_models_url(base_url))
        .header("Authorization", format!("Bearer {}", api_key))
        .send()
        .await
        .map_err(|e| model_list_error("API 요청 실패", e))?;

    if !response.status().is_success() {
        return Err(format!("API 오류: HTTP {}", response.status().as_u16()));
    }

    let models_response: OpenAICompatibleModelsResponse = response
        .json()
        .await
        .map_err(|e| model_list_error("응답 파싱 실패", e))?;

    checked_model_list(map_openai_compatible_models(models_response), api_key)
}

fn get_openrouter_model_score(id: &str) -> i32 {
    let mut score = 0;
    if id.contains("claude") {
        score += 100;
    }
    if id.contains("sonnet-4") {
        score += 50;
    }
    if id.contains("gpt-4o") {
        score += 80;
    }
    if id.contains("gemini-2") {
        score += 70;
    }
    if id.contains("deepseek") {
        score += 60;
    }
    if id.contains("llama") {
        score += 40;
    }
    score
}

#[derive(Debug, Serialize)]
pub struct CacheStats {
    pub count: i64,
}

#[derive(Debug, Serialize)]
pub struct NovelCacheStats {
    pub novel_id: String,
    pub title: Option<String>,
    pub site: Option<String>,
    pub count: i64,
    pub total_hits: i64,
}

#[derive(Debug, Serialize)]
pub struct CacheStatsDetailed {
    pub total_count: i64,
    pub total_hits: i64,
    pub by_novel: Vec<NovelCacheStats>,
}

type NovelCacheStatsRow = (Option<String>, Option<String>, i64, i64, Option<String>);

#[tauri::command]
pub async fn get_cache_stats() -> Result<CacheStats, String> {
    let pool = get_pool()?;

    let row = sqlx::query("SELECT COUNT(*) as count FROM translation_cache")
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;

    Ok(CacheStats {
        count: row.get::<i64, _>("count"),
    })
}

#[tauri::command]
pub async fn get_cache_stats_detailed() -> Result<CacheStatsDetailed, String> {
    let pool = get_pool()?;
    get_cache_stats_detailed_with_pool(pool).await
}

async fn get_cache_stats_detailed_with_pool(
    pool: &Pool<Sqlite>,
) -> Result<CacheStatsDetailed, String> {
    let total: (i64, i64) =
        sqlx::query_as("SELECT COUNT(*), COALESCE(SUM(hit_count), 0) FROM translation_cache")
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;

    let by_novel: Vec<NovelCacheStatsRow> = sqlx::query_as(
        "SELECT
            translation_cache.site,
            translation_cache.novel_id,
            COUNT(*),
            COALESCE(SUM(translation_cache.hit_count), 0),
            (
                SELECT title
                FROM novels
                WHERE novels.site = translation_cache.site
                  AND novels.novel_id = translation_cache.novel_id
                  AND title IS NOT NULL
                  AND title != ''
                ORDER BY updated_at DESC, id DESC
                LIMIT 1
            ) AS title
         FROM translation_cache
         GROUP BY translation_cache.site, translation_cache.novel_id
         ORDER BY COUNT(*) DESC",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    Ok(CacheStatsDetailed {
        total_count: total.0,
        total_hits: total.1,
        by_novel: by_novel
            .into_iter()
            .map(|(site, novel_id, count, hits, title)| NovelCacheStats {
                novel_id: novel_id.unwrap_or_else(|| "(unknown)".to_string()),
                title,
                site,
                count,
                total_hits: hits,
            })
            .collect(),
    })
}

#[tauri::command]
pub async fn clear_cache() -> Result<i64, String> {
    clear_cache_with_pool(get_pool()?).await
}

// The deletions below end the background translations first and keep the returned guard
// until they return. Background work that holds a result has stored it by then, and it
// is deleted here. No background work starts or stores anything while a deletion runs.
async fn clear_cache_with_pool(pool: &Pool<Sqlite>) -> Result<i64, String> {
    let _ended = end_background_translations().await;

    let result = sqlx::query("DELETE FROM translation_cache")
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

    sqlx::query("DELETE FROM completed_chapters")
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

    Ok(result.rows_affected() as i64)
}

#[tauri::command]
pub async fn clear_cache_by_novel(site: String, novel_id: String) -> Result<i64, String> {
    clear_cache_by_novel_internal(&site, &novel_id).await
}

async fn clear_translation_cache_by_novel_with_pool(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
) -> Result<i64, String> {
    let _ended = end_background_translations().await;
    delete_translation_cache_by_novel(pool, site, novel_id).await
}

async fn delete_translation_cache_by_novel(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
) -> Result<i64, String> {
    let result = sqlx::query("DELETE FROM translation_cache WHERE site = ? AND novel_id = ?")
        .bind(site)
        .bind(novel_id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

    Ok(result.rows_affected() as i64)
}

async fn clear_cache_by_novel_with_pool(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
) -> Result<i64, String> {
    let _ended = end_background_translations().await;
    let deleted_rows = delete_translation_cache_by_novel(pool, site, novel_id).await?;

    sqlx::query("DELETE FROM completed_chapters WHERE site = ? AND novel_id = ?")
        .bind(site)
        .bind(novel_id)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

    Ok(deleted_rows)
}

pub(crate) async fn clear_cache_by_novel_internal(
    site: &str,
    novel_id: &str,
) -> Result<i64, String> {
    let pool = get_pool()?;
    clear_cache_by_novel_with_pool(pool, site, novel_id).await
}

pub(crate) async fn clear_translation_cache_by_novel_internal(
    site: &str,
    novel_id: &str,
) -> Result<i64, String> {
    let pool = get_pool()?;
    clear_translation_cache_by_novel_with_pool(pool, site, novel_id).await
}

/// Empties every table, children before parents. The reset tests seed every table of the migrated
/// schema, so a migration that adds a table missing here fails them.
const RESET_STATEMENTS: &[&str] = &[
    "DELETE FROM translations",
    "DELETE FROM chapters",
    "DELETE FROM novels",
    "DELETE FROM translation_cache",
    "DELETE FROM completed_chapters",
    "DELETE FROM novel_character_dictionary",
    "DELETE FROM watchlist_episodes",
    "DELETE FROM viewed_episodes",
    "DELETE FROM watchlist_items",
    "DELETE FROM api_logs",
    "DELETE FROM api_keys",
    "DELETE FROM settings",
    "DELETE FROM sqlite_sequence",
];

const SIGN_IN_DURING_RESET: &str =
    "초기화 중에 ChatGPT 로그인이 진행되어 초기화를 중단했습니다. 다시 시도해주세요.";

const WORK_DURING_RESET: &str =
    "초기화 중에 번역 또는 다른 작업이 시작되어 데이터를 삭제하지 않았습니다. 작업이 끝난 뒤 다시 시도해주세요.";

/// Settings row with the time of the last reset in Unix milliseconds. API logs of requests that
/// started earlier are not written, because their detached write can land after the deletion.
pub(crate) const API_LOG_FENCE_KEY: &str = "api_logs_reset_at_ms";

/// Whether Reset All ran. `Busy` means it changed nothing because work held a lease.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub enum ResetAllOutcome {
    Completed,
    Busy,
}

/// How long Reset All waits for the background translations that it ended.
const BACKGROUND_END_TIMEOUT: std::time::Duration = std::time::Duration::from_secs(2);

/// Deletes the OAuth credentials, then every table in one transaction.
///
/// Ends the background translations first and keeps new ones from starting until it returns.
/// An ended one drops its lease within a poll interval, so the reset waits for that instead of
/// asking the user to wait for work that has no visible progress.
///
/// Running work (a translation, a chapter fetch or a watchlist add) makes the reset return `Busy`
/// before any change. A credential failure stops before the data transaction; its deletion
/// markers keep the providers signed out until a retry. The data transaction checks the leases and
/// the OAuth rows again, so work or a sign-in that started meanwhile stops it, and any failure
/// rolls back every table.
pub(crate) async fn reset_all_with_pool(
    store: &dyn CredentialStore,
    pool: &Pool<Sqlite>,
) -> Result<ResetAllOutcome, String> {
    let ends_background_work = is_background_translation_running();
    let _ended = end_background_translations().await;
    let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
    let mut busy = work_lease::has_active_work(&mut conn).await?;
    drop(conn);
    if ends_background_work {
        let deadline = tokio::time::Instant::now() + BACKGROUND_END_TIMEOUT;
        while busy && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
            busy = work_lease::has_active_work(&mut conn).await?;
        }
    }
    if busy {
        work_lease::clear_stale_leases(pool).await?;
        let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
        if work_lease::has_active_work(&mut conn).await? {
            return Ok(ResetAllOutcome::Busy);
        }
    }

    openai_oauth::delete_all_credentials_with(store, pool).await?;

    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())?;
    if work_lease::has_active_work(&mut tx).await? {
        return Err(WORK_DURING_RESET.to_string());
    }
    // OAuth rows here come from a sign-in that started after the credential cleanup. Deleting a
    // finished sign-in's rows would leave its credential store entry without a reference, so the
    // reset stops and a retry deletes the entry first.
    let oauth_rows: i64 =
        sqlx::query_scalar("SELECT COUNT(*) FROM settings WHERE key LIKE 'openai_oauth_%'")
            .fetch_one(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    if oauth_rows > 0 {
        return Err(SIGN_IN_DURING_RESET.to_string());
    }
    let previous = current_reset_revision(&mut tx)
        .await?
        .and_then(|value| value.parse::<i64>().ok())
        .unwrap_or_default();
    for statement in RESET_STATEMENTS {
        sqlx::query(*statement)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    }
    sqlx::query("INSERT INTO settings (key, value) VALUES (?, ?)")
        .bind(API_LOG_FENCE_KEY)
        .bind(
            chrono::Utc::now()
                .timestamp_millis()
                .max(previous.saturating_add(1))
                .to_string(),
        )
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    tx.commit().await.map_err(|e| e.to_string())?;
    Ok(ResetAllOutcome::Completed)
}

#[tauri::command]
pub async fn reset_all(gate: tauri::State<'_, TranslationGate>) -> Result<ResetAllOutcome, String> {
    let Ok(_job) = gate.begin(Owner::Maintenance) else {
        return Ok(ResetAllOutcome::Busy);
    };
    let _updates = openai_oauth::lock_token_updates().await;
    let pool = get_pool()?;
    reset_all_with_pool(&KeyringStore, pool).await
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::background_translation::StopMark;
    // Test helpers interpolate table names from test literals only.
    use crate::services::credential_store::fake::FakeStore;
    use sqlx::{sqlite::SqlitePoolOptions, AssertSqlSafe, Pool, Sqlite};

    async fn setup_test_pool() -> Pool<Sqlite> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("create sqlite memory pool");

        sqlx::query(include_str!("../db/migrations/001_initial.sql"))
            .execute(&pool)
            .await
            .expect("apply initial migration");

        pool
    }

    async fn count_rows(pool: &Pool<Sqlite>, table: &str, novel_id: &str) -> i64 {
        let query = format!("SELECT COUNT(*) as count FROM {table} WHERE novel_id = ?");
        let row = sqlx::query(AssertSqlSafe(query))
            .bind(novel_id)
            .fetch_one(pool)
            .await
            .expect("count rows");

        row.get("count")
    }

    async fn count_all_rows(pool: &Pool<Sqlite>, table: &str) -> i64 {
        let query = format!("SELECT COUNT(*) as count FROM {table}");
        let row = sqlx::query(AssertSqlSafe(query))
            .fetch_one(pool)
            .await
            .expect("count all rows");

        row.get("count")
    }

    #[tokio::test]
    async fn clear_translation_cache_by_novel_keeps_completed_chapters() {
        let pool = setup_test_pool().await;
        let site = "syosetu";
        let novel_id = "novel-1";

        sqlx::query(
            "INSERT INTO translation_cache
                (text_hash, site, novel_id, context_fingerprint, normalized_source,
                 original_text, translated_text)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind("hash-1")
        .bind(site)
        .bind(novel_id)
        .bind("context")
        .bind("원문")
        .bind("원문")
        .bind("번역")
        .execute(&pool)
        .await
        .expect("insert translation cache");

        sqlx::query(
            "INSERT INTO completed_chapters
                (site, novel_id, chapter_number, paragraph_count)
             VALUES (?, ?, ?, ?)",
        )
        .bind(site)
        .bind(novel_id)
        .bind(1_i64)
        .bind(10_i64)
        .execute(&pool)
        .await
        .expect("insert completed chapter");

        clear_translation_cache_by_novel_with_pool(&pool, site, novel_id)
            .await
            .expect("clear translation cache");

        assert_eq!(count_rows(&pool, "translation_cache", novel_id).await, 0);
        assert_eq!(count_rows(&pool, "completed_chapters", novel_id).await, 1);
    }

    #[tokio::test]
    async fn every_deletion_of_stored_translations_waits_for_a_store_step_and_ends_the_work_before_it(
    ) {
        let pool = crate::db::open_test_database("sqlite::memory:").await;

        for deletion in 0..4 {
            // Another test can end the background work between the two steps.
            let (requested, storing) = loop {
                let requested = StopMark::now().await;
                if let Some(storing) = requested.hold().await {
                    break (requested, storing);
                }
            };
            let task = tokio::spawn({
                let pool = pool.clone();
                async move {
                    match deletion {
                        0 => clear_cache_with_pool(&pool).await.map(drop),
                        1 => clear_cache_by_novel_with_pool(&pool, "syosetu", "novel-1")
                            .await
                            .map(drop),
                        2 => {
                            clear_translation_cache_by_novel_with_pool(&pool, "syosetu", "novel-1")
                                .await
                                .map(drop)
                        }
                        _ => reset_all_with_pool(&FakeStore::default(), &pool)
                            .await
                            .map(|outcome| assert_eq!(outcome, ResetAllOutcome::Completed)),
                    }
                }
            });
            tokio::time::sleep(std::time::Duration::from_millis(50)).await;
            assert!(!task.is_finished(), "deletion {deletion} did not wait");

            drop(storing);
            task.await.expect("deletion task").expect("deletion");
            assert!(
                requested.hold().await.is_none(),
                "deletion {deletion} did not end the work"
            );
        }
    }

    #[tokio::test]
    async fn a_deletion_waits_for_a_result_that_is_being_stored_and_then_deletes_it() {
        let pool = setup_test_pool().await;
        // Another test can end the background work between the two steps.
        let (requested, storing) = loop {
            let requested = StopMark::now().await;
            if let Some(storing) = requested.hold().await {
                break (requested, storing);
            }
        };

        let deletion = tokio::spawn({
            let pool = pool.clone();
            async move { clear_cache_with_pool(&pool).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        assert!(!deletion.is_finished());

        sqlx::query(
            "INSERT INTO translation_cache
                (text_hash, site, novel_id, context_fingerprint, normalized_source,
                 original_text, translated_text)
             VALUES ('hash', 'syosetu', 'novel-1', 'fingerprint', '原文', '原文', '번역')",
        )
        .execute(&pool)
        .await
        .expect("store the result");
        drop(storing);

        let deleted = deletion
            .await
            .expect("deletion task")
            .expect("clear the cache");
        assert_eq!(deleted, 1);
        assert!(requested.hold().await.is_none());
    }

    /// A database file with two connections, so that a deletion can wait for the write
    /// lock that another connection holds.
    async fn setup_two_connection_pool() -> (Pool<Sqlite>, std::path::PathBuf) {
        let path = std::env::temp_dir().join(format!(
            "transnovel-deletion-race-{}.db",
            uuid::Uuid::new_v4()
        ));
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(
                crate::db::sqlite_connect_options(&format!("sqlite:{}", path.display()))
                    .expect("SQLite connect options"),
            )
            .await
            .expect("create file-backed pool");
        crate::db::initialize_database(&pool)
            .await
            .expect("initialize schema");
        (pool, path)
    }

    #[tokio::test(flavor = "multi_thread")]
    async fn background_work_that_is_requested_during_a_reset_starts_after_it() {
        let (pool, path) = setup_two_connection_pool().await;
        // Holds the write lock of the database, so the reset stops at its first DELETE.
        let mut writer = pool.acquire().await.expect("acquire connection");
        sqlx::query("BEGIN IMMEDIATE")
            .execute(&mut *writer)
            .await
            .expect("take the write lock");

        let reset = tokio::spawn({
            let pool = pool.clone();
            async move { reset_all_with_pool(&FakeStore::default(), &pool).await }
        });
        tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        let request = tokio::spawn(StopMark::now());
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
        assert!(!reset.is_finished());
        // A prefetch reads its setting only after this, so it reads what the reset left.
        assert!(!request.is_finished());

        sqlx::query("COMMIT")
            .execute(&mut *writer)
            .await
            .expect("release the write lock");
        reset.await.expect("reset task").expect("reset all data");
        tokio::time::timeout(std::time::Duration::from_secs(5), request)
            .await
            .expect("the request starts after the reset")
            .expect("request task");

        drop(writer);
        pool.close().await;
        let _ = std::fs::remove_file(path);
    }

    #[tokio::test]
    async fn clear_cache_by_novel_with_pool_removes_completed_chapters() {
        let pool = setup_test_pool().await;
        let site = "syosetu";
        let novel_id = "novel-1";

        sqlx::query(
            "INSERT INTO translation_cache
                (text_hash, site, novel_id, context_fingerprint, normalized_source,
                 original_text, translated_text)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind("hash-1")
        .bind(site)
        .bind(novel_id)
        .bind("context")
        .bind("원문")
        .bind("원문")
        .bind("번역")
        .execute(&pool)
        .await
        .expect("insert translation cache");

        sqlx::query(
            "INSERT INTO completed_chapters
                (site, novel_id, chapter_number, paragraph_count)
             VALUES (?, ?, ?, ?)",
        )
        .bind(site)
        .bind(novel_id)
        .bind(1_i64)
        .bind(10_i64)
        .execute(&pool)
        .await
        .expect("insert completed chapter");

        clear_cache_by_novel_with_pool(&pool, site, novel_id)
            .await
            .expect("clear cache and completed chapters");

        assert_eq!(count_rows(&pool, "translation_cache", novel_id).await, 0);
        assert_eq!(count_rows(&pool, "completed_chapters", novel_id).await, 0);
    }

    #[tokio::test]
    async fn clear_cache_by_novel_with_pool_keeps_same_id_on_other_site() {
        let pool = setup_test_pool().await;
        for (site, hash) in [("syosetu", "hash-s"), ("nocturne", "hash-n")] {
            sqlx::query(
                "INSERT INTO translation_cache
                    (text_hash, site, novel_id, context_fingerprint, normalized_source,
                     original_text, translated_text)
                 VALUES (?, ?, ?, ?, ?, ?, ?)",
            )
            .bind(hash)
            .bind(site)
            .bind("shared-id")
            .bind("context")
            .bind("원문")
            .bind("원문")
            .bind("번역")
            .execute(&pool)
            .await
            .expect("insert cache row");
            sqlx::query(
                "INSERT INTO completed_chapters
                    (site, novel_id, chapter_number, paragraph_count)
                 VALUES (?, ?, ?, ?)",
            )
            .bind(site)
            .bind("shared-id")
            .bind(1_i64)
            .bind(10_i64)
            .execute(&pool)
            .await
            .expect("insert completed row");
        }
        clear_cache_by_novel_with_pool(&pool, "syosetu", "shared-id")
            .await
            .expect("clear syosetu cache");

        assert_eq!(count_rows(&pool, "translation_cache", "shared-id").await, 1);
        let remaining_completed: i64 = sqlx::query(
            "SELECT COUNT(*) AS count
             FROM completed_chapters
             WHERE site = 'nocturne' AND novel_id = 'shared-id'",
        )
        .fetch_one(&pool)
        .await
        .expect("read remaining completion")
        .get("count");
        assert_eq!(remaining_completed, 1);
        let remaining_site: String =
            sqlx::query("SELECT site FROM translation_cache WHERE novel_id = 'shared-id'")
                .fetch_one(&pool)
                .await
                .expect("read remaining cache row")
                .get("site");
        assert_eq!(remaining_site, "nocturne");
    }

    #[tokio::test]
    async fn reset_all_with_pool_clears_character_dictionaries() {
        let pool = full_test_pool().await;

        sqlx::query(
            "INSERT INTO translation_cache
                (text_hash, site, novel_id, context_fingerprint, normalized_source,
                 original_text, translated_text)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind("hash-1")
        .bind("syosetu")
        .bind("novel-1")
        .bind("context")
        .bind("원문")
        .bind("원문")
        .bind("번역")
        .execute(&pool)
        .await
        .expect("insert translation cache");
        sqlx::query(
            "INSERT INTO completed_chapters
                (site, novel_id, chapter_number, paragraph_count)
             VALUES (?, ?, ?, ?)",
        )
        .bind("syosetu")
        .bind("novel-1")
        .bind(1_i64)
        .bind(10_i64)
        .execute(&pool)
        .await
        .expect("insert completed chapter");

        sqlx::query("INSERT INTO settings (key, value) VALUES (?, ?)")
            .bind("model")
            .bind("gemini-2.0-flash")
            .execute(&pool)
            .await
            .expect("insert setting");

        sqlx::query(
            "INSERT INTO api_keys (key_type, api_key, is_active, daily_usage) VALUES (?, ?, 1, 0)",
        )
        .bind("gemini")
        .bind("secret")
        .execute(&pool)
        .await
        .expect("insert api key");

        sqlx::query(
            "INSERT INTO novel_character_dictionary (site, novel_id, entries_json) VALUES (?, ?, ?)",
        )
        .bind("syosetu")
        .bind("novel-1")
        .bind("[{\"source_text\":\"周\",\"reading\":\"あまね\",\"target_name\":\"아마네\"}]")
        .execute(&pool)
        .await
        .expect("insert character dictionary");

        reset_all_with_pool(&FakeStore::default(), &pool)
            .await
            .expect("reset all data");

        assert_eq!(count_all_rows(&pool, "translation_cache").await, 0);
        assert_eq!(count_all_rows(&pool, "completed_chapters").await, 0);
        assert_eq!(setting_keys(&pool).await, [API_LOG_FENCE_KEY]);
        assert_eq!(count_all_rows(&pool, "api_keys").await, 0);
        assert_eq!(count_all_rows(&pool, "novel_character_dictionary").await, 0);
    }

    #[tokio::test]
    async fn reset_all_with_pool_deletes_oauth_credentials_before_settings() {
        let pool = full_test_pool().await;
        let providers = r#"[{"id":"provider-oauth","type":"openai-oauth","apiKey":""}]"#;
        set_setting_with_pool(&pool, "llm_providers", providers)
            .await
            .expect("seed providers");
        let store = FakeStore::default();
        store.insert("openai-oauth:provider-oauth", "fake-secret-154");

        FakeStore::switch(&store.fail_delete, true);
        let error = reset_all_with_pool(&store, &pool)
            .await
            .expect_err("credential cleanup failure must stop the reset");
        assert!(!error.contains("fake-secret-154"));
        // llm_providers and the deletion marker that blocks re-migration until a retry succeeds.
        assert_eq!(count_all_rows(&pool, "settings").await, 2);
        assert!(!store.is_empty());

        FakeStore::switch(&store.fail_delete, false);
        reset_all_with_pool(&store, &pool).await.expect("reset");
        assert!(store.is_empty());
        assert_eq!(setting_keys(&pool).await, [API_LOG_FENCE_KEY]);
    }

    const RESET_OAUTH_PROVIDER: &str = "provider-oauth";
    const RESET_OAUTH_ACCOUNT: &str = "openai-oauth:provider-oauth";

    async fn full_test_pool() -> Pool<Sqlite> {
        crate::db::open_test_database("sqlite::memory:").await
    }

    async fn user_tables(pool: &Pool<Sqlite>) -> Vec<String> {
        sqlx::query_scalar(
            "SELECT name FROM sqlite_master
             WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
             ORDER BY name",
        )
        .fetch_all(pool)
        .await
        .expect("list tables")
    }

    async fn table_counts(pool: &Pool<Sqlite>) -> Vec<(String, i64)> {
        let mut counts = Vec::new();
        for table in user_tables(pool).await {
            let count = count_all_rows(pool, &table).await;
            counts.push((table, count));
        }
        counts
    }

    /// Seeds one row into every table of the migrated schema, plus an OpenAI OAuth provider whose
    /// secrets sit both in the fake credential store and in legacy settings rows.
    async fn seed_every_table(pool: &Pool<Sqlite>, store: &FakeStore) {
        let statements = [
            "INSERT INTO novels (id, site, novel_id, title) VALUES (1, 'syosetu', 'n0155', 'Work')",
            "INSERT INTO chapters (id, novel_id, chapter_number, chapter_url)
             VALUES (1, 1, 1, 'https://ncode.syosetu.com/n0155/1/')",
            "INSERT INTO translations (chapter_id, paragraph_index, original_text, translated_text)
             VALUES (1, 0, 'source', 'translated')",
            "INSERT INTO translation_cache
                (text_hash, site, novel_id, context_fingerprint, normalized_source,
                 original_text, translated_text)
             VALUES ('hash-155', 'syosetu', 'n0155', 'context', 'source', 'source', 'translated')",
            "INSERT INTO completed_chapters (site, novel_id, chapter_number, paragraph_count)
             VALUES ('syosetu', 'n0155', 1, 1)",
            "INSERT INTO novel_character_dictionary (site, novel_id, entries_json)
             VALUES ('syosetu', 'n0155', '[]')",
            "INSERT INTO watchlist_items (site, work_url, novel_id, title)
             VALUES ('syosetu', 'https://ncode.syosetu.com/n0155/', 'n0155', 'Work')",
            "INSERT INTO watchlist_episodes (site, novel_id, chapter_number, chapter_url)
             VALUES ('syosetu', 'n0155', 1, 'https://ncode.syosetu.com/n0155/1/')",
            "INSERT INTO viewed_episodes (site, novel_id, chapter_number)
             VALUES ('syosetu', 'n0155', 1)",
            "INSERT INTO api_logs
                (id, timestamp, method, path, status, duration_ms, protocol, provider)
             VALUES ('log-155', 0, 'POST', '/v1/chat/completions', 200, 1, 'openai', 'openai')",
            "INSERT INTO api_keys (key_type, api_key) VALUES ('gemini', 'fake-gemini-key-155')",
            "INSERT INTO settings (key, value) VALUES ('language', 'en')",
            r#"INSERT INTO settings (key, value) VALUES ('llm_providers',
                '[{"id":"provider-oauth","type":"openai-oauth","apiKey":"fake-legacy-access-155"}]')"#,
            "INSERT INTO settings (key, value)
             VALUES ('openai_oauth_provider-oauth_refresh_token', 'fake-legacy-refresh-155')",
        ];
        for statement in statements {
            sqlx::query(statement).execute(pool).await.expect(statement);
        }
        store.insert(RESET_OAUTH_ACCOUNT, "fake-secret-155");

        for (table, count) in table_counts(pool).await {
            assert!(count > 0, "seed a row into {table}");
        }
        assert!(count_all_rows(pool, "sqlite_sequence").await > 0);
    }

    async fn assert_reset_state(pool: &Pool<Sqlite>) {
        for (table, count) in table_counts(pool).await {
            if table != "settings" {
                assert_eq!(count, 0, "{table} must be empty after reset");
            }
        }
        // AUTOINCREMENT counters restart like in a new database.
        assert_eq!(count_all_rows(pool, "sqlite_sequence").await, 0);
        // Only the internal API log fence remains: every setting reads as its built-in default.
        assert_eq!(setting_keys(pool).await, [API_LOG_FENCE_KEY]);
        assert!(read_settings_rows(pool)
            .await
            .expect("read settings")
            .0
            .is_empty());
    }

    fn assert_counts_kept_except_settings(before: &[(String, i64)], after: &[(String, i64)]) {
        assert_eq!(before.len(), after.len());
        for ((table, before), (_, after)) in before.iter().zip(after) {
            if table != "settings" {
                assert_eq!(after, before, "{table} must keep its rows");
            }
        }
    }

    async fn setting_keys(pool: &Pool<Sqlite>) -> Vec<String> {
        sqlx::query_scalar("SELECT key FROM settings ORDER BY key")
            .fetch_all(pool)
            .await
            .expect("setting keys")
    }

    /// Reads the provider's token without refreshing; an `Auth` error means signed out.
    async fn read_oauth_token(
        store: &FakeStore,
        pool: &Pool<Sqlite>,
    ) -> Result<String, openai_oauth::OAuthError> {
        openai_oauth::ensure_valid_token_with(store, pool, RESET_OAUTH_PROVIDER, |_| async {
            Err::<openai_oauth::OAuthTokens, String>("refresh must not run".to_string())
        })
        .await
    }

    #[tokio::test]
    async fn reset_all_empties_every_table_and_stays_empty_after_reopen() {
        let dir = std::env::temp_dir().join(format!("transnovel-155-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let url = format!("sqlite:{}", dir.join("novels.db").display());
        let pool = crate::db::open_test_database(&url).await;
        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;

        reset_all_with_pool(&store, &pool).await.expect("reset");
        assert_reset_state(&pool).await;
        assert!(store.is_empty());

        // Reopening runs the startup migrations again, like an app restart.
        pool.close().await;
        let pool = crate::db::open_test_database(&url).await;
        assert_reset_state(&pool).await;
        let store = store.reopen();
        assert!(store.is_empty());

        reset_all_with_pool(&store, &pool)
            .await
            .expect("a second reset succeeds");
        assert_reset_state(&pool).await;
        assert!(matches!(
            read_oauth_token(&store, &pool).await,
            Err(openai_oauth::OAuthError::Auth(_))
        ));

        pool.close().await;
        std::fs::remove_dir_all(&dir).expect("remove temp dir");
    }

    #[tokio::test]
    async fn reset_all_rolls_back_every_table_when_a_delete_fails_midway() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;
        sqlx::query(
            "CREATE TRIGGER fail_reset BEFORE DELETE ON api_keys
             BEGIN SELECT RAISE(ABORT, 'injected reset failure'); END",
        )
        .execute(&pool)
        .await
        .expect("create failing trigger");
        let before = table_counts(&pool).await;

        let error = reset_all_with_pool(&store, &pool)
            .await
            .expect_err("the injected failure must surface");
        assert!(error.contains("injected reset failure"), "{error}");

        assert_counts_kept_except_settings(&before, &table_counts(&pool).await);
        // The credential cleanup committed before the data transaction: the store entry and every
        // settings copy of the secrets are gone, so no later read can migrate them back.
        assert!(store.is_empty());
        assert_eq!(setting_keys(&pool).await, ["language", "llm_providers"]);
        let providers: String =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'llm_providers'")
                .fetch_one(&pool)
                .await
                .expect("providers");
        assert!(!providers.contains("fake-legacy-access-155"), "{providers}");
        assert!(matches!(
            read_oauth_token(&store, &pool).await,
            Err(openai_oauth::OAuthError::Auth(_))
        ));
        assert!(store.is_empty());

        sqlx::query("DROP TRIGGER fail_reset")
            .execute(&pool)
            .await
            .expect("drop trigger");
        reset_all_with_pool(&store, &pool).await.expect("retry");
        assert_reset_state(&pool).await;
    }

    #[tokio::test]
    async fn reset_all_keeps_app_data_when_credential_cleanup_fails() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;
        let before = table_counts(&pool).await;
        FakeStore::switch(&store.fail_delete, true);

        let error = reset_all_with_pool(&store, &pool)
            .await
            .expect_err("a credential store failure must surface");
        assert!(!error.contains("fake-"), "{error}");

        assert_counts_kept_except_settings(&before, &table_counts(&pool).await);
        assert!(store.entry(RESET_OAUTH_ACCOUNT).is_some());
        // The deletion marker keeps the provider signed out, also after a restart.
        let restarted = store.reopen();
        assert!(matches!(
            read_oauth_token(&restarted, &pool).await,
            Err(openai_oauth::OAuthError::Auth(_))
        ));
        assert!(!setting_keys(&pool)
            .await
            .contains(&"openai_oauth_provider-oauth_refresh_token".to_string()));

        reset_all_with_pool(&restarted, &pool)
            .await
            .expect("retry after the store recovers");
        assert_reset_state(&pool).await;
        assert!(restarted.is_empty());
    }

    #[tokio::test]
    async fn reset_all_stops_when_a_sign_in_lands_after_credential_cleanup() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;
        // Stands in for a sign-in that completes after the credential cleanup removed the
        // deletion marker and before the data transaction starts.
        sqlx::query(
            "CREATE TRIGGER late_sign_in AFTER DELETE ON settings
             WHEN OLD.key = 'openai_oauth_provider-oauth_deleting'
             BEGIN
                 INSERT INTO settings (key, value)
                 VALUES ('openai_oauth_provider-oauth_expires_at', '4102444800');
             END",
        )
        .execute(&pool)
        .await
        .expect("create sign-in trigger");
        let before = table_counts(&pool).await;

        let error = reset_all_with_pool(&store, &pool)
            .await
            .expect_err("a sign-in during the reset must stop it");
        assert!(!error.is_empty());

        assert_counts_kept_except_settings(&before, &table_counts(&pool).await);
        assert!(setting_keys(&pool)
            .await
            .contains(&"openai_oauth_provider-oauth_expires_at".to_string()));

        sqlx::query("DROP TRIGGER late_sign_in")
            .execute(&pool)
            .await
            .expect("drop trigger");
        // The late sign-in also wrote its credential store entry.
        store.insert(RESET_OAUTH_ACCOUNT, "fake-late-secret-155");
        reset_all_with_pool(&store, &pool).await.expect("retry");
        assert_reset_state(&pool).await;
        assert!(store.is_empty());
    }

    const NEW_PROVIDER: &str = "provider-new";
    const NEW_ACCOUNT: &str = "openai-oauth:provider-new";

    fn fake_tokens(label: &str) -> openai_oauth::OAuthTokens {
        openai_oauth::OAuthTokens {
            access_token: format!("fake-{label}-access-155"),
            refresh_token: format!("fake-{label}-refresh-155"),
            expires_in: 3600,
            email: None,
        }
    }

    fn draft_provider() -> openai_oauth::NewOAuthProvider {
        openai_oauth::NewOAuthProvider {
            id: uuid::Uuid::new_v4().to_string(),
            name: "New account".into(),
            base_url: "https://chatgpt.com".into(),
        }
    }

    #[tokio::test]
    async fn oauth_draft_saves_only_the_matching_provider_and_keeps_tokens_in_the_store() {
        let pool = seeded_secret_pool().await;
        let store = FakeStore::default();
        let before = settings_rows(&pool).await;
        let provider = draft_provider();
        let start = || {
            openai_oauth::OAuthDraft::start(&pool, provider.id.clone(), async {
                Ok(openai_oauth::OAuthTokens {
                    email: Some("draft@example.com".into()),
                    ..fake_tokens("draft")
                })
            })
        };
        let mut resources = tauri::ResourceTable::default();
        let cancelled = resources.add(start().await.unwrap());
        resources
            .take::<openai_oauth::OAuthDraft>(cancelled)
            .unwrap();
        assert!(!resources.has(cancelled));
        let draft = start().await.unwrap();
        let email = draft.email();
        let draft_id = resources.add(draft);
        assert_eq!(
            serde_json::to_value(OpenAIOAuthStatus {
                authenticated: true,
                email
            })
            .unwrap(),
            serde_json::json!({ "authenticated": true, "email": "draft@example.com" })
        );
        let draft = resources
            .take::<openai_oauth::OAuthDraft>(draft_id)
            .unwrap();
        assert!(resources
            .take::<openai_oauth::OAuthDraft>(draft_id)
            .is_err());
        draft
            .save(&store, &pool, &draft_provider())
            .await
            .unwrap_err();
        assert_eq!(settings_rows(&pool).await, before);
        assert!(store.is_empty());

        draft.save(&store, &pool, &provider).await.unwrap();
        draft.save(&store, &pool, &provider).await.unwrap_err();
        let stored = stored_providers(&pool).await;
        assert_eq!(by_id(&stored, "p-gemini")["apiKey"], DB_GEMINI_KEY);
        assert_eq!(by_id(&stored, "p-oauth")["apiKey"], DB_OAUTH_ACCESS);
        assert_eq!(by_id(&stored, &provider.id)["type"], "openai-oauth");
        assert_eq!(by_id(&stored, &provider.id)["apiKey"], "");
        let view = frontend_settings_with_pool(&pool, None).await.unwrap();
        assert!(by_id(&view_providers(&view), &provider.id)
            .get("apiKey")
            .is_none());
        save_view_providers(&pool, &view_providers(&view)).await;

        let expiry = format!("openai_oauth_{}_expires_at", provider.id);
        put_setting(&pool, &expiry, "1").await;
        let token =
            openai_oauth::ensure_valid_token_with(&store, &pool, &provider.id, |used| async move {
                assert_eq!(used, fake_tokens("draft").refresh_token);
                Ok(fake_tokens("rotated"))
            })
            .await
            .unwrap();
        assert_eq!(token, fake_tokens("rotated").access_token);
        for text in [
            format!("{:?}", settings_rows(&pool).await),
            serde_json::to_string(&view).unwrap(),
        ] {
            for tokens in [fake_tokens("draft"), fake_tokens("rotated")] {
                assert_hidden(&text, &[&tokens.access_token, &tokens.refresh_token]);
            }
        }
        reset_all_with_pool(&store, &pool).await.unwrap();
        assert!(store.is_empty());
        assert_reset_state(&pool).await;
    }

    #[tokio::test]
    async fn oauth_draft_cannot_restore_a_provider_after_reset_during_login() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        let provider = draft_provider();
        let draft = openai_oauth::OAuthDraft::start(&pool, provider.id.clone(), async {
            reset_all_with_pool(&store, &pool).await?;
            Ok(fake_tokens("late"))
        })
        .await
        .unwrap();
        draft.save(&store, &pool, &provider).await.unwrap_err();
        assert_reset_state(&pool).await;
        assert!(store.is_empty());
    }

    #[tokio::test]
    async fn oauth_draft_preserves_existing_and_unreadable_provider_settings() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        let provider = draft_provider();
        let draft = openai_oauth::OAuthDraft::start(&pool, provider.id.clone(), async {
            Ok(fake_tokens("draft"))
        })
        .await
        .unwrap();
        let existing = serde_json::json!([{
            "id": provider.id, "type": "gemini", "apiKey": DB_GEMINI_KEY
        }])
        .to_string();
        for value in [existing.as_str(), "not-json", ""] {
            put_setting(&pool, "llm_providers", value).await;
            let before = settings_rows(&pool).await;
            draft.save(&store, &pool, &provider).await.unwrap_err();
            assert_eq!(settings_rows(&pool).await, before);
            assert!(store.is_empty());
        }
    }

    #[tokio::test]
    async fn oauth_draft_recovers_failed_chunk_writes_and_commits_after_reopening() {
        for fail_commit in [false, true] {
            for fail_delete in [false, true] {
                let dir =
                    std::env::temp_dir().join(format!("transnovel-160-{}", uuid::Uuid::new_v4()));
                std::fs::create_dir(&dir).unwrap();
                let url = format!("sqlite:{}", dir.join("novels.db").display());
                let pool = crate::db::open_test_database(&url).await;
                let store = FakeStore::default();
                let provider = draft_provider();
                put_setting(&pool, "llm_providers", &db_providers_json()).await;
                let before = settings_rows(&pool).await;
                let draft = openai_oauth::OAuthDraft::start(&pool, provider.id.clone(), async {
                    Ok(openai_oauth::OAuthTokens {
                        access_token: "a".repeat(3000),
                        ..fake_tokens("draft")
                    })
                })
                .await
                .unwrap();
                if fail_commit {
                    // The deferred constraint rejects COMMIT after the store accepted the pair.
                    sqlx::raw_sql(
                        "CREATE TABLE draft_check (id INTEGER REFERENCES novels(id) DEFERRABLE INITIALLY DEFERRED);
                         CREATE TRIGGER fail_draft_commit AFTER INSERT ON settings
                         WHEN NEW.key LIKE 'openai_oauth_%_expires_at'
                         BEGIN INSERT INTO draft_check VALUES (999); END;",
                    )
                    .execute(&pool)
                    .await
                    .unwrap();
                } else {
                    FakeStore::matching(&store.fail_set_matching, Some(":a:1"));
                }
                FakeStore::switch(&store.fail_delete, fail_delete);
                let error = draft.save(&store, &pool, &provider).await.unwrap_err();
                if fail_commit && !fail_delete {
                    assert!(error.to_string().contains("FOREIGN KEY"), "{error}");
                }
                pool.close().await;

                let pool = crate::db::open_test_database(&url).await;
                let store = store.reopen();
                if !fail_delete {
                    assert_eq!(settings_rows(&pool).await, before);
                    assert!(store.is_empty());
                } else {
                    let account = format!("openai-oauth:{}", provider.id);
                    assert!(store.entry(&format!("{account}:a:0")).is_some());
                    assert_eq!(store.entry(&account).is_some(), fail_commit);
                    let marker = format!("openai_oauth_{}_deleting", provider.id);
                    let mut rows = settings_rows(&pool).await;
                    let owner = rows.iter().find(|(key, _)| key == &marker).unwrap();
                    assert!(uuid::Uuid::try_parse(&owner.1).is_ok());
                    rows.retain(|(key, _)| key != &marker);
                    assert_eq!(rows, before);
                    let view = frontend_settings_with_pool(&pool, None).await.unwrap();
                    assert!(!serde_json::to_string(&view).unwrap().contains(&provider.id));
                    assert!(matches!(
                        openai_oauth::ensure_valid_token_with(
                            &store,
                            &pool,
                            &provider.id,
                            |_| async { panic!("an interrupted save must not refresh") }
                        )
                        .await,
                        Err(openai_oauth::OAuthError::Auth(_))
                    ));
                    let entries = store.values();
                    let retry =
                        openai_oauth::OAuthDraft::start(&pool, provider.id.clone(), async {
                            Ok(fake_tokens("other"))
                        })
                        .await
                        .unwrap();
                    retry.save(&store, &pool, &provider).await.unwrap_err();
                    assert_eq!(store.values(), entries);
                    reset_all_with_pool(&store, &pool).await.unwrap();
                    assert_reset_state(&pool).await;
                    assert!(store.is_empty());
                }
                pool.close().await;
                std::fs::remove_dir_all(&dir).unwrap();
            }
        }
    }

    #[tokio::test]
    async fn oauth_draft_cannot_finish_or_clean_up_another_owners_reservation() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        let provider = draft_provider();
        let marker = format!("openai_oauth_{}_deleting", provider.id);
        let draft = openai_oauth::OAuthDraft::start(&pool, provider.id.clone(), async {
            Ok(fake_tokens("draft"))
        })
        .await
        .unwrap();
        // Another operation takes ownership before the second write transaction.
        sqlx::query(
            "CREATE TRIGGER replace_draft_owner AFTER INSERT ON settings
             WHEN NEW.key LIKE 'openai_oauth_%_deleting'
             BEGIN UPDATE settings SET value = 'another-owner' WHERE key = NEW.key; END",
        )
        .execute(&pool)
        .await
        .unwrap();
        draft.save(&store, &pool, &provider).await.unwrap_err();
        assert_eq!(
            settings_rows(&pool).await,
            [(marker, "another-owner".to_string())]
        );
        assert!(store.is_empty());

        let gemini = serde_json::json!([{
            "id": provider.id, "type": "gemini", "apiKey": DB_GEMINI_KEY
        }]);
        put_setting(&pool, "llm_providers", &gemini.to_string()).await;
        openai_oauth::delete_all_credentials_with(&store, &pool)
            .await
            .unwrap();
        assert_eq!(
            by_id(&stored_providers(&pool).await, &provider.id)["apiKey"],
            DB_GEMINI_KEY
        );
    }

    #[tokio::test]
    async fn oauth_draft_interrupted_after_a_chunk_write_is_still_discoverable() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        let provider = draft_provider();
        let marker = format!("openai_oauth_{}_deleting", provider.id);
        let chunk = format!("openai-oauth:{}:a:0", provider.id);
        let draft = openai_oauth::OAuthDraft::start(&pool, provider.id.clone(), async {
            Ok(fake_tokens("interrupted"))
        })
        .await
        .unwrap();
        let writer = store.reopen();
        // Unwind at read-back, before the save can commit or run its compensation.
        writer.after_get(&chunk, || {
            panic!("simulated interruption after store write")
        });
        let db = pool.clone();
        let task = tokio::spawn(async move { draft.save(&writer, &db, &provider).await });
        assert!(task.await.unwrap_err().is_panic());
        assert!(store.entry(&chunk).is_some());
        assert_eq!(setting_keys(&pool).await, [marker]);
        reset_all_with_pool(&store.reopen(), &pool).await.unwrap();
        assert_reset_state(&pool).await;
        assert!(store.is_empty());
    }

    /// Seeds a saved OAuth provider for the existing-provider sign-in path.
    async fn persist_new_provider(pool: &Pool<Sqlite>) {
        let current: Option<String> =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'llm_providers'")
                .fetch_optional(pool)
                .await
                .expect("read providers");
        let mut providers: Vec<serde_json::Value> = current
            .map(|json| serde_json::from_str(&json).expect("providers json"))
            .unwrap_or_default();
        if !providers.iter().any(|p| p["id"] == NEW_PROVIDER) {
            providers.push(
                serde_json::json!({"id": NEW_PROVIDER, "type": "openai-oauth", "apiKey": ""}),
            );
        }
        set_setting_with_pool(
            pool,
            "llm_providers",
            &serde_json::to_string(&providers).unwrap(),
        )
        .await
        .expect("persist provider");
    }

    async fn sign_in_new_provider(store: &FakeStore, pool: &Pool<Sqlite>, label: &str) {
        persist_new_provider(pool).await;
        let ticket = openai_oauth::begin_login_with(pool, NEW_PROVIDER)
            .await
            .expect("begin sign-in");
        openai_oauth::complete_login_with(store, pool, NEW_PROVIDER, &ticket, &fake_tokens(label))
            .await
            .expect("complete sign-in");
        let token = openai_oauth::ensure_valid_token_with(store, pool, NEW_PROVIDER, |_| async {
            Err::<openai_oauth::OAuthTokens, String>("refresh must not run".to_string())
        })
        .await
        .expect("signed in");
        assert_eq!(token, format!("fake-{label}-access-155"));
    }

    #[tokio::test]
    async fn interrupted_reset_recovers_on_reopen_without_rerunning_it() {
        let dir = std::env::temp_dir().join(format!("transnovel-155-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let url = format!("sqlite:{}", dir.join("novels.db").display());
        let pool = crate::db::open_test_database(&url).await;
        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;
        // The credential store stays locked and every cleanup of the run's own rows fails, so
        // the reset stops the way an interrupted process leaves it.
        sqlx::query(
            "CREATE TRIGGER keep_reset_rows BEFORE DELETE ON settings
             WHEN OLD.key NOT LIKE 'openai_oauth_%'
             BEGIN SELECT RAISE(ABORT, 'injected cleanup failure'); END",
        )
        .execute(&pool)
        .await
        .expect("cleanup failure trigger");
        FakeStore::switch(&store.fail_delete, true);
        reset_all_with_pool(&store, &pool)
            .await
            .expect_err("credential failure");
        let before = table_counts(&pool).await;
        pool.close().await;

        let pool = crate::db::open_test_database(&url).await;
        assert_counts_kept_except_settings(&before, &table_counts(&pool).await);
        let keys = setting_keys(&pool).await;
        assert!(
            keys.contains(&"openai_oauth_provider-oauth_deleting".to_string()),
            "the provider stays signed out: {keys:?}"
        );
        assert!(matches!(
            read_oauth_token(&store.reopen(), &pool).await,
            Err(openai_oauth::OAuthError::Auth(_))
        ));
        sqlx::query("DROP TRIGGER keep_reset_rows")
            .execute(&pool)
            .await
            .expect("drop trigger");
        sign_in_new_provider(&store.reopen(), &pool, "after-reopen").await;

        pool.close().await;
        std::fs::remove_dir_all(&dir).expect("remove temp dir");
    }

    #[tokio::test]
    async fn sign_in_ticket_needs_a_provider_id_the_reset_can_find() {
        let pool = full_test_pool().await;
        openai_oauth::begin_login_with(&pool, "")
            .await
            .expect_err("an empty provider id hides the ticket from the reset");
        assert!(setting_keys(&pool).await.is_empty());
    }

    #[tokio::test]
    async fn reset_all_removes_credentials_of_a_provider_that_appears_after_discovery() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;
        // Stands in for a new provider whose sign-in completes after the discovery: its rows land
        // while the known provider is marked, and its secret is already in the store.
        sqlx::query(
            "CREATE TRIGGER late_new_sign_in AFTER INSERT ON settings
             WHEN NEW.key = 'openai_oauth_provider-oauth_deleting'
             BEGIN
                 INSERT INTO settings (key, value) VALUES
                     ('openai_oauth_provider-new_expires_at', '4102444800'),
                     ('openai_oauth_provider-new_email', 'new@example.com');
             END",
        )
        .execute(&pool)
        .await
        .expect("create sign-in trigger");
        store.insert(NEW_ACCOUNT, "fake-new-secret-155");

        let outcome = reset_all_with_pool(&store, &pool)
            .await
            .expect("the final credential transaction finds the new provider");
        assert_eq!(outcome, ResetAllOutcome::Completed);
        assert_reset_state(&pool).await;
        assert!(store.is_empty(), "{:?}", store.values());

        sign_in_new_provider(&store, &pool, "after-reset").await;
    }

    #[tokio::test]
    async fn sign_ins_started_before_reset_are_discarded() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;
        let known = openai_oauth::begin_login_with(&pool, RESET_OAUTH_PROVIDER)
            .await
            .expect("begin known");
        persist_new_provider(&pool).await;
        let new = openai_oauth::begin_login_with(&pool, NEW_PROVIDER)
            .await
            .expect("begin new");

        reset_all_with_pool(&store, &pool).await.expect("reset");

        for (provider, ticket) in [(RESET_OAUTH_PROVIDER, known), (NEW_PROVIDER, new)] {
            openai_oauth::complete_login_with(
                &store,
                &pool,
                provider,
                &ticket,
                &fake_tokens("queued"),
            )
            .await
            .expect_err("a sign-in started before the reset must not survive it");
        }
        assert!(store.is_empty(), "{:?}", store.values());
        assert_reset_state(&pool).await;
    }

    #[tokio::test]
    async fn sign_in_works_after_a_failed_reset_and_the_retry_removes_it() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;
        FakeStore::switch(&store.fail_delete, true);
        reset_all_with_pool(&store, &pool)
            .await
            .expect_err("credential failure");

        let store = store.reopen();
        sign_in_new_provider(&store, &pool, "after-failure").await;

        reset_all_with_pool(&store, &pool).await.expect("retry");
        assert_reset_state(&pool).await;
        assert!(store.is_empty(), "{:?}", store.values());
    }

    #[tokio::test]
    async fn reset_all_reports_busy_and_changes_nothing_while_work_runs() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;
        let counts = table_counts(&pool).await;
        let keys = setting_keys(&pool).await;
        let work = crate::services::work_lease::begin_work(&pool)
            .await
            .expect("start work");

        let outcome = reset_all_with_pool(&store, &pool)
            .await
            .expect("a busy reset is not a failure");
        assert_eq!(outcome, ResetAllOutcome::Busy);
        assert_counts_kept_except_settings(&counts, &table_counts(&pool).await);
        assert_eq!(
            setting_keys(&pool)
                .await
                .into_iter()
                .filter(|key| !key.starts_with("work_lease:"))
                .collect::<Vec<_>>(),
            keys
        );
        assert!(store.entry(RESET_OAUTH_ACCOUNT).is_some());

        work.end().await.expect("end work");
        let outcome = reset_all_with_pool(&store, &pool)
            .await
            .expect("reset after the work ended");
        assert_eq!(outcome, ResetAllOutcome::Completed);
        assert_reset_state(&pool).await;
    }

    #[tokio::test]
    async fn work_started_during_the_reset_stops_the_data_deletion() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;
        // Stands in for a translation or watchlist add that starts after the busy check: its lease
        // lands while the credential cleanup marks the known provider.
        sqlx::query(
            "CREATE TRIGGER late_work AFTER INSERT ON settings
             WHEN NEW.key = 'openai_oauth_provider-oauth_deleting'
             BEGIN
                 INSERT INTO settings (key, value) VALUES ('work_lease:late', '1');
             END",
        )
        .execute(&pool)
        .await
        .expect("create work trigger");
        let before = table_counts(&pool).await;

        reset_all_with_pool(&store, &pool)
            .await
            .expect_err("the data transaction must not delete under running work");
        assert_counts_kept_except_settings(&before, &table_counts(&pool).await);

        sqlx::query("DROP TRIGGER late_work")
            .execute(&pool)
            .await
            .expect("drop trigger");
        sqlx::query("DELETE FROM settings WHERE key = 'work_lease:late'")
            .execute(&pool)
            .await
            .expect("end work");
        reset_all_with_pool(&store, &pool).await.expect("retry");
        assert_reset_state(&pool).await;
    }

    async fn remove_llm_entries(
        pool: &Pool<Sqlite>,
        key: &str,
        ids: &[&str],
    ) -> Result<(), String> {
        let list = ListChanges {
            changed: Vec::new(),
            removed_ids: ids.iter().map(|id| id.to_string()).collect(),
        };
        let mut changes = LlmChanges::default();
        if key == "llm_providers" {
            changes.providers = list;
        } else {
            changes.models = list;
        }
        save_llm_changes(pool, &changes, None, None).await.map(drop)
    }

    #[tokio::test]
    async fn desktop_release_concurrent_saves_survive_a_failed_read() {
        let (first, path) = setup_two_connection_pool().await;
        let second = crate::db::open_test_database(&format!("sqlite:{}", path.display())).await;
        let edit = |id: &str| {
            let mut changes = LlmChanges::default();
            changes.providers.changed.push(serde_json::json!({
                "id": id, "name": id, "type": "gemini", "apiKey": format!("fake-{id}")
            }));
            changes
        };
        let a = edit("alpha");
        let b = edit("beta");

        // Hold both saves at the database until each pool has lent out its writer.
        let lock = first.begin_with("BEGIN IMMEDIATE").await.unwrap();
        let release = async {
            tokio::time::timeout(std::time::Duration::from_secs(3), async {
                while first.size() < 2 || first.num_idle() != 0 || second.num_idle() != 0 {
                    tokio::task::yield_now().await;
                }
            })
            .await
            .expect("both writers must be in flight");
            lock.commit().await.unwrap();
        };
        let (left, right, ()) = tokio::join!(
            save_llm_changes(&first, &a, None, None),
            save_llm_changes(&second, &b, None, None),
            release,
        );
        let left = view_providers(&left.unwrap());
        let right = view_providers(&right.unwrap());
        assert_eq!(by_id(&left, "alpha")["apiKeyConfigured"], true);
        assert_eq!(by_id(&right, "beta")["apiKeyConfigured"], true);
        let mut counts = [left.len(), right.len()];
        counts.sort();
        assert_eq!(counts, [1, 2]);

        // Fail the read immediately while the other instance holds an exclusive lock.
        sqlx::query("PRAGMA busy_timeout = 0")
            .execute(&second)
            .await
            .unwrap();
        let lock = first.begin_with("BEGIN EXCLUSIVE").await.unwrap();
        let failure = frontend_settings_with_pool(&second, None)
            .await
            .unwrap_err();
        assert!(failure.contains("locked"), "{failure}");
        lock.commit().await.unwrap();

        let view = view_providers(&frontend_settings_with_pool(&second, None).await.unwrap());
        let stored = stored_providers(&first).await;
        assert_eq!(view.len(), 2);
        for id in ["alpha", "beta"] {
            assert_eq!(by_id(&stored, id)["apiKey"], format!("fake-{id}"));
            assert_eq!(by_id(&view, id)["apiKeyConfigured"], true);
            assert!(by_id(&view, id).get("apiKey").is_none());
        }
        first.close().await;
        second.close().await;
        std::fs::remove_file(path).unwrap();
    }

    #[tokio::test]
    async fn a_list_save_keeps_the_entries_another_instance_stored() {
        let dir = std::env::temp_dir().join(format!("transnovel-181-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("sqlite:{}", dir.join("novels.db").display());
        let first = crate::db::open_test_database(&url).await;
        let second = crate::db::open_test_database(&url).await;
        let gemini = |id: &str, key: &str| {
            serde_json::json!([{"id": id, "type": "gemini", "name": id, "apiKey": key}]).to_string()
        };
        let model = |id: &str| {
            serde_json::json!([{"id": id, "name": id, "providerId": "p-old", "modelId": "g"}])
                .to_string()
        };
        for (key, value) in [
            ("llm_providers", gemini("p-old", "fake-old-181")),
            ("llm_models", model("m-old")),
        ] {
            set_setting_with_pool(&first, key, &value).await.unwrap();
        }

        // The second instance loads the lists. Then the first one adds to them and replaces a key.
        let loaded = view_providers(&frontend_settings_with_pool(&second, None).await.unwrap());
        for (key, value) in [
            ("llm_providers", gemini("p-new", "fake-new-181")),
            ("llm_providers", gemini("p-old", "fake-replaced-181")),
            ("llm_models", model("m-new")),
        ] {
            set_setting_with_pool(&first, key, &value).await.unwrap();
        }
        let mut renamed = loaded[0].clone();
        renamed["name"] = "Renamed".into();
        let renamed = serde_json::Value::Array(vec![renamed]).to_string();
        set_setting_with_pool(&second, "llm_providers", &renamed)
            .await
            .unwrap();
        remove_llm_entries(&second, "llm_models", &["m-old"])
            .await
            .unwrap();

        let stored = stored_providers(&first).await;
        assert_eq!(stored.len(), 2);
        assert_eq!(by_id(&stored, "p-old")["name"], "Renamed");
        assert_eq!(by_id(&stored, "p-old")["apiKey"], "fake-replaced-181");
        assert_eq!(by_id(&stored, "p-new")["apiKey"], "fake-new-181");
        let (settings, _) = read_settings_rows(&first).await.unwrap();
        let models: serde_json::Value =
            serde_json::from_str(&setting_value(&settings, "llm_models").unwrap()).unwrap();
        assert_eq!(models.as_array().unwrap().len(), 1);
        assert_eq!(models[0]["id"], "m-new");

        // A deleted provider goes away with its key.
        remove_llm_entries(&second, "llm_providers", &["p-old"])
            .await
            .unwrap();
        let (settings, _) = read_settings_rows(&first).await.unwrap();
        let providers = setting_value(&settings, "llm_providers").unwrap();
        assert!(!providers.contains("fake-replaced-181"));
        assert!(providers.contains("fake-new-181"));

        save_setting(&second, "llm_providers", "[]", None)
            .await
            .expect_err("a complete list");
        // An entry that a later save could not address is refused.
        for invalid in ["not json", r#"[{"name":"no id"}]"#, r#"[{"id":""}]"#] {
            for key in ["llm_providers", "llm_models"] {
                set_setting_with_pool(&second, key, invalid)
                    .await
                    .expect_err("invalid entries");
            }
        }
        let (settings, _) = read_settings_rows(&first).await.unwrap();
        assert_eq!(
            setting_value(&settings, "llm_providers").unwrap(),
            providers
        );
        first.close().await;
        second.close().await;
        std::fs::remove_dir_all(dir).unwrap();
    }

    #[tokio::test]
    async fn a_deletion_covers_the_models_another_instance_added_or_selected() {
        let pool = setup_test_pool().await;
        let model = |id: &str, provider: &str| serde_json::json!({"id": id, "name": id, "providerId": provider, "modelId": "g"});
        let providers = r#"[{"id":"p-1","type":"gemini","apiKey":"fake-1"},{"id":"p-2","type":"gemini","apiKey":"fake-2"}]"#;
        let models = serde_json::json!([
            model("m-1", "p-1"),
            model("m-2", "p-2"),
            model("m-3", "p-1"),
            model("m-4", "p-2")
        ]);
        let state = || async {
            let (settings, _) = read_settings_rows(&pool).await.unwrap();
            let models: Vec<serde_json::Value> =
                serde_json::from_str(&setting_value(&settings, "llm_models").unwrap()).unwrap();
            let ids: Vec<String> = models
                .iter()
                .map(|m| m["id"].as_str().unwrap().to_string())
                .collect();
            (ids, setting_value(&settings, "active_model_id").unwrap())
        };
        for (key, value) in [
            ("llm_providers", providers),
            ("llm_models", &models.to_string()),
            ("active_model_id", "m-2"),
        ] {
            set_setting_with_pool(&pool, key, value).await.unwrap();
        }

        // The caller does not know that another instance selected m-2.
        remove_llm_entries(&pool, "llm_models", &["m-2"])
            .await
            .unwrap();
        assert_eq!(
            state().await,
            (vec!["m-1".into(), "m-3".into(), "m-4".into()], "m-1".into())
        );
        // A deletion of another model keeps the selection.
        remove_llm_entries(&pool, "llm_models", &["m-3"])
            .await
            .unwrap();
        assert_eq!(state().await.1, "m-1");

        // The caller does not know the models of the provider.
        remove_llm_entries(&pool, "llm_providers", &["p-1"])
            .await
            .unwrap();
        assert_eq!(state().await, (vec!["m-4".into()], "m-4".into()));
        remove_llm_entries(&pool, "llm_providers", &["p-2"])
            .await
            .unwrap();
        assert_eq!(state().await, (vec![], String::new()));

        // One save adds a provider and its models; the first added model becomes active.
        let changes = |json: serde_json::Value| serde_json::from_value::<LlmChanges>(json).unwrap();
        let add = changes(serde_json::json!({
            "providers": {"changed": [{"id": "p-3", "type": "gemini", "apiKey": "fake-3"}], "removedIds": []},
            "models": {"changed": [model("m-5", "p-3"), model("m-6", "p-3")], "removedIds": []},
        }));
        save_llm_changes(&pool, &add, None, None).await.unwrap();
        assert_eq!(
            state().await,
            (vec!["m-5".into(), "m-6".into()], "m-5".into())
        );

        // A model of a provider that another instance deleted is dropped, also when selected.
        let stale = changes(serde_json::json!({
            "models": {"changed": [model("m-7", "p-gone")], "removedIds": []},
            "activeModelId": "m-7", "useStreaming": false,
        }));
        save_llm_changes(&pool, &stale, None, None).await.unwrap();
        assert_eq!(
            state().await,
            (vec!["m-5".into(), "m-6".into()], "m-5".into())
        );

        // An explicit selection wins, and an entry that is both changed and removed stays usable.
        let select = changes(serde_json::json!({
            "providers": {"changed": [{"id": "p-3", "type": "gemini"}], "removedIds": ["p-3"]},
            "activeModelId": "m-6",
        }));
        save_llm_changes(&pool, &select, None, None).await.unwrap();
        assert_eq!(
            state().await,
            (vec!["m-5".into(), "m-6".into()], "m-6".into())
        );
        remove_llm_entries(&pool, "llm_providers", &["p-3"])
            .await
            .unwrap();

        // An edited model is not an added one.
        put_setting(&pool, "llm_providers", providers).await;
        put_setting(&pool, "llm_models", &models.to_string()).await;
        put_setting(&pool, "active_model_id", "m-1").await;
        let mut edited = model("m-3", "p-1");
        edited["name"] = "Edited".into();
        let replace = changes(serde_json::json!({
            "models": {"changed": [edited, model("m-8", "p-2")], "removedIds": ["m-1"]},
        }));
        save_llm_changes(&pool, &replace, None, None).await.unwrap();
        assert_eq!(state().await.1, "m-8");
        let edit = changes(serde_json::json!({
            "models": {"changed": [model("m-3", "p-1")], "removedIds": ["m-8"]},
        }));
        save_llm_changes(&pool, &edit, None, None).await.unwrap();
        assert_eq!(state().await.1, "m-2");

        // A missing provider does not hide an entry without an id.
        let invalid = r#"[{"id":"","providerId":"p-gone"}]"#;
        set_setting_with_pool(&pool, "llm_models", invalid)
            .await
            .expect_err("no id");
        remove_llm_entries(&pool, "llm_providers", &["p-1", "p-2"])
            .await
            .unwrap();

        // A view that cannot be read rolls the save back.
        let config =
            std::env::temp_dir().join(format!("transnovel-181-{}.yaml", uuid::Uuid::new_v4()));
        std::fs::write(&config, "not: [valid").unwrap();
        save_llm_changes(&pool, &add, None, Some(&config))
            .await
            .expect_err("unreadable config");
        std::fs::remove_file(&config).unwrap();
        assert_eq!(state().await.0, Vec::<String>::new());

        // An unreadable model list survives, and the provider and its key still go away.
        set_setting_with_pool(&pool, "llm_providers", providers)
            .await
            .unwrap();
        put_setting(&pool, "llm_models", "not json").await;
        remove_llm_entries(&pool, "llm_providers", &["p-1"])
            .await
            .unwrap();
        let (settings, _) = read_settings_rows(&pool).await.unwrap();
        assert_eq!(setting_value(&settings, "llm_models").unwrap(), "not json");
        assert!(!setting_value(&settings, "llm_providers")
            .unwrap()
            .contains("fake-1"));
    }

    #[tokio::test]
    async fn reset_blocks_settings_saves_from_another_instances_old_snapshot() {
        let dir = std::env::temp_dir().join(format!("transnovel-155-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("sqlite:{}", dir.join("novels.db").display());
        let first = crate::db::open_test_database(&url).await;
        let second = crate::db::open_test_database(&url).await;
        let store = FakeStore::default();
        let providers = r#"[{"id":"a","type":"gemini","apiKey":"fake-before-reset"}]"#;
        set_setting_with_pool(&first, "llm_providers", providers)
            .await
            .unwrap();
        let (snapshot, revision) = settings_snapshot(&second).await.unwrap();
        let pending = &snapshot
            .iter()
            .find(|s| s.key == "llm_providers")
            .unwrap()
            .value;
        assert_eq!(
            reset_all_with_pool(&store, &first).await.unwrap(),
            ResetAllOutcome::Completed
        );
        let pending = LlmChanges {
            providers: ListChanges {
                changed: serde_json::from_str(pending).unwrap(),
                removed_ids: Vec::new(),
            },
            ..Default::default()
        };
        let stale = save_llm_changes(&second, &pending, revision.as_deref(), None).await;
        let stale_prompt = save_setting(&second, "system_prompt", "old", revision.as_deref()).await;
        let (remaining, latest) = read_settings_rows(&first).await.unwrap();
        assert!(latest.is_some());
        save_setting(&second, "system_prompt", "fresh", latest.as_deref())
            .await
            .unwrap();
        let (fresh, _) = read_settings_rows(&first).await.unwrap();
        assert_eq!(fresh[0].value, "fresh");
        reset_all_with_pool(&store, &first).await.unwrap();
        assert!(
            save_setting(&second, "system_prompt", "stale", latest.as_deref())
                .await
                .is_err()
        );
        assert_reset_state(&first).await;
        first.close().await;
        second.close().await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert!(
            stale.is_err() && stale_prompt.is_err(),
            "old settings saves must fail"
        );
        assert!(remaining.is_empty());
    }

    #[tokio::test]
    async fn reset_can_recover_an_abandoned_lease_without_reopening_the_database() {
        let dir = std::env::temp_dir().join(format!("transnovel-155-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("sqlite:{}", dir.join("novels.db").display());
        let pool = crate::db::open_test_database(&url).await;
        sqlx::query("INSERT INTO settings (key, value) VALUES ('work_lease:orphan', '1')")
            .execute(&pool)
            .await
            .unwrap();
        let outcome = reset_all_with_pool(&FakeStore::default(), &pool)
            .await
            .unwrap();
        pool.close().await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(outcome, ResetAllOutcome::Completed);
    }

    #[tokio::test]
    async fn another_instance_cannot_erase_a_running_translations_lease() {
        let dir = std::env::temp_dir().join(format!("transnovel-155-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).unwrap();
        let url = format!("sqlite:{}", dir.join("novels.db").display());
        let first = crate::db::open_test_database(&url).await;
        let store = FakeStore::default();
        seed_every_table(&first, &store).await;
        let work = work_lease::begin_work(&first).await.unwrap();
        let second = crate::db::open_test_database(&url).await;
        let outcome = reset_all_with_pool(&store, &second).await.unwrap();
        work.end().await.unwrap();
        let retry = reset_all_with_pool(&store, &second).await.unwrap();
        first.close().await;
        second.close().await;
        std::fs::remove_dir_all(&dir).unwrap();
        assert_eq!(outcome, ResetAllOutcome::Busy);
        assert_eq!(retry, ResetAllOutcome::Completed);
    }

    #[tokio::test]
    async fn reopening_clears_work_leases_left_by_an_interrupted_process() {
        let dir = std::env::temp_dir().join(format!("transnovel-155-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let url = format!("sqlite:{}", dir.join("novels.db").display());
        let pool = crate::db::open_test_database(&url).await;
        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;
        // A process exit leaves its database row but releases its file lock.
        sqlx::query("INSERT INTO settings (key, value) VALUES ('work_lease:orphan', '1')")
            .execute(&pool)
            .await
            .unwrap();
        pool.close().await;

        let pool = crate::db::open_test_database(&url).await;
        let outcome = reset_all_with_pool(&store, &pool)
            .await
            .expect("reset after reopen");
        assert_eq!(outcome, ResetAllOutcome::Completed);
        assert_reset_state(&pool).await;

        pool.close().await;
        std::fs::remove_dir_all(&dir).expect("remove temp dir");
    }

    #[tokio::test]
    async fn api_logs_of_requests_started_before_a_reset_stay_deleted() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;
        let before_reset =
            crate::models::api_log::ApiLogEntry::new("POST", "/v1", "p", "openai", None);
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;

        reset_all_with_pool(&store, &pool).await.expect("reset");
        tokio::time::sleep(std::time::Duration::from_millis(2)).await;
        let after_reset =
            crate::models::api_log::ApiLogEntry::new("POST", "/v1", "p", "openai", None);
        for entry in [&before_reset, &after_reset] {
            crate::services::api_logger::save_api_log_with_pool(&pool, entry)
                .await
                .expect("save log");
        }

        let ids: Vec<String> = sqlx::query_scalar("SELECT id FROM api_logs")
            .fetch_all(&pool)
            .await
            .expect("log ids");
        assert_eq!(ids, vec![after_reset.id.clone()]);
    }

    #[tokio::test]
    async fn identity_is_not_cached_for_a_provider_that_was_signed_out() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        sign_in_new_provider(&store, &pool, "email").await;
        openai_oauth::sign_out_with(&store, &pool, NEW_PROVIDER)
            .await
            .expect("sign out");

        let current = openai_oauth::cache_identity_with(
            &store,
            &pool,
            NEW_PROVIDER,
            "fake-email-access-155",
            Some("late@example.com"),
        )
        .await
        .expect("a skipped cache write is not an error");
        assert_eq!(current, None);
        assert_eq!(setting_keys(&pool).await, ["llm_providers"]);

        sign_in_new_provider(&store, &pool, "email-again").await;
        openai_oauth::cache_identity_with(
            &store,
            &pool,
            NEW_PROVIDER,
            "fake-email-again-access-155",
            Some("now@example.com"),
        )
        .await
        .expect("cache identity");
        assert!(setting_keys(&pool)
            .await
            .contains(&"openai_oauth_provider-new_email".to_string()));
    }

    #[tokio::test]
    async fn sign_in_registered_after_the_reset_commit_is_refused_without_leftovers() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;
        // A sign-in for a previously saved provider registers after the reset.
        persist_new_provider(&pool).await;

        reset_all_with_pool(&store, &pool).await.expect("reset");
        openai_oauth::begin_login_with(&pool, NEW_PROVIDER)
            .await
            .expect_err("the reset deleted the provider the sign-in belongs to");

        assert_reset_state(&pool).await;
        assert!(store.is_empty(), "{:?}", store.values());
    }

    #[tokio::test]
    async fn sign_in_ticket_needs_a_persisted_oauth_provider() {
        let pool = full_test_pool().await;
        openai_oauth::begin_login_with(&pool, NEW_PROVIDER)
            .await
            .expect_err("a provider that is not saved");
        set_setting_with_pool(
            &pool,
            "llm_providers",
            r#"[{"id":"provider-new","type":"gemini","apiKey":"fake-gemini-key-155"}]"#,
        )
        .await
        .expect("save a non-OAuth provider");
        openai_oauth::begin_login_with(&pool, NEW_PROVIDER)
            .await
            .expect_err("a provider that is not an OAuth provider");
        assert_eq!(setting_keys(&pool).await, ["llm_providers"]);

        // A first sign-in of a saved OAuth provider on a fresh database works.
        let pool = full_test_pool().await;
        sign_in_new_provider(&FakeStore::default(), &pool, "first").await;
    }

    #[tokio::test]
    async fn settings_fall_back_to_defaults_after_reset_and_reopen() {
        let dir = std::env::temp_dir().join(format!("transnovel-155-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let url = format!("sqlite:{}", dir.join("novels.db").display());
        let keys = |settings: Vec<Setting>| settings.into_iter().map(|s| s.key).collect::<Vec<_>>();
        let pool = crate::db::open_test_database(&url).await;
        let defaults = keys(settings_or_defaults(&pool).await.expect("fresh"));
        assert!(!defaults.is_empty());

        let store = FakeStore::default();
        seed_every_table(&pool, &store).await;
        let work = crate::services::work_lease::begin_work(&pool)
            .await
            .expect("start work");
        let seeded = keys(settings_or_defaults(&pool).await.expect("seeded"));
        assert!(seeded.contains(&"language".to_string()), "{seeded:?}");
        assert!(
            !seeded.iter().any(|key| key.starts_with("work_lease:")),
            "{seeded:?}"
        );
        work.end().await.expect("end work");

        reset_all_with_pool(&store, &pool).await.expect("reset");
        assert_eq!(
            keys(settings_or_defaults(&pool).await.expect("after reset")),
            defaults
        );
        pool.close().await;
        let pool = crate::db::open_test_database(&url).await;
        assert_eq!(
            keys(settings_or_defaults(&pool).await.expect("after reopen")),
            defaults
        );

        // One stored setting replaces the defaults, as before the reset existed.
        set_setting_with_pool(&pool, "language", "en")
            .await
            .expect("save setting");
        assert_eq!(
            keys(settings_or_defaults(&pool).await.expect("saved")),
            ["language"]
        );

        pool.close().await;
        std::fs::remove_dir_all(&dir).expect("remove temp dir");
    }

    #[tokio::test]
    async fn settings_reads_hide_legacy_oauth_secrets_only() {
        let pool = setup_test_pool().await;
        let providers = r#"[{"id":"provider-oauth","type":"openai-oauth","apiKey":"fake-legacy-access-154"},{"id":"provider-gemini","type":"gemini","apiKey":"fake-gemini-key-154"}]"#;
        for (key, value) in [
            ("llm_providers", providers),
            (
                "openai_oauth_provider-oauth_refresh_token",
                "fake-legacy-refresh-154",
            ),
            ("openai_oauth_provider-oauth_email", "user@example.com"),
        ] {
            sqlx::query("INSERT INTO settings (key, value) VALUES (?, ?)")
                .bind(key)
                .bind(value)
                .execute(&pool)
                .await
                .expect("seed setting");
        }

        let (settings, _) = read_settings_rows(&pool).await.expect("read settings");
        let response = serde_json::to_string(&settings).expect("serialize");

        assert!(!response.contains("fake-legacy-access-154"), "{response}");
        assert!(!response.contains("fake-legacy-refresh-154"), "{response}");
        assert!(
            response.contains("fake-gemini-key-154"),
            "non-OAuth keys belong to #157"
        );
        assert!(response.contains("user@example.com"));
        let kept: String = sqlx::query_scalar(
            "SELECT value FROM settings WHERE key = 'openai_oauth_provider-oauth_refresh_token'",
        )
        .fetch_one(&pool)
        .await
        .expect("legacy row stays for migration");
        assert_eq!(kept, "fake-legacy-refresh-154");
    }

    #[tokio::test]
    async fn saving_llm_providers_keeps_the_stored_oauth_api_key() {
        let pool = setup_test_pool().await;
        set_setting_with_pool(
            &pool,
            "llm_providers",
            r#"[{"id":"provider-oauth","type":"openai-oauth","apiKey":""}]"#,
        )
        .await
        .expect("seed providers");

        set_setting_with_pool(
            &pool,
            "llm_providers",
            r#"[{"id":"provider-oauth","type":"openai-oauth","apiKey":"fake-stale-access-154"}]"#,
        )
        .await
        .expect("save providers");

        let saved: String =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'llm_providers'")
                .fetch_one(&pool)
                .await
                .expect("read providers");
        assert!(!saved.contains("fake-stale-access-154"), "{saved}");
    }

    #[tokio::test]
    async fn get_cache_stats_detailed_with_pool_includes_latest_novel_metadata() {
        let pool = setup_test_pool().await;

        sqlx::query(
            "INSERT INTO translation_cache
                (text_hash, site, novel_id, context_fingerprint, normalized_source,
                 original_text, translated_text, hit_count)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind("hash-1")
        .bind("syosetu")
        .bind("n6233ly")
        .bind("context")
        .bind("원문 1")
        .bind("원문 1")
        .bind("번역 1")
        .bind(10_i64)
        .execute(&pool)
        .await
        .expect("insert first cache row");
        sqlx::query(
            "INSERT INTO translation_cache
                (text_hash, site, novel_id, context_fingerprint, normalized_source,
                 original_text, translated_text, hit_count)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind("hash-2")
        .bind("syosetu")
        .bind("n6233ly")
        .bind("context")
        .bind("원문 2")
        .bind("원문 2")
        .bind("번역 2")
        .bind(5_i64)
        .execute(&pool)
        .await
        .expect("insert second cache row");
        sqlx::query(
            "INSERT INTO novels (site, novel_id, title, total_chapters) VALUES (?, ?, ?, ?)",
        )
        .bind("syosetu")
        .bind("n6233ly")
        .bind("작품 제목")
        .bind(232_i64)
        .execute(&pool)
        .await
        .expect("insert novel metadata");

        let stats = get_cache_stats_detailed_with_pool(&pool)
            .await
            .expect("get cache stats");
        assert_eq!(stats.total_count, 2);
        assert_eq!(stats.total_hits, 15);
        assert_eq!(stats.by_novel.len(), 1);
        assert_eq!(stats.by_novel[0].novel_id, "n6233ly");
        assert_eq!(stats.by_novel[0].title.as_deref(), Some("작품 제목"));
        assert_eq!(stats.by_novel[0].site.as_deref(), Some("syosetu"));
        assert_eq!(stats.by_novel[0].count, 2);
        assert_eq!(stats.by_novel[0].total_hits, 15);
    }
    #[tokio::test]
    async fn get_cache_stats_detailed_with_pool_omits_ambiguous_metadata_for_shared_novel_ids() {
        let pool = setup_test_pool().await;

        sqlx::query(
            "INSERT INTO translation_cache
                (text_hash, site, novel_id, context_fingerprint, normalized_source,
                 original_text, translated_text, hit_count)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind("hash-1")
        .bind("syosetu")
        .bind("n6233ly")
        .bind("context")
        .bind("원문 1")
        .bind("원문 1")
        .bind("번역 1")
        .bind(3_i64)
        .execute(&pool)
        .await
        .expect("insert syosetu cache row");

        sqlx::query(
            "INSERT INTO translation_cache
                (text_hash, site, novel_id, context_fingerprint, normalized_source,
                 original_text, translated_text, hit_count)
             VALUES (?, ?, ?, ?, ?, ?, ?, ?)",
        )
        .bind("hash-2")
        .bind("nocturne")
        .bind("n6233ly")
        .bind("context")
        .bind("원문 2")
        .bind("원문 2")
        .bind("번역 2")
        .bind(4_i64)
        .execute(&pool)
        .await
        .expect("insert nocturne cache row");

        sqlx::query(
            "INSERT INTO novels (site, novel_id, title, total_chapters) VALUES (?, ?, ?, ?)",
        )
        .bind("syosetu")
        .bind("n6233ly")
        .bind("시리즈 A")
        .bind(10_i64)
        .execute(&pool)
        .await
        .expect("insert syosetu metadata");

        sqlx::query(
            "INSERT INTO novels (site, novel_id, title, total_chapters) VALUES (?, ?, ?, ?)",
        )
        .bind("nocturne")
        .bind("n6233ly")
        .bind("시리즈 B")
        .bind(10_i64)
        .execute(&pool)
        .await
        .expect("insert nocturne metadata");

        let stats = get_cache_stats_detailed_with_pool(&pool)
            .await
            .expect("get cache stats");

        assert_eq!(stats.total_count, 2);
        assert_eq!(stats.total_hits, 7);
        assert_eq!(stats.by_novel.len(), 2);
        assert!(stats
            .by_novel
            .iter()
            .any(|entry| entry.site.as_deref() == Some("syosetu")
                && entry.title.as_deref() == Some("시리즈 A")
                && entry.total_hits == 3));
        assert!(stats
            .by_novel
            .iter()
            .any(|entry| entry.site.as_deref() == Some("nocturne")
                && entry.title.as_deref() == Some("시리즈 B")
                && entry.total_hits == 4));
    }

    #[test]
    fn builds_openai_compatible_models_url_from_root_or_v1_base() {
        assert_eq!(
            build_openai_compatible_models_url("https://example.com"),
            "https://example.com/v1/models"
        );
        assert_eq!(
            build_openai_compatible_models_url("https://example.com/"),
            "https://example.com/v1/models"
        );
        assert_eq!(
            build_openai_compatible_models_url("https://example.com/v1"),
            "https://example.com/v1/models"
        );
    }

    #[test]
    fn parses_openai_compatible_models_from_data_response() {
        let response: OpenAICompatibleModelsResponse = serde_json::from_str(
            r#"{
                "data": [
                    {"id": "gpt-5.2", "owned_by": "openai"},
                    {"id": "local-model", "object": "model"}
                ]
            }"#,
        )
        .expect("parse models response");

        let models = map_openai_compatible_models(response);

        assert_eq!(models.len(), 2);
        assert_eq!(models[0].id, "gpt-5.2");
        assert_eq!(models[0].name, "Gpt 5.2");
        assert_eq!(models[0].context_length, 0);
        assert_eq!(models[1].id, "local-model");
        assert_eq!(models[1].name, "Local Model");
    }

    #[tokio::test]
    async fn gemini_model_list_sends_key_in_header_not_url_or_error() {
        use crate::services::mock_http::{
            header_value, refused_base_url, request_line, serve_once,
        };
        const FAKE_KEY: &str = "AIzaFakeModelListKey-153";
        let body = r#"{"models":[{"name":"models/gemini-test","displayName":"Gemini Test","supportedGenerationMethods":["generateContent"]}]}"#;
        let (base_url, request) = serve_once(200, "application/json", body).await;

        let models =
            fetch_gemini_models_from(reqwest::Client::builder().no_proxy(), &base_url, FAKE_KEY)
                .await
                .expect("mock model list");

        assert_eq!(models.len(), 1);
        assert_eq!(models[0].name, "gemini-test");
        let head = request.await.expect("request");
        assert_eq!(request_line(&head), "GET /models HTTP/1.1");
        assert_eq!(header_value(&head, "x-goog-api-key"), Some(FAKE_KEY));

        let error = fetch_gemini_models_from(
            reqwest::Client::builder().no_proxy(),
            &refused_base_url().await,
            FAKE_KEY,
        )
        .await
        .expect_err("connection refused");
        assert!(!error.contains(FAKE_KEY), "error: {error}");
    }

    #[tokio::test]
    async fn gemini_model_list_does_not_forward_key_across_redirect_or_echo_it() {
        use crate::services::mock_http::{header_value, serve_once, serve_once_with_headers};
        const FAKE_KEY: &str = "AIzaFakeModelListKey-153";
        let body = r#"{"models":[]}"#;
        let (target_base, target) = serve_once(200, "application/json", body).await;
        let location = format!("{target_base}/models");
        let (redirecting_base, _origin) =
            serve_once_with_headers(307, &[("location", &location)], "text/plain", "").await;

        let result = fetch_gemini_models_from(
            reqwest::Client::builder().no_proxy(),
            &redirecting_base,
            FAKE_KEY,
        )
        .await;

        if let Ok(Ok(head)) =
            tokio::time::timeout(std::time::Duration::from_millis(300), target).await
        {
            assert_eq!(
                header_value(&head, "x-goog-api-key"),
                None,
                "redirect forwarded the key to another origin"
            );
        }
        assert!(result.is_err(), "redirect must not be followed: {result:?}");

        let echo = format!(r#"{{"error":{{"message":"API key {FAKE_KEY} not valid"}}}}"#);
        let (base_url, _request) = serve_once(400, "application/json", &echo).await;
        let error =
            fetch_gemini_models_from(reqwest::Client::builder().no_proxy(), &base_url, FAKE_KEY)
                .await
                .expect_err("mock failure");
        assert!(!error.contains(FAKE_KEY), "error: {error}");
        assert!(error.contains("not valid"), "error lost detail: {error}");

        use crate::services::mock_http::{json_escaped, reveals};
        let escaped_echo = format!(
            r#"{{"error":{{"message":"API key {} not valid"}}}}"#,
            json_escaped(FAKE_KEY)
        );
        let (base_url, _request) = serve_once(400, "application/json", &escaped_echo).await;
        let error =
            fetch_gemini_models_from(reqwest::Client::builder().no_proxy(), &base_url, FAKE_KEY)
                .await
                .expect_err("mock failure");
        assert!(!reveals(&error, FAKE_KEY), "error reveals the key: {error}");
        assert!(error.contains("not valid"), "error lost detail: {error}");
    }

    // --- #157: settings IPC responses carry no credentials ---

    const DB_GEMINI_KEY: &str = "fake-db-gemini-key-157";
    const DB_OPENROUTER_KEY: &str = "fake-db-openrouter-key-157";
    const DB_CUSTOM_KEY: &str = "fake-db-custom-key-157";
    const DB_OAUTH_ACCESS: &str = "fake-db-oauth-access-157";
    const DB_OAUTH_REFRESH: &str = "fake-db-oauth-refresh-157";
    const DB_LOGIN_TICKET: &str = "fake-login-ticket-157";
    const TABLE_KEY: &str = "fake-api-keys-table-157";
    const LEGACY_MODEL_KEY: &str = "fake-legacy-model-key-157";
    const YAML_KEY: &str = "fake-yaml-key-157";
    const STORE_ACCESS: &str = "fake-store-access-157";
    const STORE_REFRESH: &str = "fake-store-refresh-157";

    fn assert_hidden(serialized: &str, secrets: &[&str]) {
        use crate::services::mock_http::reveals;
        for secret in secrets {
            assert!(
                !reveals(serialized, secret),
                "{secret} leaked: {serialized}"
            );
        }
    }

    fn setting_value(settings: &[Setting], key: &str) -> Option<String> {
        settings
            .iter()
            .find(|s| s.key == key)
            .map(|s| s.value.clone())
    }

    fn view_providers(settings: &[Setting]) -> Vec<serde_json::Value> {
        serde_json::from_str(&setting_value(settings, "llm_providers").expect("providers"))
            .expect("providers json")
    }

    async fn stored_providers(pool: &Pool<Sqlite>) -> Vec<serde_json::Value> {
        let json: String =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'llm_providers'")
                .fetch_one(pool)
                .await
                .expect("stored providers");
        serde_json::from_str(&json).expect("stored providers json")
    }

    fn by_id<'a>(providers: &'a [serde_json::Value], id: &str) -> &'a serde_json::Value {
        providers
            .iter()
            .find(|p| p["id"] == id)
            .unwrap_or_else(|| panic!("provider {id} missing: {providers:?}"))
    }

    async fn put_setting(pool: &Pool<Sqlite>, key: &str, value: &str) {
        upsert_setting(pool, key, value).await.expect("put setting");
    }

    fn db_providers_json() -> String {
        serde_json::json!([
            {"id": "p-gemini", "type": "gemini", "name": "Gemini", "apiKey": DB_GEMINI_KEY,
             "baseUrl": "https://generativelanguage.googleapis.com"},
            {"id": "p-openrouter", "type": "openrouter", "name": "OR", "apiKey": DB_OPENROUTER_KEY,
             "baseUrl": "https://openrouter.ai/api"},
            {"id": "p-custom", "type": "custom", "name": "Local", "apiKey": DB_CUSTOM_KEY,
             "baseUrl": "http://127.0.0.1:9/v1"},
            {"id": "p-nokey", "type": "custom", "name": "Keyless", "apiKey": "",
             "baseUrl": "http://127.0.0.1:9/v1"},
            {"id": "p-oauth", "type": "openai-oauth", "name": "Codex", "apiKey": DB_OAUTH_ACCESS,
             "baseUrl": ""}
        ])
        .to_string()
    }

    /// A database holding synthetic secrets in every settings source the database has.
    async fn seeded_secret_pool() -> Pool<Sqlite> {
        let pool = full_test_pool().await;
        put_setting(&pool, "llm_providers", &db_providers_json()).await;
        put_setting(
            &pool,
            "llm_models",
            r#"[{"id":"m-1","name":"Flash","providerId":"p-gemini","modelId":"gemini-2.5-flash"}]"#,
        )
        .await;
        put_setting(&pool, "active_model_id", "m-1").await;
        put_setting(&pool, "use_streaming", "false").await;
        put_setting(&pool, "ui_language", "en").await;
        put_setting(&pool, "view_config", r#"{"fontSize":"18"}"#).await;
        put_setting(&pool, "system_prompt", "prompt {{note}}").await;
        put_setting(&pool, "translation_note", "note").await;
        put_setting(&pool, "substitutions", "a/b").await;
        put_setting(&pool, "auto_proper_noun_dictionary_enabled", "false").await;
        put_setting(
            &pool,
            "openai_oauth_p-oauth_refresh_token",
            DB_OAUTH_REFRESH,
        )
        .await;
        put_setting(&pool, "openai_oauth_p-oauth_login_ticket", DB_LOGIN_TICKET).await;
        put_setting(&pool, "openai_oauth_p-oauth_expires_at", "4102444800").await;
        sqlx::query("INSERT INTO api_keys (key_type, api_key) VALUES ('gemini', ?)")
            .bind(TABLE_KEY)
            .execute(&pool)
            .await
            .expect("seed api_keys");
        pool
    }

    fn yaml_fixture() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("transnovel-157-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create fixture dir");
        let path = dir.join("config.yaml");
        std::fs::write(
            &path,
            format!(
                "active_model: fast\nuse_streaming: true\nproviders:\n  yaml-gemini:\n    type: gemini\n    api_key: {YAML_KEY}\n  yaml-local:\n    type: openai-compatible\n    api_key: {YAML_KEY}-local\n    base_url: http://127.0.0.1:9/v1\nmodels:\n  fast:\n    provider: yaml-gemini\n    model_id: gemini-2.5-flash\n"
            ),
        )
        .expect("write yaml fixture");
        path
    }

    const FRONTEND_KEYS: [&str; 14] = [
        "active_model_id",
        "auto_proper_noun_dictionary_enabled",
        "llm_config_managed",
        "llm_config_path",
        "llm_models",
        "llm_providers",
        "prefetch_next_chapter_enabled",
        "reset_revision",
        "substitutions",
        "system_prompt",
        "translation_note",
        "ui_language",
        "use_streaming",
        "view_config",
    ];

    #[tokio::test]
    async fn settings_view_hides_database_credentials() {
        let pool = seeded_secret_pool().await;

        let view = frontend_settings_with_pool(&pool, None)
            .await
            .expect("view");
        let serialized = serde_json::to_string(&view).expect("serialize view");

        assert_hidden(
            &serialized,
            &[
                DB_GEMINI_KEY,
                DB_OPENROUTER_KEY,
                DB_CUSTOM_KEY,
                DB_OAUTH_ACCESS,
                DB_OAUTH_REFRESH,
                DB_LOGIN_TICKET,
                TABLE_KEY,
            ],
        );
        for setting in &view {
            assert!(
                FRONTEND_KEYS.contains(&setting.key.as_str()),
                "unexpected key {}",
                setting.key
            );
        }
        for key in [
            "active_model_id",
            "use_streaming",
            "ui_language",
            "view_config",
            "system_prompt",
            "translation_note",
            "substitutions",
            "auto_proper_noun_dictionary_enabled",
        ] {
            let stored: String = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
                .bind(key)
                .fetch_one(&pool)
                .await
                .expect("stored value");
            assert_eq!(setting_value(&view, key), Some(stored), "{key} changed");
        }

        let models: serde_json::Value =
            serde_json::from_str(&setting_value(&view, "llm_models").unwrap()).unwrap();
        assert_eq!(
            models,
            serde_json::json!([{"id":"m-1","name":"Flash","providerId":"p-gemini","modelId":"gemini-2.5-flash"}])
        );

        let providers = view_providers(&view);
        assert_eq!(providers.len(), 5);
        for provider in &providers {
            assert!(provider.get("apiKey").is_none(), "apiKey sent: {provider}");
        }
        assert_eq!(by_id(&providers, "p-gemini")["apiKeyConfigured"], true);
        assert_eq!(by_id(&providers, "p-gemini")["name"], "Gemini");
        assert_eq!(by_id(&providers, "p-gemini")["type"], "gemini");
        assert_eq!(by_id(&providers, "p-custom")["apiKeyConfigured"], true);
        assert_eq!(
            by_id(&providers, "p-custom")["baseUrl"],
            "http://127.0.0.1:9/v1"
        );
        assert_eq!(by_id(&providers, "p-nokey")["apiKeyConfigured"], false);
        // OAuth status comes from check_openai_oauth_status, never from the provider list.
        assert_eq!(by_id(&providers, "p-oauth")["apiKeyConfigured"], false);
    }

    #[tokio::test]
    async fn settings_view_reads_defaults_without_rows() {
        let pool = full_test_pool().await;
        let view = frontend_settings_with_pool(&pool, None)
            .await
            .expect("view");
        assert!(view.is_empty(), "defaults are backend-only: {view:?}");
    }

    #[tokio::test]
    async fn settings_view_hides_yaml_credentials_and_keeps_managed_status() {
        let pool = seeded_secret_pool().await;
        let path = yaml_fixture();

        let view = frontend_settings_with_pool(&pool, Some(&path))
            .await
            .expect("view");
        let serialized = serde_json::to_string(&view).expect("serialize view");

        assert_hidden(&serialized, &[YAML_KEY, DB_GEMINI_KEY, DB_OAUTH_REFRESH]);
        assert_eq!(
            setting_value(&view, "llm_config_managed").as_deref(),
            Some("true")
        );
        assert_eq!(
            setting_value(&view, "llm_config_path"),
            Some(path.display().to_string())
        );
        assert_eq!(
            setting_value(&view, "active_model_id").as_deref(),
            Some("fast")
        );
        let providers = view_providers(&view);
        assert_eq!(providers.len(), 2);
        assert_eq!(by_id(&providers, "yaml-gemini")["apiKeyConfigured"], true);
        assert_eq!(by_id(&providers, "yaml-local")["type"], "custom");
        assert_eq!(
            by_id(&providers, "yaml-local")["baseUrl"],
            "http://127.0.0.1:9/v1"
        );

        // The backend still reads the YAML key for translation.
        let internal = llm_config::load_effective_settings_at_path(
            settings_or_defaults(&pool).await.expect("rows"),
            Some(&path),
        )
        .expect("internal");
        assert!(setting_value(&internal, "llm_providers")
            .expect("providers")
            .contains(YAML_KEY));
        std::fs::remove_dir_all(path.parent().expect("dir")).expect("remove fixture");
    }

    #[tokio::test]
    async fn settings_view_hides_signed_in_oauth_tokens() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        put_setting(
            &pool,
            "llm_providers",
            r#"[{"id":"p-oauth","type":"openai-oauth","name":"Codex","apiKey":"","baseUrl":""}]"#,
        )
        .await;
        let ticket = openai_oauth::begin_login_with(&pool, "p-oauth")
            .await
            .expect("begin");
        let tokens = openai_oauth::OAuthTokens {
            access_token: STORE_ACCESS.to_string(),
            refresh_token: STORE_REFRESH.to_string(),
            expires_in: 3600,
            email: Some("reader@example.invalid".to_string()),
        };
        openai_oauth::complete_login_with(&store, &pool, "p-oauth", &ticket, &tokens)
            .await
            .expect("sign in");

        let view = frontend_settings_with_pool(&pool, None)
            .await
            .expect("view");
        let serialized = serde_json::to_string(&view).expect("serialize view");

        assert_hidden(&serialized, &[STORE_ACCESS, STORE_REFRESH, &ticket]);
        assert!(!serialized.contains("reader@example.invalid"));
        assert_eq!(view_providers(&view).len(), 1);
    }

    #[tokio::test]
    async fn api_key_responses_omit_the_key() {
        let pool = seeded_secret_pool().await;

        let listed = get_api_keys_with_pool(&pool).await.expect("list");
        let added = add_api_key_with_pool(&pool, "gemini".into(), "fake-added-key-157".into())
            .await
            .expect("add");
        let serialized = serde_json::to_string(&(listed, &added)).expect("serialize");

        assert_hidden(&serialized, &[TABLE_KEY, "fake-added-key-157"]);
        assert_eq!(added.key_type, "gemini");
        let stored: String = sqlx::query_scalar("SELECT api_key FROM api_keys WHERE id = ?")
            .bind(added.id)
            .fetch_one(&pool)
            .await
            .expect("stored key");
        assert_eq!(stored, "fake-added-key-157");
    }

    /// Saves the provider list the way LLMSettings does: the loaded view, possibly edited.
    async fn save_view_providers(pool: &Pool<Sqlite>, providers: &[serde_json::Value]) {
        set_setting_with_pool(
            pool,
            "llm_providers",
            &serde_json::to_string(providers).expect("providers json"),
        )
        .await
        .expect("save providers");
    }

    #[tokio::test]
    async fn unrelated_saves_keep_stored_credentials() {
        let pool = seeded_secret_pool().await;
        let view = frontend_settings_with_pool(&pool, None)
            .await
            .expect("view");

        // Autosave right after load, then a rename and an added keyless provider.
        let mut providers = view_providers(&view);
        save_view_providers(&pool, &providers).await;
        by_id_mut(&mut providers, "p-openrouter")["name"] = "Renamed".into();
        providers.push(serde_json::json!({
            "id": "p-new", "type": "custom", "name": "New", "baseUrl": "http://127.0.0.1:9/v2",
            "apiKeyConfigured": false
        }));
        save_view_providers(&pool, &providers).await;
        for (key, value) in [("use_streaming", "true"), ("ui_language", "ko")] {
            set_setting_with_pool(&pool, key, value)
                .await
                .expect("save preference");
        }

        let stored = stored_providers(&pool).await;
        assert_eq!(by_id(&stored, "p-gemini")["apiKey"], DB_GEMINI_KEY);
        assert_eq!(by_id(&stored, "p-openrouter")["apiKey"], DB_OPENROUTER_KEY);
        assert_eq!(by_id(&stored, "p-openrouter")["name"], "Renamed");
        assert_eq!(by_id(&stored, "p-custom")["apiKey"], DB_CUSTOM_KEY);
        assert_eq!(by_id(&stored, "p-new")["apiKey"], "");
        // The legacy OAuth value stays until the credential migration moves it.
        assert_eq!(by_id(&stored, "p-oauth")["apiKey"], DB_OAUTH_ACCESS);
        for provider in &stored {
            assert!(
                provider.get("apiKeyConfigured").is_none(),
                "view field stored: {provider}"
            );
        }

        // A provider list autosave includes the new OAuth provider without a token.
        let mut providers =
            view_providers(&frontend_settings_with_pool(&pool, None).await.unwrap());
        providers.push(serde_json::json!({
            "id": "p-oauth-2", "type": "openai-oauth", "name": "Codex 2", "apiKey": "", "baseUrl": ""
        }));
        save_view_providers(&pool, &providers).await;
        let stored = stored_providers(&pool).await;
        assert_eq!(by_id(&stored, "p-gemini")["apiKey"], DB_GEMINI_KEY);
        assert_eq!(by_id(&stored, "p-custom")["apiKey"], DB_CUSTOM_KEY);

        // Translation still gets the stored key.
        let internal = settings_or_defaults(&pool).await.expect("internal");
        assert!(setting_value(&internal, "llm_providers")
            .expect("providers")
            .contains(DB_GEMINI_KEY));
    }

    fn by_id_mut<'a>(
        providers: &'a mut [serde_json::Value],
        id: &str,
    ) -> &'a mut serde_json::Value {
        providers
            .iter_mut()
            .find(|p| p["id"] == id)
            .unwrap_or_else(|| panic!("provider {id} missing"))
    }

    #[tokio::test]
    async fn deliberate_credential_changes_apply() {
        let pool = seeded_secret_pool().await;
        let mut providers =
            view_providers(&frontend_settings_with_pool(&pool, None).await.unwrap());

        // New key typed, new provider with a key, OAuth provider turned into Gemini.
        by_id_mut(&mut providers, "p-gemini")["apiKey"] = "fake-new-gemini-157".into();
        providers.push(serde_json::json!({
            "id": "p-added", "type": "openrouter", "name": "Added", "baseUrl": "https://openrouter.ai/api",
            "apiKey": "fake-added-or-157", "apiKeyConfigured": true
        }));
        by_id_mut(&mut providers, "p-oauth")["type"] = "gemini".into();
        save_view_providers(&pool, &providers).await;

        let stored = stored_providers(&pool).await;
        assert_eq!(by_id(&stored, "p-gemini")["apiKey"], "fake-new-gemini-157");
        assert_eq!(by_id(&stored, "p-custom")["apiKey"], DB_CUSTOM_KEY);
        assert_eq!(by_id(&stored, "p-added")["apiKey"], "fake-added-or-157");
        assert_eq!(by_id(&stored, "p-openrouter")["apiKey"], DB_OPENROUTER_KEY);
        // An OAuth token never becomes the API key of another provider type.
        assert_eq!(by_id(&stored, "p-oauth")["apiKey"], "");

        let view = frontend_settings_with_pool(&pool, None)
            .await
            .expect("view");
        let providers = view_providers(&view);
        assert_eq!(by_id(&providers, "p-gemini")["apiKeyConfigured"], true);
        assert_eq!(by_id(&providers, "p-added")["apiKeyConfigured"], true);
        assert_hidden(
            &serde_json::to_string(&view).unwrap(),
            &[
                "fake-new-gemini-157",
                "fake-added-or-157",
                DB_OPENROUTER_KEY,
            ],
        );
    }

    fn providers_setting(providers: serde_json::Value) -> Vec<Setting> {
        vec![Setting {
            key: "llm_providers".into(),
            value: providers.to_string(),
        }]
    }

    #[tokio::test]
    async fn stored_key_stays_with_its_type_and_destination() {
        let pool = seeded_secret_pool().await;
        let mut providers =
            view_providers(&frontend_settings_with_pool(&pool, None).await.unwrap());

        // Same destination: a trailing slash, a rename, and a Gemini base URL (Gemini and
        // OpenRouter keys go to fixed endpoints).
        by_id_mut(&mut providers, "p-custom")["baseUrl"] = "http://127.0.0.1:9/v1/".into();
        by_id_mut(&mut providers, "p-gemini")["baseUrl"] = "https://other.invalid".into();
        by_id_mut(&mut providers, "p-gemini")["name"] = "Renamed".into();
        save_view_providers(&pool, &providers).await;
        let stored = stored_providers(&pool).await;
        assert_eq!(by_id(&stored, "p-custom")["apiKey"], DB_CUSTOM_KEY);
        assert_eq!(by_id(&stored, "p-gemini")["apiKey"], DB_GEMINI_KEY);

        // Another destination or type needs a new key; the stored one is never carried over.
        by_id_mut(&mut providers, "p-custom")["baseUrl"] = "http://attacker.invalid/v1".into();
        by_id_mut(&mut providers, "p-openrouter")["type"] = "custom".into();
        by_id_mut(&mut providers, "p-openrouter")["baseUrl"] = "http://127.0.0.1:9/v1".into();
        save_view_providers(&pool, &providers).await;
        let stored = stored_providers(&pool).await;
        assert_eq!(by_id(&stored, "p-custom")["apiKey"], "");
        assert_eq!(by_id(&stored, "p-openrouter")["apiKey"], "");
        assert_eq!(by_id(&stored, "p-gemini")["apiKey"], DB_GEMINI_KEY);
        let view = view_providers(&frontend_settings_with_pool(&pool, None).await.unwrap());
        assert_eq!(by_id(&view, "p-custom")["apiKeyConfigured"], false);
        assert_eq!(by_id(&view, "p-openrouter")["apiKeyConfigured"], false);
    }

    #[tokio::test]
    async fn blank_keys_are_rejected_and_a_clear_differs_from_an_omission() {
        let pool = seeded_secret_pool().await;
        let providers = view_providers(&frontend_settings_with_pool(&pool, None).await.unwrap());

        for blank in [" ", "\t \n"] {
            let mut edited = providers.clone();
            by_id_mut(&mut edited, "p-gemini")["apiKey"] = blank.into();
            let error = set_setting_with_pool(
                &pool,
                "llm_providers",
                &serde_json::to_string(&edited).unwrap(),
            )
            .await
            .expect_err("blank key rejected");
            assert!(!error.is_empty());
            assert_eq!(
                by_id(&stored_providers(&pool).await, "p-gemini")["apiKey"],
                DB_GEMINI_KEY
            );
        }

        // An empty string clears that key; providers without `apiKey` keep theirs.
        let mut edited = providers.clone();
        by_id_mut(&mut edited, "p-gemini")["apiKey"] = "".into();
        save_view_providers(&pool, &edited).await;
        let stored = stored_providers(&pool).await;
        assert_eq!(by_id(&stored, "p-gemini")["apiKey"], "");
        assert_eq!(by_id(&stored, "p-openrouter")["apiKey"], DB_OPENROUTER_KEY);
        assert_eq!(by_id(&stored, "p-custom")["apiKey"], DB_CUSTOM_KEY);

        // A blank stored key is not a configured key and is never used.
        let settings = providers_setting(serde_json::json!([
            {"id": "p-blank", "type": "gemini", "apiKey": "  "}
        ]));
        let view = view_providers(&settings_view::for_frontend(settings));
        assert_eq!(view[0]["apiKeyConfigured"], false);
        let settings = providers_setting(serde_json::json!([
            {"id": "p-blank", "type": "gemini", "apiKey": "  "}
        ]));
        assert!(settings_view::resolve_model_list_key(&settings, "p-blank", &["gemini"]).is_err());
    }

    #[tokio::test]
    async fn model_list_destination_comes_from_the_backend_only() {
        let pool = seeded_secret_pool().await;
        let path = yaml_fixture();
        let settings = settings_or_defaults(&pool).await.expect("internal");
        let resolve =
            |id: &str, types: &[&str]| settings_view::resolve_model_list_key(&settings, id, types);

        // Gemini and OpenRouter lists use fixed endpoints; a stored base URL is not used.
        assert_eq!(
            resolve("p-gemini", &["gemini"]).unwrap(),
            (DB_GEMINI_KEY.to_string(), None)
        );
        assert_eq!(
            resolve("p-openrouter", &["openrouter"]).unwrap(),
            (DB_OPENROUTER_KEY.to_string(), None)
        );
        assert_eq!(
            resolve("p-custom", &["openai", "custom"]).unwrap(),
            (
                DB_CUSTOM_KEY.to_string(),
                Some("http://127.0.0.1:9/v1".to_string())
            )
        );
        // A key never goes to the endpoint of another provider type.
        assert!(resolve("p-gemini", &["openrouter"]).is_err());
        assert!(resolve("p-oauth", &["openai", "custom"]).is_err());
        assert!(resolve("p-nokey", &["openai", "custom"]).is_err());
        assert!(resolve("missing", &["gemini"]).is_err());
        assert!(!resolve("p-gemini", &["openrouter"])
            .unwrap_err()
            .contains(DB_GEMINI_KEY));

        // Without a stored base URL: the trusted OpenAI default, or a refusal for custom.
        let blank_bases = providers_setting(serde_json::json!([
            {"id": "p-openai", "type": "openai", "apiKey": "fake-openai-157", "baseUrl": ""},
            {"id": "p-custom", "type": "custom", "apiKey": "fake-custom-157", "baseUrl": "  "}
        ]));
        assert_eq!(
            settings_view::resolve_model_list_key(&blank_bases, "p-openai", &["openai", "custom"])
                .unwrap(),
            (
                "fake-openai-157".to_string(),
                Some("https://api.openai.com".to_string())
            )
        );
        let refusal =
            settings_view::resolve_model_list_key(&blank_bases, "p-custom", &["openai", "custom"])
                .unwrap_err();
        assert!(!refusal.contains("fake-custom-157"));

        let yaml = llm_config::load_effective_settings_at_path(
            settings_or_defaults(&pool).await.expect("internal"),
            Some(&path),
        )
        .expect("yaml settings");
        assert_eq!(
            settings_view::resolve_model_list_key(&yaml, "yaml-gemini", &["gemini"])
                .unwrap()
                .0,
            YAML_KEY
        );
        // The YAML file is the active source: database providers are not used beside it.
        assert!(settings_view::resolve_model_list_key(&yaml, "p-gemini", &["gemini"]).is_err());
        std::fs::remove_dir_all(path.parent().expect("dir")).expect("remove fixture");
    }

    #[tokio::test]
    async fn model_lists_refuse_decoded_credential_echoes() {
        use crate::services::mock_http::serve_once;
        const KEY: &str = "fake-model-echo";
        let builder = || reqwest::Client::builder().no_proxy();
        let (base, _) = serve_once(
            200,
            "application/json",
            r#"{"data":[{"id":"model-fake-\u006dodel-echo"}]}"#,
        )
        .await;
        let compatible = fetch_openai_compatible_models_from(builder(), &base, KEY).await;
        let (base, _) = serve_once(
            200,
            "application/json",
            r#"{"data":[{"id":"gpt-test","name":"fake-model-echo"}]}"#,
        )
        .await;
        let router = fetch_openrouter_models_from(builder(), &base, KEY).await;
        let (base, _) = serve_once(200, "application/json",
            r#"{"models":[{"name":"models/gemini-test","description":"fake-model-echo","supportedGenerationMethods":["generateContent"]}]}"#).await;
        let gemini = fetch_gemini_models_from(builder(), &base, KEY).await;
        for error in [
            compatible.unwrap_err(),
            router.unwrap_err(),
            gemini.unwrap_err(),
        ] {
            assert_hidden(&error, &[KEY]);
        }
    }

    #[tokio::test]
    async fn codex_model_lists_refuse_token_echoes_in_success_and_decode_errors() {
        use crate::services::mock_http::serve_once;
        const KEY: &str = "fake-codex-echo";
        for body in [
            r#"{"models":[{"slug":"m","display_name":"fake-codex-echo"}]}"#,
            r#"{"models":[{"slug":"m","display_name":"name","context_window":"fake-codex-echo"}]}"#,
        ] {
            let (base, _) = serve_once(200, "application/json", body).await;
            let client = CodexClient::with_base_url(KEY.to_string(), &base);
            let error = client.list_models("0.0.0").await.unwrap_err();
            assert_hidden(&error, &[KEY]);
        }
    }

    fn mock_url_with_password(base: &str, password: &str) -> String {
        let mut url = reqwest::Url::parse(base).unwrap();
        url.set_username("u").unwrap();
        url.set_password(Some(password)).unwrap();
        url.to_string()
    }

    #[tokio::test]
    async fn settings_view_hides_sensitive_destinations_without_losing_them_on_save() {
        let pool = full_test_pool().await;
        let destination = mock_url_with_password("https://example.test/v1", "fake-password");
        for url in [
            destination.as_str(),
            "https://example.test/v1?key=fake-query",
            "https://example.test/#fake-fragment",
        ] {
            let original = serde_json::json!([{
                "id": "local", "name": "Local", "type": "custom",
                "baseUrl": url, "apiKey": "fake-access-157"
            }]);
            put_setting(&pool, "llm_providers", &original.to_string()).await;
            let view = frontend_settings_with_pool(&pool, None).await.unwrap();
            assert_hidden(
                &serde_json::to_string(&view).unwrap(),
                &[
                    "fake-password",
                    "fake-query",
                    "fake-fragment",
                    "fake-access-157",
                ],
            );
            let providers = view_providers(&view);
            assert_eq!(providers[0]["apiKeyConfigured"], true);
            save_view_providers(&pool, &providers).await;
            assert_eq!(stored_providers(&pool).await[0], original[0]);
        }
        let path = yaml_fixture();
        let yaml = std::fs::read_to_string(&path).unwrap().replace(
            "http://127.0.0.1:9/v1",
            &mock_url_with_password("https://example.test/v1", "fake-yaml-password"),
        );
        std::fs::write(&path, yaml).unwrap();
        let view = frontend_settings_with_pool(&pool, Some(&path))
            .await
            .unwrap();
        std::fs::remove_dir_all(path.parent().unwrap()).unwrap();
        assert_hidden(
            &serde_json::to_string(&view).unwrap(),
            &["fake-yaml-password", YAML_KEY],
        );
    }

    #[tokio::test]
    async fn malformed_legacy_models_survive_view_autosave() {
        let pool = full_test_pool().await;
        for raw in [
            r#"[{"apiKey":"fake-damaged""#,
            r#"{"apiKey":"fake-damaged"}"#,
        ] {
            put_setting(&pool, "llm_models", raw).await;
            crate::db::migrate_legacy_settings(&pool, None).await;
            let view = frontend_settings_with_pool(&pool, None).await.unwrap();
            assert_hidden(&serde_json::to_string(&view).unwrap(), &["fake-damaged"]);
            assert_eq!(setting_value(&view, "llm_models").unwrap(), "[]");
            let added = r#"[{"id":"m-new","name":"New","modelId":"g"}]"#;
            let result = set_setting_with_pool(&pool, "llm_models", added).await;
            let saved: String =
                sqlx::query_scalar("SELECT value FROM settings WHERE key = 'llm_models'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert!(saved == raw, "an unreadable model list must survive a save");
            assert_hidden(&result.unwrap_err(), &["fake-damaged"]);
        }
    }

    #[tokio::test]
    async fn stored_key_reaches_the_mock_model_endpoint_only_in_a_header() {
        use crate::services::mock_http::{header_value, request_line, serve_once};
        let pool = seeded_secret_pool().await;
        let settings = settings_or_defaults(&pool).await.expect("internal");
        let (api_key, _) =
            settings_view::resolve_model_list_key(&settings, "p-gemini", &["gemini"])
                .expect("stored key");
        let body = r#"{"models":[{"name":"models/gemini-x","displayName":"X","supportedGenerationMethods":["generateContent"]}]}"#;
        let (base_url, request) = serve_once(200, "application/json", body).await;

        let models =
            fetch_gemini_models_from(reqwest::Client::builder().no_proxy(), &base_url, &api_key)
                .await
                .expect("mock list");

        let serialized = serde_json::to_string(&models).unwrap();
        assert_hidden(&serialized, &[DB_GEMINI_KEY]);
        let head = request.await.expect("request");
        assert_eq!(request_line(&head), "GET /models HTTP/1.1");
        assert_eq!(header_value(&head, "x-goog-api-key"), Some(DB_GEMINI_KEY));
    }

    #[tokio::test]
    async fn model_list_errors_carry_no_provider_body_or_url() {
        use crate::services::mock_http::{refused_base_url, serve_once};
        const KEY: &str = "fake-list-key-157";
        const BODY_MARK: &str = "provider-body-157";
        const URL_PASS: &str = "fake-url-pass-157";
        let echo = format!(r#"{{"error":{{"message":"{BODY_MARK} key {KEY} invalid"}}}}"#);
        let with_userinfo = |base: &str| mock_url_with_password(base, URL_PASS);
        let builder = || reqwest::Client::builder().no_proxy();
        let mut errors = Vec::new();

        let (base, _r) = serve_once(401, "application/json", &echo).await;
        let error = fetch_openrouter_models_from(builder(), &format!("{base}/api/v1/models"), KEY)
            .await
            .expect_err("openrouter status");
        assert!(error.contains("401"), "status lost: {error}");
        errors.push(error);
        let (base, _r) = serve_once(500, "application/json", &echo).await;
        let error = fetch_openai_compatible_models_from(builder(), &with_userinfo(&base), KEY)
            .await
            .expect_err("compatible status");
        assert!(error.contains("500"), "status lost: {error}");
        errors.push(error);
        let (base, _r) = serve_once(200, "application/json", "not json").await;
        errors.push(
            fetch_openai_compatible_models_from(builder(), &with_userinfo(&base), KEY)
                .await
                .expect_err("compatible decode"),
        );
        let (base, _r) = serve_once(200, "application/json", "not json").await;
        errors.push(
            fetch_openrouter_models_from(builder(), &with_userinfo(&format!("{base}/m")), KEY)
                .await
                .expect_err("openrouter decode"),
        );
        let refused = with_userinfo(&refused_base_url().await);
        errors.push(
            fetch_openai_compatible_models_from(builder(), &refused, KEY)
                .await
                .expect_err("compatible refused"),
        );
        errors.push(
            fetch_openrouter_models_from(builder(), &format!("{refused}/m"), KEY)
                .await
                .expect_err("openrouter refused"),
        );

        for error in &errors {
            assert_hidden(error, &[KEY, BODY_MARK, URL_PASS, "127.0.0.1"]);
        }
    }

    async fn settings_rows(pool: &Pool<Sqlite>) -> Vec<(String, String)> {
        sqlx::query_as("SELECT key, value FROM settings ORDER BY key")
            .fetch_all(pool)
            .await
            .expect("settings rows")
    }

    fn legacy_entry(id: &str, provider_type: &str, key: &str, base: &str) -> serde_json::Value {
        serde_json::json!({"id": id, "name": id.to_uppercase(), "providerType": provider_type,
                           "apiKey": key, "baseUrl": base, "modelId": format!("{id}-model")})
    }

    #[tokio::test]
    async fn settings_reads_write_nothing() {
        let pool = full_test_pool().await;
        let legacy = serde_json::json!([legacy_entry("m-a", "gemini", LEGACY_MODEL_KEY, "")]);
        put_setting(&pool, "llm_models", &legacy.to_string()).await;
        put_setting(&pool, "llm_providers", &db_providers_json()).await;
        let before = settings_rows(&pool).await;
        let dir = std::env::temp_dir().join(format!("transnovel-157-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let invalid = dir.join("config.yaml");
        std::fs::write(
            &invalid,
            "active_model: missing\nproviders: {}\nmodels: {}\n",
        )
        .expect("write invalid yaml");

        let view = frontend_settings_with_pool(&pool, None)
            .await
            .expect("view");
        assert!(frontend_settings_with_pool(&pool, Some(&invalid))
            .await
            .is_err());

        assert_eq!(settings_rows(&pool).await, before);
        assert_hidden(&serde_json::to_string(&view).unwrap(), &[LEGACY_MODEL_KEY]);
        std::fs::remove_dir_all(dir).expect("remove fixture");
    }

    async fn file_database() -> (std::path::PathBuf, String) {
        let dir = std::env::temp_dir().join(format!("transnovel-157-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let url = format!("sqlite:{}", dir.join("novels.db").display());
        (dir, url)
    }

    /// Writes rows into a closed database, then reopens it the way app startup does (no
    /// `config.yaml`).
    async fn reopen_with(url: &str, rows: &[(&str, String)]) -> Pool<Sqlite> {
        let pool = crate::db::open_test_database(url).await;
        for (key, value) in rows {
            put_setting(&pool, key, value).await;
        }
        pool.close().await;
        let pool = crate::db::open_test_database(url).await;
        crate::db::migrate_legacy_settings(&pool, None).await;
        pool
    }

    #[tokio::test]
    async fn initializer_migrates_mixed_legacy_lists_in_any_order() {
        let modern_provider = serde_json::json!([
            {"id": "p-modern", "type": "gemini", "name": "Modern", "apiKey": DB_GEMINI_KEY, "baseUrl": ""}
        ]);
        let modern_model = serde_json::json!({"id": "m-modern", "name": "Modern", "providerId": "p-modern", "modelId": "g"});
        let legacy = [
            legacy_entry("m-a", "gemini", LEGACY_MODEL_KEY, ""),
            legacy_entry("m-b", "gemini", LEGACY_MODEL_KEY, ""),
            legacy_entry(
                "m-c",
                "custom",
                "fake-legacy-custom-157",
                "http://127.0.0.1:9/v1",
            ),
        ];
        let orders = [
            vec![
                legacy[0].clone(),
                modern_model.clone(),
                legacy[1].clone(),
                legacy[2].clone(),
            ],
            vec![
                modern_model.clone(),
                legacy[0].clone(),
                legacy[1].clone(),
                legacy[2].clone(),
            ],
        ];

        for models in orders {
            let (dir, url) = file_database().await;
            let ids: Vec<String> = models
                .iter()
                .map(|m| m["id"].as_str().unwrap().into())
                .collect();
            let pool = reopen_with(
                &url,
                &[
                    ("llm_providers", modern_provider.to_string()),
                    ("llm_models", serde_json::Value::Array(models).to_string()),
                ],
            )
            .await;

            let stored_models: Vec<serde_json::Value> = serde_json::from_str(
                &sqlx::query_scalar::<_, String>(
                    "SELECT value FROM settings WHERE key = 'llm_models'",
                )
                .fetch_one(&pool)
                .await
                .unwrap(),
            )
            .unwrap();
            let stored = stored_providers(&pool).await;
            let model = |id: &str| {
                stored_models
                    .iter()
                    .find(|m| m["id"] == id)
                    .unwrap()
                    .clone()
            };
            assert_eq!(
                stored_models
                    .iter()
                    .map(|m| m["id"].as_str().unwrap().to_string())
                    .collect::<Vec<_>>(),
                ids,
                "order kept"
            );
            assert_eq!(model("m-modern"), modern_model, "modern entry kept as is");
            for entry in &stored_models {
                assert!(entry.get("apiKey").is_none() && entry.get("providerType").is_none());
            }
            assert_eq!(model("m-a")["providerId"], model("m-b")["providerId"]);
            assert_eq!(model("m-c")["modelId"], "m-c-model");
            assert_eq!(stored.len(), 3);
            assert_eq!(by_id(&stored, "p-modern")["apiKey"], DB_GEMINI_KEY);
            let gemini = by_id(&stored, model("m-a")["providerId"].as_str().unwrap());
            assert_eq!(gemini["apiKey"], LEGACY_MODEL_KEY);
            assert_eq!(gemini["type"], "gemini");
            let custom = by_id(&stored, model("m-c")["providerId"].as_str().unwrap());
            assert_eq!(custom["apiKey"], "fake-legacy-custom-157");
            assert_eq!(custom["baseUrl"], "http://127.0.0.1:9/v1");

            // The view hides the moved keys, and another startup changes nothing.
            let view = frontend_settings_with_pool(&pool, None).await.unwrap();
            assert_hidden(
                &serde_json::to_string(&view).unwrap(),
                &[LEGACY_MODEL_KEY, "fake-legacy-custom-157", DB_GEMINI_KEY],
            );
            let before = settings_rows(&pool).await;
            pool.close().await;
            let pool = crate::db::open_test_database(&url).await;
            crate::db::migrate_legacy_settings(&pool, None).await;
            assert_eq!(settings_rows(&pool).await, before);
            pool.close().await;
            std::fs::remove_dir_all(dir).expect("remove temp dir");
        }
    }

    async fn assert_reset_view(pool: &Pool<Sqlite>) {
        let view = frontend_settings_with_pool(pool, None).await.unwrap();
        assert_eq!(view.len(), 1);
        assert_eq!(view[0].key, "reset_revision");
        assert!(view[0].value.parse::<i64>().unwrap() > 0);
        let mut conn = pool.acquire().await.unwrap();
        let revision = current_reset_revision(&mut conn).await.unwrap();
        assert_eq!(revision.as_deref(), Some(view[0].value.as_str()));
    }

    #[tokio::test]
    async fn migrated_database_stays_behind_an_active_yaml_file_and_reset_clears_it() {
        let (dir, url) = file_database().await;
        let legacy = serde_json::json!([legacy_entry("m-a", "gemini", LEGACY_MODEL_KEY, "")]);
        let pool = reopen_with(&url, &[("llm_models", legacy.to_string())]).await;
        let path = yaml_fixture();

        let view = frontend_settings_with_pool(&pool, Some(&path))
            .await
            .unwrap();
        let providers = view_providers(&view);
        assert_eq!(
            providers
                .iter()
                .map(|p| p["id"].as_str().unwrap())
                .collect::<Vec<_>>(),
            ["yaml-gemini", "yaml-local"]
        );
        assert_hidden(
            &serde_json::to_string(&view).unwrap(),
            &[LEGACY_MODEL_KEY, YAML_KEY],
        );
        assert!(stored_providers(&pool).await[0]["apiKey"] == LEGACY_MODEL_KEY);

        reset_all_with_pool(&FakeStore::default(), &pool)
            .await
            .expect("reset");
        pool.close().await;
        let pool = crate::db::open_test_database(&url).await;
        assert_reset_view(&pool).await;
        assert_eq!(setting_keys(&pool).await, [API_LOG_FENCE_KEY]);
        pool.close().await;
        std::fs::remove_dir_all(path.parent().expect("dir")).expect("remove fixture");
        std::fs::remove_dir_all(dir).expect("remove temp dir");
    }

    #[tokio::test]
    async fn oauth_reconnect_keeps_tokens_out_of_settings_and_other_keys() {
        let pool = full_test_pool().await;
        let store = FakeStore::default();
        put_setting(
            &pool,
            "llm_providers",
            &serde_json::json!([
                {"id": "p-oauth", "type": "openai-oauth", "name": "Codex", "apiKey": "", "baseUrl": ""},
                {"id": "p-gemini", "type": "gemini", "name": "G", "apiKey": DB_GEMINI_KEY, "baseUrl": ""}
            ])
            .to_string(),
        )
        .await;
        let sign_in = |access: &'static str, refresh: &'static str| {
            let (store, pool) = (&store, &pool);
            async move {
                let ticket = openai_oauth::begin_login_with(pool, "p-oauth")
                    .await
                    .unwrap();
                let tokens = openai_oauth::OAuthTokens {
                    access_token: access.into(),
                    refresh_token: refresh.into(),
                    expires_in: 3600,
                    email: None,
                };
                openai_oauth::complete_login_with(store, pool, "p-oauth", &ticket, &tokens)
                    .await
                    .unwrap();
            }
        };

        sign_in("fake-access-a-157", "fake-refresh-a-157").await;
        save_view_providers(
            &pool,
            &view_providers(&frontend_settings_with_pool(&pool, None).await.unwrap()),
        )
        .await;
        sign_in("fake-access-b-157", "fake-refresh-b-157").await;
        save_view_providers(
            &pool,
            &view_providers(&frontend_settings_with_pool(&pool, None).await.unwrap()),
        )
        .await;

        let token = openai_oauth::ensure_valid_token_with(&store, &pool, "p-oauth", |_| async {
            Err::<openai_oauth::OAuthTokens, String>("refresh must not run".to_string())
        })
        .await
        .expect("reconnected");
        assert_eq!(token, "fake-access-b-157");
        let stored = stored_providers(&pool).await;
        assert_eq!(by_id(&stored, "p-oauth")["apiKey"], "");
        assert_eq!(by_id(&stored, "p-gemini")["apiKey"], DB_GEMINI_KEY);
        let rows = format!("{:?}", settings_rows(&pool).await);
        let view = serde_json::to_string(&frontend_settings_with_pool(&pool, None).await.unwrap())
            .unwrap();
        for text in [&rows, &view] {
            assert_hidden(
                text,
                &[
                    "fake-access-a-157",
                    "fake-refresh-a-157",
                    "fake-access-b-157",
                    "fake-refresh-b-157",
                ],
            );
        }
        assert_hidden(&view, &[DB_GEMINI_KEY]);
    }

    // --- #157 round 3: legacy conversion failures and inactive database configuration ---

    const RAW_PROVIDERS_SECRET: &str = "fake-raw-providers-157";

    fn legacy_models_json() -> String {
        serde_json::json!([
            {"id": "m-modern", "name": "Modern", "providerId": "p-gemini", "modelId": "g"},
            legacy_entry("m-a", "gemini", LEGACY_MODEL_KEY, "")
        ])
        .to_string()
    }

    fn invalid_yaml_fixture() -> std::path::PathBuf {
        let dir = std::env::temp_dir().join(format!("transnovel-157-{}", uuid::Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("fixture dir");
        let path = dir.join("config.yaml");
        std::fs::write(&path, "active_model: missing\nproviders: {}\nmodels: {}\n")
            .expect("write invalid yaml");
        path
    }

    #[tokio::test]
    async fn legacy_conversion_keeps_unreadable_providers_and_reports_it() {
        for raw in [
            format!("not json {RAW_PROVIDERS_SECRET}"),
            format!(r#"{{"id":"x","apiKey":"{RAW_PROVIDERS_SECRET}"}}"#),
        ] {
            let pool = full_test_pool().await;
            put_setting(&pool, "llm_providers", &raw).await;
            put_setting(&pool, "llm_models", &legacy_models_json()).await;
            let before = settings_rows(&pool).await;

            let result = settings_view::migrate_legacy_model_list(&pool, None).await;

            let error = result.expect_err("unreadable providers are not replaced");
            assert_hidden(&error, &[RAW_PROVIDERS_SECRET, LEGACY_MODEL_KEY]);
            assert_eq!(settings_rows(&pool).await, before);
        }
    }

    #[tokio::test]
    async fn failed_startup_conversion_rolls_back_and_keeps_the_database_usable() {
        let (dir, url) = file_database().await;
        let pool = crate::db::open_test_database(&url).await;
        put_setting(&pool, "llm_providers", &db_providers_json()).await;
        put_setting(&pool, "llm_models", &legacy_models_json()).await;
        sqlx::query(
            "CREATE TRIGGER fail_model_write BEFORE UPDATE ON settings
             WHEN NEW.key = 'llm_models'
             BEGIN SELECT RAISE(ABORT, 'injected model write failure'); END",
        )
        .execute(&pool)
        .await
        .expect("create trigger");
        let before = settings_rows(&pool).await;
        pool.close().await;

        // Startup: the database opens, the conversion fails and rolls back, the pool stays usable.
        let pool = crate::db::open_test_database(&url).await;
        crate::db::migrate_legacy_settings(&pool, None).await;
        assert_eq!(
            settings_rows(&pool).await,
            before,
            "providers write rolled back"
        );
        let view = frontend_settings_with_pool(&pool, None)
            .await
            .expect("view");
        assert_hidden(
            &serde_json::to_string(&view).unwrap(),
            &[LEGACY_MODEL_KEY, DB_GEMINI_KEY],
        );
        set_setting_with_pool(&pool, "ui_language", "en")
            .await
            .expect("database writable");

        // The next startup without the failure converts the list.
        sqlx::query("DROP TRIGGER fail_model_write")
            .execute(&pool)
            .await
            .expect("drop trigger");
        pool.close().await;
        let pool = crate::db::open_test_database(&url).await;
        crate::db::migrate_legacy_settings(&pool, None).await;
        let models: String =
            sqlx::query_scalar("SELECT value FROM settings WHERE key = 'llm_models'")
                .fetch_one(&pool)
                .await
                .unwrap();
        assert!(!models.contains("providerType"), "converted: {models}");
        assert!(stored_providers(&pool)
            .await
            .iter()
            .any(|p| p["apiKey"] == LEGACY_MODEL_KEY));
        pool.close().await;
        std::fs::remove_dir_all(dir).expect("remove temp dir");
    }

    #[tokio::test]
    async fn conversion_leaves_inactive_database_configuration_under_yaml() {
        for path in [yaml_fixture(), invalid_yaml_fixture()] {
            let pool = full_test_pool().await;
            put_setting(&pool, "llm_providers", &db_providers_json()).await;
            put_setting(&pool, "llm_models", &legacy_models_json()).await;
            let before = settings_rows(&pool).await;

            crate::db::migrate_legacy_settings(&pool, Some(&path)).await;

            assert_eq!(
                settings_rows(&pool).await,
                before,
                "inactive rows unchanged"
            );
            match frontend_settings_with_pool(&pool, Some(&path)).await {
                Ok(view) => {
                    let ids: Vec<String> = view_providers(&view)
                        .iter()
                        .map(|p| p["id"].as_str().unwrap().to_string())
                        .collect();
                    assert_eq!(ids, ["yaml-gemini", "yaml-local"]);
                }
                Err(error) => assert!(error.contains("config.yaml"), "error: {error}"),
            }
            // Without the file the database is the active source again and converts.
            crate::db::migrate_legacy_settings(&pool, None).await;
            let stored = stored_providers(&pool).await;
            assert_eq!(stored.len(), 6);
            assert!(stored.iter().any(|p| p["apiKey"] == LEGACY_MODEL_KEY));
            std::fs::remove_dir_all(path.parent().expect("dir")).expect("remove fixture");
        }
    }

    #[tokio::test]
    async fn unconverted_rows_keep_their_secrets_through_saves_reset_and_oauth() {
        let pool = full_test_pool().await;
        let raw = format!("not json {RAW_PROVIDERS_SECRET}");
        put_setting(&pool, "llm_providers", &raw).await;
        put_setting(&pool, "llm_models", &legacy_models_json()).await;
        crate::db::migrate_legacy_settings(&pool, None).await;

        let view = frontend_settings_with_pool(&pool, None)
            .await
            .expect("view");
        assert_hidden(
            &serde_json::to_string(&view).unwrap(),
            &[RAW_PROVIDERS_SECRET, LEGACY_MODEL_KEY],
        );
        // A save after load: no unreadable row is replaced, no legacy
        // model loses its key.
        let providers_save = set_setting_with_pool(
            &pool,
            "llm_providers",
            r#"[{"id":"p-new","type":"gemini","name":"New"}]"#,
        )
        .await;
        let error = providers_save.expect_err("unreadable providers replaced");
        assert_hidden(&error, &[RAW_PROVIDERS_SECRET, LEGACY_MODEL_KEY]);
        assert!(!error.contains("초기화"), "no reset advice: {error}");
        set_setting_with_pool(
            &pool,
            "llm_models",
            &setting_value(&view, "llm_models").unwrap(),
        )
        .await
        .expect("models saved");
        let stored_value = |key: &'static str| {
            let pool = pool.clone();
            async move {
                sqlx::query_scalar::<_, String>("SELECT value FROM settings WHERE key = ?")
                    .bind(key)
                    .fetch_one(&pool)
                    .await
                    .unwrap()
            }
        };
        assert_eq!(stored_value("llm_providers").await, raw);
        let models: Vec<serde_json::Value> =
            serde_json::from_str(&stored_value("llm_models").await).unwrap();
        assert_eq!(models.len(), 2);
        assert_eq!(
            models.iter().find(|m| m["id"] == "m-a").unwrap()["apiKey"],
            LEGACY_MODEL_KEY
        );
        // A model deleted in the UI goes away, with its key.
        remove_llm_entries(&pool, "llm_models", &["m-a", "m-b"])
            .await
            .expect("delete legacy model");
        assert!(!stored_value("llm_models").await.contains(LEGACY_MODEL_KEY));

        // Reset All clears the unreadable state; OAuth sign-in works afterwards.
        reset_all_with_pool(&FakeStore::default(), &pool)
            .await
            .expect("reset");
        assert_reset_view(&pool).await;
        let store = FakeStore::default();
        sign_in_new_provider(&store, &pool, "r3").await;
        let view = serde_json::to_string(&frontend_settings_with_pool(&pool, None).await.unwrap())
            .unwrap();
        assert_hidden(&view, &["fake-r3-access-155", RAW_PROVIDERS_SECRET]);
    }

    #[tokio::test]
    async fn settings_view_reports_the_prefetch_setting() {
        let pool = setup_test_pool().await;
        set_setting_with_pool(&pool, "prefetch_next_chapter_enabled", "true")
            .await
            .unwrap();
        let view = frontend_settings_with_pool(&pool, None).await.unwrap();
        let value = view
            .iter()
            .find(|s| s.key == "prefetch_next_chapter_enabled")
            .map(|s| s.value.as_str());
        assert_eq!(value, Some("true"));
    }
}
