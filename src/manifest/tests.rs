use super::*;
use crate::config::{MonthlyTier, WeeklyTier};

fn config(tiers: &str) -> (tempfile::TempDir, Config) {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("f.txt"), b"x").unwrap();
    let text = format!(
        r#"
[noark]
host = "app1"
schedule = "15 03 * * *"
grace = "6h"
[storage]
endpoint = "https://s3.example"
region = "fr-par"
bucket = "b"
{encryption}
{tiers}
[[source]]
name = "app-db"
type = "postgres"
dsn = "postgresql://noark@localhost/app"
[[source]]
name = "uploads"
type = "files"
paths = ["{}"]
"#,
        dir.path().display(),
        encryption = crate::commands::testutil::encryption_toml(),
    );
    let cfg = Config::from_toml(&text).unwrap();
    (dir, cfg)
}

#[test]
fn manifest_matches_documented_schema() {
    let (_dir, cfg) = config("[tiers]\ndaily = true\nweekly = \"sun\"\nmonthly = 1");
    let now: Timestamp = "2026-09-11T03:15:42Z".parse().unwrap();
    let mut state = State::default();
    state.record(
        "app-db",
        &[Tier::Daily],
        now,
        LastRun {
            artifact: None,
            at: now,
            key: "daily/app1/app-db/2026-09-11T031542Z.pgdump.zst".into(),
            bytes: 48_213_344,
            sha256: "abc".into(),
        },
    );
    let manifest = build(&cfg, &state, now);
    let json: serde_json::Value = serde_json::from_str(&manifest.to_json()).unwrap();
    assert_eq!(json["noark_version"], crate::VERSION);
    assert_eq!(json["host"], "app1");
    assert_eq!(json["schedule"], "15 03 * * *");
    assert_eq!(json["grace"], "6h");
    assert_eq!(json["generated_at"], "2026-09-11T03:15:42Z");
    assert_eq!(json["tiers"], serde_json::json!({"daily": true, "weekly": "sun", "monthly": 1}));
    assert_eq!(json["sources"].as_array().unwrap().len(), 2);
    let db = &json["sources"][0];
    assert_eq!(db["name"], "app-db");
    assert_eq!(db["type"], "postgres");
    assert_eq!(db["key_prefix"], "daily/app1/app-db/");
    assert_eq!(db["last_run"]["key"], "daily/app1/app-db/2026-09-11T031542Z.pgdump.zst");
    assert_eq!(db["last_run"]["bytes"], 48_213_344);
    assert_eq!(db["last_run"]["sha256"], "abc");
    assert_eq!(db["last_run"]["at"], "2026-09-11T03:15:42Z");
    let files = &json["sources"][1];
    assert_eq!(files["type"], "files");
    assert!(files["last_run"].is_null());
    assert!(manifest.to_json().ends_with("}\n"));
    let back: Manifest = serde_json::from_str(&manifest.to_json()).unwrap();
    assert_eq!(back, manifest);
}

#[test]
fn primary_tier_follows_enabled_tiers() {
    let all = TiersSection { daily: true, weekly: WeeklyTier::Off, monthly: MonthlyTier::Off };
    assert_eq!(primary_tier(&all), Tier::Daily);
    let weekly = TiersSection {
        daily: false,
        weekly: WeeklyTier::On(jiff::civil::Weekday::Sunday),
        monthly: MonthlyTier::On(1),
    };
    assert_eq!(primary_tier(&weekly), Tier::Weekly);
    let monthly = TiersSection { daily: false, weekly: WeeklyTier::Off, monthly: MonthlyTier::On(1) };
    assert_eq!(primary_tier(&monthly), Tier::Monthly);
    let (_dir, cfg) = config("[tiers]\ndaily = false\nmonthly = 1");
    let manifest = build(&cfg, &State::default(), Timestamp::UNIX_EPOCH);
    assert_eq!(manifest.sources[0].key_prefix, "monthly/app1/app-db/");
}
