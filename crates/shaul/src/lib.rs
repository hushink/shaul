//! Default assembly of the shaul download engine.
//!
//! ```no_run
//! use shaul::{Config, default_engine};
//!
//! # async fn example() -> shaul::Result<()> {
//! let config = Config::default();
//! let (engine, _store) = default_engine(config)?;
//! let link = shaul::Link::new("https://example.com/model.bin")?;
//! let task = engine
//!     .add(link, std::path::PathBuf::from("."), shaul::TaskOptions::default())
//!     .await?;
//! engine.run_task(task.id).await?;
//! # Ok(())
//! # }
//! ```

#![forbid(unsafe_code)]
#![warn(missing_docs)]

use std::sync::Arc;

#[cfg(feature = "bt")]
pub use shaul_bt::{
    BT_PROTOCOL, BitTorrentSource, BtBackend, BtConfig, BtConfigBuilder, TorrentParser,
};
pub mod config;
pub use config::{Config, ConfigBuilder};
pub use shaul_core::*;
#[cfg(feature = "dash")]
pub use shaul_dash::{DashBackend, DashClient, DashParser};
#[cfg(feature = "ed2k")]
pub use shaul_ed2k::{Ed2kBackend, Ed2kConfig, Ed2kConfigBuilder, Ed2kParser};
#[cfg(feature = "ftp")]
pub use shaul_ftp::{FtpBackend, FtpParser};
#[cfg(feature = "hls")]
pub use shaul_hls::{HlsBackend, HlsClient, HlsParser};
pub use shaul_http::{DirectLinkParser, HttpBackend};
pub use shaul_hub::{
    HUB_PROTOCOL, HubBackend, HubClient, HubConfig, HubConfigBuilder, HubProvider, HubRepoType,
    HuggingFaceParser, ModelScopeParser, hf_token_available, modelscope_credentials_available,
};

/// Build the default router. BitTorrent and ED2K (when their features are
/// enabled) are registered first, then Hub parsers/backends, then FTP, HLS and
/// DASH (when enabled), then the direct HTTP fallback.
pub fn default_router(config: &Config) -> Result<Router> {
    let core = &config.core;
    let client = Arc::new(HubClient::new(core, &config.hub)?);
    #[cfg(feature = "hls")]
    let hls_client = Arc::new(HlsClient::new(core)?);
    #[cfg(feature = "dash")]
    let dash_client = Arc::new(DashClient::new(core)?);
    let mut parsers = ParserRegistry::new();
    #[cfg(feature = "bt")]
    parsers.register(Arc::new(TorrentParser));
    #[cfg(feature = "ed2k")]
    parsers.register(shaul_core::parser_arc(Ed2kParser));
    parsers.register(Arc::new(HuggingFaceParser::new(client.clone())));
    parsers.register(Arc::new(ModelScopeParser::new(client.clone())));
    #[cfg(feature = "ftp")]
    parsers.register(Arc::new(FtpParser));
    #[cfg(feature = "hls")]
    parsers.register(Arc::new(HlsParser::new(hls_client.clone())));
    #[cfg(feature = "dash")]
    parsers.register(Arc::new(DashParser::new(dash_client.clone())));
    parsers.register(shaul_core::parser_arc(DirectLinkParser));

    #[cfg(feature = "bt")]
    let bt_backend: Option<Arc<dyn DownloadBackend>> =
        Some(Arc::new(BtBackend::new(core, &config.bt)?));
    #[cfg(not(feature = "bt"))]
    let bt_backend: Option<Arc<dyn DownloadBackend>> = None;
    #[cfg(feature = "ed2k")]
    let ed2k_backend: Option<Arc<dyn DownloadBackend>> =
        Some(shaul_core::backend_arc(Ed2kBackend::new(&config.ed2k)));
    #[cfg(not(feature = "ed2k"))]
    let ed2k_backend: Option<Arc<dyn DownloadBackend>> = None;
    let http = HttpBackend::new(core)?;
    #[cfg(feature = "ftp")]
    let ftp_backend: Option<Arc<dyn DownloadBackend>> = {
        let mut backend = FtpBackend::new();
        if let Some(ca) = &core.network.ca_certificate {
            backend = backend.with_ca_certificate(ca);
        }
        Some(Arc::new(backend) as Arc<dyn DownloadBackend>)
    };
    #[cfg(not(feature = "ftp"))]
    let ftp_backend: Option<Arc<dyn DownloadBackend>> = None;
    #[cfg(feature = "hls")]
    let hls_backend: Option<Arc<dyn DownloadBackend>> =
        Some(Arc::new(HlsBackend::new(hls_client, http.clone())) as Arc<dyn DownloadBackend>);
    #[cfg(not(feature = "hls"))]
    let hls_backend: Option<Arc<dyn DownloadBackend>> = None;
    #[cfg(feature = "dash")]
    let dash_backend: Option<Arc<dyn DownloadBackend>> =
        Some(Arc::new(DashBackend::new(dash_client, http.clone())) as Arc<dyn DownloadBackend>);
    #[cfg(not(feature = "dash"))]
    let dash_backend: Option<Arc<dyn DownloadBackend>> = None;
    let backends: Vec<Arc<dyn DownloadBackend>> = bt_backend
        .into_iter()
        .chain(ed2k_backend)
        .chain(ftp_backend)
        .chain(hls_backend)
        .chain(dash_backend)
        .chain([
            {
                let hub_backend = HubBackend::with_http_and_xet(client, http.clone())
                    .with_provider_cache(config.hub.use_cache);
                #[cfg(feature = "xet")]
                let hub_backend = hub_backend.with_xet(config.hub.xet_enabled());
                Arc::new(hub_backend) as Arc<dyn DownloadBackend>
            },
            shaul_core::backend_arc(http),
        ])
        .collect();
    Ok(Router::new(parsers, backends))
}

fn default_parts(config: &Config) -> Result<(Router, Arc<dyn TaskStore>)> {
    let router = default_router(config)?;
    let store: Arc<dyn TaskStore> = Arc::new(FileTaskStore::new(config.state_dir()?)?);
    Ok((router, store))
}

/// Build the default engine (enabled protocol backends + sidecar store).
pub fn default_engine(config: Config) -> Result<(DownloadEngine, Arc<dyn TaskStore>)> {
    let (router, store) = default_parts(&config)?;
    let engine = DownloadEngine::new(Arc::new(router), store.clone(), config.core);
    Ok((engine, store))
}

/// Build the blocking engine facade over the same default backends and
/// sidecar store. Use this when the caller does not own a Tokio runtime.
pub fn default_blocking_engine(config: Config) -> Result<BlockingEngine> {
    let (router, store) = default_parts(&config)?;
    BlockingEngine::new(router, store, config.core)
}

/// Build the default engine with a caller-provided task store.
///
/// Use this to select a different persistence backend, for example the
/// built-in `SqliteTaskStore` when the `sqlite` feature is enabled.
pub fn default_engine_with_store(
    config: Config,
    store: Arc<dyn TaskStore>,
) -> Result<DownloadEngine> {
    let router = default_router(&config)?;
    Ok(DownloadEngine::new(Arc::new(router), store, config.core))
}

/// Blocking variant of [`default_engine_with_store`].
pub fn default_blocking_engine_with_store(
    config: Config,
    store: Arc<dyn TaskStore>,
) -> Result<BlockingEngine> {
    let router = default_router(&config)?;
    BlockingEngine::new(router, store, config.core)
}
