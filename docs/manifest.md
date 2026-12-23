# Manifest schema

After every run that reached the bucket, noark overwrites
`manifest/{host}/manifest.json`. It is the only object noark intentionally
overwrites; enable bucket versioning to keep the history. `noark manifest`
prints the document a run would upload.

The manifest is JSON so an observer written in any language can parse it with
the standard library.

```json
{
  "noark_version": "0.1.0",
  "host": "app1",
  "schedule": "15 03 * * *",
  "schedule_timezone": "UTC",
  "grace": "6h",
  "generated_at": "2026-09-11T03:15:42Z",
  "tiers": { "daily": true, "weekly": "sun", "monthly": 1 },
  "sources": [
    {
      "name": "app-db",
      "type": "postgres",
      "key_prefix": "daily/app1/app-db/",
      "last_run": {
        "at": "2026-09-11T03:15:42Z",
        "key": "daily/app1/app-db/2026-09-11T031542Z.pgdump.zst.age",
        "bytes": 48213344,
        "sha256": "…"
      }
    },
    {
      "name": "uploads",
      "type": "files",
      "key_prefix": "daily/app1/uploads/",
      "last_run": null
    }
  ]
}
```

| Field | Type | Meaning |
|-------|------|---------|
| `noark_version` | string | Version of the noark that wrote the manifest. |
| `host` | string | `noark.host` from the config. |
| `schedule` | string | Five-field cron expression, verbatim from the config. |
| `schedule_timezone` | string | IANA timezone `schedule` is evaluated in, verbatim from the config (`UTC` by default). Absent from manifests written before the setting existed. |
| `grace` | string | Grace period, verbatim from the config (`6h`, `90m`, …). |
| `generated_at` | RFC 3339 UTC | When the manifest was built. |
| `tiers.daily` | bool | Whether `daily/` is written. |
| `tiers.weekly` | `false` or weekday string | `"mon"` … `"sun"`: the weekday a weekly period starts on. |
| `tiers.monthly` | `false` or integer | Day of month a monthly period starts on. |
| `sources[].name` | string | Source name. |
| `sources[].type` | string | `postgres`, `sqlite`, `duckdb` or `files`. |
| `sources[].key_prefix` | string | Where the newest backup of this source is found. `daily/` when enabled, otherwise the first enabled tier. |
| `sources[].last_run` | object or null | The last successful upload known to this host's state file, or `null` if there was none yet. |
| `last_run.at` | RFC 3339 UTC | When that run happened. |
| `last_run.key` | string | The object written under `key_prefix`. |
| `last_run.bytes` | integer | Size of the object (compressed). |
| `last_run.sha256` | string | SHA-256 of the object bytes, also in the object's `x-amz-meta-noark-sha256`. |

The manifest describes what *should* exist. What actually *happened* in each
run (start and end, durations, sizes, failures) is in the per-run reports
under `runs/{host}/`; see [run-report.md](run-report.md).

## How an observer uses it

Out of scope for noark itself. The read-only companion
[`noark-recovery`](../recovery/README.md), a separate program in this
repository, compares each manifest's schedule, schedule timezone, grace, tiers and
sources with its own trusted inventory and flags disagreements. A minimal
observer can:

1. List `manifest/`, read every manifest.
2. For each source, list `key_prefix` and take the newest key. Alert if its
   timestamp is older than the last expected `schedule` occurrence in
   `schedule_timezone` plus `grace`, or if the manifest's `generated_at`
   itself is that old.
3. Compare the newest object's size with `last_run.bytes` of the previous
   manifest version (bucket versioning) to spot sudden shrinkage.

The observer needs list and read rights; it runs elsewhere with its own key.

New `last_run` records also contain an `artifact` descriptor, with the same
fields as [report v2](run-report.md). `last_run.bytes` is always the stored
object size, including encryption. Historical records may have no descriptor;
missing facts are not reconstructed. Per-tier state and replay accounting
remain as described above.
