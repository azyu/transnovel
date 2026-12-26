//! Whole-chapter translation that emits no frontend events.
//!
//! Used by the next-chapter prefetch. It feeds the translator the same input the
//! interactive flow sends, so the interactive flow later reads the result from the
//! translation cache instead of calling the provider again.

use std::collections::HashMap;
use std::sync::{Arc, Mutex, OnceLock, PoisonError};
use std::time::Duration;

use tokio::sync::Notify;

use crate::commands::parser::fetch_and_persist_chapter;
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

/// Maps each claimed key to the signal that asks its holder to give the claim up.
type InFlightRegistry = Mutex<HashMap<String, Arc<Notify>>>;

/// Keys of the chapters being translated right now, interactively or in the background.
static IN_FLIGHT: OnceLock<InFlightRegistry> = OnceLock::new();

fn in_flight() -> &'static InFlightRegistry {
    IN_FLIGHT.get_or_init(|| Mutex::new(HashMap::new()))
}

struct InFlightClaim<'a> {
    registry: &'a InFlightRegistry,
    key: String,
    cancel: Arc<Notify>,
}

impl InFlightClaim<'_> {
    /// Completes when a waiter that was told to stop asked this holder to give up.
    async fn cancelled(&self) {
        self.cancel.notified().await;
    }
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
    if held.contains_key(key) {
        return None;
    }
    let cancel = Arc::new(Notify::new());
    held.insert(key.to_string(), Arc::clone(&cancel));
    Some(InFlightClaim {
        registry,
        key: key.to_string(),
        cancel,
    })
}

fn request_cancel(registry: &InFlightRegistry, key: &str) {
    if let Some(cancel) = registry
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .get(key)
    {
        // `notify_one` keeps the signal when the holder is not listening yet.
        cancel.notify_one();
    }
}

/// Waits until no other task holds `key`, then holds it until the claim is dropped.
/// When `should_stop` turns true while waiting, this asks the holder to give up and
/// returns `None`. A stalled background translation is then released by the Stop button,
/// so the next attempt can start.
async fn claim_unless_stopped<'a>(
    registry: &'a InFlightRegistry,
    key: &str,
    should_stop: impl Fn() -> bool,
) -> Option<InFlightClaim<'a>> {
    loop {
        if let Some(claim) = try_claim(registry, key) {
            return Some(claim);
        }
        if should_stop() {
            request_cancel(registry, key);
            return None;
        }
        tokio::time::sleep(IN_FLIGHT_POLL_INTERVAL).await;
    }
}

/// Background work has no Stop button, so it always waits for its turn.
async fn claim<'a>(registry: &'a InFlightRegistry, key: &str) -> InFlightClaim<'a> {
    loop {
        if let Some(claim) = claim_unless_stopped(registry, key, || false).await {
            return claim;
        }
    }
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
/// Returns `None` when `should_stop` turns true while waiting; the holder is asked to
/// give up in that case.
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
pub async fn translate_chapter_in_background(url: &str) -> Result<(), String> {
    let registry = in_flight();
    let _url_claim = claim(registry, &url_key(url)).await;
    let fetched = tokio::time::timeout(FETCH_TIMEOUT, fetch_and_persist_chapter(url))
        .await
        .map_err(|_| "원문을 제한 시간 안에 가져오지 못했습니다.".to_string())??;
    let site = fetched.parsed.site.as_str();
    let novel_id = fetched.parsed.novel_id.as_str();
    let chapter_claim = claim(
        registry,
        &chapter_key(site, novel_id, fetched.chapter_number),
    )
    .await;

    let title = fetched.content.title.clone().unwrap_or_default();
    let subtitle = fetched.content.subtitle.clone().unwrap_or_default();
    let body = extract_chapter_paragraphs(&fetched.content.content);

    // The interactive flow sends a subtitle entry only when the chapter has one.
    let has_subtitle = !subtitle.is_empty();
    let texts = chapter_translation_texts(&title, &subtitle, has_subtitle, body);
    let mut translator = TranslatorService::new().await?;
    let translated = tokio::select! {
        result = tokio::time::timeout(
            TRANSLATION_TIMEOUT,
            translator.translate_paragraphs(site, novel_id, &texts, has_subtitle, None),
        ) => result.map_err(|_| "번역이 제한 시간 안에 끝나지 않았습니다.".to_string())??,
        () = chapter_claim.cancelled() => return Err("번역이 취소되었습니다.".to_string()),
    };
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

    fn texts(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| value.to_string()).collect()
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
            let _claim = claim(&registry, "chapter:syosetu:n1:2").await;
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
    async fn a_stopped_waiter_cancels_the_holder() {
        // Without this, a stalled background translation would keep the chapter claimed,
        // and Stop followed by a retry would wait behind it again.
        let registry: &'static InFlightRegistry = Box::leak(Box::default());
        let held = try_claim(registry, "chapter:syosetu:n1:2").expect("claim");
        let granted = claim_unless_stopped(registry, "chapter:syosetu:n1:2", || true).await;
        assert!(granted.is_none());
        tokio::time::timeout(Duration::from_secs(2), held.cancelled())
            .await
            .expect("holder is told to give up");
    }

    #[tokio::test]
    async fn a_holder_is_not_cancelled_without_a_stop() {
        let registry: &'static InFlightRegistry = Box::leak(Box::default());
        let held = try_claim(registry, "chapter:syosetu:n1:2").expect("claim");
        // A waiter that is not stopped, and a stop aimed at another chapter.
        let waiter = tokio::spawn(claim_unless_stopped(
            registry,
            "chapter:syosetu:n1:2",
            || false,
        ));
        assert!(
            claim_unless_stopped(registry, "chapter:syosetu:n1:3", || true)
                .await
                .is_some()
        );
        request_cancel(registry, "chapter:syosetu:n1:4");
        assert!(
            tokio::time::timeout(IN_FLIGHT_POLL_INTERVAL * 2, held.cancelled())
                .await
                .is_err()
        );
        waiter.abort();
    }

    #[tokio::test]
    async fn a_cancel_signal_does_not_reach_the_next_holder_of_the_same_chapter() {
        let registry: &'static InFlightRegistry = Box::leak(Box::default());
        let first = try_claim(registry, "chapter:syosetu:n1:2").expect("claim");
        request_cancel(registry, "chapter:syosetu:n1:2");
        drop(first);
        let second = try_claim(registry, "chapter:syosetu:n1:2").expect("claim after release");
        assert!(
            tokio::time::timeout(IN_FLIGHT_POLL_INTERVAL, second.cancelled())
                .await
                .is_err()
        );
    }
}
