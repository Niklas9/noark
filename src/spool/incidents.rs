//! Durable incident evidence survives cleanup and acknowledgement.

use std::io;
use std::path::Path;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

const RECENT_RESOLVED: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Resolution {
    Open,
    Acknowledged,
    Delivered,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Incident {
    pub id: String,
    pub entry_id: String,
    pub reason: String,
    pub detected_at: Timestamp,
    pub resolution: Resolution,
    #[serde(default)]
    pub reopened: u64,
    pub last_reopened_at: Option<Timestamp>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct Incidents {
    pub schema_version: u32,
    pub compacted_resolved: u64,
    pub records: Vec<Incident>,
}

impl Default for Incidents {
    fn default() -> Self {
        Self { schema_version: 1, compacted_resolved: 0, records: Vec::new() }
    }
}

impl Incidents {
    pub fn load(dir: &Path) -> io::Result<Self> {
        let bytes = match crate::durable::read(&dir.join("incidents.json")) {
            Ok(bytes) => bytes,
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(Self::default()),
            Err(e) => return Err(e),
        };
        let log: Self =
            serde_json::from_slice(&bytes).map_err(|_| io::Error::other("invalid incident log"))?;
        if log.schema_version != 1 {
            return Err(io::Error::other("unsupported incident schema"));
        }
        Ok(log)
    }

    pub fn unresolved(&self) -> usize {
        self.records.iter().filter(|r| r.resolution == Resolution::Open).count()
    }

    pub fn record(&mut self, entry_id: &str, reason: &str, now: Timestamp) {
        let id = hex::encode(Sha256::digest(format!("{entry_id}\n{reason}")));
        if let Some(previous) = self.records.iter_mut().find(|r| r.id == id) {
            if previous.resolution != Resolution::Open {
                previous.resolution = Resolution::Open;
                previous.reopened = previous.reopened.saturating_add(1);
                previous.last_reopened_at = Some(now);
            }
        } else {
            self.records.push(Incident {
                id,
                entry_id: entry_id.into(),
                reason: reason.into(),
                detected_at: now,
                resolution: Resolution::Open,
                reopened: 0,
                last_reopened_at: None,
            });
        }
    }

    pub fn acknowledge(&mut self, id: &str) -> io::Result<()> {
        let entry = self
            .records
            .iter_mut()
            .find(|r| r.id == id)
            .ok_or_else(|| io::Error::other("unknown incident ID"))?;
        entry.resolution = Resolution::Acknowledged;
        Ok(())
    }

    pub fn delivered(&mut self, entry_id: &str) {
        for entry in &mut self.records {
            if entry.entry_id == entry_id && entry.resolution == Resolution::Open {
                entry.resolution = Resolution::Delivered;
            }
        }
    }

    pub fn save(&mut self, dir: &Path) -> io::Result<()> {
        let resolved = self.records.len() - self.unresolved();
        let mut remove = resolved.saturating_sub(RECENT_RESOLVED);
        self.compacted_resolved = self.compacted_resolved.saturating_add(remove as u64);
        self.records.retain(|r| {
            if remove > 0 && r.resolution != Resolution::Open {
                remove -= 1;
                false
            } else {
                true
            }
        });
        crate::durable::replace(
            &dir.join("incidents.json"),
            &serde_json::to_vec_pretty(self).expect("incident log serializes"),
        )
    }
}

#[cfg(test)]
mod tests;
