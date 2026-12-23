use super::*;
use std::os::unix::fs::PermissionsExt;
use wiremock::matchers::{method, path, query_param};
use wiremock::{Mock, MockServer, ResponseTemplate};

fn cli(args: &[&str]) -> Cli {
    Cli::try_parse_from(std::iter::once("noark-recovery").chain(args.iter().copied())).unwrap()
}

/// A config pointing at `endpoint` with a private read-only credentials file.
fn setup(dir: &std::path::Path, endpoint: &str) -> PathBuf {
    let credentials = dir.join("credentials");
    std::fs::write(&credentials, "NOARK_RECOVERY_ACCESS_KEY_ID=r\nNOARK_RECOVERY_SECRET_ACCESS_KEY=s\n")
        .unwrap();
    std::fs::set_permissions(&credentials, std::fs::Permissions::from_mode(0o600)).unwrap();
    let identity = crate::testutil::identity_file(dir, crate::testutil::identity());
    let text = crate::testutil::config_text(dir, "")
        .replace("http://127.0.0.1:9", endpoint)
        .replace(
            "path_style = true",
            &format!("path_style = true\ncredentials_file = \"{}\"", credentials.display()),
        )
        .replacen("[storage]", &format!("identity_files = [\"{}\"]\n\n[storage]", identity.display()), 1);
    let path = dir.join("config.toml");
    std::fs::write(&path, text).unwrap();
    path
}

const EMPTY: &str = "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><Name>backups</Name>\
    <KeyCount>0</KeyCount><MaxKeys>1000</MaxKeys><IsTruncated>false</IsTruncated></ListBucketResult>";

#[tokio::test]
async fn scan_reads_an_empty_bucket_and_reports_each_host() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backups"))
        .and(query_param("list-type", "2"))
        .respond_with(ResponseTemplate::new(200).set_body_string(EMPTY))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/backups/manifest/app1/manifest.json"))
        .respond_with(ResponseTemplate::new(404))
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let config = setup(dir.path(), &server.uri());
    let mut out = Vec::new();
    let exit =
        execute(&cli(&["--config", config.to_str().unwrap(), "scan", "--json"]), &mut out).await.unwrap();
    assert_eq!(exit, Exit::Satisfied);
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["hosts"][0]["host"], "app1");
    assert_eq!(json["hosts"][0]["failure"], serde_json::Value::Null);
    let mut out = Vec::new();
    execute(&cli(&["--config", config.to_str().unwrap(), "scan"]), &mut out).await.unwrap();
    assert!(String::from_utf8(out).unwrap().contains("app1: 0 reports read"));
    for request in server.received_requests().await.unwrap() {
        assert_eq!(request.method.as_str(), "GET");
    }

    server.reset().await;
    Mock::given(method("GET")).respond_with(ResponseTemplate::new(403)).mount(&server).await;
    let mut out = Vec::new();
    let exit = execute(&cli(&["--config", config.to_str().unwrap(), "scan"]), &mut out).await.unwrap();
    assert_eq!(exit, Exit::Unsatisfied, "an unreadable bucket is unknown evidence, not an empty one");
    assert!(String::from_utf8(out).unwrap().contains("incomplete (access_denied)"));
}

#[tokio::test]
async fn setup_failures_and_usage_errors_exit_1() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.toml");
    assert!(execute(&cli(&["--config", missing.to_str().unwrap(), "scan"]), &mut Vec::new()).await.is_err());
    let config = setup(dir.path(), "http://127.0.0.1:9");
    std::fs::remove_file(dir.path().join("credentials")).unwrap();
    assert!(execute(&cli(&["--config", config.to_str().unwrap(), "scan"]), &mut Vec::new()).await.is_err());
    let mut out = Vec::new();
    assert_eq!(execute(&cli(&["version"]), &mut out).await.unwrap(), Exit::Satisfied);
    assert!(String::from_utf8(out).unwrap().starts_with("noark-recovery "));
    assert_eq!([Exit::Satisfied.code(), Exit::Setup.code(), Exit::Unsatisfied.code()], [0, 1, 2]);
    init_logging(LogFormat::Json);
}

#[test]
fn the_binary_entry_maps_outcomes_to_exit_codes() {
    let dir = tempfile::tempdir().unwrap();
    let missing = dir.path().join("missing.toml");
    assert_eq!(main_entry(["noark-recovery", "--config", missing.to_str().unwrap(), "scan"]), 1);
    assert_eq!(main_entry(["noark-recovery", "bogus"]), 1);
    assert_eq!(main_entry(["noark-recovery", "--help"]), 0);
    assert_eq!(main_entry(["noark-recovery", "version"]), 0);
}

#[test]
fn output_failures_propagate() {
    struct Closed;
    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("closed"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    assert!(emit(&mut Closed, true, &1, &[]).is_err());
    assert!(emit(&mut Closed, false, &1, &["line".into()]).is_err());
}

/// Catalogue one fresh artifact into the config's ledger, as a scan would.
async fn catalogue(config_path: &std::path::Path, produced: &crate::testutil::Produced) {
    let config = Config::load(config_path).unwrap();
    let bucket = crate::testutil::MemoryBucket::default();
    bucket.put_artifact(produced, "app1", &["daily"]);
    let report = crate::testutil::report_v2(
        "app1",
        &produced.run_id,
        &produced.captured_at.to_string(),
        &[produced],
        &["daily"],
    );
    bucket.put_json(&format!("runs/app1/{}.json", produced.run_id), &report);
    let mut ledger = crate::ledger::Ledger::open(&config.companion.ledger).unwrap();
    let clock = crate::clock::FixedClock(produced.captured_at);
    crate::scan::scan(&config, &bucket, &mut ledger, &clock).await.unwrap();
}

#[tokio::test]
async fn check_reports_health_and_exits_by_satisfaction() {
    let dir = tempfile::tempdir().unwrap();
    let config = setup(dir.path(), "http://127.0.0.1:9");
    let args = |extra: &[&str]| {
        let mut all = vec!["--config", config.to_str().unwrap(), "check"];
        all.extend_from_slice(extra);
        cli(&all)
    };
    let mut out = Vec::new();
    assert_eq!(execute(&args(&["--json"]), &mut out).await.unwrap(), Exit::Unsatisfied);
    let health: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(health["sources"][0]["dimensions"][0]["reason"], "never_scanned");
    let produced = crate::testutil::Produced::new(
        &crate::testutil::run_id("2026-10-15T031502Z"),
        "app-db",
        b"dump",
        "2026-10-15T03:15:03Z",
    );
    catalogue(&config, &produced).await;
    let mut out = Vec::new();
    let exit = execute(&args(&["--host", "app1", "--source", "app-db"]), &mut out).await.unwrap();
    let text = String::from_utf8(out).unwrap();
    assert!(text.starts_with("app1/app-db: "), "{text}");
    assert_eq!(exit == Exit::Satisfied, text.contains(": satisfied"));
    assert!(text.contains("[changed]"));
}

#[tokio::test]
async fn verify_downloads_pinned_bytes_and_exits_by_requested_evidence() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let config = setup(dir.path(), &server.uri());
    let produced = crate::testutil::Produced::new(
        &crate::testutil::run_id("2026-10-15T031502Z"),
        "app-db",
        b"database dump",
        "2026-10-15T03:15:03Z",
    );
    catalogue(&config, &produced).await;
    let key = produced.key("daily", "app1");
    let respond = |body: Vec<u8>| {
        ResponseTemplate::new(200)
            .insert_header("ETag", "\"etag-0\"")
            .insert_header("Last-Modified", "Thu, 15 Oct 2026 03:20:00 GMT")
            .set_body_bytes(body)
    };
    Mock::given(method("GET"))
        .and(path(format!("/backups/{key}")))
        .respond_with(respond(produced.stored.clone()))
        .mount(&server)
        .await;
    let run = |extra: &[&str]| {
        let mut all = vec![
            "--config",
            config.to_str().unwrap(),
            "verify",
            "--max-bytes",
            "1MiB",
            "--max-duration",
            "1m",
        ];
        all.extend_from_slice(extra);
        cli(&all)
    };
    let mut out = Vec::new();
    assert_eq!(execute(&run(&["--json"]), &mut out).await.unwrap(), Exit::Satisfied);
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["verification"]["attempts"][0]["level"], "decoded");
    let mut out = Vec::new();
    assert_eq!(execute(&run(&["--no-decode", "--key", &key]), &mut out).await.unwrap(), Exit::Satisfied);
    assert!(String::from_utf8(out).unwrap().contains("stored_bytes_verified"));
    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().all(|r| r.method.as_str() == "GET" && r.headers["if-match"] == "\"etag-0\""));

    server.reset().await;
    let mut corrupt = produced.stored.clone();
    corrupt[3] ^= 1;
    Mock::given(method("GET")).respond_with(respond(corrupt)).mount(&server).await;
    let mut out = Vec::new();
    assert_eq!(execute(&run(&[]), &mut out).await.unwrap(), Exit::Unsatisfied);
    let text = String::from_utf8(out).unwrap();
    assert!(text.contains("(hash_mismatch) FAILED") && text.contains("1 verified, 0 deferred"), "{text}");
    assert!(Cli::try_parse_from(["noark-recovery", "verify", "--max-bytes", "lots"]).is_err());
    assert!(Cli::try_parse_from(["noark-recovery", "verify", "--max-duration", "soon"]).is_err());
    std::fs::write(dir.path().join("identity.txt"), "AGE-SECRET-KEY-1INVALID\n").unwrap();
    assert!(execute(&run(&[]), &mut Vec::new()).await.is_err(), "an unusable identity is a setup failure");
}

#[tokio::test]
async fn acknowledge_clears_one_recorded_anomaly_until_its_subject_changes() {
    let dir = tempfile::tempdir().unwrap();
    let config = setup(dir.path(), "http://127.0.0.1:9");
    let mut ledger = crate::ledger::Ledger::open(&Config::load(&config).unwrap().companion.ledger).unwrap();
    let at = crate::testutil::ts("2026-10-15T00:00:00Z");
    let replaced = |ledger: &crate::ledger::Ledger, etag: &str| {
        ledger.add_anomaly("object_replaced", "daily/app1/app-db/x", "app1", Some("app-db"), Some(etag), at)
    };
    replaced(&ledger, "\"e1\"").unwrap();
    let args = |kind: &str, subject: &str| {
        let c = config.to_str().unwrap();
        cli(&["--config", c, "acknowledge", "--host", "app1", "--kind", kind, "--subject", subject])
    };
    let mut out = Vec::new();
    assert_eq!(
        execute(&args("object_replaced", "daily/app1/app-db/x"), &mut out).await.unwrap(),
        Exit::Satisfied
    );
    assert!(String::from_utf8(out).unwrap().starts_with("acknowledged object_replaced"));
    let again = execute(&args("object_replaced", "daily/app1/app-db/x"), &mut Vec::new()).await;
    assert_eq!(again.unwrap_err().to_string(), "no such anomaly", "already acknowledged");
    replaced(&ledger, "\"e1\"").unwrap();
    assert!(ledger.anomalies("app1").unwrap().is_empty(), "seen again unchanged, it stays acknowledged");
    replaced(&ledger, "\"e2\"").unwrap();
    assert_eq!(ledger.anomalies("app1").unwrap().len(), 1, "replaced once more");

    // Manifest disagreements are recomputed by every scan and are refused, not hidden until then.
    ledger.replace_anomalies("app1", "manifest_disagreement", &["grace".into()], at).unwrap();
    let refused = execute(&args("manifest_disagreement", "grace"), &mut Vec::new()).await;
    assert!(refused.unwrap_err().to_string().starts_with("manifest disagreements cannot be acknowledged"));
    assert_eq!(ledger.anomalies("app1").unwrap().len(), 2);
}

#[tokio::test]
async fn drill_restores_a_downloaded_artifact_and_exits_by_its_goal() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let config = setup(dir.path(), &server.uri());
    let bin = crate::testutil::fake_postgres(dir.path());
    let profile = format!(
        "restore_profile = \"pg\"\n[[restore_profile]]\nname = \"pg\"\nbindir = \"{}\"\n",
        bin.display()
    );
    let text = std::fs::read_to_string(&config)
        .unwrap()
        .replace("type = \"postgres\"", &format!("type = \"postgres\"\n{profile}"));
    std::fs::write(&config, text).unwrap();
    let path_arg = config.to_str().unwrap();
    let mut out = Vec::new();
    let none =
        execute(&cli(&["--config", path_arg, "drill", "--host", "app1", "--source", "app-db"]), &mut out)
            .await;
    assert_eq!(none.unwrap(), Exit::Unsatisfied);
    assert!(String::from_utf8(out).unwrap().contains("no present artifact"));
    let produced = crate::testutil::Produced::new(
        &crate::testutil::run_id("2026-10-15T031502Z"),
        "app-db",
        b"PGDMP archive",
        "2026-10-15T03:15:03Z",
    );
    catalogue(&config, &produced).await;
    Mock::given(method("GET"))
        .and(path(format!("/backups/{}", produced.key("daily", "app1"))))
        .respond_with(
            ResponseTemplate::new(200)
                .insert_header("ETag", "\"etag-0\"")
                .insert_header("Last-Modified", "Thu, 15 Oct 2026 03:20:00 GMT")
                .set_body_bytes(produced.stored.clone()),
        )
        .mount(&server)
        .await;
    let mut out = Vec::new();
    let args = cli(&["--config", path_arg, "drill", "--host", "app1", "--source", "app-db", "--json"]);
    assert_eq!(execute(&args, &mut out).await.unwrap(), Exit::Satisfied);
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["drill"]["level"], "restored");
    std::fs::write(bin.join("fail-pg_restore"), b"").unwrap();
    let mut out = Vec::new();
    let args = cli(&["--config", path_arg, "drill", "--host", "app1", "--source", "app-db"]);
    assert_eq!(execute(&args, &mut out).await.unwrap(), Exit::Unsatisfied);
    assert!(String::from_utf8(out).unwrap().contains("(restore_failed) FAILED"));
    let unknown = cli(&["--config", path_arg, "drill", "--host", "app9", "--source", "app-db"]);
    assert!(execute(&unknown, &mut Vec::new()).await.is_err());
}

#[tokio::test]
async fn recover_plans_then_prepares_a_bundle_through_the_cli() {
    let server = MockServer::start().await;
    let dir = tempfile::tempdir().unwrap();
    let config = setup(dir.path(), &server.uri());
    let c = config.to_str().unwrap();
    let plan_path = dir.path().join("plan.json");
    let p = plan_path.to_str().unwrap();
    let plan_args = |extra: &[&str]| {
        let mut all =
            vec!["--config", c, "recover", "plan", "--host", "app1", "--source", "app-db", "--output", p];
        all.extend_from_slice(extra);
        cli(&all)
    };
    let mut out = Vec::new();
    assert_eq!(execute(&plan_args(&[]), &mut out).await.unwrap(), Exit::Unsatisfied);
    assert!(String::from_utf8(out).unwrap().contains("no present artifact meets the selection"));
    let produced = crate::testutil::Produced::new(
        &crate::testutil::run_id("2026-10-15T031502Z"),
        "app-db",
        b"PGDMP from the cli",
        "2026-10-15T03:15:03Z",
    );
    catalogue(&config, &produced).await;
    let mut out = Vec::new();
    let args = plan_args(&[
        "--tier",
        "daily",
        "--min-evidence",
        "observed",
        "--at-or-before",
        "2026-10-16T00:00:00Z",
    ]);
    assert_eq!(execute(&args, &mut out).await.unwrap(), Exit::Satisfied);
    let text = String::from_utf8(out).unwrap();
    assert!(text.starts_with("recovery point: ") && text.contains("plan written to"), "{text}");
    assert_eq!(std::fs::metadata(&plan_path).unwrap().permissions().mode() & 0o777, 0o600);
    assert!(
        execute(&plan_args(&[]), &mut Vec::new()).await.is_err(),
        "an existing plan is never overwritten"
    );
    let json_plan = dir.path().join("plan2.json");
    let mut out = Vec::new();
    let args = cli(&[
        "--config",
        c,
        "recover",
        "plan",
        "--host",
        "app1",
        "--source",
        "app-db",
        "--output",
        json_plan.to_str().unwrap(),
        "--json",
    ]);
    execute(&args, &mut out).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert!(json["explanation"].is_array() && json["plan"]["object"]["key"].is_string());
    for bad in [["--tier", "hourly"], ["--min-evidence", "vibes"]] {
        let mut all =
            vec!["noark-recovery", "recover", "plan", "--host", "h", "--source", "s", "--output", "o"];
        all.extend_from_slice(&bad);
        assert!(Cli::try_parse_from(all).is_err());
    }

    let body = |bytes: Vec<u8>| {
        ResponseTemplate::new(200)
            .insert_header("ETag", "\"etag-0\"")
            .insert_header("Last-Modified", "Thu, 15 Oct 2026 03:20:00 GMT")
            .set_body_bytes(bytes)
    };
    Mock::given(method("GET")).respond_with(body(produced.stored.clone())).mount(&server).await;
    let target = dir.path().join("bundle");
    let prepare = |target: &std::path::Path, extra: &[&str]| {
        let mut all =
            vec!["--config", c, "recover", "prepare", "--plan", p, "--target", target.to_str().unwrap()];
        all.extend_from_slice(extra);
        cli(&all)
    };
    let mut out = Vec::new();
    assert_eq!(execute(&prepare(&target, &["--json"]), &mut out).await.unwrap(), Exit::Satisfied);
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["prepared"]["decoded_bytes"], 18);
    assert_eq!(std::fs::read(target.join("decoded.pgdump")).unwrap(), b"PGDMP from the cli");
    server.reset().await;
    let mut corrupt = produced.stored.clone();
    corrupt[4] ^= 1;
    Mock::given(method("GET")).respond_with(body(corrupt)).mount(&server).await;
    let other = dir.path().join("bundle2");
    let mut out = Vec::new();
    let args = prepare(&other, &["--keep-download", "--max-duration", "10m"]);
    assert_eq!(execute(&args, &mut out).await.unwrap(), Exit::Unsatisfied);
    assert!(String::from_utf8(out).unwrap().starts_with("not prepared: hash_mismatch"));
    let mut out = Vec::new();
    assert_eq!(execute(&prepare(&other, &[]), &mut out).await.unwrap(), Exit::Unsatisfied);
    assert!(!other.exists());
    assert!(execute(&prepare(&target, &[]), &mut Vec::new()).await.is_err(), "existing target");
}
