use super::*;
use crate::clock::FixedClock;
use crate::commands::testutil::config_in;
use crate::result::{Reason, ReportDelivery};
use crate::storage::{MemoryStorage, ObjectMetadata};

fn at(value: &str) -> Timestamp {
    value.parse().unwrap()
}
fn now() -> Timestamp {
    at("2026-10-15T12:00:00Z")
}
fn record(path: &Path, value: &impl serde::Serialize) {
    crate::durable::replace(path, &serde_json::to_vec(value).unwrap()).unwrap();
}
fn files(path: &Path) -> BTreeMap<std::path::PathBuf, Vec<u8>> {
    let mut out = BTreeMap::new();
    if let Ok(entries) = std::fs::read_dir(path) {
        for entry in entries {
            let path = entry.unwrap().path();
            if path.is_dir() {
                out.extend(files(&path));
            } else {
                out.insert(path.clone(), std::fs::read(path).unwrap());
            }
        }
    }
    out
}

#[test]
fn missing_local_state_is_never_run_without_creating_directories() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let before = files(dir.path());
    let status = observe(&config, &[], &FixedClock(now())).unwrap();
    assert!(status.never_run && status.attention_required);
    assert_eq!(status.running, Some(false));
    assert_eq!(status.state_schema_version, None);
    assert_eq!(status.snapshot_consistency, "best_effort");
    assert_eq!(status.remote_health, "not_checked");
    assert_eq!(status.sources[0].due_now, Tier::ALL);
    assert!(status.sources[0].tiers.values().all(|s| s.last_upload.is_none()));
    assert!(!config.noark.state_dir.exists());
    let mut output = Vec::new();
    assert_eq!(print(&config, &[], &FixedClock(now()), true, &mut output).unwrap(), ExitCode::Success);
    assert_eq!(serde_json::from_slice::<serde_json::Value>(&output).unwrap()["schema_version"], 1);
    assert_eq!(files(dir.path()), before);
    assert!(observe(&config, &["unknown".into()], &FixedClock(now())).is_err());
}

#[tokio::test]
async fn finalized_and_active_results_remain_distinct_and_status_is_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let clock = FixedClock(now());
    crate::commands::run::run_result(&config, &[], &clock, &MemoryStorage::new()).await.unwrap();
    let active = ActiveRun {
        schema_version: 1,
        run_id: "next-run".into(),
        started_at: now(),
        only: vec![],
        progress: None,
    };
    record(&config.noark.state_dir.join(crate::result::ACTIVE_FILE_NAME), &active);
    let lock = RunLock::try_acquire(&RunLock::path_in(&config.noark.state_dir)).unwrap().unwrap();
    let before = files(dir.path());
    let status = observe(&config, &[], &clock).unwrap();
    assert_eq!(status.running, Some(true));
    assert_eq!(status.stale_active_marker, Some(false));
    assert_eq!(status.active_run.unwrap().run_id, "next-run");
    assert_ne!(status.last_result.unwrap().run_id.as_deref(), Some("next-run"));
    assert_eq!(status.sources[0].tiers["daily"].capture_age_seconds, Some(0));
    assert_eq!(status.sources[0].due_now, vec![Tier::Daily]);
    assert_eq!(files(dir.path()), before);
    drop(lock);
    assert_eq!(observe(&config, &[], &clock).unwrap().stale_active_marker, Some(true));
    let mut text = Vec::new();
    assert_eq!(print(&config, &[], &clock, false, &mut text).unwrap(), ExitCode::Success);
    assert!(String::from_utf8(text).unwrap().contains("last finalized"));
}

#[test]
fn old_state_unknown_facts_and_future_timestamps_are_visible_without_migration() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    std::fs::create_dir_all(&config.noark.state_dir).unwrap();
    let source = config.sources[0].name();
    let path = State::path_in(&config.noark.state_dir);
    record(
        &path,
        &serde_json::json!({"sources":{source:{"daily":"2026-10-16T12:00:00Z","weekly":"2026-10-12T03:00:00Z","last_attempt":"2026-10-16T12:00:00Z"}}}),
    );
    let before = files(&config.noark.state_dir);
    let status = observe(&config, &[source.into()], &FixedClock(now())).unwrap();
    assert_eq!(status.state_schema_version, Some(1));
    assert_eq!(status.sources.len(), 1);
    assert!(status.sources[0].clock_anomaly && status.attention_required);
    assert_eq!(status.sources[0].tiers["daily"].capture_age_seconds, None);
    let weekly = status.sources[0].tiers["weekly"].last_upload.as_ref().unwrap();
    assert!(weekly.key.is_none() && weekly.uploaded_at.is_none());
    assert_eq!(files(&config.noark.state_dir), before);
    assert!(!path.with_extension("json.pre-v2").exists());
}

#[tokio::test]
async fn queue_status_counts_all_classes_and_never_hashes_payloads() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let spool = Spool::configured(&config);
    let bytes = dir.path().join("bytes");
    std::fs::write(&bytes, b"payload").unwrap();
    let mut artifact = crate::artifact::tests::descriptor();
    artifact.source = "db".into();
    artifact.bytes_stored = 7;
    use sha2::Digest;
    artifact.sha256 = hex::encode(sha2::Sha256::digest(b"payload"));
    let pending = spool
        .add_with_artifact(
            &bytes,
            "db",
            vec!["daily/h/db/k".into()],
            ObjectMetadata::new(),
            now(),
            Some(artifact),
        )
        .unwrap();
    std::fs::write(spool.data_path(&pending.id).unwrap(), b"changed").unwrap();
    std::fs::write(&bytes, b"{}").unwrap();
    let report = spool
        .add(
            &bytes,
            "run_report",
            vec!["runs/h/k".into()],
            ObjectMetadata::new(),
            now() - jiff::SignedDuration::from_hours(200),
        )
        .unwrap();
    spool.retry(&report.id, false, &MemoryStorage::new(), &FixedClock(now())).await.unwrap_err();
    // Quarantine only the old report without giving normal replay the altered backup.
    let pending_dir = spool.select_record(&pending.id).unwrap().path;
    let held = dir.path().join("held");
    std::fs::rename(&pending_dir, &held).unwrap();
    spool.replay(&MemoryStorage::new(), now()).await.unwrap();
    std::fs::rename(held, pending_dir).unwrap();
    std::fs::create_dir(spool.dir().join("staging/unfinished")).unwrap();
    std::fs::write(spool.dir().join("orphan.zst"), b"keep").unwrap();
    let before = files(dir.path());
    let status = observe(&config, &[], &FixedClock(now())).unwrap();
    assert_eq!(
        (status.queue.pending, status.queue.quarantine, status.queue.staging, status.queue.orphans),
        (1, 1, 1, 1)
    );
    assert_eq!(status.queue.reports, 1);
    assert_eq!(status.queue.policy_actions["manual_review"], 1);
    assert_eq!(status.queue.oldest_known_pending_capture_at, Some(now()));
    assert_eq!(status.queue.incidents.unresolved(), 1);
    assert_eq!(status.queue.malformed, 2); // Same-size corruption is deliberately not hashed.
    let mut out = Vec::new();
    assert_eq!(print(&config, &[], &FixedClock(now()), false, &mut out).unwrap(), ExitCode::Success);
    assert!(String::from_utf8(out).unwrap().contains("incident"));
    assert_eq!(files(dir.path()), before);
}

#[test]
fn corrupt_unsupported_and_unreadable_local_records_fail_the_query() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    std::fs::create_dir_all(&config.noark.state_dir).unwrap();
    for name in [crate::result::ACTIVE_FILE_NAME, crate::result::FILE_NAME] {
        let path = config.noark.state_dir.join(name);
        for bytes in [b"invalid".as_slice(), b"{\"schema_version\":99}", b"{\"schema_version\":1}"] {
            std::fs::write(&path, bytes).unwrap();
            assert!(observe(&config, &[], &FixedClock(now())).is_err());
        }
        std::fs::remove_file(&path).unwrap();
        std::fs::create_dir(&path).unwrap();
        assert!(observe(&config, &[], &FixedClock(now())).is_err());
        std::fs::remove_dir(path).unwrap();
    }
    record(&State::path_in(&config.noark.state_dir), &serde_json::json!({"schema_version":99}));
    assert!(observe(&config, &[], &FixedClock(now())).is_err());
}

#[tokio::test]
async fn historical_diagnostics_are_omitted_and_additive_fields_remain_compatible() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let mut result =
        crate::commands::run::run_result(&config, &[], &FixedClock(now()), &MemoryStorage::new())
            .await
            .unwrap();
    let sentinel = "MOCK_PASSWORD=never-echo-this";
    let work = result.work.as_mut().unwrap();
    work.sources[0].error = Some(sentinel.into());
    work.sources[0].uploads[0].error = Some(sentinel.into());
    let mut old = serde_json::to_value(&result).unwrap();
    old["work"].as_object_mut().unwrap().remove("incidents");
    old["work"]["spool_replay"].as_object_mut().unwrap().remove("events");
    old["work"]["spool_replay"].as_object_mut().unwrap().remove("quarantined");
    let path = config.noark.state_dir.join(crate::result::FILE_NAME);
    record(&path, &old);
    let status = observe(&config, &[], &FixedClock(now())).unwrap();
    assert!(!serde_json::to_string(&status).unwrap().contains(sentinel));
    assert!(status.last_result.unwrap().work.unwrap().incidents.is_empty());
    old["work"]["schema_version"] = 99.into();
    record(&path, &old);
    assert!(observe(&config, &[], &FixedClock(now())).is_err());
    let early = InvocationResult::early(ExitCode::Config, Reason::SetupFailed);
    record(&path, &early);
    assert!(observe(&config, &[], &FixedClock(now())).unwrap().attention_required);
    assert_eq!(early.report_delivery, ReportDelivery::NotAttempted);
}

#[test]
fn schedules_use_declared_timezone_and_utc_tier_boundaries() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path(), "");
    config.noark.schedule_timezone = "Europe/Stockholm".into();
    config.noark.schedule = "30 2 * * *".into();
    assert_eq!(next_attempt(&config, at("2026-03-29T00:00:00Z")), Some(at("2026-03-29T01:00:00Z"))); // Gap shifts to first real instant.
    assert_eq!(next_attempt(&config, at("2026-10-25T00:00:00Z")), Some(at("2026-10-25T00:30:00Z")));
    assert_eq!(next_attempt(&config, at("2026-10-25T00:30:00Z")), Some(at("2026-10-26T01:30:00Z"))); // Fixed-time fold runs once.
    config.noark.schedule = "*/30 * * * *".into();
    assert_eq!(next_attempt(&config, at("2026-10-25T00:30:00Z")), Some(at("2026-10-25T01:00:00Z"))); // Intervals include both folds.
    config.noark.schedule_timezone = "UTC".into();
    config.noark.schedule = "0 0 1 * MON".into();
    assert_eq!(next_attempt(&config, at("2026-10-02T00:00:00Z")), Some(at("2026-10-05T00:00:00Z"))); // DOM/DOW OR.
    config.noark.schedule = "0 0 * * *".into();
    config.tiers.monthly = crate::config::MonthlyTier::On(31);
    std::fs::create_dir_all(&config.noark.state_dir).unwrap();
    let mut state = State::default();
    state.sources.entry(config.sources[0].name().into()).or_default().monthly =
        Some(at("2026-01-31T00:00:00Z"));
    state.save(&State::path_in(&config.noark.state_dir)).unwrap();
    let status = observe(&config, &[], &FixedClock(at("2026-02-27T23:59:00Z"))).unwrap();
    assert!(!status.sources[0].due_now.contains(&Tier::Monthly));
    assert!(status.sources[0].due_at_next_attempt.as_ref().unwrap().contains(&Tier::Monthly));
    config.noark.schedule = "0 0 31 2 *".into();
    assert_eq!(next_attempt(&config, now()), None);
    config.noark.schedule = "invalid".into();
    assert_eq!(next_attempt(&config, now()), None);
    config.noark.schedule = "0 0 * * *".into();
    config.noark.schedule_timezone = "Unknown/Place".into();
    assert_eq!(next_attempt(&config, now()), None);
}

#[tokio::test]
async fn output_failures_propagate_without_rewriting_status_records() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let clock = FixedClock(now());
    crate::commands::run::run_result(&config, &[], &clock, &MemoryStorage::new()).await.unwrap();
    let active = ActiveRun {
        schema_version: 1,
        run_id: "interrupted".into(),
        started_at: now(),
        only: vec![],
        progress: Some(crate::progress::Progress::new("interrupted", None).snapshot(now(), None)),
    };
    record(&config.noark.state_dir.join(crate::result::ACTIVE_FILE_NAME), &active);
    let mut text = Vec::new();
    print(&config, &[], &clock, false, &mut text).unwrap();
    assert!(String::from_utf8(text).unwrap().contains(": between phases -, stored_bytes=unknown"));
    let spool = Spool::configured(&config);
    let path = dir.path().join("discard");
    std::fs::write(&path, b"bytes").unwrap();
    let entry = spool.add(&path, "db", vec![], ObjectMetadata::new(), now()).unwrap();
    spool.discard(&entry.id, true, now()).unwrap();
    let before = files(dir.path());
    for json in [false, true] {
        let mut succeeded = false;
        for n in 0..2000 {
            match print(&config, &[], &clock, json, &mut crate::commands::testutil::FailAfter::new(n)) {
                Ok(code) => {
                    assert_eq!(code, ExitCode::Success);
                    succeeded = true;
                    break;
                }
                Err(error) => assert!(error.to_string().contains("output closed")),
            }
        }
        assert!(succeeded);
    }
    assert_eq!(files(dir.path()), before);
}

#[test]
fn oldest_pending_facts_do_not_invent_legacy_capture_and_unknown_lock_stays_unknown() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let spool = Spool::configured(&config);
    let bytes = dir.path().join("bytes");
    for hours in [0, 3] {
        std::fs::write(&bytes, b"bytes").unwrap();
        let mut descriptor = crate::artifact::tests::descriptor();
        descriptor.source = "db".into();
        descriptor.bytes_stored = 5;
        descriptor.captured_at = now() - jiff::SignedDuration::from_hours(hours);
        spool
            .add_with_artifact(
                &bytes,
                "db",
                vec!["daily/k".into()],
                ObjectMetadata::new(),
                descriptor.captured_at,
                Some(descriptor),
            )
            .unwrap();
    }
    std::fs::write(spool.dir().join("legacy.json"), br#"{"id":"legacy","source":"db","keys":["daily/old"],"metadata":{},"created_at":"2026-10-14T00:00:00Z","attempts":0}"#).unwrap();
    std::fs::write(spool.dir().join("legacy.zst"), b"legacy").unwrap();
    std::fs::create_dir(RunLock::path_in(&config.noark.state_dir)).unwrap();
    let status = observe(&config, &[], &FixedClock(now())).unwrap();
    assert_eq!(status.running, None);
    assert_eq!(status.queue.oldest_pending_created_at, Some(at("2026-10-14T00:00:00Z")));
    assert_eq!(status.queue.oldest_known_pending_capture_at, Some(at("2026-10-15T09:00:00Z")));
    assert_eq!(status.queue.pending, 3);
    let mut out = Vec::new();
    print(&config, &[], &FixedClock(now()), false, &mut out).unwrap();
    assert!(String::from_utf8(out).unwrap().contains("running=unknown"));
}
