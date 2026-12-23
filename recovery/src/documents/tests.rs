use super::*;
use crate::testutil::*;
use serde_json::json;

fn bytes(value: &serde_json::Value) -> Vec<u8> {
    serde_json::to_vec(value).unwrap()
}

#[test]
fn v2_reports_yield_descriptors_and_acknowledged_destinations() {
    let id = run_id("2026-10-15T031502Z");
    let produced = Produced::new(&id, "app-db", b"dump", "2026-10-15T03:15:03Z");
    let mut report = report_v2("app1", &id, "2026-10-15T03:15:02Z", &[&produced], &["daily", "weekly"]);
    report["sources"][0]["uploads"][1]["status"] = json!("failed");
    report["incidents"] = json!([
        {"id": "i1", "entry_id": "e", "reason": "expired", "detected_at": "2026-10-15T03:15:02Z", "resolution": "open"},
        {"id": "i2", "entry_id": "e", "reason": "expired", "detected_at": "2026-10-15T03:15:02Z", "resolution": "delivered"}
    ]);
    report["future_field"] = json!({"ignored": true});
    let facts = parse_report(&bytes(&report), "app1", &id).unwrap();
    assert_eq!((facts.schema_version, facts.work_outcome.as_deref()), (2, Some("success")));
    assert_eq!(facts.artifacts.len(), 1);
    let artifact = &facts.artifacts[0];
    assert_eq!(artifact.origin, Origin::ReportV2);
    assert_eq!(artifact.sha256.as_deref(), Some(sha256(&produced.stored).as_str()));
    assert_eq!(artifact.bytes_stored, Some(produced.stored.len() as u64));
    assert_eq!(artifact.captured_at, ts("2026-10-15T03:15:03Z"));
    assert_eq!(facts.deliveries.len(), 1, "only acknowledged uploads are destinations");
    assert_eq!(facts.deliveries[0].key, produced.key("daily", "app1"));
    assert_eq!(facts.sources, vec![SourceOutcome { name: "app-db".into(), status: "uploaded".into() }]);
    assert_eq!(facts.open_incidents, vec!["i1".to_string()]);
    assert!(facts.rejected.is_empty());
}

#[test]
fn destinations_outside_the_report_identity_are_rejected() {
    let id = run_id("2026-10-15T031502Z");
    let produced = Produced::new(&id, "app-db", b"dump", "2026-10-15T03:15:03Z");
    let mut report =
        report_v2("app1", &id, "2026-10-15T03:15:02Z", &[&produced], &["daily", "weekly", "monthly"]);
    report["sources"][0]["uploads"][0]["key"] = json!(format!("daily/app2/app-db/{id}.pgdump.zst"));
    report["sources"][0]["uploads"][1]["tier"] = json!("monthly");
    report["sources"][0]["uploads"][2]["key"] = json!("../../etc/passwd");
    let facts = parse_report(&bytes(&report), "app1", &id).unwrap();
    assert!(facts.deliveries.is_empty());
    assert_eq!(facts.rejected.len(), 3);

    let mut tampered = report_v2("app1", &id, "2026-10-15T03:15:02Z", &[&produced], &["daily"]);
    tampered["sources"][0]["artifact"]["artifact_id"] = json!("other/app-db");
    let facts = parse_report(&bytes(&tampered), "app1", &id).unwrap();
    assert!(facts.artifacts.is_empty());
    assert_eq!(facts.rejected, vec![format!("descriptor:{id}/app-db")]);
    tampered["sources"][0]["artifact"] = produced.descriptor("app1");
    tampered["sources"][0]["artifact"]["host"] = json!("app2");
    let facts = parse_report(&bytes(&tampered), "app1", &id).unwrap();
    assert_eq!(facts.rejected, vec![format!("descriptor:{id}/app-db")]);
    tampered["sources"][0]["artifact"] = serde_json::Value::Null;
    let facts = parse_report(&bytes(&tampered), "app1", &id).unwrap();
    assert!(facts.artifacts.is_empty() && facts.rejected.is_empty());
    assert_eq!(facts.deliveries.len(), 1, "the destination still names the artifact");
}

#[test]
fn replayed_destinations_keep_their_original_capture() {
    let old = run_id("2026-10-01T031502Z");
    let id = run_id("2026-10-15T031502Z");
    let produced = Produced::new(&old, "app-db", b"old dump", "2026-10-01T03:15:03Z");
    let mut report = report_v2("app1", &id, "2026-10-15T03:15:02Z", &[], &[]);
    report["spool_replay"]["events"] = json!([
        {"entry_id": "e1", "key": produced.key("weekly", "app1"), "artifact": produced.descriptor("app1"),
         "uploaded_at": "2026-10-15T03:15:05Z", "status": "ok", "duration_ms": 1},
        {"entry_id": "e2", "key": format!("daily/app1/legacy/{}.tar.zst", "2026-09-01T031502Z"), "artifact": null,
         "uploaded_at": "2026-10-15T03:15:06Z", "status": "ok", "duration_ms": 1},
        {"entry_id": "e3", "key": format!("runs/app1/{old}.json"), "artifact": null, "uploaded_at": null, "status": "ok", "duration_ms": 1},
        {"entry_id": "e4", "key": produced.key("monthly", "app1"), "artifact": null, "uploaded_at": null, "status": "failed", "duration_ms": 1},
        {"entry_id": "e5", "key": produced.key("daily", "app9"), "artifact": null, "uploaded_at": null, "status": "ok", "duration_ms": 1},
        {"entry_id": "e6", "key": produced.key("daily", "app1"), "artifact": Produced::new(&id, "app-db", b"x", "2026-10-15T03:15:03Z").descriptor("app1"),
         "uploaded_at": null, "status": "ok", "duration_ms": 1}
    ]);
    let facts = parse_report(&bytes(&report), "app1", &id).unwrap();
    assert_eq!(facts.deliveries.len(), 2);
    assert_eq!(facts.deliveries[0].uploaded_at, Some(ts("2026-10-15T03:15:05Z")));
    assert_eq!(
        facts.artifacts[0].captured_at,
        ts("2026-10-01T03:15:03Z"),
        "old backup uploaded today stays old"
    );
    assert_eq!(facts.artifacts[1].origin, Origin::KeyOnly);
    assert_eq!(facts.artifacts[1].captured_at, ts("2026-09-01T03:15:02Z"));
    assert_eq!(facts.rejected.len(), 2, "foreign host and mismatched descriptor");
}

#[test]
fn v1_reports_normalize_to_unencrypted_stored_sizes() {
    let report = json!({
        "schema_version": 1,
        "host": "app1",
        "run_id": "2026-09-11T031542Z",
        "started_at": "2026-09-11T03:15:42Z",
        "status": "success",
        "exit_code": 0,
        "only": [],
        "sources": [{
            "name": "app-db", "type": "postgres", "status": "uploaded", "started_at": "2026-09-11T03:15:43Z",
            "bytes_uncompressed": 1000, "bytes_compressed": 100, "sha256": "b".repeat(64),
            "uploads": [{"tier": "daily", "key": "daily/app1/app-db/2026-09-11T031542Z.pgdump.zst", "status": "ok"}]
        }, {"name": "cache", "type": "sqlite", "status": "failed", "uploads": []}],
        "spool_replay": {"uploaded": 1, "failed": 0, "abandoned": 0, "duration_ms": 3}
    });
    let facts = parse_report(&bytes(&report), "app1", "2026-09-11T031542Z").unwrap();
    assert_eq!(facts.schema_version, 1);
    assert_eq!(facts.work_outcome, None, "v1 status described the process, not the work");
    let artifact = &facts.artifacts[0];
    assert_eq!(artifact.origin, Origin::ReportV1);
    assert_eq!((artifact.bytes_compressed, artifact.bytes_stored), (Some(100), Some(100)));
    assert_eq!((artifact.encrypted, artifact.recipients.len()), (Some(false), 0));
    assert_eq!(facts.artifacts.len(), 1, "a failed source without a start time has no artifact");
    assert_eq!(facts.deliveries.len(), 1);
    assert_eq!(facts.sources[1].status, "failed");
}

#[test]
fn unsupported_or_mismatched_reports_are_refused_not_guessed() {
    let id = run_id("2026-10-15T031502Z");
    let report = report_v2("app1", &id, "2026-10-15T03:15:02Z", &[], &[]);
    assert_eq!(parse_report(&bytes(&report), "app2", &id), Err(DocumentError::WrongHost));
    assert_eq!(parse_report(&bytes(&report), "app1", "other"), Err(DocumentError::RunIdMismatch));
    for version in [json!(3), json!(null), json!("2")] {
        let mut future = report.clone();
        future["schema_version"] = version;
        assert_eq!(parse_report(&bytes(&future), "app1", &id), Err(DocumentError::UnsupportedSchema));
    }
    assert_eq!(parse_report(b"not json", "app1", &id), Err(DocumentError::Malformed));
    assert_eq!(parse_report(br#"{"schema_version": 2}"#, "app1", &id), Err(DocumentError::Malformed));
    assert_eq!(parse_report(&vec![b' '; MAX_DOCUMENT_BYTES + 1], "app1", &id), Err(DocumentError::TooLarge));
    for error in [
        DocumentError::TooLarge,
        DocumentError::Malformed,
        DocumentError::UnsupportedSchema,
        DocumentError::WrongHost,
        DocumentError::RunIdMismatch,
    ] {
        assert!(!error.reason().is_empty() && !error.to_string().is_empty());
    }
}

#[test]
fn object_metadata_fills_facts_only_when_consistent_with_its_key() {
    let id = run_id("2026-10-15T031502Z");
    let produced = Produced::new(&id, "app-db", b"dump", "2026-10-15T03:15:03Z");
    let key = BackupKey::parse(&produced.key("daily", "app1")).unwrap();
    let metadata: BTreeMap<String, String> = produced.metadata("app1").into_iter().collect();
    let artifact = Artifact::from_metadata(&key, &metadata);
    assert_eq!(artifact.origin, Origin::ObjectMetadata);
    assert_eq!(artifact.captured_at, ts("2026-10-15T03:15:03Z"));
    assert_eq!(artifact.bytes_stored, Some(produced.stored.len() as u64));
    assert_eq!(artifact.encrypted, Some(true));
    let mut lying = metadata.clone();
    lying.insert("noark-host".into(), "app2".into());
    assert_eq!(Artifact::from_metadata(&key, &lying).origin, Origin::KeyOnly);
    let mut bad_hash = metadata.clone();
    bad_hash.insert("noark-sha256".into(), "XYZ".into());
    assert_eq!(Artifact::from_metadata(&key, &bad_hash).origin, Origin::KeyOnly);
    let mut sparse = BTreeMap::new();
    sparse.insert("noark-sha256".to_string(), "c".repeat(64));
    sparse.insert("noark-encryption".to_string(), "age".into());
    sparse.insert("noark-recipients".to_string(), "r1,r2".into());
    sparse.insert("noark-started-at".to_string(), "garbage".into());
    let artifact = Artifact::from_metadata(&key, &sparse);
    assert_eq!((artifact.encrypted, artifact.recipients.len()), (Some(true), 2));
    assert_eq!(artifact.captured_at, crate::keys::run_id_time(&id).unwrap());
    sparse.insert("noark-encryption".to_string(), "rot13".into());
    assert_eq!(Artifact::from_metadata(&key, &sparse).encrypted, Some(true), "falls back to the .age suffix");
}

#[test]
fn manifests_are_compared_with_the_trusted_inventory() {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), "");
    let host = &config.hosts[0];
    let agreeing = parse_manifest(&bytes(&manifest("app1", &[("app-db", "postgres")])), "app1").unwrap();
    assert!(manifest_disagreements(&agreeing, host).is_empty());
    let mut other = crate::testutil::manifest("app1", &[("app-db", "sqlite"), ("extra", "files")]);
    other["schedule"] = json!("0 4 * * *");
    other["schedule_timezone"] = json!("Europe/Stockholm");
    other["grace"] = json!("1h");
    other["tiers"]["weekly"] = json!(false);
    let parsed = parse_manifest(&bytes(&other), "app1").unwrap();
    assert_eq!(
        manifest_disagreements(&parsed, host),
        vec![
            "schedule",
            "schedule_timezone",
            "grace",
            "tiers",
            "source_type:app-db",
            "source_unexpected:extra"
        ]
    );
    // Writers older than schedule timezones declared none and default to UTC.
    let mut older = manifest("app1", &[("app-db", "postgres")]);
    older.as_object_mut().unwrap().remove("schedule_timezone");
    let older = parse_manifest(&bytes(&older), "app1").unwrap();
    assert!(manifest_disagreements(&older, host).is_empty());
    let mut stockholm = host.clone();
    stockholm.schedule_timezone = "Europe/Stockholm".into();
    assert_eq!(manifest_disagreements(&older, &stockholm), vec!["schedule_timezone"]);
    let missing = parse_manifest(&bytes(&crate::testutil::manifest("app1", &[])), "app1").unwrap();
    assert_eq!(manifest_disagreements(&missing, host), vec!["source_missing:app-db"]);
    assert_eq!(parse_manifest(&bytes(&manifest("app2", &[])), "app1"), Err(DocumentError::WrongHost));
    assert_eq!(parse_manifest(b"[]", "app1"), Err(DocumentError::Malformed));
}
