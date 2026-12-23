//! Read-only bucket access. The [`Bucket`] trait offers listing, HEAD and GET
//! and nothing else: the companion can never write, copy or delete objects.
//!
//! A GET is pinned to stored bytes observed earlier: the object version when
//! the provider reports one, otherwise `If-Match` on the entity tag. A changed
//! object is an error, never a silent switch to other bytes. Errors keep only
//! a category; remote bodies, which can echo request details, are dropped.

use std::collections::BTreeMap;
use std::pin::Pin;

use bytes::Bytes;
use futures::{Stream, StreamExt, TryStreamExt};
use jiff::Timestamp;
use object_store::aws::{AmazonS3, AmazonS3Builder};
use object_store::{Attribute, BackoffConfig, ClientOptions, GetOptions, ObjectStore, RetryConfig};
use serde::{Deserialize, Serialize};

/// Listing beyond this many objects under one prefix is refused, not truncated.
pub const MAX_LISTING: usize = 1_000_000;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ObjectInfo {
    pub key: String,
    pub size: u64,
    pub etag: Option<String>,
    pub version: Option<String>,
    pub last_modified: Timestamp,
    /// User metadata without the `x-amz-meta-` prefix; only HEAD and GET return it.
    pub metadata: BTreeMap<String, String>,
}

impl ObjectInfo {
    pub fn identity(&self) -> Identity {
        Identity { version: self.version.clone(), etag: self.etag.clone() }
    }
}

/// Which stored bytes a read must return.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct Identity {
    pub version: Option<String>,
    pub etag: Option<String>,
}

impl Identity {
    /// Whether two observations name the same stored bytes. A version ID learned
    /// later does not make earlier evidence about the same entity tag stale.
    pub fn same_bytes(&self, other: &Identity) -> bool {
        let versions_agree = match (&self.version, &other.version) {
            (Some(a), Some(b)) => a == b,
            _ => true,
        };
        versions_agree && self.etag.is_some() && self.etag == other.etag
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ReadError {
    #[error("object not found")]
    NotFound,
    #[error("access denied")]
    Forbidden,
    #[error("object is archived and must be restored by the bucket owner first")]
    Archived,
    #[error("object changed since it was observed")]
    Changed,
    #[error("storage unavailable or timed out")]
    Unavailable,
    #[error("listing exceeds the inspection limit")]
    TooMany,
    #[error(
        "listing contains a key that is not a valid object path; the bucket owner must rename or remove it"
    )]
    InvalidKey,
    #[error("unexpected storage response")]
    Unexpected,
}

impl ReadError {
    pub fn reason(self) -> &'static str {
        match self {
            ReadError::NotFound => "object_missing",
            ReadError::Forbidden => "access_denied",
            ReadError::Archived => "object_archived",
            ReadError::Changed => "object_changed",
            ReadError::Unavailable => "storage_unavailable",
            ReadError::TooMany => "listing_too_large",
            ReadError::InvalidKey => "listing_contains_invalid_key",
            ReadError::Unexpected => "unexpected_storage_response",
        }
    }
}

pub type ByteStream = Pin<Box<dyn Stream<Item = Result<Bytes, ReadError>> + Send>>;

#[async_trait::async_trait]
pub trait Bucket: Send + Sync {
    /// Every object whose key starts with `prefix`, across all listing pages.
    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, ReadError>;

    async fn head(&self, key: &str) -> Result<ObjectInfo, ReadError>;

    /// The bytes of exactly `identity`, or [`ReadError::Changed`].
    async fn get(&self, key: &str, identity: &Identity) -> Result<(ObjectInfo, ByteStream), ReadError>;
}

pub struct S3Bucket {
    store: AmazonS3,
    limit: usize,
}

/// Three retries at 1 s, 4 s and 16 s for transient errors; never for 4xx.
/// The window is an hour because `object_store` resumes an interrupted
/// download with a ranged GET only inside it; callers' deadlines bound the rest.
pub fn default_retry() -> RetryConfig {
    RetryConfig {
        backoff: BackoffConfig {
            init_backoff: std::time::Duration::from_secs(1),
            max_backoff: std::time::Duration::from_secs(16),
            base: 4.0,
        },
        max_retries: 3,
        retry_timeout: std::time::Duration::from_secs(3600),
    }
}

impl S3Bucket {
    pub fn new(
        storage: &crate::config::Storage,
        credentials: &crate::credentials::Credentials,
    ) -> Result<Self, ReadError> {
        Self::with_retry(storage, credentials, default_retry(), MAX_LISTING)
    }

    pub fn with_retry(
        storage: &crate::config::Storage,
        credentials: &crate::credentials::Credentials,
        retry: RetryConfig,
        limit: usize,
    ) -> Result<Self, ReadError> {
        let allow_http = storage.endpoint.starts_with("http://");
        let endpoint = storage.endpoint.trim_end_matches('/');
        let endpoint = match (storage.path_style, endpoint.split_once("://")) {
            (false, Some((scheme, host))) => format!("{scheme}://{}.{host}", storage.bucket),
            _ => endpoint.to_string(),
        };
        let mut builder = AmazonS3Builder::new()
            .with_endpoint(endpoint)
            .with_region(&storage.region)
            .with_bucket_name(&storage.bucket)
            .with_access_key_id(&credentials.access_key_id)
            .with_secret_access_key(&credentials.secret_access_key)
            .with_virtual_hosted_style_request(!storage.path_style)
            .with_allow_http(allow_http)
            .with_retry(retry)
            // No total request timeout: it would also cover the response body and
            // cut every download off at its limit. A stalled connection still fails.
            .with_client_options(
                ClientOptions::new()
                    .with_allow_http(allow_http)
                    .with_timeout_disabled()
                    .with_read_timeout(std::time::Duration::from_secs(60))
                    .with_connect_timeout(std::time::Duration::from_secs(30)),
            );
        if let Some(token) = &credentials.session_token {
            builder = builder.with_token(token);
        }
        // Building only fails for options this companion never sets.
        let Ok(store) = builder.build() else { return Err(ReadError::Unexpected) };
        Ok(S3Bucket { store, limit })
    }
}

/// Recover the HTTP status `object_store` embeds in its messages.
fn status(message: &str) -> Option<u16> {
    let rest = &message[message.find("status code: ")? + "status code: ".len()..];
    let digits: String = rest.chars().take_while(char::is_ascii_digit).collect();
    if digits.len() == 3 { digits.parse().ok() } else { None }
}

fn read_error(error: object_store::Error) -> ReadError {
    match error {
        object_store::Error::NotFound { .. } => ReadError::NotFound,
        object_store::Error::Precondition { .. } | object_store::Error::NotModified { .. } => {
            ReadError::Changed
        }
        object_store::Error::InvalidPath { .. } => ReadError::InvalidKey,
        other => {
            let message = other.to_string();
            match status(&message) {
                Some(403) if message.contains("InvalidObjectState") => ReadError::Archived,
                Some(401 | 403) => ReadError::Forbidden,
                None | Some(408 | 429 | 500..=599) => ReadError::Unavailable,
                Some(_) => ReadError::Unexpected,
            }
        }
    }
}

fn object_info(meta: object_store::ObjectMeta) -> ObjectInfo {
    let modified = meta.last_modified;
    ObjectInfo {
        key: meta.location.to_string(),
        size: meta.size,
        etag: meta.e_tag,
        version: meta.version,
        last_modified: Timestamp::new(modified.timestamp(), modified.timestamp_subsec_nanos() as i32)
            .unwrap_or(Timestamp::UNIX_EPOCH),
        metadata: BTreeMap::new(),
    }
}

fn with_metadata(result: &object_store::GetResult) -> ObjectInfo {
    let mut info = object_info(result.meta.clone());
    info.metadata = result
        .attributes
        .iter()
        .filter_map(|(attribute, value)| match attribute {
            Attribute::Metadata(name) => Some((name.to_string(), value.to_string())),
            _ => None,
        })
        .collect();
    info
}

#[async_trait::async_trait]
impl Bucket for S3Bucket {
    async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, ReadError> {
        let prefix = object_store::path::Path::from(prefix);
        let mut listing = self.store.list(Some(&prefix));
        let mut objects = Vec::new();
        while let Some(meta) = listing.try_next().await.map_err(read_error)? {
            if objects.len() == self.limit {
                return Err(ReadError::TooMany);
            }
            objects.push(object_info(meta));
        }
        Ok(objects)
    }

    async fn head(&self, key: &str) -> Result<ObjectInfo, ReadError> {
        let options = GetOptions { head: true, ..Default::default() };
        let result =
            self.store.get_opts(&object_store::path::Path::from(key), options).await.map_err(read_error)?;
        Ok(with_metadata(&result))
    }

    async fn get(&self, key: &str, identity: &Identity) -> Result<(ObjectInfo, ByteStream), ReadError> {
        let options = GetOptions {
            version: identity.version.clone(),
            if_match: identity.etag.clone(),
            ..Default::default()
        };
        let result =
            self.store.get_opts(&object_store::path::Path::from(key), options).await.map_err(read_error)?;
        let info = with_metadata(&result);
        Ok((info, result.into_stream().map_err(read_error).boxed()))
    }
}

#[cfg(test)]
mod tests;
