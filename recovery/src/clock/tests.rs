use super::*;

#[test]
fn clocks_report_now() {
    let fixed: Timestamp = "2026-10-15T00:00:00Z".parse().unwrap();
    assert_eq!(FixedClock(fixed).now(), fixed);
    assert!(SystemClock.now() > fixed);
}
