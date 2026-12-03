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
    /// Whether to reach LowID peers through server callbacks.
    pub callback: bool,
    /// TCP port for callback connections; zero picks an ephemeral port.
    pub listen_port: u16,
    /// Seconds to wait for a called-back peer to connect.
    pub callback_timeout_secs: u64,
    /// Whether to initiate CryptLayer obfuscation for peers whose source
    /// exchange entry advertises support.
    pub obfuscation: bool,
    /// Whether to query configured servers for sources over UDP as well as
    /// TCP.
    pub udp_source_query: bool,
    /// Whether to use a server's advertised obfuscation port and perform the
    /// server-connection DH handshake.
    pub server_obfuscation: bool,
    /// Whether to query the Kad DHT for sources.
    pub kad: bool,
    /// Path to an eMule `nodes.dat` Kad bootstrap contact list.
    pub kad_nodes: Option<PathBuf>,
    /// `host:port` UDP seed addresses used for a Kad bootstrap request when
    /// no contacts are loaded from `kad_nodes`.
    pub kad_bootstrap: Vec<String>,
    /// Timeout in seconds for one Kad request round.
    pub kad_timeout_secs: u64,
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
            callback: true,
            listen_port: 0,
            callback_timeout_secs: 30,
            obfuscation: true,
            udp_source_query: true,
            server_obfuscation: true,
            kad: true,
            kad_nodes: None,
            kad_bootstrap: Vec::new(),
            kad_timeout_secs: 3,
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

    /// Enables or disables LowID server callbacks.
    pub fn callback(mut self, callback: bool) -> Self {
        self.config.callback = callback;
        self
    }

    /// Sets the callback listener port; zero picks an ephemeral port.
    pub fn listen_port(mut self, listen_port: u16) -> Self {
        self.config.listen_port = listen_port;
        self
    }

    /// Sets how long to wait for a called-back peer to connect, in seconds.
    pub fn callback_timeout_secs(mut self, seconds: u64) -> Self {
        self.config.callback_timeout_secs = seconds;
        self
    }

    /// Enables or disables CryptLayer obfuscation for supported peers.
    pub fn obfuscation(mut self, obfuscation: bool) -> Self {
        self.config.obfuscation = obfuscation;
        self
    }

    /// Enables or disables UDP source queries to configured servers.
    pub fn udp_source_query(mut self, enabled: bool) -> Self {
        self.config.udp_source_query = enabled;
        self
    }

    /// Enables or disables server-connection DH obfuscation.
    pub fn server_obfuscation(mut self, enabled: bool) -> Self {
        self.config.server_obfuscation = enabled;
        self
    }

    /// Enables or disables Kad DHT source lookups.
    pub fn kad(mut self, enabled: bool) -> Self {
        self.config.kad = enabled;
        self
    }

    /// Sets the eMule `nodes.dat` Kad contact list path.
    pub fn kad_nodes(mut self, path: impl Into<PathBuf>) -> Self {
        self.config.kad_nodes = Some(path.into());
        self
    }

    /// Sets the Kad bootstrap seed addresses.
    pub fn kad_bootstrap<I, S>(mut self, seeds: I) -> Self
    where
        I: IntoIterator<Item = S>,
        S: Into<String>,
    {
        self.config.kad_bootstrap = seeds.into_iter().map(Into::into).collect();
        self
    }

    /// Sets the Kad request round timeout in seconds.
    pub fn kad_timeout_secs(mut self, seconds: u64) -> Self {
        self.config.kad_timeout_secs = seconds;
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
    fn obfuscation_defaults_on_and_builds() {
        assert!(Ed2kConfig::default().obfuscation);
        assert!(!Ed2kConfig::builder().obfuscation(false).build().obfuscation);
    }

    #[test]
    fn server_obfuscation_defaults_on_and_builds() {
        assert!(Ed2kConfig::default().server_obfuscation);
        assert!(
            !Ed2kConfig::builder()
                .server_obfuscation(false)
                .build()
                .server_obfuscation
        );
    }

    #[test]
    fn kad_settings_default_and_build() {
        let config = Ed2kConfig::default();
        assert!(config.kad);
        assert_eq!(config.kad_nodes, None);
        assert!(config.kad_bootstrap.is_empty());
        assert_eq!(config.kad_timeout_secs, 3);

        let config = Ed2kConfig::builder()
            .kad(false)
            .kad_nodes("/tmp/nodes.dat")
            .kad_bootstrap(["1.2.3.4:5000", "5.6.7.8:5000"])
            .kad_timeout_secs(7)
            .build();
        assert!(!config.kad);
        assert_eq!(
            config.kad_nodes.as_deref(),
            Some(std::path::Path::new("/tmp/nodes.dat"))
        );
        assert_eq!(
            config.kad_bootstrap,
            vec!["1.2.3.4:5000".to_string(), "5.6.7.8:5000".to_string()]
        );
        assert_eq!(config.kad_timeout_secs, 7);
    }

    #[test]
    fn udp_source_queries_default_on_and_build() {
        assert!(Ed2kConfig::default().udp_source_query);
        assert!(
            !Ed2kConfig::builder()
                .udp_source_query(false)
                .build()
                .udp_source_query
        );
    }

    #[test]
    fn callback_settings_default_and_build() {
        let config = Ed2kConfig::default();
        assert!(config.callback);
        assert_eq!(config.listen_port, 0);
        assert_eq!(config.callback_timeout_secs, 30);

        let config = Ed2kConfig::builder()
            .callback(false)
            .listen_port(4662)
            .callback_timeout_secs(5)
            .build();
        assert!(!config.callback);
        assert_eq!(config.listen_port, 4662);
        assert_eq!(config.callback_timeout_secs, 5);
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
