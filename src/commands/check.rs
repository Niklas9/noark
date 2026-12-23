//! `noark check`: validate config (already done at load), preflight every
//! source, report the spool, and PUT a probe object to prove credentials,
//! endpoint, bucket and addressing style without any read or list rights.

use std::io::Write;

use crate::clock::{Clock, key_timestamp};
use crate::config::Config;
use crate::exit::ExitCode;
use crate::sources;
use crate::spool::Spool;
use crate::storage::{ObjectMetadata, Storage};
use crate::tier::probe_key;

pub async fn check(
    config: &Config,
    clock: &dyn Clock,
    storage: &dyn Storage,
    out: &mut dyn Write,
) -> anyhow::Result<ExitCode> {
    let now = clock.now();
    let mut failures = 0usize;
    writeln!(out, "noark {} check for host {}", crate::VERSION, config.host())?;
    crate::encryption::describe(&config.encryption, out)?;
    writeln!(
        out,
        "config: {} source(s), schedule \"{}\", grace {}",
        config.sources.len(),
        config.noark.schedule,
        config.noark.grace
    )?;
    writeln!(
        out,
        "storage: bucket {} at {} ({})",
        config.storage.bucket,
        config.storage.endpoint,
        if config.storage.path_style { "path-style" } else { "virtual-hosted" }
    )?;

    for cfg in &config.sources {
        let source = sources::build(cfg);
        match source.preflight().await {
            Ok(report) => {
                let tool = report.tool_version.as_deref().unwrap_or("builtin");
                writeln!(
                    out,
                    "source {} ({}): ok [{tool}] {}",
                    source.name(),
                    source.kind(),
                    report.notes.join("; ")
                )?;
            }
            Err(e) => {
                failures += 1;
                writeln!(out, "source {} ({}): FAILED: {e}", source.name(), source.kind())?;
            }
        }
    }

    let spool = Spool::new(&config.noark.state_dir);
    match spool.status() {
        Ok(status) if status.entries == 0 => writeln!(out, "spool: empty")?,
        Ok(status) => writeln!(
            out,
            "spool: {} pending upload(s), {} bytes in {}",
            status.entries,
            status.bytes,
            spool.dir().display()
        )?,
        Err(e) => {
            failures += 1;
            writeln!(out, "spool: FAILED: {e}")?;
        }
    }

    let key = probe_key(config.host(), now);
    let body = format!("noark {} check at {}\n", crate::VERSION, key_timestamp(now));
    let metadata =
        ObjectMetadata::new().with("noark-version", crate::VERSION).with("noark-host", config.host());
    match storage.put_bytes(&key, &metadata, body.into_bytes()).await {
        Ok(()) => writeln!(out, "probe: wrote {key}")?,
        Err(e) => {
            failures += 1;
            writeln!(out, "probe: FAILED: {e}")?;
            if let Some(hint) = e.hint() {
                writeln!(out, "  hint: {hint}")?;
            }
        }
    }

    if failures == 0 {
        writeln!(out, "check passed")?;
        Ok(ExitCode::Success)
    } else {
        writeln!(out, "check failed: {failures} problem(s)")?;
        Ok(ExitCode::Config)
    }
}

#[cfg(test)]
mod tests;
