# Operational feature gaps and priorities

Assessment date: 2026-10-11.

This compares the local noark working tree, including existing uncommitted
changes, with the restic stable documentation identifying itself as version
0.19.1. It covers functionality around backups; additional database engines,
file sources, and storage backend types are outside the requested scope.
Recommendations are proposals, not implemented features.

**The highest-value additions are client-side encryption, independent backup
verification, and a tested recovery workflow.** Keep noark's application-host
client write-only. Tools that inspect or retrieve remote objects should run
as a separate companion project on another machine with separate credentials.

## What noark already provides

The current implementation includes source preflight checks, configuration
validation, dry runs, zstd compression, SHA-256 metadata and upload checksums,
multipart uploads with bounded concurrency, request retries, failed-upload
spooling, a local run lock, and daily/weekly/monthly uploads with missed-period
catch-up. Bucket lifecycle rules implement retention.

The working tree also includes structured run reports with timings, sizes,
per-source outcomes and spool replay results. JSON logging, manifests, and
manual restore instructions already exist. These should not be counted as
missing features. See [the overview](../README.md),
[storage implementation](../src/storage/s3.rs),
[run implementation](../src/commands/run.rs), and
[restore instructions](../docs/restore.md).

## Relevant differences from restic

| Capability | Restic | Noark today and useful direction |
| --- | --- | --- |
| Encryption and key management | Encrypted repositories with multiple access keys/passwords and key-management commands. [Documentation](https://restic.readthedocs.io/en/stable/070_encryption.html) | No client-side encryption. Add public-key encryption, multiple recipients, and a recovery-key procedure. |
| Stored-data verification | `check` checks repository structure; `--read-data` or `--read-data-subset` reads and verifies stored data. [Documentation](https://restic.readthedocs.io/en/stable/045_working_with_repos.html#checking-integrity-and-consistency) | `noark check` validates the setup and writes a probe. It does not inspect previous backups. Add verification in the external companion. |
| Discovering and recovering backups | Snapshot listing/filtering and restore commands provide an integrated recovery workflow. [Snapshot documentation](https://restic.readthedocs.io/en/stable/045_working_with_repos.html#listing-all-snapshots), [restore documentation](https://restic.readthedocs.io/en/stable/050_restore.html) | Recovery requires manual object selection, download, checksum comparison, decompression and database tooling. A separate recovery helper could join these steps. |
| Retention planning | Policies select snapshots by count or calendar period and support a dry run. [Documentation](https://restic.readthedocs.io/en/stable/060_forget.html#removing-snapshots-according-to-a-policy) | Tier creation is configured in noark; expiration is configured separately in bucket rules. Generate lifecycle configuration and preview expected retention from one declaration. |
| Resource controls | Upload rate, backend connection count and CPU usage are configurable. [CLI documentation](https://restic.readthedocs.io/en/stable/manual_rest.html#usage-help), [tuning documentation](https://restic.readthedocs.io/en/stable/047_tuning_parameters.html) | Compression level and source timeout are configurable, but upload concurrency is fixed and there is no upload bandwidth limit or compression-thread setting. |
| Progress and automation | JSON status messages report live backup progress alongside summaries and documented exit codes. [Documentation](https://restic.readthedocs.io/en/stable/075_scripting.html) | JSON logs and remote reports exist. Missing pieces include local `status --json`, a machine-readable final result on stdout, and live byte/phase progress. |
| Recovery after interruption | Reruns reuse data recorded in repository indexes before the interruption. [Documentation](https://restic.readthedocs.io/en/stable/faq.html#will-restic-resume-an-interrupted-backup) | The spool retries complete artifacts, but does not persist multipart progress across processes. Improve local crash recovery first; restic-style reuse is a larger architectural change. |
| Independent backup copies | `copy` transfers snapshots between repositories. [Documentation](https://restic.readthedocs.io/en/stable/045_working_with_repos.html#copying-snapshots-between-repositories) | One storage destination per configuration. Later, consider uploading the same local artifact to two independent S3 destinations, or replication outside noark. |

Automated database restore drills and missing-backup alerts below are
recommendations for noark, not claims that restic itself supplies a database
test service or an alerting service.

## First priorities

### 1. Prove recovery end to end

Start with a repeatable PostgreSQL restore drill on a disposable destination:
download a backup, verify its hash, decompress it, restore into a fresh
database, and check expected schema and data. Record restore duration and the
backup's age so operators know both how much data they could lose and how
long recovery takes.

The current test named `postgres_source_restores_with_pg_restore` only runs
`pg_restore --list`; it does not load the dump into a database. This is useful
format validation, but does not establish recoverability. See
[the integration test](../tests/integration/main.rs).

Acceptance: the drill detects a corrupt archive and an actual restore failure,
restores known data successfully, and works without the original host's state
directory. Read credentials and any future decryption keys remain on the
recovery machine. A real Scaleway backup/restore exercise should complement
the MinIO tests before release.

### 2. Add client-side encryption

The existing plan for `age` recipients fits noark: the host needs public keys
to encrypt, while private keys stay on the recovery machine. `age` supports
multiple recipients and streaming input/output.
[Age documentation](https://github.com/FiloSottile/age#usage).

Place encryption after compression and before hashing and staging the upload
artifact. Encrypt spooled backup artifacts too. Expose encryption status and
recipient identifiers in reports, and distinguish compressed size from final
stored size once encryption adds overhead.

Acceptance: existing tools can decrypt and restore an artifact; wrong keys
and altered ciphertext fail; multiple recipients work; private keys are never
required on the application host. Document recipient rotation and retention
of old private keys: changing recipients only affects future backups.

This protects archived contents. It does not hide plaintext still present in
the live database, and reports and object names remain a separate metadata
privacy decision. Public-key encryption alone is not proof of who produced
an archive.

### 3. Build the external observer and verifier

Turn the existing report-consumer sketch into a small separate project. It
should distinguish these outcomes:

- No scheduled backup arrived within the allowed delay.
- A run happened, but one or more required sources or tiers failed.
- An object exists and has the expected size.
- Downloaded bytes pass checksum and decompression checks.
- A database restore drill succeeded.

These are different levels of evidence. A successful PUT or a matching `HEAD`
response does not prove a database can be restored. A hash stored alongside
the object helps detect corruption but is not an independent authenticity
guarantee against someone who can replace both.

Track the last successful backup per expected source, size and duration
trends, spool abandonment, and the latest successful verification. Keep an
independent expected-source/schedule inventory so a missing or changed host
manifest cannot silently remove a monitoring obligation. Handle partial runs
and reports that arrive late after spool replay.

Acceptance: stopping the scheduler, failing one source, truncating an archive,
and delivering an old report each produce the correct health result. A
versioned or overwritten manifest must not be the sole recovery catalogue.

## Next operational improvements

| Priority | Addition | Concrete scope |
| --- | --- | --- |
| High | Local status and truthful automation outcomes | `status --json` should expose last success per source/tier, oldest spool entry, spool bytes and next due tiers. Distinguish a completed backup from a run skipped because another process holds the lock. |
| High | Spool and disk safeguards | Free-space preflight, configurable spool limits and expiry, checksum verification before replay, inspection/retry commands, and explicit handling of orphaned or corrupt entries. Prefer quarantine plus an alert where possible; define what happens when the disk budget is exhausted. |
| High | Collision-resistant run identity | Replace second-resolution-only backup/report IDs with timestamps plus a unique suffix. Preserve the ID during retries and report delivery. This is already identified in the local TODO. |
| Medium | Resource budgets and progress | Upload bandwidth limit, configurable multipart concurrency, optional compression threads, and periodic phase/byte updates. Dump size is not known in advance, so avoid promising an exact percentage or ETA during dumping. |
| Medium | Retention configuration and preview | Generate lifecycle JSON for an administrator to apply; show expected recovery windows and storage use. Include noncurrent versions and incomplete multipart uploads. Keep remote deletion outside the writer. |
| Medium | Recovery selection helper | In the companion, select by host/source/time/tier, verify and download into a new directory, and prepare restore commands. Do not automatically replace a live database. |
| Medium | Scheduling package | Ship systemd service/timer examples with missed-run catch-up, resource limits and explicit timezone semantics. Keep cron support and avoid a built-in scheduler. |
| Later | Independent second destination | Upload one produced artifact to multiple S3 destinations with separate credentials, spool state and success reporting per destination. This adds redundancy without adding new backend types. |
| Later | Labels and credential integration | Optional environment/application labels in reports; credential-provider support if deployments need it. Environment/file credentials and session tokens already work, so this is not an immediate blocker. |

Two current behaviors deserve attention before convenience features:

- [Spool replay](../src/spool.rs) deletes entries older than seven days or
  after ten attempts, including artifacts awaiting weekly/monthly uploads.
  Abandonment is recorded in reports, but abandonment alone does not make
  [the run](../src/commands/run.rs) exit unsuccessfully. Make data loss visible
  to automation and let operators choose the local expiry policy.
- A lock conflict currently returns exit code zero. The documented
  `noark run && curl <success-ping>` pattern can therefore report success
  without a new backup. A distinct skipped result or success notification
  tied to completed required uploads would resolve that ambiguity.

Retention also has a semantic limit: expiring objects after a number of days
does not guarantee that the last N successful backups remain. The observer
should alert before the remaining recovery window disappears during a long
outage. A lifecycle preview should state this explicitly.

## Scope and implementation order

Preserve the separation between the write-only uploader, the external
observer/recovery companion, and bucket administration. Do not add remote
reads, listing, copying or deletion to noark's storage trait.

Deduplication and incremental transfer are real restic capabilities missing
from noark, but the local project explicitly excludes them. They would require
revisiting archive layout, shared-data retention, and repository state rather
than adding a small operational feature. Keep them outside this plan, along
with more source types, a built-in scheduler, and a web UI.

Suggested sequence:

1. Establish a real restore drill and fix misleading success outcomes and ID
   collisions.
2. Implement encryption with a tested key-recovery procedure.
3. Deliver the external observer with downloaded-data verification and
   scheduled restore drills.
4. Add local status, spool/disk controls and resource limits.
5. Add lifecycle generation and the recovery helper; revisit redundancy when
   required by deployment needs.

The local TODO already covers encryption, the observer, status, lifecycle
generation, systemd examples, free-space checks, size anomalies, bandwidth
limiting and timestamp collisions. The main additions from this comparison
are complete restore drills, clearer health semantics, spool quarantine and
policy controls, guided recovery, and optional independent copies.

## Verification scope

The assessment used local source, tests and documentation plus the linked
official restic and age documentation. Restic was not executed or benchmarked.
No external S3 service or production database was accessed. Recommendations
about performance and future architecture are proposals, not measured results.

The local TODO records real Scaleway exercises and manual restore evidence as
pending. Docker integration tests return early unless enabled, so a passing
ordinary `cargo test` must not be reported as evidence that those scenarios
ran. Validation results for this documentation change are recorded below.

Validation on 2026-10-11, against the existing working tree:

| Command | Result |
| --- | --- |
| `cargo fmt --all --check` | Passed. |
| `cargo clippy --all-targets --all-features -- -D warnings` | Passed. |
| `cargo test` | Passed: 143 library tests, 6 CLI tests and 2 tier tests. The 6 Docker integration tests returned early; their scenarios did not run. |
| `cargo llvm-cov --all-features --ignore-filename-regex '(tests\|testutil)\.rs$' --fail-under-lines 100` | Passed: 100% line coverage, 1,675 of 1,675 production lines. Docker scenarios were not exercised. |

The initial sandboxed test attempt could not bind mock-server ports; the
successful test and coverage runs allowed those local port bindings. Local
Markdown links and whitespace were also checked. This change adds only this
plan; the pre-existing working-tree changes are not part of its commit.
