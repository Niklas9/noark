use super::*;

#[test]
fn byte_sizes_are_exact_positive_and_checked() {
    for (input, expected) in
        [("1", 1), (" 2 kB ", 2_000), ("3MiB", 3 << 20), ("1TiB", 1 << 40), ("4GB", 4_000_000_000)]
    {
        assert_eq!(ByteSize::parse(input), Ok(ByteSize(expected)), "{input}");
    }
    for input in ["", "0", "0B", "-1", "1.5GiB", "1 PB", "x", "18446744073709551615TiB"] {
        assert!(ByteSize::parse(input).is_err(), "{input}");
    }
    let parsed: ByteSize = serde_json::from_value(serde_json::json!(5)).unwrap();
    assert_eq!(parsed, ByteSize(5));
    let parsed: ByteSize = serde_json::from_value(serde_json::json!("1MB")).unwrap();
    assert_eq!(parsed, ByteSize(1_000_000));
    assert!(serde_json::from_value::<ByteSize>(serde_json::json!(0)).is_err());
    assert!(serde_json::from_value::<ByteSize>(serde_json::json!("1 parsec")).is_err());
    assert!(serde_json::from_value::<ByteSize>(serde_json::json!(true)).is_err());
}

#[test]
fn durations_accept_friendly_and_iso_forms_and_keep_their_text() {
    for (input, seconds) in [("90s", 90), ("1h 30m", 5400), ("2d", 172_800), ("PT6H", 21_600)] {
        let duration = Duration::parse(input).unwrap();
        assert_eq!(duration.to_std(), std::time::Duration::from_secs(seconds), "{input}");
        assert_eq!(duration.signed().as_secs(), seconds as i64);
        assert_eq!(duration.to_string(), input);
    }
    for input in ["", "0s", "-5m", "soon"] {
        assert!(Duration::parse(input).is_err(), "{input}");
    }
    let parsed: Duration = serde_json::from_value(serde_json::json!("6h")).unwrap();
    assert_eq!(parsed.to_std().as_secs(), 21_600);
    assert!(serde_json::from_value::<Duration>(serde_json::json!("never")).is_err());
}
