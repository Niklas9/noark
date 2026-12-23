use super::*;
use crate::clock::FixedClock;
use crate::commands::testutil::config_in;
use crate::storage::{MemoryStorage, StorageError};

fn clock() -> FixedClock {
    FixedClock("2026-09-11T03:15:42Z".parse().unwrap())
}

#[tokio::test]
async fn passing_check_writes_a_probe() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let storage = MemoryStorage::new();
    let mut out = Vec::new();
    let exit = check(&config, &clock(), &storage, &mut out).await.unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(exit, ExitCode::Success, "{text}");
    assert!(text.contains("source uploads (files): ok [builtin] 1 files, 1 other entries"), "{text}");
    assert!(text.contains("spool: empty"), "{text}");
    assert!(text.contains("probe: wrote probe/app1/2026-09-11T031542Z"), "{text}");
    assert!(text.contains("path-style"), "{text}");
    assert!(text.ends_with("check passed\n"), "{text}");
    let objects = storage.objects();
    assert_eq!(objects[0].key, "probe/app1/2026-09-11T031542Z");
    assert_eq!(
        objects[0].bytes,
        format!("noark {} check at 2026-09-11T031542Z\n", crate::VERSION).as_bytes()
    );
    assert_eq!(objects[0].metadata.get("noark-host"), Some("app1"));
}

#[tokio::test]
async fn failures_are_counted_with_hints() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = config_in(
        dir.path(),
        "[[source]]\nname = \"db\"\ntype = \"postgres\"\ndsn = \"postgresql://u@h/db\"\npg_dump = \"/nonexistent/pg_dump\"\n",
    );
    config.storage.path_style = false;
    // Spool with one pending entry.
    let spool = Spool::new(&config.noark.state_dir);
    let artifact = dir.path().join("a.zst");
    std::fs::write(&artifact, b"zz").unwrap();
    spool.add(&artifact, "db", vec!["daily/x".into()], ObjectMetadata::new(), clock().0).unwrap();
    let storage = MemoryStorage::new();
    storage.set_failure(|_| Some(StorageError::with_status("denied", 403)));
    let mut out = Vec::new();
    let exit = check(&config, &clock(), &storage, &mut out).await.unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(exit, ExitCode::Config, "{text}");
    assert!(text.contains("source db (postgres): FAILED: cannot start source tool"), "{text}");
    assert!(text.contains("spool: 1 pending upload(s)"), "{text}");
    assert!(text.contains("probe: FAILED: upload failed"), "{text}");
    assert!(text.contains("hint: 403"), "{text}");
    assert!(text.contains("virtual-hosted"), "{text}");
    assert!(text.ends_with("check failed: 2 problem(s)\n"), "{text}");

    // Spool status failure (a file where the directory should be), no hint for plain errors.
    std::fs::remove_dir_all(spool.dir()).unwrap();
    std::fs::write(spool.dir(), b"x").unwrap();
    storage.set_failure(|_| Some(StorageError::new("boom")));
    let mut out = Vec::new();
    let exit = check(&config, &clock(), &storage, &mut out).await.unwrap();
    let text = String::from_utf8(out).unwrap();
    assert_eq!(exit, ExitCode::Config);
    assert!(text.contains("spool: FAILED"), "{text}");
    assert!(!text.contains("hint:"), "{text}");
    assert!(text.ends_with("check failed: 3 problem(s)\n"), "{text}");
}

#[tokio::test]
async fn output_failures_at_every_write_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let storage = MemoryStorage::new();
    storage.set_failure(|_| Some(StorageError::with_status("denied", 403)));
    // A pending spool entry so the "pending uploads" line is written too.
    let spool = Spool::new(&config.noark.state_dir);
    let artifact = dir.path().join("a.zst");
    std::fs::write(&artifact, b"zz").unwrap();
    spool.add(&artifact, "uploads", vec!["daily/x".into()], ObjectMetadata::new(), clock().0).unwrap();
    let mut successes = 0;
    for allowed in 0..400 {
        let mut out = crate::commands::testutil::FailAfter::new(allowed);
        match check(&config, &clock(), &storage, &mut out).await {
            Ok(_) => {
                successes += 1;
                break;
            }
            Err(e) => assert!(e.to_string().contains("output closed"), "{e}"),
        }
    }
    assert_eq!(successes, 1, "eventually every write fits");
}
