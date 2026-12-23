use super::*;
use crate::testutil::*;
use std::os::unix::fs::PermissionsExt;

#[tokio::test]
async fn downloads_are_private_pinned_hashed_and_bounded() {
    let bucket = MemoryBucket::default();
    let first = bucket.put("daily/app1/db/k.zst", b"first bytes", &[]);
    let dir = tempfile::tempdir().unwrap();
    let scratch = scratch(&dir.path().join("root"), "verify-").unwrap();
    assert_eq!(std::fs::metadata(scratch.path()).unwrap().permissions().mode() & 0o777, 0o700);
    let target = scratch.path().join("stored");
    let fetched = fetch(&bucket, "daily/app1/db/k.zst", &first.identity(), 100, &target).await.unwrap();
    assert_eq!((fetched.bytes, fetched.sha256.as_str()), (11, sha256(b"first bytes").as_str()));
    assert_eq!(fetched.info.version, first.version);
    assert_eq!(std::fs::read(&target).unwrap(), b"first bytes");
    assert_eq!(std::fs::metadata(&target).unwrap().permissions().mode() & 0o777, 0o600);

    // A newer version does not change what a pinned read returns.
    bucket.put("daily/app1/db/k.zst", b"replaced", &[]);
    let again = scratch.path().join("again");
    assert_eq!(
        fetch(&bucket, "daily/app1/db/k.zst", &first.identity(), 100, &again).await.unwrap().bytes,
        11
    );
    let by_tag = Identity { version: None, etag: first.etag.clone() };
    let changed = fetch(&bucket, "daily/app1/db/k.zst", &by_tag, 100, &scratch.path().join("c")).await;
    assert_eq!(changed.err(), Some(FetchError::Read(ReadError::Changed)));
    let big = fetch(&bucket, "daily/app1/db/k.zst", &first.identity(), 5, &scratch.path().join("big")).await;
    assert_eq!(big.err(), Some(FetchError::TooLarge));
    let existing = fetch(&bucket, "daily/app1/db/k.zst", &first.identity(), 100, &target).await;
    assert_eq!(existing.err(), Some(FetchError::Io), "never overwrites a scratch file");
    let missing = fetch(&bucket, "nope", &Identity::default(), 100, &scratch.path().join("m")).await;
    assert_eq!(missing.err(), Some(FetchError::Read(ReadError::NotFound)));
    bucket.fail("daily/", "get", ReadError::Forbidden);
    assert_eq!(FetchError::Read(ReadError::Forbidden).reason(), "access_denied");
    assert_eq!(
        (FetchError::TooLarge.reason(), FetchError::Io.reason()),
        ("size_mismatch", "local_io_failed")
    );
    assert!(!FetchError::Io.to_string().is_empty());
    std::fs::write(dir.path().join("file"), b"").unwrap();
    assert!(crate::fetch::scratch(&dir.path().join("file/below"), "x").is_err());
}

#[tokio::test]
async fn interrupted_streams_fail_the_download() {
    struct Broken;
    #[async_trait::async_trait]
    impl Bucket for Broken {
        async fn list(&self, _: &str) -> Result<Vec<ObjectInfo>, ReadError> {
            Ok(vec![])
        }
        async fn head(&self, _: &str) -> Result<ObjectInfo, ReadError> {
            Err(ReadError::NotFound)
        }
        async fn get(
            &self,
            key: &str,
            _: &Identity,
        ) -> Result<(ObjectInfo, crate::bucket::ByteStream), ReadError> {
            use futures::StreamExt;
            let info = ObjectInfo {
                key: key.into(),
                size: 10,
                etag: None,
                version: None,
                last_modified: ts("2026-10-15T00:00:00Z"),
                metadata: Default::default(),
            };
            let chunks = vec![Ok(bytes::Bytes::from_static(b"part")), Err(ReadError::Unavailable)];
            Ok((info, futures::stream::iter(chunks).boxed()))
        }
    }
    let dir = tempfile::tempdir().unwrap();
    assert!(Broken.list("x").await.unwrap().is_empty() && Broken.head("x").await.is_err());
    let result = fetch(&Broken, "k", &Identity::default(), 100, &dir.path().join("f")).await;
    assert_eq!(result.err(), Some(FetchError::Read(ReadError::Unavailable)));
    let unwritable = fetch(&Broken, "k", &Identity::default(), 100, &dir.path().join("no/such/dir")).await;
    assert_eq!(unwritable.err(), Some(FetchError::Io));
}
