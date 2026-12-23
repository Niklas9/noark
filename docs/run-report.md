# Run report

Every `noark run` that gets past the lock writes one JSON document describing
what happened:

```
runs/{host}/{YYYY-MM-DDTHHMMSSZ}-{32 lowercase random hex characters}.json
```

Reports are add-only history: one object per run, never overwritten, named
with the same run ID as the backup objects of that run. They exist so that
something **outside** the host can verify that backups ran, how long they
took, and how large they were, by reading the bucket alone. The
[manifest](manifest.md) complements them: it says what *should* exist
(sources, schedule, grace); reports say what *did* happen.

A report is written for failed runs too, which is the point: a run where
`pg_dump` broke produces `"work_outcome": "source_failed"` with the error text. If
the bucket itself is unreachable the report is spooled with the artifacts and
uploaded by the next successful run, under its original name, when the queue entry remains available. Local I/O failures or queue
local disk loss can still lose a report. Expiry now quarantines queued bytes. The only run that leaves no report is one that could not start at
all (invalid config, or another run holding the lock).

## Example

```json
{
  "schema_version": 2,
  "noark_version": "0.1.0",
  "host": "app1",
  "run_id": "2026-09-21T031502Z-0123456789abcdef0123456789abcdef",
  "schedule": "15 3 * * *",
  "schedule_timezone": "UTC",
  "started_at": "2026-09-21T03:15:02.118Z",
  "finished_at": "2026-09-21T03:17:40.902Z",
  "duration_ms": 158784,
  "only": [],
  "spool_replay": {
    "uploaded": 0,
    "failed": 0,
    "abandoned": 0,
    "duration_ms": 0
  },
  "manifest_uploaded": true,
  "sources": [
    {
      "name": "app-db",
      "type": "postgres",
      "status": "uploaded",
      "error": null,
      "tiers": [
        "daily",
        "weekly"
      ],
      "started_at": "2026-09-21T03:15:02.120Z",
      "duration_ms": 158601,
      "dump_compress_ms": 121300,
      "upload_ms": 37280,
      "uploads": [
        {
          "tier": "daily",
          "key": "daily/app1/app-db/2026-09-21T031502Z-0123456789abcdef0123456789abcdef.pgdump.zst.age",
          "status": "ok",
          "duration_ms": 18710,
          "error": null
        },
        {
          "tier": "weekly",
          "key": "weekly/app1/app-db/2026-09-21T031502Z-0123456789abcdef0123456789abcdef.pgdump.zst.age",
          "status": "ok",
          "duration_ms": 18570,
          "error": null
        }
      ],
      "artifact": {
        "bytes_uncompressed": 1288490188,
        "bytes_compressed": 241172480,
        "compression": {
          "method": "zstd",
          "level": 3
        },
        "encrypted": true,
        "sha256": "9f2c…",
        "tool": "pg_dump (PostgreSQL) 16.4 (Debian 16.4-1.pgdg120+2)",
        "artifact_id": "2026-09-21T031502Z-0123456789abcdef0123456789abcdef/app-db",
        "run_id": "2026-09-21T031502Z-0123456789abcdef0123456789abcdef",
        "host": "app1",
        "source": "app-db",
        "source_type": "postgres",
        "captured_at": "2026-09-21T03:15:02.120Z",
        "bytes_stored": 241233003,
        "encryption": {
          "method": "age",
          "recipients": ["4b1e…"]
        },
        "extension": "pgdump.zst.age"
      }
    }
  ],
  "work_exit_code": 0,
  "work_outcome": "success"
}
```

## Fields

All timestamps are RFC 3339 in UTC. All durations are whole milliseconds
measured with a monotonic clock, so they are unaffected by clock adjustments.

### Run

| Field | Type | Meaning |
|-------|------|---------|
| `schema_version` | integer | `2`. New fields may be added without changing it; a rename or removal increments it. Ignore fields you do not know. |
| `noark_version` | string | Version that produced the report. |
| `host` | string | `noark.host` from the config. |
| `run_id` | string | UTC timestamp plus 128 random bits, allocated once after locking. Equals the report filename without `.json`. Sort by `started_at`, not by the opaque suffix. |
| `schedule` | string | Cron expression from the config. Delay = `started_at` minus the most recent scheduled time at or before it. |
| `started_at`, `finished_at` | timestamp | Start and end of the run. |
| `duration_ms` | integer | Whole run, including spool replay and the manifest upload (not the upload of the report itself). |
| `work_exit_code` | integer | Outcome before report delivery: 0, 2 or 3. A report delivery failure can change the final process exit status. |
| `work_outcome` | string | `success`, `source_failed`, `upload_spooled` or `incident`, describing work before report delivery. |
| `only` | string array | The `--only` filter; empty means all sources. A filtered run is not a full backup. |
| `spool_replay` | object | Leftovers retried at the start: `uploaded`, `failed` (pending), `quarantined`, per-key `events`, and `duration_ms`. Deprecated `abandoned` remains zero for new writers. Events retain original artifact/capture facts and separate destination acknowledgement times. An event's `reason` is null or `insufficient_upload_budget`. |
| `manifest_uploaded` | bool or null | `null` when nothing reached the bucket, so no manifest was due. |
| `sources` | array | One entry per selected source, in config order. |

### Source

| Field | Type | Meaning |
|-------|------|---------|
| `name`, `type` | string | As configured. `type` is `postgres`, `sqlite`, `duckdb` or `files`. |
| `status` | string | `uploaded`: every due tier is in the bucket. `spooled`: the dump succeeded, at least one upload did not, the artifact waits on the host. `failed`: production or local spooling failed; see `error`. `not_due`: no tier was due, nothing was done. |
| `error` | string or null | Set when `failed`. At most 500 characters. Contains bounded diagnostics; external tool stderr and remote error bodies are omitted to avoid exposing credentials. |
| `tiers` | string array | Tiers due in this run: `daily`, `weekly`, `monthly`. |
| `started_at`, `duration_ms` | | Start and total time for this source. |
| `dump_compress_ms` | integer or null | Time to produce the artifact. Dumping and compressing are one streaming pipeline (`pg_dump` stdout goes straight into zstd), so they cannot be separated. Set even when the dump failed or timed out. |
| `upload_ms` | integer or null | Sum of all upload attempts of this source. |
| `artifact` | object or null | Shared artifact descriptor below. Null until source execution and compression/encryption finalization all succeed. |
| `uploads` | array | One entry per due tier, in order. `status` is `ok`, `failed`, `timed_out`, or `not_attempted` (an earlier tier failed, so this one went straight to the spool). `duration_ms` covers that PUT including retries and bandwidth waits. `error` is null on success, otherwise `upload_failed`, `upload_timeout`, or `insufficient_upload_budget` (the configured rate could not fit the remaining destinations into the remaining deadline, so nothing was sent). |

Fields that were never measured are `null`, not `0`.

### Artifact descriptor

| Field | Meaning |
|-------|---------|
| `artifact_id` | Run ID followed by `/` and source name; shared by every tier copy. |
| `run_id`, `host`, `source`, `source_type` | Original producer/run identity. |
| `captured_at` | Start of the source attempt, before opening it. Approximate capture time, not upload completion. |
| `bytes_uncompressed` | Raw source bytes. |
| `bytes_compressed` | zstd bytes before encryption. |
| `bytes_stored` | Final object size, including age overhead. |
| `compression` | `{"method": "zstd", "level": N}`. |
| `encrypted`, `encryption` | Always true/`{"method": "age", "recipients": ["SHA-256 identifier", ...]}`: every artifact is age-encrypted to post-quantum (`age1pq1…`) recipients. Reports from older noark versions may hold false/null. |
| `sha256` | SHA-256 of the final stored bytes, including encryption. |
| `tool` | External tool/version, or null for built-in sources. |
| `extension` | Actual suffix, for example `pgdump.zst.age`. |

The same descriptor is saved in new queue entry records and local `last_run.artifact`.
Legacy records without it remain readable and have unknown artifact details.
Replay preserves original ciphertext, keys and metadata. Per-tier state and
final invocation JSON are implemented. Per-key replay state updates remain
part of the queue lifecycle work in plan 04.

### Reading older reports

Version 1 has flattened source fields. Its `bytes_compressed` means stored
object size, and its artifacts are unencrypted: normalize that value to both
`bytes_compressed` and `bytes_stored`, with `encryption: null`. Version 2 puts
these fields under `sources[].artifact`; do not silently interpret the schemas
as identical. Version 1's `exit_code`/`status` also cannot reliably describe
its own report delivery. Reject unknown future schema versions.

## Object metadata

The same key facts are also on every backup object, so a single `HEAD` is
enough to check one object without fetching the report:

| Header (`x-amz-meta-…`) | Example |
|--------------------------|---------|
| `noark-version` | `0.1.0` |
| `noark-host` | `app1` |
| `noark-source-name` | `app-db` |
| `noark-source-type` | `postgres` |
| `noark-sha256` | hash of the object |
| `noark-bytes-uncompressed` | `1288490188` |
| `noark-bytes-compressed` | `241172480` |
| `noark-bytes-stored` | final object length |
| `noark-encryption` | `age` (older noark versions also wrote `none`) |
| `noark-recipients` | comma-separated public-recipient SHA-256 identifiers |
| `noark-compression` | `zstd-3` |
| `noark-started-at` | `2026-09-21T03:15:02.120Z` |
| `noark-dump-ms` | `121300` |
| `noark-tool` | `pg_dump (PostgreSQL) 16.4` |

The stored size is the object's own `Content-Length`. Upload time cannot
be in the metadata, because metadata is sent before the upload finishes.

## Consuming reports

The consumer runs elsewhere with its own key: list and read, nothing more
(`ObjectStorageReadOnly` on Scaleway). A sketch with `boto3` and `croniter`:

```python
import json
from datetime import datetime, timedelta, timezone

import boto3
from croniter import croniter

s3 = boto3.client("s3", endpoint_url="https://s3.fr-par.scw.cloud", region_name="fr-par")
BUCKET, HOST = "acme-backups", "app1"


def reports(since: datetime):
    """Enumerate report history, including reports delivered late by replay."""
    pages = s3.get_paginator("list_objects_v2").paginate(
        Bucket=BUCKET, Prefix=f"runs/{HOST}/"
    )
    for page in pages:
        for obj in page.get("Contents", []):
            report = json.load(s3.get_object(Bucket=BUCKET, Key=obj["Key"])["Body"])
            if report["schema_version"] != 2:
                raise ValueError("normalize legacy reports before using this v2 sketch")
            if parse(report["started_at"]) >= since:
                yield report


def parse(ts: str) -> datetime:
    return datetime.fromisoformat(ts.replace("Z", "+00:00"))


now = datetime.now(timezone.utc)
recent = sorted(reports(now - timedelta(days=2)), key=lambda r: parse(r["started_at"]))
full = [r for r in recent if not r["only"]]           # ignore manual partial runs

# 1. Did it run? The latest scheduled time must be covered by a report.
schedule = full[-1]["schedule"] if full else "15 3 * * *"
expected = croniter(schedule, now).get_prev(datetime)
grace = timedelta(hours=6)                             # `grace` from the manifest
ran = [r for r in full if parse(r["started_at"]) >= expected]
if not ran and now > expected + grace:
    print(f"ALERT: no run since {expected:%Y-%m-%d %H:%M} UTC")

for r in ran:
    # 2. Delay against the schedule.
    started = parse(r["started_at"])
    due = croniter(r["schedule"], started + timedelta(seconds=1)).get_prev(datetime)
    print(f"{r['run_id']}: status={r['work_outcome']} delay={(started - due).total_seconds():.0f}s "
          f"took={r['duration_ms'] / 1000:.0f}s")
    if r["work_outcome"] != "success" or r["spool_replay"]["abandoned"]:
        print("ALERT:", [(s["name"], s["status"], s["error"]) for s in r["sources"]])
    # 3. Size and timing per source, for trending.
    for s in r["sources"]:
        if s["status"] == "uploaded":
            a = s["artifact"]
            print(f"  {s['name']}: {a['bytes_stored']} bytes "
                  f"(raw {a['bytes_uncompressed']}), dump {s['dump_compress_ms']} ms, upload {s['upload_ms']} ms")
```

Things worth alerting on: no report within `grace` of the scheduled time,
`work_outcome != "success"` two runs in a row, `spool_replay.abandoned > 0`,
`artifact.bytes_uncompressed` dropping sharply against the trailing average (an empty or
truncated database dumps quickly and small), and `dump_compress_ms` growing
towards `upload_timeout`.

A report proves that noark ran and what it measured on a host that may be
compromised; it does not prove the object is intact. For that, have the
worker `HEAD` the object named in `uploads[].key` and compare its size with
`artifact.bytes_stored`, and occasionally download one and check
`artifact.sha256`. Decryption, decompression and a complete database restore
provide additional evidence; none is implied by a successful upload.

## Retention

Report size grows with the source, tier and recipient counts. `examples/lifecycle-scaleway.json` expires
`runs/` after 400 days, which keeps a year of history for trends.

## Final invocation results

`noark run --result-json` writes exactly one schema-v1 JSON document on stdout;
logs stay on stderr. Its `work` field is the remote report, while `exit_code`
is the final process outcome after report delivery and local persistence.
`report_delivery` is `uploaded`, `spooled`, `lost` or `not_attempted`. `reasons`
retains all contributing bounded categories. An invalid setup may have no run ID.
A lost report caused by local persistence failure returns code 1.

`work_outcome` is `completed`, `not_due`, `skipped_locked` or `failed`.
`backup_complete` requires fresh source work and every due destination of the
selected sources to succeed; `full_backup_complete` also requires no `--only`.
Report delivery can fail even when those predicates are true. No-work, replay-only
and skipped invocations never claim fresh completion.

The owner atomically saves a private `last-result.json`. If that fails, stdout
reports code 1 and `local_result_saved: false`, and the active marker remains.
A busy-lock invocation returns code 4 and never replaces the owner's result.

For a success heartbeat, preserve the actual command status and inspect both
the full-scope predicate and final code. For example, in a private temporary
directory, with the caller responsible for the notification command:

```sh
noark run --result-json > result.json
status=$?
if [ "$status" -eq 0 ] && jq -e '.full_backup_complete and .exit_code == 0' result.json >/dev/null; then
    printf '%s\n' 'Fresh full backup completed; eligible for a success heartbeat'
fi
exit "$status"
```

These predicates establish writer acknowledgements, not independent remote
integrity or recovery evidence.

Queue incidents are included in `incidents`, with stable IDs, entry IDs, bounded
reason categories, detection time and resolution (`open`, `acknowledged`,
`delivered`). Repeated failures after resolution reopen the incident and retain
a reopen count/time. Open incidents are never silently evicted; resolved history
retains the most recent 100 records and a cumulative compacted count locally.
Quarantine means bytes may remain recoverable, not proven permanent loss.
A remote acknowledgement followed by local cleanup failure remains `uploaded`
in final report delivery, but the invocation exits 1 (`local_queue_failure`).
