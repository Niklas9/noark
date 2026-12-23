//! Fixtures shaped like the writer's real output, shared by unit tests.

use std::path::Path;

use jiff::Timestamp;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};

pub const SUFFIX: &str = "0123456789abcdef0123456789abcdef";

pub fn ts(s: &str) -> Timestamp {
    s.parse().unwrap()
}

pub fn run_id(stamp: &str) -> String {
    format!("{stamp}-{SUFFIX}")
}

pub fn sha256(bytes: &[u8]) -> String {
    hex::encode(Sha256::digest(bytes))
}

/// A zstd frame with the content checksum the writer enables.
pub fn zstd(raw: &[u8]) -> Vec<u8> {
    let mut encoder = zstd::Encoder::new(Vec::new(), 3).unwrap();
    encoder.include_checksum(true).unwrap();
    std::io::Write::write_all(&mut encoder, raw).unwrap();
    encoder.finish().unwrap()
}

/// One post-quantum identity per test process; archives default to it.
pub fn identity() -> &'static age::pq::Identity {
    static IDENTITY: std::sync::OnceLock<age::pq::Identity> = std::sync::OnceLock::new();
    IDENTITY.get_or_init(age::pq::Identity::generate)
}

/// [`identity`] as loaded identities.
pub fn identities() -> crate::decode::Identities {
    crate::decode::Identities::of(identity())
}

pub fn age_encrypt(bytes: &[u8], recipient: &age::pq::Recipient) -> Vec<u8> {
    let encryptor =
        age::Encryptor::with_recipients(std::iter::once(recipient as &dyn age::Recipient)).unwrap();
    let mut out = Vec::new();
    let mut writer = encryptor.wrap_output(&mut out).unwrap();
    std::io::Write::write_all(&mut writer, bytes).unwrap();
    writer.finish().unwrap();
    out
}

/// A private identity file as the operator would keep it.
pub fn identity_file(dir: &Path, identity: &age::pq::Identity) -> std::path::PathBuf {
    use age::secrecy::ExposeSecret;
    use std::os::unix::fs::PermissionsExt;
    let path = dir.join("identity.txt");
    std::fs::write(&path, format!("# test identity\n{}\n", identity.to_string().expose_secret())).unwrap();
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
    path
}

pub struct Produced {
    pub run_id: String,
    pub source: String,
    pub raw: Vec<u8>,
    pub stored: Vec<u8>,
    pub encrypted: bool,
    pub captured_at: Timestamp,
    /// The raw format's suffix before `.zst`.
    pub format: &'static str,
}

impl Produced {
    /// What noark writes: zstd, age-encrypted to the test [`identity`].
    pub fn new(run_id: &str, source: &str, raw: &[u8], captured_at: &str) -> Self {
        Self::encrypted(run_id, source, raw, captured_at, &identity().to_public())
    }

    /// Plain zstd, as no current noark writes: only for refusal tests.
    pub fn plain(run_id: &str, source: &str, raw: &[u8], captured_at: &str) -> Self {
        Self {
            run_id: run_id.into(),
            source: source.into(),
            raw: raw.to_vec(),
            stored: zstd(raw),
            encrypted: false,
            captured_at: ts(captured_at),
            format: "pgdump",
        }
    }

    pub fn encrypted(
        run_id: &str,
        source: &str,
        raw: &[u8],
        captured_at: &str,
        to: &age::pq::Recipient,
    ) -> Self {
        Self {
            run_id: run_id.into(),
            source: source.into(),
            raw: raw.to_vec(),
            stored: age_encrypt(&zstd(raw), to),
            encrypted: true,
            captured_at: ts(captured_at),
            format: "pgdump",
        }
    }

    pub fn extension(&self) -> String {
        format!("{}.zst{}", self.format, if self.encrypted { ".age" } else { "" })
    }

    pub fn key(&self, tier: &str, host: &str) -> String {
        format!("{tier}/{host}/{}/{}.{}", self.source, self.run_id, self.extension())
    }

    pub fn descriptor(&self, host: &str) -> Value {
        json!({
            "artifact_id": format!("{}/{}", self.run_id, self.source),
            "run_id": self.run_id,
            "host": host,
            "source": self.source,
            "source_type": "postgres",
            "captured_at": self.captured_at,
            "bytes_uncompressed": self.raw.len(),
            "bytes_compressed": zstd(&self.raw).len(),
            "bytes_stored": self.stored.len(),
            "compression": {"method": "zstd", "level": 3},
            "encrypted": self.encrypted,
            "encryption": if self.encrypted { json!({"method": "age", "recipients": ["a".repeat(64)]}) } else { Value::Null },
            "sha256": sha256(&self.stored),
            "tool": "pg_dump (PostgreSQL) 16.4",
            "extension": self.extension(),
        })
    }

    /// The writer's object metadata for this artifact.
    pub fn metadata(&self, host: &str) -> Vec<(String, String)> {
        vec![
            ("noark-host".into(), host.into()),
            ("noark-source-name".into(), self.source.clone()),
            ("noark-source-type".into(), "postgres".into()),
            ("noark-sha256".into(), sha256(&self.stored)),
            ("noark-bytes-uncompressed".into(), self.raw.len().to_string()),
            ("noark-bytes-compressed".into(), zstd(&self.raw).len().to_string()),
            ("noark-bytes-stored".into(), self.stored.len().to_string()),
            ("noark-encryption".into(), if self.encrypted { "age" } else { "none" }.into()),
            ("noark-started-at".into(), self.captured_at.to_string()),
        ]
    }
}

/// A schema-v2 report in which every source in `produced` uploaded to `tiers`.
pub fn report_v2(
    host: &str,
    run_id: &str,
    started_at: &str,
    produced: &[&Produced],
    tiers: &[&str],
) -> Value {
    let sources: Vec<Value> = produced
        .iter()
        .map(|p| {
            json!({
                "name": p.source,
                "type": "postgres",
                "status": "uploaded",
                "error": null,
                "tiers": tiers,
                "started_at": p.captured_at,
                "duration_ms": 10,
                "dump_compress_ms": 5,
                "upload_ms": 5,
                "artifact": p.descriptor(host),
                "uploads": tiers.iter().map(|tier| json!({
                    "tier": tier, "key": p.key(tier, host), "status": "ok", "duration_ms": 1, "error": null
                })).collect::<Vec<_>>(),
            })
        })
        .collect();
    json!({
        "schema_version": 2,
        "noark_version": "0.1.0",
        "host": host,
        "run_id": run_id,
        "schedule": "15 3 * * *",
        "schedule_timezone": "UTC",
        "started_at": started_at,
        "finished_at": started_at,
        "duration_ms": 20,
        "work_exit_code": 0,
        "work_outcome": "success",
        "only": [],
        "spool_replay": {"uploaded": 0, "failed": 0, "abandoned": 0, "duration_ms": 0, "quarantined": 0, "events": []},
        "manifest_uploaded": true,
        "sources": sources,
        "incidents": [],
    })
}

pub fn manifest(host: &str, sources: &[(&str, &str)]) -> Value {
    json!({
        "noark_version": "0.1.0",
        "host": host,
        "schedule": "15 3 * * *",
        "schedule_timezone": "UTC",
        "grace": "6h",
        "generated_at": "2026-10-15T03:15:42Z",
        "tiers": {"daily": true, "weekly": "sun", "monthly": 1},
        "sources": sources.iter().map(|(name, kind)| json!({
            "name": name, "type": kind, "key_prefix": format!("daily/{host}/{name}/"), "last_run": null
        })).collect::<Vec<_>>(),
    })
}

/// A complete inventory for host `app1` with source `app-db`; `extra` is appended.
pub fn config_text(dir: &Path, extra: &str) -> String {
    format!(
        r#"
[companion]
ledger = "{ledger}"
scratch_dir = "{scratch}"

[storage]
endpoint = "http://127.0.0.1:9"
region = "us-east-1"
bucket = "backups"
path_style = true

[[host]]
name = "app1"
schedule = "15 3 * * *"
grace = "6h"
weekly = "sun"
monthly = 1

[[host.source]]
name = "app-db"
type = "postgres"
{extra}
"#,
        ledger = dir.join("ledger.sqlite3").display(),
        scratch = dir.join("scratch").display(),
    )
}

pub fn config(dir: &Path, extra: &str) -> crate::config::Config {
    crate::config::Config::from_toml(&config_text(dir, extra)).unwrap()
}

struct Stored {
    bytes: Vec<u8>,
    etag: String,
    version: String,
    last_modified: Timestamp,
    metadata: std::collections::BTreeMap<String, String>,
}

/// A versioned in-memory bucket that can be told to fail selected operations.
#[derive(Default)]
pub struct MemoryBucket {
    objects: std::sync::Mutex<std::collections::BTreeMap<String, Vec<Stored>>>,
    failures: std::sync::Mutex<Vec<(String, &'static str, crate::bucket::ReadError)>>,
    counter: std::sync::atomic::AtomicU64,
    pub gets: std::sync::Mutex<Vec<String>>,
}

impl MemoryBucket {
    /// Put an object uploaded five minutes after the capture its metadata states, as the writer does.
    pub fn put(&self, key: &str, bytes: &[u8], metadata: &[(String, String)]) -> crate::bucket::ObjectInfo {
        let started = metadata.iter().find(|(name, _)| name == "noark-started-at").map(|(_, at)| ts(at));
        let uploaded =
            started.map_or(ts("2026-10-15T03:20:00Z"), |at| at + jiff::SignedDuration::from_mins(5));
        self.put_at(key, bytes, metadata, uploaded)
    }

    /// Put an object whose upload the provider timestamps at `uploaded`.
    pub fn put_at(
        &self,
        key: &str,
        bytes: &[u8],
        metadata: &[(String, String)],
        uploaded: Timestamp,
    ) -> crate::bucket::ObjectInfo {
        let n = self.counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let stored = Stored {
            bytes: bytes.to_vec(),
            etag: format!("\"etag-{n}\""),
            version: format!("v{n}"),
            last_modified: uploaded,
            metadata: metadata.iter().cloned().collect(),
        };
        let info = Self::info(key, &stored);
        self.objects.lock().unwrap().entry(key.into()).or_default().push(stored);
        info
    }

    pub fn put_json(&self, key: &str, value: &Value) {
        self.put(key, &serde_json::to_vec(value).unwrap(), &[]);
    }

    /// Put the stored bytes of `produced` with the writer's metadata under each tier.
    pub fn put_artifact(&self, produced: &Produced, host: &str, tiers: &[&str]) {
        for tier in tiers {
            self.put(&produced.key(tier, host), &produced.stored, &produced.metadata(host));
        }
    }

    pub fn remove(&self, key: &str) {
        self.objects.lock().unwrap().remove(key);
    }

    /// Fail `op` ("list", "head" or "get") for keys or prefixes starting with `matcher`.
    pub fn fail(&self, matcher: &str, op: &'static str, error: crate::bucket::ReadError) {
        self.failures.lock().unwrap().push((matcher.into(), op, error));
    }

    pub fn clear_failures(&self) {
        self.failures.lock().unwrap().clear();
    }

    fn failure(&self, target: &str, op: &str) -> Result<(), crate::bucket::ReadError> {
        match self
            .failures
            .lock()
            .unwrap()
            .iter()
            .find(|(m, o, _)| *o == op && target.starts_with(m.as_str()))
        {
            Some((_, _, error)) => Err(*error),
            None => Ok(()),
        }
    }

    fn info(key: &str, stored: &Stored) -> crate::bucket::ObjectInfo {
        crate::bucket::ObjectInfo {
            key: key.into(),
            size: stored.bytes.len() as u64,
            etag: Some(stored.etag.clone()),
            version: Some(stored.version.clone()),
            last_modified: stored.last_modified,
            metadata: stored.metadata.clone(),
        }
    }
}

#[async_trait::async_trait]
impl crate::bucket::Bucket for MemoryBucket {
    async fn list(&self, prefix: &str) -> Result<Vec<crate::bucket::ObjectInfo>, crate::bucket::ReadError> {
        self.failure(prefix, "list")?;
        Ok(self
            .objects
            .lock()
            .unwrap()
            .iter()
            .filter(|(key, _)| key.starts_with(prefix))
            .map(|(key, versions)| {
                let mut info = Self::info(key, versions.last().unwrap());
                info.metadata.clear(); // Listings carry no user metadata.
                info.version = None;
                info
            })
            .collect())
    }

    async fn head(&self, key: &str) -> Result<crate::bucket::ObjectInfo, crate::bucket::ReadError> {
        self.failure(key, "head")?;
        let objects = self.objects.lock().unwrap();
        let versions = objects.get(key).ok_or(crate::bucket::ReadError::NotFound)?;
        Ok(Self::info(key, versions.last().unwrap()))
    }

    async fn get(
        &self,
        key: &str,
        identity: &crate::bucket::Identity,
    ) -> Result<(crate::bucket::ObjectInfo, crate::bucket::ByteStream), crate::bucket::ReadError> {
        use futures::StreamExt;
        self.failure(key, "get")?;
        self.gets.lock().unwrap().push(key.into());
        let objects = self.objects.lock().unwrap();
        let versions = objects.get(key).ok_or(crate::bucket::ReadError::NotFound)?;
        let stored = match &identity.version {
            Some(version) => {
                versions.iter().find(|s| &s.version == version).ok_or(crate::bucket::ReadError::NotFound)?
            }
            None => versions.last().unwrap(),
        };
        if identity.etag.as_ref().is_some_and(|etag| etag != &stored.etag) {
            return Err(crate::bucket::ReadError::Changed);
        }
        let chunks: Vec<Result<bytes::Bytes, crate::bucket::ReadError>> =
            stored.bytes.chunks(1024).map(|c| Ok(bytes::Bytes::copy_from_slice(c))).collect();
        Ok((Self::info(key, stored), futures::stream::iter(chunks).boxed()))
    }
}

/// Stand-ins for the PostgreSQL server tools. They log their arguments next to
/// themselves and fail when a `fail-<tool>` marker file exists there.
pub fn fake_postgres(dir: &Path) -> std::path::PathBuf {
    let bin = dir.join("bin");
    std::fs::create_dir_all(&bin).unwrap();
    let prelude = "PATH=/usr/bin:/bin\nhere=$(dirname \"$0\")\necho \"$(basename \"$0\") $*\" >> \"$here/calls.log\"\n\
                   [ -e \"$here/fail-$(basename \"$0\")\" ] && exit 1\n[ -e \"$here/slow-$(basename \"$0\")\" ] && sleep 30\n";
    let tools = [
        ("initdb", "while [ $# -gt 0 ]; do [ \"$1\" = -D ] && mkdir -p \"$2\"; shift; done"),
        (
            "postgres",
            "[ \"$1\" = --version ] && { echo 'postgres (PostgreSQL) 16.4'; exit 0; }\n\
             [ -e \"$here/die-postgres\" ] && exit 1\n\
             while [ $# -gt 0 ]; do [ \"$1\" = -k ] && sock=\"$2\"; shift; done\n\
             [ -e \"$here/no-socket\" ] || touch \"$sock/.s.PGSQL.5432\"\n\
             trap 'exit 0' INT TERM\nwhile :; do sleep 1; done",
        ),
        (
            "pg_isready",
            "while [ $# -gt 0 ]; do [ \"$1\" = -h ] && sock=\"$2\"; shift; done\ntest -e \"$sock/.s.PGSQL.5432\"",
        ),
        ("createdb", "exit 0"),
        (
            "pg_restore",
            "for a in \"$@\"; do dump=\"$a\"; done\nhead -c 5 \"$dump\" | grep -q PGDMP || exit 1\n\
             [ \"$1\" = --list ] && [ -e \"$here/huge-toc\" ] && { head -c 17000000 /dev/zero | tr '\\0' x; exit 0; }\n\
             [ \"$1\" = --list ] && printf ';\\n; Archive created\\n;\\n3; 3079 16385 EXTENSION - pgcrypto \\n\
             4; 0 0 COMMENT - EXTENSION pgcrypto \\n215; 1259 16390 TABLE public customers fixture\\n'\nexit 0",
        ),
        (
            "psql",
            "while [ $# -gt 0 ]; do [ \"$1\" = -c ] && sql=\"$2\"; shift; done\n\
             case \"$sql\" in CREATE\\ ROLE*) exit 0;; esac\n\
             [ -e \"$here/fail-query\" ] && exit 1\n\
             case \"$sql\" in *count*) echo 3;; *wrong*) echo unexpected-value;; *) echo t;; esac",
        ),
    ];
    for (name, body) in tools {
        let path = bin.join(name);
        std::fs::write(&path, format!("#!/bin/sh\n{prelude}{body}\n")).unwrap();
        std::fs::set_permissions(
            &path,
            <std::fs::Permissions as std::os::unix::fs::PermissionsExt>::from_mode(0o755),
        )
        .unwrap();
    }
    bin
}
