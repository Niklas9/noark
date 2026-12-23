//! The local catalogue and evidence ledger (SQLite).
//!
//! Object identity is the key plus its version ID when the provider reports
//! one, otherwise its entity tag and observation time. An entity tag is an
//! identity token for conditional retrieval, not a content hash. Evidence is
//! recorded per stored object: verifying one tier copy says nothing about the
//! others. Rows are only added or updated; a rescan never duplicates evidence.

use std::path::Path;

use jiff::Timestamp;
use rusqlite::{Connection, OptionalExtension, Transaction, params};
use serde::{Deserialize, Serialize};

use crate::bucket::{Identity, ObjectInfo};
use crate::documents::{Artifact, Origin, ReportFacts};
use crate::keys::{BackupKey, Tier};

pub const SCHEMA_VERSION: i32 = 2;

#[derive(Debug, thiserror::Error)]
pub enum LedgerError {
    #[error("ledger I/O failed ({0})")]
    Io(std::io::ErrorKind),
    #[error("ledger database error")]
    Database,
    #[error("ledger schema is newer than this binary supports")]
    UnsupportedSchema,
}

impl From<rusqlite::Error> for LedgerError {
    fn from(_: rusqlite::Error) -> Self {
        LedgerError::Database
    }
}

/// Evidence levels, weakest first.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Level {
    /// Listed with the expected size.
    Observed,
    /// Downloaded; length and SHA-256 matched the recorded facts.
    StoredBytesVerified,
    /// Decrypted when needed and completely decoded.
    Decoded,
    /// Accepted by database tooling in a disposable target.
    Restored,
    /// The configured trusted assertions succeeded after a restore.
    AssertionsPassed,
}

impl Level {
    pub const ALL: [Level; 5] = [
        Level::Observed,
        Level::StoredBytesVerified,
        Level::Decoded,
        Level::Restored,
        Level::AssertionsPassed,
    ];

    pub fn as_str(self) -> &'static str {
        match self {
            Level::Observed => "observed",
            Level::StoredBytesVerified => "stored_bytes_verified",
            Level::Decoded => "decoded",
            Level::Restored => "restored",
            Level::AssertionsPassed => "assertions_passed",
        }
    }

    pub fn parse(text: &str) -> Option<Level> {
        Level::ALL.into_iter().find(|level| level.as_str() == text)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum Activity {
    Verify,
    Drill,
    Prepare,
}

/// One attempt against one stored object.
#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Evidence {
    pub key: String,
    pub identity: Identity,
    pub artifact_id: String,
    pub activity: Activity,
    /// The strongest level this attempt established, if any.
    pub level: Option<Level>,
    /// True when the bytes or the restore were found wrong, not merely unavailable.
    pub failed: bool,
    pub reason: Option<String>,
    pub started_at: Timestamp,
    pub finished_at: Timestamp,
    pub bytes: Option<u64>,
    pub detail: serde_json::Value,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Destination {
    pub key: String,
    pub tier: Tier,
    pub present: bool,
    pub size: Option<u64>,
    pub identity: Identity,
    pub last_modified: Option<Timestamp>,
    pub acknowledged_at: Option<Timestamp>,
    pub evidence: Vec<Evidence>,
}

impl Destination {
    /// The strongest level any successful attempt established for these bytes.
    pub fn best(&self) -> Option<(Level, Timestamp)> {
        self.evidence
            .iter()
            .filter(|e| !e.failed && e.identity.same_bytes(&self.identity))
            .filter_map(|e| e.level.map(|level| (level, e.finished_at)))
            .max()
    }
}

#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    pub artifact: Artifact,
    pub destinations: Vec<Destination>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ScanState {
    pub completed_at: Option<Timestamp>,
    pub attempted_at: Timestamp,
    pub reason: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct Anomaly {
    pub kind: String,
    pub subject: String,
    pub source: Option<String>,
    pub last_seen: Timestamp,
}

pub struct Ledger {
    conn: Connection,
}

const SCHEMA: &str = "
CREATE TABLE scans (host TEXT PRIMARY KEY, attempted_at TEXT NOT NULL, completed_at TEXT, reason TEXT);
CREATE TABLE reports (
    key TEXT NOT NULL, etag TEXT NOT NULL, host TEXT NOT NULL, observed_at TEXT NOT NULL,
    started_at TEXT, reason TEXT, facts TEXT, PRIMARY KEY (key, etag));
CREATE TABLE artifacts (
    artifact_id TEXT NOT NULL, host TEXT NOT NULL, source TEXT NOT NULL,
    origin INTEGER NOT NULL, facts TEXT NOT NULL, PRIMARY KEY (host, artifact_id));
CREATE TABLE destinations (
    key TEXT PRIMARY KEY, artifact_id TEXT NOT NULL, host TEXT NOT NULL, source TEXT NOT NULL,
    tier TEXT NOT NULL, present INTEGER NOT NULL, size INTEGER, etag TEXT, version TEXT,
    last_modified TEXT, metadata_read INTEGER NOT NULL DEFAULT 0, first_seen TEXT, last_seen TEXT,
    gone_at TEXT, acknowledged_at TEXT);
CREATE TABLE evidence (
    id INTEGER PRIMARY KEY, key TEXT NOT NULL, artifact_id TEXT NOT NULL, record TEXT NOT NULL);
CREATE TABLE anomalies (
    kind TEXT NOT NULL, subject TEXT NOT NULL, host TEXT NOT NULL, source TEXT,
    first_seen TEXT NOT NULL, last_seen TEXT NOT NULL, fingerprint TEXT, acknowledged_at TEXT,
    PRIMARY KEY (host, kind, subject));
CREATE TABLE health (
    host TEXT NOT NULL, source TEXT NOT NULL, dimension TEXT NOT NULL, state TEXT NOT NULL,
    reason TEXT, since TEXT NOT NULL, PRIMARY KEY (host, source, dimension));
CREATE TABLE transitions (
    id INTEGER PRIMARY KEY, host TEXT NOT NULL, source TEXT NOT NULL, dimension TEXT NOT NULL,
    from_state TEXT, to_state TEXT NOT NULL, reason TEXT, at TEXT NOT NULL);
CREATE INDEX destinations_by_source ON destinations (host, source, tier);
CREATE INDEX evidence_by_key ON evidence (key);
";

/// Upgrades a version 1 ledger, which deleted an acknowledged anomaly, so the
/// next scan recorded it again.
const FROM_VERSION_1: &str = "
ALTER TABLE anomalies ADD COLUMN fingerprint TEXT;
ALTER TABLE anomalies ADD COLUMN acknowledged_at TEXT;
";

fn time(text: Option<String>) -> Option<Timestamp> {
    text.and_then(|t| t.parse().ok())
}

fn json<T: Serialize>(value: &T) -> String {
    serde_json::to_string(value).expect("ledger records serialize")
}

impl Ledger {
    pub fn open(path: &Path) -> Result<Ledger, LedgerError> {
        use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
        let io = |e: std::io::Error| LedgerError::Io(e.kind());
        let parent = path.parent().filter(|p| !p.as_os_str().is_empty()).unwrap_or(Path::new("."));
        std::fs::DirBuilder::new().recursive(true).mode(0o700).create(parent).map_err(io)?;
        let conn = Connection::open(path)?;
        conn.busy_timeout(std::time::Duration::from_secs(10))?;
        let version: i32 = conn.query_row("PRAGMA user_version", [], |row| row.get(0))?;
        let upgrade = match version {
            0 => SCHEMA,
            1 => FROM_VERSION_1,
            SCHEMA_VERSION => "",
            _ => return Err(LedgerError::UnsupportedSchema),
        };
        if !upgrade.is_empty() {
            conn.execute_batch(&format!("BEGIN; {upgrade} PRAGMA user_version = {SCHEMA_VERSION}; COMMIT;"))?;
        }
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600)).map_err(io)?;
        Ok(Ledger { conn })
    }

    pub fn report_known(&self, key: &str, etag: &str) -> Result<bool, LedgerError> {
        let found: Option<i32> =
            self.conn.query_row(sql::REPORT_KNOWN, params![key, etag], |row| row.get(0)).optional()?;
        Ok(found.is_some())
    }

    /// Record one report observation and everything it says, atomically.
    pub fn save_report(
        &mut self,
        info: &ObjectInfo,
        host: &str,
        facts: Result<&ReportFacts, &str>,
        now: Timestamp,
    ) -> Result<(), LedgerError> {
        let tx = self.conn.transaction()?;
        let etag = info.etag.clone().unwrap_or_default();
        let (started_at, reason, stored) = match facts {
            Ok(facts) => (Some(facts.started_at.to_string()), None, Some(json(facts))),
            Err(reason) => (None, Some(reason.to_string()), None),
        };
        let values = params![info.key, etag, host, now.to_string(), started_at, reason, stored];
        tx.execute(sql::SAVE_REPORT, values)?;
        let fingerprint = info.etag.as_deref();
        match facts {
            Err(reason) => anomaly(&tx, reason, &info.key, host, None, fingerprint, now)?,
            Ok(facts) => {
                for artifact in &facts.artifacts {
                    merge_artifact(&tx, artifact, now)?;
                }
                for delivery in &facts.deliveries {
                    let key = BackupKey::parse(&delivery.key).expect("deliveries are validated keys");
                    ensure_artifact(&tx, &key, now)?;
                    let at = delivery.uploaded_at.unwrap_or(facts.started_at).to_string();
                    let values = params![
                        delivery.key,
                        delivery.artifact_id,
                        key.host,
                        key.source,
                        key.tier.as_str(),
                        at
                    ];
                    tx.execute(sql::ACKNOWLEDGED, values)?;
                }
                for rejected in &facts.rejected {
                    let subject = format!("{}:{rejected}", info.key);
                    anomaly(&tx, "report_entry_rejected", &subject, host, None, fingerprint, now)?;
                }
            }
        }
        tx.commit()?;
        Ok(())
    }

    /// Replace the presence of `{tier}/{host}/{source}/` with this listing.
    pub fn observe_listing(
        &mut self,
        host: &str,
        source: &str,
        tier: Tier,
        objects: &[ObjectInfo],
        now: Timestamp,
    ) -> Result<(), LedgerError> {
        let tx = self.conn.transaction()?;
        tx.execute(sql::MARK_UNSEEN, params![host, source, tier.as_str()])?;
        for object in objects {
            let parsed = BackupKey::parse(&object.key)
                .filter(|k| k.host == host && k.source == source && k.tier == tier);
            let fingerprint = object.etag.as_deref();
            let Some(key) = parsed else {
                // Listed again on every scan for as long as it exists; nothing here can remove it.
                anomaly(&tx, "unexpected_object_key", &object.key, host, Some(source), fingerprint, now)?;
                continue;
            };
            ensure_artifact(&tx, &key, now)?;
            let previous: Option<Option<String>> =
                tx.query_row(sql::ETAG, [&object.key], |row| row.get(0)).optional()?;
            // Report-only rows have no entity tag yet; only a known tag can change.
            let replaced = previous.flatten().is_some_and(|etag| Some(etag) != object.etag);
            let values = params![
                object.key,
                key.artifact_id(),
                host,
                source,
                tier.as_str(),
                object.size as i64,
                object.etag,
                object.version,
                object.last_modified.to_string(),
                now.to_string(),
                replaced
            ];
            tx.execute(sql::LISTED, values)?;
            if replaced {
                anomaly(&tx, "object_replaced", &object.key, host, Some(source), fingerprint, now)?;
            }
        }
        tx.execute(sql::MARK_GONE, params![host, source, tier.as_str(), now.to_string()])?;
        tx.commit()?;
        Ok(())
    }

    /// Present objects whose artifact is known only from its key.
    pub fn keys_needing_metadata(&self, host: &str, source: &str) -> Result<Vec<String>, LedgerError> {
        let mut statement = self.conn.prepare(sql::NEEDS_METADATA)?;
        let rows = statement.query_map(params![host, source, Origin::KeyOnly as i64], |row| row.get(0))?;
        Ok(rows.collect::<Result<Vec<String>, _>>()?)
    }

    pub fn save_metadata(&mut self, info: &ObjectInfo, now: Timestamp) -> Result<(), LedgerError> {
        let key = BackupKey::parse(&info.key).expect("metadata is read for listed keys only");
        let tx = self.conn.transaction()?;
        tx.execute(sql::METADATA_READ, [&info.key])?;
        learn_version(&tx, info)?;
        merge_artifact(&tx, &Artifact::from_metadata(&key, &info.metadata), now)?;
        tx.commit()?;
        Ok(())
    }

    /// Remember the version ID a HEAD or GET returned for the listed bytes.
    pub fn learn_version(&self, info: &ObjectInfo) -> Result<(), LedgerError> {
        let tx = self.conn.unchecked_transaction()?;
        learn_version(&tx, info)?;
        tx.commit()?;
        Ok(())
    }

    pub fn record_scan(&self, host: &str, at: Timestamp, failure: Option<&str>) -> Result<(), LedgerError> {
        let completed = failure.is_none().then(|| at.to_string());
        self.conn.execute(sql::RECORD_SCAN, params![host, at.to_string(), completed, failure])?;
        Ok(())
    }

    pub fn scan_state(&self, host: &str) -> Result<Option<ScanState>, LedgerError> {
        let state = |row: &rusqlite::Row| {
            Ok(ScanState {
                attempted_at: time(row.get(0)?).unwrap_or(Timestamp::UNIX_EPOCH),
                completed_at: time(row.get(1)?),
                reason: row.get(2)?,
            })
        };
        Ok(self.conn.query_row(sql::SCAN_STATE, [host], state).optional()?)
    }

    /// Replace the anomalies of one `kind` for a host with the current set.
    /// Recomputed as a whole, they keep no acknowledgement.
    pub fn replace_anomalies(
        &mut self,
        host: &str,
        kind: &str,
        subjects: &[String],
        now: Timestamp,
    ) -> Result<(), LedgerError> {
        let tx = self.conn.transaction()?;
        tx.execute(sql::CLEAR_ANOMALIES, params![host, kind])?;
        for subject in subjects {
            anomaly(&tx, kind, subject, host, None, None, now)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Record an anomaly; see [`anomaly`] for what `fingerprint` means.
    pub fn add_anomaly(
        &self,
        kind: &str,
        subject: &str,
        host: &str,
        source: Option<&str>,
        fingerprint: Option<&str>,
        now: Timestamp,
    ) -> Result<(), LedgerError> {
        let tx = self.conn.unchecked_transaction()?;
        anomaly(&tx, kind, subject, host, source, fingerprint, now)?;
        tx.commit()?;
        Ok(())
    }

    pub fn anomalies(&self, host: &str) -> Result<Vec<Anomaly>, LedgerError> {
        let mut statement = self.conn.prepare(sql::ANOMALIES)?;
        let row = |row: &rusqlite::Row| {
            Ok(Anomaly {
                kind: row.get(0)?,
                subject: row.get(1)?,
                source: row.get(2)?,
                last_seen: time(row.get(3)?).unwrap_or(Timestamp::UNIX_EPOCH),
            })
        };
        Ok(statement.query_map([host], row)?.collect::<Result<Vec<_>, _>>()?)
    }

    /// Every parsed report of `host`, oldest first by its own start time.
    pub fn reports(&self, host: &str) -> Result<Vec<ReportFacts>, LedgerError> {
        let mut statement = self.conn.prepare(sql::REPORTS)?;
        let mut reports: Vec<ReportFacts> = statement
            .query_map([host], |row| row.get::<_, String>(0))?
            .filter_map(|facts| facts.ok().and_then(|f| serde_json::from_str(&f).ok()))
            .collect();
        reports.sort_by_key(|report| report.started_at);
        Ok(reports)
    }

    /// The newest parsed report of `host`, by its own start time.
    pub fn latest_report(&self, host: &str) -> Result<Option<ReportFacts>, LedgerError> {
        Ok(self.reports(host)?.pop())
    }

    /// Acknowledge one unacknowledged anomaly after an operator has investigated it.
    /// The row is kept, so the next scan that sees the same thing does not raise it again.
    pub fn acknowledge_anomaly(
        &self,
        host: &str,
        kind: &str,
        subject: &str,
        now: Timestamp,
    ) -> Result<bool, LedgerError> {
        Ok(self.conn.execute(sql::ACKNOWLEDGE, params![host, kind, subject, now.to_string()])? == 1)
    }

    /// Every known artifact of one source with its destinations and evidence, newest capture first.
    pub fn entries(&self, host: &str, source: &str) -> Result<Vec<Entry>, LedgerError> {
        let mut statement = self.conn.prepare(sql::ARTIFACTS)?;
        let artifacts = statement.query_map(params![host, source], |row| row.get::<_, String>(0))?;
        let mut entries = Vec::new();
        for facts in artifacts.collect::<Result<Vec<_>, _>>()? {
            let artifact: Artifact = serde_json::from_str(&facts).map_err(|_| LedgerError::Database)?;
            let destinations = self.destinations(host, &artifact.artifact_id)?;
            entries.push(Entry { artifact, destinations });
        }
        entries.sort_by(|a, b| {
            let (a, b) = (&a.artifact, &b.artifact);
            b.captured_at.cmp(&a.captured_at).then(a.artifact_id.cmp(&b.artifact_id))
        });
        Ok(entries)
    }

    fn destinations(&self, host: &str, artifact_id: &str) -> Result<Vec<Destination>, LedgerError> {
        let mut statement = self.conn.prepare(sql::DESTINATIONS)?;
        let row = |row: &rusqlite::Row| {
            Ok(Destination {
                key: row.get(0)?,
                tier: Tier::parse(&row.get::<_, String>(1)?).unwrap_or(Tier::Daily),
                present: row.get::<_, i64>(2)? == 1,
                size: row.get::<_, Option<i64>>(3)?.map(|s| s as u64),
                identity: Identity { etag: row.get(4)?, version: row.get(5)? },
                last_modified: time(row.get(6)?),
                acknowledged_at: time(row.get(7)?),
                evidence: Vec::new(),
            })
        };
        let mut rows = statement.query_map([host, artifact_id], row)?.collect::<Result<Vec<_>, _>>()?;
        for destination in &mut rows {
            destination.evidence = self.evidence(&destination.key)?;
        }
        Ok(rows)
    }

    pub fn evidence(&self, key: &str) -> Result<Vec<Evidence>, LedgerError> {
        let mut statement = self.conn.prepare(sql::EVIDENCE)?;
        let rows =
            statement.query_map([key], |row| row.get::<_, String>(0))?.collect::<Result<Vec<_>, _>>()?;
        rows.iter().map(|r| serde_json::from_str(r).map_err(|_| LedgerError::Database)).collect()
    }

    pub fn record_evidence(&self, evidence: &Evidence) -> Result<(), LedgerError> {
        self.conn
            .execute(sql::RECORD_EVIDENCE, params![evidence.key, evidence.artifact_id, json(evidence)])?;
        Ok(())
    }

    /// Persist one health dimension; returns the previous state when it changed.
    pub fn set_health(
        &mut self,
        host: &str,
        source: &str,
        dimension: &str,
        state: &str,
        reason: Option<&str>,
        now: Timestamp,
    ) -> Result<Option<Option<String>>, LedgerError> {
        let tx = self.conn.transaction()?;
        let key = params![host, source, dimension];
        let previous: Option<(String, Option<String>)> =
            tx.query_row(sql::HEALTH, key, |row| Ok((row.get(0)?, row.get(1)?))).optional()?;
        let unchanged = previous.as_ref().is_some_and(|(s, r)| s == state && r.as_deref() == reason);
        if !unchanged {
            let at = now.to_string();
            let from = previous.as_ref().map(|p| p.0.clone());
            tx.execute(sql::SET_HEALTH, params![host, source, dimension, state, reason, at])?;
            tx.execute(sql::TRANSITION, params![host, source, dimension, from, state, reason, at])?;
        }
        tx.commit()?;
        Ok((!unchanged).then(|| previous.map(|p| p.0)))
    }

    pub fn transitions(&self, host: &str, source: &str) -> Result<usize, LedgerError> {
        let count: i64 = self.conn.query_row(sql::TRANSITIONS, params![host, source], |row| row.get(0))?;
        Ok(count as usize)
    }
}

fn learn_version(tx: &Transaction, info: &ObjectInfo) -> rusqlite::Result<()> {
    if info.version.is_some() {
        tx.execute(sql::LEARN_VERSION, params![info.key, info.version, info.etag])?;
    }
    Ok(())
}

/// Record an anomaly, or see a recorded one again. `fingerprint` names what was
/// observed: the entity tag of the object or report, or the disagreeing digests.
/// An acknowledgement holds while it stays the same; a different one raises the
/// anomaly again, since that is a new occurrence under the same subject.
fn anomaly(
    tx: &Transaction,
    kind: &str,
    subject: &str,
    host: &str,
    source: Option<&str>,
    fingerprint: Option<&str>,
    now: Timestamp,
) -> rusqlite::Result<()> {
    tx.execute(sql::ANOMALY, params![kind, subject, host, source, now.to_string(), fingerprint])?;
    Ok(())
}

/// Make sure a key-only artifact row exists for a listed or acknowledged key.
fn ensure_artifact(tx: &Transaction, key: &BackupKey, now: Timestamp) -> rusqlite::Result<()> {
    merge_artifact(tx, &Artifact::from_key(key), now)
}

/// Better origins replace worse ones; a disagreeing digest from another origin is an anomaly.
fn merge_artifact(tx: &Transaction, artifact: &Artifact, now: Timestamp) -> rusqlite::Result<()> {
    let existing: Option<String> =
        tx.query_row(sql::ARTIFACT, [&artifact.host, &artifact.artifact_id], |row| row.get(0)).optional()?;
    if let Some(existing) = existing.and_then(|facts| serde_json::from_str::<Artifact>(&facts).ok()) {
        if let (Some(known), Some(claimed)) = (&existing.sha256, &artifact.sha256)
            && known != claimed
        {
            // The same two digests disagreeing again, in either order, are the same anomaly.
            let digests = format!("{}:{}", known.min(claimed), known.max(claimed));
            let (id, host, source) = (&artifact.artifact_id, &artifact.host, Some(artifact.source.as_str()));
            anomaly(tx, "conflicting_digest", id, host, source, Some(&digests), now)?;
        }
        if existing.origin > artifact.origin || (existing.origin == artifact.origin && existing == *artifact)
        {
            return Ok(());
        }
    }
    let values =
        params![artifact.artifact_id, artifact.host, artifact.source, artifact.origin as i64, json(artifact)];
    tx.execute(sql::SAVE_ARTIFACT, values)?;
    Ok(())
}

mod sql {
    pub const REPORT_KNOWN: &str = "SELECT 1 FROM reports WHERE key = ?1 AND etag = ?2";
    pub const SAVE_REPORT: &str = "INSERT OR REPLACE INTO reports (key, etag, host, observed_at, started_at, reason, facts) \
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)";
    pub const REPORTS: &str = "SELECT facts FROM reports WHERE host = ?1 AND facts IS NOT NULL";
    pub const ACKNOWLEDGED: &str = "INSERT INTO destinations (key, artifact_id, host, source, tier, present, acknowledged_at) \
        VALUES (?1, ?2, ?3, ?4, ?5, 0, ?6) ON CONFLICT (key) DO UPDATE SET acknowledged_at = COALESCE(acknowledged_at, ?6)";
    pub const MARK_UNSEEN: &str =
        "UPDATE destinations SET present = 2 WHERE host = ?1 AND source = ?2 AND tier = ?3 AND present = 1";
    pub const MARK_GONE: &str = "UPDATE destinations SET present = 0, gone_at = ?4 WHERE host = ?1 AND source = ?2 AND tier = ?3 AND present = 2";
    pub const ETAG: &str = "SELECT etag FROM destinations WHERE key = ?1";
    // Listings carry no version IDs: keep one learned from HEAD/GET for the same bytes.
    pub const LISTED: &str = "INSERT INTO destinations (key, artifact_id, host, source, tier, present, size, etag, version, \
        last_modified, first_seen, last_seen) VALUES (?1, ?2, ?3, ?4, ?5, 1, ?6, ?7, ?8, ?9, ?10, ?10) \
        ON CONFLICT (key) DO UPDATE SET present = 1, size = ?6, \
        version = CASE WHEN etag IS ?7 THEN COALESCE(version, ?8) ELSE ?8 END, etag = ?7, \
        last_modified = ?9, last_seen = ?10, gone_at = NULL, first_seen = COALESCE(first_seen, ?10), \
        metadata_read = CASE WHEN ?11 THEN 0 ELSE metadata_read END";
    pub const NEEDS_METADATA: &str = "SELECT d.key FROM destinations d \
        JOIN artifacts a ON a.host = d.host AND a.artifact_id = d.artifact_id \
        WHERE d.host = ?1 AND d.source = ?2 AND d.present = 1 AND d.metadata_read = 0 AND a.origin = ?3 ORDER BY d.key";
    pub const METADATA_READ: &str = "UPDATE destinations SET metadata_read = 1 WHERE key = ?1";
    pub const LEARN_VERSION: &str = "UPDATE destinations SET version = ?2 WHERE key = ?1 AND etag IS ?3";
    pub const RECORD_SCAN: &str = "INSERT INTO scans (host, attempted_at, completed_at, reason) VALUES (?1, ?2, ?3, ?4) \
        ON CONFLICT (host) DO UPDATE SET attempted_at = ?2, reason = ?4, completed_at = COALESCE(?3, completed_at)";
    pub const SCAN_STATE: &str = "SELECT attempted_at, completed_at, reason FROM scans WHERE host = ?1";
    pub const CLEAR_ANOMALIES: &str = "DELETE FROM anomalies WHERE host = ?1 AND kind = ?2";
    pub const ACKNOWLEDGE: &str = "UPDATE anomalies SET acknowledged_at = ?4 \
        WHERE host = ?1 AND kind = ?2 AND subject = ?3 AND acknowledged_at IS NULL";
    // Every SET expression reads the row as it was before this update.
    pub const ANOMALY: &str = "INSERT INTO anomalies (kind, subject, host, source, first_seen, last_seen, fingerprint) \
        VALUES (?1, ?2, ?3, ?4, ?5, ?5, ?6) ON CONFLICT (host, kind, subject) DO UPDATE SET last_seen = ?5, \
        acknowledged_at = CASE WHEN fingerprint IS ?6 THEN acknowledged_at END, fingerprint = ?6";
    pub const ANOMALIES: &str = "SELECT kind, subject, source, last_seen FROM anomalies \
        WHERE host = ?1 AND acknowledged_at IS NULL ORDER BY kind, subject";
    pub const ARTIFACT: &str = "SELECT facts FROM artifacts WHERE host = ?1 AND artifact_id = ?2";
    pub const ARTIFACTS: &str = "SELECT facts FROM artifacts WHERE host = ?1 AND source = ?2";
    pub const SAVE_ARTIFACT: &str = "INSERT OR REPLACE INTO artifacts (artifact_id, host, source, origin, facts) VALUES (?1, ?2, ?3, ?4, ?5)";
    pub const DESTINATIONS: &str = "SELECT key, tier, present, size, etag, version, last_modified, acknowledged_at \
        FROM destinations WHERE host = ?1 AND artifact_id = ?2 ORDER BY key";
    pub const EVIDENCE: &str = "SELECT record FROM evidence WHERE key = ?1 ORDER BY id";
    pub const RECORD_EVIDENCE: &str = "INSERT INTO evidence (key, artifact_id, record) VALUES (?1, ?2, ?3)";
    pub const HEALTH: &str =
        "SELECT state, reason FROM health WHERE host = ?1 AND source = ?2 AND dimension = ?3";
    pub const SET_HEALTH: &str = "INSERT OR REPLACE INTO health (host, source, dimension, state, reason, since) VALUES (?1, ?2, ?3, ?4, ?5, ?6)";
    pub const TRANSITION: &str = "INSERT INTO transitions (host, source, dimension, from_state, to_state, reason, at) \
        VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)";
    pub const TRANSITIONS: &str = "SELECT count(*) FROM transitions WHERE host = ?1 AND source = ?2";
}

#[cfg(test)]
mod tests;
