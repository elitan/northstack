//! Built-in OAuth 2.0 login (Google, GitHub, or custom providers).
//!
//! Configured on [`Auth`](crate::Auth):
//!
//! ```ignore
//! App::new().auth(Auth::new().oauth_from_env())
//! // or explicitly:
//! App::new().auth(
//!     Auth::new()
//!         .oauth_google(client_id, client_secret)
//!         .oauth_github(client_id, client_secret),
//! )
//! ```
//!
//! Serves `GET /auth/oauth/{provider}` (redirects to the provider) and
//! `GET /auth/oauth/{provider}/callback` (verifies CSRF state, exchanges code,
//! links or creates the user, sets the session cookie, and redirects to `next`).

use std::collections::BTreeMap;

use axum::extract::{Path, Query, State};
use axum::http::header::{LOCATION, SET_COOKIE};
use axum::http::{HeaderMap, HeaderValue, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{Duration as ChronoDuration, Utc};
use serde::Deserialize;
use sqlx::SqlitePool;
use uuid::Uuid;

use crate::auth::{
    Auth, create_session, extract_cookie, normalize_email, random_token, request_base_url, sha256,
    should_set_secure,
};
use crate::error::RpcError;

const OAUTH_STATE_COOKIE: &str = "ns_oauth_state";
const STATE_TTL_SECS: i64 = 600;

/// Configuration for one OAuth 2.0 provider.
#[derive(Debug, Clone)]
pub struct OAuthProvider {
    pub name: String,
    pub client_id: String,
    pub client_secret: String,
    pub auth_url: String,
    pub token_url: String,
    pub userinfo_url: String,
    /// Optional secondary endpoint for verified emails (used by GitHub when the
    /// user's email is private).
    pub emails_url: Option<String>,
    pub scopes: String,
}

impl OAuthProvider {
    pub fn google(client_id: impl Into<String>, client_secret: impl Into<String>) -> Self {
        Self {
            name: "google".to_string(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            auth_url: "https://accounts.google.com/o/oauth2/v2/auth".to_string(),
            token_url: "https://oauth2.googleapis.com/token".to_string(),
            userinfo_url: "https://openidconnect.googleapis.com/v1/userinfo".to_string(),
            emails_url: None,
            scopes: "openid email profile".to_string(),
        }
    }

    pub fn github(client_id: impl Into<String>, client_secret: impl Into<String>) -> Self {
        Self {
            name: "github".to_string(),
            client_id: client_id.into(),
            client_secret: client_secret.into(),
            auth_url: "https://github.com/login/oauth/authorize".to_string(),
            token_url: "https://github.com/login/oauth/access_token".to_string(),
            userinfo_url: "https://api.github.com/user".to_string(),
            emails_url: Some("https://api.github.com/user/emails".to_string()),
            scopes: "read:user user:email".to_string(),
        }
    }
}

#[derive(Clone)]
struct OAuthState {
    pool: SqlitePool,
    auth: Auth,
    http: reqwest::Client,
}

pub(crate) fn router(pool: SqlitePool, auth: Auth) -> axum::Router {
    let http = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(15))
        .user_agent(concat!("northstack/", env!("CARGO_PKG_VERSION")))
        .build()
        .expect("build oauth reqwest client");
    let state = OAuthState { pool, auth, http };
    axum::Router::new()
        .route("/auth/oauth/{provider}", axum::routing::get(start))
        .route(
            "/auth/oauth/{provider}/callback",
            axum::routing::get(callback),
        )
        .with_state(state)
}

#[derive(Deserialize)]
struct StartQuery {
    next: Option<String>,
}

async fn start(
    State(st): State<OAuthState>,
    Path(provider_name): Path<String>,
    Query(query): Query<StartQuery>,
    headers: HeaderMap,
) -> Response {
    let Some(provider) = st.auth.oauth_provider_by_name(&provider_name) else {
        return RpcError::not_found(format!("unknown OAuth provider {provider_name:?}"))
            .into_response();
    };
    let next = sanitize_next(query.next.as_deref());
    let state_token = random_token();
    let hash = sha256(state_token.as_bytes());
    let expires_at = Utc::now() + ChronoDuration::seconds(STATE_TTL_SECS);
    let payload = format!("{}\n{next}", provider.name);

    if let Err(e) = sqlx::query(
        "INSERT INTO northstack_verifications (token_hash, kind, payload, expires_at)
         VALUES ($1, 'oauth_state', $2, $3)",
    )
    .bind(&hash)
    .bind(&payload)
    .bind(expires_at)
    .execute(&st.pool)
    .await
    {
        return RpcError::internal(e).into_response();
    }

    let base = st
        .auth
        .app_base_url(&headers)
        .trim_end_matches('/')
        .to_string();
    let redirect_uri = format!("{base}/auth/oauth/{}/callback", provider.name);
    let url = format!(
        "{}?client_id={}&redirect_uri={}&response_type=code&scope={}&state={}",
        provider.auth_url,
        url_encode(&provider.client_id),
        url_encode(&redirect_uri),
        url_encode(&provider.scopes),
        url_encode(&state_token),
    );

    let secure = if should_set_secure(&headers, None) {
        "; Secure"
    } else {
        ""
    };
    let state_cookie = format!(
        "{OAUTH_STATE_COOKIE}={state_token}; HttpOnly; SameSite=Lax; Path=/auth/oauth; Max-Age={STATE_TTL_SECS}{secure}"
    );
    let mut res = (StatusCode::FOUND, [(LOCATION, url)]).into_response();
    if let Ok(hv) = HeaderValue::from_str(&state_cookie) {
        res.headers_mut().append(SET_COOKIE, hv);
    }
    res
}

#[derive(Deserialize)]
struct CallbackQuery {
    code: Option<String>,
    state: Option<String>,
    error: Option<String>,
}

async fn callback(
    State(st): State<OAuthState>,
    Path(provider_name): Path<String>,
    Query(query): Query<CallbackQuery>,
    headers: HeaderMap,
) -> Response {
    if let Some(err) = query.error {
        return RpcError::bad_request(format!("OAuth error: {err}")).into_response();
    }
    let Some(provider) = st.auth.oauth_provider_by_name(&provider_name).cloned() else {
        return RpcError::not_found(format!("unknown OAuth provider {provider_name:?}"))
            .into_response();
    };
    let (Some(code), Some(state_param)) = (query.code, query.state) else {
        return RpcError::bad_request("missing OAuth code or state").into_response();
    };
    let cookie_state = extract_cookie(&headers, OAUTH_STATE_COOKIE);
    if cookie_state != Some(state_param.as_str()) {
        return RpcError::forbidden("invalid OAuth state").into_response();
    }

    let hash = sha256(state_param.as_bytes());
    let stored: Option<String> = match sqlx::query_scalar(
        "DELETE FROM northstack_verifications
         WHERE token_hash = $1 AND kind = 'oauth_state'
           AND expires_at > strftime('%Y-%m-%dT%H:%M:%f+00:00')
         RETURNING payload",
    )
    .bind(&hash)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(v) => v,
        Err(e) => return RpcError::internal(e).into_response(),
    };
    let Some(payload) = stored else {
        return RpcError::forbidden("OAuth state expired or already used").into_response();
    };
    let (stored_provider, next) = match payload.split_once('\n') {
        Some((p, n)) => (p, sanitize_next(Some(n))),
        None => return RpcError::forbidden("invalid OAuth state").into_response(),
    };
    if stored_provider != provider.name {
        return RpcError::forbidden("OAuth provider mismatch").into_response();
    }

    let base = st
        .auth
        .app_base_url(&headers)
        .trim_end_matches('/')
        .to_string();
    let redirect_uri = format!("{base}/auth/oauth/{}/callback", provider.name);

    let profile = match exchange_and_fetch_profile(&st.http, &provider, &code, &redirect_uri).await
    {
        Ok(p) => p,
        Err(err) => return err.into_response(),
    };

    let user_id = match upsert_oauth_user(&st.pool, &st.auth, &provider.name, &profile).await {
        Ok(id) => id,
        Err(err) => return err.into_response(),
    };

    match sqlx::query_scalar::<_, Option<chrono::DateTime<chrono::Utc>>>(
        "SELECT blocked_at FROM northstack_users WHERE id = $1",
    )
    .bind(user_id)
    .fetch_optional(&st.pool)
    .await
    {
        Ok(Some(Some(_))) => return RpcError::forbidden("account is blocked").into_response(),
        Ok(_) => {}
        Err(e) => return RpcError::internal(e).into_response(),
    }

    let active_org_id = if st.auth.organizations_enabled() {
        match crate::orgs::first_org_for_user(&st.pool, user_id).await {
            Ok(o) => o.map(|x| x.id),
            Err(e) => return RpcError::internal(e).into_response(),
        }
    } else {
        None
    };

    let session_token = match create_session(
        &st.pool,
        user_id,
        active_org_id,
        st.auth.session_ttl_duration(),
    )
    .await
    {
        Ok(t) => t,
        Err(e) => return RpcError::internal(e).into_response(),
    };

    let secure = if should_set_secure(&headers, None) {
        "; Secure"
    } else {
        ""
    };
    let session_cookie = format!(
        "{}={session_token}; HttpOnly; SameSite=Lax; Path=/; Max-Age={}{secure}",
        st.auth.cookie_name(),
        st.auth.session_ttl_duration().as_secs()
    );
    let clear_state = format!(
        "{OAUTH_STATE_COOKIE}=; HttpOnly; SameSite=Lax; Path=/auth/oauth; Max-Age=0{secure}"
    );

    let mut res = (StatusCode::FOUND, [(LOCATION, next)]).into_response();
    if let Ok(hv) = HeaderValue::from_str(&session_cookie) {
        res.headers_mut().append(SET_COOKIE, hv);
    }
    if let Ok(hv) = HeaderValue::from_str(&clear_state) {
        res.headers_mut().append(SET_COOKIE, hv);
    }
    res
}

struct OAuthProfile {
    provider_user_id: String,
    email: String,
    name: String,
}

async fn exchange_and_fetch_profile(
    http: &reqwest::Client,
    provider: &OAuthProvider,
    code: &str,
    redirect_uri: &str,
) -> Result<OAuthProfile, RpcError> {
    let mut form = BTreeMap::new();
    form.insert("client_id", provider.client_id.as_str());
    form.insert("client_secret", provider.client_secret.as_str());
    form.insert("code", code);
    form.insert("redirect_uri", redirect_uri);
    form.insert("grant_type", "authorization_code");

    let token_res = http
        .post(&provider.token_url)
        .header("accept", "application/json")
        .form(&form)
        .send()
        .await
        .map_err(RpcError::internal)?;
    if !token_res.status().is_success() {
        let status = token_res.status();
        let body = token_res.text().await.unwrap_or_default();
        return Err(RpcError::internal(format!(
            "OAuth token exchange failed ({status}): {body}"
        )));
    }
    let token_json: serde_json::Value = token_res.json().await.map_err(RpcError::internal)?;
    let access_token = token_json
        .get("access_token")
        .and_then(|v| v.as_str())
        .ok_or_else(|| RpcError::internal("OAuth token response missing access_token"))?;

    let info_res = http
        .get(&provider.userinfo_url)
        .bearer_auth(access_token)
        .header("accept", "application/json")
        .send()
        .await
        .map_err(RpcError::internal)?;
    if !info_res.status().is_success() {
        let status = info_res.status();
        let body = info_res.text().await.unwrap_or_default();
        return Err(RpcError::internal(format!(
            "OAuth userinfo failed ({status}): {body}"
        )));
    }
    let info: serde_json::Value = info_res.json().await.map_err(RpcError::internal)?;

    let provider_user_id = info
        .get("sub")
        .and_then(json_id)
        .or_else(|| info.get("id").and_then(json_id))
        .ok_or_else(|| RpcError::internal("OAuth profile missing subject/id"))?;

    let name = info
        .get("name")
        .and_then(|v| v.as_str())
        .or_else(|| info.get("login").and_then(|v| v.as_str()))
        .unwrap_or("")
        .trim()
        .chars()
        .take(100)
        .collect::<String>();

    let mut email = None;
    let email_verified = info.get("email_verified").and_then(|v| v.as_bool());
    if let Some(raw) = info.get("email").and_then(|v| v.as_str())
        && !raw.is_empty()
        && email_verified != Some(false)
        && provider.emails_url.is_none()
    {
        email = Some(raw.to_string());
    }
    if email.is_none()
        && let Some(emails_url) = &provider.emails_url
    {
        let emails_res = http
            .get(emails_url)
            .bearer_auth(access_token)
            .header("accept", "application/json")
            .send()
            .await
            .map_err(RpcError::internal)?;
        if emails_res.status().is_success()
            && let Ok(list) = emails_res.json::<Vec<serde_json::Value>>().await
        {
            // Prefer primary verified email, else any verified email.
            let pick = list
                .iter()
                .find(|e| {
                    e.get("verified").and_then(|v| v.as_bool()) == Some(true)
                        && e.get("primary").and_then(|v| v.as_bool()) == Some(true)
                })
                .or_else(|| {
                    list.iter()
                        .find(|e| e.get("verified").and_then(|v| v.as_bool()) == Some(true))
                });
            if let Some(e) = pick.and_then(|v| v.get("email")).and_then(|v| v.as_str()) {
                email = Some(e.to_string());
            }
        }
    }
    let email = email
        .ok_or_else(|| RpcError::bad_request("OAuth account has no verified email address"))?;
    let email = normalize_email(&email)?;

    Ok(OAuthProfile {
        provider_user_id,
        email,
        name,
    })
}

fn json_id(v: &serde_json::Value) -> Option<String> {
    match v {
        serde_json::Value::String(s) if !s.is_empty() => Some(s.clone()),
        serde_json::Value::Number(n) => Some(n.to_string()),
        _ => None,
    }
}

async fn upsert_oauth_user(
    pool: &SqlitePool,
    auth: &Auth,
    provider: &str,
    profile: &OAuthProfile,
) -> Result<Uuid, RpcError> {
    let mut tx = crate::db::begin(pool).await?;

    // 1. Existing linked OAuth account.
    if let Some(user_id) = sqlx::query_scalar::<_, Uuid>(
        "SELECT user_id FROM northstack_accounts WHERE provider = $1 AND provider_user_id = $2",
    )
    .bind(provider)
    .bind(&profile.provider_user_id)
    .fetch_optional(&mut *tx)
    .await?
    {
        tx.commit().await?;
        return Ok(user_id);
    }

    // 2. Existing user with the same verified email -> link account.
    let user_id = if let Some(existing) =
        sqlx::query_scalar::<_, Uuid>("SELECT id FROM northstack_users WHERE email = $1")
            .bind(&profile.email)
            .fetch_optional(&mut *tx)
            .await?
    {
        existing
    } else {
        if !auth.signup_allowed() {
            return Err(RpcError::forbidden("signups are disabled"));
        }
        let id = Uuid::now_v7();
        // "!" is never a valid Argon2 PHC string, so password login cannot match.
        sqlx::query(
            "INSERT INTO northstack_users (id, email, name, password_hash)
             VALUES ($1, $2, $3, '!')",
        )
        .bind(id)
        .bind(&profile.email)
        .bind(&profile.name)
        .execute(&mut *tx)
        .await?;
        id
    };

    sqlx::query(
        "INSERT INTO northstack_accounts (provider, provider_user_id, user_id)
         VALUES ($1, $2, $3)
         ON CONFLICT (provider, provider_user_id) DO NOTHING",
    )
    .bind(provider)
    .bind(&profile.provider_user_id)
    .bind(user_id)
    .execute(&mut *tx)
    .await?;

    tx.commit().await?;
    Ok(user_id)
}

/// Only allow relative same-origin paths (prevents open redirects).
fn sanitize_next(raw: Option<&str>) -> String {
    match raw {
        Some(s)
            if s.starts_with('/')
                && !s.starts_with("//")
                && !s.contains('\n')
                && !s.contains('\r') =>
        {
            s.to_string()
        }
        _ => "/".to_string(),
    }
}

fn url_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

pub(crate) fn fallback_base_url(headers: &HeaderMap) -> String {
    request_base_url(headers)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitize_next_blocks_open_redirects() {
        assert_eq!(sanitize_next(Some("/dashboard?tab=1")), "/dashboard?tab=1");
        assert_eq!(sanitize_next(Some("https://evil.com")), "/");
        assert_eq!(sanitize_next(Some("//evil.com")), "/");
        assert_eq!(sanitize_next(Some("/a\nb")), "/");
        assert_eq!(sanitize_next(None), "/");
    }
}
