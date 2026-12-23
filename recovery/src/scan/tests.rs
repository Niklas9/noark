use super::*;
use crate::bucket::ReadError;
use crate::clock::FixedClock;
use crate::documents::Origin;
use crate::testutil::*;

struct World {
    _dir: tempfile::TempDir,
    config: Config,
    bucket: MemoryBucket,
    ledger: Ledger,
}

fn world(extra: &str) -> World {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), extra);
    let ledger = Ledger::open(&config.companion.ledger).unwrap();
    World { _dir: dir, config, bucket: MemoryBucket::default(), ledger }
}

const NOW: &str = "2026-10-15T12:00:00Z";

impl World {
    async fn scan(&mut self) -> Vec<HostScan> {
        scan(&self.config, &self.bucket, &mut self.ledger, &FixedClock(ts(NOW))).await.unwrap()
    }

    fn publish(&self, produced: &Produced, tiers: &[&str]) {
        self.bucket.put_artifact(produced, "app1", tiers);
        let report =
            report_v2("app1", &produced.run_id, &produced.captured_at.to_string(), &[produced], tiers);
        self.bucket.put_json(&format!("runs/app1/{}.json", produced.run_id), &report);
    }

    fn kinds(&self) -> Vec<String> {
        self.ledger
            .anomalies("app1")
            .unwrap()
            .into_iter()
            .map(|a| format!("{}:{}", a.kind, a.subject))
            .collect()
    }
}

#[tokio::test]
async fn a_scan_catalogues_reports_destinations_and_the_manifest() {
    let mut w = world("");
    let produced = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"dump", "2026-10-15T03:15:03Z");
    w.publish(&produced, &["daily", "weekly"]);
    w.bucket.put_json("manifest/app1/manifest.json", &manifest("app1", &[("app-db", "postgres")]));
    let summary = w.scan().await;
    assert_eq!(
        summary,
        vec![HostScan {
            host: "app1".into(),
            reports_read: 1,
            reports_rejected: 0,
            objects_listed: 2,
            metadata_read: 0,
            failure: None
        }]
    );
    let entries = w.ledger.entries("app1", "app-db").unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].artifact.origin, Origin::ReportV2);
    assert!(entries[0].destinations.iter().all(|d| d.present && d.acknowledged_at.is_some()));
    assert!(w.kinds().is_empty(), "{:?}", w.kinds());
    assert_eq!(w.ledger.scan_state("app1").unwrap().unwrap().completed_at, Some(ts(NOW)));

    // Known reports are not fetched again; a late replayed report with an old run ID is.
    let gets = w.bucket.gets.lock().unwrap().len();
    w.scan().await;
    assert_eq!(w.bucket.gets.lock().unwrap().len(), gets + 1, "only the manifest is read again");
    let late = Produced::new(&run_id("2026-10-01T031502Z"), "app-db", b"old", "2026-10-01T03:15:03Z");
    w.publish(&late, &["monthly"]);
    let summary = w.scan().await;
    assert_eq!(summary[0].reports_read, 1);
    assert_eq!(w.ledger.entries("app1", "app-db").unwrap().len(), 2);
}

#[tokio::test]
async fn objects_without_reports_use_their_metadata_within_a_budget() {
    let mut w = world("");
    let first = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"dump", "2026-10-15T03:15:03Z");
    let second = Produced::new(&run_id("2026-10-14T031502Z"), "app-db", b"dump2", "2026-10-14T03:15:03Z");
    w.bucket.put_artifact(&first, "app1", &["daily"]);
    w.bucket.put_artifact(&second, "app1", &["daily"]);
    let summary = scan_limited(&w.config, &w.bucket, &mut w.ledger, &FixedClock(ts(NOW)), 1).await.unwrap();
    assert_eq!(summary[0].metadata_read, 1, "the rest waits for the next scan");
    assert_eq!(w.ledger.keys_needing_metadata("app1", "app-db").unwrap().len(), 1);
    w.bucket.fail(&first.key("daily", "app1"), "head", ReadError::NotFound);
    w.bucket.fail(&second.key("daily", "app1"), "head", ReadError::NotFound);
    w.scan().await;
    w.bucket.clear_failures();
    w.scan().await;
    let entries = w.ledger.entries("app1", "app-db").unwrap();
    assert!(entries.iter().all(|e| e.artifact.origin == Origin::ObjectMetadata));
    assert_eq!(entries[0].artifact.captured_at, ts("2026-10-15T03:15:03Z"));
    assert!(w.kinds().contains(&"manifest_disagreement:manifest_missing".to_string()));
}

#[tokio::test]
async fn untrusted_documents_are_flagged_and_never_followed() {
    let mut w = world("");
    let id = run_id("2026-10-15T031502Z");
    let produced = Produced::new(&id, "app-db", b"dump", "2026-10-15T03:15:03Z");
    let mut report = report_v2("app1", &id, "2026-10-15T03:15:02Z", &[&produced], &["daily"]);
    report["sources"][0]["name"] = serde_json::json!("stranger");
    w.bucket.put_json(&format!("runs/app1/{id}.json"), &report);
    let mut future = report_v2("app1", &run_id("2026-10-16T031502Z"), "2026-10-16T03:15:02Z", &[], &[]);
    future["schema_version"] = serde_json::json!(3);
    w.bucket.put_json(&format!("runs/app1/{}.json", run_id("2026-10-16T031502Z")), &future);
    w.bucket.put(
        &format!("runs/app1/{}.json", run_id("2026-10-17T031502Z")),
        &vec![b' '; MAX_DOCUMENT_BYTES + 1],
        &[],
    );
    w.bucket.put("runs/app1/notes.txt", b"hello", &[]);
    w.bucket.put("manifest/app1/manifest.json", b"{}", &[]);
    let summary = w.scan().await;
    assert_eq!((summary[0].reports_read, summary[0].reports_rejected), (1, 2));
    let kinds = w.kinds();
    for expected in [
        "unexpected_source:stranger".to_string(),
        "unexpected_report_key:runs/app1/notes.txt".to_string(),
        format!("unsupported_report_schema:runs/app1/{}.json", run_id("2026-10-16T031502Z")),
        format!("document_too_large:runs/app1/{}.json", run_id("2026-10-17T031502Z")),
        "manifest_disagreement:malformed_document".to_string(),
    ] {
        assert!(kinds.contains(&expected), "missing {expected} in {kinds:?}");
    }
    let mut manifest_value = manifest("app1", &[("app-db", "postgres")]);
    manifest_value["sources"] =
        serde_json::json!(vec![serde_json::json!({"name": "x", "type": "files"}); 200_000]);
    w.bucket.put_json("manifest/app1/manifest.json", &manifest_value);
    w.scan().await;
    assert!(w.kinds().contains(&"manifest_disagreement:document_too_large".to_string()));
}

#[tokio::test]
async fn acknowledged_stray_keys_stay_cleared_until_they_change() {
    let mut w = world("");
    w.bucket.put_json("manifest/app1/manifest.json", &manifest("app1", &[("app-db", "postgres")]));
    // Keys outside the layout: the companion cannot remove them, and an object lock may forbid it.
    w.bucket.put("runs/app1/notes.txt", b"hello", &[]);
    w.bucket.put("daily/app1/app-db/notes.txt", b"hello", &[]);
    w.scan().await;
    let stray = [
        ("unexpected_object_key", "daily/app1/app-db/notes.txt"),
        ("unexpected_report_key", "runs/app1/notes.txt"),
    ];
    assert_eq!(w.kinds(), stray.map(|(kind, subject)| format!("{kind}:{subject}")));
    for (kind, subject) in stray {
        assert!(w.ledger.acknowledge_anomaly("app1", kind, subject, ts(NOW)).unwrap());
    }
    w.scan().await;
    assert!(w.kinds().is_empty(), "{:?}", w.kinds());
    // A new stray key is flagged, and so are new bytes under an acknowledged one.
    w.bucket.put("weekly/app1/app-db/other", b"x", &[]);
    w.bucket.put("runs/app1/notes.txt", b"rewritten", &[]);
    w.scan().await;
    let flagged =
        ["unexpected_object_key:weekly/app1/app-db/other", "unexpected_report_key:runs/app1/notes.txt"];
    assert_eq!(w.kinds(), flagged);
    // Manifest disagreements are recomputed by every scan and keep no acknowledgement.
    w.bucket.remove("manifest/app1/manifest.json");
    w.scan().await;
    assert!(
        w.ledger.acknowledge_anomaly("app1", "manifest_disagreement", "manifest_missing", ts(NOW)).unwrap()
    );
    w.scan().await;
    assert!(w.kinds().contains(&"manifest_disagreement:manifest_missing".to_string()));
}

#[tokio::test]
async fn incomplete_visibility_is_a_failed_scan_not_an_empty_bucket() {
    let mut w = world("");
    let produced = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"dump", "2026-10-15T03:15:03Z");
    w.publish(&produced, &["daily"]);
    let report_key = format!("runs/app1/{}.json", produced.run_id);
    // Objects that change or vanish between listing and GET are picked up by the next scan.
    for transient in [ReadError::Changed, ReadError::NotFound] {
        w.bucket.fail(&report_key, "get", transient);
        let summary = w.scan().await;
        assert_eq!((summary[0].reports_read, summary[0].failure.clone()), (0, None));
        w.bucket.clear_failures();
    }
    for (target, op, error) in [
        ("runs/app1/", "list", ReadError::Forbidden),
        (report_key.as_str(), "get", ReadError::Unavailable),
        ("manifest/", "get", ReadError::Forbidden),
        ("weekly/app1/app-db/", "list", ReadError::Unavailable),
    ] {
        w.bucket.fail(target, op, error);
        let summary = w.scan().await;
        assert_eq!(summary[0].failure.as_deref(), Some(error.reason()), "{target} {op}");
        let state = w.ledger.scan_state("app1").unwrap().unwrap();
        assert_eq!(state.reason.as_deref(), Some(error.reason()));
        w.bucket.clear_failures();
    }
    w.bucket.remove(&report_key);
    w.bucket.fail(&produced.key("daily", "app1"), "head", ReadError::Forbidden);
    let fresh = world("");
    let mut w2 = World { bucket: MemoryBucket::default(), ..fresh };
    w2.bucket.put_artifact(&produced, "app1", &["daily"]);
    w2.bucket.fail(&produced.key("daily", "app1"), "head", ReadError::Forbidden);
    assert_eq!(w2.scan().await[0].failure.as_deref(), Some("access_denied"));
}

#[tokio::test]
async fn ledger_failures_stop_the_scan() {
    let mut w = world("");
    w.bucket.put("runs/app1/notes.txt", b"hello", &[]);
    rusqlite::Connection::open(&w.config.companion.ledger)
        .unwrap()
        .execute_batch("DROP TABLE anomalies")
        .unwrap();
    assert!(scan(&w.config, &w.bucket, &mut w.ledger, &FixedClock(ts(NOW))).await.is_err());
}
