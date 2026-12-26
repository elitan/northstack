//! The application runner: one binary, several modes.
//!
//! ```text
//! app            # same as `app all`
//! app all        # HTTP server + workers + cron in one process (default)
//! app serve      # HTTP server only
//! app worker     # workers + cron only
//! app migrate    # run migrations and exit
//! app gen-ts     # write the TypeScript client (no database needed)
//! ```
//!
//! Configuration is read from the environment, see [`Config`].

use std::future::Future;
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::http::{HeaderName, StatusCode};
use axum::response::IntoResponse;
use clap::{Parser, Subcommand};
use rust_embed::RustEmbed;
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use tokio_util::sync::CancellationToken;
use tower_http::compression::predicate::{DefaultPredicate, NotForContentType, Predicate};
use tower_http::request_id::{MakeRequestUuid, PropagateRequestIdLayer, SetRequestIdLayer};
use tower_http::trace::TraceLayer;

use crate::admin::Admin;
use crate::auth::Auth;
use crate::backup::BackupConfig;
use crate::cron::Cron;
use crate::files::Files;
use crate::jobs::{Jobs, WorkerConfig, run_workers};
use crate::mail::Mailer;
use crate::realtime::Realtime;
use crate::rpc::Rpc;

/// How long closing the database may take at shutdown. It waits for every
/// connection in use, so a task that never returns one would block the exit.
const DB_CLOSE_TIMEOUT: Duration = Duration::from_secs(3);

static NORTHSTACK_MIGRATOR: Migrator = sqlx::migrate!("./migrations");

/// Run the framework's migrations and then the app's. Both sets live in the
/// same `_sqlx_migrations` table; each ignores the other's entries.
pub async fn migrate(pool: &SqlitePool, app: &Migrator) -> anyhow::Result<()> {
    let mut northstack = clone_migrator(&NORTHSTACK_MIGRATOR);
    northstack.set_ignore_missing(true);
    northstack.run(pool).await?;
    let mut app = clone_migrator(app);
    app.set_ignore_missing(true);
    app.run(pool).await?;
    Ok(())
}

fn clone_migrator(m: &Migrator) -> Migrator {
    Migrator::with_migrations(m.iter().cloned().collect())
}

#[derive(Parser, Debug)]
#[command(version, about)]
struct Cli {
    #[command(subcommand)]
    mode: Option<Mode>,
}

#[derive(Subcommand, Debug, Clone)]
enum Mode {
    /// HTTP server + workers + cron (default).
    All,
    /// HTTP server only.
    Serve,
    /// Workers and cron only.
    Worker,
    /// Run database migrations and exit.
    Migrate,
    /// Generate the TypeScript client and exit.
    GenTs {
        /// Output directory. Defaults to the app's configured directory.
        #[arg(long)]
        out: Option<PathBuf>,
        /// Fail if the generated files differ instead of writing them.
        #[arg(long)]
        check: bool,
    },
    /// Take a live SQLite backup (`VACUUM INTO`) and upload it to configured storage.
    Backup,
    /// Download a backup snapshot from storage and replace the database file.
    Restore {
        /// Backup key in storage (e.g. `backups/20261129T030000_000Z.db`).
        key: Option<String>,
        /// Restore the most recent backup in storage.
        #[arg(long)]
        latest: bool,
    },
}

/// Runtime configuration from environment variables.
#[derive(Debug, Clone, Parser)]
pub struct Config {
    /// The SQLite database: `sqlite:data/app.db` (relative to the working
    /// directory) or `sqlite:/data/app.db`. Created if missing.
    #[arg(long, env = "DATABASE_URL", default_value = "sqlite:data/app.db")]
    pub database_url: String,
    #[arg(long, env = "HOST", default_value = "0.0.0.0")]
    pub host: String,
    #[arg(long, env = "PORT", default_value_t = 3000)]
    pub port: u16,
    /// Max connections in this process's pool (SQLite: readers run in
    /// parallel, writers take turns).
    #[arg(long, env = "DB_MAX_CONNECTIONS", default_value_t = 8)]
    pub db_max_connections: u32,
    /// Max concurrent jobs in this process.
    #[arg(long, env = "WORKER_CONCURRENCY", default_value_t = 8)]
    pub worker_concurrency: usize,
    /// Per-request timeout in seconds.
    #[arg(long, env = "REQUEST_TIMEOUT_SECS", default_value_t = 30)]
    pub request_timeout_secs: u64,
    /// On SIGTERM/SIGINT, how long requests in flight may take to finish
    /// before their connections are closed, in seconds. Shorter than
    /// `request_timeout_secs` on purpose: Docker kills the process 10 s after
    /// SIGTERM, and closing the database (up to 3 s) must fit in too.
    #[arg(long, env = "SHUTDOWN_TIMEOUT_SECS", default_value_t = 5)]
    pub shutdown_timeout_secs: u64,
    /// Run migrations at startup (in `all`, `serve` and `worker` modes).
    #[arg(long, env = "MIGRATE_ON_START", default_value_t = true, action = clap::ArgAction::Set)]
    pub migrate_on_start: bool,
}

type AssetFn =
    fn(axum::http::Uri) -> std::pin::Pin<Box<dyn Future<Output = axum::response::Response> + Send>>;

/// Builder for the whole application.
pub struct App<S> {
    rpc: Rpc<S>,
    jobs: Jobs<S>,
    cron: Cron,
    auth: Option<Auth>,
    backups: Option<BackupConfig>,
    files: Option<Files>,
    admin: Option<Admin>,
    realtime: Option<Realtime>,
    migrator: Option<&'static Migrator>,
    assets: Option<AssetFn>,
    routes: Option<axum::Router<S>>,
    ts_out: PathBuf,
}

impl<S: Clone + Send + Sync + 'static> Default for App<S> {
    fn default() -> Self {
        Self {
            rpc: Rpc::new(),
            jobs: crate::mail::register_job(Jobs::new(), None),
            cron: Cron::new(),
            auth: None,
            backups: None,
            files: None,
            admin: None,
            realtime: None,
            migrator: None,
            assets: None,
            routes: None,
            ts_out: PathBuf::from("web/northstack"),
        }
    }
}

impl<S: Clone + Send + Sync + 'static> App<S> {
    pub fn new() -> Self {
        Self::default()
    }
    pub fn rpc(mut self, rpc: Rpc<S>) -> Self {
        self.rpc = self.rpc.merge(rpc);
        self
    }
    pub fn jobs(mut self, jobs: Jobs<S>) -> Self {
        self.jobs = self.jobs.merge(jobs);
        self
    }
    pub fn cron(mut self, cron: Cron) -> Self {
        self.cron = self.cron.merge(cron);
        self
    }
    /// Enable built-in authentication (`auth.signup`, `auth.login`,
    /// `auth.logout`, `auth.me`, session cookies, and CSRF origin checks).
    /// Pass `Auth::new().organizations()` to also enable workspaces (`orgs.*`).
    pub fn auth(mut self, auth: Auth) -> Self {
        assert!(self.auth.is_none(), "App::auth configured twice");
        self.rpc = self.rpc.merge(crate::auth::rpc());
        if auth.organizations_enabled() {
            self.rpc = self.rpc.merge(crate::orgs::rpc());
        }
        self.auth = Some(auth);
        self
    }
    /// Configure the mailer used by `northstack::mail::enqueue` jobs.
    /// Defaults to [`Mailer::from_env`].
    pub fn mailer(mut self, mailer: Mailer) -> Self {
        self.jobs = crate::mail::register_job(self.jobs, Some(mailer));
        self
    }
    /// Enable automated SQLite backups (`VACUUM INTO` -> [`Storage`](crate::Storage)),
    /// scheduled via cron and available through `app backup` / `app restore`.
    pub fn backups(mut self, cfg: BackupConfig) -> Self {
        if let Some(ref expr) = cfg.schedule {
            self.cron = self
                .cron
                .add("northstack.backup", expr, |_| crate::backup::RunBackupJob);
        }
        self.jobs = crate::backup::register_job(self.jobs, cfg.clone());
        self.backups = Some(cfg);
        self
    }
    /// Enable flat, ID-addressed file uploads and downloads (`POST /files`,
    /// `GET /files/{id}`, `DELETE /files/{id}`), backed by local disk or S3.
    pub fn files(mut self, files: Files) -> Self {
        self.files = Some(files);
        self
    }
    /// Enable the embedded ops/admin dashboard at `/_admin` (jobs, cron, users,
    /// orgs, captured emails, and backups). Fail-closed by default unless
    /// `ADMIN_TOKEN`, `Admin::allow(...)`, or `Admin::allow_localhost()` grants access.
    pub fn admin(mut self, admin: Admin) -> Self {
        self.admin = Some(admin);
        self
    }
    /// Enable built-in Server-Sent Events realtime push (`GET /events`) and
    /// `ctx.realtime()` in procedures.
    pub fn realtime(mut self, realtime: Realtime) -> Self {
        self.realtime = Some(realtime);
        self
    }
    /// App migrations, usually `&MIGRATOR` where
    /// `static MIGRATOR: Migrator = sqlx::migrate!();`.
    pub fn migrations(mut self, migrator: &'static Migrator) -> Self {
        self.migrator = Some(migrator);
        self
    }
    /// Serve a frontend embedded with `#[derive(RustEmbed)]`.
    pub fn frontend<E: RustEmbed + 'static>(mut self) -> Self {
        self.assets = Some(|uri| Box::pin(crate::web::serve::<E>(uri)));
        self
    }
    /// Extra hand-written axum routes (webhooks, file downloads, ...).
    pub fn routes(mut self, router: axum::Router<S>) -> Self {
        self.routes = Some(match self.routes.take() {
            Some(r) => r.merge(router),
            None => router,
        });
        self
    }
    /// Where `gen-ts` writes the TypeScript client (relative to the working
    /// directory). Default: `web/northstack`.
    pub fn ts_out(mut self, dir: impl Into<PathBuf>) -> Self {
        self.ts_out = dir.into();
        self
    }

    pub fn rpc_ref(&self) -> &Rpc<S> {
        &self.rpc
    }
    pub fn jobs_ref(&self) -> &Jobs<S> {
        &self.jobs
    }
    pub fn cron_ref(&self) -> &Cron {
        &self.cron
    }
    pub fn realtime_ref(&self) -> Option<&Realtime> {
        self.realtime.as_ref()
    }

    /// Build the HTTP router. Exposed for tests.
    pub fn router(&self, state: S, pool: SqlitePool, request_timeout: Duration) -> axum::Router {
        self.router_with_shutdown(state, pool, request_timeout, CancellationToken::new())
    }

    /// Build the HTTP router with a shutdown token that terminates open SSE
    /// streams when cancelled.
    pub fn router_with_shutdown(
        &self,
        state: S,
        pool: SqlitePool,
        request_timeout: Duration,
        shutdown: CancellationToken,
    ) -> axum::Router {
        let mut router = self.rpc.clone().into_router(state.clone());
        if let Some(extra) = self.routes.clone() {
            router = router.merge(extra.with_state(state));
        }
        if let Some(files) = self.files.clone() {
            let trusted = self
                .auth
                .as_ref()
                .map(|a| a.trusted_origins().to_vec())
                .unwrap_or_default();
            router = router.merge(crate::files::router(
                pool.clone(),
                files,
                self.auth.is_some(),
                trusted,
            ));
        }
        if let Some(admin) = self.admin.clone() {
            router = router.merge(crate::admin::router(
                pool.clone(),
                self.cron.clone(),
                self.backups.clone(),
                self.auth.clone(),
                self.files.clone(),
                admin,
            ));
        }
        if let Some(realtime) = self.realtime.clone() {
            router = router
                .merge(crate::realtime::router(
                    realtime.clone(),
                    self.auth.is_some(),
                    shutdown,
                ))
                .layer(axum::Extension(realtime));
        }
        if let Some(auth) = self.auth.clone() {
            router = router.merge(crate::oauth::router(pool.clone(), auth.clone()));
            let auth_pool = pool.clone();
            router = router.layer(axum::middleware::from_fn(move |req, next| {
                crate::auth::middleware(auth_pool.clone(), auth.clone(), req, next)
            }));
        }
        router = router
            .route("/healthz", axum::routing::get(|| async { "ok" }))
            .route(
                "/readyz",
                axum::routing::get(move || {
                    let pool = pool.clone();
                    async move {
                        match sqlx::query("SELECT 1").execute(&pool).await {
                            Ok(_) => (StatusCode::OK, "ready").into_response(),
                            Err(e) => {
                                tracing::warn!(error = %e, "readiness check failed");
                                (StatusCode::SERVICE_UNAVAILABLE, "database unavailable")
                                    .into_response()
                            }
                        }
                    }
                }),
            );
        if let Some(assets) = self.assets {
            router = router.fallback(move |uri: axum::http::Uri| assets(uri));
        }
        let request_id = HeaderName::from_static("x-request-id");
        router
            .layer(tower_http::timeout::TimeoutLayer::with_status_code(
                StatusCode::REQUEST_TIMEOUT,
                request_timeout,
            ))
            .layer(
                tower_http::compression::CompressionLayer::new().compress_when(
                    DefaultPredicate::new().and(NotForContentType::const_new("text/event-stream")),
                ),
            )
            .layer(PropagateRequestIdLayer::new(request_id.clone()))
            .layer(TraceLayer::new_for_http().make_span_with(move |req: &axum::http::Request<_>| {
                let id = req
                    .headers()
                    .get("x-request-id")
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("-");
                tracing::info_span!("http", method = %req.method(), path = %req.uri().path(), request_id = %id)
            }))
            .layer(SetRequestIdLayer::new(request_id, MakeRequestUuid))
    }

    /// Parse the command line and run. `make_state` builds the app state from
    /// the connected pool.
    pub async fn run<F, Fut>(self, make_state: F) -> anyhow::Result<()>
    where
        F: FnOnce(SqlitePool, Config) -> Fut,
        Fut: Future<Output = anyhow::Result<S>>,
    {
        let cli = Cli::parse();
        let mode = cli.mode.unwrap_or(Mode::All);

        if let Mode::GenTs { out, check } = &mode {
            let dir = out.clone().unwrap_or_else(|| self.ts_out.clone());
            if *check {
                self.rpc.check_ts(&dir)?;
                println!("TypeScript client in {} is up to date", dir.display());
            } else {
                self.rpc.generate_ts(&dir)?;
                println!("wrote TypeScript client to {}", dir.display());
            }
            return Ok(());
        }

        crate::telemetry::init();
        let config = Config::try_parse_from(["app"])
            .map_err(|e| anyhow::anyhow!("invalid configuration: {e}"))?;
        self.run_mode(mode, config, make_state).await
    }

    async fn run_mode<F, Fut>(self, mode: Mode, config: Config, make_state: F) -> anyhow::Result<()>
    where
        F: FnOnce(SqlitePool, Config) -> Fut,
        Fut: Future<Output = anyhow::Result<S>>,
    {
        if let Mode::Restore { key, latest } = &mode {
            let bcfg = self.backups.unwrap_or_else(BackupConfig::from_env);
            let (chosen, size) =
                crate::backup::cli_restore(&bcfg, &config.database_url, key.as_deref(), *latest)
                    .await?;
            println!(
                "restored {chosen} ({size} bytes) to {}",
                config.database_url
            );
            return Ok(());
        }

        let pool = crate::db::connect(&config.database_url, config.db_max_connections).await?;

        let empty = Migrator::DEFAULT;
        let app_migrator = self.migrator.unwrap_or(&empty);
        if matches!(mode, Mode::Migrate) {
            migrate(&pool, app_migrator).await?;
            tracing::info!("migrations applied");
            return Ok(());
        }
        if matches!(mode, Mode::Backup) {
            let bcfg = self.backups.unwrap_or_else(BackupConfig::from_env);
            let rec = crate::backup::run(&pool, &bcfg).await?;
            println!("backup complete: {} ({} bytes)", rec.key, rec.size_bytes);
            pool.close().await;
            return Ok(());
        }
        if config.migrate_on_start {
            migrate(&pool, app_migrator).await?;
        }

        let state = make_state(pool.clone(), config.clone()).await?;
        let run_http = matches!(mode, Mode::All | Mode::Serve);
        let run_workers_ = matches!(mode, Mode::All | Mode::Worker);

        // Bind before starting workers or cron so an address error fails cleanly.
        let listener = if run_http {
            let ip: std::net::IpAddr = config
                .host
                .parse()
                .map_err(|e| anyhow::anyhow!("invalid HOST {:?}: {e}", config.host))?;
            let addr = SocketAddr::new(ip, config.port);
            Some((addr, tokio::net::TcpListener::bind(addr).await?))
        } else {
            None
        };

        let shutdown = CancellationToken::new();
        tokio::spawn(wait_for_signal(shutdown.clone()));

        let mut tasks = tokio::task::JoinSet::new();
        if run_workers_ {
            let jobs = Arc::new(self.jobs.clone());
            let wc = WorkerConfig {
                concurrency: config.worker_concurrency,
                ..WorkerConfig::default()
            };
            tasks.spawn(run_workers(
                pool.clone(),
                jobs,
                state.clone(),
                wc,
                shutdown.clone(),
            ));
            let cron = self.cron.clone();
            tasks.spawn(cron.run(pool.clone(), shutdown.clone()));
        }
        if let Some((addr, listener)) = listener {
            let router = self.router_with_shutdown(
                state.clone(),
                pool.clone(),
                Duration::from_secs(config.request_timeout_secs),
                shutdown.clone(),
            );
            tracing::info!(%addr, procedures = self.rpc.names().len(), "http listening");
            tasks.spawn(crate::serve::serve(
                listener,
                router,
                shutdown.clone(),
                Duration::from_secs(config.shutdown_timeout_secs),
            ));
        }

        while tasks.join_next().await.is_some() {}
        match tokio::time::timeout(DB_CLOSE_TIMEOUT, pool.close()).await {
            Ok(()) => tracing::info!("shut down cleanly"),
            // Safe: SQLite recovers from its write-ahead log on the next open.
            Err(_) => tracing::warn!("shut down with database connections still in use"),
        }
        Ok(())
    }
}

async fn wait_for_signal(token: CancellationToken) {
    let ctrl_c = tokio::signal::ctrl_c();
    #[cfg(unix)]
    {
        let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())
            .expect("install SIGTERM handler");
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
    }
    #[cfg(not(unix))]
    let _ = ctrl_c.await;
    tracing::info!("shutdown signal received");
    token.cancel();
}

/// Shutdown, tested on a real process that gets a real SIGTERM: this test
/// binary starts itself again as a small app ([`tests::app_process`]).
#[cfg(all(test, unix))]
mod tests {
    use std::io::{Read, Write};
    use std::net::TcpStream;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use axum::extract::State;
    use axum::routing::get;
    use clap::Parser;
    use serde::{Deserialize, Serialize};
    use sqlx::SqlitePool;

    use super::{App, Config, Mode};
    use crate::jobs::{Job, Jobs};

    /// Requests that reached their handler.
    static HANDLING: AtomicUsize = AtomicUsize::new(0);

    #[derive(Serialize, Deserialize)]
    struct SleepJob;
    impl Job for SleepJob {
        const KIND: &'static str = "test.sleep";
    }

    #[tokio::test(flavor = "multi_thread")]
    #[ignore = "not a test: the app the shutdown tests start"]
    async fn app_process() {
        let mode = match std::env::var("SHUTDOWN_TEST_MODE").as_deref() {
            Ok("all") => Mode::All,
            Ok("serve") => Mode::Serve,
            Ok("worker") => Mode::Worker,
            _ => return,
        };
        let routes = axum::Router::new()
            .route(
                "/handling",
                get(|| async { HANDLING.load(Ordering::SeqCst).to_string() }),
            )
            // Far more than the socket buffers hold.
            .route("/large", get(|| async { vec![b'x'; 64 << 20] }))
            .route(
                "/slow",
                get(|| async {
                    HANDLING.fetch_add(1, Ordering::SeqCst);
                    tokio::time::sleep(Duration::from_secs(2)).await;
                    "finished"
                }),
            )
            // Never answers, with a transaction open.
            .route(
                "/transaction",
                get(|State(pool): State<SqlitePool>| async move {
                    let mut tx = crate::db::begin(&pool).await.unwrap();
                    sqlx::query("CREATE TABLE cut_off (id INTEGER)")
                        .execute(&mut *tx)
                        .await
                        .unwrap();
                    HANDLING.fetch_add(1, Ordering::SeqCst);
                    std::future::pending::<()>().await;
                    tx.commit().await.unwrap();
                }),
            )
            // Leaves a task behind that never returns its connection.
            .route(
                "/leak",
                get(|State(pool): State<SqlitePool>| async move {
                    let conn = pool.acquire().await.unwrap();
                    tokio::spawn(async move {
                        std::future::pending::<()>().await;
                        drop(conn);
                    });
                }),
            );
        let jobs = Jobs::new().register(|_: SqlitePool, _: SleepJob| async {
            tokio::time::sleep(Duration::from_secs(3)).await;
            Ok(())
        });
        App::new()
            .routes(routes)
            .jobs(jobs)
            .run_mode(mode, Config::parse_from(["app"]), |pool, _| async {
                Ok(pool)
            })
            .await
            .unwrap();
    }

    struct Process {
        child: Child,
        port: u16,
        db: PathBuf,
    }

    impl Process {
        fn start(mode: &str, shutdown_timeout_secs: u64) -> Self {
            let port = std::net::TcpListener::bind("127.0.0.1:0")
                .and_then(|l| l.local_addr())
                .unwrap()
                .port();
            let db = std::env::temp_dir().join(format!("northstack-{}.db", uuid::Uuid::now_v7()));
            let child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "app::tests::app_process", "--ignored"])
                .env("SHUTDOWN_TEST_MODE", mode)
                .env("SHUTDOWN_TIMEOUT_SECS", shutdown_timeout_secs.to_string())
                .env("DATABASE_URL", format!("sqlite:{}", db.display()))
                .env("HOST", "127.0.0.1")
                .env("PORT", port.to_string())
                .stdout(Stdio::null())
                .spawn()
                .unwrap();
            let app = Self { child, port, db };
            if mode != "worker" {
                wait_until("the app listens", || {
                    TcpStream::connect(("127.0.0.1", port)).is_ok()
                });
            }
            app
        }

        /// Open a connection and send `data`.
        fn send(&self, data: &str) -> TcpStream {
            let mut conn = TcpStream::connect(("127.0.0.1", self.port)).unwrap();
            conn.write_all(data.as_bytes()).unwrap();
            conn
        }

        fn get(&self, path: &str) -> TcpStream {
            self.send(&format!("GET {path} HTTP/1.1\r\nHost: localhost\r\n\r\n"))
        }

        fn wait_until_handling(&self) {
            wait_until("a request is being handled", || {
                let mut res = String::new();
                self.send("GET /handling HTTP/1.1\r\nHost: x\r\nConnection: close\r\n\r\n")
                    .read_to_string(&mut res)
                    .unwrap();
                res.ends_with("\r\n\r\n1")
            });
        }

        /// Send SIGTERM and return how long the process took to exit.
        fn stop(&mut self) -> Duration {
            let started = Instant::now();
            let pid = self.child.id().to_string();
            assert!(
                Command::new("kill")
                    .args(["-TERM", &pid])
                    .status()
                    .unwrap()
                    .success()
            );
            let mut status = None;
            wait_until("the app exits after SIGTERM", || {
                status = self.child.try_wait().unwrap();
                status.is_some()
            });
            assert!(status.unwrap().success());
            started.elapsed()
        }

        /// SQLite removes the write-ahead log when the last connection closes.
        fn closed_cleanly(&self) -> bool {
            !PathBuf::from(format!("{}-wal", self.db.display())).exists()
        }

        async fn db(&self) -> SqlitePool {
            crate::db::connect(&format!("sqlite:{}", self.db.display()), 1)
                .await
                .unwrap()
        }
    }

    impl Drop for Process {
        fn drop(&mut self) {
            let _ = self.child.kill();
            let _ = self.child.wait();
            for suffix in ["", "-wal", "-shm"] {
                let _ = std::fs::remove_file(format!("{}{suffix}", self.db.display()));
            }
        }
    }

    fn wait_until(what: &str, mut done: impl FnMut() -> bool) {
        let started = Instant::now();
        while !done() {
            assert!(
                started.elapsed() < Duration::from_secs(20),
                "timed out waiting until {what}"
            );
            std::thread::sleep(Duration::from_millis(10));
        }
    }

    // The limits below are loose (a busy machine is slow) but always far from
    // the deadline or delay they rule out.

    #[test]
    fn shutdown_is_immediate_without_requests_in_flight() {
        let mut app = Process::start("all", 15);
        let mut idle = app.get("/healthz");
        assert!(idle.read(&mut [0; 1024]).unwrap() > 0);
        let _silent = app.send("");
        let _half_sent = app.send("GET /healthz HTTP/1.1\r\nHost: loc");
        std::thread::sleep(Duration::from_millis(200));
        let took = app.stop();
        assert!(took < Duration::from_secs(8), "took {took:?}");
        assert!(app.closed_cleanly());
    }

    #[test]
    fn shutdown_deadline_cuts_off_a_client_that_stopped_reading() {
        let mut app = Process::start("serve", 1);
        let mut stalled = app.get("/large");
        assert!(stalled.read(&mut [0; 1024]).unwrap() > 0);
        let took = app.stop();
        assert!(took >= Duration::from_secs(1), "took {took:?}");
        assert!(app.closed_cleanly());
    }

    #[tokio::test]
    async fn shutdown_deadline_rolls_back_a_transaction_in_flight() {
        let mut app = Process::start("serve", 1);
        let _conn = app.get("/transaction");
        app.wait_until_handling();
        app.stop();
        assert!(app.closed_cleanly());
        let tables: i64 =
            sqlx::query_scalar("SELECT count(*) FROM sqlite_master WHERE name = 'cut_off'")
                .fetch_one(&app.db().await)
                .await
                .unwrap();
        assert_eq!(tables, 0);
    }

    #[test]
    fn shutdown_waits_for_a_request_shorter_than_the_deadline() {
        let mut app = Process::start("serve", 15);
        let mut conn = app.get("/slow");
        app.wait_until_handling();
        let took = app.stop();
        let mut res = String::new();
        conn.read_to_string(&mut res).unwrap();
        assert!(
            res.starts_with("HTTP/1.1 200") && res.ends_with("finished"),
            "{res}"
        );
        assert!(took < Duration::from_secs(10), "took {took:?}");
    }

    #[test]
    fn shutdown_does_not_wait_forever_for_a_database_connection() {
        let mut app = Process::start("serve", 15);
        assert!(app.get("/leak").read(&mut [0; 1024]).unwrap() > 0);
        app.stop();
    }

    /// The deadline is for requests; jobs keep their own, longer one.
    #[tokio::test]
    async fn shutdown_deadline_does_not_cut_off_jobs() {
        for mode in ["all", "worker"] {
            let mut app = Process::start(mode, 0);
            wait_until("the database exists", || app.db.exists());
            let pool = app.db().await;
            let started = Instant::now();
            // The app may still be running its migrations.
            while crate::jobs::enqueue(&pool, &SleepJob).await.is_err() {
                assert!(started.elapsed() < Duration::from_secs(20));
                tokio::time::sleep(Duration::from_millis(50)).await;
            }
            let status = || {
                sqlx::query_scalar::<_, String>(
                    "SELECT status FROM northstack_jobs WHERE kind = 'test.sleep'",
                )
                .fetch_one(&pool)
            };
            while status().await.unwrap() != "running" {
                assert!(started.elapsed() < Duration::from_secs(20));
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            app.stop();
            assert_eq!(status().await.unwrap(), "done", "{mode}");
        }
    }
}
