//! When a backup should exist. Cron occurrences are evaluated in the declared
//! schedule timezone; tier periods use UTC dates, exactly as the writer does.

use jiff::civil::{Date, Weekday};
use jiff::tz::TimeZone;
use jiff::{SignedDuration, Timestamp};

pub fn parse_cron(schedule: &str) -> Option<croner::Cron> {
    use croner::parser::{CronParser, Seconds};
    CronParser::builder().seconds(Seconds::Disallowed).build().parse(schedule).ok()
}

/// The newest scheduled occurrence whose grace period has fully elapsed, and
/// the one before it. `None` when no occurrence is old enough yet.
pub fn last_due(
    cron: &croner::Cron,
    zone: &TimeZone,
    now: Timestamp,
    grace: SignedDuration,
) -> Option<(Timestamp, Option<Timestamp>)> {
    let cutoff = now.checked_sub(grace).ok()?.to_zoned(zone.clone());
    let due = cron.find_previous_occurrence(&cutoff, true).ok()?;
    let before = cron.find_previous_occurrence(&due, false).ok().map(|z| z.timestamp());
    Some((due.timestamp(), before))
}

/// The first scheduled occurrence at or after `from`.
pub fn first_at_or_after(cron: &croner::Cron, zone: &TimeZone, from: Timestamp) -> Option<Timestamp> {
    cron.find_next_occurrence(&from.to_zoned(zone.clone()), true).ok().map(|z| z.timestamp())
}

pub fn utc_date(at: Timestamp) -> Date {
    at.to_zoned(TimeZone::UTC).date()
}

pub fn utc_midnight(date: Date) -> Timestamp {
    date.to_zoned(TimeZone::UTC).expect("UTC midnight exists").timestamp()
}

/// First day of the weekly period containing `today`.
pub fn weekly_period_start(today: Date, start: Weekday) -> Date {
    today.checked_sub(jiff::Span::new().days(i64::from(today.weekday().since(start)))).expect("date in range")
}

/// First day of the monthly period containing `today`; a day beyond the
/// month's length clamps to its last day, so `31` starts a period every month.
pub fn monthly_period_start(today: Date, day: u8) -> Date {
    let clamp =
        |d: Date| d.first_of_month().with().day((day as i8).min(d.days_in_month())).build().expect("valid");
    let this_month = clamp(today);
    if this_month <= today {
        this_month
    } else {
        clamp(today.first_of_month().yesterday().expect("date in range"))
    }
}

/// The period of `tier` containing `at`, as UTC instants `[start, end)`.
pub fn period(host: &crate::config::Host, tier: crate::keys::Tier, at: Timestamp) -> (Timestamp, Timestamp) {
    use crate::keys::Tier;
    let today = utc_date(at);
    let (start, next) = match tier {
        Tier::Daily => (today, today.tomorrow().expect("date in range")),
        Tier::Weekly => {
            let start = weekly_period_start(today, host.weekly.unwrap_or(Weekday::Monday));
            (start, start.checked_add(jiff::Span::new().days(7)).expect("date in range"))
        }
        Tier::Monthly => {
            let day = host.monthly.unwrap_or(1);
            let start = monthly_period_start(today, day);
            let mut probe = start;
            while monthly_period_start(probe, day) == start {
                probe = probe.tomorrow().expect("date in range");
            }
            (start, probe)
        }
    };
    (utc_midnight(start), utc_midnight(next))
}

#[cfg(test)]
mod tests;
