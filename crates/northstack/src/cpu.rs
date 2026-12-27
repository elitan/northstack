//! A dedicated thread pool for CPU-heavy work (parsing, PDF/image generation,
//! big calculations), sized to leave one core free for serving requests.
//!
//! ```ignore
//! let report = northstack::cpu::spawn(move || build_report(&rows)).await?;
//! ```
//!
//! Never do heavy CPU work directly in an async handler or job: it blocks the
//! runtime threads that serve HTTP requests.

use std::sync::LazyLock;

use rayon::ThreadPool;

/// For the app: [`spawn`].
static POOL: LazyLock<ThreadPool> = LazyLock::new(|| {
    let cores = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(1);
    let threads = std::env::var("CPU_THREADS")
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or_else(|| cores.saturating_sub(1).max(1));
    build("northstack-cpu", threads)
});

/// Password hashing has its own threads, so a long app task can't hold up
/// logins, nor a burst of logins the app's tasks. Never more than the app has:
/// a small `CPU_THREADS` also limits the memory for hashing.
static HASH_POOL: LazyLock<ThreadPool> =
    LazyLock::new(|| build("northstack-hash", threads().min(MAX_HASHES)));

/// Password hashes in progress at most. Each takes about 19 MB of memory and
/// 30 ms of CPU, so this is about 80 MB and 130 logins per second.
const MAX_HASHES: usize = 4;

fn build(name: &'static str, threads: usize) -> ThreadPool {
    rayon::ThreadPoolBuilder::new()
        .num_threads(threads)
        .thread_name(move |i| format!("{name}-{i}"))
        .build()
        .expect("failed to build CPU thread pool")
}

/// Number of threads in the CPU pool.
pub fn threads() -> usize {
    POOL.current_num_threads()
}

/// Run `f` on the CPU pool and await its result. A panic inside `f` is
/// returned as an error instead of crashing the process.
pub async fn spawn<F, R>(f: F) -> anyhow::Result<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    run(&POOL, f).await
}

/// Like [`spawn`], for password hashing.
pub(crate) async fn spawn_hash<F, R>(f: F) -> anyhow::Result<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    run(&HASH_POOL, f).await
}

async fn run<F, R>(pool: &ThreadPool, f: F) -> anyhow::Result<R>
where
    F: FnOnce() -> R + Send + 'static,
    R: Send + 'static,
{
    let (tx, rx) = tokio::sync::oneshot::channel();
    pool.spawn(move || {
        let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(f));
        let _ = tx.send(result);
    });
    match rx.await {
        Ok(Ok(value)) => Ok(value),
        Ok(Err(_)) => Err(anyhow::anyhow!("CPU task panicked")),
        Err(_) => Err(anyhow::anyhow!("CPU task was dropped")),
    }
}

/// Run `f` on the CPU pool with access to rayon's parallel iterators, e.g.
/// `northstack::cpu::spawn(|| rows.par_iter().map(score).collect::<Vec<_>>())`.
pub use rayon::prelude;

#[cfg(test)]
mod tests {
    use std::sync::mpsc::{Sender, channel};
    use std::time::Duration;

    use super::*;
    use crate::auth::{Auth, AuthSession, LoginInput, SignupInput};
    use crate::testing::{Client, db};

    /// When to give up on work that never finishes. Not a speed limit.
    const HANG: Duration = Duration::from_secs(120);

    #[tokio::test]
    async fn runs_and_contains_panics() {
        assert_eq!(super::spawn(|| 2 + 2).await.unwrap(), 4);
        assert!(super::spawn(|| panic!("boom")).await.is_err());
    }

    /// Occupy every thread of `pool` until the result is dropped.
    async fn block(pool: &ThreadPool) -> Vec<Sender<()>> {
        let (started, mut all_started) = tokio::sync::mpsc::unbounded_channel();
        let threads = pool.current_num_threads();
        let mut hold = Vec::new();
        for _ in 0..threads {
            let (tx, rx) = channel();
            hold.push(tx);
            let started = started.clone();
            pool.spawn(move || {
                let _ = started.send(());
                let _ = rx.recv(); // ends when `tx` is dropped
            });
        }
        for _ in 0..threads {
            all_started.recv().await.unwrap();
        }
        hold
    }

    /// One test, not two: run at the same time, each would wait for the pool
    /// that the other one blocks.
    #[tokio::test]
    async fn app_work_and_password_hashing_do_not_wait_for_each_other() {
        let db = db(&sqlx::migrate::Migrator::DEFAULT).await;
        let router = crate::App::new()
            .auth(Auth::new())
            .router((), db.pool(), HANG);
        let client = Client::new(router);
        let login = |email: &str| {
            let (client, email) = (client.clone(), email.to_string());
            async move {
                let password = "correct horse".to_string();
                let input = LoginInput { email, password };
                client.call::<_, AuthSession>("auth.login", &input).await
            }
        };

        // Every app thread is busy: signup and login still work.
        let hold = block(&POOL).await;
        let signup = SignupInput {
            email: "a@example.com".into(),
            password: "correct horse".into(),
            name: None,
        };
        let _: AuthSession = client.call("auth.signup", &signup).await.unwrap();
        login("a@example.com").await.unwrap();
        let unknown = login("b@example.com").await.unwrap_err();
        assert_eq!(unknown.code, crate::ErrorCode::Unauthorized);
        drop(hold);

        // As many hashes in progress as there may be: app work still runs, and
        // further logins wait, so memory stays limited.
        let hold = block(&HASH_POOL).await;
        let waiting = [
            tokio::spawn(login("a@example.com")),
            tokio::spawn(login("b@example.com")),
        ];
        let app_work = tokio::time::timeout(HANG, spawn(|| 2 + 2)).await;
        assert_eq!(app_work.expect("app work waits for hashing").unwrap(), 4);
        assert!(waiting.iter().all(|login| !login.is_finished()));
        drop(hold);
        let [known, unknown] = waiting;
        known.await.unwrap().unwrap();
        unknown.await.unwrap().unwrap_err();
    }

    #[tokio::test]
    async fn hashes_in_parallel_are_limited() {
        use std::sync::atomic::{AtomicUsize, Ordering::SeqCst};
        static RUNNING: AtomicUsize = AtomicUsize::new(0);
        static MOST: AtomicUsize = AtomicUsize::new(0);
        let mut tasks = tokio::task::JoinSet::new();
        for _ in 0..MAX_HASHES * 20 {
            tasks.spawn(spawn_hash(|| {
                MOST.fetch_max(RUNNING.fetch_add(1, SeqCst) + 1, SeqCst);
                std::thread::sleep(Duration::from_millis(1)); // so that they overlap
                RUNNING.fetch_sub(1, SeqCst);
            }));
        }
        while let Some(task) = tasks.join_next().await {
            task.unwrap().unwrap();
        }
        let most = MOST.load(SeqCst);
        assert!((1..=MAX_HASHES).contains(&most), "{most} at once");
    }
}
