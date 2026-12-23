//! SQLite source: the online backup API copies a consistent snapshot into a
//! temp file even while the application keeps writing. Never copy the file
//! bytes directly.

use std::path::{Path, PathBuf};
use std::time::Duration;

use rusqlite::backup::{Backup, StepResult};
use rusqlite::{Connection, OpenFlags};

use super::{Dump, PreflightReport, RunContext, Source, SourceError, SourceKind, join_blocking};
use crate::config::SqliteConfig;

/// Pages copied per backup step. Small steps keep the source lock short.
const PAGES_PER_STEP: std::ffi::c_int = 100;
/// Pause between steps so a busy application database is not starved.
const PAUSE_BETWEEN_STEPS: Duration = Duration::from_millis(5);
/// How long to wait on a locked database before giving up.
const BUSY_TIMEOUT: Duration = Duration::from_secs(5);

#[derive(Debug, Clone)]
pub struct SqliteSource {
    name: String,
    path: PathBuf,
    quick_check: bool,
}

impl SqliteSource {
    pub fn new(cfg: &SqliteConfig) -> Self {
        SqliteSource { name: cfg.name.clone(), path: cfg.path.clone(), quick_check: cfg.quick_check }
    }
}

fn open_read_only(path: &Path) -> Result<Connection, SourceError> {
    let conn = Connection::open_with_flags(
        path,
        OpenFlags::SQLITE_OPEN_READ_ONLY | OpenFlags::SQLITE_OPEN_NO_MUTEX,
    )?;
    conn.busy_timeout(BUSY_TIMEOUT)?;
    Ok(conn)
}

/// Copy `src` into a fresh database file in `temp_dir` using the backup API.
/// Blocking; call from `spawn_blocking`.
pub fn backup_to_temp(src: &Path, temp_dir: &Path) -> Result<tempfile::NamedTempFile, SourceError> {
    backup_controlled(src, temp_dir, &super::control::Control::default())
}

fn backup_controlled(
    src: &Path,
    temp_dir: &Path,
    control: &super::control::Control,
) -> Result<tempfile::NamedTempFile, SourceError> {
    control.check(0)?;
    let source = open_read_only(src)?;
    let page_size: u32 = source.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    let tmp = tempfile::Builder::new().prefix("noark-").suffix(".sqlite").tempfile_in(temp_dir)?;
    let mut dest = Connection::open(tmp.path())?;
    {
        let backup = Backup::new(&source, &mut dest)?;
        loop {
            control.check(u64::from(page_size) * PAGES_PER_STEP as u64)?;
            if backup.step(PAGES_PER_STEP)? == StepResult::Done {
                break;
            }
            std::thread::sleep(PAUSE_BETWEEN_STEPS);
        }
    }
    Ok(tmp)
}

/// Blocking preflight: open read-only, optionally `PRAGMA quick_check`.
pub fn preflight_blocking(path: &Path, quick_check: bool) -> Result<PreflightReport, SourceError> {
    let conn = open_read_only(path)?;
    let page_count: i64 = conn.query_row("PRAGMA page_count", [], |r| r.get(0))?;
    let page_size: i64 = conn.query_row("PRAGMA page_size", [], |r| r.get(0))?;
    let mut notes = vec![format!("{page_count} pages of {page_size} bytes")];
    if quick_check {
        let result: String = conn.query_row("PRAGMA quick_check", [], |r| r.get(0))?;
        if result != "ok" {
            return Err(SourceError::Other(format!("quick_check failed: {result}")));
        }
        notes.push("quick_check ok".into());
    }
    Ok(PreflightReport { tool_version: Some(format!("sqlite {}", rusqlite::version())), notes })
}

#[async_trait::async_trait]
impl Source for SqliteSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> SourceKind {
        SourceKind::Sqlite
    }

    fn extension(&self) -> &'static str {
        "sqlite.zst"
    }

    async fn preflight(&self) -> Result<PreflightReport, SourceError> {
        let (path, quick_check) = (self.path.clone(), self.quick_check);
        join_blocking(tokio::task::spawn_blocking(move || preflight_blocking(&path, quick_check))).await?
    }

    async fn open(&self, ctx: &RunContext) -> Result<Dump, SourceError> {
        let (src, temp_dir) = (self.path.clone(), ctx.temp_dir.clone());
        let control = ctx.control.clone();
        let tmp = ctx.control.blocking(move || backup_controlled(&src, &temp_dir, &control)).await?;
        let file = tokio::fs::File::open(tmp.path()).await?;
        // Keep only the path guard: dropping it deletes the temp file.
        let guard = tmp.into_temp_path();
        Ok(Dump {
            reader: Box::new(file),
            finish: None,
            tool_version: Some(format!("sqlite {}", rusqlite::version())),
            guard: Some(Box::new(guard)),
        })
    }
}

#[cfg(test)]
mod tests;
