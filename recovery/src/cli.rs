//! Command-line interface: parsing, logging, dispatch and exit codes.
//!
//! Exit codes: 0 when the requested work or evidence is satisfied, 1 for an
//! invocation or setup failure, 2 when evidence is unsatisfied or unknown.

use std::ffi::OsString;
use std::io::Write;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::clock::Clock;
use crate::config::{Config, DEFAULT_PATH};

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Exit {
    Satisfied,
    Setup,
    Unsatisfied,
}

impl Exit {
    pub fn code(self) -> u8 {
        match self {
            Exit::Satisfied => 0,
            Exit::Setup => 1,
            Exit::Unsatisfied => 2,
        }
    }
}

/// Independent, read-only verification and recovery for noark buckets.
#[derive(Debug, Parser)]
#[command(name = "noark-recovery", version, about, long_about = None)]
pub struct Cli {
    /// Path to the trusted inventory.
    #[arg(long, global = true, value_name = "PATH", default_value = DEFAULT_PATH)]
    pub config: PathBuf,
    /// Log format on stderr.
    #[arg(long, global = true, value_enum, default_value_t = LogFormat::Human)]
    pub log_format: LogFormat,
    #[command(subcommand)]
    pub command: Command,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, ValueEnum)]
pub enum LogFormat {
    Human,
    Json,
}

#[derive(Debug, Subcommand)]
pub enum Command {
    /// Refresh the catalogue: list reports and backup prefixes, read new reports.
    Scan {
        #[arg(long)]
        json: bool,
    },
    /// Evaluate the health of expected sources from the catalogue; no network access.
    Check {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        source: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Download stored objects within budget; check length and SHA-256, then decode.
    Verify {
        #[arg(long)]
        host: Option<String>,
        #[arg(long)]
        source: Option<String>,
        /// Verify only this stored object.
        #[arg(long)]
        key: Option<String>,
        /// Check stored bytes only; skip decryption and decoding.
        #[arg(long)]
        no_decode: bool,
        /// Override `verification.max_bytes` for this run.
        #[arg(long, value_parser = parse_size)]
        max_bytes: Option<u64>,
        /// Override `verification.max_duration` for this run.
        #[arg(long, value_parser = parse_duration)]
        max_duration: Option<std::time::Duration>,
        #[arg(long)]
        json: bool,
    },
    /// Restore one verified artifact into a disposable PostgreSQL cluster and run assertions.
    Drill {
        #[arg(long)]
        host: String,
        #[arg(long)]
        source: String,
        /// Drill this stored object instead of the newest one.
        #[arg(long)]
        key: Option<String>,
        #[arg(long)]
        json: bool,
    },
    /// Choose a recovery point, or prepare a verified recovery bundle.
    Recover {
        #[command(subcommand)]
        command: RecoverCommand,
    },
    /// Clear one recorded anomaly after investigating it.
    Acknowledge {
        #[arg(long)]
        host: String,
        #[arg(long)]
        kind: String,
        #[arg(long)]
        subject: String,
    },
    /// Print the version.
    Version,
}

#[derive(Debug, Subcommand)]
pub enum RecoverCommand {
    /// Select a recovery point from the catalogue and write a plan; downloads nothing.
    Plan {
        #[arg(long)]
        host: String,
        #[arg(long)]
        source: String,
        /// Newest capture at or before this RFC 3339 instant.
        #[arg(long)]
        at_or_before: Option<jiff::Timestamp>,
        /// Prefer this tier's copy: daily, weekly or monthly.
        #[arg(long, value_parser = parse_tier)]
        tier: Option<crate::keys::Tier>,
        /// observed, stored_bytes_verified, decoded, restored or assertions_passed.
        #[arg(long, value_parser = parse_level, default_value = "observed")]
        min_evidence: crate::ledger::Level,
        /// New file to write the plan to (mode 0600).
        #[arg(long)]
        output: PathBuf,
        #[arg(long)]
        json: bool,
    },
    /// Retrieve, verify and decode the planned object into a new bundle directory.
    Prepare {
        #[arg(long)]
        plan: PathBuf,
        /// Directory to create; it must not exist.
        #[arg(long)]
        target: PathBuf,
        /// On a decoding failure, keep the verified stored archive as TARGET.download.
        #[arg(long)]
        keep_download: bool,
        #[arg(long, value_parser = parse_duration, default_value = "24h")]
        max_duration: std::time::Duration,
        #[arg(long)]
        json: bool,
    },
}

fn parse_tier(text: &str) -> Result<crate::keys::Tier, String> {
    crate::keys::Tier::parse(text).ok_or_else(|| "use daily, weekly or monthly".into())
}

fn parse_level(text: &str) -> Result<crate::ledger::Level, String> {
    crate::ledger::Level::parse(text).ok_or_else(|| "unknown evidence level".into())
}

fn parse_size(text: &str) -> Result<u64, String> {
    crate::units::ByteSize::parse(text).map(|size| size.0).map_err(String::from)
}

fn parse_duration(text: &str) -> Result<std::time::Duration, String> {
    crate::units::Duration::parse(text).map(|d| d.to_std())
}

pub fn init_logging(format: LogFormat) {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr);
    let _ = match format {
        LogFormat::Human => builder.try_init(),
        LogFormat::Json => builder.json().try_init(),
    };
}

pub fn main_entry<I, T>(args: I) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(error) => {
            let _ = error.print();
            return if error.use_stderr() { Exit::Setup.code() } else { Exit::Satisfied.code() };
        }
    };
    init_logging(cli.log_format);
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    let mut stdout = std::io::stdout().lock();
    match runtime.block_on(execute(&cli, &mut stdout)) {
        Ok(exit) => exit.code(),
        Err(error) => {
            tracing::error!(error = %error, "command failed");
            Exit::Setup.code()
        }
    }
}

pub fn bucket(config: &Config) -> anyhow::Result<crate::bucket::S3Bucket> {
    let credentials = crate::credentials::load_from_process_env(config.storage.credentials_file.as_deref())?;
    Ok(crate::bucket::S3Bucket::new(&config.storage, &credentials)?)
}

pub fn emit(
    out: &mut dyn Write,
    json: bool,
    value: &impl serde::Serialize,
    human: &[String],
) -> anyhow::Result<()> {
    if json {
        serde_json::to_writer(&mut *out, value)?;
        writeln!(out)?;
    } else {
        for line in human {
            writeln!(out, "{line}")?;
        }
    }
    Ok(())
}

pub async fn execute(cli: &Cli, out: &mut dyn Write) -> anyhow::Result<Exit> {
    match &cli.command {
        Command::Version => {
            writeln!(out, "noark-recovery {}", env!("CARGO_PKG_VERSION"))?;
            Ok(Exit::Satisfied)
        }
        Command::Scan { json } => {
            let config = Config::load(&cli.config)?;
            let bucket = bucket(&config)?;
            let mut ledger = crate::ledger::Ledger::open(&config.companion.ledger)?;
            let summary =
                crate::scan::scan(&config, &bucket, &mut ledger, &crate::clock::SystemClock).await?;
            let human: Vec<String> = summary
                .iter()
                .map(|h| {
                    format!(
                        "{}: {} reports read, {} rejected, {} objects listed, {} metadata reads, {}",
                        h.host,
                        h.reports_read,
                        h.reports_rejected,
                        h.objects_listed,
                        h.metadata_read,
                        h.failure.as_deref().map_or("complete".into(), |f| format!("incomplete ({f})"))
                    )
                })
                .collect();
            emit(out, *json, &serde_json::json!({"schema_version": 1, "hosts": summary}), &human)?;
            Ok(if summary.iter().all(|h| h.failure.is_none()) { Exit::Satisfied } else { Exit::Unsatisfied })
        }
        Command::Check { host, source, json } => {
            let config = Config::load(&cli.config)?;
            let mut ledger = crate::ledger::Ledger::open(&config.companion.ledger)?;
            let now = crate::clock::SystemClock.now();
            let health = crate::health::check(&config, &mut ledger, now, host.as_deref(), source.as_deref())?;
            let mut human = Vec::new();
            for s in &health.sources {
                human.push(format!(
                    "{}/{}: {} (newest capture {}, {} unverified copies)",
                    s.host,
                    s.source,
                    if s.satisfied { "satisfied" } else { "NOT satisfied" },
                    s.newest_capture.map_or("none".into(), |t| t.to_string()),
                    s.unverified_destinations
                ));
                for d in s.dimensions.iter().filter(|d| d.state != crate::health::State::Ok || d.changed) {
                    human.push(format!(
                        "  {}: {}{}{}",
                        d.name,
                        d.state.as_str(),
                        d.reason.as_deref().map_or(String::new(), |r| format!(" ({r})")),
                        if d.changed { " [changed]" } else { "" }
                    ));
                }
            }
            emit(out, *json, &health, &human)?;
            Ok(if health.satisfied { Exit::Satisfied } else { Exit::Unsatisfied })
        }
        Command::Verify { host, source, key, no_decode, max_bytes, max_duration, json } => {
            let config = Config::load(&cli.config)?;
            let identities = if *no_decode {
                crate::decode::Identities::none()
            } else {
                crate::decode::Identities::load(&config.companion.identity_files)?
            };
            let bucket = bucket(&config)?;
            let ledger = crate::ledger::Ledger::open(&config.companion.ledger)?;
            let options = crate::verify::Options {
                host: host.clone(),
                source: source.clone(),
                key: key.clone(),
                decode: !*no_decode,
                max_bytes: max_bytes.unwrap_or(config.verification.max_bytes.0),
                max_duration: max_duration.unwrap_or(config.verification.max_duration.to_std()),
            };
            let clock = crate::clock::SystemClock;
            let summary = crate::verify::verify(
                &config,
                &bucket,
                &ledger,
                &clock,
                std::sync::Arc::new(identities),
                &options,
            )
            .await?;
            let wanted = if *no_decode {
                crate::ledger::Level::StoredBytesVerified
            } else {
                crate::ledger::Level::Decoded
            };
            let mut human: Vec<String> = summary
                .attempts
                .iter()
                .map(|a| {
                    format!(
                        "{}: {}{}{}",
                        a.key,
                        a.level.map_or("no evidence", |l| l.as_str()),
                        a.reason.as_deref().map_or(String::new(), |r| format!(" ({r})")),
                        if a.failed { " FAILED" } else { "" }
                    )
                })
                .collect();
            human.push(format!(
                "{} verified, {} deferred by budget",
                summary.attempts.len(),
                summary.deferred
            ));
            emit(out, *json, &serde_json::json!({"schema_version": 1, "verification": summary}), &human)?;
            let satisfied =
                summary.attempts.iter().all(|a| !a.failed && a.level.is_some_and(|l| l >= wanted));
            Ok(if satisfied { Exit::Satisfied } else { Exit::Unsatisfied })
        }
        Command::Drill { host, source, key, json } => {
            let config = Config::load(&cli.config)?;
            let identities = crate::decode::Identities::load(&config.companion.identity_files)?;
            let bucket = bucket(&config)?;
            let ledger = crate::ledger::Ledger::open(&config.companion.ledger)?;
            let clock = crate::clock::SystemClock;
            let identities = std::sync::Arc::new(identities);
            let drill = match crate::drill::drill(
                &config,
                &bucket,
                &ledger,
                &clock,
                identities,
                host,
                source,
                key.as_deref(),
            )
            .await
            {
                Err(crate::drill::DrillError::NoCandidate) => {
                    writeln!(out, "{host}/{source}: no present artifact to drill")?;
                    return Ok(Exit::Unsatisfied);
                }
                other => other?,
            };
            let human = vec![format!(
                "{}: {}{}{} (restore {} ms, server {}, cleaned up: {})",
                drill.key,
                drill.level.map_or("no evidence", |l| l.as_str()),
                drill.reason.as_deref().map_or(String::new(), |r| format!(" ({r})")),
                if drill.failed { " FAILED" } else { "" },
                drill.restore_ms.map_or("-".into(), |ms| ms.to_string()),
                drill.server_version.as_deref().unwrap_or("unknown"),
                drill.cleaned_up
            )];
            emit(out, *json, &serde_json::json!({"schema_version": 1, "drill": drill}), &human)?;
            Ok(if !drill.failed && drill.level == Some(drill.goal) {
                Exit::Satisfied
            } else {
                Exit::Unsatisfied
            })
        }
        Command::Recover {
            command: RecoverCommand::Plan { host, source, at_or_before, tier, min_evidence, output, json },
        } => {
            let config = Config::load(&cli.config)?;
            let ledger = crate::ledger::Ledger::open(&config.companion.ledger)?;
            let request = crate::recover::Request {
                host,
                source,
                at_or_before: *at_or_before,
                tier: *tier,
                min_evidence: *min_evidence,
            };
            let plan = match crate::recover::plan(&config, &ledger, crate::clock::SystemClock.now(), &request)
            {
                Err(crate::recover::RecoverError::NoCandidate) => {
                    writeln!(out, "{host}/{source}: no present artifact meets the selection")?;
                    return Ok(Exit::Unsatisfied);
                }
                other => other?,
            };
            {
                use std::os::unix::fs::OpenOptionsExt;
                let mut file =
                    std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(output)?;
                serde_json::to_writer_pretty(&mut file, &plan)?;
                writeln!(file)?;
            }
            let mut human = crate::recover::explain(&plan);
            human.push(format!("plan written to {}", output.display()));
            let value = serde_json::json!({"schema_version": 1, "plan": plan, "explanation": crate::recover::explain(&plan)});
            emit(out, *json, &value, &human)?;
            Ok(Exit::Satisfied)
        }
        Command::Recover {
            command: RecoverCommand::Prepare { plan, target, keep_download, max_duration, json },
        } => {
            let config = Config::load(&cli.config)?;
            let identities =
                std::sync::Arc::new(crate::decode::Identities::load(&config.companion.identity_files)?);
            let bucket = bucket(&config)?;
            let ledger = crate::ledger::Ledger::open(&config.companion.ledger)?;
            let clock = crate::clock::SystemClock;
            let result = crate::recover::prepare(
                &config,
                &bucket,
                &ledger,
                &clock,
                identities,
                plan,
                target,
                *keep_download,
                *max_duration,
            )
            .await;
            let prepared = match result {
                Err(crate::recover::RecoverError::Unverified(reason)) => {
                    writeln!(out, "not prepared: {reason}")?;
                    return Ok(Exit::Unsatisfied);
                }
                other => other?,
            };
            let human = vec![
                format!("prepared {} ({} decoded bytes)", prepared.target.display(), prepared.decoded_bytes),
                format!("follow {}", prepared.target.join("RESTORE.md").display()),
            ];
            emit(out, *json, &serde_json::json!({"schema_version": 1, "prepared": prepared}), &human)?;
            Ok(Exit::Satisfied)
        }
        Command::Acknowledge { host, kind, subject } => {
            // Every scan recomputes them; they clear when the manifest or the inventory is corrected.
            anyhow::ensure!(
                kind != "manifest_disagreement",
                "manifest disagreements cannot be acknowledged; correct the manifest or the inventory"
            );
            let config = Config::load(&cli.config)?;
            let ledger = crate::ledger::Ledger::open(&config.companion.ledger)?;
            let now = crate::clock::SystemClock.now();
            anyhow::ensure!(ledger.acknowledge_anomaly(host, kind, subject, now)?, "no such anomaly");
            writeln!(out, "acknowledged {kind} {subject} on {host}")?;
            Ok(Exit::Satisfied)
        }
    }
}

#[cfg(test)]
mod tests;
