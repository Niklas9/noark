use super::*;

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn last(at: &str) -> LastRun {
    LastRun { at: ts(at), key: "daily/h/s/x.zst".into(), bytes: 10, sha256: "ab".into(), artifact: None }
}

#[test]
fn missing_file_is_empty_state() {
    let dir = tempfile::tempdir().unwrap();
    let state = State::load(&State::path_in(dir.path())).unwrap();
    assert_eq!(state, State::default());
    assert_eq!(state.source("nope"), SourceState::default());
}

#[test]
fn save_and_load_round_trip() {
    let dir = tempfile::tempdir().unwrap();
    let path = State::path_in(dir.path());
    let mut state = State::default();
    state.record(
        "db",
        &[Tier::Daily, Tier::Weekly],
        ts("2026-09-11T03:15:42Z"),
        last("2026-09-11T03:15:42Z"),
    );
    state.save(&path).unwrap();
    assert!(!path.with_extension("json.tmp").exists(), "temp file renamed away");
    let loaded = State::load(&path).unwrap();
    assert_eq!(loaded, state);
    let s = loaded.source("db");
    assert_eq!(s.tier(Tier::Daily), Some(ts("2026-09-11T03:15:42Z")));
    assert_eq!(s.tier(Tier::Weekly), Some(ts("2026-09-11T03:15:42Z")));
    assert_eq!(s.tier(Tier::Monthly), None);
    assert_eq!(s.last.unwrap().bytes, 10);

    // A later monthly-only record keeps the older tiers and replaces `last`.
    state.record("db", &[Tier::Monthly], ts("2026-10-01T03:00:00Z"), last("2026-10-01T03:00:00Z"));
    let s = state.source("db");
    assert_eq!(s.daily, Some(ts("2026-09-11T03:15:42Z")));
    assert_eq!(s.monthly, Some(ts("2026-10-01T03:00:00Z")));
    assert_eq!(s.last.unwrap().at, ts("2026-10-01T03:00:00Z"));
}

#[test]
fn json_shape_is_stable() {
    let mut state = State::default();
    state.record("db", &[Tier::Daily], ts("2026-09-11T03:15:42Z"), last("2026-09-11T03:15:42Z"));
    let json = serde_json::to_value(&state).unwrap();
    assert_eq!(json["sources"]["db"]["daily"], "2026-09-11T03:15:42Z");
    assert!(json["sources"]["db"]["weekly"].is_null());
    assert_eq!(json["sources"]["db"]["last"]["key"], "daily/h/s/x.zst");
    let empty: State = serde_json::from_str("{}").unwrap();
    assert_eq!(empty, State::default());
}

#[test]
fn errors_are_typed() {
    let dir = tempfile::tempdir().unwrap();
    let path = State::path_in(dir.path());
    std::fs::write(&path, "{not json").unwrap();
    let err = State::load(&path).unwrap_err();
    assert!(matches!(err, StateError::Corrupt { .. }));
    assert!(err.to_string().contains("is corrupt"));

    // Reading a directory is an I/O error other than NotFound.
    let err = State::load(dir.path()).unwrap_err();
    assert!(matches!(err, StateError::Read { .. }), "{err}");
    assert!(err.to_string().contains("cannot read state file"));

    // Writing into a missing directory fails.
    let err = State::default().save(&dir.path().join("missing").join("state.json")).unwrap_err();
    assert!(matches!(err, StateError::Write { .. }));
    assert!(err.to_string().contains("cannot write state file"));

    // Rename fails when the target is a non-empty directory.
    let target = dir.path().join("dir.json");
    std::fs::create_dir(&target).unwrap();
    std::fs::write(target.join("child"), b"x").unwrap();
    let err = State::default().save(&target).unwrap_err();
    assert!(matches!(err, StateError::Write { .. }));
}

#[test]
fn historical_last_record_has_unknown_artifact_facts() {
    let state: State = serde_json::from_str(r#"{"sources":{"db":{"daily":"2026-09-11T03:15:42Z","last":{"at":"2026-09-11T03:15:42Z","key":"daily/h/db/old.zst","bytes":10,"sha256":"old-hash"}}}}"#).unwrap();
    let last = state.source("db").last.unwrap();
    assert_eq!(last.bytes, 10);
    assert!(last.artifact.is_none());
}

#[test]
fn migrate_legacy_without_inventing_tier_keys_and_keep_one_copy() {
    let dir = tempfile::tempdir().unwrap();
    let path = State::path_in(dir.path());
    let legacy = br#"{"sources":{"db":{"daily":"2026-09-11T03:15:42Z","weekly":"2026-09-11T03:15:42Z","last":{"at":"2026-09-11T03:15:42Z","key":"daily/h/db/old.zst","bytes":10,"sha256":"old"}}}}"#;
    std::fs::write(&path, legacy).unwrap();
    let state = State::load(&path).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), legacy, "inspection does not migrate");
    for upload in state.source("db").uploads.values() {
        assert!(upload.key.is_none() && upload.uploaded_at.is_none() && upload.artifact.is_none());
    }
    state.save(&path).unwrap();
    state.save(&path).unwrap();
    assert_eq!(std::fs::read(path.with_extension("json.pre-v2")).unwrap(), legacy);
    assert_eq!(State::load(&path).unwrap(), state);
    std::fs::write(&path, br#"{"schema_version":99}"#).unwrap();
    assert!(matches!(State::load(&path), Err(StateError::Unsupported)));
    assert!(matches!(state.save(&path), Err(StateError::Unsupported)));
    std::fs::write(&path, b"{bad").unwrap();
    assert!(matches!(state.save(&path), Err(StateError::Corrupt { .. })));
}

#[test]
fn delayed_upload_preserves_capture_time_and_never_regresses_newer_state() {
    let mut state = State::default();
    let old = last("2026-09-11T03:15:42Z");
    let mut new = last("2026-10-01T03:00:00Z");
    new.key = "weekly/h/s/new.zst".into();
    let upload_time = ts("2026-10-03T00:00:00Z");
    state.record_upload("db", Tier::Weekly, &new, upload_time);
    state.record_upload("db", Tier::Weekly, &old, upload_time);
    let source = state.source("db");
    assert_eq!(source.weekly, Some(new.at));
    assert_eq!(source.last.as_ref().unwrap().key, new.key);
    assert_eq!(source.uploads["weekly"].uploaded_at, Some(upload_time));
    assert_eq!(source.uploads["weekly"].captured_at, new.at);
    state.record_upload("db", Tier::Daily, &old, upload_time);
    assert_eq!(state.source("db").daily, Some(old.at));
    assert_eq!(state.source("db").last.unwrap(), new);
}

#[test]
fn malformed_state_shape_does_not_echo_values() {
    let dir = tempfile::tempdir().unwrap();
    let path = State::path_in(dir.path());
    let sentinel = "MOCK_PASSWORD=do-not-echo";
    std::fs::write(&path, serde_json::to_vec(&serde_json::json!({"sources":sentinel})).unwrap()).unwrap();
    let error = State::inspect(&path).unwrap_err();
    assert!(!error.to_string().contains(sentinel));
    assert_eq!(std::fs::read_dir(dir.path()).unwrap().count(), 1);
}
