use super::*;
use crate::spool::tests::{add, legacy, now};
use crate::storage::{MemoryStorage, StorageError};

#[tokio::test]
async fn exact_retry_preserves_bytes_and_resolves_expiry_without_running_sources() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let old = add(
        &spool,
        dir.path(),
        "old",
        &["daily/k", "weekly/k"],
        now() - MAX_AGE - SignedDuration::from_secs(1),
    );
    let storage = MemoryStorage::new();
    spool.reconcile(now()).await.unwrap();
    assert!(spool.retry(&old.id, false, &storage, &FixedClock(now())).await.is_err());
    spool.replay(&storage, now()).await.unwrap();
    assert_eq!(spool.incidents().unwrap().unresolved(), 1);
    let pending = add(&spool, dir.path(), "other", &["daily/other"], now());
    let result = spool.retry(&old.id, true, &storage, &FixedClock(now())).await.unwrap();
    assert_eq!(result.succeeded, vec![old.id]);
    assert_eq!(storage.keys(), vec!["daily/k", "weekly/k"]);
    assert!(storage.objects().iter().all(|o| o.bytes == crate::commands::testutil::age_payload()));
    assert_eq!(spool.list().unwrap()[0].id, pending.id);
    assert_eq!(spool.incidents().unwrap().unresolved(), 0);
}

#[tokio::test]
async fn retry_cannot_bypass_corruption_or_destination_and_failure_keeps_pending() {
    let dir = tempfile::tempdir().unwrap();
    let mut spool = Spool::new(dir.path());
    let entry = add(&spool, dir.path(), "db", &["daily/k"], now());
    let storage = MemoryStorage::new();
    spool.destination = Some("changed".into());
    assert!(spool.retry(&entry.id, true, &storage, &FixedClock(now())).await.is_err());
    spool.destination = None;
    storage.set_failure(|_| Some(StorageError::new("denied")));
    let result = spool.retry(&entry.id, true, &storage, &FixedClock(now())).await.unwrap();
    assert_eq!(result.failed, vec![entry.id.clone()]);
    assert_eq!(spool.list().unwrap()[0].attempts, 1);
    std::fs::write(spool.data_path(&entry.id).unwrap(), b"corrupt").unwrap();
    for _ in 0..2 {
        assert_eq!(
            spool.retry(&entry.id, true, &storage, &FixedClock(now())).await.unwrap().quarantined.len(),
            1
        );
    }
    assert!(storage.keys().is_empty());
    assert!(spool.entry_dir("quarantine", &entry.id).unwrap().join("payload").exists());
}

#[tokio::test]
async fn legacy_verify_is_read_only_and_retry_migrates_backup_and_json_report() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    legacy(&spool, "old", false);
    legacy(&spool, "report", true);
    let old_metadata = std::fs::read(spool.sidecar_path("old")).unwrap();
    let old = spool.select_record("old").unwrap();
    spool.verify_record(&old).await.unwrap();
    assert_eq!(std::fs::read(spool.sidecar_path("old")).unwrap(), old_metadata);
    assert!(!spool.dir().join("pending").exists());
    let mut report_json: serde_json::Value =
        serde_json::from_slice(&std::fs::read(spool.sidecar_path("report")).unwrap()).unwrap();
    report_json["metadata"] = serde_json::json!({});
    std::fs::write(spool.sidecar_path("report"), serde_json::to_vec(&report_json).unwrap()).unwrap();
    assert_eq!(spool.verify_record(&spool.select_record("report").unwrap()).await, Err("missing_digest"));
    let storage = MemoryStorage::new();
    for id in ["old", "report"] {
        assert_eq!(spool.retry(id, false, &storage, &FixedClock(now())).await.unwrap().succeeded, vec![id]);
    }
    assert_eq!(storage.keys(), vec!["daily/h/db/old.zst", "runs/h/old.json"]);
}

#[tokio::test]
async fn corrupt_state_and_future_schema_are_untouched_by_retry() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let entry = add(&spool, dir.path(), "db", &["daily/k"], now());
    let storage = MemoryStorage::new();
    std::fs::write(State::path_in(dir.path()), b"invalid").unwrap();
    assert!(spool.retry(&entry.id, true, &storage, &FixedClock(now())).await.is_err());
    assert!(spool.data_path(&entry.id).unwrap().exists());
    let metadata = spool.entry_dir("pending", &entry.id).unwrap().join("entry.json");
    std::fs::write(&metadata, b"{\"schema_version\":99}").unwrap();
    assert!(spool.retry(&entry.id, true, &storage, &FixedClock(now())).await.is_err());
    assert!(spool.discard(&entry.id, true, now()).is_err());
    assert!(metadata.exists());
    assert!(storage.keys().is_empty());
}

#[test]
fn discard_requires_exact_id_and_confirmation_and_records_loss_before_acknowledgement() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let entry = add(&spool, dir.path(), "db", &["daily/k"], now());
    assert!(spool.discard(&entry.id, false, now()).is_err());
    assert!(spool.discard("../outside", true, now()).is_err());
    assert!(spool.discard("unknown", true, now()).is_err());
    assert!(spool.data_path(&entry.id).unwrap().exists());
    spool.discard(&entry.id, true, now()).unwrap();
    assert!(!spool.data_path(&entry.id).unwrap().exists());
    let incident = spool.incidents().unwrap().records.remove(0);
    assert_eq!(incident.reason, "intentional_discard");
    assert_eq!(spool.incidents().unwrap().unresolved(), 1);
    spool.acknowledge(&incident.id).unwrap();
    assert_eq!(spool.incidents().unwrap().unresolved(), 0);
    assert!(spool.acknowledge("unknown").is_err());
    legacy(&spool, "legacy", false);
    spool.discard("legacy", true, now()).unwrap();
    assert!(!spool.dir().join("legacy.zst").exists());
}

#[tokio::test]
async fn discard_does_not_follow_links_or_remove_nested_directories() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let secret = outside.path().join("keep");
    std::fs::write(&secret, b"keep").unwrap();
    let spool = Spool::new(dir.path());
    let entry = add(&spool, dir.path(), "db", &["daily/k"], now());
    let nested = spool.entry_dir("pending", &entry.id).unwrap().join("nested");
    std::fs::create_dir(&nested).unwrap();
    assert!(spool.discard(&entry.id, true, now()).is_err());
    std::fs::remove_dir(nested).unwrap();
    std::fs::remove_file(spool.data_path(&entry.id).unwrap()).unwrap();
    std::os::unix::fs::symlink(&secret, spool.data_path(&entry.id).unwrap()).unwrap();
    assert_eq!(
        spool.verify_record(&spool.select_record(&entry.id).unwrap()).await,
        Err("invalid_queue_entry")
    );
    spool.discard(&entry.id, true, now()).unwrap();
    std::os::unix::fs::symlink(outside.path(), spool.dir().join("pending/link")).unwrap();
    spool.discard("link", true, now()).unwrap();
    assert_eq!(std::fs::read(secret).unwrap(), b"keep");
}

#[test]
fn targeted_maintenance_works_with_large_queue_but_rejects_duplicate_ids() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let entry = add(&spool, dir.path(), "db", &["daily/k"], now());
    for n in 0..scan::MAX_SCAN_ITEMS {
        std::fs::write(spool.dir().join(format!("orphan-{n}")), b"x").unwrap();
    }
    assert!(spool.snapshot().unwrap().truncated);
    assert_eq!(spool.select_record(&entry.id).unwrap().id, entry.id);
    legacy(&spool, &entry.id, false);
    assert!(spool.discard(&entry.id, true, now()).is_err());
    std::fs::remove_file(spool.sidecar_path(&entry.id)).unwrap();
    std::fs::remove_file(spool.dir().join(format!("{}.zst", entry.id))).unwrap();
    spool.discard(&entry.id, true, now()).unwrap();
    assert!(!spool.data_path(&entry.id).unwrap().exists());
    spool.discard("orphan-4", true, now()).unwrap();
    assert!(!spool.dir().join("orphan-4").exists());
}

#[tokio::test]
async fn verification_handles_disappearance_and_time_budget_without_mutation() {
    let dir = tempfile::tempdir().unwrap();
    let mut spool = Spool::new(dir.path());
    legacy(&spool, "old", false);
    let record = spool.select_record("old").unwrap();
    std::fs::remove_file(spool.dir().join("old.zst")).unwrap();
    assert_eq!(spool.verify_record(&record).await, Err("missing_payload"));
    let mut no_metadata = record;
    no_metadata.entry = None;
    assert_eq!(spool.verify_record(&no_metadata).await, Err("missing_metadata"));
    let entry = add(&spool, dir.path(), "db", &["daily/k"], now());
    tokio::time::pause();
    spool.policy.timeout = Duration::from_secs(1);
    let record = spool.select_record(&entry.id).unwrap();
    let verification = spool.verify_record(&record);
    tokio::pin!(verification);
    assert!(futures::poll!(&mut verification).is_pending());
    tokio::time::advance(Duration::from_secs(2)).await;
    assert_eq!(verification.await, Err("verification_timeout"));
    assert!(spool.data_path(&entry.id).unwrap().exists());
}
