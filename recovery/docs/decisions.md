# Decisions

An ADR-style log of choices made while implementing noark-recovery. Newest at
the bottom. The plans this implements are noark's `plans/02` (companion
milestones V2–V5) and `plans/05` Track B (guided recovery).

## 1. Rust, separate binary, independent parsers

The owner chose Rust, like the writer, on 2026-10-16. The companion is a
separate repository and binary with its own read-only key. It does not depend
on the noark crate: it parses reports, manifests, keys and metadata itself,
from the documented formats. A writer bug therefore cannot hide itself by
being shared with the reader. Dependencies are the versions already pinned in
noark's lockfile where they overlap, so the same audited crates are used.

Update, 2026-11-06: the package moved into the noark repository as the
workspace member `recovery/`, with its history. It is still a separate
package and binary with its own read-only key, and it still does not depend
on noark: the repository's `scripts/check-independence.sh` fails CI if either
package depends on the other or compiles in the other's source files. The two
now resolve against one lock file, so overlapping dependencies are the same
versions by construction. The reasons for the move are in noark's
`docs/decisions.md`.

## 2. A read-only bucket interface with pinned reads

The `Bucket` trait has list, HEAD and GET and nothing else; tests assert that
only GET and HEAD requests reach the HTTP mock. A GET is pinned to bytes
observed earlier: the version ID when the provider returned one (learned from
HEAD/GET, since ListObjectsV2 carries none), otherwise `If-Match` on the entity
tag. A changed object is the `object_changed` error, never a silent switch to
other bytes. Errors keep a category (`access_denied`, `object_archived`,
`object_missing`, `storage_unavailable`, ...) and drop remote error bodies.
Archived objects are reported, never restored: that needs bucket-owner action.

There is no total request timeout. reqwest's total timeout also covers the
response body, and a first version's five minutes would have cut off every
larger download. A 60-second read-inactivity timeout catches stalled
connections, each verification, drill and preparation bounds its download by
its own deadline, and the retry window of an hour lets `object_store` resume an
interrupted download with a ranged GET, which it only does inside that window.

## 3. Full enumeration on every scan

Each scan lists every report and source prefix with all pages and keeps no
cursor. Replay can deliver a report today under a run ID much older than
anything seen before; a `StartAfter` position would miss it forever. Reports
are fetched once per entity tag, so repeated scans cost one listing per prefix
and one manifest GET per host. Measured cost on a real provider is unknown.

## 4. One artifact model, ranked origins

v1 reports, v2 reports, object metadata and bare keys normalize into one
artifact. Origins rank `key_only < object_metadata < report_v1 < report_v2`;
a better origin replaces facts from a worse one and nothing replaces a known
fact with an unknown one. Two origins that disagree on the SHA-256 of the same
artifact produce a `conflicting_digest` anomaly. Tier copies share one artifact;
each stored object keeps its own identity and evidence.

Report-derived destinations must parse as `{tier}/{host}/{source}/{run_id}.{ext}`
with the report's host, the source's name and, for fresh uploads, the report's
run ID. Anything else is a `report_entry_rejected` anomaly and is never used.
A replayed artifact keeps its original capture time; an old backup uploaded
today is still an old backup.

Report v1 was never committed to the writer's repository, so its adapter
follows the documented normalization: flattened source fields, `bytes_compressed`
as the stored size, no encryption, a run ID without a random suffix. No real v1
report was available to test against; facts it lacks stay unknown.

## 5. Failure is not emptiness

A scan that cannot list or read something records the host as incomplete with
the reason and exits 2. A listing that contains a key `object_store` cannot
parse (an empty path segment, which anyone with write access can create) fails
as a whole; it is reported as `listing_contains_invalid_key` because the
companion cannot remove the key, and the host stays unknown until the bucket
owner renames or deletes it. Objects that change or vanish between listing and GET
are left for the next scan. Unsupported report schemas, oversized documents and
keys outside the expected layout are kept as anomalies, not silently skipped.

Verified locally: listings across pages, pinned and conditional GETs, error
categories, report/metadata merging, late replayed reports, expiry, replaced
objects and the manifest comparison, against an in-memory versioned bucket and
a wiremock S3 endpoint. Not verified: any real provider, its version-ID and
conditional-read behaviour, or listing cost at scale. Formatting, Clippy, the
tests and the 100% production line coverage gate passed on Linux aarch64.

## 6. Health as separate dimensions with stable reasons

One `verified: true` would hide what is actually known, so health has
separate dimensions (catalogue, freshness, tiers, encryption, incidents,
inventory, anomalies, verification, restore), each `ok`, `failing` or
`unknown` with a stable reason. Freshness uses capture time against the latest
scheduled occurrence whose grace elapsed, evaluated in the declared timezone;
tier periods use the writer's UTC rules, with the previous period accepted
until the first run of the new one plus grace. Evidence ages are capture ages,
so an old drill cannot vouch for the newest backup. A failed or stale scan is
`unknown`, never `ok`. Anomalies stay until acknowledged, except manifest
disagreements, which are recomputed on every scan. Transitions are stored so
notifications can be sent on change only; delivery stays outside this tool.

## 7. Verification levels, budgets and rotation

Verification records the strongest level established per stored object and
attempt, distinguishing failed bytes from unavailable evidence. Evidence about
an entity tag stays valid when a version ID for the same bytes is learned
later. Objects never attempted are verified first, newest capture first, then
the least recently attempted, within byte and time budgets; what does not fit
is deferred and visible as backlog. Decoding runs on a blocking thread with a
time and size limit and discards the output. Downloads are pinned, bounded to
the recorded size and written mode 0600 inside a 0700 scratch directory that
is removed afterwards.

Verified locally: health scenarios (missing and late backups, replayed old
backups, first deployments, weekly/monthly periods, DST and dense schedules,
partial-source runs, open incidents, anomalies, stale or failed catalogues,
verification and restore ages) and verification outcomes (plain and age
archives, missing and wrong identities, flipped and truncated bytes, header
tampering, descriptor mismatches, missing digests, changed objects, denied
reads, budgets and deadlines). Not verified: real providers, real large
archives, or decoding throughput. All four gates passed on Linux aarch64.

## 8. Drills build their own socket-only cluster

The default drill profile creates a PostgreSQL cluster with `initdb` inside the
attempt's private scratch directory and starts `postgres` on a Unix socket in
that directory only; it needs no container runtime and has no TCP listener.
Tools run as argument arrays with a cleared environment, so the companion's
own credentials and read key are not passed to them, and their standard error
is discarded because it can contain restored data. Backup content is untrusted
even when its digest matches: a compromised writer controls both. A first
version restored as the cluster's superuser, which would have let a crafted
dump run programs or read files as the companion's user, including identity
files and the read key. The bootstrap superuser now only creates an
unprivileged role and an empty database it owns; the restore and assertions
run as that role. The server still runs as the companion's user, so
PostgreSQL vulnerabilities remain a residual risk documented for operators,
and dumps that need a superuser cannot be drilled. The fixed database name is
safe because the cluster exists for one attempt. `pg_restore` runs with
`--exit-on-error --no-owner --no-privileges`; only operator-configured
assertions run, and their output is compared, never stored. The postmaster runs
in its own process group, receives a fast shutdown and is killed after a grace
period, and the scratch directory is removed. Environment failures are
unavailable evidence, distinct from a backup that fails to restore.

Verified locally with stand-in tools: every step and failure path, encrypted
inputs, slow and unrunnable tools, a server ignoring shutdown, cleanup and the
CLI exit codes. A real `pg_dump`/drill round trip exists as an opted-in ignored
test with a CI job; it was not executed here because no PostgreSQL server tools
are installed and downloading them was declined. CPU and memory limits are left
to the service manager. All four gates passed on Linux aarch64.

## 9. Recovery is plan, then prepare, then the operator

Selecting a recovery point and retrieving it are separate commands, so the
choice can be reviewed before anything is downloaded. Plans are versioned JSON
with non-secret identities only. `prepare` treats them as untrusted selections:
a first version trusted a plan's own digest, freshness flag and tool string
whenever the catalogue lacked the artifact, so an edited plan could name an
uncatalogued object with its own digest and suppress the "not the newest"
warning. Now the artifact and object must be in the preparing machine's
catalogue with matching facts, and everything acted on comes from there.
Writer-supplied text shown in `RESTORE.md` is reduced to a safe character set;
a tool string with line breaks could otherwise have added instructions.
`prepare` pins every version ID and entity tag the plan and catalogue know and
never falls back to another candidate, verifies and decodes in a private
staging directory beside the target and publishes by one rename after every
stage succeeded; on error only the staging directory is removed. The inventory, not the writer's
descriptor, decides which restore instructions apply. Instructions are built
from argument arrays, quoted for POSIX shells, with the target database as a
`${NAME:?...}` expansion that refuses to run unset, and never suggest `--clean`.

Verified locally: selection rules, untrusted plans, pinned retrieval failures,
bundle permissions and atomic publication, keep-download, shell rendering run
through `/bin/sh`, and that preparation only reads the archive's table of
contents. The end-to-end rehearsal with real PostgreSQL tools is an opted-in
ignored test with a CI job and has not been executed here. All four gates
passed on Linux aarch64 with 100% production line coverage.

## 10. A capture time cannot follow its upload

Capture times come from the writer's clock. A review found that a writer
whose clock ran a year ahead would produce one capture that kept freshness
and tiers `ok`, and stayed the plan's newest recovery point, until that date. A capture starts before its
upload, so a capture time more than an hour after the provider's
`LastModified` of the earliest present copy, or after now when no upload time
is known, is not believed: it counts for no health dimension and is never
chosen as a recovery point. Bounding by upload time rather than by now keeps
the verdict stable once the claimed time has passed. Freshness names
`capture_in_future` instead of the plain reason when such a capture arrived
after the occurrence that was due, so the cause points at the clock. The
bytes may be fine: verification still covers these objects.

The manifest's `schedule_timezone` is compared with the inventory like the
schedule itself, since freshness evaluated in the wrong zone is wrong by
hours. Writers older than the field declared none; they are compared as UTC,
the writer's default.

Verified locally with the in-memory bucket: a year-ahead capture before and
after its claimed date, a capture hours after its upload but before now, the
reason codes, and manifests with, without and with a differing timezone.

## 11. Acknowledged anomalies are kept

`acknowledge` deleted the anomaly, but scans record some anomalies on every
pass: each listed key outside the layout (`unexpected_object_key`,
`unexpected_report_key`) is seen again for as long as it exists. The
companion cannot remove it, and an object-locked bucket may not let anyone
remove it, so the source's `anomalies` dimension could stay `failing` with no
working acknowledgement. Recording such keys only when first seen would not
have helped on its own: after the deletion, the next scan sees the key for
the first time again.

An acknowledgement now sets `acknowledged_at` on the row instead, and `check`
and its anomaly list leave acknowledged rows out. Each recording carries a
fingerprint of what was observed: the entity tag of the object or report it
names, or the two disagreeing digests in sorted order. Recording an anomaly
again with the same fingerprint keeps its acknowledgement; a different one
raises it again. A flag that survived every recording would have hidden new
bytes written under an acknowledged stray key and a second replacement of an
acknowledged object, which is a new event under the same key.
`unexpected_source` has no fingerprint, since the source name is all it is
about: it stays acknowledged while reports keep naming the source, and the
manifest comparison still reports the mismatch. Manifest disagreements are
still deleted and recomputed by every scan, so they keep no acknowledgement,
and `acknowledge` refuses them instead of hiding one until the next scan.

The ledger schema is version 2. Opening a version 1 ledger adds the two
columns in place and keeps every row. Version 1 had deleted acknowledged
anomalies and recorded no fingerprints, so a stray key may need one more
acknowledgement after the first scan following the upgrade.

Verified locally with the in-memory bucket: acknowledged stray object and
report keys stay cleared across rescans and the source becomes satisfied; new
bytes under them, a new stray key, a second replacement of an object and a
third conflicting digest are flagged again, while the same two digests in
either order are not; manifest disagreements return on the next scan and the
command refuses them; a version 1 ledger is upgraded to the schema of a new
one and keeps its anomalies. Not verified: a real object-locked bucket. All
four gates passed offline on Linux aarch64 with 100% production line coverage.

## 12. Dependency advisories are handled for the whole workspace

The lock file and `deny.toml` are shared with noark, so advisories are fixed
or ignored once, for both programs; noark's `docs/decisions.md` §31 records
how. For this package it meant rusqlite 0.43 for the ledger, with no source
change, and zstd fixes for decoding untrusted objects. It loads age
identities only through identity files, which hold X25519 identities alone
while age's plugin support is compiled out, so it never uses the P-256 code
that one ignored advisory concerns. That ignore is gone since age 0.13 (§13
here, noark's §32), and identity files now hold post-quantum identities
alone. Later lock-file updates, such as url 2.5.9, are recorded in §31.

## 13. Only post-quantum archives and identities

noark now writes nothing but age archives encrypted to hybrid ML-KEM-768 +
X25519 recipients (noark's `docs/decisions.md` §32), and this program accepts
nothing else. age 0.13 is built without its `legacy` features, so only
`AGE-SECRET-KEY-PQ-1…` identities load and classical X25519 identity files
are rejected as invalid.

`decode` reads the age header itself, bounded to 64 KiB, before decrypting:
it must be the binary v1 header, name at least one `mlkem768x25519` stanza
and otherwise only age's random `-grease` stanzas. Plain zstd, armor,
X25519, scrypt, SSH, hardware-tag and plugin stanzas fail with
`not_post_quantum`, which counts as failed bytes, not missing evidence.
Checking the stanza tags here, rather than trusting that age could not
decrypt a classical stanza, also catches a mixed header in which a classical
recipient could read the same archive. The parser is this package's own; it
shares no code with the writer's equivalent check.

The per-source `encryption` policy (`required`, `none`, `any`) is removed;
a config that still sets it is rejected as an unknown field. The health
dimension `encryption` now fails whenever the newest artifact is recorded as
unencrypted. `recover prepare` refuses a backup the catalogue records as
unencrypted before downloading anything. Archives written before this change
stay readable with the reference `age` tools, not with this program.

TLS prefers X25519MLKEM768 through rustls's `prefer-post-quantum` feature;
a test checks the ClientHello object_store's client sends. All gates passed
with 100% production line coverage. Not verified: the PostgreSQL drill
against post-quantum archives, and a real provider's TLS.
