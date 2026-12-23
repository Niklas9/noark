//! Bounded, best-effort local observation. No remote or source dependencies.

use std::collections::BTreeMap;
use std::io::{self, Write};
use std::path::Path;

use jiff::Timestamp;
use serde::Serialize;

use crate::clock::Clock;
use crate::config::Config;
use crate::exit::ExitCode;
use crate::lock::RunLock;
use crate::result::{ActiveRun, InvocationResult};
use crate::spool::{Spool, incidents::Incidents, scan::Class};
use crate::state::{State, TierUpload};
use crate::tier::{Tier, due_tiers};

#[derive(Debug, Serialize)]
pub struct Status {
    pub schema_version: u32,
    pub observed_at: Timestamp,
    pub host: String,
    pub state_schema_version: Option<u32>,
    pub report_schema_version: u32,
    pub snapshot_consistency: &'static str,
    pub running: Option<bool>,
    pub active_run: Option<ActiveRun>,
    pub stale_active_marker: Option<bool>,
    pub last_result: Option<InvocationResult>,
    pub never_run: bool,
    pub attention_required: bool,
    pub remote_health: &'static str,
    pub schedule: String,
    pub schedule_timezone: String,
    pub next_scheduled_at: Option<Timestamp>,
    pub sources: Vec<SourceStatus>,
    pub queue: QueueStatus,
    pub capacity: crate::disk::CapacityStatus,
}

#[derive(Debug, Serialize)]
pub struct SourceStatus {
    pub name: String,
    pub last_attempt: Option<Timestamp>,
    pub clock_anomaly: bool,
    pub tiers: BTreeMap<String, TierStatus>,
    pub due_now: Vec<Tier>,
    pub due_at_next_attempt: Option<Vec<Tier>>,
}

#[derive(Debug, Serialize)]
pub struct TierStatus {
    pub last_upload: Option<TierUpload>,
    pub capture_age_seconds: Option<i64>,
    pub clock_anomaly: bool,
}

#[derive(Debug, Default, Serialize)]
pub struct QueueStatus {
    pub entries: usize,
    pub bytes: u64,
    pub pending: usize,
    pub staging: usize,
    pub quarantine: usize,
    pub orphans: usize,
    pub reports: usize,
    pub malformed: usize,
    pub policy_actions: BTreeMap<String, usize>,
    pub oldest_pending_created_at: Option<Timestamp>,
    pub oldest_known_pending_capture_at: Option<Timestamp>,
    pub truncated: bool,
    pub accounting_complete: bool,
    pub incidents: Incidents,
}

fn read_versioned(path: &Path, version: u32) -> anyhow::Result<Option<serde_json::Value>> {
    let bytes = match crate::durable::read(path) {
        Ok(bytes) => bytes,
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(_) => anyhow::bail!("cannot read local status record"),
    };
    let json: serde_json::Value =
        serde_json::from_slice(&bytes).map_err(|_| anyhow::anyhow!("invalid local status record"))?;
    anyhow::ensure!(
        json.get("schema_version").is_some_and(|v| v == version),
        "unsupported local status schema"
    );
    Ok(Some(json))
}

/// Mirrors the installed cron evaluator's wall-clock/DST policy; no jobs are launched.
fn next_attempt(config: &Config, now: Timestamp) -> Option<Timestamp> {
    use croner::parser::{CronParser, Seconds};
    let cron =
        CronParser::builder().seconds(Seconds::Disallowed).build().parse(&config.noark.schedule).ok()?;
    let zone = jiff::tz::TimeZone::get(&config.noark.schedule_timezone).ok()?;
    cron.find_next_occurrence(&now.to_zoned(zone), false).ok().map(|time| time.timestamp())
}

pub fn observe(config: &Config, only: &[String], clock: &dyn Clock) -> anyhow::Result<Status> {
    let selected = super::select_sources(config, only)?;
    let now = clock.now();
    let (state, state_schema_version) = State::inspect(&State::path_in(&config.noark.state_dir))?;
    let running = RunLock::running(&RunLock::path_in(&config.noark.state_dir));
    let active_run: Option<ActiveRun> = read_versioned(
        &config.noark.state_dir.join(crate::result::ACTIVE_FILE_NAME),
        crate::result::SCHEMA_VERSION,
    )?
    .map(serde_json::from_value)
    .transpose()
    .map_err(|_| anyhow::anyhow!("invalid active run record"))?;
    let mut last_result: Option<InvocationResult> = read_versioned(
        &config.noark.state_dir.join(crate::result::FILE_NAME),
        crate::result::SCHEMA_VERSION,
    )?
    .map(serde_json::from_value)
    .transpose()
    .map_err(|_| anyhow::anyhow!("invalid final result record"))?;
    anyhow::ensure!(
        last_result
            .as_ref()
            .and_then(|r| r.work.as_ref())
            .is_none_or(|w| w.schema_version == crate::report::SCHEMA_VERSION),
        "unsupported work report schema"
    );
    // Historical writers included external diagnostics. Do not echo them from status.
    if let Some(work) = last_result.as_mut().and_then(|result| result.work.as_mut()) {
        for source in &mut work.sources {
            source.error =
                source.error.as_ref().map(|_| "source_failed; historical diagnostics omitted".into());
            for upload in &mut source.uploads {
                upload.error =
                    upload.error.as_ref().map(|_| "upload_failed; historical diagnostics omitted".into());
            }
        }
    }
    let stale_active_marker = running.map(|running| !running && active_run.is_some());
    let next_scheduled_at = next_attempt(config, now);
    let sources: Vec<_> = selected
        .into_iter()
        .map(|source| {
            let saved = state.source(source.name());
            let tiers: BTreeMap<_, _> = Tier::ALL
                .into_iter()
                .map(|tier| {
                    let last_upload = saved.uploads.get(tier.prefix()).cloned();
                    let capture = saved.tier(tier);
                    let clock_anomaly = capture.is_some_and(|at| at > now)
                        || last_upload.as_ref().and_then(|u| u.uploaded_at).is_some_and(|at| at > now);
                    let capture_age_seconds =
                        capture.filter(|&at| at <= now).map(|at| now.duration_since(at).as_secs());
                    (tier.prefix().into(), TierStatus { last_upload, capture_age_seconds, clock_anomaly })
                })
                .collect();
            SourceStatus {
                name: source.name().into(),
                last_attempt: saved.last_attempt,
                clock_anomaly: saved.last_attempt.is_some_and(|at| at > now)
                    || tiers.values().any(|t| t.clock_anomaly),
                due_now: due_tiers(&config.tiers, now, &saved),
                due_at_next_attempt: next_scheduled_at.map(|next| due_tiers(&config.tiers, next, &saved)),
                tiers,
            }
        })
        .collect();
    let spool = Spool::configured(config);
    let snapshot = spool.snapshot()?;
    let capacity = crate::disk::CapacityStatus::observe(config, &snapshot, &crate::disk::SystemDiskProbe);
    let mut queue = QueueStatus {
        entries: snapshot.records.len(),
        bytes: snapshot.bytes,
        truncated: snapshot.truncated,
        accounting_complete: snapshot.accounting_complete,
        incidents: spool.incidents()?,
        ..Default::default()
    };
    for record in snapshot.records {
        queue.malformed += usize::from(record.problem.is_some());
        match record.class {
            Class::Pending | Class::Legacy => queue.pending += 1,
            Class::Staging => queue.staging += 1,
            Class::Quarantine => queue.quarantine += 1,
            Class::Orphan => queue.orphans += 1,
        }
        if let Some(entry) = record.entry {
            queue.reports +=
                usize::from(entry.kind == crate::spool::EntryKind::RunReport || entry.source == "run_report");
            let action = if record.class == Class::Quarantine {
                "manual_review"
            } else {
                spool.ineligible(&entry, now).unwrap_or("retry")
            };
            *queue.policy_actions.entry(action.into()).or_default() += 1;
            if matches!(record.class, Class::Pending | Class::Legacy) {
                queue.oldest_pending_created_at = Some(
                    queue
                        .oldest_pending_created_at
                        .map_or(entry.created_at, |previous| previous.min(entry.created_at)),
                );
                if let Some(artifact) = entry.artifact {
                    queue.oldest_known_pending_capture_at = Some(
                        queue
                            .oldest_known_pending_capture_at
                            .map_or(artifact.captured_at, |previous| previous.min(artifact.captured_at)),
                    );
                }
            }
        }
    }
    let never_run = state.sources.is_empty() && last_result.is_none() && active_run.is_none();
    let attention_required = never_run
        || capacity.needs_attention()
        || stale_active_marker == Some(true)
        || running.is_none()
        || sources.iter().any(|s| s.clock_anomaly)
        || queue.incidents.unresolved() > 0
        || queue.pending > 0
        || queue.staging > 0
        || queue.quarantine > 0
        || next_scheduled_at.is_none()
        || queue.malformed > 0
        || queue.truncated
        || last_result.as_ref().is_some_and(|r| r.exit_code != 0);
    Ok(Status {
        schema_version: 1,
        observed_at: now,
        host: config.host().into(),
        state_schema_version,
        report_schema_version: crate::report::SCHEMA_VERSION,
        snapshot_consistency: "best_effort",
        running,
        active_run,
        stale_active_marker,
        last_result,
        never_run,
        attention_required,
        remote_health: "not_checked",
        schedule: config.noark.schedule.clone(),
        schedule_timezone: config.noark.schedule_timezone.clone(),
        next_scheduled_at,
        sources,
        queue,
        capacity,
    })
}

pub fn print(
    config: &Config,
    only: &[String],
    clock: &dyn Clock,
    json: bool,
    out: &mut dyn Write,
) -> anyhow::Result<ExitCode> {
    let status = observe(config, only, clock)?;
    if json {
        serde_json::to_writer(&mut *out, &status)?;
        writeln!(out)?;
    } else {
        writeln!(
            out,
            "{} at {}: running={}, attention={}, never_run={} (local best-effort snapshot)",
            status.host,
            status.observed_at,
            known(status.running),
            status.attention_required,
            status.never_run
        )?;
        writeln!(
            out,
            "next attempt: {} ({}; {}); daily means every invocation",
            known(status.next_scheduled_at),
            status.schedule_timezone,
            status.schedule
        )?;
        if let Some(active) = status.active_run {
            writeln!(
                out,
                "active marker: {} since {}, stale={}",
                active.run_id,
                active.started_at,
                known(status.stale_active_marker)
            )?;
            if let Some(p) = active.progress {
                writeln!(
                    out,
                    "  progress at {}: {} {}, stored_bytes={}, destinations={}/{}, percent={}, eta_seconds={}, attempted_bytes={}",
                    p.observed_at,
                    p.phase.map_or("between phases", crate::progress::Phase::as_str),
                    p.source.as_deref().unwrap_or("-"),
                    known(p.bytes_stored),
                    known(p.destinations_confirmed),
                    known(p.destinations_required),
                    known(p.upload_percent),
                    known(p.eta_seconds),
                    known(p.attempted_bytes)
                )?;
            }
        }
        if let Some(result) = status.last_result {
            writeln!(
                out,
                "last finalized: {}, exit {}, {:?}, report {:?}, full_backup_complete={}",
                result.run_id.as_deref().unwrap_or("unallocated"),
                result.exit_code,
                result.work_outcome,
                result.report_delivery,
                result.full_backup_complete
            )?;
        }
        for source in status.sources {
            writeln!(
                out,
                "{}: attempt={}, due={:?}, clock_anomaly={}",
                source.name,
                known(source.last_attempt),
                source.due_now,
                source.clock_anomaly
            )?;
            for (tier, saved) in source.tiers {
                writeln!(
                    out,
                    "  {tier}: capture={}, age_seconds={}, uploaded={}",
                    known(saved.last_upload.as_ref().map(|u| u.captured_at)),
                    known(saved.capture_age_seconds),
                    known(saved.last_upload.and_then(|u| u.uploaded_at))
                )?;
            }
        }
        writeln!(
            out,
            "queue: {} pending, {} staging, {} quarantined, {} orphaned; {} bytes; {} open incidents; truncated={}",
            status.queue.pending,
            status.queue.staging,
            status.queue.quarantine,
            status.queue.orphans,
            status.queue.bytes,
            status.queue.incidents.unresolved(),
            status.queue.truncated
        )?;
        for incident in status.queue.incidents.records {
            writeln!(out, "incident {}: {} {:?}", incident.id, incident.reason, incident.resolution)?;
        }
        writeln!(
            out,
            "disk: spool_available_bytes={}, temp_available_bytes={}, free_floor={}, control_reserve={}, remaining_payload_cap_bytes={}",
            known(status.capacity.spool_filesystem.sample.map(|sample| sample.available_bytes)),
            known(status.capacity.temp_filesystem.sample.map(|sample| sample.available_bytes)),
            status.capacity.limits.min_free_bytes,
            status.capacity.limits.control_reserve_bytes,
            known(status.capacity.remaining_payload_cap_bytes)
        )?;
        writeln!(out, "remote health: not checked")?;
    }
    Ok(ExitCode::Success) // Query success is independent of backup health.
}

fn known(value: Option<impl std::fmt::Display>) -> String {
    value.map(|v| v.to_string()).unwrap_or_else(|| "unknown".into())
}

#[cfg(test)]
mod tests;
