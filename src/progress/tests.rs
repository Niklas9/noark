use super::*;
use crate::spool::{EntryKind, Phase as QueuePhase, Spool, SpoolEntry};
use crate::storage::ObjectMetadata;

fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

fn entry(keys: usize, artifact: bool) -> SpoolEntry {
    SpoolEntry {
        schema_version: crate::spool::SCHEMA_VERSION,
        id: "entry-1".into(),
        source: "source".into(),
        keys: (0..keys).map(|i| format!("daily/h/source/{i}")).collect(),
        metadata: ObjectMetadata::new(),
        attempts: 0,
        created_at: ts("2026-10-15T12:00:00Z"),
        artifact: artifact.then(crate::artifact::tests::descriptor),
        kind: EntryKind::Backup,
        phase: QueuePhase::Pending,
        bytes_stored: Some(100),
        sha256: Some("a".repeat(64)),
        destination: None,
        destination_assumed: false,
        migration_baseline: false,
        migrated_from_flat: false,
        last_attempt: None,
        last_error: None,
    }
}

#[derive(Clone, Default)]
struct Capture(Arc<Mutex<Vec<u8>>>);

impl std::io::Write for Capture {
    fn write(&mut self, buf: &[u8]) -> std::io::Result<usize> {
        self.0.lock().unwrap().extend_from_slice(buf);
        Ok(buf.len())
    }
    fn flush(&mut self) -> std::io::Result<()> {
        Ok(())
    }
}

impl<'a> tracing_subscriber::fmt::MakeWriter<'a> for Capture {
    type Writer = Capture;
    fn make_writer(&'a self) -> Capture {
        self.clone()
    }
}

impl Capture {
    fn text(&self) -> String {
        String::from_utf8(self.0.lock().unwrap().clone()).unwrap()
    }
}

#[test]
fn dumping_reports_live_counters_and_no_upload_estimate() {
    let progress = Progress::new("run-1", None);
    let idle = progress.snapshot(ts("2026-10-15T12:00:00Z"), None);
    assert_eq!((idle.phase, idle.attempted_bytes, idle.queue_entries), (None, None, None));
    let produced = progress.begin_dump("db", "run-1/db");
    produced.bytes_uncompressed.store(1000, Ordering::Relaxed);
    produced.bytes_compressed.store(300, Ordering::Relaxed);
    produced.bytes_stored.store(320, Ordering::Relaxed);
    let queue = crate::spool::SpoolStatus { entries: 2, bytes: 4096 };
    let s = progress.snapshot(ts("2026-10-15T12:00:00Z"), Some(queue));
    assert_eq!(s.phase, Some(Phase::Dumping));
    assert_eq!((s.source.as_deref(), s.artifact_id.as_deref()), (Some("db"), Some("run-1/db")));
    assert_eq!(
        (s.bytes_uncompressed, s.bytes_compressed, s.bytes_stored),
        (Some(1000), Some(300), Some(320))
    );
    assert_eq!((s.upload_percent, s.eta_seconds, s.upload_bytes_total), (None, None, None));
    assert_eq!((s.queue_entries, s.queue_bytes), (Some(2), Some(4096)));
    progress.finish();
    assert_eq!(progress.snapshot(ts("2026-10-15T12:00:00Z"), None).phase, None);
    // Updates between phases are ignored rather than resurrecting a phase.
    progress.begin_object();
    progress.end_object(true);
    assert_eq!(progress.snapshot(ts("2026-10-15T12:00:00Z"), None).phase, None);
    assert_eq!(Phase::Replaying.as_str(), "replaying");
}

#[test]
fn committed_upload_progress_counts_acknowledgements_not_attempts() {
    let traffic = Arc::new(Traffic::default());
    let progress = Progress::new("run-1", Some(traffic.clone()));
    progress.begin_delivery(false, &entry(2, false));
    let at = ts("2026-10-15T12:00:00Z");
    let start = progress.snapshot(at, None);
    assert_eq!(start.phase, Some(Phase::Uploading));
    assert_eq!((start.artifact_id, start.entry_id.as_deref()), (None, Some("entry-1")));
    assert_eq!((start.bytes_uncompressed, start.bytes_stored), (None, Some(100)));
    assert_eq!((start.upload_bytes_total, start.upload_bytes_confirmed), (Some(200), Some(0)));
    assert_eq!((start.upload_percent, start.eta_seconds), (Some(0.0), None), "no rate yet, no estimate");

    traffic.attempted.store(500, Ordering::Relaxed); // Retries do not move committed progress.
    traffic.acknowledged.store(10, Ordering::Relaxed); // Before this object started.
    progress.begin_object();
    traffic.acknowledged.fetch_add(60, Ordering::Relaxed);
    std::thread::sleep(Duration::from_millis(5));
    let partial = progress.snapshot(at, None);
    assert_eq!((partial.upload_bytes_confirmed, partial.upload_percent), (Some(60), Some(30.0)));
    assert_eq!(partial.attempted_bytes, Some(500));
    assert!(partial.eta_seconds.is_some());
    // Acknowledged parts alone never complete a destination.
    traffic.acknowledged.fetch_add(500, Ordering::Relaxed);
    assert_eq!(progress.snapshot(at, None).upload_bytes_confirmed, Some(99));
    progress.end_object(true);
    let half = progress.snapshot(at, None);
    assert_eq!((half.destinations_confirmed, half.upload_bytes_confirmed), (Some(1), Some(100)));
    progress.begin_object();
    traffic.acknowledged.fetch_add(40, Ordering::Relaxed);
    progress.end_object(false); // Parts of an aborted upload no longer count.
    assert_eq!(progress.snapshot(at, None).upload_bytes_confirmed, Some(100));

    progress.begin_delivery(true, &entry(1, true));
    progress.begin_object();
    progress.end_object(true);
    let replay = progress.snapshot(at, None);
    assert_eq!(replay.phase, Some(Phase::Replaying));
    assert_eq!(replay.artifact_id.as_deref(), Some("run/source"));
    assert_eq!((replay.bytes_uncompressed, replay.bytes_compressed), (Some(1000), Some(100)));
    assert_eq!((replay.upload_percent, replay.eta_seconds), (Some(100.0), None));

    let mut empty = entry(0, false);
    empty.bytes_stored = Some(0);
    progress.begin_delivery(true, &empty);
    assert_eq!(progress.snapshot(at, None).upload_percent, None, "nothing to measure against");
}

/// Let the observer take one sample, then stop it at its next sleep.
async fn sample(
    progress: &Progress,
    clock: &dyn crate::clock::Clock,
    spool: &Spool,
    active: &crate::result::ActiveRun,
    state_dir: &std::path::Path,
) {
    tokio::select! {
        never = progress.observe(Duration::from_secs(1), clock, spool, active, state_dir) => match never {},
        _ = tokio::time::sleep(Duration::from_millis(1500)) => {}
    }
}

#[tokio::test(start_paused = true)]
async fn observer_logs_working_phases_and_refreshes_the_active_record() {
    let dir = tempfile::tempdir().unwrap();
    let spool = Spool::new(dir.path());
    let active = crate::result::ActiveRun {
        schema_version: 1,
        run_id: "run-1".into(),
        started_at: ts("2026-10-15T12:00:00Z"),
        only: vec![],
        progress: None,
    };
    let progress = Progress::new("run-1", Some(Arc::new(Traffic::default())));
    let capture = Capture::default();
    let subscriber = tracing_subscriber::fmt()
        .json()
        .with_writer(capture.clone())
        .with_max_level(tracing::Level::DEBUG)
        .finish();
    let _guard = tracing::subscriber::set_default(subscriber);
    let clock = crate::clock::FixedClock(ts("2026-10-15T12:01:00Z"));
    sample(&progress, &clock, &spool, &active, dir.path()).await;
    assert!(!capture.text().contains("\"progress\""), "idle samples are not logged");
    let record: crate::result::ActiveRun =
        serde_json::from_slice(&std::fs::read(dir.path().join(crate::result::ACTIVE_FILE_NAME)).unwrap())
            .unwrap();
    assert_eq!(record.run_id, "run-1");
    assert_eq!(record.progress.as_ref().unwrap().phase, None);

    let produced = progress.begin_dump("db", "run-1/db");
    produced.bytes_uncompressed.store(42, Ordering::Relaxed);
    sample(&progress, &clock, &spool, &active, dir.path()).await;
    let line = capture.text().lines().find(|line| line.contains("\"progress\"")).unwrap().to_string();
    let event: serde_json::Value = serde_json::from_str(&line).unwrap();
    assert_eq!(event["target"], "noark::progress");
    assert_eq!(event["fields"]["phase"], "dumping");
    assert_eq!(event["fields"]["bytes_uncompressed"], 42);
    assert_eq!(event["fields"]["run_id"], "run-1");
    assert!(event["fields"].get("eta_seconds").is_none(), "unknown values are omitted");
    let record: crate::result::ActiveRun =
        serde_json::from_slice(&std::fs::read(dir.path().join(crate::result::ACTIVE_FILE_NAME)).unwrap())
            .unwrap();
    let snapshot = record.progress.unwrap();
    assert_eq!((snapshot.phase, snapshot.bytes_uncompressed), (Some(Phase::Dumping), Some(42)));
    assert_eq!(snapshot.observed_at, ts("2026-10-15T12:01:00Z"));

    // A record that cannot be written never fails the observed work.
    sample(&progress, &clock, &spool, &active, &dir.path().join("missing")).await;
    assert!(capture.text().contains("progress snapshot not saved"));
}
