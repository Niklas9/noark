use super::*;

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

#[test]
fn status_mirrors_the_exit_code() {
    assert_eq!(RunStatus::from(ExitCode::Success), RunStatus::Success);
    assert_eq!(RunStatus::from(ExitCode::SourceFailed), RunStatus::SourceFailed);
    assert_eq!(RunStatus::from(ExitCode::UploadSpooled), RunStatus::UploadSpooled);
    assert_eq!(RunStatus::from(ExitCode::Config), RunStatus::Success);
}

#[test]
fn millis_and_truncate() {
    assert_eq!(millis(Duration::from_micros(1_999)), 1);
    assert_eq!(millis(Duration::MAX), u64::MAX);
    assert_eq!(truncate("short"), "short");
    let long = "é".repeat(MAX_ERROR_CHARS + 10);
    let cut = truncate(&long);
    assert_eq!(cut.chars().count(), MAX_ERROR_CHARS + 1);
    assert!(cut.ends_with('…'));
}

#[test]
fn json_shape_is_stable() {
    let mut source =
        SourceReport::new("app-db", SourceKind::Postgres, &[Tier::Daily], ts("2026-09-11T03:15:42Z"));
    source.status = SourceStatus::Uploaded;
    source.artifact = Some(crate::artifact::tests::descriptor());
    source.uploads.push(UploadReport {
        tier: Tier::Daily,
        key: "daily/app1/app-db/2026-09-11T031542Z.pgdump.zst".into(),
        status: UploadStatus::Ok,
        duration_ms: 12,
        error: None,
    });
    let mut failed = SourceReport::new("cache", SourceKind::Sqlite, &[], ts("2026-09-11T03:15:50Z"));
    failed.fail(&"boom");
    let report = RunReport {
        schema_version: SCHEMA_VERSION,
        noark_version: "0.1.0".into(),
        host: "app1".into(),
        run_id: "2026-09-11T031542Z".into(),
        schedule_timezone: "UTC".into(),
        schedule: "15 3 * * *".into(),
        started_at: ts("2026-09-11T03:15:42Z"),
        finished_at: ts("2026-09-11T03:16:02Z"),
        duration_ms: 20_000,
        work_exit_code: 2,
        work_outcome: RunStatus::SourceFailed,
        only: vec![],
        spool_replay: ReplaySummary::default(),
        manifest_uploaded: Some(true),
        sources: vec![source, failed],
        incidents: vec![],
    };
    let json = report.to_json();
    assert!(json.ends_with("}\n"));
    let v: serde_json::Value = serde_json::from_str(&json).unwrap();
    assert_eq!(v["schema_version"], 2);
    assert_eq!(v["work_outcome"], "source_failed");
    assert_eq!(v["started_at"], "2026-09-11T03:15:42Z");
    assert_eq!(v["sources"][0]["type"], "postgres");
    assert_eq!(v["sources"][0]["status"], "uploaded");
    assert_eq!(v["sources"][0]["tiers"][0], "daily");
    assert_eq!(v["sources"][0]["artifact"]["compression"]["method"], "zstd");
    assert_eq!(v["sources"][0]["artifact"]["encrypted"], false);
    assert_eq!(v["sources"][0]["uploads"][0]["status"], "ok");
    assert_eq!(v["sources"][1]["status"], "failed");
    assert_eq!(v["sources"][1]["error"], "boom");
    assert!(v["sources"][1]["artifact"].is_null());
}

#[test]
fn incidents_are_distinct_work_outcomes() {
    assert_eq!(RunStatus::from(ExitCode::Incident), RunStatus::Incident);
}
