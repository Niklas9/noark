//! Smoke tests through the real binary.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;

fn noark() -> Command {
    Command::cargo_bin("noark").unwrap()
}

/// Every config needs post-quantum recipients; a fresh one per call is fine.
fn encryption() -> String {
    format!("[encryption]\nrecipients = [\"{}\"]", age::pq::Identity::generate().to_public())
}

/// A config with one `files` source over `dir/data` and state/temp dirs under `dir`.
/// Adds an `[encryption]` section unless `extra` brings its own.
fn write_config(dir: &Path, extra: &str) -> PathBuf {
    let data = dir.join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("a.txt"), b"hello").unwrap();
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
endpoint = "http://127.0.0.1:1"
region = "r"
bucket = "bucket"
path_style = true
{encryption}
[tiers]
weekly = "sun"
monthly = 1
[[source]]
name = "uploads"
type = "files"
paths = ["{data}"]
{extra}
"#,
            state = dir.join("state").display(),
            temp = dir.join("temp").display(),
            data = data.display(),
            encryption = if extra.contains("[encryption]") { String::new() } else { encryption() },
        ),
    )
    .unwrap();
    path
}

#[test]
fn version() {
    noark().arg("version").assert().success().stdout(format!("noark {}\n", env!("CARGO_PKG_VERSION")));
    noark().arg("--version").assert().success().stdout(predicate::str::starts_with("noark "));
}

#[test]
fn usage_error_is_exit_1() {
    noark().assert().code(1).stderr(predicate::str::contains("Usage"));
    noark().arg("bogus").assert().code(1);
}

#[test]
fn check_with_a_broken_config() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("noark.toml");
    let broken =
        "[noark]\nschedule = \"not cron\"\n[storage]\nendpoint = \"x\"\nregion = \"r\"\nbucket = \"b\"\n";
    // Without [encryption] noark refuses before anything else: there is no plaintext mode.
    std::fs::write(&path, broken).unwrap();
    noark()
        .args(["--config", path.to_str().unwrap(), "check"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("missing [encryption] section"));
    std::fs::write(&path, format!("{broken}{}\n", encryption())).unwrap();
    noark()
        .args(["--config", path.to_str().unwrap(), "check"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("invalid config"))
        .stderr(predicate::str::contains("noark.schedule"))
        .stderr(predicate::str::contains("storage.endpoint"))
        .stderr(predicate::str::contains("at least one [[source]]"));
    noark()
        .args(["--config", dir.path().join("missing.toml").to_str().unwrap(), "check"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("cannot read config file"));
}

#[test]
fn check_without_credentials_is_exit_1() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), "");
    noark()
        .env_remove("NOARK_ACCESS_KEY_ID")
        .env_remove("AWS_ACCESS_KEY_ID")
        .args(["--config", config.to_str().unwrap(), "check"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("no credentials"));
}

#[test]
fn dry_run_prints_keys_and_tiers() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), "");
    noark()
        .env("NOARK_FAKE_NOW", "2026-09-11T03:15:42Z")
        .args(["--config", config.to_str().unwrap(), "run", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("uploads (files): ok [builtin] 1 files, 1 other entries"))
        .stdout(predicate::str::contains("would write daily/app1/uploads/2026-09-11T031542Z-PREVIEW.tar.zst"))
        .stdout(predicate::str::contains(
            "would write weekly/app1/uploads/2026-09-11T031542Z-PREVIEW.tar.zst",
        ))
        .stdout(predicate::str::contains(
            "would write monthly/app1/uploads/2026-09-11T031542Z-PREVIEW.tar.zst",
        ));
    assert!(!dir.path().join("state").exists(), "dry run writes nothing");
    noark()
        .args(["--config", config.to_str().unwrap(), "run", "--dry-run", "--only", "nope"])
        .assert()
        .code(1)
        .stderr(predicate::str::contains("--only nope"));
    noark()
        .env("NOARK_FAKE_NOW", "garbage")
        .args(["--config", config.to_str().unwrap(), "run", "--dry-run"])
        .assert()
        .code(1);
}

#[test]
fn manifest_prints_json() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), "");
    let output = noark()
        .env("NOARK_FAKE_NOW", "2026-09-11T03:15:42Z")
        .args(["--config", config.to_str().unwrap(), "manifest"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let json: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(json["host"], "app1");
    assert_eq!(json["generated_at"], "2026-09-11T03:15:42Z");
    assert_eq!(json["tiers"], serde_json::json!({"daily": true, "weekly": "sun", "monthly": 1}));
    assert_eq!(json["sources"][0]["key_prefix"], "daily/app1/uploads/");
}

#[test]
fn encrypted_preview_and_invalid_recipient_redaction() {
    use age::secrecy::ExposeSecret;
    let dir = tempfile::tempdir().unwrap();
    let identity = age::pq::Identity::generate();
    let config =
        write_config(dir.path(), &format!("[encryption]\nrecipients = [\"{}\"]", identity.to_public()));
    noark()
        .args(["--config", config.to_str().unwrap(), "run", "--dry-run"])
        .assert()
        .success()
        .stdout(predicate::str::contains("encryption: age post-quantum (ML-KEM-768 + X25519)"))
        .stdout(predicate::str::contains(".tar.zst.age"));
    let secret = identity.to_string();
    let config =
        write_config(dir.path(), &format!("[encryption]\nrecipients = [\"{}\"]", secret.expose_secret()));
    for args in [vec!["run"], vec!["run", "--dry-run"], vec!["check"]] {
        let output = noark().args(["--config", config.to_str().unwrap()]).args(args).output().unwrap();
        assert_eq!(output.status.code(), Some(1));
        assert!(!String::from_utf8_lossy(&output.stdout).contains(secret.expose_secret()));
        assert!(!String::from_utf8_lossy(&output.stderr).contains(secret.expose_secret()));
    }
    assert!(!dir.path().join("state").exists());
    assert!(!dir.path().join("temp").exists());
}

#[test]
fn result_json_is_one_document_even_when_configuration_is_invalid() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("missing");
    let output = noark()
        .args(["--config", path.to_str().unwrap(), "run", "--result-json", "--log-format", "json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1));
    let result: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(result["schema_version"], 1);
    assert_eq!(result["exit_code"], 1);
    assert_eq!(result["full_backup_complete"], false);
    assert_eq!(result["local_result_saved"], false);
    assert!(result["run_id"].is_null());
    assert_eq!(result["reasons"][0], "setup_failed");
}

#[test]
fn status_json_is_one_document_without_source_files_or_credentials() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path(), "");
    std::fs::remove_dir_all(dir.path().join("data")).unwrap();
    let output = noark()
        .args(["--config", config.to_str().unwrap(), "status", "--json"])
        .env_remove("NOARK_ACCESS_KEY_ID")
        .env_remove("NOARK_SECRET_ACCESS_KEY")
        .env_remove("AWS_ACCESS_KEY_ID")
        .env_remove("AWS_SECRET_ACCESS_KEY")
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    let value: serde_json::Value = serde_json::from_slice(&output).unwrap();
    assert_eq!(value["never_run"], true);
    assert_eq!(value["remote_health"], "not_checked");
    assert!(!dir.path().join("state").exists());
    assert!(!dir.path().join("temp").exists());
}
