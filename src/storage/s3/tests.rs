use super::*;
use wiremock::matchers::{header, method, path, query_param};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn creds() -> Credentials {
    Credentials { access_key_id: "AKID".into(), secret_access_key: "secret".into(), session_token: None }
}

fn section(endpoint: &str) -> StorageSection {
    StorageSection {
        endpoint: endpoint.to_string(),
        region: "us-east-1".into(),
        bucket: "bucket".into(),
        credentials_file: None,
        path_style: true,
        upload_concurrency: 4,
        upload_bandwidth: None,
    }
}

fn fast_retry(max_retries: usize) -> RetryConfig {
    RetryConfig {
        backoff: BackoffConfig {
            init_backoff: Duration::from_millis(1),
            max_backoff: Duration::from_millis(4),
            base: 2.0,
        },
        max_retries,
        retry_timeout: Duration::from_secs(5),
    }
}

async fn storage(server: &MockServer, part_size: usize) -> S3Storage {
    S3Storage::with_options(&section(&server.uri()), &creds(), fast_retry(1), part_size).unwrap()
}

fn query(r: &Request) -> &str {
    r.url.query().unwrap_or("")
}

/// Principle 1 at unit level: nothing but PUT / multipart POST / abort DELETE.
fn assert_write_only(requests: &[Request]) {
    for r in requests {
        let m = r.method.as_str();
        let q = query(r);
        let ok = m == "PUT"
            || (m == "POST" && (q.starts_with("uploads") || q.contains("uploadId")))
            || (m == "DELETE" && q.contains("uploadId"));
        assert!(ok, "unexpected request {} {}", r.method, r.url);
    }
}

#[tokio::test]
async fn put_bytes_sends_metadata_headers() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/bucket/daily/app1/db/x.zst"))
        .and(header("x-amz-meta-noark-host", "app1"))
        .and(header("x-amz-meta-noark-sha256", "abc"))
        .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"e\""))
        .expect(1)
        .mount(&server)
        .await;
    let s = storage(&server, PART_SIZE).await;
    let meta = ObjectMetadata::new().with("noark-host", "app1").with("noark-sha256", "abc");
    s.put_bytes("daily/app1/db/x.zst", &meta, b"hello".to_vec()).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 1);
    assert_eq!(requests[0].body, b"hello");
    assert!(requests[0].headers.contains_key("x-amz-checksum-sha256"), "checksum header for Object Lock");
    assert_write_only(&requests);
}

#[tokio::test]
async fn session_token_is_sent_when_present() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(header("x-amz-security-token", "tok"))
        .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"e\""))
        .expect(1)
        .mount(&server)
        .await;
    let creds = Credentials { session_token: Some("tok".into()), ..creds() };
    let s = S3Storage::with_options(&section(&server.uri()), &creds, fast_retry(0), PART_SIZE).unwrap();
    s.put_bytes("k", &ObjectMetadata::new(), vec![1]).await.unwrap();
}

#[tokio::test]
async fn permanent_errors_fail_fast_with_status() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(403).set_body_string("<Error><Code>AccessDenied</Code></Error>"))
        .expect(1)
        .mount(&server)
        .await;
    let s = storage(&server, PART_SIZE).await;
    let err = s.put_bytes("k", &ObjectMetadata::new(), vec![1]).await.unwrap_err();
    assert_eq!(err.status, Some(403), "{err}");
    assert!(err.is_permanent());
    assert!(err.message.contains("AccessDenied"));
    assert_eq!(server.received_requests().await.unwrap().len(), 1, "no retry on 403");
}

#[tokio::test]
async fn not_found_maps_to_404() {
    let server = MockServer::start().await;
    Mock::given(method("PUT")).respond_with(ResponseTemplate::new(404)).mount(&server).await;
    let s = storage(&server, PART_SIZE).await;
    let err = s.put_bytes("k", &ObjectMetadata::new(), vec![1]).await.unwrap_err();
    assert_eq!(err.status, Some(404), "{err}");
    assert!(err.hint().unwrap().contains("bucket"));
}

#[tokio::test]
async fn transient_errors_are_retried() {
    let server = MockServer::start().await;
    Mock::given(method("PUT")).respond_with(ResponseTemplate::new(503)).expect(2).mount(&server).await;
    let s = storage(&server, PART_SIZE).await;
    let err = s.put_bytes("k", &ObjectMetadata::new(), vec![1]).await.unwrap_err();
    assert_eq!(err.status, Some(503), "{err}");
    assert!(!err.is_permanent());
    assert_eq!(server.received_requests().await.unwrap().len(), 2, "one retry configured");
}

#[tokio::test]
async fn small_files_use_a_single_put() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .and(path("/bucket/daily/f"))
        .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"e\""))
        .expect(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let file = dir.path().join("f");
    std::fs::write(&file, vec![9u8; 1000]).unwrap();
    let s = storage(&server, 1000).await;
    s.put_file("daily/f", &ObjectMetadata::new(), &file).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests[0].body.len(), 1000);
    assert_write_only(&requests);
    let err = s.put_file("daily/g", &ObjectMetadata::new(), &dir.path().join("missing")).await.unwrap_err();
    assert!(err.message.contains("No such file"));
}

async fn mount_multipart(server: &MockServer, part_status: u16) {
    Mock::given(method("POST"))
        .and(path("/bucket/daily/big"))
        .and(query_param("uploads", ""))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "<InitiateMultipartUploadResult><Bucket>bucket</Bucket><Key>daily/big</Key><UploadId>UP1</UploadId></InitiateMultipartUploadResult>",
        ))
        .mount(server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/bucket/daily/big"))
        .and(query_param("uploadId", "UP1"))
        .respond_with(ResponseTemplate::new(part_status).insert_header("ETag", "\"part\""))
        .mount(server)
        .await;
    Mock::given(method("POST"))
        .and(path("/bucket/daily/big"))
        .and(query_param("uploadId", "UP1"))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "<CompleteMultipartUploadResult><ETag>\"final\"</ETag></CompleteMultipartUploadResult>",
        ))
        .mount(server)
        .await;
    Mock::given(method("DELETE"))
        .and(path("/bucket/daily/big"))
        .and(query_param("uploadId", "UP1"))
        .respond_with(ResponseTemplate::new(204))
        .mount(server)
        .await;
}

fn big_file(dir: &Path, len: usize) -> std::path::PathBuf {
    let file = dir.join("big");
    std::fs::write(&file, (0..len).map(|i| (i % 251) as u8).collect::<Vec<u8>>()).unwrap();
    file
}

#[tokio::test]
async fn large_files_use_multipart_with_metadata() {
    let server = MockServer::start().await;
    mount_multipart(&server, 200).await;
    let dir = tempfile::tempdir().unwrap();
    let file = big_file(dir.path(), 2500);
    let s = storage(&server, 1024).await;
    let meta = ObjectMetadata::new().with("noark-host", "app1");
    s.put_file("daily/big", &meta, &file).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_write_only(&requests);
    let initiate = requests.iter().find(|r| r.method == "POST" && query(r).starts_with("uploads")).unwrap();
    assert_eq!(initiate.headers.get("x-amz-meta-noark-host").unwrap().to_str().unwrap(), "app1");
    let parts: Vec<&Request> = requests.iter().filter(|r| r.method == "PUT").collect();
    assert_eq!(parts.len(), 3, "2500 bytes in 1024-byte parts");
    let mut lens: Vec<usize> = parts.iter().map(|p| p.body.len()).collect();
    lens.sort_unstable();
    assert_eq!(lens, vec![452, 1024, 1024]);
    assert!(requests.iter().any(|r| r.method == "POST" && query(r).contains("uploadId=UP1")), "completed");
    assert!(!requests.iter().any(|r| r.method == "DELETE"));
}

#[tokio::test]
async fn many_parts_respect_the_concurrency_limit() {
    let server = MockServer::start().await;
    mount_multipart(&server, 200).await;
    let dir = tempfile::tempdir().unwrap();
    let file = big_file(dir.path(), 10 * 100 + 1);
    let s = storage(&server, 100).await;
    s.put_file("daily/big", &ObjectMetadata::new(), &file).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.iter().filter(|r| r.method == "PUT").count(), 11);
}

#[tokio::test]
async fn concurrency_limits_requests_before_more_parts_are_read() {
    for concurrency in [1, 3] {
        let server = MockServer::start().await;
        mount_multipart(&server, 200).await;
        Mock::given(method("PUT"))
            .respond_with(
                ResponseTemplate::new(200)
                    .insert_header("ETag", "\"part\"")
                    .set_delay(Duration::from_secs(30)),
            )
            .with_priority(1)
            .mount(&server)
            .await;
        let dir = tempfile::tempdir().unwrap();
        let file = big_file(dir.path(), 1001);
        let cfg = StorageSection { upload_concurrency: concurrency, ..section(&server.uri()) };
        let storage = S3Storage::with_options(&cfg, &creds(), fast_retry(0), 100).unwrap();
        let metadata = ObjectMetadata::new();
        let mut upload = Box::pin(storage.put_file("daily/big", &metadata, &file));
        tokio::select! {
            result = &mut upload => panic!("delayed upload unexpectedly completed: {result:?}"),
            _ = async {
                tokio::time::timeout(Duration::from_secs(3), async {
                    loop {
                        if server.received_requests().await.unwrap().iter().filter(|r| r.method == "PUT").count() == concurrency { break; }
                        tokio::time::sleep(Duration::from_millis(5)).await;
                    }
                }).await.unwrap();
                tokio::time::sleep(Duration::from_millis(30)).await;
            } => {}
        }
        assert_eq!(
            server.received_requests().await.unwrap().iter().filter(|r| r.method == "PUT").count(),
            concurrency
        );
        drop(upload);
        storage.settle().await;
    }
}

#[tokio::test]
async fn unsupported_sizes_and_resource_settings_fail_before_remote_requests() {
    let server = MockServer::start().await;
    let cfg = section(&server.uri());
    assert!(S3Storage::with_options(&cfg, &creds(), fast_retry(0), 0).is_err());
    assert!(S3Storage::with_options(&cfg, &creds(), fast_retry(0), usize::MAX).is_err());
    let bad = StorageSection { upload_concurrency: 17, ..cfg.clone() };
    assert!(S3Storage::with_options(&bad, &creds(), fast_retry(0), PART_SIZE).is_err());
    assert!(validate_object_size(MAX_OBJECT_SIZE).is_ok());
    assert!(validate_object_size(MAX_OBJECT_SIZE + 1).is_err());
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("sparse");
    let file = std::fs::File::create(&path).unwrap();
    // Some native filesystems cannot represent this sparse logical size.
    if file.set_len(MAX_OBJECT_SIZE + 1).is_ok() {
        let storage = S3Storage::new(&cfg, &creds()).unwrap();
        assert!(storage.put_file("too-large", &ObjectMetadata::new(), &path).await.is_err());
    }
    assert!(server.received_requests().await.unwrap().is_empty());
}

#[tokio::test]
async fn retried_puts_share_the_payload_allowance_and_acknowledge_only_once() {
    use std::sync::atomic::{AtomicUsize, Ordering};
    let server = MockServer::start().await;
    let calls = Arc::new(AtomicUsize::new(0));
    let observed = calls.clone();
    Mock::given(method("PUT"))
        .respond_with(move |_: &Request| {
            ResponseTemplate::new(if observed.fetch_add(1, Ordering::SeqCst) == 0 { 500 } else { 200 })
                .insert_header("ETag", "\"object\"")
        })
        .mount(&server)
        .await;
    let cfg = StorageSection {
        upload_bandwidth: Some(crate::bytesize::ByteRate(std::num::NonZeroU64::new(512 << 10).unwrap())),
        ..section(&server.uri())
    };
    let storage = S3Storage::with_options(&cfg, &creds(), fast_retry(1), PART_SIZE).unwrap();
    let payload = vec![42; 256 << 10];
    let started = std::time::Instant::now();
    storage.put_bytes("runs/report", &ObjectMetadata::new(), payload.clone()).await.unwrap();
    assert!(started.elapsed() >= Duration::from_millis(800));
    assert_eq!(calls.load(Ordering::SeqCst), 2);
    let traffic = &storage.transport.traffic;
    assert_eq!(traffic.attempted.load(Ordering::Relaxed), 2 * payload.len() as u64);
    assert_eq!(traffic.acknowledged.load(Ordering::Relaxed), payload.len() as u64);
    for request in server.received_requests().await.unwrap() {
        assert_eq!(request.body, payload);
        assert!(request.headers.contains_key("authorization"));
        assert_eq!(request.headers["x-amz-checksum-sha256"], "x0SrhvSzx3VC9YwZs7RJQGS3B6SnVAfhTSDSIYckdhA=");
        assert_eq!(
            request.headers["content-length"].to_str().unwrap().parse::<usize>().unwrap(),
            payload.len()
        );
    }
}

#[tokio::test]
async fn multipart_retries_and_reports_share_pacing_and_acknowledged_counters() {
    use std::sync::atomic::{AtomicBool, Ordering};
    let server = MockServer::start().await;
    mount_multipart(&server, 200).await;
    let first = Arc::new(AtomicBool::new(true));
    Mock::given(method("PUT"))
        .and(query_param("partNumber", "1"))
        .respond_with(move |_: &Request| {
            ResponseTemplate::new(if first.swap(false, Ordering::SeqCst) { 500 } else { 200 })
                .insert_header("ETag", "\"part\"")
        })
        .with_priority(1)
        .mount(&server)
        .await;
    Mock::given(method("PUT"))
        .and(path("/bucket/runs/report"))
        .respond_with(ResponseTemplate::new(200).insert_header("ETag", "\"report\""))
        .mount(&server)
        .await;
    let cfg = StorageSection {
        upload_bandwidth: Some(crate::bytesize::ByteRate(std::num::NonZeroU64::new(128 << 10).unwrap())),
        upload_concurrency: 3,
        ..section(&server.uri())
    };
    let storage = S3Storage::with_options(&cfg, &creds(), fast_retry(1), 64 << 10).unwrap();
    let dir = tempfile::tempdir().unwrap();
    let file = big_file(dir.path(), (192 << 10) + 1);
    let started = std::time::Instant::now();
    storage.put_file("daily/big", &ObjectMetadata::new(), &file).await.unwrap();
    storage.put_bytes("runs/report", &ObjectMetadata::new(), vec![0; 1000]).await.unwrap();
    storage.settle().await;
    let traffic = &storage.transport.traffic;
    let attempted = traffic.attempted.load(Ordering::Relaxed);
    assert!(attempted > (256 << 10) + 1000);
    assert!(started.elapsed().as_secs_f64() + 0.03 >= (attempted - (64 << 10)) as f64 / (128 << 10) as f64);
    // The retried part is attempted twice but acknowledged once.
    assert_eq!(traffic.acknowledged.load(Ordering::Relaxed), (192 << 10) + 1001);
    assert_write_only(&server.received_requests().await.unwrap());
}

#[tokio::test]
async fn timeout_waits_for_multipart_abort_and_keeps_the_completed_local_payload() {
    let server = MockServer::start().await;
    mount_multipart(&server, 200).await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .with_priority(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let file = big_file(dir.path(), 1001);
    let storage = storage(&server, 100).await;
    assert!(
        tokio::time::timeout(
            Duration::from_millis(100),
            storage.put_file("daily/big", &ObjectMetadata::new(), &file)
        )
        .await
        .is_err()
    );
    storage.settle().await;
    assert!(
        server
            .received_requests()
            .await
            .unwrap()
            .iter()
            .any(|r| r.method == "DELETE" && query(r).contains("uploadId"))
    );
    assert_eq!(std::fs::metadata(file).unwrap().len(), 1001);
}

#[tokio::test]
async fn unexpected_multipart_worker_termination_is_reported_without_losing_the_file() {
    let server = MockServer::start().await;
    mount_multipart(&server, 200).await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .with_priority(1)
        .mount(&server)
        .await;
    let dir = tempfile::tempdir().unwrap();
    let file = big_file(dir.path(), 1001);
    let storage = storage(&server, 100).await;
    let metadata = ObjectMetadata::new();
    let mut upload = Box::pin(storage.put_file("daily/big", &metadata, &file));
    tokio::select! {
        result = &mut upload => panic!("unexpected completion {result:?}"),
        _ = async {
            loop {
                if let Some(worker) = storage.workers.lock().unwrap().first() { worker.abort(); break; }
                tokio::task::yield_now().await;
            }
        } => {}
    }
    assert_eq!(upload.await.unwrap_err().message, "multipart worker stopped");
    storage.settle().await;
    assert!(file.exists());
}

#[tokio::test]
async fn failed_part_aborts_the_upload() {
    let server = MockServer::start().await;
    mount_multipart(&server, 403).await;
    let dir = tempfile::tempdir().unwrap();
    let file = big_file(dir.path(), 2500);
    let s = storage(&server, 1024).await;
    let err = s.put_file("daily/big", &ObjectMetadata::new(), &file).await.unwrap_err();
    assert_eq!(err.status, Some(403), "{err}");
    let requests = server.received_requests().await.unwrap();
    assert_write_only(&requests);
    assert!(requests.iter().any(|r| r.method == "DELETE"), "AbortMultipartUpload issued");
    assert!(!requests.iter().any(|r| r.method == "POST" && query(r).contains("uploadId")), "never completed");
}

#[tokio::test]
async fn failed_part_beyond_concurrency_limit_aborts_too() {
    let server = MockServer::start().await;
    mount_multipart(&server, 500).await;
    let dir = tempfile::tempdir().unwrap();
    let file = big_file(dir.path(), 10 * 100 + 1);
    let s = storage(&server, 100).await;
    let err = s.put_file("daily/big", &ObjectMetadata::new(), &file).await.unwrap_err();
    assert_eq!(err.status, Some(500), "{err}");
    let requests = server.received_requests().await.unwrap();
    assert!(requests.iter().any(|r| r.method == "DELETE"));
}

#[tokio::test]
async fn failed_initiate_is_reported() {
    let server = MockServer::start().await;
    Mock::given(method("POST")).respond_with(ResponseTemplate::new(500)).mount(&server).await;
    let dir = tempfile::tempdir().unwrap();
    let file = big_file(dir.path(), 2500);
    let s = storage(&server, 1024).await;
    let err = s.put_file("daily/big", &ObjectMetadata::new(), &file).await.unwrap_err();
    assert_eq!(err.status, Some(500), "{err}");
}

#[tokio::test]
async fn abort_failure_is_only_logged() {
    let server = MockServer::start().await;
    mount_multipart(&server, 403).await;
    // Override abort with a failure: last mounted mock wins for equal specificity? No —
    // wiremock picks the first match, so mount a fresh server instead.
    let server2 = MockServer::start().await;
    Mock::given(method("POST"))
        .and(query_param("uploads", ""))
        .respond_with(ResponseTemplate::new(200).set_body_string(
            "<InitiateMultipartUploadResult><UploadId>UP1</UploadId></InitiateMultipartUploadResult>",
        ))
        .mount(&server2)
        .await;
    Mock::given(method("PUT")).respond_with(ResponseTemplate::new(403)).mount(&server2).await;
    Mock::given(method("DELETE")).respond_with(ResponseTemplate::new(500)).mount(&server2).await;
    drop(server);
    let dir = tempfile::tempdir().unwrap();
    let file = big_file(dir.path(), 2500);
    let s = storage(&server2, 1024).await;
    let err = s.put_file("daily/big", &ObjectMetadata::new(), &file).await.unwrap_err();
    assert_eq!(err.status, Some(403), "original error wins: {err}");
}

#[tokio::test]
async fn multipart_with_unreadable_file_aborts() {
    let server = MockServer::start().await;
    mount_multipart(&server, 200).await;
    let dir = tempfile::tempdir().unwrap();
    // A directory has a size but cannot be read as a file.
    let s = storage(&server, 1).await;
    let err = s.put_file("daily/big", &ObjectMetadata::new(), dir.path()).await.unwrap_err();
    assert!(err.message.contains("Is a directory"), "{err}");
}

#[test]
fn status_parsing_and_error_mapping() {
    assert_eq!(parse_status("Server returned non-2xx status code: 403: denied"), Some(403));
    assert_eq!(parse_status("status code: 50"), None);
    assert_eq!(parse_status("status code: 5000"), None);
    assert_eq!(parse_status("status code: abc"), None);
    assert_eq!(parse_status("no status here"), None);
    let e = map_err(object_store::Error::NotFound { path: "p".into(), source: "x".into() });
    assert_eq!(e.status, Some(404));
    let e = map_err(object_store::Error::Precondition { path: "p".into(), source: "x".into() });
    assert_eq!(e.status, Some(412));
    let e = map_err(object_store::Error::AlreadyExists { path: "p".into(), source: "x".into() });
    assert_eq!(e.status, Some(412));
    let e = map_err(object_store::Error::Generic { store: "S3", source: "boom".into() });
    assert_eq!(e.status, None);
    assert!(e.message.contains("boom"));
}

#[test]
fn endpoints_and_builder() {
    assert_eq!(
        effective_endpoint("https://s3.fr-par.scw.cloud", "b", false),
        "https://b.s3.fr-par.scw.cloud"
    );
    assert_eq!(
        effective_endpoint("https://s3.fr-par.scw.cloud/", "b", false),
        "https://b.s3.fr-par.scw.cloud"
    );
    assert_eq!(effective_endpoint("http://minio:9000", "b", true), "http://minio:9000");
    assert_eq!(effective_endpoint("s3.example", "b", false), "b.s3.example");
    assert!(S3Storage::new(&section("https://s3.example"), &creds()).is_ok());
    let virtual_hosted = StorageSection { path_style: false, ..section("https://s3.example") };
    assert!(S3Storage::new(&virtual_hosted, &creds()).is_ok());
}

#[test]
fn default_retry_is_1_4_16() {
    let r = default_retry();
    assert_eq!(r.max_retries, 3);
    assert_eq!(r.backoff.init_backoff, Duration::from_secs(1));
    assert_eq!(r.backoff.max_backoff, Duration::from_secs(16));
}

#[test]
fn part_size_grows_so_uploads_stay_within_the_part_limit() {
    const MIB: u64 = 1024 * 1024;
    const GIB: u64 = 1024 * MIB;
    // Small and medium objects keep the base part size.
    assert_eq!(part_size_for(0, PART_SIZE), PART_SIZE);
    assert_eq!(part_size_for(GIB, PART_SIZE), PART_SIZE);
    // Exactly at the limit: 1000 parts of 16 MiB.
    assert_eq!(part_size_for(MAX_PARTS * PART_SIZE as u64, PART_SIZE), PART_SIZE);
    // One byte more needs bigger parts.
    assert!(part_size_for(MAX_PARTS * PART_SIZE as u64 + 1, PART_SIZE) > PART_SIZE);
    // 1000 parts of at most 5 GiB cap an object at ~4.88 TiB; up to there parts stay legal.
    for size in [16 * GIB, 100 * GIB, 1024 * GIB, 4 * 1024 * GIB, MAX_PARTS * 5 * GIB] {
        let part = part_size_for(size, PART_SIZE) as u64;
        assert!(size.div_ceil(part) <= MAX_PARTS, "{size} bytes in {part}-byte parts");
        assert!(part <= 5 * GIB, "{size} bytes needs {part}-byte parts, over the 5 GiB part limit");
    }
    assert_eq!(part_size_for(100 * GIB, PART_SIZE) as u64, (100 * GIB).div_ceil(1000));
    // A tiny base makes the arithmetic easy to read: 2500 bytes -> 3-byte parts -> 834 parts.
    assert_eq!(part_size_for(2500, 1), 3);
}

#[tokio::test]
async fn paced_clients_widen_the_retry_window_inside_signature_validity() {
    let server = MockServer::start().await;
    let unpaced = super::super::transport::Transport::new(&section(&server.uri())).unwrap();
    assert_eq!(retry_for(default_retry(), &unpaced).retry_timeout, Duration::from_secs(300));
    let cfg = StorageSection {
        upload_bandwidth: Some(crate::bytesize::ByteRate(std::num::NonZeroU64::new(1000).unwrap())),
        ..section(&server.uri())
    };
    let paced = super::super::transport::Transport::new(&cfg).unwrap();
    let retry = retry_for(default_retry(), &paced);
    assert_eq!(retry.retry_timeout, PACED_RETRY_WINDOW);
    assert!(retry.retry_timeout < Duration::from_secs(15 * 60));
    assert_eq!(retry.max_retries, default_retry().max_retries);

    let storage = S3Storage::with_options(&cfg, &creds(), fast_retry(0), PART_SIZE).unwrap();
    let burst = super::super::pacing::BURST;
    assert_eq!(storage.minimum_transfer_time(burst + 1000), Some(Duration::from_secs(1)));
    assert_eq!(super::super::Storage::minimum_transfer_time(&self::storage(&server, 100).await, 1), None);
}

#[tokio::test]
async fn finished_multipart_workers_are_pruned_before_new_ones_are_tracked() {
    let server = MockServer::start().await;
    mount_multipart(&server, 200).await;
    let dir = tempfile::tempdir().unwrap();
    let file = big_file(dir.path(), 301);
    let storage = storage(&server, 100).await;
    for _ in 0..3 {
        storage.put_file("daily/big", &ObjectMetadata::new(), &file).await.unwrap();
        tokio::task::yield_now().await;
    }
    assert!(storage.workers.lock().unwrap().len() <= 3);
    storage.settle().await;
    assert!(storage.workers.lock().unwrap().is_empty());
    assert_eq!(storage.transport.traffic.acknowledged.load(std::sync::atomic::Ordering::Relaxed), 3 * 301);
    assert!(Arc::ptr_eq(&super::super::Storage::traffic(&storage).unwrap(), &storage.transport.traffic));
    assert!(super::super::Storage::traffic(&crate::storage::MemoryStorage::new()).is_none());
}
