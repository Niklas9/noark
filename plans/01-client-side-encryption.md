# Plan 01: Client-side encryption

Status: implementation progress and remaining work are recorded below.
Read the [shared contracts and execution order](README.md) before starting.

## Update — 2026-12-04

Superseded in part: encryption is now mandatory and post-quantum only (age
0.13 hybrid ML-KEM-768 + X25519 recipients, classical code compiled out).
See `docs/decisions.md` §32 and `docs/encryption.md`. The 2026-10-15 notes
below describe the original optional X25519 implementation.

## Implementation update — 2026-10-15

Native age X25519 encryption is implemented using Rust `age` 0.12.1 with no
optional features. See `docs/encryption.md` for configuration, scope, rotation
and verification. Reports use schema v2 with the common descriptor nested at
`sources[].artifact`; new local last records and spool sidecars save that same
descriptor. The old spool layout remains compatible; ciphertext is reused
unchanged during replay, including after recipient changes.

The required ID/size/report subset of 03/H1 was implemented alongside this
work; full state migration and final invocation results remain separate. V1's
full PostgreSQL drills have been implemented, but Docker execution and native
BSD builds are pending. Independent reference age CLI + SQLite recovery and
negative corruption/key tests ran successfully on Linux aarch64. The original
milestones below remain useful as an acceptance checklist, not evidence of
unexecuted platform or provider tests.

## Outcome and boundary

An operator can configure one or more public recipients so every newly
produced backup artifact is encrypted before it reaches disk as a compressed
upload artifact, enters the spool, or reaches S3. Recovery works with standard
age tooling on a different machine. The writer never needs a private key,
decryption operation, or remote read permission.

This covers archive contents, not confidentiality of the live database,
source-specific raw temporary copies, object names, reports or manifests.
SQLite and DuckDB currently create raw temporary database files. Keep those
files private and document them; do not describe the whole backup operation
as having no plaintext on disk. Encrypting metadata or source-specific raw
temporary files is a separate scope.

Use native age X25519 recipients for the initial release. Exclude passphrase
mode, SSH recipients, hardware plugins, key generation on the application
host, retroactive re-encryption and archive signing. Encryption does not
authenticate the producer: anyone with a public recipient can create a new
encrypted archive.

## Current implementation to understand

| File | Relevant behavior |
| --- | --- |
| [pipeline.rs](../src/pipeline.rs) | `produce` streams raw data into zstd, then a hashing writer and temporary file. `Artifact` currently conflates compressed and stored size. |
| [sources/mod.rs](../src/sources/mod.rs) | Sources supply the raw reader, completion future and compressed extension. Preserve source APIs unless a staging change needs a small interface adjustment. |
| [commands/run.rs](../src/commands/run.rs) | One artifact is uploaded to every due tier, then moved into the spool if needed. Metadata and report fields are populated here. |
| [spool.rs](../src/spool.rs) | Replay uses saved bytes and keys. Do not re-encrypt or apply current recipient configuration during replay. |
| [config.rs](../src/config.rs) | Strict TOML parsing and aggregated validation; encryption is not yet represented. |
| [report.rs](../src/report.rs) | `encrypted` exists but is always false; schema version 1 uses `bytes_compressed` as object size. |

Prerequisite: 03/H1 provides the common artifact descriptor, report v2 and
distinct compressed/stored sizes. Plan 04 owns durable staging and the spool
format. If that plan has not landed, keep encryption compatible with the
existing spool and defer its structural migration to the owning plan.

## Configuration and validation

Proposed configuration:

```toml
[encryption]
recipients = ["<native age public recipient>"]
```

The placeholder is explanatory, not a valid recipient. An absent section
preserves unencrypted operation. A present section must contain 1–8 valid,
distinct native recipients. Reject an empty list, unsupported recipient
types and private-key material. Reject duplicates after parsing and
canonicalizing public recipients. Bound the input length before parsing.

Parse and validate recipients before opening any source or contacting S3.
Neither `check` nor `run --dry-run` needs a private key. They display the
encryption method and recipient identifiers, and dry-run keys end in `.age`.
An invalid encryption configuration is exit 1 and starts no dump.

Use SHA-256 of each canonical public recipient string as its stable identifier,
encoded as lowercase hex. The identifier is an inventory aid, not a proof of
key ownership. Store all identifiers in reports; bound the metadata encoding
so it fits alongside existing object metadata. Test the maximum supported
recipient count rather than assuming arbitrary metadata size is accepted.

Do not echo the offending recipient value in validation errors. A user might
paste a private identity accidentally. Review TOML error formatting as well
as recipient-parser errors so the rejected input cannot leak through a source
excerpt. Tests should assert absence of a generated test secret without
printing it in assertion failures.

## Encryption implementation

Use the Rust `age` library within the binary rather than invoking a new
runtime program. Before selecting a version, check compatibility with the
repository's declared Rust minimum, the dependency policy in `deny.toml`,
and both release targets. Pin the resolved dependency in `Cargo.lock`.

The library provides a recipient-based encryptor and a writer wrapper; its
stream must be explicitly finalized for the resulting file to decrypt.
[Official Rust API documentation](https://docs.rs/age/latest/age/struct.Encryptor.html).

The intended stream is:

```text
raw source -> zstd -> compressed-byte counter -> age writer
           -> stored-byte counter + SHA-256 -> artifact file
```

For unencrypted operation, omit the age stage but retain the same descriptor
and size accounting. Use a small internal writer abstraction that can be
finalized in either mode. Keep cryptographic details in a dedicated module,
for example `src/encryption.rs`, with sibling tests.

Completion order must be explicit:

1. Drain the source and confirm its completion future succeeded. EOF alone
   does not establish that `pg_dump` succeeded.
2. Finish zstd so its final bytes and checksum reach the next stage.
3. Finish the encryption stream so its authenticated final chunk is written.
4. Finish the stored-byte hash, flush the file and perform the durability
   steps required by plan 04's staging protocol.
5. Return an artifact descriptor only after all stages have succeeded.

An error at any stage produces no uploadable artifact. Propagate it as a
source-production failure, clean up the incomplete artifact, and retain
enough bounded diagnostic context to identify the failed stage. Cancellation
must not publish an incomplete file as a ready spool entry. Plan 04's recovery
scanner handles remnants from process termination where destructors did not
run.

Generate fresh encryption randomness for each new artifact, but produce
only one encrypted artifact for a source attempt. Daily, weekly and monthly
uploads and subsequent replay use precisely those bytes. Upload retries must
not change the hash, extension, recipients or object key.

Keep memory bounded by existing stream buffers and library overhead. Do not
read the entire dump or encrypted archive into memory to encrypt it.

## Archive format and metadata

Append `.age` to the existing compressed extension, for example
`pgdump.zst.age`. Leave unencrypted suffixes unchanged. Source adapters still
describe their underlying compressed format; the pipeline/run layer composes
the final suffix. Persist the suffix in the descriptor so later configuration
changes cannot rename a queued object.

For report v2:

- `bytes_uncompressed` counts the raw source bytes.
- `bytes_compressed` counts bytes entering the age writer.
- `bytes_stored` counts the ciphertext file, including its header and trailer.
- `sha256` hashes that stored file.
- `encrypted = true`; `encryption` contains `method = "age"` and recipient
  identifiers. For plaintext archives it is false/null.

Preserve `noark-sha256` as the stored-object hash. Add compact encryption
method/recipient metadata and explicit stored/compressed size metadata where
useful. Compression metadata still describes zstd. Do not expose private keys
or entire configuration values in object metadata.

Plan 02's readers normalize legacy unencrypted reports and validate suffix,
descriptor and archive header consistently. They must not assume that every
object ending in `.zst` is plaintext or trust a suffix alone to select a tool.

## Key lifecycle and migration

Generate identities on a recovery machine. Keep a recovery copy separately
from the application host, and prove it works by decrypting a newly produced
test artifact. Document the exact recipient set associated with an artifact.

For rotation, first add the new recipient, verify a new backup with its
identity, then remove the old recipient from future configuration. Keep old
identities until all archives that require them have expired or have been
intentionally retired. Removing a recipient does not revoke access to an
older archive already encrypted to it.

Enabling encryption does not convert existing remote objects or pending
plaintext entries. Replay those entries using their saved format and show
their encryption state in local status. Document the transition clearly.
If a deployment requires no further plaintext uploads, the operator must
resolve existing plaintext queue entries explicitly; do not silently destroy
or relabel them.

Existing unencrypted configurations remain valid. The report v2 transition
and state migration belong to 03/H1, not an ad hoc encryption-only schema.
Rolling back the writer does not decrypt encrypted backups or make old
readers compatible. Keep restore tooling for both formats available.

## Development milestones

1. **E1 — dependency and contract proof.** Confirm library/MSRV/release-target
   compatibility. Add recipient parsing and writer-finalization tests using
   small generated test identities. Record the selected library and format
   decision when implemented.
2. **E2 — configuration and pipeline.** Add strict configuration, encrypted
   writer, three size counters and composed extensions. Preserve plaintext
   behavior. Inject stage failures to establish cleanup behavior.
3. **E3 — run/spool integration.** Populate metadata/report fields, verify
   identical bytes across tiers, and replay encrypted entries after recipient
   configuration changes without re-encryption.
4. **E4 — recovery interoperability and documentation.** Extend the full
   PostgreSQL restore drill from 02/V1 to download, hash, decrypt, decompress
   and restore. Document recipient setup, rotation, loss and migration.

## Test and acceptance matrix

| Scenario | Required result |
| --- | --- |
| Encryption section absent | Existing plaintext backup/restore path remains usable. |
| Empty, duplicate, malformed or private recipient input | Clear bounded error before dump/upload; secret value absent from output. |
| One and multiple recipients | Each intended identity decrypts the same artifact; unrelated identities fail. |
| Modified header/body, missing final chunk, truncated file | Decryption fails; no restored output is promoted as verified. |
| Compression or encryption finalization/write failure | No object upload, no ready spool entry, temporary resources released. |
| Nonzero source-tool exit after emitting bytes | Archive is rejected despite readable stdout. |
| Multi-tier run followed by spool replay | Stored bytes and SHA-256 are identical for all destinations. |
| Recipient configuration changed after spooling | Pending bytes retain their original recipients and suffix. |
| Large streamed fixture | Memory does not scale with archive length; cancellation remains bounded. |
| Real age CLI and library output | CLI decrypts writer output; full PostgreSQL restore checks actual rows. |

Run all four shared gates. Run the real interoperability and Docker tests
when prerequisites are present, and report them as unavailable otherwise.
Do not substitute same-library round trips for all interoperability evidence.
Do not log generated identities, decrypted database contents or passwords.

Acceptance requires both an encrypted successful restore and a negative
corruption test, correct size/hash semantics, zero remote reads by the writer,
and unchanged behavior when encryption is absent.

## Session handoff

> Implement the requested milestone of plan 01 after reading plans/README.md
> and AGENTS.md. Inspect the current report/state/spool baseline and prerequisite
> 03/H1 first. Preserve the write-only storage API and unrelated working-tree
> changes. Use one streamed artifact per source and standard age compatibility;
> do not add private-key handling or restore commands to the writer. Add the
> specified failure-path and interoperability tests, update the actual config,
> format and recovery documentation, and record verified/unverified checks.
> Stop at the requested milestone. Do not commit or push unless requested.
