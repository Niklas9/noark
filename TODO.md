# TODO

Planned improvements, roughly in priority order within each section. The first
target is one job done well: **PostgreSQL to Scaleway Object Storage**.
Anything that does not serve "simple, add-only, verifiable from outside" goes
under [Not planned](#not-planned) rather than here.

## Before 0.1.0

- [ ] Push to GitHub and get CI green. The MinIO + Postgres integration tests
      (`tests/integration`) have never run; Docker does not exist on the
      development machine. `shellcheck` and the `install.sh` test
      (`tests/install`) have run there, but not in CI.
- [ ] Follow `docs/getting-started.md` once against a real Scaleway bucket and
      fix whatever differs. The Scaleway steps were written from their
      documentation, not executed.
- [ ] Upload one artifact larger than 16 GiB to Scaleway, to exercise the
      part-size scaling for their 1000-part limit (`docs/decisions.md` §15).
- [x] Mark the Docker-dependent integration tests `#[ignore]` instead of
      returning early, so a plain `cargo test` reports them as ignored rather
      than passed.
- [ ] Before tagging: make the repository public (attestations need it) and
      add the ML-DSA-65 release key (the whole PEM file) as the
      `MLDSA_SECRET_KEY` secret of the `release` environment, limited to `v*`
      tags (`docs/decisions.md` §28 and §33). Delete a `MINISIGN_SECRET_KEY`
      secret if one was added: nothing uses it since §34.
- [ ] Tag `v0.1.0`; check that the release workflow publishes the four musl
      tarballs (noark and noark-recovery, each for x86_64 and aarch64),
      `SHA256SUMS`, `SHA256SUMS.mldsa65` and the attestations, and that
      `install.sh` (also with `NOARK_PROGRAM=noark-recovery`) and the README's
      verification commands work against them.
- [ ] Record one manual restore per source type in `docs/restore.md`.

## Security

- [x] **Client-side encryption implementation.** Embedded age X25519 encryption,
      public recipients, ciphertext metadata/reporting, replay preservation and
      recovery/rotation documentation. Independent age CLI + SQLite recovery
      passed on Linux aarch64; see `docs/encryption.md`.
- [x] **Post-quantum only.** Every artifact is mandatory age ML-KEM-768 +
      X25519 (`age1pq1…`); classical age code is compiled out of both programs;
      TLS prefers X25519MLKEM768; releases also carry an ML-DSA-65 signature.
      See `docs/decisions.md` §32–33.
- [ ] Run `cargo test --test encryption -- --ignored` with the reference age
      1.3 or later against post-quantum archives (not yet run).
- [ ] Run the encrypted PostgreSQL/MinIO restore drill and native BSD CI jobs;
      record real-provider recovery evidence before release.
- [ ] Per-object Object Lock retention: send `x-amz-object-lock-retain-until-date`
      per tier (7 days for `daily/`, 365 for `monthly/`) instead of relying on
      one bucket-wide default that is either too short for monthly or too
      expensive for daily. Find out first whether Scaleway's
      `ObjectStorageObjectsWrite` permits setting retention on PUT.
- [ ] Document key rotation: new application key, swap the credentials file,
      revoke the old key. No code needed.

## Sources

- [ ] **SQLite and DuckDB: verify end to end.** Both sources are implemented
      and unit-tested (SQLite through the online backup API, DuckDB through
      the `duckdb` CLI or file copy), but like everything else they have not
      yet run against real services in CI, and nobody has restored one. Until
      that is done, treat them as experimental and PostgreSQL as the supported
      path.
- [ ] PostgreSQL globals. `pg_dump` of one database does not contain roles or
      tablespaces, so a restore onto a fresh server fails on missing owners.
      Option `globals = true`: also upload `pg_dumpall --globals-only`
      (needs a role allowed to read `pg_authid`, or `--no-role-passwords`).
- [ ] PostgreSQL: back up every database of a cluster without listing each
      (`databases = "all"`, discovered with one query at run time).
- [x] Multi-threaded zstd (`zstd_threads`) for large dumps. No speedup has
      been measured yet.

## Robustness

- [x] Free-space preflight: disk admission before each source and bounded
      artifact writes (`[disk]`, `spool.max_bytes`; plan 04).
- [ ] Size-anomaly signal: put the previous run's `bytes_compressed` and the
      change ratio into the run report, so "today's dump is 3% of
      yesterday's" is visible without the observer keeping history. Report
      only; never block an upload on it.
- [x] Two runs within the same second produced the same object key. Run IDs
      now add 128 random bits to the timestamp (plan 03).
- [ ] Stream multipart uploads straight from the pipeline to avoid the temp
      file for large dumps. Conflicts with the spool, which needs a file;
      only worth it if temp space becomes a real constraint.

## Operability

- [x] `noark status`: last run, spool contents and due tiers from local state
      only (plan 03).
- [x] systemd service and timer examples with `Persistent=true`, sandboxing
      and resource controls (`examples/systemd/`).
- [ ] `noark lifecycle`: print the bucket lifecycle JSON generated from
      retention values in the config, for an admin to apply. Retention would
      then be declared in one place while still being enforced by the bucket.
- [x] The reference observer, as the separate Rust companion `noark-recovery`
      (catalogue, health, verification, drills, guided recovery), in
      `recovery/` since 2026-11-06. Its real-provider and real-PostgreSQL
      exercises are still to be run.
- [ ] End-to-end test of writer and reader: the real `noark` binary uploads
      to an S3 endpoint and `noark-recovery` scans, checks, verifies and
      prepares from the same bucket. Each program's tests use only their own
      mocks, so nothing yet shows that the reader understands what the writer
      actually writes (`docs/decisions.md` §30).
- [x] Upload bandwidth limit (`storage.upload_bandwidth`), paced at the request
      body across all uploads of a run, including retries and replay.
- [ ] Packaging: crates.io, a `.deb`, and a minimal container image. The image
      cannot include `pg_dump` for every server version, so it would be a
      base to build `FROM`.

## Not planned

These would make noark a different tool:

- Deduplication, incremental or differential backups, WAL shipping and
  point-in-time recovery.
- A restore command. It needs read credentials, which must not be on the host.
- Listing, reading, copying or deleting anything in the bucket, including
  client-side retention or pruning.
- A built-in scheduler or daemon mode. cron and systemd timers exist.
- A web UI.
- More database engines, until the ones above are solid.
