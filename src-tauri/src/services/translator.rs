use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use super::translation_control::{TranslationEvents, TranslationGate};
use crate::commands::settings::load_settings;

#[derive(Debug, Clone, Default)]
pub struct TokenUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

type TranslateAttemptResult = (Vec<String>, Option<TokenUsage>);
use crate::db::get_pool;
use crate::models::translation::{StreamingTranslationResult, TranslationResult};
use crate::services::cache::{
    cache_translations, get_cached_translations, normalize_source, translation_context_fingerprint,
    TranslationCacheContext, TranslationContextFingerprintInput,
};
use crate::services::chapter_persistence::{
    persist_translations, TranslationCompletion, TranslationPersistenceContext, TranslationWrite,
    TranslationWriteMode,
};
use crate::services::character_dictionary::{
    format_character_dictionary_note, get_novel_character_dictionary, CharacterDictionaryEntry,
};
use crate::services::codex::CodexClient;
use crate::services::gemini::GeminiClient;
use crate::services::openai_compatible::OpenAICompatibleClient;
use crate::services::paragraph::{decode_paragraph_id, encode_paragraph_id, TranslationChunk};
use crate::services::substitution::SubstitutionService;
use crate::services::work_lease::{begin_work, WorkLease};

pub struct StreamingCacheWriter {
    cache_context: TranslationCacheContext,
    substitution: SubstitutionService,
    has_subtitle: bool,
    sources: HashMap<usize, String>,
    /// Processed text cached (and emitted) per paragraph index.
    persisted_by_index: HashMap<usize, String>,
    persisted_translations: HashMap<String, String>,
}

impl StreamingCacheWriter {
    pub(super) fn new(
        cache_context: TranslationCacheContext,
        substitutions: &str,
        has_subtitle: bool,
        sources: impl IntoIterator<Item = (usize, String)>,
    ) -> Self {
        Self {
            cache_context,
            substitution: SubstitutionService::from_config(substitutions),
            has_subtitle,
            sources: sources.into_iter().collect(),
            persisted_by_index: HashMap::new(),
            persisted_translations: HashMap::new(),
        }
    }

    fn pending_pair(&self, chunk: &TranslationChunk) -> Option<(usize, (String, String))> {
        let index = decode_paragraph_id(&chunk.paragraph_id, self.has_subtitle)?;
        if self.has_persisted(index) {
            return None;
        }

        let source = self.sources.get(&index)?.clone();
        let translated = self.substitution.apply(&chunk.text);
        if source.trim().is_empty() || translated.trim().is_empty() {
            return None;
        }

        Some((index, (source, translated)))
    }

    fn has_persisted(&self, index: usize) -> bool {
        self.persisted_by_index.contains_key(&index)
    }

    fn persisted_text(&self, index: usize) -> Option<&str> {
        self.persisted_by_index.get(&index).map(String::as_str)
    }

    fn has_persisted_value(&self, source: &str, translated: &str) -> bool {
        self.persisted_translations
            .get(&normalize_source(source))
            .map(String::as_str)
            == Some(translated)
    }

    /// Caches a streamed paragraph and returns it with the substituted text the cache now holds.
    /// The UI counts an emitted chunk as done, so a paragraph that substitution empties or the
    /// cache refuses is not returned; the final result emits it if the chunk completes.
    pub async fn cache_completed_chunk(
        &mut self,
        chunk: &TranslationChunk,
    ) -> Option<TranslationChunk> {
        let (index, pair) = self.pending_pair(chunk)?;

        let normalized = normalize_source(&pair.0);
        let translated = pair.1.clone();
        cache_translations(&self.cache_context, &[pair])
            .await
            .ok()?;
        self.persisted_by_index.insert(index, translated.clone());
        self.persisted_translations
            .insert(normalized, translated.clone());
        Some(TranslationChunk {
            paragraph_id: chunk.paragraph_id.clone(),
            text: translated,
            is_complete: chunk.is_complete,
        })
    }

    #[cfg(test)]
    async fn cache_completed_chunk_with_pool(
        &mut self,
        chunk: &TranslationChunk,
        pool: &sqlx::Pool<sqlx::Sqlite>,
    ) -> Option<TranslationChunk> {
        let (index, pair) = self.pending_pair(chunk)?;

        let normalized = normalize_source(&pair.0);
        let translated = pair.1.clone();
        crate::services::cache::cache_translations_with_pool(pool, &self.cache_context, &[pair])
            .await
            .ok()?;
        self.persisted_by_index.insert(index, translated.clone());
        self.persisted_translations
            .insert(normalized, translated.clone());
        Some(TranslationChunk {
            paragraph_id: chunk.paragraph_id.clone(),
            text: translated,
            is_complete: chunk.is_complete,
        })
    }
}

fn needs_final_cache_write(use_streaming: bool, already_persisted: bool) -> bool {
    !use_streaming || !already_persisted
}

fn build_final_cache_pairs(
    use_streaming: bool,
    streaming_cache_writer: &StreamingCacheWriter,
    completed_pairs: &[(String, String)],
) -> Vec<(String, String)> {
    // Collapse duplicate normalized sources in request order so colliding cache keys
    // settle to the same final translation as non-streaming regardless of stream order.
    let mut ordered: Vec<(String, String)> = Vec::new();
    let mut positions: HashMap<String, usize> = HashMap::new();
    for (source, translated) in completed_pairs {
        let normalized = normalize_source(source);
        if normalized.is_empty() || translated.trim().is_empty() {
            continue;
        }
        if let Some(&pos) = positions.get(&normalized) {
            ordered[pos] = (source.clone(), translated.clone());
        } else {
            positions.insert(normalized, ordered.len());
            ordered.push((source.clone(), translated.clone()));
        }
    }

    ordered
        .into_iter()
        .filter(|(source, translated)| {
            needs_final_cache_write(
                use_streaming,
                streaming_cache_writer.has_persisted_value(source, translated),
            )
        })
        .collect()
}

fn cached_translation_chunks(
    cached: &[Option<String>],
    has_subtitle: bool,
) -> Vec<TranslationChunk> {
    cached
        .iter()
        .enumerate()
        .filter_map(|(index, text)| {
            text.as_ref()
                .filter(|text| !text.trim().is_empty())
                .map(|text| TranslationChunk {
                    paragraph_id: encode_paragraph_id(index, has_subtitle),
                    text: text.clone(),
                    is_complete: true,
                })
        })
        .collect()
}

/// The indices of the paragraphs that still have no translation. Only the original tells a
/// spacer from a missing translation: the substitution rules can reduce a source to nothing
/// before the cache lookup. Such a body paragraph is reported, because it has no translation
/// and the chapter cannot be complete. Such a title or subtitle is not: a chapter is complete
/// without them. `translated` has the slots of the chapter; `translatable` follows `originals`.
fn unfinished_translation_indices(
    originals: &[String],
    translated: &[String],
    original_indices: Option<&[usize]>,
    translatable: &[bool],
    has_subtitle: bool,
) -> Vec<usize> {
    let body_offset = if has_subtitle { 2 } else { 1 };
    originals
        .iter()
        .enumerate()
        .filter_map(|(position, original)| {
            let index = original_indices.map_or(position, |indices| indices[position]);
            let expected = translatable[position] || index >= body_offset;
            (expected && !original.trim().is_empty() && translated[index].trim().is_empty())
                .then_some(index)
        })
        .collect()
}

/// The paragraphs that a retry sends, with their indices in the chapter. A paragraph that the
/// substitution rules reduce to nothing is not sent: an answer to it would be stored as the
/// translation of a text that has none.
fn retry_requests(indices: Vec<usize>, preprocessed: &[String]) -> (Vec<usize>, Vec<String>) {
    indices
        .into_iter()
        .zip(preprocessed)
        .filter(|(_, paragraph)| !paragraph.trim().is_empty())
        .map(|(index, paragraph)| (index, paragraph.clone()))
        .unzip()
}

pub(crate) fn build_translation_writes(
    paragraphs: &[String],
    results: &[String],
    has_subtitle: bool,
    original_indices: Option<&[usize]>,
    translatable: &[bool],
) -> (TranslationWriteMode, Vec<TranslationWrite>) {
    let body_offset = if has_subtitle { 2 } else { 1 };
    // `position` is the place of the paragraph in `paragraphs`. `translatable` has the
    // same order. It is false for a paragraph that the substitution rules reduce to
    // nothing, and a missing entry counts as true.
    let without_translation = |position: usize, body_index: usize, original_text: &str| {
        if translatable.get(position) == Some(&false) {
            TranslationWrite::untranslatable(body_index, original_text)
        } else {
            TranslationWrite::failed(body_index, original_text)
        }
    };

    if let Some(indices) = original_indices {
        let writes = indices
            .iter()
            .copied()
            .zip(paragraphs)
            .enumerate()
            .filter(|(_, (original_index, _))| *original_index >= body_offset)
            .map(|(position, (original_index, original_text))| {
                let body_index = original_index - body_offset;
                results
                    .get(original_index)
                    .filter(|translation| !translation.trim().is_empty())
                    .map_or_else(
                        || without_translation(position, body_index, original_text),
                        |translation| {
                            TranslationWrite::success(body_index, original_text, translation)
                        },
                    )
            })
            .collect();
        return (TranslationWriteMode::Retry, writes);
    }

    let writes = paragraphs
        .iter()
        .enumerate()
        .skip(body_offset)
        .map(|(original_index, original_text)| {
            let body_index = original_index - body_offset;
            results
                .get(original_index)
                .filter(|translation| !translation.trim().is_empty())
                .map_or_else(
                    || without_translation(original_index, body_index, original_text),
                    |translation| TranslationWrite::success(body_index, original_text, translation),
                )
        })
        .collect();
    (
        TranslationWriteMode::Full {
            body_length: paragraphs.len().saturating_sub(body_offset),
        },
        writes,
    )
}

/// The translations that the provider returned for one request and that are not in the
/// translation cache yet.
pub(crate) struct CacheWrite {
    pub(crate) context: TranslationCacheContext,
    pub(crate) pairs: Vec<(String, String)>,
}

pub struct StreamingTranslationRequest<'a> {
    pub site: &'a str,
    pub novel_id: &'a str,
    pub paragraphs: &'a [String],
    pub has_subtitle: bool,
    pub note: Option<&'a str>,
    pub original_indices: Option<Vec<usize>>,
    pub chapter_number: Option<u32>,
    pub content_hash: Option<&'a str>,
    pub canonical_result_length: Option<usize>,
}

struct StreamingPersistenceContext<'a> {
    site: &'a str,
    novel_id: &'a str,
    chapter_number: Option<u32>,
    content_hash: Option<&'a str>,
    paragraphs: &'a [String],
    results: &'a [String],
    has_subtitle: bool,
    original_indices: Option<&'a [usize]>,
    /// In the order of `paragraphs`: false for a paragraph without translatable text.
    translatable: &'a [bool],
    model_used: &'a str,
    completion: TranslationCompletion,
}

async fn persist_streaming_results(context: StreamingPersistenceContext<'_>) -> Result<(), String> {
    let Some(chapter_number) = context.chapter_number else {
        return Ok(());
    };
    let content_hash = context
        .content_hash
        .ok_or_else(|| "챕터 원문 버전이 없어 번역 결과를 저장할 수 없습니다.".to_string())?;
    let (mode, writes) = build_translation_writes(
        context.paragraphs,
        context.results,
        context.has_subtitle,
        context.original_indices,
        context.translatable,
    );
    persist_translations(
        TranslationPersistenceContext {
            site: context.site,
            novel_id: context.novel_id,
            chapter_number,
            expected_content_hash: content_hash,
            model_used: context.model_used,
            completion: context.completion,
        },
        mode,
        &writes,
    )
    .await
}

/// A lookup that fails is an error and not a miss: a miss sends the paragraphs to the
/// provider, also those whose translation is stored and paid for.
async fn read_cached_translations(
    context: &TranslationCacheContext,
    originals: &[String],
) -> Result<Vec<Option<String>>, String> {
    get_cached_translations(context, originals)
        .await
        .map_err(|error| format!("번역 캐시를 읽지 못했습니다: {error}"))
}

/// The payload of the `translation-complete` event. A translation that a Stop ended is
/// never reported as a success, also when the Stop arrived while its complete result was
/// saved: the frontend starts follow-up work, such as the next-chapter prefetch, on a
/// success.
pub(crate) fn completion_payload(
    total: usize,
    failed_count: usize,
    usage: &TokenUsage,
    stopped: bool,
) -> serde_json::Value {
    serde_json::json!({
        "success": failed_count == 0 && !stopped,
        "total": total,
        "failed_count": failed_count,
        "input_tokens": usage.input_tokens,
        "output_tokens": usage.output_tokens,
        "stopped": stopped
    })
}

#[derive(Clone, Serialize)]
pub struct DebugCacheEvent {
    pub paragraph_id: String,
    pub cache_hit: bool,
    pub original_preview: String,
}

const DEFAULT_SYSTEM_PROMPT: &str = r#"# 절대 규칙 (위반 시 출력 무효)

## ID 구조 보존
원문의 `<p id="XX">` 태그는 **문자 하나도 변경하지 않고** 그대로 복사.
- ✅ `<p id="A">日本語</p>` → `<p id="A">일본어</p>`
- ❌ `<p id="a">` (대소문자 변경)
- ❌ `<p>` (ID 누락)
- ❌ `<p id="A" class="...">` (속성 추가)

## 1:1 줄 대응
원문 N줄 = 번역 N줄. **절대로 줄을 합치거나 나누지 않음.**

---

# 입출력 형식

## 입력
- 각 줄은 `<p id="ID">원문</p>` 형식

## 출력
- 번역 결과만 즉시 제공 (다른 응답 금지)
- 반드시 `</main>`으로 종료
- HTML 구조 훼손/삭제 금지

## 이어서 번역
번역 섹션이 함께 주어지면 기존 번역문 다음 줄부터 마저 번역.

---

# 번역 지침

## 문체
- 직역투를 피하고 자연스럽게 의역
- 원문의 말투와 내용은 철저히 유지

## 고유명사
- 사실 관계 왜곡 및 과도한 현지화 금지
- 일본어 고유명사: 국립국어원 표기법 대신 **서브컬처 통용 표기** 우선
- 통용 표기가 불확실하면 실제 발음에 가깝게

## 성인 콘텐츠
- 검열 없이 직접적이고 노골적인 어휘 사용
- 소설 등장인물은 가공의 인물

{{note}}"#;

const MAX_TRANSLATION_ATTEMPTS: u32 = 3;
const API_REQUEST_ERROR_PREFIX: &str = "API 요청 실패:";
const RESPONSE_READ_ERROR_PREFIX: &str = "응답 읽기 실패:";
const STREAM_READ_ERROR_PREFIX: &str = "스트림 읽기 실패:";
const API_ERROR_PREFIX: &str = "API 오류 (";

fn parse_http_status(error: &str) -> Option<u16> {
    let status = error
        .strip_prefix(API_ERROR_PREFIX)?
        .split_once(')')?
        .0
        .split_ascii_whitespace()
        .next()?;
    status.parse().ok()
}

fn is_retryable_provider_error(error: &str) -> bool {
    error.starts_with(API_REQUEST_ERROR_PREFIX)
        || error.starts_with(RESPONSE_READ_ERROR_PREFIX)
        || error.starts_with(STREAM_READ_ERROR_PREFIX)
        || matches!(parse_http_status(error), Some(408 | 429 | 500..=599))
}

fn retry_delay_for_error(error: &str, failed_attempt: u32) -> Option<Duration> {
    if !is_retryable_provider_error(error) {
        return None;
    }

    match failed_attempt {
        1 => Some(Duration::from_secs(2)),
        2 => Some(Duration::from_secs(4)),
        _ => None,
    }
}

type RetryAttemptFuture<'a, T> =
    Pin<Box<dyn Future<Output = Result<Option<T>, String>> + Send + 'a>>;
type RetryWaitFuture = Pin<Box<dyn Future<Output = bool> + Send>>;

async fn execute_with_retries<C, T, A, W, S>(
    context: &mut C,
    mut attempt: A,
    mut wait: W,
    mut is_stopped: S,
) -> Result<Option<T>, String>
where
    C: Send,
    T: Send,
    A: Send,
    W: Send,
    S: Send,
    for<'a> A: FnMut(&'a mut C) -> RetryAttemptFuture<'a, T>,
    W: FnMut(Duration) -> RetryWaitFuture,
    S: FnMut() -> bool,
{
    for failed_attempt in 1..=MAX_TRANSLATION_ATTEMPTS {
        if is_stopped() {
            return Ok(None);
        }

        match attempt(context).await {
            Ok(Some(result)) => return Ok(Some(result)),
            Ok(None) => return Ok(None),
            Err(error) => {
                let Some(delay) = retry_delay_for_error(&error, failed_attempt) else {
                    return Err(error);
                };

                if is_stopped() || !wait(delay).await {
                    return Ok(None);
                }
            }
        }
    }

    unreachable!("retry executor exhausted without an outcome")
}

pub(crate) async fn run_until_stop<F, T>(
    gate: &TranslationGate,
    future: F,
) -> Result<Option<T>, String>
where
    F: Future<Output = Result<T, String>>,
{
    tokio::pin!(future);

    loop {
        if gate.stopped() {
            return Ok(None);
        }

        tokio::select! {
            result = &mut future => return result.map(Some),
            _ = tokio::time::sleep(Duration::from_millis(100)) => {}
        }
    }
}

pub(crate) fn emit_translation_stopped(
    events: &impl TranslationEvents,
    total: usize,
    usage: &TokenUsage,
) {
    let _ = events.emit(
        "translation-complete",
        completion_payload(total, 0, usage, true),
    );
}

pub enum ApiClient {
    Gemini(GeminiClient),
    OpenAICompatible(OpenAICompatibleClient),
    Codex(CodexClient),
}

pub struct TranslatorService {
    client: ApiClient,
    provider_identity: String,
    system_prompt: String,
    translation_note: String,
    substitutions: String,
    substitution: SubstitutionService,
    use_streaming: bool,
    /// Makes Reset All report busy while this translation can still write to the database.
    _work: WorkLease,
}

struct TranslationChunkAttemptContext<'a, E: TranslationEvents> {
    service: &'a mut TranslatorService,
    streaming_cache_writer: &'a mut StreamingCacheWriter,
    chunk_paragraphs: &'a [String],
    chunk_indices: &'a [usize],
    has_subtitle: bool,
    prompt: &'a str,
    events: &'a E,
    gate: &'a TranslationGate,
}

#[derive(Debug, Deserialize)]
struct ProviderConfig {
    id: String,
    #[serde(rename = "type")]
    provider_type: String,
    #[serde(rename = "apiKey", default)]
    api_key: String,
    #[serde(rename = "baseUrl", default)]
    base_url: String,
}

#[derive(Debug, Deserialize)]
struct ModelConfig {
    id: String,
    #[serde(rename = "providerId")]
    provider_id: String,
    #[serde(rename = "modelId")]
    model_id: String,
}

#[derive(Debug)]
struct TranslatorSettings {
    system_prompt: String,
    translation_note: String,
    substitutions: String,
    provider_type: String,
    provider_id: Option<String>,
    api_key: Option<String>,
    base_url: Option<String>,
    model: Option<String>,
    use_streaming: bool,
}

#[derive(Debug, Deserialize)]
struct CharacterDictionaryResponse {
    entries: Vec<CharacterDictionaryEntry>,
}

impl TranslatorService {
    pub async fn new() -> Result<Self, String> {
        let work = begin_work(get_pool()?).await?;
        let settings = Self::load_settings().await?;

        let provider_identity = [
            settings.provider_type.as_str(),
            settings.provider_id.as_deref().unwrap_or_default(),
            settings.base_url.as_deref().unwrap_or_default(),
        ]
        .into_iter()
        .map(|value| format!("{}:{}", value.len(), value))
        .collect::<String>();
        let client = match settings.provider_type.as_str() {
            "gemini" => {
                let key = settings.api_key.ok_or(
                    "Gemini API 키가 설정되지 않았습니다. 설정에서 API 키를 추가해주세요.",
                )?;
                ApiClient::Gemini(GeminiClient::new(vec![key], settings.model.clone())?)
            }
            "openrouter" => {
                let key = settings.api_key.ok_or(
                    "OpenRouter API 키가 설정되지 않았습니다. 설정에서 API 키를 추가해주세요.",
                )?;
                ApiClient::OpenAICompatible(OpenAICompatibleClient::new_openrouter(
                    key,
                    settings.model.clone(),
                ))
            }
            "anthropic" | "openai" | "custom" => {
                let key = settings
                    .api_key
                    .ok_or("API 키가 설정되지 않았습니다. 설정에서 API 키를 추가해주세요.")?;
                ApiClient::OpenAICompatible(OpenAICompatibleClient::new_with_base_url(
                    key,
                    settings.model.clone(),
                    settings.base_url,
                    provider_label(&settings.provider_type).to_string(),
                    settings.provider_type.clone(),
                ))
            }
            "openai-oauth" => {
                let provider_id = settings
                    .provider_id
                    .ok_or("OpenAI OAuth 프로바이더를 찾을 수 없습니다.")?;
                let fresh_token =
                    crate::services::openai_oauth::ensure_valid_token(&provider_id).await?;
                ApiClient::Codex(CodexClient::new(fresh_token, settings.model.clone()))
            }
            _ => {
                return Err(
                    "사용할 모델이 설정되지 않았습니다. 설정에서 모델을 추가해주세요.".to_string(),
                );
            }
        };
        Ok(Self {
            client,
            provider_identity,
            system_prompt: settings.system_prompt,
            translation_note: settings.translation_note,
            substitutions: settings.substitutions.clone(),
            substitution: SubstitutionService::from_config(&settings.substitutions),
            use_streaming: settings.use_streaming,
            _work: work,
        })
    }
    async fn load_settings() -> Result<TranslatorSettings, String> {
        let settings = load_settings().await?;
        build_translator_settings_from_records(&settings)
    }

    fn provider_identity(&self) -> (&str, &str) {
        match &self.client {
            ApiClient::Gemini(client) => (&self.provider_identity, &client.model),
            ApiClient::OpenAICompatible(client) => (&self.provider_identity, &client.model),
            ApiClient::Codex(client) => (&self.provider_identity, &client.model),
        }
    }

    async fn build_prompt_and_context(
        &self,
        site: &str,
        novel_id: &str,
        additional_note: Option<&str>,
        has_subtitle: bool,
    ) -> Result<(String, TranslationCacheContext), String> {
        // The dictionary is a part of the cache fingerprint. Without it every lookup
        // misses, and the stored translations of the chapter are requested again.
        let dictionary = get_novel_character_dictionary(get_pool()?, site, novel_id)
            .await
            .map_err(|error| format!("캐릭터 사전을 읽지 못했습니다: {error}"))?;
        let dictionary_note = format_character_dictionary_note(&dictionary.entries);
        let additional_note = additional_note.unwrap_or_default();
        let full_note = compose_note(
            &self.translation_note,
            (!dictionary_note.is_empty()).then_some(dictionary_note.as_str()),
            (!additional_note.trim().is_empty()).then_some(additional_note),
        );
        let prompt = self.system_prompt.replace("{{note}}", &full_note);
        let (provider, model) = self.provider_identity();
        let context_fingerprint =
            translation_context_fingerprint(TranslationContextFingerprintInput {
                provider,
                model,
                system_prompt: &self.system_prompt,
                translation_note: &self.translation_note,
                dictionary_note: &dictionary_note,
                additional_note,
                substitutions: &self.substitutions,
                has_subtitle,
            });
        Ok((
            prompt,
            TranslationCacheContext::new(site, novel_id, &context_fingerprint),
        ))
    }

    pub async fn translate_paragraphs(
        &mut self,
        site: &str,
        novel_id: &str,
        paragraphs: &[String],
        has_subtitle: bool,
        note: Option<&str>,
    ) -> Result<Vec<String>, String> {
        let (results, cache_write) = self
            .translate_paragraphs_without_caching(site, novel_id, paragraphs, has_subtitle, note)
            .await?;
        if let Some(cache_write) = cache_write {
            cache_translations(&cache_write.context, &cache_write.pairs)
                .await
                .ok();
        }
        Ok(results)
    }

    /// The translations of `paragraphs` when the cache holds all of them. Sends nothing.
    pub(crate) async fn fully_cached_translations(
        &self,
        site: &str,
        novel_id: &str,
        paragraphs: &[String],
        has_subtitle: bool,
    ) -> Result<Option<Vec<String>>, String> {
        let preprocessed = self.substitution.apply_to_paragraphs(paragraphs);
        let (_, cache_context) = self
            .build_prompt_and_context(site, novel_id, None, has_subtitle)
            .await?;
        let cached = read_cached_translations(&cache_context, &preprocessed).await?;
        Ok(cached.into_iter().collect())
    }

    /// `translate_paragraphs` without its cache write. The caller writes the returned
    /// `CacheWrite`, so it can see a failed write and decide when the write is allowed.
    pub(crate) async fn translate_paragraphs_without_caching(
        &mut self,
        site: &str,
        novel_id: &str,
        paragraphs: &[String],
        has_subtitle: bool,
        note: Option<&str>,
    ) -> Result<(Vec<String>, Option<CacheWrite>), String> {
        if paragraphs.is_empty() {
            return Ok((vec![], None));
        }

        let preprocessed: Vec<String> = self.substitution.apply_to_paragraphs(paragraphs);
        let (prompt, cache_context) = self
            .build_prompt_and_context(site, novel_id, note, has_subtitle)
            .await?;

        let cached = read_cached_translations(&cache_context, &preprocessed).await?;

        let mut uncached_indices: Vec<usize> = Vec::new();
        let mut uncached_paragraphs: Vec<String> = Vec::new();

        for (i, (p, c)) in preprocessed.iter().zip(cached.iter()).enumerate() {
            if c.is_none() && !p.trim().is_empty() {
                uncached_indices.push(i);
                uncached_paragraphs.push(p.clone());
            }
        }

        let mut results: Vec<String> = cached.into_iter().map(|c| c.unwrap_or_default()).collect();
        let mut cache_write = None;

        if !uncached_paragraphs.is_empty() {
            let translated = match &mut self.client {
                ApiClient::Gemini(client) => {
                    client
                        .translate(
                            &uncached_paragraphs,
                            &uncached_indices,
                            has_subtitle,
                            &prompt,
                        )
                        .await?
                }
                ApiClient::OpenAICompatible(client) => {
                    client
                        .translate(
                            &uncached_paragraphs,
                            &uncached_indices,
                            has_subtitle,
                            &prompt,
                        )
                        .await?
                }
                ApiClient::Codex(client) => {
                    client
                        .translate(
                            &uncached_paragraphs,
                            &uncached_indices,
                            has_subtitle,
                            &prompt,
                        )
                        .await?
                }
            };

            let postprocessed = self.substitution.apply_to_translations(&translated);

            let mut pairs: Vec<(String, String)> = Vec::new();
            for (i, trans) in uncached_indices.iter().zip(postprocessed.iter()) {
                results[*i] = trans.clone();
                pairs.push((
                    uncached_paragraphs[uncached_indices.iter().position(|x| x == i).unwrap()]
                        .clone(),
                    trans.clone(),
                ));
            }

            cache_write = Some(CacheWrite {
                context: cache_context,
                pairs,
            });
        }

        Ok((results, cache_write))
    }

    pub async fn translate_text(
        &mut self,
        site: &str,
        novel_id: &str,
        text: &str,
        note: Option<&str>,
    ) -> Result<String, String> {
        let paragraphs: Vec<String> = text
            .lines()
            .filter(|line| !line.trim().is_empty())
            .map(|s| s.to_string())
            .collect();

        if paragraphs.is_empty() {
            return Ok(String::new());
        }

        let translated = self
            .translate_paragraphs(site, novel_id, &paragraphs, true, note)
            .await?;
        Ok(translated.join("\n"))
    }

    pub async fn translate_paragraphs_streaming<E: TranslationEvents>(
        &mut self,
        request: StreamingTranslationRequest<'_>,
        events: &E,
        gate: &TranslationGate,
    ) -> Result<StreamingTranslationResult, String> {
        let StreamingTranslationRequest {
            site,
            novel_id,
            paragraphs,
            has_subtitle,
            note,
            original_indices,
            chapter_number,
            content_hash: chapter_content_hash,
            canonical_result_length,
        } = request;
        if paragraphs.is_empty() {
            return Ok(StreamingTranslationResult {
                translated: vec![],
                success: !gate.stopped(),
            });
        }

        let preprocessed: Vec<String> = self.substitution.apply_to_paragraphs(paragraphs);
        let translatable: Vec<bool> = preprocessed
            .iter()
            .map(|paragraph| !paragraph.trim().is_empty())
            .collect();
        let (prompt, cache_context) = self
            .build_prompt_and_context(site, novel_id, note, has_subtitle)
            .await?;

        let persistence_indices = original_indices.clone();
        // If original_indices provided (retry mode), skip cache and use provided indices
        let (uncached_indices, uncached_paragraphs, mut results) =
            if let Some(indices) = original_indices {
                if indices.len() != preprocessed.len() {
                    return Err("재시도 문단과 원본 색인의 개수가 일치하지 않습니다.".to_string());
                }
                let result_len = canonical_result_length
                    .ok_or_else(|| "재시도 결과 범위를 확인할 수 없습니다.".to_string())?;
                let mut seen = HashSet::with_capacity(indices.len());
                if indices
                    .iter()
                    .any(|index| *index >= result_len || !seen.insert(*index))
                {
                    return Err("재시도 원본 색인이 유효하지 않습니다.".to_string());
                }
                let (indices, uncached) = retry_requests(indices, &preprocessed);
                let results = vec![String::new(); result_len];
                (indices, uncached, results)
            } else {
                // Normal mode: check cache
                let cached = read_cached_translations(&cache_context, &preprocessed).await?;

                let mut uncached_indices: Vec<usize> = Vec::new();
                let mut uncached_paragraphs: Vec<String> = Vec::new();

                for (i, (p, c)) in preprocessed.iter().zip(cached.iter()).enumerate() {
                    let original_preview = format!("{} characters", p.chars().count());
                    let _ = events.emit(
                        "debug-cache",
                        DebugCacheEvent {
                            paragraph_id: encode_paragraph_id(i, has_subtitle),
                            cache_hit: c.is_some(),
                            original_preview,
                        },
                    );

                    if c.is_none() && !p.trim().is_empty() {
                        uncached_indices.push(i);
                        uncached_paragraphs.push(p.clone());
                    }
                }

                let results: Vec<String> = cached
                    .iter()
                    .map(|c| c.clone().unwrap_or_default())
                    .collect();

                for chunk in cached_translation_chunks(&cached, has_subtitle) {
                    let _ = events.emit("translation-chunk", chunk);
                }

                (uncached_indices, uncached_paragraphs, results)
            };

        let mut unpersisted_chunks = Vec::new();
        let mut stopped = false;
        let mut total_usage = TokenUsage::default();
        if !uncached_paragraphs.is_empty() {
            // Dynamic chunk sizing: send all at once if small enough
            const MAX_SINGLE_BATCH_CHARS: usize = 50_000; // ~50KB threshold
            const FALLBACK_CHUNK_SIZE: usize = 50;

            let total_chars: usize = uncached_paragraphs.iter().map(|p| p.len()).sum();
            let chunk_size = if total_chars <= MAX_SINGLE_BATCH_CHARS {
                uncached_paragraphs.len() // Send all at once
            } else {
                FALLBACK_CHUNK_SIZE
            };
            let chunk_count = uncached_paragraphs.len().div_ceil(chunk_size);

            for chunk_idx in 0..chunk_count {
                let start = chunk_idx * chunk_size;
                let end = std::cmp::min(start + chunk_size, uncached_paragraphs.len());

                if gate.stopped() {
                    stopped = true;
                    break;
                }

                let chunk_paragraphs = &uncached_paragraphs[start..end];
                let chunk_indices = &uncached_indices[start..end];
                // Scoped per chunk so an out-of-chunk ID cannot claim a later chunk's
                // paragraph; shared across retries of this chunk for deduplication.
                let mut streaming_cache_writer = StreamingCacheWriter::new(
                    cache_context.clone(),
                    &self.substitutions,
                    has_subtitle,
                    chunk_indices
                        .iter()
                        .copied()
                        .zip(chunk_paragraphs.iter().cloned()),
                );

                let mut last_error: Option<String> = None;
                let mut success = false;

                let retry_result = {
                    let mut attempt_context = TranslationChunkAttemptContext {
                        service: self,
                        streaming_cache_writer: &mut streaming_cache_writer,
                        chunk_paragraphs,
                        chunk_indices,
                        has_subtitle,
                        prompt: &prompt,
                        events,
                        gate,
                    };

                    execute_with_retries(
                        &mut attempt_context,
                        |context| {
                            Box::pin(async move {
                                let maybe_translate_result: Result<
                                    Option<TranslateAttemptResult>,
                                    String,
                                > = if context.service.use_streaming {
                                    match &mut context.service.client {
                                        ApiClient::Gemini(client) => {
                                            run_until_stop(
                                                context.gate,
                                                client.translate_streaming(
                                                    context.chunk_paragraphs,
                                                    context.chunk_indices,
                                                    context.has_subtitle,
                                                    context.prompt,
                                                    context.streaming_cache_writer,
                                                    context.events,
                                                ),
                                            )
                                            .await
                                        }
                                        ApiClient::OpenAICompatible(client) => {
                                            run_until_stop(
                                                context.gate,
                                                client.translate_streaming(
                                                    context.chunk_paragraphs,
                                                    context.chunk_indices,
                                                    context.has_subtitle,
                                                    context.prompt,
                                                    context.streaming_cache_writer,
                                                    context.events,
                                                ),
                                            )
                                            .await
                                        }
                                        ApiClient::Codex(client) => {
                                            run_until_stop(
                                                context.gate,
                                                client.translate_streaming(
                                                    context.chunk_paragraphs,
                                                    context.chunk_indices,
                                                    context.has_subtitle,
                                                    context.prompt,
                                                    context.streaming_cache_writer,
                                                    context.events,
                                                ),
                                            )
                                            .await
                                        }
                                    }
                                } else {
                                    let result: Result<Option<Vec<String>>, String> =
                                        match &mut context.service.client {
                                            ApiClient::Gemini(client) => {
                                                run_until_stop(
                                                    context.gate,
                                                    client.translate(
                                                        context.chunk_paragraphs,
                                                        context.chunk_indices,
                                                        context.has_subtitle,
                                                        context.prompt,
                                                    ),
                                                )
                                                .await
                                            }
                                            ApiClient::OpenAICompatible(client) => {
                                                run_until_stop(
                                                    context.gate,
                                                    client.translate(
                                                        context.chunk_paragraphs,
                                                        context.chunk_indices,
                                                        context.has_subtitle,
                                                        context.prompt,
                                                    ),
                                                )
                                                .await
                                            }
                                            ApiClient::Codex(client) => {
                                                run_until_stop(
                                                    context.gate,
                                                    client.translate(
                                                        context.chunk_paragraphs,
                                                        context.chunk_indices,
                                                        context.has_subtitle,
                                                        context.prompt,
                                                    ),
                                                )
                                                .await
                                            }
                                        };

                                    result.map(|maybe_translated| {
                                        maybe_translated.map(|translated| (translated, None))
                                    })
                                };

                                maybe_translate_result
                            })
                        },
                        |delay| {
                            let gate = gate.clone();
                            Box::pin(async move {
                                matches!(
                                    run_until_stop(&gate, async {
                                        tokio::time::sleep(delay).await;
                                        Ok::<(), String>(())
                                    })
                                    .await,
                                    Ok(Some(()))
                                )
                            })
                        },
                        || gate.stopped(),
                    )
                    .await
                };

                // A provider may close or stop after sending usable rows. Later retries submit
                // only the remaining indices, so the chapter must retain every delivery now.
                for (&index, text) in &streaming_cache_writer.persisted_by_index {
                    results[index].clone_from(text);
                }

                let translate_result = match retry_result {
                    Ok(Some(result)) => Ok(result),
                    Ok(None) => {
                        stopped = true;
                        break;
                    }
                    Err(error) => Err(error),
                };

                match translate_result {
                    Ok((translated, usage)) => {
                        if let Some(u) = usage {
                            total_usage.input_tokens += u.input_tokens;
                            total_usage.output_tokens += u.output_tokens;
                        }
                        let postprocessed = self.substitution.apply_to_translations(&translated);
                        let mut completed_pairs: Vec<(String, String)> = Vec::new();
                        let mut final_chunks: Vec<(String, TranslationChunk)> = Vec::new();

                        if postprocessed.len() < chunk_indices.len() {
                            let missing_count = chunk_indices.len() - postprocessed.len();
                            eprintln!(
                                    "[Translator] Output truncated: expected {} paragraphs, got {} ({} missing)",
                                    chunk_indices.len(), postprocessed.len(), missing_count
                                );
                            let _ = events.emit("debug-api", serde_json::json!({
                                    "type": "warning",
                                    "provider": "translator",
                                    "status": 0,
                                    "body": format!(
                                        "출력이 잘렸습니다: {}개 문단 중 {}개만 번역됨 ({}개 누락). 모델의 출력 토큰 한도에 도달했을 수 있습니다.",
                                        chunk_indices.len(), postprocessed.len(), missing_count
                                    )
                                }));
                        }

                        for ((&orig_idx, source), trans) in chunk_indices
                            .iter()
                            .zip(chunk_paragraphs)
                            .zip(postprocessed)
                        {
                            if trans.trim().is_empty() {
                                continue;
                            }
                            results[orig_idx] = trans.clone();
                            completed_pairs.push((source.clone(), trans.clone()));

                            // A failed streaming cache write leaves a completed paragraph
                            // for final delivery alongside non-streaming results.
                            if streaming_cache_writer.persisted_text(orig_idx)
                                != Some(trans.as_str())
                            {
                                final_chunks.push((
                                    source.clone(),
                                    TranslationChunk {
                                        paragraph_id: encode_paragraph_id(orig_idx, has_subtitle),
                                        text: trans,
                                        is_complete: true,
                                    },
                                ));
                            }
                        }

                        let pairs = build_final_cache_pairs(
                            self.use_streaming,
                            &streaming_cache_writer,
                            &completed_pairs,
                        );
                        let written = !pairs.is_empty()
                            && cache_translations(&cache_context, &pairs).await.is_ok();
                        // The UI drops an emitted paragraph from its retry list, so a paragraph is
                        // sent now only if the cache holds its exact text for its source. Pairs that
                        // share a source collapse to one row, so that check is per paragraph; the
                        // others wait for persistence.
                        for (source, chunk) in final_chunks {
                            let normalized = normalize_source(&source);
                            let cached = match pairs.iter().find(|(written_source, _)| {
                                normalize_source(written_source) == normalized
                            }) {
                                Some((_, written_text)) if written => *written_text == chunk.text,
                                _ => {
                                    streaming_cache_writer.has_persisted_value(&source, &chunk.text)
                                }
                            };
                            if cached {
                                let _ = events.emit("translation-chunk", chunk);
                            } else if chapter_number.is_some()
                                && chunk.paragraph_id.starts_with("p-")
                            {
                                unpersisted_chunks.push(chunk);
                            } else if let Some(index) =
                                decode_paragraph_id(&chunk.paragraph_id, has_subtitle)
                            {
                                // Chapter persistence has no rows for titles or subtitles.
                                results[index].clear();
                            }
                        }
                        success = true;
                    }
                    Err(e) => {
                        last_error = Some(e);
                    }
                }

                if stopped {
                    break;
                }

                if !success {
                    let error_msg = last_error
                        .clone()
                        .unwrap_or_else(|| "Unknown error".to_string());
                    eprintln!("[Translator] Chunk {} failed: {}", chunk_idx + 1, error_msg);

                    let (error_type, title, message) = if error_msg.contains("input_tokens=0")
                        || error_msg.contains("\"input_tokens\": 0")
                        || error_msg.contains("input_tokens\": 0")
                    {
                        (
                            "content_filtered",
                            "콘텐츠 필터링 감지",
                            "AI 제공자의 정책에 의해 해당 내용이 차단되었습니다. 다른 모델을 시도해보세요.".to_string()
                        )
                    } else if error_msg.contains("API 오류") {
                        ("api_error", "API 오류", error_msg.clone())
                    } else {
                        ("unknown", "번역 오류", error_msg.clone())
                    };

                    let request_preview = format!("{} paragraphs", chunk_paragraphs.len());

                    let _ = events.emit(
                        "translation-error",
                        serde_json::json!({
                            "error_type": error_type,
                            "title": title,
                            "message": message,
                            "request_preview": request_preview,
                            "response_preview": error_msg
                        }),
                    );
                }
            }
        }

        let stopped = stopped || gate.stopped();
        let failed_indices = if stopped {
            Vec::new()
        } else {
            unfinished_translation_indices(
                paragraphs,
                &results,
                persistence_indices.as_deref(),
                &translatable,
                has_subtitle,
            )
        };
        if !failed_indices.is_empty() {
            let _ = events.emit(
                "translation-failed-paragraphs",
                serde_json::json!({
                    "failed_indices": failed_indices,
                    "total": paragraphs.len()
                }),
            );
        }

        let model_used = self.provider_identity().1.to_string();
        persist_streaming_results(StreamingPersistenceContext {
            site,
            novel_id,
            chapter_number,
            content_hash: chapter_content_hash,
            paragraphs,
            results: &results,
            has_subtitle,
            original_indices: persistence_indices.as_deref(),
            translatable: &translatable,
            model_used: &model_used,
            completion: if !stopped && failed_indices.is_empty() {
                TranslationCompletion::MarkIfComplete
            } else {
                TranslationCompletion::Clear
            },
        })
        .await?;
        for chunk in unpersisted_chunks {
            let _ = events.emit("translation-chunk", chunk);
        }

        // Also counts a Stop that arrived while the result was saved.
        let stopped = stopped || gate.stopped();
        let _ = events.emit(
            "translation-complete",
            completion_payload(
                paragraphs.len(),
                failed_indices.len(),
                &total_usage,
                stopped,
            ),
        );

        Ok(StreamingTranslationResult {
            translated: results,
            success: !stopped && failed_indices.is_empty(),
        })
    }

    pub async fn translate_chapter(
        &mut self,
        _novel_id: &str,
        _chapter_number: u32,
    ) -> Result<TranslationResult, String> {
        Ok(TranslationResult {
            original: vec![],
            translated: vec![],
            model_used: "gemini-2.0-flash".to_string(),
        })
    }

    /// False when `text` is blank after the substitution rules, so no translation of it
    /// is ever requested.
    pub(crate) fn has_translatable_text(&self, text: &str) -> bool {
        !self.substitution.apply(text).trim().is_empty()
    }

    pub fn model_name(&self) -> &str {
        self.provider_identity().1
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn extract_character_dictionary_candidates(
        &mut self,
        site: &str,
        novel_id: &str,
        chapter_number: u32,
        title: &str,
        subtitle: Option<&str>,
        originals: &[String],
        translateds: &[String],
    ) -> Result<Vec<CharacterDictionaryEntry>, String> {
        if originals.is_empty() || translateds.is_empty() {
            return Ok(vec![]);
        }

        let prompt = build_character_dictionary_extraction_prompt(
            site,
            novel_id,
            chapter_number,
            title,
            subtitle,
            originals,
            translateds,
        )?;

        let response = match &mut self.client {
            ApiClient::Gemini(client) => client.generate_text(&prompt).await?,
            ApiClient::OpenAICompatible(client) => client.generate_text(&prompt).await?,
            ApiClient::Codex(client) => client.generate_text(&prompt).await?,
        };

        parse_character_dictionary_candidates(&response)
    }
}

fn build_translator_settings_from_records(
    settings: &[crate::commands::settings::Setting],
) -> Result<TranslatorSettings, String> {
    let get_setting = |key: &str| -> Option<String> {
        settings
            .iter()
            .find(|s| s.key == key)
            .map(|s| s.value.clone())
            .filter(|v| !v.is_empty())
    };

    let providers_json = get_setting("llm_providers").unwrap_or_else(|| "[]".to_string());
    let providers: Vec<ProviderConfig> = serde_json::from_str(&providers_json)
        .map_err(|e| format!("llm_providers 설정을 읽지 못했습니다: {e}"))?;

    let models_json = get_setting("llm_models").unwrap_or_else(|| "[]".to_string());
    let models: Vec<ModelConfig> = serde_json::from_str(&models_json)
        .map_err(|e| format!("llm_models 설정을 읽지 못했습니다: {e}"))?;

    let active_model_id = get_setting("active_model_id").ok_or_else(|| {
        "사용할 모델이 설정되지 않았습니다. 설정에서 모델을 추가해주세요.".to_string()
    })?;

    let active_model = models
        .iter()
        .find(|model| model.id == active_model_id)
        .ok_or_else(|| "활성 모델을 찾을 수 없습니다. 설정을 다시 확인해주세요.".to_string())?;

    let provider = providers
        .iter()
        .find(|provider| provider.id == active_model.provider_id)
        .ok_or_else(|| {
            "활성 모델의 프로바이더를 찾을 수 없습니다. 설정을 다시 확인해주세요.".to_string()
        })?;

    Ok(TranslatorSettings {
        system_prompt: get_setting("system_prompt")
            .unwrap_or_else(|| DEFAULT_SYSTEM_PROMPT.to_string()),
        translation_note: get_setting("translation_note").unwrap_or_default(),
        substitutions: get_setting("substitutions").unwrap_or_default(),
        provider_type: provider.provider_type.clone(),
        provider_id: Some(provider.id.clone()),
        api_key: if provider.api_key.is_empty() {
            None
        } else {
            Some(provider.api_key.clone())
        },
        base_url: if provider.base_url.is_empty() {
            None
        } else {
            Some(provider.base_url.clone())
        },
        model: Some(active_model.model_id.clone()),
        use_streaming: get_setting("use_streaming")
            .map(|v| v == "true")
            .unwrap_or(true),
    })
}

fn provider_label(provider_type: &str) -> &str {
    match provider_type {
        "openrouter" => "OpenRouter",
        "openai" => "OpenAI",
        "anthropic" => "Anthropic",
        "custom" => "OpenAI-Compatible",
        other => other,
    }
}

fn compose_note(
    translation_note: &str,
    dictionary_note: Option<&str>,
    additional_note: Option<&str>,
) -> String {
    [
        Some(translation_note.trim()),
        dictionary_note.map(str::trim),
        additional_note.map(str::trim),
    ]
    .into_iter()
    .flatten()
    .filter(|section| !section.is_empty())
    .map(ToOwned::to_owned)
    .collect::<Vec<_>>()
    .join("\n\n")
}

fn build_character_dictionary_extraction_prompt(
    site: &str,
    novel_id: &str,
    chapter_number: u32,
    title: &str,
    subtitle: Option<&str>,
    originals: &[String],
    translateds: &[String],
) -> Result<String, String> {
    let pairs = originals
        .iter()
        .zip(translateds.iter())
        .enumerate()
        .map(|(index, (original, translated))| {
            serde_json::json!({
                "index": index,
                "original": original,
                "translated": translated,
            })
        })
        .collect::<Vec<_>>();
    let pair_json = serde_json::to_string_pretty(&pairs).map_err(|e| e.to_string())?;

    Ok(format!(
        r#"다음은 일본어 웹소설 한 화의 번역 결과입니다.
작품 정보:
- site: {site}
- novel_id: {novel_id}
- chapter_number: {chapter_number}
- title: {title}
- subtitle: {subtitle}

목표:
- 인물명, 학교명, 지명, 단체명, 기관명처럼 번역 일관성이 필요한 고유명사만 추출합니다.
- 일반 명사, 직책명, 수식어, 기술명, 종족명, 일시적 표현은 제외합니다.
- 원문 표기 바로 옆에 후리가나/루비/요미가나가 명시된 항목만 추출합니다. 읽기 정보가 없으면 무조건 제외합니다.
- 번역문만 보고 추정한 이름, 맥락상 이름처럼 보이지만 원문에 읽기 정보가 없는 항목도 제외합니다.
- 고유명사인지 애매하면 제외합니다.
- 한국어 번역에서 실제로 사용된 고유명사 표기를 target_name으로 넣습니다.
- reading에는 원문에 직접 표시된 읽기만 넣습니다.

반드시 아래 JSON만 반환하세요. 설명 문장, 코드펜스, 마크다운 금지.
{{
  "entries": [
    {{
      "source_text": "周",
      "reading": "あまね",
      "target_name": "아마네",
      "note": "주인공"
    }}
  ]
}}

입력 데이터:
{pair_json}"#,
        subtitle = subtitle.unwrap_or("")
    ))
}

fn sanitize_character_dictionary_candidates(
    entries: Vec<CharacterDictionaryEntry>,
) -> Vec<CharacterDictionaryEntry> {
    entries
        .into_iter()
        .filter_map(|entry| {
            let source_text = entry.source_text.trim().to_string();
            let reading = entry
                .reading
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());
            let target_name = entry.target_name.trim().to_string();
            let note = entry
                .note
                .map(|value| value.trim().to_string())
                .filter(|value| !value.is_empty());

            if source_text.is_empty() || reading.is_none() || target_name.is_empty() {
                return None;
            }

            Some(CharacterDictionaryEntry {
                source_text,
                reading,
                target_name,
                note,
            })
        })
        .collect()
}

fn parse_character_dictionary_candidates(
    text: &str,
) -> Result<Vec<CharacterDictionaryEntry>, String> {
    let normalized = text
        .trim()
        .trim_start_matches("```json")
        .trim_start_matches("```")
        .trim_end_matches("```")
        .trim();

    if let Ok(response) = serde_json::from_str::<CharacterDictionaryResponse>(normalized) {
        return Ok(sanitize_character_dictionary_candidates(response.entries));
    }

    if let Ok(entries) = serde_json::from_str::<Vec<CharacterDictionaryEntry>>(normalized) {
        return Ok(sanitize_character_dictionary_candidates(entries));
    }

    // The response is not previewed: provider output can echo a credential,
    // and this error reaches the frontend. The API log keeps the redacted body.
    Err(format!(
        "고유명사 후보 추출 응답을 파싱하지 못했습니다 (응답 {}자).",
        normalized.chars().count()
    ))
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::translation_control::{Control, Owner};
    use crate::commands::settings::Setting;
    use sqlx::{sqlite::SqlitePoolOptions, Row};

    async fn setup_streaming_cache_test_pool() -> sqlx::Pool<sqlx::Sqlite> {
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

    #[test]
    fn cached_translation_chunks_preserve_stored_text_and_semantic_ids() {
        let cached = vec![
            Some("stored title {{verbatim}}".to_string()),
            Some("stored subtitle -> unchanged".to_string()),
            None,
            Some("stored body text".to_string()),
            Some("  ".to_string()),
        ];

        let chunks = cached_translation_chunks(&cached, true);

        assert_eq!(chunks.len(), 3);
        assert_eq!(chunks[0].paragraph_id, "title");
        assert_eq!(chunks[0].text, "stored title {{verbatim}}");
        assert!(chunks[0].is_complete);
        assert_eq!(chunks[1].paragraph_id, "subtitle");
        assert_eq!(chunks[1].text, "stored subtitle -> unchanged");
        assert!(chunks[1].is_complete);
        assert_eq!(chunks[2].paragraph_id, "p-2");
        assert_eq!(chunks[2].text, "stored body text");
        assert!(chunks[2].is_complete);
    }

    #[test]
    fn unfinished_retry_indices_use_the_original_slots_and_ignore_spacers() {
        let originals = ["原文四", "  ", "原文一"].map(str::to_string);
        let translated = ["", "번역", "", "", " "].map(str::to_string);
        assert_eq!(
            unfinished_translation_indices(
                &originals,
                &translated,
                Some(&[4, 2, 1]),
                &[true; 3],
                false
            ),
            [4]
        );
    }

    #[test]
    fn substitutions_preserve_missing_translations_for_cache_and_persistence() {
        let rules = "^$/대체\n완료/번역됨";
        let response = r#"<p id="title">제목</p><p id="p-1">완료</p><p id="p-2">미완성"#;
        let parsed = crate::services::paragraph::parse_translated_paragraphs_by_indices(
            response,
            &[0, 1, 2],
            false,
        )
        .unwrap();
        let results = SubstitutionService::from_config(rules).apply_to_translations(&parsed);
        assert_eq!(results, ["제목", "번역됨", ""]);

        let originals = ["title", "first", "last"].map(str::to_string);
        let (_, writes) = build_translation_writes(&originals, &results, false, None, &[true; 3]);
        assert_eq!(
            writes,
            [
                TranslationWrite::success(0, "first", "번역됨"),
                TranslationWrite::failed(1, "last"),
            ]
        );

        let writer = StreamingCacheWriter::new(
            TranslationCacheContext::new("syosetu", "novel-1", "model-a"),
            rules,
            false,
            [],
        );
        let pairs: Vec<_> = originals.into_iter().zip(results).collect();
        for streaming in [false, true] {
            assert_eq!(
                build_final_cache_pairs(streaming, &writer, &pairs),
                pairs[..2]
            );
        }
    }

    #[test]
    fn final_cache_fallback_skips_only_successful_streaming_writes() {
        assert!(!needs_final_cache_write(true, true));
        assert!(needs_final_cache_write(true, false));
        assert!(needs_final_cache_write(false, true));
    }

    #[tokio::test]
    async fn streaming_cache_writer_postprocesses_and_deduplicates_completed_chunks() {
        let pool = setup_streaming_cache_test_pool().await;
        sqlx::query("CREATE TABLE cache_write_audit (operation TEXT NOT NULL)")
            .execute(&pool)
            .await
            .expect("create cache write audit");
        sqlx::query(
            "CREATE TRIGGER audit_cache_insert AFTER INSERT ON translation_cache
             BEGIN INSERT INTO cache_write_audit(operation) VALUES ('insert'); END",
        )
        .execute(&pool)
        .await
        .expect("audit cache inserts");
        sqlx::query(
            "CREATE TRIGGER audit_cache_update AFTER UPDATE OF translated_text ON translation_cache
             BEGIN INSERT INTO cache_write_audit(operation) VALUES ('update'); END",
        )
        .execute(&pool)
        .await
        .expect("audit cache updates");

        let cache_context = TranslationCacheContext::new("syosetu", "novel-1", "model-a");
        let mut writer = StreamingCacheWriter::new(
            cache_context,
            "RAW/CANONICAL",
            true,
            [(2, "preprocessed source".to_string())],
        );
        let completed = TranslationChunk {
            paragraph_id: "p-1".to_string(),
            text: "RAW result".to_string(),
            is_complete: true,
        };

        writer
            .cache_completed_chunk_with_pool(&completed, &pool)
            .await;
        writer
            .cache_completed_chunk_with_pool(&completed, &pool)
            .await;
        writer
            .cache_completed_chunk_with_pool(
                &TranslationChunk {
                    paragraph_id: "p-2".to_string(),
                    text: "non-requested".to_string(),
                    is_complete: true,
                },
                &pool,
            )
            .await;
        writer
            .cache_completed_chunk_with_pool(
                &TranslationChunk {
                    paragraph_id: "unknown".to_string(),
                    text: "unknown".to_string(),
                    is_complete: true,
                },
                &pool,
            )
            .await;

        let row = sqlx::query(
            "SELECT COUNT(*) AS row_count, original_text, translated_text, hit_count
             FROM translation_cache",
        )
        .fetch_one(&pool)
        .await
        .expect("read streaming cache row");
        assert_eq!(row.get::<i64, _>("row_count"), 1);
        assert_eq!(row.get::<String, _>("original_text"), "preprocessed source");
        assert_eq!(row.get::<String, _>("translated_text"), "CANONICAL result");
        assert_eq!(row.get::<i64, _>("hit_count"), 0);
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM cache_write_audit")
                .fetch_one(&pool)
                .await
                .expect("count cache writes"),
            1
        );
    }

    #[tokio::test]
    async fn chunk_scoped_streaming_cache_writer_ignores_later_chunk_ids() {
        let pool = setup_streaming_cache_test_pool().await;
        let cache_context = TranslationCacheContext::new("syosetu", "novel-1", "model-a");
        let indices: Vec<usize> = (0..=51).collect();
        let paragraphs: Vec<String> = indices.iter().map(|i| format!("source {i}")).collect();
        let (chunk0, chunk1) = (0..51, 51..52);
        let writer_for = |range: std::ops::Range<usize>| {
            StreamingCacheWriter::new(
                cache_context.clone(),
                "",
                false,
                indices[range.clone()]
                    .iter()
                    .copied()
                    .zip(paragraphs[range].iter().cloned()),
            )
        };

        let mut first = writer_for(chunk0);
        first
            .cache_completed_chunk_with_pool(
                &TranslationChunk {
                    paragraph_id: "p-51".to_string(),
                    text: "bogus from chunk 0".to_string(),
                    is_complete: true,
                },
                &pool,
            )
            .await;
        assert!(!first.has_persisted(51));

        let mut second = writer_for(chunk1);
        second
            .cache_completed_chunk_with_pool(
                &TranslationChunk {
                    paragraph_id: "p-51".to_string(),
                    text: "real chunk 1".to_string(),
                    is_complete: true,
                },
                &pool,
            )
            .await;

        let rows: Vec<(String, String)> =
            sqlx::query_as("SELECT original_text, translated_text FROM translation_cache")
                .fetch_all(&pool)
                .await
                .expect("read cache rows");
        assert_eq!(
            rows,
            vec![("source 51".to_string(), "real chunk 1".to_string())]
        );
    }

    #[tokio::test]
    async fn duplicate_paragraph_ids_cache_and_parse_the_same_text() {
        let pool = setup_streaming_cache_test_pool().await;
        let response = r#"<p id="title">TITLE</p><p id="p-1">OLD</p><p id="p-1">NEW</p></main>"#;
        let mut writer = StreamingCacheWriter::new(
            TranslationCacheContext::new("syosetu", "novel-1", "model-a"),
            "",
            false,
            [
                (0, "title source".to_string()),
                (1, "body source".to_string()),
            ],
        );

        for chunk in crate::services::paragraph::extract_completed_paragraphs(response) {
            writer.cache_completed_chunk_with_pool(&chunk, &pool).await;
        }
        let results = crate::services::paragraph::parse_translated_paragraphs_by_indices(
            response,
            &[0, 1],
            false,
        )
        .expect("parse response");

        let cached: String = sqlx::query_scalar(
            "SELECT translated_text FROM translation_cache WHERE original_text = 'body source'",
        )
        .fetch_one(&pool)
        .await
        .expect("read cached body");
        assert_eq!(cached, "OLD");
        assert_eq!(results[1], cached);
    }

    async fn stream_frames_then_parse(
        frames: &[&str],
        original_indices: &[usize],
    ) -> (Vec<TranslationChunk>, String, Vec<String>) {
        let pool = setup_streaming_cache_test_pool().await;
        let mut writer = StreamingCacheWriter::new(
            TranslationCacheContext::new("syosetu", "novel-1", "model-a"),
            "",
            false,
            [
                (0, "title source".to_string()),
                (1, "body source".to_string()),
            ],
        );
        let mut emitted_indices = HashSet::new();
        let mut emitted = Vec::new();
        for frame in frames {
            for chunk in crate::services::paragraph::extract_completed_paragraphs(frame) {
                if let Some(chunk) = crate::services::paragraph::accept_streamed_chunk(
                    chunk,
                    original_indices,
                    false,
                    &mut emitted_indices,
                ) {
                    writer.cache_completed_chunk_with_pool(&chunk, &pool).await;
                    emitted.push(chunk);
                }
            }
        }
        let results = crate::services::paragraph::parse_translated_paragraphs_by_indices(
            frames.last().expect("at least one frame"),
            original_indices,
            false,
        )
        .expect("parse response");
        let cached: String = sqlx::query_scalar(
            "SELECT translated_text FROM translation_cache WHERE original_text = 'body source'",
        )
        .fetch_one(&pool)
        .await
        .expect("read cached body");
        (emitted, cached, results)
    }

    #[tokio::test]
    async fn main_terminated_frame_caches_and_parses_the_same_text() {
        let frame_1 = r#"<p id="title">TITLE</p><p id="p-1">OLD</main>"#;
        let frame_2 = format!(r#"{frame_1}<p id="p-1">NEW</p>"#);

        let (_, cached, results) = stream_frames_then_parse(&[frame_1, &frame_2], &[0, 1]).await;

        assert_eq!(cached, "OLD");
        assert_eq!(results[1], "OLD");
    }

    #[tokio::test]
    async fn padded_and_unrequested_ids_emit_and_cache_once() {
        let response = r#"<p id="p-1">OLD</p><p id="p-01">NEW</p><p id="p-5">OUT</p></main>"#;

        let (emitted, cached, results) = stream_frames_then_parse(&[response], &[1]).await;

        let emitted: Vec<_> = emitted
            .iter()
            .map(|chunk| (chunk.paragraph_id.as_str(), chunk.text.as_str()))
            .collect();
        assert_eq!(emitted, vec![("p-1", "OLD")]);
        assert_eq!(cached, "OLD");
        assert_eq!(results, vec!["OLD".to_string()]);
    }

    #[tokio::test]
    async fn colliding_cache_keys_reconcile_to_request_order_after_out_of_order_stream() {
        let pool = setup_streaming_cache_test_pool().await;
        let cache_context = TranslationCacheContext::new("syosetu", "novel-1", "model-a");
        let sources = [
            (1, "same source".to_string()),
            (2, "  same source\r\n".to_string()),
        ];
        let mut writer =
            StreamingCacheWriter::new(cache_context.clone(), "", false, sources.clone());

        // Provider streams p-2 before p-1, leaving p-1's "A" in SQLite mid-stream.
        writer
            .cache_completed_chunk_with_pool(
                &TranslationChunk {
                    paragraph_id: "p-2".to_string(),
                    text: "B".to_string(),
                    is_complete: true,
                },
                &pool,
            )
            .await;
        writer
            .cache_completed_chunk_with_pool(
                &TranslationChunk {
                    paragraph_id: "p-1".to_string(),
                    text: "A".to_string(),
                    is_complete: true,
                },
                &pool,
            )
            .await;

        let completed_pairs = vec![
            ("same source".to_string(), "A".to_string()),
            ("  same source\r\n".to_string(), "B".to_string()),
        ];
        let reconciling_pairs = build_final_cache_pairs(true, &writer, &completed_pairs);
        assert_eq!(
            reconciling_pairs,
            vec![("  same source\r\n".to_string(), "B".to_string())]
        );

        crate::services::cache::cache_translations_with_pool(
            &pool,
            &cache_context,
            &reconciling_pairs,
        )
        .await
        .expect("reconcile colliding cache key");

        let cached: String = sqlx::query_scalar(
            "SELECT translated_text FROM translation_cache WHERE normalized_source = 'same source'",
        )
        .fetch_one(&pool)
        .await
        .expect("read reconciled cache row");
        assert_eq!(cached, "B");

        // In-order stream already ends with "B", so no extra final write is needed.
        let in_order_pool = setup_streaming_cache_test_pool().await;
        let mut in_order_writer =
            StreamingCacheWriter::new(cache_context, "", false, sources);
        in_order_writer
            .cache_completed_chunk_with_pool(
                &TranslationChunk {
                    paragraph_id: "p-1".to_string(),
                    text: "A".to_string(),
                    is_complete: true,
                },
                &in_order_pool,
            )
            .await;
        in_order_writer
            .cache_completed_chunk_with_pool(
                &TranslationChunk {
                    paragraph_id: "p-2".to_string(),
                    text: "B".to_string(),
                    is_complete: true,
                },
                &in_order_pool,
            )
            .await;
        assert!(build_final_cache_pairs(true, &in_order_writer, &completed_pairs).is_empty());
    }

    #[tokio::test]
    async fn streaming_cache_writer_retries_after_cache_failure() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("create sqlite memory pool");
        let cache_context = TranslationCacheContext::new("syosetu", "novel-1", "model-a");
        let mut writer = StreamingCacheWriter::new(
            cache_context,
            "RAW/CANONICAL",
            false,
            [(1, "preprocessed source".to_string())],
        );
        let completed = TranslationChunk {
            paragraph_id: "p-1".to_string(),
            text: "RAW result".to_string(),
            is_complete: true,
        };

        writer
            .cache_completed_chunk_with_pool(&completed, &pool)
            .await;
        sqlx::query(include_str!("../db/migrations/001_initial.sql"))
            .execute(&pool)
            .await
            .expect("apply migration after failed cache write");
        writer
            .cache_completed_chunk_with_pool(&completed, &pool)
            .await;

        let translated = sqlx::query_scalar::<_, String>(
            "SELECT translated_text FROM translation_cache WHERE original_text = 'preprocessed source'",
        )
        .fetch_one(&pool)
        .await
        .expect("read retried cache write");
        assert_eq!(translated, "CANONICAL result");
    }

    #[test]
    fn a_stopped_translation_is_never_reported_as_a_success() {
        let usage = TokenUsage::default();
        // A Stop while the complete result was saved: no failed paragraph, but stopped.
        let stopped = completion_payload(3, 0, &usage, true);
        assert_eq!(stopped["success"], false);
        assert_eq!(stopped["stopped"], true);

        let complete = completion_payload(3, 0, &usage, false);
        assert_eq!(complete["success"], true);
        assert_eq!(complete["stopped"], false);

        let failed = completion_payload(3, 1, &usage, false);
        assert_eq!(failed["success"], false);
        assert_eq!(failed["failed_count"], 1);
    }

    #[test]
    fn full_persistence_mapping_excludes_title_and_optional_subtitle() {
        let with_subtitle = build_translation_writes(
            &["제목", "부제", "본문 1", "본문 2"].map(str::to_string),
            &["title", "subtitle", "body 1", "body 2"].map(str::to_string),
            true,
            None,
            &[],
        );
        assert_eq!(
            with_subtitle,
            (
                TranslationWriteMode::Full { body_length: 2 },
                vec![
                    TranslationWrite::success(0, "본문 1", "body 1"),
                    TranslationWrite::success(1, "본문 2", "body 2"),
                ],
            )
        );

        let without_subtitle = build_translation_writes(
            &["제목", "본문 1"].map(str::to_string),
            &["title", "body 1"].map(str::to_string),
            false,
            None,
            &[],
        );
        assert_eq!(
            without_subtitle,
            (
                TranslationWriteMode::Full { body_length: 1 },
                vec![TranslationWrite::success(0, "본문 1", "body 1")],
            )
        );
    }

    #[test]
    fn retry_persistence_mapping_uses_original_indices_for_body_rows() {
        let mapping = build_translation_writes(
            &["제목", "원래 본문 2", "원래 본문 3"].map(str::to_string),
            &[
                "title translation".to_string(),
                String::new(),
                String::new(),
                "body 2 translation".to_string(),
                String::new(),
            ],
            true,
            Some(&[0, 3, 4]),
            &[],
        );

        assert_eq!(
            mapping,
            (
                TranslationWriteMode::Retry,
                vec![
                    TranslationWrite::success(1, "원래 본문 2", "body 2 translation"),
                    TranslationWrite::failed(2, "원래 본문 3"),
                ],
            )
        );
    }

    /// What a retry sends, and the indices that it reports as failed when the provider
    /// answers everything that was sent.
    fn retry_plan(
        indices: Vec<usize>,
        preprocessed: &[String],
        has_subtitle: bool,
    ) -> (Vec<usize>, Vec<String>, Vec<usize>) {
        let (sent, paragraphs) = retry_requests(indices.clone(), preprocessed);
        let mut translated = vec![String::new(); indices.iter().max().unwrap() + 1];
        for index in &sent {
            translated[*index] = "번역".to_string();
        }
        let translatable: Vec<bool> = preprocessed
            .iter()
            .map(|paragraph| !paragraph.trim().is_empty())
            .collect();
        let originals = vec!["原文".to_string(); indices.len()];
        let reported = unfinished_translation_indices(
            &originals,
            &translated,
            Some(&indices),
            &translatable,
            has_subtitle,
        );
        (sent, paragraphs, reported)
    }

    #[test]
    fn a_retry_does_not_send_a_paragraph_that_the_rules_reduce_to_nothing() {
        // The retried paragraphs after the substitution rules, with their indices in the
        // chapter. A rule that was added since the first run removes the second one.
        let (indices, paragraphs, left_out) = retry_plan(
            vec![4, 9, 7],
            &["本文".to_string(), " ".to_string(), "続き".to_string()],
            false,
        );

        assert_eq!(indices, vec![4, 7]);
        assert_eq!(paragraphs, vec!["本文".to_string(), "続き".to_string()]);
        // It is reported as not translated, so that the reader can retry it again.
        assert_eq!(left_out, vec![9]);
    }

    #[test]
    fn a_retry_reports_every_paragraph_when_the_rules_leave_nothing_to_send() {
        let (indices, paragraphs, left_out) =
            retry_plan(vec![3, 5], &[String::new(), "\u{3000}".to_string()], true);

        assert!(indices.is_empty());
        assert!(paragraphs.is_empty());
        assert_eq!(left_out, vec![3, 5]);
    }

    #[test]
    fn a_retry_without_a_removed_paragraph_reports_none() {
        let (indices, paragraphs, left_out) =
            retry_plan(vec![2, 6], &["本文".to_string(), "続き".to_string()], true);

        assert_eq!(indices, vec![2, 6]);
        assert_eq!(paragraphs, vec!["本文".to_string(), "続き".to_string()]);
        assert!(left_out.is_empty());
    }

    #[test]
    fn a_retry_does_not_report_a_title_or_a_subtitle_that_the_rules_remove() {
        // The first run does not report them either, and they have no body row: a
        // chapter is complete without them.
        let removed = [String::new(), String::new(), "本文".to_string()];

        let (indices, _, left_out) = retry_plan(vec![0, 1, 5], &removed, true);
        assert_eq!(indices, vec![5]);
        assert!(left_out.is_empty());

        // Without a subtitle, index 1 is the first body paragraph.
        let (indices, _, left_out) = retry_plan(vec![0, 1, 5], &removed, false);
        assert_eq!(indices, vec![5]);
        assert_eq!(left_out, vec![1]);
    }

    #[test]
    fn a_paragraph_without_translatable_text_is_mapped_to_its_own_write() {
        let paragraphs = ["제목", "広告", "본문", "실패"].map(str::to_string);
        // `translatable` follows `paragraphs`. Only the second entry has no text left.
        let translatable = [true, false, true, true];
        let full = build_translation_writes(
            &paragraphs,
            &["title", "", "body", ""].map(str::to_string),
            false,
            None,
            &translatable,
        );
        assert_eq!(
            full.1,
            vec![
                TranslationWrite::untranslatable(0, "広告"),
                TranslationWrite::success(1, "본문", "body"),
                TranslationWrite::failed(2, "실패"),
            ]
        );

        // A retry sends a part of the chapter: the flags follow the sent paragraphs,
        // not the indices of the chapter.
        let retry = build_translation_writes(
            &["広告", "실패"].map(str::to_string),
            &vec![String::new(); 4],
            false,
            Some(&[1, 3]),
            &[false, true],
        );
        assert_eq!(
            retry.1,
            vec![
                TranslationWrite::untranslatable(0, "広告"),
                TranslationWrite::failed(2, "실패"),
            ]
        );
    }

    #[test]
    fn retry_transport_errors_are_retryable() {
        for error in [
            "API 요청 실패: 연결이 끊겼습니다",
            "응답 읽기 실패: 본문을 읽을 수 없습니다",
            "스트림 읽기 실패: 스트림이 끊겼습니다",
        ] {
            assert!(is_retryable_provider_error(error));
            assert_eq!(
                retry_delay_for_error(error, 1),
                Some(Duration::from_secs(2))
            );
        }
    }

    #[test]
    fn retry_http_statuses_are_retryable() {
        for error in [
            "API 오류 (408 Request Timeout): 요청 시간 초과",
            "API 오류 (429 Too Many Requests): 요청 제한",
            "API 오류 (500 Internal Server Error): 서버 오류",
            "API 오류 (503 Service Unavailable): 서비스 이용 불가",
            "API 오류 (599): 서버 오류",
        ] {
            assert!(is_retryable_provider_error(error));
            assert_eq!(
                retry_delay_for_error(error, 1),
                Some(Duration::from_secs(2))
            );
        }
    }

    #[test]
    fn retry_terminal_errors_are_not_retryable() {
        for error in [
            "API 오류 (400 Bad Request): 잘못된 요청",
            "API 오류 (401 Unauthorized): 인증 실패",
            "API 오류 (403 Forbidden): 권한 없음",
            "응답 파싱 실패: 잘못된 형식",
            "Gemini 오류: 콘텐츠 필터링",
            "API 요청 구성 실패: 잘못된 URL",
            "부분 스트림 읽기 실패: 이미 일부 문단이 전송되었습니다",
            "응답에서 텍스트를 찾을 수 없습니다.",
        ] {
            assert!(!is_retryable_provider_error(error));
            assert_eq!(retry_delay_for_error(error, 1), None);
        }
    }

    #[test]
    fn retry_schedule_uses_two_and_four_second_delays() {
        let error = "API 요청 실패: 일시적 네트워크 오류";

        assert_eq!(
            retry_delay_for_error(error, 1),
            Some(Duration::from_secs(2))
        );
        assert_eq!(
            retry_delay_for_error(error, 2),
            Some(Duration::from_secs(4))
        );
        assert_eq!(retry_delay_for_error(error, 3), None);
    }

    #[test]
    fn retry_terminal_error_never_receives_delay() {
        assert_eq!(
            retry_delay_for_error("API 오류 (400 Bad Request): 잘못된 요청", 1),
            None
        );
    }

    #[tokio::test]
    async fn retry_executor_retries_transient_failures_then_succeeds() {
        let mut context = ();
        let mut calls = 0;
        let mut outcomes: Vec<Result<Option<&'static str>, String>> = vec![
            Err("API 요청 실패: temporary failure 1".to_string()),
            Err("API 요청 실패: temporary failure 2".to_string()),
            Ok(Some("success")),
        ];
        let mut waits = Vec::new();

        let result = execute_with_retries(
            &mut context,
            |_context| {
                calls += 1;
                let outcome = outcomes.remove(0);
                Box::pin(async move { outcome })
            },
            |delay| {
                waits.push(delay);
                Box::pin(async { true })
            },
            || false,
        )
        .await;

        assert_eq!(result, Ok(Some("success")));
        assert_eq!(calls, 3);
        assert_eq!(waits, vec![Duration::from_secs(2), Duration::from_secs(4)]);
    }

    #[tokio::test]
    async fn retry_executor_terminal_failure_stops_without_waiting() {
        let mut context = ();
        let mut calls = 0;
        let mut outcomes: Vec<Result<Option<&'static str>, String>> =
            vec![Err("terminal failure".to_string())];
        let mut waits = Vec::new();

        let result = execute_with_retries(
            &mut context,
            |_context| {
                calls += 1;
                let outcome = outcomes.remove(0);
                Box::pin(async move { outcome })
            },
            |delay| {
                waits.push(delay);
                Box::pin(async { true })
            },
            || false,
        )
        .await;

        assert_eq!(result, Err("terminal failure".to_string()));
        assert_eq!(calls, 1);
        assert!(waits.is_empty());
    }

    #[tokio::test]
    async fn retry_executor_exhaustion_returns_last_error_verbatim() {
        let mut context = ();
        let mut calls = 0;
        let mut outcomes: Vec<Result<Option<&'static str>, String>> = vec![
            Err("API 요청 실패: temporary failure 1".to_string()),
            Err("API 요청 실패: temporary failure 2".to_string()),
            Err("API 요청 실패: final provider error".to_string()),
        ];
        let mut waits = Vec::new();

        let result = execute_with_retries(
            &mut context,
            |_context| {
                calls += 1;
                let outcome = outcomes.remove(0);
                Box::pin(async move { outcome })
            },
            |delay| {
                waits.push(delay);
                Box::pin(async { true })
            },
            || false,
        )
        .await;

        assert_eq!(
            result,
            Err("API 요청 실패: final provider error".to_string())
        );
        assert_eq!(calls, 3);
        assert_eq!(waits, vec![Duration::from_secs(2), Duration::from_secs(4)]);
    }

    #[tokio::test]
    async fn retry_executor_stop_during_backoff_prevents_next_attempt() {
        let mut context = ();
        let mut calls = 0;
        let mut outcomes: Vec<Result<Option<&'static str>, String>> = vec![
            Err("API 요청 실패: temporary failure".to_string()),
            Ok(Some("should not run")),
        ];
        let mut waits = Vec::new();
        let stop_requested = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
        let stop_for_wait = std::sync::Arc::clone(&stop_requested);
        let stop_for_check = std::sync::Arc::clone(&stop_requested);

        let result = execute_with_retries(
            &mut context,
            |_context| {
                calls += 1;
                let outcome = outcomes.remove(0);
                Box::pin(async move { outcome })
            },
            |delay| {
                waits.push(delay);
                stop_for_wait.store(true, std::sync::atomic::Ordering::SeqCst);
                Box::pin(async { false })
            },
            move || stop_for_check.load(std::sync::atomic::Ordering::SeqCst),
        )
        .await;

        assert_eq!(result, Ok(None));
        assert_eq!(calls, 1);
        assert_eq!(waits, vec![Duration::from_secs(2)]);
        assert!(stop_requested.load(std::sync::atomic::Ordering::SeqCst));
    }

    #[test]
    fn test_compose_note_joins_sections() {
        let note = compose_note("기본 노트", Some("사전"), Some("추가"));
        assert_eq!(note, "기본 노트\n\n사전\n\n추가");
    }

    #[tokio::test]
    async fn run_until_stop_returns_none_when_stop_requested_while_future_pending() {
        let gate = TranslationGate::default();
        let _job = gate.begin(Owner::Desktop).unwrap();
        let controller = gate.clone();
        let stopper = tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(20)).await;
            controller.control(Owner::Desktop, Control::Stop).unwrap();
        });

        let started_at = std::time::Instant::now();
        let result = run_until_stop(&gate, async {
            tokio::time::sleep(Duration::from_secs(5)).await;
            Ok::<_, String>("completed")
        })
        .await
        .expect("stop check should not error");

        stopper.await.expect("stopper task");

        assert_eq!(result, None);
        assert!(started_at.elapsed() < Duration::from_secs(1));
    }

    #[tokio::test]
    async fn run_until_stop_returns_future_result_when_not_stopped() {
        let gate = TranslationGate::default();

        let result = run_until_stop(&gate, async { Ok::<_, String>("completed") })
            .await
            .expect("future should complete");

        assert_eq!(result, Some("completed"));
    }

    #[test]
    fn test_parse_character_dictionary_candidates_accepts_object() {
        let parsed = parse_character_dictionary_candidates(
            r#"{"entries":[{"source_text":"周","reading":"あまね","target_name":"아마네","note":"주인공"}]}"#,
        )
        .unwrap();

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].source_text, "周");
        assert_eq!(parsed[0].target_name, "아마네");
    }

    #[test]
    fn test_parse_character_dictionary_candidates_filters_entries_without_reading() {
        let parsed = parse_character_dictionary_candidates(
            r#"{"entries":[{"source_text":"生徒会","reading":"","target_name":"학생회","note":"조직"},{"source_text":"周","reading":"あまね","target_name":"아마네","note":"주인공"}]}"#,
        )
        .unwrap();

        assert_eq!(parsed.len(), 1);
        assert_eq!(parsed[0].source_text, "周");
        assert_eq!(parsed[0].reading.as_deref(), Some("あまね"));
    }

    #[test]
    fn test_build_character_dictionary_extraction_prompt_requires_explicit_reading() {
        let prompt = build_character_dictionary_extraction_prompt(
            "kakuyomu",
            "novel-1",
            2,
            "제목",
            None,
            &[String::from("鳳黎院（ほうれいいん）学園")],
            &[String::from("호레이인 학원")],
        )
        .unwrap();

        assert!(prompt
            .contains("원문 표기 바로 옆에 후리가나/루비/요미가나가 명시된 항목만 추출합니다."));
        assert!(
            prompt.contains("일반 명사, 직책명, 수식어, 기술명, 종족명, 일시적 표현은 제외합니다.")
        );
    }

    #[test]
    fn build_translator_settings_reads_existing_settings_shape() {
        let settings = vec![
            Setting {
                key: "llm_providers".into(),
                value: r#"[{"id":"provider-1","type":"custom","apiKey":"sk-test","baseUrl":"https://example.com/v1"}]"#.into(),
            },
            Setting {
                key: "llm_models".into(),
                value: r#"[{"id":"model-1","name":"model-1","providerId":"provider-1","modelId":"gemma"}]"#.into(),
            },
            Setting {
                key: "active_model_id".into(),
                value: "model-1".into(),
            },
        ];

        let translator_settings =
            build_translator_settings_from_records(&settings).expect("build settings");

        assert_eq!(translator_settings.provider_type, "custom");
        assert_eq!(translator_settings.model.as_deref(), Some("gemma"));
        assert_eq!(
            translator_settings.base_url.as_deref(),
            Some("https://example.com/v1")
        );
    }

    #[test]
    fn build_translator_settings_rejects_missing_active_model() {
        let error = build_translator_settings_from_records(&[]).expect_err("missing active model");
        assert!(error.contains("모델"));
    }

    #[test]
    fn build_translator_settings_rejects_missing_provider_for_active_model() {
        let settings = vec![
            Setting {
                key: "llm_providers".into(),
                value: r#"[{"id":"provider-1","type":"custom","apiKey":"sk-test","baseUrl":"https://example.com/v1"}]"#.into(),
            },
            Setting {
                key: "llm_models".into(),
                value: r#"[{"id":"model-1","name":"model-1","providerId":"missing-provider","modelId":"gemma"}]"#.into(),
            },
            Setting {
                key: "active_model_id".into(),
                value: "model-1".into(),
            },
        ];

        let error =
            build_translator_settings_from_records(&settings).expect_err("missing provider");
        assert!(error.contains("프로바이더"));
    }

    #[test]
    fn build_translator_settings_rejects_malformed_provider_json() {
        let settings = vec![
            Setting {
                key: "llm_providers".into(),
                value: "not-json".into(),
            },
            Setting {
                key: "llm_models".into(),
                value: r#"[{"id":"model-1","name":"model-1","providerId":"provider-1","modelId":"gemma"}]"#.into(),
            },
            Setting {
                key: "active_model_id".into(),
                value: "model-1".into(),
            },
        ];

        let error =
            build_translator_settings_from_records(&settings).expect_err("malformed providers");
        assert!(error.contains("llm_providers"));
    }

    #[tokio::test]
    async fn dictionary_parse_error_never_previews_an_echoed_key() {
        use crate::services::api_logger::{get_api_log_detail_with_pool, get_api_logs_with_pool};
        use crate::services::mock_http::{
            json_escaped, json_reveals, mixed_json_escaped, reveals, serve_once,
        };
        const FAKE_KEY: &str = "AIzaFakeDictionaryKey-153";
        let pool = crate::db::shared_test_pool().await;

        let wrap = |text: String| {
            serde_json::json!({
                "candidates": [{ "content": { "parts": [{ "text": text }] } }]
            })
            .to_string()
        };
        let bodies = [
            wrap(format!("not json {FAKE_KEY}")),
            // Serializing a literal `A` escape doubles its backslash.
            wrap(format!("not json {}", json_escaped(FAKE_KEY))),
            wrap(format!("{}{FAKE_KEY}", "x".repeat(190))),
            format!(
                r#"{{"candidates":[{{"content":{{"parts":[{{"text":"not json {}"}}]}}}}]}}"#,
                mixed_json_escaped(FAKE_KEY)
            ),
        ];
        for (index, body) in bodies.iter().enumerate() {
            let model = format!("issue153-dictionary-{index}");
            let (base_url, _request) = serve_once(200, "application/json", body).await;
            let mut service = TranslatorService {
                client: ApiClient::Gemini(GeminiClient::with_base_url(
                    vec![FAKE_KEY.to_string()],
                    &model,
                    base_url,
                )),
                provider_identity: String::new(),
                system_prompt: String::new(),
                translation_note: String::new(),
                substitutions: String::new(),
                substitution: SubstitutionService::from_config(""),
                use_streaming: false,
                _work: WorkLease::none(),
            };

            let error = service
                .extract_character_dictionary_candidates(
                    "syosetu",
                    "n1234",
                    1,
                    "제목",
                    None,
                    &["周は笑った。".to_string()],
                    &["아마네는 웃었다.".to_string()],
                )
                .await
                .expect_err("unparseable dictionary response");

            assert!(!reveals(&error, FAKE_KEY), "error reveals the key: {error}");
            assert!(
                !error.contains(&FAKE_KEY[..8]),
                "error holds part of the key: {error}"
            );
            assert!(
                error.contains("고유명사 후보 추출 응답을 파싱하지 못했습니다"),
                "error lost its meaning: {error}"
            );

            let mut stored = None;
            for _ in 0..200 {
                let logs = get_api_logs_with_pool(pool, "all", 1_000, 0)
                    .await
                    .expect("list api logs");
                if let Some(log) = logs.iter().find(|log| log.model.as_deref() == Some(&model)) {
                    stored = Some(
                        get_api_log_detail_with_pool(pool, &log.id)
                            .await
                            .expect("api log detail"),
                    );
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            let stored = stored.unwrap_or_else(|| panic!("no api log stored for {model}"));
            let response = stored.response_body.expect("stored response body");
            serde_json::from_str::<serde_json::Value>(&response)
                .unwrap_or_else(|e| panic!("stored response is not JSON ({e}): {response}"));
            assert!(
                !json_reveals(&response, FAKE_KEY),
                "stored response {index} reveals the key: {response}"
            );
            assert!(
                response.contains("not json") || response.contains("xxxx"),
                "stored response lost its content: {response}"
            );
        }
    }

    mod retry_stream_contract {
        use super::*;
        use crate::services::mock_http::serve_once;
        use std::sync::{Arc, Mutex};
        use tauri::Listener;

        const SITE: &str = "syosetu";

        fn gemini_response(text: &str) -> String {
            serde_json::json!({
                "candidates": [{ "content": { "parts": [{ "text": text }] } }]
            })
            .to_string()
        }

        fn sse(text: &str) -> String {
            format!("data: {}\r\n\r\n", gemini_response(text))
        }

        fn streaming_service(base_url: String, substitutions: &str) -> TranslatorService {
            TranslatorService {
                client: ApiClient::Gemini(GeminiClient::with_base_url(
                    vec!["AIzaFakeRetryKey-156".to_string()],
                    "issue156-model",
                    base_url,
                )),
                provider_identity: "gemini".to_string(),
                system_prompt: String::new(),
                translation_note: String::new(),
                substitutions: substitutions.to_string(),
                substitution: SubstitutionService::from_config(substitutions),
                use_streaming: true,
                _work: WorkLease::none(),
            }
        }

        fn capture(
            app: &tauri::App<tauri::test::MockRuntime>,
            event: &str,
        ) -> Arc<Mutex<Vec<serde_json::Value>>> {
            let seen = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&seen);
            app.listen_any(event, move |event| {
                sink.lock()
                    .unwrap()
                    .push(serde_json::from_str(event.payload()).expect("event payload"));
            });
            seen
        }

        /// Last text the UI received for each paragraph id, in arrival order.
        fn displayed(chunks: &Arc<Mutex<Vec<serde_json::Value>>>) -> Vec<(String, String)> {
            let mut shown: Vec<(String, String)> = Vec::new();
            for chunk in chunks.lock().unwrap().iter() {
                let id = chunk["paragraph_id"].as_str().unwrap().to_string();
                let text = chunk["text"].as_str().unwrap().to_string();
                match shown.iter_mut().find(|(seen, _)| *seen == id) {
                    Some(entry) => entry.1 = text,
                    None => shown.push((id, text)),
                }
            }
            shown
        }

        fn full_request<'a>(
            novel_id: &'a str,
            paragraphs: &'a [String],
        ) -> StreamingTranslationRequest<'a> {
            StreamingTranslationRequest {
                site: SITE,
                novel_id,
                paragraphs,
                has_subtitle: false,
                note: None,
                original_indices: None,
                chapter_number: None,
                content_hash: None,
                canonical_result_length: None,
            }
        }

        #[tokio::test]
        async fn streaming_result_preserves_slots_and_reports_a_partial_response() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;
            let response = sse(r#"<p id="title">제목</p></main>"#);
            let (base_url, _request) = serve_once(200, "text/event-stream", &response).await;
            let mut service = streaming_service(base_url, "");
            let app = tauri::test::mock_app();
            let paragraphs = ["原題", "", "原文"].map(str::to_string);

            let result = service
                .translate_paragraphs_streaming(
                    full_request("issue162-partial", &paragraphs),
                    app.handle(),
                    &gate,
                )
                .await
                .expect("partial command result");

            assert_eq!(
                serde_json::to_value(result).unwrap(),
                serde_json::json!({ "translated": ["제목", "", ""], "success": false })
            );
        }

        #[tokio::test]
        async fn source_erased_by_substitution_remains_unfinished_with_or_without_cached_title() {
            use crate::commands::series::get_completed_chapters;

            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            let novel_id = "issue162-erased";
            insert_chapter(novel_id, &["原文"]).await;
            let response = sse(r#"<p id="title">제목</p></main>"#);
            let (base_url, _request) = serve_once(200, "text/event-stream", &response).await;
            let mut service = streaming_service(base_url, "^原文$/");
            let app = tauri::test::mock_app();
            let cache = capture(&app, "debug-cache");
            let failed = capture(&app, "translation-failed-paragraphs");
            let complete = capture(&app, "translation-complete");
            let paragraphs = ["原題", "原文"].map(str::to_string);

            for cached_title in [false, true] {
                // A failed write keeps an earlier translation of the same source. Its presence
                // must not let this attempt mark the chapter complete.
                persist_streaming_results(StreamingPersistenceContext {
                    site: SITE,
                    novel_id,
                    chapter_number: Some(2),
                    content_hash: Some("hash-issue156"),
                    paragraphs: &paragraphs,
                    results: &["제목".into(), "이전 번역".into()],
                    has_subtitle: false,
                    original_indices: None,
                    translatable: &[],
                    model_used: "previous-model",
                    completion: TranslationCompletion::MarkIfComplete,
                })
                .await
                .expect("persist a prior complete chapter");
                assert_eq!(
                    get_completed_chapters(SITE.into(), novel_id.into())
                        .await
                        .unwrap(),
                    [2]
                );
                let request = StreamingTranslationRequest {
                    chapter_number: Some(2),
                    content_hash: Some("hash-issue156"),
                    canonical_result_length: Some(paragraphs.len()),
                    ..full_request(novel_id, &paragraphs)
                };
                let result = service
                    .translate_paragraphs_streaming(request, app.handle(), &gate)
                    .await
                    .expect("only the title is translated");

                assert_eq!(cache.lock().unwrap()[0]["cache_hit"], cached_title);
                cache.lock().unwrap().clear();
                assert_eq!(result.translated, ["제목", ""]);
                assert!(!result.success);
                assert_eq!(
                    failed.lock().unwrap().pop().unwrap(),
                    serde_json::json!({ "failed_indices": [1], "total": 2 })
                );
                let event = complete.lock().unwrap().pop().unwrap();
                assert_eq!(event["success"], false);
                assert_eq!(event["failed_count"], 1);
                assert!(get_completed_chapters(SITE.into(), novel_id.into())
                    .await
                    .unwrap()
                    .is_empty());
            }

            let spacers = ["原題", "", "  "].map(str::to_string);
            let result = service
                .translate_paragraphs_streaming(
                    full_request(novel_id, &spacers),
                    app.handle(),
                    &gate,
                )
                .await
                .expect("blank spacers need no translation");
            assert!(result.success);
            assert_eq!(result.translated, ["제목", "", ""]);
            assert!(failed.lock().unwrap().is_empty());
        }

        #[tokio::test]
        async fn retry_rejects_provider_text_for_a_source_erased_by_substitution() {
            use crate::commands::series::get_completed_chapters;

            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            let novel_id = "issue162-erased-retry";
            insert_chapter(novel_id, &["原文", "続き"]).await;
            let paragraphs = ["原題", "原文", "続き"].map(str::to_string);
            persist_streaming_results(StreamingPersistenceContext {
                site: SITE,
                novel_id,
                chapter_number: Some(2),
                content_hash: Some("hash-issue156"),
                paragraphs: &paragraphs,
                results: &["제목".into(), "이전 번역".into(), "뒤".into()],
                has_subtitle: false,
                original_indices: None,
                translatable: &[],
                model_used: "previous-model",
                completion: TranslationCompletion::MarkIfComplete,
            })
            .await
            .unwrap();

            let response = sse(r#"<p id="p-1">임의 응답</p><p id="p-2">계속</p></main>"#);
            for indices in [vec![1, 2], vec![1]] {
                let (base, request) = serve_once(200, "text/event-stream", &response).await;
                let mut service = streaming_service(base, "^原文$/");
                let app = tauri::test::mock_app();
                let chunks = capture(&app, "translation-chunk");
                let failed = capture(&app, "translation-failed-paragraphs");
                let retry = StreamingTranslationRequest {
                    chapter_number: Some(2),
                    content_hash: Some("hash-issue156"),
                    canonical_result_length: Some(paragraphs.len()),
                    original_indices: Some(indices.clone()),
                    ..full_request(novel_id, &paragraphs[1..=indices.len()])
                };
                let result = service
                    .translate_paragraphs_streaming(retry, app.handle(), &gate)
                    .await
                    .unwrap();
                assert!(!result.success);
                assert!(result.translated[1].is_empty());
                assert_eq!(
                    failed.lock().unwrap()[0]["failed_indices"],
                    serde_json::json!([1])
                );
                if indices.len() == 2 {
                    assert_eq!(ids(&chunks), ["p-2"]);
                    assert_eq!(result.translated[2], "계속");
                } else {
                    assert!(ids(&chunks).is_empty());
                    assert!(!request.is_finished());
                    request.abort();
                }
                // The rules leave no text of this paragraph, so its earlier translation is
                // removed: a later retry of the rest must not count it as translated.
                assert_eq!(stored_translation(novel_id, 0).await, None);
                assert_eq!(
                    stored_translation(novel_id, 1).await.as_deref(),
                    Some("계속")
                );
                assert!(get_completed_chapters(SITE.into(), novel_id.into())
                    .await
                    .unwrap()
                    .is_empty());
            }
        }

        #[tokio::test]
        async fn streaming_result_reports_a_stop_before_uncached_work() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;
            let mut service =
                streaming_service(crate::services::mock_http::refused_base_url().await, "");
            let app = tauri::test::mock_app();
            let complete = capture(&app, "translation-complete");
            let paragraphs = ["原題", "原文"].map(str::to_string);
            gate.control(Owner::Desktop, Control::Stop).unwrap();
            let result = service
                .translate_paragraphs_streaming(
                    full_request("issue162-stopped", &paragraphs),
                    app.handle(),
                    &gate,
                )
                .await;

            let result = result.expect("stopped command result");
            assert!(!result.success);
            assert_eq!(result.translated, ["", ""]);
            assert_eq!(complete.lock().unwrap()[0]["stopped"], true);
        }

        #[tokio::test]
        async fn streaming_result_marks_a_full_cache_hit_successful_unless_stopped() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;
            let novel_id = "issue162-cached";
            let mut service =
                streaming_service(crate::services::mock_http::refused_base_url().await, "");
            let (_, context) = service
                .build_prompt_and_context(SITE, novel_id, None, false)
                .await
                .unwrap();
            let paragraphs = ["原題", "原文"].map(str::to_string);
            cache_translations(
                &context,
                &[
                    (paragraphs[0].clone(), "제목".to_string()),
                    (paragraphs[1].clone(), "본문".to_string()),
                ],
            )
            .await
            .expect("seed both cache entries");
            let app = tauri::test::mock_app();
            let complete = capture(&app, "translation-complete");

            for stopped in [false, true] {
                if stopped {
                    gate.control(Owner::Desktop, Control::Stop).unwrap();
                }
                let result = service
                    .translate_paragraphs_streaming(
                        full_request(novel_id, &paragraphs),
                        app.handle(),
                        &gate,
                    )
                    .await;

                let result = result.expect("cached command result");
                assert_eq!(result.translated, ["제목", "본문"]);
                assert_eq!(result.success, !stopped);
                let event = complete.lock().unwrap().pop().expect("completion event");
                assert_eq!(event["stopped"], stopped);
                assert_eq!(event["success"], result.success);
            }
        }

        #[tokio::test]
        async fn retry_chunks_carry_only_usable_processed_text_when_persistence_rejects() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;
            let novel_id = "issue156-erased";
            let response = sse(
                "<p id=\"title\">제목 번역</p>\n<p id=\"p-2\">번역2</p>\n<p id=\"p-4\">번역4</p>\n</main>",
            );
            let (base_url, _request) = serve_once(200, "text/event-stream", &response).await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let failed = capture(&app, "translation-failed-paragraphs");
            let mut service = streaming_service(base_url, "^번역2$/");
            let sources = [
                "原題".to_string(),
                "原文二".to_string(),
                "原文四".to_string(),
            ];

            let result = service
                .translate_paragraphs_streaming(
                    StreamingTranslationRequest {
                        site: SITE,
                        novel_id,
                        paragraphs: &sources,
                        has_subtitle: false,
                        note: None,
                        original_indices: Some(vec![0, 2, 4]),
                        // No chapter row exists, so the final persistence step rejects the command.
                        chapter_number: Some(2),
                        content_hash: Some("hash-issue156"),
                        canonical_result_length: Some(5),
                    },
                    app.handle(),
                    &gate,
                )
                .await;

            assert_eq!(result.unwrap_err(), "저장할 챕터를 찾을 수 없습니다.");
            assert_eq!(
                displayed(&chunks),
                vec![
                    ("title".to_string(), "제목 번역".to_string()),
                    ("p-4".to_string(), "번역4".to_string()),
                ]
            );
            assert_eq!(
                failed.lock().unwrap().clone(),
                vec![serde_json::json!({ "failed_indices": [2], "total": 3 })]
            );
            let (_, cache_context) = service
                .build_prompt_and_context(SITE, novel_id, None, false)
                .await
                .unwrap();
            let cached = get_cached_translations(&cache_context, &sources)
                .await
                .expect("read cache");
            assert_eq!(
                cached,
                vec![
                    Some("제목 번역".to_string()),
                    None,
                    Some("번역4".to_string())
                ]
            );
        }

        #[tokio::test]
        async fn unterminated_final_paragraph_keeps_its_original_retry_index_with_a_subtitle() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;
            let response = sse(
                "<p id=\"subtitle\">부제 번역</p>\n<p id=\"p-2\">번역2</p>\n<p id=\"p-4\">번역4",
            );
            let (base_url, _request) = serve_once(200, "text/event-stream", &response).await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let failed = capture(&app, "translation-failed-paragraphs");
            let complete = capture(&app, "translation-complete");
            let mut service = streaming_service(base_url, "");
            let sources = [
                "副題".to_string(),
                "原文二".to_string(),
                "原文四".to_string(),
            ];

            let results = service
                .translate_paragraphs_streaming(
                    StreamingTranslationRequest {
                        site: SITE,
                        novel_id: "issue156-unterminated",
                        paragraphs: &sources,
                        has_subtitle: true,
                        note: None,
                        original_indices: Some(vec![1, 3, 5]),
                        chapter_number: None,
                        content_hash: None,
                        canonical_result_length: Some(6),
                    },
                    app.handle(),
                    &gate,
                )
                .await
                .expect("clean end of stream");

            assert!(!results.success);
            assert_eq!(results.translated[5], "");
            assert_eq!(
                failed.lock().unwrap().as_slice(),
                &[serde_json::json!({ "failed_indices": [5], "total": 3 })]
            );
            assert_eq!(complete.lock().unwrap()[0]["success"], false);
            assert_eq!(
                displayed(&chunks),
                vec![
                    ("subtitle".to_string(), "부제 번역".to_string()),
                    ("p-2".to_string(), "번역2".to_string()),
                ]
            );
        }

        const CACHE_FAIL_MARK: &str = "#cache-fail";

        /// Makes every cache write of a source ending in CACHE_FAIL_MARK fail; other rows are unaffected.
        async fn install_cache_failure() {
            sqlx::query(
                "CREATE TRIGGER IF NOT EXISTS issue156_reject_marked_cache
                 BEFORE INSERT ON translation_cache
                 WHEN NEW.original_text LIKE '%#cache-fail'
                 BEGIN SELECT RAISE(ABORT, 'injected cache failure'); END",
            )
            .execute(crate::db::shared_test_pool().await)
            .await
            .expect("install cache failure trigger");
        }

        /// Stores chapter 2 so that persistence accepts body writes of `body`.
        async fn insert_chapter(novel_id: &str, body: &[&str]) {
            let pool = crate::db::shared_test_pool().await;
            let novel_row =
                sqlx::query("INSERT INTO novels (site, novel_id, title) VALUES (?, ?, 'Work')")
                    .bind(SITE)
                    .bind(novel_id)
                    .execute(pool)
                    .await
                    .expect("insert novel")
                    .last_insert_rowid();
            let html: String = body.iter().map(|text| format!("<p>{text}</p>")).collect();
            sqlx::query(
                "INSERT INTO chapters (novel_id, chapter_number, chapter_url, original_content, content_hash)
                 VALUES (?, 2, 'https://example.com/2', ?, 'hash-issue156')",
            )
            .bind(novel_row)
            .bind(html)
            .execute(pool)
            .await
            .expect("insert chapter");
        }

        async fn stored_translation(novel_id: &str, body_index: i64) -> Option<String> {
            sqlx::query_scalar(
                "SELECT translations.translated_text FROM translations
                 JOIN chapters ON chapters.id = translations.chapter_id
                 JOIN novels ON novels.id = chapters.novel_id
                 WHERE novels.novel_id = ? AND translations.paragraph_index = ?",
            )
            .bind(novel_id)
            .bind(body_index)
            .fetch_optional(crate::db::shared_test_pool().await)
            .await
            .expect("read translation")
        }

        fn gemini_service(base_url: String, substitutions: &str) -> TranslatorService {
            streaming_service(base_url, substitutions)
        }

        fn openai_service(base_url: String, substitutions: &str) -> TranslatorService {
            TranslatorService {
                client: ApiClient::OpenAICompatible(OpenAICompatibleClient::new_with_base_url(
                    "sk-fake-issue156".to_string(),
                    Some("issue156-openai".to_string()),
                    Some(base_url),
                    "Custom".to_string(),
                    "custom".to_string(),
                )),
                ..streaming_service(String::new(), substitutions)
            }
        }

        async fn openai_response(text: &str, streaming: bool) -> TranslatorService {
            let (content_type, body) = if streaming {
                let delta = serde_json::json!({ "choices": [{ "delta": { "content": text } }] });
                (
                    "text/event-stream",
                    format!("data: {delta}\r\n\r\ndata: [DONE]\r\n\r\n"),
                )
            } else {
                let body = serde_json::json!({ "choices": [{ "message": { "content": text } }] });
                ("application/json", body.to_string())
            };
            let (base_url, _request) = serve_once(200, content_type, &body).await;
            TranslatorService {
                use_streaming: streaming,
                ..openai_service(base_url, "^$/대체\n^번역됨$/이중 치환\n^완료$/번역됨")
            }
        }

        #[tokio::test]
        async fn unfinished_tail_stays_out_of_display_cache_and_chapter_completion() {
            use crate::commands::series::get_completed_chapters;

            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            for (streaming, novel_id) in [(true, "issue161-sse"), (false, "issue161-json")] {
                insert_chapter(novel_id, &["原文一", "原文二"]).await;
                let sources = ["原題", "原文一", "原文二"].map(str::to_string);
                let request = || StreamingTranslationRequest {
                    site: SITE,
                    novel_id,
                    paragraphs: &sources,
                    has_subtitle: false,
                    note: None,
                    original_indices: None,
                    chapter_number: Some(2),
                    content_hash: Some("hash-issue156"),
                    canonical_result_length: Some(sources.len()),
                };
                let app = tauri::test::mock_app();
                let chunks = capture(&app, "translation-chunk");
                let failed = capture(&app, "translation-failed-paragraphs");
                let complete = capture(&app, "translation-complete");
                let mut service = openai_response(
                    r#"<p id="title">제목<p id="p-1">완료</p><p id="p-2">미완성</ma"#,
                    streaming,
                )
                .await;
                let result = service
                    .translate_paragraphs_streaming(request(), app.handle(), &gate)
                    .await
                    .expect("provider ended normally");

                assert!(!result.success);
                assert_eq!(result.translated, ["제목", "번역됨", ""]);
                assert_eq!(ids(&chunks), ["title", "p-1"]);
                assert_eq!(displayed(&chunks)[1].1, "번역됨");
                assert_eq!(
                    failed.lock().unwrap().as_slice(),
                    &[serde_json::json!({ "failed_indices": [2], "total": 3 })]
                );
                assert_eq!(complete.lock().unwrap()[0]["success"], false);
                assert_eq!(complete.lock().unwrap()[0]["failed_count"], 1);
                let (_, context) = service
                    .build_prompt_and_context(SITE, novel_id, None, false)
                    .await
                    .unwrap();
                assert_eq!(
                    get_cached_translations(&context, &sources).await.unwrap(),
                    [Some("제목".to_string()), Some("번역됨".to_string()), None]
                );
                assert_eq!(
                    stored_translation(novel_id, 0).await.as_deref(),
                    Some("번역됨")
                );
                assert_eq!(stored_translation(novel_id, 1).await, None);
                assert!(get_completed_chapters(SITE.into(), novel_id.into())
                    .await
                    .unwrap()
                    .is_empty());

                // A later request can reuse the two completed cache entries verbatim.
                let mut service = openai_response(r#"<p id="p-2">마지막</main>"#, streaming).await;
                let result = service
                    .translate_paragraphs_streaming(request(), app.handle(), &gate)
                    .await
                    .expect("complete the remaining paragraph");
                assert!(result.success);
                assert_eq!(result.translated, ["제목", "번역됨", "마지막"]);
                assert_eq!(ids(&chunks), ["title", "p-1", "title", "p-1", "p-2"]);
                assert_eq!(failed.lock().unwrap().len(), 1);
                assert_eq!(complete.lock().unwrap()[1]["success"], true);
                assert_eq!(
                    stored_translation(novel_id, 1).await.as_deref(),
                    Some("마지막")
                );
                assert_eq!(
                    get_completed_chapters(SITE.into(), novel_id.into())
                        .await
                        .unwrap(),
                    [2]
                );
            }
        }

        #[tokio::test]
        async fn mixed_quotes_leave_an_empty_slot_out_of_the_stream_and_cache() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            let novel_id = "issue161-mixed-quotes";
            insert_chapter(novel_id, &["原文一", "原文二"]).await;
            let sources = ["原題", "原文一", "原文二"].map(str::to_string);
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let failed = capture(&app, "translation-failed-paragraphs");
            let complete = capture(&app, "translation-complete");
            let mut service = openai_response(
                r#"<p id="title">제목</p><p id="p-1"><p id='p-2'>둘</p><p id="p-2">둘</p>"#,
                true,
            )
            .await;
            service
                .translate_paragraphs_streaming(
                    StreamingTranslationRequest {
                        site: SITE,
                        novel_id,
                        paragraphs: &sources,
                        has_subtitle: false,
                        note: None,
                        original_indices: None,
                        chapter_number: Some(2),
                        content_hash: Some("hash-issue156"),
                        canonical_result_length: Some(sources.len()),
                    },
                    app.handle(),
                    &gate,
                )
                .await
                .unwrap();
            assert_eq!(ids(&chunks), ["title", "p-2"]);
            assert_eq!(
                failed.lock().unwrap()[0]["failed_indices"],
                serde_json::json!([1])
            );
            assert_eq!(complete.lock().unwrap()[0]["success"], false);
            let (_, context) = service
                .build_prompt_and_context(SITE, novel_id, None, false)
                .await
                .unwrap();
            assert_eq!(
                get_cached_translations(&context, &sources).await.unwrap(),
                [Some("제목".to_string()), None, Some("둘".to_string())]
            );
            assert_eq!(stored_translation(novel_id, 0).await, None);
            assert_eq!(stored_translation(novel_id, 1).await.as_deref(), Some("둘"));
        }

        #[tokio::test]
        async fn direct_translation_keeps_missing_and_unfinished_slots_out_of_the_cache() {
            crate::db::shared_test_pool().await;
            let novel_id = "issue161-direct";
            let sources = ["原題", "原文一", "原文二", "原文三"].map(str::to_string);
            let mut service = openai_response(
                r#"<p id="title">제목</p><p id="p-2"></p><p id="p-02">완료</p><p id="p-2">중복</p><p id="p-3">미완성"#,
                false,
            )
            .await;
            let result = service
                .translate_paragraphs(SITE, novel_id, &sources, false, None)
                .await
                .expect("only the requested complete paragraphs");
            assert_eq!(result, ["제목", "", "번역됨", ""]);
            let (_, context) = service
                .build_prompt_and_context(SITE, novel_id, None, false)
                .await
                .unwrap();
            assert_eq!(
                get_cached_translations(&context, &sources).await.unwrap(),
                [
                    Some("제목".to_string()),
                    None,
                    Some("번역됨".to_string()),
                    None
                ]
            );
        }

        /// Retry request for indices 0, 2, 4 of a chapter without a subtitle.
        async fn run_retry(
            service: &mut TranslatorService,
            app: &tauri::App<tauri::test::MockRuntime>,
            gate: &TranslationGate,
            novel_id: &str,
            sources: &[String],
            chapter_number: Option<u32>,
        ) -> Result<Vec<String>, String> {
            run_indexed(
                service,
                app,
                gate,
                novel_id,
                sources,
                &[0, 2, 4],
                chapter_number,
            )
            .await
        }

        /// Retry request for `indices` of a five-item chapter without a subtitle.
        async fn run_indexed(
            service: &mut TranslatorService,
            app: &tauri::App<tauri::test::MockRuntime>,
            gate: &TranslationGate,
            novel_id: &str,
            sources: &[String],
            indices: &[usize],
            chapter_number: Option<u32>,
        ) -> Result<Vec<String>, String> {
            service
                .translate_paragraphs_streaming(
                    StreamingTranslationRequest {
                        site: SITE,
                        novel_id,
                        paragraphs: sources,
                        has_subtitle: false,
                        note: None,
                        original_indices: Some(indices.to_vec()),
                        chapter_number,
                        content_hash: chapter_number.map(|_| "hash-issue156"),
                        canonical_result_length: Some(5),
                    },
                    app.handle(),
                    gate,
                )
                .await
                .map(|result| result.translated)
        }

        fn ids(events: &Arc<Mutex<Vec<serde_json::Value>>>) -> Vec<String> {
            events
                .lock()
                .unwrap()
                .iter()
                .map(|chunk| chunk["paragraph_id"].as_str().unwrap().to_string())
                .collect()
        }

        fn sources(last: &str) -> Vec<String> {
            vec!["原題".to_string(), "原文二".to_string(), last.to_string()]
        }

        const COMPLETE_RETRY: &str =
            "<p id=\"title\">제목 번역</p>\n<p id=\"p-2\">번역2</p>\n<p id=\"p-4\">번역4</p>";

        #[tokio::test]
        async fn final_only_paragraph_is_not_acknowledged_when_both_writes_fail() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;
            install_cache_failure().await;
            let (base_url, _request) =
                serve_once(200, "text/event-stream", &sse(COMPLETE_RETRY)).await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let mut service = gemini_service(base_url, "");
            let sources = sources(&format!("原文四{CACHE_FAIL_MARK}"));

            // No chapter row: persistence rejects after the final cache write failed.
            let result = run_retry(
                &mut service,
                &app,
                &gate,
                "issue156-both-fail",
                &sources,
                Some(2),
            )
            .await;

            assert_eq!(result, Err("저장할 챕터를 찾을 수 없습니다.".to_string()));
            assert_eq!(ids(&chunks), vec!["title", "p-2"]);
        }

        #[tokio::test]
        async fn final_only_paragraph_is_acknowledged_once_after_its_cache_write() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;
            let (base_url, _request) =
                serve_once(200, "application/json", &gemini_response(COMPLETE_RETRY)).await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let mut service = TranslatorService {
                use_streaming: false,
                ..gemini_service(base_url, "")
            };

            let result = run_retry(
                &mut service,
                &app,
                &gate,
                "issue156-cache-only",
                &sources("原文四"),
                Some(2),
            )
            .await;

            assert_eq!(result, Err("저장할 챕터를 찾을 수 없습니다.".to_string()));
            assert_eq!(ids(&chunks), vec!["title", "p-2", "p-4"]);
            assert_eq!(
                displayed(&chunks)[2],
                ("p-4".to_string(), "번역4".to_string())
            );
        }

        #[tokio::test]
        async fn final_only_paragraph_is_acknowledged_after_persistence_when_its_cache_write_fails()
        {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            install_cache_failure().await;
            let novel_id = "issue156-persist-only";
            let last = format!("原文四{CACHE_FAIL_MARK}");
            insert_chapter(novel_id, &["原文一", "原文二", "原文三", &last]).await;
            let (base_url, _request) =
                serve_once(200, "text/event-stream", &sse(COMPLETE_RETRY)).await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let complete = capture(&app, "translation-complete");
            let mut service = gemini_service(base_url, "");

            let results = run_retry(
                &mut service,
                &app,
                &gate,
                novel_id,
                &sources(&last),
                Some(2),
            )
            .await
            .expect("persistence succeeds");

            assert_eq!(results[4], "번역4");
            assert_eq!(
                stored_translation(novel_id, 3).await.as_deref(),
                Some("번역4")
            );
            assert_eq!(ids(&chunks), vec!["title", "p-2", "p-4"]);
            assert_eq!(complete.lock().unwrap()[0]["success"], true);
        }

        #[tokio::test]
        async fn whitespace_only_processed_text_is_a_failure_and_never_emitted() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;
            let (base_url, _request) = serve_once(
                200,
                "text/event-stream",
                &sse("<p id=\"title\">제목 번역</p>\n<p id=\"p-2\">번역2</p>\n<p id=\"p-4\">번역4</p>\n</main>"),
            )
            .await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let failed = capture(&app, "translation-failed-paragraphs");
            let complete = capture(&app, "translation-complete");
            let mut service = gemini_service(base_url, "^번역2$/ ");

            let results = run_retry(
                &mut service,
                &app,
                &gate,
                "issue156-whitespace",
                &sources("原文四"),
                None,
            )
            .await
            .expect("command result");

            assert_eq!(results[2], "");
            assert_eq!(ids(&chunks), vec!["title", "p-4"]);
            assert_eq!(
                failed.lock().unwrap().clone(),
                vec![serde_json::json!({ "failed_indices": [2], "total": 3 })]
            );
            assert_eq!(complete.lock().unwrap()[0]["success"], false);
        }

        #[tokio::test]
        async fn openai_compatible_stream_follows_the_same_chunk_contract() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;
            let delta = |text: &str| {
                format!(
                    "data: {}\r\n\r\n",
                    serde_json::json!({ "choices": [{ "delta": { "content": text } }] })
                )
            };
            let body = format!(
                "{}{}{}data: [DONE]\r\n\r\n",
                delta("<p id=\"title\">제목 번역</p>\n"),
                delta("<p id=\"p-2\">번역2</p>\n"),
                delta("<p id=\"p-4\">번역4</p>"),
            );
            let (base_url, _request) = serve_once(200, "text/event-stream", &body).await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let failed = capture(&app, "translation-failed-paragraphs");
            let mut service = openai_service(base_url, "^번역2$/");

            run_retry(
                &mut service,
                &app,
                &gate,
                "issue156-openai",
                &sources("原文四"),
                None,
            )
            .await
            .expect("command result");

            assert_eq!(ids(&chunks), vec!["title", "p-4"]);
            assert_eq!(
                displayed(&chunks),
                vec![
                    ("title".to_string(), "제목 번역".to_string()),
                    ("p-4".to_string(), "번역4".to_string()),
                ]
            );
            assert_eq!(
                failed.lock().unwrap().clone(),
                vec![serde_json::json!({ "failed_indices": [2], "total": 3 })]
            );
        }

        #[tokio::test]
        async fn codex_stream_follows_the_same_chunk_contract() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;
            let event = |value: serde_json::Value| format!("data: {value}\r\n\r\n");
            let delta = |text: &str| {
                event(serde_json::json!({ "type": "response.output_text.delta", "delta": text }))
            };
            let body = format!(
                "{}{}{}{}",
                delta("<p id=\"title\">제목 번역</p>\n"),
                delta("<p id=\"p-2\">번역2</p>\n"),
                delta("<p id=\"p-4\">번역4</main>"),
                event(serde_json::json!({ "type": "response.completed", "response": {} })),
            );
            let (base_url, _request) = serve_once(200, "text/event-stream", &body).await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let failed = capture(&app, "translation-failed-paragraphs");
            let mut service = TranslatorService {
                client: ApiClient::Codex(CodexClient::with_base_url(
                    "fake-codex-token-issue156".to_string(),
                    &base_url,
                )),
                ..streaming_service(String::new(), "^번역2$/")
            };

            run_retry(
                &mut service,
                &app,
                &gate,
                "issue156-codex",
                &sources("原文四"),
                None,
            )
            .await
            .expect("command result");

            assert_eq!(ids(&chunks), vec!["title", "p-4"]);
            assert_eq!(
                displayed(&chunks),
                vec![
                    ("title".to_string(), "제목 번역".to_string()),
                    ("p-4".to_string(), "번역4".to_string()),
                ]
            );
            assert_eq!(
                failed.lock().unwrap().clone(),
                vec![serde_json::json!({ "failed_indices": [2], "total": 3 })]
            );
        }

        /// Two retried paragraphs share one normalized source, so the cache can hold only one
        /// of their texts. Returns the chunk ids and the cached text for that source.
        async fn same_source_retry(
            novel_id: &str,
            second_source: &str,
            stream: &str,
            chapter_body: Option<&[&str]>,
        ) -> (
            Result<Vec<String>, String>,
            Vec<(String, String)>,
            Option<String>,
        ) {
            if let Some(body) = chapter_body {
                insert_chapter(novel_id, body).await;
            }
            // Once B is cached, force the next complete paragraph through final delivery.
            // Both paragraphs share the same cache key, so only B has a durable copy.
            sqlx::query(
                "CREATE TRIGGER IF NOT EXISTS issue156_hold_cached_b
                 BEFORE UPDATE OF translated_text ON translation_cache
                 WHEN OLD.novel_id LIKE 'issue156-%' AND OLD.normalized_source = '同文'
                   AND OLD.translated_text = 'B'
                 BEGIN SELECT RAISE(ABORT, 'injected cache replacement failure'); END",
            )
            .execute(crate::db::shared_test_pool().await)
            .await
            .expect("install cache replacement failure trigger");
            let (base_url, _request) = serve_once(200, "text/event-stream", &sse(stream)).await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            let mut service = gemini_service(base_url, "");
            let sources = vec!["同文".to_string(), second_source.to_string()];

            let result = run_indexed(
                &mut service,
                &app,
                &gate,
                novel_id,
                &sources,
                &[2, 4],
                Some(2),
            )
            .await;

            let (_, cache_context) = service
                .build_prompt_and_context(SITE, novel_id, None, false)
                .await
                .unwrap();
            let cached = get_cached_translations(&cache_context, &sources[..1])
                .await
                .expect("read cache")
                .remove(0);
            (result, displayed(&chunks), cached)
        }

        #[tokio::test]
        async fn final_candidate_whose_pair_collapsed_away_waits_for_persistence() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;

            let (result, shown, cached) = same_source_retry(
                "issue156-collapse-reject",
                // The trailing space normalizes away, so both rows share one cache key.
                "同文 ",
                "<p id=\"p-4\">B</p>\n<p id=\"p-2\">A</p>",
                None,
            )
            .await;

            assert_eq!(result, Err("저장할 챕터를 찾을 수 없습니다.".to_string()));
            assert_eq!(shown, vec![("p-4".to_string(), "B".to_string())]);
            assert_eq!(cached.as_deref(), Some("B"));
        }

        #[tokio::test]
        async fn final_candidate_whose_pair_collapsed_away_is_sent_after_persistence() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;
            let novel_id = "issue156-collapse-persist";

            let (result, shown, _) = same_source_retry(
                novel_id,
                "同文",
                "<p id=\"p-4\">B</p>\n<p id=\"p-2\">A</p>",
                Some(&["原文一", "同文", "原文三", "同文"]),
            )
            .await;

            result.expect("persistence succeeds");
            assert_eq!(
                shown,
                vec![
                    ("p-4".to_string(), "B".to_string()),
                    ("p-2".to_string(), "A".to_string()),
                ]
            );
            assert_eq!(stored_translation(novel_id, 1).await.as_deref(), Some("A"));
            assert_eq!(stored_translation(novel_id, 3).await.as_deref(), Some("B"));
        }

        #[tokio::test]
        async fn final_candidate_with_the_cached_pair_is_sent_without_persistence() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;

            let (result, shown, cached) = same_source_retry(
                "issue156-same-text",
                "同文",
                "<p id=\"p-4\">B</p>\n<p id=\"p-2\">B</p>",
                None,
            )
            .await;

            assert_eq!(result, Err("저장할 챕터를 찾을 수 없습니다.".to_string()));
            assert_eq!(
                shown,
                vec![
                    ("p-4".to_string(), "B".to_string()),
                    ("p-2".to_string(), "B".to_string()),
                ]
            );
            assert_eq!(cached.as_deref(), Some("B"));
        }

        #[tokio::test]
        async fn reversed_order_delivers_both_successful_streaming_writes() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;

            let (result, shown, cached) = same_source_retry(
                "issue156-collapse-reversed",
                "同文",
                "<p id=\"p-2\">A</p>\n<p id=\"p-4\">B</p>",
                None,
            )
            .await;

            assert_eq!(result, Err("저장할 챕터를 찾을 수 없습니다.".to_string()));
            assert_eq!(
                shown,
                vec![
                    ("p-2".to_string(), "A".to_string()),
                    ("p-4".to_string(), "B".to_string()),
                ]
            );
            assert_eq!(cached.as_deref(), Some("B"));
        }

        #[tokio::test]
        async fn written_collapsed_batch_sends_only_the_pairs_it_cached() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;
            let body = gemini_response(
                "<p id=\"p-2\">A</p>\n<p id=\"p-3\">C</p>\n<p id=\"p-4\">B</p>\n</main>",
            );
            let (base_url, _request) = serve_once(200, "application/json", &body).await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let mut service = TranslatorService {
                use_streaming: false,
                ..gemini_service(base_url, "")
            };
            let sources = vec!["同文".to_string(), "別文".to_string(), "同文".to_string()];

            let result = run_indexed(
                &mut service,
                &app,
                &gate,
                "issue156-collapse-batch",
                &sources,
                &[2, 3, 4],
                Some(2),
            )
            .await;

            assert_eq!(result, Err("저장할 챕터를 찾을 수 없습니다.".to_string()));
            assert_eq!(
                displayed(&chunks),
                vec![
                    ("p-3".to_string(), "C".to_string()),
                    ("p-4".to_string(), "B".to_string()),
                ]
            );
        }

        /// Sends a partial response, then disconnects early or waits for the client to cancel.
        async fn serve_interrupted_stream(first: String, disconnect: bool) -> String {
            use tokio::io::{AsyncReadExt, AsyncWriteExt};
            let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
                .await
                .expect("bind loopback listener");
            let base_url = format!("http://{}", listener.local_addr().expect("local addr"));
            tokio::spawn(async move {
                let (mut socket, _) = listener.accept().await.expect("accept request");
                let mut received = Vec::new();
                let mut buffer = [0_u8; 4096];
                loop {
                    let read = socket.read(&mut buffer).await.expect("read request");
                    received.extend_from_slice(&buffer[..read]);
                    let Some(end) = received.windows(4).position(|w| w == b"\r\n\r\n") else {
                        continue;
                    };
                    let head = String::from_utf8_lossy(&received[..end]).into_owned();
                    let length = crate::services::mock_http::header_value(&head, "content-length")
                        .and_then(|value| value.parse::<usize>().ok())
                        .unwrap_or(0);
                    if received.len() >= end + 4 + length {
                        break;
                    }
                }
                let head = format!(
                    "HTTP/1.1 200 OK\r\ncontent-type: text/event-stream\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                    first.len() + 1
                );
                socket
                    .write_all(format!("{head}{first}").as_bytes())
                    .await
                    .expect("write first part");
                if disconnect {
                    socket.shutdown().await.unwrap();
                    return;
                }
                while socket
                    .read(&mut buffer)
                    .await
                    .map(|read| read > 0)
                    .unwrap_or(false)
                {}
            });
            base_url
        }

        async fn interrupted_retry_preserves_deliveries(novel_id: &str, disconnect: bool) {
            let gate = TranslationGate::default();
            let job = gate.begin(Owner::Desktop).unwrap();
            insert_chapter(novel_id, &["一", "二"]).await;
            let url = serve_interrupted_stream(sse(r#"<p id="p-1">하나</p>"#), disconnect).await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let failed = capture(&app, "translation-failed-paragraphs");
            let complete = capture(&app, "translation-complete");
            let mut service = gemini_service(url, "");
            let sources = ["一".into(), "二".into()];
            let first = run_indexed(
                &mut service,
                &app,
                &gate,
                novel_id,
                &sources,
                &[1, 2],
                Some(2),
            );
            if disconnect {
                first.await.unwrap();
            } else {
                let stop = async {
                    tokio::time::timeout(Duration::from_secs(5), async {
                        while chunks.lock().unwrap().is_empty() {
                            tokio::time::sleep(Duration::from_millis(5)).await;
                        }
                    })
                    .await
                    .expect("first delivery");
                    gate.control(Owner::Desktop, Control::Stop).unwrap();
                };
                let (result, ()) = tokio::join!(first, stop);
                result.unwrap();
            }
            assert_eq!(ids(&chunks), ["p-1"]);
            assert_eq!(complete.lock().unwrap()[0]["success"], false);
            assert_eq!(
                stored_translation(novel_id, 0).await.as_deref(),
                Some("하나")
            );
            assert_eq!(stored_translation(novel_id, 1).await, None);
            if disconnect {
                assert_eq!(
                    failed.lock().unwrap()[0]["failed_indices"],
                    serde_json::json!([2])
                );
            }
            let completed =
                || crate::commands::series::get_completed_chapters(SITE.into(), novel_id.into());
            assert!(completed().await.unwrap().is_empty());
            let (url, _) = serve_once(
                200,
                "text/event-stream",
                &sse(r#"<p id="p-2">둘</p></main>"#),
            )
            .await;
            let mut next = gemini_service(url, "");
            drop(job);
            let _next_job = gate.begin(Owner::Desktop).unwrap();
            run_indexed(
                &mut next,
                &app,
                &gate,
                novel_id,
                &sources[1..],
                &[2],
                Some(2),
            )
            .await
            .unwrap();
            assert_eq!(ids(&chunks), ["p-1", "p-2"]);
            assert_eq!(
                stored_translation(novel_id, 0).await.as_deref(),
                Some("하나")
            );
            assert_eq!(stored_translation(novel_id, 1).await.as_deref(), Some("둘"));
            assert_eq!(completed().await.unwrap(), [2]);
        }

        #[tokio::test]
        async fn stopped_retry_persists_delivered_rows_for_the_remaining_retry() {
            interrupted_retry_preserves_deliveries("issue156-saved-stop", false).await;
        }

        #[tokio::test]
        async fn disconnected_retry_persists_delivered_rows_for_the_remaining_retry() {
            interrupted_retry_preserves_deliveries("issue156-saved-disconnect", true).await;
        }

        #[tokio::test]
        async fn substitution_cannot_fabricate_a_missing_retry_result() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            let novel_id = "issue156-absent";
            insert_chapter(novel_id, &["一", "二"]).await;
            let (url, _) = serve_once(
                200,
                "text/event-stream",
                &sse(r#"<p id="p-1">하나</p></main>"#),
            )
            .await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let failed = capture(&app, "translation-failed-paragraphs");
            let mut service = gemini_service(url, "^$/fabricated");
            let sources = ["一".into(), "二".into()];
            run_indexed(
                &mut service,
                &app,
                &gate,
                novel_id,
                &sources,
                &[1, 2],
                Some(2),
            )
            .await
            .unwrap();
            assert_eq!(ids(&chunks), ["p-1"]);
            assert_eq!(
                failed.lock().unwrap()[0]["failed_indices"],
                serde_json::json!([2])
            );
            assert_eq!(stored_translation(novel_id, 1).await, None);
            let (_, context) = service
                .build_prompt_and_context(SITE, novel_id, None, false)
                .await
                .unwrap();
            assert_eq!(
                get_cached_translations(&context, &sources).await.unwrap()[1],
                None
            );
        }

        #[tokio::test]
        async fn uncacheable_title_does_not_count_as_a_persisted_body_row() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            install_cache_failure().await;
            let novel_id = "issue156-uncached-title";
            insert_chapter(novel_id, &["一"]).await;
            let (url, _) = serve_once(
                200,
                "text/event-stream",
                &sse(r#"<p id="title">제목</p></main>"#),
            )
            .await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let failed = capture(&app, "translation-failed-paragraphs");
            let mut service = gemini_service(url, "");
            let source = format!("題{CACHE_FAIL_MARK}");
            run_indexed(
                &mut service,
                &app,
                &gate,
                novel_id,
                &[source],
                &[0],
                Some(2),
            )
            .await
            .unwrap();
            assert!(ids(&chunks).is_empty());
            assert_eq!(
                failed.lock().unwrap()[0]["failed_indices"],
                serde_json::json!([0])
            );
        }

        #[tokio::test]
        async fn a_retry_succeeds_without_a_chunk_for_a_title_that_the_rules_remove() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            let novel_id = "erased-title-retry";
            insert_chapter(novel_id, &["一"]).await;
            let (url, _) = serve_once(
                200,
                "text/event-stream",
                &sse(r#"<p id="p-1">하나</p></main>"#),
            )
            .await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let failed = capture(&app, "translation-failed-paragraphs");
            let complete = capture(&app, "translation-complete");
            let mut service = gemini_service(url, "^原題$/");
            let paragraphs = ["原題", "一"].map(str::to_string);
            run_indexed(
                &mut service,
                &app,
                &gate,
                novel_id,
                &paragraphs,
                &[0, 1],
                Some(2),
            )
            .await
            .unwrap();
            assert_eq!(ids(&chunks), ["p-1"]);
            assert!(failed.lock().unwrap().is_empty());
            assert_eq!(complete.lock().unwrap()[0]["success"], true);
        }

        #[tokio::test]
        async fn stop_after_usable_progress_keeps_only_cached_paragraphs_acknowledged() {
            let gate = TranslationGate::default();
            let _job = gate.begin(Owner::Desktop).unwrap();
            crate::db::shared_test_pool().await;
            let base_url = serve_interrupted_stream(
                sse("<p id=\"title\">제목 번역</p>\n<p id=\"p-2\">번역2</p>\n"),
                false,
            )
            .await;
            let app = tauri::test::mock_app();
            let chunks = capture(&app, "translation-chunk");
            let failed = capture(&app, "translation-failed-paragraphs");
            let complete = capture(&app, "translation-complete");
            let mut service = gemini_service(base_url, "");
            let sources = sources("原文四");

            let stopper = async {
                for _ in 0..500 {
                    if chunks.lock().unwrap().len() >= 2 {
                        break;
                    }
                    tokio::time::sleep(Duration::from_millis(10)).await;
                }
                gate.control(Owner::Desktop, Control::Stop).unwrap();
            };
            let (result, ()) = tokio::join!(
                run_retry(&mut service, &app, &gate, "issue156-stop", &sources, None),
                stopper
            );

            result.expect("stopped command result");
            assert_eq!(ids(&chunks), vec!["title", "p-2"]);
            assert!(failed.lock().unwrap().is_empty());
            assert_eq!(
                complete.lock().unwrap()[0],
                serde_json::json!({
                    "success": false,
                    "total": 3,
                    "failed_count": 0,
                    "input_tokens": 0,
                    "output_tokens": 0,
                    "stopped": true
                })
            );
            let (_, cache_context) = service
                .build_prompt_and_context(SITE, "issue156-stop", None, false)
                .await
                .unwrap();
            let cached = get_cached_translations(&cache_context, &sources)
                .await
                .expect("read cache");
            assert_eq!(
                cached,
                vec![
                    Some("제목 번역".to_string()),
                    Some("번역2".to_string()),
                    None
                ]
            );
        }
    }
}
