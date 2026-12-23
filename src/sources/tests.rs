use super::*;

#[test]
fn build_picks_the_right_source() {
    use crate::config::{DuckdbConfig, DuckdbMode, FilesConfig, PostgresConfig, SourceConfig, SqliteConfig};
    let cases = [
        (
            SourceConfig::Postgres(PostgresConfig {
                name: "p".into(),
                dsn: "d".into(),
                pg_dump: "pg_dump".into(),
                extra_args: vec![],
            }),
            SourceKind::Postgres,
            "pgdump.zst",
        ),
        (
            SourceConfig::Sqlite(SqliteConfig { name: "s".into(), path: "/x".into(), quick_check: true }),
            SourceKind::Sqlite,
            "sqlite.zst",
        ),
        (
            SourceConfig::Duckdb(DuckdbConfig {
                name: "d".into(),
                path: "/x".into(),
                duckdb: "duckdb".into(),
                mode: DuckdbMode::Copy,
                pre_command: None,
                post_command: None,
            }),
            SourceKind::Duckdb,
            "duckdb.zst",
        ),
        (
            SourceConfig::Files(FilesConfig { name: "f".into(), paths: vec![], exclude: vec![] }),
            SourceKind::Files,
            "tar.zst",
        ),
    ];
    for (cfg, kind, ext) in cases {
        let source = build(&cfg);
        assert_eq!(source.name(), cfg.name());
        assert_eq!(source.kind(), kind);
        assert_eq!(source.extension(), ext);
    }
}

#[test]
fn kind_names() {
    assert_eq!(SourceKind::Postgres.as_str(), "postgres");
    assert_eq!(SourceKind::Sqlite.to_string(), "sqlite");
    assert_eq!(SourceKind::Duckdb.to_string(), "duckdb");
    assert_eq!(SourceKind::Files.to_string(), "files");
    assert_eq!(serde_json::to_string(&SourceKind::Duckdb).unwrap(), "\"duckdb\"");
}

#[test]
fn error_messages() {
    let e = SourceError::Tool {
        program: "pg_dump".into(),
        status: "exit status: 1".into(),
        stderr: "boom".into(),
    };
    assert_eq!(e.to_string(), "source tool failed; external diagnostics omitted");
    let e = SourceError::Pattern { pattern: "[".into(), message: "unclosed".into() };
    assert_eq!(e.to_string(), "invalid source glob pattern");
    assert_eq!(SourceError::NoFiles.to_string(), "no files matched the configured paths");
    assert_eq!(SourceError::Other("x".into()).to_string(), "source operation failed");
    let e: SourceError = std::io::Error::other("io").into();
    assert_eq!(e.to_string(), "source I/O failed (other error)");
    let e: SourceError = rusqlite::Error::InvalidQuery.into();
    assert!(e.to_string().starts_with("sqlite operation failed"));
}

#[test]
fn dump_debug_is_terse() {
    let dump = Dump {
        reader: Box::new(tokio::io::empty()),
        finish: None,
        tool_version: Some("v".into()),
        guard: None,
    };
    assert_eq!(format!("{dump:?}"), "Dump { finish: false, tool_version: Some(\"v\"), guard: false }");
}

#[tokio::test]
async fn tool_version_reads_first_line() {
    let dir = tempfile::tempdir().unwrap();
    let broken = dir.path().join("broken");
    std::fs::write(&broken, "#!/bin/sh\necho 'unknown option --version' >&2\nexit 64\n").unwrap();
    set_executable(&broken);
    let err = tool_version(broken.to_str().unwrap()).await.unwrap_err();
    assert!(matches!(err, SourceError::Tool { .. }), "{err}");
    assert!(err.to_string().contains("external diagnostics omitted"));
    let script = dir.path().join("tool");
    std::fs::write(&script, "#!/bin/sh\necho 'tool 1.2.3'\necho more\n").unwrap();
    set_executable(&script);
    assert_eq!(tool_version(script.to_str().unwrap()).await.unwrap(), "tool 1.2.3");
}

#[tokio::test]
async fn run_command_errors() {
    let err =
        run_command(&mut Command::new("/definitely/not/here"), "/definitely/not/here").await.unwrap_err();
    assert!(matches!(err, SourceError::Spawn { .. }));
    assert!(err.to_string().starts_with("cannot start source tool"));
    let err = run_command(Command::new("sh").args(["-c", "echo bad >&2; exit 3"]), "sh").await.unwrap_err();
    match err {
        SourceError::Tool { program, status, stderr } => {
            assert_eq!(program, "sh");
            assert!(status.contains('3'));
            assert_eq!(stderr, "bad");
        }
        other => panic!("{other}"),
    }
}

/// True when the test process runs as root (permission-based tests then behave differently).
pub(crate) fn is_root() -> bool {
    rustix::process::geteuid().is_root()
}

/// Make a freshly written fake tool executable and wait until it can actually
/// be exec'd. Tests run in parallel threads: a concurrent spawn elsewhere in
/// the process can fork while the script's write descriptor is still open,
/// and exec then fails with ETXTBSY until that child has exec'd itself.
pub(crate) fn set_executable(path: &std::path::Path) {
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o755)).unwrap();
    for _ in 0..100 {
        match std::process::Command::new(path).arg("--version").output() {
            Err(e) if e.kind() == std::io::ErrorKind::ExecutableFileBusy => {
                std::thread::sleep(std::time::Duration::from_millis(5))
            }
            _ => return,
        }
    }
    panic!("{} stayed busy", path.display());
}

#[tokio::test]
async fn join_blocking_reports_panics() {
    let ok = join_blocking(tokio::task::spawn_blocking(|| 7)).await.unwrap();
    assert_eq!(ok, 7);
    let err = join_blocking(tokio::task::spawn_blocking(|| -> u8 { panic!("kaboom") })).await.unwrap_err();
    assert!(err.to_string().starts_with("source operation failed"), "{err}");
}

#[test]
fn error_display_and_debug_omit_external_and_database_diagnostics() {
    let sentinel = "MOCK_PASSWORD=do-not-echo";
    let errors = [
        SourceError::Tool { program: sentinel.into(), status: sentinel.into(), stderr: sentinel.into() },
        SourceError::Other(sentinel.into()),
        SourceError::Io(std::io::Error::other(sentinel)),
        SourceError::Spawn { program: sentinel.into(), source: std::io::Error::other(sentinel) },
        SourceError::Sqlite(rusqlite::Error::InvalidParameterName(sentinel.into())),
        SourceError::Pattern { pattern: sentinel.into(), message: sentinel.into() },
    ];
    for error in errors {
        assert!(!error.to_string().contains(sentinel));
        assert!(!format!("{error:?}").contains(sentinel));
    }
}
