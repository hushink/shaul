//! ED2K backend configuration.

use std::path::PathBuf;

use serde::{Deserialize, Serialize};

/// ED2K download-only backend settings.
#[derive(Clone, Debug, PartialEq, Eq, Serialize, Deserialize)]
#[serde(default)]
#[non_exhaustive]
pub struct Ed2kConfig {
    /// `host:port` server addresses tried in order.
    pub servers: Vec<String>,
    /// Path to a binary `server.met` file read at startup.
    pub server_list: Option<PathBuf>,
    /// Optional HTTP(S) URL used by `shaul ed2k update-serverlist`.
    pub server_list_url: Option<String>,
    /// Global limit on simultaneous peer connections; `None` means unlimited.
    pub peer_limit: Option<usize>,
    /// Timeout in seconds for TCP connection establishment.
    pub connect_timeout_secs: u64,
    /// Timeout in seconds for idle reads and writes on server and peer
    /// connections.
    pub io_timeout_secs: u64,
    /// Verify downloaded parts against the AICH root when the link carries
    /// one.
    pub verify_aich: bool,
    /// Optional client name advertised to servers and peers; defaults to
    /// `shaul/<version>`.
    pub client_name: Option<String>,
}

impl Default for Ed2kConfig {
    fn default() -> Self {
        Self {
            servers: Vec::new(),
            server_list: None,
            server_list_url: None,
            peer_limit: Some(8),
            connect_timeout_secs: 15,
            io_timeout_secs: 60,
            verify_aich: true,
            client_name: None,
        }
    }
}

impl Ed2kConfig {
    /// Starts a builder with the ED2K default configuration.
    pub fn builder() -> Ed2kConfigBuilder {
        Ed2kConfigBuilder {
            config: Ed2kConfig::default(),
        }
    }
}

/// Builds an [`Ed2kConfig`] from its defaults.
#[derive(Clone, Debug)]
#[must_use = "builders do nothing unless build() is called"]
pub struct Ed2kConfigBuilder {
    config: Ed2kConfig,
}

impl Ed2kConfigBuilder {
    /// Sets the ED2K server addresses.
    pub fn servers<I, S>(mut self, servers: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.config.servers = servers.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the binary `server.met` path.
    pub fn server_list(mut self, path: impl Into<PathBuf>) -> Self {
        self.config.server_list = Some(path.into());
        self
    }

    /// Sets the URL used by `shaul ed2k update-serverlist`.
    pub fn server_list_url(mut self, url: impl Into<String>) -> Self {
        self.config.server_list_url = Some(url.into());
        self
    }

    /// Sets the simultaneous peer connection limit.
    pub fn peer_limit(mut self, peer_limit: usize) -> Self {
        self.config.peer_limit = Some(peer_limit);
        self
    }

    /// Sets the TCP connection timeout in seconds.
    pub fn connect_timeout_secs(mut self, seconds: u64) -> Self {
        self.config.connect_timeout_secs = seconds;
        self
    }

    /// Sets the idle read/write timeout in seconds.
    pub fn io_timeout_secs(mut self, seconds: u64) -> Self {
        self.config.io_timeout_secs = seconds;
        self
    }

    /// Enables or disables AICH part verification.
    pub fn verify_aich(mut self, verify_aich: bool) -> Self {
        self.config.verify_aich = verify_aich;
        self
    }

    /// Sets the advertised client name.
    pub fn client_name(mut self, client_name: impl Into<String>) -> Self {
        self.config.client_name = Some(client_name.into());
        self
    }

    /// Returns the configured value.
    pub fn build(self) -> Ed2kConfig {
        self.config
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn defaults_match_the_agreed_contract() {
        let config = Ed2kConfig::default();
        assert!(config.servers.is_empty());
        assert_eq!(config.server_list, None);
        assert_eq!(config.server_list_url, None);
        assert_eq!(config.peer_limit, Some(8));
        assert_eq!(config.connect_timeout_secs, 15);
        assert_eq!(config.io_timeout_secs, 60);
        assert!(config.verify_aich);
        assert_eq!(config.client_name, None);
    }

    #[test]
    fn builder_starts_from_defaults_and_sets_fields() {
        assert_eq!(Ed2kConfig::builder().build(), Ed2kConfig::default());

        let config = Ed2kConfig::builder()
            .servers(["1.2.3.4:4661", "5.6.7.8:4661"])
            .server_list("/tmp/server.met")
            .server_list_url("https://example.com/server.met")
            .peer_limit(4)
            .connect_timeout_secs(5)
            .io_timeout_secs(30)
            .verify_aich(false)
            .client_name("shaul-test")
            .build();
        assert_eq!(
            config.servers,
            vec!["1.2.3.4:4661".to_string(), "5.6.7.8:4661".to_string()]
        );
        assert_eq!(
            config.server_list.as_deref(),
            Some(std::path::Path::new("/tmp/server.met"))
        );
        assert_eq!(
            config.server_list_url.as_deref(),
            Some("https://example.com/server.met")
        );
        assert_eq!(config.peer_limit, Some(4));
        assert_eq!(config.connect_timeout_secs, 5);
        assert_eq!(config.io_timeout_secs, 30);
        assert!(!config.verify_aich);
        assert_eq!(config.client_name.as_deref(), Some("shaul-test"));
    }
}
