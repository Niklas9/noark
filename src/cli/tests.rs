use super::*;
use std::path::Path;

use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn entry(args: &[&str]) -> u8 {
    main_entry(std::iter::once("noark").chain(args.iter().copied()))
}

/// Write a config file with a `files` source and a 0600 credentials file.
fn write_config(dir: &Path, endpoint: &str) -> PathBuf {
    use std::os::unix::fs::PermissionsExt;
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("a.txt"), b"hello").unwrap();
    let creds = dir.join("credentials");
    std::fs::write(&creds, "NOARK_ACCESS_KEY_ID=AKID\nNOARK_SECRET_ACCESS_KEY=secret\n").unwrap();
    std::fs::set_permissions(&creds, std::fs::Permissions::from_mode(0o600)).unwrap();
    let path = dir.join("noark.toml");
    std::fs::write(
        &path,
        format!(
            r#"
[noark]
host = "app1"
schedule = "15 3 * * *"
state_dir = "{state}"
temp_dir = "{temp}"
[storage]
endpoint = "{endpoint}"
region = "r"
bucket = "bucket"
path_style = true
credentials_file = "{creds}"
{encryption}
[[source]]
name = "uploads"
type = "files"
paths = ["{data}"]
"#,
            state = dir.join("state").display(),
            temp = dir.join("temp").display(),
            creds = creds.display(),
            data = data.display(),
            encryption = crate::commands::testutil::encryption_toml(),
        ),
    )
    .unwrap();
    path
}

#[test]
fn version_help_and_usage_errors() {
    assert_eq!(entry(&["version"]), 0);
    assert_eq!(entry(&["--version"]), 0);
    assert_eq!(entry(&["--help"]), 0);
    assert_eq!(entry(&["bogus"]), 1);
    assert_eq!(entry(&["run", "--nope"]), 1);
    assert_eq!(entry(&[]), 1);
}

#[test]
fn missing_or_invalid_config_is_exit_1() {
    let dir = tempfile::tempdir().unwrap();
    assert_eq!(entry(&["--config", dir.path().join("none.toml").to_str().unwrap(), "manifest"]), 1);
    let bad = dir.path().join("bad.toml");
    std::fs::write(&bad, "[noark]\nschedule = \"x\"\n").unwrap();
    assert_eq!(entry(&["--config", bad.to_str().unwrap(), "check"]), 1);
    assert_eq!(entry(&["--log-format", "json", "--config", bad.to_str().unwrap(), "run"]), 1);
}

#[test]
fn manifest_and_dry_run_need_no_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), "http://127.0.0.1:1");
    std::fs::remove_file(dir.path().join("credentials")).unwrap();
    let c = config.to_str().unwrap();
    assert_eq!(entry(&["--config", c, "manifest"]), 0);
    assert_eq!(entry(&["--config", c, "run", "--dry-run"]), 0);
    assert_eq!(entry(&["--config", c, "run", "--dry-run", "--only", "nope"]), 1);
    // Real run and check fail on the missing credentials file (exit 1).
    assert_eq!(entry(&["--config", c, "run"]), 1);
    assert_eq!(entry(&["--config", c, "check"]), 1);
}

#[test]
fn run_and_check_against_a_mock_bucket() {
    // The mock server lives on this runtime; main_entry builds its own.
    let rt = tokio::runtime::Runtime::new().unwrap();
    let server = rt.block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("PUT"))
            .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"e\""))
            .mount(&server)
            .await;
        server
    });
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), &server.uri());
    let c = config.to_str().unwrap();
    assert_eq!(entry(&["--config", c, "check"]), 0);
    assert_eq!(entry(&["--config", c, "run"]), 0);
    assert_eq!(entry(&["--config", c, "run", "--only", "uploads", "--log-format", "json"]), 0);
    let loaded = Config::load_for_inspection(&config).unwrap();
    let payload = dir.path().join("retry-payload");
    std::fs::write(&payload, crate::commands::testutil::age_payload()).unwrap();
    let queued = crate::spool::Spool::configured(&loaded)
        .add(
            &payload,
            "uploads",
            vec!["daily/app1/uploads/retry".into()],
            crate::storage::ObjectMetadata::new(),
            jiff::Timestamp::now(),
        )
        .unwrap();
    assert_eq!(entry(&["--config", c, "spool", "retry", "--id", &queued.id]), 0);
    let requests = rt.block_on(server.received_requests()).unwrap();
    let keys: Vec<String> = requests.iter().map(|r| r.url.path().to_string()).collect();
    assert!(keys.iter().any(|k| k.starts_with("/bucket/probe/app1/")), "{keys:?}");
    assert!(keys.iter().any(|k| k.starts_with("/bucket/daily/app1/uploads/")), "{keys:?}");
    assert!(keys.iter().any(|k| k == "/bucket/manifest/app1/manifest.json"), "{keys:?}");
    assert!(requests.iter().all(|r| r.method == "PUT"), "write-only");
    assert!(dir.path().join("state").join("state.json").exists());

    // A bucket that rejects everything: check fails (1), run spools (3).
    let denied = rt.block_on(async {
        let server = MockServer::start().await;
        Mock::given(method("PUT")).respond_with(ResponseTemplate::new(403)).mount(&server).await;
        server
    });
    let dir2 = tempfile::tempdir().unwrap();
    let config2 = write_config(dir2.path(), &denied.uri());
    let c2 = config2.to_str().unwrap();
    assert_eq!(entry(&["--config", c2, "check"]), 1);
    assert_eq!(entry(&["--config", c2, "run"]), 3);
    assert!(dir2.path().join("state").join("spool").is_dir());
}

#[test]
fn logging_init_is_idempotent() {
    init_logging(LogFormat::Human);
    init_logging(LogFormat::Json);
    init_logging(LogFormat::Human);
}

#[test]
fn invalid_run_can_emit_a_machine_result() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing.toml");
    assert_eq!(entry(&["--config", path.to_str().unwrap(), "run", "--result-json"]), 1);
    assert_eq!(entry(&["run", "--dry-run", "--result-json"]), 1);
}

#[test]
fn queue_inspection_and_local_mutations_need_no_credentials_or_live_sources() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), "http://127.0.0.1:1");
    std::fs::remove_file(dir.path().join("credentials")).unwrap();
    std::fs::remove_dir_all(dir.path().join("data")).unwrap();
    let c = config.to_str().unwrap();
    assert_eq!(entry(&["--config", c, "spool", "list", "--json"]), 0);
    assert_eq!(entry(&["--config", c, "spool", "verify"]), 0);
    assert!(!dir.path().join("state").exists());
    assert_eq!(entry(&["--config", c, "spool", "discard", "--id", "missing"]), 1);
    assert_eq!(entry(&["--config", c, "spool", "discard", "--id", "missing", "--confirm"]), 1);
    assert_eq!(entry(&["--config", c, "spool", "acknowledge", "--incident", "missing"]), 1);
    assert_eq!(entry(&["--config", c, "spool", "retry", "--id", "missing"]), 1);
}

#[test]
fn status_needs_neither_credentials_nor_sources_and_reports_health_in_the_document() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), "http://127.0.0.1:1");
    std::fs::remove_file(dir.path().join("credentials")).unwrap();
    std::fs::remove_dir_all(dir.path().join("data")).unwrap();
    let c = config.to_str().unwrap();
    assert_eq!(entry(&["--config", c, "status", "--json"]), 0);
    assert_eq!(entry(&["--config", c, "status", "--only", "uploads"]), 0);
    assert_eq!(entry(&["--config", c, "status", "--only", "unknown"]), 1);
    assert!(!dir.path().join("state").exists());
    assert!(!dir.path().join("temp").exists());
}
