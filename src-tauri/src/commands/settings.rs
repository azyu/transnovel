use serde::{Deserialize, Serialize};
use sqlx::{Pool, Row, Sqlite};

use crate::db::get_pool;
use crate::services::codex::{CodexClient, CODEX_MODELS_CLIENT_VERSION};
use crate::services::credential_store::{CredentialStore, KeyringStore};
use crate::services::llm_config;
use crate::services::openai_oauth;
use crate::services::work_lease;

#[derive(Debug, Serialize, Deserialize)]
pub struct ApiKey {
    pub id: i64,
    pub key_type: String,
    pub api_key: String,
    pub is_active: bool,
    pub daily_usage: i32,
}

#[derive(Debug, Serialize, Deserialize)]
pub struct Setting {
    pub key: String,
    pub value: String,
}

#[tauri::command]
pub async fn get_settings() -> Result<Vec<Setting>, String> {
    let (settings, revision) = settings_snapshot(get_pool()?).await?;
    let mut view = llm_config::load_effective_settings(settings)?;
    add_reset_revision(&mut view, revision);
    Ok(view)
}

fn add_reset_revision(view: &mut Vec<Setting>, revision: Option<String>) {
    if let Some(value) = revision {
        view.push(Setting {
            key: "reset_revision".into(),
            value,
        });
    }
}

#[cfg(test)]
async fn settings_or_defaults(pool: &Pool<Sqlite>) -> Result<Vec<Setting>, String> {
    Ok(settings_snapshot(pool).await?.0)
}

async fn settings_snapshot(pool: &Pool<Sqlite>) -> Result<(Vec<Setting>, Option<String>), String> {
    let (mut settings, revision) = read_settings_rows(pool).await?;
    if settings.is_empty() {
        settings = get_default_settings();
    }
    Ok((settings, revision))
}

/// Read the revision and the values in one SQLite snapshot so a reset cannot split them.
async fn read_settings_rows(pool: &Pool<Sqlite>) -> Result<(Vec<Setting>, Option<String>), String> {
    let rows = sqlx::query("SELECT key, value FROM settings")
        .fetch_all(pool)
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

#[cfg(test)]
pub(crate) async fn set_setting_with_pool(
    pool: &Pool<Sqlite>,
    key: &str,
    value: &str,
) -> Result<(), String> {
    let revision =
        current_reset_revision(&mut *pool.acquire().await.map_err(|e| e.to_string())?).await?;
    save_setting(pool, key, value, revision.as_deref()).await
}

async fn current_reset_revision(
    conn: &mut sqlx::SqliteConnection,
) -> Result<Option<String>, String> {
    sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(API_LOG_FENCE_KEY)
        .fetch_optional(conn)
        .await
        .map_err(|e| e.to_string())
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
    // Another instance can finish Reset All while a settings tab has a debounced save pending.
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())?;
    if current_reset_revision(&mut tx).await?.as_deref() != reset_revision {
        return Err("다른 창에서 초기화했습니다. 설정을 다시 열어주세요.".into());
    }
    if key != "llm_providers" {
        upsert_setting(&mut *tx, key, value).await?;
        return tx.commit().await.map_err(|e| e.to_string());
    }
    let current: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(key)
        .fetch_optional(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    let value = openai_oauth::preserve_oauth_api_keys(value, current.as_deref());
    upsert_setting(&mut *tx, key, &value).await?;
    tx.commit().await.map_err(|e| e.to_string())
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

#[tauri::command]
pub async fn start_openai_oauth(provider_id: String) -> Result<OpenAIOAuthStatus, String> {
    let ticket = openai_oauth::begin_login(&provider_id).await?;
    let tokens = openai_oauth::start_oauth_flow().await?;
    let email = tokens.email.clone();
    openai_oauth::complete_login(&provider_id, &ticket, &tokens).await?;

    Ok(OpenAIOAuthStatus {
        authenticated: true,
        email,
    })
}

#[tauri::command]
pub async fn check_openai_oauth_status(provider_id: String) -> Result<OpenAIOAuthStatus, String> {
    get_settings().await?;

    // Try to get a valid token (auto-refreshes if expired)
    match openai_oauth::ensure_valid_token_typed(&provider_id).await {
        Ok(access_token) => {
            let email = openai_oauth::get_or_fetch_email(&provider_id, &access_token).await?;
            Ok(OpenAIOAuthStatus {
                authenticated: true,
                email,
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
    let pool = get_pool()?;

    let rows = sqlx::query(
        "SELECT id, key_type, api_key, is_active, daily_usage FROM api_keys WHERE is_active = 1",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    Ok(rows
        .iter()
        .map(|row| ApiKey {
            id: row.get("id"),
            key_type: row.get("key_type"),
            api_key: row.get("api_key"),
            is_active: row.get("is_active"),
            daily_usage: row.get("daily_usage"),
        })
        .collect())
}

#[tauri::command]
pub async fn add_api_key(key_type: String, api_key: String) -> Result<ApiKey, String> {
    let pool = get_pool()?;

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
        api_key,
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

#[tauri::command]
pub async fn fetch_gemini_models(api_key: String) -> Result<Vec<GeminiModel>, String> {
    fetch_gemini_models_from(
        reqwest::Client::builder(),
        crate::services::gemini::GEMINI_API_BASE,
        &api_key,
    )
    .await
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

    let models = models_response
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
pub async fn fetch_openrouter_models(api_key: String) -> Result<Vec<OpenRouterModel>, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    let response = client
        .get("https://openrouter.ai/api/v1/models")
        .header("Authorization", format!("Bearer {}", api_key))
        .send()
        .await
        .map_err(|e| format!("API 요청 실패: {}", e))?;

    if !response.status().is_success() {
        let error_text = response.text().await.unwrap_or_default();
        return Err(format!("API 오류: {}", error_text));
    }

    let models_response: OpenRouterModelsResponse = response
        .json()
        .await
        .map_err(|e| format!("응답 파싱 실패: {}", e))?;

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

    Ok(models)
}

#[tauri::command]
pub async fn fetch_openai_compatible_models(
    api_key: String,
    base_url: String,
) -> Result<Vec<OpenRouterModel>, String> {
    let client = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .build()
        .map_err(|e| e.to_string())?;

    let response = client
        .get(build_openai_compatible_models_url(&base_url))
        .header("Authorization", format!("Bearer {}", api_key))
        .send()
        .await
        .map_err(|e| format!("API 요청 실패: {}", e))?;

    if !response.status().is_success() {
        let error_text = response.text().await.unwrap_or_default();
        return Err(format!("API 오류: {}", error_text));
    }

    let models_response: OpenAICompatibleModelsResponse = response
        .json()
        .await
        .map_err(|e| format!("응답 파싱 실패: {}", e))?;

    Ok(map_openai_compatible_models(models_response))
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
    let pool = get_pool()?;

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
    let deleted_rows =
        clear_translation_cache_by_novel_with_pool(pool, site, novel_id).await?;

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

/// Deletes the OAuth credentials, then every table in one transaction.
///
/// Running work (a translation, a chapter fetch or a watchlist add) makes the reset return `Busy`
/// before any change. A credential failure stops before the data transaction; its deletion
/// markers keep the providers signed out until a retry. The data transaction checks the leases and
/// the OAuth rows again, so work or a sign-in that started meanwhile stops it, and any failure
/// rolls back every table.
async fn reset_all_with_pool(
    store: &dyn CredentialStore,
    pool: &Pool<Sqlite>,
) -> Result<ResetAllOutcome, String> {
    let mut conn = pool.acquire().await.map_err(|e| e.to_string())?;
    let busy = work_lease::has_active_work(&mut conn).await?;
    drop(conn);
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
pub async fn reset_all() -> Result<ResetAllOutcome, String> {
    let pool = get_pool()?;
    reset_all_with_pool(&KeyringStore, pool).await
}

#[cfg(test)]
mod tests {
    use super::*;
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

    /// Adds the new OAuth provider to `llm_providers`, as ProviderModal does before a sign-in.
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
        let stale = save_setting(&second, "llm_providers", pending, revision.as_deref()).await;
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

        openai_oauth::cache_identity_with(&pool, NEW_PROVIDER, "late@example.com")
            .await
            .expect("a skipped cache write is not an error");
        assert_eq!(setting_keys(&pool).await, ["llm_providers"]);

        sign_in_new_provider(&store, &pool, "email-again").await;
        openai_oauth::cache_identity_with(&pool, NEW_PROVIDER, "now@example.com")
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
        // ProviderModal saved the provider before the reset; its sign-in registers afterwards.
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
}
