//! source → zstd → age post-quantum encryption → sha256 → temp file.
//!
//! v1 stages the compressed bytes in a temp file because the same bytes may
//! be uploaded to several tiers and multipart retries are simpler over a
//! seekable file. A future `--stream` mode would swap the temp file for a
//! direct upload. Only the final stored bytes reach the artifact file.

use std::io::Write;

use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::encryption::{self, Encryption, EncryptionInfo, PayloadWriter};
use crate::sources::{RunContext, Source, SourceError};

/// The compressed backup on disk, plus what the metadata needs to know.
#[derive(Debug)]
pub struct Artifact {
    /// Deleted when dropped.
    pub path: tempfile::TempPath,
    /// SHA-256 of the final stored bytes (the ciphertext).
    pub sha256: String,
    pub bytes_uncompressed: u64,
    pub bytes_compressed: u64,
    pub bytes_stored: u64,
    pub encryption: EncryptionInfo,
    pub extension: String,
    pub tool_version: Option<String>,
}

#[derive(Debug, thiserror::Error)]
pub enum PipelineError {
    #[error("source: {0}")]
    Source(#[from] SourceError),
    #[error("artifact I/O failed ({})", .0.kind())]
    Io(#[from] std::io::Error),
}

/// A writer that hashes everything passing through it.
struct HashingWriter<W: Write> {
    inner: W,
    hasher: Sha256,
    bytes: u64,
}

impl<W: Write> HashingWriter<W> {
    fn new(inner: W) -> Self {
        HashingWriter { inner, hasher: Sha256::new(), bytes: 0 }
    }

    fn finish(self) -> (W, String, u64) {
        (self.inner, hex::encode(self.hasher.finalize()), self.bytes)
    }
}

/// Forwards writes and publishes the running byte count for progress.
struct Tally<W: Write> {
    inner: W,
    count: std::sync::Arc<crate::progress::Produced>,
    field: fn(&crate::progress::Produced) -> &std::sync::atomic::AtomicU64,
}

impl<W: Write> Write for Tally<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        (self.field)(&self.count).fetch_add(n as u64, std::sync::atomic::Ordering::Relaxed);
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

impl<W: Write> Write for HashingWriter<W> {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        let n = self.inner.write(buf)?;
        self.hasher.update(&buf[..n]);
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> std::io::Result<()> {
        self.inner.flush()
    }
}

/// Dump `source`, compress and hash it into a temp file in `ctx.temp_dir`.
///
/// Compression runs inline on the async task: it is CPU-bound but this is a
/// single-purpose CLI, so there is nothing else to starve.
pub async fn produce(
    source: &dyn Source,
    ctx: &RunContext,
    zstd_level: i32,
    encryption: &Encryption,
) -> Result<Artifact, PipelineError> {
    produce_in(source, ctx, zstd_level, encryption, &ctx.temp_dir).await
}

/// Keep raw source scratch files separate from the final artifact filesystem.
pub async fn produce_in(
    source: &dyn Source,
    ctx: &RunContext,
    zstd_level: i32,
    encryption: &Encryption,
    output_dir: &std::path::Path,
) -> Result<Artifact, PipelineError> {
    produce_with_budget(source, ctx, zstd_level, encryption, output_dir, None).await
}

pub async fn produce_with_budget(
    source: &dyn Source,
    ctx: &RunContext,
    zstd_level: i32,
    encryption: &Encryption,
    output_dir: &std::path::Path,
    budget: Option<crate::disk::WriteBudget>,
) -> Result<Artifact, PipelineError> {
    let mut dump = source.open(ctx).await?;
    let extension = encryption::extension(source.extension());
    let tmp =
        tempfile::Builder::new().prefix("noark-").suffix(&format!(".{extension}")).tempfile_in(output_dir)?;
    let file = crate::disk::GuardedWriter::new(tmp.reopen()?, budget);
    let stored = Tally { inner: file, count: ctx.produced.clone(), field: |p| &p.bytes_stored };
    let output = PayloadWriter::new(HashingWriter::new(stored), encryption)?;
    let compressed = Tally { inner: output, count: ctx.produced.clone(), field: |p| &p.bytes_compressed };
    let mut encoder = zstd::Encoder::new(compressed, zstd_level)?;
    encoder.multithread(ctx.zstd_threads)?;
    // A 4-byte content checksum in the frame: `zstd -d` then refuses a corrupted
    // archive at restore time instead of silently producing a damaged dump.
    encoder.include_checksum(true)?;
    let mut buf = vec![0u8; 256 * 1024];
    let mut bytes_uncompressed = 0u64;
    loop {
        let n = dump.reader.read(&mut buf).await?;
        if n == 0 {
            break;
        }
        encoder.write_all(&buf[..n])?;
        bytes_uncompressed += n as u64;
        ctx.produced.bytes_uncompressed.store(bytes_uncompressed, std::sync::atomic::Ordering::Relaxed);
    }
    // EOF does not prove that an external dump tool succeeded. Do not finalize
    // and publish an artifact until its exit status has been checked.
    futures::future::OptionFuture::from(dump.finish.take()).await.transpose()?;
    let (output, bytes_compressed) = encoder.finish()?.inner.finish()?;
    let (mut file, sha256, bytes_stored) = output.finish();
    file.flush()?;
    drop(file);
    let tool_version = dump.tool_version.take();
    // Drop the dump (and any temp-file guard the source attached) before returning.
    drop(dump);
    tracing::debug!(
        source = source.name(),
        bytes_uncompressed,
        bytes_compressed,
        bytes_stored,
        "artifact produced"
    );
    Ok(Artifact {
        path: tmp.into_temp_path(),
        sha256,
        bytes_uncompressed,
        bytes_compressed,
        bytes_stored,
        encryption: encryption.info().clone(),
        extension,
        tool_version,
    })
}

#[cfg(test)]
mod tests;
