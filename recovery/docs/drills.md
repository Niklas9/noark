# Restore drills

```bash
noark-recovery drill --host HOST --source SOURCE [--key KEY] [--json]
```

A drill proves more than a download: it restores one PostgreSQL backup into a
database built for that attempt alone and runs trusted assertions against it.

## Configuration

```toml
[[host.source]]
name = "app-db"
type = "postgres"
restore_profile = "pg16"
assertions = "app-db"
max_restore_age = "8d"     # makes `check` require a recent passed drill

[[restore_profile]]
name = "pg16"
# initdb, postgres, pg_isready, createdb, pg_restore and psql.
bindir = "/usr/lib/postgresql/16/bin"
timeout = "2h"

[[assertion_set]]
name = "app-db"
[[assertion_set.check]]
name = "customers present"
sql = "SELECT count(*) > 0 FROM public.customers"
expect = "t"
```

Use server tools at least as new as the `pg_dump` that wrote the backup (its
version is in the artifact's `tool` fact). Drills support `postgres` sources
only; other source types can be verified and decoded but not drilled.

## What a drill does

1. Selects the newest present artifact of the source (or `--key`),
   preferring the daily copy.
2. Downloads it pinned to its observed identity, checks length and SHA-256,
   refuses it unless it is age encrypted to post-quantum recipients only,
   decrypts it and decodes it completely into a
   private file. A failure here stops the drill before any database exists.
3. Initializes a new cluster with `initdb` in a private 0700 scratch directory
   and starts `postgres` listening only on a Unix socket in that directory
   (`listen_addresses` empty, so nothing listens on TCP). A server that exits
   during startup ends the drill at once.
4. As the cluster's bootstrap superuser, creates the role `noark_restore`
   (`NOSUPERUSER NOCREATEDB NOCREATEROLE NOREPLICATION NOBYPASSRLS`) and an
   empty database owned by it. Nothing else runs as the superuser.
5. Connects as `noark_restore` and runs
   `pg_restore --exit-on-error --no-owner --no-privileges`. Ownership and
   grants from the source are deliberately omitted: role and ACL properties
   are not part of a single-database dump's guarantee, and the drill has no
   production roles.
6. Runs each assertion as `noark_restore` with `psql -X -A -t -v ON_ERROR_STOP=1`
   and compares its single-value output with `expect`. The value is compared,
   never printed or stored.
7. Shuts the cluster down (fast shutdown of its process group, killed after
   30 seconds) and removes everything the attempt created.

The result is recorded as evidence on the stored object: `restored`, or
`assertions_passed` when an assertion set is configured. `drill` exits 0 when
that goal is reached, 2 otherwise (including when no artifact can be drilled)
and 1 for configuration errors.

## Isolation and what is not bounded

Every tool runs as an argument array, never through a shell, with a cleared
environment (`PATH` set to the profile's `bindir`, `LC_ALL=C`, `TZ=UTC`), so no
production DSN, `PGPASSWORD` or read key is passed to it. Standard error of
database tools is discarded because it can echo SQL and data. Only assertions
from the trusted configuration run; nothing from reports or metadata is
executed by the companion.

A backup can still contain definitions that the disposable server executes,
and a compromised writer host can upload a dump that matches its own report.
That is why everything touching backup content runs as `noark_restore`: an
unprivileged role cannot read or write server files, start programs
(`COPY ... PROGRAM`), use server-side large-object import/export or create
untrusted languages and extensions. The server process itself runs as the
companion's own user, which can read `companion.identity_files` and the
credentials file; a PostgreSQL privilege-escalation vulnerability would expose
them. For stronger isolation run drills on a dedicated machine or in a
container or VM. A consequence of the unprivileged restore: dumps that need a
superuser (untrusted extensions, C-language functions, event triggers) fail
with `restore_failed`; restore such a backup manually in an isolated
environment before concluding that it is bad.

The profile's `timeout` bounds wall-clock time and `verification.max_decoded_bytes`
bounds the decoded size. CPU, memory and disk I/O are not limited by the
companion: run drills under a service manager with limits (for example a
systemd unit with `MemoryMax=`, `CPUQuota=`, `IOWeight=`) and on a host with
no access to production networks. PostgreSQL refuses to run as root; run the
companion as an unprivileged user. Very long scratch paths can exceed the
Unix socket path limit: drills refuse to start with `socket_path_too_long`
when the socket would be longer than 100 bytes.

Outcome reasons: `restore_failed` and `assertion_failed:<name>` mark the
backup as failed. `tool_missing`, `cluster_init_failed`,
`cluster_start_failed`, `database_create_failed`, `socket_path_too_long` and `budget_exhausted` mean
the environment could not produce evidence; they are not failures of the
backup. `socket_path_too_long` is also an environment problem: shorten
`companion.scratch_dir`. Verification reasons from `docs/health.md` apply to the download.

## What was exercised

The drill logic is tested with stand-in PostgreSQL tools that record their
arguments and fail on demand: success, restore and assertion failures,
missing, slow and unrunnable tools, damaged bytes, encrypted archives and
cleanup. A real round trip (`pg_dump` of a fixture with keys, NULLs, non-ASCII
text, a sequence and a view, then a drill asserting all of them) exists as an
ignored test:

```bash
NOARK_RECOVERY_PG_BINDIR=/usr/lib/postgresql/16/bin cargo test -p noark-recovery --lib -- --ignored
```

It has not been run in the development environment, which has no PostgreSQL
server tools. CI runs it on Ubuntu; check that job's result before relying on
drills.
