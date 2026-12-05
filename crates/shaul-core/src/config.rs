use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::time::Duration;

use directories::BaseDirs;
use serde::{Deserialize, Serialize};

use crate::error::{Error, Result};
use crate::header::{Header, RequestOptions};
use crate::task::{TaskOptions, VerifyMode};

/// Shared runtime configuration consumed by the engine and every backend.
///
/// Protocol-specific settings live in each backend crate's own configuration
/// type. Configuration files and environment variables are owned by the CLI.
#[derive(Clone, Debug, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct CoreConfig {
    /// Download behavior and defaults.
    pub download: DownloadConfig,
    /// HTTP timeout, retry and user-agent settings.
    pub network: NetworkConfig,
    /// Directory for task sidecars; defaults to `~/.shaul/tasks`.
    pub state_dir: Option<PathBuf>,
    /// Default headers applied to every request; values may use `${env:NAME}`
    /// placeholders.
    pub headers: BTreeMap<String, String>,
}

/// Defaults for how files are downloaded, resumed, verified and extracted.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct DownloadConfig {
    /// Default destination directory.
    pub dir: PathBuf,
    /// Default number of parallel connections per task.
    pub connections: usize,
    /// Maximum number of idle connections kept per host in the HTTP pool.
    pub per_host: usize,
    /// Maximum number of active HTTP file-transfer requests per host across
    /// all tasks.
    pub per_host_active: usize,
    /// Maximum number of active HTTP file-transfer requests across all tasks.
    pub global: usize,
    /// Global bandwidth limit in bytes per second. `None` or `0` means
    /// unlimited. Direct HTTP and Hub file transfers share this limit.
    pub rate_limit: Option<u64>,
    /// Additional bandwidth cap per destination host in bytes per second.
    /// `None` or `0` means unlimited.
    pub per_host_rate_limit: Option<u64>,
    /// Number of files downloaded concurrently within one multi-file task.
    pub file_jobs: usize,
    /// Reuse verified downloads through the content-addressed cache.
    pub content_cache: bool,
    /// Override for the content-addressed cache root.
    pub content_cache_dir: Option<PathBuf>,
    /// Refuse a task before transfer when the destination filesystem has less
    /// free space than the known remaining size.
    pub disk_space_check: bool,
    /// Size in bytes of each ranged HTTP segment.
    pub segment_size: u64,
    /// Resume interrupted downloads from checkpoints by default.
    pub resume: bool,
    /// Default checksum verification policy.
    pub verify: VerifyMode,
    /// Extract archives after download by default.
    pub extract: bool,
    /// Default extraction directory; `None` extracts under the destination.
    pub extract_dir: Option<PathBuf>,
    /// Delete archives after successful extraction by default.
    pub delete_archive: bool,
}

/// HTTP networking defaults: timeouts, retries, user agent and auth policy.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct NetworkConfig {
    /// Timeout in seconds for receiving response headers and for each idle
    /// body read. This is not a total transfer deadline.
    pub timeout_secs: u64,
    /// Connection timeout in seconds.
    pub connect_timeout_secs: u64,
    /// Number of retry attempts for failed HTTP transfers. Hub metadata
    /// requests are not retried; FTP and BitTorrent manage their own
    /// connection-level retries.
    pub retries: u32,
    /// `User-Agent` header sent with every request.
    pub user_agent: String,
    /// Allow authentication headers to follow cross-origin redirects.
    pub allow_cross_origin_auth: bool,
    /// Explicit HTTP/HTTPS/SOCKS proxy URL. An empty string disables ambient
    /// proxy environment variables; `None` keeps reqwest's ambient behavior.
    pub proxy: Option<String>,
    /// Comma-separated hosts that bypass the configured proxy.
    pub no_proxy: Option<String>,
    /// Path to a PEM bundle of additional root certificates.
    pub ca_certificate: Option<PathBuf>,
}

/// How HTTP clients should resolve proxy settings.
#[derive(Clone, Debug, PartialEq, Eq)]
#[non_exhaustive]
pub enum ProxySetting {
    /// Use reqwest's ambient/system proxy environment.
    Ambient,
    /// Explicitly bypass every proxy, including environment variables.
    Disabled,
    /// Use the configured proxy URL.
    Url(String),
}

impl Default for DownloadConfig {
    fn default() -> Self {
        Self {
            dir: PathBuf::from("."),
            connections: 16,
            per_host: 16,
            per_host_active: 16,
            global: 64,
            rate_limit: None,
            per_host_rate_limit: None,
            // Multi-file jobs now overlap by default; single-file tasks are
            // unaffected because they only have one file.
            file_jobs: 4,
            content_cache: false,
            content_cache_dir: None,
            disk_space_check: true,
            segment_size: 8 * 1024 * 1024,
            resume: true,
            verify: VerifyMode::Auto,
            extract: false,
            extract_dir: None,
            delete_archive: false,
        }
    }
}

impl Default for NetworkConfig {
    fn default() -> Self {
        Self {
            timeout_secs: 60,
            connect_timeout_secs: 15,
            retries: 5,
            user_agent: format!("shaul/{}", env!("CARGO_PKG_VERSION")),
            allow_cross_origin_auth: false,
            proxy: None,
            no_proxy: None,
            ca_certificate: None,
        }
    }
}

fn ambient_env(names: &[&str]) -> Option<String> {
    names.iter().find_map(|name| {
        std::env::var(name)
            .ok()
            .filter(|value| !value.trim().is_empty())
    })
}

fn ambient_proxy() -> Option<url::Url> {
    let raw = ambient_env(&[
        "HTTPS_PROXY",
        "https_proxy",
        "ALL_PROXY",
        "all_proxy",
        "HTTP_PROXY",
        "http_proxy",
    ])?;
    url::Url::parse(raw.trim()).ok()
}

/// Fully resolved per-task options handed to backends and finalizers.
#[derive(Clone, Debug)]
#[non_exhaustive]
pub struct ResolvedOptions {
    /// Root directory for the task's output files.
    pub destination: PathBuf,
    /// Explicit output path, if one was requested.
    pub output: Option<PathBuf>,
    /// Effective connection count for this task.
    pub connections: usize,
    /// Effective HTTP idle-connection limit per host.
    pub per_host: usize,
    /// Maximum active HTTP file-transfer requests per host carried from
    /// configuration.
    pub per_host_active: usize,
    /// Global active HTTP file-transfer request budget carried from
    /// configuration.
    pub global: usize,
    /// Global bandwidth limit in bytes per second, if configured.
    pub rate_limit: Option<u64>,
    /// Per-host bandwidth limit in bytes per second, if configured.
    pub per_host_rate_limit: Option<u64>,
    /// Additional per-task bandwidth limit in bytes per second, if configured.
    pub task_rate_limit: Option<u64>,
    /// Number of files downloaded concurrently within this task.
    pub file_jobs: usize,
    /// Whether verified files are reused through the content-addressed cache.
    pub content_cache: bool,
    /// Root of the content-addressed cache.
    pub content_cache_dir: PathBuf,
    /// Whether to preflight the destination filesystem's free space.
    pub disk_space_check: bool,
    /// Alternate HTTP(S) URLs for the same file.
    pub mirrors: Vec<url::Url>,
    /// Byte size of each ranged HTTP segment.
    pub segment_size: u64,
    /// Effective proxy URL for raw TCP backends.
    pub proxy: Option<url::Url>,
    /// Hosts that bypass `proxy` for raw TCP backends.
    pub no_proxy: Vec<String>,
    /// Whether resume is enabled for this task.
    pub resume: bool,
    /// Stop a live stream capture after this many seconds of media.
    pub live_duration_secs: Option<u64>,
    /// Stop a live stream capture after this many segments.
    pub live_segments: Option<usize>,
    /// Start a dynamic DASH capture at the beginning of the DVR window.
    pub live_from_start: bool,
    /// DASH Period id or 1-based index selecting a single Period.
    pub period: Option<String>,
    /// Whether incompatible static DASH Periods may be remuxed with ffmpeg.
    pub remux_periods: bool,
    /// Whether DASH Periods are re-encoded to a common codec pair.
    pub transcode_periods: bool,
    /// Whether DASH text tracks are downloaded as sidecar files.
    pub subtitles: bool,
    /// Whether DASH image tracks are downloaded as sidecar files.
    pub thumbnails: bool,
    /// Whether to mux a separate HLS/DASH audio rendition with ffmpeg.
    pub mux_audio: bool,
    /// Effective checksum verification policy.
    pub verify: VerifyMode,
    /// Expected checksum supplied by the task, if any.
    pub checksum: Option<crate::checksum::Checksum>,
    /// Whether archives should be extracted after download.
    pub extract: bool,
    /// Directory to extract archives into; `None` means the destination.
    pub extract_dir: Option<PathBuf>,
    /// Whether to delete the archive after extraction.
    pub delete_archive: bool,
    /// Explicit provider-cache preference for Hub tasks. `None` leaves the
    /// default to the Hub backend's own configuration.
    pub cache: Option<bool>,
    /// Include glob filters passed from the task.
    pub include: Vec<String>,
    /// Exclude glob filters passed from the task.
    pub exclude: Vec<String>,
    /// Include glob filters for HLS/DASH audio renditions.
    pub audio_include: Vec<String>,
    /// Exclude glob filters for HLS/DASH audio renditions.
    pub audio_exclude: Vec<String>,
    /// Merged request options: config headers plus task overrides.
    pub request: RequestOptions,
    /// Whether existing destination files are replaced.
    pub overwrite: bool,
    /// Whether conflicting destinations are renamed.
    pub rename_on_conflict: bool,
    /// Effective retry count for failed transfers.
    pub retries: u32,
    /// Effective total request timeout.
    pub timeout: Duration,
    /// Effective connection timeout.
    pub connect_timeout: Duration,
    /// Effective `User-Agent` header.
    pub user_agent: String,
}

impl ResolvedOptions {
    /// Effective aggregate bandwidth limit: the lower of the global and
    /// per-task caps, ignoring zero values.
    pub fn rate_limit_bps(&self) -> Option<u64> {
        let global = self.rate_limit.filter(|value| *value > 0);
        let task = self.task_rate_limit.filter(|value| *value > 0);
        match (global, task) {
            (Some(global), Some(task)) => Some(global.min(task)),
            (Some(rate), None) | (None, Some(rate)) => Some(rate),
            (None, None) => None,
        }
    }
}

/// Builds a [`CoreConfig`] from its defaults.
#[derive(Clone, Debug)]
#[must_use = "builders do nothing unless build() is called"]
pub struct CoreConfigBuilder {
    config: CoreConfig,
}

impl CoreConfig {
    /// Starts a builder with the shared default configuration.
    pub fn builder() -> CoreConfigBuilder {
        CoreConfigBuilder {
            config: CoreConfig::default(),
        }
    }

    /// Default directory for task sidecars (`~/.shaul/tasks`).
    pub fn default_state_dir() -> Result<PathBuf> {
        Ok(shaul_home()?.join("tasks"))
    }

    /// Configured state directory, or `~/.shaul/tasks`.
    pub fn state_dir(&self) -> Result<PathBuf> {
        match &self.state_dir {
            Some(dir) => Ok(dir.clone()),
            None => Self::default_state_dir(),
        }
    }

    /// Resolved content-addressed cache root: configured override or
    /// `~/.shaul/cache/content`.
    pub fn content_cache_dir(&self) -> Result<PathBuf> {
        if let Some(dir) = &self.download.content_cache_dir
            && !dir.as_os_str().is_empty()
        {
            return Ok(dir.clone());
        }
        Ok(shaul_home()?.join("cache").join("content"))
    }

    /// Resolve the proxy mode from `network.proxy`. An empty configured value
    /// means "direct connection"; an unset value keeps reqwest's ambient
    /// environment behavior.
    pub fn proxy_setting(&self) -> ProxySetting {
        match self.network.proxy.as_deref() {
            None => ProxySetting::Ambient,
            Some(value) if value.trim().is_empty() => ProxySetting::Disabled,
            Some(value) => ProxySetting::Url(value.to_string()),
        }
    }

    fn resolved_proxy(&self) -> Result<Option<url::Url>> {
        match self.proxy_setting() {
            ProxySetting::Disabled => Ok(None),
            ProxySetting::Url(url) => url::Url::parse(url.trim())
                .map(Some)
                .map_err(|error| Error::Config(format!("invalid proxy URL: {error}"))),
            ProxySetting::Ambient => Ok(ambient_proxy()),
        }
    }

    fn resolved_no_proxy(&self) -> Vec<String> {
        let raw = self
            .network
            .no_proxy
            .clone()
            .or_else(|| ambient_env(&["NO_PROXY", "no_proxy"]));
        raw.map(|value| {
            value
                .split(',')
                .map(str::trim)
                .filter(|entry| !entry.is_empty())
                .map(str::to_string)
                .collect()
        })
        .unwrap_or_default()
    }

    /// Parse the configured default headers into validated [`Header`] values.
    pub fn header_defaults(&self) -> Result<Vec<Header>> {
        self.headers
            .iter()
            .map(|(name, value)| Header::new(name, value))
            .collect()
    }

    /// Combine config defaults with per-task options into fully resolved
    /// settings.
    pub fn resolve(&self, destination: &Path, options: &TaskOptions) -> Result<ResolvedOptions> {
        let mut request = options.request.merged(&self.header_defaults()?);
        request.allow_cross_origin_auth |= self.network.allow_cross_origin_auth;
        Ok(ResolvedOptions {
            destination: destination.to_path_buf(),
            output: options.output.clone(),
            connections: options
                .connections
                .unwrap_or(self.download.connections)
                .max(1),
            per_host: self.download.per_host.max(1),
            per_host_active: self.download.per_host_active.max(1),
            global: self.download.global.max(1),
            rate_limit: self.download.rate_limit.filter(|value| *value > 0),
            per_host_rate_limit: self.download.per_host_rate_limit.filter(|value| *value > 0),
            task_rate_limit: options.rate_limit.filter(|value| *value > 0),
            file_jobs: options.file_jobs.unwrap_or(self.download.file_jobs).max(1),
            content_cache: options.content_cache.unwrap_or(self.download.content_cache),
            content_cache_dir: self.content_cache_dir()?,
            disk_space_check: self.download.disk_space_check,
            mirrors: options.mirrors.clone(),
            segment_size: self.download.segment_size.max(64 * 1024),
            proxy: self.resolved_proxy()?,
            no_proxy: self.resolved_no_proxy(),
            resume: options.resume.unwrap_or(self.download.resume),
            live_duration_secs: options.live_duration_secs,
            live_segments: options.live_segments,
            live_from_start: options.live_from_start.unwrap_or(false),
            period: options.period.clone(),
            remux_periods: options.remux_periods.unwrap_or(false),
            transcode_periods: options.transcode_periods.unwrap_or(false),
            subtitles: options.subtitles.unwrap_or(false),
            thumbnails: options.thumbnails.unwrap_or(false),
            mux_audio: options.mux_audio.unwrap_or(false),
            verify: options.verify.unwrap_or(self.download.verify),
            checksum: options.checksum.clone(),
            extract: options.extract.unwrap_or(self.download.extract),
            extract_dir: options
                .extract_dir
                .clone()
                .or_else(|| self.download.extract_dir.clone()),
            delete_archive: options
                .delete_archive
                .unwrap_or(self.download.delete_archive),
            cache: options.cache,
            include: options.include.clone(),
            exclude: options.exclude.clone(),
            audio_include: options.audio_include.clone(),
            audio_exclude: options.audio_exclude.clone(),
            request,
            overwrite: options.overwrite,
            rename_on_conflict: options.rename_on_conflict,
            retries: self.network.retries,
            timeout: Duration::from_secs(self.network.timeout_secs.max(1)),
            connect_timeout: Duration::from_secs(self.network.connect_timeout_secs.max(1)),
            user_agent: self.network.user_agent.clone(),
        })
    }
}

impl CoreConfigBuilder {
    /// Replaces the download defaults.
    pub fn download(mut self, download: DownloadConfig) -> Self {
        self.config.download = download;
        self
    }

    /// Replaces the networking defaults.
    pub fn network(mut self, network: NetworkConfig) -> Self {
        self.config.network = network;
        self
    }

    /// Sets the sidecar state directory.
    pub fn state_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.config.state_dir = Some(dir.into());
        self
    }

    /// Replaces the default request headers.
    pub fn headers(mut self, headers: BTreeMap<String, String>) -> Self {
        self.config.headers = headers;
        self
    }

    /// Adds or replaces one default request header.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.config.headers.insert(name.into(), value.into());
        self
    }

    /// Returns the configured value.
    pub fn build(self) -> CoreConfig {
        self.config
    }
}

/// Builds a [`DownloadConfig`] from its defaults.
#[derive(Clone, Debug)]
#[must_use = "builders do nothing unless build() is called"]
pub struct DownloadConfigBuilder {
    config: DownloadConfig,
}

impl DownloadConfig {
    /// Starts a builder with the download defaults.
    pub fn builder() -> DownloadConfigBuilder {
        DownloadConfigBuilder {
            config: DownloadConfig::default(),
        }
    }
}

impl DownloadConfigBuilder {
    /// Sets the default destination directory.
    pub fn dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.config.dir = dir.into();
        self
    }

    /// Sets the default connection count.
    pub fn connections(mut self, connections: usize) -> Self {
        self.config.connections = connections;
        self
    }

    /// Sets the HTTP idle-connection limit per host.
    pub fn per_host(mut self, per_host: usize) -> Self {
        self.config.per_host = per_host;
        self
    }

    /// Sets the active HTTP request budget per host.
    pub fn per_host_active(mut self, per_host_active: usize) -> Self {
        self.config.per_host_active = per_host_active;
        self
    }

    /// Sets the global active HTTP request budget.
    pub fn global(mut self, global: usize) -> Self {
        self.config.global = global;
        self
    }

    /// Sets the global bandwidth limit in bytes per second.
    pub fn rate_limit(mut self, rate_limit: u64) -> Self {
        self.config.rate_limit = Some(rate_limit);
        self
    }

    /// Sets the per-host bandwidth limit in bytes per second.
    pub fn per_host_rate_limit(mut self, per_host_rate_limit: u64) -> Self {
        self.config.per_host_rate_limit = Some(per_host_rate_limit);
        self
    }

    /// Sets the number of concurrent files within one task.
    pub fn file_jobs(mut self, file_jobs: usize) -> Self {
        self.config.file_jobs = file_jobs;
        self
    }

    /// Enables or disables the content-addressed cache.
    pub fn content_cache(mut self, content_cache: bool) -> Self {
        self.config.content_cache = content_cache;
        self
    }

    /// Sets the content-addressed cache root.
    pub fn content_cache_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.config.content_cache_dir = Some(dir.into());
        self
    }

    /// Enables or disables the destination free-space preflight.
    pub fn disk_space_check(mut self, disk_space_check: bool) -> Self {
        self.config.disk_space_check = disk_space_check;
        self
    }

    /// Sets the ranged HTTP segment size in bytes.
    pub fn segment_size(mut self, segment_size: u64) -> Self {
        self.config.segment_size = segment_size;
        self
    }

    /// Enables or disables resume by default.
    pub fn resume(mut self, resume: bool) -> Self {
        self.config.resume = resume;
        self
    }

    /// Sets the default checksum verification policy.
    pub fn verify(mut self, verify: VerifyMode) -> Self {
        self.config.verify = verify;
        self
    }

    /// Enables or disables archive extraction by default.
    pub fn extract(mut self, extract: bool) -> Self {
        self.config.extract = extract;
        self
    }

    /// Sets the default extraction directory.
    pub fn extract_dir(mut self, dir: impl Into<PathBuf>) -> Self {
        self.config.extract_dir = Some(dir.into());
        self
    }

    /// Enables or disables deleting archives after extraction.
    pub fn delete_archive(mut self, delete_archive: bool) -> Self {
        self.config.delete_archive = delete_archive;
        self
    }

    /// Returns the configured value.
    pub fn build(self) -> DownloadConfig {
        self.config
    }
}

/// Builds a [`NetworkConfig`] from its defaults.
#[derive(Clone, Debug)]
#[must_use = "builders do nothing unless build() is called"]
pub struct NetworkConfigBuilder {
    config: NetworkConfig,
}

impl NetworkConfig {
    /// Starts a builder with the networking defaults.
    pub fn builder() -> NetworkConfigBuilder {
        NetworkConfigBuilder {
            config: NetworkConfig::default(),
        }
    }
}

impl NetworkConfigBuilder {
    /// Sets the response/read timeout in seconds.
    pub fn timeout_secs(mut self, timeout_secs: u64) -> Self {
        self.config.timeout_secs = timeout_secs;
        self
    }

    /// Sets the connection timeout in seconds.
    pub fn connect_timeout_secs(mut self, connect_timeout_secs: u64) -> Self {
        self.config.connect_timeout_secs = connect_timeout_secs;
        self
    }

    /// Sets the HTTP retry count.
    pub fn retries(mut self, retries: u32) -> Self {
        self.config.retries = retries;
        self
    }

    /// Sets the default `User-Agent`.
    pub fn user_agent(mut self, user_agent: impl Into<String>) -> Self {
        self.config.user_agent = user_agent.into();
        self
    }

    /// Allows or rejects authentication headers on cross-origin redirects.
    pub fn allow_cross_origin_auth(mut self, allow: bool) -> Self {
        self.config.allow_cross_origin_auth = allow;
        self
    }

    /// Sets an explicit proxy URL.
    pub fn proxy(mut self, proxy: impl Into<String>) -> Self {
        self.config.proxy = Some(proxy.into());
        self
    }

    /// Sets the proxy bypass list.
    pub fn no_proxy(mut self, no_proxy: impl Into<String>) -> Self {
        self.config.no_proxy = Some(no_proxy.into());
        self
    }

    /// Sets the additional CA certificate bundle path.
    pub fn ca_certificate(mut self, path: impl Into<PathBuf>) -> Self {
        self.config.ca_certificate = Some(path.into());
        self
    }

    /// Returns the configured value.
    pub fn build(self) -> NetworkConfig {
        self.config
    }
}

/// Returns `~/.shaul`, the shared base directory for state and caches.
pub fn shaul_home() -> Result<PathBuf> {
    let base = BaseDirs::new()
        .ok_or_else(|| Error::Config("cannot determine home directory".to_string()))?;
    Ok(base.home_dir().join(".shaul"))
}

/// Parse a verification mode from its CLI/config spelling.
pub fn parse_verify_mode(value: &str) -> Result<VerifyMode> {
    match value.trim().to_ascii_lowercase().as_str() {
        "auto" => Ok(VerifyMode::Auto),
        "require" | "required" => Ok(VerifyMode::Require),
        "disabled" | "disable" | "off" | "none" => Ok(VerifyMode::Disabled),
        _ => Err(Error::Config(format!("invalid verify mode: {value}"))),
    }
}

/// Canonical string for a verification mode.
pub fn verify_mode_str(mode: VerifyMode) -> &'static str {
    match mode {
        VerifyMode::Auto => "auto",
        VerifyMode::Require => "require",
        VerifyMode::Disabled => "disabled",
    }
}

/// Parse a byte size such as `8MiB`, `1.5G` or a plain number of bytes.
pub fn parse_bytes(value: &str) -> Result<u64> {
    let value = value.trim();
    if value.is_empty() {
        return Err(Error::Config("empty byte size".to_string()));
    }
    let split = value
        .find(|character: char| !character.is_ascii_digit() && character != '.')
        .unwrap_or(value.len());
    let (number, suffix) = value.split_at(split);
    let number: f64 = number
        .parse()
        .map_err(|_| Error::Config(format!("invalid byte size: {value}")))?;
    if !number.is_finite() || number < 0.0 {
        return Err(Error::Config(format!("invalid byte size: {value}")));
    }
    let multiplier = match suffix.trim().to_ascii_lowercase().as_str() {
        "" | "b" => 1.0,
        "k" | "kb" => 1024.0,
        "ki" | "kib" => 1024.0,
        "m" | "mb" => 1024.0 * 1024.0,
        "mi" | "mib" => 1024.0 * 1024.0,
        "g" | "gb" => 1024.0 * 1024.0 * 1024.0,
        "gi" | "gib" => 1024.0 * 1024.0 * 1024.0,
        "t" | "tb" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        "ti" | "tib" => 1024.0 * 1024.0 * 1024.0 * 1024.0,
        other => {
            return Err(Error::Config(format!(
                "invalid byte size suffix in {value}: {other}"
            )));
        }
    };
    let bytes = number * multiplier;
    if bytes > u64::MAX as f64 {
        return Err(Error::Config(format!("byte size is too large: {value}")));
    }
    Ok(bytes as u64)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn default_concurrency_favors_throughput() {
        let config = CoreConfig::default();
        assert_eq!(config.download.connections, 16);
        assert_eq!(config.download.file_jobs, 4);
    }

    #[test]
    fn default_paths_use_home_dot_shaul() {
        let home = BaseDirs::new().unwrap().home_dir().to_path_buf();
        let root = home.join(".shaul");
        assert_eq!(CoreConfig::default_state_dir().unwrap(), root.join("tasks"));
        assert_eq!(
            CoreConfig::default().content_cache_dir().unwrap(),
            root.join("cache").join("content")
        );
        assert_eq!(shaul_home().unwrap(), root);
    }

    #[test]
    fn proxy_setting_distinguishes_ambient_and_disabled() {
        let mut config = CoreConfig::default();
        assert_eq!(config.proxy_setting(), ProxySetting::Ambient);
        config.network.proxy = Some("http://127.0.0.1:8080".to_string());
        assert_eq!(
            config.proxy_setting(),
            ProxySetting::Url("http://127.0.0.1:8080".to_string())
        );
        config.network.proxy = Some(String::new());
        assert_eq!(config.proxy_setting(), ProxySetting::Disabled);
        config.network.proxy = Some("   ".to_string());
        assert_eq!(config.proxy_setting(), ProxySetting::Disabled);
    }

    #[test]
    fn parses_byte_sizes() {
        assert_eq!(parse_bytes("8MiB").unwrap(), 8 * 1024 * 1024);
        assert_eq!(parse_bytes("1.5G").unwrap(), 1_610_612_736);
    }

    #[test]
    fn task_auth_overrides_config_authorization_header() {
        let mut config = CoreConfig::default();
        config
            .headers
            .insert("Authorization".to_string(), "Bearer config".to_string());
        let mut options = TaskOptions::default();
        options.request.auth = Some(crate::header::Auth::bearer("task"));
        let resolved = config
            .resolve(Path::new("/tmp"), &options)
            .expect("resolve should succeed");
        assert_eq!(
            resolved.request.auth,
            Some(crate::header::Auth::bearer("task"))
        );
    }

    #[test]
    fn resolves_rate_limits_and_file_jobs() {
        let mut config = CoreConfig::default();
        config.download.rate_limit = Some(1024);
        config.download.per_host_rate_limit = Some(512);
        config.download.file_jobs = 4;
        config.download.content_cache = true;
        let options = TaskOptions {
            rate_limit: Some(2048),
            file_jobs: Some(2),
            content_cache: Some(false),
            ..TaskOptions::default()
        };
        let resolved = config.resolve(Path::new("."), &options).unwrap();
        assert_eq!(resolved.rate_limit, Some(1024));
        assert_eq!(resolved.per_host_rate_limit, Some(512));
        assert_eq!(resolved.task_rate_limit, Some(2048));
        assert_eq!(resolved.file_jobs, 2);
        assert_eq!(resolved.per_host_active, 16);
        assert!(!resolved.content_cache);
        assert!(resolved.content_cache_dir.ends_with("content"));
    }

    #[test]
    fn cache_override_is_preserved_without_a_backend_default() {
        let config = CoreConfig::default();
        let resolved = config
            .resolve(Path::new("/tmp"), &TaskOptions::default())
            .unwrap();
        assert_eq!(resolved.cache, None);

        let options = TaskOptions {
            cache: Some(true),
            ..TaskOptions::default()
        };
        let resolved = config.resolve(Path::new("/tmp"), &options).unwrap();
        assert_eq!(resolved.cache, Some(true));
    }

    #[test]
    fn effective_rate_uses_the_lower_of_global_and_task_limits() {
        let mut options = CoreConfig::default()
            .resolve(Path::new("."), &TaskOptions::default())
            .unwrap();
        assert_eq!(options.rate_limit_bps(), None);
        options.rate_limit = Some(1_000);
        assert_eq!(options.rate_limit_bps(), Some(1_000));
        options.task_rate_limit = Some(500);
        assert_eq!(options.rate_limit_bps(), Some(500));
        options.rate_limit = Some(2_000);
        assert_eq!(options.rate_limit_bps(), Some(500));
    }

    #[test]
    fn resolves_live_from_start() {
        let config = CoreConfig::default();
        let resolved = config
            .resolve(
                Path::new("."),
                &TaskOptions {
                    live_from_start: Some(true),
                    ..TaskOptions::default()
                },
            )
            .unwrap();
        assert!(resolved.live_from_start);

        let default = config
            .resolve(Path::new("."), &TaskOptions::default())
            .unwrap();
        assert!(!default.live_from_start);
    }

    #[test]
    fn resolves_audio_rendition_filters() {
        let config = CoreConfig::default();
        let options = TaskOptions {
            audio_include: vec!["*en*".to_string()],
            audio_exclude: vec!["*commentary*".to_string()],
            ..TaskOptions::default()
        };
        let resolved = config.resolve(Path::new("."), &options).unwrap();
        assert_eq!(resolved.audio_include, vec!["*en*".to_string()]);
        assert_eq!(resolved.audio_exclude, vec!["*commentary*".to_string()]);
    }

    #[test]
    fn resolves_a_dash_period_selector() {
        let config = CoreConfig::default();
        let options = TaskOptions {
            period: Some("p2".to_string()),
            ..TaskOptions::default()
        };
        let resolved = config.resolve(Path::new("."), &options).unwrap();
        assert_eq!(resolved.period.as_deref(), Some("p2"));
    }

    #[test]
    fn resolves_subtitle_sidecars_opt_in() {
        let config = CoreConfig::default();
        let resolved = config
            .resolve(Path::new("."), &TaskOptions::default())
            .unwrap();
        assert!(!resolved.subtitles);

        let options = TaskOptions {
            subtitles: Some(true),
            ..TaskOptions::default()
        };
        let resolved = config.resolve(Path::new("."), &options).unwrap();
        assert!(resolved.subtitles);
    }

    #[test]
    fn resolves_thumbnail_sidecars_opt_in() {
        let config = CoreConfig::default();
        let resolved = config
            .resolve(Path::new("."), &TaskOptions::default())
            .unwrap();
        assert!(!resolved.thumbnails);

        let options = TaskOptions {
            thumbnails: Some(true),
            ..TaskOptions::default()
        };
        let resolved = config.resolve(Path::new("."), &options).unwrap();
        assert!(resolved.thumbnails);
    }

    #[test]
    fn resolves_period_remux_opt_in() {
        let config = CoreConfig::default();
        let resolved = config
            .resolve(Path::new("."), &TaskOptions::default())
            .unwrap();
        assert!(!resolved.remux_periods);

        let options = TaskOptions {
            remux_periods: Some(true),
            ..TaskOptions::default()
        };
        let resolved = config.resolve(Path::new("."), &options).unwrap();
        assert!(resolved.remux_periods);
    }

    #[test]
    fn resolves_period_transcoding_opt_in() {
        let config = CoreConfig::default();
        let resolved = config
            .resolve(Path::new("."), &TaskOptions::default())
            .unwrap();
        assert!(!resolved.transcode_periods);

        let options = TaskOptions {
            transcode_periods: Some(true),
            ..TaskOptions::default()
        };
        let resolved = config.resolve(Path::new("."), &options).unwrap();
        assert!(resolved.transcode_periods);
        assert!(!resolved.remux_periods);
    }

    #[test]
    fn resolves_mux_audio_opt_in() {
        let config = CoreConfig::default();
        let resolved = config
            .resolve(Path::new("."), &TaskOptions::default())
            .unwrap();
        assert!(!resolved.mux_audio);

        let options = TaskOptions {
            mux_audio: Some(true),
            ..TaskOptions::default()
        };
        let resolved = config.resolve(Path::new("."), &options).unwrap();
        assert!(resolved.mux_audio);
    }

    #[test]
    fn builders_start_from_defaults_and_set_fields() {
        assert_eq!(DownloadConfig::builder().build(), DownloadConfig::default());
        assert_eq!(NetworkConfig::builder().build(), NetworkConfig::default());
        assert_eq!(CoreConfig::builder().build(), CoreConfig::default());

        let config = CoreConfig::builder()
            .download(
                DownloadConfig::builder()
                    .dir("/tmp/downloads")
                    .connections(4)
                    .rate_limit(1024)
                    .content_cache(true)
                    .build(),
            )
            .network(
                NetworkConfig::builder()
                    .timeout_secs(5)
                    .proxy("http://127.0.0.1:8080")
                    .build(),
            )
            .state_dir("/tmp/state")
            .header("X-Test", "yes")
            .build();
        assert_eq!(config.download.dir, PathBuf::from("/tmp/downloads"));
        assert_eq!(config.download.connections, 4);
        assert_eq!(config.download.rate_limit, Some(1024));
        assert!(config.download.content_cache);
        assert_eq!(config.network.timeout_secs, 5);
        assert_eq!(
            config.network.proxy.as_deref(),
            Some("http://127.0.0.1:8080")
        );
        assert_eq!(config.state_dir.as_deref(), Some(Path::new("/tmp/state")));
        assert_eq!(
            config.headers.get("X-Test").map(String::as_str),
            Some("yes")
        );
    }
}
