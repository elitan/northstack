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
    /// About 85 minutes with the backoff between them, so that an outage of the
    /// mail provider doesn't lose emails.
    const MAX_ATTEMPTS: i32 = 10;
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
                endpoint: "https://api.resend.com/emails".to_string(),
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
        let from = std::env::var("MAIL_FROM")
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| "noreply@localhost".to_string());
        if let Ok(key) = std::env::var("RESEND_API_KEY")
            && !key.trim().is_empty()
        {
            return Self::resend(key, from);
        }
        if let Ok(url) = std::env::var("MAIL_WEBHOOK_URL")
            && !url.trim().is_empty()
        {
            let secret = std::env::var("MAIL_WEBHOOK_SECRET")
                .ok()
                .filter(|s| !s.trim().is_empty());
            return Self::webhook(url, secret, from);
        }
        Self::capture(from)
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

fn http_client() -> reqwest::Client {
    reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .build()
        .expect("build reqwest client")
}

/// Register the built-in `northstack.send_email` job handler.
pub(crate) fn register_job<S: Clone + Send + Sync + 'static>(
    jobs: Jobs<S>,
    mailer: Option<Mailer>,
) -> Jobs<S> {
    jobs.register_with_pool(move |pool, _state: S, job: SendEmailJob| {
        let mailer = mailer.clone();
        async move {
            let mailer = mailer.unwrap_or_else(Mailer::from_env);
            mailer.send(&pool, &job.email).await
        }
    })
}

/// Delete captured/sent emails older than `retention`.
pub(crate) async fn cleanup_old(
    pool: &SqlitePool,
    retention: std::time::Duration,
    stop: &tokio_util::sync::CancellationToken,
) -> sqlx::Result<u64> {
    let old = format!("created_at < {}", crate::cleanup::ago(retention));
    crate::cleanup::delete_in_batches(pool, "northstack_emails", &old, stop).await
}
