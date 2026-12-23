//! `noark manifest`: print the manifest a run would upload right now.

use std::io::Write;

use crate::clock::Clock;
use crate::config::Config;
use crate::exit::ExitCode;
use crate::manifest;
use crate::state::State;

pub fn print(config: &Config, clock: &dyn Clock, out: &mut dyn Write) -> anyhow::Result<ExitCode> {
    let state = State::load(&State::path_in(&config.noark.state_dir))?;
    let manifest = manifest::build(config, &state, clock.now());
    out.write_all(manifest.to_json().as_bytes())?;
    Ok(ExitCode::Success)
}

#[cfg(test)]
mod tests;
