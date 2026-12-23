//! DuckDB source. DuckDB is single-writer, so two modes exist:
//!
//! - `copy` (default): the `duckdb` CLI attaches the database read-only and
//!   `COPY FROM DATABASE` into a fresh file, which is then streamed.
//! - `filecopy`: tar the `.duckdb` (+ `.wal`) files. Only correct when the
//!   application is not writing; `pre_command` / `post_command` hooks let the
//!   operator pause it.

use std::path::{Path, PathBuf};

use tokio::process::Command;

use super::control::{Control, receive};
use super::files::{Entry, stream_tar_controlled};
use super::{Dump, PreflightReport, RunContext, Source, SourceError, SourceKind, run_command, tool_version};
use crate::config::{DuckdbConfig, DuckdbMode};

#[derive(Debug, Clone)]
pub struct DuckdbSource {
    name: String,
    path: PathBuf,
    duckdb: String,
    mode: DuckdbMode,
    pre_command: Option<String>,
    post_command: Option<String>,
}

impl DuckdbSource {
    pub fn new(cfg: &DuckdbConfig) -> Self {
        DuckdbSource {
            name: cfg.name.clone(),
            path: cfg.path.clone(),
            duckdb: cfg.duckdb.clone(),
            mode: cfg.mode,
            pre_command: cfg.pre_command.clone(),
            post_command: cfg.post_command.clone(),
        }
    }

    /// Path of the write-ahead log DuckDB keeps next to the database.
    fn wal_path(&self) -> PathBuf {
        let mut s = self.path.as_os_str().to_owned();
        s.push(".wal");
        PathBuf::from(s)
    }

    async fn run_hook(
        &self,
        label: &str,
        command: &Option<String>,
        control: Option<&Control>,
    ) -> Result<(), SourceError> {
        if let Some(cmd) = command {
            tracing::info!(source = %self.name, hook = label, "running hook");
            let mut process = Command::new("sh");
            process.arg("-c").arg(cmd);
            let label = format!("{label} hook");
            if let Some(control) = control {
                super::process::run(&mut process, &label, control).await?;
            } else {
                run_command(&mut process, &label).await?;
            }
        }
        Ok(())
    }

    /// `copy` mode: export into a fresh database inside a temp dir.
    async fn copy_dump(&self, ctx: &RunContext) -> Result<Dump, SourceError> {
        let tmp = tempfile::Builder::new().prefix("noark-duckdb-").tempdir_in(&ctx.temp_dir)?;
        let dst = tmp.path().join("dump.duckdb");
        let sql = format!(
            "ATTACH '{}' AS src (READ_ONLY); ATTACH '{}' AS dst; COPY FROM DATABASE src TO dst;",
            sql_quote(&self.path),
            sql_quote(&dst)
        );
        let tool = super::process::version(&self.duckdb, &ctx.control).await.ok();
        if let Err(err) =
            super::process::run(Command::new(&self.duckdb).arg("-c").arg(&sql), &self.duckdb, &ctx.control)
                .await
        {
            return Err(match err {
                SourceError::Tool { stderr, .. } if stderr.to_ascii_lowercase().contains("lock") => {
                    SourceError::DatabaseLocked
                }
                other => other,
            });
        }
        let file = tokio::fs::File::open(&dst).await?;
        Ok(Dump { reader: Box::new(file), finish: None, tool_version: tool, guard: Some(Box::new(tmp)) })
    }

    /// `filecopy` mode: tar the database file and its WAL if present.
    async fn filecopy_dump(&self, ctx: &RunContext) -> Result<Dump, SourceError> {
        let mut entries = vec![Entry { path: self.path.clone(), is_file: true }];
        let wal = self.wal_path();
        if wal.is_file() {
            entries.push(Entry { path: wal, is_file: true });
        }
        let tool = super::process::version(&self.duckdb, &ctx.control).await.ok();
        let mut dump = stream_tar_controlled(entries, &ctx.control);
        dump.tool_version = tool;
        Ok(dump)
    }

    async fn open_owned(self, ctx: RunContext) -> Result<Dump, SourceError> {
        self.run_hook("pre_command", &self.pre_command, Some(&ctx.control)).await?;
        let result = match self.mode {
            DuckdbMode::Copy => self.copy_dump(&ctx).await,
            DuckdbMode::Filecopy => self.filecopy_dump(&ctx).await,
        };
        if let Ok(mut dump) = result {
            if self.mode == DuckdbMode::Filecopy {
                let finish = dump.finish.take().expect("tar completion");
                let completion = ctx.control.spawn(async move {
                    let result = finish.await;
                    let post = self.run_hook("post_command", &self.post_command, None).await;
                    result.and(post)
                });
                dump.finish = Some(Box::pin(receive(completion)));
                return Ok(dump);
            }
            self.run_hook("post_command", &self.post_command, None).await?;
            Ok(dump)
        } else {
            // A separate bounded cleanup command can resume a paused app even
            // after source cancellation. The parent remains tracked until done.
            if self.run_hook("post_command", &self.post_command, None).await.is_err() {
                tracing::error!(source = %self.name, "post_command failed after source failure");
            }
            result
        }
    }
}

/// Escape a path for a single-quoted SQL literal.
fn sql_quote(path: &Path) -> String {
    path.to_string_lossy().replace('\'', "''")
}

#[async_trait::async_trait]
impl Source for DuckdbSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> SourceKind {
        SourceKind::Duckdb
    }

    fn extension(&self) -> &'static str {
        match self.mode {
            DuckdbMode::Copy => "duckdb.zst",
            DuckdbMode::Filecopy => "duckdb.tar.zst",
        }
    }

    async fn preflight(&self) -> Result<PreflightReport, SourceError> {
        if !self.path.is_file() {
            return Err(SourceError::Io(std::io::Error::new(
                std::io::ErrorKind::NotFound,
                format!("{} is not a file", self.path.display()),
            )));
        }
        let size = std::fs::metadata(&self.path)?.len();
        let mut notes = vec![format!("{size} bytes, mode {:?}", self.mode)];
        if self.wal_path().is_file() {
            notes.push("a .wal file is present".into());
        }
        let tool_version = match self.mode {
            DuckdbMode::Copy => Some(tool_version(&self.duckdb).await?),
            DuckdbMode::Filecopy => tool_version(&self.duckdb).await.ok(),
        };
        if self.mode == DuckdbMode::Filecopy && self.pre_command.is_none() {
            notes.push("filecopy without pre_command: make sure nothing writes during backups".into());
        }
        Ok(PreflightReport { tool_version, notes })
    }

    async fn open(&self, ctx: &RunContext) -> Result<Dump, SourceError> {
        let guard = ctx.control.token.clone().drop_guard();
        let result = receive(ctx.control.spawn(self.clone().open_owned(ctx.clone()))).await;
        guard.disarm();
        result
    }
}

#[cfg(test)]
mod tests;
