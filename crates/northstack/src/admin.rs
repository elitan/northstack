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
use axum::http::header::{
    AUTHORIZATION, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_TYPE, HeaderName, SET_COOKIE,
};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sqlx::{Row, SqlitePool, TypeInfo, ValueRef};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::auth::{
    Auth, AuthUser, create_session, extract_cookie, hash_password, is_loopback_host,
    normalize_email, origin_allowed, request_host, sha256, should_set_secure, validate_password,
};
use crate::backup::{BackupConfig, BackupRecord};
use crate::cleanup::delete_in_batches;
use crate::cron::{Cron, CronEntryInfo};
use crate::error::RpcError;
use crate::files::Files;
use crate::orgs::OrgRole;

const ADMIN_HTML: &str = include_str!("admin.html");
const ADMIN_COOKIE: &str = "ns_admin";
/// Takes as long as the backup does, so it has no request timeout.
pub(crate) const RUN_BACKUP: &str = "/_admin/api/backups/run";
const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");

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
    auth: Option<Auth>,
    files: Option<Files>,
    config: Admin,
    started_at: std::time::Instant,
    shutdown: CancellationToken,
}

pub(crate) fn router(
    pool: SqlitePool,
    cron: Cron,
    backups: Option<BackupConfig>,
    auth: Option<Auth>,
    files: Option<Files>,
    config: Admin,
    shutdown: CancellationToken,
) -> axum::Router {
    let state = AdminState {
        pool,
        cron,
        backups,
        auth,
        files,
        config,
        started_at: std::time::Instant::now(),
        shutdown,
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
        .route("/_admin/api/jobs/purge", axum::routing::post(purge_jobs))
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
        .route(
            "/_admin/api/users",
            axum::routing::get(list_users).post(create_user),
        )
        .route("/_admin/api/users/{id}", axum::routing::get(get_user))
        .route(
            "/_admin/api/users/{id}/update",
            axum::routing::post(update_user),
        )
        .route(
            "/_admin/api/users/{id}/password",
            axum::routing::post(set_user_password),
        )
        .route(
            "/_admin/api/users/{id}/block",
            axum::routing::post(block_user),
        )
        .route(
            "/_admin/api/users/{id}/unblock",
            axum::routing::post(unblock_user),
        )
        .route(
            "/_admin/api/users/{id}/revoke-sessions",
            axum::routing::post(revoke_user_sessions),
        )
        .route(
            "/_admin/api/users/{id}/impersonate",
            axum::routing::post(impersonate_user),
        )
        .route(
            "/_admin/api/users/{id}/delete",
            axum::routing::post(delete_user),
        )
        .route(
            "/_admin/api/orgs",
            axum::routing::get(list_orgs).post(create_org),
        )
        .route(
            "/_admin/api/orgs/{id}/update",
            axum::routing::post(update_org),
        )
        .route(
            "/_admin/api/orgs/{id}/delete",
            axum::routing::post(delete_org),
        )
        .route(
            "/_admin/api/orgs/{id}/members",
            axum::routing::get(list_org_members).post(add_org_member),
        )
        .route(
            "/_admin/api/orgs/{id}/members/{user_id}/role",
            axum::routing::post(update_org_member_role),
        )
        .route(
            "/_admin/api/orgs/{id}/members/{user_id}/remove",
            axum::routing::post(remove_org_member),
        )
        .route(
            "/_admin/api/orgs/{id}/invites",
            axum::routing::get(list_org_invites),
        )
        .route(
            "/_admin/api/orgs/{id}/invites/{hash}/revoke",
            axum::routing::post(revoke_org_invite),
        )
        .route("/_admin/api/files", axum::routing::get(list_files))
        .route(
            "/_admin/api/files/{id}/visibility",
            axum::routing::post(update_file_visibility),
        )
        .route(
            "/_admin/api/files/{id}/delete",
            axum::routing::post(delete_file),
        )
        .route("/_admin/api/emails", axum::routing::get(list_emails))
        .route(
            "/_admin/api/emails/clear",
            axum::routing::post(clear_emails),
        )
        .route("/_admin/api/backups", axum::routing::get(list_backups))
        .route(RUN_BACKUP, axum::routing::post(run_backup))
        .route(
            "/_admin/api/backups/{id}/download",
            axum::routing::get(download_backup),
        )
        .route("/_admin/api/db/tables", axum::routing::get(list_db_tables))
        .route(
            "/_admin/api/db/tables/{name}",
            axum::routing::get(query_db_table),
        )
        .route("/_admin/api/audit", axum::routing::get(list_audit))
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
) -> Result<String, RpcError> {
    if is_post && !origin_allowed(headers, &[]) {
        return Err(RpcError::forbidden("cross-origin request blocked"));
    }
    let user = extensions.get::<AuthUser>();
    if !st.config.is_authorized(headers, user) {
        return Err(RpcError::unauthorized("admin authentication required"));
    }
    let actor = if let Some(u) = user {
        u.email.clone()
    } else if st.config.token.is_some()
        && (headers.get(AUTHORIZATION).is_some() || extract_cookie(headers, ADMIN_COOKIE).is_some())
    {
        "admin-token".to_string()
    } else {
        "localhost".to_string()
    };
    Ok(actor)
}

async fn record_audit(
    pool: &SqlitePool,
    actor: &str,
    action: &str,
    target_type: &str,
    target_id: &str,
    detail: &str,
) {
    if let Err(err) = sqlx::query(
        "INSERT INTO northstack_admin_audit (actor, action, target_type, target_id, detail)
         VALUES ($1, $2, $3, $4, $5)",
    )
    .bind(actor)
    .bind(action)
    .bind(target_type)
    .bind(target_id)
    .bind(detail)
    .execute(pool)
    .await
    {
        tracing::warn!(error = %err, action, "failed to record admin audit log entry");
    }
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
    audit_count: i64,
    last_backup_at: Option<DateTime<Utc>>,
    cron_names: Vec<&'static str>,
    cron_entries: Vec<CronEntryInfo>,
    backups_enabled: bool,
    can_logout: bool,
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
    let audit_count: i64 = sqlx::query_scalar("SELECT count(*) FROM northstack_admin_audit")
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
    let can_logout = st.config.token.is_some() && extract_cookie(&headers, ADMIN_COOKIE).is_some();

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
        audit_count,
        last_backup_at,
        cron_names: st.cron.names(),
        cron_entries: st.cron.entries_info(),
        backups_enabled: st.backups.is_some(),
        can_logout,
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

/// Few jobs run at once, so their own index finds them without reading the
/// whole table. SQLite only uses it when the query names the status.
const LIST_RUNNING_JOBS: &str = "SELECT id, kind, payload, status, attempts, max_attempts, run_at, last_error, created_at, finished_at
    FROM northstack_jobs INDEXED BY northstack_jobs_expired
    WHERE status = 'running'
    ORDER BY id DESC
    LIMIT 100";

async fn list_jobs(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Query(q): Query<JobsQuery>,
) -> Result<Json<Vec<AdminJobRow>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let status = q.status.as_deref().filter(|s| *s != "all" && !s.is_empty());
    if status == Some("running") {
        let rows = sqlx::query_as(LIST_RUNNING_JOBS)
            .fetch_all(&st.pool)
            .await?;
        return Ok(Json(rows));
    }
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
    let actor = check_auth(&st, &headers, &extensions, true)?;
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
    record_audit(&st.pool, &actor, "job.retry", "job", &id.to_string(), "").await;
    Ok(Json(serde_json::json!({ "retried": 1 })))
}

async fn retry_dead(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<serde_json::Value>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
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
        record_audit(
            &st.pool,
            &actor,
            "job.retry_dead",
            "job",
            "dead",
            &format!("retried {}", res.rows_affected()),
        )
        .await;
    }
    Ok(Json(serde_json::json!({ "retried": res.rows_affected() })))
}

#[derive(Deserialize)]
struct PurgeJobsInput {
    status: String,
}

async fn purge_jobs(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(input): Json<PurgeJobsInput>,
) -> Result<Json<serde_json::Value>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let (status, filter) = match input.status.trim() {
        "done" => ("done", "status = 'done'"),
        "dead" => ("dead", "status = 'dead'"),
        _ => return Err(RpcError::bad_request("status must be 'done' or 'dead'")),
    };
    // In its own task: a large purge can outlive the request timeout, and must
    // still finish and be audited.
    let purge = tokio::spawn(async move {
        let deleted = delete_in_batches(&st.pool, "northstack_jobs", filter, &st.shutdown).await?;
        if deleted > 0 {
            record_audit(
                &st.pool,
                &actor,
                "job.purge",
                "job",
                status,
                &format!("deleted {deleted} {status} jobs"),
            )
            .await;
        }
        Ok::<_, RpcError>(deleted)
    });
    let deleted = purge.await.map_err(RpcError::internal)??;
    Ok(Json(serde_json::json!({ "deleted": deleted })))
}

async fn delete_job(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<i64>,
) -> Result<Json<serde_json::Value>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let res = sqlx::query("DELETE FROM northstack_jobs WHERE id = $1")
        .bind(id)
        .execute(&st.pool)
        .await?;
    if res.rows_affected() > 0 {
        record_audit(&st.pool, &actor, "job.delete", "job", &id.to_string(), "").await;
    }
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
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let enqueued = st
        .cron
        .fire(&st.pool, &name, Utc::now())
        .await
        .map_err(|e| RpcError::not_found(e.to_string()))?;
    record_audit(
        &st.pool,
        &actor,
        "cron.fire",
        "cron",
        &name,
        if enqueued {
            "enqueued"
        } else {
            "already queued"
        },
    )
    .await;
    Ok(Json(serde_json::json!({ "enqueued": enqueued })))
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
struct AdminUserRow {
    id: Uuid,
    email: String,
    name: String,
    blocked_at: Option<DateTime<Utc>>,
    blocked_reason: Option<String>,
    session_count: i64,
    org_count: i64,
    created_at: DateTime<Utc>,
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
struct AdminUserOrgRow {
    org_id: Uuid,
    org_name: String,
    org_slug: String,
    role: String,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct AdminUserDetail {
    user: AdminUserRow,
    files_count: i64,
    orgs: Vec<AdminUserOrgRow>,
    oauth_providers: Vec<String>,
    can_impersonate: bool,
}

async fn fetch_admin_user(pool: &SqlitePool, id: Uuid) -> sqlx::Result<Option<AdminUserRow>> {
    sqlx::query_as(
        "SELECT u.id, u.email, u.name, u.blocked_at, u.blocked_reason,
                (SELECT count(*) FROM northstack_sessions s
                 WHERE s.user_id = u.id
                   AND s.expires_at > strftime('%Y-%m-%dT%H:%M:%f+00:00')) AS session_count,
                (SELECT count(*) FROM northstack_org_members m WHERE m.user_id = u.id) AS org_count,
                u.created_at
         FROM northstack_users u
         WHERE u.id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

const LIST_USERS: &str = "SELECT u.id, u.email, u.name, u.blocked_at, u.blocked_reason,
           (SELECT count(*) FROM northstack_sessions s
            WHERE s.user_id = u.id
              AND s.expires_at > strftime('%Y-%m-%dT%H:%M:%f+00:00')) AS session_count,
           (SELECT count(*) FROM northstack_org_members m WHERE m.user_id = u.id) AS org_count,
           u.created_at
    FROM northstack_users u
    ORDER BY u.created_at DESC
    LIMIT 200";

async fn list_users(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<Vec<AdminUserRow>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let users: Vec<AdminUserRow> = sqlx::query_as(LIST_USERS).fetch_all(&st.pool).await?;
    Ok(Json(users))
}

async fn get_user(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<Uuid>,
) -> Result<Json<AdminUserDetail>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let user = fetch_admin_user(&st.pool, id)
        .await?
        .ok_or_else(|| RpcError::not_found("user not found"))?;
    let files_count: i64 =
        sqlx::query_scalar("SELECT count(*) FROM northstack_files WHERE uploaded_by = $1")
            .bind(id)
            .fetch_one(&st.pool)
            .await?;
    let orgs: Vec<AdminUserOrgRow> = sqlx::query_as(
        "SELECT o.id AS org_id, o.name AS org_name, o.slug AS org_slug, m.role
         FROM northstack_org_members m
         JOIN northstack_orgs o ON o.id = m.org_id
         WHERE m.user_id = $1
         ORDER BY o.name ASC",
    )
    .bind(id)
    .fetch_all(&st.pool)
    .await?;
    let oauth_providers: Vec<String> = sqlx::query_scalar(
        "SELECT provider FROM northstack_accounts WHERE user_id = $1 ORDER BY provider ASC",
    )
    .bind(id)
    .fetch_all(&st.pool)
    .await?;
    let can_impersonate = st.auth.is_some() && user.blocked_at.is_none();
    Ok(Json(AdminUserDetail {
        user,
        files_count,
        orgs,
        oauth_providers,
        can_impersonate,
    }))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateUserInput {
    email: String,
    #[serde(default)]
    name: String,
    #[serde(default)]
    password: Option<String>,
    #[serde(default)]
    org_id: Option<Uuid>,
    #[serde(default = "default_member_role")]
    role: OrgRole,
}

async fn create_user(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(input): Json<CreateUserInput>,
) -> Result<Json<AdminUserRow>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let email = normalize_email(&input.email)?;
    let name = input.name.trim().to_string();
    if name.len() > 200 {
        return Err(RpcError::bad_request("name is too long"));
    }
    let password_hash = match input.password.as_deref() {
        Some(pw) if !pw.is_empty() => {
            validate_password(pw)?;
            hash_password(pw.to_string()).await?
        }
        _ => String::new(),
    };

    let id = Uuid::now_v7();
    let mut tx = crate::db::begin(&st.pool).await?;
    sqlx::query(
        "INSERT INTO northstack_users (id, email, name, password_hash)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(id)
    .bind(&email)
    .bind(&name)
    .bind(&password_hash)
    .execute(&mut *tx)
    .await?;

    if let Some(org_id) = input.org_id {
        let org_exists: bool =
            sqlx::query_scalar("SELECT EXISTS(SELECT 1 FROM northstack_orgs WHERE id = $1)")
                .bind(org_id)
                .fetch_one(&mut *tx)
                .await?;
        if !org_exists {
            return Err(RpcError::not_found("organization not found"));
        }
        sqlx::query(
            "INSERT INTO northstack_org_members (org_id, user_id, role)
             VALUES ($1, $2, $3)",
        )
        .bind(org_id)
        .bind(id)
        .bind(input.role)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    record_audit(
        &st.pool,
        &actor,
        "user.create",
        "user",
        &id.to_string(),
        &email,
    )
    .await;
    let user = fetch_admin_user(&st.pool, id)
        .await?
        .ok_or_else(|| RpcError::not_found("user not found"))?;
    Ok(Json(user))
}

#[derive(Deserialize)]
struct UpdateUserInput {
    email: String,
    name: String,
}

async fn update_user(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<Uuid>,
    Json(input): Json<UpdateUserInput>,
) -> Result<Json<AdminUserRow>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let email = normalize_email(&input.email)?;
    let name = input.name.trim().to_string();
    if name.len() > 200 {
        return Err(RpcError::bad_request("name is too long"));
    }
    let res = sqlx::query("UPDATE northstack_users SET email = $2, name = $3 WHERE id = $1")
        .bind(id)
        .bind(&email)
        .bind(&name)
        .execute(&st.pool)
        .await?;
    if res.rows_affected() == 0 {
        return Err(RpcError::not_found("user not found"));
    }
    record_audit(
        &st.pool,
        &actor,
        "user.update",
        "user",
        &id.to_string(),
        &email,
    )
    .await;
    let user = fetch_admin_user(&st.pool, id)
        .await?
        .ok_or_else(|| RpcError::not_found("user not found"))?;
    Ok(Json(user))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct SetPasswordInput {
    password: String,
    #[serde(default = "default_true")]
    revoke_sessions: bool,
}

fn default_true() -> bool {
    true
}

async fn set_user_password(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<Uuid>,
    Json(input): Json<SetPasswordInput>,
) -> Result<Json<serde_json::Value>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    validate_password(&input.password)?;
    let password_hash = hash_password(input.password).await?;
    let mut tx = crate::db::begin(&st.pool).await?;
    let res = sqlx::query("UPDATE northstack_users SET password_hash = $2 WHERE id = $1")
        .bind(id)
        .bind(&password_hash)
        .execute(&mut *tx)
        .await?;
    if res.rows_affected() == 0 {
        return Err(RpcError::not_found("user not found"));
    }
    let revoked = if input.revoke_sessions {
        sqlx::query("DELETE FROM northstack_sessions WHERE user_id = $1")
            .bind(id)
            .execute(&mut *tx)
            .await?
            .rows_affected()
    } else {
        0
    };
    tx.commit().await?;
    record_audit(
        &st.pool,
        &actor,
        "user.password",
        "user",
        &id.to_string(),
        if input.revoke_sessions {
            "updated password & revoked sessions"
        } else {
            "updated password"
        },
    )
    .await;
    Ok(Json(serde_json::json!({ "ok": true, "revoked": revoked })))
}

#[derive(Deserialize, Default)]
struct BlockUserInput {
    #[serde(default)]
    reason: Option<String>,
}

async fn block_user(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<Uuid>,
    body: Option<Json<BlockUserInput>>,
) -> Result<Json<AdminUserRow>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let reason = body
        .and_then(|Json(b)| b.reason)
        .map(|s| s.trim().to_string())
        .filter(|s| !s.is_empty());
    let mut tx = crate::db::begin(&st.pool).await?;
    let res = sqlx::query(
        "UPDATE northstack_users
         SET blocked_at = strftime('%Y-%m-%dT%H:%M:%f+00:00'),
             blocked_reason = $2
         WHERE id = $1",
    )
    .bind(id)
    .bind(&reason)
    .execute(&mut *tx)
    .await?;
    if res.rows_affected() == 0 {
        return Err(RpcError::not_found("user not found"));
    }
    sqlx::query("DELETE FROM northstack_sessions WHERE user_id = $1")
        .bind(id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;
    record_audit(
        &st.pool,
        &actor,
        "user.block",
        "user",
        &id.to_string(),
        reason.as_deref().unwrap_or(""),
    )
    .await;
    let user = fetch_admin_user(&st.pool, id)
        .await?
        .ok_or_else(|| RpcError::not_found("user not found"))?;
    Ok(Json(user))
}

async fn unblock_user(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<Uuid>,
) -> Result<Json<AdminUserRow>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let res = sqlx::query(
        "UPDATE northstack_users SET blocked_at = NULL, blocked_reason = NULL WHERE id = $1",
    )
    .bind(id)
    .execute(&st.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Err(RpcError::not_found("user not found"));
    }
    record_audit(
        &st.pool,
        &actor,
        "user.unblock",
        "user",
        &id.to_string(),
        "",
    )
    .await;
    let user = fetch_admin_user(&st.pool, id)
        .await?
        .ok_or_else(|| RpcError::not_found("user not found"))?;
    Ok(Json(user))
}

async fn revoke_user_sessions(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let res = sqlx::query("DELETE FROM northstack_sessions WHERE user_id = $1")
        .bind(id)
        .execute(&st.pool)
        .await?;
    record_audit(
        &st.pool,
        &actor,
        "user.revoke_sessions",
        "user",
        &id.to_string(),
        &format!("revoked {}", res.rows_affected()),
    )
    .await;
    Ok(Json(serde_json::json!({ "revoked": res.rows_affected() })))
}

async fn impersonate_user(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<Uuid>,
) -> Response {
    let actor = match check_auth(&st, &headers, &extensions, true) {
        Ok(a) => a,
        Err(e) => return e.into_response(),
    };
    let Some(auth) = st.auth.as_ref() else {
        return RpcError::bad_request("App::auth is not enabled").into_response();
    };
    let user = match fetch_admin_user(&st.pool, id).await {
        Ok(Some(u)) => u,
        Ok(None) => return RpcError::not_found("user not found").into_response(),
        Err(e) => return RpcError::internal(e).into_response(),
    };
    if user.blocked_at.is_some() {
        return RpcError::forbidden("cannot impersonate a blocked user").into_response();
    }
    let active_org_id = if auth.organizations_enabled() {
        match crate::orgs::first_org_for_user(&st.pool, user.id).await {
            Ok(o) => o.map(|x| x.id),
            Err(e) => return RpcError::internal(e).into_response(),
        }
    } else {
        None
    };
    let ttl = std::time::Duration::from_secs(3600);
    let token = match create_session(&st.pool, user.id, active_org_id, ttl).await {
        Ok(t) => t,
        Err(e) => return RpcError::internal(e).into_response(),
    };
    record_audit(
        &st.pool,
        &actor,
        "user.impersonate",
        "user",
        &user.id.to_string(),
        &user.email,
    )
    .await;
    let secure = if should_set_secure(&headers, None) {
        "; Secure"
    } else {
        ""
    };
    let cookie = format!(
        "{}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}{secure}",
        auth.cookie_name(),
        ttl.as_secs()
    );
    let mut res = (
        StatusCode::OK,
        Json(serde_json::json!({
            "ok": true,
            "userId": user.id,
            "email": user.email,
            "redirectUrl": "/",
            "expiresInSecs": ttl.as_secs()
        })),
    )
        .into_response();
    if let Ok(hv) = HeaderValue::from_str(&cookie) {
        res.headers_mut().append(SET_COOKIE, hv);
    }
    res
}

async fn delete_user(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let email: Option<String> =
        sqlx::query_scalar("SELECT email FROM northstack_users WHERE id = $1")
            .bind(id)
            .fetch_optional(&st.pool)
            .await?;
    let res = sqlx::query("DELETE FROM northstack_users WHERE id = $1")
        .bind(id)
        .execute(&st.pool)
        .await?;
    if res.rows_affected() == 0 {
        return Err(RpcError::not_found("user not found"));
    }
    record_audit(
        &st.pool,
        &actor,
        "user.delete",
        "user",
        &id.to_string(),
        email.as_deref().unwrap_or(""),
    )
    .await;
    Ok(Json(serde_json::json!({ "deleted": true })))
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

async fn fetch_admin_org(pool: &SqlitePool, id: Uuid) -> sqlx::Result<Option<AdminOrgRow>> {
    sqlx::query_as(
        "SELECT o.id, o.name, o.slug,
                (SELECT count(*) FROM northstack_org_members m WHERE m.org_id = o.id) AS member_count,
                o.created_at
         FROM northstack_orgs o
         WHERE o.id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

const LIST_ORGS: &str = "SELECT o.id, o.name, o.slug,
           (SELECT count(*) FROM northstack_org_members m WHERE m.org_id = o.id) AS member_count,
           o.created_at
    FROM northstack_orgs o
    ORDER BY o.created_at DESC
    LIMIT 200";

async fn list_orgs(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<Vec<AdminOrgRow>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let orgs: Vec<AdminOrgRow> = sqlx::query_as(LIST_ORGS).fetch_all(&st.pool).await?;
    Ok(Json(orgs))
}

#[derive(Deserialize)]
#[serde(rename_all = "camelCase")]
struct CreateOrgInput {
    name: String,
    #[serde(default)]
    slug: Option<String>,
    #[serde(default)]
    owner_email: Option<String>,
}

async fn create_org(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Json(input): Json<CreateOrgInput>,
) -> Result<Json<AdminOrgRow>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let name = input.name.trim().to_string();
    if name.is_empty() || name.len() > 120 {
        return Err(RpcError::bad_request(
            "organization name must be 1..=120 chars",
        ));
    }
    let raw_slug = input
        .slug
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
        .unwrap_or(&name);
    let slug = sanitize_slug(raw_slug);
    if slug.is_empty() || slug.len() > 80 {
        return Err(RpcError::bad_request(
            "slug must contain alphanumeric characters",
        ));
    }
    let owner_email = match input
        .owner_email
        .as_deref()
        .map(str::trim)
        .filter(|s| !s.is_empty())
    {
        Some(raw) => Some(normalize_email(raw)?),
        None => None,
    };

    let id = Uuid::now_v7();
    let mut tx = crate::db::begin(&st.pool).await?;
    sqlx::query("INSERT INTO northstack_orgs (id, name, slug) VALUES ($1, $2, $3)")
        .bind(id)
        .bind(&name)
        .bind(&slug)
        .execute(&mut *tx)
        .await?;

    if let Some(email) = owner_email {
        let user_id: Option<Uuid> =
            sqlx::query_scalar("SELECT id FROM northstack_users WHERE email = $1")
                .bind(&email)
                .fetch_optional(&mut *tx)
                .await?;
        let user_id =
            user_id.ok_or_else(|| RpcError::not_found("owner user not found with that email"))?;
        sqlx::query(
            "INSERT INTO northstack_org_members (org_id, user_id, role)
             VALUES ($1, $2, 'owner')",
        )
        .bind(id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    }

    tx.commit().await?;
    record_audit(
        &st.pool,
        &actor,
        "org.create",
        "org",
        &id.to_string(),
        &format!("{name} (/{slug})"),
    )
    .await;
    let org = fetch_admin_org(&st.pool, id)
        .await?
        .ok_or_else(|| RpcError::not_found("organization not found"))?;
    Ok(Json(org))
}

#[derive(Deserialize)]
struct UpdateOrgInput {
    name: String,
    slug: String,
}

async fn update_org(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<Uuid>,
    Json(input): Json<UpdateOrgInput>,
) -> Result<Json<AdminOrgRow>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let name = input.name.trim().to_string();
    if name.is_empty() || name.len() > 120 {
        return Err(RpcError::bad_request(
            "organization name must be 1..=120 chars",
        ));
    }
    let slug = sanitize_slug(&input.slug);
    if slug.is_empty() || slug.len() > 80 {
        return Err(RpcError::bad_request(
            "slug must contain alphanumeric characters",
        ));
    }
    let res = sqlx::query("UPDATE northstack_orgs SET name = $2, slug = $3 WHERE id = $1")
        .bind(id)
        .bind(&name)
        .bind(&slug)
        .execute(&st.pool)
        .await?;
    if res.rows_affected() == 0 {
        return Err(RpcError::not_found("organization not found"));
    }
    record_audit(
        &st.pool,
        &actor,
        "org.update",
        "org",
        &id.to_string(),
        &format!("{name} (/{slug})"),
    )
    .await;
    let org = fetch_admin_org(&st.pool, id)
        .await?
        .ok_or_else(|| RpcError::not_found("organization not found"))?;
    Ok(Json(org))
}

async fn delete_org(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let slug: Option<String> = sqlx::query_scalar("SELECT slug FROM northstack_orgs WHERE id = $1")
        .bind(id)
        .fetch_optional(&st.pool)
        .await?;
    let res = sqlx::query("DELETE FROM northstack_orgs WHERE id = $1")
        .bind(id)
        .execute(&st.pool)
        .await?;
    if res.rows_affected() == 0 {
        return Err(RpcError::not_found("organization not found"));
    }
    record_audit(
        &st.pool,
        &actor,
        "org.delete",
        "org",
        &id.to_string(),
        slug.as_deref().unwrap_or(""),
    )
    .await;
    Ok(Json(serde_json::json!({ "deleted": true })))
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

#[derive(Deserialize)]
struct AddOrgMemberInput {
    email: String,
    #[serde(default = "default_member_role")]
    role: OrgRole,
}

fn default_member_role() -> OrgRole {
    OrgRole::Member
}

async fn add_org_member(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(org_id): Path<Uuid>,
    Json(input): Json<AddOrgMemberInput>,
) -> Result<Json<AdminOrgMemberRow>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let email = normalize_email(&input.email)?;
    let user_id: Uuid = sqlx::query_scalar("SELECT id FROM northstack_users WHERE email = $1")
        .bind(&email)
        .fetch_optional(&st.pool)
        .await?
        .ok_or_else(|| RpcError::not_found("no user with that email"))?;
    sqlx::query("INSERT INTO northstack_org_members (org_id, user_id, role) VALUES ($1, $2, $3)")
        .bind(org_id)
        .bind(user_id)
        .bind(input.role)
        .execute(&st.pool)
        .await?;
    record_audit(
        &st.pool,
        &actor,
        "org.member.add",
        "org",
        &org_id.to_string(),
        &format!("{email} ({:?})", input.role),
    )
    .await;
    let row: AdminOrgMemberRow = sqlx::query_as(
        "SELECT u.id AS user_id, u.email, u.name, m.role, m.created_at
         FROM northstack_org_members m
         JOIN northstack_users u ON u.id = m.user_id
         WHERE m.org_id = $1 AND m.user_id = $2",
    )
    .bind(org_id)
    .bind(user_id)
    .fetch_one(&st.pool)
    .await?;
    Ok(Json(row))
}

#[derive(Deserialize)]
struct UpdateRoleInput {
    role: OrgRole,
}

async fn update_org_member_role(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path((org_id, user_id)): Path<(Uuid, Uuid)>,
    Json(input): Json<UpdateRoleInput>,
) -> Result<Json<serde_json::Value>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let res = sqlx::query(
        "UPDATE northstack_org_members SET role = $3 WHERE org_id = $1 AND user_id = $2",
    )
    .bind(org_id)
    .bind(user_id)
    .bind(input.role)
    .execute(&st.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Err(RpcError::not_found("membership not found"));
    }
    record_audit(
        &st.pool,
        &actor,
        "org.member.role",
        "org",
        &org_id.to_string(),
        &format!("{user_id} -> {:?}", input.role),
    )
    .await;
    Ok(Json(serde_json::json!({ "role": input.role })))
}

async fn remove_org_member(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path((org_id, user_id)): Path<(Uuid, Uuid)>,
) -> Result<Json<serde_json::Value>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let mut tx = crate::db::begin(&st.pool).await?;
    let res = sqlx::query("DELETE FROM northstack_org_members WHERE org_id = $1 AND user_id = $2")
        .bind(org_id)
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    if res.rows_affected() == 0 {
        return Err(RpcError::not_found("membership not found"));
    }
    crate::orgs::leave_active_org(&mut *tx, user_id, org_id).await?;
    tx.commit().await?;
    record_audit(
        &st.pool,
        &actor,
        "org.member.remove",
        "org",
        &org_id.to_string(),
        &user_id.to_string(),
    )
    .await;
    Ok(Json(serde_json::json!({ "removed": true })))
}

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
struct AdminOrgInviteRow {
    id: String,
    email: String,
    role: String,
    expires_at: DateTime<Utc>,
    created_at: DateTime<Utc>,
}

async fn list_org_invites(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(org_id): Path<Uuid>,
) -> Result<Json<Vec<AdminOrgInviteRow>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let invites: Vec<AdminOrgInviteRow> = sqlx::query_as(
        "SELECT lower(hex(token_hash)) AS id, email, role, expires_at, created_at
         FROM northstack_org_invites
         WHERE org_id = $1
           AND expires_at > strftime('%Y-%m-%dT%H:%M:%f+00:00')
         ORDER BY created_at DESC",
    )
    .bind(org_id)
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(invites))
}

async fn revoke_org_invite(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path((org_id, hash)): Path<(Uuid, String)>,
) -> Result<Json<serde_json::Value>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let hash_lower = hash.trim().to_ascii_lowercase();
    let email: Option<String> = sqlx::query_scalar(
        "SELECT email FROM northstack_org_invites WHERE org_id = $1 AND lower(hex(token_hash)) = $2",
    )
    .bind(org_id)
    .bind(&hash_lower)
    .fetch_optional(&st.pool)
    .await?;
    let res = sqlx::query(
        "DELETE FROM northstack_org_invites WHERE org_id = $1 AND lower(hex(token_hash)) = $2",
    )
    .bind(org_id)
    .bind(&hash_lower)
    .execute(&st.pool)
    .await?;
    if res.rows_affected() == 0 {
        return Err(RpcError::not_found("invite not found"));
    }
    record_audit(
        &st.pool,
        &actor,
        "org.invite.revoke",
        "org",
        &org_id.to_string(),
        email.as_deref().unwrap_or(""),
    )
    .await;
    Ok(Json(serde_json::json!({ "revoked": true })))
}

fn sanitize_slug(raw: &str) -> String {
    let mut out = String::new();
    let mut prev_dash = true;
    for c in raw.trim().to_ascii_lowercase().chars() {
        if c.is_ascii_alphanumeric() {
            out.push(c);
            prev_dash = false;
        } else if !prev_dash {
            out.push('-');
            prev_dash = true;
        }
    }
    out.trim_end_matches('-').to_string()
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

async fn fetch_admin_file(pool: &SqlitePool, id: Uuid) -> sqlx::Result<Option<AdminFileRow>> {
    sqlx::query_as(
        "SELECT f.id, f.filename, f.content_type, f.size_bytes, f.public,
                f.uploaded_by, u.email AS uploader_email,
                f.org_id, o.name AS org_name,
                f.created_at
         FROM northstack_files f
         LEFT JOIN northstack_users u ON u.id = f.uploaded_by
         LEFT JOIN northstack_orgs o ON o.id = f.org_id
         WHERE f.id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

const LIST_FILES: &str = "SELECT f.id, f.filename, f.content_type, f.size_bytes, f.public,
           f.uploaded_by, u.email AS uploader_email,
           f.org_id, o.name AS org_name,
           f.created_at
    FROM northstack_files f
    LEFT JOIN northstack_users u ON u.id = f.uploaded_by
    LEFT JOIN northstack_orgs o ON o.id = f.org_id
    ORDER BY f.created_at DESC
    LIMIT 200";

async fn list_files(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<Vec<AdminFileRow>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let files: Vec<AdminFileRow> = sqlx::query_as(LIST_FILES).fetch_all(&st.pool).await?;
    Ok(Json(files))
}

#[derive(Deserialize)]
struct FileVisibilityInput {
    public: bool,
}

async fn update_file_visibility(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<Uuid>,
    Json(input): Json<FileVisibilityInput>,
) -> Result<Json<AdminFileRow>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let res = sqlx::query("UPDATE northstack_files SET public = $2 WHERE id = $1")
        .bind(id)
        .bind(input.public)
        .execute(&st.pool)
        .await?;
    if res.rows_affected() == 0 {
        return Err(RpcError::not_found("file not found"));
    }
    record_audit(
        &st.pool,
        &actor,
        "file.visibility",
        "file",
        &id.to_string(),
        if input.public { "public" } else { "private" },
    )
    .await;
    let file = fetch_admin_file(&st.pool, id)
        .await?
        .ok_or_else(|| RpcError::not_found("file not found"))?;
    Ok(Json(file))
}

async fn delete_file(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<Uuid>,
) -> Result<Json<serde_json::Value>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let filename: Option<String> =
        sqlx::query_scalar("SELECT filename FROM northstack_files WHERE id = $1")
            .bind(id)
            .fetch_optional(&st.pool)
            .await?;
    let res = sqlx::query("DELETE FROM northstack_files WHERE id = $1")
        .bind(id)
        .execute(&st.pool)
        .await?;
    if res.rows_affected() == 0 {
        return Err(RpcError::not_found("file not found"));
    }
    if let Some(files) = st.files.as_ref()
        && let Err(err) = files.storage().delete(&id.to_string()).await
    {
        tracing::warn!(error = %err, file_id = %id, "failed to delete file blob from storage");
    }
    record_audit(
        &st.pool,
        &actor,
        "file.delete",
        "file",
        &id.to_string(),
        filename.as_deref().unwrap_or(""),
    )
    .await;
    Ok(Json(serde_json::json!({ "deleted": true })))
}

async fn list_emails(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<Vec<crate::mail::SentEmail>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    Ok(Json(crate::mail::sent_limit(&st.pool, 100).await?))
}

async fn clear_emails(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<serde_json::Value>, RpcError> {
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let res = sqlx::query("DELETE FROM northstack_emails")
        .execute(&st.pool)
        .await?;
    if res.rows_affected() > 0 {
        record_audit(
            &st.pool,
            &actor,
            "mailbox.clear",
            "mailbox",
            "",
            &format!("deleted {}", res.rows_affected()),
        )
        .await;
    }
    Ok(Json(serde_json::json!({ "deleted": res.rows_affected() })))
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
    let actor = check_auth(&st, &headers, &extensions, true)?;
    let cfg = st
        .backups
        .ok_or_else(|| RpcError::bad_request("backups are not configured on App"))?;
    let turn = crate::backup::turn(&st.pool)
        .try_lock_owned()
        .map_err(|_| RpcError::conflict("a backup is already running"))?;
    // In its own task: it takes minutes with a large database, and must be
    // finished and recorded also if the browser doesn't wait for it.
    let backup = tokio::spawn(async move {
        let rec = crate::backup::run_in_turn(&st.pool, &cfg, turn).await?;
        record_audit(&st.pool, &actor, "backup.run", "backup", &rec.key, "").await;
        Ok::<_, RpcError>(rec)
    });
    Ok(Json(backup.await.map_err(RpcError::internal)??))
}

async fn download_backup(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(id): Path<i64>,
) -> Response {
    if let Err(e) = check_auth(&st, &headers, &extensions, false) {
        return e.into_response();
    }
    let Some(cfg) = st.backups.as_ref() else {
        return RpcError::bad_request("backups are not configured on App").into_response();
    };
    let key: Option<String> =
        match sqlx::query_scalar("SELECT key FROM northstack_backups WHERE id = $1")
            .bind(id)
            .fetch_optional(&st.pool)
            .await
        {
            Ok(k) => k,
            Err(e) => return RpcError::internal(e).into_response(),
        };
    let Some(key) = key else {
        return RpcError::not_found("backup not found").into_response();
    };
    let bytes = match cfg.storage.get(&key).await {
        Ok(Some(obj)) => obj.bytes,
        Ok(None) => return RpcError::not_found("backup file missing in storage").into_response(),
        Err(e) => return RpcError::internal(e).into_response(),
    };
    let filename = key
        .rsplit('/')
        .next()
        .unwrap_or("backup.db")
        .replace('"', "");
    let mut res = (StatusCode::OK, bytes).into_response();
    res.headers_mut().insert(
        CONTENT_TYPE,
        HeaderValue::from_static("application/octet-stream"),
    );
    res.headers_mut()
        .insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    if let Ok(hv) = HeaderValue::from_str(&format!("attachment; filename=\"{filename}\"")) {
        res.headers_mut().insert(CONTENT_DISPOSITION, hv);
    }
    res
}

// --- Read-only Database Table Explorer --------------------------------------

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DbTableSummary {
    name: String,
    row_count: i64,
    is_internal: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DbColumnInfo {
    name: String,
    col_type: String,
    pk: bool,
    not_null: bool,
    redacted: bool,
}

#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
struct DbTablePage {
    name: String,
    columns: Vec<DbColumnInfo>,
    total: i64,
    limit: i64,
    offset: i64,
    rows: Vec<Vec<serde_json::Value>>,
}

#[derive(Deserialize)]
struct DbTableQuery {
    #[serde(default)]
    q: Option<String>,
    #[serde(default)]
    limit: Option<i64>,
    #[serde(default)]
    offset: Option<i64>,
}

fn quote_ident(name: &str) -> String {
    format!("\"{}\"", name.replace('"', "\"\""))
}

fn is_sensitive_col(name: &str) -> bool {
    matches!(
        name.to_ascii_lowercase().as_str(),
        "password_hash" | "token_hash" | "access_token" | "refresh_token"
    )
}

async fn verify_table_name(pool: &SqlitePool, raw: &str) -> Result<String, RpcError> {
    let found: Option<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%' AND name = $1",
    )
    .bind(raw)
    .fetch_optional(pool)
    .await?;
    found.ok_or_else(|| RpcError::not_found("table not found"))
}

async fn list_db_tables(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<Vec<DbTableSummary>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let names: Vec<String> = sqlx::query_scalar(
        "SELECT name FROM sqlite_master
         WHERE type = 'table' AND name NOT LIKE 'sqlite_%'
         ORDER BY CASE WHEN name LIKE 'northstack_%' OR name LIKE '\\_%' ESCAPE '\\' THEN 1 ELSE 0 END, name ASC",
    )
    .fetch_all(&st.pool)
    .await?;
    let mut out = Vec::with_capacity(names.len());
    for name in names {
        let count_sql = format!("SELECT count(*) FROM {}", quote_ident(&name));
        let row_count: i64 = sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql))
            .fetch_one(&st.pool)
            .await
            .unwrap_or(0);
        let is_internal = name.starts_with("northstack_") || name.starts_with('_');
        out.push(DbTableSummary {
            name,
            row_count,
            is_internal,
        });
    }
    Ok(Json(out))
}

async fn query_db_table(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
    Path(raw_name): Path<String>,
    Query(q): Query<DbTableQuery>,
) -> Result<Json<DbTablePage>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let name = verify_table_name(&st.pool, &raw_name).await?;
    let quoted = quote_ident(&name);
    let limit = q.limit.unwrap_or(50).clamp(1, 200);
    let offset = q.offset.unwrap_or(0).max(0);
    let search =
        q.q.as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string);

    let pragma_sql = format!("PRAGMA table_info({quoted})");
    let col_rows = sqlx::query(sqlx::AssertSqlSafe(pragma_sql))
        .fetch_all(&st.pool)
        .await?;
    let columns: Vec<DbColumnInfo> = col_rows
        .iter()
        .map(|r| {
            let col_name: String = r.try_get("name").unwrap_or_default();
            let col_type: String = r.try_get("type").unwrap_or_default();
            let not_null: i64 = r.try_get("notnull").unwrap_or(0);
            let pk: i64 = r.try_get("pk").unwrap_or(0);
            let redacted = is_sensitive_col(&col_name);
            DbColumnInfo {
                name: col_name,
                col_type,
                pk: pk > 0,
                not_null: not_null != 0,
                redacted,
            }
        })
        .collect();

    let searchable_cols: Vec<String> = columns
        .iter()
        .filter(|c| !c.redacted)
        .map(|c| {
            format!(
                "CAST({} AS TEXT) LIKE '%' || $1 || '%'",
                quote_ident(&c.name)
            )
        })
        .collect();

    let (where_clause, has_search) = match (&search, searchable_cols.is_empty()) {
        (Some(_), false) => (format!(" WHERE ({})", searchable_cols.join(" OR ")), true),
        _ => (String::new(), false),
    };

    let count_sql = format!("SELECT count(*) FROM {quoted}{where_clause}");
    let total: i64 = if has_search {
        sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql))
            .bind(search.as_deref().unwrap_or(""))
            .fetch_one(&st.pool)
            .await?
    } else {
        sqlx::query_scalar(sqlx::AssertSqlSafe(count_sql))
            .fetch_one(&st.pool)
            .await?
    };

    let select_cols = columns
        .iter()
        .map(|c| quote_ident(&c.name))
        .collect::<Vec<_>>()
        .join(", ");

    let data_sql = if has_search {
        format!(
            "SELECT {select_cols} FROM {quoted}{where_clause} ORDER BY rowid DESC LIMIT $2 OFFSET $3"
        )
    } else {
        format!("SELECT {select_cols} FROM {quoted} ORDER BY rowid DESC LIMIT $1 OFFSET $2")
    };

    // Tables created WITHOUT ROWID fall back to unordered pagination if rowid fails.
    let fetched = if has_search {
        match sqlx::query(sqlx::AssertSqlSafe(data_sql))
            .bind(search.as_deref().unwrap_or(""))
            .bind(limit)
            .bind(offset)
            .fetch_all(&st.pool)
            .await
        {
            Ok(r) => r,
            Err(_) => {
                let fallback =
                    format!("SELECT {select_cols} FROM {quoted}{where_clause} LIMIT $2 OFFSET $3");
                sqlx::query(sqlx::AssertSqlSafe(fallback))
                    .bind(search.as_deref().unwrap_or(""))
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(&st.pool)
                    .await?
            }
        }
    } else {
        match sqlx::query(sqlx::AssertSqlSafe(data_sql))
            .bind(limit)
            .bind(offset)
            .fetch_all(&st.pool)
            .await
        {
            Ok(r) => r,
            Err(_) => {
                let fallback = format!("SELECT {select_cols} FROM {quoted} LIMIT $1 OFFSET $2");
                sqlx::query(sqlx::AssertSqlSafe(fallback))
                    .bind(limit)
                    .bind(offset)
                    .fetch_all(&st.pool)
                    .await?
            }
        }
    };

    let rows: Vec<Vec<serde_json::Value>> = fetched
        .iter()
        .map(|row| {
            columns
                .iter()
                .enumerate()
                .map(|(idx, col)| {
                    if col.redacted {
                        return serde_json::Value::String("••••••••".to_string());
                    }
                    decode_sqlite_cell(row, idx)
                })
                .collect()
        })
        .collect();

    Ok(Json(DbTablePage {
        name,
        columns,
        total,
        limit,
        offset,
        rows,
    }))
}

fn decode_sqlite_cell(row: &sqlx::sqlite::SqliteRow, idx: usize) -> serde_json::Value {
    let Ok(raw) = row.try_get_raw(idx) else {
        return serde_json::Value::Null;
    };
    if raw.is_null() {
        return serde_json::Value::Null;
    }
    match raw.type_info().name() {
        "INTEGER" => row
            .try_get::<i64, _>(idx)
            .map(serde_json::Value::from)
            .unwrap_or(serde_json::Value::Null),
        "REAL" => row
            .try_get::<f64, _>(idx)
            .ok()
            .and_then(serde_json::Number::from_f64)
            .map(serde_json::Value::Number)
            .unwrap_or(serde_json::Value::Null),
        "BLOB" => row
            .try_get::<Vec<u8>, _>(idx)
            .map(|b| {
                if b.len() == 16
                    && let Ok(u) = Uuid::from_slice(&b)
                {
                    return serde_json::Value::String(u.to_string());
                }
                serde_json::Value::String(format!("<{} bytes>", b.len()))
            })
            .unwrap_or(serde_json::Value::Null),
        _ => row
            .try_get::<String, _>(idx)
            .map(serde_json::Value::String)
            .or_else(|_| row.try_get::<i64, _>(idx).map(serde_json::Value::from))
            .or_else(|_| {
                row.try_get::<Vec<u8>, _>(idx)
                    .map(|b| serde_json::Value::String(format!("<{} bytes>", b.len())))
            })
            .unwrap_or(serde_json::Value::Null),
    }
}

// --- Audit / Activity Log ---------------------------------------------------

#[derive(Serialize, sqlx::FromRow)]
#[serde(rename_all = "camelCase")]
struct AdminAuditRow {
    id: i64,
    actor: String,
    action: String,
    target_type: String,
    target_id: String,
    detail: String,
    created_at: DateTime<Utc>,
}

async fn list_audit(
    State(st): State<AdminState>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Result<Json<Vec<AdminAuditRow>>, RpcError> {
    check_auth(&st, &headers, &extensions, false)?;
    let rows: Vec<AdminAuditRow> = sqlx::query_as(
        "SELECT id, actor, action, target_type, target_id, detail, created_at
         FROM northstack_admin_audit
         ORDER BY id DESC
         LIMIT 200",
    )
    .fetch_all(&st.pool)
    .await?;
    Ok(Json(rows))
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

#[cfg(test)]
mod tests {
    use super::*;
    use sqlx::migrate::Migrator;

    #[tokio::test]
    async fn lists_read_from_an_index() {
        static NONE: Migrator = Migrator::DEFAULT;
        let db = crate::testing::db(&NONE).await;
        for (sql, index) in [
            (LIST_USERS, "northstack_users_created"),
            (LIST_ORGS, "northstack_orgs_created"),
            (LIST_FILES, "northstack_files_created"),
            (LIST_RUNNING_JOBS, "northstack_jobs_expired"),
        ] {
            let explain = sqlx::AssertSqlSafe(format!("EXPLAIN QUERY PLAN {sql}"));
            let steps = sqlx::query(explain).fetch_all(&*db).await.unwrap();
            let steps: Vec<String> = steps.iter().map(|r| r.get("detail")).collect();
            let plan = steps.join("\n");
            assert!(plan.contains(&format!("USING INDEX {index}")), "{plan}");
            // Only the few running jobs may be sorted.
            assert_eq!(
                plan.contains("TEMP B-TREE"),
                sql == LIST_RUNNING_JOBS,
                "{plan}"
            );
        }
    }
}
