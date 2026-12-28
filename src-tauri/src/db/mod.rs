pub mod schema;

use sqlx::{
    sqlite::{SqliteConnectOptions, SqlitePoolOptions},
    Pool, Row, Sqlite,
};
use std::str::FromStr;
use std::sync::OnceLock;
use tauri::{AppHandle, Manager};

static DB_POOL: OnceLock<Pool<Sqlite>> = OnceLock::new();

pub async fn init_db(app: &AppHandle) -> Result<(), String> {
    let app_dir = app.path().app_data_dir().map_err(|e| e.to_string())?;

    std::fs::create_dir_all(&app_dir).map_err(|e| e.to_string())?;

    let db_path = app_dir.join("novels.db");
    let db_url = format!("sqlite:{}", db_path.display());

    let pool = SqlitePoolOptions::new()
        .max_connections(5)
        .connect_with(sqlite_connect_options(&db_url)?)
        .await
        .map_err(|e| e.to_string())?;

    initialize_database(&pool).await?;

    DB_POOL.set(pool).map_err(|_| "DB already initialized")?;

    let config_path = crate::services::llm_config::config_file_path().ok();
    migrate_legacy_settings(get_pool()?, config_path.as_deref()).await;

    Ok(())
}

pub(crate) fn sqlite_connect_options(database_url: &str) -> Result<SqliteConnectOptions, String> {
    SqliteConnectOptions::from_str(database_url)
        .map(|options| {
            options
                .create_if_missing(true)
                .foreign_keys(true)
                .busy_timeout(std::time::Duration::from_secs(5))
        })
        .map_err(|error| error.to_string())
}

pub(crate) async fn initialize_database(pool: &Pool<Sqlite>) -> Result<(), String> {
    sqlx::query(include_str!("migrations/001_initial.sql"))
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

    sqlx::query(include_str!("migrations/002_api_logs.sql"))
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

    sqlx::query(include_str!(
        "migrations/004_novel_character_dictionary.sql"
    ))
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;

    sqlx::query(include_str!("migrations/005_watchlist.sql"))
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;

    let has_provider: Vec<(String,)> =
        sqlx::query_as("SELECT name FROM pragma_table_info('api_logs') WHERE name = 'provider'")
            .fetch_all(pool)
            .await
            .map_err(|e| e.to_string())?;

    if has_provider.is_empty() {
        sqlx::query(include_str!("migrations/003_api_logs_provider.sql"))
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
    }

    crate::services::api_logger::strip_legacy_gemini_keys(pool).await?;

    run_migrations(pool).await?;

    crate::services::work_lease::clear_stale_leases(pool).await?;

    Ok(())
}

async fn execute_migration_transaction(
    pool: &Pool<Sqlite>,
    sql: &'static str,
    check_query: &'static str,
    expected_count: i64,
) -> Result<(), String> {
    let mut connection = pool.acquire().await.map_err(|e| e.to_string())?;
    sqlx::query("BEGIN IMMEDIATE")
        .execute(&mut *connection)
        .await
        .map_err(|e| e.to_string())?;

    let count_result = sqlx::query(check_query)
        .fetch_one(&mut *connection)
        .await
        .map_err(|e| e.to_string());
    let count: i64 = match count_result {
        Ok(row) => row.get(0),
        Err(error) => {
            let _ = sqlx::query("ROLLBACK").execute(&mut *connection).await;
            return Err(error);
        }
    };
    if count == expected_count {
        sqlx::query("COMMIT")
            .execute(&mut *connection)
            .await
            .map_err(|e| e.to_string())?;
        return Ok(());
    }
    if let Err(error) = sqlx::raw_sql(sql).execute(&mut *connection).await {
        let _ = sqlx::query("ROLLBACK").execute(&mut *connection).await;
        return Err(error.to_string());
    }
    sqlx::query("COMMIT")
        .execute(&mut *connection)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}
async fn run_migrations(pool: &Pool<Sqlite>) -> Result<(), String> {
    // SQLite lacks ALTER TABLE ... ADD COLUMN IF NOT EXISTS. Legacy cache rows
    // are discarded because their site/context identity is unknowable.
    let cache_columns: Vec<(String,)> = sqlx::query_as(
        "SELECT name FROM pragma_table_info('translation_cache')
         WHERE name IN ('site', 'novel_id', 'context_fingerprint', 'normalized_source')",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    if cache_columns.len() < 4 {
        execute_migration_transaction(
            pool,
            include_str!("migrations/007_cache_identity.sql"),
            "SELECT COUNT(*) FROM pragma_table_info('translation_cache')
             WHERE name IN ('site', 'novel_id', 'context_fingerprint', 'normalized_source')",
            4,
        )
        .await?;
    }

    // Tables created before migration 010 still carry `hit_count DEFAULT 1`; that
    // default marks a cache that may hold raw streaming rows and write-inflated hits.
    const CANONICAL_CACHE_CHECK: &str =
        "SELECT COUNT(*) FROM pragma_table_info('translation_cache')
         WHERE name = 'hit_count' AND dflt_value = '0'";
    let canonical_cache: i64 = sqlx::query_scalar(CANONICAL_CACHE_CHECK)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;

    if canonical_cache == 0 {
        execute_migration_transaction(
            pool,
            include_str!("migrations/010_canonical_translation_cache.sql"),
            CANONICAL_CACHE_CHECK,
            1,
        )
        .await?;
    }

    let completed_site: Vec<(String,)> = sqlx::query_as(
        "SELECT name FROM pragma_table_info('completed_chapters') WHERE name = 'site'",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    if completed_site.is_empty() {
        execute_migration_transaction(
            pool,
            include_str!("migrations/008_completed_chapter_site.sql"),
            "SELECT COUNT(*) FROM pragma_table_info('completed_chapters')
             WHERE name = 'site'",
            1,
        )
        .await?;
    }
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_cache_identity
         ON translation_cache(site, novel_id, context_fingerprint)",
    )
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;
    sqlx::query(
        "CREATE INDEX IF NOT EXISTS idx_completed_chapters_work
         ON completed_chapters(site, novel_id)",
    )
    .execute(pool)
    .await
    .map_err(|e| e.to_string())?;

    let has_watchlist_episode_site: Vec<(String,)> = sqlx::query_as(
        "SELECT name FROM pragma_table_info('watchlist_episodes') WHERE name = 'site'",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    if has_watchlist_episode_site.is_empty() {
        sqlx::query(include_str!("migrations/006_watchlist_site_scope.sql"))
            .execute(pool)
            .await
            .map_err(|e| e.to_string())?;
    }

    const WATCHLIST_ORDER_CHECK: &str =
        "SELECT COUNT(*) FROM pragma_table_info('watchlist_items') WHERE name = 'sort_order'";
    let has_watchlist_order: i64 = sqlx::query_scalar(WATCHLIST_ORDER_CHECK)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;

    if has_watchlist_order == 0 {
        execute_migration_transaction(
            pool,
            include_str!("migrations/011_watchlist_order.sql"),
            WATCHLIST_ORDER_CHECK,
            1,
        )
        .await?;
    }

    // Must run after 006: 006 recreates `watchlist_episodes` and would drop these columns.
    const WATCHLIST_EPISODE_DATES_CHECK: &str =
        "SELECT COUNT(*) FROM pragma_table_info('watchlist_episodes')
         WHERE name IN ('published_at', 'revised_at')";
    let watchlist_episode_dates: i64 = sqlx::query_scalar(WATCHLIST_EPISODE_DATES_CHECK)
        .fetch_one(pool)
        .await
        .map_err(|e| e.to_string())?;

    if watchlist_episode_dates < 2 {
        execute_migration_transaction(
            pool,
            include_str!("migrations/012_watchlist_episode_dates.sql"),
            WATCHLIST_EPISODE_DATES_CHECK,
            2,
        )
        .await?;
    }

    let has_chapter_content_hash: Vec<(String,)> = sqlx::query_as(
        "SELECT name FROM pragma_table_info('chapters') WHERE name = 'content_hash'",
    )
    .fetch_all(pool)
    .await
    .map_err(|e| e.to_string())?;

    if has_chapter_content_hash.is_empty() {
        execute_migration_transaction(
            pool,
            include_str!("migrations/009_chapter_content_hash.sql"),
            "SELECT COUNT(*) FROM pragma_table_info('chapters')
             WHERE name = 'content_hash'",
            1,
        )
        .await?;
    }

    migrate_kakuyomu_episodes(pool).await
}

async fn migrate_kakuyomu_episodes(pool: &Pool<Sqlite>) -> Result<(), String> {
    use sqlx::Connection;
    use std::collections::{HashMap, HashSet};

    let mut connection = pool.acquire().await.map_err(|e| e.to_string())?;
    let mut tx = connection
        .begin_with("BEGIN IMMEDIATE")
        .await
        .map_err(|e| e.to_string())?;
    let applied: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('chapters') WHERE name = 'episode_id')",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if !applied {
        sqlx::raw_sql(include_str!("migrations/013_kakuyomu_episode_identity.sql"))
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        let mut duplicates = HashSet::new();
        for (select, update) in [
            (
                "SELECT c.id, n.novel_id, c.chapter_url FROM chapters c
                 JOIN novels n ON n.id = c.novel_id WHERE n.site = 'kakuyomu'",
                "UPDATE chapters SET episode_id = ?, display_number = chapter_number WHERE id = ?",
            ),
            (
                "SELECT id, novel_id, chapter_url FROM watchlist_episodes WHERE site = 'kakuyomu'",
                "UPDATE watchlist_episodes SET episode_id = ?, display_number = chapter_number WHERE id = ?",
            ),
        ] {
            let rows: Vec<(i64, String, String)> = sqlx::query_as(select)
                .fetch_all(&mut *tx).await.map_err(|e| e.to_string())?;
            let mut identities = HashMap::new();
            for (id, work, url) in &rows {
                if let Some(episode) = crate::parsers::kakuyomu::episode_id(url, work) {
                    // Duplicate URLs cannot tell us which legacy state belongs to the episode.
                    identities.entry((work, episode)).and_modify(|row| *row = None).or_insert(Some(*id));
                }
            }
            for ((work, episode), id) in identities {
                if let Some(id) = id {
                    sqlx::query(update).bind(episode).bind(id).execute(&mut *tx)
                        .await.map_err(|e| e.to_string())?;
                } else {
                    duplicates.insert((work.to_owned(), episode.to_owned()));
                }
            }
        }

        // Use one display order even when the first launch after upgrade is offline.
        sqlx::query(
            "UPDATE chapters AS c SET display_number = (
                 SELECT e.display_number FROM watchlist_episodes e
                 WHERE e.site = n.site AND e.novel_id = n.novel_id AND e.episode_id = c.episode_id
             ) FROM novels n
             WHERE n.id = c.novel_id AND n.site = 'kakuyomu' AND c.episode_id IS NOT NULL
               AND EXISTS (SELECT 1 FROM watchlist_episodes e
                           WHERE e.site = n.site AND e.novel_id = n.novel_id)",
        )
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;

        // A direct open could record a view before the next watchlist refresh.
        // Keep that episode hidden until a catalog confirms its position.
        let direct_views: Vec<(i64, String, String)> = sqlx::query_as(
            "SELECT c.id, n.novel_id, c.episode_id FROM viewed_episodes v
             JOIN watchlist_items w ON w.site = v.site AND w.novel_id = v.novel_id
             JOIN novels n ON n.site = v.site AND n.novel_id = v.novel_id
             JOIN chapters c ON c.novel_id = n.id AND c.chapter_number = v.chapter_number
             WHERE v.site = 'kakuyomu' AND c.episode_id IS NOT NULL AND NOT EXISTS (
                 SELECT 1 FROM watchlist_episodes e WHERE e.site = v.site AND e.novel_id = v.novel_id
                   AND (e.chapter_number = v.chapter_number OR e.episode_id = c.episode_id)
             )",
        )
        .fetch_all(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
        for (chapter, work, episode) in direct_views {
            if duplicates.contains(&(work, episode)) {
                continue;
            }
            sqlx::query(
                "INSERT INTO watchlist_episodes (site, novel_id, chapter_number, episode_id, chapter_url)
                 SELECT n.site, n.novel_id, c.chapter_number, c.episode_id, c.chapter_url
                 FROM chapters c JOIN novels n ON n.id = c.novel_id WHERE c.id = ?",
            )
            .bind(chapter)
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
        }

        // Older clients could refresh the watchlist and the stored text from
        // different catalogs. An ordinal alone cannot resolve conflicting URLs.
        sqlx::query(
            "UPDATE viewed_episodes AS v SET episode_id = (
                 SELECT e.episode_id FROM watchlist_episodes e
                 LEFT JOIN novels n ON n.site = e.site AND n.novel_id = e.novel_id
                 LEFT JOIN chapters c ON c.novel_id = n.id AND c.chapter_number = e.chapter_number
                 WHERE e.site = v.site AND e.novel_id = v.novel_id AND e.chapter_number = v.chapter_number
                   AND (c.id IS NULL OR c.episode_id = e.episode_id)
             ) WHERE v.site = 'kakuyomu'",
        ).execute(&mut *tx).await.map_err(|e| e.to_string())?;
    }
    let has_request_revisions: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('novels') WHERE name = 'catalog_request')",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if !has_request_revisions {
        sqlx::raw_sql(include_str!(
            "migrations/014_kakuyomu_request_revisions.sql"
        ))
        .execute(&mut *tx)
        .await
        .map_err(|e| e.to_string())?;
    }
    let has_catalog_fingerprint: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM pragma_table_info('novels') WHERE name = 'catalog_fingerprint')",
    )
    .fetch_one(&mut *tx)
    .await
    .map_err(|e| e.to_string())?;
    if !has_catalog_fingerprint {
        sqlx::raw_sql(include_str!("migrations/015_kakuyomu_catalog_sync.sql"))
            .execute(&mut *tx)
            .await
            .map_err(|e| e.to_string())?;
    }
    tx.commit().await.map_err(|e| e.to_string())
}

/// Converts the legacy model list once the database is available. The conversion is not part of
/// `initialize_database`: a failure there rolls back, leaves the rows unchanged for the next
/// startup and is logged, but it does not make the database unavailable.
pub(crate) async fn migrate_legacy_settings(
    pool: &Pool<Sqlite>,
    config_path: Option<&std::path::Path>,
) {
    if let Err(error) =
        crate::services::settings_view::migrate_legacy_model_list(pool, config_path).await
    {
        log::warn!("Legacy model list not converted: {}", error);
    }
}

pub fn get_pool() -> Result<&'static Pool<Sqlite>, String> {
    DB_POOL
        .get()
        .ok_or_else(|| "DB not initialized".to_string())
}

/// Installs a disposable in-memory database as the global pool for tests that
/// exercise code paths calling `get_pool()`. Pooled connections can close with
/// the runtime of the test that opened them; the keeper connection holds the
/// shared in-memory database open until the test process exits.
#[cfg(test)]
pub(crate) async fn shared_test_pool() -> &'static Pool<Sqlite> {
    use sqlx::ConnectOptions;

    static KEEPER: OnceLock<std::sync::Mutex<sqlx::SqliteConnection>> = OnceLock::new();
    static READY: tokio::sync::OnceCell<()> = tokio::sync::OnceCell::const_new();
    READY
        .get_or_init(|| async {
            let options = sqlite_connect_options("sqlite::memory:").expect("SQLite options");
            let keeper = options.connect().await.expect("keeper connection");
            if KEEPER.set(std::sync::Mutex::new(keeper)).is_err() {
                panic!("keeper connection is only set by shared_test_pool");
            }
            let pool = SqlitePoolOptions::new()
                .max_connections(5)
                .idle_timeout(None)
                .max_lifetime(None)
                .connect_lazy_with(options);
            initialize_database(&pool)
                .await
                .expect("initialize shared test database");
            DB_POOL
                .set(pool)
                .expect("global pool is only set by shared_test_pool in tests");
        })
        .await;
    get_pool().expect("shared test pool")
}

/// Opens a private database at `database_url` with every migration applied, like app startup.
#[cfg(test)]
pub(crate) async fn open_test_database(database_url: &str) -> Pool<Sqlite> {
    let pool = SqlitePoolOptions::new()
        .max_connections(1)
        .connect_with(sqlite_connect_options(database_url).expect("SQLite options"))
        .await
        .expect("open test database");
    initialize_database(&pool)
        .await
        .expect("initialize test database");
    pool
}

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::{sqlite::SqlitePoolOptions, Row};

    async fn legacy_episode_pool() -> Pool<Sqlite> {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        for sql in [
            include_str!("migrations/001_initial.sql"),
            include_str!("migrations/005_watchlist.sql"),
        ] {
            sqlx::raw_sql(sql).execute(&pool).await.unwrap();
        }
        pool
    }

    #[tokio::test]
    async fn kakuyomu_migration_retries_after_a_failed_backfill() {
        let pool = legacy_episode_pool().await;
        sqlx::raw_sql(
            "INSERT INTO novels(id, site, novel_id) VALUES (1, 'kakuyomu', '42');
             INSERT INTO chapters(novel_id, chapter_number, chapter_url)
             VALUES (1, 2, 'https://kakuyomu.jp/works/42/episodes/22');
             INSERT INTO watchlist_episodes(site, novel_id, chapter_number, chapter_url)
             VALUES ('kakuyomu', '42', 2, 'https://kakuyomu.jp/works/42/episodes/22');
             CREATE TRIGGER fail_episode_backfill BEFORE UPDATE ON watchlist_episodes
             BEGIN SELECT RAISE(ABORT, 'injected backfill failure'); END;",
        )
        .execute(&pool)
        .await
        .unwrap();

        let error = initialize_database(&pool).await.unwrap_err();
        assert!(error.contains("injected backfill failure"), "{error}");
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM pragma_table_info('chapters') WHERE name = 'episode_id'",
            )
            .await,
            0
        );
        sqlx::query("DROP TRIGGER fail_episode_backfill")
            .execute(&pool)
            .await
            .unwrap();
        initialize_database(&pool).await.unwrap();
        let recovered: (String, String) = sqlx::query_as(
            "SELECT c.episode_id, w.episode_id FROM chapters c
             JOIN watchlist_episodes w ON w.chapter_number = c.chapter_number",
        )
        .fetch_one(&pool)
        .await
        .unwrap();
        assert_eq!(recovered, ("22".into(), "22".into()));
    }

    #[tokio::test]
    async fn kakuyomu_request_migration_preserves_an_existing_episode_mapping() {
        let pool = legacy_episode_pool().await;
        sqlx::raw_sql(include_str!("migrations/013_kakuyomu_episode_identity.sql"))
            .execute(&pool)
            .await
            .unwrap();
        sqlx::raw_sql(
            "INSERT INTO novels(id, site, novel_id) VALUES (1, 'kakuyomu', '42');
             INSERT INTO chapters(id, novel_id, chapter_number, chapter_url, episode_id, display_number)
             VALUES (1, 1, 7, 'https://kakuyomu.jp/works/42/episodes/22', '22', 3);
             INSERT INTO translations(chapter_id, paragraph_index, original_text, translated_text)
             VALUES (1, 0, 'V2', 'saved V2');
             INSERT INTO completed_chapters(site, novel_id, chapter_number, paragraph_count)
             VALUES ('kakuyomu', '42', 7, 1);",
        )
        .execute(&pool)
        .await
        .unwrap();

        for revision in 1..=2 {
            initialize_database(&pool).await.unwrap();
            crate::services::chapter_persistence::KakuyomuRequest::begin(&pool, "kakuyomu", "42")
                .await
                .unwrap()
                .unwrap();
            let row: (i64, String, i64, String) = sqlx::query_as(
                "SELECT n.catalog_request, c.episode_id, c.display_number, t.translated_text
                 FROM chapters c JOIN novels n ON n.id = c.novel_id
                 JOIN translations t ON t.chapter_id = c.id
                 JOIN completed_chapters d ON d.chapter_number = c.chapter_number
                   AND d.site = n.site AND d.novel_id = n.novel_id",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(row, (revision, "22".into(), 3, "saved V2".into()));
        }
    }

    #[tokio::test]
    async fn kakuyomu_migration_does_not_transfer_views_between_conflicting_catalogs() {
        use crate::services::watchlist::{
            list_watchlist_episode_rows, mark_episode_viewed_with_pool,
        };

        let pool = legacy_episode_pool().await;
        sqlx::raw_sql(
            "INSERT INTO novels(id, site, novel_id) VALUES (1,'kakuyomu','42');
             INSERT INTO watchlist_items(site, work_url, novel_id, title)
             VALUES ('kakuyomu','https://kakuyomu.jp/works/42','42','work');
             INSERT INTO chapters(novel_id, chapter_number, chapter_url) VALUES
             (1, 1, 'https://kakuyomu.jp/works/42/episodes/11'),
             (1, 2, 'https://kakuyomu.jp/works/42/episodes/22'),
             (1, 3, 'https://kakuyomu.jp/works/42/episodes/33');
             INSERT INTO watchlist_episodes(site, novel_id, chapter_number, chapter_url) VALUES
             ('kakuyomu','42',1,'https://kakuyomu.jp/works/42/episodes/22'),
             ('kakuyomu','42',2,'https://kakuyomu.jp/works/42/episodes/11'),
             ('kakuyomu','42',3,'https://kakuyomu.jp/works/42/episodes/33');
             INSERT INTO viewed_episodes(site, novel_id, chapter_number)
             VALUES ('kakuyomu','42',1), ('kakuyomu','42',2), ('kakuyomu','42',3);
             INSERT INTO completed_chapters(site, novel_id, chapter_number, paragraph_count)
             VALUES ('kakuyomu','42',1,1);",
        )
        .execute(&pool)
        .await
        .unwrap();
        for _ in 0..2 {
            initialize_database(&pool).await.unwrap();
            let episodes = list_watchlist_episode_rows(&pool, "kakuyomu", "42")
                .await
                .unwrap();
            assert!(!episodes[0].is_viewed && !episodes[1].is_viewed);
            assert!(episodes[2].is_viewed);
            for episode in &episodes {
                let stored = crate::services::chapter_persistence::get_persisted_chapter_with_pool(
                    &pool,
                    "kakuyomu",
                    "42",
                    episode.chapter_number,
                )
                .await
                .unwrap()
                .unwrap();
                assert_eq!(stored.chapter_url, episode.chapter_url);
            }
            let completed: i64 = sqlx::query_scalar(
                "SELECT c.display_number FROM completed_chapters d
                 JOIN novels n ON n.site = d.site AND n.novel_id = d.novel_id
                 JOIN chapters c ON c.novel_id = n.id AND c.chapter_number = d.chapter_number",
            )
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(completed, 2);
            assert_eq!(
                count(&pool, "SELECT COUNT(*) FROM viewed_episodes").await,
                3
            );
        }
        mark_episode_viewed_with_pool(&pool, "kakuyomu", "42", 1, Some("11"))
            .await
            .unwrap();
        let episodes = list_watchlist_episode_rows(&pool, "kakuyomu", "42")
            .await
            .unwrap();
        assert!(!episodes[0].is_viewed && episodes[1].is_viewed);
    }

    #[tokio::test]
    async fn kakuyomu_migration_recovers_direct_views_before_the_first_catalog_refresh() {
        use crate::models::novel::{ChapterInfo, SeriesInfo};
        use crate::services::watchlist::{
            list_watchlist_episode_rows, refresh_watchlist_item_from_series,
        };

        let pool = legacy_episode_pool().await;
        sqlx::raw_sql(
            "INSERT INTO novels(id, site, novel_id) VALUES (1,'kakuyomu','42');
             INSERT INTO watchlist_items(site, work_url, novel_id, title)
             VALUES ('kakuyomu','https://kakuyomu.jp/works/42','42','work');
             INSERT INTO chapters(novel_id, chapter_number, chapter_url) VALUES
             (1, 2, 'https://kakuyomu.jp/works/42/episodes/22?ref=direct'),
             (1, 3, 'https://kakuyomu.jp/works/42/episodes/33'),
             (1, 4, 'https://kakuyomu.jp/works/42/episodes/44');
             INSERT INTO watchlist_episodes(site, novel_id, chapter_number, chapter_url) VALUES
             ('kakuyomu','42',1,'https://kakuyomu.jp/works/42/episodes/11'),
             ('kakuyomu','42',5,'https://kakuyomu.jp/works/42/episodes/33'),
             ('kakuyomu','42',6,'https://kakuyomu.jp/works/42/episodes/33#part'),
             ('kakuyomu','42',7,'https://kakuyomu.jp/works/42/episodes/44');
             INSERT INTO viewed_episodes(site, novel_id, chapter_number)
             VALUES ('kakuyomu','42',2), ('kakuyomu','42',3), ('kakuyomu','42',4);",
        )
        .execute(&pool)
        .await
        .unwrap();
        for _ in 0..2 {
            initialize_database(&pool).await.unwrap();
            let rows = list_watchlist_episode_rows(&pool, "kakuyomu", "42")
                .await
                .unwrap();
            assert_eq!(rows.len(), 2);
            let ids: Vec<Option<String>> = sqlx::query_scalar(
                "SELECT episode_id FROM viewed_episodes ORDER BY chapter_number",
            )
            .fetch_all(&pool)
            .await
            .unwrap();
            assert_eq!(ids, [Some("22".into()), None, None]);
        }
        let series = SeriesInfo {
            site: "kakuyomu".into(),
            novel_id: "42".into(),
            title: "work".into(),
            author: None,
            total_chapters: 4,
            chapters: ["33", "44", "22", "11"]
                .iter()
                .enumerate()
                .map(|(i, id)| ChapterInfo {
                    number: i as u32 + 1,
                    url: format!("https://kakuyomu.jp/works/42/episodes/{id}"),
                    title: None,
                    status: "pending".into(),
                    published_at: None,
                    revised_at: None,
                })
                .collect(),
        };
        refresh_watchlist_item_from_series(&pool, "42", &series)
            .await
            .unwrap();
        initialize_database(&pool).await.unwrap();
        let rows = list_watchlist_episode_rows(&pool, "kakuyomu", "42")
            .await
            .unwrap();
        assert_eq!(rows[2].episode_id.as_deref(), Some("22"));
        assert!(rows[2].is_viewed && !rows[2].is_new);
        assert!(!rows[0].is_viewed && !rows[1].is_viewed);
    }

    #[tokio::test]
    async fn kakuyomu_migration_only_links_unambiguous_urls_for_the_same_work() {
        let pool = legacy_episode_pool().await;
        sqlx::raw_sql(
            "INSERT INTO novels(id, site, novel_id) VALUES (1,'kakuyomu','42'),(2,'syosetu','42');
             INSERT INTO chapters(novel_id, chapter_number, chapter_url) VALUES
             (1, 1, 'https://kakuyomu.jp/works/42/episodes/99999999999999999999/?ref=test'),
             (1, 2, 'https://kakuyomu.jp/works/43/episodes/2'),
             (1, 3, 'https://kakuyomu.jp/works/42/episodes/3'),
             (1, 4, 'https://kakuyomu.jp/works/42/episodes/3#part'),
             (2, 5, 'https://kakuyomu.jp/works/42/episodes/5');
             INSERT INTO watchlist_episodes(site, novel_id, chapter_number, chapter_url)
             SELECT n.site, n.novel_id, c.chapter_number, c.chapter_url
             FROM chapters c JOIN novels n ON c.novel_id = n.id;
             INSERT INTO translations(chapter_id, paragraph_index, original_text, translated_text)
             SELECT id, 0, 'source', 'target' FROM chapters;",
        )
        .execute(&pool)
        .await
        .unwrap();

        for _ in 0..2 {
            initialize_database(&pool).await.unwrap();
            for select in [
                "SELECT episode_id, display_number FROM chapters ORDER BY chapter_number",
                "SELECT episode_id, display_number FROM watchlist_episodes ORDER BY chapter_number",
            ] {
                let rows: Vec<(Option<String>, Option<i64>)> =
                    sqlx::query_as(select).fetch_all(&pool).await.unwrap();
                assert_eq!(rows.len(), 5);
                assert_eq!(rows[0], (Some("99999999999999999999".into()), Some(1)));
                assert_eq!(
                    rows[1..],
                    [(None, None), (None, None), (None, None), (None, None)]
                );
            }
            assert_eq!(count(&pool, "SELECT COUNT(*) FROM translations").await, 5);
        }
    }

    #[tokio::test]
    async fn watchlist_order_migration_preserves_legacy_display_order_idempotently() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("create sqlite memory pool");
        sqlx::raw_sql(include_str!("migrations/001_initial.sql"))
            .execute(&pool)
            .await
            .expect("initial schema");
        sqlx::raw_sql(include_str!("migrations/005_watchlist.sql"))
            .execute(&pool)
            .await
            .expect("legacy watchlist schema");
        // Legacy display order was `updated_at DESC, id DESC`: expected b, c, a.
        // `a` gets the highest id, so ordering by id alone would put it first.
        for (novel_id, updated_at) in [
            ("a", "2026-01-01 00:00:00"),
            ("b", "2026-03-01 00:00:00"),
            ("c", "2026-03-01 00:00:00"),
        ] {
            sqlx::query(
                "INSERT INTO watchlist_items (site, work_url, novel_id, title, updated_at)
                 VALUES ('syosetu', 'https://example.invalid/', ?, ?, ?)",
            )
            .bind(novel_id)
            .bind(novel_id)
            .bind(updated_at)
            .execute(&pool)
            .await
            .expect("insert legacy watchlist item");
        }
        sqlx::query("UPDATE watchlist_items SET id = id + 20 WHERE novel_id = 'a'")
            .execute(&pool)
            .await
            .expect("give a the highest id");
        sqlx::query("UPDATE watchlist_items SET id = id + 10 WHERE novel_id = 'b'")
            .execute(&pool)
            .await
            .expect("give b a higher id than c");

        run_migrations(&pool).await.expect("run migrations");
        let migrated: Vec<(String, i64)> =
            sqlx::query_as("SELECT novel_id, sort_order FROM watchlist_items ORDER BY novel_id")
                .fetch_all(&pool)
                .await
                .expect("read migrated ranks");
        assert_eq!(
            migrated,
            [
                ("a".to_string(), 2),
                ("b".to_string(), 0),
                ("c".to_string(), 1)
            ]
        );

        sqlx::query("UPDATE watchlist_items SET sort_order = 7 WHERE novel_id = 'a'")
            .execute(&pool)
            .await
            .expect("simulate a later reorder");
        run_migrations(&pool).await.expect("repeat migrations");

        let ordered: Vec<(String, i64)> = sqlx::query_as(
            "SELECT novel_id, sort_order FROM watchlist_items ORDER BY sort_order ASC, id DESC",
        )
        .fetch_all(&pool)
        .await
        .expect("read ordered watchlist");
        assert_eq!(
            ordered,
            [
                ("b".to_string(), 0),
                ("c".to_string(), 1),
                ("a".to_string(), 7)
            ]
        );
    }

    #[tokio::test]
    async fn configured_pool_rejects_orphan_chapter_relationships() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlite_connect_options("sqlite::memory:").expect("SQLite options"))
            .await
            .expect("create foreign-key-enabled pool");
        initialize_database(&pool).await.expect("initialize schema");

        let error = sqlx::query(
            "INSERT INTO chapters
                (novel_id, chapter_number, chapter_url, original_content)
             VALUES (?, ?, ?, ?)",
        )
        .bind(999_i64)
        .bind(1_i64)
        .bind("https://example.invalid/orphan")
        .bind("<p>orphan</p>")
        .execute(&pool)
        .await
        .expect_err("foreign key must reject orphan chapter");

        assert!(error.to_string().contains("FOREIGN KEY constraint failed"));

        let translation_error = sqlx::query(
            "INSERT INTO translations
                (chapter_id, paragraph_index, original_text, translated_text)
             VALUES (?, ?, ?, ?)",
        )
        .bind(999_i64)
        .bind(0_i64)
        .bind("orphan")
        .bind("고아")
        .execute(&pool)
        .await
        .expect_err("foreign key must reject orphan translation");
        assert!(translation_error
            .to_string()
            .contains("FOREIGN KEY constraint failed"));
    }

    #[tokio::test]
    async fn repeated_initializer_preserves_novel_chapter_and_translation_rows() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time after Unix epoch")
            .as_nanos();
        let database_path = std::env::temp_dir().join(format!(
            "transnovel-chapter-persistence-{}-{unique}.db",
            std::process::id()
        ));
        let database_url = format!("sqlite:{}", database_path.display());
        let pool = SqlitePoolOptions::new()
            .max_connections(2)
            .connect_with(sqlite_connect_options(&database_url).expect("SQLite options"))
            .await
            .expect("create file-backed pool");
        initialize_database(&pool)
            .await
            .expect("run first initialization");

        let novel_id = sqlx::query("INSERT INTO novels (site, novel_id, title) VALUES (?, ?, ?)")
            .bind("syosetu")
            .bind("sentinel")
            .bind("보존 작품")
            .execute(&pool)
            .await
            .expect("insert sentinel novel")
            .last_insert_rowid();
        let chapter_id = sqlx::query(
            "INSERT INTO chapters
                (novel_id, chapter_number, chapter_url, original_content)
             VALUES (?, ?, ?, ?)",
        )
        .bind(novel_id)
        .bind(4_i64)
        .bind("https://example.invalid/4")
        .bind("<p>보존 본문</p>")
        .execute(&pool)
        .await
        .expect("insert sentinel chapter")
        .last_insert_rowid();
        let translation_id = sqlx::query(
            "INSERT INTO translations
                (chapter_id, paragraph_index, original_text, translated_text, model_used)
             VALUES (?, ?, ?, ?, ?)",
        )
        .bind(chapter_id)
        .bind(0_i64)
        .bind("보존 본문")
        .bind("preserved body")
        .bind("sentinel-model")
        .execute(&pool)
        .await
        .expect("insert sentinel translation")
        .last_insert_rowid();

        initialize_database(&pool)
            .await
            .expect("run repeated initialization");

        let row = sqlx::query(
            "SELECT novels.id AS novel_id, chapters.id AS chapter_id,
                    translations.id AS translation_id, translations.translated_text
             FROM novels
             INNER JOIN chapters ON chapters.novel_id = novels.id
             INNER JOIN translations ON translations.chapter_id = chapters.id
             WHERE novels.site = ? AND novels.novel_id = ?",
        )
        .bind("syosetu")
        .bind("sentinel")
        .fetch_one(&pool)
        .await
        .expect("read preserved relationship");
        assert_eq!(row.get::<i64, _>("novel_id"), novel_id);
        assert_eq!(row.get::<i64, _>("chapter_id"), chapter_id);
        assert_eq!(row.get::<i64, _>("translation_id"), translation_id);
        assert_eq!(row.get::<String, _>("translated_text"), "preserved body");

        pool.close().await;
        std::fs::remove_file(&database_path).expect("remove temporary database");
    }

    #[tokio::test]
    async fn initializer_adds_episode_dates_after_legacy_watchlist_site_rebuild() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("create sqlite memory pool");
        // Pre-006 shape: episode tables have no `site`. Index names match 005 so its
        // `CREATE INDEX IF NOT EXISTS` statements are no-ops, as on a real legacy DB.
        sqlx::raw_sql(
            "CREATE TABLE watchlist_items (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                site TEXT NOT NULL,
                work_url TEXT NOT NULL,
                novel_id TEXT NOT NULL,
                title TEXT NOT NULL,
                author TEXT,
                last_known_chapter INTEGER NOT NULL DEFAULT 0,
                last_checked_at DATETIME,
                last_check_status TEXT NOT NULL DEFAULT 'idle',
                last_check_error TEXT,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(site, novel_id)
            );
            CREATE TABLE watchlist_episodes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                novel_id TEXT NOT NULL,
                chapter_number INTEGER NOT NULL,
                chapter_url TEXT NOT NULL,
                title TEXT,
                is_new BOOLEAN NOT NULL DEFAULT 0,
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                updated_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(novel_id, chapter_number)
            );
            CREATE TABLE viewed_episodes (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                novel_id TEXT NOT NULL,
                chapter_number INTEGER NOT NULL,
                viewed_at DATETIME NOT NULL DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(novel_id, chapter_number)
            );
            CREATE INDEX idx_watchlist_episodes_novel ON watchlist_episodes(novel_id);
            CREATE INDEX idx_viewed_episodes_novel ON viewed_episodes(novel_id);
            INSERT INTO watchlist_items (site, work_url, novel_id, title)
                VALUES ('nocturne', 'https://novel18.syosetu.com/n3000aa/', 'n3000aa', 'legacy');
            INSERT INTO watchlist_episodes (novel_id, chapter_number, chapter_url, title)
                VALUES ('n3000aa', 1, 'https://novel18.syosetu.com/n3000aa/1/', '1화');",
        )
        .execute(&pool)
        .await
        .expect("create legacy watchlist schema");

        initialize_database(&pool)
            .await
            .expect("migrate legacy watchlist schema");
        // Checked before the repeat run: a second run would re-add columns that a
        // misordered 006 rebuild dropped, and hide the bug for the first app launch.
        let date_columns: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('watchlist_episodes')
             WHERE name IN ('published_at', 'revised_at')",
        )
        .fetch_one(&pool)
        .await
        .expect("count date columns");
        assert_eq!(date_columns, 2);

        initialize_database(&pool)
            .await
            .expect("repeat legacy watchlist migration");

        let row = sqlx::query(
            "SELECT site, title, published_at, revised_at FROM watchlist_episodes
             WHERE novel_id = 'n3000aa' AND chapter_number = 1",
        )
        .fetch_one(&pool)
        .await
        .expect("legacy episode survives with date columns");
        assert_eq!(row.get::<String, _>("site"), "nocturne");
        assert_eq!(row.get::<String, _>("title"), "1화");
        assert_eq!(row.get::<Option<String>, _>("published_at"), None);
        assert_eq!(row.get::<Option<String>, _>("revised_at"), None);
    }

    #[tokio::test]
    async fn initializer_adds_chapter_content_hash_to_legacy_schema_idempotently() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("create sqlite memory pool");
        sqlx::query(
            "CREATE TABLE chapters (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                novel_id INTEGER NOT NULL,
                chapter_number INTEGER NOT NULL,
                chapter_url TEXT NOT NULL,
                title TEXT,
                subtitle TEXT,
                original_content TEXT,
                status TEXT DEFAULT 'pending',
                created_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                UNIQUE(novel_id, chapter_number)
            )",
        )
        .execute(&pool)
        .await
        .expect("create legacy chapters table");

        initialize_database(&pool)
            .await
            .expect("migrate legacy database");
        initialize_database(&pool)
            .await
            .expect("repeat legacy migration");

        let column_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('chapters')
             WHERE name = 'content_hash'",
        )
        .fetch_one(&pool)
        .await
        .expect("read chapter columns");
        assert_eq!(column_count, 1);
    }

    #[tokio::test]
    async fn chapter_content_hash_migration_serializes_concurrent_initializers() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time after Unix epoch")
            .as_nanos();
        let database_path = std::env::temp_dir().join(format!(
            "transnovel-content-hash-migration-{}-{unique}.db",
            std::process::id()
        ));
        let database_url = format!("sqlite:{}", database_path.display());
        let first_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlite_connect_options(&database_url).expect("SQLite options"))
            .await
            .expect("create first pool");
        let second_pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect_with(sqlite_connect_options(&database_url).expect("SQLite options"))
            .await
            .expect("create second pool");
        sqlx::query(
            "CREATE TABLE chapters (
                id INTEGER PRIMARY KEY,
                original_content TEXT
            )",
        )
        .execute(&first_pool)
        .await
        .expect("create legacy chapters");

        let first_migration = execute_migration_transaction(
            &first_pool,
            include_str!("migrations/009_chapter_content_hash.sql"),
            "SELECT COUNT(*) FROM pragma_table_info('chapters')
             WHERE name = 'content_hash'",
            1,
        );
        let second_migration = execute_migration_transaction(
            &second_pool,
            include_str!("migrations/009_chapter_content_hash.sql"),
            "SELECT COUNT(*) FROM pragma_table_info('chapters')
             WHERE name = 'content_hash'",
            1,
        );
        let (first_result, second_result) = tokio::join!(first_migration, second_migration);
        first_result.expect("first migration");
        second_result.expect("second migration");

        let column_count: i64 = sqlx::query_scalar(
            "SELECT COUNT(*) FROM pragma_table_info('chapters')
             WHERE name = 'content_hash'",
        )
        .fetch_one(&first_pool)
        .await
        .expect("read chapter columns");
        assert_eq!(column_count, 1);

        first_pool.close().await;
        second_pool.close().await;
        std::fs::remove_file(database_path).expect("remove temporary database");
    }
    fn legacy_hit_count_cache_sql() -> String {
        include_str!("migrations/010_canonical_translation_cache.sql")
            .replace("hit_count INTEGER DEFAULT 0", "hit_count INTEGER DEFAULT 1")
    }

    async fn insert_cache_row(pool: &Pool<Sqlite>, hash: &str) {
        sqlx::query(
            "INSERT INTO translation_cache
                (text_hash, site, novel_id, context_fingerprint, normalized_source,
                 original_text, translated_text)
             VALUES (?, 'syosetu', 'novel', 'context', 'source', 'source', 'translation')",
        )
        .bind(hash)
        .execute(pool)
        .await
        .expect("insert cache row");
    }

    async fn count(pool: &Pool<Sqlite>, sql: &'static str) -> i64 {
        sqlx::query_scalar(sql)
            .fetch_one(pool)
            .await
            .expect("count rows")
    }

    #[tokio::test]
    async fn canonical_cache_migration_clears_post_007_cache_once() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("create sqlite memory pool");
        initialize_database(&pool).await.expect("initialize schema");
        sqlx::raw_sql(sqlx::AssertSqlSafe(legacy_hit_count_cache_sql()))
            .execute(&pool)
            .await
            .expect("recreate v0.1.5-v0.1.7 cache schema");
        insert_cache_row(&pool, "legacy-hash").await;
        sqlx::query("INSERT INTO settings (key, value) VALUES ('sentinel', 'kept')")
            .execute(&pool)
            .await
            .expect("insert setting");
        sqlx::query("INSERT INTO novels (site, novel_id, title) VALUES ('syosetu', 'n', 't')")
            .execute(&pool)
            .await
            .expect("insert novel");
        sqlx::query(
            "INSERT INTO completed_chapters (site, novel_id, chapter_number, paragraph_count)
             VALUES ('syosetu', 'n', 1, 3)",
        )
        .execute(&pool)
        .await
        .expect("insert completion");
        sqlx::query(
            "INSERT INTO chapters (novel_id, chapter_number, chapter_url, original_content)
             SELECT id, 1, 'https://example.invalid/1', '<p>src</p>' FROM novels",
        )
        .execute(&pool)
        .await
        .expect("insert chapter");
        sqlx::query(
            "INSERT INTO translations (chapter_id, paragraph_index, original_text, translated_text)
             SELECT id, 0, 'src', 'kept' FROM chapters",
        )
        .execute(&pool)
        .await
        .expect("insert translation");

        initialize_database(&pool)
            .await
            .expect("upgrade legacy cache");

        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM translation_cache").await,
            0
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM pragma_table_info('translation_cache')
                 WHERE name = 'hit_count' AND dflt_value = '0'"
            )
            .await,
            1
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM sqlite_master WHERE type = 'index'
                 AND tbl_name = 'translation_cache'
                 AND name IN ('idx_cache_identity', 'idx_cache_hash', 'idx_cache_novel_id')"
            )
            .await,
            3
        );
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM settings WHERE key = 'sentinel'"
            )
            .await,
            1
        );
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM novels").await, 1);
        assert_eq!(count(&pool, "SELECT COUNT(*) FROM chapters").await, 1);
        assert_eq!(
            count(
                &pool,
                "SELECT COUNT(*) FROM translations WHERE translated_text = 'kept'"
            )
            .await,
            1
        );
        assert_eq!(
            count(&pool, "SELECT COUNT(*) FROM completed_chapters").await,
            1
        );

        insert_cache_row(&pool, "canonical-hash").await;
        initialize_database(&pool)
            .await
            .expect("repeat initialization");
        run_migrations(&pool).await.expect("repeat migrations");

        assert_eq!(
            sqlx::query_as::<_, (String, i64)>(
                "SELECT text_hash, hit_count FROM translation_cache"
            )
            .fetch_all(&pool)
            .await
            .expect("read canonical cache"),
            vec![("canonical-hash".to_string(), 0)]
        );
    }

    #[tokio::test]
    async fn canonical_cache_migration_serializes_concurrent_initializers() {
        let unique = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .expect("system time after Unix epoch")
            .as_nanos();
        let database_path = std::env::temp_dir().join(format!(
            "transnovel-canonical-cache-migration-{}-{unique}.db",
            std::process::id()
        ));
        let database_url = format!("sqlite:{}", database_path.display());
        let connect = || async {
            SqlitePoolOptions::new()
                .max_connections(1)
                .connect_with(sqlite_connect_options(&database_url).expect("SQLite options"))
                .await
                .expect("create pool")
        };
        let first_pool = connect().await;
        let second_pool = connect().await;
        initialize_database(&first_pool)
            .await
            .expect("initialize schema");
        sqlx::raw_sql(sqlx::AssertSqlSafe(legacy_hit_count_cache_sql()))
            .execute(&first_pool)
            .await
            .expect("recreate v0.1.5-v0.1.7 cache schema");
        insert_cache_row(&first_pool, "legacy-hash").await;

        let (first_result, second_result) = tokio::join!(
            initialize_database(&first_pool),
            initialize_database(&second_pool)
        );
        first_result.expect("first initializer");
        second_result.expect("second initializer");

        assert_eq!(
            count(&first_pool, "SELECT COUNT(*) FROM translation_cache").await,
            0
        );
        assert_eq!(
            count(
                &first_pool,
                "SELECT COUNT(*) FROM pragma_table_info('translation_cache')
                 WHERE name = 'hit_count' AND dflt_value = '0'"
            )
            .await,
            1
        );

        first_pool.close().await;
        second_pool.close().await;
        std::fs::remove_file(database_path).expect("remove temporary database");
    }

    #[tokio::test]
    async fn legacy_cache_and_completion_rows_are_invalidated_idempotently() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("create sqlite memory pool");
        sqlx::query(
            "CREATE TABLE translation_cache (
                id INTEGER PRIMARY KEY AUTOINCREMENT,
                text_hash TEXT NOT NULL UNIQUE,
                novel_id TEXT,
                original_text TEXT NOT NULL,
                translated_text TEXT NOT NULL
            )",
        )
        .execute(&pool)
        .await
        .expect("create legacy cache");
        sqlx::query(
            "CREATE TABLE completed_chapters (
                novel_id TEXT NOT NULL,
                chapter_number INTEGER NOT NULL,
                paragraph_count INTEGER NOT NULL,
                completed_at DATETIME DEFAULT CURRENT_TIMESTAMP,
                PRIMARY KEY (novel_id, chapter_number)
            )",
        )
        .execute(&pool)
        .await
        .expect("create legacy completions");
        sqlx::query(include_str!("migrations/005_watchlist.sql"))
            .execute(&pool)
            .await
            .expect("create current watchlist schema");
        sqlx::query("CREATE TABLE translation_cache_v2 (id INTEGER)")
            .execute(&pool)
            .await
            .expect("create interrupted cache table");
        sqlx::query("CREATE TABLE completed_chapters_v2 (id INTEGER)")
            .execute(&pool)
            .await
            .expect("create interrupted completion table");
        sqlx::query(include_str!("migrations/001_initial.sql"))
            .execute(&pool)
            .await
            .expect("run initial schema against legacy database");
        sqlx::query(
            "INSERT INTO translation_cache
                (text_hash, novel_id, original_text, translated_text)
             VALUES ('legacy-hash', 'shared-id', 'source', 'legacy')",
        )
        .execute(&pool)
        .await
        .expect("insert legacy cache");
        sqlx::query(
            "INSERT INTO completed_chapters (novel_id, chapter_number, paragraph_count)
             VALUES ('shared-id', 1, 10)",
        )
        .execute(&pool)
        .await
        .expect("insert legacy completion");

        run_migrations(&pool).await.expect("run first migration");

        let cache_count: i64 = sqlx::query("SELECT COUNT(*) AS count FROM translation_cache")
            .fetch_one(&pool)
            .await
            .expect("count invalidated cache")
            .get("count");
        let completion_count: i64 = sqlx::query("SELECT COUNT(*) AS count FROM completed_chapters")
            .fetch_one(&pool)
            .await
            .expect("count invalidated completions")
            .get("count");
        assert_eq!(cache_count, 0);
        assert_eq!(completion_count, 0);

        sqlx::query(
            "INSERT INTO translation_cache
                (text_hash, site, novel_id, context_fingerprint, normalized_source,
                 original_text, translated_text)
             VALUES (?, ?, ?, ?, ?, ?, ?)",
        )
        .bind("identified-hash")
        .bind("syosetu")
        .bind("identified-novel")
        .bind("identified-context")
        .bind("identified-source")
        .bind("source")
        .bind("translation")
        .execute(&pool)
        .await
        .expect("insert identified cache");
        sqlx::query(
            "INSERT INTO completed_chapters
                (site, novel_id, chapter_number, paragraph_count)
             VALUES (?, ?, ?, ?)",
        )
        .bind("syosetu")
        .bind("identified-novel")
        .bind(7_i64)
        .bind(11_i64)
        .execute(&pool)
        .await
        .expect("insert identified completion");

        run_migrations(&pool)
            .await
            .expect("run idempotent migration");

        let cache_count: i64 = sqlx::query("SELECT COUNT(*) AS count FROM translation_cache")
            .fetch_one(&pool)
            .await
            .expect("count preserved cache")
            .get("count");
        let completion_count: i64 = sqlx::query("SELECT COUNT(*) AS count FROM completed_chapters")
            .fetch_one(&pool)
            .await
            .expect("count preserved completions")
            .get("count");
        assert_eq!(cache_count, 1);
        assert_eq!(completion_count, 1);

        let cache_row = sqlx::query(
            "SELECT site, novel_id, context_fingerprint, normalized_source,
                    original_text, translated_text
             FROM translation_cache",
        )
        .fetch_one(&pool)
        .await
        .expect("read preserved cache");
        assert_eq!(cache_row.get::<String, _>("site"), "syosetu");
        assert_eq!(cache_row.get::<String, _>("novel_id"), "identified-novel");
        assert_eq!(
            cache_row.get::<String, _>("context_fingerprint"),
            "identified-context"
        );
        assert_eq!(
            cache_row.get::<String, _>("normalized_source"),
            "identified-source"
        );
        assert_eq!(cache_row.get::<String, _>("original_text"), "source");
        assert_eq!(cache_row.get::<String, _>("translated_text"), "translation");

        let completion_row = sqlx::query(
            "SELECT site, novel_id, chapter_number, paragraph_count
             FROM completed_chapters",
        )
        .fetch_one(&pool)
        .await
        .expect("read preserved completion");
        assert_eq!(completion_row.get::<String, _>("site"), "syosetu");
        assert_eq!(
            completion_row.get::<String, _>("novel_id"),
            "identified-novel"
        );
        assert_eq!(completion_row.get::<i64, _>("chapter_number"), 7);
        assert_eq!(completion_row.get::<i64, _>("paragraph_count"), 11);

        let completion_indexes: Vec<String> = sqlx::query_scalar(
            "SELECT name
             FROM sqlite_master
             WHERE type = 'index'
               AND tbl_name = 'completed_chapters'
               AND name IN ('idx_completed_chapters_novel', 'idx_completed_chapters_work')
             ORDER BY name",
        )
        .fetch_all(&pool)
        .await
        .expect("read completion indexes");
        assert_eq!(
            completion_indexes,
            vec![
                "idx_completed_chapters_novel".to_string(),
                "idx_completed_chapters_work".to_string(),
            ]
        );

        assert_eq!(
            sqlx::query("SELECT COUNT(*) FROM pragma_table_info('translation_cache') WHERE name IN ('site', 'context_fingerprint', 'normalized_source')")
                .fetch_one(&pool)
                .await
                .expect("check cache columns")
                .get::<i64, _>(0),
            3
        );
        assert_eq!(
            sqlx::query(
                "SELECT COUNT(*) FROM pragma_table_info('completed_chapters') WHERE name = 'site'"
            )
            .fetch_one(&pool)
            .await
            .expect("check completion site column")
            .get::<i64, _>(0),
            1
        );
    }

    #[tokio::test]
    async fn upgrade_removes_gemini_credentials_without_discarding_unrelated_history() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        sqlx::raw_sql(include_str!("migrations/002_api_logs.sql"))
            .execute(&pool)
            .await
            .unwrap();
        let endpoint = "https://generativelanguage.googleapis.com/v1beta/models/example";
        let path = format!(
            "{endpoint}:streamGenerateContent?alt=sse&key= synthetic-one &key=synthetic-two"
        );
        let error = format!("request failed ({endpoint}:generateContent?key=synthetic-three)");
        let other = "https://example.org/help?key=public";
        sqlx::query(
            "INSERT INTO api_logs
                (id, timestamp, method, path, status, duration_ms, protocol, request_body, response_body, error)
             VALUES ('old', 1, 'POST', ?, 403, 23, 'Gemini', ?, ?, ?),
                    ('other', 2, 'GET', ?, 200, 11, 'Other', NULL, NULL, NULL)",
        )
        .bind(&path)
        .bind(r#"{"synthetic-one":"ordinary","key":"synthetic-two"}"#)
        .bind(r#"{"error":"\u0073ynthetic-three"}"#)
        .bind(&error)
        .bind(other)
        .execute(&pool)
        .await
        .unwrap();

        sqlx::query("UPDATE api_logs SET model = 'synthetic-one' WHERE id = 'old'")
            .execute(&pool)
            .await
            .unwrap();
        for index in 0..32 {
            sqlx::query(
                "INSERT INTO api_logs (id, timestamp, method, path, status, duration_ms, protocol)
                 VALUES (?, 3, 'POST', ?, 403, 23, 'Gemini')",
            )
            .bind(format!("page-{index}"))
            .bind(&path)
            .execute(&pool)
            .await
            .unwrap();
        }
        for _ in 0..2 {
            initialize_database(&pool).await.unwrap();
            let count: i64 = sqlx::query_scalar(
                "SELECT COUNT(*) FROM api_logs WHERE protocol = 'Gemini' AND path = ?",
            )
            .bind(format!("{endpoint}:streamGenerateContent?alt=sse"))
            .fetch_one(&pool)
            .await
            .unwrap();
            assert_eq!(count, 33);
            let row = sqlx::query("SELECT * FROM api_logs WHERE id = 'old'")
                .fetch_one(&pool)
                .await
                .unwrap();
            assert_eq!(
                row.get::<String, _>("path"),
                format!("{endpoint}:streamGenerateContent?alt=sse")
            );
            assert_eq!(
                row.get::<String, _>("error"),
                format!("request failed ({endpoint}:generateContent)")
            );
            assert_eq!(row.get::<i64, _>("duration_ms"), 23);
            assert!(!row.get::<String, _>("model").contains("synthetic-one"));
            for column in ["request_body", "response_body"] {
                let body: serde_json::Value = serde_json::from_str(row.get(column)).unwrap();
                assert!(!body.to_string().contains("synthetic-"));
            }
            let unchanged: String =
                sqlx::query_scalar("SELECT path FROM api_logs WHERE id = 'other'")
                    .fetch_one(&pool)
                    .await
                    .unwrap();
            assert_eq!(unchanged, other);
            let detail = crate::services::api_logger::get_api_log_detail_with_pool(&pool, "old")
                .await
                .unwrap();
            let payload = serde_json::to_string(&detail).unwrap();
            assert!(!payload.contains("synthetic-"));
            assert!(payload.contains("ordinary"));
        }
    }

    #[tokio::test]
    async fn upgrade_recovers_a_key_after_a_legacy_model_query() {
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .unwrap();
        initialize_database(&pool).await.unwrap();
        let base = "https://generativelanguage.googleapis.com/v1beta/models/example?rev=1:generateContent";
        let path = format!("{base}?key=synthetic-legacy");
        sqlx::query(
            "INSERT INTO api_logs (id, timestamp, method, path, status, duration_ms, protocol, error, response_body)
             VALUES ('query', 1, 'POST', ?, 400, 2, 'Gemini', ?, 'synthetic-legacy')",
        )
        .bind(&path)
        .bind(format!("request failed ({path})"))
        .execute(&pool)
        .await
        .unwrap();
        for _ in 0..2 {
            initialize_database(&pool).await.unwrap();
            let detail = crate::services::api_logger::get_api_log_detail_with_pool(&pool, "query")
                .await
                .unwrap();
            assert_eq!(detail.path, base);
            assert_eq!(detail.error, Some(format!("request failed ({base})")));
            assert_eq!(detail.response_body.as_deref(), Some("[REDACTED]"));
        }
    }

    #[tokio::test]
    async fn initializer_strips_legacy_gemini_keys_from_002_only_database_idempotently() {
        const KEY: &str = "AIzaLegacyFakeKey-153";
        const KEY_2: &str = "AIzaSecondFakeKey-153";
        const GEMINI: &str = "https://generativelanguage.googleapis.com/v1beta/models/gemini-x";
        const UNRELATED: &str = "see https://example.invalid/help?key=docs-123&page=2";
        // A genuine pre-003 database: 002 only, so rows have no provider column.
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .connect("sqlite::memory:")
            .await
            .expect("create disposable sqlite memory pool");
        sqlx::raw_sql(include_str!("migrations/002_api_logs.sql"))
            .execute(&pool)
            .await
            .expect("002-only api_logs schema");

        // (id, protocol, path, request_body, response_body, error)
        type Row = (
            String,
            String,
            String,
            Option<String>,
            Option<String>,
            Option<String>,
        );
        let row = |id: &str,
                   protocol: &str,
                   path: String,
                   request_body: Option<String>,
                   response_body: Option<String>,
                   error: Option<String>|
         -> Row {
            (
                id.to_string(),
                protocol.to_string(),
                path,
                request_body,
                response_body,
                error,
            )
        };
        let legacy_rows = vec![
            row(
                "gemini-ok",
                "Gemini",
                format!("{GEMINI}:generateContent?key={KEY}"),
                Some(r#"{"contents":[]}"#.into()),
                Some(r#"{"candidates":[]}"#.into()),
                None,
            ),
            row(
                "gemini-stream-send-error",
                "Gemini",
                format!("{GEMINI}:streamGenerateContent?alt=sse&key={KEY}"),
                None,
                None,
                Some(format!(
                    "error sending request for url ({GEMINI}:streamGenerateContent?alt=sse&key={KEY})"
                )),
            ),
            row(
                "gemini-adjacent-keys",
                "Gemini",
                format!("{GEMINI}:generateContent?key={KEY}&key={KEY_2}&trace=1"),
                None,
                None,
                None,
            ),
            row(
                "gemini-echoed-key",
                "Gemini",
                format!("{GEMINI}:generateContent?key={KEY}"),
                None,
                Some(format!(r#"{{"error":{{"message":"API key {KEY} not valid"}}}}"#)),
                Some(format!("HTTP 400 Bad Request; {UNRELATED}")),
            ),
            row(
                "gemini-unrelated-key-text",
                "Gemini",
                format!("{GEMINI}:generateContent"),
                None,
                Some(UNRELATED.into()),
                Some(UNRELATED.into()),
            ),
            row(
                "gemini-empty-key",
                "Gemini",
                format!("{GEMINI}:streamGenerateContent?key=&alt=sse"),
                None,
                None,
                None,
            ),
            row(
                "gemini-escaped-echo",
                "Gemini",
                format!("{GEMINI}:generateContent?key={KEY}"),
                None,
                Some(format!(
                    r#"{{"error":{{"message":"API key {} not valid"}}}}"#,
                    crate::services::mock_http::json_escaped(KEY)
                )),
                None,
            ),
            row(
                // Serialized once more, so every escape's backslash is doubled.
                "gemini-double-escaped-echo",
                "Gemini",
                format!("{GEMINI}:generateContent?key={KEY}"),
                None,
                Some(
                    serde_json::json!({ "error": { "message": format!(
                        "API key {} not valid",
                        crate::services::mock_http::json_escaped(KEY)
                    ) } })
                    .to_string(),
                ),
                None,
            ),
            row(
                // An escaped backslash before `u0041`: masking only `A…`
                // would leave `\` before the mask and break the JSON.
                "gemini-stray-backslash",
                "Gemini",
                format!("{GEMINI}:generateContent?key={KEY}"),
                None,
                Some(format!(
                    r#"{{"error":{{"message":"API key \\u{:04x}{} not valid"}}}}"#,
                    KEY.chars().next().unwrap() as u32,
                    &KEY[1..]
                )),
                None,
            ),
            row(
                "gemini-mixed-escapes",
                "Gemini",
                format!("{GEMINI}:generateContent?key={KEY}"),
                None,
                Some(format!(
                    r#"{{"error":{{"message":"API key {} not valid"}}}}"#,
                    crate::services::mock_http::mixed_json_escaped(KEY)
                )),
                None,
            ),
            row(
                "openai-unrelated",
                "openai",
                format!("{GEMINI}:generateContent?key={KEY}"),
                Some(KEY.into()),
                Some(KEY.into()),
                Some(UNRELATED.into()),
            ),
        ];
        for (index, legacy) in legacy_rows.iter().enumerate() {
            sqlx::query(
                "INSERT INTO api_logs (
                    id, timestamp, method, path, status, duration_ms, model,
                    protocol, input_tokens, output_tokens, request_body, response_body, error
                 ) VALUES (?, ?, 'POST', ?, 400, 42, 'gemini-x', ?, 7, 9, ?, ?, ?)",
            )
            .bind(&legacy.0)
            .bind(1_000 + index as i64)
            .bind(&legacy.2)
            .bind(&legacy.1)
            .bind(&legacy.3)
            .bind(&legacy.4)
            .bind(&legacy.5)
            .execute(&pool)
            .await
            .expect("insert legacy api log");
        }

        let mut expected = legacy_rows.clone();
        expected[0].2 = format!("{GEMINI}:generateContent");
        expected[1].2 = format!("{GEMINI}:streamGenerateContent?alt=sse");
        expected[1].5 = Some(format!(
            "error sending request for url ({GEMINI}:streamGenerateContent?alt=sse)"
        ));
        expected[2].2 = format!("{GEMINI}:generateContent?trace=1");
        expected[3].2 = format!("{GEMINI}:generateContent");
        expected[3].4 = Some(r#"{"error":{"message":"API key [REDACTED] not valid"}}"#.into());
        expected[5].2 = format!("{GEMINI}:streamGenerateContent?alt=sse");
        expected[6].2 = format!("{GEMINI}:generateContent");
        expected[6].4 = Some(r#"{"error":{"message":"API key [REDACTED] not valid"}}"#.into());
        for escaped in &mut expected[7..=9] {
            escaped.2 = format!("{GEMINI}:generateContent");
            escaped.4 = Some(r#"{"error":{"message":"API key [REDACTED] not valid"}}"#.into());
        }

        for run in ["first", "second"] {
            initialize_database(&pool)
                .await
                .unwrap_or_else(|error| panic!("{run} initializer run: {error}"));
            let rows: Vec<Row> = sqlx::query_as(
                "SELECT id, protocol, path, request_body, response_body, error
                 FROM api_logs ORDER BY timestamp",
            )
            .fetch_all(&pool)
            .await
            .expect("read api logs");
            assert_eq!(rows, expected, "{run} run");

            let metrics: Vec<(String, i64, i64, i64, i64, String, String)> = sqlx::query_as(
                "SELECT method, status, duration_ms, input_tokens, output_tokens, model, provider
                 FROM api_logs ORDER BY timestamp",
            )
            .fetch_all(&pool)
            .await
            .expect("read metrics");
            assert!(
                metrics.iter().all(|m| *m
                    == (
                        "POST".to_string(),
                        400,
                        42,
                        7,
                        9,
                        "gemini-x".to_string(),
                        String::new()
                    )),
                "{run} run changed diagnostic fields: {metrics:?}"
            );

            for id in [
                "gemini-ok",
                "gemini-stream-send-error",
                "gemini-adjacent-keys",
                "gemini-echoed-key",
                "gemini-escaped-echo",
                "gemini-double-escaped-echo",
                "gemini-stray-backslash",
                "gemini-mixed-escapes",
            ] {
                let detail = crate::services::api_logger::get_api_log_detail_with_pool(&pool, id)
                    .await
                    .expect("api log detail");
                if let Some(body) = detail.response_body.as_deref() {
                    serde_json::from_str::<serde_json::Value>(body).unwrap_or_else(|e| {
                        panic!("{run} run detail {id} response is not JSON ({e}): {body}")
                    });
                }
                // The detail view pretty-prints bodies with JSON.parse, which decodes escapes.
                for field in [
                    Some(detail.path.as_str()),
                    detail.request_body.as_deref(),
                    detail.response_body.as_deref(),
                    detail.error.as_deref(),
                ]
                .into_iter()
                .flatten()
                {
                    for key in [KEY, KEY_2] {
                        assert!(
                            !crate::services::mock_http::json_reveals(field, key),
                            "{run} run detail {id}: {field}"
                        );
                    }
                }
            }
        }
    }
}
