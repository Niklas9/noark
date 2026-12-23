# Plan 02: Independent verification and restore drills

Status: implementation progress and remaining work are recorded below.
Prepared 2026-10-12. Read the [shared contracts](README.md) first.

## Implementation update — 2026-10-15

V1 now has real PostgreSQL restore drills for plaintext and age-encrypted
artifacts. They restore into generated disposable databases and query data,
constraints, a sequence and a view. Integration tests now use `#[ignore]` and
fail if explicitly selected without their prerequisites. Docker execution is
pending in this environment. A separate age CLI/SQLite interoperability test
has passed locally. The companion milestones remain proposed.

## Implementation update — 2026-10-16

V2–V4 are implemented in the separate Rust repository `noark-recovery`:
trusted inventory, independent v1/v2 report, manifest and metadata parsers, a
SQLite ledger, full-enumeration scans, per-source health dimensions with
reason codes and transitions, pinned stored-byte verification with age
decryption and complete decoding within budgets, and socket-only PostgreSQL
restore drills with trusted assertions. It has its own four gates (100% line
coverage). Tests use an in-memory versioned bucket, an S3 HTTP mock and
stand-in PostgreSQL tools. A real `pg_dump`/drill round trip exists as an
opted-in ignored test with a CI job but has not been executed; no real
provider has been contacted. V5, the operational exercise against a real
provider bucket, remains to be done.

## Implementation update — 2026-11-06

`noark-recovery` now lives in this repository as the workspace member
`recovery/`, with its history; it still shares no code with the writer
(`scripts/check-independence.sh`). Its gates run as part of the workspace
gates, so the 100% line coverage gate measures both packages when run with
`--workspace`, and its drill job runs in this repository's CI. The drill has
still not been executed against real PostgreSQL tools, and V5 remains to be
done.

The descriptions of the old `pg_restore --list` test below are historical.
Use report v2's nested `sources[].artifact` shape from `docs/run-report.md`.

## Outcome and architecture

Operators can answer, per expected source: when did a usable backup last
arrive, which stored bytes have been verified, and when did an actual restore
last succeed? Those answers survive loss of the application host and its
local state directory.

There are two implementation locations:

1. Strengthen noark's existing integration tests to prove a complete
   PostgreSQL restore. Reader operations remain inside the test harness.
2. Build a separate companion repository, `noark-recovery`, for production
   catalogue, health checks, verification and scheduled restore drills.

Do not add remote read methods or a restore subcommand to the noark writer.
The companion receives independently configured read/list credentials; the
writer retains its restricted upload credentials. Verification results are
stored locally by the companion initially. No new bucket writer permissions,
web service, UI, built-in scheduler or notification provider are needed.

Companion baseline (owner decision, 2026-10-16, replacing the original Python
proposal): Rust, like noark, as a separate CLI binary. Use `object_store` for
read-only S3 access, SQLite through bundled `rusqlite` for the local ledger,
`croner`/`jiff` for schedule evaluation, the `age` and `zstd` crates for
decryption and decoding, and external PostgreSQL tools for drills. Prefer the
versions noark already pins and audit them. The companion shares no code path
with the writer and parses the remote formats independently, so a writer bug
cannot hide itself from the reader. Keep the new project MIT and give it its
own test/build instructions and gates.

## Current evidence and prerequisite work

Read [the restore guide](../docs/restore.md),
[run-report schema](../docs/run-report.md),
[manifest schema](../docs/manifest.md), and
[integration tests](../tests/integration/main.rs).

The PostgreSQL test downloads and decompresses a backup, then runs
`pg_restore --list`. It validates the archive table of contents, not restored
rows. Integration tests return early unless `NOARK_INTEGRATION=1`; missing
tools can also lead to early returns. Both behaviors can look like a pass.

Report v1 has no unique suffix in object keys, and replay reports currently
count successful entries without identifying their keys. The companion must
handle v1 limitations explicitly. Report v2, durable run IDs and replay
descriptors come from plan 03. Encryption support comes from plan 01; begin
with plaintext archives and v1/v2 fixtures, then add encryption fixtures.

## V1: establish a full PostgreSQL restore test

Create deterministic source data covering a table, primary/foreign keys,
nulls, non-ASCII text, a sequence, a view and a transaction committed before
backup. Use a test-specific database or schema so reruns do not keep appending
rows to the current shared fixture.

Run the real noark binary with the write-only test key. From the verification
side, download the exact produced object, recompute its SHA-256, decode its
zstd stream and restore into a newly created empty database. Run
`pg_restore --exit-on-error --no-owner --no-privileges`; define deliberately
which ownership/privilege behavior this drill omits. Query expected values,
constraints, sequence behavior and the view. Merely checking row counts or
archive contents is insufficient.

PostgreSQL documents `pg_restore` as the tool that rebuilds a database from
an archive; it can also emit or selectively restore its contents.
[Official pg_restore documentation](https://www.postgresql.org/docs/current/app-pgrestore.html).

Use unique target names and RAII/finally cleanup limited to resources created
by the test. Avoid production DSNs and inherited credentials. Bound tool
runtime and terminate/reap children on failure. Preserve sanitized diagnostics
without dumping restored values or credentials into test output.

Make integration skips explicit with `#[ignore = "requires integration services"]`
and update CI to opt in with `-- --ignored` and `NOARK_INTEGRATION=1`. Once
explicitly enabled, missing required services/tools must fail setup. Audit
all six existing integration cases rather than converting only the new one.
When age interoperability is added, install/pin its test prerequisite in CI
and fail that opted-in job if it is missing.

Add negative cases: truncate the stored archive, alter one byte, supply an
incompatible/invalid dump, and force a target restore error. Each must be
distinguishable from a missing test prerequisite. The writer's read/list/delete
denial tests continue to run with its restricted key.

## Companion configuration and trusted inventory

Keep endpoint/bucket and expected hosts/sources in operator-owned
configuration. A conceptual entry contains:

```text
storage endpoint, region, bucket, allowed prefixes
host + source + expected source type
expected schedule + schedule_timezone + grace
required tiers and their UTC period rules
maximum backup age and verification age
expected encryption policy
verification byte/time budget
restore profile name and trusted assertion set
```

Credentials and private identities come from environment/private files, never
literal config values. A report may describe what its producer observed, but
must not change the expected inventory, endpoint, tool command, restore
target, allowed prefix or assertion SQL. Flag inventory/manifest disagreement.

Use bounded input parsing and reject unsupported schema versions as
`unknown`, not healthy. Ignore compatible additive fields. Normalize v1/v2
into one internal artifact model. Record missing v1 facts as unknown; do not
invent an upload time, per-tier key or recipient identity.

## Catalogue and discovery

Use a local SQLite ledger with tables for inventory, report observations,
artifact destinations, verification attempts, restore attempts and health
transitions. Store object identity as bucket/key plus a version ID when
available; otherwise include ETag and observation time. ETag is an identity
token for conditional retrieval, not a content hash.

Start with paginated enumeration of the configured report prefixes on every
scan. Download only new/changed reports using ledger identity. Retained report
volumes are small enough for this simple baseline; measure before optimizing.
Do not use only a lexicographic `StartAfter` cursor: a spooled report can arrive
today under a much older run ID and would be missed forever. If listing is
later optimized, require a tested reconciliation path for arbitrarily late
arrivals.

Enumerate configured backup prefixes as needed to reconcile uploaded objects
with missing reports and v1 replay limitations. Report-derived keys must stay
within the trusted host/source/tier prefix. Deduplicate destinations for the
same artifact without treating a monthly copy as a new capture. Parse capture
timestamps rather than relying on key order or upload `LastModified` time.

For inspection/download, retain the returned version ID and use it for GET
where supported. Otherwise condition GET on the observed ETag and fail if it
changed. S3 supports version selection and conditional retrieval; validate
the configured provider's behavior in its integration exercise.
[S3 GetObject documentation](https://docs.aws.amazon.com/AmazonS3/latest/API/API_GetObject.html).

The initial catalogue covers current objects. Recovering historical versions
of overwritten v1 keys requires explicit version enumeration permissions and
an operator-selected version; do not promise automatic discovery without
implementing and testing it. Record this limitation in the CLI output when
relevant.

## Verification levels and scheduling

Keep separate evidence fields; a single `verified: true` is too ambiguous.

| Evidence | Work performed | What it establishes |
| --- | --- | --- |
| `observed` | Object lookup and expected identity/size comparison | The chosen object was accessible at that time |
| `stored_bytes_verified` | Download, length comparison and SHA-256 | Downloaded bytes match the recorded digest |
| `decoded` | Optional decryption and complete zstd decode | The archive payload can be decoded |
| `restored` | Full load into a disposable PostgreSQL instance/database | Database tooling accepted the archive |
| `assertions_passed` | Trusted schema/data/application probes | The configured recovery checks succeeded |

An adjacent hash/metadata pair is not independent proof against an attacker
who can replace both. Object immutability and independently controlled
inventory remain separate controls. Never claim producer authenticity from
SHA-256 or public-key encryption.

Expose one-shot commands such as `scan`, `check`, `verify` and `drill`.
`scan` updates the catalogue; `check` evaluates health without starting an
expensive restore. An external timer schedules verification and drills.

Prioritize never-verified recent artifacts, then the oldest verification
evidence, across sources and required tiers. Configure byte/time budgets and
record deferred work as pending. Verifying 1% or one tier copy must not mark
all bytes or all other copies verified. A round-robin policy gives eventual
coverage only if the budget keeps up; expose backlog age when it does not.

Use streaming download to a private scratch file, enforce maximum stored
bytes, and verify its hash before interpreting archive content. Decryption
and decompression have their own size/time limits. Do not promote a partially
decoded file after a failed authentication trailer or zstd checksum.
Encrypted verification without a private identity can establish stored-byte
consistency only; mark decode/restore evidence unavailable.

## Freshness and health rules

For each trusted inventory entry, evaluate scheduled occurrences in the
declared timezone. Keep current tier periods in UTC, as in the writer. Use a
clock abstraction and test daylight-saving changes and month-end clamping.

An expected source is healthy only when its required artifact is sufficiently
recent and available within the allowed grace. Evaluate every expected source
individually. A report from `--only db-a` cannot cover `db-b`, and a replayed
old backup cannot satisfy today's capture requirement because it arrived
today. A `not_due` source may be healthy for a weekly-only schedule if the
current weekly period already has an available artifact.

Track freshness, upload completion, stored-byte verification age, restore
evidence age and incidents as separate dimensions. A later successful run
does not erase an unresolved data-loss incident. An old restore drill does
not establish that the newest backup restores. Missing credentials, 403s,
network timeouts and unknown schemas mean inaccessible/unknown evidence,
not an empty bucket or successful verification.

Emit human output and versioned JSON with stable reason codes. For companion
commands use 0 for satisfied/successful checks, 1 for invocation/setup failure,
and 2 for unsatisfied or unknown requested evidence. Keep notification routing
outside this first release. Persist transitions so a wrapper can notify on
new failures and recovery without repeatedly announcing unchanged health.

## Restore-drill isolation

Run database restoration in a disposable, explicitly selected environment.
The default drill profile should create its own container/instance, fresh
data volume and database, with no access to production networks, host sockets,
read credentials, private keys or unrelated filesystem paths. A backup may
contain executable database definitions; treat it as untrusted input.

Decrypt outside the database runtime, then expose only the decoded archive
read-only. Preinstall needed extensions from a trusted profile, not commands
embedded in reports. Run trusted assertions supplied by the operator; do not
execute SQL from object metadata or a downloaded report. Restrict credentials
to the disposable target. Bound CPU, memory, disk and wall-clock duration.

Record artifact identity/hash, producer/tool versions, target version,
verification stages, assertion-set identifier, timings and sanitized errors.
Measure restore duration directly. Backup age is an observed recovery-point
age, not a promise of transaction-level point-in-time recovery.

Cleanup only resources created by that attempt. Record cleanup failures and
bounded diagnostic retention. Never automatically drop a database selected
only by an arbitrary name in remote metadata.

## Milestones, tests and completion

1. **V1 — restore proof in this repository.** Implement the full PostgreSQL
   integration case and honest integration opt-in/skips described above.
2. **V2 — companion foundation.** Create its package, trusted inventory,
   v1/v2 adapters, ledger and paginated scanner with mock S3 tests.
3. **V3 — health and stored-byte verification.** Add source/tier evaluation,
   conditional downloads, hashing, decoding, budgets and JSON reason codes.
4. **V4 — automated drills.** Add isolated PostgreSQL profiles and assertion
   evidence. Integrate encrypted archives after plan 01 is available.
5. **V5 — operational exercise.** Run against a dedicated real-provider test
   bucket, interrupt uploads, replay old reports and restore without any
   application-host state. Record actual results and costs/durations measured.

Required cases include: more than one listing page; missing report but present
artifact; late report older than the previous cursor; duplicate tier copies;
report key outside allowed prefixes; unknown schema; 403 versus missing object;
object changed between inspection and GET; corrupt data; wrong decryption key;
decompression limit exceeded; valid dump that fails to restore; assertions
that fail after restore; cleanup failure; partial-source runs; old replay;
empty first deployment; clock skew/DST; exhausted verification budget; and
ledger restart without duplicate success evidence.

Use generated database fixtures, fake S3 responses and an injected clock for
unit tests. Use real MinIO/PostgreSQL and age for interoperability. The noark
part must pass the four shared gates; the companion must have its own lint,
unit and integration gates. The 100% noark coverage requirement is not evidence
that companion tests ran.

Completion means a missing scheduled backup triggers a reasoned health
failure, a corrupted object fails verification, and a valid plain/encrypted
PostgreSQL backup restores with assertions on a fresh isolated destination.
Read-only companion credentials and write-only writer credentials must each
be exercised separately. If no companion repository has been provisioned,
complete only V1 and document that V2–V5 remain unimplemented.

## Session handoff

> Implement the selected milestone of plan 02. Read plans/README.md and the
> current schemas first. V1 belongs only in noark's test harness and CI;
> production catalogue/verification/drill code belongs in the noark-recovery
> package (`recovery/`), which shares no code with the writer. Do not add read
> paths to the writer.
> Prove actual restored data, classify unavailable evidence honestly, and keep
> credentials and restored values out of diagnostics. Reuse the shared artifact
> contract and preserve late replay semantics. Record which real services and
> tools were exercised. Do not commit or push unless requested.
