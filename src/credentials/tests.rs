use super::*;
use std::collections::HashMap;
use std::os::unix::fs::PermissionsExt;

fn env_of(pairs: &[(&str, &str)]) -> impl Fn(&str) -> Option<String> {
    let map: HashMap<String, String> = pairs.iter().map(|(k, v)| (k.to_string(), v.to_string())).collect();
    move |k| map.get(k).cloned()
}

fn write_creds(dir: &Path, name: &str, body: &str, mode: u32) -> PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, body).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(mode)).unwrap();
    path
}

#[test]
fn env_takes_precedence_and_supports_aws_aliases() {
    let creds =
        load(env_of(&[("NOARK_ACCESS_KEY_ID", "id"), ("NOARK_SECRET_ACCESS_KEY", "s")]), None).unwrap();
    assert_eq!(creds.access_key_id, "id");
    assert_eq!(creds.secret_access_key, "s");
    assert_eq!(creds.session_token, None);

    let creds = load(
        env_of(&[
            ("AWS_ACCESS_KEY_ID", "aid"),
            ("AWS_SECRET_ACCESS_KEY", "as"),
            ("AWS_SESSION_TOKEN", "tok"),
        ]),
        None,
    )
    .unwrap();
    assert_eq!(creds.access_key_id, "aid");
    assert_eq!(creds.session_token.as_deref(), Some("tok"));
}

#[test]
fn empty_env_values_do_not_count() {
    let err =
        load(env_of(&[("NOARK_ACCESS_KEY_ID", ""), ("NOARK_SECRET_ACCESS_KEY", "s")]), None).unwrap_err();
    assert!(matches!(err, CredentialsError::Missing));
    assert!(err.to_string().contains("NOARK_ACCESS_KEY_ID"));
}

#[test]
fn file_fallback_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_creds(
        dir.path(),
        "creds",
        "# comment\n\nNOARK_ACCESS_KEY_ID = \"quoted id\"\nNOARK_SECRET_ACCESS_KEY='sec'\nNOARK_SESSION_TOKEN=t\n",
        0o600,
    );
    let creds = load(env_of(&[]), Some(&path)).unwrap();
    assert_eq!(creds.access_key_id, "quoted id");
    assert_eq!(creds.secret_access_key, "sec");
    assert_eq!(creds.session_token.as_deref(), Some("t"));
    // Only one env half set: file still wins.
    let creds = load(env_of(&[("NOARK_ACCESS_KEY_ID", "x")]), Some(&path)).unwrap();
    assert_eq!(creds.access_key_id, "quoted id");
    // Debug never prints the secret.
    let dbg = format!("{creds:?}");
    assert!(dbg.contains("quoted id"));
    assert!(!dbg.contains("sec\""));
    assert!(dbg.contains("<redacted>"));
    assert!(!dbg.contains("\"t\""));
}

#[test]
fn file_errors() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("nope");
    let err = load(env_of(&[]), Some(&missing)).unwrap_err();
    assert!(matches!(err, CredentialsError::Read { .. }), "{err}");
    assert!(err.to_string().contains("cannot read credentials file"));

    let loose = write_creds(dir.path(), "loose", "NOARK_ACCESS_KEY_ID=a\n", 0o644);
    let err = load_file(&loose).unwrap_err();
    assert!(matches!(err, CredentialsError::Permissions { .. }));
    assert!(err.to_string().contains("chmod 0600"));

    let bad = write_creds(dir.path(), "bad", "NOARK_ACCESS_KEY_ID=a\nthis is wrong\n", 0o600);
    let err = load_file(&bad).unwrap_err();
    assert!(matches!(err, CredentialsError::Malformed { line: 2, .. }), "{err}");
    assert!(err.to_string().contains("line 2"));

    let no_secret = write_creds(dir.path(), "nosecret", "NOARK_ACCESS_KEY_ID=a\n", 0o600);
    let err = load_file(&no_secret).unwrap_err();
    assert!(matches!(err, CredentialsError::MissingKey { key: "NOARK_SECRET_ACCESS_KEY", .. }));
    assert!(err.to_string().contains("lacks NOARK_SECRET_ACCESS_KEY"));

    let no_id = write_creds(dir.path(), "noid", "NOARK_SECRET_ACCESS_KEY=a\n", 0o600);
    let err = load_file(&no_id).unwrap_err();
    assert!(matches!(err, CredentialsError::MissingKey { key: "NOARK_ACCESS_KEY_ID", .. }));

    let aws = write_creds(dir.path(), "aws", "AWS_ACCESS_KEY_ID=a\nAWS_SECRET_ACCESS_KEY=b\n", 0o600);
    let creds = load_file(&aws).unwrap();
    assert_eq!((creds.access_key_id.as_str(), creds.secret_access_key.as_str()), ("a", "b"));

    // A directory with private mode fails at read time, not at the metadata check.
    let subdir = dir.path().join("sub");
    std::fs::create_dir(&subdir).unwrap();
    std::fs::set_permissions(&subdir, std::fs::Permissions::from_mode(0o700)).unwrap();
    let err = load_file(&subdir).unwrap_err();
    assert!(matches!(err, CredentialsError::Read { .. }), "{err}");
}

#[test]
fn process_env_loader_falls_back_to_file() {
    // The real process env has no NOARK_ keys in the test suite, so the
    // file path is exercised.
    let dir = tempfile::tempdir().unwrap();
    let path = write_creds(dir.path(), "c", "NOARK_ACCESS_KEY_ID=a\nNOARK_SECRET_ACCESS_KEY=b\n", 0o600);
    let creds = load_from_process_env(Some(&path)).unwrap();
    assert_eq!(creds.access_key_id, "a");
}

#[test]
fn key_value_parser_edge_cases() {
    assert_eq!(parse_key_values(""), Ok(vec![]));
    assert_eq!(parse_key_values("K=V=W"), Ok(vec![("K".into(), "V=W".into())]));
    assert_eq!(parse_key_values("K="), Ok(vec![("K".into(), String::new())]));
    assert_eq!(parse_key_values("=V"), Err(1));
    assert_eq!(parse_key_values("ok=1\n\n  # c\nbad"), Err(4));
    assert_eq!(parse_key_values("K=\"unterminated"), Ok(vec![("K".into(), "\"unterminated".into())]));
}
