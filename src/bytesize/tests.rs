use super::*;

#[test]
fn rates_require_positive_checked_byte_sizes_per_second() {
    for (input, expected) in [("10MiB/s", 10 << 20), ("1 B/s", 1), ("2MB/s", 2_000_000)] {
        let rate: ByteRate = serde_json::from_value(serde_json::json!(input)).unwrap();
        assert_eq!(rate.0.get(), expected);
    }
    for input in ["0B/s", "10MiB", "1Mb/s", "1MiB/min", "-1B/s", "0.5MiB/s", "18446744073709551615TiB/s"] {
        assert!(serde_json::from_value::<ByteRate>(serde_json::json!(input)).is_err());
    }
    assert!(serde_json::from_value::<ByteRate>(serde_json::json!(10)).is_err());
}

#[test]
fn decimal_and_binary_sizes_are_exact_and_checked() {
    for (input, expected) in [
        ("1", 1),
        ("1B", 1),
        (" 2 kB ", 2000),
        ("2MB", 2_000_000),
        ("3GB", 3_000_000_000),
        ("4TB", 4_000_000_000_000),
        ("2KiB", 2048),
        ("2MiB", 2 << 20),
        ("2GiB", 2 << 30),
        ("2TiB", 2 << 40),
    ] {
        assert_eq!(ByteSize::parse(input), Ok(ByteSize(expected)));
    }
    for input in [
        "",
        "0",
        "0GiB",
        "1.5GiB",
        "-1",
        "+1",
        "1e3",
        "2KB",
        "1MB/s",
        "18446744073709551616",
        "18446744073709551615TB",
    ] {
        assert!(ByteSize::parse(input).is_err());
    }
    assert_eq!(serde_json::from_str::<ByteSize>("1024").unwrap(), ByteSize(1024));
    assert_eq!(serde_json::from_str::<ByteSize>("\"1KiB\"").unwrap(), ByteSize(1024));
    for invalid in ["0", "-1", "1.5", "true", "\"1W\""] {
        assert!(serde_json::from_str::<ByteSize>(invalid).is_err());
    }
    assert_eq!(serde_json::to_string(&ByteSize(1024)).unwrap(), "1024");
}
