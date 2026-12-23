//! Post-quantum age recipients and bounded streaming encryption. Only public
//! keys belong here; identities and decryption belong on the recovery machine.
//!
//! Every artifact is encrypted, and only to native age hybrid post-quantum
//! recipients (`age1pq1…`, ML-KEM-768 + X25519). age's classical recipient
//! types are not compiled in: the crate's `legacy` features stay disabled.

use std::collections::BTreeSet;
use std::io::{self, BufRead, Read, Write};

use serde::{Deserialize, Deserializer, Serialize};
use sha2::{Digest, Sha256};

pub const MAX_RECIPIENTS: usize = 8;

/// An `age1pq1…` recipient is 1,959 characters. Reject far longer input before
/// parsing it, so a pasted file or key of the wrong kind costs nothing.
const MAX_RECIPIENT_LEN: usize = 2048;

/// The only recipient stanza noark writes: age's hybrid ML-KEM-768 + X25519.
pub const PQ_STANZA: &str = "mlkem768x25519";

/// Eight hybrid stanzas take about 13 KiB; a longer header is not one of ours.
const MAX_HEADER_BYTES: u64 = 64 * 1024;

/// Validated public recipients. Raw configuration values are never retained.
#[derive(Debug, Clone)]
pub struct Encryption {
    recipients: Vec<age::pq::Recipient>,
    info: EncryptionInfo,
}

/// Public inventory information, safe to persist with an artifact.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct EncryptionInfo {
    pub method: String,
    pub recipients: Vec<String>,
}

impl Encryption {
    pub fn parse(values: &[String]) -> Result<Self, &'static str> {
        if values.is_empty() || values.len() > MAX_RECIPIENTS {
            return Err("encryption.recipients: expected 1–8 distinct age post-quantum public recipients");
        }
        let mut recipients = Vec::new();
        let mut identifiers = Vec::new();
        let mut seen = BTreeSet::new();
        for value in values {
            // Bound work before calling the parser; never echo rejected input
            // (it could be an accidentally pasted private identity).
            if value.len() > MAX_RECIPIENT_LEN {
                return Err("encryption.recipients: public recipient is too long");
            }
            let recipient = value.parse::<age::pq::Recipient>().map_err(|_| {
                "encryption.recipients: expected an age post-quantum public recipient (age1pq1…); \
                 classical X25519 recipients are not accepted"
            })?;
            let canonical = recipient.to_string();
            if !seen.insert(canonical.clone()) {
                return Err("encryption.recipients: duplicate public recipient");
            }
            identifiers.push(hex::encode(Sha256::digest(canonical.as_bytes())));
            recipients.push(recipient);
        }
        Ok(Self { recipients, info: EncryptionInfo { method: "age".into(), recipients: identifiers } })
    }

    pub fn info(&self) -> &EncryptionInfo {
        &self.info
    }

    fn encryptor(&self) -> io::Result<age::Encryptor> {
        age::Encryptor::with_recipients(self.recipients.iter().map(|r| r as &dyn age::Recipient))
            .map_err(|_| io::Error::other("cannot initialize age encryption"))
    }
}

impl<'de> Deserialize<'de> for Encryption {
    fn deserialize<D: Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        #[derive(Deserialize)]
        #[serde(deny_unknown_fields)]
        struct Section {
            recipients: Vec<String>,
        }
        let section = Section::deserialize(deserializer)?;
        Self::parse(&section.recipients).map_err(serde::de::Error::custom)
    }
}

/// Compose the final suffix in one place, including dry-run previews.
pub fn extension(compressed: &str) -> String {
    format!("{compressed}.age")
}

pub fn describe(encryption: &Encryption, out: &mut dyn Write) -> io::Result<()> {
    writeln!(
        out,
        "encryption: age post-quantum (ML-KEM-768 + X25519); recipients {}",
        encryption.info.recipients.join(", ")
    )
}

/// Whether `input` starts with a binary age header that only post-quantum
/// recipients could have produced: at least one hybrid stanza, and every
/// other stanza one of age's random `-grease` stanzas. Anything else (plain
/// zstd, armor, X25519, scrypt, SSH, hardware tags, plugins) is refused.
pub fn post_quantum_header(input: impl Read) -> bool {
    let mut input = io::BufReader::new(input.take(MAX_HEADER_BYTES));
    let mut line = Vec::new();
    let mut next = |line: &mut Vec<u8>| {
        line.clear();
        input.read_until(b'\n', line).is_ok_and(|n| n > 0 && line.ends_with(b"\n"))
    };
    if !next(&mut line) || line != b"age-encryption.org/v1\n" {
        return false;
    }
    let mut hybrid = false;
    while next(&mut line) {
        if line.starts_with(b"--- ") {
            return hybrid;
        }
        // Body lines are base64 and can never start with '-'.
        let Some(stanza) = line.strip_prefix(b"-> ") else { continue };
        let tag = stanza.split(|&b| b == b' ' || b == b'\n').next().unwrap_or_default();
        if tag == PQ_STANZA.as_bytes() {
            hybrid = true;
        } else if !tag.ends_with(b"-grease") {
            return false;
        }
    }
    false
}

/// Counts compressed bytes before encryption. The inner writer sees only the
/// final stored bytes. Finalization is mandatory, including for an empty input.
pub(crate) struct PayloadWriter<W: Write> {
    output: Box<age::stream::StreamWriter<W>>,
    bytes: u64,
}

impl<W: Write> PayloadWriter<W> {
    pub fn new(output: W, encryption: &Encryption) -> io::Result<Self> {
        Ok(Self { output: Box::new(encryption.encryptor()?.wrap_output(output)?), bytes: 0 })
    }

    pub fn finish(self) -> io::Result<(W, u64)> {
        Ok((self.output.finish()?, self.bytes))
    }
}

impl<W: Write> Write for PayloadWriter<W> {
    fn write(&mut self, buf: &[u8]) -> io::Result<usize> {
        let n = self.output.write(buf)?;
        self.bytes += n as u64;
        Ok(n)
    }

    fn flush(&mut self) -> io::Result<()> {
        self.output.flush()
    }
}

#[cfg(test)]
mod tests;
