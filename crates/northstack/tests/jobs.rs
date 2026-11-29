//! Job queue and cron behavior against a real SQLite file. Each test gets a
//! fresh database from `northstack::testing::db`.

use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use northstack::testing::{TestDb, db};
use northstack::{EnqueueOptions, Job, Jobs, WorkerConfig};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use tokio_util::sync::CancellationToken;

static NO_APP_MIGRATIONS: Migrator = Migrator::DEFAULT;

async fn setup() -> TestDb {
    let db = db(&NO_APP_MIGRATIONS).await;
    sqlx::query("CREATE TABLE runs (job_id INTEGER NOT NULL)")
        .execute(&*db)
        .await
        .unwrap();
    db
}

#[derive(Clone)]
struct State {
    pool: SqlitePool,
    calls: Arc<AtomicUsize>,
}

#[derive(Serialize, Deserialize)]
struct Record {
    n: i32,
}
impl Job for Record {
    const KIND: &'static str = "test.record";
}

async fn record(state: State, job: Record) -> anyhow::Result<()> {
    state.calls.fetch_add(1, Ordering::SeqCst);
    sqlx::query("INSERT INTO runs (job_id) VALUES ($1)")
        .bind(job.n)
        .execute(&state.pool)
        .await?;
    Ok(())
}

#[derive(Serialize, Deserialize)]
struct AlwaysFails;
impl Job for AlwaysFails {
    const KIND: &'static str = "test.always_fails";
    const MAX_ATTEMPTS: i32 = 3;
}

#[derive(Serialize, Deserialize)]
struct Panics;
impl Job for Panics {
    const KIND: &'static str = "test.panics";
    const MAX_ATTEMPTS: i32 = 1;
}

#[derive(Serialize, Deserialize)]
struct Slow;
impl Job for Slow {
    const KIND: &'static str = "test.slow";
    const MAX_ATTEMPTS: i32 = 1;
    const TIMEOUT: Duration = Duration::from_secs(1);
}

fn registry() -> Jobs<State> {
    Jobs::new()
        .register(record)
        .register(|_s: State, _j: AlwaysFails| async { anyhow::bail!("nope") })
        .register(|_s: State, _j: Panics| async { panic!("boom") })
        .register(|_s: State, _j: Slow| async {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok(())
        })
}

fn state(pool: &SqlitePool) -> State {
    State {
        pool: pool.clone(),
        calls: Arc::new(AtomicUsize::new(0)),
    }
}

async fn status_of(pool: &SqlitePool, id: i64) -> (String, i32, Option<String>) {
    sqlx::query_as("SELECT status, attempts, last_error FROM northstack_jobs WHERE id = $1")
        .bind(id)
        .fetch_one(pool)
        .await
        .unwrap()
}

/// Make a job that is waiting for its backoff ready right away.
async fn skip_backoff(pool: &SqlitePool) {
    sqlx::query(
        "UPDATE northstack_jobs SET run_at = strftime('%Y-%m-%dT%H:%M:%f+00:00') WHERE status = 'queued'",
    )
        .execute(pool)
        .await
        .unwrap();
}

#[tokio::test]
async fn runs_a_job_once() {
    let db = setup().await;
    let pool = db.pool();
    let id = northstack::enqueue(&pool, &Record { n: 1 }).await.unwrap();
    let s = state(&pool);
    assert_eq!(registry().run_pending(&pool, s.clone()).await.unwrap(), 1);
    assert_eq!(s.calls.load(Ordering::SeqCst), 1);
    assert_eq!(status_of(&pool, id).await.0, "done");
    // Nothing left.
    assert_eq!(registry().run_pending(&pool, s).await.unwrap(), 0);
}

#[tokio::test]
async fn enqueue_is_transactional() {
    let db = setup().await;
    let pool = db.pool();
    let mut tx = northstack::db::begin(&pool).await.unwrap();
    northstack::enqueue(&mut *tx, &Record { n: 1 })
        .await
        .unwrap();
    tx.rollback().await.unwrap();
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM northstack_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 0, "rolled-back enqueue must not leave a job");
}

#[tokio::test]
async fn run_key_deduplicates() {
    let db = setup().await;
    let pool = db.pool();
    let opts = || EnqueueOptions {
        run_key: Some("once".into()),
        ..Default::default()
    };
    assert!(
        northstack::enqueue_with(&pool, &Record { n: 1 }, opts())
            .await
            .unwrap()
            .is_some()
    );
    assert!(
        northstack::enqueue_with(&pool, &Record { n: 2 }, opts())
            .await
            .unwrap()
            .is_none()
    );
}

#[tokio::test]
async fn scheduled_jobs_wait() {
    let db = setup().await;
    let pool = db.pool();
    let later = chrono::Utc::now() + chrono::Duration::hours(1);
    northstack::enqueue_with(
        &pool,
        &Record { n: 1 },
        EnqueueOptions {
            run_at: Some(later),
            ..Default::default()
        },
    )
    .await
    .unwrap();
    assert_eq!(
        registry().run_pending(&pool, state(&pool)).await.unwrap(),
        0
    );
}

#[tokio::test]
async fn failures_retry_with_backoff_then_die() {
    let db = setup().await;
    let pool = db.pool();
    let id = northstack::enqueue(&pool, &AlwaysFails).await.unwrap();
    let jobs = registry();

    jobs.run_pending(&pool, state(&pool)).await.unwrap();
    let (status, attempts, err) = status_of(&pool, id).await;
    assert_eq!((status.as_str(), attempts), ("queued", 1));
    assert_eq!(err.as_deref(), Some("nope"));
    // Backoff: not ready yet.
    assert_eq!(jobs.run_pending(&pool, state(&pool)).await.unwrap(), 0);

    skip_backoff(&pool).await;
    jobs.run_pending(&pool, state(&pool)).await.unwrap();
    skip_backoff(&pool).await;
    jobs.run_pending(&pool, state(&pool)).await.unwrap();
    let (status, attempts, _) = status_of(&pool, id).await;
    assert_eq!((status.as_str(), attempts), ("dead", 3));
}

#[tokio::test]
async fn panics_are_contained() {
    let db = setup().await;
    let pool = db.pool();
    let id = northstack::enqueue(&pool, &Panics).await.unwrap();
    registry().run_pending(&pool, state(&pool)).await.unwrap();
    let (status, _, err) = status_of(&pool, id).await;
    assert_eq!(status, "dead");
    assert_eq!(err.as_deref(), Some("job panicked"));
}

#[tokio::test]
async fn timeouts_are_enforced() {
    let db = setup().await;
    let pool = db.pool();
    let id = northstack::enqueue(&pool, &Slow).await.unwrap();
    let started = std::time::Instant::now();
    registry().run_pending(&pool, state(&pool)).await.unwrap();
    assert!(started.elapsed() < Duration::from_secs(5));
    let (status, _, err) = status_of(&pool, id).await;
    assert_eq!(status, "dead");
    assert!(err.unwrap().contains("timed out"));
}

#[tokio::test]
async fn unknown_kinds_are_marked_dead() {
    let db = setup().await;
    let pool = db.pool();
    let id: i64 = sqlx::query_scalar(
        "INSERT INTO northstack_jobs (kind, payload, max_attempts, timeout_secs) VALUES ('nobody.handles', '{}', 5, 60) RETURNING id",
    )
    .fetch_one(&pool)
    .await
    .unwrap();
    registry().run_pending(&pool, state(&pool)).await.unwrap();
    assert_eq!(status_of(&pool, id).await.0, "dead");
}

#[tokio::test]
async fn expired_leases_are_retried() {
    let db = setup().await;
    let pool = db.pool();
    let id = northstack::enqueue(&pool, &Record { n: 7 }).await.unwrap();
    // Simulate a worker that claimed the job and then crashed.
    sqlx::query(
        "UPDATE northstack_jobs SET status = 'running', attempts = 1,
             locked_until = strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', '-1 seconds') WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    let s = state(&pool);
    assert_eq!(registry().run_pending(&pool, s.clone()).await.unwrap(), 1);
    let (status, attempts, _) = status_of(&pool, id).await;
    assert_eq!((status.as_str(), attempts), ("done", 2));
}

/// Several worker loops (as during a deploy, when two processes share the
/// file) with many concurrent workers each: every job runs exactly once.
#[tokio::test]
async fn replicas_never_double_process() {
    let db = setup().await;
    let pool = db.pool();
    const N: i32 = 300;
    for n in 0..N {
        northstack::enqueue(&pool, &Record { n }).await.unwrap();
    }
    let s = state(&pool);
    let jobs = Arc::new(registry());
    let shutdown = CancellationToken::new();
    let mut replicas = Vec::new();
    for _ in 0..4 {
        let cfg = WorkerConfig {
            concurrency: 8,
            poll_interval: Duration::from_millis(50),
            ..Default::default()
        };
        replicas.push(tokio::spawn(northstack::jobs::run_workers(
            pool.clone(),
            jobs.clone(),
            s.clone(),
            cfg,
            shutdown.clone(),
        )));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let done: i64 =
            sqlx::query_scalar("SELECT count(*) FROM northstack_jobs WHERE status = 'done'")
                .fetch_one(&pool)
                .await
                .unwrap();
        if done == N as i64 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "only {done}/{N} jobs finished"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    shutdown.cancel();
    for r in replicas {
        r.await.unwrap();
    }
    let (runs, distinct): (i64, i64) =
        sqlx::query_as("SELECT count(*), count(DISTINCT job_id) FROM runs")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((runs, distinct), (N as i64, N as i64));
    assert_eq!(s.calls.load(Ordering::SeqCst), N as usize);
}

/// With a long poll interval, enqueue must wake an idle worker right away.
#[tokio::test]
async fn notify_wakes_idle_workers() {
    let db = setup().await;
    let pool = db.pool();
    let s = state(&pool);
    let shutdown = CancellationToken::new();
    let cfg = WorkerConfig {
        concurrency: 2,
        poll_interval: Duration::from_secs(60),
        ..Default::default()
    };
    let worker = tokio::spawn(northstack::jobs::run_workers(
        pool.clone(),
        Arc::new(registry()),
        s.clone(),
        cfg,
        shutdown.clone(),
    ));
    // Let the worker go idle.
    tokio::time::sleep(Duration::from_millis(500)).await;

    let started = std::time::Instant::now();
    let id = northstack::enqueue(&pool, &Record { n: 1 }).await.unwrap();
    loop {
        if status_of(&pool, id).await.0 == "done" {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "worker was not woken by enqueue"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    shutdown.cancel();
    worker.await.unwrap();
}

/// The wake-up is process-wide: with idle worker loops on other databases
/// waiting too (started before and after this one), enqueue still wakes the
/// loop that can run the job.
#[tokio::test]
async fn enqueue_wakes_the_right_worker_among_several() {
    let cfg = || WorkerConfig {
        concurrency: 1,
        poll_interval: Duration::from_secs(60),
        ..Default::default()
    };
    let shutdown = CancellationToken::new();
    let mut dbs = Vec::new();
    let mut workers = Vec::new();
    for _ in 0..3 {
        let db = setup().await;
        workers.push(tokio::spawn(northstack::jobs::run_workers(
            db.pool(),
            Arc::new(registry()),
            state(&db.pool()),
            cfg(),
            shutdown.clone(),
        )));
        dbs.push(db);
        // Let this loop go idle before starting the next one.
        tokio::time::sleep(Duration::from_millis(200)).await;
    }

    let pool = dbs[1].pool();
    let started = std::time::Instant::now();
    let id = northstack::enqueue(&pool, &Record { n: 1 }).await.unwrap();
    loop {
        if status_of(&pool, id).await.0 == "done" {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(5),
            "enqueue woke a worker of another database instead of this one"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    shutdown.cancel();
    for w in workers {
        w.await.unwrap();
    }
}

/// Several processes fire the same cron slot; exactly one job is enqueued.
#[tokio::test]
async fn cron_slot_enqueues_once_across_replicas() {
    let db = setup().await;
    let pool = db.pool();
    let make = || {
        northstack::Cron::new().add("test.tick", "0 * * * * *", |at| Record {
            n: at.timestamp() as i32,
        })
    };
    let at = chrono::Utc::now();
    let mut handles = Vec::new();
    for _ in 0..8 {
        let (pool, cron) = (pool.clone(), make());
        handles.push(tokio::spawn(async move {
            cron.fire(&pool, "test.tick", at).await.unwrap()
        }));
    }
    let mut inserted = 0;
    for h in handles {
        if h.await.unwrap() {
            inserted += 1;
        }
    }
    assert_eq!(inserted, 1);
    let count: i64 = sqlx::query_scalar("SELECT count(*) FROM northstack_jobs")
        .fetch_one(&pool)
        .await
        .unwrap();
    assert_eq!(count, 1);
    // The next slot is a different job.
    assert!(
        make()
            .fire(&pool, "test.tick", at + chrono::Duration::minutes(1))
            .await
            .unwrap()
    );
}

#[test]
#[should_panic(expected = "invalid cron expression")]
fn invalid_cron_panics_at_startup() {
    let _ = northstack::Cron::new().add("bad", "every day", |_| Record { n: 0 });
}

#[test]
#[should_panic(expected = "registered twice")]
fn duplicate_job_kind_panics() {
    let _ = Jobs::<State>::new().register(record).register(record);
}

/// Graceful shutdown waits for running jobs to finish.
#[tokio::test]
async fn shutdown_waits_for_running_jobs() {
    let db = setup().await;
    let pool = db.pool();

    #[derive(Serialize, Deserialize)]
    struct Sleepy;
    impl Job for Sleepy {
        const KIND: &'static str = "test.sleepy";
    }
    let jobs = Jobs::new().register(|s: State, _j: Sleepy| async move {
        tokio::time::sleep(Duration::from_millis(700)).await;
        s.calls.fetch_add(1, Ordering::SeqCst);
        Ok(())
    });
    let id = northstack::enqueue(&pool, &Sleepy).await.unwrap();
    let s = state(&pool);
    let shutdown = CancellationToken::new();
    let cfg = WorkerConfig {
        poll_interval: Duration::from_millis(20),
        ..Default::default()
    };
    let worker = tokio::spawn(northstack::jobs::run_workers(
        pool.clone(),
        Arc::new(jobs),
        s.clone(),
        cfg,
        shutdown.clone(),
    ));
    // Wait until it is running, then ask to stop.
    loop {
        if status_of(&pool, id).await.0 == "running" {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    shutdown.cancel();
    worker.await.unwrap();
    assert_eq!(s.calls.load(Ordering::SeqCst), 1);
    assert_eq!(status_of(&pool, id).await.0, "done");
}

/// A job enqueued inside a transaction is picked up promptly after commit,
/// even though the wake-up fires before the commit.
#[tokio::test]
async fn enqueue_in_transaction_runs_promptly_after_commit() {
    let db = setup().await;
    let pool = db.pool();
    let s = state(&pool);
    let shutdown = CancellationToken::new();
    let cfg = WorkerConfig {
        concurrency: 2,
        poll_interval: Duration::from_secs(60),
        ..Default::default()
    };
    let worker = tokio::spawn(northstack::jobs::run_workers(
        pool.clone(),
        Arc::new(registry()),
        s.clone(),
        cfg,
        shutdown.clone(),
    ));
    tokio::time::sleep(Duration::from_millis(200)).await;

    let mut tx = northstack::db::begin(&pool).await.unwrap();
    let id = northstack::enqueue(&mut *tx, &Record { n: 1 })
        .await
        .unwrap();
    tokio::time::sleep(Duration::from_millis(50)).await;
    tx.commit().await.unwrap();
    let started = std::time::Instant::now();
    loop {
        if status_of(&pool, id).await.0 == "done" {
            break;
        }
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "job enqueued in a transaction was not picked up after commit"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    shutdown.cancel();
    worker.await.unwrap();
}

/// Two processes sharing the database file (as during a zero-downtime
/// deploy): separate pools, each with workers. Every job runs exactly once.
#[tokio::test]
async fn two_processes_on_one_file_never_double_process() {
    let db = setup().await;
    let pool = db.pool();
    const N: i32 = 200;
    for n in 0..N {
        northstack::enqueue(&pool, &Record { n }).await.unwrap();
    }
    // A second, independent pool on the same file = another process.
    let url = format!("sqlite:{}", db.connect_options().get_filename().display());
    let other = northstack::db::connect(&url, 8).await.unwrap();

    let s = state(&pool);
    let jobs = Arc::new(registry());
    let shutdown = CancellationToken::new();
    let mut workers = Vec::new();
    for p in [pool.clone(), other.clone()] {
        let cfg = WorkerConfig {
            concurrency: 8,
            poll_interval: Duration::from_millis(20),
            ..Default::default()
        };
        workers.push(tokio::spawn(northstack::jobs::run_workers(
            p,
            jobs.clone(),
            s.clone(),
            cfg,
            shutdown.clone(),
        )));
    }
    let deadline = std::time::Instant::now() + Duration::from_secs(30);
    loop {
        let done: i64 =
            sqlx::query_scalar("SELECT count(*) FROM northstack_jobs WHERE status = 'done'")
                .fetch_one(&pool)
                .await
                .unwrap();
        if done == N as i64 {
            break;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "only {done}/{N} jobs finished"
        );
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    shutdown.cancel();
    for w in workers {
        w.await.unwrap();
    }
    let (runs, distinct): (i64, i64) =
        sqlx::query_as("SELECT count(*), count(DISTINCT job_id) FROM runs")
            .fetch_one(&pool)
            .await
            .unwrap();
    assert_eq!((runs, distinct), (N as i64, N as i64));
    other.close().await;
}

/// Cron fires consecutive 1-second slots without skipping every other second,
/// and stops promptly on shutdown.
#[tokio::test]
async fn cron_runs_consecutive_slots_and_stops_promptly() {
    let db = setup().await;
    let pool = db.pool();
    let cron = northstack::Cron::new().add("test.every_sec", "* * * * * *", |at| Record {
        n: at.timestamp() as i32,
    });
    let shutdown = CancellationToken::new();
    let task = tokio::spawn(cron.run(pool.clone(), shutdown.clone()));

    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    let keys: Vec<String> = loop {
        let rows: Vec<String> = sqlx::query_scalar(
            "SELECT run_key FROM northstack_jobs WHERE run_key IS NOT NULL ORDER BY id",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        if rows.len() >= 2 {
            break rows;
        }
        assert!(
            std::time::Instant::now() < deadline,
            "expected 2 cron slots, got {}",
            rows.len()
        );
        tokio::time::sleep(Duration::from_millis(25)).await;
    };
    let ts: Vec<i64> = keys
        .iter()
        .map(|k| k.rsplit(':').next().unwrap().parse().unwrap())
        .collect();
    assert_eq!(ts[1] - ts[0], 1, "consecutive 1s slots: {keys:?}");

    let stop_started = std::time::Instant::now();
    shutdown.cancel();
    task.await.unwrap();
    assert!(
        stop_started.elapsed() < Duration::from_millis(500),
        "cron did not stop promptly on shutdown"
    );
}

/// If a slow worker's lease expires and another worker reclaims and finishes
/// the job, the stale worker's late failure must not overwrite the job's state.
#[tokio::test]
async fn stale_attempt_does_not_overwrite_reclaimed_job() {
    let db = setup().await;
    let pool = db.pool();

    #[derive(Serialize, Deserialize)]
    struct SlowThenFail;
    impl Job for SlowThenFail {
        const KIND: &'static str = "test.slow_then_fail";
        const MAX_ATTEMPTS: i32 = 2;
    }

    let (started_tx, started_rx) = tokio::sync::oneshot::channel::<()>();
    let (finish_tx, finish_rx) = tokio::sync::oneshot::channel::<()>();
    let started_tx = Arc::new(tokio::sync::Mutex::new(Some(started_tx)));
    let finish_rx = Arc::new(tokio::sync::Mutex::new(Some(finish_rx)));

    let attempt_one_jobs = Jobs::new().register(move |_s: State, _j: SlowThenFail| {
        let started_tx = started_tx.clone();
        let finish_rx = finish_rx.clone();
        async move {
            if let Some(tx) = started_tx.lock().await.take() {
                let _ = tx.send(());
            }
            if let Some(rx) = finish_rx.lock().await.take() {
                let _ = rx.await;
            }
            anyhow::bail!("stale attempt failed")
        }
    });
    let attempt_two_jobs = Jobs::new().register(|_s: State, _j: SlowThenFail| async { Ok(()) });

    let id = northstack::enqueue(&pool, &SlowThenFail).await.unwrap();
    let pool1 = pool.clone();
    let s1 = state(&pool);
    let first = tokio::spawn(async move { attempt_one_jobs.run_pending(&pool1, s1).await });

    // Wait until attempt 1 is actively running, then expire its lease and let attempt 2 finish.
    started_rx.await.unwrap();
    sqlx::query(
        "UPDATE northstack_jobs
         SET locked_until = strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', '-1 seconds')
         WHERE id = $1",
    )
    .bind(id)
    .execute(&pool)
    .await
    .unwrap();
    assert_eq!(
        attempt_two_jobs
            .run_pending(&pool, state(&pool))
            .await
            .unwrap(),
        1
    );
    assert_eq!(status_of(&pool, id).await.0, "done");

    // Now let attempt 1 finish with an error; the job must remain done.
    let _ = finish_tx.send(());
    first.await.unwrap().unwrap();
    let (status, attempts, err) = status_of(&pool, id).await;
    assert_eq!((status.as_str(), attempts, err), ("done", 2, None));
}
