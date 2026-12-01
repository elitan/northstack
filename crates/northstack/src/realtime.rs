//! Built-in realtime server push via Server-Sent Events (`GET /events`).
//!
//! Enable on [`App`](crate::App):
//!
//! ```ignore
//! App::new().realtime(Realtime::new())
//! ```
//!
//! - In RPC procedures, publish through `ctx.realtime()`:
//!   - `rt.invalidate("notes")` / `rt.invalidate_org(org.id, "notes")` /
//!     `rt.invalidate_user(user.id, "notes")` — connected browsers automatically
//!     refetch matching TanStack Query caches.
//!   - `rt.publish("chat.message", &msg)` / `rt.publish_org(...)` /
//!     `rt.publish_user(...)` — delivered to `useRealtime("chat.message", ...)` on
//!     matching browsers.
//! - From background jobs, share a cloned [`Realtime`] handle in `AppState`
//!   (it wraps an `Arc`, so cloning is cheap and isolated per [`App`]).
//! - When [`App::auth`](crate::App::auth) is enabled, `GET /events` requires an
//!   authenticated session by default (`401 UNAUTHORIZED` otherwise) and
//!   automatically scopes events to the session's user and active organization.
//!   Call [`Realtime::allow_anonymous`] to also allow unauthenticated visitors
//!   to receive global events.

use std::convert::Infallible;
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::Router;
use axum::extract::State;
use axum::http::header::{CACHE_CONTROL, HeaderName, HeaderValue};
use axum::http::request::Parts;
use axum::response::sse::{Event, KeepAlive, Sse};
use axum::response::{IntoResponse, Response};
use axum::routing::get;
use futures_core::Stream;
use serde::Serialize;
use tokio::sync::{broadcast, mpsc};
use tokio_util::sync::CancellationToken;
use uuid::Uuid;

use crate::auth::AuthUser;
use crate::error::RpcError;
use crate::orgs::AuthOrg;

const DEFAULT_CAPACITY: usize = 256;
const DEFAULT_KEEPALIVE: Duration = Duration::from_secs(15);
const CLIENT_QUEUE: usize = 64;
const X_ACCEL_BUFFERING: HeaderName = HeaderName::from_static("x-accel-buffering");

#[derive(Debug, Clone, PartialEq, Eq)]
enum Scope {
    All,
    User(Uuid),
    Org(Uuid),
}

#[derive(Debug, Clone)]
enum Payload {
    Invalidate(Vec<String>),
    Event { name: String, data: String },
}

#[derive(Debug, Clone)]
struct Envelope {
    scope: Scope,
    payload: Payload,
}

struct Inner {
    tx: broadcast::Sender<Envelope>,
    subscribers: AtomicUsize,
    capacity: usize,
    allow_anonymous: bool,
    keepalive: Duration,
}

/// Cloneable in-process Server-Sent Events broadcaster and configuration for
/// [`App::realtime`](crate::App::realtime).
///
/// Cloning shares the same underlying hub, so you can pass one clone to
/// `App::realtime` and another into `AppState` for background jobs.
#[derive(Clone)]
pub struct Realtime {
    inner: Arc<Inner>,
}

impl std::fmt::Debug for Realtime {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Realtime")
            .field("subscribers", &self.subscribers())
            .field("allow_anonymous", &self.inner.allow_anonymous)
            .field("keepalive", &self.inner.keepalive)
            .finish()
    }
}

impl Default for Realtime {
    fn default() -> Self {
        Self::new()
    }
}

impl Realtime {
    /// Create a new realtime hub with default settings (256-message buffer,
    /// 15 s keepalive, authentication required when `App::auth` is enabled).
    pub fn new() -> Self {
        Self::with_config(DEFAULT_CAPACITY, DEFAULT_KEEPALIVE, false)
    }

    fn with_config(capacity: usize, keepalive: Duration, allow_anonymous: bool) -> Self {
        let capacity = capacity.max(16);
        let (tx, _) = broadcast::channel(capacity);
        Self {
            inner: Arc::new(Inner {
                tx,
                subscribers: AtomicUsize::new(0),
                capacity,
                allow_anonymous,
                keepalive,
            }),
        }
    }

    /// Allow unauthenticated visitors to connect to `GET /events` even when
    /// [`App::auth`](crate::App::auth) is enabled. Anonymous connections only
    /// receive global events (`invalidate` / `publish`), never user- or
    /// org-scoped events.
    pub fn allow_anonymous(self) -> Self {
        Self::with_config(self.inner.capacity, self.inner.keepalive, true)
    }

    /// Interval between SSE comment keepalive frames (default 15 s).
    pub fn keepalive(self, interval: Duration) -> Self {
        Self::with_config(
            self.inner.capacity,
            interval.max(Duration::from_millis(100)),
            self.inner.allow_anonymous,
        )
    }

    /// Broadcast channel ring-buffer size before slow clients receive a
    /// `resync` event (default 256).
    pub fn capacity(self, capacity: usize) -> Self {
        Self::with_config(capacity, self.inner.keepalive, self.inner.allow_anonymous)
    }

    /// Number of currently connected SSE clients.
    pub fn subscribers(&self) -> usize {
        self.inner.subscribers.load(Ordering::Relaxed)
    }

    // --- Live query invalidation ---------------------------------------------

    /// Invalidate queries matching `key` (e.g. `"notes"` or `"notes.list"`, or
    /// `"*"` for all queries) on every connected client.
    pub fn invalidate(&self, key: impl Into<String>) {
        self.send_invalidate(Scope::All, vec![key.into()]);
    }

    /// Invalidate multiple query keys on every connected client in one event.
    pub fn invalidate_many(&self, keys: impl IntoIterator<Item = impl Into<String>>) {
        self.send_invalidate(Scope::All, keys.into_iter().map(Into::into).collect());
    }

    /// Invalidate queries matching `key` for all active sessions of `user_id`.
    pub fn invalidate_user(&self, user_id: Uuid, key: impl Into<String>) {
        self.send_invalidate(Scope::User(user_id), vec![key.into()]);
    }

    /// Invalidate multiple query keys for all active sessions of `user_id`.
    pub fn invalidate_user_many(
        &self,
        user_id: Uuid,
        keys: impl IntoIterator<Item = impl Into<String>>,
    ) {
        self.send_invalidate(
            Scope::User(user_id),
            keys.into_iter().map(Into::into).collect(),
        );
    }

    /// Invalidate queries matching `key` for all sessions currently active in
    /// `org_id`.
    pub fn invalidate_org(&self, org_id: Uuid, key: impl Into<String>) {
        self.send_invalidate(Scope::Org(org_id), vec![key.into()]);
    }

    /// Invalidate multiple query keys for all sessions currently active in
    /// `org_id`.
    pub fn invalidate_org_many(
        &self,
        org_id: Uuid,
        keys: impl IntoIterator<Item = impl Into<String>>,
    ) {
        self.send_invalidate(
            Scope::Org(org_id),
            keys.into_iter().map(Into::into).collect(),
        );
    }

    // --- Named JSON events ---------------------------------------------------

    /// Publish a named JSON event to every connected client.
    pub fn publish<T: Serialize>(&self, name: impl Into<String>, data: &T) {
        self.send_event(Scope::All, name.into(), data);
    }

    /// Publish a named JSON event to all active sessions of `user_id`.
    pub fn publish_user<T: Serialize>(&self, user_id: Uuid, name: impl Into<String>, data: &T) {
        self.send_event(Scope::User(user_id), name.into(), data);
    }

    /// Publish a named JSON event to all sessions currently active in `org_id`.
    pub fn publish_org<T: Serialize>(&self, org_id: Uuid, name: impl Into<String>, data: &T) {
        self.send_event(Scope::Org(org_id), name.into(), data);
    }

    fn send_invalidate(&self, scope: Scope, keys: Vec<String>) {
        if keys.is_empty() {
            return;
        }
        let _ = self.inner.tx.send(Envelope {
            scope,
            payload: Payload::Invalidate(keys),
        });
    }

    fn send_event<T: Serialize>(&self, scope: Scope, name: String, data: &T) {
        match serde_json::to_string(data) {
            Ok(json) => {
                let _ = self.inner.tx.send(Envelope {
                    scope,
                    payload: Payload::Event { name, data: json },
                });
            }
            Err(err) => {
                tracing::warn!(event = %name, error = %err, "failed to serialize realtime event");
            }
        }
    }
}

#[derive(Clone)]
struct RouteState {
    realtime: Realtime,
    auth_enabled: bool,
    shutdown: CancellationToken,
}

pub(crate) fn router<S: Clone + Send + Sync + 'static>(
    realtime: Realtime,
    auth_enabled: bool,
    shutdown: CancellationToken,
) -> Router<S> {
    let state = RouteState {
        realtime,
        auth_enabled,
        shutdown,
    };
    Router::new()
        .route("/events", get(events_handler))
        .with_state(state)
}

async fn events_handler(State(state): State<RouteState>, parts: Parts) -> Response {
    let user_id = parts.extensions.get::<AuthUser>().map(|u| u.id);
    let org_id = parts.extensions.get::<AuthOrg>().map(|o| o.id);

    if state.auth_enabled && !state.realtime.inner.allow_anonymous && user_id.is_none() {
        return RpcError::unauthorized("not authenticated").into_response();
    }

    let mut rx = state.realtime.inner.tx.subscribe();
    let (tx, out_rx) = mpsc::channel::<Result<Event, Infallible>>(CLIENT_QUEUE);
    let inner = state.realtime.inner.clone();
    let shutdown = state.shutdown.clone();
    let keepalive = inner.keepalive;

    // Immediately queue the `connected` frame so response headers and open
    // state flush right away (including on reconnects).
    let _ = tx.try_send(Ok(Event::default().event("connected").data("{}")));

    inner.subscribers.fetch_add(1, Ordering::Relaxed);
    tokio::spawn(async move {
        struct SubGuard(Arc<Inner>);
        impl Drop for SubGuard {
            fn drop(&mut self) {
                self.0.subscribers.fetch_sub(1, Ordering::Relaxed);
            }
        }
        let _guard = SubGuard(inner);

        loop {
            tokio::select! {
                biased;
                _ = shutdown.cancelled() => break,
                _ = tx.closed() => break,
                msg = rx.recv() => match msg {
                    Ok(env) => {
                        if !matches_scope(&env.scope, user_id, org_id) {
                            continue;
                        }
                        let event = to_sse_event(env.payload);
                        if tx.send(Ok(event)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Lagged(skipped)) => {
                        tracing::debug!(skipped, "realtime subscriber lagged; sending resync");
                        let resync = Event::default().event("resync").data("{}");
                        if tx.send(Ok(resync)).await.is_err() {
                            break;
                        }
                    }
                    Err(broadcast::error::RecvError::Closed) => break,
                }
            }
        }
    });

    let sse = Sse::new(MpscStream(out_rx))
        .keep_alive(KeepAlive::new().interval(keepalive).text("keepalive"));
    let mut res = sse.into_response();
    res.headers_mut()
        .insert(CACHE_CONTROL, HeaderValue::from_static("no-cache"));
    res.headers_mut()
        .insert(X_ACCEL_BUFFERING, HeaderValue::from_static("no"));
    res
}

fn matches_scope(scope: &Scope, user_id: Option<Uuid>, org_id: Option<Uuid>) -> bool {
    match scope {
        Scope::All => true,
        Scope::User(target) => user_id == Some(*target),
        Scope::Org(target) => org_id == Some(*target),
    }
}

fn to_sse_event(payload: Payload) -> Event {
    match payload {
        Payload::Invalidate(keys) => {
            let data = serde_json::json!({ "keys": keys }).to_string();
            Event::default().event("invalidate").data(data)
        }
        Payload::Event { name, data } => {
            // Embed the already-serialized JSON `data` directly inside the
            // outer envelope so we avoid an extra parse/re-serialize pass.
            let name_json = serde_json::to_string(&name).unwrap_or_else(|_| "\"\"".to_string());
            let body = format!("{{\"name\":{name_json},\"data\":{data}}}");
            Event::default().event("event").data(body)
        }
    }
}

struct MpscStream(mpsc::Receiver<Result<Event, Infallible>>);

impl Stream for MpscStream {
    type Item = Result<Event, Infallible>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0.poll_recv(cx)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn scope_matching() {
        let u1 = Uuid::now_v7();
        let u2 = Uuid::now_v7();
        let o1 = Uuid::now_v7();
        let o2 = Uuid::now_v7();

        assert!(matches_scope(&Scope::All, None, None));
        assert!(matches_scope(&Scope::All, Some(u1), Some(o1)));

        assert!(!matches_scope(&Scope::User(u1), None, None));
        assert!(matches_scope(&Scope::User(u1), Some(u1), None));
        assert!(!matches_scope(&Scope::User(u1), Some(u2), None));

        assert!(!matches_scope(&Scope::Org(o1), Some(u1), None));
        assert!(matches_scope(&Scope::Org(o1), Some(u1), Some(o1)));
        assert!(!matches_scope(&Scope::Org(o1), Some(u1), Some(o2)));
    }
}
