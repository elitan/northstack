//! Integration tests for flat ID-addressed file uploads and downloads (`northstack::files`).

use std::path::PathBuf;
use std::time::Duration;

use axum::http::StatusCode;
use northstack::testing::{Client, db};
use northstack::{
    App, Auth, AuthOrg, AuthSession, FileRecord, Files, OrgInvite, PutFileOptions, Storage,
};
use serde_json::json;
use sqlx::migrate::Migrator;

static NONE: Migrator = Migrator::DEFAULT;

struct TempDir(PathBuf);

impl TempDir {
    fn new(prefix: &str) -> Self {
        Self(std::env::temp_dir().join(format!(
            "northstack-{prefix}-{}",
            northstack::uuid::Uuid::new_v4()
        )))
    }
}

impl Drop for TempDir {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

#[tokio::test]
async fn flat_upload_download_delete_without_auth() {
    let db = db(&NONE).await;
    let dir = TempDir::new("files-noauth");
    let storage = Storage::local(&dir.0);

    let app = App::<()>::new().files(Files::new(storage.clone()).max_bytes(16));
    let client = Client::new(app.router((), db.pool(), Duration::from_secs(30)));

    // Empty body is rejected.
    let (status, _) = client.post_bytes("/files", "text/plain", vec![]).await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Oversized body is rejected.
    let (status, _) = client
        .post_bytes("/files", "text/plain", vec![b'x'; 17])
        .await;
    assert_eq!(status, StatusCode::BAD_REQUEST);

    // Upload returns a FileRecord with a UUIDv7 ID and stores the blob flat (no directories).
    let (status, body) = client
        .post_bytes(
            "/files?filename=report.txt",
            "text/plain; charset=utf-8",
            b"hello world".to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK, "{}", String::from_utf8_lossy(&body));
    let rec: FileRecord = serde_json::from_slice(&body).unwrap();
    assert_eq!(rec.filename, "report.txt");
    assert_eq!(rec.content_type, "text/plain");
    assert_eq!(rec.size_bytes, 11);
    assert!(!rec.public);
    assert!(rec.uploaded_by.is_none());
    assert!(rec.org_id.is_none());

    // Stored flat under its exact UUID with zero subdirectories.
    let objects = storage.list("").await.unwrap();
    assert_eq!(objects.len(), 1);
    assert_eq!(objects[0].key, rec.id.to_string());
    assert!(!objects[0].key.contains('/'));

    // GET returns exact bytes, Content-Type, nosniff, and immutable Cache-Control.
    let (status, headers, bytes) = client.get_response(&format!("/files/{}", rec.id)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"hello world");
    assert_eq!(headers.get("content-type").unwrap(), "text/plain");
    assert_eq!(headers.get("x-content-type-options").unwrap(), "nosniff");
    assert!(
        headers
            .get("cache-control")
            .unwrap()
            .to_str()
            .unwrap()
            .contains("immutable")
    );
    assert!(headers.get("content-disposition").is_none());

    // ?download=1 adds Content-Disposition: attachment.
    let (status, headers, _) = client
        .get_response(&format!("/files/{}?download=1", rec.id))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        headers.get("content-disposition").unwrap(),
        "attachment; filename=\"report.txt\""
    );

    // Active scriptable MIME types (HTML, SVG) are forced to attachment to prevent XSS.
    for (ct, name) in [("text/html", "evil.html"), ("image/svg+xml", "icon.svg")] {
        let (status, body) = client
            .post_bytes(&format!("/files?filename={name}"), ct, b"<svg/>".to_vec())
            .await;
        assert_eq!(status, StatusCode::OK);
        let active: FileRecord = serde_json::from_slice(&body).unwrap();
        let (status, headers, _) = client.get_response(&format!("/files/{}", active.id)).await;
        assert_eq!(status, StatusCode::OK);
        assert!(
            headers
                .get("content-disposition")
                .unwrap()
                .to_str()
                .unwrap()
                .starts_with("attachment")
        );
    }

    // Invalid and missing IDs return 404.
    let (status, _) = client.get("/files/not-a-uuid").await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    let (status, _) = client
        .get(&format!("/files/{}", northstack::uuid::Uuid::now_v7()))
        .await;
    assert_eq!(status, StatusCode::NOT_FOUND);

    // DELETE removes both DB row and blob.
    let (status, body) = client.delete(&format!("/files/{}", rec.id)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(
        serde_json::from_slice::<serde_json::Value>(&body).unwrap(),
        json!({ "deleted": true })
    );
    let (status, _) = client.get(&format!("/files/{}", rec.id)).await;
    assert_eq!(status, StatusCode::NOT_FOUND);
    assert!(!storage.exists(&rec.id.to_string()).await.unwrap());
}

#[tokio::test]
async fn b2c_auth_without_orgs_scopes_private_files_to_uploader() {
    let db = db(&NONE).await;
    let dir = TempDir::new("files-b2c");
    let storage = Storage::local(&dir.0);

    let app = App::<()>::new()
        .auth(Auth::new())
        .files(Files::new(storage.clone()));
    let router = app.router((), db.pool(), Duration::from_secs(30));

    let anon = Client::new(router.clone());
    let alice = Client::new(router.clone());
    let bob = Client::new(router.clone());

    // Unauthenticated upload is rejected.
    let (status, _) = anon
        .post_bytes("/files?filename=a.txt", "text/plain", b"hi".to_vec())
        .await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let alice_sess: AuthSession = alice
        .call(
            "auth.signup",
            &json!({ "email": "alice@example.com", "password": "password123", "name": "Alice" }),
        )
        .await
        .unwrap();
    let _: AuthSession = bob
        .call(
            "auth.signup",
            &json!({ "email": "bob@example.com", "password": "password123", "name": "Bob" }),
        )
        .await
        .unwrap();

    // Alice uploads a private file (no org_id).
    let (status, body) = alice
        .post_bytes(
            "/files?filename=diary.txt",
            "text/plain",
            b"alice secret".to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let private_file: FileRecord = serde_json::from_slice(&body).unwrap();
    assert_eq!(private_file.uploaded_by, Some(alice_sess.user.id));
    assert_eq!(private_file.org_id, None);
    assert!(!private_file.public);

    // Alice can download; anon gets 401; another B2C user (Bob) gets 403.
    let (status, bytes) = alice.get(&format!("/files/{}", private_file.id)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"alice secret");

    let (status, _) = anon.get(&format!("/files/{}", private_file.id)).await;
    assert_eq!(status, StatusCode::UNAUTHORIZED);

    let (status, _) = bob.get(&format!("/files/{}", private_file.id)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // A matching ETag or a range is no way around that.
    let tag = format!("\"{}\"", private_file.id);
    for (name, value) in [("if-none-match", tag.as_str()), ("range", "bytes=0-1")] {
        for (client, want) in [
            (&anon, StatusCode::UNAUTHORIZED),
            (&bob, StatusCode::FORBIDDEN),
        ] {
            let client = client.clone().with_header(name, value);
            let (status, _) = client.get(&format!("/files/{}", private_file.id)).await;
            assert_eq!(status, want, "{name}");
        }
    }

    // Bob cannot delete Alice's file.
    let (status, _) = bob.delete(&format!("/files/{}", private_file.id)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Alice uploads a public file (e.g. avatar): anyone can download it.
    let (status, body) = alice
        .post_bytes(
            "/files?filename=avatar.png&public=true",
            "image/png",
            b"PNG".to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let public_file: FileRecord = serde_json::from_slice(&body).unwrap();
    assert!(public_file.public);

    let (status, headers, bytes) = anon
        .get_response(&format!("/files/{}", public_file.id))
        .await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"PNG");
    assert!(
        headers
            .get("cache-control")
            .unwrap()
            .to_str()
            .unwrap()
            .starts_with("public,")
    );
    let (status, _) = bob.get(&format!("/files/{}", public_file.id)).await;
    assert_eq!(status, StatusCode::OK);

    // Cross-origin POST / DELETE are blocked by CSRF check.
    let evil = alice
        .clone()
        .with_header("host", "app.example.com")
        .with_header("origin", "https://evil.example");
    let (status, _) = evil.post_bytes("/files", "text/plain", b"x".to_vec()).await;
    assert_eq!(status, StatusCode::FORBIDDEN);
    let (status, _) = evil.delete(&format!("/files/{}", private_file.id)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Alice can delete her own file.
    let (status, _) = alice.delete(&format!("/files/{}", private_file.id)).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn b2b_orgs_share_private_files_and_enforce_roles() {
    let db = db(&NONE).await;
    let dir = TempDir::new("files-b2b");
    let storage = Storage::local(&dir.0);

    let app = App::<()>::new()
        .auth(Auth::new().organizations())
        .files(Files::new(storage).allow_public_uploads(false));
    let router = app.router((), db.pool(), Duration::from_secs(30));

    let alice = Client::new(router.clone());
    let bob = Client::new(router.clone());
    let carol = Client::new(router.clone());

    for (client, email, name) in [
        (&alice, "alice@example.com", "Alice"),
        (&bob, "bob@example.com", "Bob"),
        (&carol, "carol@example.com", "Carol"),
    ] {
        let _: AuthSession = client
            .call(
                "auth.signup",
                &json!({ "email": email, "password": "password123", "name": name }),
            )
            .await
            .unwrap();
    }

    // Alice creates Acme and invites Bob as a Member.
    let acme: AuthOrg = alice
        .call("orgs.create", &json!({ "name": "Acme" }))
        .await
        .unwrap();
    let invite: OrgInvite = alice
        .call("orgs.invite", &json!({ "email": "bob@example.com" }))
        .await
        .unwrap();
    let _: AuthOrg = bob
        .call("orgs.acceptInvite", &json!({ "token": invite.token }))
        .await
        .unwrap();

    // Carol is in her own separate org.
    let _: AuthOrg = carol
        .call("orgs.create", &json!({ "name": "Other" }))
        .await
        .unwrap();

    // allow_public_uploads(false) rejects ?public=true.
    let (status, _) = alice
        .post_bytes("/files?public=true", "text/plain", b"pub".to_vec())
        .await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Alice uploads a private file in Acme.
    let (status, body) = alice
        .post_bytes(
            "/files?filename=invoice.pdf",
            "application/pdf",
            b"%PDF".to_vec(),
        )
        .await;
    assert_eq!(status, StatusCode::OK);
    let acme_file: FileRecord = serde_json::from_slice(&body).unwrap();
    assert_eq!(acme_file.org_id, Some(acme.id));

    // Fellow Acme member Bob can download; outsider Carol gets 403.
    let (status, bytes) = bob.get(&format!("/files/{}", acme_file.id)).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(bytes, b"%PDF");

    let (status, _) = carol.get(&format!("/files/{}", acme_file.id)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Member Bob cannot delete Alice's upload.
    let (status, _) = bob.delete(&format!("/files/{}", acme_file.id)).await;
    assert_eq!(status, StatusCode::FORBIDDEN);

    // Bob uploads a file in Acme; Owner Alice CAN delete it.
    let (status, body) = bob
        .post_bytes("/files?filename=draft.txt", "text/plain", b"draft".to_vec())
        .await;
    assert_eq!(status, StatusCode::OK);
    let bob_file: FileRecord = serde_json::from_slice(&body).unwrap();
    let (status, _) = alice.delete(&format!("/files/{}", bob_file.id)).await;
    assert_eq!(status, StatusCode::OK);
}

#[tokio::test]
async fn server_side_helpers_and_schema_skip() {
    let db = db(&NONE).await;
    let dir = TempDir::new("files-server");
    let storage = Storage::local(&dir.0);

    let rec = northstack::files::put(
        &db,
        &storage,
        b"generated csv",
        "export.csv",
        "text/csv",
        PutFileOptions {
            public: false,
            uploaded_by: None,
            org_id: None,
        },
    )
    .await
    .unwrap();

    let meta = northstack::files::meta(&db, rec.id).await.unwrap().unwrap();
    assert_eq!(meta, rec);

    let (fetched_meta, bytes) = northstack::files::get(&db, &storage, rec.id)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(fetched_meta.id, rec.id);
    assert_eq!(bytes, b"generated csv");

    assert!(
        northstack::files::delete(&db, &storage, rec.id)
            .await
            .unwrap()
    );
    assert!(
        northstack::files::meta(&db, rec.id)
            .await
            .unwrap()
            .is_none()
    );
    assert!(!storage.exists(&rec.id.to_string()).await.unwrap());

    // gen-db skips northstack_files.
    let schema = northstack::schema::Schema::load(&db)
        .await
        .unwrap()
        .render()
        .unwrap();
    assert!(!schema.contains("NorthstackFile"), "{schema}");
}
