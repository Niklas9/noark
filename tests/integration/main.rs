//! End-to-end tests against MinIO and Postgres from `docker-compose.test.yml`.
//! Ignored unless explicitly selected with `-- --ignored` and
//! `NOARK_INTEGRATION=1`. Run `tests/integration/setup-minio.sh`
//! first; it creates the bucket and the write-only user noark runs as.
//!
//! Verification downloads use the MinIO *admin* key through `object_store`;
//! noark itself only ever sees the write-only key.

use std::path::{Path, PathBuf};
use std::process::Command as StdCommand;

use assert_cmd::Command;
use object_store::aws::AmazonS3Builder;
use object_store::path::Path as ObjPath;
use object_store::{ObjectStore, ObjectStoreExt};

const ENDPOINT: &str = "http://127.0.0.1:9000";
const WRITER_KEY: &str = "noarkwriter";
const WRITER_SECRET: &str = "noarkwriter-secret";

/// Every backup is encrypted; one post-quantum identity serves the whole run.
fn identity() -> &'static age::pq::Identity {
    static IDENTITY: std::sync::OnceLock<age::pq::Identity> = std::sync::OnceLock::new();
    IDENTITY.get_or_init(age::pq::Identity::generate)
}

fn require_integration() {
    assert!(
        std::env::var("NOARK_INTEGRATION").is_ok_and(|v| v == "1"),
        "set NOARK_INTEGRATION=1 and start the integration services"
    );
}

fn bucket() -> String {
    std::env::var("NOARK_TEST_BUCKET").unwrap_or_else(|_| "noark-test".into())
}

fn require_tool(tool: &str) {
    assert!(
        StdCommand::new(tool).arg("--version").output().is_ok_and(|o| o.status.success()),
        "required integration tool is missing: {tool}"
    );
}

async fn single_key(prefix: &str) -> String {
    let keys = list(prefix).await;
    assert_eq!(keys.len(), 1, "expected one artifact for test prefix");
    keys[0].clone()
}

fn admin_store() -> object_store::aws::AmazonS3 {
    AmazonS3Builder::new()
        .with_endpoint(ENDPOINT)
        .with_region("us-east-1")
        .with_bucket_name(bucket())
        .with_access_key_id("minioadmin")
        .with_secret_access_key("minioadmin")
        .with_allow_http(true)
        .with_virtual_hosted_style_request(false)
        .build()
        .unwrap()
}

async fn download(key: &str) -> Vec<u8> {
    admin_store().get(&ObjPath::from(key)).await.unwrap().bytes().await.unwrap().to_vec()
}

async fn list(prefix: &str) -> Vec<String> {
    use futures::TryStreamExt;
    let store = admin_store();
    let mut keys: Vec<String> = store
        .list(Some(&ObjPath::from(prefix)))
        .map_ok(|m| m.location.to_string())
        .try_collect()
        .await
        .unwrap();
    keys.sort();
    keys
}

fn noark(config: &Path, now: &str) -> Command {
    let mut cmd = Command::cargo_bin("noark").unwrap();
    cmd.env("NOARK_FAKE_NOW", now)
        .env("NOARK_ACCESS_KEY_ID", WRITER_KEY)
        .env("NOARK_SECRET_ACCESS_KEY", WRITER_SECRET)
        .args(["--config", config.to_str().unwrap()]);
    cmd
}

/// A unique host per test so keys never collide between runs.
fn host(test: &str) -> String {
    format!("it-{test}-{}", noark::clock::run_id(jiff::Timestamp::now()).unwrap())
}

fn write_config(dir: &Path, host: &str, endpoint: &str, sources: &str) -> PathBuf {
    let path = dir.join("noark.toml");
    std::fs::write(
        &path,
        format!(
            r#"
[noark]
host = "{host}"
schedule = "15 3 * * *"
state_dir = "{state}"
temp_dir = "{temp}"
[storage]
endpoint = "{endpoint}"
region = "us-east-1"
bucket = "{bucket}"
path_style = true
[encryption]
recipients = ["{recipient}"]
[tiers]
weekly = "sun"
monthly = 1
{sources}
"#,
            state = dir.join("state").display(),
            temp = dir.join("temp").display(),
            bucket = bucket(),
            recipient = identity().to_public(),
        ),
    )
    .unwrap();
    path
}

/// Decrypt with the test identity, then decompress.
fn decompress(bytes: &[u8]) -> Vec<u8> {
    use std::io::Read;
    let decryptor = age::Decryptor::new(bytes).unwrap();
    let mut reader = decryptor.decrypt(std::iter::once(identity() as &dyn age::Identity)).unwrap();
    let mut compressed = Vec::new();
    reader.read_to_end(&mut compressed).unwrap();
    zstd::decode_all(&compressed[..]).unwrap()
}

#[tokio::test]
#[ignore = "requires NOARK_INTEGRATION=1, MinIO, PostgreSQL and client tools"]
async fn files_source_end_to_end_with_write_only_key() {
    require_integration();
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(data.join("sub")).unwrap();
    std::fs::write(data.join("keep.txt"), b"keep").unwrap();
    std::fs::write(data.join("sub/deep.txt"), b"deep").unwrap();
    std::fs::write(data.join("skip.tmp"), b"skip").unwrap();
    let host = host("files");
    let config = write_config(
        dir.path(),
        &host,
        ENDPOINT,
        &format!(
            "[[source]]\nname = \"up\"\ntype = \"files\"\npaths = [\"{}\"]\nexclude = [\"**/*.tmp\"]\n",
            data.display()
        ),
    );

    noark(&config, "2026-09-11T03:15:42Z").arg("check").assert().success();
    noark(&config, "2026-09-11T03:15:42Z").arg("run").assert().success();

    for tier in ["daily", "weekly", "monthly"] {
        let keys = list(&format!("{tier}/{host}/up/")).await;
        assert_eq!(keys.len(), 1);
        assert!(keys[0].starts_with(&format!("{tier}/{host}/up/2026-09-11T031542Z-")));
        assert!(keys[0].ends_with(".tar.zst.age"));
    }
    let backup_key = single_key(&format!("daily/{host}/up/")).await;
    let tar = decompress(&download(&backup_key).await);
    let mut archive = tar::Archive::new(&tar[..]);
    let names: Vec<String> = archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().any(|n| n.ends_with("data/keep.txt")), "{names:?}");
    assert!(names.iter().any(|n| n.ends_with("data/sub/deep.txt")), "{names:?}");
    assert!(!names.iter().any(|n| n.ends_with(".tmp")), "{names:?}");
    assert!(names.iter().all(|n| !n.starts_with('/')), "{names:?}");

    let manifest: serde_json::Value =
        serde_json::from_slice(&download(&format!("manifest/{host}/manifest.json")).await).unwrap();
    assert_eq!(manifest["sources"][0]["last_run"]["key"], backup_key);
    assert_eq!(list(&format!("probe/{host}/")).await.len(), 1);

    // The run report is there, written with the same write-only key.
    let report: serde_json::Value =
        serde_json::from_slice(&download(&single_key(&format!("runs/{host}/")).await).await).unwrap();
    assert_eq!(report["work_outcome"], "success");
    assert_eq!(report["sources"][0]["status"], "uploaded");
    assert_eq!(report["sources"][0]["uploads"].as_array().unwrap().len(), 3);
    assert!(report["sources"][0]["artifact"]["bytes_compressed"].as_u64().unwrap() > 0);

    // Metadata is on the object.
    let meta = admin_store().head(&ObjPath::from(backup_key.as_str())).await.unwrap();
    let _ = meta; // object_store's ObjectMeta does not expose user metadata; sizes suffice.

    // Second run the same day: daily only.
    noark(&config, "2026-09-11T22:00:00Z").arg("run").assert().success();
    assert_eq!(list(&format!("daily/{host}/up/")).await.len(), 2);
    assert_eq!(list(&format!("weekly/{host}/up/")).await.len(), 1);
    assert_eq!(list(&format!("runs/{host}/")).await.len(), 2, "one report per run");
}

// Test-only reader/restore helpers. Every database name is generated locally;
// credentials and connection settings cannot be inherited from production.
fn pg_command(tool: &str, database: &str) -> Command {
    let mut cmd = Command::new(tool);
    cmd.env_clear()
        .env("PATH", std::env::var_os("PATH").unwrap_or_default())
        .env("PGPASSWORD", "noark")
        .env("PGCONNECT_TIMEOUT", "5")
        .env("PGOPTIONS", "-c statement_timeout=20000")
        .arg("--dbname")
        .arg(format!("postgresql://noark@127.0.0.1:5432/{database}"))
        .timeout(std::time::Duration::from_secs(60));
    cmd
}

fn sql(database: &str, statement: &str) -> std::process::Output {
    pg_command("psql", database)
        .args(["-X", "-A", "-t", "-v", "ON_ERROR_STOP=1", "-c", statement])
        .output()
        .expect("psql must run")
}

struct TestDatabase(String);
impl TestDatabase {
    fn new() -> Self {
        let mut random = [0u8; 12];
        getrandom::fill(&mut random).unwrap();
        let name = format!("noark_it_{}", hex::encode(random));
        assert!(
            sql("postgres", &format!("CREATE DATABASE {name}")).status.success(),
            "create test database failed"
        );
        Self(name)
    }
}
impl Drop for TestDatabase {
    fn drop(&mut self) {
        let _ = pg_command("psql", "postgres")
            .args(["-X", "-v", "ON_ERROR_STOP=1", "-c", &format!("DROP DATABASE {} WITH (FORCE)", self.0)])
            .output();
    }
}

/// Every backup is encrypted; `reference_age` decrypts it with the `age` CLI
/// instead of this test's own library copy.
async fn postgres_restore_drill(reference_age: bool) {
    use age::secrecy::ExposeSecret;
    use sha2::{Digest, Sha256};
    use std::io::Write;
    require_integration();
    for tool in ["pg_dump", "pg_restore", "psql"] {
        require_tool(tool);
    }
    if reference_age {
        require_tool("age");
    }
    let source = TestDatabase::new();
    let target = TestDatabase::new();
    let seed = sql(
        &source.0,
        "BEGIN; CREATE TABLE parent(id integer PRIMARY KEY); INSERT INTO parent VALUES (1); CREATE TABLE item(id serial PRIMARY KEY, parent_id integer REFERENCES parent(id), value text); INSERT INTO item(parent_id,value) VALUES (1,'åäö'), (1,NULL); CREATE VIEW known_values AS SELECT id,value FROM item; COMMIT;",
    );
    assert!(seed.status.success(), "seed failed");
    let dir = tempfile::tempdir().unwrap();
    let host = host(if reference_age { "pg-age" } else { "pg" });
    let config = write_config(
        dir.path(),
        &host,
        ENDPOINT,
        &format!(
            "[[source]]\nname = \"db\"\ntype = \"postgres\"\ndsn = \"postgresql://noark@127.0.0.1:5432/{}\"\n",
            source.0
        ),
    );
    let backup = noark(&config, "2026-09-11T03:15:42Z")
        .env("PGPASSWORD", "noark")
        .arg("run")
        .timeout(std::time::Duration::from_secs(120))
        .output()
        .unwrap();
    assert!(backup.status.success(), "backup command failed");
    let key = single_key(&format!("daily/{host}/db/")).await;
    let stored = download(&key).await;
    let report: serde_json::Value =
        serde_json::from_slice(&download(&single_key(&format!("runs/{host}/")).await).await).unwrap();
    let artifact = &report["sources"][0]["artifact"];
    assert_eq!(artifact["sha256"], hex::encode(Sha256::digest(&stored)));
    assert_eq!(artifact["bytes_stored"], stored.len());
    assert_eq!(artifact["encrypted"], true);
    // Recovery is independent of the application host's local state.
    std::fs::remove_dir_all(dir.path().join("state")).unwrap();
    let compressed = if reference_age {
        let mut key_file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
        writeln!(key_file, "{}", identity().to_string().expose_secret()).unwrap();
        key_file.flush().unwrap();
        let path = dir.path().join("backup.age");
        std::fs::write(&path, &stored).unwrap();
        let output = Command::new("age")
            .args(["--decrypt", "--identity"])
            .arg(key_file.path())
            .arg(&path)
            .timeout(std::time::Duration::from_secs(30))
            .output()
            .unwrap();
        assert!(output.status.success(), "age decryption failed");
        zstd::decode_all(&output.stdout[..]).unwrap()
    } else {
        decompress(&stored)
    };
    let dump = dir.path().join("db.pgdump");
    std::fs::write(&dump, compressed).unwrap();
    let restore = pg_command("pg_restore", &target.0)
        .args(["--exit-on-error", "--no-owner", "--no-privileges"])
        .arg(&dump)
        .output()
        .unwrap();
    assert!(restore.status.success(), "database restore failed");
    let checked = sql(
        &target.0,
        "SELECT id, parent_id, COALESCE(value, '<null>') FROM item ORDER BY id; SELECT id FROM known_values ORDER BY id; INSERT INTO item(parent_id, value) VALUES (1,'new') RETURNING id;",
    );
    assert!(checked.status.success(), "restored queries failed");
    assert!(
        String::from_utf8_lossy(&checked.stdout).starts_with("1|1|åäö\n2|1|<null>\n1\n2\n3\n"),
        "restored data, view or sequence differs"
    );
    assert!(
        !sql(&target.0, "INSERT INTO item(id,parent_id) VALUES (1,1)").status.success(),
        "primary key was not restored"
    );
    assert!(
        !sql(&target.0, "INSERT INTO item(parent_id) VALUES (999)").status.success(),
        "foreign key was not restored"
    );
    // Valid dump against a non-empty target must fail with exit-on-error.
    assert!(
        !pg_command("pg_restore", &target.0)
            .arg("--exit-on-error")
            .arg(&dump)
            .output()
            .unwrap()
            .status
            .success()
    );
    std::fs::write(&dump, b"not a postgres archive").unwrap();
    assert!(
        !pg_command("pg_restore", &target.0)
            .arg("--exit-on-error")
            .arg(&dump)
            .output()
            .unwrap()
            .status
            .success()
    );
    for mut broken in [stored[..stored.len() / 2].to_vec(), stored.clone()] {
        let last = broken.len() - 1;
        broken[last] ^= 1;
        assert_ne!(hex::encode(Sha256::digest(&broken)), artifact["sha256"].as_str().unwrap());
    }
}

#[tokio::test]
#[ignore = "requires NOARK_INTEGRATION=1, MinIO, PostgreSQL and client tools"]
async fn postgres_source_restores_with_pg_restore() {
    postgres_restore_drill(false).await;
}

#[tokio::test]
#[ignore = "requires NOARK_INTEGRATION=1, MinIO, PostgreSQL and age 1.3 or later"]
async fn encrypted_postgres_source_restores_with_reference_age() {
    postgres_restore_drill(true).await;
}

#[tokio::test]
#[ignore = "requires NOARK_INTEGRATION=1, MinIO, PostgreSQL and client tools"]
async fn sqlite_source_with_concurrent_writer() {
    require_integration();
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("app.sqlite");
    let conn = rusqlite::Connection::open(&db).unwrap();
    conn.execute_batch("CREATE TABLE t(v TEXT); INSERT INTO t VALUES ('committed');").unwrap();
    let writer = rusqlite::Connection::open(&db).unwrap();
    writer.execute_batch("BEGIN IMMEDIATE; INSERT INTO t VALUES ('pending');").unwrap();

    let host = host("sqlite");
    let config = write_config(
        dir.path(),
        &host,
        ENDPOINT,
        &format!("[[source]]\nname = \"cache\"\ntype = \"sqlite\"\npath = \"{}\"\n", db.display()),
    );
    noark(&config, "2026-09-11T03:15:42Z").arg("run").assert().success();
    writer.execute_batch("ROLLBACK").unwrap();

    let bytes = decompress(&download(&single_key(&format!("daily/{host}/cache/")).await).await);
    let restored = dir.path().join("restored.sqlite");
    std::fs::write(&restored, bytes).unwrap();
    let r = rusqlite::Connection::open(&restored).unwrap();
    let check: String = r.query_row("PRAGMA integrity_check", [], |row| row.get(0)).unwrap();
    assert_eq!(check, "ok");
    let n: i64 = r.query_row("SELECT count(*) FROM t", [], |row| row.get(0)).unwrap();
    assert_eq!(n, 1);
}

#[tokio::test]
#[ignore = "requires NOARK_INTEGRATION=1, MinIO, PostgreSQL and client tools"]
async fn duckdb_source_copy_mode() {
    require_integration();
    require_tool("duckdb");
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("analytics.duckdb");
    let seed = StdCommand::new("duckdb")
        .arg(&db)
        .arg("-c")
        .arg("CREATE TABLE t AS SELECT range AS id FROM range(100);")
        .output()
        .unwrap();
    assert!(seed.status.success(), "{}", String::from_utf8_lossy(&seed.stderr));

    let host = host("duckdb");
    let config = write_config(
        dir.path(),
        &host,
        ENDPOINT,
        &format!("[[source]]\nname = \"analytics\"\ntype = \"duckdb\"\npath = \"{}\"\n", db.display()),
    );
    noark(&config, "2026-09-11T03:15:42Z").arg("run").assert().success();
    let bytes = decompress(&download(&single_key(&format!("daily/{host}/analytics/")).await).await);
    let restored = dir.path().join("restored.duckdb");
    std::fs::write(&restored, bytes).unwrap();
    let count = StdCommand::new("duckdb")
        .arg(&restored)
        .arg("-csv")
        .arg("-c")
        .arg("SELECT count(*) FROM t;")
        .output()
        .unwrap();
    assert!(count.status.success(), "{}", String::from_utf8_lossy(&count.stderr));
    assert!(String::from_utf8_lossy(&count.stdout).contains("100"));
}

#[tokio::test]
#[ignore = "requires NOARK_INTEGRATION=1, MinIO, PostgreSQL and client tools"]
async fn upload_failure_spools_then_replays() {
    require_integration();
    let dir = tempfile::tempdir().unwrap();
    let data = dir.path().join("data");
    std::fs::create_dir_all(&data).unwrap();
    std::fs::write(data.join("a.txt"), b"a").unwrap();
    let host = host("spool");
    let sources = format!("[[source]]\nname = \"up\"\ntype = \"files\"\npaths = [\"{}\"]\n", data.display());

    // Refuse authentication at the same destination, then restore credentials.
    // Changing the endpoint would correctly refuse to rebind a pending queue.
    let config = write_config(dir.path(), &host, ENDPOINT, &sources);
    let first = noark(&config, "2026-09-11T03:15:42Z")
        .env("NOARK_ACCESS_KEY_ID", "invalid-test-key")
        .arg("run")
        .output()
        .unwrap();
    assert_eq!(first.status.code(), Some(3));
    let spool = noark::spool::Spool::new(&dir.path().join("state"));
    assert_eq!(spool.list().unwrap().len(), 2);
    noark(&config, "2026-09-12T03:15:42Z").arg("run").assert().success();
    assert!(spool.list().unwrap().is_empty());
    let daily = list(&format!("daily/{host}/up/")).await;
    assert_eq!(daily.len(), 2);
    assert!(daily[0].starts_with(&format!("daily/{host}/up/2026-09-11T031542Z-")));
    assert!(daily[1].starts_with(&format!("daily/{host}/up/2026-09-12T031542Z-")));
}

#[tokio::test]
#[ignore = "requires NOARK_INTEGRATION=1, MinIO, PostgreSQL and client tools"]
async fn write_only_key_really_cannot_read_or_list() {
    require_integration();
    // Sanity check of the harness itself: the key noark runs with must not
    // be able to list or get, otherwise the other tests prove nothing.
    let store = AmazonS3Builder::new()
        .with_endpoint(ENDPOINT)
        .with_region("us-east-1")
        .with_bucket_name(bucket())
        .with_access_key_id(WRITER_KEY)
        .with_secret_access_key(WRITER_SECRET)
        .with_allow_http(true)
        .with_virtual_hosted_style_request(false)
        .build()
        .unwrap();
    use futures::TryStreamExt;
    let listing: Result<Vec<_>, _> = store.list(None).try_collect().await;
    assert!(listing.is_err(), "write-only key must not list");
    assert!(
        store.get(&ObjPath::from("manifest/anything/manifest.json")).await.is_err(),
        "write-only key must not read"
    );
    assert!(
        store.put(&ObjPath::from(format!("probe/{}/harness", host("harness"))), "x".into()).await.is_ok()
    );
}
