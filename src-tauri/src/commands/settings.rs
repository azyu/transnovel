use serde::{Deserialize, Serialize};
use sqlx::{Pool, Row, Sqlite};

use crate::db::get_pool;
use crate::services::codex::{CodexClient, CODEX_MODELS_CLIENT_VERSION};
use crate::services::credential_store::{CredentialStore, KeyringStore};
use crate::services::llm_config;
use crate::services::openai_oauth;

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
    let mut settings = read_settings_rows(get_pool()?).await?;

    if settings.is_empty() {
        settings = get_default_settings();
    }

    llm_config::load_effective_settings(settings)
}

/// Reads the settings rows for `get_settings`.
async fn read_settings_rows(pool: &Pool<Sqlite>) -> Result<Vec<Setting>, String> {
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
    openai_oauth::hide_legacy_oauth_secrets(&mut settings);
    Ok(settings)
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
pub async fn set_setting(key: String, value: String) -> Result<(), String> {
    set_setting_with_pool(get_pool()?, &key, &value).await
}

pub(crate) async fn set_setting_with_pool(
    pool: &Pool<Sqlite>,
    key: &str,
    value: &str,
) -> Result<(), String> {
    if key != "llm_providers" {
        return upsert_setting(pool, key, value).await;
    }

    // Read and write in one write transaction so a concurrent OAuth migration cannot interleave.
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())?;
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
async fn reset_all_with_pool(
    store: &dyn CredentialStore,
    pool: &Pool<Sqlite>,
) -> Result<(), String> {
    openai_oauth::delete_all_credentials_with(store, pool).await?;

    sqlx::query("DELETE FROM translation_cache")
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

    sqlx::query("DELETE FROM completed_chapters")
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

    sqlx::query("DELETE FROM novel_character_dictionary")
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

    sqlx::query("DELETE FROM settings")
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

    sqlx::query("DELETE FROM api_keys")
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

    Ok(())
}

#[tauri::command]
pub async fn reset_all() -> Result<(), String> {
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
        let pool = setup_test_pool().await;

        sqlx::query(include_str!(
            "../db/migrations/004_novel_character_dictionary.sql"
        ))
        .execute(&pool)
        .await
        .expect("apply dictionary migration");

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
        assert_eq!(count_all_rows(&pool, "settings").await, 0);
        assert_eq!(count_all_rows(&pool, "api_keys").await, 0);
        assert_eq!(count_all_rows(&pool, "novel_character_dictionary").await, 0);
    }

    #[tokio::test]
    async fn reset_all_with_pool_deletes_oauth_credentials_before_settings() {
        let pool = setup_test_pool().await;
        sqlx::query(include_str!(
            "../db/migrations/004_novel_character_dictionary.sql"
        ))
        .execute(&pool)
        .await
        .expect("apply dictionary migration");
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
        assert_eq!(count_all_rows(&pool, "settings").await, 0);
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

        let settings = read_settings_rows(&pool).await.expect("read settings");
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
