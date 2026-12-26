//! End-to-end tests for built-in SSE realtime push (`GET /events` and `ctx.realtime()`).

use std::pin::Pin;
use std::time::Duration;

use axum::body::{Body, BodyDataStream};
use axum::http::{Request, StatusCode};
use futures_core::Stream;
use northstack::testing::{Client, db};
use northstack::{App, Auth, AuthOrg, AuthSession, Ctx, Realtime, Rpc, RpcResult};
use serde_json::{Value, json};
use sqlx::migrate::Migrator;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

static NONE: Migrator = Migrator::DEFAULT;

/// Read SSE frames from a streaming axum response body until `predicate`
/// matches the accumulated text or `timeout` expires.
async fn read_sse_until(
    stream: &mut BodyDataStream,
    timeout: Duration,
    mut predicate: impl FnMut(&str) -> bool,
) -> String {
    let mut acc = String::new();
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    while !predicate(&acc) {
        let next_chunk = std::future::poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx));
        tokio::select! {
            _ = &mut deadline => break,
            chunk = next_chunk => match chunk {
                Some(Ok(bytes)) => acc.push_str(&String::from_utf8_lossy(&bytes)),
                Some(Err(e)) => panic!("SSE body error: {e}"),
                None => break,
            }
        }
    }
    acc
}

/// Drain the SSE stream and assert it reaches clean EOF (`None`) before `timeout`.
async fn assert_sse_eof(stream: &mut BodyDataStream, timeout: Duration) -> String {
    let mut acc = String::new();
    let deadline = tokio::time::sleep(timeout);
    tokio::pin!(deadline);

    loop {
        let next_chunk = std::future::poll_fn(|cx| Pin::new(&mut *stream).poll_next(cx));
        tokio::select! {
            _ = &mut deadline => panic!("timed out waiting for SSE EOF; buffered so far: {acc:?}"),
            chunk = next_chunk => match chunk {
                Some(Ok(bytes)) => acc.push_str(&String::from_utf8_lossy(&bytes)),
                Some(Err(e)) => panic!("SSE body error: {e}"),
                None => return acc,
            }
        }
    }
}

/// Poll until `rt.subscribers() == expected` or panic after `timeout`.
async fn wait_for_subscribers(rt: &Realtime, expected: usize, timeout: Duration) {
    let deadline = tokio::time::Instant::now() + timeout;
    loop {
        if rt.subscribers() == expected {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for subscribers == {expected}, got {}",
            rt.subscribers()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

async fn open_sse(
    router: &axum::Router,
    cookie: Option<&str>,
    accept_encoding: Option<&str>,
) -> axum::response::Response {
    let mut builder = Request::builder().method("GET").uri("/events");
    if let Some(c) = cookie {
        builder = builder.header("cookie", c);
    }
    if let Some(enc) = accept_encoding {
        builder = builder.header("accept-encoding", enc);
    }
    router
        .clone()
        .oneshot(builder.body(Body::empty()).unwrap())
        .await
        .unwrap()
}

/// The `invalidate` events in an SSE stream: keys, and `at` as (instance, number).
fn invalidations(stream: &str) -> Vec<(Vec<String>, (String, u64))> {
    stream
        .split("event: invalidate\ndata: ")
        .skip(1)
        .map(|rest| {
            let data: Value = serde_json::from_str(rest.lines().next().unwrap()).unwrap();
            let keys = serde_json::from_value(data["keys"].clone()).unwrap();
            (keys, parse_at(data["at"].as_str().unwrap()))
        })
        .collect()
}

fn parse_at(at: &str) -> (String, u64) {
    let (instance, change) = at.split_once('.').unwrap();
    (instance.to_string(), change.parse().unwrap())
}

async fn notify_proc(ctx: Ctx<()>, input: String) -> RpcResult<()> {
    let rt = ctx.realtime().expect("realtime enabled");
    rt.invalidate("items");
    rt.publish("items.created", &json!({ "name": input }));
    Ok(())
}

#[tokio::test]
async fn sse_stream_invalidate_publish_and_no_gzip() {
    let db = db(&NONE).await;
    let rt = Realtime::new();
    let app = App::new()
        .realtime(rt.clone())
        .rpc(Rpc::new().mutation("items.notify", notify_proc));
    let shutdown = CancellationToken::new();
    let router = app.router_with_shutdown((), db.pool(), Duration::from_secs(30), shutdown.clone());

    assert_eq!(rt.subscribers(), 0);
    // Request gzip to prove CompressionLayer never compresses/buffers SSE.
    let res = open_sse(&router, None, Some("gzip")).await;
    assert_eq!(res.status(), StatusCode::OK);
    assert!(
        res.headers()
            .get("content-type")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("text/event-stream")
    );
    assert_eq!(
        res.headers().get("cache-control").unwrap(),
        "no-cache, no-transform"
    );
    assert_eq!(res.headers().get("x-accel-buffering").unwrap(), "no");
    assert!(
        res.headers().get("content-encoding").is_none(),
        "SSE must never be gzip-compressed"
    );

    let mut body = res.into_body().into_data_stream();
    let first = read_sse_until(&mut body, Duration::from_secs(2), |s| {
        s.contains("event: connected")
    })
    .await;
    assert!(first.contains("event: connected\ndata: {}"), "{first}");
    assert_eq!(rt.subscribers(), 1);

    // Publish through an RPC procedure via `ctx.realtime()`.
    let client = Client::new(router.clone());
    let (): () = client.call("items.notify", &"Apollo").await.unwrap();
    // Empty invalidation list must not emit a frame.
    rt.invalidate_many(std::iter::empty::<&str>());
    // Special characters (quotes/newlines) in event names must stay valid single-line JSON.
    rt.publish("quote\"line\nbreak", &json!({ "ok": true }));
    rt.invalidate_many(["items.list", "items.stats"]);

    let stream = read_sse_until(&mut body, Duration::from_secs(2), |s| {
        s.contains("items.stats")
    })
    .await;
    let changes = invalidations(&stream);
    assert_eq!(changes[0].0, ["items"]);
    assert!(
        stream.contains(
            "event: event\ndata: {\"name\":\"items.created\",\"data\":{\"name\":\"Apollo\"}}"
        ),
        "{stream}"
    );
    assert!(
        stream.contains(
            "event: event\ndata: {\"name\":\"quote\\\"line\\nbreak\",\"data\":{\"ok\":true}}"
        ),
        "{stream}"
    );
    assert_eq!(changes[1].0, ["items.list", "items.stats"]);
    assert_eq!(changes.len(), 2, "{stream}");

    // Graceful shutdown closes the SSE stream cleanly (EOF, not timeout) and decrements subscribers.
    shutdown.cancel();
    let rest = assert_sse_eof(&mut body, Duration::from_secs(2)).await;
    assert!(
        rest.is_empty(),
        "expected clean EOF on shutdown, got {rest}"
    );
    wait_for_subscribers(&rt, 0, Duration::from_secs(1)).await;
}

/// Pages skip the echo of their own mutation by comparing its `at` with the
/// `x-northstack-realtime` header of the mutation's response.
#[tokio::test]
async fn mutation_responses_say_which_changes_came_before_them() {
    let db = db(&NONE).await;
    let rt = Realtime::new();
    let router = App::new()
        .realtime(rt.clone())
        .rpc(
            Rpc::new()
                .mutation("items.notify", notify_proc)
                .query("items.read", async |_: Ctx<()>, _: ()| -> RpcResult<()> {
                    Ok(())
                }),
        )
        .router_with_shutdown(
            (),
            db.pool(),
            Duration::from_secs(30),
            CancellationToken::new(),
        );
    let mut body = open_sse(&router, None, None)
        .await
        .into_body()
        .into_data_stream();
    let post = |name: &str, body: &'static str| {
        router.clone().oneshot(
            Request::post(format!("/rpc/{name}"))
                .header("content-type", "application/json")
                .body(Body::from(body))
                .unwrap(),
        )
    };

    rt.invalidate("before");
    let res = post("items.notify", "\"Apollo\"").await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let header = res.headers().get("x-northstack-realtime").unwrap();
    let (instance, answered) = parse_at(header.to_str().unwrap());
    rt.invalidate("after");

    let stream = read_sse_until(&mut body, Duration::from_secs(2), |s| s.contains("after")).await;
    let numbers: Vec<_> = invalidations(&stream)
        .into_iter()
        .map(|(keys, at)| {
            assert_eq!(at.0, instance);
            (keys.concat(), at.1 <= answered)
        })
        .collect();
    assert_eq!(
        numbers,
        [
            ("before".to_string(), true),
            ("items".to_string(), true),
            ("after".to_string(), false)
        ]
    );

    let res = post("items.read", "null").await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    assert!(res.headers().get("x-northstack-realtime").is_none());
}

#[tokio::test]
async fn sse_requires_auth_by_default_and_isolates_users_and_orgs() {
    let db = db(&NONE).await;
    let rt = Realtime::new();
    // Register `.realtime()` before `.auth()` to verify builder order doesn't bypass auth.
    let app = App::new()
        .realtime(rt.clone())
        .auth(Auth::new().organizations());
    let shutdown = CancellationToken::new();
    let router = app.router_with_shutdown((), db.pool(), Duration::from_secs(30), shutdown.clone());

    // Anonymous and invalid-cookie connections are rejected (fail-closed) when App::auth is enabled.
    let anon = open_sse(&router, None, None).await;
    assert_eq!(anon.status(), StatusCode::UNAUTHORIZED);
    let bogus = open_sse(&router, Some("ns_session=bogus-invalid-token"), None).await;
    assert_eq!(bogus.status(), StatusCode::UNAUTHORIZED);

    // Sign up Alice (org A) and Bob (org B) and extract their session cookies.
    let alice_cookie = signup_and_create_org(&router, "alice@example.com", "Org A").await;
    let bob_cookie = signup_and_create_org(&router, "bob@example.com", "Org B").await;

    let mut alice_body = open_sse(&router, Some(&alice_cookie.cookie), None)
        .await
        .into_body()
        .into_data_stream();
    let mut bob_body = open_sse(&router, Some(&bob_cookie.cookie), None)
        .await
        .into_body()
        .into_data_stream();
    read_sse_until(&mut alice_body, Duration::from_secs(2), |s| {
        s.contains("event: connected")
    })
    .await;
    read_sse_until(&mut bob_body, Duration::from_secs(2), |s| {
        s.contains("event: connected")
    })
    .await;
    assert_eq!(rt.subscribers(), 2);

    // Send user-scoped, org-scoped, and global events.
    rt.publish_user(alice_cookie.user_id, "dm", &json!({ "to": "alice" }));
    rt.invalidate_user(alice_cookie.user_id, "inbox");
    rt.invalidate_user_many(alice_cookie.user_id, ["alerts", "unread"]);
    rt.invalidate_org(alice_cookie.org_id, "projects");
    rt.invalidate_org_many(bob_cookie.org_id, ["billing", "seats"]);
    rt.publish_org(bob_cookie.org_id, "org.ping", &json!({ "org": "B" }));
    rt.publish("global.notice", &json!({ "ok": true }));

    let alice_events = read_sse_until(&mut alice_body, Duration::from_secs(2), |s| {
        s.contains("global.notice")
    })
    .await;
    let bob_events = read_sse_until(&mut bob_body, Duration::from_secs(2), |s| {
        s.contains("global.notice")
    })
    .await;

    assert!(alice_events.contains("\"to\":\"alice\""), "{alice_events}");
    assert!(
        alice_events.contains("\"keys\":[\"inbox\"]"),
        "{alice_events}"
    );
    assert!(
        alice_events.contains("\"keys\":[\"alerts\",\"unread\"]"),
        "{alice_events}"
    );
    assert!(
        alice_events.contains("\"keys\":[\"projects\"]"),
        "{alice_events}"
    );
    assert!(
        !alice_events.contains("\"keys\":[\"billing\",\"seats\"]"),
        "{alice_events}"
    );
    assert!(!alice_events.contains("\"org\":\"B\""), "{alice_events}");

    assert!(!bob_events.contains("\"to\":\"alice\""), "{bob_events}");
    assert!(!bob_events.contains("\"keys\":[\"inbox\"]"), "{bob_events}");
    assert!(
        !bob_events.contains("\"keys\":[\"projects\"]"),
        "{bob_events}"
    );
    assert!(
        bob_events.contains("\"keys\":[\"billing\",\"seats\"]"),
        "{bob_events}"
    );
    assert!(bob_events.contains("\"org\":\"B\""), "{bob_events}");
    assert!(bob_events.contains("global.notice"), "{bob_events}");

    shutdown.cancel();
    wait_for_subscribers(&rt, 0, Duration::from_secs(1)).await;
}

#[tokio::test]
async fn sse_allow_anonymous_delivers_only_global_events_and_shares_hub_after_clone() {
    let db = db(&NONE).await;
    // Clone before chaining builder methods (as when storing a handle in AppState)
    // to prove configuration never splits the underlying broadcast hub.
    let rt = Realtime::new();
    let job_handle = rt.clone();
    let app = App::new()
        .auth(Auth::new())
        .realtime(rt.allow_anonymous().keepalive(Duration::from_millis(100)));
    let shutdown = CancellationToken::new();
    let router = app.router_with_shutdown((), db.pool(), Duration::from_secs(30), shutdown.clone());

    let res = open_sse(&router, None, None).await;
    assert_eq!(res.status(), StatusCode::OK);
    let mut body = res.into_body().into_data_stream();
    read_sse_until(&mut body, Duration::from_secs(2), |s| {
        s.contains("event: connected")
    })
    .await;

    // Publish through the pre-builder clone.
    job_handle.publish_user(northstack::uuid::Uuid::now_v7(), "secret", &json!(1));
    job_handle.publish_org(northstack::uuid::Uuid::now_v7(), "org_secret", &json!(2));
    job_handle.publish("public.tick", &json!(3));

    let events = read_sse_until(&mut body, Duration::from_secs(2), |s| {
        s.contains("public.tick")
    })
    .await;
    assert!(!events.contains("secret"), "{events}");
    assert!(!events.contains("org_secret"), "{events}");
    assert!(events.contains("public.tick"), "{events}");

    // Keepalive comment frame arrives within the configured interval.
    let ka = read_sse_until(&mut body, Duration::from_secs(2), |s| {
        s.contains(": keepalive")
    })
    .await;
    assert!(ka.contains(": keepalive"), "{ka}");

    shutdown.cancel();
    wait_for_subscribers(&job_handle, 0, Duration::from_secs(1)).await;
}

#[tokio::test]
async fn sse_lagged_subscriber_receives_resync() {
    let db = db(&NONE).await;
    let rt = Realtime::new().capacity(16);
    let app = App::new().realtime(rt.clone());
    let shutdown = CancellationToken::new();
    let router = app.router_with_shutdown((), db.pool(), Duration::from_secs(30), shutdown.clone());

    let res = open_sse(&router, None, None).await;
    let mut body = res.into_body().into_data_stream();
    read_sse_until(&mut body, Duration::from_secs(2), |s| {
        s.contains("event: connected")
    })
    .await;

    // Overflow both the broadcast ring buffer (16) and the per-client queue (64)
    // without polling the body so the broadcast receiver lags.
    for i in 0..120 {
        rt.publish("burst", &i);
    }

    let events = read_sse_until(&mut body, Duration::from_secs(2), |s| {
        s.contains("event: resync")
    })
    .await;
    assert!(events.contains("event: resync\ndata: {}"), "{events}");

    shutdown.cancel();
    wait_for_subscribers(&rt, 0, Duration::from_secs(1)).await;
}

#[tokio::test]
async fn sse_stalled_subscriber_closes_on_shutdown_and_client_disconnect() {
    let db = db(&NONE).await;
    let rt = Realtime::new().capacity(16);
    let app = App::new().realtime(rt.clone());
    let shutdown = CancellationToken::new();
    let router = app.router_with_shutdown((), db.pool(), Duration::from_secs(30), shutdown.clone());

    // Client disconnect (dropping body stream) decrements subscriber count cleanly.
    {
        let res = open_sse(&router, None, None).await;
        assert_eq!(res.status(), StatusCode::OK);
        let mut body = res.into_body().into_data_stream();
        read_sse_until(&mut body, Duration::from_secs(2), |s| {
            s.contains("event: connected")
        })
        .await;
        assert_eq!(rt.subscribers(), 1);
    }
    wait_for_subscribers(&rt, 0, Duration::from_secs(1)).await;

    // Stalled subscriber with a completely full per-client queue must still exit
    // immediately on shutdown instead of blocking forever in `tx.send().await`.
    let res = open_sse(&router, None, None).await;
    assert_eq!(res.status(), StatusCode::OK);
    let mut stalled_body = res.into_body().into_data_stream();
    read_sse_until(&mut stalled_body, Duration::from_secs(2), |s| {
        s.contains("event: connected")
    })
    .await;
    assert_eq!(rt.subscribers(), 1);

    for i in 0..150 {
        rt.publish("flood", &i);
    }
    // Give the spawned task a chance to fill the per-client mpsc queue and park on `tx.send()`.
    tokio::time::sleep(Duration::from_millis(20)).await;

    shutdown.cancel();
    wait_for_subscribers(&rt, 0, Duration::from_secs(1)).await;
    let _ = assert_sse_eof(&mut stalled_body, Duration::from_secs(2)).await;
}

struct SignedUp {
    user_id: northstack::uuid::Uuid,
    org_id: northstack::uuid::Uuid,
    cookie: String,
}

async fn signup_and_create_org(router: &axum::Router, email: &str, org_name: &str) -> SignedUp {
    let req = Request::builder()
        .method("POST")
        .uri("/rpc/auth.signup")
        .header("content-type", "application/json")
        .body(Body::from(
            json!({ "email": email, "password": "password123" }).to_string(),
        ))
        .unwrap();
    let res = router.clone().oneshot(req).await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let cookie = res
        .headers()
        .get("set-cookie")
        .unwrap()
        .to_str()
        .unwrap()
        .split(';')
        .next()
        .unwrap()
        .to_string();
    let bytes = axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap();
    let session: AuthSession = serde_json::from_slice(&bytes).unwrap();

    let org_req = Request::builder()
        .method("POST")
        .uri("/rpc/orgs.create")
        .header("content-type", "application/json")
        .header("cookie", &cookie)
        .body(Body::from(json!({ "name": org_name }).to_string()))
        .unwrap();
    let org_res = router.clone().oneshot(org_req).await.unwrap();
    assert_eq!(org_res.status(), StatusCode::OK);
    let org_bytes = axum::body::to_bytes(org_res.into_body(), usize::MAX)
        .await
        .unwrap();
    let org: AuthOrg = serde_json::from_slice(&org_bytes).unwrap();
    let _: Value = json!(org.id);

    SignedUp {
        user_id: session.user.id,
        org_id: org.id,
        cookie,
    }
}
