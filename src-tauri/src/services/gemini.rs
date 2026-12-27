#![allow(clippy::let_underscore_future)]

use futures::StreamExt;
use reqwest::Client;
use serde::{Deserialize, Serialize};
use std::time::Instant;
use tauri::{AppHandle, Emitter};

use super::api_logger;
use super::paragraph::{
    accept_streamed_chunk, encode_paragraph_id, extract_completed_paragraphs,
    parse_translated_paragraphs_by_indices, parse_translated_paragraphs_with,
    UnterminatedParagraph,
};
use super::sse::{parse_sse_data_line, SseLineBuffer};
use super::translator::{StreamingCacheWriter, TokenUsage};
use crate::models::api_log::ApiLogEntry;

const GEMINI_API_BASE: &str = "https://generativelanguage.googleapis.com/v1beta";
/// The API key is sent in this header and not in the URL. The URL is stored in the API
/// log and printed in transport errors.
const API_KEY_HEADER: &str = "x-goog-api-key";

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
    api_base: String,
    api_keys: Vec<String>,
    current_key_index: usize,
    pub model: String,
}

impl GeminiClient {
    pub fn new(api_keys: Vec<String>, model: Option<String>) -> Self {
        Self {
            // Redirects are not followed: the client would send the API key header on
            // to the redirect target.
            client: Client::builder()
                .redirect(reqwest::redirect::Policy::none())
                .build()
                .expect("Gemini HTTP client"),
            api_base: GEMINI_API_BASE.to_string(),
            api_keys,
            current_key_index: 0,
            model: model.unwrap_or_else(|| "gemini-2.5-flash-preview-05-20".to_string()),
        }
    }

    fn get_next_api_key(&mut self) -> Result<&str, String> {
        if self.api_keys.is_empty() {
            return Err("API 키가 설정되지 않았습니다.".to_string());
        }

        let key = &self.api_keys[self.current_key_index];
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
        let api_key = self.get_next_api_key()?.to_string();
        let url = format!("{}/models/{}:generateContent", self.api_base, self.model);

        let request = self.build_request(prompt);
        let request_json = serde_json::to_string(&request).unwrap_or_default();

        let mut log_entry =
            ApiLogEntry::new("POST", &url, "Gemini", "Gemini", Some(self.model.clone()));
        log_entry.request_body = Some(request_json);

        let start = Instant::now();
        let response = match self
            .client
            .post(&url)
            .header(API_KEY_HEADER, &api_key)
            .json(&request)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                log_entry.duration_ms = start.elapsed().as_millis() as u64;
                log_entry.error = Some(e.to_string());
                let entry = log_entry;
                let _ = tokio::spawn(async move { api_logger::save_api_log(&entry).await });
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
            let entry = log_entry;
            let _ = tokio::spawn(async move { api_logger::save_api_log(&entry).await });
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
            let entry = log_entry;
            let _ = tokio::spawn(async move { api_logger::save_api_log(&entry).await });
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

        let entry = log_entry;
        let _ = tokio::spawn(async move { api_logger::save_api_log(&entry).await });

        Ok(text)
    }

    pub async fn translate(
        &mut self,
        paragraphs: &[String],
        original_indices: &[usize],
        has_subtitle: bool,
        system_prompt: &str,
        unterminated: UnterminatedParagraph,
    ) -> Result<Vec<String>, String> {
        let mut log = None;
        let result = self
            .translate_logged(
                paragraphs,
                original_indices,
                has_subtitle,
                system_prompt,
                unterminated,
                &mut log,
            )
            .await;
        if let Some(entry) = log {
            let _ = tokio::spawn(async move { api_logger::save_api_log(&entry).await });
        }
        result
    }

    /// `translate`, with the API log entry of the request put in `log` instead of saved.
    async fn translate_logged(
        &mut self,
        paragraphs: &[String],
        original_indices: &[usize],
        has_subtitle: bool,
        system_prompt: &str,
        unterminated: UnterminatedParagraph,
        log: &mut Option<ApiLogEntry>,
    ) -> Result<Vec<String>, String> {
        let api_key = self.get_next_api_key()?.to_string();
        let url = format!("{}/models/{}:generateContent", self.api_base, self.model);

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
            .header(API_KEY_HEADER, &api_key)
            .json(&request)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                log_entry.duration_ms = start.elapsed().as_millis() as u64;
                log_entry.error = Some(e.to_string());
                *log = Some(log_entry);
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
            *log = Some(log_entry);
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
            *log = Some(log_entry);
            return Err(format!("Gemini 오류: {}", error.message));
        }

        *log = Some(log_entry);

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

        parse_translated_paragraphs_with(&text, original_indices, has_subtitle, unterminated)
    }

    pub async fn translate_streaming<R: tauri::Runtime>(
        &mut self,
        paragraphs: &[String],
        original_indices: &[usize],
        has_subtitle: bool,
        system_prompt: &str,
        cache_writer: &mut StreamingCacheWriter,
        app_handle: &AppHandle<R>,
    ) -> Result<(Vec<String>, Option<TokenUsage>), String> {
        let api_key = self.get_next_api_key()?.to_string();
        let url = format!(
            "{}/models/{}:streamGenerateContent?alt=sse",
            self.api_base, self.model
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
        let _ = app_handle.emit(
            "debug-api",
            serde_json::json!({
                "type": "request",
                "provider": "gemini",
                "model": &self.model,
                "body": request_json
            }),
        );

        let mut log_entry =
            ApiLogEntry::new("POST", &url, "Gemini", "Gemini", Some(self.model.clone()));
        log_entry.request_body = Some(request_json);

        let start = Instant::now();

        let response = match self
            .client
            .post(&url)
            .header(API_KEY_HEADER, &api_key)
            .json(&request)
            .send()
            .await
        {
            Ok(resp) => resp,
            Err(e) => {
                log_entry.duration_ms = start.elapsed().as_millis() as u64;
                log_entry.error = Some(e.to_string());
                let entry = log_entry;
                let _ = tokio::spawn(async move { api_logger::save_api_log(&entry).await });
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
            let _ = app_handle.emit(
                "debug-api",
                serde_json::json!({
                    "type": "response",
                    "provider": "gemini",
                    "status": status.as_u16(),
                    "body": &error_text
                }),
            );
            log_entry.duration_ms = start.elapsed().as_millis() as u64;
            log_entry.response_body = Some(error_text.clone());
            log_entry.error = Some(format!("HTTP {}", status));
            let entry = log_entry;
            let _ = tokio::spawn(async move { api_logger::save_api_log(&entry).await });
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
                    app_handle,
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
                app_handle,
            )
            .await;
        }

        log_entry.duration_ms = start.elapsed().as_millis() as u64;
        log_entry.response_body = Some(full_text.clone());
        if let Some(ref usage) = final_usage {
            log_entry.input_tokens = Some(usage.input_tokens);
            log_entry.output_tokens = Some(usage.output_tokens);
        }
        let entry = log_entry;
        let _ = tokio::spawn(async move { api_logger::save_api_log(&entry).await });

        let _ = app_handle.emit(
            "debug-api",
            serde_json::json!({
                "type": "response",
                "provider": "gemini",
                "status": 200,
                "body": &full_text
            }),
        );

        let result =
            parse_translated_paragraphs_by_indices(&full_text, original_indices, has_subtitle)?;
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
async fn apply_gemini_delta<R: tauri::Runtime>(
    delta: GeminiStreamDelta,
    full_text: &mut String,
    final_usage: &mut Option<TokenUsage>,
    original_indices: &[usize],
    has_subtitle: bool,
    emitted_indices: &mut std::collections::HashSet<usize>,
    cache_writer: &mut StreamingCacheWriter,
    app_handle: &AppHandle<R>,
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
                cache_writer.cache_completed_chunk(&chunk).await;
                let _ = app_handle.emit("translation-chunk", chunk);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::{GeminiClient, GeminiStreamParser};
    use crate::models::api_log::ApiLogEntry;
    use crate::services::api_logger::save_api_log_with_pool;
    use crate::services::paragraph::UnterminatedParagraph;
    use sqlx::{sqlite::SqlitePoolOptions, Row};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    const TEST_KEY: &str = "AIzaSyTEST-key-0123456789abcdef";

    fn http_response(status_line: &str, extra_header: &str, body: &str) -> String {
        format!(
            "HTTP/1.1 {status_line}\r\ncontent-type: application/json\r\n{extra_header}content-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    /// Answers one request with `response`. The task returns what the client sent.
    async fn serve_once(response: String) -> (String, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("local address"));
        let request = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.expect("accept");
            let mut received = Vec::new();
            let mut buffer = [0u8; 4096];
            loop {
                let read = stream.read(&mut buffer).await.expect("read request");
                received.extend_from_slice(&buffer[..read]);
                let text = String::from_utf8_lossy(&received);
                let complete = text.find("\r\n\r\n").is_some_and(|head_end| {
                    let body_length = text[..head_end]
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    received.len() >= head_end + 4 + body_length
                });
                if complete || read == 0 {
                    break;
                }
            }
            stream
                .write_all(response.as_bytes())
                .await
                .expect("write response");
            let _ = stream.shutdown().await;
            String::from_utf8_lossy(&received).into_owned()
        });
        (base, request)
    }

    fn client_for(api_base: String) -> GeminiClient {
        let mut client = GeminiClient::new(vec![TEST_KEY.to_string()], Some("m".to_string()));
        client.api_base = api_base;
        client
    }

    async fn translate_title(
        client: &mut GeminiClient,
    ) -> (Result<Vec<String>, String>, Option<ApiLogEntry>) {
        let mut log = None;
        let result = client
            .translate_logged(
                &["題".to_string()],
                &[0],
                false,
                "prompt",
                UnterminatedParagraph::Reject,
                &mut log,
            )
            .await;
        (result, log)
    }

    /// Saves `entry` like the client does, and returns every text column of the stored row.
    async fn persisted_log_text(entry: &ApiLogEntry) -> String {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("create sqlite memory pool");
        for migration in [
            include_str!("../db/migrations/002_api_logs.sql"),
            include_str!("../db/migrations/003_api_logs_provider.sql"),
        ] {
            sqlx::raw_sql(migration)
                .execute(&pool)
                .await
                .expect("apply api_logs migration");
        }
        save_api_log_with_pool(&pool, entry)
            .await
            .expect("save log");
        let row = sqlx::query(
            "SELECT path, model, request_body, response_body, error FROM api_logs WHERE id = ?",
        )
        .bind(&entry.id)
        .fetch_one(&pool)
        .await
        .expect("stored log row");
        ["path", "model", "request_body", "response_body", "error"]
            .into_iter()
            .map(|column| row.get::<Option<String>, _>(column).unwrap_or_default())
            .collect::<Vec<_>>()
            .join("\n")
    }

    #[tokio::test]
    async fn a_successful_request_sends_the_key_in_a_header_and_logs_no_key() {
        let body = r#"{"candidates":[{"content":{"parts":[{"text":"<p id=\"title\">제목</p>\n</main>"}]}}],"usageMetadata":{"promptTokenCount":1,"candidatesTokenCount":2}}"#;
        let (base, request) = serve_once(http_response("200 OK", "", body)).await;
        let mut client = client_for(base);

        let (result, log) = translate_title(&mut client).await;

        assert_eq!(result.expect("translation"), vec!["제목".to_string()]);
        let request = request.await.expect("request");
        let request_line = request.lines().next().expect("request line");
        assert!(
            request_line.ends_with("/models/m:generateContent HTTP/1.1"),
            "{request_line}"
        );
        assert!(
            request.contains(&format!("x-goog-api-key: {TEST_KEY}")),
            "the request must still be authenticated"
        );
        let stored = persisted_log_text(&log.expect("log entry")).await;
        assert!(stored.contains("/models/m:generateContent"), "{stored}");
        assert!(!stored.contains(TEST_KEY), "{stored}");
    }

    #[tokio::test]
    async fn an_error_response_logs_no_key() {
        let (base, _request) = serve_once(http_response(
            "400 Bad Request",
            "",
            r#"{"error":{"message":"bad request"}}"#,
        ))
        .await;
        let mut client = client_for(base);

        let (result, log) = translate_title(&mut client).await;

        let error = result.expect_err("error response");
        assert!(error.contains("400"), "{error}");
        assert!(!error.contains(TEST_KEY), "{error}");
        let stored = persisted_log_text(&log.expect("log entry")).await;
        assert!(stored.contains("HTTP 400"), "{stored}");
        assert!(!stored.contains(TEST_KEY), "{stored}");
    }

    #[tokio::test]
    async fn a_transport_failure_logs_and_returns_no_key() {
        // Nothing listens on this address once the listener is dropped.
        let listener = TcpListener::bind("127.0.0.1:0").await.expect("bind");
        let base = format!("http://{}", listener.local_addr().expect("local address"));
        drop(listener);
        let mut client = client_for(base.clone());

        let (result, log) = translate_title(&mut client).await;

        let error = result.expect_err("transport failure");
        assert!(!error.contains(TEST_KEY), "{error}");
        let stored = persisted_log_text(&log.expect("log entry")).await;
        // The transport error prints the request URL. It is stored as it is.
        assert!(stored.contains(&base), "{stored}");
        assert!(!stored.contains(TEST_KEY), "{stored}");
    }

    #[tokio::test]
    async fn a_redirect_is_not_followed_with_the_key_header() {
        let target = TcpListener::bind("127.0.0.1:0").await.expect("bind target");
        let location = format!(
            "location: http://{}/elsewhere\r\n",
            target.local_addr().expect("target address")
        );
        let (base, _request) = serve_once(http_response("302 Found", &location, "")).await;
        let mut client = client_for(base);

        let (result, _log) = translate_title(&mut client).await;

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
}
