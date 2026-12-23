use super::*;
use std::os::unix::fs::PermissionsExt;

fn private_file(dir: &Path, text: &str) -> PathBuf {
    let path = dir.join("credentials");
    std::fs::write(&path, text).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}

#[test]
fn environment_wins_and_the_writer_key_is_never_read() {
    let env = |k: &str| match k {
        "NOARK_RECOVERY_ACCESS_KEY_ID" => Some("reader".into()),
        "AWS_SECRET_ACCESS_KEY" => Some("s3cr3t-value".into()),
        "NOARK_RECOVERY_SESSION_TOKEN" => Some("t0ken-value".into()),
        "NOARK_ACCESS_KEY_ID" | "NOARK_SECRET_ACCESS_KEY" => Some("writer".into()),
        _ => None,
    };
    let creds = load(env, None).unwrap();
    assert_eq!(creds.access_key_id, "reader");
    assert_eq!(creds.session_token.as_deref(), Some("t0ken-value"));
    let debug = format!("{creds:?}");
    assert!(!debug.contains("s3cr3t") && !debug.contains("t0ken") && debug.contains("<redacted>"));
    let writer_only =
        |k: &str| k.starts_with("NOARK_").then(|| "writer".to_string()).filter(|_| !k.contains("RECOVERY"));
    assert!(matches!(load(writer_only, None), Err(CredentialsError::Missing)));
    let empty = |_: &str| Some(String::new());
    assert!(matches!(load(empty, None), Err(CredentialsError::Missing)));
    let no_token =
        |k: &str| (k != "NOARK_RECOVERY_SESSION_TOKEN" && k != "AWS_SESSION_TOKEN").then(|| "x".to_string());
    assert_eq!(load(no_token, None).unwrap().session_token, None);
}

#[test]
fn credentials_files_must_be_private_and_complete() {
    let dir = tempfile::tempdir().unwrap();
    let none = |_: &str| None;
    let path = private_file(
        dir.path(),
        "# read-only key\n\nNOARK_RECOVERY_ACCESS_KEY_ID = \"id\"\nAWS_SECRET_ACCESS_KEY='secret'\n",
    );
    let creds = load(none, Some(&path)).unwrap();
    assert_eq!((creds.access_key_id.as_str(), creds.secret_access_key.as_str()), ("id", "secret"));
    assert_eq!(creds.session_token, None);

    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o640)).unwrap();
    assert!(matches!(load(none, Some(&path)), Err(CredentialsError::Permissions { .. })));
    assert_eq!(read_private(&path), Err(PrivateError::Shared));

    let missing = dir.path().join("absent");
    let error = load(none, Some(&missing)).unwrap_err();
    assert!(matches!(error, CredentialsError::Read { kind: std::io::ErrorKind::NotFound, .. }));
    assert!(error.to_string().contains("absent"));

    for (text, expected_line) in [("garbage\n", 1), ("A=1\n=value\n", 2)] {
        let path = private_file(dir.path(), text);
        assert!(
            matches!(load(none, Some(&path)), Err(CredentialsError::Malformed { line, .. }) if line == expected_line)
        );
    }
    let path = private_file(dir.path(), "AWS_ACCESS_KEY_ID=id\n");
    assert!(matches!(
        load(none, Some(&path)),
        Err(CredentialsError::MissingKey { key: "NOARK_RECOVERY_SECRET_ACCESS_KEY", .. })
    ));
    let path = private_file(dir.path(), "AWS_SECRET_ACCESS_KEY=s\n");
    assert!(matches!(
        load(none, Some(&path)),
        Err(CredentialsError::MissingKey { key: "NOARK_RECOVERY_ACCESS_KEY_ID", .. })
    ));
    let path =
        private_file(dir.path(), "AWS_ACCESS_KEY_ID=id\nAWS_SECRET_ACCESS_KEY=s\nAWS_SESSION_TOKEN=t\n");
    assert!(load_from_process_env(Some(&path)).is_ok());
    let unreadable = dir.path().join("dir");
    std::fs::create_dir(&unreadable).unwrap();
    std::fs::set_permissions(&unreadable, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(matches!(read_private(&unreadable), Err(PrivateError::Io(_))));
}
