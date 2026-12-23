//! Local state file: when each source was last uploaded to each tier.
//!
//! Lives at `state_dir/state.json` and is written atomically (temp + rename).

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::tier::Tier;

/// File name inside `state_dir`.
pub const FILE_NAME: &str = "state.json";
pub const SCHEMA_VERSION: u32 = 2;

fn schema_version() -> u32 {
    SCHEMA_VERSION
}

#[derive(Debug, thiserror::Error)]
pub enum StateError {
    #[error("cannot read state file {path}: {source}")]
    Read {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
    #[error("state file {path} is corrupt; input details omitted")]
    Corrupt {
        path: PathBuf,
        #[source]
        source: serde_json::Error,
    },
    #[error("unsupported state schema; use a compatible writer")]
    Unsupported,
    #[error("cannot write state file {path}: {source}")]
    Write {
        path: PathBuf,
        #[source]
        source: std::io::Error,
    },
}

/// Details of the most recent successful upload of a source.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct LastRun {
    pub at: Timestamp,
    /// The `daily/` key (or the first due tier's key when daily is disabled).
    pub key: String,
    /// Final object size, including encryption.
    pub bytes: u64,
    pub sha256: String,
    /// Absent for historical records whose full artifact facts are unknown.
    #[serde(default)]
    pub artifact: Option<crate::artifact::ArtifactDescriptor>,
}

/// Per-source state.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceState {
    pub daily: Option<Timestamp>,
    pub weekly: Option<Timestamp>,
    pub monthly: Option<Timestamp>,
    pub last: Option<LastRun>,
    #[serde(default)]
    pub uploads: BTreeMap<String, TierUpload>,
    #[serde(default)]
    pub last_attempt: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TierUpload {
    pub captured_at: Timestamp,
    pub uploaded_at: Option<Timestamp>,
    pub key: Option<String>,
    pub artifact: Option<crate::artifact::ArtifactDescriptor>,
}

impl SourceState {
    /// The last upload timestamp for a tier.
    pub fn tier(&self, tier: Tier) -> Option<Timestamp> {
        match tier {
            Tier::Daily => self.daily,
            Tier::Weekly => self.weekly,
            Tier::Monthly => self.monthly,
        }
    }
}

/// The whole state file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct State {
    #[serde(default = "schema_version")]
    pub schema_version: u32,
    #[serde(default)]
    pub sources: BTreeMap<String, SourceState>,
}

impl Default for State {
    fn default() -> Self {
        Self { schema_version: SCHEMA_VERSION, sources: BTreeMap::new() }
    }
}

impl State {
    /// Path of the state file inside `state_dir`.
    pub fn path_in(state_dir: &Path) -> PathBuf {
        state_dir.join(FILE_NAME)
    }

    /// Load the state file; a missing file is an empty state.
    pub fn load(path: &Path) -> Result<State, StateError> {
        Ok(Self::inspect(path)?.0)
    }

    /// Read without migrating, returning the on-disk schema (1 for unversioned legacy state).
    pub fn inspect(path: &Path) -> Result<(State, Option<u32>), StateError> {
        let text = match crate::durable::read(path) {
            Ok(text) => text,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Ok((State::default(), None)),
            Err(source) => return Err(StateError::Read { path: path.to_path_buf(), source }),
        };
        let json: serde_json::Value = serde_json::from_slice(&text)
            .map_err(|source| StateError::Corrupt { path: path.to_path_buf(), source })?;
        let disk_version = if json.get("schema_version").is_none() { 1 } else { SCHEMA_VERSION };
        let mut state: State = serde_json::from_value(json)
            .map_err(|source| StateError::Corrupt { path: path.to_path_buf(), source })?;
        if state.schema_version != SCHEMA_VERSION {
            return Err(StateError::Unsupported);
        }
        for source in state.sources.values_mut() {
            for tier in Tier::ALL {
                if let Some(captured_at) = source.tier(tier) {
                    source.uploads.entry(tier.prefix().into()).or_insert(TierUpload {
                        captured_at,
                        uploaded_at: None,
                        key: None,
                        artifact: None,
                    });
                }
            }
        }
        Ok((state, Some(disk_version)))
    }

    /// Save under the writer lock. Preserve one bounded pre-v2 migration copy.
    pub fn save(&self, path: &Path) -> Result<(), StateError> {
        let write_err = |source| StateError::Write { path: path.to_path_buf(), source };
        match crate::durable::read(path) {
            Ok(bytes) => {
                let old: serde_json::Value = serde_json::from_slice(&bytes)
                    .map_err(|source| StateError::Corrupt { path: path.to_path_buf(), source })?;
                if old.get("schema_version").is_none() {
                    crate::durable::preserve(&path.with_extension("json.pre-v2"), &bytes)
                        .map_err(write_err)?;
                } else if old["schema_version"] != SCHEMA_VERSION {
                    return Err(StateError::Unsupported);
                }
            }
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(write_err(e)),
        }
        let json = serde_json::to_string_pretty(self).expect("state is always serialisable");
        crate::durable::replace(path, json.as_bytes()).map_err(write_err)
    }

    /// State for a source, empty if never seen.
    pub fn source(&self, name: &str) -> SourceState {
        self.sources.get(name).cloned().unwrap_or_default()
    }

    /// Record a successful upload of `tiers` at `now`.
    pub fn record(&mut self, name: &str, tiers: &[Tier], now: Timestamp, last: LastRun) {
        for tier in tiers {
            self.record_upload(name, *tier, &last, now);
        }
    }

    /// A remote acknowledgement records original capture time, never replay time.
    /// A delayed older artifact must not erase a newer successful destination.
    pub fn record_upload(&mut self, name: &str, tier: Tier, last: &LastRun, uploaded_at: Timestamp) {
        let entry = self.sources.entry(name.to_string()).or_default();
        if entry.tier(tier).is_none_or(|previous| last.at >= previous) {
            match tier {
                Tier::Daily => entry.daily = Some(last.at),
                Tier::Weekly => entry.weekly = Some(last.at),
                Tier::Monthly => entry.monthly = Some(last.at),
            }
            entry.uploads.insert(
                tier.prefix().into(),
                TierUpload {
                    captured_at: last.at,
                    uploaded_at: Some(uploaded_at),
                    key: last.key.starts_with(&format!("{tier}/")).then(|| last.key.clone()),
                    artifact: last.artifact.clone(),
                },
            );
        }
        if entry.last.as_ref().is_none_or(|previous| last.at > previous.at) {
            entry.last = Some(last.clone());
        }
    }
}

#[cfg(test)]
mod tests;
