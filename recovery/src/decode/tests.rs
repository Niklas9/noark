use super::*;
use crate::testutil::*;
use std::os::unix::fs::PermissionsExt;

fn raw() -> Vec<u8> {
    (0..300_000u32).flat_map(|i| (i % 251).to_le_bytes()).collect()
}

#[test]
fn post_quantum_archives_decode_completely_and_nothing_else_does() {
    let dir = tempfile::tempdir().unwrap();
    let identity = age::pq::Identity::generate();
    let identities = Identities::load(&[identity_file(dir.path(), &identity)]).unwrap();
    assert!(!identities.is_empty() && Identities::none().is_empty());
    let raw = raw();
    let sealed = age_encrypt(&zstd(&raw), &identity.to_public());
    let mut out = Vec::new();
    let opened = decode(&sealed[..], &identities, u64::MAX, None, &mut out).unwrap();
    assert_eq!(opened, Decoded { bytes: raw.len() as u64 });
    assert_eq!(out, raw);
    // Plain zstd is refused even though it would decode, and before any output.
    let mut out = Vec::new();
    let plain = decode(&zstd(&raw)[..], &identities, u64::MAX, None, &mut out);
    assert_eq!(plain, Err(DecodeError::NotPostQuantum));
    assert!(out.is_empty());
}

#[test]
fn only_hybrid_post_quantum_headers_are_accepted() {
    let stanza = |tag: &str| format!("-> {tag} AAAA\nAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n");
    let header = |tags: &[&str]| {
        let stanzas: String = tags.iter().map(|tag| stanza(tag)).collect();
        format!("age-encryption.org/v1\n{stanzas}--- AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA\n")
            .into_bytes()
    };
    let scan = |bytes: &[u8]| read_header(&mut BufReader::new(bytes), &mut Vec::new()).unwrap();
    assert!(scan(&header(&["mlkem768x25519"])));
    assert!(scan(&header(&["%-grease", "mlkem768x25519", "x9-grease"])));
    let real = age_encrypt(&zstd(b"x"), &identity().to_public());
    assert!(scan(&real));
    let padding = |stanzas: usize| {
        let pad = format!("-> pad-grease {}\n\n", "A".repeat(1000)).repeat(stanzas);
        let mut bytes = b"age-encryption.org/v1\n".to_vec();
        bytes.extend(pad.into_bytes());
        bytes.extend(header(&["mlkem768x25519"]).split_off(22));
        bytes
    };
    assert!(scan(&padding(20)));
    for refused in [
        header(&[]),
        header(&["X25519"]),
        header(&["mlkem768x25519", "X25519"]),
        header(&["scrypt"]),
        header(&["ssh-rsa"]),
        header(&["p256tagv2"]),
        header(&["mlkem768p256tagv2"]),
        header(&["%-grease"]),
        padding(70),
        b"age-encryption.org/v1\n-> mlkem768x25519 AAAA\n".to_vec(),
        b"age-encryption.org/v1".to_vec(),
        b"-----BEGIN AGE ENCRYPTED FILE-----\n".to_vec(),
        zstd(b"plain"),
        Vec::new(),
    ] {
        assert!(!scan(&refused), "{:?}", String::from_utf8_lossy(&refused[..refused.len().min(80)]));
    }
    // The refusal comes before identities are even considered.
    let none = decode(&header(&["X25519"])[..], &Identities::none(), u64::MAX, None, &mut std::io::sink());
    assert_eq!(none, Err(DecodeError::NotPostQuantum));
}

#[test]
fn missing_wrong_and_damaged_inputs_are_distinguished() {
    let dir = tempfile::tempdir().unwrap();
    let identity = age::pq::Identity::generate();
    let other = age::pq::Identity::generate();
    let wrong = Identities::load(&[identity_file(dir.path(), &other)]).unwrap();
    let right = Identities::load(&[identity_file(dir.path(), &identity)]).unwrap();
    let seal = |bytes: &[u8]| age_encrypt(bytes, &identity.to_public());
    let raw = raw();
    let compressed = zstd(&raw);
    let sealed = seal(&compressed);
    let sink = &mut std::io::sink();
    let run =
        |bytes: &[u8], ids: &Identities, limit: u64| decode(bytes, ids, limit, None, &mut std::io::sink());
    assert_eq!(run(&sealed, &Identities::none(), u64::MAX), Err(DecodeError::NoIdentity));
    assert_eq!(run(&sealed, &wrong, u64::MAX), Err(DecodeError::NoMatchingIdentity));
    assert_eq!(run(&sealed[..sealed.len() - 100], &right, u64::MAX), Err(DecodeError::Decryption));
    // A flipped bit in the payload (the post-quantum header alone is ~1.5 KiB).
    let mut flipped = sealed.clone();
    let payload = flipped.len() - 20;
    flipped[payload] ^= 1;
    assert_eq!(run(&flipped, &right, u64::MAX), Err(DecodeError::Decryption));
    let malformed = b"age-encryption.org/v1\n-> mlkem768x25519 AAAA\nAAAA\n--- AAAA\npayload";
    assert_eq!(run(malformed, &right, u64::MAX), Err(DecodeError::Decryption));
    assert_eq!(
        run(&seal(&compressed[..compressed.len() / 2]), &right, u64::MAX),
        Err(DecodeError::Decompression)
    );
    let mut corrupt = compressed.clone();
    let middle = corrupt.len() / 2;
    corrupt[middle] ^= 0x55;
    assert_eq!(run(&seal(&corrupt), &right, u64::MAX), Err(DecodeError::Decompression));
    let mut trailing = compressed.clone();
    trailing.extend_from_slice(b"appended junk");
    assert_eq!(run(&seal(&trailing), &right, u64::MAX), Err(DecodeError::Decompression));
    assert_eq!(run(&seal(b"not zstd at all"), &right, u64::MAX), Err(DecodeError::Decompression));
    assert_eq!(run(&sealed, &right, 1000), Err(DecodeError::Limit));
    let past = Some(Instant::now() - std::time::Duration::from_secs(1));
    assert_eq!(decode(&sealed[..], &right, u64::MAX, past, sink), Err(DecodeError::Deadline));
    struct Closed;
    impl Write for Closed {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("closed"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("closed"))
        }
    }
    assert_eq!(decode(&sealed[..], &right, u64::MAX, None, &mut Closed), Err(DecodeError::Io));
    assert_eq!(decode(&seal(&zstd(b""))[..], &right, u64::MAX, None, &mut Closed), Err(DecodeError::Io));
    struct Unreadable;
    impl Read for Unreadable {
        fn read(&mut self, _: &mut [u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("gone"))
        }
    }
    assert_eq!(decode(Unreadable, &right, u64::MAX, None, sink), Err(DecodeError::Io));
    for error in [
        DecodeError::NotPostQuantum,
        DecodeError::NoIdentity,
        DecodeError::NoMatchingIdentity,
        DecodeError::Decryption,
        DecodeError::Decompression,
        DecodeError::Limit,
        DecodeError::Deadline,
        DecodeError::Io,
    ] {
        assert!(!error.reason().contains(' ') && !error.to_string().is_empty());
        assert_eq!(
            error.is_failure(),
            matches!(
                error,
                DecodeError::NotPostQuantum
                    | DecodeError::NoMatchingIdentity
                    | DecodeError::Decryption
                    | DecodeError::Decompression
            )
        );
    }
}

#[test]
fn identity_files_must_be_private_and_valid_and_are_never_echoed() {
    let dir = tempfile::tempdir().unwrap();
    let identity = age::pq::Identity::generate();
    let path = identity_file(dir.path(), &identity);
    std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o644)).unwrap();
    assert_eq!(
        Identities::load(std::slice::from_ref(&path)).err(),
        Some(IdentityError::Shared(path.clone()))
    );
    let missing = dir.path().join("missing");
    assert_eq!(
        Identities::load(std::slice::from_ref(&missing)).err(),
        Some(IdentityError::Unreadable(missing))
    );
    // A real classical X25519 identity (age's own test key) is refused like garbage.
    let classical = "AGE-SECRET-KEY-1GQ9778VQXMMJVE8SK7J6VT8UJ4HDQAJUVSFCWCM02D8GEWQ72PVQ2Y5J33\n";
    for text in ["# only a comment\n", "AGE-SECRET-KEY-1NOTAREALKEY\n", classical] {
        std::fs::write(&path, text).unwrap();
        std::fs::set_permissions(&path, std::fs::Permissions::from_mode(0o600)).unwrap();
        let error = Identities::load(std::slice::from_ref(&path)).err().unwrap();
        assert_eq!(error, IdentityError::Invalid(path.clone()));
        assert!(!error.to_string().contains("AGE-SECRET"));
    }
}

#[test]
fn a_tampered_header_mac_is_a_decryption_failure() {
    let dir = tempfile::tempdir().unwrap();
    let identity = age::pq::Identity::generate();
    let ids = Identities::load(&[identity_file(dir.path(), &identity)]).unwrap();
    let mut sealed = age_encrypt(&zstd(b"payload"), &identity.to_public());
    let mac_line = sealed.windows(4).position(|w| w == b"--- ").unwrap() + 4;
    sealed[mac_line] = if sealed[mac_line] == b'A' { b'B' } else { b'A' };
    assert_eq!(decode(&sealed[..], &ids, u64::MAX, None, &mut std::io::sink()), Err(DecodeError::Decryption));
}
