//! SQLite backup (`VACUUM INTO`), retention pruning, restore, and cron/job integration.

use northstack::testing::db;
use northstack::{App, BackupConfig, Storage};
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
