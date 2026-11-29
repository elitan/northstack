//! Built-in authentication: users, Argon2id passwords, and database-backed
//! session cookies.
//!
//! Enable on [`App`](crate::App):
//!
//! ```ignore
//! App::new().auth(Auth::new())
//! ```
//!
//! This registers `auth.signup`, `auth.login`, `auth.logout` and `auth.me` as
//! typed RPC procedures and attaches middleware that resolves the `ns_session`
//! cookie and checks `Origin` on `POST /rpc/*` requests. In any procedure,
//! read the caller with `ctx.user()` or `ctx.require_user()?`.

use std::sync::OnceLock;
use std::time::Duration;

use argon2::Argon2;
use argon2::password_hash::rand_core::{OsRng, RngCore};
use argon2::password_hash::{PasswordHash, PasswordHasher, PasswordVerifier, SaltString};
use axum::http::header::{COOKIE, HOST, ORIGIN, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, Method};
use axum::middleware::Next;
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use sqlx::SqlitePool;
use ts_rs::TS;
use uuid::Uuid;

use crate::error::RpcError;
use crate::mail::Email;
use crate::oauth::OAuthProvider;
use crate::orgs::{AuthOrg, OrgRole};
use crate::rpc::{Ctx, Rpc};
use crate::{RpcResult, ensure};

const MIN_PASSWORD_LEN: usize = 8;
const MAX_PASSWORD_LEN: usize = 128;
const MAX_EMAIL_LEN: usize = 254;
const MAX_NAME_LEN: usize = 100;
const PASSWORD_RESET_TTL_SECS: i64 = 3600;

/// Configuration for [`App::auth`](crate::App::auth).
#[derive(Debug, Clone)]
pub struct Auth {
    session_ttl: Duration,
    invite_ttl: Duration,
    allow_signup: bool,
    organizations: bool,
    cookie_name: &'static str,
    trusted_origins: Vec<String>,
    app_url: Option<String>,
    oauth_providers: Vec<OAuthProvider>,
}

impl Default for Auth {
    fn default() -> Self {
        Self {
            session_ttl: Duration::from_secs(30 * 24 * 3600),
            invite_ttl: Duration::from_secs(7 * 24 * 3600),
            allow_signup: true,
            organizations: false,
            cookie_name: "ns_session",
            trusted_origins: Vec::new(),
            app_url: None,
            oauth_providers: Vec::new(),
        }
    }
}

impl Auth {
    pub fn new() -> Self {
        Self::default()
    }

    /// Enable built-in organizations/workspaces (`orgs.*` procedures, roles,
    /// invites, and `ctx.org()` / `ctx.require_org()`).
    pub fn organizations(mut self) -> Self {
        self.organizations = true;
        self
    }

    /// Public base URL of the app (e.g. `"https://app.example.com"`), used for
    /// OAuth callback URLs, password-reset links, and org invite links.
    /// Defaults to `APP_URL` env var or the incoming request's `Host`.
    pub fn app_url(mut self, url: impl Into<String>) -> Self {
        self.app_url = Some(url.into());
        self
    }

    /// Enable "Continue with Google" OAuth (`GET /auth/oauth/google`).
    pub fn oauth_google(
        self,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Self {
        self.oauth_provider(OAuthProvider::google(client_id, client_secret))
    }

    /// Enable "Continue with GitHub" OAuth (`GET /auth/oauth/github`).
    pub fn oauth_github(
        self,
        client_id: impl Into<String>,
        client_secret: impl Into<String>,
    ) -> Self {
        self.oauth_provider(OAuthProvider::github(client_id, client_secret))
    }

    /// Register a custom OAuth 2.0 provider.
    pub fn oauth_provider(mut self, provider: OAuthProvider) -> Self {
        self.oauth_providers.retain(|p| p.name != provider.name);
        self.oauth_providers.push(provider);
        self
    }

    /// Enable Google and/or GitHub OAuth whenever `GOOGLE_CLIENT_ID` +
    /// `GOOGLE_CLIENT_SECRET` or `GITHUB_CLIENT_ID` + `GITHUB_CLIENT_SECRET`
    /// are set in the environment.
    pub fn oauth_from_env(mut self) -> Self {
        if let (Ok(id), Ok(secret)) = (
            std::env::var("GOOGLE_CLIENT_ID"),
            std::env::var("GOOGLE_CLIENT_SECRET"),
        ) && !id.trim().is_empty()
            && !secret.trim().is_empty()
        {
            self = self.oauth_google(id, secret);
        }
        if let (Ok(id), Ok(secret)) = (
            std::env::var("GITHUB_CLIENT_ID"),
            std::env::var("GITHUB_CLIENT_SECRET"),
        ) && !id.trim().is_empty()
            && !secret.trim().is_empty()
        {
            self = self.oauth_github(id, secret);
        }
        self
    }

    /// How long a session cookie stays valid. Defaults to 30 days.
    pub fn session_ttl(mut self, ttl: Duration) -> Self {
        self.session_ttl = ttl;
        self
    }

    /// How long an organization invite token stays valid. Defaults to 7 days.
    pub fn invite_ttl(mut self, ttl: Duration) -> Self {
        self.invite_ttl = ttl;
        self
    }

    /// Whether `auth.signup` is open. Set to `false` for invite-only apps.
    pub fn allow_signup(mut self, allow: bool) -> Self {
        self.allow_signup = allow;
        self
    }

    /// Allow cross-origin `POST /rpc/*` requests from this origin
    /// (e.g. `"https://app.example.com"`). Same-origin requests are always allowed.
    pub fn trusted_origin(mut self, origin: impl Into<String>) -> Self {
        self.trusted_origins.push(origin.into());
        self
    }

    pub(crate) fn organizations_enabled(&self) -> bool {
        self.organizations
    }

    pub(crate) fn invite_ttl_duration(&self) -> Duration {
        self.invite_ttl
    }

    pub(crate) fn session_ttl_duration(&self) -> Duration {
        self.session_ttl
    }

    pub(crate) fn cookie_name(&self) -> &'static str {
        self.cookie_name
    }

    pub(crate) fn signup_allowed(&self) -> bool {
        self.allow_signup
    }

    pub(crate) fn trusted_origins(&self) -> &[String] {
        &self.trusted_origins
    }

    pub(crate) fn oauth_provider_by_name(&self, name: &str) -> Option<&OAuthProvider> {
        self.oauth_providers.iter().find(|p| p.name == name)
    }

    pub(crate) fn oauth_provider_names(&self) -> Vec<String> {
        let mut names: Vec<String> = self
            .oauth_providers
            .iter()
            .map(|p| p.name.clone())
            .collect();
        names.sort();
        names
    }

    pub(crate) fn app_base_url(&self, headers: &HeaderMap) -> String {
        if let Some(url) = &self.app_url {
            return url.trim_end_matches('/').to_string();
        }
        if let Ok(url) = std::env::var("APP_URL")
            && !url.trim().is_empty()
        {
            return url.trim_end_matches('/').to_string();
        }
        crate::oauth::fallback_base_url(headers)
    }
}

/// The authenticated user, available via [`Ctx::user`] and [`Ctx::require_user`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct AuthUser {
    pub id: Uuid,
    pub email: String,
    pub name: String,
    pub created_at: DateTime<Utc>,
}

/// Returned by `auth.signup`, `auth.login`, and `auth.me`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct AuthSession {
    pub user: AuthUser,
    /// Active organization for this session when [`Auth::organizations`] is enabled.
    pub org: Option<AuthOrg>,
}

/// Input to `auth.signup`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct SignupInput {
    pub email: String,
    pub password: String,
    #[serde(default)]
    #[ts(optional)]
    pub name: Option<String>,
}

/// Input to `auth.login`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct LoginInput {
    pub email: String,
    pub password: String,
}

/// Input to `auth.requestPasswordReset`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct RequestPasswordResetInput {
    pub email: String,
}

/// Input to `auth.resetPassword`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ResetPasswordInput {
    pub token: String,
    pub password: String,
}

/// Input to `auth.changePassword`.
#[derive(Debug, Clone, Serialize, Deserialize, TS)]
#[serde(rename_all = "camelCase")]
pub struct ChangePasswordInput {
    pub current_password: String,
    pub new_password: String,
}

#[derive(Clone)]
pub(crate) struct AuthContext {
    pub(crate) pool: SqlitePool,
    pub(crate) config: Auth,
    pub(crate) session_token_hash: Option<Vec<u8>>,
    pub(crate) user: Option<AuthUser>,
    pub(crate) org: Option<AuthOrg>,
    pub(crate) secure_cookie: bool,
}

/// Register the built-in `auth.*` procedures.
pub(crate) fn rpc<S: Clone + Send + Sync + 'static>() -> Rpc<S> {
    Rpc::new()
        .mutation("auth.signup", signup::<S>)
        .mutation("auth.login", login::<S>)
        .mutation("auth.logout", logout::<S>)
        .query("auth.me", me::<S>)
        .query("auth.providers", providers::<S>)
        .mutation("auth.requestPasswordReset", request_password_reset::<S>)
        .mutation("auth.resetPassword", reset_password::<S>)
        .mutation("auth.changePassword", change_password::<S>)
}

/// Middleware attached to the router when [`App::auth`](crate::App::auth) is enabled.
pub(crate) async fn middleware(
    pool: SqlitePool,
    config: Auth,
    mut req: axum::extract::Request,
    next: Next,
) -> Response {
    if req.method() == Method::POST
        && req.uri().path().starts_with("/rpc/")
        && !origin_allowed(req.headers(), &config.trusted_origins)
    {
        return RpcError::forbidden("cross-origin request blocked").into_response();
    }

    let secure_cookie = should_set_secure(req.headers(), req.uri().scheme_str());
    let mut session_token_hash = None;
    let mut user = None;
    let mut org = None;

    if let Some(token) = extract_cookie(req.headers(), config.cookie_name)
        && !token.is_empty()
    {
        let hash = sha256(token.as_bytes());
        match lookup_session(&pool, &hash, config.organizations).await {
            Ok(Some((found_user, found_org))) => {
                session_token_hash = Some(hash);
                user = Some(found_user);
                org = found_org;
            }
            Ok(None) => {}
            Err(e) => {
                tracing::error!(error = %e, "session lookup failed");
                return RpcError::internal(e).into_response();
            }
        }
    }

    if let Some(ref u) = user {
        req.extensions_mut().insert(u.clone());
    }
    if let Some(ref o) = org {
        req.extensions_mut().insert(o.clone());
    }
    req.extensions_mut().insert(AuthContext {
        pool,
        config,
        session_token_hash,
        user,
        org,
        secure_cookie,
    });
    next.run(req).await
}

pub(crate) fn auth_ctx<S>(ctx: &Ctx<S>) -> RpcResult<AuthContext> {
    ctx.ext::<AuthContext>()
        .ok_or_else(|| RpcError::internal("auth middleware not installed"))
}

async fn signup<S>(ctx: Ctx<S>, input: SignupInput) -> RpcResult<AuthSession> {
    let ac = auth_ctx(&ctx)?;
    if !ac.config.allow_signup {
        return Err(RpcError::forbidden("signups are disabled"));
    }
    let email = normalize_email(&input.email)?;
    validate_password(&input.password)?;
    let name = validate_name(input.name.as_deref().unwrap_or(""))?;
    let password_hash = hash_password(input.password).await?;

    let id = Uuid::now_v7();
    let user: AuthUser = sqlx::query_as(
        "INSERT INTO northstack_users (id, email, name, password_hash)
         VALUES ($1, $2, $3, $4)
         RETURNING id, email, name, created_at",
    )
    .bind(id)
    .bind(&email)
    .bind(name)
    .bind(&password_hash)
    .fetch_one(&ac.pool)
    .await
    .map_err(|e| match &e {
        sqlx::Error::Database(db) if db.is_unique_violation() => {
            RpcError::conflict("an account with this email already exists")
        }
        _ => RpcError::from(e),
    })?;

    let token = create_session(&ac.pool, user.id, None, ac.config.session_ttl).await?;
    set_session_cookie(&ctx, &ac, &token);
    Ok(AuthSession { user, org: None })
}

async fn login<S>(ctx: Ctx<S>, input: LoginInput) -> RpcResult<AuthSession> {
    let ac = auth_ctx(&ctx)?;
    let email = normalize_email(&input.email)?;
    ensure!(!input.password.is_empty(), "password must not be empty");
    ensure!(
        input.password.len() <= MAX_PASSWORD_LEN,
        "invalid email or password"
    );

    let row: Option<UserRow> = sqlx::query_as(
        "SELECT id, email, name, password_hash, blocked_at, created_at
         FROM northstack_users
         WHERE email = $1",
    )
    .bind(&email)
    .fetch_optional(&ac.pool)
    .await?;

    let (user, blocked, hash) = match row {
        Some(r) => (
            Some(AuthUser {
                id: r.id,
                email: r.email,
                name: r.name,
                created_at: r.created_at,
            }),
            r.blocked_at.is_some(),
            r.password_hash,
        ),
        None => (None, false, dummy_password_hash().to_string()),
    };

    let valid = verify_password(input.password, hash).await?;
    let Some(user) = user.filter(|_| valid) else {
        return Err(RpcError::unauthorized("invalid email or password"));
    };
    if blocked {
        return Err(RpcError::forbidden("account is blocked"));
    }

    // Rotate any existing session on login.
    if let Some(old_hash) = &ac.session_token_hash {
        let _ = delete_session(&ac.pool, old_hash).await;
    }
    let org = if ac.config.organizations {
        crate::orgs::first_org_for_user(&ac.pool, user.id).await?
    } else {
        None
    };
    let token = create_session(
        &ac.pool,
        user.id,
        org.as_ref().map(|o| o.id),
        ac.config.session_ttl,
    )
    .await?;
    set_session_cookie(&ctx, &ac, &token);
    Ok(AuthSession { user, org })
}

async fn logout<S>(ctx: Ctx<S>, _input: ()) -> RpcResult<()> {
    let ac = auth_ctx(&ctx)?;
    if let Some(hash) = &ac.session_token_hash {
        delete_session(&ac.pool, hash).await?;
    }
    clear_session_cookie(&ctx, &ac);
    Ok(())
}

async fn me<S>(ctx: Ctx<S>, _input: ()) -> RpcResult<Option<AuthSession>> {
    let ac = auth_ctx(&ctx)?;
    Ok(ac.user.map(|user| AuthSession { user, org: ac.org }))
}

async fn providers<S>(ctx: Ctx<S>, _input: ()) -> RpcResult<Vec<String>> {
    let ac = auth_ctx(&ctx)?;
    Ok(ac.config.oauth_provider_names())
}

async fn request_password_reset<S>(ctx: Ctx<S>, input: RequestPasswordResetInput) -> RpcResult<()> {
    let ac = auth_ctx(&ctx)?;
    let email = normalize_email(&input.email)?;

    let user_id: Option<Uuid> =
        sqlx::query_scalar("SELECT id FROM northstack_users WHERE email = $1")
            .bind(&email)
            .fetch_optional(&ac.pool)
            .await?;

    // Always succeed even when the account doesn't exist (no email enumeration).
    let Some(user_id) = user_id else {
        return Ok(());
    };

    let token = random_token();
    let hash = sha256(token.as_bytes());
    let expires_at = Utc::now() + chrono::Duration::seconds(PASSWORD_RESET_TTL_SECS);
    let base = ac.config.app_base_url(&ctx.parts.headers);
    let link = format!("{base}/reset-password?token={token}");

    let mut tx = crate::db::begin(&ac.pool).await?;
    sqlx::query(
        "INSERT INTO northstack_verifications (token_hash, kind, user_id, expires_at)
         VALUES ($1, 'password_reset', $2, $3)",
    )
    .bind(&hash)
    .bind(user_id)
    .bind(expires_at)
    .execute(&mut *tx)
    .await?;
    crate::mail::enqueue(
        &mut *tx,
        Email::new(
            &email,
            "Reset your password",
            format!("Reset your password using this link (valid for 1 hour):\n\n{link}\n"),
        ),
    )
    .await?;
    tx.commit().await?;
    Ok(())
}

async fn reset_password<S>(ctx: Ctx<S>, input: ResetPasswordInput) -> RpcResult<AuthSession> {
    let ac = auth_ctx(&ctx)?;
    let token = input.token.trim();
    ensure!(!token.is_empty(), "reset token must not be empty");
    validate_password(&input.password)?;
    let password_hash = hash_password(input.password).await?;
    let hash = sha256(token.as_bytes());

    let mut tx = crate::db::begin(&ac.pool).await?;
    let user_id: Option<Uuid> = sqlx::query_scalar(
        "SELECT user_id FROM northstack_verifications
         WHERE token_hash = $1 AND kind = 'password_reset'
           AND expires_at > strftime('%Y-%m-%dT%H:%M:%f+00:00')",
    )
    .bind(&hash)
    .fetch_optional(&mut *tx)
    .await?
    .flatten();
    let Some(user_id) = user_id else {
        return Err(RpcError::not_found("reset token not found or expired"));
    };

    let is_blocked: Option<DateTime<Utc>> =
        sqlx::query_scalar("SELECT blocked_at FROM northstack_users WHERE id = $1")
            .bind(user_id)
            .fetch_optional(&mut *tx)
            .await?
            .flatten();
    if is_blocked.is_some() {
        return Err(RpcError::forbidden("account is blocked"));
    }

    let user: AuthUser = sqlx::query_as(
        "UPDATE northstack_users SET password_hash = $2 WHERE id = $1
         RETURNING id, email, name, created_at",
    )
    .bind(user_id)
    .bind(&password_hash)
    .fetch_one(&mut *tx)
    .await?;

    sqlx::query(
        "DELETE FROM northstack_verifications WHERE user_id = $1 AND kind = 'password_reset'",
    )
    .bind(user_id)
    .execute(&mut *tx)
    .await?;
    sqlx::query("DELETE FROM northstack_sessions WHERE user_id = $1")
        .bind(user_id)
        .execute(&mut *tx)
        .await?;
    tx.commit().await?;

    let org = if ac.config.organizations {
        crate::orgs::first_org_for_user(&ac.pool, user.id).await?
    } else {
        None
    };
    let session_token = create_session(
        &ac.pool,
        user.id,
        org.as_ref().map(|o| o.id),
        ac.config.session_ttl,
    )
    .await?;
    set_session_cookie(&ctx, &ac, &session_token);
    Ok(AuthSession { user, org })
}

async fn change_password<S>(ctx: Ctx<S>, input: ChangePasswordInput) -> RpcResult<()> {
    let ac = auth_ctx(&ctx)?;
    let user = ctx.require_user()?;
    ensure!(
        !input.current_password.is_empty(),
        "current password must not be empty"
    );
    validate_password(&input.new_password)?;

    let current_hash: String =
        sqlx::query_scalar("SELECT password_hash FROM northstack_users WHERE id = $1")
            .bind(user.id)
            .fetch_one(&ac.pool)
            .await?;
    if !verify_password(input.current_password, current_hash).await? {
        return Err(RpcError::unauthorized("current password is incorrect"));
    }
    let new_hash = hash_password(input.new_password).await?;

    let mut tx = crate::db::begin(&ac.pool).await?;
    sqlx::query("UPDATE northstack_users SET password_hash = $2 WHERE id = $1")
        .bind(user.id)
        .bind(&new_hash)
        .execute(&mut *tx)
        .await?;
    // Revoke all other sessions for this user.
    if let Some(hash) = &ac.session_token_hash {
        sqlx::query("DELETE FROM northstack_sessions WHERE user_id = $1 AND token_hash <> $2")
            .bind(user.id)
            .bind(hash)
            .execute(&mut *tx)
            .await?;
    }
    tx.commit().await?;
    Ok(())
}

// --- database helpers --------------------------------------------------------

#[derive(sqlx::FromRow)]
struct UserRow {
    id: Uuid,
    email: String,
    name: String,
    password_hash: String,
    blocked_at: Option<DateTime<Utc>>,
    created_at: DateTime<Utc>,
}

impl sqlx::FromRow<'_, sqlx::sqlite::SqliteRow> for AuthUser {
    fn from_row(row: &sqlx::sqlite::SqliteRow) -> sqlx::Result<Self> {
        use sqlx::Row;
        Ok(Self {
            id: row.try_get("id")?,
            email: row.try_get("email")?,
            name: row.try_get("name")?,
            created_at: row.try_get("created_at")?,
        })
    }
}

#[derive(sqlx::FromRow)]
struct SessionRow {
    id: Uuid,
    email: String,
    name: String,
    created_at: DateTime<Utc>,
    org_id: Option<Uuid>,
    org_name: Option<String>,
    org_slug: Option<String>,
    org_role: Option<OrgRole>,
}

async fn lookup_session(
    pool: &SqlitePool,
    token_hash: &[u8],
    include_org: bool,
) -> sqlx::Result<Option<(AuthUser, Option<AuthOrg>)>> {
    if !include_org {
        let user: Option<AuthUser> = sqlx::query_as(
            "SELECT u.id, u.email, u.name, u.created_at
             FROM northstack_sessions s
             JOIN northstack_users u ON u.id = s.user_id
             WHERE s.token_hash = $1
               AND u.blocked_at IS NULL
               AND s.expires_at > strftime('%Y-%m-%dT%H:%M:%f+00:00')",
        )
        .bind(token_hash)
        .fetch_optional(pool)
        .await?;
        return Ok(user.map(|u| (u, None)));
    }
    let row: Option<SessionRow> = sqlx::query_as(
        "SELECT u.id, u.email, u.name, u.created_at,
                o.id AS org_id, o.name AS org_name, o.slug AS org_slug, m.role AS org_role
         FROM northstack_sessions s
         JOIN northstack_users u ON u.id = s.user_id
         LEFT JOIN northstack_org_members m
           ON m.org_id = s.active_org_id AND m.user_id = s.user_id
         LEFT JOIN northstack_orgs o
           ON o.id = m.org_id
         WHERE s.token_hash = $1
           AND u.blocked_at IS NULL
           AND s.expires_at > strftime('%Y-%m-%dT%H:%M:%f+00:00')",
    )
    .bind(token_hash)
    .fetch_optional(pool)
    .await?;
    Ok(row.map(|r| {
        let user = AuthUser {
            id: r.id,
            email: r.email,
            name: r.name,
            created_at: r.created_at,
        };
        let org = match (r.org_id, r.org_name, r.org_slug, r.org_role) {
            (Some(id), Some(name), Some(slug), Some(role)) => Some(AuthOrg {
                id,
                name,
                slug,
                role,
            }),
            _ => None,
        };
        (user, org)
    }))
}

pub(crate) async fn create_session(
    pool: &SqlitePool,
    user_id: Uuid,
    active_org_id: Option<Uuid>,
    ttl: Duration,
) -> sqlx::Result<String> {
    let token = random_token();
    let hash = sha256(token.as_bytes());
    let expires_at =
        Utc::now() + chrono::Duration::from_std(ttl).unwrap_or_else(|_| chrono::Duration::days(30));
    sqlx::query(
        "INSERT INTO northstack_sessions (token_hash, user_id, active_org_id, expires_at)
         VALUES ($1, $2, $3, $4)",
    )
    .bind(&hash)
    .bind(user_id)
    .bind(active_org_id)
    .bind(expires_at)
    .execute(pool)
    .await?;
    Ok(token)
}

async fn delete_session(pool: &SqlitePool, token_hash: &[u8]) -> sqlx::Result<()> {
    sqlx::query("DELETE FROM northstack_sessions WHERE token_hash = $1")
        .bind(token_hash)
        .execute(pool)
        .await?;
    Ok(())
}

/// Delete expired sessions, invites, and verifications. Called periodically by
/// the worker cleanup loop.
pub(crate) async fn cleanup_expired(pool: &SqlitePool) -> sqlx::Result<u64> {
    let sessions = sqlx::query(
        "DELETE FROM northstack_sessions
         WHERE expires_at <= strftime('%Y-%m-%dT%H:%M:%f+00:00')",
    )
    .execute(pool)
    .await?
    .rows_affected();
    let invites = sqlx::query(
        "DELETE FROM northstack_org_invites
         WHERE expires_at <= strftime('%Y-%m-%dT%H:%M:%f+00:00')",
    )
    .execute(pool)
    .await?
    .rows_affected();
    let verifications = sqlx::query(
        "DELETE FROM northstack_verifications
         WHERE expires_at <= strftime('%Y-%m-%dT%H:%M:%f+00:00')",
    )
    .execute(pool)
    .await?
    .rows_affected();
    Ok(sessions + invites + verifications)
}

// --- password & token crypto -------------------------------------------------

pub(crate) async fn hash_password(password: String) -> RpcResult<String> {
    crate::cpu::spawn(move || {
        let salt = SaltString::generate(&mut OsRng);
        Argon2::default()
            .hash_password(password.as_bytes(), &salt)
            .map(|h| h.to_string())
            .map_err(|e| anyhow::anyhow!("hashing password: {e}"))
    })
    .await
    .map_err(RpcError::internal)?
    .map_err(RpcError::internal)
}

async fn verify_password(password: String, hash: String) -> RpcResult<bool> {
    crate::cpu::spawn(move || {
        let Ok(parsed) = PasswordHash::new(&hash) else {
            return false;
        };
        Argon2::default()
            .verify_password(password.as_bytes(), &parsed)
            .is_ok()
    })
    .await
    .map_err(RpcError::internal)
}

/// Precomputed hash verified when a login email isn't found, so missing and
/// existing accounts take roughly the same time.
fn dummy_password_hash() -> &'static str {
    static DUMMY: OnceLock<String> = OnceLock::new();
    DUMMY.get_or_init(|| {
        let salt = SaltString::generate(&mut OsRng);
        Argon2::default()
            .hash_password(b"northstack-dummy-password", &salt)
            .expect("hash dummy password")
            .to_string()
    })
}

pub(crate) fn random_token() -> String {
    let mut bytes = [0u8; 32];
    OsRng.fill_bytes(&mut bytes);
    let mut hex = String::with_capacity(64);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(hex, "{b:02x}");
    }
    hex
}

pub(crate) fn sha256(data: &[u8]) -> Vec<u8> {
    Sha256::digest(data).to_vec()
}

// --- validation --------------------------------------------------------------

pub(crate) fn normalize_email(raw: &str) -> RpcResult<String> {
    let email = raw.trim().to_ascii_lowercase();
    ensure!(!email.is_empty(), "email must not be empty");
    ensure!(email.len() <= MAX_EMAIL_LEN, "email is too long");
    let valid = match email.split_once('@') {
        Some((local, domain)) => {
            !local.is_empty()
                && !domain.is_empty()
                && !email.chars().any(char::is_whitespace)
                && !domain.contains('@')
                && domain.contains('.')
                && !domain.starts_with('.')
                && !domain.ends_with('.')
        }
        None => false,
    };
    ensure!(valid, "invalid email address");
    Ok(email)
}

pub(crate) fn validate_password(password: &str) -> RpcResult<()> {
    let len = password.chars().count();
    ensure!(
        len >= MIN_PASSWORD_LEN,
        "password must be at least {MIN_PASSWORD_LEN} characters"
    );
    ensure!(
        len <= MAX_PASSWORD_LEN,
        "password must be at most {MAX_PASSWORD_LEN} characters"
    );
    Ok(())
}

fn validate_name(name: &str) -> RpcResult<&str> {
    let name = name.trim();
    ensure!(
        name.chars().count() <= MAX_NAME_LEN,
        "name must be at most {MAX_NAME_LEN} characters"
    );
    Ok(name)
}

// --- cookies & CSRF ----------------------------------------------------------

pub(crate) fn extract_cookie<'a>(headers: &'a HeaderMap, name: &str) -> Option<&'a str> {
    for header in headers.get_all(COOKIE) {
        let Ok(raw) = header.to_str() else { continue };
        for part in raw.split(';') {
            let Some((k, v)) = part.trim().split_once('=') else {
                continue;
            };
            if k.trim() == name {
                return Some(v.trim());
            }
        }
    }
    None
}

fn set_session_cookie<S>(ctx: &Ctx<S>, ac: &AuthContext, token: &str) {
    let secure = if ac.secure_cookie { "; Secure" } else { "" };
    let val = format!(
        "{}={token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}{secure}",
        ac.config.cookie_name,
        ac.config.session_ttl.as_secs()
    );
    if let Ok(hv) = HeaderValue::from_str(&val) {
        ctx.append_response_header(SET_COOKIE, hv);
    }
}

fn clear_session_cookie<S>(ctx: &Ctx<S>, ac: &AuthContext) {
    let secure = if ac.secure_cookie { "; Secure" } else { "" };
    let val = format!(
        "{}=; HttpOnly; SameSite=Lax; Path=/; Max-Age=0{secure}",
        ac.config.cookie_name
    );
    if let Ok(hv) = HeaderValue::from_str(&val) {
        ctx.append_response_header(SET_COOKIE, hv);
    }
}

pub(crate) fn should_set_secure(headers: &HeaderMap, scheme: Option<&str>) -> bool {
    if scheme == Some("https") {
        return true;
    }
    if headers
        .get("x-forwarded-proto")
        .and_then(|v| v.to_str().ok())
        .is_some_and(|p| p.eq_ignore_ascii_case("https"))
    {
        return true;
    }
    let Some(host) = request_host(headers) else {
        return false;
    };
    !is_loopback_host(host)
}

pub(crate) fn request_base_url(headers: &HeaderMap) -> String {
    let Some(host) = request_host(headers) else {
        return "http://localhost:3000".to_string();
    };
    let scheme = if should_set_secure(headers, None) {
        "https"
    } else {
        "http"
    };
    format!("{scheme}://{host}")
}

pub(crate) fn request_host(headers: &HeaderMap) -> Option<&str> {
    headers
        .get("x-forwarded-host")
        .or_else(|| headers.get(HOST))
        .and_then(|v| v.to_str().ok())
        .map(|h| h.split(',').next().unwrap_or(h).trim())
        .filter(|h| !h.is_empty())
}

pub(crate) fn is_loopback_host(host: &str) -> bool {
    let name = if let Some(rest) = host.strip_prefix('[') {
        rest.split(']').next().unwrap_or(host)
    } else {
        host.split(':').next().unwrap_or(host)
    };
    name.eq_ignore_ascii_case("localhost") || name == "127.0.0.1" || name == "::1"
}

pub(crate) fn origin_allowed(headers: &HeaderMap, trusted: &[String]) -> bool {
    let Some(origin) = headers.get(ORIGIN).and_then(|v| v.to_str().ok()) else {
        return true;
    };
    if trusted.iter().any(|t| t.eq_ignore_ascii_case(origin)) {
        return true;
    }
    let Some(origin_host) = origin_host(origin) else {
        return false;
    };
    let Some(host) = request_host(headers) else {
        return false;
    };
    origin_host.eq_ignore_ascii_case(host)
}

/// Extract `host[:port]` from an Origin header like `https://app.example.com:8443`.
fn origin_host(origin: &str) -> Option<&str> {
    let (_, rest) = origin.split_once("://")?;
    if rest.is_empty() || rest.contains('/') {
        return None;
    }
    Some(rest)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn email_normalization_and_validation() {
        assert_eq!(
            normalize_email("  Alice@Example.COM ").unwrap(),
            "alice@example.com"
        );
        assert!(normalize_email("").is_err());
        assert!(normalize_email("no-at-sign").is_err());
        assert!(normalize_email("@example.com").is_err());
        assert!(normalize_email("alice@localhost").is_err());
        assert!(normalize_email("a b@example.com").is_err());
    }

    #[test]
    fn origin_check_allows_same_origin_and_trusted() {
        let mut h = HeaderMap::new();
        assert!(origin_allowed(&h, &[]));

        h.insert(HOST, HeaderValue::from_static("app.example.com"));
        h.insert(ORIGIN, HeaderValue::from_static("https://app.example.com"));
        assert!(origin_allowed(&h, &[]));

        h.insert(ORIGIN, HeaderValue::from_static("https://evil.com"));
        assert!(!origin_allowed(&h, &[]));
        assert!(origin_allowed(&h, &["https://evil.com".to_string()]));

        h.insert(ORIGIN, HeaderValue::from_static("null"));
        assert!(!origin_allowed(&h, &[]));
    }

    #[test]
    fn loopback_host_detection() {
        assert!(is_loopback_host("localhost"));
        assert!(is_loopback_host("localhost:5173"));
        assert!(is_loopback_host("127.0.0.1:3000"));
        assert!(is_loopback_host("[::1]:3000"));
        assert!(!is_loopback_host("app.example.com"));
    }
}
