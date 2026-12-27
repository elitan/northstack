//! File storage: local disk in development, S3-compatible object storage
//! (AWS S3, Cloudflare R2, Tigris, MinIO, ...) in production.
//!
//! ```ignore
//! let storage = northstack::Storage::from_env();
//! storage.put("avatars/u1.png", &bytes, "image/png").await?;
//! let file = storage.get("avatars/u1.png").await?;
//! ```
//!
//! Environment configuration (`Storage::from_env()`):
//! - `S3_BUCKET`, `S3_ENDPOINT`, `S3_ACCESS_KEY_ID`, `S3_SECRET_ACCESS_KEY`,
//!   optional `S3_REGION` (default `"auto"`), optional `S3_PREFIX`.
//! - When `S3_BUCKET` is not set, uses local disk under `STORAGE_DIR` (default
//!   `data/storage`).

use std::io::{Read, Seek, SeekFrom};
use std::ops::Range;
use std::path::{Path, PathBuf};
use std::pin::Pin;
use std::sync::Arc;
use std::task::{Context as TaskContext, Poll, ready};
use std::time::Duration;

use anyhow::{Context, bail, ensure};
use axum::body::{Body, BodyDataStream, Bytes};
use chrono::{DateTime, Utc};
use futures_core::Stream;
use hmac::{Hmac, Mac};
use reqwest::Method;
use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;

type HmacSha256 = Hmac<Sha256>;

/// Time limit for a whole S3 request, body included. Uploads get more, see
/// [`upload_timeout`]. Streamed downloads don't have one, because they last as
/// long as the client needs.
const S3_TIMEOUT: Duration = Duration::from_secs(60);
/// An upload to S3 may be this slow on average (2 Mbit/s), in bytes per second.
const MIN_UPLOAD_SPEED: u64 = 250_000;
/// The most that S3 takes in one request.
const S3_MAX_PUT: usize = 5 << 30;
/// How long S3 may stay silent before a request, or a streamed body, fails.
const S3_READ_TIMEOUT: Duration = Duration::from_secs(60);
/// Local files up to this size are read in one go, which costs the least CPU.
const SMALL_FILE: u64 = 1024 * 1024;
/// Read size for larger local files, and so the memory one download needs.
const CHUNK: u64 = 256 * 1024;

/// Uploads from this size are hashed (for the S3 signature) on a blocking
/// thread. Handing one over costs about 10 µs; hashing 64 KB takes up to 260 µs.
const BIG_UPLOAD: usize = 64 * 1024;

/// Configuration for an S3-compatible bucket (AWS S3, R2, Tigris, MinIO, ...).
#[derive(Debug, Clone)]
pub struct S3Config {
    /// Base URL, e.g. `https://s3.us-east-1.amazonaws.com` or
    /// `https://<account>.r2.cloudflarestorage.com`.
    pub endpoint: String,
    pub bucket: String,
    pub region: String,
    pub access_key_id: String,
    pub secret_access_key: String,
    /// Optional key prefix applied to every operation (e.g. `"app/"`).
    pub prefix: String,
}

/// An object downloaded from [`Storage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredObject {
    pub bytes: Vec<u8>,
    pub content_type: String,
}

/// Metadata returned by [`Storage::list`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectMeta {
    pub key: String,
    pub size: u64,
    pub modified_at: Option<DateTime<Utc>>,
}

/// One range of an HTTP `Range` header. Offsets are not checked against the
/// object's size yet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum ByteRange {
    /// `bytes=a-`
    From(u64),
    /// `bytes=a-b`, both ends included.
    Between(u64, u64),
    /// `bytes=-n`: the last `n` bytes.
    Last(u64),
}

impl ByteRange {
    /// The offsets this selects in an object of `total` bytes, or `None` if it
    /// selects nothing.
    fn resolve(self, total: u64) -> Option<Range<u64>> {
        let range = match self {
            Self::From(start) => start..total,
            Self::Between(start, last) => start..last.saturating_add(1).min(total),
            Self::Last(n) => total.saturating_sub(n)..total,
        };
        (!range.is_empty()).then_some(range)
    }

    fn header(self) -> String {
        match self {
            Self::From(start) => format!("bytes={start}-"),
            Self::Between(start, last) => format!("bytes={start}-{last}"),
            Self::Last(n) => format!("bytes=-{n}"),
        }
    }
}

/// Result of [`Storage::open`].
pub(crate) enum Opened {
    NotFound,
    /// The requested range lies outside the object.
    RangeNotSatisfiable,
    Found(ObjectStream),
}

/// An object that is read while it is being sent.
pub(crate) struct ObjectStream {
    /// Fails if the storage delivers fewer (or more) bytes than `len`. Dropping
    /// it stops the read and closes the S3 connection.
    pub body: Body,
    /// Bytes in `body`.
    pub len: u64,
    /// The part of the object in `body` and the object's full size. `None` when
    /// `body` is the whole object.
    pub part: Option<(Range<u64>, u64)>,
}

#[derive(Debug, Clone)]
enum Backend {
    Local(PathBuf),
    S3 {
        cfg: S3Config,
        http: reqwest::Client,
        /// For uploads: reqwest counts the time it takes to send a body as
        /// silence, so a read timeout would limit the whole upload.
        uploads: reqwest::Client,
    },
}

/// Object storage client (cheap to clone).
#[derive(Debug, Clone)]
pub struct Storage {
    backend: Backend,
}

impl Storage {
    /// Store files on local disk under `dir`.
    pub fn local(dir: impl Into<PathBuf>) -> Self {
        Self {
            backend: Backend::Local(dir.into()),
        }
    }

    /// Store files in an S3-compatible bucket using AWS Signature V4.
    pub fn s3(cfg: S3Config) -> Self {
        let client = |builder: reqwest::ClientBuilder| {
            builder
                // HTTP/2 (on as soon as an app enables it in reqwest) would put all
                // downloads on one connection with one receive window: a few clients
                // that stop reading fill it, and every other S3 request hangs.
                .http1_only()
                .build()
                .expect("build storage reqwest client")
        };
        Self {
            backend: Backend::S3 {
                cfg,
                http: client(reqwest::Client::builder().read_timeout(S3_READ_TIMEOUT)),
                uploads: client(reqwest::Client::builder()),
            },
        }
    }

    /// Build from environment variables (`S3_*`, falling back to `STORAGE_DIR`
    /// or `data/storage`).
    pub fn from_env() -> Self {
        Self::from_env_with("S3_", "STORAGE_DIR", "data/storage")
    }

    pub(crate) fn from_env_with(s3_prefix: &str, dir_var: &str, default_dir: &str) -> Self {
        if let Some(cfg) = s3_from_env(s3_prefix) {
            return Self::s3(cfg);
        }
        let dir = std::env::var(dir_var)
            .ok()
            .filter(|s| !s.trim().is_empty())
            .unwrap_or_else(|| default_dir.to_string());
        Self::local(dir)
    }

    /// Upload or overwrite an object at `key`.
    pub async fn put(&self, key: &str, bytes: &[u8], content_type: &str) -> anyhow::Result<()> {
        self.put_bytes(key, Bytes::copy_from_slice(bytes), content_type)
            .await
    }

    /// Like [`Storage::put`], without copying the data.
    pub(crate) async fn put_bytes(
        &self,
        key: &str,
        bytes: Bytes,
        content_type: &str,
    ) -> anyhow::Result<()> {
        validate_key(key)?;
        match &self.backend {
            Backend::Local(root) => {
                let path = root.join(key);
                if let Some(parent) = path.parent() {
                    tokio::fs::create_dir_all(parent).await?;
                }
                let tmp = path.with_extension(format!("tmp-{}", uuid::Uuid::new_v4()));
                tokio::fs::write(&tmp, bytes).await?;
                tokio::fs::rename(&tmp, &path).await?;
                Ok(())
            }
            Backend::S3 { cfg, uploads, .. } => {
                let full_key = prefixed_key(&cfg.prefix, key);
                let hash = payload_hash(&bytes).await?;
                let size = bytes.len();
                let hint = if size > S3_MAX_PUT {
                    " (S3 takes at most 5 GB in one upload)"
                } else {
                    ""
                };
                let (url, mut headers) =
                    sign_s3_request_at(cfg, &Method::PUT, &full_key, &[], &hash, Utc::now())?;
                headers.insert(reqwest::header::CONTENT_TYPE, content_type.parse()?);
                let res = uploads
                    .put(&url)
                    .timeout(upload_timeout(size))
                    .headers(headers)
                    .body(bytes)
                    .send()
                    .await
                    .with_context(|| format!("S3 PUT {key} of {size} bytes{hint}"))?;
                if !res.status().is_success() {
                    let status = res.status();
                    let body = res.text().await.unwrap_or_default();
                    bail!("S3 PUT {key} of {size} bytes failed{hint} ({status}): {body}");
                }
                Ok(())
            }
        }
    }

    /// Fetch an object, or `None` if it doesn't exist.
    pub async fn get(&self, key: &str) -> anyhow::Result<Option<StoredObject>> {
        validate_key(key)?;
        match &self.backend {
            Backend::Local(root) => {
                let path = root.join(key);
                match tokio::fs::read(&path).await {
                    Ok(bytes) => {
                        let content_type = mime_guess::from_path(&path)
                            .first_or_octet_stream()
                            .to_string();
                        Ok(Some(StoredObject {
                            bytes,
                            content_type,
                        }))
                    }
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(None),
                    Err(e) => Err(e.into()),
                }
            }
            Backend::S3 { cfg, http, .. } => {
                let full_key = prefixed_key(&cfg.prefix, key);
                let (url, headers) = sign_s3_request(cfg, &Method::GET, &full_key, &[])?;
                let res = http
                    .get(&url)
                    .timeout(S3_TIMEOUT)
                    .headers(headers)
                    .send()
                    .await
                    .with_context(|| format!("S3 GET {key}"))?;
                if res.status() == reqwest::StatusCode::NOT_FOUND {
                    return Ok(None);
                }
                if !res.status().is_success() {
                    let status = res.status();
                    let body = res.text().await.unwrap_or_default();
                    bail!("S3 GET {key} failed ({status}): {body}");
                }
                let content_type = res
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|v| v.to_str().ok())
                    .unwrap_or("application/octet-stream")
                    .to_string();
                let bytes = res.bytes().await?.to_vec();
                Ok(Some(StoredObject {
                    bytes,
                    content_type,
                }))
            }
        }
    }

    /// Open an object, or one range of it, for streaming: the data is read as
    /// the body is consumed, never all at once. `size` is the object's size if
    /// known, for S3 servers that don't say how much they send.
    pub(crate) async fn open(
        &self,
        key: &str,
        size: Option<u64>,
        range: Option<ByteRange>,
    ) -> anyhow::Result<Opened> {
        validate_key(key)?;
        match &self.backend {
            Backend::Local(root) => {
                let path = root.join(key);
                tokio::task::spawn_blocking(move || open_local(&path, range))
                    .await?
                    .with_context(|| format!("opening {key}"))
            }
            Backend::S3 { cfg, http, .. } => {
                let full_key = prefixed_key(&cfg.prefix, key);
                let (url, headers) = sign_s3_request(cfg, &Method::GET, &full_key, &[])?;
                // Without this header a server may choose to send it gzipped.
                let mut req = http
                    .get(&url)
                    .headers(headers)
                    .header(reqwest::header::ACCEPT_ENCODING, "identity");
                if let Some(range) = range {
                    req = req.header(reqwest::header::RANGE, range.header());
                }
                let res = req.send().await.with_context(|| format!("S3 GET {key}"))?;
                match res.status() {
                    reqwest::StatusCode::NOT_FOUND => return Ok(Opened::NotFound),
                    reqwest::StatusCode::RANGE_NOT_SATISFIABLE => {
                        return Ok(Opened::RangeNotSatisfiable);
                    }
                    status if !status.is_success() => {
                        let body = res.text().await.unwrap_or_default();
                        bail!("S3 GET {key} failed ({status}): {body}");
                    }
                    _ => {}
                }
                // A server that ignores `Range` answers 200 with the whole object.
                let part = if res.status() == reqwest::StatusCode::PARTIAL_CONTENT {
                    let part = res
                        .headers()
                        .get(reqwest::header::CONTENT_RANGE)
                        .and_then(|v| v.to_str().ok())
                        .and_then(parse_content_range);
                    Some(part.with_context(|| format!("S3 GET {key}: invalid Content-Range"))?)
                } else {
                    None
                };
                let len = match &part {
                    Some((range, _)) => range.end - range.start,
                    None => res
                        .content_length()
                        .or(size)
                        .with_context(|| format!("S3 GET {key}: no Content-Length"))?,
                };
                let body = Body::new(reqwest::Body::from(res));
                Ok(Opened::Found(ObjectStream::new(None, body, len, part)))
            }
        }
    }

    /// Delete an object. Deleting a missing key is not an error.
    pub async fn delete(&self, key: &str) -> anyhow::Result<()> {
        validate_key(key)?;
        match &self.backend {
            Backend::Local(root) => {
                let path = root.join(key);
                match tokio::fs::remove_file(&path).await {
                    Ok(()) => Ok(()),
                    Err(e) if e.kind() == std::io::ErrorKind::NotFound => Ok(()),
                    Err(e) => Err(e.into()),
                }
            }
            Backend::S3 { cfg, http, .. } => {
                let full_key = prefixed_key(&cfg.prefix, key);
                let (url, headers) = sign_s3_request(cfg, &Method::DELETE, &full_key, &[])?;
                let res = http
                    .delete(&url)
                    .timeout(S3_TIMEOUT)
                    .headers(headers)
                    .send()
                    .await
                    .with_context(|| format!("S3 DELETE {key}"))?;
                if !res.status().is_success() && res.status() != reqwest::StatusCode::NOT_FOUND {
                    let status = res.status();
                    let body = res.text().await.unwrap_or_default();
                    bail!("S3 DELETE {key} failed ({status}): {body}");
                }
                Ok(())
            }
        }
    }

    /// True if an object exists at `key`.
    pub async fn exists(&self, key: &str) -> anyhow::Result<bool> {
        validate_key(key)?;
        match &self.backend {
            Backend::Local(root) => Ok(tokio::fs::try_exists(root.join(key)).await?),
            Backend::S3 { cfg, http, .. } => {
                let full_key = prefixed_key(&cfg.prefix, key);
                let (url, headers) = sign_s3_request(cfg, &Method::HEAD, &full_key, &[])?;
                let res = http
                    .head(&url)
                    .timeout(S3_TIMEOUT)
                    .headers(headers)
                    .send()
                    .await
                    .with_context(|| format!("S3 HEAD {key}"))?;
                if res.status() == reqwest::StatusCode::NOT_FOUND {
                    return Ok(false);
                }
                if !res.status().is_success() {
                    bail!("S3 HEAD {key} failed ({})", res.status());
                }
                Ok(true)
            }
        }
    }

    /// List objects whose key starts with `prefix`, sorted by key.
    pub async fn list(&self, prefix: &str) -> anyhow::Result<Vec<ObjectMeta>> {
        if !prefix.is_empty() {
            ensure!(
                !prefix.contains("..") && !prefix.starts_with('/') && !prefix.contains('\\'),
                "invalid storage prefix {prefix:?}"
            );
        }
        match &self.backend {
            Backend::Local(root) => {
                let root = root.clone();
                let prefix = prefix.to_string();
                tokio::task::spawn_blocking(move || list_local(&root, &prefix)).await?
            }
            Backend::S3 { cfg, http, .. } => {
                let full_prefix = prefixed_key(&cfg.prefix, prefix);
                let mut items = Vec::new();
                let mut next_page: Option<String> = None;
                // S3 returns at most 1,000 objects per request.
                loop {
                    let mut query = vec![("list-type", "2".to_string())];
                    if !full_prefix.is_empty() {
                        query.push(("prefix", full_prefix.clone()));
                    }
                    if let Some(token) = &next_page {
                        query.push(("continuation-token", token.clone()));
                    }
                    let (url, headers) = sign_s3_request(cfg, &Method::GET, "", &query)?;
                    let res = http
                        .get(&url)
                        .timeout(S3_TIMEOUT)
                        .headers(headers)
                        .send()
                        .await
                        .context("S3 ListObjectsV2")?;
                    if !res.status().is_success() {
                        let status = res.status();
                        let body = res.text().await.unwrap_or_default();
                        bail!("S3 list failed ({status}): {body}");
                    }
                    let xml = res.text().await?;
                    items.extend(parse_list_xml(&xml));
                    let token = next_page_token(&xml)?;
                    if token.is_none() {
                        break;
                    }
                    ensure!(token != next_page, "S3 list returned the same page twice");
                    next_page = token;
                }
                let strip = normalize_prefix(&cfg.prefix);
                if !strip.is_empty() {
                    for item in &mut items {
                        if let Some(rest) = item.key.strip_prefix(&strip) {
                            item.key = rest.to_string();
                        }
                    }
                }
                items.sort_by(|a, b| a.key.cmp(&b.key));
                Ok(items)
            }
        }
    }

    /// Generate a SigV4 presigned `GET` URL for S3 backends (`None` for local storage).
    pub fn presign_get(&self, key: &str, expires_in: Duration) -> anyhow::Result<Option<String>> {
        validate_key(key)?;
        match &self.backend {
            Backend::Local(_) => Ok(None),
            Backend::S3 { cfg, .. } => {
                let full_key = prefixed_key(&cfg.prefix, key);
                Ok(Some(presign_s3_get(
                    cfg,
                    &full_key,
                    expires_in,
                    Utc::now(),
                )?))
            }
        }
    }
}

impl ObjectStream {
    fn new(first: Option<Bytes>, rest: Body, len: u64, part: Option<(Range<u64>, u64)>) -> Self {
        let body = Body::from_stream(ExactLen {
            first,
            rest: rest.into_data_stream(),
            left: len,
        });
        Self { body, len, part }
    }
}

/// Yields `first`, then `rest`, and fails unless that is exactly `left` bytes:
/// a cut connection or file must never look like a complete download.
struct ExactLen {
    first: Option<Bytes>,
    rest: BodyDataStream,
    left: u64,
}

impl Stream for ExactLen {
    type Item = Result<Bytes, axum::BoxError>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        let next = match self.first.take() {
            Some(bytes) => Some(Ok(bytes)),
            None => ready!(Pin::new(&mut self.rest).poll_next(cx)),
        };
        Poll::Ready(match next {
            Some(Ok(bytes)) => match self.left.checked_sub(bytes.len() as u64) {
                Some(left) => {
                    self.left = left;
                    Some(Ok(bytes))
                }
                None => Some(Err("stored object is longer than announced".into())),
            },
            Some(Err(e)) => Some(Err(e.into())),
            None => match self.left {
                0 => None,
                left => Some(Err(format!("stored object ended {left} bytes early").into())),
            },
        })
    }
}

/// Reads the next `left` bytes of a file, one chunk at a time and only when
/// asked for. (`tokio::fs::File` would copy every chunk once more.)
struct FileChunks {
    file: Arc<std::fs::File>,
    left: u64,
    reading: Option<JoinHandle<std::io::Result<Bytes>>>,
}

impl Stream for FileChunks {
    type Item = std::io::Result<Bytes>;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut TaskContext<'_>) -> Poll<Option<Self::Item>> {
        if self.left == 0 {
            return Poll::Ready(None);
        }
        let (file, len) = (self.file.clone(), self.left.min(CHUNK));
        let reading = self
            .reading
            .get_or_insert_with(|| tokio::task::spawn_blocking(move || read_up_to(&file, len)));
        let read = ready!(Pin::new(reading).poll(cx));
        self.reading = None;
        Poll::Ready(match read.unwrap_or_else(|e| Err(e.into())) {
            // The file got shorter. `ExactLen` turns that into an error.
            Ok(bytes) if bytes.is_empty() => None,
            Ok(bytes) => {
                self.left -= bytes.len() as u64;
                Some(Ok(bytes))
            }
            Err(e) => Some(Err(e)),
        })
    }
}

fn read_up_to(file: &std::fs::File, len: u64) -> std::io::Result<Bytes> {
    let mut buf = Vec::with_capacity(len as usize);
    file.take(len).read_to_end(&mut buf)?;
    Ok(buf.into())
}

/// Open a local file and read its first chunk, in one go on a blocking thread:
/// a small file costs no more than reading it whole.
fn open_local(path: &Path, range: Option<ByteRange>) -> std::io::Result<Opened> {
    let mut file = match std::fs::File::open(path) {
        Ok(file) => file,
        Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok(Opened::NotFound),
        Err(e) => return Err(e),
    };
    let total = file.metadata()?.len();
    let part = match range.map(|r| r.resolve(total)) {
        Some(None) => return Ok(Opened::RangeNotSatisfiable),
        Some(Some(range)) => Some((range, total)),
        None => None,
    };
    let (start, len) = match &part {
        Some((range, _)) => (range.start, range.end - range.start),
        None => (0, total),
    };
    if start > 0 {
        file.seek(SeekFrom::Start(start))?;
    }
    let first = read_up_to(&file, if len <= SMALL_FILE { len } else { CHUNK })?;
    let rest = Body::from_stream(FileChunks {
        left: len - first.len() as u64,
        file: Arc::new(file),
        reading: None,
    });
    let first = (!first.is_empty()).then_some(first);
    Ok(Opened::Found(ObjectStream::new(first, rest, len, part)))
}

/// `bytes 0-9/100` as `(0..10, 100)`.
fn parse_content_range(value: &str) -> Option<(Range<u64>, u64)> {
    let (range, total) = value.strip_prefix("bytes ")?.split_once('/')?;
    let (first, last) = range.split_once('-')?;
    let (first, last, total): (u64, u64, u64) =
        (first.parse().ok()?, last.parse().ok()?, total.parse().ok()?);
    (first <= last && last < total).then(|| (first..last + 1, total))
}

/// Time limit for an upload of `size` bytes to S3, the answer included.
fn upload_timeout(size: usize) -> Duration {
    S3_TIMEOUT + Duration::from_secs(size as u64 / MIN_UPLOAD_SPEED)
}

pub(crate) fn s3_from_env(prefix: &str) -> Option<S3Config> {
    let get = |name: &str| {
        std::env::var(format!("{prefix}{name}"))
            .ok()
            .filter(|s| !s.trim().is_empty())
    };
    let bucket = get("BUCKET")?;
    let endpoint = get("ENDPOINT")?;
    let access_key_id = get("ACCESS_KEY_ID")?;
    let secret_access_key = get("SECRET_ACCESS_KEY")?;
    let region = get("REGION").unwrap_or_else(|| "auto".to_string());
    let key_prefix = get("PREFIX").unwrap_or_default();
    Some(S3Config {
        endpoint,
        bucket,
        region,
        access_key_id,
        secret_access_key,
        prefix: key_prefix,
    })
}

fn validate_key(key: &str) -> anyhow::Result<()> {
    ensure!(!key.is_empty(), "storage key must not be empty");
    ensure!(
        !key.starts_with('/') && !key.ends_with('/') && !key.contains('\\') && !key.contains('\0'),
        "invalid storage key {key:?}"
    );
    for seg in key.split('/') {
        ensure!(
            !seg.is_empty() && seg != "." && seg != "..",
            "invalid storage key {key:?}"
        );
    }
    Ok(())
}

fn normalize_prefix(prefix: &str) -> String {
    let p = prefix.trim_matches('/');
    if p.is_empty() {
        String::new()
    } else {
        format!("{p}/")
    }
}

fn prefixed_key(prefix: &str, key: &str) -> String {
    let p = normalize_prefix(prefix);
    format!("{p}{key}")
}

fn list_local(root: &Path, prefix: &str) -> anyhow::Result<Vec<ObjectMeta>> {
    if !root.exists() {
        return Ok(Vec::new());
    }
    let mut out = Vec::new();
    fn walk(
        root: &Path,
        dir: &Path,
        prefix: &str,
        out: &mut Vec<ObjectMeta>,
    ) -> anyhow::Result<()> {
        for entry in std::fs::read_dir(dir)? {
            let entry = entry?;
            let path = entry.path();
            if path.is_dir() {
                walk(root, &path, prefix, out)?;
            } else if path.is_file() {
                let rel = path
                    .strip_prefix(root)?
                    .to_string_lossy()
                    .replace('\\', "/");
                if rel.starts_with(prefix) {
                    let meta = entry.metadata()?;
                    let modified_at = meta.modified().ok().map(DateTime::<Utc>::from);
                    out.push(ObjectMeta {
                        key: rel,
                        size: meta.len(),
                        modified_at,
                    });
                }
            }
        }
        Ok(())
    }
    walk(root, root, prefix, &mut out)?;
    out.sort_by(|a, b| a.key.cmp(&b.key));
    Ok(out)
}

// --- AWS Signature Version 4 -------------------------------------------------

/// Sign a request without a body.
fn sign_s3_request(
    cfg: &S3Config,
    method: &Method,
    key: &str,
    query: &[(&str, String)],
) -> anyhow::Result<(String, reqwest::header::HeaderMap)> {
    sign_s3_request_at(cfg, method, key, query, &hex_sha256(b""), Utc::now())
}

/// `payload_hash` is the body's SHA-256 in hex.
fn sign_s3_request_at(
    cfg: &S3Config,
    method: &Method,
    key: &str,
    query: &[(&str, String)],
    payload_hash: &str,
    now: DateTime<Utc>,
) -> anyhow::Result<(String, reqwest::header::HeaderMap)> {
    let endpoint = cfg.endpoint.trim_end_matches('/');
    let host = extract_host(endpoint)?;
    let canonical_uri = canonical_object_uri(&cfg.bucket, key);
    let canonical_qs = canonical_query_string(query);
    let url = if canonical_qs.is_empty() {
        format!("{endpoint}{canonical_uri}")
    } else {
        format!("{endpoint}{canonical_uri}?{canonical_qs}")
    };

    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();

    let canonical_headers =
        format!("host:{host}\nx-amz-content-sha256:{payload_hash}\nx-amz-date:{amz_date}\n");
    let signed_headers = "host;x-amz-content-sha256;x-amz-date";
    let canonical_request = format!(
        "{}\n{canonical_uri}\n{canonical_qs}\n{canonical_headers}\n{signed_headers}\n{payload_hash}",
        method.as_str()
    );
    let scope = format!("{date_stamp}/{}/s3/aws4_request", cfg.region);
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex_sha256(canonical_request.as_bytes())
    );
    let signature = hex_encode(&hmac_sha256(
        &signing_key(&cfg.secret_access_key, &date_stamp, &cfg.region),
        string_to_sign.as_bytes(),
    ));
    let auth = format!(
        "AWS4-HMAC-SHA256 Credential={}/{scope}, SignedHeaders={signed_headers}, Signature={signature}",
        cfg.access_key_id
    );

    let mut headers = reqwest::header::HeaderMap::new();
    headers.insert("x-amz-date", amz_date.parse()?);
    headers.insert("x-amz-content-sha256", payload_hash.parse()?);
    headers.insert(reqwest::header::AUTHORIZATION, auth.parse()?);
    Ok((url, headers))
}

fn presign_s3_get(
    cfg: &S3Config,
    key: &str,
    expires_in: Duration,
    now: DateTime<Utc>,
) -> anyhow::Result<String> {
    let endpoint = cfg.endpoint.trim_end_matches('/');
    let host = extract_host(endpoint)?;
    let canonical_uri = canonical_object_uri(&cfg.bucket, key);
    let amz_date = now.format("%Y%m%dT%H%M%SZ").to_string();
    let date_stamp = now.format("%Y%m%d").to_string();
    let scope = format!("{date_stamp}/{}/s3/aws4_request", cfg.region);
    let expires = expires_in.as_secs().clamp(1, 604_800).to_string();

    let params = vec![
        ("X-Amz-Algorithm", "AWS4-HMAC-SHA256".to_string()),
        ("X-Amz-Credential", format!("{}/{scope}", cfg.access_key_id)),
        ("X-Amz-Date", amz_date.clone()),
        ("X-Amz-Expires", expires),
        ("X-Amz-SignedHeaders", "host".to_string()),
    ];
    let canonical_qs = canonical_query_string(&params);
    let canonical_request =
        format!("GET\n{canonical_uri}\n{canonical_qs}\nhost:{host}\n\nhost\nUNSIGNED-PAYLOAD");
    let string_to_sign = format!(
        "AWS4-HMAC-SHA256\n{amz_date}\n{scope}\n{}",
        hex_sha256(canonical_request.as_bytes())
    );
    let signature = hex_encode(&hmac_sha256(
        &signing_key(&cfg.secret_access_key, &date_stamp, &cfg.region),
        string_to_sign.as_bytes(),
    ));
    Ok(format!(
        "{endpoint}{canonical_uri}?{canonical_qs}&X-Amz-Signature={signature}"
    ))
}

fn signing_key(secret: &str, date_stamp: &str, region: &str) -> Vec<u8> {
    let k_date = hmac_sha256(format!("AWS4{secret}").as_bytes(), date_stamp.as_bytes());
    let k_region = hmac_sha256(&k_date, region.as_bytes());
    let k_service = hmac_sha256(&k_region, b"s3");
    hmac_sha256(&k_service, b"aws4_request")
}

fn hmac_sha256(key: &[u8], data: &[u8]) -> Vec<u8> {
    let mut mac = HmacSha256::new_from_slice(key).expect("HMAC accepts any key size");
    mac.update(data);
    mac.finalize().into_bytes().to_vec()
}

/// The SHA-256 of an upload in hex. A big one takes long (4 ms per MB on ARM)
/// and would hold a runtime thread, and every request waiting for it. Not
/// `cpu::spawn`: there, uploads would wait for the app's long-running work.
async fn payload_hash(body: &Bytes) -> anyhow::Result<String> {
    if body.len() < BIG_UPLOAD {
        return Ok(hex_sha256(body));
    }
    let body = body.clone(); // a reference, not the data
    Ok(tokio::task::spawn_blocking(move || hex_sha256(&body)).await?)
}

fn hex_sha256(data: &[u8]) -> String {
    hex_encode(&Sha256::digest(data))
}

fn hex_encode(bytes: &[u8]) -> String {
    let mut out = String::with_capacity(bytes.len() * 2);
    for b in bytes {
        use std::fmt::Write as _;
        let _ = write!(out, "{b:02x}");
    }
    out
}

fn extract_host(endpoint: &str) -> anyhow::Result<&str> {
    let (_, rest) = endpoint
        .split_once("://")
        .with_context(|| format!("invalid S3 endpoint {endpoint:?} (missing scheme)"))?;
    let host = rest.split('/').next().unwrap_or("");
    ensure!(!host.is_empty(), "invalid S3 endpoint {endpoint:?}");
    Ok(host)
}

fn canonical_object_uri(bucket: &str, key: &str) -> String {
    let mut uri = format!("/{}", pct_encode(bucket));
    if !key.is_empty() {
        for seg in key.split('/') {
            uri.push('/');
            uri.push_str(&pct_encode(seg));
        }
    }
    uri
}

fn canonical_query_string(params: &[(&str, String)]) -> String {
    let mut pairs: Vec<(String, String)> = params
        .iter()
        .map(|(k, v)| (pct_encode(k), pct_encode(v)))
        .collect();
    pairs.sort();
    pairs
        .into_iter()
        .map(|(k, v)| format!("{k}={v}"))
        .collect::<Vec<_>>()
        .join("&")
}

fn pct_encode(s: &str) -> String {
    let mut out = String::with_capacity(s.len());
    for b in s.bytes() {
        if b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_' | b'.' | b'~') {
            out.push(b as char);
        } else {
            use std::fmt::Write as _;
            let _ = write!(out, "%{b:02X}");
        }
    }
    out
}

fn parse_list_xml(xml: &str) -> Vec<ObjectMeta> {
    let mut items = Vec::new();
    let mut rest = xml;
    while let Some(start) = rest.find("<Contents>") {
        let after = &rest[start + "<Contents>".len()..];
        let Some(end) = after.find("</Contents>") else {
            break;
        };
        let block = &after[..end];
        if let Some(key) = xml_tag(block, "Key") {
            let size = xml_tag(block, "Size")
                .and_then(|s| s.parse().ok())
                .unwrap_or(0);
            let modified_at = xml_tag(block, "LastModified")
                .and_then(|s| DateTime::parse_from_rfc3339(&s).ok())
                .map(|d| d.with_timezone(&Utc));
            items.push(ObjectMeta {
                key,
                size,
                modified_at,
            });
        }
        rest = &after[end + "</Contents>".len()..];
    }
    items
}

/// The token for the next page of a listing, `None` on the last page. A listing
/// that says it is incomplete but has no token is an error: a caller that gets
/// a partial list could restore or keep the wrong backups.
fn next_page_token(xml: &str) -> anyhow::Result<Option<String>> {
    if xml_tag(xml, "IsTruncated").as_deref() != Some("true") {
        return Ok(None);
    }
    xml_tag(xml, "NextContinuationToken")
        .filter(|token| !token.is_empty())
        .map(Some)
        .context("S3 list is incomplete but has no NextContinuationToken")
}

fn xml_tag(xml: &str, tag: &str) -> Option<String> {
    let open = format!("<{tag}>");
    let close = format!("</{tag}>");
    let start = xml.find(&open)? + open.len();
    let end = xml[start..].find(&close)? + start;
    Some(
        xml[start..end]
            .replace("&amp;", "&")
            .replace("&lt;", "<")
            .replace("&gt;", ">")
            .replace("&quot;", "\"")
            .replace("&apos;", "'"),
    )
}

#[cfg(test)]
mod tests {
    use super::*;
    use chrono::TimeZone;

    #[test]
    fn key_validation_blocks_traversal() {
        assert!(validate_key("avatars/u1.png").is_ok());
        assert!(validate_key("file.txt").is_ok());
        assert!(validate_key("").is_err());
        assert!(validate_key("/abs").is_err());
        assert!(validate_key("../escape").is_err());
        assert!(validate_key("a/../b").is_err());
        assert!(validate_key("a//b").is_err());
        assert!(validate_key("a\\b").is_err());
    }

    #[test]
    fn byte_ranges_resolve_against_the_size() {
        use ByteRange::*;
        assert_eq!(From(0).resolve(10), Some(0..10));
        assert_eq!(From(9).resolve(10), Some(9..10));
        assert_eq!(From(10).resolve(10), None);
        assert_eq!(Between(2, 4).resolve(10), Some(2..5));
        assert_eq!(Between(2, u64::MAX).resolve(10), Some(2..10));
        assert_eq!(Between(10, 12).resolve(10), None);
        assert_eq!(Last(3).resolve(10), Some(7..10));
        assert_eq!(Last(99).resolve(10), Some(0..10));
        assert_eq!(Last(0).resolve(10), None);
        assert_eq!(From(0).resolve(0), None);

        assert_eq!(parse_content_range("bytes 0-9/100"), Some((0..10, 100)));
        for bad in [
            "bytes */100",
            "bytes 0-9/*",
            "bytes 9-0/100",
            "bytes 0-100/100",
            "0-9/100",
        ] {
            assert_eq!(parse_content_range(bad), None, "{bad}");
        }
    }

    #[tokio::test]
    async fn a_file_cut_short_while_streaming_is_an_error() {
        let dir = std::env::temp_dir().join(format!("northstack-cut-{}", uuid::Uuid::new_v4()));
        let storage = Storage::local(&dir);
        storage
            .put("a", &vec![1; 2 * SMALL_FILE as usize], "video/mp4")
            .await
            .unwrap();
        let size = 2 * SMALL_FILE;
        let Opened::Found(obj) = storage.open("a", Some(size), None).await.unwrap() else {
            panic!("not found");
        };
        let file = std::fs::File::options().write(true).open(dir.join("a"));
        file.unwrap().set_len(2 * CHUNK).unwrap();
        assert!(axum::body::to_bytes(obj.body, usize::MAX).await.is_err());
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// A big upload is hashed on a blocking thread (the only one is busy here,
    /// so it has to wait while the runtime goes on), a small one in place.
    #[test]
    fn big_uploads_are_hashed_off_the_runtime_threads() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .max_blocking_threads(1)
            .build()
            .unwrap();
        runtime.block_on(async {
            let (release, busy) = std::sync::mpsc::channel::<()>();
            let blocker = tokio::task::spawn_blocking(move || busy.recv());
            let mut cx = TaskContext::from_waker(std::task::Waker::noop());

            let small = Bytes::from(vec![7; BIG_UPLOAD - 1]);
            let hash = std::pin::pin!(payload_hash(&small)).poll(&mut cx);
            assert!(matches!(hash, Poll::Ready(Ok(h)) if h == hex_sha256(&small)));

            let big = Bytes::from(vec![7; BIG_UPLOAD]);
            let mut hash = std::pin::pin!(payload_hash(&big));
            assert!(hash.as_mut().poll(&mut cx).is_pending());
            release.send(()).unwrap();
            assert_eq!(hash.await.unwrap(), hex_sha256(&big));
            blocker.await.unwrap().unwrap();
        });
    }

    #[test]
    fn sigv4_produces_deterministic_signature() {
        let cfg = S3Config {
            endpoint: "https://s3.us-east-1.amazonaws.com".into(),
            bucket: "my-bucket".into(),
            region: "us-east-1".into(),
            access_key_id: "AKIAIOSFODNN7EXAMPLE".into(),
            secret_access_key: "wJalrXUtnFEMI/K7MDENG/bPxRfiCYEXAMPLEKEY".into(),
            prefix: String::new(),
        };
        let ts = Utc.with_ymd_and_hms(2026, 11, 15, 12, 0, 0).unwrap();
        let (url, headers) = sign_s3_request_at(
            &cfg,
            &Method::GET,
            "dir/hello world.txt",
            &[],
            &hex_sha256(b""),
            ts,
        )
        .unwrap();
        assert_eq!(
            url,
            "https://s3.us-east-1.amazonaws.com/my-bucket/dir/hello%20world.txt"
        );
        let auth = headers.get("authorization").unwrap().to_str().unwrap();
        assert!(auth.starts_with(
            "AWS4-HMAC-SHA256 Credential=AKIAIOSFODNN7EXAMPLE/20261115/us-east-1/s3/aws4_request, SignedHeaders=host;x-amz-content-sha256;x-amz-date, Signature="
        ));

        let presigned = presign_s3_get(&cfg, "dir/a.txt", Duration::from_secs(300), ts).unwrap();
        assert!(presigned.contains("X-Amz-Algorithm=AWS4-HMAC-SHA256"));
        assert!(presigned.contains("X-Amz-Expires=300"));
        assert!(presigned.contains("X-Amz-Signature="));
    }

    #[test]
    fn parses_s3_list_xml() {
        let xml = r#"<ListBucketResult><Contents><Key>backups/a.db</Key><Size>1024</Size><LastModified>2026-11-15T10:00:00Z</LastModified></Contents></ListBucketResult>"#;
        let items = parse_list_xml(xml);
        assert_eq!(items.len(), 1);
        assert_eq!(items[0].key, "backups/a.db");
        assert_eq!(items[0].size, 1024);
        assert!(items[0].modified_at.is_some());
    }

    #[test]
    fn incomplete_s3_listing_needs_a_token() {
        let page =
            |rest: &str| next_page_token(&format!("<ListBucketResult>{rest}</ListBucketResult>"));
        assert_eq!(page("").unwrap(), None);
        assert_eq!(page("<IsTruncated>false</IsTruncated>").unwrap(), None);
        let more = "<IsTruncated>true</IsTruncated>";
        let token = "<NextContinuationToken>a+b/c==</NextContinuationToken>";
        assert_eq!(page(&format!("{more}{token}")).unwrap().unwrap(), "a+b/c==");
        assert!(page(more).is_err());
        assert!(
            page(&format!(
                "{more}<NextContinuationToken></NextContinuationToken>"
            ))
            .is_err()
        );
    }
}
