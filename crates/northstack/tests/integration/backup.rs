//! SQLite backup (`VACUUM INTO`), retention pruning, restore, and cron/job integration.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex};

use axum::extract::{Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, put};
use northstack::testing::db;
use northstack::{App, BackupConfig, S3Config, Storage};
use sqlx::migrate::Migrator;

static NONE: Migrator = Migrator::DEFAULT;

#[tokio::test]
async fn backup_prune_and_restore_round_trip() {
    let db = db(&NONE).await;
    let pool = db.pool();
    sqlx::query("CREATE TABLE items (id INTEGER PRIMARY KEY, name TEXT NOT NULL)")
        .execute(&pool)
        .await
        .unwrap();
    sqlx::query("INSERT INTO items (name) VALUES ('alpha'), ('beta')")
        .execute(&pool)
        .await
        .unwrap();

    let dir = std::env::temp_dir().join(format!(
        "northstack-backups-{}",
        northstack::uuid::Uuid::new_v4()
    ));
    let storage = Storage::local(&dir);
    let cfg = BackupConfig::new(storage.clone()).keep(2);

    // Take 3 backups (spaced slightly so keys are distinct); retention keeps only 2.
    let mut records = Vec::new();
    for i in 0..3 {
        if i > 0 {
            tokio::time::sleep(std::time::Duration::from_millis(5)).await;
        }
        let rec = northstack::backup::run(&pool, &cfg).await.unwrap();
        assert_eq!(rec.status, "ok");
        assert!(rec.size_bytes > 0);
        records.push(rec);
    }

    let stored = storage.list("backups/").await.unwrap();
    assert_eq!(stored.len(), 2, "retention keep=2 should prune oldest");
    assert_eq!(
        northstack::backup::latest_key(&storage, "backups")
            .await
            .unwrap()
            .as_deref(),
        Some(records[2].key.as_str())
    );

    let hist = northstack::backup::history(&pool, 10).await.unwrap();
    assert_eq!(hist.len(), 3);

    // Restore into a fresh database path and verify rows survived intact.
    let restored_path = dir.join("restored.db");
    let size = northstack::backup::restore(&storage, &records[2].key, &restored_path)
        .await
        .unwrap();
    assert_eq!(size as i64, records[2].size_bytes);

    let restored_pool = northstack::db::connect(&format!("sqlite:{}", restored_path.display()), 2)
        .await
        .unwrap();
    let names: Vec<String> = sqlx::query_scalar("SELECT name FROM items ORDER BY id")
        .fetch_all(&restored_pool)
        .await
        .unwrap();
    assert_eq!(names, ["alpha", "beta"]);
    restored_pool.close().await;

    // Corrupt non-SQLite bytes are refused on restore.
    storage
        .put(
            "backups/corrupt.db",
            b"not a sqlite file",
            "application/octet-stream",
        )
        .await
        .unwrap();
    assert!(
        northstack::backup::restore(&storage, "backups/corrupt.db", &restored_path)
            .await
            .is_err()
    );

    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn backup_runs_via_app_cron_and_job_queue() {
    let db = db(&NONE).await;
    let pool = db.pool();
    let dir = std::env::temp_dir().join(format!(
        "northstack-backup-cron-{}",
        northstack::uuid::Uuid::new_v4()
    ));
    let storage = Storage::local(&dir);
    let app = App::<()>::new().backups(BackupConfig::new(storage.clone()).keep(5));

    let fired = app
        .cron_ref()
        .fire(&pool, "northstack.backup", chrono::Utc::now())
        .await
        .unwrap();
    assert!(fired);
    assert_eq!(app.jobs_ref().run_pending(&pool, ()).await.unwrap(), 1);

    let stored = storage.list("backups/").await.unwrap();
    assert_eq!(stored.len(), 1);
    let _ = std::fs::remove_dir_all(&dir);
}

type Keys = Arc<Mutex<BTreeSet<String>>>;

/// Lists like S3: at most 1,000 keys per request, then a token for the rest.
async fn list_page(
    State(keys): State<Keys>,
    Query(query): Query<BTreeMap<String, String>>,
) -> Result<String, StatusCode> {
    let after = match query.get("continuation-token") {
        None => "",
        // Characters that must survive URL encoding, as in real tokens.
        Some(token) => token.strip_prefix("t+/= ").ok_or(StatusCode::BAD_REQUEST)?,
    };
    let keys = keys.lock().unwrap();
    let rest: Vec<&String> = keys
        .iter()
        .filter(|k| k.starts_with(&query["prefix"]) && k.as_str() > after)
        .collect();
    let page = &rest[..rest.len().min(1000)];
    let mut xml = format!(
        "<ListBucketResult><IsTruncated>{}</IsTruncated>",
        page.len() < rest.len()
    );
    if page.len() < rest.len() {
        let last = page[page.len() - 1];
        xml += &format!("<NextContinuationToken>t+/= {last}</NextContinuationToken>");
    }
    for key in page {
        xml += &format!("<Contents><Key>{key}</Key><Size>1</Size></Contents>");
    }
    Ok(xml + "</ListBucketResult>")
}

#[tokio::test]
async fn restore_and_retention_see_every_page_of_backups_in_s3() {
    // Old backups, in the order of their names, next to another app's files.
    let old: Vec<String> = (0..2500)
        .map(|i| format!("app/backups/20260101T000000_{i:04}Z.db"))
        .collect();
    let keys: Keys = Arc::new(Mutex::new(old.iter().cloned().collect()));
    keys.lock().unwrap().insert("app/other/z.db".into());
    let s3 = axum::Router::new()
        .route("/bucket", get(list_page))
        .route(
            "/bucket/{*key}",
            put(
                |State(keys): State<Keys>, Path(key): Path<String>| async move {
                    keys.lock().unwrap().insert(key);
                },
            )
            .delete(
                |State(keys): State<Keys>, Path(key): Path<String>| async move {
                    keys.lock().unwrap().remove(&key);
                },
            ),
        )
        .with_state(keys.clone());
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("http://{}", listener.local_addr().unwrap());
    let server = tokio::spawn(async move { axum::serve(listener, s3).await });
    let storage = Storage::s3(S3Config {
        endpoint,
        bucket: "bucket".into(),
        region: "auto".into(),
        access_key_id: "id".into(),
        secret_access_key: "secret".into(),
        prefix: "app".into(),
    });

    // What `app restore --latest` picks.
    let latest = northstack::backup::latest_key(&storage, "backups")
        .await
        .unwrap();
    assert_eq!(latest.as_deref(), Some("backups/20260101T000000_2499Z.db"));
    assert_eq!(storage.list("").await.unwrap().len(), 2501);

    // Retention keeps the newest, also when it keeps more than one page.
    let db = db(&NONE).await;
    let cfg = BackupConfig::new(storage.clone()).keep(1200);
    let new = northstack::backup::run(&db.pool(), &cfg).await.unwrap();
    let mut expected: BTreeSet<String> = old[2500 - 1199..].iter().cloned().collect();
    expected.insert(format!("app/{}", new.key));
    expected.insert("app/other/z.db".into());
    assert!(
        *keys.lock().unwrap() == expected,
        "{} files left",
        keys.lock().unwrap().len()
    );
    let latest = northstack::backup::latest_key(&storage, "backups")
        .await
        .unwrap();
    assert_eq!(latest, Some(new.key));
    server.abort();
}
