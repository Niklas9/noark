//! Single-instance lock so overlapping cron runs do not race each other.

use std::fs::File;
use std::path::{Path, PathBuf};

/// File name inside `state_dir`.
pub const FILE_NAME: &str = "noark.lock";
/// How often a busy lock is re-tried before concluding another run is active.
const LOCK_RETRIES: u32 = 5;
/// Pause between lock attempts.
const LOCK_RETRY_DELAY: std::time::Duration = std::time::Duration::from_millis(20);

/// Holds an exclusive advisory lock for as long as it lives.
#[derive(Debug)]
pub struct RunLock {
    // Kept only for its Drop: closing the file releases the flock.
    _file: File,
    path: PathBuf,
}

impl RunLock {
    /// Probe only an existing regular lock file. None means the OS observation failed.
    pub fn running(path: &Path) -> Option<bool> {
        Self::running_with(path, &File::try_lock)
    }

    fn running_with(
        path: &Path,
        try_lock: &dyn Fn(&File) -> Result<(), std::fs::TryLockError>,
    ) -> Option<bool> {
        use std::os::unix::fs::OpenOptionsExt;
        match std::fs::symlink_metadata(path) {
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return Some(false),
            Ok(meta) if meta.is_file() => {}
            _ => return None,
        }
        let file = File::options()
            .read(true)
            .custom_flags(rustix::fs::OFlags::NOFOLLOW.bits() as i32)
            .open(path)
            .ok()?;
        match try_lock(&file) {
            Ok(()) => Some(false), // Closing this local descriptor immediately releases the probe.
            Err(std::fs::TryLockError::WouldBlock) => Some(true),
            Err(std::fs::TryLockError::Error(_)) => None,
        }
    }

    /// Try to take the lock at `path`, creating the file if needed.
    ///
    /// Returns `Ok(None)` when another process holds it. Uses `std::fs::File::try_lock`
    /// (flock semantics), which is portable across Linux and the BSDs.
    pub fn try_acquire(path: &Path) -> std::io::Result<Option<RunLock>> {
        Self::try_acquire_with(path, &File::try_lock)
    }

    /// Like [`try_acquire`](Self::try_acquire) with the locking primitive
    /// injected, so the error path can be tested without a broken filesystem.
    /// Takes a trait object rather than a generic so there is one copy of the
    /// function (and one coverage record) regardless of the caller.
    pub fn try_acquire_with(
        path: &Path,
        try_lock: &dyn Fn(&File) -> Result<(), std::fs::TryLockError>,
    ) -> std::io::Result<Option<RunLock>> {
        let file = File::options().create(true).truncate(false).write(true).open(path)?;
        // flock is inherited across fork: any process that is between fork and
        // exec (a noark spawning pg_dump, a test harness) briefly holds copies of
        // its parent's locks. A few short retries keep that window from being
        // mistaken for a concurrent run; a real one still exits within ~100 ms.
        let mut attempt = 0;
        loop {
            match try_lock(&file) {
                Ok(()) => return Ok(Some(RunLock { _file: file, path: path.to_path_buf() })),
                Err(std::fs::TryLockError::WouldBlock) if attempt < LOCK_RETRIES => {
                    attempt += 1;
                    std::thread::sleep(LOCK_RETRY_DELAY);
                }
                Err(std::fs::TryLockError::WouldBlock) => return Ok(None),
                Err(std::fs::TryLockError::Error(e)) => return Err(e),
            }
        }
    }

    /// Path of the lock file inside `state_dir`.
    pub fn path_in(state_dir: &Path) -> PathBuf {
        state_dir.join(FILE_NAME)
    }

    /// Where the lock lives.
    pub fn path(&self) -> &Path {
        &self.path
    }
}

#[cfg(test)]
mod tests;
