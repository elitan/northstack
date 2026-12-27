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

use std::future::{Future, IntoFuture};
use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use axum::extract::Request;
use axum::http::{Extensions, HeaderMap, HeaderName, Method, StatusCode, Uri, Version};
use axum::middleware::Next;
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
use crate::web::Frontend;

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
    /// Per-request timeout in seconds. Doesn't apply to file uploads
    /// (`POST /files`), which have their own limits, or to a backup started in
    /// `/_admin`.
    #[arg(long, env = "REQUEST_TIMEOUT_SECS", default_value_t = 30)]
    pub request_timeout_secs: u64,
    /// On SIGTERM/SIGINT, how long requests in flight may take to finish
    /// before the process exits without them, in seconds. Shorter than
    /// `request_timeout_secs` on purpose: Docker kills the process 10 s after
    /// SIGTERM, and closing the database (up to 3 s) must fit in too.
    #[arg(long, env = "SHUTDOWN_TIMEOUT_SECS", default_value_t = 5)]
    pub shutdown_timeout_secs: u64,
    /// Run migrations at startup (in `all`, `serve` and `worker` modes).
    #[arg(long, env = "MIGRATE_ON_START", default_value_t = true, action = clap::ArgAction::Set)]
    pub migrate_on_start: bool,
}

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
    frontend: Option<Arc<Frontend>>,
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
            frontend: None,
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
        self.frontend = Some(Arc::new(Frontend::new::<E>()));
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

    /// Build the HTTP router with a shutdown token that ends open SSE streams
    /// and a running job purge when cancelled.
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
        // Paths whose POST limits itself instead of having the request timeout.
        let mut no_timeout = Vec::new();
        if let Some(files) = self.files.clone() {
            no_timeout.push(crate::files::UPLOAD);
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
            no_timeout.push(crate::admin::RUN_BACKUP);
            router = router.merge(crate::admin::router(
                pool.clone(),
                self.cron.clone(),
                self.backups.clone(),
                self.auth.clone(),
                self.files.clone(),
                admin,
                shutdown.clone(),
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
        if let Some(frontend) = self.frontend.clone() {
            router = router.fallback(move |method: Method, uri: Uri, headers: HeaderMap| {
                let frontend = frontend.clone();
                async move { frontend.serve(method, uri, headers).await }
            });
        }
        let request_id = HeaderName::from_static("x-request-id");
        router
            .layer(axum::middleware::from_fn(move |req: Request, next: Next| {
                let limited =
                    req.method() != Method::POST || !no_timeout.contains(&req.uri().path());
                async move {
                    let res = next.run(req);
                    if !limited {
                        return res.await;
                    }
                    tokio::time::timeout(request_timeout, res)
                        .await
                        .unwrap_or_else(|_| StatusCode::REQUEST_TIMEOUT.into_response())
                }
            }))
            .layer(
                tower_http::compression::CompressionLayer::new().compress_when(
                    DefaultPredicate::new()
                        .and(NotForContentType::const_new("text/event-stream"))
                        .and(|_: StatusCode, _: Version, _: &HeaderMap, ext: &Extensions| {
                            crate::web::encoding_undecided(ext)
                                && ext.get::<crate::files::NoGzip>().is_none()
                        }),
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
        self.run_mode(mode, config, DB_CLOSE_TIMEOUT, make_state)
            .await
    }

    async fn run_mode<F, Fut>(
        self,
        mode: Mode,
        config: Config,
        db_close_timeout: Duration,
        make_state: F,
    ) -> anyhow::Result<()>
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
            let listener = tokio::net::TcpListener::bind(addr).await?;
            // The real port, also with PORT=0.
            Some((listener.local_addr()?, listener))
        } else {
            None
        };

        let shutdown = CancellationToken::new();
        cancel_on_signal(shutdown.clone())?;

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
            let token = shutdown.clone();
            let drain = Duration::from_secs(config.shutdown_timeout_secs);
            tasks.spawn(async move {
                let serve = axum::serve(listener, router)
                    .with_graceful_shutdown(token.clone().cancelled_owned())
                    .into_future();
                // axum waits for every connection, however long that takes: a
                // client that stopped reading would keep the process alive.
                let deadline = async {
                    token.cancelled().await;
                    tokio::time::sleep(drain).await;
                };
                tokio::select! {
                    res = serve => {
                        if let Err(e) = res {
                            tracing::error!(error = %e, "http server error");
                        }
                    }
                    _ = deadline => {
                        tracing::warn!("shutdown deadline passed with requests unfinished");
                    }
                }
            });
        }

        while tasks.join_next().await.is_some() {}
        match tokio::time::timeout(db_close_timeout, pool.close()).await {
            Ok(()) => tracing::info!("shut down cleanly"),
            // Safe: SQLite drops what wasn't committed on the next open.
            Err(_) => tracing::warn!("shut down with database connections still in use"),
        }
        Ok(())
    }
}

/// Cancel `token` on SIGTERM or Ctrl-C. SIGTERM is handled from the moment
/// this returns; before, it kills the process.
fn cancel_on_signal(token: CancellationToken) -> std::io::Result<()> {
    #[cfg(unix)]
    let mut term = tokio::signal::unix::signal(tokio::signal::unix::SignalKind::terminate())?;
    tokio::spawn(async move {
        let ctrl_c = tokio::signal::ctrl_c();
        #[cfg(unix)]
        tokio::select! {
            _ = ctrl_c => {}
            _ = term.recv() => {}
        }
        #[cfg(not(unix))]
        let _ = ctrl_c.await;
        tracing::info!("shutdown signal received");
        token.cancel();
    });
    Ok(())
}

/// Shutdown, tested on a real process that gets a real SIGTERM: this test
/// binary starts itself again as a small app ([`tests::app_process`]).
///
/// The tests follow the app's log instead of the clock, so a slow machine only
/// makes them slower. A limit that must not be reached is [`NEVER`].
#[cfg(all(test, unix))]
mod tests {
    use std::io::{BufRead, BufReader, Read, Write};
    use std::net::TcpStream;
    use std::path::PathBuf;
    use std::process::{Child, Command, Stdio};
    use std::sync::mpsc::{Receiver, RecvTimeoutError, channel};
    use std::time::Duration;

    use axum::extract::State;
    use axum::routing::{get, post};
    use clap::Parser;
    use serde::{Deserialize, Serialize};
    use sqlx::SqlitePool;

    use super::{App, Config, Mode};
    use crate::jobs::{Job, Jobs};

    /// A shutdown limit (in seconds) far beyond [`HANG`].
    const NEVER: u64 = 3600;
    /// When to give up on a process that hangs. Not a speed limit.
    const HANG: Duration = Duration::from_secs(120);

    /// Runs until the file exists.
    #[derive(Serialize, Deserialize)]
    struct WaitForFile {
        path: PathBuf,
    }
    impl Job for WaitForFile {
        const KIND: &'static str = "test.wait_for_file";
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
        crate::telemetry::init();
        let db_close_secs = std::env::var("SHUTDOWN_TEST_DB_CLOSE_SECS").unwrap();
        let routes = axum::Router::new()
            // Far more than the socket buffers hold.
            .route("/large", get(|| async { vec![b'x'; 64 << 20] }))
            // Answers once it has the whole body.
            .route(
                "/echo",
                post(|body: axum::body::Body| async {
                    tracing::info!("test: handling");
                    axum::body::to_bytes(body, usize::MAX).await.unwrap()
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
                    tracing::info!("test: handling");
                    std::future::pending::<()>().await;
                    tx.commit().await.unwrap();
                }),
            );
        let jobs = Jobs::new().register(|_: SqlitePool, job: WaitForFile| async move {
            tracing::info!("test: job running");
            while !job.path.exists() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Ok(())
        });
        App::new()
            .routes(routes)
            .jobs(jobs)
            .run_mode(
                mode,
                Config::parse_from(["app"]),
                Duration::from_secs(db_close_secs.parse().unwrap()),
                |pool, _| async { Ok(pool) },
            )
            .await
            .unwrap();
    }

    struct Process {
        child: Child,
        /// The app's output, line by line; closed when it exits.
        output: Receiver<String>,
        seen: Vec<String>,
        /// `127.0.0.1:port`; empty for a worker.
        addr: String,
        db: PathBuf,
    }

    impl Process {
        /// Start the app with these limits on requests and closing the database.
        fn start(mode: &str, shutdown_secs: u64, db_close_secs: u64) -> Self {
            let db = std::env::temp_dir().join(format!("northstack-{}.db", uuid::Uuid::now_v7()));
            let mut child = Command::new(std::env::current_exe().unwrap())
                .args(["--exact", "app::tests::app_process", "--ignored"])
                .env("SHUTDOWN_TEST_MODE", mode)
                .env("SHUTDOWN_TEST_DB_CLOSE_SECS", db_close_secs.to_string())
                .env("SHUTDOWN_TIMEOUT_SECS", shutdown_secs.to_string())
                .env("REQUEST_TIMEOUT_SECS", NEVER.to_string())
                .env("DATABASE_URL", format!("sqlite:{}", db.display()))
                .env("HOST", "127.0.0.1")
                // The app picks a free port and logs it. Picking one here and
                // passing it on is a race with the other tests.
                .env("PORT", "0")
                .env("RUST_LOG", "info")
                .env("LOG_FORMAT", "json")
                .stdout(Stdio::piped())
                .spawn()
                .unwrap();
            let stdout = BufReader::new(child.stdout.take().unwrap());
            let (tx, output) = channel();
            std::thread::spawn(move || {
                for line in stdout.lines().map_while(Result::ok) {
                    let _ = tx.send(line);
                }
            });
            let mut app = Self {
                child,
                output,
                seen: Vec::new(),
                addr: String::new(),
                db,
            };
            if mode == "worker" {
                app.wait_for("workers started");
            } else {
                let line = app.wait_for("http listening");
                let log: serde_json::Value = serde_json::from_str(&line).unwrap();
                app.addr = log["addr"].as_str().unwrap().to_string();
            }
            app
        }

        /// The next line, or `None` once the app has exited.
        fn next_line(&mut self) -> Option<String> {
            match self.output.recv_timeout(HANG) {
                Ok(line) => {
                    self.seen.push(line.clone());
                    Some(line)
                }
                Err(RecvTimeoutError::Disconnected) => None,
                Err(RecvTimeoutError::Timeout) => {
                    panic!("the app hangs; its output:\n{}", self.seen.join("\n"))
                }
            }
        }

        /// Wait until the app logs `text`; returns the line.
        fn wait_for(&mut self, text: &str) -> String {
            while let Some(line) = self.next_line() {
                if line.contains(text) {
                    return line;
                }
            }
            panic!(
                "the app exited before {text:?}; its output:\n{}",
                self.seen.join("\n")
            );
        }

        /// Open a connection and send `data`.
        fn send(&self, data: &str) -> TcpStream {
            let mut conn = TcpStream::connect(&self.addr).unwrap();
            conn.write_all(data.as_bytes()).unwrap();
            conn
        }

        /// Request `path` and wait for the start of the response.
        fn get(&self, path: &str) -> TcpStream {
            let mut conn = self.send(&format!("GET {path} HTTP/1.1\r\nHost: x\r\n\r\n"));
            assert!(conn.read(&mut [0; 1024]).unwrap() > 0);
            conn
        }

        /// Send SIGTERM and wait until the app has received it.
        fn terminate(&mut self) {
            let pid = self.child.id().to_string();
            let kill = Command::new("kill").args(["-TERM", &pid]).status();
            assert!(kill.unwrap().success());
            self.wait_for("shutdown signal received");
        }

        /// Wait for the app to exit by itself; returns everything it logged.
        fn wait_for_exit(&mut self) -> String {
            while self.next_line().is_some() {}
            let output = self.seen.join("\n");
            assert!(self.child.wait().unwrap().success(), "{output}");
            output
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

    const DEADLINE_PASSED: &str = "shutdown deadline passed";

    #[test]
    fn shutdown_does_not_wait_for_idle_connections() {
        let mut app = Process::start("all", NEVER, NEVER);
        let _silent = app.send("");
        let _idle = app.get("/healthz");
        app.terminate();
        let output = app.wait_for_exit();
        assert!(!output.contains(DEADLINE_PASSED), "{output}");
        assert!(app.closed_cleanly());
    }

    #[test]
    fn shutdown_deadline_ends_the_wait_for_a_client_that_stopped_reading() {
        let mut app = Process::start("serve", 1, NEVER);
        let _stalled = app.get("/large");
        app.terminate();
        let output = app.wait_for_exit();
        assert!(output.contains(DEADLINE_PASSED), "{output}");
        assert!(app.closed_cleanly());
    }

    #[test]
    fn shutdown_deadline_ends_the_wait_for_half_sent_headers() {
        let mut app = Process::start("serve", 1, NEVER);
        let _half_sent = app.send("GET /healthz HTTP/1.1\r\nHost: loc");
        // Accepted after it, so the app has the half-sent one too.
        let _idle = app.get("/healthz");
        app.terminate();
        app.wait_for_exit();
        assert!(app.closed_cleanly());
    }

    /// The handler still has a database connection when the pool closes.
    #[tokio::test]
    async fn shutdown_rolls_back_a_transaction_that_never_ends() {
        let mut app = Process::start("serve", 1, 1);
        let _conn = app.send("GET /transaction HTTP/1.1\r\nHost: x\r\n\r\n");
        app.wait_for("test: handling");
        app.terminate();
        let output = app.wait_for_exit();
        assert!(output.contains("connections still in use"), "{output}");

        let db = app.db().await;
        let tables = "SELECT count(*) FROM sqlite_master WHERE name = 'cut_off'";
        let tables: i64 = sqlx::query_scalar(tables).fetch_one(&db).await.unwrap();
        assert_eq!(tables, 0);
        let check: String = sqlx::query_scalar("PRAGMA integrity_check")
            .fetch_one(&db)
            .await
            .unwrap();
        assert_eq!(check, "ok");
    }

    #[test]
    fn shutdown_waits_for_a_request_in_flight() {
        let mut app = Process::start("serve", NEVER, NEVER);
        let mut conn = app.send("POST /echo HTTP/1.1\r\nHost: x\r\nContent-Length: 8\r\n\r\nfini");
        app.wait_for("test: handling");
        app.terminate();
        // Only now can the handler finish.
        conn.write_all(b"shed").unwrap();
        let mut res = String::new();
        conn.read_to_string(&mut res).unwrap();
        assert!(res.starts_with("HTTP/1.1 200"), "{res}");
        assert!(res.ends_with("finished"), "{res}");
        app.wait_for_exit();
    }

    /// The deadline is for requests; jobs keep their own, longer one.
    #[tokio::test]
    async fn shutdown_deadline_does_not_cut_off_jobs() {
        for mode in ["all", "worker"] {
            let mut app = Process::start(mode, 0, NEVER);
            let finish = app.db.with_extension("finish");
            let db = app.db().await;
            crate::jobs::enqueue(
                &db,
                &WaitForFile {
                    path: finish.clone(),
                },
            )
            .await
            .unwrap();
            app.wait_for("test: job running");
            let stalled = (mode == "all").then(|| app.get("/large"));
            app.terminate();
            if stalled.is_some() {
                app.wait_for(DEADLINE_PASSED);
            }
            // Only now can the job finish.
            std::fs::write(&finish, "").unwrap();
            app.wait_for_exit();
            std::fs::remove_file(&finish).unwrap();
            let status: String = sqlx::query_scalar("SELECT status FROM northstack_jobs")
                .fetch_one(&db)
                .await
                .unwrap();
            assert_eq!(status, "done", "{mode}");
        }
    }
}
