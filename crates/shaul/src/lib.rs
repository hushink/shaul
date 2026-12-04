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

use std::sync::{Arc, RwLock};
use std::time::Duration;

use tokio::sync::Mutex as AsyncMutex;

#[cfg(feature = "bt")]
pub use shaul_bt::{
    BT_PROTOCOL, BitTorrentSource, BtBackend, BtConfig, BtConfigBuilder, TorrentParser,
};
pub mod config;
pub use config::{Config, ConfigBuilder, TaskStoreKind};
pub mod runtime;
pub use runtime::RuntimeConfig;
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
    let cells = RuntimeConfig::new(config.clone());
    default_router_with_config(config, &cells)
}

/// Build the default router with shared runtime configuration cells.
///
/// HTTP, Hub, HLS, DASH, FTP, ED2K and BitTorrent backends read their
/// configuration from `cells`; BitTorrent restarts its session lazily when the
/// BitTorrent configuration changes and no download is active.
pub fn default_router_with_config(config: &Config, cells: &RuntimeConfig) -> Result<Router> {
    let core = cells.core().clone();
    let hub = cells.hub().clone();
    let client = Arc::new(HubClient::with_config_cells(core.clone(), hub)?);
    #[cfg(feature = "hls")]
    let hls_client = Arc::new(HlsClient::with_config_cell(core.clone())?);
    #[cfg(feature = "dash")]
    let dash_client = Arc::new(DashClient::with_config_cell(core.clone())?);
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
    let bt_backend: Option<Arc<dyn DownloadBackend>> = Some(Arc::new(
        BtBackend::with_config_cells(core.clone(), cells.bt().clone())?,
    ));
    #[cfg(not(feature = "bt"))]
    let bt_backend: Option<Arc<dyn DownloadBackend>> = None;
    #[cfg(feature = "ed2k")]
    let ed2k_backend: Option<Arc<dyn DownloadBackend>> = Some(shaul_core::backend_arc(
        Ed2kBackend::with_config_cell(cells.ed2k().clone()),
    ));
    #[cfg(not(feature = "ed2k"))]
    let ed2k_backend: Option<Arc<dyn DownloadBackend>> = None;
    let http = HttpBackend::with_config_cell(core.clone())?;
    #[cfg(feature = "ftp")]
    let ftp_backend: Option<Arc<dyn DownloadBackend>> =
        Some(Arc::new(FtpBackend::with_config_cell(core)) as Arc<dyn DownloadBackend>);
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

/// Build the default engine (enabled protocol backends + selected store).
pub fn default_engine(config: Config) -> Result<(DownloadEngine, Arc<dyn TaskStore>)> {
    let store = default_task_store(&config)?;
    let engine = default_engine_with_store(config, store.clone())?;
    Ok((engine, store))
}

/// Build the blocking engine facade over the same default backends and
/// selected store. Use this when the caller does not own a Tokio runtime.
pub fn default_blocking_engine(config: Config) -> Result<BlockingEngine> {
    let store = default_task_store(&config)?;
    default_blocking_engine_with_store(config, store)
}

/// Build the default engine with a caller-provided task store.
///
/// Use this to select a different persistence backend, for example the
/// built-in `SqliteTaskStore` when the `sqlite` feature is enabled.
pub fn default_engine_with_store(
    config: Config,
    store: Arc<dyn TaskStore>,
) -> Result<DownloadEngine> {
    let cells = RuntimeConfig::new(config.clone());
    let (events, _) = EventSink::channel(4096);
    build_runtime_engine(&config, store, events, &cells)
}

/// Blocking variant of [`default_engine_with_store`].
pub fn default_blocking_engine_with_store(
    config: Config,
    store: Arc<dyn TaskStore>,
) -> Result<BlockingEngine> {
    let cells = RuntimeConfig::new(config.clone());
    let router = default_router_with_config(&config, &cells)?;
    BlockingEngine::new_with_config_cell(router, store, config.core, cells.core().clone())
}

/// Long-lived engine that can apply configuration changes at run time.
///
/// Configuration is shared through [`ConfigCell`] snapshots.
/// [`DownloadRuntime::reload`] updates those cells, so HTTP, Hub, HLS, DASH,
/// FTP, ED2K and BitTorrent settings reach subsequent operations without
/// replacing the engine. BitTorrent session-level changes restart the session
/// lazily when no BitTorrent download is active.
///
/// Only the Hub provider-cache/Xet switches require a new router; those
/// reloads are rejected while a task is `Running`, so an in-flight transfer is
/// never left without pause/cancel control. `state_dir` is fixed for the
/// lifetime of the runtime. The task store is shared across reloads, which
/// preserves pending and paused tasks,
/// resume manifests, run locks and stale-task recovery. Call
/// [`DownloadRuntime::engine`] for each operation.
#[derive(Clone)]
pub struct DownloadRuntime {
    inner: Arc<RuntimeInner>,
}

struct RuntimeInner {
    engine: RwLock<Arc<DownloadEngine>>,
    store: Arc<dyn TaskStore>,
    events: EventSink,
    cells: Arc<RuntimeConfig>,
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
        let cells = Arc::new(RuntimeConfig::new(config.clone()));
        let engine = build_runtime_engine(&config, store.clone(), events.clone(), &cells)?;
        Ok(Self {
            inner: Arc::new(RuntimeInner {
                engine: RwLock::new(Arc::new(engine)),
                store,
                events,
                cells,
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
        self.inner.cells.config()
    }

    /// Number of successful reloads applied since construction.
    pub fn generation(&self) -> u64 {
        self.inner.cells.generation()
    }

    /// Applies `config` to the shared runtime cells.
    ///
    /// HTTP, Hub, HLS, DASH, FTP, ED2K and BitTorrent backends pick up the new
    /// values on their next operation, so running transfers keep their snapshot
    /// and the engine is not replaced. BitTorrent restarts its session when no
    /// BitTorrent download is active. Only the Hub provider-cache/Xet switches
    /// require the router to be rebuilt: in that case the reload is rejected
    /// while a task is `Running`, and the engine is replaced only after the new
    /// backends have been constructed
    /// successfully.
    ///
    /// Task-level [`TaskOptions`] always take precedence over the new global
    /// defaults; reloads never modify stored tasks or resume manifests.
    pub async fn reload(&self, config: Config) -> Result<()> {
        let _guard = self.inner.reload_lock.lock().await;
        let previous = self.inner.cells.config();
        if previous.core.state_dir != config.core.state_dir {
            return Err(Error::Config(
                "state_dir cannot change while the runtime is active; create a new runtime"
                    .to_string(),
            ));
        }
        let restart_required = restart_required(&previous, &config);
        let running = self
            .inner
            .store
            .list()
            .await?
            .into_iter()
            .any(|task| task.state == TaskState::Running);
        if restart_required && running {
            return Err(Error::InvalidState(
                "pause running tasks before reloading this configuration".to_string(),
            ));
        }

        // Validate every backend before touching the live cells.
        let validation = default_router(&config)?;
        drop(validation);

        let generation = self.inner.cells.apply(config.clone());
        if restart_required {
            let router = match default_router_with_config(&config, &self.inner.cells) {
                Ok(router) => router,
                Err(error) => {
                    self.inner.cells.apply(previous);
                    return Err(error);
                }
            };
            let mut engine = DownloadEngine::new_with_events(
                Arc::new(router),
                self.inner.store.clone(),
                config.core.clone(),
                self.inner.events.clone(),
            )
            .with_config_cell(self.inner.cells.core().clone());
            {
                let current = self.engine();
                engine.set_telemetry(current.telemetry().clone());
                engine.set_finalizers(current.finalizers().clone());
            }
            *self
                .inner
                .engine
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = Arc::new(engine);
        }
        self.inner
            .events
            .emit(EventKind::ConfigReloaded { generation });
        Ok(())
    }

    /// Applies `config`, waiting for `Running` tasks when a session-level
    /// change requires rebuilding the router.
    ///
    /// Returns an error when `timeout` elapses first.
    pub async fn reload_when_idle(&self, config: Config, timeout: Duration) -> Result<()> {
        let deadline = tokio::time::Instant::now() + timeout;
        loop {
            match self.reload(config.clone()).await {
                Ok(()) => return Ok(()),
                Err(Error::InvalidState(message)) if message.contains("running") => {
                    if tokio::time::Instant::now() >= deadline {
                        return Err(Error::Other(
                            "timed out waiting for running tasks before reloading the configuration"
                                .to_string(),
                        ));
                    }
                    tokio::time::sleep(Duration::from_millis(250)).await;
                }
                Err(error) => return Err(error),
            }
        }
    }
}

fn restart_required(previous: &Config, next: &Config) -> bool {
    previous.hub.use_cache != next.hub.use_cache || previous.hub.xet != next.hub.xet
}

fn build_runtime_engine(
    config: &Config,
    store: Arc<dyn TaskStore>,
    events: EventSink,
    cells: &RuntimeConfig,
) -> Result<DownloadEngine> {
    let router = default_router_with_config(config, cells)?;
    Ok(
        DownloadEngine::new_with_events(Arc::new(router), store, config.core.clone(), events)
            .with_config_cell(cells.core().clone()),
    )
}
