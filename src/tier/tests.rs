use super::*;
use crate::config::{MonthlyTier, WeeklyTier};

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn date(s: &str) -> Date {
    s.parse().unwrap()
}

fn all_tiers() -> TiersSection {
    TiersSection { daily: true, weekly: WeeklyTier::On(Weekday::Sunday), monthly: MonthlyTier::On(1) }
}

#[test]
fn tier_names_and_serialisation() {
    assert_eq!(Tier::Daily.prefix(), "daily");
    assert_eq!(Tier::Weekly.to_string(), "weekly");
    assert_eq!(Tier::Monthly.to_string(), "monthly");
    assert_eq!(serde_json::to_string(&Tier::ALL.to_vec()).unwrap(), r#"["daily","weekly","monthly"]"#);
    let back: Vec<Tier> = serde_json::from_str(r#"["monthly"]"#).unwrap();
    assert_eq!(back, vec![Tier::Monthly]);
}

#[test]
fn weekly_period_starts() {
    // 2026-09-11 is a Friday.
    assert_eq!(weekly_period_start(date("2026-09-11"), Weekday::Sunday), date("2026-09-06"));
    assert_eq!(weekly_period_start(date("2026-09-11"), Weekday::Friday), date("2026-09-11"));
    assert_eq!(weekly_period_start(date("2026-09-11"), Weekday::Saturday), date("2026-09-05"));
    assert_eq!(weekly_period_start(date("2026-09-11"), Weekday::Monday), date("2026-09-07"));
}

#[test]
fn monthly_period_starts() {
    assert_eq!(monthly_period_start(date("2026-09-11"), 1), date("2026-09-01"));
    assert_eq!(monthly_period_start(date("2026-09-11"), 11), date("2026-09-11"));
    assert_eq!(monthly_period_start(date("2026-09-11"), 15), date("2026-08-15"));
    // Clamping: day 31 in a 30-day month, and February.
    assert_eq!(monthly_period_start(date("2026-09-30"), 31), date("2026-09-30"));
    assert_eq!(monthly_period_start(date("2026-09-29"), 31), date("2026-08-31"));
    assert_eq!(monthly_period_start(date("2026-03-01"), 31), date("2026-02-28"));
    assert_eq!(monthly_period_start(date("2026-01-01"), 15), date("2025-12-15"));
}

#[test]
fn first_run_uploads_everything() {
    let due = due_tiers(&all_tiers(), ts("2026-09-11T03:15:00Z"), &SourceState::default());
    assert_eq!(due, vec![Tier::Daily, Tier::Weekly, Tier::Monthly]);
}

#[test]
fn second_run_same_day_is_daily_only() {
    let first = ts("2026-09-11T03:15:00Z");
    let state = SourceState { weekly: Some(first), monthly: Some(first), ..Default::default() };
    let due = due_tiers(&all_tiers(), ts("2026-09-11T22:00:00Z"), &state);
    assert_eq!(due, vec![Tier::Daily]);
}

#[test]
fn week_rollover_triggers_weekly() {
    // Last weekly on Fri 2026-09-11; Sunday 2026-09-13 starts a new period.
    let state = SourceState { weekly: Some(ts("2026-09-11T03:15:00Z")), ..Default::default() };
    let tiers =
        TiersSection { daily: true, weekly: WeeklyTier::On(Weekday::Sunday), monthly: MonthlyTier::Off };
    assert_eq!(due_tiers(&tiers, ts("2026-09-12T03:15:00Z"), &state), vec![Tier::Daily]);
    assert_eq!(due_tiers(&tiers, ts("2026-09-13T03:15:00Z"), &state), vec![Tier::Daily, Tier::Weekly]);
    // A missed Sunday is caught up on Tuesday.
    assert_eq!(due_tiers(&tiers, ts("2026-09-15T03:15:00Z"), &state), vec![Tier::Daily, Tier::Weekly]);
}

#[test]
fn month_rollover_and_missed_first() {
    let state = SourceState { monthly: Some(ts("2026-09-01T03:15:00Z")), ..Default::default() };
    let tiers = TiersSection { daily: true, weekly: WeeklyTier::Off, monthly: MonthlyTier::On(1) };
    assert_eq!(due_tiers(&tiers, ts("2026-09-30T03:15:00Z"), &state), vec![Tier::Daily]);
    assert_eq!(due_tiers(&tiers, ts("2026-10-01T03:15:00Z"), &state), vec![Tier::Daily, Tier::Monthly]);
    // The cron run on the 1st was missed; the 3rd still produces a monthly.
    assert_eq!(due_tiers(&tiers, ts("2026-10-03T03:15:00Z"), &state), vec![Tier::Daily, Tier::Monthly]);
}

#[test]
fn daily_can_be_disabled() {
    let tiers = TiersSection { daily: false, weekly: WeeklyTier::Off, monthly: MonthlyTier::On(1) };
    let state = SourceState { monthly: Some(ts("2026-09-05T00:00:00Z")), ..Default::default() };
    assert!(due_tiers(&tiers, ts("2026-09-11T03:15:00Z"), &state).is_empty());
}

#[test]
fn keys() {
    let at = ts("2026-09-11T03:15:42Z");
    assert_eq!(
        object_key(Tier::Daily, "app1", "app-db", &key_timestamp(at), "pgdump.zst"),
        "daily/app1/app-db/2026-09-11T031542Z.pgdump.zst"
    );
    assert_eq!(key_prefix(Tier::Weekly, "app1", "app-db"), "weekly/app1/app-db/");
    assert_eq!(manifest_key("app1"), "manifest/app1/manifest.json");
    assert_eq!(probe_key("app1", at), "probe/app1/2026-09-11T031542Z");
    assert_eq!(report_key("app1", &key_timestamp(at)), "runs/app1/2026-09-11T031542Z.json");
}
