//! Compression of RPC responses and streamed bodies.

use std::io::Read;
use std::pin::Pin;
use std::task::{Context, Poll};
use std::time::Duration;

use axum::body::{Body, Bytes};
use axum::http::{Request, header};
use axum::response::Response;
use flate2::read::GzDecoder;
use futures_core::Stream;
use northstack::testing::{TestDb, db};
use northstack::{App, Ctx, Rpc, RpcResult};
use sqlx::migrate::Migrator;
use tower::ServiceExt;

static NONE: Migrator = Migrator::DEFAULT;

const STREAMED: &str = "one chunk of a stream, long enough to be worth compressing";

/// Repetitive but not trivial, `n` characters long.
async fn text(_ctx: Ctx<()>, n: usize) -> RpcResult<String> {
    let mut out = String::new();
    for i in 0.. {
        if out.len() >= n {
            break;
        }
        out.push_str(&format!("line {} of the text, ", i * 7919 % 10_007));
    }
    out.truncate(n);
    Ok(out)
}

/// One chunk, then nothing: the stream never ends.
struct OneChunk(Option<Bytes>);

impl Stream for OneChunk {
    type Item = Result<Bytes, std::io::Error>;
    fn poll_next(mut self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<Option<Self::Item>> {
        self.0
            .take()
            .map_or(Poll::Pending, |c| Poll::Ready(Some(Ok(c))))
    }
}

async fn router() -> (TestDb, axum::Router) {
    let db = db(&NONE).await;
    let router = App::new()
        .rpc(Rpc::new().query("text.get", text))
        .routes(axum::Router::new().route(
            "/stream",
            axum::routing::get(|| async {
                Body::from_stream(OneChunk(Some(Bytes::from(STREAMED))))
            }),
        ))
        .router((), db.pool(), Duration::from_secs(30));
    (db, router)
}

async fn get_text(router: &axum::Router, n: usize, accept: Option<&str>) -> Response {
    let mut req = Request::post("/rpc/text.get");
    if let Some(accept) = accept {
        req = req.header(header::ACCEPT_ENCODING, accept);
    }
    let req = req.body(Body::from(n.to_string())).unwrap();
    router.clone().oneshot(req).await.unwrap()
}

fn header<'a>(res: &'a Response, name: &str) -> Option<&'a str> {
    res.headers().get(name).map(|v| v.to_str().unwrap())
}

async fn bytes(res: Response) -> Bytes {
    axum::body::to_bytes(res.into_body(), usize::MAX)
        .await
        .unwrap()
}

#[tokio::test]
async fn rpc_responses_are_gzipped_for_clients_that_accept_it() {
    let (_db, router) = router().await;
    // Compressed by the router's layer, and on a blocking thread.
    for n in [1_000, 500_000] {
        let plain = get_text(&router, n, None).await;
        assert_eq!(header(&plain, "content-encoding"), None);
        let plain = bytes(plain).await;
        assert_eq!(plain.len(), n + 2);

        let res = get_text(&router, n, Some("gzip, deflate, br, zstd")).await;
        assert_eq!(header(&res, "content-type"), Some("application/json"));
        assert_eq!(header(&res, "content-encoding"), Some("gzip"));
        assert_eq!(header(&res, "vary"), Some("accept-encoding"));
        let body = bytes(res).await;
        assert!(body.len() < n / 2, "{} of {n}", body.len());
        let mut decoded = Vec::new();
        GzDecoder::new(&body[..]).read_to_end(&mut decoded).unwrap();
        assert!(decoded == plain, "{n} bytes differ after gzip");
    }
}

/// One runtime thread, and one blocking thread that is busy until another task
/// has run. So a response that is compressed on the blocking thread can only
/// finish after that task, and one compressed on the runtime thread finishes
/// before it.
#[test]
fn compressing_a_big_response_does_not_block_the_runtime() {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .max_blocking_threads(1)
        .build()
        .unwrap();
    runtime.block_on(async {
        let (_db, router) = router().await;
        let (ran, wait_for_other) = std::sync::mpsc::channel();
        let busy = tokio::task::spawn_blocking(move || wait_for_other.recv());
        let other = tokio::spawn(async move { ran.send(()) });
        let res = get_text(&router, 500_000, Some("gzip")).await;
        assert_eq!(header(&res, "content-encoding"), Some("gzip"));
        bytes(res).await;
        assert!(other.is_finished(), "compressing blocked the runtime");
        busy.await.unwrap().unwrap();
    });
}

#[tokio::test]
async fn streamed_bodies_are_compressed_as_they_arrive() {
    let (_db, router) = router().await;
    let req = Request::get("/stream")
        .header(header::ACCEPT_ENCODING, "gzip")
        .body(Body::empty())
        .unwrap();
    let res = router.oneshot(req).await.unwrap();
    assert_eq!(header(&res, "content-encoding"), Some("gzip"));
    // The stream never ends, so its data only arrives if nothing waits for the
    // end. (The time limit is only there to fail instead of hanging.)
    let mut stream = res.into_body().into_data_stream();
    let mut received = Vec::new();
    let mut decoded = Vec::new();
    while decoded != STREAMED.as_bytes() {
        let next = std::future::poll_fn(|cx| Pin::new(&mut stream).poll_next(cx));
        let chunk = tokio::time::timeout(Duration::from_secs(60), next)
            .await
            .expect("the data was held back until the end of the stream");
        received.extend_from_slice(&chunk.unwrap().unwrap());
        // Fails at the end of what has arrived, after decoding all of it.
        decoded.clear();
        let _ = GzDecoder::new(&received[..]).read_to_end(&mut decoded);
    }
}
