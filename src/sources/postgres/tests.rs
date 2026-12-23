use super::*;
use crate::sources::tests::set_executable;
use tokio::io::AsyncReadExt;

/// A fake pg_dump that records its arguments and behaves per `behaviour`.
fn fake_pg_dump(dir: &std::path::Path, behaviour: &str) -> String {
    let log = dir.join("args.log");
    let script = dir.join("pg_dump");
    std::fs::write(
        &script,
        format!(
            "#!/bin/sh\nprintf '%s\\n' \"$@\" >> '{}'\ncase \"$1\" in\n  --version) echo 'pg_dump (PostgreSQL) 16.3'; exit 0;;\nesac\n{behaviour}\n",
            log.display()
        ),
    )
    .unwrap();
    set_executable(&script);
    script.to_string_lossy().into_owned()
}

fn cfg(pg_dump: String) -> PostgresConfig {
    PostgresConfig {
        name: "db".into(),
        dsn: "postgresql://noark@localhost/app".into(),
        pg_dump,
        extra_args: vec!["--no-owner".into()],
    }
}

#[tokio::test]
async fn preflight_and_dump_succeed() {
    let dir = tempfile::tempdir().unwrap();
    let src = PostgresSource::new(&cfg(fake_pg_dump(
        dir.path(),
        "if [ \"$1\" = --schema-only ]; then exit 0; fi\nprintf 'PGDMP-fake'",
    )));
    assert_eq!(src.name(), "db");
    assert_eq!(src.kind(), SourceKind::Postgres);
    assert_eq!(src.extension(), "pgdump.zst");
    let report = src.preflight().await.unwrap();
    assert_eq!(report.tool_version.as_deref(), Some("pg_dump (PostgreSQL) 16.3"));
    assert_eq!(report.notes, vec!["schema-only dump succeeded"]);

    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };
    let mut dump = src.open(&ctx).await.unwrap();
    assert_eq!(dump.tool_version.as_deref(), Some("pg_dump (PostgreSQL) 16.3"));
    let mut bytes = Vec::new();
    dump.reader.read_to_end(&mut bytes).await.unwrap();
    dump.finish.take().unwrap().await.unwrap();
    assert_eq!(bytes, b"PGDMP-fake");
    let log = std::fs::read_to_string(dir.path().join("args.log")).unwrap();
    assert!(
        log.contains("--schema-only\n--format=plain\n--no-owner\npostgresql://noark@localhost/app"),
        "{log}"
    );
    assert!(
        log.contains("--format=custom\n--compress=0\n--no-owner\npostgresql://noark@localhost/app"),
        "{log}"
    );
}

#[tokio::test]
async fn dump_failure_surfaces_stderr_after_eof() {
    let dir = tempfile::tempdir().unwrap();
    let src = PostgresSource::new(&cfg(fake_pg_dump(
        dir.path(),
        "printf 'partial'; echo 'connection to server failed' >&2; exit 1",
    )));
    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };
    let mut dump = src.open(&ctx).await.unwrap();
    let mut bytes = Vec::new();
    dump.reader.read_to_end(&mut bytes).await.unwrap();
    let err = dump.finish.take().unwrap().await.unwrap_err();
    match err {
        SourceError::Tool { status, stderr, .. } => {
            assert!(status.contains('1'));
            assert_eq!(stderr, "connection to server failed");
        }
        other => panic!("{other}"),
    }
}

#[tokio::test]
async fn preflight_reports_connection_failures() {
    let dir = tempfile::tempdir().unwrap();
    let src = PostgresSource::new(&cfg(fake_pg_dump(dir.path(), "echo 'no pg_hba.conf entry' >&2; exit 2")));
    let err = src.preflight().await.unwrap_err();
    assert!(matches!(err, SourceError::Tool { .. }), "{err}");
    assert!(err.to_string().contains("external diagnostics omitted"));
}

#[tokio::test]
async fn missing_binary_is_a_spawn_error() {
    let dir = tempfile::tempdir().unwrap();
    let src = PostgresSource::new(&cfg(dir.path().join("nope").to_string_lossy().into_owned()));
    assert!(matches!(src.preflight().await.unwrap_err(), SourceError::Spawn { .. }));
    let ctx = RunContext { temp_dir: dir.path().to_path_buf(), ..RunContext::default() };
    assert!(matches!(src.open(&ctx).await.unwrap_err(), SourceError::Spawn { .. }));
}
