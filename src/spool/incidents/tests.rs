use super::*;

#[test]
fn incidents_persist_and_compact_only_resolved_history() {
    let dir = tempfile::tempdir().unwrap();
    let now: Timestamp = "2026-10-15T12:00:00Z".parse().unwrap();
    let mut log = Incidents::load(dir.path()).unwrap();
    log.record("open", "hash_mismatch", now);
    log.record("open", "hash_mismatch", now);
    assert_eq!(log.unresolved(), 1);
    for n in 0..150 {
        log.record(&format!("done-{n}"), "expired", now);
        log.delivered(&format!("done-{n}"));
    }
    log.save(dir.path()).unwrap();
    let mut log = Incidents::load(dir.path()).unwrap();
    assert_eq!(log.unresolved(), 1);
    assert_eq!(log.records.len(), 101);
    assert_eq!(log.compacted_resolved, 50);
    let id = log.records[0].id.clone();
    log.acknowledge(&id).unwrap();
    assert_eq!(log.unresolved(), 0);
    assert!(log.acknowledge("unknown").is_err());
    log.save(dir.path()).unwrap();
    assert_eq!(Incidents::load(dir.path()).unwrap().compacted_resolved, 51);
    std::fs::write(dir.path().join("incidents.json"), b"bad").unwrap();
    assert!(Incidents::load(dir.path()).is_err());
    std::fs::write(
        dir.path().join("incidents.json"),
        br#"{"schema_version":99,"compacted_resolved":0,"records":[]}"#,
    )
    .unwrap();
    assert!(Incidents::load(dir.path()).is_err());
}

#[test]
fn recurring_incidents_reopen_after_acknowledgement() {
    let dir = tempfile::tempdir().unwrap();
    let mut log = Incidents::default();
    let now: Timestamp = "2026-10-15T12:00:00Z".parse().unwrap();
    log.record("db", "expired", now);
    let id = log.records[0].id.clone();
    log.acknowledge(&id).unwrap();
    log.record("db", "expired", now);
    assert_eq!(log.unresolved(), 1);
    assert_eq!(log.records[0].id, id);
    assert_eq!(log.records[0].reopened, 1);
    assert_eq!(log.records[0].last_reopened_at, Some(now));
    std::fs::create_dir(dir.path().join("incidents.json")).unwrap();
    assert!(Incidents::load(dir.path()).is_err());
}
