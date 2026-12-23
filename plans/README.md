# Operational development plans

Status: roadmap with implementation updates below. Prepared 2026-10-12.

These five plans expand the priorities in the
[feature-gap assessment](restic-feature-gap-analysis.md). They are handoffs
for future implementation sessions. This planning task changes documentation
only. A plan describes its intended result; it is not evidence that the
feature already exists or has been tested.

| Plan | Deliverable | Implementation location |
| --- | --- | --- |
| [01: Client-side encryption](01-client-side-encryption.md) | Public-key encryption of backup artifacts, compatible recovery, key rotation guidance | noark writer |
| [02: Verification and restore drills](02-verification-and-restore-drills.md) | Independent catalogue, freshness checks, downloaded-data verification, full PostgreSQL restore drills | noark integration tests, then the separate companion package `noark-recovery` (`recovery/`) |
| [03: Health reporting and status](03-health-reporting-and-status.md) | Durable identities and result contracts, accurate outcomes, local status and machine-readable results | noark writer |
| [04: Spool and disk safeguards](04-spool-and-disk-safeguards.md) | Safe queue lifecycle, capacity controls, replay verification and explicit incident handling | noark writer |
| [05: Resource limits and guided recovery](05-resource-limits-and-guided-recovery.md) | Upload/compression controls and progress; operator recovery workflow | writer controls in noark; recovery workflow in the companion |

## Implementation update — 2026-10-15

The encryption implementation now includes the shared run-ID generator,
artifact descriptor and report-v2 shape from 03/H1. Descriptor fields live
under `sources[].artifact` in reports and `artifact` in new spool sidecars and
local `last` records; see `docs/run-report.md`. Legacy local records use null
for absent descriptors. State and queue formats now migrate to schema v2 under the writer lock.

The initial encryption change split H1. Final invocation JSON, per-tier state
migration, new exit codes and schedule timezones have since been implemented.
Plan 04's read-only scanner, durable staging, per-key replay state, migration and
incident lifecycle are implemented. Exact-ID operator commands, read-only status,
scheduler/heartbeat examples, capacity admission, bounded writes and raw-source
cancellation are implemented. Capacity observations are included in status. The
scripted local outage/capacity exercise covers preservation and later replay.
Preserve the implemented descriptor when building the separate companion.

The full PostgreSQL restore tests now exist for plaintext and age artifacts,
and Docker-dependent tests are explicitly ignored unless selected. Their
execution is still pending here because Docker is unavailable. Independent
Go age interoperability and SQLite recovery ran successfully on Linux aarch64.
BSD native build/test jobs were added but have not been executed here.

The remaining sections record the original proposed roadmap. Where their
starting-point descriptions differ, the implementation/schema docs take
precedence. Plan 04's implementation is complete; Docker and real-provider
operational exercises still require infrastructure unavailable in this environment.
Plan 05 Track A (workers/concurrency, aggregate upload pacing, sampled progress
and service examples) is implemented. The separate Rust companion
`noark-recovery` implements plan 02's V2–V4 and plan 05's Track B. Still
outstanding everywhere: Docker/MinIO integration runs, real-provider
exercises (plan 02 V5), real PostgreSQL drill and recovery rehearsals, and
native BSD jobs; none could run in the development environment.

## Implementation update — 2026-11-06

`noark-recovery` moved from its own repository into this one as the workspace
member `recovery/`, with its history. It is still a separate package and
binary with its own read-only credentials, and it still shares no code with
the writer: `scripts/check-independence.sh` fails CI if either package depends
on the other or compiles in the other's source files. The workspace gates
(`--workspace`, see `AGENTS.md`) now cover both packages, and its PostgreSQL
drill job runs in this repository's CI. Where the plans below say "separate
companion repository", read that package.

## Starting point and constraints

The inspected baseline is commit `25f9cc0` plus the pre-existing working-tree
changes present on 2026-10-12. Those changes include `src/report.rs`, run
reports, zstd checksums and documentation. Several are not committed. Future
sessions must inspect `git status`, read the actual source, and establish
which baseline they have before editing. Do not assume checking out that
commit supplies the report implementation described here. Do not discard or
silently include unrelated changes.

Read `AGENTS.md` first. In particular:

- Keep the production writer limited to adding remote objects. Its storage
  trait must not gain list, HEAD, GET, copy, or object-delete methods.
- The existing multipart-abort mechanism is upload cleanup, not permission
  to introduce deletion of completed objects.
- Secrets stay out of configuration, logs, errors and test output. Public
  encryption recipients and paths to private files are not secret contents.
- Keep the MIT project licence and existing git identity. No tool attribution
  belongs in code, documentation or git history. Commit/push only when asked.
- Keep unit tests in sibling `tests.rs` files and retain the parent module's
  `#[cfg(test)] mod tests;` declaration. Run tests single-threaded.
- Record implemented non-obvious choices in `docs/decisions.md`. These plans
  are proposals and do not amend the decisions log ahead of implementation.

No new source types, database discovery, deduplication, incremental backups,
remote pruning, web interface or built-in scheduler are included. Recovery
and observer reads belong in the distinct companion package, not a hidden
subcommand or optional reader feature in noark. Existing integration-test
verification using separate read credentials remains a test-only exception.

## Execution order and ownership

The plan numbers follow the five requested priorities, not dependency order.

1. Implement **03, milestone H1**: the shared identity, size and result
   contracts below. Make ordinary unencrypted backups work on those contracts
   before building the other changes.
2. Implement **02, milestone V1**: a real full-restore integration test. This
   gives encryption and later archive changes a meaningful regression check.
3. Implement **04** and finish **03**. The shared spool scanner is owned by
   plan 04; status consumes it. Separate work may use fixtures, but do not
   create two queue parsers or two migration mechanisms.
4. Implement **01** and extend V1 to encrypted artifacts.
5. Implement the companion portion of **02**, then guided recovery in **05**.
   Writer resource controls in 05 can follow 04 independently of the companion.

Every milestone should leave a usable, tested system. Do not implement all
five plans in one change. If a dependency is missing, implement its explicitly
named foundation first or report that prerequisite; do not improvise a
competing schema.

| Shared concern | Owner | Consumers |
| --- | --- | --- |
| Run IDs, artifact descriptor, report v2 and final result | 03/H1 | All other plans |
| Spool format, read-only inspection, migration and incident lifecycle | 04 | 03 status, 01 encryption, 05 progress |
| Encryption writer and recipient handling | 01 | 02 verification, 05 recovery |
| Remote catalogue, artifact retrieval and verification evidence | 02 companion | 05 recovery |
| Aggregate rate limiter, compression workers and progress events | 05 writer | Fresh uploads and spool replay |

## Shared contracts to implement in 03/H1

These names and meanings are the recommended baseline. A session may refine
the representation when necessary, but must update affected plans and schema
documentation together. None of these new interfaces exists yet.

### Identity and artifact facts

Allocate a run ID once after acquiring the writer lock: the existing UTC
timestamp prefix plus `-` and 128 random bits represented as 32 lowercase hex
characters. Inject the generator in tests; fail if randomness cannot be
obtained. Do not use wall-clock precision alone as a uniqueness guarantee.

Use that ID in all backup and report object keys from the run. Preserve the
original keys during retries. Keep timestamp fields separately and parse
them as timestamps; consumers must not sort solely by an opaque ID or assume
the old filename width. A dry run prints a labelled preview ID rather than
claiming the subsequent invocation will use the same keys.

One produced artifact has these facts:

| Field | Meaning |
| --- | --- |
| `artifact_id` | Stable identity derived from run ID and source name |
| `run_id`, `host`, `source`, `source_type` | Origin of the artifact |
| `captured_at` | Source attempt start, before opening the source; an approximation of snapshot time, not upload completion |
| `bytes_uncompressed` | Raw dump bytes read |
| `bytes_compressed` | Compressed stream bytes before optional encryption |
| `bytes_stored` | Final artifact bytes, including encryption when enabled |
| `sha256` | SHA-256 of those final stored bytes |
| `compression` | Method and level |
| `encrypted`, `encryption` | Boolean plus null, or method and non-secret recipient identifiers |
| `tool`, `extension` | Producer version when known and actual archive format suffix |

The writer stores this descriptor once and carries it through reports, local
state and spool metadata. Tier keys are destinations for the same artifact,
not separate artifact identities. Never regenerate ciphertext per tier.

### Reports and final results

Introduce report schema version 2 deliberately. Version 1's
`bytes_compressed` means object size; readers must normalize it to both
compressed and stored size for its unencrypted artifacts. Version 2 has the
three distinct size fields above. Do not silently reinterpret a v1 document.

A remote report describes completed work **before delivery of that report**.
Use `work_outcome`, `work_exit_code`, source results, per-key upload outcomes
and replay/incident details. Retire v1's claim that its `exit_code` is always
the final process exit status. Its own delivery cannot be truthfully included
in bytes already sent to the bucket.

A separate final invocation result describes the work plus report delivery,
the actual process `exit_code`, and whether the local result was saved.
`run --result-json` prints one versioned JSON document on stdout; logs remain
on stderr. Invalid-config failures can have a null run ID. A skipped-lock
invocation must not overwrite the active writer's local result.

`backup_complete` is true only when fresh source work was performed and every
due upload for the selected sources succeeded. It is false for no-work,
replay-only, skipped and failed invocations. `full_backup_complete` additionally
requires no `--only` filter. External health checks still evaluate source
freshness separately; these booleans do not assert remote integrity.

Keep exit codes 0–3 and add:

| Code | Proposed meaning |
| --- | --- |
| 0 | Selected work and reporting completed without outstanding local incidents; a `not_due` result is possible |
| 1 | Invalid setup or unrecoverable invocation/state I/O failure |
| 2 | Source production failed |
| 3 | Upload/report delivery remains pending |
| 4 | Run skipped because the writer lock was busy |
| 5 | Local backup incident requires attention: quarantine, missing/corrupt artifact, or intentional discard not yet acknowledged |

Use explicit severity, not numeric ordering: 1, then 5, then 2, then 3,
then 0. Code 4 is an early outcome with no work performed. Preserve all
contributing reasons in JSON even when one code wins. Healthy `not_due` runs
can return 0; a heartbeat must require `full_backup_complete` and final code
0, not merely a successful shell exit.

### Local state and compatibility

Version local state independently from reports. Record successful uploads
per source and tier, with the artifact descriptor and `uploaded_at`. A replay
updates that state using the artifact's original `captured_at` for freshness
and tier periods. An old artifact uploaded today is still an old backup.
Never regress a newer tier record when an older replay completes.

Migrate existing timestamps and `last` records without inventing missing
per-tier keys. Represent unknown historical details as null. Read old state,
write new state atomically under the writer lock, and retain a bounded
pre-migration copy. Refuse unknown newer schemas. Old binaries cannot safely
read new state: rollback requires an explicit migration/compatible binary,
not silently deleting state or resetting spool contents.

Use UTC for artifact timestamps and existing tier period boundaries. Add
`schedule_timezone`, default `UTC`, for the declared cron schedule and its
observer interpretation; document that the external scheduler must match it.
Do not change existing tier boundaries when introducing schedule timezones.

## Verification required for implementation sessions

Run the repository's four gates, not just targeted tests:

```sh
cargo fmt --all --check
cargo clippy --all-targets --all-features -- -D warnings
cargo test
cargo llvm-cov --all-features --ignore-filename-regex '(tests|testutil)\.rs$' --fail-under-lines 100
```

For affected storage/restore behavior also run the Docker integration suite
with its write-only writer credentials. An early return in the current tests
does not count as execution. Change explicit integration opt-in to fail on
missing prerequisites and make ordinary skips visible, as specified in 02.

Use deterministic clocks, injected disk/transport failures and bounded
fixtures. Never fill the developer's actual disk to test exhaustion. Real
provider behavior, cross-compilation and restoration are separate evidence;
record exactly what ran and which checks remain unavailable. Do not claim
that 100% line coverage proves recovery or production readiness.

Each individual plan ends with a handoff prompt. Supply that plan and this
index to a new session, with the requested milestone and actual repository
location. The companion is the `noark-recovery` package in `recovery/` (its own
repository until 2026-11-06); `noark-observer` was the plans' earlier working
name. On 2026-10-16 the owner
chose Rust for it, like noark, superseding plan 02's original Python baseline.

## Validation of this planning change

Source and dependency inspection informed these proposals. External references
support API facts, not an assertion that the proposed integration has run.
Only the six new planning documents were added; no production code, tests,
configuration or existing working-tree changes were modified by this task.

Validation on 2026-10-12, against the existing working tree:

| Check | Result |
| --- | --- |
| Formatting gate | Passed. |
| Clippy with all targets/features and warnings denied | Passed. |
| `cargo test` | Passed: 143 library tests, 6 CLI tests and 2 tier tests. |
| Required coverage gate | Passed: 100% production line coverage, 1,675 of 1,675 lines. |
| Planning-document checks | Six documents checked for local links, balanced code fences and trailing whitespace. |

The six Docker integration cases returned early and did not exercise their
scenarios; Docker is unavailable in this environment. Tests and coverage
allowed local mock-server port binding. None of the proposed new feature
tests, age interoperability exercises, companion workflows or real-provider
restore drills ran: their implementations are future work. Passing the
existing gates validates the baseline, not the proposed designs.
