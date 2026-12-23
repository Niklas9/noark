//! The operator-owned, trusted inventory and its validation.
//!
//! Remote reports and manifests may describe what their producer observed, but
//! they never change what is expected here: hosts, sources, schedule, tiers,
//! endpoint, allowed prefixes, restore tools or assertions. Credentials and
//! private identities are never part of this file.

use std::path::{Path, PathBuf};

use jiff::civil::Weekday;
use serde::de::Error as _;
use serde::{Deserialize, Deserializer, Serialize};

use crate::units::{ByteSize, Duration};

pub const DEFAULT_PATH: &str = "/etc/noark-recovery/config.toml";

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
    #[error("invalid config:\n{}", .0.iter().map(|p| format!("  - {p}")).collect::<Vec<_>>().join("\n"))]
    Invalid(Vec<String>),
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Config {
    pub companion: Companion,
    pub storage: Storage,
    #[serde(default)]
    pub verification: Verification,
    #[serde(rename = "host")]
    pub hosts: Vec<Host>,
    #[serde(default, rename = "restore_profile")]
    pub restore_profiles: Vec<RestoreProfile>,
    #[serde(default, rename = "assertion_set")]
    pub assertion_sets: Vec<AssertionSet>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Companion {
    /// SQLite catalogue and evidence ledger. Created if missing.
    pub ledger: PathBuf,
    /// Private scratch space for downloads, decoded archives and drills.
    pub scratch_dir: PathBuf,
    /// Private age identity files used for decoding; never the writer host's.
    #[serde(default)]
    pub identity_files: Vec<PathBuf>,
    /// Catalogue older than this makes health unknown.
    #[serde(default = "default_catalogue_age")]
    pub max_catalogue_age: Duration,
}

fn default_catalogue_age() -> Duration {
    Duration::parse("2h").expect("static default")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Storage {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
    #[serde(default)]
    pub path_style: bool,
    /// `KEY=VALUE` file, mode 0600, holding the read-only key.
    pub credentials_file: Option<PathBuf>,
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields, default)]
pub struct Verification {
    /// Stored bytes one `verify` invocation may download.
    pub max_bytes: ByteSize,
    /// Wall-clock budget for one `verify` invocation.
    pub max_duration: Duration,
    /// Decrypt and fully decode verified downloads when possible.
    pub decode: bool,
    /// Largest decoded payload accepted for one artifact.
    pub max_decoded_bytes: ByteSize,
}

impl Default for Verification {
    fn default() -> Self {
        Self {
            max_bytes: ByteSize(10 << 30),
            max_duration: Duration::parse("1h").expect("static default"),
            decode: true,
            max_decoded_bytes: ByteSize(1 << 40),
        }
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Host {
    pub name: String,
    /// Five-field cron expression the writer is scheduled with.
    pub schedule: String,
    #[serde(default = "default_timezone")]
    pub schedule_timezone: String,
    pub grace: Duration,
    /// No backup is expected before this instant (a new deployment).
    pub expected_since: Option<jiff::Timestamp>,
    #[serde(default = "default_true")]
    pub daily: bool,
    #[serde(default, deserialize_with = "weekly")]
    pub weekly: Option<Weekday>,
    #[serde(default, deserialize_with = "monthly")]
    pub monthly: Option<u8>,
    #[serde(rename = "source")]
    pub sources: Vec<Source>,
}

fn default_timezone() -> String {
    "UTC".into()
}
fn default_true() -> bool {
    true
}

#[derive(Deserialize)]
#[serde(untagged)]
enum BoolOr<T> {
    Flag(bool),
    Value(T),
}

fn weekly<'de, D: Deserializer<'de>>(d: D) -> Result<Option<Weekday>, D::Error> {
    match BoolOr::<String>::deserialize(d)? {
        BoolOr::Flag(false) => Ok(None),
        BoolOr::Flag(true) => Err(D::Error::custom("weekly = true is ambiguous; use a weekday or false")),
        BoolOr::Value(day) => {
            parse_weekday(&day).map(Some).ok_or_else(|| D::Error::custom("unknown weekday"))
        }
    }
}

fn monthly<'de, D: Deserializer<'de>>(d: D) -> Result<Option<u8>, D::Error> {
    match BoolOr::<i64>::deserialize(d)? {
        BoolOr::Flag(false) => Ok(None),
        BoolOr::Value(day @ 1..=31) => Ok(Some(day as u8)),
        _ => Err(D::Error::custom("monthly requires a day of month 1..=31 or false")),
    }
}

pub fn parse_weekday(text: &str) -> Option<Weekday> {
    Some(match text.to_ascii_lowercase().as_str() {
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

impl Host {
    pub fn tiers(&self) -> Vec<crate::keys::Tier> {
        use crate::keys::Tier;
        [
            (self.daily, Tier::Daily),
            (self.weekly.is_some(), Tier::Weekly),
            (self.monthly.is_some(), Tier::Monthly),
        ]
        .into_iter()
        .filter_map(|(on, tier)| on.then_some(tier))
        .collect()
    }

    pub fn source(&self, name: &str) -> Option<&Source> {
        self.sources.iter().find(|source| source.name == name)
    }
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Source {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: SourceKind,
    pub max_backup_age: Option<Duration>,
    pub max_verification_age: Option<Duration>,
    pub max_restore_age: Option<Duration>,
    pub restore_profile: Option<String>,
    pub assertions: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Postgres,
    Sqlite,
    Duckdb,
    Files,
}

impl SourceKind {
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Postgres => "postgres",
            SourceKind::Sqlite => "sqlite",
            SourceKind::Duckdb => "duckdb",
            SourceKind::Files => "files",
        }
    }
}

/// A disposable PostgreSQL cluster built from trusted server binaries.
#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct RestoreProfile {
    pub name: String,
    /// Directory holding `initdb`, `postgres`, `pg_isready`, `createdb`, `pg_restore` and `psql`.
    pub bindir: PathBuf,
    #[serde(default = "default_drill_timeout")]
    pub timeout: Duration,
}

fn default_drill_timeout() -> Duration {
    Duration::parse("2h").expect("static default")
}

#[derive(Debug, Clone, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct AssertionSet {
    pub name: String,
    #[serde(rename = "check")]
    pub checks: Vec<Assertion>,
}

/// One trusted query; its single-value output must equal `expect`.
#[derive(Debug, Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct Assertion {
    pub name: String,
    pub sql: String,
    pub expect: String,
}

impl Config {
    pub fn load(path: &Path) -> Result<Config, ConfigError> {
        let text = std::fs::read_to_string(path)
            .map_err(|source| ConfigError::Read { path: path.into(), source })?;
        Self::from_toml(&text)
    }

    pub fn from_toml(text: &str) -> Result<Config, ConfigError> {
        // Never retain parser excerpts: a private identity may have been pasted by mistake.
        let config: Config = toml::from_str(text).map_err(|e: toml::de::Error| {
            ConfigError::Parse(format!(
                "invalid TOML, unknown field or invalid value at byte {}; input omitted",
                e.span().map_or(0, |span| span.start)
            ))
        })?;
        config.validate()?;
        Ok(config)
    }

    pub fn host(&self, name: &str) -> Option<&Host> {
        self.hosts.iter().find(|host| host.name == name)
    }

    pub fn restore_profile(&self, name: &str) -> Option<&RestoreProfile> {
        self.restore_profiles.iter().find(|profile| profile.name == name)
    }

    pub fn assertion_set(&self, name: &str) -> Option<&AssertionSet> {
        self.assertion_sets.iter().find(|set| set.name == name)
    }

    fn validate(&self) -> Result<(), ConfigError> {
        let mut problems = Vec::new();
        if !url::Url::parse(&self.storage.endpoint).is_ok_and(|url| {
            matches!(url.scheme(), "http" | "https")
                && url.host_str().is_some()
                && url.username().is_empty()
                && url.password().is_none()
                && url.query().is_none()
                && url.fragment().is_none()
        }) {
            problems.push(
                "storage.endpoint: require an http(s) URL without credentials, query or fragment".into(),
            );
        }
        if self.storage.bucket.is_empty() || self.storage.region.is_empty() {
            problems.push("storage: bucket and region must not be empty".into());
        }
        if self.hosts.is_empty() {
            problems.push("at least one [[host]] is required".into());
        }
        let mut hosts = std::collections::BTreeSet::new();
        for host in &self.hosts {
            let name = if crate::keys::valid_host(&host.name) { host.name.as_str() } else { "<invalid>" };
            if name == "<invalid>" {
                problems.push("host name must be a safe hostname component; rejected value omitted".into());
            }
            if !hosts.insert(name) {
                problems.push(format!("host `{name}`: duplicate"));
            }
            if crate::schedule::parse_cron(&host.schedule).is_none() {
                problems.push(format!("host `{name}`: invalid five-field cron schedule"));
            }
            if jiff::tz::TimeZone::get(&host.schedule_timezone).is_err() {
                problems.push(format!("host `{name}`: unknown IANA schedule_timezone"));
            }
            if host.tiers().is_empty() {
                problems.push(format!("host `{name}`: at least one tier must be expected"));
            }
            if host.sources.is_empty() {
                problems.push(format!("host `{name}`: at least one [[host.source]] is required"));
            }
            let mut sources = std::collections::BTreeSet::new();
            for source in &host.sources {
                let id =
                    if crate::keys::valid_source(&source.name) { source.name.as_str() } else { "<invalid>" };
                if id == "<invalid>" {
                    problems
                        .push(format!("host `{name}`: source name must match ^[a-z0-9][a-z0-9-]{{0,63}}$"));
                }
                if !sources.insert(id) {
                    problems.push(format!("source `{name}/{id}`: duplicate"));
                }
                if let Some(profile) = &source.restore_profile {
                    if self.restore_profile(profile).is_none() {
                        problems.push(format!("source `{name}/{id}`: unknown restore_profile"));
                    }
                    if source.kind != SourceKind::Postgres {
                        problems.push(format!("source `{name}/{id}`: restore drills support postgres only"));
                    }
                }
                if source.assertions.as_ref().is_some_and(|set| self.assertion_set(set).is_none()) {
                    problems.push(format!("source `{name}/{id}`: unknown assertions set"));
                }
                if source.restore_profile.is_none()
                    && (source.assertions.is_some() || source.max_restore_age.is_some())
                {
                    problems.push(format!(
                        "source `{name}/{id}`: assertions and max_restore_age need a restore_profile"
                    ));
                }
            }
        }
        let mut profiles = std::collections::BTreeSet::new();
        for profile in &self.restore_profiles {
            if !profiles.insert(&profile.name) {
                problems.push(format!("restore_profile `{}`: duplicate", profile.name));
            }
        }
        let mut sets = std::collections::BTreeSet::new();
        for set in &self.assertion_sets {
            if !sets.insert(&set.name) {
                problems.push(format!("assertion_set `{}`: duplicate", set.name));
            }
            if set.checks.is_empty()
                || set.checks.iter().any(|c| c.name.is_empty() || c.sql.trim().is_empty())
            {
                problems.push(format!("assertion_set `{}`: every check needs a name and SQL", set.name));
            }
        }
        if problems.is_empty() { Ok(()) } else { Err(ConfigError::Invalid(problems)) }
    }
}

#[cfg(test)]
mod tests;
