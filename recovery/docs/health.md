# Health checks and verification

## `check`

```bash
noark-recovery check [--host HOST] [--source SOURCE] [--json]
```

`check` evaluates every selected inventory source from the ledger alone: it
makes no network request. Run `scan` first (or on its own schedule) so the
catalogue is current; a stale or failed catalogue makes the result unknown.

Each source has separate dimensions. A source is `satisfied` only when every
dimension is `ok`; the command exits 0 when all selected sources are
satisfied and 2 otherwise.

| Dimension | `failing` / `unknown` reasons | Meaning |
|-----------|-------------------------------|---------|
| `catalogue` | `never_scanned`, `catalogue_stale`, a scan failure such as `access_denied`, `storage_unavailable` or `listing_contains_invalid_key` (the bucket owner must rename or remove a key with an empty path segment) | The last complete scan of the host is older than `companion.max_catalogue_age`, or the last attempt could not see everything. Always `unknown`, never `ok`, in those cases. |
| `freshness` | `no_backup_found`, `missing_scheduled_backup`, `backup_too_old`, `capture_in_future` | With `daily = true`, the newest present artifact must be captured at or after the latest scheduled occurrence whose grace has elapsed (less 5 minutes, or half the schedule interval when that is shorter). `max_backup_age` adds an age bound. Before `expected_since` it is `ok` with `pending_first_backup`. `capture_in_future` replaces the other reasons when a backup arrived in time but its capture time cannot be believed: check the writer's clock. |
| `tiers` | `tier_missing:daily,weekly,...` | Each expected tier needs a present copy: daily for the due occurrence, weekly/monthly for the current UTC period once its first scheduled run plus grace has passed, otherwise for the previous period. |
| `encryption` | `encryption_policy_violated`, `encryption_unknown` | The newest present artifact must be encrypted; noark writes nothing else. Whether it is encrypted to post-quantum recipients only is established by `verify`, which fails anything else with `not_post_quantum`. |
| `incidents` | `writer_incident_open`, `source_failed_reported`, `no_report` | Open incidents in the host's newest report, or a failed status for this source in the newest report that included it. An incident stays until a later report shows it resolved. |
| `inventory` | `inventory_mismatch` | The writer's manifest disagrees with the inventory (schedule, schedule timezone, grace, tiers, sources), or is missing or unreadable. Manifests from writers older than schedule timezones declare none and are compared as UTC. Re-evaluated on every scan. |
| `anomalies` | `anomalies_present`, `unreadable_documents` | Unacknowledged anomalies for this host or source, such as `unexpected_object_key`, `unexpected_report_key`, `report_entry_rejected`, `conflicting_digest`, `object_replaced`, `unexpected_source`. Only reports the companion could not parse give `unknown`. Clear one with `acknowledge` after investigating; it stays cleared until what it names changes (see below). |
| `verification` | `never_verified`, `verification_stale`, `verification_failed` | Only when `max_verification_age` is set: the newest artifact whose stored bytes were verified must have been captured within that age, and the newest artifact's latest verification must not have failed. |
| `restore` | `never_restored`, `restore_stale`, `restore_failed` | Only when `max_restore_age` is set: the same rule for restore drills, requiring passed assertions when an assertion set is configured. |

Ages are measured from the artifact's capture time, so evidence about an old
backup cannot make the newest one look verified or restorable, and an old
backup replayed today is still old. Backup age is an observed recovery-point
age, not transaction-level point-in-time recovery.

Capture times come from the writer's clock. A capture starts before its
upload, so a capture time more than an hour after the storage provider's
upload time of its earliest present copy (or after the evaluation time) is
not believed: that artifact counts for no dimension, even after its claimed
time has passed. Its copies still count as unverified until `verify` has
checked their bytes.

Every evaluation is persisted. `changed` is true on a dimension whose state
or reason differs from the previous evaluation, so a wrapper can notify on
new failures and recoveries without repeating unchanged health. The JSON
document (`schema_version: 1`) contains `evaluated_at`, `satisfied` and, per
source, `newest_capture`, `expected_capture_after`, `unverified_destinations`,
`oldest_unverified_capture`, the dimensions and the recorded anomalies.

```bash
noark-recovery acknowledge --host HOST --kind KIND --subject SUBJECT
```

clears one recorded anomaly. The ledger keeps it with the time of the
acknowledgement, and `check` leaves it out from then on. Scans keep seeing
some anomalies: a key outside the expected layout is listed again on every
scan for as long as it exists, and an object-locked bucket may not let anyone
remove it. An acknowledged anomaly that a scan records again stays cleared
while what it names is unchanged: the entity tag of the object or report it is
about, or the two disagreeing digests. New bytes under that key, another
replacement of the object, a rewritten report or another conflicting digest
raise it again, and a new key or subject is a new anomaly. An
`unexpected_source` names only a source, so it stays cleared while reports
keep naming that source; the `inventory` dimension still reports the mismatch
when the manifest lists it. Manifest disagreements cannot be acknowledged:
`acknowledge` refuses them, and they disappear when the manifest or inventory
is corrected.

## `verify`

```bash
noark-recovery verify [--host HOST] [--source SOURCE] [--key KEY] [--no-decode] \
    [--max-bytes SIZE] [--max-duration DURATION] [--json]
```

`verify` downloads present stored objects into private scratch space, pinned
to the version or entity tag the catalogue observed, and checks them:

| Level | Work performed | What it establishes |
|-------|----------------|---------------------|
| `observed` | Listed with the expected size; no trusted digest exists | The object was accessible |
| `stored_bytes_verified` | Download, length and SHA-256 compared with the report or metadata | The downloaded bytes match the recorded digest |
| `decoded` | The age header must name only hybrid post-quantum recipients (`mlkem768x25519`, plus age's random `-grease` stanzas); then age decryption and a complete zstd decode | The archive is post-quantum encrypted and can be decoded |

Higher levels (`restored`, `assertions_passed`) come from drills. Each stored
object is verified on its own: a weekly copy of the same artifact is a
separate download. Objects never attempted go first, newest capture first,
then those whose last attempt is oldest. `verification.max_bytes` and
`max_duration` bound each run; work that does not fit is counted as
`deferred` and is visible in `check` as unverified copies.

Outcome reasons: `hash_mismatch`, `size_mismatch`, `decoded_size_mismatch`,
`encryption_mismatch`, `not_post_quantum` (plain zstd, classical X25519 or any
other recipient type), `decryption_failed`, `decode_failed` and
`no_matching_identity` mark the bytes as failed. `object_changed`,
`object_missing`, `access_denied`, `object_archived`, `storage_unavailable`,
`decode_unavailable` (encrypted, no identity configured), `decode_limit_exceeded`,
`no_expected_digest` and `budget_exhausted` mean the evidence is unavailable
this time. The command exits 0 when every attempt reached the requested
level (`decoded`, or `stored_bytes_verified` with `--no-decode`) without
failure; deferral alone does not fail it.

Decoded output is discarded; only its length is compared with the recorded
raw size. Private identities come from `companion.identity_files`, files only
their owner can access; they are never printed. Only post-quantum identities
(`AGE-SECRET-KEY-PQ-1…`, from `age-keygen -pq` in age 1.3 or later) load:
age's classical code is not compiled into this program, so an X25519
identity file is rejected as invalid. A hash and the metadata
next to it are written by the same host: matching them is not proof against
an attacker who can replace both. Immutability and the separately controlled
inventory are the controls for that.
