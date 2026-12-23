//! The noark bucket layout, parsed strictly. Remote keys are untrusted input:
//! anything that does not match the documented layout is rejected rather than
//! guessed at, and a key never becomes a local path.
//!
//! ```text
//! {tier}/{host}/{source}/{run_id}.{extension}
//! runs/{host}/{run_id}.json
//! manifest/{host}/manifest.json
//! ```
//!
//! A run ID is `YYYY-MM-DDTHHMMSSZ`, optionally followed by `-` and 32 lowercase
//! hex characters (writers before the random suffix used the bare timestamp).

use std::fmt;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Daily,
    Weekly,
    Monthly,
}

impl Tier {
    pub const ALL: [Tier; 3] = [Tier::Daily, Tier::Weekly, Tier::Monthly];

    pub fn as_str(self) -> &'static str {
        match self {
            Tier::Daily => "daily",
            Tier::Weekly => "weekly",
            Tier::Monthly => "monthly",
        }
    }

    pub fn parse(text: &str) -> Option<Tier> {
        Tier::ALL.into_iter().find(|tier| tier.as_str() == text)
    }
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

/// The writer's host rule: 1–253 ASCII letters, digits, `.`, `-`, `_`, not `.`/`..`.
pub fn valid_host(host: &str) -> bool {
    (1..=253).contains(&host.len())
        && host.bytes().all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'-' | b'_'))
        && !matches!(host, "." | "..")
}

/// The writer's source rule: `^[a-z0-9][a-z0-9-]{0,63}$`.
pub fn valid_source(name: &str) -> bool {
    let mut bytes = name.bytes();
    bytes.next().is_some_and(|b| b.is_ascii_lowercase() || b.is_ascii_digit())
        && name.len() <= 64
        && bytes.all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'-')
}

/// The capture-order timestamp at the start of a run ID, if it is one.
pub fn run_id_time(run_id: &str) -> Option<Timestamp> {
    let (stamp, suffix) = match run_id.split_at_checked(18)? {
        (stamp, "") => (stamp, None),
        (stamp, rest) => (stamp, Some(rest.strip_prefix('-')?)),
    };
    if suffix
        .is_some_and(|hex| hex.len() != 32 || !hex.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f')))
    {
        return None;
    }
    let time = jiff::civil::DateTime::strptime("%Y-%m-%dT%H%M%SZ", stamp).ok()?;
    time.to_zoned(jiff::tz::TimeZone::UTC).ok().map(|zoned| zoned.timestamp())
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackupKey {
    pub tier: Tier,
    pub host: String,
    pub source: String,
    pub run_id: String,
    pub extension: String,
}

impl BackupKey {
    pub fn parse(key: &str) -> Option<BackupKey> {
        let mut parts = key.split('/');
        let (tier, host, source, file) = (parts.next()?, parts.next()?, parts.next()?, parts.next()?);
        if parts.next().is_some() || !valid_host(host) || !valid_source(source) {
            return None;
        }
        let (run_id, extension) = file.split_once('.')?;
        let extension_ok = (1..=32).contains(&extension.len())
            && extension.bytes().all(|b| b.is_ascii_lowercase() || b.is_ascii_digit() || b == b'.')
            && !extension.split('.').any(str::is_empty);
        run_id_time(run_id)?;
        let tier = Tier::parse(tier)?;
        extension_ok.then(|| BackupKey {
            tier,
            host: host.into(),
            source: source.into(),
            run_id: run_id.into(),
            extension: extension.into(),
        })
    }

    pub fn artifact_id(&self) -> String {
        format!("{}/{}", self.run_id, self.source)
    }

    /// Whether the archive is an age envelope, judged by its suffix only.
    pub fn encrypted(&self) -> bool {
        self.extension.ends_with(".age")
    }
}

/// `{tier}/{host}/{source}/`: the only place a source's artifacts may live.
pub fn backup_prefix(tier: Tier, host: &str, source: &str) -> String {
    format!("{tier}/{host}/{source}/")
}

pub fn report_prefix(host: &str) -> String {
    format!("runs/{host}/")
}

pub fn manifest_key(host: &str) -> String {
    format!("manifest/{host}/manifest.json")
}

/// The run ID of a report key under `runs/{host}/`.
pub fn report_run_id(key: &str, host: &str) -> Option<String> {
    let run_id = key.strip_prefix(&report_prefix(host))?.strip_suffix(".json")?;
    run_id_time(run_id).map(|_| run_id.to_string())
}

#[cfg(test)]
mod tests;
