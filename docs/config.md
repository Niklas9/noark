# Configuration reference

noark reads one TOML file, `/etc/noark/noark.toml` by default (`--config PATH`
overrides). `noark check` validates it and reports every problem at once;
`noark run` validates it before doing anything. Unknown keys are errors.

A complete annotated example is in [`examples/noark.toml`](../examples/noark.toml).

## `[noark]`

| Key | Default | Meaning |
|-----|---------|---------|
| `host` | hostname | Identifies this machine in object keys and the manifest. |
| `schedule` | required | Five-field cron expression this config is scheduled with. Informational: noark does not schedule itself, the observer uses it. Validated at load. |
| `schedule_timezone` | `"UTC"` | IANA timezone for the informational schedule. Configure the external scheduler to match; tier periods remain UTC. |
| `grace` | `"6h"` | Grace period the observer should allow after `schedule`. Echoed into the manifest. |
| `state_dir` | `/var/lib/noark` | Holds `state.json`, `noark.lock` and `spool/`. Created if missing. |
| `temp_dir` | `/var/tmp/noark` | Temp files: SQLite/DuckDB copies and the compressed (and optionally encrypted) artifact of the source being uploaded. Created if missing. Always cleaned up. |
| `zstd_level` | `3` | zstd compression level, 1..=22. |
| `zstd_threads` | `0` | Explicit zstd worker count, 0..=32. Zero keeps synchronous compression. This does not limit total process or source-tool CPU use. |
| `upload_timeout` | `"30m"` | Upper bound for dumping, compressing and uploading **one** source. On timeout the source counts as failed (exit 2) and its external tool is killed. |
| `progress_interval` | `"1m"` | How often `run` logs a [progress](#progress) event and refreshes its active-run record. At least `1s`; `false` disables both. |

Durations accept `30s`, `15m`, `6h`, `1h 30m`, `2d` (days are 24 hours) or
ISO 8601 (`PT6H`). They must be positive.

## `[storage]`

| Key | Default | Meaning |
|-----|---------|---------|
| `endpoint` | required | `https://s3.fr-par.scw.cloud`, `http://minio:9000`, … Must start with `http://` or `https://`. Write the plain regional endpoint; noark folds the bucket into the host name itself when `path_style = false`. |
| `region` | required | Signing region, e.g. `fr-par` or `us-east-1`. |
| `bucket` | required | Bucket name. |
| `credentials_file` | none | `KEY=VALUE` file, mode 0600, see below. |
| `path_style` | `false` | `true` for `endpoint/bucket/key` addressing (MinIO, most self-hosted S3). `false` for virtual-hosted (`bucket.endpoint/key`: Scaleway, AWS). |
| `upload_concurrency` | `4` | Multipart parts buffered/in flight, 1..=16; applies equally to fresh uploads and replay. |
| `upload_bandwidth` | unlimited | Aggregate request-payload rate such as `"10MiB/s"`, shared by everything one invocation sends. See [upload bandwidth](#upload-bandwidth). |

Multipart payload memory is approximately part size times concurrency, plus
compression, encryption, TLS and library overhead. Parts start at 16 MiB and
grow to keep the upload within 1,000 parts. A 100 GiB object therefore uses about
102.4 MiB per part. Even concurrency 1 can require a large buffer. Objects at or
below 16 MiB use a single in-memory PUT. The application rejects objects larger
than 5,000,000,000,000 bytes before initiating an upload; a provider may impose a
lower limit. Concurrency is a connection count, not a bandwidth limit.

### Upload bandwidth

```toml
[storage]
upload_bandwidth = "10MiB/s"
```

Omit the key for unlimited uploads. The value is a positive [byte size](#disk-capacity)
followed by `/s`; zero, fractions, signs and other time units are rejected.

One limiter is shared by everything an invocation sends: every tier of every
source, concurrent multipart parts, spool replay, the manifest, the run report,
`noark check`'s probe and `noark spool retry`. It paces HTTP request payload
bytes as the connection consumes them, in chunks of at most 32 KiB (a tenth of a
second at the configured rate, at least one byte). Its burst allowance, the
credit it can save while idle, is the larger of 64 KiB and 20 ms of the
configured rate; the same headroom keeps late timer wake-ups from wasting
earned credit, so fast links reach the configured rate. Waiters are served in
order, so small report bodies are not starved by large parts. Internal retries send their bodies again and are paced and
counted again. Headers, TLS records, responses, DNS and other processes' traffic
are not counted, so interface throughput can slightly exceed the setting.

Waiting for bandwidth counts towards `upload_timeout` for fresh backups and
`spool.replay_timeout` for replay. Before sending an artifact, noark compares
the remaining deadline with the shortest possible transfer of its remaining
destinations: stored size times remaining tiers, less the burst allowance, at
the configured rate. When even that cannot fit, nothing is sent. Every remaining
destination is reported as `timed_out` with `error: "insufficient_upload_budget"`
and the artifact stays queued (exit 3). Raise the timeout or the rate. Passing
this lower bound does not predict that the transfer will finish in time. A
replay pass skipped this way still counts towards `spool.max_attempts`, so a
persistent mismatch ends in quarantine and an incident rather than silent retries.

Each request's timeout is five minutes plus the time to send its body while
sharing the rate with `upload_concurrency` requests. With a limit configured the
internal retry window grows from five to ten minutes. Retries resend the original
SigV4-signed request, which providers accept for about 15 minutes, so an attempt
that fails after roughly ten minutes is not retried within the run; its artifact
stays queued for the next one. A timed-out multipart upload is aborted with a
bounded five-second best-effort request before the run continues. The bucket's
abort-incomplete-multipart lifecycle rule remains the backstop.

noark sends through its own HTTP client so that it can pace the body. It keeps
the previous behaviour: platform certificate verification, proxy environment
variables, HTTP/1.1, no response decompression, a 30-second connect timeout,
shuffled DNS answers and the same retry classification. It identifies itself as
`noark/VERSION`. The setting limits payload throughput only; it is not a CPU,
memory or disk I/O limit. Use service-manager controls for those.

### Credentials

Credentials are never read from the config file. In order of precedence:

1. Environment: `NOARK_ACCESS_KEY_ID` and `NOARK_SECRET_ACCESS_KEY`
   (optionally `NOARK_SESSION_TOKEN`). The `AWS_*` equivalents are accepted too.
2. `storage.credentials_file`: a file with `KEY=VALUE` lines using the same
   names, `#` comments allowed, values optionally quoted. The file must not be
   readable by group or others (`chmod 0600`) or noark refuses to start.

noark logs neither the keys nor the DSNs. The key should be **write-only**;
see [bucket-setup.md](bucket-setup.md).

## `[encryption]`

Required. noark encrypts every artifact to age post-quantum recipients and
refuses to start without this section; there is no unencrypted mode.

| Key | Default | Meaning |
|-----|---------|---------|
| `recipients` | required | 1–8 distinct age post-quantum public recipients (`age1pq1…`, hybrid ML-KEM-768 + X25519; `age-keygen -pq`, age 1.3 or later). Classical X25519 recipients, private identities, SSH keys and empty lists are rejected. |

Encryption follows compression and adds `.age` to each source's extension.
Private keys stay on the recovery machine. Recipient changes apply only to
fresh artifacts; pending uploads retain their original bytes and recipients.
See [key setup, rotation and recovery](encryption.md). The upload timeout also
covers encryption. Malformed TOML/field errors omit input values, including
source excerpts, to avoid exposing accidentally pasted private material.

## `[tiers]`

| Key | Default | Meaning |
|-----|---------|---------|
| `daily` | `true` | Upload to `daily/` on every run. |
| `weekly` | `false` | A weekday (`"mon"` … `"sun"`, full names accepted) or `false`. |
| `monthly` | `false` | A day of month `1..=31` or `false`. |

At least one tier must be enabled. `weekly = true` / `monthly = true` are
rejected as ambiguous.

### When is a tier due?

noark thinks in *periods*, not calendar days:

- The **weekly period** starts on the configured weekday. With `weekly = "sun"`,
  the period covering Wednesday 2026-09-16 started on Sunday 2026-09-13.
- The **monthly period** starts on the configured day of month. `monthly = 31`
  is clamped to the last day of shorter months, so it still starts a period
  every month.

A tier is due when the state file (`state_dir/state.json`) records no upload
of that tier for this source inside the current period. Consequences:

- The first run ever uploads to every enabled tier.
- If the run on the configured day is missed (VM down, cron disabled), the next
  successful run still produces the weekly/monthly copy.
- Weekly/monthly copies are the **same bytes** as the daily copy of that run,
  uploaded again under another prefix (a second PUT, never a server-side copy).
- Each successful tier is recorded independently. If one tier was
  spooled, the next run may produce a second copy for that period; lifecycle
  rules expire it like any other.

## `[[source]]`

Every source has:

| Key | Meaning |
|-----|---------|
| `name` | Unique, `^[a-z0-9][a-z0-9-]{0,63}$`. Used in object keys. |
| `type` | `postgres`, `sqlite`, `duckdb` or `files`. |

### `type = "postgres"`

| Key | Default | Meaning |
|-----|---------|---------|
| `dsn` | required | libpq DSN or URL **without a password**. noark rejects DSNs containing one. Use `~/.pgpass` of the cron user, or `PGPASSWORD` in cron's environment. |
| `pg_dump` | `"pg_dump"` | Path to `pg_dump`. |
| `extra_args` | `[]` | Appended to the `pg_dump` command line, e.g. `["--no-owner", "--schema=public"]`. |

Runs `pg_dump --format=custom --compress=0 <extra_args> <dsn>` and streams
stdout. Object extension: `pgdump.zst`. Preflight: `pg_dump --version` and a
schema-only dump discarded to `/dev/null`.

### `type = "sqlite"`

| Key | Default | Meaning |
|-----|---------|---------|
| `path` | required | Database file. Must exist. |
| `quick_check` | `true` | Run `PRAGMA quick_check` during `noark check`. Can be slow on large databases. |

Uses SQLite's online backup API (through bundled SQLite, no `sqlite3` binary
needed) to copy a consistent snapshot into `temp_dir`, then streams it.
Concurrent writers are fine. Object extension: `sqlite.zst`.

### `type = "duckdb"`

| Key | Default | Meaning |
|-----|---------|---------|
| `path` | required | Database file. Must exist. |
| `duckdb` | `"duckdb"` | Path to the DuckDB CLI. |
| `mode` | `"copy"` | `copy` or `filecopy`, see below. |
| `pre_command` | none | Shell command (`sh -c`) run before the dump. A non-zero exit aborts the source. |
| `post_command` | none | Shell command run after the dump, even if it failed. |

- `copy`: `duckdb -c "ATTACH '<path>' AS src (READ_ONLY); ATTACH '<tmp>' AS dst; COPY FROM DATABASE src TO dst;"`
  then streams `<tmp>`. DuckDB is single-writer: if the application holds a
  write connection the attach fails, and noark says so with a hint. Object
  extension: `duckdb.zst`.
- `filecopy`: tars the `.duckdb` file and, if present, `.duckdb.wal`. Only
  correct when nothing writes during the backup; use `pre_command` /
  `post_command` to pause the writer or force a checkpoint. Object extension:
  `duckdb.tar.zst`.

### `type = "files"`

| Key | Default | Meaning |
|-----|---------|---------|
| `paths` | required | Paths or globs (`*`, `?`, `[...]`, `{a,b}`, `**`). Directories are archived recursively. |
| `exclude` | `[]` | Globs matched against the full path. `*` does not cross `/`, `**` does. An excluded directory is skipped entirely. |

Produces a tar stream (no temp file). Paths are stored relative to `/`
(`/srv/app/x` becomes `srv/app/x`), symlinks are stored as symlinks, mode and
mtime are preserved. Unreadable files are skipped with a warning; zero matched
files is an error. Object extension: `tar.zst`.

## Object keys

```
{tier}/{host}/{source}/{YYYY-MM-DDTHHMMSSZ}.{ext}   # daily, weekly, monthly
manifest/{host}/manifest.json                        # overwritten every run
runs/{host}/{YYYY-MM-DDTHHMMSSZ}.json                # one report per run, see run-report.md
probe/{host}/{YYYY-MM-DDTHHMMSSZ}                    # written by `noark check`
```

Timestamps are UTC. Each object carries `x-amz-meta-noark-*` metadata:
`version`, `source-type`, `source-name`, `host`, `sha256` (of the uploaded,
compressed bytes), `bytes-uncompressed`, `compression` (`zstd-3`),
`started-at`, `dump-ms`, and `tool` (e.g. `pg_dump (PostgreSQL) 16.3`).

## Local state

| Path | Purpose |
|------|---------|
| `state_dir/state.json` | Schema v2: original capture time and actual upload time, key and artifact per successful tier. Atomic, synced replacement. Unknown legacy facts remain null. |
| `state_dir/noark.lock` | flock taken for the duration of a run. A second concurrent run exits 4 without changing the active writer’s results. |
| `state_dir/spool/` | Private schema-v2 staging, pending and quarantine directories; each entry has `payload` and `entry.json`. Pending entries replay before new work. Expired or suspect data is preserved in quarantine with an incident. |

## Logging

Human-readable logs on stderr by default; `--log-format json` for one JSON
object per line. `RUST_LOG` (e.g. `RUST_LOG=debug`) adjusts the level.
Credentials, passwords and full environments are never logged.

### Progress

While `run` is dumping, uploading or replaying, it logs one `progress` event
(target `noark::progress`, level info) every `progress_interval`, in the
selected log format on stderr. `--result-json` still prints exactly one
document on stdout. Runs shorter than the interval log none. Silence the events
with `progress_interval = false` or `RUST_LOG=info,noark::progress=warn`.
Fields that are unknown at that moment are omitted:

| Field | Meaning |
|-------|---------|
| `run_id`, `phase`, `source` | `phase` is `dumping`, `uploading` (fresh artifact) or `replaying` (queued artifact). Run reports are not tracked. |
| `artifact_id`, `entry_id` | Shared artifact identity, and the queue entry once the artifact is queued. Legacy entries have no artifact ID. |
| `elapsed_ms` | Time in the current phase for this source or queue entry. |
| `bytes_uncompressed`, `bytes_compressed`, `bytes_stored` | Running totals while dumping (the total dump size is not known in advance), then the artifact's final sizes. |
| `destinations_confirmed`, `destinations_required` | Tier objects acknowledged by the bucket, out of those this delivery must send. |
| `upload_bytes_confirmed`, `upload_bytes_total`, `upload_percent` | Committed progress: acknowledged destinations plus acknowledged multipart parts of the one in flight, against stored size times destinations. A destination is complete only when its final acknowledgement arrives, so the one in flight never reaches its full size before that. |
| `eta_seconds` | Remaining committed bytes at the rate committed so far in this phase. An estimate, omitted until something has been acknowledged. |
| `attempted_bytes` | Request payload bytes handed to connections by the whole invocation, including retries, reports and the manifest. Retries raise this, never committed progress. |
| `queue_entries` | Pending queue entries at the moment of the sample. |

The owner also replaces `state_dir/active-run.json` with the latest sample
(`progress`) at the same interval, so `noark status` shows it while the run is
active. Each refresh is an atomic replacement that uses the control reserve; a
refresh that fails is skipped without failing the run. Sampling reads shared
counters and the bounded queue metadata; it never hashes payloads.

State migration preserves one `state.json.pre-v2` copy before writing v2. Unknown
newer schemas and corrupt state fail closed. Keep a compatible binary for rollback;
do not delete state or queued backups as a downgrade procedure.

`last-work-report.json` contains work before report delivery. `last-result.json`
contains the finalized invocation, and `active-run.json` describes an unfinished
owner attempt. A stale active marker does not prove the writer is running. See [local status](status.md) for the read-only lock observation and JSON contract.
See [final invocation results](run-report.md#final-invocation-results).

## Queue retry policy

```toml
[spool]
max_age = "7d"          # false disables this threshold
max_attempts = 10       # false disables this threshold
expiry_action = "quarantine"
# replay_timeout = "30m"  # defaults to noark.upload_timeout, per entry
```

`replay_timeout` bounds verification and every remaining destination of one
queued entry, including any wait for [upload bandwidth](#upload-bandwidth).

Age is measured from original creation; exactly seven days is eligible.
Attempts count replay passes, checked before the next attempt, independently
of HTTP retries. Exhaustion preserves bytes and produces an incident (exit 5).
Successful delivery resolves related open incidents. Quarantine does not free
space. Maintenance commands are described below.

New entries bind to endpoint, region and bucket. Changing that destination
quarantines the backlog instead of sending it elsewhere. Under the writer lock,
legacy flat entries migrate with original keys, bytes, creation time and attempt
count. Their destination binding is explicitly an assumption because old entries
never recorded it. Legacy backups require their saved hash; legacy JSON reports
receive a labelled migration-baseline hash, which cannot establish historical
integrity. Unknown newer schemas remain untouched and produce an incident.

After migration, pin this writer version. Older writers cannot manage the new
layout safely; preserve the queue when recovering or rolling back. See
[durability decisions](decisions.md#20-durable-queue-ownership-and-replay).

## Disk capacity

```toml
[disk]
min_free_bytes = "1GiB"
initial_artifact_estimate = "256MiB"
estimate_margin_percent = 25

[spool]
max_bytes = "20GiB"             # optional administrative budget
control_reserve_bytes = "16MiB"
```

These disk values are defaults, except `max_bytes`, which has no default cap.
Sizes accept positive integer bytes or integer strings with B, kB, MB, GB, TB,
KiB, MiB, GiB or TiB. Decimal units use powers of 1000; binary units use 1024.
Whitespace around the value and between number and unit is accepted. Fractions,
signs, unknown units and overflow are rejected. Margin accepts 0 through 10000%.
The control reserve must be smaller than the cap when one is set.

Admission estimates simultaneous raw database scratch and stored output, combining
them on a shared filesystem. Previous sizes, database/WAL sizes and the configured
initial estimate guide admission. Final artifact writes are bounded to 64 KiB and
periodically recheck available space. Pending, quarantined, staging and metadata
bytes count toward the cap. Reports and atomic bookkeeping can use the control
reserve; existing complete artifacts are never deleted to make room.

A rejected source reports a disk reason and exit 2; independently admissible
sources can continue. Failed control writes produce exit 1. Unknown/truncated
queue accounting and failed probes fail closed. If a cap is reduced below existing
usage, raise it enough for atomic bookkeeping before maintenance. Resolve unknown
files explicitly; noark cannot safely infer their ownership or delete them.

Status reports filesystem availability, inode availability where supported, and
remaining managed capacity. The cap counts logical managed bytes, not physical
filesystem allocation. Other processes can consume space between probes. SQLite
checks raw scratch capacity before each 100-page backup step. External tools are
polled every 250 ms. Cancellation waits for tracked workers and kills/reaps tool
processes before completing source cleanup. DuckDB's post hook runs after the raw
copy or file archive finishes, including failed copies; it has a separate 30-second
cleanup budget after a successful pre hook. A failed pre hook does not run the post
hook. Design pause/resume hooks accordingly.

Tool stdout/stderr diagnostics retain at most 64 KiB each while draining the rest.
Auxiliary commands used by checks have a 30-second budget. A source timeout can
take longer to return while an in-progress filesystem call or cleanup finishes.
Uninterruptible OS calls and allocations between polls cannot be bounded by this
mechanism. Use a dedicated filesystem or quota for strong host-wide disk isolation.

Run `sh scripts/exercise-spool-capacity.sh` for the deterministic outage, growth,
encrypted replay and cancellation exercise. It uses injected capacity values and
local processes, without filling a disk or contacting a bucket. Real provider and
write-only MinIO exercises require separately configured infrastructure.

## Resource use

noark's settings shape what the application attempts. They are not isolation:

| Setting | Bounds | Does not bound |
|---------|--------|----------------|
| `noark.zstd_threads` | zstd worker threads (0 = compress on the calling thread). | Total process CPU, dump tools, TLS, hashing or encryption. |
| `storage.upload_concurrency` | Multipart parts buffered and in flight, so roughly part size x concurrency of payload memory. | Bandwidth, or memory used by compression, encryption, TLS and dump tools. |
| `storage.upload_bandwidth` | Request payload bytes per second across the whole invocation. | Headers, TLS overhead, responses, other processes' traffic, disk I/O. |
| `noark.upload_timeout`, `spool.replay_timeout` | Wall-clock time per source or queued entry, bandwidth waits included. | The whole invocation; set an overall limit in the scheduler. |
| `[disk]`, `spool.max_bytes` | Space noark admits and writes for artifacts and bookkeeping. | Space used by other processes between probes. |

A zstd worker allocates its own window and buffers, so memory grows with
`zstd_threads` and `zstd_level`. With the default 16 MiB parts and concurrency
4, payload buffers need about 64 MiB; a 100 GiB artifact uses about 102.4 MiB
parts, so about 410 MiB. Add the dump tool's own use. No benchmark of these figures has
been run.

Enforce host limits in the service manager; they apply to noark and every tool
it starts. The [systemd example](../examples/systemd/noark.service) lowers CPU and
I/O priority (`Nice`, `CPUWeight`, `IOWeight`), sets `MemoryHigh`/`MemoryMax`, and
lists optional hard caps (`CPUQuota`, `IOSchedulingClass`, `IOReadBandwidthMax`,
`TasksMax`). Reaching `MemoryMax` or `TimeoutStartSec` terminates the run: queued
artifacts survive and replay later, the source being dumped fails. Size them with
margin for the largest artifact. A dedicated filesystem or quota gives stronger
disk isolation than noark's admission checks. cron jobs can use `nice`/`ionice`.

## Local queue maintenance

```sh
noark spool list --json
noark spool verify --id entry-EXACT_ID --json
noark spool retry --id entry-EXACT_ID --allow-expired
noark spool discard --id entry-EXACT_ID --confirm
noark spool acknowledge --incident INCIDENT_ID
```

List and verify load neither credentials nor live sources and do not modify
queue files. List reads bounded metadata; verify additionally hashes payloads.
Omit `--id` to verify the bounded full snapshot. JSON output has
`schema_version = 1`, observation time, entries, logical bytes, truncation and
incident records. An eligible entry can still be in quarantine: eligibility
reflects thresholds/destination only, and integrity is separate. Historical
reports without an original hash cannot be verified before migration; their
migration-baseline hash does not establish earlier integrity.

Retry, discard and acknowledge take the same lock as `run` (busy exits 4).
Only retry loads upload credentials. It never dumps a source and sends only
the selected entry's original bytes and remaining keys. `--allow-expired`
overrides age and attempt thresholds, never integrity or destination identity.
Retrying a legacy entry first migrates that entry. Existing incidents remain
until acknowledged or resolved by successful delivery.

Discard requires an exact, unambiguous ID and `--confirm`, removes only local
files, and records an intentional-discard incident before unlinking. It refuses
unknown newer formats and nested directories. Acknowledge changes incident
resolution only; it does not assert delivery. Exact-ID operations work even
when a full queue scan exceeds its limit. Ambiguous IDs require inspection and
manual resolution of preserved copies rather than a force flag.

Inspection returns 0 on clean readable results, 5 for detected integrity,
metadata or incident problems, and 1 for query/setup errors. A pending retry
returns 3 unless an open incident takes precedence (5). Local `status` has a
separate query-success contract. Neither interface establishes remote health.
