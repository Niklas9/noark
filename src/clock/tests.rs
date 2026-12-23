use super::*;

#[test]
fn system_clock_is_roughly_now() {
    let before = Timestamp::now();
    let now = SystemClock.now();
    let after = Timestamp::now();
    assert!(before <= now && now <= after);
}

#[test]
fn fixed_clock_returns_its_instant() {
    let ts: Timestamp = "2026-09-11T03:15:42Z".parse().unwrap();
    assert_eq!(FixedClock(ts).now(), ts);
}

#[test]
fn override_none_gives_system_clock() {
    let clock = from_override(None).unwrap();
    let diff = Timestamp::now().as_second() - clock.now().as_second();
    assert!(diff.abs() < 5);
}

#[test]
fn override_some_gives_fixed_clock() {
    let clock = from_override(Some("2026-01-02T03:04:05Z")).unwrap();
    assert_eq!(key_timestamp(clock.now()), "2026-01-02T030405Z");
}

#[test]
fn override_invalid_is_an_error() {
    assert!(from_override(Some("not a time")).is_err());
}

#[test]
fn default_clock_honours_feature_gate() {
    // The env var is only read under the `test-clock` feature, which the
    // test suite enables. Setting the variable is process-global, so this
    // test is the only one touching it.
    // SAFETY: single-threaded access pattern; no other test reads this var.
    unsafe { std::env::set_var("NOARK_FAKE_NOW", "2030-05-06T07:08:09Z") };
    let clock = default_clock().unwrap();
    if cfg!(feature = "test-clock") {
        assert_eq!(key_timestamp(clock.now()), "2030-05-06T070809Z");
    } else {
        assert_ne!(key_timestamp(clock.now()), "2030-05-06T070809Z");
    }
    unsafe { std::env::remove_var("NOARK_FAKE_NOW") };
}

#[test]
fn key_timestamp_has_no_colons() {
    let ts: Timestamp = "2026-09-11T03:15:42.123Z".parse().unwrap();
    assert_eq!(key_timestamp(ts), "2026-09-11T031542Z");
}

#[test]
fn run_ids_use_injected_entropy_and_propagate_failure() {
    let now = "2026-10-15T12:00:00Z".parse().unwrap();
    let id = run_id_with(now, |bytes| {
        bytes.fill(0xab);
        Ok(())
    })
    .unwrap();
    assert_eq!(id, "2026-10-15T120000Z-abababababababababababababababab");
    assert!(run_id_with(now, |_| Err(std::io::Error::other("no entropy"))).is_err());
    let first = run_id(now).unwrap();
    let second = run_id(now).unwrap();
    assert_ne!(first, second);
    assert_eq!(first.len(), 51);
}
