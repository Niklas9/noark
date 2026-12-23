use super::*;
use crate::bucket::{Identity, ObjectInfo, ReadError};
use crate::clock::FixedClock;
use crate::testutil::*;

struct World {
    dir: tempfile::TempDir,
    config: Config,
    bucket: MemoryBucket,
    ledger: Ledger,
}

fn world(extra: &str) -> World {
    let dir = tempfile::tempdir().unwrap();
    let config = config(dir.path(), extra);
    let ledger = Ledger::open(&config.companion.ledger).unwrap();
    World { dir, config, bucket: MemoryBucket::default(), ledger }
}

fn options() -> Options {
    Options {
        decode: true,
        max_bytes: u64::MAX,
        max_duration: std::time::Duration::from_secs(60),
        ..Default::default()
    }
}

impl World {
    fn publish(&self, produced: &Produced, tiers: &[&str]) {
        self.bucket.put_artifact(produced, "app1", tiers);
        let report =
            report_v2("app1", &produced.run_id, &produced.captured_at.to_string(), &[produced], tiers);
        self.bucket.put_json(&format!("runs/app1/{}.json", produced.run_id), &report);
    }

    async fn scan(&mut self) {
        crate::scan::scan(
            &self.config,
            &self.bucket,
            &mut self.ledger,
            &FixedClock(ts("2026-10-15T12:00:00Z")),
        )
        .await
        .unwrap();
    }

    async fn verify_with(&self, identities: Identities, options: &Options) -> Summary {
        let clock = FixedClock(ts("2026-10-15T12:30:00Z"));
        verify(&self.config, &self.bucket, &self.ledger, &clock, Arc::new(identities), options).await.unwrap()
    }
}

fn outcome(summary: &Summary) -> Vec<(Option<Level>, bool, Option<&str>)> {
    summary.attempts.iter().map(|a| (a.level, a.failed, a.reason.as_deref())).collect()
}

#[tokio::test]
async fn copies_are_verified_and_decoded_independently_and_plain_ones_are_refused() {
    let mut w = world("");
    let identity = age::pq::Identity::generate();
    let plain =
        Produced::plain(&run_id("2026-10-14T031502Z"), "app-db", b"plain dump", "2026-10-14T03:15:03Z");
    let sealed = Produced::encrypted(
        &run_id("2026-10-15T031502Z"),
        "app-db",
        b"secret dump",
        "2026-10-15T03:15:03Z",
        &identity.to_public(),
    );
    w.publish(&plain, &["daily"]);
    w.publish(&sealed, &["daily", "weekly"]);
    w.scan().await;
    let ids = Identities::load(&[identity_file(w.dir.path(), &identity)]).unwrap();
    let summary = w.verify_with(ids, &options()).await;
    assert_eq!(summary.deferred, 0);
    // The plain copy's stored bytes are intact, but it is not post-quantum age: a failure.
    assert_eq!(
        outcome(&summary),
        vec![
            (Some(Level::Decoded), false, None),
            (Some(Level::Decoded), false, None),
            (Some(Level::StoredBytesVerified), true, Some("not_post_quantum")),
        ]
    );
    assert!(summary.attempts[0].key.contains("2026-10-15"), "newest capture first");
    let entries = w.ledger.entries("app1", "app-db").unwrap();
    for destination in &entries[0].destinations {
        let (level, _) = destination.best().unwrap();
        assert_eq!(level, Level::Decoded, "{}", destination.key);
        assert!(destination.identity.version.is_some(), "the GET's version ID is remembered");
    }
    // Next time the oldest attempt goes first.
    let again = w.verify_with(Identities::none(), &Options { decode: false, ..options() }).await;
    assert_eq!(outcome(&again), vec![(Some(Level::StoredBytesVerified), false, None); 3]);
}

#[tokio::test]
async fn missing_or_wrong_identities_and_damaged_bytes_are_reported_precisely() {
    let mut w = world("");
    let identity = age::pq::Identity::generate();
    let sealed = Produced::encrypted(
        &run_id("2026-10-15T031502Z"),
        "app-db",
        b"secret",
        "2026-10-15T03:15:03Z",
        &identity.to_public(),
    );
    w.publish(&sealed, &["daily"]);
    w.scan().await;
    let unavailable = w.verify_with(Identities::none(), &options()).await;
    assert_eq!(
        outcome(&unavailable),
        vec![(Some(Level::StoredBytesVerified), false, Some("decode_unavailable"))]
    );
    let other = Identities::load(&[identity_file(w.dir.path(), &age::pq::Identity::generate())]).unwrap();
    let wrong = w.verify_with(other, &options()).await;
    assert_eq!(outcome(&wrong), vec![(Some(Level::StoredBytesVerified), true, Some("no_matching_identity"))]);

    let mut w = world("");
    let plain = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"dump bytes", "2026-10-15T03:15:03Z");
    w.publish(&plain, &["daily", "weekly", "monthly"]);
    w.scan().await;
    // Same length, different bytes; then shorter bytes; then the right bytes with a wrong claim.
    let mut flipped = plain.stored.clone();
    flipped[4] ^= 1;
    w.bucket.put(&plain.key("daily", "app1"), &flipped, &[]);
    w.bucket.put(&plain.key("weekly", "app1"), &plain.stored[..5], &[]);
    w.scan().await;
    let damaged = w
        .verify_with(Identities::none(), &Options { key: Some(plain.key("daily", "app1")), ..options() })
        .await;
    assert_eq!(outcome(&damaged), vec![(None, true, Some("hash_mismatch"))]);
    let short = w
        .verify_with(Identities::none(), &Options { key: Some(plain.key("weekly", "app1")), ..options() })
        .await;
    assert_eq!(outcome(&short), vec![(None, true, Some("size_mismatch"))]);
    let monthly = Options { key: Some(plain.key("monthly", "app1")), ..options() };
    assert_eq!(
        outcome(&w.verify_with(identities(), &monthly).await),
        vec![(Some(Level::Decoded), false, None)]
    );
    let kinds: Vec<_> = w.ledger.anomalies("app1").unwrap().into_iter().map(|a| a.kind).collect();
    assert!(kinds.contains(&"object_replaced".to_string()));
}

#[tokio::test]
async fn descriptors_that_disagree_with_decoded_bytes_fail_and_missing_digests_stay_observed() {
    let mut w = world("");
    let plain = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"dump", "2026-10-15T03:15:03Z");
    w.bucket.put_artifact(&plain, "app1", &["daily"]);
    let mut report = report_v2("app1", &plain.run_id, "2026-10-15T03:15:02Z", &[&plain], &["daily"]);
    report["sources"][0]["artifact"]["bytes_uncompressed"] = serde_json::json!(999);
    w.bucket.put_json(&format!("runs/app1/{}.json", plain.run_id), &report);
    let sealed = Produced::new(&run_id("2026-10-14T031502Z"), "app-db", b"x", "2026-10-14T03:15:03Z");
    w.bucket.put_artifact(&sealed, "app1", &["daily"]);
    let mut lying = report_v2("app1", &sealed.run_id, "2026-10-14T03:15:02Z", &[&sealed], &["daily"]);
    lying["sources"][0]["artifact"]["encrypted"] = serde_json::json!(false);
    w.bucket.put_json(&format!("runs/app1/{}.json", sealed.run_id), &lying);
    let bare = Produced::new(&run_id("2026-10-13T031502Z"), "app-db", b"bare", "2026-10-13T03:15:03Z");
    w.bucket.put(&bare.key("daily", "app1"), &bare.stored, &[]);
    w.scan().await;
    let summary = w.verify_with(identities(), &options()).await;
    assert_eq!(
        outcome(&summary),
        vec![
            (Some(Level::StoredBytesVerified), true, Some("decoded_size_mismatch")),
            (Some(Level::StoredBytesVerified), true, Some("encryption_mismatch")),
            (Some(Level::Observed), false, Some("no_expected_digest")),
        ]
    );
}

#[tokio::test]
async fn budgets_defer_work_and_changed_objects_are_unavailable_not_failed() {
    let mut w = world("");
    let first = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", &[7; 5000], "2026-10-15T03:15:03Z");
    let second = Produced::new(&run_id("2026-10-14T031502Z"), "app-db", &[8; 5000], "2026-10-14T03:15:03Z");
    w.publish(&first, &["daily"]);
    w.publish(&second, &["daily"]);
    w.scan().await;
    let size = first.stored.len() as u64;
    let one = w.verify_with(Identities::none(), &Options { max_bytes: size, ..options() }).await;
    assert_eq!((one.attempts.len(), one.deferred), (1, 1));
    let none = w
        .verify_with(Identities::none(), &Options { max_duration: std::time::Duration::ZERO, ..options() })
        .await;
    assert_eq!((none.attempts.len(), none.deferred), (0, 2));
    let filtered = Options { host: Some("app9".into()), ..options() };
    assert_eq!(w.verify_with(Identities::none(), &filtered).await, Summary::default());
    let filtered = Options { source: Some("other".into()), ..options() };
    assert_eq!(w.verify_with(Identities::none(), &filtered).await, Summary::default());
    // The untried copy goes first, then the one verified earliest.
    w.bucket.put(&second.key("daily", "app1"), b"overwritten after the scan", &[]);
    let changed = w.verify_with(Identities::none(), &options()).await;
    assert_eq!(changed.attempts[0].key, second.key("daily", "app1"));
    assert_eq!(outcome(&changed)[0], (None, false, Some("object_changed")));
    w.bucket.fail("daily/", "get", ReadError::Forbidden);
    let denied = w.verify_with(Identities::none(), &options()).await;
    assert!(denied.attempts.iter().all(|a| a.reason.as_deref() == Some("access_denied") && !a.failed));
}

#[tokio::test]
async fn slow_reads_stop_at_the_deadline_and_local_failures_are_errors() {
    struct Slow(MemoryBucket);
    #[async_trait::async_trait]
    impl Bucket for Slow {
        async fn list(&self, prefix: &str) -> Result<Vec<ObjectInfo>, ReadError> {
            self.0.list(prefix).await
        }
        async fn head(&self, key: &str) -> Result<ObjectInfo, ReadError> {
            self.0.head(key).await
        }
        async fn get(
            &self,
            key: &str,
            identity: &Identity,
        ) -> Result<(ObjectInfo, crate::bucket::ByteStream), ReadError> {
            tokio::time::sleep(std::time::Duration::from_secs(5)).await;
            self.0.get(key, identity).await
        }
    }
    let mut w = world("");
    let plain = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"dump", "2026-10-15T03:15:03Z");
    w.publish(&plain, &["daily"]);
    w.scan().await;
    let slow = Slow(MemoryBucket::default());
    slow.0.put_artifact(&plain, "app1", &["daily"]);
    assert!(slow.list("daily/").await.is_ok() && slow.head(&plain.key("daily", "app1")).await.is_ok());
    let quick = Options { max_duration: std::time::Duration::from_millis(50), ..options() };
    let clock = FixedClock(ts("2026-10-15T12:30:00Z"));
    let summary =
        verify(&w.config, &slow, &w.ledger, &clock, Arc::new(Identities::none()), &quick).await.unwrap();
    assert_eq!(outcome(&summary), vec![(None, false, Some("budget_exhausted"))]);

    std::fs::write(w.dir.path().join("blocker"), b"").unwrap();
    let mut blocked = w.config.clone();
    blocked.companion.scratch_dir = w.dir.path().join("blocker/scratch");
    let result =
        verify(&blocked, &w.bucket, &w.ledger, &clock, Arc::new(Identities::none()), &options()).await;
    assert!(matches!(result, Err(VerifyError::Scratch)));
    rusqlite::Connection::open(&w.config.companion.ledger)
        .unwrap()
        .execute_batch("DROP TABLE evidence")
        .unwrap();
    let result =
        verify(&w.config, &w.bucket, &w.ledger, &clock, Arc::new(Identities::none()), &options()).await;
    assert!(matches!(result, Err(VerifyError::Ledger(_))));
    assert!(!VerifyError::Scratch.to_string().is_empty());
}

#[tokio::test]
async fn untried_copies_outrank_attempted_ones_whatever_their_age() {
    let mut w = world("");
    let newest = Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"n", "2026-10-15T03:15:03Z");
    let older = Produced::new(&run_id("2026-10-10T031502Z"), "app-db", b"o", "2026-10-10T03:15:03Z");
    w.publish(&newest, &["daily"]);
    w.publish(&older, &["daily"]);
    w.scan().await;
    let first = Options { key: Some(newest.key("daily", "app1")), ..options() };
    assert_eq!(w.verify_with(Identities::none(), &first).await.attempts.len(), 1);
    let order: Vec<String> =
        w.verify_with(Identities::none(), &options()).await.attempts.into_iter().map(|a| a.key).collect();
    assert_eq!(order, vec![older.key("daily", "app1"), newest.key("daily", "app1")]);
}
