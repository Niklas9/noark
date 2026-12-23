use super::*;

#[test]
fn select_sources_by_name() {
    let dir = tempfile::tempdir().unwrap();
    let config = testutil::config_in(dir.path(), "");
    assert_eq!(select_sources(&config, &[]).unwrap().len(), 1);
    assert_eq!(select_sources(&config, &["uploads".into()]).unwrap()[0].name(), "uploads");
    let err = select_sources(&config, &["nope".into()]).unwrap_err();
    assert!(err.to_string().contains("--only nope"));
}

#[test]
fn prepare_dirs_creates_and_reports() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = testutil::config_in(dir.path(), "");
    prepare_dirs(&config).unwrap();
    assert!(dir.path().join("state").is_dir() && dir.path().join("temp").is_dir());
    // A file where a directory should be.
    std::fs::write(dir.path().join("blocked"), b"x").unwrap();
    config.noark.temp_dir = dir.path().join("blocked");
    let err = prepare_dirs(&config).unwrap_err();
    assert!(err.to_string().contains("cannot create directory"));
}
