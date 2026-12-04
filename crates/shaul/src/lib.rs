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

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::Mutex as AsyncMutex;

#[cfg(feature = "bt")]
pub use shaul_bt::{
    BT_PROTOCOL, BitTorrentSource, BtBackend, BtConfig, BtConfigBuilder, TorrentParser,
};
pub mod config;
pub use config::{Config, ConfigBuilder, TaskStoreKind};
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
    Ok((router, default_task_store(config)?))
}

/// Opens the task store selected by [`Config::store`], defaulting to JSON
/// sidecars. Selecting `Sqlite` without the `sqlite` feature is an error.
pub fn default_task_store(config: &Config) -> Result<Arc<dyn TaskStore>> {
    match config.store.unwrap_or(TaskStoreKind::Sidecar) {
        TaskStoreKind::Sidecar => Ok(Arc::new(FileTaskStore::new(config.state_dir()?)?)),
        TaskStoreKind::Sqlite => sqlite_task_store(config),
    }
}

#[cfg(feature = "sqlite")]
fn sqlite_task_store(config: &Config) -> Result<Arc<dyn TaskStore>> {
    Ok(Arc::new(SqliteTaskStore::open(config.state_dir()?)?))
}

#[cfg(not(feature = "sqlite"))]
fn sqlite_task_store(_config: &Config) -> Result<Arc<dyn TaskStore>> {
    Err(Error::Config(
        "the sqlite task store requires the `sqlite` feature".to_string(),
    ))
}

/// Copies every task, including its resume manifest, from `source` to
/// `destination`. The source store is left untouched.
pub async fn migrate_tasks(source: &dyn TaskStore, destination: &dyn TaskStore) -> Result<usize> {
    let tasks = source.list().await?;
    let count = tasks.len();
    for task in tasks {
        destination.save(&task).await?;
    }
    Ok(count)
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

/// Long-lived engine that can apply configuration changes at run time.
///
/// [`DownloadRuntime::reload`] rebuilds the router and every backend from a
/// new [`Config`], so the settings owned by each crate (HTTP, Hub, FTP, HLS,
/// DASH, BitTorrent and ED2K) take effect for subsequent tasks. The task
/// store is shared across reloads, which preserves pending and paused tasks,
/// resume manifests, run locks and stale-task recovery.
///
/// Running tasks must be paused before a reload; the runtime rejects a reload
/// while any task is `Running` so an in-flight transfer is never left without
/// pause/cancel control. Call [`DownloadRuntime::engine`] for each operation
/// instead of caching the returned handle across a reload.
#[derive(Clone)]
pub struct DownloadRuntime {
    inner: Arc<RuntimeInner>,
}

struct RuntimeInner {
    engine: RwLock<Arc<DownloadEngine>>,
    store: Arc<dyn TaskStore>,
    events: EventSink,
    config: RwLock<Config>,
    generation: AtomicU64,
    reload_lock: AsyncMutex<()>,
}

impl DownloadRuntime {
    /// Builds a runtime over the store selected by `config.store` (JSON
    /// sidecars by default).
    pub fn new(config: Config) -> Result<Self> {
        let store = default_task_store(&config)?;
        Self::with_store(config, store)
    }

    /// Builds a runtime over a caller-provided task store, such as
    /// `SqliteTaskStore` when the `sqlite` feature is enabled.
    pub fn with_store(config: Config, store: Arc<dyn TaskStore>) -> Result<Self> {
        let (events, _) = EventSink::channel(4096);
        let engine = build_runtime_engine(&config, store.clone(), events.clone())?;
        Ok(Self {
            inner: Arc::new(RuntimeInner {
                engine: RwLock::new(Arc::new(engine)),
                store,
                events,
                config: RwLock::new(config),
                generation: AtomicU64::new(0),
                reload_lock: AsyncMutex::new(()),
            }),
        })
    }

    /// Returns the engine currently in effect.
    pub fn engine(&self) -> Arc<DownloadEngine> {
        self.inner
            .engine
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Returns the task store shared by every engine generation.
    pub fn store(&self) -> &Arc<dyn TaskStore> {
        &self.inner.store
    }

    /// Returns a copy of the configuration currently in effect.
    pub fn config(&self) -> Config {
        self.inner
            .config
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Number of successful reloads applied since construction.
    pub fn generation(&self) -> u64 {
        self.inner.generation.load(Ordering::SeqCst)
    }

    /// Rebuilds the router and backends with `config`.
    ///
    /// The new configuration is validated and every backend is constructed
    /// before the current engine is replaced, so a failed reload leaves the
    /// runtime unchanged. Tasks in `Pending` or `Paused` state keep their
    /// stored metadata and resume manifests; the next run resolves its
    /// options against the new configuration.
    pub async fn reload(&self, config: Config) -> Result<()> {
        let _guard = self.inner.reload_lock.lock().await;
        let router = default_router(&config)?;
        let running = self
            .inner
            .store
            .list()
            .await?
            .into_iter()
            .any(|task| task.state == TaskState::Running);
        if running {
            return Err(Error::InvalidState(
                "pause running tasks before reloading the configuration".to_string(),
            ));
        }
        let mut engine = DownloadEngine::new_with_events(
            Arc::new(router),
            self.inner.store.clone(),
            config.core.clone(),
            self.inner.events.clone(),
        );
        {
            let current = self.engine();
            engine.set_telemetry(current.telemetry().clone());
            engine.set_finalizers(current.finalizers().clone());
        }
        let generation = self.inner.generation.fetch_add(1, Ordering::SeqCst) + 1;
        *self
            .inner
            .engine
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(engine);
        *self
            .inner
            .config
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = config;
        self.inner
            .events
            .emit(EventKind::ConfigReloaded { generation });
        Ok(())
    }

    /// Waits until no task is `Running`, then applies `config`.
    ///
    /// Returns an error when `timeout` elapses first. Use this from a
    /// long-running worker that wants to apply saved settings without
    /// interrupting an in-flight transfer.
    pub async fn reload_when_idle(&self, config: Config, timeout: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            let running = self
                .inner
                .store
                .list()
                .await?
                .into_iter()
                .any(|task| task.state == TaskState::Running);
            if !running {
                return self.reload(config).await;
            }
            if tokio::time::Instant::now() >= deadline {
                return Err(Error::Other(
                    "timed out waiting for running tasks before reloading the configuration"
                        .to_string(),
                ));
            }
            tokio::time::sleep(Duration::from_millis(250)).await;
        }
    }
}

fn build_runtime_engine(
    config: &Config,
    store: Arc<dyn TaskStore>,
    events: EventSink,
) -> Result<DownloadEngine> {
    let router = default_router(config)?;
    Ok(DownloadEngine::new_with_events(
        Arc::new(router),
        store,
        config.core.clone(),
        events,
    ))
}
