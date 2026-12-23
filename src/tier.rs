//! Tier decisions (daily / weekly / monthly) and object key naming.
//!
//! Everything here is a pure function of `(config, now, state)` so it can be
//! tested with a fixed clock and an in-memory state.

use std::fmt;

use jiff::Timestamp;
use jiff::civil::{Date, Weekday};
use jiff::tz::TimeZone;

use crate::clock::key_timestamp;
use crate::config::{MonthlyTier, TiersSection, WeeklyTier};
use crate::state::SourceState;

/// A retention tier. Each maps to a key prefix with its own bucket lifecycle rule.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, serde::Serialize, serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum Tier {
    Daily,
    Weekly,
    Monthly,
}

impl Tier {
    /// The key prefix, e.g. `daily`.
    pub fn prefix(self) -> &'static str {
        match self {
            Tier::Daily => "daily",
            Tier::Weekly => "weekly",
            Tier::Monthly => "monthly",
        }
    }

    /// All tiers, in upload order.
    pub const ALL: [Tier; 3] = [Tier::Daily, Tier::Weekly, Tier::Monthly];
}

impl fmt::Display for Tier {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.prefix())
    }
}

/// UTC calendar date of a timestamp.
pub fn utc_date(ts: Timestamp) -> Date {
    ts.to_zoned(TimeZone::UTC).date()
}

/// First day of the weekly period containing `today`, given the weekday
/// periods start on. `today` itself if it is that weekday.
pub fn weekly_period_start(today: Date, start_day: Weekday) -> Date {
    // Weekday::since counts days from `start_day` forward to today's weekday, 0..=6.
    let days_back = i64::from(today.weekday().since(start_day));
    today.checked_sub(jiff::Span::new().days(days_back)).expect("date stays in range")
}

/// First day of the monthly period containing `today`, given the day of month
/// periods start on. A `day` beyond the month's length clamps to its last day,
/// so `monthly = 31` still starts a period every month.
pub fn monthly_period_start(today: Date, day: u8) -> Date {
    let clamp = |d: Date| {
        d.first_of_month()
            .with()
            .day(i8::try_from(day).expect("day <= 31").min(d.days_in_month()))
            .build()
            .expect("valid day")
    };
    let this_month = clamp(today);
    if this_month <= today {
        this_month
    } else {
        // Period started last month; step back into it and clamp again.
        let last_month = today.first_of_month().yesterday().expect("date stays in range");
        clamp(last_month)
    }
}

/// Which tiers need an upload right now for one source.
///
/// Daily is due on every run. Weekly/monthly are due when the last recorded
/// upload of that tier predates the current period's start, so a run that
/// missed the configured day still catches up on the next successful run.
pub fn due_tiers(tiers: &TiersSection, now: Timestamp, state: &SourceState) -> Vec<Tier> {
    let today = utc_date(now);
    let mut due = Vec::new();
    if tiers.daily {
        due.push(Tier::Daily);
    }
    if let WeeklyTier::On(start_day) = tiers.weekly {
        let period_start = weekly_period_start(today, start_day);
        if state.weekly.is_none_or(|last| utc_date(last) < period_start) {
            due.push(Tier::Weekly);
        }
    }
    if let MonthlyTier::On(day) = tiers.monthly {
        let period_start = monthly_period_start(today, day);
        if state.monthly.is_none_or(|last| utc_date(last) < period_start) {
            due.push(Tier::Monthly);
        }
    }
    due
}

/// `{tier}/{host}/{source}/{run_id}.{ext}`
pub fn object_key(tier: Tier, host: &str, source: &str, run_id: &str, ext: &str) -> String {
    format!("{}/{host}/{source}/{run_id}.{ext}", tier.prefix())
}

/// `{tier}/{host}/{source}/` — what the observer lists to find the newest backup.
pub fn key_prefix(tier: Tier, host: &str, source: &str) -> String {
    format!("{}/{host}/{source}/", tier.prefix())
}

/// `manifest/{host}/manifest.json` — the one object noark overwrites.
pub fn manifest_key(host: &str) -> String {
    format!("manifest/{host}/manifest.json")
}

/// `runs/{host}/{run_id}.json` — one report per run, never overwritten.
pub fn report_key(host: &str, run_id: &str) -> String {
    format!("runs/{host}/{run_id}.json")
}

/// `probe/{host}/{YYYY-MM-DDTHHMMSSZ}` — written by `noark check`.
pub fn probe_key(host: &str, at: Timestamp) -> String {
    format!("probe/{host}/{}", key_timestamp(at))
}

#[cfg(test)]
mod tests;
