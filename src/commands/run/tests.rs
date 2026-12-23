use super::*;
use crate::clock::FixedClock;
use crate::commands::testutil::config_in;
use crate::state::LastRun;
use crate::storage::{MemoryStorage, StorageError};

async fn run(
    config: &Config,
    only: &[String],
    clock: &dyn Clock,
    storage: &dyn Storage,
) -> anyhow::Result<ExitCode> {
    run_with_id(config, only, clock, storage, |now| Ok(key_timestamp(now))).await
}

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

/// Every run report uploaded so far, oldest first.
fn reports(storage: &MemoryStorage) -> Vec<serde_json::Value> {
    storage
        .objects()
        .iter()
        .filter(|o| o.key.starts_with("runs/"))
        .map(|o| serde_json::from_slice(&o.bytes).unwrap())
        .collect()
}

/// The report waiting in the spool (its payload, not the sidecar).
fn spooled_report(config: &Config) -> serde_json::Value {
    let spool = Spool::new(&config.noark.state_dir);
    let entry =
        spool.list().unwrap().into_iter().find(|e| e.keys[0].starts_with("runs/")).expect("spooled report");
    let path = spool.data_path(&entry.id).unwrap();
    serde_json::from_slice(&std::fs::read(path).unwrap()).unwrap()
}

#[tokio::test]
async fn first_run_uploads_all_tiers_state_and_manifest() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let storage = MemoryStorage::new();
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    let exit = run(&config, &[], &clock, &storage).await.unwrap();
    assert_eq!(exit, ExitCode::Success);
    assert_eq!(
        storage.keys(),
        vec![
            "daily/app1/uploads/2026-09-11T031542Z.tar.zst.age",
            "weekly/app1/uploads/2026-09-11T031542Z.tar.zst.age",
            "monthly/app1/uploads/2026-09-11T031542Z.tar.zst.age",
            "manifest/app1/manifest.json",
            "runs/app1/2026-09-11T031542Z.json",
        ]
    );
    let objects = storage.objects();
    assert_eq!(objects[0].bytes, objects[2].bytes, "same bytes to every tier");
    assert_eq!(objects[0].metadata.get("noark-source-type"), Some("files"));
    let sha = objects[0].metadata.get("noark-sha256").unwrap();
    assert_eq!(sha.len(), 64);
    let manifest: serde_json::Value = serde_json::from_slice(&objects[3].bytes).unwrap();
    assert_eq!(manifest["sources"][0]["last_run"]["sha256"], sha);
    assert_eq!(objects[3].metadata.get("noark-host"), Some("app1"));
    assert_eq!(objects[0].metadata.get("noark-compression"), Some("zstd-3"));
    assert_eq!(objects[0].metadata.get("noark-started-at"), Some("2026-09-11T03:15:42Z"));
    assert!(objects[0].metadata.get("noark-dump-ms").unwrap().parse::<u64>().is_ok());

    let report = &reports(&storage)[0];
    assert_eq!(report["schema_version"], 2);
    assert_eq!(report["host"], "app1");
    assert_eq!(report["run_id"], "2026-09-11T031542Z");
    assert_eq!(report["schedule"], "15 3 * * *");
    assert_eq!(report["started_at"], "2026-09-11T03:15:42Z");
    assert_eq!(report["finished_at"], "2026-09-11T03:15:42Z", "the test clock does not advance");
    assert!(report["duration_ms"].is_u64());
    assert_eq!(report["work_exit_code"], 0);
    assert_eq!(report["work_outcome"], "success");
    assert_eq!(report["manifest_uploaded"], true);
    assert_eq!(report["spool_replay"]["uploaded"], 0);
    let source = &report["sources"][0];
    assert_eq!(source["name"], "uploads");
    assert_eq!(source["type"], "files");
    assert_eq!(source["status"], "uploaded");
    assert_eq!(source["tiers"], serde_json::json!(["daily", "weekly", "monthly"]));
    assert_eq!(source["artifact"]["sha256"], sha);
    assert_eq!(source["artifact"]["bytes_stored"], objects[0].bytes.len());
    assert!(crate::encryption::post_quantum_header(&objects[0].bytes[..]));
    assert_eq!(objects[0].metadata.get("noark-encryption"), Some("age"));
    assert_eq!(
        objects[0].metadata.get("noark-recipients").map(String::from),
        Some(config.encryption.info().recipients.join(","))
    );
    assert!(
        source["artifact"]["bytes_uncompressed"].as_u64().unwrap()
            > source["artifact"]["bytes_compressed"].as_u64().unwrap()
    );
    assert_eq!(source["artifact"]["compression"], serde_json::json!({"method": "zstd", "level": 3}));
    assert_eq!(source["artifact"]["encrypted"], true);
    assert!(source["dump_compress_ms"].is_u64() && source["upload_ms"].is_u64());
    assert_eq!(source["uploads"].as_array().unwrap().len(), 3);
    assert_eq!(source["uploads"][1]["tier"], "weekly");
    assert_eq!(source["uploads"][1]["key"], "weekly/app1/uploads/2026-09-11T031542Z.tar.zst.age");
    assert_eq!(source["uploads"][1]["status"], "ok");

    let state = State::load(&State::path_in(&config.noark.state_dir)).unwrap();
    let s = state.source("uploads");
    assert!(s.daily.is_some() && s.weekly.is_some() && s.monthly.is_some());
    assert_eq!(s.last.unwrap().key, "daily/app1/uploads/2026-09-11T031542Z.tar.zst.age");
    // Temp dir is clean and the lock is released.
    assert_eq!(std::fs::read_dir(&config.noark.temp_dir).unwrap().count(), 0);
    assert!(RunLock::try_acquire(&RunLock::path_in(&config.noark.state_dir)).unwrap().is_some());

    // Second run the same day: daily only, manifest refreshed.
    let clock = FixedClock(ts("2026-09-11T22:00:00Z"));
    let exit = run(&config, &[], &clock, &storage).await.unwrap();
    assert_eq!(exit, ExitCode::Success);
    let keys = storage.keys();
    assert_eq!(keys.len(), 8);
    assert_eq!(keys[5], "daily/app1/uploads/2026-09-11T220000Z.tar.zst.age");
    assert_eq!(keys[6], "manifest/app1/manifest.json");
    assert_eq!(keys[7], "runs/app1/2026-09-11T220000Z.json");
    assert_eq!(reports(&storage)[1]["sources"][0]["tiers"], serde_json::json!(["daily"]));
}

#[tokio::test]
async fn only_filters_and_nothing_due_skips() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(
        dir.path(),
        &format!(
            "[[source]]\nname = \"second\"\ntype = \"files\"\npaths = [\"{}\"]\n",
            dir.path().join("data").display()
        ),
    );
    let storage = MemoryStorage::new();
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    let exit = run(&config, &["second".into()], &clock, &storage).await.unwrap();
    assert_eq!(exit, ExitCode::Success);
    assert!(
        storage
            .keys()
            .iter()
            .all(|k| k.contains("/second/") || k.starts_with("manifest/") || k.starts_with("runs/"))
    );
    assert_eq!(reports(&storage)[0]["only"], serde_json::json!(["second"]));
    assert_eq!(reports(&storage)[0]["sources"].as_array().unwrap().len(), 1);
    assert!(run(&config, &["nope".into()], &clock, &storage).await.is_err());

    // Daily off, monthly already done: nothing due, no backup and no manifest,
    // but the run still reports that it happened.
    let mut config = config;
    config.tiers.daily = false;
    config.tiers.weekly = crate::config::WeeklyTier::Off;
    let mut state = State::default();
    for name in ["uploads", "second"] {
        state.record(
            name,
            &[Tier::Monthly],
            clock.0,
            LastRun { at: clock.0, key: "k".into(), bytes: 1, sha256: "s".into(), artifact: None },
        );
    }
    state.save(&State::path_in(&config.noark.state_dir)).unwrap();
    let before = storage.keys().len();
    let exit = run(&config, &[], &clock, &storage).await.unwrap();
    assert_eq!(exit, ExitCode::Success);
    assert_eq!(storage.keys().len(), before + 1);
    assert!(storage.keys().last().unwrap().starts_with("runs/"));
    let report = reports(&storage).pop().unwrap();
    assert_eq!(report["work_outcome"], "success");
    assert!(report["manifest_uploaded"].is_null());
    assert_eq!(report["sources"][0]["status"], "not_due");
    assert_eq!(report["sources"][1]["status"], "not_due");
    assert!(report["sources"][0]["artifact"].is_null());
}

#[tokio::test]
async fn upload_failure_spools_and_replays_next_run() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let storage = MemoryStorage::new();
    storage.set_failure(|k| {
        (!k.starts_with("daily/") && !k.starts_with("runs/"))
            .then(|| StorageError::with_status("denied", 403))
    });
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    let exit = run(&config, &[], &clock, &storage).await.unwrap();
    assert_eq!(exit, ExitCode::UploadSpooled);
    assert_eq!(
        storage.keys(),
        vec!["daily/app1/uploads/2026-09-11T031542Z.tar.zst.age", "runs/app1/2026-09-11T031542Z.json"],
        "the manifest was refused, the report got through"
    );
    let report = &reports(&storage)[0];
    assert_eq!(report["work_exit_code"], 3);
    assert_eq!(report["work_outcome"], "upload_spooled");
    assert_eq!(report["manifest_uploaded"], false);
    let source = &report["sources"][0];
    assert_eq!(source["status"], "spooled");
    assert_eq!(source["uploads"][0]["status"], "ok");
    assert_eq!(source["uploads"][1]["status"], "failed");
    assert!(source["uploads"][1]["error"].as_str().unwrap().contains("upload_failed"));
    assert_eq!(source["uploads"][2]["status"], "not_attempted");
    assert_eq!(source["uploads"][2]["duration_ms"], 0);
    let spool = Spool::new(&config.noark.state_dir);
    let entries = spool.list().unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(
        entries[0].keys,
        vec![
            "weekly/app1/uploads/2026-09-11T031542Z.tar.zst.age",
            "monthly/app1/uploads/2026-09-11T031542Z.tar.zst.age"
        ]
    );
    let source_state = State::load(&State::path_in(&config.noark.state_dir)).unwrap().source("uploads");
    assert_eq!(source_state.daily, Some(clock.0));
    assert!(source_state.weekly.is_none());
    assert_eq!(
        source_state.uploads["daily"].key.as_deref(),
        Some("daily/app1/uploads/2026-09-11T031542Z.tar.zst.age")
    );
    assert_eq!(std::fs::read_dir(&config.noark.temp_dir).unwrap().count(), 0, "temp dir clean");

    // Next run: replay succeeds, then the regular backup runs (weekly and
    // monthly are still due because the state was never updated).
    storage.clear_failure();
    let clock = FixedClock(ts("2026-09-12T03:15:42Z"));
    let exit = run(&config, &[], &clock, &storage).await.unwrap();
    assert_eq!(exit, ExitCode::Success);
    let keys = storage.keys();
    assert_eq!(keys[2], "weekly/app1/uploads/2026-09-11T031542Z.tar.zst.age");
    assert_eq!(keys[3], "monthly/app1/uploads/2026-09-11T031542Z.tar.zst.age");
    assert_eq!(keys[4], "daily/app1/uploads/2026-09-12T031542Z.tar.zst.age");
    assert!(keys[keys.len() - 2].starts_with("manifest/"));
    assert!(keys.last().unwrap().starts_with("runs/"));
    assert!(spool.list().unwrap().is_empty());
    let replayed = &reports(&storage)[1]["spool_replay"];
    assert_eq!(replayed["uploaded"], 1);
    assert_eq!(replayed["failed"], 0);

    // Sunday: a new weekly period; the weekly PUT fails and is spooled.
    storage.set_failure(|k| k.starts_with("weekly/").then(|| StorageError::new("down")));
    let clock = FixedClock(ts("2026-09-13T03:15:42Z"));
    assert_eq!(run(&config, &[], &clock, &storage).await.unwrap(), ExitCode::UploadSpooled);
    assert_eq!(spool.list().unwrap().len(), 1);
    // Monday: the replay fails again (attempt counted) and, because the
    // state never saw a weekly for this period, a fresh weekly is spooled too.
    let clock = FixedClock(ts("2026-09-14T03:15:42Z"));
    assert_eq!(run(&config, &[], &clock, &storage).await.unwrap(), ExitCode::UploadSpooled);
    let entries = spool.list().unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[0].attempts, 1);
    assert_eq!(entries[1].attempts, 0);
}

#[tokio::test]
async fn manifest_failure_is_reported() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let storage = MemoryStorage::new();
    storage.set_failure(|k| k.starts_with("manifest/").then(|| StorageError::new("down")));
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    assert_eq!(run(&config, &[], &clock, &storage).await.unwrap(), ExitCode::UploadSpooled);
    assert_eq!(storage.keys().len(), 4, "three tiers and the report");
    let report = &reports(&storage)[0];
    assert_eq!(report["manifest_uploaded"], false);
    assert_eq!(report["work_exit_code"], 3);
    assert_eq!(report["sources"][0]["status"], "uploaded");
}

#[tokio::test]
async fn a_report_that_cannot_be_uploaded_is_spooled_and_arrives_with_the_next_run() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let storage = MemoryStorage::new();
    storage.set_failure(|k| k.starts_with("runs/").then(|| StorageError::new("down")));
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    assert_eq!(run(&config, &[], &clock, &storage).await.unwrap(), ExitCode::UploadSpooled);
    assert!(reports(&storage).is_empty());
    // The spooled copy knows the run ended with exit code 3 because of itself.
    let spooled = spooled_report(&config);
    assert_eq!(spooled["work_exit_code"], 0);
    assert_eq!(spooled["work_outcome"], "success");
    assert_eq!(spooled["sources"][0]["status"], "uploaded");
    assert_eq!(std::fs::read_dir(&config.noark.temp_dir).unwrap().count(), 0, "temp dir clean");

    storage.clear_failure();
    let clock = FixedClock(ts("2026-09-12T03:15:42Z"));
    assert_eq!(run(&config, &[], &clock, &storage).await.unwrap(), ExitCode::Success);
    let late: Vec<String> = storage.keys().into_iter().filter(|k| k.starts_with("runs/")).collect();
    assert_eq!(late, vec!["runs/app1/2026-09-11T031542Z.json", "runs/app1/2026-09-12T031542Z.json"]);
    assert_eq!(reports(&storage)[0], spooled, "delivered byte for byte");
}

#[tokio::test]
async fn source_failure_gives_exit_2_and_continues() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(
        dir.path(),
        "[[source]]\nname = \"db\"\ntype = \"postgres\"\ndsn = \"postgresql://u@h/db\"\npg_dump = \"/nonexistent/pg_dump\"\n",
    );
    let storage = MemoryStorage::new();
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    assert_eq!(run(&config, &[], &clock, &storage).await.unwrap(), ExitCode::SourceFailed);
    // The files source still ran and the manifest was written.
    assert!(storage.keys().iter().any(|k| k.starts_with("daily/app1/uploads/")));
    assert!(storage.keys().iter().any(|k| k.starts_with("manifest/")));
    let objects = storage.objects();
    let manifest = objects.iter().find(|o| o.key.starts_with("manifest/")).unwrap();
    let manifest: serde_json::Value = serde_json::from_slice(&manifest.bytes).unwrap();
    assert!(manifest["sources"][1]["last_run"].is_null());
    // The failure is visible from outside.
    let report = &reports(&storage)[0];
    assert_eq!(report["work_exit_code"], 2);
    assert_eq!(report["work_outcome"], "source_failed");
    assert_eq!(report["sources"][0]["status"], "uploaded");
    let failed = &report["sources"][1];
    assert_eq!(failed["status"], "failed");
    assert!(failed["error"].as_str().unwrap().contains("cannot start source tool"), "{failed}");
    assert!(failed["dump_compress_ms"].is_u64());
    assert!(failed["artifact"].is_null());
    assert_eq!(failed["uploads"].as_array().unwrap().len(), 0);
}

#[tokio::test]
async fn timeout_is_a_source_failure() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(
        dir.path(),
        "[[source]]\nname = \"slow\"\ntype = \"postgres\"\ndsn = \"postgresql://u@h/db\"\npg_dump = \"SLOW\"\n",
    );
    let slow = dir.path().join("slow.sh");
    std::fs::write(&slow, "#!/bin/sh\nif [ \"$1\" = --version ]; then echo v; exit 0; fi\nsleep 5\n")
        .unwrap();
    crate::sources::tests::set_executable(&slow);
    if let crate::config::SourceConfig::Postgres(p) = &mut config.sources[1] {
        p.pg_dump = slow.to_string_lossy().into_owned();
    }
    config.noark.upload_timeout = "1s".parse().unwrap();
    let storage = MemoryStorage::new();
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    let started = std::time::Instant::now();
    assert_eq!(run(&config, &["slow".into()], &clock, &storage).await.unwrap(), ExitCode::SourceFailed);
    assert!(started.elapsed() < Duration::from_secs(4), "pg_dump was killed with the timeout");
    let report = &reports(&storage)[0];
    assert!(report["sources"][0]["error"].as_str().unwrap().contains("timed out"));
    assert!(report["sources"][0]["dump_compress_ms"].as_u64().unwrap() >= 900);
    assert_eq!(std::fs::read_dir(&config.noark.temp_dir).unwrap().count(), 0);
}

#[tokio::test(start_paused = true)]
async fn slow_upload_hits_the_deadline_and_spools() {
    struct SlowStorage;
    #[async_trait::async_trait]
    impl Storage for SlowStorage {
        async fn put_file(
            &self,
            _: &str,
            _: &ObjectMetadata,
            _: &std::path::Path,
        ) -> Result<(), StorageError> {
            tokio::time::sleep(Duration::from_secs(10)).await;
            Ok(())
        }
        async fn put_bytes(&self, _: &str, _: &ObjectMetadata, _: Vec<u8>) -> Result<(), StorageError> {
            Ok(())
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path(), "");
    config.noark.upload_timeout = "1s".parse().unwrap();
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    let exit = run(&config, &[], &clock, &SlowStorage).await.unwrap();
    assert_eq!(exit, ExitCode::UploadSpooled);
    let spool = Spool::new(&config.noark.state_dir);
    let entries = spool.list().unwrap();
    assert_eq!(entries.len(), 2, "the artifact and the report");
    let artifact = entries.iter().find(|e| e.keys[0].starts_with("daily/")).unwrap();
    assert_eq!(artifact.keys.len(), 3, "no tier made it");
    // Nothing reached the bucket, so the report was spooled without trying.
    let report = spooled_report(&config);
    assert_eq!(report["work_exit_code"], 3);
    assert_eq!(report["sources"][0]["uploads"][0]["status"], "timed_out");
    assert_eq!(report["sources"][0]["uploads"][1]["status"], "not_attempted");
}

#[tokio::test]
async fn lock_held_is_explicitly_skipped() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    prepare_dirs(&config).unwrap();
    let _held = RunLock::try_acquire(&RunLock::path_in(&config.noark.state_dir)).unwrap().unwrap();
    let storage = MemoryStorage::new();
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    assert_eq!(run(&config, &[], &clock, &storage).await.unwrap(), ExitCode::SkippedLocked);
    assert!(storage.keys().is_empty());
}

#[tokio::test]
async fn io_problems_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let storage = MemoryStorage::new();
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    // Corrupt state file.
    prepare_dirs(&config).unwrap();
    std::fs::write(State::path_in(&config.noark.state_dir), "{bad").unwrap();
    assert_eq!(run(&config, &[], &clock, &storage).await.unwrap(), ExitCode::Config);
    std::fs::remove_file(State::path_in(&config.noark.state_dir)).unwrap();
    // A file where the spool dir should be.
    std::fs::write(config.noark.state_dir.join("spool"), b"x").unwrap();
    assert_eq!(run(&config, &[], &clock, &storage).await.unwrap(), ExitCode::Config);
    // Unwritable state dir.
    let mut config = config;
    config.noark.state_dir = dir.path().join("data").join("a.txt");
    assert!(run(&config, &[], &clock, &storage).await.is_err());
}

#[tokio::test]
async fn spool_add_failure_is_a_source_error() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    prepare_dirs(&config).unwrap();
    let storage = MemoryStorage::new();
    storage.set_failure(|_| Some(StorageError::new("down")));
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    // Spool directory exists but is a read-only directory: create_dir_all is fine, the move fails.
    let spool_dir = config.noark.state_dir.join("spool");
    std::fs::create_dir_all(&spool_dir).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&spool_dir, std::fs::Permissions::from_mode(0o500)).unwrap();
    let exit = run(&config, &[], &clock, &storage).await.unwrap();
    std::fs::set_permissions(&spool_dir, std::fs::Permissions::from_mode(0o700)).unwrap();
    if crate::sources::tests::is_root() {
        assert_eq!(exit, ExitCode::UploadSpooled);
    } else {
        assert_eq!(exit, ExitCode::Config);
        assert_eq!(std::fs::read_dir(&config.noark.temp_dir).unwrap().count(), 0, "artifact removed");
    }
}

#[tokio::test]
async fn dry_run_prints_keys_without_uploading() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(
        dir.path(),
        "[[source]]\nname = \"db\"\ntype = \"postgres\"\ndsn = \"postgresql://u@h/db\"\npg_dump = \"/nonexistent/pg_dump\"\n",
    );
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    let mut out = Vec::new();
    let exit = dry_run(&config, &[], &clock, &mut out).await.unwrap();
    assert_eq!(exit, ExitCode::SourceFailed);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("dry run at 2026-09-11T03:15:42Z for host app1"), "{text}");
    assert!(text.contains("uploads (files): ok [builtin] 1 files, 1 other entries"), "{text}");
    assert!(text.contains("  would write daily/app1/uploads/2026-09-11T031542Z-PREVIEW.tar.zst"), "{text}");
    assert!(text.contains("  would write monthly/app1/uploads/2026-09-11T031542Z-PREVIEW.tar.zst"), "{text}");
    assert!(text.contains("db (postgres): FAILED: cannot start source tool"), "{text}");
    assert!(text.contains("  would write daily/app1/db/2026-09-11T031542Z-PREVIEW.pgdump.zst"), "{text}");
    assert!(!dir.path().join("state").exists(), "dry run writes nothing");

    // With state saying everything is done today and daily off: nothing due.
    let mut config = config;
    config.tiers.daily = false;
    prepare_dirs(&config).unwrap();
    let mut state = State::default();
    state.record(
        "uploads",
        &[Tier::Weekly, Tier::Monthly],
        clock.0,
        LastRun { at: clock.0, key: "k".into(), bytes: 1, sha256: "s".into(), artifact: None },
    );
    state.save(&State::path_in(&config.noark.state_dir)).unwrap();
    let mut out = Vec::new();
    let exit = dry_run(&config, &["uploads".into()], &clock, &mut out).await.unwrap();
    assert_eq!(exit, ExitCode::Success);
    assert!(String::from_utf8(out).unwrap().contains("  nothing due"));
    assert!(dry_run(&config, &["nope".into()], &clock, &mut Vec::new()).await.is_err());
}

#[tokio::test]
async fn dry_run_output_failures_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    let mut successes = 0;
    for allowed in 0..400 {
        let mut out = crate::commands::testutil::FailAfter::new(allowed);
        match dry_run(&config, &[], &clock, &mut out).await {
            Ok(_) => {
                successes += 1;
                break;
            }
            Err(e) => assert!(e.to_string().contains("output closed"), "{e}"),
        }
    }
    assert_eq!(successes, 1);
}

#[tokio::test]
async fn encrypted_tiers_and_replay_preserve_ciphertext_and_original_recipients() {
    use crate::encryption::Encryption;
    use sha2::{Digest, Sha256};
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path(), "");
    let identities: Vec<_> = (0..8).map(|_| age::pq::Identity::generate()).collect();
    config.encryption =
        Encryption::parse(&identities.iter().map(|i| i.to_public().to_string()).collect::<Vec<_>>()).unwrap();
    let original = config.encryption.info().clone();
    let storage = MemoryStorage::new();
    storage.set_failure(|key| key.starts_with("weekly/").then(|| StorageError::new("offline")));
    let clock = FixedClock(ts("2026-10-15T12:00:00Z"));
    assert_eq!(run(&config, &[], &clock, &storage).await.unwrap(), ExitCode::UploadSpooled);
    let first = storage.objects()[0].clone();
    assert!(first.key.ends_with(".tar.zst.age"));
    assert!(first.bytes.starts_with(b"age-encryption.org/v1\n"));
    assert_eq!(first.metadata.get("noark-sha256").unwrap(), hex::encode(Sha256::digest(&first.bytes)));
    assert_eq!(first.metadata.get("noark-recipients").unwrap(), original.recipients.join(","));
    assert!(first.metadata.iter().map(|(k, v)| k.len() + v.len()).sum::<usize>() < 2048);
    let spool = Spool::new(&config.noark.state_dir);
    let entry = spool.list().unwrap().into_iter().find(|e| e.source == "uploads").unwrap();
    let descriptor = entry.artifact.as_ref().unwrap();
    assert!(descriptor.encrypted);
    assert_eq!(descriptor.encryption.as_ref(), Some(&original));
    assert_eq!(descriptor.bytes_stored, first.bytes.len() as u64);
    assert_eq!(reports(&storage)[0]["sources"][0]["artifact"], serde_json::to_value(descriptor).unwrap());
    let bytes = std::fs::read(spool.data_path(&entry.id).unwrap()).unwrap();
    assert_eq!(bytes, first.bytes);
    // Rotation affects only fresh artifacts. Replacing every recipient must
    // preserve pending ciphertext, keys, metadata and identity.
    config.encryption = crate::commands::testutil::encryption();
    storage.clear_failure();
    let next = FixedClock(ts("2026-10-16T12:00:00Z"));
    assert_eq!(run(&config, &[], &next, &storage).await.unwrap(), ExitCode::Success);
    for key in &entry.keys {
        let replay = storage.objects().into_iter().find(|o| &o.key == key).unwrap();
        assert_eq!(replay.bytes, first.bytes);
        assert_eq!(replay.metadata, first.metadata);
    }
    assert!(spool.list().unwrap().is_empty());
    assert!(storage.keys().iter().any(|k| k.ends_with("2026-10-16T120000Z.tar.zst.age")));
}

#[tokio::test]
async fn a_queued_backup_that_is_not_post_quantum_is_quarantined_not_uploaded() {
    use crate::storage::ObjectMetadata;
    // As an older noark would have left it: plain zstd, or classical age.
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let spool = Spool::configured(&config);
    let legacy = dir.path().join("legacy.tar.zst");
    std::fs::write(&legacy, zstd::encode_all(&b"plaintext backup"[..], 3).unwrap()).unwrap();
    let key = "daily/app1/uploads/2026-10-14T120000Z.tar.zst".to_string();
    spool
        .add(&legacy, "uploads", vec![key.clone()], ObjectMetadata::new(), ts("2026-10-14T12:00:00Z"))
        .unwrap();
    let storage = MemoryStorage::new();
    run(&config, &[], &FixedClock(ts("2026-10-15T12:00:00Z")), &storage).await.unwrap();
    assert!(!storage.keys().contains(&key), "{:?}", storage.keys());
    assert!(
        storage.keys().iter().all(|k| k.ends_with(".age") || k.ends_with(".json")),
        "{:?}",
        storage.keys()
    );
    let quarantine = std::fs::read_dir(spool.dir().join("quarantine")).unwrap();
    assert_eq!(quarantine.count(), 1);
    let reasons: Vec<_> = spool.incidents().unwrap().records.into_iter().map(|i| i.reason).collect();
    assert_eq!(reasons, ["not_post_quantum"]);
}

#[tokio::test]
async fn repeated_real_runs_have_unique_ids_and_entropy_failure_writes_nothing() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let storage = MemoryStorage::new();
    let clock = FixedClock(ts("2026-10-15T12:00:00Z"));
    assert!(
        run_with_id(&config, &[], &clock, &storage, |_| Err(std::io::Error::other("entropy unavailable")))
            .await
            .is_err()
    );
    assert!(storage.keys().is_empty());
    super::run(&config, &[], &clock, &storage).await.unwrap();
    super::run(&config, &[], &clock, &storage).await.unwrap();
    let reports = reports(&storage);
    assert_ne!(reports[0]["run_id"], reports[1]["run_id"]);
    for report in reports {
        let id = report["run_id"].as_str().unwrap();
        assert_eq!(id.len(), 51);
        let source = &report["sources"][0];
        assert_eq!(source["artifact"]["run_id"], id);
        assert!(source["uploads"][0]["key"].as_str().unwrap().contains(id));
    }
}

fn final_result(config: &Config) -> InvocationResult {
    serde_json::from_slice(&std::fs::read(config.noark.state_dir.join(crate::result::FILE_NAME)).unwrap())
        .unwrap()
}

#[tokio::test]
async fn final_results_distinguish_report_delivery_scope_no_work_and_busy_lock() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path(), "");
    let storage = MemoryStorage::new();
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    let result = run_result(&config, &[], &clock, &storage).await.unwrap();
    assert!(result.backup_complete && result.full_backup_complete && result.local_result_saved);
    assert_eq!(result.report_delivery, ReportDelivery::Uploaded);
    assert_eq!(final_result(&config).run_id, result.run_id);
    assert!(!config.noark.state_dir.join(crate::result::ACTIVE_FILE_NAME).exists());
    let held = RunLock::try_acquire(&RunLock::path_in(&config.noark.state_dir)).unwrap().unwrap();
    let skipped = run_result(&config, &[], &clock, &storage).await.unwrap();
    assert_eq!(skipped.code(), ExitCode::SkippedLocked);
    assert!(!skipped.full_backup_complete && !skipped.local_result_saved);
    assert_eq!(final_result(&config).run_id, result.run_id);
    drop(held);
    let partial = run_result(&config, &["uploads".into()], &clock, &storage).await.unwrap();
    assert!(partial.backup_complete && !partial.full_backup_complete);
    config.tiers.daily = false;
    let idle = run_result(&config, &[], &clock, &storage).await.unwrap();
    assert_eq!(idle.work_outcome, crate::result::WorkOutcome::NotDue);
    assert!(!idle.backup_complete && !idle.full_backup_complete);
    config.tiers.daily = true;
    storage.set_failure(|key| key.starts_with("runs/").then(|| StorageError::new("down")));
    let pending = run_result(&config, &[], &clock, &storage).await.unwrap();
    assert!(pending.full_backup_complete);
    assert_eq!(pending.code(), ExitCode::UploadSpooled);
    assert_eq!(pending.report_delivery, ReportDelivery::Spooled);
    assert!(pending.reasons.contains(&Reason::ReportPending));
    assert_eq!(pending.work.as_ref().unwrap().work_exit_code, 0);
}

#[tokio::test]
async fn active_and_final_record_write_failures_are_visible() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    prepare_dirs(&config).unwrap();
    let active = config.noark.state_dir.join(crate::result::ACTIVE_FILE_NAME);
    std::fs::create_dir(&active).unwrap();
    let storage = MemoryStorage::new();
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    let result = run_result(&config, &[], &clock, &storage).await.unwrap();
    assert_eq!(result.code(), ExitCode::Config);
    assert!(result.local_result_saved && result.run_id.is_some());
    assert!(storage.keys().is_empty());
    std::fs::remove_dir(active).unwrap();
    let final_path = config.noark.state_dir.join(crate::result::FILE_NAME);
    std::fs::remove_file(&final_path).unwrap();
    std::fs::create_dir(&final_path).unwrap();
    let result = run_result(&config, &[], &clock, &storage).await.unwrap();
    assert_eq!(result.code(), ExitCode::Config);
    assert!(!result.local_result_saved);
    assert!(result.reasons.contains(&Reason::LocalResultUnsaved));
    assert!(config.noark.state_dir.join(crate::result::ACTIVE_FILE_NAME).exists());
}

#[tokio::test]
async fn state_failure_after_remote_ack_is_not_a_success() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let storage = MemoryStorage::new();
    let path = State::path_in(&config.noark.state_dir);
    storage.set_failure(move |key| {
        if key.starts_with("daily/") {
            std::fs::remove_file(&path).unwrap();
            std::fs::create_dir(&path).unwrap();
        }
        None
    });
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    let result = run_result(&config, &[], &clock, &storage).await.unwrap();
    assert_eq!(result.code(), ExitCode::Config);
    assert!(!result.full_backup_complete);
    assert!(result.local_result_saved);
    assert_eq!(storage.keys().len(), 1);
}

#[tokio::test]
async fn incident_result_preserves_other_failures_and_report_delivery() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let storage = MemoryStorage::new();
    let clock = FixedClock(ts("2026-09-11T03:15:42Z"));
    let mut work = run_result(&config, &[], &clock, &storage).await.unwrap().work.unwrap();
    work.work_exit_code = 5;
    work.spool_replay.abandoned = 1;
    work.spool_replay.failed = 1;
    work.sources[0].status = SourceStatus::Failed;
    let result = InvocationResult::completed(work.clone(), ReportDelivery::Spooled);
    assert_eq!(result.code(), ExitCode::Incident);
    assert!(result.reasons.contains(&Reason::LocalIncident));
    assert!(result.reasons.contains(&Reason::SourceFailed));
    assert!(result.reasons.contains(&Reason::ReportPending));
    assert!(!result.backup_complete);
    let lost = InvocationResult::completed(work, ReportDelivery::Lost);
    assert_eq!(lost.code(), ExitCode::Config);
    assert!(lost.reasons.contains(&Reason::ReportLost));
}

#[tokio::test]
async fn fresh_corruption_is_quarantined_and_reporting_still_runs() {
    use crate::spool::{CommitPoint, EntryKind};
    use std::sync::atomic::{AtomicBool, Ordering};
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    prepare_dirs(&config).unwrap();
    let _lock = RunLock::try_acquire(&RunLock::path_in(&config.noark.state_dir)).unwrap().unwrap();
    let mut spool = Spool::configured(&config);
    let inspect = Spool::new(&config.noark.state_dir);
    let altered = AtomicBool::new(false);
    spool.set_test_fault(move |point| {
        if point == CommitPoint::Promoted && !altered.swap(true, Ordering::SeqCst) {
            let entry = inspect.list().unwrap().into_iter().find(|e| e.kind == EntryKind::Backup).unwrap();
            std::fs::write(inspect.data_path(&entry.id).unwrap(), b"corruption")?;
        }
        Ok(())
    });
    let storage = MemoryStorage::new();
    let clock = FixedClock(ts("2026-10-15T12:00:00Z"));
    let (report, delivery) =
        run_owned(&config, &[], &clock, &storage, clock.0, "test", Instant::now(), &spool).await.unwrap();
    assert_eq!(report.work_exit_code, 5);
    assert_eq!(report.sources[0].status, SourceStatus::Failed);
    assert_eq!(report.incidents.len(), 1);
    assert_eq!(delivery.status, ReportDelivery::Uploaded);
    assert!(storage.keys().iter().all(|k| k.starts_with("runs/")));
}

#[tokio::test]
async fn report_persistence_failure_is_explicit_after_successful_backup() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let temp = config.noark.temp_dir.clone();
    let storage = MemoryStorage::new();
    storage.set_failure(move |key| {
        if key.starts_with("manifest/") {
            std::fs::remove_dir(&temp).unwrap();
        }
        None
    });
    let result = run_result(&config, &[], &FixedClock(ts("2026-10-15T12:00:00Z")), &storage).await.unwrap();
    assert_eq!(result.code(), ExitCode::Config);
    assert_eq!(result.report_delivery, ReportDelivery::Lost);
    assert!(result.full_backup_complete && result.local_result_saved);
    assert!(result.reasons.contains(&Reason::LocalQueueFailure));
}

#[tokio::test]
async fn acknowledged_report_is_not_labelled_lost_when_local_cleanup_fails() {
    use crate::spool::{CommitPoint, EntryKind};
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    prepare_dirs(&config).unwrap();
    let mut spool = Spool::configured(&config);
    let inspect = Spool::new(&config.noark.state_dir);
    spool.set_test_fault(move |point| {
        if point == CommitPoint::Delivered
            && inspect.list().unwrap().iter().any(|e| e.kind == EntryKind::RunReport)
        {
            return Err(std::io::Error::other("cleanup interrupted"));
        }
        Ok(())
    });
    let clock = FixedClock(ts("2026-10-15T12:00:00Z"));
    let (report, delivery) =
        run_owned(&config, &[], &clock, &MemoryStorage::new(), clock.0, "test", Instant::now(), &spool)
            .await
            .unwrap();
    assert_eq!(report.work_exit_code, 0);
    assert_eq!(delivery.status, ReportDelivery::Uploaded);
    assert!(delivery.local_failure);
}

#[tokio::test]
async fn report_preserved_before_local_sync_failure_is_labelled_spooled() {
    use crate::spool::{CommitPoint, EntryKind};
    for interrupted in [CommitPoint::MetadataSynced, CommitPoint::Promoted] {
        let dir = tempfile::tempdir().unwrap();
        let config = config_in(dir.path(), "");
        prepare_dirs(&config).unwrap();
        let mut spool = Spool::configured(&config);
        let inspect = spool.clone();
        spool.set_test_fault(move |point| {
            if point == interrupted
                && inspect
                    .snapshot()
                    .unwrap()
                    .records
                    .iter()
                    .any(|r| r.entry.as_ref().is_some_and(|e| e.kind == EntryKind::RunReport))
            {
                return Err(std::io::Error::other("sync interrupted"));
            }
            Ok(())
        });
        let clock = FixedClock(ts("2026-10-15T12:00:00Z"));
        let storage = MemoryStorage::new();
        let (_, delivery) =
            run_owned(&config, &[], &clock, &storage, clock.0, "test", Instant::now(), &spool).await.unwrap();
        assert_eq!(delivery.status, ReportDelivery::Spooled);
        assert!(delivery.local_failure);
        let replay = Spool::configured(&config).replay(&storage, clock.0).await.unwrap();
        assert_eq!(replay.succeeded.len(), 1);
        assert!(storage.keys().iter().any(|key| key.starts_with("runs/")));
    }
}

#[tokio::test]
async fn external_tool_credentials_never_enter_results_or_remote_reports() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let sentinel = "MOCK_PASSWORD=do-not-echo";
    let tool = dir.path().join("pg_dump");
    std::fs::write(&tool, format!("#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'pg_dump test'; exit 0; fi\necho '{sentinel}' >&2\nexit 1\n")).unwrap();
    std::fs::set_permissions(&tool, std::fs::Permissions::from_mode(0o700)).unwrap();
    let config = config_in(
        dir.path(),
        &format!(
            "[[source]]\nname = 'db'\ntype = 'postgres'\ndsn = 'dbname=test'\npg_dump = '{}'\n",
            tool.display()
        ),
    );
    let storage = MemoryStorage::new();
    let result = run_result(&config, &[], &FixedClock(ts("2026-10-15T12:00:00Z")), &storage).await.unwrap();
    assert_eq!(result.code(), ExitCode::SourceFailed);
    assert!(!serde_json::to_string(&result).unwrap().contains(sentinel));
    for object in storage.objects() {
        if object.key.starts_with("runs/") {
            assert!(!String::from_utf8(object.bytes).unwrap().contains(sentinel));
        }
    }
    let saved = std::fs::read_to_string(config.noark.state_dir.join(crate::result::FILE_NAME)).unwrap();
    assert!(!saved.contains(sentinel));
}

struct AvailableDisk(std::sync::atomic::AtomicU64);
impl crate::disk::DiskProbe for AvailableDisk {
    fn sample(&self, _: &std::path::Path) -> std::io::Result<crate::disk::DiskSample> {
        Ok(crate::disk::DiskSample {
            available_bytes: self.0.load(std::sync::atomic::Ordering::SeqCst),
            filesystem_id: 1,
            available_inodes: Some(1000),
        })
    }
}

#[tokio::test]
async fn disk_admission_failure_is_per_source_and_smaller_work_can_continue() {
    use crate::bytesize::ByteSize;
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(
        dir.path(),
        &format!("[[source]]\nname='known'\ntype='files'\npaths=['{}']\n", dir.path().join("data").display()),
    );
    config.disk.min_free_bytes = ByteSize(100);
    config.disk.initial_artifact_estimate = ByteSize(2 << 20);
    config.spool.control_reserve_bytes = ByteSize(1 << 19);
    prepare_dirs(&config).unwrap();
    let clock = FixedClock(ts("2026-10-15T12:00:00Z"));
    let mut state = State::default();
    state.record(
        "known",
        &[Tier::Daily],
        clock.0 - jiff::SignedDuration::from_hours(24),
        crate::state::LastRun {
            at: clock.0 - jiff::SignedDuration::from_hours(24),
            key: "daily/h/known/old".into(),
            bytes: 1000,
            sha256: "a".repeat(64),
            artifact: None,
        },
    );
    state.save(&State::path_in(&config.noark.state_dir)).unwrap();
    let mut spool = Spool::configured(&config);
    spool.disk_probe = std::sync::Arc::new(AvailableDisk(std::sync::atomic::AtomicU64::new(1 << 20)));
    let storage = MemoryStorage::new();
    let (report, delivery) =
        run_owned(&config, &[], &clock, &storage, clock.0, "admission", Instant::now(), &spool)
            .await
            .unwrap();
    assert_eq!(report.sources[0].disk_failure, Some(crate::disk::DiskReason::FreeSpace));
    assert_eq!(report.sources[0].status, SourceStatus::Failed);
    assert_eq!(report.sources[1].status, SourceStatus::Uploaded);
    assert_eq!(delivery.status, ReportDelivery::Uploaded);
    let result = InvocationResult::completed(report, delivery.status);
    assert_eq!(result.code(), ExitCode::SourceFailed);
    assert!(result.reasons.contains(&Reason::DiskSafeguard));
    assert!(storage.keys().iter().any(|key| key.starts_with("daily/app1/known/")));
    assert!(!storage.keys().iter().any(|key| key.starts_with("daily/app1/uploads/")));
}

#[tokio::test]
async fn runtime_growth_stops_at_the_queue_budget_and_preserves_existing_backlog() {
    use crate::bytesize::ByteSize;
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path(), "");
    config.disk.min_free_bytes = ByteSize(100);
    config.disk.initial_artifact_estimate = ByteSize(1);
    config.disk.estimate_margin_percent = 0;
    config.spool.max_bytes = Some(ByteSize(128 << 10));
    config.spool.control_reserve_bytes = ByteSize(64 << 10);
    prepare_dirs(&config).unwrap();
    let mut random = 7u64;
    let bytes: Vec<u8> = (0..(1 << 20))
        .map(|_| {
            random ^= random << 13;
            random ^= random >> 7;
            random ^= random << 17;
            random as u8
        })
        .collect();
    std::fs::write(dir.path().join("data/a.txt"), bytes).unwrap();
    let clock = FixedClock(ts("2026-10-15T12:00:00Z"));
    let mut spool = Spool::configured(&config);
    spool.disk_probe = std::sync::Arc::new(AvailableDisk(std::sync::atomic::AtomicU64::new(1 << 30)));
    let saved = dir.path().join("preserved");
    std::fs::write(&saved, crate::commands::testutil::age_payload()).unwrap();
    let entry =
        spool.add(&saved, "db", vec!["daily/h/db/original".into()], ObjectMetadata::new(), clock.0).unwrap();
    let storage = MemoryStorage::new();
    storage.set_failure(|_| Some(StorageError::new("outage")));
    let (report, delivery) =
        run_owned(&config, &[], &clock, &storage, clock.0, "bounded", Instant::now(), &spool).await.unwrap();
    assert_eq!(report.sources[0].status, SourceStatus::Failed);
    assert_eq!(report.sources[0].disk_failure, Some(crate::disk::DiskReason::SpoolCapacity));
    assert_eq!(delivery.status, ReportDelivery::Spooled);
    assert_eq!(
        std::fs::read(spool.data_path(&entry.id).unwrap()).unwrap(),
        crate::commands::testutil::age_payload()
    );
    assert!(spool.snapshot().unwrap().bytes <= 128 << 10);
    assert_eq!(std::fs::read_dir(spool.dir().join("staging")).unwrap().count(), 0);
    storage.clear_failure();
    let replayed = spool.replay(&storage, clock.0).await.unwrap();
    assert_eq!(replayed.succeeded.len(), 2);
    assert_eq!(
        storage.objects().iter().find(|o| o.key == "daily/h/db/original").unwrap().bytes,
        crate::commands::testutil::age_payload()
    );
}

#[test]
fn unavailable_control_space_marks_final_result_unsaved() {
    use crate::bytesize::ByteSize;
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path(), "");
    config.disk.min_free_bytes = ByteSize(100);
    prepare_dirs(&config).unwrap();
    let mut spool = Spool::configured(&config);
    spool.disk_probe = std::sync::Arc::new(AvailableDisk(std::sync::atomic::AtomicU64::new(99)));
    let mut result = InvocationResult::early(ExitCode::SourceFailed, Reason::SourceFailed);
    result.save(&config.noark.state_dir, &spool);
    assert_eq!(result.code(), ExitCode::Config);
    assert!(!result.local_result_saved);
    assert!(result.reasons.contains(&Reason::LocalResultUnsaved));
    assert!(!config.noark.state_dir.join(crate::result::FILE_NAME).exists());
}

#[test]
fn raw_source_disk_failures_retain_their_reason_through_pipeline_errors() {
    let disk = crate::disk::DiskError::new(crate::disk::DiskReason::FreeSpace);
    let error = RunError::Pipeline(PipelineError::Source(sources::SourceError::Io(disk.into_io())));
    assert_eq!(error.disk_reason(), Some(crate::disk::DiskReason::FreeSpace));
}

#[tokio::test]
async fn report_scratch_capacity_is_checked_before_writing() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let storage = MemoryStorage::new();
    let clock = FixedClock(ts("2026-10-15T12:00:00Z"));
    run(&config, &[], &clock, &storage).await.unwrap();
    let report: RunReport = serde_json::from_value(reports(&storage).remove(0)).unwrap();
    struct TempFull(std::path::PathBuf);
    impl crate::disk::DiskProbe for TempFull {
        fn sample(&self, path: &std::path::Path) -> std::io::Result<crate::disk::DiskSample> {
            Ok(crate::disk::DiskSample {
                available_bytes: if path == self.0 { 0 } else { 1 << 40 },
                filesystem_id: 1,
                available_inodes: None,
            })
        }
    }
    let mut spool = Spool::configured(&config);
    spool.disk_probe = std::sync::Arc::new(TempFull(config.noark.temp_dir.clone()));
    let outcome =
        deliver_report(&config, &report, &clock, &storage, &spool, false, &mut State::default()).await;
    assert_eq!(outcome.status, ReportDelivery::Lost);
    assert!(outcome.local_failure);
    assert_eq!(std::fs::read_dir(&config.noark.temp_dir).unwrap().count(), 0);
}

#[tokio::test]
async fn insufficient_upload_budget_is_spooled_with_an_explicit_reason() {
    struct Budgeted(MemoryStorage);
    #[async_trait::async_trait]
    impl Storage for Budgeted {
        fn minimum_transfer_time(&self, _: u64) -> Option<Duration> {
            Some(Duration::from_secs(7200))
        }
        async fn put_file(
            &self,
            _: &str,
            _: &ObjectMetadata,
            _: &std::path::Path,
        ) -> Result<(), StorageError> {
            panic!("insufficient budget must not upload")
        }
        async fn put_bytes(
            &self,
            key: &str,
            metadata: &ObjectMetadata,
            bytes: Vec<u8>,
        ) -> Result<(), StorageError> {
            self.0.put_bytes(key, metadata, bytes).await
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let result =
        run_result(&config, &[], &FixedClock(ts("2026-10-15T12:00:00Z")), &Budgeted(MemoryStorage::new()))
            .await
            .unwrap();
    assert_eq!(result.code(), ExitCode::UploadSpooled);
    let report = spooled_report(&config);
    assert_eq!(report["sources"][0]["status"], "spooled");
    assert_eq!(report["sources"][0]["uploads"][0]["error"], "insufficient_upload_budget");
    assert!(report["sources"][0]["artifact"].is_object());
}

#[tokio::test]
async fn status_sees_sampled_progress_while_a_run_uploads() {
    struct Watching {
        inner: MemoryStorage,
        config: Config,
        seen: std::sync::Mutex<Vec<(String, Option<crate::progress::Snapshot>)>>,
    }
    #[async_trait::async_trait]
    impl Storage for Watching {
        fn traffic(&self) -> Option<std::sync::Arc<crate::storage::pacing::Traffic>> {
            Some(std::sync::Arc::new(crate::storage::pacing::Traffic::default()))
        }
        async fn put_file(
            &self,
            key: &str,
            metadata: &ObjectMetadata,
            path: &std::path::Path,
        ) -> Result<(), StorageError> {
            // Give the observer time to sample, then look as `noark status` would.
            tokio::time::sleep(Duration::from_millis(150)).await;
            let status =
                crate::commands::status::observe(&self.config, &[], &FixedClock(ts("2026-10-15T12:00:00Z")))
                    .unwrap();
            let mut text = Vec::new();
            crate::commands::status::print(
                &self.config,
                &[],
                &FixedClock(ts("2026-10-15T12:00:00Z")),
                false,
                &mut text,
            )
            .unwrap();
            assert!(String::from_utf8(text).unwrap().contains("  progress at "));
            self.seen
                .lock()
                .unwrap()
                .push((key.into(), status.active_run.and_then(|active| active.progress)));
            self.inner.put_file(key, metadata, path).await
        }
        async fn put_bytes(
            &self,
            key: &str,
            metadata: &ObjectMetadata,
            bytes: Vec<u8>,
        ) -> Result<(), StorageError> {
            self.inner.put_bytes(key, metadata, bytes).await
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path(), "");
    config.noark.progress_interval = Some(crate::config::DurationString::parse("20ms").unwrap());
    let storage = Watching { inner: MemoryStorage::new(), config: config.clone(), seen: Default::default() };
    let result = run_result(&config, &[], &FixedClock(ts("2026-10-15T12:00:00Z")), &storage).await.unwrap();
    assert_eq!(result.code(), ExitCode::Success);
    let seen = storage.seen.into_inner().unwrap();
    let (_, last) = seen.iter().find(|(key, _)| key.starts_with("monthly/")).unwrap();
    let last = last.as_ref().expect("a progress sample during the last tier upload");
    assert_eq!(last.phase, Some(crate::progress::Phase::Uploading));
    assert_eq!(last.source.as_deref(), Some("uploads"));
    assert_eq!(last.artifact_id.as_deref(), Some(format!("{}/uploads", result.run_id.unwrap()).as_str()));
    assert_eq!((last.destinations_required, last.destinations_confirmed), (Some(3), Some(2)));
    assert_eq!(last.attempted_bytes, Some(0));
    assert!(last.upload_percent.is_some_and(|p| (66.0..67.0).contains(&p)));
    // Run reports are not backup progress: their delivery shows no phase.
    let (_, report) = seen.iter().find(|(key, _)| key.starts_with("runs/")).unwrap();
    assert_eq!(report.as_ref().unwrap().phase, None);
    // The finalized result replaces the active record, progress included.
    assert!(!config.noark.state_dir.join(crate::result::ACTIVE_FILE_NAME).exists());
}

#[tokio::test]
async fn disabled_progress_never_rewrites_the_active_record() {
    struct Peeking(MemoryStorage, std::path::PathBuf);
    #[async_trait::async_trait]
    impl Storage for Peeking {
        async fn put_file(
            &self,
            key: &str,
            metadata: &ObjectMetadata,
            path: &std::path::Path,
        ) -> Result<(), StorageError> {
            tokio::time::sleep(Duration::from_millis(50)).await;
            let active: crate::result::ActiveRun =
                serde_json::from_slice(&std::fs::read(&self.1).unwrap()).unwrap();
            assert!(active.progress.is_none());
            self.0.put_file(key, metadata, path).await
        }
        async fn put_bytes(
            &self,
            key: &str,
            metadata: &ObjectMetadata,
            bytes: Vec<u8>,
        ) -> Result<(), StorageError> {
            self.0.put_bytes(key, metadata, bytes).await
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(dir.path(), "");
    config.noark.progress_interval = None;
    let storage = Peeking(MemoryStorage::new(), config.noark.state_dir.join(crate::result::ACTIVE_FILE_NAME));
    let result = run_result(&config, &[], &FixedClock(ts("2026-10-15T12:00:00Z")), &storage).await.unwrap();
    assert_eq!(result.code(), ExitCode::Success);
}
