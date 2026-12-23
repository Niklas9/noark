//! `noark run`: replay the spool, then dump and upload every due source.

use std::io::Write;
use std::time::{Duration, Instant};

use jiff::Timestamp;

use super::{prepare_dirs, select_sources};
use crate::artifact::{ArtifactDescriptor, Compression};
use crate::clock::{Clock, key_timestamp};
use crate::config::Config;
use crate::exit::ExitCode;
use crate::lock::RunLock;
use crate::manifest;
use crate::pipeline::{self, PipelineError};
use crate::report::{
    ReplaySummary, RunReport, SCHEMA_VERSION, SourceReport, SourceStatus, UploadReport, UploadStatus, millis,
};
use crate::result::{ActiveRun, InvocationResult, Reason, ReportDelivery};
use crate::sources::{self, RunContext, Source};
use crate::spool::Spool;
use crate::state::State;
use crate::storage::{ObjectMetadata, Storage};
use crate::tier::{Tier, due_tiers, manifest_key, object_key, report_key};

#[derive(Debug, thiserror::Error)]
enum RunError {
    #[error("{0}")]
    Disk(#[from] crate::disk::DiskError),
    #[error("{0}")]
    Pipeline(#[from] PipelineError),
    #[error("timed out after {0:?} (noark.upload_timeout)")]
    Timeout(Duration),
    #[error("cannot spool artifact: {0}")]
    Spool(std::io::Error),
}

impl RunError {
    fn disk_reason(&self) -> Option<crate::disk::DiskReason> {
        match self {
            Self::Disk(error) => Some(error.reason),
            Self::Pipeline(PipelineError::Io(error))
            | Self::Pipeline(PipelineError::Source(sources::SourceError::Io(error))) => {
                error.get_ref().and_then(|e| e.downcast_ref::<crate::disk::DiskError>()).map(|e| e.reason)
            }
            _ => None,
        }
    }
}

/// What happened to one source.
#[derive(Debug)]
enum Outcome {
    /// Every due tier is in the bucket.
    Uploaded,
    Quarantined,
    /// Some tiers failed; the artifact waits in the spool.
    Spooled,
}

struct DeliveryOutcome {
    status: ReportDelivery,
    local_failure: bool,
}

/// Dump `source` once and PUT the artifact to every due tier within the
/// configured time budget. Leftover tiers go to the spool. Sizes and timings
/// are recorded in `report` as they become known, so a failure half way
/// still reports what was measured.
#[allow(clippy::too_many_arguments)]
async fn backup_source(
    config: &Config,
    source: &dyn Source,
    due: &[Tier],
    clock: &dyn Clock,
    run_id: &str,
    ctx: &RunContext,
    storage: &dyn Storage,
    spool: &Spool,
    report: &mut SourceReport,
    state: &mut State,
    budget: Option<crate::disk::WriteBudget>,
) -> Result<Outcome, RunError> {
    let time_budget = config.noark.upload_timeout.to_std();
    let deadline = tokio::time::Instant::now() + time_budget;
    let name = source.name();
    let level = config.noark.zstd_level;

    let stage = spool.begin().map_err(RunError::Spool)?;
    let dump_started = Instant::now();
    let mut production =
        Box::pin(pipeline::produce_with_budget(source, ctx, level, &config.encryption, stage.path(), budget));
    let produced = tokio::time::timeout_at(deadline, &mut production).await;
    ctx.control.cancel();
    drop(production);
    ctx.control.wait().await;
    let dump_ms = millis(dump_started.elapsed());
    report.dump_compress_ms = Some(dump_ms);
    let artifact = produced.map_err(|_| RunError::Timeout(time_budget))??;
    let descriptor = ArtifactDescriptor {
        artifact_id: format!("{run_id}/{name}"),
        run_id: run_id.into(),
        host: config.host().into(),
        source: name.into(),
        source_type: source.kind(),
        captured_at: report.started_at,
        bytes_uncompressed: artifact.bytes_uncompressed,
        bytes_compressed: artifact.bytes_compressed,
        bytes_stored: artifact.bytes_stored,
        sha256: artifact.sha256.clone(),
        compression: Compression { method: "zstd".into(), level },
        encrypted: true,
        encryption: Some(artifact.encryption.clone()),
        tool: artifact.tool_version.clone(),
        extension: artifact.extension.clone(),
    };
    report.artifact = Some(descriptor.clone());

    let metadata = ObjectMetadata::for_backup(
        source.kind(),
        name,
        config.host(),
        &artifact.sha256,
        artifact.bytes_uncompressed,
        artifact.tool_version.as_deref(),
    )
    .with("noark-compression", format!("zstd-{level}"))
    .with("noark-bytes-compressed", artifact.bytes_compressed.to_string())
    .with("noark-bytes-stored", artifact.bytes_stored.to_string())
    .with("noark-encryption", "age")
    .with("noark-dump-ms", dump_ms.to_string())
    .with("noark-started-at", report.started_at.to_string())
    .with("noark-recipients", artifact.encryption.recipients.join(","));

    let keys: Vec<String> =
        due.iter().map(|t| object_key(*t, config.host(), name, run_id, &artifact.extension)).collect();
    let entry = spool
        .promote(stage, &artifact.path, name, keys, metadata, report.started_at, Some(descriptor))
        .map_err(RunError::Spool)?;
    let delivered = spool
        .deliver(entry, storage, clock, state, &State::path_in(&config.noark.state_dir), deadline, false)
        .await
        .map_err(RunError::Spool)?;
    report.uploads = delivered
        .events
        .iter()
        .map(|event| UploadReport {
            tier: due
                .iter()
                .copied()
                .find(|t| event.key.starts_with(&format!("{t}/")))
                .expect("known destination"),
            key: event.key.clone(),
            status: event.status,
            duration_ms: event.duration_ms,
            error: event.reason.clone().or_else(|| match event.status {
                UploadStatus::Failed => Some("upload_failed".into()),
                UploadStatus::TimedOut => Some("upload_timeout".into()),
                _ => None,
            }),
        })
        .collect();
    report.upload_ms = Some(report.uploads.iter().map(|u| u.duration_ms).sum());
    if !delivered.quarantined.is_empty() {
        return Ok(Outcome::Quarantined);
    }
    if !delivered.failed.is_empty() {
        tracing::warn!(source = name, "spooled for the next run");
        return Ok(Outcome::Spooled);
    }
    Ok(Outcome::Uploaded)
}

/// Upload the run report, or spool it when the bucket cannot be reached so it
/// still arrives with the next run. Returns the run's final exit code: a
/// report that had to be spooled is a spooled upload. Its immutable contents
/// describe work before delivery, not their own delivery outcome.
async fn deliver_report(
    config: &Config,
    report: &RunReport,
    clock: &dyn Clock,
    storage: &dyn Storage,
    spool: &Spool,
    try_upload: bool,
    state: &mut State,
) -> DeliveryOutcome {
    let key = report_key(config.host(), &report.run_id);
    let metadata =
        ObjectMetadata::new().with("noark-version", crate::VERSION).with("noark-host", config.host());
    let result = async {
        let bytes = report.to_json();
        spool.control_capacity(bytes.len())?;
        crate::disk::RawWatch {
            probe: spool.disk_probe.clone(),
            path: config.noark.temp_dir.clone(),
            floor: config.disk.min_free_bytes.0,
        }
        .check(bytes.len() as u64)
        .map_err(crate::disk::DiskError::into_io)?;
        let mut file = tempfile::NamedTempFile::new_in(&config.noark.temp_dir)?;
        file.write_all(bytes.as_bytes())?;
        let entry = spool.add(file.path(), REPORT_SPOOL_NAME, vec![key.clone()], metadata, clock.now())?;
        if !try_upload {
            return Ok::<_, std::io::Error>(DeliveryOutcome {
                status: ReportDelivery::Spooled,
                local_failure: false,
            });
        }
        let mut result = crate::spool::ReplayReport::default();
        let delivered = spool
            .deliver_into(
                entry,
                storage,
                clock,
                state,
                &State::path_in(&config.noark.state_dir),
                tokio::time::Instant::now() + config.noark.upload_timeout.to_std(),
                false,
                &mut result,
            )
            .await;
        let uploaded = result.events.iter().any(|e| e.status == UploadStatus::Ok);
        Ok(DeliveryOutcome {
            status: if uploaded { ReportDelivery::Uploaded } else { ReportDelivery::Spooled },
            local_failure: delivered.is_err() || !result.quarantined.is_empty(),
        })
    }
    .await;
    match result {
        Ok(delivery) => delivery,
        Err(_) => {
            // Promotion may have committed before a later directory sync failed.
            let preserved = spool.snapshot().ok().and_then(|snapshot| {
                snapshot.records.into_iter().find(|record| {
                    record.problem.is_none()
                        && (record.class == crate::spool::scan::Class::Pending
                            || record.class == crate::spool::scan::Class::Staging)
                        && record.entry.as_ref().is_some_and(|entry| {
                            entry.source == REPORT_SPOOL_NAME && entry.keys == [key.clone()]
                        })
                })
            });
            let preserved = match preserved {
                Some(record) => spool
                    .verify_entry(
                        record.entry.as_ref().expect("matching report"),
                        &record.path.join("payload"),
                    )
                    .await
                    .is_ok(),
                None => false,
            };
            tracing::error!(preserved, "run report queue operation failed");
            DeliveryOutcome {
                status: if preserved { ReportDelivery::Spooled } else { ReportDelivery::Lost },
                local_failure: true,
            }
        }
    }
}

/// Spool entries of run reports use this in place of a source name. It cannot
/// collide with a real source: underscores are not allowed in source names.
const REPORT_SPOOL_NAME: &str = "run_report";

/// The real thing. Returns the exit code; `Err` means an unexpected I/O or
/// config problem that maps to exit code 1.
pub async fn run(
    config: &Config,
    only: &[String],
    clock: &dyn Clock,
    storage: &dyn Storage,
) -> anyhow::Result<ExitCode> {
    run_with_id(config, only, clock, storage, crate::clock::run_id).await
}

async fn run_with_id(
    config: &Config,
    only: &[String],
    clock: &dyn Clock,
    storage: &dyn Storage,
    new_id: impl FnOnce(Timestamp) -> std::io::Result<String>,
) -> anyhow::Result<ExitCode> {
    Ok(run_result_with_id(config, only, clock, storage, new_id).await?.code())
}

pub async fn run_result(
    config: &Config,
    only: &[String],
    clock: &dyn Clock,
    storage: &dyn Storage,
) -> anyhow::Result<InvocationResult> {
    run_result_with_id(config, only, clock, storage, crate::clock::run_id).await
}

async fn run_result_with_id(
    config: &Config,
    only: &[String],
    clock: &dyn Clock,
    storage: &dyn Storage,
    new_id: impl FnOnce(Timestamp) -> std::io::Result<String>,
) -> anyhow::Result<InvocationResult> {
    select_sources(config, only)?;
    prepare_dirs(config)?;
    let state_dir = &config.noark.state_dir;
    let Some(_lock) = RunLock::try_acquire(&RunLock::path_in(state_dir))? else {
        tracing::warn!("another noark run is in progress; exiting");
        return Ok(InvocationResult::early(ExitCode::SkippedLocked, Reason::SkippedLocked));
    };
    let run_started = Instant::now();
    let now = clock.now();
    let run_id = new_id(now)?;
    let active = ActiveRun {
        schema_version: 1,
        run_id: run_id.clone(),
        started_at: now,
        only: only.to_vec(),
        progress: None,
    };
    let active_json = serde_json::to_vec(&active).expect("active run serializes");
    let progress = std::sync::Arc::new(crate::progress::Progress::new(&run_id, storage.traffic()));
    let spool = Spool::configured(config).with_progress(progress.clone());
    let work = match spool.control_capacity(active_json.len()).and_then(|()| {
        crate::durable::replace(&state_dir.join(crate::result::ACTIVE_FILE_NAME), &active_json)
    }) {
        Ok(()) => {
            let owned = run_owned(config, only, clock, storage, now, &run_id, run_started, &spool);
            match &config.noark.progress_interval {
                // The observer only stops at its sleep, never part-way through a record write.
                Some(interval) => tokio::select! {
                    work = owned => work,
                    never = progress.observe(interval.to_std(), clock, &spool, &active, state_dir) => match never {},
                },
                None => owned.await,
            }
        }
        Err(e) => Err(e.into()),
    };
    let mut result = match work {
        Ok((report, delivery)) => {
            let mut result = InvocationResult::completed(report, delivery.status);
            if delivery.local_failure {
                result.exit_code = 1;
                result.reasons.push(Reason::LocalQueueFailure);
            }
            result
        }
        Err(_) => {
            tracing::error!("run failed during local state or result persistence");
            let mut result = InvocationResult::early(ExitCode::Config, Reason::SetupFailed);
            result.run_id = Some(run_id);
            result
        }
    };
    result.save(state_dir, &spool);
    Ok(result)
}

#[allow(clippy::too_many_arguments)]
async fn run_owned(
    config: &Config,
    only: &[String],
    clock: &dyn Clock,
    storage: &dyn Storage,
    now: Timestamp,
    run_id: &str,
    run_started: Instant,
    spool: &Spool,
) -> anyhow::Result<(RunReport, DeliveryOutcome)> {
    let selected = select_sources(config, only)?;
    let state_dir = &config.noark.state_dir;
    let state_path = State::path_in(state_dir);
    let mut state = State::load(&state_path)?;
    spool.save_state(&state, &state_path)?;
    let mut exit = ExitCode::Success;

    let replay_started = Instant::now();
    let replay = spool.replay_with_state(storage, clock, &mut state, &state_path).await?;
    let replay_summary = ReplaySummary {
        uploaded: replay.succeeded.len(),
        failed: replay.failed.len(),
        abandoned: replay.abandoned.len(),
        duration_ms: millis(replay_started.elapsed()),
        quarantined: replay.quarantined.len(),
        events: replay.events.clone(),
    };
    if !(replay.succeeded.is_empty() && replay.failed.is_empty() && replay.abandoned.is_empty()) {
        tracing::info!(
            succeeded = replay.succeeded.len(),
            failed = replay.failed.len(),
            abandoned = replay.abandoned.len(),
            "spool replay"
        );
    }
    if !replay.failed.is_empty() {
        exit = exit.worst(ExitCode::UploadSpooled);
    }
    let mut touched_bucket = replay.events.iter().any(|e| e.status == UploadStatus::Ok);
    let mut upload_failed = !replay.failed.is_empty();

    let mut source_reports = Vec::new();
    for cfg in selected {
        let source = sources::build(cfg);
        let name = source.name();
        let due = due_tiers(&config.tiers, now, &state.source(name));
        let mut report = SourceReport::new(name, source.kind(), &due, clock.now());
        if due.is_empty() {
            tracing::info!(source = name, "nothing due");
            source_reports.push(report);
            continue;
        }
        tracing::info!(source = name, tiers = ?due, "backing up");
        let source_started = Instant::now();
        state.sources.entry(name.into()).or_default().last_attempt = Some(report.started_at);
        spool.save_state(&state, &state_path)?;
        let admission = crate::disk::admit_source(config, cfg, &state.source(name), spool);
        let outcome = match admission {
            Ok(admission) => {
                let ctx = RunContext {
                    temp_dir: config.noark.temp_dir.clone(),
                    control: sources::control::Control::new(admission.raw),
                    zstd_threads: config.noark.zstd_threads,
                    produced: spool.progress().map_or_else(Default::default, |progress| {
                        progress.begin_dump(name, &format!("{run_id}/{name}"))
                    }),
                };
                backup_source(
                    config,
                    source.as_ref(),
                    &due,
                    clock,
                    run_id,
                    &ctx,
                    storage,
                    spool,
                    &mut report,
                    &mut state,
                    admission.output,
                )
                .await
            }
            Err(error) => Err(RunError::Disk(error)),
        };
        if let Some(progress) = spool.progress() {
            progress.finish();
        }
        report.duration_ms = millis(source_started.elapsed());
        touched_bucket |= report.uploads.iter().any(|u| u.status == UploadStatus::Ok);
        upload_failed |= report.uploads.iter().any(|u| u.status != UploadStatus::Ok);
        match outcome {
            Ok(Outcome::Uploaded) => {
                report.status = SourceStatus::Uploaded;
            }
            Ok(Outcome::Spooled) => {
                report.status = SourceStatus::Spooled;
                exit = exit.worst(ExitCode::UploadSpooled);
            }
            Ok(Outcome::Quarantined) => {
                report.fail(&"artifact quarantined");
                exit = exit.worst(ExitCode::Incident);
            }
            Err(RunError::Spool(e)) => return Err(e.into()),
            Err(e) => {
                report.disk_failure = e.disk_reason();
                tracing::error!(source = name, error = %e, "source failed");
                report.fail(&e);
                exit = exit.worst(ExitCode::SourceFailed);
            }
        }
        source_reports.push(report);
    }

    let mut manifest_uploaded = None;
    if touched_bucket {
        let manifest = manifest::build(config, &state, now);
        let metadata =
            ObjectMetadata::new().with("noark-version", crate::VERSION).with("noark-host", config.host());
        match storage
            .put_bytes(&manifest_key(config.host()), &metadata, manifest.to_json().into_bytes())
            .await
        {
            Ok(()) => {
                tracing::info!(key = manifest_key(config.host()), "manifest uploaded");
                manifest_uploaded = Some(true);
            }
            Err(e) => {
                tracing::error!(error = %e, "manifest upload failed");
                manifest_uploaded = Some(false);
                upload_failed = true;
                exit = exit.worst(ExitCode::UploadSpooled);
            }
        }
    }

    // When uploads failed and nothing got through, the bucket is evidently
    // unreachable: spool the report right away instead of sitting through
    // another full retry cycle.
    let try_upload = touched_bucket || !upload_failed;
    let incidents = spool.incidents()?;
    if incidents.unresolved() > 0 {
        exit = exit.worst(ExitCode::Incident);
    }
    let report = RunReport {
        schema_version: SCHEMA_VERSION,
        noark_version: crate::VERSION.to_string(),
        host: config.host().to_string(),
        run_id: run_id.into(),
        schedule_timezone: config.noark.schedule_timezone.clone(),
        schedule: config.noark.schedule.clone(),
        started_at: now,
        finished_at: clock.now(),
        duration_ms: millis(run_started.elapsed()),
        work_exit_code: exit.code(),
        work_outcome: exit.into(),
        only: only.to_vec(),
        spool_replay: replay_summary,
        manifest_uploaded,
        sources: source_reports,
        incidents: incidents.records,
    };
    let work_json = report.to_json();
    spool.control_capacity(work_json.len())?;
    crate::durable::replace(&state_dir.join("last-work-report.json"), work_json.as_bytes())?;
    let delivery = deliver_report(config, &report, clock, storage, spool, try_upload, &mut state).await;
    Ok((report, delivery))
}

/// `noark run --dry-run`: preflight every selected source and print the keys
/// that a real run would write, without dumping or uploading.
pub async fn dry_run(
    config: &Config,
    only: &[String],
    clock: &dyn Clock,
    out: &mut dyn Write,
) -> anyhow::Result<ExitCode> {
    let selected = select_sources(config, only)?;
    let now = clock.now();
    let state = State::load(&State::path_in(&config.noark.state_dir))?;
    let mut exit = ExitCode::Success;
    writeln!(out, "dry run at {now} for host {}", config.host())?;
    let preview_id = format!("{}-PREVIEW", key_timestamp(now));
    writeln!(out, "preview run ID: {preview_id}; a real run generates its own random suffix")?;
    crate::encryption::describe(&config.encryption, out)?;
    for cfg in selected {
        let source = sources::build(cfg);
        let name = source.name();
        match source.preflight().await {
            Ok(report) => {
                let tool = report.tool_version.as_deref().unwrap_or("builtin");
                writeln!(out, "{name} ({}): ok [{tool}] {}", source.kind(), report.notes.join("; "))?;
            }
            Err(e) => {
                writeln!(out, "{name} ({}): FAILED: {e}", source.kind())?;
                exit = ExitCode::SourceFailed;
            }
        }
        let due = due_tiers(&config.tiers, now, &state.source(name));
        if due.is_empty() {
            writeln!(out, "  nothing due")?;
        }
        for tier in due {
            writeln!(
                out,
                "  would write {}",
                object_key(
                    tier,
                    config.host(),
                    name,
                    &preview_id,
                    &crate::encryption::extension(source.extension())
                )
            )?;
        }
    }
    Ok(exit)
}

#[cfg(test)]
mod tests;
