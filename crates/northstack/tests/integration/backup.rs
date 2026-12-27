//! SQLite backup (`VACUUM INTO`), retention pruning, restore, and cron/job integration.

use std::collections::{BTreeMap, BTreeSet};
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{DefaultBodyLimit, Path, Query, State};
use axum::http::StatusCode;
use axum::routing::{get, put};
use northstack::testing::{Client, db};
use northstack::{Admin, App, BackupConfig, BackupRecord, S3Config, Storage};
use sqlx::SqlitePool;
use sqlx::migrate::Migrator;
use tokio::sync::{mpsc, oneshot};

use crate::downloads::{ChannelStream, Chunk, s3_at, serve};

static NONE: Migrator = Migrator::DEFAULT;
/// Fails a test that hangs; how long things take never decides a result.
const HANGS: Duration = Duration::from_secs(120);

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

/// Let this much time pass at once.
async fn pass(secs: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(secs)).await;
    tokio::time::resume();
}

async fn eventually<T>(mut check: impl AsyncFnMut() -> Option<T>) -> T {
    let found = async {
        loop {
            if let Some(found) = check().await {
                return found;
            }
            tokio::time::sleep(Duration::from_millis(2)).await;
        }
    };
    tokio::time::timeout(HANGS, found).await.expect("hangs")
}

/// A directory with a database as a crash leaves it: with changes in its WAL.
struct Database(PathBuf);

impl Database {
    const FILES: [(&str, &str); 3] = [
        ("app.db", "old"),
        ("app.db-wal", "wal"),
        ("app.db-shm", "shm"),
    ];

    fn new() -> Self {
        let name = format!("northstack-restore-{}", northstack::uuid::Uuid::new_v4());
        let dir = std::env::temp_dir().join(name);
        std::fs::create_dir(&dir).unwrap();
        for (name, content) in Self::FILES {
            std::fs::write(dir.join(name), content).unwrap();
        }
        Self(dir)
    }

    fn files(&self) -> BTreeMap<String, Vec<u8>> {
        let files = std::fs::read_dir(&self.0).unwrap().map(|f| f.unwrap());
        files
            .map(|f| {
                (
                    f.file_name().into_string().unwrap(),
                    std::fs::read(f.path()).unwrap(),
                )
            })
            .collect()
    }

    /// Wait until the restore has written this much of its download.
    async fn downloaded(&self, bytes: usize) {
        eventually(async || {
            let files = std::fs::read_dir(&self.0).unwrap().map(|f| f.unwrap());
            files
                .filter(|f| f.file_name().to_str().unwrap().contains("restore-"))
                .any(|f| f.metadata().is_ok_and(|m| m.len() == bytes as u64))
                .then_some(())
        })
        .await
    }
}

impl Drop for Database {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.0);
    }
}

/// Start to restore a backup of 30,000 bytes, which S3 sends as the test says.
async fn start_restore(
    database: &Database,
) -> (
    mpsc::Sender<Chunk>,
    tokio::task::JoinHandle<anyhow::Result<u64>>,
) {
    let (send, script) = mpsc::channel(1);
    let script = Arc::new(Mutex::new(Some(script)));
    let object = get(move || async move {
        let script = script.lock().unwrap().take().unwrap();
        let body = Body::from_stream(ChannelStream(script));
        ([("content-length", "30000")], body)
    });
    let storage = s3_at(serve(axum::Router::new().route("/bucket/a.db", object)).await);
    let target = database.0.join("app.db");
    let restore =
        tokio::spawn(async move { northstack::backup::restore(&storage, "a.db", &target).await });
    (send, restore)
}

fn part(first: bool) -> Chunk {
    let mut bytes = vec![7; 10_000];
    if first {
        bytes[..16].copy_from_slice(b"SQLite format 3\0");
    }
    Ok(bytes.into())
}

/// A large backup takes longer than other S3 requests may (60 s).
#[tokio::test]
async fn restore_takes_as_long_as_data_keeps_coming() {
    let database = Database::new();
    let (s3, restore) = start_restore(&database).await;
    s3.send(part(true)).await.unwrap();
    for bytes in [10_000, 20_000] {
        database.downloaded(bytes).await;
        pass(45).await;
        s3.send(part(false)).await.unwrap();
    }
    drop(s3);
    assert_eq!(restore.await.unwrap().unwrap(), 30_000);
    let files = database.files();
    assert_eq!(files.keys().collect::<Vec<_>>(), ["app.db"]);
    assert_eq!(files["app.db"][..16], *b"SQLite format 3\0");
    assert_eq!(files["app.db"].len(), 30_000);
}

#[tokio::test]
async fn a_restore_that_fails_leaves_the_database_alone() {
    let database = Database::new();
    let before = database.files();
    for fault in ["silent", "dropped", "short"] {
        let (s3, restore) = start_restore(&database).await;
        s3.send(part(true)).await.unwrap();
        database.downloaded(10_000).await;
        assert_eq!(database.files().len(), before.len() + 1);
        match fault {
            "silent" => pass(61).await,
            "dropped" => s3.send(Err(std::io::Error::other("gone"))).await.unwrap(),
            _ => drop(s3),
        }
        let err = tokio::time::timeout(HANGS, restore).await.expect(fault);
        let err = format!("{:#}", err.unwrap().unwrap_err());
        assert!(err.contains("the database is unchanged"), "{fault}: {err}");
        assert_eq!(database.files(), before, "{fault}");
    }
}

/// An upload that S3 has received: its size, and how to answer it.
type Upload = (usize, oneshot::Sender<StatusCode>);

/// An S3 that answers uploads when the test says so.
async fn slow_s3() -> (Storage, mpsc::UnboundedReceiver<Upload>) {
    let (received, uploads) = mpsc::unbounded_channel();
    let upload = put(move |body: Bytes| async move {
        let (answer, wait) = oneshot::channel();
        received.send((body.len(), answer)).unwrap();
        match wait.await {
            Ok(status) => status,
            Err(_) => std::future::pending().await,
        }
    });
    let router = axum::Router::new()
        .route(
            "/bucket",
            get(|| async { "<ListBucketResult></ListBucketResult>" }),
        )
        .route("/bucket/{*key}", upload)
        .layer(DefaultBodyLimit::disable());
    (s3_at(serve(router).await), uploads)
}

/// Large uploads get a second per 250 KB on top of the 60 s.
#[tokio::test]
async fn an_upload_may_take_longer_the_larger_it_is() {
    let (storage, mut uploads) = slow_s3().await;
    for (size, answered_after, silent_for) in [(10_000_000, 95, 101), (1_000, 55, 61)] {
        let start = || {
            let storage = storage.clone();
            tokio::spawn(async move { storage.put("a", &vec![7; size], "x/y").await })
        };
        let upload = start();
        let (received, answer) = uploads.recv().await.unwrap();
        assert_eq!(received, size);
        pass(answered_after).await;
        answer.send(StatusCode::OK).unwrap();
        upload.await.unwrap().unwrap();

        let upload = start();
        let _silent = uploads.recv().await.unwrap();
        pass(silent_for).await;
        let err = tokio::time::timeout(HANGS, upload).await.expect("no limit");
        let err = format!("{:#}", err.unwrap().unwrap_err());
        assert!(err.contains("timed out"), "{err}");
    }
}

fn admin(pool: &SqlitePool, storage: Storage) -> Client {
    let app = App::<()>::new()
        .admin(Admin::default().token("tok"))
        .backups(BackupConfig::new(storage));
    let router = app.router((), pool.clone(), Duration::from_secs(30));
    Client::new(router).with_header("authorization", "Bearer tok")
}

async fn click_run_backup(admin: Client) -> (StatusCode, Vec<u8>) {
    admin.post_raw("/_admin/api/backups/run", Vec::new()).await
}

async fn history(pool: &SqlitePool) -> Vec<BackupRecord> {
    northstack::backup::history(pool, 10).await.unwrap()
}

#[tokio::test]
async fn admin_backup_outlives_the_request_timeout_and_runs_alone() {
    let db = db(&NONE).await;
    let (storage, mut uploads) = slow_s3().await;
    let admin = admin(&db, storage);
    let click = tokio::spawn(click_run_backup(admin.clone()));
    let (_, answer) = uploads.recv().await.unwrap();
    pass(45).await;

    let (status, body) = click_run_backup(admin.clone()).await;
    assert_eq!(status, 409);
    let body = String::from_utf8(body).unwrap();
    assert!(body.contains("a backup is already running"), "{body}");

    // The scheduled job waits for its turn: meanwhile, another database is
    // backed up several times.
    let dir = std::env::temp_dir().join(format!("northstack-{}", northstack::uuid::Uuid::new_v4()));
    let local = BackupConfig::new(Storage::local(&dir));
    let other = self::db(&NONE).await;
    let mut scheduled = std::pin::pin!(northstack::backup::run(&db, &local));
    let others = async {
        for _ in 0..3 {
            northstack::backup::run(&other, &local).await.unwrap();
        }
    };
    tokio::select! {
        biased;
        _ = &mut scheduled => panic!("two backups of one database at once"),
        _ = others => {}
    }

    answer.send(StatusCode::OK).unwrap();
    let (status, body) = click.await.unwrap();
    assert_eq!(status, 200, "{}", String::from_utf8_lossy(&body));
    scheduled.await.unwrap();
    let statuses: Vec<_> = history(&db).await.into_iter().map(|b| b.status).collect();
    assert_eq!(statuses, ["ok", "ok"]);
    let _ = std::fs::remove_dir_all(&dir);
}

#[tokio::test]
async fn admin_backup_is_recorded_after_the_browser_left() {
    for (answer_with, status) in [
        (StatusCode::INTERNAL_SERVER_ERROR, "failed"),
        (StatusCode::OK, "ok"),
    ] {
        let db = db(&NONE).await;
        let (storage, mut uploads) = slow_s3().await;
        let click = tokio::spawn(click_run_backup(admin(&db, storage)));
        let (_, answer) = uploads.recv().await.unwrap();
        click.abort();
        assert!(click.await.unwrap_err().is_cancelled());
        answer.send(answer_with).unwrap();
        let recorded = eventually(async || history(&db).await.pop()).await;
        assert_eq!(recorded.status, status);
    }
}
