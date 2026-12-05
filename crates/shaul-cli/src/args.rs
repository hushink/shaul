use std::path::PathBuf;

use shaul::{
    Auth, Checksum, Error, Header, ParseOptions, RequestOptions, Result, TaskOptions,
    TaskStoreKind, VerifyMode,
};
use zora::{Command, Flag, Positional, ValueParser};

use crate::support::{
    parse_basic_auth, parse_checksum, parse_headers, read_header_file, validate_http_method,
};

#[derive(Debug)]
pub struct Cli {
    pub config: Option<PathBuf>,
    pub json: bool,
    pub quiet: bool,
    pub verbose: u8,
    pub proxy: Option<String>,
    pub no_proxy: Option<String>,
    pub global_connections: Option<usize>,
    pub per_host_active: Option<usize>,
    pub per_host_limit: Option<String>,
    pub retries: Option<u32>,
    pub timeout: Option<u64>,
    pub connect_timeout: Option<u64>,
    pub user_agent: Option<String>,
    pub cacert: Option<PathBuf>,
    pub no_xet: bool,
    pub command: Commands,
}

#[derive(Debug)]
pub enum Commands {
    Download(DownloadArgs),
    Add(DownloadArgs),
    Run(RunArgs),
    List(ListArgs),
    Status(IdArgs),
    Pause(IdsArgs),
    Resume(IdsArgs),
    Cancel(IdsArgs),
    Info(InfoArgs),
    Config(ConfigArgs),
    Store(StoreArgs),
    Ed2k(Ed2kArgs),
    Doctor,
    Stats,
    Clean(CleanArgs),
}

#[derive(Debug, Clone, Default)]
pub struct RequestArgs {
    pub header: Vec<String>,
    pub header_file: Option<PathBuf>,
    pub bearer_token: Option<String>,
    pub basic: Option<String>,
    pub allow_cross_origin_auth: bool,
}

#[derive(Debug)]
pub struct DownloadArgs {
    pub links: Vec<String>,
    pub input_file: Option<PathBuf>,
    pub dir: Option<PathBuf>,
    pub output: Option<PathBuf>,
    pub connections: Option<usize>,
    pub limit: Option<String>,
    pub file_jobs: Option<usize>,
    pub mirror: Vec<String>,
    pub priority: Option<i32>,
    pub resume: bool,
    pub no_resume: bool,
    pub live_duration: Option<String>,
    pub live_segments: Option<usize>,
    pub live_from_start: bool,
    pub period: Option<String>,
    pub remux_periods: bool,
    pub transcode_periods: bool,
    pub subtitles: bool,
    pub thumbnails: bool,
    pub verify: bool,
    pub no_verify: bool,
    pub checksum: Option<String>,
    pub checksum_file: Option<PathBuf>,
    pub extract: bool,
    pub no_extract: bool,
    pub extract_dir: Option<PathBuf>,
    pub delete_archive: bool,
    pub no_delete_archive: bool,
    pub cache: bool,
    pub no_cache: bool,
    pub content_cache: bool,
    pub no_content_cache: bool,
    pub overwrite: bool,
    pub rename: bool,
    pub force: bool,
    pub revision: Option<String>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub mux_audio: bool,
    pub audio_include: Vec<String>,
    pub audio_exclude: Vec<String>,
    pub method: Option<String>,
    pub data: Option<String>,
    pub data_file: Option<PathBuf>,
    pub request: RequestArgs,
}

#[derive(Debug)]
pub struct InfoArgs {
    pub link: String,
    pub checksum: Option<String>,
    pub revision: Option<String>,
    pub include: Vec<String>,
    pub exclude: Vec<String>,
    pub period: Option<String>,
    pub remux_periods: bool,
    pub audio_include: Vec<String>,
    pub audio_exclude: Vec<String>,
    pub request: RequestArgs,
}

#[derive(Debug)]
pub struct RunArgs {
    pub jobs: usize,
    pub limit: Option<String>,
    pub file_jobs: Option<usize>,
    pub once: bool,
    pub reload_on_change: bool,
}

#[derive(Debug)]
pub struct StoreArgs {
    pub command: StoreCmd,
}

#[derive(Debug)]
pub enum StoreCmd {
    Migrate(MigrateArgs),
}

#[derive(Debug)]
pub struct MigrateArgs {
    pub to: TaskStoreKind,
    pub remove_source: bool,
}

#[derive(Debug)]
pub struct CleanArgs {
    pub completed: bool,
    pub cancelled: bool,
    pub failed: bool,
    pub finished: bool,
    pub cache: bool,
    pub cache_older_than: Option<String>,
    pub cache_max_size: Option<String>,
    pub orphans: bool,
    pub dry_run: bool,
}

#[derive(Debug)]
pub struct IdArgs {
    pub id: String,
}

#[derive(Debug)]
pub struct ListArgs {
    pub status: Vec<String>,
}

#[derive(Debug)]
pub struct IdsArgs {
    pub ids: Vec<String>,
    pub all: bool,
    pub status: Vec<String>,
}

#[derive(Debug)]
pub struct ConfigArgs {
    pub command: ConfigCmd,
}

/// ED2K server management.
#[derive(Debug)]
pub struct Ed2kArgs {
    pub command: Ed2kCmd,
}

/// ED2K server management commands.
#[derive(Debug)]
pub enum Ed2kCmd {
    AddServer(AddServerArgs),
    UpdateServerlist,
}

/// Arguments for `ed2k add-server`.
#[derive(Debug)]
pub struct AddServerArgs {
    pub link: String,
}

#[derive(Debug)]
pub enum ConfigCmd {
    Path,
    Show,
    Get { key: String },
    Set { key: String, value: String },
    Init { force: bool },
    Edit,
}

/// Builds the zora command tree.
pub fn command() -> Command {
    Command::new("shaul")
        .bin_name("shaul")
        .about(
            "A unified, resumable download engine for HTTP, HLS/DASH, FTP, BitTorrent and model hubs",
        )
        .version(env!("CARGO_PKG_VERSION"))
        .disable_help_command()
        .persistent_flag(
            Flag::new("config", ValueParser::path())
                .value_name("PATH")
                .help("Path to config.toml (overrides SHAUL_CONFIG and the ~/.shaul default)"),
        )
        .persistent_flag(Flag::new("json", ValueParser::bool()).help("Emit NDJSON events / JSON output"))
        .persistent_flag(
            Flag::new("quiet", ValueParser::bool())
                .short('q')
                .help("Suppress progress output"),
        )
        .persistent_flag(
            Flag::new("verbose", ValueParser::count())
                .short('v')
                .help("Increase log verbosity"),
        )
        .persistent_flag(
            Flag::new("proxy", ValueParser::string())
                .value_name("URL")
                .help("HTTP/HTTPS/SOCKS proxy URL (empty disables environment proxies)"),
        )
        .persistent_flag(
            Flag::new("no-proxy", ValueParser::string())
                .value_name("HOSTS")
                .help("Comma-separated hosts that bypass the proxy"),
        )
        .persistent_flag(
            Flag::new("global-connections", ValueParser::usize())
                .value_name("N")
                .help("Maximum active HTTP file transfers across all tasks"),
        )
        .persistent_flag(
            Flag::new("per-host-active", ValueParser::usize())
                .value_name("N")
                .help("Maximum active HTTP file transfers per host"),
        )
        .persistent_flag(
            Flag::new("per-host-limit", ValueParser::string())
                .value_name("RATE")
                .help("Per-host bandwidth limit (for example 10MiB, 500K)"),
        )
        .persistent_flag(
            Flag::new("retries", ValueParser::u32())
                .value_name("N")
                .help("Retry attempts for failed transfers"),
        )
        .persistent_flag(
            Flag::new("timeout", ValueParser::u64())
                .value_name("SECS")
                .help("Total request timeout in seconds"),
        )
        .persistent_flag(
            Flag::new("connect-timeout", ValueParser::u64())
                .value_name("SECS")
                .help("Connection timeout in seconds"),
        )
        .persistent_flag(
            Flag::new("user-agent", ValueParser::string())
                .value_name("VALUE")
                .help("User-Agent header sent with every request"),
        )
        .persistent_flag(
            Flag::new("cacert", ValueParser::path())
                .value_name("PATH")
                .help("Additional root CA certificates in PEM format"),
        )
        .persistent_flag(
            Flag::new("no-xet", ValueParser::bool())
                .help("Disable Hugging Face Xet transfers (use plain HTTP)"),
        )
        .subcommand(download_command("download", "Download links immediately"))
        .subcommand(download_command("add", "Add links to the persistent queue"))
        .subcommand(run_command())
        .subcommand(list_command())
        .subcommand(status_command())
        .subcommand(ids_command("pause", "Pause one or more tasks"))
        .subcommand(ids_command("resume", "Requeue paused or failed tasks"))
        .subcommand(ids_command("cancel", "Cancel one or more tasks"))
        .subcommand(info_command())
        .subcommand(config_command())
        .subcommand(store_command())
        .subcommand(ed2k_command())
        .subcommand(
            Command::new("doctor")
                .about("Check config, directories, proxy and provider credentials")
                .action_async(crate::run_action),
        )
        .subcommand(
            Command::new("stats")
                .about("Show task and content-cache statistics")
                .action_async(crate::run_action),
        )
        .subcommand(clean_command())
}

fn download_command(name: &str, about: &str) -> Command {
    let mut command = Command::new(name)
        .about(about)
        .positional(
            Positional::new("links")
                .num_args(0..)
                .help("One or more links to download"),
        )
        .action_async(crate::run_action);
    for flag in download_flags() {
        command = command.flag(flag);
    }
    command
}

fn download_flags() -> Vec<Flag> {
    let mut flags = vec![
        Flag::new("input-file", ValueParser::path())
            .value_name("PATH")
            .help("Read links from a file (one per line, `#` comments ignored)"),
        Flag::new("dir", ValueParser::path())
            .short('d')
            .value_name("DIR")
            .help("Download directory (defaults to the configured download.dir)"),
        Flag::new("output", ValueParser::path())
            .short('o')
            .value_name("PATH")
            .help("Output file or directory (HTTP/FTP/HLS/DASH links)"),
        Flag::new("connections", ValueParser::usize())
            .short('n')
            .value_name("N")
            .help("Connections per file"),
        Flag::new("limit", ValueParser::string())
            .value_name("RATE")
            .help("Additional bandwidth cap for this task (for example 10MiB, 500K)"),
        Flag::new("file-jobs", ValueParser::usize())
            .value_name("N")
            .help("Files downloaded concurrently within a multi-file task"),
        Flag::new("mirror", ValueParser::string())
            .multiple()
            .value_name("URL")
            .help("Alternate HTTP(S) URL for the same file (repeatable)"),
        Flag::new("priority", ValueParser::i32())
            .value_name("N")
            .help("Queue priority; larger values run first"),
        Flag::new("resume", ValueParser::bool()).help("Enable resume (default)"),
        Flag::new("no-resume", ValueParser::bool()).help("Disable resume for this task"),
        Flag::new("live-duration", ValueParser::string())
            .value_name("DURATION")
            .help("Stop a live HLS/DASH capture after this duration (for example 30m, 1h)"),
        Flag::new("live-segments", ValueParser::usize())
            .value_name("N")
            .help("Stop a live HLS/DASH capture after this many segments"),
        Flag::new("live-from-start", ValueParser::bool())
            .help("Start a live DASH capture at the beginning of the available DVR window"),
        Flag::new("period", ValueParser::string())
            .value_name("ID|INDEX")
            .help("Download only one DASH Period (id or 1-based index)"),
        Flag::new("remux-periods", ValueParser::bool())
            .help("Remux static DASH Periods with different init/MIME/codecs via ffmpeg"),
        Flag::new("transcode-periods", ValueParser::bool())
            .help("Re-encode static DASH Periods to a common codec pair via ffmpeg"),
        Flag::new("subtitles", ValueParser::bool())
            .help("Download DASH text tracks as separate sidecar files"),
        Flag::new("thumbnails", ValueParser::bool())
            .help("Download DASH image tracks as separate sidecar files"),
        Flag::new("verify", ValueParser::bool())
            .help("Require checksum verification (fails if no checksum is known)"),
        Flag::new("no-verify", ValueParser::bool()).help("Disable checksum verification"),
        Flag::new("checksum", ValueParser::string())
            .value_name("ALG:HEX")
            .help("Expected checksum (`sha256:<hex>`, `sha512:<hex>`, `sha1:<hex>`, `md5:<hex>`)"),
        Flag::new("checksum-file", ValueParser::path())
            .value_name("PATH")
            .help("Read an expected checksum from a file (first non-comment line)"),
        Flag::new("extract", ValueParser::bool())
            .help("Extract archives after a successful download"),
        Flag::new("no-extract", ValueParser::bool())
            .help("Disable archive extraction for this task"),
        Flag::new("extract-dir", ValueParser::path())
            .value_name("DIR")
            .help("Extraction root (defaults to the task destination)"),
        Flag::new("delete-archive", ValueParser::bool())
            .help("Delete the archive after successful extraction"),
        Flag::new("no-delete-archive", ValueParser::bool())
            .help("Keep the archive after extraction"),
        Flag::new("cache", ValueParser::bool()).help("Populate the provider cache for Hub tasks"),
        Flag::new("no-cache", ValueParser::bool()).help("Disable the provider cache for Hub tasks"),
        Flag::new("content-cache", ValueParser::bool())
            .help("Reuse verified files through the content-addressed cache"),
        Flag::new("no-content-cache", ValueParser::bool())
            .help("Disable the content-addressed cache"),
        Flag::new("overwrite", ValueParser::bool()).help("Overwrite existing destination files"),
        Flag::new("rename", ValueParser::bool())
            .help("Rename the destination on conflict (file-1.ext, file-2.ext, ...)"),
        Flag::new("force", ValueParser::bool())
            .help("Bypass active-task de-duplication (and overwrite files)"),
        Flag::new("revision", ValueParser::string())
            .value_name("REV")
            .help("Revision for hub links"),
        Flag::new("include", ValueParser::string())
            .multiple()
            .value_name("GLOB")
            .help("Include glob for Hub, BitTorrent, HLS or DASH selection (repeatable)"),
        Flag::new("exclude", ValueParser::string())
            .multiple()
            .value_name("GLOB")
            .help("Exclude glob for Hub, BitTorrent, HLS or DASH selection (repeatable)"),
        Flag::new("mux-audio", ValueParser::bool())
            .help("Mux a separate HLS/DASH audio rendition into the output with ffmpeg"),
        Flag::new("audio-include", ValueParser::string())
            .multiple()
            .value_name("GLOB")
            .help("Include glob for HLS/DASH audio renditions (repeatable)"),
        Flag::new("audio-exclude", ValueParser::string())
            .multiple()
            .value_name("GLOB")
            .help("Exclude glob for HLS/DASH audio renditions (repeatable)"),
        Flag::new("method", ValueParser::string())
            .value_name("METHOD")
            .help("HTTP method for direct HTTP(S) downloads (default GET)"),
        Flag::new("data", ValueParser::string())
            .value_name("DATA")
            .help("Request body for direct HTTP(S) downloads; implies POST unless --method is set"),
        Flag::new("data-file", ValueParser::path())
            .value_name("PATH")
            .help("Read the direct-download request body from a UTF-8 file"),
    ];
    flags.extend(request_flags());
    flags
}

fn request_flags() -> Vec<Flag> {
    vec![
        Flag::new("header", ValueParser::string())
            .short('H')
            .multiple()
            .value_name("NAME: VALUE")
            .help("Extra HTTP header, repeatable (\"Name: value\")"),
        Flag::new("header-file", ValueParser::path())
            .value_name("PATH")
            .help("Read headers from a file (one \"Name: value\" per line)"),
        Flag::new("bearer-token", ValueParser::string())
            .value_name("TOKEN")
            .help("Bearer token for the request"),
        Flag::new("basic", ValueParser::string())
            .value_name("USER:PASSWORD")
            .help("Basic auth credentials (\"user:password\")"),
        Flag::new("allow-cross-origin-auth", ValueParser::bool())
            .help("Allow Authorization/Cookie headers to follow cross-origin redirects"),
    ]
}

fn run_command() -> Command {
    Command::new("run")
        .about("Run the queue worker")
        .flag(
            Flag::new("jobs", ValueParser::usize())
                .short('j')
                .default_value("1")
                .value_name("N")
                .help("Number of tasks processed concurrently"),
        )
        .flag(
            Flag::new("limit", ValueParser::string())
                .value_name("RATE")
                .help("Global bandwidth limit for the worker (for example 10MiB, 500K)"),
        )
        .flag(
            Flag::new("file-jobs", ValueParser::usize())
                .value_name("N")
                .help("Files downloaded concurrently within each task"),
        )
        .flag(
            Flag::new("once", ValueParser::bool())
                .help("Exit when the queue is empty instead of waiting for new tasks"),
        )
        .flag(
            Flag::new("reload-on-change", ValueParser::bool())
                .help("Reload config.toml when it changes between scheduling batches"),
        )
        .action_async(crate::run_action)
}

fn list_command() -> Command {
    Command::new("list")
        .about("List known tasks")
        .flag(
            Flag::new("status", ValueParser::string())
                .multiple()
                .value_name("STATE")
                .help("Only include tasks in this state (repeatable)"),
        )
        .action_async(crate::run_action)
}

fn status_command() -> Command {
    Command::new("status")
        .about("Show a task")
        .positional(
            Positional::new("id")
                .required()
                .help("Task id (full UUID or unique prefix)"),
        )
        .action_async(crate::run_action)
}

fn ids_command(name: &str, about: &str) -> Command {
    Command::new(name)
        .about(about)
        .positional(
            Positional::new("ids")
                .num_args(0..)
                .help("Task ids (full UUID or unique prefix)"),
        )
        .flag(Flag::new("all", ValueParser::bool()).help("Apply to every task in a matching state"))
        .flag(
            Flag::new("status", ValueParser::string())
                .multiple()
                .value_name("STATE")
                .help("With --all, only include tasks in this state (repeatable)"),
        )
        .action_async(crate::run_action)
}

fn info_command() -> Command {
    let mut command = Command::new("info")
        .about("Resolve a link without downloading")
        .positional(Positional::new("link").required().help("Link to resolve"))
        .flag(
            Flag::new("checksum", ValueParser::string())
                .value_name("ALG:HEX")
                .help("Expected checksum"),
        )
        .flag(
            Flag::new("revision", ValueParser::string())
                .value_name("REV")
                .help("Revision for hub links"),
        )
        .flag(
            Flag::new("include", ValueParser::string())
                .multiple()
                .value_name("GLOB")
                .help("Include glob for Hub, HLS or DASH selection (repeatable)"),
        )
        .flag(
            Flag::new("exclude", ValueParser::string())
                .multiple()
                .value_name("GLOB")
                .help("Exclude glob for Hub, HLS or DASH selection (repeatable)"),
        )
        .flag(
            Flag::new("period", ValueParser::string())
                .value_name("ID|INDEX")
                .help("DASH Period id or 1-based index"),
        )
        .flag(
            Flag::new("remux-periods", ValueParser::bool())
                .help("Allow incompatible static DASH Periods to be remuxed"),
        )
        .flag(
            Flag::new("audio-include", ValueParser::string())
                .multiple()
                .value_name("GLOB")
                .help("Include glob for HLS/DASH audio renditions (repeatable)"),
        )
        .flag(
            Flag::new("audio-exclude", ValueParser::string())
                .multiple()
                .value_name("GLOB")
                .help("Exclude glob for HLS/DASH audio renditions (repeatable)"),
        );
    for flag in request_flags() {
        command = command.flag(flag);
    }
    command.action_async(crate::run_action)
}

fn config_command() -> Command {
    Command::new("config")
        .about("Manage configuration")
        .subcommand(
            Command::new("path")
                .about("Print the resolved config file path")
                .action_async(crate::run_action),
        )
        .subcommand(
            Command::new("show")
                .about("Print the effective configuration as TOML")
                .action_async(crate::run_action),
        )
        .subcommand(
            Command::new("get")
                .about("Print a single effective config value")
                .positional(Positional::new("key").required())
                .action_async(crate::run_action),
        )
        .subcommand(
            Command::new("set")
                .about("Set a value in the config file")
                .positional(Positional::new("key").required())
                .positional(Positional::new("value").required())
                .action_async(crate::run_action),
        )
        .subcommand(
            Command::new("init")
                .about("Write a default config file")
                .flag(Flag::new("force", ValueParser::bool()))
                .action_async(crate::run_action),
        )
        .subcommand(
            Command::new("edit")
                .about("Open the config file in $VISUAL / $EDITOR")
                .action_async(crate::run_action),
        )
}

fn store_command() -> Command {
    Command::new("store")
        .about("Manage the task store")
        .subcommand(
            Command::new("migrate")
                .about("Copy tasks and resume manifests to the other store")
                .flag(
                    Flag::new("to", ValueParser::from_str::<TaskStoreKind>())
                        .required()
                        .value_name("sidecar|sqlite")
                        .help("Destination store"),
                )
                .flag(
                    Flag::new("remove-source", ValueParser::bool())
                        .help("Delete tasks from the source store after a successful copy"),
                )
                .action_async(crate::run_action),
        )
}

fn ed2k_command() -> Command {
    Command::new("ed2k")
        .about("Manage ED2K servers")
        .subcommand(
            Command::new("add-server")
                .about("Add an `ed2k://|server|IP|PORT|/` link to the server list")
                .positional(Positional::new("link").required())
                .action_async(crate::run_action),
        )
        .subcommand(
            Command::new("update-serverlist")
                .about("Download and validate `ed2k.server_list_url` into `ed2k.server_list`")
                .action_async(crate::run_action),
        )
}

fn clean_command() -> Command {
    Command::new("clean")
        .about("Remove finished tasks and/or content-cache entries")
        .flag(Flag::new("completed", ValueParser::bool()).help("Remove completed tasks"))
        .flag(Flag::new("cancelled", ValueParser::bool()).help("Remove cancelled tasks"))
        .flag(Flag::new("failed", ValueParser::bool()).help("Remove failed tasks"))
        .flag(
            Flag::new("finished", ValueParser::bool())
                .help("Remove all finished tasks (completed, cancelled and failed)"),
        )
        .flag(Flag::new("cache", ValueParser::bool()).help("Remove every content-cache entry"))
        .flag(
            Flag::new("cache-older-than", ValueParser::string())
                .value_name("DURATION")
                .help("With --cache, remove entries older than this duration (for example 30d, 12h)"),
        )
        .flag(
            Flag::new("cache-max-size", ValueParser::string())
                .value_name("SIZE")
                .help("With --cache, keep the cache under this total size, removing the oldest entries first"),
        )
        .flag(
            Flag::new("orphans", ValueParser::bool())
                .help("Remove `.shaul.part` files left by completed or cancelled tasks"),
        )
        .flag(
            Flag::new("dry-run", ValueParser::bool())
                .help("Show what would be removed without deleting anything"),
        )
        .action_async(crate::run_action)
}

fn usage_error(message: impl Into<String>) -> zora::Error {
    zora::Error::Runtime(zora::RuntimeError::from(message.into()))
}

fn string_flag(matches: &zora::Matches, name: &str) -> Option<String> {
    matches.get_one::<String>(name).cloned()
}

fn path_flag(matches: &zora::Matches, name: &str) -> Option<PathBuf> {
    matches.get_one::<PathBuf>(name).cloned()
}

fn many_strings(matches: &zora::Matches, name: &str) -> Vec<String> {
    matches.get_many::<String>(name).cloned().collect()
}

fn positional(matches: &zora::Matches, name: &str) -> Option<String> {
    matches
        .get_positional(name)
        .map(|value| value.to_string_lossy().into_owned())
}

fn positionals(matches: &zora::Matches, name: &str) -> Vec<String> {
    matches
        .get_positional_many(name)
        .iter()
        .map(|value| value.to_string_lossy().into_owned())
        .collect()
}

fn request_args(matches: &zora::Matches) -> RequestArgs {
    RequestArgs {
        header: many_strings(matches, "header"),
        header_file: path_flag(matches, "header-file"),
        bearer_token: string_flag(matches, "bearer-token"),
        basic: string_flag(matches, "basic"),
        allow_cross_origin_auth: matches.get_flag("allow-cross-origin-auth"),
    }
}

/// Converts parsed zora matches into the CLI model.
pub fn cli_from(path: &[String], matches: &zora::Matches) -> zora::Result<Cli> {
    let command = match path.last().map(String::as_str).unwrap_or("") {
        "download" => Commands::Download(download_args(matches)?),
        "add" => Commands::Add(download_args(matches)?),
        "run" => Commands::Run(run_args(matches)),
        "list" => Commands::List(ListArgs {
            status: many_strings(matches, "status"),
        }),
        "status" => Commands::Status(IdArgs {
            id: positional(matches, "id").ok_or_else(|| usage_error("a task id is required"))?,
        }),
        "pause" => Commands::Pause(ids_args(matches)?),
        "resume" => Commands::Resume(ids_args(matches)?),
        "cancel" => Commands::Cancel(ids_args(matches)?),
        "info" => Commands::Info(info_args(matches)),
        "path" | "show" | "get" | "set" | "init" | "edit" => Commands::Config(ConfigArgs {
            command: config_cmd(path.last().expect("config subcommand"), matches)?,
        }),
        "migrate" => Commands::Store(StoreArgs {
            command: StoreCmd::Migrate(MigrateArgs {
                to: matches
                    .get_one::<TaskStoreKind>("to")
                    .cloned()
                    .ok_or_else(|| usage_error("--to is required"))?,
                remove_source: matches.get_flag("remove-source"),
            }),
        }),
        "add-server" => Commands::Ed2k(Ed2kArgs {
            command: Ed2kCmd::AddServer(AddServerArgs {
                link: positional(matches, "link")
                    .ok_or_else(|| usage_error("an ED2K server link is required"))?,
            }),
        }),
        "update-serverlist" => Commands::Ed2k(Ed2kArgs {
            command: Ed2kCmd::UpdateServerlist,
        }),
        "doctor" => Commands::Doctor,
        "stats" => Commands::Stats,
        "clean" => Commands::Clean(clean_args(matches)?),
        other => return Err(usage_error(format!("unknown command {other}"))),
    };
    Ok(Cli {
        config: path_flag(matches, "config"),
        json: matches.get_flag("json"),
        quiet: matches.get_flag("quiet"),
        verbose: matches.get_count("verbose").min(u8::MAX as usize) as u8,
        proxy: string_flag(matches, "proxy"),
        no_proxy: string_flag(matches, "no-proxy"),
        global_connections: matches.get_one::<usize>("global-connections").copied(),
        per_host_active: matches.get_one::<usize>("per-host-active").copied(),
        per_host_limit: string_flag(matches, "per-host-limit"),
        retries: matches.get_one::<u32>("retries").copied(),
        timeout: matches.get_one::<u64>("timeout").copied(),
        connect_timeout: matches.get_one::<u64>("connect-timeout").copied(),
        user_agent: string_flag(matches, "user-agent"),
        cacert: path_flag(matches, "cacert"),
        no_xet: matches.get_flag("no-xet"),
        command,
    })
}

fn download_args(matches: &zora::Matches) -> zora::Result<DownloadArgs> {
    let args = DownloadArgs {
        links: positionals(matches, "links"),
        input_file: path_flag(matches, "input-file"),
        dir: path_flag(matches, "dir"),
        output: path_flag(matches, "output"),
        connections: matches.get_one::<usize>("connections").copied(),
        limit: string_flag(matches, "limit"),
        file_jobs: matches.get_one::<usize>("file-jobs").copied(),
        mirror: many_strings(matches, "mirror"),
        priority: matches.get_one::<i32>("priority").copied(),
        resume: matches.get_flag("resume"),
        no_resume: matches.get_flag("no-resume"),
        live_duration: string_flag(matches, "live-duration"),
        live_segments: matches.get_one::<usize>("live-segments").copied(),
        live_from_start: matches.get_flag("live-from-start"),
        period: string_flag(matches, "period"),
        remux_periods: matches.get_flag("remux-periods"),
        transcode_periods: matches.get_flag("transcode-periods"),
        subtitles: matches.get_flag("subtitles"),
        thumbnails: matches.get_flag("thumbnails"),
        verify: matches.get_flag("verify"),
        no_verify: matches.get_flag("no-verify"),
        checksum: string_flag(matches, "checksum"),
        checksum_file: path_flag(matches, "checksum-file"),
        extract: matches.get_flag("extract"),
        no_extract: matches.get_flag("no-extract"),
        extract_dir: path_flag(matches, "extract-dir"),
        delete_archive: matches.get_flag("delete-archive"),
        no_delete_archive: matches.get_flag("no-delete-archive"),
        cache: matches.get_flag("cache"),
        no_cache: matches.get_flag("no-cache"),
        content_cache: matches.get_flag("content-cache"),
        no_content_cache: matches.get_flag("no-content-cache"),
        overwrite: matches.get_flag("overwrite"),
        rename: matches.get_flag("rename"),
        force: matches.get_flag("force"),
        revision: string_flag(matches, "revision"),
        include: many_strings(matches, "include"),
        exclude: many_strings(matches, "exclude"),
        mux_audio: matches.get_flag("mux-audio"),
        audio_include: many_strings(matches, "audio-include"),
        audio_exclude: many_strings(matches, "audio-exclude"),
        method: string_flag(matches, "method"),
        data: string_flag(matches, "data"),
        data_file: path_flag(matches, "data-file"),
        request: request_args(matches),
    };
    if args.links.is_empty() && args.input_file.is_none() {
        return Err(usage_error("provide one or more links or --input-file"));
    }
    if args.resume && args.no_resume {
        return Err(usage_error("--resume conflicts with --no-resume"));
    }
    if args.verify && args.no_verify {
        return Err(usage_error("--verify conflicts with --no-verify"));
    }
    if args.checksum.is_some() && args.checksum_file.is_some() {
        return Err(usage_error("--checksum conflicts with --checksum-file"));
    }
    if args.extract && args.no_extract {
        return Err(usage_error("--extract conflicts with --no-extract"));
    }
    if args.delete_archive && args.no_delete_archive {
        return Err(usage_error(
            "--delete-archive conflicts with --no-delete-archive",
        ));
    }
    if args.cache && args.no_cache {
        return Err(usage_error("--cache conflicts with --no-cache"));
    }
    if args.content_cache && args.no_content_cache {
        return Err(usage_error(
            "--content-cache conflicts with --no-content-cache",
        ));
    }
    if args.overwrite && args.rename {
        return Err(usage_error("--overwrite conflicts with --rename"));
    }
    if args.data.is_some() && args.data_file.is_some() {
        return Err(usage_error("--data conflicts with --data-file"));
    }
    Ok(args)
}

fn info_args(matches: &zora::Matches) -> InfoArgs {
    InfoArgs {
        link: positional(matches, "link").unwrap_or_default(),
        checksum: string_flag(matches, "checksum"),
        revision: string_flag(matches, "revision"),
        include: many_strings(matches, "include"),
        exclude: many_strings(matches, "exclude"),
        period: string_flag(matches, "period"),
        remux_periods: matches.get_flag("remux-periods"),
        audio_include: many_strings(matches, "audio-include"),
        audio_exclude: many_strings(matches, "audio-exclude"),
        request: request_args(matches),
    }
}

fn run_args(matches: &zora::Matches) -> RunArgs {
    RunArgs {
        jobs: matches.get_one::<usize>("jobs").copied().unwrap_or(1),
        limit: string_flag(matches, "limit"),
        file_jobs: matches.get_one::<usize>("file-jobs").copied(),
        once: matches.get_flag("once"),
        reload_on_change: matches.get_flag("reload-on-change"),
    }
}

fn ids_args(matches: &zora::Matches) -> zora::Result<IdsArgs> {
    let args = IdsArgs {
        ids: positionals(matches, "ids"),
        all: matches.get_flag("all"),
        status: many_strings(matches, "status"),
    };
    if args.ids.is_empty() && !args.all {
        return Err(usage_error("provide one or more task ids or --all"));
    }
    if args.all && !args.ids.is_empty() {
        return Err(usage_error("--all conflicts with task ids"));
    }
    if !args.status.is_empty() && !args.all {
        return Err(usage_error("--status requires --all"));
    }
    Ok(args)
}

fn clean_args(matches: &zora::Matches) -> zora::Result<CleanArgs> {
    let args = CleanArgs {
        completed: matches.get_flag("completed"),
        cancelled: matches.get_flag("cancelled"),
        failed: matches.get_flag("failed"),
        finished: matches.get_flag("finished"),
        cache: matches.get_flag("cache"),
        cache_older_than: string_flag(matches, "cache-older-than"),
        cache_max_size: string_flag(matches, "cache-max-size"),
        orphans: matches.get_flag("orphans"),
        dry_run: matches.get_flag("dry-run"),
    };
    if args.cache_older_than.is_some() && !args.cache {
        return Err(usage_error("--cache-older-than requires --cache"));
    }
    if args.cache_max_size.is_some() && !args.cache {
        return Err(usage_error("--cache-max-size requires --cache"));
    }
    Ok(args)
}

fn config_cmd(name: &str, matches: &zora::Matches) -> zora::Result<ConfigCmd> {
    match name {
        "path" => Ok(ConfigCmd::Path),
        "show" => Ok(ConfigCmd::Show),
        "get" => Ok(ConfigCmd::Get {
            key: positional(matches, "key").ok_or_else(|| usage_error("a key is required"))?,
        }),
        "set" => Ok(ConfigCmd::Set {
            key: positional(matches, "key").ok_or_else(|| usage_error("a key is required"))?,
            value: positional(matches, "value")
                .ok_or_else(|| usage_error("a value is required"))?,
        }),
        "init" => Ok(ConfigCmd::Init {
            force: matches.get_flag("force"),
        }),
        "edit" => Ok(ConfigCmd::Edit),
        other => Err(usage_error(format!("unknown config command {other}"))),
    }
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

#[cfg(test)]
mod tests {
    use super::*;

    fn invocation(args: &[&str]) -> zora::Invocation {
        let parsed = command()
            .try_parse_from(args.iter().copied())
            .expect("parse");
        match parsed {
            zora::Parsed::Run(invocation) => invocation,
            other => panic!("expected a command invocation, got {other:?}"),
        }
    }

    fn parse(args: &[&str]) -> Cli {
        let invocation = invocation(args);
        cli_from(invocation.path(), invocation.matches()).expect("convert matches")
    }

    #[test]
    fn parses_global_flags_after_the_subcommand() {
        let cli = parse(&["shaul", "list", "--json", "--config", "cfg.toml"]);
        assert!(cli.json);
        assert_eq!(cli.config, Some(PathBuf::from("cfg.toml")));
        assert!(matches!(cli.command, Commands::List(_)));
    }

    #[test]
    fn downloads_accept_links_and_flags() {
        let cli = parse(&[
            "shaul",
            "download",
            "https://example.test/a.bin",
            "--connections",
            "4",
            "-H",
            "X-One: 1",
            "--include",
            "*.mkv",
        ]);
        let Commands::Download(args) = cli.command else {
            panic!("expected a download command");
        };
        assert_eq!(args.links, vec!["https://example.test/a.bin"]);
        assert_eq!(args.connections, Some(4));
        assert_eq!(args.request.header, vec!["X-One: 1"]);
        assert_eq!(args.include, vec!["*.mkv"]);
    }

    #[test]
    fn rejects_conflicting_resume_flags() {
        let invocation = invocation(&["shaul", "download", "x", "--resume", "--no-resume"]);
        assert!(cli_from(invocation.path(), invocation.matches()).is_err());
    }

    #[test]
    fn requires_links_or_input_file() {
        let invocation = invocation(&["shaul", "download"]);
        assert!(cli_from(invocation.path(), invocation.matches()).is_err());
    }

    #[test]
    fn parses_repeatable_verbose_count() {
        let cli = parse(&["shaul", "-vv", "stats"]);
        assert_eq!(cli.verbose, 2);
    }

    #[test]
    fn parses_clean_cache_dependencies() {
        let invocation = invocation(&["shaul", "clean", "--cache-older-than", "1d"]);
        assert!(cli_from(invocation.path(), invocation.matches()).is_err());
    }
}
