//! The writer's remote documents, normalized into one artifact model.
//!
//! Reports, manifests and object metadata are written by a host that may be
//! compromised, so they are bounded, checked against the key they were read
//! from, and never allowed to name destinations outside `{tier}/{host}/{source}/`.
//! Report v1 and v2 differ: v1 flattened source fields, its `bytes_compressed`
//! meant the stored size and its artifacts were never encrypted. Facts a
//! document does not carry stay unknown; nothing is invented.

use std::collections::BTreeMap;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::keys::{BackupKey, Tier};

/// Reports are a few kilobytes; anything near this is not a noark report.
pub const MAX_DOCUMENT_BYTES: usize = 4 << 20;

/// Where an artifact's facts came from. Better origins replace worse ones.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Origin {
    /// Only the object key: identity and an approximate capture time.
    KeyOnly,
    /// `x-amz-meta-noark-*` values on the object itself.
    ObjectMetadata,
    ReportV1,
    ReportV2,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Artifact {
    pub artifact_id: String,
    pub host: String,
    pub source: String,
    pub run_id: String,
    pub source_type: Option<String>,
    /// Start of the source attempt; the run ID's time when nothing better is known.
    pub captured_at: Timestamp,
    pub bytes_uncompressed: Option<u64>,
    pub bytes_compressed: Option<u64>,
    pub bytes_stored: Option<u64>,
    pub sha256: Option<String>,
    pub encrypted: Option<bool>,
    pub recipients: Vec<String>,
    pub tool: Option<String>,
    pub extension: Option<String>,
    pub origin: Origin,
}

impl Artifact {
    /// What the key alone says about the artifact it names.
    pub fn from_key(key: &BackupKey) -> Artifact {
        Artifact {
            artifact_id: key.artifact_id(),
            host: key.host.clone(),
            source: key.source.clone(),
            run_id: key.run_id.clone(),
            source_type: None,
            captured_at: crate::keys::run_id_time(&key.run_id).expect("parsed keys have a run ID"),
            bytes_uncompressed: None,
            bytes_compressed: None,
            bytes_stored: None,
            sha256: None,
            encrypted: Some(key.encrypted()),
            recipients: Vec::new(),
            tool: None,
            extension: Some(key.extension.clone()),
            origin: Origin::KeyOnly,
        }
    }

    /// Facts from object metadata, when they agree with the key they were read from.
    pub fn from_metadata(key: &BackupKey, metadata: &BTreeMap<String, String>) -> Artifact {
        let mut artifact = Artifact::from_key(key);
        let get = |name: &str| metadata.get(name).map(String::as_str);
        let consistent = get("noark-host").is_none_or(|h| h == key.host)
            && get("noark-source-name").is_none_or(|s| s == key.source);
        let Some(sha256) = get("noark-sha256").filter(|s| valid_sha256(s)).filter(|_| consistent) else {
            return artifact;
        };
        let number = |name: &str| get(name).and_then(|v| v.parse::<u64>().ok());
        artifact.origin = Origin::ObjectMetadata;
        artifact.sha256 = Some(sha256.into());
        artifact.source_type = get("noark-source-type").map(Into::into);
        artifact.captured_at =
            get("noark-started-at").and_then(|v| v.parse().ok()).unwrap_or(artifact.captured_at);
        artifact.bytes_uncompressed = number("noark-bytes-uncompressed");
        artifact.bytes_compressed = number("noark-bytes-compressed");
        artifact.bytes_stored = number("noark-bytes-stored");
        artifact.encrypted = match get("noark-encryption") {
            Some("age") => Some(true),
            Some("none") => Some(false),
            _ => artifact.encrypted,
        };
        artifact.recipients =
            get("noark-recipients").map(|r| r.split(',').map(Into::into).collect()).unwrap_or_default();
        artifact.tool = get("noark-tool").map(Into::into);
        artifact
    }
}

pub fn valid_sha256(text: &str) -> bool {
    text.len() == 64 && text.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
}

/// A destination the writer says the bucket acknowledged.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Delivery {
    pub key: String,
    pub tier: Tier,
    pub artifact_id: String,
    pub uploaded_at: Option<Timestamp>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SourceOutcome {
    pub name: String,
    pub status: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReportFacts {
    pub schema_version: u32,
    pub host: String,
    pub run_id: String,
    pub started_at: Timestamp,
    pub only: Vec<String>,
    pub work_outcome: Option<String>,
    pub artifacts: Vec<Artifact>,
    pub deliveries: Vec<Delivery>,
    pub sources: Vec<SourceOutcome>,
    pub open_incidents: Vec<String>,
    /// Destinations or descriptors that did not match the report's own identity.
    pub rejected: Vec<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DocumentError {
    #[error("document exceeds the size limit")]
    TooLarge,
    #[error("document is not valid JSON of the expected shape")]
    Malformed,
    #[error("unsupported report schema version")]
    UnsupportedSchema,
    #[error("document names another host")]
    WrongHost,
    #[error("report run ID does not match its key")]
    RunIdMismatch,
}

impl DocumentError {
    pub fn reason(self) -> &'static str {
        match self {
            DocumentError::TooLarge => "document_too_large",
            DocumentError::Malformed => "malformed_document",
            DocumentError::UnsupportedSchema => "unsupported_report_schema",
            DocumentError::WrongHost => "document_host_mismatch",
            DocumentError::RunIdMismatch => "report_run_id_mismatch",
        }
    }
}

#[derive(Deserialize)]
struct Envelope {
    #[serde(default)]
    schema_version: serde_json::Value,
}

#[derive(Deserialize)]
struct Report {
    host: String,
    run_id: String,
    started_at: Timestamp,
    #[serde(default)]
    only: Vec<String>,
    work_outcome: Option<String>,
    #[serde(default)]
    sources: Vec<SourceReport>,
    #[serde(default)]
    spool_replay: Replay,
    #[serde(default)]
    incidents: Vec<Incident>,
}

#[derive(Deserialize)]
struct SourceReport {
    name: String,
    #[serde(rename = "type")]
    kind: Option<String>,
    status: String,
    started_at: Option<Timestamp>,
    artifact: Option<Descriptor>,
    #[serde(default)]
    uploads: Vec<Upload>,
    // Report v1's flattened facts.
    bytes_uncompressed: Option<u64>,
    bytes_compressed: Option<u64>,
    sha256: Option<String>,
    tool: Option<String>,
}

#[derive(Deserialize)]
struct Upload {
    tier: String,
    key: String,
    status: String,
}

#[derive(Default, Deserialize)]
struct Replay {
    #[serde(default)]
    events: Vec<ReplayEvent>,
}

#[derive(Deserialize)]
struct ReplayEvent {
    key: String,
    artifact: Option<Descriptor>,
    uploaded_at: Option<Timestamp>,
    status: String,
}

#[derive(Deserialize)]
struct Incident {
    id: String,
    resolution: String,
}

#[derive(Deserialize)]
struct Descriptor {
    artifact_id: String,
    run_id: String,
    host: String,
    source: String,
    source_type: Option<String>,
    captured_at: Timestamp,
    bytes_uncompressed: u64,
    bytes_compressed: u64,
    bytes_stored: u64,
    sha256: String,
    encrypted: bool,
    encryption: Option<EncryptionInfo>,
    tool: Option<String>,
    extension: String,
}

#[derive(Deserialize)]
struct EncryptionInfo {
    #[serde(default)]
    recipients: Vec<String>,
}

impl Descriptor {
    fn into_artifact(self) -> Option<Artifact> {
        (self.artifact_id == format!("{}/{}", self.run_id, self.source) && valid_sha256(&self.sha256)).then(
            || Artifact {
                artifact_id: self.artifact_id,
                host: self.host,
                source: self.source,
                run_id: self.run_id,
                source_type: self.source_type,
                captured_at: self.captured_at,
                bytes_uncompressed: Some(self.bytes_uncompressed),
                bytes_compressed: Some(self.bytes_compressed),
                bytes_stored: Some(self.bytes_stored),
                sha256: Some(self.sha256),
                encrypted: Some(self.encrypted),
                recipients: self.encryption.map(|e| e.recipients).unwrap_or_default(),
                tool: self.tool,
                extension: Some(self.extension),
                origin: Origin::ReportV2,
            },
        )
    }
}

fn bounded<'a, T: Deserialize<'a>>(bytes: &'a [u8]) -> Result<T, DocumentError> {
    if bytes.len() > MAX_DOCUMENT_BYTES {
        return Err(DocumentError::TooLarge);
    }
    serde_json::from_slice(bytes).map_err(|_| DocumentError::Malformed)
}

/// Parse the report stored at `runs/{host}/{run_id}.json`.
pub fn parse_report(bytes: &[u8], host: &str, key_run_id: &str) -> Result<ReportFacts, DocumentError> {
    let version = match bounded::<Envelope>(bytes)?.schema_version.as_u64() {
        Some(version @ (1 | 2)) => version as u32,
        _ => return Err(DocumentError::UnsupportedSchema),
    };
    let report: Report = bounded(bytes)?;
    if report.host != host {
        return Err(DocumentError::WrongHost);
    }
    if report.run_id != key_run_id {
        return Err(DocumentError::RunIdMismatch);
    }
    let mut facts = ReportFacts {
        schema_version: version,
        host: report.host,
        run_id: report.run_id,
        started_at: report.started_at,
        only: report.only,
        work_outcome: report.work_outcome,
        artifacts: Vec::new(),
        deliveries: Vec::new(),
        sources: Vec::new(),
        open_incidents: report
            .incidents
            .into_iter()
            .filter(|i| i.resolution == "open")
            .map(|i| i.id)
            .collect(),
        rejected: Vec::new(),
    };
    for source in report.sources {
        facts.sources.push(SourceOutcome { name: source.name.clone(), status: source.status.clone() });
        let artifact_id = format!("{}/{}", facts.run_id, source.name);
        let artifact = if version == 2 {
            let descriptor = source.artifact.map(Descriptor::into_artifact);
            if descriptor.as_ref().is_some_and(Option::is_none) {
                facts.rejected.push(format!("descriptor:{artifact_id}"));
            }
            descriptor.flatten()
        } else {
            // v1: bytes_compressed was the stored size; artifacts were never encrypted.
            source.started_at.map(|captured_at| Artifact {
                artifact_id: artifact_id.clone(),
                host: facts.host.clone(),
                source: source.name.clone(),
                run_id: facts.run_id.clone(),
                source_type: source.kind.clone(),
                captured_at,
                bytes_uncompressed: source.bytes_uncompressed,
                bytes_compressed: source.bytes_compressed,
                bytes_stored: source.bytes_compressed,
                sha256: source.sha256.filter(|s| valid_sha256(s)),
                encrypted: Some(false),
                recipients: Vec::new(),
                tool: source.tool,
                extension: None,
                origin: Origin::ReportV1,
            })
        };
        let artifact = match artifact {
            Some(a) if a.artifact_id != artifact_id || a.host != facts.host => {
                facts.rejected.push(format!("descriptor:{artifact_id}"));
                None
            }
            artifact => artifact,
        };
        for upload in source.uploads.into_iter().filter(|u| u.status == "ok") {
            match BackupKey::parse(&upload.key).filter(|key| {
                key.host == facts.host
                    && key.source == source.name
                    && key.run_id == facts.run_id
                    && key.tier.as_str() == upload.tier
            }) {
                Some(key) => facts.deliveries.push(Delivery {
                    key: upload.key,
                    tier: key.tier,
                    artifact_id: artifact_id.clone(),
                    uploaded_at: None,
                }),
                None => facts.rejected.push(upload.key),
            }
        }
        facts.artifacts.extend(artifact);
    }
    for event in report.spool_replay.events.into_iter().filter(|e| e.status == "ok") {
        if event.key.starts_with("runs/") {
            continue; // A replayed run report, not a backup destination.
        }
        let Some(key) = BackupKey::parse(&event.key).filter(|key| key.host == facts.host) else {
            facts.rejected.push(event.key);
            continue;
        };
        let artifact = match event.artifact.map(Descriptor::into_artifact) {
            None => Artifact::from_key(&key),
            Some(Some(artifact))
                if artifact.artifact_id == key.artifact_id() && artifact.host == key.host =>
            {
                artifact
            }
            Some(_) => {
                facts.rejected.push(event.key);
                continue;
            }
        };
        facts.deliveries.push(Delivery {
            key: event.key,
            tier: key.tier,
            artifact_id: artifact.artifact_id.clone(),
            uploaded_at: event.uploaded_at,
        });
        facts.artifacts.push(artifact);
    }
    Ok(facts)
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ManifestFacts {
    pub schedule: String,
    /// Absent from manifests written before the writer had schedule timezones.
    pub schedule_timezone: Option<String>,
    pub grace: String,
    pub daily: bool,
    pub weekly: Option<String>,
    pub monthly: Option<u8>,
    pub sources: BTreeMap<String, String>,
}

#[derive(Deserialize)]
struct Manifest {
    host: String,
    schedule: String,
    #[serde(default)]
    schedule_timezone: Option<String>,
    grace: String,
    tiers: ManifestTiers,
    sources: Vec<ManifestSource>,
}

#[derive(Deserialize)]
struct ManifestTiers {
    daily: bool,
    weekly: serde_json::Value,
    monthly: serde_json::Value,
}

#[derive(Deserialize)]
struct ManifestSource {
    name: String,
    #[serde(rename = "type")]
    kind: String,
}

pub fn parse_manifest(bytes: &[u8], host: &str) -> Result<ManifestFacts, DocumentError> {
    let manifest: Manifest = bounded(bytes)?;
    if manifest.host != host {
        return Err(DocumentError::WrongHost);
    }
    Ok(ManifestFacts {
        schedule: manifest.schedule,
        schedule_timezone: manifest.schedule_timezone,
        grace: manifest.grace,
        daily: manifest.tiers.daily,
        weekly: manifest.tiers.weekly.as_str().map(Into::into),
        monthly: manifest.tiers.monthly.as_u64().and_then(|d| u8::try_from(d).ok()),
        sources: manifest.sources.into_iter().map(|s| (s.name, s.kind)).collect(),
    })
}

/// Where the writer's own description disagrees with the trusted inventory.
pub fn manifest_disagreements(manifest: &ManifestFacts, host: &crate::config::Host) -> Vec<String> {
    let mut found = Vec::new();
    let words = |s: &str| s.split_whitespace().collect::<Vec<_>>().join(" ");
    if words(&manifest.schedule) != words(&host.schedule) {
        found.push("schedule".into());
    }
    // Older writers declared no timezone; compare with what they default to.
    if manifest.schedule_timezone.as_deref().unwrap_or("UTC") != host.schedule_timezone {
        found.push("schedule_timezone".into());
    }
    if crate::units::Duration::parse(&manifest.grace).ok().map(|g| g.signed()) != Some(host.grace.signed()) {
        found.push("grace".into());
    }
    let weekly = manifest.weekly.as_deref().and_then(crate::config::parse_weekday);
    if manifest.daily != host.daily || weekly != host.weekly || manifest.monthly != host.monthly {
        found.push("tiers".into());
    }
    for source in &host.sources {
        match manifest.sources.get(&source.name) {
            None => found.push(format!("source_missing:{}", source.name)),
            Some(kind) if kind != source.kind.as_str() => found.push(format!("source_type:{}", source.name)),
            Some(_) => {}
        }
    }
    for name in manifest.sources.keys().filter(|name| host.source(name).is_none()) {
        found.push(format!("source_unexpected:{name}"));
    }
    found
}

#[cfg(test)]
mod tests;
