//! Transactional email delivery: local DB capture, job queue integration,
//! and HTTP transports (Resend / webhook).

use std::sync::{Arc, Mutex};

use axum::Json;
use axum::http::{HeaderMap, StatusCode};
use axum::routing::post;
use northstack::testing::db;
use northstack::{App, Email, Mailer};
use serde_json::Value;
use sqlx::migrate::Migrator;

static NONE: Migrator = Migrator::DEFAULT;

#[tokio::test]
async fn enqueue_is_transactional_and_captures_in_db() {
    let db = db(&NONE).await;
    let pool = db.pool();

    // Rolled-back transaction must not enqueue or send an email.
    let mut tx = northstack::db::begin(&pool).await.unwrap();
    northstack::mail::enqueue(
        &mut *tx,
        Email::new("nobody@example.com", "Rolled back", "gone"),
    )
    .await
    .unwrap();
    tx.rollback().await.unwrap();

    // Committed transaction enqueues the job; running pending jobs captures it.
    let mut tx = northstack::db::begin(&pool).await.unwrap();
    northstack::mail::enqueue(
        &mut *tx,
        Email::new("alice@example.com", "Welcome", "Hello Alice!").html("<p>Hello Alice!</p>"),
    )
    .await
    .unwrap();
    tx.commit().await.unwrap();

    let app = App::<()>::new().mailer(Mailer::capture("app@example.com"));
    assert_eq!(app.jobs_ref().run_pending(&pool, ()).await.unwrap(), 1);

    let sent = northstack::mail::sent(&pool).await.unwrap();
    assert_eq!(sent.len(), 1);
    assert_eq!(sent[0].recipient, "alice@example.com");
    assert_eq!(sent[0].sender, "app@example.com");
    assert_eq!(sent[0].subject, "Welcome");
    assert_eq!(sent[0].text_body, "Hello Alice!");
    assert_eq!(sent[0].html_body.as_deref(), Some("<p>Hello Alice!</p>"));
    assert_eq!(sent[0].status, "captured");
}

type RecordedCalls = Arc<Mutex<Vec<(Option<String>, Value)>>>;

#[tokio::test]
async fn resend_and_webhook_transports_post_json_and_auth_header() {
    let received: RecordedCalls = Arc::new(Mutex::new(Vec::new()));
    let state = received.clone();
    let router = axum::Router::new().route(
        "/send",
        post(move |headers: HeaderMap, Json(body): Json<Value>| {
            let state = state.clone();
            async move {
                let auth = headers
                    .get("authorization")
                    .and_then(|v| v.to_str().ok())
                    .map(str::to_string);
                state.lock().unwrap().push((auth, body));
                (StatusCode::OK, Json(serde_json::json!({ "id": "ok" })))
            }
        }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, router).await;
    });

    let db = db(&NONE).await;
    let pool = db.pool();
    let endpoint = format!("http://{addr}/send");

    // Resend transport.
    let resend = Mailer::resend_with_endpoint("re_secret", "hi@example.com", &endpoint);
    resend
        .send(
            &pool,
            &Email::new("bob@example.com", "Reset", "token=123").html("<b>token=123</b>"),
        )
        .await
        .unwrap();

    // Webhook transport.
    let webhook = Mailer::webhook(&endpoint, Some("wh_secret".into()), "hi@example.com");
    webhook
        .send(&pool, &Email::new("carol@example.com", "Invite", "join"))
        .await
        .unwrap();

    server.abort();

    let calls = received.lock().unwrap().clone();
    assert_eq!(calls.len(), 2);
    assert_eq!(calls[0].0.as_deref(), Some("Bearer re_secret"));
    assert_eq!(calls[0].1["to"], serde_json::json!(["bob@example.com"]));
    assert_eq!(calls[0].1["subject"], "Reset");
    assert_eq!(calls[0].1["html"], "<b>token=123</b>");

    assert_eq!(calls[1].0.as_deref(), Some("Bearer wh_secret"));
    assert_eq!(calls[1].1["to"], "carol@example.com");
    assert_eq!(calls[1].1["subject"], "Invite");

    let sent = northstack::mail::sent(&pool).await.unwrap();
    assert_eq!(sent.len(), 2);
    assert!(sent.iter().all(|e| e.status == "sent"));
}

#[tokio::test]
async fn emails_are_tried_for_85_minutes_while_the_provider_is_down() {
    let router = axum::Router::new().route(
        "/mail",
        post(|| async { (StatusCode::SERVICE_UNAVAILABLE, "down") }),
    );
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}/mail", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await.unwrap() });

    let db = db(&NONE).await;
    let pool = db.pool();
    let email = || Email::new("alice@example.com", "Welcome", "Hello Alice!");
    let new = northstack::mail::enqueue(&pool, email()).await.unwrap();
    // One from before the upgrade to 10 attempts: its row says 5.
    let old = northstack::mail::enqueue(&pool, email()).await.unwrap();
    sqlx::query("UPDATE northstack_jobs SET max_attempts = 5 WHERE id = $1")
        .bind(old)
        .execute(&pool)
        .await
        .unwrap();

    let app = App::<()>::new().mailer(Mailer::webhook(url, None, "app@example.com"));
    let mut waited = std::collections::HashMap::from([(new, 0), (old, 0)]);
    while app.jobs_ref().run_pending(&pool, ()).await.unwrap() > 0 {
        let waiting: Vec<(i64, i64)> = sqlx::query_as(
            "SELECT id, unixepoch(run_at) - unixepoch(updated_at)
             FROM northstack_jobs WHERE status = 'queued'",
        )
        .fetch_all(&pool)
        .await
        .unwrap();
        for (id, seconds) in waiting {
            *waited.get_mut(&id).unwrap() += seconds;
        }
        // Instead of waiting.
        sqlx::query("UPDATE northstack_jobs SET run_at = updated_at WHERE status = 'queued'")
            .execute(&pool)
            .await
            .unwrap();
    }

    let jobs: Vec<(i64, String, i32)> =
        sqlx::query_as("SELECT id, status, attempts FROM northstack_jobs ORDER BY id")
            .fetch_all(&pool)
            .await
            .unwrap();
    assert_eq!(
        jobs,
        [(new, "dead".to_string(), 10), (old, "dead".to_string(), 5)]
    );
    assert_eq!((waited[&new], waited[&old]), (85 * 60 + 10, 150));
}
