//! Automated SQLite backups via `VACUUM INTO`, uploaded to [`Storage`] (S3 / R2
//! / local disk) with retention pruning and `app backup` / `app restore` CLI modes.
//!
//! ```ignore
//! App::new().backups(BackupConfig::from_env())
//! ```
//!
//! Environment configuration (`BackupConfig::from_env()`):
//! - `BACKUP_S3_BUCKET`, `BACKUP_S3_ENDPOINT`, `BACKUP_S3_ACCESS_KEY_ID`,
//!   `BACKUP_S3_SECRET_ACCESS_KEY`, `BACKUP_S3_REGION` (falls back to `S3_*`,
//!   then local directory `BACKUP_DIR` or `data/backups`).
//! - `BACKUP_SCHEDULE`: cron expression in UTC (default `"0 0 3 * * *"`, daily at 03:00 UTC).
//! - `BACKUP_KEEP`: number of recent backups to retain in storage (default `14`).

use std::collections::HashMap;
use std::future::poll_fn;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::{Arc, LazyLock, Mutex};

use anyhow::{Context, bail, ensure};
use chrono::{DateTime, Utc};
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::OwnedMutexGuard;
use ts_rs::TS;

use crate::jobs::{Job, Jobs};
use crate::storage::{Opened, Storage, s3_from_env};

const SQLITE_MAGIC: &[u8] = b"SQLite format 3\0";

/// Configuration for [`App::backups`](crate::App::backups).
#[derive(Debug, Clone)]
pub struct BackupConfig {
    pub storage: Storage,
    /// Cron expression (6-field with seconds, UTC). Set to `None` to disable
    /// automatic scheduling while still allowing manual `app backup` / admin triggers.
    pub schedule: Option<String>,
    /// How many recent snapshots to keep in storage (older ones are pruned).
    pub keep: usize,
    /// Key prefix inside storage (default `"backups"`).
    pub prefix: String,
}

impl BackupConfig {
    pub fn new(storage: Storage) -> Self {
        Self {
            storage,
            schedule: Some("0 0 3 * * *".to_string()),
            keep: 14,
            prefix: "backups".to_string(),
        }
    }

    /// Build from environment variables (`BACKUP_S3_*`, falling back to `S3_*`,
    /// then local `BACKUP_DIR` / `data/backups`).
    pub fn from_env() -> Self {
        let storage = if let Some(cfg) = s3_from_env("BACKUP_S3_").or_else(|| s3_from_env("S3_")) {
            Storage::s3(cfg)
        } else {
            let dir = std::env::var("BACKUP_DIR")
                .ok()
                .filter(|s| !s.trim().is_empty())
                .unwrap_or_else(|| "data/backups".to_string());
            Storage::local(dir)
        };
        let schedule = match std::env::var("BACKUP_SCHEDULE") {
            Ok(s) if s.trim().is_empty() || s.trim().eq_ignore_ascii_case("off") => None,
            Ok(s) => Some(s),
            Err(_) => Some("0 0 3 * * *".to_string()),
        };
        let keep = std::env::var("BACKUP_KEEP")
            .ok()
            .and_then(|v| v.parse().ok())
            .unwrap_or(14);
        Self {
            storage,
            schedule,
            keep,
            prefix: "backups".to_string(),
        }
    }

    pub fn schedule(mut self, expr: impl Into<String>) -> Self {
        self.schedule = Some(expr.into());
        self
    }

    pub fn no_schedule(mut self) -> Self {
        self.schedule = None;
        self
    }

    pub fn keep(mut self, count: usize) -> Self {
        self.keep = count;
        self
    }

    pub fn prefix(mut self, prefix: impl Into<String>) -> Self {
        self.prefix = prefix.into().trim_matches('/').to_string();
        self
    }
}

/// A recorded backup run from `northstack_backups`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow, TS)]
#[serde(rename_all = "camelCase")]
pub struct BackupRecord {
    pub id: i64,
    pub key: String,
    pub size_bytes: i64,
    pub status: String,
    pub error: Option<String>,
    pub created_at: DateTime<Utc>,
}

/// Background job that takes a snapshot and uploads it.
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct RunBackupJob;

impl Job for RunBackupJob {
    const KIND: &'static str = "northstack.backup";
    const MAX_ATTEMPTS: i32 = 3;
}

/// Create a consistent, compacted SQLite snapshot at `dest` using `VACUUM INTO`.
/// Safe to run while the database is actively serving reads and writes in WAL mode.
pub async fn snapshot(pool: &SqlitePool, dest: &Path) -> anyhow::Result<u64> {
    if dest.exists() {
        let _ = tokio::fs::remove_file(dest).await;
    }
    if let Some(parent) = dest.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await?;
    }
    let dest_str = dest
        .to_str()
        .context("backup destination path is not valid UTF-8")?;
    sqlx::query("VACUUM INTO $1")
        .bind(dest_str)
        .execute(pool)
        .await
        .with_context(|| format!("VACUUM INTO {dest_str}"))?;
    let meta = tokio::fs::metadata(dest).await?;
    Ok(meta.len())
}

/// Whoever holds this lock is backing up `pool`'s database. One backup at a time
/// is enough: each needs a connection, and the database's size on disk and in
/// memory.
pub(crate) fn turn(pool: &SqlitePool) -> Arc<tokio::sync::Mutex<()>> {
    static TURNS: LazyLock<Mutex<HashMap<PathBuf, Arc<tokio::sync::Mutex<()>>>>> =
        LazyLock::new(Default::default);
    let database = pool.connect_options().get_filename().to_path_buf();
    let mut turns = TURNS.lock().expect("no panic while locked");
    turns.entry(database).or_default().clone()
}

/// Take a live `VACUUM INTO` snapshot, upload it to `cfg.storage`, record it in
/// `northstack_backups`, and prune backups older than `cfg.keep`. Waits while
/// this process is already backing up the same database.
pub async fn run(pool: &SqlitePool, cfg: &BackupConfig) -> anyhow::Result<BackupRecord> {
    let turn = turn(pool).lock_owned().await;
    run_in_turn(pool, cfg, turn).await
}

/// [`run`] for a caller that already has the [`turn`].
pub(crate) async fn run_in_turn(
    pool: &SqlitePool,
    cfg: &BackupConfig,
    _turn: OwnedMutexGuard<()>,
) -> anyhow::Result<BackupRecord> {
    let ts = Utc::now().format("%Y%m%dT%H%M%S_%3fZ");
    let prefix = cfg.prefix.trim_matches('/');
    let key = if prefix.is_empty() {
        format!("{ts}.db")
    } else {
        format!("{prefix}/{ts}.db")
    };

    let tmp = TempFile(
        std::env::temp_dir().join(format!("northstack-backup-{}.db", uuid::Uuid::new_v4())),
    );

    let upload_result: anyhow::Result<u64> = async {
        let size = snapshot(pool, &tmp.0).await?;
        let bytes = tokio::fs::read(&tmp.0).await?;
        cfg.storage
            .put_bytes(&key, bytes.into(), "application/x-sqlite3")
            .await?;
        Ok(size)
    }
    .await;

    match upload_result {
        Ok(size) => {
            let rec: BackupRecord = sqlx::query_as(
                "INSERT INTO northstack_backups (key, size_bytes, status)
                 VALUES ($1, $2, 'ok')
                 RETURNING id, key, size_bytes, status, error, created_at",
            )
            .bind(&key)
            .bind(size as i64)
            .fetch_one(pool)
            .await?;
            if let Err(e) = prune(&cfg.storage, prefix, cfg.keep).await {
                tracing::warn!(error = %e, "backup retention pruning failed");
            }
            tracing::info!(key = %rec.key, size_bytes = rec.size_bytes, "backup complete");
            Ok(rec)
        }
        Err(err) => {
            let msg = format!("{err:#}");
            let _ = sqlx::query(
                "INSERT INTO northstack_backups (key, size_bytes, status, error)
                 VALUES ($1, 0, 'failed', $2)",
            )
            .bind(&key)
            .bind(&msg)
            .execute(pool)
            .await;
            Err(err)
        }
    }
}

/// Download a backup snapshot from `storage` and atomically replace `target_db`.
/// Removes any stale `-wal` and `-shm` sidecar files alongside `target_db`.
/// Until the whole snapshot has arrived, nothing is changed.
pub async fn restore(storage: &Storage, key: &str, target_db: &Path) -> anyhow::Result<u64> {
    let Opened::Found(obj) = storage.open(key, None, None).await? else {
        bail!("backup {key:?} not found in storage");
    };

    if let Some(parent) = target_db.parent().filter(|p| !p.as_os_str().is_empty()) {
        tokio::fs::create_dir_all(parent).await?;
    }
    let tmp = TempFile(target_db.with_extension(format!("restore-{}", uuid::Uuid::new_v4())));
    let download = async {
        let mut file = tokio::fs::File::options()
            .read(true)
            .write(true)
            .create_new(true)
            .open(&tmp.0)
            .await?;
        // However long it takes, as long as data keeps coming. Fails if the
        // download ends early.
        let mut data = obj.body.into_data_stream();
        while let Some(chunk) = poll_fn(|cx| Pin::new(&mut data).poll_next(cx)).await {
            file.write_all(&chunk?).await?;
        }
        // Not only `sync_all`: tokio writes in the background, and only `flush`
        // reports that the last write failed, e.g. because the disk is full.
        file.flush().await?;
        file.sync_all().await?;
        let written = file.metadata().await?.len();
        ensure!(written == obj.len, "{written} of {} bytes on disk", obj.len);
        anyhow::Ok(file)
    };
    let mut file = download
        .await
        .with_context(|| format!("downloading backup {key:?} failed; the database is unchanged"))?;
    let mut start = Vec::new();
    file.rewind().await?;
    file.take(SQLITE_MAGIC.len() as u64)
        .read_to_end(&mut start)
        .await?;
    ensure!(
        start == SQLITE_MAGIC,
        "backup {key:?} is not a valid SQLite database file"
    );

    // Remove stale WAL/SHM files before swapping the database file.
    for suffix in ["-wal", "-shm"] {
        let mut p = target_db.as_os_str().to_os_string();
        p.push(suffix);
        let _ = tokio::fs::remove_file(&p).await;
    }
    tokio::fs::rename(&tmp.0, target_db).await?;
    Ok(obj.len)
}

/// Find the most recent `.db` backup key in `storage` under `prefix`.
pub async fn latest_key(storage: &Storage, prefix: &str) -> anyhow::Result<Option<String>> {
    let list_prefix = if prefix.trim_matches('/').is_empty() {
        String::new()
    } else {
        format!("{}/", prefix.trim_matches('/'))
    };
    let mut keys: Vec<String> = storage
        .list(&list_prefix)
        .await?
        .into_iter()
        .map(|o| o.key)
        .filter(|k| k.ends_with(".db"))
        .collect();
    keys.sort();
    Ok(keys.pop())
}

/// Recent backup runs from `northstack_backups`, newest first.
pub async fn history(pool: &SqlitePool, limit: i64) -> sqlx::Result<Vec<BackupRecord>> {
    sqlx::query_as(
        "SELECT id, key, size_bytes, status, error, created_at
         FROM northstack_backups
         ORDER BY id DESC
         LIMIT $1",
    )
    .bind(limit)
    .fetch_all(pool)
    .await
}

async fn prune(storage: &Storage, prefix: &str, keep: usize) -> anyhow::Result<usize> {
    if keep == 0 {
        return Ok(0);
    }
    let list_prefix = if prefix.is_empty() {
        String::new()
    } else {
        format!("{prefix}/")
    };
    let mut keys: Vec<String> = storage
        .list(&list_prefix)
        .await?
        .into_iter()
        .map(|o| o.key)
        .filter(|k| k.ends_with(".db"))
        .collect();
    keys.sort();
    if keys.len() <= keep {
        return Ok(0);
    }
    let to_delete = keys.len() - keep;
    let mut deleted = 0;
    for key in keys.into_iter().take(to_delete) {
        storage.delete(&key).await?;
        deleted += 1;
    }
    Ok(deleted)
}

pub(crate) fn register_job<S: Clone + Send + Sync + 'static>(
    jobs: Jobs<S>,
    cfg: BackupConfig,
) -> Jobs<S> {
    jobs.register_with_pool(move |pool, _state: S, _job: RunBackupJob| {
        let cfg = cfg.clone();
        async move {
            run(&pool, &cfg).await?;
            Ok(())
        }
    })
}

pub(crate) async fn cli_restore(
    cfg: &BackupConfig,
    database_url: &str,
    key: Option<&str>,
    latest: bool,
) -> anyhow::Result<(String, u64)> {
    let target = crate::db::file_path(database_url)
        .map_err(|e| anyhow::anyhow!("restore needs a file-backed DATABASE_URL: {e}"))?;
    let chosen = match (key, latest) {
        (Some(k), _) => k.to_string(),
        (None, true) => latest_key(&cfg.storage, &cfg.prefix)
            .await?
            .context("no backups found in storage")?,
        (None, false) => bail!("pass a backup key or `--latest`"),
    };
    let size = restore(&cfg.storage, &chosen, &target).await?;
    Ok((chosen, size))
}

struct TempFile(PathBuf);

impl Drop for TempFile {
    fn drop(&mut self) {
        let _ = std::fs::remove_file(&self.0);
    }
}
