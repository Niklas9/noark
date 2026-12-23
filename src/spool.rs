//! Durable local upload queue. Mutations require the writer lock.
//!
//! Complete bytes belong to a pending entry before any remote upload begins.
//! Every acknowledged key is saved in source state before its queue removal.

use std::io::{self, Read};
use std::os::unix::fs::{DirBuilderExt, MetadataExt, PermissionsExt};
use std::path::{Path, PathBuf};
use std::time::Duration;

use jiff::{SignedDuration, Timestamp};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::io::AsyncReadExt;

use crate::clock::{Clock, FixedClock};
use crate::state::{LastRun, State};
use crate::storage::{ObjectMetadata, Storage};
use crate::tier::Tier;

pub mod incidents;
mod maintenance;
pub mod scan;
use incidents::Incidents;
use scan::{Class, Problem, Record};

pub const DIR_NAME: &str = "spool";
pub const MAX_AGE: SignedDuration = SignedDuration::from_hours(7 * 24);
pub const MAX_ATTEMPTS: u32 = 10;
pub const SCHEMA_VERSION: u32 = 2;

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum EntryKind {
    #[default]
    Backup,
    RunReport,
}

#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    #[default]
    Pending,
    Delivered,
    Quarantined,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SpoolEntry {
    #[serde(default, skip_serializing_if = "is_zero")]
    pub schema_version: u32,
    pub id: String,
    pub source: String,
    pub keys: Vec<String>,
    pub metadata: ObjectMetadata,
    pub attempts: u32,
    pub created_at: Timestamp,
    #[serde(default)]
    pub artifact: Option<crate::artifact::ArtifactDescriptor>,
    #[serde(default)]
    pub kind: EntryKind,
    #[serde(default)]
    pub phase: Phase,
    pub bytes_stored: Option<u64>,
    pub sha256: Option<String>,
    pub destination: Option<String>,
    #[serde(default)]
    pub destination_assumed: bool,
    #[serde(default)]
    pub migration_baseline: bool,
    #[serde(default)]
    pub migrated_from_flat: bool,
    pub last_attempt: Option<Timestamp>,
    pub last_error: Option<String>,
}

fn is_zero(n: &u32) -> bool {
    *n == 0
}

#[derive(Debug, Clone, Serialize, Deserialize, PartialEq, Eq)]
pub struct ReplayEvent {
    pub entry_id: String,
    pub key: String,
    pub artifact: Option<crate::artifact::ArtifactDescriptor>,
    pub uploaded_at: Option<Timestamp>,
    pub status: crate::report::UploadStatus,
    pub duration_ms: u64,
    #[serde(default)]
    pub reason: Option<String>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct ReplayReport {
    pub succeeded: Vec<String>,
    pub failed: Vec<String>,
    pub abandoned: Vec<String>,
    pub quarantined: Vec<String>,
    pub events: Vec<ReplayEvent>,
}

#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub struct SpoolStatus {
    pub entries: usize,
    pub bytes: u64,
}

#[derive(Debug, Clone)]
pub struct Policy {
    pub max_age: Option<SignedDuration>,
    pub max_attempts: Option<u32>,
    pub timeout: Duration,
}

impl Default for Policy {
    fn default() -> Self {
        Self { max_age: Some(MAX_AGE), max_attempts: Some(MAX_ATTEMPTS), timeout: Duration::from_secs(1800) }
    }
}

/// An incomplete source attempt. Dropping it removes only its staging directory.
#[derive(Debug)]
pub struct Stage {
    dir: tempfile::TempDir,
}
impl Stage {
    pub fn path(&self) -> &Path {
        self.dir.path()
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CommitPoint {
    PayloadSynced,
    MetadataSynced,
    Promoted,
    StateSaved,
    KeyRemoved,
    Delivered,
    PayloadRemoved,
}

type FaultHook = std::sync::Arc<dyn Fn(CommitPoint) -> io::Result<()> + Send + Sync>;

#[derive(Clone)]
pub struct Spool {
    dir: PathBuf,
    pub policy: Policy,
    destination: Option<String>,
    fault: Option<FaultHook>,
    limits: Option<crate::disk::Limits>,
    pub(crate) disk_probe: std::sync::Arc<dyn crate::disk::DiskProbe>,
    progress: Option<std::sync::Arc<crate::progress::Progress>>,
}

impl Spool {
    pub fn new(state_dir: &Path) -> Self {
        Self {
            dir: state_dir.join(DIR_NAME),
            policy: Policy::default(),
            destination: None,
            fault: None,
            limits: None,
            disk_probe: std::sync::Arc::new(crate::disk::SystemDiskProbe),
            progress: None,
        }
    }

    /// Report backup deliveries to `progress`; run reports are not tracked.
    pub fn with_progress(self, progress: std::sync::Arc<crate::progress::Progress>) -> Self {
        Self { progress: Some(progress), ..self }
    }

    pub fn progress(&self) -> Option<&crate::progress::Progress> {
        self.progress.as_deref()
    }

    fn tracked(&self, entry: &SpoolEntry) -> Option<&crate::progress::Progress> {
        self.progress().filter(|_| entry.kind == EntryKind::Backup)
    }

    fn checkpoint(&self, point: CommitPoint) -> io::Result<()> {
        match &self.fault {
            Some(fault) => fault(point),
            None => Ok(()),
        }
    }

    pub fn configured(config: &crate::config::Config) -> Self {
        let identity = serde_json::to_vec(&(
            config.storage.endpoint.trim_end_matches('/'),
            &config.storage.region,
            &config.storage.bucket,
        ))
        .expect("destination serializes");
        Self {
            limits: Some(crate::disk::Limits::configured(config)),
            destination: Some(hex::encode(Sha256::digest(identity))),
            policy: Policy {
                max_age: config.spool.max_age.as_ref().map(|d| d.duration()),
                max_attempts: config.spool.max_attempts,
                timeout: config
                    .spool
                    .replay_timeout
                    .as_ref()
                    .unwrap_or(&config.noark.upload_timeout)
                    .to_std(),
            },
            ..Self::new(&config.noark.state_dir)
        }
    }

    pub fn dir(&self) -> &Path {
        &self.dir
    }
    pub fn snapshot(&self) -> io::Result<scan::Snapshot> {
        scan::inspect(&self.dir)
    }
    pub fn incidents(&self) -> io::Result<Incidents> {
        Incidents::load(&self.dir)
    }

    pub fn write_budget(
        &self,
        control: bool,
    ) -> Result<Option<crate::disk::WriteBudget>, crate::disk::DiskError> {
        let Some(limits) = self.limits else {
            return Ok(None);
        };
        let snapshot = self
            .snapshot()
            .map_err(|_| crate::disk::DiskError::new(crate::disk::DiskReason::IncompleteAccounting))?;
        if snapshot.truncated || !snapshot.accounting_complete {
            return Err(crate::disk::DiskError::new(crate::disk::DiskReason::IncompleteAccounting));
        }
        crate::disk::WriteBudget::new(
            self.disk_probe.clone(),
            self.dir.clone(),
            limits,
            snapshot.bytes,
            control,
        )
        .map(Some)
    }

    pub(crate) fn control_capacity(&self, bytes: usize) -> io::Result<()> {
        if let Some(mut budget) = self.write_budget(true).map_err(crate::disk::DiskError::into_io)? {
            budget.before(bytes as u64).map_err(crate::disk::DiskError::into_io)?;
        }
        Ok(())
    }

    fn persist_at(&self, dir: &Path, entry: &SpoolEntry) -> io::Result<()> {
        let bytes = serde_json::to_vec_pretty(entry).expect("queue entry serializes");
        self.control_capacity(bytes.len())?;
        crate::durable::replace(&dir.join("entry.json"), &bytes)
    }

    pub(crate) fn save_state(&self, state: &State, path: &Path) -> io::Result<()> {
        self.control_capacity(serde_json::to_vec(state).expect("state serializes").len())?;
        state.save(path).map_err(|_| io::Error::other("cannot save source state"))
    }

    fn entry_dir(&self, class: &str, id: &str) -> io::Result<PathBuf> {
        if !scan::valid_id(id) {
            return Err(io::Error::other("invalid queue entry ID"));
        }
        Ok(self.dir.join(class).join(id))
    }

    pub fn data_path(&self, id: &str) -> io::Result<PathBuf> {
        Ok(self.entry_dir("pending", id)?.join("payload"))
    }
    fn sidecar_path(&self, id: &str) -> PathBuf {
        self.dir.join(format!("{id}.json"))
    }

    fn initialize(&self) -> io::Result<()> {
        secure_dir(&self.dir)?;
        for class in ["staging", "pending", "quarantine"] {
            secure_dir(&self.dir.join(class))?;
        }
        Ok(())
    }

    pub fn begin(&self) -> io::Result<Stage> {
        self.initialize()?;
        self.control_capacity(0)?;
        if self.limits.is_some() {
            let sample = self.disk_probe.sample(&self.dir)?;
            crate::disk::require_inodes(sample.available_inodes, 4)
                .map_err(crate::disk::DiskError::into_io)?;
        }
        Ok(Stage { dir: tempfile::Builder::new().prefix("entry-").tempdir_in(self.dir.join("staging"))? })
    }

    pub fn add(
        &self,
        data: &Path,
        source: &str,
        keys: Vec<String>,
        metadata: ObjectMetadata,
        now: Timestamp,
    ) -> io::Result<SpoolEntry> {
        self.add_with_artifact(data, source, keys, metadata, now, None)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn add_with_artifact(
        &self,
        data: &Path,
        source: &str,
        keys: Vec<String>,
        metadata: ObjectMetadata,
        now: Timestamp,
        artifact: Option<crate::artifact::ArtifactDescriptor>,
    ) -> io::Result<SpoolEntry> {
        self.promote(self.begin()?, data, source, keys, metadata, now, artifact)
    }

    #[allow(clippy::too_many_arguments)]
    pub fn promote(
        &self,
        stage: Stage,
        data: &Path,
        source: &str,
        keys: Vec<String>,
        metadata: ObjectMetadata,
        now: Timestamp,
        artifact: Option<crate::artifact::ArtifactDescriptor>,
    ) -> io::Result<SpoolEntry> {
        if !std::fs::symlink_metadata(data)?.is_file() {
            return Err(io::Error::other("unsafe artifact path"));
        }
        let (size, hash) = match &artifact {
            Some(a) => (a.bytes_stored, a.sha256.clone()),
            None => digest_file(data)?,
        };
        let already_staged = data.parent() == Some(stage.path());
        let capacity = self.write_budget(source == "run_report").and_then(|budget| match budget {
            Some(mut budget) => budget.before(if already_staged { 0 } else { size }),
            None => Ok(()),
        });
        let path = if already_staged {
            let path = stage.dir.keep(); // Complete owned bytes survive a later probe failure.
            capacity.map_err(crate::disk::DiskError::into_io)?;
            path
        } else {
            // The caller still owns the external original; discard an empty stage on rejection.
            capacity.map_err(crate::disk::DiskError::into_io)?;
            stage.dir.keep()
        };
        let id = path.file_name().expect("staging directory").to_string_lossy().into_owned();
        let copied = move_into(data, &path.join("payload"))?;
        std::fs::File::open(path.join("payload"))?.sync_all()?;
        self.checkpoint(CommitPoint::PayloadSynced)?;
        let entry = SpoolEntry {
            schema_version: SCHEMA_VERSION,
            id,
            source: source.into(),
            keys,
            metadata,
            attempts: 0,
            created_at: now,
            artifact,
            kind: if source == "run_report" { EntryKind::RunReport } else { EntryKind::Backup },
            phase: Phase::Pending,
            bytes_stored: Some(size),
            sha256: Some(hash),
            destination: self.destination.clone(),
            destination_assumed: false,
            migration_baseline: false,
            migrated_from_flat: false,
            last_attempt: None,
            last_error: None,
        };
        self.persist_at(&path, &entry)?;
        self.checkpoint(CommitPoint::MetadataSynced)?;
        self.promote_directory(&path, &entry)?;
        self.checkpoint(CommitPoint::Promoted)?;
        if copied {
            std::fs::remove_file(data)?;
        }
        Ok(entry)
    }

    fn promote_directory(&self, path: &Path, entry: &SpoolEntry) -> io::Result<()> {
        let target = self.entry_dir("pending", &entry.id)?;
        if target.exists() {
            return Err(io::Error::other("duplicate pending entry"));
        }
        crate::durable::sync_dir(path)?;
        std::fs::rename(path, target)?;
        crate::durable::sync_dir(&self.dir.join("staging"))?;
        crate::durable::sync_dir(&self.dir.join("pending"))?;
        if entry.migrated_from_flat {
            remove_if_present(&self.sidecar_path(&entry.id))?;
            crate::durable::sync_dir(&self.dir)?;
        }
        Ok(())
    }

    fn save(&self, entry: &SpoolEntry) -> io::Result<()> {
        self.persist_at(&self.entry_dir("pending", &entry.id)?, entry)
    }

    fn remove(&self, id: &str) -> io::Result<()> {
        let path = self.entry_dir("pending", id)?;
        match std::fs::symlink_metadata(&path) {
            Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(()),
            Err(e) => return Err(e),
            Ok(meta) if !meta.is_dir() => return Err(io::Error::other("unsafe delivered entry")),
            Ok(_) => {}
        }
        remove_if_present(&path.join("payload"))?;
        self.checkpoint(CommitPoint::PayloadRemoved)?;
        remove_if_present(&path.join("entry.json"))?;
        std::fs::remove_dir(path)?;
        crate::durable::sync_dir(&self.dir.join("pending"))
    }

    pub fn list(&self) -> io::Result<Vec<SpoolEntry>> {
        let snapshot = self.snapshot()?;
        if snapshot.truncated {
            return Err(io::Error::other("queue scan limit exceeded"));
        }
        let mut entries: Vec<_> = snapshot
            .records
            .into_iter()
            .filter(|r| matches!(r.class, Class::Legacy | Class::Pending) && r.problem.is_none())
            .filter_map(|r| r.entry)
            .collect();
        entries.sort_by(|a, b| a.created_at.cmp(&b.created_at).then(a.id.cmp(&b.id)));
        Ok(entries)
    }

    pub fn status(&self) -> io::Result<SpoolStatus> {
        let snapshot = self.snapshot()?;
        Ok(SpoolStatus {
            entries: snapshot
                .records
                .iter()
                .filter(|r| matches!(r.class, Class::Legacy | Class::Pending))
                .count(),
            bytes: snapshot.bytes,
        })
    }

    /// Verify complete stored bytes without changing the queue or loading keys.
    pub async fn verify_entry(&self, entry: &SpoolEntry, path: &Path) -> Result<(), &'static str> {
        let expected = entry.bytes_stored.ok_or("missing_size")?;
        let expected_hash = entry.sha256.as_ref().ok_or("missing_digest")?;
        let metadata = std::fs::symlink_metadata(path).map_err(|_| "missing_payload")?;
        if !metadata.is_file() {
            return Err("unsafe_payload");
        }
        if metadata.len() != expected {
            return Err("size_mismatch");
        }
        let mut file = tokio::fs::File::open(path).await.map_err(|_| "unreadable_payload")?;
        verify_stream(&mut file, expected, expected_hash).await?;
        // No backup leaves this host unless it is a post-quantum age file,
        // including entries queued by an older noark (plain zstd or classical
        // X25519). Run reports are plain JSON metadata by design.
        if entry.kind == EntryKind::Backup {
            let header = std::fs::File::open(path).map_err(|_| "unreadable_payload")?;
            if !crate::encryption::post_quantum_header(header) {
                return Err("not_post_quantum");
            }
        }
        Ok(())
    }

    fn resolve_delivered(&self, id: &str) -> io::Result<()> {
        let mut log = self.incidents()?;
        log.delivered(id);
        self.control_capacity(serde_json::to_vec(&log).expect("incident serializes").len())?;
        log.save(&self.dir)
    }

    fn incident(&self, id: &str, reason: &str, now: Timestamp) -> io::Result<()> {
        let mut log = self.incidents()?;
        log.record(id, reason, now);
        self.control_capacity(serde_json::to_vec(&log).expect("incident serializes").len())?;
        log.save(&self.dir)
    }

    fn quarantine(&self, record: &Record, reason: &str, now: Timestamp) -> io::Result<String> {
        let id = if scan::valid_id(&record.id) && !self.entry_dir("quarantine", &record.id)?.exists() {
            record.id.clone()
        } else {
            format!("incident-{}", hex::encode(Sha256::digest(record.path.as_os_str().as_encoded_bytes())))
        };
        let mut id = id;
        let mut suffix = 0;
        let base = id.clone();
        while self.entry_dir("quarantine", &id)?.exists() {
            suffix += 1;
            id = format!("{base}-{suffix}");
        }
        self.incident(&id, reason, now)?;
        if matches!(record.class, Class::Pending | Class::Staging)
            && let Some(mut entry) = record.entry.clone()
        {
            entry.phase = Phase::Quarantined;
            entry.last_error = Some(reason.into());
            self.persist_at(&record.path, &entry)?;
        }
        let target = self.entry_dir("quarantine", &id)?;
        if record.class == Class::Legacy || record.class == Class::Orphan {
            secure_dir(&target)?;
            let name = if record.class == Class::Legacy { "entry.json" } else { "payload" };
            std::fs::rename(&record.path, target.join(name))?;
            if record.class == Class::Legacy {
                let payload = record.path.with_extension("zst");
                if std::fs::symlink_metadata(&payload).is_ok() {
                    std::fs::rename(payload, target.join("payload"))?;
                }
            }
            crate::durable::sync_dir(&target)?;
        } else {
            std::fs::rename(&record.path, &target)?;
            crate::durable::sync_dir(record.path.parent().expect("queue class"))?;
        }
        crate::durable::sync_dir(&self.dir)?;
        crate::durable::sync_dir(&self.dir.join("quarantine"))?;
        Ok(id)
    }

    /// Recover directory ownership before applying age/attempt policies.
    pub async fn reconcile(&self, now: Timestamp) -> io::Result<Vec<String>> {
        self.initialize()?;
        let mut snapshot = self.snapshot()?;
        if snapshot.truncated {
            return Err(io::Error::other("queue scan limit exceeded"));
        }
        // Staged migrations own bytes before their old flat sidecars disappear.
        snapshot.records.sort_by_key(|r| if r.class == Class::Staging { 0 } else { 1 });
        let mut quarantined = Vec::new();
        let mut groups = std::collections::BTreeMap::<&str, Vec<&Record>>::new();
        for record in &snapshot.records {
            if matches!(record.class, Class::Legacy | Class::Staging | Class::Pending) {
                groups.entry(&record.id).or_default().push(record);
            }
        }
        let mut ambiguous = std::collections::BTreeSet::new();
        for (id, records) in groups {
            if records.len() < 2 || records.iter().any(|r| r.problem == Some(Problem::UnsupportedSchema)) {
                continue;
            }
            let old = records.iter().find(|r| r.class == Class::Legacy);
            let new = records.iter().find(|r| matches!(r.class, Class::Staging | Class::Pending));
            let transitional = match (old, new) {
                (Some(old), Some(new)) if records.len() == 2 => {
                    let old_payload =
                        std::fs::symlink_metadata(old.path.with_extension("zst")).is_ok_and(|m| m.is_file());
                    let new_payload =
                        std::fs::symlink_metadata(new.path.join("payload")).is_ok_and(|m| m.is_file());
                    old_payload != new_payload
                        && match (&old.entry, &new.entry) {
                            (Some(old), Some(new)) => {
                                new.migrated_from_flat
                                    && old.keys == new.keys
                                    && old.metadata == new.metadata
                                    && old.created_at == new.created_at
                                    && old.source == new.source
                            }
                            _ => false,
                        }
                }
                _ => false,
            };
            if !transitional {
                for record in records {
                    quarantined.push(self.quarantine(record, "ambiguous_duplicate", now)?);
                }
                ambiguous.insert(id.to_string());
            }
        }
        for record in snapshot.records {
            if ambiguous.contains(&record.id) {
                continue;
            }
            if record.class == Class::Quarantine {
                continue;
            }
            if record.problem == Some(Problem::UnsupportedSchema) {
                self.incident(&record.id, "unsupported_schema", now)?;
                continue; // A future writer's format is never moved or rewritten.
            }
            if record.class == Class::Pending
                && record.entry.as_ref().is_some_and(|e| e.schema_version != SCHEMA_VERSION)
            {
                quarantined.push(self.quarantine(&record, "unknown_directory_schema", now)?);
                continue;
            }
            if record.class == Class::Pending
                && record.entry.as_ref().is_some_and(|e| e.phase == Phase::Delivered && e.keys.is_empty())
                && matches!(record.problem, None | Some(Problem::MissingPayload))
            {
                self.resolve_delivered(&record.id)?;
                self.remove(&record.id)?;
                continue;
            }
            if record.entry.as_ref().is_some_and(|entry| entry.phase == Phase::Quarantined) {
                quarantined.push(self.quarantine(&record, "quarantine_interrupted", now)?);
                continue;
            }
            if record.class == Class::Legacy {
                if !record.path.exists() {
                    continue;
                }
                if let Some(entry) = &record.entry {
                    let pending = self.entry_dir("pending", &entry.id)?;
                    if pending.exists() && !record.path.with_extension("zst").exists() {
                        // The duplicate-group check above proved the matching migration marker.
                        remove_if_present(&record.path)?;
                        crate::durable::sync_dir(&self.dir)?;
                        continue;
                    }
                }
                match self.migrate(&record).await {
                    Ok(()) => continue,
                    Err("migration_io") => {
                        return Err(io::Error::other("queue migration interrupted; preserved for restart"));
                    }
                    Err(reason) => {
                        quarantined.push(self.quarantine(&record, reason, now)?);
                        continue;
                    }
                }
            }
            if record.class == Class::Staging {
                if let Some(entry) = &record.entry {
                    let payload = record.path.join("payload");
                    if entry.migrated_from_flat && !payload.exists() {
                        let original = self.dir.join(format!("{}.zst", entry.id));
                        if original.is_file() {
                            std::fs::rename(original, &payload)?;
                        }
                    }
                    if entry.schema_version == 2 && self.verify_entry(entry, &payload).await.is_ok() {
                        self.promote_directory(&record.path, entry)?;
                        continue;
                    }
                }
                quarantined.push(self.quarantine(&record, "interrupted_staging", now)?);
            } else if record.problem.is_some() || record.class == Class::Orphan {
                quarantined.push(self.quarantine(&record, "invalid_queue_entry", now)?);
            }
        }
        Ok(quarantined)
    }

    async fn migrate(&self, record: &Record) -> Result<(), &'static str> {
        let mut entry = record.entry.clone().ok_or("invalid_legacy_metadata")?;
        if record.problem.is_some() {
            return Err("invalid_legacy_entry");
        }
        entry.schema_version = SCHEMA_VERSION;
        entry.kind = if entry.source == "run_report" { EntryKind::RunReport } else { EntryKind::Backup };
        let payload = record.path.with_extension("zst");
        entry.bytes_stored = Some(std::fs::symlink_metadata(&payload).map_err(|_| "missing_payload")?.len());
        entry.sha256 = if entry.kind == EntryKind::RunReport {
            let bytes = crate::durable::read(&payload).map_err(|_| "invalid_legacy_report")?;
            let json: serde_json::Value =
                serde_json::from_slice(&bytes).map_err(|_| "invalid_legacy_report")?;
            if !json.is_object() {
                return Err("invalid_legacy_report");
            }
            entry.migration_baseline = true;
            Some(hex::encode(Sha256::digest(bytes)))
        } else {
            Some(entry.metadata.get("noark-sha256").ok_or("missing_legacy_digest")?.into())
        };
        self.verify_entry(&entry, &payload).await?;
        entry.destination = self.destination.clone();
        entry.destination_assumed = true;
        entry.migrated_from_flat = true;
        let stage = self.entry_dir("staging", &entry.id).map_err(|_| "unsafe_legacy_id")?;
        if stage.exists() || self.entry_dir("pending", &entry.id).map_err(|_| "unsafe_legacy_id")?.exists() {
            return Err("duplicate_entry");
        }
        secure_dir(&stage).map_err(|_| "migration_io")?;
        self.persist_at(&stage, &entry).map_err(|_| "migration_io")?;
        std::fs::rename(&payload, stage.join("payload")).map_err(|_| "migration_io")?;
        std::fs::File::open(stage.join("payload")).and_then(|f| f.sync_all()).map_err(|_| "migration_io")?;
        self.promote_directory(&stage, &entry).map_err(|_| "migration_io")
    }

    pub fn ineligible(&self, entry: &SpoolEntry, now: Timestamp) -> Option<&'static str> {
        if entry.destination != self.destination {
            return Some("destination_changed");
        }
        if self.policy.max_age.is_some_and(|age| now.duration_since(entry.created_at) > age) {
            return Some("expired");
        }
        if self.policy.max_attempts.is_some_and(|limit| entry.attempts >= limit) {
            return Some("attempts_exhausted");
        }
        None
    }

    pub async fn replay(&self, storage: &dyn Storage, now: Timestamp) -> io::Result<ReplayReport> {
        let path = State::path_in(self.dir.parent().expect("state directory"));
        let mut state = State::load(&path).map_err(|_| io::Error::other("cannot load replay state"))?;
        self.replay_with_state(storage, &FixedClock(now), &mut state, &path).await
    }

    pub async fn replay_with_state(
        &self,
        storage: &dyn Storage,
        clock: &dyn Clock,
        state: &mut State,
        state_path: &Path,
    ) -> io::Result<ReplayReport> {
        let mut report =
            ReplayReport { quarantined: self.reconcile(clock.now()).await?, ..Default::default() };
        for entry in self.list()? {
            debug_assert_eq!(entry.schema_version, SCHEMA_VERSION, "reconciled queue schema");
            if let Some(reason) = self.ineligible(&entry, clock.now()) {
                let record = self
                    .snapshot()?
                    .records
                    .into_iter()
                    .find(|r| r.id == entry.id && r.class == Class::Pending)
                    .ok_or(io::Error::other("pending entry disappeared"))?;
                report.quarantined.push(self.quarantine(&record, reason, clock.now())?);
                continue;
            }
            if clock.now() < entry.created_at {
                self.incident(&entry.id, "clock_moved_backwards", clock.now())?;
            }
            let deadline = tokio::time::Instant::now() + self.policy.timeout;
            let result = self.deliver(entry, storage, clock, state, state_path, deadline, true).await?;
            report.succeeded.extend(result.succeeded);
            report.failed.extend(result.failed);
            report.quarantined.extend(result.quarantined);
            report.events.extend(result.events);
        }
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn deliver(
        &self,
        entry: SpoolEntry,
        storage: &dyn Storage,
        clock: &dyn Clock,
        state: &mut State,
        state_path: &Path,
        deadline: tokio::time::Instant,
        replay: bool,
    ) -> io::Result<ReplayReport> {
        let mut report = ReplayReport::default();
        self.deliver_into(entry, storage, clock, state, state_path, deadline, replay, &mut report).await?;
        Ok(report)
    }

    #[allow(clippy::too_many_arguments)]
    pub async fn deliver_into(
        &self,
        mut entry: SpoolEntry,
        storage: &dyn Storage,
        clock: &dyn Clock,
        state: &mut State,
        state_path: &Path,
        deadline: tokio::time::Instant,
        replay: bool,
        report: &mut ReplayReport,
    ) -> io::Result<()> {
        use crate::report::UploadStatus;
        let data = self.data_path(&entry.id)?;
        match tokio::time::timeout_at(deadline, self.verify_entry(&entry, &data)).await {
            Ok(Ok(())) => {}
            Ok(Err(reason)) => {
                let record = self
                    .snapshot()?
                    .records
                    .into_iter()
                    .find(|r| r.id == entry.id && r.class == Class::Pending)
                    .ok_or(io::Error::other("pending entry disappeared"))?;
                report.quarantined.push(self.quarantine(&record, reason, clock.now())?);
                return Ok(());
            }
            Err(_) => {
                report.failed.push(entry.id);
                return Ok(());
            }
        }
        if replay {
            entry.attempts = entry.attempts.saturating_add(1);
        }
        entry.last_attempt = Some(clock.now());
        self.save(&entry)?;
        let keys = entry.keys.clone();
        let transfer_bytes = entry.bytes_stored.expect("verified size").saturating_mul(keys.len() as u64);
        let insufficient_budget = storage
            .minimum_transfer_time(transfer_bytes)
            .is_some_and(|minimum| minimum > deadline.saturating_duration_since(tokio::time::Instant::now()));
        if insufficient_budget {
            entry.last_error = Some("insufficient_upload_budget".into());
        }
        let progress = self.tracked(&entry);
        if let Some(progress) = progress {
            progress.begin_delivery(replay, &entry);
        }
        let mut failed = false;
        for key in keys {
            let started = std::time::Instant::now();
            let mut event = ReplayEvent {
                entry_id: entry.id.clone(),
                key: key.clone(),
                artifact: entry.artifact.clone(),
                uploaded_at: None,
                status: UploadStatus::NotAttempted,
                duration_ms: 0,
                reason: insufficient_budget.then(|| "insufficient_upload_budget".into()),
            };
            if insufficient_budget {
                event.status = UploadStatus::TimedOut;
            } else if !failed {
                if let Some(progress) = progress {
                    progress.begin_object();
                }
                let put =
                    tokio::time::timeout_at(deadline, storage.put_file(&key, &entry.metadata, &data)).await;
                if let Some(progress) = progress {
                    progress.end_object(matches!(put, Ok(Ok(()))));
                }
                match put {
                    Ok(Ok(())) => {
                        let uploaded_at = clock.now();
                        event.status = UploadStatus::Ok;
                        event.uploaded_at = Some(uploaded_at);
                        event.duration_ms = crate::report::millis(started.elapsed());
                        report.events.push(event.clone());
                        if entry.kind == EntryKind::Backup {
                            let captured = entry.artifact.as_ref().map(|a| a.captured_at).or_else(|| {
                                entry.metadata.get("noark-started-at").and_then(|s| s.parse().ok())
                            });
                            if let (Some(captured_at), Some(tier)) = (
                                captured,
                                Tier::ALL.into_iter().find(|tier| key.starts_with(&format!("{tier}/"))),
                            ) {
                                state.record_upload(
                                    &entry.source,
                                    tier,
                                    &LastRun {
                                        at: captured_at,
                                        key: key.clone(),
                                        bytes: entry.bytes_stored.expect("verified size"),
                                        sha256: entry.sha256.clone().expect("verified digest"),
                                        artifact: entry.artifact.clone(),
                                    },
                                    uploaded_at,
                                );
                                self.save_state(state, state_path)
                                    .map_err(|_| io::Error::other("cannot save acknowledged destination"))?;
                            }
                        }
                        self.checkpoint(CommitPoint::StateSaved)?;
                        entry.keys.remove(0);
                        self.save(&entry)?;
                        self.checkpoint(CommitPoint::KeyRemoved)?;
                    }
                    Ok(Err(_)) => {
                        failed = true;
                        event.status = UploadStatus::Failed;
                        entry.last_error = Some("upload_failed".into());
                    }
                    Err(_) => {
                        storage.settle().await;
                        failed = true;
                        event.status = UploadStatus::TimedOut;
                        entry.last_error = Some("upload_timeout".into());
                    }
                }
                event.duration_ms = crate::report::millis(started.elapsed());
            }
            if event.status != UploadStatus::Ok {
                report.events.push(event);
            }
        }
        if let Some(progress) = progress {
            progress.finish();
        }
        if entry.keys.is_empty() {
            entry.phase = Phase::Delivered;
            self.save(&entry)?;
            self.checkpoint(CommitPoint::Delivered)?;
            self.resolve_delivered(&entry.id)?;
            self.remove(&entry.id)?;
            report.succeeded.push(entry.id);
        } else {
            self.save(&entry)?;
            report.failed.push(entry.id);
        }
        Ok(())
    }
}

fn secure_dir(path: &Path) -> io::Result<()> {
    secure_dir_with(path, &|path, mode| std::fs::set_permissions(path, mode))
}

fn secure_dir_with(
    path: &Path,
    chmod: &dyn Fn(&Path, std::fs::Permissions) -> io::Result<()>,
) -> io::Result<()> {
    std::fs::DirBuilder::new().recursive(true).mode(0o700).create(path)?;
    let metadata = std::fs::symlink_metadata(path)?;
    if !metadata.is_dir() || metadata.uid() != rustix::process::geteuid().as_raw() {
        return Err(io::Error::other("unsafe queue directory ownership"));
    }
    if metadata.permissions().mode() & 0o077 != 0 {
        chmod(path, std::fs::Permissions::from_mode(metadata.permissions().mode() & 0o700))?;
    }
    Ok(())
}

fn digest_file(path: &Path) -> io::Result<(u64, String)> {
    let mut file = std::fs::File::open(path)?;
    let mut hash = Sha256::new();
    let mut count = 0u64;
    let mut buffer = [0; 64 * 1024];
    loop {
        let n = file.read(&mut buffer)?;
        if n == 0 {
            break;
        }
        count += n as u64;
        hash.update(&buffer[..n]);
    }
    Ok((count, hex::encode(hash.finalize())))
}

/// Copy only on EXDEV, verify and sync, retaining the original until promotion.
fn move_into(from: &Path, to: &Path) -> io::Result<bool> {
    move_into_with(&|from, to| std::fs::rename(from, to), from, to)
}
fn move_into_with(
    rename: &dyn Fn(&Path, &Path) -> io::Result<()>,
    from: &Path,
    to: &Path,
) -> io::Result<bool> {
    match rename(from, to) {
        Ok(()) => Ok(false),
        Err(e) if e.kind() == io::ErrorKind::CrossesDevices => {
            copy_verified(from, to, &digest_file)?;
            Ok(true)
        }
        Err(e) => Err(e),
    }
}
fn copy_verified(
    from: &Path,
    to: &Path,
    digest: &dyn Fn(&Path) -> io::Result<(u64, String)>,
) -> io::Result<()> {
    std::fs::copy(from, to)?;
    std::fs::File::open(to)?.sync_all()?;
    if digest(from)? != digest(to)? {
        return Err(io::Error::other("copied payload differs"));
    }
    Ok(())
}

async fn verify_stream(
    reader: &mut (dyn tokio::io::AsyncRead + Unpin + Send),
    expected: u64,
    expected_hash: &str,
) -> Result<(), &'static str> {
    let mut hash = Sha256::new();
    let mut bytes = 0u64;
    let mut buffer = vec![0; 64 * 1024];
    loop {
        tokio::task::yield_now().await; // Bound cancellation latency even for an always-ready reader.
        let n = reader.read(&mut buffer).await.map_err(|_| "unreadable_payload")?;
        if n == 0 {
            break;
        }
        bytes += n as u64;
        if bytes > expected {
            return Err("size_mismatch");
        }
        hash.update(&buffer[..n]);
    }
    if bytes != expected || hex::encode(hash.finalize()) != expected_hash {
        return Err("hash_mismatch");
    }
    Ok(())
}

fn remove_if_present(path: &Path) -> io::Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(e) if e.kind() == io::ErrorKind::NotFound => Ok(()),
        Err(e) => Err(e),
    }
}

#[cfg(test)]
mod tests;
