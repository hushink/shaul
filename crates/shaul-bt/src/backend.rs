use std::collections::{HashMap, HashSet};
use std::net::SocketAddr;
use std::num::NonZeroU32;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use globset::{GlobBuilder, GlobSet, GlobSetBuilder};
use librqbit::file_info::FileInfo;
use librqbit::limits::LimitsConfig;
use librqbit::{
    AddTorrent, AddTorrentOptions, AddTorrentResponse, ByteBufOwned, ConnectionOptions,
    DhtSessionConfig, ListenerOptions, Session, SessionOptions, SessionPersistenceConfig,
    TorrentStatsState, ValidatedTorrentMetaV1Info,
};
use shaul_core::{
    BackendCapabilities, ConfigCell, CoreConfig, DownloadBackend, DownloadOutcome, DownloadRequest,
    Error, EventKind, FileOutcome, ResourceKind, Result,
};
use tokio::sync::Mutex as AsyncMutex;

use crate::config::BtConfig;
use crate::resource::{
    BT_PROTOCOL, BitTorrentSource, META_MAGNET, META_TORRENT_PATH, source_from_resource,
};

/// BitTorrent download backend. The librqbit session starts lazily on the
/// first task; completed torrents are paused and never seeded.
#[derive(Clone)]
pub struct BtBackend {
    session: Arc<AsyncMutex<SessionSlot>>,
    active: Arc<AtomicUsize>,
    output_root: PathBuf,
    state_dir: PathBuf,
    config: ConfigCell<BtConfig>,
}

struct SessionSlot {
    generation: u64,
    session: Option<Arc<Session>>,
}

struct ActiveGuard {
    active: Arc<AtomicUsize>,
}

impl Drop for ActiveGuard {
    fn drop(&mut self) {
        self.active.fetch_sub(1, Ordering::SeqCst);
    }
}

fn limit_bps(value: Option<u64>) -> Option<NonZeroU32> {
    value.and_then(|value| NonZeroU32::new(value.min(u32::MAX as u64) as u32))
}

fn validate_config(config: &BtConfig) -> Result<()> {
    if let Some(proxy) = &config.proxy
        && !proxy.starts_with("socks5://")
    {
        return Err(Error::Config(
            "BitTorrent proxy must be a socks5:// URL".to_string(),
        ));
    }
    Ok(())
}

impl BtBackend {
    /// Create a backend from shared and BitTorrent-specific configuration.
    ///
    /// Construction does not create directories or validate BT-only settings,
    /// so commands such as `shaul list` have no BT-related side effects.
    pub fn new(core: &CoreConfig, bt: &BtConfig) -> Result<Self> {
        Self::with_config_cells(ConfigCell::new(core.clone()), ConfigCell::new(bt.clone()))
    }

    /// Create a backend that follows `bt` as it is updated at run time.
    ///
    /// Session-level changes are applied lazily: when a download starts and no
    /// other BitTorrent download is active, the old session is stopped and a
    /// new one is built from the current configuration.
    pub fn with_config_cells(
        core: ConfigCell<CoreConfig>,
        config: ConfigCell<BtConfig>,
    ) -> Result<Self> {
        let core_snapshot = core.load();
        let config_snapshot = config.load();
        validate_config(&config_snapshot.value)?;
        let state_dir = core_snapshot.value.state_dir()?.join("bt");
        let output_root = absolute_path(&core_snapshot.value.download.dir);
        Ok(Self {
            session: Arc::new(AsyncMutex::new(SessionSlot {
                generation: 0,
                session: None,
            })),
            active: Arc::new(AtomicUsize::new(0)),
            output_root,
            state_dir,
            config,
        })
    }

    async fn session(&self, generation: u64, config: &BtConfig) -> Result<Arc<Session>> {
        let mut slot = self.session.lock().await;
        if let Some(session) = &slot.session {
            // Never downgrade to an older generation: a task that started
            // before a reload must not replace a session already built from
            // newer settings.
            if slot.generation >= generation {
                return Ok(Arc::clone(session));
            }
            // `active` includes this download. Only restart while no other
            // BitTorrent download can still hold the old session.
            if self.active.load(Ordering::SeqCst) > 1 {
                return Ok(Arc::clone(session));
            }
            if let Some(old) = slot.session.take() {
                old.stop().await;
            }
        }
        tokio::fs::create_dir_all(&self.state_dir).await?;
        tokio::fs::create_dir_all(&self.output_root).await?;
        let options = SessionOptions {
            dht: config.dht.then(DhtSessionConfig::default),
            disable_trackers: !config.trackers,
            fastresume: config.persistence,
            persistence: config.persistence.then(|| SessionPersistenceConfig::Json {
                folder: Some(self.state_dir.clone()),
            }),
            listen: config.listen.then(ListenerOptions::default),
            disable_upload: !config.upload,
            peer_limit: config.peer_limit,
            ratelimits: LimitsConfig {
                download_bps: limit_bps(config.download_limit),
                upload_bps: limit_bps(config.upload_limit),
            },
            connect: config.proxy.as_ref().map(|proxy| ConnectionOptions {
                proxy_url: Some(proxy.clone()),
                ..ConnectionOptions::default()
            }),
            client_name_and_version: Some(format!("shaul/{}", env!("CARGO_PKG_VERSION"))),
            ..SessionOptions::default()
        };
        let session = Session::new_with_opts(self.output_root.clone(), options)
            .await
            .map_err(|error| {
                Error::Backend(format!("failed to start BitTorrent session: {error:#}"))
            })?;
        slot.session = Some(Arc::clone(&session));
        slot.generation = generation;
        Ok(session)
    }

    async fn download_inner(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
        if request.options.output.is_some() {
            return Err(Error::Config(
                "--output is not supported for BitTorrent; use --dir".to_string(),
            ));
        }
        let config = self.config.load();
        self.active.fetch_add(1, Ordering::SeqCst);
        let _active = ActiveGuard {
            active: Arc::clone(&self.active),
        };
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

        let session = self.session(config.generation, &config.value).await?;
        let destination = absolute_path(&request.destination);
        tokio::fs::create_dir_all(&destination).await?;
        let initial_peers = config
            .value
            .initial_peers
            .iter()
            .map(|value| {
                value.parse::<SocketAddr>().map_err(|error| {
                    Error::Config(format!("invalid BT initial peer {value}: {error}"))
                })
            })
            .collect::<Result<Vec<_>>>()?;
        // Resolve metadata first without creating any files. librqbit's path
        // validation only rejects `..` and embedded separators, so a Windows
        // component such as `C:` would otherwise escape the output folder
        // when storage initializes.
        let listed = {
            let list_options = AddTorrentOptions {
                list_only: true,
                output_folder: Some(destination.to_string_lossy().to_string()),
                initial_peers: (!initial_peers.is_empty()).then_some(initial_peers.clone()),
                disable_trackers: !config.value.trackers,
                peer_limit: config.value.peer_limit,
                ..AddTorrentOptions::default()
            };
            let response = session
                .add_torrent(add, Some(list_options))
                .await
                .map_err(|error| {
                    Error::Backend(format!("failed to resolve torrent metadata: {error:#}"))
                })?;
            let AddTorrentResponse::ListOnly(listed) = response else {
                return Err(Error::Backend(
                    "torrent metadata listing did not return a file list".to_string(),
                ));
            };
            validate_torrent_paths(&listed.info)?;
            listed
        };

        // Never replace existing destination files unless the caller asked for
        // it. Resuming relies on librqbit's persisted state; with persistence
        // disabled a restart that finds existing files fails unless --force is
        // passed, which is safer than silently overwriting them.
        let add_options = AddTorrentOptions {
            overwrite: request.options.overwrite,
            output_folder: Some(destination.to_string_lossy().to_string()),
            initial_peers: (!initial_peers.is_empty()).then_some(initial_peers),
            disable_trackers: !config.value.trackers,
            peer_limit: config.value.peer_limit,
            ..AddTorrentOptions::default()
        };
        let response = session
            .add_torrent(
                AddTorrent::from_bytes(listed.torrent_bytes),
                Some(add_options),
            )
            .await
            .map_err(|error| Error::Backend(format!("failed to add torrent: {error:#}")))?;
        let (handle, already_managed) = match response {
            AddTorrentResponse::Added(_, handle) => (handle, false),
            AddTorrentResponse::AlreadyManaged(_, handle) => (handle, true),
            AddTorrentResponse::ListOnly(_) => {
                return Err(Error::Backend(
                    "torrent was listed but not started".to_string(),
                ));
            }
        };
        if already_managed && !same_folder(handle.output_folder(), &destination) {
            return Err(Error::Backend(format!(
                "torrent is already managed with a different output folder ({}); finish or remove \
                 the existing task before downloading it to {}",
                handle.output_folder().display(),
                destination.display()
            )));
        }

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

/// Rejects a single torrent path component that a filesystem could interpret
/// as a path, a device or an alternate data stream.
///
/// librqbit already rejects `..` and embedded separators. These checks close
/// the gaps that are specific to Windows (drive prefixes such as `C:`,
/// alternate data streams, reserved device names and trailing dots/spaces)
/// and reject control characters on every platform.
fn validate_torrent_component(component: &str) -> Result<()> {
    let rejected = |reason: &str| {
        Err(Error::Backend(format!(
            "torrent contains an unsafe file path component {component:?}: {reason}"
        )))
    };
    if component.is_empty() {
        return rejected("empty component");
    }
    if component == "." || component == ".." {
        return rejected("relative path component");
    }
    if let Some(character) = component.chars().find(|character| {
        character.is_control()
            || matches!(
                character,
                '/' | '\\' | ':' | '<' | '>' | '|' | '?' | '*' | '"'
            )
    }) {
        return rejected(&format!("forbidden character {character:?}"));
    }
    if component.ends_with('.') || component.ends_with(' ') {
        return rejected("trailing dot or space");
    }
    let stem = component
        .split('.')
        .next()
        .unwrap_or(component)
        .trim_end_matches(' ')
        .to_ascii_uppercase();
    if is_windows_reserved_name(&stem) {
        return rejected("reserved Windows device name");
    }
    Ok(())
}

fn is_windows_reserved_name(stem: &str) -> bool {
    matches!(stem, "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$")
        || (stem.len() == 4
            && (stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.as_bytes()[3].is_ascii_digit()
            && stem.as_bytes()[3] != b'0')
}

fn validate_torrent_paths(info: &ValidatedTorrentMetaV1Info<ByteBufOwned>) -> Result<()> {
    for file in info.iter_file_details() {
        let mut components = 0_usize;
        for component in file.filename.iter_components() {
            components += 1;
            validate_torrent_component(component.as_ref())?;
        }
        if components == 0 {
            return Err(Error::Backend(
                "torrent contains a file with an empty path".to_string(),
            ));
        }
    }
    Ok(())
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

fn same_folder(left: &Path, right: &Path) -> bool {
    match (std::fs::canonicalize(left), std::fs::canonicalize(right)) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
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
    use async_trait::async_trait;
    use librqbit::{
        ByteBufOwned, TorrentMetaV1File, TorrentMetaV1Info, ValidatedTorrentMetaV1Info,
    };
    use shaul_core::{
        CancellationToken, DownloadRequest, EventSink, Resource, ResumeCheckpoint, TaskOptions,
        TaskResume,
    };
    use std::collections::BTreeMap;

    struct NoopCheckpoint;

    #[async_trait]
    impl ResumeCheckpoint for NoopCheckpoint {
        async fn save(&self, _resume: &TaskResume) -> shaul_core::Result<()> {
            Ok(())
        }
    }

    fn torrent_info(components: &[&str]) -> ValidatedTorrentMetaV1Info<ByteBufOwned> {
        TorrentMetaV1Info {
            name: Some(ByteBufOwned::from(b"test".as_slice())),
            pieces: ByteBufOwned::from(vec![0_u8; 20]),
            piece_length: 16_384,
            length: None,
            attr: None,
            sha1: None,
            symlink_path: None,
            md5sum: None,
            files: Some(vec![TorrentMetaV1File {
                length: 1,
                path: components
                    .iter()
                    .map(|component| ByteBufOwned::from(component.as_bytes()))
                    .collect(),
                attr: None,
                sha1: None,
                symlink_path: None,
            }]),
            private: false,
        }
        .validate()
        .unwrap()
    }

    fn malicious_torrent_bytes() -> Vec<u8> {
        let mut info = Vec::new();
        info.extend_from_slice(b"d5:filesl");
        info.extend_from_slice(b"d6:lengthi1e");
        info.extend_from_slice(b"4:pathl8:bad<namee");
        info.extend_from_slice(b"e");
        info.extend_from_slice(b"e");
        info.extend_from_slice(b"4:name4:test");
        info.extend_from_slice(b"12:piece lengthi16384e");
        info.extend_from_slice(b"6:pieces20:");
        info.extend_from_slice(&[0_u8; 20]);
        info.extend_from_slice(b"e");
        let mut torrent = Vec::new();
        torrent.extend_from_slice(b"d4:info");
        torrent.extend_from_slice(&info);
        torrent.extend_from_slice(b"e");
        torrent
    }

    #[test]
    fn rejects_components_that_windows_could_interpret_as_paths_or_devices() {
        for component in [
            "",
            ".",
            "..",
            "C:",
            "C:evil",
            "evil:stream",
            "bad<name",
            "bad>name",
            "bad|name",
            "bad?name",
            "bad*name",
            "bad\"name",
            "bad/name",
            "bad\\name",
            "line\nbreak",
            "CON",
            "con.txt",
            "NUL",
            "Com1.log",
            "LPT9",
            "name.",
            "name ",
            "CONIN$",
            "CONOUT$",
        ] {
            assert!(
                validate_torrent_component(component).is_err(),
                "component {component:?} should be rejected"
            );
        }
        for component in ["file.bin", "Season 1", "日本語.mkv", ".hidden", "a-b_c"] {
            assert!(
                validate_torrent_component(component).is_ok(),
                "component {component:?} should be accepted"
            );
        }
    }

    #[test]
    fn rejects_torrent_metadata_with_an_unsafe_file_path() {
        assert!(validate_torrent_paths(&torrent_info(&["Season 1", "episode.mkv"])).is_ok());
        let error = validate_torrent_paths(&torrent_info(&["bad<name"])).unwrap_err();
        assert!(
            error.to_string().contains("unsafe"),
            "unexpected error: {error}"
        );
        let error = validate_torrent_paths(&torrent_info(&["C:", "evil.bin"])).unwrap_err();
        assert!(
            error.to_string().contains("unsafe"),
            "unexpected error: {error}"
        );
    }

    #[tokio::test]
    async fn refuses_to_add_a_torrent_with_an_unsafe_file_path() {
        let base = tempfile::tempdir().unwrap();
        let mut core = CoreConfig::default();
        core.download.dir = base.path().join("downloads");
        core.state_dir = Some(base.path().join("state"));
        let bt = BtConfig::builder()
            .dht(false)
            .trackers(false)
            .listen(false)
            .persistence(false)
            .build();
        let backend = BtBackend::new(&core, &bt).unwrap();
        let torrent_path = base.path().join("evil.torrent");
        std::fs::write(&torrent_path, malicious_torrent_bytes()).unwrap();

        let destination = base.path().join("downloads");
        let options = core.resolve(&destination, &TaskOptions::default()).unwrap();
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: BT_PROTOCOL.to_string(),
            },
            name: "evil".to_string(),
            files: Vec::new(),
            request: Default::default(),
            checksum: None,
            revision: None,
            metadata: BTreeMap::from([(
                META_TORRENT_PATH.to_string(),
                torrent_path.to_string_lossy().to_string(),
            )]),
        };
        let error = backend
            .download(DownloadRequest {
                task_id: shaul_core::TaskId::new_v4(),
                resource,
                destination,
                options,
                resume: None,
                cancel: CancellationToken::new(),
                events: EventSink::default(),
                checkpoint: Arc::new(NoopCheckpoint),
            })
            .await
            .unwrap_err();
        assert!(
            error.to_string().contains("unsafe"),
            "unexpected error: {error}"
        );
    }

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

    #[tokio::test]
    async fn restarts_an_idle_session_when_bt_config_changes() {
        let base = tempfile::tempdir().unwrap();
        let mut core = CoreConfig::default();
        core.download.dir = base.path().join("downloads");
        core.state_dir = Some(base.path().join("state"));
        let idle = || {
            BtConfig::builder()
                .dht(false)
                .trackers(false)
                .listen(false)
                .persistence(false)
                .build()
        };
        let bt = ConfigCell::new(idle());
        let backend = BtBackend::with_config_cells(ConfigCell::new(core), bt.clone()).unwrap();

        let first = backend.session(0, &bt.load().value).await.unwrap();
        bt.store(
            1,
            BtConfig::builder()
                .dht(false)
                .trackers(false)
                .listen(false)
                .persistence(false)
                .peer_limit(3)
                .build(),
        );
        let second = backend.session(1, &bt.load().value).await.unwrap();

        assert!(
            !Arc::ptr_eq(&first, &second),
            "an idle session must be restarted for new BT settings"
        );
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
