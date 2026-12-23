use super::*;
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

fn world(assertions: &str, timeout: &str) -> World {
    let dir = tempfile::tempdir().unwrap();
    let bin = fake_postgres(dir.path());
    let extra = format!(
        "restore_profile = \"pg\"\n{assertions}\n[[restore_profile]]\nname = \"pg\"\nbindir = \"{}\"\ntimeout = \"{timeout}\"\n\
         [[assertion_set]]\nname = \"app\"\n[[assertion_set.check]]\nname = \"rows\"\nsql = \"SELECT count(*) FROM t\"\nexpect = \"3\"\n\
         [[assertion_set.check]]\nname = \"view\"\nsql = \"SELECT true\"\nexpect = \"t\"\n\
         [[assertion_set]]\nname = \"bad\"\n[[assertion_set.check]]\nname = \"broken\"\nsql = \"SELECT wrong\"\nexpect = \"t\"",
        bin.display()
    );
    let config = config(dir.path(), &extra);
    let ledger = Ledger::open(&config.companion.ledger).unwrap();
    World { dir, config, bucket: MemoryBucket::default(), ledger, bin }
}

const NOW: &str = "2026-10-15T12:00:00Z";

impl World {
    async fn publish(&mut self, produced: &Produced) {
        self.bucket.put_artifact(produced, "app1", &["daily", "weekly"]);
        let report = report_v2(
            "app1",
            &produced.run_id,
            &produced.captured_at.to_string(),
            &[produced],
            &["daily", "weekly"],
        );
        self.bucket.put_json(&format!("runs/app1/{}.json", produced.run_id), &report);
        crate::scan::scan(&self.config, &self.bucket, &mut self.ledger, &FixedClock(ts(NOW))).await.unwrap();
    }

    async fn drill(&self, identities: Identities, key: Option<&str>) -> Result<Drill, DrillError> {
        let clock = FixedClock(ts(NOW));
        drill(&self.config, &self.bucket, &self.ledger, &clock, Arc::new(identities), "app1", "app-db", key)
            .await
    }

    fn calls(&self) -> String {
        std::fs::read_to_string(self.bin.join("calls.log")).unwrap_or_default()
    }

    fn scratch_is_empty(&self) -> bool {
        std::fs::read_dir(&self.config.companion.scratch_dir).map_or(true, |mut d| d.next().is_none())
    }
}

fn dump() -> Produced {
    Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"PGDMP custom archive", "2026-10-15T03:15:03Z")
}

#[tokio::test]
async fn a_verified_archive_restores_into_a_disposable_cluster_and_passes_assertions() {
    let mut w = world("assertions = \"app\"", "1m");
    let produced = dump();
    w.publish(&produced).await;
    let drill = w.drill(identities(), None).await.unwrap();
    assert_eq!(
        (drill.level, drill.failed, drill.reason.as_deref()),
        (Some(Level::AssertionsPassed), false, None)
    );
    assert_eq!(drill.key, produced.key("daily", "app1"), "the daily copy is preferred");
    assert_eq!(drill.server_version.as_deref(), Some("postgres (PostgreSQL) 16.4"));
    assert!(drill.restore_ms.is_some() && drill.cleaned_up && w.scratch_is_empty());
    assert_eq!(
        drill.assertions,
        vec![
            AssertionOutcome { name: "rows".into(), passed: true },
            AssertionOutcome { name: "view".into(), passed: true },
        ]
    );
    let calls = w.calls();
    assert!(calls.contains("listen_addresses="), "{calls}");
    // Only setup runs as the bootstrap superuser; backup content runs as an unprivileged owner.
    let role = calls.lines().find(|l| l.contains("CREATE ROLE")).unwrap();
    assert!(
        role.contains("-U noark_drill -d postgres") && role.contains("NOSUPERUSER NOCREATEDB NOCREATEROLE")
    );
    let create = calls.lines().find(|l| l.starts_with("createdb ")).unwrap();
    assert!(create.contains("-U noark_drill -O noark_restore restored"), "{create}");
    let restore = calls.lines().find(|l| l.starts_with("pg_restore ")).unwrap();
    assert!(restore.contains("--exit-on-error --no-owner --no-privileges"));
    assert!(restore.contains("-U noark_restore -d restored ") && !restore.contains("--clean"));
    let queries: Vec<_> =
        calls.lines().filter(|l| l.starts_with("psql ") && !l.contains("CREATE ROLE")).collect();
    assert_eq!(queries.len(), 2);
    assert!(queries.iter().all(|q| q.contains("-U noark_restore -d restored")));
    let evidence = w.ledger.evidence(&drill.key).unwrap();
    assert_eq!((evidence[0].activity, evidence[0].level), (Activity::Drill, Some(Level::AssertionsPassed)));
    assert_eq!(evidence[0].detail["assertions"][0]["name"], "rows");
    // The weekly copy can be selected explicitly.
    let weekly = w.drill(identities(), Some(&produced.key("weekly", "app1"))).await.unwrap();
    assert_eq!(weekly.key, produced.key("weekly", "app1"));
}

#[tokio::test]
async fn encrypted_archives_are_decrypted_outside_the_database_first() {
    let mut w = world("", "1m");
    let identity = age::pq::Identity::generate();
    let sealed = Produced::encrypted(
        &run_id("2026-10-15T031502Z"),
        "app-db",
        b"PGDMP sealed",
        "2026-10-15T03:15:03Z",
        &identity.to_public(),
    );
    w.publish(&sealed).await;
    let ids = Identities::load(&[identity_file(w.dir.path(), &identity)]).unwrap();
    let drill = w.drill(ids, None).await.unwrap();
    assert_eq!(
        (drill.level, drill.failed),
        (Some(Level::Restored), false),
        "no assertion set: restored is the goal"
    );
    let without = w.drill(Identities::none(), None).await.unwrap();
    assert_eq!(without.reason.as_deref(), Some("decode_unavailable"));
    assert_eq!(
        w.calls().lines().filter(|l| l.starts_with("initdb")).count(),
        1,
        "no restore without decoding"
    );
}

#[tokio::test]
async fn restore_and_assertion_failures_fail_the_drill_without_echoing_data() {
    let mut w = world("assertions = \"bad\"", "1m");
    w.publish(&dump()).await;
    let drill = w.drill(identities(), None).await.unwrap();
    assert_eq!((drill.level, drill.failed), (Some(Level::Restored), true));
    assert_eq!(drill.reason.as_deref(), Some("assertion_failed:broken"));
    assert!(
        !serde_json::to_string(&drill).unwrap().contains("unexpected-value"),
        "restored values are never kept"
    );
    let stored = serde_json::to_string(&w.ledger.evidence(&drill.key).unwrap()).unwrap();
    assert!(!stored.contains("unexpected-value"));

    let mut w = world("", "1m");
    let produced =
        Produced::new(&run_id("2026-10-15T031502Z"), "app-db", b"not an archive", "2026-10-15T03:15:03Z");
    w.publish(&produced).await;
    let drill = w.drill(identities(), None).await.unwrap();
    assert_eq!(
        (drill.level, drill.failed, drill.reason.as_deref()),
        (Some(Level::Decoded), true, Some("restore_failed"))
    );
    assert!(drill.cleaned_up && w.scratch_is_empty());
}

#[tokio::test]
async fn an_unusable_environment_is_unavailable_evidence_not_a_bad_backup() {
    let mut w = world("", "1m");
    w.publish(&dump()).await;
    for (marker, reason) in [
        ("fail-initdb", "cluster_init_failed"),
        ("fail-createdb", "database_create_failed"),
        ("fail-pg_isready", "budget_exhausted"),
    ] {
        if marker == "fail-pg_isready" {
            w.config.restore_profiles[0].timeout = crate::units::Duration::parse("1s").unwrap();
        }
        std::fs::write(w.bin.join(marker), b"").unwrap();
        let drill = w.drill(identities(), None).await.unwrap();
        assert_eq!((drill.failed, drill.reason.as_deref()), (false, Some(reason)), "{marker}");
        assert!(w.scratch_is_empty());
        std::fs::remove_file(w.bin.join(marker)).unwrap();
    }
    std::fs::remove_file(w.bin.join("psql")).unwrap();
    let drill = w.drill(identities(), None).await.unwrap();
    assert_eq!(drill.reason.as_deref(), Some("tool_missing"));
}

#[tokio::test]
async fn damaged_bytes_never_reach_a_database() {
    let mut w = world("", "1m");
    let produced = dump();
    w.publish(&produced).await;
    let mut flipped = produced.stored.clone();
    flipped[2] ^= 1;
    w.bucket.put(&produced.key("daily", "app1"), &flipped, &[]);
    w.bucket.put(&produced.key("weekly", "app1"), &flipped, &[]);
    crate::scan::scan(&w.config, &w.bucket, &mut w.ledger, &FixedClock(ts(NOW))).await.unwrap();
    let drill = w.drill(identities(), None).await.unwrap();
    assert_eq!((drill.level, drill.failed, drill.reason.as_deref()), (None, true, Some("hash_mismatch")));
    assert!(!w.calls().contains("initdb"));
}

#[tokio::test]
async fn drills_need_a_configured_profile_and_a_present_artifact() {
    let w = world("", "1m");
    assert!(matches!(w.drill(identities(), None).await, Err(DrillError::NoCandidate)));
    let clock = FixedClock(ts(NOW));
    let none = Arc::new(identities());
    let unknown = drill(&w.config, &w.bucket, &w.ledger, &clock, none.clone(), "app9", "app-db", None).await;
    assert!(matches!(unknown, Err(DrillError::NotConfigured(_))));
    let mut plain = w.config.clone();
    plain.hosts[0].sources[0].restore_profile = None;
    let unprofiled = drill(&plain, &w.bucket, &w.ledger, &clock, none, "app1", "app-db", None).await;
    assert!(matches!(unprofiled, Err(DrillError::NotConfigured(_))));
    let mut w = world("", "1m");
    w.publish(&dump()).await;
    let other = w.drill(identities(), Some("daily/app1/app-db/other.zst")).await;
    assert!(matches!(other, Err(DrillError::NoCandidate)));
    std::fs::write(w.dir.path().join("blocker"), b"").unwrap();
    w.config.companion.scratch_dir = w.dir.path().join("blocker/scratch");
    assert!(matches!(w.drill(identities(), None).await, Err(DrillError::Verify(VerifyError::Scratch))));
    assert!(!DrillError::NoCandidate.to_string().is_empty());
}

fn as_refs(args: &[std::ffi::OsString]) -> Vec<&OsStr> {
    args.iter().map(|a| a.as_os_str()).collect()
}

/// A real cluster for the source side of the round trip.
async fn source_cluster(bin: &Path, dir: &Path) -> (Server, std::path::PathBuf) {
    use std::os::unix::fs::DirBuilderExt;
    let (data, socket) = (dir.join("source-data"), dir.join("source-socket"));
    std::fs::DirBuilder::new().mode(0o700).create(&socket).unwrap();
    let env = [("PATH", bin.as_os_str()), ("LC_ALL", OsStr::new("C"))];
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
    let init = [
        "-D",
        data.to_str().unwrap(),
        "-U",
        "fixture",
        "--auth=trust",
        "--no-locale",
        "--encoding=UTF8",
        "--no-sync",
    ];
    let init: Vec<&OsStr> = init.iter().map(OsStr::new).collect();
    assert!(tools::run(&bin.join("initdb"), &init, &env, deadline).await.unwrap().success, "initdb");
    let args = [
        "-D",
        data.to_str().unwrap(),
        "-k",
        socket.to_str().unwrap(),
        "-p",
        "5433",
        "-c",
        "listen_addresses=",
    ];
    let args: Vec<&OsStr> = args.iter().map(OsStr::new).collect();
    let mut command = tools::command(&bin.join("postgres"), &args, &env);
    command.stdout(std::process::Stdio::null()).process_group(0);
    let server = Server { child: command.spawn().unwrap(), grace: SHUTDOWN_GRACE };
    let ready = ["-q", "-h", socket.to_str().unwrap(), "-p", "5433", "-U", "fixture"];
    let ready: Vec<&OsStr> = ready.iter().map(OsStr::new).collect();
    while !tools::run(&bin.join("pg_isready"), &ready, &env, deadline).await.unwrap().success {
        tokio::time::sleep(std::time::Duration::from_millis(200)).await;
    }
    (server, socket)
}

#[tokio::test]
#[ignore = "requires PostgreSQL server tools: set NOARK_RECOVERY_PG_BINDIR"]
async fn real_postgres_round_trip_restores_data_constraints_sequence_and_view() {
    let bin = std::path::PathBuf::from(
        std::env::var("NOARK_RECOVERY_PG_BINDIR")
            .expect("set NOARK_RECOVERY_PG_BINDIR to the server bin directory"),
    );
    for tool in ["initdb", "postgres", "pg_isready", "createdb", "pg_dump", "pg_restore", "psql"] {
        assert!(bin.join(tool).is_file(), "required PostgreSQL tool is missing: {tool}");
    }
    let dir = tempfile::tempdir().unwrap();
    let (server, socket) = source_cluster(&bin, dir.path()).await;
    let env = [("PATH", bin.as_os_str()), ("LC_ALL", OsStr::new("C"))];
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(120);
    let connection = ["-h", socket.to_str().unwrap(), "-p", "5433", "-U", "fixture"];
    let with = |extra: &[&str]| -> Vec<std::ffi::OsString> {
        connection.iter().chain(extra).map(std::ffi::OsString::from).collect()
    };
    let created = with(&["app"]);
    assert!(tools::run(&bin.join("createdb"), &as_refs(&created), &env, deadline).await.unwrap().success);
    let fixture = "BEGIN;
        CREATE TABLE customers (id integer PRIMARY KEY, name text NOT NULL, email text);
        CREATE TABLE orders (id integer PRIMARY KEY, customer_id integer NOT NULL REFERENCES customers (id), total integer NOT NULL);
        CREATE SEQUENCE order_numbers;
        SELECT setval('order_numbers', 1000);
        CREATE VIEW customer_totals AS SELECT c.id, sum(o.total) AS total FROM customers c JOIN orders o ON o.customer_id = c.id GROUP BY c.id;
        INSERT INTO customers VALUES (1, 'Ann', 'ann@example.org'), (2, 'Åsa Öberg', NULL), (3, 'Zoë', 'zoe@example.org');
        INSERT INTO orders VALUES (10, 1, 10), (11, 1, 20);
        COMMIT;";
    let load = with(&["-X", "-q", "-v", "ON_ERROR_STOP=1", "-d", "app", "-c", fixture]);
    assert!(tools::run(&bin.join("psql"), &as_refs(&load), &env, deadline).await.unwrap().success, "fixture");
    let dump_args = with(&["--format=custom", "--compress=0", "app"]);
    let mut dump = tools::command(&bin.join("pg_dump"), &as_refs(&dump_args), &env);
    let output = dump.stdout(std::process::Stdio::piped()).output().await.unwrap();
    assert!(output.status.success() && output.stdout.starts_with(b"PGDMP"));
    server.stop().await;

    let checks = [
        ("rows", "SELECT count(*) FROM customers", "3"),
        ("text", "SELECT name FROM customers WHERE id = 2", "Åsa Öberg"),
        ("nulls", "SELECT count(*) FROM customers WHERE email IS NULL", "1"),
        ("foreign_key", "SELECT count(*) FROM orders o JOIN customers c ON c.id = o.customer_id", "2"),
        ("constraint", "SELECT count(*) FROM pg_constraint WHERE conname = 'orders_customer_id_fkey'", "1"),
        ("sequence", "SELECT nextval('order_numbers')", "1001"),
        ("view", "SELECT total FROM customer_totals WHERE id = 1", "30"),
    ];
    let set: String = checks
        .iter()
        .map(|(name, sql, expect)| {
            format!("[[assertion_set.check]]\nname = \"{name}\"\nsql = \"{sql}\"\nexpect = \"{expect}\"\n")
        })
        .collect();
    let extra = format!(
        "restore_profile = \"pg\"\nassertions = \"app\"\n[[restore_profile]]\nname = \"pg\"\nbindir = \"{}\"\n\
         [[assertion_set]]\nname = \"app\"\n{set}",
        bin.display()
    );
    let config = config(dir.path(), &extra);
    let mut w = World {
        ledger: Ledger::open(&config.companion.ledger).unwrap(),
        config,
        bucket: MemoryBucket::default(),
        bin,
        dir,
    };
    let produced =
        Produced::new(&run_id("2026-10-15T031502Z"), "app-db", &output.stdout, "2026-10-15T03:15:03Z");
    w.publish(&produced).await;
    let drill = w.drill(identities(), None).await.unwrap();
    assert_eq!(drill.assertions.iter().filter(|a| a.passed).count(), checks.len(), "{:?}", drill.assertions);
    assert_eq!((drill.level, drill.failed), (Some(Level::AssertionsPassed), false), "{:?}", drill.reason);
    assert!(drill.cleaned_up && w.scratch_is_empty());

    // Rehearse the operator path: plan, prepare, then follow the bundle's instructions
    // against a new, empty cluster with no state from the application host.
    let request = crate::recover::Request {
        host: "app1",
        source: "app-db",
        at_or_before: None,
        tier: None,
        min_evidence: Level::AssertionsPassed,
    };
    let plan = crate::recover::plan(&w.config, &w.ledger, ts(NOW), &request).unwrap();
    let plan_path = w.dir.path().join("plan.json");
    std::fs::write(&plan_path, serde_json::to_vec(&plan).unwrap()).unwrap();
    let bundle = w.dir.path().join("bundle");
    let clock = FixedClock(ts(NOW));
    let budget = std::time::Duration::from_secs(600);
    let none = Arc::new(identities());
    let prepared = crate::recover::prepare(
        &w.config, &w.bucket, &w.ledger, &clock, none, &plan_path, &bundle, false, budget,
    )
    .await
    .unwrap();
    let target_dir = w.dir.path().join("target");
    std::fs::create_dir(&target_dir).unwrap();
    let (target_server, target_socket) = source_cluster(&w.bin, &target_dir).await;
    let operator_env = [
        ("PATH", w.bin.as_os_str()),
        ("PGHOST", target_socket.as_os_str()),
        ("PGPORT", OsStr::new("5433")),
        ("PGUSER", OsStr::new("fixture")),
        ("NEW_DATABASE", OsStr::new("app_restored")),
    ];
    let resolve = |args: &[crate::recover::instructions::Arg]| -> Vec<std::ffi::OsString> {
        args.iter()
            .map(|arg| match arg {
                crate::recover::instructions::Arg::Literal(text) => text.into(),
                crate::recover::instructions::Arg::Placeholder(_, _) => "app_restored".into(),
            })
            .collect()
    };
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(300);
    for command in crate::recover::instructions::postgres_commands(&prepared.payload.to_string_lossy()) {
        let resolved = resolve(&command);
        let ran = tools::run(&w.bin.join(&resolved[0]), &as_refs(&resolved[1..]), &operator_env, deadline)
            .await
            .unwrap();
        assert!(ran.success, "instruction failed: {}", crate::recover::instructions::render(&command));
    }
    for (name, sql, expect) in checks {
        let resolved = resolve(&crate::recover::instructions::assertion_command(sql));
        let ran = tools::run(&w.bin.join(&resolved[0]), &as_refs(&resolved[1..]), &operator_env, deadline)
            .await
            .unwrap();
        assert_eq!(String::from_utf8_lossy(&ran.stdout).trim(), expect, "{name}");
    }
    target_server.stop().await;
}

#[tokio::test]
async fn slow_broken_or_unrunnable_tools_end_the_drill_cleanly() {
    let mut w = world("assertions = \"app\"", "2s");
    w.publish(&dump()).await;
    std::fs::write(w.bin.join("slow-pg_restore"), b"").unwrap();
    let started = std::time::Instant::now();
    let drill = w.drill(identities(), None).await.unwrap();
    assert_eq!((drill.failed, drill.reason.as_deref()), (false, Some("budget_exhausted")));
    assert!(started.elapsed() < std::time::Duration::from_secs(20) && w.scratch_is_empty());
    std::fs::remove_file(w.bin.join("slow-pg_restore")).unwrap();
    w.config.restore_profiles[0].timeout = crate::units::Duration::parse("1m").unwrap();
    std::fs::write(w.bin.join("fail-query"), b"").unwrap();
    let drill = w.drill(identities(), None).await.unwrap();
    assert_eq!((drill.level, drill.failed), (Some(Level::Restored), true));
    assert_eq!(drill.reason.as_deref(), Some("assertion_failed:rows"));
    assert_eq!(drill.assertions, vec![AssertionOutcome { name: "rows".into(), passed: false }]);
    std::fs::remove_file(w.bin.join("fail-query")).unwrap();
    std::fs::write(w.bin.join("fail-psql"), b"").unwrap();
    let drill = w.drill(identities(), None).await.unwrap();
    assert_eq!((drill.failed, drill.reason.as_deref()), (false, Some("database_create_failed")));
    std::fs::remove_file(w.bin.join("fail-psql")).unwrap();
    // A postmaster that exits during startup ends the drill at once, not at the deadline.
    std::fs::write(w.bin.join("die-postgres"), b"").unwrap();
    let started = std::time::Instant::now();
    let drill = w.drill(identities(), None).await.unwrap();
    assert_eq!((drill.failed, drill.reason.as_deref()), (false, Some("cluster_start_failed")));
    assert!(started.elapsed() < std::time::Duration::from_secs(20));
    std::fs::remove_file(w.bin.join("die-postgres")).unwrap();
    for (tool, reason) in [("createdb", "database_create_failed"), ("postgres", "cluster_start_failed")] {
        let path = w.bin.join(tool);
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
        let drill = w.drill(identities(), None).await.unwrap();
        assert_eq!((drill.failed, drill.reason.as_deref()), (false, Some(reason)), "{tool}");
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o755)).unwrap();
    }
}

#[tokio::test]
async fn a_server_ignoring_fast_shutdown_is_killed_with_its_process_group() {
    let dir = tempfile::tempdir().unwrap();
    let stubborn = dir.path().join("stubborn");
    let ready = dir.path().join("ready");
    std::fs::write(&stubborn, format!("#!/bin/sh\ntrap '' INT\n: > '{}'\n/bin/sleep 30\n", ready.display()))
        .unwrap();
    std::fs::set_permissions(&stubborn, std::fs::Permissions::from_mode(0o755)).unwrap();
    let mut command = tools::command(&stubborn, &[], &[]);
    command.stdout(std::process::Stdio::null()).process_group(0);
    let server = Server { child: command.spawn().unwrap(), grace: std::time::Duration::from_millis(200) };
    // Only signal once the script ignores SIGINT, or the shell would simply die from it.
    while !ready.exists() {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
    }
    let started = std::time::Instant::now();
    server.stop().await;
    assert!(started.elapsed() < std::time::Duration::from_secs(10));
}

#[tokio::test]
async fn socket_paths_beyond_the_system_limit_are_refused_before_starting() {
    let mut w = world("", "1m");
    w.publish(&dump()).await;
    w.config.companion.scratch_dir = w.dir.path().join("s".repeat(90));
    let drill = w.drill(identities(), None).await.unwrap();
    assert_eq!((drill.failed, drill.reason.as_deref()), (false, Some("socket_path_too_long")));
    assert!(!w.calls().contains("initdb"));
}
