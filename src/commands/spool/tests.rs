use super::*;
use crate::clock::FixedClock;
use crate::commands::testutil::config_in;
use crate::storage::{MemoryStorage, ObjectMetadata, StorageError};

fn now() -> jiff::Timestamp {
    "2026-10-15T12:00:00Z".parse().unwrap()
}
fn queued(config: &Config) -> String {
    std::fs::create_dir_all(&config.noark.temp_dir).unwrap();
    let path = config.noark.temp_dir.join("bytes");
    std::fs::write(&path, crate::commands::testutil::age_payload()).unwrap();
    use sha2::Digest;
    let mut artifact = crate::artifact::tests::descriptor();
    artifact.source = "db".into();
    artifact.bytes_stored = crate::commands::testutil::age_payload().len() as u64;
    artifact.sha256 = hex::encode(sha2::Sha256::digest(crate::commands::testutil::age_payload()));
    Spool::configured(config)
        .add_with_artifact(
            &path,
            "db",
            vec!["daily/h/db/k".into()],
            ObjectMetadata::new(),
            now(),
            Some(artifact),
        )
        .unwrap()
        .id
}

#[tokio::test]
async fn local_inspection_creates_nothing_and_verification_preserves_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let clock = FixedClock(now());
    let mut out = Vec::new();
    assert_eq!(
        execute(&config, &SpoolCommand::List { json: true }, &clock, None, &mut out).await.unwrap(),
        ExitCode::Success
    );
    assert!(!config.noark.state_dir.exists());
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["schema_version"], 1);
    assert_eq!(json["entries"], serde_json::json!([]));
    let id = queued(&config);
    let spool = Spool::configured(&config);
    let original = std::fs::read(spool.select_record(&id).unwrap().path.join("entry.json")).unwrap();
    out.clear();
    assert_eq!(
        execute(&config, &SpoolCommand::Verify { id: Some(id.clone()), json: true }, &clock, None, &mut out)
            .await
            .unwrap(),
        ExitCode::Success
    );
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["entries"][0]["integrity"], "verified");
    std::fs::write(spool.data_path(&id).unwrap(), b"broken").unwrap();
    out.clear();
    assert_eq!(
        execute(&config, &SpoolCommand::Verify { id: None, json: false }, &clock, None, &mut out)
            .await
            .unwrap(),
        ExitCode::Incident
    );
    assert!(String::from_utf8(out).unwrap().contains("size_mismatch"));
    assert_eq!(std::fs::read(spool.select_record(&id).unwrap().path.join("entry.json")).unwrap(), original);
    assert!(!RunLock::path_in(&config.noark.state_dir).exists());
    assert!(spool.incidents().unwrap().records.is_empty());
    std::fs::write(spool.dir().join("orphan.zst"), b"keep").unwrap();
    assert_eq!(
        execute(&config, &SpoolCommand::List { json: false }, &clock, None, &mut Vec::new()).await.unwrap(),
        ExitCode::Incident
    );
}

#[tokio::test]
async fn maintenance_mutations_share_lock_and_keep_incident_history() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let id = queued(&config);
    let clock = FixedClock(now());
    let storage = MemoryStorage::new();
    let command = SpoolCommand::Retry { id: id.clone(), allow_expired: false };
    let lock = RunLock::try_acquire(&RunLock::path_in(&config.noark.state_dir)).unwrap().unwrap();
    assert_eq!(
        execute(&config, &command, &clock, Some(&storage), &mut Vec::new()).await.unwrap(),
        ExitCode::SkippedLocked
    );
    assert_eq!(
        execute(&config, &SpoolCommand::List { json: true }, &clock, None, &mut Vec::new()).await.unwrap(),
        ExitCode::Success
    );
    assert!(storage.keys().is_empty());
    drop(lock);
    assert!(execute(&config, &command, &clock, None, &mut Vec::new()).await.is_err());
    storage.set_failure(|_| Some(StorageError::new("down")));
    assert_eq!(
        execute(&config, &command, &clock, Some(&storage), &mut Vec::new()).await.unwrap(),
        ExitCode::UploadSpooled
    );
    storage.clear_failure();
    assert_eq!(
        execute(&config, &command, &clock, Some(&storage), &mut Vec::new()).await.unwrap(),
        ExitCode::Success
    );
    let id = queued(&config);
    assert_eq!(
        execute(&config, &SpoolCommand::Discard { id, confirm: true }, &clock, None, &mut Vec::new())
            .await
            .unwrap(),
        ExitCode::Incident
    );
    let spool = Spool::configured(&config);
    let incident = spool.incidents().unwrap().records.remove(0).id;
    let mut output = Vec::new();
    execute(&config, &SpoolCommand::List { json: false }, &clock, None, &mut output).await.unwrap();
    assert!(String::from_utf8(output).unwrap().contains(&incident));
    assert_eq!(
        execute(&config, &SpoolCommand::Acknowledge { incident }, &clock, None, &mut Vec::new())
            .await
            .unwrap(),
        ExitCode::Success
    );
    assert_eq!(spool.incidents().unwrap().records.len(), 1);
}

#[tokio::test]
async fn inspection_propagates_output_and_invalid_selection_errors() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let clock = FixedClock(now());
    assert!(
        execute(
            &config,
            &SpoolCommand::Verify { id: Some("missing".into()), json: true },
            &clock,
            None,
            &mut Vec::new()
        )
        .await
        .is_err()
    );
    assert!(
        execute(&config, &SpoolCommand::List { json: true }, &clock, None, &mut BrokenWriter).await.is_err()
    );
}

struct BrokenWriter;
impl std::io::Write for BrokenWriter {
    fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
        Err(std::io::ErrorKind::BrokenPipe.into())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

struct LimitedWriter {
    remaining: usize,
}
impl std::io::Write for LimitedWriter {
    fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
        if self.remaining == 0 {
            return Err(std::io::ErrorKind::BrokenPipe.into());
        }
        let n = bytes.len().min(self.remaining);
        self.remaining -= n;
        Ok(n)
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

#[tokio::test]
async fn broken_pipes_on_each_listing_line_preserve_queue_and_incidents() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let id = queued(&config);
    let spool = Spool::configured(&config);
    spool.discard(&id, true, now()).unwrap();
    let kept = queued(&config);
    let clock = FixedClock(now());
    let command = SpoolCommand::List { json: false };
    let mut full = Vec::new();
    execute(&config, &command, &clock, None, &mut full).await.unwrap();
    for (index, _) in full.iter().enumerate().filter(|(_, byte)| **byte == b'\n') {
        assert!(
            execute(&config, &command, &clock, None, &mut LimitedWriter { remaining: index }).await.is_err()
        );
    }
    assert!(spool.data_path(&kept).unwrap().exists());
    assert_eq!(spool.incidents().unwrap().unresolved(), 1);
    let storage = MemoryStorage::new();
    assert!(
        execute(
            &config,
            &SpoolCommand::Retry { id: kept, allow_expired: false },
            &clock,
            Some(&storage),
            &mut BrokenWriter
        )
        .await
        .is_err()
    );
    assert_eq!(storage.keys(), vec!["daily/h/db/k"]);
}

#[tokio::test]
async fn large_listing_reports_truncation_in_human_output() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let spool = Spool::configured(&config);
    std::fs::create_dir_all(spool.dir()).unwrap();
    for n in 0..=scan::MAX_SCAN_ITEMS {
        std::fs::write(spool.dir().join(format!("orphan-{n}")), b"x").unwrap();
    }
    let mut out = Vec::new();
    assert_eq!(
        execute(&config, &SpoolCommand::List { json: false }, &FixedClock(now()), None, &mut out)
            .await
            .unwrap(),
        ExitCode::Incident
    );
    assert!(String::from_utf8(out).unwrap().contains("scan truncated"));
}
