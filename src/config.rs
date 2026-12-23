//! TOML configuration schema and validation.
//!
//! Secrets never live here: credentials come from the environment or a file
//! referenced by `storage.credentials_file` (see [`crate::credentials`]).

use std::fmt;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use jiff::civil::Weekday;
use jiff::{SignedDuration, Span, SpanRelativeTo};
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize, Serializer};

use crate::sources::SourceKind;
use crate::sources::files;

/// Default config path, overridable with `--config`.
pub const DEFAULT_PATH: &str = "/etc/noark/noark.toml";

/// Errors from loading or validating a configuration.
#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("cannot read config file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("cannot parse config: {0}")]
    Parse(String),
    #[error("invalid config:\n{}", format_problems(.0))]
    Invalid(Vec<String>),
}

fn format_problems(problems: &[String]) -> String {
    problems.iter().map(|p| format!("  - {p}")).collect::<Vec<_>>().join("\n")
}

const MISSING_ENCRYPTION: &str = "missing [encryption] section: noark encrypts every backup to age \
     post-quantum recipients (age1pq1…) and cannot run without one";

/// Top-level configuration file.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub noark: NoarkSection,
    pub storage: StorageSection,
    /// Required: every artifact is encrypted to post-quantum recipients.
    pub encryption: crate::encryption::Encryption,
    #[serde(default)]
    pub spool: SpoolSection,
    #[serde(default)]
    pub disk: DiskSection,
    #[serde(default)]
    pub tiers: TiersSection,
    #[serde(default, rename = "source")]
    pub sources: Vec<SourceConfig>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SpoolSection {
    pub max_bytes: Option<crate::bytesize::ByteSize>,
    #[serde(default = "default_control_reserve")]
    pub control_reserve_bytes: crate::bytesize::ByteSize,
    #[serde(default = "default_max_age", deserialize_with = "optional_age")]
    pub max_age: Option<DurationString>,
    #[serde(default = "default_max_attempts", deserialize_with = "optional_attempts")]
    pub max_attempts: Option<u32>,
    pub replay_timeout: Option<DurationString>,
    #[serde(default)]
    pub expiry_action: ExpiryAction,
}

#[derive(Debug, Clone, Default, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ExpiryAction {
    #[default]
    Quarantine,
}

impl Default for SpoolSection {
    fn default() -> Self {
        Self {
            max_bytes: None,
            control_reserve_bytes: default_control_reserve(),
            max_age: default_max_age(),
            max_attempts: default_max_attempts(),
            replay_timeout: None,
            expiry_action: ExpiryAction::Quarantine,
        }
    }
}
fn default_control_reserve() -> crate::bytesize::ByteSize {
    crate::bytesize::ByteSize(16 * 1024 * 1024)
}

#[derive(Debug, Clone, Deserialize)]
#[serde(default, deny_unknown_fields)]
pub struct DiskSection {
    pub min_free_bytes: crate::bytesize::ByteSize,
    pub initial_artifact_estimate: crate::bytesize::ByteSize,
    pub estimate_margin_percent: u32,
}
impl Default for DiskSection {
    fn default() -> Self {
        Self {
            min_free_bytes: crate::bytesize::ByteSize(1 << 30),
            initial_artifact_estimate: crate::bytesize::ByteSize(256 * 1024 * 1024),
            estimate_margin_percent: 25,
        }
    }
}
fn default_max_age() -> Option<DurationString> {
    Some(DurationString::parse("7d").expect("static duration"))
}
fn default_max_attempts() -> Option<u32> {
    Some(10)
}
fn optional_age<'de, D: Deserializer<'de>>(d: D) -> Result<Option<DurationString>, D::Error> {
    match BoolOr::<DurationString>::deserialize(d)? {
        BoolOr::Flag(false) => Ok(None),
        BoolOr::Value(value) => Ok(Some(value)),
        BoolOr::Flag(true) => Err(D::Error::custom("max_age requires a positive duration or false")),
    }
}
fn optional_attempts<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u32>, D::Error> {
    match BoolOr::<u32>::deserialize(d)? {
        BoolOr::Flag(false) => Ok(None),
        BoolOr::Value(value) if value > 0 => Ok(Some(value)),
        _ => Err(D::Error::custom("max_attempts requires a positive integer or false")),
    }
}

/// `[noark]` section.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct NoarkSection {
    /// Identifies this machine in object keys and the manifest. Defaults to the hostname.
    pub host: Option<String>,
    /// Cron expression this config is scheduled with (informational, for the observer).
    pub schedule: String,
    #[serde(default = "default_schedule_timezone")]
    pub schedule_timezone: String,
    /// Grace period the observer should allow after the scheduled time.
    #[serde(default = "default_grace")]
    pub grace: DurationString,
    #[serde(default = "default_state_dir")]
    pub state_dir: PathBuf,
    #[serde(default = "default_temp_dir")]
    pub temp_dir: PathBuf,
    #[serde(default = "default_zstd_level")]
    pub zstd_level: i32,
    /// Zero is synchronous; positive values are an explicit worker count.
    #[serde(default)]
    pub zstd_threads: u32,
    /// Upper bound for dumping + uploading one source.
    #[serde(default = "default_upload_timeout")]
    pub upload_timeout: DurationString,
    /// How often a run logs progress and refreshes its active record; `false` disables.
    #[serde(default = "default_progress_interval", deserialize_with = "optional_interval")]
    pub progress_interval: Option<DurationString>,
}

fn default_progress_interval() -> Option<DurationString> {
    Some(DurationString::parse("1m").expect("static default parses"))
}
fn optional_interval<'de, D: Deserializer<'de>>(d: D) -> Result<Option<DurationString>, D::Error> {
    match BoolOr::<DurationString>::deserialize(d)? {
        BoolOr::Flag(false) => Ok(None),
        BoolOr::Value(value) if value.to_std() >= std::time::Duration::from_secs(1) => Ok(Some(value)),
        _ => Err(D::Error::custom("progress_interval requires a duration of at least 1s or false")),
    }
}

fn default_grace() -> DurationString {
    DurationString::parse("6h").expect("static default parses")
}
fn default_schedule_timezone() -> String {
    "UTC".into()
}
fn default_state_dir() -> PathBuf {
    PathBuf::from("/var/lib/noark")
}
fn default_temp_dir() -> PathBuf {
    PathBuf::from("/var/tmp/noark")
}
fn default_zstd_level() -> i32 {
    3
}
fn default_upload_timeout() -> DurationString {
    DurationString::parse("30m").expect("static default parses")
}

/// `[storage]` section. Credentials are deliberately absent.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageSection {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    /// Optional `KEY=VALUE` file with mode 0600 holding the access keys.
    pub credentials_file: Option<PathBuf>,
    /// Use path-style addressing (`endpoint/bucket/key`). Needed for MinIO.
    #[serde(default)]
    pub path_style: bool,
    #[serde(default = "default_upload_concurrency")]
    pub upload_concurrency: usize,
    pub upload_bandwidth: Option<crate::bytesize::ByteRate>,
}

fn default_upload_concurrency() -> usize {
    4
}

/// `[tiers]` section.
#[derive(Debug, Clone, Deserialize, Serialize, PartialEq, Eq)]
#[serde(deny_unknown_fields)]
pub struct TiersSection {
    #[serde(default = "default_true")]
    pub daily: bool,
    #[serde(default)]
    pub weekly: WeeklyTier,
    #[serde(default)]
    pub monthly: MonthlyTier,
}

fn default_true() -> bool {
    true
}

impl Default for TiersSection {
    fn default() -> Self {
        TiersSection { daily: true, weekly: WeeklyTier::Off, monthly: MonthlyTier::Off }
    }
}

/// `weekly = "sun"` (the weekday a weekly period starts on) or `weekly = false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum WeeklyTier {
    #[default]
    Off,
    On(Weekday),
}

/// `monthly = 1` (the day of month a monthly period starts on) or `monthly = false`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum MonthlyTier {
    #[default]
    Off,
    On(u8),
}

#[derive(Deserialize)]
#[serde(untagged)]
enum BoolOr<T> {
    Flag(bool),
    Value(T),
}

impl<'de> Deserialize<'de> for WeeklyTier {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match BoolOr::<String>::deserialize(d)? {
            BoolOr::Flag(false) => Ok(WeeklyTier::Off),
            BoolOr::Flag(true) => {
                Err(D::Error::custom("weekly = true is ambiguous; use a weekday such as \"sun\" or false"))
            }
            BoolOr::Value(s) => parse_weekday(&s)
                .map(WeeklyTier::On)
                .ok_or_else(|| D::Error::custom(format!("weekly: unknown weekday `{s}` (use mon..sun)"))),
        }
    }
}

impl Serialize for WeeklyTier {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            WeeklyTier::Off => s.serialize_bool(false),
            WeeklyTier::On(wd) => s.serialize_str(weekday_name(*wd)),
        }
    }
}

impl<'de> Deserialize<'de> for MonthlyTier {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        match BoolOr::<i64>::deserialize(d)? {
            BoolOr::Flag(false) => Ok(MonthlyTier::Off),
            BoolOr::Flag(true) => {
                Err(D::Error::custom("monthly = true is ambiguous; use a day of month such as 1 or false"))
            }
            BoolOr::Value(day @ 1..=31) => Ok(MonthlyTier::On(day as u8)),
            BoolOr::Value(day) => {
                Err(D::Error::custom(format!("monthly: day of month {day} is not in 1..=31")))
            }
        }
    }
}

impl Serialize for MonthlyTier {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        match self {
            MonthlyTier::Off => s.serialize_bool(false),
            MonthlyTier::On(day) => s.serialize_u8(*day),
        }
    }
}

/// Parse `mon`/`monday` (any case) into a weekday.
pub fn parse_weekday(s: &str) -> Option<Weekday> {
    Some(match s.to_ascii_lowercase().as_str() {
        "mon" | "monday" => Weekday::Monday,
        "tue" | "tuesday" => Weekday::Tuesday,
        "wed" | "wednesday" => Weekday::Wednesday,
        "thu" | "thursday" => Weekday::Thursday,
        "fri" | "friday" => Weekday::Friday,
        "sat" | "saturday" => Weekday::Saturday,
        "sun" | "sunday" => Weekday::Sunday,
        _ => return None,
    })
}

/// Three-letter lowercase weekday name, the form used in config and manifest.
pub fn weekday_name(wd: Weekday) -> &'static str {
    match wd {
        Weekday::Monday => "mon",
        Weekday::Tuesday => "tue",
        Weekday::Wednesday => "wed",
        Weekday::Thursday => "thu",
        Weekday::Friday => "fri",
        Weekday::Saturday => "sat",
        Weekday::Sunday => "sun",
    }
}

/// A duration written the human way (`6h`, `30m`, `1h 30m`, `2d`, `PT6H`).
///
/// Keeps the original text so the manifest echoes exactly what the operator wrote.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DurationString {
    raw: String,
    value: SignedDuration,
}

impl DurationString {
    /// Parse a positive duration. Days are treated as 24 hours.
    pub fn parse(raw: &str) -> Result<Self, String> {
        let value = match raw.parse::<SignedDuration>() {
            Ok(d) => d,
            Err(_) => raw
                .parse::<Span>()
                .and_then(|s| s.to_duration(SpanRelativeTo::days_are_24_hours()))
                .map_err(|e| format!("invalid duration `{raw}`: {e}"))?,
        };
        if value.is_zero() || value.is_negative() {
            return Err(format!("invalid duration `{raw}`: must be positive"));
        }
        Ok(DurationString { raw: raw.to_string(), value })
    }

    /// The text as written in the config.
    pub fn as_str(&self) -> &str {
        &self.raw
    }

    /// The parsed value.
    pub fn duration(&self) -> SignedDuration {
        self.value
    }

    /// As a `std::time::Duration` for `tokio::time::timeout` and friends.
    pub fn to_std(&self) -> std::time::Duration {
        self.value.unsigned_abs()
    }
}

impl FromStr for DurationString {
    type Err = String;
    fn from_str(s: &str) -> Result<Self, String> {
        DurationString::parse(s)
    }
}

impl fmt::Display for DurationString {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(&self.raw)
    }
}

impl<'de> Deserialize<'de> for DurationString {
    fn deserialize<D: Deserializer<'de>>(d: D) -> Result<Self, D::Error> {
        let raw = String::deserialize(d)?;
        DurationString::parse(&raw).map_err(D::Error::custom)
    }
}

impl Serialize for DurationString {
    fn serialize<S: Serializer>(&self, s: S) -> Result<S::Ok, S::Error> {
        s.serialize_str(&self.raw)
    }
}

/// One `[[source]]` entry, discriminated by `type`.
#[derive(Debug, Clone, Deserialize)]
#[serde(tag = "type", rename_all = "lowercase")]
pub enum SourceConfig {
    Postgres(PostgresConfig),
    Sqlite(SqliteConfig),
    Duckdb(DuckdbConfig),
    Files(FilesConfig),
}

impl SourceConfig {
    /// The operator-chosen name, used in object keys.
    pub fn name(&self) -> &str {
        match self {
            SourceConfig::Postgres(c) => &c.name,
            SourceConfig::Sqlite(c) => &c.name,
            SourceConfig::Duckdb(c) => &c.name,
            SourceConfig::Files(c) => &c.name,
        }
    }

    /// The source type.
    pub fn kind(&self) -> SourceKind {
        match self {
            SourceConfig::Postgres(_) => SourceKind::Postgres,
            SourceConfig::Sqlite(_) => SourceKind::Sqlite,
            SourceConfig::Duckdb(_) => SourceKind::Duckdb,
            SourceConfig::Files(_) => SourceKind::Files,
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct PostgresConfig {
    pub name: String,
    /// libpq DSN or URL **without a password**; use `~/.pgpass` or `PGPASSWORD`.
    pub dsn: String,
    #[serde(default = "default_pg_dump")]
    pub pg_dump: String,
    #[serde(default)]
    pub extra_args: Vec<String>,
}

fn default_pg_dump() -> String {
    "pg_dump".to_string()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct SqliteConfig {
    pub name: String,
    pub path: PathBuf,
    /// Run `PRAGMA quick_check` during `noark check`. Can be slow on large databases.
    #[serde(default = "default_true")]
    pub quick_check: bool,
}

#[derive(Debug, Clone, Copy, Deserialize, PartialEq, Eq, Default)]
#[serde(rename_all = "lowercase")]
pub enum DuckdbMode {
    /// `ATTACH` read-only and `COPY FROM DATABASE` into a fresh file (default).
    #[default]
    Copy,
    /// Tar the `.duckdb` (+ `.wal`) files. Only safe when nothing is writing.
    Filecopy,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct DuckdbConfig {
    pub name: String,
    pub path: PathBuf,
    #[serde(default = "default_duckdb")]
    pub duckdb: String,
    #[serde(default)]
    pub mode: DuckdbMode,
    /// Shell command run before the dump (e.g. pause the app). Runs via `sh -c`.
    pub pre_command: Option<String>,
    /// Shell command run after the dump, even if it failed.
    pub post_command: Option<String>,
}

fn default_duckdb() -> String {
    "duckdb".to_string()
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct FilesConfig {
    pub name: String,
    /// Paths or globs to include.
    pub paths: Vec<String>,
    /// Globs to exclude, matched against the full path.
    #[serde(default)]
    pub exclude: Vec<String>,
}

impl Config {
    /// Read, parse and validate a config file. Fills in the host from the hostname.
    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        Self::load_mode(path, true)
    }

    /// Local inspection and queue maintenance never probe live source data.
    pub fn load_for_inspection(path: &Path) -> Result<Config, ConfigError> {
        Self::load_mode(path, false)
    }

    fn load_mode(path: &Path, live_sources: bool) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|source| ConfigError::Read { path: path.to_path_buf(), source })?;
        Self::parse_mode(&text, live_sources)
    }

    /// Parse and validate config text. Fills in the host from the hostname.
    pub fn from_toml(text: &str) -> Result<Config, ConfigError> {
        Self::parse_mode(text, true)
    }

    fn parse_mode(text: &str, live_sources: bool) -> Result<Config, ConfigError> {
        // TOML diagnostics include source excerpts and even rejected values in
        // their message/Debug representation. Do not retain either: a private
        // identity may have been pasted into the recipients field by mistake.
        let mut config: Config = toml::from_str(text).map_err(|e: toml::de::Error| {
            // A schema field name, never input: safe to name.
            if e.message() == "missing field `encryption`" {
                return ConfigError::Parse(MISSING_ENCRYPTION.into());
            }
            ConfigError::Parse(format!(
                "invalid TOML, unknown field or invalid field value at byte {}; input omitted",
                e.span().map_or(0, |span| span.start)
            ))
        })?;
        config.resolve_host(system_hostname);
        config.validate_mode(live_sources)?;
        Ok(config)
    }

    /// Fill in `noark.host` from `hostname()` when the config leaves it unset.
    pub fn resolve_host(&mut self, hostname: impl FnOnce() -> String) {
        if self.noark.host.as_deref().is_none_or(str::is_empty) {
            self.noark.host = Some(hostname());
        }
    }

    /// The host identifier used in keys and the manifest.
    pub fn host(&self) -> &str {
        self.noark.host.as_deref().unwrap_or("localhost")
    }

    /// Apply every validation rule and report all problems at once.
    pub fn validate(&self) -> Result<(), ConfigError> {
        self.validate_mode(true)
    }

    fn validate_mode(&self, live_sources: bool) -> Result<(), ConfigError> {
        let mut problems = Vec::new();
        if self.disk.estimate_margin_percent > 10000 {
            problems.push("disk.estimate_margin_percent: must be in 0..=10000".into());
        }
        if self.spool.max_bytes.is_some_and(|cap| self.spool.control_reserve_bytes.0 >= cap.0) {
            problems.push("spool.control_reserve_bytes: must be smaller than max_bytes".into());
        }

        if let Err(e) = validate_schedule(&self.noark.schedule) {
            problems.push(format!("noark.schedule: {e}"));
        }
        if jiff::tz::TimeZone::get(&self.noark.schedule_timezone).is_err() {
            problems.push("noark.schedule_timezone: unknown IANA timezone".into());
        }
        if !(1..=22).contains(&self.noark.zstd_level) {
            problems.push(format!("noark.zstd_level: {} is not in 1..=22", self.noark.zstd_level));
        }
        if self.noark.zstd_threads > 32 {
            problems.push("noark.zstd_threads: must be in 0..=32".into());
        }
        if !(1..=16).contains(&self.storage.upload_concurrency) {
            problems.push("storage.upload_concurrency: must be in 1..=16".into());
        }
        if !url::Url::parse(&self.storage.endpoint).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        }) {
            problems.push(
                "storage.endpoint: require an http:// or https:// URL without credentials, query or fragment"
                    .to_string(),
            );
        }
        let host = self.host();
        if host.is_empty()
            || host.len() > 253
            || !host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
            || matches!(host, "." | "..")
        {
            problems
                .push("noark.host: require a nonempty safe hostname component of at most 253 bytes".into());
        }
        if self.storage.bucket.is_empty() {
            problems.push("storage.bucket: must not be empty".to_string());
        }
        if self.storage.region.is_empty() {
            problems.push("storage.region: must not be empty".to_string());
        }
        if !self.tiers.daily && self.tiers.weekly == WeeklyTier::Off && self.tiers.monthly == MonthlyTier::Off
        {
            problems.push("tiers: at least one tier must be enabled".to_string());
        }
        if self.sources.is_empty() {
            problems.push("at least one [[source]] is required".to_string());
        }

        let mut seen = std::collections::BTreeSet::new();
        for source in &self.sources {
            let mut name = source.name();
            if !valid_name(name) {
                problems
                    .push("source name must match ^[a-z0-9][a-z0-9-]{0,63}$; rejected value omitted".into());
                name = "<invalid>";
            }
            if !seen.insert(name.to_string()) {
                problems.push(format!("source `{name}`: duplicate name"));
            }
            match source {
                SourceConfig::Postgres(c) => {
                    if c.dsn.trim().is_empty() {
                        problems.push(format!("source `{name}`: dsn must not be empty"));
                    } else if dsn_has_password(&c.dsn) {
                        problems.push(format!(
                            "source `{name}`: dsn must not contain a password; use ~/.pgpass or PGPASSWORD"
                        ));
                    }
                }
                SourceConfig::Sqlite(c) if live_sources => check_file_exists(&mut problems, name, &c.path),
                SourceConfig::Duckdb(c) if live_sources => check_file_exists(&mut problems, name, &c.path),
                SourceConfig::Sqlite(_) | SourceConfig::Duckdb(_) => {}
                SourceConfig::Files(c) => {
                    if c.paths.is_empty() {
                        problems.push(format!("source `{name}`: paths must not be empty"));
                    } else if live_sources {
                        match files::expand(&c.paths, &c.exclude) {
                            Ok(entries) if entries.iter().any(|e| e.is_file) => {}
                            Ok(_) => {
                                problems.push(format!("source `{name}`: no files match the configured paths"))
                            }
                            Err(e) => problems.push(format!("source `{name}`: {e}")),
                        }
                    }
                }
            }
        }

        if problems.is_empty() { Ok(()) } else { Err(ConfigError::Invalid(problems)) }
    }
}

fn check_file_exists(problems: &mut Vec<String>, name: &str, path: &Path) {
    if !path.is_file() {
        problems.push(format!("source `{name}`: {} is not an existing file", path.display()));
    }
}

fn system_hostname() -> String {
    let host = hostname::get().map(|h| h.to_string_lossy().into_owned()).unwrap_or_default();
    if host.is_empty() { "localhost".to_string() } else { host }
}

/// Validate a classic five-field crontab expression.
pub fn validate_schedule(schedule: &str) -> Result<(), String> {
    use croner::parser::{CronParser, Seconds};
    CronParser::builder()
        .seconds(Seconds::Disallowed)
        .build()
        .parse(schedule)
        .map(|_| ())
        .map_err(|_| "invalid five-field cron expression; input omitted".into())
}

/// Source names: `^[a-z0-9][a-z0-9-]{0,63}$`.
pub fn valid_name(name: &str) -> bool {
    let mut chars = name.chars();
    let first_ok = chars.next().is_some_and(|c| c.is_ascii_lowercase() || c.is_ascii_digit());
    first_ok && name.len() <= 64 && chars.all(|c| c.is_ascii_lowercase() || c.is_ascii_digit() || c == '-')
}

/// Detect a password in either URL (`postgresql://u:p@h/db`) or keyword
/// (`host=h password=p`) DSN form.
pub fn dsn_has_password(dsn: &str) -> bool {
    if let Some(rest) = dsn.split_once("://").map(|(_, rest)| rest) {
        let authority = rest.split(['/', '?']).next().unwrap_or("");
        return authority.rsplit_once('@').is_some_and(|(userinfo, _)| userinfo.contains(':'));
    }
    dsn.split_whitespace().any(|kv| kv.to_ascii_lowercase().starts_with("password="))
}

#[cfg(test)]
mod tests;
