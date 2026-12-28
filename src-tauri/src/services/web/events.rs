use crate::commands::{series, translation};
use crate::services::translation_control::{Job, TranslationEvents};
use axum::{
    body::{Body, Bytes},
    http::header,
    response::{IntoResponse, Response},
};
use serde::Serialize;
use serde_json::{json, Value};
use std::convert::Infallible;
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

pub(super) enum Work {
    Chapter(translation::TranslateParagraphsStreamingRequest),
    Batch(series::BatchTranslateRequest),
}

struct WebEvents(mpsc::UnboundedSender<Bytes>);

impl WebEvents {
    fn send(&self, frame: Value) -> Result<(), String> {
        let mut line = frame.to_string();
        line.push('\n');
        self.0
            .send(line.into())
            .map_err(|_| "연결이 끊겼습니다.".into())
    }
}

impl TranslationEvents for WebEvents {
    fn emit<T: Serialize + Clone>(&self, name: &str, payload: T) -> Result<(), String> {
        let payload = match name {
            "translation-chunk"
            | "translation-failed-paragraphs"
            | "translation-complete"
            | "translation-progress"
            | "batch-translation-complete"
            | "chapter-completed" => json!(payload),
            // Provider diagnostics can include credentials, URLs and response bodies.
            "translation-error" => json!({
                "error_type": "translation_error",
                "title": "번역 실패",
                "message": "데스크톱 앱에서 모델 설정과 API 로그를 확인하세요.",
            }),
            _ => return Ok(()),
        };
        self.send(json!({ "event": name, "payload": payload }))
    }
}

pub(super) fn stream(work: Work, job: Job, shutdown: CancellationToken) -> Response {
    let (tx, rx) = mpsc::unbounded_channel();
    let events = WebEvents(tx);
    tokio::spawn(async move {
        let result = tokio::select! {
            biased;
            _ = shutdown.cancelled() => return,
            _ = events.0.closed() => return,
            result = async {
                match work {
                    Work::Chapter(request) => translation::run_streaming_translation(&events, &job, request)
                        .await.map(|result| json!(result)),
                    Work::Batch(request) => series::run_batch_translation(&events, &job, request)
                        .await.map(|()| Value::Null),
                }
            } => result,
        };
        drop(job);
        let _ = events.send(match result {
            Ok(value) => json!({ "result": value }),
            Err(_) => {
                json!({ "error": "번역을 완료할 수 없습니다. 데스크톱 앱의 설정을 확인하세요." })
            }
        });
    });

    let frames = futures::stream::unfold(rx, |mut rx| async move {
        let line = tokio::select! {
            line = rx.recv() => line?,
            _ = tokio::time::sleep(std::time::Duration::from_secs(15)) => Bytes::from_static(b"\n"),
        };
        Some((Ok::<_, Infallible>(line), rx))
    });
    (
        [
            (header::CONTENT_TYPE, "application/x-ndjson"),
            (header::HeaderName::from_static("x-accel-buffering"), "no"),
        ],
        Body::from_stream(frames),
    )
        .into_response()
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::services::translation_control::{Control, Owner, TranslationGate};

    #[tokio::test]
    async fn stopping_before_initialization_reports_one_terminal_event_without_a_provider() {
        let cases = [
            (
                Work::Batch(series::BatchTranslateRequest {
                    site: "syosetu".into(),
                    novel_id: "n1".into(),
                    start_chapter: 1,
                    end_chapter: 2,
                    base_url: String::new(),
                }),
                "batch-translation-complete",
            ),
            (
                Work::Chapter(
                    serde_json::from_value(json!({
                        "site": "syosetu", "novelId": "n1", "paragraphs": ["title", "body"]
                    }))
                    .unwrap(),
                ),
                "translation-complete",
            ),
        ];
        for (work, terminal) in cases {
            let gate = TranslationGate::default();
            let owner = Owner::Browser(uuid::Uuid::new_v4());
            let job = gate.begin(owner).unwrap();
            gate.control(owner, Control::Stop).unwrap();
            let response = stream(work, job, CancellationToken::new());
            let body = axum::body::to_bytes(response.into_body(), 4096)
                .await
                .unwrap();
            let frames: Vec<Value> = serde_json::Deserializer::from_slice(&body)
                .into_iter()
                .collect::<Result<_, _>>()
                .unwrap();
            assert_eq!(frames[0]["event"], terminal);
            assert_eq!(frames[0]["payload"]["stopped"], true);
            assert_eq!(frames[0]["payload"]["success"], false);
            assert_eq!(frames[0]["payload"]["failed_count"], 0);
            assert!(frames[1].get("result").is_some());
            assert_eq!(frames.len(), 2);
            assert!(gate.begin(Owner::Desktop).is_ok());
        }
    }

    #[test]
    fn web_events_are_request_scoped_and_drop_provider_diagnostics() {
        let (tx, mut rx) = mpsc::unbounded_channel();
        let events = WebEvents(tx);
        let (other_tx, mut other_rx) = mpsc::unbounded_channel();
        let _other = WebEvents(other_tx);
        events.emit("debug-api", json!({"body":"private"})).unwrap();
        events
            .emit(
                "translation-error",
                json!({"message":"private", "request_preview":"private"}),
            )
            .unwrap();
        events
            .emit(
                "translation-chunk",
                json!({"paragraph_id":"p-1","text":"한글\n문장"}),
            )
            .unwrap();
        let error = rx.try_recv().unwrap();
        assert!(!std::str::from_utf8(&error).unwrap().contains("private"));
        let chunk = rx.try_recv().unwrap();
        assert_eq!(chunk.iter().filter(|b| **b == b'\n').count(), 1);
        assert_eq!(
            serde_json::from_slice::<Value>(&chunk).unwrap()["payload"]["text"],
            "한글\n문장"
        );
        assert!(rx.try_recv().is_err());
        assert!(other_rx.try_recv().is_err());
    }
}
