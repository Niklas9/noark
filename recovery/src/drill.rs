//! `drill`: restore one artifact into a disposable PostgreSQL cluster.
//!
//! The default (and only) profile builds a fresh cluster from trusted server
//! binaries inside a private scratch directory. It listens on a Unix socket in
//! that 0700 directory only, never on TCP, and every tool runs with a cleared
//! environment, so no production DSN, password or read key is passed to it.
//! A backup can contain executable database definitions, so it is untrusted
//! input: the bootstrap superuser only creates an unprivileged role and an
//! empty database owned by it, and the restore and every assertion run as that
//! role, which cannot read or write server files or start programs. The server
//! process itself still runs as the companion's user. Only operator-configured
//! assertions run, never SQL from reports or metadata. Restored values and tool
//! diagnostics are not printed or stored. Everything created is removed afterwards.

use std::ffi::OsStr;
use std::path::Path;
use std::sync::Arc;
use std::time::Instant;

use serde::Serialize;

use crate::bucket::Bucket;
use crate::clock::Clock;
use crate::config::{AssertionSet, Config, RestoreProfile};
use crate::decode::Identities;
use crate::documents::Artifact;
use crate::ledger::{Activity, Destination, Evidence, Ledger, LedgerError, Level};
use crate::tools::{self, ToolError};
use crate::verify::{Target, VerifyError};

/// Bootstrap superuser of the disposable cluster; used only for setup.
const SUPERUSER: &str = "noark_drill";
/// Owns the restored database and runs everything that touches backup content.
const RESTORER: &str = "noark_restore";
const PORT: &str = "5432";
/// Unix socket paths are limited to 104–108 bytes depending on the system.
const MAX_SOCKET_PATH: usize = 100;

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct AssertionOutcome {
    pub name: String,
    pub passed: bool,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Drill {
    pub key: String,
    pub artifact_id: String,
    pub level: Option<Level>,
    pub failed: bool,
    pub reason: Option<String>,
    pub server_version: Option<String>,
    pub restore_ms: Option<u64>,
    pub assertions: Vec<AssertionOutcome>,
    /// False when something the attempt created could not be removed.
    pub cleaned_up: bool,
    /// The level this source's drills aim for: passed assertions when configured.
    pub goal: Level,
}

#[derive(Debug, thiserror::Error)]
pub enum DrillError {
    #[error("{0}")]
    NotConfigured(&'static str),
    #[error("no present artifact matches the selection")]
    NoCandidate,
    #[error("{0}")]
    Ledger(#[from] LedgerError),
    #[error("{0}")]
    Verify(#[from] VerifyError),
}

/// The newest present artifact (or `key`), preferring daily, then weekly, then monthly copies.
fn select(
    ledger: &Ledger,
    host: &str,
    source: &str,
    key: Option<&str>,
) -> Result<(Artifact, Destination), DrillError> {
    for entry in ledger.entries(host, source)? {
        let mut copies: Vec<Destination> =
            entry.destinations.into_iter().filter(|d| d.present && key.is_none_or(|k| k == d.key)).collect();
        copies.sort_by(|a, b| a.tier.cmp(&b.tier).then(a.key.cmp(&b.key)));
        if let Some(destination) = copies.into_iter().next() {
            return Ok((entry.artifact, destination));
        }
    }
    Err(DrillError::NoCandidate)
}

#[allow(clippy::too_many_arguments)]
pub async fn drill(
    config: &Config,
    bucket: &dyn Bucket,
    ledger: &Ledger,
    clock: &dyn Clock,
    identities: Arc<Identities>,
    host: &str,
    source: &str,
    key: Option<&str>,
) -> Result<Drill, DrillError> {
    let source_config = config
        .host(host)
        .and_then(|h| h.source(source))
        .ok_or(DrillError::NotConfigured("unknown host or source"))?;
    let profile = source_config
        .restore_profile
        .as_ref()
        .and_then(|name| config.restore_profile(name))
        .ok_or(DrillError::NotConfigured("source has no restore_profile"))?;
    let assertions = source_config.assertions.as_ref().and_then(|name| config.assertion_set(name));
    let (artifact, destination) = select(ledger, host, source, key)?;
    let started_at = clock.now();
    let deadline = Instant::now() + profile.timeout.to_std();
    let mut drill = Drill {
        key: destination.key.clone(),
        artifact_id: artifact.artifact_id.clone(),
        level: None,
        failed: false,
        reason: None,
        server_version: None,
        restore_ms: None,
        assertions: Vec::new(),
        cleaned_up: true,
        goal: if assertions.is_some() { Level::AssertionsPassed } else { Level::Restored },
    };
    let scratch =
        crate::fetch::scratch(&config.companion.scratch_dir, "drill-").map_err(|_| VerifyError::Scratch)?;
    let dump = scratch.path().join("dump");
    let size = artifact.bytes_stored.or(destination.size).unwrap_or(0);
    let target = Target { scratch: scratch.path(), decode: true, decoded_to: Some(&dump), deadline };
    let outcome =
        crate::verify::establish(config, bucket, ledger, &identities, &artifact, &destination, size, &target)
            .await?;
    (drill.level, drill.failed, drill.reason) = (outcome.level, outcome.failed, outcome.reason);
    if drill.level == Some(Level::Decoded) {
        restore(profile, assertions, scratch.path(), &dump, deadline.into(), &mut drill).await;
    }
    drill.cleaned_up = scratch.close().is_ok();
    let detail = serde_json::json!({
        "profile": profile.name,
        "assertion_set": source_config.assertions,
        "server_version": drill.server_version,
        "restore_ms": drill.restore_ms,
        "assertions": drill.assertions,
        "cleaned_up": drill.cleaned_up,
    });
    ledger.record_evidence(&Evidence {
        key: destination.key,
        identity: destination.identity,
        artifact_id: artifact.artifact_id,
        activity: Activity::Drill,
        level: drill.level,
        failed: drill.failed,
        reason: drill.reason.clone(),
        started_at,
        finished_at: clock.now(),
        bytes: artifact.bytes_uncompressed,
        detail,
    })?;
    Ok(drill)
}

fn stop(drill: &mut Drill, failed: bool, reason: &str) {
    drill.failed |= failed;
    drill.reason = Some(reason.into());
}

/// Run one tool step. A tool that cannot run, or exits non-zero, stops the
/// drill with `reason`; only `bad_bytes` steps mark the backup itself as failed.
async fn step(
    program: &Path,
    args: &[&OsStr],
    env: &[(&str, &OsStr)],
    deadline: tokio::time::Instant,
    drill: &mut Drill,
    reason: &str,
    bad_bytes: bool,
) -> Option<tools::Ran> {
    match tools::run(program, args, env, deadline).await {
        Ok(ran) if ran.success => Some(ran),
        Ok(_) => {
            stop(drill, bad_bytes, reason);
            None
        }
        Err(ToolError::Timeout) => {
            stop(drill, false, "budget_exhausted");
            None
        }
        Err(_) => {
            stop(drill, false, reason);
            None
        }
    }
}

/// The running postmaster, stopped with a fast shutdown of its whole process group.
struct Server {
    child: tokio::process::Child,
    grace: std::time::Duration,
}

impl Server {
    async fn stop(mut self) {
        // A server that already exited (and was reaped while waiting for it) needs no stopping.
        let Some(pid) = self.child.id().and_then(|id| rustix::process::Pid::from_raw(id as i32)) else {
            return;
        };
        let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::INT);
        if tokio::time::timeout(self.grace, self.child.wait()).await.is_err() {
            let _ = rustix::process::kill_process_group(pid, rustix::process::Signal::KILL);
        }
        let _ = self.child.wait().await;
    }
}

/// Fast shutdown normally takes seconds; a server that ignores it is killed.
const SHUTDOWN_GRACE: std::time::Duration = std::time::Duration::from_secs(30);

/// The only database in a cluster created for this attempt.
const DATABASE: &str = "restored";

async fn restore(
    profile: &RestoreProfile,
    assertions: Option<&AssertionSet>,
    scratch: &Path,
    dump: &Path,
    deadline: tokio::time::Instant,
    drill: &mut Drill,
) {
    let tool = |name: &str| profile.bindir.join(name);
    if ["initdb", "postgres", "pg_isready", "createdb", "pg_restore", "psql"]
        .iter()
        .any(|t| !tool(t).is_file())
    {
        return stop(drill, false, "tool_missing");
    }
    let env = [("PATH", profile.bindir.as_os_str()), ("LC_ALL", OsStr::new("C")), ("TZ", OsStr::new("UTC"))];
    if let Ok(version) = tools::run(&tool("postgres"), &[OsStr::new("--version")], &env, deadline).await {
        drill.server_version =
            Some(String::from_utf8_lossy(&version.stdout).trim().chars().take(200).collect());
    }
    // The private scratch directory doubles as the socket directory; nothing listens on TCP.
    if scratch.join(format!(".s.PGSQL.{PORT}")).as_os_str().len() > MAX_SOCKET_PATH {
        return stop(drill, false, "socket_path_too_long");
    }
    let data = scratch.join("data");
    let init = ["-D".as_ref(), data.as_os_str(), "-U".as_ref(), SUPERUSER.as_ref(), "--auth=trust".as_ref()];
    let init =
        [&init[..], &["--no-locale", "--encoding=UTF8", "--no-instructions", "--no-sync"].map(OsStr::new)]
            .concat();
    if step(&tool("initdb"), &init, &env, deadline, drill, "cluster_init_failed", false).await.is_none() {
        return;
    }
    let listen = [
        "-k".as_ref(),
        scratch.as_os_str(),
        "-p".as_ref(),
        PORT.as_ref(),
        "-c".as_ref(),
        "listen_addresses=".as_ref(),
    ];
    let server_args =
        [&["-D".as_ref(), data.as_os_str()][..], &listen, &["-c", "fsync=off"].map(OsStr::new)].concat();
    let mut command = tools::command(&tool("postgres"), &server_args, &env);
    command.stdout(std::process::Stdio::null()).process_group(0);
    let Ok(child) = command.spawn() else {
        return stop(drill, false, "cluster_start_failed");
    };
    let mut server = Server { child, grace: SHUTDOWN_GRACE };
    run_against(&tool, &env, scratch, dump, assertions, deadline, &mut server.child, drill).await;
    server.stop().await;
}

/// Wait for the cluster, then create a fresh database, restore and assert.
#[allow(clippy::too_many_arguments)]
async fn run_against(
    tool: &dyn Fn(&str) -> std::path::PathBuf,
    env: &[(&str, &OsStr)],
    socket: &Path,
    dump: &Path,
    assertions: Option<&AssertionSet>,
    deadline: tokio::time::Instant,
    server: &mut tokio::process::Child,
    drill: &mut Drill,
) {
    let host = ["-h".as_ref(), socket.as_os_str(), "-p".as_ref(), PORT.as_ref()];
    let admin = [&host[..], &["-U".as_ref(), SUPERUSER.as_ref()]].concat();
    let connection = [&host[..], &["-U".as_ref(), RESTORER.as_ref()]].concat();
    let ready = [&["-q".as_ref()][..], &admin].concat();
    // Not ready yet is normal; a server that exited will never be, and the
    // deadline ends any other wait as a timed-out run.
    loop {
        if !matches!(server.try_wait(), Ok(None)) {
            return stop(drill, false, "cluster_start_failed");
        }
        match tools::run(&tool("pg_isready"), &ready, env, deadline).await {
            Ok(ran) if ran.success => break,
            Ok(_) => tokio::time::sleep(std::time::Duration::from_millis(100)).await,
            Err(_) => return stop(drill, false, "budget_exhausted"),
        }
    }
    let role =
        format!("CREATE ROLE {RESTORER} LOGIN NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS");
    let quiet = ["-X", "-q", "-v", "ON_ERROR_STOP=1"].map(OsStr::new);
    let create_role =
        [&quiet[..], &admin, &["-d".as_ref(), "postgres".as_ref(), "-c".as_ref(), role.as_ref()]].concat();
    if step(&tool("psql"), &create_role, env, deadline, drill, "database_create_failed", false)
        .await
        .is_none()
    {
        return;
    }
    let create = [&admin[..], &["-O".as_ref(), RESTORER.as_ref(), DATABASE.as_ref()]].concat();
    if step(&tool("createdb"), &create, env, deadline, drill, "database_create_failed", false).await.is_none()
    {
        return;
    }
    let target = [&connection[..], &["-d".as_ref(), DATABASE.as_ref()]].concat();
    let fixed = ["--exit-on-error", "--no-owner", "--no-privileges"].map(OsStr::new);
    let restore_args = [&fixed[..], &target, &[dump.as_os_str()]].concat();
    let started = Instant::now();
    let restored =
        step(&tool("pg_restore"), &restore_args, env, deadline, drill, "restore_failed", true).await;
    drill.restore_ms = Some(u64::try_from(started.elapsed().as_millis()).unwrap_or(u64::MAX));
    if restored.is_none() {
        return;
    }
    drill.level = Some(Level::Restored);
    for check in assertions.map_or(&[][..], |set| &set.checks[..]) {
        let options = ["-X", "-A", "-t", "-q", "-v", "ON_ERROR_STOP=1"].map(OsStr::new);
        let query = [&options[..], &target, &["-c".as_ref(), check.sql.as_ref()]].concat();
        let failure = format!("assertion_failed:{}", check.name);
        // The value is compared, never printed or stored: it is restored data.
        let ran = step(&tool("psql"), &query, env, deadline, drill, &failure, true).await;
        let passed =
            ran.is_some_and(|ran| String::from_utf8_lossy(&ran.stdout).trim() == check.expect.trim());
        drill.assertions.push(AssertionOutcome { name: check.name.clone(), passed });
        if !passed {
            stop(drill, true, &failure);
            return;
        }
    }
    if assertions.is_some() {
        drill.level = Some(Level::AssertionsPassed);
    }
}

#[cfg(test)]
mod tests;
