use super::ExitCode;

#[test]
fn codes_match_the_documented_numbers() {
    assert_eq!(ExitCode::Success.code(), 0);
    assert_eq!(ExitCode::Config.code(), 1);
    assert_eq!(ExitCode::SourceFailed.code(), 2);
    assert_eq!(ExitCode::UploadSpooled.code(), 3);
}

#[test]
fn worst_picks_the_more_severe_outcome() {
    assert_eq!(ExitCode::Success.worst(ExitCode::UploadSpooled), ExitCode::UploadSpooled);
    assert_eq!(ExitCode::UploadSpooled.worst(ExitCode::Success), ExitCode::UploadSpooled);
    assert_eq!(ExitCode::UploadSpooled.worst(ExitCode::SourceFailed), ExitCode::SourceFailed);
    assert_eq!(ExitCode::SourceFailed.worst(ExitCode::UploadSpooled), ExitCode::SourceFailed);
    assert_eq!(ExitCode::SourceFailed.worst(ExitCode::Config), ExitCode::Config);
    assert_eq!(ExitCode::Success.worst(ExitCode::Success), ExitCode::Success);
}

#[test]
fn incidents_outrank_work_failures_and_setup_outranks_incidents() {
    assert_eq!(ExitCode::SkippedLocked.code(), 4);
    assert_eq!(ExitCode::Incident.code(), 5);
    assert_eq!(ExitCode::SkippedLocked.worst(ExitCode::Success), ExitCode::SkippedLocked);
    assert_eq!(ExitCode::SourceFailed.worst(ExitCode::Incident), ExitCode::Incident);
    assert_eq!(ExitCode::Incident.worst(ExitCode::Config), ExitCode::Config);
}
