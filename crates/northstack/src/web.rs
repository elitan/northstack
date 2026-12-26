//! Serves the frontend embedded in the binary with `rust-embed`.
//!
//! - Files under `assets/` (hashed by Vite) are cached for a year. Others are
//!   revalidated on every use, with an `ETag` so an unchanged file is a 304.
//! - Any other path without a matching file returns `index.html`, so client
//!   side routing works.
//! - Bodies are the bytes in the binary, never copied. Each file is gzipped
//!   once, when a browser first asks for it, and every later request shares
//!   that copy.

use std::borrow::Cow;
use std::collections::HashMap;
use std::io::Write;
use std::sync::{Arc, Mutex, PoisonError};

use axum::body::Bytes;
use axum::http::{Extensions, HeaderMap, HeaderValue, Method, StatusCode, Uri, header};
use axum::response::{IntoResponse, Response};
use rust_embed::{EmbeddedFile, RustEmbed};
use tokio::sync::OnceCell;

/// The gzipped file, or `None` if gzip doesn't make it much smaller.
type Gzipped = Arc<OnceCell<Option<Bytes>>>;

/// An embedded frontend and the compressed copies of its files.
pub(crate) struct Frontend {
    get: fn(&str) -> Option<EmbeddedFile>,
    /// By content hash. Only files that are part of the binary, so it can't
    /// grow beyond them.
    gzipped: Mutex<HashMap<[u8; 32], Gzipped>>,
}

/// Marks a response whose encoding is already decided, so the app's
/// compression layer must not compress it (again).
#[derive(Clone)]
struct EncodingDecided;

/// For the compression layer: may it compress this response?
pub(crate) fn encoding_undecided(extensions: &Extensions) -> bool {
    extensions.get::<EncodingDecided>().is_none()
}

impl Frontend {
    pub(crate) fn new<E: RustEmbed>() -> Self {
        Self {
            get: E::get,
            gzipped: Mutex::default(),
        }
    }

    pub(crate) async fn serve(&self, method: Method, uri: Uri, headers: HeaderMap) -> Response {
        let path = uri.path().trim_start_matches('/');
        if path.starts_with("rpc/") {
            return StatusCode::NOT_FOUND.into_response();
        }
        if !path.is_empty() {
            if let Some(file) = (self.get)(path) {
                return self.respond(path, file, &method, &headers).await;
            }
            // A missing file with an extension is a real 404, not a client route.
            if path
                .rsplit('/')
                .next()
                .is_some_and(|last| last.contains('.'))
            {
                return StatusCode::NOT_FOUND.into_response();
            }
        }
        match (self.get)("index.html") {
            Some(index) => self.respond("index.html", index, &method, &headers).await,
            None => (
                StatusCode::NOT_FOUND,
                "frontend not built: run `just build` (or `just dev` for local development)",
            )
                .into_response(),
        }
    }

    async fn respond(
        &self,
        path: &str,
        file: EmbeddedFile,
        method: &Method,
        request: &HeaderMap,
    ) -> Response {
        let mime = mime_guess::from_path(path).first_or_octet_stream();
        let content_type = match mime.essence_str() {
            "text/html" => "text/html; charset=utf-8",
            other => other,
        };
        let cache_control = if path.starts_with("assets/") {
            "public, max-age=31536000, immutable"
        } else {
            "no-cache"
        };
        let hash = file.metadata.sha256_hash();
        let etag = etag(&hash);
        let compressible = compressible(content_type);

        let mut res = ().into_response();
        let headers = res.headers_mut();
        headers.insert(
            header::CACHE_CONTROL,
            HeaderValue::from_static(cache_control),
        );
        if compressible {
            headers.insert(
                header::VARY,
                HeaderValue::from_static(header::ACCEPT_ENCODING.as_str()),
            );
        }
        let not_modified =
            matches!(*method, Method::GET | Method::HEAD) && none_match_fails(request, &etag);
        if let Ok(etag) = HeaderValue::from_str(&etag) {
            headers.insert(header::ETAG, etag);
        }
        if not_modified {
            *res.status_mut() = StatusCode::NOT_MODIFIED;
            return res;
        }
        if let Ok(content_type) = HeaderValue::from_str(content_type) {
            headers.insert(header::CONTENT_TYPE, content_type);
        }

        let raw = match file.data {
            Cow::Borrowed(raw) => raw,
            // Read from disk (debug builds), so it can change at any time:
            // nothing to share, the compression layer handles it.
            Cow::Owned(raw) => {
                *res.body_mut() = raw.into();
                return res;
            }
        };
        let mut body = Bytes::from_static(raw);
        if compressible
            && accepts_gzip(request)
            && let Some(gzipped) = self.gzipped(hash, move || gzip(raw)).await
        {
            headers.insert(header::CONTENT_ENCODING, HeaderValue::from_static("gzip"));
            body = gzipped;
        }
        res.extensions_mut().insert(EncodingDecided);
        *res.body_mut() = body.into();
        res
    }

    /// The shared gzipped copy of a file, made by `gzip` on first use.
    async fn gzipped(
        &self,
        hash: [u8; 32],
        gzip: impl FnOnce() -> Option<Bytes> + Send + 'static,
    ) -> Option<Bytes> {
        let cell = self
            .gzipped
            .lock()
            .unwrap_or_else(PoisonError::into_inner)
            .entry(hash)
            .or_default()
            .clone();
        if let Some(done) = cell.get() {
            return done.clone();
        }
        // Requests that arrive meanwhile wait for the same compression. It runs
        // in its own task: a client that disconnects doesn't make the next one
        // start over.
        tokio::spawn(async move {
            cell.get_or_try_init(|| tokio::task::spawn_blocking(gzip))
                .await
                .cloned()
        })
        .await
        .ok()?
        .ok()?
    }
}

fn gzip(raw: &[u8]) -> Option<Bytes> {
    let mut encoder = flate2::write::GzEncoder::new(Vec::new(), flate2::Compression::default());
    encoder.write_all(raw).ok()?;
    let gzipped = encoder.finish().ok()?;
    // Under 5% saved isn't worth the memory: it stays as long as the app runs,
    // cut to its exact size.
    (gzipped.len() < raw.len() / 20 * 19).then(|| Bytes::from(gzipped.into_boxed_slice()))
}

/// Weak, because the gzipped and the plain body share it.
fn etag(hash: &[u8; 32]) -> String {
    let hex: String = hash[..16].iter().map(|b| format!("{b:02x}")).collect();
    format!("W/\"{hex}\"")
}

/// Whether `If-None-Match` lists this ETag: the client already has the file.
fn none_match_fails(request: &HeaderMap, etag: &str) -> bool {
    let opaque = |tag: &str| tag.trim().trim_start_matches("W/").to_owned();
    request
        .get_all(header::IF_NONE_MATCH)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
        .any(|tag| tag.trim() == "*" || opaque(tag) == opaque(etag))
}

/// Everything except formats that are compressed already.
fn compressible(content_type: &str) -> bool {
    if content_type == "image/svg+xml" {
        return true;
    }
    !["image/", "video/", "audio/", "font/woff"]
        .iter()
        .any(|prefix| content_type.starts_with(prefix))
        && !matches!(
            content_type,
            "application/zip" | "application/gzip" | "application/font-woff"
        )
}

/// Whether gzip is the encoding the client prefers, by the rules the
/// compression layer uses: the highest `q` wins, gzip wins a tie with
/// `identity`, `q=0` means never and `*` stands for whatever isn't listed.
fn accepts_gzip(request: &HeaderMap) -> bool {
    let (mut gzip, mut identity, mut any) = (None, None, None);
    for item in request
        .get_all(header::ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
    {
        let mut parts = item.split(';').map(str::trim);
        let name = parts.next().unwrap_or_default().to_ascii_lowercase();
        let q = parts
            .find_map(|p| p.strip_prefix("q=").or_else(|| p.strip_prefix("Q=")))
            .map_or(1.0, |q| q.parse::<f32>().unwrap_or(0.0));
        match name.as_str() {
            "gzip" | "x-gzip" => gzip = Some(q),
            "identity" => identity = Some(q),
            "*" => any = Some(q),
            _ => {}
        }
    }
    let gzip = gzip.or(any).unwrap_or(0.0);
    gzip > 0.0 && gzip >= identity.or(any).unwrap_or(0.0)
}

#[cfg(test)]
mod tests {
    use std::future::Future;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::mpsc;
    use std::task::{Context, Waker};

    use super::*;

    const HASH: [u8; 32] = [1; 32];

    fn frontend() -> Frontend {
        Frontend {
            get: |_| None,
            gzipped: Mutex::default(),
        }
    }

    /// The first request is dropped while its compression is known to be
    /// running: it can't end before `finish`. The next request must get that
    /// compression's result, not one of its own.
    #[tokio::test]
    async fn a_dropped_request_neither_restarts_nor_loses_the_compression() {
        let frontend = Arc::new(frontend());
        let (started, running) = tokio::sync::oneshot::channel();
        let (finish, wait_for_finish) = mpsc::channel::<()>();

        let first = tokio::spawn({
            let frontend = frontend.clone();
            async move {
                let gzip = move || {
                    let _ = started.send(());
                    let _ = wait_for_finish.recv();
                    Some(Bytes::from_static(b"first"))
                };
                frontend.gzipped(HASH, gzip).await
            }
        });
        running.await.expect("the first compression starts");
        first.abort();
        assert!(first.await.expect_err("dropped, not done").is_cancelled());

        finish.send(()).expect("the compression is still running");
        let second = frontend
            .gzipped(HASH, || Some(Bytes::from_static(b"second")))
            .await;
        assert_eq!(second.as_deref(), Some(&b"first"[..]));
    }

    /// All requests are waiting before the first compression may end.
    #[tokio::test]
    async fn simultaneous_requests_compress_once() {
        let frontend = frontend();
        let compressions = Arc::new(AtomicUsize::new(0));
        let (finish, wait_for_finish) = mpsc::channel::<()>();
        let wait_for_finish = Arc::new(Mutex::new(wait_for_finish));

        let mut requests: Vec<_> = (0..100)
            .map(|_| {
                let compressions = compressions.clone();
                let wait_for_finish = wait_for_finish.clone();
                Box::pin(frontend.gzipped(HASH, move || {
                    compressions.fetch_add(1, Ordering::SeqCst);
                    // Returns once `finish` is dropped.
                    let _ = wait_for_finish.lock().unwrap().recv();
                    Some(Bytes::from_static(b"gzipped"))
                }))
            })
            .collect();
        for request in &mut requests {
            let poll = request
                .as_mut()
                .poll(&mut Context::from_waker(Waker::noop()));
            assert!(poll.is_pending());
        }
        drop(finish);
        for request in requests {
            assert_eq!(request.await.as_deref(), Some(&b"gzipped"[..]));
        }
        assert_eq!(compressions.load(Ordering::SeqCst), 1);
    }
}
