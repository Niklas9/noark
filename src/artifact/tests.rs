use super::*;

pub(crate) fn descriptor() -> ArtifactDescriptor {
    ArtifactDescriptor {
        artifact_id: "run/source".into(),
        run_id: "run".into(),
        host: "app1".into(),
        source: "source".into(),
        source_type: SourceKind::Postgres,
        captured_at: "2026-10-15T12:00:00Z".parse().unwrap(),
        bytes_uncompressed: 1000,
        bytes_compressed: 100,
        bytes_stored: 100,
        sha256: "a".repeat(64),
        compression: Compression { method: "zstd".into(), level: 3 },
        encrypted: false,
        encryption: None,
        tool: None,
        extension: "pgdump.zst".into(),
    }
}

#[test]
fn artifact_facts_survive_persistence() {
    let mut artifact = descriptor();
    artifact.encrypted = true;
    artifact.encryption = Some(EncryptionInfo { method: "age".into(), recipients: vec!["b".repeat(64)] });
    artifact.bytes_stored = 400;
    artifact.extension.push_str(".age");
    let json = serde_json::to_string(&artifact).unwrap();
    let restored: ArtifactDescriptor = serde_json::from_str(&json).unwrap();
    assert_eq!(restored, artifact);
}
