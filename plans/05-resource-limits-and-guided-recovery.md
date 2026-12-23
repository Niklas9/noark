# Plan 05: Resource limits and guided recovery

Status: Track A is implemented: R2 compression workers and multipart concurrency, R3 aggregate transport pacing with replay budgets, and R4 sampled progress with service-manager examples (see `docs/decisions.md` §25–27). Track B (G1–G3) is implemented in `noark-recovery` (since 2026-11-06 the workspace member `recovery/` of this repository) as `recover plan` and `recover prepare`, reusing its retrieval, verification and decoding code; the rehearsal with real PostgreSQL tools is an opted-in test that has not been executed here. The sections below retain the original requirements.
Prepared 2026-10-12. Read the [shared contracts](README.md) first.

This priority contains two separately deliverable tracks. Track A controls
writer resource use. Track B guides an operator through recovery in the
separate companion from plan 02. They should not become one large change or
put read credentials into the writer.

## Track A: predictable writer resource use

### Current behavior and desired result

[storage/s3.rs](../src/storage/s3.rs) uses at most four multipart requests in
flight, with part size growing to stay within 1,000 parts. Small artifacts
are uploaded through a single PUT. The storage library retries requests
internally. There is no bandwidth limiter. [pipeline.rs](../src/pipeline.rs)
uses synchronous zstd compression without a worker setting. The existing
`upload_timeout` covers production and uploads for one source; it does not
currently establish an equivalent budget for every spool replay entry.

The operator should be able to bound aggregate upload payload throughput,
select multipart concurrency and zstd worker count, and see phase/byte
progress. Limits must apply to replay as well as fresh backups. Keep defaults
equivalent to current behavior unless an operator opts into a limit.

Do not claim that zstd worker count limits total process CPU, that a payload
rate excludes all network bursts, or that connection count is a bandwidth
limit. External source tools and TLS/checksum work have separate resource
costs. Strong host resource isolation belongs in service-manager settings.

### Proposed configuration

```toml
[noark]
zstd_threads = 0

[storage]
upload_concurrency = 4
upload_bandwidth = "10MiB/s"

[spool]
replay_timeout = "30m"
```

Omit bandwidth to leave it unlimited; reject a configured zero rate. Accept
concurrency from 1 through a documented modest ceiling, initially 16. Zero
zstd workers means synchronous compression; positive values are explicit
worker counts, not "all available CPUs". Reject values above a documented
ceiling, initially 32. Defaults remain four upload requests, zero zstd workers
and no bandwidth limit. Replay timeout defaults to the configured source
budget if its own setting is omitted.

Use plan 04's byte-size parser for the numerator and a fixed seconds unit for
rates. Check overflow and invalid units. Do not add arbitrary queue, backend
or source concurrency in this work.

### Multipart memory and cancellation

Retain the current provider-compatible maximum-part calculation. Reject
unsupported object sizes before initiating a multipart upload. Make the
in-flight count configurable and document approximate memory as part size
times the bounded number of buffered/in-flight parts, plus library overhead.
At large object sizes, even concurrency 1 can require a large part buffer.

Inspect producer/poll ordering: do not preallocate/read an extra full part
before waiting for a slot if that would exceed the advertised buffer bound.
Do not collect the whole artifact into memory for large uploads. Include the
single-PUT threshold in the memory explanation.

Cancellation must flow through token waits, part reads, HTTP requests and
replay. A timed-out multipart attempt should make a bounded best-effort abort
and retain the queued complete artifact. Merely dropping the current future
does not prove the abort request ran. Bucket incomplete-multipart lifecycle
cleanup remains the backstop, as in the existing design.

### Bandwidth implementation and the transport spike

Use one shared token bucket per invocation/storage client, across all tiers,
concurrent parts, report PUTs and replay. Account for every attempted request
body, including retransmitted bytes during internal retries. It limits HTTP
payload bytes, not headers, TLS overhead or other processes' traffic.

Pace bounded body chunks as the HTTP transport consumes them. Choose a small
documented burst allowance, initially 64 KiB, with chunking small enough to
make very low configured rates work. Use a monotonic clock, checked integer
arithmetic and cancellation-aware asynchronous waits. Do not hold the bucket
mutex while sleeping. Ensure concurrent senders and tiny report bodies cannot
be starved indefinitely.

A sleep before `Storage::put_file`, or a delay while reading the local file,
is insufficient: the library can transmit buffered parts at line rate and
retry without revisiting that sleep. Test aggregate throughput at the actual
request-body boundary.

The inspected `object_store` 0.14.1 source exposes
`AmazonS3Builder::with_http_connector`, `HttpService` and `HttpRequestBody`.
The request body is a fixed public type, not a generic caller-supplied async
stream. Therefore start with a bounded transport proof, not a promise that a
small wrapper around `put_part` will enforce the limit.

The preferred route is a custom HTTP service that converts the already signed
request body into a paced stream for the underlying HTTP client. Preserve
bytes, content length, signing headers and checksum headers. Reuse existing
TLS/proxy/timeout behavior wherever exposed; do not disable verification or
replace the upload protocol. Ensure each library retry passes through the
service and the shared bucket again.

The spike must demonstrate single PUT, multipart, retry, checksum validation,
TLS options and request cancellation. If preserving the current transport
requires a larger dependency change, record the verified blocker and design
that change explicitly. Ship concurrency/workers independently; do not label
an approximate pre-request delay as the completed bandwidth feature.

### Timeouts and compression

Rate-limit waits count toward the source or replay deadline. After artifact
production, compare its stored size and remaining tier transfers with the
remaining deadline and rate as a lower-bound diagnostic. If even that minimum
cannot fit, preserve it pending and report insufficient upload budget. Do not
discard a complete artifact or blame source dumping for transport exhaustion.

Also consider the library's current five-minute request timeout: a part paced
at a low rate may legitimately take longer. Derive an adequate request timeout
from part size, concurrency and rate, bounded by the overall operation
deadline, or reject an impossible configured combination before sending. Test
this interaction explicitly. Internal retries are still subject to the same
aggregate deadline.

The installed zstd 0.14.0 source gates `Encoder::multithread` behind `zstdmt`.
Enable that build feature when implementing the worker setting, validate the
setting before source work, and test both release targets. Explicitly finish
the encoder so worker errors and final output are observed before encryption
finalization/hash completion. Preserve the compression-then-encryption order
from plan 01 and source cancellation behavior.

### Progress contract

Use a low-frequency observer of shared counters, not a log event per chunk.
Emit progress on stderr in the selected log format, and optionally update
the owner's active-run snapshot atomically no more than once per second.
`--result-json` remains exactly one final JSON document on stdout.

Expose run/source/artifact IDs, phase (`dumping`, `uploading`, `replaying`),
elapsed time, raw/compressed/stored bytes produced, attempted payload bytes,
confirmed uploaded bytes/destinations and current queue counts. Retried bytes
increase attempted traffic but must not count twice as completed backup bytes.

Total dump size is usually unknown, so show counters and elapsed time during
dumping. Once an artifact exists, an upload percentage may use its known
stored size and required destinations. Clearly separate attempted traffic
from committed progress; completion waits for remote acknowledgement. Any
ETA is an estimate and should disappear when its inputs are insufficient.

### Track A milestones and tests

1. **R1 — transport proof and controls contract.** Verify library extension
   points, define the rate semantics, and add bounded config parsing.
2. **R2 — concurrency/workers.** Implement settings with buffer bounds and
   existing deadline behavior preserved. This can ship before bandwidth.
3. **R3 — aggregate pacing and replay budget.** Implement the transport limiter,
   retries, timeout adaptation and cancellation/abort behavior.
4. **R4 — progress and service examples.** Add counters/events and document
   systemd CPU/memory/I/O controls separately from application settings.

With a fake monotonic clock, assert that payload bytes over an interval are
bounded by configured rate times elapsed duration plus the burst allowance.
Cover concurrent parts, small PUTs, retries, reports, replay and cancellation.
Use a real local mock transport test to show that body consumption is paced;
a unit test of token arithmetic alone is not sufficient.

Check single versus multiple workers by decoding output and comparing raw
content, not requiring identical compressed bytes. Exercise tiny bandwidth,
large part sizes, configured memory bounds and mismatched deadline budgets.
Benchmark a representative large fixture only when available; report measured
CPU/memory/time separately and avoid promising a speedup without evidence.
Run all four noark gates and affected write-only integration tests.

## Track B: guided recovery in the companion

### Boundary and operator experience

Build on plan 02's catalogue, normalized artifact model, download verifier
and tool runner. Do not implement a second S3 client path or alternate archive
parser. Support PostgreSQL guided recovery first; generic verified archive
download may work for existing formats, but do not claim automatic restore
support for every source.

Proposed companion commands:

```text
noark-recovery recover plan --host HOST --source SOURCE \
  --at-or-before RFC3339 --output PLAN.json
noark-recovery recover prepare --plan PLAN.json --target NEW_DIRECTORY
```

The plan command selects and explains an artifact without downloading it or
changing any database. Prepare retrieves the selected artifact, verifies it,
decrypts/decompresses it and creates a recovery bundle. Executing a production
database restore is an operator action outside this initial helper. Automated
execution remains limited to plan 02's explicitly isolated drill environment.

### Selection rules and plan document

Require explicit host/source. Interpret `at-or-before` against capture time,
not upload time. Allow an optional tier preference and minimum verification
level, with a deterministic tie-breaker for copies of the same artifact.
Without a historical time bound, select the newest available capture.

If a newer candidate is unavailable or does not satisfy the requested
verification level, show that fact and the older chosen capture/time gap.
Never silently present an older recovery point as the latest backup. Capture
time approximates snapshot time; this is not transaction-level point-in-time
recovery. Cross-source atomic snapshots are not provided by sequential dumps.

The versioned plan records endpoint alias (not credentials), bucket/key,
version ID or conditional identity, artifact ID, capture time, expected hash
and sizes, encryption method, source/tool versions, evidence level/timestamps,
selection criteria, and expected local disk requirements. No private identity,
DSN password, arbitrary shell command or remote-provided SQL belongs in it.

Treat a loaded plan as untrusted data: revalidate schema, inventory scope,
allowed prefixes and operator-selected source. Do not let it override the
trusted endpoint or expand credential access. A plan's historical verification
does not replace verification of the bytes retrieved during preparation.

### Preparing the bundle

1. Validate required tool versions and private-key availability without printing
   secrets. Check local space for the stored archive and decoded output; use
   trusted limits because report sizes can be wrong.
2. Create a private staging directory beside a target path that must not
   already exist. Resolve filesystem operations safely; remote keys never
   become arbitrary output paths.
3. Fetch the exact selected object version or use its conditional identity,
   streaming to a bounded partial file. Stop if the object has changed; do not
   fall back to a different candidate during the same preparation.
4. Verify stored length/hash, then decrypt if required and fully decompress.
   Enforce decoded-byte and time limits. A failed final authentication/checksum
   must prevent publication of decoded output.
5. For PostgreSQL, inspect the archive table of contents for guidance, clearly
   labelling inspection as less evidence than an actual restore.
6. Produce the verified archive/decoded dump, provenance JSON and human restore
   instructions. Atomically publish the bundle only after all required stages
   succeed. Preserve no partial directory under the requested final name.

Reuse the independent-reader safeguards from plan 02. Expired/deleted objects,
403s and cold-storage restore requirements produce actionable errors, not
permission to initiate cloud archival restore or modify storage policy.
Explicit historical version selection is supported only with the necessary
read permissions and tested provider behavior.

Instructions should default to creating a new empty PostgreSQL database,
then running `pg_restore --exit-on-error --no-owner --no-privileges`. Describe
which role/ACL properties this omits, required extensions and tool-version
compatibility. Include a verification checklist based on trusted assertions
and measured recovery evidence. Do not generate `--clean` or commands that
overwrite a live database as the default path.

Represent commands internally as argument arrays. Any displayed shell form
must be properly quoted, and operator placeholders must be visibly unresolved.
Never execute strings assembled from object names or report error text. The
helper does not hold production database credentials.

Keep decrypted bundles private. On failure clean only files created by the
attempt; allow retaining a verified encrypted download for diagnosis when
explicitly requested. Do not keep raw database contents in debug logs.

### Track B milestones, tests and completion

1. **G1 — selection and planning.** Use the existing catalogue to select a
   deterministic recovery point and emit validated plan JSON/human explanation.
2. **G2 — preparation.** Reuse conditional download, integrity/decryption tools,
   disk bounds and atomic bundle publication.
3. **G3 — recovery instructions and rehearsal.** Generate safe guidance and
   prove that following it restores the fixture into an empty database on a
   machine with no application-host state.

Cover multiple tiers of one artifact, historical selection, newer unverified
versus older verified data, old replay arriving today, version changes between
plan and prepare, missing/cold/inaccessible objects, unknown schema, wrong
key, corrupt/truncated ciphertext, decompression limits, inadequate scratch
space, existing targets, path/shell metacharacters, cancellation and cleanup
failure. Verify prepare never opens a database connection or executes restore
SQL; only the isolated rehearsal does so.

Track B is complete when an operator can select a clearly identified recovery
point, prepare a verified bundle and follow its instructions successfully,
without giving the application host read credentials. Reuse the companion's
lint/unit/integration gates; do not claim that noark's coverage run validates
companion code. Document which provider and PostgreSQL versions were tested.

## Session handoff

> Implement only the requested track/milestone of plan 05 after reading
> plans/README.md and the relevant predecessor plans. Track A belongs in noark
> and must preserve its upload-only remote API; prove rate limiting at the
> transport body and include retries. Track B belongs in the noark-recovery
> package (`recovery/`) and must reuse plan 02's retrieval/verification code. Keep recovery
> selection explicit, publish only fully verified bundles, and leave production
> database restoration to the operator. Record limitations and measured evidence.
> Do not commit or push unless requested.
