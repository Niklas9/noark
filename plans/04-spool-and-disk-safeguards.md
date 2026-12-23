# Plan 04: Spool and disk safeguards

Status: S1–S5 implemented, including capacity, cancellation and the scripted local outage/capacity exercise. Docker/write-only MinIO and real-provider exercises remain unverified in this environment.
Prepared 2026-10-12. Read the [shared contracts](README.md) first.

## Outcome and failure policy

Failed uploads remain recoverable without allowing an unlimited local backlog
to exhaust the application host's disk. Operators can see what is pending,
verify it, understand why retrying stopped, and explicitly resolve incidents.
No maintenance operation lists, reads, copies or deletes remote objects.

The recommended policy is to stop admitting new backup artifacts when the
configured capacity budget is exhausted, preserve existing complete artifacts,
and report failure. Expired or suspect entries move to quarantine. Quarantine
counts against the same budget; it does not create free space. Automatic
deletion of the oldest backup to make room is outside the first release.

This expands the five safeguards discussed: free-space checks, backlog
limits, visibility, integrity checks and explicit expiry handling. Durable
staging and crash recovery are prerequisites for those safeguards to be
trustworthy.

## Original implementation and change surface

Read [spool.rs](../src/spool.rs) and its sibling tests,
[pipeline.rs](../src/pipeline.rs), [state.rs](../src/state.rs),
[commands/run.rs](../src/commands/run.rs), and
[commands/check.rs](../src/commands/check.rs).

Today a queued artifact consists of `<id>.zst` and `<id>.json`. `add` moves
data before saving its sidecar; a crash can leave untracked data. `list`
deletes corrupt sidecars and their payloads, so it is not a safe inspection
primitive. Replay removes old entries after seven days or ten attempts and
does not hash-check payloads. Successful keys are saved only after the replay
loop, leaving a larger crash window. `move_file` falls back to copy/delete
after any rename error, not specifically a cross-device move.

Reports also use this queue but are JSON, despite the `.zst` data filename,
and lack the backup hash metadata. Do not write a migration that assumes
every existing queue entry is a compressed database archive.

Plan 03/H1 supplies identities, descriptors, incidents in results and the
state-recording interface. This plan owns the queue scanner, mutation
protocol, migration, capacity accounting and maintenance CLI. Status and
progress consume those interfaces rather than implementing parallel scanners.

## Configuration and defaults

Proposed example; sizes are examples, not measurements of this deployment:

```toml
[disk]
min_free_bytes = "1GiB"
initial_artifact_estimate = "256MiB"
estimate_margin_percent = 25

[spool]
max_bytes = "20GiB"
control_reserve_bytes = "16MiB"
max_age = "7d"
max_attempts = 10
expiry_action = "quarantine"
```

Default `min_free_bytes` to 1 GiB, initial estimate to 256 MiB and margin to
25%. Omitted `max_bytes` means no administrative byte cap; the free-space
floor still applies. This avoids silently breaking existing artifacts larger
than an arbitrary default cap. Recommend setting an explicit budget in
deployment examples. Default control reserve to 16 MiB and require it to be
smaller than a configured cap.

Retain seven days/ten attempts as default retry thresholds but change their
action to quarantine. Accept `false` to disable either threshold; reject zero
or negative numeric limits. The first release accepts only `quarantine` as
the expiry action. Explain the behavior change in release/configuration docs.

Use one strict byte-size parser for these fields and plan 05's resource
settings, with checked arithmetic and documented decimal/binary units. Unknown
keys remain errors. A deployment that cannot accommodate the default free
floor must explicitly choose a smaller positive floor; never silently ignore
failed disk probes.

## Queue format and durable lifecycle

Use schema-versioned entries and a neutral payload filename:

```text
state_dir/spool/
  staging/<entry-id>/entry.json + payload
  pending/<entry-id>/entry.json + payload
  quarantine/<entry-id>/entry.json + payload
  incidents.json
```

Entry metadata contains schema version, entry kind (`backup` or `run_report`),
artifact/report identity, created/capture time, stored size and SHA-256,
remaining destinations, attempts, last attempt/error, destination identity,
and lifecycle reason. File locations derive from validated directory names,
never a freely supplied path inside JSON. The actual remote archive suffix
lives in the descriptor/keys, not the local payload filename.

The normal source lifecycle becomes:

1. Admit the attempt under capacity limits and the existing writer lock.
   Create a private staging directory on the spool filesystem.
2. Produce compressed/optionally encrypted output directly into its payload.
   A staging entry is not replayable while production is incomplete.
3. After source success and all stream finalizers, write the complete
   descriptor and remaining keys, sync payload and metadata, and sync the
   directory. Atomically rename the entry into `pending`, then sync its parent.
4. Upload using the same pending-entry machinery used for replay. A normal
   first upload simply happens immediately after promotion.
5. On each remote acknowledgement, durably record that destination in source
   state through plan 03's interface, then durably remove its pending key.
6. When no destinations remain, persist a delivered/completed entry state
   before unlinking its files. Recovery can then distinguish cleanup leftovers
   from incomplete backups.

This removes the copy from the normal compression-to-spool path. Raw source
temporary copies still use `temp_dir`; preserve that distinction in config
docs. Keep complete pending files until delivery is recorded. Destructors may
clean incomplete staging but must not erase a promoted entry when a later
operation fails.

All mutations, replay, migration, acknowledgements and maintenance commands
take the same writer lock. The read-only scanner takes no destructive action.
Use owner-only permissions for newly created spool directories/files and
validate unsafe pre-existing paths. Do not follow symlinks out of the managed
tree. Reject traversal IDs, mismatched sidecar IDs and unsupported schemas.

On startup inspect leftovers: recover a fully finalized staged entry only
when its durable metadata and payload validation prove it ready; quarantine
incomplete/ambiguous data. Retry cleanup for entries already marked delivered.
Do not infer completeness from a filename, nonzero length or a zstd header.

A crash after a remote PUT but before local acknowledgement may repeat that
PUT to its original key. Preserve at-least-once semantics and bucket
versioning; do not add a remote existence probe. Keep per-key replay events
so plan 03 can report exactly what was confirmed.

## Free-space admission and runtime limits

Introduce an injectable `DiskProbe` that reports bytes available to the
current process, filesystem identity and inode availability when supported.
Use the filesystem containing each actual destination directory. A missing
directory may require probing its nearest existing ancestor during validation;
normal run setup creates it before final admission.

Estimate the next artifact from the previous stored size plus margin, with
the initial estimate when no usable history exists. Consider pending encrypted
overhead through stored size. For sources that create raw temporary copies,
also estimate their raw staging requirement from available source metadata
and/or previous uncompressed size. Check both `temp_dir` and the spool
filesystem; when they are the same filesystem, combine simultaneous needs
rather than treating the free bytes as two independent budgets.

An estimate is advisory admission evidence, not a guarantee. Data can grow,
compression can vary, and other processes can allocate space. Protect the
actual controlled artifact writes with a bounded writer: before each bounded
chunk, enforce the remaining managed byte budget and periodically re-probe
free space. Leave the configured free floor plus control reserve available
for new payload writes. Control records can use their reserve while still
respecting the free floor.

Account for pending, quarantined and staged payloads, their metadata,
incidents and leftover migration files. Count bytes already staged once;
reservations for estimated future writes must be released/converted as writes
occur, not counted twice. Include the simultaneous old/new metadata files
needed for atomic replacement and temporary copies needed for migration.
Expose logical managed bytes and actual filesystem
free space separately. Sparse files, allocation overhead and unrelated
processes mean a logical byte cap is not a filesystem quota.

If a write or source fails with ENOSPC, preserve existing complete entries,
stop the current source, clean up its incomplete output where possible, and
report a source failure plus a disk reason. Continue only sources whose
admission succeeds; do not repeatedly attempt a known-impossible allocation.
Replay existing artifacts before producing more, since successful replay may
free managed space.

SQLite/DuckDB raw staging and external tools cannot be made strictly bounded
merely by wrapping the final compressed writer. Add cooperative cancellation
and disk polling where supported, and terminate/reap external children. For
SQLite, replace an uninterruptible whole-copy worker with bounded backup steps
that observe cancellation; await worker termination before declaring cleanup
complete. Dropping a `spawn_blocking` handle does not stop its disk writes.
State the limit honestly. Strong host-wide disk isolation requires a dedicated
filesystem or quota configured by the operator. Do not promise that a free
space estimate prevents all disk exhaustion.

If the report/control reserve also runs out, emit the final failure on stderr
and expose it locally where possible. Do not delete a backup to save a report,
recursively spool reporting failures, or return success because the failure
could not be recorded remotely.

## Integrity, expiry and incidents

Before replay, validate size and SHA-256 of the complete stored payload. Hash
ciphertext for encrypted artifacts; no private key is needed. Compare against
the digest recorded at production, not a new digest silently accepted after
corruption. Bound memory and cancellation while hashing. The writer lock and
private directory prevent cooperating writers from changing the entry during
verification/upload; document that this does not defend against a compromised
root process modifying local files concurrently.

Quarantine size/hash mismatches, missing payloads, malformed metadata and
unknown entry formats without attempting their remote upload. Preserve
surviving bytes and a separate valid incident record when the original
metadata cannot be parsed. Read-only status must still display these entries.

Evaluate expiry from original creation time. Exactly at the age threshold
is still eligible, matching current behavior; greater age quarantines it.
Check attempts before the next attempt, increment and persist immediately
before starting network work, and count one replay pass of an entry rather
than each internal HTTP retry. Negative age caused by clock movement is an
anomaly, not grounds to delete an entry. Apply the configured policy to
backup/report entries explicitly; a monthly destination does not become
disposable merely because its daily counterpart's nominal lifetime elapsed.
Local queue expiry is independent of bucket lifecycle expiration. An artifact
that never reached the bucket cannot already have expired there, and delayed
upload can shift the eventual object's lifecycle dates.

Quarantine, missing/corrupt payloads and intentional discards create durable
incidents with stable IDs, reason, entry/artifact identity, detection time and
resolution/acknowledgement state. Surface unresolved incidents in status,
reports and code 5. Do not report quarantine as permanent loss when bytes
remain available; distinguish `quarantined` from `discarded` or `missing`.

Bound incident storage by compacting acknowledged records into cumulative
counters and a bounded recent-history window. Never evict unresolved incident
information silently to stay within that window; stop admission and signal a
control-capacity problem instead.

## Operator commands and visibility

Proposed commands, reusing one scanner and replay engine:

```text
noark spool list [--json]
noark spool verify [--id ID] [--json]
noark spool retry --id ID [--allow-expired]
noark spool discard --id ID --confirm
noark spool acknowledge --incident ID
```

List/verify do not need storage credentials and do not mutate the queue.
Verify hashes requested entries and reports problems; normal replay or an
explicit mutation performs quarantine. List includes kind, source, capture
age, bytes, remaining keys, attempt count, last error, encryption state and
policy eligibility. Plan 03 status embeds an aggregate snapshot from the same
implementation without hashing every payload.

Retry only the selected original keys and bytes; it must not dump new data.
Allow an operator to retry an expired but valid artifact explicitly, preserving
the prior incident history. No force flag can bypass an integrity mismatch.
Discard requires an exact entry ID and explicit confirmation; it removes only
local files and records an intentional-loss incident. Acknowledging an incident
does not claim the backup was uploaded or restore its lost bytes.

Bind new entries to a non-secret destination identity derived from endpoint,
region and bucket. A different current destination is a configuration incident,
not permission to silently upload an old queue into another bucket. An explicit
future rebind workflow is outside this plan. Legacy entries did not record a
destination; migration must label its binding to the current configuration as
an assumption and document that the original destination cannot be recovered.

## Legacy migration and rollback

Inspect the old flat layout before applying expiry. Preserve original keys,
creation time, attempts and bytes. Derive backup facts from saved metadata;
missing historical fields remain null. For legacy backup payloads, require
their existing hash before marking integrity verified. For legacy report
payloads, validate bounded JSON and establish a digest labelled as a migration
baseline; this cannot prove that earlier report bytes were unmodified.

Migrate one entry transactionally under the lock, on the same filesystem.
Keep durable migration markers so recovery knows which layout owns the bytes.
Use same-filesystem renames for ownership transfer, avoid hard links that
would complicate accounting and cleanup, and quarantine ambiguous
duplicates rather than uploading twice from two local entries. A necessary
cross-device copy must reserve both sides, sync and verify the destination,
commit metadata, and only then remove the original. Fallback only for the
specific cross-device error; other rename failures must remain failures.

Unknown newer schemas must remain untouched. After migration, older writers
cannot safely manage the queue. The new reader detects unsupported formats,
but an old binary cannot be retroactively made to enforce that guard. Pin the
deployed writer version and document compatible rollback/recovery; do not
offer deleting the queue as a downgrade procedure.

## Milestones and acceptance matrix

1. **S1 — inspection and format.** Read-only scanner, typed entries/incidents,
   safe path validation and legacy fixtures. Replace destructive `list` use
   before exposing status.
2. **S2 — durable staging and migration.** Transactional directory lifecycle,
   per-key acknowledgement ordering, crash reconciliation and legacy migration.
3. **S3 — capacity.** Disk probes, shared-filesystem estimates, admission,
   bounded writes, accounting and the control reserve.
4. **S4 — replay policy.** Stored-byte verification, expiry/quarantine,
   incident visibility and code 5 integration.
5. **S5 — operator workflow.** List/verify/retry/discard/acknowledge, docs and
   a scripted simulated-outage recovery exercise.

Test with injected disk values and filesystem/network failures, not a real
full disk. Cover unknown initial sizes, highly compressible/incompressible
growth, shared/separate filesystems, quota/probe failure, inode exhaustion
where observable, byte-boundary limits, control reserve exhaustion, encrypted
payloads, JSON report entries, corruption, symlinks/traversal, duplicate IDs,
exact expiry boundaries, attempt accounting, renamed sources/destinations,
missing data and corrupt sidecars.

Inject termination/failure after each durability step and confirm that restart
finds either the original recoverable entry or the committed successor.
Include partial multi-tier success, state-write failure after remote success,
crash before key removal, and cleanup failure after final delivery. Do not
assert filesystem power-loss guarantees from rename-only unit tests; document
what fsync and integration evidence actually establish.

Acceptance: a simulated storage outage reaches its configured budget without
unbounded queue growth, preserves existing complete payloads, produces visible
failure, and resumes delivery after service returns. Corrupt/expired entries
are not uploaded or silently deleted. Status is side-effect-free; all writer
remote calls remain on the upload allowlist. Run the four shared gates and
applicable write-only MinIO integration tests.

## Session handoff

> Implement the selected milestone of plan 04 after reading plans/README.md
> and AGENTS.md. This plan owns spool parsing, migration and mutation; expose
> its snapshot/events for plan 03 rather than duplicating them. Preserve queued
> bytes and original remote keys, use bounded accounting and explicit incident
> outcomes, and test each crash boundary with injected failures. Do not add
> remote reads/deletes or automatic oldest-backup eviction. Record migration
> and capacity limitations honestly. Do not commit or push unless requested.
