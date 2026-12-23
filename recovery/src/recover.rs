//! Guided recovery: choose a recovery point, then prepare a verified bundle.
//!
//! `plan` selects from the ledger without downloading anything or touching a
//! database, and says plainly when the chosen point is not the newest backup.
//! `prepare` treats a loaded plan as untrusted: it revalidates it against the
//! trusted inventory and catalogue, retrieves exactly the planned object
//! version, verifies, decrypts and decodes it in a private staging directory,
//! and publishes the bundle under the requested name only when every stage
//! succeeded. Executing a production restore stays an operator action.

pub mod instructions;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use jiff::Timestamp;
use serde::{Deserialize, Serialize};

use crate::bucket::{Bucket, Identity};
use crate::clock::Clock;
use crate::config::Config;
use crate::decode::Identities;
use crate::documents::Artifact;
use crate::keys::{BackupKey, Tier};
use crate::ledger::{Activity, Destination, Evidence, Ledger, LedgerError, Level};
use crate::verify::{Target, VerifyError};

pub const PLAN_SCHEMA: u32 = 1;
pub const MAX_PLAN_BYTES: u64 = 1 << 20;
/// A table of contents beyond this is kept up to here and labelled truncated.
pub const MAX_TOC_BYTES: usize = 16 << 20;

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Selection {
    pub host: String,
    pub source: String,
    pub at_or_before: Option<Timestamp>,
    pub tier: Option<Tier>,
    pub min_evidence: Level,
}

/// Non-secret names, so `prepare` can refuse a plan made for another bucket.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct StorageRef {
    pub endpoint: String,
    pub region: String,
    pub bucket: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct ObjectRef {
    pub key: String,
    pub tier: Tier,
    pub version_id: Option<String>,
    pub etag: Option<String>,
    pub size: u64,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct EvidenceRef {
    pub level: Level,
    pub at: Timestamp,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Skipped {
    pub artifact_id: String,
    pub captured_at: Timestamp,
    pub best_evidence: Level,
    pub reason: String,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Disk {
    pub stored_bytes: u64,
    pub decoded_bytes: Option<u64>,
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
#[serde(deny_unknown_fields)]
pub struct Plan {
    pub schema_version: u32,
    pub created_at: Timestamp,
    pub selection: Selection,
    pub storage: StorageRef,
    pub object: ObjectRef,
    pub artifact: Artifact,
    pub evidence: Vec<EvidenceRef>,
    pub newest_available_capture: Timestamp,
    pub newest: bool,
    /// Newer captures within the time bound that did not meet the evidence requirement.
    pub skipped: Vec<Skipped>,
    pub disk: Disk,
    pub catalogue_completed_at: Option<Timestamp>,
}

#[derive(Debug, thiserror::Error)]
pub enum RecoverError {
    #[error("{0}")]
    Invalid(&'static str),
    #[error("no recovery point matches the selection")]
    NoCandidate,
    #[error("the stored object could not be prepared: {0}")]
    Unverified(String),
    #[error("{0}")]
    Ledger(#[from] LedgerError),
    #[error("{0}")]
    Verify(#[from] VerifyError),
    #[error("cannot write the recovery bundle")]
    Io,
}

pub struct Request<'a> {
    pub host: &'a str,
    pub source: &'a str,
    pub at_or_before: Option<Timestamp>,
    pub tier: Option<Tier>,
    pub min_evidence: Level,
}

fn storage_ref(config: &Config) -> StorageRef {
    StorageRef {
        endpoint: config.storage.endpoint.trim_end_matches('/').into(),
        region: config.storage.region.clone(),
        bucket: config.storage.bucket.clone(),
    }
}

/// A present copy is at least observed; verification can raise that.
fn level(destination: &Destination) -> Level {
    destination.best().map_or(Level::Observed, |(level, _)| level)
}

pub fn plan(
    config: &Config,
    ledger: &Ledger,
    now: Timestamp,
    request: &Request,
) -> Result<Plan, RecoverError> {
    config
        .host(request.host)
        .and_then(|h| h.source(request.source))
        .ok_or(RecoverError::Invalid("host or source is not in the inventory"))?;
    let present: Vec<_> = ledger
        .entries(request.host, request.source)?
        .into_iter()
        .filter(|e| e.destinations.iter().any(|d| d.present))
        .collect();
    // A capture dated after its own upload is a writer clock problem, never the newest backup.
    let (entries, future): (Vec<_>, Vec<_>) =
        present.into_iter().partition(|e| crate::health::plausible(e, now));
    let best = |entry: &crate::ledger::Entry| {
        entry.destinations.iter().filter(|d| d.present).map(level).max().unwrap_or(Level::Observed)
    };
    let mut skipped: Vec<Skipped> = future
        .iter()
        .map(|e| Skipped {
            artifact_id: e.artifact.artifact_id.clone(),
            captured_at: e.artifact.captured_at,
            best_evidence: best(e),
            reason: "capture_in_future".into(),
        })
        .collect();
    let newest_available_capture = entries.first().ok_or(RecoverError::NoCandidate)?.artifact.captured_at;
    for entry in entries
        .into_iter()
        .filter(|e| request.at_or_before.is_none_or(|bound| e.artifact.captured_at <= bound))
    {
        let mut copies: Vec<&Destination> =
            entry.destinations.iter().filter(|d| d.present && level(d) >= request.min_evidence).collect();
        // Deterministic: the preferred tier, then daily, weekly, monthly, then key.
        copies.sort_by_key(|d| (Some(d.tier) != request.tier, d.tier, d.key.clone()));
        let Some(copy) = copies.first() else {
            skipped.push(Skipped {
                artifact_id: entry.artifact.artifact_id.clone(),
                captured_at: entry.artifact.captured_at,
                best_evidence: best(&entry),
                reason: "insufficient_evidence".into(),
            });
            continue;
        };
        let mut evidence: Vec<EvidenceRef> = copy
            .evidence
            .iter()
            .filter(|e| !e.failed && e.identity.same_bytes(&copy.identity))
            .filter_map(|e| e.level.map(|level| EvidenceRef { level, at: e.finished_at }))
            .collect();
        evidence.sort_by_key(|e| (e.level, e.at));
        let size = entry.artifact.bytes_stored.or(copy.size).unwrap_or(0);
        return Ok(Plan {
            schema_version: PLAN_SCHEMA,
            created_at: now,
            selection: Selection {
                host: request.host.into(),
                source: request.source.into(),
                at_or_before: request.at_or_before,
                tier: request.tier,
                min_evidence: request.min_evidence,
            },
            storage: storage_ref(config),
            object: ObjectRef {
                key: copy.key.clone(),
                tier: copy.tier,
                version_id: copy.identity.version.clone(),
                etag: copy.identity.etag.clone(),
                size,
            },
            newest: entry.artifact.captured_at == newest_available_capture,
            disk: Disk { stored_bytes: size, decoded_bytes: entry.artifact.bytes_uncompressed },
            artifact: entry.artifact,
            evidence,
            newest_available_capture,
            skipped,
            catalogue_completed_at: ledger.scan_state(request.host)?.and_then(|s| s.completed_at),
        });
    }
    Err(RecoverError::NoCandidate)
}

/// Explain a plan for the operator, including what it is not.
pub fn explain(plan: &Plan) -> Vec<String> {
    let mut lines = vec![format!(
        "recovery point: {} captured {} ({} copy, {} bytes{})",
        plan.artifact.artifact_id,
        plan.artifact.captured_at,
        plan.object.tier,
        plan.object.size,
        if plan.artifact.encrypted == Some(true) { ", age-encrypted" } else { "" }
    )];
    let best = plan.evidence.iter().map(|e| e.level).max().unwrap_or(Level::Observed);
    lines.push(format!("strongest evidence for these bytes: {}", best.as_str()));
    if !plan.newest {
        let gap = plan.artifact.captured_at.duration_until(plan.newest_available_capture);
        lines.push(format!(
            "NOT the newest backup: the newest available capture is {} ({} hours newer)",
            plan.newest_available_capture,
            gap.as_hours()
        ));
    }
    for skipped in &plan.skipped {
        lines.push(match skipped.reason.as_str() {
            "capture_in_future" => format!(
                "skipped {} captured {}: dated after its upload, check the writer's clock",
                skipped.artifact_id, skipped.captured_at
            ),
            _ => format!(
                "skipped newer {} captured {}: best evidence {} is below {}",
                skipped.artifact_id,
                skipped.captured_at,
                skipped.best_evidence.as_str(),
                plan.selection.min_evidence.as_str()
            ),
        });
    }
    lines.push(
        "capture time approximates the snapshot; this is not transaction-level point-in-time recovery".into(),
    );
    lines
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Prepared {
    pub target: PathBuf,
    pub payload: PathBuf,
    pub decoded_bytes: u64,
    pub newest: bool,
}

/// Actionable explanations for retrieval problems.
fn hint(reason: &str) -> String {
    let advice = match reason {
        "object_missing" => "the object no longer exists (expired or deleted); scan and plan again",
        "object_changed" => "the object changed since it was planned; scan and plan again",
        "object_archived" => "the bucket owner must restore it from its archival storage class first",
        "access_denied" => "the read key cannot GET this object",
        _ => "see docs/health.md for this reason",
    };
    format!("{reason}: {advice}")
}

fn read_plan(path: &Path) -> Result<Plan, RecoverError> {
    let metadata = std::fs::metadata(path).map_err(|_| RecoverError::Invalid("cannot read the plan"))?;
    if metadata.len() > MAX_PLAN_BYTES {
        return Err(RecoverError::Invalid("plan is too large"));
    }
    let bytes = std::fs::read(path).map_err(|_| RecoverError::Invalid("cannot read the plan"))?;
    let plan: Plan = serde_json::from_slice(&bytes)
        .map_err(|_| RecoverError::Invalid("plan is not a valid plan document"))?;
    if plan.schema_version != PLAN_SCHEMA {
        return Err(RecoverError::Invalid("unsupported plan schema version"));
    }
    Ok(plan)
}

/// What `prepare` acts on: this machine's catalogue facts for the object a plan names.
struct Catalogued {
    key: BackupKey,
    artifact: Artifact,
    destination: Destination,
    size: u64,
    newest: bool,
}

/// A loaded plan may have been edited. It only selects; every fact that
/// matters comes from the trusted inventory, configuration and catalogue.
fn revalidate(
    config: &Config,
    ledger: &Ledger,
    plan: &Plan,
    now: Timestamp,
) -> Result<Catalogued, RecoverError> {
    let invalid = RecoverError::Invalid;
    if plan.storage != storage_ref(config) {
        return Err(invalid("plan names another endpoint or bucket than the configuration"));
    }
    let selection = &plan.selection;
    config
        .host(&selection.host)
        .and_then(|h| h.source(&selection.source))
        .ok_or(invalid("plan source is not in the inventory"))?;
    let key = BackupKey::parse(&plan.object.key)
        .filter(|k| k.host == selection.host && k.source == selection.source && k.tier == plan.object.tier)
        .filter(|k| k.artifact_id() == plan.artifact.artifact_id)
        .ok_or(invalid("plan object is outside the source's prefixes"))?;
    let entries = ledger.entries(&selection.host, &selection.source)?;
    let entry = entries
        .iter()
        .find(|e| e.artifact.artifact_id == plan.artifact.artifact_id)
        .ok_or(invalid("the planned artifact is not in this machine's catalogue; scan, then plan again"))?;
    let agrees = entry.artifact.sha256.is_some()
        && entry.artifact.sha256 == plan.artifact.sha256
        && entry.artifact.captured_at == plan.artifact.captured_at;
    if !agrees {
        return Err(invalid("plan disagrees with the catalogue about this artifact"));
    }
    let destination = entry
        .destinations
        .iter()
        .find(|d| d.key == plan.object.key)
        .ok_or(invalid("the planned object is not in this machine's catalogue"))?;
    let planned = Identity { version: plan.object.version_id.clone(), etag: plan.object.etag.clone() };
    if planned.version.is_none() && planned.etag.is_none() {
        return Err(invalid("plan does not pin the object's version or entity tag"));
    }
    let differs = |a: &Option<String>, b: &Option<String>| a.is_some() && b.is_some() && a != b;
    if differs(&planned.etag, &destination.identity.etag)
        || differs(&planned.version, &destination.identity.version)
    {
        return Err(invalid("the object changed since it was planned; scan and plan again"));
    }
    let size = entry.artifact.bytes_stored.or(destination.size).unwrap_or(0);
    if size == 0 || size != plan.object.size {
        return Err(invalid("plan disagrees with the catalogue about the object's size"));
    }
    let newest_capture = entries
        .iter()
        .filter(|e| e.destinations.iter().any(|d| d.present) && crate::health::plausible(e, now))
        .map(|e| e.artifact.captured_at)
        .max();
    // Pin everything known: an edited plan that drops one identity still fetches the catalogued bytes.
    let known = &destination.identity;
    let identity = Identity {
        version: planned.version.or(known.version.clone()),
        etag: planned.etag.or(known.etag.clone()),
    };
    Ok(Catalogued {
        key,
        newest: newest_capture == Some(entry.artifact.captured_at),
        artifact: entry.artifact.clone(),
        destination: Destination { identity, ..destination.clone() },
        size,
    })
}

fn available_bytes(dir: &Path) -> Option<u64> {
    let stat = rustix::fs::statvfs(dir).ok()?;
    Some(stat.f_bavail.saturating_mul(stat.f_frsize))
}

/// Names inside the bundle come from the validated extension only.
fn payload_name(extension: &str) -> String {
    let plain = extension.strip_suffix(".age").unwrap_or(extension);
    format!("decoded.{}", plain.strip_suffix(".zst").filter(|raw| !raw.is_empty()).unwrap_or("payload"))
}

/// Extension names listed in a `pg_restore --list` table of contents.
pub fn extensions(toc: &str) -> Vec<String> {
    let mut found: Vec<String> = toc
        .lines()
        .filter(|line| !line.starts_with(';'))
        .filter_map(|line| {
            let words: Vec<&str> = line.split_whitespace().collect();
            let at = words.iter().position(|w| *w == "EXTENSION")?;
            (words.get(at + 1) == Some(&"-"))
                .then(|| words.get(at + 2).map(|name| name.to_string()))
                .flatten()
        })
        .collect();
    found.sort();
    found.dedup();
    found
}

/// Keep only the verified stored archive, under `kept`, for diagnosis.
fn keep(stage: tempfile::TempDir, decoded: &Path, archive: &Path, kept: &Path) -> std::io::Result<()> {
    let _ = std::fs::remove_file(decoded);
    std::fs::rename(stage.path().join("stored"), archive)?;
    std::fs::rename(stage.path(), kept)?;
    std::mem::forget(stage); // Renamed: nothing is left to remove.
    Ok(())
}

fn write_private(path: &Path, bytes: &[u8]) -> Result<(), RecoverError> {
    use std::io::Write;
    use std::os::unix::fs::OpenOptionsExt;
    let opened = std::fs::OpenOptions::new().write(true).create_new(true).mode(0o600).open(path);
    let mut file = opened.map_err(|_| RecoverError::Io)?;
    file.write_all(bytes).and_then(|()| file.sync_all()).map_err(|_| RecoverError::Io)
}

#[allow(clippy::too_many_arguments)]
pub async fn prepare(
    config: &Config,
    bucket: &dyn Bucket,
    ledger: &Ledger,
    clock: &dyn Clock,
    identities: Arc<Identities>,
    plan_path: &Path,
    target: &Path,
    keep_download: bool,
    max_duration: std::time::Duration,
) -> Result<Prepared, RecoverError> {
    let plan = read_plan(plan_path)?;
    let Catalogued { key, artifact, destination, size, newest } =
        revalidate(config, ledger, &plan, clock.now())?;
    let name = target
        .file_name()
        .filter(|_| target.symlink_metadata().is_err())
        .ok_or(RecoverError::Invalid("target exists or has no name"))?;
    let parent = target.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
    if !parent.is_dir() {
        return Err(RecoverError::Invalid("target's parent directory does not exist"));
    }
    let encrypted = artifact.encrypted.unwrap_or(key.encrypted());
    if !encrypted {
        return Err(RecoverError::Invalid(
            "backup is not encrypted: only age post-quantum archives are restored",
        ));
    }
    if identities.is_empty() {
        return Err(RecoverError::Invalid(
            "encrypted backup: configure companion.identity_files on this machine",
        ));
    }
    let needed = size.saturating_add(artifact.bytes_uncompressed.unwrap_or(0));
    if available_bytes(parent).is_none_or(|free| free < needed) {
        return Err(RecoverError::Invalid("not enough local space for the stored and decoded payload"));
    }
    let started_at = clock.now();
    let prefix = format!(".{}.partial-", name.to_string_lossy());
    let private = std::os::unix::fs::PermissionsExt::from_mode(0o700);
    let stage = tempfile::Builder::new().prefix(&prefix).permissions(private).tempdir_in(parent);
    let stage = stage.map_err(|_| RecoverError::Io)?;
    let payload_file = payload_name(&key.extension);
    let decoded = stage.path().join(&payload_file);
    let deadline = std::time::Instant::now() + max_duration;
    let wanted = Target { scratch: stage.path(), decode: true, decoded_to: Some(&decoded), deadline };
    let establishing =
        crate::verify::establish(config, bucket, ledger, &identities, &artifact, &destination, size, &wanted);
    let outcome = establishing.await?;
    let archive = stage.path().join(format!("archive.{}", key.extension));
    if outcome.level != Some(Level::Decoded) {
        let reason = hint(&outcome.reason.unwrap_or_default());
        let kept = parent.join(format!("{}.download", name.to_string_lossy()));
        let keeping = keep_download && outcome.level == Some(Level::StoredBytesVerified);
        if keeping && keep(stage, &decoded, &archive, &kept).is_ok() {
            return Err(RecoverError::Unverified(format!(
                "{reason}; verified archive kept in {}",
                kept.display()
            )));
        }
        return Err(RecoverError::Unverified(reason));
    }
    std::fs::rename(stage.path().join("stored"), &archive).map_err(|_| RecoverError::Io)?;
    let decoded_bytes = std::fs::metadata(&decoded).map_err(|_| RecoverError::Io)?.len();
    let source = config
        .host(&plan.selection.host)
        .and_then(|h| h.source(&plan.selection.source))
        .expect("revalidated");
    let restore_tool = source
        .restore_profile
        .as_ref()
        .and_then(|p| config.restore_profile(p))
        .map(|p| p.bindir.join("pg_restore"));
    // The trusted inventory decides which instructions apply, not the writer's descriptor.
    let source_type = source.kind.as_str().to_string();
    let mut toc = None;
    let mut toc_truncated = false;
    if source_type == "postgres"
        && let Some(tool) = restore_tool.filter(|t| t.is_file())
    {
        let tool_deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(600);
        let args = [std::ffi::OsStr::new("--list"), decoded.as_os_str()];
        if let Ok(ran) = crate::tools::run_bounded(&tool, &args, &[], tool_deadline, MAX_TOC_BYTES).await
            && ran.success
        {
            let mut text = String::from_utf8_lossy(&ran.stdout).into_owned();
            if ran.truncated {
                text.push_str(&format!("\n; noark-recovery: truncated at {MAX_TOC_BYTES} bytes\n"));
            }
            write_private(&stage.path().join("toc.txt"), text.as_bytes())?;
            toc_truncated = ran.truncated;
            toc = Some(text);
        }
    }
    let final_payload = target.join(&payload_file);
    let assertions =
        source.assertions.as_ref().and_then(|a| config.assertion_set(a)).map_or(&[][..], |s| &s.checks[..]);
    let facts = instructions::Facts {
        host: &plan.selection.host,
        source: &plan.selection.source,
        source_type: &source_type,
        captured_at: &artifact.captured_at.to_string(),
        key: &plan.object.key,
        version: destination.identity.version.as_deref(),
        sha256: artifact.sha256.as_deref().expect("revalidated"),
        stored_bytes: size,
        decoded_bytes,
        encrypted,
        tool: artifact.tool.as_deref(),
        payload: &final_payload.to_string_lossy(),
        extensions: &toc.as_deref().map(extensions).unwrap_or_default(),
        toc_inspected: toc.is_some(),
        toc_truncated,
        assertions,
        newest,
    };
    write_private(&stage.path().join("RESTORE.md"), instructions::restore_md(&facts).as_bytes())?;
    let provenance = serde_json::json!({
        "schema_version": 1,
        "prepared_at": clock.now(),
        "prepared_by": format!("noark-recovery {}", env!("CARGO_PKG_VERSION")),
        "plan": plan,
        "catalogued_artifact": artifact,
        "newest_available": newest,
        "verification": {
            "level": Level::Decoded,
            "stored_bytes": size,
            "stored_sha256": artifact.sha256,
            "decoded_bytes": decoded_bytes,
            "encrypted": encrypted,
        },
        "files": {
            "archive": archive.file_name().map(|n| n.to_string_lossy().into_owned()),
            "payload": payload_file,
            "toc": toc.as_ref().map(|_| "toc.txt"),
            "instructions": "RESTORE.md",
        },
        "toc_note": "a table of contents is less evidence than an actual restore",
    });
    let provenance = serde_json::to_vec_pretty(&provenance).expect("provenance serializes");
    write_private(&stage.path().join("provenance.json"), &provenance)?;
    for file in [&archive, &decoded] {
        std::fs::File::open(file).and_then(|f| f.sync_all()).map_err(|_| RecoverError::Io)?;
    }
    // Until this rename succeeds the stage is still owned and removed on any error.
    std::fs::rename(stage.path(), target).map_err(|_| RecoverError::Io)?;
    std::mem::forget(stage);
    let _ = std::fs::File::open(parent).and_then(|d| d.sync_all());
    let evidence = Evidence {
        key: plan.object.key.clone(),
        identity: destination.identity,
        artifact_id: artifact.artifact_id.clone(),
        activity: Activity::Prepare,
        level: Some(Level::Decoded),
        failed: false,
        reason: None,
        started_at,
        finished_at: clock.now(),
        bytes: Some(size),
        detail: serde_json::json!({"bundle": target}),
    };
    ledger.record_evidence(&evidence)?;
    Ok(Prepared { target: target.into(), payload: final_payload, decoded_bytes, newest })
}

#[cfg(test)]
mod tests;
