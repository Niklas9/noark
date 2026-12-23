# noark — implementation plan

You are building **noark**, a small open-source backup client written in Rust. Read this whole document before writing any code. Ask before deviating from the principles in section 2; everything else is guidance you may improve on.

Repository: `/home/niklas9/repos/noark`
License: MIT
Author's background: fluent in Python/Linux, learning Rust with this project. Prefer clear, idiomatic Rust over clever Rust. Explain non-obvious ownership/async choices in short code comments where they occur.

---

## 1. What noark is

A single static binary that runs from cron on an application VM, dumps one or more data sources (PostgreSQL, SQLite, DuckDB, plain files/directories), compresses them, and uploads them to an S3-compatible bucket (Scaleway Object Storage first, but any S3-compatible endpoint must work).

Retention is **not** done by noark. It is delegated to bucket lifecycle rules, which noark makes possible by writing every backup under a tier prefix (`daily/`, `weekly/`, `monthly/`) that each carries its own expiry rule in the bucket.

Monitoring is **not** done by noark either. It will be done by a separate, future "observer" (a cron-triggered serverless function on another provider). noark's only obligation towards it is to upload a machine-readable manifest describing what it backs up and how often, so the observer knows what to expect.

The name is a pun on Noah's ark + archive. It collides with the Norwegian archive standard (Noark); the author knows and accepts this. Never mention the standard in the README beyond a one-line "not affiliated" note.

## 2. Non-negotiable principles

1. **The client can only add.** noark never calls ListObjects, GetObject, DeleteObject, CopyObject, or any bucket-level API. It only does PutObject / multipart upload (and AbortMultipartUpload on its own failed upload). The IAM key it runs with should be write-only, and the test suite must prove noark works with such a key. Do not add "convenience" features that need read or list rights; those belong in a future `restore` tool with separate credentials.
2. **No central server, no daemon.** One process per cron invocation. No long-running state beyond a small local state file and a spool directory.
3. **Single static binary.** Cross-compiled with musl for `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`. External tools (`pg_dump`, `duckdb`) are invoked when they must be, but SQLite and file sources must work with no external tools installed.
4. **Stream, don't stage.** Wherever a source can be streamed (pg_dump stdout, tar of files), pipe source → zstd → sha256 → multipart upload without writing a temp file. Temp files are allowed only when the source requires one (SQLite online backup, DuckDB export).
5. **Boring failure behaviour.** Every failure is logged with context and results in a non-zero exit code. A failed upload is spooled to disk and retried on the next run. Overlapping runs are prevented with a lock file.
6. **Secrets never touch the config file or logs.** Credentials come from environment variables or a 0600 credentials file referenced by path.

## 3. Tech stack

- Rust, edition 2024, latest stable toolchain; set `rust-version` in Cargo.toml.
- Async runtime: `tokio` (multi-thread, `process`, `fs`, `io-util` features). The upload path is async; source dumping uses `tokio::process`.
- CLI: `clap` with derive.
- Config: TOML via `toml` + `serde`. (Not YAML: the maintained YAML crates situation in Rust is messy; TOML is the Rust convention and just as readable.)
- S3: `object_store` crate with the `aws` feature (from the Apache Arrow project). It supports custom endpoints, path-style addressing, multipart uploads via `put_multipart`, and object metadata. Configure with `AmazonS3Builder`. If during Phase 1 you find `object_store` cannot set `Content-MD5` / checksum headers required by Object Lock buckets, switch to `aws-sdk-s3` with a custom endpoint and note the reason in `docs/decisions.md`. Whichever you pick, wrap it behind a small `Storage` trait so the choice is local to one module.
- Compression: `zstd` crate, streaming encoder, level configurable (default 3).
- Hashing: `sha2` (SHA-256 of the *uploaded* bytes, i.e. after compression).
- Tar for file sources: `tar` crate.
- SQLite: `rusqlite` with the `bundled` feature, using its online `Backup` API (no `sqlite3` CLI needed).
- DuckDB: invoke the `duckdb` CLI. Do **not** add the `duckdb` Rust crate in v1 (very long compile, large binary).
- Time: `jiff`. All timestamps in object keys are UTC.
- Errors: `anyhow` at the binary boundary, `thiserror` for typed errors inside modules.
- Logging: `tracing` + `tracing-subscriber` (human format by default, `--log-format json` option). Never log credentials, DSNs with passwords, or full environment.
- Retries: `backon` (or a small hand-rolled exponential backoff; keep it simple).
- Locking: `fs4` or `rustix` flock on a lock file.
- Globs: `globset` / `walkdir` for file sources.
- Tests: `assert_cmd`, `predicates`, `tempfile`, `wiremock` if useful for unit-level S3 tests; integration tests run against a local MinIO started by `docker compose` (see section 12).

Add `deny.toml` (`cargo deny`) with licence allow-list and advisory checks from day one.

## 4. Repository layout

```
noark/
├── Cargo.toml
├── deny.toml
├── rust-toolchain.toml
├── README.md
├── docs/
│   ├── bucket-setup.md        # IAM policy, versioning, Object Lock, lifecycle rules (Scaleway + generic S3)
│   ├── config.md              # full config reference
│   ├── manifest.md            # manifest schema for the future observer
│   ├── restore.md             # manual restore instructions per source type
│   └── decisions.md           # ADR-style log of choices made during implementation
├── examples/
│   ├── noark.toml             # annotated example config
│   ├── lifecycle-scaleway.json
│   └── crontab.txt
├── src/
│   ├── main.rs                # parse CLI, init tracing, dispatch
│   ├── cli.rs                 # clap definitions
│   ├── config.rs              # TOML schema + validation
│   ├── credentials.rs         # env / credentials-file loading
│   ├── clock.rs               # `Clock` trait so tier logic is testable
│   ├── tier.rs                # daily/weekly/monthly decision + object key naming
│   ├── state.rs               # local state file (last weekly/monthly upload per source)
│   ├── lock.rs                # single-instance lock
│   ├── pipeline.rs            # source → zstd → sha256 → upload orchestration
│   ├── storage/
│   │   ├── mod.rs             # `Storage` trait: put_stream(key, metadata, reader)
│   │   └── s3.rs              # object_store implementation
│   ├── sources/
│   │   ├── mod.rs             # `Source` trait
│   │   ├── postgres.rs
│   │   ├── sqlite.rs
│   │   ├── duckdb.rs
│   │   └── files.rs
│   ├── spool.rs               # persist failed uploads, replay on next run
│   ├── manifest.rs            # build + upload manifest.json
│   └── commands/
│       ├── run.rs
│       ├── check.rs
│       └── manifest.rs
├── tests/
│   ├── cli.rs                 # assert_cmd smoke tests
│   ├── tier.rs
│   └── integration/           # MinIO + Postgres, gated by NOARK_INTEGRATION=1
├── docker-compose.test.yml
└── .github/workflows/
    ├── ci.yml                 # fmt, clippy -D warnings, test, cargo deny
    └── release.yml            # cargo-zigbuild musl builds, GitHub release with checksums
```

## 5. Configuration

Default path `/etc/noark/noark.toml`, overridable with `--config`. Example:

```toml
[noark]
# Identifies this machine in object keys and the manifest. Defaults to hostname.
host = "app1"
# Cron expression this config is scheduled with. Informational: noark does not
# schedule itself, but the observer needs this to know when to expect backups.
schedule = "15 03 * * *"
# Grace period the observer should allow after the expected time.
grace = "6h"
state_dir = "/var/lib/noark"      # state file + spool
temp_dir = "/var/tmp/noark"       # temp files for sqlite/duckdb sources
zstd_level = 3
upload_timeout = "30m"

[storage]
endpoint = "https://s3.fr-par.scw.cloud"
region = "fr-par"
bucket = "acme-backups"
# Credentials are NOT here. See docs/config.md:
#   NOARK_ACCESS_KEY_ID / NOARK_SECRET_ACCESS_KEY, or
#   credentials_file = "/etc/noark/credentials"   (0600, KEY=VALUE lines)
path_style = false

[tiers]
daily = true
weekly = "sun"        # weekday, or false
monthly = 1           # day of month, or false

[[source]]
name = "app-db"
type = "postgres"
# Connection via libpq conventions: use a DSN without password and rely on
# ~/.pgpass or PGPASSWORD in the environment. Never put a password here.
dsn = "postgresql://noark@localhost:5432/app"
pg_dump = "pg_dump"    # optional path override
extra_args = ["--no-owner"]

[[source]]
name = "cache-db"
type = "sqlite"
path = "/srv/app/cache.sqlite"

[[source]]
name = "analytics"
type = "duckdb"
path = "/srv/app/analytics.duckdb"
duckdb = "duckdb"      # optional path override
mode = "copy"          # "copy" (ATTACH read-only + COPY FROM DATABASE) or "filecopy"

[[source]]
name = "uploads"
type = "files"
paths = ["/srv/app/uploads", "/var/log/app/*.log"]
exclude = ["**/*.tmp"]
```

Validation rules (implemented in `config.rs`, run by `noark check` and at the start of `noark run`):
- `name` unique, matches `^[a-z0-9][a-z0-9-]{0,63}$`.
- Postgres DSN must not contain a password; error if it does.
- Referenced paths must exist (files: at least one path must match).
- `schedule` must parse as a cron expression (use the `cron` crate for validation only).

## 6. Object key scheme and tiers

```
{tier}/{host}/{source}/{YYYY-MM-DDTHHMMSSZ}.{ext}
manifest/{host}/manifest.json
probe/{host}/{YYYY-MM-DDTHHMMSSZ}          # written by `noark check`
```

Extensions: `pgdump.zst` (pg_dump custom format), `sqlite.zst`, `duckdb.zst`, `tar.zst`.

Tier logic (`tier.rs`, pure function of `(config, clock, state)` so it is unit-testable):
- Every run uploads to `daily/`.
- If `weekly` is configured and the state file shows no weekly upload for this source in the current ISO week, also upload to `weekly/`.
- If `monthly` is configured and the state file shows no monthly upload for this source in the current month, also upload to `monthly/`.
- The "due" check uses the state file rather than the calendar day, so a cron run that misses the 1st still produces a monthly backup on the next successful run.
- Extra tiers are produced by uploading the same bytes again (a second PUT). Do not use CopyObject (needs read rights). Stream once to a temp file only if the source cannot be re-run cheaply; otherwise re-run the pipeline. Simplest correct approach for v1: run the pipeline once into a spooled temp file, then PUT that file to each due tier, then delete the temp file.
- State is updated only after all due tiers uploaded successfully.

Object metadata on every PUT (`x-amz-meta-*`):
- `noark-version`, `noark-source-type`, `noark-source-name`, `noark-host`
- `noark-sha256` (of uploaded bytes), `noark-bytes-uncompressed`
- `noark-tool` (e.g. `pg_dump 16.3`), captured from `--version` where available

Retention is then a matter of bucket lifecycle rules per prefix, e.g. `daily/` → expire 7 days, `weekly/` → 35 days, `monthly/` → 365 days (and optionally transition `monthly/` to Glacier after 30 days). Document this in `docs/bucket-setup.md` with both a Scaleway console walkthrough and an `aws s3api put-bucket-lifecycle-configuration` JSON example (`examples/lifecycle-scaleway.json`).

## 7. Source implementations

Common trait:

```rust
#[async_trait]
pub trait Source {
    fn name(&self) -> &str;
    fn kind(&self) -> SourceKind;
    fn extension(&self) -> &'static str;
    /// Verify prerequisites (tool on PATH, file exists/readable, can connect). Used by `noark check`.
    async fn preflight(&self) -> Result<PreflightReport, SourceError>;
    /// Produce the raw (uncompressed) backup bytes as an async reader.
    async fn open(&self, ctx: &RunContext) -> Result<Box<dyn AsyncRead + Send + Unpin>, SourceError>;
}
```

**Postgres** (`postgres.rs`): spawn `pg_dump --format=custom --compress=0 <extra_args> <dsn>` and stream stdout. `--compress=0` because zstd is applied downstream; double-compressing is wasted CPU. Capture stderr into the error on non-zero exit. Enforce `upload_timeout` on the whole pipeline. Preflight: `pg_dump --version`, and `pg_dump --schema-only` against the DSN with output discarded (cheap connectivity test), or `psql -c 'select 1'` if available.

**SQLite** (`sqlite.rs`): open the source read-only with `rusqlite`, open a temp destination file, run `rusqlite::backup::Backup` to completion (with small page steps and a sleep between steps so a busy app database is not blocked), then stream the temp file. This is the documented safe way to copy a live SQLite database; never copy the file bytes directly. Preflight: open read-only and `PRAGMA quick_check` (make `quick_check` optional via config since it can be slow on large DBs).

**DuckDB** (`duckdb.rs`): DuckDB is single-writer; if the app holds a write connection, a second process cannot attach read-write, and read-only attach only works if no writer is active. Two modes:
- `mode = "copy"` (default): run `duckdb -c "ATTACH '<src>' AS src (READ_ONLY); ATTACH '<tmp>' AS dst; COPY FROM DATABASE src TO dst;"` and stream `<tmp>`. Fail clearly with an actionable message if the lock cannot be acquired.
- `mode = "filecopy"`: copy the `.duckdb` file and, if present, the `.duckdb.wal` file into a tar stream. Only correct if the app is not writing; document this and support optional `pre_command` / `post_command` hooks (run via `sh -c`) so the operator can pause the app or force a checkpoint.
Preflight: `duckdb --version`, source file exists.

**Files** (`files.rs`): expand `paths` (globs allowed) and `exclude`, walk with `walkdir`, and produce a tar stream with the `tar` crate. Store paths relative to `/` (strip leading slash) so restores are predictable. Follow symlinks: no (store as symlinks). Preserve mtime and mode. Skip unreadable files with a warning rather than failing the whole source, but fail if zero files matched.

## 8. Pipeline

`pipeline.rs` composes: `source.open()` → `zstd::stream::write::Encoder` → SHA-256 tee → temp file (v1) → one `Storage::put_file(key, metadata, path)` per due tier.

Rationale for the temp file in v1: multiple tiers need the same bytes, and multipart upload retry logic is simpler over a seekable file. Keep the pipeline written so that a future `--stream` mode (no temp file, single tier) is easy to add. Temp files live in `temp_dir` and are always removed, including on error (use a guard type with `Drop`).

Multipart upload: use `object_store`'s `put_multipart` with 16 MiB parts, abort on failure. Retry the whole object up to 3 times with exponential backoff (1s, 4s, 16s) on transient errors (5xx, connection reset, timeout). Do not retry on 403 (credentials) or 400 (request shape); fail fast with a message.

## 9. Local state, spool, locking

- `state_dir/state.json`: per source, timestamps of last successful daily/weekly/monthly upload. Written atomically (write temp + rename).
- `state_dir/spool/`: when the upload fails after retries, the compressed temp file is moved here together with a sidecar `.json` containing key(s), metadata, and attempt count. At the start of every run, spooled items are retried first. Items older than 7 days or with more than 10 attempts are logged as abandoned and deleted (they will have expired in the bucket's daily tier anyway). Spool directory size is reported by `noark check`.
- `state_dir/noark.lock`: flock taken for the duration of a run; a second concurrent invocation exits 0 with a warning "another noark run is in progress" (cron-friendly: not an error).

## 10. Manifest (for the future observer)

After every successful run, upload `manifest/{host}/manifest.json`. JSON, not YAML, so the observer (likely a Python worker without extra dependencies) can parse it with the standard library. Schema (also written out in `docs/manifest.md`):

```json
{
  "noark_version": "0.1.0",
  "host": "app1",
  "schedule": "15 03 * * *",
  "grace": "6h",
  "generated_at": "2026-09-11T03:15:42Z",
  "tiers": { "daily": true, "weekly": "sun", "monthly": 1 },
  "sources": [
    {
      "name": "app-db",
      "type": "postgres",
      "key_prefix": "daily/app1/app-db/",
      "last_run": {
        "at": "2026-09-11T03:15:42Z",
        "key": "daily/app1/app-db/2026-09-11T031542Z.pgdump.zst",
        "bytes": 48213344,
        "sha256": "…"
      }
    }
  ]
}
```

The manifest is the one object noark intentionally overwrites; bucket versioning keeps history. The observer (future, out of scope now) will list `manifest/`, read each manifest, then check the newest object under each source's `key_prefix` against `schedule + grace`, and compare sizes against the previous run. Do not build any of that now.

## 11. CLI

```
noark run [--config PATH] [--only NAME]... [--dry-run] [--log-format human|json]
noark check [--config PATH]        # validate config, preflight every source, PUT a probe object
noark manifest [--config PATH]     # print the manifest that would be uploaded
noark version
```

Exit codes: 0 success; 1 config/usage error; 2 one or more sources failed (others may have succeeded, all logged); 3 upload failed and was spooled; 4 lock held by another run is **not** an error (exit 0 with warning).

`--dry-run` runs preflight and prints the keys that would be written and which tiers are due, without dumping or uploading.

`noark check` is what the docs tell people to run once after installation. The probe PUT proves credentials, endpoint, bucket and path-style settings are right without needing list rights.

## 12. Testing

- Unit tests: tier/key logic with a fake `Clock` and in-memory state (cover: first run, second run same day, week rollover, month rollover, missed 1st of month); config parsing and every validation error; spool sidecar round-trip; metadata construction.
- CLI tests with `assert_cmd`: `noark version`, `noark check` with a broken config, `--dry-run` output.
- Integration tests (`NOARK_INTEGRATION=1`, `docker-compose.test.yml` with MinIO and Postgres):
  - Create a MinIO user with a policy allowing **only** `s3:PutObject` and `s3:AbortMultipartUpload` on the bucket. All integration tests run noark with that user. This is the executable proof of principle 1.
  - Postgres source end-to-end: seed data, run noark, download with an admin key, `pg_restore --list` succeeds.
  - SQLite source: create DB, run noark while a writer holds an open transaction, restored copy passes `PRAGMA integrity_check`.
  - Files source: tar contents match expected paths; excludes honoured.
  - Tier behaviour across two runs with the clock injected via `NOARK_FAKE_NOW` (test-only env var, ignored unless built with `cfg(test)` or a `test-clock` feature).
  - Upload failure → spool → replay on next run (point the endpoint at a closed port for run 1).
- CI (`ci.yml`): `cargo fmt --check`, `cargo clippy --all-targets -- -D warnings`, `cargo test`, `cargo deny check`. Integration job with docker services.

The author does not review generated code line by line, so the quality gates above are the review. Keep clippy clean and tests meaningful rather than numerous.

## 13. Build and release

- `rust-toolchain.toml` pinned to stable.
- Release workflow: `cargo-zigbuild` for `x86_64-unknown-linux-musl` and `aarch64-unknown-linux-musl`, `strip`, upload tarballs + `SHA256SUMS` to a GitHub release on tag `v*`. Consider `cargo-dist` if it reduces the workflow to less than what a hand-written one costs; otherwise hand-write.
- `rusqlite` bundled + musl compiles fine with zig; if it does not, document the fix in `docs/decisions.md`.
- Install docs: download binary to `/usr/local/bin/noark`, create `/etc/noark/noark.toml` and `/etc/noark/credentials` (0600, owned by the user that runs cron), `mkdir -p /var/lib/noark /var/tmp/noark`, run `noark check`, add the crontab line from `examples/crontab.txt`:
  `15 3 * * * /usr/local/bin/noark run --config /etc/noark/noark.toml >> /var/log/noark.log 2>&1`
- A FreeBSD build target is a nice-to-have later; do not spend time on it now, but avoid Linux-only crates where a portable one exists.

## 14. Documentation to write

- `README.md`: what it is, the write-only guarantee as the headline, 10-line quick start, "not affiliated with the Norwegian Noark standard" footnote.
- `docs/bucket-setup.md`: Scaleway IAM application with write-only permission set; bucket versioning; Object Lock with a default retention (explain compliance vs governance); lifecycle rules per tier prefix plus expiry of noncurrent versions and abort of incomplete multipart uploads; equivalent generic S3/MinIO policy JSON.
- `docs/restore.md`: per source type, the exact commands to restore from a downloaded object (`zstd -d`, `pg_restore`, copying the SQLite file, `ATTACH` for DuckDB, `tar -x`). This is the only restore story in v1 and must be correct and tested manually once.
- `docs/config.md`, `docs/manifest.md`, `docs/decisions.md` as described above.

## 15. Phases and definition of done

Work in this order. Each phase ends with CI green, docs updated for what was built, and a short summary of decisions appended to `docs/decisions.md`. Commit with conventional commit messages; one phase can be several commits.

**Phase 0 — Scaffold.** Cargo project, module skeleton with `todo!()` bodies, clap CLI with `version`, tracing setup, `deny.toml`, `ci.yml`, README stub. `cargo clippy -D warnings` clean.

**Phase 1 — Config, storage, files source.** `config.rs` with validation and tests; credentials loading; `Storage` trait + `object_store` S3 implementation with multipart + retries; `files` source with tar streaming; `pipeline.rs`; `noark run` uploading a `daily/` object end-to-end against MinIO with the write-only policy; `noark check` with probe PUT. Integration test harness in place.

**Phase 2 — Postgres source.** `pg_dump` streaming, preflight, stderr capture, timeout, integration test with `pg_restore --list`.

**Phase 3 — SQLite source.** `rusqlite` online backup to temp file, preflight, integration test with a concurrent writer.

**Phase 4 — DuckDB source.** Both modes, hooks, preflight. Integration test with the `duckdb` CLI installed in the CI image (skip with a clear message if not present).

**Phase 5 — Tiers, state, spool, lock.** `tier.rs` with fake clock tests; state file; multi-tier upload; spool + replay; flock; exit codes finalised; `--dry-run` and `--only`.

**Phase 6 — Manifest and docs.** `manifest.rs` + `noark manifest`; write all docs in section 14; `examples/` complete; manual restore test of each source type recorded in `docs/restore.md`.

**Phase 7 — Release.** `release.yml`, musl builds for both architectures verified to run on a clean Debian container, `v0.1.0` tag.

## 16. Explicitly out of scope for v1

- The observer / notifications (future project; only the manifest is built now).
- Restore command (would require read credentials; later, as a separate subcommand or binary with its own key).
- Client-side encryption (candidate for v0.2 using `age`; design the pipeline so an encryption stage can slot in between zstd and sha256).
- Deduplication, incremental backups, PITR/WAL shipping. The README lists these as out of scope.
- MySQL/MongoDB or any other engine.
- Windows and macOS builds.

## 17. Open questions to resolve during Phase 1 (record answers in docs/decisions.md)

1. Does `object_store` send checksums acceptable to a bucket with Object Lock enabled (Scaleway requires `Content-MD5` or a `x-amz-checksum-*` header on PUT in that case)? If not, switch to `aws-sdk-s3`.
2. Does Scaleway's write-only permission set (`ObjectStorageObjectsWrite`) also cover `AbortMultipartUpload`? If not, document that failed multipart uploads will be cleaned up by the lifecycle rule's abort-incomplete-multipart setting instead.
3. Does `rusqlite` bundled cross-compile cleanly with `cargo-zigbuild` to musl on both targets?

Start with Phase 0. Before writing code, print a short summary of how you intend to structure `Cargo.toml` dependencies and the `Storage`/`Source` traits, then proceed.
