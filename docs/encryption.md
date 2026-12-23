# Client-side encryption

noark encrypts every backup artifact, and only to **post-quantum** recipients:
the age v1 file format with age's hybrid ML-KEM-768 + X25519 recipient type
(`age1pq1…` public recipients, `mlkem768x25519` stanzas). There is no
unencrypted mode and no classical-only mode. The Rust `age` library is
compiled into noark with its classical (`legacy`) features disabled, so the
binary contains no code that can encrypt to an X25519-only, SSH, passphrase or
plugin recipient. The backup host does not need the `age` executable or a
private key.

The hybrid holds as long as either half does: ML-KEM-768 (FIPS 203) protects
archives against a future quantum computer, X25519 against a flaw in the newer
scheme. Archives copied from the bucket today cannot be decrypted later with a
quantum computer alone. The payload cipher (ChaCha20-Poly1305 with a 256-bit
file key) and the SHA-256 hashes are not weakened in a way that matters by
quantum computers.

The pipeline is `source → zstd → age → SHA-256 → artifact file`. It streams
with bounded buffers, including for large backups. Compression and encryption
must both finish successfully, and the source must report success, before an
artifact can be uploaded. All tiers and retries use the same ciphertext.

## Set up a recovery key

On the recovery machine, install the reference [age tools](https://github.com/FiloSottile/age#installation),
**version 1.3.0 or later** (earlier versions cannot create or read
post-quantum keys), then generate a post-quantum identity in a private
directory:

```sh
umask 077
age-keygen -pq -o recovery.agekey
age-keygen -y recovery.agekey
```

The identity starts with `AGE-SECRET-KEY-PQ-1`; the public recipient printed
by `age-keygen -y` starts with `age1pq1` and is about 2,000 characters long.
Copy only that public recipient into the backup host's TOML:

```toml
[encryption]
recipients = ["<public age1pq1… recipient printed by age-keygen -y>"]
```

Replace the placeholder with a real recipient. The section is **required**:
without it noark refuses to start (`missing [encryption] section`). It takes
1–8 distinct post-quantum public recipients. Classical `age1…` X25519
recipients, SSH keys, passwords, plugins, private identities and empty
recipient lists are rejected before any dump or upload. TOML parse errors omit
input values and excerpts to avoid disclosing an accidentally pasted private
identity.

`noark check` and `noark run --dry-run` show the method and SHA-256 identifiers
of the canonical public recipients. These identifiers help track key rotation;
they are not proof of key ownership. Dry-run filenames end in `.age` and use
a labelled preview run ID.

Keep a separate recovery copy of the private identity. Without a surviving
identity for one of an archive's recipients, that archive cannot be decrypted.
Prove the recovery copy works by decrypting and restoring a test backup.

## Nothing else is uploaded

Before uploading a backup, noark checks its own stored file: it must start
with a binary age header that names at least one `mlkem768x25519` stanza and
otherwise only age's random `-grease` stanzas. A queued backup that fails the
check (for example plain zstd or classical X25519 left in the spool by an
older noark) is quarantined with the reason `not_post_quantum` and never
uploaded; `noark spool` shows it. Run reports and the manifest are plain JSON
by design (see [Scope](#scope-and-portability)).

## Recover an encrypted backup

Use independent read credentials on the recovery machine. Select the exact
object key from a report or catalogue, download it, and compare the hash of
the downloaded **ciphertext** with `artifact.sha256` in report v2 or
`x-amz-meta-noark-sha256`. Linux commonly provides `sha256sum`; FreeBSD and
OpenBSD provide `sha256`. The expected object size is `artifact.bytes_stored`.

For PostgreSQL, in a new private directory:

```sh
umask 077
age --decrypt --identity /private/recovery.agekey \
  --output backup.pgdump.zst backup.pgdump.zst.age &&
zstd --decompress backup.pgdump.zst
```

Proceed with [the restore instructions](restore.md) only after both commands
succeed. A wrong key, altered ciphertext or missing final chunk must fail;
do not use partial output left by a failed operation. `age-inspect` (age 1.3
or later) reports whether a file is post-quantum. noark-recovery accepts only
post-quantum archives and identities; see its own documentation.

## Multiple recipients and rotation

Each listed recipient can independently decrypt the same archive. For rotation:

1. Add the new public recipient alongside the old one.
2. Run a fresh backup and verify recovery with the new private identity.
3. Remove the old public recipient from future configuration.
4. Retain old private identities until every archive requiring them has expired
   or has been intentionally retired.

Removing a recipient does not revoke its access to older archives. Recipient
changes affect only new artifacts. Existing remote objects and pending spool
entries keep their original bytes, keys and recipients.

Archives written by noark before post-quantum encryption became mandatory
(plain zstd, or age to X25519 recipients) stay as they are in the bucket.
Neither noark nor noark-recovery reads them any more; decrypt them, if needed,
with the reference `age` tools and the old identity.

## Scope and portability

Encryption protects archived contents. Object names, reports, manifests and
metadata remain readable to anyone with the corresponding bucket access.
SQLite and DuckDB may also create raw temporary database copies before this
pipeline; the live database and those copies are not protected by age.
Public-key encryption does not authenticate the producer.

TLS to the storage endpoint offers the hybrid X25519MLKEM768 key exchange
first and falls back to classical groups for servers without it, so the
connection works with every provider. The backup contents never depend on
TLS: they are already post-quantum encrypted. What a recorded classical TLS
session would reveal later is the metadata above. Request signing (SigV4) is
HMAC-SHA256 and never sends the secret key. Server certificates are still
classical (RSA or ECDSA); no public certificate authority issues
post-quantum certificates yet, and that only matters to an attacker with a
quantum computer at connection time.

The encryption module uses Rust I/O and the library's platform randomness,
with no Linux-specific cryptographic API, external process or OpenSSL runtime
requirement. Linux remains the published binary target. Native FreeBSD,
OpenBSD and NetBSD build/test jobs are defined in `.github/workflows/bsd.yml`;
their results must be checked before claiming support for a particular BSD
release. Windows is not a supported noark target yet: Unix permissions and
shell-dependent source hooks still need adaptation. Archive format and key
files are independent of the writer's operating system.

## Verification

The required formatting, Clippy, test and coverage checks passed on Linux
aarch64 with Rust `age` 0.13.0 built without its `legacy` features;
production line coverage was 100%. Unit tests cover eight post-quantum
recipients, refusal of classical X25519 recipients and identities, the header
check (hybrid, grease, X25519, scrypt, SSH, hardware tags, armor, plain zstd,
truncated and oversized headers), size/hash accounting, stream errors,
cancellation cleanup, quarantine of a queued plain artifact and replay across
recipient changes. A test captures the ClientHello the HTTP client sends and
checks that X25519MLKEM768 is offered first.

Not verified: decryption of noark's post-quantum archives by the independent
Go `age` tool. The opt-in test does that; run it with age 1.3.0 or later:

```sh
cargo test --test encryption -- --ignored
# Set NOARK_AGE_BIN to an explicit executable path if necessary.
```

An earlier X25519 version of that test passed with age 1.2.1. The
PostgreSQL/MinIO suite contains full restore drills that decrypt with the
library and with the reference `age` tool; Docker was unavailable here, so they
have not run against post-quantum archives. No real-provider upload or restore
was performed, and no provider was checked for X25519MLKEM768 support.
