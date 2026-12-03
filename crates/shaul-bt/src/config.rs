//! BitTorrent backend configuration.

use serde::{Deserialize, Serialize};

/// BitTorrent backend settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct BtConfig {
    /// Enable DHT peer discovery.
    pub dht: bool,
    /// Use the trackers announced by the torrent.
    pub trackers: bool,
    /// Listen for incoming peer connections.
    pub listen: bool,
    /// Persist session state and fastresume data under the state directory.
    pub persistence: bool,
    /// Optional limit on connected peers.
    pub peer_limit: Option<usize>,
    /// `ip:port` endpoints used directly as initial peers.
    pub initial_peers: Vec<String>,
    /// Serve pieces to other peers while downloading. Disabled by default, so
    /// shaul is strictly leech-only and never shares file data.
    pub upload: bool,
    /// Download rate limit in bytes per second.
    pub download_limit: Option<u64>,
    /// Upload rate limit in bytes per second. Applies only when
    /// [`upload`](Self::upload) is enabled.
    pub upload_limit: Option<u64>,
    /// SOCKS5 proxy URL (`socks5://[user:pass@]host:port`) for peer
    /// connections.
    pub proxy: Option<String>,
}

impl Default for BtConfig {
    fn default() -> Self {
        Self {
            dht: true,
            trackers: true,
            listen: true,
            persistence: true,
            peer_limit: None,
            initial_peers: Vec::new(),
            upload: false,
            download_limit: None,
            upload_limit: None,
            proxy: None,
        }
    }
}

impl BtConfig {
    /// Starts a builder with the BitTorrent default configuration.
    pub fn builder() -> BtConfigBuilder {
        BtConfigBuilder {
            config: BtConfig::default(),
        }
    }
}

/// Builds a [`BtConfig`] from its defaults.
#[derive(Clone, Debug)]
#[must_use = "builders do nothing unless build() is called"]
pub struct BtConfigBuilder {
    config: BtConfig,
}

impl BtConfigBuilder {
    /// Enables or disables DHT peer discovery.
    pub fn dht(mut self, dht: bool) -> Self {
        self.config.dht = dht;
        self
    }

    /// Enables or disables the trackers announced by the torrent.
    pub fn trackers(mut self, trackers: bool) -> Self {
        self.config.trackers = trackers;
        self
    }

    /// Enables or disables listening for incoming peers.
    pub fn listen(mut self, listen: bool) -> Self {
        self.config.listen = listen;
        self
    }

    /// Enables or disables persisting session state.
    pub fn persistence(mut self, persistence: bool) -> Self {
        self.config.persistence = persistence;
        self
    }

    /// Sets the peer connection limit.
    pub fn peer_limit(mut self, peer_limit: usize) -> Self {
        self.config.peer_limit = Some(peer_limit);
        self
    }

    /// Sets the initial peer endpoints.
    pub fn initial_peers<I, S>(mut self, peers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.config.initial_peers = peers.into_iter().map(Into::into).collect();
        self
    }

    /// Enables or disables serving pieces to other peers while downloading.
    pub fn upload(mut self, upload: bool) -> Self {
        self.config.upload = upload;
        self
    }

    /// Sets the download rate limit in bytes per second.
    pub fn download_limit(mut self, bytes_per_second: u64) -> Self {
        self.config.download_limit = Some(bytes_per_second);
        self
    }

    /// Sets the upload rate limit in bytes per second.
    pub fn upload_limit(mut self, bytes_per_second: u64) -> Self {
        self.config.upload_limit = Some(bytes_per_second);
        self
    }

    /// Sets the SOCKS5 proxy URL for peer connections.
    pub fn proxy(mut self, proxy: impl Into<String>) -> Self {
        self.config.proxy = Some(proxy.into());
        self
    }

    /// Returns the configured value.
    pub fn build(self) -> BtConfig {
        self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn builder_starts_from_defaults_and_sets_fields() {
        assert_eq!(BtConfig::builder().build(), BtConfig::default());

        let config = BtConfig::builder()
            .dht(false)
            .trackers(false)
            .listen(false)
            .persistence(false)
            .peer_limit(4)
            .initial_peers(["1.2.3.4:6881", "5.6.7.8:6881"])
            .download_limit(1_000_000)
            .upload_limit(250_000)
            .proxy("socks5://127.0.0.1:1080")
            .build();
        assert!(!config.dht);
        assert!(!config.trackers);
        assert!(!config.listen);
        assert!(!config.persistence);
        assert_eq!(config.peer_limit, Some(4));
        assert_eq!(
            config.initial_peers,
            vec!["1.2.3.4:6881".to_string(), "5.6.7.8:6881".to_string()]
        );
        assert_eq!(config.download_limit, Some(1_000_000));
        assert_eq!(config.upload_limit, Some(250_000));
        assert_eq!(config.proxy.as_deref(), Some("socks5://127.0.0.1:1080"));
    }

    #[test]
    fn uploads_are_disabled_by_default() {
        assert!(!BtConfig::default().upload);
        assert!(BtConfig::builder().upload(true).build().upload);
    }
}
