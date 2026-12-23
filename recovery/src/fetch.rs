//! Streaming, pinned, bounded downloads into private scratch space.
//!
//! Used by verification, drills and recovery preparation, so all of them
//! retrieve bytes the same way: exactly the observed object version (or entity
//! tag), never more than the expected length, hashed while written.

use std::path::{Path, PathBuf};

use futures::TryStreamExt;
use sha2::{Digest, Sha256};
use tokio::io::AsyncWriteExt;

use crate::bucket::{Bucket, Identity, ObjectInfo, ReadError};

#[derive(Debug)]
pub struct Fetched {
    pub path: PathBuf,
    pub bytes: u64,
    pub sha256: String,
    /// The GET response's own identity, including a version ID when the provider has one.
    pub info: ObjectInfo,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum FetchError {
    #[error("{0}")]
    Read(ReadError),
    #[error("object is larger than its recorded size")]
    TooLarge,
    #[error("cannot write to scratch space")]
    Io,
}

impl FetchError {
    pub fn reason(self) -> &'static str {
        match self {
            FetchError::Read(error) => error.reason(),
            FetchError::TooLarge => "size_mismatch",
            FetchError::Io => "local_io_failed",
        }
    }
}

/// A private (0700) directory for one attempt, removed when dropped.
pub fn scratch(root: &Path, prefix: &str) -> std::io::Result<tempfile::TempDir> {
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(root)?;
    tempfile::Builder::new()
        .prefix(prefix)
        .permissions(std::fs::Permissions::from_mode(0o700))
        .tempdir_in(root)
}

/// Download `key` pinned to `identity` into `path` (mode 0600), at most `limit` bytes.
pub async fn fetch(
    bucket: &dyn Bucket,
    key: &str,
    identity: &Identity,
    limit: u64,
    path: &Path,
) -> Result<Fetched, FetchError> {
    let (info, mut stream) = bucket.get(key, identity).await.map_err(FetchError::Read)?;
    let mut file = tokio::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .mode(0o600)
        .open(path)
        .await
        .map_err(|_| FetchError::Io)?;
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    while let Some(chunk) = stream.try_next().await.map_err(FetchError::Read)? {
        bytes += chunk.len() as u64;
        if bytes > limit {
            return Err(FetchError::TooLarge);
        }
        hash.update(&chunk);
        file.write_all(&chunk).await.map_err(|_| FetchError::Io)?;
    }
    file.sync_all().await.map_err(|_| FetchError::Io)?;
    Ok(Fetched { path: path.to_path_buf(), bytes, sha256: hex::encode(hash.finalize()), info })
}

#[cfg(test)]
mod tests;
