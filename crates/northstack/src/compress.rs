//! Gzip for big RPC responses, off the runtime threads.
//!
//! The router's `CompressionLayer` compresses while hyper polls the body. An
//! in-memory body never waits for anything, so all of it is compressed in one
//! poll, and a big list holds a runtime thread (and every request waiting for
//! it) for that long. RPC responses are complete before they are sent, so big
//! ones are compressed here first, on a blocking thread. The layer skips
//! responses that already have a `Content-Encoding`, and does the small ones.

use std::io::Write;
use std::sync::{Arc, LazyLock};

use axum::body::Bytes;
use axum::http::header::{ACCEPT_ENCODING, HeaderMap};
use tokio::sync::Semaphore;

/// Gzip takes about 0.6 ms for this much JSON.
const BIG: usize = 32 * 1024;

/// Leaves a core for the runtime threads. Not `cpu::spawn`: there, responses
/// would queue behind the app's long-running work.
static PERMITS: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    Arc::new(Semaphore::new(cores.saturating_sub(1).max(1)))
});

/// Whether the client asks for gzip, and doesn't prefer no encoding.
pub(crate) fn accepts_gzip(headers: &HeaderMap) -> bool {
    let (mut gzip, mut identity) = (0.0, 0.0);
    for item in headers
        .get_all(ACCEPT_ENCODING)
        .iter()
        .filter_map(|v| v.to_str().ok())
        .flat_map(|v| v.split(','))
    {
        let (name, params) = item.split_once(';').unwrap_or((item, "q=1"));
        let q = match params.trim().split_once('=') {
            Some(("q" | "Q", q)) => q.parse::<f32>().unwrap_or(0.0),
            _ => 0.0,
        };
        match name.trim().to_ascii_lowercase().as_str() {
            "gzip" | "x-gzip" => gzip = q,
            "identity" => identity = q,
            _ => {}
        }
    }
    gzip > 0.0 && gzip >= identity
}

/// Gzip `body` if it is big. Returns it with whether it is gzipped now.
pub(crate) async fn gzip_big(body: Vec<u8>) -> (Bytes, bool) {
    let body = Bytes::from(body);
    if body.len() < BIG {
        return (body, false);
    }
    match offload(body.clone()).await {
        Ok(gzipped) => (gzipped.into(), true),
        Err(e) => {
            tracing::warn!(error = %e, "compressing a response on a blocking thread failed");
            (body, false)
        }
    }
}

async fn offload(body: Bytes) -> anyhow::Result<Vec<u8>> {
    let permit = PERMITS.clone().acquire_owned().await?;
    let task = tokio::task::spawn_blocking(move || {
        // Held until the work is done, also when the client disconnects.
        let _permit = permit;
        // Level 6, like the layer. Level 1 is faster, but up to 60% bigger:
        // seconds more on a slow network.
        let out = Vec::with_capacity(body.len() / 2);
        let mut gzip = flate2::write::GzEncoder::new(out, flate2::Compression::new(6));
        gzip.write_all(&body)?;
        gzip.finish()
    });
    Ok(task.await??)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn accept_encoding() {
        for (accept, expected) in [
            (None, false),
            (Some("gzip, deflate, br, zstd"), true),
            (Some("br, x-gzip"), true),
            (Some("GZIP;Q=0.5"), true),
            (Some("gzip; q=0.5, identity;q=0.1"), true),
            (Some("identity, gzip;q=0.5"), false),
            (Some("gzip;q=0"), false),
            (Some("gzip;q=nope"), false),
            (Some("br"), false),
            (Some(""), false),
        ] {
            let mut headers = HeaderMap::new();
            if let Some(accept) = accept {
                headers.insert(ACCEPT_ENCODING, accept.parse().unwrap());
            }
            assert_eq!(accepts_gzip(&headers), expected, "{accept:?}");
        }
    }
}
