use super::*;

#[test]
fn backup_metadata_has_every_documented_key() {
    let m = ObjectMetadata::for_backup(SourceKind::Postgres, "app-db", "app1", "abc", 42, Some("pg_dump 16"));
    assert_eq!(m.get("noark-version"), Some(crate::VERSION));
    assert_eq!(m.get("noark-source-type"), Some("postgres"));
    assert_eq!(m.get("noark-source-name"), Some("app-db"));
    assert_eq!(m.get("noark-host"), Some("app1"));
    assert_eq!(m.get("noark-sha256"), Some("abc"));
    assert_eq!(m.get("noark-bytes-uncompressed"), Some("42"));
    assert_eq!(m.get("noark-tool"), Some("pg_dump 16"));
    assert_eq!(m.get("nope"), None);
    assert_eq!(m.iter().count(), 7);
    let no_tool = ObjectMetadata::for_backup(SourceKind::Files, "f", "h", "s", 1, None);
    assert_eq!(no_tool.get("noark-tool"), None);
    let json = serde_json::to_string(&no_tool).unwrap();
    let back: ObjectMetadata = serde_json::from_str(&json).unwrap();
    assert_eq!(back, no_tool);
}

#[test]
fn storage_error_classification() {
    assert!(!StorageError::new("x").is_permanent());
    assert_eq!(StorageError::new("x").hint(), None);
    assert_eq!(
        StorageError::new("boom").to_string(),
        "upload failed (HTTP status None); remote diagnostics omitted"
    );
    for status in [400u16, 401, 403, 404] {
        let e = StorageError::with_status("x", status);
        assert!(e.is_permanent(), "{status}");
        assert!(e.hint().is_some(), "{status}");
    }
    assert!(!StorageError::with_status("x", 500).is_permanent());
    assert_eq!(StorageError::with_status("x", 500).hint(), None);
    assert!(StorageError::with_status("x", 403).hint().unwrap().contains("PutObject"));
}

#[tokio::test]
async fn memory_storage_records_and_fails_on_demand() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("f");
    std::fs::write(&file, b"data").unwrap();
    let storage = MemoryStorage::new();
    let meta = ObjectMetadata::new().with("k", "v");
    storage.put_file("daily/a", &meta, &file).await.unwrap();
    storage.put_bytes("manifest/m", &meta, b"m".to_vec()).await.unwrap();
    assert_eq!(storage.keys(), vec!["daily/a", "manifest/m"]);
    let objects = storage.objects();
    assert_eq!(objects[0].bytes, b"data");
    assert_eq!(objects[0].metadata.get("k"), Some("v"));
    assert_eq!(
        objects[1],
        StoredObject { key: "manifest/m".into(), metadata: meta.clone(), bytes: b"m".to_vec() }
    );

    let err = storage.put_file("x", &meta, &dir.path().join("missing")).await.unwrap_err();
    assert!(err.message.contains("No such file"));

    storage.set_failure(|key| key.starts_with("weekly/").then(|| StorageError::with_status("denied", 403)));
    assert!(storage.put_bytes("daily/b", &meta, vec![]).await.is_ok());
    let err = storage.put_bytes("weekly/b", &meta, vec![]).await.unwrap_err();
    assert_eq!(err.status, Some(403));
    assert!(storage.put_file("weekly/c", &meta, &file).await.is_err());
    storage.clear_failure();
    assert!(storage.put_bytes("weekly/b", &meta, vec![]).await.is_ok());
    assert_eq!(storage.keys().len(), 4);
}

#[test]
fn storage_diagnostics_expose_status_without_remote_text() {
    let sentinel = "MOCK_PASSWORD=do-not-echo";
    let error = StorageError::with_status(sentinel, 403);
    assert!(!error.to_string().contains(sentinel));
    assert!(!format!("{error:?}").contains(sentinel));
    assert!(error.to_string().contains("403"));
}
