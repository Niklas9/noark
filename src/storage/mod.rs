//! Storage backends. noark only ever *adds* objects, so the trait exposes
//! nothing but `put`.

pub mod pacing;
pub mod s3;
mod transport;

use std::collections::BTreeMap;
use std::path::Path;
use std::sync::Mutex;

use serde::{Deserialize, Serialize};

use crate::sources::SourceKind;

/// User metadata attached to every object (`x-amz-meta-noark-*`).
///
/// Keys are stored without the `x-amz-meta-` prefix; the backend adds it.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ObjectMetadata(BTreeMap<String, String>);

impl ObjectMetadata {
    pub fn new() -> Self {
        Self::default()
    }

    /// Add one entry (builder style).
    pub fn with(mut self, key: &str, value: impl Into<String>) -> Self {
        self.0.insert(key.to_string(), value.into());
        self
    }

    pub fn get(&self, key: &str) -> Option<&str> {
        self.0.get(key).map(String::as_str)
    }

    pub fn iter(&self) -> impl Iterator<Item = (&str, &str)> {
        self.0.iter().map(|(k, v)| (k.as_str(), v.as_str()))
    }

    /// The standard metadata set for a backup object.
    pub fn for_backup(
        kind: SourceKind,
        source_name: &str,
        host: &str,
        sha256: &str,
        bytes_uncompressed: u64,
        tool: Option<&str>,
    ) -> Self {
        let mut m = Self::new()
            .with("noark-version", crate::VERSION)
            .with("noark-source-type", kind.as_str())
            .with("noark-source-name", source_name)
            .with("noark-host", host)
            .with("noark-sha256", sha256)
            .with("noark-bytes-uncompressed", bytes_uncompressed.to_string());
        if let Some(tool) = tool {
            m = m.with("noark-tool", tool);
        }
        m
    }
}

/// An upload failure. `status` is the HTTP status when one was received.
#[derive(Clone, PartialEq, Eq, thiserror::Error)]
#[error("upload failed (HTTP status {status:?}); remote diagnostics omitted")]
pub struct StorageError {
    pub message: String,
    pub status: Option<u16>,
}

impl std::fmt::Debug for StorageError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

impl StorageError {
    pub fn new(message: impl Into<String>) -> Self {
        StorageError { message: message.into(), status: None }
    }

    pub fn with_status(message: impl Into<String>, status: u16) -> Self {
        StorageError { message: message.into(), status: Some(status) }
    }

    /// True for errors that retrying cannot fix (credentials, request shape,
    /// missing bucket). Spooling still happens; this only drives the log hint.
    pub fn is_permanent(&self) -> bool {
        matches!(self.status, Some(400 | 401 | 403 | 404))
    }

    /// An operator-facing hint for the common permanent failures.
    pub fn hint(&self) -> Option<&'static str> {
        match self.status {
            Some(400) => Some("400: check storage.region and storage.path_style"),
            Some(401 | 403) => Some("403: check the access key and that its policy allows s3:PutObject"),
            Some(404) => Some("404: bucket not found; check storage.bucket and storage.endpoint"),
            _ => None,
        }
    }
}

/// Write-only object storage.
#[async_trait::async_trait]
pub trait Storage: Send + Sync {
    /// Wait for bounded cleanup of cancelled background multipart work.
    async fn settle(&self) {}

    /// Optimistic payload-only lower bound, including the maximum burst credit.
    fn minimum_transfer_time(&self, _bytes: u64) -> Option<std::time::Duration> {
        None
    }

    /// Payload counters of the HTTP transport, when it measures them.
    fn traffic(&self) -> Option<std::sync::Arc<pacing::Traffic>> {
        None
    }

    /// Upload a file (multipart when large). Never reads or lists anything.
    async fn put_file(&self, key: &str, metadata: &ObjectMetadata, path: &Path) -> Result<(), StorageError>;

    /// Upload a small in-memory object (manifest, probe).
    async fn put_bytes(
        &self,
        key: &str,
        metadata: &ObjectMetadata,
        bytes: Vec<u8>,
    ) -> Result<(), StorageError>;
}

/// An object captured by [`MemoryStorage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct StoredObject {
    pub key: String,
    pub metadata: ObjectMetadata,
    pub bytes: Vec<u8>,
}

type FailurePolicy = Box<dyn Fn(&str) -> Option<StorageError> + Send + Sync>;

/// In-memory storage for tests. Records every put and can be told to fail
/// selected keys.
#[derive(Default)]
pub struct MemoryStorage {
    objects: Mutex<Vec<StoredObject>>,
    failure: Mutex<Option<FailurePolicy>>,
}

impl MemoryStorage {
    pub fn new() -> Self {
        Self::default()
    }

    /// Fail puts for which `policy` returns an error.
    pub fn set_failure(&self, policy: impl Fn(&str) -> Option<StorageError> + Send + Sync + 'static) {
        *self.failure.lock().unwrap() = Some(Box::new(policy));
    }

    /// Stop failing.
    pub fn clear_failure(&self) {
        *self.failure.lock().unwrap() = None;
    }

    /// Everything stored so far, in upload order.
    pub fn objects(&self) -> Vec<StoredObject> {
        self.objects.lock().unwrap().clone()
    }

    /// Keys stored so far, in upload order.
    pub fn keys(&self) -> Vec<String> {
        self.objects.lock().unwrap().iter().map(|o| o.key.clone()).collect()
    }

    fn store(&self, key: &str, metadata: &ObjectMetadata, bytes: Vec<u8>) -> Result<(), StorageError> {
        if let Some(err) = self.failure.lock().unwrap().as_ref().and_then(|f| f(key)) {
            return Err(err);
        }
        self.objects.lock().unwrap().push(StoredObject {
            key: key.to_string(),
            metadata: metadata.clone(),
            bytes,
        });
        Ok(())
    }
}

#[async_trait::async_trait]
impl Storage for MemoryStorage {
    async fn put_file(&self, key: &str, metadata: &ObjectMetadata, path: &Path) -> Result<(), StorageError> {
        let bytes = tokio::fs::read(path).await.map_err(|e| StorageError::new(e.to_string()))?;
        self.store(key, metadata, bytes)
    }

    async fn put_bytes(
        &self,
        key: &str,
        metadata: &ObjectMetadata,
        bytes: Vec<u8>,
    ) -> Result<(), StorageError> {
        self.store(key, metadata, bytes)
    }
}

#[cfg(test)]
mod tests;
