use super::*;
use crate::commands::testutil::age_payload;
use crate::storage::{MemoryStorage, StorageError};

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

#[tokio::test]
async fn insufficient_transfer_budget_preserves_every_key_without_sending() {
    struct Budgeted;
    #[async_trait::async_trait]
    impl Storage for Budgeted {
        fn minimum_transfer_time(&self, bytes: u64) -> Option<Duration> {
            assert_eq!(bytes, 2 * age_payload().len() as u64);
            Some(Duration::from_secs(100))
        }
        async fn put_file(&self, _: &str, _: &ObjectMetadata, _: &Path) -> Result<(), StorageError> {
            panic!("must not send")
        }
        async fn put_bytes(&self, _: &str, _: &ObjectMetadata, _: Vec<u8>) -> Result<(), StorageError> {
            panic!("must not send")
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut spool = Spool::new(dir.path());
    spool.policy.timeout = Duration::from_secs(1);
    let entry = add(&spool, dir.path(), "db", &["daily/k", "weekly/k"], now());
    let report = spool.replay(&Budgeted, now()).await.unwrap();
    assert_eq!(report.failed, vec![entry.id.clone()]);
    assert_eq!(report.events.len(), 2);
    assert!(report.events.iter().all(|event| event.reason.as_deref() == Some("insufficient_upload_budget")));
    let remaining = spool.list().unwrap();
    assert_eq!(remaining[0].keys, entry.keys);
    assert_eq!(remaining[0].last_error.as_deref(), Some("insufficient_upload_budget"));
    assert_eq!(std::fs::read(spool.data_path(&entry.id).unwrap()).unwrap(), age_payload());
}
pub(super) fn now() -> Timestamp {
    ts("2026-10-15T12:00:00Z")
}
fn artifact(dir: &Path, name: &str) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, age_payload()).unwrap();
    path
}
pub(super) fn add(spool: &Spool, dir: &Path, source: &str, keys: &[&str], at: Timestamp) -> SpoolEntry {
    spool
        .add(
            &artifact(dir, source),
            source,
            keys.iter().map(|s| (*s).into()).collect(),
            ObjectMetadata::new(),
            at,
        )
        .unwrap()
}
pub(super) fn legacy(spool: &Spool, id: &str, report: bool) {
    std::fs::create_dir_all(spool.dir()).unwrap();
    let bytes = if report { b"{\"schema_version\":1}".as_slice() } else { age_payload() };
    let json = serde_json::json!({"id":id, "source": if report {"run_report"} else {"db"},
        "keys": [if report {"runs/h/old.json"} else {"daily/h/db/old.zst"}],
        "metadata": {"noark-sha256": hex::encode(Sha256::digest(bytes))},
        "attempts":2,"created_at":"2026-10-15T11:00:00Z"});
    std::fs::write(spool.sidecar_path(id), serde_json::to_vec(&json).unwrap()).unwrap();
    std::fs::write(spool.dir().join(format!("{id}.zst")), bytes).unwrap();
}

#[tokio::test]
async fn durable_queue_preserves_each_remaining_key_and_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    assert_eq!(spool.dir(), dir.path().join("spool"));
    assert_eq!(spool.status().unwrap(), SpoolStatus::default());
    let first = add(&spool, dir.path(), "first", &["daily/k1", "weekly/k1"], now());
    let second = add(
        &spool,
        dir.path(),
        "second",
        &["daily/k2"],
        now().checked_add(SignedDuration::from_secs(1)).unwrap(),
    );
    assert_ne!(first.id, second.id);
    assert!(!dir.path().join("first").exists());
    assert_eq!(spool.list().unwrap(), vec![first.clone(), second.clone()]);
    assert_eq!(spool.status().unwrap().entries, 2);
    let storage = MemoryStorage::new();
    storage.set_failure(|key| key.starts_with("weekly/").then(|| StorageError::new("down")));
    let report =
        spool.replay(&storage, now().checked_add(SignedDuration::from_secs(2)).unwrap()).await.unwrap();
    assert_eq!(report.succeeded, vec![second.id]);
    assert_eq!(report.failed, vec![first.id.clone()]);
    assert_eq!(storage.keys(), vec!["daily/k1", "daily/k2"]);
    assert_eq!(spool.list().unwrap()[0].keys, vec!["weekly/k1"]);
    assert_eq!(spool.list().unwrap()[0].attempts, 1);
    storage.clear_failure();
    let report = spool.replay(&storage, now()).await.unwrap();
    assert_eq!(report.succeeded, vec![first.id]);
    assert!(spool.list().unwrap().is_empty());
    assert!(storage.objects().iter().all(|o| o.bytes == age_payload()));
    assert_eq!(spool.status().unwrap().entries, 0);
}

#[tokio::test]
async fn expired_exhausted_missing_and_corrupt_entries_are_preserved() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let old = add(&spool, dir.path(), "old", &["daily/old"], ts("2026-10-01T00:00:00Z"));
    let mut tired = add(&spool, dir.path(), "tired", &["daily/tired"], now());
    tired.attempts = MAX_ATTEMPTS;
    spool.save(&tired).unwrap();
    let missing = add(&spool, dir.path(), "missing", &["daily/missing"], now());
    std::fs::remove_file(spool.data_path(&missing.id).unwrap()).unwrap();
    let corrupt = add(&spool, dir.path(), "corrupt", &["daily/corrupt"], now());
    std::fs::write(spool.data_path(&corrupt.id).unwrap(), b"bad--bytes").unwrap();
    let storage = MemoryStorage::new();
    let report = spool.replay(&storage, now()).await.unwrap();
    assert_eq!(report.quarantined.len(), 4);
    assert!(report.abandoned.is_empty() && storage.keys().is_empty());
    assert_eq!(spool.incidents().unwrap().unresolved(), 4);
    for id in [old.id, tired.id, missing.id, corrupt.id] {
        assert!(spool.entry_dir("quarantine", &id).unwrap().exists());
    }
    assert!(spool.list().unwrap().is_empty());
    assert_eq!(spool.replay(&storage, now()).await.unwrap().quarantined.len(), 0);
    assert_eq!(spool.incidents().unwrap().unresolved(), 4);
}

#[tokio::test]
async fn age_boundary_disabled_limits_and_clock_anomalies() {
    let dir = tempfile::tempdir().unwrap();
    let mut spool = Spool::new(dir.path());
    let edge = add(&spool, dir.path(), "edge", &["daily/edge"], now());
    let storage = MemoryStorage::new();
    assert_eq!(
        spool.replay(&storage, now().checked_add(MAX_AGE).unwrap()).await.unwrap().succeeded,
        vec![edge.id]
    );
    spool.policy.max_age = None;
    spool.policy.max_attempts = None;
    let mut future = add(&spool, dir.path(), "future", &["daily/future"], now());
    future.attempts = 100;
    spool.save(&future).unwrap();
    assert!(spool.ineligible(&future, now().checked_add(MAX_AGE * 2).unwrap()).is_none());
    assert_eq!(spool.replay(&storage, ts("2026-01-01T00:00:00Z")).await.unwrap().succeeded.len(), 1);
    assert_eq!(spool.incidents().unwrap().records[0].reason, "clock_moved_backwards");
}

#[tokio::test]
async fn migration_preserves_legacy_bytes_keys_attempts_and_report_baseline() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    legacy(&spool, "old", false);
    legacy(&spool, "report", true);
    let bytes = std::fs::read(spool.dir().join("old.zst")).unwrap();
    assert_eq!(spool.list().unwrap().len(), 2);
    spool.reconcile(now()).await.unwrap();
    let entries = spool.list().unwrap();
    assert_eq!(entries.len(), 2);
    assert!(entries.iter().all(|e| e.schema_version == 2 && e.destination_assumed && e.attempts == 2));
    assert_eq!(std::fs::read(spool.data_path("old").unwrap()).unwrap(), bytes);
    assert!(!spool.sidecar_path("old").exists());
    assert!(entries.iter().find(|e| e.id == "report").unwrap().migration_baseline);
    let storage = MemoryStorage::new();
    assert_eq!(spool.replay(&storage, now()).await.unwrap().succeeded.len(), 2);
    assert_eq!(storage.objects()[0].key, "daily/h/db/old.zst");
    assert_eq!(storage.objects()[0].bytes, bytes);
}

#[tokio::test]
async fn staged_complete_entries_recover_and_incomplete_ones_quarantine() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let ready = add(&spool, dir.path(), "ready", &["daily/ready"], now());
    let pending = spool.entry_dir("pending", &ready.id).unwrap();
    let staging = spool.entry_dir("staging", &ready.id).unwrap();
    std::fs::rename(pending, staging).unwrap();
    let partial = spool.begin().unwrap();
    std::fs::write(partial.path().join("payload"), b"incomplete").unwrap();
    let partial_path = partial.dir.keep();
    let report = spool.replay(&MemoryStorage::new(), now()).await.unwrap();
    assert_eq!(report.succeeded, vec![ready.id]);
    assert_eq!(report.quarantined.len(), 1);
    assert!(!partial_path.exists());
    let abandoned = spool.begin().unwrap();
    let path = abandoned.path().to_owned();
    drop(abandoned);
    assert!(!path.exists());
}

#[tokio::test]
async fn legacy_migration_recovers_ownership_between_metadata_and_payload_rename() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    legacy(&spool, "old", false);
    spool.reconcile(now()).await.unwrap();
    let entry = spool.list().unwrap().remove(0);
    let pending = spool.entry_dir("pending", "old").unwrap();
    let staging = spool.entry_dir("staging", "old").unwrap();
    std::fs::rename(pending, &staging).unwrap();
    legacy(&spool, "old", false);
    std::fs::remove_file(staging.join("payload")).unwrap();
    spool.reconcile(now()).await.unwrap();
    assert_eq!(spool.list().unwrap(), vec![entry]);
    assert!(!spool.sidecar_path("old").exists());
    assert!(!spool.dir().join("old.zst").exists());
}

#[tokio::test]
async fn unknown_formats_and_orphans_are_visible_without_remote_uploads() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    spool.initialize().unwrap();
    std::fs::write(spool.dir().join("future.json"), br#"{"schema_version":99}"#).unwrap();
    std::fs::write(spool.dir().join("future.zst"), b"future").unwrap();
    std::fs::write(spool.dir().join("orphan.zst"), b"orphan").unwrap();
    std::fs::write(spool.dir().join("bad.json"), b"not JSON").unwrap();
    std::fs::write(spool.dir().join("bad.zst"), b"bad").unwrap();
    let storage = MemoryStorage::new();
    let report = spool.replay(&storage, now()).await.unwrap();
    assert_eq!(report.quarantined.len(), 2);
    assert!(spool.dir().join("future.json").exists());
    assert_eq!(std::fs::read(spool.dir().join("future.zst")).unwrap(), b"future");
    assert!(storage.keys().is_empty());
    assert_eq!(spool.incidents().unwrap().unresolved(), 3);
}

#[tokio::test]
async fn changed_destination_does_not_rebind_backlog() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = crate::commands::testutil::config_in(dir.path(), "");
    let first = Spool::configured(&config);
    let entry = add(&first, dir.path(), "db", &["daily/h/db/key"], now());
    config.storage.bucket = "different".into();
    let next = Spool::configured(&config);
    let storage = MemoryStorage::new();
    assert_eq!(next.ineligible(&entry, now()), Some("destination_changed"));
    assert_eq!(next.replay(&storage, now()).await.unwrap().quarantined.len(), 1);
    assert!(storage.keys().is_empty());
}

#[test]
fn copies_are_verified_and_original_remains_until_promotion() {
    let dir = tempfile::tempdir().unwrap();
    let from = artifact(dir.path(), "from");
    let to = dir.path().join("to");
    let exdev = |_: &Path, _: &Path| Err(io::ErrorKind::CrossesDevices.into());
    assert!(move_into_with(&exdev, &from, &to).unwrap());
    assert!(from.exists() && to.exists());
    let denied = |_: &Path, _: &Path| Err(io::ErrorKind::PermissionDenied.into());
    assert!(move_into_with(&denied, &from, &dir.path().join("absent")).is_err());
    assert!(!dir.path().join("absent").exists());
    assert!(!move_into(&from, &dir.path().join("renamed")).unwrap());
    assert!(!from.exists());
}

#[test]
fn unsafe_and_unusable_queue_paths_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    assert!(spool.data_path("../outside").is_err());
    std::fs::write(spool.dir(), b"file").unwrap();
    assert!(spool.begin().is_err());
    assert!(spool.list().is_err());
    assert!(spool.status().is_err());
    std::fs::remove_file(spool.dir()).unwrap();
    spool.initialize().unwrap();
    assert!(spool.remove("missing").is_ok());
    let source = dir.path().join("link");
    std::os::unix::fs::symlink(dir.path(), &source).unwrap();
    assert!(spool.add(&source, "db", vec![], ObjectMetadata::new(), now()).is_err());
    assert!(spool.add(&dir.path().join("missing"), "db", vec![], ObjectMetadata::new(), now()).is_err());
}

#[tokio::test]
async fn replay_records_each_tier_with_original_capture_time() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let mut descriptor = crate::artifact::tests::descriptor();
    descriptor.source = "db".into();
    descriptor.captured_at = ts("2026-10-01T00:00:00Z");
    let path = artifact(dir.path(), "bytes");
    let (size, sha) = digest_file(&path).unwrap();
    descriptor.bytes_stored = size;
    descriptor.sha256 = sha;
    let entry = spool
        .add_with_artifact(
            &path,
            "db",
            vec!["daily/h/db/old.zst".into(), "weekly/h/db/old.zst".into()],
            ObjectMetadata::new(),
            now(),
            Some(descriptor.clone()),
        )
        .unwrap();
    let state_path = State::path_in(dir.path());
    let mut state = State::default();
    let newer = LastRun {
        at: now(),
        key: "daily/h/db/new.zst".into(),
        bytes: size,
        sha256: "new".into(),
        artifact: None,
    };
    state.record_upload("db", Tier::Daily, &newer, now());
    state.save(&state_path).unwrap();
    let storage = MemoryStorage::new();
    let report = spool.replay(&storage, now()).await.unwrap();
    assert_eq!(report.succeeded, vec![entry.id]);
    assert_eq!(report.events.len(), 2);
    let state = State::load(&state_path).unwrap();
    assert_eq!(state.source("db").daily, Some(now()));
    assert_eq!(state.source("db").weekly, Some(descriptor.captured_at));
    assert_eq!(state.source("db").uploads["weekly"].uploaded_at, Some(now()));
    assert_eq!(state.source("db").uploads["weekly"].artifact, Some(descriptor));
}

#[tokio::test]
async fn acknowledged_payload_survives_local_state_failure_and_can_replay() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let data = artifact(dir.path(), "bytes");
    let entry = spool
        .add(
            &data,
            "db",
            vec!["daily/h/db/old.zst".into()],
            ObjectMetadata::new().with("noark-started-at", now().to_string()),
            now(),
        )
        .unwrap();
    let state_path = State::path_in(dir.path());
    std::fs::create_dir(&state_path).unwrap();
    let storage = MemoryStorage::new();
    assert!(
        spool
            .deliver(
                entry.clone(),
                &storage,
                &FixedClock(now()),
                &mut State::default(),
                &state_path,
                tokio::time::Instant::now() + Duration::from_secs(5),
                false
            )
            .await
            .is_err()
    );
    assert_eq!(storage.keys().len(), 1, "remote acknowledgement preceded the injected local failure");
    assert_eq!(spool.list().unwrap()[0].keys, entry.keys);
    assert!(spool.data_path(&entry.id).unwrap().exists());
    std::fs::remove_dir(&state_path).unwrap();
    spool.replay(&storage, now()).await.unwrap();
    assert_eq!(storage.keys().len(), 2, "at-least-once delivery to the original key");
    assert_eq!(State::load(&state_path).unwrap().source("db").daily, Some(now()));
}

fn fail_once(spool: &mut Spool, at: CommitPoint) {
    use std::sync::atomic::{AtomicBool, Ordering};
    let fired = AtomicBool::new(false);
    spool.fault = Some(std::sync::Arc::new(move |point| {
        if point == at && !fired.swap(true, Ordering::SeqCst) {
            Err(io::Error::other("injected interruption"))
        } else {
            Ok(())
        }
    }));
}

#[tokio::test]
async fn interruption_at_each_production_commit_point_preserves_complete_bytes() {
    for point in [CommitPoint::PayloadSynced, CommitPoint::MetadataSynced, CommitPoint::Promoted] {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = Spool::new(dir.path());
        fail_once(&mut spool, point);
        assert!(
            spool
                .add(
                    &artifact(dir.path(), "bytes"),
                    "db",
                    vec!["daily/k".into()],
                    ObjectMetadata::new(),
                    now()
                )
                .is_err()
        );
        let storage = MemoryStorage::new();
        let report = Spool::new(dir.path()).replay(&storage, now()).await.unwrap();
        if point == CommitPoint::PayloadSynced {
            assert!(storage.keys().is_empty());
            assert_eq!(report.quarantined.len(), 1);
            let path = spool.entry_dir("quarantine", &report.quarantined[0]).unwrap().join("payload");
            assert_eq!(std::fs::read(path).unwrap(), age_payload());
        } else {
            assert_eq!(storage.objects()[0].bytes, age_payload());
        }
    }
}

#[tokio::test]
async fn interruption_at_each_acknowledgement_and_cleanup_point_is_recoverable() {
    for point in [
        CommitPoint::StateSaved,
        CommitPoint::KeyRemoved,
        CommitPoint::Delivered,
        CommitPoint::PayloadRemoved,
    ] {
        let dir = tempfile::tempdir().unwrap();
        let mut spool = Spool::new(dir.path());
        let entry = spool
            .add(
                &artifact(dir.path(), "bytes"),
                "db",
                vec!["daily/h/db/key".into()],
                ObjectMetadata::new().with("noark-started-at", now().to_string()),
                now(),
            )
            .unwrap();
        fail_once(&mut spool, point);
        let storage = MemoryStorage::new();
        let state_path = State::path_in(dir.path());
        assert!(
            spool
                .deliver(
                    entry.clone(),
                    &storage,
                    &FixedClock(now()),
                    &mut State::default(),
                    &state_path,
                    tokio::time::Instant::now() + Duration::from_secs(10),
                    false
                )
                .await
                .is_err()
        );
        let restarted = Spool::new(dir.path());
        restarted.replay(&storage, now()).await.unwrap();
        assert!(restarted.list().unwrap().is_empty());
        assert_eq!(restarted.incidents().unwrap().unresolved(), 0);
        assert_eq!(storage.keys().len(), if point == CommitPoint::StateSaved { 2 } else { 1 });
        assert_eq!(State::load(&state_path).unwrap().source("db").daily, Some(now()));
    }
}

impl Spool {
    pub(crate) fn set_test_fault(
        &mut self,
        hook: impl Fn(CommitPoint) -> io::Result<()> + Send + Sync + 'static,
    ) {
        self.fault = Some(std::sync::Arc::new(hook));
    }
}

#[tokio::test]
async fn ambiguous_migration_duplicates_are_all_preserved_and_never_uploaded() {
    for staged in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        legacy(&spool, "duplicate", false);
        spool.reconcile(now()).await.unwrap();
        if staged {
            std::fs::rename(
                spool.entry_dir("pending", "duplicate").unwrap(),
                spool.entry_dir("staging", "duplicate").unwrap(),
            )
            .unwrap();
        }
        legacy(&spool, "duplicate", false);
        let storage = MemoryStorage::new();
        let report = spool.replay(&storage, now()).await.unwrap();
        assert_eq!(report.quarantined.len(), 2);
        assert!(storage.keys().is_empty());
        for id in report.quarantined {
            let bytes = std::fs::read(spool.entry_dir("quarantine", &id).unwrap().join("payload")).unwrap();
            assert_eq!(bytes, age_payload());
        }
    }
}

#[tokio::test]
async fn delivered_cleanup_resolves_incidents_after_restart() {
    let dir = tempfile::tempdir().unwrap();
    let mut spool = Spool::new(dir.path());
    let entry = add(&spool, dir.path(), "db", &["daily/k"], now());
    spool.incident(&entry.id, "expired", now()).unwrap();
    fail_once(&mut spool, CommitPoint::Delivered);
    let storage = MemoryStorage::new();
    assert!(
        spool
            .deliver(
                entry,
                &storage,
                &FixedClock(now()),
                &mut State::default(),
                &State::path_in(dir.path()),
                tokio::time::Instant::now() + Duration::from_secs(10),
                false
            )
            .await
            .is_err()
    );
    assert_eq!(spool.incidents().unwrap().unresolved(), 1);
    Spool::new(dir.path()).replay(&storage, now()).await.unwrap();
    assert_eq!(spool.incidents().unwrap().unresolved(), 0);
    assert_eq!(storage.keys().len(), 1);
}

#[tokio::test]
async fn interrupted_quarantine_intent_is_never_replayed() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let mut entry = add(&spool, dir.path(), "db", &["daily/k"], now());
    entry.phase = Phase::Quarantined;
    entry.last_error = Some("expired".into());
    spool.save(&entry).unwrap();
    let storage = MemoryStorage::new();
    assert_eq!(spool.replay(&storage, now()).await.unwrap().quarantined.len(), 1);
    assert!(storage.keys().is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn cross_device_promotion_removes_original_only_after_commit() {
    let dir = tempfile::tempdir().unwrap();
    let other = tempfile::tempdir_in("/dev/shm").unwrap();
    assert_ne!(std::fs::metadata(dir.path()).unwrap().dev(), std::fs::metadata(other.path()).unwrap().dev());
    let spool = Spool::new(dir.path());
    let original = artifact(other.path(), "bytes");
    let entry = spool.add(&original, "db", vec!["daily/k".into()], ObjectMetadata::new(), now()).unwrap();
    assert!(!original.exists());
    assert_eq!(std::fs::read(spool.data_path(&entry.id).unwrap()).unwrap(), age_payload());
}

#[test]
fn copy_corruption_and_permission_errors_preserve_original() {
    let dir = tempfile::tempdir().unwrap();
    let source = artifact(dir.path(), "source");
    let target = dir.path().join("target");
    assert!(copy_verified(&source, &target, &|path| Ok((9, path.to_string_lossy().into_owned()))).is_err());
    assert_eq!(std::fs::read(source).unwrap(), age_payload());
    let public = dir.path().join("public");
    std::fs::create_dir(&public).unwrap();
    std::fs::set_permissions(&public, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(secure_dir_with(&public, &|_, _| Err(io::ErrorKind::PermissionDenied.into())).is_err());
    secure_dir(&public).unwrap();
    assert_eq!(std::fs::metadata(&public).unwrap().permissions().mode() & 0o777, 0o700);
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&public, &link).unwrap();
    assert!(secure_dir(&link).is_err());
    assert!(remove_if_present(&public).is_err());
    let spool = Spool::new(dir.path());
    std::fs::create_dir(spool.dir()).unwrap();
    std::fs::write(spool.dir().join("pending"), b"wrong type").unwrap();
    assert!(spool.remove("id").is_err());
}

#[tokio::test]
async fn streaming_verification_bounds_growth_failures_and_cancellation() {
    let hash = hex::encode(Sha256::digest(b"abc"));
    assert_eq!(verify_stream(&mut b"abcd".as_slice(), 3, &hash).await, Err("size_mismatch"));
    assert_eq!(verify_stream(&mut b"ab".as_slice(), 3, &hash).await, Err("hash_mismatch"));
    struct Broken;
    impl tokio::io::AsyncRead for Broken {
        fn poll_read(
            self: std::pin::Pin<&mut Self>,
            _: &mut std::task::Context<'_>,
            _: &mut tokio::io::ReadBuf<'_>,
        ) -> std::task::Poll<io::Result<()>> {
            std::task::Poll::Ready(Err(io::ErrorKind::PermissionDenied.into()))
        }
    }
    assert_eq!(verify_stream(&mut Broken, 3, &hash).await, Err("unreadable_payload"));
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let entry = add(&spool, dir.path(), "db", &["daily/k"], now());
    assert_eq!(spool.verify_entry(&entry, dir.path()).await, Err("unsafe_payload"));
    let storage = MemoryStorage::new();
    let result = spool
        .deliver(
            entry,
            &storage,
            &FixedClock(now()),
            &mut State::default(),
            &State::path_in(dir.path()),
            tokio::time::Instant::now() - Duration::from_secs(1),
            false,
        )
        .await
        .unwrap();
    assert_eq!(result.failed.len(), 1);
    assert!(storage.keys().is_empty());
    assert_eq!(spool.list().unwrap().len(), 1);
}

#[tokio::test]
async fn repeated_orphans_and_legacy_corruption_never_replace_preserved_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    spool.initialize().unwrap();
    for byte in [1, 2, 3] {
        std::fs::write(spool.dir().join("same.zst"), [byte]).unwrap();
        assert_eq!(spool.reconcile(now()).await.unwrap().len(), 1);
    }
    let mut preserved = spool
        .snapshot()
        .unwrap()
        .records
        .into_iter()
        .map(|r| std::fs::read(r.path.join("payload")).unwrap()[0])
        .collect::<Vec<_>>();
    preserved.sort();
    assert_eq!(preserved, vec![1, 2, 3]);
    legacy(&spool, "missing", false);
    std::fs::remove_file(spool.dir().join("missing.zst")).unwrap();
    legacy(&spool, "array", true);
    std::fs::write(spool.dir().join("array.zst"), b"[]").unwrap();
    legacy(&spool, "syntax", true);
    std::fs::write(spool.dir().join("syntax.zst"), b"{").unwrap();
    assert_eq!(spool.reconcile(now()).await.unwrap().len(), 3);
}

#[tokio::test]
async fn pending_migration_removes_lingering_sidecar_and_unknown_directory_schema_quarantines() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    legacy(&spool, "old", false);
    let old = std::fs::read(spool.sidecar_path("old")).unwrap();
    spool.reconcile(now()).await.unwrap();
    std::fs::write(spool.sidecar_path("old"), old).unwrap();
    assert!(spool.reconcile(now()).await.unwrap().is_empty());
    assert!(!spool.sidecar_path("old").exists());
    let mut entry = spool.list().unwrap().remove(0);
    entry.schema_version = 0;
    spool.save(&entry).unwrap();
    assert_eq!(spool.reconcile(now()).await.unwrap().len(), 1);
    assert!(spool.list().unwrap().is_empty());
}

#[tokio::test]
async fn incomplete_migration_and_staging_never_produce_an_upload() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    legacy(&spool, "old", false);
    spool.reconcile(now()).await.unwrap();
    let pending = spool.entry_dir("pending", "old").unwrap();
    let stage = spool.entry_dir("staging", "old").unwrap();
    std::fs::rename(pending, &stage).unwrap();
    std::fs::remove_file(stage.join("payload")).unwrap();
    assert_eq!(spool.reconcile(now()).await.unwrap().len(), 1);
    let storage = MemoryStorage::new();
    assert!(spool.replay(&storage, now()).await.unwrap().succeeded.is_empty());
    assert!(storage.keys().is_empty());
}

#[tokio::test]
async fn duplicate_directory_copies_and_invalid_migration_marker_are_ambiguous() {
    for legacy_metadata in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let spool = Spool::new(dir.path());
        let entry = add(&spool, dir.path(), "db", &["daily/k"], now());
        let pending = spool.entry_dir("pending", &entry.id).unwrap();
        if legacy_metadata {
            std::fs::write(spool.sidecar_path(&entry.id), b"{}").unwrap();
        } else {
            let stage = spool.entry_dir("staging", &entry.id).unwrap();
            secure_dir(&stage).unwrap();
            save_at(&stage, &entry).unwrap();
            std::fs::write(stage.join("payload"), age_payload()).unwrap();
            assert!(spool.promote_directory(&stage, &entry).is_err());
        }
        assert_eq!(spool.reconcile(now()).await.unwrap().len(), 2);
        assert!(!pending.exists());
    }
}

#[tokio::test]
async fn migration_io_failures_leave_the_legacy_copy_intact() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    legacy(&spool, "old", false);
    spool.initialize().unwrap();
    let staging = spool.dir().join("staging");
    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o500)).unwrap();
    assert!(spool.reconcile(now()).await.is_err());
    assert_eq!(std::fs::read(spool.dir().join("old.zst")).unwrap(), age_payload());
    std::fs::set_permissions(&staging, std::fs::Permissions::from_mode(0o700)).unwrap();
    spool.reconcile(now()).await.unwrap();
    assert_eq!(spool.list().unwrap().len(), 1);
}

#[tokio::test]
async fn direct_migration_refuses_existing_destination() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    legacy(&spool, "old", false);
    let record = spool.snapshot().unwrap().records.remove(0);
    spool.initialize().unwrap();
    secure_dir(&spool.entry_dir("staging", "old").unwrap()).unwrap();
    assert_eq!(spool.migrate(&record).await, Err("duplicate_entry"));
    assert_eq!(std::fs::read(spool.dir().join("old.zst")).unwrap(), age_payload());
}

#[tokio::test]
async fn invalid_source_state_blocks_replay_without_removing_payload() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let entry = add(&spool, dir.path(), "db", &["daily/k"], now());
    std::fs::write(State::path_in(dir.path()), b"invalid").unwrap();
    let storage = MemoryStorage::new();
    assert!(spool.replay(&storage, now()).await.is_err());
    assert!(storage.keys().is_empty());
    assert!(spool.data_path(&entry.id).unwrap().exists());
}

fn save_at(dir: &Path, entry: &SpoolEntry) -> io::Result<()> {
    crate::durable::replace(&dir.join("entry.json"), &serde_json::to_vec_pretty(entry).unwrap())
}
