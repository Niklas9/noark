//! noark: a small, add-only backup client.
//!
//! The binary in `main.rs` is a thin wrapper around [`cli::main_entry`]; all
//! logic lives in this library so it can be unit tested in-process.
//!
//! Module map (see `noark-implementation-plan.md` for the design):
//! - [`config`] / [`credentials`]: TOML schema, validation, secret loading.
//! - [`clock`] / [`tier`] / [`state`]: when a weekly/monthly copy is due.
//! - [`sources`]: producers of raw backup bytes (postgres, sqlite, duckdb, files).
//! - [`pipeline`]: source → zstd → sha256 → temp file.
//! - [`storage`]: the write-only S3 client behind a small trait.
//! - [`spool`] / [`lock`]: local persistence of failed uploads, single-instance lock.
//! - [`manifest`] / [`commands`] / [`cli`]: the user-facing surface.

pub mod artifact;
pub mod bytesize;
pub mod cli;
pub mod clock;
pub mod commands;
pub mod config;
pub mod credentials;
pub mod disk;
pub mod durable;
pub mod encryption;
pub mod exit;
pub mod lock;
pub mod manifest;
pub mod pipeline;
pub mod progress;
pub mod report;
pub mod result;
pub mod sources;
pub mod spool;
pub mod state;
pub mod storage;
pub mod tier;

/// Crate version, embedded in object metadata and the manifest.
pub const VERSION: &str = env!("CARGO_PKG_VERSION");
