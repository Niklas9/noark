use super::*;

#[test]
fn second_acquire_fails_until_first_is_dropped() {
    let dir = tempfile::tempdir().unwrap();
    let path = RunLock::path_in(dir.path());
    let first = RunLock::try_acquire(&path).unwrap().expect("first lock");
    assert_eq!(first.path(), path);
    // flock is per open file description, so a second open in the same
    // process behaves exactly like a second process.
    assert!(RunLock::try_acquire(&path).unwrap().is_none());
    drop(first);
    assert!(RunLock::try_acquire(&path).unwrap().is_some());
}

#[test]
fn unwritable_location_is_an_error() {
    let dir = tempfile::tempdir().unwrap();
    let err = RunLock::try_acquire(&dir.path().join("missing").join("noark.lock")).unwrap_err();
    assert_eq!(err.kind(), std::io::ErrorKind::NotFound);
}

#[test]
fn lock_on_a_directory_is_an_error() {
    // Opening a directory for writing fails on the open, exercising the `?`.
    let dir = tempfile::tempdir().unwrap();
    assert!(RunLock::try_acquire(dir.path()).is_err());
}

#[test]
fn other_lock_errors_are_passed_through() {
    let dir = tempfile::tempdir().unwrap();
    let path = RunLock::path_in(dir.path());
    let err = RunLock::try_acquire_with(&path, &|_| {
        Err(std::fs::TryLockError::Error(std::io::Error::other("no locks available")))
    })
    .unwrap_err();
    assert_eq!(err.to_string(), "no locks available");
    let none = RunLock::try_acquire_with(&path, &|_| Err(std::fs::TryLockError::WouldBlock)).unwrap();
    assert!(none.is_none());
}

#[test]
fn a_briefly_held_lock_is_acquired_on_retry() {
    let dir = tempfile::tempdir().unwrap();
    let path = RunLock::path_in(dir.path());
    let calls = std::cell::Cell::new(0);
    let lock = RunLock::try_acquire_with(&path, &|file| {
        calls.set(calls.get() + 1);
        if calls.get() < 3 { Err(std::fs::TryLockError::WouldBlock) } else { file.try_lock() }
    })
    .unwrap();
    assert!(lock.is_some());
    assert_eq!(calls.get(), 3);
}

#[test]
fn read_only_running_probe_never_creates_or_replaces_the_lock() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let path = RunLock::path_in(dir.path());
    assert_eq!(RunLock::running(&path), Some(false));
    assert!(!path.exists());
    let owner = RunLock::try_acquire(&path).unwrap().unwrap();
    assert_eq!(RunLock::running(&path), Some(true));
    drop(owner);
    assert_eq!(RunLock::running(&path), Some(false));
    assert_eq!(
        RunLock::running_with(&path, &|_| Err(std::fs::TryLockError::Error(
            std::io::ErrorKind::Unsupported.into()
        ))),
        None
    );
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert_eq!(RunLock::running(&path), None);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert_eq!(RunLock::running(&link), None);
    assert_eq!(RunLock::running(dir.path()), None);
    assert_eq!(RunLock::running(&path.join("child")), None);
    assert_eq!(std::fs::read(path).unwrap(), b"");
}
