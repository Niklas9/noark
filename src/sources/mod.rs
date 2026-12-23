//! Backup sources: things that can produce a stream of raw backup bytes.

pub mod control;
pub mod duckdb;
pub mod files;
pub mod postgres;
pub mod process;
pub mod sqlite;

use std::any::Any;
use std::path::PathBuf;

use futures::future::BoxFuture;
use tokio::io::AsyncRead;
use tokio::process::Command;

/// The kind of a source; determines the file extension and metadata.
#[derive(Debug, Clone, Copy, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum SourceKind {
    Postgres,
    Sqlite,
    Duckdb,
    Files,
}

impl SourceKind {
    /// Lowercase name used in metadata and the manifest.
    pub fn as_str(self) -> &'static str {
        match self {
            SourceKind::Postgres => "postgres",
            SourceKind::Sqlite => "sqlite",
            SourceKind::Duckdb => "duckdb",
            SourceKind::Files => "files",
        }
    }
}

impl std::fmt::Display for SourceKind {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(self.as_str())
    }
}

/// Source failures. Display/Debug omit external text; raw fields are internal diagnostics.
#[derive(thiserror::Error)]
pub enum SourceError {
    #[error("source I/O failed ({})", .0.kind())]
    Io(#[from] std::io::Error),
    #[error("cannot start source tool ({})", .source.kind())]
    Spawn {
        program: String,
        #[source]
        source: std::io::Error,
    },
    #[error("source tool failed; external diagnostics omitted")]
    Tool { program: String, status: String, stderr: String },
    #[error("sqlite operation failed")]
    Sqlite(#[from] rusqlite::Error),
    #[error("no files matched the configured paths")]
    NoFiles,
    #[error("invalid source glob pattern")]
    Pattern { pattern: String, message: String },
    #[error("source operation failed")]
    Other(String),
    #[error(
        "another process holds the lock; stop the DuckDB writer during backups, or use filecopy with pre_command/post_command"
    )]
    DatabaseLocked,
    #[error("source operation cancelled")]
    Cancelled,
}

impl std::fmt::Debug for SourceError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        std::fmt::Display::fmt(self, f)
    }
}

/// Per-run context handed to sources.
#[derive(Debug, Clone, Default)]
pub struct RunContext {
    /// Directory for temp files (SQLite / DuckDB copies).
    pub temp_dir: PathBuf,
    pub control: control::Control,
    pub zstd_threads: u32,
    /// Live byte counts of this attempt, read by the progress observer.
    pub produced: std::sync::Arc<crate::progress::Produced>,
}

/// Result of `preflight`: the source is usable, with some facts for the operator.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct PreflightReport {
    /// E.g. `pg_dump (PostgreSQL) 16.3`.
    pub tool_version: Option<String>,
    /// Human-readable observations (counts, warnings).
    pub notes: Vec<String>,
}

/// An opened dump: the byte stream plus how to learn whether it succeeded.
pub struct Dump {
    /// Raw, uncompressed backup bytes.
    pub reader: Box<dyn AsyncRead + Send + Unpin>,
    /// Awaited after the reader hits EOF. Surfaces non-zero exit codes and
    /// failure of external tools, which a pipe alone cannot convey.
    pub finish: Option<BoxFuture<'static, Result<(), SourceError>>>,
    /// Version of the external tool, for object metadata.
    pub tool_version: Option<String>,
    /// Anything that must outlive the reader, typically a temp file guard
    /// whose `Drop` deletes the file. Stored as `Any` because sources use
    /// different guard types (temp file, temp dir).
    pub guard: Option<Box<dyn Any + Send>>,
}

impl std::fmt::Debug for Dump {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("Dump")
            .field("finish", &self.finish.is_some())
            .field("tool_version", &self.tool_version)
            .field("guard", &self.guard.is_some())
            .finish()
    }
}

/// A backup source.
#[async_trait::async_trait]
pub trait Source: Send + Sync {
    fn name(&self) -> &str;
    fn kind(&self) -> SourceKind;
    /// Extension of the *compressed* object, e.g. `pgdump.zst`.
    fn extension(&self) -> &'static str;
    /// Verify prerequisites (tool on PATH, file readable, can connect). Used by `noark check`.
    async fn preflight(&self) -> Result<PreflightReport, SourceError>;
    /// Produce the raw (uncompressed) backup bytes.
    async fn open(&self, ctx: &RunContext) -> Result<Dump, SourceError>;
}

/// Instantiate the source described by a config entry.
pub fn build(cfg: &crate::config::SourceConfig) -> Box<dyn Source> {
    use crate::config::SourceConfig;
    match cfg {
        SourceConfig::Postgres(c) => Box::new(postgres::PostgresSource::new(c)),
        SourceConfig::Sqlite(c) => Box::new(sqlite::SqliteSource::new(c)),
        SourceConfig::Duckdb(c) => Box::new(duckdb::DuckdbSource::new(c)),
        SourceConfig::Files(c) => Box::new(files::FilesSource::new(c)),
    }
}

/// Await a blocking task, turning a panic inside it into a [`SourceError`].
pub(crate) async fn join_blocking<T>(handle: tokio::task::JoinHandle<T>) -> Result<T, SourceError> {
    handle.await.map_err(|e| SourceError::Other(format!("blocking task failed: {e}")))
}

/// Run `program --version` and return the first line of its output.
pub async fn tool_version(program: &str) -> Result<String, SourceError> {
    let output = run_command(Command::new(program).arg("--version"), program).await?;
    let text = String::from_utf8_lossy(&output.stdout);
    Ok(text.lines().next().unwrap_or("").trim().to_string())
}

/// Run a command to completion, turning spawn failures and non-zero exits
/// into [`SourceError`]s with internal stderr; Display/Debug omit external text.
pub async fn run_command(cmd: &mut Command, program: &str) -> Result<std::process::Output, SourceError> {
    let control = control::Control::default();
    let result = tokio::time::timeout(process::AUXILIARY_TIMEOUT, process::run(cmd, program, &control)).await;
    control.cancel();
    control.wait().await;
    result.map_err(|_| SourceError::Cancelled)?
}

#[cfg(test)]
pub(crate) mod tests;
