//! Independent age-format interoperability. Run with a reference age CLI that
//! supports post-quantum keys (age 1.3 or later) on PATH:
//! cargo test --test encryption -- --ignored. No server is required.

use std::io::Write;
use std::path::Path;
use std::time::Duration;

use age::secrecy::ExposeSecret;
use noark::clock::FixedClock;
use noark::config::Config;
use noark::storage::MemoryStorage;
use sha2::{Digest, Sha256};

fn age_decrypt(identity: &Path, artifact: &Path) -> std::process::Output {
    let tool = std::env::var_os("NOARK_AGE_BIN").unwrap_or_else(|| "age".into());
    assert_cmd::Command::new(tool)
        .args(["--decrypt", "--identity"])
        .arg(identity)
        .arg(artifact)
        .timeout(Duration::from_secs(30))
        .output()
        .expect("reference age CLI must be installed for this opted-in test")
}

#[tokio::test]
#[ignore = "requires the reference age CLI, 1.3 or later (NOARK_AGE_BIN or PATH)"]
async fn reference_age_decrypts_backups_and_rejects_wrong_keys_and_corruption() {
    let dir = tempfile::tempdir().unwrap();
    let db = dir.path().join("source.sqlite");
    let connection = rusqlite::Connection::open(&db).unwrap();
    connection
        .execute_batch(
            "CREATE TABLE t(id INTEGER PRIMARY KEY, v TEXT); INSERT INTO t VALUES (1, 'åäö'), (2, NULL);",
        )
        .unwrap();
    drop(connection);
    let identities: Vec<_> = (0..2).map(|_| age::pq::Identity::generate()).collect();
    let recipients: Vec<_> = identities.iter().map(|i| i.to_public().to_string()).collect();
    let config = Config::from_toml(&format!(
        r#"
[noark]
host = "interop"
schedule = "0 3 * * *"
state_dir = "{state}"
temp_dir = "{temp}"
[storage]
endpoint = "http://127.0.0.1:1"
region = "test"
bucket = "test"
[encryption]
recipients = ["{first}", "{second}"]
[[source]]
name = "db"
type = "sqlite"
path = "{db}"
"#,
        state = dir.path().join("state").display(),
        temp = dir.path().join("temp").display(),
        db = db.display(),
        first = recipients[0],
        second = recipients[1]
    ))
    .unwrap();
    let storage = MemoryStorage::new();
    let clock = FixedClock("2026-10-15T12:00:00Z".parse().unwrap());
    noark::commands::run::run(&config, &[], &clock, &storage).await.unwrap();
    let object = storage.objects().into_iter().find(|o| o.key.ends_with(".sqlite.zst.age")).unwrap();
    assert_eq!(object.metadata.get("noark-sha256").unwrap(), hex::encode(Sha256::digest(&object.bytes)));
    let artifact = dir.path().join("backup.age");
    std::fs::write(&artifact, &object.bytes).unwrap();
    let mut identity_file = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    for identity in &identities {
        identity_file.as_file_mut().set_len(0).unwrap();
        use std::io::{Seek, SeekFrom};
        identity_file.as_file_mut().seek(SeekFrom::Start(0)).unwrap();
        writeln!(identity_file, "{}", identity.to_string().expose_secret()).unwrap();
        identity_file.flush().unwrap();
        let output = age_decrypt(identity_file.path(), &artifact);
        assert!(output.status.success(), "reference age decryption failed");
        let restored = dir.path().join("restored.sqlite");
        std::fs::write(&restored, zstd::decode_all(&output.stdout[..]).unwrap()).unwrap();
        let restored = rusqlite::Connection::open(&restored).unwrap();
        let rows: Vec<(i64, Option<String>)> = restored
            .prepare("SELECT id, v FROM t ORDER BY id")
            .unwrap()
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))
            .unwrap()
            .collect::<Result<_, _>>()
            .unwrap();
        assert!(rows == vec![(1, Some("åäö".into())), (2, None)], "restored data differs");
    }
    // Same independent decryptor must reject a changed header, changed payload,
    // truncation and a completely unrelated recipient.
    for offset in [0, object.bytes.len() - 1] {
        let mut corrupt = object.bytes.clone();
        corrupt[offset] ^= 1;
        std::fs::write(&artifact, corrupt).unwrap();
        assert!(!age_decrypt(identity_file.path(), &artifact).status.success());
    }
    std::fs::write(&artifact, &object.bytes[..object.bytes.len() - 1]).unwrap();
    assert!(!age_decrypt(identity_file.path(), &artifact).status.success());
    let mut unrelated = tempfile::NamedTempFile::new_in(dir.path()).unwrap();
    writeln!(unrelated, "{}", age::pq::Identity::generate().to_string().expose_secret()).unwrap();
    unrelated.flush().unwrap();
    std::fs::write(&artifact, &object.bytes).unwrap();
    assert!(!age_decrypt(unrelated.path(), &artifact).status.success());
}
