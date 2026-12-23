//! The manifest: what noark backs up, how often, and what it last wrote.
//! Uploaded to `manifest/{host}/manifest.json` after every run so a future
//! observer knows what to expect. Schema documented in `docs/manifest.md`.

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::config::{Config, MonthlyTier, TiersSection, WeeklyTier};
use crate::sources::SourceKind;
use crate::state::{LastRun, State};
use crate::tier::{Tier, key_prefix};

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Manifest {
    pub noark_version: String,
    pub host: String,
    pub schedule: String,
    pub schedule_timezone: String,
    pub grace: String,
    pub generated_at: Timestamp,
    pub tiers: TiersSection,
    pub sources: Vec<ManifestSource>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ManifestSource {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: SourceKind,
    /// Prefix under which the newest backup of this source is found.
    pub key_prefix: String,
    pub last_run: Option<LastRun>,
}

/// The tier whose prefix the observer should watch: daily when enabled,
/// otherwise the first enabled tier.
pub fn primary_tier(tiers: &TiersSection) -> Tier {
    if tiers.daily {
        Tier::Daily
    } else if tiers.weekly != WeeklyTier::Off {
        Tier::Weekly
    } else {
        debug_assert!(tiers.monthly != MonthlyTier::Off, "config validation guarantees a tier");
        Tier::Monthly
    }
}

/// Build the manifest from config and state.
pub fn build(config: &Config, state: &State, now: Timestamp) -> Manifest {
    let host = config.host();
    let tier = primary_tier(&config.tiers);
    Manifest {
        noark_version: crate::VERSION.to_string(),
        host: host.to_string(),
        schedule: config.noark.schedule.clone(),
        schedule_timezone: config.noark.schedule_timezone.clone(),
        grace: config.noark.grace.as_str().to_string(),
        generated_at: now,
        tiers: config.tiers.clone(),
        sources: config
            .sources
            .iter()
            .map(|s| ManifestSource {
                name: s.name().to_string(),
                kind: s.kind(),
                key_prefix: key_prefix(tier, host, s.name()),
                last_run: state.source(s.name()).last,
            })
            .collect(),
    }
}

impl Manifest {
    /// Pretty JSON with a trailing newline.
    pub fn to_json(&self) -> String {
        let mut json = serde_json::to_string_pretty(self).expect("manifest is serialisable");
        json.push('\n');
        json
    }
}

#[cfg(test)]
mod tests;
