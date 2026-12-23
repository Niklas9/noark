use super::*;
use crate::sources::tests::set_executable;
use tokio::io::AsyncReadExt;

/// A fake duckdb CLI: `--version` prints a version, `-c SQL` writes a
/// marker into the `dst` path found in the SQL, or fails per `behaviour`.
fn fake_duckdb(dir: &Path, behaviour: &str) -> String {
    let script = dir.join("duckdb");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nif [ \"$1\" = --version ]; then echo 'v1.3.0 abc123'; exit 0; fi\nprintf '%s\\n' \"$2\" > '{}'\n{behaviour}\n",
            dir.join("sql.log").display()
        ),
    )
    .unwrap();
    set_executable(&script);
    script.to_string_lossy().into_owned()
}

const WRITE_DST: &str = "dst=$(printf '%s' \"$2\" | sed -n \"s/.*ATTACH '\\([^']*\\)' AS dst.*/\\1/p\")\nprintf 'DUCK-fake' > \"$dst\"";

fn cfg(dir: &Path, duckdb: String, mode: DuckdbMode) -> DuckdbConfig {
    DuckdbConfig {
        name: "analytics".into(),
        path: dir.join("it's.duckdb"),
        duckdb,
        mode,
        pre_command: None,
        post_command: None,
    }
}

#[tokio::test]
async fn copy_mode_streams_the_exported_database() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cfg(dir.path(), fake_duckdb(dir.path(), WRITE_DST), DuckdbMode::Copy);
    std::fs::write(&cfg.path, b"DUCK").unwrap();
    let src = DuckdbSource::new(&cfg);
    assert_eq!(src.name(), "analytics");
    assert_eq!(src.kind(), SourceKind::Duckdb);
    assert_eq!(src.extension(), "duckdb.zst");
    let report = src.preflight().await.unwrap();
    assert_eq!(report.tool_version.as_deref(), Some("v1.3.0 abc123"));
    assert_eq!(report.notes, vec!["4 bytes, mode Copy"]);

    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };
    let mut dump = src.open(&ctx).await.unwrap();
    let mut bytes = Vec::new();
    dump.reader.read_to_end(&mut bytes).await.unwrap();
    assert_eq!(bytes, b"DUCK-fake");
    assert_eq!(dump.tool_version.as_deref(), Some("v1.3.0 abc123"));
    let sql = std::fs::read_to_string(dir.path().join("sql.log")).unwrap();
    assert!(sql.contains("ATTACH '") && sql.contains("it''s.duckdb' AS src (READ_ONLY); ATTACH '"), "{sql}");
    assert!(sql.contains("COPY FROM DATABASE src TO dst;"), "{sql}");
    // Temp dir removed with the dump.
    let temps = || {
        std::fs::read_dir(dir.path())
            .unwrap()
            .filter(|e| e.as_ref().unwrap().file_name().to_string_lossy().starts_with("noark-duckdb-"))
            .count()
    };
    assert_eq!(temps(), 1);
    drop(dump);
    assert_eq!(temps(), 0);
}

#[tokio::test]
async fn copy_mode_lock_failure_is_actionable() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cfg(
        dir.path(),
        fake_duckdb(dir.path(), "echo 'IO Error: Could not set lock on file' >&2; exit 1"),
        DuckdbMode::Copy,
    );
    std::fs::write(&cfg.path, b"DUCK").unwrap();
    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };
    let err = DuckdbSource::new(&cfg).open(&ctx).await.unwrap_err();
    let msg = err.to_string();
    assert!(msg.contains("another process holds the lock"), "{msg}");
    assert!(msg.contains("filecopy"), "{msg}");

    let cfg = DuckdbConfig { duckdb: fake_duckdb(dir.path(), "echo 'Parser Error' >&2; exit 1"), ..cfg };
    let err = DuckdbSource::new(&cfg).open(&ctx).await.unwrap_err();
    assert!(matches!(err, SourceError::Tool { .. }), "{err}");
}

#[tokio::test]
async fn filecopy_mode_tars_db_and_wal() {
    let dir = tempfile::tempdir().unwrap();
    let mut cfg = cfg(dir.path(), fake_duckdb(dir.path(), ""), DuckdbMode::Filecopy);
    std::fs::write(&cfg.path, b"DUCK").unwrap();
    let wal = dir.path().join("it's.duckdb.wal");
    std::fs::write(&wal, b"WAL").unwrap();
    let marker = dir.path().join("hooks.log");
    cfg.pre_command = Some(format!("echo pre >> '{}'", marker.display()));
    cfg.post_command = Some(format!("echo post >> '{}'", marker.display()));
    let src = DuckdbSource::new(&cfg);
    assert_eq!(src.extension(), "duckdb.tar.zst");
    let report = src.preflight().await.unwrap();
    assert_eq!(report.notes, vec!["4 bytes, mode Filecopy", "a .wal file is present"]);

    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };
    let mut dump = src.open(&ctx).await.unwrap();
    let mut bytes = Vec::new();
    dump.reader.read_to_end(&mut bytes).await.unwrap();
    dump.finish.take().unwrap().await.unwrap();
    assert_eq!(dump.tool_version.as_deref(), Some("v1.3.0 abc123"));
    let mut archive = tar::Archive::new(&bytes[..]);
    let names: Vec<String> = archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 2);
    assert!(names[0].ends_with("it's.duckdb"));
    assert!(names[1].ends_with("it's.duckdb.wal"));
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "pre\npost\n");
}

#[tokio::test]
async fn filecopy_without_wal_or_tool_still_works() {
    let dir = tempfile::tempdir().unwrap();
    let cfg = cfg(dir.path(), "/nonexistent/duckdb".into(), DuckdbMode::Filecopy);
    std::fs::write(&cfg.path, b"DUCK").unwrap();
    let src = DuckdbSource::new(&cfg);
    let report = src.preflight().await.unwrap();
    assert_eq!(report.tool_version, None);
    assert!(report.notes.iter().any(|n| n.contains("filecopy without pre_command")));
    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };
    let mut dump = src.open(&ctx).await.unwrap();
    let mut bytes = Vec::new();
    dump.reader.read_to_end(&mut bytes).await.unwrap();
    dump.finish.take().unwrap().await.unwrap();
    assert_eq!(dump.tool_version, None);
    let mut archive = tar::Archive::new(&bytes[..]);
    assert_eq!(archive.entries().unwrap().count(), 1);
}

#[tokio::test]
async fn preflight_failures() {
    let dir = tempfile::tempdir().unwrap();
    // Missing database file.
    let cfg = cfg(dir.path(), fake_duckdb(dir.path(), ""), DuckdbMode::Copy);
    let err = DuckdbSource::new(&cfg).preflight().await.unwrap_err();
    assert!(matches!(err, SourceError::Io(_)), "{err}");
    assert!(err.to_string().contains("source I/O failed"));
    // Copy mode needs the CLI.
    std::fs::write(&cfg.path, b"DUCK").unwrap();
    let cfg = DuckdbConfig { duckdb: "/nonexistent/duckdb".into(), ..cfg };
    let err = DuckdbSource::new(&cfg).preflight().await.unwrap_err();
    assert!(matches!(err, SourceError::Spawn { .. }), "{err}");
}

#[tokio::test]
async fn hooks_failures_are_reported_and_post_runs_after_failure() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("hooks.log");
    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };

    // Failing pre hook: nothing else runs.
    let mut cfg = cfg(dir.path(), fake_duckdb(dir.path(), WRITE_DST), DuckdbMode::Copy);
    std::fs::write(&cfg.path, b"DUCK").unwrap();
    cfg.pre_command = Some("echo nope >&2; exit 7".into());
    cfg.post_command = Some(format!("echo post >> '{}'", marker.display()));
    let err = DuckdbSource::new(&cfg).open(&ctx).await.unwrap_err();
    assert!(err.to_string().contains("source tool failed"), "{err}");
    assert!(!marker.exists());

    // Failing dump: post hook still runs, dump error wins.
    let cfg2 = DuckdbConfig {
        pre_command: None,
        duckdb: fake_duckdb(dir.path(), "echo broken >&2; exit 1"),
        ..cfg.clone()
    };
    let err = DuckdbSource::new(&cfg2).open(&ctx).await.unwrap_err();
    assert!(err.to_string().contains("source tool failed"), "{err}");
    assert_eq!(std::fs::read_to_string(&marker).unwrap(), "post\n");

    // Failing post hook after a good dump is an error too.
    let cfg3 = DuckdbConfig {
        pre_command: None,
        post_command: Some("exit 3".into()),
        duckdb: fake_duckdb(dir.path(), WRITE_DST),
        ..cfg
    };
    let err = DuckdbSource::new(&cfg3).open(&ctx).await.unwrap_err();
    assert!(err.to_string().contains("source tool failed"), "{err}");

    // Both dump and cleanup fail: preserve the source error and report cleanup.
    let cfg4 = DuckdbConfig { duckdb: fake_duckdb(dir.path(), "exit 7"), ..cfg3 };
    let err = DuckdbSource::new(&cfg4).open(&ctx).await.unwrap_err();
    assert!(matches!(err, SourceError::Tool { ref status, .. } if status.contains('7')));
}

#[test]
fn sql_quoting() {
    assert_eq!(sql_quote(Path::new("/a/it's.db")), "/a/it''s.db");
}

#[tokio::test]
async fn cancelled_copy_reaps_writer_then_runs_post_hook_and_removes_scratch() {
    let dir = tempfile::tempdir().unwrap();
    let marker = dir.path().join("started");
    let resumed = dir.path().join("resumed");
    let behavior = format!("{WRITE_DST}\necho $$ > '{}'\nsleep 30", marker.display());
    let mut cfg = cfg(dir.path(), fake_duckdb(dir.path(), &behavior), DuckdbMode::Copy);
    std::fs::write(&cfg.path, b"DUCK").unwrap();
    cfg.post_command = Some(format!("echo resumed > '{}'", resumed.display()));
    let src = DuckdbSource::new(&cfg);
    let ctx = RunContext { temp_dir: dir.path().into(), ..RunContext::default() };
    let mut opening = Box::pin(src.open(&ctx));
    tokio::select! {
        _ = async { while !marker.exists() { tokio::time::sleep(std::time::Duration::from_millis(5)).await; } } => {},
        _ = &mut opening => panic!("tool should still be running"),
        _ = tokio::time::sleep(std::time::Duration::from_secs(3)) => panic!("tool did not start"),
    }
    let pid =
        rustix::process::Pid::from_raw(std::fs::read_to_string(&marker).unwrap().trim().parse().unwrap())
            .unwrap();
    ctx.control.cancel();
    drop(opening);
    tokio::time::timeout(std::time::Duration::from_secs(3), ctx.control.wait()).await.unwrap();
    assert!(resumed.exists());
    assert!(rustix::process::test_kill_process(pid).is_err());
    assert!(
        !std::fs::read_dir(dir.path()).unwrap().any(|e| e
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with("noark-duckdb-"))
    );
}

#[tokio::test]
async fn filecopy_resumes_only_after_tar_finishes_and_also_on_abandonment() {
    for abandon in [false, true] {
        let dir = tempfile::tempdir().unwrap();
        let marker = dir.path().join("resumed");
        let mut cfg = cfg(dir.path(), fake_duckdb(dir.path(), ""), DuckdbMode::Filecopy);
        std::fs::write(&cfg.path, vec![0; 2 * 1024 * 1024]).unwrap();
        cfg.post_command = Some(format!("echo resumed > '{}'", marker.display()));
        let ctx = RunContext { temp_dir: dir.path().into(), ..RunContext::default() };
        let mut dump = DuckdbSource::new(&cfg).open(&ctx).await.unwrap();
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        assert!(!marker.exists(), "writer must remain paused while tar is blocked");
        if abandon {
            drop(dump);
            ctx.control.cancel();
        } else {
            tokio::io::copy(&mut dump.reader, &mut tokio::io::sink()).await.unwrap();
            dump.finish.take().unwrap().await.unwrap();
        }
        ctx.control.wait().await;
        assert!(marker.exists());
    }
}
