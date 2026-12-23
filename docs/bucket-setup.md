# Bucket setup

noark needs a bucket, a **write-only** key, and lifecycle rules that implement
retention. This page covers Scaleway Object Storage first, then any
S3-compatible service (AWS, MinIO, …).

## The principle

The key on the application VM can only add objects. If the VM is compromised,
an attacker can upload junk (which lifecycle rules eventually expire) but
cannot read, overwrite or delete existing backups. Combine with:

- **Versioning**, so the one object noark overwrites (`manifest/…/manifest.json`)
  keeps its history, and any accidental overwrite of a backup key is recoverable.
- **Object Lock** (optional but recommended), so even the bucket owner cannot
  delete objects before their retention expires.
- **Lifecycle rules per prefix**, which are the only retention mechanism.

## Scaleway

### 1. Bucket

Console → Object Storage → Create bucket. Choose the region matching
`storage.region` (e.g. `fr-par`; endpoint `https://s3.fr-par.scw.cloud`).
Enable **bucket versioning**.

If you want immutability, enable **Object Lock** at creation time (it cannot be
turned on later) with a default retention:

- *Governance* mode: users with a special permission can still shorten or
  remove retention. Good default for backups; recoverable from mistakes.
- *Compliance* mode: nobody, not even the account owner, can delete before the
  retention expires. Choose only if regulation demands it; a wrong retention
  value costs storage for its whole duration.

Set the default retention to at least the longest lifecycle expiry you plan
(e.g. 365 days for `monthly/`). Objects under `daily/` are then also locked for
that long, so either use a shorter default and accept that only `monthly/` is
fully protected, or accept the storage cost. Lifecycle *expiration* on a locked
object is deferred until the lock expires.

### 2. Write-only IAM application

Console → IAM → Applications → Create application `noark-<host>`.

Create a **policy** attached to that application with one rule:

- Scope: the project holding the bucket.
- Permission set: **`ObjectStorageObjectsWrite`** (write objects only; no
  `ObjectStorageObjectsRead`, no `ObjectStorageBucketsRead`, no `…Delete`).

Then create an **API key** for the application. Put the access key and secret
in `/etc/noark/credentials` (mode 0600) on the VM:

```
NOARK_ACCESS_KEY_ID=SCW...
NOARK_SECRET_ACCESS_KEY=...
```

Scaleway's permission sets are coarse; `ObjectStorageObjectsWrite` covers
`PutObject` and multipart upload. Whether it also covers `AbortMultipartUpload`
is not documented. Enable the `AbortIncompleteMultipartUpload` lifecycle rule
below in every case, so orphan parts from failed uploads are removed
regardless.

Bucket policies can narrow the application further (one bucket, and a prefix
per host):

```json
{
  "Version": "2023-04-17",
  "Id": "noark-write-only",
  "Statement": [
    {
      "Sid": "noark-app1",
      "Effect": "Allow",
      "Principal": { "SCW": "application_id:11111111-2222-3333-4444-555555555555" },
      "Action": ["s3:PutObject", "s3:AbortMultipartUpload"],
      "Resource": [
        "acme-backups/daily/app1/*",
        "acme-backups/weekly/app1/*",
        "acme-backups/monthly/app1/*",
        "acme-backups/manifest/app1/*",
        "acme-backups/runs/app1/*",
        "acme-backups/probe/app1/*"
      ]
    }
  ]
}
```

How Scaleway evaluates this (policy version `2023-04-17`): an action is
permitted only if it is allowed by **both** the bucket policy and the
principal's IAM policy, so the bucket policy narrows the IAM permission set
and never widens it. Once a bucket has a policy, principals it does not name
have no access at all, including you: add a statement for your own
`user_id` with the actions you need. The Organization Owner can always edit
the bucket policy, so a mistake is recoverable.

### 3. Lifecycle rules

Console → bucket → Lifecycle rules, one rule per prefix:

| Prefix | Rule |
|--------|------|
| `daily/` | Expire after 7 days |
| `weekly/` | Expire after 35 days |
| `monthly/` | Transition to Glacier after 90 days, expire after 365 days |
| `runs/` | Expire after 400 days (one ~1 KB report per run) |
| `probe/` | Expire after 7 days |
| (whole bucket) | Expire noncurrent versions after 30 days; remove expired delete markers; abort incomplete multipart uploads after 2 days |

Two Scaleway specifics:

- Transition rules created after 1 April 2026 require objects to be at least
  **90 days** old before moving to Glacier (30 days for One Zone). A shorter
  value is rejected.
- With versioning enabled, an expiration rule does not delete data: it turns
  the current version into a *noncurrent* one. The whole-bucket rule is what
  actually deletes it, 30 days later. A daily backup therefore occupies
  storage for 7 + 30 days. Those 30 days are also your protection against a
  compromised host overwriting an existing key (a write-only key can do
  that): the previous version survives as noncurrent for that long. Do not set
  it lower than the time you would need to notice.

Or apply [`examples/lifecycle-scaleway.json`](../examples/lifecycle-scaleway.json)
with the AWS CLI:

```bash
aws --endpoint-url https://s3.fr-par.scw.cloud --region fr-par \
  s3api put-bucket-lifecycle-configuration \
  --bucket acme-backups \
  --lifecycle-configuration file://examples/lifecycle-scaleway.json
```

Adjust the numbers to your recovery objectives; the prefixes are what matter.

### 4. Verify from the VM

```bash
noark check --config /etc/noark/noark.toml
```

`check` validates the config, preflights every source (tool present, file
readable, database reachable), reports the spool, and PUTs
`probe/{host}/{timestamp}`. A 403 means the key or policy is wrong, a 404 the
bucket name or endpoint, a 400 usually `path_style` or `region`. The probe
object expires with the `probe/` rule.

## Generic S3 / AWS / MinIO

### IAM policy

```json
{
  "Version": "2012-10-17",
  "Statement": [
    {
      "Effect": "Allow",
      "Action": ["s3:PutObject", "s3:AbortMultipartUpload"],
      "Resource": ["arn:aws:s3:::acme-backups/*"]
    }
  ]
}
```

This is exactly the policy the integration tests attach to the MinIO user
noark runs as (`tests/integration/setup-minio.sh`), and the suite includes a
test proving that key cannot list or read.

For MinIO set `path_style = true` and `endpoint = "http://minio:9000"`. HTTP
(not HTTPS) is only allowed when the endpoint starts with `http://`; use it on
trusted networks only.

### Versioning, Object Lock, lifecycle

```bash
aws s3api put-bucket-versioning --bucket acme-backups \
  --versioning-configuration Status=Enabled
aws s3api put-object-lock-configuration --bucket acme-backups \
  --object-lock-configuration '{"ObjectLockEnabled":"Enabled","Rule":{"DefaultRetention":{"Mode":"GOVERNANCE","Days":35}}}'
aws s3api put-bucket-lifecycle-configuration --bucket acme-backups \
  --lifecycle-configuration file://examples/lifecycle-scaleway.json
```

Object Lock must be enabled when the bucket is created on AWS
(`--object-lock-enabled-for-bucket`). Buckets with Object Lock require a
checksum on every upload; noark sends `x-amz-checksum-sha256` on every PUT and
part, so no extra configuration is needed.

## Object size

noark uploads anything larger than 16 MiB as a multipart upload and grows the
part size so that no upload needs more than 1000 parts, which is Scaleway's
limit (AWS allows 10 000). Up to about 15.6 GiB compressed, parts are 16 MiB;
a 100 GiB artifact uses ~103 MiB parts. Four parts are in memory at a time.
The ceiling is 1000 parts of 5 GiB, about 4.8 TiB per object.

## Sizing `temp_dir`

noark compresses each source into a temp file before uploading, so `temp_dir`
needs room for the largest compressed source. SQLite and DuckDB sources
additionally need room for one uncompressed copy of the database while it is
being compressed. The spool under `state_dir` holds compressed artifacts that
could not be uploaded, up to 7 days' worth in the worst case.
