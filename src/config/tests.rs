use super::*;

fn minimal(extra_sources: &str) -> String {
    format!(
        r#"
[noark]
host = "app1"
schedule = "15 3 * * *"
[storage]
endpoint = "https://s3.example"
region = "fr-par"
bucket = "b"
{encryption}
{extra_sources}
"#,
        encryption = crate::commands::testutil::encryption_toml(),
    )
}

fn files_source(dir: &Path) -> String {
    format!("[[source]]\nname = \"files\"\ntype = \"files\"\npaths = [\"{}\"]\n", dir.display())
}

fn tmp_with_file() -> tempfile::TempDir {
    let dir = tempfile::tempdir().unwrap();
    std::fs::write(dir.path().join("a.txt"), b"hello").unwrap();
    dir
}

#[test]
fn resource_controls_have_bounded_explicit_defaults() {
    let dir = tmp_with_file();
    let base = minimal(&files_source(dir.path()));
    let cfg = Config::from_toml(&base).unwrap();
    assert_eq!(cfg.noark.zstd_threads, 0);
    assert_eq!(cfg.storage.upload_concurrency, 4);
    assert!(cfg.storage.upload_bandwidth.is_none());
    assert_eq!(cfg.noark.progress_interval.as_ref().map(|i| i.as_str()), Some("1m"));
    let with = |table: &str, line: &str| {
        Config::from_toml(&base.replace(&format!("[{table}]"), &format!("[{table}]\n{line}")))
    };
    let rate = with("storage", "upload_bandwidth = \"10MiB/s\"").unwrap().storage.upload_bandwidth.unwrap();
    assert_eq!(rate.0.get(), 10 << 20);
    assert!(with("storage", "upload_bandwidth = \"0B/s\"").is_err());
    assert!(with("noark", "progress_interval = false").unwrap().noark.progress_interval.is_none());
    let interval = with("noark", "progress_interval = \"5s\"").unwrap().noark.progress_interval.unwrap();
    assert_eq!(interval.to_std(), std::time::Duration::from_secs(5));
    for rejected in ["\"500ms\"", "true", "\"-1s\""] {
        assert!(with("noark", &format!("progress_interval = {rejected}")).is_err(), "{rejected}");
    }
    for (workers, concurrency) in [(0, 1), (2, 4), (32, 16)] {
        let text = base
            .replace("[noark]", &format!("[noark]\nzstd_threads = {workers}"))
            .replace("[storage]", &format!("[storage]\nupload_concurrency = {concurrency}"));
        assert!(Config::from_toml(&text).is_ok());
    }
    for (field, table, value) in [
        ("zstd_threads", "noark", "33"),
        ("zstd_threads", "noark", "-1"),
        ("upload_concurrency", "storage", "0"),
        ("upload_concurrency", "storage", "17"),
    ] {
        let text = base.replace(&format!("[{table}]"), &format!("[{table}]\n{field} = {value}"));
        assert!(Config::from_toml(&text).is_err());
    }
}

fn problems(text: &str) -> Vec<String> {
    match Config::from_toml(text) {
        Err(ConfigError::Invalid(p)) => p,
        other => panic!("expected validation problems, got {other:?}"),
    }
}

#[test]
fn parses_full_example_with_defaults() {
    let dir = tmp_with_file();
    let sqlite = dir.path().join("cache.sqlite");
    std::fs::write(&sqlite, b"").unwrap();
    let text = format!(
        r#"
[noark]
host = "app1"
schedule = "15 03 * * *"
grace = "6h"
state_dir = "/var/lib/noark"
temp_dir = "/var/tmp/noark"
zstd_level = 5
upload_timeout = "30m"

[storage]
endpoint = "https://s3.fr-par.scw.cloud"
region = "fr-par"
bucket = "acme-backups"
path_style = false
credentials_file = "/etc/noark/credentials"

{encryption}

[tiers]
daily = true
weekly = "sun"
monthly = 1

[[source]]
name = "app-db"
type = "postgres"
dsn = "postgresql://noark@localhost:5432/app"
extra_args = ["--no-owner"]

[[source]]
name = "cache-db"
type = "sqlite"
path = "{sqlite}"

[[source]]
name = "analytics"
type = "duckdb"
path = "{sqlite}"
mode = "filecopy"
pre_command = "true"
post_command = "true"

[[source]]
name = "uploads"
type = "files"
paths = ["{dir}"]
exclude = ["**/*.tmp"]
"#,
        sqlite = sqlite.display(),
        dir = dir.path().display(),
        encryption = crate::commands::testutil::encryption_toml(),
    );
    let cfg = Config::from_toml(&text).unwrap();
    assert_eq!(cfg.host(), "app1");
    assert_eq!(cfg.noark.grace.as_str(), "6h");
    assert_eq!(cfg.noark.grace.duration().as_secs(), 6 * 3600);
    assert_eq!(cfg.noark.upload_timeout.to_std(), std::time::Duration::from_secs(1800));
    assert_eq!(cfg.noark.zstd_level, 5);
    assert_eq!(cfg.tiers.weekly, WeeklyTier::On(Weekday::Sunday));
    assert_eq!(cfg.tiers.monthly, MonthlyTier::On(1));
    assert_eq!(cfg.sources.len(), 4);
    assert_eq!(cfg.sources[0].name(), "app-db");
    assert_eq!(cfg.sources[0].kind(), SourceKind::Postgres);
    assert_eq!(cfg.sources[1].kind(), SourceKind::Sqlite);
    assert_eq!(cfg.sources[2].kind(), SourceKind::Duckdb);
    assert_eq!(cfg.sources[3].kind(), SourceKind::Files);
    match &cfg.sources[0] {
        SourceConfig::Postgres(p) => {
            assert_eq!(p.pg_dump, "pg_dump");
            assert_eq!(p.extra_args, vec!["--no-owner"]);
        }
        other => panic!("{other:?}"),
    }
    match &cfg.sources[2] {
        SourceConfig::Duckdb(d) => {
            assert_eq!(d.duckdb, "duckdb");
            assert_eq!(d.mode, DuckdbMode::Filecopy);
        }
        other => panic!("{other:?}"),
    }
    let SourceConfig::Sqlite(s) = &cfg.sources[1] else { panic!() };
    assert!(s.quick_check);
    let SourceConfig::Files(f) = &cfg.sources[3] else { panic!() };
    assert_eq!(f.exclude, vec!["**/*.tmp"]);
    // Tiers serialise the way the manifest wants them.
    let json = serde_json::to_string(&cfg.tiers).unwrap();
    assert_eq!(json, r#"{"daily":true,"weekly":"sun","monthly":1}"#);
}

#[test]
fn defaults_apply_when_omitted() {
    let dir = tmp_with_file();
    let cfg = Config::from_toml(&minimal(&files_source(dir.path()))).unwrap();
    assert_eq!(cfg.noark.state_dir, PathBuf::from("/var/lib/noark"));
    assert_eq!(cfg.noark.temp_dir, PathBuf::from("/var/tmp/noark"));
    assert_eq!(cfg.noark.zstd_level, 3);
    assert_eq!(cfg.noark.grace.as_str(), "6h");
    assert_eq!(cfg.noark.upload_timeout.as_str(), "30m");
    assert_eq!(cfg.tiers, TiersSection::default());
    assert!(!cfg.storage.path_style);
    assert!(cfg.storage.credentials_file.is_none());
    let json = serde_json::to_string(&cfg.tiers).unwrap();
    assert_eq!(json, r#"{"daily":true,"weekly":false,"monthly":false}"#);
}

#[test]
fn host_defaults_to_hostname() {
    let dir = tmp_with_file();
    let text = minimal(&files_source(dir.path())).replace("host = \"app1\"\n", "");
    let cfg = Config::from_toml(&text).unwrap();
    assert!(!cfg.host().is_empty());
    let mut cfg2 = cfg.clone();
    cfg2.noark.host = Some(String::new());
    cfg2.resolve_host(|| "injected".to_string());
    assert_eq!(cfg2.host(), "injected");
    cfg2.noark.host = None;
    assert_eq!(cfg2.host(), "localhost");
    // An explicit host is never overwritten.
    let mut cfg3 = cfg.clone();
    cfg3.noark.host = Some("keep".into());
    cfg3.resolve_host(|| "injected".to_string());
    assert_eq!(cfg3.host(), "keep");
}

#[test]
fn system_hostname_is_never_empty() {
    assert!(!system_hostname().is_empty());
}

#[test]
fn load_reads_a_file_and_reports_missing_files() {
    let dir = tmp_with_file();
    let path = dir.path().join("noark.toml");
    std::fs::write(&path, minimal(&files_source(dir.path()))).unwrap();
    assert!(Config::load(&path).is_ok());
    let err = Config::load(&dir.path().join("missing.toml")).unwrap_err();
    assert!(err.to_string().contains("cannot read config file"), "{err}");
}

#[test]
fn parse_errors_are_reported() {
    let err = Config::from_toml("this is not toml").unwrap_err();
    assert!(matches!(err, ConfigError::Parse(_)));
    assert!(err.to_string().starts_with("cannot parse config"));
    // Unknown fields are rejected at every level.
    let dir = tmp_with_file();
    let text = minimal(&files_source(dir.path())).replace("[storage]", "[storage]\nbogus = 1");
    assert!(matches!(Config::from_toml(&text), Err(ConfigError::Parse(_))));
    let text = minimal(&files_source(dir.path())) + "bogus = 1\n";
    assert!(matches!(Config::from_toml(&text), Err(ConfigError::Parse(_))));
    // Unknown source type.
    let text = minimal("[[source]]\nname = \"x\"\ntype = \"mysql\"\n");
    assert!(matches!(Config::from_toml(&text), Err(ConfigError::Parse(_))));
}

#[test]
fn tier_parsing_edge_cases() {
    let dir = tmp_with_file();
    let base = minimal(&files_source(dir.path()));
    for (tiers, _needle) in [
        ("[tiers]\nweekly = true", "ambiguous"),
        ("[tiers]\nweekly = \"someday\"", "unknown weekday"),
        ("[tiers]\nmonthly = true", "ambiguous"),
        ("[tiers]\nmonthly = 0", "not in 1..=31"),
        ("[tiers]\nmonthly = 32", "not in 1..=31"),
        ("[tiers]\nmonthly = \"first\"", "untagged"),
    ] {
        let err = Config::from_toml(&format!("{base}\n{tiers}\n")).unwrap_err();
        assert!(matches!(err, ConfigError::Parse(_)));
    }
    let cfg = Config::from_toml(&format!("{base}\n[tiers]\nweekly = \"Monday\"\nmonthly = 31\n")).unwrap();
    assert_eq!(cfg.tiers.weekly, WeeklyTier::On(Weekday::Monday));
    assert_eq!(cfg.tiers.monthly, MonthlyTier::On(31));
    let cfg = Config::from_toml(&format!("{base}\n[tiers]\nweekly = false\nmonthly = false\n")).unwrap();
    assert_eq!(cfg.tiers.weekly, WeeklyTier::Off);
    assert_eq!(cfg.tiers.monthly, MonthlyTier::Off);
    let cfg = Config::from_toml(&format!("{base}\n[tiers]\ndaily = false\nmonthly = 15\n")).unwrap();
    assert!(!cfg.tiers.daily);
    let json = serde_json::to_string(&cfg.tiers).unwrap();
    assert_eq!(json, r#"{"daily":false,"weekly":false,"monthly":15}"#);
}

#[test]
fn weekday_names_round_trip() {
    for (name, wd) in [
        ("mon", Weekday::Monday),
        ("tue", Weekday::Tuesday),
        ("wed", Weekday::Wednesday),
        ("thu", Weekday::Thursday),
        ("fri", Weekday::Friday),
        ("sat", Weekday::Saturday),
        ("sun", Weekday::Sunday),
    ] {
        assert_eq!(parse_weekday(name), Some(wd));
        assert_eq!(parse_weekday(&name.to_uppercase()), Some(wd));
        assert_eq!(weekday_name(wd), name);
    }
    for long in ["monday", "tuesday", "wednesday", "thursday", "friday", "saturday", "sunday"] {
        assert!(parse_weekday(long).is_some());
    }
    assert_eq!(parse_weekday("funday"), None);
}

#[test]
fn duration_strings() {
    assert_eq!(DurationString::parse("6h").unwrap().duration().as_secs(), 21600);
    assert_eq!(DurationString::parse("30m").unwrap().duration().as_secs(), 1800);
    assert_eq!(DurationString::parse("1h 30m").unwrap().duration().as_secs(), 5400);
    assert_eq!(DurationString::parse("2d").unwrap().duration().as_secs(), 172_800);
    assert_eq!(DurationString::parse("PT6H").unwrap().duration().as_secs(), 21600);
    assert!(DurationString::parse("0s").unwrap_err().contains("must be positive"));
    assert!(DurationString::parse("-5m").unwrap_err().contains("must be positive"));
    assert!(DurationString::parse("banana").unwrap_err().contains("invalid duration"));
    let d: DurationString = "45s".parse().unwrap();
    assert_eq!(d.to_string(), "45s");
    assert_eq!(d.as_str(), "45s");
    assert_eq!(serde_json::to_string(&d).unwrap(), "\"45s\"");
    let back: DurationString = serde_json::from_str("\"45s\"").unwrap();
    assert_eq!(back, d);
    assert!(serde_json::from_str::<DurationString>("\"nope\"").is_err());
}

#[test]
fn validation_collects_every_problem() {
    let dir = tempfile::tempdir().unwrap();
    let empty_dir = dir.path().join("empty");
    std::fs::create_dir(&empty_dir).unwrap();
    let text = format!(
        r#"
[noark]
host = "app1"
schedule = "not a cron"
zstd_level = 99
[storage]
endpoint = "s3.example"
region = ""
bucket = ""
{encryption}
[tiers]
daily = false
[[source]]
name = "Bad Name"
type = "postgres"
dsn = "postgresql://u:secret@h/db"
[[source]]
name = "dup"
type = "postgres"
dsn = ""
[[source]]
name = "dup"
type = "sqlite"
path = "{missing}"
[[source]]
name = "duck"
type = "duckdb"
path = "{missing}"
[[source]]
name = "nofiles"
type = "files"
paths = []
[[source]]
name = "emptydir"
type = "files"
paths = ["{empty}"]
[[source]]
name = "badglob"
type = "files"
paths = ["{empty}"]
exclude = ["[unclosed"]
"#,
        missing = dir.path().join("missing.db").display(),
        empty = empty_dir.display(),
        encryption = crate::commands::testutil::encryption_toml(),
    );
    let p = problems(&text);
    let joined = p.join("\n");
    for needle in [
        "noark.schedule",
        "zstd_level: 99",
        "storage.endpoint",
        "storage.bucket",
        "storage.region",
        "at least one tier",
        "source name must match",
        "must not contain a password",
        "`dup`: dsn must not be empty",
        "`dup`: duplicate name",
        "is not an existing file",
        "`nofiles`: paths must not be empty",
        "`emptydir`: no files match",
        "`badglob`: invalid source glob",
    ] {
        assert!(joined.contains(needle), "missing {needle:?} in:\n{joined}");
    }
    let err = ConfigError::Invalid(p);
    assert!(err.to_string().starts_with("invalid config:\n  - "));
}

#[test]
fn no_sources_is_a_problem() {
    let p = problems(&minimal(""));
    assert_eq!(p, vec!["at least one [[source]] is required".to_string()]);
}

#[test]
fn schedule_validation() {
    assert!(validate_schedule("15 3 * * *").is_ok());
    assert!(validate_schedule("*/5 * * * 1-5").is_ok());
    assert!(validate_schedule("0 0 1 * *").is_ok());
    assert!(validate_schedule("15 3 * * * *").is_err(), "six fields rejected");
    assert!(validate_schedule("99 3 * * *").is_err());
    assert!(validate_schedule("").is_err());
}

#[test]
fn names() {
    assert!(valid_name("a"));
    assert!(valid_name("app-db"));
    assert!(valid_name("0abc"));
    assert!(valid_name(&"a".repeat(64)));
    assert!(!valid_name(&"a".repeat(65)));
    assert!(!valid_name(""));
    assert!(!valid_name("-abc"));
    assert!(!valid_name("App"));
    assert!(!valid_name("a_b"));
    assert!(!valid_name("a b"));
}

#[test]
fn dsn_password_detection() {
    assert!(dsn_has_password("postgresql://user:pw@host/db"));
    assert!(dsn_has_password("postgres://user:@host:5432/db?sslmode=require"));
    assert!(!dsn_has_password("postgresql://user@host/db"));
    assert!(!dsn_has_password("postgresql://host/db?user=x"));
    assert!(!dsn_has_password("postgresql:///db"));
    assert!(dsn_has_password("host=h user=u password=p"));
    assert!(dsn_has_password("host=h PASSWORD=p"));
    assert!(!dsn_has_password("host=h user=u dbname=app"));
    assert!(!dsn_has_password("postgresql://user@host/db?x=a:b@c"));
}

#[test]
fn encryption_configuration_never_echoes_private_material() {
    use crate::commands::testutil::{encryption_toml, identity, recipient};
    use age::secrecy::ExposeSecret;
    let dir = tmp_with_file();
    let base = minimal(&files_source(dir.path())).replace(&encryption_toml(), "");
    let public = recipient();
    let secret = identity().to_string();
    let config = Config::from_toml(&format!("{base}\n[encryption]\nrecipients = [\"{public}\"]")).unwrap();
    assert_eq!(config.encryption.info().recipients.len(), 1);
    // A config without the section cannot run: there is no unencrypted mode.
    let missing = Config::from_toml(&base).unwrap_err().to_string();
    assert!(missing.contains("missing [encryption] section"), "{missing}");
    assert!(missing.contains("post-quantum"), "{missing}");
    // A classical age X25519 recipient (and its identity) is refused.
    let classical = "age1ysxuaeqlk7xd8uqsh8lsnfwt9jzzjlqf49ruhpjrrj5yatlcuf7qke4pqe";
    for section in [
        format!("[encryption]\nrecipients = [\"{}\"]", secret.expose_secret()),
        format!("[encryption]\nrecipients = \"{}\"", secret.expose_secret()),
        format!("[encryption]\nrecipients = [\"{}", secret.expose_secret()),
        format!("[encryption]\n{} = []", secret.expose_secret()),
        "[encryption]\nrecipients = []".into(),
        "[encryption]\nunknown = []".into(),
        format!("[encryption]\nrecipients = [\"{public}\", \"{public}\"]"),
        format!("[encryption]\nrecipients = [\"{classical}\"]"),
    ] {
        let error = Config::from_toml(&format!("{base}\n{section}")).unwrap_err();
        assert!(!error.to_string().contains(secret.expose_secret()));
        assert!(!format!("{error:?}").contains(secret.expose_secret()));
    }
}

#[test]
fn schedule_timezones_are_explicit_and_validated() {
    let dir = tempfile::tempdir().unwrap();
    let mut config = crate::commands::testutil::config_in(dir.path(), "");
    assert_eq!(config.noark.schedule_timezone, "UTC");
    config.noark.schedule_timezone = "Europe/Stockholm".into();
    config.validate().unwrap();
    config.noark.schedule_timezone = "not/a/timezone".into();
    assert!(config.validate().is_err());
}

#[test]
fn spool_retry_thresholds_are_strict_and_can_be_disabled() {
    let dir = tempfile::tempdir().unwrap();
    let config = crate::commands::testutil::config_in(
        dir.path(),
        "[spool]\nmax_age = false\nmax_attempts = false\nreplay_timeout = \"2m\"\nexpiry_action = \"quarantine\"",
    );
    assert!(config.spool.max_age.is_none() && config.spool.max_attempts.is_none());
    assert_eq!(config.spool.replay_timeout.unwrap().to_std(), std::time::Duration::from_secs(120));
    for text in [
        "max_age = true",
        "max_age = \"0s\"",
        "max_attempts = 0",
        "max_attempts = true",
        "max_attempts = -1",
        "expiry_action = \"delete\"",
    ] {
        assert!(toml::from_str::<SpoolSection>(text).is_err());
    }
    let limits: SpoolSection = toml::from_str("max_age = \"2d\"\nmax_attempts = 3").unwrap();
    assert_eq!(limits.max_attempts, Some(3));
    assert_eq!(limits.max_age.unwrap().duration().as_hours(), 48);
}

#[test]
fn inspection_validates_structure_without_accessing_live_source_data() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("config.toml");
    let text = minimal(
        r#"
[[source]]
name = "sqlite"
type = "sqlite"
path = "/definitely-missing/source.sqlite"
[[source]]
name = "duckdb"
type = "duckdb"
path = "/definitely-missing/source.duckdb"
[[source]]
name = "files"
type = "files"
paths = ["/definitely-missing/*.txt"]
"#,
    );
    std::fs::write(&path, text).unwrap();
    assert!(Config::load(&path).is_err());
    assert_eq!(Config::load_for_inspection(&path).unwrap().sources.len(), 3);
    std::fs::write(&path, "[noark]\nschedule = 'bad'").unwrap();
    assert!(Config::load_for_inspection(&path).is_err());
}

#[test]
fn endpoint_host_and_name_diagnostics_never_echo_embedded_credentials() {
    let dir = tmp_with_file();
    let base = minimal(&files_source(dir.path()));
    let sentinel = "MOCK_PASSWORD=do-not-echo";
    for endpoint in [
        format!("https://user:{sentinel}@s3.example"),
        format!("https://s3.example?{sentinel}"),
        format!("https://s3.example#{sentinel}"),
        "http://".into(),
    ] {
        let text = base.replace("https://s3.example", &endpoint);
        let error = Config::from_toml(&text).unwrap_err().to_string();
        assert!(!error.contains(sentinel));
        assert!(error.contains("storage.endpoint"));
    }
    for host in ["../escape", ".", "..", "host/name"] {
        let text = base.replace("host = \"app1\"", &format!("host = \"{host}\""));
        assert!(Config::from_toml(&text).is_err());
    }
    let text = base.replace("name = \"files\"", &format!("name = \"{sentinel}\""));
    assert!(!Config::from_toml(&text).unwrap_err().to_string().contains(sentinel));
    let text = base.replace("15 3 * * *", sentinel);
    assert!(!Config::from_toml(&text).unwrap_err().to_string().contains(sentinel));
}

#[test]
fn disk_defaults_and_explicit_capacity_are_validated() {
    let dir = tmp_with_file();
    let base = minimal(&files_source(dir.path()));
    let defaults = Config::from_toml(&base).unwrap();
    assert_eq!(defaults.disk.min_free_bytes.0, 1 << 30);
    assert_eq!(defaults.disk.initial_artifact_estimate.0, 256 << 20);
    assert_eq!(defaults.disk.estimate_margin_percent, 25);
    assert!(defaults.spool.max_bytes.is_none());
    assert_eq!(defaults.spool.control_reserve_bytes.0, 16 << 20);
    let text = format!(
        "{base}\n[disk]\nmin_free_bytes='10MB'\ninitial_artifact_estimate='1MiB'\nestimate_margin_percent=50\n[spool]\nmax_bytes='20GiB'\ncontrol_reserve_bytes='8MiB'\n"
    );
    let config = Config::from_toml(&text).unwrap();
    assert_eq!(crate::disk::Limits::configured(&config).max_spool_bytes, Some(20 << 30));
    for suffix in [
        "[disk]\nmin_free_bytes=0",
        "[disk]\nestimate_margin_percent=10001",
        "[spool]\nmax_bytes='16MiB'",
        "[disk]\nmin_free_bytes='1G'",
        "[spool]\ncontrol_reserve_bytes=0",
    ] {
        assert!(Config::from_toml(&format!("{base}\n{suffix}")).is_err());
    }
}
