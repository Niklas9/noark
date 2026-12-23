use super::*;
use crate::bytesize::ByteRate;
use std::num::NonZeroU64;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use wiremock::matchers::method;
use wiremock::{Mock, MockServer, ResponseTemplate};

fn config(endpoint: &str, rate: Option<u64>) -> crate::config::StorageSection {
    crate::config::StorageSection {
        endpoint: endpoint.into(),
        region: "r".into(),
        bucket: "b".into(),
        credentials_file: None,
        path_style: true,
        upload_concurrency: 4,
        upload_bandwidth: rate.map(|rate| ByteRate(NonZeroU64::new(rate).unwrap())),
    }
}

fn put(uri: &str, body: Vec<u8>) -> HttpRequest {
    http::Request::builder().method("PUT").uri(uri).body(body.into()).unwrap()
}

#[tokio::test]
async fn actual_http_body_consumption_is_paced_and_headers_are_preserved() {
    let server = MockServer::start().await;
    Mock::given(method("PUT")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
    let transport = Transport::new(&config(&server.uri(), Some(128 << 10))).unwrap();
    let bytes = vec![42; 128 << 10];
    let request = http::Request::builder()
        .method("PUT")
        .uri(server.uri())
        .header("authorization", "fixture-signature")
        .header("x-amz-checksum-sha256", "fixture-checksum")
        .header("content-length", bytes.len())
        .body(bytes.clone().into())
        .unwrap();
    let start = std::time::Instant::now();
    assert_eq!(transport.call(request).await.unwrap().status(), 200);
    assert!(start.elapsed() >= Duration::from_millis(450));
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests[0].body, bytes);
    assert_eq!(requests[0].headers["authorization"], "fixture-signature");
    assert_eq!(requests[0].headers["x-amz-checksum-sha256"], "fixture-checksum");
    assert_eq!(transport.traffic.attempted.load(Ordering::Relaxed), bytes.len() as u64);
}

#[tokio::test]
async fn streamed_bodies_declare_their_length_and_empty_bodies_stay_unstreamed() {
    let server = MockServer::start().await;
    Mock::given(method("PUT")).respond_with(ResponseTemplate::new(200)).mount(&server).await;
    let transport = Transport::new(&config(&server.uri(), None)).unwrap();
    transport.call(put(&server.uri(), vec![7; 3 * BURST as usize + 5])).await.unwrap();
    transport.call(put(&server.uri(), Vec::new())).await.unwrap();
    let requests = server.received_requests().await.unwrap();
    assert_eq!(requests[0].headers["content-length"], (3 * BURST + 5).to_string().as_str());
    assert!(!requests[0].headers.contains_key("transfer-encoding"));
    assert_eq!(requests[0].body.len(), 3 * BURST as usize + 5);
    assert!(requests[1].body.is_empty());
    assert!(!requests[1].headers.contains_key("transfer-encoding"));
    assert_eq!(transport.traffic.attempted.load(Ordering::Relaxed), 3 * BURST + 5);
}

#[tokio::test(start_paused = true)]
async fn paced_streams_split_frames_wait_for_credit_and_end_cleanly() {
    let frames = || {
        futures::stream::iter([
            Ok(Bytes::from(vec![1; BURST as usize + 10])),
            Ok(Bytes::new()),
            Ok(Bytes::from_static(b"xy")),
        ])
    };
    let traffic = Arc::new(Traffic::default());
    let chunks: Vec<Bytes> = paced(frames(), None, traffic.clone()).try_collect().await.unwrap();
    assert_eq!(chunks.iter().map(Bytes::len).collect::<Vec<_>>(), [BURST as usize, 10, 2]);
    assert_eq!(traffic.attempted.load(Ordering::Relaxed), BURST + 12);

    let limiter = Arc::new(Limiter::new(NonZeroU64::new(1000).unwrap()));
    let start = tokio::time::Instant::now();
    let slow: Vec<Bytes> =
        paced(frames(), Some(limiter), Arc::new(Traffic::default())).try_collect().await.unwrap();
    assert!(slow.iter().all(|chunk| chunk.len() <= 100));
    assert_eq!(slow.iter().map(Bytes::len).sum::<usize>(), BURST as usize + 12);
    // Only the 12 bytes above the initial burst credit had to be earned.
    assert!(start.elapsed() >= Duration::from_millis(12));

    let failing = futures::stream::iter(vec![
        Ok(Bytes::from_static(b"a")),
        Err(HttpError::new(HttpErrorKind::Request, std::io::Error::other("body"))),
    ]);
    let error = paced(failing, None, Arc::new(Traffic::default())).try_collect::<Vec<_>>().await.unwrap_err();
    assert_eq!(error.kind(), HttpErrorKind::Request);
}

#[test]
fn error_classes_match_the_object_store_retry_policy() {
    #[derive(Debug)]
    struct Wrapper(std::io::Error);
    impl std::fmt::Display for Wrapper {
        fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
            f.write_str("wrapped")
        }
    }
    impl Error for Wrapper {
        fn source(&self) -> Option<&(dyn Error + 'static)> {
            Some(&self.0)
        }
    }
    let io = |kind| Wrapper(std::io::Error::from(kind));
    assert_eq!(classify(true, true, true, None), HttpErrorKind::Timeout);
    assert_eq!(classify(false, true, true, None), HttpErrorKind::Connect);
    assert_eq!(classify(false, false, true, None), HttpErrorKind::Decode);
    assert_eq!(classify(false, false, false, None), HttpErrorKind::Unknown);
    for (kind, expected) in [
        (std::io::ErrorKind::TimedOut, HttpErrorKind::Timeout),
        (std::io::ErrorKind::ConnectionReset, HttpErrorKind::Interrupted),
        (std::io::ErrorKind::ConnectionAborted, HttpErrorKind::Interrupted),
        (std::io::ErrorKind::BrokenPipe, HttpErrorKind::Interrupted),
        (std::io::ErrorKind::UnexpectedEof, HttpErrorKind::Interrupted),
        (std::io::ErrorKind::PermissionDenied, HttpErrorKind::Unknown),
    ] {
        let error = io(kind);
        assert_eq!(classify(false, false, false, Some(&error)), expected, "{kind:?}");
    }
    // Flags win over the source chain, as in object_store.
    let reset = io(std::io::ErrorKind::ConnectionReset);
    assert_eq!(classify(false, true, false, Some(&reset)), HttpErrorKind::Connect);
}

/// One raw HTTP exchange: read the request head, then act like a broken server.
async fn broken_server(behaviour: &'static str) -> String {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut head = Vec::new();
        let mut byte = [0; 1];
        while !head.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).await.unwrap();
            head.push(byte[0]);
        }
        match behaviour {
            "close" => {
                // Read the whole request first so closing sends FIN, not RST.
                stream.read_exact(&mut byte).await.unwrap();
                drop(stream);
            }
            "garbage" => stream.write_all(b"NOT-HTTP\r\n\r\n").await.unwrap(),
            _ => {
                let mut body = [0; 1024];
                stream.read_exact(&mut body).await.unwrap();
                stream.set_zero_linger().unwrap();
                drop(stream);
            }
        }
    });
    format!("http://{address}/bucket/key")
}

#[tokio::test]
async fn real_transport_failures_get_the_retry_classes_object_store_uses() {
    let transport = Transport::new(&config("http://127.0.0.1", None)).unwrap();
    // No response at all: the request may not have been processed, retry is safe.
    let closed = transport.call(put(&broken_server("close").await, b"x".to_vec())).await.unwrap_err();
    assert_eq!(closed.kind(), HttpErrorKind::Request);
    // A malformed response is not retried.
    let garbage = transport.call(put(&broken_server("garbage").await, b"x".to_vec())).await.unwrap_err();
    assert_eq!(garbage.kind(), HttpErrorKind::Unknown);
    // A reset during the body is an interruption, retried only for idempotent requests.
    let reset = transport.call(put(&broken_server("reset").await, vec![0; 8 << 20])).await.unwrap_err();
    assert_eq!(reset.kind(), HttpErrorKind::Interrupted);
}

#[tokio::test]
async fn timeouts_scale_for_low_rates_and_https_only_is_enforced() {
    let unlimited = Transport::new(&config("https://example.invalid", None)).unwrap();
    assert_eq!(unlimited.request_timeout(1 << 30), Duration::from_secs(300));
    let limited = Transport::new(&config("https://example.invalid", Some(1))).unwrap();
    assert!(limited.request_timeout(16 << 20) > Duration::from_secs(3600));
    let error = unlimited
        .call(http::Request::builder().uri("http://127.0.0.1:1").body(Vec::new().into()).unwrap())
        .await
        .unwrap_err();
    assert_eq!(error.kind(), HttpErrorKind::Unknown);
    assert!(
        unlimited
            .call(http::Request::builder().uri("/relative").body(Vec::new().into()).unwrap())
            .await
            .is_err()
    );
    let plain = Transport::new(&config("http://127.0.0.1:1", None)).unwrap();
    assert_eq!(
        plain
            .call(http::Request::builder().uri("http://127.0.0.1:1").body(Vec::new().into()).unwrap())
            .await
            .unwrap_err()
            .kind(),
        HttpErrorKind::Connect
    );
}

#[tokio::test]
async fn request_timeouts_are_classified_as_timeouts() {
    let server = MockServer::start().await;
    Mock::given(method("PUT"))
        .respond_with(ResponseTemplate::new(200).set_delay(Duration::from_secs(30)))
        .mount(&server)
        .await;
    let mut transport = Transport::new(&config(&server.uri(), None)).unwrap();
    transport.base_timeout = Duration::from_millis(50);
    let error = transport.call(put(&server.uri(), b"x".to_vec())).await.unwrap_err();
    assert_eq!(error.kind(), HttpErrorKind::Timeout);
}

#[tokio::test]
async fn dns_answers_are_shuffled_and_resolver_failures_propagate() {
    let mut items = [1, 2, 3, 4];
    shuffle(&mut items, &|bytes| {
        bytes.fill(0);
        true
    });
    assert_eq!(items, [2, 3, 4, 1]);
    let mut items = [1, 2, 3];
    shuffle(&mut items, &|_| false);
    assert_eq!(items, [1, 2, 3]);
    let resolved: Vec<SocketAddr> =
        reqwest::dns::Resolve::resolve(&ShuffledDns, "localhost".parse().unwrap()).await.unwrap().collect();
    assert!(resolved.iter().any(|address| address.ip().is_loopback()));
    assert!(resolve("bad\0name").await.is_err());
    let failed = reqwest::dns::Resolve::resolve(&ShuffledDns, "bad\0name".parse().unwrap()).await;
    assert!(failed.is_err());
}

/// Named groups in a ClientHello's supported_groups extension, in preference order.
fn offered_groups(hello: &[u8]) -> Vec<u16> {
    let at = |i: usize| u16::from_be_bytes([hello[i], hello[i + 1]]);
    // Record header, handshake header, legacy version and random.
    let mut i = 5 + 4 + 2 + 32;
    i += 1 + hello[i] as usize; // session ID
    i += 2 + at(i) as usize; // cipher suites
    i += 1 + hello[i] as usize; // compression methods
    let end = i + 2 + at(i) as usize;
    i += 2;
    while i < end {
        if at(i) == 0x000a {
            return (0..at(i + 4) as usize / 2).map(|n| at(i + 6 + 2 * n)).collect();
        }
        i += 4 + at(i + 2) as usize;
    }
    Vec::new()
}

#[tokio::test]
async fn tls_offers_hybrid_post_quantum_key_exchange_first() {
    const X25519MLKEM768: u16 = 0x11ec;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let url = format!("https://127.0.0.1:{}/b/k", listener.local_addr().unwrap().port());
    let transport = Transport::new(&config(&url, None)).unwrap();
    let request = tokio::spawn(async move { transport.client.get(url).send().await });
    let (mut socket, _) = listener.accept().await.unwrap();
    let mut header = [0u8; 5];
    socket.read_exact(&mut header).await.unwrap();
    assert_eq!(header[0], 22, "a TLS handshake record");
    let mut hello = header.to_vec();
    hello.resize(5 + u16::from_be_bytes([header[3], header[4]]) as usize, 0);
    socket.read_exact(&mut hello[5..]).await.unwrap();
    drop(socket);
    request.abort();
    let groups = offered_groups(&hello);
    assert_eq!(groups.first(), Some(&X25519MLKEM768), "offered groups: {groups:04x?}");
    // Classical groups remain as a fallback for servers without ML-KEM.
    assert!(groups.contains(&0x001d), "X25519 fallback: {groups:04x?}");
}
