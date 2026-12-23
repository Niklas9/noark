use super::*;
use tokio::io::AsyncReadExt;

fn seed_db(path: &Path) {
    let conn = Connection::open(path).unwrap();
    conn.execute_batch(
        "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT);
         INSERT INTO t(v) VALUES ('a'), ('b'), ('c');",
    )
    .unwrap();
}

fn cfg(path: &Path, quick_check: bool) -> SqliteConfig {
    SqliteConfig { name: "cache".into(), path: path.to_path_buf(), quick_check }
}

#[tokio::test]
async fn backup_is_a_consistent_copy_even_with_an_open_writer() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("app.sqlite");
    seed_db(&db);
    // A writer holding an open transaction with pending changes.
    let writer = Connection::open(&db).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE; INSERT INTO t(v) VALUES ('uncommitted');").unwrap();

    let src = SqliteSource::new(&cfg(&db, true));
    assert_eq!(src.name(), "cache");
    assert_eq!(src.kind(), SourceKind::Sqlite);
    assert_eq!(src.extension(), "sqlite.zst");
    let report = src.preflight().await.unwrap();
    assert!(report.tool_version.unwrap().starts_with("sqlite 3."));
    assert_eq!(report.notes.len(), 2);
    assert_eq!(report.notes[1], "quick_check ok");

    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };
    let mut dump = src.open(&ctx).await.unwrap();
    let mut bytes = Vec::new();
    dump.reader.read_to_end(&mut bytes).await.unwrap();
    assert!(dump.finish.is_none());
    let copy = dir.path().join("copy.sqlite");
    std::fs::write(&copy, &bytes).unwrap();
    let conn = Connection::open(&copy).unwrap();
    let n: i64 = conn.query_row("SELECT count(*) FROM t", [], |r| r.get(0)).unwrap();
    assert_eq!(n, 3, "uncommitted row is not in the snapshot");
    let check: String = conn.query_row("PRAGMA integrity_check", [], |r| r.get(0)).unwrap();
    assert_eq!(check, "ok");
    writer.execute_batch("ROLLBACK").unwrap();

    // The temp file is gone once the dump (and its guard) is dropped.
    let temps = || {
        std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("noark-"))
            .count()
    };
    assert_eq!(temps(), 1);
    drop(dump);
    assert_eq!(temps(), 0);
}

#[tokio::test]
async fn quick_check_can_be_skipped_and_failures_reported() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("app.sqlite");
    seed_db(&db);
    let report = SqliteSource::new(&cfg(&db, false)).preflight().await.unwrap();
    assert_eq!(report.notes.len(), 1);

    // Not a database at all.
    let junk = dir.path().join("junk.sqlite");
    std::fs::write(&junk, b"definitely not sqlite, just bytes that are long enough to matter").unwrap();
    let err = SqliteSource::new(&cfg(&junk, true)).preflight().await.unwrap_err();
    assert!(matches!(err, SourceError::Sqlite(_)), "{err}");

    // Missing file cannot be opened read-only.
    let err =
        SqliteSource::new(&cfg(&dir.path().join("missing.sqlite"), true)).preflight().await.unwrap_err();
    assert!(matches!(err, SourceError::Sqlite(_)), "{err}");
    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };
    let err = SqliteSource::new(&cfg(&dir.path().join("missing.sqlite"), true)).open(&ctx).await.unwrap_err();
    assert!(matches!(err, SourceError::Sqlite(_)), "{err}");
}

#[test]
fn corrupt_page_fails_quick_check() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("app.sqlite");
    {
        let conn = Connection::open(&db).unwrap();
        conn.execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t SELECT hex(randomblob(500)) FROM (WITH RECURSIVE c(x) AS (SELECT 1 UNION ALL SELECT x+1 FROM c WHERE x<200) SELECT x FROM c);").unwrap();
    }
    // Overwrite the header of the third page so its b-tree page type is invalid.
    let mut bytes = std::fs::read(&db).unwrap();
    let page = 4096usize;
    for b in &mut bytes[page * 2..page * 2 + 200] {
        *b = 0xff;
    }
    std::fs::write(&db, &bytes).unwrap();
    let err = preflight_blocking(&db, true).unwrap_err();
    match err {
        SourceError::Other(msg) => assert!(msg.starts_with("quick_check failed"), "{msg}"),
        SourceError::Sqlite(_) => {} // sqlite may refuse to read the page at all
        other => panic!("{other}"),
    }
}

#[test]
fn backup_to_missing_temp_dir_fails() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("app.sqlite");
    seed_db(&db);
    let err = backup_to_temp(&db, &dir.path().join("missing")).unwrap_err();
    assert!(matches!(err, SourceError::Io(_)), "{err}");
}

#[tokio::test]
async fn bounded_copy_steps_stop_on_disk_loss_and_cleanup_before_completion() {
    use std::sync::{
        Arc,
        atomic::{AtomicUsize, Ordering},
    };
    struct Shrinking(AtomicUsize);
    impl crate::disk::DiskProbe for Shrinking {
        fn sample(&self, _: &Path) -> std::io::Result<crate::disk::DiskSample> {
            let count = self.0.fetch_add(1, Ordering::SeqCst);
            Ok(crate::disk::DiskSample {
                available_bytes: if count < 5 { 100_000_000 } else { 1 },
                filesystem_id: 1,
                available_inodes: None,
            })
        }
    }
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("large.sqlite");
    let conn = Connection::open(&db).unwrap();
    conn.execute_batch("CREATE TABLE t(v BLOB); INSERT INTO t VALUES (zeroblob(10000000));").unwrap();
    drop(conn);
    let scratch = dir.path().join("scratch");
    std::fs::create_dir(&scratch).unwrap();
    let probe = Arc::new(Shrinking(AtomicUsize::new(0)));
    let control = super::super::control::Control::new(Some(crate::disk::RawWatch {
        probe: probe.clone(),
        path: scratch.clone(),
        floor: 100,
    }));
    let ctx = RunContext { temp_dir: scratch.clone(), control, ..RunContext::default() };
    let error = SqliteSource::new(&cfg(&db, true)).open(&ctx).await.unwrap_err();
    assert!(matches!(error, SourceError::Io(_)));
    ctx.control.wait().await;
    assert_eq!(probe.0.load(Ordering::SeqCst), 6);
    assert_eq!(std::fs::read_dir(&scratch).unwrap().count(), 0);
    ctx.control.cancel();
    assert!(matches!(backup_controlled(&db, &scratch, &ctx.control), Err(SourceError::Cancelled)));
}
