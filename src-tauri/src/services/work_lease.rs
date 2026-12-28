//! Work that fetches over the network and then writes to the database holds a lease row in
//! `settings` while it runs. Reset All checks the leases inside its transactions and does not
//! delete data that running work would write again.

use sqlx::{Pool, Sqlite, SqliteConnection};
use std::fs::{File, TryLockError};

const LEASE_KEY_PREFIX: &str = "work_lease:";
const LEASE_KEY_GLOB: &str = "work_lease:*";

pub(crate) struct WorkLease {
    row: Option<(Pool<Sqlite>, String)>,
    _lock: Option<File>,
}

// The lock is separate from SQLite's own locks. A crash releases it even if the row survives.
// An in-memory database belongs to this process and has no file to coordinate with other instances.
async fn lock_file(pool: &Pool<Sqlite>) -> Result<Option<File>, String> {
    let filename: String =
        sqlx::query_scalar("SELECT file FROM pragma_database_list WHERE name = 'main'")
            .fetch_one(pool)
            .await
            .map_err(|e| e.to_string())?;
    if filename.is_empty() {
        return Ok(None);
    }
    File::options()
        .create(true)
        .truncate(false)
        .read(true)
        .write(true)
        .open(format!("{filename}.work-lock"))
        .map(Some)
        .map_err(|e| e.to_string())
}

pub(crate) async fn begin_work(pool: &Pool<Sqlite>) -> Result<WorkLease, String> {
    let lock = lock_file(pool).await?;
    if let Some(file) = &lock {
        file.try_lock_shared().map_err(|e| e.to_string())?;
    }
    let key = format!("{LEASE_KEY_PREFIX}{}", uuid::Uuid::new_v4());
    sqlx::query("INSERT INTO settings (key, value) VALUES (?, '1')")
        .bind(&key)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(WorkLease {
        row: Some((pool.clone(), key)),
        _lock: lock,
    })
}

impl WorkLease {
    /// Ends the lease and waits until its row is deleted.
    #[cfg(test)]
    pub(crate) async fn end(mut self) -> Result<(), String> {
        match self.row.take() {
            Some((pool, key)) => delete_lease(&pool, &key).await,
            None => Ok(()),
        }
    }

    /// A lease without a row, for tests that build services directly.
    #[cfg(test)]
    pub(crate) fn none() -> Self {
        Self {
            row: None,
            _lock: None,
        }
    }
}

impl Drop for WorkLease {
    fn drop(&mut self) {
        // A reset that runs before this delete lands reports busy. A process that exits first
        // leaves the row behind for `clear_stale_leases`.
        if let Some((pool, key)) = self.row.take() {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                runtime.spawn(async move {
                    let _ = delete_lease(&pool, &key).await;
                });
            }
        }
    }
}

async fn delete_lease(pool: &Pool<Sqlite>, key: &str) -> Result<(), String> {
    sqlx::query("DELETE FROM settings WHERE key = ?")
        .bind(key)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}

/// Lease rows are internal: settings reads leave them out.
pub(crate) fn is_lease_key(key: &str) -> bool {
    key.starts_with(LEASE_KEY_PREFIX)
}

pub(crate) async fn has_active_work(conn: &mut SqliteConnection) -> Result<bool, String> {
    sqlx::query_scalar("SELECT EXISTS (SELECT 1 FROM settings WHERE key GLOB ?)")
        .bind(LEASE_KEY_GLOB)
        .fetch_one(conn)
        .await
        .map_err(|e| e.to_string())
}

/// Only an exclusive lock proves that no instance holds a live lease.
pub(crate) async fn clear_stale_leases(pool: &Pool<Sqlite>) -> Result<(), String> {
    let lock = lock_file(pool).await?;
    if let Some(file) = &lock {
        match file.try_lock() {
            Ok(()) => {}
            Err(TryLockError::WouldBlock) => return Ok(()),
            Err(TryLockError::Error(error)) => return Err(error.to_string()),
        }
    } else {
        // An in-memory database cannot outlive its owner.
        return Ok(());
    }
    sqlx::query("DELETE FROM settings WHERE key GLOB ?")
        .bind(LEASE_KEY_GLOB)
        .execute(pool)
        .await
        .map_err(|e| e.to_string())?;
    Ok(())
}
