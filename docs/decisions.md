# Decisions

An ADR-style log of choices made while implementing noark. Newest at the bottom.

## 1. `object_store` for S3, checksums for Object Lock

**Question (plan §17.1):** does `object_store` send checksums acceptable to a
bucket with Object Lock enabled?

**Answer:** yes. `AmazonS3Builder::with_checksum_algorithm(Checksum::SHA256)`
adds `x-amz-checksum-sha256` to every `PutObject` and `UploadPart` request and
carries the part checksums into `CompleteMultipartUpload`. The unit tests
assert the header is present. `aws-sdk-s3` was therefore not needed.

**Consequence:** the `Storage` trait is tiny (`put_file`, `put_bytes`) and the
choice stays local to `src/storage/s3.rs`.

## 2. Retries live in `object_store`, one request at a time

The plan asked for "retry the whole object up to 3 times (1s, 4s, 16s), never
on 400/403". `object_store` already retries *each request* on 5xx / 429 /
connection errors with exponential backoff and never on 4xx, which is exactly
that policy but at finer granularity (a failed 16 MiB part is retried, not the
whole 5 GB object). noark configures `RetryConfig { 1s, ×4, max 16s, 3 retries }`
and does not add a second retry layer. Any error that survives is spooled.

`object_store` does not expose the HTTP status structurally, so `StorageError`
recovers it from the message (`status code: NNN`). It is only used for log
hints ("403: check the policy"); nothing behaves differently on it.

## 3. Multipart uploads are driven by hand, not `WriteMultipart`

`object_store::WriteMultipart::finish` does not abort the upload when a part
failed, which would leave orphan parts until the bucket's
abort-incomplete-multipart rule fires. `S3Storage::put_multipart` reads the
file in `part_size` chunks, keeps at most 4 parts in flight, and calls
`abort()` on any failure. Wiremock tests assert the `DELETE ?uploadId` is sent.

## 4. Virtual-hosted endpoints include the bucket

`object_store` expects the bucket to already be part of the endpoint host when
virtual-hosted addressing is used. `effective_endpoint()` rewrites
`https://s3.fr-par.scw.cloud` into `https://<bucket>.s3.fr-par.scw.cloud`
when `path_style = false`, so operators write the plain regional endpoint in
both modes.

## 5. Weekly / monthly periods start on the configured day

The plan's example (`weekly = "sun"`, `monthly = 1`) needed a definition of
"due". noark defines a *period*: the weekly period starts on the configured
weekday, the monthly period on the configured day of month (clamped to the
month's length, so `31` works in February). A tier is due when the state file
has no upload for that tier inside the current period. A missed cron run on
the 1st therefore still produces a monthly on the 2nd, and a Sunday outage is
caught up on Monday. See `docs/config.md`.

## 6. State is updated only when every due tier is uploaded

Following the plan. If `daily/` succeeds and `weekly/` is spooled, the state
file does not record the weekly. The spool will upload the weekly object on
the next run, and the next run will *also* produce a fresh weekly because the
state still says none exists for this period. Two weekly objects in one week
is harmless (lifecycle rules expire them) and much simpler than tracking
per-tier spool state.

## 7. The manifest is uploaded whenever the bucket was touched

"After every successful run" was read as: whenever at least one upload
succeeded in this run (fresh or replayed), so a run where one source failed
still refreshes the manifest with the sources that did succeed. A run where
nothing reached the bucket does not upload a manifest; the previous one stays
valid. A failed manifest upload yields exit code 3.

## 8. `rusqlite` bundled cross-compiles with zig (plan §17.3)

Verified on aarch64 with zig 0.16 acting as C compiler and linker for both the
glibc host target and `aarch64-unknown-linux-musl`. Two things were needed
that `cargo-zigbuild` also does: drop rustc's `-Wl,--fix-cortex-a53-843419`
and `--target=<triple>` arguments (zig rejects them) and pass
`-C link-self-contained=no` for the musl target (zig provides its own crt
objects; rustc's would duplicate `_start`). `aws-lc-sys` builds with plain
`cc` when cmake is absent. The release workflow uses `cargo-zigbuild`, which
handles all of this itself.

## 9. Scaleway `ObjectStorageObjectsWrite` and AbortMultipartUpload (plan §17.2)

Not verifiable offline. `docs/bucket-setup.md` tells operators to enable the
bucket-level abort-incomplete-multipart lifecycle rule regardless, so orphan
parts are cleaned up even if the policy does not grant the abort call. The
MinIO integration policy grants only `s3:PutObject` and
`s3:AbortMultipartUpload`.

## 10. Five-field cron validation with `croner`

The `cron` crate wants a seconds field; `croner` parses classic crontab
syntax and is used with `Seconds::Disallowed` for validation only.

## 11. `std::fs::File::try_lock` instead of `fs4`

Stable since Rust 1.89 and portable to the BSDs, so the MSRV is 1.89 and one
dependency fewer.

## 12. Compression runs on the async task

zstd's encoder is synchronous. The pipeline reads the source asynchronously
and writes through the encoder inline. noark is a single-purpose CLI with a
multi-threaded runtime; nothing else needs the thread, so a blocking-thread
hand-off would add complexity without benefit.

## 13. Coverage is a gate

CI runs `cargo llvm-cov --fail-under-lines 100`. Every module ships with unit
tests; the S3 client is tested against wiremock, external tools (`pg_dump`,
`duckdb`) against small shell fakes, and the binary through `assert_cmd`.
The integration tests against MinIO/Postgres are additional and gated by
`NOARK_INTEGRATION=1`.

## 14. The run lock retries briefly before giving up

`flock` locks belong to the open file description and are inherited across
`fork`. A process that sits between `fork` and `exec` (noark itself when it
spawns `pg_dump`, or a parallel test harness) holds copies of its parent's
descriptors for a few microseconds, and during that window the parent's lock
cannot be re-acquired even after the parent released it. `RunLock` therefore
retries a busy lock five times, 20 ms apart, before reporting "another run in
progress". A genuinely concurrent run still exits 0 within about 100 ms.

Test modules live in sibling `tests.rs` files (`src/spool/tests.rs` for
`src/spool.rs`) and are excluded from the report with
`--ignore-filename-regex '(tests|testutil)\.rs$'`, so the gate measures
production code only. Two seams exist purely to make error paths reachable:
`RunLock::try_acquire_with` (injected lock primitive) and
`spool::move_file_with` (injected rename, for the cross-device fallback).

## 14. Tests run single-threaded

`.cargo/config.toml` sets `RUST_TEST_THREADS=1`. Tests that take the run lock
or execute a freshly written fake tool race with children forked by *other*
test threads: between `fork` and `exec` the child holds copies of every file
descriptor in the process, so a just-released flock still looks held and a
just-written script is still "open for writing" (`ETXTBSY`). noark proper
never executes files it wrote, and it spawns tools only while it holds the
lock. `RunLock` additionally retries a busy lock five times at 20 ms before
concluding another run is active, so a descriptor copy that lives for a few
microseconds is never mistaken for a concurrent run; a genuinely overlapping
cron run still exits within ~100 ms. With the retries the suite also passes
with parallel threads, but serial is the supported default and costs about
two seconds.

## 15. Part size grows with the object; at most 1000 parts

Scaleway Object Storage accepts 1 to 1000 parts per multipart upload (AWS:
10 000). With a fixed 16 MiB part size any artifact over ~15.6 GiB would have
failed on part 1001. `part_size_for` keeps 16 MiB as the minimum and otherwise
uses `ceil(size / 1000)`, applying the stricter limit everywhere rather than
adding a per-provider switch. Memory use is 4 parts in flight, so ~400 MiB for
a 100 GiB artifact; the ceiling is 1000 x 5 GiB per object.

Found while writing the Scaleway getting-started guide from their
documentation; not yet exercised against a real bucket with a large object.

## 16. One report object per run, next to the manifest

An external observer has to answer "did it run, how late, how long, how big"
from the bucket alone. The manifest cannot: it is overwritten, carries no
timings, and is not written when a run fails. Reading its version history
would work but needs `ListObjectVersions` and ties the observer to
versioning.

So each run PUTs `runs/{host}/{timestamp}.json` (see `docs/run-report.md`).
It fits the add-only model (a new key every time, nothing read back), costs
one small PUT, and failed runs produce one too. When the bucket is
unreachable the report goes through the spool like an artifact and arrives
later under its original name. If uploads failed and nothing got through, the
report is spooled without an attempt, to avoid a second full retry cycle.

Dump and compression are timed together because they are one stream; claiming
separate numbers would be fiction. Durations use a monotonic clock, timestamps
the wall clock. A few facts are duplicated into object metadata
(`noark-compression`, `noark-dump-ms`, `noark-started-at`) so a single `HEAD`
answers the common questions; upload time cannot be, since metadata is sent
before the upload completes.


## 17. Embedded age encryption and shared artifact facts

Use the MIT option of Rust `age` 0.12.1, with default features disabled and
native X25519 recipients only. The writer requires public recipients, no
private keys or extra runtime executable. Compression precedes encryption;
SHA-256 and stored-size accounting cover ciphertext. Finalize source execution,
zstd, then age before publishing an artifact. Retry and tier uploads reuse
the original ciphertext.

Report v2 carries one `artifact` descriptor per produced source artifact, also
saved in new spool sidecars and successful local `last` records. Historical
records deserialize with `artifact: null`; queue layout and existing state
scheduling semantics remain unchanged. Full per-tier state migration and final
invocation JSON remain plan 03 work. This implements the identity/size/report
subset of that foundation needed for encryption without introducing a second
artifact schema or migrating plan 04's queue format. Old binaries may discard
the new optional descriptors when rewriting local records; avoid downgrading
without preserving state and checking reader compatibility.

Allocate one timestamp-plus-128-bit-random run ID after locking, and reuse it
for every backup/report key. Report v2 names `work_outcome` and `work_exit_code`
explicitly: its immutable contents describe work before its own delivery. A
report delivery failure can still change the process exit code. Dry runs show
a labelled preview ID.

TOML errors retain only the input offset and a generic diagnosis. Parser error
messages and Debug output can echo private material pasted into a public-key
field, so neither the original error nor its excerpt is retained.

The encryption module has no Linux-specific API. Tests now use a portable
effective-UID lookup and a named I/O error kind instead of `/proc` and errno
26. Native FreeBSD/OpenBSD/NetBSD CI jobs are provided; their execution and
Windows support remain unverified. Linux interoperability with the independent
Go age CLI and SQLite recovery was exercised. Full PostgreSQL restore drills
are implemented but were not executed here (Docker unavailable).

The dependency audit identified advisories in the existing TLS dependency.
The lockfile updates `rustls` from 0.23.44 to the compatible 0.23.46 patch;
`cargo deny check` passes with this version.

## 18. Versioned local state and final invocation results

Schema-v2 state retains the legacy tier timestamps as capture-time indexes and
adds nullable per-tier destination facts. Migration never invents historical
keys or upload times. Each remote acknowledgement is saved independently, and
an older capture cannot replace newer tier evidence. One bounded pre-v2 copy
is retained. Local record replacement uses a private temporary file, file sync,
rename and directory sync; these calls are not evidence of power-loss testing.

A remote report cannot include its own delivery result. The owner saves work
locally before delivery, then writes a separate final result, including report
delivery and local-save status. A locked-out invocation returns 4 and cannot
replace the active owner's records. Result persistence failure outranks work
failures. Fresh-completion predicates exclude no-work and filtered full-scope
claims, so exit 0 alone must not trigger a backup heartbeat.

The declared schedule timezone defaults to UTC and is independent of UTC tier
boundaries. External schedulers must use that declared timezone.

For this foundation, formatting, Clippy, 172 library tests, 8 CLI tests, 2 tier
tests and the required 100% production line coverage gate passed on Linux.
Docker-dependent restore tests remained explicitly ignored.

## 19. Read-only bounded queue inspection

Queue inspection is shared by status, listing and capacity accounting. It reads
bounded metadata, validates entry IDs and key traversal, rejects symlinked queue
directories/payloads, and reports malformed, missing, orphaned and newer-schema
entries without deleting them. Directory enumeration is bounded and a truncated
snapshot cannot be used as a complete writer queue. Snapshots are best effort
while a writer is running; deterministic filesystem-failure tests cover entries
vanishing between enumeration and metadata reads.

Cross-filesystem move fallback is restricted to the named `CrossesDevices`
error. Permission and other rename errors no longer trigger copy/delete.
Formatting, Clippy, tests and the required 100% line-coverage gate passed on
Linux for this inspection milestone. Durable staging, migration and incident
policy follow separately; this checkpoint does not claim those are complete.

## 20. Durable queue ownership and replay

Produce final stored bytes on the spool filesystem, sync complete data and
metadata, then rename into pending before any PUT. Record each acknowledged
key in source state before removing it from the entry. Persist delivered state
before cleanup. A crash between remote acknowledgement and local persistence
can repeat the original PUT; delivery is at least once, without remote probes.

Replay verifies stored size and SHA-256, including ciphertext, within the entry
deadline. Exhausted, corrupt or ambiguous entries remain local in quarantine.
Persist quarantine intent and a separate incident before moving bytes. Bounded
metadata and scans fail closed; unknown future schemas remain untouched.
Resolved incident history is bounded, open incidents are retained, and a failed
explicit retry may reopen a resolved incident. Destination identity prevents
silently moving backlog between buckets. Legacy binding and report hashes are
labelled assumptions, not invented historical evidence.

Fault-injection tests exercise every production/acknowledgement/cleanup commit
point, interrupted migration, duplicate ownership, per-tier success followed by
local failure, corruption and expiry boundaries. A Linux test also exercises a
real cross-filesystem copy via /dev/shm. These verify process-restart behavior,
not power-loss guarantees. Private directories and the writer lock coordinate
cooperating processes, not a privileged attacker modifying files concurrently.
The four required gates passed on Linux with 100% production line coverage.
Docker/MinIO/PostgreSQL and native BSD execution remain unverified here.

## 21. Local queue maintenance and source-independent inspection

Separate structural configuration validation from live source inspection so a
missing database or unmatched source glob cannot prevent backlog recovery.
Read-only list/verify load no credentials and perform no queue migration or
lock-file creation. Exact-ID selection shares the bounded scanner, probes only
validated paths and can operate when a full queue snapshot would be truncated.
Ambiguous IDs and unknown newer formats are refused by mutation commands.

Maintenance uses the writer lock. Retry can override age/attempt thresholds
but cannot bypass stored-byte verification or destination binding. Discard
records intentional loss before unlinking and never follows links or deletes
remote objects. Acknowledgement preserves incident history without inventing
successful delivery. Output failures propagate even if the selected mutation
has already committed; repeating the command must inspect current local state.

Tests exercise outage/retry with original bytes, corruption, migration, large
queues, exact-ID ambiguity, missing sources/credentials, held locks, symlinks,
unknown formats and broken output streams. Formatting, Clippy, tests and 100%
production line coverage passed on Linux; no Docker or native BSD run was made.

## 22. Read-only local status and bounded diagnostics

Status opens an existing lock read-only with no symlink following and briefly
tries the OS lock. A held lock means running; an absent/unheld lock means not
running at observation time; unsupported/inaccessible probes mean unknown.
Keep active markers and finalized results separate. A multi-file snapshot is
always best effort and query success does not imply healthy backups or remote
verification. State parsing reports the actual legacy/versioned format without
migration. Status uses the same queue scanner and never hashes payloads.

Cron evaluation uses the existing croner dependency with Jiff timezone support.
Tests exercise fixed and interval jobs across DST gaps/folds, day-of-month OR
day-of-week matching, UTC tier boundaries, month-end clamping and future state.
Status describes this evaluator's policy; external schedulers must be matched
or configured in UTC. The writer still has no internal scheduler.

External tool stderr, arbitrary database errors and remote HTTP error bodies
can contain credentials. Display/Debug and persistent work reports now omit
that text, keeping I/O categories, HTTP status and static guidance. Historical
source/upload error strings are omitted from status without rewriting the saved
record. Config rejects endpoint userinfo/query/fragment and unsafe host/key
components without echoing rejected values. This deliberately reduces automatic
diagnostic detail; inspect a source tool directly in a private operator session.

All four required gates passed on Linux with 100% production line coverage.
Status tests cover missing sources/credentials, active/stale/unknown locks,
legacy/future/corrupt state, queue classes, filtering, output failures, and no
filesystem writes or remote calls. Systemd examples passed the local verifier
with the built binary path substituted in a temporary copy; deployment, native
BSD scheduling and Docker integration were not exercised.

## 23. Capacity admission and bounded artifact writes

Use portable statvfs available-to-caller bytes and filesystem identity, with
optional inode counts. Probe an existing ancestor without creating directories.
Account with the same bounded queue scanner used for inspection; unknown nested
contents make accounting incomplete and block new writes. Combine raw scratch
and stored output on shared filesystems. Estimates are admission hints; bounded
final writes enforce the managed budget and periodically refresh free space.

Reserve control capacity for reports, incident records and atomic state/metadata
replacement. Count temporary replacement bytes conservatively. Never evict queued
artifacts for bookkeeping. An exhausted reserve or a cap reduced below usage can
prevent bookkeeping and requires explicit operator capacity changes. There is no
unbounded exception for control files.

Linux tests inject disk space, inodes and probe failures, exercise shared and
separate filesystem accounting, and simulate outage, growth to the cap and later
delivery. All four gates passed with 100% production line coverage. No real disk
was filled. Raw database-copy runtime controls remain a separate implementation
step; neither polling nor estimates provide host-wide quota isolation.

## 24. Source cancellation owns cleanup

Each source has a cancellation token and completion tracker. Register workers
before spawning them; on timeout or production failure, cancel, drop the owned
production future, then await all tracked work. Blocking SQLite backup checks
before each 100-page step. Its result channel drops abandoned scratch guards
before signalling completion. Tar workers are tracked and stop on broken pipes.

External tools run in separate Unix process groups. Supervision concurrently
drains bounded diagnostic buffers, polls raw scratch capacity every 250 ms, kills
the group on cancellation (and leftover descendants after normal completion),
and reaps the direct child. Diagnostics retain 64 KiB per stream, while continuing
to drain excess output. The writer does not claim to reap grandchildren adopted
by the system. Auxiliary checks and cleanup hooks have a 30-second budget.

DuckDB copy work retains its temporary directory through tool termination.
Filecopy keeps the application paused until the tar worker has finished reading
the database, including abandonment. After a successful pre hook, a post hook
uses its own bounded cleanup budget even if the source was cancelled. A failed
pre hook does not trigger the post hook; operators must make hooks recoverable.

Tests use real local processes and SQLite with injected disk loss. They verify
bounded diagnostics, child reaping, scratch removal after completion and resume
hook ordering. The scripted outage/capacity exercise also covers encrypted replay
and preserved backlog. No OS syscall interruption or host-wide quota guarantee is
implied; native BSD, Docker and real-provider execution remain unverified here.
Formatting, Clippy, the full test suite and the 100% production line-coverage
gate passed on Linux. The scripted local exercise also passed.

## 25. Explicit compression workers and multipart buffers

Enable zstd's worker support with an explicit 0–32 worker setting. Zero retains
synchronous behavior; worker count is not a total CPU limit. Finish the encoder
before age finalization and stored-byte hashing complete. Decoding tests compare
raw content across zero and multiple workers, without requiring identical frames.

Multipart concurrency accepts 1–16 and defaults to four. The producer waits for
a completion after filling its configured slots before reading another part.
Payload buffers therefore scale with part size times concurrency, plus library
overhead; small PUTs retain the existing 16 MiB in-memory threshold. Keep the
1,000-part calculation and reject objects above an application ceiling of five
trillion bytes before making remote requests. This is an application ceiling,
not a claim that every provider accepts that size.

Local HTTP tests hold part responses open and verify the configured number of
requests in flight. Sparse-size rejection makes no remote calls. Both Linux
aarch64 and x86_64 musl release builds succeeded with worker support; the native
aarch64 binary also ran its version command. No speedup benchmark or native BSD
worker execution was performed. Aggregate bandwidth pacing remains separate.
All four required gates passed with 100% production line coverage on Linux.

## 26. Aggregate upload pacing at the request body

`object_store` 0.14.1 accepts a custom `HttpConnector`, but its request body
is a fixed type and its reqwest client is private. A sleep before `put_file`
or while reading the local file cannot bound what the library then sends,
including internal retries. noark therefore supplies its own HTTP service. It
takes the already signed request, keeps method, URL, every header (signature
and SHA-256 checksum included) and the exact byte sequence, and replaces only
the body with a stream that waits for credit before handing each chunk to the
connection. Every library retry passes through the service again and is paced
and counted again. A declared `Content-Length` keeps streamed bodies unchunked;
empty bodies stay sized empty bodies as before.

One token bucket per storage client serves the whole invocation: tiers,
concurrent parts, replay, manifest, report and probe. Credit is integer
byte-nanoseconds on Tokio's monotonic clock. Chunks are a tenth of a second of
the rate, between one byte and 32 KiB, so very low rates still progress. The
credit cap is the larger of 64 KiB and 20 ms of the rate. A first version
capped credit at exactly one 64 KiB chunk: every chunk then had to wait from
empty to full, and the millisecond timer's late wake-ups discarded the credit
earned meanwhile. A review measured 75% of the configured rate at 10 MB/s, 25%
at 100 MB/s and about 40 MB/s at 1 GB/s; a real-time test now shows 100 MB/s
within a few percent, where the old sizing took 3.7 times as long. A fair
semaphore orders waiters, the state mutex is never held across a sleep, and a
cancelled waiter gives up its place without consuming credit. The rate counts
request payload bytes only.

The replacement client mirrors the options noark had used through
`object_store`: platform trust, environment proxies, HTTP/1 only, no response
decompression, 30-second connect timeout and shuffled DNS answers. It also
mirrors `object_store`'s private reqwest error classification, because that
kind decides retries: connect and unsent-request failures retry, timeouts and
interrupted transfers retry only when idempotent, unknown and decode errors do
not. Real-socket tests produce each class. The user agent is now `noark/VERSION`.
A streamed body cannot be replayed, so a redirect of a non-empty request is no
longer followed; use the bucket's regional endpoint, as the examples do.

Request timeouts become five minutes plus the body's transfer time while sharing
the rate with every in-flight part; the caller's deadline still bounds the
operation. The retry window grows to ten minutes when paced, not further:
retries resend the original SigV4 signature, which providers accept for about
15 minutes, and a later retry would fail as a 403 that looks like a policy
error. A delivery whose lower-bound transfer time exceeds the remaining deadline
sends nothing and reports `insufficient_upload_budget`; the entry stays queued.

Multipart uploads run in a tracked task. Dropping the caller (a timeout) closes
its result channel; the task stops sending parts and makes a bounded 5-second
abort. `Storage::settle` waits for those tasks before delivery moves on, so the
abort is not merely assumed from dropping a future. The queued artifact is never
touched. Single PUTs have nothing to abort.

Verified locally: aggregate pacing across concurrent parts, retries and a
following report against wiremock; real-time throughput at 100 MB/s; body
consumption at the HTTP boundary;
preserved signature, checksum and length headers; abort after timeout; retry
classes from closed, malformed and reset connections; fake-clock bucket
arithmetic, FIFO order and cancellation. Not verified: a real provider, TLS
endpoints, proxies, and any end-to-end throughput measurement. All four
required gates passed on Linux aarch64 with 100% production line coverage.

## 27. Sampled progress and service-manager resource controls

Progress is sampled, never logged per chunk. Work updates atomics as bytes
flow (raw, compressed and stored counts in the pipeline; attempted and
acknowledged payload in the transport) and a small description at phase
changes. One observer, selected against the run's own future, wakes every
`progress_interval` (default one minute, at least one second, or disabled),
logs one `noark::progress` event and replaces `active-run.json` with the latest
sample. Because the observer runs in the owner's task and is dropped only at
its sleep, it can never rewrite the active record after the finalized result
has removed it. Sampling is best effort: a failed refresh is skipped.

Committed progress counts remote acknowledgements only. A destination counts
when its PUT or CompleteMultipartUpload is acknowledged; acknowledged parts of
the destination in flight add to the percentage but are capped below its size,
and an aborted upload's parts stop counting. Attempted traffic is reported
separately and includes every retry, report and manifest byte. Dump totals are
unknown in advance, so the dumping phase shows counters and elapsed time only.
The ETA extrapolates the committed rate of the current phase and is omitted
until something has been acknowledged. Run reports are not tracked.

Resource isolation stays with the service manager. The systemd example keeps
priority controls and memory limits and lists optional hard CPU, I/O and task
caps; `systemd-analyze verify` (systemd 257) accepted the unit with and without
those optional lines, using a temporary copy pointing at the local build. The
memory figures in `docs/config.md` are arithmetic from part size and
concurrency, not measurements. Local tests exercise counters, sampling, logged
JSON fields, status output during an upload and a failed refresh; no real
long-running backup, journald deployment or provider upload was observed.

## 28. Signed releases: minisign over SHA256SUMS, plus build provenance

*minisign was removed before any release was published: ML-DSA-65 (§33) is
the only release signature (§34). The build provenance attestation stays.*

`SHA256SUMS` published in the same release as the tarballs shows that a
download is intact, not where it came from: whoever can replace a tarball can
replace the sums as well. A longer hash such as SHA-512 changes nothing about
that, so the sums stay SHA-256. Every release is now signed in two ways, because
they suit different verifiers:

- **minisign.** The release job signs `SHA256SUMS` with an Ed25519 key and
  publishes `SHA256SUMS.minisig`. One signature covers every tarball listed,
  and the trusted comment names the tag (`noark v0.1.0 SHA256SUMS`).
  Verification needs only the public key and a small tool, packaged in Debian
  12 and Ubuntu 24.04 or newer, and works offline, so this is what `install.sh`
  checks.
- **Build provenance.** `actions/attest` records a SLSA provenance attestation
  for each tarball, signed through Sigstore with a short-lived certificate for
  the workflow's identity: repository, `release.yml`, tag and commit. There is
  no key to keep, but `gh attestation verify` needs the GitHub CLI, logged in
  and online, which servers rarely have. Attestations in private repositories
  need GitHub Enterprise Cloud, so the repository must be public when a release
  is tagged. `actions/attest-build-provenance` has been a thin wrapper around
  `actions/attest` since v4, and its README sends new users to the latter.

The minisign key was generated without a password on the maintainer's machine
and is stored as the `MINISIGN_SECRET_KEY` secret (the whole key file, both
lines); a password kept in the same secret store would protect nothing. The
release job uses the `release` environment, so the secret can live there with a
deployment rule that admits only `v*` tags. The public key is in `install.sh`
and `README.md`. Before it publishes, the release job installs the freshly
signed files with `install.sh` and `NOARK_REQUIRE_SIGNATURE=1`, checks that the
README shows the key `install.sh` verifies with, and runs the README's
`gh attestation verify` command on each tarball. A secret that does not match
the published key fails the release instead of shipping signatures that nobody
can check.

The attestation is made in the release job, not the build job: the build job
runs the build scripts of third-party crates with the job's token, so it keeps
`contents: read` and never gets `id-token: write`. The workflow-wide default is
now read-only; only the release job writes.

`install.sh` checks the signature whenever `minisign` is on the PATH, and a
missing or invalid signature then aborts the install. Without minisign it
installs with a warning that only the checksum was verified, and repeats that
in its last line. `NOARK_REQUIRE_SIGNATURE=1` refuses instead, before
downloading anything; values other than 0 and 1 are rejected, so a typo cannot
quietly mean "off". Mirrors used through `NOARK_BASE_URL` must carry
`SHA256SUMS.minisig` as well. The existing safeguards stay: everything runs from
`main`, and without a SHA-256 tool there is no install.

Neither signature protects against a compromised repository. Whoever can push a
`v*` tag gets it built, signed and attested, and `install.sh` comes from `main`,
so whoever controls the repository can also change the key it checks. The
signatures catch release files or a mirror changed on their own; beyond that, a
user needs a copy of the key obtained earlier or elsewhere. There is no rollback
protection: a mirror asked for the latest release can serve an older, genuinely
signed one. minisign has no revocation; if the key leaks or is lost, generate a
new pair, replace the secret and the key in `install.sh` and the README, and say
so in the release notes.

Verified locally on Debian 13 aarch64 with minisign 0.12, shellcheck 0.10, dash
and bash, using throwaway keys and a mirror produced by the workflow's own
`Combined checksums`, `Sign SHA256SUMS` and `Install from the signed files`
scripts (apt stubbed, a debug build standing in for the musl binary): installs
with and without minisign, strict mode, a missing signature, sums altered after
signing or re-signed with another key, an altered tarball under genuine sums,
the real key rejecting a test signature, no SHA-256 tool, piping into `sh`, the
`/latest` redirect over HTTP, every truncation of the script, a secret with a
trailing newline, a password-protected key failing rather than hanging, and the
README key check. The `install.sh` cases among them are now a test that CI runs
(§29). The release key's public half, recreated from the secret key with
`minisign -R`, matches `install.sh`; the release key signed nothing.
shellcheck passes on `install.sh`, `tests/integration/setup-minio.sh` and the
release workflow's new steps. The `gh attestation verify` flags were checked
against the gh 2.103.3 source. Not verified: the workflow has never run, so
`actions/attest`, the attestation check, minisign 0.11 from Ubuntu's archive on
the runner, the environment secret and the published release are untested, and
`gh attestation verify` has not been run anywhere.

## 29. `install.sh` is tested against a signed test release

*The test release is now signed with ML-DSA-65 alone (§33, §34).*

`tests/install/test-install.sh` builds a release in a temporary directory, laid
out as the release workflow publishes it (a tarball per program and target,
`SHA256SUMS` and `SHA256SUMS.minisig`), and runs `install.sh` against it through
`NOARK_BASE_URL=file://…`. CI runs it on every push, in a job of its own that
needs minisign from Ubuntu's archive but no Rust toolchain.

- Nothing is built. Each tarball holds a stub that prints its version and
  target, which also shows that the tarball for this machine was the one
  installed.
- Every run makes throwaway keys. The cases run a copy of `install.sh` that
  differs only in its `MINISIGN_PUBKEY` line, and the test checks that it does.
  `install.sh` deliberately has no setting for the key it trusts: whoever could
  set the installer's environment could then make it trust their own key. The
  unmodified `install.sh` runs once and must reject the test signature. The
  release key signs nothing.
- PATH decides whether minisign or a SHA-256 tool is installed. Each case runs
  in an empty environment whose PATH is a directory of links to every command
  on the caller's PATH, minus the ones the case hides. `sudo` is always hidden,
  so no case can install as root, and `curl` is a wrapper that logs each call,
  which shows that a refusal came before any download.
- The script is piped into `sh` and into `bash`, as `curl … | sh` does, and is
  also passed as a file once per shell.

The cases are a verified install; no minisign, with the warning and a summary
line saying that the signature was not verified; `NOARK_REQUIRE_SIGNATURE` set
to 1 with minisign and to 0 without it; set to 1 without minisign or to an
invalid value, both refused before any download; and refusals that install
nothing for a missing `SHA256SUMS.minisig`, sums altered after signing, sums
re-signed with another key, an altered tarball under genuine sums, the release
key meeting the test signature, and no SHA-256 tool. Each case also checks that
`install.sh` removed its temporary directory. Two static checks come first:
`install.sh` sets one well-formed minisign public key, and the README shows the
same key. Last, every prefix of `install.sh` is piped into `sh`. None may
download or install anything unless it ends in the final `main` call, and the
complete script must, as the control.

Not covered: the `/latest` redirect, which needs HTTP; installing through
`sudo`; the release workflow's own steps (signing, the pre-publish install, the
attestations); and anything GitHub serves.

Verified locally on Debian 13 aarch64 with minisign 0.12, dash 0.5.12 and bash
5.2: the 97 checks pass in about four seconds, shellcheck 0.10 is clean, and
each of 17 deliberately broken copies of `install.sh` or the README fails the
test, among them a skipped or ignored signature check, strict mode applied only
after downloading, a command at the top level, and a mismatched key. Not
verified: the CI job has never run, so the test is untried on x86_64 and with
the minisign 0.11 in Ubuntu's archive.

## 30. One repository, two packages that share no code

`noark-recovery`, the read-only companion of plans 02 and 05, was built in a
repository of its own. On 2026-11-06 it moved into this one as the workspace
member `recovery/`, its eleven commits rewritten under that directory with
authors, dates and messages unchanged.

Writer and reader meet only at the bucket formats: key layout, run reports,
the manifest, object metadata and the age encryption. Apart, nothing tested
them together; the companion's tests build artifacts shaped like the writer's
themselves. Together, a format change and the reader's matching change land in
one commit, one lock file pins the dependencies both use, and one CI, one
release and one set of instructions replace two.

What did not change:

- Two packages and two binaries, each with its own key: the writer keeps its
  upload-only storage interface and write-only key, the reader its list, HEAD
  and GET and its own read-only key (`NOARK_RECOVERY_*`; it ignores the
  writer's variables).
- No shared code. The reader parses reports, manifests, keys and metadata
  itself, from the documentation, so that a writer bug cannot hide itself by
  being shared with the reader. There is deliberately no shared format crate.
  `scripts/check-independence.sh` fails CI if either package depends on the
  other (dev and build dependencies included, on every target) or if any Rust
  file uses `#[path]` or `include!`. Each of those violations, and a failing
  `cargo tree`, was introduced in a scratch copy and made it fail.

noark stays at the repository root, so that its paths in the docs, plans and
history stay valid. `[workspace.package]` holds the version, edition, minimum
Rust version, licence and repository URL of both, so the two binaries always
carry the release's version. Build profiles, the lock file, `deny.toml`,
`rust-toolchain.toml`, `rustfmt.toml` and `.cargo/config.toml` exist once, at
the root; the companion's copies matched them or were narrower. Each package
keeps its own README, docs, examples and decisions log.

With a root package, plain `cargo test`, `cargo clippy` and `cargo llvm-cov`
select noark only. In a scratch workspace, a member with an untested function
passed `--fail-under-lines 100` that way and failed with `--workspace` (80% of
lines). The gates in `AGENTS.md` and CI therefore pass `--workspace`, and so
does cargo-deny, which by default checks only the root package's graph.

One `v*` tag releases both programs: a tarball per program and target, one
`SHA256SUMS` over all of them, signed as in §28, and an attestation per
tarball. Each package is built in its own cargo invocation, so that each
binary gets only its own dependency features and nothing in `recovery/` can
change the writer's binary. The workspace tests build both together with the
union of their features, so CI also checks each package on its own.
`install.sh` installs noark unless `NOARK_PROGRAM=noark-recovery` asks for the
companion, which belongs on the machine that checks and restores backups; an
unknown program is refused before any download. `cargo install --git` now
needs the package name, because cargo refuses to choose between two packages
with binaries.

Verified locally on Debian 13 aarch64: the four gates with `--workspace` (100%
of lines in both packages), noark-recovery's tests in a build of that package
alone, the independence check and its failure cases, cargo-deny's bans,
licences and sources (its advisories check fails on main as well, on
advisories published after the lock file was last updated), shellcheck, the
install test with the new cases, and a dry run of the release job's package,
checksum, signing and install steps, with debug builds standing in for the
musl binaries and a throwaway key. Not verified: no CI job has run, the
companion's PostgreSQL drill and noark's Docker integration tests have not
run, and no end-to-end test yet runs the real writer against the real reader
(see `TODO.md`).

## 31. Security advisories: update what can be updated, ignore only what cannot

On 2026-11-18, `cargo deny --workspace check advisories` reported twelve
RustSec advisories, all published after the lock file was last updated. Eight
had a fixed release within reach and are fixed by updating:

- zstd 0.14.4, zstd-safe 8.3.0 and zstd-sys 2.1.3 (RUSTSEC-2026-0391, -0398,
  -0403 and -0410). Both programs use zstd: noark compresses, and
  noark-recovery decodes objects from the bucket, which it treats as untrusted.
- tokio 1.54.1 (RUSTSEC-2026-0386), rustls-webpki 0.103.17 (RUSTSEC-2026-0382)
  and rustix 1.1.6 (RUSTSEC-2026-0486).
- rusqlite 0.43.0 with libsqlite3-sys 0.40.0 (RUSTSEC-2026-0459, a CVE in the
  bundled C SQLite). This is the only manifest change: rusqlite 0.40 cannot use
  a fixed libsqlite3-sys, and both packages move together because a build can
  hold only one libsqlite3-sys. No source change was needed.

Cargo picked the newest versions whose declared `rust-version` allows 1.89;
rusqlite 0.43 declares exactly 1.89.

The other four have no fixed release the workspace can use. `deny.toml`
ignores exactly those advisory IDs, each with its reason, rather than relaxing
a whole category:

- RUSTSEC-2026-0387, timing variability in crypto-bigint before 0.7.6. age
  0.12.1, the newest release, depends on p256 0.13 and through it on
  crypto-bigint 0.5, which has no fixed release. age uses P-256 only for its
  "tag" recipients, which encrypt to hardware tokens. noark parses its
  recipients as X25519 only, and an age identity file holds only X25519
  identities when age's plugin support is compiled out, as it is here. So
  neither program ever performs a P-256 operation on a secret: the code is
  linked but not reached.
- RUSTSEC-2026-0374, basic-toml unmaintained. Only age's localization proc
  macros (i18n-embed-fl and i18n-embed-impl, through i18n-config) use it, to
  read age's own `i18n.toml` while compiling; it is not part of either binary.
- RUSTSEC-2026-0543 and RUSTSEC-2026-0542, chrono and humantime unmaintained.
  Both are informational, with no known vulnerability. object_store 0.14.2,
  its newest release, still depends on both; noark itself uses jiff.

Delete an ignore as soon as a release removes its reason: an age on p256 0.14
or later, or with localization that no longer uses basic-toml, or an
object_store without chrono. cargo-deny then warns that the ignored advisory
was not encountered (`advisory-not-detected`), checked by adding an ignore for
an advisory outside this dependency graph.

Verified locally on Debian 13 aarch64 with Rust 1.98.1: `cargo deny
--workspace --all-features check` passes; the five gates of `AGENTS.md` pass
with both packages at 100% line coverage; and each package also builds and
passes its tests alone. Not verified: a build with Rust 1.89 itself (only a
newer toolchain is installed here), and the Docker integration tests, the
age interoperability test and the PostgreSQL drill, which did not run.

On 2026-12-04, cargo-deny reported one more advisory and a yanked crate, both
fixed by updating the lock file alone, with no manifest or source change:

- url 2.5.9, with form_urlencoded 1.2.3 (RUSTSEC-2026-0592, a stack overflow
  in `Url::origin()` on nested `blob:` URLs). Both programs use url directly,
  to check the configured endpoint, and through object_store and reqwest.
  Neither calls `Url::origin()` itself. Whether a dependency reaches it was
  not checked, so the advisory is fixed rather than ignored.
- pin-project-lite 0.2.19. 0.2.17 had been yanked from crates.io.

`cargo deny --workspace --all-features check` passes again, with no new
ignore, and the five gates of `AGENTS.md` pass. The same parts as above
remain unverified.

## 32. Post-quantum only: mandatory hybrid age encryption, PQ-first TLS

Backups are kept for years, so anything an attacker copies from the bucket
today must stay unreadable to a quantum computer later ("harvest now,
decrypt later"). Classical X25519 age recipients do not meet that, and an
optional `[encryption]` section left unencrypted backups protected only by
TLS. Both programs therefore move to post-quantum only, as a hard
requirement rather than a setting. This supersedes the X25519 and
"encryption optional" parts of §17.

- **Hybrid, not pure.** age 0.13.0 (2026-12-01) adds native `age::pq`
  recipients: X-Wing-style hybrid ML-KEM-768 + X25519 (`age1pq1…`,
  `AGE-SECRET-KEY-PQ-1…`, stanza `mlkem768x25519`), the same format as the
  reference age 1.3. The hybrid stays secure while either half does. No
  pure-ML-KEM option exists in age, and it would give up the classical
  fallback against a flaw in the newer scheme.
- **Compiled out, not configured out.** Both packages use age with
  `default-features = false` and without its new `legacy`/`legacy-decrypt`
  features, so `age::x25519`, SSH and tag recipients do not exist in either
  binary: noark cannot encrypt to them and noark-recovery cannot decrypt
  them or load their identities. The compiler enforces this, not a test.
- **Mandatory.** `[encryption]` is required; a config without it fails with
  `missing [encryption] section`. Recipients parse only as `age::pq`. The
  length bound for a recipient rises from 128 to 2,048 bytes (a hybrid
  recipient is 1,959 characters). Report v2 and the object metadata keep
  their shape: `encrypted` is always true and `noark-encryption` always
  `age`, so no reader needed a schema change; recipient identifiers are still
  SHA-256 hashes, so metadata stays far below S3's 2 KiB limit.
- **Checked before upload.** `Spool::verify_entry`, which every backup
  upload goes through after its hash check, now also requires a binary age
  header with at least one `mlkem768x25519` stanza and otherwise only
  age's random `-grease` stanzas (age 0.13 adds one at random). Anything else
  is quarantined as `not_post_quantum`: that covers plain or X25519 entries
  queued by an older noark, which would otherwise have been uploaded after
  the upgrade. noark reads its own local file; no remote object is read.
  Run reports in the spool are JSON by design and are not checked.
- **TLS prefers post-quantum, still falls back.** Both programs now depend
  on rustls directly only to enable its `prefer-post-quantum` feature, which
  moves X25519MLKEM768 to the front of the key-exchange groups for the
  reqwest clients (noark's own transport and object_store's client in
  noark-recovery). Classical groups remain, because not every S3-compatible
  provider supports the hybrid and refusing them would make noark unusable
  there. With the contents already post-quantum encrypted, a recorded
  classical TLS session reveals metadata (object names, sizes, reports), not
  backups; SigV4 never sends the secret key. Certificates stay classical:
  no public CA issues post-quantum ones yet. Each package has a test that
  captures its client's real ClientHello and checks that X25519MLKEM768
  (0x11EC) is listed first and X25519 is still offered.
- **What stays classical, and why it is fine.** ChaCha20-Poly1305 with a
  256-bit file key, SHA-256 and HMAC-SHA256 are symmetric or hash
  primitives that Grover's algorithm at most halves; 128-bit post-quantum
  security remains. Release signing is §33.

Existing archives are left alone (noark never reads or rewrites the bucket):
plain and X25519 archives written before this change can still be decrypted
with the reference `age` tools and the old identity, but not by
noark-recovery.

The dependency update also removes the `deny.toml` ignore for
RUSTSEC-2026-0387 that §31 kept: age 0.13 depends on p256 0.14 and
crypto-bigint 0.7.11, which is fixed, and cargo-deny reported the ignore as
`advisory-not-detected`.

Verified locally on Debian 13 aarch64 with Rust 1.98.1: `cargo fmt`, Clippy
with `-D warnings`, `cargo test --workspace` and the 100% line coverage gate
pass, and `scripts/check-independence.sh` passes. Not verified: the
reference-age interoperability test (`cargo test --test encryption --
--ignored`) with age 1.3 or later, the Docker integration suite, the
PostgreSQL drill, a build with Rust 1.89, and whether any real provider
negotiates X25519MLKEM768.

## 33. A post-quantum release signature: ML-DSA-65 next to minisign

*minisign was later removed; ML-DSA-65 is the only release signature (§34).
What follows about ML-DSA-65 itself still holds.*

minisign signs with Ed25519, and a large enough quantum computer could forge
Ed25519 signatures: it could derive the private key from the public key that
`install.sh` and the README publish. Every release is therefore also signed
with ML-DSA-65 (FIPS 204), made with OpenSSL 3.5 or newer and published as
`SHA256SUMS.mldsa65`. minisign stays as it was: same key, same file, same
trusted comment. The two signatures are independent and cover the same
`SHA256SUMS`.

- **Why ML-DSA-65 and OpenSSL.** ML-DSA is the standardised post-quantum
  signature, and OpenSSL 3.5 (a long-term support release; Debian 13 ships it)
  makes and checks it with `openssl pkeyutl`, so verifying needs no new tool
  where OpenSSL is current. ML-DSA-65 is the middle parameter set: 3309-byte
  signatures and a 1952-byte public key. ML-DSA-87 is larger (4627-byte
  signatures) and ML-DSA-44 smaller (2420), with no reason here to go either
  way. SLH-DSA (FIPS 205) rests on hash functions alone, a more conservative
  assumption, but its smallest signatures are 7856 bytes and slow to make.
  Keeping minisign alongside covers the other risk: ML-DSA and OpenSSL's
  implementation of it are young.
- **What is signed.** Pure ML-DSA over the file itself (`-rawin`), with no
  pre-hash and an empty context string. `SHA256SUMS` is small, the key signs
  nothing else, and a context string would add a `-pkeyopt` to every check by
  hand. OpenSSL's default hedged (randomised) signing is kept, so two
  signatures of the same file differ, and nothing depends on them matching.
  Unlike minisign's, the signature carries no comment naming the tag. The
  version is in the file names that `SHA256SUMS` lists, and `install.sh` looks
  up its tarball by that name, so a signed `SHA256SUMS` of another version has
  no entry for it.
- **File name.** `SHA256SUMS.mldsa65` names the algorithm and parameter set, as
  `.minisig` names its format. A verifier needs a key of the same parameter
  set, and a later move to another algorithm or parameter set gets a new name
  that can be published alongside during the change, instead of a name whose
  contents change meaning. The file is the raw signature as OpenSSL writes it,
  without armour, so `openssl pkeyutl -verify -sigfile` reads it as it is.

The key was generated on the maintainer's machine with `openssl genpkey
-algorithm ML-DSA-65`. It is unencrypted, for the reason in §28, and stored as the
`MLDSA_SECRET_KEY` secret (the whole PEM file) in the `release` environment,
next to `MINISIGN_SECRET_KEY`. The public key is embedded in `install.sh` as
`MLDSA_PUBKEY`, a 44-line PEM block. In the README it sits in a collapsed
block, as a command that saves it to `noark-release-mldsa65.pub`, because it is
too long to quote inline as minisign's key is. Before publishing, the release
workflow checks that the README shows the same key: the base64 lines of
`install.sh`'s block, joined, must appear in the README with its line breaks
removed.

GitHub's `ubuntu-latest` image may have an OpenSSL older than 3.5 (Ubuntu 24.04
has 3.0, without ML-DSA). The signing step therefore runs OpenSSL in
`debian:trixie-slim` through `docker run`, with Debian 13's OpenSSL 3.5. The
step first asks that OpenSSL whether it lists ML-DSA-65 and fails with an error
if it does not. Nothing skips the signature. The key goes to a 0700 directory
under `RUNNER_TEMP`, mounted read-only into the container and removed when the
step exits. `-passin pass:` makes a password-protected key fail instead of
waiting for a password, and the signature is handed back to the runner's user.
The pre-publish install of §28 now also runs in that image, with minisign,
OpenSSL and `NOARK_REQUIRE_SIGNATURE=all`, so both signatures are checked
against the keys in `install.sh` before anything is published. CI's
`install.sh` test job runs in the same image as a `container:` job, and the
test fails if its OpenSSL lacks ML-DSA-65. The alternatives were worse:

- Running the whole release job in a container would need the GitHub CLI there
  for the attestation check.
- A runner label whose image has OpenSSL 3.5 ties the release to whatever that
  image ships next.
- Building OpenSSL from source is slow, and one more thing to verify.

The image is named by tag, as the build job's smoke test names
`debian:bookworm-slim`; Debian keeps OpenSSL 3.5 for trixie's lifetime.

`install.sh` checks each signature it has a tool for: minisign's when
`minisign` is on the PATH, ML-DSA-65's when `openssl` can check it. It asks
`openssl list -signature-algorithms` whether ML-DSA-65 is there instead of
reading a version number, which says nothing about how OpenSSL was built or
configured. Once a capable `openssl` is found, a missing `SHA256SUMS.mldsa65`
or a signature that does not verify aborts the install, as with minisign. That
includes an `openssl` that lists ML-DSA-65 but then cannot verify: the install
fails rather than falling back. Which signatures are checked depends on the
local tools alone, never on the files a release offers, so a mirror cannot
lower the check by leaving a signature out. No release has been published yet,
so none lacks `SHA256SUMS.mldsa65`, and a missing one can be fatal from the
start. Without a capable `openssl`, the script warns with that `openssl`'s
version and the need for 3.5, and the last line says which signatures were
verified.

`NOARK_REQUIRE_SIGNATURE` names what must be verified: `0` nothing beyond the
checksum (the default, warning for each unverified signature), `1` at least
one signature, `pq` the ML-DSA-65 one, `all` both. When a tool that the setting
needs is missing, the script refuses before downloading anything, as it did for
minisign, and any other value is still rejected. `1` keeps working as before
for everyone with minisign. On a machine with only OpenSSL 3.5 it is now met by
the ML-DSA-65 signature alone, which is a relaxation, but not a weaker one
against a quantum attacker. `pq` is for those who want that guarantee
whatever else is installed. `all` makes an attacker forge both, and is what the
release workflow uses. The cost is noise: until OpenSSL 3.5 is common, most
installs, Ubuntu 24.04's among them, warn that the ML-DSA-65 signature was not
verified. That is deliberate, because the warning says exactly what was
checked.

What §28 says about trust still holds: both keys are secrets of this
repository's release workflow and `install.sh` comes from its `main` branch.
Neither signature protects against a compromised repository, there is no
rollback protection, and neither key can be revoked; rotating the ML-DSA-65 key
means a new pair, a new secret and the new public key in `install.sh` and the
README.

`tests/install/test-install.sh` (§29) now makes throwaway ML-DSA-65 keys with
the local `openssl` and signs the test release both ways. PATH gives each case
minisign, OpenSSL 3.5, both, neither, or a stand-in for an older OpenSSL: a
script that passes `openssl list` through with the ML-DSA lines removed,
reports 3.0.13 as its version and fails every other command, so a case fails if
`install.sh` tries to verify with it. The new cases are:

- installs that check only minisign (with the stand-in, or without `openssl`),
  only ML-DSA-65, or neither, each with its warnings and summary line;
- `NOARK_REQUIRE_SIGNATURE` at `1`, `pq` and `all` with each set of tools,
  refusals coming before any download;
- refusals for a missing `SHA256SUMS.mldsa65`, with and without minisign, an
  ML-DSA-65 signature by another key under a valid minisign signature, a
  signature one byte short, altered or re-signed sums seen by ML-DSA-65 alone,
  and the real ML-DSA-65 key rejecting the test signature.

The static checks now also require that `install.sh` sets `MLDSA_PUBKEY` once,
to an ML-DSA-65 public key that OpenSSL writes back unchanged, and that the
README shows it, by the same joined-lines comparison as the workflow. The test
copy of `install.sh` must equal the real one once both key settings are taken
out, and must carry exactly the throwaway keys.

Verified locally on Debian 13 aarch64 with OpenSSL 3.5.9, curl 8.14.1, dash
0.5.12 and bash 5.2.37. minisign 0.12, shellcheck 0.10 and PyYAML were Debian's
packages, unpacked into a scratch directory rather than installed.

- The install test passes, 261 checks (115 before), run by `sh`, `dash` and
  `bash`, in 9 to 12 seconds, including all 13,412 truncated prefixes of
  `install.sh`.
- Each of 17 deliberately broken copies of `install.sh` or the README fails
  the test. Among them: ML-DSA never detected; detected by version string;
  its result ignored; a missing signature tolerated; the check skipped when
  minisign is present; each strict mode allowed without its tool or checked
  only after downloading; a wrong summary line; a missing warning; mismatched,
  repeated or truncated keys; and a command at the top level.
- shellcheck is clean on `install.sh`, the test, the new and changed workflow
  steps and the scripts they run in the container.
- The release job's `Combined checksums`, both signing steps and the
  pre-publish install were taken from `release.yml` with a YAML parser and run
  with throwaway keys. A stand-in for `docker run` ran each container script in
  a chroot of the host's Debian 13 `/usr`, inside a user namespace, with
  `apt-get` stubbed. The run installed both programs under
  `NOARK_REQUIRE_SIGNATURE=all`, and failed with a clear message for:
  - a missing secret;
  - a secret that does not match the key in `install.sh`;
  - a README showing another key;
  - a password-protected key, which failed rather than hung;
  - an OpenSSL without ML-DSA-65 in the container.
- The release key's public half is a well-formed ML-DSA-65 key, identical in
  `install.sh`, the README and the maintainer's `.pub` file.

Not verified:

- No workflow has run. `debian:trixie-slim` was never pulled (there is no
  Docker on the development machine). The `container:` job, actions/checkout
  without git inside it, `chown` back to the runner's user, the
  `MLDSA_SECRET_KEY` secret and a published `SHA256SUMS.mldsa65` are untested.
- The release key has signed nothing, so no signature by it has been checked.
- Detection was tried only against the stand-in, not against a real OpenSSL
  older than 3.5, nor against OpenSSL newer than 3.5.9.
- Nothing has run on x86_64.

## 34. ML-DSA-65 is the only release signature: minisign removed

§33 kept minisign next to ML-DSA-65, so that a forged release would need both
signatures forged. The maintainer chose instead to remove minisign, so that
every signature on a release is post-quantum, as §32 requires of the backups.
No release had been published, so nothing depended on `SHA256SUMS.minisig` or
on the minisign key, and both go without a transition. A release now carries
`SHA256SUMS`, `SHA256SUMS.mldsa65` and the build provenance attestations of
§28.

What this gives up, knowingly:

- **Defence in depth against ML-DSA.** A forgery of ML-DSA-65, through a flaw
  in the scheme or in OpenSSL's young implementation of it, is now enough to
  pass `install.sh`. With both signatures, `NOARK_REQUIRE_SIGNATURE=all` also
  demanded an Ed25519 forgery. The backups' encryption keeps its classical half
  (§32), because there it costs nothing; for releases, the choice was a single
  post-quantum signature over a hybrid.
- **A signature on machines without OpenSSL 3.5.** Ubuntu 24.04 has OpenSSL
  3.0, which cannot check ML-DSA-65. There `install.sh` now checks only the
  checksum, which comes from the same download, where minisign could check a
  signature before. The download can still be checked by hand on a machine
  with OpenSSL 3.5, or with `gh attestation verify`.

What it gains: every signature `install.sh` checks is post-quantum, there is one
signing secret fewer to keep or leak, and `install.sh` has one signature to
check instead of four combinations of two.

`NOARK_REQUIRE_SIGNATURE` is back to two values. `1` refuses to install unless
the ML-DSA-65 signature was verified, and refuses before downloading anything
when `openssl` cannot check it. `0`, the default, installs with a warning when
`openssl` cannot check the signature. `pq` and `all` chose between two
signatures; they are now rejected like any other value. The default stays `0`:
with `1` as the default, `install.sh` would fail on every machine with OpenSSL
older than 3.5, today most of them. When `openssl` can check the signature,
a missing or invalid one still aborts the install, whatever the setting. That
depends on the local `openssl` alone, never on the files a release offers.

The release workflow no longer installs minisign, signs with it or reads
`MINISIGN_SECRET_KEY`; that secret should be deleted from the `release`
environment if it was ever added. Its pre-publish install runs with
`NOARK_REQUIRE_SIGNATURE=1` and checks that the README shows the ML-DSA-65 key.
CI's `install.sh` test job no longer installs minisign. The attestation stays,
although its Sigstore signature is classical: it uses no long-lived key, and it
records which workflow and ref built each tarball, which `SHA256SUMS.mldsa65`
does not. The README says that it is not post-quantum.

`tests/install/test-install.sh` signs its test release with a throwaway
ML-DSA-65 key only. PATH gives each case OpenSSL 3.5, the stand-in for an older
OpenSSL from §33, or no `openssl`. It also checks that `install.sh` sets
exactly one release key and that neither it nor the README mentions minisign,
so that a half-done revert fails. New or changed cases:

- a tampered tarball is still refused with the older OpenSSL, by its checksum;
- `NOARK_REQUIRE_SIGNATURE=1` with the older OpenSSL and without `openssl`,
  refused before any download;
- `NOARK_REQUIRE_SIGNATURE` set to `pq`, `all` or `yes`, each refused before
  any download.

Verified locally on Debian 13 aarch64 with OpenSSL 3.5.9, dash 0.5.12 and bash
5.2.37:

- The install test passes, 172 checks, run by `sh`, `dash` and `bash`,
  including all 11,380 truncated prefixes of `install.sh`.
- Each of these broken copies of `install.sh` or the README fails the test:
  - ML-DSA-65 never detected;
  - the verification result ignored;
  - a missing signature skipping the check;
  - the signature checked only when the release offers it;
  - `NOARK_REQUIRE_SIGNATURE=1` ignored, or checked after downloading;
  - `pq` and `all` still accepted;
  - the warning not written to stderr;
  - a minisign key or mention added back;
  - the README showing another ML-DSA-65 key.

  One more copy, which turned the missing signature's error into a warning,
  passed. That copy still refused to install, because `openssl` then fails to
  verify a missing file, so it is no weaker.
- shellcheck 0.10 is clean on `install.sh`, the test and every `run` step of
  both workflows.

Not verified: no workflow has run, so the release job without minisign, its
pre-publish install with `NOARK_REQUIRE_SIGNATURE=1` and the CI job are
untested, as in §33. The release key has still signed nothing.
