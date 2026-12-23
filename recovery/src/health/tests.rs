use super::*;
use crate::bucket::Identity;
use crate::clock::FixedClock;
use crate::ledger::Evidence;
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

impl World {
    fn publish(&self, produced: &Produced, tiers: &[&str]) {
        self.bucket.put_artifact(produced, "app1", tiers);
        let report =
            report_v2("app1", &produced.run_id, &produced.captured_at.to_string(), &[produced], tiers);
        self.bucket.put_json(&format!("runs/app1/{}.json", produced.run_id), &report);
        self.bucket.put_json("manifest/app1/manifest.json", &manifest("app1", &[("app-db", "postgres")]));
    }

    async fn scan_at(&mut self, at: &str) {
        crate::scan::scan(&self.config, &self.bucket, &mut self.ledger, &FixedClock(ts(at))).await.unwrap();
    }

    fn check_at(&mut self, at: &str) -> SourceHealth {
        let health = check(&self.config, &mut self.ledger, ts(at), None, None).unwrap();
        assert_eq!(health.satisfied, health.sources.iter().all(|s| s.satisfied));
        health.sources.into_iter().next().unwrap()
    }
}

fn verdict(health: &SourceHealth, name: &str) -> (State, Option<String>) {
    let d = health.dimensions.iter().find(|d| d.name == name).unwrap_or_else(|| panic!("no {name}"));
    (d.state, d.reason.clone())
}

fn state(health: &SourceHealth, name: &str) -> State {
    verdict(health, name).0
}

fn reason(health: &SourceHealth, name: &str) -> Option<String> {
    verdict(health, name).1
}

/// Thursday 2026-10-15: the weekly period began Sunday the 11th, the monthly on the 1st.
const NOW: &str = "2026-10-15T12:00:00Z";

#[tokio::test]
async fn a_fresh_complete_catalogue_is_satisfied_and_unchanged_on_reevaluation() {
    let mut w = world("");
    let weekly = Produced::new(&run_id("2026-10-11T031502Z"), "app-db", b"sunday", "2026-10-11T03:15:03Z");
    let monthly = Produced::new(&run_id("2026-10-01T031502Z"), "app-db", b"first", "2026-10-01T03:15:03Z");
    let today = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"today", "2026-10-15T03:15:03Z");
    w.publish(&monthly, &["daily", "monthly"]);
    w.publish(&weekly, &["daily", "weekly"]);
    w.publish(&today, &["daily"]);
    w.scan_at(NOW).await;
    let health = w.check_at(NOW);
    assert!(health.satisfied, "{:#?}", health.dimensions);
    assert!(health.dimensions.iter().all(|d| d.changed), "first evaluation records every dimension");
    assert_eq!(health.newest_capture, Some(today.captured_at));
    assert_eq!(health.expected_capture_after, Some(ts("2026-10-15T03:10:00Z")));
    assert_eq!(health.unverified_destinations, 5);
    assert_eq!(health.oldest_unverified_capture, Some(monthly.captured_at));
    let again = w.check_at(NOW);
    assert!(again.satisfied && again.dimensions.iter().all(|d| !d.changed));
    let filtered = check(&w.config, &mut w.ledger, ts(NOW), Some("app9"), None).unwrap();
    assert!(filtered.sources.is_empty() && filtered.satisfied);
    assert!(check(&w.config, &mut w.ledger, ts(NOW), None, Some("other")).unwrap().sources.is_empty());
    assert_eq!(state(&again, "catalogue"), State::Ok);
    assert_eq!(State::Unknown.as_str(), "unknown");
}

#[tokio::test]
async fn missing_and_late_backups_fail_freshness_while_old_replays_do_not_count() {
    let mut w = world("");
    let yesterday = Produced::new(&run_id("2026-10-14T031502Z"), "app-db", b"y", "2026-10-14T03:15:03Z");
    w.publish(&yesterday, &["daily", "weekly", "monthly"]);
    w.scan_at(NOW).await;
    let health = w.check_at(NOW);
    assert_eq!(verdict(&health, "freshness"), (State::Failing, Some("missing_scheduled_backup".into())));
    assert_eq!(reason(&health, "tiers").as_deref(), Some("tier_missing:daily"));
    // Before grace has passed, yesterday's backup is still the expected one.
    w.scan_at("2026-10-15T08:00:00Z").await;
    assert_eq!(state(&w.check_at("2026-10-15T08:00:00Z"), "freshness"), State::Ok);
    // A backup captured on the 1st and uploaded today by replay is still old.
    let mut w = world("");
    let old = Produced::new(&run_id("2026-10-01T031502Z"), "app-db", b"old", "2026-10-01T03:15:03Z");
    w.bucket.put_artifact(&old, "app1", &["daily"]);
    let mut report = report_v2("app1", &run_id("2026-10-15T031502Z"), "2026-10-15T03:15:02Z", &[], &[]);
    report["spool_replay"]["events"] = serde_json::json!([{
        "entry_id": "e", "key": old.key("daily", "app1"), "artifact": old.descriptor("app1"),
        "uploaded_at": "2026-10-15T03:15:05Z", "status": "ok", "duration_ms": 1
    }]);
    w.bucket.put_json(&format!("runs/app1/{}.json", run_id("2026-10-15T031502Z")), &report);
    w.scan_at(NOW).await;
    assert_eq!(reason(&w.check_at(NOW), "freshness").as_deref(), Some("missing_scheduled_backup"));
    let mut aged = world("max_backup_age = \"1d\"");
    aged.publish(&old, &["daily"]);
    aged.scan_at(NOW).await;
    assert_eq!(reason(&aged.check_at(NOW), "freshness").as_deref(), Some("backup_too_old"));
}

#[tokio::test]
async fn first_deployments_wait_for_their_first_scheduled_backup() {
    let mut w = world("");
    w.config.hosts[0].expected_since = Some(ts("2026-10-15T06:00:00Z"));
    w.scan_at(NOW).await;
    let health = w.check_at(NOW);
    assert_eq!(verdict(&health, "freshness"), (State::Ok, Some("pending_first_backup".into())));
    assert_eq!(state(&health, "tiers"), State::Ok);
    let later = "2026-10-16T12:00:00Z";
    w.scan_at(later).await;
    let health = w.check_at(later);
    assert_eq!(reason(&health, "freshness").as_deref(), Some("no_backup_found"));
    assert_eq!(reason(&health, "tiers").as_deref(), Some("tier_missing:daily"));
    assert_eq!(verdict(&health, "incidents"), (State::Unknown, Some("no_report".into())));
}

#[tokio::test]
async fn weekly_and_monthly_copies_follow_the_writer_periods() {
    let mut w = world("");
    let today = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"t", "2026-10-15T03:15:03Z");
    let last_week = Produced::new(&run_id("2026-10-04T031502Z"), "app-db", b"w", "2026-10-04T03:15:03Z");
    let month_start = Produced::new(&run_id("2026-10-01T031502Z"), "app-db", b"m", "2026-10-01T03:15:03Z");
    let saturday = Produced::new(&run_id("2026-10-10T031502Z"), "app-db", b"s", "2026-10-10T03:15:03Z");
    w.publish(&today, &["daily"]);
    w.publish(&last_week, &["weekly"]);
    w.publish(&month_start, &["daily", "monthly"]);
    w.publish(&saturday, &["daily"]);
    w.scan_at(NOW).await;
    assert_eq!(reason(&w.check_at(NOW), "tiers").as_deref(), Some("tier_missing:weekly"));
    // On Sunday morning, before the first run of the new week, last week's copy is enough.
    // Thursday's capture is already catalogued but lies in that morning's future: it counts for nothing.
    let sunday = "2026-10-11T05:00:00Z";
    w.scan_at(sunday).await;
    let health = w.check_at(sunday);
    assert_eq!(state(&health, "tiers"), State::Ok, "{:?}", health.dimensions);
    let mut daily_only = world("");
    daily_only.config.hosts[0].weekly = None;
    daily_only.config.hosts[0].monthly = None;
    daily_only.publish(&today, &["daily"]);
    let mut writer = manifest("app1", &[("app-db", "postgres")]);
    writer["tiers"] = serde_json::json!({"daily": true, "weekly": false, "monthly": false});
    daily_only.bucket.put_json("manifest/app1/manifest.json", &writer);
    daily_only.scan_at(NOW).await;
    assert!(daily_only.check_at(NOW).satisfied);
    // Weekly-only hosts have no daily freshness rule; their period copy suffices.
    let mut weekly_only = world("");
    weekly_only.config.hosts[0].daily = false;
    weekly_only.config.hosts[0].monthly = None;
    let sunday_copy = Produced::new(&run_id("2026-10-11T031502Z"), "app-db", b"s", "2026-10-11T03:15:03Z");
    weekly_only.publish(&sunday_copy, &["weekly"]);
    writer["tiers"] = serde_json::json!({"daily": false, "weekly": "sun", "monthly": false});
    weekly_only.bucket.put_json("manifest/app1/manifest.json", &writer);
    weekly_only.scan_at(NOW).await;
    let health = weekly_only.check_at(NOW);
    assert!(health.satisfied, "{:?}", health.dimensions);
    assert_eq!(health.expected_capture_after, None);
}

#[tokio::test]
async fn every_newest_artifact_must_be_encrypted() {
    let plain = Produced::plain(&run_id("2026-10-15T031502Z"), "app-db", b"t", "2026-10-15T03:15:03Z");
    let sealed = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"t", "2026-10-15T03:15:03Z");
    for (produced, expected) in [(&plain, State::Failing), (&sealed, State::Ok)] {
        let mut w = world("");
        w.publish(produced, &["daily", "weekly", "monthly"]);
        w.scan_at(NOW).await;
        assert_eq!(state(&w.check_at(NOW), "encryption"), expected, "{}", produced.encrypted);
    }
    let mut w = world("");
    w.scan_at(NOW).await;
    assert_eq!(state(&w.check_at(NOW), "encryption"), State::Ok, "nothing to judge yet");
    let mut artifact = crate::documents::Artifact::from_key(
        &crate::keys::BackupKey::parse(&plain.key("daily", "app1")).unwrap(),
    );
    artifact.encrypted = None;
    let destination = crate::ledger::Destination {
        key: plain.key("daily", "app1"),
        tier: Tier::Daily,
        present: true,
        size: None,
        identity: Identity::default(),
        last_modified: None,
        acknowledged_at: None,
        evidence: vec![],
    };
    let entries = [Entry { artifact, destinations: vec![destination] }];
    assert_eq!(encryption(&entries), unknown("encryption_unknown"));
}

fn record(
    ledger: &Ledger,
    key: &str,
    artifact_id: &str,
    activity: Activity,
    level: Level,
    failed: bool,
    at: &str,
) {
    let identity = ledger
        .entries("app1", "app-db")
        .unwrap()
        .into_iter()
        .flat_map(|e| e.destinations)
        .find(|d| d.key == key)
        .unwrap()
        .identity;
    ledger
        .record_evidence(&Evidence {
            key: key.into(),
            identity,
            artifact_id: artifact_id.into(),
            activity,
            level: Some(level),
            failed,
            reason: failed.then(|| "hash_mismatch".into()),
            started_at: ts(at),
            finished_at: ts(at),
            bytes: None,
            detail: serde_json::json!({}),
        })
        .unwrap();
}

#[tokio::test]
async fn verification_and_restore_evidence_must_cover_recent_captures() {
    let mut w = world(
        "max_verification_age = \"2d\"\nmax_restore_age = \"7d\"\nrestore_profile = \"pg\"\nassertions = \"app\"\n\
         [[restore_profile]]\nname = \"pg\"\nbindir = \"/usr/lib/postgresql/16/bin\"\n\
         [[assertion_set]]\nname = \"app\"\n[[assertion_set.check]]\nname = \"rows\"\nsql = \"SELECT 1\"\nexpect = \"1\"",
    );
    let old = Produced::new(&run_id("2026-10-05T031502Z"), "app-db", b"o", "2026-10-05T03:15:03Z");
    let today = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"t", "2026-10-15T03:15:03Z");
    w.publish(&old, &["daily", "weekly", "monthly"]);
    w.publish(&today, &["daily", "weekly", "monthly"]);
    w.scan_at(NOW).await;
    let health = w.check_at(NOW);
    assert_eq!(reason(&health, "verification").as_deref(), Some("never_verified"));
    assert_eq!(reason(&health, "restore").as_deref(), Some("never_restored"));
    let (old_key, today_key) = (old.key("daily", "app1"), today.key("daily", "app1"));
    let (old_id, today_id) = (format!("{}/app-db", old.run_id), format!("{}/app-db", today.run_id));
    record(&w.ledger, &old_key, &old_id, Activity::Verify, Level::Decoded, false, "2026-10-15T10:00:00Z");
    record(&w.ledger, &old_key, &old_id, Activity::Drill, Level::Restored, false, "2026-10-15T10:00:00Z");
    let health = w.check_at(NOW);
    assert_eq!(
        reason(&health, "verification").as_deref(),
        Some("verification_stale"),
        "evidence is about an old capture"
    );
    assert_eq!(reason(&health, "restore").as_deref(), Some("never_restored"), "assertions were required");
    record(
        &w.ledger,
        &old_key,
        &old_id,
        Activity::Drill,
        Level::AssertionsPassed,
        false,
        "2026-10-15T10:00:00Z",
    );
    record(
        &w.ledger,
        &today_key,
        &today_id,
        Activity::Verify,
        Level::StoredBytesVerified,
        false,
        "2026-10-15T11:00:00Z",
    );
    let health = w.check_at(NOW);
    assert_eq!(state(&health, "verification"), State::Ok);
    assert_eq!(
        reason(&health, "restore").as_deref(),
        Some("restore_stale"),
        "the restored capture is 10 days old"
    );
    record(
        &w.ledger,
        &today_key,
        &today_id,
        Activity::Drill,
        Level::AssertionsPassed,
        false,
        "2026-10-15T11:30:00Z",
    );
    assert!(w.check_at(NOW).satisfied);
    // A failed newest attempt outranks older success.
    let weekly_key = today.key("weekly", "app1");
    record(
        &w.ledger,
        &weekly_key,
        &today_id,
        Activity::Verify,
        Level::StoredBytesVerified,
        true,
        "2026-10-15T11:40:00Z",
    );
    record(&w.ledger, &weekly_key, &today_id, Activity::Drill, Level::Restored, true, "2026-10-15T11:40:00Z");
    let health = w.check_at(NOW);
    assert_eq!(reason(&health, "verification").as_deref(), Some("verification_failed"));
    assert_eq!(reason(&health, "restore").as_deref(), Some("restore_failed"));
    assert!(health.dimensions.iter().filter(|d| d.changed).count() >= 2);
}

#[tokio::test]
async fn writer_incidents_and_failed_sources_stay_visible_until_reported_resolved() {
    let mut w = world("");
    let today = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"t", "2026-10-15T03:15:03Z");
    w.publish(&today, &["daily", "weekly", "monthly"]);
    let mut report =
        report_v2("app1", &today.run_id, "2026-10-15T03:15:02Z", &[&today], &["daily", "weekly", "monthly"]);
    report["incidents"] = serde_json::json!([{"id": "i1", "entry_id": "e", "reason": "expired",
        "detected_at": "2026-10-14T03:15:02Z", "resolution": "open"}]);
    w.bucket.put_json(&format!("runs/app1/{}.json", today.run_id), &report);
    w.scan_at(NOW).await;
    assert_eq!(reason(&w.check_at(NOW), "incidents").as_deref(), Some("writer_incident_open"));
    // A later partial run that failed this source; its own report has no open incidents.
    let later = run_id("2026-10-15T090000Z");
    let mut partial = report_v2("app1", &later, "2026-10-15T09:00:00Z", &[], &[]);
    partial["only"] = serde_json::json!(["app-db"]);
    partial["sources"] =
        serde_json::json!([{"name": "app-db", "type": "postgres", "status": "failed", "uploads": []}]);
    w.bucket.put_json(&format!("runs/app1/{later}.json"), &partial);
    w.scan_at(NOW).await;
    assert_eq!(reason(&w.check_at(NOW), "incidents").as_deref(), Some("source_failed_reported"));
}

#[tokio::test]
async fn anomalies_and_inventory_mismatches_are_flagged_until_resolved() {
    let mut w = world("");
    let today = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"t", "2026-10-15T03:15:03Z");
    w.publish(&today, &["daily", "weekly", "monthly"]);
    w.bucket.put_json(
        "manifest/app1/manifest.json",
        &manifest("app1", &[("app-db", "postgres"), ("extra", "files")]),
    );
    let mut future = report_v2("app1", &run_id("2026-10-15T040000Z"), "2026-10-15T04:00:00Z", &[], &[]);
    future["schema_version"] = serde_json::json!(9);
    w.bucket.put_json(&format!("runs/app1/{}.json", run_id("2026-10-15T040000Z")), &future);
    w.scan_at(NOW).await;
    let health = w.check_at(NOW);
    assert_eq!(reason(&health, "inventory").as_deref(), Some("inventory_mismatch"));
    assert_eq!(verdict(&health, "anomalies"), (State::Unknown, Some("unreadable_documents".into())));
    assert_eq!(health.anomalies.len(), 2);
    w.ledger.add_anomaly("conflicting_digest", "x/app-db", "app1", Some("app-db"), None, ts(NOW)).unwrap();
    w.ledger
        .add_anomaly("object_replaced", "daily/app1/other/x", "app1", Some("other"), None, ts(NOW))
        .unwrap();
    let health = w.check_at(NOW);
    assert_eq!(reason(&health, "anomalies").as_deref(), Some("anomalies_present"));
    assert_eq!(health.anomalies.len(), 3, "another source's anomaly is not this source's");
    assert!(w.ledger.acknowledge_anomaly("app1", "conflicting_digest", "x/app-db", ts(NOW)).unwrap());
    assert!(!w.ledger.acknowledge_anomaly("app1", "conflicting_digest", "x/app-db", ts(NOW)).unwrap());
    let unsupported = format!("runs/app1/{}.json", run_id("2026-10-15T040000Z"));
    assert!(
        w.ledger.acknowledge_anomaly("app1", "unsupported_report_schema", &unsupported, ts(NOW)).unwrap()
    );
    w.bucket.put_json("manifest/app1/manifest.json", &manifest("app1", &[("app-db", "postgres")]));
    w.scan_at(NOW).await;
    assert!(w.check_at(NOW).satisfied);
    // A key outside the layout is listed by every scan; acknowledging it must still clear the source.
    w.bucket.put("daily/app1/app-db/stray", b"x", &[]);
    w.scan_at(NOW).await;
    assert_eq!(reason(&w.check_at(NOW), "anomalies").as_deref(), Some("anomalies_present"));
    let stray = "daily/app1/app-db/stray";
    assert!(w.ledger.acknowledge_anomaly("app1", "unexpected_object_key", stray, ts(NOW)).unwrap());
    w.scan_at(NOW).await;
    assert!(w.check_at(NOW).satisfied, "the acknowledgement survives the next scan");
}

#[tokio::test]
async fn catalogue_visibility_must_be_recent_and_complete() {
    let mut w = world("");
    assert_eq!(verdict(&w.check_at(NOW), "catalogue"), (State::Unknown, Some("never_scanned".into())));
    w.scan_at("2026-10-15T08:00:00Z").await;
    assert_eq!(reason(&w.check_at(NOW), "catalogue").as_deref(), Some("catalogue_stale"));
    w.bucket.fail("runs/", "list", crate::bucket::ReadError::Forbidden);
    w.scan_at(NOW).await;
    assert_eq!(verdict(&w.check_at(NOW), "catalogue"), (State::Unknown, Some("access_denied".into())));
    let mut never = world("");
    never.ledger.record_scan("app1", ts(NOW), Some("storage_unavailable")).unwrap();
    assert_eq!(reason(&never.check_at(NOW), "catalogue").as_deref(), Some("storage_unavailable"));
}

#[test]
fn schedules_in_other_timezones_and_dense_schedules_shape_the_expectation() {
    let dir = tempfile::tempdir().unwrap();
    let mut host = config(dir.path(), "").hosts.remove(0);
    host.schedule_timezone = "Europe/Stockholm".into();
    assert_eq!(due_since(&host, ts(NOW)), Some(ts("2026-10-15T01:10:00Z")), "03:15 CEST, less tolerance");
    host.schedule = "*/4 * * * *".into();
    host.grace = crate::units::Duration::parse("1m").unwrap();
    // Due at 12:04 (grace 1m); tolerance shrinks to half of the 4-minute interval.
    assert_eq!(due_since(&host, ts("2026-10-15T12:05:00Z")), Some(ts("2026-10-15T12:02:00Z")));
    host.schedule = "garbage".into();
    assert_eq!(due_since(&host, ts(NOW)), None);
    host.schedule = "15 3 * * *".into();
    host.schedule_timezone = "Nowhere/Never".into();
    assert_eq!(due_since(&host, ts(NOW)), None);
    assert_eq!(tiers(&host, &[], ts(NOW)), failing("tier_missing:weekly,monthly"));
}

#[tokio::test]
async fn captures_dated_after_their_upload_count_for_nothing() {
    let mut w = world("");
    let yesterday = Produced::new(&run_id("2026-10-14T031502Z"), "app-db", b"y", "2026-10-14T03:15:03Z");
    w.publish(&yesterday, &["daily"]);
    // Today's run, from a writer whose clock is a year ahead; the provider stored it this morning.
    let skewed = Produced::new(&run_id("2027-10-15T031502Z"), "app-db", b"t", "2027-10-15T03:15:03Z");
    let key = skewed.key("daily", "app1");
    w.bucket.put_at(&key, &skewed.stored, &skewed.metadata("app1"), ts("2026-10-15T03:20:00Z"));
    let report = report_v2("app1", &skewed.run_id, &skewed.captured_at.to_string(), &[&skewed], &["daily"]);
    w.bucket.put_json(&format!("runs/app1/{}.json", skewed.run_id), &report);
    w.scan_at(NOW).await;
    let health = w.check_at(NOW);
    assert_eq!(reason(&health, "freshness").as_deref(), Some("capture_in_future"));
    assert_eq!(state(&health, "tiers"), State::Failing);
    assert_eq!(health.newest_capture, Some(yesterday.captured_at));
    assert_eq!(health.unverified_destinations, 2, "its bytes still await verification");
    // A year on its claimed capture time has passed, but it still counts for nothing, and
    // since it arrived long before the occurrence now due, the reason is the plain one.
    let later = w.check_at("2027-10-15T12:00:00Z");
    assert_eq!(later.newest_capture, Some(yesterday.captured_at));
    assert_eq!(reason(&later, "freshness").as_deref(), Some("missing_scheduled_backup"));
}
