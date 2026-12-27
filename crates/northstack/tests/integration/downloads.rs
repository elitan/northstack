//! `GET /files/{id}` over real sockets: streaming, ranges, validators, gzip and
//! broken connections, from local disk and from an S3 stand-in.

use std::collections::HashMap;
use std::path::PathBuf;
use std::pin::Pin;
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::extract::{Path, State};
use axum::http::{HeaderMap, Method, StatusCode};
use axum::response::{IntoResponse, Response};
use northstack::testing::{TestDb, db};
use northstack::{App, Files, PutFileOptions, S3Config, Storage};
use sqlx::migrate::Migrator;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;
use tokio::sync::mpsc;

static NONE: Migrator = Migrator::DEFAULT;
/// As in production. Tests that need it to pass move the clock instead.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// Fails a test that hangs; how long things take never decides a result.
const HANGS: Duration = Duration::from_secs(120);

pub type Chunk = Result<Bytes, std::io::Error>;
/// Announced length and the chunks to send.
type Script = (usize, mpsc::Receiver<Chunk>);

pub struct ChannelStream(pub mpsc::Receiver<Chunk>);

impl futures_core::Stream for ChannelStream {
    type Item = Chunk;
    fn poll_next(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<Option<Chunk>> {
        self.0.poll_recv(cx)
    }
}

/// An S3 stand-in. With `scripted`, the next read announces that many bytes and
/// then sends what the test feeds it.
#[derive(Clone, Default)]
struct FakeS3 {
    objects: Arc<Mutex<HashMap<String, Bytes>>>,
    scripted: Arc<Mutex<Option<Script>>>,
    /// `METHOD range` of every read.
    reads: Arc<Mutex<Vec<String>>>,
}

async fn s3_object(
    State(s3): State<FakeS3>,
    method: Method,
    Path(key): Path<String>,
    headers: HeaderMap,
    body: Bytes,
) -> Response {
    if method == Method::PUT {
        s3.objects.lock().unwrap().insert(key, body);
        return StatusCode::OK.into_response();
    }
    let range = headers.get("range").map(|v| v.to_str().unwrap().to_owned());
    s3.reads.lock().unwrap().push(format!(
        "{method} {}",
        range.as_deref().unwrap_or("everything")
    ));
    if method == Method::GET {
        assert_eq!(headers["accept-encoding"], "identity");
    }
    let Some(bytes) = s3.objects.lock().unwrap().get(&key).cloned() else {
        return StatusCode::NOT_FOUND.into_response();
    };
    if let Some((len, rx)) = s3.scripted.lock().unwrap().take() {
        let body = Body::from_stream(ChannelStream(rx));
        return ([("content-length", len.to_string())], body).into_response();
    }
    let total = bytes.len();
    let Some(range) = range else {
        return bytes.into_response();
    };
    let (first, last) = range
        .strip_prefix("bytes=")
        .unwrap()
        .split_once('-')
        .unwrap();
    let (start, end) = match (first.parse::<usize>(), last.parse::<usize>()) {
        (Ok(a), Ok(b)) => (a, (b + 1).min(total)),
        (Ok(a), Err(_)) => (a, total),
        (Err(_), Ok(n)) => (total.saturating_sub(n), total),
        _ => panic!("bad range {range}"),
    };
    if start >= end {
        return StatusCode::RANGE_NOT_SATISFIABLE.into_response();
    }
    let content_range = format!("bytes {start}-{}/{total}", end - 1);
    (
        StatusCode::PARTIAL_CONTENT,
        [("content-range", content_range)],
        bytes.slice(start..end),
    )
        .into_response()
}

pub async fn serve(router: axum::Router) -> String {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("http://{}", listener.local_addr().unwrap());
    tokio::spawn(async move { axum::serve(listener, router).await });
    url
}

pub fn s3_at(endpoint: String) -> Storage {
    Storage::s3(S3Config {
        endpoint,
        bucket: "bucket".into(),
        region: "auto".into(),
        access_key_id: "id".into(),
        secret_access_key: "secret".into(),
        prefix: String::new(),
    })
}

struct Server {
    url: String,
    db: TestDb,
    storage: Storage,
    s3: FakeS3,
    dir: PathBuf,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Server {
    async fn new(on_s3: bool) -> Self {
        let db = db(&NONE).await;
        let s3 = FakeS3::default();
        let dir = std::env::temp_dir().join(format!(
            "northstack-downloads-{}",
            northstack::uuid::Uuid::new_v4()
        ));
        let storage = if on_s3 {
            let router = axum::Router::new()
                .route("/bucket/{*key}", axum::routing::any(s3_object))
                .layer(axum::extract::DefaultBodyLimit::disable())
                .with_state(s3.clone());
            s3_at(serve(router).await)
        } else {
            Storage::local(&dir)
        };
        let app = App::<()>::new().files(Files::new(storage.clone()));
        let url = serve(app.router((), db.pool(), REQUEST_TIMEOUT)).await;
        Self {
            url,
            db,
            storage,
            s3,
            dir,
        }
    }

    /// Store a file; returns its URL and ID.
    async fn put(&self, bytes: &[u8], content_type: &str) -> (String, String) {
        let opts = PutFileOptions::default();
        let rec = northstack::files::put(&self.db, &self.storage, bytes, "f", content_type, opts)
            .await
            .unwrap();
        (format!("{}/files/{}", self.url, rec.id), rec.id.to_string())
    }

    /// Store a file that S3 will send as the test feeds the returned channel.
    async fn put_scripted(&self, size: usize, content_type: &str) -> (String, mpsc::Sender<Chunk>) {
        let (url, _) = self.put(b"a", content_type).await;
        let (tx, rx) = mpsc::channel(1);
        *self.s3.scripted.lock().unwrap() = Some((size, rx));
        (url, tx)
    }
}

async fn get(url: &str, headers: &[(&str, &str)]) -> (StatusCode, HeaderMap, Bytes) {
    request(Method::GET, url, headers).await
}

async fn request(
    method: Method,
    url: &str,
    headers: &[(&str, &str)],
) -> (StatusCode, HeaderMap, Bytes) {
    let mut req = reqwest::Client::new().request(method, url);
    for (k, v) in headers {
        req = req.header(*k, *v);
    }
    let res = req.send().await.unwrap();
    let (status, headers) = (res.status(), res.headers().clone());
    (status, headers, res.bytes().await.unwrap())
}

fn pattern(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i * 31 % 251) as u8).collect()
}

fn chunk(len: usize) -> Chunk {
    Ok(Bytes::from(vec![b'a'; len]))
}

#[tokio::test]
async fn whole_files_and_ranges() {
    for on_s3 in [false, true] {
        let server = Server::new(on_s3).await;
        // Around the size up to which local files are read in one go, and several reads long.
        for len in [1, 1_048_575, 1_048_576, 1_048_577, 3_000_000] {
            let data = pattern(len);
            let (url, _) = server.put(&data, "video/mp4").await;
            let (status, headers, body) = get(&url, &[]).await;
            assert_eq!(status, StatusCode::OK);
            assert_eq!(headers["content-length"], len.to_string());
            assert_eq!(headers["accept-ranges"], "bytes");
            assert_eq!(headers["content-type"], "video/mp4");
            assert_eq!(headers["x-content-type-options"], "nosniff");
            assert_eq!(
                headers["cache-control"],
                "private, max-age=31536000, immutable"
            );
            assert!(body == data, "{len} bytes, s3: {on_s3}");
        }

        let data = pattern(3_000_000);
        let (url, _) = server.put(&data, "video/mp4").await;
        for (range, want) in [
            ("bytes=0-1", 0..2),
            ("bytes=2999999-", 2_999_999..3_000_000),
            ("bytes=100-2700000", 100..2_700_001),
            ("bytes=500000-99999999", 500_000..3_000_000),
            ("bytes=-10", 2_999_990..3_000_000),
            ("bytes=-99999999", 0..3_000_000),
        ] {
            let (status, headers, body) = get(&url, &[("range", range)]).await;
            assert_eq!(status, StatusCode::PARTIAL_CONTENT, "{range}");
            assert_eq!(
                headers["content-range"],
                format!("bytes {}-{}/3000000", want.start, want.end - 1)
            );
            assert_eq!(headers["content-length"], want.len().to_string());
            assert!(body == data[want], "{range}, s3: {on_s3}");
        }
        for range in ["bytes=3000000-", "bytes=-0"] {
            let (status, headers, body) = get(&url, &[("range", range)]).await;
            assert_eq!(status, StatusCode::RANGE_NOT_SATISFIABLE, "{range}");
            assert_eq!(headers["content-range"], "bytes */3000000");
            // An error must not be cached like the file.
            assert!(!headers.contains_key("cache-control"));
            assert!(body.is_empty());
        }
        // Ranges a server may ignore.
        for range in ["bytes=0-1,5-6", "bytes=5-1", "items=0-1"] {
            let (status, _, body) = get(&url, &[("range", range)]).await;
            assert_eq!(status, StatusCode::OK, "{range}");
            assert_eq!(body.len(), 3_000_000);
        }
    }
}

#[tokio::test]
async fn etags_and_head_do_not_read_the_file() {
    let server = Server::new(true).await;
    let data = pattern(300_000);
    let (url, id) = server.put(&data, "application/pdf").await;
    let etag = format!("\"{id}\"");
    let (_, headers, _) = get(&url, &[]).await;
    assert_eq!(headers["etag"], etag);
    server.s3.reads.lock().unwrap().clear();

    let weak = format!("\"x\", W/{etag}");
    for tag in [etag.as_str(), weak.as_str(), "*"] {
        let (status, headers, body) = get(&url, &[("if-none-match", tag)]).await;
        assert_eq!(status, StatusCode::NOT_MODIFIED, "{tag}");
        assert_eq!(headers["etag"], etag);
        assert!(
            headers["cache-control"]
                .to_str()
                .unwrap()
                .contains("immutable")
        );
        assert!(body.is_empty());
    }
    assert!(server.s3.reads.lock().unwrap().is_empty());

    let (status, headers, body) = request(Method::HEAD, &url, &[]).await;
    assert_eq!(status, StatusCode::OK);
    assert_eq!(headers["content-length"], "300000");
    assert_eq!(headers["etag"], etag);
    assert!(body.is_empty());
    assert_eq!(*server.s3.reads.lock().unwrap(), ["HEAD everything"]);

    // Another ETag: the client has something else, so it gets the file.
    let (status, _, body) = get(&url, &[("if-none-match", "\"other\"")]).await;
    assert_eq!((status, body.len()), (StatusCode::OK, 300_000));

    // If-Range: a part only if the client's other parts are of this file.
    let range = ("range", "bytes=0-9");
    let (status, _, body) = get(&url, &[range, ("if-range", &etag)]).await;
    assert_eq!((status, body.len()), (StatusCode::PARTIAL_CONTENT, 10));
    for other in ["\"other\"", "Sat, 26 Dec 2026 10:00:00 GMT"] {
        let (status, _, body) = get(&url, &[range, ("if-range", other)]).await;
        assert_eq!((status, body.len()), (StatusCode::OK, 300_000));
    }

    // The metadata row exists but the stored object is gone.
    server.s3.objects.lock().unwrap().clear();
    for method in [Method::GET, Method::HEAD] {
        let (status, _, _) = request(method, &url, &[]).await;
        assert_eq!(status, StatusCode::NOT_FOUND);
    }
}

#[tokio::test]
async fn only_text_is_gzipped() {
    let server = Server::new(false).await;
    let gzip = ("accept-encoding", "gzip");
    let text = b"hello world ".repeat(10_000);

    for ct in ["application/pdf", "application/zip", "video/mp4"] {
        let (url, _) = server.put(&text, ct).await;
        let (_, headers, body) = get(&url, &[gzip]).await;
        assert!(!headers.contains_key("content-encoding"), "{ct}");
        assert_eq!(headers["content-length"], text.len().to_string());
        assert!(body == text);
    }

    let (url, id) = server.put(&text, "text/csv").await;
    let weak = format!("W/\"{id}\"");
    let (_, headers, body) = get(&url, &[gzip]).await;
    assert_eq!(headers["content-encoding"], "gzip");
    assert_eq!(headers["etag"], weak);
    assert!(body.len() < text.len() / 10);
    // A client holding part of the gzipped bytes must not get plain bytes to append.
    for tag in [weak.clone(), format!("\"{id}\"")] {
        let (status, _, _) = get(&url, &[("range", "bytes=0-9"), ("if-range", &tag)]).await;
        assert_eq!(status, StatusCode::OK);
    }
    let (status, headers, body) = get(&url, &[gzip, ("range", "bytes=6-10")]).await;
    assert_eq!(status, StatusCode::PARTIAL_CONTENT);
    assert!(!headers.contains_key("content-encoding"));
    assert_eq!(&body[..], b"world");
    let (status, headers, _) = get(&url, &[("if-none-match", &weak)]).await;
    assert_eq!(status, StatusCode::NOT_MODIFIED);
    assert_eq!(headers["vary"], "accept-encoding");
}

/// The client gets data while S3 is still sending, and a download may take
/// longer than the request timeout (30 s) and than other S3 requests (60 s).
#[tokio::test]
async fn streams_from_s3_for_as_long_as_it_takes() {
    let server = Server::new(true).await;
    let (url, s3) = server.put_scripted(30_000, "video/mp4").await;
    s3.send(chunk(10_000)).await.unwrap();
    // Without streaming this never returns: S3 has sent only a third.
    let mut res = tokio::time::timeout(HANGS, reqwest::get(&url))
        .await
        .expect("response starts before S3 is done")
        .unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let mut got = 0;
    for sent in [10_000, 20_000, 30_000] {
        while got < sent {
            got += res.chunk().await.unwrap().expect("more data").len();
        }
        if sent < 30_000 {
            tokio::time::pause();
            tokio::time::advance(Duration::from_secs(45)).await;
            tokio::time::resume();
            s3.send(chunk(10_000)).await.unwrap();
        }
    }
    assert!(res.chunk().await.unwrap().is_none());
    assert_eq!(got, 30_000);
}

/// Gzipped responses have no Content-Length, so there only the missing end of
/// the body can tell the client.
#[tokio::test]
async fn a_dropped_s3_connection_fails_the_download() {
    let server = Server::new(true).await;
    for ct in ["video/mp4", "text/plain"] {
        let (url, s3) = server.put_scripted(30_000, ct).await;
        s3.send(chunk(10_000)).await.unwrap();
        let req = reqwest::Client::new()
            .get(&url)
            .header("accept-encoding", "gzip");
        let res = req.send().await.unwrap();
        assert_eq!(res.status(), StatusCode::OK);
        assert_eq!(
            res.headers().contains_key("content-encoding"),
            ct == "text/plain"
        );
        s3.send(Err(std::io::Error::other("dropped")))
            .await
            .unwrap();
        assert!(res.bytes().await.is_err(), "{ct}");
    }
}

#[tokio::test]
async fn a_client_that_leaves_stops_the_s3_read() {
    let server = Server::new(true).await;
    let (url, s3) = server.put_scripted(500_000_000, "video/mp4").await;
    s3.send(chunk(10_000)).await.unwrap();
    let mut res = reqwest::get(&url).await.unwrap();
    res.chunk().await.unwrap().unwrap();
    drop(res);
    // The server notices even though S3 has nothing new to send.
    tokio::time::timeout(HANGS, s3.closed())
        .await
        .expect("the S3 connection is closed");
}

/// Such a response just ends when the connection closes, so only the size in
/// the database tells a cut one from a whole one.
#[tokio::test]
async fn a_dropped_s3_connection_fails_the_download_without_a_content_length() {
    let server = Server::new(false).await;
    let (url, id) = server.put(b"0123456789", "video/mp4").await;
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let storage = s3_at(format!("http://{}", listener.local_addr().unwrap()));
    let app = App::<()>::new().files(Files::new(storage));
    let s3_url = serve(app.router((), server.db.pool(), REQUEST_TIMEOUT)).await;
    let url = url.replace(&server.url, &s3_url);
    assert!(url.ends_with(&id));

    for (sent, complete) in [("0123456789", true), ("012", false)] {
        let s3 = async {
            let (mut conn, _) = listener.accept().await.unwrap();
            let mut request = Vec::new();
            while !request.ends_with(b"\r\n\r\n") {
                assert!(conn.read_buf(&mut request).await.unwrap() > 0);
            }
            let res = format!("HTTP/1.1 200 OK\r\nconnection: close\r\n\r\n{sent}");
            conn.write_all(res.as_bytes()).await.unwrap();
        };
        // The response may fail before its headers are out, or in the body.
        let download = async { reqwest::get(&url).await?.bytes().await };
        let (_, body) = tokio::join!(s3, download);
        assert_eq!(body.is_ok(), complete, "S3 sent {sent}: {body:?}");
    }
}

/// Over HTTP/2 all downloads would share one connection and its receive window,
/// so a few stalled clients would block every other request to S3.
#[tokio::test]
async fn s3_is_not_offered_http2() {
    let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
    let storage = s3_at(format!("https://{}", listener.local_addr().unwrap()));
    let hello = async {
        let (mut conn, _) = listener.accept().await.unwrap();
        // A TLS record: type, version, length, and then the ClientHello.
        let mut head = [0; 5];
        conn.read_exact(&mut head).await.unwrap();
        let mut hello = vec![0; u16::from_be_bytes([head[3], head[4]]).into()];
        conn.read_exact(&mut hello).await.unwrap();
        hello
    };
    let (hello, res) = tokio::join!(hello, storage.exists("a"));
    assert!(res.is_err());
    // The list of protocols: 9 bytes, with one name of 8.
    let only_http1 = b"\x00\x09\x08http/1.1";
    assert!(hello.windows(only_http1.len()).any(|w| w == only_http1));
}
