//! PostgreSQL source: streams `pg_dump --format=custom` straight from its stdout.

use std::process::Stdio;

use tokio::process::Command;

use super::{Dump, PreflightReport, RunContext, Source, SourceError, SourceKind, run_command, tool_version};
use crate::config::PostgresConfig;

#[derive(Debug, Clone)]
pub struct PostgresSource {
    name: String,
    dsn: String,
    pg_dump: String,
    extra_args: Vec<String>,
}

impl PostgresSource {
    pub fn new(cfg: &PostgresConfig) -> Self {
        PostgresSource {
            name: cfg.name.clone(),
            dsn: cfg.dsn.clone(),
            pg_dump: cfg.pg_dump.clone(),
            extra_args: cfg.extra_args.clone(),
        }
    }

    /// The dump command. `--compress=0` because zstd runs downstream;
    /// compressing twice only burns CPU.
    fn dump_command(&self) -> Command {
        let mut cmd = Command::new(&self.pg_dump);
        cmd.args(["--format=custom", "--compress=0"]).args(&self.extra_args).arg(&self.dsn);
        cmd
    }
}

#[async_trait::async_trait]
impl Source for PostgresSource {
    fn name(&self) -> &str {
        &self.name
    }

    fn kind(&self) -> SourceKind {
        SourceKind::Postgres
    }

    fn extension(&self) -> &'static str {
        "pgdump.zst"
    }

    /// `pg_dump --version`, then a schema-only dump to /dev/null as a cheap
    /// connectivity and permission check.
    async fn preflight(&self) -> Result<PreflightReport, SourceError> {
        let version = tool_version(&self.pg_dump).await?;
        let mut cmd = Command::new(&self.pg_dump);
        cmd.args(["--schema-only", "--format=plain"])
            .args(&self.extra_args)
            .arg(&self.dsn)
            .stdout(Stdio::null());
        run_command(&mut cmd, &self.pg_dump).await?;
        Ok(PreflightReport { tool_version: Some(version), notes: vec!["schema-only dump succeeded".into()] })
    }

    async fn open(&self, ctx: &RunContext) -> Result<Dump, SourceError> {
        // Best effort: a missing --version does not stop a dump that would work.
        let tool = super::process::version(&self.pg_dump, &ctx.control).await.ok();
        let child = super::process::start(&mut self.dump_command(), &self.pg_dump, &ctx.control)?;
        let finish = Box::pin(async move {
            super::control::receive(child.completion).await?;
            Ok(())
        });
        Ok(Dump { reader: Box::new(child.stdout), finish: Some(finish), tool_version: tool, guard: None })
    }
}

#[cfg(test)]
mod tests;
