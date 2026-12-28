#![allow(clippy::let_underscore_future)]

use futures::StreamExt;
use reqwest::header::HeaderValue;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Instant;

use super::api_logger;
use super::paragraph::{
    accept_streamed_chunk, encode_paragraph_id, extract_completed_paragraphs,
    parse_translated_paragraphs_by_indices,
};
use super::sse::{parse_sse_data_line, SseLineBuffer};
use super::translation_control::TranslationEvents;
use super::translator::{StreamingCacheWriter, TokenUsage};
use crate::models::api_log::ApiLogEntry;

pub(crate) const GEMINI_API_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
/// Gemini also accepts the key as a `?key=` query parameter, but request URLs
/// are logged and reqwest appends them to its error messages.
pub(crate) const GEMINI_API_KEY_HEADER: &str = "x-goog-api-key";

pub(crate) fn api_key_header(api_key: &str) -> Result<HeaderValue, String> {
    let api_key = api_key.trim();
    if api_key.is_empty() {
        return Err("API 키가 설정되지 않았습니다.".to_string());
    }
    let mut value = HeaderValue::from_str(api_key)
        .map_err(|_| "API 키 형식이 올바르지 않습니다.".to_string())?;
    value.set_sensitive(true);
    Ok(value)
}

/// reqwest drops only standard auth headers when a redirect changes origin, so
/// a followed redirect would send `x-goog-api-key` to the new host.
pub(crate) fn http_client(builder: reqwest::ClientBuilder) -> Result<Client, String> {
    builder
        .redirect(reqwest::redirect::Policy::none())
        .build()
        .map_err(|e| e.to_string())
}

// A response may echo the credential in JSON strings, including field names.
// Match escaped characters before a diagnostic is decoded or truncated for display.
pub(crate) fn redact_key(text: &str, key: &str) -> String {
    const MASK: &str = "[REDACTED]";
    let key = key.trim();
    if key.is_empty() {
        return text.to_owned();
    }
    if !text.contains("\\u") && !key.contains(['\\', '"', '/']) {
        return text.replace(key, MASK);
    }
    if key.len() > 1024 {
        return MASK.to_owned();
    }
    let mut pattern = String::new();
    for c in key.chars() {
        let literal = regex::escape(&c.to_string());
        let escaped = if matches!(c, '/' | '\\' | '"') {
            format!(r"|\\+{literal}")
        } else {
            String::new()
        };
        pattern.push_str(&format!(
            r"(?:{literal}|\\+u(?i:{:04x}){escaped})",
            c as u32
        ));
    }
    match regex::Regex::new(&pattern) {
        Ok(re) => re.replace_all(text, MASK).into_owned(),
        Err(_) => MASK.to_owned(),
    }
}

/// The parse error previews a truncated slice of the response. Building it
/// from the redacted text keeps the cut from leaving part of an echoed key.
fn parse_paragraphs(
    text: &str,
    original_indices: &[usize],
    has_subtitle: bool,
    api_key: &str,
) -> Result<Vec<String>, String> {
    parse_translated_paragraphs_by_indices(text, original_indices, has_subtitle).map_err(|_| {
        parse_translated_paragraphs_by_indices(
            &redact_key(text, api_key),
            original_indices,
            has_subtitle,
        )
        .err()
        .unwrap_or_default()
    })
}

fn save_log(mut entry: ApiLogEntry, api_key: &str) {
    entry.path = redact_key(&entry.path, api_key);
    for text in [
        &mut entry.model,
        &mut entry.request_body,
        &mut entry.response_body,
        &mut entry.error,
    ]
    .into_iter()
    .flatten()
    {
        *text = redact_key(text, api_key);
    }
    let _ = tokio::spawn(async move { api_logger::save_api_log(&entry).await });
}

#[derive(Debug, Serialize)]
struct GeminiRequest {
    contents: Vec<Content>,
    #[serde(rename = "generationConfig")]
    generation_config: GenerationConfig,
    #[serde(rename = "safetySettings")]
    safety_settings: Vec<SafetySetting>,
}

#[derive(Debug, Serialize)]
struct Content {
    role: String,
    parts: Vec<Part>,
}

#[derive(Debug, Serialize)]
struct Part {
    text: String,
}

#[derive(Debug, Serialize)]
struct GenerationConfig {
    temperature: f32,
    #[serde(rename = "topP")]
    top_p: f32,
    #[serde(rename = "maxOutputTokens")]
    max_output_tokens: u32,
}

#[derive(Debug, Serialize)]
struct SafetySetting {
    category: String,
    threshold: String,
}

#[derive(Debug, Deserialize)]
struct GeminiResponse {
    candidates: Option<Vec<Candidate>>,
    error: Option<GeminiError>,
    #[serde(rename = "usageMetadata")]
    usage_metadata: Option<UsageMetadata>,
}

#[derive(Debug, Deserialize)]
struct UsageMetadata {
    #[serde(rename = "promptTokenCount")]
    prompt_token_count: Option<u32>,
    #[serde(rename = "candidatesTokenCount")]
    candidates_token_count: Option<u32>,
}

#[derive(Debug, Deserialize)]
struct Candidate {
    content: Option<CandidateContent>,
    #[serde(rename = "finishReason")]
    _finish_reason: Option<String>,
}

#[derive(Debug, Deserialize)]
struct CandidateContent {
    parts: Vec<ResponsePart>,
}

#[derive(Debug, Deserialize)]
struct ResponsePart {
    text: Option<String>,
    /// Gemini thinking models return reasoning parts with `thought: true`.
    /// These must be filtered out to get only the actual model output.
    thought: Option<bool>,
}

#[derive(Debug, Deserialize)]
struct GeminiError {
    message: String,
    _status: Option<String>,
}

pub struct GeminiClient {
    client: Client,
    base_url: String,
    api_keys: Vec<String>,
    current_key_index: usize,
    pub model: String,
}

impl GeminiClient {
    pub fn new(api_keys: Vec<String>, model: Option<String>) -> Result<Self, String> {
        let model = model.unwrap_or_else(|| "gemini-2.5-flash-preview-05-20".to_string());
        if model.contains(['?', '#']) {
            return Err("Gemini 모델 ID에 쿼리나 프래그먼트를 사용할 수 없습니다.".to_string());
        }
        if api_keys.iter().any(|key| {
            let key = key.trim();
            !key.is_empty() && model.contains(key)
        }) {
            return Err("Gemini 모델 ID에 API 키를 포함할 수 없습니다.".to_string());
        }
        Ok(Self {
            client: http_client(Client::builder())?,
            base_url: GEMINI_API_BASE.to_string(),
            api_keys,
            current_key_index: 0,
            model,
        })
    }

    #[cfg(test)]
    pub(crate) fn with_base_url(api_keys: Vec<String>, model: &str, base_url: String) -> Self {
        Self {
            client: http_client(Client::builder().no_proxy()).expect("test HTTP client"),
            base_url,
            api_keys,
            current_key_index: 0,
            model: model.to_string(),
        }
    }

    fn next_api_key(&mut self) -> Result<String, String> {
        if self.api_keys.is_empty() {
            return Err("API 키가 설정되지 않았습니다.".to_string());
        }

        let key = self.api_keys[self.current_key_index].clone();
        self.current_key_index = (self.current_key_index + 1) % self.api_keys.len();
        Ok(key)
    }

    fn build_safety_settings() -> Vec<SafetySetting> {
        vec![
            "HARM_CATEGORY_HARASSMENT",
            "HARM_CATEGORY_HATE_SPEECH",
            "HARM_CATEGORY_SEXUALLY_EXPLICIT",
            "HARM_CATEGORY_DANGEROUS_CONTENT",
            "HARM_CATEGORY_CIVIC_INTEGRITY",
        ]
        .into_iter()
        .map(|category| SafetySetting {
            category: category.to_string(),
            threshold: "OFF".to_string(),
        })
        .collect()
    }

    fn build_request(&self, prompt: &str) -> GeminiRequest {
        GeminiRequest {
            contents: vec![Content {
                role: "user".to_string(),
                parts: vec![Part { text: prompt.to_string() }],
            }],
            generation_config: GenerationConfig {
                temperature: 1.0,
                top_p: 0.8,
                max_output_tokens: 65536,
            },
            safety_settings: Self::build_safety_settings(),
        }
    }

    pub async fn generate_text(&mut self, prompt: &str) -> Result<String, String> {
        let api_key = self.next_api_key()?;
        self.generate_text_with_key(prompt, &api_key)
            .await
            .map_err(|e| redact_key(&e, &api_key))
    }

    async fn generate_text_with_key(&self, prompt: &str, api_key: &str) -> Result<String, String> {
        let auth = api_key_header(api_key)?;
        let url = format!("{}/models/{}:generateContent", self.base_url, self.model);

        let request = self.build_request(prompt);
        let request_json = serde_json::to_string(&request).unwrap_or_default();

        let mut log_entry =
            ApiLogEntry::new("POST", &url, "Gemini", "Gemini", Some(self.model.clone()));
        log_entry.request_body = Some(request_json);

        let start = Instant::now();
        let response = match self
            .client
            .post(&url)
            .header(GEMINI_API_KEY_HEADER, auth)
            .json(&request)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                log_entry.duration_ms = start.elapsed().as_millis() as u64;
                log_entry.error = Some(e.to_string());
                save_log(log_entry, api_key);
                let prefix = if e.is_builder() || e.is_redirect() {
                    "API 요청 구성 실패"
                } else {
                    "API 요청 실패"
                };
                return Err(format!("{}: {}", prefix, e));
            }
        };

        let status = response.status();
        log_entry.status = status.as_u16();

        if !status.is_success() {
            let error_text = response.text().await.unwrap_or_default();
            log_entry.duration_ms = start.elapsed().as_millis() as u64;
            log_entry.response_body = Some(error_text.clone());
            log_entry.error = Some(format!("HTTP {}", status));
            save_log(log_entry, api_key);
            return Err(format!("API 오류 ({}): {}", status, error_text));
        }

        let response_text = response
            .text()
            .await
            .map_err(|e| format!("응답 읽기 실패: {}", e))?;

        log_entry.duration_ms = start.elapsed().as_millis() as u64;
        log_entry.response_body = Some(response_text.clone());

        let gemini_response: GeminiResponse =
            serde_json::from_str(&response_text).map_err(|e| format!("응답 파싱 실패: {}", e))?;

        if let Some(ref usage) = gemini_response.usage_metadata {
            log_entry.input_tokens = usage.prompt_token_count;
            log_entry.output_tokens = usage.candidates_token_count;
        }

        if let Some(error) = gemini_response.error {
            log_entry.error = Some(error.message.clone());
            save_log(log_entry, api_key);
            return Err(format!("Gemini 오류: {}", error.message));
        }

        let text = gemini_response
            .candidates
            .and_then(|c| c.into_iter().next())
            .and_then(|c| c.content)
            .map(|c| {
                c.parts
                    .into_iter()
                    .filter(|p| !p.thought.unwrap_or(false))
                    .filter_map(|p| p.text)
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .filter(|t| !t.is_empty())
            .ok_or("응답에서 텍스트를 찾을 수 없습니다.")?;

        save_log(log_entry, api_key);

        Ok(text)
    }

    pub async fn translate(
        &mut self,
        paragraphs: &[String],
        original_indices: &[usize],
        has_subtitle: bool,
        system_prompt: &str,
    ) -> Result<Vec<String>, String> {
        let api_key = self.next_api_key()?;
        self.translate_with_key(
            paragraphs,
            original_indices,
            has_subtitle,
            system_prompt,
            &api_key,
        )
        .await
        .map_err(|e| redact_key(&e, &api_key))
    }

    async fn translate_with_key(
        &self,
        paragraphs: &[String],
        original_indices: &[usize],
        has_subtitle: bool,
        system_prompt: &str,
        api_key: &str,
    ) -> Result<Vec<String>, String> {
        let auth = api_key_header(api_key)?;
        let url = format!("{}/models/{}:generateContent", self.base_url, self.model);

        let numbered_text = paragraphs
            .iter()
            .zip(original_indices.iter())
            .map(|(p, &idx)| {
                format!(
                    "<p id=\"{}\">{}</p>",
                    encode_paragraph_id(idx, has_subtitle),
                    p
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let full_prompt = format!("{}\n\n{}", system_prompt, numbered_text);
        let request = self.build_request(&full_prompt);
        let request_json = serde_json::to_string(&request).unwrap_or_default();

        let mut log_entry =
            ApiLogEntry::new("POST", &url, "Gemini", "Gemini", Some(self.model.clone()));
        log_entry.request_body = Some(request_json);

        let start = Instant::now();

        let response = match self
            .client
            .post(&url)
            .header(GEMINI_API_KEY_HEADER, auth)
            .json(&request)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                log_entry.duration_ms = start.elapsed().as_millis() as u64;
                log_entry.error = Some(e.to_string());
                save_log(log_entry, api_key);
                let prefix = if e.is_builder() || e.is_redirect() {
                    "API 요청 구성 실패"
                } else {
                    "API 요청 실패"
                };
                return Err(format!("{}: {}", prefix, e));
            }
        };

        let status = response.status();
        log_entry.status = status.as_u16();

        if !status.is_success() {
            let error_text = response.text().await.unwrap_or_default();
            log_entry.duration_ms = start.elapsed().as_millis() as u64;
            log_entry.response_body = Some(error_text.clone());
            log_entry.error = Some(format!("HTTP {}", status));
            save_log(log_entry, api_key);
            return Err(format!("API 오류 ({}): {}", status, error_text));
        }

        let response_text = response
            .text()
            .await
            .map_err(|e| format!("응답 읽기 실패: {}", e))?;

        log_entry.duration_ms = start.elapsed().as_millis() as u64;
        log_entry.response_body = Some(response_text.clone());

        let gemini_response: GeminiResponse =
            serde_json::from_str(&response_text).map_err(|e| format!("응답 파싱 실패: {}", e))?;

        if let Some(ref usage) = gemini_response.usage_metadata {
            log_entry.input_tokens = usage.prompt_token_count;
            log_entry.output_tokens = usage.candidates_token_count;
        }

        if let Some(error) = gemini_response.error {
            log_entry.error = Some(error.message.clone());
            save_log(log_entry, api_key);
            return Err(format!("Gemini 오류: {}", error.message));
        }

        save_log(log_entry, api_key);

        let text = gemini_response
            .candidates
            .and_then(|c| c.into_iter().next())
            .and_then(|c| c.content)
            .map(|c| {
                c.parts
                    .into_iter()
                    .filter(|p| !p.thought.unwrap_or(false))
                    .filter_map(|p| p.text)
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .filter(|t| !t.is_empty())
            .ok_or("응답에서 텍스트를 찾을 수 없습니다.")?;

        parse_paragraphs(&text, original_indices, has_subtitle, api_key)
    }

    pub async fn translate_streaming<E: TranslationEvents>(
        &mut self,
        paragraphs: &[String],
        original_indices: &[usize],
        has_subtitle: bool,
        system_prompt: &str,
        cache_writer: &mut StreamingCacheWriter,
        events: &E,
    ) -> Result<(Vec<String>, Option<TokenUsage>), String> {
        let api_key = self.next_api_key()?;
        self.translate_streaming_with_key(
            paragraphs,
            original_indices,
            has_subtitle,
            system_prompt,
            cache_writer,
            events,
            &api_key,
        )
        .await
        .map_err(|e| redact_key(&e, &api_key))
    }

    #[allow(clippy::too_many_arguments)]
    async fn translate_streaming_with_key<E: TranslationEvents>(
        &self,
        paragraphs: &[String],
        original_indices: &[usize],
        has_subtitle: bool,
        system_prompt: &str,
        cache_writer: &mut StreamingCacheWriter,
        events: &E,
        api_key: &str,
    ) -> Result<(Vec<String>, Option<TokenUsage>), String> {
        let auth = api_key_header(api_key)?;
        let url = format!(
            "{}/models/{}:streamGenerateContent?alt=sse",
            self.base_url, self.model
        );

        let numbered_text = paragraphs
            .iter()
            .zip(original_indices.iter())
            .map(|(p, &idx)| {
                format!(
                    "<p id=\"{}\">{}</p>",
                    encode_paragraph_id(idx, has_subtitle),
                    p
                )
            })
            .collect::<Vec<_>>()
            .join("\n");

        let full_prompt = format!("{}\n\n{}", system_prompt, numbered_text);
        let request = self.build_request(&full_prompt);

        let request_json = serde_json::to_string_pretty(&request).unwrap_or_default();
        let _ = events.emit(
            "debug-api",
            serde_json::json!({
                "type": "request",
                "provider": "gemini",
                "model": redact_key(&self.model, api_key),
                "body": redact_key(&request_json, api_key)
            }),
        );

        let mut log_entry =
            ApiLogEntry::new("POST", &url, "Gemini", "Gemini", Some(self.model.clone()));
        log_entry.request_body = Some(request_json);

        let start = Instant::now();

        let response = match self
            .client
            .post(&url)
            .header(GEMINI_API_KEY_HEADER, auth)
            .json(&request)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                log_entry.duration_ms = start.elapsed().as_millis() as u64;
                log_entry.error = Some(e.to_string());
                save_log(log_entry, api_key);
                let prefix = if e.is_builder() || e.is_redirect() {
                    "API 요청 구성 실패"
                } else {
                    "API 요청 실패"
                };
                return Err(format!("{}: {}", prefix, e));
            }
        };

        let status = response.status();
        log_entry.status = status.as_u16();

        if !status.is_success() {
            let error_text = response.text().await.unwrap_or_default();
            let _ = events.emit(
                "debug-api",
                serde_json::json!({
                    "type": "response",
                    "provider": "gemini",
                    "status": status.as_u16(),
                    "body": redact_key(&error_text, api_key)
                }),
            );
            log_entry.duration_ms = start.elapsed().as_millis() as u64;
            log_entry.response_body = Some(error_text.clone());
            log_entry.error = Some(format!("HTTP {}", status));
            save_log(log_entry, api_key);
            return Err(format!("API 오류 ({}): {}", status, error_text));
        }

        let mut full_text = String::new();
        let mut stream = response.bytes_stream();
        let mut parser = GeminiStreamParser::new();
        let mut emitted_indices = std::collections::HashSet::new();
        let mut final_usage: Option<TokenUsage> = None;

        while let Some(chunk) = stream.next().await {
            let chunk = match chunk {
                Ok(chunk) => chunk,
                Err(e) => {
                    let prefix = if emitted_indices.is_empty() {
                        "스트림 읽기 실패"
                    } else {
                        "부분 스트림 읽기 실패"
                    };
                    return Err(format!("{}: {}", prefix, e));
                }
            };

            for delta in parser.push_chunk(&chunk) {
                apply_gemini_delta(
                    delta,
                    &mut full_text,
                    &mut final_usage,
                    original_indices,
                    has_subtitle,
                    &mut emitted_indices,
                    cache_writer,
                    events,
                )
                .await;
            }
        }

        if let Some(delta) = parser.finish() {
            apply_gemini_delta(
                delta,
                &mut full_text,
                &mut final_usage,
                original_indices,
                has_subtitle,
                &mut emitted_indices,
                cache_writer,
                events,
            )
            .await;
        }

        log_entry.duration_ms = start.elapsed().as_millis() as u64;
        log_entry.response_body = Some(full_text.clone());
        if let Some(ref usage) = final_usage {
            log_entry.input_tokens = Some(usage.input_tokens);
            log_entry.output_tokens = Some(usage.output_tokens);
        }
        save_log(log_entry, api_key);

        let _ = events.emit(
            "debug-api",
            serde_json::json!({
                "type": "response",
                "provider": "gemini",
                "status": 200,
                "body": redact_key(&full_text, api_key)
            }),
        );

        let result = parse_paragraphs(&full_text, original_indices, has_subtitle, api_key)?;
        Ok((result, final_usage))
    }
}

#[derive(Debug, Default)]
struct GeminiStreamDelta {
    text: Option<String>,
    usage: Option<TokenUsage>,
}

#[derive(Debug, Default)]
struct GeminiStreamParser {
    line_buffer: SseLineBuffer,
}

impl GeminiStreamParser {
    fn new() -> Self {
        Self::default()
    }

    fn push_chunk(&mut self, chunk: &[u8]) -> Vec<GeminiStreamDelta> {
        self.line_buffer
            .push_chunk(chunk)
            .into_iter()
            .filter_map(|line| Self::parse_line(&line))
            .collect()
    }

    fn finish(&mut self) -> Option<GeminiStreamDelta> {
        self.line_buffer
            .finish()
            .and_then(|line| Self::parse_line(&line))
    }

    fn parse_line(line: &str) -> Option<GeminiStreamDelta> {
        if line.is_empty() || line.starts_with(':') {
            return None;
        }

        let data = parse_sse_data_line(line)?;
        let response = serde_json::from_str::<GeminiResponse>(data).ok()?;
        let usage = response.usage_metadata.map(|usage| TokenUsage {
            input_tokens: usage.prompt_token_count.unwrap_or(0),
            output_tokens: usage.candidates_token_count.unwrap_or(0),
        });
        let text = response
            .candidates
            .and_then(|c| c.into_iter().next())
            .and_then(|c| c.content)
            .map(|c| {
                c.parts
                    .into_iter()
                    .filter(|p| !p.thought.unwrap_or(false))
                    .filter_map(|p| p.text)
                    .filter(|t| !t.is_empty())
                    .collect::<Vec<_>>()
                    .join("")
            })
            .filter(|t| !t.is_empty());

        if text.is_none() && usage.is_none() {
            return None;
        }

        Some(GeminiStreamDelta { text, usage })
    }
}

#[allow(clippy::too_many_arguments)]
async fn apply_gemini_delta<E: TranslationEvents>(
    delta: GeminiStreamDelta,
    full_text: &mut String,
    final_usage: &mut Option<TokenUsage>,
    original_indices: &[usize],
    has_subtitle: bool,
    emitted_indices: &mut std::collections::HashSet<usize>,
    cache_writer: &mut StreamingCacheWriter,
    events: &E,
) {
    if let Some(usage) = delta.usage {
        *final_usage = Some(usage);
    }

    if let Some(text) = delta.text {
        full_text.push_str(&text);

        let chunks = extract_completed_paragraphs(full_text);
        for chunk in chunks {
            if let Some(chunk) =
                accept_streamed_chunk(chunk, original_indices, has_subtitle, emitted_indices)
            {
                if let Some(chunk) = cache_writer.cache_completed_chunk(&chunk).await {
                    let _ = events.emit("translation-chunk", chunk);
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GeminiClient, GeminiStreamParser};
    use crate::services::mock_http::{refused_base_url, serve_once, serve_once_with_headers};
    use sqlx::Row;
    use tokio::net::TcpListener;

    const TEST_KEY: &str = "AIzaSyTEST-key-0123456789abcdef";

    /// The model names the log row of the request, so each test uses its own.
    fn client_for(base_url: String, model: &str) -> GeminiClient {
        GeminiClient::with_base_url(vec![TEST_KEY.to_string()], model, base_url)
    }

    async fn translate_title(client: &mut GeminiClient) -> Result<Vec<String>, String> {
        crate::db::shared_test_pool().await;
        client
            .translate(&["題".to_string()], &[0], false, "prompt")
            .await
    }

    /// Every text column of the row that the client stored for a request to `model`. A
    /// detached task writes the row.
    async fn persisted_log_text(model: &str) -> String {
        let pool = crate::db::shared_test_pool().await;
        for _ in 0..200 {
            let row = sqlx::query(
                "SELECT path, model, request_body, response_body, error FROM api_logs WHERE model = ?",
            )
            .bind(model)
            .fetch_optional(pool)
            .await
            .expect("read log row");
            if let Some(row) = row {
                return ["path", "model", "request_body", "response_body", "error"]
                    .into_iter()
                    .map(|column| row.get::<Option<String>, _>(column).unwrap_or_default())
                    .collect::<Vec<_>>()
                    .join("\n");
            }
            tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        }
        panic!("no api log stored for {model}");
    }

    #[tokio::test]
    async fn a_successful_request_sends_the_key_in_a_header_and_logs_no_key() {
        let body = r#"{"candidates":[{"content":{"parts":[{"text":"<p id=\"title\">제목</p>\n</main>"}]}}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":2}}"#;
        let (base, request) = serve_once(200, "application/json", body).await;
        let mut client = client_for(base, "header-success");

        let result = translate_title(&mut client).await;

        assert_eq!(result.expect("translation"), vec!["제목".to_string()]);
        let request = request.await.expect("request");
        let request_line = request.lines().next().expect("request line");
        assert!(
            request_line.ends_with("/models/header-success:generateContent HTTP/1.1"),
            "{request_line}"
        );
        assert!(
            request.contains(&format!("x-goog-api-key: {TEST_KEY}")),
            "the request must still be authenticated"
        );
        let stored = persisted_log_text("header-success").await;
        assert!(
            stored.contains("/models/header-success:generateContent"),
            "{stored}"
        );
        assert!(!stored.contains(TEST_KEY), "{stored}");
    }

    #[tokio::test]
    async fn an_error_response_logs_no_key() {
        let (base, _request) = serve_once(
            400,
            "application/json",
            r#"{"error":{"message":"bad request"}}"#,
        )
        .await;
        let mut client = client_for(base, "header-http-error");

        let result = translate_title(&mut client).await;

        let error = result.expect_err("error response");
        assert!(error.contains("400"), "{error}");
        assert!(!error.contains(TEST_KEY), "{error}");
        let stored = persisted_log_text("header-http-error").await;
        assert!(stored.contains("HTTP 400"), "{stored}");
        assert!(!stored.contains(TEST_KEY), "{stored}");
    }

    #[tokio::test]
    async fn a_transport_failure_logs_and_returns_no_key() {
        let base = refused_base_url().await;
        let mut client = client_for(base.clone(), "header-refused");

        let result = translate_title(&mut client).await;

        let error = result.expect_err("transport failure");
        assert!(!error.contains(TEST_KEY), "{error}");
        let stored = persisted_log_text("header-refused").await;
        // The transport error prints the request URL. It is stored as it is.
        assert!(stored.contains(&base), "{stored}");
        assert!(!stored.contains(TEST_KEY), "{stored}");
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_with_the_key_header() {
        let target = TcpListener::bind("127.0.0.1:0").await.expect("bind target");
        let location = format!(
            "http://{}/elsewhere",
            target.local_addr().expect("target address")
        );
        let (base, _request) =
            serve_once_with_headers(302, &[("location", &location)], "text/plain", "").await;
        let mut client = client_for(base, "header-redirect");

        let result = translate_title(&mut client).await;

        let error = result.expect_err("redirect response");
        assert!(error.contains("302"), "{error}");
        let followed =
            tokio::time::timeout(std::time::Duration::from_millis(200), target.accept()).await;
        assert!(followed.is_err(), "the redirect target must get no request");
    }

    #[test]
    fn decodes_multibyte_utf8_and_crlf_split_across_chunks() {
        let payload = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"생각\",\"thought\":true},{\"text\":\"<p id=\\\"title\\\">한국어 제목</p>\"}]}}]}\r\n\r\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"\\n<p id=\\\"p-1\\\">둘째 문단 😀</p>\"}]}}],\"usageMetadata\":{\"promptTokenCount\":12,\"candidatesTokenCount\":34}}\r\n\r\n",
        )
        .as_bytes();

        // Split directly inside UTF-8 bytes of '한' and across '\r' / '\n\r\n'
        let han_pos = payload
            .windows(3)
            .position(|w| w == "한".as_bytes())
            .expect("korean bytes present");
        let crlf_pos = payload
            .windows(4)
            .position(|w| w == b"\r\n\r\n")
            .expect("double crlf present");

        let chunks = [
            &payload[..han_pos + 1],
            &payload[han_pos + 1..han_pos + 2],
            &payload[han_pos + 2..crlf_pos + 1],
            &payload[crlf_pos + 1..crlf_pos + 3],
            &payload[crlf_pos + 3..],
        ];

        let mut parser = GeminiStreamParser::new();
        let mut full_text = String::new();
        let mut usage = None;

        for chunk in chunks {
            for delta in parser.push_chunk(chunk) {
                if let Some(u) = delta.usage {
                    usage = Some(u);
                }
                if let Some(t) = delta.text {
                    full_text.push_str(&t);
                }
            }
        }
        if let Some(delta) = parser.finish() {
            if let Some(u) = delta.usage {
                usage = Some(u);
            }
            if let Some(t) = delta.text {
                full_text.push_str(&t);
            }
        }

        assert_eq!(
            full_text,
            "<p id=\"title\">한국어 제목</p>\n<p id=\"p-1\">둘째 문단 😀</p>"
        );
        let usage = usage.expect("usage metadata parsed");
        assert_eq!(usage.input_tokens, 12);
        assert_eq!(usage.output_tokens, 34);
    }

    #[test]
    fn decodes_one_byte_chunks_and_unterminated_final_event() {
        let payload = concat!(
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"한글\"}]}}]}\r\n\r\n",
            "data: {\"candidates\":[{\"content\":{\"parts\":[{\"text\":\"과 日本語\"}]}}]}",
        )
        .as_bytes();

        let mut parser = GeminiStreamParser::new();
        let mut full_text = String::new();

        for byte in payload {
            for delta in parser.push_chunk(&[*byte]) {
                if let Some(t) = delta.text {
                    full_text.push_str(&t);
                }
            }
        }
        if let Some(delta) = parser.finish() {
            if let Some(t) = delta.text {
                full_text.push_str(&t);
            }
        }

        assert_eq!(full_text, "한글과 日本語");
    }

    mod credential_diagnostics {
        use super::super::{api_key_header, redact_key, GeminiClient};
        use crate::db::shared_test_pool;
        use crate::models::api_log::ApiLogEntry;
        use crate::services::api_logger::{get_api_log_detail_with_pool, get_api_logs_with_pool};
        use crate::services::cache::TranslationCacheContext;
        use crate::services::mock_http::{
            header_value, json_escaped, refused_base_url, request_line, reveals, serve_once,
            serve_once_with_headers,
        };
        use crate::services::translator::StreamingCacheWriter;
        use std::sync::{Arc, Mutex};
        use tauri::test::MockRuntime;
        use tauri::Listener;

        const FAKE_KEY: &str = "AIzaFakeCredential-Issue153";
        const SUCCESS_BODY: &str = r#"{"candidates":[{"content":{"parts":[{"text":"<p id=\"title\">제목</p>"}]}}],"usageMetadata":{"promptTokenCount":3,"candidatesTokenCount":4}}"#;
        const ERROR_BODY: &str = r#"{"error":{"code":400,"message":"API key not valid. Please pass a valid API key.","status":"INVALID_ARGUMENT"}}"#;

        fn client(base_url: String, model: &str) -> GeminiClient {
            GeminiClient::with_base_url(vec![FAKE_KEY.to_string()], model, base_url)
        }

        fn assert_header_auth(head: &str, method: &str, model: &str) {
            let line = request_line(head);
            assert!(
                !line.contains(FAKE_KEY),
                "credential in request target: {line}"
            );
            assert!(
                line.starts_with(&format!("POST /models/{model}:{method}")),
                "unexpected request target: {line}"
            );
            assert_eq!(header_value(head, "x-goog-api-key"), Some(FAKE_KEY));
        }

        /// The log is written by a spawned task; wait until it lands, then read
        /// it back through the same query the log detail view uses.
        async fn stored_log(model: &str) -> ApiLogEntry {
            let pool = shared_test_pool().await;
            for _ in 0..200 {
                let logs = get_api_logs_with_pool(pool, "all", 1_000, 0)
                    .await
                    .expect("list api logs");
                if let Some(summary) = logs.iter().find(|log| log.model.as_deref() == Some(model)) {
                    let summary_json = serde_json::to_string(summary).expect("serialize summary");
                    assert!(!summary_json.contains(FAKE_KEY), "summary: {summary_json}");
                    return get_api_log_detail_with_pool(pool, &summary.id)
                        .await
                        .expect("api log detail");
                }
                tokio::time::sleep(std::time::Duration::from_millis(10)).await;
            }
            panic!("no api log stored for model {model}");
        }

        async fn assert_stored_without_key(model: &str, method: &str) -> ApiLogEntry {
            let log = stored_log(model).await;
            let detail_json = serde_json::to_string(&log).expect("serialize detail");
            assert!(
                !detail_json.contains(FAKE_KEY),
                "stored detail: {detail_json}"
            );
            assert!(
                log.path.ends_with(&format!("/models/{model}:{method}"))
                    || log
                        .path
                        .ends_with(&format!("/models/{model}:{method}?alt=sse")),
                "path lost its endpoint: {}",
                log.path
            );
            log
        }

        fn writer() -> StreamingCacheWriter {
            StreamingCacheWriter::new(
                TranslationCacheContext::new("syosetu", "issue-153", "model"),
                "",
                false,
                Vec::<(usize, String)>::new(),
            )
        }

        #[test]
        fn model_cannot_inject_a_query_or_fragment() {
            for model in ["model?key=value", "model#fragment"] {
                assert!(GeminiClient::new(vec![FAKE_KEY.into()], Some(model.into())).is_err());
            }
        }

        #[test]
        fn request_path_rejects_a_model_containing_any_configured_credential() {
            let keys = vec!["".into(), "other-key".into(), format!(" {FAKE_KEY} ")];
            assert!(GeminiClient::new(keys.clone(), Some(format!("models/{FAKE_KEY}"))).is_err());
            assert!(GeminiClient::new(keys, Some("gemini-flash".into())).is_ok());
        }

        #[tokio::test]
        async fn model_is_redacted_in_stored_diagnostics_and_debug_events() {
            shared_test_pool().await;
            let app = tauri::test::mock_app();
            let events = capture_debug_api(&app);
            let model = format!("issue153-echo-model-{FAKE_KEY}");
            let (url, _) = serve_once(400, "application/json", ERROR_BODY).await;
            client(url, &model)
                .translate_streaming(
                    &["原文".to_string()],
                    &[0],
                    false,
                    "system",
                    &mut writer(),
                    app.handle(),
                )
                .await
                .expect_err("mock failure");
            let log = stored_log("issue153-echo-model-[REDACTED]").await;
            assert!(!log.path.contains(FAKE_KEY));
            assert_debug_api_without_key(&events, 2);
        }

        #[test]
        fn credential_whitespace_and_json_property_names_are_sanitized() {
            let padded = format!(" {FAKE_KEY} ");
            assert!(api_key_header("  ").is_err());
            let long = "a".repeat(16_384);
            assert_eq!(redact_key(&json_escaped(&long), &long), "[REDACTED]");
            assert_eq!(api_key_header(&padded).unwrap(), FAKE_KEY);
            let text = format!(r#"{{"{}":"{FAKE_KEY}"}}"#, json_escaped(FAKE_KEY));
            let redacted = redact_key(&text, &padded);
            let decoded: serde_json::Value = serde_json::from_str(&redacted).unwrap();
            assert_eq!(decoded, serde_json::json!({ "[REDACTED]": "[REDACTED]" }));
        }

        #[tokio::test]
        async fn generate_text_success_keeps_key_out_of_url_and_log() {
            shared_test_pool().await;
            let model = "issue153-generate-ok";
            let (base_url, request) = serve_once(200, "application/json", SUCCESS_BODY).await;

            let text = client(base_url, model)
                .generate_text("prompt")
                .await
                .expect("mock success");

            assert_eq!(text, "<p id=\"title\">제목</p>");
            assert_header_auth(&request.await.expect("request"), "generateContent", model);
            let log = assert_stored_without_key(model, "generateContent").await;
            assert_eq!(
                (log.status, log.input_tokens, log.output_tokens),
                (200, Some(3), Some(4))
            );
        }

        #[tokio::test]
        async fn translate_http_failure_keeps_key_out_of_error_and_log() {
            shared_test_pool().await;
            let model = "issue153-translate-400";
            let (base_url, request) = serve_once(400, "application/json", ERROR_BODY).await;

            let error = client(base_url, model)
                .translate(&["原文".to_string()], &[0], false, "system")
                .await
                .expect_err("mock failure");

            assert!(!error.contains(FAKE_KEY), "error: {error}");
            assert!(
                error.contains("API key not valid"),
                "error lost detail: {error}"
            );
            assert_header_auth(&request.await.expect("request"), "generateContent", model);
            let log = assert_stored_without_key(model, "generateContent").await;
            assert_eq!(log.status, 400);
            assert_eq!(log.response_body.as_deref(), Some(ERROR_BODY));
        }

        #[tokio::test]
        async fn generate_text_connection_error_keeps_key_out_of_error_and_log() {
            shared_test_pool().await;
            let model = "issue153-generate-refused";

            let error = client(refused_base_url().await, model)
                .generate_text("prompt")
                .await
                .expect_err("connection refused");

            assert!(!error.contains(FAKE_KEY), "error: {error}");
            let log = assert_stored_without_key(model, "generateContent").await;
            assert!(log.error.is_some(), "send error not recorded");
        }

        #[tokio::test]
        async fn translate_streaming_success_keeps_key_out_of_url_and_log() {
            shared_test_pool().await;
            let model = "issue153-stream-ok";
            let body = format!("data: {SUCCESS_BODY}\r\n\r\n");
            let (base_url, request) = serve_once(200, "text/event-stream", &body).await;
            let app = tauri::test::mock_app();

            let (translated, usage) = client(base_url, model)
                .translate_streaming(
                    &["原文".to_string()],
                    &[0],
                    false,
                    "system",
                    &mut writer(),
                    app.handle(),
                )
                .await
                .expect("mock stream");

            assert_eq!(translated, vec!["제목".to_string()]);
            assert_eq!(
                usage.map(|u| (u.input_tokens, u.output_tokens)),
                Some((3, 4))
            );
            let head = request.await.expect("request");
            assert_header_auth(&head, "streamGenerateContent", model);
            assert!(request_line(&head).contains("alt=sse"), "stream flag lost");
            assert_stored_without_key(model, "streamGenerateContent").await;
        }

        #[tokio::test]
        async fn translate_streaming_failures_keep_key_out_of_error_and_log() {
            shared_test_pool().await;
            let app = tauri::test::mock_app();

            let http_model = "issue153-stream-400";
            let (base_url, request) = serve_once(400, "application/json", ERROR_BODY).await;
            let error = client(base_url, http_model)
                .translate_streaming(
                    &["原文".to_string()],
                    &[0],
                    false,
                    "system",
                    &mut writer(),
                    app.handle(),
                )
                .await
                .expect_err("mock stream failure");
            assert!(!error.contains(FAKE_KEY), "error: {error}");
            assert_header_auth(
                &request.await.expect("request"),
                "streamGenerateContent",
                http_model,
            );
            assert_eq!(
                assert_stored_without_key(http_model, "streamGenerateContent")
                    .await
                    .status,
                400
            );

            let refused_model = "issue153-stream-refused";
            let error = client(refused_base_url().await, refused_model)
                .translate_streaming(
                    &["原文".to_string()],
                    &[0],
                    false,
                    "system",
                    &mut writer(),
                    app.handle(),
                )
                .await
                .expect_err("connection refused");
            assert!(!error.contains(FAKE_KEY), "error: {error}");
            assert_stored_without_key(refused_model, "streamGenerateContent").await;
        }

        fn capture_debug_api(app: &tauri::App<MockRuntime>) -> Arc<Mutex<Vec<String>>> {
            let events = Arc::new(Mutex::new(Vec::new()));
            let sink = Arc::clone(&events);
            app.listen_any("debug-api", move |event| {
                sink.lock()
                    .expect("debug-api sink")
                    .push(event.payload().to_string());
            });
            events
        }

        fn assert_debug_api_without_key(events: &Arc<Mutex<Vec<String>>>, expected: usize) {
            let events = events.lock().expect("debug-api events");
            assert_eq!(events.len(), expected, "debug-api events: {events:?}");
            for event in events.iter() {
                assert!(!event.contains(FAKE_KEY), "debug-api event: {event}");
            }
        }

        fn echo_error_body() -> String {
            format!(
                r#"{{"error":{{"code":400,"message":"API key {FAKE_KEY} not valid.","status":"INVALID_ARGUMENT"}}}}"#
            )
        }

        /// Starts a target origin and a redirecting origin whose 307 points at it.
        async fn redirect_to_other_origin(
            model: &str,
            method: &str,
            target_status: u16,
            target_body: &str,
        ) -> (String, tokio::task::JoinHandle<String>) {
            let (target_base, target) =
                serve_once(target_status, "application/json", target_body).await;
            let location = format!("{target_base}/models/{model}:{method}");
            let (redirecting_base, _origin) =
                serve_once_with_headers(307, &[("location", &location)], "text/plain", "").await;
            (redirecting_base, target)
        }

        async fn assert_key_not_forwarded(target: tokio::task::JoinHandle<String>) {
            if let Ok(Ok(head)) =
                tokio::time::timeout(std::time::Duration::from_millis(300), target).await
            {
                assert_eq!(
                    header_value(&head, "x-goog-api-key"),
                    None,
                    "redirect forwarded the key to another origin"
                );
            }
        }

        #[tokio::test]
        async fn redirects_never_forward_key_to_another_origin() {
            shared_test_pool().await;
            let app = tauri::test::mock_app();

            let model = "issue153-redirect-generate";
            let (base, target) =
                redirect_to_other_origin(model, "generateContent", 200, SUCCESS_BODY).await;
            let result = client(base, model).generate_text("prompt").await;
            assert_key_not_forwarded(target).await;
            assert!(result.is_err(), "redirect must not be followed: {result:?}");

            let model = "issue153-redirect-translate";
            let (base, target) =
                redirect_to_other_origin(model, "generateContent", 200, SUCCESS_BODY).await;
            let result = client(base, model)
                .translate(&["原文".to_string()], &[0], false, "system")
                .await;
            assert_key_not_forwarded(target).await;
            assert!(result.is_err(), "redirect must not be followed: {result:?}");

            let model = "issue153-redirect-stream";
            let stream_body = format!("data: {SUCCESS_BODY}\r\n\r\n");
            let (base, target) =
                redirect_to_other_origin(model, "streamGenerateContent", 200, &stream_body).await;
            let result = client(base, model)
                .translate_streaming(
                    &["原文".to_string()],
                    &[0],
                    false,
                    "system",
                    &mut writer(),
                    app.handle(),
                )
                .await;
            assert_key_not_forwarded(target).await;
            assert!(result.is_err(), "redirect must not be followed: {result:?}");
        }

        #[tokio::test]
        async fn echoed_key_is_redacted_from_non_streaming_errors_and_logs() {
            shared_test_pool().await;

            let model = "issue153-echo-http-400";
            let (base_url, _request) =
                serve_once(400, "application/json", &echo_error_body()).await;
            let error = client(base_url, model)
                .translate(&["原文".to_string()], &[0], false, "system")
                .await
                .expect_err("mock failure");
            assert!(!error.contains(FAKE_KEY), "error: {error}");
            assert!(error.contains("not valid"), "error lost detail: {error}");
            let log = assert_stored_without_key(model, "generateContent").await;
            assert!(
                log.response_body
                    .as_deref()
                    .is_some_and(|b| b.contains("not valid")),
                "response body lost detail: {:?}",
                log.response_body
            );

            let model = "issue153-echo-gemini-error";
            let (base_url, _request) =
                serve_once(200, "application/json", &echo_error_body()).await;
            let error = client(base_url, model)
                .generate_text("prompt")
                .await
                .expect_err("gemini error body");
            assert!(!error.contains(FAKE_KEY), "error: {error}");
            assert!(error.contains("not valid"), "error lost detail: {error}");
            assert_stored_without_key(model, "generateContent").await;

            let model = "issue153-echo-parse-preview";
            let untagged = format!(
                r#"{{"candidates":[{{"content":{{"parts":[{{"text":"no tags {FAKE_KEY}"}}]}}}}]}}"#
            );
            let (base_url, _request) = serve_once(200, "application/json", &untagged).await;
            let error = client(base_url, model)
                .translate(&["原文".to_string()], &[0], false, "system")
                .await
                .expect_err("untagged response");
            assert!(!error.contains(FAKE_KEY), "error: {error}");
            assert!(error.contains("no tags"), "error lost preview: {error}");
            assert_stored_without_key(model, "generateContent").await;
        }

        #[tokio::test]
        async fn echoed_key_is_redacted_from_streaming_diagnostics_only() {
            shared_test_pool().await;
            let app = tauri::test::mock_app();
            let events = capture_debug_api(&app);

            let model = "issue153-echo-stream-400";
            let (base_url, _request) =
                serve_once(400, "application/json", &echo_error_body()).await;
            let error = client(base_url, model)
                .translate_streaming(
                    &["原文".to_string()],
                    &[0],
                    false,
                    "system",
                    &mut writer(),
                    app.handle(),
                )
                .await
                .expect_err("mock stream failure");
            assert!(!error.contains(FAKE_KEY), "error: {error}");
            assert!(error.contains("not valid"), "error lost detail: {error}");
            assert_stored_without_key(model, "streamGenerateContent").await;
            assert_debug_api_without_key(&events, 2);

            // Translated text is output, not diagnostics: it stays as returned.
            let model = "issue153-echo-stream-ok";
            let echoed = format!(
                r#"{{"candidates":[{{"content":{{"parts":[{{"text":"<p id=\"title\">제목 {FAKE_KEY}</p>"}}]}}}}]}}"#
            );
            let (base_url, _request) =
                serve_once(200, "text/event-stream", &format!("data: {echoed}\r\n\r\n")).await;
            let (translated, _usage) = client(base_url, model)
                .translate_streaming(
                    &["原文".to_string()],
                    &[0],
                    false,
                    "system",
                    &mut writer(),
                    app.handle(),
                )
                .await
                .expect("mock stream");
            assert_eq!(translated, vec![format!("제목 {FAKE_KEY}")]);
            let log = assert_stored_without_key(model, "streamGenerateContent").await;
            assert!(
                log.response_body
                    .as_deref()
                    .is_some_and(|b| b.contains("제목")),
                "response body lost detail: {:?}",
                log.response_body
            );
            assert_debug_api_without_key(&events, 4);
        }

        fn escaped_echo_body() -> String {
            format!(
                r#"{{"error":{{"code":400,"message":"API key {} not valid.","status":"INVALID_ARGUMENT"}}}}"#,
                json_escaped(FAKE_KEY)
            )
        }

        fn assert_hidden(label: &str, text: Option<&str>) {
            if let Some(text) = text {
                assert!(!reveals(text, FAKE_KEY), "{label} reveals the key: {text}");
            }
        }

        #[tokio::test]
        async fn json_escaped_echo_is_redacted_from_errors_logs_and_debug_events() {
            shared_test_pool().await;
            let app = tauri::test::mock_app();
            let events = capture_debug_api(&app);

            let model = "issue153-escaped-http-400";
            let (base_url, _request) =
                serve_once(400, "application/json", &escaped_echo_body()).await;
            let error = client(base_url, model)
                .translate(&["原文".to_string()], &[0], false, "system")
                .await
                .expect_err("mock failure");
            assert_hidden("returned error", Some(&error));
            assert!(error.contains("not valid"), "error lost detail: {error}");
            let log = stored_log(model).await;
            assert_hidden("stored path", Some(&log.path));
            assert_hidden("stored response body", log.response_body.as_deref());
            assert_hidden("stored error", log.error.as_deref());
            let decoded: serde_json::Value =
                serde_json::from_str(log.response_body.as_deref().expect("response body"))
                    .expect("stored response body stays valid JSON");
            assert_hidden("decoded response body", Some(&decoded.to_string()));

            let model = "issue153-escaped-stream-400";
            let (base_url, _request) =
                serve_once(400, "application/json", &escaped_echo_body()).await;
            let error = client(base_url, model)
                .translate_streaming(
                    &["原文".to_string()],
                    &[0],
                    false,
                    "system",
                    &mut writer(),
                    app.handle(),
                )
                .await
                .expect_err("mock stream failure");
            assert_hidden("returned stream error", Some(&error));
            let log = stored_log(model).await;
            assert_hidden("stored stream response body", log.response_body.as_deref());
            let events = events.lock().expect("debug-api events");
            assert_eq!(events.len(), 2, "debug-api events: {events:?}");
            for event in events.iter() {
                let payload: serde_json::Value =
                    serde_json::from_str(event).expect("debug-api payload");
                assert_hidden("debug-api body", payload["body"].as_str());
            }
        }

        #[tokio::test]
        async fn parse_error_preview_never_holds_part_of_an_echoed_key() {
            shared_test_pool().await;
            let model = "issue153-preview-truncation";
            // The preview keeps 200 characters, so the key straddles the cut.
            let text = format!("{}{FAKE_KEY}", "x".repeat(190));
            let body =
                format!(r#"{{"candidates":[{{"content":{{"parts":[{{"text":"{text}"}}]}}}}]}}"#);
            let (base_url, _request) = serve_once(200, "application/json", &body).await;

            let error = client(base_url, model)
                .translate(&["原文".to_string()], &[0], false, "system")
                .await
                .expect_err("untagged response");

            assert!(
                !error.contains(&FAKE_KEY[..8]),
                "preview holds part of the key: {error}"
            );
            assert!(error.contains("xxxx"), "error lost preview: {error}");
        }
    }
}
