# Local status and scheduling

```sh
noark status
noark status --only app-db --json
noark run --result-json
```

`status` requires no storage credentials or network access. It reads bounded
local records and queue metadata without creating directories, migrating state,
hashing payloads or opening source databases. Missing source files therefore do
not prevent inspection. It returns 0 for a readable observation, even when the
backup state needs attention; malformed/unreadable or unsupported records return
1. Use `spool verify` when a stored-byte integrity check is wanted.

The schema-v1 JSON document includes:

| Field | Meaning |
| --- | --- |
| `observed_at`, `host`, `snapshot_consistency` | Observation timestamp and host; consistency is `best_effort` because a writer can replace records during the query. |
| `state_schema_version`, `report_schema_version` | Observed state format (null if absent, 1 for unversioned legacy records) and supported report format. |
| `running` | `true`, `false` or null/unknown, based on a brief read-only probe of the existing OS lock. No lock file is created or unlinked. |
| `active_run`, `stale_active_marker` | Active attempt identity/scope when recorded; a marker with an unlocked writer is stale evidence, not a running process. `active_run.progress` is the owner's latest [progress sample](config.md#progress) (null before the first one), with its own `observed_at`; a stale marker's sample is old. |
| `last_result` | Latest finalized invocation, separate from any active attempt. Historical external diagnostic strings are omitted from this view. |
| `never_run`, `attention_required` | Local observations, not evidence of remote integrity. Inspect the detailed source/queue/result fields. |
| `sources[].tiers` | Nullable destination facts, capture age and future-time anomaly for each tier. Unknown historical keys/upload times stay null. |
| `sources[].due_now`, `due_at_next_attempt` | Tiers due now and at the next scheduled attempt, evaluated using UTC tier boundaries. Daily means every invocation. |
| `schedule_timezone`, `next_scheduled_at` | Declared IANA timezone (default UTC) and next cron occurrence, or null if none can be calculated. |
| `queue` | Shared scanner counts, logical bytes, original creation/capture times, policy actions, truncation and incidents. Payload integrity is not inferred from a readable sidecar. |
| `remote_health` | Always `not_checked`; the companion reader owns independent remote checks. |

A successful read of old state does not write a migration copy. Invalid state
is not reset automatically. Preserve the original when investigating or
recovering it; restoring an older state copy can cause repeated uploads.

## Scheduler behavior

Noark does not launch its own scheduled jobs. Match the external scheduler to
`noark.schedule` and `noark.schedule_timezone`. Status uses the installed cron
evaluator: fixed-time jobs in a DST gap move to the first valid instant, fixed
times in a repeated hour occur once at the earlier instant, and interval jobs
can occur in both repetitions. Day-of-month and day-of-week constraints use OR.
External cron/systemd behavior can differ; use UTC or verify that scheduler's
transition policy. Linux tests exercised these cases and month-end clamping;
no BSD scheduler or service-manager deployment was exercised here. The systemd
unit syntax passed `systemd-analyze verify` using a temporary copy with the local
build path; `/usr/local/bin/noark` is not installed in this environment.

[The cron example](../examples/crontab.txt) works with an externally configured
timezone. [The systemd service](../examples/systemd/noark.service) and
[timer](../examples/systemd/noark.timer) are Linux examples with an explicit UTC
calendar. They assume a dedicated `noark` user, readable source data/tools and
credentials, `state_dir = "/var/lib/noark"`, and
`temp_dir = "/var/lib/noark/tmp"`. Review paths, permissions, memory limits and
the overall timeout for the deployment; [resource use](config.md#resource-use)
separates application settings from these service-manager controls. A memory ceiling can terminate a run;
it does not replace graceful application limits or adequate disk capacity.

The service treats only exit 4 (another writer holds the lock) as an additional
benign service exit. It still performed no backup. Do not attach a success
heartbeat to service success or `OnSuccess=` alone.

## Success heartbeats

Keep stdout JSON separate from stderr logs. Preserve the process status and
require both fresh full-scope completion and final code 0:

```sh
#!/bin/sh
umask 077
result_dir=$(mktemp -d) || exit 1
trap 'rm -rf "$result_dir"' EXIT HUP INT TERM
noark run --result-json > "$result_dir/result.json"
status=$?
if [ "$status" -eq 0 ] &&
   jq -e '.full_backup_complete and .exit_code == 0' "$result_dir/result.json" >/dev/null
then
    printf '%s\n' 'Fresh full backup completed; eligible for the configured heartbeat'
    # Invoke your notification command here.
fi
exit "$status"
```

No-work, replay-only, filtered and busy-lock invocations do not satisfy this
predicate. Report delivery or local persistence failure prevents a success
heartbeat even if backup object uploads succeeded. The predicate describes
writer acknowledgements, not independently verified or restored data.
