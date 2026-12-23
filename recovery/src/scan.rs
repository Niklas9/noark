//! `scan`: refresh the catalogue from the bucket.
//!
//! Every report prefix and every source prefix of every tier is enumerated in
//! full on each scan, with all listing pages. No cursor is kept: a report that
//! replay delivers today under an old run ID sorts before anything seen
//! earlier and would be missed forever by a `StartAfter` position. Reports are
//! fetched once per entity tag. Objects without a report get their facts from
//! a HEAD of their metadata. A scan that cannot see everything is recorded as
//! failed, never as an empty bucket.

use futures::TryStreamExt;
use serde::Serialize;

use crate::bucket::{Bucket, ReadError};
use crate::clock::Clock;
use crate::config::Config;
use crate::documents::{self, DocumentError, MAX_DOCUMENT_BYTES};
use crate::keys::{self, Tier};
use crate::ledger::{Ledger, LedgerError};

/// HEAD requests one scan spends on objects that have no report.
pub const MAX_METADATA_READS: usize = 1000;

#[derive(Debug, Default, Serialize, PartialEq, Eq)]
pub struct HostScan {
    pub host: String,
    pub reports_read: usize,
    pub reports_rejected: usize,
    pub objects_listed: usize,
    pub metadata_read: usize,
    /// Why the scan of this host is incomplete; null when it completed.
    pub failure: Option<String>,
}

#[derive(Debug)]
enum Stop {
    Read(ReadError),
    Ledger(LedgerError),
}

impl From<LedgerError> for Stop {
    fn from(error: LedgerError) -> Self {
        Stop::Ledger(error)
    }
}

impl From<ReadError> for Stop {
    fn from(error: ReadError) -> Self {
        Stop::Read(error)
    }
}

/// Read a whole object of at most `limit` bytes; `Ok(None)` when it is larger.
pub async fn read_small(
    bucket: &dyn Bucket,
    key: &str,
    identity: &crate::bucket::Identity,
    limit: usize,
) -> Result<Option<Vec<u8>>, ReadError> {
    let (_, mut stream) = bucket.get(key, identity).await?;
    let mut bytes = Vec::new();
    while let Some(chunk) = stream.try_next().await? {
        if bytes.len() + chunk.len() > limit {
            return Ok(None);
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(Some(bytes))
}

pub async fn scan(
    config: &Config,
    bucket: &dyn Bucket,
    ledger: &mut Ledger,
    clock: &dyn Clock,
) -> Result<Vec<HostScan>, LedgerError> {
    scan_limited(config, bucket, ledger, clock, MAX_METADATA_READS).await
}

pub async fn scan_limited(
    config: &Config,
    bucket: &dyn Bucket,
    ledger: &mut Ledger,
    clock: &dyn Clock,
    metadata_reads: usize,
) -> Result<Vec<HostScan>, LedgerError> {
    let mut summaries = Vec::new();
    for host in &config.hosts {
        let mut summary = HostScan { host: host.name.clone(), ..Default::default() };
        let started = clock.now();
        let outcome = scan_host(host, bucket, ledger, clock, &mut summary, metadata_reads).await;
        match outcome {
            Ok(()) => ledger.record_scan(&host.name, started, None)?,
            Err(Stop::Ledger(error)) => return Err(error),
            Err(Stop::Read(error)) => {
                tracing::warn!(host = %host.name, reason = error.reason(), "scan incomplete");
                summary.failure = Some(error.reason().into());
                ledger.record_scan(&host.name, started, Some(error.reason()))?;
            }
        }
        summaries.push(summary);
    }
    Ok(summaries)
}

async fn scan_host(
    host: &crate::config::Host,
    bucket: &dyn Bucket,
    ledger: &mut Ledger,
    clock: &dyn Clock,
    summary: &mut HostScan,
    metadata_reads: usize,
) -> Result<(), Stop> {
    for info in bucket.list(&keys::report_prefix(&host.name)).await? {
        let Some(run_id) = keys::report_run_id(&info.key, &host.name) else {
            let etag = info.etag.as_deref();
            ledger.add_anomaly("unexpected_report_key", &info.key, &host.name, None, etag, clock.now())?;
            continue;
        };
        let etag = info.etag.clone().unwrap_or_default();
        if ledger.report_known(&info.key, &etag)? {
            continue;
        }
        let bytes = if info.size > MAX_DOCUMENT_BYTES as u64 {
            None
        } else {
            match read_small(bucket, &info.key, &info.identity(), MAX_DOCUMENT_BYTES).await {
                // Overwritten or expired since the listing: the next scan sees its successor.
                Err(ReadError::Changed | ReadError::NotFound) => continue,
                other => other?,
            }
        };
        let facts = bytes
            .ok_or(DocumentError::TooLarge)
            .and_then(|b| documents::parse_report(&b, &host.name, &run_id));
        match &facts {
            Ok(facts) => {
                summary.reports_read += 1;
                // The name is the whole subject: reports that keep naming it change nothing.
                for outcome in facts.sources.iter().filter(|s| host.source(&s.name).is_none()) {
                    let name = &outcome.name;
                    ledger.add_anomaly("unexpected_source", name, &host.name, None, None, clock.now())?;
                }
            }
            Err(_) => summary.reports_rejected += 1,
        }
        ledger.save_report(&info, &host.name, facts.as_ref().map_err(|e| e.reason()), clock.now())?;
    }

    let disagreements =
        match read_small(bucket, &keys::manifest_key(&host.name), &Default::default(), MAX_DOCUMENT_BYTES)
            .await
        {
            Ok(Some(bytes)) => match documents::parse_manifest(&bytes, &host.name) {
                Ok(manifest) => documents::manifest_disagreements(&manifest, host),
                Err(error) => vec![error.reason().to_string()],
            },
            Ok(None) => vec![DocumentError::TooLarge.reason().to_string()],
            Err(ReadError::NotFound) => vec!["manifest_missing".to_string()],
            Err(error) => return Err(error.into()),
        };
    ledger.replace_anomalies(&host.name, "manifest_disagreement", &disagreements, clock.now())?;

    for source in &host.sources {
        for tier in Tier::ALL {
            let objects = bucket.list(&keys::backup_prefix(tier, &host.name, &source.name)).await?;
            summary.objects_listed += objects.len();
            ledger.observe_listing(&host.name, &source.name, tier, &objects, clock.now())?;
        }
        for key in ledger.keys_needing_metadata(&host.name, &source.name)? {
            if summary.metadata_read == metadata_reads {
                break; // The rest is read by the next scan.
            }
            match bucket.head(&key).await {
                Ok(info) => {
                    ledger.save_metadata(&info, clock.now())?;
                    summary.metadata_read += 1;
                }
                Err(ReadError::NotFound) => {}
                Err(error) => return Err(error.into()),
            }
        }
    }
    Ok(())
}

#[cfg(test)]
mod tests;
