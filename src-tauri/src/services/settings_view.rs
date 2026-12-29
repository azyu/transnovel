//! The settings view the frontend receives, and the merge of its provider saves.
//!
//! Stored credentials stay in the backend. The view reports `apiKeyConfigured` instead of a
//! provider key, and a provider save without a new key keeps the stored one.

use crate::commands::settings::{upsert_setting, Setting};
use crate::services::llm_config;
use serde_json::{Map, Value};
use sqlx::{Pool, Sqlite};

/// The settings keys the frontend reads. Every other row (OAuth bookkeeping, leases, the API log
/// fence, legacy defaults) stays in the backend.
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

const PROVIDER_VIEW_FIELDS: [&str; 4] = ["id", "type", "name", "baseUrl"];
const MODEL_VIEW_FIELDS: [&str; 4] = ["id", "name", "providerId", "modelId"];
/// Sent by the frontend in the view; never stored.
const CONFIGURED_FIELD: &str = "apiKeyConfigured";
const OAUTH_PROVIDER_TYPE: &str = "openai-oauth";
const NO_STORED_KEY: &str = "저장된 API 키를 찾을 수 없습니다. 프로바이더 설정을 확인해주세요.";
const NO_BASE_URL: &str =
    "Base URL이 저장되지 않은 프로바이더입니다. 프로바이더 설정을 확인해주세요.";
const BLANK_KEY: &str = "API 키에 공백만 입력할 수 없습니다.";
const INVALID_LIST: &str = "저장할 설정 목록의 형식이 올바르지 않습니다.";
const UNREADABLE_LIST: &str = "저장된 설정 목록을 읽을 수 없어 덮어쓰지 않았습니다.";
const UNREADABLE_PROVIDERS: &str = "저장된 프로바이더 설정을 읽을 수 없어 덮어쓰지 않았습니다.";

/// Reduces the effective settings to the frontend contract: only [`FRONTEND_KEYS`], providers
/// as `{id, type, name, baseUrl, apiKeyConfigured}` and models as `{id, name, providerId, modelId}`.
pub(crate) fn for_frontend(settings: Vec<Setting>) -> Vec<Setting> {
    settings
        .into_iter()
        .filter(|s| FRONTEND_KEYS.contains(&s.key.as_str()))
        .map(|mut s| {
            match s.key.as_str() {
                "llm_providers" => s.value = view_list(&s.value, provider_view),
                "llm_models" => s.value = view_list(&s.value, |m| pick(m, &MODEL_VIEW_FIELDS)),
                _ => {}
            }
            s
        })
        .collect()
}

/// Maps each object of a JSON array. A value that is not an array becomes `[]`, so a malformed
/// row is never sent as it is stored.
fn view_list(json: &str, view: impl Fn(&Map<String, Value>) -> Map<String, Value>) -> String {
    let entries: Vec<Value> = serde_json::from_str(json).unwrap_or_default();
    let views: Vec<Value> = entries
        .iter()
        .filter_map(Value::as_object)
        .map(|entry| Value::Object(view(entry)))
        .collect();
    serde_json::to_string(&views).unwrap_or_else(|_| "[]".to_string())
}

fn pick(entry: &Map<String, Value>, fields: &[&str]) -> Map<String, Value> {
    fields
        .iter()
        .filter_map(|field| {
            let value = entry.get(*field)?.as_str()?;
            Some((field.to_string(), Value::String(value.to_owned())))
        })
        .collect()
}

fn provider_view(provider: &Map<String, Value>) -> Map<String, Value> {
    let mut view = pick(provider, &PROVIDER_VIEW_FIELDS);
    if hidden_base_url(provider) {
        view.remove("baseUrl");
    } else if !view.contains_key("baseUrl")
        && matches!(
            provider_type(provider),
            Some("custom" | "openai" | "anthropic")
        )
    {
        view.insert("baseUrl".into(), Value::String(String::new()));
    }
    // OAuth providers read false: `hide_legacy_oauth_secrets` already blanked their `apiKey`.
    let configured = !provider_key(provider).trim().is_empty();
    view.insert(CONFIGURED_FIELD.to_string(), Value::Bool(configured));
    view
}

fn is_oauth(provider: &Map<String, Value>) -> bool {
    provider.get("type").and_then(Value::as_str) == Some(OAUTH_PROVIDER_TYPE)
}

fn provider_key(provider: &Map<String, Value>) -> &str {
    provider
        .get("apiKey")
        .and_then(Value::as_str)
        .unwrap_or_default()
}

fn id(provider: &Map<String, Value>) -> Option<&str> {
    provider.get("id").and_then(Value::as_str)
}

fn provider_type(provider: &Map<String, Value>) -> Option<&str> {
    provider.get("type").and_then(Value::as_str)
}

fn base_url(provider: &Map<String, Value>) -> &str {
    provider
        .get("baseUrl")
        .and_then(Value::as_str)
        .unwrap_or_default()
        .trim()
        .trim_end_matches('/')
}

// User info, query parameters and fragments can contain authentication material.
fn hidden_base_url(provider: &Map<String, Value>) -> bool {
    let url = base_url(provider);
    let key = provider_key(provider).trim();
    url.contains(['@', '?', '#']) || (!key.is_empty() && url.contains(key))
}

/// Whether a key stored for `stored` reaches the same endpoint when used for `incoming`.
/// Gemini and OpenRouter keys go to fixed endpoints; the other API key types send the key to
/// their base URL.
fn same_key_destination(stored: &Map<String, Value>, incoming: &Map<String, Value>) -> bool {
    if is_oauth(stored) || provider_type(stored) != provider_type(incoming) {
        return false;
    }
    matches!(provider_type(stored), Some("gemini" | "openrouter"))
        || base_url(stored) == base_url(incoming)
}

/// Fills in the stored key of every API key provider in a frontend `llm_providers` save.
///
/// - A non-blank `apiKey` is a new key. A blank one rejects the save.
/// - `apiKey: ""` removes the key.
/// - Without `apiKey`, the provider keeps the stored key of the provider with the same id, but
///   only while type and key destination stay the same. A changed type or base URL needs a new key.
///
/// OAuth providers are left to `openai_oauth::preserve_oauth_api_keys`. `apiKeyConfigured` is not
/// stored.
pub(crate) fn merge_provider_api_keys(
    incoming: &str,
    current: Option<&str>,
) -> Result<String, String> {
    let Ok(mut providers) = serde_json::from_str::<Vec<Value>>(incoming) else {
        return Ok(incoming.to_string());
    };
    let current = stored_providers(current)?;
    for provider in providers.iter_mut().filter_map(Value::as_object_mut) {
        provider.remove(CONFIGURED_FIELD);
        // An omitted protected destination is not an edit. Never reuse it across provider types.
        let stored = current.iter().filter_map(Value::as_object).find(|stored| {
            id(stored).is_some()
                && id(stored) == id(provider)
                && provider_type(stored) == provider_type(provider)
        });
        if let Some(stored) = stored {
            if !provider.contains_key("baseUrl") && hidden_base_url(stored) {
                provider.insert("baseUrl".into(), stored["baseUrl"].clone());
            }
            let old_key = provider_key(stored).trim();
            if !old_key.is_empty()
                && base_url(provider).contains(old_key)
                && provider
                    .get("apiKey")
                    .and_then(Value::as_str)
                    .is_some_and(|next| next.trim() != old_key)
            {
                return Err("기존 키가 포함되지 않은 주소를 입력해주세요.".into());
            }
        }
        if is_oauth(provider) {
            continue;
        }
        match provider.get("apiKey") {
            Some(Value::String(key)) if !key.is_empty() && key.trim().is_empty() => {
                return Err(BLANK_KEY.to_string());
            }
            Some(Value::String(_)) => continue,
            _ => {}
        }
        let kept = stored
            .filter(|entry| same_key_destination(entry, provider))
            .map(|c| provider_key(c).to_string())
            .unwrap_or_default();
        provider.insert("apiKey".to_string(), Value::String(kept));
    }
    Ok(serde_json::to_string(&providers).unwrap_or_else(|_| incoming.to_string()))
}

/// The stored provider list. A stored value that is not a JSON array is refused rather than
/// treated as empty, so a write never replaces it (it can hold keys).
pub(crate) fn stored_providers(current: Option<&str>) -> Result<Vec<Value>, String> {
    match current {
        None => Ok(Vec::new()),
        Some(json) => serde_json::from_str(json).map_err(|_| UNREADABLE_PROVIDERS.to_string()),
    }
}

/// Keeps the stored legacy models (see [`migrate_legacy_model_list`]) in a frontend `llm_models`
/// save. The view sends them without `providerId` and without their keys; an entry with the same
/// id and no `providerId` keeps the stored entry.
pub(crate) fn keep_legacy_models(incoming: &str, current: Option<&str>) -> Result<String, String> {
    let current: Vec<Value> = current
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| "저장된 모델 설정을 읽을 수 없어 덮어쓰지 않았습니다.".to_string())?
        .unwrap_or_default();
    let mut models: Vec<Value> = serde_json::from_str(incoming)
        .map_err(|_| "모델 설정 형식이 올바르지 않습니다.".to_string())?;
    let mut changed = false;
    for model in models.iter_mut() {
        let Some(fields) = model.as_object() else {
            continue;
        };
        if fields.contains_key("providerId") {
            continue;
        }
        let model_id = fields.get("id");
        if let Some(stored) = current
            .iter()
            .find(|c| is_legacy_model(c) && model_id.is_some() && c.get("id") == model_id)
        {
            *model = stored.clone();
            changed = true;
        }
    }
    if !changed {
        return Ok(incoming.to_string());
    }
    Ok(Value::Array(models).to_string())
}

fn entry_id(entry: &Value) -> Option<&str> {
    entry.get("id").and_then(Value::as_str)
}

pub(crate) fn entry_ids(entries: &[Value]) -> Vec<String> {
    entries
        .iter()
        .filter_map(entry_id)
        .map(str::to_string)
        .collect()
}

/// Applies a frontend save to the stored list: removes `removed_ids`, replaces the stored entries
/// with the id of a `changed` entry and appends the new ones. Every other stored entry stays.
pub(crate) fn apply_list_changes(
    changed: &str,
    removed_ids: &[String],
    current: Option<&str>,
) -> Result<String, String> {
    let changed: Vec<Value> = serde_json::from_str(changed).map_err(|_| INVALID_LIST)?;
    if changed
        .iter()
        .any(|e| entry_id(e).is_none_or(str::is_empty))
    {
        return Err(INVALID_LIST.to_string());
    }
    let mut entries: Vec<Value> = current
        .map(serde_json::from_str)
        .transpose()
        .map_err(|_| UNREADABLE_LIST)?
        .unwrap_or_default();
    entries.retain(|e| entry_id(e).is_none_or(|id| !removed_ids.iter().any(|r| r == id)));
    for entry in changed {
        match entries.iter_mut().find(|e| entry_id(e) == entry_id(&entry)) {
            Some(stored) => *stored = entry,
            None => entries.push(entry),
        }
    }
    Ok(Value::Array(entries).to_string())
}

/// Moves the models of the format before providers existed (each with `providerType`, `apiKey`
/// and `baseUrl`, no `providerId`) into providers, in one write transaction.
///
/// The frontend did this conversion before; it now receives no keys, so the conversion has to
/// run where the keys are. Each legacy model is converted in place. Legacy models with the same
/// type, key and base URL share one new provider, added after the stored providers. Current models
/// and providers stay as they are, so a list that mixes both formats keeps every credential.
/// App startup runs it through `db::migrate_legacy_settings`, after the database is available.
///
/// Nothing changes while `config_path` exists, valid or not: `config.yaml` then replaces the
/// database's LLM settings. A stored provider list that is not a JSON array stops the conversion
/// with an error, and every row stays as it was.
pub(crate) async fn migrate_legacy_model_list(
    pool: &Pool<Sqlite>,
    config_path: Option<&std::path::Path>,
) -> Result<(), String> {
    if config_path.is_some_and(std::path::Path::exists) {
        return Ok(());
    }
    let mut tx = pool
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())?;
    let models: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = 'llm_models'")
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    let Some(mut models) = models
        .and_then(|json| serde_json::from_str::<Vec<Value>>(&json).ok())
        .filter(|models| models.iter().any(is_legacy_model))
    else {
        return Ok(());
    };
    let providers: Option<String> =
        sqlx::query_scalar("SELECT value FROM settings WHERE key = 'llm_providers'")
            .fetch_optional(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    let mut providers = stored_providers(providers.as_deref())?;
    convert_legacy_models(&mut models, &mut providers);
    upsert_setting(
        &mut *tx,
        "llm_providers",
        &Value::Array(providers).to_string(),
    )
    .await?;
    upsert_setting(&mut *tx, "llm_models", &Value::Array(models).to_string()).await?;
    tx.commit().await.map_err(|e| e.to_string())
}

fn is_legacy_model(model: &Value) -> bool {
    model
        .as_object()
        .is_some_and(|m| m.contains_key("providerType") && !m.contains_key("providerId"))
}

fn convert_legacy_models(models: &mut [Value], providers: &mut Vec<Value>) {
    let text = |entry: &Value, field: &str| -> String {
        entry
            .get(field)
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string()
    };
    let mut groups: Vec<((String, String, String), String)> = Vec::new();

    for model in models.iter_mut().filter(|m| is_legacy_model(m)) {
        let group = (
            text(model, "providerType"),
            text(model, "apiKey"),
            text(model, "baseUrl"),
        );
        let provider_id = match groups.iter().find(|(g, _)| *g == group) {
            Some((_, provider_id)) => provider_id.clone(),
            None => {
                let provider_id = uuid::Uuid::new_v4().to_string();
                providers.push(serde_json::json!({
                    "id": provider_id,
                    "type": group.0,
                    "name": provider_type_label(&group.0),
                    "apiKey": group.1,
                    "baseUrl": group.2,
                }));
                groups.push((group, provider_id.clone()));
                provider_id
            }
        };
        *model = serde_json::json!({
            "id": text(model, "id"),
            "name": text(model, "name"),
            "providerId": provider_id,
            "modelId": text(model, "modelId"),
        });
    }
}

/// The provider type labels of the settings UI.
fn provider_type_label(provider_type: &str) -> &str {
    match provider_type {
        "gemini" => "Gemini",
        "openrouter" => "OpenRouter",
        "anthropic" => "Anthropic",
        "openai" => "OpenAI",
        "openai-oauth" => "OpenAI (Codex)",
        "custom" => "OpenAI-compatible",
        other => other,
    }
}

/// The stored key of `provider_id` for a model list request, and the base URL to send it to.
///
/// The key is used only when the provider's type is one of `provider_types`, so it does not go to
/// the endpoint of another provider type. The destination comes from the backend only: Gemini and
/// OpenRouter lists use fixed endpoints (`None`), `openai` its stored base URL or the OpenAI
/// default, and `custom` its stored base URL or an error.
pub(crate) fn resolve_model_list_key(
    settings: &[Setting],
    provider_id: &str,
    provider_types: &[&str],
) -> Result<(String, Option<String>), String> {
    let providers: Vec<Value> = settings
        .iter()
        .find(|s| s.key == "llm_providers")
        .and_then(|s| serde_json::from_str(&s.value).ok())
        .unwrap_or_default();
    let provider = providers
        .iter()
        .filter_map(Value::as_object)
        .find(|p| {
            id(p) == Some(provider_id)
                && p.get("type")
                    .and_then(Value::as_str)
                    .is_some_and(|t| provider_types.contains(&t))
        })
        .ok_or(NO_STORED_KEY)?;
    let key = provider_key(provider);
    if key.trim().is_empty() {
        return Err(NO_STORED_KEY.to_string());
    }
    let stored_base = Some(base_url(provider))
        .filter(|url| !url.is_empty())
        .map(str::to_string);
    let destination = match provider_type(provider) {
        Some("openai") => {
            Some(stored_base.unwrap_or_else(|| llm_config::OPENAI_DEFAULT_BASE_URL.to_string()))
        }
        Some("custom") => Some(stored_base.ok_or(NO_BASE_URL)?),
        _ => None,
    };
    Ok((key.to_string(), destination))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn malformed_provider_rows_are_not_sent() {
        let settings = vec![Setting {
            key: "llm_providers".into(),
            value: "not json fake-raw-key-157".into(),
        }];
        let view = for_frontend(settings);
        assert_eq!(view[0].value, "[]");
    }

    #[test]
    fn settings_view_excludes_nested_credentials_in_malformed_display_fields() {
        let settings = vec![
            Setting {
                key: "llm_providers".into(),
                value: r#"[{"id":"p","name":{"apiKey":"secret-provider-157"}}]"#.into(),
            },
            Setting {
                key: "llm_models".into(),
                value: r#"[{"id":"m","modelId":[{"token":"secret-model-157"}]}]"#.into(),
            },
        ];
        let view = for_frontend(settings);
        assert_eq!(
            serde_json::from_str::<Value>(&view[0].value).unwrap(),
            serde_json::json!([{"apiKeyConfigured":false,"id":"p"}])
        );
        assert_eq!(
            serde_json::from_str::<Value>(&view[1].value).unwrap(),
            serde_json::json!([{"id":"m"}])
        );
    }

    #[test]
    fn provider_view_drops_unknown_fields() {
        let settings = vec![Setting {
            key: "llm_providers".into(),
            value: r#"[{"id":"p","type":"gemini","apiKey":"k","secretHeader":"fake-157"}]"#.into(),
        }];
        let view: Vec<Value> = serde_json::from_str(&for_frontend(settings)[0].value).unwrap();
        assert_eq!(
            view,
            vec![serde_json::json!({"id":"p","type":"gemini","apiKeyConfigured":true})]
        );
    }

    #[test]
    fn replacing_a_key_embedded_in_the_address_requires_a_new_destination() {
        let stored = serde_json::json!([{
            "id":"p", "type":"openai", "apiKey":"fake-old-key",
            "baseUrl":"https://example.invalid/v1/fake-old-key"
        }]);
        let current = stored.to_string();
        let view = view_list(&current, provider_view);
        assert!(!view.contains("fake-old-key"));
        for replacement in ["fake-new-key", ""] {
            let mut incoming: Value = serde_json::from_str(&view).unwrap();
            incoming[0]["apiKey"] = replacement.into();
            let save =
                |incoming: &Value| merge_provider_api_keys(&incoming.to_string(), Some(&current));
            assert!(
                save(&incoming).is_err(),
                "the old URL would expose the previous key"
            );
            incoming[0]["baseUrl"] = stored[0]["baseUrl"].clone();
            assert!(save(&incoming).is_err());
            incoming[0]["baseUrl"] = "https://example.invalid/v1".into();
            let saved = save(&incoming).unwrap();
            assert!(!saved.contains("fake-old-key"));
            let next = view_list(&saved, provider_view);
            assert!(!next.contains("fake-new-key"));
            let roundtrip = merge_provider_api_keys(&next, Some(&saved)).unwrap();
            let rows: Value = serde_json::from_str(&roundtrip).unwrap();
            assert_eq!(rows[0]["apiKey"], replacement);
            assert_eq!(rows[0]["baseUrl"], "https://example.invalid/v1");
        }
    }

    #[test]
    fn save_without_id_never_takes_another_providers_key() {
        let current = r#"[{"type":"gemini","apiKey":"fake-current-157"}]"#;
        let merged = merge_provider_api_keys(r#"[{"type":"gemini"}]"#, Some(current)).unwrap();
        assert_eq!(merged, r#"[{"apiKey":"","type":"gemini"}]"#);
    }
}
