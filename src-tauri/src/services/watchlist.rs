use std::collections::{HashMap, HashSet};

use sqlx::{sqlite::SqliteConnection, Connection, Executor, Pool, Row, Sqlite, Transaction};

use crate::db::get_pool;
use crate::models::novel::{
    SeriesInfo, WatchlistEpisode, WatchlistItem, WatchlistMoveDirection, WatchlistViewedUpdate,
};
use crate::parsers::{get_parser_for_url, kakuyomu, ParsedUrl};
use crate::services::chapter_persistence::{CatalogRevision, KakuyomuRequest};
use crate::services::work_lease::begin_work;

#[allow(dead_code)]
#[derive(Debug, Clone)]
pub struct RefreshWatchlistSummary {
    pub new_episode_count: u32,
}

pub fn is_watchlist_supported_site(site: &str) -> bool {
    matches!(site, "syosetu" | "nocturne" | "kakuyomu")
}

fn find_watchlist_item(
    items: Vec<WatchlistItem>,
    site: &str,
    novel_id: &str,
) -> Result<WatchlistItem, String> {
    items.into_iter()
        .find(|item| item.site == site && item.novel_id == novel_id)
        .ok_or_else(|| "관심작품 정보를 불러오지 못했습니다.".to_string())
}

pub async fn add_watchlist_item(url: &str) -> Result<WatchlistItem, String> {
    let parsed = ParsedUrl::from_url(url).ok_or("지원하지 않는 URL 형식입니다.")?;
    if !is_watchlist_supported_site(&parsed.site) || parsed.has_explicit_chapter(url) {
        return Err(
            "현재는 Syosetu, Novel18, Kakuyomu 작품 페이지 URL만 관심작품으로 등록할 수 있습니다."
                .to_string(),
        );
    }

    let parser = get_parser_for_url(url).ok_or("지원하지 않는 사이트입니다.")?;
    let pool = get_pool()?;
    let _work = begin_work(pool).await?;
    let request = KakuyomuRequest::begin(pool, &parsed.site, &parsed.novel_id).await?;
    let series = parser.get_series_info(url).await?;
    if !is_watchlist_supported_site(&series.site) {
        return Err(
            "현재는 Syosetu, Novel18, Kakuyomu 작품만 관심작품으로 등록할 수 있습니다."
                .to_string(),
        );
    }

    apply_watchlist_add(pool, url, &series, request).await?;

    let items = list_watchlist_items_with_pool(pool).await?;
    find_watchlist_item(items, &series.site, &series.novel_id)
}

pub async fn list_watchlist_items() -> Result<Vec<WatchlistItem>, String> {
    let pool = get_pool()?;
    list_watchlist_items_with_pool(pool).await
}
async fn begin_watchlist_write_transaction(
    connection: &mut SqliteConnection,
) -> Result<Transaction<'_, Sqlite>, String> {
    connection
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|error| error.to_string())
}

pub async fn remove_watchlist_item(site: &str, novel_id: &str) -> Result<(), String> {
    let pool = get_pool()?;
    remove_watchlist_item_with_pool(pool, site, novel_id).await
}

pub async fn remove_watchlist_item_with_pool(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
) -> Result<(), String> {
    let mut connection = pool.acquire().await.map_err(|error| error.to_string())?;
    let mut transaction = begin_watchlist_write_transaction(&mut connection).await?;

    let item_exists = sqlx::query("SELECT 1 FROM watchlist_items WHERE site = ? AND novel_id = ?")
        .bind(site)
        .bind(novel_id)
    .fetch_optional(&mut *transaction)
    .await
    .map_err(|e| e.to_string())?
    .is_some();

    if !item_exists {
        transaction.rollback().await.map_err(|e| e.to_string())?;
        return Err("삭제할 관심작품을 찾을 수 없습니다.".to_string());
    }

    sqlx::query("DELETE FROM watchlist_episodes WHERE site = ? AND novel_id = ?")
        .bind(site)
        .bind(novel_id)
        .execute(&mut *transaction)
        .await
        .map_err(|e| e.to_string())?;

    sqlx::query("DELETE FROM viewed_episodes WHERE site = ? AND novel_id = ?")
        .bind(site)
        .bind(novel_id)
        .execute(&mut *transaction)
        .await
        .map_err(|e| e.to_string())?;

    sqlx::query("DELETE FROM watchlist_items WHERE site = ? AND novel_id = ?")
        .bind(site)
        .bind(novel_id)
        .execute(&mut *transaction)
        .await
        .map_err(|e| e.to_string())?;

    transaction.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

pub async fn move_watchlist_item(
    site: &str,
    novel_id: &str,
    direction: WatchlistMoveDirection,
) -> Result<Vec<WatchlistItem>, String> {
    let pool = get_pool()?;
    move_watchlist_item_with_pool(pool, site, novel_id, direction).await
}

/// Swaps the item with its neighbor in display order and renumbers every row
/// to a dense 0..n sequence. A move past either end leaves the order unchanged.
/// The returned list is read before the commit, so an error means the move
/// did not persist.
pub async fn move_watchlist_item_with_pool(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
    direction: WatchlistMoveDirection,
) -> Result<Vec<WatchlistItem>, String> {
    let mut connection = pool.acquire().await.map_err(|error| error.to_string())?;
    let mut transaction = begin_watchlist_write_transaction(&mut connection).await?;

    let mut ids: Vec<i64> = Vec::new();
    let mut target_index = None;
    for row in sqlx::query(
        "SELECT id, site, novel_id FROM watchlist_items ORDER BY sort_order ASC, id DESC",
    )
    .fetch_all(&mut *transaction)
    .await
    .map_err(|e| e.to_string())?
    {
        if row.get::<String, _>("site") == site && row.get::<String, _>("novel_id") == novel_id {
            target_index = Some(ids.len());
        }
        ids.push(row.get("id"));
    }

    let Some(index) = target_index else {
        transaction.rollback().await.map_err(|e| e.to_string())?;
        return Err("이동할 관심작품을 찾을 수 없습니다.".to_string());
    };

    let neighbor = match direction {
        WatchlistMoveDirection::Up => index.checked_sub(1),
        WatchlistMoveDirection::Down => Some(index + 1).filter(|next| *next < ids.len()),
    };
    let Some(neighbor) = neighbor else {
        let items = list_watchlist_items_with_pool(&mut *transaction).await?;
        transaction.rollback().await.map_err(|e| e.to_string())?;
        return Ok(items);
    };
    ids.swap(index, neighbor);

    for (position, id) in ids.iter().enumerate() {
        sqlx::query("UPDATE watchlist_items SET sort_order = ? WHERE id = ?")
            .bind(position as i64)
            .bind(id)
            .execute(&mut *transaction)
            .await
            .map_err(|e| e.to_string())?;
    }

    let items = list_watchlist_items_with_pool(&mut *transaction).await?;
    transaction.commit().await.map_err(|e| e.to_string())?;
    Ok(items)
}

pub async fn refresh_watchlist_items() -> Result<Vec<WatchlistItem>, String> {
    let pool = get_pool()?;
    let _work = begin_work(pool).await?;

    let rows = sqlx::query(
        "SELECT site, work_url, novel_id FROM watchlist_items ORDER BY sort_order ASC, id DESC",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    for row in rows {
        let site: String = row.get("site");
        let work_url: String = row.get("work_url");
        let novel_id: String = row.get("novel_id");

        let request = KakuyomuRequest::begin(pool, &site, &novel_id).await?;
        if let Err(error) = refresh_watchlist_item(pool, &site, &novel_id, &work_url, request).await
        {
            record_refresh_failure(pool, &site, &novel_id, request, &error).await?;
        }
    }

    list_watchlist_items_with_pool(pool).await
}

async fn record_refresh_failure(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
    request: Option<KakuyomuRequest>,
    error: &str,
) -> Result<(), String> {
    sqlx::query(
        "UPDATE watchlist_items
         SET last_checked_at = CURRENT_TIMESTAMP,
             last_check_status = 'error',
             last_check_error = ?1,
             last_check_revision = COALESCE(?5, 0),
             updated_at = CURRENT_TIMESTAMP
         WHERE site = ?2 AND novel_id = ?3
           AND (site <> 'kakuyomu' OR EXISTS (
               SELECT 1 FROM novels n
               WHERE n.id = ?4 AND n.site = watchlist_items.site
                 AND n.novel_id = watchlist_items.novel_id AND watchlist_items.last_check_revision < ?5
           ))",
    )
    .bind(error)
    .bind(site)
    .bind(novel_id)
    .bind(request.map(|r| r.novel_row))
    .bind(request.map(|r| r.revision))
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    Ok(())
}

async fn refresh_watchlist_item(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
    work_url: &str,
    request: Option<KakuyomuRequest>,
) -> Result<RefreshWatchlistSummary, String> {
    let parser = get_parser_for_url(work_url).ok_or("지원하지 않는 사이트입니다.")?;
    let series = parser.get_series_info(work_url).await?;
    if series.site != site {
        return Err("관심작품의 사이트가 일치하지 않습니다.".to_string());
    }
    apply_watchlist_refresh(pool, novel_id, &series, request).await
}

pub async fn get_watchlist_episodes(
    site: &str,
    novel_id: &str,
) -> Result<Vec<WatchlistEpisode>, String> {
    let pool = get_pool()?;
    list_watchlist_episode_rows(pool, site, novel_id).await
}

pub async fn mark_episode_viewed(
    site: &str,
    novel_id: &str,
    chapter_number: u32,
    episode_id: Option<&str>,
) -> Result<WatchlistViewedUpdate, String> {
    let pool = get_pool()?;
    mark_episode_viewed_with_pool(pool, site, novel_id, chapter_number, episode_id).await
}

#[cfg(test)]
pub(crate) async fn add_watchlist_item_from_series(
    pool: &Pool<Sqlite>,
    work_url: &str,
    series: &SeriesInfo,
) -> Result<(), String> {
    let request = KakuyomuRequest::begin(pool, &series.site, &series.novel_id).await?;
    apply_watchlist_add(pool, work_url, series, request).await
}

async fn apply_watchlist_add(
    pool: &Pool<Sqlite>,
    work_url: &str,
    series: &SeriesInfo,
    request: Option<KakuyomuRequest>,
) -> Result<(), String> {
    let mut connection = pool.acquire().await.map_err(|e| e.to_string())?;
    let mut transaction = begin_watchlist_write_transaction(&mut connection).await?;
    let catalog = match request {
        Some(request) => Some(
            request
                .claim(&mut transaction, series)
                .await?
                .ok_or("Kakuyomu 목차가 갱신되었습니다. 다시 시도해 주세요.")?,
        ),
        None => None,
    };

    let inserted = sqlx::query(
        "INSERT INTO watchlist_items (
            site, work_url, novel_id, title, author, last_known_chapter, last_checked_at,
            last_check_status, last_check_revision, updated_at, sort_order
         ) VALUES (
            ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP, 'ok', ?, CURRENT_TIMESTAMP,
            (SELECT COALESCE(MIN(sort_order), 0) - 1 FROM watchlist_items)
         )
         ON CONFLICT(site, novel_id) DO NOTHING",
    )
    .bind(&series.site)
    .bind(work_url)
    .bind(&series.novel_id)
    .bind(&series.title)
    .bind(series.author.as_deref())
    .bind(i64::from(series.total_chapters))
    .bind(catalog.as_ref().map_or(0, |c| c.revision))
    .execute(&mut *transaction)
    .await
    .map_err(|e| e.to_string())?;

    if inserted.rows_affected() == 1 {
        sync_watchlist_catalog(&mut transaction, series, false).await?;
    } else {
        update_watched_catalog(&mut transaction, series, catalog, Some(work_url)).await?;
    }
    transaction.commit().await.map_err(|e| e.to_string())?;
    Ok(())
}

#[cfg(test)]
pub(crate) async fn refresh_watchlist_item_from_series(
    pool: &Pool<Sqlite>,
    novel_id: &str,
    series: &SeriesInfo,
) -> Result<RefreshWatchlistSummary, String> {
    let request = KakuyomuRequest::begin(pool, &series.site, novel_id).await?;
    apply_watchlist_refresh(pool, novel_id, series, request).await
}

async fn apply_watchlist_refresh(
    pool: &Pool<Sqlite>,
    novel_id: &str,
    series: &SeriesInfo,
    request: Option<KakuyomuRequest>,
) -> Result<RefreshWatchlistSummary, String> {
    if novel_id != series.novel_id {
        return Err("관심작품의 작품 ID가 일치하지 않습니다.".to_string());
    }
    let mut connection = pool.acquire().await.map_err(|e| e.to_string())?;
    let mut transaction = begin_watchlist_write_transaction(&mut connection).await?;

    let catalog = match request {
        Some(request) => match request.claim(&mut transaction, series).await? {
            Some(catalog) if catalog.revision == request.revision => Some(catalog),
            _ => {
                return Ok(RefreshWatchlistSummary {
                    new_episode_count: 0,
                })
            }
        },
        None => None,
    };
    let Some(new_episode_count) =
        update_watched_catalog(&mut transaction, series, catalog, None).await?
    else {
        transaction.rollback().await.map_err(|e| e.to_string())?;
        return Ok(RefreshWatchlistSummary {
            new_episode_count: 0,
        });
    };
    transaction.commit().await.map_err(|e| e.to_string())?;
    Ok(RefreshWatchlistSummary { new_episode_count })
}

pub(super) async fn update_watched_catalog(
    connection: &mut SqliteConnection,
    series: &SeriesInfo,
    catalog: Option<CatalogRevision>,
    registration_url: Option<&str>,
) -> Result<Option<u32>, String> {
    // An older success can supply the newest usable catalog after a failed check.
    // In that case keep the error and timestamp of the later check.
    let revision = catalog.as_ref().map_or(0, |c| c.revision);
    let updated = sqlx::query(
        "UPDATE watchlist_items
         SET title = ?1, author = ?2, last_known_chapter = ?3,
             work_url = COALESCE(?4, work_url), updated_at = CURRENT_TIMESTAMP,
             last_checked_at = CASE WHEN ?5 >= last_check_revision THEN CURRENT_TIMESTAMP ELSE last_checked_at END,
             last_check_status = CASE WHEN ?5 >= last_check_revision THEN 'ok' ELSE last_check_status END,
             last_check_error = CASE WHEN ?5 >= last_check_revision THEN NULL ELSE last_check_error END,
             last_check_revision = MAX(?5, last_check_revision)
         WHERE site = ?6 AND novel_id = ?7",
    )
    .bind(&series.title)
    .bind(series.author.as_deref())
    .bind(i64::from(series.total_chapters))
    .bind(registration_url)
    .bind(revision)
    .bind(&series.site)
    .bind(&series.novel_id)
    .execute(&mut *connection)
    .await
    .map_err(|e| e.to_string())?;
    if updated.rows_affected() == 0 {
        return Ok(None);
    }
    if catalog.as_ref().is_some_and(|c| !c.changed) {
        return Ok(Some(0));
    }
    let mark_new = registration_url.is_none() || catalog.is_some();
    sync_watchlist_catalog(connection, series, mark_new)
        .await
        .map(Some)
}

async fn sync_watchlist_catalog(
    connection: &mut SqliteConnection,
    series: &SeriesInfo,
    mark_new: bool,
) -> Result<u32, String> {
    let site = series.site.as_str();
    let novel_id = &series.novel_id;
    let known = sqlx::query_as::<_, (i64, Option<String>)>(
        "SELECT chapter_number, episode_id FROM watchlist_episodes WHERE site = ? AND novel_id = ?",
    )
    .bind(site)
    .bind(novel_id)
    .fetch_all(&mut *connection)
    .await
    .map_err(|e| e.to_string())?;
    let known_numbers: HashSet<_> = known.iter().map(|(number, _)| *number).collect();
    let known_ids: HashMap<_, _> = known
        .into_iter()
        .filter_map(|(number, id)| id.map(|id| (id, number)))
        .collect();

    let mut last_number = 0;
    if site == "kakuyomu" {
        last_number = last_watchlist_chapter_number(connection, novel_id).await?;
        sqlx::query(
            "UPDATE watchlist_episodes SET display_number = NULL
             WHERE site = 'kakuyomu' AND novel_id = ? AND display_number IS NOT NULL",
        )
        .bind(novel_id)
        .execute(&mut *connection)
        .await
        .map_err(|e| e.to_string())?;
    }

    let mut seen_ids = HashSet::new();
    let mut new_episode_count = 0;
    for chapter in &series.chapters {
        let (number, episode_id, is_known) = if site == "kakuyomu" {
            let id = kakuyomu::episode_id(&chapter.url, novel_id)
                .ok_or("관심작품 목록의 Kakuyomu 회차 URL이 올바르지 않습니다.")?;
            if !seen_ids.insert(id) {
                return Err("관심작품 목록에 Kakuyomu 회차 ID가 중복되어 있습니다.".into());
            }
            match known_ids.get(id) {
                Some(&number) => (number, Some(id), true),
                None => {
                    last_number = next_watchlist_chapter_number(last_number)?;
                    (last_number, Some(id), false)
                }
            }
        } else {
            let number = i64::from(chapter.number);
            (number, None, known_numbers.contains(&number))
        };
        let is_new = mark_new && !is_known;
        new_episode_count += u32::from(is_new);
        sqlx::query(
            "INSERT INTO watchlist_episodes (
                site, novel_id, chapter_number, episode_id, display_number,
                chapter_url, title, published_at, revised_at, is_new, updated_at
             ) VALUES (?, ?, ?, ?, ?, ?, ?, ?, ?, ?, CURRENT_TIMESTAMP)
             ON CONFLICT(site, novel_id, chapter_number) DO UPDATE SET
                display_number = excluded.display_number,
                chapter_url = excluded.chapter_url,
                title = excluded.title,
                published_at = COALESCE(excluded.published_at, watchlist_episodes.published_at),
                revised_at = excluded.revised_at,
                updated_at = CURRENT_TIMESTAMP",
        )
        .bind(site)
        .bind(novel_id)
        .bind(number)
        .bind(episode_id)
        .bind(episode_id.map(|_| i64::from(chapter.number)))
        .bind(&chapter.url)
        .bind(chapter.title.as_deref())
        .bind(chapter.published_at.as_deref())
        .bind(chapter.revised_at.as_deref())
        .bind(is_new)
        .execute(&mut *connection)
        .await
        .map_err(|e| e.to_string())?;
    }

    Ok(new_episode_count)
}

async fn last_watchlist_chapter_number(
    connection: &mut SqliteConnection,
    novel_id: &str,
) -> Result<i64, String> {
    // Legacy viewed rows may have no matching episode to identify them.
    sqlx::query_scalar(
        "SELECT MAX(chapter_number) FROM (
             SELECT COALESCE(MAX(chapter_number), 0) AS chapter_number FROM watchlist_episodes
             WHERE site = 'kakuyomu' AND novel_id = ?
             UNION ALL
             SELECT COALESCE(MAX(chapter_number), 0) AS chapter_number FROM viewed_episodes
             WHERE site = 'kakuyomu' AND novel_id = ?
         )",
    )
    .bind(novel_id)
    .bind(novel_id)
    .fetch_one(connection)
    .await
    .map_err(|e| e.to_string())
}

fn next_watchlist_chapter_number(last_number: i64) -> Result<i64, String> {
    last_number
        .checked_add(1)
        .ok_or_else(|| "Kakuyomu 회차의 내부 번호를 할당할 수 없습니다.".into())
}

pub async fn list_watchlist_episode_rows(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
) -> Result<Vec<WatchlistEpisode>, String> {
    let rows = sqlx::query(
        "SELECT
            CASE WHEN episodes.site = 'kakuyomu' THEN episodes.display_number
                 ELSE episodes.chapter_number END AS display_number,
            episodes.episode_id,
            episodes.chapter_url,
            episodes.title,
            episodes.published_at,
            episodes.revised_at,
            episodes.is_new,
            viewed.chapter_number IS NOT NULL AS is_viewed
         FROM watchlist_episodes AS episodes
         LEFT JOIN viewed_episodes AS viewed
           ON viewed.site = episodes.site
          AND viewed.novel_id = episodes.novel_id
          AND viewed.chapter_number = episodes.chapter_number
          AND (episodes.site <> 'kakuyomu' OR viewed.episode_id = episodes.episode_id)
         WHERE episodes.site = ?
           AND episodes.novel_id = ?
           AND (episodes.site <> 'kakuyomu' OR episodes.display_number IS NOT NULL)
         ORDER BY display_number",
    )
    .bind(site)
    .bind(novel_id)
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    Ok(rows
        .into_iter()
        .map(|row| WatchlistEpisode {
            chapter_number: row.get::<i64, _>("display_number") as u32,
            episode_id: row.get("episode_id"),
            chapter_url: row.get("chapter_url"),
            title: row.get("title"),
            is_new: row.get::<i64, _>("is_new") != 0,
            is_viewed: row.get::<i64, _>("is_viewed") != 0,
            published_at: row.get("published_at"),
            revised_at: row.get("revised_at"),
        })
        .collect())
}

pub async fn list_watchlist_items_with_pool<'e, E>(
    executor: E,
) -> Result<Vec<WatchlistItem>, String>
where
    E: Executor<'e, Database = Sqlite>,
{
    let rows = sqlx::query(
        "SELECT
            items.site,
            items.work_url,
            items.novel_id,
            items.title,
            items.author,
            items.last_known_chapter,
            items.last_checked_at,
            items.last_check_status,
            items.last_check_error,
            COUNT(CASE WHEN episodes.is_new = 1 THEN 1 END) AS new_episode_count
         FROM watchlist_items AS items
         LEFT JOIN watchlist_episodes AS episodes
           ON episodes.site = items.site
          AND episodes.novel_id = items.novel_id
          AND (episodes.site <> 'kakuyomu' OR episodes.display_number IS NOT NULL)
         GROUP BY
            items.site,
            items.work_url,
            items.novel_id,
            items.title,
            items.author,
            items.last_known_chapter,
            items.last_checked_at,
            items.last_check_status,
            items.last_check_error
         ORDER BY items.sort_order ASC, items.id DESC",
    )
    .fetch_all(executor)
    .await
    .map_err(|e| e.to_string())?;

    Ok(rows
        .into_iter()
        .map(|row| WatchlistItem {
            site: row.get("site"),
            work_url: row.get("work_url"),
            novel_id: row.get("novel_id"),
            title: row.get("title"),
            author: row.get("author"),
            last_known_chapter: row.get::<i64, _>("last_known_chapter") as u32,
            last_checked_at: row.get("last_checked_at"),
            last_check_status: row.get("last_check_status"),
            last_check_error: row.get("last_check_error"),
            new_episode_count: row.get::<i64, _>("new_episode_count") as u32,
        })
        .collect())
}

pub async fn mark_episode_viewed_with_pool(
    pool: &Pool<Sqlite>,
    site: &str,
    novel_id: &str,
    chapter_number: u32,
    episode_id: Option<&str>,
) -> Result<WatchlistViewedUpdate, String> {
    let episode_id = if site == "kakuyomu" {
        Some(
            episode_id
                .filter(|id| !id.is_empty() && id.bytes().all(|byte| byte.is_ascii_digit()))
                .ok_or("Kakuyomu 회차 ID가 올바르지 않습니다.")?,
        )
    } else {
        None
    };
    let mut update = WatchlistViewedUpdate {
        site: site.to_string(),
        novel_id: novel_id.to_string(),
        chapter_number,
        cleared_new_flag: false,
        remaining_new_episode_count: 0,
    };
    let mut connection = pool.acquire().await.map_err(|e| e.to_string())?;
    let mut transaction = begin_watchlist_write_transaction(&mut connection).await?;

    let is_watched: bool = sqlx::query_scalar(
        "SELECT EXISTS(SELECT 1 FROM watchlist_items WHERE site = ? AND novel_id = ?)",
    )
    .bind(site)
    .bind(novel_id)
    .fetch_one(&mut *transaction)
    .await
    .map_err(|e| e.to_string())?;
    if !is_watched {
        transaction.rollback().await.map_err(|e| e.to_string())?;
        return Ok(update);
    }

    let episode = sqlx::query_as::<_, (i64, Option<i64>, bool)>(
        "SELECT chapter_number, display_number, is_new
         FROM watchlist_episodes
         WHERE site = ? AND novel_id = ?
           AND (episode_id = ? OR (? IS NULL AND chapter_number = ?))",
    )
    .bind(site)
    .bind(novel_id)
    .bind(episode_id)
    .bind(episode_id)
    .bind(i64::from(chapter_number))
    .fetch_optional(&mut *transaction)
    .await
    .map_err(|e| e.to_string())?;

    let number = match (episode, episode_id) {
        (Some((number, display_number, is_new)), _) => {
            if let Some(display_number) = display_number {
                update.chapter_number = display_number as u32;
            }
            update.cleared_new_flag = is_new;
            number
        }
        (None, Some(id)) => {
            let last_number = last_watchlist_chapter_number(&mut transaction, novel_id).await?;
            let number = next_watchlist_chapter_number(last_number)?;
            sqlx::query(
                "INSERT INTO watchlist_episodes (site, novel_id, chapter_number, episode_id, chapter_url)
                 VALUES ('kakuyomu', ?, ?, ?, ?)",
            )
            .bind(novel_id)
            .bind(number)
            .bind(id)
            .bind(format!("https://kakuyomu.jp/works/{novel_id}/episodes/{id}"))
            .execute(&mut *transaction)
            .await
            .map_err(|e| e.to_string())?;
            number
        }
        (None, None) => i64::from(chapter_number),
    };

    sqlx::query(
        "INSERT INTO viewed_episodes (site, novel_id, chapter_number, viewed_at, episode_id)
         VALUES (?, ?, ?, CURRENT_TIMESTAMP, ?)
         ON CONFLICT(site, novel_id, chapter_number) DO UPDATE SET
            viewed_at = CURRENT_TIMESTAMP, episode_id = excluded.episode_id",
    )
    .bind(site)
    .bind(novel_id)
    .bind(number)
    .bind(episode_id)
    .execute(&mut *transaction)
    .await
    .map_err(|e| e.to_string())?;

    sqlx::query(
        "UPDATE watchlist_episodes
         SET is_new = 0, updated_at = CURRENT_TIMESTAMP
         WHERE site = ? AND novel_id = ? AND chapter_number = ?",
    )
    .bind(site)
    .bind(novel_id)
    .bind(number)
    .execute(&mut *transaction)
    .await
    .map_err(|e| e.to_string())?;

    update.remaining_new_episode_count = sqlx::query_scalar::<_, i64>(
        "SELECT COUNT(*) FROM watchlist_episodes
         WHERE site = ? AND novel_id = ? AND is_new = 1
           AND (site <> 'kakuyomu' OR display_number IS NOT NULL)",
    )
    .bind(site)
    .bind(novel_id)
    .fetch_one(&mut *transaction)
    .await
    .map_err(|e| e.to_string())? as u32;

    transaction.commit().await.map_err(|e| e.to_string())?;
    Ok(update)
}

#[cfg(test)]
mod tests {
    use super::{
        add_watchlist_item_from_series, begin_watchlist_write_transaction, find_watchlist_item,
        is_watchlist_supported_site, list_watchlist_episode_rows, list_watchlist_items_with_pool,
        mark_episode_viewed_with_pool, move_watchlist_item_with_pool,
        refresh_watchlist_item_from_series, remove_watchlist_item_with_pool,
    };
    use sqlx::{sqlite::SqlitePoolOptions, Connection, Pool, Sqlite};

    use crate::models::novel::{ChapterInfo, SeriesInfo, WatchlistItem, WatchlistMoveDirection};
    use crate::services::chapter_persistence::{
        persist_kakuyomu_catalog, prepare_kakuyomu_chapter, KakuyomuRequest,
    };

    async fn setup_test_pool() -> Pool<Sqlite> {
        crate::db::open_test_database("sqlite::memory:").await
    }

    fn single_chapter_series(site: &str, novel_id: &str) -> SeriesInfo {
        SeriesInfo {
            site: site.into(),
            novel_id: novel_id.into(),
            title: format!("{novel_id} 작품"),
            author: None,
            total_chapters: 1,
            chapters: vec![ChapterInfo {
                number: 1,
                url: format!("https://ncode.syosetu.com/{novel_id}/1/"),
                title: None,
                status: "pending".into(),
                published_at: None,
                revised_at: None,
            }],
        }
    }

    const KAKUYOMU_WORK: &str = "https://kakuyomu.jp/works/123";

    fn kakuyomu_series(episode_ids: &[&str]) -> SeriesInfo {
        SeriesInfo {
            site: "kakuyomu".into(),
            novel_id: "123".into(),
            title: "Kakuyomu work".into(),
            author: None,
            total_chapters: episode_ids.len() as u32,
            chapters: episode_ids
                .iter()
                .enumerate()
                .map(|(index, id)| ChapterInfo {
                    number: index as u32 + 1,
                    url: format!("{KAKUYOMU_WORK}/episodes/{id}"),
                    title: None,
                    status: "pending".into(),
                    published_at: None,
                    revised_at: None,
                })
                .collect(),
        }
    }

    #[tokio::test]
    async fn kakuyomu_watchlist_rejects_episode_urls_regardless_of_id_length() {
        for id in ["12", "99999999999999999999"] {
            let url = format!("{KAKUYOMU_WORK}/episodes/{id}");
            let error = super::add_watchlist_item(&url).await.unwrap_err();
            assert!(error.contains("작품 페이지 URL"), "{error}");
        }
    }

    #[tokio::test]
    async fn kakuyomu_insertion_keeps_viewed_status_with_the_episode() {
        let pool = setup_test_pool().await;
        add_watchlist_item_from_series(&pool, KAKUYOMU_WORK, &kakuyomu_series(&["11", "22"]))
            .await
            .expect("add Kakuyomu work");
        mark_episode_viewed_with_pool(&pool, "kakuyomu", "123", 2, Some("22"))
            .await
            .expect("view the second episode");

        let summary =
            refresh_watchlist_item_from_series(&pool, "123", &kakuyomu_series(&["11", "33", "22"]))
                .await
                .expect("refresh after insertion");

        assert_eq!(summary.new_episode_count, 1);
        let episodes = list_watchlist_episode_rows(&pool, "kakuyomu", "123")
            .await
            .expect("list Kakuyomu episodes");
        assert_eq!(episodes.len(), 3);
        assert_eq!(episodes[1].chapter_number, 2);
        assert!(episodes[1].chapter_url.ends_with("/33"));
        assert!(episodes[1].is_new);
        assert!(!episodes[1].is_viewed);
        assert_eq!(episodes[2].chapter_number, 3);
        assert!(episodes[2].chapter_url.ends_with("/22"));
        assert!(!episodes[2].is_new);
        assert!(episodes[2].is_viewed);
    }

    #[tokio::test]
    async fn kakuyomu_parser_updates_a_watched_catalog_before_a_late_refresh() {
        for load_body in [false, true] {
            let pool = setup_test_pool().await;
            let old = kakuyomu_series(&["11", "22"]);
            add_watchlist_item_from_series(&pool, KAKUYOMU_WORK, &old)
                .await
                .unwrap();
            mark_episode_viewed_with_pool(&pool, "kakuyomu", "123", 2, Some("22"))
                .await
                .unwrap();
            let refresh = catalog_request(&pool).await;
            let newer = catalog_request(&pool).await;
            let mut current = kakuyomu_series(&["33", "22", "44"]);
            current.title = "New title".into();
            if load_body {
                prepare_kakuyomu_chapter(&pool, &current, &current.chapters[1].url, newer)
                    .await
                    .unwrap();
            } else {
                persist_kakuyomu_catalog(&pool, &current, newer)
                    .await
                    .unwrap();
            }
            super::apply_watchlist_refresh(&pool, "123", &old, Some(refresh))
                .await
                .unwrap();

            let items = list_watchlist_items_with_pool(&pool).await.unwrap();
            assert_eq!(items[0].new_episode_count, 2);
            assert_eq!(items[0].last_known_chapter, 3);
            assert_eq!(items[0].title, "New title");
            let episodes = list_watchlist_episode_rows(&pool, "kakuyomu", "123")
                .await
                .unwrap();
            let ids: Vec<_> = episodes.iter().map(|e| e.episode_id.as_deref()).collect();
            assert_eq!(ids, [Some("33"), Some("22"), Some("44")]);
            assert!(episodes[0].is_new && episodes[2].is_new);
            assert!(episodes[1].is_viewed && !episodes[1].is_new);
        }
    }

    async fn catalog_request(pool: &Pool<Sqlite>) -> KakuyomuRequest {
        KakuyomuRequest::for_url(pool, KAKUYOMU_WORK)
            .await
            .unwrap()
            .unwrap()
    }

    #[tokio::test]
    async fn kakuyomu_matching_catalog_allows_late_registration_without_automatic_enrollment() {
        let pool = setup_test_pool().await;
        let series = kakuyomu_series(&["11", "22"]);
        let add = catalog_request(&pool).await;
        persist_kakuyomu_catalog(&pool, &series, catalog_request(&pool).await)
            .await
            .unwrap();
        assert!(list_watchlist_items_with_pool(&pool)
            .await
            .unwrap()
            .is_empty());
        super::apply_watchlist_add(&pool, KAKUYOMU_WORK, &series, Some(add))
            .await
            .unwrap();
        let episodes = list_watchlist_episode_rows(&pool, "kakuyomu", "123")
            .await
            .unwrap();
        assert_eq!(episodes.len(), 2);
        assert!(episodes.iter().all(|episode| !episode.is_new));
    }

    #[tokio::test]
    async fn kakuyomu_matching_refresh_permits_late_reads_but_rejects_old_metadata() {
        let pool = setup_test_pool().await;
        let series = kakuyomu_series(&["11", "22"]);
        add_watchlist_item_from_series(&pool, KAKUYOMU_WORK, &series)
            .await
            .unwrap();
        let fetch = catalog_request(&pool).await;
        let list = catalog_request(&pool).await;
        let stale = catalog_request(&pool).await;
        refresh_watchlist_item_from_series(&pool, "123", &series)
            .await
            .unwrap();
        prepare_kakuyomu_chapter(&pool, &series, &series.chapters[1].url, fetch)
            .await
            .unwrap();
        persist_kakuyomu_catalog(&pool, &series, list)
            .await
            .unwrap();
        let mut renamed = series.clone();
        renamed.chapters[1].title = Some("Old title".into());
        assert!(persist_kakuyomu_catalog(&pool, &renamed, stale)
            .await
            .is_err());
        let episodes = list_watchlist_episode_rows(&pool, "kakuyomu", "123")
            .await
            .unwrap();
        assert!(episodes[1].title.is_none());
    }

    #[tokio::test]
    async fn kakuyomu_watchlist_status_tracks_finished_checks_in_request_order() {
        let pool = setup_test_pool().await;
        let series = kakuyomu_series(&["11"]);
        add_watchlist_item_from_series(&pool, KAKUYOMU_WORK, &series)
            .await
            .unwrap();
        let success = catalog_request(&pool).await;
        let failure = catalog_request(&pool).await;
        let pending = catalog_request(&pool).await;
        super::record_refresh_failure(&pool, "kakuyomu", "123", Some(failure), "check failed")
            .await
            .unwrap();
        let updated = kakuyomu_series(&["22", "11"]);
        super::apply_watchlist_refresh(&pool, "123", &updated, Some(success))
            .await
            .unwrap();
        let items = list_watchlist_items_with_pool(&pool).await.unwrap();
        assert_eq!(items[0].last_check_error.as_deref(), Some("check failed"));
        assert_eq!(items[0].new_episode_count, 1);
        persist_kakuyomu_catalog(&pool, &updated, pending)
            .await
            .unwrap();
        let items = list_watchlist_items_with_pool(&pool).await.unwrap();
        assert_eq!(items[0].last_check_status, "ok");
        assert_eq!(items[0].last_check_error, None);
        assert_eq!(items[0].new_episode_count, 1);
    }

    #[tokio::test]
    async fn kakuyomu_failed_watchlist_write_rolls_back_the_parser_catalog() {
        let pool = setup_test_pool().await;
        let initial = kakuyomu_series(&["11"]);
        add_watchlist_item_from_series(&pool, KAKUYOMU_WORK, &initial)
            .await
            .unwrap();
        prepare_kakuyomu_chapter(
            &pool,
            &initial,
            &initial.chapters[0].url,
            catalog_request(&pool).await,
        )
        .await
        .unwrap();
        sqlx::query(
            "CREATE TRIGGER fail_episode BEFORE INSERT ON watchlist_episodes
             WHEN NEW.episode_id = '33' BEGIN SELECT RAISE(ABORT, 'watchlist full'); END",
        )
        .execute(&pool)
        .await
        .unwrap();
        let pending = catalog_request(&pool).await;
        let error = persist_kakuyomu_catalog(
            &pool,
            &kakuyomu_series(&["33", "11"]),
            catalog_request(&pool).await,
        )
        .await
        .unwrap_err();
        assert!(error.contains("watchlist full"), "{error}");
        let positions: (i64, i64, i64) = sqlx::query_as(
            "SELECT c.display_number, w.display_number, n.total_chapters
             FROM chapters c JOIN novels n ON n.id = c.novel_id
             JOIN watchlist_episodes w ON w.novel_id = n.novel_id AND w.episode_id = c.episode_id",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(positions, (1, 1, 1));
        persist_kakuyomu_catalog(&pool, &kakuyomu_series(&["22", "11"]), pending)
            .await
            .unwrap();
        let episodes = list_watchlist_episode_rows(&pool, "kakuyomu", "123")
            .await
            .unwrap();
        assert_eq!(episodes[0].episode_id.as_deref(), Some("22"));
        assert!(episodes[0].is_new);
    }

    #[tokio::test]
    async fn superseded_kakuyomu_watchlist_responses_leave_the_newer_order_intact() {
        let pool = setup_test_pool().await;
        let old = kakuyomu_series(&["11", "22"]);
        add_watchlist_item_from_series(&pool, KAKUYOMU_WORK, &old)
            .await
            .unwrap();
        let add = super::KakuyomuRequest::for_url(&pool, KAKUYOMU_WORK)
            .await
            .unwrap();
        let refresh = super::KakuyomuRequest::for_url(&pool, KAKUYOMU_WORK)
            .await
            .unwrap();
        refresh_watchlist_item_from_series(&pool, "123", &kakuyomu_series(&["11"]))
            .await
            .unwrap();

        assert!(super::apply_watchlist_add(&pool, KAKUYOMU_WORK, &old, add)
            .await
            .is_err());
        let summary = super::apply_watchlist_refresh(&pool, "123", &old, refresh)
            .await
            .unwrap();
        assert_eq!(summary.new_episode_count, 0);
        let visible = list_watchlist_episode_rows(&pool, "kakuyomu", "123")
            .await
            .unwrap();
        assert_eq!(visible.len(), 1);
        assert_eq!(visible[0].episode_id.as_deref(), Some("11"));
        let items = list_watchlist_items_with_pool(&pool).await.unwrap();
        assert_eq!(items[0].last_known_chapter, 1);
        assert_eq!(items[0].last_check_status, "ok");
    }

    #[tokio::test]
    async fn only_the_latest_kakuyomu_request_can_report_a_watchlist_failure() {
        let pool = setup_test_pool().await;
        add_watchlist_item_from_series(&pool, KAKUYOMU_WORK, &kakuyomu_series(&["11"]))
            .await
            .unwrap();
        let older = super::KakuyomuRequest::for_url(&pool, KAKUYOMU_WORK)
            .await
            .unwrap();
        refresh_watchlist_item_from_series(&pool, "123", &kakuyomu_series(&["11", "22"]))
            .await
            .unwrap();
        super::record_refresh_failure(&pool, "kakuyomu", "123", older, "late failure")
            .await
            .unwrap();
        let other = super::KakuyomuRequest::begin(&pool, "kakuyomu", "456")
            .await
            .unwrap();
        super::record_refresh_failure(&pool, "kakuyomu", "123", other, "other work")
            .await
            .unwrap();
        let items = list_watchlist_items_with_pool(&pool).await.unwrap();
        assert_eq!(items[0].last_check_status, "ok");
        assert_eq!(items[0].last_check_error, None);
        assert_eq!(items[0].last_known_chapter, 2);
        assert_eq!(items[0].new_episode_count, 1);

        let revision =
            "SELECT catalog_revision FROM novels WHERE site = 'kakuyomu' AND novel_id = '123'";
        let applied: i64 = sqlx::query_scalar(revision).fetch_one(&pool).await.unwrap();
        let latest = super::KakuyomuRequest::for_url(&pool, KAKUYOMU_WORK)
            .await
            .unwrap();
        super::record_refresh_failure(&pool, "kakuyomu", "123", latest, "latest failure")
            .await
            .unwrap();
        let items = list_watchlist_items_with_pool(&pool).await.unwrap();
        assert_eq!(items[0].last_check_status, "error");
        assert_eq!(items[0].last_check_error.as_deref(), Some("latest failure"));
        assert_eq!(
            sqlx::query_scalar::<_, i64>(revision)
                .fetch_one(&pool)
                .await
                .unwrap(),
            applied
        );
    }

    #[tokio::test]
    async fn sequential_watchlist_failures_do_not_need_a_catalog_request() {
        let pool = setup_test_pool().await;
        add_watchlist_item_from_series(
            &pool,
            "https://ncode.syosetu.com/n1234/",
            &single_chapter_series("syosetu", "n1234"),
        )
        .await
        .unwrap();
        super::record_refresh_failure(&pool, "syosetu", "n1234", None, "fetch failed")
            .await
            .unwrap();
        let items = list_watchlist_items_with_pool(&pool).await.unwrap();
        assert_eq!(items[0].last_check_status, "error");
        assert_eq!(items[0].last_check_error.as_deref(), Some("fetch failed"));
    }

    #[tokio::test]
    async fn kakuyomu_reappearing_episodes_keep_viewed_and_new_state() {
        let pool = setup_test_pool().await;
        add_watchlist_item_from_series(&pool, KAKUYOMU_WORK, &kakuyomu_series(&["11", "22"]))
            .await
            .expect("add Kakuyomu work");
        refresh_watchlist_item_from_series(&pool, "123", &kakuyomu_series(&["22", "11", "33"]))
            .await
            .expect("reorder and add a new episode");
        let viewed = mark_episode_viewed_with_pool(&pool, "kakuyomu", "123", 2, Some("22"))
            .await
            .expect("view an episode using its stale display number");
        assert_eq!(viewed.chapter_number, 1);
        assert_eq!(viewed.remaining_new_episode_count, 1);

        refresh_watchlist_item_from_series(&pool, "123", &kakuyomu_series(&["11"]))
            .await
            .expect("hide missing episodes");
        let episodes = list_watchlist_episode_rows(&pool, "kakuyomu", "123")
            .await
            .expect("list visible episodes");
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].episode_id.as_deref(), Some("11"));
        assert!(!episodes[0].is_viewed);
        let items = list_watchlist_items_with_pool(&pool)
            .await
            .expect("list items");
        assert_eq!(items[0].new_episode_count, 0);

        let restored = kakuyomu_series(&["33", "11", "22"]);
        add_watchlist_item_from_series(&pool, KAKUYOMU_WORK, &restored)
            .await
            .expect("re-add Kakuyomu work with restored episodes");
        let summary = refresh_watchlist_item_from_series(&pool, "123", &restored)
            .await
            .expect("refresh restored episodes");
        assert_eq!(summary.new_episode_count, 0);
        let episodes = list_watchlist_episode_rows(&pool, "kakuyomu", "123")
            .await
            .expect("list restored episodes");
        assert_eq!(episodes.len(), 3);
        assert_eq!(episodes[0].episode_id.as_deref(), Some("33"));
        assert!(episodes[0].is_new);
        assert!(!episodes[0].is_viewed);
        assert_eq!(episodes[2].episode_id.as_deref(), Some("22"));
        assert!(!episodes[2].is_new);
        assert!(episodes[2].is_viewed);
    }

    #[tokio::test]
    async fn kakuyomu_direct_open_uses_the_full_episode_id_before_refresh() {
        let pool = setup_test_pool().await;
        let long_id = "184467440737095516160";
        mark_episode_viewed_with_pool(&pool, "kakuyomu", "123", 1, Some(long_id))
            .await
            .expect("ignore an episode from an unwatched work");
        assert_eq!(
            sqlx::query_scalar::<_, i64>("SELECT COUNT(*) FROM watchlist_episodes")
                .fetch_one(&pool)
                .await
                .expect("count episodes created for an unwatched work"),
            0
        );
        add_watchlist_item_from_series(&pool, KAKUYOMU_WORK, &kakuyomu_series(&["11"]))
            .await
            .expect("add Kakuyomu work");
        sqlx::query(
            "INSERT INTO viewed_episodes (site, novel_id, chapter_number)
             VALUES ('kakuyomu', '123', 2)",
        )
        .execute(&pool)
        .await
        .expect("seed orphan legacy viewed row");

        for invalid_id in [None, Some(""), Some("invalid")] {
            assert!(
                mark_episode_viewed_with_pool(&pool, "kakuyomu", "123", 1, invalid_id)
                    .await
                    .is_err()
            );
        }
        mark_episode_viewed_with_pool(&pool, "kakuyomu", "123", 1, Some(long_id))
            .await
            .expect("record the episode before the catalog includes it");
        let episodes = list_watchlist_episode_rows(&pool, "kakuyomu", "123")
            .await
            .expect("only list episodes in the current catalog");
        assert_eq!(episodes.len(), 1);
        assert!(!episodes[0].is_viewed);

        let summary = refresh_watchlist_item_from_series(
            &pool,
            "123",
            &kakuyomu_series(&["11", "22", long_id]),
        )
        .await
        .expect("reconcile newly visible episodes");
        assert_eq!(summary.new_episode_count, 1);
        let episodes = list_watchlist_episode_rows(&pool, "kakuyomu", "123")
            .await
            .expect("list newly visible episodes");
        assert_eq!(episodes[1].episode_id.as_deref(), Some("22"));
        assert!(episodes[1].is_new);
        assert!(!episodes[1].is_viewed);
        assert_eq!(episodes[2].episode_id.as_deref(), Some(long_id));
        assert!(!episodes[2].is_new);
        assert!(episodes[2].is_viewed);
    }

    #[tokio::test]
    async fn kakuyomu_rejects_invalid_catalogs_without_mutating_the_watchlist() {
        let pool = setup_test_pool().await;
        let duplicate = kakuyomu_series(&["22", "22"]);
        assert!(
            add_watchlist_item_from_series(&pool, KAKUYOMU_WORK, &duplicate)
                .await
                .is_err()
        );
        assert!(listed_ids(&pool).await.is_empty());
        let valid = kakuyomu_series(&["11"]);
        add_watchlist_item_from_series(&pool, KAKUYOMU_WORK, &valid)
            .await
            .expect("add a valid catalog");
        let invalid = kakuyomu_series(&["22", "invalid"]);
        assert!(refresh_watchlist_item_from_series(&pool, "123", &invalid)
            .await
            .is_err());
        let episodes = list_watchlist_episode_rows(&pool, "kakuyomu", "123")
            .await
            .expect("list unchanged episodes");
        assert_eq!(episodes.len(), 1);
        assert_eq!(episodes[0].episode_id.as_deref(), Some("11"));
        let items = list_watchlist_items_with_pool(&pool)
            .await
            .expect("list unchanged work");
        assert_eq!(items[0].last_known_chapter, 1);
    }

    fn dated_series(published_at: Option<&str>, revised_at: Option<&str>) -> SeriesInfo {
        SeriesInfo {
            site: "syosetu".into(),
            novel_id: "n2000aa".into(),
            title: "날짜 작품".into(),
            author: Some("작가".into()),
            total_chapters: 1,
            chapters: vec![ChapterInfo {
                number: 1,
                url: "https://ncode.syosetu.com/n2000aa/1/".into(),
                title: Some("1화".into()),
                status: "pending".into(),
                published_at: published_at.map(Into::into),
                revised_at: revised_at.map(Into::into),
            }],
        }
    }

    async fn seed_in_order(pool: &Pool<Sqlite>, novel_ids: &[&str]) {
        // Each add lands on top, so seed in reverse to get `novel_ids` as display order.
        for novel_id in novel_ids.iter().rev() {
            add_watchlist_item_from_series(
                pool,
                &format!("https://ncode.syosetu.com/{novel_id}/"),
                &single_chapter_series("syosetu", novel_id),
            )
            .await
            .expect("seed watchlist item");
        }
    }

    async fn listed_ids(pool: &Pool<Sqlite>) -> Vec<String> {
        list_watchlist_items_with_pool(pool)
            .await
            .expect("list watchlist items")
            .into_iter()
            .map(|item| item.novel_id)
            .collect()
    }

    #[tokio::test]
    async fn newly_added_item_is_listed_first_and_readding_keeps_position() {
        let pool = setup_test_pool().await;
        seed_in_order(&pool, &["a", "b", "c"]).await;
        assert_eq!(listed_ids(&pool).await, ["a", "b", "c"]);

        add_watchlist_item_from_series(
            &pool,
            "https://ncode.syosetu.com/b/",
            &single_chapter_series("syosetu", "b"),
        )
        .await
        .expect("re-add existing item");
        assert_eq!(listed_ids(&pool).await, ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn move_swaps_only_with_neighbor() {
        let pool = setup_test_pool().await;
        seed_in_order(&pool, &["a", "b", "c", "d"]).await;

        move_watchlist_item_with_pool(&pool, "syosetu", "c", WatchlistMoveDirection::Up)
            .await
            .expect("move c up");
        assert_eq!(listed_ids(&pool).await, ["a", "c", "b", "d"]);

        move_watchlist_item_with_pool(&pool, "syosetu", "a", WatchlistMoveDirection::Down)
            .await
            .expect("move a down");
        assert_eq!(listed_ids(&pool).await, ["c", "a", "b", "d"]);
    }

    #[tokio::test]
    async fn move_returns_order_read_in_the_same_transaction() {
        let pool = setup_test_pool().await;
        seed_in_order(&pool, &["a", "b", "c"]).await;

        let moved =
            move_watchlist_item_with_pool(&pool, "syosetu", "c", WatchlistMoveDirection::Up)
                .await
                .expect("move c up");
        let moved_ids: Vec<_> = moved.iter().map(|item| item.novel_id.as_str()).collect();
        assert_eq!(moved_ids, ["a", "c", "b"]);

        let unchanged =
            move_watchlist_item_with_pool(&pool, "syosetu", "a", WatchlistMoveDirection::Up)
                .await
                .expect("move first up");
        let unchanged_ids: Vec<_> = unchanged
            .iter()
            .map(|item| item.novel_id.as_str())
            .collect();
        assert_eq!(unchanged_ids, ["a", "c", "b"]);
    }

    #[tokio::test]
    async fn move_past_either_end_keeps_order() {
        let pool = setup_test_pool().await;
        seed_in_order(&pool, &["a", "b", "c"]).await;

        move_watchlist_item_with_pool(&pool, "syosetu", "a", WatchlistMoveDirection::Up)
            .await
            .expect("move first up");
        move_watchlist_item_with_pool(&pool, "syosetu", "c", WatchlistMoveDirection::Down)
            .await
            .expect("move last down");

        assert_eq!(listed_ids(&pool).await, ["a", "b", "c"]);
    }

    #[tokio::test]
    async fn move_rejects_unknown_item_and_matches_site() {
        let pool = setup_test_pool().await;
        seed_in_order(&pool, &["a", "b"]).await;

        assert!(
            move_watchlist_item_with_pool(&pool, "nocturne", "b", WatchlistMoveDirection::Up)
                .await
                .is_err()
        );
        assert_eq!(listed_ids(&pool).await, ["a", "b"]);
    }

    #[tokio::test]
    async fn moved_order_survives_refresh_and_removal() {
        let pool = setup_test_pool().await;
        seed_in_order(&pool, &["a", "b", "c"]).await;
        move_watchlist_item_with_pool(&pool, "syosetu", "c", WatchlistMoveDirection::Up)
            .await
            .expect("move c up");

        // Refresh rewrites updated_at; it must not reshuffle the persisted order.
        sqlx::query(
            "UPDATE watchlist_items SET updated_at = '2000-01-01 00:00:00' WHERE novel_id = 'a'",
        )
        .execute(&pool)
        .await
        .expect("age first item");
        for novel_id in ["c", "b"] {
            refresh_watchlist_item_from_series(
                &pool,
                novel_id,
                &single_chapter_series("syosetu", novel_id),
            )
            .await
            .expect("refresh item");
        }
        assert_eq!(listed_ids(&pool).await, ["a", "c", "b"]);

        remove_watchlist_item_with_pool(&pool, "syosetu", "c")
            .await
            .expect("remove middle item");
        assert_eq!(listed_ids(&pool).await, ["a", "b"]);
        move_watchlist_item_with_pool(&pool, "syosetu", "b", WatchlistMoveDirection::Up)
            .await
            .expect("move after removal");
        assert_eq!(listed_ids(&pool).await, ["b", "a"]);
    }

    #[tokio::test]
    async fn move_targets_the_site_scoped_item_when_novel_ids_collide() {
        let pool = setup_test_pool().await;
        seed_in_order(&pool, &["x", "shared"]).await;
        add_watchlist_item_from_series(
            &pool,
            "https://novel18.syosetu.com/shared/",
            &single_chapter_series("nocturne", "shared"),
        )
        .await
        .expect("seed nocturne item");
        // Display order: nocturne:shared, syosetu:x, syosetu:shared.

        move_watchlist_item_with_pool(&pool, "syosetu", "shared", WatchlistMoveDirection::Up)
            .await
            .expect("move syosetu item up");

        let keys: Vec<String> = list_watchlist_items_with_pool(&pool)
            .await
            .expect("list items")
            .into_iter()
            .map(|item| format!("{}:{}", item.site, item.novel_id))
            .collect();
        assert_eq!(keys, ["nocturne:shared", "syosetu:shared", "syosetu:x"]);

        move_watchlist_item_with_pool(&pool, "nocturne", "shared", WatchlistMoveDirection::Down)
            .await
            .expect("move nocturne item down");
        let keys: Vec<String> = list_watchlist_items_with_pool(&pool)
            .await
            .expect("list items")
            .into_iter()
            .map(|item| format!("{}:{}", item.site, item.novel_id))
            .collect();
        assert_eq!(keys, ["syosetu:shared", "nocturne:shared", "syosetu:x"]);
    }

    #[tokio::test]
    async fn move_and_remove_keep_translation_data() {
        let pool = setup_test_pool().await;
        seed_in_order(&pool, &["a", "b"]).await;
        for novel_id in ["a", "b"] {
            sqlx::query(
                "INSERT INTO translation_cache
                    (text_hash, site, novel_id, context_fingerprint, normalized_source, original_text, translated_text)
                 VALUES (?, 'syosetu', ?, 'ctx', 'src', 'src', '번역')",
            )
            .bind(format!("hash-{novel_id}"))
            .bind(novel_id)
            .execute(&pool)
            .await
            .expect("seed translation cache");
            sqlx::query(
                "INSERT INTO completed_chapters (site, novel_id, chapter_number, paragraph_count)
                 VALUES ('syosetu', ?, 1, 10)",
            )
            .bind(novel_id)
            .execute(&pool)
            .await
            .expect("seed completed chapter");
        }

        move_watchlist_item_with_pool(&pool, "syosetu", "b", WatchlistMoveDirection::Up)
            .await
            .expect("move b up");
        remove_watchlist_item_with_pool(&pool, "syosetu", "a")
            .await
            .expect("remove a");

        let cache: Vec<(String, String)> = sqlx::query_as(
            "SELECT novel_id, translated_text FROM translation_cache ORDER BY novel_id",
        )
        .fetch_all(&pool)
        .await
        .expect("read cache");
        assert_eq!(
            cache,
            [
                ("a".to_string(), "번역".to_string()),
                ("b".to_string(), "번역".to_string())
            ]
        );
        let completed: Vec<(String, i64)> = sqlx::query_as(
            "SELECT novel_id, paragraph_count FROM completed_chapters ORDER BY novel_id",
        )
        .fetch_all(&pool)
        .await
        .expect("read completed chapters");
        assert_eq!(completed, [("a".to_string(), 10), ("b".to_string(), 10)]);
    }

    #[tokio::test]
    async fn move_preserves_episode_and_viewed_state() {
        let pool = setup_test_pool().await;
        seed_in_order(&pool, &["a", "b"]).await;
        sqlx::query("UPDATE watchlist_episodes SET is_new = 1 WHERE novel_id = 'b'")
            .execute(&pool)
            .await
            .expect("mark new episode");
        mark_episode_viewed_with_pool(&pool, "syosetu", "a", 1, None)
            .await
            .expect("mark viewed");

        move_watchlist_item_with_pool(&pool, "syosetu", "b", WatchlistMoveDirection::Up)
            .await
            .expect("move b up");

        let items = list_watchlist_items_with_pool(&pool)
            .await
            .expect("list items");
        assert_eq!(items[0].novel_id, "b");
        assert_eq!(items[0].new_episode_count, 1);
        let viewed = list_watchlist_episode_rows(&pool, "syosetu", "a")
            .await
            .expect("list episodes");
        assert!(viewed[0].is_viewed);
    }

    async fn stored_dates(pool: &Pool<Sqlite>) -> (Option<String>, Option<String>) {
        let episodes = list_watchlist_episode_rows(pool, "syosetu", "n2000aa")
            .await
            .expect("list dated episodes");
        assert_eq!(episodes.len(), 1);
        (episodes[0].published_at.clone(), episodes[0].revised_at.clone())
    }

    fn dates(published_at: Option<&str>, revised_at: Option<&str>) -> (Option<String>, Option<String>) {
        (published_at.map(Into::into), revised_at.map(Into::into))
    }

    #[tokio::test]
    async fn watchlist_episode_source_dates_round_trip_through_add_and_refresh() {
        let pool = setup_test_pool().await;

        add_watchlist_item_from_series(
            &pool,
            "https://ncode.syosetu.com/n2000aa/",
            &dated_series(Some("2012/11/22 17:00"), Some("2013/11/27 13:06")),
        )
        .await
        .expect("add dated watchlist item");
        assert_eq!(
            stored_dates(&pool).await,
            dates(Some("2012/11/22 17:00"), Some("2013/11/27 13:06"))
        );

        refresh_watchlist_item_from_series(
            &pool,
            "n2000aa",
            &dated_series(Some("2012/11/23 18:00"), Some("2014/01/02 03:04")),
        )
        .await
        .expect("refresh with corrected dates");
        assert_eq!(
            stored_dates(&pool).await,
            dates(Some("2012/11/23 18:00"), Some("2014/01/02 03:04"))
        );

        // A missing posting date is a parse failure, not a source fact: keep the stored
        // value. A missing revision date means "not revised" and clears it.
        refresh_watchlist_item_from_series(&pool, "n2000aa", &dated_series(None, None))
            .await
            .expect("refresh without dates");
        assert_eq!(stored_dates(&pool).await, dates(Some("2012/11/23 18:00"), None));

        add_watchlist_item_from_series(
            &pool,
            "https://ncode.syosetu.com/n2000aa/",
            &dated_series(None, Some("2015/05/06 07:08")),
        )
        .await
        .expect("re-add without posting date");
        assert_eq!(
            stored_dates(&pool).await,
            dates(Some("2012/11/23 18:00"), Some("2015/05/06 07:08"))
        );
    }

    #[tokio::test]
    async fn remove_watchlist_item_removes_only_target_watchlist_state() {
        let pool = setup_test_pool().await;
        let syosetu_series = SeriesInfo {
            site: "syosetu".into(),
            novel_id: "n1000aa".into(),
            title: "일반 작품".into(),
            author: Some("작가".into()),
            total_chapters: 1,
            chapters: vec![ChapterInfo {
                number: 1,
                url: "https://ncode.syosetu.com/n1000aa/1/".into(),
                title: Some("1화".into()),
                status: "pending".into(),
                published_at: None,
                revised_at: None,
            }],
        };
        let nocturne_series = SeriesInfo {
            site: "nocturne".into(),
            novel_id: "n1000aa".into(),
            title: "R18 작품".into(),
            author: Some("작가".into()),
            total_chapters: 1,
            chapters: vec![ChapterInfo {
                number: 1,
                url: "https://novel18.syosetu.com/n1000aa/1/".into(),
                title: Some("1화".into()),
                status: "pending".into(),
                published_at: None,
                revised_at: None,
            }],
        };

        add_watchlist_item_from_series(
            &pool,
            "https://ncode.syosetu.com/n1000aa/",
            &syosetu_series,
        )
        .await
        .expect("seed syosetu watchlist item");
        add_watchlist_item_from_series(
            &pool,
            "https://novel18.syosetu.com/n1000aa/",
            &nocturne_series,
        )
        .await
        .expect("seed nocturne watchlist item");

        for site in ["syosetu", "nocturne"] {
            sqlx::query(
                "INSERT INTO viewed_episodes (site, novel_id, chapter_number)
                 VALUES (?, ?, ?)",
            )
            .bind(site)
            .bind("n1000aa")
            .bind(1_i64)
            .execute(&pool)
            .await
            .expect("seed viewed episode");
        }

        remove_watchlist_item_with_pool(&pool, "syosetu", "n1000aa")
            .await
            .expect("remove syosetu watchlist item");

        mark_episode_viewed_with_pool(&pool, "syosetu", "n1000aa", 1, None)
            .await
            .expect("ignore viewed marker for removed item");

        let items = list_watchlist_items_with_pool(&pool)
            .await
            .expect("list remaining watchlist items");
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].site, "nocturne");
        refresh_watchlist_item_from_series(&pool, "n1000aa", &syosetu_series)
            .await
            .expect("refresh removed watchlist item");
        assert!(list_watchlist_episode_rows(&pool, "syosetu", "n1000aa")
            .await
            .expect("list removed episodes")
            .is_empty());
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM viewed_episodes WHERE site = ? AND novel_id = ?",
            )
            .bind("syosetu")
            .bind("n1000aa")
            .fetch_one(&pool)
            .await
            .expect("count removed viewed episodes"),
            0
        );
        assert_eq!(
            list_watchlist_episode_rows(&pool, "nocturne", "n1000aa")
                .await
                .expect("list remaining episodes")
                .len(),
            1
        );
        assert_eq!(
            sqlx::query_scalar::<_, i64>(
                "SELECT COUNT(*) FROM viewed_episodes WHERE site = ? AND novel_id = ?",
            )
            .bind("nocturne")
            .bind("n1000aa")
            .fetch_one(&pool)
            .await
            .expect("count remaining viewed episodes"),
            1
        );
    }

    #[tokio::test]
    async fn remove_transaction_reserves_sqlite_writer_before_reading() {
        let database_path = std::env::temp_dir().join(format!(
            "transnovel-watchlist-race-{}.db",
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
        sqlx::query(include_str!("../db/migrations/005_watchlist.sql"))
            .execute(&pool)
            .await
            .expect("apply watchlist migration");
        sqlx::query(
            "INSERT INTO watchlist_items (site, work_url, novel_id, title)
             VALUES (?, ?, ?, ?)",
        )
        .bind("syosetu")
        .bind("https://ncode.syosetu.com/n1000aa/")
        .bind("n1000aa")
        .bind("작품")
        .execute(&pool)
        .await
        .expect("seed watchlist item");

        let mut removal_connection = pool.acquire().await.expect("removal connection");
        let mut removal_transaction = begin_watchlist_write_transaction(&mut removal_connection)
            .await
            .expect("begin removal transaction");
        sqlx::query("SELECT COUNT(*) FROM watchlist_items")
            .fetch_one(&mut *removal_transaction)
            .await
            .expect("read inside removal transaction");

        let mut competing_connection = pool.acquire().await.expect("competing connection");
        sqlx::query("PRAGMA busy_timeout = 0")
            .execute(&mut *competing_connection)
            .await
            .expect("disable waiting for competing writer");
        let competing_error = competing_connection
            .begin_with("BEGIN IMMEDIATE")
            .await
            .expect_err("removal transaction must reserve the SQLite writer");
        assert!(
            competing_error.to_string().contains("database is locked"),
            "unexpected competing writer error: {competing_error}"
        );

        removal_transaction
            .rollback()
            .await
            .expect("rollback removal transaction");
        let competing_transaction = competing_connection
            .begin_with("BEGIN IMMEDIATE")
            .await
            .expect("writer lock must be released after rollback");
        competing_transaction
            .rollback()
            .await
            .expect("rollback competing transaction");
        drop(removal_connection);
        drop(competing_connection);
        pool.close().await;
        let _ = std::fs::remove_file(database_path);
    }

    #[tokio::test]
    async fn add_watchlist_item_marks_existing_episodes_as_not_new() {
        let pool = setup_test_pool().await;

        let series = SeriesInfo {
            site: "syosetu".into(),
            novel_id: "n3645ly".into(),
            title: "작품".into(),
            author: Some("작가".into()),
            total_chapters: 2,
            chapters: vec![
                ChapterInfo {
                    number: 1,
                    url: "https://ncode.syosetu.com/n3645ly/1/".into(),
                    title: Some("1화".into()),
                    status: "pending".into(),
                    published_at: None,
                    revised_at: None,
                },
                ChapterInfo {
                    number: 2,
                    url: "https://ncode.syosetu.com/n3645ly/2/".into(),
                    title: Some("2화".into()),
                    status: "pending".into(),
                    published_at: None,
                    revised_at: None,
                },
            ],
        };

        add_watchlist_item_from_series(&pool, "https://ncode.syosetu.com/n3645ly/", &series)
            .await
            .expect("add watchlist item");

        let episodes = list_watchlist_episode_rows(&pool, "syosetu", "n3645ly")
            .await
            .expect("episode rows");
        assert!(episodes.iter().all(|episode| !episode.is_new));
    }

    #[test]
    fn watchlist_supports_syosetu_nocturne_and_kakuyomu() {
        assert!(is_watchlist_supported_site("syosetu"));
        assert!(is_watchlist_supported_site("nocturne"));
        assert!(is_watchlist_supported_site("kakuyomu"));
        assert!(!is_watchlist_supported_site("hameln"));
    }

    #[test]
    fn find_watchlist_item_matches_site_and_novel_id() {
        let item = find_watchlist_item(
            vec![
                WatchlistItem {
                    site: "syosetu".into(),
                    work_url: "https://ncode.syosetu.com/n1000aa/".into(),
                    novel_id: "n1000aa".into(),
                    title: "일반 작품".into(),
                    author: None,
                    last_known_chapter: 1,
                    last_checked_at: None,
                    last_check_status: "ok".into(),
                    last_check_error: None,
                    new_episode_count: 0,
                },
                WatchlistItem {
                    site: "nocturne".into(),
                    work_url: "https://novel18.syosetu.com/n1000aa/".into(),
                    novel_id: "n1000aa".into(),
                    title: "R18 작품".into(),
                    author: None,
                    last_known_chapter: 1,
                    last_checked_at: None,
                    last_check_status: "ok".into(),
                    last_check_error: None,
                    new_episode_count: 1,
                },
            ],
            "nocturne",
            "n1000aa",
        )
        .expect("matching watchlist item");

        assert_eq!(item.site, "nocturne");
        assert_eq!(item.title, "R18 작품");
    }

    #[tokio::test]
    async fn refresh_watchlist_item_marks_only_newly_added_episodes() {
        let pool = setup_test_pool().await;

        let series = SeriesInfo {
            site: "syosetu".into(),
            novel_id: "n3645ly".into(),
            title: "작품".into(),
            author: Some("작가".into()),
            total_chapters: 2,
            chapters: vec![
                ChapterInfo {
                    number: 1,
                    url: "https://ncode.syosetu.com/n3645ly/1/".into(),
                    title: Some("1화".into()),
                    status: "pending".into(),
                    published_at: None,
                    revised_at: None,
                },
                ChapterInfo {
                    number: 2,
                    url: "https://ncode.syosetu.com/n3645ly/2/".into(),
                    title: Some("2화".into()),
                    status: "pending".into(),
                    published_at: None,
                    revised_at: None,
                },
            ],
        };

        add_watchlist_item_from_series(&pool, "https://ncode.syosetu.com/n3645ly/", &series)
            .await
            .expect("seed watchlist item");

        let refreshed = SeriesInfo {
            site: "syosetu".into(),
            novel_id: "n3645ly".into(),
            title: "작품".into(),
            author: Some("작가".into()),
            total_chapters: 3,
            chapters: vec![
                ChapterInfo {
                    number: 1,
                    url: "https://ncode.syosetu.com/n3645ly/1/".into(),
                    title: Some("1화".into()),
                    status: "pending".into(),
                    published_at: None,
                    revised_at: None,
                },
                ChapterInfo {
                    number: 2,
                    url: "https://ncode.syosetu.com/n3645ly/2/".into(),
                    title: Some("2화".into()),
                    status: "pending".into(),
                    published_at: None,
                    revised_at: None,
                },
                ChapterInfo {
                    number: 3,
                    url: "https://ncode.syosetu.com/n3645ly/3/".into(),
                    title: Some("3화".into()),
                    status: "pending".into(),
                    published_at: None,
                    revised_at: None,
                },
            ],
        };

        let summary = refresh_watchlist_item_from_series(&pool, "n3645ly", &refreshed)
            .await
            .expect("refresh watchlist item");

        assert_eq!(summary.new_episode_count, 1);
        let episodes = list_watchlist_episode_rows(&pool, "syosetu", "n3645ly")
            .await
            .expect("episode rows");
        assert_eq!(episodes.iter().filter(|episode| episode.is_new).count(), 1);
        assert_eq!(
            episodes.last().map(|episode| episode.chapter_number),
            Some(3)
        );
    }

    #[tokio::test]
    async fn readding_watchlist_item_preserves_existing_new_flags() {
        let pool = setup_test_pool().await;

        let series = SeriesInfo {
            site: "syosetu".into(),
            novel_id: "n3645ly".into(),
            title: "작품".into(),
            author: Some("작가".into()),
            total_chapters: 2,
            chapters: vec![
                ChapterInfo {
                    number: 1,
                    url: "https://ncode.syosetu.com/n3645ly/1/".into(),
                    title: Some("1화".into()),
                    status: "pending".into(),
                    published_at: None,
                    revised_at: None,
                },
                ChapterInfo {
                    number: 2,
                    url: "https://ncode.syosetu.com/n3645ly/2/".into(),
                    title: Some("2화".into()),
                    status: "pending".into(),
                    published_at: None,
                    revised_at: None,
                },
            ],
        };

        add_watchlist_item_from_series(&pool, "https://ncode.syosetu.com/n3645ly/", &series)
            .await
            .expect("seed watchlist item");

        sqlx::query(
            "UPDATE watchlist_episodes
             SET is_new = 1
             WHERE site = ? AND novel_id = ? AND chapter_number = ?",
        )
        .bind("syosetu")
        .bind("n3645ly")
        .bind(2_i64)
        .execute(&pool)
        .await
        .expect("mark chapter as new");

        add_watchlist_item_from_series(&pool, "https://ncode.syosetu.com/n3645ly/", &series)
            .await
            .expect("re-add watchlist item");

        let episodes = list_watchlist_episode_rows(&pool, "syosetu", "n3645ly")
            .await
            .expect("episode rows");
        let chapter_two = episodes
            .iter()
            .find(|episode| episode.chapter_number == 2)
            .expect("chapter 2");

        assert!(chapter_two.is_new);
    }

    #[tokio::test]
    async fn list_watchlist_items_includes_new_episode_count() {
        let pool = setup_test_pool().await;

        let series = SeriesInfo {
            site: "syosetu".into(),
            novel_id: "n3645ly".into(),
            title: "작품".into(),
            author: Some("작가".into()),
            total_chapters: 1,
            chapters: vec![ChapterInfo {
                number: 1,
                url: "https://ncode.syosetu.com/n3645ly/1/".into(),
                title: Some("1화".into()),
                status: "pending".into(),
                published_at: None,
                revised_at: None,
            }],
        };

        add_watchlist_item_from_series(&pool, "https://ncode.syosetu.com/n3645ly/", &series)
            .await
            .expect("seed watchlist item");

        sqlx::query(
            "INSERT INTO watchlist_episodes (site, novel_id, chapter_number, chapter_url, title, is_new)
             VALUES (?, ?, ?, ?, ?, 1)
             ON CONFLICT(site, novel_id, chapter_number) DO UPDATE SET is_new = 1",
        )
        .bind("syosetu")
        .bind("n3645ly")
        .bind(2_i64)
        .bind("https://ncode.syosetu.com/n3645ly/2/")
        .bind("2화")
        .execute(&pool)
        .await
        .expect("insert new episode");

        let items = list_watchlist_items_with_pool(&pool)
            .await
            .expect("watchlist items");

        assert_eq!(items.len(), 1);
        assert_eq!(items[0].new_episode_count, 1);
    }

    #[tokio::test]
    async fn mark_episode_viewed_clears_new_flag_for_that_episode() {
        let pool = setup_test_pool().await;

        let series = SeriesInfo {
            site: "syosetu".into(),
            novel_id: "n3645ly".into(),
            title: "작품".into(),
            author: Some("작가".into()),
            total_chapters: 1,
            chapters: vec![ChapterInfo {
                number: 1,
                url: "https://ncode.syosetu.com/n3645ly/1/".into(),
                title: Some("1화".into()),
                status: "pending".into(),
                published_at: None,
                revised_at: None,
            }],
        };

        add_watchlist_item_from_series(&pool, "https://ncode.syosetu.com/n3645ly/", &series)
            .await
            .expect("seed watchlist item");

        sqlx::query(
            "UPDATE watchlist_episodes
             SET is_new = 1
             WHERE site = ? AND novel_id = ? AND chapter_number = ?",
        )
        .bind("syosetu")
        .bind("n3645ly")
        .bind(1_i64)
        .execute(&pool)
        .await
        .expect("mark new");

        let update = mark_episode_viewed_with_pool(&pool, "syosetu", "n3645ly", 1, None)
            .await
            .expect("mark viewed");

        assert_eq!(update.site, "syosetu");
        assert_eq!(update.novel_id, "n3645ly");
        assert_eq!(update.chapter_number, 1);
        assert_eq!(update.remaining_new_episode_count, 0);
        assert!(update.cleared_new_flag);

        let episodes = list_watchlist_episode_rows(&pool, "syosetu", "n3645ly")
            .await
            .expect("episode rows");
        let episode = episodes
            .iter()
            .find(|episode| episode.chapter_number == 1)
            .expect("chapter 1");
        assert!(!episode.is_new);
        assert!(episode.is_viewed);
    }

    #[tokio::test]
    async fn watchlist_episode_state_is_scoped_by_site() {
        let pool = setup_test_pool().await;

        let syosetu_series = SeriesInfo {
            site: "syosetu".into(),
            novel_id: "n1000aa".into(),
            title: "일반 작품".into(),
            author: Some("작가".into()),
            total_chapters: 1,
            chapters: vec![ChapterInfo {
                number: 1,
                url: "https://ncode.syosetu.com/n1000aa/1/".into(),
                title: Some("1화".into()),
                status: "pending".into(),
                published_at: None,
                revised_at: None,
            }],
        };
        let nocturne_series = SeriesInfo {
            site: "nocturne".into(),
            novel_id: "n1000aa".into(),
            title: "R18 작품".into(),
            author: Some("작가".into()),
            total_chapters: 1,
            chapters: vec![ChapterInfo {
                number: 1,
                url: "https://novel18.syosetu.com/n1000aa/1/".into(),
                title: Some("1화".into()),
                status: "pending".into(),
                published_at: None,
                revised_at: None,
            }],
        };

        add_watchlist_item_from_series(&pool, "https://ncode.syosetu.com/n1000aa/", &syosetu_series)
            .await
            .expect("seed syosetu watchlist item");
        add_watchlist_item_from_series(&pool, "https://novel18.syosetu.com/n1000aa/", &nocturne_series)
            .await
            .expect("seed nocturne watchlist item");

        sqlx::query(
            "UPDATE watchlist_episodes
             SET is_new = 1
             WHERE site = ? AND novel_id = ? AND chapter_number = ?",
        )
        .bind("nocturne")
        .bind("n1000aa")
        .bind(1_i64)
        .execute(&pool)
        .await
        .expect("mark nocturne episode as new");

        let syosetu_episodes = list_watchlist_episode_rows(&pool, "syosetu", "n1000aa")
            .await
            .expect("syosetu episodes");
        let nocturne_episodes = list_watchlist_episode_rows(&pool, "nocturne", "n1000aa")
            .await
            .expect("nocturne episodes");

        assert!(!syosetu_episodes[0].is_new);
        assert!(nocturne_episodes[0].is_new);
    }
}
