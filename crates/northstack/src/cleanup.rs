//! Deleting many rows without blocking the app.
//!
//! SQLite allows one writer at a time, so one `DELETE` of a million rows keeps
//! every other write waiting until it is done, longer than their 5 s
//! `busy_timeout`. [`delete_in_batches`] takes the write lock for a few
//! milliseconds at a time and leaves it free in between.
//!
//! The deletes also fill the write-ahead log (WAL), which has to be copied
//! into the database file now and then. The cleanup does that itself, so that
//! no request pays for it.

use std::time::{Duration, Instant};

use sqlx::{AssertSqlSafe, SqlitePool};
use tokio_util::sync::CancellationToken;

/// Rows looked up at a time. Reading them takes no lock.
const PAGE: usize = 10_000;
/// A batch ends when it has held the write lock this long, however few rows
/// that is on a slow disk...
const MAX_HELD: Duration = Duration::from_millis(10);
/// ...and at this many rows, however fast.
const MAX_BATCH: usize = 1_000;
/// Rows deleted per call to the database, between two looks at the clock.
const GROUP: usize = 20;
/// The shortest time the write lock stays free between two batches.
const MIN_PAUSE: Duration = Duration::from_millis(5);
/// Copy the WAL into the database once it has this many pages: well before
/// 1000, where SQLite makes whoever commits next do it.
const CHECKPOINT_PAGES: i64 = 500;

/// The time `age` ago in SQL, in the layout of [`crate::db::NOW`].
pub(crate) fn ago(age: Duration) -> String {
    format!(
        "strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', '-{} seconds')",
        age.as_secs()
    )
}

/// Delete the rows of `table` that match `filter` (SQL, never user input), and
/// return how many. Between two batches the write lock stays free for as long
/// as the last batch held it, so other writers get their turn.
///
/// Stops after the current batch when `stop` is cancelled; call it again to
/// continue.
pub(crate) async fn delete_in_batches(
    pool: &SqlitePool,
    table: &str,
    filter: &str,
    stop: &CancellationToken,
) -> sqlx::Result<u64> {
    let find = find_sql(table, filter);
    let delete = delete_group_sql(table, filter);
    let mut deleted = 0;
    loop {
        if stop.is_cancelled() {
            return Ok(deleted);
        }
        // Not cancelled: a connection that is just being opened would go on
        // without the pool, and still be open when the app exits.
        let mut conn = pool.acquire().await?;
        let query =
            sqlx::query_scalar::<_, i64>(AssertSqlSafe(find.as_str())).fetch_all(&mut *conn);
        let Some(ids) = stop.run_until_cancelled(query).await else {
            return Ok(deleted);
        };
        let ids = ids?;
        drop(conn);
        let mut rest = ids.as_slice();
        while !rest.is_empty() {
            let batch = delete_batch(pool, &delete, rest).await?;
            deleted += batch.deleted;
            rest = &rest[batch.tried..];
            let pause = async {
                checkpoint(pool).await?;
                tokio::time::sleep(batch.held.max(MIN_PAUSE)).await;
                Ok::<_, sqlx::Error>(())
            };
            match stop.run_until_cancelled(pause).await {
                Some(result) => result?,
                None => return Ok(deleted),
            }
        }
        if ids.len() < PAGE {
            return Ok(deleted);
        }
    }
}

struct Batch {
    /// How many of the ids it got to.
    tried: usize,
    deleted: u64,
    /// How long it held the write lock.
    held: Duration,
}

/// Delete the first of `ids` in one transaction. `delete` takes [`GROUP`] ids.
async fn delete_batch(pool: &SqlitePool, delete: &str, ids: &[i64]) -> sqlx::Result<Batch> {
    let (mut tried, mut deleted) = (0, 0);
    let mut tx = crate::db::begin(pool).await?;
    let locked = Instant::now();
    for group in ids[..ids.len().min(MAX_BATCH)].chunks(GROUP) {
        let mut query = sqlx::query(AssertSqlSafe(delete));
        for id in group {
            query = query.bind(id);
        }
        deleted += query.execute(&mut *tx).await?.rows_affected();
        tried += group.len();
        if locked.elapsed() >= MAX_HELD {
            break;
        }
    }
    tx.commit().await?;
    Ok(Batch {
        tried,
        deleted,
        held: locked.elapsed(),
    })
}

/// Move what the deletes wrote to the WAL into the database file. Otherwise the
/// next request that writes does it in its own commit, and waits for the disk
/// (two fsyncs). Doesn't take the write lock.
async fn checkpoint(pool: &SqlitePool) -> sqlx::Result<()> {
    let mut mode = "NOOP"; // Only reports the size.
    // Writes that commit during a checkpoint are left over; the next round is
    // short and catches them. A long read can keep it from ever finishing.
    for _ in 0..4 {
        let (_busy, pages, copied): (i64, i64, i64) =
            sqlx::query_as(AssertSqlSafe(format!("PRAGMA wal_checkpoint({mode})")))
                .fetch_one(pool)
                .await?;
        if pages < CHECKPOINT_PAGES || copied == pages {
            break;
        }
        mode = "PASSIVE";
    }
    Ok(())
}

fn find_sql(table: &str, filter: &str) -> String {
    format!("SELECT rowid FROM {table} WHERE {filter} LIMIT {PAGE}")
}

/// [`GROUP`] deletes of one row each. SQLite always looks up `rowid = ?`
/// directly. For a list of rowids it may scan the whole table instead, when its
/// statistics are from a time the table was small. In a smaller group the last
/// ids are unbound, so NULL, and match nothing.
fn delete_group_sql(table: &str, filter: &str) -> String {
    (1..=GROUP).map(|n| delete_sql(table, filter, n)).collect()
}

/// Checks `filter` again: the row may have changed since it was found.
fn delete_sql(table: &str, filter: &str, param: usize) -> String {
    format!("DELETE FROM {table} WHERE rowid = ${param} AND ({filter});")
}

#[cfg(test)]
mod tests {
    use sqlx::migrate::Migrator;
    use sqlx::sqlite::{SqliteOperation, SqlitePoolOptions};

    use super::*;
    use crate::testing::TestDb;

    const DAY: Duration = Duration::from_secs(24 * 3600);
    const WEEK: Duration = Duration::from_secs(7 * 24 * 3600);

    async fn db() -> TestDb {
        crate::testing::db(&Migrator::DEFAULT).await
    }

    async fn exec(pool: &SqlitePool, sql: String) {
        sqlx::query(AssertSqlSafe(sql)).execute(pool).await.unwrap();
    }

    async fn count(pool: &SqlitePool, table: &str) -> i64 {
        sqlx::query_scalar(AssertSqlSafe(format!("SELECT count(*) FROM {table}")))
            .fetch_one(pool)
            .await
            .unwrap()
    }

    fn rows(n: usize) -> String {
        format!("WITH RECURSIVE s(i) AS (SELECT 1 UNION ALL SELECT i + 1 FROM s WHERE i < {n})")
    }

    async fn add_jobs(pool: &SqlitePool, n: usize, status: &str, age: Duration) {
        let (rows, at) = (rows(n), ago(age));
        exec(
            pool,
            format!(
                "{rows} INSERT INTO northstack_jobs
                   (kind, payload, status, max_attempts, timeout_secs, run_at, finished_at)
                 SELECT 'test', '{{}}', '{status}', 5, 300, {at}, {at} FROM s"
            ),
        )
        .await;
    }

    async fn add_sessions(pool: &SqlitePool, n: usize, expires_at: &str) {
        exec(
            pool,
            "INSERT OR IGNORE INTO northstack_users (id, email, password_hash)
             VALUES (x'00000000000000000000000000000001', 'a@example.com', 'x')"
                .into(),
        )
        .await;
        let rows = rows(n);
        exec(
            pool,
            format!(
                "{rows} INSERT INTO northstack_sessions (token_hash, user_id, expires_at)
                 SELECT randomblob(32), x'00000000000000000000000000000001', {expires_at} FROM s"
            ),
        )
        .await;
    }

    async fn plan(pool: &SqlitePool, sql: String) -> String {
        let steps: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                .fetch_all(pool)
                .await
                .unwrap();
        let steps: Vec<String> = steps.into_iter().map(|s| s.3).collect();
        steps.join("; ")
    }

    async fn ids(pool: &SqlitePool) -> Vec<i64> {
        sqlx::query_scalar("SELECT id FROM northstack_jobs")
            .fetch_all(pool)
            .await
            .unwrap()
    }

    #[tokio::test]
    async fn a_batch_is_limited_in_rows_and_in_time() {
        let db = db().await;
        add_jobs(&db, 3_000, "done", DAY).await;
        let delete = delete_group_sql("northstack_jobs", "status = 'done'");
        let batch = delete_batch(&db, &delete, &ids(&db).await).await.unwrap();
        assert!((1..=MAX_BATCH).contains(&batch.tried), "{}", batch.tried);
        assert_eq!(batch.deleted, batch.tried as u64);

        // A slow disk: every delete takes a millisecond or more.
        exec(
            &db,
            "CREATE TRIGGER slow AFTER DELETE ON northstack_jobs
             BEGIN SELECT length(hex(randomblob(2000000))); END"
                .into(),
        )
        .await;
        let batch = delete_batch(&db, &delete, &ids(&db).await).await.unwrap();
        assert!((1..100).contains(&batch.tried), "{}", batch.tried);
        assert_eq!(batch.deleted, batch.tried as u64);
    }

    #[tokio::test]
    async fn deletes_everything_expired_and_nothing_else() {
        let db = db().await;
        let stop = CancellationToken::new();
        // More than a page, so finding rows takes several rounds.
        add_jobs(&db, PAGE + 1_500, "done", 8 * DAY).await;
        add_jobs(&db, 30, "done", 6 * DAY).await;
        add_jobs(&db, 20, "dead", 8 * DAY).await;
        add_jobs(&db, 10, "queued", 8 * DAY).await;
        add_sessions(&db, 2_500, &ago(DAY)).await;
        add_sessions(&db, 40, "'2999-01-01T00:00:00.000+00:00'").await;
        for (table, columns, values) in [
            (
                "northstack_org_invites",
                "token_hash, org_id, email, role, expires_at",
                "randomblob(32), x'02', 'a@example.com', 'member'",
            ),
            (
                "northstack_verifications",
                "token_hash, kind, expires_at",
                "randomblob(32), 'oauth_state'",
            ),
        ] {
            exec(
                &db,
                "INSERT OR IGNORE INTO northstack_orgs (id, name, slug) VALUES (x'02', 'o', 'o')"
                    .into(),
            )
            .await;
            for (n, at) in [
                (1_200, ago(DAY)),
                (7, "'2999-01-01T00:00:00.000+00:00'".into()),
            ] {
                let rows = rows(n);
                exec(
                    &db,
                    format!("{rows} INSERT INTO {table} ({columns}) SELECT {values}, {at} FROM s"),
                )
                .await;
            }
        }
        for (n, age) in [(1_300, 8 * DAY), (5, DAY)] {
            let (rows, at) = (rows(n), ago(age));
            exec(
                &db,
                format!(
                    "{rows} INSERT INTO northstack_emails (recipient, sender, subject, text_body, created_at)
                     SELECT 'a@example.com', 'b@example.com', 's', 't', {at} FROM s"
                ),
            )
            .await;
        }

        crate::jobs::cleanup(&db, WEEK, &stop).await;

        let left: Vec<(String, i64)> = sqlx::query_as(
            "SELECT status, count(*) FROM northstack_jobs GROUP BY status ORDER BY status",
        )
        .fetch_all(&*db)
        .await
        .unwrap();
        let left: Vec<(&str, i64)> = left.iter().map(|(s, n)| (s.as_str(), *n)).collect();
        assert_eq!(left, [("dead", 20), ("done", 30), ("queued", 10)]);
        assert_eq!(count(&db, "northstack_sessions").await, 40);
        assert_eq!(count(&db, "northstack_org_invites").await, 7);
        assert_eq!(count(&db, "northstack_verifications").await, 7);
        assert_eq!(count(&db, "northstack_emails").await, 5);
    }

    /// Nothing to delete is the normal case: it must not need the write lock.
    #[tokio::test]
    async fn nothing_to_delete_takes_no_lock() {
        let db = db().await;
        add_jobs(&db, 10, "done", DAY).await;
        let writer = crate::db::begin(&db).await.unwrap();
        let stop = CancellationToken::new();
        let filter = format!("status = 'done' AND finished_at < {}", ago(WEEK));
        // Waiting for the lock would end in "database is locked".
        let deleted = delete_in_batches(&db, "northstack_jobs", &filter, &stop).await;
        assert_eq!(deleted.unwrap(), 0);
        drop(writer);
    }

    #[tokio::test]
    async fn other_writes_get_through_between_batches() {
        const JOBS: usize = 20_000;
        let db = db().await;
        add_jobs(&db, JOBS, "done", 8 * DAY).await;
        exec(
            &db,
            "CREATE TABLE writes (jobs_left INTEGER NOT NULL)".into(),
        )
        .await;

        let stop = CancellationToken::new();
        let write = async {
            loop {
                sqlx::query("INSERT INTO writes SELECT count(*) FROM northstack_jobs")
                    .execute(&*db)
                    .await
                    .expect("a write during cleanup");
                tokio::time::sleep(Duration::from_millis(1)).await;
            }
        };
        tokio::select! {
            deleted = delete_in_batches(&db, "northstack_jobs", "status = 'done'", &stop) => {
                assert_eq!(deleted.unwrap(), JOBS as u64);
            }
            () = write => unreachable!(),
        }

        assert_eq!(count(&db, "northstack_jobs").await, 0);
        let during: i64 =
            sqlx::query_scalar("SELECT count(*) FROM writes WHERE jobs_left BETWEEN 1 AND $1")
                .bind(JOBS as i64 - 1)
                .fetch_one(&*db)
                .await
                .unwrap();
        assert!(during > 0, "no write got in during the cleanup");
    }

    #[tokio::test]
    async fn stops_after_the_current_batch_on_shutdown() {
        const JOBS: usize = 3 * MAX_BATCH;
        let db = db().await;
        add_jobs(&db, JOBS, "done", 8 * DAY).await;
        // Shut down while the first batch is deleting, i.e. on its first row.
        let stop = CancellationToken::new();
        let on_delete = stop.clone();
        let pool = SqlitePoolOptions::new()
            .max_connections(1)
            .after_connect(move |conn, _| {
                let stop = on_delete.clone();
                Box::pin(async move {
                    let mut conn = conn.lock_handle().await?;
                    conn.set_update_hook(move |change| {
                        if change.operation == SqliteOperation::Delete {
                            stop.cancel();
                        }
                    });
                    Ok(())
                })
            })
            .connect_with((*db.connect_options()).clone())
            .await
            .unwrap();
        let deleted = delete_in_batches(&pool, "northstack_jobs", "status = 'done'", &stop).await;
        let deleted = deleted.unwrap() as usize;
        assert!((1..=MAX_BATCH).contains(&deleted), "deleted {deleted}");
        assert_eq!(count(&db, "northstack_jobs").await as usize, JOBS - deleted);

        // Cancelled before it starts: nothing at all.
        let more = delete_in_batches(&pool, "northstack_jobs", "status = 'done'", &stop).await;
        assert_eq!(more.unwrap(), 0);
        pool.close().await;
    }

    #[tokio::test]
    async fn plans_use_an_index() {
        let db = db().await;
        // Statistics from when the tables were nearly empty must not turn the
        // searches into scans.
        add_jobs(&db, 1, "done", DAY).await;
        add_sessions(&db, 1, &ago(DAY)).await;
        for analyzed in [false, true] {
            if analyzed {
                exec(&db, "ANALYZE".into()).await;
            }
            let expired = format!("expires_at <= {}", crate::db::NOW);
            let finished = format!("status = 'done' AND finished_at < {}", ago(WEEK));
            let old = format!("created_at < {}", ago(WEEK));
            for (table, filter, index) in [
                (
                    "northstack_sessions",
                    expired.as_str(),
                    "northstack_sessions_expires",
                ),
                (
                    "northstack_org_invites",
                    &expired,
                    "northstack_org_invites_expires",
                ),
                (
                    "northstack_verifications",
                    &expired,
                    "northstack_verifications_expires",
                ),
                ("northstack_emails", &old, "northstack_emails_created"),
                ("northstack_jobs", &finished, "northstack_jobs_finished"),
                (
                    "northstack_jobs",
                    "status = 'done'",
                    "northstack_jobs_finished",
                ),
            ] {
                let find = plan(&db, find_sql(table, filter)).await;
                assert!(
                    find.contains(&format!("USING COVERING INDEX {index}")),
                    "{find}"
                );
                let delete = plan(&db, delete_sql(table, filter, 1)).await;
                let by_rowid = format!("SEARCH {table} USING INTEGER PRIMARY KEY (rowid=?)");
                assert!(delete.contains(&by_rowid), "{delete}");
            }
        }
    }
}
