//! Whole-chapter translation that emits no frontend events.
//!
//! Used by the next-chapter prefetch. It feeds the translator the same input the
//! interactive flow sends, so the interactive flow later reads the result from the
//! translation cache instead of calling the provider again.

use std::collections::HashSet;
use std::future::{poll_fn, Future};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::task::Poll;
use std::time::Duration;

use regex::Regex;

use crate::commands::parser::fetch_and_persist_chapter;
use crate::commands::series::stop_request_count;
use crate::db::get_pool;
use crate::services::chapter_persistence::{
    chapter_translation_texts, extract_chapter_paragraphs, persist_translations,
    TranslationCompletion, TranslationPersistenceContext,
};
use crate::services::translator::{build_translation_writes, TranslatorService};

pub const PREFETCH_SETTING_KEY: &str = "prefetch_next_chapter_enabled";

const IN_FLIGHT_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// The source sites and most providers set no timeout of their own. Without these limits
/// a stalled connection would hold its chapter claim until the app is restarted.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const TRANSLATION_TIMEOUT: Duration = Duration::from_secs(600);

type InFlightRegistry = Mutex<HashSet<String>>;

/// Keys of the chapters being translated right now, interactively or in the background.
static IN_FLIGHT: OnceLock<InFlightRegistry> = OnceLock::new();

fn in_flight() -> &'static InFlightRegistry {
    IN_FLIGHT.get_or_init(|| Mutex::new(HashSet::new()))
}

struct InFlightClaim<'a> {
    registry: &'a InFlightRegistry,
    key: String,
}

impl Drop for InFlightClaim<'_> {
    fn drop(&mut self) {
        self.registry
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .remove(&self.key);
    }
}

fn try_claim<'a>(registry: &'a InFlightRegistry, key: &str) -> Option<InFlightClaim<'a>> {
    let mut held = registry.lock().unwrap_or_else(PoisonError::into_inner);
    held.insert(key.to_string()).then(|| InFlightClaim {
        registry,
        key: key.to_string(),
    })
}

/// Waits until no other task holds `key`, then holds it until the claim is dropped.
/// Returns `None` as soon as `should_stop` is true. It is checked before the claim is
/// taken, so work that was stopped is never granted a claim that has just become free.
async fn claim_unless_stopped<'a>(
    registry: &'a InFlightRegistry,
    key: &str,
    should_stop: impl Fn() -> bool,
) -> Option<InFlightClaim<'a>> {
    loop {
        if should_stop() {
            return None;
        }
        if let Some(claim) = try_claim(registry, key) {
            return Some(claim);
        }
        tokio::time::sleep(IN_FLIGHT_POLL_INTERVAL).await;
    }
}

/// The Stop requests counted when a background request arrived. A Stop after that ends
/// the request, also while the request waits for something before it translates.
#[derive(Debug, Clone, Copy)]
pub struct StopMark(u64);

impl StopMark {
    pub fn now() -> Self {
        Self(stop_request_count())
    }

    fn stopped(self) -> bool {
        stop_request_count() != self.0
    }
}

/// Runs `work` until it ends or `should_stop` turns true. The cancellation is
/// cooperative. `should_stop` is checked before and after every step of `work` (before
/// it starts, and each time it continues after a wait), and once per poll interval
/// while the work waits. Work that reads the cache or prepares its request when a Stop
/// arrives is dropped in that step, normally before the HTTP client has a connection to
/// send the request on. A request that is on its way is dropped at the next check.
/// There is no hard time limit: a Stop between a check and the hand-over to the HTTP
/// client is seen only at the next check.
async fn run_unless_stopped<T>(
    should_stop: impl Fn() -> bool,
    work: impl Future<Output = T>,
) -> Option<T> {
    tokio::pin!(work);
    let mut check = tokio::time::interval(IN_FLIGHT_POLL_INTERVAL);
    poll_fn(|context| {
        if should_stop() {
            return Poll::Ready(None);
        }
        if let Poll::Ready(result) = work.as_mut().poll(context) {
            return Poll::Ready(Some(result));
        }
        // A Stop during this step: the step may have prepared a provider request.
        if should_stop() {
            return Poll::Ready(None);
        }
        // Asks for the next check while the work waits.
        while check.poll_tick(context).is_ready() {}
        Poll::Pending
    })
    .await
}

fn chapter_key(site: &str, novel_id: &str, chapter_number: u32) -> String {
    format!("chapter:{site}:{novel_id}:{chapter_number}")
}

fn url_key(url: &str) -> String {
    format!("url:{url}")
}

/// Held by whichever task is translating a chapter. Dropping it lets the next one start.
pub struct ChapterClaim(#[allow(dead_code)] InFlightClaim<'static>);

/// Reserves a chapter for the interactive translation. While a background
/// translation of the same chapter runs, this waits for it, so the caller then reads the
/// result from the cache instead of paying for the same paragraphs twice. A background
/// translation that starts later waits for the returned claim in the same way.
/// Returns `None` when `should_stop` is true. The Stop that makes it true also ends
/// the background translation that holds the chapter.
pub async fn claim_chapter(
    site: &str,
    novel_id: &str,
    chapter_number: u32,
    should_stop: impl Fn() -> bool,
) -> Option<ChapterClaim> {
    claim_unless_stopped(
        in_flight(),
        &chapter_key(site, novel_id, chapter_number),
        should_stop,
    )
    .await
    .map(ChapterClaim)
}

/// `translatable[i]` is false for an entry the translator never sends to the provider:
/// a blank original, or one that the substitution rules reduce to nothing.
fn ensure_complete_translation(translatable: &[bool], translated: &[String]) -> Result<(), String> {
    if translatable.len() != translated.len() {
        return Err(format!(
            "번역 결과가 완전하지 않습니다: 요청 {}개, 응답 {}개",
            translatable.len(),
            translated.len()
        ));
    }
    let missing = translatable
        .iter()
        .zip(translated)
        .filter(|(translatable, translation)| **translatable && translation.trim().is_empty())
        .count();
    if missing > 0 {
        return Err(format!(
            "번역 결과가 완전하지 않습니다: {missing}개 항목이 비어 있습니다."
        ));
    }
    Ok(())
}

/// Fetches the chapter at `url`, translates it, and stores the result. Paragraphs that
/// are in the translation cache are not sent to the provider. Concurrent calls for the
/// same chapter run one after another, so the later call reads the cache.
///
/// A Stop ends every call that was made before it. A call that translates is dropped
/// with its provider request. A call that waits for its chapter, or still fetches, ends
/// before it translates; a running fetch is not interrupted. Otherwise a chapter that
/// the reader stopped would be translated, and paid for, as soon as its claim is free.
///
/// `requested` is the mark of the request. A caller that waits before this call takes
/// the mark before the wait, so that a Stop during the wait counts.
///
/// The error text is safe to show and to log: credentials are removed from it.
pub async fn translate_chapter_in_background(url: &str, requested: StopMark) -> Result<(), String> {
    translate_chapter(url, requested)
        .await
        .map_err(|error| redact_credentials(&error))
}

/// Removes API keys and tokens from an error text. The Gemini client puts the API key in
/// the request URL, and a transport error prints that URL.
pub(crate) fn redact_credentials(text: &str) -> String {
    const REDACTED: &str = "[redacted]";
    let rules = [
        (
            r#"(?i)\b((?:api[_-]?key|key|access_token|refresh_token|id_token|token)=)[^&\s"'<>)]+"#,
            "${1}[redacted]",
        ),
        (r"(?i)\b(bearer\s+)[A-Za-z0-9._~+/=-]+", "${1}[redacted]"),
        (r"\bAIza[0-9A-Za-z_-]{16,}", REDACTED),
        (r"\bsk-[A-Za-z0-9_-]{8,}", REDACTED),
    ];
    let mut redacted = text.to_string();
    for (pattern, replacement) in rules {
        let pattern = Regex::new(pattern).expect("credential pattern is a valid regex");
        redacted = pattern.replace_all(&redacted, replacement).into_owned();
    }
    redacted
}

async fn translate_chapter(url: &str, requested: StopMark) -> Result<(), String> {
    let stopped = || requested.stopped();
    let cancelled = || "번역이 취소되었습니다.".to_string();

    let registry = in_flight();
    let _url_claim = claim_unless_stopped(registry, &url_key(url), stopped)
        .await
        .ok_or_else(cancelled)?;
    let fetched = tokio::time::timeout(FETCH_TIMEOUT, fetch_and_persist_chapter(url))
        .await
        .map_err(|_| "원문을 제한 시간 안에 가져오지 못했습니다.".to_string())??;
    let site = fetched.parsed.site.as_str();
    let novel_id = fetched.parsed.novel_id.as_str();
    let _chapter_claim = claim_unless_stopped(
        registry,
        &chapter_key(site, novel_id, fetched.chapter_number),
        stopped,
    )
    .await
    .ok_or_else(cancelled)?;

    let title = fetched.content.title.clone().unwrap_or_default();
    let subtitle = fetched.content.subtitle.clone().unwrap_or_default();
    let body = extract_chapter_paragraphs(&fetched.content.content);

    // The interactive flow sends a subtitle entry only when the chapter has one.
    let has_subtitle = !subtitle.is_empty();
    let texts = chapter_translation_texts(&title, &subtitle, has_subtitle, body);
    let mut translator = TranslatorService::new().await?;
    // Nobody reads this translation while it arrives. An answer that the provider cut
    // off must fail here instead of being stored as a finished chapter.
    translator.reject_unterminated_paragraphs();
    let translated = run_unless_stopped(
        stopped,
        tokio::time::timeout(
            TRANSLATION_TIMEOUT,
            translator.translate_paragraphs(site, novel_id, &texts, has_subtitle, None),
        ),
    )
    .await
    .ok_or_else(cancelled)?
    .map_err(|_| "번역이 제한 시간 안에 끝나지 않았습니다.".to_string())??;
    let translatable: Vec<bool> = texts
        .iter()
        .map(|text| translator.has_translatable_text(text))
        .collect();
    ensure_complete_translation(&translatable, &translated)?;

    let (mode, writes) = build_translation_writes(&texts, &translated, has_subtitle, None);
    persist_translations(
        TranslationPersistenceContext {
            site,
            novel_id,
            chapter_number: fetched.chapter_number,
            expected_content_hash: &fetched.content_hash,
            model_used: translator.model_name(),
            completion: TranslationCompletion::MarkIfComplete,
        },
        mode,
        &writes,
    )
    .await
}

/// Reads the prefetch toggle. A missing row means the user never turned it on.
pub async fn is_prefetch_enabled() -> Result<bool, String> {
    let value: Option<String> = sqlx::query_scalar("SELECT value FROM settings WHERE key = ?")
        .bind(PREFETCH_SETTING_KEY)
        .fetch_optional(get_pool()?)
        .await
        .map_err(|error| error.to_string())?;
    Ok(value.as_deref() == Some("true"))
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    fn texts(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
    }

    #[test]
    fn credentials_are_redacted_from_error_text() {
        for (text, leaked) in [
            (
                "API 요청 실패: error sending request for url (https://host/v1/models/m:generateContent?key=AIzaSyA-abcdefghijklmnop)",
                "AIzaSyA-abcdefghijklmnop",
            ),
            (
                "error sending request for url (https://host/v1/models/m:streamGenerateContent?alt=sse&key=short-key)",
                "short-key",
            ),
            ("401: Authorization: Bearer eyJhbGciOi.payload.sig rejected", "eyJhbGciOi"),
            ("Incorrect API key provided: sk-proj-abcdef123456", "sk-proj-abcdef123456"),
            ("refresh failed: refresh_token=rt_12345&client_id=app", "rt_12345"),
            ("bad key AIzaSyBcdefghijklmnopqrstu in body", "AIzaSyBcdefghijklmnopqrstu"),
        ] {
            let redacted = redact_credentials(text);
            assert!(!redacted.contains(leaked), "{redacted}");
            assert!(redacted.contains("[redacted]"), "{redacted}");
        }
        // Text without credentials is unchanged, so the log stays useful.
        assert_eq!(
            redact_credentials("HTTP 오류: 503 Service Unavailable"),
            "HTTP 오류: 503 Service Unavailable"
        );
        let redacted = redact_credentials("url (https://host/path?alt=sse&key=abc)");
        assert_eq!(redacted, "url (https://host/path?alt=sse&key=[redacted])");
    }

    #[test]
    fn incomplete_translation_is_rejected() {
        let all = [true, true, true];
        assert!(ensure_complete_translation(&all, &texts(&["번역 제목", "번역1"])).is_err());
        assert!(ensure_complete_translation(&all, &texts(&["번역 제목", "번역1", " "])).is_err());
        assert!(ensure_complete_translation(&all, &texts(&["", "번역1", "번역2"])).is_err());
    }

    #[test]
    fn entries_the_translator_never_sends_do_not_need_a_translation() {
        // A chapter without a title sends a blank first entry, and a substitution rule
        // can delete a whole paragraph. Neither ever gets a translation, so requiring
        // one would make the chapter fail on every attempt.
        ensure_complete_translation(&[false, true, false], &texts(&["", "번역1", ""]))
            .expect("skipped entries need no translation");
    }

    #[test]
    fn a_claim_excludes_the_same_key_until_it_is_dropped() {
        let registry = InFlightRegistry::default();
        let first = try_claim(&registry, "chapter:syosetu:n1:2").expect("first claim");
        assert!(try_claim(&registry, "chapter:syosetu:n1:2").is_none());
        // Another chapter, or the same number on another site, is independent.
        assert!(try_claim(&registry, "chapter:syosetu:n1:3").is_some());
        assert!(try_claim(&registry, "chapter:nocturne:n1:2").is_some());
        drop(first);
        assert!(try_claim(&registry, "chapter:syosetu:n1:2").is_some());
    }

    #[tokio::test]
    async fn a_failed_translation_releases_its_claim() {
        // A leaked claim would make every later request for the chapter wait forever.
        let registry = InFlightRegistry::default();
        let result: Result<(), String> = async {
            let _claim = claim_unless_stopped(&registry, "chapter:syosetu:n1:2", || false).await;
            Err("provider failed".to_string())
        }
        .await;
        assert!(result.is_err());
        assert!(try_claim(&registry, "chapter:syosetu:n1:2").is_some());
    }

    #[tokio::test]
    async fn a_waiting_claim_is_granted_when_the_holder_finishes() {
        let registry: &'static InFlightRegistry = Box::leak(Box::default());
        let held = try_claim(registry, "chapter:syosetu:n1:2").expect("claim");
        let waiter = tokio::spawn(claim_unless_stopped(
            registry,
            "chapter:syosetu:n1:2",
            || false,
        ));
        tokio::time::sleep(IN_FLIGHT_POLL_INTERVAL / 2).await;
        assert!(!waiter.is_finished());
        drop(held);
        let granted = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter ends after release")
            .expect("waiter task");
        assert!(granted.is_some());
        // The waiter now holds the chapter, so a third task has to wait in turn.
        assert!(try_claim(registry, "chapter:syosetu:n1:2").is_none());
    }

    #[tokio::test]
    async fn a_waiting_claim_gives_up_when_a_stop_is_requested() {
        // The interactive Stop button must not hang behind a background translation.
        let registry: &'static InFlightRegistry = Box::leak(Box::default());
        let _held = try_claim(registry, "chapter:syosetu:n1:2").expect("claim");
        let stop = Arc::new(AtomicBool::new(false));
        let stop_flag = Arc::clone(&stop);
        let waiter = tokio::spawn(claim_unless_stopped(
            registry,
            "chapter:syosetu:n1:2",
            move || stop_flag.load(Ordering::SeqCst),
        ));
        stop.store(true, Ordering::SeqCst);
        let granted = tokio::time::timeout(Duration::from_secs(2), waiter)
            .await
            .expect("waiter ends after stop")
            .expect("waiter task");
        assert!(granted.is_none());
        // Giving up must not release the holder's claim.
        assert!(try_claim(registry, "chapter:syosetu:n1:2").is_none());
    }

    #[tokio::test]
    async fn a_stopped_request_is_not_granted_a_claim_that_became_free() {
        // The reader stops a chapter while its prefetch waits behind it, or while the
        // prefetch still fetches. The claim is free afterwards, and the prefetch must
        // not take it and translate the chapter that was just stopped.
        let registry = InFlightRegistry::default();
        let granted = claim_unless_stopped(&registry, "chapter:syosetu:n1:2", || true).await;
        assert!(granted.is_none());
        assert!(try_claim(&registry, "chapter:syosetu:n1:2").is_some());
    }

    #[tokio::test]
    async fn work_does_not_start_after_a_stop() {
        // Polling the work is what sends the provider request.
        let started = AtomicBool::new(false);
        let result = run_unless_stopped(|| true, async {
            started.store(true, Ordering::SeqCst);
        })
        .await;
        assert!(result.is_none());
        assert!(!started.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn a_stop_ends_work_that_runs() {
        let stop = AtomicBool::new(false);
        let work = async {
            stop.store(true, Ordering::SeqCst);
            tokio::time::sleep(Duration::from_secs(30)).await;
        };
        let result = tokio::time::timeout(
            Duration::from_secs(2),
            run_unless_stopped(|| stop.load(Ordering::SeqCst), work),
        )
        .await
        .expect("the work ends soon after the stop");
        assert!(result.is_none());
    }

    #[tokio::test]
    async fn work_that_waits_when_a_stop_arrives_does_not_take_its_next_step() {
        // The first step stands for the cache lookup, the second for the provider request.
        // The stop arrives during the lookup, and the lookup ends before the next timed
        // check.
        let stop = AtomicBool::new(false);
        let lookup = tokio::sync::Notify::new();
        let sent = AtomicBool::new(false);
        let work = async {
            lookup.notified().await;
            sent.store(true, Ordering::SeqCst);
        };
        let reader = async {
            tokio::time::sleep(Duration::from_millis(20)).await;
            stop.store(true, Ordering::SeqCst);
            lookup.notify_one();
        };
        let (result, ()) = tokio::join!(
            run_unless_stopped(|| stop.load(Ordering::SeqCst), work),
            reader
        );
        assert!(result.is_none());
        assert!(!sent.load(Ordering::SeqCst));
    }

    #[tokio::test]
    async fn work_is_dropped_in_the_step_during_which_a_stop_arrives() {
        // The step stands for the preparation of a provider request. The stop arrives
        // while it runs, and the work then waits, as a request waits for its connection.
        let stop = AtomicBool::new(false);
        let work = async {
            stop.store(true, Ordering::SeqCst);
            std::future::pending::<()>().await;
        };
        let guarded = run_unless_stopped(|| stop.load(Ordering::SeqCst), work);
        tokio::pin!(guarded);
        // One step is enough: no later check is needed to end the work.
        let mut context = std::task::Context::from_waker(std::task::Waker::noop());
        assert_eq!(guarded.as_mut().poll(&mut context), Poll::Ready(None));
    }

    #[tokio::test]
    async fn work_runs_to_its_end_without_a_stop() {
        let result = run_unless_stopped(|| false, async {
            tokio::time::sleep(IN_FLIGHT_POLL_INTERVAL * 2).await;
            "done"
        })
        .await;
        assert_eq!(result, Some("done"));
    }
}
