# Plan 03: Health reporting and local status

Status: implementation progress and remaining work are recorded below.
Prepared 2026-10-12. The [shared contracts](README.md) define the common fields,
exit codes and compatibility policy used by every plan.

## Implementation update — 2026-10-15

The encryption task implemented H1's run-ID generator, common artifact
facts and report-v2 work outcome. Reports store the descriptor at
`sources[].artifact`; spool sidecars and local last records retain it as an
optional `artifact` field. Existing records load without invented descriptors.

H1 now also includes per-tier state migration, final invocation JSON, new exit
codes and schedule timezones. H2 per-key replay and report delivery, H3 local
status, and H4 scheduler/heartbeat examples are implemented. Plan 04/S3 supplies
filesystem availability and capacity observations. The current report describes
work before delivery and makes no claim to contain the final process status.
The rest of this plan records its original requirements; reuse the implemented types.

## Operator outcome

An operator can inspect local backup state without credentials or network
access, and automation can distinguish completed fresh backups, pending
uploads, source failures, skipped invocations and unresolved local incidents.
A success ping is based on completed full-scope backup work, not any exit 0.

This plan owns the common identity/report/state foundation needed by the
other plans. It does not implement the external observer, remote verification,
notification delivery, spool migration, or an internal scheduler.

## Current behavior and its consequences

| Current implementation | Consequence |
| --- | --- |
| [cli.rs](../src/cli.rs) exposes run/check/manifest/version; `--log-format json` changes tracing output | Structured logs exist, but there is no stable final result or local status command. |
| [commands/run.rs](../src/commands/run.rs) returns success when the lock is held | A shell success heartbeat can announce a backup that never ran. |
| [state.rs](../src/state.rs) records all due tiers only when all uploads succeeded | A successful daily upload followed by a failed weekly upload is not independently represented. |
| [spool.rs](../src/spool.rs) returns entry IDs and counts | Replay cannot currently describe every successful key in the run report or update accurate per-tier state through a shared descriptor. |
| [clock.rs](../src/clock.rs) formats keys to whole seconds | Two distinct invocations can use the same backup/report key. |
| [report.rs](../src/report.rs) mirrors process-style status before report delivery | Report delivery failure can change the final exit status after the report bytes were constructed. |

Source failures and failed PUTs already appear in remote reports. Retain that
information while making missing evidence and local failures explicit.

## H1: shared foundation

Implement the contracts from the index as a bounded first milestone:

1. Add an injected run-ID generator using the UTC timestamp prefix and a
   random 128-bit suffix. Pass the generated identity through key construction,
   report creation and source attempts; never independently generate a suffix
   in each key function.
2. Introduce the artifact descriptor and three size fields. For today's
   unencrypted pipeline, compressed and stored size are equal. Preserve
   source-type extensions and SHA-256 semantics.
3. Introduce report v2 and a separate final invocation-result type. Capture
   actual work outcomes before report delivery; finish the invocation result
   after delivery and local persistence.
4. Add versioned per-tier state with nullable legacy facts and a migration
   reader. Introduce the API that records a successful key with its original
   capture time and actual upload time.
5. Add the proposed exit codes and explicit severity combiner, retaining all
   reasons instead of relying on the largest numeric code.
6. Update schema docs/examples and add old/new fixtures. Keep all existing
   successful plaintext workflows working before expanding status features.

Prefer small modules such as `src/artifact.rs`, `src/run_id.rs` and
`src/result.rs` only where their types have distinct ownership. Do not move
every existing type just to mirror the plan. Each added module needs sibling
tests and a parent declaration.

H1 supplies interfaces for replay success/incident events. Full durable
per-key replay accounting arrives with plan 04 and H2; do not claim that
counts from the old replay path already provide that evidence.

## Result model and lifecycle

Represent the run's work outcome separately from transport and local-health
facts. `completed`, `not_due`, `skipped_locked` and `failed` are sufficient
top-level work categories; bounded reason codes explain the failure category.
Persist source and destination details so callers need not infer the outcome
from a human error string.

The normal invocation sequence is:

1. Parse/validate configuration and selected sources. Prepare required local
   directories. Load writer credentials only for commands that need them.
2. Acquire the writer lock. A busy lock produces code 4 and a final stdout
   result if requested; do not update the owner's files or PUT a remote report.
3. Allocate identity and write an atomic private `active-run.json` containing
   start time, run ID and selected scope. A PID is diagnostic, not proof that
   the process is still the same writer.
4. Load/migrate state, replay the queue, then perform due fresh work. Collect
   source results and structured replay/incident events.
5. Save the report locally, attempt its delivery, or preserve it through the
   spool. Remote report bytes describe work before their own delivery. Replay
   sends exactly those original bytes and keys.
6. Compute the final exit code/result, atomically replace `last-result.json`,
   and remove the active marker after successful final persistence. Emit the
   final JSON document if requested.

Some failures occur before a valid run exists: invalid config, unavailable
credentials, unusable state directory. Return an invocation result with null
run ID and a stable error category where possible; do not invent a remote
report or claim the bucket was notified. Preserve best-effort stderr output
when disk errors prevent all local writes.

If saving the final result fails, return code 1 with `local_result_saved =
false`; never report that the previous on-disk result belongs to this attempt.
Do not recursively try to spool a failure to spool a report. Abrupt termination
may leave an active marker, but it must not produce a false completed result.

Report delivery fields in the final result distinguish `uploaded`, `spooled`,
`lost` and `not_attempted`. A successfully produced backup with an undelivered
report still returns code 3. A corrupt/missing/quarantined backup produces
code 5 until its local incident is resolved or acknowledged. Code 1 outranks
it when state/result persistence itself is unusable.

The shared index defines `backup_complete` and `full_backup_complete`. Expose
those predicates directly; do not ask every monitoring wrapper to reconstruct
them from enum strings. Document a success-heartbeat example that checks the
full-scope predicate and final code, preserving process failures when output
is piped. A healthy `not_due` invocation must not emit a fresh-backup heartbeat.

## Per-tier state and replay integration

Record each successful destination independently. If daily succeeds and
weekly fails, retain the daily evidence while recording the weekly artifact
as pending. A later replay of weekly must update that tier even if no fresh
source is dumped on the replay invocation.

For each successful upload, the ordering is remote acknowledgement, durable
local state update, durable removal of that key from pending destinations.
Only then can the payload be removed when no destinations remain. Plan 04
owns the queue transaction and calls the state-update interface at this point.

A crash between acknowledgement and local bookkeeping can cause a repeated
PUT to the original key. Document at-least-once delivery and rely on the
configured bucket versioning for repeated writes; do not add a HEAD or GET
to make the writer deduplicate them. Never claim exactly-once delivery.

Compare capture time, not replay upload time, when deciding whether a record
is newer or whether a weekly/monthly period has a backup. Do not regress newer
state after an older replay succeeds. Preserve unknown legacy per-tier keys
as unknown rather than fabricating daily/weekly/monthly identities.

State writes use a temp file in the same directory, flush/sync, rename and
directory sync where supported. Keep migration idempotent and a bounded
pre-migration backup. Unsupported newer versions are a setup failure. Decide
and document explicit recovery from corrupt state; do not auto-reset it to
empty and report that no backup has ever run.

## Local status interface

Proposed commands:

```text
noark status [--config PATH] [--only NAME]... [--json]
noark run [existing options] [--result-json]
```

`status` does not build S3 storage, load credentials, preflight a database,
create directories, migrate state, change a lock file, delete corrupt queue
entries, or hash multi-gigabyte payloads. It reads old/new local state and the
read-only spool snapshot owned by plan 04. Missing local state is a valid
`never_run` observation; malformed/unreadable state is an error.

Return a versioned status document with:

- `observed_at`, host, state/report schema versions and snapshot consistency.
- Current running state (`true`, `false`, `unknown`), active run ID and start
  time when available, plus stale-marker observations.
- Latest finalized invocation result, without confusing it with an active one.
- Per source: last attempt, last successful artifact per tier, age, due now,
  and next scheduled attempt where calculable.
- Queue counts and bytes by pending/quarantined/orphaned/report entry class;
  oldest pending capture, next policy action and unresolved incidents.
- Local filesystem availability/reserve observations supplied by plan 04.

Treat the operating-system lock as authoritative for a running writer when
it can be observed without creating anything. Use a read-only open of an
existing lock file and a narrowly scoped lock probe appropriate to the
supported platform. Never unlink the lock based on a PID check. Return
`unknown` when permission/platform limitations prevent observation.

State replacement is atomic, but a multi-file snapshot can span an ongoing
run. Label it `best_effort`, include its observation timestamp, and tolerate
entries disappearing between directory enumeration and file reads. Do not
block a backup for the duration of a status command. Limit directory scans
and metadata input sizes; show truncated/detail-omitted status if necessary.

Separate status-query success from backup health. `status` returns 0 when it
successfully reports an unhealthy but readable state; consumers inspect its
health fields. Unreadable config/state or unsupported schema returns 1. Avoid
reusing `run` exit codes to mean something different without documentation.

## Scheduling and time

Add `schedule_timezone` with default `UTC`, emitted in reports/manifests.
The cron expression remains informational; noark does not start its own jobs.
Examples must configure cron or a systemd timer to match the declared timezone.

Compute the next scheduled invocation from the cron expression/timezone and
then evaluate which tiers would be due at that instant using existing UTC
tier boundaries. Daily currently means every invocation, not once per UTC
day. Show that distinction in status rather than reporting a fictitious
midnight deadline.

Test cron day-of-month/day-of-week behavior, DST missing/repeated local times,
month-end clamping, clock moving backward, and future-dated state. The
external observer owns the final policy for whether an expected backup is
late; status can present local expectations but does not assert remote health.

## Milestones and acceptance

1. **H1 — foundation.** Identity, artifact descriptor, report v2, result type,
   state migration and outcome model, with compatibility fixtures.
2. **H2 — truthful persistence and replay results.** Integrate plan 04's queue
   events, record per-key success, distinguish report delivery, and handle
   abnormal termination and unresolved incidents.
3. **H3 — local CLI.** Add read-only human/JSON status and final run JSON,
   selected-source filtering, clock/schedule observations and concise output.
4. **H4 — operator integration.** Update cron heartbeat guidance, add systemd
   examples with explicit handling for code 4, and document exit-code/schema
   migration. Only systemd's skipped-lock outcome may be treated as benign;
   it must still not count as a new backup.

Required tests include same-second and backward-clock run IDs; random-source
failure before uploads; no-work and locked runs; source/upload/report failure
combinations; report spooled versus lost; unavailable local result file;
partial tier success; old replay after a newer artifact; state migration with
unknown historical fields; corrupt/newer state; missing/active/stale lock;
concurrent status scans; absent credentials; source filters; and no stdout
logs mixed into the final JSON.

Verify status performs zero storage calls, starts no source process and does
not alter any inspected filesystem entry. Assert network-call allowlists for
real runs remain write-only. Include fixtures with errors containing mock
credential-shaped values and verify sanitized outputs without printing them.

All four shared gates must pass. Acceptance requires a skipped run never
passing the documented success-heartbeat predicate, replay updating the
correct historical tier record, and status producing useful output with no
credentials and no network. Remote reports and final results must have
documented, consistent meanings across report-delivery failure.

## Session handoff

> Implement the selected milestone of plan 03, starting with H1 when the shared
> contracts are absent. Read plans/README.md, AGENTS.md and the current working
> tree. Keep configuration/state/report compatibility explicit and preserve
> source capture time during replay. Do not create a second spool scanner or
> change the write-only storage boundary. Test real outcome combinations and
> side-effect-free status, update schema/exit-code/operator docs, and record
> verified and unavailable checks. Do not commit or push unless requested.
