# Guided recovery

Recovery is two explicit steps on a machine that holds the read-only key and
the private age post-quantum identities. Neither step touches a
production database: restoring stays an operator action.

```bash
noark-recovery scan
noark-recovery recover plan --host app1 --source app-db --output plan.json
noark-recovery recover prepare --plan plan.json --target /srv/restore/app-db-2026-10-15
```

## 1. Plan

```bash
noark-recovery recover plan --host HOST --source SOURCE --output PLAN.json \
    [--at-or-before RFC3339] [--tier daily|weekly|monthly] [--min-evidence LEVEL] [--json]
```

`plan` selects from the catalogue and downloads nothing. Host and source must
be in the inventory. Without a time bound it picks the newest present
capture; with `--at-or-before` the newest capture at or before that instant,
judged by capture time, not upload time. `--min-evidence` (`observed`,
`stored_bytes_verified`, `decoded`, `restored`, `assertions_passed`) skips
captures whose bytes lack that evidence; every skipped newer capture is listed
with its best evidence. Copies of one artifact are chosen deterministically:
the preferred tier, then daily, weekly, monthly, then key.

When the chosen point is not the newest available capture, the explanation
says so and gives the gap. Captures dated more than an hour after their own
upload, or after now, are never chosen; they are listed as skipped, since
they point at a writer clock problem. Download such an object by hand if it
is needed. Capture time is when the source attempt started: it approximates the
snapshot and is not transaction-level point-in-time recovery. Sources are dumped one after another, so captures of different
sources are not one atomic snapshot.

The plan file (`schema_version: 1`, mode 0600, never overwritten) records the
endpoint, region and bucket names, the object key, its version ID or entity
tag, the artifact's identity, capture time, SHA-256 and sizes, encryption,
the tool version, the evidence for those bytes with timestamps, the selection
criteria, the skipped captures and the local disk space needed. It holds no
credentials, private identities, DSNs, commands or SQL. `plan` exits 0 when a
plan was written and 2 when nothing matches.

## 2. Prepare

```bash
noark-recovery recover prepare --plan PLAN.json --target NEW_DIRECTORY \
    [--keep-download] [--max-duration 24h] [--json]
```

A loaded plan is untrusted, and it only selects. `prepare` rejects it unless
its schema is known, it names the configured endpoint, region and bucket, its
host and source are in the inventory, its key lies in that source's tier
prefix with a matching artifact identity, and this machine's catalogue holds
that artifact and object with the same digest, capture time and size and no
newer bytes under the key. Every fact `prepare` acts on (digest, sizes,
encryption, tool version, whether newer backups exist) comes from the
catalogue, not from the plan; run `scan` on the preparing machine first. The
target must not exist; its parent must. A backup the catalogue records as
unencrypted is refused, and `companion.identity_files` must be configured,
before anything is downloaded; the parent filesystem must have room for the
stored and decoded payload. Decoding refuses an archive that is not encrypted
to post-quantum recipients only (`not_post_quantum`).

It then retrieves exactly the catalogued object, pinned to every version ID
and entity tag the plan and catalogue know (a changed object stops
preparation instead of falling back to another candidate), checks its length
and SHA-256, decrypts it when it is an age
envelope and decodes it completely within `verification.max_decoded_bytes`
and `--max-duration`. For PostgreSQL sources with a restore profile it reads
the archive's table of contents with `pg_restore --list` for guidance; that is
less evidence than a restore. A table of contents beyond 16 MiB is kept up to
that size and labelled truncated. No database connection is opened.

Everything is written in a private staging directory beside the target and
renamed into place only when every stage succeeded. The bundle (0700, files
0600) contains:

| File | Contents |
|------|----------|
| `archive.<ext>` | The verified stored bytes, still encrypted |
| `decoded.<format>` | The decoded payload, for example `decoded.pgdump` |
| `toc.txt` | The archive's table of contents, when it could be read |
| `provenance.json` | The plan, what was verified and the file names |
| `RESTORE.md` | Instructions for this bundle |

On failure only the staging directory is removed. With `--keep-download`, a
failure after the stored bytes were verified keeps only the verified archive
in `NEW_DIRECTORY.download` for diagnosis. Missing, denied, archived and
changed objects give actionable errors; archived objects need the bucket owner
to restore them first, which this tool never initiates. `prepare` exits 0 on
success, 2 when the object could not be verified or decoded, 1 for an invalid
plan or setup problem.

## 3. Restore

For PostgreSQL, `RESTORE.md` restores into a new, empty database:

```sh
export NEW_DATABASE=app_restored
createdb "${NEW_DATABASE:?set NEW_DATABASE to the name of a new, empty database}"
pg_restore --exit-on-error --no-owner --no-privileges \
    --dbname "${NEW_DATABASE:?set NEW_DATABASE to the name of a new, empty database}" \
    /srv/restore/app-db-2026-10-15/decoded.pgdump
```

Commands are built as argument arrays; the displayed form quotes every path
and leaves the database name as a shell expansion that stops when it is not
set. Text that comes from the writer or the archive (tool version, version ID,
extension names) is reduced to a safe character set inside code spans, so it
cannot add steps to the instructions. No `--clean` or overwrite of a live
database is ever suggested. `--no-owner --no-privileges` makes the connecting
role own everything and
skips GRANT/REVOKE: roles, passwords and memberships are not part of a
single-database dump. Required extensions from the table of contents, the
dump's tool version and the configured trusted assertions (as `psql` commands
with their expected values) complete the checklist. Other source types get a
verified decoded payload and a pointer to the writer's restore guide, without
a claim that their restore was rehearsed.

## What was exercised

Planning and preparation are tested against an in-memory versioned bucket and
an S3 mock: newest and bounded selection, evidence requirements with skipped
captures, future captures, tier preference, edited and foreign plans, plans
for artifacts missing from the local catalogue, writer text that tries to add
instructions, oversized tables of contents, insufficient disk space, stalled
downloads, existing targets, missing identities, unencrypted backups, changed, missing, denied,
archived and corrupt objects, wrong keys with `--keep-download`, other
formats and the rendered shell quoting. Each other source type the writer
produces (SQLite, DuckDB in copy and filecopy mode, files), age-encrypted
to a post-quantum recipient, goes through scan, `check`, `verify`, plan and prepare: the
payloads come out byte for byte, a real SQLite database passes
`PRAGMA integrity_check`, and the tar payloads list with `tar`. No DuckDB tool
was available, so the copy-mode payload was stand-in bytes and no DuckDB file
was opened. The rehearsal (plan, prepare, then running the bundle's own restore
and assertion commands against a fresh cluster) is part of the ignored
PostgreSQL round-trip test described in [restore drills](drills.md). It was
not run in the development environment, which has no PostgreSQL server
tools; no provider-specific version handling has been exercised either.
