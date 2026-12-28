use serde::{Deserialize, Serialize};
use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::pin::Pin;
use std::time::Duration;

use super::translation_control::{TranslationEvents, TranslationGate};
use crate::commands::settings::get_settings;

#[derive(Debug, Clone, Default)]
pub struct TokenUsage {
    pub input_tokens: u32,
    pub output_tokens: u32,
}

type TranslateAttemptResult = (Vec<String>, Option<TokenUsage>);
use crate::models::translation::TranslationResult;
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
use crate::services::paragraph::{
    decode_paragraph_id, encode_paragraph_id, TranslationChunk, UnterminatedParagraph,
};
use crate::services::substitution::SubstitutionService;

pub struct StreamingCacheWriter {
    cache_context: TranslationCacheContext,
    substitution: SubstitutionService,
    has_subtitle: bool,
    sources: HashMap<usize, String>,
    persisted_indices: HashSet<usize>,
    persisted_translations: HashMap<String, String>,
}

impl StreamingCacheWriter {
    fn new(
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
            persisted_indices: HashSet::new(),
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
        self.persisted_indices.contains(&index)
    }

    fn has_persisted_value(&self, source: &str, translated: &str) -> bool {
        self.persisted_translations
            .get(&normalize_source(source))
            .map(String::as_str)
            == Some(translated)
    }

    pub async fn cache_completed_chunk(&mut self, chunk: &TranslationChunk) {
        let Some((index, pair)) = self.pending_pair(chunk) else {
            return;
        };

        let normalized = normalize_source(&pair.0);
        let translated = pair.1.clone();
        if cache_translations(&self.cache_context, &[pair])
            .await
            .is_ok()
        {
            self.persisted_indices.insert(index);
            self.persisted_translations.insert(normalized, translated);
        }
    }

    #[cfg(test)]
    async fn cache_completed_chunk_with_pool(
        &mut self,
        chunk: &TranslationChunk,
        pool: &sqlx::Pool<sqlx::Sqlite>,
    ) {
        let Some((index, pair)) = self.pending_pair(chunk) else {
            return;
        };

        let normalized = normalize_source(&pair.0);
        let translated = pair.1.clone();
        if crate::services::cache::cache_translations_with_pool(pool, &self.cache_context, &[pair])
            .await
            .is_ok()
        {
            self.persisted_indices.insert(index);
            self.persisted_translations.insert(normalized, translated);
        }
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
            text.as_ref().map(|text| TranslationChunk {
                paragraph_id: encode_paragraph_id(index, has_subtitle),
                text: text.clone(),
                is_complete: true,
            })
        })
        .collect()
}

/// The paragraphs that a retry sends, with their indices in the chapter, and the indices
/// of the body paragraphs that it leaves out. A paragraph that the substitution rules
/// reduce to nothing is not sent: an answer to it would be stored as the translation of
/// a text that has none. A body paragraph is reported as failed, so that the reader can
/// retry it again. A title or a subtitle is not: a chapter is complete without them.
fn retry_requests(
    indices: Vec<usize>,
    preprocessed: &[String],
    has_subtitle: bool,
) -> (Vec<usize>, Vec<String>, Vec<usize>) {
    let body_offset = if has_subtitle { 2 } else { 1 };
    let (sent, left_out): (Vec<_>, Vec<_>) = indices
        .into_iter()
        .zip(preprocessed)
        .partition(|(_, paragraph)| !paragraph.trim().is_empty());
    let (indices, paragraphs) = sent
        .into_iter()
        .map(|(index, paragraph)| (index, paragraph.clone()))
        .unzip();
    let left_out = left_out
        .into_iter()
        .map(|(index, _)| index)
        .filter(|index| *index >= body_offset)
        .collect();
    (indices, paragraphs, left_out)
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
                    .filter(|translation| !translation.is_empty())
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
                .filter(|translation| !translation.is_empty())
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
    /// Applies to `translate_paragraphs`; see `reject_unterminated_paragraphs`.
    unterminated: UnterminatedParagraph,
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
                ApiClient::Gemini(GeminiClient::new(vec![key], settings.model.clone()))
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
            unterminated: UnterminatedParagraph::Accept,
        })
    }
    async fn load_settings() -> Result<TranslatorSettings, String> {
        let settings = get_settings().await?;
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
        let dictionary = get_novel_character_dictionary(site, novel_id)
            .await
            .map_err(|error| format!("캐릭터 사전을 읽지 못했습니다: {error}"))?;
        let dictionary_note = format_character_dictionary_note(&dictionary);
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
                            self.unterminated,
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
                            self.unterminated,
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
                            self.unterminated,
                        )
                        .await?
                }
            };

            let postprocessed: Vec<String> = self.substitution.apply_to_translations(&translated);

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
    ) -> Result<Vec<String>, String> {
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
            return Ok(vec![]);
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
        let (uncached_indices, uncached_paragraphs, mut results, left_out) =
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
                let (indices, uncached, left_out) =
                    retry_requests(indices, &preprocessed, has_subtitle);
                let results = vec![String::new(); result_len];
                (indices, uncached, results, left_out)
            } else {
                // Normal mode: check cache
                let cached = read_cached_translations(&cache_context, &preprocessed).await?;

                let mut uncached_indices: Vec<usize> = Vec::new();
                let mut uncached_paragraphs: Vec<String> = Vec::new();

                for (i, (p, c)) in preprocessed.iter().zip(cached.iter()).enumerate() {
                    let original_preview: String = p.chars().take(30).collect();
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

                (uncached_indices, uncached_paragraphs, results, Vec::new())
            };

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
            let mut failed_indices: Vec<usize> = left_out;
            let mut stopped = false;
            let mut total_usage = TokenUsage::default();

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
                                                        UnterminatedParagraph::Accept,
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
                                                        UnterminatedParagraph::Accept,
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
                                                        UnterminatedParagraph::Accept,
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
                        // A blank entry is a paragraph that the provider left out. A
                        // rule that matches the empty text must not fill it.
                        let postprocessed: Vec<String> =
                            self.substitution.apply_to_translations(&translated);
                        let mut chunk_failed_indices: Vec<usize> = Vec::new();
                        let mut completed_pairs: Vec<(String, String)> = Vec::new();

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

                        for (local_idx, &orig_idx) in chunk_indices.iter().enumerate() {
                            if local_idx < postprocessed.len() {
                                let trans = &postprocessed[local_idx];

                                if trans.is_empty() && !chunk_paragraphs[local_idx].is_empty() {
                                    chunk_failed_indices.push(orig_idx);
                                    eprintln!(
                                            "[Translator] Empty result for paragraph {} (stream likely interrupted)",
                                            encode_paragraph_id(orig_idx, has_subtitle)
                                        );
                                } else if !trans.is_empty() {
                                    results[orig_idx] = trans.clone();
                                    completed_pairs.push((
                                        chunk_paragraphs[local_idx].clone(),
                                        trans.clone(),
                                    ));

                                    if !self.use_streaming {
                                        let _ = events.emit(
                                            "translation-chunk",
                                            TranslationChunk {
                                                paragraph_id: encode_paragraph_id(
                                                    orig_idx,
                                                    has_subtitle,
                                                ),
                                                text: trans.clone(),
                                                is_complete: true,
                                            },
                                        );
                                    }
                                }
                            } else {
                                chunk_failed_indices.push(orig_idx);
                            }
                        }

                        let pairs = build_final_cache_pairs(
                            self.use_streaming,
                            &streaming_cache_writer,
                            &completed_pairs,
                        );
                        if !pairs.is_empty() {
                            cache_translations(&cache_context, &pairs).await.ok();
                        }

                        if !chunk_failed_indices.is_empty() {
                            failed_indices.extend(chunk_failed_indices);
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
                    failed_indices.extend(chunk_indices.iter().cloned());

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

                    let request_preview: String = chunk_paragraphs
                        .iter()
                        .take(3)
                        .map(|p| {
                            let preview: String = p.chars().take(50).collect();
                            if p.len() > 50 {
                                format!("{}...", preview)
                            } else {
                                preview
                            }
                        })
                        .collect::<Vec<_>>()
                        .join(" | ");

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

            let stopped = stopped || gate.stopped();
            if stopped {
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
                    completion: TranslationCompletion::Clear,
                })
                .await?;
                emit_translation_stopped(events, paragraphs.len(), &total_usage);
                return Ok(results);
            }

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
                completion: if failed_indices.is_empty() {
                    TranslationCompletion::MarkIfComplete
                } else {
                    TranslationCompletion::Clear
                },
            })
            .await?;
            let _ = events.emit(
                "translation-complete",
                completion_payload(
                    paragraphs.len(),
                    failed_indices.len(),
                    &total_usage,
                    // A Stop that arrived while the result was saved.
                    gate.stopped(),
                ),
            );
        } else {
            let stopped = gate.stopped();
            // A retry that sends nothing, because the rules removed all of its paragraphs.
            if !left_out.is_empty() {
                let _ = events.emit(
                    "translation-failed-paragraphs",
                    serde_json::json!({
                        "failed_indices": left_out,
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
                completion: if stopped || !left_out.is_empty() {
                    TranslationCompletion::Clear
                } else {
                    TranslationCompletion::MarkIfComplete
                },
            })
            .await?;
            let _ = events.emit(
                "translation-complete",
                completion_payload(
                    paragraphs.len(),
                    left_out.len(),
                    &TokenUsage::default(),
                    // Also a Stop that arrived while the result was saved.
                    stopped || gate.stopped(),
                ),
            );
        }

        Ok(results)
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

    /// Makes `translate_paragraphs` leave a last paragraph without a terminator
    /// untranslated instead of taking it as it is. An answer that the provider cut off
    /// then fails as incomplete and its last paragraph is not cached. For work that
    /// nobody watches.
    pub(crate) fn reject_unterminated_paragraphs(&mut self) {
        self.unterminated = UnterminatedParagraph::Reject;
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

    Err(format!(
        "고유명사 후보 추출 응답을 파싱하지 못했습니다: {}",
        normalized.chars().take(200).collect::<String>()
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

    #[test]
    fn a_retry_does_not_send_a_paragraph_that_the_rules_reduce_to_nothing() {
        // The retried paragraphs after the substitution rules, with their indices in the
        // chapter. A rule that was added since the first run removes the second one.
        let (indices, paragraphs, left_out) = retry_requests(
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
            retry_requests(vec![3, 5], &[String::new(), "\u{3000}".to_string()], true);

        assert!(indices.is_empty());
        assert!(paragraphs.is_empty());
        assert_eq!(left_out, vec![3, 5]);
    }

    #[test]
    fn a_retry_without_a_removed_paragraph_reports_none() {
        let (indices, paragraphs, left_out) =
            retry_requests(vec![2, 6], &["本文".to_string(), "続き".to_string()], true);

        assert_eq!(indices, vec![2, 6]);
        assert_eq!(paragraphs, vec!["本文".to_string(), "続き".to_string()]);
        assert!(left_out.is_empty());
    }

    #[test]
    fn a_retry_does_not_report_a_title_or_a_subtitle_that_the_rules_remove() {
        // The first run does not report them either, and they have no body row: a
        // chapter is complete without them.
        let removed = [String::new(), String::new(), "本文".to_string()];

        let (indices, _, left_out) = retry_requests(vec![0, 1, 5], &removed, true);
        assert_eq!(indices, vec![5]);
        assert!(left_out.is_empty());

        // Without a subtitle, index 1 is the first body paragraph.
        let (indices, _, left_out) = retry_requests(vec![0, 1, 5], &removed, false);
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
}
