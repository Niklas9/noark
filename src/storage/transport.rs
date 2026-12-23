//! Pace signed request bodies without changing object-store signing or retries.
//!
//! `object_store` exposes its HTTP layer, but its request body is a fixed type
//! and its own reqwest client is private. This transport therefore rebuilds the
//! client with the options noark used before: rustls with platform trust,
//! environment proxies, HTTP/1 only, no content decoding, a 30-second connect
//! timeout and shuffled DNS answers. Errors are classified exactly as
//! `object_store` classifies its own, because that kind decides what it retries.
//! Only the body changes: bounded chunks wait for aggregate credit before the
//! connection receives them, and every attempt (including retries) is counted.

use std::error::Error;
use std::net::SocketAddr;
use std::sync::{Arc, atomic::Ordering};
use std::time::Duration;

use bytes::Bytes;
use futures::{Stream, TryStreamExt};
use http_body_util::BodyExt;
use object_store::client::{
    HttpClient, HttpConnector, HttpError, HttpErrorKind, HttpRequest, HttpResponse, HttpResponseBody,
    HttpService,
};

use super::StorageError;
use super::pacing::{BURST, Limiter, Traffic};

/// The per-request timeout noark has always used; paced bodies add their transfer time.
const REQUEST_TIMEOUT: Duration = Duration::from_secs(300);

#[derive(Debug, Clone)]
pub struct Transport {
    client: reqwest::Client,
    pub limiter: Option<Arc<Limiter>>,
    pub traffic: Arc<Traffic>,
    concurrency: usize,
    base_timeout: Duration,
}

impl Transport {
    pub fn new(config: &crate::config::StorageSection) -> Result<Self, StorageError> {
        let built = reqwest::Client::builder()
            .https_only(!config.endpoint.starts_with("http://"))
            .http1_only()
            .connect_timeout(Duration::from_secs(30))
            .dns_resolver(ShuffledDns)
            .no_gzip()
            .no_brotli()
            .no_zstd()
            .no_deflate()
            .user_agent(concat!("noark/", env!("CARGO_PKG_VERSION")))
            .build();
        // Only a TLS backend initialisation failure can make this fail.
        let Ok(client) = built else { return Err(StorageError::new("cannot construct HTTP transport")) };
        Ok(Self {
            client,
            limiter: config.upload_bandwidth.map(|rate| Arc::new(Limiter::new(rate.0))),
            traffic: Arc::new(Traffic::default()),
            concurrency: config.upload_concurrency,
            base_timeout: REQUEST_TIMEOUT,
        })
    }

    /// Long enough for a body of `bytes` sharing the rate with every other
    /// in-flight part. The caller's deadline still bounds the whole upload.
    pub(crate) fn request_timeout(&self, bytes: u64) -> Duration {
        let transfer = self.limiter.as_ref().map_or(Duration::ZERO, |limiter| {
            limiter.minimum_time(
                bytes.saturating_mul(self.concurrency as u64).saturating_add(limiter.capacity()),
            )
        });
        self.base_timeout.saturating_add(transfer)
    }
}

impl HttpConnector for Transport {
    fn connect(&self, _: &object_store::ClientOptions) -> object_store::Result<HttpClient> {
        Ok(HttpClient::new(self.clone()))
    }
}

/// `object_store`'s classification of a reqwest error, which its retry policy
/// depends on: connect/request failures are retried, timeouts and interruptions
/// only for idempotent requests, unknown and decode errors never.
fn classify(
    timeout: bool,
    connect: bool,
    decode: bool,
    mut source: Option<&(dyn Error + 'static)>,
) -> HttpErrorKind {
    let mut kind = if timeout {
        HttpErrorKind::Timeout
    } else if connect {
        HttpErrorKind::Connect
    } else if decode {
        HttpErrorKind::Decode
    } else {
        HttpErrorKind::Unknown
    };
    while let (HttpErrorKind::Unknown, Some(cause)) = (kind, source) {
        kind = match cause.downcast_ref::<hyper::Error>() {
            Some(e) if e.is_closed() || e.is_incomplete_message() || e.is_body_write_aborted() => {
                HttpErrorKind::Request
            }
            Some(e) if e.is_timeout() => HttpErrorKind::Timeout,
            _ => kind,
        };
        kind = match cause.downcast_ref::<std::io::Error>().map(std::io::Error::kind) {
            Some(std::io::ErrorKind::TimedOut) => HttpErrorKind::Timeout,
            Some(
                std::io::ErrorKind::ConnectionAborted
                | std::io::ErrorKind::ConnectionReset
                | std::io::ErrorKind::BrokenPipe
                | std::io::ErrorKind::UnexpectedEof,
            ) => HttpErrorKind::Interrupted,
            _ => kind,
        };
        source = cause.source();
    }
    kind
}

fn http_error(error: reqwest::Error) -> HttpError {
    let kind = classify(error.is_timeout(), error.is_connect(), error.is_decode(), error.source());
    HttpError::new(kind, error.without_url())
}

/// Split body frames into bounded chunks and wait for aggregate credit before
/// handing each one to the connection. Retries re-enter with a fresh body.
fn paced(
    body: impl Stream<Item = Result<Bytes, HttpError>> + Send + Unpin + 'static,
    limiter: Option<Arc<Limiter>>,
    traffic: Arc<Traffic>,
) -> impl Stream<Item = Result<Bytes, HttpError>> + Send + 'static {
    let chunk_size = limiter.as_ref().map_or(BURST as usize, |limiter| limiter.chunk_size());
    futures::stream::try_unfold((body, Bytes::new()), move |(mut body, mut pending)| {
        let limiter = limiter.clone();
        let traffic = traffic.clone();
        async move {
            while pending.is_empty() {
                match body.try_next().await? {
                    Some(bytes) => pending = bytes,
                    None => return Ok(None),
                }
            }
            let chunk = pending.split_to(pending.len().min(chunk_size));
            if let Some(limiter) = limiter {
                limiter.consume(chunk.len()).await;
            }
            traffic.attempted.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            Ok(Some((chunk, (body, pending))))
        }
    })
}

#[async_trait::async_trait]
impl HttpService for Transport {
    async fn call(&self, request: HttpRequest) -> Result<HttpResponse, HttpError> {
        let (parts, body) = request.into_parts();
        let length = body.content_length();
        let url =
            parts.uri.to_string().parse().map_err(|error| HttpError::new(HttpErrorKind::Unknown, error))?;
        let mut request = reqwest::Request::new(parts.method, url);
        *request.headers_mut() = parts.headers;
        *request.timeout_mut() = Some(self.request_timeout(length as u64));
        // An empty body stays a sized empty body, exactly as before. A streamed
        // body needs its length declared or it would be sent chunked.
        *request.body_mut() = Some(if length == 0 {
            reqwest::Body::from(Bytes::new())
        } else {
            request.headers_mut().entry(http::header::CONTENT_LENGTH).or_insert_with(|| length.into());
            reqwest::Body::wrap_stream(paced(
                body.into_data_stream(),
                self.limiter.clone(),
                self.traffic.clone(),
            ))
        });
        let response: http::Response<reqwest::Body> =
            self.client.execute(request).await.map_err(http_error)?.into();
        let (parts, body) = response.into_parts();
        Ok(HttpResponse::from_parts(parts, HttpResponseBody::new(body.map_err(http_error))))
    }
}

/// Resolve with the system resolver and shuffle the answers, as `object_store`'s
/// default client does, so one bad address of a provider is not always tried first.
#[derive(Debug)]
struct ShuffledDns;

impl reqwest::dns::Resolve for ShuffledDns {
    fn resolve(&self, name: reqwest::dns::Name) -> reqwest::dns::Resolving {
        let host = name.as_str().to_string();
        Box::pin(async move {
            let mut addresses = resolve(&host).await?;
            shuffle(&mut addresses, &|bytes| getrandom::fill(bytes).is_ok());
            Ok(Box::new(addresses.into_iter()) as reqwest::dns::Addrs)
        })
    }
}

async fn resolve(host: &str) -> std::io::Result<Vec<SocketAddr>> {
    Ok(tokio::net::lookup_host((host, 0)).await?.collect())
}

/// Fisher-Yates. Without entropy the resolver's own order is kept.
fn shuffle<T>(items: &mut [T], random: &dyn Fn(&mut [u8]) -> bool) {
    for i in (1..items.len()).rev() {
        let mut bytes = [0; 8];
        if !random(&mut bytes) {
            return;
        }
        items.swap(i, (u64::from_le_bytes(bytes) % (i as u64 + 1)) as usize);
    }
}

#[cfg(test)]
mod tests;
