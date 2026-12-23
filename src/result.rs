//! Final invocation results are distinct from immutable remote work reports.

use std::path::Path;

use serde::{Deserialize, Serialize};

use crate::exit::ExitCode;
use crate::report::{RunReport, SourceStatus};

pub const FILE_NAME: &str = "last-result.json";
pub const ACTIVE_FILE_NAME: &str = "active-run.json";
pub const SCHEMA_VERSION: u32 = 1;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum WorkOutcome {
    Completed,
    NotDue,
    SkippedLocked,
    Failed,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ReportDelivery {
    Uploaded,
    Spooled,
    Lost,
    NotAttempted,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Reason {
    SetupFailed,
    SourceFailed,
    UploadPending,
    ManifestPending,
    ReportPending,
    ReportLost,
    SkippedLocked,
    LocalIncident,
    LocalResultUnsaved,
    LocalQueueFailure,
    DiskSafeguard,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct ActiveRun {
    pub schema_version: u32,
    pub run_id: String,
    pub started_at: jiff::Timestamp,
    pub only: Vec<String>,
    /// Latest best-effort sample from the owner; absent until the first one.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub progress: Option<crate::progress::Snapshot>,
}

#[derive(Debug, Clone, Serialize, Deserialize)]
pub struct InvocationResult {
    pub schema_version: u32,
    pub run_id: Option<String>,
    pub work_outcome: WorkOutcome,
    pub exit_code: u8,
    pub reasons: Vec<Reason>,
    pub backup_complete: bool,
    pub full_backup_complete: bool,
    pub report_delivery: ReportDelivery,
    pub local_result_saved: bool,
    pub work: Option<RunReport>,
}

impl InvocationResult {
    pub fn early(code: ExitCode, reason: Reason) -> Self {
        Self {
            schema_version: SCHEMA_VERSION,
            run_id: None,
            work_outcome: if code == ExitCode::SkippedLocked {
                WorkOutcome::SkippedLocked
            } else {
                WorkOutcome::Failed
            },
            exit_code: code.code(),
            reasons: vec![reason],
            backup_complete: false,
            full_backup_complete: false,
            report_delivery: ReportDelivery::NotAttempted,
            local_result_saved: false,
            work: None,
        }
    }

    pub fn completed(work: RunReport, delivery: ReportDelivery) -> Self {
        let fresh = work.sources.iter().any(|s| s.status != SourceStatus::NotDue);
        let backup_complete = fresh
            && work.sources.iter().all(|s| matches!(s.status, SourceStatus::Uploaded | SourceStatus::NotDue));
        let mut code = ExitCode::Success;
        let mut reasons = Vec::new();
        if work.sources.iter().any(|source| source.disk_failure.is_some()) {
            reasons.push(Reason::DiskSafeguard);
        }
        if work.sources.iter().any(|s| s.status == SourceStatus::Failed) {
            code = code.worst(ExitCode::SourceFailed);
            reasons.push(Reason::SourceFailed);
        }
        if work.sources.iter().any(|s| s.status == SourceStatus::Spooled) || work.spool_replay.failed > 0 {
            code = code.worst(ExitCode::UploadSpooled);
            reasons.push(Reason::UploadPending);
        }
        if work.spool_replay.abandoned > 0 || work.work_exit_code == ExitCode::Incident.code() {
            code = code.worst(ExitCode::Incident);
            reasons.push(Reason::LocalIncident);
        }
        if work.manifest_uploaded == Some(false) {
            code = code.worst(ExitCode::UploadSpooled);
            reasons.push(Reason::ManifestPending);
        }
        match delivery {
            ReportDelivery::Spooled => {
                code = code.worst(ExitCode::UploadSpooled);
                reasons.push(Reason::ReportPending);
            }
            ReportDelivery::Lost => {
                code = code.worst(ExitCode::Config);
                reasons.push(Reason::ReportLost);
            }
            ReportDelivery::Uploaded | ReportDelivery::NotAttempted => {}
        }
        let work_outcome = if work.work_exit_code != 0 {
            WorkOutcome::Failed
        } else if fresh {
            WorkOutcome::Completed
        } else {
            WorkOutcome::NotDue
        };
        Self {
            schema_version: SCHEMA_VERSION,
            run_id: Some(work.run_id.clone()),
            work_outcome,
            exit_code: code.code(),
            reasons,
            backup_complete,
            full_backup_complete: backup_complete && work.only.is_empty(),
            report_delivery: delivery,
            local_result_saved: false,
            work: Some(work),
        }
    }

    pub fn save(&mut self, state_dir: &Path, spool: &crate::spool::Spool) {
        self.local_result_saved = true;
        let json = serde_json::to_vec_pretty(self).expect("result serializes");
        let capacity = spool.control_capacity(json.len());
        if capacity.and_then(|()| crate::durable::replace(&state_dir.join(FILE_NAME), &json)).is_err() {
            self.local_result_saved = false;
            self.exit_code = ExitCode::Config.code();
            self.reasons.push(Reason::LocalResultUnsaved);
            tracing::error!("cannot save final invocation result");
        } else if std::fs::remove_file(state_dir.join(ACTIVE_FILE_NAME)).is_err() {
            tracing::warn!("active marker remains; finalized result is saved");
        }
    }

    pub fn code(&self) -> ExitCode {
        match self.exit_code {
            0 => ExitCode::Success,
            2 => ExitCode::SourceFailed,
            3 => ExitCode::UploadSpooled,
            4 => ExitCode::SkippedLocked,
            5 => ExitCode::Incident,
            _ => ExitCode::Config,
        }
    }
}

#[cfg(test)]
mod tests;
