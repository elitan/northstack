//! The HTTP accept loop. The same as `axum::serve` until shutdown, which here
//! ends within a deadline: `axum::serve` waits for every connection, so one
//! client that stopped reading (or sending) would keep the process alive.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use axum::Router;
use axum::http::Request;
use axum::serve::Listener;
use hyper_util::rt::{TokioExecutor, TokioIo};
use hyper_util::server::conn::auto::Builder;
use hyper_util::service::TowerToHyperService;
use tokio::net::{TcpListener, TcpStream};
use tokio::task::JoinSet;
use tokio_util::sync::CancellationToken;
use tower::ServiceExt;

/// Serve `router` until `shutdown` is cancelled, then give requests in flight
/// up to `drain` to finish. Whatever is left is cut off: its handler is
/// dropped, which rolls back its transaction and frees its database connection.
pub(crate) async fn serve(
    mut listener: TcpListener,
    router: Router,
    shutdown: CancellationToken,
    drain: Duration,
) {
    // Prepare the routes once, not for every connection.
    let router = router.with_state(());
    let mut connections = JoinSet::new();
    loop {
        tokio::select! {
            (io, _) = Listener::accept(&mut listener) => {
                connections.spawn(connection(io, router.clone(), shutdown.clone()));
            }
            // Forget finished connections.
            Some(_) = connections.join_next() => {}
            _ = shutdown.cancelled() => break,
        }
    }
    drop(listener);

    let drained = async { while connections.join_next().await.is_some() {} };
    if tokio::time::timeout(drain, drained).await.is_err() {
        tracing::warn!(
            connections = connections.len(),
            "closing connections that did not finish before the shutdown deadline"
        );
    }
    // Dropping the set aborts what is left.
}

async fn connection(io: TcpStream, router: Router, shutdown: CancellationToken) {
    let requested = Arc::new(AtomicBool::new(false));
    let service = router.map_request({
        let requested = requested.clone();
        move |req: Request<_>| {
            requested.store(true, Ordering::Relaxed);
            req
        }
    });
    let builder = Builder::new(TokioExecutor::new());
    let conn =
        builder.serve_connection_with_upgrades(TokioIo::new(io), TowerToHyperService::new(service));
    let mut conn = std::pin::pin!(conn);
    tokio::select! {
        // The connection first, so a request that has arrived counts.
        biased;
        _ = conn.as_mut() => return,
        _ = shutdown.cancelled() => {}
    }
    // Without a request (nothing sent, or only half the headers) there is
    // nothing to finish. Otherwise close now if idle, or after the response.
    if requested.load(Ordering::Relaxed) {
        conn.as_mut().graceful_shutdown();
        let _ = conn.await;
    }
}
