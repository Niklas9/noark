//! Decryption and complete decoding of stored archives, with limits.
//!
//! Only age archives encrypted to hybrid post-quantum recipients
//! (`mlkem768x25519`, ML-KEM-768 + X25519) are accepted, whatever their key
//! or metadata claim: this program reads the header itself and refuses plain
//! zstd, classical X25519 and every other recipient type before decrypting.
//! age's classical code is not compiled in, so only post-quantum identities
//! (`AGE-SECRET-KEY-PQ-1…`) load. Decoding always runs to the end of the zstd
//! stream, so the frame checksum and age's final authentication are both
//! checked; a failure anywhere means the output must not be used. Private
//! identities are read from owner-only files and never appear in messages.

use std::cell::Cell;
use std::io::{BufRead, BufReader, Cursor, Read, Write};
use std::path::PathBuf;
use std::rc::Rc;
use std::time::Instant;

/// The recipient stanza of age's hybrid ML-KEM-768 + X25519 recipients.
const HYBRID_STANZA: &[u8] = b"mlkem768x25519";

/// Eight hybrid stanzas take about 13 KiB; a longer header is refused.
const HEADER_LIMIT: usize = 64 * 1024;

pub struct Identities(Vec<Box<dyn age::Identity + Send + Sync>>);

#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum IdentityError {
    #[error("identity file {0} is accessible by group/other; chmod 0600 it")]
    Shared(PathBuf),
    #[error("cannot read identity file {0}")]
    Unreadable(PathBuf),
    #[error("identity file {0} holds no age post-quantum identity")]
    Invalid(PathBuf),
}

impl Identities {
    pub fn none() -> Identities {
        Identities(Vec::new())
    }

    pub fn load(paths: &[PathBuf]) -> Result<Identities, IdentityError> {
        let mut identities = Vec::new();
        for path in paths {
            let text = crate::credentials::read_private(path).map_err(|e| match e {
                crate::credentials::PrivateError::Shared => IdentityError::Shared(path.clone()),
                crate::credentials::PrivateError::Io(_) => IdentityError::Unreadable(path.clone()),
            })?;
            let parsed =
                age::IdentityFile::from_buffer(text.as_bytes()).ok().and_then(|f| f.into_identities().ok());
            match parsed {
                Some(found) if !found.is_empty() => identities.extend(found),
                _ => return Err(IdentityError::Invalid(path.clone())),
            }
        }
        Ok(Identities(identities))
    }

    pub fn is_empty(&self) -> bool {
        self.0.is_empty()
    }

    /// One in-memory identity, for tests that do not need an identity file.
    #[cfg(test)]
    pub fn of(identity: &age::pq::Identity) -> Identities {
        Identities(vec![Box::new(identity.clone())])
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum DecodeError {
    #[error("archive is not age-encrypted to post-quantum recipients only")]
    NotPostQuantum,
    #[error("archive is encrypted and no private identity is configured")]
    NoIdentity,
    #[error("no configured identity matches the archive's recipients")]
    NoMatchingIdentity,
    #[error("decryption failed: the archive is corrupt, truncated or not a valid age file")]
    Decryption,
    #[error("zstd decoding failed: the archive is corrupt or truncated")]
    Decompression,
    #[error("decoded size exceeds the configured limit")]
    Limit,
    #[error("decoding exceeded its time budget")]
    Deadline,
    #[error("cannot read the archive or write decoded output")]
    Io,
}

impl DecodeError {
    pub fn reason(self) -> &'static str {
        match self {
            DecodeError::NotPostQuantum => "not_post_quantum",
            DecodeError::NoIdentity => "decode_unavailable",
            DecodeError::NoMatchingIdentity => "no_matching_identity",
            DecodeError::Decryption => "decryption_failed",
            DecodeError::Decompression => "decode_failed",
            DecodeError::Limit => "decode_limit_exceeded",
            DecodeError::Deadline => "budget_exhausted",
            DecodeError::Io => "local_io_failed",
        }
    }

    /// True when the stored bytes are wrong or unrecoverable with the configured
    /// identities; false when the evidence is merely unavailable this time.
    pub fn is_failure(self) -> bool {
        matches!(
            self,
            DecodeError::NotPostQuantum
                | DecodeError::NoMatchingIdentity
                | DecodeError::Decryption
                | DecodeError::Decompression
        )
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Decoded {
    pub bytes: u64,
}

/// Remembers whether the decrypting reader itself failed, so authentication
/// errors are not mistaken for zstd corruption.
struct Tagged<R> {
    inner: R,
    failed: Rc<Cell<bool>>,
}

impl<R: Read> Read for Tagged<R> {
    fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
        self.inner.read(buf).inspect_err(|_| self.failed.set(true))
    }
}

/// Read the binary age header, through its MAC line, from `input`. True when
/// it names at least one hybrid post-quantum stanza and otherwise only age's
/// random `-grease` stanzas, which no identity uses. Anything else (plain
/// zstd, armor, X25519, scrypt, SSH, hardware tags, plugins) is false.
fn read_header(input: &mut impl BufRead, header: &mut Vec<u8>) -> Result<bool, DecodeError> {
    let mut hybrid = false;
    loop {
        let start = header.len();
        let room = (HEADER_LIMIT - start) as u64;
        (&mut *input).take(room).read_until(b'\n', header).map_err(|_| DecodeError::Io)?;
        let line = &header[start..];
        if !line.ends_with(b"\n") {
            return Ok(false);
        }
        if start == 0 {
            if line != b"age-encryption.org/v1\n" {
                return Ok(false);
            }
        } else if line.starts_with(b"--- ") {
            return Ok(hybrid);
        } else if let Some(stanza) = line.strip_prefix(b"-> ") {
            // Body lines are base64, which never starts with '-'.
            let tag = stanza.split(|&b| b == b' ' || b == b'\n').next().unwrap_or_default();
            if tag == HYBRID_STANZA {
                hybrid = true;
            } else if !tag.ends_with(b"-grease") {
                return Ok(false);
            }
        }
    }
}

/// Check the archive is post-quantum age, decrypt it, then decode the whole zstd stream into `out`.
pub fn decode(
    input: impl Read,
    identities: &Identities,
    limit: u64,
    deadline: Option<Instant>,
    out: &mut dyn Write,
) -> Result<Decoded, DecodeError> {
    let mut input = BufReader::new(input);
    let mut header = Vec::new();
    if !read_header(&mut input, &mut header)? {
        return Err(DecodeError::NotPostQuantum);
    }
    if identities.is_empty() {
        return Err(DecodeError::NoIdentity);
    }
    let failed = Rc::new(Cell::new(false));
    let decryptor =
        age::Decryptor::new(Cursor::new(header).chain(input)).map_err(|_| DecodeError::Decryption)?;
    let keys = identities.0.iter().map(|identity| identity.as_ref() as &dyn age::Identity);
    let reader = decryptor.decrypt(keys).map_err(|error| match error {
        age::DecryptError::NoMatchingKeys => DecodeError::NoMatchingIdentity,
        _ => DecodeError::Decryption,
    })?;
    let plain = Tagged { inner: reader, failed: failed.clone() };
    let mut decoder = zstd::stream::read::Decoder::new(plain).map_err(|_| DecodeError::Decompression)?;
    let mut buffer = vec![0; 256 * 1024];
    let mut bytes = 0u64;
    loop {
        if deadline.is_some_and(|deadline| Instant::now() > deadline) {
            return Err(DecodeError::Deadline);
        }
        let n = match decoder.read(&mut buffer) {
            Ok(0) => break,
            Ok(n) => n,
            Err(_) if failed.get() => return Err(DecodeError::Decryption),
            Err(_) => return Err(DecodeError::Decompression),
        };
        bytes += n as u64;
        if bytes > limit {
            return Err(DecodeError::Limit);
        }
        out.write_all(&buffer[..n]).map_err(|_| DecodeError::Io)?;
    }
    out.flush().map_err(|_| DecodeError::Io)?;
    Ok(Decoded { bytes })
}

#[cfg(test)]
mod tests;
