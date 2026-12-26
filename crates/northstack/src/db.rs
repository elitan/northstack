//! The database: one SQLite file, opened the same way everywhere.
//!
//! - WAL mode: readers never block the writer and vice versa.
//! - `busy_timeout`: a writer waits up to 5 s for another writer instead of
//!   failing with "database is locked" (SQLite allows one writer at a time).
//! - Foreign keys are enforced.
//! - Planner statistics never describe a table as (nearly) empty, see
//!   `raise_small_statistics`.
//! - Start transactions with [`begin`] (`BEGIN IMMEDIATE`), not `pool.begin()`.
//!   A deferred transaction that reads and then writes fails with
//!   `SQLITE_BUSY` when another connection wrote in between; an immediate one
//!   takes the write lock up front and waits its turn instead.
//!
//! Times are stored as ISO 8601 text in UTC: [`NOW`] in SQL, or a bound
//! `chrono::DateTime<Utc>` from Rust. Both end in `+00:00`, so they compare
//! and sort correctly as text.

use std::path::PathBuf;
use std::str::FromStr;
use std::time::Duration;

use sqlx::sqlite::{
    SqliteConnectOptions, SqliteConnection, SqliteJournalMode, SqlitePoolOptions, SqliteSynchronous,
};
use sqlx::{Sqlite, SqlitePool, Transaction};

/// The current time in SQL, in the layout sqlx uses for `DateTime<Utc>`
/// (sqlx writes 0, 3, 6 or 9 fractional digits, this always 3; they still
/// sort correctly together): `strftime('%Y-%m-%dT%H:%M:%f+00:00')`. Use it
/// for defaults and updates:
///
/// ```sql
/// created_at TIMESTAMP NOT NULL DEFAULT (strftime('%Y-%m-%dT%H:%M:%f+00:00')),
/// UPDATE notes SET updated_at = strftime('%Y-%m-%dT%H:%M:%f+00:00') WHERE ...
/// ```
pub const NOW: &str = "strftime('%Y-%m-%dT%H:%M:%f+00:00')";

const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

/// Connection options for `url` (`sqlite:data/app.db`, a path, or
/// `sqlite::memory:`) with northstack's settings.
pub fn options(url: &str) -> sqlx::Result<SqliteConnectOptions> {
    let url = if url.starts_with("sqlite:") {
        url.to_string()
    } else {
        format!("sqlite:{url}")
    };
    Ok(SqliteConnectOptions::from_str(&url)?
        .create_if_missing(true)
        .journal_mode(SqliteJournalMode::Wal)
        .synchronous(SqliteSynchronous::Normal)
        .busy_timeout(BUSY_TIMEOUT)
        .foreign_keys(true)
        .optimize_on_close(true, None))
}

/// Open a pool, creating the file (and its directory) if needed.
pub async fn connect(url: &str, max_connections: u32) -> anyhow::Result<SqlitePool> {
    let options = options(url)?;
    let path = options.get_filename().to_path_buf();
    if let Some(dir) = path.parent().filter(|d| !d.as_os_str().is_empty())
        && !is_memory(url)
    {
        std::fs::create_dir_all(dir)
            .map_err(|e| anyhow::anyhow!("creating database directory {}: {e}", dir.display()))?;
    }
    SqlitePoolOptions::new()
        .max_connections(max_connections.max(1))
        .acquire_timeout(Duration::from_secs(10))
        .after_connect(|conn, _| {
            Box::pin(async move {
                // Only costs speed, so it never fails a connection (the
                // database can be read-only, or locked by a long write).
                if let Err(e) = raise_small_statistics(conn).await {
                    tracing::debug!(error = %e, "could not adjust planner statistics");
                }
                Ok(())
            })
        })
        .connect_with(options)
        .await
        .map_err(|e| anyhow::anyhow!("opening database {}: {e}", path.display()))
}

/// Make saved planner statistics say every table has at least 100 rows.
///
/// Connections run `PRAGMA optimize` when they close, which saves each table's
/// size in `sqlite_stat1`. For a table with one row SQLite then plans to scan
/// it rather than use an index, and keeps doing so while the table grows,
/// until a connection closes and measures again: after a launch or an import,
/// a session lookup reads every user and session. From about 80 rows the
/// framework's queries use their indexes, and 100 still tells SQLite that the
/// table is small, so it joins from a lookup table to a big one and not the
/// other way around (without any statistics it assumes a million rows).
///
/// Runs on every new connection, because SQLite reads the statistics when it
/// opens the database.
async fn raise_small_statistics(conn: &mut SqliteConnection) -> sqlx::Result<()> {
    let analyzed: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_schema WHERE name = 'sqlite_stat1')",
    )
    .fetch_one(&mut *conn)
    .await?;
    if !analyzed {
        return Ok(());
    }
    // `stat` is the number of rows, then other numbers: "1 1". Read first, so
    // that opening a connection rarely needs the write lock.
    let small: bool = sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM sqlite_stat1 WHERE CAST(stat AS INTEGER) < 100)",
    )
    .fetch_one(&mut *conn)
    .await?;
    if small {
        // A request may be waiting for this connection: don't make it wait for
        // a long write.
        set_busy_timeout(conn, Duration::from_millis(100)).await?;
        let raised = sqlx::query(
            "UPDATE sqlite_stat1 SET stat = '100' || ltrim(stat, '0123456789')
             WHERE CAST(stat AS INTEGER) < 100",
        )
        .execute(&mut *conn)
        .await;
        set_busy_timeout(conn, BUSY_TIMEOUT).await?;
        raised?;
    }
    // This connection has already read the old statistics, also if another one
    // raised them just now. This makes it read them again.
    sqlx::query("PRAGMA writable_schema = RESET")
        .execute(&mut *conn)
        .await?;
    Ok(())
}

async fn set_busy_timeout(conn: &mut SqliteConnection, timeout: Duration) -> sqlx::Result<()> {
    let pragma = format!("PRAGMA busy_timeout = {}", timeout.as_millis());
    sqlx::query(sqlx::AssertSqlSafe(pragma))
        .execute(conn)
        .await?;
    Ok(())
}

/// `sqlite::memory:` or `?mode=memory`. (sqlx names these
/// `file:sqlx-in-memory-N`, so the filename alone doesn't tell.)
fn is_memory(url: &str) -> bool {
    url.contains(":memory:") || url.contains("mode=memory")
}

/// Start a write transaction (`BEGIN IMMEDIATE`). Use this instead of
/// `pool.begin()`; see the module docs.
///
/// ```ignore
/// let mut tx = northstack::db::begin(&ctx.state.db).await?;
/// let note = db::insert(&mut *tx, &input.title).await?;
/// northstack::enqueue(&mut *tx, &AnalyzeNote { note_id: note.id }).await?;
/// tx.commit().await?;
/// ```
pub async fn begin(pool: &SqlitePool) -> sqlx::Result<Transaction<'static, Sqlite>> {
    pool.begin_with("BEGIN IMMEDIATE").await
}

/// The file behind a `DATABASE_URL`, for messages and `db-reset`. An error
/// for an in-memory database, which has no file.
pub fn file_path(url: &str) -> sqlx::Result<PathBuf> {
    if is_memory(url) {
        return Err(sqlx::Error::Configuration(
            format!("{url} is an in-memory database; it has no file").into(),
        ));
    }
    Ok(options(url)?.get_filename().to_path_buf())
}

#[cfg(test)]
mod tests {
    use sqlx::ConnectOptions;

    use super::*;

    /// Raising the statistics gives up on a locked database by itself, instead
    /// of using the connection's own, longer busy timeout.
    #[tokio::test]
    async fn raising_statistics_does_not_wait_for_a_long_write() {
        let db = crate::testing::db(&sqlx::migrate::Migrator::DEFAULT).await;
        // Saves "1 row" for this table.
        sqlx::raw_sql(
            "CREATE TABLE t (a INTEGER); CREATE INDEX t_a ON t (a);
             INSERT INTO t VALUES (1); ANALYZE t;",
        )
        .execute(&*db)
        .await
        .unwrap();
        let path: String = sqlx::query_scalar("SELECT file FROM pragma_database_list")
            .fetch_one(&*db)
            .await
            .unwrap();
        // The lock is held until this has returned, and this connection would
        // wait a day for it. So this returns only if the limit is in force,
        // however slow the machine is; the timeout just turns a hang into a
        // failure.
        let mut conn = options(&path)
            .unwrap()
            .busy_timeout(Duration::from_secs(24 * 60 * 60))
            .connect()
            .await
            .unwrap();
        let writer = begin(&db).await.unwrap();
        let raised =
            tokio::time::timeout(Duration::from_secs(120), raise_small_statistics(&mut conn))
                .await
                .expect("waits for the lock with the connection's own busy timeout");
        let error = raised.expect_err("the database is locked");
        assert!(error.to_string().contains("locked"), "{error}");
        writer.rollback().await.unwrap();

        // Without the lock it works.
        raise_small_statistics(&mut conn).await.unwrap();
        let stat: String = sqlx::query_scalar("SELECT stat FROM sqlite_stat1 WHERE idx = 't_a'")
            .fetch_one(&mut conn)
            .await
            .unwrap();
        assert_eq!(stat, "100 1");
    }
}
