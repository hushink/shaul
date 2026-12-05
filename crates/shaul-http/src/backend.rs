use std::collections::{BTreeMap, HashMap};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use async_trait::async_trait;
use base64::Engine;
use futures_util::StreamExt;
use reqwest::header::{
    ACCEPT_ENCODING, AUTHORIZATION, HeaderMap, HeaderName, HeaderValue, LOCATION,
};
use reqwest::redirect::Policy;
use reqwest::{Client, Method, Response, StatusCode};
use shaul_core::{
    BackendCapabilities, ByteRange, Checksum, ChecksumAlgorithm, ConfigCell, ContentCache,
    CoreConfig, DownloadBackend, DownloadOutcome, DownloadRequest, Error, EventKind, EventSink,
    FileOutcome, FileResume, Header, ProxySetting, ResolvedOptions, Resource, ResourceFile,
    ResourceKind, Result, ResumeCheckpoint, TaskControl, TaskId, TaskResume, Telemetry, Validator,
    VerifyMode, completed_bytes, merge_ranges, metrics, missing_ranges, part_path,
    sanitize_file_name,
};
use tokio::io::{AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::sync::Mutex;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::budget::{ConnectionBudget, ConnectionPermit};
use crate::digest::{Challenge, DigestAuth};
use crate::filename::parse_content_disposition;
use crate::rate::{RateLimiter, RateLimiters};
use crate::work::{Piece, SegmentTable, SliceSizer, Work};

const MAX_REDIRECTS: usize = 10;
/// Data carried by the probe request of a fresh download. The response body is
/// persisted as the first slice instead of being thrown away.
const PROBE_DATA_BYTES: u64 = 64 * 1024;

const CAPTURE_HEADERS: &[&str] = &[
    "content-disposition",
    "etag",
    "last-modified",
    "content-length",
    "accept-ranges",
    "content-range",
    "digest",
    "content-md5",
    "x-linked-etag",
    "x-linked-size",
    "x-repo-commit",
    "x-xet-hash",
    "x-xet-token-expiration",
    "x-xet-refresh-route",
    "x-error-code",
];

const RESERVED_HEADERS: &[&str] = &[
    "range",
    "if-range",
    "host",
    "content-length",
    "accept-encoding",
    "connection",
    "transfer-encoding",
];

type TaskRates = Arc<StdMutex<HashMap<TaskId, (u64, Arc<RateLimiter>)>>>;

/// Segmented, resumable HTTP/HTTPS download backend.
#[derive(Clone)]
pub struct HttpBackend {
    config: ConfigCell<CoreConfig>,
    runtime: Arc<RwLock<Arc<HttpRuntime>>>,
}

struct HttpRuntime {
    generation: u64,
    client: Client,
    budget: Arc<ConnectionBudget>,
    global_rate: Option<Arc<RateLimiter>>,
    per_host_rate: Option<u64>,
    host_rates: StdMutex<HashMap<String, Arc<RateLimiter>>>,
    task_rates: TaskRates,
    active_connections: Arc<AtomicU64>,
    digest: StdMutex<HashMap<String, Arc<DigestAuth>>>,
}

impl HttpRuntime {
    fn build(config: &CoreConfig, generation: u64) -> Result<Self> {
        // Bulk file transfers use HTTP/1.1. Some CDNs (notably the Hugging
        // Face mirror -> Xet CAS bridge path) throttle many range requests
        // multiplexed on one HTTP/2 connection; HTTP/1.1 gives each segment
        // its own connection and is substantially faster there.
        let mut builder = Client::builder()
            .redirect(Policy::none())
            .http1_only()
            .connect_timeout(Duration::from_secs(
                config.network.connect_timeout_secs.max(1),
            ))
            .pool_max_idle_per_host(config.download.per_host.max(1))
            .user_agent(config.network.user_agent.clone());
        if let Some(proxy) = proxy_from_config(config)? {
            builder = builder.proxy(proxy);
        } else if matches!(config.proxy_setting(), ProxySetting::Disabled) {
            builder = builder.no_proxy();
        }
        builder = crate::configure_tls(builder, config)?;
        let client = builder
            .build()
            .map_err(|error| Error::Backend(format!("failed to build HTTP client: {error}")))?;
        Ok(Self {
            generation,
            client,
            budget: Arc::new(ConnectionBudget::new(
                config.download.global,
                config.download.per_host_active,
            )),
            global_rate: config
                .download
                .rate_limit
                .filter(|value| *value > 0)
                .map(|rate| Arc::new(RateLimiter::new(rate))),
            per_host_rate: config
                .download
                .per_host_rate_limit
                .filter(|value| *value > 0),
            host_rates: StdMutex::new(HashMap::new()),
            task_rates: Arc::new(StdMutex::new(HashMap::new())),
            active_connections: Arc::new(AtomicU64::new(0)),
            digest: StdMutex::new(HashMap::new()),
        })
    }

    fn store_digest(&self, url: &Url, auth: Arc<DigestAuth>) {
        let Some(key) = digest_key(url, auth.username()) else {
            return;
        };
        self.digest
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(key, auth);
    }

    fn digest_authorization(
        &self,
        url: &Url,
        method: &Method,
        request: &shaul_core::RequestOptions,
    ) -> Option<String> {
        let username = match &request.auth {
            Some(shaul_core::Auth::Basic { username, .. }) => {
                shaul_core::expand_env(username).ok()?
            }
            _ => return None,
        };
        let key = digest_key(url, &username)?;
        let auth = self
            .digest
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&key)
            .cloned()?;
        if auth.username() != username {
            return None;
        }
        Some(auth.authorization(method, &digest_uri(url)))
    }
}

fn digest_auth_for(request: &DownloadRequest, response: &Response) -> Option<Arc<DigestAuth>> {
    let (username, password) = match &request.options.request.auth {
        Some(shaul_core::Auth::Basic { username, password }) => (
            shaul_core::expand_env(username).ok()?,
            shaul_core::expand_env(password).ok()?,
        ),
        _ => return None,
    };
    let challenge = Challenge::from_headers(response.headers())?;
    Some(Arc::new(DigestAuth::new(challenge, username, password)))
}

fn digest_key(url: &Url, username: &str) -> Option<String> {
    let host = url.host_str()?;
    Some(format!(
        "{}:{}|{username}",
        host,
        url.port_or_known_default().unwrap_or_default()
    ))
}

fn digest_uri(url: &Url) -> String {
    let mut uri = url.path().to_string();
    if let Some(query) = url.query() {
        uri.push('?');
        uri.push_str(query);
    }
    uri
}

impl HttpBackend {
    /// Build a backend using the connection, proxy and user-agent settings
    /// from `config`.
    pub fn new(config: &CoreConfig) -> Result<Self> {
        Self::with_config_cell(ConfigCell::new(config.clone()))
    }

    /// Build a backend that follows `config` as it is updated at run time.
    pub fn with_config_cell(config: ConfigCell<CoreConfig>) -> Result<Self> {
        let snapshot = config.load();
        let runtime = HttpRuntime::build(&snapshot.value, snapshot.generation)?;
        Ok(Self {
            config,
            runtime: Arc::new(RwLock::new(Arc::new(runtime))),
        })
    }

    fn runtime(&self) -> Result<Arc<HttpRuntime>> {
        let snapshot = self.config.load();
        {
            let current = self
                .runtime
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if current.generation == snapshot.generation {
                return Ok(Arc::clone(&current));
            }
        }
        let rebuilt = Arc::new(HttpRuntime::build(&snapshot.value, snapshot.generation)?);
        let mut guard = self
            .runtime
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if guard.generation >= rebuilt.generation {
            return Ok(Arc::clone(&guard));
        }
        *guard = Arc::clone(&rebuilt);
        Ok(rebuilt)
    }

    fn request_rate(&self, request: &DownloadRequest, host: &str) -> Result<RateLimiters> {
        let runtime = self.runtime()?;
        let task = if let Some(control) = request.events.control(request.task_id) {
            let mut rates = runtime
                .task_rates
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            Some(match rates.get(&request.task_id) {
                Some((0, limiter)) => limiter.clone(),
                _ => {
                    let limiter = Arc::new(RateLimiter::shared(control.rate_limit_shared()));
                    rates.insert(request.task_id, (0, limiter.clone()));
                    limiter
                }
            })
        } else {
            request
                .options
                .task_rate_limit
                .filter(|value| *value > 0)
                .map(|rate| {
                    let mut rates = runtime
                        .task_rates
                        .lock()
                        .unwrap_or_else(|poisoned| poisoned.into_inner());
                    if let Some((existing, limiter)) = rates.get(&request.task_id)
                        && *existing == rate
                    {
                        return limiter.clone();
                    }
                    let limiter = Arc::new(RateLimiter::new(rate));
                    rates.insert(request.task_id, (rate, limiter.clone()));
                    limiter
                })
        };
        let host = runtime.per_host_rate.map(|rate| {
            let mut rates = runtime
                .host_rates
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            rates
                .entry(host.to_string())
                .or_insert_with(|| Arc::new(RateLimiter::new(rate)))
                .clone()
        });
        Ok(RateLimiters::new(runtime.global_rate.clone(), host, task))
    }

    /// Download one resource file, sharing the caller's task resume. This is
    /// public so protocol-specific backends (Hub) can reuse the segmented,
    /// resumable HTTP transfer without duplicating it.
    pub async fn download_file(
        &self,
        request: &DownloadRequest,
        file: &ResourceFile,
        task_resume: &mut TaskResume,
    ) -> Result<FileOutcome> {
        let _ = configured_method(&request.options.request)?;
        let checksum = request
            .options
            .checksum
            .clone()
            .or_else(|| file.checksum.clone());
        let single_shot = !request.options.request.is_replay_safe();
        // A completed manifest whose output still exists needs no network
        // round trip at all, including for replay-safe GET requests.
        if let Some(outcome) = self.completed_outcome(request, file, task_resume).await? {
            return Ok(outcome);
        }
        if single_shot && !request.options.mirrors.is_empty() {
            warning(
                request,
                "mirror fallback is disabled for non-GET or body-bearing requests".to_string(),
            );
        }
        let mut reference: Option<Validator> = None;
        let mut last_error: Option<Error> = None;
        let mut urls = vec![file.url.clone()];
        for mirror in &request.options.mirrors {
            if single_shot {
                break;
            }
            if !matches!(mirror.scheme(), "http" | "https") {
                warning(
                    request,
                    format!("ignoring non-HTTP mirror URL: {}", redacted_url(mirror)),
                );
                continue;
            }
            if !urls.contains(mirror) {
                urls.push(mirror.clone());
            }
        }

        for (index, url) in urls.iter().enumerate() {
            let mut candidate = file.clone();
            candidate.url = url.clone();
            let mirror_request;
            let request = if request.options.request.allow_cross_origin_auth
                || url.origin() == file.url.origin()
            {
                request
            } else {
                // A mirror on another origin must not receive the primary
                // URL's credentials or credential-bearing file headers.
                candidate
                    .headers
                    .retain(|header| shaul_core::is_cross_origin_safe_header(&header.name));
                mirror_request = {
                    let mut filtered = request.clone();
                    filtered.options.request = request.options.request.for_origin(&file.url, url);
                    filtered
                };
                &mirror_request
            };
            let prefetch = request.options.connections > 1
                && (!request.options.resume
                    || task_resume
                        .files
                        .get(candidate.url.as_str())
                        .is_none_or(|stored| stored.completed.is_empty()));
            let probe = match self.probe(request, &candidate, prefetch).await {
                Ok(probe) => probe,
                Err(error) if error.is_cancelled() => return Err(error),
                Err(error) => {
                    warning(
                        request,
                        format!("download URL {} failed: {error}", redacted_url(url)),
                    );
                    last_error = Some(error);
                    continue;
                }
            };
            let validator = probe.validator();
            if let Some(reference) = &reference {
                if !mirror_compatible(reference, &validator, checksum.is_some()) {
                    let url = redacted_url(url);
                    warning(
                        request,
                        format!("mirror {url} is incompatible with the primary response"),
                    );
                    last_error = Some(Error::Backend(format!(
                        "mirror {url} is incompatible with the primary response"
                    )));
                    continue;
                }
            } else {
                reference = Some(validator.clone());
            }
            if index > 0 {
                warning(
                    request,
                    format!("falling back to mirror {}", redacted_url(url)),
                );
            }
            match self
                .download_file_with_probe(request, &candidate, task_resume, probe)
                .await
            {
                Ok(outcome) => return Ok(outcome),
                Err(error) if error.is_cancelled() => return Err(error),
                Err(error) => {
                    warning(
                        request,
                        format!("download URL {} failed: {error}", redacted_url(url)),
                    );
                    last_error = Some(error);
                }
            }
        }
        Err(last_error
            .unwrap_or_else(|| Error::Backend("no HTTP download URL was available".to_string())))
    }

    /// Downloads one media segment or initialization map as a single request.
    ///
    /// Unlike [`download_file`](Self::download_file), a whole-object segment
    /// is fetched without the `Range: bytes=0-0` probe, saving one round trip
    /// per segment. Ranged segments reuse [`download_range`](Self::download_range).
    /// Progress events are emitted on `events`, not per file.
    #[allow(clippy::too_many_arguments)]
    pub async fn download_segment(
        &self,
        request: &DownloadRequest,
        options: &ResolvedOptions,
        url: &Url,
        destination: &Path,
        file_name: &str,
        range: Option<ByteRange>,
        events: &EventSink,
    ) -> Result<u64> {
        let file = ResourceFile {
            path: file_name.to_string(),
            url: url.clone(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: BTreeMap::new(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Http,
            name: file_name.to_string(),
            files: vec![file.clone()],
            request: options.request.clone(),
            checksum: None,
            revision: None,
            metadata: BTreeMap::new(),
        };
        let mut segment_options = options.clone();
        segment_options.output = None;
        segment_options.connections = 1;
        segment_options.file_jobs = 1;
        segment_options.checksum = None;
        segment_options.verify = VerifyMode::Disabled;
        segment_options.extract = false;
        segment_options.content_cache = false;
        segment_options.mirrors.clear();
        segment_options.resume = false;
        segment_options.overwrite = true;
        segment_options.rename_on_conflict = false;
        segment_options.request.method = None;
        segment_options.request.body = None;
        let segment_request = DownloadRequest {
            task_id: request.task_id,
            resource,
            destination: destination.to_path_buf(),
            options: segment_options,
            resume: None,
            cancel: request.cancel.clone(),
            events: events.clone(),
            checkpoint: request.checkpoint.clone(),
        };
        let target = destination.join(file_name);
        match range {
            Some(range) => {
                self.download_range(&segment_request, &file, range, &target)
                    .await
            }
            None => self.download_whole(&segment_request, &file, &target).await,
        }
    }

    /// Download exactly `range` from `file` into `destination`, replacing it.
    ///
    /// The request uses the caller's headers, authentication, proxy, retry,
    /// timeout and rate-limit settings. Only `GET` without a request body is
    /// supported. A server that ignores `Range` and returns the full body is
    /// handled by discarding the prefix and stopping after the requested
    /// length. Progress events are not emitted; callers should report
    /// aggregate progress.
    pub async fn download_range(
        &self,
        request: &DownloadRequest,
        file: &ResourceFile,
        range: ByteRange,
        destination: &Path,
    ) -> Result<u64> {
        if range.is_empty() {
            return Err(Error::Backend("empty byte range".to_string()));
        }
        let method = configured_method(&request.options.request)?;
        if method != Method::GET || request.options.request.body.is_some() {
            return Err(Error::Config(
                "range downloads require GET without a request body".to_string(),
            ));
        }
        let range_header = format!("bytes={}-{}", range.start, range.end - 1);
        let rate = self.request_rate(request, file.url.host_str().unwrap_or_default())?;
        let mut attempt = 0u32;
        loop {
            if request.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let headers =
                build_headers(&request.options, &file.headers, Some(&range_header), None)?;
            let sent = self
                .send_follow(
                    &file.url,
                    &headers,
                    &request.options,
                    &request.cancel,
                    &request.events,
                )
                .await;
            let (response, captured, _, permit) = match sent {
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(error) => {
                    if attempt >= request.options.retries {
                        return Err(error);
                    }
                    retry_event(request, file, attempt + 1, error.to_string());
                    sleep_or_cancel(backoff(attempt), &request.cancel).await?;
                    attempt += 1;
                    continue;
                }
                Ok(response) => response,
            };
            let status = response.status();
            let retry_after = retry_after(response.headers());
            if status.is_server_error()
                || status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
            {
                permit.failed();
                drop(response);
                if attempt >= request.options.retries {
                    return Err(http_error(status, &captured));
                }
                retry_event(request, file, attempt + 1, format!("HTTP {status}"));
                sleep_or_cancel(
                    retry_after.unwrap_or_else(|| backoff(attempt)),
                    &request.cancel,
                )
                .await?;
                attempt += 1;
                continue;
            }
            if status == StatusCode::RANGE_NOT_SATISFIABLE {
                return Err(Error::Backend(format!(
                    "range {range_header} is not satisfiable"
                )));
            }
            let content_range = captured
                .get("content-range")
                .and_then(|value| parse_content_range(value));
            let partial = status == StatusCode::PARTIAL_CONTENT
                || (status == StatusCode::OK && content_range.is_some());
            let mut skip = 0u64;
            if partial {
                let Some((start, end, _)) = content_range else {
                    return Err(Error::Backend(
                        "ranged response is missing a valid Content-Range".to_string(),
                    ));
                };
                if start != range.start || end + 1 != range.end {
                    return Err(Error::Backend(format!(
                        "server returned range {start}-{end}, expected {}-{}",
                        range.start,
                        range.end - 1
                    )));
                }
            } else if status == StatusCode::OK {
                // Some servers ignore Range and return the full object. Skip
                // the prefix and stop after the requested length.
                skip = range.start;
            } else {
                return Err(http_error(status, &captured));
            }

            ensure_parent(destination).await?;
            let part = part_path(destination);
            remove_if_exists(&part).await?;
            let mut output = tokio::fs::File::create(&part).await?;
            let mut stream = response.bytes_stream();
            let mut written = 0u64;
            let mut skipped = 0u64;
            let limit = range.len();
            let mut retry_message: Option<String> = None;
            loop {
                let next = tokio::select! {
                    _ = request.cancel.cancelled() => return Err(Error::Cancelled),
                    next = tokio::time::timeout(request.options.timeout, stream.next()) => next,
                };
                match next {
                    Ok(Some(Ok(chunk))) => {
                        rate.throttle(chunk.len() as u64, &request.cancel).await?;
                        let mut bytes = chunk.as_ref();
                        if skipped < skip {
                            let drop = (skip - skipped).min(bytes.len() as u64) as usize;
                            skipped += drop as u64;
                            bytes = &bytes[drop..];
                            if bytes.is_empty() {
                                continue;
                            }
                        }
                        let remaining = limit - written;
                        let take = (bytes.len() as u64).min(remaining) as usize;
                        if take > 0 {
                            output.write_all(&bytes[..take]).await?;
                            written += take as u64;
                        }
                        if written == limit {
                            break;
                        }
                    }
                    Ok(Some(Err(error))) => {
                        retry_message = Some(format!("stream error: {error}"));
                        break;
                    }
                    Ok(None) => {
                        if written == limit {
                            break;
                        }
                        retry_message =
                            Some(format!("short ranged response: {written} of {limit} bytes"));
                        break;
                    }
                    Err(_) => {
                        retry_message = Some("read timed out".to_string());
                        break;
                    }
                }
            }
            output.flush().await?;
            output.sync_all().await?;
            drop(output);
            if written == limit {
                permit.succeeded();
                remove_if_exists(destination).await?;
                tokio::fs::rename(&part, destination).await?;
                return Ok(written);
            }
            permit.failed();
            let message = retry_message.unwrap_or_else(|| "range download failed".to_string());
            if attempt >= request.options.retries {
                return Err(Error::Backend(message));
            }
            retry_event(request, file, attempt + 1, message);
            sleep_or_cancel(backoff(attempt), &request.cancel).await?;
            attempt += 1;
        }
    }

    /// Streams a whole object to `destination` without a Range probe.
    async fn download_whole(
        &self,
        request: &DownloadRequest,
        file: &ResourceFile,
        destination: &Path,
    ) -> Result<u64> {
        let method = configured_method(&request.options.request)?;
        if method != Method::GET || request.options.request.body.is_some() {
            return Err(Error::Config(
                "whole-object downloads require GET without a request body".to_string(),
            ));
        }
        let rate = self.request_rate(request, file.url.host_str().unwrap_or_default())?;
        let mut attempt = 0u32;
        loop {
            if request.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let headers = build_headers(&request.options, &file.headers, None, None)?;
            let sent = self
                .send_follow(
                    &file.url,
                    &headers,
                    &request.options,
                    &request.cancel,
                    &request.events,
                )
                .await;
            let (response, captured, _, permit) = match sent {
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(error) => {
                    if attempt >= request.options.retries {
                        return Err(error);
                    }
                    retry_event(request, file, attempt + 1, error.to_string());
                    sleep_or_cancel(backoff(attempt), &request.cancel).await?;
                    attempt += 1;
                    continue;
                }
                Ok(response) => response,
            };
            let status = response.status();
            let retry_after = retry_after(response.headers());
            if status.is_server_error()
                || status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
            {
                permit.failed();
                drop(response);
                if attempt >= request.options.retries {
                    return Err(http_error(status, &captured));
                }
                retry_event(request, file, attempt + 1, format!("HTTP {status}"));
                sleep_or_cancel(
                    retry_after.unwrap_or_else(|| backoff(attempt)),
                    &request.cancel,
                )
                .await?;
                attempt += 1;
                continue;
            }
            if !status.is_success() {
                return Err(http_error(status, &captured));
            }

            let expected = response.content_length();
            ensure_parent(destination).await?;
            let part = part_path(destination);
            remove_if_exists(&part).await?;
            let mut output = tokio::fs::File::create(&part).await?;
            let mut stream = response.bytes_stream();
            let mut written = 0u64;
            let mut retry_message: Option<String> = None;
            loop {
                let next = tokio::select! {
                    _ = request.cancel.cancelled() => return Err(Error::Cancelled),
                    next = tokio::time::timeout(request.options.timeout, stream.next()) => next,
                };
                match next {
                    Ok(Some(Ok(chunk))) => {
                        rate.throttle(chunk.len() as u64, &request.cancel).await?;
                        output.write_all(&chunk).await?;
                        written = written.saturating_add(chunk.len() as u64);
                    }
                    Ok(Some(Err(error))) => {
                        retry_message = Some(format!("stream error: {error}"));
                        break;
                    }
                    Ok(None) => break,
                    Err(_) => {
                        retry_message = Some("read timed out".to_string());
                        break;
                    }
                }
            }
            output.flush().await?;
            output.sync_all().await?;
            drop(output);

            let short = expected.is_some_and(|expected| written < expected);
            if retry_message.is_none() && !short {
                permit.succeeded();
                remove_if_exists(destination).await?;
                tokio::fs::rename(&part, destination).await?;
                return Ok(written);
            }
            permit.failed();
            let message = retry_message.unwrap_or_else(|| {
                format!(
                    "short response: {written} of {} bytes",
                    expected.unwrap_or_default()
                )
            });
            if attempt >= request.options.retries {
                let _ = tokio::fs::remove_file(&part).await;
                return Err(Error::Backend(message));
            }
            retry_event(request, file, attempt + 1, message);
            sleep_or_cancel(backoff(attempt), &request.cancel).await?;
            attempt += 1;
        }
    }

    async fn try_content_cache(
        &self,
        request: &DownloadRequest,
        checksum: Option<&Checksum>,
        total: Option<u64>,
        final_path: &Path,
    ) -> Result<Option<FileOutcome>> {
        if !request.options.content_cache {
            return Ok(None);
        }
        let (Some(checksum), Some(size)) = (checksum, total) else {
            return Ok(None);
        };
        let cache = match ContentCache::new(&request.options.content_cache_dir) {
            Ok(cache) => cache,
            Err(error) => {
                warning(request, format!("could not open content cache: {error}"));
                return Ok(None);
            }
        };
        match cache.lookup_verified(checksum, size).await {
            Ok(Some(cached)) => match cache.materialize(&cached, final_path, size).await {
                Ok(()) => {
                    let relative = relative_path(&request.destination, final_path);
                    request
                        .events
                        .telemetry()
                        .counter(metrics::CACHE_HITS, 1, &[]);
                    request
                        .events
                        .telemetry()
                        .counter(metrics::CACHE_BYTES, size, &[]);
                    request.events.emit(EventKind::FileStarted {
                        task_id: request.task_id,
                        file: relative.clone(),
                        total_bytes: Some(size),
                    });
                    request.events.emit(EventKind::Progress {
                        task_id: request.task_id,
                        file: relative.clone(),
                        downloaded_bytes: size,
                        total_bytes: Some(size),
                    });
                    tracing::debug!(
                        task_id = %request.task_id,
                        path = %cached.display(),
                        "content cache hit"
                    );
                    Ok(Some(FileOutcome::new(
                        final_path.to_path_buf(),
                        relative,
                        size,
                        Some(checksum.clone()),
                        true,
                    )))
                }
                Err(error) => {
                    warning(
                        request,
                        format!("could not materialize cached file: {error}"),
                    );
                    Ok(None)
                }
            },
            Ok(None) => {
                request
                    .events
                    .telemetry()
                    .counter(metrics::CACHE_MISSES, 1, &[]);
                Ok(None)
            }
            Err(error) => {
                warning(request, format!("could not read content cache: {error}"));
                Ok(None)
            }
        }
    }

    async fn completed_outcome(
        &self,
        request: &DownloadRequest,
        file: &ResourceFile,
        task_resume: &TaskResume,
    ) -> Result<Option<FileOutcome>> {
        let key = file.url.as_str();
        let Some(stored) = task_resume.files.get(key) else {
            return Ok(None);
        };
        if !stored.is_complete() {
            return Ok(None);
        }
        let (Some(final_path), Some(part)) = (
            manifest_path(&request.destination, &stored.final_path),
            manifest_path(&request.destination, &stored.part_path),
        ) else {
            return Ok(None);
        };
        if tokio::fs::try_exists(&final_path).await? {
            let size = tokio::fs::metadata(&final_path).await?.len();
            // A destination whose size no longer matches the completed
            // manifest is not trusted; fall through to the normal conflict
            // policy and resume logic.
            if stored.total_size.is_none_or(|total| total == size) {
                let relative = relative_path(&request.destination, &final_path);
                request.events.emit(EventKind::FileStarted {
                    task_id: request.task_id,
                    file: relative.clone(),
                    total_bytes: Some(size),
                });
                request.events.emit(EventKind::Progress {
                    task_id: request.task_id,
                    file: relative.clone(),
                    downloaded_bytes: size,
                    total_bytes: Some(size),
                });
                return Ok(Some(FileOutcome::new(
                    final_path,
                    relative,
                    size,
                    stored.checksum.clone().or(request.options.checksum.clone()),
                    false,
                )));
            }
        }
        if tokio::fs::try_exists(&part).await? {
            let size = tokio::fs::metadata(&part).await?.len();
            if stored.total_size.is_none_or(|total| total == size) {
                ensure_parent(&final_path).await?;
                remove_if_exists(&final_path).await?;
                tokio::fs::rename(&part, &final_path).await?;
                let relative = relative_path(&request.destination, &final_path);
                request.events.emit(EventKind::FileStarted {
                    task_id: request.task_id,
                    file: relative.clone(),
                    total_bytes: Some(size),
                });
                return Ok(Some(FileOutcome::new(
                    final_path,
                    relative,
                    size,
                    stored.checksum.clone().or(request.options.checksum.clone()),
                    false,
                )));
            }
        }
        Ok(None)
    }

    #[tracing::instrument(
        name = "shaul.http.file",
        level = "debug",
        skip(self, request, file, task_resume, probe),
        fields(task_id = %request.task_id, file = %file.path)
    )]
    async fn download_file_with_probe(
        &self,
        request: &DownloadRequest,
        file: &ResourceFile,
        task_resume: &mut TaskResume,
        mut probe: Probe,
    ) -> Result<FileOutcome> {
        let key = file.url.as_str().to_string();
        let single_shot = probe.response.is_some();

        if let Some(outcome) = self.completed_outcome(request, file, task_resume).await? {
            return Ok(outcome);
        }

        let total = probe.total_size;
        let validator = probe.validator();
        let checksum = request
            .options
            .checksum
            .clone()
            .or_else(|| probe.checksum.clone())
            .or_else(|| file.checksum.clone());
        if request.options.verify == VerifyMode::Require && checksum.is_none() {
            return Err(Error::ChecksumMissing);
        }

        let default_name = file
            .path
            .rsplit('/')
            .next()
            .map(sanitize_file_name)
            .unwrap_or_else(|| "download".to_string());
        let (mut final_path, relative) =
            resolve_final_path(request, file, probe.filename.as_deref(), &default_name)?;

        let stored = task_resume.files.get(&key).cloned();
        if request.options.disk_space_check
            && let Some(total) = total
        {
            let completed = stored
                .as_ref()
                .map(FileResume::completed_bytes)
                .unwrap_or(0);
            shaul_core::ensure_free_space(&request.destination, total.saturating_sub(completed))?;
        }
        let final_for_manifest = path_for_manifest(&request.destination, &final_path);
        let stored_matches_path = stored
            .as_ref()
            .map(|stored| stored.final_path == final_for_manifest)
            .unwrap_or(false);
        let resume_valid = !single_shot
            && request.options.resume
            && stored
                .as_ref()
                .map(|stored| {
                    stored_matches_path
                        && !stored.validator.is_empty()
                        && stored.validator.matches(&validator)
                        && match (stored.total_size, total) {
                            (Some(old), Some(new)) => old == new,
                            _ => true,
                        }
                })
                .unwrap_or(false);

        if stored.is_some() && !resume_valid {
            let message = if single_shot {
                "resume is not supported for non-GET or body-bearing requests; restarting this file"
                    .to_string()
            } else {
                "resume state is no longer valid; restarting this file".to_string()
            };
            request.events.emit(EventKind::Warning {
                task_id: Some(request.task_id),
                message,
            });
        }

        final_path = apply_conflict_policy(final_path, &request.options).await?;
        if let Some(outcome) = self
            .try_content_cache(request, checksum.as_ref(), total, &final_path)
            .await?
        {
            return Ok(outcome);
        }
        let part_name = part_path(&final_path);
        let part_for_manifest = path_for_manifest(&request.destination, &part_name);

        let segment_size = total
            .map(|total| {
                effective_segment_size(
                    total,
                    request.options.segment_size,
                    request.options.connections,
                )
            })
            .unwrap_or(request.options.segment_size);
        let mut file_resume = FileResume {
            url: key.clone(),
            final_path: path_for_manifest(&request.destination, &final_path),
            part_path: part_for_manifest.clone(),
            validator: validator.clone(),
            total_size: total,
            segment_size,
            completed: if resume_valid {
                stored
                    .as_ref()
                    .map(|stored| stored.completed.clone())
                    .unwrap_or_default()
            } else {
                Vec::new()
            },
            checksum: checksum.clone(),
            metadata: {
                let mut metadata = probe.headers.clone();
                metadata.insert("final-url".to_string(), redacted_url(&probe.final_url));
                metadata
            },
            updated_at_ms: now_ms(),
        };

        // Reconcile existing partial data with the checkpoint.
        let existing_part_len = tokio::fs::metadata(&part_name)
            .await
            .ok()
            .map(|metadata| metadata.len());
        if !resume_valid {
            file_resume.completed.clear();
        } else if let Some(len) = existing_part_len {
            let limit = total.map(|total| total.min(len)).unwrap_or(len);
            file_resume.completed = shaul_core::range::clamp_to_len(&file_resume.completed, limit);
        } else {
            file_resume.completed.clear();
        }
        file_resume.normalize();

        ensure_parent(&final_path).await?;
        if let Some(total) = total {
            let file = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(&part_name)
                .await?;
            if !resume_valid {
                file.set_len(0).await?;
            }
            shaul_core::preallocate(&file, total).await?;
            file.sync_all().await?;
        } else if !resume_valid {
            tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(true)
                .open(&part_name)
                .await?;
        } else if !tokio::fs::try_exists(&part_name).await? {
            tokio::fs::File::create(&part_name).await?;
            file_resume.completed.clear();
        }

        task_resume.files.insert(key.clone(), file_resume.clone());
        request.checkpoint.save(task_resume).await?;

        let rate = self.request_rate(request, file.url.host_str().unwrap_or_default())?;
        let prefetched = probe.data.take();
        if total.is_some_and(|total| total > 0)
            && let Some(data) = prefetched
            && self
                .consume_probe_data(request, &part_name, &mut file_resume, data, &rate)
                .await?
        {
            task_resume.files.insert(key.clone(), file_resume.clone());
            request.checkpoint.save(task_resume).await?;
        }

        let initial = completed_bytes(&file_resume.completed);
        let progress = Arc::new(AtomicU64::new(initial));
        request.events.emit(EventKind::FileStarted {
            task_id: request.task_id,
            file: relative.clone(),
            total_bytes: total,
        });

        let progress_stop = CancellationToken::new();
        let reporter = spawn_progress_reporter(
            request.events.clone(),
            request.task_id,
            relative.clone(),
            total,
            progress.clone(),
            progress_stop.clone(),
        );

        let initial = probe
            .response
            .take()
            .map(|response| (response, probe.permit.take()));
        let transfer_result = if let Some(0) = total {
            // Empty file: the pre-allocated part is already the final content.
            task_resume.files.insert(key.clone(), file_resume.clone());
            request.checkpoint.save(task_resume).await?;
            Ok(file_resume.clone())
        } else if single_shot {
            self.transfer_single(
                request,
                file,
                &part_name,
                &key,
                file_resume.clone(),
                task_resume.clone(),
                progress.clone(),
                false,
                &rate,
                initial,
            )
            .await
        } else if probe.range_supported
            && total.map(|total| total > 0).unwrap_or(false)
            && request.options.connections > 1
        {
            self.transfer_segmented(
                request,
                file,
                &part_name,
                &key,
                file_resume.clone(),
                task_resume.clone(),
                progress.clone(),
                total,
                segment_size,
                &rate,
            )
            .await
        } else {
            self.transfer_single(
                request,
                file,
                &part_name,
                &key,
                file_resume.clone(),
                task_resume.clone(),
                progress.clone(),
                probe.range_supported,
                &rate,
                initial,
            )
            .await
        };

        progress_stop.cancel();
        let _ = reporter.await;

        let mut final_resume = match transfer_result {
            Ok(resume) => resume,
            Err(error) => return Err(error),
        };

        // Cancellation after the last byte still pauses the task; the saved
        // checkpoint lets the next run finish without re-downloading.
        if request.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }

        if let Some(total) = final_resume.total_size
            && total > 0
        {
            if final_resume.completed_bytes() < total {
                return Err(Error::Backend(format!(
                    "transfer ended at {} of {total} bytes",
                    final_resume.completed_bytes()
                )));
            }
            final_resume.completed = vec![shaul_core::ByteRange::new(0, total)?];
        }
        final_resume.normalize();
        request.events.emit(EventKind::Progress {
            task_id: request.task_id,
            file: relative.clone(),
            downloaded_bytes: final_resume.completed_bytes(),
            total_bytes: final_resume.total_size,
        });
        task_resume.files.insert(key, final_resume.clone());
        request.checkpoint.save(task_resume).await?;

        ensure_parent(&final_path).await?;
        remove_if_exists(&final_path).await?;
        if tokio::fs::try_exists(&part_name).await? {
            tokio::fs::rename(&part_name, &final_path).await?;
        } else {
            tokio::fs::write(&final_path, []).await?;
        }
        let size = tokio::fs::metadata(&final_path).await?.len();
        Ok(FileOutcome::new(
            final_path, relative, size, checksum, false,
        ))
    }

    async fn probe(
        &self,
        request: &DownloadRequest,
        file: &ResourceFile,
        prefetch: bool,
    ) -> Result<Probe> {
        let method = configured_method(&request.options.request)?;
        let single_shot = method != Method::GET || request.options.request.body.is_some();
        let retries = if method_is_idempotent(&method) {
            request.options.retries
        } else {
            0
        };
        let mut attempt = 0u32;
        let mut digest_attempted = false;
        loop {
            let range = if single_shot {
                None
            } else if prefetch {
                Some(format!("bytes=0-{}", PROBE_DATA_BYTES - 1))
            } else {
                Some("bytes=0-0".to_string())
            };
            let headers = build_headers(&request.options, &file.headers, range.as_deref(), None)?;
            let sent = self
                .send_follow(
                    &file.url,
                    &headers,
                    &request.options,
                    &request.cancel,
                    &request.events,
                )
                .await;
            match sent {
                Err(Error::Cancelled) => return Err(Error::Cancelled),
                Err(error) => {
                    if attempt >= retries {
                        return Err(error);
                    }
                    tracing::warn!(attempt, error = %error, "request failed; retrying");
                    retry_event(request, file, attempt + 1, error.to_string());
                    sleep_or_cancel(backoff(attempt), &request.cancel).await?;
                    attempt += 1;
                }
                Ok((response, captured, final_url, permit)) => {
                    let status = response.status();
                    let retry_after = retry_after(response.headers());
                    if status == StatusCode::UNAUTHORIZED
                        && !single_shot
                        && !digest_attempted
                        && let Some(auth) = digest_auth_for(request, &response)
                    {
                        self.runtime()?.store_digest(&final_url, auth);
                        digest_attempted = true;
                        continue;
                    }
                    if status.is_server_error()
                        || status == StatusCode::REQUEST_TIMEOUT
                        || status == StatusCode::TOO_MANY_REQUESTS
                    {
                        permit.failed();
                        drop(response);
                        if attempt >= retries {
                            return Err(http_error(status, &captured));
                        }
                        tracing::warn!(
                            attempt,
                            status = status.as_u16(),
                            "transient HTTP status; retrying"
                        );
                        retry_event(request, file, attempt + 1, format!("HTTP {status}"));
                        sleep_or_cancel(
                            retry_after.unwrap_or_else(|| backoff(attempt)),
                            &request.cancel,
                        )
                        .await?;
                        attempt += 1;
                        continue;
                    }
                    if matches!(
                        status,
                        StatusCode::UNAUTHORIZED
                            | StatusCode::FORBIDDEN
                            | StatusCode::NOT_FOUND
                            | StatusCode::GONE
                    ) {
                        return Err(http_error(status, &captured));
                    }

                    let content_range = captured
                        .get("content-range")
                        .and_then(|value| parse_content_range(value));
                    let linked_size = captured
                        .get("x-linked-size")
                        .and_then(|value| parse_u64(value));
                    let content_length = captured
                        .get("content-length")
                        .and_then(|value| parse_u64(value));
                    let (range_supported, total_size) = if single_shot {
                        if !status.is_success() {
                            return Err(http_error(status, &captured));
                        }
                        (
                            false,
                            content_range
                                .and_then(|(_, _, total)| total)
                                .or(content_length),
                        )
                    } else {
                        match status {
                            StatusCode::PARTIAL_CONTENT => (
                                true,
                                content_range
                                    .and_then(|(_, _, total)| total)
                                    .or(linked_size),
                            ),
                            StatusCode::OK => match content_range {
                                // Some servers answer a ranged request with 200 +
                                // Content-Range (ModelScope does this). The body is
                                // still a partial range, so use the total from
                                // Content-Range rather than the range length in
                                // Content-Length.
                                Some((_, _, total)) => (true, total.or(linked_size)),
                                None => (false, linked_size.or(content_length)),
                            },
                            StatusCode::RANGE_NOT_SATISFIABLE => {
                                (true, content_range.and_then(|(_, _, total)| total))
                            }
                            _ => {
                                return Err(Error::Backend(format!(
                                    "unexpected HTTP status during probe: {status}"
                                )));
                            }
                        }
                    };

                    let checksum = captured
                        .get("x-linked-etag")
                        .and_then(|value| Checksum::from_etag(value))
                        .or_else(|| parse_digest(&captured));
                    let etag = captured
                        .get("etag")
                        .cloned()
                        .or_else(|| captured.get("x-linked-etag").cloned());
                    let last_modified = captured.get("last-modified").cloned();
                    let filename = captured
                        .get("content-disposition")
                        .and_then(|value| parse_content_disposition(value));
                    let mut headers = captured;
                    if let Some(total) = total_size {
                        headers.insert("total-size".to_string(), total.to_string());
                    }
                    let prefetched = if !single_shot && prefetch && status.is_success() {
                        content_range.and_then(|(start, end, _)| {
                            if start == 0 {
                                ByteRange::new(start, end + 1).ok()
                            } else {
                                None
                            }
                        })
                    } else {
                        None
                    };
                    let (response, permit, data) = if single_shot {
                        (Some(response), Some(permit), None)
                    } else if let Some(range) = prefetched {
                        (
                            None,
                            None,
                            Some(ProbeData {
                                response,
                                permit,
                                range,
                            }),
                        )
                    } else {
                        permit.succeeded();
                        (None, None, None)
                    };
                    return Ok(Probe {
                        final_url,
                        total_size,
                        range_supported,
                        filename,
                        etag,
                        last_modified,
                        checksum,
                        headers,
                        response,
                        permit,
                        data,
                    });
                }
            }
        }
    }

    async fn send_follow(
        &self,
        url: &Url,
        headers: &HeaderMap,
        options: &shaul_core::ResolvedOptions,
        cancel: &CancellationToken,
        events: &EventSink,
    ) -> Result<(Response, BTreeMap<String, String>, Url, TrackedPermit)> {
        let mut current = url.clone();
        let mut headers = headers.clone();
        let mut captured = BTreeMap::new();
        let mut method = configured_method(&options.request)?;
        let mut body = match options.request.body.as_deref() {
            Some(body) => Some(shaul_core::expand_env(body)?),
            None => None,
        };
        let runtime = self.runtime()?;

        for _ in 0..MAX_REDIRECTS {
            let existing_authorization = headers
                .get(AUTHORIZATION)
                .and_then(|value| value.to_str().ok())
                .map(str::to_string);
            let may_replace = existing_authorization
                .as_deref()
                .is_none_or(|value| value.starts_with("Basic "));
            if may_replace
                && let Some(value) =
                    runtime.digest_authorization(&current, &method, &options.request)
            {
                insert_header(&mut headers, "authorization", &value)?;
            }
            let permit = runtime
                .budget
                .acquire(current.host_str().unwrap_or_default(), cancel)
                .await?;
            let permit = TrackedPermit::new(
                permit,
                Arc::clone(&runtime.active_connections),
                events.telemetry().clone(),
            );
            let mut builder = runtime
                .client
                .request(method.clone(), current.clone())
                .headers(headers.clone());
            if let Some(body) = &body {
                builder = builder.body(body.clone());
            }
            let response = tokio::select! {
                _ = cancel.cancelled() => return Err(Error::Cancelled),
                result = tokio::time::timeout(options.timeout, builder.send()) => result,
            };
            let response = match response {
                Ok(Ok(response)) => response,
                Ok(Err(error)) => {
                    permit.failed();
                    return Err(Error::Backend(format!(
                        "request failed: {}",
                        error.without_url()
                    )));
                }
                Err(_) => {
                    permit.failed();
                    return Err(Error::Backend(
                        "request timed out waiting for response headers".to_string(),
                    ));
                }
            };
            capture_headers(&response, &mut captured);
            let status = response.status();
            if matches!(
                status,
                StatusCode::MOVED_PERMANENTLY
                    | StatusCode::FOUND
                    | StatusCode::SEE_OTHER
                    | StatusCode::TEMPORARY_REDIRECT
                    | StatusCode::PERMANENT_REDIRECT
            ) {
                let location = response
                    .headers()
                    .get(LOCATION)
                    .and_then(|value| value.to_str().ok())
                    .ok_or_else(|| {
                        Error::Backend("redirect response missing Location".to_string())
                    })?;
                let next = current
                    .join(location)
                    .map_err(|error| Error::Backend(format!("invalid redirect URL: {error}")))?;
                let switch_to_get = should_switch_to_get(&method, status);
                if !same_origin(&current, &next) {
                    if body.is_some() && !switch_to_get && !options.request.allow_cross_origin_auth
                    {
                        return Err(Error::Backend(
                            "refusing to forward a request body across origins; enable allow_cross_origin_auth"
                                .to_string(),
                        ));
                    }
                    if !options.request.allow_cross_origin_auth {
                        shaul_core::strip_cross_origin_headers(&mut headers);
                    }
                }
                if switch_to_get {
                    method = Method::GET;
                    body = None;
                }
                current = next;
                continue;
            }
            return Ok((response, captured, current, permit));
        }
        Err(Error::Backend("too many redirects".to_string()))
    }

    /// Persists the body of a data-bearing probe as the first completed slice.
    ///
    /// Returns `false` when the body was short or dropped: the caller then
    /// fetches the same range through the normal workers. Cancellation and
    /// filesystem errors abort the file instead of falling back.
    async fn consume_probe_data(
        &self,
        request: &DownloadRequest,
        part_name: &Path,
        file_resume: &mut FileResume,
        data: ProbeData,
        rate: &RateLimiters,
    ) -> Result<bool> {
        let ProbeData {
            response,
            permit,
            range,
        } = data;
        if self
            .write_probe_body(request, part_name, &range, response, rate)
            .await?
        {
            permit.succeeded();
            file_resume.completed.push(range);
            file_resume.normalize();
            Ok(true)
        } else {
            permit.failed();
            Ok(false)
        }
    }

    async fn write_probe_body(
        &self,
        request: &DownloadRequest,
        part_name: &Path,
        range: &ByteRange,
        response: Response,
        rate: &RateLimiters,
    ) -> Result<bool> {
        let mut part = tokio::fs::OpenOptions::new()
            .write(true)
            .open(part_name)
            .await?;
        part.seek(SeekFrom::Start(range.start)).await?;
        let mut written = 0_u64;
        let mut stream = response.bytes_stream();
        loop {
            let next = tokio::select! {
                _ = request.cancel.cancelled() => return Err(Error::Cancelled),
                next = tokio::time::timeout(request.options.timeout, stream.next()) => next,
            };
            match next {
                Ok(Some(Ok(chunk))) => {
                    if written + chunk.len() as u64 > range.len() {
                        let remaining = (range.len() - written) as usize;
                        if remaining > 0 {
                            rate.throttle(remaining as u64, &request.cancel).await?;
                            part.write_all(&chunk[..remaining]).await?;
                            written = range.len();
                        }
                        break;
                    }
                    rate.throttle(chunk.len() as u64, &request.cancel).await?;
                    part.write_all(&chunk).await?;
                    written += chunk.len() as u64;
                }
                Ok(Some(Err(error))) => {
                    tracing::warn!(
                        error = %error,
                        "probe body failed; falling back to ranged fetch"
                    );
                    break;
                }
                Ok(None) => break,
                Err(_) => {
                    tracing::warn!("probe body timed out; falling back to ranged fetch");
                    break;
                }
            }
        }
        if written != range.len() {
            return Ok(false);
        }
        part.sync_all().await?;
        Ok(true)
    }

    #[allow(clippy::too_many_arguments)]
    async fn transfer_segmented(
        &self,
        request: &DownloadRequest,
        file: &ResourceFile,
        part_name: &Path,
        key: &str,
        file_resume: FileResume,
        task_resume: TaskResume,
        progress: Arc<AtomicU64>,
        total: Option<u64>,
        segment_size: u64,
        rate: &RateLimiters,
    ) -> Result<FileResume> {
        let total =
            total.ok_or_else(|| Error::Backend("segmented transfer without size".to_string()))?;
        let missing = missing_ranges(total, &file_resume.completed);
        let table = Arc::new(SegmentTable::from_ranges(&missing, segment_size));
        if table.is_empty() {
            return Ok(file_resume);
        }

        let mut state = task_resume.clone();
        state.files.insert(key.to_string(), file_resume.clone());
        let resume_state = Arc::new(Mutex::new(state));
        let checkpoint_lock = Arc::new(Mutex::new(()));
        let range_broken = Arc::new(AtomicBool::new(false));
        let child_cancel = request.cancel.child_token();
        let if_range = strong_if_range(&file_resume.validator);
        let workers = request.options.connections.max(1);
        let control = request.events.control(request.task_id);

        let mut set = tokio::task::JoinSet::new();
        for index in 0..workers {
            let backend = self.clone();
            let request = request.clone();
            let file = file.clone();
            let part_name = part_name.to_path_buf();
            let key = key.to_string();
            let table = table.clone();
            let resume_state = resume_state.clone();
            let checkpoint_lock = checkpoint_lock.clone();
            let range_broken = range_broken.clone();
            let progress = progress.clone();
            let cancel = child_cancel.clone();
            let if_range = if_range.clone();
            let rate = rate.clone();
            let control = control.clone();
            set.spawn(async move {
                backend
                    .segment_worker(
                        &request,
                        &file,
                        &part_name,
                        &key,
                        table,
                        resume_state,
                        checkpoint_lock,
                        range_broken,
                        progress,
                        cancel,
                        total,
                        if_range,
                        rate,
                        segment_size,
                        control,
                        index,
                    )
                    .await
            });
        }

        let mut first_error = None;
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(())) => {}
                Ok(Err(FetchError::Cancelled)) => {}
                Ok(Err(FetchError::RangeBroken)) => {}
                Ok(Err(FetchError::Fatal(error))) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                    child_cancel.cancel();
                }
                Ok(Err(FetchError::Retryable(message))) => {
                    if first_error.is_none() {
                        first_error = Some(Error::Backend(message));
                    }
                    child_cancel.cancel();
                }
                Err(error) => {
                    if first_error.is_none() {
                        first_error = Some(Error::Other(format!("segment worker failed: {error}")));
                    }
                    child_cancel.cancel();
                }
            }
        }

        if let Some(error) = first_error {
            return Err(error);
        }

        // Workers stop on cancellation without recording an error, so this
        // must be checked before treating the transfer as complete.
        if request.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }

        if range_broken.load(Ordering::SeqCst) {
            request.events.emit(EventKind::Warning {
                task_id: Some(request.task_id),
                message: "server ignored a ranged request; falling back to a single stream"
                    .to_string(),
            });
            let file_handle = tokio::fs::OpenOptions::new()
                .create(true)
                .write(true)
                .truncate(false)
                .open(part_name)
                .await?;
            file_handle.set_len(0).await?;
            file_handle.sync_all().await?;
            progress.store(0, Ordering::Relaxed);
            let mut reset = file_resume;
            reset.completed.clear();
            reset.normalize();
            return self
                .transfer_single(
                    request,
                    file,
                    part_name,
                    key,
                    reset,
                    task_resume,
                    progress,
                    false,
                    rate,
                    None,
                )
                .await;
        }

        let final_state = resume_state.lock().await.clone();
        let mut final_resume = final_state
            .files
            .get(key)
            .cloned()
            .ok_or_else(|| Error::Backend("missing resume state after transfer".to_string()))?;
        if final_resume.completed_bytes() < total {
            return Err(Error::Backend(format!(
                "segmented transfer ended at {} of {total} bytes",
                final_resume.completed_bytes()
            )));
        }
        final_resume.completed = vec![shaul_core::ByteRange::new(0, total)?];
        final_resume.normalize();
        let mut snapshot = final_state;
        snapshot.files.insert(key.to_string(), final_resume.clone());
        request.checkpoint.save(&snapshot).await?;
        Ok(final_resume)
    }

    #[allow(clippy::too_many_arguments)]
    async fn segment_worker(
        &self,
        request: &DownloadRequest,
        file: &ResourceFile,
        part_name: &Path,
        key: &str,
        table: Arc<SegmentTable>,
        resume_state: Arc<Mutex<TaskResume>>,
        checkpoint_lock: Arc<Mutex<()>>,
        range_broken: Arc<AtomicBool>,
        progress: Arc<AtomicU64>,
        cancel: CancellationToken,
        total: u64,
        if_range: Option<String>,
        rate: RateLimiters,
        slice_max: u64,
        control: Option<Arc<TaskControl>>,
        index: usize,
    ) -> std::result::Result<(), FetchError> {
        let mut part = tokio::fs::OpenOptions::new()
            .write(true)
            .open(part_name)
            .await
            .map_err(|error| FetchError::Fatal(Error::Io(error)))?;
        let mut sizer = SliceSizer::new(slice_max);
        loop {
            if cancel.is_cancelled() || range_broken.load(Ordering::SeqCst) {
                break;
            }
            if let Some(control) = &control {
                while index >= control.connections() {
                    if cancel.is_cancelled() || table.is_empty() {
                        return Ok(());
                    }
                    let changed = table.wait_change();
                    tokio::pin!(changed);
                    changed.as_mut().enable();
                    if table.is_empty() || index < control.connections() {
                        continue;
                    }
                    tokio::select! {
                        _ = changed => {}
                        _ = control.wait_for_change() => {}
                        _ = cancel.cancelled() => return Ok(()),
                    }
                }
            }
            let piece = match table.claim_or_wait(&cancel).await {
                Work::Piece(piece) => piece,
                Work::Done | Work::Cancelled => break,
                Work::Stalled => {
                    cancel.cancel();
                    return Err(FetchError::Fatal(Error::Other(
                        "segment work table stalled".to_string(),
                    )));
                }
            };
            if cancel.is_cancelled() || range_broken.load(Ordering::SeqCst) {
                table.release(Some(piece));
                break;
            }
            let slice_end = piece.start.saturating_add(sizer.current()).min(piece.end);
            let slice = match ByteRange::new(piece.start, slice_end) {
                Ok(slice) => slice,
                Err(error) => {
                    table.release(Some(piece));
                    cancel.cancel();
                    return Err(FetchError::Fatal(error));
                }
            };
            let started = Instant::now();
            let (remainder, fatal) = match self
                .fetch_range(
                    request,
                    file,
                    slice,
                    &mut part,
                    &progress,
                    &cancel,
                    total,
                    if_range.as_deref(),
                    &rate,
                )
                .await
            {
                Ok(()) => {
                    // Make the bytes durable before the sidecar claims them.
                    // sync_all only needs the file handle, so run it before
                    // taking the checkpoint lock that serializes manifest
                    // writes across segment workers.
                    let persisted = async {
                        part.sync_all().await.map_err(Error::Io)?;
                        let _guard = checkpoint_lock.lock().await;
                        let snapshot = {
                            let mut state = resume_state.lock().await;
                            if let Some(entry) = state.files.get_mut(key) {
                                entry.completed.push(slice);
                                entry.normalize();
                            }
                            state.clone()
                        };
                        request.checkpoint.save(&snapshot).await
                    }
                    .await;
                    match persisted {
                        Ok(()) => {
                            let bytes = slice_end - piece.start;
                            table.complete(bytes);
                            sizer.observe(bytes, started.elapsed());
                            let remainder = (slice_end < piece.end).then_some(Piece {
                                start: slice_end,
                                end: piece.end,
                            });
                            (remainder, None)
                        }
                        Err(error) => (Some(piece), Some(error)),
                    }
                }
                Err(FetchError::Cancelled) => (Some(piece), None),
                Err(FetchError::RangeBroken) => {
                    range_broken.store(true, Ordering::SeqCst);
                    cancel.cancel();
                    (Some(piece), None)
                }
                Err(FetchError::Fatal(error)) => (Some(piece), Some(error)),
                Err(FetchError::Retryable(message)) => (Some(piece), Some(Error::Backend(message))),
            };
            table.release(remainder);
            if let Some(error) = fatal {
                cancel.cancel();
                return Err(FetchError::Fatal(error));
            }
            if cancel.is_cancelled() || range_broken.load(Ordering::SeqCst) {
                break;
            }
        }
        part.flush()
            .await
            .map_err(|error| FetchError::Fatal(Error::Io(error)))?;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn fetch_range(
        &self,
        request: &DownloadRequest,
        file: &ResourceFile,
        range: shaul_core::ByteRange,
        part: &mut tokio::fs::File,
        progress: &AtomicU64,
        cancel: &CancellationToken,
        total: u64,
        if_range: Option<&str>,
        rate: &RateLimiters,
    ) -> std::result::Result<(), FetchError> {
        let mut attempt = 0u32;
        loop {
            if cancel.is_cancelled() {
                return Err(FetchError::Cancelled);
            }
            let range_header = format!("bytes={}-{}", range.start, range.end - 1);
            let headers = build_headers(
                &request.options,
                &file.headers,
                Some(&range_header),
                if_range,
            )
            .map_err(FetchError::Fatal)?;
            let sent = self
                .send_follow(
                    &file.url,
                    &headers,
                    &request.options,
                    cancel,
                    &request.events,
                )
                .await;
            let (response, captured, _, permit) = match sent {
                Err(Error::Cancelled) => return Err(FetchError::Cancelled),
                Err(error) => {
                    if attempt >= request.options.retries {
                        return Err(FetchError::Fatal(error));
                    }
                    tracing::warn!(attempt, error = %error, "transfer request failed; retrying");
                    retry_event(request, file, attempt + 1, error.to_string());
                    sleep_or_cancel(backoff(attempt), cancel)
                        .await
                        .map_err(FetchError::Fatal)?;
                    attempt += 1;
                    continue;
                }
                Ok(response) => response,
            };
            let status = response.status();
            let retry_after = retry_after(response.headers());

            if status == StatusCode::RANGE_NOT_SATISFIABLE {
                return Err(FetchError::Fatal(Error::Backend(format!(
                    "range {} is not satisfiable",
                    range_header
                ))));
            }
            if status.is_server_error()
                || status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
            {
                permit.failed();
                drop(response);
                if attempt >= request.options.retries {
                    return Err(FetchError::Fatal(http_error(status, &captured)));
                }
                tracing::warn!(
                    attempt,
                    status = status.as_u16(),
                    "transient HTTP status during transfer; retrying"
                );
                retry_event(request, file, attempt + 1, format!("HTTP {status}"));
                sleep_or_cancel(retry_after.unwrap_or_else(|| backoff(attempt)), cancel)
                    .await
                    .map_err(FetchError::Fatal)?;
                attempt += 1;
                continue;
            }

            let content_range = captured
                .get("content-range")
                .and_then(|value| parse_content_range(value));
            if status == StatusCode::OK && content_range.is_none() {
                return Err(FetchError::RangeBroken);
            }
            let is_partial = status == StatusCode::PARTIAL_CONTENT
                || (status == StatusCode::OK && content_range.is_some());
            if !is_partial {
                return Err(FetchError::Fatal(http_error(status, &captured)));
            }
            let parsed = content_range.ok_or_else(|| {
                FetchError::Fatal(Error::Backend(
                    "ranged response missing a valid Content-Range".to_string(),
                ))
            })?;
            if parsed.0 != range.start || parsed.1 + 1 != range.end {
                return Err(FetchError::Fatal(Error::Backend(format!(
                    "server returned range {}-{}, expected {}-{}",
                    parsed.0,
                    parsed.1,
                    range.start,
                    range.end - 1
                ))));
            }
            if let Some(server_total) = parsed.2
                && server_total != total
            {
                return Err(FetchError::Fatal(Error::Backend(format!(
                    "file size changed from {total} to {server_total}"
                ))));
            }

            part.seek(SeekFrom::Start(range.start))
                .await
                .map_err(|error| FetchError::Fatal(Error::Io(error)))?;
            let mut written = 0u64;
            let mut stream = response.bytes_stream();
            let retry_message;
            loop {
                let next = tokio::select! {
                    _ = cancel.cancelled() => return Err(FetchError::Cancelled),
                    next = tokio::time::timeout(request.options.timeout, stream.next()) => next,
                };
                match next {
                    Ok(Some(Ok(chunk))) => {
                        if written + chunk.len() as u64 > range.len() {
                            retry_message =
                                Some("server sent more data than requested".to_string());
                            break;
                        }
                        rate.throttle(chunk.len() as u64, cancel)
                            .await
                            .map_err(FetchError::Fatal)?;
                        part.write_all(&chunk)
                            .await
                            .map_err(|error| FetchError::Fatal(Error::Io(error)))?;
                        written += chunk.len() as u64;
                        progress.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    }
                    Ok(Some(Err(error))) => {
                        retry_message = Some(format!("stream error: {error}"));
                        break;
                    }
                    Ok(None) => {
                        if written == range.len() {
                            permit.succeeded();
                            return Ok(());
                        }
                        retry_message = Some(format!(
                            "short ranged response: {written} of {} bytes",
                            range.len()
                        ));
                        break;
                    }
                    Err(_) => {
                        retry_message = Some("read timed out".to_string());
                        break;
                    }
                }
            }
            permit.failed();

            // A retry rewrites this range from the beginning; remove the
            // partial bytes from the progress counter first.
            let current = progress.load(Ordering::Relaxed);
            progress.fetch_sub(written.min(current), Ordering::Relaxed);
            let message = retry_message.unwrap_or_else(|| "range transfer failed".to_string());
            if attempt >= request.options.retries {
                return Err(FetchError::Retryable(message));
            }
            retry_event(request, file, attempt + 1, message);
            sleep_or_cancel(backoff(attempt), cancel)
                .await
                .map_err(FetchError::Fatal)?;
            attempt += 1;
        }
    }

    #[allow(clippy::too_many_arguments)]
    async fn transfer_single(
        &self,
        request: &DownloadRequest,
        file: &ResourceFile,
        part_name: &Path,
        key: &str,
        mut file_resume: FileResume,
        mut task_resume: TaskResume,
        progress: Arc<AtomicU64>,
        range_supported: bool,
        rate: &RateLimiters,
        initial: Option<(Response, Option<TrackedPermit>)>,
    ) -> Result<FileResume> {
        let method = configured_method(&request.options.request)?;
        let retries = if method_is_idempotent(&method) {
            request.options.retries
        } else {
            0
        };
        let mut initial = initial;
        let mut offset = if request.options.resume && range_supported {
            contiguous_end(&file_resume.completed)
        } else {
            0
        };
        if file_resume
            .total_size
            .map(|total| offset >= total)
            .unwrap_or(false)
        {
            return Ok(file_resume);
        }

        let mut part = tokio::fs::OpenOptions::new()
            .create(true)
            .write(true)
            .truncate(false)
            .open(part_name)
            .await?;
        if offset == 0 {
            part.set_len(0).await?;
        }
        part.seek(SeekFrom::Start(offset)).await?;

        let mut attempt = 0u32;
        loop {
            if request.cancel.is_cancelled() {
                checkpoint_single(
                    request,
                    &mut task_resume,
                    key,
                    &mut file_resume,
                    offset,
                    &mut part,
                )
                .await?;
                return Err(Error::Cancelled);
            }
            let (response, captured, _permit) = if let Some((response, permit)) = initial.take() {
                let mut captured = BTreeMap::new();
                capture_headers(&response, &mut captured);
                (response, captured, permit)
            } else {
                let range = if offset > 0 && range_supported {
                    Some(format!("bytes={offset}-"))
                } else {
                    None
                };
                let if_range = if offset > 0 {
                    strong_if_range(&file_resume.validator)
                } else {
                    None
                };
                let headers = build_headers(
                    &request.options,
                    &file.headers,
                    range.as_deref(),
                    if_range.as_deref(),
                )?;
                let sent = self
                    .send_follow(
                        &file.url,
                        &headers,
                        &request.options,
                        &request.cancel,
                        &request.events,
                    )
                    .await;
                match sent {
                    Err(Error::Cancelled) => {
                        checkpoint_single(
                            request,
                            &mut task_resume,
                            key,
                            &mut file_resume,
                            offset,
                            &mut part,
                        )
                        .await?;
                        return Err(Error::Cancelled);
                    }
                    Err(error) => {
                        checkpoint_single(
                            request,
                            &mut task_resume,
                            key,
                            &mut file_resume,
                            offset,
                            &mut part,
                        )
                        .await?;
                        if attempt >= retries {
                            return Err(error);
                        }
                        retry_event(request, file, attempt + 1, error.to_string());
                        sleep_or_cancel(backoff(attempt), &request.cancel).await?;
                        attempt += 1;
                        continue;
                    }
                    Ok((response, captured, _, permit)) => (response, captured, Some(permit)),
                }
            };
            let status = response.status();
            let retry_after = retry_after(response.headers());

            let content_range = captured
                .get("content-range")
                .and_then(|value| parse_content_range(value));
            if status.is_server_error()
                || status == StatusCode::REQUEST_TIMEOUT
                || status == StatusCode::TOO_MANY_REQUESTS
            {
                drop(response);
                checkpoint_single(
                    request,
                    &mut task_resume,
                    key,
                    &mut file_resume,
                    offset,
                    &mut part,
                )
                .await?;
                if attempt >= retries {
                    return Err(http_error(status, &captured));
                }
                retry_event(request, file, attempt + 1, format!("HTTP {status}"));
                sleep_or_cancel(
                    retry_after.unwrap_or_else(|| backoff(attempt)),
                    &request.cancel,
                )
                .await?;
                attempt += 1;
                continue;
            }

            let is_partial = status == StatusCode::PARTIAL_CONTENT
                || (status == StatusCode::OK && content_range.is_some());
            if is_partial {
                if let Some((start, _, _)) = content_range
                    && offset > 0
                    && start != offset
                {
                    return Err(Error::Backend(format!(
                        "server resumed at {start}, expected {offset}"
                    )));
                }
            } else if status == StatusCode::OK {
                if offset > 0 {
                    part.set_len(0).await?;
                    part.seek(SeekFrom::Start(0)).await?;
                    offset = 0;
                    progress.store(0, Ordering::Relaxed);
                }
            } else {
                return Err(http_error(status, &captured));
            }

            part.seek(SeekFrom::Start(offset)).await?;
            let mut stream = response.bytes_stream();
            let mut since_checkpoint = 0u64;
            let retry_message;
            loop {
                let next = tokio::select! {
                    _ = request.cancel.cancelled() => {
                        checkpoint_single(
                            request,
                            &mut task_resume,
                            key,
                            &mut file_resume,
                            offset,
                            &mut part,
                        )
                        .await?;
                        return Err(Error::Cancelled);
                    }
                    next = tokio::time::timeout(request.options.timeout, stream.next()) => next,
                };
                match next {
                    Ok(Some(Ok(chunk))) => {
                        if let Some(total) = file_resume.total_size
                            && offset + chunk.len() as u64 > total
                        {
                            return Err(Error::Backend(
                                "server sent more data than the known file size".to_string(),
                            ));
                        }
                        rate.throttle(chunk.len() as u64, &request.cancel).await?;
                        part.write_all(&chunk).await?;
                        offset += chunk.len() as u64;
                        progress.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                        since_checkpoint += chunk.len() as u64;
                        if since_checkpoint >= request.options.segment_size {
                            checkpoint_single(
                                request,
                                &mut task_resume,
                                key,
                                &mut file_resume,
                                offset,
                                &mut part,
                            )
                            .await?;
                            since_checkpoint = 0;
                        }
                    }
                    Ok(Some(Err(error))) => {
                        retry_message = Some(format!("stream error: {error}"));
                        break;
                    }
                    Ok(None) => {
                        if let Some(total) = file_resume.total_size
                            && offset < total
                        {
                            retry_message =
                                Some(format!("short response: {offset} of {total} bytes"));
                            break;
                        }
                        part.flush().await?;
                        part.sync_all().await?;
                        file_resume.total_size = file_resume.total_size.or(Some(offset));
                        file_resume.completed = if offset > 0 {
                            vec![shaul_core::ByteRange::new(0, offset)?]
                        } else {
                            Vec::new()
                        };
                        file_resume.normalize();
                        task_resume
                            .files
                            .insert(key.to_string(), file_resume.clone());
                        request.checkpoint.save(&task_resume).await?;
                        return Ok(file_resume);
                    }
                    Err(_) => {
                        retry_message = Some("read timed out".to_string());
                        break;
                    }
                }
            }

            part.flush().await?;
            checkpoint_single(
                request,
                &mut task_resume,
                key,
                &mut file_resume,
                offset,
                &mut part,
            )
            .await?;
            let message = retry_message.unwrap_or_else(|| "download failed".to_string());
            if attempt >= retries {
                return Err(Error::Backend(message));
            }
            retry_event(request, file, attempt + 1, message);
            sleep_or_cancel(backoff(attempt), &request.cancel).await?;
            attempt += 1;
        }
    }
}

#[async_trait]
impl DownloadBackend for HttpBackend {
    fn name(&self) -> &'static str {
        "http"
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::new(true, true, true)
    }

    fn supports(&self, resource: &Resource) -> bool {
        matches!(&resource.kind, ResourceKind::Http)
    }

    #[tracing::instrument(
        name = "shaul.http.download",
        level = "debug",
        skip(self, request),
        fields(task_id = %request.task_id, files = request.resource.files.len())
    )]
    async fn download(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
        if request.options.file_jobs > 1 && request.resource.files.len() > 1 {
            self.download_concurrent(&request).await
        } else {
            self.download_sequential(&request).await
        }
    }
}

impl HttpBackend {
    async fn download_sequential(&self, request: &DownloadRequest) -> Result<DownloadOutcome> {
        let mut task_resume = request.resume.clone().unwrap_or_default();
        let mut outcomes = Vec::new();
        for file in &request.resource.files {
            if request.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let outcome = self.download_file(request, file, &mut task_resume).await?;
            outcomes.push(outcome);
            request.checkpoint.save(&task_resume).await?;
        }
        Ok(DownloadOutcome::Completed(outcomes))
    }

    async fn download_concurrent(&self, request: &DownloadRequest) -> Result<DownloadOutcome> {
        let shared = Arc::new(Mutex::new(request.resume.clone().unwrap_or_default()));
        let cancel = request.cancel.child_token();
        let total_files = request.resource.files.len();
        let file_jobs = request.options.file_jobs.max(1).min(total_files);
        let mut tasks: tokio::task::JoinSet<Result<(usize, FileOutcome)>> =
            tokio::task::JoinSet::new();
        let mut outcomes: Vec<Option<FileOutcome>> = (0..total_files).map(|_| None).collect();
        let mut next = 0_usize;
        let mut first_error = None;
        let mut cancelled = false;

        // A windowed JoinSet keeps at most `file_jobs` request copies alive;
        // cloning the whole request for every file up front is quadratic in
        // the file count for large repositories.
        async fn spawn_file_job(
            tasks: &mut tokio::task::JoinSet<Result<(usize, FileOutcome)>>,
            backend: HttpBackend,
            request: &DownloadRequest,
            shared: &Arc<Mutex<TaskResume>>,
            cancel: &CancellationToken,
            index: usize,
        ) {
            let file = request.resource.files[index].clone();
            let key = file.url.as_str().to_string();
            let mut local = TaskResume::default();
            if let Some(stored) = shared.lock().await.files.get(&key).cloned() {
                local.files.insert(key, stored);
            }
            let mut file_request = request.clone();
            file_request.cancel = cancel.clone();
            let checkpoint = Arc::new(FileCheckpoint {
                shared: shared.clone(),
                inner: request.checkpoint.clone(),
            });
            file_request.checkpoint = checkpoint.clone();
            tasks.spawn(async move {
                let outcome = backend
                    .download_file(&file_request, &file, &mut local)
                    .await?;
                checkpoint.save(&local).await?;
                Ok::<_, Error>((index, outcome))
            });
        }

        while next < file_jobs {
            spawn_file_job(&mut tasks, self.clone(), request, &shared, &cancel, next).await;
            next += 1;
        }
        while let Some(joined) = tasks.join_next().await {
            match joined {
                Ok(Ok((index, outcome))) => outcomes[index] = Some(outcome),
                Ok(Err(error)) => {
                    if error.is_cancelled() {
                        cancelled = true;
                    } else {
                        first_error.get_or_insert(error);
                    }
                    cancel.cancel();
                }
                Err(error) => {
                    first_error
                        .get_or_insert_with(|| Error::Other(format!("file job failed: {error}")));
                    cancel.cancel();
                }
            }
            if first_error.is_none() && !cancelled && next < total_files {
                spawn_file_job(&mut tasks, self.clone(), request, &shared, &cancel, next).await;
                next += 1;
            }
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        if cancelled || request.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let outcomes = outcomes
            .into_iter()
            .map(|outcome| outcome.ok_or_else(|| Error::Other("missing file outcome".to_string())))
            .collect::<Result<Vec<_>>>()?;
        Ok(DownloadOutcome::Completed(outcomes))
    }
}

struct FileCheckpoint {
    shared: Arc<Mutex<TaskResume>>,
    inner: Arc<dyn ResumeCheckpoint>,
}

#[async_trait]
impl ResumeCheckpoint for FileCheckpoint {
    async fn save(&self, resume: &TaskResume) -> Result<()> {
        let mut shared = self.shared.lock().await;
        for (key, file) in &resume.files {
            shared.files.insert(key.clone(), file.clone());
        }
        self.inner.save(&shared).await
    }
}

fn warning(request: &DownloadRequest, message: impl Into<String>) {
    request.events.emit(EventKind::Warning {
        task_id: Some(request.task_id),
        message: message.into(),
    });
}

fn retry_event(
    request: &DownloadRequest,
    file: &ResourceFile,
    attempt: u32,
    error: impl Into<String>,
) {
    request.events.emit(EventKind::Retry {
        task_id: request.task_id,
        file: file.path.clone(),
        attempt,
        error: error.into(),
    });
}

fn mirror_compatible(reference: &Validator, mirror: &Validator, checksum_known: bool) -> bool {
    match (reference.size, mirror.size) {
        (Some(reference), Some(mirror)) if reference != mirror => return false,
        (None, _) | (_, None) if !checksum_known => return false,
        _ => {}
    }
    if !checksum_known
        && let (Some(reference), Some(mirror)) = (&reference.etag, &mirror.etag)
        && !reference.starts_with("W/")
        && !mirror.starts_with("W/")
        && reference != mirror
    {
        return false;
    }
    true
}

struct Probe {
    final_url: Url,
    total_size: Option<u64>,
    range_supported: bool,
    filename: Option<String>,
    etag: Option<String>,
    last_modified: Option<String>,
    checksum: Option<Checksum>,
    headers: BTreeMap<String, String>,
    /// Response already opened for a non-GET method or a request with a body.
    /// It is streamed directly instead of sending the request a second time.
    response: Option<Response>,
    /// Connection permit held for `response`.
    permit: Option<TrackedPermit>,
    /// Probe response whose body is the first data slice of a fresh download.
    data: Option<ProbeData>,
}

struct ProbeData {
    response: Response,
    permit: TrackedPermit,
    range: ByteRange,
}

impl Probe {
    fn validator(&self) -> Validator {
        Validator {
            etag: self.etag.clone(),
            last_modified: self.last_modified.clone(),
            size: self.total_size,
        }
    }
}

/// Standard methods are normalized to their canonical uppercase spelling.
/// Custom method tokens are left untouched because HTTP methods are
/// case-sensitive.
fn normalized_method(raw: &str) -> String {
    let upper = raw.to_ascii_uppercase();
    if matches!(
        upper.as_str(),
        "GET" | "HEAD" | "POST" | "PUT" | "PATCH" | "DELETE" | "OPTIONS" | "TRACE" | "CONNECT"
    ) {
        upper
    } else {
        raw.to_string()
    }
}

fn configured_method(request: &shaul_core::RequestOptions) -> Result<Method> {
    let raw = match (request.method.as_deref(), request.body.as_deref()) {
        (Some(method), _) => method,
        (None, Some(_)) => "POST",
        (None, None) => "GET",
    };
    let normalized = normalized_method(raw);
    let method = Method::from_bytes(normalized.as_bytes())
        .map_err(|_| Error::Config(format!("invalid HTTP method: {raw}")))?;
    if method == Method::HEAD {
        return Err(Error::Config(
            "HEAD is not a download method; use GET or a method that returns a body".to_string(),
        ));
    }
    Ok(method)
}

fn method_is_idempotent(method: &Method) -> bool {
    matches!(
        method.as_str(),
        "GET" | "HEAD" | "PUT" | "DELETE" | "OPTIONS" | "TRACE"
    )
}

fn should_switch_to_get(method: &Method, status: StatusCode) -> bool {
    if method == Method::HEAD {
        return false;
    }
    match status {
        StatusCode::SEE_OTHER => true,
        StatusCode::MOVED_PERMANENTLY | StatusCode::FOUND => method == Method::POST,
        _ => false,
    }
}

#[derive(Debug)]
enum FetchError {
    RangeBroken,
    Cancelled,
    Retryable(String),
    Fatal(Error),
}

fn build_headers(
    options: &shaul_core::ResolvedOptions,
    file_headers: &[Header],
    range: Option<&str>,
    if_range: Option<&str>,
) -> Result<HeaderMap> {
    let mut headers = HeaderMap::new();
    for header in &options.request.headers {
        if !is_reserved(&header.name) {
            insert_header(
                &mut headers,
                &header.name,
                &shaul_core::expand_env(&header.value)?,
            )?;
        }
    }
    for header in file_headers {
        if !is_reserved(&header.name) {
            insert_header(
                &mut headers,
                &header.name,
                &shaul_core::expand_env(&header.value)?,
            )?;
        }
    }

    if !headers.contains_key(AUTHORIZATION)
        && let Some(auth) = &options.request.auth
    {
        match auth {
            shaul_core::Auth::Bearer { token } => {
                insert_header(
                    &mut headers,
                    "authorization",
                    &format!("Bearer {}", shaul_core::expand_env(token)?),
                )?;
            }
            shaul_core::Auth::Basic { username, password } => {
                let encoded = base64::engine::general_purpose::STANDARD.encode(format!(
                    "{}:{}",
                    shaul_core::expand_env(username)?,
                    shaul_core::expand_env(password)?
                ));
                insert_header(&mut headers, "authorization", &format!("Basic {encoded}"))?;
            }
            shaul_core::Auth::Header(header) => {
                insert_header(
                    &mut headers,
                    &header.name,
                    &shaul_core::expand_env(&header.value)?,
                )?;
            }
        }
    }

    headers.insert(ACCEPT_ENCODING, HeaderValue::from_static("identity"));
    insert_header(&mut headers, "user-agent", &options.user_agent)?;
    if let Some(range) = range {
        insert_header(&mut headers, "range", range)?;
    }
    if let Some(if_range) = if_range {
        insert_header(&mut headers, "if-range", if_range)?;
    }
    Ok(headers)
}

fn insert_header(headers: &mut HeaderMap, name: &str, value: &str) -> Result<()> {
    let name = HeaderName::from_bytes(name.as_bytes())
        .map_err(|_| Error::Config(format!("invalid header name: {name}")))?;
    let value = HeaderValue::from_str(value)
        .map_err(|_| Error::Config(format!("invalid value for header: {name}")))?;
    headers.insert(name, value);
    Ok(())
}

fn is_reserved(name: &str) -> bool {
    RESERVED_HEADERS
        .iter()
        .any(|reserved| name.eq_ignore_ascii_case(reserved))
}

fn capture_headers(response: &Response, captured: &mut BTreeMap<String, String>) {
    for name in CAPTURE_HEADERS {
        if let Some(value) = response.headers().get(*name)
            && let Ok(value) = value.to_str()
        {
            captured.insert((*name).to_string(), value.to_string());
        }
    }
}

fn redacted_url(url: &Url) -> String {
    let mut url = url.clone();
    if !url.username().is_empty() {
        let _ = url.set_username("redacted");
    }
    if url.password().is_some() {
        let _ = url.set_password(Some("redacted"));
    }
    url.set_query(None);
    url.set_fragment(None);
    url.to_string()
}

fn same_origin(left: &Url, right: &Url) -> bool {
    left.scheme() == right.scheme()
        && left.host_str() == right.host_str()
        && left.port_or_known_default() == right.port_or_known_default()
}

fn parse_content_range(value: &str) -> Option<(u64, u64, Option<u64>)> {
    let rest = value.trim().strip_prefix("bytes")?.trim();
    let (range, total) = rest.split_once('/')?;
    let total = if total.trim() == "*" {
        None
    } else {
        Some(total.trim().parse::<u64>().ok()?)
    };
    if range.trim() == "*" {
        return Some((0, 0, total));
    }
    let (start, end) = range.split_once('-')?;
    Some((
        start.trim().parse::<u64>().ok()?,
        end.trim().parse::<u64>().ok()?,
        total,
    ))
}

fn parse_u64(value: &str) -> Option<u64> {
    value.trim().parse::<u64>().ok()
}

fn retry_after(headers: &HeaderMap) -> Option<Duration> {
    let value = headers.get("retry-after")?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse::<u64>() {
        return Some(Duration::from_secs(seconds.min(60)));
    }
    let when = httpdate::parse_http_date(value).ok()?;
    let delay = when.duration_since(SystemTime::now()).unwrap_or_default();
    Some(delay.min(Duration::from_secs(60)))
}

fn backoff(attempt: u32) -> Duration {
    let base = 250u64.saturating_mul(1u64 << attempt.min(5));
    let jitter = SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| u64::from(elapsed.subsec_nanos()) % (base / 4 + 1))
        .unwrap_or(0);
    Duration::from_millis(base.saturating_add(jitter))
}

async fn sleep_or_cancel(duration: Duration, cancel: &CancellationToken) -> Result<()> {
    tokio::select! {
        _ = cancel.cancelled() => Err(Error::Cancelled),
        _ = tokio::time::sleep(duration) => Ok(()),
    }
}

fn proxy_from_config(config: &CoreConfig) -> Result<Option<reqwest::Proxy>> {
    let ProxySetting::Url(url) = config.proxy_setting() else {
        return Ok(None);
    };
    let mut proxy = reqwest::Proxy::all(&url)
        .map_err(|error| Error::Config(format!("invalid proxy URL: {error}")))?;
    if let Some(value) = config.network.no_proxy.as_deref()
        && let Some(no_proxy) = reqwest::NoProxy::from_string(value)
    {
        proxy = proxy.no_proxy(Some(no_proxy));
    }
    Ok(Some(proxy))
}

fn http_error(status: StatusCode, captured: &BTreeMap<String, String>) -> Error {
    let code = captured
        .get("x-error-code")
        .map(|code| format!(" ({code})"))
        .unwrap_or_default();
    Error::Backend(format!("HTTP {status}{code}"))
}

fn parse_digest(captured: &BTreeMap<String, String>) -> Option<Checksum> {
    if let Some(value) = captured.get("digest") {
        for part in value.split(',') {
            let Some((algorithm, encoded)) = part.trim().split_once('=') else {
                continue;
            };
            let algorithm = match algorithm.trim().to_ascii_lowercase().as_str() {
                "sha-256" | "sha256" => ChecksumAlgorithm::Sha256,
                "sha-512" | "sha512" => ChecksumAlgorithm::Sha512,
                "sha" | "sha-1" | "sha1" => ChecksumAlgorithm::Sha1,
                "md5" => ChecksumAlgorithm::Md5,
                _ => continue,
            };
            if let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(encoded.trim())
                && let Ok(checksum) = Checksum::new(algorithm, hex::encode(bytes))
            {
                return Some(checksum);
            }
        }
    }
    if let Some(value) = captured.get("content-md5")
        && let Ok(bytes) = base64::engine::general_purpose::STANDARD.decode(value.trim())
        && let Ok(checksum) = Checksum::new(ChecksumAlgorithm::Md5, hex::encode(bytes))
    {
        return Some(checksum);
    }
    None
}

fn strong_if_range(validator: &Validator) -> Option<String> {
    if let Some(etag) = &validator.etag
        && !etag.starts_with("W/")
    {
        return Some(etag.clone());
    }
    validator.last_modified.clone()
}

fn contiguous_end(completed: &[shaul_core::ByteRange]) -> u64 {
    let merged = merge_ranges(completed.to_vec());
    if merged.len() == 1 && merged[0].start == 0 {
        merged[0].end
    } else {
        0
    }
}

fn manifest_path(destination: &Path, value: &str) -> Option<PathBuf> {
    if shaul_core::validate_relative_path(value).is_err() {
        return None;
    }
    Some(destination.join(value))
}

fn path_for_manifest(destination: &Path, path: &Path) -> String {
    match path.strip_prefix(destination) {
        Ok(relative) => relative.to_string_lossy().replace('\\', "/"),
        Err(_) => path.to_string_lossy().to_string(),
    }
}

fn relative_path(destination: &Path, path: &Path) -> String {
    match path.strip_prefix(destination) {
        Ok(relative) => relative.to_string_lossy().replace('\\', "/"),
        Err(_) => path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "download".to_string()),
    }
}

fn resolve_final_path(
    request: &DownloadRequest,
    file: &ResourceFile,
    probe_filename: Option<&str>,
    default_name: &str,
) -> Result<(PathBuf, String)> {
    let single = request.resource.files.len() == 1;
    let response_name = if file.use_response_filename {
        probe_filename.map(sanitize_file_name)
    } else {
        None
    };
    let name = response_name
        .clone()
        .unwrap_or_else(|| default_name.to_string());

    if let Some(output) = &request.options.output {
        if single {
            if output.is_dir() {
                let relative = if file.use_response_filename {
                    name.clone()
                } else {
                    file.path.clone()
                };
                let path = output.join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
                return Ok((path.clone(), relative_path(&request.destination, &path)));
            }
            return Ok((output.clone(), relative_path(&request.destination, output)));
        }
        let path = output.join(file.path.replace('/', std::path::MAIN_SEPARATOR_STR));
        return Ok((path.clone(), relative_path(&request.destination, &path)));
    }

    let relative = if single && file.use_response_filename {
        name
    } else {
        file.path.clone()
    };
    let path = request
        .destination
        .join(relative.replace('/', std::path::MAIN_SEPARATOR_STR));
    Ok((path.clone(), relative_path(&request.destination, &path)))
}

async fn apply_conflict_policy(
    path: PathBuf,
    options: &shaul_core::ResolvedOptions,
) -> Result<PathBuf> {
    if !tokio::fs::try_exists(&path).await? {
        return Ok(path);
    }
    if options.overwrite {
        remove_if_exists(&path).await?;
        return Ok(path);
    }
    if options.rename_on_conflict {
        return unique_path(&path).await;
    }
    Err(Error::Backend(format!(
        "destination already exists: {} (use --force or --rename)",
        path.display()
    )))
}

async fn unique_path(path: &Path) -> Result<PathBuf> {
    let stem = path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "download".to_string());
    let extension = path
        .extension()
        .map(|extension| format!(".{}", extension.to_string_lossy()))
        .unwrap_or_default();
    for index in 1..10_000 {
        let candidate = path.with_file_name(format!("{stem}-{index}{extension}"));
        if !tokio::fs::try_exists(&candidate).await? {
            return Ok(candidate);
        }
    }
    Err(Error::Backend(
        "could not find a free destination name".to_string(),
    ))
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_millis() as u64)
        .unwrap_or(0)
}

async fn ensure_parent(path: &Path) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        tokio::fs::create_dir_all(parent).await?;
    }
    Ok(())
}

async fn remove_if_exists(path: &Path) -> Result<()> {
    match tokio::fs::remove_file(path).await {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(Error::Io(error)),
    }
}

async fn checkpoint_single(
    request: &DownloadRequest,
    task_resume: &mut TaskResume,
    key: &str,
    file_resume: &mut FileResume,
    offset: u64,
    part: &mut tokio::fs::File,
) -> Result<()> {
    // Make the bytes durable before the sidecar claims them; otherwise a
    // power loss can leave a manifest that over-claims the partial file.
    part.sync_all().await?;
    file_resume.completed = if offset > 0 {
        vec![shaul_core::ByteRange::new(0, offset)?]
    } else {
        Vec::new()
    };
    file_resume.normalize();
    task_resume
        .files
        .insert(key.to_string(), file_resume.clone());
    request.checkpoint.save(task_resume).await
}

fn spawn_progress_reporter(
    events: EventSink,
    task_id: TaskId,
    file: String,
    total: Option<u64>,
    downloaded: Arc<AtomicU64>,
    stop: CancellationToken,
) -> tokio::task::JoinHandle<()> {
    tokio::spawn(async move {
        let mut ticker = tokio::time::interval(Duration::from_millis(100));
        ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                _ = ticker.tick() => {
                    events.emit(EventKind::Progress {
                        task_id,
                        file: file.clone(),
                        downloaded_bytes: downloaded.load(Ordering::Relaxed),
                        total_bytes: total,
                    });
                }
                _ = stop.cancelled() => {
                    events.emit(EventKind::Progress {
                        task_id,
                        file,
                        downloaded_bytes: downloaded.load(Ordering::Relaxed),
                        total_bytes: total,
                    });
                    break;
                }
            }
        }
    })
}

fn effective_segment_size(total: u64, requested: u64, connections: usize) -> u64 {
    const MIN: u64 = 64 * 1024;
    let requested = requested.max(MIN);
    let fanout = (connections.max(1) as u64).saturating_mul(4);
    let target = total / fanout.max(1);
    requested.min(target.max(MIN))
}

struct TrackedPermit {
    permit: ConnectionPermit,
    active: Arc<AtomicU64>,
    telemetry: Arc<dyn Telemetry>,
}

impl TrackedPermit {
    fn new(
        permit: ConnectionPermit,
        active: Arc<AtomicU64>,
        telemetry: Arc<dyn Telemetry>,
    ) -> Self {
        let current = active.fetch_add(1, Ordering::SeqCst) + 1;
        telemetry.gauge(metrics::ACTIVE_CONNECTIONS, current as f64, &[]);
        Self {
            permit,
            active,
            telemetry,
        }
    }

    fn succeeded(&self) {
        self.permit.succeeded();
    }

    fn failed(&self) {
        self.permit.failed();
    }
}

impl Drop for TrackedPermit {
    fn drop(&mut self) {
        let current = self.active.fetch_sub(1, Ordering::SeqCst).saturating_sub(1);
        self.telemetry
            .gauge(metrics::ACTIVE_CONNECTIONS, current as f64, &[]);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    struct TestCheckpoint;

    #[async_trait]
    impl ResumeCheckpoint for TestCheckpoint {
        async fn save(&self, _resume: &TaskResume) -> Result<()> {
            Ok(())
        }
    }

    async fn spawn_counting_server(body: Vec<u8>) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_count = count.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let body = body.clone();
                let count = server_count.clone();
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4096];
                    let _ = socket.read(&mut buffer).await;
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        (format!("http://{addr}/seg.ts"), count)
    }

    async fn spawn_status_server(status_line: &'static str) -> (Url, tokio::task::JoinHandle<()>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                tokio::spawn(async move {
                    let mut buffer = [0u8; 4096];
                    let _ = socket.read(&mut buffer).await;
                    let response = format!(
                        "HTTP/1.1 {status_line}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n"
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                });
            }
        });
        (
            Url::parse(&format!("http://{addr}/seg.bin")).unwrap(),
            handle,
        )
    }

    #[tokio::test]
    async fn single_stream_failures_reduce_the_host_limit() {
        let (url, server) = spawn_status_server("500 Internal Server Error").await;
        let dir = tempfile::tempdir().unwrap();
        let mut config = CoreConfig::default();
        config.download.per_host_active = 2;
        let backend = HttpBackend::new(&config).unwrap();
        let mut options = config
            .resolve(dir.path(), &shaul_core::TaskOptions::default())
            .unwrap();
        options.retries = 0;
        let resource = Resource::http_file(url.clone(), options.request.clone(), None).unwrap();
        let request = DownloadRequest {
            task_id: uuid::Uuid::now_v7(),
            resource,
            destination: dir.path().to_path_buf(),
            options: options.clone(),
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(TestCheckpoint),
        };

        let error = backend
            .download_segment(
                &request,
                &options,
                &url,
                dir.path(),
                "seg.bin",
                Some(ByteRange::new(0, 4).unwrap()),
                &EventSink::default(),
            )
            .await;
        assert!(error.is_err());
        server.abort();

        let budget = Arc::clone(&backend.runtime().unwrap().budget);
        let cancel = CancellationToken::new();
        let _first = budget.acquire("127.0.0.1", &cancel).await.unwrap();
        let second = tokio::time::timeout(
            Duration::from_millis(50),
            budget.acquire("127.0.0.1", &cancel),
        )
        .await;
        assert!(
            second.is_err(),
            "a failed single-stream request must halve the host limit"
        );
    }

    #[tokio::test]
    async fn segment_downloads_send_one_get_without_a_probe() {
        let body = b"segment payload".to_vec();
        let (url, count) = spawn_counting_server(body.clone()).await;
        let url = url::Url::parse(&url).unwrap();
        let dir = tempfile::tempdir().unwrap();
        let config = CoreConfig::default();
        let backend = HttpBackend::new(&config).unwrap();
        let options = config
            .resolve(dir.path(), &shaul_core::TaskOptions::default())
            .unwrap();
        let resource = Resource::http_file(url.clone(), options.request.clone(), None).unwrap();
        let request = DownloadRequest {
            task_id: uuid::Uuid::now_v7(),
            resource,
            destination: dir.path().to_path_buf(),
            options: options.clone(),
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(TestCheckpoint),
        };

        let size = backend
            .download_segment(
                &request,
                &options,
                &url,
                dir.path(),
                "seg.ts",
                None,
                &EventSink::default(),
            )
            .await
            .unwrap();
        assert_eq!(size, body.len() as u64);
        assert_eq!(std::fs::read(dir.path().join("seg.ts")).unwrap(), body);
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            1,
            "a whole-object segment must not send a Range probe"
        );
    }

    #[tokio::test]
    async fn skips_the_probe_when_the_manifest_and_output_are_complete() {
        let body = b"already downloaded".to_vec();
        let (url, count) = spawn_counting_server(body.clone()).await;
        let url = url::Url::parse(&url).unwrap();
        let dir = tempfile::tempdir().unwrap();
        std::fs::write(dir.path().join("seg.ts"), &body).unwrap();
        let config = CoreConfig::default();
        let backend = HttpBackend::new(&config).unwrap();
        let options = config
            .resolve(dir.path(), &shaul_core::TaskOptions::default())
            .unwrap();
        let resource = Resource::http_file(url.clone(), options.request.clone(), None).unwrap();
        let mut resume = TaskResume::default();
        resume.files.insert(
            url.as_str().to_string(),
            FileResume {
                url: url.as_str().to_string(),
                final_path: "seg.ts".to_string(),
                part_path: "seg.ts.part".to_string(),
                validator: Validator::default(),
                total_size: Some(body.len() as u64),
                segment_size: 64 * 1024,
                completed: vec![ByteRange::new(0, body.len() as u64).unwrap()],
                checksum: None,
                metadata: std::collections::BTreeMap::new(),
                updated_at_ms: 0,
            },
        );
        let request = DownloadRequest {
            task_id: uuid::Uuid::now_v7(),
            resource,
            destination: dir.path().to_path_buf(),
            options,
            resume: Some(resume),
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(TestCheckpoint),
        };

        let outcome = backend.download(request).await.unwrap();
        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(dir.path().join("seg.ts")).unwrap(), body);
        assert_eq!(
            count.load(std::sync::atomic::Ordering::SeqCst),
            0,
            "a completed file must not be probed again"
        );
    }

    async fn spawn_tls_server(body: Vec<u8>) -> (String, tempfile::TempDir) {
        use std::net::{IpAddr, Ipv4Addr};
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;
        use tokio_rustls::TlsAcceptor;
        use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

        let mut params = rcgen::CertificateParams::new(Vec::new()).unwrap();
        params
            .subject_alt_names
            .push(rcgen::SanType::IpAddress(IpAddr::V4(Ipv4Addr::LOCALHOST)));
        let key = rcgen::KeyPair::generate().unwrap();
        let cert = params.self_signed(&key).unwrap();
        let cert_pem = cert.pem();
        let cert_der = CertificateDer::from(cert.der().to_vec());
        let key_der = PrivatePkcs8KeyDer::from(key.serialize_der());
        let config = tokio_rustls::rustls::ServerConfig::builder()
            .with_no_client_auth()
            .with_single_cert(vec![cert_der], key_der.into())
            .unwrap();
        let acceptor = TlsAcceptor::from(Arc::new(config));

        let cert_dir = tempfile::tempdir().unwrap();
        let cert_path = cert_dir.path().join("ca.pem");
        std::fs::write(&cert_path, cert_pem).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        tokio::spawn(async move {
            loop {
                let Ok((socket, _)) = listener.accept().await else {
                    return;
                };
                let acceptor = acceptor.clone();
                let body = body.clone();
                tokio::spawn(async move {
                    let Ok(mut stream) = acceptor.accept(socket).await else {
                        return;
                    };
                    let mut buffer = [0u8; 4096];
                    let _ = stream.read(&mut buffer).await;
                    let response = format!(
                        "HTTP/1.1 200 OK\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                    let _ = stream.shutdown().await;
                });
            }
        });
        (format!("https://127.0.0.1:{}/file", addr.port()), cert_dir)
    }

    async fn download_from_tls(url: &str, ca_certificate: Option<&std::path::Path>) -> Result<u64> {
        let dir = tempfile::tempdir().unwrap();
        let mut config = CoreConfig::default();
        config.network.retries = 0;
        config.network.timeout_secs = 5;
        config.network.ca_certificate = ca_certificate.map(std::path::Path::to_path_buf);
        let backend = HttpBackend::new(&config)?;
        let options = config
            .resolve(dir.path(), &shaul_core::TaskOptions::default())
            .unwrap();
        let url = Url::parse(url).unwrap();
        let resource = Resource::http_file(url.clone(), options.request.clone(), None).unwrap();
        let request = DownloadRequest {
            task_id: uuid::Uuid::now_v7(),
            resource,
            destination: dir.path().to_path_buf(),
            options: options.clone(),
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(TestCheckpoint),
        };
        let size = backend
            .download_segment(
                &request,
                &options,
                &url,
                dir.path(),
                "file.bin",
                None,
                &EventSink::default(),
            )
            .await?;
        assert_eq!(
            std::fs::read(dir.path().join("file.bin")).unwrap().len(),
            size as usize
        );
        Ok(size)
    }

    async fn spawn_proxy_server(
        status: &'static str,
        body: Vec<u8>,
    ) -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::TcpListener;

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_count = count.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut socket, _)) = listener.accept().await else {
                    return;
                };
                let body = body.clone();
                let count = server_count.clone();
                tokio::spawn(async move {
                    let mut buffer = [0u8; 8192];
                    let _ = socket.read(&mut buffer).await;
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = socket.write_all(response.as_bytes()).await;
                    let _ = socket.write_all(&body).await;
                });
            }
        });
        (format!("http://{addr}"), count)
    }

    async fn download_with_proxy(
        url: &str,
        proxy: &str,
        no_proxy: Option<&str>,
        ca_certificate: Option<&std::path::Path>,
    ) -> Result<u64> {
        let dir = tempfile::tempdir().unwrap();
        let mut config = CoreConfig::default();
        config.network.retries = 0;
        config.network.timeout_secs = 5;
        config.network.proxy = Some(proxy.to_string());
        config.network.no_proxy = no_proxy.map(str::to_string);
        config.network.ca_certificate = ca_certificate.map(std::path::Path::to_path_buf);
        let backend = HttpBackend::new(&config)?;
        let options = config
            .resolve(dir.path(), &shaul_core::TaskOptions::default())
            .unwrap();
        let url = Url::parse(url).unwrap();
        let resource = Resource::http_file(url.clone(), options.request.clone(), None).unwrap();
        let request = DownloadRequest {
            task_id: uuid::Uuid::now_v7(),
            resource,
            destination: dir.path().to_path_buf(),
            options: options.clone(),
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(TestCheckpoint),
        };
        backend
            .download_segment(
                &request,
                &options,
                &url,
                dir.path(),
                "file.bin",
                None,
                &EventSink::default(),
            )
            .await
    }

    #[tokio::test]
    async fn no_proxy_bypasses_the_configured_proxy() {
        let body = b"direct payload".to_vec();
        let (target, target_count) = spawn_counting_server(body.clone()).await;
        let (proxy, proxy_count) = spawn_proxy_server("502 Bad Gateway", Vec::new()).await;
        let size = download_with_proxy(&target, &proxy, Some("127.0.0.1"), None)
            .await
            .unwrap();
        assert_eq!(size, body.len() as u64);
        assert_eq!(target_count.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(proxy_count.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    #[tokio::test]
    async fn proxy_authentication_errors_are_reported() {
        let (target, target_count) = spawn_counting_server(b"unused".to_vec()).await;
        let (proxy, proxy_count) =
            spawn_proxy_server("407 Proxy Authentication Required", Vec::new()).await;
        let error = download_with_proxy(&target, &proxy, None, None)
            .await
            .unwrap_err();
        assert!(error.to_string().contains("407"), "{error}");
        assert_eq!(proxy_count.load(std::sync::atomic::Ordering::SeqCst), 1);
        assert_eq!(target_count.load(std::sync::atomic::Ordering::SeqCst), 0);
    }

    async fn spawn_connect_proxy() -> (String, Arc<std::sync::atomic::AtomicUsize>) {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        use tokio::net::{TcpListener, TcpStream};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let server_count = count.clone();
        tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    return;
                };
                let count = server_count.clone();
                tokio::spawn(async move {
                    let mut buffer = [0u8; 8192];
                    let Ok(read) = client.read(&mut buffer).await else {
                        return;
                    };
                    let request = String::from_utf8_lossy(&buffer[..read]).to_string();
                    let Some(target) = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                    else {
                        return;
                    };
                    let Ok(mut upstream) = TcpStream::connect(target).await else {
                        return;
                    };
                    count.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                    let _ = client
                        .write_all(b"HTTP/1.1 200 Connection Established\r\n\r\n")
                        .await;
                    let _ = tokio::io::copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        });
        (format!("http://{addr}"), count)
    }

    #[tokio::test]
    async fn https_uses_a_connect_tunnel_through_the_proxy() {
        let body = b"secure through proxy".to_vec();
        let (target, cert_dir) = spawn_tls_server(body.clone()).await;
        let (proxy, connect_count) = spawn_connect_proxy().await;
        let size =
            download_with_proxy(&target, &proxy, None, Some(&cert_dir.path().join("ca.pem")))
                .await
                .unwrap();
        assert_eq!(size, body.len() as u64);
        assert_eq!(connect_count.load(std::sync::atomic::Ordering::SeqCst), 1);
    }

    #[tokio::test]
    async fn ca_certificate_allows_a_private_https_server() {
        let body = b"secure payload".to_vec();
        let (url, cert_dir) = spawn_tls_server(body.clone()).await;
        let size = download_from_tls(&url, Some(&cert_dir.path().join("ca.pem")))
            .await
            .unwrap();
        assert_eq!(size, body.len() as u64);
    }

    #[tokio::test]
    async fn private_https_requires_a_ca_certificate() {
        let (url, _cert_dir) = spawn_tls_server(b"secure payload".to_vec()).await;
        assert!(download_from_tls(&url, None).await.is_err());
    }

    #[test]
    fn retry_after_accepts_seconds_and_http_dates() {
        let mut headers = HeaderMap::new();
        headers.insert("retry-after", HeaderValue::from_static("7"));
        assert_eq!(retry_after(&headers), Some(Duration::from_secs(7)));

        let when = SystemTime::now() + Duration::from_secs(30);
        headers.insert(
            "retry-after",
            HeaderValue::from_str(&httpdate::fmt_http_date(when)).unwrap(),
        );
        let delay = retry_after(&headers).unwrap();
        assert!(delay >= Duration::from_secs(25) && delay <= Duration::from_secs(60));

        headers.insert("retry-after", HeaderValue::from_static("not a date"));
        assert_eq!(retry_after(&headers), None);
    }

    #[test]
    fn manifest_paths_must_stay_relative() {
        let destination = std::path::Path::new("dest");
        assert_eq!(
            manifest_path(destination, "dir/file.bin"),
            Some(destination.join("dir/file.bin"))
        );
        assert_eq!(manifest_path(destination, "../escape.bin"), None);
        assert_eq!(manifest_path(destination, "/etc/passwd"), None);
        assert_eq!(manifest_path(destination, "C:/Windows/system.dll"), None);
    }

    #[test]
    fn reqwest_is_built_with_http2_support() {
        // `http2_prior_knowledge` only exists when reqwest's `http2` feature
        // is enabled.
        let _client = reqwest::Client::builder()
            .http2_prior_knowledge()
            .build()
            .unwrap();
    }

    #[test]
    fn proxy_configuration_distinguishes_disabled_and_ambient() {
        let mut config = CoreConfig::default();
        assert!(proxy_from_config(&config).unwrap().is_none());

        config.network.proxy = Some(String::new());
        assert_eq!(config.proxy_setting(), ProxySetting::Disabled);
        assert!(proxy_from_config(&config).unwrap().is_none());

        config.network.proxy = Some("http://127.0.0.1:8080".to_string());
        assert!(matches!(
            config.proxy_setting(),
            ProxySetting::Url(ref url) if url == "http://127.0.0.1:8080"
        ));
        assert!(proxy_from_config(&config).unwrap().is_some());
    }

    #[test]
    fn normalizes_standard_methods_and_rejects_head() {
        let post = shaul_core::RequestOptions {
            method: Some("post".to_string()),
            ..shaul_core::RequestOptions::default()
        };
        assert_eq!(configured_method(&post).unwrap(), Method::POST);

        let head = shaul_core::RequestOptions {
            method: Some("HEAD".to_string()),
            ..shaul_core::RequestOptions::default()
        };
        assert!(configured_method(&head).is_err());

        let body_only = shaul_core::RequestOptions {
            body: Some("payload".to_string()),
            ..shaul_core::RequestOptions::default()
        };
        assert_eq!(configured_method(&body_only).unwrap(), Method::POST);
    }

    #[test]
    fn custom_methods_keep_their_case() {
        let request = shaul_core::RequestOptions {
            method: Some("Purge".to_string()),
            ..shaul_core::RequestOptions::default()
        };
        assert_eq!(configured_method(&request).unwrap().as_str(), "Purge");
    }

    #[test]
    fn redirect_method_rules() {
        assert!(should_switch_to_get(&Method::POST, StatusCode::SEE_OTHER));
        assert!(should_switch_to_get(&Method::PUT, StatusCode::SEE_OTHER));
        assert!(!should_switch_to_get(&Method::HEAD, StatusCode::SEE_OTHER));
        assert!(should_switch_to_get(
            &Method::POST,
            StatusCode::MOVED_PERMANENTLY
        ));
        assert!(!should_switch_to_get(
            &Method::PUT,
            StatusCode::MOVED_PERMANENTLY
        ));
        assert!(!should_switch_to_get(
            &Method::POST,
            StatusCode::TEMPORARY_REDIRECT
        ));
        assert!(!should_switch_to_get(
            &Method::POST,
            StatusCode::PERMANENT_REDIRECT
        ));
    }

    fn validator(size: Option<u64>, etag: Option<&str>) -> Validator {
        Validator {
            etag: etag.map(str::to_string),
            last_modified: None,
            size,
        }
    }

    #[test]
    fn mirror_compatibility_requires_matching_size() {
        assert!(mirror_compatible(
            &validator(Some(10), Some("\"a\"")),
            &validator(Some(10), Some("\"a\"")),
            false
        ));
        assert!(!mirror_compatible(
            &validator(Some(10), None),
            &validator(Some(11), None),
            true
        ));
    }

    #[test]
    fn mirror_compatibility_uses_checksum_when_size_is_unknown() {
        assert!(!mirror_compatible(
            &validator(None, None),
            &validator(None, None),
            false
        ));
        assert!(mirror_compatible(
            &validator(None, None),
            &validator(None, None),
            true
        ));
    }

    #[test]
    fn segment_size_adapts_to_small_files() {
        let mib = 1024 * 1024;
        assert_eq!(effective_segment_size(16 * mib, 8 * mib, 8), 512 * 1024);
        assert_eq!(effective_segment_size(8 * 1024 * mib, 8 * mib, 8), 8 * mib);
        assert_eq!(effective_segment_size(1, 8 * mib, 8), 64 * 1024);
    }

    #[test]
    fn backoff_is_jittered_but_bounded() {
        let delay = backoff(0);
        assert!(delay >= Duration::from_millis(250));
        assert!(delay <= Duration::from_millis(312));
    }

    #[test]
    fn mirror_compatibility_rejects_different_strong_etags() {
        assert!(!mirror_compatible(
            &validator(Some(10), Some("\"a\"")),
            &validator(Some(10), Some("\"b\"")),
            false
        ));
        assert!(mirror_compatible(
            &validator(Some(10), Some("\"a\"")),
            &validator(Some(10), Some("\"b\"")),
            true
        ));
    }
}
