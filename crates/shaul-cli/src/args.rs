use std::path::PathBuf;

use clap::{ArgAction, Args, Parser, Subcommand};
use shaul::{
    Auth, Checksum, Error, Header, ParseOptions, RequestOptions, Result, TaskOptions,
    TaskStoreKind, VerifyMode,
};

use crate::support::{
    parse_basic_auth, parse_checksum, parse_headers, read_header_file, validate_http_method,
};

#[derive(Parser, Debug)]
#[command(
    name = "shaul",
    version,
    about = "A unified, resumable download engine for HTTP, HLS/DASH, FTP, BitTorrent and model hubs",
    disable_help_subcommand = true
)]
pub struct Cli {
    /// Path to config.toml (overrides SHAUL_CONFIG and the ~/.shaul default)
    #[arg(long, global = true, value_name = "PATH")]
    pub config: Option<PathBuf>,

    /// Emit NDJSON events / JSON output
    #[arg(long, global = true)]
    pub json: bool,

    /// Suppress progress output
    #[arg(long, short = 'q', global = true)]
    pub quiet: bool,

    /// Increase log verbosity
    #[arg(long, short = 'v', global = true, action = ArgAction::Count)]
    pub verbose: u8,

    /// HTTP/HTTPS/SOCKS proxy URL (empty disables environment proxies)
    #[arg(long, global = true, value_name = "URL")]
    pub proxy: Option<String>,

    /// Comma-separated hosts that bypass the proxy
    #[arg(long, global = true, value_name = "HOSTS")]
    pub no_proxy: Option<String>,

    /// Maximum active HTTP file transfers across all tasks
    #[arg(long = "global-connections", global = true, value_name = "N")]
    pub global_connections: Option<usize>,

    /// Maximum active HTTP file transfers per host
    #[arg(long = "per-host-active", global = true, value_name = "N")]
    pub per_host_active: Option<usize>,

    /// Per-host bandwidth limit (for example 10MiB, 500K)
    #[arg(long = "per-host-limit", global = true, value_name = "RATE")]
    pub per_host_limit: Option<String>,

    /// Retry attempts for failed transfers
    #[arg(long, global = true, value_name = "N")]
    pub retries: Option<u32>,

    /// Total request timeout in seconds
    #[arg(long, global = true, value_name = "SECS")]
    pub timeout: Option<u64>,

    /// Connection timeout in seconds
    #[arg(long = "connect-timeout", global = true, value_name = "SECS")]
    pub connect_timeout: Option<u64>,

    /// User-Agent header sent with every request
    #[arg(long = "user-agent", global = true, value_name = "VALUE")]
    pub user_agent: Option<String>,

    /// Additional root CA certificates in PEM format
    #[arg(long = "cacert", global = true, value_name = "PATH")]
    pub cacert: Option<PathBuf>,

    /// Disable Hugging Face Xet transfers (use plain HTTP)
    #[arg(long = "no-xet", global = true)]
    pub no_xet: bool,

    #[command(subcommand)]
    pub command: Commands,
}

#[derive(Subcommand, Debug)]
pub enum Commands {
    /// Download links immediately
    Download(DownloadArgs),
    /// Add links to the persistent queue
    Add(DownloadArgs),
    /// Run the queue worker
    Run(RunArgs),
    /// List known tasks
    List(ListArgs),
    /// Show a task
    Status(IdArgs),
    /// Pause one or more tasks
    Pause(IdsArgs),
    /// Requeue paused or failed tasks
    Resume(IdsArgs),
    /// Cancel one or more tasks
    Cancel(IdsArgs),
    /// Resolve a link without downloading
    Info(InfoArgs),
    /// Manage configuration
    Config(ConfigArgs),
    /// Manage the task store
    Store(StoreArgs),
    /// Manage ED2K servers
    Ed2k(Ed2kArgs),
    /// Check config, directories, proxy and provider credentials
    Doctor,
    /// Show task and content-cache statistics
    Stats,
    /// Remove finished tasks and/or content-cache entries
    Clean(CleanArgs),
    /// Serve the Model Context Protocol over stdin/stdout
    Mcp,
    /// Generate shell completions
    Completions { shell: clap_complete::Shell },
}

#[derive(Args, Debug, Clone, Default)]
pub struct RequestArgs {
    /// Extra HTTP header, repeatable ("Name: value")
    #[arg(long = "header", short = 'H', value_name = "NAME: VALUE")]
    pub header: Vec<String>,

    /// Read headers from a file (one "Name: value" per line)
    #[arg(long, value_name = "PATH")]
    pub header_file: Option<PathBuf>,

    /// Bearer token for the request
    #[arg(long, value_name = "TOKEN")]
    pub bearer_token: Option<String>,

    /// Basic auth credentials ("user:password")
    #[arg(long, value_name = "USER:PASSWORD")]
    pub basic: Option<String>,

    /// Allow Authorization/Cookie headers to follow cross-origin redirects
    #[arg(long)]
    pub allow_cross_origin_auth: bool,
}

#[derive(Args, Debug)]
pub struct DownloadArgs {
    /// One or more links to download
    #[arg(value_name = "LINK", required_unless_present = "input_file")]
    pub links: Vec<String>,

    /// Read links from a file (one per line, `#` comments ignored)
    #[arg(long, value_name = "PATH")]
    pub input_file: Option<PathBuf>,

    /// Download directory (defaults to the configured download.dir)
    #[arg(long, short = 'd', value_name = "DIR")]
    pub dir: Option<PathBuf>,

    /// Output file or directory (HTTP/FTP/HLS/DASH links)
    #[arg(long, short = 'o', value_name = "PATH")]
    pub output: Option<PathBuf>,

    /// Connections per file
    #[arg(long, short = 'n', value_name = "N")]
    pub connections: Option<usize>,

    /// Additional bandwidth cap for this task (for example 10MiB, 500K)
    #[arg(long, value_name = "RATE")]
    pub limit: Option<String>,

    /// Files downloaded concurrently within a multi-file task
    #[arg(long, value_name = "N")]
    pub file_jobs: Option<usize>,

    /// Alternate HTTP(S) URL for the same file (repeatable)
    #[arg(long, value_name = "URL")]
    pub mirror: Vec<String>,

    /// Queue priority; larger values run first
    #[arg(long, value_name = "N")]
    pub priority: Option<i32>,

    /// Enable resume (default)
    #[arg(long, conflicts_with = "no_resume")]
    pub resume: bool,

    /// Disable resume for this task
    #[arg(long)]
    pub no_resume: bool,

    /// Stop a live HLS/DASH capture after this duration (for example 30m, 1h)
    #[arg(long, value_name = "DURATION")]
    pub live_duration: Option<String>,

    /// Stop a live HLS/DASH capture after this many segments
    #[arg(long, value_name = "N")]
    pub live_segments: Option<usize>,

    /// Start a live DASH capture at the beginning of the available DVR window
    #[arg(long)]
    pub live_from_start: bool,

    /// Download only one DASH Period (id or 1-based index)
    #[arg(long, value_name = "ID|INDEX")]
    pub period: Option<String>,

    /// Remux static DASH Periods with different init/MIME/codecs via ffmpeg
    #[arg(long)]
    pub remux_periods: bool,

    /// Re-encode static DASH Periods to a common codec pair via ffmpeg
    #[arg(long)]
    pub transcode_periods: bool,

    /// Download DASH text tracks as separate sidecar files
    #[arg(long)]
    pub subtitles: bool,

    /// Download DASH image tracks as separate sidecar files
    #[arg(long)]
    pub thumbnails: bool,

    /// Require checksum verification (fails if no checksum is known)
    #[arg(long, conflicts_with = "no_verify")]
    pub verify: bool,

    /// Disable checksum verification
    #[arg(long)]
    pub no_verify: bool,

    /// Expected checksum (`sha256:<hex>`, `sha512:<hex>`, `sha1:<hex>`, `md5:<hex>`)
    #[arg(long, conflicts_with = "checksum_file", value_name = "ALG:HEX")]
    pub checksum: Option<String>,

    /// Read an expected checksum from a file (first non-comment line)
    #[arg(long, value_name = "PATH")]
    pub checksum_file: Option<PathBuf>,

    /// Extract archives after a successful download
    #[arg(long, conflicts_with = "no_extract")]
    pub extract: bool,

    /// Disable archive extraction for this task
    #[arg(long)]
    pub no_extract: bool,

    /// Extraction root (defaults to the task destination)
    #[arg(long, value_name = "DIR")]
    pub extract_dir: Option<PathBuf>,

    /// Delete the archive after successful extraction
    #[arg(long, conflicts_with = "no_delete_archive")]
    pub delete_archive: bool,

    /// Keep the archive after extraction
    #[arg(long)]
    pub no_delete_archive: bool,

    /// Populate the provider cache for Hub tasks
    #[arg(long, conflicts_with = "no_cache")]
    pub cache: bool,

    /// Disable the provider cache for Hub tasks
    #[arg(long)]
    pub no_cache: bool,

    /// Reuse verified files through the content-addressed cache
    #[arg(long, conflicts_with = "no_content_cache")]
    pub content_cache: bool,

    /// Disable the content-addressed cache
    #[arg(long)]
    pub no_content_cache: bool,

    /// Overwrite existing destination files
    #[arg(long, conflicts_with = "rename")]
    pub overwrite: bool,

    /// Rename the destination on conflict (file-1.ext, file-2.ext, ...)
    #[arg(long)]
    pub rename: bool,

    /// Bypass active-task de-duplication (and overwrite files)
    #[arg(long)]
    pub force: bool,

    /// Revision for hub links
    #[arg(long)]
    pub revision: Option<String>,

    /// Include glob for Hub, BitTorrent, HLS or DASH selection (repeatable)
    #[arg(long)]
    pub include: Vec<String>,

    /// Exclude glob for Hub, BitTorrent, HLS or DASH selection (repeatable)
    #[arg(long)]
    pub exclude: Vec<String>,

    /// Mux a separate HLS/DASH audio rendition into the output with ffmpeg
    #[arg(long)]
    pub mux_audio: bool,

    /// Include glob for HLS/DASH audio renditions (repeatable)
    #[arg(long)]
    pub audio_include: Vec<String>,

    /// Exclude glob for HLS/DASH audio renditions (repeatable)
    #[arg(long)]
    pub audio_exclude: Vec<String>,

    /// HTTP method for direct HTTP(S) downloads (default GET)
    #[arg(long, value_name = "METHOD")]
    pub method: Option<String>,

    /// Request body for direct HTTP(S) downloads; implies POST unless --method is set
    #[arg(long, value_name = "DATA", conflicts_with = "data_file")]
    pub data: Option<String>,

    /// Read the direct-download request body from a UTF-8 file
    #[arg(long, value_name = "PATH", conflicts_with = "data")]
    pub data_file: Option<PathBuf>,

    #[command(flatten)]
    pub request: RequestArgs,
}

#[derive(Args, Debug)]
pub struct InfoArgs {
    /// Link to resolve
    #[arg(value_name = "LINK")]
    pub link: String,

    /// Expected checksum
    #[arg(long, value_name = "ALG:HEX")]
    pub checksum: Option<String>,

    /// Revision for hub links
    #[arg(long)]
    pub revision: Option<String>,

    /// Include glob for Hub, HLS or DASH selection (repeatable)
    #[arg(long)]
    pub include: Vec<String>,

    /// Exclude glob for Hub, HLS or DASH selection (repeatable)
    #[arg(long)]
    pub exclude: Vec<String>,

    /// DASH Period id or 1-based index
    #[arg(long, value_name = "ID|INDEX")]
    pub period: Option<String>,

    /// Allow incompatible static DASH Periods to be remuxed
    #[arg(long)]
    pub remux_periods: bool,

    /// Include glob for HLS/DASH audio renditions (repeatable)
    #[arg(long)]
    pub audio_include: Vec<String>,

    /// Exclude glob for HLS/DASH audio renditions (repeatable)
    #[arg(long)]
    pub audio_exclude: Vec<String>,

    #[command(flatten)]
    pub request: RequestArgs,
}

#[derive(Args, Debug)]
pub struct RunArgs {
    /// Number of tasks processed concurrently
    #[arg(long, short = 'j', default_value_t = 1, value_name = "N")]
    pub jobs: usize,

    /// Global bandwidth limit for the worker (for example 10MiB, 500K)
    #[arg(long, value_name = "RATE")]
    pub limit: Option<String>,

    /// Files downloaded concurrently within each task
    #[arg(long, value_name = "N")]
    pub file_jobs: Option<usize>,

    /// Exit when the queue is empty instead of waiting for new tasks
    #[arg(long)]
    pub once: bool,

    /// Reload config.toml when it changes between scheduling batches
    #[arg(long)]
    pub reload_on_change: bool,
}

#[derive(Args, Debug)]
pub struct StoreArgs {
    #[command(subcommand)]
    pub command: StoreCmd,
}

#[derive(Subcommand, Debug)]
pub enum StoreCmd {
    /// Copy tasks and resume manifests to the other store
    Migrate(MigrateArgs),
}

#[derive(Args, Debug)]
pub struct MigrateArgs {
    /// Destination store
    #[arg(long, value_name = "sidecar|sqlite", value_parser = parse_store_kind)]
    pub to: TaskStoreKind,

    /// Delete tasks from the source store after a successful copy
    #[arg(long)]
    pub remove_source: bool,
}

fn parse_store_kind(value: &str) -> std::result::Result<TaskStoreKind, String> {
    value
        .parse::<TaskStoreKind>()
        .map_err(|error| error.to_string())
}

#[derive(Args, Debug)]
pub struct CleanArgs {
    /// Remove completed tasks
    #[arg(long)]
    pub completed: bool,
    /// Remove cancelled tasks
    #[arg(long)]
    pub cancelled: bool,
    /// Remove failed tasks
    #[arg(long)]
    pub failed: bool,
    /// Remove all finished tasks (completed, cancelled and failed)
    #[arg(long)]
    pub finished: bool,
    /// Remove every content-cache entry
    #[arg(long)]
    pub cache: bool,
    /// With --cache, remove entries older than this duration (for example
    /// `30d`, `12h`). Without --cache-max-size, only age is used.
    #[arg(long, value_name = "DURATION", requires = "cache")]
    pub cache_older_than: Option<String>,
    /// With --cache, keep the cache under this total size, removing the
    /// oldest entries first (for example `50GiB`).
    #[arg(long, value_name = "SIZE", requires = "cache")]
    pub cache_max_size: Option<String>,
    /// Remove `.shaul.part` files left by completed or cancelled tasks
    #[arg(long)]
    pub orphans: bool,
    /// Show what would be removed without deleting anything
    #[arg(long)]
    pub dry_run: bool,
}

#[derive(Args, Debug)]
pub struct IdArgs {
    /// Task id (full UUID or unique prefix)
    pub id: String,
}

#[derive(Args, Debug)]
pub struct ListArgs {
    /// Only include tasks in this state (repeatable)
    #[arg(long, value_name = "STATE")]
    pub status: Vec<String>,
}

#[derive(Args, Debug)]
pub struct IdsArgs {
    /// Task ids (full UUID or unique prefix)
    #[arg(value_name = "ID", required_unless_present = "all")]
    pub ids: Vec<String>,

    /// Apply to every task in a matching state
    #[arg(long, conflicts_with = "ids")]
    pub all: bool,

    /// With --all, only include tasks in this state (repeatable)
    #[arg(long, value_name = "STATE", requires = "all")]
    pub status: Vec<String>,
}

#[derive(Args, Debug)]
pub struct ConfigArgs {
    #[command(subcommand)]
    pub command: ConfigCmd,
}

/// ED2K server management.
#[derive(Args, Debug)]
pub struct Ed2kArgs {
    /// ED2K server command.
    #[command(subcommand)]
    pub command: Ed2kCmd,
}

/// ED2K server management commands.
#[derive(Subcommand, Debug)]
pub enum Ed2kCmd {
    /// Add an `ed2k://|server|IP|PORT|/` link to the server list
    AddServer(AddServerArgs),
    /// Download and validate `ed2k.server_list_url` into `ed2k.server_list`
    UpdateServerlist,
}

/// Arguments for `ed2k add-server`.
#[derive(Args, Debug)]
pub struct AddServerArgs {
    /// `ed2k://|server|IP|PORT|/` link
    pub link: String,
}

#[derive(Subcommand, Debug)]
pub enum ConfigCmd {
    /// Print the resolved config file path
    Path,
    /// Print the effective configuration as TOML
    Show,
    /// Print a single effective config value
    Get { key: String },
    /// Set a value in the config file
    Set { key: String, value: String },
    /// Write a default config file
    Init {
        #[arg(long)]
        force: bool,
    },
    /// Open the config file in $VISUAL / $EDITOR
    Edit,
}

impl RequestArgs {
    pub fn to_settings(&self) -> Result<RequestOptions> {
        let mut headers = parse_headers(&self.header)?;
        if let Some(path) = &self.header_file {
            headers.extend(read_header_file(path)?);
        }
        let auth = match (&self.bearer_token, &self.basic) {
            (Some(_), Some(_)) => {
                return Err(Error::Config(
                    "use either --bearer-token or --basic, not both".to_string(),
                ));
            }
            (Some(token), None) => Some(Auth::bearer(token.clone())),
            (None, Some(value)) => Some(parse_basic_auth(value)?),
            (None, None) => None,
        };
        Ok(RequestOptions {
            headers,
            auth,
            allow_cross_origin_auth: self.allow_cross_origin_auth,
            ..RequestOptions::default()
        })
    }
}

impl DownloadArgs {
    pub fn to_task_options(&self) -> Result<TaskOptions> {
        let resume = if self.no_resume {
            Some(false)
        } else if self.resume {
            Some(true)
        } else {
            None
        };
        let verify = if self.no_verify {
            Some(VerifyMode::Disabled)
        } else if self.verify {
            Some(VerifyMode::Require)
        } else {
            None
        };
        let extract = if self.no_extract {
            Some(false)
        } else if self.extract {
            Some(true)
        } else {
            None
        };
        let checksum = parse_checksum(&self.checksum, &self.checksum_file)?;
        let cache = if self.no_cache {
            Some(false)
        } else if self.cache {
            Some(true)
        } else {
            None
        };
        let content_cache = if self.no_content_cache {
            Some(false)
        } else if self.content_cache {
            Some(true)
        } else {
            None
        };
        let rate_limit = self.limit.as_deref().map(shaul::parse_bytes).transpose()?;
        let mirrors = self
            .mirror
            .iter()
            .map(|value| {
                let url = url::Url::parse(value).map_err(|error| {
                    Error::Config(format!("invalid mirror URL {value}: {error}"))
                })?;
                if !matches!(url.scheme(), "http" | "https") {
                    return Err(Error::Config(format!(
                        "mirror URL must use http or https: {value}"
                    )));
                }
                Ok(url)
            })
            .collect::<Result<Vec<_>>>()?;
        let mut request = self.request.to_settings()?;
        if let Some(method) = &self.method {
            request.method = Some(validate_http_method(method)?);
        }
        if let Some(data) = &self.data {
            request.body = Some(data.clone());
        } else if let Some(path) = &self.data_file {
            request.body = Some(std::fs::read_to_string(path).map_err(|error| {
                Error::Config(format!(
                    "could not read request body from {}: {error}",
                    path.display()
                ))
            })?);
        }
        if request.body.is_some() && request.method.is_none() {
            request.method = Some("POST".to_string());
        }
        let live_duration_secs = self
            .live_duration
            .as_deref()
            .map(crate::maintenance::parse_duration)
            .transpose()?
            .map(|duration| {
                let seconds = duration.as_secs();
                if seconds == 0 {
                    return Err(Error::Config(
                        "--live-duration must be greater than zero".to_string(),
                    ));
                }
                Ok(seconds)
            })
            .transpose()?;
        let live_segments = match self.live_segments {
            Some(0) => {
                return Err(Error::Config(
                    "--live-segments must be greater than zero".to_string(),
                ));
            }
            value => value,
        };
        Ok(TaskOptions {
            output: self.output.clone(),
            connections: self.connections,
            rate_limit,
            file_jobs: self.file_jobs.map(|value| value.max(1)),
            mirrors,
            priority: self.priority,
            resume,
            live_duration_secs,
            live_segments,
            live_from_start: self.live_from_start.then_some(true),
            period: self.period.clone(),
            remux_periods: (self.remux_periods || self.transcode_periods).then_some(true),
            transcode_periods: self.transcode_periods.then_some(true),
            subtitles: self.subtitles.then_some(true),
            thumbnails: self.thumbnails.then_some(true),
            mux_audio: self.mux_audio.then_some(true),
            verify,
            checksum,
            extract,
            extract_dir: self.extract_dir.clone(),
            delete_archive: if self.no_delete_archive {
                Some(false)
            } else {
                self.delete_archive.then_some(true)
            },
            cache,
            content_cache,
            request,
            revision: self.revision.clone(),
            include: self.include.clone(),
            exclude: self.exclude.clone(),
            audio_include: self.audio_include.clone(),
            audio_exclude: self.audio_exclude.clone(),
            overwrite: self.overwrite || self.force,
            rename_on_conflict: self.rename,
            force: self.force,
        })
    }
}

impl InfoArgs {
    pub fn to_parse_options(&self) -> Result<ParseOptions> {
        Ok(ParseOptions {
            request: self.request.to_settings()?,
            checksum: parse_checksum(&self.checksum, &None)?,
            revision: self.revision.clone(),
            include: self.include.clone(),
            exclude: self.exclude.clone(),
            period: self.period.clone(),
            remux_periods: self.remux_periods,
            mirrors: Vec::new(),
            audio_include: self.audio_include.clone(),
            audio_exclude: self.audio_exclude.clone(),
        })
    }
}

#[allow(dead_code)]
fn _assert_header(_: Header, _: Checksum) {}
