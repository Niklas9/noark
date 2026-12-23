//! `verify`: download stored objects and check them against recorded facts.
//!
//! Each stored object is verified on its own; one tier copy says nothing
//! about another. Objects never attempted go first, newest capture first,
//! then the ones whose last attempt is oldest, so a budget that keeps up gives
//! eventual coverage and one that does not leaves a visible backlog. Without a
//! trusted digest only the size can be compared. Encrypted archives without a
//! configured private identity can establish stored-byte consistency only.

use std::sync::Arc;

use jiff::Timestamp;
use serde::Serialize;

use crate::bucket::Bucket;
use crate::clock::Clock;
use crate::config::Config;
use crate::decode::Identities;
use crate::documents::Artifact;
use crate::ledger::{Activity, Destination, Evidence, Ledger, LedgerError, Level};

#[derive(Debug, Clone, Default)]
pub struct Options {
    pub host: Option<String>,
    pub source: Option<String>,
    pub key: Option<String>,
    pub decode: bool,
    pub max_bytes: u64,
    pub max_duration: std::time::Duration,
}

#[derive(Debug, Clone, Serialize, PartialEq)]
pub struct Attempt {
    pub key: String,
    pub artifact_id: String,
    pub level: Option<Level>,
    pub failed: bool,
    pub reason: Option<String>,
}

#[derive(Debug, Default, Serialize, PartialEq)]
pub struct Summary {
    pub attempts: Vec<Attempt>,
    /// Candidates left for a later run by the byte or time budget.
    pub deferred: usize,
}

#[derive(Debug, thiserror::Error)]
pub enum VerifyError {
    #[error("{0}")]
    Ledger(#[from] LedgerError),
    #[error("cannot create private scratch space")]
    Scratch,
}

struct Candidate {
    artifact: Artifact,
    destination: Destination,
    last_attempt: Option<Timestamp>,
}

fn candidates(config: &Config, ledger: &Ledger, options: &Options) -> Result<Vec<Candidate>, LedgerError> {
    let mut found = Vec::new();
    for host in config.hosts.iter().filter(|h| options.host.as_ref().is_none_or(|n| *n == h.name)) {
        for source in host.sources.iter().filter(|s| options.source.as_ref().is_none_or(|n| *n == s.name)) {
            for entry in ledger.entries(&host.name, &source.name)? {
                for destination in entry.destinations.into_iter().filter(|d| d.present) {
                    if options.key.as_ref().is_some_and(|key| *key != destination.key) {
                        continue;
                    }
                    let last_attempt = destination
                        .evidence
                        .iter()
                        .filter(|e| {
                            e.identity.same_bytes(&destination.identity) && e.activity == Activity::Verify
                        })
                        .map(|e| e.finished_at)
                        .max();
                    found.push(Candidate { artifact: entry.artifact.clone(), destination, last_attempt });
                }
            }
        }
    }
    // Untried first (newest capture first), then the oldest attempt.
    found.sort_by_key(|c| {
        (c.last_attempt.is_some(), c.last_attempt, std::cmp::Reverse(c.artifact.captured_at))
    });
    Ok(found)
}

pub async fn verify(
    config: &Config,
    bucket: &dyn Bucket,
    ledger: &Ledger,
    clock: &dyn Clock,
    identities: Arc<Identities>,
    options: &Options,
) -> Result<Summary, VerifyError> {
    let deadline = std::time::Instant::now() + options.max_duration;
    let mut remaining = options.max_bytes;
    let mut summary = Summary::default();
    for candidate in candidates(config, ledger, options)? {
        let size = candidate.artifact.bytes_stored.or(candidate.destination.size).unwrap_or(0);
        if size > remaining || std::time::Instant::now() >= deadline {
            summary.deferred += 1;
            continue;
        }
        remaining -= size;
        let started_at = clock.now();
        let attempt = tokio::time::timeout_at(
            deadline.into(),
            check(config, bucket, ledger, &identities, &candidate, size, options.decode, deadline),
        )
        .await
        .unwrap_or(Ok(Outcome {
            level: None,
            failed: false,
            reason: Some("budget_exhausted".into()),
        }))?;
        let evidence = Evidence {
            key: candidate.destination.key.clone(),
            identity: candidate.destination.identity.clone(),
            artifact_id: candidate.artifact.artifact_id.clone(),
            activity: Activity::Verify,
            level: attempt.level,
            failed: attempt.failed,
            reason: attempt.reason.clone(),
            started_at,
            finished_at: clock.now(),
            bytes: Some(size),
            detail: serde_json::json!({"decode": options.decode}),
        };
        ledger.record_evidence(&evidence)?;
        if attempt.failed {
            tracing::warn!(key = %evidence.key, reason = ?attempt.reason, "verification failed");
        }
        summary.attempts.push(Attempt {
            key: evidence.key,
            artifact_id: evidence.artifact_id,
            level: attempt.level,
            failed: attempt.failed,
            reason: attempt.reason,
        });
    }
    Ok(summary)
}

#[derive(Debug)]
pub struct Outcome {
    pub level: Option<Level>,
    pub failed: bool,
    pub reason: Option<String>,
}

impl Outcome {
    pub fn stop(level: Option<Level>, failed: bool, reason: &str) -> Self {
        Outcome { level, failed, reason: Some(reason.into()) }
    }
}

/// Fetch, compare and optionally decode one stored object for verification.
#[allow(clippy::too_many_arguments)]
async fn check(
    config: &Config,
    bucket: &dyn Bucket,
    ledger: &Ledger,
    identities: &Arc<Identities>,
    candidate: &Candidate,
    size: u64,
    decode: bool,
    deadline: std::time::Instant,
) -> Result<Outcome, VerifyError> {
    let scratch =
        crate::fetch::scratch(&config.companion.scratch_dir, "verify-").map_err(|_| VerifyError::Scratch)?;
    let target = Target { scratch: scratch.path(), decode, decoded_to: None, deadline };
    establish(config, bucket, ledger, identities, &candidate.artifact, &candidate.destination, size, &target)
        .await
}

/// Where and how far [`establish`] should go.
pub struct Target<'a> {
    /// Private directory that receives the stored bytes as `stored`.
    pub scratch: &'a std::path::Path,
    pub decode: bool,
    /// Keep the decoded payload here (mode 0600); otherwise it is discarded.
    pub decoded_to: Option<&'a std::path::Path>,
    pub deadline: std::time::Instant,
}

/// Download one stored object pinned to its observed identity, compare it
/// with the recorded facts and optionally decode it. Shared by verification,
/// drills and recovery preparation so they retrieve and check bytes alike.
#[allow(clippy::too_many_arguments)]
pub async fn establish(
    config: &Config,
    bucket: &dyn Bucket,
    ledger: &Ledger,
    identities: &Arc<Identities>,
    artifact: &Artifact,
    destination: &Destination,
    size: u64,
    target: &Target<'_>,
) -> Result<Outcome, VerifyError> {
    let path = target.scratch.join("stored");
    let fetching = crate::fetch::fetch(bucket, &destination.key, &destination.identity, size, &path);
    let fetched = match tokio::time::timeout_at(target.deadline.into(), fetching).await {
        Err(_) => return Ok(Outcome::stop(None, false, "budget_exhausted")),
        Ok(Ok(fetched)) => fetched,
        Ok(Err(error)) => {
            let failed = error == crate::fetch::FetchError::TooLarge;
            return Ok(Outcome::stop(None, failed, error.reason()));
        }
    };
    ledger.learn_version(&fetched.info)?;
    if fetched.bytes != size {
        return Ok(Outcome::stop(None, true, "size_mismatch"));
    }
    let Some(expected) = &artifact.sha256 else {
        return Ok(Outcome::stop(Some(Level::Observed), false, "no_expected_digest"));
    };
    if *expected != fetched.sha256 {
        return Ok(Outcome::stop(None, true, "hash_mismatch"));
    }
    if !target.decode {
        return Ok(Outcome { level: Some(Level::StoredBytesVerified), failed: false, reason: None });
    }
    let limit = config.verification.max_decoded_bytes.0;
    let identities = identities.clone();
    let (deadline, decoded_to) = (target.deadline, target.decoded_to.map(std::path::Path::to_path_buf));
    let decoded = tokio::task::spawn_blocking(move || {
        use std::os::unix::fs::OpenOptionsExt;
        let input = std::fs::File::open(&path).map_err(|_| crate::decode::DecodeError::Io)?;
        let mut output: Box<dyn std::io::Write> = match decoded_to {
            None => Box::new(std::io::sink()),
            Some(to) => Box::new(std::io::BufWriter::new(
                std::fs::OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .mode(0o600)
                    .open(to)
                    .map_err(|_| crate::decode::DecodeError::Io)?,
            )),
        };
        crate::decode::decode(input, &identities, limit, Some(deadline), &mut output)
    })
    .await
    .expect("decoding does not panic");
    Ok(match decoded {
        Err(error) => Outcome::stop(Some(Level::StoredBytesVerified), error.is_failure(), error.reason()),
        // A post-quantum archive was decoded; a claim that it is plain is wrong.
        Ok(_) if artifact.encrypted == Some(false) => {
            Outcome::stop(Some(Level::StoredBytesVerified), true, "encryption_mismatch")
        }
        Ok(decoded) if artifact.bytes_uncompressed.is_some_and(|n| n != decoded.bytes) => {
            Outcome::stop(Some(Level::StoredBytesVerified), true, "decoded_size_mismatch")
        }
        Ok(_) => Outcome { level: Some(Level::Decoded), failed: false, reason: None },
    })
}

#[cfg(test)]
mod tests;
