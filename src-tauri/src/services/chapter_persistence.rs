use scraper::{Html, Selector};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::{sqlite::SqliteConnection, Connection, Pool, Row, Sqlite, Transaction};
use std::collections::HashMap;

use crate::db::get_pool;
use crate::models::novel::SeriesInfo;
use crate::parsers::kakuyomu::{episode_id, KakuyomuParser};
use crate::services::novel_metadata::upsert_novel_metadata_on;

#[derive(Debug, Clone, Copy)]
pub struct ChapterUpsert<'a> {
    pub site: &'a str,
    pub novel_id: &'a str,
    pub chapter_number: u32,
    pub chapter_url: &'a str,
    pub title: Option<&'a str>,
    pub subtitle: Option<&'a str>,
    pub original_content: &'a str,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PersistedTranslation {
    pub id: i64,
    pub paragraph_index: u32,
    pub original_text: String,
    pub translated_text: String,
    pub model_used: Option<String>,
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct PersistedChapter {
    pub id: i64,
    pub site: String,
    pub novel_id: String,
    pub chapter_number: u32,
    pub chapter_url: String,
    pub title: Option<String>,
    pub subtitle: Option<String>,
    pub original_content: String,
    pub content_hash: String,
    pub status: String,
    pub translations: Vec<PersistedTranslation>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TranslationWrite {
    pub paragraph_index: usize,
    pub original_text: String,
    pub translated_text: Option<String>,
    /// True for a paragraph that the substitution rules reduce to nothing.
    pub untranslatable: bool,
}

impl TranslationWrite {
    pub fn success(paragraph_index: usize, original_text: &str, translated_text: &str) -> Self {
        Self {
            paragraph_index,
            original_text: original_text.to_string(),
            translated_text: Some(translated_text.to_string()),
            untranslatable: false,
        }
    }

    pub fn failed(paragraph_index: usize, original_text: &str) -> Self {
        Self {
            paragraph_index,
            original_text: original_text.to_string(),
            translated_text: None,
            untranslatable: false,
        }
    }

    /// For a paragraph that has no text to translate under the current substitution
    /// rules. A translation that an earlier write stored for it is removed: the
    /// paragraph has none now, and the old row must not complete the chapter.
    pub fn untranslatable(paragraph_index: usize, original_text: &str) -> Self {
        Self {
            untranslatable: true,
            ..Self::failed(paragraph_index, original_text)
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranslationWriteMode {
    Full { body_length: usize },
    Retry,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TranslationCompletion {
    Clear,
    MarkIfComplete,
}

#[derive(Debug, Clone, Copy)]
pub struct TranslationPersistenceContext<'a> {
    pub site: &'a str,
    pub novel_id: &'a str,
    pub chapter_number: u32,
    pub expected_content_hash: &'a str,
    pub model_used: &'a str,
    pub completion: TranslationCompletion,
}

pub fn chapter_content_hash(
    title: Option<&str>,
    subtitle: Option<&str>,
    original_content: &str,
) -> String {
    fn update_field(hasher: &mut Sha256, value: Option<&str>) {
        match value {
            Some(value) => {
                hasher.update([1]);
                hasher.update((value.len() as u64).to_be_bytes());
                hasher.update(value.as_bytes());
            }
            None => hasher.update([0]),
        }
    }

    let mut hasher = Sha256::new();
    update_field(&mut hasher, title);
    update_field(&mut hasher, subtitle);
    update_field(&mut hasher, Some(original_content));
    hex::encode(hasher.finalize())
}

/// The whole-chapter translation input: title, the subtitle when `has_subtitle`, then the
/// body. Every flow that translates a whole chapter must send the same shape, because
/// `has_subtitle` is part of the translation cache fingerprint.
pub fn chapter_translation_texts(
    title: &str,
    subtitle: &str,
    has_subtitle: bool,
    body: Vec<String>,
) -> Vec<String> {
    let mut texts = Vec::with_capacity(body.len() + 2);
    texts.push(title.to_string());
    if has_subtitle {
        texts.push(subtitle.to_string());
    }
    texts.extend(body);
    texts
}

pub fn extract_chapter_paragraphs(html: &str) -> Vec<String> {
    let document = Html::parse_fragment(html);
    let p_selector = Selector::parse("p").expect("static paragraph selector");
    let lines = document
        .select(&p_selector)
        .map(|element| {
            element
                .text()
                .collect::<Vec<_>>()
                .join("")
                .trim()
                .to_string()
        })
        .collect::<Vec<_>>();

    if !lines.iter().any(String::is_empty) {
        return lines;
    }

    let mut paragraphs = Vec::new();
    let mut current = Vec::new();
    for line in lines {
        if line.is_empty() {
            if !current.is_empty() {
                paragraphs.push(current.join("\n"));
                current.clear();
            }
        } else {
            current.push(line);
        }
    }
    if !current.is_empty() {
        paragraphs.push(current.join("\n"));
    }
    paragraphs
}
async fn begin_write_transaction(
    connection: &mut SqliteConnection,
) -> Result<Transaction<'_, Sqlite>, String> {
    connection
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|error| error.to_string())
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct KakuyomuRequest {
    pub(super) novel_row: i64,
    pub(super) revision: i64,
}

pub(super) struct CatalogRevision {
    pub revision: i64,
    pub changed: bool,
}

impl KakuyomuRequest {
    pub(crate) async fn for_url(pool: &Pool<Sqlite>, url: &str) -> Result<Option<Self>, String> {
        let Some(parsed) = KakuyomuParser::parse_url_static(url) else {
            return Ok(None);
        };
        Self::begin(pool, &parsed.site, &parsed.novel_id).await
    }

    pub(crate) async fn begin(
        pool: &Pool<Sqlite>,
        site: &str,
        work: &str,
    ) -> Result<Option<Self>, String> {
        if site != "kakuyomu" {
            return Ok(None);
        }
        let (novel_row, revision) = sqlx::query_as(
            "INSERT INTO novels (site, novel_id, catalog_request) VALUES ('kakuyomu', ?, 1)
             ON CONFLICT(site, novel_id) DO UPDATE SET catalog_request = catalog_request + 1
             RETURNING id, catalog_request",
        )
        .bind(work)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(Some(Self {
            novel_row,
            revision,
        }))
    }

    // BEGIN IMMEDIATE serializes this comparison with the writes to both catalogs.
    // A late response can complete an independent action only for the same snapshot.
    pub(super) async fn claim(
        self,
        connection: &mut SqliteConnection,
        series: &SeriesInfo,
    ) -> Result<Option<CatalogRevision>, String> {
        let bytes = serde_json::to_vec(series).map_err(|e| e.to_string())?;
        let fingerprint = hex::encode(Sha256::digest(bytes));
        let (revision, previous): (i64, Option<String>) = sqlx::query_as(
            "SELECT catalog_revision, catalog_fingerprint FROM novels
             WHERE id = ? AND site = 'kakuyomu' AND site = ? AND novel_id = ?",
        )
        .bind(self.novel_row)
        .bind(&series.site)
        .bind(&series.novel_id)
        .fetch_optional(&mut *connection)
        .await
        .map_err(|e| e.to_string())?
        .ok_or("Kakuyomu 작품이 일치하지 않습니다.")?;
        let changed = previous.as_ref() != Some(&fingerprint);
        if self.revision <= revision {
            return Ok((!changed).then_some(CatalogRevision { revision, changed }));
        }

        sqlx::query(
            "UPDATE novels SET catalog_revision = ?, catalog_fingerprint = ?,
                 title = COALESCE(NULLIF(?, ''), title),
                 author = COALESCE(NULLIF(?, ''), author),
                 total_chapters = ?, updated_at = CURRENT_TIMESTAMP
             WHERE id = ?",
        )
        .bind(self.revision)
        .bind(fingerprint)
        .bind(series.title.trim())
        .bind(series.author.as_deref().map(str::trim))
        .bind(i64::from(series.total_chapters))
        .bind(self.novel_row)
        .execute(&mut *connection)
        .await
        .map_err(|e| e.to_string())?;
        if changed {
            sync_kakuyomu_order(connection, series).await?;
        }
        Ok(Some(CatalogRevision {
            revision: self.revision,
            changed,
        }))
    }

    async fn apply_parser_catalog(
        self,
        connection: &mut SqliteConnection,
        series: &SeriesInfo,
    ) -> Result<(), String> {
        let catalog = self
            .claim(connection, series)
            .await?
            .ok_or("Kakuyomu 목차가 갱신되었습니다. 다시 시도해 주세요.")?;
        if catalog.revision == self.revision {
            super::watchlist::update_watched_catalog(connection, series, Some(catalog), None)
                .await?;
        }
        Ok(())
    }

    // A body can still belong to its episode after a newer catalog has renamed the work.
    pub(crate) async fn save_body_title(
        self,
        pool: &Pool<Sqlite>,
        title: Option<&str>,
    ) -> Result<(), String> {
        let Some(title) = title.map(str::trim).filter(|value| !value.is_empty()) else {
            return Ok(());
        };
        sqlx::query(
            "UPDATE novels SET title = ?, updated_at = CURRENT_TIMESTAMP
             WHERE id = ? AND site = 'kakuyomu' AND catalog_revision = ?",
        )
        .bind(title)
        .bind(self.novel_row)
        .bind(self.revision)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
        Ok(())
    }
}

async fn sync_kakuyomu_order(
    connection: &mut SqliteConnection,
    series: &SeriesInfo,
) -> Result<(), String> {
    let mut positions = std::collections::HashMap::with_capacity(series.chapters.len());
    for chapter in &series.chapters {
        let id = episode_id(&chapter.url, &series.novel_id)
            .ok_or("Kakuyomu 에피소드 URL이 올바르지 않습니다.")?;
        if positions.insert(id, i64::from(chapter.number)).is_some() {
            return Err("Kakuyomu 목차에 중복된 에피소드 URL이 있습니다.".to_string());
        }
    }
    let rows: Vec<(i64, String, Option<i64>)> = sqlx::query_as(
        "SELECT c.id, c.episode_id, c.display_number FROM chapters c
         JOIN novels n ON n.id = c.novel_id
         WHERE n.site = 'kakuyomu' AND n.novel_id = ? AND c.episode_id IS NOT NULL",
    )
    .bind(&series.novel_id)
    .fetch_all(&mut *connection)
    .await
    .map_err(|e| e.to_string())?;
    for (row, id, previous) in rows {
        let current = positions.get(id.as_str()).copied();
        if previous != current {
            sqlx::query(
                "UPDATE chapters SET display_number = ?1,
                    body_request = CASE WHEN ?1 IS NULL THEN NULL ELSE body_request END
                 WHERE id = ?2",
            )
            .bind(current)
            .bind(row)
            .execute(&mut *connection)
            .await
            .map_err(|e| e.to_string())?;
        }
    }
    Ok(())
}

pub(crate) async fn persist_kakuyomu_catalog(
    pool: &Pool<Sqlite>,
    series: &SeriesInfo,
    request: KakuyomuRequest,
) -> Result<(), String> {
    let mut connection = pool.acquire().await.map_err(|e| e.to_string())?;
    let mut tx = begin_write_transaction(&mut connection).await?;
    request.apply_parser_catalog(&mut tx, series).await?;
    tx.commit().await.map_err(|e| e.to_string())
}

// Every chapter keeps its storage number for the lifetime of the work. Include
// orphan completions in the high-water mark so a new episode cannot inherit one.
async fn episode_storage_number(
    connection: &mut SqliteConnection,
    work: &str,
    episode: &str,
) -> Result<u32, String> {
    let number: i64 = sqlx::query_scalar(
        "WITH stored AS (
            SELECT c.chapter_number, c.episode_id FROM chapters c
            JOIN novels n ON c.novel_id = n.id WHERE n.site = 'kakuyomu' AND n.novel_id = ?1
         )
         SELECT COALESCE(
             (SELECT chapter_number FROM stored WHERE episode_id = ?2),
             MAX(COALESCE((SELECT MAX(chapter_number) FROM stored), 0),
                 COALESCE((SELECT MAX(chapter_number) FROM completed_chapters
                    WHERE site = 'kakuyomu' AND novel_id = ?1), 0)) + 1)",
    )
    .bind(work)
    .bind(episode)
    .fetch_one(connection)
    .await
    .map_err(|e| e.to_string())?;
    u32::try_from(number).map_err(|_| "Kakuyomu 챕터 수가 너무 많습니다.".to_string())
}

// A refresh can move or hide even a first-time fetch while its body is in flight.
// A failed fetch leaves no readable body and a retry reuses the same storage number.
pub(crate) async fn prepare_kakuyomu_chapter(
    pool: &Pool<Sqlite>,
    series: &SeriesInfo,
    chapter_url: &str,
    request: KakuyomuRequest,
) -> Result<(), String> {
    prepare_episode(pool, series, chapter_url, request, true).await
}

/// `prepare_kakuyomu_chapter` for a background fetch. It gives the episode its storage
/// number and position, and leaves the body reservation of a reader alone: a prefetch
/// must not make the request of a reader who opens the same episode fail. The store of a
/// background result compares the stored revisions instead of a reservation.
pub(crate) async fn prepare_background_kakuyomu_chapter(
    pool: &Pool<Sqlite>,
    series: &SeriesInfo,
    chapter_url: &str,
    request: KakuyomuRequest,
) -> Result<(), String> {
    prepare_episode(pool, series, chapter_url, request, false).await
}

async fn prepare_episode(
    pool: &Pool<Sqlite>,
    series: &SeriesInfo,
    chapter_url: &str,
    request: KakuyomuRequest,
    reserve_body: bool,
) -> Result<(), String> {
    let work = &series.novel_id;
    let episode =
        episode_id(chapter_url, work).ok_or("Kakuyomu 에피소드 URL이 올바르지 않습니다.")?;
    let position = series
        .chapters
        .iter()
        .find(|chapter| episode_id(&chapter.url, work) == Some(episode))
        .ok_or("Kakuyomu 목차에 없는 회차입니다.")?
        .number;
    let mut connection = pool.acquire().await.map_err(|e| e.to_string())?;
    let mut tx = begin_write_transaction(&mut connection).await?;
    request.apply_parser_catalog(&mut tx, series).await?;
    let number = episode_storage_number(&mut tx, work, episode).await?;
    if !reserve_body {
        sqlx::query(
            "INSERT INTO chapters (novel_id, chapter_number, chapter_url, episode_id, status,
                 display_number)
             VALUES (?, ?, ?, ?, 'awaiting_body', ?)
             ON CONFLICT(novel_id, chapter_number) DO UPDATE SET
                 display_number = excluded.display_number",
        )
        .bind(request.novel_row)
        .bind(number)
        .bind(chapter_url)
        .bind(episode)
        .bind(position)
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        return tx.commit().await.map_err(|e| e.to_string());
    }
    // Keep the last reservation after consuming its one-use body_request token.
    let reserved = sqlx::query(
        "INSERT INTO chapters (novel_id, chapter_number, chapter_url, episode_id, status,
             display_number, body_request, body_revision)
         VALUES (?1, ?2, ?3, ?4, 'awaiting_body', ?5, ?6, ?6)
         ON CONFLICT(novel_id, chapter_number) DO UPDATE SET
             display_number = excluded.display_number,
             body_request = excluded.body_request, body_revision = excluded.body_revision
         WHERE chapters.body_revision < excluded.body_revision",
    )
    .bind(request.novel_row)
    .bind(number)
    .bind(chapter_url)
    .bind(episode)
    .bind(position)
    .bind(request.revision)
    .execute(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if reserved.rows_affected() == 0 {
        return Err(EPISODE_CHANGED.into());
    }
    tx.commit().await.map_err(|e| e.to_string())
}

pub async fn upsert_chapter(input: ChapterUpsert<'_>) -> Result<PersistedChapter, String> {
    upsert_chapter_with_pool(get_pool()?, input).await
}

pub async fn upsert_chapter_with_pool(
    pool: &Pool<Sqlite>,
    input: ChapterUpsert<'_>,
) -> Result<PersistedChapter, String> {
    write_chapter(pool, input, None)
        .await
        .map(|(chapter, _)| chapter)
}

pub(crate) async fn upsert_fetched_chapter(
    pool: &Pool<Sqlite>,
    input: ChapterUpsert<'_>,
    request: Option<KakuyomuRequest>,
) -> Result<(PersistedChapter, u32), String> {
    if input.site == "kakuyomu" && request.is_none() {
        return Err("Kakuyomu 에피소드 요청을 확인할 수 없습니다.".into());
    }
    write_chapter(pool, input, request).await
}

async fn write_chapter(
    pool: &Pool<Sqlite>,
    input: ChapterUpsert<'_>,
    request: Option<KakuyomuRequest>,
) -> Result<(PersistedChapter, u32), String> {
    let mut connection = pool.acquire().await.map_err(|error| error.to_string())?;
    let mut transaction = begin_write_transaction(&mut connection).await?;
    let written = write_chapter_in(&mut transaction, input, None, request).await?;
    transaction
        .commit()
        .await
        .map_err(|error| error.to_string())?;
    Ok(written)
}

/// What names a chapter of a work while its position in the table of contents can change.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ChapterIdentity {
    Number(u32),
    /// A Kakuyomu episode. A catalog refresh can move it to another number.
    Episode(String),
}

impl std::fmt::Display for ChapterIdentity {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            Self::Number(number) => write!(formatter, "{number}"),
            Self::Episode(id) => write!(formatter, "episode:{id}"),
        }
    }
}

impl ChapterIdentity {
    /// Only Kakuyomu names its chapters by episode. `episode` is ignored for other sites.
    pub fn new(site: &str, chapter_number: u32, episode: Option<&str>) -> Self {
        episode
            .filter(|_| site == "kakuyomu")
            .map_or(Self::Number(chapter_number), |id| {
                Self::Episode(id.to_string())
            })
    }
}

impl ChapterUpsert<'_> {
    pub fn identity(&self) -> ChapterIdentity {
        let episode = episode_id(self.chapter_url, self.novel_id);
        ChapterIdentity::new(self.site, self.chapter_number, episode)
    }
}

/// The `content_hash` column of every stored chapter source of a work.
pub type StoredRevisions = HashMap<ChapterIdentity, Option<String>>;

pub async fn stored_chapter_revisions(
    site: &str,
    novel_id: &str,
) -> Result<StoredRevisions, String> {
    stored_chapter_revisions_with_pool(get_pool()?, site, novel_id).await
}

pub async fn stored_chapter_revisions_with_pool(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
) -> Result<StoredRevisions, String> {
    let rows = sqlx::query(
        "SELECT chapters.chapter_number, chapters.episode_id, chapters.content_hash
         FROM chapters
         INNER JOIN novels ON novels.id = chapters.novel_id
         WHERE novels.site = ? AND novels.novel_id = ? AND chapters.status <> 'awaiting_body'",
    )
    .bind(site)
    .bind(novel_id)
    .fetch_all(pool)
    .await
    .map_err(|error| error.to_string())?;
    Ok(rows
        .into_iter()
        .map(|row| {
            (
                ChapterIdentity::new(
                    site,
                    row.get::<i64, _>("chapter_number") as u32,
                    row.get::<Option<String>, _>("episode_id").as_deref(),
                ),
                row.get::<Option<String>, _>("content_hash"),
            )
        })
        .collect())
}

/// Whether the chapter has a completion marker. `chapter_number` is the storage number.
pub async fn is_chapter_completed_with_pool(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
    chapter_number: u32,
) -> Result<bool, String> {
    sqlx::query_scalar(
        "SELECT EXISTS(
            SELECT 1 FROM completed_chapters
            WHERE site = ? AND novel_id = ? AND chapter_number = ?)",
    )
    .bind(site)
    .bind(novel_id)
    .bind(i64::from(chapter_number))
    .fetch_one(pool)
    .await
    .map_err(|error| error.to_string())
}

const EPISODE_CHANGED: &str = "Kakuyomu 에피소드가 변경되었습니다. 다시 시도해 주세요.";

const STORED_SOURCE_IS_NEWER: &str =
    "원문을 가져오는 동안 저장된 원문이 바뀌어 덮어쓰지 않았습니다.";

/// Fails when `store_fetched_chapter_translation_with_pool` would refuse `input` as
/// older than the stored revision. Writes nothing.
/// A caller asks this before it pays for a translation of `input`. The write asks
/// again, because the stored revision can still change between the two.
pub async fn ensure_fetched_chapter_is_current_with_pool(
    pool: &Pool<Sqlite>,
    input: ChapterUpsert<'_>,
    before_fetch: &StoredRevisions,
) -> Result<(), String> {
    let stored_now = stored_chapter_revisions_with_pool(pool, input.site, input.novel_id).await?;
    let stored_now = stored_now.get(&input.identity());
    if stored_now == before_fetch.get(&input.identity()) {
        return Ok(());
    }
    let fetched = chapter_content_hash(input.title, input.subtitle, input.original_content);
    match stored_now {
        Some(Some(stored)) if *stored != fetched => Err(STORED_SOURCE_IS_NEWER.to_string()),
        _ => Ok(()),
    }
}

/// A fetched chapter source with the complete translation of it.
pub struct FetchedChapterTranslation<'a> {
    pub source: ChapterUpsert<'a>,
    /// The request that announced `source` when it is a Kakuyomu episode.
    pub kakuyomu: Option<KakuyomuRequest>,
    /// The revisions that were stored when the fetch of `source` began.
    pub before_fetch: &'a StoredRevisions,
    pub novel_title: Option<&'a str>,
    pub model_used: &'a str,
    pub mode: TranslationWriteMode,
    pub writes: &'a [TranslationWrite],
}

/// Stores a fetched source, the title of its work, and the translation of the source in
/// one transaction. A changed source deletes the translations of the chapter, so the new
/// translation must be written with it: when a write fails, the chapter keeps the
/// source, the translation and the marker that it had. Returns whether the chapter is
/// now marked as completed.
///
/// The title is written only when the work has none. The provider request takes minutes,
/// so a stored title can be newer than the one that was fetched with `source`.
///
/// `source` was fetched while nothing reserved the chapter. The write fails, in the
/// same way, when the fetch began before the stored revision was written and would
/// replace it: that revision is the newer one, and its translations must stay.
pub async fn store_fetched_chapter_translation_with_pool(
    pool: &Pool<Sqlite>,
    input: FetchedChapterTranslation<'_>,
) -> Result<bool, String> {
    let source = input.source;
    let mut connection = pool.acquire().await.map_err(|error| error.to_string())?;
    let mut transaction = begin_write_transaction(&mut connection).await?;
    let stored_title: Option<String> =
        sqlx::query_scalar("SELECT title FROM novels WHERE site = ? AND novel_id = ?")
            .bind(source.site)
            .bind(source.novel_id)
            .fetch_optional(&mut *transaction)
            .await
            .map_err(|error| error.to_string())?
            .flatten();
    upsert_novel_metadata_on(
        &mut *transaction,
        source.site,
        source.novel_id,
        input.novel_title.filter(|_| stored_title.is_none()),
        None,
        None,
    )
    .await?;
    let (persisted, _) = write_chapter_in(
        &mut transaction,
        source,
        Some(input.before_fetch),
        input.kakuyomu,
    )
    .await?;
    let completed = persist_translations_in(
        &mut transaction,
        TranslationPersistenceContext {
            site: source.site,
            novel_id: source.novel_id,
            chapter_number: persisted.chapter_number,
            expected_content_hash: &persisted.content_hash,
            model_used: input.model_used,
            completion: TranslationCompletion::MarkIfComplete,
        },
        input.mode,
        input.writes,
    )
    .await?;
    transaction
        .commit()
        .await
        .map_err(|error| error.to_string())?;
    Ok(completed)
}

/// Returns the chapter with its storage number, and the number that the reader sees.
///
/// `before_fetch` is given for a source that was fetched in the background. Such a source
/// has no body reservation: `prepare_background_kakuyomu_chapter` announced it.
async fn write_chapter_in(
    transaction: &mut Transaction<'_, Sqlite>,
    input: ChapterUpsert<'_>,
    before_fetch: Option<&StoredRevisions>,
    request: Option<KakuyomuRequest>,
) -> Result<(PersistedChapter, u32), String> {
    if input.site == "kakuyomu" && before_fetch.is_some() && request.is_none() {
        return Err("Kakuyomu 에피소드 요청을 확인할 수 없습니다.".into());
    }
    let content_hash = chapter_content_hash(input.title, input.subtitle, input.original_content);
    // A reader request that a newer background result took the reservation of.
    let mut superseded = false;
    let (chapter_number, episode, display_number) = if input.site == "kakuyomu" {
        let episode = episode_id(input.chapter_url, input.novel_id)
            .ok_or("Kakuyomu 에피소드 URL이 올바르지 않습니다.")?;
        if let Some(request) = request {
            let (number, current, reservation): (u32, u32, Option<i64>) = sqlx::query_as(
                "SELECT c.chapter_number, c.display_number, c.body_request FROM chapters c
                 JOIN novels n ON n.id = c.novel_id
                 WHERE n.site = 'kakuyomu' AND n.novel_id = ?1 AND c.episode_id = ?2
                   AND n.id = ?3 AND c.display_number IS NOT NULL
                   AND (?4 OR c.body_request = ?5
                        OR (c.body_request IS NULL AND c.body_revision = ?5))",
            )
            .bind(input.novel_id)
            .bind(episode)
            .bind(request.novel_row)
            .bind(before_fetch.is_some())
            .bind(request.revision)
            .fetch_optional(&mut **transaction)
            .await
            .map_err(|e| e.to_string())?
            .ok_or(EPISODE_CHANGED)?;
            superseded = before_fetch.is_none() && reservation.is_none();
            (number, Some(episode), Some(current))
        } else {
            // Without the catalog we know which episode moved out, but not its new position.
            sqlx::query(
                "UPDATE chapters SET display_number = NULL, body_request = NULL
                 WHERE novel_id = (SELECT id FROM novels WHERE site = 'kakuyomu' AND novel_id = ?)
                   AND display_number = ? AND episode_id <> ?",
            )
            .bind(input.novel_id)
            .bind(input.chapter_number)
            .bind(episode)
            .execute(&mut **transaction)
            .await
            .map_err(|e| e.to_string())?;
            let number = episode_storage_number(transaction, input.novel_id, episode).await?;
            (number, Some(episode), Some(input.chapter_number))
        }
    } else {
        (input.chapter_number, None, None)
    };
    let existing = sqlx::query(
        "SELECT chapters.id, chapters.title, chapters.subtitle,
                chapters.original_content, chapters.content_hash, chapters.status
         FROM chapters
         INNER JOIN novels ON novels.id = chapters.novel_id
         WHERE novels.site = ? AND novels.novel_id = ? AND chapters.chapter_number = ?",
    )
    .bind(input.site)
    .bind(input.novel_id)
    .bind(chapter_number)
    .fetch_optional(&mut **transaction)
    .await
    .map_err(|error| error.to_string())?;
    let content_changed = existing.as_ref().is_some_and(|row| {
        let existing_hash = row
            .get::<Option<String>, _>("content_hash")
            .unwrap_or_else(|| {
                chapter_content_hash(
                    row.get::<Option<String>, _>("title").as_deref(),
                    row.get::<Option<String>, _>("subtitle").as_deref(),
                    row.get::<Option<String>, _>("original_content")
                        .as_deref()
                        .unwrap_or_default(),
                )
            });
        existing_hash != content_hash
    });
    // The same body can still be read. Another one is older than the stored body.
    if superseded && content_changed {
        return Err(EPISODE_CHANGED.to_string());
    }
    // The transaction holds the write lock of the database from its start, so nothing
    // is written between this check and the commit.
    if let Some(before_fetch) = before_fetch {
        let stored_now = existing
            .as_ref()
            .filter(|row| row.get::<String, _>("status") != "awaiting_body")
            .map(|row| row.get::<Option<String>, _>("content_hash"));
        if content_changed && stored_now.as_ref() != before_fetch.get(&input.identity()) {
            return Err(STORED_SOURCE_IS_NEWER.to_string());
        }
    }
    // A parser can find the body element of a page and still return no paragraph. That
    // must not delete the translations of a chapter that has a body.
    if content_changed && extract_chapter_paragraphs(input.original_content).is_empty() {
        let stored_content = existing
            .as_ref()
            .and_then(|row| row.get::<Option<String>, _>("original_content"))
            .unwrap_or_default();
        if !extract_chapter_paragraphs(&stored_content).is_empty() {
            return Err("가져온 챕터 본문이 비어 있어 저장된 원문을 유지했습니다.".to_string());
        }
    }

    let status = existing
        .as_ref()
        .map(|row| row.get::<String, _>("status"))
        .filter(|status| status != "awaiting_body")
        .unwrap_or_else(|| "pending".to_string());
    // A reader's store uses up its reservation. A background store takes the reservation
    // of an older request, also when it confirms the stored body.
    let keep_reservations_from = match (before_fetch, request) {
        (None, _) => i64::MAX,
        (Some(_), Some(request)) => request.revision,
        (Some(_), None) => 0,
    };
    let result = sqlx::query(
        "INSERT INTO chapters
            (novel_id, chapter_number, chapter_url, title, subtitle, original_content, content_hash, episode_id, display_number)
         SELECT id, ?, ?, ?, ?, ?, ?, ?, ?
         FROM novels
         WHERE site = ? AND novel_id = ?
         ON CONFLICT(novel_id, chapter_number) DO UPDATE SET
           chapter_url = excluded.chapter_url,
           episode_id = excluded.episode_id,
           display_number = excluded.display_number,
           status = ?,
           body_request = CASE WHEN chapters.body_revision >= ? THEN chapters.body_request END,
           title = excluded.title,
           subtitle = excluded.subtitle,
           original_content = excluded.original_content,
           content_hash = excluded.content_hash",
    )
    .bind(chapter_number)
    .bind(input.chapter_url)
    .bind(input.title)
    .bind(input.subtitle)
    .bind(input.original_content)
    .bind(&content_hash)
    .bind(episode)
    .bind(display_number)
    .bind(input.site)
    .bind(input.novel_id)
    .bind(&status)
    .bind(keep_reservations_from)
    .execute(&mut **transaction)
    .await
    .map_err(|error| error.to_string())?;
    if result.rows_affected() == 0 {
        return Err("작품 메타데이터가 없어 챕터를 저장할 수 없습니다.".to_string());
    }

    if content_changed {
        let chapter_id = existing
            .as_ref()
            .map(|row| row.get::<i64, _>("id"))
            .ok_or_else(|| "갱신할 챕터를 찾을 수 없습니다.".to_string())?;
        sqlx::query("DELETE FROM translations WHERE chapter_id = ?")
            .bind(chapter_id)
            .execute(&mut **transaction)
            .await
            .map_err(|error| error.to_string())?;
        sqlx::query(
            "DELETE FROM completed_chapters
             WHERE site = ? AND novel_id = ? AND chapter_number = ?",
        )
        .bind(input.site)
        .bind(input.novel_id)
        .bind(chapter_number)
        .execute(&mut **transaction)
        .await
        .map_err(|error| error.to_string())?;
    }

    let chapter_id = existing
        .as_ref()
        .map(|row| row.get::<i64, _>("id"))
        .unwrap_or_else(|| result.last_insert_rowid());
    let translations = sqlx::query(
        "SELECT id, paragraph_index, original_text, translated_text, model_used
         FROM translations
         WHERE chapter_id = ?
         ORDER BY paragraph_index",
    )
    .bind(chapter_id)
    .fetch_all(&mut **transaction)
    .await
    .map_err(|error| error.to_string())?
    .into_iter()
    .map(|translation| PersistedTranslation {
        id: translation.get("id"),
        paragraph_index: translation.get::<i64, _>("paragraph_index") as u32,
        original_text: translation.get("original_text"),
        translated_text: translation.get("translated_text"),
        model_used: translation.get("model_used"),
    })
    .collect();
    let persisted = PersistedChapter {
        id: chapter_id,
        site: input.site.to_string(),
        novel_id: input.novel_id.to_string(),
        chapter_number,
        chapter_url: input.chapter_url.to_string(),
        title: input.title.map(str::to_string),
        subtitle: input.subtitle.map(str::to_string),
        original_content: input.original_content.to_string(),
        content_hash,
        status,
        translations,
    };
    Ok((persisted, display_number.unwrap_or(chapter_number)))
}

pub async fn get_persisted_chapter(
    site: &str,
    novel_id: &str,
    chapter_number: u32,
) -> Result<Option<PersistedChapter>, String> {
    get_persisted_chapter_with_pool(get_pool()?, site, novel_id, chapter_number).await
}

pub async fn get_persisted_chapter_with_pool(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
    chapter_number: u32,
) -> Result<Option<PersistedChapter>, String> {
    let mut chapter = read_chapter(pool, site, novel_id, chapter_number, None).await?;
    if let Some(row) = &mut chapter {
        row.chapter_number = chapter_number;
    }
    Ok(chapter)
}

pub(crate) async fn chapter_for_translation(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
    chapter_number: u32,
    episode: Option<&str>,
) -> Result<Option<PersistedChapter>, String> {
    let identity = if site == "kakuyomu" {
        Some(episode.ok_or("Kakuyomu 에피소드 ID가 필요합니다.")?)
    } else {
        None
    };
    read_chapter(pool, site, novel_id, chapter_number, identity).await
}

async fn read_chapter(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
    chapter_number: u32,
    episode: Option<&str>,
) -> Result<Option<PersistedChapter>, String> {
    let mut transaction = pool.begin().await.map_err(|error| error.to_string())?;
    let chapter_number = if site == "kakuyomu" {
        let number: Option<u32> = sqlx::query_scalar(
            "SELECT c.chapter_number FROM chapters c JOIN novels n ON n.id = c.novel_id
             WHERE n.site = 'kakuyomu' AND n.novel_id = ?1 AND c.episode_id IS NOT NULL
               AND c.status <> 'awaiting_body'
               AND (c.episode_id = ?2 OR (?2 IS NULL AND c.display_number = ?3))",
        )
        .bind(novel_id)
        .bind(episode)
        .bind(chapter_number)
        .fetch_optional(&mut *transaction)
        .await
        .map_err(|e| e.to_string())?;
        let Some(number) = number else {
            return Ok(None);
        };
        number
    } else {
        chapter_number
    };
    let row = sqlx::query(
        "SELECT chapters.id, novels.site, novels.novel_id, chapters.chapter_number,
                chapters.chapter_url, chapters.title, chapters.subtitle,
                chapters.original_content, chapters.content_hash, chapters.status
         FROM chapters
         INNER JOIN novels ON novels.id = chapters.novel_id
         WHERE novels.site = ? AND novels.novel_id = ? AND chapters.chapter_number = ?",
    )
    .bind(site)
    .bind(novel_id)
    .bind(i64::from(chapter_number))
    .fetch_optional(&mut *transaction)
    .await
    .map_err(|error| error.to_string())?;

    let Some(row) = row else {
        transaction
            .commit()
            .await
            .map_err(|error| error.to_string())?;
        return Ok(None);
    };
    let chapter_id = row.get::<i64, _>("id");
    let translations = sqlx::query(
        "SELECT id, paragraph_index, original_text, translated_text, model_used
         FROM translations
         WHERE chapter_id = ?
         ORDER BY paragraph_index",
    )
    .bind(chapter_id)
    .fetch_all(&mut *transaction)
    .await
    .map_err(|error| error.to_string())?
    .into_iter()
    .map(|translation| PersistedTranslation {
        id: translation.get("id"),
        paragraph_index: translation.get::<i64, _>("paragraph_index") as u32,
        original_text: translation.get("original_text"),
        translated_text: translation.get("translated_text"),
        model_used: translation.get("model_used"),
    })
    .collect();
    let title: Option<String> = row.get("title");
    let subtitle: Option<String> = row.get("subtitle");
    let original_content = row
        .get::<Option<String>, _>("original_content")
        .unwrap_or_default();
    let content_hash = row
        .get::<Option<String>, _>("content_hash")
        .unwrap_or_else(|| {
            chapter_content_hash(title.as_deref(), subtitle.as_deref(), &original_content)
        });
    let persisted = PersistedChapter {
        id: chapter_id,
        site: row.get("site"),
        novel_id: row.get("novel_id"),
        chapter_number: row.get::<i64, _>("chapter_number") as u32,
        chapter_url: row.get("chapter_url"),
        title,
        subtitle,
        original_content,
        content_hash,
        status: row.get("status"),
        translations,
    };
    transaction
        .commit()
        .await
        .map_err(|error| error.to_string())?;
    Ok(Some(persisted))
}

pub async fn persist_translations(
    context: TranslationPersistenceContext<'_>,
    mode: TranslationWriteMode,
    writes: &[TranslationWrite],
) -> Result<(), String> {
    persist_translations_with_pool(get_pool()?, context, mode, writes)
        .await
        .map(|_| ())
}

/// Returns whether the chapter is now marked as completed.
pub async fn persist_translations_with_pool(
    pool: &Pool<Sqlite>,
    context: TranslationPersistenceContext<'_>,
    mode: TranslationWriteMode,
    writes: &[TranslationWrite],
) -> Result<bool, String> {
    let mut connection = pool.acquire().await.map_err(|error| error.to_string())?;
    let mut transaction = begin_write_transaction(&mut connection).await?;
    let completed = persist_translations_in(&mut transaction, context, mode, writes).await?;
    transaction
        .commit()
        .await
        .map_err(|error| error.to_string())?;
    Ok(completed)
}

async fn persist_translations_in(
    transaction: &mut Transaction<'_, Sqlite>,
    context: TranslationPersistenceContext<'_>,
    mode: TranslationWriteMode,
    writes: &[TranslationWrite],
) -> Result<bool, String> {
    let chapter = sqlx::query(
        "SELECT chapters.id, chapters.title, chapters.subtitle,
                chapters.content_hash, chapters.original_content
         FROM chapters
         INNER JOIN novels ON novels.id = chapters.novel_id
         WHERE novels.site = ? AND novels.novel_id = ? AND chapters.chapter_number = ?",
    )
    .bind(context.site)
    .bind(context.novel_id)
    .bind(i64::from(context.chapter_number))
    .fetch_optional(&mut **transaction)
    .await
    .map_err(|error| error.to_string())?
    .ok_or_else(|| "저장할 챕터를 찾을 수 없습니다.".to_string())?;
    let chapter_id = chapter.get::<i64, _>("id");
    let original_content = chapter
        .get::<Option<String>, _>("original_content")
        .unwrap_or_default();
    let actual_content_hash = chapter
        .get::<Option<String>, _>("content_hash")
        .unwrap_or_else(|| {
            chapter_content_hash(
                chapter.get::<Option<String>, _>("title").as_deref(),
                chapter.get::<Option<String>, _>("subtitle").as_deref(),
                &original_content,
            )
        });
    if actual_content_hash != context.expected_content_hash {
        return Err("챕터 원문이 변경되어 번역 결과를 저장하지 않았습니다.".to_string());
    }
    let canonical_paragraphs = extract_chapter_paragraphs(&original_content);
    if let TranslationWriteMode::Full { body_length } = mode {
        if body_length != canonical_paragraphs.len() {
            return Err("저장할 본문 길이가 현재 챕터 원문과 일치하지 않습니다.".to_string());
        }
    }
    for write in writes {
        let Some(canonical_original) = canonical_paragraphs.get(write.paragraph_index) else {
            return Err("번역 문단 색인이 현재 챕터 원문 범위를 벗어났습니다.".to_string());
        };
        if canonical_original != &write.original_text {
            return Err("번역 문단 원문이 현재 챕터 원문과 일치하지 않습니다.".to_string());
        }
    }

    for write in writes {
        let paragraph_index = i64::try_from(write.paragraph_index)
            .map_err(|_| "paragraph index is too large".to_string())?;
        if let Some(translated_text) = write
            .translated_text
            .as_deref()
            .filter(|text| !text.is_empty())
        {
            sqlx::query(
                "INSERT INTO translations
                    (chapter_id, paragraph_index, original_text, translated_text, model_used)
                 VALUES (?, ?, ?, ?, ?)
                 ON CONFLICT(chapter_id, paragraph_index) DO UPDATE SET
                   original_text = excluded.original_text,
                   translated_text = excluded.translated_text,
                   model_used = excluded.model_used",
            )
            .bind(chapter_id)
            .bind(paragraph_index)
            .bind(&write.original_text)
            .bind(translated_text)
            .bind(context.model_used)
            .execute(&mut **transaction)
            .await
            .map_err(|error| error.to_string())?;
        } else {
            sqlx::query(
                "DELETE FROM translations
                 WHERE chapter_id = ? AND paragraph_index = ?
                   AND (? OR original_text <> ?)",
            )
            .bind(chapter_id)
            .bind(paragraph_index)
            .bind(write.untranslatable)
            .bind(&write.original_text)
            .execute(&mut **transaction)
            .await
            .map_err(|error| error.to_string())?;
        }
    }

    if let TranslationWriteMode::Full { body_length } = mode {
        let body_length =
            i64::try_from(body_length).map_err(|_| "body length is too large".to_string())?;
        sqlx::query(
            "DELETE FROM translations
             WHERE chapter_id = ? AND paragraph_index >= ?",
        )
        .bind(chapter_id)
        .bind(body_length)
        .execute(&mut **transaction)
        .await
        .map_err(|error| error.to_string())?;
    }

    let mut completed = false;
    match context.completion {
        TranslationCompletion::Clear => {
            delete_completion_marker(transaction, context).await?;
        }
        TranslationCompletion::MarkIfComplete => {
            let body_length = i64::try_from(canonical_paragraphs.len())
                .map_err(|_| "body length is too large".to_string())?;
            sqlx::query(
                "DELETE FROM translations
                 WHERE chapter_id = ? AND paragraph_index >= ?",
            )
            .bind(chapter_id)
            .bind(body_length)
            .execute(&mut **transaction)
            .await
            .map_err(|error| error.to_string())?;
            let translated_count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM translations
                 WHERE chapter_id = ? AND paragraph_index >= 0 AND paragraph_index < ?",
            )
            .bind(chapter_id)
            .bind(body_length)
            .fetch_one(&mut **transaction)
            .await
            .map_err(|error| error.to_string())?;
            if translated_count == body_length {
                sqlx::query(
                    "INSERT INTO completed_chapters
                        (site, novel_id, chapter_number, paragraph_count, completed_at)
                     VALUES (?, ?, ?, ?, CURRENT_TIMESTAMP)
                     ON CONFLICT(site, novel_id, chapter_number) DO UPDATE SET
                       paragraph_count = excluded.paragraph_count,
                       completed_at = CURRENT_TIMESTAMP",
                )
                .bind(context.site)
                .bind(context.novel_id)
                .bind(i64::from(context.chapter_number))
                .bind(body_length)
                .execute(&mut **transaction)
                .await
                .map_err(|error| error.to_string())?;
                completed = true;
            } else {
                delete_completion_marker(transaction, context).await?;
            }
        }
    }

    Ok(completed)
}

async fn delete_completion_marker(
    transaction: &mut sqlx::Transaction<'_, Sqlite>,
    context: TranslationPersistenceContext<'_>,
) -> Result<(), String> {
    sqlx::query(
        "DELETE FROM completed_chapters
         WHERE site = ? AND novel_id = ? AND chapter_number = ?",
    )
    .bind(context.site)
    .bind(context.novel_id)
    .bind(i64::from(context.chapter_number))
    .execute(&mut **transaction)
    .await
    .map_err(|error| error.to_string())?;
    Ok(())
}
#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{sqlite::SqlitePoolOptions, Pool, Sqlite};

    #[test]
    fn chapter_translation_texts_adds_a_subtitle_entry_only_when_requested() {
        // has_subtitle is part of the cache fingerprint, so every flow must build
        // the same entries for the same chapter.
        let body = vec!["本文1".to_string(), "本文2".to_string()];
        assert_eq!(
            chapter_translation_texts("題", "副題", true, body.clone()),
            vec!["題", "副題", "本文1", "本文2"]
        );
        assert_eq!(
            chapter_translation_texts("題", "", false, body),
            vec!["題", "本文1", "本文2"]
        );
    }

    #[test]
    fn chapter_content_hash_is_stable_lowercase_hex() {
        // Stored in chapters.content_hash; any format drift would mark every chapter as changed.
        assert_eq!(
            chapter_content_hash(Some("T"), None, "abc"),
            "b4a6df6d9b8e5843c26653be53c38526f4a2401c48c5d764bc9b0c5144b6dfa7"
        );
    }

    async fn setup_test_pool() -> Pool<Sqlite> {
        crate::db::open_test_database("sqlite::memory:").await
    }

    async fn insert_novel(pool: &Pool<Sqlite>, site: &str, novel_id: &str) {
        sqlx::query("INSERT INTO novels (site, novel_id, title) VALUES (?, ?, ?)")
            .bind(site)
            .bind(novel_id)
            .bind("작품")
            .execute(pool)
            .await
            .expect("insert novel");
    }

    async fn insert_chapter(pool: &Pool<Sqlite>) -> PersistedChapter {
        insert_chapter_with_content(pool, "<p>본문</p>").await
    }

    async fn insert_chapter_with_content(
        pool: &Pool<Sqlite>,
        original_content: &str,
    ) -> PersistedChapter {
        insert_novel(pool, "syosetu", "n1234").await;
        upsert_chapter_with_pool(
            pool,
            ChapterUpsert {
                site: "syosetu",
                novel_id: "n1234",
                chapter_number: 1,
                chapter_url: "https://example.invalid/1",
                title: Some("제목"),
                subtitle: None,
                original_content,
            },
        )
        .await
        .expect("insert chapter")
    }

    fn translation_context<'a>(
        chapter: &'a PersistedChapter,
        model_used: &'a str,
    ) -> TranslationPersistenceContext<'a> {
        TranslationPersistenceContext {
            site: &chapter.site,
            novel_id: &chapter.novel_id,
            chapter_number: chapter.chapter_number,
            expected_content_hash: &chapter.content_hash,
            model_used,
            completion: TranslationCompletion::Clear,
        }
    }

    #[tokio::test]
    async fn kakuyomu_inserting_at_a_saved_position_preserves_the_original_translation() {
        let pool = setup_test_pool().await;
        insert_novel(&pool, "kakuyomu", "42").await;
        let episode = ChapterUpsert {
            site: "kakuyomu",
            novel_id: "42",
            chapter_number: 2,
            chapter_url: "https://kakuyomu.jp/works/42/episodes/99999999999999999999",
            title: Some("Title"),
            subtitle: None,
            original_content: "<p>original</p>",
        };
        let original = upsert_chapter_with_pool(&pool, episode).await.unwrap();
        let mut context = translation_context(&original, "model");
        context.completion = TranslationCompletion::MarkIfComplete;
        persist_translations_with_pool(
            &pool,
            context,
            TranslationWriteMode::Full { body_length: 1 },
            &[TranslationWrite::success(0, "original", "translated")],
        )
        .await
        .unwrap();

        let inserted = upsert_chapter_with_pool(
            &pool,
            ChapterUpsert {
                chapter_url: "https://kakuyomu.jp/works/42/episodes/111",
                original_content: "<p>inserted</p>",
                ..episode
            },
        )
        .await
        .unwrap();
        assert_ne!(original.id, inserted.id);
        assert!(inserted.translations.is_empty());
        let visible: Vec<i64> =
            sqlx::query_scalar("SELECT id FROM chapters WHERE display_number = 2")
                .fetch_all(&pool)
                .await
                .unwrap();
        assert_eq!(visible, [inserted.id]);

        let moved = upsert_chapter_with_pool(
            &pool,
            ChapterUpsert {
                chapter_number: 3,
                ..episode
            },
        )
        .await
        .unwrap();
        assert_eq!(moved.id, original.id);
        assert_eq!(moved.translations[0].translated_text, "translated");
    }

    #[tokio::test]
    async fn insert_and_read_returns_raw_chapter_content() {
        let pool = setup_test_pool().await;
        insert_novel(&pool, "syosetu", "n1234").await;

        let inserted = upsert_chapter_with_pool(
            &pool,
            ChapterUpsert {
                site: "syosetu",
                novel_id: "n1234",
                chapter_number: 7,
                chapter_url: "https://ncode.syosetu.com/n1234/7/",
                title: Some("제7화"),
                subtitle: Some("출발"),
                original_content: "<p>첫 문장</p>\n<p>둘째 문장</p>",
            },
        )
        .await
        .expect("upsert chapter");

        let persisted = get_persisted_chapter_with_pool(&pool, "syosetu", "n1234", 7)
            .await
            .expect("read chapter")
            .expect("chapter exists");

        assert_eq!(persisted.id, inserted.id);
        assert_eq!(persisted.site, "syosetu");
        assert_eq!(persisted.novel_id, "n1234");
        assert_eq!(persisted.chapter_number, 7);
        assert_eq!(persisted.chapter_url, "https://ncode.syosetu.com/n1234/7/");
        assert_eq!(persisted.title.as_deref(), Some("제7화"));
        assert_eq!(persisted.subtitle.as_deref(), Some("출발"));
        assert_eq!(
            persisted.original_content,
            "<p>첫 문장</p>\n<p>둘째 문장</p>"
        );
        assert!(persisted.translations.is_empty());
    }

    #[tokio::test]
    async fn reparsing_updates_same_chapter_row_without_changing_id() {
        let pool = setup_test_pool().await;
        insert_novel(&pool, "syosetu", "n1234").await;
        let original = upsert_chapter_with_pool(
            &pool,
            ChapterUpsert {
                site: "syosetu",
                novel_id: "n1234",
                chapter_number: 3,
                chapter_url: "https://example.invalid/old",
                title: Some("옛 제목"),
                subtitle: None,
                original_content: "<p>옛 본문</p>",
            },
        )
        .await
        .expect("insert chapter");

        let updated = upsert_chapter_with_pool(
            &pool,
            ChapterUpsert {
                site: "syosetu",
                novel_id: "n1234",
                chapter_number: 3,
                chapter_url: "https://example.invalid/new",
                title: Some("새 제목"),
                subtitle: Some("새 부제"),
                original_content: "<p>새 본문</p>",
            },
        )
        .await
        .expect("update chapter");

        assert_eq!(updated.id, original.id);
        assert_eq!(updated.chapter_url, "https://example.invalid/new");
        assert_eq!(updated.title.as_deref(), Some("새 제목"));
        assert_eq!(updated.subtitle.as_deref(), Some("새 부제"));
        assert_eq!(updated.original_content, "<p>새 본문</p>");
    }

    #[tokio::test]
    async fn same_external_novel_id_is_isolated_by_site() {
        let pool = setup_test_pool().await;
        insert_novel(&pool, "syosetu", "shared-id").await;
        insert_novel(&pool, "nocturne", "shared-id").await;

        for (site, content) in [("syosetu", "일반 본문"), ("nocturne", "성인 본문")] {
            upsert_chapter_with_pool(
                &pool,
                ChapterUpsert {
                    site,
                    novel_id: "shared-id",
                    chapter_number: 1,
                    chapter_url: "https://example.invalid/1",
                    title: None,
                    subtitle: None,
                    original_content: content,
                },
            )
            .await
            .expect("upsert site-scoped chapter");
        }

        let syosetu = get_persisted_chapter_with_pool(&pool, "syosetu", "shared-id", 1)
            .await
            .expect("read Syosetu")
            .expect("Syosetu chapter exists");
        let nocturne = get_persisted_chapter_with_pool(&pool, "nocturne", "shared-id", 1)
            .await
            .expect("read Nocturne")
            .expect("Nocturne chapter exists");

        assert_ne!(syosetu.id, nocturne.id);
        assert_eq!(syosetu.original_content, "일반 본문");
        assert_eq!(nocturne.original_content, "성인 본문");
    }

    #[tokio::test]
    async fn translation_writes_are_returned_in_paragraph_order() {
        let pool = setup_test_pool().await;
        let chapter = insert_chapter_with_content(&pool, "<p>첫</p><p>둘</p><p>셋</p>").await;
        let writes = vec![
            TranslationWrite::success(2, "셋", "셋 번역"),
            TranslationWrite::success(0, "첫", "첫 번역"),
            TranslationWrite::success(1, "둘", "둘 번역"),
        ];

        persist_translations_with_pool(
            &pool,
            translation_context(&chapter, "test-model"),
            TranslationWriteMode::Full { body_length: 3 },
            &writes,
        )
        .await
        .expect("persist translations");

        let chapter = get_persisted_chapter_with_pool(&pool, "syosetu", "n1234", 1)
            .await
            .expect("read chapter")
            .expect("chapter exists");
        assert_eq!(
            chapter
                .translations
                .iter()
                .map(|row| (
                    row.paragraph_index,
                    row.original_text.as_str(),
                    row.translated_text.as_str()
                ))
                .collect::<Vec<_>>(),
            vec![
                (0, "첫", "첫 번역"),
                (1, "둘", "둘 번역"),
                (2, "셋", "셋 번역"),
            ]
        );
    }

    #[tokio::test]
    async fn full_failed_write_keeps_unchanged_successes() {
        let pool = setup_test_pool().await;
        let chapter = insert_chapter_with_content(&pool, "<p>같은 원문</p><p>옛 원문</p>").await;
        let initial = vec![
            TranslationWrite::success(0, "같은 원문", "기존 번역 0"),
            TranslationWrite::success(1, "옛 원문", "기존 번역 1"),
        ];
        persist_translations_with_pool(
            &pool,
            translation_context(&chapter, "old-model"),
            TranslationWriteMode::Full { body_length: 2 },
            &initial,
        )
        .await
        .expect("persist initial translations");
        let original_id = get_persisted_chapter_with_pool(&pool, "syosetu", "n1234", 1)
            .await
            .expect("read initial")
            .expect("chapter exists")
            .translations[0]
            .id;

        let updated = vec![
            TranslationWrite::failed(0, "같은 원문"),
            TranslationWrite::failed(1, "옛 원문"),
        ];
        persist_translations_with_pool(
            &pool,
            translation_context(&chapter, "new-model"),
            TranslationWriteMode::Full { body_length: 2 },
            &updated,
        )
        .await
        .expect("persist full update");

        let rows = get_persisted_chapter_with_pool(&pool, "syosetu", "n1234", 1)
            .await
            .expect("read updated")
            .expect("chapter exists")
            .translations;
        assert_eq!(rows.len(), 2);
        assert_eq!(rows[0].id, original_id);
        assert_eq!(rows[0].translated_text, "기존 번역 0");
        assert_eq!(rows[1].translated_text, "기존 번역 1");
    }

    #[tokio::test]
    async fn retry_write_merges_only_supplied_indices_without_blanking_successes() {
        let pool = setup_test_pool().await;
        let chapter = insert_chapter_with_content(&pool, "<p>첫</p><p>둘</p><p>셋</p>").await;
        let initial = vec![
            TranslationWrite::success(0, "첫", "번역 0"),
            TranslationWrite::success(1, "둘", "번역 1"),
            TranslationWrite::success(2, "셋", "번역 2"),
        ];
        persist_translations_with_pool(
            &pool,
            translation_context(&chapter, "old-model"),
            TranslationWriteMode::Full { body_length: 3 },
            &initial,
        )
        .await
        .expect("persist initial translations");
        let original_ids = get_persisted_chapter_with_pool(&pool, "syosetu", "n1234", 1)
            .await
            .expect("read initial translations")
            .expect("chapter exists")
            .translations
            .into_iter()
            .map(|row| row.id)
            .collect::<Vec<_>>();

        let retry = vec![
            TranslationWrite::success(1, "둘", "재시도 번역 1"),
            TranslationWrite::failed(2, "셋"),
        ];
        persist_translations_with_pool(
            &pool,
            translation_context(&chapter, "retry-model"),
            TranslationWriteMode::Retry,
            &retry,
        )
        .await
        .expect("persist retry");

        let rows = get_persisted_chapter_with_pool(&pool, "syosetu", "n1234", 1)
            .await
            .expect("read merged")
            .expect("chapter exists")
            .translations;
        assert_eq!(rows.len(), 3);
        assert_eq!(rows[0].translated_text, "번역 0");
        assert_eq!(rows[1].id, original_ids[1]);
        assert_eq!(rows[1].translated_text, "재시도 번역 1");
        assert_eq!(rows[1].model_used.as_deref(), Some("retry-model"));
        assert_eq!(rows[2].translated_text, "번역 2");
    }

    #[tokio::test]
    async fn completion_marker_follows_translation_outcome_atomically() {
        let pool = setup_test_pool().await;
        let chapter = insert_chapter_with_content(&pool, "<p>첫</p><p>둘</p>").await;
        let mut complete_context = translation_context(&chapter, "model");
        complete_context.completion = TranslationCompletion::MarkIfComplete;
        persist_translations_with_pool(
            &pool,
            complete_context,
            TranslationWriteMode::Full { body_length: 2 },
            &[
                TranslationWrite::success(0, "첫", "번역 0"),
                TranslationWrite::success(1, "둘", "번역 1"),
            ],
        )
        .await
        .expect("persist complete translation");

        let completed_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM completed_chapters
             WHERE site = ? AND novel_id = ? AND chapter_number = ?",
        )
        .bind("syosetu")
        .bind("n1234")
        .bind(1_i64)
        .fetch_one(&pool)
        .await
        .expect("read completion");
        assert_eq!(completed_count, 1);

        let mut partial_context = translation_context(&chapter, "retry-model");
        partial_context.completion = TranslationCompletion::Clear;
        persist_translations_with_pool(
            &pool,
            partial_context,
            TranslationWriteMode::Retry,
            &[TranslationWrite::failed(1, "둘")],
        )
        .await
        .expect("persist partial retry");

        let completed_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM completed_chapters
             WHERE site = ? AND novel_id = ? AND chapter_number = ?",
        )
        .bind("syosetu")
        .bind("n1234")
        .bind(1_i64)
        .fetch_one(&pool)
        .await
        .expect("read cleared completion");
        assert_eq!(completed_count, 0);
    }

    #[tokio::test]
    async fn invalid_late_write_rolls_back_earlier_updates_in_transaction() {
        let pool = setup_test_pool().await;
        let chapter = insert_chapter_with_content(&pool, "<p>첫</p>").await;
        persist_translations_with_pool(
            &pool,
            translation_context(&chapter, "old-model"),
            TranslationWriteMode::Full { body_length: 1 },
            &[TranslationWrite::success(0, "첫", "원래 번역")],
        )
        .await
        .expect("persist initial translation");

        let error = persist_translations_with_pool(
            &pool,
            translation_context(&chapter, "new-model"),
            TranslationWriteMode::Retry,
            &[
                TranslationWrite::success(0, "첫", "롤백될 번역"),
                TranslationWrite::success(usize::MAX, "잘못된 색인", "실패"),
            ],
        )
        .await
        .expect_err("oversized paragraph index must fail");
        assert!(error.contains("색인"));

        let rows = get_persisted_chapter_with_pool(&pool, "syosetu", "n1234", 1)
            .await
            .expect("read after rollback")
            .expect("chapter exists")
            .translations;
        assert_eq!(rows.len(), 1);
        assert_eq!(rows[0].translated_text, "원래 번역");
        assert_eq!(rows[0].model_used.as_deref(), Some("old-model"));
    }

    #[tokio::test]
    async fn reparsing_changed_title_invalidates_existing_translations() {
        let pool = setup_test_pool().await;
        let chapter = insert_chapter(&pool).await;
        persist_translations_with_pool(
            &pool,
            translation_context(&chapter, "old-model"),
            TranslationWriteMode::Full { body_length: 1 },
            &[TranslationWrite::success(0, "본문", "기존 번역")],
        )
        .await
        .expect("persist original translation");
        sqlx::query(
            "INSERT INTO completed_chapters
                (site, novel_id, chapter_number, paragraph_count)
             VALUES (?, ?, ?, ?)",
        )
        .bind("syosetu")
        .bind("n1234")
        .bind(1_i64)
        .bind(1_i64)
        .execute(&pool)
        .await
        .expect("mark original chapter complete");

        let reparsed = upsert_chapter_with_pool(
            &pool,
            ChapterUpsert {
                site: "syosetu",
                novel_id: "n1234",
                chapter_number: 1,
                chapter_url: "https://example.invalid/1",
                title: Some("수정된 제목"),
                subtitle: None,
                original_content: "<p>본문</p>",
            },
        )
        .await
        .expect("reparse changed chapter");

        assert_eq!(reparsed.id, chapter.id);
        assert!(reparsed.translations.is_empty());
        let completion_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM completed_chapters
             WHERE site = ? AND novel_id = ? AND chapter_number = ?",
        )
        .bind("syosetu")
        .bind("n1234")
        .bind(1_i64)
        .fetch_one(&pool)
        .await
        .expect("read completion state");
        assert_eq!(completion_count, 0);
    }

    #[tokio::test]
    async fn stale_translation_revision_is_rejected_after_reparse() {
        let pool = setup_test_pool().await;
        let chapter = insert_chapter(&pool).await;
        upsert_chapter_with_pool(
            &pool,
            ChapterUpsert {
                site: "syosetu",
                novel_id: "n1234",
                chapter_number: 1,
                chapter_url: "https://example.invalid/1",
                title: Some("제목"),
                subtitle: None,
                original_content: "<p>새 본문</p>",
            },
        )
        .await
        .expect("reparse before stale translation finishes");

        let error = persist_translations_with_pool(
            &pool,
            translation_context(&chapter, "old-model"),
            TranslationWriteMode::Full { body_length: 1 },
            &[TranslationWrite::success(0, "본문", "늦게 도착한 번역")],
        )
        .await
        .expect_err("stale revision must not be persisted");

        assert!(error.contains("변경"));
        let current = get_persisted_chapter_with_pool(&pool, "syosetu", "n1234", 1)
            .await
            .expect("read current chapter")
            .expect("chapter exists");
        assert!(current.translations.is_empty());
    }

    #[tokio::test]
    async fn persistence_rejects_original_text_outside_the_canonical_revision() {
        let pool = setup_test_pool().await;
        let chapter = insert_chapter(&pool).await;

        let error = persist_translations_with_pool(
            &pool,
            translation_context(&chapter, "test-model"),
            TranslationWriteMode::Full { body_length: 1 },
            &[TranslationWrite::success(0, "변조된 본문", "번역")],
        )
        .await
        .expect_err("non-canonical original text must be rejected");

        assert!(error.contains("원문"));
    }

    #[tokio::test]
    async fn complete_persistence_marks_the_revision_in_the_same_transaction() {
        let pool = setup_test_pool().await;
        let chapter = insert_chapter(&pool).await;
        let context = TranslationPersistenceContext {
            site: &chapter.site,
            novel_id: &chapter.novel_id,
            chapter_number: chapter.chapter_number,
            expected_content_hash: &chapter.content_hash,
            model_used: "test-model",
            completion: TranslationCompletion::MarkIfComplete,
        };

        persist_translations_with_pool(
            &pool,
            context,
            TranslationWriteMode::Full { body_length: 1 },
            &[TranslationWrite::success(0, "본문", "번역")],
        )
        .await
        .expect("persist and complete");

        let completion_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM completed_chapters
             WHERE site = ? AND novel_id = ? AND chapter_number = ?",
        )
        .bind("syosetu")
        .bind("n1234")
        .bind(1_i64)
        .fetch_one(&pool)
        .await
        .expect("read completion");
        assert_eq!(completion_count, 1);
    }

    #[tokio::test]
    async fn write_transaction_reserves_sqlite_writer_before_reading() {
        let database_path = std::env::temp_dir().join(format!(
            "transnovel-persistence-race-{}.db",
            uuid::Uuid::new_v4()
        ));
        let database_url = format!("sqlite:{}", database_path.display());
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(
                crate::db::sqlite_connect_options(&database_url)
                    .expect("SQLite connect options"),
            )
            .await
            .expect("create file-backed pool");
        sqlx::query(include_str!("../db/migrations/001_initial.sql"))
            .execute(&pool)
            .await
            .expect("apply initial schema");

        let mut persistence_connection = pool.acquire().await.expect("persistence connection");
        let mut persistence_transaction =
            begin_write_transaction(&mut persistence_connection)
                .await
                .expect("begin persistence transaction");
        sqlx::query("SELECT COUNT(*) FROM chapters")
            .fetch_one(&mut *persistence_transaction)
            .await
            .expect("read inside persistence transaction");

        let mut competing_connection = pool.acquire().await.expect("competing connection");
        sqlx::query("PRAGMA busy_timeout = 0")
            .execute(&mut *competing_connection)
            .await
            .expect("disable waiting for the competing writer");
        let competing_error = competing_connection
            .begin_with("BEGIN IMMEDIATE")
            .await
            .expect_err("persistence transaction must already reserve the SQLite writer");
        assert!(
            competing_error.to_string().contains("database is locked"),
            "unexpected competing writer error: {competing_error}"
        );

        persistence_transaction
            .rollback()
            .await
            .expect("rollback persistence transaction");
        let competing_transaction = competing_connection
            .begin_with("BEGIN IMMEDIATE")
            .await
            .expect("writer lock must be released after rollback");
        competing_transaction
            .rollback()
            .await
            .expect("rollback competing transaction");
        drop(persistence_connection);
        drop(competing_connection);
        pool.close().await;
        let _ = std::fs::remove_file(database_path);
    }

    /// The chapter of `insert_chapter`, complete: one translation and its marker.
    async fn insert_completed_chapter(pool: &Pool<Sqlite>) -> PersistedChapter {
        let chapter = insert_chapter(pool).await;
        persist_translations_with_pool(
            pool,
            TranslationPersistenceContext {
                completion: TranslationCompletion::MarkIfComplete,
                ..translation_context(&chapter, "model")
            },
            TranslationWriteMode::Full { body_length: 1 },
            &[TranslationWrite::success(0, "본문", "번역")],
        )
        .await
        .expect("persist the translation of the stored revision");
        chapter
    }

    fn fetched_source(original_content: &str) -> ChapterUpsert<'_> {
        ChapterUpsert {
            site: "syosetu",
            novel_id: "n1234",
            chapter_number: 1,
            chapter_url: "https://example.invalid/1",
            title: Some("제목"),
            subtitle: None,
            original_content,
        }
    }

    async fn completion_marker_count(pool: &Pool<Sqlite>) -> i64 {
        sqlx::query_scalar("SELECT COUNT(*) FROM completed_chapters")
            .fetch_one(pool)
            .await
            .expect("count completion markers")
    }

    async fn stored_chapter(pool: &Pool<Sqlite>) -> PersistedChapter {
        get_persisted_chapter_with_pool(pool, "syosetu", "n1234", 1)
            .await
            .expect("read chapter")
            .expect("chapter exists")
    }

    /// The source write of `store_fetched_chapter_translation_with_pool`, alone.
    async fn write_fetched_chapter(
        pool: &Pool<Sqlite>,
        input: ChapterUpsert<'_>,
        before_fetch: &StoredRevisions,
    ) -> Result<PersistedChapter, String> {
        let mut connection = pool.acquire().await.expect("connection");
        let mut transaction = begin_write_transaction(&mut connection).await?;
        let (persisted, _) =
            write_chapter_in(&mut transaction, input, Some(before_fetch), None).await?;
        transaction.commit().await.expect("commit");
        Ok(persisted)
    }

    #[tokio::test]
    async fn a_source_fetched_before_a_newer_revision_was_stored_does_not_replace_it() {
        let pool = setup_test_pool().await;
        insert_novel(&pool, "syosetu", "n1234").await;
        // The fetch began when the chapter was not stored yet.
        let before_fetch = stored_chapter_revisions_with_pool(&pool, "syosetu", "n1234")
            .await
            .expect("read stored revisions");
        // While the fetch ran, the reader opened the chapter and translated it.
        let newer = upsert_chapter_with_pool(&pool, fetched_source("<p>본문</p>"))
            .await
            .expect("store the newer revision");
        persist_translations_with_pool(
            &pool,
            TranslationPersistenceContext {
                completion: TranslationCompletion::MarkIfComplete,
                ..translation_context(&newer, "model")
            },
            TranslationWriteMode::Full { body_length: 1 },
            &[TranslationWrite::success(0, "본문", "번역")],
        )
        .await
        .expect("persist the translation of the newer revision");

        let error =
            write_fetched_chapter(&pool, fetched_source("<p>오래된 본문</p>"), &before_fetch)
                .await
                .expect_err("the older source must not replace the newer revision");

        assert!(error.contains("덮어쓰지"), "{error}");
        let after = stored_chapter(&pool).await;
        assert_eq!(after.content_hash, newer.content_hash);
        assert_eq!(after.translations.len(), 1);
        assert_eq!(completion_marker_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn a_fetched_source_replaces_the_revision_that_was_stored_when_its_fetch_began() {
        let pool = setup_test_pool().await;
        let stored = insert_completed_chapter(&pool).await;
        let before_fetch = stored_chapter_revisions_with_pool(&pool, "syosetu", "n1234")
            .await
            .expect("read stored revisions");

        let written =
            write_fetched_chapter(&pool, fetched_source("<p>고친 본문</p>"), &before_fetch)
                .await
                .expect("store the changed source");

        assert_ne!(written.content_hash, stored.content_hash);
        // The same invalidation as an interactive reload of a changed chapter.
        assert!(stored_chapter(&pool).await.translations.is_empty());
        assert_eq!(completion_marker_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn a_fetched_source_equal_to_the_stored_one_keeps_its_translations() {
        let pool = setup_test_pool().await;
        insert_novel(&pool, "syosetu", "n1234").await;
        let before_fetch = stored_chapter_revisions_with_pool(&pool, "syosetu", "n1234")
            .await
            .expect("read stored revisions");
        // Stored while the fetch ran, with the same content that the fetch returns.
        let stored = insert_completed_chapter_without_novel(&pool).await;

        let written = write_fetched_chapter(&pool, fetched_source("<p>본문</p>"), &before_fetch)
            .await
            .expect("an equal source is accepted");

        assert_eq!(written.content_hash, stored.content_hash);
        assert_eq!(stored_chapter(&pool).await.translations.len(), 1);
        assert_eq!(completion_marker_count(&pool).await, 1);
    }

    async fn insert_completed_chapter_without_novel(pool: &Pool<Sqlite>) -> PersistedChapter {
        let chapter = upsert_chapter_with_pool(pool, fetched_source("<p>본문</p>"))
            .await
            .expect("insert chapter");
        persist_translations_with_pool(
            pool,
            TranslationPersistenceContext {
                completion: TranslationCompletion::MarkIfComplete,
                ..translation_context(&chapter, "model")
            },
            TranslationWriteMode::Full { body_length: 1 },
            &[TranslationWrite::success(0, "본문", "번역")],
        )
        .await
        .expect("persist translation");
        chapter
    }

    #[tokio::test]
    async fn persistence_reports_whether_it_marked_the_chapter_as_completed() {
        let pool = setup_test_pool().await;
        let chapter = insert_chapter_with_content(&pool, "<p>광고</p><p>본문</p>").await;
        let context = TranslationPersistenceContext {
            completion: TranslationCompletion::MarkIfComplete,
            ..translation_context(&chapter, "model")
        };

        // One body paragraph has no translation: stored, but not completed.
        let incomplete = persist_translations_with_pool(
            &pool,
            context,
            TranslationWriteMode::Full { body_length: 2 },
            &[
                TranslationWrite::failed(0, "광고"),
                TranslationWrite::success(1, "본문", "번역"),
            ],
        )
        .await
        .expect("persist incomplete chapter");
        assert!(!incomplete);
        assert_eq!(completion_marker_count(&pool).await, 0);

        let complete = persist_translations_with_pool(
            &pool,
            context,
            TranslationWriteMode::Retry,
            &[TranslationWrite::success(0, "광고", "광고 번역")],
        )
        .await
        .expect("persist the missing paragraph");
        assert!(complete);
        assert_eq!(completion_marker_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn a_source_that_would_be_refused_is_reported_before_anything_is_written() {
        let pool = setup_test_pool().await;
        insert_novel(&pool, "syosetu", "n1234").await;
        let before_fetch = stored_chapter_revisions_with_pool(&pool, "syosetu", "n1234")
            .await
            .expect("read stored revisions");
        // A chapter that is not stored: every source is accepted.
        ensure_fetched_chapter_is_current_with_pool(
            &pool,
            fetched_source("<p>본문</p>"),
            &before_fetch,
        )
        .await
        .expect("the first source of a chapter is accepted");

        // Stored while the fetch ran.
        let stored = insert_completed_chapter_without_novel(&pool).await;
        let error = ensure_fetched_chapter_is_current_with_pool(
            &pool,
            fetched_source("<p>오래된 본문</p>"),
            &before_fetch,
        )
        .await
        .expect_err("a source that differs from the newer revision is refused");
        assert!(error.contains("덮어쓰지"), "{error}");
        ensure_fetched_chapter_is_current_with_pool(
            &pool,
            fetched_source("<p>본문</p>"),
            &before_fetch,
        )
        .await
        .expect("a source equal to the newer revision is accepted");

        // A fetch that began after the revision was stored replaces it: the source
        // changed on the site.
        let before_fetch = stored_chapter_revisions_with_pool(&pool, "syosetu", "n1234")
            .await
            .expect("read stored revisions");
        ensure_fetched_chapter_is_current_with_pool(
            &pool,
            fetched_source("<p>고친 본문</p>"),
            &before_fetch,
        )
        .await
        .expect("a changed source is accepted");

        // The check wrote nothing.
        let after = stored_chapter(&pool).await;
        assert_eq!(after.content_hash, stored.content_hash);
        assert_eq!(after.translations.len(), 1);
        assert_eq!(completion_marker_count(&pool).await, 1);
    }

    #[tokio::test]
    async fn a_paragraph_without_translatable_text_loses_its_older_row_in_every_write_mode() {
        for mode in [
            TranslationWriteMode::Full { body_length: 2 },
            TranslationWriteMode::Retry,
        ] {
            let pool = setup_test_pool().await;
            let chapter = insert_chapter_with_content(&pool, "<p>광고</p><p>본문</p>").await;
            let context = TranslationPersistenceContext {
                completion: TranslationCompletion::MarkIfComplete,
                ..translation_context(&chapter, "model")
            };
            persist_translations_with_pool(
                &pool,
                context,
                TranslationWriteMode::Full { body_length: 2 },
                &[
                    TranslationWrite::success(0, "광고", "광고 번역"),
                    TranslationWrite::success(1, "본문", "번역"),
                ],
            )
            .await
            .expect("persist the complete chapter");

            // A substitution rule now removes the first paragraph.
            let writes = [
                TranslationWrite::untranslatable(0, "광고"),
                TranslationWrite::success(1, "본문", "새 번역"),
            ];
            let completed = persist_translations_with_pool(&pool, context, mode, &writes)
                .await
                .expect("persist the later write");

            assert!(!completed, "{mode:?}");
            let rows = stored_chapter(&pool).await.translations;
            assert_eq!(rows.len(), 1, "{mode:?}");
            assert_eq!(rows[0].original_text, "본문");
            assert_eq!(completion_marker_count(&pool).await, 0, "{mode:?}");
        }
    }

    #[tokio::test]
    async fn a_retry_does_not_complete_a_chapter_with_the_row_from_before_a_rule() {
        let pool = setup_test_pool().await;
        let chapter = insert_chapter_with_content(&pool, "<p>광고</p><p>본문</p>").await;
        let context = TranslationPersistenceContext {
            completion: TranslationCompletion::MarkIfComplete,
            ..translation_context(&chapter, "model")
        };
        let complete = persist_translations_with_pool(
            &pool,
            context,
            TranslationWriteMode::Full { body_length: 2 },
            &[
                TranslationWrite::success(0, "광고", "광고 번역"),
                TranslationWrite::success(1, "본문", "번역"),
            ],
        )
        .await
        .expect("persist the complete chapter");
        assert!(complete);

        // A substitution rule now removes the first paragraph, and the translation of
        // the second one fails when the chapter is opened again.
        let incomplete = persist_translations_with_pool(
            &pool,
            TranslationPersistenceContext {
                completion: TranslationCompletion::Clear,
                ..context
            },
            TranslationWriteMode::Full { body_length: 2 },
            &[
                TranslationWrite::untranslatable(0, "광고"),
                TranslationWrite::failed(1, "본문"),
            ],
        )
        .await
        .expect("persist the later write");
        assert!(!incomplete);
        // The failed paragraph keeps the translation of its unchanged original.
        assert_eq!(stored_chapter(&pool).await.translations.len(), 1);

        // The reader retries the failed paragraph only.
        let retried = persist_translations_with_pool(
            &pool,
            context,
            TranslationWriteMode::Retry,
            &[TranslationWrite::success(1, "본문", "새 번역")],
        )
        .await
        .expect("persist the retry");

        assert!(!retried);
        assert_eq!(completion_marker_count(&pool).await, 0);
    }

    #[tokio::test]
    async fn a_source_without_a_body_does_not_replace_a_chapter_with_a_body() {
        let pool = setup_test_pool().await;
        let before = insert_chapter(&pool).await;
        let completed = persist_translations_with_pool(
            &pool,
            TranslationPersistenceContext {
                completion: TranslationCompletion::MarkIfComplete,
                ..translation_context(&before, "model")
            },
            TranslationWriteMode::Full { body_length: 1 },
            &[TranslationWrite::success(0, "본문", "번역")],
        )
        .await
        .expect("persist translation");
        assert!(completed);
        let source = |original_content| ChapterUpsert {
            site: "syosetu",
            novel_id: "n1234",
            chapter_number: 1,
            chapter_url: "https://example.invalid/1",
            title: Some("제목"),
            subtitle: None,
            original_content,
        };

        for body in ["", "<div></div>", "<p> </p>"] {
            let result = upsert_chapter_with_pool(&pool, source(body)).await;
            assert!(result.is_err(), "{body:?} replaced the chapter");
        }

        let after = get_persisted_chapter_with_pool(&pool, "syosetu", "n1234", 1)
            .await
            .expect("read chapter")
            .expect("chapter exists");
        assert_eq!(after.content_hash, before.content_hash);
        assert_eq!(after.translations.len(), 1);
        assert_eq!(
            is_chapter_completed_with_pool(&pool, "syosetu", "n1234", 1).await,
            Ok(true)
        );
    }

    #[tokio::test]
    async fn a_new_chapter_without_a_body_is_stored_and_can_get_a_body_later() {
        let pool = setup_test_pool().await;
        insert_chapter_with_content(&pool, "<div></div>").await;

        let filled = upsert_chapter_with_pool(
            &pool,
            ChapterUpsert {
                site: "syosetu",
                novel_id: "n1234",
                chapter_number: 1,
                chapter_url: "https://example.invalid/1",
                title: Some("제목"),
                subtitle: None,
                original_content: "<p>본문</p>",
            },
        )
        .await
        .expect("replace the empty chapter");

        assert_eq!(filled.original_content, "<p>본문</p>");
    }

    #[tokio::test]
    async fn a_completion_marker_is_read_for_its_own_chapter_only() {
        let pool = setup_test_pool().await;
        sqlx::query(
            "INSERT INTO completed_chapters (site, novel_id, chapter_number, paragraph_count)
             VALUES ('syosetu', 'n1234', 1, 1)",
        )
        .execute(&pool)
        .await
        .expect("insert marker");

        let completed = |site, novel_id, chapter| {
            is_chapter_completed_with_pool(&pool, site, novel_id, chapter)
        };
        assert_eq!(completed("syosetu", "n1234", 1).await, Ok(true));
        assert_eq!(completed("syosetu", "n1234", 2).await, Ok(false));
        assert_eq!(completed("nocturne", "n1234", 1).await, Ok(false));

        sqlx::query("DELETE FROM completed_chapters")
            .execute(&pool)
            .await
            .expect("clear the markers");
        assert_eq!(completed("syosetu", "n1234", 1).await, Ok(false));
    }

    const EPISODE_A: &str = "https://kakuyomu.jp/works/42/episodes/100";
    const EPISODE_B: &str = "https://kakuyomu.jp/works/42/episodes/200";

    fn kakuyomu_catalog(urls: &[&str]) -> SeriesInfo {
        SeriesInfo {
            site: "kakuyomu".into(),
            novel_id: "42".into(),
            title: "Work".into(),
            author: None,
            total_chapters: urls.len() as u32,
            chapters: (1..)
                .zip(urls)
                .map(|(number, url)| crate::models::novel::ChapterInfo {
                    number,
                    url: url.to_string(),
                    title: None,
                    status: "pending".into(),
                    published_at: None,
                    revised_at: None,
                })
                .collect(),
        }
    }

    fn kakuyomu_source(chapter_number: u32, original_content: &str) -> ChapterUpsert<'_> {
        ChapterUpsert {
            site: "kakuyomu",
            novel_id: "42",
            chapter_number,
            chapter_url: EPISODE_A,
            title: Some("Title"),
            subtitle: None,
            original_content,
        }
    }

    async fn kakuyomu_request(pool: &Pool<Sqlite>) -> KakuyomuRequest {
        KakuyomuRequest::for_url(pool, EPISODE_A)
            .await
            .unwrap()
            .unwrap()
    }

    async fn store_background(
        pool: &Pool<Sqlite>,
        source: ChapterUpsert<'_>,
        request: KakuyomuRequest,
        before_fetch: &StoredRevisions,
    ) -> Result<bool, String> {
        let original = extract_chapter_paragraphs(source.original_content).remove(0);
        store_fetched_chapter_translation_with_pool(
            pool,
            FetchedChapterTranslation {
                source,
                kakuyomu: Some(request),
                before_fetch,
                novel_title: None,
                model_used: "model",
                mode: TranslationWriteMode::Full { body_length: 1 },
                writes: &[TranslationWrite::success(0, &original, "translated")],
            },
        )
        .await
    }

    #[tokio::test]
    async fn a_background_kakuyomu_result_follows_its_episode_and_keeps_the_readers_request() {
        let pool = setup_test_pool().await;
        let reader = kakuyomu_request(&pool).await;
        prepare_kakuyomu_chapter(&pool, &kakuyomu_catalog(&[EPISODE_A]), EPISODE_A, reader)
            .await
            .unwrap();
        let before_fetch = stored_chapter_revisions_with_pool(&pool, "kakuyomu", "42")
            .await
            .unwrap();
        let background = kakuyomu_request(&pool).await;
        prepare_background_kakuyomu_chapter(
            &pool,
            &kakuyomu_catalog(&[EPISODE_A]),
            EPISODE_A,
            background,
        )
        .await
        .unwrap();
        // The episode moves to position 2 while the provider translates it.
        let list = kakuyomu_request(&pool).await;
        persist_kakuyomu_catalog(&pool, &kakuyomu_catalog(&[EPISODE_B, EPISODE_A]), list)
            .await
            .unwrap();

        let source = kakuyomu_source(1, "<p>body</p>");
        assert!(store_background(&pool, source, background, &before_fetch)
            .await
            .unwrap());

        let stored = chapter_for_translation(&pool, "kakuyomu", "42", 2, Some("100"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.translations[0].translated_text, "translated");
        assert!(
            is_chapter_completed_with_pool(&pool, "kakuyomu", "42", stored.chapter_number)
                .await
                .unwrap()
        );
        // The body that the reader requested before still arrives, and is the same revision.
        let (read, position) = upsert_fetched_chapter(&pool, source, Some(reader))
            .await
            .unwrap();
        assert_eq!((read.id, position), (stored.id, 2));
        assert_eq!(read.translations.len(), 1);
    }

    #[tokio::test]
    async fn a_background_kakuyomu_result_does_not_replace_a_newer_body_or_a_reset_work() {
        let pool = setup_test_pool().await;
        let before_fetch = stored_chapter_revisions_with_pool(&pool, "kakuyomu", "42")
            .await
            .unwrap();
        let catalog = kakuyomu_catalog(&[EPISODE_A]);
        let background = kakuyomu_request(&pool).await;
        prepare_background_kakuyomu_chapter(&pool, &catalog, EPISODE_A, background)
            .await
            .unwrap();
        let reader = kakuyomu_request(&pool).await;
        prepare_kakuyomu_chapter(&pool, &catalog, EPISODE_A, reader)
            .await
            .unwrap();
        let newer = kakuyomu_source(1, "<p>newer</p>");
        upsert_fetched_chapter(&pool, newer, Some(reader))
            .await
            .unwrap();

        let older = kakuyomu_source(1, "<p>older</p>");
        store_background(&pool, older, background, &before_fetch)
            .await
            .expect_err("the reader stored a newer body");
        let content: String = sqlx::query_scalar("SELECT original_content FROM chapters")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(content, "<p>newer</p>");

        for table in ["chapters", "novels"] {
            sqlx::query(sqlx::AssertSqlSafe(format!("DELETE FROM {table}")))
                .execute(&pool)
                .await
                .unwrap();
        }
        store_background(&pool, older, background, &before_fetch)
            .await
            .expect_err("a reset deleted the work");
        let novels: i64 = sqlx::query_scalar("SELECT COUNT(*) FROM novels")
            .fetch_one(&pool)
            .await
            .unwrap();
        assert_eq!(novels, 0);
    }

    #[tokio::test]
    async fn a_late_kakuyomu_reader_body_does_not_replace_a_newer_background_result() {
        let pool = setup_test_pool().await;
        let catalog = kakuyomu_catalog(&[EPISODE_A]);
        let late_reader = kakuyomu_request(&pool).await;
        prepare_kakuyomu_chapter(&pool, &catalog, EPISODE_A, late_reader)
            .await
            .unwrap();
        let before_fetch = stored_chapter_revisions_with_pool(&pool, "kakuyomu", "42")
            .await
            .unwrap();
        let background = kakuyomu_request(&pool).await;
        prepare_background_kakuyomu_chapter(&pool, &catalog, EPISODE_A, background)
            .await
            .unwrap();
        let newer = kakuyomu_source(1, "<p>newer</p>");
        assert!(store_background(&pool, newer, background, &before_fetch)
            .await
            .unwrap());

        let older = kakuyomu_source(1, "<p>older</p>");
        upsert_fetched_chapter(&pool, older, Some(late_reader))
            .await
            .expect_err("the prefetch stored a newer body");

        let stored = chapter_for_translation(&pool, "kakuyomu", "42", 1, Some("100"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.original_content, "<p>newer</p>");
        assert_eq!(stored.translations[0].translated_text, "translated");
        assert!(
            is_chapter_completed_with_pool(&pool, "kakuyomu", "42", stored.chapter_number)
                .await
                .unwrap()
        );
    }

    #[tokio::test]
    async fn a_late_kakuyomu_reader_body_does_not_replace_a_stored_body_that_a_newer_background_fetch_confirmed(
    ) {
        let pool = setup_test_pool().await;
        let catalog = kakuyomu_catalog(&[EPISODE_A]);
        let first_reader = kakuyomu_request(&pool).await;
        prepare_kakuyomu_chapter(&pool, &catalog, EPISODE_A, first_reader)
            .await
            .unwrap();
        let current = kakuyomu_source(1, "<p>current</p>");
        upsert_fetched_chapter(&pool, current, Some(first_reader))
            .await
            .unwrap();
        let late_reader = kakuyomu_request(&pool).await;
        prepare_kakuyomu_chapter(&pool, &catalog, EPISODE_A, late_reader)
            .await
            .unwrap();
        let before_fetch = stored_chapter_revisions_with_pool(&pool, "kakuyomu", "42")
            .await
            .unwrap();
        let background = kakuyomu_request(&pool).await;
        prepare_background_kakuyomu_chapter(&pool, &catalog, EPISODE_A, background)
            .await
            .unwrap();
        let current = kakuyomu_source(1, "<p>current</p>");
        assert!(store_background(&pool, current, background, &before_fetch)
            .await
            .unwrap());

        let older = kakuyomu_source(1, "<p>older</p>");
        upsert_fetched_chapter(&pool, older, Some(late_reader))
            .await
            .expect_err("a newer fetch confirmed the stored body");

        let stored = chapter_for_translation(&pool, "kakuyomu", "42", 1, Some("100"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(stored.original_content, "<p>current</p>");
        assert_eq!(stored.translations[0].translated_text, "translated");
    }

    #[tokio::test]
    async fn a_kakuyomu_reader_request_that_is_newer_than_the_background_one_replaces_its_body() {
        let pool = setup_test_pool().await;
        let catalog = kakuyomu_catalog(&[EPISODE_A]);
        let background = kakuyomu_request(&pool).await;
        prepare_background_kakuyomu_chapter(&pool, &catalog, EPISODE_A, background)
            .await
            .unwrap();
        let reader = kakuyomu_request(&pool).await;
        prepare_kakuyomu_chapter(&pool, &catalog, EPISODE_A, reader)
            .await
            .unwrap();
        let older = kakuyomu_source(1, "<p>older</p>");
        store_background(&pool, older, background, &StoredRevisions::new())
            .await
            .unwrap();

        let newer = kakuyomu_source(1, "<p>newer</p>");
        let (read, _) = upsert_fetched_chapter(&pool, newer, Some(reader))
            .await
            .unwrap();
        assert_eq!(read.original_content, "<p>newer</p>");
        assert!(read.translations.is_empty());
    }
}
