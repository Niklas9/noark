use super::*;
use crate::keys::Tier;

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn host(weekly: Option<Weekday>, monthly: Option<u8>) -> crate::config::Host {
    crate::config::Host {
        name: "app1".into(),
        schedule: "15 3 * * *".into(),
        schedule_timezone: "UTC".into(),
        grace: crate::units::Duration::parse("6h").unwrap(),
        expected_since: None,
        daily: true,
        weekly,
        monthly,
        sources: vec![],
    }
}

#[test]
fn the_due_occurrence_waits_for_grace_in_the_declared_timezone() {
    let cron = parse_cron("15 3 * * *").unwrap();
    assert!(parse_cron("not cron").is_none());
    assert!(parse_cron("0 15 3 * * *").is_none(), "seconds are not allowed");
    let grace = SignedDuration::from_hours(6);
    let (due, before) = last_due(&cron, &TimeZone::UTC, ts("2026-10-15T09:15:00Z"), grace).unwrap();
    assert_eq!((due, before), (ts("2026-10-15T03:15:00Z"), Some(ts("2026-10-14T03:15:00Z"))));
    let (due, _) = last_due(&cron, &TimeZone::UTC, ts("2026-10-15T09:14:59Z"), grace).unwrap();
    assert_eq!(due, ts("2026-10-14T03:15:00Z"), "today's run is still within grace");
    let stockholm = TimeZone::get("Europe/Stockholm").unwrap();
    let (due, _) = last_due(&cron, &stockholm, ts("2026-10-15T12:00:00Z"), grace).unwrap();
    assert_eq!(due, ts("2026-10-15T01:15:00Z"), "03:15 CEST");
    // 02:30 does not exist on the spring-forward night in Stockholm; croner moves it.
    let gap = parse_cron("30 2 * * *").unwrap();
    let (due, _) = last_due(&gap, &stockholm, ts("2026-03-29T12:00:00Z"), grace).unwrap();
    assert_eq!(due, ts("2026-03-29T01:00:00Z"));
    assert!(last_due(&cron, &TimeZone::UTC, Timestamp::MIN, grace).is_none());
    assert_eq!(
        first_at_or_after(&cron, &TimeZone::UTC, ts("2026-10-12T00:00:00Z")),
        Some(ts("2026-10-12T03:15:00Z"))
    );
    assert_eq!(
        first_at_or_after(&cron, &TimeZone::UTC, ts("2026-10-12T03:15:00Z")),
        Some(ts("2026-10-12T03:15:00Z"))
    );
    let never = parse_cron("0 0 30 2 *").unwrap();
    assert_eq!(first_at_or_after(&never, &TimeZone::UTC, ts("2026-10-12T00:00:00Z")), None);
}

#[test]
fn tier_periods_match_the_writer_and_clamp_month_ends() {
    let date = |s: &str| s.parse::<Date>().unwrap();
    assert_eq!(weekly_period_start(date("2026-09-16"), Weekday::Sunday), date("2026-09-13"));
    assert_eq!(weekly_period_start(date("2026-09-13"), Weekday::Sunday), date("2026-09-13"));
    assert_eq!(monthly_period_start(date("2026-02-28"), 31), date("2026-02-28"));
    assert_eq!(monthly_period_start(date("2026-03-30"), 31), date("2026-02-28"));
    assert_eq!(monthly_period_start(date("2026-03-31"), 31), date("2026-03-31"));
    assert_eq!(monthly_period_start(date("2026-03-01"), 1), date("2026-03-01"));
    let at = ts("2026-09-16T12:00:00Z");
    let h = host(Some(Weekday::Sunday), Some(31));
    assert_eq!(period(&h, Tier::Daily, at), (ts("2026-09-16T00:00:00Z"), ts("2026-09-17T00:00:00Z")));
    assert_eq!(period(&h, Tier::Weekly, at), (ts("2026-09-13T00:00:00Z"), ts("2026-09-20T00:00:00Z")));
    assert_eq!(period(&h, Tier::Monthly, at), (ts("2026-08-31T00:00:00Z"), ts("2026-09-30T00:00:00Z")));
    let feb = ts("2026-02-10T00:00:00Z");
    assert_eq!(period(&h, Tier::Monthly, feb), (ts("2026-01-31T00:00:00Z"), ts("2026-02-28T00:00:00Z")));
    // Unconfigured tiers fall back to Monday weeks and first-of-month periods.
    let plain = host(None, None);
    assert_eq!(period(&plain, Tier::Weekly, at).0, ts("2026-09-14T00:00:00Z"));
    assert_eq!(period(&plain, Tier::Monthly, at), (ts("2026-09-01T00:00:00Z"), ts("2026-10-01T00:00:00Z")));
}
