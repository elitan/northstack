//! Helpers for integration tests.
//!
//! [`db`] gives every test its own fresh, migrated SQLite file (deleted when
//! the test ends), opened with the same settings as production. Tests run in
//! parallel without sharing data:
//!
//! ```ignore
//! #[tokio::test]
//! async fn creates_note() {
//!     let db = northstack::testing::db(&server::MIGRATOR).await;
//!     let app = server::build();
//!     let client = Client::new(app.router(AppState::new(db.pool()), db.pool(), Duration::from_secs(30)));
//!     ...
//! }
//! ```

use std::collections::BTreeMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};

use axum::body::Body;
use axum::http::header::{COOKIE, SET_COOKIE};
use axum::http::{Request, StatusCode};
use serde::Serialize;
use serde::de::DeserializeOwned;
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use tower::ServiceExt;

use crate::RpcError;

/// A temporary database for one test. Deleted on drop.
pub struct TestDb {
    pool: SqlitePool,
    path: PathBuf,
}

impl TestDb {
    /// The pool (cheap to clone).
    pub fn pool(&self) -> SqlitePool {
        self.pool.clone()
    }
}

impl std::ops::Deref for TestDb {
    type Target = SqlitePool;
    fn deref(&self) -> &SqlitePool {
        &self.pool
    }
}

impl Drop for TestDb {
    fn drop(&mut self) {
        for suffix in ["", "-wal", "-shm"] {
            let mut p = self.path.clone().into_os_string();
            p.push(suffix);
            let _ = std::fs::remove_file(p);
        }
    }
}

/// A fresh database with the framework's and the app's migrations applied.
/// Pass `&sqlx::migrate::Migrator::DEFAULT` for framework tables only.
pub async fn db(migrator: &Migrator) -> TestDb {
    static COUNTER: AtomicU64 = AtomicU64::new(0);
    let nanos = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .map(|d| d.as_nanos())
        .unwrap_or_default();
    let path = std::env::temp_dir().join(format!(
        "northstack-test-{}-{}-{nanos}.db",
        std::process::id(),
        COUNTER.fetch_add(1, Ordering::Relaxed)
    ));
    let url = format!("sqlite:{}", path.display());
    let pool = crate::db::connect(&url, 8)
        .await
        .unwrap_or_else(|e| panic!("creating test database {}: {e:#}", path.display()));
    let db = TestDb { pool, path };
    crate::migrate(&db, migrator)
        .await
        .unwrap_or_else(|e| panic!("migrating test database: {e:#}"));
    db
}

/// In-process HTTP client for an axum router. No network involved.
/// Keeps a cookie jar across requests (like a browser), so calling
/// `auth.signup` or `auth.login` authenticates subsequent calls automatically.
#[derive(Clone)]
pub struct Client {
    router: axum::Router,
    headers: Vec<(String, String)>,
    cookies: Arc<Mutex<BTreeMap<String, String>>>,
}

impl Client {
    pub fn new(router: axum::Router) -> Self {
        Self {
            router,
            headers: Vec::new(),
            cookies: Arc::new(Mutex::new(BTreeMap::new())),
        }
    }

    /// Add a header to every request (e.g. authorization).
    pub fn with_header(mut self, name: &str, value: &str) -> Self {
        self.headers.push((name.to_string(), value.to_string()));
        self
    }

    /// Drop all cookies stored from previous responses.
    pub fn clear_cookies(&self) {
        if let Ok(mut jar) = self.cookies.lock() {
            jar.clear();
        }
    }

    /// Call a procedure and decode the typed result.
    pub async fn call<I: Serialize, O: DeserializeOwned>(
        &self,
        name: &str,
        input: &I,
    ) -> Result<O, RpcError> {
        let (status, body) = self
            .post_raw(&format!("/rpc/{name}"), serde_json::to_vec(input).unwrap())
            .await;
        if status.is_success() {
            Ok(serde_json::from_slice(&body).unwrap_or_else(|e| {
                panic!(
                    "decoding output of {name}: {e}; body: {}",
                    String::from_utf8_lossy(&body)
                )
            }))
        } else {
            Err(serde_json::from_slice(&body).unwrap_or_else(|e| {
                panic!(
                    "decoding error of {name} ({status}): {e}; body: {}",
                    String::from_utf8_lossy(&body)
                )
            }))
        }
    }

    /// POST raw bytes; returns status and body.
    pub async fn post_raw(&self, path: &str, body: Vec<u8>) -> (StatusCode, Vec<u8>) {
        self.post_bytes(path, "application/json", body).await
    }

    /// POST raw bytes with a custom `Content-Type`; returns status and body.
    pub async fn post_bytes(
        &self,
        path: &str,
        content_type: &str,
        body: Vec<u8>,
    ) -> (StatusCode, Vec<u8>) {
        let mut req = Request::post(path).header("content-type", content_type);
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        self.send(req.body(Body::from(body)).unwrap()).await
    }

    /// DELETE a path; returns status and body.
    pub async fn delete(&self, path: &str) -> (StatusCode, Vec<u8>) {
        let mut req = Request::delete(path);
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        self.send(req.body(Body::empty()).unwrap()).await
    }

    /// GET a path; returns status and body.
    pub async fn get(&self, path: &str) -> (StatusCode, Vec<u8>) {
        let (status, _headers, body) = self.get_response(path).await;
        (status, body)
    }

    /// GET a path; returns status, response headers, and body.
    pub async fn get_response(&self, path: &str) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        let mut req = Request::get(path);
        for (k, v) in &self.headers {
            req = req.header(k, v);
        }
        self.send_full(req.body(Body::empty()).unwrap()).await
    }

    async fn send(&self, req: Request<Body>) -> (StatusCode, Vec<u8>) {
        let (status, _headers, body) = self.send_full(req).await;
        (status, body)
    }

    async fn send_full(
        &self,
        mut req: Request<Body>,
    ) -> (StatusCode, axum::http::HeaderMap, Vec<u8>) {
        if !req.headers().contains_key(COOKIE)
            && let Ok(jar) = self.cookies.lock()
            && !jar.is_empty()
        {
            let cookie: String = jar
                .iter()
                .map(|(k, v)| format!("{k}={v}"))
                .collect::<Vec<_>>()
                .join("; ");
            if let Ok(val) = cookie.parse() {
                req.headers_mut().insert(COOKIE, val);
            }
        }
        let res = self
            .router
            .clone()
            .oneshot(req)
            .await
            .expect("router is infallible");
        if let Ok(mut jar) = self.cookies.lock() {
            for header in res.headers().get_all(SET_COOKIE) {
                let Ok(raw) = header.to_str() else { continue };
                let mut parts = raw.split(';');
                let Some((name, value)) = parts.next().and_then(|p| p.trim().split_once('='))
                else {
                    continue;
                };
                let expired = parts.any(|attr| attr.trim().eq_ignore_ascii_case("Max-Age=0"));
                if expired || value.is_empty() {
                    jar.remove(name.trim());
                } else {
                    jar.insert(name.trim().to_string(), value.trim().to_string());
                }
            }
        }
        let status = res.status();
        let headers = res.headers().clone();
        let body = axum::body::to_bytes(res.into_body(), usize::MAX)
            .await
            .unwrap();
        (status, headers, body.to_vec())
    }
}
