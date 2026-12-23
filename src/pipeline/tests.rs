use super::*;
use crate::commands::testutil::encryption;
use crate::sources::{Dump, PreflightReport, SourceKind};
use std::pin::Pin;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::task::{Context, Poll};

/// A source that yields fixed bytes and optionally fails at open/finish.
struct FakeSource {
    data: Vec<u8>,
    open_fails: bool,
    finish_fails: bool,
    guard_dropped: Arc<AtomicBool>,
}

struct DropFlag(Arc<AtomicBool>);
impl Drop for DropFlag {
    fn drop(&mut self) {
        self.0.store(true, Ordering::SeqCst);
    }
}

#[async_trait::async_trait]
impl Source for FakeSource {
    fn name(&self) -> &str {
        "fake"
    }
    fn kind(&self) -> SourceKind {
        SourceKind::Files
    }
    fn extension(&self) -> &'static str {
        "bin.zst"
    }
    async fn preflight(&self) -> Result<PreflightReport, SourceError> {
        Ok(PreflightReport::default())
    }
    async fn open(&self, _ctx: &RunContext) -> Result<Dump, SourceError> {
        if self.open_fails {
            return Err(SourceError::Other("open failed".into()));
        }
        let finish_fails = self.finish_fails;
        Ok(Dump {
            reader: Box::new(std::io::Cursor::new(self.data.clone())),
            finish: Some(Box::pin(async move {
                if finish_fails { Err(SourceError::Other("exit 1".into())) } else { Ok(()) }
            })),
            tool_version: Some("fake 1.0".into()),
            guard: Some(Box::new(DropFlag(self.guard_dropped.clone()))),
        })
    }
}

fn fake(data: &[u8]) -> FakeSource {
    FakeSource { data: data.to_vec(), open_fails: false, finish_fails: false, guard_dropped: Arc::default() }
}

fn temps(dir: &std::path::Path) -> usize {
    std::fs::read_dir(dir)
        .unwrap()
        .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("noark-"))
        .count()
}

/// Decrypt a produced artifact with the test identity: the zstd stream inside.
fn decrypted(path: &std::path::Path) -> Vec<u8> {
    use std::io::Read;
    let stored = std::fs::read(path).unwrap();
    let identity = crate::commands::testutil::identity();
    let decryptor = age::Decryptor::new(&stored[..]).unwrap();
    let mut reader = decryptor.decrypt(std::iter::once(identity as &dyn age::Identity)).unwrap();
    let mut compressed = Vec::new();
    reader.read_to_end(&mut compressed).unwrap();
    compressed
}

#[tokio::test]
async fn compresses_hashes_and_cleans_up() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };
    let data: Vec<u8> = (0..1_000_000u32).map(|i| (i % 7) as u8).collect();
    let source = fake(&data);
    let artifact = produce(&source, &ctx, 3, &encryption()).await.unwrap();
    assert!(source.guard_dropped.load(Ordering::SeqCst), "source guard released");
    assert_eq!(artifact.bytes_uncompressed, data.len() as u64);
    assert_eq!(artifact.tool_version.as_deref(), Some("fake 1.0"));
    let stored = std::fs::read(&artifact.path).unwrap();
    assert!(crate::encryption::post_quantum_header(&stored[..]));
    assert_eq!(artifact.sha256, hex::encode(Sha256::digest(&stored)));
    let compressed = decrypted(&artifact.path);
    assert_eq!(compressed.len() as u64, artifact.bytes_compressed);
    assert!(compressed.len() < data.len() / 10, "compressible input shrinks");
    assert_eq!(zstd::decode_all(&compressed[..]).unwrap(), data);
    // The frame carries a content checksum: a flipped bit in the payload is
    // detected on decompression rather than restored as damaged data.
    let mut corrupted = compressed.clone();
    let middle = corrupted.len() / 2;
    corrupted[middle] ^= 0x01;
    assert!(zstd::decode_all(&corrupted[..]).is_err(), "corruption must not decompress cleanly");
    assert_eq!(compressed[4] & 0x04, 0x04, "frame header has the content-checksum flag set");
    assert_eq!(temps(dir.path()), 1);
    drop(artifact);
    assert_eq!(temps(dir.path()), 0);
}

#[tokio::test]
async fn empty_input_is_fine() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };
    let artifact = produce(&fake(b""), &ctx, 1, &encryption()).await.unwrap();
    assert_eq!(artifact.bytes_uncompressed, 0);
    assert_eq!(zstd::decode_all(&decrypted(&artifact.path)[..]).unwrap(), b"");
}

#[tokio::test]
async fn explicit_compression_workers_preserve_decoded_content() {
    let dir = tempfile::tempdir().unwrap();
    let data = vec![77; 2 * 1024 * 1024];
    for workers in [0, 2] {
        let ctx = RunContext { temp_dir: dir.path().into(), zstd_threads: workers, ..Default::default() };
        let artifact = produce(&fake(&data), &ctx, 3, &encryption()).await.unwrap();
        assert_eq!(zstd::decode_all(&decrypted(&artifact.path)[..]).unwrap(), data);
        assert_eq!(artifact.bytes_uncompressed, data.len() as u64);
    }
}

#[tokio::test]
async fn failures_remove_the_temp_file() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };
    let err =
        produce(&FakeSource { open_fails: true, ..fake(b"x") }, &ctx, 3, &encryption()).await.unwrap_err();
    assert!(matches!(err, PipelineError::Source(_)));
    assert_eq!(err.to_string(), "source: source operation failed");
    let err =
        produce(&FakeSource { finish_fails: true, ..fake(b"x") }, &ctx, 3, &encryption()).await.unwrap_err();
    assert_eq!(err.to_string(), "source: source operation failed");
    assert_eq!(temps(dir.path()), 0);
    // Missing temp dir.
    let ctx = RunContext { temp_dir: dir.path().join("missing"), ..RunContext::default() };
    let err = produce(&fake(b"x"), &ctx, 3, &encryption()).await.unwrap_err();
    assert!(matches!(err, PipelineError::Io(_)));
    assert!(err.to_string().starts_with("artifact I/O failed"));
}

struct BrokenReader;
impl tokio::io::AsyncRead for BrokenReader {
    fn poll_read(
        self: Pin<&mut Self>,
        _cx: &mut Context<'_>,
        _buf: &mut tokio::io::ReadBuf<'_>,
    ) -> Poll<std::io::Result<()>> {
        Poll::Ready(Err(std::io::Error::other("pipe broke")))
    }
}

struct BrokenSource;
#[async_trait::async_trait]
impl Source for BrokenSource {
    fn name(&self) -> &str {
        "broken"
    }
    fn kind(&self) -> SourceKind {
        SourceKind::Files
    }
    fn extension(&self) -> &'static str {
        "x"
    }
    async fn preflight(&self) -> Result<PreflightReport, SourceError> {
        Ok(PreflightReport::default())
    }
    async fn open(&self, _ctx: &RunContext) -> Result<Dump, SourceError> {
        Ok(Dump { reader: Box::new(BrokenReader), finish: None, tool_version: None, guard: None })
    }
}

#[tokio::test]
async fn reader_errors_propagate() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };
    let err = produce(&BrokenSource, &ctx, 3, &encryption()).await.unwrap_err();
    assert_eq!(err.to_string(), "artifact I/O failed (other error)");
    assert_eq!(temps(dir.path()), 0);
}

#[test]
fn hashing_writer_counts_and_flushes() {
    let mut w = HashingWriter::new(Vec::new());
    w.write_all(b"abc").unwrap();
    w.flush().unwrap();
    let (inner, sha, n) = w.finish();
    assert_eq!(inner, b"abc");
    assert_eq!(n, 3);
    assert_eq!(sha, "ba7816bf8f01cfea414140de5dae2223b00361a396177a9cb410ff61f20015ad");
}

#[tokio::test]
async fn encrypted_artifacts_measure_both_streams_and_clean_up_failures() {
    use std::io::Read;
    let identity = age::pq::Identity::generate();
    let encryption = crate::encryption::Encryption::parse(&[identity.to_public().to_string()]).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let ctx = RunContext { temp_dir: dir.path().into(), ..RunContext::default() };
    let mut data = vec![0; 2_000_000];
    getrandom::fill(&mut data).unwrap();
    let artifact = produce(&fake(&data), &ctx, 3, &encryption).await.unwrap();
    assert_eq!(artifact.extension, "bin.zst.age");
    assert_eq!(&artifact.encryption, encryption.info());
    let stored = std::fs::read(&artifact.path).unwrap();
    assert!(stored.starts_with(b"age-encryption.org/v1\n"));
    assert_eq!(artifact.bytes_stored, stored.len() as u64);
    assert_eq!(artifact.sha256, hex::encode(Sha256::digest(&stored)));
    let decoder = age::Decryptor::new(&stored[..]).unwrap();
    let mut reader = decoder.decrypt(std::iter::once(&identity as &dyn age::Identity)).unwrap();
    let mut compressed = Vec::new();
    reader.read_to_end(&mut compressed).unwrap();
    assert_eq!(artifact.bytes_compressed, compressed.len() as u64);
    assert!(artifact.bytes_stored > artifact.bytes_compressed);
    assert!(zstd::decode_all(&compressed[..]).is_ok_and(|bytes| bytes == data));
    // The live progress counters end at the same measured sizes.
    let live = |field: &std::sync::atomic::AtomicU64| field.load(std::sync::atomic::Ordering::Relaxed);
    assert_eq!(live(&ctx.produced.bytes_uncompressed), artifact.bytes_uncompressed);
    assert_eq!(live(&ctx.produced.bytes_compressed), artifact.bytes_compressed);
    assert_eq!(live(&ctx.produced.bytes_stored), artifact.bytes_stored);
    drop(artifact);
    let source = FakeSource { finish_fails: true, ..fake(b"incomplete dump") };
    assert!(produce(&source, &ctx, 3, &encryption).await.is_err());
    assert!(produce(&BrokenSource, &ctx, 3, &encryption).await.is_err());
    assert_eq!(temps(dir.path()), 0);
}

struct PendingSource;
#[async_trait::async_trait]
impl Source for PendingSource {
    fn name(&self) -> &str {
        "pending"
    }
    fn kind(&self) -> SourceKind {
        SourceKind::Files
    }
    fn extension(&self) -> &'static str {
        "tar.zst"
    }
    async fn preflight(&self) -> Result<PreflightReport, SourceError> {
        Ok(PreflightReport::default())
    }
    async fn open(&self, _ctx: &RunContext) -> Result<Dump, SourceError> {
        Ok(Dump {
            reader: Box::new(std::io::Cursor::new(b"data")),
            finish: Some(Box::pin(std::future::pending())),
            tool_version: None,
            guard: None,
        })
    }
}

#[tokio::test]
async fn cancellation_during_source_completion_removes_ciphertext() {
    let dir = tempfile::tempdir().unwrap();
    let ctx = RunContext { temp_dir: dir.path().into(), ..RunContext::default() };
    let identity = age::pq::Identity::generate();
    let encryption = crate::encryption::Encryption::parse(&[identity.to_public().to_string()]).unwrap();
    let result = tokio::time::timeout(
        std::time::Duration::from_millis(20),
        produce(&PendingSource, &ctx, 3, &encryption),
    )
    .await;
    assert!(result.is_err());
    assert_eq!(temps(dir.path()), 0);
}

#[derive(Clone)]
struct LogCapture(std::sync::Arc<std::sync::Mutex<Vec<u8>>>);
impl Write for LogCapture {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(bytes);
        Ok(bytes.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn debug_logging_contains_sizes_but_no_plaintext_or_identity() {
    use age::secrecy::ExposeSecret;
    use tracing::instrument::WithSubscriber;
    let log = LogCapture(Default::default());
    let writer = log.clone();
    let subscriber = tracing_subscriber::fmt()
        .with_max_level(tracing::Level::DEBUG)
        .with_ansi(false)
        .with_writer(move || writer.clone())
        .finish();
    let dir = tempfile::tempdir().unwrap();
    let ctx = RunContext { temp_dir: dir.path().into(), ..RunContext::default() };
    let identity = age::pq::Identity::generate();
    let encryption = crate::encryption::Encryption::parse(&[identity.to_public().to_string()]).unwrap();
    let source = fake(b"private backup contents");
    produce(&source, &ctx, 3, &encryption).with_subscriber(subscriber).await.unwrap();
    let bytes = log.0.lock().unwrap().clone();
    let text = String::from_utf8(bytes).unwrap();
    assert!(text.contains("artifact produced") && text.contains("bytes_stored"));
    assert!(!text.contains("private backup contents"));
    assert!(!text.contains(identity.to_string().expose_secret()));
}
