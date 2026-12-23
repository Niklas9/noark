//! Supervised Unix process groups with bounded diagnostic buffers.

use std::process::{ExitStatus, Stdio};
use std::time::Duration;

use tokio::io::{AsyncRead, AsyncReadExt};
use tokio::process::{ChildStdout, Command};
use tokio::sync::oneshot;

use super::SourceError;
use super::control::{Control, receive};

const DIAGNOSTIC_LIMIT: usize = 64 * 1024;
const POLL_INTERVAL: Duration = Duration::from_millis(250);
pub const AUXILIARY_TIMEOUT: Duration = Duration::from_secs(30);

/// Keep draining after the memory limit, so a verbose child cannot deadlock.
pub(crate) async fn bounded_output(mut reader: impl AsyncRead + Unpin) -> std::io::Result<Vec<u8>> {
    let mut kept = Vec::new();
    let mut buf = [0; 8192];
    loop {
        let n = reader.read(&mut buf).await?;
        if n == 0 {
            return Ok(kept);
        }
        kept.extend_from_slice(&buf[..n.min(DIAGNOSTIC_LIMIT - kept.len())]);
    }
}

pub struct Process {
    pub stdout: ChildStdout,
    pub completion: oneshot::Receiver<Result<(ExitStatus, Vec<u8>), SourceError>>,
}

pub fn start(cmd: &mut Command, program: &str, control: &Control) -> Result<Process, SourceError> {
    control.check(0)?;
    let mut child = cmd
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .process_group(0)
        .kill_on_drop(true)
        .spawn()
        .map_err(|source| SourceError::Spawn { program: program.into(), source })?;
    let pid =
        rustix::process::Pid::from_raw(child.id().expect("spawned child") as i32).expect("positive child id");
    let stdout = child.stdout.take().expect("stdout is piped");
    let stderr = child.stderr.take().expect("stderr is piped");
    let program = program.to_owned();
    let worker_control = control.clone();
    // A separate completion channel detects a dropped consumer even while the
    // worker retains its own Control and waits for a child with no output.
    let (mut tx, completion) = oneshot::channel();
    control.spawn(async move {
        let outcome = tokio::select! {
            result = async { tokio::try_join!(child.wait(), bounded_output(stderr)) } => result.map_err(SourceError::Io),
            _ = tx.closed() => Err(SourceError::Cancelled),
            error = monitor(&worker_control) => Err(error),
        };
        // Source tools are finite jobs; descendants must not continue writing
        // after the direct child has finished, even on a successful exit.
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        if outcome.is_err() {
            let _ = child.kill().await;
            // wait also reaps a child that exited between the signal and kill.
            let _ = child.wait().await;
        }
        let outcome = outcome.and_then(|(status, stderr)| {
            if status.success() {
                Ok((status, stderr))
            } else {
                Err(SourceError::Tool {
                    program,
                    status: status.to_string(),
                    stderr: String::from_utf8_lossy(&stderr).trim().into(),
                })
            }
        });
        let _ = tx.send(outcome);
    });
    Ok(Process { stdout, completion })
}

async fn monitor(control: &Control) -> SourceError {
    loop {
        if let Err(error) = control.check(0) {
            return error;
        }
        tokio::select! {
            _ = control.token.cancelled() => return SourceError::Cancelled,
            _ = tokio::time::sleep(POLL_INTERVAL) => {}
        }
    }
}

pub async fn run(
    cmd: &mut Command,
    program: &str,
    control: &Control,
) -> Result<std::process::Output, SourceError> {
    let process = start(cmd, program, control)?;
    let (stdout, (status, stderr)) = tokio::try_join!(
        async { bounded_output(process.stdout).await.map_err(SourceError::Io) },
        receive(process.completion)
    )?;
    Ok(std::process::Output { status, stdout, stderr })
}

pub async fn version(program: &str, control: &Control) -> Result<String, SourceError> {
    let output = run(Command::new(program).arg("--version"), program, control).await?;
    Ok(String::from_utf8_lossy(&output.stdout).lines().next().unwrap_or("").trim().into())
}

#[cfg(test)]
mod tests;
