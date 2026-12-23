use super::*;
use crate::clock::FixedClock;
use crate::commands::testutil::config_in;

#[test]
fn prints_json_from_config_and_state() {
    let dir = tempfile::tempdir().unwrap();
    let config = config_in(dir.path(), "");
    let clock = FixedClock("2026-09-11T03:15:42Z".parse().unwrap());
    let mut out = Vec::new();
    assert_eq!(print(&config, &clock, &mut out).unwrap(), ExitCode::Success);
    let json: serde_json::Value = serde_json::from_slice(&out).unwrap();
    assert_eq!(json["host"], "app1");
    assert_eq!(json["generated_at"], "2026-09-11T03:15:42Z");
    assert_eq!(json["sources"][0]["key_prefix"], "daily/app1/uploads/");
    assert!(json["sources"][0]["last_run"].is_null());

    std::fs::create_dir_all(&config.noark.state_dir).unwrap();
    std::fs::write(State::path_in(&config.noark.state_dir), "{bad").unwrap();
    assert!(print(&config, &clock, &mut Vec::new()).is_err());
}
