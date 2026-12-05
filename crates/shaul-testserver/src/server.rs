//! Test server implementation.

use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::Notify;
use tokio::task::JoinHandle;
use tokio_util::sync::CancellationToken;

use crate::content::pattern_range;
use crate::fault::Fault;
use crate::route::Route;

/// Builder for [`TestServer`].
pub struct TestServerBuilder {
    routes: Vec<Route>,
}

impl TestServerBuilder {
    /// Adds a route.
    #[must_use]
    pub fn route(mut self, route: Route) -> Self {
        self.routes.push(route);
        self
    }

    /// Adds a route serving deterministic content at `path`.
    #[must_use]
    pub fn file(self, path: impl Into<String>, len: u64) -> Self {
        self.route(Route::new(path, len))
    }

    /// Binds to an ephemeral loopback port and starts serving.
    pub async fn start(self) -> std::io::Result<TestServer> {
        TestServer::start_with(self.routes).await
    }
}

/// One request observed by the server.
#[derive(Clone, Debug)]
pub struct RequestRecord {
    /// Monotonic request id, starting at 1.
    pub id: u64,
    /// Zero-based connection id, assigned in accept order.
    pub connection: u64,
    /// Request method.
    pub method: String,
    /// Request path with the query string removed.
    pub path: String,
    /// Raw `Range` header, when present.
    pub range: Option<String>,
    /// Raw `If-Range` header, when present.
    pub if_range: Option<String>,
    /// Raw `Authorization` header, when present.
    pub authorization: Option<String>,
    /// Response status; 0 when the connection was reset without a response.
    pub status: u16,
    /// Body bytes actually written.
    pub bytes_sent: u64,
    /// Time between server start and the request line.
    pub started_at: Duration,
    /// Time spent handling the request.
    pub duration: Duration,
    /// Number of requests being served when this one started.
    pub concurrent: usize,
}

/// Snapshot of the server's request log.
#[derive(Clone, Debug, Default)]
pub struct ServerStats {
    /// Requests in completion order.
    pub requests: Vec<RequestRecord>,
    /// Maximum request concurrency observed.
    pub max_concurrent: usize,
}

/// An in-process HTTP/1.1 server with deterministic content and faults.
pub struct TestServer {
    address: SocketAddr,
    base_url: String,
    state: Arc<ServerState>,
    shutdown: CancellationToken,
    handle: Option<JoinHandle<()>>,
}

impl TestServer {
    /// Starts a server without any routes.
    pub async fn start() -> Self {
        Self::builder().start().await.expect("bind test server")
    }

    /// Starts building a server with routes.
    pub fn builder() -> TestServerBuilder {
        TestServerBuilder { routes: Vec::new() }
    }

    async fn start_with(routes: Vec<Route>) -> std::io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", 0)).await?;
        let address = listener.local_addr()?;
        let state = Arc::new(ServerState {
            routes: routes.into_iter().map(RouteState::new).collect(),
            started: Instant::now(),
            records: Mutex::new(Vec::new()),
            notify: Notify::new(),
            active: AtomicUsize::new(0),
            max_active: AtomicUsize::new(0),
            next_request: AtomicU64::new(0),
            next_connection: AtomicU64::new(0),
        });
        let shutdown = CancellationToken::new();
        let accept_state = Arc::clone(&state);
        let accept_token = shutdown.clone();
        let handle = tokio::spawn(async move {
            loop {
                let accepted = tokio::select! {
                    _ = accept_token.cancelled() => break,
                    result = listener.accept() => result,
                };
                let Ok((stream, _)) = accepted else {
                    continue;
                };
                let connection = accept_state.next_connection.fetch_add(1, Ordering::SeqCst);
                let state = Arc::clone(&accept_state);
                let token = accept_token.clone();
                tokio::spawn(async move {
                    serve_connection(stream, connection, state, token).await;
                });
            }
        });
        Ok(Self {
            address,
            base_url: format!("http://{address}"),
            state,
            shutdown,
            handle: Some(handle),
        })
    }

    /// Bound loopback address.
    pub fn address(&self) -> SocketAddr {
        self.address
    }

    /// Base URL, for example `http://127.0.0.1:1234`.
    pub fn base_url(&self) -> &str {
        &self.base_url
    }

    /// Joins `path` onto the base URL.
    pub fn url(&self, path: &str) -> String {
        format!("{}{}", self.base_url, path)
    }

    /// Returns a snapshot of the request log.
    pub fn stats(&self) -> ServerStats {
        ServerStats {
            requests: self
                .state
                .records
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
            max_concurrent: self.state.max_active.load(Ordering::SeqCst),
        }
    }

    /// Waits until at least `count` requests have been logged or `timeout`
    /// elapses, returning the records observed so far.
    pub async fn wait_for_requests(&self, count: usize, timeout: Duration) -> Vec<RequestRecord> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let notified = self.state.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
            let records = self.stats().requests;
            if records.len() >= count || timeout.is_zero() {
                return records;
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return records;
            }
            let _ = tokio::time::timeout(remaining, notified.as_mut()).await;
        }
    }

    /// Stops accepting connections and waits for the accept loop to exit.
    pub async fn shutdown(mut self) {
        self.shutdown.cancel();
        if let Some(handle) = self.handle.take() {
            let _ = handle.await;
        }
    }
}

impl Drop for TestServer {
    fn drop(&mut self) {
        self.shutdown.cancel();
        if let Some(handle) = self.handle.take() {
            handle.abort();
        }
    }
}

struct ServerState {
    routes: Vec<RouteState>,
    started: Instant,
    records: Mutex<Vec<RequestRecord>>,
    notify: Notify,
    active: AtomicUsize,
    max_active: AtomicUsize,
    next_request: AtomicU64,
    next_connection: AtomicU64,
}

struct RouteState {
    route: Route,
    faults: Mutex<Vec<FaultSlot>>,
}

impl RouteState {
    fn new(route: Route) -> Self {
        let faults = route
            .faults
            .iter()
            .cloned()
            .map(|fault| {
                let remaining = match &fault {
                    Fault::Status { count, .. }
                    | Fault::Truncate { count, .. }
                    | Fault::Delay { count, .. }
                    | Fault::Redirect { count, .. }
                    | Fault::Reset { count } => *count,
                    Fault::RequireHeader { .. }
                    | Fault::Throttle { .. }
                    | Fault::ThrottleConnection { .. } => usize::MAX,
                };
                FaultSlot { fault, remaining }
            })
            .collect();
        Self {
            route,
            faults: Mutex::new(faults),
        }
    }
}

struct FaultSlot {
    fault: Fault,
    remaining: usize,
}

#[derive(Default)]
struct FaultPlan {
    delay: Option<Duration>,
    throttle: Option<u64>,
    status: Option<(u16, Option<u64>)>,
    redirect: Option<String>,
    truncate: Option<u64>,
    reset: bool,
}

fn plan_faults(
    route: &RouteState,
    connection: u64,
    headers: &BTreeMap<String, String>,
) -> FaultPlan {
    let mut plan = FaultPlan::default();
    let mut slots = route
        .faults
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner());
    for slot in slots.iter_mut() {
        match slot.fault.clone() {
            Fault::Throttle { bytes_per_sec } => plan.throttle = Some(bytes_per_sec),
            Fault::ThrottleConnection {
                connection: target,
                bytes_per_sec,
            } => {
                if target == connection {
                    plan.throttle = Some(bytes_per_sec);
                }
            }
            Fault::Delay { millis, .. } => {
                if slot.remaining > 0 {
                    slot.remaining -= 1;
                    plan.delay = Some(Duration::from_millis(millis));
                }
            }
            Fault::RequireHeader { name, value } => {
                let matches = headers
                    .get(&name.to_ascii_lowercase())
                    .is_some_and(|seen| seen == &value);
                if !matches {
                    plan.status = Some((401, None));
                    break;
                }
            }
            Fault::Status {
                status,
                retry_after,
                ..
            } => {
                if slot.remaining > 0 {
                    slot.remaining -= 1;
                    plan.status = Some((status, retry_after));
                    break;
                }
            }
            Fault::Redirect { location, .. } => {
                if slot.remaining > 0 {
                    slot.remaining -= 1;
                    plan.redirect = Some(location);
                    break;
                }
            }
            Fault::Reset { .. } => {
                if slot.remaining > 0 {
                    slot.remaining -= 1;
                    plan.reset = true;
                    break;
                }
            }
            Fault::Truncate { after, .. } => {
                if slot.remaining > 0 {
                    slot.remaining -= 1;
                    plan.truncate = Some(after);
                }
            }
        }
    }
    plan
}

struct Request {
    method: String,
    path: String,
    headers: BTreeMap<String, String>,
    close: bool,
}

impl Request {
    fn parse(head: &str) -> Option<Self> {
        let mut lines = head.split("\r\n");
        let mut parts = lines.next()?.split_whitespace();
        let method = parts.next()?.to_ascii_uppercase();
        let target = parts.next()?;
        let path = target.split('?').next().unwrap_or(target).to_string();
        let mut headers = BTreeMap::new();
        for line in lines {
            if line.is_empty() {
                continue;
            }
            if let Some((name, value)) = line.split_once(':') {
                headers.insert(name.trim().to_ascii_lowercase(), value.trim().to_string());
            }
        }
        let close = headers
            .get("connection")
            .is_some_and(|value| value.eq_ignore_ascii_case("close"));
        Some(Self {
            method,
            path,
            headers,
            close,
        })
    }
}

async fn serve_connection(
    mut stream: TcpStream,
    connection: u64,
    state: Arc<ServerState>,
    shutdown: CancellationToken,
) {
    let mut buffer = Vec::new();
    loop {
        let Some(head) = read_head(&mut stream, &mut buffer, &shutdown).await else {
            break;
        };
        let Some(request) = Request::parse(&head) else {
            let _ = write_simple_response(&mut stream, 400, "Bad Request", &[]).await;
            break;
        };
        let keep_alive = handle_request(&state, connection, &request, &mut stream).await;
        if !keep_alive || request.close {
            break;
        }
    }
    let _ = stream.shutdown().await;
}

async fn read_head(
    stream: &mut TcpStream,
    buffer: &mut Vec<u8>,
    shutdown: &CancellationToken,
) -> Option<String> {
    loop {
        if let Some(position) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
            let head = String::from_utf8_lossy(&buffer[..position]).to_string();
            buffer.drain(..position + 4);
            return Some(head);
        }
        if buffer.len() > 64 * 1024 {
            return None;
        }
        let mut chunk = [0_u8; 8192];
        let read = tokio::select! {
            _ = shutdown.cancelled() => return None,
            result = stream.read(&mut chunk) => result.ok()?,
        };
        if read == 0 {
            return None;
        }
        buffer.extend_from_slice(&chunk[..read]);
    }
}

async fn handle_request(
    state: &ServerState,
    connection: u64,
    request: &Request,
    stream: &mut TcpStream,
) -> bool {
    let started_at = state.started.elapsed();
    let started = Instant::now();
    let concurrent = state.active.fetch_add(1, Ordering::SeqCst) + 1;
    state.max_active.fetch_max(concurrent, Ordering::SeqCst);
    let record = RequestRecord {
        id: state.next_request.fetch_add(1, Ordering::SeqCst) + 1,
        connection,
        method: request.method.clone(),
        path: request.path.clone(),
        range: request.headers.get("range").cloned(),
        if_range: request.headers.get("if-range").cloned(),
        authorization: request.headers.get("authorization").cloned(),
        status: 0,
        bytes_sent: 0,
        started_at,
        duration: Duration::ZERO,
        concurrent,
    };
    let (record, keep_alive) = serve(state, request, stream, record, started).await;
    state.active.fetch_sub(1, Ordering::SeqCst);
    state
        .records
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .push(record);
    state.notify.notify_waiters();
    keep_alive
}

async fn serve(
    state: &ServerState,
    request: &Request,
    stream: &mut TcpStream,
    mut record: RequestRecord,
    started: Instant,
) -> (RequestRecord, bool) {
    let Some(route) = state
        .routes
        .iter()
        .find(|route| route.route.path == request.path)
    else {
        record.status = 404;
        let _ = write_simple_response(stream, 404, "Not Found", &[]).await;
        record.duration = started.elapsed();
        return (record, true);
    };
    let plan = plan_faults(route, record.connection, &request.headers);
    if let Some(delay) = plan.delay {
        tokio::time::sleep(delay).await;
    }
    if plan.reset {
        record.duration = started.elapsed();
        return (record, false);
    }
    if let Some((status, retry_after)) = plan.status {
        record.status = status;
        let retry_after = retry_after
            .map(|seconds| format!("Retry-After: {seconds}\r\n"))
            .unwrap_or_default();
        let head = format!(
            "HTTP/1.1 {status} {}\r\nContent-Length: 0\r\n{retry_after}\r\n",
            reason(status)
        );
        let _ = stream.write_all(head.as_bytes()).await;
        record.duration = started.elapsed();
        return (record, true);
    }
    if let Some(location) = plan.redirect {
        record.status = 302;
        let head =
            format!("HTTP/1.1 302 Found\r\nLocation: {location}\r\nContent-Length: 0\r\n\r\n");
        let _ = stream.write_all(head.as_bytes()).await;
        record.duration = started.elapsed();
        return (record, true);
    }

    if let Some(digest) = &route.route.digest {
        let authorized = request
            .headers
            .get("authorization")
            .is_some_and(|value| value.to_ascii_lowercase().starts_with("digest "));
        if !authorized {
            record.status = 401;
            let head = format!(
                "HTTP/1.1 401 Unauthorized\r\nWWW-Authenticate: Digest realm=\"{}\", nonce=\"{}\", qop=\"auth\", algorithm=MD5, opaque=\"shaul-test\"\r\nContent-Length: 0\r\n\r\n",
                digest.realm, digest.nonce
            );
            let _ = stream.write_all(head.as_bytes()).await;
            record.duration = started.elapsed();
            return (record, true);
        }
    }

    let total = route.route.len;
    let mut status = 200_u16;
    let mut content_start = 0_u64;
    let mut content_end = total;
    let mut content_range = None;
    let mut unsatisfiable = false;
    if request.method != "HEAD"
        && route.route.range_support
        && let Some(range) = request.headers.get("range")
        && request
            .headers
            .get("if-range")
            .is_none_or(|candidate| if_range_allows(&route.route, candidate))
    {
        match parse_range(range, total) {
            Some(Ok((start, end_inclusive))) => {
                status = 206;
                content_start = start;
                content_end = end_inclusive + 1;
                content_range = Some(format!("bytes {start}-{end_inclusive}/{total}"));
            }
            Some(Err(())) => unsatisfiable = true,
            None => {}
        }
    }
    if unsatisfiable {
        record.status = 416;
        let head = format!(
            "HTTP/1.1 416 Range Not Satisfiable\r\nContent-Range: bytes */{total}\r\nContent-Length: 0\r\n\r\n"
        );
        let _ = stream.write_all(head.as_bytes()).await;
        record.duration = started.elapsed();
        return (record, true);
    }

    let body_len = content_end - content_start;
    let truncated = plan.truncate.is_some_and(|after| after < body_len);
    let content_type = route
        .route
        .content_type
        .as_deref()
        .unwrap_or("application/octet-stream");
    let mut head = format!(
        "HTTP/1.1 {status} {}\r\nContent-Length: {body_len}\r\nAccept-Ranges: bytes\r\nContent-Type: {content_type}\r\n",
        reason(status)
    );
    if let Some(tag) = route.route.strong_tag() {
        head.push_str(&format!("ETag: {tag}\r\n"));
    }
    if let Some(tag) = route.route.weak_tag() {
        head.push_str(&format!("ETag: {tag}\r\n"));
    }
    if let Some(last_modified) = &route.route.last_modified {
        head.push_str(&format!("Last-Modified: {last_modified}\r\n"));
    }
    if let Some(content_range) = &content_range {
        head.push_str(&format!("Content-Range: {content_range}\r\n"));
    }
    if request.close || truncated {
        head.push_str("Connection: close\r\n");
    }
    head.push_str("\r\n");
    if stream.write_all(head.as_bytes()).await.is_err() {
        record.status = status;
        record.duration = started.elapsed();
        return (record, false);
    }
    record.status = status;
    if request.method == "HEAD" {
        record.duration = started.elapsed();
        return (record, !request.close);
    }

    let limit = plan.truncate.unwrap_or(body_len).min(body_len);
    let written = write_body(
        stream,
        content_start,
        body_len,
        route.route.seed,
        route.route.body.as_deref(),
        plan.throttle,
        limit,
    )
    .await;
    record.bytes_sent = written;
    record.duration = started.elapsed();
    (record, !request.close && !truncated)
}

async fn write_body(
    stream: &mut TcpStream,
    start: u64,
    len: u64,
    seed: u8,
    body: Option<&[u8]>,
    throttle: Option<u64>,
    limit: u64,
) -> u64 {
    const CHUNK: u64 = 64 * 1024;
    let limit = limit.min(len);
    let mut offset = 0_u64;
    let mut deadline = Instant::now();
    while offset < limit {
        let size = CHUNK.min(limit - offset);
        if let Some(rate) = throttle.filter(|rate| *rate > 0) {
            deadline += Duration::from_secs_f64(size as f64 / rate as f64);
            tokio::time::sleep_until(deadline.into()).await;
        }
        let written = match body {
            Some(body) => {
                let begin = usize::try_from(start + offset).unwrap_or(body.len());
                let end = begin.saturating_add(usize::try_from(size).unwrap_or(0));
                stream.write_all(&body[begin..end.min(body.len())]).await
            }
            None => {
                let bytes = pattern_range(start + offset, size, seed);
                stream.write_all(&bytes).await
            }
        };
        if written.is_err() {
            return offset;
        }
        offset += size;
    }
    let _ = stream.flush().await;
    offset
}

async fn write_simple_response(
    stream: &mut TcpStream,
    status: u16,
    reason: &str,
    extra: &[(&str, &str)],
) -> std::io::Result<()> {
    let mut head = format!("HTTP/1.1 {status} {reason}\r\nContent-Length: 0\r\n");
    for (name, value) in extra {
        head.push_str(&format!("{name}: {value}\r\n"));
    }
    head.push_str("\r\n");
    stream.write_all(head.as_bytes()).await
}

fn if_range_allows(route: &Route, candidate: &str) -> bool {
    let candidate = candidate.trim();
    if let Some(tag) = route.strong_tag()
        && tag == candidate
    {
        return true;
    }
    route
        .last_modified
        .as_deref()
        .is_some_and(|seen| seen == candidate)
}

/// Parses a single `Range` header.
///
/// Returns `None` when the header is not a byte range this server understands
/// (the caller then serves the full body), `Some(Err(()))` when the range is
/// unsatisfiable, and `Some(Ok((start, end_inclusive)))` otherwise.
fn parse_range(value: &str, total: u64) -> Option<Result<(u64, u64), ()>> {
    let spec = value.trim().strip_prefix("bytes=")?;
    if spec.contains(',') || total == 0 {
        return Some(Err(()));
    }
    let (start, end) = spec.split_once('-')?;
    let (start, end) = (start.trim(), end.trim());
    if start.is_empty() {
        let suffix: u64 = end.parse().ok()?;
        if suffix == 0 {
            return Some(Err(()));
        }
        let start = total.saturating_sub(suffix);
        return Some(Ok((start, total - 1)));
    }
    let start: u64 = start.parse().ok()?;
    let end = if end.is_empty() {
        total.saturating_sub(1)
    } else {
        end.parse().ok()?
    };
    if start >= total || start > end {
        return Some(Err(()));
    }
    Some(Ok((start, end.min(total - 1))))
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        206 => "Partial Content",
        302 => "Found",
        400 => "Bad Request",
        401 => "Unauthorized",
        404 => "Not Found",
        416 => "Range Not Satisfiable",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Status",
    }
}
