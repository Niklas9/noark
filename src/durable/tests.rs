use super::*;

#[test]
fn private_atomic_records_and_migration_copy() {
    let dir = tempfile::tempdir().unwrap();
    let managed = dir.path().join("managed");
    private_dir(&managed).unwrap();
    private_dir(&managed).unwrap();
    let path = managed.join("record");
    replace(&path, b"first").unwrap();
    assert_eq!(read(&path).unwrap(), b"first");
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    preserve(&managed.join("old"), b"first").unwrap();
    preserve(&managed.join("old"), b"second").unwrap();
    assert_eq!(read(&managed.join("old")).unwrap(), b"first");
    replace(&path, b"second").unwrap();
    assert_eq!(read(&path).unwrap(), b"second");
    assert_eq!(std::fs::read_dir(&managed).unwrap().count(), 2);
}

#[test]
fn reject_unsafe_paths_and_bound_records() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("record");
    let oversized = vec![0; MAX_RECORD_BYTES as usize + 1];
    assert!(replace(&path, &oversized).is_err());
    std::fs::write(&path, &oversized).unwrap();
    assert!(read(&path).is_err());
    assert!(read(dir.path()).is_err());
    assert!(read(&dir.path().join("missing")).is_err());
    assert!(replace(&dir.path().join("missing/record"), b"x").is_err());
    assert!(replace(dir.path(), b"x").is_err());
    assert!(preserve(&dir.path().join("missing/copy"), b"x").is_err());
    assert!(private_dir(&path).is_err());
    let public = dir.path().join("public");
    std::fs::create_dir(&public).unwrap();
    std::fs::set_permissions(&public, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(private_dir(&public).is_err());
    let link = dir.path().join("link");
    std::os::unix::fs::symlink(&path, &link).unwrap();
    assert!(read(&link).is_err());
    replace(&link, b"safe replacement").unwrap();
    assert_eq!(read(&link).unwrap(), b"safe replacement");
    assert_eq!(std::fs::metadata(&path).unwrap().len(), oversized.len() as u64);
}

#[test]
fn invalid_record_parents_and_migration_paths_fail() {
    assert!(replace(Path::new("/"), b"x").is_err());
    let dir = tempfile::tempdir().unwrap();
    assert!(preserve(dir.path(), b"x").is_err());
}
