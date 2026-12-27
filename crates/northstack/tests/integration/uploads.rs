//! `POST /files`: how long an upload may take, and what is checked before it.

use std::path::PathBuf;
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Request, StatusCode};
use axum::response::Response;
use northstack::testing::{TestDb, db};
use northstack::{App, Auth, Files, Storage};
use sqlx::migrate::Migrator;
use tokio::sync::mpsc;
use tokio::task::JoinHandle;
use tokio::time::Instant;
use tower::ServiceExt;

use crate::downloads::{ChannelStream, Chunk};

static NONE: Migrator = Migrator::DEFAULT;
/// As in production. Uploads don't have it.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(30);
/// 20 s at the slowest speed allowed, and 30 s to spare.
const SIZE: usize = 1_000_000;

struct Server {
    router: axum::Router,
    dir: PathBuf,
    _db: TestDb,
}

impl Drop for Server {
    fn drop(&mut self) {
        let _ = std::fs::remove_dir_all(&self.dir);
    }
}

impl Server {
    async fn new(auth: bool) -> Self {
        let db = db(&NONE).await;
        let name = format!("northstack-uploads-{}", northstack::uuid::Uuid::new_v4());
        let dir = std::env::temp_dir().join(name);
        let mut app = App::<()>::new().files(Files::new(Storage::local(&dir)).max_bytes(SIZE));
        if auth {
            app = app.auth(Auth::new());
        }
        Self {
            router: app.router((), db.pool(), REQUEST_TIMEOUT),
            dir,
            _db: db,
        }
    }

    /// Start an upload whose data the test sends.
    fn upload(&self, headers: &[(&str, &str)]) -> (mpsc::Sender<Chunk>, JoinHandle<Response>) {
        let (data, body) = mpsc::channel(1);
        let mut req = Request::post("/files");
        for (name, value) in headers {
            req = req.header(*name, *value);
        }
        let req = req.body(Body::from_stream(ChannelStream(body))).unwrap();
        let router = self.router.clone();
        let answer = tokio::spawn(async move { router.oneshot(req).await.unwrap() });
        (data, answer)
    }
}

/// Send a part, and wait until the server has read it.
async fn send(data: &mpsc::Sender<Chunk>, len: usize) -> bool {
    data.send(Ok(Bytes::from(vec![7; len]))).await.is_ok() && data.reserve().await.is_ok()
}

async fn pass(secs: u64) {
    tokio::time::pause();
    tokio::time::advance(Duration::from_secs(secs)).await;
    tokio::time::resume();
}

async fn text(res: Response) -> String {
    let body = axum::body::to_bytes(res.into_body(), usize::MAX).await;
    String::from_utf8(body.unwrap().to_vec()).unwrap()
}

#[tokio::test]
async fn a_slow_upload_outlives_the_request_timeout() {
    let server = Server::new(false).await;
    let size = SIZE.to_string();
    let (data, answer) = server.upload(&[("content-length", &size)]);
    for _ in 0..4 {
        assert!(send(&data, SIZE / 4).await);
        pass(11).await;
    }
    drop(data);
    let res = answer.await.unwrap();
    assert_eq!(res.status(), StatusCode::OK);
    let sent = format!("\"sizeBytes\":{SIZE}");
    assert!(text(res).await.contains(&sent));
}

#[tokio::test]
async fn an_upload_that_goes_silent_ends() {
    let server = Server::new(false).await;
    let size = SIZE.to_string();
    let (data, answer) = server.upload(&[("content-length", &size)]);
    assert!(send(&data, SIZE / 4).await);
    pass(31).await;
    let res = answer.await.unwrap();
    assert_eq!(res.status(), StatusCode::REQUEST_TIMEOUT);
    assert!(text(res).await.contains("no data arrived for 30 seconds"));
    assert!(!send(&data, 1).await);
}

/// A client that sends a byte now and then can't keep what it sent in memory
/// for longer than its size allows.
#[tokio::test]
async fn an_upload_that_trickles_ends() {
    let server = Server::new(false).await;
    let size = SIZE.to_string();
    // Without a Content-Length, the largest allowed size counts.
    for (headers, limit) in [
        (vec![("content-length", size.as_str())], 50),
        (vec![], 50),
        (vec![("content-length", "50000")], 31),
    ] {
        let start = Instant::now();
        let (data, answer) = server.upload(&headers);
        let mut sent = 0;
        while send(&data, 1).await {
            sent += 1;
            pass(10).await;
        }
        let res = answer.await.unwrap();
        assert_eq!(res.status(), StatusCode::REQUEST_TIMEOUT);
        assert!(text(res).await.contains("too slow"));
        assert!(start.elapsed() >= Duration::from_secs(limit), "{limit} s");
        // One more byte may get in just as the limit is reached.
        assert!(
            sent * 10 < limit + 20,
            "went on for {sent} bytes, {limit} s"
        );
    }
}

/// The body never arrives here, so an answer means that it wasn't waited for.
#[tokio::test]
async fn login_and_origin_are_checked_before_the_upload_is_read() {
    let server = Server::new(true).await;
    let foreign = [("host", "app.example"), ("origin", "https://evil.example")];
    for (headers, status) in [
        (&foreign[..1], StatusCode::UNAUTHORIZED),
        (&foreign[..], StatusCode::FORBIDDEN),
    ] {
        let (data, answer) = server.upload(headers);
        // Stays in the channel: nobody reads the body.
        data.try_send(Ok(Bytes::from_static(b"x"))).unwrap();
        assert_eq!(answer.await.unwrap().status(), status);
    }
}
