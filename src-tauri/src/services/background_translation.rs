//! Whole-chapter translation that emits no frontend events.
//!
//! Used by the next-chapter prefetch. It feeds the translator the same input the
//! interactive flow sends, so the interactive flow later reads the result from the
//! translation cache instead of calling the provider again.

use std::collections::HashSet;
use std::future::{poll_fn, Future};
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Mutex, OnceLock, PoisonError};
use std::task::Poll;
use std::time::Duration;

use regex::Regex;
use sqlx::{Pool, Sqlite};

use crate::commands::parser::fetch_chapter;
use crate::db::get_pool;
use crate::parsers::ParsedUrl;
use crate::services::cache::cache_translations_unless_stopped_with_pool;
use crate::services::chapter_persistence::{
    chapter_translation_texts, extract_chapter_paragraphs,
    persist_translations_unless_stopped_with_pool, stored_chapter_revisions,
    upsert_chapter_unless_stopped, SourceGuard, TranslationCompletion,
    TranslationPersistenceContext,
};
use crate::services::translator::{build_translation_writes, CacheWrite, TranslatorService};

pub const PREFETCH_SETTING_KEY: &str = "prefetch_next_chapter_enabled";

const IN_FLIGHT_POLL_INTERVAL: Duration = Duration::from_millis(200);
/// The source sites and most providers set no timeout of their own. Without these limits
/// a stalled connection would hold its chapter claim until the app is restarted.
const FETCH_TIMEOUT: Duration = Duration::from_secs(60);
const TRANSLATION_TIMEOUT: Duration = Duration::from_secs(600);
const WRITE_ATTEMPTS: u32 = 3;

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

/// How often background work was told to end: once for each Stop, and once for each
/// deletion of stored translations. Background work has no job of the `TranslationGate`,
/// so it compares this count with the count it read when it was requested.
static STOP_REQUESTS: AtomicU64 = AtomicU64::new(0);

pub(crate) fn stop_request_count() -> u64 {
    STOP_REQUESTS.load(Ordering::SeqCst)
}

/// Ends the background translations that were requested before this call. A command
/// that deletes stored translations calls this before it deletes, so that work that
/// started earlier cannot write them again.
pub(crate) fn end_background_translations() {
    STOP_REQUESTS.fetch_add(1, Ordering::SeqCst);
}

/// The count of `STOP_REQUESTS` when a background request arrived. A Stop after
/// that ends the request, also while the request waits for something before it
/// translates. So does a deletion of stored translations: a cache clear, a reset, or a
/// dictionary change that drops the cache of a work.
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
/// Returns whether the chapter is now stored as a completed chapter. That is false for
/// a chapter with a body paragraph that the substitution rules reduce to nothing: its
/// translations are cached and stored, but the chapter does not count as completed.
///
/// A Stop ends every call that was made before it. A call that translates is dropped
/// with its provider request. A call that waits for its chapter, or still fetches, ends
/// before it translates; a running fetch is not interrupted, but what it returns is not
/// stored. Otherwise a chapter that the reader stopped would be translated, and paid
/// for, as soon as its claim is free. A deletion of stored translations ends the call
/// in the same way, so that the call cannot write again what was deleted.
///
/// `requested` is the mark of the request. A caller that waits before this call takes
/// the mark before the wait, so that a Stop during the wait counts.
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
    let fetched = tokio::time::timeout(FETCH_TIMEOUT, fetch_chapter(url))
        .await
        .map_err(|_| "원문을 제한 시간 안에 가져오지 못했습니다.".to_string())??;
    let _chapter_claim = claim_unless_stopped(
        registry,
        &chapter_key(
            &fetched.parsed.site,
            &fetched.parsed.novel_id,
            fetched.chapter_number,
        ),
        stopped,
    )
    .await
    .ok_or_else(cancelled)?;
    // The source is stored only now, with the chapter reserved, and not after a Stop:
    // storing a changed source deletes the translations of the chapter.
    fetched.persist_novel_metadata().await?;
    let persisted = upsert_chapter_unless_stopped(
        fetched.as_upsert(),
        SourceGuard {
            before_fetch: &before_fetch,
            should_stop: stopped,
        },
    )
    .await?
    .ok_or_else(cancelled)?;
    let fetched = fetched.into_persisted(persisted.content_hash);
    let site = fetched.parsed.site.as_str();
    let novel_id = fetched.parsed.novel_id.as_str();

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
        stopped,
        FinishedTranslation {
            context: TranslationPersistenceContext {
                site,
                novel_id,
                chapter_number: fetched.chapter_number,
                expected_content_hash: &fetched.content_hash,
                model_used: translator.model_name(),
                completion: TranslationCompletion::MarkIfComplete,
            },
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

struct FinishedTranslation<'a> {
    context: TranslationPersistenceContext<'a>,
    texts: &'a [String],
    translated: &'a [String],
    translatable: &'a [bool],
    has_subtitle: bool,
    cache_write: Option<&'a CacheWrite>,
}

/// Writes a finished translation: first the translation cache, which is what the
/// interactive flow reads, then the translations of the chapter and its completion
/// marker. Returns `None` when `stopped` is true at one of the two writes; that write
/// and what follows it are not made. Otherwise returns whether the chapter is now
/// marked as completed.
///
/// A cache write that fails is an error, so a chapter is never marked as completed
/// while its translations cannot be read back.
async fn store_translation(
    pool: &Pool<Sqlite>,
    stopped: impl Fn() -> bool,
    finished: FinishedTranslation<'_>,
) -> Result<Option<bool>, String> {
    if let Some(cache_write) = finished.cache_write {
        let cached = with_write_retries(|| {
            cache_translations_unless_stopped_with_pool(
                pool,
                &cache_write.context,
                &cache_write.pairs,
                &stopped,
            )
        })
        .await
        .map_err(|error| format!("번역 결과를 캐시에 저장하지 못했습니다: {error}"))?;
        if cached.is_none() {
            return Ok(None);
        }
    }
    ensure_complete_translation(finished.translatable, finished.translated)?;

    let (mode, writes) = build_translation_writes(
        finished.texts,
        finished.translated,
        finished.has_subtitle,
        None,
    );
    persist_translations_unless_stopped_with_pool(pool, finished.context, mode, &writes, &stopped)
        .await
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
        upsert_chapter_with_pool, ChapterUpsert, PersistedChapter,
    };
    use std::sync::atomic::AtomicU32;

    /// A database with one stored chapter: the title `題` and the body paragraphs of
    /// `original_content`.
    async fn pool_with_chapter(original_content: &str) -> (Pool<Sqlite>, PersistedChapter) {
        let pool = sqlx::sqlite::SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("create sqlite memory pool");
        sqlx::query(include_str!("../db/migrations/001_initial.sql"))
            .execute(&pool)
            .await
            .expect("apply initial migration");
        sqlx::query(
            "INSERT INTO novels (site, novel_id, title) VALUES ('syosetu', 'n1234', '작품')",
        )
        .execute(&pool)
        .await
        .expect("insert novel");
        let chapter = upsert_chapter_with_pool(
            &pool,
            ChapterUpsert {
                site: "syosetu",
                novel_id: "n1234",
                chapter_number: 1,
                chapter_url: "https://example.invalid/1",
                title: Some("題"),
                subtitle: None,
                original_content,
            },
        )
        .await
        .expect("insert chapter");
        (pool, chapter)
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
        chapter: &PersistedChapter,
        translation: &Translated,
        stopped: impl Fn() -> bool,
    ) -> Result<Option<bool>, String> {
        store_translation(
            pool,
            stopped,
            FinishedTranslation {
                context: TranslationPersistenceContext {
                    site: &chapter.site,
                    novel_id: &chapter.novel_id,
                    chapter_number: chapter.chapter_number,
                    expected_content_hash: &chapter.content_hash,
                    model_used: "model",
                    completion: TranslationCompletion::MarkIfComplete,
                },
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

    #[tokio::test]
    async fn a_finished_translation_is_cached_and_marks_its_chapter_as_completed() {
        let (pool, chapter) = pool_with_chapter("<p>本文</p>").await;

        let stored = store(&pool, &chapter, &translated(&[("本文", "본문")]), || false).await;

        assert_eq!(stored, Ok(Some(true)));
        assert_eq!(row_count(&pool, "translation_cache").await, 2);
        assert_eq!(row_count(&pool, "translations").await, 1);
        assert_eq!(row_count(&pool, "completed_chapters").await, 1);
    }

    #[tokio::test]
    async fn a_chapter_with_a_paragraph_that_is_never_sent_is_not_reported_as_completed() {
        // The substitution rules reduce the paragraph `広告` to nothing. The chapter
        // store counts a chapter as completed only when every body paragraph has a
        // translation, so the result must say the same.
        let (pool, chapter) = pool_with_chapter("<p>広告</p><p>本文</p>").await;

        let stored = store(
            &pool,
            &chapter,
            &translated(&[("広告", ""), ("本文", "본문")]),
            || false,
        )
        .await;

        assert_eq!(stored, Ok(Some(false)));
        assert_eq!(row_count(&pool, "translation_cache").await, 2);
        assert_eq!(row_count(&pool, "translations").await, 1);
        assert_eq!(row_count(&pool, "completed_chapters").await, 0);
    }

    #[tokio::test]
    async fn nothing_is_stored_once_the_work_was_ended() {
        let (pool, chapter) = pool_with_chapter("<p>本文</p>").await;

        let stored = store(&pool, &chapter, &translated(&[("本文", "본문")]), || true).await;

        assert_eq!(stored, Ok(None));
        assert_eq!(row_count(&pool, "translation_cache").await, 0);
        assert_eq!(row_count(&pool, "translations").await, 0);
        assert_eq!(row_count(&pool, "completed_chapters").await, 0);
    }

    #[tokio::test]
    async fn work_that_is_ended_after_its_cache_write_does_not_mark_the_chapter() {
        // A cache clear between the two writes: the clear deletes the cache rows that
        // are committed, and the second write must not follow.
        let (pool, chapter) = pool_with_chapter("<p>本文</p>").await;
        let checks = AtomicU32::new(0);
        let ended_after_first_write = || checks.fetch_add(1, Ordering::SeqCst) > 0;

        let stored = store(
            &pool,
            &chapter,
            &translated(&[("本文", "본문")]),
            ended_after_first_write,
        )
        .await;

        assert_eq!(stored, Ok(None));
        assert_eq!(row_count(&pool, "translations").await, 0);
        assert_eq!(row_count(&pool, "completed_chapters").await, 0);
    }

    #[tokio::test]
    async fn a_failed_cache_write_fails_the_translation_and_leaves_the_chapter_unmarked() {
        let (pool, chapter) = pool_with_chapter("<p>本文</p>").await;
        sqlx::query(
            "CREATE TRIGGER fail_cache_write BEFORE INSERT ON translation_cache
             BEGIN SELECT RAISE(ABORT, 'forced cache failure'); END",
        )
        .execute(&pool)
        .await
        .expect("create failing trigger");

        let error = store(&pool, &chapter, &translated(&[("本文", "본문")]), || false)
            .await
            .expect_err("a translation that cannot be read back is not a success");

        assert!(error.contains("캐시"), "{error}");
        assert_eq!(row_count(&pool, "translation_cache").await, 0);
        assert_eq!(row_count(&pool, "translations").await, 0);
        assert_eq!(row_count(&pool, "completed_chapters").await, 0);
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
}
