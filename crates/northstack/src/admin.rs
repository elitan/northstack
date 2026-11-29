//! Built-in ops / admin dashboard at `/_admin` (like Rails Mission Control /
//! Laravel Horizon).
//!
//! Enable on [`App`](crate::App):
//!
//! ```ignore
//! // Authorize via ADMIN_TOKEN env var (fail-closed if unset):
//! App::new().admin(Admin::new())
//!
//! // Or authorize specific authenticated users:
//! App::new().admin(Admin::new().allow(|u| u.email.ends_with("@mycompany.com")))
//! ```
//!
//! Fail-closed by default: requests are denied unless they carry the configured
//! token (Bearer header or `ns_admin` cookie), satisfy the `allow` predicate on
//! the logged-in [`AuthUser`], or `allow_localhost()` is explicitly enabled on
//! loopback.

use std::sync::Arc;

use axum::Json;
use axum::extract::{Path, Query, State};
use axum::http::header::{AUTHORIZATION, CACHE_CONTROL, CONTENT_TYPE, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::auth::{
    AuthUser, extract_cookie, is_loopback_host, origin_allowed, request_host, sha256,
    should_set_secure,
};
use crate::backup::{BackupConfig, BackupRecord};
use crate::cron::{Cron, CronEntryInfo};
use crate::error::RpcError;

const ADMIN_HTML: &str = include_str!("admin.html");
const ADMIN_COOKIE: &str = "ns_admin";

type AllowFn = Arc<dyn Fn(&AuthUser) -> bool + Send + Sync>;

/// Configuration for [`App::admin`](crate::App::admin).
#[derive(Clone, Default)]
pub struct Admin {
    token: Option<String>,
    allow_user: Option<AllowFn>,
    allow_localhost: bool,
}

impl Admin {
    /// Create admin config, reading `ADMIN_TOKEN` from the environment if set.
    /// Fail-closed when neither a token, an `allow` predicate, nor
    /// `allow_localhost()` authorizes the request.
    pub fn new() -> Self {
        let token = std::env::var("ADMIN_TOKEN")
            .ok()
            .filter(|s| !s.trim().is_empty());
        Self {
            token,
            allow_user: None,
            allow_localhost: false,
        }
    }

    /// Set a static admin bearer / login token explicitly.
    pub fn token(mut self, secret: impl Into<String>) -> Self {
        let s = secret.into();
        self.token = (!s.trim().is_empty()).then_some(s);
        self
    }

    /// Allow any authenticated [`AuthUser`] matching `predicate`.
    pub fn allow(mut self, predicate: impl Fn(&AuthUser) -> bool + Send + Sync + 'static) -> Self {
        self.allow_user = Some(Arc::new(predicate));
        self
    }

    /// Allow unauthenticated access when the request `Host` is loopback
    /// (`localhost`, `127.0.0.1`, `[::1]`). Intended for local development.
    pub fn allow_localhost(mut self) -> Self {
        self.allow_localhost = true;
        self
    }

    fn expected_cookie(&self) -> Option<String> {
        let token = self.token.as_deref()?;
        Some(hex_encode(&sha256(format!("ns_admin:{token}").as_bytes())))
    }

    fn is_authorized(&self, headers: &HeaderMap, user: Option<&AuthUser>) -> bool {
        if let Some(allow) = &self.allow_user
            && let Some(u) = user
            && allow(u)
        {
            return true;
        }
        if let Some(expected_token) = self.token.as_deref() {
            if let Some(auth) = headers.get(AUTHORIZATION).and_then(|v| v.to_str().ok())
                && let Some(bearer) = auth.strip_prefix("Bearer ")
                && ct_eq(bearer.trim().as_bytes(), expected_token.as_bytes())
            {
                return true;
            }
            if let Some(expected_cookie) = self.expected_cookie()
                && let Some(cookie) = extract_cookie(headers, ADMIN_COOKIE)
                && ct_eq(cookie.as_bytes(), expected_cookie.as_bytes())
            {
                return true;
            }
        }
        self.allow_localhost && request_host(headers).is_some_and(is_loopback_host)
    }
}

#[derive(Clone)]
struct AdminState {
    pool: SqlitePool,
    cron: Cron,
    backups: Option<BackupConfig>,
    config: Admin,
    started_at: std::time::Instant,
}

pub(crate) fn router(
    pool: SqlitePool,
    cron: Cron,
    backups: Option<BackupConfig>,
    config: Admin,
) -> axum::Router {
    let state = AdminState {
        pool,
        cron,
        backups,
        config,
        started_at: std::time::Instant::now(),
    };
    axum::Router::new()
        .route("/_admin", axum::routing::get(ui))
        .route("/_admin/", axum::routing::get(ui))
        .route("/_admin/api/login", axum::routing::post(login))
        .route("/_admin/api/logout", axum::routing::post(logout))
        .route("/_admin/api/overview", axum::routing::get(overview))
        .route("/_admin/api/jobs", axum::routing::get(list_jobs))
        .route(
            "/_admin/api/jobs/retry-dead",
            axum::routing::post(retry_dead),
        )
        .route(
            "/_admin/api/jobs/{id}/retry",
            axum::routing::post(retry_job),
        )
        .route(
            "/_admin/api/jobs/{id}/delete",
            axum::routing::post(delete_job),
        )
        .route("/_admin/api/cron", axum::routing::get(list_cron))
        .route(
            "/_admin/api/cron/details",
            axum::routing::get(list_cron_details),
        )
        .route(
            "/_admin/api/cron/{name}/fire",
            axum::routing::post(fire_cron),
        )
        .route("/_admin/api/users", axum::routing::get(list_users))
        .route("/_admin/api/orgs", axum::routing::get(list_orgs))
        .route(
            "/_admin/api/orgs/{id}/members",
            axum::routing::get(list_org_members),
        )
        .route("/_admin/api/files", axum::routing::get(list_files))
        .route("/_admin/api/emails", axum::routing::get(list_emails))
        .route("/_admin/api/backups", axum::routing::get(list_backups))
        .route("/_admin/api/backups/run", axum::routing::post(run_backup))
        .with_state(state)
}

async fn ui() -> Response {
    (
        [
            (CONTENT_TYPE, "text/html; charset=utf-8"),
            (CACHE_CONTROL, "no-cache"),
        ],
        ADMIN_HTML,
    )
        .into_response()
}

fn check_auth(
    st: &AdminState,
    headers: &HeaderMap,
    extensions: &axum::http::Extensions,
    is_post: bool,
) -> Result<(), RpcError> {
    if is_post && !origin_allowed(headers, &[]) {
        return Err(RpcError::forbidden("cross-origin request blocked"));
    }
    let user = extensions.get::<AuthUser>();
    if !st.config.is_authorized(headers, user) {
        return Err(RpcError::unauthorized("admin authentication required"));
    }
    Ok(())
}

#[derive(Deserialize)]
struct AdminLogin {
    token: String,
}

async fn login(
    State(st): State<AdminState>,
    headers: HeaderMap,
    Json(input): Json<AdminLogin>,
) -> Response {
    if !origin_allowed(&headers, &[]) {
        return RpcError::forbidden("cross-origin request blocked").into_response();
    }
    let Some(expected) = st.config.token.as_deref() else {
        return RpcError::unauthorized("ADMIN_TOKEN is not configured").into_response();
    };
    if !ct_eq(input.token.trim().as_bytes(), expected.as_bytes()) {
        return RpcError::unauthorized("invalid admin token").into_response();
    }
    let cookie_val = st.config.expected_cookie().unwrap();
    let secure = if should_set_secure(&headers, None) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{ADMIN_COOKIE}={cookie_val}; HttpOnly; SameSite=Lax; Path=/_admin; Max-Age=86400{secure}"
    );
    let mut res = (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        res.headers_mut().append(SET_COOKIE, hv);
    }
    res
}

async fn logout(headers: HeaderMap) -> Response {
    if !origin_allowed(&headers, &[]) {
        return RpcError::forbidden("cross-origin request blocked").into_response();
    }
    let secure = if should_set_secure(&headers, None) {
        "; Secure"
    } else {
        ""
    };
    let cookie =
        format!("{ADMIN_COOKIE}=; HttpOnly; SameSite=Lax; Path=/_admin; Max-Age=0{secure}");
    let mut res = (StatusCode::OK, Json(serde_json::json!({ "ok": true }))).into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        res.headers_mut().append(SET_COOKIE, hv);
    }
    res
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct JobCounts {
    queued: i64,
    running: i64,
    done: i64,
    dead: i64,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct Overview {
    db_size_bytes: i64,
    journal_mode: String,
    job_counts: JobCounts,
    users_count: i64,
    orgs_count: i64,
    files_count: i64,
    files_total_bytes: i64,
    emails_count: i64,
    backups_count: i64,
    last_backup_at: Option<DateTime<Utc>>,
    cron_names: Vec<&'static str>,
    cron_entries: Vec<CronEntryInfo>,
    backups_enabled: bool,
    uptime_secs: u64,
    recent_jobs: Vec<AdminJobRow>,
}

async fn overview(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<Overview>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let page_count: i64 = sqlx::query_scalar("PRAGMA page_count")
        .fetch_one(&st.pool)
        .await?;
    let page_size: i64 = sqlx::query_scalar("PRAGMA page_size")
        .fetch_one(&st.pool)
        .await?;
    let journal_mode: String = sqlx::query_scalar("PRAGMA journal_mode")
        .fetch_one(&st.pool)
        .await?;
    let (queued, running, done, dead): (i64, i64, i64, i64) = sqlx::query_as(
        "SELECT
             count(*) FILTER (WHERE status = 'queued'),
             count(*) FILTER (WHERE status = 'running'),
             count(*) FILTER (WHERE status = 'done'),
             count(*) FILTER (WHERE status = 'dead')
         FROM northstack_jobs",
    )
    .fetch_one(&st.pool)
    .await?;
    let users_count: i64 = sqlx::query_scalar("SELECT count(*) FROM northstack_users")
        .fetch_one(&st.pool)
        .await?;
    let orgs_count: i64 = sqlx::query_scalar("SELECT count(*) FROM northstack_orgs")
        .fetch_one(&st.pool)
        .await?;
    let (files_count, files_total_bytes): (i64, i64) =
        sqlx::query_as("SELECT count(*), COALESCE(sum(size_bytes), 0) FROM northstack_files")
            .fetch_one(&st.pool)
            .await?;
    let emails_count: i64 = sqlx::query_scalar("SELECT count(*) FROM northstack_emails")
        .fetch_one(&st.pool)
        .await?;
    let backups_count: i64 = sqlx::query_scalar("SELECT count(*) FROM northstack_backups")
        .fetch_one(&st.pool)
        .await?;
    let last_backup_at: Option<DateTime<Utc>> = sqlx::query_scalar(
        "SELECT created_at FROM northstack_backups WHERE status = 'ok' ORDER BY id DESC LIMIT 1",
    )
    .fetch_optional(&st.pool)
    .await?;
    let recent_jobs: Vec<AdminJobRow> = sqlx::query_as(
        "SELECT id, kind, payload, status, attempts, max_attempts, run_at, last_error, created_at, finished_at
         FROM northstack_jobs
         ORDER BY CASE status WHEN 'dead' THEN 0 WHEN 'running' THEN 1 WHEN 'queued' THEN 2 ELSE 3 END, id DESC
         LIMIT 8",
    )
    .fetch_all(&st.pool)
    .await?;

    Ok(Json(Overview {
        db_size_bytes: page_count * page_size,
        journal_mode,
        job_counts: JobCounts {
            queued,
            running,
            done,
            dead,
        },
        users_count,
        orgs_count,
        files_count,
        files_total_bytes,
        emails_count,
        backups_count,
        last_backup_at,
        cron_names: st.cron.names(),
        cron_entries: st.cron.entries_info(),
        backups_enabled: st.backups.is_some(),
        uptime_secs: st.started_at.elapsed().as_secs(),
        recent_jobs,
    }))
}

#[derive(Deserialize)]
struct JobsQuery {
    status: Option<String>,
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
struct AdminJobRow {
    id: i64,
    kind: String,
    payload: String,
    status: String,
    attempts: i32,
    max_attempts: i32,
    run_at: String,
    last_error: Option<String>,
    created_at: String,
    finished_at: Option<String>,
}

async fn list_jobs(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Query(q): Query<JobsQuery>,
) -> Result<Json<Vec<AdminJobRow>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let status = q.status.as_deref().filter(|s| *s != "all" && !s.is_empty());
    let rows: Vec<AdminJobRow> = sqlx::query_as(
        "SELECT id, kind, payload, status, attempts, max_attempts, run_at, last_error, created_at, finished_at
         FROM northstack_jobs
         WHERE ($1 IS NULL OR status = $1)
         ORDER BY id DESC
         LIMIT 100",
    )
    .bind(status)
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(rows))
}

async fn retry_job(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, RpcError> {
    check_auth(&st, &headers, &extensions, true)?;
    let res = sqlx::query(
        "UPDATE northstack_jobs
         SET status = 'queued', attempts = 0, locked_until = NULL, last_error = NULL,
             finished_at = NULL,
             run_at = strftime('%Y-%m-%dT%H:%M:%f+00:00'),
             updated_at = strftime('%Y-%m-%dT%H:%M:%f+00:00')
         WHERE id = $1 AND status <> 'running'",
    )
    .bind(id)
    .execute(&st.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Err(RpcError::not_found("job not found or currently running"));
    }
    crate::jobs::wake_workers();
    Ok(Json(serde_json::json!({ "retried": 1 })))
}

async fn retry_dead(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<serde_json::Value>, RpcError> {
    check_auth(&st, &headers, &extensions, true)?;
    let res = sqlx::query(
        "UPDATE northstack_jobs
         SET status = 'queued', attempts = 0, locked_until = NULL, last_error = NULL,
             finished_at = NULL,
             run_at = strftime('%Y-%m-%dT%H:%M:%f+00:00'),
             updated_at = strftime('%Y-%m-%dT%H:%M:%f+00:00')
         WHERE status = 'dead'",
    )
    .execute(&st.pool)
    .await?;
    if res.rows_affected() > 0 {
        crate::jobs::wake_workers();
    }
    Ok(Json(serde_json::json!({ "retried": res.rows_affected() })))
}

async fn delete_job(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, RpcError> {
    check_auth(&st, &headers, &extensions, true)?;
    let res = sqlx::query("DELETE FROM northstack_jobs WHERE id = $1")
        .bind(id)
        .execute(&st.pool)
        .await?;
    Ok(Json(
        serde_json::json!({ "deleted": res.rows_affected() > 0 }),
    ))
}

async fn list_cron(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<Vec<&'static str>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    Ok(Json(st.cron.names()))
}

async fn list_cron_details(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<Vec<CronEntryInfo>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    Ok(Json(st.cron.entries_info()))
}

async fn fire_cron(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(name): Path<String>,
) -> Result<Json<serde_json::Value>, RpcError> {
    check_auth(&st, &headers, &extensions, true)?;
    let enqueued = st
        .cron
        .fire(&st.pool, &name, Utc::now())
        .await
        .map_err(|e| RpcError::not_found(e.to_string()))?;
    Ok(Json(serde_json::json!({ "enqueued": enqueued })))
}

async fn list_users(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<Vec<AuthUser>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let users: Vec<AuthUser> = sqlx::query_as(
        "SELECT id, email, name, created_at
         FROM northstack_users
         ORDER BY created_at DESC
         LIMIT 200",
    )
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(users))
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
struct AdminOrgRow {
    id: Uuid,
    name: String,
    slug: String,
    member_count: i64,
    created_at: DateTime<Utc>,
}

async fn list_orgs(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<Vec<AdminOrgRow>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let orgs: Vec<AdminOrgRow> = sqlx::query_as(
        "SELECT o.id, o.name, o.slug,
                (SELECT count(*) FROM northstack_org_members m WHERE m.org_id = o.id) AS member_count,
                o.created_at
         FROM northstack_orgs o
         ORDER BY o.created_at DESC
         LIMIT 200",
    )
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(orgs))
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
struct AdminOrgMemberRow {
    user_id: Uuid,
    email: String,
    name: String,
    role: String,
    created_at: DateTime<Utc>,
}

async fn list_org_members(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(org_id): Path<Uuid>,
) -> Result<Json<Vec<AdminOrgMemberRow>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let members: Vec<AdminOrgMemberRow> = sqlx::query_as(
        "SELECT u.id AS user_id, u.email, u.name, m.role, m.created_at
         FROM northstack_org_members m
         JOIN northstack_users u ON u.id = m.user_id
         WHERE m.org_id = $1
         ORDER BY CASE m.role WHEN 'owner' THEN 0 WHEN 'admin' THEN 1 ELSE 2 END, u.email ASC",
    )
    .bind(org_id)
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(members))
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
struct AdminFileRow {
    id: Uuid,
    filename: String,
    content_type: String,
    size_bytes: i64,
    public: bool,
    uploaded_by: Option<Uuid>,
    uploader_email: Option<String>,
    org_id: Option<Uuid>,
    org_name: Option<String>,
    created_at: DateTime<Utc>,
}

async fn list_files(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<Vec<AdminFileRow>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let files: Vec<AdminFileRow> = sqlx::query_as(
        "SELECT f.id, f.filename, f.content_type, f.size_bytes, f.public,
                f.uploaded_by, u.email AS uploader_email,
                f.org_id, o.name AS org_name,
                f.created_at
         FROM northstack_files f
         LEFT JOIN northstack_users u ON u.id = f.uploaded_by
         LEFT JOIN northstack_orgs o ON o.id = f.org_id
         ORDER BY f.created_at DESC
         LIMIT 200",
    )
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(files))
}

async fn list_emails(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<Vec<crate::mail::SentEmail>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    Ok(Json(crate::mail::sent_limit(&st.pool, 100).await?))
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminBackupsResponse {
    enabled: bool,
    history: Vec<BackupRecord>,
}

async fn list_backups(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<AdminBackupsResponse>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let history = crate::backup::history(&st.pool, 50).await?;
    Ok(Json(AdminBackupsResponse {
        enabled: st.backups.is_some(),
        history,
    }))
}

async fn run_backup(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<BackupRecord>, RpcError> {
    check_auth(&st, &headers, &extensions, true)?;
    let cfg = st
        .backups
        .as_ref()
        .ok_or_else(|| RpcError::bad_request("backups are not configured on App"))?;
    let rec = crate::backup::run(&st.pool, cfg).await?;
    Ok(Json(rec))
}

fn ct_eq(a: &[u8], b: &[u8]) -> bool {
    if a.len() != b.len() {
        return false;
    }
    let mut diff = 0u8;
    for (&x, &y) in a.iter().zip(b.iter()) {
        diff |= x ^ y;
    }
    diff == 0
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}
