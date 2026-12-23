//! Portable disk observations and bounded final-artifact writes.

use std::io::{self, Write};
use std::os::unix::fs::MetadataExt;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, Instant};

use serde::Serialize;

pub const CHUNK_BYTES: usize = 64 * 1024;
const REPROBE_BYTES: u64 = 1024 * 1024;
const REPROBE_INTERVAL: Duration = Duration::from_secs(1);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
pub struct DiskSample {
    pub available_bytes: u64,
    pub filesystem_id: u64,
    pub available_inodes: Option<u64>,
}

pub trait DiskProbe: Send + Sync {
    fn sample(&self, path: &Path) -> io::Result<DiskSample>;
}

pub struct SystemDiskProbe;
impl DiskProbe for SystemDiskProbe {
    fn sample(&self, path: &Path) -> io::Result<DiskSample> {
        let path = existing_ancestor(path)?;
        let stat = rustix::fs::statvfs(&path)?;
        Ok(DiskSample {
            available_bytes: stat
                .f_bavail
                .checked_mul(stat.f_frsize)
                .ok_or(io::Error::other("disk size overflow"))?,
            filesystem_id: std::fs::metadata(path)?.dev(),
            available_inodes: (stat.f_files > 0 && stat.f_favail != u64::MAX).then_some(stat.f_favail),
        })
    }
}

fn existing_ancestor(path: &Path) -> io::Result<PathBuf> {
    let mut candidate = path.to_owned();
    loop {
        match std::fs::metadata(&candidate) {
            Ok(metadata) if metadata.is_dir() => return Ok(candidate),
            Ok(_) => return Err(io::Error::other("disk probe path is not a directory")),
            Err(error) if error.kind() == io::ErrorKind::NotFound => {
                if !candidate.pop() {
                    return Err(io::Error::other("no existing disk probe ancestor"));
                }
            }
            Err(error) => return Err(error),
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, serde::Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DiskReason {
    FreeSpace,
    Inodes,
    SpoolCapacity,
    IncompleteAccounting,
    ProbeUnavailable,
    EstimateOverflow,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[error("disk safeguard: {reason:?}")]
pub struct DiskError {
    pub reason: DiskReason,
}

impl DiskError {
    pub fn new(reason: DiskReason) -> Self {
        Self { reason }
    }
    pub(crate) fn into_io(self) -> io::Error {
        io::Error::new(io::ErrorKind::StorageFull, self)
    }
}

#[derive(Debug, Clone, Copy, Serialize)]
pub struct Limits {
    pub min_free_bytes: u64,
    pub control_reserve_bytes: u64,
    pub max_spool_bytes: Option<u64>,
}

impl Limits {
    pub fn configured(config: &crate::config::Config) -> Self {
        Self {
            min_free_bytes: config.disk.min_free_bytes.0,
            control_reserve_bytes: config.spool.control_reserve_bytes.0,
            max_spool_bytes: config.spool.max_bytes.map(|v| v.0),
        }
    }

    pub fn admit(
        &self,
        spool: DiskSample,
        raw: DiskSample,
        managed: u64,
        stored_estimate: u64,
        raw_estimate: u64,
    ) -> Result<(), DiskError> {
        self.check_cap(managed, stored_estimate, false)?;
        let reserve = add(self.min_free_bytes, self.control_reserve_bytes)?;
        if spool.filesystem_id == raw.filesystem_id {
            require_space(
                spool.available_bytes.min(raw.available_bytes),
                add(add(reserve, stored_estimate)?, raw_estimate)?,
            )?;
            require_inodes(
                spool.available_inodes.into_iter().chain(raw.available_inodes).min(),
                8 + u64::from(raw_estimate > 0) * 2,
            )?;
        } else {
            require_space(spool.available_bytes, add(reserve, stored_estimate)?)?;
            require_inodes(spool.available_inodes, 8)?;
            if raw_estimate > 0 {
                require_space(raw.available_bytes, add(self.min_free_bytes, raw_estimate)?)?;
                require_inodes(raw.available_inodes, 2)?;
            }
        }
        Ok(())
    }

    fn check_cap(&self, used: u64, additional: u64, control: bool) -> Result<(), DiskError> {
        let reserved = if control { 0 } else { self.control_reserve_bytes };
        if self.max_spool_bytes.is_some_and(|cap| {
            used.checked_add(additional).and_then(|n| n.checked_add(reserved)).is_none_or(|need| need > cap)
        }) {
            return Err(DiskError::new(DiskReason::SpoolCapacity));
        }
        Ok(())
    }
}

pub fn estimate(previous: Option<u64>, initial: u64, margin_percent: u32) -> Result<u64, DiskError> {
    let bytes = previous.filter(|&n| n > 0).unwrap_or(initial);
    let multiplier = 100 + u64::from(margin_percent);
    bytes
        .checked_mul(multiplier)
        .and_then(|n| n.checked_add(99))
        .map(|n| n / 100)
        .ok_or(DiskError::new(DiskReason::EstimateOverflow))
}

fn add(a: u64, b: u64) -> Result<u64, DiskError> {
    a.checked_add(b).ok_or(DiskError::new(DiskReason::EstimateOverflow))
}
fn require_space(available: u64, needed: u64) -> Result<(), DiskError> {
    if available < needed { Err(DiskError::new(DiskReason::FreeSpace)) } else { Ok(()) }
}
pub(crate) fn require_inodes(available: Option<u64>, needed: u64) -> Result<(), DiskError> {
    if available.is_some_and(|n| n < needed) { Err(DiskError::new(DiskReason::Inodes)) } else { Ok(()) }
}

pub struct WriteBudget {
    pub(crate) probe: Arc<dyn DiskProbe>,
    path: PathBuf,
    limits: Limits,
    managed_before: u64,
    written: u64,
    available: u64,
    since_probe: u64,
    last_probe: Instant,
    control: bool,
}

impl WriteBudget {
    pub fn new(
        probe: Arc<dyn DiskProbe>,
        path: PathBuf,
        limits: Limits,
        managed_before: u64,
        control: bool,
    ) -> Result<Self, DiskError> {
        let mut budget = Self {
            probe,
            path,
            limits,
            managed_before,
            written: 0,
            available: 0,
            since_probe: 0,
            last_probe: Instant::now(),
            control,
        };
        budget.refresh()?;
        Ok(budget)
    }

    fn refresh(&mut self) -> Result<(), DiskError> {
        let sample =
            self.probe.sample(&self.path).map_err(|_| DiskError::new(DiskReason::ProbeUnavailable))?;
        let floor = add(
            self.limits.min_free_bytes,
            if self.control { 0 } else { self.limits.control_reserve_bytes },
        )?;
        self.available =
            sample.available_bytes.checked_sub(floor).ok_or(DiskError::new(DiskReason::FreeSpace))?;
        self.since_probe = 0;
        self.last_probe = Instant::now();
        Ok(())
    }

    pub(crate) fn before(&mut self, size: u64) -> Result<(), DiskError> {
        self.limits.check_cap(add(self.managed_before, self.written)?, size, self.control)?;
        if self.since_probe >= REPROBE_BYTES
            || self.last_probe.elapsed() >= REPROBE_INTERVAL
            || self.available < size
        {
            self.refresh()?;
        }
        require_space(self.available, size)
    }

    fn record(&mut self, size: u64) {
        self.written += size;
        self.available -= size;
        self.since_probe += size;
    }
}

pub struct GuardedWriter<W> {
    inner: W,
    budget: Option<WriteBudget>,
}
impl<W: Write> GuardedWriter<W> {
    pub fn new(inner: W, mut budget: Option<WriteBudget>) -> Self {
        // Source opening may have created a large raw copy since admission.
        if let Some(budget) = &mut budget {
            budget.since_probe = REPROBE_BYTES;
        }
        Self { inner, budget }
    }
}
impl<W: Write> Write for GuardedWriter<W> {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if bytes.is_empty() {
            return Ok(0);
        }
        let chunk = &bytes[..bytes.len().min(CHUNK_BYTES)];
        if let Some(budget) = &mut self.budget {
            budget.before(chunk.len() as u64).map_err(DiskError::into_io)?;
        }
        let written = self.inner.write(chunk)?;
        if let Some(budget) = &mut self.budget {
            budget.record(written as u64);
        }
        Ok(written)
    }
    fn flush(&mut self) -> io::Result<()> {
        self.inner.flush()
    }
}

/// Admit simultaneous raw scratch and stored output using the queue's shared probe.
pub struct Admission {
    pub output: Option<WriteBudget>,
    pub raw: Option<RawWatch>,
}

#[derive(Clone)]
pub struct RawWatch {
    pub probe: Arc<dyn DiskProbe>,
    pub path: PathBuf,
    pub floor: u64,
}
impl RawWatch {
    pub fn check(&self, additional: u64) -> Result<(), DiskError> {
        let sample =
            self.probe.sample(&self.path).map_err(|_| DiskError::new(DiskReason::ProbeUnavailable))?;
        require_space(sample.available_bytes, add(self.floor, additional)?)?;
        require_inodes(sample.available_inodes, 2)
    }
}

pub fn admit_source(
    config: &crate::config::Config,
    source: &crate::config::SourceConfig,
    state: &crate::state::SourceState,
    spool: &crate::spool::Spool,
) -> Result<Admission, DiskError> {
    use crate::config::{DuckdbMode, SourceConfig};
    let estimate_bytes = config.disk.initial_artifact_estimate.0;
    let margin = config.disk.estimate_margin_percent;
    let stored = estimate(state.last.as_ref().map(|last| last.bytes), estimate_bytes, margin)?;
    let raw_path = match source {
        SourceConfig::Sqlite(source) => Some((&source.path, "-wal")),
        SourceConfig::Duckdb(source) if source.mode == DuckdbMode::Copy => Some((&source.path, ".wal")),
        _ => None,
    };
    let raw = if let Some((path, suffix)) = raw_path {
        let main = std::fs::metadata(path).map_err(|_| DiskError::new(DiskReason::ProbeUnavailable))?.len();
        let mut wal = path.as_os_str().to_os_string();
        wal.push(suffix);
        let wal = match std::fs::metadata(Path::new(&wal)) {
            Ok(metadata) => metadata.len(),
            Err(error) if error.kind() == io::ErrorKind::NotFound => 0,
            Err(_) => return Err(DiskError::new(DiskReason::ProbeUnavailable)),
        };
        let previous = state
            .last
            .as_ref()
            .and_then(|last| last.artifact.as_ref())
            .map_or(0, |artifact| artifact.bytes_uncompressed);
        estimate(Some(add(main, wal)?.max(previous)), estimate_bytes, margin)?
    } else {
        0
    };
    let snapshot = spool.snapshot().map_err(|_| DiskError::new(DiskReason::IncompleteAccounting))?;
    if snapshot.truncated || !snapshot.accounting_complete {
        return Err(DiskError::new(DiskReason::IncompleteAccounting));
    }
    let stored_disk =
        spool.disk_probe.sample(spool.dir()).map_err(|_| DiskError::new(DiskReason::ProbeUnavailable))?;
    let raw_disk = spool
        .disk_probe
        .sample(&config.noark.temp_dir)
        .map_err(|_| DiskError::new(DiskReason::ProbeUnavailable))?;
    Limits::configured(config).admit(stored_disk, raw_disk, snapshot.bytes, stored, raw)?;
    let raw = if raw > 0 {
        Some(RawWatch {
            probe: spool.disk_probe.clone(),
            path: config.noark.temp_dir.clone(),
            // Admission above has already checked this sum for overflow.
            floor: config.disk.min_free_bytes.0
                + if stored_disk.filesystem_id == raw_disk.filesystem_id {
                    config.spool.control_reserve_bytes.0
                } else {
                    0
                },
        })
    } else {
        None
    };
    Ok(Admission { output: spool.write_budget(false)?, raw })
}

#[derive(Debug, Serialize)]
pub struct Observation {
    pub sample: Option<DiskSample>,
    pub error: Option<DiskReason>,
}
impl Observation {
    fn read(probe: &dyn DiskProbe, path: &Path) -> Self {
        match probe.sample(path) {
            Ok(sample) => Self { sample: Some(sample), error: None },
            Err(_) => Self { sample: None, error: Some(DiskReason::ProbeUnavailable) },
        }
    }
}

#[derive(Debug, Serialize)]
pub struct CapacityStatus {
    pub limits: Limits,
    pub spool_filesystem: Observation,
    pub temp_filesystem: Observation,
    pub same_filesystem: Option<bool>,
    pub managed_accounting_complete: bool,
    pub remaining_payload_cap_bytes: Option<u64>,
}

impl CapacityStatus {
    pub fn observe(
        config: &crate::config::Config,
        queue: &crate::spool::scan::Snapshot,
        probe: &dyn DiskProbe,
    ) -> Self {
        let limits = Limits::configured(config);
        let spool_filesystem = Observation::read(probe, &config.noark.state_dir.join(crate::spool::DIR_NAME));
        let temp_filesystem = Observation::read(probe, &config.noark.temp_dir);
        let same_filesystem = spool_filesystem
            .sample
            .zip(temp_filesystem.sample)
            .map(|(spool, temp)| spool.filesystem_id == temp.filesystem_id);
        let complete = queue.accounting_complete && !queue.truncated;
        let remaining_payload_cap_bytes = limits
            .max_spool_bytes
            .filter(|_| complete)
            .map(|cap| cap.saturating_sub(queue.bytes).saturating_sub(limits.control_reserve_bytes));
        Self {
            limits,
            spool_filesystem,
            temp_filesystem,
            same_filesystem,
            managed_accounting_complete: complete,
            remaining_payload_cap_bytes,
        }
    }

    pub fn needs_attention(&self) -> bool {
        !self.managed_accounting_complete
            || self.spool_filesystem.error.is_some()
            || self.temp_filesystem.error.is_some()
            || self.remaining_payload_cap_bytes == Some(0)
            || self.spool_filesystem.sample.is_some_and(|sample| {
                sample.available_bytes.saturating_sub(self.limits.control_reserve_bytes)
                    < self.limits.min_free_bytes
                    || sample.available_inodes == Some(0)
            })
            || self.temp_filesystem.sample.is_some_and(|sample| {
                sample.available_bytes < self.limits.min_free_bytes || sample.available_inodes == Some(0)
            })
    }
}

#[cfg(test)]
mod tests;
