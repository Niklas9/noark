# Getting started: PostgreSQL to Scaleway Object Storage

This guide takes one Linux server running PostgreSQL from nothing to a nightly,
verified, restorable backup in a Scaleway bucket that the server itself can
only add to. Plan for about 30 minutes.

You will:

1. create a bucket with versioning and retention rules,
2. create an API key that can **only write objects**,
3. create a read-only PostgreSQL role for backups,
4. install and configure noark, and verify the setup with `noark check`,
5. run the first backup and schedule it,
6. restore that backup into a scratch database, because an untested backup is a hope, not a backup.

## Assumptions and placeholders

The guide uses these values. Replace them with yours everywhere.

| Placeholder | Meaning |
|-------------|---------|
| `acme-backups` | Bucket name (globally unique within Scaleway) |
| `fr-par` | Region. Others: `nl-ams`, `pl-waw`, `it-mil`. The endpoint is `https://s3.<region>.scw.cloud` |
| `app1` | Name of the server being backed up |
| `app` | PostgreSQL database to back up, listening on `localhost:5432` |
| `noark_backup` | PostgreSQL role noark connects as |

Two machines are involved:

- **The server** (`app1`): Debian or Ubuntu, runs PostgreSQL, will run noark
  from root's crontab. It only ever holds the write-only key.
- **Your workstation**: holds your Scaleway admin credentials and the
  [AWS CLI v2](https://docs.aws.amazon.com/cli/latest/userguide/getting-started-install.html).
  Bucket administration and restores happen here, never on the server.

---

## Part 1: Scaleway (on your workstation)

### 1.1 Point the AWS CLI at Scaleway

Create an API key for **yourself** in the Scaleway console (IAM → API keys →
Generate API key, bearer: *Myself*, "used for Object Storage": *Yes*, and pick
the project that will hold the bucket). Then:

```bash
aws configure --profile scw-admin
```

Enter your access key, secret key, `fr-par` as region and `json` as output
format. For the rest of this part, in the same shell:

```bash
export AWS_PROFILE=scw-admin
export AWS_ENDPOINT_URL=https://s3.fr-par.scw.cloud
export BUCKET=acme-backups
```

### 1.2 Create the bucket with versioning

```bash
aws s3api create-bucket --bucket "$BUCKET"
aws s3api put-bucket-versioning --bucket "$BUCKET" --versioning-configuration Status=Enabled
aws s3api get-bucket-versioning --bucket "$BUCKET"
```

The last command must print `"Status": "Enabled"`.

Versioning matters because a key that may write objects may also *overwrite*
them. With versioning, an overwrite keeps the previous version, so a
compromised server cannot destroy an existing backup by writing over it.

> **Optional, recommended for production: Object Lock.** It makes versions
> undeletable for a retention period, even for you. It is easiest to enable
> at creation (`aws s3api create-bucket --bucket "$BUCKET" --object-lock-enabled-for-bucket`)
> and cannot be turned off afterwards. Read the Object Lock section of
> [bucket-setup.md](bucket-setup.md) before choosing a mode and a duration;
> get a plain bucket working first.

### 1.3 Retention: lifecycle rules

noark never deletes anything. Retention is done by the bucket, per prefix.
Save this as `lifecycle.json` (it is also in the repository as
[`examples/lifecycle-scaleway.json`](../examples/lifecycle-scaleway.json)):

```json
{
  "Rules": [
    { "ID": "noark-daily",   "Status": "Enabled", "Filter": { "Prefix": "daily/" },   "Expiration": { "Days": 7 } },
    { "ID": "noark-weekly",  "Status": "Enabled", "Filter": { "Prefix": "weekly/" },  "Expiration": { "Days": 35 } },
    { "ID": "noark-monthly", "Status": "Enabled", "Filter": { "Prefix": "monthly/" },
      "Transitions": [ { "Days": 90, "StorageClass": "GLACIER" } ],
      "Expiration": { "Days": 365 } },
    { "ID": "noark-runs",    "Status": "Enabled", "Filter": { "Prefix": "runs/" },    "Expiration": { "Days": 400 } },
    { "ID": "noark-probes",  "Status": "Enabled", "Filter": { "Prefix": "probe/" },   "Expiration": { "Days": 7 } },
    { "ID": "noark-housekeeping", "Status": "Enabled", "Filter": { "Prefix": "" },
      "Expiration": { "ExpiredObjectDeleteMarker": true },
      "NoncurrentVersionExpiration": { "NoncurrentDays": 30 },
      "AbortIncompleteMultipartUpload": { "DaysAfterInitiation": 2 } }
  ]
}
```

```bash
aws s3api put-bucket-lifecycle-configuration --bucket "$BUCKET" --lifecycle-configuration file://lifecycle.json
aws s3api get-bucket-lifecycle-configuration --bucket "$BUCKET"
```

The first command prints nothing on success; the second must echo all six
rules back. What they mean:

- 7 daily, 5 weekly and 12 monthly backups are kept. Monthly backups move to
  the cheaper Glacier class after 90 days. (Scaleway rejects Glacier
  transitions shorter than 90 days.)
- In a versioned bucket, "expire" does not delete: it makes the version
  *noncurrent*. The housekeeping rule deletes noncurrent versions 30 days
  later, so a daily backup occupies storage for 7 + 30 days. Those 30 days
  are also how long an overwritten backup stays recoverable. Lower the number
  to save money, raise it to have longer to notice a problem.
- `runs/` holds a small JSON report per run (timings, sizes, status); a year
  of them is kept for monitoring and trends. See [run-report.md](run-report.md).
- The housekeeping rule also removes leftovers of uploads that were
  interrupted half way.

Adjust the numbers to taste. The prefixes must stay as they are.

### 1.4 A key that can only write

In the Scaleway console:

1. **IAM → Applications → Create application.** Name it `noark-app1`. An
   application is a non-human identity; its keys survive people leaving.
2. **IAM → Policies → Create policy.** Name it `noark-app1-write-only`.
   - Principal: the application `noark-app1`.
   - Add one rule. Permission set: **`ObjectStorageObjectsWrite`** and nothing
     else. Scope: *Specific projects* → the project that holds the bucket.
   - Create the policy.
3. **IAM → API keys → Generate API key.**
   - Bearer: the application `noark-app1`.
   - Expiration: *Never* (or put a rotation date in your calendar).
   - "Will this API key be used for Object Storage?" → **Yes, set up preferred
     Project** → the project that holds the bucket. This is easy to miss and
     without it the key looks for the bucket in the wrong project.
   - Copy the **access key** (`SCW…`) and the **secret key** (a UUID). The
     secret is shown once.

`ObjectStorageObjectsWrite` allows creating and editing objects. It does not
include reading or listing (`ObjectStorageObjectsRead`, `…BucketsRead`) or
deleting (`ObjectStorageObjectsDelete`). Step 4.4 proves that on your actual key.

To narrow the key further, to this one bucket and to `app1`'s prefixes, add a
bucket policy as shown in [bucket-setup.md](bucket-setup.md). That is optional.

---

## Part 2: PostgreSQL (on the server)

### 2.1 A read-only role

```bash
sudo -u postgres psql
```

```sql
CREATE ROLE noark_backup LOGIN PASSWORD 'choose-a-long-random-password';
GRANT pg_read_all_data TO noark_backup;
```

`pg_read_all_data` (PostgreSQL 14 and newer) grants read access to every
table, view and sequence, including ones created later, and nothing else. On
PostgreSQL 13 or older, grant `SELECT` on the tables and sequences of each
schema instead, or run the backup as the database owner.

### 2.2 The password goes in `.pgpass`, not in noark's config

noark refuses a connection string that contains a password. Cron will run
noark as root, so the password file is root's:

```bash
sudo sh -c 'umask 077; echo "localhost:5432:app:noark_backup:choose-a-long-random-password" >> /root/.pgpass'
sudo chmod 0600 /root/.pgpass
```

The fields are `host:port:database:user:password`, and host and port must
match the connection string in step 3.3 literally (`localhost`, not `127.0.0.1`).

### 2.3 Check `pg_dump` itself

```bash
pg_dump --version
sudo -u postgres psql -Atc 'SHOW server_version'
sudo -H pg_dump --schema-only "postgresql://noark_backup@localhost:5432/app" > /dev/null && echo OK
```

`pg_dump`'s major version must be the same as or newer than the server's; it
refuses to dump a newer server. On Debian and Ubuntu,
`apt install postgresql-client-16` (from the PostgreSQL apt repository)
provides a specific version. The last command must print `OK` without asking
for a password. If it asks, `.pgpass` does not match; if it prints
`permission denied`, the grant in 2.1 is missing.

---

## Part 3: noark (on the server)

### 3.1 Install

```bash
curl -fsSL https://raw.githubusercontent.com/niklas9/noark/main/install.sh | sh
noark version
```

The script verifies the download against the release's checksums, and the
checksums against the release's post-quantum ML-DSA-65 signature when
`openssl` is OpenSSL 3.5 or newer. Other ways to install, how to require the
signature, and how to verify a release by hand are in the
[README](../README.md#installing).

### 3.2 Make the recovery key (on your workstation)

Every backup is encrypted to a post-quantum age recipient (hybrid ML-KEM-768 +
X25519); noark does not run without one. Make the key pair on your
workstation, not on `app1`, with the [age tools](https://github.com/FiloSottile/age#installation)
version 1.3.0 or later (older versions have no `-pq`):

```bash
umask 077
age-keygen -pq -o noark-recovery.agekey
age-keygen -y noark-recovery.agekey          # prints the public age1pq1… recipient
```

Keep `noark-recovery.agekey` private, with a second copy somewhere safe:
without it no backup can be restored. Only the public `age1pq1…` line (about
2,000 characters) goes to the server. See [encryption.md](encryption.md).

### 3.3 Configure

```bash
sudo mkdir -p /etc/noark /var/lib/noark /var/tmp/noark
sudo chmod 0700 /var/lib/noark /var/tmp/noark
```

Credentials, from step 1.4, in a file only root can read. noark refuses to
start if the file is readable by anyone else.

```bash
sudo sh -c 'umask 077; cat > /etc/noark/credentials' <<'EOF'
NOARK_ACCESS_KEY_ID=SCWXXXXXXXXXXXXXXXXX
NOARK_SECRET_ACCESS_KEY=00000000-0000-0000-0000-000000000000
EOF
```

The configuration, `/etc/noark/noark.toml`:

```bash
sudo tee /etc/noark/noark.toml > /dev/null <<'EOF'
[noark]
host = "app1"
# Keep in sync with the crontab line in step 5.2.
schedule = "15 3 * * *"
state_dir = "/var/lib/noark"
temp_dir = "/var/tmp/noark"

[storage]
endpoint = "https://s3.fr-par.scw.cloud"
region = "fr-par"
bucket = "acme-backups"
credentials_file = "/etc/noark/credentials"
path_style = false

[encryption]
# The public recipient from step 3.2.
recipients = ["age1pq1…"]

[tiers]
daily = true
weekly = "sun"
monthly = 1

[[source]]
name = "app-db"
type = "postgres"
dsn = "postgresql://noark_backup@localhost:5432/app"
EOF
```

`temp_dir` needs room for one compressed dump: noark compresses to a temp
file, uploads it, and deletes it. Every key is explained in
[config.md](config.md).

### 3.4 Verify everything with `noark check`

```bash
sudo -H noark check --config /etc/noark/noark.toml
```

(`-H` makes sudo use root's home, so `pg_dump` finds `/root/.pgpass`, exactly
as it will under cron.) You should see:

```
noark 0.1.0 check for host app1
encryption: age post-quantum (ML-KEM-768 + X25519); recipients 4b1e…
config: 1 source(s), schedule "15 3 * * *", grace 6h
storage: bucket acme-backups at https://s3.fr-par.scw.cloud (virtual-hosted)
source app-db (postgres): ok [pg_dump (PostgreSQL) 16.4 (Debian 16.4-1.pgdg120+2)] schema-only dump succeeded
spool: empty
probe: wrote probe/app1/2026-09-21T091743Z
check passed
```

`check` validated the config, ran a real schema-only `pg_dump`, and wrote a
small probe object with your write-only key. If any line says `FAILED`, see
[Troubleshooting](#troubleshooting); the exit code is 1.

---

## Part 4: First backup

### 4.1 Dry run

```bash
sudo -H noark run --dry-run --config /etc/noark/noark.toml
```

```
dry run at 2026-09-21T09:17:44.008472559Z for host app1
app-db (postgres): ok [pg_dump (PostgreSQL) 16.4 (Debian 16.4-1.pgdg120+2)] schema-only dump succeeded
  would write daily/app1/app-db/2026-09-21T091744Z.pgdump.zst.age
  would write weekly/app1/app-db/2026-09-21T091744Z.pgdump.zst.age
  would write monthly/app1/app-db/2026-09-21T091744Z.pgdump.zst.age
```

All three tiers are due because this is the first run. From tomorrow it will
say `daily/` only, plus `weekly/` on the first run of each week starting
Sunday and `monthly/` on the first run of each month.

### 4.2 The real thing

```bash
sudo -H noark run --config /etc/noark/noark.toml; echo "exit code: $?"
```

```
INFO noark::commands::run: backing up source="app-db" tiers=[Daily, Weekly, Monthly]
INFO noark::commands::run: uploaded source="app-db" key="daily/app1/app-db/2026-09-21T091744Z.pgdump.zst.age" bytes=48213344
INFO noark::commands::run: uploaded source="app-db" key="weekly/app1/app-db/2026-09-21T091744Z.pgdump.zst.age" bytes=48213344
INFO noark::commands::run: uploaded source="app-db" key="monthly/app1/app-db/2026-09-21T091744Z.pgdump.zst.age" bytes=48213344
INFO noark::commands::run: manifest uploaded key="manifest/app1/manifest.json"
INFO noark::commands::run: run report uploaded key="runs/app1/2026-09-21T091744Z.json"
exit code: 0
```

Exit code 0 means everything due was uploaded. 2 means a dump failed, 3 means
an upload failed and was spooled to `/var/lib/noark/spool` for the next run.

### 4.3 Look at it from the outside (on your workstation)

The server cannot list the bucket, so look with your admin profile:

```bash
aws s3 ls --recursive "s3://$BUCKET/"
aws s3api head-object --bucket "$BUCKET" --key daily/app1/app-db/2026-09-21T091744Z.pgdump.zst.age
```

The listing shows the three backup objects, `manifest/app1/manifest.json`,
the probe from step 3.4, and `runs/app1/2026-09-21T091744Z.json`: the report
of this run, with start and end time, how long the dump and each upload took,
and the size before and after compression. Read it:

```bash
aws s3 cp "s3://$BUCKET/runs/app1/2026-09-21T091744Z.json" -
```

`head-object` shows the `Metadata` noark attached: `noark-sha256`,
`noark-bytes-uncompressed`, `noark-compression`, `noark-dump-ms`,
`noark-started-at`, `noark-tool` (the exact `pg_dump` version),
`noark-host`, `noark-source-name`, `noark-source-type`, `noark-version`.

### 4.4 Prove the key is write-only (on your workstation)

Do this once. It takes a minute and it is the whole point of the setup.

```bash
aws configure --profile noark-app1     # the application's keys from step 1.4, region fr-par
aws --profile noark-app1 s3 ls "s3://$BUCKET/"
aws --profile noark-app1 s3 cp "s3://$BUCKET/manifest/app1/manifest.json" -
aws --profile noark-app1 s3 rm "s3://$BUCKET/manifest/app1/manifest.json"
```

All three must fail with `AccessDenied`. If any succeeds, the policy from
step 1.4 has more than `ObjectStorageObjectsWrite`; fix it before relying on
the backups. Then remove the profile from `~/.aws/credentials` and
`~/.aws/config`: that key belongs on the server only.

---

## Part 5: Schedule it (on the server)

### 5.1 Logging

noark logs to stderr. Send it to a file and let logrotate keep it small:

```bash
sudo tee /etc/logrotate.d/noark > /dev/null <<'EOF'
/var/log/noark.log {
    weekly
    rotate 8
    compress
    missingok
    notifempty
}
EOF
```

### 5.2 Cron

```bash
sudo crontab -e
```

Add:

```
15 3 * * * /usr/local/bin/noark run --config /etc/noark/noark.toml >> /var/log/noark.log 2>&1
```

Pick a minute other than `:00` and keep `schedule` in `noark.toml` identical
to these five fields. If a run is still going when the next one starts, the
second logs a warning and exits with code 0; they never overlap.

### 5.3 Know when it fails

A backup that silently stopped a month ago is the classic failure. Two cheap
measures:

- Cron mails output to `MAILTO` if the server can send mail. Because of the
  redirect above it never has output, so instead use the exit code:

  ```
  15 3 * * * /usr/local/bin/noark run --config /etc/noark/noark.toml >> /var/log/noark.log 2>&1 || echo "noark failed with exit $? on app1, see /var/log/noark.log"
  ```

- Better, because it also catches a server that is down: a dead-man's-switch.
  Append `&& curl -fsS -m 10 https://<your-monitoring-ping-url>` to the cron
  line and have the monitoring service alert when no ping arrives for 26 hours.

Tomorrow morning, check `/var/log/noark.log` and list `daily/app1/app-db/`
from your workstation. There should be a second object.

---

## Part 6: Restore it once (on your workstation or a scratch server)

Needs `age` 1.3.0 or later, the recovery key from step 3.2, `zstd` and
PostgreSQL client tools at least as new as the `pg_dump` that made the backup.
Never do this on `app1` with admin keys.

```bash
KEY=$(aws s3api list-objects-v2 --bucket "$BUCKET" --prefix daily/app1/app-db/ \
      --query 'sort_by(Contents,&LastModified)[-1].Key' --output text)
aws s3 cp "s3://$BUCKET/$KEY" backup.pgdump.zst.age

# Integrity: both lines must show the same hash.
aws s3api head-object --bucket "$BUCKET" --key "$KEY" --query 'Metadata."noark-sha256"' --output text
sha256sum backup.pgdump.zst.age

age --decrypt --identity noark-recovery.agekey \
  --output backup.pgdump.zst backup.pgdump.zst.age
zstd -d backup.pgdump.zst                        # writes backup.pgdump
pg_restore --list backup.pgdump | head          # table of contents

createdb app_restore_test
pg_restore --dbname=app_restore_test --no-owner --exit-on-error backup.pgdump
psql app_restore_test -c '\dt'
```

Compare a few row counts with production, then `dropdb app_restore_test`.
Put a reminder in your calendar to repeat this every few months. More restore
scenarios (single tables, restoring over an existing database, Glacier) are
in [restore.md](restore.md).

---

## Troubleshooting

| Symptom | Cause and fix |
|---------|---------------|
| `credentials file … is readable by group/other; chmod 0600 it` | `sudo chmod 0600 /etc/noark/credentials` |
| `dsn must not contain a password; use ~/.pgpass or PGPASSWORD` | Remove the password from `dsn`; step 2.2. |
| `source app-db (postgres): FAILED` … `fe_sendauth: no password supplied` | `.pgpass` is not found or does not match. It must belong to the user running noark (root: `/root/.pgpass`), be mode 0600, and match host, port, database and user literally. Use `sudo -H` when testing by hand. |
| … `server version mismatch` | `pg_dump` is older than the server. Install the matching `postgresql-client-NN`, or set `pg_dump = "/usr/lib/postgresql/16/bin/pg_dump"` on the source. |
| … `permission denied for table …` | The role lacks read access; step 2.1. |
| `probe: FAILED` with 403 | Wrong keys, the policy is not attached to the application, the policy's project scope is not the bucket's project, or the API key's *preferred project* is a different one (step 1.4, third bullet). |
| `probe: FAILED` with 404 `NoSuchBucket` | Bucket name or region is wrong, or the key's preferred project is not the bucket's project. |
| `probe: FAILED` with 400 or a signature error | `region` does not match the endpoint, or the server clock is off (check `timedatectl`). For Scaleway keep `path_style = false`. |
| `probe: FAILED` with a DNS or connection error | Outbound HTTPS to `acme-backups.s3.fr-par.scw.cloud` is blocked, or the endpoint has a typo. |
| Exit code 3, `spooled for the next run` in the log | The upload failed after retries. The compressed dump is kept in `/var/lib/noark/spool` and uploaded at the start of the next run; `noark check` shows the spool size. Nothing to do unless it keeps happening. |
| Works by hand, fails from cron | Cron's `PATH` is minimal. Use absolute paths (as above) and, if `pg_dump` is not in `/usr/bin`, set `pg_dump = "/full/path"` on the source. |
| `aws` commands fail with checksum-related errors | Recent AWS CLI versions send checksums some S3-compatible services reject. `export AWS_REQUEST_CHECKSUM_CALCULATION=when_required AWS_RESPONSE_CHECKSUM_VALIDATION=when_required` |

## Where to go next

- More sources (SQLite, DuckDB, directories) and every option: [config.md](config.md)
- Object Lock, bucket policies per host, sizing: [bucket-setup.md](bucket-setup.md)
- Monitoring from outside: every run writes a report with timings and sizes, [run-report.md](run-report.md); what should exist is in the manifest, [manifest.md](manifest.md)
- A second server: repeat steps 1.4 to 5 with a new application (`noark-app2`)
  and `host = "app2"`. One bucket serves many hosts.
