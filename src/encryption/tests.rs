use super::*;
use std::io::Read;

pub(crate) fn setup(count: usize) -> (Encryption, Vec<age::pq::Identity>) {
    let identities: Vec<_> = (0..count).map(|_| age::pq::Identity::generate()).collect();
    let recipients = identities.iter().map(|i| i.to_public().to_string()).collect::<Vec<_>>();
    (Encryption::parse(&recipients).unwrap(), identities)
}

fn decrypt(bytes: &[u8], identity: &dyn age::Identity) -> io::Result<Vec<u8>> {
    let decryptor = age::Decryptor::new(bytes).map_err(io::Error::other)?;
    let mut reader =
        decryptor.decrypt(std::iter::once(identity)).map_err(|_| io::Error::other("decryption failed"))?;
    let mut plain = Vec::new();
    reader.read_to_end(&mut plain)?;
    Ok(plain)
}

fn encrypt(encryption: &Encryption, plain: &[u8]) -> Vec<u8> {
    let mut output = PayloadWriter::new(Vec::new(), encryption).unwrap();
    output.write_all(plain).unwrap();
    output.finish().unwrap().0
}

#[test]
fn recipient_validation_and_public_inventory() {
    let (encryption, identities) = setup(MAX_RECIPIENTS);
    assert_eq!(encryption.info().method, "age");
    assert_eq!(encryption.info().recipients.len(), MAX_RECIPIENTS);
    let first = identities[0].to_public().to_string();
    assert!(first.starts_with("age1pq1") && first.len() < MAX_RECIPIENT_LEN, "{}", first.len());
    assert_eq!(encryption.info().recipients[0], hex::encode(Sha256::digest(first.as_bytes())));
    assert!(Encryption::parse(&[]).is_err());
    assert!(Encryption::parse(&vec![first.clone(); MAX_RECIPIENTS + 1]).is_err());
    assert!(Encryption::parse(&[first.clone(), first]).unwrap_err().contains("duplicate"));
    // Classical X25519 recipients, SSH keys and anything malformed are refused.
    let classical = "age1ysxuaeqlk7xd8uqsh8lsnfwt9jzzjlqf49ruhpjrrj5yatlcuf7qke4pqe";
    let too_long = "x".repeat(MAX_RECIPIENT_LEN + 1);
    for bad in [too_long.as_str(), "ssh-ed25519 AAAA", "age1invalid", classical] {
        let error = Encryption::parse(&[bad.to_owned()]).unwrap_err();
        assert!(!error.contains(bad), "{error}");
    }
    assert!(Encryption::parse(&[classical.into()]).unwrap_err().contains("X25519"));
    use age::secrecy::ExposeSecret;
    let secret = identities[0].to_string();
    let error = Encryption::parse(&[secret.expose_secret().to_owned()]).unwrap_err();
    assert!(!format!("{error:?}").contains(secret.expose_secret()));
    assert!(!format!("{encryption:?}").contains(secret.expose_secret()));
    assert_eq!(extension("pgdump.zst"), "pgdump.zst.age");
    let mut description = Vec::new();
    describe(&encryption, &mut description).unwrap();
    let description = String::from_utf8(description).unwrap();
    assert!(description.contains("post-quantum (ML-KEM-768 + X25519)"), "{description}");
    assert!(description.contains(&encryption.info().recipients[0]));
}

#[test]
fn streaming_round_trip_all_recipients_and_tampering() {
    let (encryption, identities) = setup(MAX_RECIPIENTS);
    // Many encryption chunks, including a partial final chunk.
    let plain: Vec<u8> = (0..400_003).map(|i| (i % 251) as u8).collect();
    let mut output = PayloadWriter::new(Vec::new(), &encryption).unwrap();
    for chunk in plain.chunks(8191) {
        output.write_all(chunk).unwrap();
    }
    output.flush().unwrap();
    let (encrypted, compressed_size) = output.finish().unwrap();
    assert_eq!(compressed_size, plain.len() as u64);
    assert!(post_quantum_header(&encrypted[..]));
    for identity in &identities {
        assert!(decrypt(&encrypted, identity).is_ok_and(|p| p == plain));
    }
    assert!(decrypt(&encrypted, &age::pq::Identity::generate()).is_err());
    for offset in [0, encrypted.len() / 2, encrypted.len() - 1] {
        let mut corrupt = encrypted.clone();
        corrupt[offset] ^= 1;
        assert!(decrypt(&corrupt, &identities[0]).is_err());
    }
    for length in [0, encrypted.len() / 2, encrypted.len() - 1] {
        assert!(decrypt(&encrypted[..length], &identities[0]).is_err());
    }
    let empty = encrypt(&encryption, b"");
    assert!(decrypt(&empty, &identities[0]).unwrap().is_empty());
    // A new encryption invocation must use fresh randomness.
    assert_ne!(empty, encrypt(&encryption, b""));
}

#[test]
fn only_hybrid_post_quantum_headers_pass() {
    let (encryption, _) = setup(2);
    let real = encrypt(&encryption, b"payload");
    assert!(post_quantum_header(&real[..]));
    let stanza = |tag: &str| format!("-> {tag} AAAA\nAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n");
    let header = |stanzas: &[&str]| {
        let body: String = stanzas.iter().map(|tag| stanza(tag)).collect();
        format!("age-encryption.org/v1\n{body}--- AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\npayload")
    };
    assert!(post_quantum_header(header(&[PQ_STANZA]).as_bytes()));
    assert!(post_quantum_header(header(&["x!-grease", PQ_STANZA, "~-grease"]).as_bytes()));
    for refused in [
        header(&[]),
        header(&["X25519"]),
        header(&[PQ_STANZA, "X25519"]),
        header(&["scrypt"]),
        header(&["ssh-ed25519"]),
        header(&["mlkem768p256tagv2"]),
        header(&["x!-grease"]),
        // Plain zstd, armor, a truncated header and one without a final newline.
        "\u{28}\u{b5}\u{2f}\u{fd}zstd".into(),
        "-----BEGIN AGE ENCRYPTED FILE-----\n".into(),
        format!("age-encryption.org/v1\n{}", stanza(PQ_STANZA)),
        "age-encryption.org/v1".into(),
        String::new(),
    ] {
        assert!(!post_quantum_header(refused.as_bytes()), "{refused:?}");
    }
    // A header longer than any noark writes is refused without reading on.
    let padded = |stanzas: usize| {
        let padding = format!("-> padding-grease {}\n\n", "A".repeat(1000)).repeat(stanzas);
        header(&[PQ_STANZA]).replacen('\n', &format!("\n{padding}"), 1)
    };
    assert!(padded(70).len() > MAX_HEADER_BYTES as usize);
    assert!(!post_quantum_header(padded(70).as_bytes()));
    // The same padding within the bound is accepted: only the size refused it.
    assert!(post_quantum_header(padded(20).as_bytes()));
}

struct Breakable {
    broken: std::sync::Arc<std::sync::atomic::AtomicBool>,
}
impl Write for Breakable {
    fn write(&mut self, bytes: &[u8]) -> io::Result<usize> {
        if self.broken.load(std::sync::atomic::Ordering::SeqCst) {
            Err(io::Error::other("disk full"))
        } else {
            Ok(bytes.len())
        }
    }
    fn flush(&mut self) -> io::Result<()> {
        self.write(&[]).map(|_| ())
    }
}

#[test]
fn output_errors_at_header_body_and_finalization_propagate() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (encryption, _) = setup(1);
    let broken = Arc::new(AtomicBool::new(true));
    assert!(PayloadWriter::new(Breakable { broken: broken.clone() }, &encryption).is_err());
    for body in [false, true] {
        broken.store(false, Ordering::SeqCst);
        let mut output = PayloadWriter::new(Breakable { broken: broken.clone() }, &encryption).unwrap();
        broken.store(true, Ordering::SeqCst);
        assert!(output.flush().is_err());
        if body {
            assert!(output.write_all(&vec![0; 200_000]).is_err());
        } else {
            output.write_all(b"short final chunk").unwrap();
            assert!(output.finish().is_err());
        }
    }
    // The constructor also propagates an invalid recipient-set error without
    // exposing input. Public callers cannot construct an empty validated set.
    let empty =
        Encryption { recipients: vec![], info: EncryptionInfo { method: "age".into(), recipients: vec![] } };
    assert!(PayloadWriter::new(Vec::new(), &empty).is_err());
}

#[test]
fn flush_and_finish_work_for_fallible_writers() {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    let (encryption, _) = setup(1);
    let broken = Arc::new(AtomicBool::new(false));
    let mut output = PayloadWriter::new(Breakable { broken: broken.clone() }, &encryption).unwrap();
    output.write_all(&vec![1; 100_000]).unwrap();
    output.flush().unwrap();
    let (mut inner, count) = output.finish().unwrap();
    assert_eq!(count, 100_000);
    inner.flush().unwrap();
    broken.store(true, Ordering::SeqCst);
    assert!(inner.flush().is_err());
}
