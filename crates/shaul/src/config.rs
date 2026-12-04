//! Programmatic configuration for the default backend assembly.
//!
//! This type only carries code-level configuration. Configuration files,
//! directory resolution and environment-variable layering are owned by the
//! `shaul-cli` binary.

use std::ops::{Deref, DerefMut};

use serde::{Deserialize, Serialize};
#[cfg(feature = "bt")]
use shaul_bt::BtConfig;
use shaul_core::{CoreConfig, DownloadConfig, NetworkConfig};
#[cfg(feature = "ed2k")]
use shaul_ed2k::Ed2kConfig;
use shaul_hub::HubConfig;

/// Backing store for the persistent task queue.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq, Deserialize, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskStoreKind {
    /// One JSON sidecar per task.
    #[default]
    Sidecar,
    /// A single SQLite database (`tasks.sqlite3` under the state directory).
    Sqlite,
}

impl std::str::FromStr for TaskStoreKind {
    type Err = shaul_core::Error;

    fn from_str(value: &str) -> std::result::Result<Self, Self::Err> {
        match value.trim().to_ascii_lowercase().as_str() {
            "sidecar" | "file" => Ok(Self::Sidecar),
            "sqlite" => Ok(Self::Sqlite),
            other => Err(shaul_core::Error::Config(format!(
                "unknown task store: {other} (use sidecar or sqlite)"
            ))),
        }
    }
}

/// Configuration for the default engine and backend assembly.
#[derive(Clone, Debug, Default, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Config {
    /// Shared runtime configuration used by the engine and all backends.
    #[serde(flatten)]
    pub core: CoreConfig,
    /// Task store selected by the default assembly and the CLI. `None` keeps
    /// the JSON sidecar store.
    #[serde(default)]
    pub store: Option<TaskStoreKind>,
    /// Hub provider cache and endpoint settings.
    pub hub: HubConfig,
    /// BitTorrent backend settings.
    #[cfg(feature = "bt")]
    pub bt: BtConfig,
    /// ED2K download-only backend settings.
    #[cfg(feature = "ed2k")]
    pub ed2k: Ed2kConfig,
}

impl Deref for Config {
    type Target = CoreConfig;

    fn deref(&self) -> &Self::Target {
        &self.core
    }
}

impl DerefMut for Config {
    fn deref_mut(&mut self) -> &mut Self::Target {
        &mut self.core
    }
}

impl Config {
    /// Starts a builder with every section at its default value.
    pub fn builder() -> ConfigBuilder {
        ConfigBuilder {
            config: Config::default(),
        }
    }
}

/// Builds a [`Config`] from its defaults.
#[derive(Clone, Debug)]
#[must_use = "builders do nothing unless build() is called"]
pub struct ConfigBuilder {
    config: Config,
}

impl ConfigBuilder {
    /// Replaces the shared configuration.
    pub fn core(mut self, core: CoreConfig) -> Self {
        self.config.core = core;
        self
    }

    /// Replaces the shared download defaults.
    pub fn download(mut self, download: DownloadConfig) -> Self {
        self.config.core.download = download;
        self
    }

    /// Replaces the shared networking defaults.
    pub fn network(mut self, network: NetworkConfig) -> Self {
        self.config.core.network = network;
        self
    }

    /// Sets the sidecar state directory.
    pub fn state_dir(mut self, dir: impl Into<std::path::PathBuf>) -> Self {
        self.config.core.state_dir = Some(dir.into());
        self
    }

    /// Selects the task store used by the default assembly.
    pub fn store(mut self, store: TaskStoreKind) -> Self {
        self.config.store = Some(store);
        self
    }

    /// Adds or replaces one default request header.
    pub fn header(mut self, name: impl Into<String>, value: impl Into<String>) -> Self {
        self.config.core.headers.insert(name.into(), value.into());
        self
    }

    /// Replaces the Hub configuration.
    pub fn hub(mut self, hub: HubConfig) -> Self {
        self.config.hub = hub;
        self
    }

    /// Replaces the BitTorrent configuration.
    #[cfg(feature = "bt")]
    pub fn bt(mut self, bt: BtConfig) -> Self {
        self.config.bt = bt;
        self
    }

    /// Replaces the ED2K configuration.
    #[cfg(feature = "ed2k")]
    pub fn ed2k(mut self, ed2k: Ed2kConfig) -> Self {
        self.config.ed2k = ed2k;
        self
    }

    /// Returns the configured value.
    pub fn build(self) -> Config {
        self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_starts_from_defaults_and_sets_sections() {
        assert_eq!(Config::builder().build().core, CoreConfig::default());

        let config = Config::builder()
            .download(DownloadConfig::builder().connections(3).build())
            .network(NetworkConfig::builder().timeout_secs(7).build())
            .state_dir("/tmp/state")
            .header("X-Test", "yes")
            .hub(HubConfig::builder().use_cache(true).build())
            .build();
        assert_eq!(config.download.connections, 3);
        assert_eq!(config.network.timeout_secs, 7);
        assert_eq!(
            config.state_dir.as_deref(),
            Some(std::path::Path::new("/tmp/state"))
        );
        assert_eq!(
            config.headers.get("X-Test").map(String::as_str),
            Some("yes")
        );
        assert!(config.hub.use_cache);
    }

    #[cfg(feature = "bt")]
    #[test]
    fn builder_sets_bit_torrent_config() {
        let config = Config::builder()
            .bt(BtConfig::builder().dht(false).build())
            .build();
        assert!(!config.bt.dht);
    }

    #[cfg(feature = "ed2k")]
    #[test]
    fn builder_sets_ed2k_config() {
        let config = Config::builder()
            .ed2k(Ed2kConfig::builder().servers(["1.2.3.4:4661"]).build())
            .build();
        assert_eq!(config.ed2k.servers, vec!["1.2.3.4:4661".to_string()]);
    }

    #[test]
    fn parses_task_store_selection() {
        let config: Config = toml::from_str("store = \"sqlite\"").unwrap();
        assert_eq!(config.store, Some(TaskStoreKind::Sqlite));
        assert_eq!(
            "sidecar".parse::<TaskStoreKind>().unwrap(),
            TaskStoreKind::Sidecar
        );
        assert_eq!(
            "file".parse::<TaskStoreKind>().unwrap(),
            TaskStoreKind::Sidecar
        );
        assert!("memory".parse::<TaskStoreKind>().is_err());
    }

    #[test]
    fn deserializes_flat_shared_and_backend_sections() {
        let config: Config = toml::from_str(
            r#"
state_dir = "/tmp/state"

[download]
connections = 4

[hub]
use_cache = true
"#,
        )
        .unwrap();
        assert_eq!(config.download.connections, 4);
        assert!(config.hub.use_cache);
        assert_eq!(
            config.state_dir.as_deref(),
            Some(std::path::Path::new("/tmp/state"))
        );
    }

    #[cfg(all(feature = "bt", feature = "ed2k"))]
    #[test]
    fn deserializes_bit_torrent_and_ed2k_sections() {
        let config: Config = toml::from_str(
            r#"
[bt]
dht = false
initial_peers = ["1.2.3.4:6881"]

[ed2k]
servers = ["1.2.3.4:4661"]
verify_aich = false
"#,
        )
        .unwrap();
        assert!(!config.bt.dht);
        assert_eq!(config.bt.initial_peers, vec!["1.2.3.4:6881".to_string()]);
        assert_eq!(config.ed2k.servers, vec!["1.2.3.4:4661".to_string()]);
        assert!(!config.ed2k.verify_aich);
    }
}
