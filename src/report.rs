//! The run report: one small JSON document per `noark run`, uploaded to
//! `runs/{host}/{run_id}.json`.
//!
//! Unlike the manifest (overwritten, "what should exist"), reports are
//! add-only history ("what happened"): when the run started and ended, how
//! long dumping and uploading took, how large each artifact was before and
//! after compression, and what failed. An observer can list the prefix and
//! read them without any access to the host.
//!
//! The schema is documented in `docs/run-report.md`. Additive changes keep
//! [`SCHEMA_VERSION`]; renaming or removing a field bumps it.

use std::time::Duration;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::artifact::ArtifactDescriptor;
use crate::exit::ExitCode;
use crate::sources::SourceKind;
use crate::tier::Tier;

/// Version of the report schema.
pub const SCHEMA_VERSION: u32 = 2;
/// Error messages are cut to this many characters; tools can be verbose on stderr.
pub const MAX_ERROR_CHARS: usize = 500;

/// Everything that happened in one run.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct RunReport {
    pub schema_version: u32,
    pub noark_version: String,
    pub host: String,
    /// UTC timestamp plus a random suffix, shared by this run's object keys.
    pub run_id: String,
    /// Cron expression from the config, so delay can be measured against it.
    pub schedule: String,
    pub schedule_timezone: String,
    pub started_at: Timestamp,
    pub finished_at: Timestamp,
    /// Wall-clock duration of the whole run, measured with a monotonic clock.
    pub duration_ms: u64,
    /// Outcome before delivery of this report; delivery can change the process exit.
    pub work_exit_code: u8,
    pub work_outcome: RunStatus,
    /// `--only` filter of this run; empty means every source.
    pub only: Vec<String>,
    pub spool_replay: ReplaySummary,
    /// `null` when the run had no reason to write a manifest.
    pub manifest_uploaded: Option<bool>,
    pub sources: Vec<SourceReport>,
    #[serde(default)]
    pub incidents: Vec<crate::spool::incidents::Incident>,
}

/// Work outcome before delivery of the report itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum RunStatus {
    Success,
    SourceFailed,
    UploadSpooled,
    Incident,
}

impl From<ExitCode> for RunStatus {
    fn from(code: ExitCode) -> Self {
        match code {
            ExitCode::SourceFailed => RunStatus::SourceFailed,
            ExitCode::UploadSpooled => RunStatus::UploadSpooled,
            ExitCode::Incident => RunStatus::Incident,
            // `Config` never reaches a report: such runs end before one exists.
            ExitCode::Success | ExitCode::Config | ExitCode::SkippedLocked => RunStatus::Success,
        }
    }
}

/// Uploads left over from earlier runs that this run retried first.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
pub struct ReplaySummary {
    pub uploaded: usize,
    pub failed: usize,
    pub abandoned: usize,
    pub duration_ms: u64,
    #[serde(default)]
    pub quarantined: usize,
    #[serde(default)]
    pub events: Vec<crate::spool::ReplayEvent>,
}

/// What happened to one source.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct SourceReport {
    pub name: String,
    #[serde(rename = "type")]
    pub kind: SourceKind,
    pub status: SourceStatus,
    /// Present when `status` is `failed`.
    pub error: Option<String>,
    #[serde(default)]
    pub disk_failure: Option<crate::disk::DiskReason>,
    /// Tiers that were due in this run.
    pub tiers: Vec<Tier>,
    pub started_at: Timestamp,
    pub duration_ms: u64,
    /// Dumping and compressing are one streaming pipeline, so they are timed together.
    pub dump_compress_ms: Option<u64>,
    /// Sum of all upload attempts of this source.
    pub upload_ms: Option<u64>,
    /// Present only after successful production and all stream finalizers.
    pub artifact: Option<ArtifactDescriptor>,
    pub uploads: Vec<UploadReport>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SourceStatus {
    /// Every due tier is in the bucket.
    Uploaded,
    /// The dump succeeded but at least one upload did not; the artifact waits in the spool.
    Spooled,
    /// No artifact was produced (or it could not be spooled); see `error`.
    Failed,
    /// No tier was due, nothing was done.
    NotDue,
}

/// One PUT of the artifact under one tier prefix.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct UploadReport {
    pub tier: Tier,
    pub key: String,
    pub status: UploadStatus,
    pub duration_ms: u64,
    pub error: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum UploadStatus {
    Ok,
    Failed,
    TimedOut,
    /// An earlier upload of this source failed, so this one went straight to the spool.
    NotAttempted,
}

impl SourceReport {
    /// A report with nothing measured yet.
    pub fn new(name: &str, kind: SourceKind, tiers: &[Tier], started_at: Timestamp) -> Self {
        SourceReport {
            name: name.to_string(),
            kind,
            status: SourceStatus::NotDue,
            error: None,
            disk_failure: None,
            tiers: tiers.to_vec(),
            started_at,
            duration_ms: 0,
            dump_compress_ms: None,
            upload_ms: None,
            artifact: None,
            uploads: Vec::new(),
        }
    }

    /// Mark the source as failed with a (truncated) message.
    pub fn fail(&mut self, error: &dyn std::fmt::Display) {
        self.status = SourceStatus::Failed;
        self.error = Some(truncate(&error.to_string()));
    }
}

impl RunReport {
    /// Pretty JSON with a trailing newline.
    pub fn to_json(&self) -> String {
        let mut json = serde_json::to_string_pretty(self).expect("report is serialisable");
        json.push('\n');
        json
    }
}

/// Whole milliseconds, saturating.
pub fn millis(d: Duration) -> u64 {
    u64::try_from(d.as_millis()).unwrap_or(u64::MAX)
}

/// Cut a message to [`MAX_ERROR_CHARS`] characters.
pub fn truncate(message: &str) -> String {
    if message.chars().count() <= MAX_ERROR_CHARS {
        return message.to_string();
    }
    let mut cut: String = message.chars().take(MAX_ERROR_CHARS).collect();
    cut.push('…');
    cut
}

#[cfg(test)]
mod tests;
