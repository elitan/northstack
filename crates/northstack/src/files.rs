//! Flat, ID-addressed file uploads and downloads: upload a file, get a UUID back.
//!
//! Enable on [`App`](crate::App):
//!
//! ```ignore
//! App::new().files(Files::from_env())
//! ```
//!
//! Blobs are stored flat in [`Storage`] under their UUID (no directories, no
//! filename collisions, no path traversal), while metadata (`filename`,
//! `content_type`, `size_bytes`, owner/org) lives in `northstack_files`.
//! App tables just reference `file_id UUID REFERENCES northstack_files(id)`.
//!
//! HTTP routes:
//! - `POST /files` (raw body + `Content-Type`, optional `?filename=...&public=true`) -> [`FileRecord`]
//! - `GET /files/{id}` (optional `?download=1`) -> raw bytes with stored `Content-Type`,
//!   streamed; supports `Range`, `If-Range`, `If-None-Match` and `HEAD`
//! - `DELETE /files/{id}` -> `{ "deleted": true }`
//!
//! When [`App::auth`](crate::App::auth) is enabled, uploads require login and
//! downloads are private by default (checked against login / org membership)
//! unless the file was uploaded with `public=true`.

use std::pin::Pin;
use std::task::{Context, Poll, ready};
use std::time::Duration;

use axum::Json;
use axum::body::{Body, Bytes};
use axum::extract::{Path, Query, State};
use axum::http::header::{
    ACCEPT_ENCODING, ACCEPT_RANGES, CACHE_CONTROL, CONTENT_DISPOSITION, CONTENT_LENGTH,
    CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderName, HeaderValue, IF_NONE_MATCH, IF_RANGE, RANGE,
    VARY,
};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use chrono::{DateTime, Utc};
use futures_core::Stream;
use serde::{Deserialize, Serialize};
use sqlx::SqlitePool;
use tower_http::timeout::{TimeoutBody, TimeoutError};
use ts_rs::TS;
use uuid::Uuid;

use crate::auth::{AuthUser, origin_allowed};
use crate::error::RpcError;
use crate::orgs::{AuthOrg, OrgRole};
use crate::storage::{ByteRange, Opened, Storage};

const DEFAULT_MAX_BYTES: usize = 25 * 1024 * 1024;
/// How long an upload may take depends on its size, see [`read_upload`], so it
/// has no request timeout.
pub(crate) const UPLOAD: &str = "/files";
/// How long a client may send nothing during an upload.
const UPLOAD_SILENCE: Duration = Duration::from_secs(30);
/// How slow an upload may be on average (0.4 Mbit/s), in bytes per second.
const MIN_UPLOAD_SPEED: u64 = 50_000;
const X_CONTENT_TYPE_OPTIONS: HeaderName = HeaderName::from_static("x-content-type-options");

/// Configuration for [`App::files`](crate::App::files).
#[derive(Debug, Clone)]
pub struct Files {
    storage: Storage,
    max_bytes: usize,
    allow_public_uploads: bool,
}

impl Files {
    pub fn new(storage: Storage) -> Self {
        Self {
            storage,
            max_bytes: DEFAULT_MAX_BYTES,
            allow_public_uploads: true,
        }
    }

    /// Build using [`Storage::from_env`] (S3 when `S3_BUCKET` is set, else local
    /// `STORAGE_DIR` / `data/storage`).
    pub fn from_env() -> Self {
        Self::new(Storage::from_env())
    }

    /// Maximum upload size in bytes. Defaults to 25 MiB.
    pub fn max_bytes(mut self, bytes: usize) -> Self {
        self.max_bytes = bytes.max(1);
        self
    }

    /// Whether `POST /files?public=true` is allowed. Defaults to `true`.
    pub fn allow_public_uploads(mut self, allow: bool) -> Self {
        self.allow_public_uploads = allow;
        self
    }

    pub fn storage(&self) -> &Storage {
        &self.storage
    }
}

/// Metadata row from `northstack_files`, returned by `POST /files` and [`put`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize, sqlx::FromRow, TS)]
#[serde(rename_all = "camelCase")]
pub struct FileRecord {
    pub id: Uuid,
    pub filename: String,
    pub content_type: String,
    pub size_bytes: i64,
    pub public: bool,
    pub uploaded_by: Option<Uuid>,
    pub org_id: Option<Uuid>,
    pub created_at: DateTime<Utc>,
}

/// Options for [`put`].
#[derive(Debug, Clone, Default)]
pub struct PutFileOptions {
    pub public: bool,
    pub uploaded_by: Option<Uuid>,
    pub org_id: Option<Uuid>,
}

/// Store a file flat under a new UUIDv7 and record its metadata in `northstack_files`.
pub async fn put(
    pool: &SqlitePool,
    storage: &Storage,
    bytes: &[u8],
    filename: &str,
    content_type: &str,
    opts: PutFileOptions,
) -> anyhow::Result<FileRecord> {
    let bytes = Bytes::copy_from_slice(bytes);
    put_bytes(pool, storage, bytes, filename, content_type, opts).await
}

/// Like [`put`], without copying the data.
async fn put_bytes(
    pool: &SqlitePool,
    storage: &Storage,
    bytes: Bytes,
    filename: &str,
    content_type: &str,
    opts: PutFileOptions,
) -> anyhow::Result<FileRecord> {
    let size = bytes.len() as i64;
    let id = Uuid::now_v7();
    let key = id.to_string();
    let filename = sanitize_filename(filename);
    let content_type = sanitize_content_type(content_type);
    storage.put_bytes(&key, bytes, &content_type).await?;

    let row = sqlx::query_as::<_, FileRecord>(
        "INSERT INTO northstack_files (id, filename, content_type, size_bytes, public, uploaded_by, org_id)
         VALUES ($1, $2, $3, $4, $5, $6, $7)
         RETURNING id, filename, content_type, size_bytes, public, uploaded_by, org_id, created_at",
    )
    .bind(id)
    .bind(&filename)
    .bind(&content_type)
    .bind(size)
    .bind(opts.public)
    .bind(opts.uploaded_by)
    .bind(opts.org_id)
    .fetch_one(pool)
    .await;

    match row {
        Ok(rec) => Ok(rec),
        Err(e) => {
            let _ = storage.delete(&key).await;
            Err(e.into())
        }
    }
}

/// Read file metadata without downloading the blob.
pub async fn meta(pool: &SqlitePool, id: Uuid) -> sqlx::Result<Option<FileRecord>> {
    sqlx::query_as(
        "SELECT id, filename, content_type, size_bytes, public, uploaded_by, org_id, created_at
         FROM northstack_files WHERE id = $1",
    )
    .bind(id)
    .fetch_optional(pool)
    .await
}

/// Fetch file metadata and bytes by ID.
pub async fn get(
    pool: &SqlitePool,
    storage: &Storage,
    id: Uuid,
) -> anyhow::Result<Option<(FileRecord, Vec<u8>)>> {
    let Some(rec) = meta(pool, id).await? else {
        return Ok(None);
    };
    let Some(obj) = storage.get(&id.to_string()).await? else {
        return Ok(None);
    };
    Ok(Some((rec, obj.bytes)))
}

/// Delete a file's metadata row and its stored blob. Returns `true` if a row existed.
pub async fn delete(pool: &SqlitePool, storage: &Storage, id: Uuid) -> anyhow::Result<bool> {
    let res = sqlx::query("DELETE FROM northstack_files WHERE id = $1")
        .bind(id)
        .execute(pool)
        .await?;
    storage.delete(&id.to_string()).await?;
    Ok(res.rows_affected() > 0)
}

// --- HTTP routes -------------------------------------------------------------

#[derive(Clone)]
struct FilesState {
    pool: SqlitePool,
    config: Files,
    auth_enabled: bool,
    trusted_origins: Vec<String>,
}

pub(crate) fn router(
    pool: SqlitePool,
    config: Files,
    auth_enabled: bool,
    trusted_origins: Vec<String>,
) -> axum::Router {
    let state = FilesState {
        pool,
        config,
        auth_enabled,
        trusted_origins,
    };
    axum::Router::new()
        .route(UPLOAD, axum::routing::post(upload_http))
        .route(
            "/files/{id}",
            axum::routing::get(download_http).delete(delete_http),
        )
        .with_state(state)
}

#[derive(Deserialize)]
struct UploadQuery {
    filename: Option<String>,
    public: Option<String>,
}

async fn upload_http(
    State(st): State<FilesState>,
    Query(q): Query<UploadQuery>,
    req: axum::extract::Request,
) -> Response {
    let (parts, body) = req.into_parts();
    if st.auth_enabled && !origin_allowed(&parts.headers, &st.trusted_origins) {
        return RpcError::forbidden("cross-origin request blocked").into_response();
    }
    let user = parts.extensions.get::<AuthUser>().cloned();
    let org = parts.extensions.get::<AuthOrg>().cloned();
    if st.auth_enabled && user.is_none() {
        return RpcError::unauthorized("not authenticated").into_response();
    }
    let is_public = parse_flag(q.public.as_deref());
    if is_public && !st.config.allow_public_uploads {
        return RpcError::forbidden("public file uploads are disabled").into_response();
    }

    let bytes = match read_upload(&parts.headers, body, st.config.max_bytes).await {
        Ok(b) => b,
        Err((status, error)) => return (status, Json(error)).into_response(),
    };
    if bytes.is_empty() {
        return RpcError::bad_request("uploaded file is empty").into_response();
    }

    let content_type = parts
        .headers
        .get(CONTENT_TYPE)
        .and_then(|v| v.to_str().ok())
        .unwrap_or("application/octet-stream");
    let filename = q.filename.as_deref().unwrap_or("");
    let opts = PutFileOptions {
        public: is_public,
        uploaded_by: user.map(|u| u.id),
        org_id: org.map(|o| o.id),
    };

    match put_bytes(
        &st.pool,
        &st.config.storage,
        bytes,
        filename,
        content_type,
        opts,
    )
    .await
    {
        Ok(rec) => (StatusCode::OK, Json(rec)).into_response(),
        Err(e) => RpcError::internal(e).into_response(),
    }
}

/// Read an upload. It may take 30 s plus the time its size needs at
/// [`MIN_UPLOAD_SPEED`]: with only the limit on silence, a client that sends a
/// byte now and then could keep `max_bytes` in memory for good.
async fn read_upload(
    headers: &HeaderMap,
    body: Body,
    max_bytes: usize,
) -> Result<Bytes, (StatusCode, RpcError)> {
    let size = headers
        .get(CONTENT_LENGTH)
        .and_then(|v| v.to_str().ok()?.parse().ok())
        .unwrap_or(u64::MAX)
        .min(max_bytes as u64);
    let limit = UPLOAD_SILENCE + Duration::from_secs(size / MIN_UPLOAD_SPEED);
    let body = Body::new(TimeoutBody::new(UPLOAD_SILENCE, body));
    let (status, message) =
        match tokio::time::timeout(limit, axum::body::to_bytes(body, max_bytes)).await {
            Ok(Ok(bytes)) => return Ok(bytes),
            Ok(Err(e)) if is_timeout(&e) => (
                StatusCode::REQUEST_TIMEOUT,
                format!(
                    "upload stopped: no data arrived for {} seconds",
                    UPLOAD_SILENCE.as_secs()
                ),
            ),
            Ok(Err(e)) => (StatusCode::BAD_REQUEST, format!("invalid upload body: {e}")),
            Err(_) => (
                StatusCode::REQUEST_TIMEOUT,
                format!(
                    "upload too slow: not finished after {} seconds",
                    limit.as_secs()
                ),
            ),
        };
    Err((status, RpcError::bad_request(message)))
}

/// Did [`TimeoutBody`] end the upload?
fn is_timeout(error: &axum::Error) -> bool {
    let mut source = std::error::Error::source(error);
    while let Some(error) = source {
        if error.is::<TimeoutError>() {
            return true;
        }
        source = error.source();
    }
    false
}

#[derive(Deserialize)]
struct DownloadQuery {
    download: Option<String>,
}

/// Response extension that keeps the app's gzip layer away from a response.
#[derive(Clone, Copy)]
pub(crate) struct NoGzip;

async fn download_http(
    State(st): State<FilesState>,
    method: Method,
    Path(id_str): Path<String>,
    Query(q): Query<DownloadQuery>,
    req_headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Response {
    let Ok(id) = Uuid::parse_str(&id_str) else {
        return RpcError::not_found("file not found").into_response();
    };
    let rec = match meta(&st.pool, id).await {
        Ok(Some(r)) => r,
        Ok(None) => return RpcError::not_found("file not found").into_response(),
        Err(e) => return RpcError::internal(e).into_response(),
    };

    if !rec.public && st.auth_enabled {
        let Some(user) = extensions.get::<AuthUser>() else {
            return RpcError::unauthorized("not authenticated").into_response();
        };
        if let Some(file_org) = rec.org_id {
            match is_org_member(&st.pool, file_org, user.id).await {
                Ok(true) => {}
                Ok(false) => {
                    return RpcError::forbidden("not a member of this file's organization")
                        .into_response();
                }
                Err(e) => return RpcError::internal(e).into_response(),
            }
        } else if let Some(owner) = rec.uploaded_by
            && owner != user.id
        {
            return RpcError::forbidden("not allowed to access this file").into_response();
        }
    }

    let mut headers = HeaderMap::new();
    if let Ok(v) = HeaderValue::from_str(&rec.content_type) {
        headers.insert(CONTENT_TYPE, v);
    }
    headers.insert(X_CONTENT_TYPE_OPTIONS, HeaderValue::from_static("nosniff"));
    let cache = if rec.public {
        "public, max-age=31536000, immutable"
    } else {
        "private, max-age=31536000, immutable"
    };
    headers.insert(CACHE_CONTROL, HeaderValue::from_static(cache));

    // The bytes behind an ID never change, so the ID is the validator. Text may
    // go out gzipped, i.e. as different bytes, so there it's a weak one: a weak
    // ETag can't be used in `If-Range` to glue plain bytes onto a gzipped part.
    let gzip = is_compressible_mime(&rec.content_type);
    let tag = format!("\"{id}\"");
    let etag = if gzip {
        format!("W/{tag}")
    } else {
        tag.clone()
    };
    if let Ok(v) = HeaderValue::from_str(&etag) {
        headers.insert(ETAG, v);
    }
    if etag_matches(&req_headers, &tag) {
        headers.remove(CONTENT_TYPE);
        if gzip {
            headers.insert(VARY, ACCEPT_ENCODING.into());
        }
        return (StatusCode::NOT_MODIFIED, headers).into_response();
    }
    headers.insert(ACCEPT_RANGES, HeaderValue::from_static("bytes"));

    // Never render active scriptable documents (HTML, SVG, JS) inline on the app origin.
    if parse_flag(q.download.as_deref()) || is_unsafe_inline_mime(&rec.content_type) {
        let disp = if rec.filename.is_empty() {
            "attachment".to_string()
        } else {
            let safe = rec.filename.replace(['"', '\\'], "_");
            format!("attachment; filename=\"{safe}\"")
        };
        if let Ok(v) = HeaderValue::from_str(&disp) {
            headers.insert(CONTENT_DISPOSITION, v);
        }
    }

    let key = id.to_string();
    let mut res = if method == Method::HEAD {
        match st.config.storage.exists(&key).await {
            Ok(true) => {}
            Ok(false) => return RpcError::not_found("file not found").into_response(),
            Err(e) => return RpcError::internal(e).into_response(),
        }
        headers.insert(CONTENT_LENGTH, rec.size_bytes.into());
        (StatusCode::OK, headers).into_response()
    } else {
        // `If-Range`: only send a part if the client's other parts are of this file.
        let range = req_headers
            .get(RANGE)
            .filter(|_| {
                req_headers
                    .get(IF_RANGE)
                    .is_none_or(|v| !gzip && v.as_bytes() == tag.as_bytes())
            })
            .and_then(|v| v.to_str().ok())
            .and_then(parse_range);
        let obj = match st
            .config
            .storage
            .open(&key, Some(rec.size_bytes as u64), range)
            .await
        {
            Ok(Opened::Found(obj)) => obj,
            Ok(Opened::NotFound) => return RpcError::not_found("file not found").into_response(),
            Ok(Opened::RangeNotSatisfiable) => {
                let size = format!("bytes */{}", rec.size_bytes);
                return (StatusCode::RANGE_NOT_SATISFIABLE, [(CONTENT_RANGE, size)])
                    .into_response();
            }
            Err(e) => return RpcError::internal(e).into_response(),
        };
        headers.insert(CONTENT_LENGTH, obj.len.into());
        let mut status = StatusCode::OK;
        if let Some((part, total)) = obj.part {
            let v = format!("bytes {}-{}/{total}", part.start, part.end - 1);
            if let Ok(v) = HeaderValue::from_str(&v) {
                headers.insert(CONTENT_RANGE, v);
            }
            status = StatusCode::PARTIAL_CONTENT;
        }
        let body = if gzip {
            Body::from_stream(Yielding::new(obj.body.into_data_stream()))
        } else {
            obj.body
        };
        (status, headers, body).into_response()
    };
    if !gzip {
        res.extensions_mut().insert(NoGzip);
    }
    res
}

/// Lets other tasks run after every chunk. Gzipping takes milliseconds per
/// chunk, and while the next one is ready the connection would just carry on
/// and keep other requests off this thread.
struct Yielding<S> {
    chunks: S,
    yield_next: bool,
}

impl<S> Yielding<S> {
    fn new(chunks: S) -> Self {
        Self {
            chunks,
            yield_next: false,
        }
    }
}

impl<S: Stream + Unpin> Stream for Yielding<S> {
    type Item = S::Item;

    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<S::Item>> {
        if std::mem::take(&mut self.yield_next) {
            cx.waker().wake_by_ref();
            return Poll::Pending;
        }
        let chunk = ready!(Pin::new(&mut self.chunks).poll_next(cx));
        self.yield_next = chunk.is_some();
        Poll::Ready(chunk)
    }
}

async fn delete_http(
    State(st): State<FilesState>,
    Path(id_str): Path<String>,
    headers: HeaderMap,
    extensions: axum::http::Extensions,
) -> Response {
    if st.auth_enabled && !origin_allowed(&headers, &st.trusted_origins) {
        return RpcError::forbidden("cross-origin request blocked").into_response();
    }
    let Ok(id) = Uuid::parse_str(&id_str) else {
        return RpcError::not_found("file not found").into_response();
    };
    let rec = match meta(&st.pool, id).await {
        Ok(Some(r)) => r,
        Ok(None) => return RpcError::not_found("file not found").into_response(),
        Err(e) => return RpcError::internal(e).into_response(),
    };

    if st.auth_enabled {
        let Some(user) = extensions.get::<AuthUser>() else {
            return RpcError::unauthorized("not authenticated").into_response();
        };
        let is_uploader = rec.uploaded_by == Some(user.id);
        let allowed = if let Some(file_org) = rec.org_id {
            if is_uploader {
                matches!(is_org_member(&st.pool, file_org, user.id).await, Ok(true))
            } else {
                matches!(
                    member_role(&st.pool, file_org, user.id).await,
                    Ok(Some(role)) if role.satisfies(OrgRole::Admin)
                )
            }
        } else {
            is_uploader
        };
        if !allowed {
            return RpcError::forbidden("not allowed to delete this file").into_response();
        }
    }

    match delete(&st.pool, &st.config.storage, id).await {
        Ok(deleted) => (
            StatusCode::OK,
            Json(serde_json::json!({ "deleted": deleted })),
        )
            .into_response(),
        Err(e) => RpcError::internal(e).into_response(),
    }
}

async fn is_org_member(pool: &SqlitePool, org_id: Uuid, user_id: Uuid) -> sqlx::Result<bool> {
    sqlx::query_scalar(
        "SELECT EXISTS (SELECT 1 FROM northstack_org_members WHERE org_id = $1 AND user_id = $2)",
    )
    .bind(org_id)
    .bind(user_id)
    .fetch_one(pool)
    .await
}

async fn member_role(
    pool: &SqlitePool,
    org_id: Uuid,
    user_id: Uuid,
) -> sqlx::Result<Option<OrgRole>> {
    sqlx::query_scalar("SELECT role FROM northstack_org_members WHERE org_id = $1 AND user_id = $2")
        .bind(org_id)
        .bind(user_id)
        .fetch_optional(pool)
        .await
}

fn parse_flag(raw: Option<&str>) -> bool {
    matches!(
        raw.map(str::trim).map(str::to_ascii_lowercase).as_deref(),
        Some("1" | "true" | "yes")
    )
}

fn sanitize_filename(raw: &str) -> String {
    let base = raw.rsplit(['/', '\\']).next().unwrap_or("").trim();
    base.chars().filter(|c| !c.is_control()).take(255).collect()
}

fn sanitize_content_type(raw: &str) -> String {
    let ct = raw
        .split(';')
        .next()
        .unwrap_or("")
        .trim()
        .to_ascii_lowercase();
    if ct.is_empty() || !ct.contains('/') || ct.chars().any(|c| c.is_control() || c.is_whitespace())
    {
        "application/octet-stream".to_string()
    } else {
        ct
    }
}

/// Whether `If-None-Match` lists this file's ETag (weak or strong) or `*`.
fn etag_matches(headers: &HeaderMap, tag: &str) -> bool {
    headers
        .get_all(IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .map(str::trim)
        .any(|v| v == "*" || v.strip_prefix("W/").unwrap_or(v) == tag)
}

/// A `Range` header with a single range. Anything else (several ranges, another
/// unit, bad syntax) is `None`: a server may ignore those and send it all.
fn parse_range(raw: &str) -> Option<ByteRange> {
    let (unit, range) = raw.split_once('=')?;
    if !unit.trim().eq_ignore_ascii_case("bytes") {
        return None;
    }
    let (first, last) = range.trim().split_once('-')?;
    if !(first.bytes().chain(last.bytes())).all(|b| b.is_ascii_digit()) {
        return None;
    }
    // Only too many digits can still fail to parse.
    let number = |s: &str| s.parse::<u64>().unwrap_or(u64::MAX);
    match (first, last) {
        ("", "") => None,
        ("", n) => Some(ByteRange::Last(number(n))),
        (a, "") => Some(ByteRange::From(number(a))),
        (a, b) => {
            let (a, b) = (number(a), number(b));
            (a <= b).then_some(ByteRange::Between(a, b))
        }
    }
}

/// Text formats: gzip makes them several times smaller. Everything else people
/// upload (PDF, images, video, zip, Office files) is compressed already, so gzip
/// would only burn CPU, and drop `Content-Length` and `Range` support.
fn is_compressible_mime(ct: &str) -> bool {
    ct.starts_with("text/")
        || ["json", "xml", "javascript", "yaml", "csv", "sql"]
            .iter()
            .any(|t| ct.ends_with(t))
}

fn is_unsafe_inline_mime(ct: &str) -> bool {
    matches!(
        ct,
        "text/html"
            | "application/xhtml+xml"
            | "image/svg+xml"
            | "application/javascript"
            | "text/javascript"
            | "application/xml"
            | "text/xml"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn sanitizes_filenames_and_mime_types() {
        assert_eq!(sanitize_filename("../../evil/photo.png"), "photo.png");
        assert_eq!(sanitize_filename("C:\\Users\\a\\doc.pdf"), "doc.pdf");
        assert_eq!(
            sanitize_content_type("image/PNG; charset=utf-8"),
            "image/png"
        );
        assert_eq!(
            sanitize_content_type("bad\r\nheader"),
            "application/octet-stream"
        );
        assert!(is_unsafe_inline_mime("text/html"));
        assert!(is_unsafe_inline_mime("image/svg+xml"));
        assert!(!is_unsafe_inline_mime("image/png"));
    }

    #[test]
    fn parses_single_ranges_and_ignores_the_rest() {
        use ByteRange::*;
        for (raw, want) in [
            ("bytes=0-1", Some(Between(0, 1))),
            ("Bytes= 5- ", Some(From(5))),
            ("bytes=-10", Some(Last(10))),
            ("bytes=0-99999999999999999999", Some(Between(0, u64::MAX))),
            ("bytes=2-1", None),
            ("bytes=-", None),
            ("bytes=0-1,4-5", None),
            ("bytes=+1-2", None),
            ("bytes=a-b", None),
            ("items=0-1", None),
            ("bytes", None),
        ] {
            assert_eq!(parse_range(raw), want, "{raw}");
        }
    }

    #[tokio::test]
    async fn yielding_pauses_after_every_chunk_and_keeps_them_all() {
        struct Ready(u32);
        impl Stream for Ready {
            type Item = u32;
            fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<u32>> {
                self.0 += 1;
                Poll::Ready((self.0 <= 3).then_some(self.0))
            }
        }
        let mut stream = Yielding::new(Ready(0));
        let mut polls = Vec::new();
        std::future::poll_fn(|cx| {
            let next = Pin::new(&mut stream).poll_next(cx);
            polls.push(next);
            match next {
                Poll::Ready(None) => Poll::Ready(()),
                Poll::Ready(Some(_)) => {
                    cx.waker().wake_by_ref();
                    Poll::Pending
                }
                // Only continues if the stream asked to be polled again.
                Poll::Pending => Poll::Pending,
            }
        })
        .await;
        let some = |n| Poll::Ready(Some(n));
        let wait = Poll::Pending;
        assert_eq!(
            polls,
            [
                some(1),
                wait,
                some(2),
                wait,
                some(3),
                wait,
                Poll::Ready(None)
            ]
        );
    }

    #[test]
    fn only_text_formats_are_compressible() {
        for ct in [
            "text/csv",
            "application/json",
            "image/svg+xml",
            "application/ld+json",
        ] {
            assert!(is_compressible_mime(ct), "{ct}");
        }
        for ct in [
            "application/pdf",
            "application/zip",
            "video/mp4",
            "image/png",
            "application/octet-stream",
            "application/vnd.openxmlformats-officedocument.spreadsheetml.sheet",
        ] {
            assert!(!is_compressible_mime(ct), "{ct}");
        }
    }
}
