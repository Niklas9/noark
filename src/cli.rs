//! Command-line interface: argument parsing, logging setup, dispatch.

use std::ffi::OsString;
use std::path::PathBuf;

use clap::{Parser, Subcommand, ValueEnum};

use crate::commands;
use crate::config::{Config, DEFAULT_PATH};
use crate::credentials;
use crate::exit::ExitCode;
use crate::storage::s3::S3Storage;

/// Add-only backups to S3-compatible storage.
#[derive(Debug, Parser)]
#[command(name = "noark", version, about, long_about = None)]
pub struct Cli {
    /// Path to the TOML config file.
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
    /// Replay the spool, then back up every due source.
    Run {
        /// Only back up the named source(s). Repeatable.
        #[arg(long, value_name = "NAME")]
        only: Vec<String>,
        /// Preflight and print the keys that would be written; upload nothing.
        #[arg(long)]
        dry_run: bool,
        /// Print exactly one final invocation result on stdout.
        #[arg(long, conflicts_with = "dry_run")]
        result_json: bool,
    },
    /// Validate config, preflight every source, and PUT a probe object.
    Check,
    /// Print the manifest that would be uploaded.
    Manifest,
    /// Inspect local state without credentials, network access or source preflight.
    Status {
        #[arg(long, value_name = "NAME")]
        only: Vec<String>,
        #[arg(long)]
        json: bool,
    },
    /// Inspect or maintain the local upload queue.
    Spool {
        #[command(subcommand)]
        command: commands::spool::SpoolCommand,
    },
    /// Print the version.
    Version,
}

/// Set up `tracing` once. Safe to call repeatedly (later calls are no-ops).
pub fn init_logging(format: LogFormat) {
    use tracing_subscriber::EnvFilter;
    let filter = EnvFilter::try_from_default_env().unwrap_or_else(|_| EnvFilter::new("info"));
    let builder = tracing_subscriber::fmt().with_env_filter(filter).with_writer(std::io::stderr);
    let result = match format {
        LogFormat::Human => builder.try_init(),
        LogFormat::Json => builder.json().try_init(),
    };
    // Already initialised (tests call this many times): keep the first subscriber.
    let _ = result;
}

/// Entry point shared by `main` and the tests. Returns the process exit code.
pub fn main_entry<I, T>(args: I) -> u8
where
    I: IntoIterator<Item = T>,
    T: Into<OsString> + Clone,
{
    let cli = match Cli::try_parse_from(args) {
        Ok(cli) => cli,
        Err(e) => {
            // clap prints --help / --version itself with exit 0, usage errors with exit 2;
            // noark documents usage errors as exit 1.
            let _ = e.print();
            return if e.use_stderr() { ExitCode::Config.code() } else { ExitCode::Success.code() };
        }
    };
    init_logging(cli.log_format);
    let runtime = tokio::runtime::Builder::new_multi_thread().enable_all().build().expect("tokio runtime");
    match runtime.block_on(dispatch(cli)) {
        Ok(code) => code.code(),
        Err(e) => {
            tracing::error!(error = %e, "command failed");
            ExitCode::Config.code()
        }
    }
}

fn build_storage(config: &Config) -> anyhow::Result<S3Storage> {
    let creds = credentials::load_from_process_env(config.storage.credentials_file.as_deref())?;
    Ok(S3Storage::new(&config.storage, &creds)?)
}

/// Load the config and build the clock; shared by every subcommand that needs them.
fn context(cli: &Cli) -> anyhow::Result<(Config, Box<dyn crate::clock::Clock>)> {
    let config = Config::load(&cli.config)?;
    let clock = crate::clock::default_clock()?;
    Ok((config, clock))
}

async fn dispatch(cli: Cli) -> anyhow::Result<ExitCode> {
    let mut stdout = std::io::stdout().lock();
    match &cli.command {
        Command::Version => {
            use std::io::Write;
            writeln!(stdout, "noark {}", crate::VERSION)?;
            Ok(ExitCode::Success)
        }
        Command::Manifest => {
            let (config, clock) = context(&cli)?;
            commands::manifest::print(&config, &*clock, &mut stdout)
        }
        Command::Status { only, json } => {
            let config = Config::load_for_inspection(&cli.config)?;
            let clock = crate::clock::default_clock()?;
            commands::status::print(&config, only, &*clock, *json, &mut stdout)
        }
        Command::Spool { command } => {
            let config = Config::load_for_inspection(&cli.config)?;
            let clock = crate::clock::default_clock()?;
            let storage = if matches!(command, commands::spool::SpoolCommand::Retry { .. }) {
                Some(build_storage(&config)?)
            } else {
                None
            };
            commands::spool::execute(
                &config,
                command,
                &*clock,
                storage.as_ref().map(|s| s as &dyn crate::storage::Storage),
                &mut stdout,
            )
            .await
        }
        Command::Check => {
            let (config, clock) = context(&cli)?;
            let storage = build_storage(&config)?;
            commands::check::check(&config, &*clock, &storage, &mut stdout).await
        }
        Command::Run { only, dry_run: true, .. } => {
            let (config, clock) = context(&cli)?;
            commands::run::dry_run(&config, only, &*clock, &mut stdout).await
        }
        Command::Run { only, dry_run: false, result_json } => {
            let result = async {
                let (config, clock) = context(&cli)?;
                commands::select_sources(&config, only)?;
                let storage = build_storage(&config)?;
                commands::run::run_result(&config, only, &*clock, &storage).await
            }
            .await;
            let result = result.unwrap_or_else(|_| {
                tracing::error!("cannot start run: check configuration, credentials and local directories");
                crate::result::InvocationResult::early(ExitCode::Config, crate::result::Reason::SetupFailed)
            });
            if *result_json {
                use std::io::Write;
                serde_json::to_writer(&mut stdout, &result)?;
                writeln!(stdout)?;
            }
            Ok(result.code())
        }
    }
}

#[cfg(test)]
mod tests;
