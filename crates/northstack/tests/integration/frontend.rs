//! The embedded frontend: encodings, caching and the `index.html` fallback.

use std::borrow::Cow;
use std::io::Read;
use std::sync::LazyLock;
use std::time::Duration;

use axum::Router;
use axum::body::{Body, Bytes};
use axum::http::{HeaderMap, Request, StatusCode};
use northstack::App;
use rust_embed::{EmbeddedFile, Metadata, RustEmbed};
use sqlx::sqlite::SqlitePoolOptions;
use tower::ServiceExt;

const INDEX: &[u8] =
    b"<!doctype html><title>app</title><div id=root></div><script src=/assets/app-1.js></script>";
static TINY: &[u8] = b"ok";
/// Compressible content that isn't a real font, to prove it's the type that counts.
static FONT: &[u8] = &[b'f'; 4096];

static JS: LazyLock<&'static [u8]> = LazyLock::new(|| {
    let mut js = String::new();
    for i in 0..20_000 {
        js += &format!("export const v{i} = {};\n", i * 7919 % 10_007);
    }
    js.leak().as_bytes()
});
/// Random-looking bytes that gzip can't shrink.
static NOISE: LazyLock<&'static [u8]> = LazyLock::new(|| {
    let mut x = 1u64;
    let noise: Vec<u8> = (0..4096)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            (x >> 32) as u8
        })
        .collect();
    noise.leak()
});

/// What `#[derive(RustEmbed)]` generates in a release build. (Under test the
/// derive reads from disk instead.)
struct Embedded;

impl RustEmbed for Embedded {
    fn get(path: &str) -> Option<EmbeddedFile> {
        let (data, id): (&'static [u8], u8) = match path {
            "index.html" => (INDEX, 1),
            "assets/app-1.js" => (*JS, 2),
            "assets/font.woff2" => (FONT, 3),
            "data.bin" => (*NOISE, 4),
            "robots.txt" => (TINY, 5),
            _ => return None,
        };
        Some(file(Cow::Borrowed(data), id))
    }
    fn iter() -> impl Iterator<Item = Cow<'static, str>> + 'static {
        std::iter::empty()
    }
}

/// What the derive generates in a debug build: read from disk on every call.
struct OnDisk;

impl RustEmbed for OnDisk {
    fn get(path: &str) -> Option<EmbeddedFile> {
        Embedded::get(path).map(|f| EmbeddedFile {
            data: Cow::Owned(f.data.into_owned()),
            metadata: f.metadata,
        })
    }
    fn iter() -> impl Iterator<Item = Cow<'static, str>> + 'static {
        std::iter::empty()
    }
}

fn file(data: Cow<'static, [u8]>, id: u8) -> EmbeddedFile {
    EmbeddedFile {
        data,
        metadata: Metadata::__rust_embed_new([id; 32], None, None),
    }
}

fn app<E: RustEmbed + 'static>() -> Router {
    let pool = SqlitePoolOptions::new()
        .connect_lazy("sqlite::memory:")
        .unwrap();
    App::<()>::new()
        .frontend::<E>()
        .router((), pool, Duration::from_secs(30))
}

async fn send(
    app: &Router,
    method: &str,
    path: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Bytes) {
    let mut req = Request::builder().method(method).uri(path);
    for (name, value) in headers {
        req = req.header(*name, *value);
    }
    let res = app
        .clone()
        .oneshot(req.body(Body::empty()).unwrap())
        .await
        .unwrap();
    let (parts, body) = res.into_parts();
    let body = axum::body::to_bytes(body, usize::MAX).await.unwrap();
    (parts.status, parts.headers, body)
}

async fn get(app: &Router, path: &str, encoding: &str) -> (HeaderMap, Bytes) {
    let (status, headers, body) = send(app, "GET", path, &[("accept-encoding", encoding)]).await;
    assert_eq!(status, 200, "{path}");
    (headers, body)
}

fn gunzip(body: &[u8]) -> Vec<u8> {
    let mut out = Vec::new();
    flate2::read::GzDecoder::new(body)
        .read_to_end(&mut out)
        .unwrap();
    out
}

const BROWSER: &str = "gzip, deflate, br, zstd";

#[tokio::test]
async fn plain_bodies_are_the_embedded_bytes_not_a_copy() {
    let app = app::<Embedded>();
    let (headers, body) = get(&app, "/assets/app-1.js", "identity").await;
    assert_eq!(body.as_ptr(), JS.as_ptr());
    assert_eq!(body.len(), JS.len());
    assert!(!headers.contains_key("content-encoding"));
    // A shared cache must not give this one to a browser that wants gzip, or
    // the other way around.
    assert_eq!(headers["vary"], "accept-encoding");
    assert_eq!(headers["content-type"], "text/javascript");
    assert_eq!(
        headers["cache-control"],
        "public, max-age=31536000, immutable"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn simultaneous_first_requests_share_one_gzipped_copy() {
    let app = app::<Embedded>();
    let mut first = tokio::task::JoinSet::new();
    for _ in 0..100 {
        let app = app.clone();
        first.spawn(async move { get(&app, "/assets/app-1.js", BROWSER).await });
    }
    let bodies = first.join_all().await;
    let (_, shared) = &bodies[0];
    assert_eq!(gunzip(shared), *JS);
    for (headers, body) in &bodies {
        assert_eq!(body.as_ptr(), shared.as_ptr(), "compressed again");
        assert_eq!(headers["content-encoding"], "gzip");
        assert_eq!(headers.get_all("content-encoding").iter().count(), 1);
        assert_eq!(headers["vary"], "accept-encoding");
        assert_eq!(headers["content-length"], shared.len().to_string());
    }
}

#[tokio::test]
async fn a_client_that_gives_up_does_not_stop_the_compression() {
    let app = app::<Embedded>();
    let first = get(&app, "/assets/app-1.js", BROWSER);
    assert!(
        tokio::time::timeout(Duration::from_micros(1), first)
            .await
            .is_err()
    );
    let (headers, body) = get(&app, "/assets/app-1.js", BROWSER).await;
    assert_eq!(headers["content-encoding"], "gzip");
    assert_eq!(gunzip(&body), *JS);
}

#[tokio::test]
async fn accept_encoding_decides() {
    let app = app::<Embedded>();
    for (accept, gzip) in [
        ("gzip", true),
        ("GZIP", true),
        ("x-gzip", true),
        (BROWSER, true),
        ("br;q=1.0, gzip;q=0.8, *;q=0.1", true),
        ("gzip;q=0.5, identity;q=0.5", true),
        ("identity;q=0, gzip", true),
        ("*", true),
        ("", false),
        ("br", false),
        ("identity", false),
        ("gzip;q=0", false),
        ("gzip; q=0.000, *", false),
        ("*;q=0, identity", false),
        ("gzip;q=0.5, identity", false),
        ("gzip;q=nonsense", false),
    ] {
        let (headers, body) = get(&app, "/assets/app-1.js", accept).await;
        assert_eq!(headers.contains_key("content-encoding"), gzip, "{accept:?}");
        let body = if gzip { gunzip(&body) } else { body.to_vec() };
        assert_eq!(body, *JS, "{accept:?}");
    }
    let (_, headers, body) = send(&app, "GET", "/assets/app-1.js", &[]).await;
    assert!(!headers.contains_key("content-encoding"));
    assert_eq!(body, *JS);
}

#[tokio::test]
async fn files_gzip_cannot_shrink_are_sent_as_they_are() {
    let app = app::<Embedded>();
    for (path, data) in [
        ("/assets/font.woff2", FONT),
        ("/data.bin", *NOISE),
        ("/robots.txt", TINY),
    ] {
        let (headers, body) = get(&app, path, BROWSER).await;
        assert!(!headers.contains_key("content-encoding"), "{path}");
        assert_eq!(body.as_ptr(), data.as_ptr(), "{path}");
    }
}

#[tokio::test]
async fn unchanged_files_are_304() {
    let app = app::<Embedded>();
    let (_, headers, _) = send(&app, "GET", "/", &[]).await;
    assert_eq!(headers["cache-control"], "no-cache");
    let etag = headers["etag"].to_str().unwrap().to_owned();
    let strong = etag.trim_start_matches("W/").to_owned();
    let list = format!("\"other\", {etag}");

    for tag in [etag.as_str(), &strong, &list, "*"] {
        for (method, path) in [("GET", "/"), ("HEAD", "/"), ("GET", "/client/route")] {
            let request = [("if-none-match", tag), ("accept-encoding", BROWSER)];
            let (status, headers, body) = send(&app, method, path, &request).await;
            assert_eq!(status, 304, "{method} {path} {tag}");
            assert!(body.is_empty());
            assert_eq!(headers["etag"], etag);
            assert_eq!(headers["cache-control"], "no-cache");
            assert_eq!(headers["vary"], "accept-encoding");
            assert!(!headers.contains_key("content-encoding"));
        }
    }
    let changed = [("if-none-match", "W/\"other\"")];
    let (status, _, body) = send(&app, "GET", "/", &changed).await;
    assert_eq!((status.as_u16(), &body[..]), (200, INDEX));
}

#[tokio::test]
async fn head_has_the_headers_of_get() {
    let app = app::<Embedded>();
    for accept in ["identity", BROWSER] {
        let (mut get, _) = get(&app, "/assets/app-1.js", accept).await;
        let request = [("accept-encoding", accept)];
        let (status, mut head, body) = send(&app, "HEAD", "/assets/app-1.js", &request).await;
        assert_eq!(status, 200);
        assert!(body.is_empty());
        get.remove("x-request-id");
        head.remove("x-request-id");
        assert_eq!(head, get);
    }
}

#[tokio::test]
async fn client_routes_get_index_and_missing_files_are_404() {
    let app = app::<Embedded>();
    for path in ["/", "/index.html", "/some/client/route"] {
        let (headers, body) = get(&app, path, "identity").await;
        assert_eq!(headers["content-type"], "text/html; charset=utf-8");
        assert_eq!(body, INDEX);
    }
    for path in ["/missing.js", "/assets/old-1.js", "/rpc/x/y"] {
        assert_eq!(send(&app, "GET", path, &[]).await.0, 404, "{path}");
    }
}

/// Debug builds read the frontend from disk, where a rebuild can change it.
#[tokio::test]
async fn files_read_from_disk_are_compressed_per_request() {
    let app = app::<OnDisk>();
    let (headers, body) = get(&app, "/assets/app-1.js", BROWSER).await;
    assert_eq!(headers["content-encoding"], "gzip");
    assert_eq!(headers.get_all("vary").iter().count(), 1);
    assert_eq!(gunzip(&body), *JS);
}
