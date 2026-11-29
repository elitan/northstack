//! Storage tests: local disk backend and S3 SigV4 backend against a mock HTTP server.

use std::collections::BTreeMap;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::Bytes;
use axum::extract::{Path, Query, State};
use axum::http::{HeaderMap, StatusCode};
use axum::response::IntoResponse;
use axum::routing::{get, put};
use northstack::{S3Config, Storage};

#[tokio::test]
async fn local_storage_put_get_list_delete() {
    let dir = std::env::temp_dir().join(format!(
        "northstack-storage-{}",
        northstack::uuid::Uuid::new_v4()
    ));
    let storage = Storage::local(&dir);

    assert!(!storage.exists("docs/hello.txt").await.unwrap());
    assert!(storage.get("docs/hello.txt").await.unwrap().is_none());

    storage
        .put("docs/hello.txt", b"hello world", "text/plain")
        .await
        .unwrap();
    storage
        .put("docs/nested/a.json", b"{}", "application/json")
        .await
        .unwrap();
    storage
        .put("other/x.bin", b"\x01\x02", "application/octet-stream")
        .await
        .unwrap();

    assert!(storage.exists("docs/hello.txt").await.unwrap());
    let obj = storage.get("docs/hello.txt").await.unwrap().unwrap();
    assert_eq!(obj.bytes, b"hello world");
    assert!(obj.content_type.starts_with("text/plain"));

    let listed = storage.list("docs/").await.unwrap();
    let keys: Vec<&str> = listed.iter().map(|o| o.key.as_str()).collect();
    assert_eq!(keys, ["docs/hello.txt", "docs/nested/a.json"]);

    storage.delete("docs/hello.txt").await.unwrap();
    assert!(!storage.exists("docs/hello.txt").await.unwrap());
    // Deleting again is idempotent.
    storage.delete("docs/hello.txt").await.unwrap();

    // Path traversal is rejected.
    assert!(
        storage
            .put("../escape.txt", b"x", "text/plain")
            .await
            .is_err()
    );

    // Presign returns None for local storage.
    assert!(
        storage
            .presign_get("other/x.bin", Duration::from_secs(60))
            .unwrap()
            .is_none()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

type MockBucket = Arc<Mutex<BTreeMap<String, (Vec<u8>, String)>>>;

#[tokio::test]
async fn s3_storage_put_get_head_list_delete_and_presign() {
    let bucket: MockBucket = Arc::new(Mutex::new(BTreeMap::new()));

    let app = axum::Router::new()
        .route(
            "/my-bucket",
            get(
                |State(b): State<MockBucket>,
                 headers: HeaderMap,
                 Query(q): Query<BTreeMap<String, String>>| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if !auth.starts_with("AWS4-HMAC-SHA256 ") {
                        return StatusCode::FORBIDDEN.into_response();
                    }
                    let prefix = q.get("prefix").map(String::as_str).unwrap_or("");
                    let mut xml = String::from("<ListBucketResult>");
                    for (k, (bytes, _)) in b.lock().unwrap().iter() {
                        if k.starts_with(prefix) {
                            xml.push_str(&format!(
                                "<Contents><Key>{k}</Key><Size>{}</Size></Contents>",
                                bytes.len()
                            ));
                        }
                    }
                    xml.push_str("</ListBucketResult>");
                    (StatusCode::OK, xml).into_response()
                },
            ),
        )
        .route(
            "/my-bucket/{*key}",
            put(
                |State(b): State<MockBucket>,
                 Path(key): Path<String>,
                 headers: HeaderMap,
                 body: Bytes| async move {
                    let auth = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("");
                    if !auth.starts_with("AWS4-HMAC-SHA256 ") {
                        return StatusCode::FORBIDDEN;
                    }
                    let ct = headers
                        .get("content-type")
                        .and_then(|v| v.to_str().ok())
                        .unwrap_or("application/octet-stream")
                        .to_string();
                    b.lock().unwrap().insert(key, (body.to_vec(), ct));
                    StatusCode::OK
                },
            )
            .get(
                |State(b): State<MockBucket>,
                 Path(key): Path<String>,
                 headers: HeaderMap,
                 Query(q): Query<BTreeMap<String, String>>| async move {
                    let signed_header = headers
                        .get("authorization")
                        .and_then(|v| v.to_str().ok())
                        .is_some_and(|a| a.starts_with("AWS4-HMAC-SHA256 "));
                    let presigned = q.contains_key("X-Amz-Signature");
                    if !signed_header && !presigned {
                        return StatusCode::FORBIDDEN.into_response();
                    }
                    match b.lock().unwrap().get(&key).cloned() {
                        Some((bytes, ct)) => {
                            ([(axum::http::header::CONTENT_TYPE, ct)], bytes).into_response()
                        }
                        None => StatusCode::NOT_FOUND.into_response(),
                    }
                },
            )
            .head(
                |State(b): State<MockBucket>, Path(key): Path<String>| async move {
                    if b.lock().unwrap().contains_key(&key) {
                        StatusCode::OK
                    } else {
                        StatusCode::NOT_FOUND
                    }
                },
            )
            .delete(
                |State(b): State<MockBucket>, Path(key): Path<String>| async move {
                    b.lock().unwrap().remove(&key);
                    StatusCode::NO_CONTENT
                },
            ),
        )
        .with_state(bucket);

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let addr = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let _ = axum::serve(listener, app).await;
    });

    let storage = Storage::s3(S3Config {
        endpoint: format!("http://{addr}"),
        bucket: "my-bucket".into(),
        region: "us-east-1".into(),
        access_key_id: "AKIA_TEST".into(),
        secret_access_key: "SECRET_TEST".into(),
        prefix: "app".into(),
    });

    storage
        .put("uploads/a.txt", b"alpha", "text/plain")
        .await
        .unwrap();
    assert!(storage.exists("uploads/a.txt").await.unwrap());
    let obj = storage.get("uploads/a.txt").await.unwrap().unwrap();
    assert_eq!(obj.bytes, b"alpha");
    assert_eq!(obj.content_type, "text/plain");

    let listed = storage.list("uploads/").await.unwrap();
    assert_eq!(listed.len(), 1);
    assert_eq!(listed[0].key, "uploads/a.txt");
    assert_eq!(listed[0].size, 5);

    let presigned = storage
        .presign_get("uploads/a.txt", Duration::from_secs(60))
        .unwrap()
        .unwrap();
    let fetched = reqwest::get(&presigned).await.unwrap();
    assert!(fetched.status().is_success());
    assert_eq!(fetched.bytes().await.unwrap().as_ref(), b"alpha");

    storage.delete("uploads/a.txt").await.unwrap();
    assert!(!storage.exists("uploads/a.txt").await.unwrap());
    assert!(storage.get("uploads/a.txt").await.unwrap().is_none());

    server.abort();
}
