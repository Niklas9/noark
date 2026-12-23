use super::*;
use crate::documents::parse_report;
use crate::testutil::*;

fn object(key: &str, size: u64, etag: &str) -> ObjectInfo {
    ObjectInfo {
        key: key.into(),
        size,
        etag: Some(etag.into()),
        version: None,
        last_modified: ts("2026-10-15T03:16:00Z"),
        metadata: Default::default(),
    }
}

fn ledger() -> (tempfile::TempDir, Ledger) {
    let dir = tempfile::tempdir().unwrap();
    let ledger = Ledger::open(&dir.path().join("private/ledger.sqlite3")).unwrap();
    (dir, ledger)
}

#[test]
fn the_ledger_is_private_versioned_and_refuses_newer_schemas() {
    use std::os::unix::fs::PermissionsExt;
    let (dir, ledger) = ledger();
    drop(ledger);
    let path = dir.path().join("private/ledger.sqlite3");
    assert_eq!(std::fs::metadata(&path).unwrap().permissions().mode() & 0o777, 0o600);
    assert_eq!(std::fs::metadata(dir.path().join("private")).unwrap().permissions().mode() & 0o777, 0o700);
    assert!(Ledger::open(&path).is_ok(), "reopening keeps the schema");
    Connection::open(&path).unwrap().execute_batch("PRAGMA user_version = 99").unwrap();
    assert!(matches!(Ledger::open(&path), Err(LedgerError::UnsupportedSchema)));
    std::fs::write(dir.path().join("file"), b"x").unwrap();
    assert!(matches!(Ledger::open(&dir.path().join("file/ledger")), Err(LedgerError::Io(_))));
    std::fs::write(dir.path().join("garbage"), vec![0xff; 4096]).unwrap();
    assert!(matches!(Ledger::open(&dir.path().join("garbage")), Err(LedgerError::Database)));
    for error in
        [LedgerError::Io(std::io::ErrorKind::NotFound), LedgerError::Database, LedgerError::UnsupportedSchema]
    {
        assert!(!error.to_string().is_empty());
    }
    for level in Level::ALL {
        assert_eq!(Level::parse(level.as_str()), Some(level));
    }
    assert_eq!(Level::parse("vibes"), None);
}

#[test]
fn reports_listings_and_metadata_merge_without_losing_better_facts() {
    let (_dir, mut ledger) = ledger();
    let now = ts("2026-10-15T04:00:00Z");
    let id = run_id("2026-10-15T031502Z");
    let produced = Produced::new(&id, "app-db", b"dump", "2026-10-15T03:15:03Z");
    let report = report_v2("app1", &id, "2026-10-15T03:15:02Z", &[&produced], &["daily", "weekly"]);
    let facts = parse_report(&serde_json::to_vec(&report).unwrap(), "app1", &id).unwrap();
    let report_info = object(&format!("runs/app1/{id}.json"), 10, "r1");
    assert!(!ledger.report_known(&report_info.key, "r1").unwrap());
    ledger.save_report(&report_info, "app1", Ok(&facts), now).unwrap();
    assert!(ledger.report_known(&report_info.key, "r1").unwrap());
    assert_eq!(ledger.latest_report("app1").unwrap().unwrap().run_id, id);

    let daily = object(&produced.key("daily", "app1"), produced.stored.len() as u64, "d1");
    ledger.observe_listing("app1", "app-db", Tier::Daily, std::slice::from_ref(&daily), now).unwrap();
    let entries = ledger.entries("app1", "app-db").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].artifact.origin, Origin::ReportV2, "listing does not downgrade facts");
    let present: Vec<_> = entries[0].destinations.iter().map(|d| (d.tier, d.present)).collect();
    assert_eq!(
        present,
        vec![(Tier::Daily, true), (Tier::Weekly, false)],
        "weekly acknowledged but not listed yet"
    );
    assert!(entries[0].destinations[0].acknowledged_at.is_some());
    assert!(ledger.keys_needing_metadata("app1", "app-db").unwrap().is_empty());

    // An object with no report: identity from its key until metadata is read.
    let other = Produced::new(&run_id("2026-10-14T031502Z"), "app-db", b"older", "2026-10-14T03:15:03Z");
    let unreported = object(&other.key("daily", "app1"), other.stored.len() as u64, "o1");
    ledger.observe_listing("app1", "app-db", Tier::Daily, &[daily.clone(), unreported.clone()], now).unwrap();
    assert_eq!(ledger.keys_needing_metadata("app1", "app-db").unwrap(), vec![unreported.key.clone()]);
    let mut with_metadata = unreported.clone();
    with_metadata.metadata = other.metadata("app1").into_iter().collect();
    ledger.save_metadata(&with_metadata, now).unwrap();
    assert!(ledger.keys_needing_metadata("app1", "app-db").unwrap().is_empty());
    let entries = ledger.entries("app1", "app-db").unwrap();
    assert_eq!(entries.len(), 2);
    assert_eq!(entries[1].artifact.origin, Origin::ObjectMetadata, "newest capture first");

    // Expired objects stay known but are no longer present; replaced bytes are flagged.
    let mut replaced = daily.clone();
    replaced.etag = Some("d2".into());
    ledger.observe_listing("app1", "app-db", Tier::Daily, std::slice::from_ref(&replaced), now).unwrap();
    let entries = ledger.entries("app1", "app-db").unwrap();
    assert!(entries[0].destinations[0].present);
    assert!(!entries[1].destinations[0].present);
    let kinds: Vec<_> = ledger.anomalies("app1").unwrap().into_iter().map(|a| a.kind).collect();
    assert_eq!(kinds, vec!["object_replaced"]);
    assert_eq!(ledger.keys_needing_metadata("app1", "app-db").unwrap(), Vec::<String>::new());
}

#[test]
fn rejected_reports_entries_and_conflicts_become_anomalies() {
    let (_dir, mut ledger) = ledger();
    let now = ts("2026-10-15T04:00:00Z");
    let id = run_id("2026-10-15T031502Z");
    let produced = Produced::new(&id, "app-db", b"dump", "2026-10-15T03:15:03Z");
    let bad = object("runs/app1/bad.json", 3, "b");
    ledger.save_report(&bad, "app1", Err("unsupported_report_schema"), now).unwrap();
    assert!(ledger.report_known("runs/app1/bad.json", "b").unwrap());
    assert!(ledger.latest_report("app1").unwrap().is_none());
    let mut report = report_v2("app1", &id, "2026-10-15T03:15:02Z", &[&produced], &["daily"]);
    report["sources"][0]["uploads"][0]["key"] = serde_json::json!("daily/app2/app-db/x.zst");
    let facts = parse_report(&serde_json::to_vec(&report).unwrap(), "app1", &id).unwrap();
    ledger.save_report(&object(&format!("runs/app1/{id}.json"), 3, "r"), "app1", Ok(&facts), now).unwrap();
    // A second document claims different bytes for the same artifact.
    let mut lying = produced.metadata("app1");
    lying.retain(|(name, _)| name != "noark-sha256");
    lying.push(("noark-sha256".into(), "f".repeat(64)));
    let mut info = object(&produced.key("daily", "app1"), 1, "d");
    ledger.observe_listing("app1", "app-db", Tier::Daily, std::slice::from_ref(&info), now).unwrap();
    info.metadata = lying.into_iter().collect();
    ledger.save_metadata(&info, now).unwrap();
    assert_eq!(ledger.entries("app1", "app-db").unwrap()[0].artifact.origin, Origin::ReportV2);
    let stray = object("daily/app1/other/2026-10-15T031502Z.tar.zst", 1, "s");
    ledger.observe_listing("app1", "app-db", Tier::Daily, std::slice::from_ref(&stray), now).unwrap();
    let kinds: Vec<_> = ledger.anomalies("app1").unwrap().into_iter().map(|a| a.kind).collect();
    assert_eq!(
        kinds,
        vec![
            "conflicting_digest",
            "report_entry_rejected",
            "unexpected_object_key",
            "unsupported_report_schema"
        ]
    );
    ledger
        .replace_anomalies("app1", "manifest_disagreement", &["schedule".into(), "grace".into()], now)
        .unwrap();
    ledger.replace_anomalies("app1", "manifest_disagreement", &["grace".into()], now).unwrap();
    let manifest = |ledger: &Ledger| {
        ledger.anomalies("app1").unwrap().iter().filter(|a| a.kind == "manifest_disagreement").count()
    };
    assert_eq!(manifest(&ledger), 1);
    // Recomputed as a whole, a manifest disagreement keeps no acknowledgement.
    assert!(ledger.acknowledge_anomaly("app1", "manifest_disagreement", "grace", now).unwrap());
    assert_eq!(manifest(&ledger), 0);
    ledger.replace_anomalies("app1", "manifest_disagreement", &["grace".into()], now).unwrap();
    assert_eq!(manifest(&ledger), 1);
    ledger.add_anomaly("listing_failed", "daily/app1/app-db/", "app1", Some("app-db"), None, now).unwrap();
    assert_eq!(
        ledger.anomalies("app1").unwrap().iter().filter(|a| a.source.as_deref() == Some("app-db")).count(),
        3
    );
}

#[test]
fn scans_evidence_and_health_transitions_are_durable() {
    let (_dir, mut ledger) = ledger();
    let at = ts("2026-10-15T04:00:00Z");
    assert!(ledger.scan_state("app1").unwrap().is_none());
    ledger.record_scan("app1", at, None).unwrap();
    ledger.record_scan("app1", ts("2026-10-15T05:00:00Z"), Some("access_denied")).unwrap();
    let state = ledger.scan_state("app1").unwrap().unwrap();
    assert_eq!(state.completed_at, Some(at), "a failed scan keeps the last completion");
    assert_eq!(state.reason.as_deref(), Some("access_denied"));

    let evidence = Evidence {
        key: "daily/app1/app-db/x.zst".into(),
        identity: Identity { version: None, etag: Some("e".into()) },
        artifact_id: "x/app-db".into(),
        activity: Activity::Verify,
        level: Some(Level::Decoded),
        failed: false,
        reason: None,
        started_at: at,
        finished_at: at,
        bytes: Some(10),
        detail: serde_json::json!({}),
    };
    ledger.record_evidence(&evidence).unwrap();
    ledger
        .record_evidence(&Evidence {
            failed: true,
            level: Some(Level::StoredBytesVerified),
            ..evidence.clone()
        })
        .unwrap();
    ledger
        .record_evidence(&Evidence {
            identity: Identity::default(),
            level: Some(Level::AssertionsPassed),
            ..evidence.clone()
        })
        .unwrap();
    let other_version = Identity { version: Some("v2".into()), etag: Some("e".into()) };
    ledger
        .record_evidence(&Evidence {
            identity: other_version,
            level: Some(Level::Restored),
            ..evidence.clone()
        })
        .unwrap();
    let rows = ledger.evidence("daily/app1/app-db/x.zst").unwrap();
    assert_eq!(rows.len(), 4);
    let destination = Destination {
        key: evidence.key.clone(),
        tier: Tier::Daily,
        present: true,
        size: Some(10),
        // A version learned after the evidence still names the same bytes; another version does not.
        identity: Identity { version: Some("v1".into()), etag: Some("e".into()) },
        last_modified: None,
        acknowledged_at: None,
        evidence: rows,
    };
    assert_eq!(destination.best(), Some((Level::Decoded, at)), "failures and other bytes do not count");

    assert_eq!(ledger.set_health("app1", "app-db", "freshness", "ok", None, at).unwrap(), Some(None));
    assert_eq!(ledger.set_health("app1", "app-db", "freshness", "ok", None, at).unwrap(), None);
    assert_eq!(
        ledger.set_health("app1", "app-db", "freshness", "failing", Some("missing"), at).unwrap(),
        Some(Some("ok".into()))
    );
    assert_eq!(
        ledger.set_health("app1", "app-db", "freshness", "failing", Some("stale"), at).unwrap(),
        Some(Some("failing".into()))
    );
    assert_eq!(ledger.transitions("app1", "app-db").unwrap(), 3);
}

#[test]
fn version_ids_learned_from_reads_survive_listings_of_the_same_bytes() {
    let (_dir, mut ledger) = ledger();
    let now = ts("2026-10-15T04:00:00Z");
    let key = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"d", "2026-10-15T03:15:03Z")
        .key("daily", "app1");
    let listed = object(&key, 5, "e1");
    ledger.observe_listing("app1", "app-db", Tier::Daily, std::slice::from_ref(&listed), now).unwrap();
    ledger.learn_version(&ObjectInfo { version: Some("v7".into()), ..listed.clone() }).unwrap();
    ledger
        .learn_version(&ObjectInfo {
            version: Some("other".into()),
            etag: Some("e9".into()),
            ..listed.clone()
        })
        .unwrap();
    ledger.learn_version(&listed).unwrap();
    ledger.observe_listing("app1", "app-db", Tier::Daily, std::slice::from_ref(&listed), now).unwrap();
    let identity =
        |ledger: &Ledger| ledger.entries("app1", "app-db").unwrap()[0].destinations[0].identity.clone();
    assert_eq!(identity(&ledger), Identity { version: Some("v7".into()), etag: Some("e1".into()) });
    let replaced = object(&key, 5, "e2");
    ledger.observe_listing("app1", "app-db", Tier::Daily, std::slice::from_ref(&replaced), now).unwrap();
    assert_eq!(
        identity(&ledger),
        Identity { version: None, etag: Some("e2".into()) },
        "new bytes, unknown version"
    );
}

#[test]
fn hosts_never_share_anomalies_or_artifacts() {
    let (_dir, mut ledger) = ledger();
    let now = ts("2026-10-15T04:00:00Z");
    // The same manifest disagreement on two hosts is two anomalies.
    ledger.replace_anomalies("app1", "manifest_disagreement", &["grace".into()], now).unwrap();
    ledger.replace_anomalies("app2", "manifest_disagreement", &["grace".into()], now).unwrap();
    assert_eq!(ledger.anomalies("app1").unwrap().len(), 1);
    assert_eq!(ledger.anomalies("app2").unwrap().len(), 1);
    assert!(ledger.acknowledge_anomaly("app2", "manifest_disagreement", "grace", now).unwrap());
    assert_eq!(ledger.anomalies("app1").unwrap().len(), 1, "acknowledging app2 leaves app1 alone");
    // Legacy run IDs without a random suffix repeat across hosts with one schedule.
    let legacy = |host: &str| object(&format!("daily/{host}/app-db/2026-10-01T031500Z.pgdump.zst"), 5, host);
    ledger.observe_listing("app1", "app-db", Tier::Daily, &[legacy("app1")], now).unwrap();
    ledger.observe_listing("app2", "app-db", Tier::Daily, &[legacy("app2")], now).unwrap();
    for host in ["app1", "app2"] {
        let entries = ledger.entries(host, "app-db").unwrap();
        assert_eq!(entries.len(), 1, "{host}");
        assert_eq!(entries[0].artifact.host, host);
        assert_eq!(entries[0].destinations.len(), 1);
        assert!(entries[0].destinations[0].key.starts_with(&format!("daily/{host}/")));
        assert_eq!(ledger.keys_needing_metadata(host, "app-db").unwrap().len(), 1, "{host}");
    }
}

fn open_anomalies(ledger: &Ledger) -> Vec<String> {
    ledger.anomalies("app1").unwrap().into_iter().map(|a| format!("{}:{}", a.kind, a.subject)).collect()
}

#[test]
fn an_acknowledged_key_stays_cleared_until_its_bytes_change() {
    let (_dir, mut ledger) = ledger();
    let now = ts("2026-10-15T04:00:00Z");
    let list = |ledger: &mut Ledger, objects: &[ObjectInfo]| {
        ledger.observe_listing("app1", "app-db", Tier::Daily, objects, now).unwrap();
    };
    let backup = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"d", "2026-10-15T03:15:03Z")
        .key("daily", "app1");
    // A key outside the layout is listed by every scan, and nothing here can remove it.
    let stray = object("daily/app1/app-db/notes.txt", 5, "n1");
    list(&mut ledger, &[object(&backup, 5, "d1"), stray.clone()]);
    assert_eq!(open_anomalies(&ledger), [format!("unexpected_object_key:{}", stray.key)]);
    assert!(ledger.acknowledge_anomaly("app1", "unexpected_object_key", &stray.key, now).unwrap());
    assert!(!ledger.acknowledge_anomaly("app1", "unexpected_object_key", &stray.key, now).unwrap());
    list(&mut ledger, &[object(&backup, 5, "d1"), stray.clone()]);
    assert!(open_anomalies(&ledger).is_empty(), "the same unchanged key stays acknowledged");
    // New bytes under it, or another stray key, are new.
    let more = object("daily/app1/app-db/more.txt", 1, "m1");
    list(&mut ledger, &[object(&backup, 5, "d1"), more.clone(), object(&stray.key, 6, "n2")]);
    let flagged = [&more.key, &stray.key].map(|key| format!("unexpected_object_key:{key}"));
    assert_eq!(open_anomalies(&ledger), flagged);
    for key in [&more.key, &stray.key] {
        assert!(ledger.acknowledge_anomaly("app1", "unexpected_object_key", key, now).unwrap());
    }
    // Every replacement of a backup is a new event under the same key.
    let replaced = [format!("object_replaced:{backup}")];
    list(&mut ledger, &[object(&backup, 5, "d2")]);
    assert_eq!(open_anomalies(&ledger), replaced);
    assert!(ledger.acknowledge_anomaly("app1", "object_replaced", &backup, now).unwrap());
    list(&mut ledger, &[object(&backup, 5, "d2")]);
    assert!(open_anomalies(&ledger).is_empty());
    list(&mut ledger, &[object(&backup, 5, "d3")]);
    assert_eq!(open_anomalies(&ledger), replaced, "replaced once more");
}

#[test]
fn an_acknowledged_digest_conflict_returns_only_for_another_digest() {
    let (_dir, mut ledger) = ledger();
    let now = ts("2026-10-15T04:00:00Z");
    let produced = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"dump", "2026-10-15T03:15:03Z");
    let listed = object(&produced.key("daily", "app1"), 5, "d1");
    ledger.observe_listing("app1", "app-db", Tier::Daily, std::slice::from_ref(&listed), now).unwrap();
    let claiming = |digest: char| {
        let mut metadata = produced.metadata("app1");
        metadata.retain(|(name, _)| name != "noark-sha256");
        metadata.push(("noark-sha256".into(), digest.to_string().repeat(64)));
        ObjectInfo { metadata: metadata.into_iter().collect(), ..listed.clone() }
    };
    ledger.save_metadata(&claiming('a'), now).unwrap();
    // The report's digest disagrees with the metadata read first, and replaces it.
    let report = report_v2("app1", &produced.run_id, "2026-10-15T03:15:02Z", &[&produced], &["daily"]);
    let facts = parse_report(&serde_json::to_vec(&report).unwrap(), "app1", &produced.run_id).unwrap();
    let report_info = object(&format!("runs/app1/{}.json", produced.run_id), 10, "r1");
    ledger.save_report(&report_info, "app1", Ok(&facts), now).unwrap();
    let artifact = format!("{}/app-db", produced.run_id);
    assert_eq!(open_anomalies(&ledger), [format!("conflicting_digest:{artifact}")]);
    assert!(ledger.acknowledge_anomaly("app1", "conflicting_digest", &artifact, now).unwrap());
    ledger.save_metadata(&claiming('a'), now).unwrap();
    assert!(open_anomalies(&ledger).is_empty(), "the same two digests, now in the other order");
    ledger.save_metadata(&claiming('b'), now).unwrap();
    assert_eq!(open_anomalies(&ledger), [format!("conflicting_digest:{artifact}")], "a third digest");
}

/// Every table column with its type, constraints and default.
fn columns(path: &std::path::Path) -> Vec<String> {
    let conn = Connection::open(path).unwrap();
    let mut statement = conn
        .prepare(
            "SELECT m.name || '.' || p.name || ' ' || p.type || ' ' || p.\"notnull\" || ' ' || \
             quote(p.dflt_value) || ' ' || p.pk FROM sqlite_schema m JOIN pragma_table_info(m.name) p \
             WHERE m.type = 'table' ORDER BY m.name, p.cid",
        )
        .unwrap();
    statement.query_map([], |row| row.get(0)).unwrap().map(Result::unwrap).collect()
}

#[test]
fn a_version_1_ledger_is_upgraded_in_place() {
    let (dir, ledger) = ledger();
    drop(ledger);
    let path = dir.path().join("private/ledger.sqlite3");
    let fresh = columns(&path);
    // Version 1 deleted acknowledged anomalies and had nothing to recognize them by.
    Connection::open(&path)
        .unwrap()
        .execute_batch(
            "DROP TABLE anomalies;
             CREATE TABLE anomalies (
                 kind TEXT NOT NULL, subject TEXT NOT NULL, host TEXT NOT NULL, source TEXT,
                 first_seen TEXT NOT NULL, last_seen TEXT NOT NULL, PRIMARY KEY (host, kind, subject));
             INSERT INTO anomalies VALUES ('unexpected_report_key', 'runs/app1/notes.txt', 'app1', NULL,
                 '2026-10-15T04:00:00Z', '2026-10-15T04:00:00Z');
             PRAGMA user_version = 1;",
        )
        .unwrap();
    let ledger = Ledger::open(&path).unwrap();
    let version: i32 = ledger.conn.query_row("PRAGMA user_version", [], |row| row.get(0)).unwrap();
    assert_eq!(version, SCHEMA_VERSION);
    assert_eq!(columns(&path), fresh, "the same schema as a new ledger");
    assert_eq!(open_anomalies(&ledger), ["unexpected_report_key:runs/app1/notes.txt"], "anomalies are kept");
    let now = ts("2026-10-15T05:00:00Z");
    let seen =
        || ledger.add_anomaly("unexpected_report_key", "runs/app1/notes.txt", "app1", None, Some("n1"), now);
    seen().unwrap();
    assert!(ledger.acknowledge_anomaly("app1", "unexpected_report_key", "runs/app1/notes.txt", now).unwrap());
    seen().unwrap();
    assert!(open_anomalies(&ledger).is_empty());
    drop(ledger);
    assert!(Ledger::open(&path).is_ok(), "an upgraded ledger opens unchanged");
}
