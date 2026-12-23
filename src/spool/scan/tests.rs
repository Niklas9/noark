use super::*;

fn entry(id: &str) -> serde_json::Value {
    serde_json::json!({"id": id, "source":"db", "keys":["daily/host/db/a.zst"],
        "metadata":{}, "attempts":0,"created_at":"2026-10-15T12:00:00Z"})
}

fn write_entry(root: &Path, class: &str, id: &str) -> std::path::PathBuf {
    let path = root.join(class).join(id);
    std::fs::create_dir_all(&path).unwrap();
    let mut json = entry(id);
    json["schema_version"] = 2.into();
    json["bytes_stored"] = 5.into();
    json["sha256"] = "a".repeat(64).into();
    std::fs::write(path.join("entry.json"), serde_json::to_vec(&json).unwrap()).unwrap();
    std::fs::write(path.join("payload"), b"bytes").unwrap();
    path
}

#[test]
fn inspection_preserves_legacy_corruption_orphans_and_all_directory_classes() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    assert!(inspect(&root.join("missing")).unwrap().records.is_empty());
    std::fs::write(root.join("good.json"), serde_json::to_vec(&entry("good")).unwrap()).unwrap();
    std::fs::write(root.join("good.zst"), b"legacy").unwrap();
    std::fs::write(root.join("bad.json"), b"not-json").unwrap();
    std::fs::write(root.join("bad.zst"), b"keep me").unwrap();
    std::fs::write(root.join("alone.zst"), b"orphan").unwrap();
    std::fs::write(root.join("README"), b"unknown").unwrap();
    std::fs::write(root.join("incidents.json"), b"{}").unwrap();
    for class in ["staging", "pending", "quarantine"] {
        write_entry(root, class, class);
    }
    let before = std::fs::read(root.join("bad.json")).unwrap();
    let snapshot = inspect(root).unwrap();
    assert_eq!(snapshot.records.len(), 7);
    assert!(!snapshot.truncated);
    assert!(snapshot.bytes > 100);
    assert_eq!(
        snapshot.records.iter().find(|r| r.id == "bad").unwrap().problem,
        Some(Problem::InvalidMetadata)
    );
    assert_eq!(
        snapshot.records.iter().find(|r| r.id == "alone").unwrap().problem,
        Some(Problem::OrphanedPayload)
    );
    assert_eq!(std::fs::read(root.join("bad.json")).unwrap(), before);
    assert_eq!(std::fs::read(root.join("bad.zst")).unwrap(), b"keep me");
    assert_eq!(
        snapshot.records.iter().find(|r| r.id == "pending").unwrap().entry.as_ref().unwrap().id,
        "pending"
    );
}

#[test]
fn malformed_future_traversal_and_missing_records_are_explicit() {
    let dir = tempfile::tempdir().unwrap();
    let root = dir.path();
    for (id, json, expected) in [
        ("future", serde_json::json!({"schema_version":99}), Problem::UnsupportedSchema),
        ("shape", serde_json::json!({}), Problem::InvalidMetadata),
        ("mismatch", entry("different"), Problem::UnsafePath),
    ] {
        std::fs::write(root.join(format!("{id}.json")), serde_json::to_vec(&json).unwrap()).unwrap();
        assert_eq!(
            inspect(root).unwrap().records.iter().find(|r| r.id == id).unwrap().problem,
            Some(expected)
        );
    }
    let mut json = entry("traversal");
    json["keys"] = serde_json::json!(["daily/../outside"]);
    std::fs::write(root.join("traversal.json"), serde_json::to_vec(&json).unwrap()).unwrap();
    assert_eq!(
        inspect(root).unwrap().records.iter().find(|r| r.id == "traversal").unwrap().problem,
        Some(Problem::UnsafePath)
    );
    std::fs::write(root.join("missing.json"), serde_json::to_vec(&entry("missing")).unwrap()).unwrap();
    assert_eq!(
        inspect(root).unwrap().records.iter().find(|r| r.id == "missing").unwrap().problem,
        Some(Problem::MissingPayload)
    );
    let odd = write_entry(root, "pending", "extra");
    std::fs::write(odd.join("stray"), b"keep").unwrap();
    assert_eq!(
        inspect(root).unwrap().records.iter().find(|r| r.id == "extra").unwrap().problem,
        Some(Problem::UnexpectedFile)
    );
    for id in ["", "../escape", "a/b", ".", "..", "snowman☃"] {
        assert!(!valid_id(id));
    }
    assert!(valid_id("2026-10-15T120000Z-db_1"));
}

#[test]
fn symlinks_and_non_directory_paths_are_never_followed() {
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    std::fs::write(outside.path().join("secret"), b"outside").unwrap();
    let root = dir.path();
    std::os::unix::fs::symlink(outside.path(), root.join("pending")).unwrap();
    assert!(inspect(root).is_err());
    std::fs::remove_file(root.join("pending")).unwrap();
    std::fs::create_dir(root.join("pending")).unwrap();
    std::os::unix::fs::symlink(outside.path(), root.join("pending/link")).unwrap();
    assert_eq!(inspect(root).unwrap().records[0].problem, Some(Problem::UnsafePath));
    std::fs::write(root.join("file"), b"x").unwrap();
    assert!(inspect(&root.join("file/child")).is_err());
    assert!(inspect(&root.join("file")).is_err());
    std::fs::write(root.join("linked.json"), serde_json::to_vec(&entry("linked")).unwrap()).unwrap();
    std::os::unix::fs::symlink(outside.path().join("secret"), root.join("linked.zst")).unwrap();
    assert_eq!(
        inspect(root).unwrap().records.iter().find(|r| r.id == "linked").unwrap().problem,
        Some(Problem::UnsafePath)
    );
    assert_eq!(std::fs::read(outside.path().join("secret")).unwrap(), b"outside");
}

#[tokio::test]
async fn scan_limits_are_visible_and_writer_listing_refuses_partial_queues() {
    let dir = tempfile::tempdir().unwrap();
    let spool = crate::spool::Spool::new(dir.path());
    std::fs::create_dir(spool.dir()).unwrap();
    for n in 0..=MAX_SCAN_ITEMS {
        std::fs::write(spool.dir().join(format!("orphan-{n}")), b"x").unwrap();
    }
    assert!(spool.snapshot().unwrap().truncated);
    assert!(spool.list().is_err());
    assert!(spool.reconcile("2026-10-15T12:00:00Z".parse().unwrap()).await.is_err());
}

#[test]
fn disappearing_entries_and_unreadable_metadata_have_bounded_results() {
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("vanishes");
    std::fs::write(&file, b"x").unwrap();
    let snapshot = inspect_with(dir.path(), &|path| {
        if path == file { Err(io::ErrorKind::NotFound.into()) } else { std::fs::symlink_metadata(path) }
    })
    .unwrap();
    assert!(snapshot.records.is_empty());
    assert!(inspect_with(dir.path(), &|_| Err(io::ErrorKind::PermissionDenied.into())).is_err());
    std::fs::remove_file(&file).unwrap();
    let pending = write_entry(dir.path(), "pending", "changing");
    let snapshot = inspect_with(dir.path(), &|path| {
        if path == pending.join("payload") {
            Err(io::ErrorKind::NotFound.into())
        } else {
            std::fs::symlink_metadata(path)
        }
    })
    .unwrap();
    assert_eq!(snapshot.records.len(), 1);
    let metadata = pending.join("entry.json");
    let item = record("changing".into(), Class::Pending, &metadata, &metadata.join("bad"), 0);
    assert_eq!(item.problem, Some(Problem::UnsafePath));
}

#[test]
fn future_directory_schema_and_oversized_metadata_are_not_interpreted() {
    let dir = tempfile::tempdir().unwrap();
    let future = write_entry(dir.path(), "pending", "future");
    std::fs::write(future.join("entry.json"), br#"{"schema_version":99}"#).unwrap();
    assert_eq!(inspect(dir.path()).unwrap().records[0].problem, Some(Problem::UnsupportedSchema));
    std::fs::write(future.join("entry.json"), vec![b' '; MAX_ENTRY_BYTES as usize + 1]).unwrap();
    assert_eq!(inspect(dir.path()).unwrap().records[0].problem, Some(Problem::InvalidMetadata));
    assert!(
        inspect_with(dir.path(), &|path| {
            if path == future.join("payload") {
                Err(io::ErrorKind::PermissionDenied.into())
            } else {
                std::fs::symlink_metadata(path)
            }
        })
        .is_err()
    );
}

#[test]
fn invalid_complete_entry_facts_cannot_become_replayable() {
    let dir = tempfile::tempdir().unwrap();
    let path = write_entry(dir.path(), "pending", "entry").join("entry.json");
    let original: serde_json::Value = serde_json::from_slice(&std::fs::read(&path).unwrap()).unwrap();
    let mut variants = Vec::new();
    for (key, value) in [
        ("bytes_stored", serde_json::Value::Null),
        ("sha256", "not a digest".into()),
        ("phase", "delivered".into()),
    ] {
        let mut changed = original.clone();
        changed[key] = value;
        variants.push(changed);
    }
    let mut changed = original.clone();
    changed["artifact"] = serde_json::to_value(crate::artifact::tests::descriptor()).unwrap();
    variants.push(changed);
    for changed in variants {
        std::fs::write(&path, serde_json::to_vec(&changed).unwrap()).unwrap();
        assert_eq!(inspect(dir.path()).unwrap().records[0].problem, Some(Problem::InvalidMetadata));
    }
    let mut final_key_removed = original;
    final_key_removed["keys"] = serde_json::json!([]);
    std::fs::write(&path, serde_json::to_vec(&final_key_removed).unwrap()).unwrap();
    assert!(inspect(dir.path()).unwrap().records[0].problem.is_none());
}

#[test]
fn targeted_inspection_rejects_unsafe_ancestors_and_unreadable_entries() {
    use std::os::unix::fs::PermissionsExt;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("file");
    std::fs::write(&file, b"x").unwrap();
    assert!(inspect_id(&file.join("child"), "entry").is_err());
    assert!(inspect_id(&file, "entry").is_err());
    let private = dir.path().join("private");
    std::fs::create_dir(&private).unwrap();
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o000)).unwrap();
    assert!(inspect_id(&private, "entry").is_err());
    std::fs::set_permissions(&private, std::fs::Permissions::from_mode(0o700)).unwrap();
}

#[test]
fn accounting_includes_misplaced_files_and_flags_hidden_directory_contents() {
    let dir = tempfile::tempdir().unwrap();
    let pending = dir.path().join("pending");
    std::fs::create_dir(&pending).unwrap();
    std::fs::write(pending.join("misplaced"), vec![0; 9000]).unwrap();
    let snapshot = inspect(dir.path()).unwrap();
    assert_eq!(snapshot.bytes, 9000);
    assert!(snapshot.accounting_complete);
    assert_eq!(snapshot.records[0].bytes, 9000);
    let unknown = dir.path().join("unknown");
    std::fs::create_dir(&unknown).unwrap();
    std::fs::write(unknown.join("hidden"), vec![0; 1000]).unwrap();
    assert!(!inspect(dir.path()).unwrap().accounting_complete);
    std::fs::remove_dir_all(unknown).unwrap();
    let entry = write_entry(dir.path(), "pending", "normal");
    std::fs::create_dir(entry.join("nested")).unwrap();
    assert!(!inspect(dir.path()).unwrap().accounting_complete);
    let snapshot = inspect_with(dir.path(), &|path| {
        if path == entry { Err(io::ErrorKind::NotFound.into()) } else { std::fs::symlink_metadata(path) }
    })
    .unwrap();
    assert_eq!(snapshot.records.len(), 1);
    assert!(
        inspect_with(dir.path(), &|path| if path == entry {
            Err(io::ErrorKind::PermissionDenied.into())
        } else {
            std::fs::symlink_metadata(path)
        })
        .is_err()
    );
}
