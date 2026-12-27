//! Durable background jobs stored in the database.
//!
//! - Jobs are typed Rust structs implementing [`Job`]; the kind string is a
//!   constant on the type, so a job can't be enqueued under a misspelled name.
//! - [`enqueue`] takes any executor, so a job can be enqueued inside the same
//!   transaction as the business write: both commit or neither does.
//! - Workers claim jobs with one atomic `UPDATE ... RETURNING`. SQLite runs one
//!   write at a time, so a job is never claimed twice, even by several worker
//!   loops or by two processes sharing the file during a deploy.
//! - Each claim takes a lease (`Job::TIMEOUT`). If the process crashes, the
//!   lease expires and a worker retries the job after the restart.
//! - Failures retry with exponential backoff up to `Job::MAX_ATTEMPTS`, then
//!   the job is marked `dead` and kept for inspection.
//! - Enqueue wakes this process's idle workers right away. A short poll is the
//!   fallback (a job enqueued in a transaction is visible only after commit,
//!   and another process may have enqueued it).

use std::collections::HashMap;
use std::future::Future;
use std::pin::Pin;
use std::sync::{Arc, LazyLock};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::{SqliteExecutor, SqlitePool};
use tokio::sync::{Semaphore, watch};
use tokio_util::sync::CancellationToken;

use crate::cleanup::{ago, delete_in_batches};

/// A background job. Implement this on a serializable struct.
///
/// ```ignore
/// #[derive(Serialize, Deserialize)]
/// pub struct SendWelcomeEmail { pub user_id: Uuid }
///
/// impl northstack::Job for SendWelcomeEmail {
///     const KIND: &'static str = "users.send_welcome_email";
/// }
/// ```
pub trait Job: Serialize + DeserializeOwned + Send + Sync + 'static {
    /// Stable identifier stored in the database. Never change it once jobs exist.
    const KIND: &'static str;
    /// Total attempts before the job is marked `dead`.
    const MAX_ATTEMPTS: i32 = 5;
    /// Maximum run time per attempt. Also the lease: if a worker dies, the job
    /// becomes claimable again after this long.
    const TIMEOUT: Duration = Duration::from_secs(300);
}

/// Options for [`enqueue_with`].
#[derive(Debug, Clone, Default)]
pub struct EnqueueOptions {
    /// Run no earlier than this time. Defaults to now.
    pub run_at: Option<DateTime<Utc>>,
    /// Idempotency key. A second enqueue with the same key is ignored.
    pub run_key: Option<String>,
}

/// Enqueue a job to run as soon as possible. Returns the job id.
pub async fn enqueue<'e, J: Job>(db: impl SqliteExecutor<'e>, job: &J) -> sqlx::Result<i64> {
    let id = enqueue_with(db, job, EnqueueOptions::default()).await?;
    Ok(id.expect("enqueue without run_key always inserts"))
}

/// Enqueue with options. Returns `None` if a job with the same `run_key`
/// already exists.
pub async fn enqueue_with<'e, J: Job>(
    db: impl SqliteExecutor<'e>,
    job: &J,
    opts: EnqueueOptions,
) -> sqlx::Result<Option<i64>> {
    let payload = serde_json::to_value(job).map_err(|e| sqlx::Error::Encode(Box::new(e)))?;
    enqueue_raw(db, J::KIND, payload, J::MAX_ATTEMPTS, J::TIMEOUT, opts).await
}

pub(crate) async fn enqueue_raw<'e>(
    db: impl SqliteExecutor<'e>,
    kind: &str,
    payload: serde_json::Value,
    max_attempts: i32,
    timeout: Duration,
    opts: EnqueueOptions,
) -> sqlx::Result<Option<i64>> {
    let due = opts.run_at.is_none_or(|at| at <= Utc::now());
    let row: Option<(i64,)> = sqlx::query_as(
        r#"
        INSERT INTO northstack_jobs (kind, payload, run_at, run_key, max_attempts, timeout_secs)
        VALUES ($1, $2, COALESCE($3, strftime('%Y-%m-%dT%H:%M:%f+00:00')), $4, $5, $6)
        ON CONFLICT (run_key) WHERE run_key IS NOT NULL DO NOTHING
        RETURNING id
        "#,
    )
    .bind(kind)
    .bind(payload.to_string())
    .bind(opts.run_at)
    .bind(opts.run_key)
    .bind(max_attempts.max(1))
    .bind(timeout.as_secs().clamp(1, i32::MAX as u64) as i32)
    .fetch_optional(db)
    .await?;
    // A job for later has nothing to start now; the poll finds it.
    if due && row.is_some() {
        wake_workers();
    }
    Ok(row.map(|r| r.0))
}

/// Changes when a job is enqueued. Every worker loop in this process has a
/// receiver (there can be several, e.g. one per pool), so each sees a wake-up
/// once, also if it was busy at the time.
static WAKE: LazyLock<watch::Sender<()>> = LazyLock::new(|| watch::Sender::new(()));

/// Wake every idle worker loop in this process. A busy one looks for jobs again
/// as soon as it is done.
pub(crate) fn wake_workers() {
    WAKE.send_replace(());
}

/// Look again this many ms after a wake-up, each counted from the last look:
/// the job may be in a transaction that hasn't committed yet.
const RECHECK: &[u64] = &[1, 4, 20, 100, 400];

/// Decides when an idle worker loop looks for jobs again.
struct Idle {
    wake: watch::Receiver<()>,
    /// What is left of [`RECHECK`] since the last wake-up.
    recheck: &'static [u64],
}

impl Idle {
    fn new(wake: watch::Receiver<()>) -> Self {
        Self { wake, recheck: &[] }
    }

    /// Wait for a wake-up or the next recheck or, after the last one, `poll`.
    async fn wait(&mut self, poll: Duration) {
        let Some((&pause, rest)) = self.recheck.split_first() else {
            tokio::select! {
                _ = self.wake.changed() => self.recheck = RECHECK,
                _ = tokio::time::sleep(poll) => {}
            }
            return;
        };
        tokio::select! {
            // Another job, and another transaction to wait for: start over. The
            // first pause is taken here, so that a transaction that enqueues
            // thousands of jobs doesn't make the worker look for each.
            _ = self.wake.changed() => {
                self.recheck = &RECHECK[1..];
                tokio::time::sleep(Duration::from_millis(RECHECK[0])).await;
            }
            _ = tokio::time::sleep(Duration::from_millis(pause)) => self.recheck = rest,
        }
    }
}

type BoxFuture<T> = Pin<Box<dyn Future<Output = T> + Send>>;
type Handler<S> =
    Arc<dyn Fn(SqlitePool, S, serde_json::Value) -> BoxFuture<anyhow::Result<()>> + Send + Sync>;

/// Registry of job handlers. Build one per feature and [`Jobs::merge`] them.
#[derive(Clone)]
pub struct Jobs<S> {
    handlers: HashMap<&'static str, Handler<S>>,
}

impl<S> Default for Jobs<S> {
    fn default() -> Self {
        Self {
            handlers: HashMap::new(),
        }
    }
}

impl<S: Clone + Send + Sync + 'static> Jobs<S> {
    pub fn new() -> Self {
        Self::default()
    }

    /// Register the handler for job type `J`. Handlers must be idempotent:
    /// a job can run more than once if a worker crashes mid-way.
    pub fn register<J, F, Fut>(mut self, handler: F) -> Self
    where
        J: Job,
        F: Fn(S, J) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let h: Handler<S> = Arc::new(move |_pool, state, payload| {
            let handler = handler.clone();
            Box::pin(async move {
                let job: J = serde_json::from_value(payload)
                    .map_err(|e| anyhow::anyhow!("invalid payload for {}: {e}", J::KIND))?;
                handler(state, job).await
            })
        });
        let previous = self.handlers.insert(J::KIND, h);
        assert!(
            previous.is_none(),
            "job kind {:?} registered twice",
            J::KIND
        );
        self
    }

    pub(crate) fn register_with_pool<J, F, Fut>(mut self, handler: F) -> Self
    where
        J: Job,
        F: Fn(SqlitePool, S, J) -> Fut + Clone + Send + Sync + 'static,
        Fut: Future<Output = anyhow::Result<()>> + Send + 'static,
    {
        let h: Handler<S> = Arc::new(move |pool, state, payload| {
            let handler = handler.clone();
            Box::pin(async move {
                let job: J = serde_json::from_value(payload)
                    .map_err(|e| anyhow::anyhow!("invalid payload for {}: {e}", J::KIND))?;
                handler(pool, state, job).await
            })
        });
        self.handlers.insert(J::KIND, h);
        self
    }

    pub fn merge(mut self, other: Jobs<S>) -> Self {
        for (kind, h) in other.handlers {
            let previous = self.handlers.insert(kind, h);
            assert!(previous.is_none(), "job kind {kind:?} registered twice");
        }
        self
    }

    pub fn kinds(&self) -> Vec<&'static str> {
        let mut k: Vec<_> = self.handlers.keys().copied().collect();
        k.sort();
        k
    }

    /// Run all jobs that are ready now, one at a time, until none are left.
    /// Returns how many attempts were made. Intended for tests.
    pub async fn run_pending(&self, pool: &SqlitePool, state: S) -> anyhow::Result<usize> {
        let mut ran = 0;
        loop {
            let claimed = claim(pool, 1, true).await?;
            let Some(job) = claimed.into_iter().next() else {
                return Ok(ran);
            };
            ran += 1;
            self.execute(pool, state.clone(), job).await;
        }
    }

    async fn execute(&self, pool: &SqlitePool, state: S, job: ClaimedJob) {
        let outcome: anyhow::Result<()> = if job.attempts > job.max_attempts {
            Err(anyhow::anyhow!(
                "lease expired after final attempt (worker crashed or timed out)"
            ))
        } else if let Some(handler) = self.handlers.get(job.kind.as_str()).cloned() {
            let timeout = Duration::from_secs(job.timeout_secs.max(1) as u64);
            let span =
                tracing::info_span!("job", id = job.id, kind = %job.kind, attempt = job.attempts);
            // Run in its own task so a panic is contained and reported.
            let payload = match serde_json::from_str(&job.payload) {
                Ok(p) => p,
                Err(e) => {
                    let msg = format!("payload is not valid JSON: {e}");
                    if let Err(e) = mark_dead(pool, job.id, job.attempts, &msg).await {
                        tracing::error!(error = %e, job_id = job.id, "failed to mark job dead");
                    }
                    tracing::error!(job_id = job.id, kind = %job.kind, "{msg}");
                    return;
                }
            };
            let mut task = tokio::spawn(tracing::Instrument::instrument(
                handler(pool.clone(), state, payload),
                span,
            ));
            match tokio::time::timeout(timeout, &mut task).await {
                Ok(Ok(result)) => result,
                Ok(Err(join)) if join.is_panic() => Err(anyhow::anyhow!("job panicked")),
                Ok(Err(join)) => Err(anyhow::anyhow!("job task failed: {join}")),
                Err(_) => {
                    task.abort();
                    Err(anyhow::anyhow!("timed out after {}s", timeout.as_secs()))
                }
            }
        } else {
            // Unknown kind: retrying won't help.
            let msg = format!("no handler registered for kind {:?}", job.kind);
            if let Err(e) = mark_dead(pool, job.id, job.attempts, &msg).await {
                tracing::error!(error = %e, job_id = job.id, "failed to mark job dead");
            }
            tracing::error!(job_id = job.id, kind = %job.kind, "{msg}");
            return;
        };

        let result = match outcome {
            Ok(()) => {
                tracing::info!(job_id = job.id, kind = %job.kind, "job done");
                mark_done(pool, job.id, job.attempts).await
            }
            Err(err) => {
                let msg = format!("{err:#}");
                if job.attempts >= job.max_attempts {
                    tracing::error!(job_id = job.id, kind = %job.kind, error = %msg, "job dead");
                    mark_dead(pool, job.id, job.attempts, &msg).await
                } else {
                    let delay = backoff(job.attempts);
                    tracing::warn!(job_id = job.id, kind = %job.kind, error = %msg, retry_in_s = delay.as_secs(), "job failed; will retry");
                    mark_retry(pool, job.id, job.attempts, &msg, delay).await
                }
            }
        };
        if let Err(e) = result {
            tracing::error!(error = %e, job_id = job.id, "failed to record job result");
        }
    }
}

/// Exponential backoff: 10s, 20s, 40s, ... capped at one hour.
pub fn backoff(attempt: i32) -> Duration {
    let exp = attempt.clamp(1, 20) as u32 - 1;
    Duration::from_secs((10u64 << exp).min(3600))
}

#[derive(Debug, sqlx::FromRow)]
struct ClaimedJob {
    id: i64,
    kind: String,
    payload: String,
    attempts: i32,
    max_attempts: i32,
    timeout_secs: i32,
}

/// Is any job ready? Two lookups, each in its own index, so it is cheap at any
/// backlog. As one `OR`, SQLite reads the whole table instead when its
/// statistics date from a backlog, also for every idle poll after it.
const READY: &str = r#"
    SELECT EXISTS (
        SELECT 1 FROM northstack_jobs
        WHERE status = 'queued' AND run_at <= strftime('%Y-%m-%dT%H:%M:%f+00:00')
    ) OR EXISTS (
        SELECT 1 FROM northstack_jobs
        WHERE status = 'running' AND locked_until < strftime('%Y-%m-%dT%H:%M:%f+00:00')
    )
"#;

/// Claim up to `$1` ready jobs, first due first (`run_at`, `id`).
///
/// This holds the write lock, so its cost must not grow with the backlog.
/// "Queued and due" and "lease expired" each read at most `$1` rows, already in
/// order, from their own index; only those are sorted together. As one `OR`,
/// SQLite would read and sort every ready job to claim a few.
///
/// Expired leases are looked up oldest lease first (what their index is ordered
/// by), then compete with queued jobs on `run_at`. New work is due later than
/// what is already waiting, so neither side starves the other.
const CLAIM: &str = r#"
    UPDATE northstack_jobs
    SET status = 'running',
        attempts = attempts + 1,
        locked_until = strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', '+' || (timeout_secs + 30) || ' seconds'),
        updated_at = strftime('%Y-%m-%dT%H:%M:%f+00:00')
    WHERE id IN (
        SELECT id FROM (
            SELECT * FROM (
                SELECT id, run_at FROM northstack_jobs
                WHERE status = 'queued' AND run_at <= strftime('%Y-%m-%dT%H:%M:%f+00:00')
                ORDER BY run_at, id
                LIMIT $1
            )
            UNION ALL
            SELECT * FROM (
                SELECT id, run_at FROM northstack_jobs
                WHERE status = 'running' AND locked_until < strftime('%Y-%m-%dT%H:%M:%f+00:00')
                ORDER BY locked_until, id
                LIMIT $1
            )
        )
        ORDER BY run_at, id
        LIMIT $1
    )
    RETURNING id, kind, payload, attempts, max_attempts, timeout_secs
"#;

async fn claim(pool: &SqlitePool, limit: i64, was_idle: bool) -> sqlx::Result<Vec<ClaimedJob>> {
    // Cheap read first, so idle polling never takes the write lock.
    let ready: bool = sqlx::query_scalar(READY).fetch_one(pool).await?;
    if !ready {
        return Ok(Vec::new());
    }
    // These jobs may come from a long transaction that just committed. The
    // writes that waited for it go before a run of claims and finished jobs.
    if was_idle {
        crate::db::WAITING.let_long_waiting_go_first().await;
    }
    // One statement, so it is atomic: SQLite runs one write at a time.
    sqlx::query_as(CLAIM).bind(limit).fetch_all(pool).await
}

async fn mark_done(pool: &SqlitePool, id: i64, attempts: i32) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE northstack_jobs SET status = 'done', locked_until = NULL, last_error = NULL,
             finished_at = strftime('%Y-%m-%dT%H:%M:%f+00:00'),
             updated_at = strftime('%Y-%m-%dT%H:%M:%f+00:00')
         WHERE id = $1 AND status = 'running' AND attempts = $2",
    )
    .bind(id)
    .bind(attempts)
    .execute(pool)
    .await
    .map(|_| ())
}

async fn mark_retry(
    pool: &SqlitePool,
    id: i64,
    attempts: i32,
    error: &str,
    delay: Duration,
) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE northstack_jobs SET status = 'queued', locked_until = NULL, last_error = $3,
             run_at = strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', '+' || $4 || ' seconds'),
             updated_at = strftime('%Y-%m-%dT%H:%M:%f+00:00')
         WHERE id = $1 AND status = 'running' AND attempts = $2",
    )
    .bind(id)
    .bind(attempts)
    .bind(error)
    .bind(delay.as_secs() as i64)
    .execute(pool)
    .await
    .map(|_| ())
}

async fn mark_dead(pool: &SqlitePool, id: i64, attempts: i32, error: &str) -> sqlx::Result<()> {
    sqlx::query(
        "UPDATE northstack_jobs SET status = 'dead', locked_until = NULL, last_error = $3,
             finished_at = strftime('%Y-%m-%dT%H:%M:%f+00:00'),
             updated_at = strftime('%Y-%m-%dT%H:%M:%f+00:00')
         WHERE id = $1 AND status = 'running' AND attempts = $2",
    )
    .bind(id)
    .bind(attempts)
    .bind(error)
    .execute(pool)
    .await
    .map(|_| ())
}

/// Worker settings.
#[derive(Debug, Clone)]
pub struct WorkerConfig {
    /// Maximum jobs running at once in this process.
    pub concurrency: usize,
    /// Fallback poll interval when no wake-up arrives.
    pub poll_interval: Duration,
    /// Delete finished (`done`) jobs older than this.
    pub retention: Duration,
    /// How long to wait for running jobs on shutdown.
    pub shutdown_grace: Duration,
}

impl Default for WorkerConfig {
    fn default() -> Self {
        Self {
            concurrency: 8,
            poll_interval: Duration::from_secs(1),
            retention: Duration::from_secs(7 * 24 * 3600),
            shutdown_grace: Duration::from_secs(30),
        }
    }
}

/// Run workers until `shutdown` is cancelled, then wait for running jobs.
pub async fn run_workers<S: Clone + Send + Sync + 'static>(
    pool: SqlitePool,
    jobs: Arc<Jobs<S>>,
    state: S,
    config: WorkerConfig,
    shutdown: CancellationToken,
) {
    let concurrency = config.concurrency.max(1);
    let permits = Arc::new(Semaphore::new(concurrency));
    tokio::spawn(cleanup_loop(
        pool.clone(),
        config.retention,
        shutdown.clone(),
    ));
    tracing::info!(concurrency, kinds = ?jobs.kinds(), "workers started");

    let mut idle = Idle::new(WAKE.subscribe());
    let mut was_idle = true;
    loop {
        // Wait for at least one free slot.
        let first = tokio::select! {
            p = permits.clone().acquire_owned() => p.expect("semaphore never closed"),
            _ = shutdown.cancelled() => break,
        };
        let mut held = vec![first];
        while let Ok(p) = permits.clone().try_acquire_owned() {
            held.push(p);
        }

        match claim(&pool, held.len() as i64, was_idle).await {
            Ok(claimed) if !claimed.is_empty() => {
                was_idle = false;
                for job in claimed {
                    let permit = held.pop().expect("claimed at most held permits");
                    let (jobs, pool, state) = (jobs.clone(), pool.clone(), state.clone());
                    tokio::spawn(async move {
                        jobs.execute(&pool, state, job).await;
                        drop(permit);
                    });
                }
                drop(held);
                // There may be more ready work; loop immediately.
                continue;
            }
            Ok(_) => {}
            Err(e) => tracing::error!(error = %e, "failed to claim jobs"),
        }
        drop(held);
        was_idle = true;

        tokio::select! {
            _ = idle.wait(config.poll_interval) => {}
            _ = shutdown.cancelled() => break,
        }
    }

    tracing::info!("workers stopping; waiting for running jobs");
    let all = permits.acquire_many(concurrency as u32);
    if tokio::time::timeout(config.shutdown_grace, all)
        .await
        .is_err()
    {
        tracing::warn!(
            "shutdown grace period elapsed with jobs still running; their leases will expire and they will be retried"
        );
    }
}

async fn cleanup_loop(pool: SqlitePool, retention: Duration, shutdown: CancellationToken) {
    let mut tick = tokio::time::interval(Duration::from_secs(3600));
    loop {
        tokio::select! {
            _ = tick.tick() => cleanup(&pool, retention, &shutdown).await,
            _ = shutdown.cancelled() => return,
        }
    }
}

/// Delete everything that is expired or past `retention`. The token is passed
/// on (not selected on) so a batch in progress commits before we stop.
pub(crate) async fn cleanup(pool: &SqlitePool, retention: Duration, shutdown: &CancellationToken) {
    let finished = format!("status = 'done' AND finished_at < {}", ago(retention));
    match delete_in_batches(pool, "northstack_jobs", &finished, shutdown).await {
        Ok(n) if n > 0 => tracing::info!(deleted = n, "cleaned up finished jobs"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "job cleanup failed"),
    }
    match crate::auth::cleanup_expired(pool, shutdown).await {
        Ok(n) if n > 0 => tracing::info!(deleted = n, "cleaned up expired sessions"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "session cleanup failed"),
    }
    match crate::mail::cleanup_old(pool, retention, shutdown).await {
        Ok(n) if n > 0 => tracing::info!(deleted = n, "cleaned up old captured emails"),
        Ok(_) => {}
        Err(e) => tracing::warn!(error = %e, "email cleanup failed"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testing::{TestDb, db};
    use sqlx::migrate::Migrator;

    #[test]
    fn backoff_grows_and_caps() {
        assert_eq!(backoff(1), Duration::from_secs(10));
        assert_eq!(backoff(2), Duration::from_secs(20));
        assert_eq!(backoff(3), Duration::from_secs(40));
        assert_eq!(backoff(50), Duration::from_secs(3600));
    }

    /// How many ms of paused time pass before each of the next looks for jobs.
    async fn pauses<const N: usize>(idle: &mut Idle) -> [u128; N] {
        let mut pauses = [0; N];
        for pause in &mut pauses {
            let start = tokio::time::Instant::now();
            idle.wait(Duration::from_secs(1)).await;
            *pause = start.elapsed().as_millis();
        }
        pauses
    }

    /// One wake-up is enough for a job that commits up to half a second later,
    /// and each loop gets it once.
    #[tokio::test(start_paused = true)]
    async fn every_loop_rechecks_after_a_wake_up_and_then_polls() {
        let wake = watch::Sender::new(());
        let mut loops = [0; 2].map(|_| Idle::new(wake.subscribe()));
        wake.send_replace(());
        for idle in &mut loops {
            assert_eq!(pauses(idle).await, [0, 1, 4, 20, 100, 400, 1000, 1000]);
        }
    }

    /// Whichever pause it arrives in, a wake-up ends it and starts the
    /// rechecks over: its job may commit late too.
    #[tokio::test(start_paused = true)]
    async fn a_wake_up_during_a_recheck_is_not_lost() {
        for done in 0..RECHECK.len() {
            let wake = watch::Sender::new(());
            let mut idle = Idle::new(wake.subscribe());
            wake.send_replace(());
            for _ in 0..1 + done {
                pauses::<1>(&mut idle).await;
            }
            let (pauses, ()) = tokio::join!(pauses(&mut idle), async {
                wake.send_replace(()); // polled second, so in the pause now
            });
            assert_eq!(pauses, [1, 4, 20, 100, 400, 1000], "after {done} rechecks");
        }
    }

    /// A transaction that enqueues without a break: a look every millisecond.
    #[tokio::test(start_paused = true)]
    async fn constant_wake_ups_neither_starve_nor_flood_a_loop() {
        let wake = watch::Sender::new(());
        let mut idle = Idle::new(wake.subscribe());
        wake.send_replace(());
        assert_eq!(pauses(&mut idle).await, [0]);
        for _ in 0..100 {
            for _ in 0..50 {
                wake.send_replace(());
            }
            assert_eq!(pauses(&mut idle).await, [1]);
        }
    }

    /// Runs an ignored test in a process of its own, for what all tests in one
    /// process share: [`WAKE`] and [`crate::db::WAITING`].
    fn run_alone(test: &str) {
        let out = std::process::Command::new(std::env::current_exe().unwrap())
            .args(["--exact", &format!("jobs::tests::{test}"), "--ignored"])
            .output()
            .unwrap();
        let text = String::from_utf8_lossy(&out.stdout);
        assert!(out.status.success(), "{text}");
        assert!(text.contains("1 passed"), "{text}");
    }

    #[test]
    fn only_a_job_that_is_due_wakes_the_workers() {
        run_alone("wake_ups_process");
    }

    #[test]
    fn only_an_idle_worker_lets_long_waiting_writes_go_first() {
        run_alone("writes_first_process");
    }

    #[tokio::test]
    #[ignore = "not a test by itself: only_an_idle_worker_lets_long_waiting_writes_go_first starts it"]
    async fn writes_first_process() {
        use crate::db::{WAITING, Waiting};
        let db = setup().await;
        for (id, was_idle) in [(1, true), (2, false)] {
            add(&db, id, 1, None).await;
            let mut write = Some(WAITING.start());
            tokio::time::sleep(Waiting::LONG).await;
            // Look after every step of the claim whether it waits for the
            // write, and let the write go once it does.
            let mut claim = std::pin::pin!(claim(&db, 1, was_idle));
            let mut waited = false;
            let claimed = std::future::poll_fn(|cx| {
                let step = claim.as_mut().poll(cx);
                if step.is_pending() && WAITING.holds_someone_up() {
                    waited = true;
                    write = None;
                }
                step
            })
            .await
            .unwrap();
            assert_eq!(claimed.len(), 1);
            assert_eq!(waited, was_idle);
        }
    }

    #[tokio::test]
    #[ignore = "not a test by itself: only_a_job_that_is_due_wakes_the_workers starts it"]
    async fn wake_ups_process() {
        #[derive(Serialize, serde::Deserialize)]
        struct Noop;
        impl Job for Noop {
            const KIND: &'static str = "test.noop";
        }
        let db = setup().await;
        let mut wake = WAKE.subscribe();
        let hour = chrono::Duration::hours(1);
        for (run_at, wakes) in [
            (Some(Utc::now() + hour), false),
            (Some(Utc::now() - hour), true),
            (None, true),
        ] {
            let opts = EnqueueOptions {
                run_at,
                run_key: None,
            };
            enqueue_with(&*db, &Noop, opts).await.unwrap();
            assert_eq!(wake.has_changed().unwrap(), wakes, "{run_at:?}");
            wake.mark_unchanged();
        }
    }

    async fn setup() -> TestDb {
        db(&Migrator::DEFAULT).await
    }

    /// A job that became due `due` seconds ago. With `expired`, a worker took
    /// it and its lease ran out that many seconds ago (negative: still held).
    async fn add(pool: &SqlitePool, id: i64, due: i64, expired: Option<i64>) {
        sqlx::query(
            "INSERT INTO northstack_jobs
                 (id, kind, payload, max_attempts, timeout_secs, run_at, status, attempts, locked_until)
             VALUES ($1, 'test', '{}', 5, 60,
                 strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', (-$2) || ' seconds'),
                 iif($3 IS NULL, 'queued', 'running'), iif($3 IS NULL, 0, 1),
                 strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', (-$3) || ' seconds'))",
        )
        .bind(id)
        .bind(due)
        .bind(expired)
        .execute(pool)
        .await
        .unwrap();
    }

    /// Claim `limit` jobs; their ids, sorted (a batch starts all at once).
    async fn claim_ids(pool: &SqlitePool, limit: i64) -> Vec<i64> {
        let mut ids: Vec<i64> = claim(pool, limit, true)
            .await
            .unwrap()
            .iter()
            .map(|job| job.id)
            .collect();
        ids.sort();
        ids
    }

    async fn plan(pool: &SqlitePool, sql: &'static str) -> String {
        let rows: Vec<(i64, i64, i64, String)> =
            sqlx::query_as(sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}")))
                .fetch_all(pool)
                .await
                .unwrap();
        let steps: Vec<String> = rows.into_iter().map(|row| row.3).collect();
        steps.join("\n")
    }

    /// A claim holds the write lock, so it must read a few index entries and
    /// not the backlog, with and without planner statistics.
    #[tokio::test]
    async fn claim_never_reads_or_sorts_the_backlog() {
        let db = setup().await;
        for id in 0..200 {
            add(&db, id, 1000 - id, (id % 2 == 0).then_some(10)).await;
        }
        let url = format!("sqlite:{}", db.connect_options().get_filename().display());
        for analyzed in [false, true] {
            if analyzed {
                sqlx::query("ANALYZE").execute(&*db).await.unwrap();
            }
            // A connection reads the statistics when it opens; one that is
            // already open may still plan without them.
            let new = crate::db::connect(&url, 1).await.unwrap();
            let claim = plan(&new, CLAIM).await;
            let ready = plan(&new, READY).await;
            new.close().await;
            for index in ["northstack_jobs_ready", "northstack_jobs_expired"] {
                assert!(claim.contains(index), "{index} unused:\n{claim}");
                assert!(ready.contains(index), "{index} unused:\n{ready}");
            }
            assert!(!claim.contains("MULTI-INDEX OR"), "{claim}");
            assert!(!claim.contains("SCAN northstack_jobs"), "{claim}");
            // The one sort is the last step's, over at most two LIMITs of rows.
            assert_eq!(claim.matches("TEMP B-TREE").count(), 1, "{claim}");

            assert!(!ready.contains("SCAN northstack_jobs"), "{ready}");
            assert!(!ready.contains("TEMP B-TREE"), "{ready}");
        }
    }

    #[tokio::test]
    async fn claims_the_first_due_jobs_and_ties_by_id() {
        let db = setup().await;
        add(&db, 1, 10, None).await;
        add(&db, 2, 30, None).await;
        add(&db, 3, 20, None).await;
        add(&db, 4, -60, None).await; // not due yet
        sqlx::query(
            "INSERT INTO northstack_jobs (id, kind, payload, max_attempts, timeout_secs, run_at)
             SELECT 10 - id, kind, payload, 5, 60, run_at FROM northstack_jobs WHERE id = 1",
        )
        .execute(&*db)
        .await
        .unwrap(); // id 9, due at the same time as 1
        assert_eq!(claim_ids(&db, 1).await, [2]);
        assert_eq!(claim_ids(&db, 2).await, [1, 3]);
        assert_eq!(claim_ids(&db, 8).await, [9]);
        assert!(claim_ids(&db, 8).await.is_empty());
    }

    /// Expired leases and queued jobs share one line, ordered by `run_at`,
    /// however many of the other kind are waiting.
    #[tokio::test]
    async fn expired_leases_and_queued_jobs_do_not_starve_each_other() {
        let db = setup().await;
        for i in 0..20 {
            add(&db, 100 + i, 100, None).await;
            add(&db, 200 + i, 50, Some(5)).await;
        }
        add(&db, 1, 200, Some(1)).await; // expired last, but due first
        add(&db, 2, 75, None).await; // due before every other expired one
        add(&db, 3, 300, Some(-60)).await; // lease still held
        // 1 is due first and there is room to see it past the older leases.
        assert_eq!(claim_ids(&db, 21).await.first(), Some(&1));
        assert_eq!(claim_ids(&db, 1).await, [2]);
        assert_eq!(claim_ids(&db, 50).await, (200..220).collect::<Vec<_>>());
        assert!(claim_ids(&db, 50).await.is_empty(), "3 is still leased");
    }

    #[tokio::test]
    async fn an_expired_lease_is_claimed_once_as_a_new_attempt() {
        let db = setup().await;
        add(&db, 1, 60, Some(5)).await;
        let claimed = claim(&db, 8, true).await.unwrap();
        assert_eq!(claimed.len(), 1);
        assert_eq!((claimed[0].id, claimed[0].attempts), (1, 2));
        assert!(claim_ids(&db, 8).await.is_empty(), "the lease was renewed");
    }

    /// Two processes (separate pools on one file) claiming as fast as they can
    /// from queued jobs and expired leases: no job goes to both.
    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn concurrent_claimers_never_get_the_same_job() {
        let db = setup().await;
        const N: i64 = 400;
        for id in 0..N {
            add(&db, id, 1000 - id, (id % 2 == 0).then_some(10)).await;
        }
        let url = format!("sqlite:{}", db.connect_options().get_filename().display());
        let other = crate::db::connect(&url, 2).await.unwrap();
        let start = Arc::new(tokio::sync::Barrier::new(2));
        let mut claimers = Vec::new();
        for pool in [db.pool(), other.clone()] {
            let start = start.clone();
            claimers.push(tokio::spawn(async move {
                start.wait().await;
                let mut got = Vec::new();
                loop {
                    let ids = claim_ids(&pool, 3).await;
                    if ids.is_empty() {
                        return got;
                    }
                    got.extend(ids);
                }
            }));
        }
        let mut all = Vec::new();
        for claimer in claimers {
            all.extend(claimer.await.unwrap());
        }
        all.sort();
        assert_eq!(all, (0..N).collect::<Vec<_>>());
        other.close().await;
    }
}
