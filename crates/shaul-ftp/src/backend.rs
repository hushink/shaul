use std::collections::{BTreeMap, HashMap, VecDeque};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use percent_encoding::percent_decode_str;
use shaul_core::rate::{RateLimiter, RateLimiters};
use shaul_core::{
    Auth, BackendCapabilities, ByteRange, ConfigCell, ContentCache, CoreConfig, DownloadBackend,
    DownloadOutcome, DownloadRequest, Error, EventKind, EventSink, FileOutcome, FileResume,
    Resource, ResourceFile, ResourceKind, Result, TaskControl, TaskId, TaskResume, Validator,
    VerifyMode, merge_ranges, metrics, missing_ranges, part_path, sanitize_file_name, split_range,
};
use suppaftp::tokio::{AsyncRustlsConnector, AsyncRustlsFtpStream};
use suppaftp::types::FileType;
use suppaftp::{FtpError, Status};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio::sync::Mutex as AsyncMutex;
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::parser::{FTP_PROTOCOL, META_DIRECTORY, META_DIRECTORY_URL};

const READ_BUFFER_SIZE: usize = 64 * 1024;

/// Maximum directory nesting followed by an FTP directory download.
const MAX_DIRECTORY_DEPTH: usize = 8;
/// Maximum number of files accepted from one FTP directory download.
const MAX_DIRECTORY_FILES: usize = 10_000;

/// Resumable FTP backend with optional multi-connection range transfers.
pub struct FtpBackend {
    config: ConfigCell<CoreConfig>,
    rates: Arc<FtpRates>,
}

/// GCRA layers shared by every transfer this backend starts.
///
/// Global and per-host limiters are keyed by rate and live for the backend
/// instance, so concurrent tasks aggregate instead of each honoring the full
/// limit. Task limiters are shared by every file of one task and read the live
/// [`TaskControl`] rate.
#[derive(Default)]
struct FtpRates {
    global: StdMutex<HashMap<u64, Arc<RateLimiter>>>,
    hosts: StdMutex<HashMap<String, (u64, Arc<RateLimiter>)>>,
    tasks: StdMutex<HashMap<TaskId, (u64, Arc<RateLimiter>)>>,
}

impl FtpRates {
    fn limiters(
        &self,
        global_rate: Option<u64>,
        host_rate: Option<u64>,
        host: &str,
        task_id: TaskId,
        control: Option<&TaskControl>,
        task_rate: Option<u64>,
    ) -> RateLimiters {
        let global = global_rate.filter(|rate| *rate > 0).map(|rate| {
            let mut global = self
                .global
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            global
                .entry(rate)
                .or_insert_with(|| Arc::new(RateLimiter::new(rate)))
                .clone()
        });
        let host = host_rate.filter(|rate| *rate > 0).map(|rate| {
            let mut hosts = self
                .hosts
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match hosts.get(host) {
                Some((existing, limiter)) if *existing == rate => limiter.clone(),
                _ => {
                    let limiter = Arc::new(RateLimiter::new(rate));
                    hosts.insert(host.to_string(), (rate, limiter.clone()));
                    limiter
                }
            }
        });
        let task = match control {
            Some(control) => {
                let mut tasks = self
                    .tasks
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                Some(match tasks.get(&task_id) {
                    Some((0, limiter)) => limiter.clone(),
                    _ => {
                        let limiter = Arc::new(RateLimiter::shared(control.rate_limit_shared()));
                        tasks.insert(task_id, (0, limiter.clone()));
                        limiter
                    }
                })
            }
            None => task_rate.filter(|rate| *rate > 0).map(|rate| {
                let mut tasks = self
                    .tasks
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some((existing, limiter)) = tasks.get(&task_id)
                    && *existing == rate
                {
                    return limiter.clone();
                }
                let limiter = Arc::new(RateLimiter::new(rate));
                tasks.insert(task_id, (rate, limiter.clone()));
                limiter
            }),
        };
        RateLimiters::new(global, host, task)
    }
}

enum SegmentedFtpOutcome {
    /// The file was downloaded and finalized by the segmented path.
    Completed(DownloadOutcome),
    /// REST was advertised but failed; the caller must restart from zero.
    FallbackFromZero,
    /// The segmented path did not start; the caller continues unchanged.
    FallbackUnchanged,
}

enum SegmentError {
    RestUnsupported,
    Cancelled,
    Fatal(Error),
}

impl FtpBackend {
    /// Creates an FTP backend.
    pub fn new() -> Self {
        Self {
            config: ConfigCell::new(CoreConfig::default()),
            rates: Arc::new(FtpRates::default()),
        }
    }

    /// Build an FTP backend that follows `config` as it is updated at run
    /// time (currently the FTPS root certificate).
    pub fn with_config_cell(config: ConfigCell<CoreConfig>) -> Self {
        Self {
            config,
            rates: Arc::new(FtpRates::default()),
        }
    }

    /// Adds PEM root certificates used to verify explicit FTPS servers.
    ///
    /// Without this, FTPS uses the operating system trust store.
    pub fn with_ca_certificate(mut self, path: impl Into<PathBuf>) -> Self {
        let mut config = self.config.load().value.clone();
        config.network.ca_certificate = Some(path.into());
        self.config = ConfigCell::new(config);
        self
    }

    fn ca_certificate(&self) -> Option<PathBuf> {
        self.config.load().value.network.ca_certificate.clone()
    }

    async fn download_directory(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
        let url_text = request
            .resource
            .metadata
            .get(META_DIRECTORY_URL)
            .ok_or_else(|| Error::Backend("FTP directory resource has no URL".to_string()))?;
        let url = Url::parse(url_text)
            .map_err(|error| Error::Backend(format!("invalid FTP directory URL: {error}")))?;
        let implicit = url.scheme().eq_ignore_ascii_case("ftpsi");
        let secure = implicit || url.scheme().eq_ignore_ascii_case("ftps");
        if !url.scheme().eq_ignore_ascii_case("ftp") && !secure {
            return Err(Error::Backend(
                "FTP backend received a non-ftp directory URL".to_string(),
            ));
        }
        let host = url
            .host_str()
            .ok_or_else(|| Error::Backend("FTP URL has no host".to_string()))?
            .to_string();
        let port = url.port().unwrap_or(if implicit { 990 } else { 21 });
        let remote_root = percent_decode_str(url.path())
            .decode_utf8()
            .map_err(|_| Error::Backend("FTP path is not valid UTF-8".to_string()))?
            .into_owned();

        let ca_certificate = self.ca_certificate();
        let mut stream = connect_stream(
            &request,
            ca_certificate.as_deref(),
            secure,
            implicit,
            &host,
            port,
        )
        .await?;
        login_stream(&request, &mut stream).await?;
        let entries = collect_directory_entries(&mut stream, &request, &url, &remote_root).await?;
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.quit()).await;

        if entries.is_empty() {
            return Err(Error::Backend(
                "FTP directory contains no files".to_string(),
            ));
        }
        let mut files = Vec::new();
        for entry in entries {
            if request.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let sub_request = directory_file_request(&request, &entry);
            match self.download(sub_request).await? {
                DownloadOutcome::Completed(mut outcomes) => files.append(&mut outcomes),
                other => return Ok(other),
            }
        }
        Ok(DownloadOutcome::Completed(files))
    }

    #[allow(clippy::too_many_arguments)]
    async fn transfer_segmented(
        &self,
        request: &DownloadRequest,
        remote_path: &str,
        secure: bool,
        implicit: bool,
        host: &str,
        port: u16,
        final_path: &Path,
        part: &Path,
        key: &str,
        checksum: Option<shaul_core::Checksum>,
        validator: Validator,
        total: u64,
        completed: Vec<ByteRange>,
        task_resume: &mut TaskResume,
        rate: RateLimiters,
    ) -> Result<SegmentedFtpOutcome> {
        let chunk_size = effective_segment_size(
            total,
            request.options.segment_size,
            request.options.connections,
        );
        let mut chunks = Vec::new();
        for range in missing_ranges(total, &completed) {
            chunks.extend(split_range(range, chunk_size));
        }
        if chunks.len() < 2 {
            return Ok(SegmentedFtpOutcome::FallbackUnchanged);
        }

        let relative = relative_path(&request.destination, final_path);
        let mut file_resume = FileResume {
            url: key.to_string(),
            final_path: manifest_path(&request.destination, final_path),
            part_path: manifest_path(&request.destination, part),
            validator,
            total_size: Some(total),
            segment_size: chunk_size,
            completed,
            checksum,
            metadata: BTreeMap::new(),
            updated_at_ms: 0,
        };
        file_resume.normalize();

        if file_resume.completed.is_empty() {
            remove_if_exists(part).await?;
            tokio::fs::write(part, []).await?;
        }
        let handle = tokio::fs::OpenOptions::new().write(true).open(part).await?;
        shaul_core::preallocate(&handle, total).await?;
        handle.sync_all().await?;
        drop(handle);

        task_resume
            .files
            .insert(key.to_string(), file_resume.clone());
        request.checkpoint.save(task_resume).await?;

        let progress = Arc::new(AtomicU64::new(file_resume.completed_bytes()));
        request.events.emit(EventKind::FileStarted {
            task_id: request.task_id,
            file: relative.clone(),
            total_bytes: Some(total),
        });
        let progress_stop = CancellationToken::new();
        let _progress_guard = ProgressGuard(progress_stop.clone());
        let reporter = spawn_progress_reporter(
            request.events.clone(),
            request.task_id,
            relative,
            Some(total),
            progress.clone(),
            progress_stop.clone(),
        );

        let queue = Arc::new(StdMutex::new(VecDeque::from(chunks)));
        let state = Arc::new(AsyncMutex::new(task_resume.clone()));
        let checkpoint_lock = Arc::new(AsyncMutex::new(()));
        let rest_failed = Arc::new(AtomicBool::new(false));
        let child_cancel = request.cancel.child_token();
        let control = request.events.control(request.task_id);
        let ca_certificate = self.ca_certificate();
        let workers = request
            .options
            .connections
            .max(1)
            .min(queue.lock().map(|queue| queue.len()).unwrap_or(1));

        let mut set = tokio::task::JoinSet::new();
        for index in 0..workers {
            set.spawn(segmented_ftp_worker(
                request.clone(),
                remote_path.to_string(),
                secure,
                implicit,
                host.to_string(),
                port,
                part.to_path_buf(),
                key.to_string(),
                queue.clone(),
                state.clone(),
                checkpoint_lock.clone(),
                progress.clone(),
                child_cancel.clone(),
                rate.clone(),
                rest_failed.clone(),
                ca_certificate.clone(),
                control.clone(),
                index,
            ));
        }

        let mut first_error = None;
        while let Some(joined) = set.join_next().await {
            match joined {
                Ok(Ok(())) => {}
                Ok(Err(SegmentError::Cancelled)) => {}
                Ok(Err(SegmentError::RestUnsupported)) => {
                    rest_failed.store(true, Ordering::SeqCst);
                    child_cancel.cancel();
                }
                Ok(Err(SegmentError::Fatal(error))) => {
                    if first_error.is_none() {
                        first_error = Some(error);
                    }
                    child_cancel.cancel();
                }
                Err(error) => {
                    if first_error.is_none() {
                        first_error =
                            Some(Error::Other(format!("FTP segment worker failed: {error}")));
                    }
                    child_cancel.cancel();
                }
            }
        }
        progress_stop.cancel();
        let _ = reporter.await;
        *task_resume = state.lock().await.clone();

        if rest_failed.load(Ordering::SeqCst) {
            remove_if_exists(part).await?;
            tokio::fs::write(part, []).await?;
            task_resume.files.remove(key);
            request.checkpoint.save(task_resume).await?;
            return Ok(SegmentedFtpOutcome::FallbackFromZero);
        }
        if let Some(error) = first_error {
            return Err(error);
        }
        if request.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }

        let completed_now = task_resume
            .files
            .get(key)
            .map(FileResume::completed_bytes)
            .unwrap_or(0);
        if completed_now < total {
            return Err(Error::Backend(format!(
                "FTP transfer ended at {completed_now} of {total} bytes"
            )));
        }
        let handle = tokio::fs::OpenOptions::new().write(true).open(part).await?;
        handle.sync_all().await?;
        drop(handle);
        ensure_parent(final_path).await?;
        remove_if_exists(final_path).await?;
        tokio::fs::rename(part, final_path).await?;
        let actual_size = tokio::fs::metadata(final_path).await?.len();
        file_resume.completed = if actual_size > 0 {
            vec![ByteRange::new(0, actual_size)?]
        } else {
            Vec::new()
        };
        file_resume.total_size = Some(actual_size);
        file_resume.normalize();
        task_resume
            .files
            .insert(key.to_string(), file_resume.clone());
        request.checkpoint.save(task_resume).await?;
        let relative = relative_path(&request.destination, final_path);
        request.events.emit(EventKind::Progress {
            task_id: request.task_id,
            file: relative.clone(),
            downloaded_bytes: actual_size,
            total_bytes: Some(actual_size),
        });
        Ok(SegmentedFtpOutcome::Completed(DownloadOutcome::Completed(
            vec![FileOutcome::new(
                final_path.to_path_buf(),
                relative,
                actual_size,
                file_resume.checksum.clone(),
                false,
            )],
        )))
    }
}

#[allow(clippy::too_many_arguments)]
async fn segmented_ftp_worker(
    request: DownloadRequest,
    remote_path: String,
    secure: bool,
    implicit: bool,
    host: String,
    port: u16,
    part: PathBuf,
    key: String,
    queue: Arc<StdMutex<VecDeque<ByteRange>>>,
    state: Arc<AsyncMutex<TaskResume>>,
    checkpoint_lock: Arc<AsyncMutex<()>>,
    progress: Arc<AtomicU64>,
    cancel: CancellationToken,
    rate: RateLimiters,
    rest_failed: Arc<AtomicBool>,
    ca_certificate: Option<PathBuf>,
    control: Option<Arc<TaskControl>>,
    index: usize,
) -> std::result::Result<(), SegmentError> {
    let mut part_file = tokio::fs::OpenOptions::new()
        .write(true)
        .open(&part)
        .await
        .map_err(|error| SegmentError::Fatal(Error::Io(error)))?;
    let mut control_stream: Option<AsyncRustlsFtpStream> = None;
    loop {
        if cancel.is_cancelled() || rest_failed.load(Ordering::SeqCst) {
            break;
        }
        if let Some(control) = &control {
            while index >= control.connections() {
                if cancel.is_cancelled() {
                    return Ok(());
                }
                let empty = queue.lock().map(|queue| queue.is_empty()).unwrap_or(true);
                if empty {
                    return Ok(());
                }
                tokio::select! {
                    _ = control.wait_for_change() => {}
                    _ = cancel.cancelled() => return Ok(()),
                    _ = tokio::time::sleep(Duration::from_millis(100)) => {}
                }
            }
        }
        let chunk = {
            let mut queue = queue.lock().map_err(|_| {
                SegmentError::Fatal(Error::Other("FTP work queue poisoned".to_string()))
            })?;
            queue.pop_front()
        };
        let Some(chunk) = chunk else {
            break;
        };
        let start = usize::try_from(chunk.start).map_err(|_| {
            SegmentError::Fatal(Error::Backend("FTP offset is too large".to_string()))
        })?;
        if control_stream.is_none() {
            let mut fresh = connect_stream(
                &request,
                ca_certificate.as_deref(),
                secure,
                implicit,
                &host,
                port,
            )
            .await
            .map_err(SegmentError::Fatal)?;
            login_stream(&request, &mut fresh)
                .await
                .map_err(SegmentError::Fatal)?;
            control_stream = Some(fresh);
        }
        let stream = control_stream
            .as_mut()
            .expect("control connection was established");
        if start > 0 {
            stream
                .resume_transfer(start)
                .await
                .map_err(|error| SegmentError::Fatal(ftp_error(error)))?;
        }
        let transfer =
            tokio::time::timeout(request.options.timeout, stream.retr_as_stream(&remote_path))
                .await;
        let mut transfer = match transfer {
            Ok(Ok(transfer)) => transfer,
            Ok(Err(error)) => {
                if start > 0 {
                    rest_failed.store(true, Ordering::SeqCst);
                    cancel.cancel();
                    return Err(SegmentError::RestUnsupported);
                }
                return Err(SegmentError::Fatal(ftp_error(error)));
            }
            Err(_) => {
                return Err(SegmentError::Fatal(Error::Backend(
                    "FTP RETR timed out".to_string(),
                )));
            }
        };
        part_file
            .seek(SeekFrom::Start(chunk.start))
            .await
            .map_err(|error| SegmentError::Fatal(Error::Io(error)))?;
        let mut remaining = chunk.len();
        let mut buffer = vec![0u8; READ_BUFFER_SIZE];
        while remaining > 0 {
            let want = remaining.min(buffer.len() as u64) as usize;
            let read = tokio::select! {
                _ = cancel.cancelled() => return Err(SegmentError::Cancelled),
                result = tokio::time::timeout(
                    request.options.timeout,
                    transfer.read(&mut buffer[..want]),
                ) => match result {
                    Ok(result) => result.map_err(|error| {
                        SegmentError::Fatal(Error::Backend(format!("FTP read: {error}")))
                    })?,
                    Err(_) => {
                        return Err(SegmentError::Fatal(Error::Backend(
                            "FTP read timed out".to_string(),
                        )));
                    }
                },
            };
            if read == 0 {
                return Err(SegmentError::Fatal(Error::Backend(
                    "FTP range ended before the requested offset was reached".to_string(),
                )));
            }
            rate.throttle(read as u64, &cancel)
                .await
                .map_err(SegmentError::Fatal)?;
            part_file
                .write_all(&buffer[..read])
                .await
                .map_err(|error| SegmentError::Fatal(Error::Io(error)))?;
            progress.fetch_add(read as u64, Ordering::Relaxed);
            remaining -= read as u64;
        }
        // The range is complete. Finish the transfer so the data connection is
        // closed and the server's 226/426 reply is consumed before the next
        // chunk reuses this control connection. A 426 is expected when the
        // range stopped before EOF; both replies leave the connection usable.
        let finished = tokio::time::timeout(request.options.timeout, transfer.finish()).await;
        match finished {
            Ok(Ok(())) => {}
            Ok(Err(FtpError::UnexpectedResponse(response)))
                if response.status == Status::TransferAborted => {}
            _ => {
                // A timed-out or broken `finish` may leave the reply unread;
                // reconnect instead of desynchronising the next command.
                control_stream = None;
            }
        }
        part_file
            .sync_all()
            .await
            .map_err(|error| SegmentError::Fatal(Error::Io(error)))?;
        let snapshot = {
            let _guard = checkpoint_lock.lock().await;
            let mut state = state.lock().await;
            if let Some(entry) = state.files.get_mut(&key) {
                entry.completed.push(chunk);
                entry.normalize();
            }
            state.clone()
        };
        request
            .checkpoint
            .save(&snapshot)
            .await
            .map_err(SegmentError::Fatal)?;
    }
    Ok(())
}

fn contiguous_end(completed: &[ByteRange]) -> u64 {
    let merged = merge_ranges(completed.to_vec());
    if merged.len() == 1 && merged[0].start == 0 {
        merged[0].end
    } else {
        0
    }
}

fn effective_segment_size(total: u64, requested: u64, connections: usize) -> u64 {
    const MIN: u64 = 64 * 1024;
    let requested = requested.max(MIN);
    let fanout = (connections.max(1) as u64).saturating_mul(4);
    let target = total / fanout.max(1);
    requested.min(target.max(MIN))
}

struct RemoteFile {
    url: Url,
    relative: String,
}

async fn collect_directory_entries(
    stream: &mut AsyncRustlsFtpStream,
    request: &DownloadRequest,
    base: &Url,
    remote_root: &str,
) -> Result<Vec<RemoteFile>> {
    let mut pending = vec![(
        remote_root.to_string(),
        String::new(),
        String::new(),
        0_usize,
    )];
    let mut files = Vec::new();
    while let Some((directory, raw_prefix, local_prefix, depth)) = pending.pop() {
        if depth > MAX_DIRECTORY_DEPTH {
            return Err(Error::Backend(format!(
                "FTP directory nesting exceeds {MAX_DIRECTORY_DEPTH} levels"
            )));
        }
        if request.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let lines = list_directory_lines(stream, &directory, request.options.timeout).await?;
        for line in lines {
            let Ok(entry) = suppaftp::list::File::from_str(&line) else {
                continue;
            };
            let name = entry.name();
            if !safe_listing_name(name) {
                continue;
            }
            let local_name = sanitize_file_name(name);
            if local_name.is_empty() {
                continue;
            }
            let raw_relative = join_relative(&raw_prefix, name);
            let local_relative = join_relative(&local_prefix, &local_name);
            let remote = join_ftp_path(&directory, name);
            if entry.is_directory() {
                pending.push((remote, raw_relative, local_relative, depth + 1));
            } else if entry.is_file() {
                if files.len() >= MAX_DIRECTORY_FILES {
                    return Err(Error::Backend(format!(
                        "FTP directory contains more than {MAX_DIRECTORY_FILES} files"
                    )));
                }
                files.push(RemoteFile {
                    url: ftp_file_url(base, &raw_relative)?,
                    relative: local_relative,
                });
            }
        }
    }
    files.sort_by(|left, right| left.relative.cmp(&right.relative));
    Ok(files)
}

fn directory_file_request(request: &DownloadRequest, entry: &RemoteFile) -> DownloadRequest {
    let mut options = request.options.clone();
    options.output = None;
    DownloadRequest {
        task_id: request.task_id,
        resource: Resource {
            kind: ResourceKind::Custom {
                protocol: FTP_PROTOCOL.to_string(),
            },
            name: entry.relative.clone(),
            files: vec![ResourceFile {
                path: entry.relative.clone(),
                url: entry.url.clone(),
                size: None,
                checksum: None,
                headers: Vec::new(),
                metadata: BTreeMap::new(),
                use_response_filename: false,
            }],
            request: request.resource.request.clone(),
            checksum: None,
            revision: None,
            metadata: BTreeMap::new(),
        },
        destination: request.destination.clone(),
        options,
        resume: request.resume.clone(),
        cancel: request.cancel.clone(),
        events: request.events.clone(),
        checkpoint: request.checkpoint.clone(),
    }
}

fn ftp_file_url(base: &Url, relative: &str) -> Result<Url> {
    let mut url = base.clone();
    {
        let mut segments = url
            .path_segments_mut()
            .map_err(|_| Error::Backend("FTP directory URL cannot hold a path".to_string()))?;
        segments.pop_if_empty();
        for segment in relative.split('/') {
            segments.push(segment);
        }
    }
    Ok(url)
}

fn join_relative(prefix: &str, name: &str) -> String {
    if prefix.is_empty() {
        name.to_string()
    } else {
        format!("{prefix}/{name}")
    }
}

fn join_ftp_path(directory: &str, name: &str) -> String {
    if directory.is_empty() {
        format!("/{name}")
    } else if directory.ends_with('/') {
        format!("{directory}{name}")
    } else {
        format!("{directory}/{name}")
    }
}

async fn list_directory_lines(
    stream: &mut AsyncRustlsFtpStream,
    directory: &str,
    timeout: Duration,
) -> Result<Vec<String>> {
    let listing = tokio::time::timeout(timeout, stream.mlsd(Some(directory)))
        .await
        .map_err(|_| Error::Backend("FTP directory listing timed out".to_string()))?;
    match listing {
        Ok(lines) if !lines.is_empty() => Ok(lines),
        _ => tokio::time::timeout(timeout, stream.list(Some(directory)))
            .await
            .map_err(|_| Error::Backend("FTP directory listing timed out".to_string()))?
            .map_err(ftp_error),
    }
}

fn safe_listing_name(name: &str) -> bool {
    !name.is_empty()
        && name != "."
        && name != ".."
        && !name.contains('/')
        && !name.contains('\\')
        && !name.chars().any(char::is_control)
}

/// Uses the control connection's peer address for passive data connections.
///
/// A malicious FTP server can put any address in its PASV reply (FTP bounce);
/// connecting there would let it steer shaul towards arbitrary hosts. The
/// advertised port is kept because the server chooses it. Proxied data
/// connections keep the advertised address so the proxy can reach it.
fn passive_data_address(
    control: Option<SocketAddr>,
    advertised: SocketAddr,
    proxied: bool,
) -> SocketAddr {
    match control {
        Some(control) if !proxied => SocketAddr::new(control.ip(), advertised.port()),
        _ => advertised,
    }
}

impl Default for FtpBackend {
    fn default() -> Self {
        Self::new()
    }
}

#[async_trait]
impl DownloadBackend for FtpBackend {
    fn name(&self) -> &'static str {
        "ftp"
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::new(false, true, false)
    }

    fn supports(&self, resource: &Resource) -> bool {
        matches!(
            &resource.kind,
            ResourceKind::Custom { protocol } if protocol == FTP_PROTOCOL
        )
    }

    async fn download(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
        if request.resource.files.is_empty()
            && request
                .resource
                .metadata
                .get(META_DIRECTORY)
                .map(String::as_str)
                == Some("true")
        {
            return self.download_directory(request).await;
        }
        if request.resource.files.len() != 1 {
            return Err(Error::Backend(
                "FTP resources must contain exactly one file".to_string(),
            ));
        }
        let file = request
            .resource
            .files
            .first()
            .ok_or_else(|| Error::Backend("FTP resource has no file".to_string()))?
            .clone();
        let url = file.url.clone();
        let implicit = url.scheme().eq_ignore_ascii_case("ftpsi");
        let secure = implicit || url.scheme().eq_ignore_ascii_case("ftps");
        if !url.scheme().eq_ignore_ascii_case("ftp") && !secure {
            return Err(Error::Backend(
                "FTP backend received a non-ftp URL".to_string(),
            ));
        }
        let host = url
            .host_str()
            .ok_or_else(|| Error::Backend("FTP URL has no host".to_string()))?
            .to_string();
        let port = url.port().unwrap_or(if implicit { 990 } else { 21 });
        let remote_path = percent_decode_str(url.path())
            .decode_utf8()
            .map_err(|_| Error::Backend("FTP path is not valid UTF-8".to_string()))?
            .into_owned();
        if remote_path.is_empty() || remote_path.ends_with('/') {
            return Err(Error::Backend(
                "FTP backend needs a file path, not a directory".to_string(),
            ));
        }

        let checksum = request
            .options
            .checksum
            .clone()
            .or_else(|| file.checksum.clone());
        if request.options.verify == VerifyMode::Require && checksum.is_none() {
            return Err(Error::ChecksumMissing);
        }

        let control = request.events.control(request.task_id);
        let rates = self.rates.limiters(
            request.options.rate_limit,
            request.options.per_host_rate_limit,
            &host,
            request.task_id,
            control.as_deref(),
            request.options.task_rate_limit,
        );

        let (base_final, relative) = resolve_final_path(&request, &file)?;
        let key = url.as_str().to_string();
        let mut task_resume = request.resume.clone().unwrap_or_default();
        let stored = task_resume.files.get(&key).cloned();
        let base_manifest = manifest_path(&request.destination, &base_final);

        // A complete output from an interrupted run needs no network. Check it
        // before the conflict policy, which would otherwise reject the
        // existing file even though the manifest says this task wrote it.
        if let Some(stored) = stored.as_ref()
            && stored.is_complete()
            && stored.final_path == base_manifest
            && let Some(total) = stored.total_size
            && tokio::fs::try_exists(&base_final).await?
        {
            let size = tokio::fs::metadata(&base_final).await?.len();
            if size == total {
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
                return Ok(DownloadOutcome::Completed(vec![FileOutcome::new(
                    base_final,
                    relative,
                    size,
                    stored.checksum.clone().or_else(|| checksum.clone()),
                    false,
                )]));
            }
        }

        // While partial data proves this task owns the resume state, keep the
        // stored output path even when --rename is set; renaming would move
        // the final path and orphan the partial file.
        let base_part = part_path(&base_final);
        let resume_path_matches = stored
            .as_ref()
            .is_some_and(|stored| stored.final_path == base_manifest)
            && tokio::fs::try_exists(&base_part).await?;
        let final_path = if resume_path_matches {
            base_final
        } else {
            apply_conflict_policy(base_final, &request.options).await?
        };
        let part = part_path(&final_path);

        let ca_certificate = self.ca_certificate();
        let (mut stream, size, last_modified) = connect_and_probe(
            &request,
            ca_certificate.as_deref(),
            secure,
            implicit,
            &host,
            port,
            &remote_path,
        )
        .await?;
        let total = size;
        if request.options.disk_space_check
            && let Some(total) = total
        {
            shaul_core::ensure_free_space(&request.destination, total)?;
        }
        if request.options.content_cache
            && let (Some(checksum), Some(size)) = (checksum.as_ref(), total)
            && let Ok(cache) = ContentCache::new(&request.options.content_cache_dir)
        {
            match cache.lookup_verified(checksum, size).await {
                Ok(Some(cached)) => match cache.materialize(&cached, &final_path, size).await {
                    Ok(()) => {
                        let relative = relative_path(&request.destination, &final_path);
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
                        return Ok(DownloadOutcome::Completed(vec![FileOutcome::new(
                            final_path,
                            relative,
                            size,
                            Some(checksum.clone()),
                            true,
                        )]));
                    }
                    Err(error) => warning(
                        &request,
                        format!("could not materialize cached file: {error}"),
                    ),
                },
                Ok(None) => request
                    .events
                    .telemetry()
                    .counter(metrics::CACHE_MISSES, 1, &[]),
                Err(error) => warning(&request, format!("could not read content cache: {error}")),
            }
        }
        let validator = Validator {
            etag: None,
            last_modified,
            size: total,
        };
        let resume_valid = request.options.resume
            && stored
                .as_ref()
                .map(|stored| !stored.validator.is_empty() && stored.validator.matches(&validator))
                .unwrap_or(false);

        ensure_parent(&final_path).await?;
        let existing_len = tokio::fs::metadata(&part)
            .await
            .ok()
            .map(|metadata| metadata.len())
            .unwrap_or(0);
        let stored_completed = if resume_valid {
            stored
                .as_ref()
                .map(|stored| stored.completed.clone())
                .unwrap_or_default()
        } else {
            Vec::new()
        };
        let mut offset = contiguous_end(&stored_completed)
            .min(existing_len)
            .min(total.unwrap_or(u64::MAX));

        if request.options.connections > 1
            && let Some(total) = total
            && total > 0
        {
            let completed = if resume_valid {
                let ranges = stored
                    .as_ref()
                    .map(|stored| stored.completed.clone())
                    .unwrap_or_default();
                shaul_core::range::clamp_to_len(&ranges, existing_len.min(total))
            } else {
                Vec::new()
            };
            let chunk_size = effective_segment_size(
                total,
                request.options.segment_size,
                request.options.connections,
            );
            let chunk_count: usize = missing_ranges(total, &completed)
                .into_iter()
                .map(|range| split_range(range, chunk_size).len())
                .sum();
            let rest_supported = chunk_count >= 2
                && matches!(
                    tokio::time::timeout(request.options.timeout, stream.feat()).await,
                    Ok(Ok(features)) if features.contains_key("REST")
                );
            if rest_supported {
                match self
                    .transfer_segmented(
                        &request,
                        &remote_path,
                        secure,
                        implicit,
                        &host,
                        port,
                        &final_path,
                        &part,
                        &key,
                        checksum.clone(),
                        validator.clone(),
                        total,
                        completed,
                        &mut task_resume,
                        rates.clone(),
                    )
                    .await?
                {
                    SegmentedFtpOutcome::Completed(outcome) => return Ok(outcome),
                    SegmentedFtpOutcome::FallbackFromZero => {
                        warning(
                            &request,
                            "FTP server advertised REST but rejected it; restarting with a single stream",
                        );
                        offset = 0;
                    }
                    SegmentedFtpOutcome::FallbackUnchanged => {}
                }
            }
        }

        if offset == 0 {
            remove_if_exists(&part).await?;
            tokio::fs::write(&part, []).await?;
        } else {
            let file = tokio::fs::OpenOptions::new()
                .write(true)
                .open(&part)
                .await?;
            file.set_len(offset).await?;
        }
        let mut part_file = tokio::fs::OpenOptions::new()
            .write(true)
            .open(&part)
            .await?;
        if let Some(total) = total {
            shaul_core::preallocate(&part_file, total).await?;
        }
        part_file.seek(SeekFrom::Start(offset)).await?;

        let mut file_resume = FileResume {
            url: key.clone(),
            final_path: manifest_path(&request.destination, &final_path),
            part_path: manifest_path(&request.destination, &part),
            validator: validator.clone(),
            total_size: total,
            segment_size: request.options.segment_size,
            completed: if offset > 0 {
                vec![ByteRange::new(0, offset)?]
            } else {
                Vec::new()
            },
            checksum: checksum.clone(),
            metadata: Default::default(),
            updated_at_ms: 0,
        };
        file_resume.normalize();
        task_resume.files.insert(key.clone(), file_resume.clone());
        request.checkpoint.save(&task_resume).await?;

        let progress = Arc::new(AtomicU64::new(offset));
        request.events.emit(EventKind::FileStarted {
            task_id: request.task_id,
            file: relative.clone(),
            total_bytes: total,
        });
        let progress_stop = CancellationToken::new();
        let _progress_guard = ProgressGuard(progress_stop.clone());
        let reporter = spawn_progress_reporter(
            request.events.clone(),
            request.task_id,
            relative.clone(),
            total,
            progress.clone(),
            progress_stop.clone(),
        );

        let resume_offset = usize::try_from(offset)
            .map_err(|_| Error::Backend("FTP resume offset is too large".to_string()))?;
        stream
            .resume_transfer(resume_offset)
            .await
            .map_err(ftp_error)?;
        let mut resume_rejected = false;
        let mut transfer = loop {
            let result =
                tokio::time::timeout(request.options.timeout, stream.retr_as_stream(&remote_path))
                    .await;
            match result {
                Ok(Ok(transfer)) => break transfer,
                Ok(Err(error)) if offset > 0 && !resume_rejected => {
                    tracing::warn!(
                        %error,
                        "FTP server rejected the resume offset; restarting from zero"
                    );
                    warning(
                        &request,
                        format!(
                            "FTP server rejected resume at offset {offset}; restarting from zero"
                        ),
                    );
                    resume_rejected = true;
                    offset = 0;
                    part_file.set_len(0).await?;
                    if let Some(total) = total {
                        shaul_core::preallocate(&part_file, total).await?;
                    }
                    part_file.seek(SeekFrom::Start(0)).await?;
                    progress.store(0, Ordering::Relaxed);
                    file_resume.completed.clear();
                    file_resume.normalize();
                    task_resume.files.insert(key.clone(), file_resume.clone());
                    request.checkpoint.save(&task_resume).await?;
                    let ca_certificate = self.ca_certificate();
                    match connect_and_probe(
                        &request,
                        ca_certificate.as_deref(),
                        secure,
                        implicit,
                        &host,
                        port,
                        &remote_path,
                    )
                    .await
                    {
                        Ok((new_stream, _, _)) => stream = new_stream,
                        Err(error) => {
                            progress_stop.cancel();
                            let _ = reporter.await;
                            return Err(error);
                        }
                    }
                }
                Ok(Err(error)) => {
                    progress_stop.cancel();
                    let _ = reporter.await;
                    return Err(ftp_error(error));
                }
                Err(_) => {
                    progress_stop.cancel();
                    let _ = reporter.await;
                    return Err(Error::Backend("FTP RETR timed out".to_string()));
                }
            }
        };

        let limiter = rates;
        let mut buffer = vec![0u8; READ_BUFFER_SIZE];
        let mut since_checkpoint = 0u64;
        loop {
            let read = tokio::select! {
                _ = request.cancel.cancelled() => {
                    checkpoint(&request, &mut task_resume, &mut file_resume, offset).await?;
                    part_file.sync_all().await?;
                    progress_stop.cancel();
                    let _ = reporter.await;
                    return Err(Error::Cancelled);
                }
                result = tokio::time::timeout(
                    request.options.timeout,
                    transfer.read(&mut buffer),
                ) => match result {
                    Ok(result) => result.map_err(|error| Error::Backend(format!("FTP read: {error}")))?,
                    Err(_) => {
                        checkpoint(&request, &mut task_resume, &mut file_resume, offset).await?;
                        part_file.sync_all().await?;
                        progress_stop.cancel();
                        let _ = reporter.await;
                        return Err(Error::Backend("FTP read timed out".to_string()));
                    }
                },
            };
            if read == 0 {
                break;
            }
            part_file.write_all(&buffer[..read]).await?;
            offset += read as u64;
            progress.fetch_add(read as u64, Ordering::Relaxed);
            if let Err(error) = limiter.throttle(read as u64, &request.cancel).await {
                checkpoint(&request, &mut task_resume, &mut file_resume, offset).await?;
                part_file.sync_all().await?;
                progress_stop.cancel();
                let _ = reporter.await;
                return Err(error);
            }
            since_checkpoint += read as u64;
            if since_checkpoint >= request.options.segment_size {
                checkpoint(&request, &mut task_resume, &mut file_resume, offset).await?;
                since_checkpoint = 0;
            }
        }
        part_file.flush().await?;
        part_file.sync_all().await?;
        match tokio::time::timeout(request.options.timeout, transfer.finish()).await {
            Ok(Ok(())) => {}
            Ok(Err(error)) => {
                progress_stop.cancel();
                let _ = reporter.await;
                return Err(ftp_error(error));
            }
            Err(_) => {
                progress_stop.cancel();
                let _ = reporter.await;
                return Err(Error::Backend(
                    "FTP transfer completion timed out".to_string(),
                ));
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(2), stream.quit()).await;
        progress_stop.cancel();
        let _ = reporter.await;

        if let Some(total) = total
            && offset != total
        {
            return Err(Error::Backend(format!(
                "FTP transfer ended at {offset} of {total} bytes"
            )));
        }

        ensure_parent(&final_path).await?;
        remove_if_exists(&final_path).await?;
        tokio::fs::rename(&part, &final_path).await?;
        let actual_size = tokio::fs::metadata(&final_path).await?.len();

        file_resume.completed = if actual_size > 0 {
            vec![ByteRange::new(0, actual_size)?]
        } else {
            Vec::new()
        };
        file_resume.total_size = Some(actual_size);
        file_resume.normalize();
        task_resume.files.insert(key, file_resume);
        request.checkpoint.save(&task_resume).await?;

        request.events.emit(EventKind::Progress {
            task_id: request.task_id,
            file: relative.clone(),
            downloaded_bytes: actual_size,
            total_bytes: Some(actual_size),
        });
        Ok(DownloadOutcome::Completed(vec![FileOutcome::new(
            final_path,
            relative,
            actual_size,
            checksum,
            false,
        )]))
    }
}

async fn connect_and_probe(
    request: &DownloadRequest,
    ca_certificate: Option<&Path>,
    secure: bool,
    implicit: bool,
    host: &str,
    port: u16,
    remote_path: &str,
) -> Result<(AsyncRustlsFtpStream, Option<u64>, Option<String>)> {
    let mut stream = connect_stream(request, ca_certificate, secure, implicit, host, port).await?;
    login_stream(request, &mut stream).await?;
    let size = tokio::time::timeout(request.options.timeout, stream.size(remote_path))
        .await
        .ok()
        .and_then(|result| result.ok())
        .map(|size| size as u64);
    let last_modified = tokio::time::timeout(request.options.timeout, stream.mdtm(remote_path))
        .await
        .ok()
        .and_then(|result| result.ok())
        .map(|time| time.to_string());
    Ok((stream, size, last_modified))
}

async fn connect_stream(
    request: &DownloadRequest,
    ca_certificate: Option<&Path>,
    secure: bool,
    implicit: bool,
    host: &str,
    port: u16,
) -> Result<AsyncRustlsFtpStream> {
    let tcp = shaul_core::net::connect_tcp(
        host,
        port,
        request.options.proxy.as_ref(),
        &request.options.no_proxy,
        request.options.connect_timeout,
    )
    .await?;
    let control_address = tcp.peer_addr().ok();
    let connect = async {
        if implicit {
            let connector = tls_connector(ca_certificate)?;
            AsyncRustlsFtpStream::connect_secure_implicit_with_stream(tcp, connector, host)
                .await
                .map_err(ftp_error)
        } else {
            AsyncRustlsFtpStream::connect_with_stream(tcp)
                .await
                .map_err(ftp_error)
        }
    };
    let mut stream = tokio::time::timeout(request.options.connect_timeout, connect)
        .await
        .map_err(|_| Error::Backend("FTP connection timed out".to_string()))??;
    let data_proxy = request.options.proxy.clone();
    let data_no_proxy = request.options.no_proxy.clone();
    let data_timeout = request.options.connect_timeout;
    let proxied = data_proxy.is_some();
    stream = stream.passive_stream_builder(move |address| {
        let address = passive_data_address(control_address, address, proxied);
        let proxy = data_proxy.clone();
        let no_proxy = data_no_proxy.clone();
        Box::pin(async move {
            shaul_core::net::connect_tcp(
                &address.ip().to_string(),
                address.port(),
                proxy.as_ref(),
                &no_proxy,
                data_timeout,
            )
            .await
            .map_err(|error| FtpError::ConnectionError(std::io::Error::other(error.to_string())))
        })
    });
    if implicit {
        tokio::time::timeout(request.options.timeout, async {
            stream
                .custom_command("PBSZ 0", &[Status::CommandOk])
                .await?;
            stream
                .custom_command("PROT P", &[Status::CommandOk])
                .await?;
            Ok::<(), FtpError>(())
        })
        .await
        .map_err(|_| Error::Backend("FTP protection negotiation timed out".to_string()))?
        .map_err(ftp_error)?;
    } else if secure {
        let connector = tls_connector(ca_certificate)?;
        stream = tokio::time::timeout(
            request.options.connect_timeout,
            stream.into_secure(connector, host),
        )
        .await
        .map_err(|_| Error::Backend("FTP TLS handshake timed out".to_string()))?
        .map_err(ftp_error)?;
    }
    Ok(stream)
}

async fn login_stream(request: &DownloadRequest, stream: &mut AsyncRustlsFtpStream) -> Result<()> {
    let (username, password) = ftp_auth(request)?;
    tokio::time::timeout(request.options.timeout, async {
        stream.login(username, password).await?;
        stream.transfer_type(FileType::Binary).await?;
        Ok::<(), FtpError>(())
    })
    .await
    .map_err(|_| Error::Backend("FTP login timed out".to_string()))?
    .map_err(ftp_error)
}

/// Builds a rustls connector from the operating-system trust store plus any
/// PEM certificates supplied through `network.ca_certificate`.
fn tls_connector(ca_certificate: Option<&Path>) -> Result<AsyncRustlsConnector> {
    let mut roots = rustls::RootCertStore::empty();
    let native = rustls_native_certs::load_native_certs();
    for cert in native.certs {
        if let Err(error) = roots.add(cert) {
            tracing::debug!(%error, "ignoring an invalid native root certificate");
        }
    }
    if let Some(path) = ca_certificate {
        let pem = std::fs::read(path).map_err(|error| {
            Error::Config(format!(
                "could not read CA certificate {}: {error}",
                path.display()
            ))
        })?;
        use rustls_pki_types::CertificateDer;
        use rustls_pki_types::pem::PemObject;

        let mut added = false;
        for cert in CertificateDer::pem_slice_iter(&pem) {
            let cert = cert.map_err(|error| {
                Error::Config(format!(
                    "invalid CA certificate {}: {error}",
                    path.display()
                ))
            })?;
            roots.add(cert).map_err(|error| {
                Error::Config(format!(
                    "invalid CA certificate {}: {error}",
                    path.display()
                ))
            })?;
            added = true;
        }
        if !added {
            return Err(Error::Config(format!(
                "CA certificate {} contains no certificates",
                path.display()
            )));
        }
    }
    if roots.is_empty() {
        return Err(Error::Config(
            "no TLS root certificates are available for FTPS".to_string(),
        ));
    }
    let config = rustls::ClientConfig::builder()
        .with_root_certificates(roots)
        .with_no_client_auth();
    Ok(AsyncRustlsConnector::from(
        tokio_rustls::TlsConnector::from(Arc::new(config)),
    ))
}

fn ftp_auth(request: &DownloadRequest) -> Result<(String, String)> {
    let auth = request
        .resource
        .request
        .auth
        .as_ref()
        .or(request.options.request.auth.as_ref());
    match auth {
        None => Ok(("anonymous".to_string(), "anonymous@".to_string())),
        Some(Auth::Basic { username, password }) => Ok((username.clone(), password.clone())),
        Some(Auth::Bearer { .. }) => Err(Error::Config(
            "FTP does not support bearer authentication; use --basic".to_string(),
        )),
        Some(Auth::Header(_)) => Err(Error::Config(
            "FTP does not support header authentication; use --basic".to_string(),
        )),
    }
}

async fn checkpoint(
    request: &DownloadRequest,
    task_resume: &mut TaskResume,
    file_resume: &mut FileResume,
    offset: u64,
) -> Result<()> {
    file_resume.completed = if offset > 0 {
        vec![ByteRange::new(0, offset)?]
    } else {
        Vec::new()
    };
    file_resume.normalize();
    task_resume
        .files
        .insert(file_resume.url.clone(), file_resume.clone());
    request.checkpoint.save(task_resume).await
}

fn resolve_final_path(request: &DownloadRequest, file: &ResourceFile) -> Result<(PathBuf, String)> {
    if let Some(output) = &request.options.output {
        if output.is_dir() {
            let path = output.join(&file.path);
            return Ok((path.clone(), relative_path(&request.destination, &path)));
        }
        return Ok((output.clone(), relative_path(&request.destination, output)));
    }
    let path = request.destination.join(&file.path);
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

fn relative_path(destination: &Path, path: &Path) -> String {
    match path.strip_prefix(destination) {
        Ok(relative) => relative.to_string_lossy().replace('\\', "/"),
        Err(_) => path
            .file_name()
            .map(|name| name.to_string_lossy().to_string())
            .unwrap_or_else(|| "download".to_string()),
    }
}

fn manifest_path(destination: &Path, path: &Path) -> String {
    relative_path(destination, path)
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

struct ProgressGuard(CancellationToken);

impl Drop for ProgressGuard {
    fn drop(&mut self) {
        self.0.cancel();
    }
}

fn spawn_progress_reporter(
    events: EventSink,
    task_id: shaul_core::TaskId,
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

fn warning(request: &DownloadRequest, message: impl Into<String>) {
    request.events.emit(EventKind::Warning {
        task_id: Some(request.task_id),
        message: message.into(),
    });
}

fn ftp_error(error: FtpError) -> Error {
    Error::Backend(format!("FTP: {error}"))
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::{IpAddr, Ipv4Addr};
    use std::sync::Arc;

    use async_trait::async_trait;
    use shaul_core::{
        CancellationToken, CoreConfig, DownloadBackend, DownloadOutcome, DownloadRequest,
        EventSink, RequestOptions, ResourceFile, ResumeCheckpoint, TaskId, TaskOptions, TaskResume,
    };
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader};
    use tokio::net::{TcpListener, TcpStream};
    use tokio_rustls::TlsAcceptor;
    use tokio_rustls::rustls::pki_types::{CertificateDer, PrivatePkcs8KeyDer};

    use super::*;

    struct NoopCheckpoint;

    #[async_trait]
    impl ResumeCheckpoint for NoopCheckpoint {
        async fn save(&self, _resume: &TaskResume) -> shaul_core::Result<()> {
            Ok(())
        }
    }

    struct RecordingCheckpoint {
        resume: std::sync::Mutex<TaskResume>,
    }

    #[async_trait]
    impl ResumeCheckpoint for RecordingCheckpoint {
        async fn save(&self, resume: &TaskResume) -> shaul_core::Result<()> {
            *self.resume.lock().unwrap() = resume.clone();
            Ok(())
        }
    }

    #[test]
    fn rates_aggregate_the_global_layer_across_tasks() {
        let rates = FtpRates::default();
        let first = rates.limiters(Some(1_000), None, "host", TaskId::default(), None, None);
        let second = rates.limiters(Some(1_000), None, "host", TaskId::default(), None, None);

        assert_eq!(first.reserve(500), Duration::ZERO);
        let wait = second.reserve(500);
        assert!(
            wait >= Duration::from_millis(450) && wait <= Duration::from_millis(550),
            "the shared global layer must delay the second task: {wait:?}"
        );
    }

    #[test]
    fn rates_aggregate_the_host_layer_across_tasks() {
        let rates = FtpRates::default();
        let first = rates.limiters(
            None,
            Some(1_000),
            "example.com",
            TaskId::default(),
            None,
            None,
        );
        let second = rates.limiters(
            None,
            Some(1_000),
            "example.com",
            TaskId::default(),
            None,
            None,
        );

        assert_eq!(first.reserve(500), Duration::ZERO);
        let wait = second.reserve(500);
        assert!(
            wait >= Duration::from_millis(450) && wait <= Duration::from_millis(550),
            "the shared host layer must delay the second task: {wait:?}"
        );

        let other_host = rates.limiters(
            None,
            Some(1_000),
            "other.example",
            TaskId::default(),
            None,
            None,
        );
        assert_eq!(other_host.reserve(500), Duration::ZERO);
    }

    #[test]
    fn rates_share_the_task_layer_across_files() {
        let rates = FtpRates::default();
        let task_id = TaskId::default();
        let first = rates.limiters(None, None, "host", task_id, None, Some(1_000));
        let second = rates.limiters(None, None, "host", task_id, None, Some(1_000));

        assert_eq!(first.reserve(500), Duration::ZERO);
        let wait = second.reserve(500);
        assert!(
            wait >= Duration::from_millis(450) && wait <= Duration::from_millis(550),
            "every file of one task must share the task limiter: {wait:?}"
        );
    }

    async fn read_command<R: AsyncBufReadExt + Unpin>(control: &mut R) -> String {
        let mut line = String::new();
        control.read_line(&mut line).await.unwrap();
        line.trim().to_string()
    }

    async fn reply<W: AsyncWriteExt + Unpin>(control: &mut W, line: &str) {
        control
            .write_all(format!("{line}\r\n").as_bytes())
            .await
            .unwrap();
        control.flush().await.unwrap();
    }

    struct MockTreeEntry {
        path: String,
        body: Option<Vec<u8>>,
    }

    async fn spawn_directory_server(
        entries: Vec<MockTreeEntry>,
        connections: usize,
    ) -> (std::net::SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            for _ in 0..connections {
                let (socket, _) = listener.accept().await.unwrap();
                serve_directory_connection(socket, &entries).await;
            }
        });
        (address, handle)
    }

    async fn serve_directory_connection(mut socket: TcpStream, entries: &[MockTreeEntry]) {
        socket.write_all(b"220 shaul-test ready\r\n").await.unwrap();
        let mut control = BufReader::new(socket);
        let mut data_listener = None;
        loop {
            let command = read_command(&mut control).await;
            let upper = command.to_uppercase();
            if upper.starts_with("USER ") {
                reply(&mut control, "331 password required").await;
            } else if upper.starts_with("PASS ") {
                reply(&mut control, "230 logged in").await;
            } else if upper == "TYPE I" {
                reply(&mut control, "200 binary").await;
            } else if upper.starts_with("SIZE ") {
                let path = command[5..].trim();
                if let Some(entry) = entries
                    .iter()
                    .find(|entry| entry.path == path && entry.body.is_some())
                {
                    reply(
                        &mut control,
                        &format!("213 {}", entry.body.as_ref().unwrap().len()),
                    )
                    .await;
                } else {
                    reply(&mut control, "550 not found").await;
                }
            } else if upper.starts_with("MDTM ") {
                reply(&mut control, "213 20240101000000").await;
            } else if upper.starts_with("PASV") {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                reply(
                    &mut control,
                    &format!(
                        "227 Entering Passive Mode (127,0,0,1,{},{})",
                        port / 256,
                        port % 256
                    ),
                )
                .await;
                data_listener = Some(listener);
            } else if upper.starts_with("MLSD") || upper.starts_with("LIST") {
                let directory = command
                    .split_once(' ')
                    .map(|(_, path)| path.trim())
                    .unwrap_or("/");
                let lines = directory_listing(entries, directory);
                let listener = data_listener.take().expect("PASV before listing");
                reply(&mut control, "150 opening data connection").await;
                let (mut data, _) = listener.accept().await.unwrap();
                if !lines.is_empty() {
                    data.write_all(lines.join("\r\n").as_bytes()).await.unwrap();
                    data.write_all(b"\r\n").await.unwrap();
                }
                data.shutdown().await.unwrap();
                reply(&mut control, "226 transfer complete").await;
            } else if upper.starts_with("RETR ") {
                let path = command[5..].trim();
                let body = entries
                    .iter()
                    .find(|entry| entry.path == path)
                    .and_then(|entry| entry.body.clone())
                    .expect("known RETR path");
                let listener = data_listener.take().expect("PASV before RETR");
                reply(&mut control, "150 opening data connection").await;
                let (mut data, _) = listener.accept().await.unwrap();
                data.write_all(&body).await.unwrap();
                data.shutdown().await.unwrap();
                reply(&mut control, "226 transfer complete").await;
            } else if upper.starts_with("REST ") {
                reply(&mut control, "350 restart accepted").await;
            } else if upper.starts_with("QUIT") {
                reply(&mut control, "221 bye").await;
                break;
            } else {
                reply(&mut control, "502 not implemented").await;
            }
        }
    }

    fn directory_listing(entries: &[MockTreeEntry], directory: &str) -> Vec<String> {
        let directory = directory.trim_end_matches('/');
        let directory = if directory.is_empty() { "/" } else { directory };
        entries
            .iter()
            .filter_map(|entry| {
                let (parent, name) = entry.path.rsplit_once('/')?;
                let parent = if parent.is_empty() { "/" } else { parent };
                if parent != directory {
                    return None;
                }
                match &entry.body {
                    Some(body) => Some(format!(
                        "type=file;size={};modify=20240101000000; {name}",
                        body.len()
                    )),
                    None => Some(format!("type=dir;modify=20240101000000; {name}")),
                }
            })
            .collect()
    }

    async fn spawn_ftps_server(
        body: Vec<u8>,
        implicit: bool,
    ) -> (
        std::net::SocketAddr,
        tempfile::TempDir,
        tokio::task::JoinHandle<()>,
    ) {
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
        std::fs::write(cert_dir.path().join("ca.pem"), cert_pem).unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut control = if implicit {
                let tls = acceptor.accept(socket).await.unwrap();
                let mut control = BufReader::new(tls);
                reply(&mut control, "220 shaul-test ready").await;
                control
            } else {
                socket.write_all(b"220 shaul-test ready\r\n").await.unwrap();
                let mut plain = BufReader::new(socket);
                let mut line = String::new();
                plain.read_line(&mut line).await.unwrap();
                assert_eq!(line.trim().to_uppercase(), "AUTH TLS");
                plain
                    .get_mut()
                    .write_all(b"234 AUTH TLS OK\r\n")
                    .await
                    .unwrap();
                let socket = plain.into_inner();
                let tls = acceptor.accept(socket).await.unwrap();
                BufReader::new(tls)
            };

            assert_eq!(read_command(&mut control).await.to_uppercase(), "PBSZ 0");
            reply(&mut control, "200 PBSZ OK").await;
            assert_eq!(read_command(&mut control).await.to_uppercase(), "PROT P");
            reply(&mut control, "200 PROT OK").await;
            assert_eq!(
                read_command(&mut control).await.to_uppercase(),
                "USER ANONYMOUS"
            );
            reply(&mut control, "331 password required").await;
            assert_eq!(
                read_command(&mut control).await.to_uppercase(),
                "PASS ANONYMOUS@"
            );
            reply(&mut control, "230 logged in").await;
            assert_eq!(read_command(&mut control).await.to_uppercase(), "TYPE I");
            reply(&mut control, "200 binary").await;

            let size = read_command(&mut control).await;
            assert!(size.to_uppercase().starts_with("SIZE "), "{size}");
            reply(&mut control, &format!("213 {}", body.len())).await;
            let mdtm = read_command(&mut control).await;
            assert!(mdtm.to_uppercase().starts_with("MDTM "), "{mdtm}");
            reply(&mut control, "213 20240101000000").await;
            let pasv = read_command(&mut control).await;
            assert_eq!(pasv.to_uppercase(), "PASV");

            let data_listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
            let data_port = data_listener.local_addr().unwrap().port();
            reply(
                &mut control,
                &format!(
                    "227 Entering Passive Mode (127,0,0,1,{},{})",
                    data_port / 256,
                    data_port % 256
                ),
            )
            .await;

            let retr = read_command(&mut control).await;
            assert!(retr.to_uppercase().starts_with("RETR "), "{retr}");
            reply(&mut control, "150 opening data connection").await;

            let (data_socket, _) = data_listener.accept().await.unwrap();
            let mut data = acceptor.accept(data_socket).await.unwrap();
            data.write_all(&body).await.unwrap();
            data.shutdown().await.unwrap();
            reply(&mut control, "226 transfer complete").await;

            let quit = read_command(&mut control).await;
            assert!(quit.to_uppercase().starts_with("QUIT"), "{quit}");
            reply(&mut control, "221 bye").await;
        });
        (address, cert_dir, handle)
    }

    async fn spawn_connect_proxy() -> (
        std::net::SocketAddr,
        Arc<std::sync::atomic::AtomicUsize>,
        tokio::task::JoinHandle<()>,
    ) {
        use tokio::io::{AsyncReadExt, copy_bidirectional};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let tunnels = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let counter = Arc::clone(&tunnels);
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut client, _)) = listener.accept().await else {
                    break;
                };
                counter.fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut chunk = [0_u8; 1024];
                    loop {
                        let read = match client.read(&mut chunk).await {
                            Ok(0) | Err(_) => return,
                            Ok(read) => read,
                        };
                        request.extend_from_slice(&chunk[..read]);
                        if request.windows(4).any(|window| window == b"\r\n\r\n") {
                            break;
                        }
                    }
                    let request = String::from_utf8_lossy(&request);
                    let target = request
                        .lines()
                        .next()
                        .and_then(|line| line.split_whitespace().nth(1))
                        .expect("CONNECT target")
                        .to_string();
                    let Ok(mut upstream) = TcpStream::connect(&target).await else {
                        return;
                    };
                    client
                        .write_all(b"HTTP/1.1 200 Connection established\r\n\r\n")
                        .await
                        .unwrap();
                    let _ = copy_bidirectional(&mut client, &mut upstream).await;
                });
            }
        });
        (address, tunnels, handle)
    }

    #[tokio::test]
    async fn downloads_over_ftps_through_an_http_connect_proxy() {
        use std::sync::atomic::Ordering;

        let body = b"proxied ftps payload ".repeat(256);
        let (ftp_address, cert_dir, server) = spawn_ftps_server(body.clone(), false).await;
        let (proxy, tunnels, proxy_handle) = spawn_connect_proxy().await;
        let backend = FtpBackend::new().with_ca_certificate(cert_dir.path().join("ca.pem"));
        let dir = tempfile::tempdir().unwrap();
        let mut core = CoreConfig::default();
        core.network.proxy = Some(format!("http://{proxy}"));
        core.network.no_proxy = Some(String::new());
        let options = core.resolve(dir.path(), &TaskOptions::default()).unwrap();
        let url = format!("ftps://127.0.0.1:{}/file.bin", ftp_address.port());
        let file = ResourceFile {
            path: "file.bin".to_string(),
            url: url.parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: BTreeMap::new(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: FTP_PROTOCOL.to_string(),
            },
            name: "file.bin".to_string(),
            files: vec![file],
            request: RequestOptions::default(),
            checksum: None,
            revision: None,
            metadata: BTreeMap::new(),
        };
        let request = DownloadRequest {
            task_id: TaskId::nil(),
            resource,
            destination: dir.path().to_path_buf(),
            options,
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(NoopCheckpoint),
        };
        let outcome = backend.download(request).await.unwrap();
        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(std::fs::read(&files[0].path).unwrap(), body);
        assert_eq!(tunnels.load(Ordering::SeqCst), 2);
        server.await.unwrap();
        proxy_handle.abort();
    }

    #[tokio::test]
    async fn downloads_over_explicit_ftps_with_a_private_ca() {
        let body = b"ftps payload ".repeat(512);
        let (address, cert_dir, server) = spawn_ftps_server(body.clone(), false).await;
        let backend = FtpBackend::new().with_ca_certificate(cert_dir.path().join("ca.pem"));
        let dir = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let options = core.resolve(dir.path(), &TaskOptions::default()).unwrap();
        let url = format!("ftps://127.0.0.1:{}/file.bin", address.port());
        let file = ResourceFile {
            path: "file.bin".to_string(),
            url: url.parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: BTreeMap::new(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: FTP_PROTOCOL.to_string(),
            },
            name: "file.bin".to_string(),
            files: vec![file],
            request: RequestOptions::default(),
            checksum: None,
            revision: None,
            metadata: BTreeMap::new(),
        };
        let request = DownloadRequest {
            task_id: TaskId::nil(),
            resource,
            destination: dir.path().to_path_buf(),
            options,
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(NoopCheckpoint),
        };
        let outcome = backend.download(request).await.unwrap();
        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(std::fs::read(&files[0].path).unwrap(), body);
        server.await.unwrap();
    }

    #[tokio::test]
    async fn downloads_over_implicit_ftps_with_a_private_ca() {
        let body = b"implicit ftps payload ".repeat(512);
        let (address, cert_dir, server) = spawn_ftps_server(body.clone(), true).await;
        let backend = FtpBackend::new().with_ca_certificate(cert_dir.path().join("ca.pem"));
        let dir = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let options = core.resolve(dir.path(), &TaskOptions::default()).unwrap();
        let url = format!("ftpsi://127.0.0.1:{}/file.bin", address.port());
        let file = ResourceFile {
            path: "file.bin".to_string(),
            url: url.parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: BTreeMap::new(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: FTP_PROTOCOL.to_string(),
            },
            name: "file.bin".to_string(),
            files: vec![file],
            request: RequestOptions::default(),
            checksum: None,
            revision: None,
            metadata: BTreeMap::new(),
        };
        let request = DownloadRequest {
            task_id: TaskId::nil(),
            resource,
            destination: dir.path().to_path_buf(),
            options,
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(NoopCheckpoint),
        };
        let outcome = backend.download(request).await.unwrap();
        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(std::fs::read(&files[0].path).unwrap(), body);
        server.await.unwrap();
    }

    #[test]
    fn rejects_unsafe_listing_names() {
        assert!(safe_listing_name("file.bin"));
        assert!(safe_listing_name("dir with spaces"));
        assert!(!safe_listing_name(""));
        assert!(!safe_listing_name("."));
        assert!(!safe_listing_name(".."));
        assert!(!safe_listing_name("a/b"));
        assert!(!safe_listing_name("a\\b"));
        assert!(!safe_listing_name("line\nbreak"));
        assert!(!safe_listing_name("nul\0byte"));
    }

    #[test]
    fn passive_data_connections_use_the_control_peer_address() {
        let control: SocketAddr = "203.0.113.5:21".parse().unwrap();
        let advertised: SocketAddr = "10.0.0.9:5000".parse().unwrap();
        assert_eq!(
            passive_data_address(Some(control), advertised, false),
            "203.0.113.5:5000".parse().unwrap()
        );
        assert_eq!(
            passive_data_address(Some(control), advertised, true),
            advertised
        );
        assert_eq!(passive_data_address(None, advertised, false), advertised);
    }

    #[tokio::test]
    async fn downloads_a_directory_recursively() {
        let entries = vec![
            MockTreeEntry {
                path: "/pub/readme.txt".to_string(),
                body: Some(b"readme".to_vec()),
            },
            MockTreeEntry {
                path: "/pub/sub".to_string(),
                body: None,
            },
            MockTreeEntry {
                path: "/pub/sub/data.bin".to_string(),
                body: Some(b"data".to_vec()),
            },
        ];
        let (address, server) = spawn_directory_server(entries, 3).await;
        let backend = FtpBackend::new();
        let dir = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let options = core.resolve(dir.path(), &TaskOptions::default()).unwrap();
        let url = format!("ftp://127.0.0.1:{}/pub/", address.port());
        let mut metadata = BTreeMap::new();
        metadata.insert(META_DIRECTORY.to_string(), "true".to_string());
        metadata.insert(META_DIRECTORY_URL.to_string(), url);
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: FTP_PROTOCOL.to_string(),
            },
            name: "pub".to_string(),
            files: Vec::new(),
            request: RequestOptions::default(),
            checksum: None,
            revision: None,
            metadata,
        };
        let request = DownloadRequest {
            task_id: TaskId::nil(),
            resource,
            destination: dir.path().to_path_buf(),
            options,
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(NoopCheckpoint),
        };

        let outcome = backend.download(request).await.unwrap();
        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed directory download");
        };
        assert_eq!(files.len(), 2);
        assert_eq!(
            std::fs::read(dir.path().join("readme.txt")).unwrap(),
            b"readme"
        );
        assert_eq!(
            std::fs::read(dir.path().join("sub").join("data.bin")).unwrap(),
            b"data"
        );
        server.await.unwrap();
    }

    #[derive(Clone, Copy, PartialEq, Eq)]
    enum RestMode {
        /// FEAT advertises REST STREAM and the offset is honored.
        Supported,
        /// FEAT does not advertise REST, so shaul must stay on one stream.
        NotAdvertised,
        /// FEAT advertises REST but REST commands are rejected.
        Rejected,
    }

    struct RangeServerStats {
        active: std::sync::atomic::AtomicUsize,
        max_active: std::sync::atomic::AtomicUsize,
        control_connections: std::sync::atomic::AtomicUsize,
        rest_offsets: std::sync::Mutex<Vec<u64>>,
    }

    impl RangeServerStats {
        fn new() -> Self {
            Self {
                active: std::sync::atomic::AtomicUsize::new(0),
                max_active: std::sync::atomic::AtomicUsize::new(0),
                control_connections: std::sync::atomic::AtomicUsize::new(0),
                rest_offsets: std::sync::Mutex::new(Vec::new()),
            }
        }
    }

    async fn spawn_range_server(
        body: Vec<u8>,
        rest_mode: RestMode,
    ) -> (
        std::net::SocketAddr,
        Arc<RangeServerStats>,
        tokio::task::JoinHandle<()>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let stats = Arc::new(RangeServerStats::new());
        let body = Arc::new(body);
        let handle = tokio::spawn({
            let stats = Arc::clone(&stats);
            async move {
                loop {
                    let Ok((socket, _)) = listener.accept().await else {
                        break;
                    };
                    let body = Arc::clone(&body);
                    let stats = Arc::clone(&stats);
                    tokio::spawn(async move {
                        serve_range_connection(socket, body, stats, rest_mode).await;
                    });
                }
            }
        });
        (address, stats, handle)
    }

    async fn serve_range_connection(
        mut socket: TcpStream,
        body: Arc<Vec<u8>>,
        stats: Arc<RangeServerStats>,
        rest_mode: RestMode,
    ) {
        stats
            .control_connections
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let _ = socket.write_all(b"220 shaul-test ready\r\n").await;
        let mut control = BufReader::new(socket);
        let mut data_listener = None;
        let mut restart = 0_usize;
        loop {
            let command = read_command(&mut control).await;
            if command.is_empty() {
                break;
            }
            let upper = command.to_uppercase();
            if upper.starts_with("USER ") {
                reply_range(&mut control, "331 password required").await;
            } else if upper.starts_with("PASS ") {
                reply_range(&mut control, "230 logged in").await;
            } else if upper == "TYPE I" {
                reply_range(&mut control, "200 binary").await;
            } else if upper == "FEAT" {
                if rest_mode == RestMode::NotAdvertised {
                    reply_range(&mut control, "211-Features:\r\n SIZE\r\n MDTM\r\n211 END").await;
                } else {
                    reply_range(
                        &mut control,
                        "211-Features:\r\n REST STREAM\r\n SIZE\r\n MDTM\r\n211 END",
                    )
                    .await;
                }
            } else if upper.starts_with("SIZE ") {
                reply_range(&mut control, &format!("213 {}", body.len())).await;
            } else if upper.starts_with("MDTM ") {
                reply_range(&mut control, "213 20240101000000").await;
            } else if upper.starts_with("PASV") {
                let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
                let port = listener.local_addr().unwrap().port();
                reply_range(
                    &mut control,
                    &format!(
                        "227 Entering Passive Mode (127,0,0,1,{},{})",
                        port / 256,
                        port % 256
                    ),
                )
                .await;
                data_listener = Some(listener);
            } else if upper.starts_with("REST ") {
                if rest_mode == RestMode::Supported {
                    restart = command[5..].trim().parse().unwrap_or(0);
                    stats.rest_offsets.lock().unwrap().push(restart as u64);
                    reply_range(&mut control, "350 restart accepted").await;
                } else {
                    reply_range(&mut control, "502 REST not supported").await;
                }
            } else if upper.starts_with("RETR ") {
                let start = if rest_mode == RestMode::Supported {
                    std::mem::take(&mut restart)
                } else {
                    0
                };
                let active = stats
                    .active
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst)
                    + 1;
                stats
                    .max_active
                    .fetch_max(active, std::sync::atomic::Ordering::SeqCst);
                let listener = data_listener.take().expect("PASV before RETR");
                reply_range(&mut control, "150 opening data connection").await;
                let Ok((mut data, _)) = listener.accept().await else {
                    stats
                        .active
                        .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                    break;
                };
                // Give parallel workers a chance to overlap before the body
                // is pushed, so the test can observe real concurrency.
                tokio::time::sleep(Duration::from_millis(25)).await;
                let slice = &body[start.min(body.len())..];
                let _ = data.write_all(slice).await;
                let _ = data.shutdown().await;
                stats
                    .active
                    .fetch_sub(1, std::sync::atomic::Ordering::SeqCst);
                reply_range(&mut control, "226 transfer complete").await;
            } else if upper.starts_with("QUIT") {
                reply_range(&mut control, "221 bye").await;
                break;
            } else {
                reply_range(&mut control, "502 not implemented").await;
            }
        }
    }

    async fn reply_range<W: AsyncWriteExt + Unpin>(control: &mut W, line: &str) {
        let line = format!("{line}\r\n");
        let _ = control.write_all(line.as_bytes()).await;
        let _ = control.flush().await;
    }

    fn patterned_body(len: usize) -> Vec<u8> {
        (0..len).map(|index| (index % 251) as u8).collect()
    }

    async fn run_range_download(
        body: Vec<u8>,
        rest_mode: RestMode,
        connections: usize,
        segment_size: u64,
    ) -> (Vec<u8>, Arc<RangeServerStats>) {
        use std::sync::atomic::Ordering;

        let (address, stats, server) = spawn_range_server(body.clone(), rest_mode).await;
        let dir = tempfile::tempdir().unwrap();
        let mut core = CoreConfig::default();
        core.download.segment_size = segment_size;
        let options = core
            .resolve(
                dir.path(),
                &TaskOptions {
                    connections: Some(connections),
                    ..TaskOptions::default()
                },
            )
            .unwrap();
        let url = format!("ftp://127.0.0.1:{}/file.bin", address.port());
        let file = ResourceFile {
            path: "file.bin".to_string(),
            url: url.parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: BTreeMap::new(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: FTP_PROTOCOL.to_string(),
            },
            name: "file.bin".to_string(),
            files: vec![file],
            request: RequestOptions::default(),
            checksum: None,
            revision: None,
            metadata: BTreeMap::new(),
        };
        let request = DownloadRequest {
            task_id: TaskId::nil(),
            resource,
            destination: dir.path().to_path_buf(),
            options,
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(NoopCheckpoint),
        };

        let outcome = FtpBackend::new().download(request).await.unwrap();
        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        let contents = std::fs::read(&files[0].path).unwrap();
        let max_active = stats.max_active.load(Ordering::SeqCst);
        assert!(
            max_active <= connections,
            "server saw {max_active} transfers"
        );
        server.abort();
        (contents, stats)
    }

    #[tokio::test]
    async fn downloads_a_large_file_over_multiple_connections() {
        use std::sync::atomic::Ordering;

        let body = patterned_body(2 * 1024 * 1024);
        let (contents, stats) =
            run_range_download(body.clone(), RestMode::Supported, 4, 256 * 1024).await;
        assert_eq!(contents, body);
        assert!(
            stats.max_active.load(Ordering::SeqCst) >= 2,
            "large FTP downloads must use more than one data connection"
        );
        let chunk_size = effective_segment_size(body.len() as u64, 256 * 1024, 4);
        let expected =
            split_range(ByteRange::new(0, body.len() as u64).unwrap(), chunk_size).len() - 1;
        let offsets = stats.rest_offsets.lock().unwrap().clone();
        assert_eq!(
            offsets.len(),
            expected,
            "each non-zero chunk must start with one REST command"
        );
        let mut unique = offsets.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), offsets.len(), "chunks must not be duplicated");
        assert!(
            offsets
                .iter()
                .all(|offset| *offset > 0 && *offset < body.len() as u64)
        );
    }

    #[tokio::test]
    async fn reuses_control_connections_across_chunks() {
        use std::sync::atomic::Ordering;

        let body = patterned_body(2 * 1024 * 1024);
        let (contents, stats) =
            run_range_download(body.clone(), RestMode::Supported, 4, 256 * 1024).await;
        assert_eq!(contents, body);
        let chunk_size = effective_segment_size(body.len() as u64, 256 * 1024, 4);
        let chunks = split_range(ByteRange::new(0, body.len() as u64).unwrap(), chunk_size).len();
        let controls = stats.control_connections.load(Ordering::SeqCst);
        assert!(
            controls <= 5,
            "expected the probe plus four workers to reuse control connections, saw {controls} for {chunks} chunks"
        );
    }

    #[tokio::test]
    async fn falls_back_to_a_single_stream_without_rest_support() {
        use std::sync::atomic::Ordering;

        let body = patterned_body(2 * 1024 * 1024);
        let (contents, stats) =
            run_range_download(body.clone(), RestMode::NotAdvertised, 4, 256 * 1024).await;
        assert_eq!(contents, body);
        assert_eq!(
            stats.max_active.load(Ordering::SeqCst),
            1,
            "a server without REST support must stay on one stream"
        );
    }

    #[tokio::test]
    async fn restarts_from_zero_when_the_server_rejects_rest() {
        let body = patterned_body(2 * 1024 * 1024);
        let (contents, _stats) =
            run_range_download(body.clone(), RestMode::Rejected, 4, 256 * 1024).await;
        assert_eq!(contents, body);
    }

    #[tokio::test]
    async fn resumes_only_missing_ranges_over_multiple_connections() {
        use std::sync::atomic::Ordering;

        const TOTAL: usize = 2 * 1024 * 1024;
        const PREFIX: usize = 512 * 1024;
        const CHUNK: u64 = 128 * 1024;

        let body = patterned_body(TOTAL);
        let (address, stats, server) = spawn_range_server(body.clone(), RestMode::Supported).await;
        let dir = tempfile::tempdir().unwrap();
        let mut core = CoreConfig::default();
        core.download.segment_size = 256 * 1024;
        let options = core
            .resolve(
                dir.path(),
                &TaskOptions {
                    connections: Some(4),
                    ..TaskOptions::default()
                },
            )
            .unwrap();
        let url = format!("ftp://127.0.0.1:{}/file.bin", address.port());
        let part = part_path(&dir.path().join("file.bin"));
        std::fs::write(&part, &body[..PREFIX]).unwrap();
        let handle = std::fs::OpenOptions::new().write(true).open(&part).unwrap();
        handle.set_len(TOTAL as u64).unwrap();
        drop(handle);

        let mut resume = TaskResume::default();
        resume.files.insert(
            url.clone(),
            FileResume {
                url: url.clone(),
                final_path: "file.bin".to_string(),
                part_path: "file.bin.shaul.part".to_string(),
                validator: Validator {
                    etag: None,
                    last_modified: None,
                    size: Some(TOTAL as u64),
                },
                total_size: Some(TOTAL as u64),
                segment_size: 256 * 1024,
                completed: vec![ByteRange::new(0, PREFIX as u64).unwrap()],
                checksum: None,
                metadata: BTreeMap::new(),
                updated_at_ms: 0,
            },
        );

        let file = ResourceFile {
            path: "file.bin".to_string(),
            url: url.parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: BTreeMap::new(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: FTP_PROTOCOL.to_string(),
            },
            name: "file.bin".to_string(),
            files: vec![file],
            request: RequestOptions::default(),
            checksum: None,
            revision: None,
            metadata: BTreeMap::new(),
        };
        let request = DownloadRequest {
            task_id: TaskId::nil(),
            resource,
            destination: dir.path().to_path_buf(),
            options,
            resume: Some(resume),
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(NoopCheckpoint),
        };

        let outcome = FtpBackend::new().download(request).await.unwrap();
        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed resume");
        };
        assert_eq!(std::fs::read(&files[0].path).unwrap(), body);

        let offsets = stats.rest_offsets.lock().unwrap().clone();
        assert_eq!(
            offsets.len(),
            ((TOTAL - PREFIX) as u64 / CHUNK) as usize,
            "only the missing chunks should be requested"
        );
        assert!(
            offsets.iter().all(|offset| *offset >= PREFIX as u64),
            "completed bytes must not be fetched again"
        );
        let mut unique = offsets.clone();
        unique.sort_unstable();
        unique.dedup();
        assert_eq!(unique.len(), offsets.len(), "chunks must not be duplicated");
        assert!(stats.max_active.load(Ordering::SeqCst) >= 2);
        server.abort();
    }

    #[tokio::test(flavor = "multi_thread", worker_threads = 4)]
    async fn cancellation_keeps_completed_chunks() {
        const TOTAL: usize = 4 * 1024 * 1024;
        let body = patterned_body(TOTAL);
        let (address, _stats, server) = spawn_range_server(body, RestMode::Supported).await;
        let dir = tempfile::tempdir().unwrap();
        let mut core = CoreConfig::default();
        core.download.segment_size = 512 * 1024;
        let options = core
            .resolve(
                dir.path(),
                &TaskOptions {
                    connections: Some(4),
                    ..TaskOptions::default()
                },
            )
            .unwrap();
        let url = format!("ftp://127.0.0.1:{}/file.bin", address.port());
        let file = ResourceFile {
            path: "file.bin".to_string(),
            url: url.parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: BTreeMap::new(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: FTP_PROTOCOL.to_string(),
            },
            name: "file.bin".to_string(),
            files: vec![file],
            request: RequestOptions::default(),
            checksum: None,
            revision: None,
            metadata: BTreeMap::new(),
        };
        let checkpoint = Arc::new(RecordingCheckpoint {
            resume: std::sync::Mutex::new(TaskResume::default()),
        });
        let cancel = CancellationToken::new();
        let request = DownloadRequest {
            task_id: TaskId::nil(),
            resource,
            destination: dir.path().to_path_buf(),
            options,
            resume: None,
            cancel: cancel.clone(),
            events: EventSink::default(),
            checkpoint: checkpoint.clone(),
        };
        let handle = tokio::spawn(async move { FtpBackend::new().download(request).await });

        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            let completed: u64 = checkpoint
                .resume
                .lock()
                .unwrap()
                .files
                .values()
                .map(FileResume::completed_bytes)
                .sum();
            if completed > 0 || tokio::time::Instant::now() >= deadline {
                break;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        cancel.cancel();
        let error = handle
            .await
            .unwrap()
            .expect_err("cancel must stop the download");
        assert!(error.is_cancelled(), "unexpected error: {error}");
        let completed: u64 = checkpoint
            .resume
            .lock()
            .unwrap()
            .files
            .values()
            .map(FileResume::completed_bytes)
            .sum();
        assert!(
            completed > 0 && completed < TOTAL as u64,
            "expected partial chunk progress, got {completed} of {TOTAL}"
        );
        let part = part_path(&dir.path().join("file.bin"));
        assert!(part.exists(), "the part file must remain for resume");
        assert_eq!(std::fs::metadata(&part).unwrap().len(), TOTAL as u64);
        server.abort();
    }

    #[tokio::test]
    async fn respects_the_configured_connection_count() {
        use std::sync::atomic::Ordering;

        let body = patterned_body(4 * 1024 * 1024);
        let (contents, stats) =
            run_range_download(body.clone(), RestMode::Supported, 2, 512 * 1024).await;
        assert_eq!(contents, body);
        assert!(stats.max_active.load(Ordering::SeqCst) <= 2);
    }
}
