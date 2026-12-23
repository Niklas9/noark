# Restoring

noark has no restore command: restoring needs read credentials, and those
should not live on the machine being backed up. Restore by hand with an
admin or read-only key, from any machine that has the tools below.

Every backup object is a zstd stream of the raw dump inside an age envelope,
encrypted to post-quantum recipients, with the `.age` suffix; see [decryption
and key recovery](encryption.md). You need the private `AGE-SECRET-KEY-PQ-1…`
identity and the reference `age` tools, version 1.3.0 or later. There are two independent
integrity checks: the `x-amz-meta-noark-sha256` metadata holds the SHA-256 of
the object bytes (verify it after download), and the zstd frame itself carries
a content checksum, so `zstd -d` fails with an error rather than producing a
damaged dump if the archive was corrupted anywhere along the way.

## 1. Find and download the object

```bash
# Newest daily backup of source app-db on host app1
aws --endpoint-url https://s3.fr-par.scw.cloud s3 ls s3://acme-backups/daily/app1/app-db/ | sort | tail -1

aws --endpoint-url https://s3.fr-par.scw.cloud s3 cp \
  s3://acme-backups/daily/app1/app-db/2026-09-11T031542Z.pgdump.zst.age .

# Verify integrity against the metadata
aws --endpoint-url https://s3.fr-par.scw.cloud s3api head-object \
  --bucket acme-backups --key daily/app1/app-db/2026-09-11T031542Z.pgdump.zst.age \
  --query Metadata.noark-sha256 --output text
sha256sum 2026-09-11T031542Z.pgdump.zst.age
```

Objects transitioned to Glacier must be restored to the standard class first
(`aws s3api restore-object`), which takes hours.

New keys include a random suffix after the timestamp; the filenames here
leave it out, so use the exact key selected for your backup. Always hash the
downloaded bytes before decrypting.

## 2. Decrypt

```bash
umask 077
age --decrypt --identity /private/recovery.agekey \
  --output 2026-09-11T031542Z.pgdump.zst 2026-09-11T031542Z.pgdump.zst.age
```

Complete decryption successfully before the next step; never use partial
output from a failed run. Archives written by noark versions before
post-quantum encryption became mandatory may be plain `.zst` (skip this step)
or age to a classical identity (use that identity).

## 3. Decompress

```bash
zstd -d 2026-09-11T031542Z.pgdump.zst        # writes 2026-09-11T031542Z.pgdump
```

## 4. Per source type

### PostgreSQL (`.pgdump.zst`)

The dump is `pg_dump --format=custom`. Inspect, then restore into an existing
(empty) database:

```bash
pg_restore --list 2026-09-11T031542Z.pgdump | head
createdb app_restored
pg_restore --dbname=app_restored --no-owner --exit-on-error 2026-09-11T031542Z.pgdump
```

Use `--clean --if-exists` to restore over an existing database, or
`--table=…` for a single table. `pg_restore` can read the `.zst` file directly
through a pipe: `zstd -dc x.pgdump.zst | pg_restore --dbname=app_restored`.

### SQLite (`.sqlite.zst`)

The decompressed file is a complete SQLite database (a consistent snapshot
made with the online backup API). Check it and copy it into place while the
application is stopped:

```bash
sqlite3 2026-09-11T031542Z.sqlite 'PRAGMA integrity_check;'   # prints "ok"
systemctl stop app
cp 2026-09-11T031542Z.sqlite /srv/app/cache.sqlite
rm -f /srv/app/cache.sqlite-wal /srv/app/cache.sqlite-shm       # stale WAL from the old file
chown app:app /srv/app/cache.sqlite
systemctl start app
```

### DuckDB, `copy` mode (`.duckdb.zst`)

The decompressed file is a DuckDB database produced by `COPY FROM DATABASE`.
Open it read-only to inspect, or attach it to import selected tables:

```bash
duckdb -readonly 2026-09-11T031542Z.duckdb -c 'SHOW TABLES;'
duckdb /srv/app/analytics.duckdb -c "ATTACH '2026-09-11T031542Z.duckdb' AS bak (READ_ONLY); CREATE OR REPLACE TABLE events AS SELECT * FROM bak.events;"
```

Or simply replace the file while the application is stopped, as with SQLite.
DuckDB storage formats are forward compatible; use a `duckdb` CLI at least as
new as the one that made the backup (see `x-amz-meta-noark-tool`).

### DuckDB, `filecopy` mode (`.duckdb.tar.zst`)

A tar containing `srv/app/analytics.duckdb` and, if it existed,
`srv/app/analytics.duckdb.wal`, paths relative to `/`:

```bash
mkdir restore && tar -C restore -xf 2026-09-11T031542Z.duckdb.tar.zst   # GNU tar detects zstd
ls restore/srv/app/
```

Copy both files into place together while the application is stopped; DuckDB
replays the WAL on open.

### Files (`.tar.zst`)

Paths are stored relative to `/`, so extracting into a scratch directory never
overwrites the live system:

```bash
mkdir restore && tar -C restore -xf 2026-09-11T031542Z.tar.zst
# or, without zstd support in tar:
zstd -dc 2026-09-11T031542Z.tar.zst | tar -C restore -x
# list only:
tar -tf 2026-09-11T031542Z.tar.zst | head
```

Then `rsync -a restore/srv/app/uploads/ /srv/app/uploads/` (or extract with
`-C /` to restore in place). Symlinks are restored as symlinks, mode and mtime
are preserved; ownership is preserved only when extracting as root.

## Manual restore test log

Each source type should be restored by hand once per release and the result
noted here.

| Date | Version | Source type | Result |
|------|---------|-------------|--------|
| (pending) | 0.1.0 | postgres | Full plaintext and age-encrypted PostgreSQL restore tests are implemented, including data, constraint, view and sequence checks. They were not executed here because Docker is unavailable; a manual restore remains pending. |
| (pending) | 0.1.0 | sqlite | The integration test `sqlite_source_with_concurrent_writer` restores a downloaded object and runs `PRAGMA integrity_check`. |
| (pending) | 0.1.0 | duckdb | The integration test `duckdb_source_copy_mode` opens a downloaded object with the `duckdb` CLI. |
| (pending) | 0.1.0 | files | The integration test `files_source_end_to_end_with_write_only_key` lists the downloaded tar. |
