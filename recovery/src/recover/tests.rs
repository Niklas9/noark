use super::*;
use crate::bucket::ReadError;
use crate::clock::FixedClock;
use crate::testutil::*;
use std::os::unix::fs::PermissionsExt;

struct World {
    dir: tempfile::TempDir,
    config: Config,
    bucket: MemoryBucket,
    ledger: Ledger,
    bin: std::path::PathBuf,
}

const NOW: &str = "2026-10-15T12:00:00Z";

fn world(extra: &str) -> World {
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_postgres(dir.path());
    let extra = format!(
        "restore_profile = \"pg\"\nassertions = \"app\"\n{extra}\n[[restore_profile]]\nname = \"pg\"\nbindir = \"{}\"\n\
         [[assertion_set]]\nname = \"app\"\n[[assertion_set.check]]\nname = \"rows\"\nsql = \"SELECT count(*) FROM t\"\nexpect = \"3\"",
        bin.display()
    );
    let config = config(dir.path(), &extra);
    let ledger = Ledger::open(&config.companion.ledger).unwrap();
    World { dir, config, bucket: MemoryBucket::default(), ledger, bin }
}

impl World {
    async fn publish(&mut self, produced: &Produced, tiers: &[&str]) {
        for tier in tiers {
            self.bucket.put(&produced.key(tier, "app1"), &produced.stored, &produced.metadata("app1"));
        }
        let mut report =
            report_v2("app1", &produced.run_id, &produced.captured_at.to_string(), &[produced], tiers);
        report["sources"][0]["name"] = serde_json::json!(produced.source);
        self.bucket.put_json(&format!("runs/app1/{}.json", produced.run_id), &report);
        crate::scan::scan(&self.config, &self.bucket, &mut self.ledger, &FixedClock(ts(NOW))).await.unwrap();
    }

    fn plan(&self, request: &Request) -> Result<Plan, RecoverError> {
        plan(&self.config, &self.ledger, ts(NOW), request)
    }

    fn save(&self, plan: &Plan) -> std::path::PathBuf {
        let path = self.dir.path().join("plan.json");
        std::fs::write(&path, serde_json::to_vec_pretty(plan).unwrap()).unwrap();
        path
    }

    async fn prepare(
        &self,
        identities: Identities,
        plan: &Path,
        target: &Path,
        keep: bool,
    ) -> Result<Prepared, RecoverError> {
        let clock = FixedClock(ts(NOW));
        let budget = std::time::Duration::from_secs(60);
        prepare(
            &self.config,
            &self.bucket,
            &self.ledger,
            &clock,
            Arc::new(identities),
            plan,
            target,
            keep,
            budget,
        )
        .await
    }

    async fn verify_all(&self) {
        let options = crate::verify::Options {
            decode: true,
            max_bytes: u64::MAX,
            max_duration: std::time::Duration::from_secs(60),
            ..Default::default()
        };
        crate::verify::verify(
            &self.config,
            &self.bucket,
            &self.ledger,
            &FixedClock(ts(NOW)),
            Arc::new(identities()),
            &options,
        )
        .await
        .unwrap();
    }
}

fn request(min: Level) -> Request<'static> {
    Request { host: "app1", source: "app-db", at_or_before: None, tier: None, min_evidence: min }
}

fn produced(stamp: &str, captured: &str, raw: &[u8]) -> Produced {
    Produced::new(&run_id(stamp), "app-db", raw, captured)
}

#[tokio::test]
async fn plans_pick_the_newest_point_or_say_why_not() {
    let mut w = world("");
    let older = produced("2026-10-14T031502Z", "2026-10-14T03:15:03Z", b"PGDMP older");
    w.publish(&older, &["daily", "weekly"]).await;
    w.verify_all().await;
    w.verify_all().await; // Two attempts: the plan lists evidence in order.
    let newest = produced("2026-10-15T031502Z", "2026-10-15T03:15:03Z", b"PGDMP newest");
    w.publish(&newest, &["daily", "weekly"]).await;

    let plan = w.plan(&request(Level::Observed)).unwrap();
    assert_eq!((plan.artifact.artifact_id.clone(), plan.newest), (format!("{}/app-db", newest.run_id), true));
    assert_eq!(plan.object.key, newest.key("daily", "app1"), "daily copy unless another tier is preferred");
    assert_eq!(plan.storage.bucket, "backups");
    assert!(plan.skipped.is_empty() && plan.evidence.is_empty());
    assert_eq!(plan.disk, Disk { stored_bytes: newest.stored.len() as u64, decoded_bytes: Some(12) });
    assert!(plan.catalogue_completed_at.is_some());
    let text = serde_json::to_string(&plan).unwrap();
    assert!(!text.contains("secret") && !text.contains("credentials"));

    let weekly = w.plan(&Request { tier: Some(Tier::Weekly), ..request(Level::Observed) }).unwrap();
    assert_eq!(weekly.object.key, newest.key("weekly", "app1"));

    // Requiring decoded evidence falls back to the older, verified capture and says so.
    let verified = w.plan(&request(Level::Decoded)).unwrap();
    assert_eq!(verified.artifact.captured_at, older.captured_at);
    assert!(!verified.newest);
    assert_eq!(verified.skipped.len(), 1);
    assert_eq!(verified.skipped[0].best_evidence, Level::Observed);
    assert!(verified.evidence.iter().any(|e| e.level == Level::Decoded));
    assert!(
        verified.evidence.windows(2).all(|pair| (pair[0].level, pair[0].at) <= (pair[1].level, pair[1].at))
    );
    assert!(verified.object.version_id.is_some(), "verification learned the version");
    let explained = explain(&verified).join("\n");
    assert!(
        explained.contains("NOT the newest backup") && explained.contains("24 hours newer"),
        "{explained}"
    );
    assert!(explained.contains("skipped newer") && explained.contains("not transaction-level"));
    assert!(explain(&plan).join("\n").contains("strongest evidence for these bytes: observed"));

    let bounded = w
        .plan(&Request { at_or_before: Some(ts("2026-10-14T12:00:00Z")), ..request(Level::Observed) })
        .unwrap();
    assert_eq!(
        (bounded.artifact.captured_at, bounded.newest, bounded.skipped.len()),
        (older.captured_at, false, 0)
    );
    let before_all = Request { at_or_before: Some(ts("2026-10-01T00:00:00Z")), ..request(Level::Observed) };
    assert!(matches!(w.plan(&before_all), Err(RecoverError::NoCandidate)));
    assert!(matches!(w.plan(&request(Level::AssertionsPassed)), Err(RecoverError::NoCandidate)));
    let unknown = Request { source: "other", ..request(Level::Observed) };
    assert!(matches!(w.plan(&unknown), Err(RecoverError::Invalid(_))));
    let empty = world("");
    assert!(matches!(empty.plan(&request(Level::Observed)), Err(RecoverError::NoCandidate)));
}

#[tokio::test]
async fn prepare_publishes_a_private_verified_bundle_atomically() {
    let mut w = world("");
    let raw = b"PGDMP the whole database";
    let newest = produced("2026-10-15T031502Z", "2026-10-15T03:15:03Z", raw);
    w.publish(&newest, &["daily"]).await;
    let plan_path = w.save(&w.plan(&request(Level::Observed)).unwrap());
    let target = w.dir.path().join("restore-2026-10-15");
    let prepared = w.prepare(identities(), &plan_path, &target, false).await.unwrap();
    assert_eq!((prepared.decoded_bytes, prepared.newest), (raw.len() as u64, true));
    assert_eq!(prepared.payload, target.join("decoded.pgdump"));
    assert_eq!(std::fs::read(&prepared.payload).unwrap(), raw);
    assert_eq!(std::fs::read(target.join(format!("archive.{}", newest.extension()))).unwrap(), newest.stored);
    assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o700);
    for name in ["decoded.pgdump", "RESTORE.md", "provenance.json", "toc.txt"] {
        assert_eq!(
            std::fs::metadata(target.join(name)).unwrap().permissions().mode() & 0o777,
            0o600,
            "{name}"
        );
    }
    let restore = std::fs::read_to_string(target.join("RESTORE.md")).unwrap();
    assert!(restore.contains(&format!("pg_restore --exit-on-error --no-owner --no-privileges --dbname \"${{NEW_DATABASE:?set NEW_DATABASE to the name of a new, empty database}}\" {}", prepared.payload.display())));
    assert!(restore.contains("`pgcrypto`") && restore.contains("# rows: expect 3"));
    let provenance: serde_json::Value =
        serde_json::from_slice(&std::fs::read(target.join("provenance.json")).unwrap()).unwrap();
    assert_eq!(provenance["verification"]["level"], "decoded");
    assert_eq!(provenance["plan"]["object"]["key"], newest.key("daily", "app1"));
    // Only the archive's table of contents was read; no database was touched.
    let calls = std::fs::read_to_string(w.bin.join("calls.log")).unwrap();
    assert!(calls.lines().all(|l| l.starts_with("pg_restore --list ")), "{calls}");
    let leftovers: Vec<_> = std::fs::read_dir(w.dir.path())
        .unwrap()
        .flatten()
        .filter(|e| e.file_name().to_string_lossy().contains("partial"))
        .collect();
    assert!(leftovers.is_empty());
    assert_eq!(
        w.ledger.evidence(&newest.key("daily", "app1")).unwrap().last().unwrap().activity,
        Activity::Prepare
    );
    assert!(
        matches!(w.prepare(identities(), &plan_path, &target, false).await, Err(RecoverError::Invalid(_))),
        "never reuses a target"
    );
}

#[tokio::test]
async fn encrypted_bundles_need_identities_on_the_recovery_machine() {
    let mut w = world("");
    let identity = age::pq::Identity::generate();
    let sealed = Produced::encrypted(
        &run_id("2026-10-15T031502Z"),
        "app-db",
        b"PGDMP sealed",
        "2026-10-15T03:15:03Z",
        &identity.to_public(),
    );
    w.publish(&sealed, &["daily"]).await;
    let plan_path = w.save(&w.plan(&request(Level::Observed)).unwrap());
    let gets = w.bucket.gets.lock().unwrap().len();
    let target = w.dir.path().join("sealed");
    assert!(matches!(
        w.prepare(Identities::none(), &plan_path, &target, false).await,
        Err(RecoverError::Invalid(_))
    ));
    assert_eq!(w.bucket.gets.lock().unwrap().len(), gets, "refused before downloading");
    let ids = Identities::load(&[identity_file(w.dir.path(), &identity)]).unwrap();
    let prepared = w.prepare(ids, &plan_path, &target, false).await.unwrap();
    assert_eq!(std::fs::read(prepared.payload).unwrap(), b"PGDMP sealed");
    assert!(std::fs::read_to_string(target.join("RESTORE.md")).unwrap().contains("before age decryption"));
}

#[tokio::test]
async fn unencrypted_backups_are_refused_before_downloading() {
    let mut w = world("");
    let plain =
        Produced::plain(&run_id("2026-10-15T031502Z"), "app-db", b"PGDMP plain", "2026-10-15T03:15:03Z");
    w.publish(&plain, &["daily"]).await;
    let plan_path = w.save(&w.plan(&request(Level::Observed)).unwrap());
    let gets = w.bucket.gets.lock().unwrap().len();
    let target = w.dir.path().join("plain");
    let refused = w.prepare(identities(), &plan_path, &target, false).await;
    assert!(matches!(refused, Err(RecoverError::Invalid(message)) if message.contains("not encrypted")));
    assert_eq!(w.bucket.gets.lock().unwrap().len(), gets, "refused before downloading");
    assert!(!target.exists());
}

#[tokio::test]
async fn edited_or_foreign_plans_are_refused() {
    let mut w = world("");
    let newest = produced("2026-10-15T031502Z", "2026-10-15T03:15:03Z", b"PGDMP x");
    w.publish(&newest, &["daily"]).await;
    let good = w.plan(&request(Level::Observed)).unwrap();
    let target = w.dir.path().join("out");
    let mut cases: Vec<Plan> = Vec::new();
    let mut other_bucket = good.clone();
    other_bucket.storage.bucket = "attacker".into();
    cases.push(other_bucket);
    let mut outside = good.clone();
    outside.object.key = newest.key("daily", "app2");
    cases.push(outside);
    let mut wrong_tier = good.clone();
    wrong_tier.object.tier = Tier::Monthly;
    cases.push(wrong_tier);
    let mut rewritten = good.clone();
    rewritten.artifact.sha256 = Some("f".repeat(64));
    cases.push(rewritten);
    let mut sizeless = good.clone();
    sizeless.object.size = 0;
    cases.push(sizeless);
    let mut future = good.clone();
    future.schema_version = 2;
    cases.push(future);
    let mut stranger = good.clone();
    stranger.selection.source = "other".into();
    cases.push(stranger);
    let mut retimed = good.clone();
    retimed.artifact.captured_at = ts("2026-10-15T09:00:00Z");
    cases.push(retimed);
    let mut resized = good.clone();
    resized.object.size += 1;
    cases.push(resized);
    let mut retagged = good.clone();
    retagged.object.etag = Some("\"other\"".into());
    cases.push(retagged);
    let mut unpinned = good.clone();
    unpinned.object.etag = None;
    unpinned.object.version_id = None;
    cases.push(unpinned);
    let mut other_copy = good.clone();
    other_copy.object.key = newest.key("weekly", "app1");
    other_copy.object.tier = Tier::Weekly;
    cases.push(other_copy);
    for plan in cases {
        let path = w.save(&plan);
        let result = w.prepare(identities(), &path, &target, false).await;
        assert!(matches!(result, Err(RecoverError::Invalid(_))), "{plan:?}");
        assert!(!target.exists());
    }
    let path = w.dir.path().join("plan.json");
    for text in ["not json", "{\"schema_version\": 1}"] {
        std::fs::write(&path, text).unwrap();
        assert!(matches!(
            w.prepare(identities(), &path, &target, false).await,
            Err(RecoverError::Invalid(_))
        ));
    }
    let mut extra: serde_json::Value = serde_json::to_value(&good).unwrap();
    extra["command"] = serde_json::json!("rm -rf /");
    std::fs::write(&path, serde_json::to_vec(&extra).unwrap()).unwrap();
    assert!(matches!(w.prepare(identities(), &path, &target, false).await, Err(RecoverError::Invalid(_))));
    std::fs::write(&path, vec![b' '; MAX_PLAN_BYTES as usize + 1]).unwrap();
    assert!(matches!(w.prepare(identities(), &path, &target, false).await, Err(RecoverError::Invalid(_))));
    let missing = w.dir.path().join("missing.json");
    assert!(matches!(w.prepare(identities(), &missing, &target, false).await, Err(RecoverError::Invalid(_))));
    let good_path = w.save(&good);
    let orphan = w.dir.path().join("no/such/parent/out");
    assert!(matches!(
        w.prepare(identities(), &good_path, &orphan, false).await,
        Err(RecoverError::Invalid(_))
    ));
}

#[tokio::test]
async fn changed_missing_or_damaged_objects_publish_nothing() {
    let mut w = world("");
    let newest = produced("2026-10-15T031502Z", "2026-10-15T03:15:03Z", b"PGDMP x");
    w.publish(&newest, &["daily"]).await;
    let mut plan = w.plan(&request(Level::Observed)).unwrap();
    let key = newest.key("daily", "app1");
    let target = w.dir.path().join("out");
    let partials = |w: &World| {
        std::fs::read_dir(w.dir.path())
            .unwrap()
            .flatten()
            .filter(|e| e.file_name().to_string_lossy().contains("partial"))
            .count()
    };
    // Unversioned plans pin the entity tag: a replaced object stops preparation.
    plan.object.version_id = None;
    let path = w.save(&plan);
    w.bucket.put(&key, b"replaced bytes", &[]);
    let error = w.prepare(identities(), &path, &target, false).await.unwrap_err().to_string();
    assert!(error.contains("object_changed: the object changed since it was planned"), "{error}");
    // A version-pinned plan still gets exactly the planned bytes.
    let pinned = w.plan(&request(Level::Observed)).unwrap();
    assert!(pinned.object.version_id.is_none(), "listing alone knows no version");
    let mut versioned = plan.clone();
    versioned.object.version_id = Some("v0".into());
    let path = w.save(&versioned);
    assert!(w.prepare(identities(), &path, &target, false).await.is_ok());
    std::fs::remove_dir_all(&target).unwrap();
    w.bucket.remove(&key);
    let error = w.prepare(identities(), &path, &target, false).await.unwrap_err().to_string();
    assert!(error.contains("object_missing: the object no longer exists"));
    for (reason, failure) in [
        ("access_denied", ReadError::Forbidden),
        ("object_archived", ReadError::Archived),
        ("storage_unavailable", ReadError::Unavailable),
    ] {
        w.bucket.put(&key, &newest.stored, &[]);
        w.bucket.fail(&key, "get", failure);
        let error = w.prepare(identities(), &path, &target, false).await.unwrap_err().to_string();
        assert!(error.contains(reason), "{error}");
        w.bucket.clear_failures();
    }
    assert!(!target.exists() && partials(&w) == 0);
}

#[tokio::test]
async fn failed_decoding_can_keep_only_the_verified_download_for_diagnosis() {
    let mut w = world("");
    let identity = age::pq::Identity::generate();
    let sealed = Produced::encrypted(
        &run_id("2026-10-15T031502Z"),
        "app-db",
        b"PGDMP sealed",
        "2026-10-15T03:15:03Z",
        &identity.to_public(),
    );
    w.publish(&sealed, &["daily"]).await;
    let path = w.save(&w.plan(&request(Level::Observed)).unwrap());
    let wrong = || Identities::load(&[identity_file(w.dir.path(), &age::pq::Identity::generate())]).unwrap();
    let target = w.dir.path().join("out");
    let error = w.prepare(wrong(), &path, &target, false).await.unwrap_err().to_string();
    assert!(error.contains("no_matching_identity") && !target.exists());
    let error = w.prepare(wrong(), &path, &target, true).await.unwrap_err().to_string();
    let kept = w.dir.path().join("out.download");
    assert!(error.contains(&kept.display().to_string()), "{error}");
    let files: Vec<String> = std::fs::read_dir(&kept)
        .unwrap()
        .flatten()
        .map(|e| e.file_name().to_string_lossy().into_owned())
        .collect();
    assert_eq!(files, vec![format!("archive.{}", sealed.extension())], "no decoded output is kept");
    assert!(!target.exists());
}

#[tokio::test]
async fn other_formats_get_payloads_and_honest_instructions() {
    let mut w = world("[[host.source]]\nname = \"cache\"\ntype = \"sqlite\"");
    let mut cache =
        Produced::new(&run_id("2026-10-15T031502Z"), "cache", b"SQLite format 3", "2026-10-15T03:15:03Z");
    cache.format = "sqlite";
    w.publish(&cache, &["daily"]).await;
    let plan = w.plan(&Request { source: "cache", ..request(Level::Observed) }).unwrap();
    let target = w.dir.path().join("cache-restore");
    let prepared = w.prepare(identities(), &w.save(&plan), &target, false).await.unwrap();
    assert_eq!(prepared.payload, target.join("decoded.sqlite"));
    let restore = std::fs::read_to_string(target.join("RESTORE.md")).unwrap();
    assert!(restore.contains("Guided restore covers PostgreSQL only") && !target.join("toc.txt").exists());
    assert_eq!(payload_name("tar.zst"), "decoded.tar");
    assert_eq!(payload_name("pgdump.zst.age"), "decoded.pgdump");
    assert_eq!(payload_name("zst"), "decoded.payload");
    assert_eq!(payload_name("weird"), "decoded.payload");
}

/// An archive of `files` made by the system `tar`, with paths relative to `/` as the writer stores them.
fn tar_archive(root: &Path, files: &[(&str, &[u8])]) -> Vec<u8> {
    for (path, bytes) in files {
        std::fs::create_dir_all(root.join(path).parent().unwrap()).unwrap();
        std::fs::write(root.join(path), bytes).unwrap();
    }
    let paths = files.iter().map(|(path, _)| *path);
    let tar =
        std::process::Command::new("tar").args(["-cf", "-", "-C"]).arg(root).args(paths).output().unwrap();
    assert!(tar.status.success());
    tar.stdout
}

fn tar_listing(archive: &Path) -> Vec<String> {
    let tar = std::process::Command::new("tar").arg("-tf").arg(archive).output().unwrap();
    assert!(tar.status.success());
    String::from_utf8(tar.stdout).unwrap().lines().map(String::from).collect()
}

/// Every source type the writer produces besides PostgreSQL, plain or age-encrypted, goes through
/// scan, check, verify, plan and prepare; drills and guided restore steps stay PostgreSQL-only.
#[tokio::test]
async fn every_writer_source_type_is_verified_and_prepared_byte_for_byte() {
    let kinds = [("cache", "sqlite"), ("analytics", "duckdb"), ("warehouse", "duckdb"), ("uploads", "files")];
    let inventory: String = kinds
        .iter()
        .map(|(name, kind)| {
            format!("[[host.source]]\nname = \"{name}\"\ntype = \"{kind}\"\nmax_verification_age = \"7d\"\n")
        })
        .collect();
    let mut w = world(&inventory);
    let manifest_sources: Vec<_> = std::iter::once(("app-db", "postgres")).chain(kinds).collect();
    w.bucket.put_json("manifest/app1/manifest.json", &manifest("app1", &manifest_sources));

    // A real SQLite database, as the writer's online backup leaves it.
    let db = w.dir.path().join("cache.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch(
        "CREATE TABLE t (id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t (v) VALUES ('a'), ('b'), ('c');",
    )
    .unwrap();
    drop(conn);
    let sqlite = std::fs::read(&db).unwrap();
    // No DuckDB tool exists here: the copy-mode payload is opaque bytes the companion never interprets.
    let duckdb = b"DUCK stand-in for a COPY FROM DATABASE file".to_vec();
    let filecopy = tar_archive(
        &w.dir.path().join("filecopy"),
        &[("srv/app/analytics.duckdb", b"DUCK main"), ("srv/app/analytics.duckdb.wal", b"wal")],
    );
    let uploads = tar_archive(
        &w.dir.path().join("files"),
        &[("srv/app/uploads/a.txt", b"a"), ("srv/app/uploads/b.bin", b"b")],
    );
    let identity = age::pq::Identity::generate();
    let ids = || Arc::new(Identities::load(&[identity_file(w.dir.path(), &identity)]).unwrap());
    // (source, format, raw payload, writer tool); every archive is post-quantum age.
    let cases = [
        ("cache", "sqlite", sqlite, Some("sqlite 3.46.1")),
        ("analytics", "duckdb", duckdb, Some("v1.1.3 19864453f7")),
        ("warehouse", "duckdb.tar", filecopy, None),
        ("uploads", "tar", uploads, None),
    ];
    let id = run_id("2026-10-15T031502Z");
    let produced: Vec<Produced> = cases
        .iter()
        .map(|&(source, format, ref raw, _)| {
            let captured = "2026-10-15T03:15:03Z";
            let mut p = Produced::encrypted(&id, source, raw, captured, &identity.to_public());
            p.format = format;
            p
        })
        .collect();
    let tiers = ["daily", "weekly", "monthly"];
    let mut report =
        report_v2("app1", &id, "2026-10-15T03:15:02Z", &produced.iter().collect::<Vec<_>>(), &tiers);
    for (i, (&(source, _, _, tool), p)) in cases.iter().zip(&produced).enumerate() {
        let kind = kinds.iter().find(|(name, _)| *name == source).unwrap().1;
        report["sources"][i]["type"] = serde_json::json!(kind);
        report["sources"][i]["artifact"]["source_type"] = serde_json::json!(kind);
        report["sources"][i]["artifact"]["tool"] = serde_json::json!(tool);
        let mut metadata = p.metadata("app1");
        metadata.retain(|(name, _)| name != "noark-source-type");
        metadata.push(("noark-source-type".into(), kind.into()));
        for tier in tiers {
            w.bucket.put(&p.key(tier, "app1"), &p.stored, &metadata);
        }
    }
    w.bucket.put_json(&format!("runs/app1/{id}.json"), &report);
    crate::scan::scan(&w.config, &w.bucket, &mut w.ledger, &FixedClock(ts(NOW))).await.unwrap();
    assert!(w.ledger.anomalies("app1").unwrap().is_empty(), "{:?}", w.ledger.anomalies("app1"));

    let options = crate::verify::Options {
        decode: true,
        max_bytes: u64::MAX,
        max_duration: std::time::Duration::from_secs(60),
        ..Default::default()
    };
    let clock = FixedClock(ts(NOW));
    let verified =
        crate::verify::verify(&w.config, &w.bucket, &w.ledger, &clock, ids(), &options).await.unwrap();
    assert_eq!(verified.attempts.len(), cases.len() * tiers.len(), "every tier copy of every source");
    assert!(verified.attempts.iter().all(|a| !a.failed && a.level == Some(Level::Decoded)));

    for &(source, format, ref raw, _) in &cases {
        let health = crate::health::check(&w.config, &mut w.ledger, ts(NOW), None, Some(source)).unwrap();
        let dimensions = &health.sources[0].dimensions;
        assert!(health.satisfied, "{source}: {dimensions:#?}");
        assert!(
            dimensions.iter().any(|d| d.name == "verification")
                && dimensions.iter().all(|d| d.name != "restore")
        );

        let plan = w.plan(&Request { source, ..request(Level::Decoded) }).unwrap();
        let target = w.dir.path().join(format!("{source}-restore"));
        let identities = Identities::load(&[identity_file(w.dir.path(), &identity)]).unwrap();
        let prepared = w.prepare(identities, &w.save(&plan), &target, false).await.unwrap();
        assert_eq!(prepared.payload, target.join(format!("decoded.{format}")));
        assert_eq!(&std::fs::read(&prepared.payload).unwrap(), raw, "{source}: the writer's exact bytes");
        let restore = std::fs::read_to_string(target.join("RESTORE.md")).unwrap();
        assert!(restore.contains("Guided restore covers PostgreSQL only"), "{source}");
        let drill =
            crate::drill::drill(&w.config, &w.bucket, &w.ledger, &clock, ids(), "app1", source, None).await;
        assert!(matches!(drill, Err(crate::drill::DrillError::NotConfigured(_))), "{source}");
    }
    // The prepared payloads are usable with the tools for their type.
    let cache = rusqlite::Connection::open_with_flags(
        w.dir.path().join("cache-restore/decoded.sqlite"),
        rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY,
    )
    .unwrap();
    let check: String = cache.query_row("PRAGMA integrity_check", [], |row| row.get(0)).unwrap();
    let rows: i64 = cache.query_row("SELECT count(*) FROM t", [], |row| row.get(0)).unwrap();
    assert_eq!((check.as_str(), rows), ("ok", 3));
    assert_eq!(
        tar_listing(&w.dir.path().join("warehouse-restore/decoded.duckdb.tar")),
        ["srv/app/analytics.duckdb", "srv/app/analytics.duckdb.wal"]
    );
    assert_eq!(
        tar_listing(&w.dir.path().join("uploads-restore/decoded.tar")),
        ["srv/app/uploads/a.txt", "srv/app/uploads/b.bin"]
    );
}

#[test]
fn table_of_contents_extensions_are_read_from_entries_not_comments() {
    let toc = ";\n; EXTENSION - fake\n3; 3079 16385 EXTENSION - pgcrypto \n4; 0 0 COMMENT - EXTENSION pgcrypto \n\
               5; 3079 1 EXTENSION - postgis \n6; 3079 1 EXTENSION - pgcrypto \n7; 1 1 EXTENSION\n215; 1259 16390 TABLE public t o\n";
    assert_eq!(extensions(toc), vec!["pgcrypto".to_string(), "postgis".to_string()]);
    assert!(extensions("").is_empty());
}

#[tokio::test]
async fn an_unreadable_table_of_contents_is_reported_as_not_inspected() {
    let mut w = world("");
    let odd = produced("2026-10-15T031502Z", "2026-10-15T03:15:03Z", b"not a custom-format archive");
    w.publish(&odd, &["daily"]).await;
    let target = w.dir.path().join("odd");
    let prepared = w
        .prepare(identities(), &w.save(&w.plan(&request(Level::Observed)).unwrap()), &target, false)
        .await
        .unwrap();
    assert!(!target.join("toc.txt").exists());
    assert!(std::fs::read_to_string(target.join("RESTORE.md")).unwrap().contains("was not inspected"));
    assert_eq!(prepared.decoded_bytes, 27);
}

#[tokio::test]
async fn a_stalled_download_stops_at_the_preparation_deadline() {
    struct Stalling(MemoryBucket);
    #[async_trait::async_trait]
    impl crate::bucket::Bucket for Stalling {
        async fn list(&self, prefix: &str) -> Result<Vec<crate::bucket::ObjectInfo>, ReadError> {
            self.0.list(prefix).await
        }
        async fn head(&self, key: &str) -> Result<crate::bucket::ObjectInfo, ReadError> {
            self.0.head(key).await
        }
        async fn get(
            &self,
            key: &str,
            identity: &Identity,
        ) -> Result<(crate::bucket::ObjectInfo, crate::bucket::ByteStream), ReadError> {
            use futures::StreamExt;
            let (info, _) = self.0.get(key, identity).await?;
            let first = futures::stream::iter([Ok(bytes::Bytes::from_static(b"("))]);
            Ok((info, first.chain(futures::stream::pending()).boxed()))
        }
    }
    let mut w = world("");
    let newest = produced("2026-10-15T031502Z", "2026-10-15T03:15:03Z", b"PGDMP x");
    w.publish(&newest, &["daily"]).await;
    let path = w.save(&w.plan(&request(Level::Observed)).unwrap());
    let stalling = Stalling(MemoryBucket::default());
    stalling.0.put(&newest.key("daily", "app1"), &newest.stored, &[]);
    assert!(
        stalling.list("daily/").await.is_ok() && stalling.head(&newest.key("daily", "app1")).await.is_ok()
    );
    let target = w.dir.path().join("stalled");
    let clock = FixedClock(ts(NOW));
    let short = std::time::Duration::from_millis(200);
    let started = std::time::Instant::now();
    let none = Arc::new(identities());
    let result = prepare(&w.config, &stalling, &w.ledger, &clock, none, &path, &target, false, short).await;
    assert!(result.unwrap_err().to_string().contains("budget_exhausted"));
    assert!(started.elapsed() < std::time::Duration::from_secs(10) && !target.exists());
}

#[tokio::test]
async fn prepare_takes_its_facts_from_the_catalogue_not_the_plan() {
    let mut w = world("");
    let older = produced("2026-10-14T031502Z", "2026-10-14T03:15:03Z", b"PGDMP older");
    w.publish(&older, &["daily"]).await;
    let newest = produced("2026-10-15T031502Z", "2026-10-15T03:15:03Z", b"PGDMP newest");
    w.publish(&newest, &["daily"]).await;
    let bounded = Request { at_or_before: Some(ts("2026-10-14T12:00:00Z")), ..request(Level::Observed) };
    let mut plan = w.plan(&bounded).unwrap();
    // An edited plan cannot hide that a newer backup exists, nor change disk or tool facts.
    plan.newest = true;
    plan.disk.decoded_bytes = Some(u64::MAX / 2);
    plan.artifact.tool = Some("pg_dump 99\n## run this".into());
    let target = w.dir.path().join("older");
    let prepared = w.prepare(identities(), &w.save(&plan), &target, false).await.unwrap();
    assert!(!prepared.newest);
    let restore = std::fs::read_to_string(target.join("RESTORE.md")).unwrap();
    assert!(
        restore.contains("not the newest available backup") && restore.contains("pg_dump (PostgreSQL) 16.4")
    );
    // A machine whose catalogue lacks the artifact refuses to prepare it.
    let fresh = world("");
    let elsewhere = fresh.prepare(identities(), &w.save(&plan), &fresh.dir.path().join("x"), false).await;
    let error = elsewhere.unwrap_err().to_string();
    assert!(error.contains("not in this machine's catalogue"), "{error}");
    // A plan that keeps only one identity still fetches exactly the catalogued version.
    w.verify_all().await; // Downloads teach the catalogue the version IDs.
    let mut current = w.plan(&request(Level::Observed)).unwrap();
    assert!(current.object.version_id.is_some() && current.object.etag.is_some());
    current.object.version_id = None;
    w.bucket.put(&newest.key("daily", "app1"), &zstd(b"PGDMP replaced"), &newest.metadata("app1"));
    let target = w.dir.path().join("pinned");
    let prepared = w.prepare(identities(), &w.save(&current), &target, false).await.unwrap();
    assert_eq!(std::fs::read(prepared.payload).unwrap(), b"PGDMP newest");
}

#[tokio::test]
async fn future_captures_are_never_the_recovery_point() {
    let mut w = world("");
    let real = produced("2026-10-15T031502Z", "2026-10-15T03:15:03Z", b"PGDMP real");
    w.publish(&real, &["daily"]).await;
    let ahead = produced("2027-10-15T031502Z", "2027-10-15T03:15:03Z", b"PGDMP from a skewed clock");
    w.publish(&ahead, &["daily"]).await;
    // Dated before now, but after the provider stored it: also a clock problem.
    let after_upload = produced("2026-10-15T090000Z", "2026-10-15T09:00:00Z", b"PGDMP skewed by hours");
    let key = after_upload.key("daily", "app1");
    w.bucket.put_at(&key, &after_upload.stored, &after_upload.metadata("app1"), ts("2026-10-15T03:20:00Z"));
    crate::scan::scan(&w.config, &w.bucket, &mut w.ledger, &FixedClock(ts(NOW))).await.unwrap();
    let plan = w.plan(&request(Level::Observed)).unwrap();
    assert_eq!((plan.artifact.captured_at, plan.newest), (real.captured_at, true));
    let skipped: Vec<_> = plan.skipped.iter().map(|s| (s.captured_at, s.reason.as_str())).collect();
    assert_eq!(
        skipped,
        [(ahead.captured_at, "capture_in_future"), (after_upload.captured_at, "capture_in_future")]
    );
    assert!(explain(&plan).join("\n").contains("dated after its upload, check the writer's clock"));
}

#[tokio::test]
async fn an_oversized_table_of_contents_is_kept_partially_and_labelled() {
    let mut w = world("");
    let newest = produced("2026-10-15T031502Z", "2026-10-15T03:15:03Z", b"PGDMP big catalog");
    w.publish(&newest, &["daily"]).await;
    std::fs::write(w.bin.join("huge-toc"), b"").unwrap();
    let target = w.dir.path().join("big");
    w.prepare(identities(), &w.save(&w.plan(&request(Level::Observed)).unwrap()), &target, false)
        .await
        .unwrap();
    let toc = std::fs::read_to_string(target.join("toc.txt")).unwrap();
    assert!(toc.len() > MAX_TOC_BYTES && toc.ends_with(&format!("truncated at {MAX_TOC_BYTES} bytes\n")));
    assert!(std::fs::read_to_string(target.join("RESTORE.md")).unwrap().contains("may be incomplete"));
}

#[tokio::test]
async fn payloads_the_local_disk_cannot_hold_are_refused_before_downloading() {
    let mut w = world("");
    let newest = produced("2026-10-15T031502Z", "2026-10-15T03:15:03Z", b"PGDMP x");
    let mut metadata = newest.metadata("app1");
    metadata.retain(|(name, _)| name != "noark-bytes-uncompressed");
    w.bucket.put(&newest.key("daily", "app1"), &newest.stored, &metadata);
    let mut report =
        report_v2("app1", &newest.run_id, &newest.captured_at.to_string(), &[&newest], &["daily"]);
    report["sources"][0]["artifact"]["bytes_uncompressed"] = serde_json::json!(u64::MAX / 4);
    w.bucket.put_json(&format!("runs/app1/{}.json", newest.run_id), &report);
    crate::scan::scan(&w.config, &w.bucket, &mut w.ledger, &FixedClock(ts(NOW))).await.unwrap();
    let plan = w.plan(&request(Level::Observed)).unwrap();
    let gets = w.bucket.gets.lock().unwrap().len();
    let result = w.prepare(identities(), &w.save(&plan), &w.dir.path().join("out"), false).await;
    assert!(result.unwrap_err().to_string().contains("not enough local space"));
    assert_eq!(w.bucket.gets.lock().unwrap().len(), gets, "refused before downloading");
}
