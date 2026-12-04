//! CLI-owned configuration files, environment layering and dotted keys.
//!
//! The library facade exposes a programmatic [`Config`] and nothing else; the
//! CLI resolves paths, reads and writes TOML, applies environment variables and
//! implements the `config get/set` surface.

use std::collections::BTreeMap;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use shaul::{
    BtConfig, Config, DownloadConfig, Ed2kConfig, Error, Header, HubConfig, NetworkConfig, Result,
    TaskStoreKind, parse_bytes, parse_verify_mode, shaul_home, verify_mode_str,
};

/// Resolve the configuration path from an explicit argument, `SHAUL_CONFIG`,
/// or `~/.shaul/config.toml`.
pub fn resolve_path(explicit: Option<&Path>) -> Result<PathBuf> {
    if let Some(path) = explicit {
        return Ok(path.to_path_buf());
    }
    if let Ok(path) = std::env::var("SHAUL_CONFIG")
        && !path.trim().is_empty()
    {
        return Ok(PathBuf::from(path));
    }
    default_config_path()
}

/// Default configuration file path (`~/.shaul/config.toml`).
pub fn default_config_path() -> Result<PathBuf> {
    Ok(shaul_home()?.join("config.toml"))
}

/// Load defaults, then environment variables, then the config file. CLI flags
/// are applied by the caller afterwards.
pub fn load(explicit: Option<&Path>) -> Result<(Config, PathBuf)> {
    let path = resolve_path(explicit)?;
    let mut config = Config::default();
    apply_env(&mut config)?;
    if path.exists() {
        apply_file(&mut config, &path)?;
    }
    Ok((config, path))
}

/// Modification time of the config file, if it exists.
pub fn modified(path: &Path) -> Option<std::time::SystemTime> {
    std::fs::metadata(path).ok()?.modified().ok()
}

/// Whether `path`'s modification time differs from `last`, updating `last`.
pub fn changed(path: &Path, last: &mut Option<std::time::SystemTime>) -> bool {
    let current = modified(path);
    if current == *last {
        return false;
    }
    *last = current;
    current.is_some()
}

/// Load only defaults + file. Used by `config set` so environment values are
/// not baked into the file.
pub fn load_file_only(path: &Path) -> Result<Config> {
    let mut config = Config::default();
    if path.exists() {
        apply_file(&mut config, path)?;
    }
    Ok(config)
}

fn apply_file(config: &mut Config, path: &Path) -> Result<()> {
    let text = std::fs::read_to_string(path)?;
    let partial: PartialConfig =
        toml::from_str(&text).map_err(|error| Error::Toml(error.to_string()))?;
    partial.apply(config)
}

/// Serialize a configuration as TOML, creating parent directories as needed.
///
/// The file is written through a sibling temporary file and renamed into
/// place. On Unix it is created with mode 0600 because it can contain literal
/// header values and proxy credentials.
pub fn save(config: &Config, path: &Path) -> Result<()> {
    let text = toml::to_string_pretty(&config_view(config))
        .map_err(|error| Error::Toml(error.to_string()))?;
    save_text(path, &text)
}

/// Atomically write TOML text to `path`, creating parent directories as
/// needed. On Unix the file is created with mode 0600.
pub fn save_text(path: &Path, text: &str) -> Result<()> {
    if let Some(parent) = path.parent()
        && !parent.as_os_str().is_empty()
    {
        std::fs::create_dir_all(parent)?;
    }
    let file_name = path
        .file_name()
        .ok_or_else(|| Error::Config(format!("invalid config path: {}", path.display())))?;
    let mut temp_name = std::ffi::OsString::from(".");
    temp_name.push(file_name);
    temp_name.push(format!(".tmp-{}", uuid::Uuid::new_v4()));
    let temp = path.with_file_name(temp_name);

    let write = || -> Result<()> {
        let mut options = std::fs::OpenOptions::new();
        options.create_new(true).write(true);
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt;
            options.mode(0o600);
        }
        let mut file = options.open(&temp)?;
        use std::io::Write;
        file.write_all(text.as_bytes())?;
        file.sync_all()?;
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            std::fs::set_permissions(&temp, std::fs::Permissions::from_mode(0o600))?;
        }
        Ok(())
    };
    if let Err(error) = write() {
        let _ = std::fs::remove_file(&temp);
        return Err(error);
    }
    if let Err(error) = std::fs::rename(&temp, path) {
        let _ = std::fs::remove_file(&temp);
        return Err(error.into());
    }
    Ok(())
}

/// Apply `SHAUL_*` and provider environment variables on top of the current
/// values.
pub fn apply_env(config: &mut Config) -> Result<()> {
    if let Some(value) = env("SHAUL_DIR") {
        config.download.dir = PathBuf::from(value);
    }
    if let Some(value) = env_parse::<usize>("SHAUL_CONNECTIONS")? {
        config.download.connections = value;
    }
    if let Some(value) = env_parse::<usize>("SHAUL_PER_HOST")? {
        config.download.per_host = value;
    }
    if let Some(value) = env_parse::<usize>("SHAUL_PER_HOST_ACTIVE")? {
        config.download.per_host_active = value.max(1);
    }
    if let Some(value) = env_parse::<usize>("SHAUL_GLOBAL")? {
        config.download.global = value;
    }
    if let Some(value) = env("SHAUL_RATE_LIMIT") {
        config.download.rate_limit = Some(parse_bytes(&value)?).filter(|value| *value > 0);
    }
    if let Some(value) = env("SHAUL_PER_HOST_RATE_LIMIT") {
        config.download.per_host_rate_limit = Some(parse_bytes(&value)?).filter(|value| *value > 0);
    }
    if let Some(value) = env_parse::<usize>("SHAUL_FILE_JOBS")? {
        config.download.file_jobs = value.max(1);
    }
    if let Some(value) = env_bool("SHAUL_CONTENT_CACHE")? {
        config.download.content_cache = value;
    }
    if let Some(value) = env("SHAUL_CONTENT_CACHE_DIR") {
        config.download.content_cache_dir = Some(PathBuf::from(value));
    }
    if let Some(value) = env_bool("SHAUL_DISK_SPACE_CHECK")? {
        config.download.disk_space_check = value;
    }
    if let Some(value) = env("SHAUL_SEGMENT_SIZE") {
        config.download.segment_size = parse_bytes(&value)?;
    }
    if let Some(value) = env_bool("SHAUL_RESUME")? {
        config.download.resume = value;
    }
    if let Some(value) = env("SHAUL_VERIFY") {
        config.download.verify = parse_verify_mode(&value)?;
    }
    if let Some(value) = env_bool("SHAUL_EXTRACT")? {
        config.download.extract = value;
    }
    if let Some(value) = env("SHAUL_EXTRACT_DIR") {
        config.download.extract_dir = Some(PathBuf::from(value));
    }
    if let Some(value) = env_bool("SHAUL_DELETE_ARCHIVE")? {
        config.download.delete_archive = value;
    }
    if let Some(value) = env("SHAUL_STATE_DIR") {
        config.state_dir = Some(PathBuf::from(value));
    }
    if let Some(value) = env("SHAUL_STORE") {
        config.store = Some(value.parse::<TaskStoreKind>()?);
    }
    if let Some(value) = env_parse::<u64>("SHAUL_TIMEOUT_SECS")? {
        config.network.timeout_secs = value;
    }
    if let Some(value) = env_parse::<u64>("SHAUL_CONNECT_TIMEOUT_SECS")? {
        config.network.connect_timeout_secs = value;
    }
    if let Some(value) = env_parse::<u32>("SHAUL_RETRIES")? {
        config.network.retries = value;
    }
    if let Some(value) = env("SHAUL_USER_AGENT") {
        config.network.user_agent = value;
    }
    if let Some(value) = env_bool("SHAUL_ALLOW_CROSS_ORIGIN_AUTH")? {
        config.network.allow_cross_origin_auth = value;
    }
    if let Some(value) = env("SHAUL_PROXY").or_else(|| {
        env("HTTPS_PROXY")
            .or_else(|| env("https_proxy"))
            .or_else(|| env("HTTP_PROXY"))
            .or_else(|| env("http_proxy"))
            .or_else(|| env("ALL_PROXY"))
            .or_else(|| env("all_proxy"))
    }) {
        config.network.proxy = Some(value);
    }
    if let Some(value) =
        env("SHAUL_NO_PROXY").or_else(|| env("NO_PROXY").or_else(|| env("no_proxy")))
    {
        config.network.no_proxy = Some(value);
    }
    if let Some(value) = env("SHAUL_CA_CERTIFICATE") {
        config.network.ca_certificate = non_empty_path(PathBuf::from(value));
    }

    if let Some(value) = env("HF_HOME") {
        config.hub.hf_cache = Some(PathBuf::from(value).join("hub"));
    }
    if let Some(value) = env("HF_HUB_CACHE") {
        config.hub.hf_cache = Some(PathBuf::from(value));
    }
    if let Some(value) = env("SHAUL_HF_CACHE") {
        config.hub.hf_cache = Some(PathBuf::from(value));
    }
    if let Some(value) = env("HF_ENDPOINT") {
        config.hub.hf_endpoint = Some(value);
    }
    if let Some(value) = env("SHAUL_HF_ENDPOINT") {
        config.hub.hf_endpoint = Some(value);
    }
    if let Some(value) = env("MODELSCOPE_CACHE") {
        config.hub.modelscope_cache = Some(PathBuf::from(value));
    }
    if let Some(value) = env("SHAUL_MODELSCOPE_CACHE") {
        config.hub.modelscope_cache = Some(PathBuf::from(value));
    }
    if let Some(value) = env("MODELSCOPE_ENDPOINT").or_else(|| env("MODELSCOPE_DOMAIN")) {
        config.hub.modelscope_endpoint = Some(value);
    }
    if let Some(value) = env("SHAUL_MODELSCOPE_ENDPOINT") {
        config.hub.modelscope_endpoint = Some(value);
    }
    if let Some(value) = env_bool("SHAUL_HUB_USE_CACHE")? {
        config.hub.use_cache = value;
    }
    if env_flag("HF_HUB_DISABLE_XET").unwrap_or(false) {
        config.hub.xet = Some(false);
    }
    if let Some(value) = env_flag("SHAUL_HUB_XET") {
        config.hub.xet = Some(value);
    }

    if let Some(value) = env_bool("SHAUL_BT_DHT")? {
        config.bt.dht = value;
    }
    if let Some(value) = env_bool("SHAUL_BT_TRACKERS")? {
        config.bt.trackers = value;
    }
    if let Some(value) = env_bool("SHAUL_BT_LISTEN")? {
        config.bt.listen = value;
    }
    if let Some(value) = env_bool("SHAUL_BT_PERSISTENCE")? {
        config.bt.persistence = value;
    }
    if let Some(value) = env_bool("SHAUL_BT_UPLOAD")? {
        config.bt.upload = value;
    }
    if let Some(value) = env_parse::<usize>("SHAUL_BT_PEER_LIMIT")? {
        config.bt.peer_limit = Some(value);
    }
    if let Some(value) = env("SHAUL_BT_INITIAL_PEERS") {
        config.bt.initial_peers = split_list(&value);
    }
    if let Some(value) = env_parse::<u64>("SHAUL_BT_DOWNLOAD_LIMIT")? {
        config.bt.download_limit = (value > 0).then_some(value);
    }
    if let Some(value) = env_parse::<u64>("SHAUL_BT_UPLOAD_LIMIT")? {
        config.bt.upload_limit = (value > 0).then_some(value);
    }
    if let Some(value) = env("SHAUL_BT_PROXY") {
        config.bt.proxy = non_empty_string(value);
    }

    if let Some(value) = env("SHAUL_ED2K_SERVERS") {
        config.ed2k.servers = split_list(&value);
    }
    if let Some(value) = env("SHAUL_ED2K_SERVER_LIST") {
        config.ed2k.server_list = non_empty_path(PathBuf::from(value));
    }
    if let Some(value) = env("SHAUL_ED2K_SERVER_LIST_URL") {
        config.ed2k.server_list_url = non_empty_string(value);
    }
    if let Some(value) = env_parse::<usize>("SHAUL_ED2K_PEER_LIMIT")? {
        config.ed2k.peer_limit = Some(value);
    }
    if let Some(value) = env_parse::<u64>("SHAUL_ED2K_CONNECT_TIMEOUT_SECS")? {
        config.ed2k.connect_timeout_secs = value;
    }
    if let Some(value) = env_parse::<u64>("SHAUL_ED2K_IO_TIMEOUT_SECS")? {
        config.ed2k.io_timeout_secs = value;
    }
    if let Some(value) = env_bool("SHAUL_ED2K_VERIFY_AICH")? {
        config.ed2k.verify_aich = value;
    }
    if let Some(value) = env("SHAUL_ED2K_CLIENT_NAME") {
        config.ed2k.client_name = non_empty_string(value);
    }
    if let Some(value) = env_bool("SHAUL_ED2K_CALLBACK")? {
        config.ed2k.callback = value;
    }
    if let Some(value) = env_parse::<u16>("SHAUL_ED2K_LISTEN_PORT")? {
        config.ed2k.listen_port = value;
    }
    if let Some(value) = env_parse::<u64>("SHAUL_ED2K_CALLBACK_TIMEOUT_SECS")? {
        config.ed2k.callback_timeout_secs = value;
    }
    if let Some(value) = env_bool("SHAUL_ED2K_OBFUSCATION")? {
        config.ed2k.obfuscation = value;
    }
    if let Some(value) = env_bool("SHAUL_ED2K_UDP_SOURCE_QUERY")? {
        config.ed2k.udp_source_query = value;
    }
    if let Some(value) = env_bool("SHAUL_ED2K_SERVER_OBFUSCATION")? {
        config.ed2k.server_obfuscation = value;
    }
    if let Some(value) = env_bool("SHAUL_ED2K_KAD")? {
        config.ed2k.kad = value;
    }
    if let Some(value) = env("SHAUL_ED2K_KAD_NODES") {
        config.ed2k.kad_nodes = non_empty_path(PathBuf::from(value));
    }
    if let Some(value) = env("SHAUL_ED2K_KAD_BOOTSTRAP") {
        config.ed2k.kad_bootstrap = split_list(&value);
    }
    if let Some(value) = env_parse::<u64>("SHAUL_ED2K_KAD_TIMEOUT_SECS")? {
        config.ed2k.kad_timeout_secs = value;
    }
    Ok(())
}

/// Read a config value by its dotted key, as used by `config get`.
pub fn get_value(config: &Config, key: &str) -> Result<String> {
    let value = match key {
        "download.dir" => config.download.dir.display().to_string(),
        "download.connections" => config.download.connections.to_string(),
        "download.per_host" => config.download.per_host.to_string(),
        "download.per_host_active" => config.download.per_host_active.to_string(),
        "download.global" => config.download.global.to_string(),
        "download.rate_limit" => config
            .download
            .rate_limit
            .map(|value| value.to_string())
            .unwrap_or_default(),
        "download.per_host_rate_limit" => config
            .download
            .per_host_rate_limit
            .map(|value| value.to_string())
            .unwrap_or_default(),
        "download.file_jobs" => config.download.file_jobs.to_string(),
        "download.content_cache" => config.download.content_cache.to_string(),
        "download.content_cache_dir" => config.content_cache_dir()?.display().to_string(),
        "download.disk_space_check" => config.download.disk_space_check.to_string(),
        "download.segment_size" => config.download.segment_size.to_string(),
        "download.resume" => config.download.resume.to_string(),
        "download.verify" => verify_mode_str(config.download.verify).to_string(),
        "download.extract" => config.download.extract.to_string(),
        "download.extract_dir" => config
            .download
            .extract_dir
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        "download.delete_archive" => config.download.delete_archive.to_string(),
        "network.timeout_secs" => config.network.timeout_secs.to_string(),
        "network.connect_timeout_secs" => config.network.connect_timeout_secs.to_string(),
        "network.retries" => config.network.retries.to_string(),
        "network.user_agent" => config.network.user_agent.clone(),
        "network.allow_cross_origin_auth" => config.network.allow_cross_origin_auth.to_string(),
        "network.proxy" => config.network.proxy.clone().unwrap_or_default(),
        "network.no_proxy" => config.network.no_proxy.clone().unwrap_or_default(),
        "network.ca_certificate" => config
            .network
            .ca_certificate
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        "hub.use_cache" => config.hub.use_cache.to_string(),
        "hub.xet" => config.hub.xet_enabled().to_string(),
        "hub.hf_cache" => config.hub.hf_cache_dir()?.display().to_string(),
        "hub.modelscope_cache" => config.hub.modelscope_cache_dir()?.display().to_string(),
        "hub.hf_endpoint" => config.hub.hf_endpoint(),
        "hub.modelscope_endpoint" => config.hub.modelscope_endpoint(),
        "bt.dht" => config.bt.dht.to_string(),
        "bt.trackers" => config.bt.trackers.to_string(),
        "bt.listen" => config.bt.listen.to_string(),
        "bt.persistence" => config.bt.persistence.to_string(),
        "bt.upload" => config.bt.upload.to_string(),
        "bt.peer_limit" => config
            .bt
            .peer_limit
            .map(|value| value.to_string())
            .unwrap_or_default(),
        "bt.initial_peers" => config.bt.initial_peers.join(","),
        "bt.download_limit" => config
            .bt
            .download_limit
            .map(|value| value.to_string())
            .unwrap_or_default(),
        "bt.upload_limit" => config
            .bt
            .upload_limit
            .map(|value| value.to_string())
            .unwrap_or_default(),
        "bt.proxy" => config.bt.proxy.clone().unwrap_or_default(),
        "ed2k.servers" => config.ed2k.servers.join(","),
        "ed2k.server_list" => config
            .ed2k
            .server_list
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        "ed2k.server_list_url" => config.ed2k.server_list_url.clone().unwrap_or_default(),
        "ed2k.peer_limit" => config
            .ed2k
            .peer_limit
            .map(|value| value.to_string())
            .unwrap_or_default(),
        "ed2k.connect_timeout_secs" => config.ed2k.connect_timeout_secs.to_string(),
        "ed2k.io_timeout_secs" => config.ed2k.io_timeout_secs.to_string(),
        "ed2k.verify_aich" => config.ed2k.verify_aich.to_string(),
        "ed2k.client_name" => config.ed2k.client_name.clone().unwrap_or_default(),
        "ed2k.callback" => config.ed2k.callback.to_string(),
        "ed2k.listen_port" => config.ed2k.listen_port.to_string(),
        "ed2k.callback_timeout_secs" => config.ed2k.callback_timeout_secs.to_string(),
        "ed2k.obfuscation" => config.ed2k.obfuscation.to_string(),
        "ed2k.udp_source_query" => config.ed2k.udp_source_query.to_string(),
        "ed2k.server_obfuscation" => config.ed2k.server_obfuscation.to_string(),
        "ed2k.kad" => config.ed2k.kad.to_string(),
        "ed2k.kad_nodes" => config
            .ed2k
            .kad_nodes
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        "ed2k.kad_bootstrap" => config.ed2k.kad_bootstrap.join(","),
        "ed2k.kad_timeout_secs" => config.ed2k.kad_timeout_secs.to_string(),
        "state_dir" => config
            .state_dir
            .as_ref()
            .map(|path| path.display().to_string())
            .unwrap_or_default(),
        "store" => config
            .store
            .map(|store| match store {
                TaskStoreKind::Sidecar => "sidecar",
                TaskStoreKind::Sqlite => "sqlite",
            })
            .unwrap_or("")
            .to_string(),
        _ if key.starts_with("headers.") => {
            let name = &key["headers.".len()..];
            config.headers.get(name).cloned().unwrap_or_default()
        }
        _ => return Err(Error::Config(format!("unknown config key: {key}"))),
    };
    Ok(value)
}

/// Set a config value by its dotted key, as used by `config set`.
pub fn set_value(config: &mut Config, key: &str, value: &str) -> Result<()> {
    match key {
        "download.dir" => config.download.dir = PathBuf::from(value),
        "download.connections" => config.download.connections = parse_value(value)?,
        "download.per_host" => config.download.per_host = parse_value(value)?,
        "download.per_host_active" => {
            config.download.per_host_active = parse_value::<usize>(value)?.max(1)
        }
        "download.global" => config.download.global = parse_value(value)?,
        "download.rate_limit" => {
            config.download.rate_limit = if value.trim().is_empty() {
                None
            } else {
                Some(parse_bytes(value)?).filter(|value| *value > 0)
            }
        }
        "download.per_host_rate_limit" => {
            config.download.per_host_rate_limit = if value.trim().is_empty() {
                None
            } else {
                Some(parse_bytes(value)?).filter(|value| *value > 0)
            }
        }
        "download.file_jobs" => config.download.file_jobs = parse_value::<usize>(value)?.max(1),
        "download.content_cache" => config.download.content_cache = parse_value(value)?,
        "download.content_cache_dir" => {
            config.download.content_cache_dir = if value.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(value))
            }
        }
        "download.disk_space_check" => config.download.disk_space_check = parse_value(value)?,
        "download.segment_size" => config.download.segment_size = parse_bytes(value)?,
        "download.resume" => config.download.resume = parse_value(value)?,
        "download.verify" => config.download.verify = parse_verify_mode(value)?,
        "download.extract" => config.download.extract = parse_value(value)?,
        "download.extract_dir" => {
            config.download.extract_dir = if value.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(value))
            }
        }
        "download.delete_archive" => config.download.delete_archive = parse_value(value)?,
        "network.timeout_secs" => config.network.timeout_secs = parse_value(value)?,
        "network.connect_timeout_secs" => config.network.connect_timeout_secs = parse_value(value)?,
        "network.retries" => config.network.retries = parse_value(value)?,
        "network.user_agent" => config.network.user_agent = value.to_string(),
        "network.allow_cross_origin_auth" => {
            config.network.allow_cross_origin_auth = parse_value(value)?
        }
        "network.proxy" => config.network.proxy = Some(value.to_string()),
        "network.ca_certificate" => {
            config.network.ca_certificate = if value.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(value))
            }
        }
        "network.no_proxy" => {
            config.network.no_proxy = if value.trim().is_empty() {
                None
            } else {
                Some(value.to_string())
            }
        }
        "hub.use_cache" => config.hub.use_cache = parse_value(value)?,
        "hub.xet" => config.hub.xet = Some(parse_value(value)?),
        "hub.hf_cache" => {
            config.hub.hf_cache = if value.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(value))
            }
        }
        "hub.modelscope_cache" => {
            config.hub.modelscope_cache = if value.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(value))
            }
        }
        "hub.hf_endpoint" => {
            config.hub.hf_endpoint = if value.trim().is_empty() {
                None
            } else {
                Some(value.to_string())
            }
        }
        "hub.modelscope_endpoint" => {
            config.hub.modelscope_endpoint = if value.trim().is_empty() {
                None
            } else {
                Some(value.to_string())
            }
        }
        "bt.dht" => config.bt.dht = parse_value(value)?,
        "bt.trackers" => config.bt.trackers = parse_value(value)?,
        "bt.listen" => config.bt.listen = parse_value(value)?,
        "bt.persistence" => config.bt.persistence = parse_value(value)?,
        "bt.upload" => config.bt.upload = parse_value(value)?,
        "bt.peer_limit" => {
            config.bt.peer_limit = if value.trim().is_empty() {
                None
            } else {
                Some(parse_value(value)?)
            }
        }
        "bt.initial_peers" => {
            config.bt.initial_peers = split_list(value);
        }
        "bt.download_limit" => {
            config.bt.download_limit = if value.trim().is_empty() {
                None
            } else {
                let value: u64 = parse_value(value)?;
                (value > 0).then_some(value)
            };
        }
        "bt.upload_limit" => {
            config.bt.upload_limit = if value.trim().is_empty() {
                None
            } else {
                let value: u64 = parse_value(value)?;
                (value > 0).then_some(value)
            };
        }
        "bt.proxy" => {
            config.bt.proxy = non_empty_string(value.to_string());
        }
        "ed2k.servers" => {
            config.ed2k.servers = split_list(value);
        }
        "ed2k.server_list" => {
            config.ed2k.server_list = if value.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(value))
            };
        }
        "ed2k.server_list_url" => {
            config.ed2k.server_list_url = non_empty_string(value.to_string());
        }
        "ed2k.peer_limit" => {
            config.ed2k.peer_limit = if value.trim().is_empty() {
                None
            } else {
                Some(parse_value(value)?)
            };
        }
        "ed2k.connect_timeout_secs" => config.ed2k.connect_timeout_secs = parse_value(value)?,
        "ed2k.io_timeout_secs" => config.ed2k.io_timeout_secs = parse_value(value)?,
        "ed2k.verify_aich" => config.ed2k.verify_aich = parse_value(value)?,
        "ed2k.client_name" => {
            config.ed2k.client_name = non_empty_string(value.to_string());
        }
        "ed2k.callback" => config.ed2k.callback = parse_value(value)?,
        "ed2k.listen_port" => config.ed2k.listen_port = parse_value(value)?,
        "ed2k.callback_timeout_secs" => config.ed2k.callback_timeout_secs = parse_value(value)?,
        "ed2k.obfuscation" => config.ed2k.obfuscation = parse_value(value)?,
        "ed2k.udp_source_query" => config.ed2k.udp_source_query = parse_value(value)?,
        "ed2k.server_obfuscation" => config.ed2k.server_obfuscation = parse_value(value)?,
        "ed2k.kad" => config.ed2k.kad = parse_value(value)?,
        "ed2k.kad_nodes" => {
            config.ed2k.kad_nodes = if value.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(value))
            };
        }
        "ed2k.kad_bootstrap" => config.ed2k.kad_bootstrap = split_list(value),
        "ed2k.kad_timeout_secs" => config.ed2k.kad_timeout_secs = parse_value(value)?,
        "state_dir" => {
            config.state_dir = if value.trim().is_empty() {
                None
            } else {
                Some(PathBuf::from(value))
            }
        }
        "store" => {
            config.store = if value.trim().is_empty() {
                None
            } else {
                Some(value.parse::<TaskStoreKind>()?)
            }
        }
        _ if key.starts_with("headers.") => {
            let name = key["headers.".len()..].to_string();
            Header::new(&name, value)?;
            if value.trim().is_empty() {
                config.headers.remove(&name);
            } else {
                config.headers.insert(name, value.to_string());
            }
        }
        _ => return Err(Error::Config(format!("unknown config key: {key}"))),
    }
    Ok(())
}

/// A fully-populated, serializable view of the configuration.
#[derive(Debug, Serialize)]
pub struct ConfigView<'a> {
    /// Shared download defaults.
    pub download: &'a DownloadConfig,
    /// Shared networking defaults.
    pub network: &'a NetworkConfig,
    /// Hub settings.
    pub hub: &'a HubConfig,
    /// BitTorrent settings.
    pub bt: &'a BtConfig,
    /// ED2K settings.
    pub ed2k: &'a Ed2kConfig,
    /// Sidecar state directory.
    pub state_dir: &'a Option<PathBuf>,
    /// Selected task store.
    pub store: &'a Option<TaskStoreKind>,
    /// Default request headers.
    pub headers: &'a BTreeMap<String, String>,
}

/// Builds a serializable view of `config`.
pub fn config_view(config: &Config) -> ConfigView<'_> {
    ConfigView {
        download: &config.download,
        network: &config.network,
        hub: &config.hub,
        bt: &config.bt,
        ed2k: &config.ed2k,
        state_dir: &config.state_dir,
        store: &config.store,
        headers: &config.headers,
    }
}

/// Serialize the full configuration as TOML.
pub fn to_toml(config: &Config) -> Result<String> {
    toml::to_string_pretty(&config_view(config)).map_err(|error| Error::Toml(error.to_string()))
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartialConfig {
    #[serde(default)]
    download: Option<PartialDownload>,
    #[serde(default)]
    network: Option<PartialNetwork>,
    #[serde(default)]
    hub: Option<PartialHub>,
    #[serde(default)]
    bt: Option<PartialBt>,
    #[serde(default)]
    ed2k: Option<PartialEd2k>,
    #[serde(default)]
    state_dir: Option<PathBuf>,
    #[serde(default)]
    store: Option<TaskStoreKind>,
    #[serde(default)]
    headers: Option<BTreeMap<String, String>>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartialDownload {
    #[serde(default)]
    dir: Option<PathBuf>,
    #[serde(default)]
    connections: Option<usize>,
    #[serde(default)]
    per_host: Option<usize>,
    #[serde(default)]
    per_host_active: Option<usize>,
    #[serde(default)]
    global: Option<usize>,
    #[serde(default)]
    rate_limit: Option<u64>,
    #[serde(default)]
    per_host_rate_limit: Option<u64>,
    #[serde(default)]
    file_jobs: Option<usize>,
    #[serde(default)]
    content_cache: Option<bool>,
    #[serde(default)]
    content_cache_dir: Option<PathBuf>,
    #[serde(default)]
    disk_space_check: Option<bool>,
    #[serde(default)]
    segment_size: Option<u64>,
    #[serde(default)]
    resume: Option<bool>,
    #[serde(default)]
    verify: Option<shaul::VerifyMode>,
    #[serde(default)]
    extract: Option<bool>,
    #[serde(default)]
    extract_dir: Option<PathBuf>,
    #[serde(default)]
    delete_archive: Option<bool>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartialNetwork {
    #[serde(default)]
    timeout_secs: Option<u64>,
    #[serde(default)]
    connect_timeout_secs: Option<u64>,
    #[serde(default)]
    retries: Option<u32>,
    #[serde(default)]
    user_agent: Option<String>,
    #[serde(default)]
    allow_cross_origin_auth: Option<bool>,
    #[serde(default)]
    proxy: Option<String>,
    #[serde(default)]
    no_proxy: Option<String>,
    #[serde(default)]
    ca_certificate: Option<PathBuf>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartialHub {
    #[serde(default)]
    use_cache: Option<bool>,
    #[serde(default)]
    xet: Option<bool>,
    #[serde(default)]
    hf_cache: Option<PathBuf>,
    #[serde(default)]
    modelscope_cache: Option<PathBuf>,
    #[serde(default)]
    hf_endpoint: Option<String>,
    #[serde(default)]
    modelscope_endpoint: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartialBt {
    #[serde(default)]
    dht: Option<bool>,
    #[serde(default)]
    trackers: Option<bool>,
    #[serde(default)]
    listen: Option<bool>,
    #[serde(default)]
    persistence: Option<bool>,
    #[serde(default)]
    upload: Option<bool>,
    #[serde(default)]
    peer_limit: Option<usize>,
    #[serde(default)]
    initial_peers: Option<Vec<String>>,
    #[serde(default)]
    download_limit: Option<u64>,
    #[serde(default)]
    upload_limit: Option<u64>,
    #[serde(default)]
    proxy: Option<String>,
}

#[derive(Debug, Default, Deserialize)]
#[serde(deny_unknown_fields)]
struct PartialEd2k {
    #[serde(default)]
    servers: Option<Vec<String>>,
    #[serde(default)]
    server_list: Option<PathBuf>,
    #[serde(default)]
    server_list_url: Option<String>,
    #[serde(default)]
    peer_limit: Option<usize>,
    #[serde(default)]
    connect_timeout_secs: Option<u64>,
    #[serde(default)]
    io_timeout_secs: Option<u64>,
    #[serde(default)]
    verify_aich: Option<bool>,
    #[serde(default)]
    client_name: Option<String>,
    #[serde(default)]
    callback: Option<bool>,
    #[serde(default)]
    listen_port: Option<u16>,
    #[serde(default)]
    callback_timeout_secs: Option<u64>,
    #[serde(default)]
    obfuscation: Option<bool>,
    #[serde(default)]
    udp_source_query: Option<bool>,
    #[serde(default)]
    server_obfuscation: Option<bool>,
    #[serde(default)]
    kad: Option<bool>,
    #[serde(default)]
    kad_nodes: Option<PathBuf>,
    #[serde(default)]
    kad_bootstrap: Option<Vec<String>>,
    #[serde(default)]
    kad_timeout_secs: Option<u64>,
}

impl PartialConfig {
    fn apply(self, config: &mut Config) -> Result<()> {
        if let Some(download) = self.download {
            if let Some(value) = download.dir {
                config.download.dir = value;
            }
            if let Some(value) = download.connections {
                config.download.connections = value;
            }
            if let Some(value) = download.per_host {
                config.download.per_host = value;
            }
            if let Some(value) = download.per_host_active {
                config.download.per_host_active = value.max(1);
            }
            if let Some(value) = download.global {
                config.download.global = value;
            }
            if let Some(value) = download.rate_limit {
                config.download.rate_limit = (value > 0).then_some(value);
            }
            if let Some(value) = download.per_host_rate_limit {
                config.download.per_host_rate_limit = (value > 0).then_some(value);
            }
            if let Some(value) = download.file_jobs {
                config.download.file_jobs = value.max(1);
            }
            if let Some(value) = download.content_cache {
                config.download.content_cache = value;
            }
            if let Some(value) = download.content_cache_dir {
                config.download.content_cache_dir = non_empty_path(value);
            }
            if let Some(value) = download.disk_space_check {
                config.download.disk_space_check = value;
            }
            if let Some(value) = download.segment_size {
                config.download.segment_size = value;
            }
            if let Some(value) = download.resume {
                config.download.resume = value;
            }
            if let Some(value) = download.verify {
                config.download.verify = value;
            }
            if let Some(value) = download.extract {
                config.download.extract = value;
            }
            if let Some(value) = download.extract_dir {
                config.download.extract_dir = non_empty_path(value);
            }
            if let Some(value) = download.delete_archive {
                config.download.delete_archive = value;
            }
        }
        if let Some(network) = self.network {
            if let Some(value) = network.timeout_secs {
                config.network.timeout_secs = value;
            }
            if let Some(value) = network.connect_timeout_secs {
                config.network.connect_timeout_secs = value;
            }
            if let Some(value) = network.retries {
                config.network.retries = value;
            }
            if let Some(value) = network.user_agent {
                config.network.user_agent = value;
            }
            if let Some(value) = network.allow_cross_origin_auth {
                config.network.allow_cross_origin_auth = value;
            }
            if let Some(value) = network.proxy {
                config.network.proxy = Some(value);
            }
            if let Some(value) = network.no_proxy {
                config.network.no_proxy = (!value.trim().is_empty()).then_some(value);
            }
            if let Some(value) = network.ca_certificate {
                config.network.ca_certificate = non_empty_path(value);
            }
        }
        if let Some(hub) = self.hub {
            if let Some(value) = hub.use_cache {
                config.hub.use_cache = value;
            }
            if let Some(value) = hub.xet {
                config.hub.xet = Some(value);
            }
            if let Some(value) = hub.hf_cache {
                config.hub.hf_cache = non_empty_path(value);
            }
            if let Some(value) = hub.modelscope_cache {
                config.hub.modelscope_cache = non_empty_path(value);
            }
            if let Some(value) = hub.hf_endpoint {
                config.hub.hf_endpoint = non_empty_string(value);
            }
            if let Some(value) = hub.modelscope_endpoint {
                config.hub.modelscope_endpoint = non_empty_string(value);
            }
        }
        if let Some(bt) = self.bt {
            if let Some(value) = bt.dht {
                config.bt.dht = value;
            }
            if let Some(value) = bt.trackers {
                config.bt.trackers = value;
            }
            if let Some(value) = bt.listen {
                config.bt.listen = value;
            }
            if let Some(value) = bt.persistence {
                config.bt.persistence = value;
            }
            if let Some(value) = bt.upload {
                config.bt.upload = value;
            }
            if let Some(value) = bt.peer_limit {
                config.bt.peer_limit = Some(value);
            }
            if let Some(value) = bt.initial_peers {
                config.bt.initial_peers = value
                    .into_iter()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .collect();
            }
            if let Some(value) = bt.download_limit {
                config.bt.download_limit = (value > 0).then_some(value);
            }
            if let Some(value) = bt.upload_limit {
                config.bt.upload_limit = (value > 0).then_some(value);
            }
            if let Some(value) = bt.proxy {
                config.bt.proxy = non_empty_string(value);
            }
        }
        if let Some(ed2k) = self.ed2k {
            if let Some(value) = ed2k.servers {
                config.ed2k.servers = value
                    .into_iter()
                    .map(|value| value.trim().to_string())
                    .filter(|value| !value.is_empty())
                    .collect();
            }
            if let Some(value) = ed2k.server_list {
                config.ed2k.server_list = non_empty_path(value);
            }
            if let Some(value) = ed2k.server_list_url {
                config.ed2k.server_list_url = non_empty_string(value);
            }
            if let Some(value) = ed2k.peer_limit {
                config.ed2k.peer_limit = Some(value);
            }
            if let Some(value) = ed2k.connect_timeout_secs {
                config.ed2k.connect_timeout_secs = value;
            }
            if let Some(value) = ed2k.io_timeout_secs {
                config.ed2k.io_timeout_secs = value;
            }
            if let Some(value) = ed2k.verify_aich {
                config.ed2k.verify_aich = value;
            }
            if let Some(value) = ed2k.client_name {
                config.ed2k.client_name = non_empty_string(value);
            }
            if let Some(value) = ed2k.callback {
                config.ed2k.callback = value;
            }
            if let Some(value) = ed2k.listen_port {
                config.ed2k.listen_port = value;
            }
            if let Some(value) = ed2k.callback_timeout_secs {
                config.ed2k.callback_timeout_secs = value;
            }
            if let Some(value) = ed2k.obfuscation {
                config.ed2k.obfuscation = value;
            }
            if let Some(value) = ed2k.udp_source_query {
                config.ed2k.udp_source_query = value;
            }
            if let Some(value) = ed2k.server_obfuscation {
                config.ed2k.server_obfuscation = value;
            }
            if let Some(value) = ed2k.kad {
                config.ed2k.kad = value;
            }
            if let Some(value) = ed2k.kad_nodes {
                config.ed2k.kad_nodes = non_empty_path(value);
            }
            if let Some(value) = ed2k.kad_bootstrap {
                config.ed2k.kad_bootstrap = value;
            }
            if let Some(value) = ed2k.kad_timeout_secs {
                config.ed2k.kad_timeout_secs = value;
            }
        }
        if let Some(value) = self.state_dir {
            config.state_dir = non_empty_path(value);
        }
        if let Some(value) = self.store {
            config.store = Some(value);
        }
        if let Some(headers) = self.headers {
            for (name, value) in headers {
                Header::new(&name, &value)?;
                config.headers.insert(name, value);
            }
        }
        Ok(())
    }
}

fn env(name: &str) -> Option<String> {
    std::env::var(name)
        .ok()
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty())
}

fn env_flag(name: &str) -> Option<bool> {
    env(name).map(|value| {
        matches!(
            value.to_ascii_lowercase().as_str(),
            "1" | "true" | "yes" | "on"
        )
    })
}

/// Parses the usual shell-style boolean spellings instead of relying on
/// `bool::from_str`, which only accepts `true` and `false`.
fn parse_env_bool(name: &str, value: &str) -> Result<bool> {
    match value.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Ok(true),
        "0" | "false" | "no" | "off" => Ok(false),
        _ => Err(Error::Config(format!("invalid value for {name}: {value}"))),
    }
}

fn env_bool(name: &str) -> Result<Option<bool>> {
    match env(name) {
        Some(value) => parse_env_bool(name, &value).map(Some),
        None => Ok(None),
    }
}

fn env_parse<T: FromStr>(name: &str) -> Result<Option<T>> {
    match env(name) {
        Some(value) => value
            .parse()
            .map(Some)
            .map_err(|_| Error::Config(format!("invalid value for {name}: {value}"))),
        None => Ok(None),
    }
}

fn parse_value<T: FromStr>(value: &str) -> Result<T> {
    value
        .trim()
        .parse()
        .map_err(|_| Error::Config(format!("invalid value: {value}")))
}

fn non_empty_path(path: PathBuf) -> Option<PathBuf> {
    (!path.as_os_str().is_empty()).then_some(path)
}

fn non_empty_string(value: String) -> Option<String> {
    (!value.trim().is_empty()).then_some(value)
}

fn split_list(value: &str) -> Vec<String> {
    value
        .split(',')
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .map(str::to_string)
        .collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn boolean_env_values_accept_common_spellings() {
        for value in ["1", "true", "TRUE", "yes", "on"] {
            assert!(parse_env_bool("SHAUL_TEST", value).unwrap(), "{value}");
        }
        for value in ["0", "false", "FALSE", "no", "off"] {
            assert!(!parse_env_bool("SHAUL_TEST", value).unwrap(), "{value}");
        }
        assert!(parse_env_bool("SHAUL_TEST", "maybe").is_err());
    }

    #[test]
    fn file_overrides_environment_layer() {
        let mut config = Config::default();
        config.download.connections = 3;
        let partial: PartialConfig = toml::from_str("[download]\nconnections = 11\n").unwrap();
        partial.apply(&mut config).unwrap();
        assert_eq!(config.download.connections, 11);
    }

    #[test]
    fn store_selection_round_trips_through_the_file_layer() {
        let mut config = Config::default();
        let partial: PartialConfig = toml::from_str("store = \"sqlite\"\n").unwrap();
        partial.apply(&mut config).unwrap();
        assert_eq!(config.store, Some(TaskStoreKind::Sqlite));
        assert_eq!(get_value(&config, "store").unwrap(), "sqlite");
        set_value(&mut config, "store", "sidecar").unwrap();
        assert_eq!(config.store, Some(TaskStoreKind::Sidecar));
        set_value(&mut config, "store", "").unwrap();
        assert_eq!(config.store, None);
        assert!(set_value(&mut config, "store", "memory").is_err());
    }

    #[test]
    fn detects_config_file_changes() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut last = modified(&path);
        assert!(last.is_none());
        assert!(!changed(&path, &mut last));

        std::fs::write(&path, "store = \"sidecar\"\n").unwrap();
        assert!(changed(&path, &mut last));
        assert!(!changed(&path, &mut last));

        std::thread::sleep(std::time::Duration::from_millis(20));
        std::fs::write(&path, "store = \"sqlite\"\n").unwrap();
        assert!(changed(&path, &mut last));

        std::fs::remove_file(&path).unwrap();
        assert!(!changed(&path, &mut last));
    }

    #[test]
    fn default_config_path_uses_home_dot_shaul() {
        let home = directories::BaseDirs::new()
            .unwrap()
            .home_dir()
            .to_path_buf();
        assert_eq!(
            default_config_path().unwrap(),
            home.join(".shaul").join("config.toml")
        );
    }

    #[test]
    fn gets_and_sets_values() {
        let mut config = Config::default();
        set_value(&mut config, "download.connections", "12").unwrap();
        assert_eq!(get_value(&config, "download.connections").unwrap(), "12");
        set_value(&mut config, "download.rate_limit", "2MiB").unwrap();
        assert_eq!(config.download.rate_limit, Some(2 * 1024 * 1024));
        set_value(&mut config, "download.rate_limit", "").unwrap();
        assert_eq!(config.download.rate_limit, None);
        set_value(&mut config, "network.proxy", "").unwrap();
        assert_eq!(config.network.proxy.as_deref(), Some(""));
        set_value(&mut config, "headers.X-Test", "yes").unwrap();
        assert_eq!(
            config.headers.get("X-Test").map(String::as_str),
            Some("yes")
        );
    }

    #[test]
    fn sets_and_gets_a_ca_certificate() {
        let mut config = Config::default();
        set_value(&mut config, "network.ca_certificate", "/tmp/ca.pem").unwrap();
        assert_eq!(
            get_value(&config, "network.ca_certificate").unwrap(),
            Path::new("/tmp/ca.pem").display().to_string()
        );
        set_value(&mut config, "network.ca_certificate", "").unwrap();
        assert_eq!(get_value(&config, "network.ca_certificate").unwrap(), "");
    }

    #[test]
    fn proxy_and_no_proxy_empty_values_disable_ambient_settings() {
        let partial: PartialConfig =
            toml::from_str("[network]\nproxy = \"\"\nno_proxy = \"\"\n").unwrap();
        let mut config = Config::default();
        partial.apply(&mut config).unwrap();
        assert_eq!(config.network.proxy, Some(String::new()));
        assert_eq!(config.network.no_proxy, None);
        assert_eq!(config.proxy_setting(), shaul::ProxySetting::Disabled);
    }

    #[test]
    fn rejects_unknown_config_keys() {
        assert!(toml::from_str::<PartialConfig>("[dowload]\nconnections = 1\n").is_err());
        assert!(toml::from_str::<PartialConfig>("[download]\nconnection = 1\n").is_err());
        assert!(toml::from_str::<PartialConfig>("[ed2k]\npeer_limits = 1\n").is_err());
        let config = Config::default();
        assert!(get_value(&config, "download.unknown").is_err());
    }

    #[test]
    fn empty_optional_values_are_unset() {
        let partial: PartialConfig = toml::from_str(
            r#"
state_dir = ""
[download]
extract_dir = ""
content_cache_dir = ""
[hub]
hf_cache = ""
modelscope_cache = ""
hf_endpoint = ""
modelscope_endpoint = ""
"#,
        )
        .unwrap();
        let mut config = Config::default();
        partial.apply(&mut config).unwrap();
        assert!(config.state_dir.is_none());
        assert!(config.download.extract_dir.is_none());
        assert!(config.download.content_cache_dir.is_none());
        assert!(config.hub.hf_cache.is_none());
        assert!(config.hub.modelscope_cache.is_none());
        assert!(config.hub.hf_endpoint.is_none());
        assert!(config.hub.modelscope_endpoint.is_none());
    }

    #[test]
    fn parses_and_gets_backend_sections() {
        let partial: PartialConfig = toml::from_str(
            r#"
[hub]
use_cache = true
hf_endpoint = "https://hf.example"
[bt]
dht = false
initial_peers = ["1.2.3.4:6881"]
[ed2k]
servers = ["1.2.3.4:4661"]
verify_aich = false
"#,
        )
        .unwrap();
        let mut config = Config::default();
        partial.apply(&mut config).unwrap();
        assert!(config.hub.use_cache);
        assert!(!config.bt.dht);
        assert_eq!(config.ed2k.servers, vec!["1.2.3.4:4661".to_string()]);
        assert!(!config.ed2k.verify_aich);
        assert_eq!(get_value(&config, "hub.use_cache").unwrap(), "true");
        assert_eq!(get_value(&config, "ed2k.servers").unwrap(), "1.2.3.4:4661");
    }

    #[test]
    fn gets_and_sets_ed2k_values() {
        let mut config = Config::default();
        set_value(&mut config, "ed2k.servers", "1.2.3.4:4661, 5.6.7.8:4661").unwrap();
        assert_eq!(
            get_value(&config, "ed2k.servers").unwrap(),
            "1.2.3.4:4661,5.6.7.8:4661"
        );
        set_value(&mut config, "ed2k.server_list", "/tmp/server.met").unwrap();
        assert_eq!(
            get_value(&config, "ed2k.server_list").unwrap(),
            Path::new("/tmp/server.met").display().to_string()
        );
        set_value(
            &mut config,
            "ed2k.server_list_url",
            "https://example.com/server.met",
        )
        .unwrap();
        assert_eq!(
            get_value(&config, "ed2k.server_list_url").unwrap(),
            "https://example.com/server.met"
        );
        set_value(&mut config, "ed2k.peer_limit", "12").unwrap();
        assert_eq!(get_value(&config, "ed2k.peer_limit").unwrap(), "12");
        set_value(&mut config, "ed2k.peer_limit", "").unwrap();
        assert_eq!(config.ed2k.peer_limit, None);
        assert_eq!(get_value(&config, "ed2k.peer_limit").unwrap(), "");
        set_value(&mut config, "ed2k.connect_timeout_secs", "7").unwrap();
        assert_eq!(
            get_value(&config, "ed2k.connect_timeout_secs").unwrap(),
            "7"
        );
        set_value(&mut config, "ed2k.io_timeout_secs", "45").unwrap();
        assert_eq!(get_value(&config, "ed2k.io_timeout_secs").unwrap(), "45");
        set_value(&mut config, "ed2k.verify_aich", "false").unwrap();
        assert_eq!(get_value(&config, "ed2k.verify_aich").unwrap(), "false");
        set_value(&mut config, "ed2k.client_name", "agent").unwrap();
        assert_eq!(get_value(&config, "ed2k.client_name").unwrap(), "agent");
        set_value(&mut config, "ed2k.client_name", "").unwrap();
        assert_eq!(config.ed2k.client_name, None);
        assert_eq!(get_value(&config, "ed2k.client_name").unwrap(), "");
    }

    #[test]
    fn gets_and_sets_ed2k_callback_values() {
        let mut config = Config::default();
        set_value(&mut config, "ed2k.callback", "false").unwrap();
        assert_eq!(get_value(&config, "ed2k.callback").unwrap(), "false");
        set_value(&mut config, "ed2k.listen_port", "4662").unwrap();
        assert_eq!(get_value(&config, "ed2k.listen_port").unwrap(), "4662");
        set_value(&mut config, "ed2k.callback_timeout_secs", "90").unwrap();
        assert_eq!(
            get_value(&config, "ed2k.callback_timeout_secs").unwrap(),
            "90"
        );
    }

    #[test]
    fn gets_and_sets_ed2k_obfuscation() {
        let mut config = Config::default();
        set_value(&mut config, "ed2k.obfuscation", "false").unwrap();
        assert_eq!(get_value(&config, "ed2k.obfuscation").unwrap(), "false");
        assert!(!config.ed2k.obfuscation);
    }

    #[test]
    fn gets_and_sets_ed2k_server_obfuscation() {
        let mut config = Config::default();
        assert!(config.ed2k.server_obfuscation);
        set_value(&mut config, "ed2k.server_obfuscation", "false").unwrap();
        assert_eq!(
            get_value(&config, "ed2k.server_obfuscation").unwrap(),
            "false"
        );
        assert!(!config.ed2k.server_obfuscation);
    }

    #[test]
    fn gets_and_sets_ed2k_kad_values() {
        let mut config = Config::default();
        assert!(config.ed2k.kad);
        set_value(&mut config, "ed2k.kad", "false").unwrap();
        assert_eq!(get_value(&config, "ed2k.kad").unwrap(), "false");
        assert!(!config.ed2k.kad);

        set_value(&mut config, "ed2k.kad_nodes", "/tmp/nodes.dat").unwrap();
        assert_eq!(
            get_value(&config, "ed2k.kad_nodes").unwrap(),
            Path::new("/tmp/nodes.dat").display().to_string()
        );
        set_value(&mut config, "ed2k.kad_nodes", "").unwrap();
        assert_eq!(config.ed2k.kad_nodes, None);

        set_value(
            &mut config,
            "ed2k.kad_bootstrap",
            "1.2.3.4:5000, 5.6.7.8:5000",
        )
        .unwrap();
        assert_eq!(
            get_value(&config, "ed2k.kad_bootstrap").unwrap(),
            "1.2.3.4:5000,5.6.7.8:5000"
        );
        set_value(&mut config, "ed2k.kad_timeout_secs", "9").unwrap();
        assert_eq!(get_value(&config, "ed2k.kad_timeout_secs").unwrap(), "9");
    }

    #[test]
    fn gets_and_sets_ed2k_udp_source_query() {
        let mut config = Config::default();
        set_value(&mut config, "ed2k.udp_source_query", "false").unwrap();
        assert_eq!(
            get_value(&config, "ed2k.udp_source_query").unwrap(),
            "false"
        );
        assert!(!config.ed2k.udp_source_query);
    }

    #[test]
    fn save_replaces_the_file_and_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("config.toml");
        let mut config = Config::default();
        config.download.connections = 4;
        save(&config, &path).unwrap();
        config.download.connections = 7;
        save(&config, &path).unwrap();
        let loaded = load_file_only(&path).unwrap();
        assert_eq!(loaded.download.connections, 7);
        let leftovers: Vec<_> = std::fs::read_dir(dir.path())
            .unwrap()
            .map(|entry| entry.unwrap().file_name())
            .filter(|name| name.to_string_lossy().contains(".tmp-"))
            .collect();
        assert!(leftovers.is_empty(), "leftover temp files: {leftovers:?}");

        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
    }
}
