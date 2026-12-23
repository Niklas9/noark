//! Progress of the active run: shared counters sampled at a low frequency.
//!
//! Work updates atomics as bytes flow and a small description at phase
//! changes; nothing is logged per chunk. An observer samples them on a fixed
//! interval, logs one event on stderr and refreshes the owner's active-run
//! record. Attempted traffic, which includes retries, is kept apart from
//! committed progress, which counts only remote acknowledgements.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::storage::pacing::Traffic;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Phase {
    Replaying,
    Dumping,
    Uploading,
}

impl Phase {
    pub fn as_str(self) -> &'static str {
        match self {
            Phase::Replaying => "replaying",
            Phase::Dumping => "dumping",
            Phase::Uploading => "uploading",
        }
    }
}

/// Bytes produced so far by one source attempt, updated by the pipeline.
#[derive(Debug, Default)]
pub struct Produced {
    pub bytes_uncompressed: AtomicU64,
    pub bytes_compressed: AtomicU64,
    pub bytes_stored: AtomicU64,
}

/// One sample. Unknown values are null; percentages and ETAs need a known size.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Snapshot {
    pub observed_at: Timestamp,
    pub run_elapsed_ms: u64,
    pub phase: Option<Phase>,
    pub source: Option<String>,
    pub artifact_id: Option<String>,
    pub entry_id: Option<String>,
    pub phase_elapsed_ms: Option<u64>,
    pub bytes_uncompressed: Option<u64>,
    pub bytes_compressed: Option<u64>,
    pub bytes_stored: Option<u64>,
    pub destinations_required: Option<u64>,
    pub destinations_confirmed: Option<u64>,
    /// Stored size times required destinations.
    pub upload_bytes_total: Option<u64>,
    /// Acknowledged destinations plus acknowledged parts of the one in flight.
    pub upload_bytes_confirmed: Option<u64>,
    pub upload_percent: Option<f64>,
    pub eta_seconds: Option<u64>,
    /// Every request payload byte handed to a connection this run, retries included.
    pub attempted_bytes: Option<u64>,
    pub queue_entries: Option<u64>,
    pub queue_bytes: Option<u64>,
}

#[derive(Debug)]
struct Current {
    phase: Phase,
    source: String,
    artifact_id: Option<String>,
    entry_id: Option<String>,
    started: Instant,
    produced: Arc<Produced>,
    sizes: Option<(Option<u64>, Option<u64>, u64)>,
    destinations_required: u64,
    destinations_confirmed: u64,
    /// `Traffic::acknowledged` when the destination in flight began.
    object_base: Option<u64>,
}

#[derive(Debug)]
pub struct Progress {
    run_id: String,
    started: Instant,
    traffic: Option<Arc<Traffic>>,
    current: Mutex<Option<Current>>,
}

impl Progress {
    pub fn new(run_id: &str, traffic: Option<Arc<Traffic>>) -> Self {
        Self { run_id: run_id.into(), started: Instant::now(), traffic, current: Mutex::new(None) }
    }

    fn set(&self, current: Option<Current>) {
        *self.current.lock().expect("progress lock") = current;
    }

    fn update(&self, change: impl FnOnce(&mut Current)) {
        if let Some(current) = self.current.lock().expect("progress lock").as_mut() {
            change(current);
        }
    }

    /// Start producing an artifact. The pipeline updates the returned counters.
    pub fn begin_dump(&self, source: &str, artifact_id: &str) -> Arc<Produced> {
        let produced = Arc::new(Produced::default());
        self.set(Some(Current {
            phase: Phase::Dumping,
            source: source.into(),
            artifact_id: Some(artifact_id.into()),
            entry_id: None,
            started: Instant::now(),
            produced: produced.clone(),
            sizes: None,
            destinations_required: 0,
            destinations_confirmed: 0,
            object_base: None,
        }));
        produced
    }

    /// Start delivering a complete queued artifact to its remaining destinations.
    pub fn begin_delivery(&self, replay: bool, entry: &crate::spool::SpoolEntry) {
        let artifact = entry.artifact.as_ref();
        self.set(Some(Current {
            phase: if replay { Phase::Replaying } else { Phase::Uploading },
            source: entry.source.clone(),
            artifact_id: artifact.map(|a| a.artifact_id.clone()),
            entry_id: Some(entry.id.clone()),
            started: Instant::now(),
            produced: Arc::default(),
            sizes: Some((
                artifact.map(|a| a.bytes_uncompressed),
                artifact.map(|a| a.bytes_compressed),
                entry.bytes_stored.expect("verified size"),
            )),
            destinations_required: entry.keys.len() as u64,
            destinations_confirmed: 0,
            object_base: None,
        }));
    }

    pub fn begin_object(&self) {
        let base = self.traffic.as_ref().map(|t| t.acknowledged.load(Ordering::Relaxed));
        self.update(|current| current.object_base = base);
    }

    /// The remote acknowledged the destination in flight (`true`) or it failed.
    pub fn end_object(&self, confirmed: bool) {
        self.update(|current| {
            current.object_base = None;
            current.destinations_confirmed += u64::from(confirmed);
        });
    }

    /// Nothing is in progress until the next phase begins.
    pub fn finish(&self) {
        self.set(None);
    }

    pub fn snapshot(&self, observed_at: Timestamp, queue: Option<crate::spool::SpoolStatus>) -> Snapshot {
        let mut snapshot = Snapshot {
            observed_at,
            run_elapsed_ms: crate::report::millis(self.started.elapsed()),
            phase: None,
            source: None,
            artifact_id: None,
            entry_id: None,
            phase_elapsed_ms: None,
            bytes_uncompressed: None,
            bytes_compressed: None,
            bytes_stored: None,
            destinations_required: None,
            destinations_confirmed: None,
            upload_bytes_total: None,
            upload_bytes_confirmed: None,
            upload_percent: None,
            eta_seconds: None,
            attempted_bytes: self.traffic.as_ref().map(|t| t.attempted.load(Ordering::Relaxed)),
            queue_entries: queue.as_ref().map(|q| q.entries as u64),
            queue_bytes: queue.map(|q| q.bytes),
        };
        let guard = self.current.lock().expect("progress lock");
        let Some(current) = guard.as_ref() else {
            return snapshot;
        };
        let elapsed = current.started.elapsed();
        snapshot.phase = Some(current.phase);
        snapshot.source = Some(current.source.clone());
        snapshot.artifact_id = current.artifact_id.clone();
        snapshot.entry_id = current.entry_id.clone();
        snapshot.phase_elapsed_ms = Some(crate::report::millis(elapsed));
        let Some((uncompressed, compressed, stored)) = current.sizes else {
            let produced = &current.produced;
            snapshot.bytes_uncompressed = Some(produced.bytes_uncompressed.load(Ordering::Relaxed));
            snapshot.bytes_compressed = Some(produced.bytes_compressed.load(Ordering::Relaxed));
            snapshot.bytes_stored = Some(produced.bytes_stored.load(Ordering::Relaxed));
            return snapshot;
        };
        snapshot.bytes_uncompressed = uncompressed;
        snapshot.bytes_compressed = compressed;
        snapshot.bytes_stored = Some(stored);
        snapshot.destinations_required = Some(current.destinations_required);
        snapshot.destinations_confirmed = Some(current.destinations_confirmed);
        // Acknowledged parts never complete a destination: only its final
        // acknowledgement does, so the object in flight stays below its size.
        let in_flight = match (current.object_base, &self.traffic) {
            (Some(base), Some(traffic)) => traffic
                .acknowledged
                .load(Ordering::Relaxed)
                .saturating_sub(base)
                .min(stored.saturating_sub(1)),
            _ => 0,
        };
        let total = stored.saturating_mul(current.destinations_required);
        let confirmed =
            stored.saturating_mul(current.destinations_confirmed).saturating_add(in_flight).min(total);
        snapshot.upload_bytes_total = Some(total);
        snapshot.upload_bytes_confirmed = Some(confirmed);
        if total > 0 {
            snapshot.upload_percent = Some((confirmed as f64 * 1000.0 / total as f64).floor() / 10.0);
        }
        if confirmed > 0 && confirmed < total {
            let remaining = u128::from(total - confirmed) * elapsed.as_millis() / u128::from(confirmed);
            snapshot.eta_seconds = Some(u64::try_from(remaining / 1000).unwrap_or(u64::MAX));
        }
        snapshot
    }

    fn log(&self, s: &Snapshot) {
        let Some(phase) = s.phase else {
            return; // Between phases there is nothing worth a log line.
        };
        tracing::info!(
            target: "noark::progress",
            run_id = %self.run_id,
            phase = phase.as_str(),
            source = s.source.as_deref(),
            artifact_id = s.artifact_id.as_deref(),
            entry_id = s.entry_id.as_deref(),
            elapsed_ms = s.phase_elapsed_ms,
            bytes_uncompressed = s.bytes_uncompressed,
            bytes_compressed = s.bytes_compressed,
            bytes_stored = s.bytes_stored,
            destinations_confirmed = s.destinations_confirmed,
            destinations_required = s.destinations_required,
            upload_bytes_confirmed = s.upload_bytes_confirmed,
            upload_bytes_total = s.upload_bytes_total,
            upload_percent = s.upload_percent,
            eta_seconds = s.eta_seconds,
            attempted_bytes = s.attempted_bytes,
            queue_entries = s.queue_entries,
            "progress"
        );
    }

    /// Sample every `interval` until dropped: log one event and refresh the
    /// active-run record. Both are best effort and never fail the run.
    pub async fn observe(
        &self,
        interval: Duration,
        clock: &dyn crate::clock::Clock,
        spool: &crate::spool::Spool,
        active: &crate::result::ActiveRun,
        state_dir: &std::path::Path,
    ) -> std::convert::Infallible {
        loop {
            tokio::time::sleep(interval).await;
            let snapshot = self.snapshot(clock.now(), spool.status().ok());
            self.log(&snapshot);
            let record = crate::result::ActiveRun { progress: Some(snapshot), ..active.clone() };
            let json = serde_json::to_vec(&record).expect("active run serializes");
            let saved = spool.control_capacity(json.len()).and_then(|()| {
                crate::durable::replace(&state_dir.join(crate::result::ACTIVE_FILE_NAME), &json)
            });
            if saved.is_err() {
                tracing::debug!("progress snapshot not saved");
            }
        }
    }
}

#[cfg(test)]
mod tests;
