//! S3-compatible backend on top of `object_store`.
//!
//! Only `PutObject`, `CreateMultipartUpload`, `UploadPart`,
//! `CompleteMultipartUpload` and `AbortMultipartUpload` are ever issued.
//! Retries: `object_store` retries each request on 5xx / connection errors
//! with exponential backoff (1s, 4s, 16s) and never on 4xx, which matches
//! the plan's "retry transient, fail fast on 400/403" rule.

use std::path::Path;
use std::sync::{Arc, Mutex, atomic::Ordering};
use std::time::Duration;

use futures::stream::FuturesUnordered;
use futures::{StreamExt, TryFutureExt};
use object_store::aws::{AmazonS3, AmazonS3Builder, Checksum};
use object_store::{
    Attribute, AttributeValue, Attributes, BackoffConfig, ClientOptions, ObjectStore, PutMultipartOptions,
    PutOptions, PutPayload, RetryConfig,
};
use tokio::io::AsyncReadExt;

use super::{ObjectMetadata, Storage, StorageError};
use crate::config::StorageSection;
use crate::credentials::Credentials;

/// Minimum multipart part size. S3 requires ≥ 5 MiB; 16 MiB keeps part counts low.
pub const PART_SIZE: usize = 16 * 1024 * 1024;
/// Most parts one upload may have. AWS allows 10 000 but Scaleway only 1 000,
/// so the stricter limit is used everywhere.
pub const MAX_PARTS: u64 = 1000;

/// Part size for an object of `size` bytes: `base`, grown as needed so the
/// upload never exceeds [`MAX_PARTS`]. With 16 MiB parts that starts to matter
/// above ~15.6 GiB; a 100 GiB artifact gets ~103 MiB parts.
pub fn part_size_for(size: u64, base: usize) -> usize {
    let needed = size.div_ceil(MAX_PARTS);
    usize::try_from(needed).unwrap_or(usize::MAX).max(base)
}
/// Application transfer ceiling, in decimal bytes. Provider limits can be lower.
pub const MAX_OBJECT_SIZE: u64 = 5_000_000_000_000;
const MAX_PART_SIZE: u64 = 5 * 1024 * 1024 * 1024;

fn validate_object_size(size: u64) -> Result<(), StorageError> {
    if size > MAX_OBJECT_SIZE {
        Err(StorageError::new("object exceeds the supported transfer size"))
    } else {
        Ok(())
    }
}

/// The default retry policy: three retries at 1s, 4s, 16s.
pub fn default_retry() -> RetryConfig {
    RetryConfig {
        backoff: BackoffConfig {
            init_backoff: Duration::from_secs(1),
            max_backoff: Duration::from_secs(16),
            base: 4.0,
        },
        max_retries: 3,
        retry_timeout: Duration::from_secs(5 * 60),
    }
}

/// `object_store` retries a signed request unchanged, and SigV4 signatures are
/// accepted for about 15 minutes. A paced attempt can outlast the five-minute
/// default window, so extend it, but stay well inside the signature lifetime:
/// a later retry would be refused with a misleading 403.
pub const PACED_RETRY_WINDOW: Duration = Duration::from_secs(10 * 60);

fn retry_for(mut retry: RetryConfig, transport: &super::transport::Transport) -> RetryConfig {
    if transport.limiter.is_some() {
        retry.retry_timeout = retry.retry_timeout.max(PACED_RETRY_WINDOW);
    }
    retry
}

/// The endpoint `object_store` needs: with virtual-hosted addressing the
/// bucket is part of the host name (`https://bucket.s3.fr-par.scw.cloud`),
/// with path-style it is appended to the path by `object_store` itself.
pub fn effective_endpoint(endpoint: &str, bucket: &str, path_style: bool) -> String {
    let endpoint = endpoint.trim_end_matches('/');
    if path_style {
        return endpoint.to_string();
    }
    match endpoint.split_once("://") {
        Some((scheme, host)) => format!("{scheme}://{bucket}.{host}"),
        None => format!("{bucket}.{endpoint}"),
    }
}

#[derive(Debug, Clone)]
pub struct S3Storage {
    store: Arc<AmazonS3>,
    part_size: usize,
    concurrency: usize,
    transport: super::transport::Transport,
    workers: Arc<Mutex<Vec<tokio::task::JoinHandle<()>>>>,
}

impl S3Storage {
    /// Build a client from config and credentials with the default retry policy.
    pub fn new(cfg: &StorageSection, creds: &Credentials) -> Result<Self, StorageError> {
        Self::with_options(cfg, creds, default_retry(), PART_SIZE)
    }

    /// Build a client with an explicit retry policy and part size (tests use
    /// tiny values for both).
    pub fn with_options(
        cfg: &StorageSection,
        creds: &Credentials,
        retry: RetryConfig,
        part_size: usize,
    ) -> Result<Self, StorageError> {
        if part_size == 0 || part_size as u64 > MAX_PART_SIZE || !(1..=16).contains(&cfg.upload_concurrency) {
            return Err(StorageError::new("invalid multipart resource settings"));
        }
        let transport = super::transport::Transport::new(cfg)?;
        let retry = retry_for(retry, &transport);
        let allow_http = cfg.endpoint.starts_with("http://");
        let mut builder = AmazonS3Builder::new()
            .with_endpoint(effective_endpoint(&cfg.endpoint, &cfg.bucket, cfg.path_style))
            .with_region(&cfg.region)
            .with_bucket_name(&cfg.bucket)
            .with_access_key_id(&creds.access_key_id)
            .with_secret_access_key(&creds.secret_access_key)
            .with_virtual_hosted_style_request(!cfg.path_style)
            .with_allow_http(allow_http)
            // Object Lock buckets require a checksum header on every PUT.
            .with_checksum_algorithm(Checksum::SHA256)
            .with_retry(retry)
            .with_http_connector(transport.clone())
            // The paced transport applies the same timeouts itself; object_store
            // still checks the endpoint scheme against `allow_http`.
            .with_client_options(
                ClientOptions::new()
                    .with_allow_http(allow_http)
                    .with_timeout(Duration::from_secs(300))
                    .with_connect_timeout(Duration::from_secs(30)),
            );
        if let Some(token) = &creds.session_token {
            builder = builder.with_token(token);
        }
        let store = builder.build().map_err(map_err)?;
        Ok(S3Storage {
            store: Arc::new(store),
            part_size,
            concurrency: cfg.upload_concurrency,
            transport,
            workers: Arc::new(Mutex::new(Vec::new())),
        })
    }

    /// Upload `path` in `part_size` parts with bounded concurrency (at most
    /// the configured concurrency's parts are held in memory at a time). Any
    /// failure, or the caller giving up, aborts the multipart upload so no
    /// orphan parts linger (the bucket's abort-incomplete-multipart rule is the
    /// backstop). The work runs in a tracked task so the abort can finish after
    /// a timeout; [`Storage::settle`] waits for it.
    async fn put_multipart(
        &self,
        key: &object_store::path::Path,
        attributes: Attributes,
        path: &Path,
        part_size: usize,
    ) -> Result<(), StorageError> {
        let mut file = tokio::fs::File::open(path).await.map_err(io_err)?;
        let opts = PutMultipartOptions { attributes, ..Default::default() };
        let mut upload = self.store.put_multipart_opts(key, opts).await.map_err(map_err)?;
        let concurrency = self.concurrency;
        let traffic = self.transport.traffic.clone();
        let (mut sender, result) = tokio::sync::oneshot::channel();
        let worker = tokio::spawn(async move {
            let outcome = tokio::select! {
                result = async {
                    let mut in_flight = FuturesUnordered::new();
                    loop {
                        let mut part = Vec::with_capacity(part_size);
                        (&mut file).take(part_size as u64).read_to_end(&mut part).await.map_err(io_err)?;
                        if part.is_empty() { break; }
                        let len = part.len() as u64;
                        in_flight.push(upload.put_part(PutPayload::from(part)).map_ok(move |_| len));
                        if in_flight.len() >= concurrency {
                            let len = in_flight.next().await.expect("non-empty").map_err(map_err)?;
                            traffic.acknowledged.fetch_add(len, Ordering::Relaxed);
                        }
                    }
                    while let Some(result) = in_flight.next().await {
                        traffic.acknowledged.fetch_add(result.map_err(map_err)?, Ordering::Relaxed);
                    }
                    upload.complete().await.map(|_| ()).map_err(map_err)
                } => result,
                _ = sender.closed() => Err(StorageError::new("multipart upload cancelled")),
            };
            if outcome.is_err() {
                match tokio::time::timeout(Duration::from_secs(5), upload.abort()).await {
                    Ok(Ok(())) => {}
                    _ => tracing::warn!(
                        "multipart abort did not complete; bucket lifecycle cleanup may be needed"
                    ),
                }
            }
            let _ = sender.send(outcome);
        });
        {
            let mut workers = self.workers.lock().expect("upload workers lock");
            workers.retain(|worker| !worker.is_finished());
            workers.push(worker);
        }
        result.await.map_err(|_| StorageError::new("multipart worker stopped"))?
    }
}

fn attributes(metadata: &ObjectMetadata) -> Attributes {
    metadata
        .iter()
        .map(|(k, v)| (Attribute::Metadata(k.to_string().into()), AttributeValue::from(v.to_string())))
        .collect()
}

fn io_err(e: std::io::Error) -> StorageError {
    StorageError::new(e.to_string())
}

/// Convert an `object_store` error, recovering the HTTP status when the
/// message carries one (the crate does not expose it structurally).
fn map_err(e: object_store::Error) -> StorageError {
    let message = e.to_string();
    let status = match &e {
        object_store::Error::NotFound { .. } => Some(404),
        object_store::Error::AlreadyExists { .. } | object_store::Error::Precondition { .. } => Some(412),
        _ => parse_status(&message),
    };
    StorageError { message, status }
}

/// Find `status code: NNN` (exactly three digits) in an error message.
pub fn parse_status(message: &str) -> Option<u16> {
    let rest = &message[message.find("status code: ")? + "status code: ".len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.len() == 3 { digits.parse().ok() } else { None }
}

#[async_trait::async_trait]
impl Storage for S3Storage {
    async fn settle(&self) {
        let workers = std::mem::take(&mut *self.workers.lock().expect("upload workers lock"));
        for worker in workers {
            if worker.await.is_err() {
                tracing::warn!("multipart worker cleanup failed");
            }
        }
    }

    fn minimum_transfer_time(&self, bytes: u64) -> Option<Duration> {
        self.transport.limiter.as_ref().map(|limiter| limiter.minimum_time(bytes))
    }

    fn traffic(&self) -> Option<Arc<super::pacing::Traffic>> {
        Some(self.transport.traffic.clone())
    }

    async fn put_file(&self, key: &str, metadata: &ObjectMetadata, path: &Path) -> Result<(), StorageError> {
        let size = tokio::fs::metadata(path).await.map_err(io_err)?.len();
        validate_object_size(size)?;
        if size <= self.part_size as u64 {
            let bytes = tokio::fs::read(path).await.map_err(io_err)?;
            return self.put_bytes(key, metadata, bytes).await;
        }
        let part_size = part_size_for(size, self.part_size);
        tracing::debug!(key, size, part_size, "multipart upload");
        self.put_multipart(&object_store::path::Path::from(key), attributes(metadata), path, part_size).await
    }

    async fn put_bytes(
        &self,
        key: &str,
        metadata: &ObjectMetadata,
        bytes: Vec<u8>,
    ) -> Result<(), StorageError> {
        validate_object_size(bytes.len() as u64)?;
        let size = bytes.len() as u64;
        let opts = PutOptions { attributes: attributes(metadata), ..Default::default() };
        self.store
            .put_opts(&object_store::path::Path::from(key), PutPayload::from(bytes), opts)
            .await
            .map(|_| ())
            .map_err(map_err)?;
        self.transport.traffic.acknowledged.fetch_add(size, Ordering::Relaxed);
        Ok(())
    }
}

#[cfg(test)]
mod tests;
