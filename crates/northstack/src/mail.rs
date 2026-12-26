//! Built-in transactional email: capture locally in dev/tests, deliver via
//! Resend or an HTTP webhook in production, and enqueue inside database
//! transactions via the built-in job queue.
//!
//! ```ignore
//! let mut tx = northstack::db::begin(&ctx.state.db).await?;
//! // ... write business data ...
//! northstack::mail::enqueue(&mut *tx, Email::new("alice@example.com", "Welcome", "Hi!")).await?;
//! tx.commit().await?;
//! ```
//!
//! Environment configuration (used by [`Mailer::from_env`], the default on [`App`](crate::App)):
//! - `MAIL_FROM`: default sender address (default `noreply@localhost`).
//! - `RESEND_API_KEY`: send via the Resend API (`https://api.resend.com/emails`).
//! - `MAIL_WEBHOOK_URL` (+ optional `MAIL_WEBHOOK_SECRET` sent as Bearer token):
//!   POST `{ from, to, subject, text, html }` as JSON to a custom endpoint.
//! - If neither is set, emails are saved in `northstack_emails` (visible in
//!   `/_admin` and [`sent`]) and logged at `info` level.

use std::sync::{Arc, Mutex, PoisonError};
use std::time::Duration;

use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{SqliteExecutor, SqlitePool};
use ts_rs::TS;

use crate::jobs::{EnqueueOptions, Job, Jobs};

/// An outgoing email.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Email {
    pub to: String,
    pub subject: String,
    pub text: String,
    #[serde(default)]
    pub html: Option<String>,
    /// Overrides the mailer's default `from` address when set.
    #[serde(default)]
    pub from: Option<String>,
}

impl Email {
    pub fn new(to: impl Into<String>, subject: impl Into<String>, text: impl Into<String>) -> Self {
        Self {
            to: to.into(),
            subject: subject.into(),
            text: text.into(),
            html: None,
            from: None,
        }
    }

    pub fn html(mut self, html: impl Into<String>) -> Self {
        self.html = Some(html.into());
        self
    }

    pub fn from_addr(mut self, from: impl Into<String>) -> Self {
        self.from = Some(from.into());
        self
    }
}

/// A row from `northstack_emails` (dev/test mailbox and audit log).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow, TS)]
#[serde(rename_all = "camelCase")]
pub struct SentEmail {
    pub id: i64,
    pub recipient: String,
    pub sender: String,
    pub subject: String,
    pub text_body: String,
    pub html_body: Option<String>,
    pub status: String,
    pub created_at: DateTime<Utc>,
}

/// Background job that delivers an [`Email`]. Registered automatically by [`App`](crate::App).
#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct SendEmailJob {
    pub email: Email,
}

impl Job for SendEmailJob {
    const KIND: &'static str = "northstack.send_email";
    const MAX_ATTEMPTS: i32 = 5;
}

/// Enqueue an email to be delivered by a background worker. Call inside the
/// same transaction as the write that triggered it so both commit or neither does.
pub async fn enqueue<'e>(db: impl SqliteExecutor<'e>, email: Email) -> sqlx::Result<i64> {
    crate::jobs::enqueue(db, &SendEmailJob { email }).await
}

/// Enqueue an email with options (`run_at`, `run_key` for deduplication).
pub async fn enqueue_with<'e>(
    db: impl SqliteExecutor<'e>,
    email: Email,
    opts: EnqueueOptions,
) -> sqlx::Result<Option<i64>> {
    crate::jobs::enqueue_with(db, &SendEmailJob { email }, opts).await
}

/// Return captured/logged emails, newest first. Useful in integration tests
/// and the dev mailbox.
pub async fn sent(pool: &SqlitePool) -> sqlx::Result<Vec<SentEmail>> {
    sent_limit(pool, 100).await
}

pub(crate) async fn sent_limit(pool: &SqlitePool, limit: i64) -> sqlx::Result<Vec<SentEmail>> {
    sqlx::query_as(
        "SELECT id, recipient, sender, subject, text_body, html_body, status, created_at
         FROM northstack_emails
         ORDER BY id DESC
         LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await
}

const RESEND_ENDPOINT: &str = "https://api.resend.com/emails";

#[derive(Debug, Clone)]
enum Transport {
    Capture,
    Resend { api_key: String, endpoint: String },
    Webhook { url: String, secret: Option<String> },
}

/// Sends emails via the configured transport (Resend, webhook, or local capture).
#[derive(Debug, Clone)]
pub struct Mailer {
    from: String,
    transport: Transport,
    http: reqwest::Client,
}

impl Default for Mailer {
    fn default() -> Self {
        Self::capture("noreply@localhost")
    }
}

impl Mailer {
    /// Capture emails in `northstack_emails` and log them (no network calls).
    pub fn capture(from: impl Into<String>) -> Self {
        Self {
            from: from.into(),
            transport: Transport::Capture,
            http: http_client(),
        }
    }

    /// Deliver via the Resend HTTP API (`https://api.resend.com/emails`).
    pub fn resend(api_key: impl Into<String>, from: impl Into<String>) -> Self {
        Self {
            from: from.into(),
            transport: Transport::Resend {
                api_key: api_key.into(),
                endpoint: RESEND_ENDPOINT.to_string(),
            },
            http: http_client(),
        }
    }

    /// Deliver via Resend using a custom base URL (useful for testing).
    pub fn resend_with_endpoint(
        api_key: impl Into<String>,
        from: impl Into<String>,
        endpoint: impl Into<String>,
    ) -> Self {
        Self {
            from: from.into(),
            transport: Transport::Resend {
                api_key: api_key.into(),
                endpoint: endpoint.into(),
            },
            http: http_client(),
        }
    }

    /// Deliver by POSTing JSON `{ from, to, subject, text, html }` to `url`.
    pub fn webhook(
        url: impl Into<String>,
        secret: Option<String>,
        from: impl Into<String>,
    ) -> Self {
        Self {
            from: from.into(),
            transport: Transport::Webhook {
                url: url.into(),
                secret,
            },
            http: http_client(),
        }
    }

    /// Configure from environment variables (`RESEND_API_KEY`,
    /// `MAIL_WEBHOOK_URL` / `MAIL_WEBHOOK_SECRET`, `MAIL_FROM`). Falls back to
    /// local capture when no provider is configured.
    pub fn from_env() -> Self {
        Self::from_vars(env_var, http_client())
    }

    fn from_vars(var: impl Fn(&str) -> Option<String>, http: reqwest::Client) -> Self {
        let var = |name| var(name).filter(|s| !s.trim().is_empty());
        let transport = if let Some(api_key) = var("RESEND_API_KEY") {
            Transport::Resend {
                api_key,
                endpoint: RESEND_ENDPOINT.to_string(),
            }
        } else if let Some(url) = var("MAIL_WEBHOOK_URL") {
            Transport::Webhook {
                url,
                secret: var("MAIL_WEBHOOK_SECRET"),
            }
        } else {
            Transport::Capture
        };
        Self {
            from: var("MAIL_FROM").unwrap_or_else(|| "noreply@localhost".to_string()),
            transport,
            http,
        }
    }

    /// Deliver `email` immediately. In capture mode it writes to `northstack_emails`.
    pub async fn send(&self, pool: &SqlitePool, email: &Email) -> anyhow::Result<()> {
        let from = email.from.as_deref().unwrap_or(&self.from);
        match &self.transport {
            Transport::Capture => {
                record(pool, from, email, "captured").await?;
                tracing::info!(
                    to = %email.to,
                    from = %from,
                    subject = %email.subject,
                    "email captured (no mail provider configured)"
                );
                Ok(())
            }
            Transport::Resend { api_key, endpoint } => {
                let mut payload = serde_json::json!({
                    "from": from,
                    "to": [&email.to],
                    "subject": &email.subject,
                    "text": &email.text,
                });
                if let Some(html) = &email.html {
                    payload["html"] = serde_json::Value::String(html.clone());
                }
                let res = self
                    .http
                    .post(endpoint)
                    .bearer_auth(api_key)
                    .json(&payload)
                    .send()
                    .await?;
                if !res.status().is_success() {
                    let status = res.status();
                    let body = res.text().await.unwrap_or_default();
                    anyhow::bail!("resend API returned {status}: {body}");
                }
                let _ = record(pool, from, email, "sent").await;
                drain(res).await;
                Ok(())
            }
            Transport::Webhook { url, secret } => {
                let payload = serde_json::json!({
                    "from": from,
                    "to": &email.to,
                    "subject": &email.subject,
                    "text": &email.text,
                    "html": &email.html,
                });
                let mut req = self.http.post(url).json(&payload);
                if let Some(secret) = secret {
                    req = req.bearer_auth(secret);
                }
                let res = req.send().await?;
                if !res.status().is_success() {
                    let status = res.status();
                    let body = res.text().await.unwrap_or_default();
                    anyhow::bail!("mail webhook returned {status}: {body}");
                }
                let _ = record(pool, from, email, "sent").await;
                drain(res).await;
                Ok(())
            }
        }
    }
}

async fn record(pool: &SqlitePool, from: &str, email: &Email, status: &str) -> sqlx::Result<()> {
    sqlx::query(
        "INSERT INTO northstack_emails (recipient, sender, subject, text_body, html_body, status)
         VALUES ($1, $2, $3, $4, $5, $6)",
    )
    .bind(&email.to)
    .bind(from)
    .bind(&email.subject)
    .bind(&email.text)
    .bind(&email.html)
    .bind(status)
    .execute(pool)
    .await
    .map(|_| ())
}

fn env_var(name: &str) -> Option<String> {
    std::env::var(name).ok()
}

/// Give up an idle connection before the provider does (servers commonly wait
/// 2 s or more), so a mail is rarely written to a connection that is being
/// closed. Tests count connections, so there a slow machine must not reach it.
const IDLE_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { HOUR_MS } else { 1000 });
/// How long [`drain`] waits for the rest of a response.
const DRAIN_TIMEOUT: Duration = Duration::from_millis(if cfg!(test) { HOUR_MS } else { 250 });
const HOUR_MS: u64 = 3_600_000;

/// Read what is left of a response, so its connection can carry the next mail.
/// The mail is already accepted: a long or slow body only costs the connection.
async fn drain(mut res: reqwest::Response) {
    let read = async {
        let mut left = 64 * 1024;
        while let Ok(Some(chunk)) = res.chunk().await {
            if chunk.len() > left {
                break;
            }
            left -= chunk.len();
        }
    };
    let _ = tokio::time::timeout(DRAIN_TIMEOUT, read).await;
}

fn http_client_builder() -> reqwest::ClientBuilder {
    reqwest::Client::builder().timeout(Duration::from_secs(15))
}

fn http_client() -> reqwest::Client {
    http_client_builder().build().expect("build reqwest client")
}

/// The default mailer's HTTP client, kept between jobs so that a run of mails
/// shares a few connections instead of paying a TCP and TLS handshake each.
#[derive(Default)]
struct SharedClient(Mutex<Option<(tokio::runtime::Id, reqwest::Client)>>);

impl SharedClient {
    /// A connection is driven by the runtime that opened it, so another runtime
    /// gets a new client.
    fn get(&self) -> reqwest::Client {
        let runtime = tokio::runtime::Handle::current().id();
        let mut slot = self.0.lock().unwrap_or_else(PoisonError::into_inner);
        match &*slot {
            Some((id, client)) if *id == runtime => client.clone(),
            _ => {
                let client = http_client_builder()
                    .pool_idle_timeout(IDLE_TIMEOUT)
                    .build()
                    .expect("build reqwest client");
                *slot = Some((runtime, client.clone()));
                client
            }
        }
    }
}

/// The connection closed after the request was (partly) written and before an
/// answer came: what a provider closing a kept connection looks like.
fn connection_lost(err: &anyhow::Error) -> bool {
    err.downcast_ref::<reqwest::Error>()
        .is_some_and(|e| e.is_request() && !e.is_connect() && !e.is_timeout())
}

/// Register the built-in `northstack.send_email` job handler.
pub(crate) fn register_job<S: Clone + Send + Sync + 'static>(
    jobs: Jobs<S>,
    mailer: Option<Mailer>,
) -> Jobs<S> {
    let Some(mailer) = mailer else {
        return register_default_job(jobs, env_var);
    };
    jobs.register_with_pool(move |pool, _state: S, job: SendEmailJob| {
        let mailer = mailer.clone();
        async move { mailer.send(&pool, &job.email).await }
    })
}

/// Like [`Mailer::from_env`] for every job (the variables are read each time),
/// but with one HTTP client.
fn register_default_job<S: Clone + Send + Sync + 'static>(
    jobs: Jobs<S>,
    var: impl Fn(&str) -> Option<String> + Clone + Send + Sync + 'static,
) -> Jobs<S> {
    let client = Arc::new(SharedClient::default());
    jobs.register_with_pool(move |pool, _state: S, job: SendEmailJob| {
        let (client, var) = (client.clone(), var.clone());
        async move {
            let sent = Mailer::from_vars(&var, client.get())
                .send(&pool, &job.email)
                .await;
            match sent {
                // Send again on a new connection now, instead of using up one
                // of the job's attempts and waiting for its backoff.
                Err(e) if connection_lost(&e) => {
                    tracing::debug!(error = %e, "mail connection lost; sending on a new one");
                    Mailer::from_vars(&var, http_client())
                        .send(&pool, &job.email)
                        .await
                }
                sent => sent,
            }
        }
    })
}

/// Delete captured/sent emails older than `retention`.
pub(crate) async fn cleanup_old(pool: &SqlitePool, retention: Duration) -> sqlx::Result<u64> {
    let res = sqlx::query(
        "DELETE FROM northstack_emails
         WHERE created_at < strftime('%Y-%m-%dT%H:%M:%f+00:00', 'now', '-' || $1 || ' seconds')",
    )
    .bind(retention.as_secs() as i64)
    .execute(pool)
    .await?;
    Ok(res.rows_affected())
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::io::{Read, Write};
    use std::net::{TcpListener, TcpStream};
    use std::sync::atomic::{AtomicUsize, Ordering};

    use super::*;
    use crate::testing::{TestDb, db};

    static NONE: sqlx::migrate::Migrator = sqlx::migrate::Migrator::DEFAULT;

    #[derive(Clone, Copy, PartialEq)]
    enum Mode {
        /// Keeps connections open.
        KeepAlive,
        /// Keeps connections open; the body comes 20 ms after the headers.
        LateBody,
        /// Closes after every answer without having announced it.
        CloseAfterAnswer,
        /// Reads the next mail on a used connection, then closes without an answer.
        CloseOnSecondMail,
        /// Never answers.
        NeverAnswer,
    }

    /// A mail provider on its own threads, so no tokio runtime drives it.
    struct Provider {
        url: String,
        connections: Arc<AtomicUsize>,
        accepted: Arc<Mutex<Vec<serde_json::Value>>>,
    }

    impl Provider {
        fn start(mode: Mode) -> Self {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let provider = Self {
                url: format!("http://{}/mail", listener.local_addr().unwrap()),
                connections: Arc::default(),
                accepted: Arc::default(),
            };
            let (connections, accepted) = (provider.connections.clone(), provider.accepted.clone());
            std::thread::spawn(move || {
                for stream in listener.incoming() {
                    connections.fetch_add(1, Ordering::SeqCst);
                    let accepted = accepted.clone();
                    std::thread::spawn(move || serve(stream.unwrap(), mode, &accepted));
                }
            });
            provider
        }

        fn connections(&self) -> usize {
            self.connections.load(Ordering::SeqCst)
        }

        /// The recipients of the accepted mails, in order.
        fn recipients(&self) -> Vec<String> {
            let mails = self.accepted.lock().unwrap();
            mails
                .iter()
                .map(|m| m["to"].as_str().unwrap().to_string())
                .collect()
        }
    }

    fn serve(mut stream: TcpStream, mode: Mode, accepted: &Mutex<Vec<serde_json::Value>>) {
        stream.set_nodelay(true).unwrap();
        let mut answered = 0;
        while let Some(mail) = read_mail(&mut stream) {
            if mode == Mode::NeverAnswer || (mode == Mode::CloseOnSecondMail && answered == 1) {
                return;
            }
            accepted.lock().unwrap().push(mail);
            let _ = stream.write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 2\r\n\r\n");
            if mode == Mode::LateBody {
                std::thread::sleep(Duration::from_millis(20));
            }
            let _ = stream.write_all(b"ok");
            answered += 1;
            if mode == Mode::CloseAfterAnswer {
                return;
            }
        }
    }

    fn read_mail(stream: &mut TcpStream) -> Option<serde_json::Value> {
        let mut head = Vec::new();
        while !head.ends_with(b"\r\n\r\n") {
            let mut byte = [0];
            if stream.read(&mut byte).ok()? == 0 {
                return None;
            }
            head.push(byte[0]);
        }
        let head = String::from_utf8(head).unwrap().to_lowercase();
        let len = head
            .lines()
            .find_map(|l| l.strip_prefix("content-length: "))
            .unwrap();
        let mut body = vec![0; len.parse().unwrap()];
        stream.read_exact(&mut body).ok()?;
        Some(serde_json::from_slice(&body).unwrap())
    }

    /// Stands in for the process environment, which tests can't change safely.
    #[derive(Clone, Default)]
    struct Env(Arc<Mutex<HashMap<String, String>>>);

    impl Env {
        fn webhook(url: &str) -> Self {
            let env = Self::default();
            env.set("MAIL_WEBHOOK_URL", url);
            env
        }
        fn set(&self, name: &str, value: &str) {
            self.0.lock().unwrap().insert(name.into(), value.into());
        }
        fn jobs(&self) -> Jobs<()> {
            let env = self.clone();
            register_default_job(Jobs::new(), move |name| {
                env.0.lock().unwrap().get(name).cloned()
            })
        }
    }

    /// Mail `to`. Doesn't count the attempts: on a slow machine the retry of an
    /// earlier failure can be due already.
    async fn send(jobs: &Jobs<()>, db: &TestDb, to: &str) {
        enqueue(&**db, Email::new(to, "Hi", "text")).await.unwrap();
        assert!(jobs.run_pending(db, ()).await.unwrap() >= 1);
    }

    /// Mails to `0`, `1`, ...; each must be done at the first attempt.
    async fn send_many(jobs: &Jobs<()>, db: &TestDb, n: usize) -> Vec<String> {
        let to: Vec<String> = (0..n).map(|i| i.to_string()).collect();
        for to in &to {
            enqueue(&**db, Email::new(to, "Hi", "text")).await.unwrap();
        }
        assert_eq!(jobs.run_pending(db, ()).await.unwrap(), n);
        assert_eq!(done_first_time(db).await, n as i64);
        to
    }

    async fn done_first_time(db: &TestDb) -> i64 {
        sqlx::query_scalar(
            "SELECT count(*) FROM northstack_jobs WHERE status = 'done' AND attempts = 1",
        )
        .fetch_one(&**db)
        .await
        .unwrap()
    }

    async fn last_error(db: &TestDb) -> String {
        sqlx::query_scalar(
            "SELECT last_error FROM northstack_jobs WHERE status = 'queued' ORDER BY id DESC",
        )
        .fetch_one(&**db)
        .await
        .unwrap()
    }

    #[tokio::test]
    async fn default_mailer_reuses_connections() {
        for mode in [Mode::KeepAlive, Mode::LateBody] {
            let provider = Provider::start(mode);
            let db = db(&NONE).await;
            let to = send_many(&Env::webhook(&provider.url).jobs(), &db, 20).await;
            assert_eq!(provider.recipients(), to);
            let connections = provider.connections();
            assert!(connections <= 4, "{connections} connections for 20 mails");
        }
    }

    #[tokio::test]
    async fn default_mailer_reads_its_configuration_for_every_mail() {
        let (a, b) = (
            Provider::start(Mode::KeepAlive),
            Provider::start(Mode::KeepAlive),
        );
        let db = db(&NONE).await;
        let env = Env::default();
        let jobs = env.jobs();

        send(&jobs, &db, "captured").await;
        env.set("MAIL_WEBHOOK_URL", &a.url);
        send(&jobs, &db, "a1").await;
        env.set("MAIL_FROM", "new@example.com");
        send(&jobs, &db, "a2").await;
        env.set("MAIL_WEBHOOK_URL", &b.url);
        send(&jobs, &db, "b").await;
        env.set("MAIL_WEBHOOK_URL", " ");
        send(&jobs, &db, "captured again").await;

        assert_eq!(a.recipients(), ["a1", "a2"]);
        assert_eq!(a.accepted.lock().unwrap()[0]["from"], "noreply@localhost");
        assert_eq!(a.accepted.lock().unwrap()[1]["from"], "new@example.com");
        assert_eq!(b.recipients(), ["b"]);
        let statuses: Vec<_> = sent(&db)
            .await
            .unwrap()
            .into_iter()
            .map(|e| e.status)
            .collect();
        assert_eq!(statuses, ["captured", "sent", "sent", "sent", "captured"]);
    }

    #[tokio::test]
    async fn invalid_configuration_fails_the_job_and_is_not_remembered() {
        let provider = Provider::start(Mode::KeepAlive);
        let db = db(&NONE).await;
        let env = Env::webhook("not a url");
        let jobs = env.jobs();

        send(&jobs, &db, "early").await;
        let expected = Mailer::webhook("not a url", None, "noreply@localhost")
            .send(&db, &Email::new("early", "Hi", "text"))
            .await
            .unwrap_err();
        assert_eq!(last_error(&db).await, format!("{expected:#}"));

        env.set("MAIL_WEBHOOK_URL", &provider.url);
        send(&jobs, &db, "late").await;
        sqlx::query("UPDATE northstack_jobs SET run_at = created_at WHERE status = 'queued'")
            .execute(&*db)
            .await
            .unwrap();
        jobs.run_pending(&db, ()).await.unwrap();
        let mut recipients = provider.recipients();
        recipients.sort();
        assert_eq!(recipients, ["early", "late"]);
    }

    #[tokio::test]
    async fn connections_closed_by_the_provider_neither_lose_nor_double_mails() {
        for mode in [Mode::CloseAfterAnswer, Mode::CloseOnSecondMail] {
            let provider = Provider::start(mode);
            let db = db(&NONE).await;
            let to = send_many(&Env::webhook(&provider.url).jobs(), &db, 20).await;
            assert_eq!(provider.recipients(), to);
            assert_eq!(sent(&db).await.unwrap().len(), 20);
        }
    }

    #[tokio::test]
    async fn a_provider_that_never_answers_fails_the_job() {
        let provider = Provider::start(Mode::NeverAnswer);
        let db = db(&NONE).await;
        send(&Env::webhook(&provider.url).jobs(), &db, "a").await;
        assert!(last_error(&db).await.contains("error sending request"));
        // Each attempt tries once and once more on a new connection.
        let attempts: i64 = sqlx::query_scalar("SELECT attempts FROM northstack_jobs")
            .fetch_one(&*db)
            .await
            .unwrap();
        assert_eq!(provider.connections() as i64, 2 * attempts);
        assert!(sent(&db).await.unwrap().is_empty());
    }

    #[test]
    fn default_mailer_works_across_runtimes() {
        let provider = Provider::start(Mode::KeepAlive);
        let jobs = Env::webhook(&provider.url).jobs();
        let runtime = || {
            tokio::runtime::Builder::new_current_thread()
                .enable_all()
                .build()
                .unwrap()
        };
        let mail = |to: &'static str| {
            let jobs = jobs.clone();
            async move {
                let db = db(&NONE).await;
                send(&jobs, &db, to).await;
                assert_eq!(done_first_time(&db).await, 1);
            }
        };

        let first = runtime();
        first.block_on(mail("first"));
        // `first` still exists, but nothing drives its connection.
        runtime().block_on(mail("second"));
        first.block_on(mail("first again"));
        drop(first);
        runtime().block_on(mail("after the end"));
        assert_eq!(
            provider.recipients(),
            ["first", "second", "first again", "after the end"]
        );
    }
}
