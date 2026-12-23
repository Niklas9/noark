//! Local queue inspection and exact-ID maintenance.

use std::io::Write;

use clap::Subcommand;
use serde::Serialize;

use crate::clock::Clock;
use crate::config::Config;
use crate::exit::ExitCode;
use crate::lock::RunLock;
use crate::spool::{
    Spool,
    incidents::Incidents,
    scan::{self, Record},
};
use crate::storage::Storage;

#[derive(Debug, Subcommand)]
pub enum SpoolCommand {
    /// List queued and quarantined entries without reading payloads.
    List {
        #[arg(long)]
        json: bool,
    },
    /// Verify stored bytes without changing the queue or loading credentials.
    Verify {
        #[arg(long)]
        id: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Retry only an entry's original bytes and remaining destinations.
    Retry {
        #[arg(long)]
        id: String,
        /// Override age and attempt thresholds; integrity and destination checks remain mandatory.
        #[arg(long)]
        allow_expired: bool,
    },
    /// Delete one local entry and record an intentional-discard incident.
    Discard {
        #[arg(long)]
        id: String,
        #[arg(long, required = true)]
        confirm: bool,
    },
    /// Acknowledge an incident without claiming delivery.
    Acknowledge {
        #[arg(long)]
        incident: String,
    },
}

#[derive(Serialize)]
struct Item {
    #[serde(flatten)]
    record: Record,
    eligibility: Option<String>,
    integrity: Option<String>,
}

#[derive(Serialize)]
struct Listing {
    schema_version: u32,
    observed_at: jiff::Timestamp,
    bytes: u64,
    truncated: bool,
    accounting_complete: bool,
    entries: Vec<Item>,
    incidents: Incidents,
}

pub async fn execute(
    config: &Config,
    command: &SpoolCommand,
    clock: &dyn Clock,
    storage: Option<&dyn Storage>,
    out: &mut dyn Write,
) -> anyhow::Result<ExitCode> {
    let spool = Spool::configured(config);
    let _lock = if matches!(command, SpoolCommand::List { .. } | SpoolCommand::Verify { .. }) {
        None
    } else {
        std::fs::create_dir_all(&config.noark.state_dir)?;
        let Some(lock) = RunLock::try_acquire(&RunLock::path_in(&config.noark.state_dir))? else {
            return Ok(ExitCode::SkippedLocked);
        };
        Some(lock)
    };
    let mut code = ExitCode::Success;
    match command {
        SpoolCommand::List { json } => return inspect(&spool, clock, None, false, *json, out).await,
        SpoolCommand::Verify { id, json } => {
            return inspect(&spool, clock, id.as_deref(), true, *json, out).await;
        }
        SpoolCommand::Retry { id, allow_expired } => {
            let report = spool
                .retry(
                    id,
                    *allow_expired,
                    storage.ok_or_else(|| anyhow::anyhow!("retry needs storage credentials"))?,
                    clock,
                )
                .await?;
            writeln!(
                out,
                "entry {id}: uploaded {}, pending {}, quarantined {}",
                report.succeeded.len(),
                report.failed.len(),
                report.quarantined.len()
            )?;
            if !report.failed.is_empty() {
                code = ExitCode::UploadSpooled;
            }
        }
        SpoolCommand::Discard { id, confirm } => {
            spool.discard(id, *confirm, clock.now())?;
            writeln!(out, "entry {id}: discarded locally; acknowledge its incident after review")?;
        }
        SpoolCommand::Acknowledge { incident } => {
            spool.acknowledge(incident)?;
            writeln!(out, "incident {incident}: acknowledged")?;
        }
    }
    Ok(if spool.incidents()?.unresolved() > 0 { code.worst(ExitCode::Incident) } else { code })
}

async fn inspect(
    spool: &Spool,
    clock: &dyn Clock,
    id: Option<&str>,
    verify: bool,
    json: bool,
    out: &mut dyn Write,
) -> anyhow::Result<ExitCode> {
    let snapshot = match id {
        Some(id) => {
            let record = spool.select_record(id)?;
            scan::Snapshot { bytes: record.bytes, records: vec![record], ..Default::default() }
        }
        None => spool.snapshot()?,
    };
    let mut entries = Vec::new();
    let mut problem = snapshot.truncated;
    for record in snapshot.records {
        problem |= record.problem.is_some();
        let eligibility = record
            .entry
            .as_ref()
            .map(|entry| spool.ineligible(entry, clock.now()).unwrap_or("eligible").to_owned());
        let integrity = if verify {
            Some(match spool.verify_record(&record).await {
                Ok(()) => "verified".into(),
                Err(reason) => {
                    problem = true;
                    reason.into()
                }
            })
        } else {
            None
        };
        entries.push(Item { record, eligibility, integrity });
    }
    let listing = Listing {
        schema_version: 1,
        observed_at: clock.now(),
        bytes: snapshot.bytes,
        truncated: snapshot.truncated,
        accounting_complete: snapshot.accounting_complete,
        entries,
        incidents: spool.incidents()?,
    };
    problem |= listing.incidents.unresolved() > 0;
    if json {
        serde_json::to_writer(&mut *out, &listing)?;
        writeln!(out)?;
    } else {
        writeln!(
            out,
            "{} entries, {} managed bytes, {} open incidents{}",
            listing.entries.len(),
            listing.bytes,
            listing.incidents.unresolved(),
            if listing.truncated { " (scan truncated)" } else { "" }
        )?;
        for item in listing.entries {
            writeln!(
                out,
                "{} {:?}: {} bytes; {}; integrity {}",
                item.record.id,
                item.record.class,
                item.record.bytes,
                item.eligibility.as_deref().unwrap_or("invalid entry"),
                item.integrity.as_deref().unwrap_or("not checked")
            )?;
            if let Some(entry) = item.record.entry {
                writeln!(
                    out,
                    "  {:?} source={} captured={} age={}s attempts={} encrypted={} remaining={:?} error={}",
                    entry.kind,
                    entry.source,
                    entry.artifact.as_ref().map_or(entry.created_at, |a| a.captured_at),
                    clock.now().duration_since(entry.created_at).as_secs(),
                    entry.attempts,
                    entry.artifact.as_ref().is_some_and(|a| a.encrypted),
                    entry.keys,
                    entry.last_error.as_deref().unwrap_or("none")
                )?;
            }
        }
        for incident in listing.incidents.records {
            writeln!(
                out,
                "incident {} entry={} reason={} {:?}",
                incident.id, incident.entry_id, incident.reason, incident.resolution
            )?;
        }
    }
    Ok(if problem { ExitCode::Incident } else { ExitCode::Success })
}

#[cfg(test)]
mod tests;
