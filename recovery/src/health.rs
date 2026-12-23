//! `check`: health of every expected source, evaluated from the ledger alone.
//!
//! Freshness, tier coverage, encryption policy, stored-byte verification,
//! restore evidence, writer incidents, anomalies and catalogue visibility are
//! separate dimensions with stable reason codes. An old restore drill does not
//! make the newest backup restorable, a replayed old artifact does not satisfy
//! today's schedule, and a later successful run does not erase an open
//! incident. Inaccessible or unknown evidence is `unknown`, never `ok`.
//! State changes are recorded so a wrapper can notify on transitions only.

use jiff::{SignedDuration, Timestamp};
use serde::Serialize;

use crate::config::{Config, Host, Source};
use crate::keys::Tier;
use crate::ledger::{Activity, Anomaly, Entry, Ledger, LedgerError, Level};
use crate::schedule;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum State {
    Ok,
    Failing,
    Unknown,
}

impl State {
    pub fn as_str(self) -> &'static str {
        match self {
            State::Ok => "ok",
            State::Failing => "failing",
            State::Unknown => "unknown",
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Dimension {
    pub name: &'static str,
    pub state: State,
    pub reason: Option<String>,
    /// True when this evaluation differs from the previous one.
    pub changed: bool,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct SourceHealth {
    pub host: String,
    pub source: String,
    pub satisfied: bool,
    pub newest_capture: Option<Timestamp>,
    /// The scheduled occurrence the newest backup must cover, when one is due.
    pub expected_capture_after: Option<Timestamp>,
    pub unverified_destinations: usize,
    pub oldest_unverified_capture: Option<Timestamp>,
    pub dimensions: Vec<Dimension>,
    pub anomalies: Vec<Anomaly>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
pub struct Health {
    pub schema_version: u32,
    pub evaluated_at: Timestamp,
    pub satisfied: bool,
    pub sources: Vec<SourceHealth>,
}

/// Captures may start slightly before their occurrence when clocks disagree.
const SCHEDULE_TOLERANCE: SignedDuration = SignedDuration::from_mins(5);

/// Captures further ahead than this are a writer clock problem, not evidence.
pub const FUTURE_TOLERANCE: SignedDuration = SignedDuration::from_hours(1);

/// When the provider first stored any present copy of the artifact.
fn uploaded(entry: &Entry) -> Option<Timestamp> {
    entry.destinations.iter().filter(|d| d.present).filter_map(|d| d.last_modified).min()
}

/// Whether an artifact's capture time can be believed. A capture starts before
/// its upload, so it may not lie more than the tolerance after the provider's
/// upload time, nor after `now`. Unlike a check against `now` alone, this
/// verdict does not change as time passes.
pub fn plausible(entry: &Entry, now: Timestamp) -> bool {
    let bound = uploaded(entry).map_or(now, |at| at.min(now));
    entry.artifact.captured_at.duration_until(bound) >= -FUTURE_TOLERANCE
}

type Verdict = (State, Option<String>);

fn ok() -> Verdict {
    (State::Ok, None)
}

fn failing(reason: &str) -> Verdict {
    (State::Failing, Some(reason.into()))
}

fn unknown(reason: &str) -> Verdict {
    (State::Unknown, Some(reason.into()))
}

fn present(entry: &Entry, tier: Option<Tier>) -> bool {
    entry.destinations.iter().any(|d| d.present && tier.is_none_or(|t| d.tier == t))
}

fn best(entry: &Entry) -> Option<Level> {
    entry.destinations.iter().filter(|d| d.present).filter_map(|d| d.best()).map(|(level, _)| level).max()
}

/// The capture time the newest daily backup must reach, if one is due yet.
fn due_since(host: &Host, now: Timestamp) -> Option<Timestamp> {
    let cron = schedule::parse_cron(&host.schedule)?;
    let zone = jiff::tz::TimeZone::get(&host.schedule_timezone).ok()?;
    let (due, before) = schedule::last_due(&cron, &zone, now, host.grace.signed())?;
    let half_interval = before.map_or(SCHEDULE_TOLERANCE, |b| b.duration_until(due) / 2);
    Some(due - SCHEDULE_TOLERANCE.min(half_interval))
}

fn pending(host: &Host, required_from: Timestamp) -> bool {
    host.expected_since.is_some_and(|since| required_from < since)
}

fn catalogue(config: &Config, ledger: &Ledger, host: &Host, now: Timestamp) -> Result<Verdict, LedgerError> {
    Ok(match ledger.scan_state(&host.name)? {
        None => unknown("never_scanned"),
        Some(state) => match (state.reason, state.completed_at) {
            (Some(reason), _) => unknown(&reason),
            (None, Some(done)) if done.duration_until(now) <= config.companion.max_catalogue_age.signed() => {
                ok()
            }
            _ => unknown("catalogue_stale"),
        },
    })
}

fn freshness(host: &Host, source: &Source, entries: &[Entry], skewed: &[Entry], now: Timestamp) -> Verdict {
    // A backup arrived when one was needed, but its capture time cannot be believed.
    let late = |reason: &str, needed: Timestamp| {
        let arrived = skewed.iter().any(|e| uploaded(e).is_some_and(|at| at >= needed));
        failing(if arrived { "capture_in_future" } else { reason })
    };
    let newest = entries.iter().filter(|e| present(e, None)).map(|e| e.artifact.captured_at).max();
    if let (Some(max), Some(newest)) = (&source.max_backup_age, newest)
        && newest.duration_until(now) > max.signed()
    {
        return late("backup_too_old", now - max.signed());
    }
    match (host.daily.then(|| due_since(host, now)).flatten(), newest) {
        (Some(since), _) if pending(host, since) => (State::Ok, Some("pending_first_backup".into())),
        (Some(since), None) => late("no_backup_found", since),
        (Some(since), Some(newest)) if newest < since => late("missing_scheduled_backup", since),
        _ => ok(),
    }
}

fn tiers(host: &Host, entries: &[Entry], now: Timestamp) -> Verdict {
    let mut missing = Vec::new();
    for tier in host.tiers() {
        let required_from = match tier {
            Tier::Daily => match due_since(host, now) {
                Some(since) => since,
                None => continue,
            },
            Tier::Weekly | Tier::Monthly => {
                let (start, _) = schedule::period(host, tier, now);
                let first = schedule::parse_cron(&host.schedule).and_then(|cron| {
                    let zone = jiff::tz::TimeZone::get(&host.schedule_timezone).ok()?;
                    schedule::first_at_or_after(&cron, &zone, start)
                });
                let started = first.is_some_and(|first| first.duration_until(now) >= host.grace.signed());
                // Early in a period its copy may not exist yet; the previous period's must.
                if started {
                    start
                } else {
                    schedule::period(host, tier, start - SignedDuration::from_secs(1)).0
                }
            }
        };
        let covered =
            entries.iter().any(|e| e.artifact.captured_at >= required_from && present(e, Some(tier)));
        if !covered && !pending(host, required_from) {
            missing.push(tier.as_str());
        }
    }
    if missing.is_empty() { ok() } else { failing(&format!("tier_missing:{}", missing.join(","))) }
}

/// Every artifact must be encrypted; whether to post-quantum recipients only
/// is proven when verification decodes it (`not_post_quantum` otherwise).
fn encryption(entries: &[Entry]) -> Verdict {
    let Some(newest) = entries.iter().find(|e| present(e, None)) else {
        return ok();
    };
    match newest.artifact.encrypted {
        None => unknown("encryption_unknown"),
        Some(false) => failing("encryption_policy_violated"),
        Some(true) => ok(),
    }
}

/// Evidence of `level` for a recent enough capture, and no failed newest attempt.
fn evidence(
    entries: &[Entry],
    level: Level,
    activity: Activity,
    max_age: SignedDuration,
    now: Timestamp,
    names: [&str; 3],
) -> Verdict {
    let [stale, never, failed] = names;
    let newest_failed = entries.iter().find(|e| present(e, None)).is_some_and(|newest| {
        newest
            .destinations
            .iter()
            .flat_map(|d| d.evidence.iter().filter(move |e| e.identity.same_bytes(&d.identity)))
            .filter(|e| e.activity == activity)
            .max_by_key(|e| e.finished_at)
            .is_some_and(|e| e.failed)
    });
    if newest_failed {
        return failing(failed);
    }
    match entries.iter().find(|e| best(e).is_some_and(|best| best >= level)) {
        None => failing(never),
        Some(e) if e.artifact.captured_at.duration_until(now) > max_age => failing(stale),
        Some(_) => ok(),
    }
}

fn incidents(ledger: &Ledger, host: &Host, source: &Source) -> Result<Verdict, LedgerError> {
    let reports = ledger.reports(&host.name)?;
    let Some(latest) = reports.last() else {
        return Ok(unknown("no_report"));
    };
    if !latest.open_incidents.is_empty() {
        return Ok(failing("writer_incident_open"));
    }
    let latest_outcome = reports
        .iter()
        .rev()
        .find_map(|r| r.sources.iter().find(|s| s.name == source.name).map(|s| s.status.clone()));
    Ok(if latest_outcome.as_deref() == Some("failed") { failing("source_failed_reported") } else { ok() })
}

/// Document kinds the companion could not read, as opposed to suspicious content.
const UNREADABLE: [&str; 3] = ["unsupported_report_schema", "document_too_large", "malformed_document"];

fn anomalies(found: &[Anomaly]) -> (Verdict, Verdict) {
    let (manifest, other): (Vec<&Anomaly>, Vec<&Anomaly>) =
        found.iter().partition(|a| a.kind == "manifest_disagreement");
    let inventory = if manifest.is_empty() { ok() } else { failing("inventory_mismatch") };
    let integrity = if other.is_empty() {
        ok()
    } else if other.iter().all(|a| UNREADABLE.contains(&a.kind.as_str())) {
        unknown("unreadable_documents")
    } else {
        failing("anomalies_present")
    };
    (inventory, integrity)
}

pub fn check(
    config: &Config,
    ledger: &mut Ledger,
    now: Timestamp,
    host_filter: Option<&str>,
    source_filter: Option<&str>,
) -> Result<Health, LedgerError> {
    let mut sources = Vec::new();
    for host in config.hosts.iter().filter(|h| host_filter.is_none_or(|n| n == h.name)) {
        let host_anomalies = ledger.anomalies(&host.name)?;
        for source in host.sources.iter().filter(|s| source_filter.is_none_or(|n| n == s.name)) {
            let all = ledger.entries(&host.name, &source.name)?;
            // A capture dated after its own upload proves nothing about freshness or evidence.
            let (entries, skewed): (Vec<Entry>, Vec<Entry>) =
                all.iter().cloned().partition(|e| plausible(e, now));
            let found: Vec<Anomaly> = host_anomalies
                .iter()
                .filter(|a| a.source.as_deref().is_none_or(|s| s == source.name))
                .cloned()
                .collect();
            let (inventory, integrity) = anomalies(&found);
            let mut verdicts = vec![
                ("catalogue", catalogue(config, ledger, host, now)?),
                ("freshness", freshness(host, source, &entries, &skewed, now)),
                ("tiers", tiers(host, &entries, now)),
                ("encryption", encryption(&entries)),
                ("incidents", incidents(ledger, host, source)?),
                ("inventory", inventory),
                ("anomalies", integrity),
            ];
            if let Some(max) = &source.max_verification_age {
                let names = ["verification_stale", "never_verified", "verification_failed"];
                let verdict = evidence(
                    &entries,
                    Level::StoredBytesVerified,
                    Activity::Verify,
                    max.signed(),
                    now,
                    names,
                );
                verdicts.push(("verification", verdict));
            }
            if let Some(max) = &source.max_restore_age {
                let level =
                    if source.assertions.is_some() { Level::AssertionsPassed } else { Level::Restored };
                let names = ["restore_stale", "never_restored", "restore_failed"];
                verdicts
                    .push(("restore", evidence(&entries, level, Activity::Drill, max.signed(), now, names)));
            }
            let mut dimensions = Vec::new();
            for (name, (state, reason)) in verdicts {
                let changed = ledger
                    .set_health(&host.name, &source.name, name, state.as_str(), reason.as_deref(), now)?
                    .is_some();
                dimensions.push(Dimension { name, state, reason, changed });
            }
            // Verification is about the bytes, whatever their capture time claims.
            let unverified: Vec<&Entry> = all
                .iter()
                .filter(|e| {
                    e.destinations
                        .iter()
                        .any(|d| d.present && d.best().is_none_or(|(l, _)| l < Level::StoredBytesVerified))
                })
                .collect();
            sources.push(SourceHealth {
                host: host.name.clone(),
                source: source.name.clone(),
                satisfied: dimensions.iter().all(|d| d.state == State::Ok),
                newest_capture: entries
                    .iter()
                    .filter(|e| present(e, None))
                    .map(|e| e.artifact.captured_at)
                    .max(),
                expected_capture_after: host.daily.then(|| due_since(host, now)).flatten(),
                unverified_destinations: unverified
                    .iter()
                    .map(|e| {
                        e.destinations
                            .iter()
                            .filter(|d| {
                                d.present && d.best().is_none_or(|(l, _)| l < Level::StoredBytesVerified)
                            })
                            .count()
                    })
                    .sum(),
                oldest_unverified_capture: unverified.iter().map(|e| e.artifact.captured_at).min(),
                dimensions,
                anomalies: found,
            });
        }
    }
    Ok(Health {
        schema_version: 1,
        evaluated_at: now,
        satisfied: sources.iter().all(|s| s.satisfied),
        sources,
    })
}

#[cfg(test)]
mod tests;
