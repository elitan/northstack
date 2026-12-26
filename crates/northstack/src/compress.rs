//! One-shot compression of RPC responses.
//!
//! The router's `CompressionLayer` compresses while hyper polls the body. An
//! in-memory body never waits for anything, so all of it is compressed in one
//! poll, and a big list holds a runtime thread (and every request waiting for
//! it) for that long. RPC responses are complete before they are sent, so they
//! are compressed here instead: big ones on a blocking thread. The layer skips
//! responses that already have a `Content-Encoding`.

use std::io::Write;
use std::sync::{Arc, LazyLock};

use axum::body::Bytes;
use axum::http::header::{ACCEPT_ENCODING, HeaderMap};
use tokio::sync::Semaphore;

/// Smaller responses are sent as they are: they fit in one packet either way.
pub(crate) const MIN_SIZE: usize = 256;

/// From this size, compressing takes long enough (0.2 ms with zstd, 0.6 ms with
/// gzip) to be worth moving off the runtime threads.
const OFFLOAD_SIZE: usize = 32 * 1024;

/// Leaves a core for the runtime threads. Not `cpu::spawn`: there, responses
/// would queue behind the app's long-running work.
static OFFLOADED: LazyLock<Arc<Semaphore>> = LazyLock::new(|| {
    let cores = std::thread::available_parallelism().map_or(1, |n| n.get());
    Arc::new(Semaphore::new(cores.saturating_sub(1).max(1)))
});

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) enum Encoding {
    // From least to most preferred.
    Identity,
    Gzip,
    Zstd,
}

impl Encoding {
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Encoding::Identity => "identity",
            Encoding::Gzip => "gzip",
            Encoding::Zstd => "zstd",
        }
    }

    /// The best encoding the client names in `Accept-Encoding`.
    pub(crate) fn negotiate(headers: &HeaderMap) -> Self {
        headers
            .get_all(ACCEPT_ENCODING)
            .iter()
            .filter_map(|v| v.to_str().ok())
            .flat_map(|v| v.split(','))
            .filter_map(|item| {
                let (name, params) = item.split_once(';').unwrap_or((item, "q=1"));
                let encoding = match name.trim().to_ascii_lowercase().as_str() {
                    "zstd" => Encoding::Zstd,
                    "gzip" | "x-gzip" => Encoding::Gzip,
                    "identity" => Encoding::Identity,
                    _ => return None,
                };
                let (key, q) = params.trim().split_once('=')?;
                let q: f32 = q.parse().ok()?;
                let valid = key.eq_ignore_ascii_case("q") && q > 0.0 && q <= 1.0;
                valid.then_some(((q * 1000.0) as u16, encoding))
            })
            .max()
            .map_or(Encoding::Identity, |(_, encoding)| encoding)
    }

    /// The levels keep responses as small as gzip 6, so slow networks never pay
    /// for a faster server. Lower gzip levels are up to 60% bigger.
    fn encode(self, body: &[u8]) -> std::io::Result<Vec<u8>> {
        match self {
            Encoding::Identity => Ok(body.to_vec()),
            Encoding::Gzip => {
                let out = Vec::with_capacity(body.len() / 2);
                let mut gzip = flate2::write::GzEncoder::new(out, flate2::Compression::new(6));
                gzip.write_all(body)?;
                gzip.finish()
            }
            Encoding::Zstd => zstd::bulk::compress(body, 3),
        }
    }
}

/// Compress `body` for the client. Returns it unchanged, as
/// [`Encoding::Identity`], when that isn't possible or not worth it.
pub(crate) async fn compress(body: Vec<u8>, encoding: Encoding) -> (Bytes, Encoding) {
    let body = Bytes::from(body);
    if encoding == Encoding::Identity || body.len() < MIN_SIZE {
        return (body, Encoding::Identity);
    }
    let result = if body.len() < OFFLOAD_SIZE {
        encoding.encode(&body).map_err(anyhow::Error::from)
    } else {
        offload(body.clone(), encoding).await
    };
    match result {
        Ok(compressed) => (compressed.into(), encoding),
        Err(e) => {
            tracing::warn!(error = %e, "compressing a response failed, sending it uncompressed");
            (body, Encoding::Identity)
        }
    }
}

async fn offload(body: Bytes, encoding: Encoding) -> anyhow::Result<Vec<u8>> {
    let permit = OFFLOADED.clone().acquire_owned().await?;
    let task = tokio::task::spawn_blocking(move || {
        // Held until the work is done, also when the client disconnects.
        let _permit = permit;
        encoding.encode(&body)
    });
    Ok(task.await??)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn negotiates_like_the_compression_layer() {
        for (accept, expected) in [
            (None, Encoding::Identity),
            (Some("gzip, deflate, br, zstd"), Encoding::Zstd),
            (Some("gzip, deflate, br"), Encoding::Gzip),
            (Some("GZIP;Q=0.5"), Encoding::Gzip),
            (Some("gzip;q=1.0, zstd;q=0.5"), Encoding::Gzip),
            (Some("zstd;q=0, gzip"), Encoding::Gzip),
            (Some("identity, gzip;q=0.5"), Encoding::Identity),
            (Some("br"), Encoding::Identity),
            (Some("zstd;q=nope"), Encoding::Identity),
            (Some(""), Encoding::Identity),
        ] {
            let mut headers = HeaderMap::new();
            if let Some(accept) = accept {
                headers.insert(ACCEPT_ENCODING, accept.parse().unwrap());
            }
            assert_eq!(Encoding::negotiate(&headers), expected, "{accept:?}");
        }
    }
}
