use super::*;
use std::os::unix::fs::PermissionsExt;
use tokio::io::AsyncReadExt;

struct Tree {
    dir: tempfile::TempDir,
}

impl Tree {
    fn new() -> Self {
        let dir = tempfile::tempdir().unwrap();
        let root = dir.path();
        std::fs::create_dir_all(root.join("uploads/sub")).unwrap();
        std::fs::create_dir_all(root.join("logs")).unwrap();
        std::fs::create_dir_all(root.join("empty")).unwrap();
        std::fs::write(root.join("uploads/a.txt"), b"aaa").unwrap();
        std::fs::write(root.join("uploads/b.tmp"), b"bbb").unwrap();
        std::fs::write(root.join("uploads/sub/c.txt"), b"ccc").unwrap();
        std::fs::write(root.join("uploads/sub/d.tmp"), b"ddd").unwrap();
        std::fs::write(root.join("logs/app.log"), b"log").unwrap();
        std::fs::write(root.join("logs/app.log.1"), b"old").unwrap();
        std::fs::write(root.join("logs/other.txt"), b"x").unwrap();
        std::os::unix::fs::symlink("a.txt", root.join("uploads/link")).unwrap();
        Tree { dir }
    }
    fn p(&self, rel: &str) -> String {
        self.dir.path().join(rel).to_string_lossy().into_owned()
    }
    fn names(&self, paths: &[String], exclude: &[String]) -> Vec<String> {
        expand(paths, exclude)
            .unwrap()
            .into_iter()
            .map(|e| e.path.strip_prefix(self.dir.path()).unwrap().to_string_lossy().into_owned())
            .collect()
    }
}

#[test]
fn literal_directory_is_walked_recursively() {
    let t = Tree::new();
    let names = t.names(&[t.p("uploads")], &[]);
    assert_eq!(
        names,
        vec![
            "uploads",
            "uploads/a.txt",
            "uploads/b.tmp",
            "uploads/link",
            "uploads/sub",
            "uploads/sub/c.txt",
            "uploads/sub/d.tmp"
        ]
    );
    let entries = expand(&[t.p("uploads")], &[]).unwrap();
    let link = entries.iter().find(|e| e.path.ends_with("link")).unwrap();
    assert!(!link.is_file, "symlink is not a regular file");
    assert!(entries.iter().find(|e| e.path.ends_with("a.txt")).unwrap().is_file);
}

#[test]
fn excludes_apply_to_files_and_whole_directories() {
    let t = Tree::new();
    assert_eq!(
        t.names(&[t.p("uploads")], &["**/*.tmp".into()]),
        vec!["uploads", "uploads/a.txt", "uploads/link", "uploads/sub", "uploads/sub/c.txt"]
    );
    assert_eq!(
        t.names(&[t.p("uploads")], &["**/sub".into()]),
        vec!["uploads", "uploads/a.txt", "uploads/b.tmp", "uploads/link"]
    );
}

#[test]
fn globs_expand_relative_to_their_literal_prefix() {
    let t = Tree::new();
    assert_eq!(t.names(&[t.p("logs/*.log")], &[]), vec!["logs/app.log"]);
    assert_eq!(t.names(&[t.p("logs/*.log*")], &[]), vec!["logs/app.log", "logs/app.log.1"]);
    assert_eq!(
        t.names(&[t.p("**/*.txt")], &[]),
        vec!["logs/other.txt", "uploads/a.txt", "uploads/sub/c.txt"]
    );
    assert_eq!(t.names(&[t.p("*/sub")], &[]), vec!["uploads/sub", "uploads/sub/c.txt", "uploads/sub/d.tmp"]);
    // Duplicates across patterns collapse.
    assert_eq!(t.names(&[t.p("logs/app.log"), t.p("logs/*.log")], &[]), vec!["logs/app.log"]);
    // Non-matching literal path and non-matching glob yield nothing.
    assert!(t.names(&[t.p("nope"), t.p("nope/*.x")], &[]).is_empty());
}

#[test]
fn relative_glob_without_prefix_uses_cwd() {
    // A pattern with no literal prefix walks "."; nothing in the crate root ends with .noark-test-marker.
    let entries = expand(&["*.noark-test-marker".into()], &[]).unwrap();
    assert!(entries.is_empty());
}

#[test]
fn invalid_patterns_are_reported() {
    let err = expand(&["[unclosed".into()], &[]).unwrap_err();
    assert!(matches!(err, SourceError::Pattern { .. }), "{err}");
    let err = expand(&["/tmp".into()], &["{a".into()]).unwrap_err();
    assert!(matches!(err, SourceError::Pattern { .. }), "{err}");
}

#[test]
fn archive_names_drop_the_leading_slash() {
    assert_eq!(archive_name(Path::new("/srv/app/x")), PathBuf::from("srv/app/x"));
    assert_eq!(archive_name(Path::new("rel/x")), PathBuf::from("rel/x"));
}

#[test]
fn write_tar_skips_unreadable_entries() {
    let t = Tree::new();
    let secret = t.dir.path().join("uploads/secret.txt");
    std::fs::write(&secret, b"s").unwrap();
    std::fs::set_permissions(&secret, std::fs::Permissions::from_mode(0o000)).unwrap();
    let entries = expand(&[t.p("uploads")], &[]).unwrap();
    let mut buf = Vec::new();
    let (written, skipped) = write_tar(&entries, &mut buf).unwrap();
    // Root can read anything; skip the assertion in that case.
    if crate::sources::tests::is_root() {
        assert_eq!(skipped, 0);
    } else {
        assert_eq!(skipped, 1);
    }
    assert_eq!(written + skipped, entries.len() as u64);
    let mut archive = tar::Archive::new(&buf[..]);
    let names: Vec<String> = archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect();
    assert!(names.iter().all(|n| !n.starts_with('/')), "{names:?}");
    assert!(names.iter().any(|n| n.ends_with("uploads/a.txt")));
    let mut archive = tar::Archive::new(&buf[..]);
    let link =
        archive.entries().unwrap().map(|e| e.unwrap()).find(|e| e.path().unwrap().ends_with("link")).unwrap();
    assert_eq!(link.header().entry_type(), tar::EntryType::Symlink);
    assert_eq!(link.link_name().unwrap().unwrap(), Path::new("a.txt"));
}

#[test]
fn write_tar_propagates_writer_errors() {
    struct Broken;
    impl Write for Broken {
        fn write(&mut self, _: &[u8]) -> std::io::Result<usize> {
            Err(std::io::Error::other("broken"))
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Ok(())
        }
    }
    let t = Tree::new();
    let entries = expand(&[t.p("uploads/a.txt")], &[]).unwrap();
    // The append fails (counted as skipped), then finishing the archive fails.
    assert!(write_tar(&entries, Broken).is_err());
}

#[test]
fn archive_flush_failure_is_not_a_successful_dump() {
    struct FlushFailure;
    impl std::io::Write for FlushFailure {
        fn write(&mut self, bytes: &[u8]) -> std::io::Result<usize> {
            Ok(bytes.len())
        }
        fn flush(&mut self) -> std::io::Result<()> {
            Err(std::io::Error::other("flush failed"))
        }
    }
    assert!(write_tar(&[], FlushFailure).is_err());
}

#[tokio::test]
async fn source_streams_a_tar() {
    let t = Tree::new();
    let cfg =
        FilesConfig { name: "up".into(), paths: vec![t.p("uploads")], exclude: vec!["**/*.tmp".into()] };
    let src = FilesSource::new(&cfg);
    assert_eq!(src.name(), "up");
    assert_eq!(src.kind(), SourceKind::Files);
    assert_eq!(src.extension(), "tar.zst");
    let report = src.preflight().await.unwrap();
    assert_eq!(report.notes, vec!["2 files, 3 other entries"]);
    assert_eq!(report.tool_version, None);

    let ctx = RunContext { temp_dir: t.dir.path().to_path_buf(), ..RunContext::default() };
    let mut dump = src.open(&ctx).await.unwrap();
    let mut bytes = Vec::new();
    dump.reader.read_to_end(&mut bytes).await.unwrap();
    dump.finish.take().unwrap().await.unwrap();
    let mut archive = tar::Archive::new(&bytes[..]);
    let names: Vec<String> = archive
        .entries()
        .unwrap()
        .map(|e| e.unwrap().path().unwrap().to_string_lossy().into_owned())
        .collect();
    assert_eq!(names.len(), 5);
    assert!(names.iter().any(|n| n.ends_with("uploads/sub/c.txt")));
    assert!(!names.iter().any(|n| n.ends_with(".tmp")));
}

#[tokio::test]
async fn source_with_no_files_fails() {
    let t = Tree::new();
    let cfg = FilesConfig { name: "e".into(), paths: vec![t.p("empty")], exclude: vec![] };
    let src = FilesSource::new(&cfg);
    assert!(matches!(src.preflight().await.unwrap_err(), SourceError::NoFiles));
    let ctx = RunContext { temp_dir: t.dir.path().to_path_buf(), ..RunContext::default() };
    assert!(matches!(src.open(&ctx).await.unwrap_err(), SourceError::NoFiles));
    let bad = FilesSource::new(&FilesConfig { name: "b".into(), paths: vec!["[x".into()], exclude: vec![] });
    assert!(matches!(bad.preflight().await.unwrap_err(), SourceError::Pattern { .. }));
    assert!(matches!(bad.open(&ctx).await.unwrap_err(), SourceError::Pattern { .. }));
}

#[tokio::test]
async fn dropping_the_reader_early_surfaces_a_finish_error() {
    let t = Tree::new();
    // Enough data to exceed the pipe buffer so the writer blocks and then fails.
    std::fs::write(t.dir.path().join("uploads/big.bin"), vec![7u8; 2 * 1024 * 1024]).unwrap();
    let cfg = FilesConfig { name: "up".into(), paths: vec![t.p("uploads")], exclude: vec![] };
    let src = FilesSource::new(&cfg);
    let ctx = RunContext { temp_dir: t.dir.path().to_path_buf(), ..RunContext::default() };
    let mut dump = src.open(&ctx).await.unwrap();
    let mut small = [0u8; 512];
    dump.reader.read_exact(&mut small).await.unwrap();
    drop(dump.reader);
    let err = dump.finish.take().unwrap().await.unwrap_err();
    assert!(matches!(err, SourceError::Io(_)), "{err}");
}

#[test]
fn unreadable_directories_are_skipped_with_a_warning() {
    let t = Tree::new();
    let locked = t.dir.path().join("uploads/locked");
    std::fs::create_dir(&locked).unwrap();
    std::fs::write(locked.join("hidden.txt"), b"x").unwrap();
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o000)).unwrap();
    let names = t.names(&[t.p("uploads")], &[]);
    std::fs::set_permissions(&locked, std::fs::Permissions::from_mode(0o755)).unwrap();
    assert!(names.contains(&"uploads/locked".to_string()), "{names:?}");
    if crate::sources::tests::is_root() {
        assert!(names.contains(&"uploads/locked/hidden.txt".to_string()));
    } else {
        assert!(!names.contains(&"uploads/locked/hidden.txt".to_string()), "{names:?}");
    }
}

#[test]
fn an_exclude_set_too_large_to_compile_is_an_error() {
    // globset caps the compiled matcher at 10 MiB; thousands of patterns that
    // need the regex strategy exceed it. This must be an error, not a panic.
    let patterns: Vec<String> =
        (0..30_000).map(|i| format!("**/a[0-9]b{i:06}c[a-f]*d[0-9]e/**/*.t[mx]p")).collect();
    let err = exclude_set(&patterns).unwrap_err();
    assert!(matches!(err, SourceError::Pattern { .. }), "{err}");
}
