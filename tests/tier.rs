//! Tier behaviour across runs, driven through the binary with the fake clock.
//! Uploads go to a closed port, so every run spools; the dry run reports what
//! is due based on the state file the previous runs wrote.

use std::path::{Path, PathBuf};

use assert_cmd::Command;
use predicates::prelude::*;

/// Every config needs post-quantum recipients; a fresh one per call is fine.
fn encryption() -> String {
    format!("[encryption]\nrecipients = [\"{}\"]", age::pq::Identity::generate().to_public())
}

fn write_config(dir: &Path) -> PathBuf {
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
"#,
            state = dir.join("state").display(),
            temp = dir.join("temp").display(),
            data = data.display(),
            encryption = encryption(),
        ),
    )
    .unwrap();
    path
}

fn dry_run(config: &Path, now: &str) -> String {
    let output = Command::cargo_bin("noark")
        .unwrap()
        .env("NOARK_FAKE_NOW", now)
        .args(["--config", config.to_str().unwrap(), "run", "--dry-run"])
        .assert()
        .success()
        .get_output()
        .stdout
        .clone();
    String::from_utf8(output).unwrap()
}

/// Write a state file as if a run at `now` had uploaded `tiers`.
fn record(dir: &Path, now: &str, tiers: &[&str]) {
    let state_dir = dir.join("state");
    std::fs::create_dir_all(&state_dir).unwrap();
    let mut source = serde_json::Map::new();
    for tier in tiers {
        source.insert((*tier).to_string(), serde_json::Value::String(now.to_string()));
    }
    let state = serde_json::json!({ "sources": { "uploads": source } });
    std::fs::write(state_dir.join("state.json"), serde_json::to_string(&state).unwrap()).unwrap();
}

#[test]
fn tiers_follow_the_state_file_across_runs() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());

    // First run: everything due.
    let out = dry_run(&config, "2026-09-11T03:15:42Z");
    assert!(out.contains("would write daily/"), "{out}");
    assert!(out.contains("would write weekly/"), "{out}");
    assert!(out.contains("would write monthly/"), "{out}");

    // Same day after a full upload: daily only.
    record(dir.path(), "2026-09-11T03:15:42Z", &["daily", "weekly", "monthly"]);
    let out = dry_run(&config, "2026-09-11T22:00:00Z");
    assert!(out.contains("would write daily/"), "{out}");
    assert!(!out.contains("weekly/") && !out.contains("monthly/"), "{out}");

    // Sunday starts a new weekly period.
    let out = dry_run(&config, "2026-09-13T03:15:42Z");
    assert!(out.contains("would write weekly/app1/uploads/2026-09-13T031542Z-PREVIEW.tar.zst"), "{out}");
    assert!(!out.contains("monthly/"), "{out}");

    // The 1st was missed; the 3rd still produces a monthly.
    let out = dry_run(&config, "2026-10-03T03:15:42Z");
    assert!(out.contains("would write monthly/app1/uploads/2026-10-03T031542Z-PREVIEW.tar.zst"), "{out}");
}

#[test]
fn a_real_run_against_a_closed_port_spools_and_exits_3() {
    let dir = tempfile::tempdir().unwrap();
    let config = write_config(dir.path());
    Command::cargo_bin("noark")
        .unwrap()
        .env("NOARK_FAKE_NOW", "2026-09-11T03:15:42Z")
        .env("NOARK_ACCESS_KEY_ID", "AKID")
        .env("NOARK_SECRET_ACCESS_KEY", "secret")
        .args(["--config", config.to_str().unwrap(), "run"])
        .assert()
        .code(3)
        .stderr(predicate::str::contains("spooled for the next run"));
    let entries = noark::spool::Spool::new(&dir.path().join("state")).list().unwrap();
    assert_eq!(entries.len(), 2, "the artifact and run report");
    let artifact = entries.iter().find(|e| e.keys[0].starts_with("daily/")).unwrap();
    assert_eq!(artifact.keys.len(), 3, "all three tiers remain pending");
    let report = entries.iter().find(|e| e.keys[0].starts_with("runs/")).unwrap();
    assert_eq!(report.keys.len(), 1);
    assert_eq!(std::fs::read_dir(dir.path().join("temp")).unwrap().count(), 0, "temp dir is clean");
}
