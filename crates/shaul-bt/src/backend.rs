use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use librqbit::file_info::FileInfo;
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, ConnectionOptions, DhtSessionConfig, ListenerOptions, Session,
    SessionOptions, SessionPersistenceConfig, TorrentStatsState,
};
use shaul_core::{
    BackendCapabilities, CoreConfig, DownloadBackend, DownloadOutcome, DownloadRequest, Error,
    EventKind, FileOutcome, ResourceKind, Result,
};
use tokio::sync::OnceCell;

use crate::config::BtConfig;
use crate::resource::{
    BT_PROTOCOL, BitTorrentSource, META_MAGNET, META_TORRENT_PATH, source_from_resource,
};

/// BitTorrent download backend. The librqbit session starts lazily on the
/// first task; completed torrents are paused and never seeded.
#[derive(Clone)]
pub struct BtBackend {
    session: Arc<OnceCell<Arc<Session>>>,
    output_root: PathBuf,
    state_dir: PathBuf,
    options: BtOptions,
}

#[derive(Clone)]
struct BtOptions {
    dht: bool,
    trackers: bool,
    listen: bool,
    persistence: bool,
    peer_limit: Option<usize>,
    initial_peers: Vec<String>,
    download_limit: Option<u64>,
    upload_limit: Option<u64>,
    proxy: Option<String>,
    client_name: String,
}

fn limit_bps(value: Option<u64>) -> Option<NonZeroU32> {
    value.and_then(|value| NonZeroU32::new(value.min(u32::MAX as u64) as u32))
}

impl BtBackend {
    /// Create a backend from shared and BitTorrent-specific configuration.
    ///
    /// Construction does not create directories or validate BT-only settings,
    /// so commands such as `shaul list` have no BT-related side effects.
    pub fn new(core: &CoreConfig, bt: &BtConfig) -> Result<Self> {
        if let Some(proxy) = &bt.proxy
            && !proxy.starts_with("socks5://")
        {
            return Err(Error::Config(
                "BitTorrent proxy must be a socks5:// URL".to_string(),
            ));
        }
        let state_dir = core.state_dir()?.join("bt");
        let output_root = absolute_path(&core.download.dir);
        Ok(Self {
            session: Arc::new(OnceCell::new()),
            output_root,
            state_dir,
            options: BtOptions {
                dht: bt.dht,
                trackers: bt.trackers,
                listen: bt.listen,
                persistence: bt.persistence,
                peer_limit: bt.peer_limit,
                initial_peers: bt.initial_peers.clone(),
                download_limit: bt.download_limit,
                upload_limit: bt.upload_limit,
                proxy: bt.proxy.clone(),
                client_name: format!("shaul/{}", env!("CARGO_PKG_VERSION")),
            },
        })
    }

    async fn session(&self) -> Result<Arc<Session>> {
        let session =
            self.session
                .get_or_try_init(|| async {
                    tokio::fs::create_dir_all(&self.state_dir).await?;
                    tokio::fs::create_dir_all(&self.output_root).await?;
                    let options = SessionOptions {
                        dht: self.options.dht.then(DhtSessionConfig::default),
                        disable_trackers: !self.options.trackers,
                        fastresume: self.options.persistence,
                        persistence: self.options.persistence.then(|| {
                            SessionPersistenceConfig::Json {
                                folder: Some(self.state_dir.clone()),
                            }
                        }),
                        listen: self.options.listen.then(ListenerOptions::default),
                        peer_limit: self.options.peer_limit,
                        ratelimits: LimitsConfig {
                            download_bps: limit_bps(self.options.download_limit),
                            upload_bps: limit_bps(self.options.upload_limit),
                        },
                        connect: self.options.proxy.as_ref().map(|proxy| ConnectionOptions {
                            proxy_url: Some(proxy.clone()),
                            ..ConnectionOptions::default()
                        }),
                        client_name_and_version: Some(self.options.client_name.clone()),
                        ..SessionOptions::default()
                    };
                    Session::new_with_opts(self.output_root.clone(), options)
                        .await
                        .map_err(|error| {
                            Error::Backend(format!("failed to start BitTorrent session: {error:#}"))
                        })
                })
                .await?;
        Ok(session.clone())
    }

    async fn download_inner(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
        if request.options.output.is_some() {
            return Err(Error::Config(
                "--output is not supported for BitTorrent; use --dir".to_string(),
            ));
        }
        let source = source_from_resource(&request.resource)?;
        let add = match source {
            BitTorrentSource::Magnet => {
                let magnet =
                    request.resource.metadata.get(META_MAGNET).ok_or_else(|| {
                        Error::InvalidLink("magnet resource is missing".to_string())
                    })?;
                AddTorrent::from_url(magnet.clone())
            }
            BitTorrentSource::TorrentFile => {
                let path = request
                    .resource
                    .metadata
                    .get(META_TORRENT_PATH)
                    .ok_or_else(|| Error::InvalidLink("torrent path is missing".to_string()))?;
                let bytes = tokio::fs::read(path).await.map_err(|error| {
                    Error::Backend(format!("cannot read torrent file {path}: {error}"))
                })?;
                AddTorrent::from_bytes(bytes)
            }
        };

        let session = self.session().await?;
        let destination = absolute_path(&request.destination);
        tokio::fs::create_dir_all(&destination).await?;
        let initial_peers = self
            .options
            .initial_peers
            .iter()
            .map(|value| {
                value.parse::<SocketAddr>().map_err(|error| {
                    Error::Config(format!("invalid BT initial peer {value}: {error}"))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        // Never replace existing destination files unless the caller asked for
        // it. Resuming relies on librqbit's persisted state; with persistence
        // disabled a restart that finds existing files fails unless --force is
        // passed, which is safer than silently overwriting them.
        let add_options = AddTorrentOptions {
            overwrite: request.options.overwrite,
            output_folder: Some(destination.to_string_lossy().to_string()),
            initial_peers: (!initial_peers.is_empty()).then_some(initial_peers),
            disable_trackers: !self.options.trackers,
            peer_limit: self.options.peer_limit,
            ..AddTorrentOptions::default()
        };
        let response = session
            .add_torrent(add, Some(add_options))
            .await
            .map_err(|error| Error::Backend(format!("failed to add torrent: {error:#}")))?;
        let handle = response
            .into_handle()
            .ok_or_else(|| Error::Backend("torrent was listed but not started".to_string()))?;

        // A previously paused/resumed task may come back as an AlreadyManaged
        // handle in the Paused state. Completed torrents stay paused so they
        // never start seeding.
        let initial_stats = handle.stats();
        if matches!(initial_stats.state, TorrentStatsState::Paused) && !initial_stats.finished {
            session
                .unpause(&handle)
                .await
                .map_err(|error| Error::Backend(format!("failed to resume torrent: {error:#}")))?;
        }

        let include = build_globset(&request.options.include)?;
        let exclude = build_globset(&request.options.exclude)?;
        let mut file_infos: Vec<FileInfo> = Vec::new();
        let mut selected: Option<HashSet<usize>> = None;
        let mut selection_applied = false;
        let mut announced = HashSet::new();
        let mut last_progress: HashMap<usize, u64> = HashMap::new();

        loop {
            if request.cancel.is_cancelled() {
                let _ = session.pause(&handle).await;
                return Err(Error::Cancelled);
            }
            let stats = handle.stats();
            if let Some(error) = stats.error.clone() {
                let _ = session.pause(&handle).await;
                return Err(Error::Backend(error));
            }
            if matches!(stats.state, TorrentStatsState::Error) {
                let _ = session.pause(&handle).await;
                return Err(Error::Backend(
                    "BitTorrent task entered an error state".to_string(),
                ));
            }

            if let Ok(infos) = handle.with_metadata(|metadata| metadata.file_infos.clone()) {
                if file_infos.is_empty() {
                    file_infos = infos;
                    let indices = select_indices(&file_infos, include.as_ref(), exclude.as_ref());
                    if indices.is_empty() {
                        let _ = session.pause(&handle).await;
                        return Err(Error::Backend(
                            "no torrent files matched the include/exclude filters".to_string(),
                        ));
                    }
                    selection_applied = indices.len() == file_infos.len();
                    selected = Some(indices);
                }

                if let Some(indices) = &selected {
                    // librqbit only accepts selection updates once the torrent
                    // is live or paused; metadata can appear while initializing.
                    if !selection_applied
                        && matches!(
                            stats.state,
                            TorrentStatsState::Live | TorrentStatsState::Paused
                        )
                    {
                        session
                            .update_only_files(&handle, indices)
                            .await
                            .map_err(|error| {
                                Error::Backend(format!(
                                    "failed to apply torrent file selection: {error:#}"
                                ))
                            })?;
                        selection_applied = true;
                    }
                    for &index in indices {
                        let info = &file_infos[index];
                        let relative = outcome_relative(
                            &destination,
                            handle.output_folder(),
                            &info.relative_filename,
                        );
                        if announced.insert(index) {
                            request.events.emit(EventKind::FileStarted {
                                task_id: request.task_id,
                                file: relative.clone(),
                                total_bytes: Some(info.len),
                            });
                        }
                        let downloaded = stats.file_progress.get(index).copied().unwrap_or(0);
                        if last_progress.get(&index).copied() != Some(downloaded) {
                            last_progress.insert(index, downloaded);
                            request.events.emit(EventKind::Progress {
                                task_id: request.task_id,
                                file: relative,
                                downloaded_bytes: downloaded,
                                total_bytes: Some(info.len),
                            });
                        }
                    }
                }
            }

            if stats.finished {
                break;
            }

            tokio::select! {
                _ = request.cancel.cancelled() => {
                    let _ = session.pause(&handle).await;
                    return Err(Error::Cancelled);
                }
                _ = tokio::time::sleep(Duration::from_millis(100)) => {}
            }
        }

        // Leech-only: pause immediately after completion so the process does
        // not keep seeding. BitTorrent piece hashes already verified the data.
        let _ = session.pause(&handle).await;

        if file_infos.is_empty() {
            return Err(Error::Backend(
                "BitTorrent task finished without file metadata".to_string(),
            ));
        }
        let indices = selected.unwrap_or_else(|| (0..file_infos.len()).collect());
        let mut outcomes = Vec::with_capacity(indices.len());
        for index in indices {
            let info = &file_infos[index];
            let path = handle.output_folder().join(&info.relative_filename);
            let relative_path = outcome_relative(
                &destination,
                handle.output_folder(),
                &info.relative_filename,
            );
            outcomes.push(FileOutcome::new(path, relative_path, info.len, None, true));
        }
        Ok(DownloadOutcome::Completed(outcomes))
    }
}

#[async_trait]
impl DownloadBackend for BtBackend {
    fn name(&self) -> &'static str {
        "bittorrent"
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::new(false, true, true)
    }

    fn supports(&self, resource: &shaul_core::Resource) -> bool {
        matches!(
            &resource.kind,
            ResourceKind::Custom { protocol } if protocol == BT_PROTOCOL
        )
    }

    #[tracing::instrument(
        name = "shaul.bittorrent.download",
        level = "debug",
        skip(self, request),
        fields(task_id = %request.task_id)
    )]
    async fn download(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
        self.download_inner(request).await
    }
}

fn build_globset(patterns: &[String]) -> Result<Option<GlobSet>> {
    if patterns.is_empty() {
        return Ok(None);
    }
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        builder.add(
            GlobBuilder::new(pattern)
                .literal_separator(true)
                .build()
                .map_err(|error| Error::Config(format!("invalid glob {pattern}: {error}")))?,
        );
    }
    builder
        .build()
        .map(Some)
        .map_err(|error| Error::Config(format!("invalid glob set: {error}")))
}

fn select_indices(
    files: &[FileInfo],
    include: Option<&GlobSet>,
    exclude: Option<&GlobSet>,
) -> HashSet<usize> {
    files
        .iter()
        .enumerate()
        .filter(|(_, file)| {
            let path = file.relative_filename.to_string_lossy().replace('\\', "/");
            include.map(|set| set.is_match(&path)).unwrap_or(true)
                && !exclude.map(|set| set.is_match(&path)).unwrap_or(false)
        })
        .map(|(index, _)| index)
        .collect()
}

fn outcome_relative(destination: &Path, output_folder: &Path, relative: &Path) -> String {
    let full = output_folder.join(relative);
    full.strip_prefix(destination)
        .map(|path| path.to_string_lossy().replace('\\', "/"))
        .unwrap_or_else(|_| relative.to_string_lossy().replace('\\', "/"))
}

fn absolute_path(path: &Path) -> PathBuf {
    if path.is_absolute() {
        path.to_path_buf()
    } else {
        std::env::current_dir()
            .map(|cwd| cwd.join(path))
            .unwrap_or_else(|_| path.to_path_buf())
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn maps_limit_values_and_validates_the_proxy_scheme() {
        assert_eq!(limit_bps(Some(0)), None);
        assert_eq!(limit_bps(Some(10)).map(NonZeroU32::get), Some(10));
        assert_eq!(
            limit_bps(Some(u64::MAX)).map(NonZeroU32::get),
            Some(u32::MAX)
        );

        let base = tempfile::tempdir().unwrap();
        let mut core = CoreConfig::default();
        core.download.dir = base.path().join("downloads");
        core.state_dir = Some(base.path().join("state"));

        let http_proxy = BtConfig::builder().proxy("http://127.0.0.1:8080").build();
        assert!(BtBackend::new(&core, &http_proxy).is_err());

        let socks_proxy = BtConfig::builder()
            .proxy("socks5://127.0.0.1:1080")
            .download_limit(1024)
            .upload_limit(512)
            .build();
        assert!(BtBackend::new(&core, &socks_proxy).is_ok());
    }

    #[test]
    fn construction_does_not_create_directories() {
        let base = tempfile::tempdir().unwrap();
        let mut core = CoreConfig::default();
        core.download.dir = base.path().join("downloads");
        core.state_dir = Some(base.path().join("state"));
        let bt = BtConfig::builder()
            .initial_peers(["not-an-address"])
            .build();

        let backend = BtBackend::new(&core, &bt).unwrap();
        drop(backend);
        assert!(!core.download.dir.exists());
        assert!(!core.state_dir.as_ref().unwrap().join("bt").exists());
    }
}
