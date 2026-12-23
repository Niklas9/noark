//! The three subcommands. Each takes its dependencies (clock, storage,
//! output) as parameters so they can be driven in-process by tests.

pub mod check;
pub mod manifest;
pub mod run;
pub mod spool;
pub mod status;

use crate::config::{Config, SourceConfig};

/// Pick the sources named by `--only`, or all of them. Unknown names are an error.
pub fn select_sources<'a>(config: &'a Config, only: &[String]) -> anyhow::Result<Vec<&'a SourceConfig>> {
    if only.is_empty() {
        return Ok(config.sources.iter().collect());
    }
    let mut selected = Vec::new();
    for name in only {
        match config.sources.iter().find(|s| s.name() == name) {
            Some(source) => selected.push(source),
            None => anyhow::bail!("--only {name}: no such source in the config"),
        }
    }
    Ok(selected)
}

/// Create `state_dir` and `temp_dir` if missing.
pub fn prepare_dirs(config: &Config) -> anyhow::Result<()> {
    for dir in [&config.noark.state_dir, &config.noark.temp_dir] {
        std::fs::create_dir_all(dir)
            .map_err(|e| anyhow::anyhow!("cannot create directory {}: {e}", dir.display()))?;
    }
    Ok(())
}

#[cfg(test)]
pub(crate) mod testutil;

#[cfg(test)]
mod tests;
