use super::*;
use wiremock::matchers::{header, method, path, query_param, query_param_is_missing};
use wiremock::{Mock, MockServer, Request, ResponseTemplate};

fn storage(endpoint: &str) -> crate::config::Storage {
    crate::config::Storage {
        endpoint: endpoint.into(),
        region: "us-east-1".into(),
        bucket: "backups".into(),
        path_style: true,
        credentials_file: None,
    }
}

fn creds() -> crate::credentials::Credentials {
    crate::credentials::Credentials {
        access_key_id: "reader".into(),
        secret_access_key: "secret".into(),
        session_token: Some("token".into()),
    }
}

fn fast() -> RetryConfig {
    RetryConfig {
        backoff: BackoffConfig {
            init_backoff: std::time::Duration::from_millis(1),
            max_backoff: std::time::Duration::from_millis(2),
            base: 2.0,
        },
        max_retries: 1,
        retry_timeout: std::time::Duration::from_secs(5),
    }
}

fn bucket(server: &MockServer, limit: usize) -> S3Bucket {
    S3Bucket::with_retry(&storage(&server.uri()), &creds(), fast(), limit).unwrap()
}

fn page(keys: &[&str], next: Option<&str>) -> String {
    let contents: String = keys
        .iter()
        .map(|key| {
            format!(
                "<Contents><Key>{key}</Key><LastModified>2026-10-15T03:15:42.000Z</LastModified>\
                 <ETag>&quot;e-{key}&quot;</ETag><Size>7</Size><StorageClass>STANDARD</StorageClass></Contents>"
            )
        })
        .collect();
    format!(
        "<?xml version=\"1.0\" encoding=\"UTF-8\"?><ListBucketResult><Name>backups</Name><Prefix>runs/app1/</Prefix>\
         <KeyCount>{}</KeyCount><MaxKeys>1000</MaxKeys><IsTruncated>{}</IsTruncated>{}{contents}</ListBucketResult>",
        keys.len(),
        next.is_some(),
        next.map(|token| format!("<NextContinuationToken>{token}</NextContinuationToken>"))
            .unwrap_or_default()
    )
}

/// Read-only means exactly this: list, HEAD and GET.
fn assert_read_only(requests: &[Request]) {
    for request in requests {
        assert!(matches!(request.method.as_str(), "GET" | "HEAD"), "{} {}", request.method, request.url);
    }
}

#[tokio::test]
async fn listings_follow_every_page_and_never_write() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backups"))
        .and(query_param("list-type", "2"))
        .and(query_param_is_missing("continuation-token"))
        .respond_with(
            ResponseTemplate::new(200)
                .set_body_string(page(&["runs/app1/a.json", "runs/app1/b.json"], Some("t2"))),
        )
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/backups"))
        .and(query_param("continuation-token", "t2"))
        .respond_with(ResponseTemplate::new(200).set_body_string(page(&["runs/app1/c.json"], None)))
        .mount(&server)
        .await;
    let listed = bucket(&server, MAX_LISTING).list("runs/app1/").await.unwrap();
    let keys: Vec<_> = listed.iter().map(|o| o.key.as_str()).collect();
    assert_eq!(keys, ["runs/app1/a.json", "runs/app1/b.json", "runs/app1/c.json"]);
    assert_eq!(listed[0].etag.as_deref(), Some("\"e-runs/app1/a.json\""));
    assert_eq!((listed[0].size, listed[0].last_modified), (7, "2026-10-15T03:15:42Z".parse().unwrap()));
    assert!(listed[0].metadata.is_empty() && listed[0].version.is_none());
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[0].url.query().unwrap().contains("prefix=runs%2Fapp1%2F"));
    assert!(requests[0].headers["authorization"].to_str().unwrap().contains("Credential=reader/"));
    assert_eq!(requests[0].headers["x-amz-security-token"], "token");
    assert_read_only(&requests);
    assert_eq!(bucket(&server, 2).list("runs/app1/").await, Err(ReadError::TooMany));
}

#[tokio::test]
async fn head_and_pinned_gets_carry_identity_and_metadata() {
    let server = MockServer::start().await;
    let headers = |template: ResponseTemplate| {
        template
            .insert_header("Content-Length", "5")
            .insert_header("Last-Modified", "Thu, 15 Oct 2026 03:15:42 GMT")
            .insert_header("ETag", "\"etag-1\"")
            .insert_header("x-amz-version-id", "v1")
            .insert_header("x-amz-meta-noark-sha256", "abc")
            .insert_header("Content-Type", "application/octet-stream")
    };
    Mock::given(method("HEAD"))
        .and(path("/backups/daily/app1/db/k.zst"))
        .respond_with(headers(ResponseTemplate::new(200)))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/backups/daily/app1/db/k.zst"))
        .and(query_param("versionId", "v1"))
        .respond_with(headers(ResponseTemplate::new(200)).set_body_bytes(b"bytes".to_vec()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/backups/daily/app1/db/k.zst"))
        .and(header("if-match", "\"etag-1\""))
        .and(query_param_is_missing("versionId"))
        .respond_with(headers(ResponseTemplate::new(200)).set_body_bytes(b"bytes".to_vec()))
        .mount(&server)
        .await;
    Mock::given(method("GET"))
        .and(path("/backups/daily/app1/db/k.zst"))
        .and(header("if-match", "\"stale\""))
        .respond_with(ResponseTemplate::new(412))
        .mount(&server)
        .await;
    let store = bucket(&server, MAX_LISTING);
    let info = store.head("daily/app1/db/k.zst").await.unwrap();
    assert_eq!((info.size, info.version.as_deref()), (5, Some("v1")));
    assert_eq!(info.metadata.get("noark-sha256").map(String::as_str), Some("abc"));
    assert_eq!(info.identity(), Identity { version: Some("v1".into()), etag: Some("\"etag-1\"".into()) });
    let collect = |stream: ByteStream| async move {
        stream
            .try_fold(Vec::new(), |mut all, chunk| async move {
                all.extend_from_slice(&chunk);
                Ok(all)
            })
            .await
    };
    let (_, body) =
        store.get("daily/app1/db/k.zst", &Identity { version: Some("v1".into()), etag: None }).await.unwrap();
    assert_eq!(collect(body).await.unwrap(), b"bytes");
    let (meta, body) = store
        .get("daily/app1/db/k.zst", &Identity { version: None, etag: Some("\"etag-1\"".into()) })
        .await
        .unwrap();
    assert_eq!(meta.metadata.len(), 1);
    assert_eq!(collect(body).await.unwrap(), b"bytes");
    let changed =
        store.get("daily/app1/db/k.zst", &Identity { version: None, etag: Some("\"stale\"".into()) }).await;
    assert_eq!(changed.err(), Some(ReadError::Changed));
    assert_read_only(&server.received_requests().await.unwrap());
}

#[tokio::test]
async fn failures_keep_categories_and_drop_remote_bodies() {
    let server = MockServer::start().await;
    for (key, status, body) in [
        ("denied", 403, "<Error><Code>AccessDenied</Code><Message>secret detail</Message></Error>"),
        ("archived", 403, "<Error><Code>InvalidObjectState</Code></Error>"),
        ("missing", 404, "<Error><Code>NoSuchKey</Code></Error>"),
        ("down", 503, ""),
        ("odd", 400, "<Error><Code>Weird</Code></Error>"),
    ] {
        Mock::given(path(format!("/backups/{key}")))
            .respond_with(ResponseTemplate::new(status).set_body_string(body))
            .mount(&server)
            .await;
    }
    Mock::given(method("GET"))
        .and(path("/backups"))
        .respond_with(ResponseTemplate::new(403).set_body_string("<Error><Code>AccessDenied</Code></Error>"))
        .mount(&server)
        .await;
    let store = bucket(&server, MAX_LISTING);
    let any = Identity::default();
    assert_eq!(store.get("denied", &any).await.err(), Some(ReadError::Forbidden));
    assert_eq!(store.get("archived", &any).await.err(), Some(ReadError::Archived));
    assert_eq!(store.get("missing", &any).await.err(), Some(ReadError::NotFound));
    assert_eq!(store.head("missing").await.err(), Some(ReadError::NotFound));
    assert_eq!(store.get("down", &any).await.err(), Some(ReadError::Unavailable));
    assert_eq!(store.get("odd", &any).await.err(), Some(ReadError::Unexpected));
    assert_eq!(store.list("runs/app1/").await, Err(ReadError::Forbidden));
    let closed = S3Bucket::with_retry(&storage("http://127.0.0.1:1"), &creds(), fast(), 10).unwrap();
    assert_eq!(closed.head("k").await.err(), Some(ReadError::Unavailable));
    for error in [
        ReadError::NotFound,
        ReadError::Forbidden,
        ReadError::Archived,
        ReadError::Changed,
        ReadError::Unavailable,
        ReadError::TooMany,
        ReadError::Unexpected,
    ] {
        assert!(!error.reason().contains(' ') && !error.to_string().contains("secret"));
    }
}

#[test]
fn endpoints_and_status_parsing() {
    assert_eq!(status("Client error with status code: 403 Forbidden"), Some(403));
    assert_eq!(status("status code: 40"), None);
    assert_eq!(status("no status"), None);
    let mut hosted = storage("https://s3.fr-par.scw.cloud/");
    hosted.path_style = false;
    assert!(S3Bucket::new(&hosted, &creds()).is_ok());
    let mut no_token = creds();
    no_token.session_token = None;
    assert!(S3Bucket::new(&storage("http://127.0.0.1:9"), &no_token).is_ok());
}

#[test]
fn identities_compare_stored_bytes() {
    let tag = |etag: &str| Identity { version: None, etag: Some(etag.into()) };
    let both =
        |version: &str, etag: &str| Identity { version: Some(version.into()), etag: Some(etag.into()) };
    assert!(tag("e").same_bytes(&both("v1", "e")));
    assert!(both("v1", "e").same_bytes(&both("v1", "e")));
    assert!(!both("v1", "e").same_bytes(&both("v2", "e")));
    assert!(!tag("e").same_bytes(&tag("f")));
    assert!(!Identity::default().same_bytes(&Identity::default()), "nothing known is not a match");
}

#[tokio::test]
async fn a_key_object_store_cannot_parse_names_the_problem_and_long_downloads_may_resume() {
    let server = MockServer::start().await;
    Mock::given(method("GET"))
        .and(path("/backups"))
        .respond_with(ResponseTemplate::new(200).set_body_string(page(&["runs/app1//x.json"], None)))
        .mount(&server)
        .await;
    let error = bucket(&server, MAX_LISTING).list("runs/app1/").await.unwrap_err();
    assert_eq!((error, error.reason()), (ReadError::InvalidKey, "listing_contains_invalid_key"));
    assert!(error.to_string().contains("bucket owner"));
    // Resumption of an interrupted download only happens inside the retry window.
    assert_eq!(default_retry().retry_timeout, std::time::Duration::from_secs(3600));
}

/// Named groups in a ClientHello's supported_groups extension, in preference order.
fn client_hello_groups(hello: &[u8]) -> Vec<u16> {
    let read = |at: usize| u16::from_be_bytes([hello[at], hello[at + 1]]);
    // Record header (5), handshake header (4), legacy version (2), random (32).
    let mut at = 43;
    at += 1 + hello[at] as usize; // legacy session ID
    at += 2 + read(at) as usize; // cipher suites
    at += 1 + hello[at] as usize; // compression methods
    let end = at + 2 + read(at) as usize;
    at += 2;
    while at < end {
        let (kind, length) = (read(at), read(at + 2) as usize);
        if kind == 0x000a {
            return hello[at + 6..at + 4 + length]
                .chunks(2)
                .map(|g| u16::from_be_bytes([g[0], g[1]]))
                .collect();
        }
        at += 4 + length;
    }
    Vec::new()
}

#[tokio::test]
async fn tls_prefers_hybrid_post_quantum_key_exchange() {
    use tokio::io::AsyncReadExt;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let endpoint = format!("https://127.0.0.1:{}", listener.local_addr().unwrap().port());
    let bucket = S3Bucket::with_retry(&storage(&endpoint), &creds(), RetryConfig::default(), 10).unwrap();
    let request = tokio::spawn(async move { bucket.list("").await });
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut record = vec![0u8; 5];
    socket.read_exact(&mut record).await.unwrap();
    assert_eq!(record[0], 0x16, "TLS handshake record");
    let length = u16::from_be_bytes([record[3], record[4]]) as usize;
    record.resize(5 + length, 0);
    socket.read_exact(&mut record[5..]).await.unwrap();
    drop(socket);
    request.abort();
    let groups = client_hello_groups(&record);
    // X25519MLKEM768 first; classical X25519 stays as the fallback.
    assert_eq!(groups.first(), Some(&0x11ec), "{groups:04x?}");
    assert!(groups.contains(&0x001d), "{groups:04x?}");
}
