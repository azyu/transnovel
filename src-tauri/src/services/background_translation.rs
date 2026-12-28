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
use sqlx::{Pool, Sqlite};
use tokio::sync::{RwLock, RwLockReadGuard, RwLockWriteGuard};

use crate::commands::parser::{fetch_chapter, FetchFor, FetchedChapter};
use crate::db::get_pool;
use crate::models::novel::ChapterContent;
use crate::parsers::ParsedUrl;
use crate::services::cache::cache_translations_with_pool;
use crate::services::chapter_persistence::{
    chapter_content_hash, chapter_for_translation, chapter_translation_texts,
    ensure_fetched_chapter_is_current_with_pool, extract_chapter_paragraphs,
    get_persisted_chapter_with_pool, is_chapter_completed_with_pool,
    store_fetched_chapter_translation_with_pool, stored_chapter_revisions, ChapterIdentity,
    ChapterUpsert, FetchedChapterTranslation, StoredRevisions,
};
use crate::services::translation_control::{Control, Owner, TranslationGate};
use crate::services::translator::{build_translation_writes, CacheWrite, TranslatorService};

pub const PREFETCH_SETTING_KEY: &str = "prefetch_next_chapter_enabled";

const IN_FLIGHT_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// The source sites and most providers set no timeout of their own. Without these limits
/// a stalled connection would hold its chapter claim until the app is restarted.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const TRANSLATION_TIMEOUT: Duration = Duration::from_secs(600);
const WRITE_ATTEMPTS: u32 = 3;
const URL_KEY_PREFIX: &str = "url:";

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

/// Ends background work. The count goes up once for each Stop, and once for each
/// deletion of stored translations: a cache clear, a reset, or a dictionary change that
/// drops the cache of a work.
///
/// Background work reads the count when it is requested and holds a read guard while it
/// stores its result. An end takes the write guard. A result is therefore stored
/// completely before an end, or not at all. A deletion keeps the write guard until it
/// returns, so no background work starts or stores anything while it deletes.
pub(crate) struct EndSignal(RwLock<u64>);

static BACKGROUND_END: EndSignal = EndSignal(RwLock::const_new(0));

/// Keeps background work from starting and from storing until it is dropped.
#[must_use]
pub(crate) struct BackgroundEnd(#[allow(dead_code)] RwLockWriteGuard<'static, u64>);

impl EndSignal {
    async fn mark(&'static self) -> StopMark {
        StopMark {
            signal: self,
            count: *self.0.read().await,
        }
    }

    async fn end(&'static self) -> BackgroundEnd {
        let mut count = self.0.write().await;
        *count += 1;
        BackgroundEnd(count)
    }

    async fn stop_job(
        &'static self,
        gate: &TranslationGate,
        owner: Owner,
    ) -> Result<(), &'static str> {
        let stopped = gate.control(owner, Control::Stop);
        // The desktop window requests every background translation, so its Stop always
        // ends them. A browser client ends them only with the Stop of its own job.
        if stopped.is_ok() || owner == Owner::Desktop {
            // In a task of its own: the browser client can disconnect while its Stop
            // waits for a result that is being stored, and the end must still happen.
            let _ = tokio::spawn(async move { drop(self.end().await) }).await;
        }
        stopped
    }
}

/// Ends the background translations that were requested before this call. It first
/// waits for a result that is being stored. A deletion of stored translations keeps the
/// returned guard until it has deleted; a Stop drops it at once.
pub(crate) async fn end_background_translations() -> BackgroundEnd {
    BACKGROUND_END.end().await
}

/// The Stop of the desktop and of the browser client. Stops the job of `owner`. A Stop
/// that stops a job, and every Stop of the desktop window, also ends the background
/// translations that were requested before: the job can be waiting for one of them,
/// and that one must not go on to translate the chapter that the reader stopped.
pub(crate) async fn stop_job(gate: &TranslationGate, owner: Owner) -> Result<(), &'static str> {
    BACKGROUND_END.stop_job(gate, owner).await
}

/// The count of the end signal when a background request arrived. An end after that
/// ends the request, also while the request waits for something before it translates.
#[derive(Clone, Copy)]
pub struct StopMark {
    signal: &'static EndSignal,
    count: u64,
}

impl StopMark {
    /// Waits while stored translations are deleted, so the request starts after that.
    pub async fn now() -> Self {
        BACKGROUND_END.mark().await
    }

    /// An end that is in progress, or waits for its turn, counts as well.
    pub(crate) fn stopped(self) -> bool {
        self.signal
            .0
            .try_read()
            .map_or(true, |count| *count != self.count)
    }

    /// Returns `None` after an end. Otherwise no end happens until the guard is dropped.
    pub(crate) async fn hold(self) -> Option<RwLockReadGuard<'static, u64>> {
        let count = self.signal.0.read().await;
        (*count == self.count).then_some(count)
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

/// `chapter` is a `ChapterIdentity`: a refresh can change the number of an episode while a
/// task holds it.
fn chapter_key(site: &str, novel_id: &str, chapter: impl std::fmt::Display) -> String {
    format!("chapter:{site}:{novel_id}:{chapter}")
}

fn url_key(url: &str) -> String {
    format!("{URL_KEY_PREFIX}{url}")
}

/// Whether a background translation runs in this process, also one that was ended and has
/// not returned yet. Only background work claims a URL.
pub(crate) fn is_background_translation_running() -> bool {
    in_flight()
        .lock()
        .unwrap_or_else(PoisonError::into_inner)
        .iter()
        .any(|key| key.starts_with(URL_KEY_PREFIX))
}

/// Held by whichever task is translating a chapter. Dropping it lets the next one start.
pub struct ChapterClaim(#[allow(dead_code)] InFlightClaim<'static>);

/// Reserves a chapter for the interactive translation. While a background
/// translation of the same chapter runs, this waits for it, so the caller then reads the
/// result from the cache instead of paying for the same paragraphs twice. A background
/// translation that starts later waits for the returned claim in the same way.
/// Returns `None` when `should_stop` is true. The Stop that makes it true also ends
/// the background translation that holds the chapter.
///
/// Then checks that the stored source of the chapter is still the revision
/// `content_hash`, which the caller read before the wait. The task that held the chapter
/// can have stored a newer source. A translation of the older text would be paid for,
/// and the write of it would be refused.
pub async fn claim_chapter_revision(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
    chapter_number: u32,
    episode_id: Option<&str>,
    content_hash: &str,
    should_stop: impl Fn() -> bool,
) -> Result<Option<ChapterClaim>, String> {
    let chapter = ChapterIdentity::new(site, chapter_number, episode_id);
    let Some(claim) = claim_chapter(site, novel_id, &chapter, should_stop).await else {
        return Ok(None);
    };
    let stored = chapter_for_translation(pool, site, novel_id, chapter_number, episode_id).await?;
    if !stored.is_some_and(|chapter| chapter.content_hash == content_hash) {
        return Err("챕터 원문이 변경되어 번역을 시작하지 않았습니다.".to_string());
    }
    Ok(Some(claim))
}

/// Reserves a fetched chapter for the batch translation, which selected the chapter
/// before the wait. Returns `None` when nothing is left to translate: `should_stop` is
/// true, or the chapter is completed with the text of `source`. A chapter that is
/// completed with another text does not count: its translation does not cover `source`.
/// Fails when another source was stored after `before_fetch` was read, because it is
/// then unclear which of the two is the newer one.
pub(crate) async fn claim_unfinished_chapter(
    pool: &Pool<Sqlite>,
    source: ChapterUpsert<'_>,
    before_fetch: &StoredRevisions,
    should_stop: impl Fn() -> bool,
) -> Result<Option<ChapterClaim>, String> {
    let (site, novel_id, chapter_number) = (source.site, source.novel_id, source.chapter_number);
    let Some(claim) = claim_chapter(site, novel_id, &source.identity(), should_stop).await else {
        return Ok(None);
    };
    ensure_fetched_chapter_is_current_with_pool(pool, source, before_fetch).await?;
    let fetched = chapter_content_hash(source.title, source.subtitle, source.original_content);
    let stored = get_persisted_chapter_with_pool(pool, site, novel_id, chapter_number).await?;
    let is_same_text = stored.is_some_and(|chapter| chapter.content_hash == fetched);
    if is_same_text && is_chapter_completed_with_pool(pool, site, novel_id, chapter_number).await? {
        return Ok(None);
    }
    Ok(Some(claim))
}

async fn claim_chapter(
    site: &str,
    novel_id: &str,
    chapter: &ChapterIdentity,
    should_stop: impl Fn() -> bool,
) -> Option<ChapterClaim> {
    claim_unless_stopped(
        in_flight(),
        &chapter_key(site, novel_id, chapter),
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
/// Nothing of the chapter is stored before the translation is complete: not the fetched
/// source, not the title that came with it. A call that fails or is ended therefore leaves
/// the chapter as it was, with the translation it had. The fetch of a Kakuyomu episode does
/// store the catalog of the work, as every read of that catalog does.
///
/// Returns whether the chapter is now stored as a completed chapter. That is false for
/// a chapter with a body paragraph that the substitution rules reduce to nothing: its
/// translations are cached and stored, but the chapter does not count as completed.
///
/// A Stop ends every call that was made before it. A call that fetches or translates is
/// dropped with its request. A call that waits for its chapter ends before it translates.
/// Otherwise a chapter that the reader stopped would be translated, and paid
/// for, as soon as its claim is free. A deletion of stored translations ends the call
/// in the same way, so that the call cannot write again what was deleted.
///
/// `requested` is the mark of the request. A caller that waits before this call takes
/// the mark before the wait, so that a Stop during the wait counts.
///
/// The caller holds a `work_lease::WorkLease` until this returns.
///
/// The error text is safe to show and to log: credentials are removed from it.
pub async fn translate_chapter_in_background(
    url: &str,
    requested: StopMark,
) -> Result<bool, String> {
    translate_chapter(url, requested)
        .await
        .map_err(|error| redact_credentials(&error))
}

/// Removes API keys and tokens from an error text. A transport error prints the request
/// URL, and a provider can put a credential there or repeat one in its answer.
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

async fn translate_chapter(url: &str, requested: StopMark) -> Result<bool, String> {
    let stopped = || requested.stopped();
    let cancelled = || "번역이 취소되었습니다.".to_string();

    let registry = in_flight();
    let _url_claim = claim_unless_stopped(registry, &url_key(url), stopped)
        .await
        .ok_or_else(cancelled)?;
    // Read before the fetch. A source that another task stores while this fetch runs is
    // newer than the one this fetch returns, and must not be replaced by it.
    let requested_chapter = ParsedUrl::from_url(url).ok_or("지원하지 않는 URL 형식입니다.")?;
    let before_fetch =
        stored_chapter_revisions(&requested_chapter.site, &requested_chapter.novel_id).await?;
    let fetched = run_unless_stopped(
        stopped,
        tokio::time::timeout(FETCH_TIMEOUT, fetch_chapter(url, FetchFor::Background)),
    )
    .await
    .ok_or_else(cancelled)?
    .map_err(|_| "원문을 제한 시간 안에 가져오지 못했습니다.".to_string())??;
    let site = fetched.parsed.site.as_str();
    let novel_id = fetched.parsed.novel_id.as_str();
    let _chapter_claim = claim_unless_stopped(
        registry,
        &chapter_key(site, novel_id, fetched.as_upsert().identity()),
        stopped,
    )
    .await
    .ok_or_else(cancelled)?;
    // The check of the store step, made before the translation is paid for. While this
    // call waited, the reader can have stored and translated a newer revision.
    ensure_fetched_chapter_is_current_with_pool(get_pool()?, fetched.as_upsert(), &before_fetch)
        .await?;

    let (texts, has_subtitle) = chapter_texts(&fetched.content)?;
    // It can wait for a token refresh, and Reset All holds that lock while it waits for this.
    let mut translator = run_unless_stopped(stopped, TranslatorService::new())
        .await
        .ok_or_else(cancelled)??;
    let (translated, cache_write) = run_unless_stopped(
        stopped,
        tokio::time::timeout(
            TRANSLATION_TIMEOUT,
            translator.translate_paragraphs_without_caching(
                site,
                novel_id,
                &texts,
                has_subtitle,
                None,
            ),
        ),
    )
    .await
    .ok_or_else(cancelled)?
    .map_err(|_| "번역이 제한 시간 안에 끝나지 않았습니다.".to_string())??;
    let translatable: Vec<bool> = texts
        .iter()
        .map(|text| translator.has_translatable_text(text))
        .collect();

    store_translation(
        get_pool()?,
        requested,
        FinishedTranslation {
            source: &fetched,
            before_fetch: &before_fetch,
            model_used: translator.model_name(),
            texts: &texts,
            translated: &translated,
            translatable: &translatable,
            has_subtitle,
            cache_write: cache_write.as_ref(),
        },
    )
    .await?
    .ok_or_else(cancelled)
}

/// The texts that the background and the batch translation of `content` send, and whether
/// they have a subtitle entry. The interactive flow sends the same, so it reads their
/// results from the cache. A chapter without a body paragraph is an error. A parser can find the
/// body element of a page and still return no paragraph, and a store of that would
/// replace the stored chapter, delete its translations, and mark the chapter as completed.
pub(crate) fn chapter_texts(content: &ChapterContent) -> Result<(Vec<String>, bool), String> {
    let body = extract_chapter_paragraphs(&content.content);
    if body.is_empty() {
        return Err("챕터 본문이 비어 있어 미리 번역하지 않았습니다.".to_string());
    }
    let title = content.title.clone().unwrap_or_default();
    let subtitle = content.subtitle.clone().unwrap_or_default();
    // The interactive flow sends a subtitle entry only when the chapter has one.
    let has_subtitle = !subtitle.is_empty();
    let texts = chapter_translation_texts(&title, &subtitle, has_subtitle, body);
    Ok((texts, has_subtitle))
}

struct FinishedTranslation<'a> {
    source: &'a FetchedChapter,
    /// The revisions that were stored when the fetch of `source` began.
    before_fetch: &'a StoredRevisions,
    model_used: &'a str,
    texts: &'a [String],
    translated: &'a [String],
    translatable: &'a [bool],
    has_subtitle: bool,
    cache_write: Option<&'a CacheWrite>,
}

/// Stores a finished translation: the translation cache, which is what the interactive
/// flow reads, and then, in one transaction, the fetched source, the title of the work,
/// and the translations of the chapter with its completion marker. Returns `None`, with
/// nothing stored, when the work was ended. Otherwise returns whether the chapter is now
/// marked as completed.
///
/// An end of the background work waits until this has returned. A Stop or a deletion
/// therefore never finds a changed source without its translation, or a part of a
/// translation that a deletion has just removed.
///
/// The cache is written first, and a cache write that fails is an error. So the source
/// of a chapter is replaced only when the new translation can be read back, and a
/// chapter is never marked as completed while it cannot.
async fn store_translation(
    pool: &Pool<Sqlite>,
    requested: StopMark,
    finished: FinishedTranslation<'_>,
) -> Result<Option<bool>, String> {
    let Some(_not_ended) = requested.hold().await else {
        return Ok(None);
    };
    if let Some(cache_write) = finished.cache_write {
        with_write_retries(|| {
            cache_translations_with_pool(pool, &cache_write.context, &cache_write.pairs)
        })
        .await
        .map_err(|error| format!("번역 결과를 캐시에 저장하지 못했습니다: {error}"))?;
    }
    ensure_complete_translation(finished.translatable, finished.translated)?;

    let (mode, writes) = build_translation_writes(
        finished.texts,
        finished.translated,
        finished.has_subtitle,
        None,
        finished.translatable,
    );
    store_fetched_chapter_translation_with_pool(
        pool,
        FetchedChapterTranslation {
            source: finished.source.as_upsert(),
            kakuyomu: finished.source.kakuyomu,
            before_fetch: finished.before_fetch,
            novel_title: finished.source.content.novel_title.as_deref(),
            model_used: finished.model_used,
            mode,
            writes: &writes,
        },
    )
    .await
    .map(Some)
}

/// Runs `write` again when it fails, `WRITE_ATTEMPTS` times at most. What it stores is
/// paid for already, and another write costs nothing.
async fn with_write_retries<T, F>(mut write: impl FnMut() -> F) -> Result<T, String>
where
    F: Future<Output = Result<T, String>>,
{
    let mut attempt = 1;
    loop {
        match write().await {
            Err(_) if attempt < WRITE_ATTEMPTS => {
                attempt += 1;
                tokio::time::sleep(IN_FLIGHT_POLL_INTERVAL).await;
            }
            result => return result,
        }
    }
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

    use crate::services::cache::TranslationCacheContext;
    use crate::services::chapter_persistence::{
        persist_translations_with_pool, stored_chapter_revisions_with_pool,
        upsert_chapter_with_pool, PersistedChapter, TranslationCompletion,
        TranslationPersistenceContext, TranslationWrite, TranslationWriteMode,
    };
    use crate::services::novel_metadata::upsert_novel_metadata_with_pool;
    use std::sync::atomic::AtomicU32;

    /// An end signal of its own, so that the tests that run at the same time and end
    /// the background work of the app do not end the work of this test.
    fn end_signal() -> &'static EndSignal {
        Box::leak(Box::new(EndSignal(RwLock::const_new(0))))
    }

    #[tokio::test]
    async fn a_stop_ends_the_background_work_that_was_requested_before_it() {
        // A signal of its own: other tests end the shared one at any time.
        let signal = end_signal();
        let gate = TranslationGate::default();
        let job = gate.begin(Owner::Desktop).expect("begin the job");
        let requested = signal.mark().await;

        assert_eq!(signal.stop_job(&gate, Owner::Desktop).await, Ok(()));

        assert!(gate.stopped());
        assert!(requested.stopped());

        // Without a job the Stop reports that, and still ends the background work.
        drop(job);
        let requested = signal.mark().await;
        assert!(signal.stop_job(&gate, Owner::Desktop).await.is_err());
        assert!(requested.stopped());
    }

    #[cfg(desktop)]
    #[tokio::test]
    async fn a_browser_stop_ends_the_background_work_only_with_a_job_of_its_own() {
        let signal = end_signal();
        let gate = TranslationGate::default();
        let browser = Owner::Browser(uuid::Uuid::new_v4());
        let other_tab = Owner::Browser(uuid::Uuid::new_v4());
        let requested = signal.mark().await;

        // No job runs: the Stop of a stale tab is rejected and ends nothing.
        assert!(signal.stop_job(&gate, other_tab).await.is_err());
        assert!(!requested.stopped());

        // The job of another client runs.
        let job = gate.begin(browser).expect("begin the job");
        assert!(signal.stop_job(&gate, other_tab).await.is_err());
        assert!(!gate.stopped());
        assert!(!requested.stopped());

        // The owner stops its job, which can be waiting behind a background translation.
        assert_eq!(signal.stop_job(&gate, browser).await, Ok(()));
        assert!(gate.stopped());
        assert!(requested.stopped());
        drop(job);
    }

    #[tokio::test]
    async fn a_stop_whose_caller_goes_away_still_ends_the_background_work() {
        let signal = end_signal();
        let gate = TranslationGate::default();
        let _job = gate.begin(Owner::Desktop).expect("begin the job");
        let requested = signal.mark().await;
        // A result is being stored, so the Stop has to wait.
        let storing = requested.hold().await.expect("not ended yet");

        // The browser client disconnects: its request is dropped while it waits.
        let stop = signal.stop_job(&gate, Owner::Desktop);
        assert!(tokio::time::timeout(Duration::from_millis(50), stop)
            .await
            .is_err());
        drop(storing);

        let ended = tokio::time::timeout(Duration::from_secs(5), async {
            while requested.hold().await.is_some() {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await;
        assert!(ended.is_ok(), "the background work was not ended");
    }

    async fn empty_pool() -> Pool<Sqlite> {
        crate::db::open_test_database("sqlite::memory:").await
    }

    /// The chapter `syosetu/n1234/1` of the work `작품` as its site returns it: the
    /// title `題` and the body paragraphs of `original_content`.
    fn fetched(original_content: &str) -> FetchedChapter {
        FetchedChapter {
            parsed: ParsedUrl {
                site: "syosetu".to_string(),
                novel_id: "n1234".to_string(),
                chapter: Some(1),
            },
            content: ChapterContent {
                title: Some("題".to_string()),
                subtitle: None,
                content: original_content.to_string(),
                author_note: None,
                prev_url: None,
                next_url: None,
                novel_title: Some("작품".to_string()),
                chapter_number: Some(1),
            },
            chapter_number: 1,
            chapter_url: "https://example.invalid/1".to_string(),
            kakuyomu: None,
        }
    }

    /// Stores `source` with one translation for each body paragraph, as a reader does
    /// who opens the chapter and translates it.
    async fn store_completed(pool: &Pool<Sqlite>, source: &FetchedChapter, body: &[(&str, &str)]) {
        upsert_novel_metadata_with_pool(pool, "syosetu", "n1234", Some("작품"), None, None)
            .await
            .expect("insert novel");
        let chapter = upsert_chapter_with_pool(pool, source.as_upsert())
            .await
            .expect("insert chapter");
        let writes: Vec<TranslationWrite> = body
            .iter()
            .enumerate()
            .map(|(index, (original, text))| TranslationWrite::success(index, original, text))
            .collect();
        let completed = persist_translations_with_pool(
            pool,
            TranslationPersistenceContext {
                site: "syosetu",
                novel_id: "n1234",
                chapter_number: 1,
                expected_content_hash: &chapter.content_hash,
                model_used: "model",
                completion: TranslationCompletion::MarkIfComplete,
            },
            TranslationWriteMode::Full {
                body_length: body.len(),
            },
            &writes,
        )
        .await
        .expect("persist translations");
        assert!(completed);
    }

    async fn stored_chapter(pool: &Pool<Sqlite>) -> PersistedChapter {
        get_persisted_chapter_with_pool(pool, "syosetu", "n1234", 1)
            .await
            .expect("read chapter")
            .expect("chapter exists")
    }

    async fn stored_revisions(pool: &Pool<Sqlite>) -> StoredRevisions {
        stored_chapter_revisions_with_pool(pool, "syosetu", "n1234")
            .await
            .expect("read stored revisions")
    }

    /// The translation of a chapter with the title `題`, as the background flow holds it
    /// after the provider answered. `body` pairs each body paragraph with its
    /// translation; an empty translation is a paragraph that was never sent.
    struct Translated {
        texts: Vec<String>,
        translated: Vec<String>,
        translatable: Vec<bool>,
        cache_write: CacheWrite,
    }

    fn translated(body: &[(&str, &str)]) -> Translated {
        let mut entries = vec![("題", "제목")];
        entries.extend_from_slice(body);
        Translated {
            texts: entries.iter().map(|(text, _)| text.to_string()).collect(),
            translated: entries.iter().map(|(_, text)| text.to_string()).collect(),
            translatable: entries.iter().map(|(_, text)| !text.is_empty()).collect(),
            cache_write: CacheWrite {
                context: TranslationCacheContext::new("syosetu", "n1234", "fingerprint"),
                pairs: entries
                    .iter()
                    .filter(|(_, text)| !text.is_empty())
                    .map(|(original, text)| (original.to_string(), text.to_string()))
                    .collect(),
            },
        }
    }

    async fn store(
        pool: &Pool<Sqlite>,
        requested: StopMark,
        source: &FetchedChapter,
        before_fetch: &StoredRevisions,
        translation: &Translated,
    ) -> Result<Option<bool>, String> {
        store_translation(
            pool,
            requested,
            FinishedTranslation {
                source,
                before_fetch,
                model_used: "model",
                texts: &translation.texts,
                translated: &translation.translated,
                translatable: &translation.translatable,
                has_subtitle: false,
                cache_write: Some(&translation.cache_write),
            },
        )
        .await
    }

    async fn row_count(pool: &Pool<Sqlite>, table: &str) -> i64 {
        sqlx::query_scalar(sqlx::AssertSqlSafe(format!("SELECT COUNT(*) FROM {table}")))
            .fetch_one(pool)
            .await
            .expect("count rows")
    }

    async fn novel_title(pool: &Pool<Sqlite>) -> Option<String> {
        sqlx::query_scalar("SELECT title FROM novels WHERE site = 'syosetu' AND novel_id = 'n1234'")
            .fetch_one(pool)
            .await
            .expect("read the title of the work")
    }

    #[test]
    fn a_chapter_without_a_body_paragraph_is_not_translated_in_the_background() {
        // A parser found the body element of the page, but no paragraph with text in it.
        for body in ["", "<div></div>", "<p> </p><p></p>"] {
            let error = chapter_texts(&fetched(body).content)
                .expect_err("a chapter without a body must not be translated");
            assert!(error.contains("본문이 비어"), "{body:?}: {error}");
        }

        // A subtitle is not a body paragraph.
        let with_subtitle = ChapterContent {
            subtitle: Some("副題".to_string()),
            ..fetched("").content
        };
        assert!(chapter_texts(&with_subtitle).is_err());
    }

    #[test]
    fn the_texts_of_a_chapter_are_its_title_its_subtitle_and_its_body() {
        let texts = |texts: &[&str]| {
            texts
                .iter()
                .map(|text| text.to_string())
                .collect::<Vec<_>>()
        };

        assert_eq!(
            chapter_texts(&fetched("<p>本文</p>").content),
            Ok((texts(&["題", "本文"]), false))
        );
        let with_subtitle = ChapterContent {
            subtitle: Some("副題".to_string()),
            ..fetched("<p>本文</p>").content
        };
        assert_eq!(
            chapter_texts(&with_subtitle),
            Ok((texts(&["題", "副題", "本文"]), true))
        );
    }

    #[tokio::test]
    async fn a_finished_translation_stores_its_source_and_marks_the_chapter_as_completed() {
        // The chapter was never opened: neither it nor its work is stored.
        let pool = empty_pool().await;
        let requested = end_signal().mark().await;
        let source = fetched("<p>本文</p>");

        let stored = store(
            &pool,
            requested,
            &source,
            &StoredRevisions::new(),
            &translated(&[("本文", "본문")]),
        )
        .await;

        assert_eq!(stored, Ok(Some(true)));
        assert_eq!(novel_title(&pool).await.as_deref(), Some("작품"));
        assert_eq!(row_count(&pool, "translation_cache").await, 2);
        assert_eq!(stored_chapter(&pool).await.translations.len(), 1);
        assert_eq!(row_count(&pool, "completed_chapters").await, 1);
    }

    #[tokio::test]
    async fn a_chapter_with_a_paragraph_that_is_never_sent_is_not_reported_as_completed() {
        // The substitution rules reduce the paragraph `広告` to nothing. The chapter
        // store counts a chapter as completed only when every body paragraph has a
        // translation, so the result must say the same.
        let pool = empty_pool().await;
        let requested = end_signal().mark().await;
        let source = fetched("<p>広告</p><p>本文</p>");

        let stored = store(
            &pool,
            requested,
            &source,
            &StoredRevisions::new(),
            &translated(&[("広告", ""), ("本文", "본문")]),
        )
        .await;

        assert_eq!(stored, Ok(Some(false)));
        assert_eq!(row_count(&pool, "translation_cache").await, 2);
        assert_eq!(row_count(&pool, "translations").await, 1);
        assert_eq!(row_count(&pool, "completed_chapters").await, 0);
    }

    #[tokio::test]
    async fn a_translation_of_the_paragraph_from_before_its_rule_does_not_complete_the_chapter() {
        // The chapter was translated completely before the rule for `広告` existed, and
        // the cache was cleared since. The row of `広告` is still stored.
        let pool = empty_pool().await;
        let source = fetched("<p>広告</p><p>本文</p>");
        store_completed(&pool, &source, &[("広告", "광고"), ("本文", "본문")]).await;
        let requested = end_signal().mark().await;

        let stored = store(
            &pool,
            requested,
            &source,
            &stored_revisions(&pool).await,
            &translated(&[("広告", ""), ("本文", "새 본문")]),
        )
        .await;

        assert_eq!(stored, Ok(Some(false)));
        assert_eq!(row_count(&pool, "completed_chapters").await, 0);
        // The old row is removed, so that a later retry of another paragraph cannot
        // complete the chapter with it.
        let rows = stored_chapter(&pool).await.translations;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].original_text, "本文");
    }

    #[tokio::test]
    async fn work_that_was_ended_stores_nothing_and_keeps_the_translation_of_a_changed_source() {
        // The chapter is stored with a translation, and its source changed on the site.
        // A Stop, or a deletion, arrives before the new translation is stored.
        let pool = empty_pool().await;
        let old_source = fetched("<p>本文</p>");
        store_completed(&pool, &old_source, &[("本文", "본문")]).await;
        let before = stored_chapter(&pool).await;
        let signal = end_signal();
        let requested = signal.mark().await;
        let new_source = FetchedChapter {
            content: ChapterContent {
                novel_title: Some("새 제목".to_string()),
                ..fetched("<p>改稿</p>").content
            },
            ..fetched("<p>改稿</p>")
        };
        drop(signal.end().await);

        let stored = store(
            &pool,
            requested,
            &new_source,
            &stored_revisions(&pool).await,
            &translated(&[("改稿", "개고")]),
        )
        .await;

        assert_eq!(stored, Ok(None));
        let after = stored_chapter(&pool).await;
        assert_eq!(after.content_hash, before.content_hash);
        assert_eq!(after.translations.len(), 1);
        assert_eq!(row_count(&pool, "completed_chapters").await, 1);
        assert_eq!(row_count(&pool, "translation_cache").await, 0);
        assert_eq!(novel_title(&pool).await.as_deref(), Some("작품"));
    }

    #[tokio::test]
    async fn a_changed_source_is_stored_together_with_its_translation() {
        let pool = empty_pool().await;
        store_completed(&pool, &fetched("<p>本文</p>"), &[("本文", "본문")]).await;
        let requested = end_signal().mark().await;

        let stored = store(
            &pool,
            requested,
            &fetched("<p>改稿</p>"),
            &stored_revisions(&pool).await,
            &translated(&[("改稿", "개고")]),
        )
        .await;

        assert_eq!(stored, Ok(Some(true)));
        let after = stored_chapter(&pool).await;
        assert_eq!(after.translations.len(), 1);
        assert_eq!(after.translations[0].translated_text, "개고");
        assert_eq!(row_count(&pool, "completed_chapters").await, 1);
    }

    #[tokio::test]
    async fn a_source_that_is_older_than_the_stored_one_replaces_neither_it_nor_the_title() {
        let pool = empty_pool().await;
        // The fetch began when the chapter was not stored yet.
        let before_fetch = StoredRevisions::new();
        // While it ran, the reader opened the chapter and translated a newer revision.
        store_completed(&pool, &fetched("<p>本文</p>"), &[("本文", "본문")]).await;
        let newer = stored_chapter(&pool).await;
        let requested = end_signal().mark().await;
        let older = FetchedChapter {
            content: ChapterContent {
                novel_title: Some("옛 제목".to_string()),
                ..fetched("<p>旧稿</p>").content
            },
            ..fetched("<p>旧稿</p>")
        };

        let error = store(
            &pool,
            requested,
            &older,
            &before_fetch,
            &translated(&[("旧稿", "구고")]),
        )
        .await
        .expect_err("the older source must not replace the newer revision");

        assert!(error.contains("덮어쓰지"), "{error}");
        let after = stored_chapter(&pool).await;
        assert_eq!(after.content_hash, newer.content_hash);
        assert_eq!(after.translations.len(), 1);
        assert_eq!(row_count(&pool, "completed_chapters").await, 1);
        assert_eq!(novel_title(&pool).await.as_deref(), Some("작품"));
    }

    #[tokio::test]
    async fn an_end_waits_for_a_result_that_is_being_stored() {
        let signal = end_signal();
        let requested = signal.mark().await;
        let storing = requested.hold().await.expect("the work was not ended");

        let end = tokio::spawn(signal.end());
        tokio::time::sleep(IN_FLIGHT_POLL_INTERVAL / 2).await;
        assert!(!end.is_finished());
        // The end is on its way, so the work must not take another step.
        assert!(requested.stopped());

        drop(storing);
        drop(end.await.expect("end task"));
        assert!(requested.hold().await.is_none());
    }

    #[tokio::test]
    async fn no_request_starts_and_no_result_is_stored_until_a_deletion_has_returned() {
        let signal = end_signal();
        let deleting = signal.end().await;

        let request = tokio::spawn(signal.mark());
        tokio::time::sleep(IN_FLIGHT_POLL_INTERVAL / 2).await;
        assert!(!request.is_finished());

        drop(deleting);
        let requested = request.await.expect("request task");
        // Requested after the deletion: the deletion does not end it.
        assert!(!requested.stopped());
        assert!(requested.hold().await.is_some());
    }

    #[tokio::test]
    async fn a_failed_cache_write_fails_the_translation_and_leaves_the_chapter_as_it_was() {
        let pool = empty_pool().await;
        store_completed(&pool, &fetched("<p>本文</p>"), &[("本文", "본문")]).await;
        let before = stored_chapter(&pool).await;
        sqlx::query(
            "CREATE TRIGGER fail_cache_write BEFORE INSERT ON translation_cache
             BEGIN SELECT RAISE(ABORT, 'forced cache failure'); END",
        )
        .execute(&pool)
        .await
        .expect("create failing trigger");
        let requested = end_signal().mark().await;

        let error = store(
            &pool,
            requested,
            &fetched("<p>改稿</p>"),
            &stored_revisions(&pool).await,
            &translated(&[("改稿", "개고")]),
        )
        .await
        .expect_err("a translation that cannot be read back is not a success");

        assert!(error.contains("캐시"), "{error}");
        assert_eq!(row_count(&pool, "translation_cache").await, 0);
        let after = stored_chapter(&pool).await;
        assert_eq!(after.content_hash, before.content_hash);
        assert_eq!(after.translations.len(), 1);
        assert_eq!(row_count(&pool, "completed_chapters").await, 1);
    }

    #[tokio::test]
    async fn a_claim_is_refused_when_a_newer_revision_was_stored_during_the_wait() {
        let pool = empty_pool().await;
        store_completed(&pool, &fetched("<p>本文</p>"), &[("本文", "본문")]).await;
        // The revision that the reader has on screen.
        let opened = stored_chapter(&pool).await.content_hash;
        let claim = |pool: Pool<Sqlite>, revision: String| async move {
            claim_chapter_revision(&pool, "syosetu", "n1234", 1, None, &revision, || false).await
        };

        // Nothing holds the chapter, and the revision is the stored one.
        let holder = claim(pool.clone(), opened.clone())
            .await
            .expect("the stored revision is accepted")
            .expect("the chapter is free");

        // The reader's request waits for the holder, as it waits for a prefetch.
        let waiter = tokio::spawn(claim(pool.clone(), opened.clone()));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(!waiter.is_finished());
        // The holder stores a newer source of the chapter and ends.
        upsert_chapter_with_pool(&pool, fetched("<p>改稿</p>").as_upsert())
            .await
            .expect("store the newer source");
        drop(holder);

        let error = waiter
            .await
            .expect("waiting request")
            .err()
            .expect("the request must not translate the older text");
        assert!(error.contains("변경"), "{error}");
        // The refused request released the chapter.
        let current = stored_chapter(&pool).await.content_hash;
        let next = tokio::time::timeout(Duration::from_secs(5), claim(pool.clone(), current))
            .await
            .expect("the chapter is free again")
            .expect("the stored revision is accepted");
        assert!(next.is_some());
    }

    #[tokio::test]
    async fn a_failed_write_of_the_translation_keeps_the_source_and_the_translation_that_were_stored(
    ) {
        // The chapter is stored with a translation, and its source changed on the site.
        let pool = empty_pool().await;
        store_completed(&pool, &fetched("<p>本文</p>"), &[("本文", "본문")]).await;
        let before = stored_chapter(&pool).await;
        // The changed source is written first, and the write of its translation fails.
        sqlx::query(
            "CREATE TRIGGER fail_translation_write BEFORE INSERT ON translations
             BEGIN SELECT RAISE(ABORT, 'forced translation failure'); END",
        )
        .execute(&pool)
        .await
        .expect("create failing trigger");
        let requested = end_signal().mark().await;
        let new_source = FetchedChapter {
            content: ChapterContent {
                novel_title: Some("새 제목".to_string()),
                ..fetched("<p>改稿</p>").content
            },
            ..fetched("<p>改稿</p>")
        };

        let error = store(
            &pool,
            requested,
            &new_source,
            &stored_revisions(&pool).await,
            &translated(&[("改稿", "개고")]),
        )
        .await
        .expect_err("the translation was not written");

        assert!(error.contains("forced translation failure"), "{error}");
        let after = stored_chapter(&pool).await;
        assert_eq!(after.content_hash, before.content_hash);
        assert_eq!(after.translations, before.translations);
        assert_eq!(row_count(&pool, "completed_chapters").await, 1);
        assert_eq!(novel_title(&pool).await.as_deref(), Some("작품"));
        // The translation is paid for. It stays in the cache for the next request.
        assert_eq!(row_count(&pool, "translation_cache").await, 2);
    }

    #[tokio::test]
    async fn an_incomplete_translation_leaves_the_chapter_as_it_was() {
        let pool = empty_pool().await;
        store_completed(&pool, &fetched("<p>本文</p>"), &[("本文", "본문")]).await;
        let before = stored_chapter(&pool).await;
        let requested = end_signal().mark().await;
        // The provider answered without the second paragraph.
        let mut incomplete = translated(&[("改稿", "개고"), ("続き", "")]);
        incomplete.translatable = vec![true, true, true];

        let error = store(
            &pool,
            requested,
            &fetched("<p>改稿</p><p>続き</p>"),
            &stored_revisions(&pool).await,
            &incomplete,
        )
        .await
        .expect_err("an incomplete translation is not stored as a chapter");

        assert!(error.contains("완전하지"), "{error}");
        let after = stored_chapter(&pool).await;
        assert_eq!(after.content_hash, before.content_hash);
        assert_eq!(after.translations.len(), 1);
        assert_eq!(row_count(&pool, "completed_chapters").await, 1);
    }

    #[tokio::test]
    async fn a_failed_write_is_made_again() {
        let attempts = AtomicU32::new(0);
        let result = with_write_retries(|| async {
            if attempts.fetch_add(1, Ordering::SeqCst) == 0 {
                Err("database is locked".to_string())
            } else {
                Ok("written")
            }
        })
        .await;
        assert_eq!(result, Ok("written"));
        assert_eq!(attempts.load(Ordering::SeqCst), 2);
    }

    #[tokio::test]
    async fn a_write_that_keeps_failing_ends_with_its_error() {
        let attempts = AtomicU32::new(0);
        let result: Result<(), String> = with_write_retries(|| async {
            attempts.fetch_add(1, Ordering::SeqCst);
            Err("disk full".to_string())
        })
        .await;
        assert_eq!(result, Err("disk full".to_string()));
        assert_eq!(attempts.load(Ordering::SeqCst), WRITE_ATTEMPTS);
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

    #[tokio::test]
    async fn a_prefetch_keeps_a_title_that_was_refreshed_while_it_ran() {
        let pool = empty_pool().await;
        let source = fetched("<p>本文</p>");
        store_completed(&pool, &source, &[("本文", "본문")]).await;
        let before_fetch = stored_revisions(&pool).await;
        let requested = end_signal().mark().await;
        // The chapter list was loaded during the provider request.
        upsert_novel_metadata_with_pool(&pool, "syosetu", "n1234", Some("새 제목"), None, None)
            .await
            .expect("refresh the title");

        let stored = store(
            &pool,
            requested,
            &source,
            &before_fetch,
            &translated(&[("本文", "본문")]),
        )
        .await;

        assert_eq!(stored, Ok(Some(true)));
        assert_eq!(novel_title(&pool).await.as_deref(), Some("새 제목"));
    }

    /// `source` as a batch fetched it. A work of its own for each test: the tests of
    /// this process share the registry of the claims.
    fn batch_source<'a>(source: &'a FetchedChapter, novel_id: &'a str) -> ChapterUpsert<'a> {
        ChapterUpsert {
            novel_id,
            ..source.as_upsert()
        }
    }

    /// Stores `source` with a completion marker, as a prefetch does.
    async fn complete_batch_chapter(pool: &Pool<Sqlite>, source: ChapterUpsert<'_>) {
        upsert_novel_metadata_with_pool(pool, source.site, source.novel_id, None, None, None)
            .await
            .expect("insert novel");
        upsert_chapter_with_pool(pool, source)
            .await
            .expect("insert chapter");
        sqlx::query(
            "INSERT INTO completed_chapters (site, novel_id, chapter_number, paragraph_count)
             VALUES (?, ?, 1, 1)",
        )
        .bind(source.site)
        .bind(source.novel_id)
        .execute(pool)
        .await
        .expect("mark the chapter as completed");
    }

    #[tokio::test]
    async fn a_batch_fails_when_a_prefetch_completed_another_revision_during_the_wait() {
        let pool = empty_pool().await;
        let (old, new) = (fetched("<p>本文</p>"), fetched("<p>改稿</p>"));
        let before_fetch = StoredRevisions::new();
        complete_batch_chapter(&pool, batch_source(&old, "batch-conflict")).await;

        let source = batch_source(&new, "batch-conflict");
        let claim = claim_unfinished_chapter(&pool, source, &before_fetch, || false).await;

        assert!(claim.is_err(), "the new text was reported as translated");
    }

    #[tokio::test]
    async fn a_batch_translates_a_newer_revision_of_a_chapter_that_a_prefetch_completed() {
        let pool = empty_pool().await;
        let (old, new) = (fetched("<p>本文</p>"), fetched("<p>改稿</p>"));
        complete_batch_chapter(&pool, batch_source(&old, "batch-revised")).await;
        // The old text was stored before the batch fetched the new one.
        let before_fetch = stored_chapter_revisions_with_pool(&pool, "syosetu", "batch-revised")
            .await
            .expect("read stored revisions");

        let source = batch_source(&new, "batch-revised");
        let claim = claim_unfinished_chapter(&pool, source, &before_fetch, || false)
            .await
            .expect("claim");

        assert!(claim.is_some(), "the new text was reported as translated");
    }

    #[tokio::test]
    async fn a_batch_skips_a_chapter_that_a_prefetch_completed_while_the_batch_waited() {
        let pool = empty_pool().await;
        let source = fetched("<p>本文</p>");
        let source = batch_source(&source, "batch-completed");
        let before_fetch = StoredRevisions::new();
        let prefetch = claim_chapter(
            "syosetu",
            "batch-completed",
            &ChapterIdentity::Number(1),
            || false,
        )
        .await
        .expect("the prefetch holds the chapter");
        let claim = claim_unfinished_chapter(&pool, source, &before_fetch, || false);
        tokio::pin!(claim);
        assert!(
            tokio::time::timeout(Duration::from_millis(50), &mut claim)
                .await
                .is_err(),
            "the batch did not wait for the prefetch"
        );

        complete_batch_chapter(&pool, source).await;
        drop(prefetch);

        assert!(claim.await.expect("claim").is_none());
    }

    #[tokio::test]
    async fn a_batch_translates_a_chapter_that_the_prefetch_did_not_complete() {
        let pool = empty_pool().await;
        let source = fetched("<p>本文</p>");
        let source = batch_source(&source, "batch-unfinished");
        let before_fetch = StoredRevisions::new();
        let prefetch = claim_chapter(
            "syosetu",
            "batch-unfinished",
            &ChapterIdentity::Number(1),
            || false,
        )
        .await;
        drop(prefetch);

        let claim = claim_unfinished_chapter(&pool, source, &before_fetch, || false)
            .await
            .expect("claim");

        assert!(claim.is_some());
        // The batch holds the chapter now, so a prefetch has to wait.
        assert!(try_claim(in_flight(), &chapter_key("syosetu", "batch-unfinished", 1)).is_none());
    }

    #[tokio::test]
    async fn a_stopped_batch_does_not_wait_for_the_prefetch() {
        let pool = empty_pool().await;
        let source = fetched("<p>本文</p>");
        let source = batch_source(&source, "batch-stopped");
        let _prefetch = claim_chapter(
            "syosetu",
            "batch-stopped",
            &ChapterIdentity::Number(1),
            || false,
        )
        .await;

        let claim = claim_unfinished_chapter(&pool, source, &StoredRevisions::new(), || true).await;

        assert!(claim.expect("claim").is_none());
    }

    #[tokio::test]
    async fn reset_all_ends_a_background_translation_and_waits_for_its_lease() {
        use crate::commands::settings::{reset_all_with_pool, ResetAllOutcome};
        use crate::services::credential_store::fake::FakeStore;
        use crate::services::work_lease::begin_work;

        let pool = empty_pool().await;
        let (started, running) = tokio::sync::oneshot::channel();
        let work = tokio::spawn({
            let pool = pool.clone();
            async move {
                let requested = StopMark::now().await;
                let _work = begin_work(&pool).await.unwrap();
                let _claim = claim_unless_stopped(
                    in_flight(),
                    &url_key("https://example.invalid/reset"),
                    || false,
                )
                .await;
                started.send(()).unwrap();
                run_unless_stopped(|| requested.stopped(), std::future::pending::<()>()).await
            }
        });
        running.await.unwrap();

        let outcome = reset_all_with_pool(&FakeStore::default(), &pool)
            .await
            .unwrap();

        assert_eq!(outcome, ResetAllOutcome::Completed);
        assert_eq!(work.await.unwrap(), None);
    }

    #[tokio::test]
    async fn a_claim_names_a_kakuyomu_episode_and_not_its_number() {
        let first = ChapterIdentity::new("kakuyomu", 1, Some("100"));
        let _held = claim_chapter("kakuyomu", "claim-identity", &first, || false)
            .await
            .unwrap();
        let waiting = |number, episode| async move {
            let chapter = ChapterIdentity::new("kakuyomu", number, Some(episode));
            tokio::time::timeout(
                Duration::from_millis(50),
                claim_chapter("kakuyomu", "claim-identity", &chapter, || false),
            )
            .await
            .is_err()
        };
        // A catalog refresh moved the episode to number 2 and put another one at number 1.
        assert!(waiting(2, "100").await);
        assert!(!waiting(1, "200").await);
    }

    #[tokio::test]
    async fn an_episode_id_does_not_change_the_claim_of_a_numbered_chapter() {
        let pool = empty_pool().await;
        let held = ChapterUpsert {
            site: "syosetu",
            novel_id: "claim-numbered",
            chapter_number: 1,
            chapter_url: "https://ncode.syosetu.com/claim-numbered/1/",
            title: None,
            subtitle: None,
            original_content: "<p>body</p>",
        };
        let _held = claim_chapter("syosetu", "claim-numbered", &held.identity(), || false)
            .await
            .unwrap();

        let second = claim_chapter_revision(
            &pool,
            "syosetu",
            "claim-numbered",
            1,
            Some("1"),
            "hash",
            || false,
        );
        assert!(tokio::time::timeout(Duration::from_millis(50), second)
            .await
            .is_err());
    }
}
