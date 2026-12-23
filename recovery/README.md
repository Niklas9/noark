# noark-recovery

An independent, read-only companion for buckets written by
[noark](../README.md). It answers, per expected source:
when did a usable backup last arrive, which stored bytes have been verified,
and when did a restore last succeed. It keeps those answers in its own ledger,
so they survive the loss of the application host and its local state.

noark only adds objects and holds a write-only key. noark-recovery runs
elsewhere with a separate key that can list and read but not write. It never
writes, copies or deletes objects, and never changes bucket configuration,
lifecycle rules or storage classes. It is a separate package and binary in
the noark repository, released with noark under the same version, and it
shares no code with the writer: it parses the writer's reports, manifests and
object metadata itself, treating them as untrusted input.

> Status: the catalogue (`scan`), health checks (`check`), stored-byte
> verification with decoding (`verify`), PostgreSQL restore drills (`drill`)
> and guided recovery (`recover plan` / `recover prepare`) are implemented.
> No real provider or PostgreSQL server was available during development; see
> [docs/decisions.md](docs/decisions.md) for exactly what has and has not been
> exercised.

## Install

Every noark release carries this program too. The installer verifies and
installs it when asked for it by name:

```bash
curl -fsSL https://raw.githubusercontent.com/niklas9/noark/main/install.sh | NOARK_PROGRAM=noark-recovery sh
```

The [noark README](../README.md#installing) describes the installer's
options and how to verify a release by hand.

## Build

From the repository root:

```bash
cargo build --release -p noark-recovery
```

Rust 1.89 or newer. The binary is `target/release/noark-recovery`.

## Configure

Copy [`examples/config.toml`](examples/config.toml) to
`/etc/noark-recovery/config.toml` (or pass `--config PATH`). The file is the
trusted inventory: hosts, their sources, the writer's schedule and timezone,
grace, and the tiers that must exist. A report from the bucket can say what its
writer observed, but it can never add a destination, prefix, endpoint, tool or
assertion to this list.

Credentials are never read from the config file. In order of precedence:

1. `NOARK_RECOVERY_ACCESS_KEY_ID`, `NOARK_RECOVERY_SECRET_ACCESS_KEY` and
   optionally `NOARK_RECOVERY_SESSION_TOKEN`; the `AWS_*` equivalents are
   accepted. The writer's `NOARK_ACCESS_KEY_ID` is deliberately ignored.
2. `storage.credentials_file`: `KEY=VALUE` lines in a file that only its owner
   can access (mode 0600).

Give the key list and read permission on the bucket and nothing else.

## Commands

```bash
noark-recovery scan [--json]
noark-recovery check [--host HOST] [--source SOURCE] [--json]
noark-recovery verify [--host HOST] [--source SOURCE] [--key KEY] [--no-decode] [--json]
noark-recovery drill --host HOST --source SOURCE [--key KEY] [--json]
noark-recovery recover plan --host HOST --source SOURCE --output PLAN.json [--at-or-before T]
noark-recovery recover prepare --plan PLAN.json --target NEW_DIRECTORY
noark-recovery acknowledge --host HOST --kind KIND --subject SUBJECT
noark-recovery version
```

`scan` lists every report under `runs/{host}/` and every
`{tier}/{host}/{source}/` prefix for the inventory, following all listing
pages, and reads each report once per entity tag. It reads
`manifest/{host}/manifest.json` and records where the writer's own
description disagrees with the inventory. Objects that no report describes get
their facts from a HEAD of their `x-amz-meta-noark-*` metadata. Nothing is
downloaded beyond reports and the manifest.

`check` evaluates freshness, tier coverage, encryption, verification
and restore evidence, writer incidents and anomalies for every expected
source, from the ledger alone. `verify` downloads stored objects within a
byte and time budget, compares length and SHA-256 with the recorded facts and
decodes them completely. See [health checks and verification](docs/health.md)
for every dimension, level and reason code. `drill` restores the newest
verified PostgreSQL backup into a disposable, socket-only cluster and runs the
configured assertions; see [restore drills](docs/drills.md). `recover plan`
selects a clearly identified recovery point without downloading anything, and
`recover prepare` builds a verified, private bundle with restore instructions;
see [guided recovery](docs/recovery.md).

A typical schedule on the observer machine: `scan` and `check` hourly,
`verify` nightly within its budget, `drill` weekly. Notifications stay
outside this tool: act on `check`'s exit code and its `changed` flags.

Exit codes are shared by every command: `0` when the requested work or evidence
is satisfied, `1` for an invocation or setup failure, `2` when evidence is
unsatisfied or unknown. A host whose listing is denied or times out makes
`scan` exit 2: an unreadable bucket is unknown, not empty.

## Development

The CI gates are the workspace's, listed in the repository's
[AGENTS.md](../AGENTS.md); run them from the repository root. They cover this
package only with `--workspace`; `cargo test -p noark-recovery` runs its tests
alone. Tests use an in-memory versioned bucket and a local HTTP mock of the S3
API; no real provider is contacted. Passing them does not show that recovery
works against a real bucket; see [docs/decisions.md](docs/decisions.md).

## Licence

MIT. See [LICENSE](../LICENSE).
