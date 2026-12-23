//! Trusted external tools, run as argument arrays with a cleared environment.
//!
//! Nothing here goes through a shell, and no environment is inherited, so a
//! production DSN, password or key in the companion's own environment can
//! never reach a restore drill. Standard error is discarded: database tools
//! echo SQL and data in their errors. Standard output is kept up to a bound.

use std::ffi::OsStr;
use std::path::Path;
use std::process::Stdio;

use tokio::io::AsyncReadExt;

pub const MAX_OUTPUT: usize = 64 * 1024;

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Ran {
    pub success: bool,
    pub stdout: Vec<u8>,
    /// More output arrived than the bound kept.
    pub truncated: bool,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ToolError {
    #[error("required tool is missing")]
    Missing,
    #[error("tool exceeded its time budget")]
    Timeout,
    #[error("cannot run tool")]
    Failed,
}

pub fn command(program: &Path, args: &[&OsStr], env: &[(&str, &OsStr)]) -> tokio::process::Command {
    let mut command = tokio::process::Command::new(program);
    command
        .args(args)
        .env_clear()
        .envs(env.iter().copied())
        .stdin(Stdio::null())
        .stderr(Stdio::null())
        .kill_on_drop(true);
    command
}

pub async fn run(
    program: &Path,
    args: &[&OsStr],
    env: &[(&str, &OsStr)],
    deadline: tokio::time::Instant,
) -> Result<Ran, ToolError> {
    run_bounded(program, args, env, deadline, MAX_OUTPUT).await
}

/// [`run`], keeping at most `limit` bytes of standard output.
pub async fn run_bounded(
    program: &Path,
    args: &[&OsStr],
    env: &[(&str, &OsStr)],
    deadline: tokio::time::Instant,
    limit: usize,
) -> Result<Ran, ToolError> {
    let mut child =
        command(program, args, env).stdout(Stdio::piped()).spawn().map_err(|e| match e.kind() {
            std::io::ErrorKind::NotFound => ToolError::Missing,
            _ => ToolError::Failed,
        })?;
    let mut stdout = child.stdout.take().expect("stdout is piped");
    let work = async {
        let mut kept = Vec::new();
        let mut truncated = false;
        let mut buffer = [0; 8192];
        loop {
            let n = stdout.read(&mut buffer).await?;
            if n == 0 {
                break;
            }
            // Keep draining past the bound so the tool never blocks on a full pipe.
            let room = limit.saturating_sub(kept.len());
            truncated |= n > room;
            kept.extend_from_slice(&buffer[..n.min(room)]);
        }
        let status = child.wait().await?;
        Ok::<_, std::io::Error>(Ran { success: status.success(), stdout: kept, truncated })
    };
    match tokio::time::timeout_at(deadline, work).await {
        Ok(ran) => ran.map_err(|_| ToolError::Failed),
        Err(_) => {
            let _ = child.kill().await;
            Err(ToolError::Timeout)
        }
    }
}

#[cfg(test)]
mod tests;
