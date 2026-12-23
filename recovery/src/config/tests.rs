use super::*;
use crate::testutil::config_text;

fn problems(text: &str) -> Vec<String> {
    match Config::from_toml(text) {
        Err(ConfigError::Invalid(problems)) => problems,
        other => panic!("expected validation problems, got {other:?}"),
    }
}

#[test]
fn a_complete_inventory_parses_with_defaults() {
    let dir = tempfile::tempdir().unwrap();
    let text = config_text(
        dir.path(),
        r#"max_backup_age = "26h"
max_verification_age = "8d"
max_restore_age = "35d"
restore_profile = "pg16"
assertions = "app"

[[restore_profile]]
name = "pg16"
bindir = "/usr/lib/postgresql/16/bin"

[[assertion_set]]
name = "app"
[[assertion_set.check]]
name = "users present"
sql = "SELECT count(*) > 0 FROM users"
expect = "t"
"#,
    );
    let config = Config::from_toml(&text).unwrap();
    assert_eq!(config.companion.max_catalogue_age.to_string(), "2h");
    assert!(config.companion.identity_files.is_empty());
    assert_eq!(config.verification.max_bytes, ByteSize(10 << 30));
    assert!(config.verification.decode);
    let host = config.host("app1").unwrap();
    assert_eq!(host.schedule_timezone, "UTC");
    assert_eq!(host.weekly, Some(Weekday::Sunday));
    assert_eq!(
        host.tiers(),
        vec![crate::keys::Tier::Daily, crate::keys::Tier::Weekly, crate::keys::Tier::Monthly]
    );
    let source = host.source("app-db").unwrap();
    assert_eq!(source.kind, SourceKind::Postgres);
    // There is no per-source encryption policy any more: every artifact must be post-quantum.
    let policy = config_text(dir.path(), "encryption = \"required\"");
    assert!(Config::from_toml(&policy).is_err());
    assert_eq!(config.restore_profile("pg16").unwrap().timeout.to_string(), "2h");
    assert_eq!(config.assertion_set("app").unwrap().checks[0].expect, "t");
    assert!(config.host("app9").is_none() && host.source("other").is_none());
    for kind in [SourceKind::Postgres, SourceKind::Sqlite, SourceKind::Duckdb, SourceKind::Files] {
        assert!(!kind.as_str().is_empty());
    }
    let path = dir.path().join("config.toml");
    std::fs::write(&path, &text).unwrap();
    assert!(Config::load(&path).is_ok());
    assert!(matches!(Config::load(&dir.path().join("missing.toml")), Err(ConfigError::Read { .. })));
}

#[test]
fn tier_and_weekday_forms_follow_the_writer() {
    for (day, expected) in [
        ("mon", Weekday::Monday),
        ("Tuesday", Weekday::Tuesday),
        ("wed", Weekday::Wednesday),
        ("thu", Weekday::Thursday),
        ("fri", Weekday::Friday),
        ("sat", Weekday::Saturday),
        ("sunday", Weekday::Sunday),
    ] {
        assert_eq!(parse_weekday(day), Some(expected));
    }
    assert_eq!(parse_weekday("someday"), None);
    let dir = tempfile::tempdir().unwrap();
    let base = config_text(dir.path(), "");
    let off = base.replace("weekly = \"sun\"\nmonthly = 1", "weekly = false\nmonthly = false\ndaily = true");
    assert_eq!(Config::from_toml(&off).unwrap().hosts[0].tiers(), vec![crate::keys::Tier::Daily]);
    for bad in ["weekly = true", "weekly = \"someday\"", "monthly = 32", "monthly = true"] {
        let text = base.replace("weekly = \"sun\"\nmonthly = 1", bad);
        assert!(matches!(Config::from_toml(&text), Err(ConfigError::Parse(_))), "{bad}");
    }
    let none =
        base.replace("weekly = \"sun\"\nmonthly = 1", "weekly = false\nmonthly = false\ndaily = false");
    assert!(problems(&none).iter().any(|p| p.contains("at least one tier")));
}

#[test]
fn every_problem_is_reported_without_echoing_input() {
    let dir = tempfile::tempdir().unwrap();
    let text = config_text(
        dir.path(),
        r#"restore_profile = "missing"
assertions = "missing"

[[host.source]]
name = "app-db"
type = "files"
restore_profile = "pg"

[[host.source]]
name = "Bad_Name"
type = "files"
max_restore_age = "1d"

[[host]]
name = "app1"
schedule = "nope"
schedule_timezone = "Mars/Olympus"
grace = "1h"
source = []

[[host]]
name = "../evil"
schedule = "15 3 * * *"
grace = "1h"
[[host.source]]
name = "x"
type = "sqlite"

[[restore_profile]]
name = "pg"
bindir = "/bin"
[[restore_profile]]
name = "pg"
bindir = "/bin"

[[assertion_set]]
name = "a"
check = []
[[assertion_set]]
name = "a"
[[assertion_set.check]]
name = ""
sql = " "
expect = ""
"#,
    )
    .replace("http://127.0.0.1:9", "ftp://user:pass@host/?q")
    .replace("bucket = \"backups\"", "bucket = \"\"");
    let found = problems(&text);
    for expected in [
        "storage.endpoint",
        "bucket and region",
        "unknown restore_profile",
        "unknown assertions set",
        "postgres only",
        "duplicate",
        "source name must match",
        "need a restore_profile",
        "invalid five-field cron",
        "unknown IANA",
        "at least one [[host.source]]",
        "host `app1`: duplicate",
        "safe hostname",
        "restore_profile `pg`: duplicate",
        "assertion_set `a`: duplicate",
        "every check needs",
    ] {
        assert!(found.iter().any(|p| p.contains(expected)), "missing `{expected}` in {found:#?}");
    }
    assert!(!found.iter().any(|p| p.contains("evil") || p.contains("pass") || p.contains("Bad_Name")));
    let error = Config::from_toml("[companion]\nledger = \"AGE-SECRET-KEY-1PASTED\"\n").unwrap_err();
    assert!(!error.to_string().contains("AGE-SECRET"), "{error}");
    let no_hosts = "host = []\n".to_string() + config_text(dir.path(), "").split("[[host]]").next().unwrap();
    assert!(problems(&no_hosts).iter().any(|p| p.contains("at least one [[host]]")));
}

#[test]
fn the_documented_example_parses() {
    let config = Config::from_toml(include_str!("../../examples/config.toml")).unwrap();
    assert_eq!(config.hosts[0].sources[0].name, "app-db");
    assert!(config.hosts[0].sources[0].max_verification_age.is_some());
}
