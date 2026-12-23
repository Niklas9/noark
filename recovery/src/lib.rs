//! noark-recovery: an independent, read-only companion for noark buckets.
//!
//! It catalogues what the writer stored, evaluates health against a trusted
//! inventory, verifies stored and decoded bytes, runs isolated PostgreSQL
//! restore drills and prepares verified recovery bundles. It never writes to
//! the bucket and shares no code with the writer.

pub mod bucket;
pub mod cli;
pub mod clock;
pub mod config;
pub mod credentials;
pub mod decode;
pub mod documents;
pub mod drill;
pub mod fetch;
pub mod health;
pub mod keys;
pub mod ledger;
pub mod recover;
pub mod scan;
pub mod schedule;
pub mod tools;
pub mod units;
pub mod verify;

#[cfg(test)]
pub mod testutil;
