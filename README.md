# noark

**Add-only backups to S3-compatible storage, from a write-only key.**

noark is a single static binary that runs from cron on an application VM. It
dumps one or more data sources (PostgreSQL, SQLite, DuckDB, plain files),
compresses them with zstd, encrypts them to post-quantum age recipients, and
uploads them to an S3-compatible bucket (Scaleway Object Storage, AWS S3,
MinIO, …).

Every backup is encrypted, and only with post-quantum cryptography: age's
hybrid ML-KEM-768 + X25519 recipients (`age1pq1…`). There is no unencrypted
or classical-only mode; the classical age code is not even compiled in. A copy
of the bucket taken today stays unreadable to a future quantum computer. See
[client-side encryption](docs/encryption.md).

The headline guarantee: **noark only ever adds objects.** It never lists,
reads, copies or deletes anything in the bucket. Run it with an IAM key that
can do nothing but `PutObject` (and optionally `AbortMultipartUpload`), and a
compromised application host cannot touch existing backups. Retention is
delegated to bucket lifecycle rules per tier prefix (`daily/`, `weekly/`,
`monthly/`), and Object Lock can make the objects immutable on top.

## Quick start

The short version. For a complete walkthrough (bucket, write-only key,
PostgreSQL role, first backup, test restore) follow
[docs/getting-started.md](docs/getting-started.md).

```bash
# 1. Install the binary (details and alternatives under "Installing" below).
curl -fsSL https://raw.githubusercontent.com/niklas9/noark/main/install.sh | sh

# 2. Make a post-quantum recovery key on another machine (age 1.3 or later),
#    keep it there, and copy only the age1pq1… recipient into the config.
age-keygen -pq -o recovery.agekey && age-keygen -y recovery.agekey

# 3. Configure.
sudo mkdir -p /etc/noark /var/lib/noark /var/tmp/noark
sudo cp examples/noark.toml /etc/noark/noark.toml      # then edit, incl. [encryption]
sudo sh -c 'printf "NOARK_ACCESS_KEY_ID=...\nNOARK_SECRET_ACCESS_KEY=...\n" > /etc/noark/credentials'
sudo chmod 0600 /etc/noark/credentials

# 4. Prepare the bucket: write-only key, lifecycle rules, versioning. See docs/bucket-setup.md.

# 5. Verify: validates the config, preflights every source, writes a probe object.
noark check --config /etc/noark/noark.toml

# 6. Schedule it: add the line from examples/crontab.txt to the crontab of
#    the user that should run backups (root here).
sudo crontab -e
```

`noark run --dry-run` prints the object keys a run would write and which
tiers are due, without dumping or uploading anything.

## Installing

noark is one static binary with no runtime dependencies of its own (it calls
`pg_dump` and `duckdb` only if you configure such sources). Releases provide
Linux builds for x86_64 and aarch64.

**Install script.** Detects the architecture, downloads the latest release,
verifies it and installs to `/usr/local/bin` (using `sudo` if needed):

```bash
curl -fsSL https://raw.githubusercontent.com/niklas9/noark/main/install.sh | sh
```

`NOARK_VERSION=0.1.0` pins a version, `NOARK_INSTALL_DIR=$HOME/.local/bin`
installs without root. Run the same command again to upgrade. Every release
also carries the read-only companion [noark-recovery](recovery/README.md),
which belongs on the machine that checks and restores backups, not on the
hosts that make them; `NOARK_PROGRAM=noark-recovery` installs it instead.

The script always checks the tarball against the release's `SHA256SUMS`, and
`SHA256SUMS` against its post-quantum ML-DSA-65 signature when `openssl` is
OpenSSL 3.5 or newer. When it can check the signature, the signature must be
present and valid, or it stops. Debian 13 has OpenSSL 3.5; Ubuntu 24.04 has
3.0, which cannot check ML-DSA-65. Without a capable `openssl`,
`NOARK_REQUIRE_SIGNATURE` decides what follows:

- `0` (the default): install anyway, with a warning that the signature was not
  verified.
- `1`: refuse, before downloading anything.

**By hand**, if you would rather not pipe a script into a shell: download
`noark-<version>-<arch>-unknown-linux-musl.tar.gz`, `SHA256SUMS` and
`SHA256SUMS.mldsa65` from the
[releases page](https://github.com/niklas9/noark/releases). Check the
signature against the key file from [Verifying a release](#verifying-a-release),
with OpenSSL 3.5 or newer, then the checksum:

```bash
openssl pkeyutl -verify -rawin -pubin -inkey noark-release-mldsa65.pub -in SHA256SUMS -sigfile SHA256SUMS.mldsa65
sha256sum --check --ignore-missing SHA256SUMS
tar -xzf noark-[0-9]*.tar.gz
sudo install -m 0755 noark-[0-9]*/noark /usr/local/bin/noark
```

The companion works the same way with `noark-recovery-<version>-…` and its
binary `noark-recovery`.

**From source** (Rust 1.89 or newer). The repository holds both programs, so
name the one to install, `noark` or `noark-recovery`:

```bash
cargo install --locked --git https://github.com/niklas9/noark noark
```

### Verifying a release

A matching checksum shows that a download is intact, not who published it:
whoever can replace a tarball can replace `SHA256SUMS` as well. The release
workflow therefore signs every release in two ways.

- `SHA256SUMS.mldsa65` is an ML-DSA-65 signature (FIPS 204) over `SHA256SUMS`,
  made with OpenSSL and the noark release key below. ML-DSA is a post-quantum
  signature: it is designed to withstand a large enough quantum computer,
  which could forge classical signatures such as Ed25519. With OpenSSL 3.5 or
  newer, the `openssl pkeyutl -verify` command above checks it offline and
  prints `Signature Verified Successfully`; `sha256sum --check` then ties the
  tarball to the signed sums. The signature carries no comment; the release's
  version is in the file names that `SHA256SUMS` lists. `install.sh` runs this
  check when its `openssl` can.
- Each tarball has a GitHub build provenance attestation, signed through
  Sigstore without a long-lived key. With the GitHub CLI, logged in and online,
  this checks that the tarball was built by `release.yml` in this repository
  from the tag `v0.1.0`:

  ```bash
  gh attestation verify noark-0.1.0-x86_64-unknown-linux-musl.tar.gz \
    --repo niklas9/noark \
    --signer-workflow niklas9/noark/.github/workflows/release.yml \
    --source-ref refs/tags/v0.1.0
  ```

This command saves the ML-DSA-65 release key as `noark-release-mldsa65.pub`:

<details>
<summary>noark ML-DSA-65 release key (PEM)</summary>

```bash
cat > noark-release-mldsa65.pub <<'EOF'
-----BEGIN PUBLIC KEY-----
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
G7cb/kM+
-----END PUBLIC KEY-----
EOF
```

</details>

The attestation's signature is classical, not post-quantum. Both rest on this
GitHub repository: the signing key is a secret of its release workflow, and
`install.sh` comes from its `main` branch. They catch release files or a
mirror changed on their own, not someone in control of the repository. For
that, compare the key with a copy you obtained earlier or elsewhere.

## Commands and exit codes

```
noark run [--config PATH] [--only NAME]... [--dry-run] [--log-format human|json]
noark check [--config PATH]        # validate, preflight, PUT a probe object
noark manifest [--config PATH]     # print the manifest that would be uploaded
noark version
```

| Code | Meaning |
|------|---------|
| 0 | Selected work and reporting succeeded; there may have been no fresh work. |
| 1 | Setup, local persistence, or report-loss failure; some work may already have succeeded. |
| 2 | One or more sources failed to dump. Others may have succeeded. |
| 3 | An upload failed after retries and was spooled; it is retried on the next run. |
| 4 | Skipped because another writer holds the lock; no backup was performed. |
| 5 | A local backup incident requires attention. |

## How it works

- Every run writes `daily/{host}/{source}/{run_id}.{ext}`. A `weekly/` copy
  is added on the first run of each week (starting on the configured weekday)
  and a `monthly/` copy on the first run on or after the configured day of
  month. Missed cron runs are caught up on the next successful run.
- Sources are streamed: `pg_dump` stdout and tar output go straight into zstd
  and SHA-256 without staging the raw data. SQLite uses the online backup API
  and DuckDB the `duckdb` CLI, both into a temp file that is deleted afterwards.
- A run ID combines a UTC timestamp and 128 random bits to prevent key
  collisions. Mandatory post-quantum [age encryption](docs/encryption.md)
  follows compression; artifacts use `.age`, every tier receives identical
  ciphertext, and nothing that is not post-quantum age is ever uploaded. TLS
  offers the hybrid X25519MLKEM768 key exchange first.
- Each object carries metadata: `noark-version`, `noark-source-type`,
  `noark-source-name`, `noark-host`, `noark-sha256`, `noark-bytes-uncompressed`
  and `noark-tool`.
- Complete artifacts enter a durable queue under `state_dir/spool` before upload.
  Remaining destinations replay first on the next run, after stored-byte integrity
  checks. Expired or suspect entries are quarantined and create incidents.
  A lock file prevents overlapping runs.
- After a run noark overwrites `manifest/{host}/manifest.json` describing the
  sources, schedule and last successful upload of each. The read-only
  companion [noark-recovery](recovery/README.md), a separate program in this
  repository with its own read-only key, reads it, the reports and the objects
  to detect missing backups, verify stored bytes, run restore drills and
  prepare recoveries. Bucket versioning keeps the history.
- Every run also writes `runs/{host}/{run_id}.json`: start and end time,
  duration of the dump and of each upload, size before and after compression,
  and any error. Failed runs report too, so monitoring needs only the bucket.
- Secrets never touch the config file or the logs. Credentials come from
  `NOARK_ACCESS_KEY_ID` / `NOARK_SECRET_ACCESS_KEY` or a 0600 credentials file.

Documentation: **[getting started with PostgreSQL and Scaleway](docs/getting-started.md)**,
[config reference](docs/config.md), [local status and scheduling](docs/status.md),
[bucket setup](docs/bucket-setup.md), [restore](docs/restore.md),
[run report schema](docs/run-report.md), [manifest schema](docs/manifest.md), [decisions](docs/decisions.md).

## Status

Pre-release. The focus of 0.1 is PostgreSQL to Scaleway Object Storage. The
SQLite, DuckDB and files sources are implemented and unit-tested but not yet
verified end to end; treat them as experimental. Client-side encryption is
mandatory and post-quantum only (age 1.3 format; recovery needs age 1.3 or
later, or noark-recovery). Linux
binaries are published; BSD build/test jobs are defined but have not been
validated in this environment. Planned work is in [TODO.md](TODO.md).

## Not in scope

No deduplication, incremental backups, point-in-time recovery or WAL shipping.
noark deliberately does less: one dump per run, one PUT per tier, no reads.
No restore command either: it would need read credentials, and those belong
on a different machine, with [noark-recovery](recovery/README.md).

## Building

```bash
cargo build --release             # noark; add -p noark-recovery for the companion
cargo test --workspace             # unit + CLI tests of both programs
sh tests/install/test-install.sh   # install.sh against a signed test release (needs OpenSSL 3.5+)
cargo llvm-cov --workspace --all-features --ignore-filename-regex "(tests|testutil)\.rs$"   # coverage (CI requires 100% lines)
```

Without `--workspace`, cargo at the repository root covers noark only. The
complete list of CI gates is in [AGENTS.md](AGENTS.md).

Integration tests against MinIO and Postgres: see `docker-compose.test.yml`
and `tests/integration/setup-minio.sh`.

## License

MIT. See [LICENSE](LICENSE).

---

Not affiliated with the Norwegian Noark archive standard; the name is a pun on
Noah's ark and "archive".
