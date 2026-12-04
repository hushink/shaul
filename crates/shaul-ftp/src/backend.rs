use std::collections::BTreeMap;
use std::net::SocketAddr;
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use percent_encoding::percent_decode_str;
use shaul_core::rate::RateLimiter;
use shaul_core::{
    Auth, BackendCapabilities, ByteRange, ConfigCell, ContentCache, CoreConfig, DownloadBackend,
    DownloadOutcome, DownloadRequest, Error, EventKind, EventSink, FileOutcome, FileResume,
    Resource, ResourceFile, ResourceKind, Result, TaskResume, Validator, VerifyMode, metrics,
    part_path, sanitize_file_name,
};
use suppaftp::tokio::{AsyncRustlsConnector, AsyncRustlsFtpStream};
use suppaftp::types::FileType;
use suppaftp::{FtpError, Status};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt, SeekFrom};
use tokio_util::sync::CancellationToken;
use url::Url;

use crate::parser::{FTP_PROTOCOL, META_DIRECTORY, META_DIRECTORY_URL};

const READ_BUFFER_SIZE: usize = 64 * 1024;

/// Maximum directory nesting followed by an FTP directory download.
const MAX_DIRECTORY_DEPTH: usize = 8;
/// Maximum number of files accepted from one FTP directory download.
const MAX_DIRECTORY_FILES: usize = 10_000;

/// Single-stream, resumable FTP backend.
pub struct FtpBackend {
    config: ConfigCell<CoreConfig>,
}

impl FtpBackend {
    /// Creates an FTP backend.
    pub fn new() -> Self {
        Self {
            config: ConfigCell::new(CoreConfig::default()),
        }
    }

    /// Build an FTP backend that follows `config` as it is updated at run
    /// time (currently the FTPS root certificate).
    pub fn with_config_cell(config: ConfigCell<CoreConfig>) -> Self {
        Self { config }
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
        let mut offset = if resume_valid {
            let completed = stored
                .as_ref()
                .map(FileResume::completed_bytes)
                .unwrap_or_default();
            completed.min(existing_len).min(total.unwrap_or(u64::MAX))
        } else {
            0
        };
        if let Some(total) = total
            && offset > total
        {
            offset = total;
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

        let limiter = request.options.rate_limit_bps().map(RateLimiter::new);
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
            if let Some(limiter) = &limiter
                && let Err(error) = limiter.throttle(read as u64, &request.cancel).await
            {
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
}
