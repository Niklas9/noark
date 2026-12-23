use super::*;

const SUFFIX: &str = "0123456789abcdef0123456789abcdef";

#[test]
fn names_follow_the_writer_rules() {
    for host in ["app1", "db-2.example.org", "a_b", &"h".repeat(253)] {
        assert!(valid_host(host), "{host}");
    }
    for host in ["", ".", "..", "a/b", "a b", &"h".repeat(254), "ä"] {
        assert!(!valid_host(host), "{host}");
    }
    for name in ["app-db", "0", &format!("a{}", "b".repeat(63))] {
        assert!(valid_source(name), "{name}");
    }
    for name in ["", "-a", "App", "a_b", "a.b", &"a".repeat(65)] {
        assert!(!valid_source(name), "{name}");
    }
}

#[test]
fn run_ids_carry_a_utc_capture_order_stamp() {
    let at: Timestamp = "2026-09-21T03:15:02Z".parse().unwrap();
    assert_eq!(run_id_time("2026-09-21T031502Z"), Some(at));
    assert_eq!(run_id_time(&format!("2026-09-21T031502Z-{SUFFIX}")), Some(at));
    for bad in [
        "2026-09-21T031502Z-",
        "2026-09-21T031502Z-0123",
        "2026-09-21T031502Z-0123456789ABCDEF0123456789ABCDEF",
        "2026-09-21T031502Zx0123456789abcdef0123456789abcdef",
        "2026-13-21T031502Z",
        "2026-09-21T03:15:02Z",
        "short",
        "",
    ] {
        assert_eq!(run_id_time(bad), None, "{bad}");
    }
}

#[test]
fn backup_keys_parse_strictly() {
    let key = format!("weekly/app1/app-db/2026-09-21T031502Z-{SUFFIX}.pgdump.zst.age");
    let parsed = BackupKey::parse(&key).unwrap();
    assert_eq!(parsed.tier, Tier::Weekly);
    assert_eq!((parsed.host.as_str(), parsed.source.as_str()), ("app1", "app-db"));
    assert_eq!(parsed.extension, "pgdump.zst.age");
    assert!(parsed.encrypted());
    assert_eq!(parsed.artifact_id(), format!("2026-09-21T031502Z-{SUFFIX}/app-db"));
    let legacy = BackupKey::parse("daily/app1/uploads/2026-09-11T031542Z.tar.zst").unwrap();
    assert_eq!(legacy.run_id, "2026-09-11T031542Z");
    assert!(!legacy.encrypted());
    for bad in [
        "hourly/app1/db/2026-09-11T031542Z.tar.zst",
        "daily/app1/db/2026-09-11T031542Z",
        "daily/app1/db/2026-09-11T031542Z.",
        "daily/app1/db/2026-09-11T031542Z.tar..zst",
        "daily/app1/db/2026-09-11T031542Z.TAR",
        "daily/app1/db/2026-09-11T031542Z.tar/zst",
        "daily/app1/db/x/2026-09-11T031542Z.tar.zst",
        "daily/app1/DB/2026-09-11T031542Z.tar.zst",
        "daily/../db/2026-09-11T031542Z.tar.zst",
        "daily/app1/db/nonsense.tar.zst",
        "daily/app1/db",
        &format!("daily/app1/db/2026-09-11T031542Z.{}", "a".repeat(33)),
    ] {
        assert_eq!(BackupKey::parse(bad), None, "{bad}");
    }
    assert_eq!(backup_prefix(Tier::Monthly, "app1", "db"), "monthly/app1/db/");
    assert_eq!(Tier::parse("daily"), Some(Tier::Daily));
    assert_eq!(Tier::parse("yearly"), None);
    assert_eq!(Tier::Monthly.to_string(), "monthly");
}

#[test]
fn report_and_manifest_keys_stay_under_their_host() {
    assert_eq!(report_prefix("app1"), "runs/app1/");
    assert_eq!(manifest_key("app1"), "manifest/app1/manifest.json");
    let key = format!("runs/app1/2026-09-21T031502Z-{SUFFIX}.json");
    assert_eq!(report_run_id(&key, "app1").as_deref(), Some(&*format!("2026-09-21T031502Z-{SUFFIX}")));
    assert_eq!(report_run_id(&key, "app2"), None);
    assert_eq!(report_run_id("runs/app1/2026-09-21T031502Z.txt", "app1"), None);
    assert_eq!(report_run_id("runs/app1/garbage.json", "app1"), None);
}
