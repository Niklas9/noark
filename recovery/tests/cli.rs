//! The binary itself: exit codes and output streams.

use assert_cmd::Command;

#[test]
fn version_prints_on_stdout_and_usage_errors_exit_1() {
    let output = Command::cargo_bin("noark-recovery").unwrap().arg("version").output().unwrap();
    assert!(output.status.success());
    assert!(String::from_utf8(output.stdout).unwrap().starts_with("noark-recovery "));
    Command::cargo_bin("noark-recovery").unwrap().arg("bogus").assert().code(1);
    Command::cargo_bin("noark-recovery")
        .unwrap()
        .args(["--config", "/nonexistent/config.toml", "scan"])
        .assert()
        .code(1)
        .stdout("");
}

const CREDENTIAL_VARS: [&str; 6] = [
    "NOARK_RECOVERY_ACCESS_KEY_ID",
    "NOARK_RECOVERY_SECRET_ACCESS_KEY",
    "NOARK_RECOVERY_SESSION_TOKEN",
    "AWS_ACCESS_KEY_ID",
    "AWS_SECRET_ACCESS_KEY",
    "AWS_SESSION_TOKEN",
];

/// The binary with no inherited credentials.
fn clean() -> Command {
    let mut command = Command::cargo_bin("noark-recovery").unwrap();
    for var in CREDENTIAL_VARS {
        command.env_remove(var);
    }
    command
}

fn unreachable_config(dir: &std::path::Path, extra_storage: &str) -> std::path::PathBuf {
    let config = dir.join("config.toml");
    std::fs::write(
        &config,
        format!(
            r#"
[companion]
ledger = "{0}/ledger.sqlite3"
scratch_dir = "{0}/scratch"
[storage]
endpoint = "http://127.0.0.1:1"
region = "us-east-1"
bucket = "backups"
path_style = true
{1}
[[host]]
name = "app1"
schedule = "15 3 * * *"
grace = "6h"
[[host.source]]
name = "app-db"
type = "postgres"
"#,
            dir.display(),
            extra_storage
        ),
    )
    .unwrap();
    config
}

#[test]
fn scan_with_an_unreachable_bucket_is_unknown_evidence_exit_2() {
    let dir = tempfile::tempdir().unwrap();
    let config = unreachable_config(dir.path(), "");
    let output = clean()
        .env("NOARK_RECOVERY_ACCESS_KEY_ID", "reader")
        .env("NOARK_RECOVERY_SECRET_ACCESS_KEY", "never-printed")
        .args(["--config", config.to_str().unwrap(), "scan", "--json"])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2));
    let json: serde_json::Value = serde_json::from_slice(&output.stdout).unwrap();
    assert_eq!(json["hosts"][0]["failure"], "storage_unavailable");
    assert!(!String::from_utf8_lossy(&output.stderr).contains("never-printed"));
}

#[test]
fn credentials_come_from_a_private_file_or_the_run_fails_before_any_request() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let config = unreachable_config(dir.path(), "");
    let output = clean().args(["--config", config.to_str().unwrap(), "scan"]).output().unwrap();
    assert_eq!(output.status.code(), Some(1));
    assert!(String::from_utf8_lossy(&output.stderr).contains("no credentials"));
    let file = dir.path().join("credentials");
    std::fs::write(&file, "AWS_ACCESS_KEY_ID=r\nAWS_SECRET_ACCESS_KEY=never-printed\n").unwrap();
    std::fs::set_permissions(&file, std::fs::Permissions::from_mode(0o600)).unwrap();
    let config = unreachable_config(dir.path(), &format!("credentials_file = \"{}\"", file.display()));
    let output = clean().args(["--config", config.to_str().unwrap(), "scan"]).output().unwrap();
    assert_eq!(output.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&output.stdout).contains("incomplete (storage_unavailable)"));
    assert!(!String::from_utf8_lossy(&output.stderr).contains("never-printed"));
}

#[test]
fn check_verify_and_acknowledge_run_from_the_binary() {
    let dir = tempfile::tempdir().unwrap();
    let config = unreachable_config(dir.path(), "");
    let config = config.to_str().unwrap();
    let check = clean().args(["--config", config, "check", "--json"]).output().unwrap();
    assert_eq!(check.status.code(), Some(2), "never scanned is unknown evidence");
    let json: serde_json::Value = serde_json::from_slice(&check.stdout).unwrap();
    assert_eq!(json["satisfied"], false);
    let verify = clean()
        .env("NOARK_RECOVERY_ACCESS_KEY_ID", "reader")
        .env("NOARK_RECOVERY_SECRET_ACCESS_KEY", "s")
        .args(["--config", config, "verify"])
        .output()
        .unwrap();
    assert_eq!(verify.status.code(), Some(0), "nothing catalogued, nothing to verify");
    assert!(String::from_utf8_lossy(&verify.stdout).contains("0 verified, 0 deferred"));
    clean()
        .args(["--config", config, "acknowledge", "--host", "app1", "--kind", "k", "--subject", "s"])
        .assert()
        .code(1);
}

#[test]
fn recovery_commands_run_from_the_binary() {
    let dir = tempfile::tempdir().unwrap();
    let config = unreachable_config(dir.path(), "");
    let config = config.to_str().unwrap();
    let plan = dir.path().join("plan.json");
    let output = clean()
        .args(["--config", config, "recover", "plan", "--host", "app1", "--source", "app-db"])
        .args(["--output", plan.to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(2), "nothing catalogued, nothing to plan");
    assert!(!plan.exists());
    std::fs::write(&plan, "{}").unwrap();
    let output = clean()
        .env("NOARK_RECOVERY_ACCESS_KEY_ID", "reader")
        .env("NOARK_RECOVERY_SECRET_ACCESS_KEY", "s")
        .args(["--config", config, "recover", "prepare", "--plan", plan.to_str().unwrap()])
        .args(["--target", dir.path().join("bundle").to_str().unwrap()])
        .output()
        .unwrap();
    assert_eq!(output.status.code(), Some(1), "an invalid plan is a setup failure");
    let drill = clean()
        .env("NOARK_RECOVERY_ACCESS_KEY_ID", "reader")
        .env("NOARK_RECOVERY_SECRET_ACCESS_KEY", "s")
        .args(["--config", config, "drill", "--host", "app1", "--source", "app-db"])
        .output()
        .unwrap();
    assert_eq!(drill.status.code(), Some(1), "no restore profile configured");
}
