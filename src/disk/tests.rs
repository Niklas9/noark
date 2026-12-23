use super::*;
use std::sync::Mutex;

struct Probe(Mutex<Result<DiskSample, io::ErrorKind>>);
impl DiskProbe for Probe {
    fn sample(&self, _: &Path) -> io::Result<DiskSample> {
        self.0.lock().unwrap().map_err(Into::into)
    }
}
fn sample(fs: u64, bytes: u64, inodes: Option<u64>) -> DiskSample {
    DiskSample { filesystem_id: fs, available_bytes: bytes, available_inodes: inodes }
}
fn limits() -> Limits {
    Limits { min_free_bytes: 100, control_reserve_bytes: 20, max_spool_bytes: Some(1000) }
}

#[test]
fn system_probe_uses_nearest_existing_ancestor_without_creating_paths() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing/nested");
    let observed = SystemDiskProbe.sample(&missing).unwrap();
    assert_eq!(observed.filesystem_id, std::fs::metadata(dir.path()).unwrap().dev());
    assert!(!missing.exists());
    let file = dir.path().join("file");
    std::fs::write(&file, b"x").unwrap();
    assert!(SystemDiskProbe.sample(&file).is_err());
    assert!(SystemDiskProbe.sample(&file.join("child")).is_err());
    assert!(SystemDiskProbe.sample(Path::new("")).is_err());
}

#[test]
fn raw_watch_rejects_probe_failure_and_inode_exhaustion() {
    let probe = Arc::new(Probe(Mutex::new(Err(io::ErrorKind::PermissionDenied))));
    let watch = RawWatch { probe: probe.clone(), path: "/scratch".into(), floor: 100 };
    assert_eq!(watch.check(0).unwrap_err().reason, DiskReason::ProbeUnavailable);
    *probe.0.lock().unwrap() = Ok(sample(1, 1000, Some(1)));
    assert_eq!(watch.check(0).unwrap_err().reason, DiskReason::Inodes);
    *probe.0.lock().unwrap() = Ok(sample(1, 1000, None));
    assert!(watch.check(900).is_ok());
    assert_eq!(watch.check(901).unwrap_err().reason, DiskReason::FreeSpace);
}

#[test]
fn admission_combines_shared_filesystems_and_reserves_space_and_inodes() {
    let limits = limits();
    let spool = sample(1, 620, Some(10));
    let raw = sample(1, 620, Some(10));
    assert_eq!(limits.admit(spool, raw, 100, 200, 300), Ok(()));
    assert_eq!(limits.admit(spool, raw, 100, 200, 301).unwrap_err().reason, DiskReason::FreeSpace);
    assert_eq!(
        limits.admit(sample(1, 620, Some(9)), raw, 100, 200, 300).unwrap_err().reason,
        DiskReason::Inodes
    );
    let separate = sample(2, 400, Some(2));
    assert!(limits.admit(spool, separate, 100, 200, 300).is_ok());
    assert_eq!(
        limits.admit(spool, sample(2, 399, None), 100, 200, 300).unwrap_err().reason,
        DiskReason::FreeSpace
    );
    assert_eq!(
        limits.admit(spool, sample(2, 400, Some(1)), 100, 200, 300).unwrap_err().reason,
        DiskReason::Inodes
    );
    assert!(limits.admit(spool, sample(2, 0, Some(0)), 100, 200, 0).is_ok());
    assert!(limits.admit(sample(1, 620, None), raw, 100, 200, 300).is_ok());
    assert_eq!(limits.admit(spool, raw, 800, 200, 0).unwrap_err().reason, DiskReason::SpoolCapacity);
    assert!(limits.check_cap(980, 0, false).is_ok());
    assert!(limits.check_cap(980, 1, false).is_err());
    assert!(limits.check_cap(980, 20, true).is_ok());
    assert!(limits.check_cap(1000, 1, true).is_err());
    assert!(limits.check_cap(u64::MAX, 1, true).is_err());
    assert!(add(u64::MAX, 1).is_err());
    assert_eq!(estimate(Some(101), 500, 25).unwrap(), 127);
    assert_eq!(estimate(Some(0), 500, 25).unwrap(), 625);
    assert_eq!(estimate(None, 500, 0).unwrap(), 500);
    assert!(estimate(Some(u64::MAX), 500, 25).is_err());
}

#[test]
fn controlled_writes_enforce_actual_byte_boundaries_and_preserve_inner_bytes() {
    let probe = Arc::new(Probe(Mutex::new(Ok(sample(1, 10_000, Some(100))))));
    let budget = WriteBudget::new(probe.clone(), PathBuf::from("/queue"), limits(), 970, false).unwrap();
    let mut writer = GuardedWriter::new(Vec::new(), Some(budget));
    writer.write_all(b"0123456789").unwrap();
    assert!(writer.write_all(b"x").is_err());
    assert_eq!(writer.inner, b"0123456789");
    assert_eq!(writer.write(&[]).unwrap(), 0);
    writer.flush().unwrap();
    let budget = WriteBudget::new(probe, PathBuf::from("/queue"), limits(), 980, true).unwrap();
    let mut control = GuardedWriter::new(Vec::new(), Some(budget));
    control.write_all(&[1; 20]).unwrap();
    assert!(control.write_all(&[1]).is_err());
    let mut unbounded = GuardedWriter::new(Vec::new(), None);
    assert_eq!(unbounded.write(&vec![0; CHUNK_BYTES + 1]).unwrap(), CHUNK_BYTES);
}

#[test]
fn reprobing_detects_competing_allocations_and_probe_failure() {
    let probe = Arc::new(Probe(Mutex::new(Ok(sample(1, 200, Some(100))))));
    let mut budget = WriteBudget::new(probe.clone(), PathBuf::from("/queue"), limits(), 0, false).unwrap();
    budget.before(80).unwrap();
    budget.record(80);
    *probe.0.lock().unwrap() = Ok(sample(1, 120, Some(100)));
    assert_eq!(budget.before(1).unwrap_err().reason, DiskReason::FreeSpace);
    *probe.0.lock().unwrap() = Ok(sample(1, 119, Some(100)));
    assert_eq!(budget.before(1).unwrap_err().reason, DiskReason::FreeSpace);
    *probe.0.lock().unwrap() = Err(io::ErrorKind::PermissionDenied);
    assert_eq!(budget.before(1).unwrap_err().reason, DiskReason::ProbeUnavailable);
    *probe.0.lock().unwrap() = Ok(sample(1, 200, None));
    budget.refresh().unwrap();
    budget.since_probe = REPROBE_BYTES;
    budget.before(1).unwrap();
    assert_eq!(budget.since_probe, 0);
    budget.last_probe = Instant::now() - Duration::from_secs(2);
    budget.before(1).unwrap();
    assert!(budget.last_probe.elapsed() < Duration::from_secs(1));
}

#[test]
fn source_estimates_include_raw_database_and_wal_history_and_fail_closed() {
    use crate::bytesize::ByteSize;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("data.sqlite");
    std::fs::write(&db, vec![0; 8192]).unwrap();
    let wal = dir.path().join("data.sqlite-wal");
    std::fs::write(&wal, vec![0; 4096]).unwrap();
    let mut config = crate::commands::testutil::config_in(
        dir.path(),
        &format!("[[source]]\nname='db'\ntype='sqlite'\npath='{}'\n", db.display()),
    );
    config.disk.min_free_bytes = ByteSize(100);
    config.disk.initial_artifact_estimate = ByteSize(1024);
    config.disk.estimate_margin_percent = 0;
    config.spool.control_reserve_bytes = ByteSize(100);
    let probe = Arc::new(Probe(Mutex::new(Ok(sample(1, 200 + 1024 + 8192 + 4096, None)))));
    let mut spool = crate::spool::Spool::configured(&config);
    spool.disk_probe = probe.clone();
    let source = &config.sources[1];
    assert!(admit_source(&config, source, &crate::state::SourceState::default(), &spool).is_ok());
    *probe.0.lock().unwrap() = Ok(sample(1, 200 + 1024 + 8192 + 4095, None));
    assert_eq!(
        admit_source(&config, source, &crate::state::SourceState::default(), &spool).err().unwrap().reason,
        DiskReason::FreeSpace
    );
    *probe.0.lock().unwrap() = Err(io::ErrorKind::PermissionDenied);
    assert_eq!(
        admit_source(&config, source, &crate::state::SourceState::default(), &spool).err().unwrap().reason,
        DiskReason::ProbeUnavailable
    );
    *probe.0.lock().unwrap() = Ok(sample(1, 1 << 30, None));
    let mut state = crate::state::SourceState::default();
    let mut descriptor = crate::artifact::tests::descriptor();
    descriptor.bytes_uncompressed = 2 << 30;
    state.last = Some(crate::state::LastRun {
        at: descriptor.captured_at,
        key: "daily/k".into(),
        bytes: 100,
        sha256: descriptor.sha256.clone(),
        artifact: Some(descriptor),
    });
    assert_eq!(admit_source(&config, source, &state, &spool).err().unwrap().reason, DiskReason::FreeSpace);
    std::fs::remove_file(&wal).unwrap();
    assert!(admit_source(&config, source, &crate::state::SourceState::default(), &spool).is_ok());
    std::os::unix::fs::symlink(&wal, &wal).unwrap();
    assert_eq!(
        admit_source(&config, source, &crate::state::SourceState::default(), &spool).err().unwrap().reason,
        DiskReason::ProbeUnavailable
    );
    std::fs::remove_file(wal).unwrap();
    std::fs::remove_file(db).unwrap();
    assert_eq!(
        admit_source(&config, source, &crate::state::SourceState::default(), &spool).err().unwrap().reason,
        DiskReason::ProbeUnavailable
    );
    std::fs::create_dir_all(spool.dir().join("unknown/nested")).unwrap();
    assert_eq!(
        admit_source(&config, &config.sources[0], &crate::state::SourceState::default(), &spool)
            .err()
            .unwrap()
            .reason,
        DiskReason::IncompleteAccounting
    );
}

#[test]
fn capacity_observations_keep_unknown_probes_and_incomplete_accounting_explicit() {
    use crate::bytesize::ByteSize;
    let dir = tempfile::tempdir().unwrap();
    let mut config = crate::commands::testutil::config_in(dir.path(), "");
    config.disk.min_free_bytes = ByteSize(100);
    config.spool.control_reserve_bytes = ByteSize(100);
    config.spool.max_bytes = Some(ByteSize(1000));
    let probe = Probe(Mutex::new(Ok(sample(1, 2000, Some(100)))));
    let mut queue = crate::spool::scan::Snapshot { bytes: 500, ..Default::default() };
    let observed = CapacityStatus::observe(&config, &queue, &probe);
    assert_eq!(observed.remaining_payload_cap_bytes, Some(400));
    assert_eq!(observed.same_filesystem, Some(true));
    assert!(!observed.needs_attention());
    for available in [99, 199] {
        *probe.0.lock().unwrap() = Ok(sample(1, available, None));
        assert!(CapacityStatus::observe(&config, &queue, &probe).needs_attention());
    }
    *probe.0.lock().unwrap() = Ok(sample(1, 2000, Some(0)));
    assert!(CapacityStatus::observe(&config, &queue, &probe).needs_attention());
    *probe.0.lock().unwrap() = Err(io::ErrorKind::PermissionDenied);
    let unknown = CapacityStatus::observe(&config, &queue, &probe);
    assert!(unknown.needs_attention());
    assert_eq!(unknown.same_filesystem, None);
    assert_eq!(unknown.spool_filesystem.error, Some(DiskReason::ProbeUnavailable));
    *probe.0.lock().unwrap() = Ok(sample(1, 2000, Some(100)));
    queue.bytes = 900;
    assert!(CapacityStatus::observe(&config, &queue, &probe).needs_attention());
    queue.accounting_complete = false;
    let incomplete = CapacityStatus::observe(&config, &queue, &probe);
    assert!(incomplete.needs_attention());
    assert_eq!(incomplete.remaining_payload_cap_bytes, None);
}

#[test]
fn malformed_accounting_probe_failure_and_overflow_cannot_admit_output() {
    use crate::bytesize::ByteSize;
    let dir = tempfile::tempdir().unwrap();
    let mut config = crate::commands::testutil::config_in(dir.path(), "");
    config.disk.min_free_bytes = ByteSize(100);
    config.disk.initial_artifact_estimate = ByteSize(1);
    config.spool.control_reserve_bytes = ByteSize(100);
    let spool = crate::spool::Spool::configured(&config);
    std::fs::create_dir_all(spool.dir().join("unknown/nested")).unwrap();
    assert_eq!(spool.write_budget(false).err().unwrap().reason, DiskReason::IncompleteAccounting);
    std::fs::remove_dir_all(spool.dir()).unwrap();
    std::fs::write(spool.dir(), b"file").unwrap();
    assert_eq!(spool.write_budget(true).err().unwrap().reason, DiskReason::IncompleteAccounting);
    assert_eq!(
        admit_source(&config, &config.sources[0], &crate::state::SourceState::default(), &spool)
            .err()
            .unwrap()
            .reason,
        DiskReason::IncompleteAccounting
    );
    std::fs::remove_file(spool.dir()).unwrap();
    std::fs::write(&config.noark.temp_dir, b"not a directory").unwrap();
    assert_eq!(
        admit_source(&config, &config.sources[0], &crate::state::SourceState::default(), &spool)
            .err()
            .unwrap()
            .reason,
        DiskReason::ProbeUnavailable
    );
    let overflowing = Limits { min_free_bytes: u64::MAX, ..limits() };
    let probe = Arc::new(Probe(Mutex::new(Ok(sample(1, u64::MAX, None)))));
    assert_eq!(
        WriteBudget::new(probe, dir.path().into(), overflowing, 0, false).err().unwrap().reason,
        DiskReason::EstimateOverflow
    );
}

#[test]
fn duckdb_copy_reserves_raw_storage_but_filecopy_does_not() {
    use crate::bytesize::ByteSize;
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("db.duckdb");
    std::fs::write(&db, vec![0; 8192]).unwrap();
    let mut config = crate::commands::testutil::config_in(
        dir.path(),
        &format!("[[source]]\nname='db'\ntype='duckdb'\npath='{}'\n", db.display()),
    );
    config.disk.min_free_bytes = ByteSize(100);
    config.disk.initial_artifact_estimate = ByteSize(100);
    config.spool.control_reserve_bytes = ByteSize(100);
    let mut spool = crate::spool::Spool::configured(&config);
    spool.disk_probe = Arc::new(Probe(Mutex::new(Ok(sample(1, 1000, None)))));
    assert_eq!(
        admit_source(&config, &config.sources[1], &crate::state::SourceState::default(), &spool)
            .err()
            .unwrap()
            .reason,
        DiskReason::FreeSpace
    );
    struct Separate(PathBuf);
    impl DiskProbe for Separate {
        fn sample(&self, path: &Path) -> io::Result<DiskSample> {
            Ok(sample(u64::from(path == self.0), 1 << 30, None))
        }
    }
    spool.disk_probe = Arc::new(Separate(config.noark.temp_dir.clone()));
    let admission =
        admit_source(&config, &config.sources[1], &crate::state::SourceState::default(), &spool).unwrap();
    assert_eq!(admission.raw.unwrap().floor, config.disk.min_free_bytes.0);
    let crate::config::SourceConfig::Duckdb(source) = &mut config.sources[1] else { panic!() };
    source.mode = crate::config::DuckdbMode::Filecopy;
    assert!(admit_source(&config, &config.sources[1], &crate::state::SourceState::default(), &spool).is_ok());
}
