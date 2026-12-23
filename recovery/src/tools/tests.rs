use super::*;
use std::os::unix::fs::PermissionsExt;

fn script(dir: &Path, name: &str, body: &str) -> std::path::PathBuf {
    let path = dir.join(name);
    std::fs::write(&path, format!("#!/bin/sh\n{body}\n")).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    path
}

fn later(seconds: u64) -> tokio::time::Instant {
    tokio::time::Instant::now() + std::time::Duration::from_secs(seconds)
}

#[tokio::test]
async fn tools_get_arguments_and_only_the_given_environment() {
    let dir = tempfile::tempdir().unwrap();
    let echo =
        script(dir.path(), "echo-env", "printf '%s|%s|%s' \"$1\" \"$ONLY\" \"$HOME\"; echo secret >&2");
    let ran = run(&echo, &[OsStr::new("a b; rm -rf /")], &[("ONLY", OsStr::new("given"))], later(10))
        .await
        .unwrap();
    assert!(ran.success);
    assert_eq!(ran.stdout, b"a b; rm -rf /|given|", "no shell, no inherited environment");
    let fail = script(dir.path(), "fail", "exit 3");
    assert!(!run(&fail, &[], &[], later(10)).await.unwrap().success);
}

#[tokio::test]
async fn output_is_bounded_and_slow_or_missing_tools_are_errors() {
    let dir = tempfile::tempdir().unwrap();
    let loud = script(dir.path(), "loud", "head -c 200000 /dev/zero");
    let ran = run(&loud, &[], &[("PATH", OsStr::new("/usr/bin:/bin"))], later(10)).await.unwrap();
    assert_eq!((ran.stdout.len(), ran.truncated), (MAX_OUTPUT, true));
    let roomy =
        run_bounded(&loud, &[], &[("PATH", OsStr::new("/usr/bin:/bin"))], later(10), 1 << 20).await.unwrap();
    assert_eq!((roomy.stdout.len(), roomy.truncated), (200_000, false));
    let slow = script(dir.path(), "slow", "exec sleep 30");
    let started = std::time::Instant::now();
    let error = run(&slow, &[], &[("PATH", OsStr::new("/usr/bin:/bin"))], later(0)).await.unwrap_err();
    assert_eq!(error, ToolError::Timeout);
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
    assert_eq!(run(&dir.path().join("absent"), &[], &[], later(10)).await, Err(ToolError::Missing));
    let not_executable = dir.path().join("plain");
    std::fs::write(&not_executable, "data").unwrap();
    assert_eq!(run(&not_executable, &[], &[], later(10)).await, Err(ToolError::Failed));
    assert!(!ToolError::Failed.to_string().is_empty());
}
