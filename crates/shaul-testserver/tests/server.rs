//! Behavioural tests for the deterministic HTTP test server.

use std::collections::BTreeMap;
use std::time::{Duration, Instant};

use shaul_testserver::{
    DashVod, Fault, FtpFile, FtpServer, HlsVod, Route, TestServer, pattern, pattern_range,
};
use tokio::io::{AsyncBufReadExt, AsyncReadExt, AsyncWriteExt, BufReader};
use tokio::net::TcpStream;

struct Response {
    status: u16,
    headers: BTreeMap<String, String>,
    body: Vec<u8>,
}

fn get(path: &str) -> String {
    format!("GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n\r\n")
}

fn get_with(path: &str, extra: &[(&str, &str)]) -> String {
    let mut request = format!("GET {path} HTTP/1.1\r\nHost: test\r\nConnection: close\r\n");
    for (name, value) in extra {
        request.push_str(&format!("{name}: {value}\r\n"));
    }
    request.push_str("\r\n");
    request
}

fn find_head_end(buffer: &[u8]) -> Option<usize> {
    buffer.windows(4).position(|window| window == b"\r\n\r\n")
}

async fn read_response(stream: &mut TcpStream) -> Response {
    let mut buffer = Vec::new();
    let head_end = loop {
        if let Some(position) = find_head_end(&buffer) {
            break position;
        }
        let mut chunk = [0_u8; 4096];
        let read = stream.read(&mut chunk).await.unwrap();
        assert!(read > 0, "connection closed before response headers");
        buffer.extend_from_slice(&chunk[..read]);
    };
    let head = String::from_utf8_lossy(&buffer[..head_end]).to_string();
    let mut lines = head.split("\r\n");
    let status = lines
        .next()
        .unwrap()
        .split_whitespace()
        .nth(1)
        .unwrap()
        .parse()
        .unwrap();
    let mut headers = BTreeMap::new();
    for line in lines {
        if let Some((name, value)) = line.split_once(':') {
            headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
        }
    }
    let length = headers
        .get("content-length")
        .map(|value| value.parse::<usize>().unwrap())
        .unwrap_or(0);
    let mut body = buffer[head_end + 4..].to_vec();
    while body.len() < length {
        let mut chunk = vec![0_u8; length - body.len()];
        match stream.read(&mut chunk).await {
            Ok(0) | Err(_) => break,
            Ok(read) => body.extend_from_slice(&chunk[..read]),
        }
    }
    Response {
        status,
        headers,
        body,
    }
}

async fn send(server: &TestServer, raw: &str) -> Response {
    let mut stream = TcpStream::connect(server.address()).await.unwrap();
    stream.write_all(raw.as_bytes()).await.unwrap();
    read_response(&mut stream).await
}

async fn send_on(stream: &mut TcpStream, raw: &str) -> Response {
    stream.write_all(raw.as_bytes()).await.unwrap();
    read_response(stream).await
}

#[tokio::test]
async fn serves_deterministic_content() {
    let server = TestServer::builder()
        .file("/file.bin", 100_000)
        .start()
        .await
        .unwrap();
    let response = send(&server, &get("/file.bin")).await;
    assert_eq!(response.status, 200);
    assert_eq!(
        response.headers.get("content-length").map(String::as_str),
        Some("100000")
    );
    assert_eq!(
        response.headers.get("accept-ranges").map(String::as_str),
        Some("bytes")
    );
    assert_eq!(response.body, pattern(100_000, 0));
    assert_eq!(
        server.url("/file.bin"),
        format!("http://{}/file.bin", server.address())
    );
    server.shutdown().await;
}

#[tokio::test]
async fn serves_byte_ranges() {
    let server = TestServer::builder()
        .file("/f", 4096)
        .start()
        .await
        .unwrap();
    let middle = send(&server, &get_with("/f", &[("Range", "bytes=10-19")])).await;
    assert_eq!(middle.status, 206);
    assert_eq!(middle.headers["content-range"], "bytes 10-19/4096");
    assert_eq!(middle.body, pattern_range(10, 10, 0));

    let tail = send(&server, &get_with("/f", &[("Range", "bytes=4000-")])).await;
    assert_eq!(tail.status, 206);
    assert_eq!(tail.body, pattern_range(4000, 96, 0));

    let suffix = send(&server, &get_with("/f", &[("Range", "bytes=-16")])).await;
    assert_eq!(suffix.status, 206);
    assert_eq!(suffix.body, pattern_range(4080, 16, 0));

    let unsatisfiable = send(&server, &get_with("/f", &[("Range", "bytes=4096-")])).await;
    assert_eq!(unsatisfiable.status, 416);
    assert_eq!(unsatisfiable.headers["content-range"], "bytes */4096");
    server.shutdown().await;
}

#[tokio::test]
async fn honors_if_range() {
    let server = TestServer::builder()
        .route(Route::new("/f", 1024).etag("\"v1\""))
        .start()
        .await
        .unwrap();
    let matching = send(
        &server,
        &get_with("/f", &[("Range", "bytes=0-9"), ("If-Range", "\"v1\"")]),
    )
    .await;
    assert_eq!(matching.status, 206);
    assert_eq!(matching.body, pattern_range(0, 10, 0));

    let stale = send(
        &server,
        &get_with("/f", &[("Range", "bytes=0-9"), ("If-Range", "\"v0\"")]),
    )
    .await;
    assert_eq!(stale.status, 200);
    assert_eq!(stale.body, pattern(1024, 0));

    let weak = TestServer::builder()
        .route(Route::new("/w", 1024).weak_etag("W/\"v1\""))
        .start()
        .await
        .unwrap();
    let weak_if_range = send(
        &weak,
        &get_with("/w", &[("Range", "bytes=0-9"), ("If-Range", "W/\"v1\"")]),
    )
    .await;
    assert_eq!(weak_if_range.status, 200);
    server.shutdown().await;
    weak.shutdown().await;
}

#[tokio::test]
async fn no_range_routes_ignore_range_headers() {
    let server = TestServer::builder()
        .route(Route::new("/f", 512).no_range())
        .start()
        .await
        .unwrap();
    let response = send(&server, &get_with("/f", &[("Range", "bytes=0-9")])).await;
    assert_eq!(response.status, 200);
    assert!(!response.headers.contains_key("content-range"));
    assert_eq!(response.body, pattern(512, 0));
    server.shutdown().await;
}

#[tokio::test]
async fn injects_counted_status_errors() {
    let server = TestServer::builder()
        .route(Route::new("/f", 1024).fault(Fault::Status {
            status: 503,
            count: 2,
            retry_after: Some(1),
        }))
        .start()
        .await
        .unwrap();
    for _ in 0..2 {
        let response = send(&server, &get("/f")).await;
        assert_eq!(response.status, 503);
        assert_eq!(response.headers["retry-after"], "1");
    }
    let ok = send(&server, &get("/f")).await;
    assert_eq!(ok.status, 200);
    assert_eq!(ok.body, pattern(1024, 0));

    let stats = server.stats();
    assert_eq!(stats.requests.len(), 3);
    assert_eq!(stats.requests[0].status, 503);
    assert_eq!(stats.requests[2].status, 200);
    assert_eq!(stats.requests[2].bytes_sent, 1024);
    assert_eq!(stats.requests[2].range, None);
    server.shutdown().await;
}

#[tokio::test]
async fn truncates_the_first_response() {
    let server = TestServer::builder()
        .route(Route::new("/f", 1024).fault(Fault::Truncate {
            after: 100,
            count: 1,
        }))
        .start()
        .await
        .unwrap();
    let truncated = send(&server, &get("/f")).await;
    assert_eq!(truncated.status, 200);
    assert_eq!(truncated.headers["content-length"], "1024");
    assert!(truncated.body.len() < 1024);
    assert_eq!(
        truncated.body,
        pattern_range(0, truncated.body.len() as u64, 0)
    );

    let complete = send(&server, &get("/f")).await;
    assert_eq!(complete.body, pattern(1024, 0));
    server.shutdown().await;
}

#[tokio::test]
async fn follows_redirects_configured_by_faults() {
    let server = TestServer::builder()
        .route(Route::new("/start", 64).fault(Fault::Redirect {
            location: "/target".to_string(),
            count: 1,
        }))
        .file("/target", 64)
        .start()
        .await
        .unwrap();
    let redirect = send(&server, &get("/start")).await;
    assert_eq!(redirect.status, 302);
    assert_eq!(redirect.headers["location"], "/target");
    let target = send(&server, &get("/target")).await;
    assert_eq!(target.status, 200);
    assert_eq!(target.body, pattern(64, 0));
    server.shutdown().await;
}

#[tokio::test]
async fn requires_configured_headers() {
    let server = TestServer::builder()
        .route(Route::new("/secure", 64).fault(Fault::RequireHeader {
            name: "Authorization".to_string(),
            value: "Bearer token".to_string(),
        }))
        .start()
        .await
        .unwrap();
    let rejected = send(&server, &get("/secure")).await;
    assert_eq!(rejected.status, 401);
    let accepted = send(
        &server,
        &get_with("/secure", &[("Authorization", "Bearer token")]),
    )
    .await;
    assert_eq!(accepted.status, 200);
    server.shutdown().await;
}

#[tokio::test]
async fn delays_the_configured_requests() {
    let server = TestServer::builder()
        .route(Route::new("/f", 64).fault(Fault::Delay {
            millis: 120,
            count: 1,
        }))
        .start()
        .await
        .unwrap();
    let started = Instant::now();
    let delayed = send(&server, &get("/f")).await;
    let elapsed = started.elapsed();
    assert_eq!(delayed.status, 200);
    assert!(
        elapsed >= Duration::from_millis(90),
        "a delayed response arrived after only {elapsed:?}"
    );
    let normal = send(&server, &get("/f")).await;
    assert_eq!(normal.body, pattern(64, 0));
    server.shutdown().await;
}

#[tokio::test]
async fn resets_the_configured_requests() {
    let server = TestServer::builder()
        .route(Route::new("/f", 64).fault(Fault::Reset { count: 1 }))
        .start()
        .await
        .unwrap();
    let mut stream = TcpStream::connect(server.address()).await.unwrap();
    stream.write_all(get("/f").as_bytes()).await.unwrap();
    let mut buffer = Vec::new();
    let _ = stream.read_to_end(&mut buffer).await;
    assert!(buffer.is_empty(), "a reset must not send a response");
    let records = server.wait_for_requests(1, Duration::from_secs(2)).await;
    assert_eq!(records.len(), 1);
    assert_eq!(records[0].status, 0);
    let retry = send(&server, &get("/f")).await;
    assert_eq!(retry.status, 200);
    server.shutdown().await;
}

#[tokio::test]
async fn throttles_only_the_selected_connection() {
    const LEN: u64 = 64 * 1024;
    let server = TestServer::builder()
        .route(Route::new("/f", LEN).fault(Fault::ThrottleConnection {
            connection: 0,
            bytes_per_sec: 128 * 1024,
        }))
        .start()
        .await
        .unwrap();
    let started = Instant::now();
    let first = send(&server, &get("/f")).await;
    let slow = started.elapsed();
    assert_eq!(first.body.len() as u64, LEN);
    assert!(
        slow >= Duration::from_millis(300),
        "connection 0 arrived after only {slow:?}"
    );
    let second_started = Instant::now();
    let second = send(&server, &get("/f")).await;
    assert_eq!(second.body.len() as u64, LEN);
    assert!(
        second_started.elapsed() < slow,
        "connection 1 must not be throttled"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn throttles_response_bodies() {
    let server = TestServer::builder()
        .route(Route::new("/slow", 128 * 1024).fault(Fault::Throttle {
            bytes_per_sec: 512 * 1024,
        }))
        .start()
        .await
        .unwrap();
    let started = Instant::now();
    let response = send(&server, &get("/slow")).await;
    let elapsed = started.elapsed();
    assert_eq!(response.body, pattern(128 * 1024, 0));
    assert!(
        elapsed >= Duration::from_millis(200),
        "128 KiB at 512 KiB/s took only {elapsed:?}"
    );
    server.shutdown().await;
}

#[tokio::test]
async fn serves_multiple_requests_over_one_connection() {
    let server = TestServer::builder()
        .file("/f", 4096)
        .start()
        .await
        .unwrap();
    let mut stream = TcpStream::connect(server.address()).await.unwrap();
    let request = "GET /f HTTP/1.1\r\nHost: test\r\n\r\n";
    let first = send_on(&mut stream, request).await;
    let second = send_on(&mut stream, request).await;
    assert_eq!(first.body, pattern(4096, 0));
    assert_eq!(second.body, pattern(4096, 0));
    let stats = server.stats();
    assert_eq!(stats.requests.len(), 2);
    assert_eq!(stats.requests[0].connection, stats.requests[1].connection);
    server.shutdown().await;
}

#[tokio::test]
async fn challenges_digest_then_accepts_credentials() {
    let server = TestServer::builder()
        .route(Route::new("/f", 64).require_digest("shaul", "nonce-1"))
        .start()
        .await
        .unwrap();
    let challenged = send(&server, &get("/f")).await;
    assert_eq!(challenged.status, 401);
    assert!(challenged.headers["www-authenticate"].starts_with("Digest "));
    assert!(challenged.headers["www-authenticate"].contains("realm=\"shaul\""));
    let authorized = send(
        &server,
        &get_with(
            "/f",
            &[("Authorization", "Digest username=\"u\", response=\"x\"")],
        ),
    )
    .await;
    assert_eq!(authorized.status, 200);
    assert_eq!(authorized.body, pattern(64, 0));

    let stats = server.stats();
    assert_eq!(stats.requests[0].status, 401);
    assert_eq!(stats.requests[0].authorization, None);
    assert!(
        stats.requests[1]
            .authorization
            .as_deref()
            .unwrap()
            .starts_with("Digest ")
    );
    server.shutdown().await;
}

#[tokio::test]
async fn records_ranges_and_waits_for_requests() {
    let server = TestServer::builder()
        .file("/f", 8192)
        .start()
        .await
        .unwrap();
    let address = server.address();
    let task = tokio::spawn(async move {
        for offset in 0..3 {
            let mut stream = TcpStream::connect(address).await.unwrap();
            let request = format!(
                "GET /f HTTP/1.1\r\nHost: test\r\nRange: bytes={offset}-{offset}\r\nConnection: close\r\n\r\n"
            );
            stream.write_all(request.as_bytes()).await.unwrap();
            let mut body = Vec::new();
            let _ = stream.read_to_end(&mut body).await;
        }
    });
    let records = server.wait_for_requests(3, Duration::from_secs(5)).await;
    assert_eq!(records.len(), 3);
    assert_eq!(records[0].range.as_deref(), Some("bytes=0-0"));
    assert_eq!(records[2].range.as_deref(), Some("bytes=2-2"));
    task.await.unwrap();
    server.shutdown().await;
}

#[tokio::test]
async fn serves_fixed_text_bodies_and_ranges() {
    let server = TestServer::builder()
        .route(
            Route::text("/manifest.mpd", "<MPD>fixture</MPD>").content_type("application/dash+xml"),
        )
        .start()
        .await
        .unwrap();

    let full = send(&server, &get("/manifest.mpd")).await;
    assert_eq!(full.status, 200);
    assert_eq!(full.body, b"<MPD>fixture</MPD>");
    assert_eq!(
        full.headers.get("content-type").map(String::as_str),
        Some("application/dash+xml")
    );

    let partial = send(
        &server,
        &get_with("/manifest.mpd", &[("Range", "bytes=1-4")]),
    )
    .await;
    assert_eq!(partial.status, 206);
    assert_eq!(partial.body, b"MPD>");
    server.shutdown().await;
}

#[tokio::test]
async fn hls_vod_fixture_serves_a_playlist_and_segments() {
    let fixture = HlsVod::new("/hls", 3, 100);
    let mut builder = TestServer::builder();
    for route in fixture.routes.iter().cloned() {
        builder = builder.route(route);
    }
    let server = builder.start().await.unwrap();

    let master = send(&server, &get(&fixture.path)).await;
    assert_eq!(master.status, 200);
    let master_text = String::from_utf8_lossy(&master.body);
    assert!(master_text.contains("media.m3u8"), "{master_text}");

    let media = send(&server, &get(&fixture.media_path())).await;
    let media_text = String::from_utf8_lossy(&media.body);
    assert!(media_text.contains("seg2.ts"), "{media_text}");
    assert!(media_text.contains("#EXT-X-ENDLIST"), "{media_text}");

    let segment = send(&server, &get(&fixture.segment_path(2))).await;
    assert_eq!(segment.status, 200);
    assert_eq!(segment.body, pattern_range(0, 100, 2));
    server.shutdown().await;
}

#[tokio::test]
async fn dash_vod_fixture_serves_a_manifest_and_segments() {
    let fixture = DashVod::new("/dash", 4, 128);
    let mut builder = TestServer::builder();
    for route in fixture.routes.iter().cloned() {
        builder = builder.route(route);
    }
    let server = builder.start().await.unwrap();

    let manifest = send(&server, &get(&fixture.path)).await;
    assert_eq!(manifest.status, 200);
    let manifest_text = String::from_utf8_lossy(&manifest.body);
    assert!(
        manifest_text.contains("media=\"seg$Number$.m4s\""),
        "{manifest_text}"
    );

    let init = send(&server, &get(&fixture.init_path())).await;
    assert_eq!(init.status, 200);
    assert_eq!(init.body.len() as u64, shaul_testserver::dash::INIT_LEN);

    let segment = send(&server, &get(&fixture.segment_path(3))).await;
    assert_eq!(segment.status, 200);
    assert_eq!(segment.body, pattern_range(0, 128, 3));
    server.shutdown().await;
}

async fn ftp_reply<R: AsyncBufReadExt + Unpin>(reader: &mut R) -> String {
    let mut reply = String::new();
    reader.read_line(&mut reply).await.unwrap();
    reply.trim_end().to_string()
}

async fn ftp_command<R, W>(reader: &mut R, write: &mut W, command: &str) -> String
where
    R: AsyncBufReadExt + Unpin,
    W: AsyncWriteExt + Unpin,
{
    write
        .write_all(format!("{command}\r\n").as_bytes())
        .await
        .unwrap();
    ftp_reply(reader).await
}

#[tokio::test]
async fn ftp_fixture_serves_rest_ranges() {
    let server = FtpServer::start(vec![FtpFile::new("/file.bin", 1000).seed(7)])
        .await
        .unwrap();
    let stream = TcpStream::connect(server.address()).await.unwrap();
    let (read, mut write) = stream.into_split();
    let mut reader = BufReader::new(read);

    assert!(ftp_reply(&mut reader).await.starts_with("220"));
    assert_eq!(
        ftp_command(&mut reader, &mut write, "USER anonymous").await,
        "331 password required"
    );
    assert_eq!(
        ftp_command(&mut reader, &mut write, "PASS test@example.com").await,
        "230 logged in"
    );
    assert_eq!(
        ftp_command(&mut reader, &mut write, "SIZE /file.bin").await,
        "213 1000"
    );

    let epsv = ftp_command(&mut reader, &mut write, "EPSV").await;
    let port: u16 = epsv
        .split("(|||")
        .nth(1)
        .and_then(|rest| rest.split('|').next())
        .expect("EPSV reply is malformed")
        .parse()
        .expect("EPSV port");
    assert_eq!(
        ftp_command(&mut reader, &mut write, "REST 100").await,
        "350 restart at 100"
    );

    write.write_all(b"RETR /file.bin\r\n").await.unwrap();
    assert_eq!(ftp_reply(&mut reader).await, "150 opening data connection");
    let mut data = TcpStream::connect(("127.0.0.1", port)).await.unwrap();
    let mut body = Vec::new();
    data.read_to_end(&mut body).await.unwrap();
    assert_eq!(body, pattern_range(100, 900, 7));
    assert_eq!(ftp_reply(&mut reader).await, "226 transfer complete");
    assert_eq!(
        ftp_command(&mut reader, &mut write, "QUIT").await,
        "221 goodbye"
    );
    server.shutdown().await;
}
