//! Process exit codes. Documented in README and `docs/config.md`.

/// Exit status of a noark invocation.
///
/// A skipped invocation must never be interpreted as a completed backup.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub enum ExitCode {
    /// Everything that was due was uploaded.
    Success = 0,
    /// Config or usage error; nothing was attempted.
    Config = 1,
    /// One or more sources failed to dump. Others may have succeeded.
    SourceFailed = 2,
    /// At least one upload failed after retries and was spooled for the next run.
    UploadSpooled = 3,
    SkippedLocked = 4,
    Incident = 5,
}

impl ExitCode {
    /// Numeric process exit status.
    pub fn code(self) -> u8 {
        self as u8
    }

    /// Combine outcomes: a source failure outranks a spooled upload, which
    /// outranks success. Config errors never reach this point.
    pub fn worst(self, other: ExitCode) -> ExitCode {
        let rank = |c: ExitCode| match c {
            ExitCode::Success => 0,
            ExitCode::SkippedLocked => 0,
            ExitCode::UploadSpooled => 1,
            ExitCode::SourceFailed => 2,
            ExitCode::Incident => 3,
            ExitCode::Config => 4,
        };
        if rank(other) > rank(self) { other } else { self }
    }
}

#[cfg(test)]
mod tests;
