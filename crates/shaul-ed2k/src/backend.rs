//! ED2K download backend for shaul.

use std::collections::{HashMap, HashSet, VecDeque};
use std::net::{SocketAddr, SocketAddrV4, SocketAddrV6};
use std::path::{Path, PathBuf};
use std::str::FromStr;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex as StdMutex};
use std::time::Duration;

use async_trait::async_trait;
use shaul_core::rate::{RateLimiter, RateLimiters};
use shaul_core::{
    BackendCapabilities, CancellationToken, ConfigCell, ConfigSnapshot, DownloadBackend,
    DownloadOutcome, DownloadRequest, Error, EventKind, FileOutcome, ResolvedOptions, Resource,
    ResourceKind, Result, TaskControl, TaskId, validate_relative_path,
};
use shaul_http::segment::{
    apply_conflict_policy, create_dir_all, ensure_parent, relative_path, remove_dir_all_if_exists,
};
use tokio::io::{AsyncReadExt, AsyncSeekExt, AsyncWriteExt};
use tokio::sync::Semaphore;

use crate::callback::CallbackListener;
use crate::config::Ed2kConfig;
use crate::hash::{BLOCK_SIZE, Ed2kHash, PART_SIZE, hash_file, md4_bytes, part_count};
use crate::kad::{KadClient, read_nodes_dat};
use crate::link::PROTOCOL;
use crate::metadata::{Ed2kMetadata, parse_metadata};
use crate::peer::{PeerSession, PeerSessionConfig, SourceSink};
use crate::protocol::{AichAnswerParse, FileIdentifier, LOW_ID_LIMIT};
use crate::server::{CallbackOutcome, ServerSession, ServerSessionConfig, random_user_hash};
use crate::server_met::read_server_met_details;
use crate::udp::query_sources_udp;

/// Maximum time spent waiting in a peer's upload queue.
const QUEUE_TIMEOUT_SECS: u64 = 300;

/// How long to wait for an immediate `OP_CALLBACKFAIL` before assuming the
/// server forwarded the request.
const CALLBACK_FAIL_WAIT_SECS: u64 = 1;

/// Time to wait for a server's UDP source reply.
const UDP_SOURCE_TIMEOUT_SECS: u64 = 3;

/// Time allowed for a peer to answer an AICH hash-set request before falling
/// back to the legacy MD4 hash set.
const AICH_HASHSET_TIMEOUT_SECS: u64 = 5;

/// Upper bound on dialable ED2K sources tracked for one download, including
/// sources discovered through source exchange.
const MAX_ED2K_SOURCES: usize = 512;

/// Upper bound on LowID callback sources tracked for one download.
const MAX_ED2K_LOW_SOURCES: usize = 512;

#[cfg(test)]
use crate::protocol::{SourceExchangeAnswer, SourceExchangeEntry};

/// A directly dialable peer, optionally with the SX2 data needed to obfuscate.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct DirectSource {
    address: SocketAddr,
    user_hash: Option<[u8; 16]>,
    crypt_options: Option<u8>,
}

impl DirectSource {
    fn plain(address: SocketAddr) -> Self {
        Self {
            address,
            user_hash: None,
            crypt_options: None,
        }
    }
}

/// A configured server with its optional TCP obfuscation port.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct ConfiguredServer {
    address: SocketAddr,
    obfuscation_port: Option<u16>,
}

/// A LowID source that can only be reached through a server callback.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Hash)]
struct LowIdSource {
    client_id: u32,
    server: SocketAddr,
}

impl LowIdSource {
    fn label(&self) -> String {
        format!("low ID {:08X} via {}", self.client_id, self.server)
    }
}

/// Download-only ED2K backend.
pub struct Ed2kBackend {
    config: ConfigCell<Ed2kConfig>,
    user_hash: [u8; 16],
    peer_slots: Arc<Semaphore>,
    rates: Arc<Ed2kRates>,
}

/// GCRA layers shared by every ED2K transfer this backend starts.
///
/// The global limiter aggregates across tasks; the task limiter is shared by
/// every peer of one task and reads the live [`TaskControl`] rate.
#[derive(Default)]
struct Ed2kRates {
    global: StdMutex<HashMap<u64, Arc<RateLimiter>>>,
    tasks: StdMutex<HashMap<TaskId, (u64, Arc<RateLimiter>)>>,
}

impl Ed2kRates {
    fn limiters(
        &self,
        global_rate: Option<u64>,
        task_id: TaskId,
        control: Option<&TaskControl>,
        task_rate: Option<u64>,
    ) -> RateLimiters {
        let global = global_rate.filter(|rate| *rate > 0).map(|rate| {
            let mut global = self
                .global
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            global
                .entry(rate)
                .or_insert_with(|| Arc::new(RateLimiter::new(rate)))
                .clone()
        });
        let task = match control {
            Some(control) => {
                let mut tasks = self
                    .tasks
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                Some(match tasks.get(&task_id) {
                    Some((0, limiter)) => limiter.clone(),
                    _ => {
                        let limiter = Arc::new(RateLimiter::shared(control.rate_limit_shared()));
                        tasks.insert(task_id, (0, limiter.clone()));
                        limiter
                    }
                })
            }
            None => task_rate.filter(|rate| *rate > 0).map(|rate| {
                let mut tasks = self
                    .tasks
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if let Some((existing, limiter)) = tasks.get(&task_id)
                    && *existing == rate
                {
                    return limiter.clone();
                }
                let limiter = Arc::new(RateLimiter::new(rate));
                tasks.insert(task_id, (rate, limiter.clone()));
                limiter
            }),
        };
        RateLimiters::new(global, None, task)
    }
}

impl Ed2kBackend {
    /// Creates a backend from the global shaul configuration.
    pub fn new(config: &Ed2kConfig) -> Self {
        Self::with_config_cell(ConfigCell::new(config.clone()))
    }

    /// Creates a backend that follows `config` as it is updated at run time.
    pub fn with_config_cell(config: ConfigCell<Ed2kConfig>) -> Self {
        let peer_limit = config.load().value.peer_limit.unwrap_or(8).max(1);
        Self {
            config,
            user_hash: random_user_hash(),
            peer_slots: Arc::new(Semaphore::new(peer_limit)),
            rates: Arc::new(Ed2kRates::default()),
        }
    }

    fn config(&self) -> Arc<ConfigSnapshot<Ed2kConfig>> {
        self.config.load()
    }

    fn peer_limit(&self) -> usize {
        self.config().value.peer_limit.unwrap_or(8).max(1)
    }

    fn client_name(&self) -> String {
        self.config()
            .value
            .client_name
            .clone()
            .unwrap_or_else(|| format!("shaul/{}", env!("CARGO_PKG_VERSION")))
    }

    fn server_config(&self, tcp_port: u16) -> ServerSessionConfig {
        let config = self.config();
        ServerSessionConfig {
            user_hash: self.user_hash,
            client_id: 0,
            tcp_port,
            client_name: self.client_name(),
            connect_timeout: Duration::from_secs(config.value.connect_timeout_secs.max(1)),
            io_timeout: Duration::from_secs(config.value.io_timeout_secs.max(1)),
        }
    }

    fn peer_config(&self, client_id: u32, tcp_port: u16) -> PeerSessionConfig {
        let config = self.config();
        PeerSessionConfig {
            user_hash: self.user_hash,
            client_id,
            tcp_port,
            client_name: self.client_name(),
            connect_timeout: Duration::from_secs(config.value.connect_timeout_secs.max(1)),
            io_timeout: Duration::from_secs(config.value.io_timeout_secs.max(1)),
            queue_timeout: Duration::from_secs(QUEUE_TIMEOUT_SECS),
        }
    }

    /// Returns the peer's user hash when this source advertises CryptLayer
    /// support and obfuscation is enabled.
    fn obfuscation_hash(&self, source: &DirectSource) -> Option<[u8; 16]> {
        if !self.config().value.obfuscation {
            return None;
        }
        let hash = source.user_hash?;
        let options = source.crypt_options?;
        (options & 0x01 != 0).then_some(hash)
    }

    fn configured_servers(&self) -> Vec<ConfiguredServer> {
        let config = self.config();
        let mut servers = Vec::new();
        let mut seen = HashMap::new();
        for raw in &config.value.servers {
            match SocketAddr::from_str(raw.trim()) {
                Ok(address) => {
                    if let std::collections::hash_map::Entry::Vacant(slot) = seen.entry(address) {
                        slot.insert(servers.len());
                        servers.push(ConfiguredServer {
                            address,
                            obfuscation_port: None,
                        });
                    }
                }
                Err(_) => tracing::warn!(
                    server = %raw,
                    "ignoring ED2K server address that is not an IPv4 host:port"
                ),
            }
        }
        if let Some(path) = &config.value.server_list {
            match read_server_met_details(path) {
                Ok(entries) => {
                    for details in entries {
                        let address: SocketAddr = details.entry.address.into();
                        if let Some(index) = seen.get(&address).copied() {
                            if servers[index].obfuscation_port.is_none() {
                                servers[index].obfuscation_port = details.obfuscation_port;
                            }
                        } else {
                            seen.insert(address, servers.len());
                            servers.push(ConfiguredServer {
                                address,
                                obfuscation_port: details.obfuscation_port,
                            });
                        }
                    }
                }
                Err(error) => tracing::warn!(
                    path = %path.display(),
                    %error,
                    "could not read ED2K server list"
                ),
            }
        }
        servers
    }

    /// Whether Kad would be consulted for sources.
    fn kad_configured(&self) -> bool {
        let config = self.config();
        config.value.kad
            && (config.value.kad_nodes.is_some() || !config.value.kad_bootstrap.is_empty())
    }

    /// Looks `metadata` up in the Kad DHT and appends any sources found.
    async fn collect_kad_sources(
        &self,
        metadata: &Ed2kMetadata,
        sources: &mut Vec<DirectSource>,
        seen: &mut HashSet<SocketAddr>,
    ) {
        if !self.kad_configured() {
            return;
        }
        let config = self.config();
        let timeout = Duration::from_secs(config.value.kad_timeout_secs.max(1));
        let mut client = match KadClient::bind(timeout).await {
            Ok(client) => client,
            Err(error) => {
                tracing::warn!(%error, "could not open a Kad UDP socket");
                return;
            }
        };
        if let Some(path) = &config.value.kad_nodes {
            match read_nodes_dat(path) {
                Ok(contacts) => client.add_contacts(contacts),
                Err(error) => tracing::warn!(
                    path = %path.display(),
                    %error,
                    "could not read ED2K Kad nodes.dat"
                ),
            }
        }

        let mut seeds = Vec::new();
        let mut seen_seeds = HashSet::new();
        for raw in &config.value.kad_bootstrap {
            match SocketAddrV4::from_str(raw.trim()) {
                Ok(address) => {
                    if seen_seeds.insert(address) {
                        seeds.push(address);
                    }
                }
                Err(_) => tracing::warn!(
                    seed = %raw,
                    "ignoring Kad bootstrap address that is not an IPv4 host:port"
                ),
            }
        }
        if seeds.is_empty() {
            let contacts: Vec<_> = client.contacts().iter().take(8).copied().collect();
            if let Err(error) = client.bootstrap_contacts(&contacts).await {
                tracing::warn!(%error, "ED2K Kad bootstrap failed");
            }
        } else if let Err(error) = client.bootstrap(&seeds).await {
            tracing::warn!(%error, "ED2K Kad bootstrap failed");
        }
        if client.contacts().is_empty() {
            return;
        }

        match client
            .find_sources(*metadata.hash.as_bytes(), metadata.size)
            .await
        {
            Ok(found) => {
                for source in found {
                    if sources.len() >= MAX_ED2K_SOURCES {
                        break;
                    }
                    let address: SocketAddr = source.tcp_addr().into();
                    if address.port() != 0 && seen.insert(address) {
                        sources.push(DirectSource::plain(address));
                    }
                }
            }
            Err(error) => tracing::warn!(%error, "ED2K Kad source lookup failed"),
        }
    }

    async fn collect_sources(
        &self,
        metadata: &Ed2kMetadata,
        options: &ResolvedOptions,
        cancel: &CancellationToken,
    ) -> Result<(Vec<DirectSource>, Vec<LowIdSource>)> {
        let mut sources = Vec::new();
        let mut low_sources = Vec::new();
        let mut seen = HashSet::new();
        let mut seen_low = HashSet::new();
        for source in &metadata.sources {
            if sources.len() >= MAX_ED2K_SOURCES {
                break;
            }
            if seen.insert(*source) {
                sources.push(DirectSource::plain(*source));
            }
        }

        let servers = self.configured_servers();
        let had_servers = !servers.is_empty();
        // Servers hold different source lists, and a sparse file may have only
        // a few (or only unusable) sources on the first server that answers.
        // Keep asking until there are enough sources to fill the workers.
        let source_target = self.peer_limit();
        for server in servers {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            match self
                .query_server(server.address, server.obfuscation_port, metadata, options)
                .await
            {
                Ok((found, low)) => {
                    for source in found {
                        if sources.len() >= MAX_ED2K_SOURCES {
                            break;
                        }
                        if seen.insert(source.address) {
                            sources.push(source);
                        }
                    }
                    for source in low {
                        if low_sources.len() >= MAX_ED2K_LOW_SOURCES {
                            break;
                        }
                        if seen_low.insert(source) {
                            low_sources.push(source);
                        }
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        server = %server.address,
                        %error,
                        "ED2K server query failed"
                    )
                }
            }
            if self.config().value.udp_source_query {
                match query_sources_udp(
                    server.address,
                    *metadata.hash.as_bytes(),
                    metadata.size,
                    Duration::from_secs(UDP_SOURCE_TIMEOUT_SECS),
                )
                .await
                {
                    Ok(entries) => {
                        for entry in entries {
                            if let Some(address) = entry.socket_addr() {
                                if sources.len() >= MAX_ED2K_SOURCES {
                                    break;
                                }
                                let address: SocketAddr = address.into();
                                if address.port() != 0 && seen.insert(address) {
                                    sources.push(DirectSource::plain(address));
                                }
                                continue;
                            }
                            if low_sources.len() >= MAX_ED2K_LOW_SOURCES {
                                break;
                            }
                            let low = LowIdSource {
                                client_id: entry.client_id,
                                server: server.address,
                            };
                            if seen_low.insert(low) {
                                low_sources.push(low);
                            }
                        }
                    }
                    Err(error) => {
                        tracing::debug!(
                            server = %server.address,
                            %error,
                            "ED2K server UDP source query failed"
                        );
                    }
                }
            }
            if sources.len() + low_sources.len() >= source_target {
                break;
            }
        }

        let kad_configured = self.kad_configured();
        if kad_configured && sources.len() + low_sources.len() < source_target {
            if cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            self.collect_kad_sources(metadata, &mut sources, &mut seen)
                .await;
        }

        let had_low_ids = !low_sources.is_empty();
        if !self.config().value.callback {
            low_sources.clear();
        }
        if sources.is_empty() && low_sources.is_empty() {
            return Err(if had_servers || kad_configured {
                if had_low_ids {
                    Error::Backend("ED2K sources are LowID and callbacks are disabled".to_string())
                } else {
                    Error::Backend("no ED2K sources found".to_string())
                }
            } else {
                Error::Config("no ED2K servers configured".to_string())
            });
        }
        Ok((sources, low_sources))
    }

    async fn query_server(
        &self,
        server: SocketAddr,
        obfuscation_port: Option<u16>,
        metadata: &Ed2kMetadata,
        options: &ResolvedOptions,
    ) -> Result<(Vec<DirectSource>, Vec<LowIdSource>)> {
        let obfuscated = self.config().value.server_obfuscation && obfuscation_port.is_some();
        let mut session = if obfuscated {
            let connect_address =
                with_port(server, obfuscation_port.expect("checked obfuscation port"));
            tracing::debug!(%server, %connect_address, "connecting to the ED2K server obfuscation port");
            ServerSession::connect_with_proxy_obfuscated(
                connect_address,
                self.server_config(0),
                options.proxy.as_ref(),
                &options.no_proxy,
            )
            .await
        } else {
            ServerSession::connect_with_proxy(
                server,
                self.server_config(0),
                options.proxy.as_ref(),
                &options.no_proxy,
            )
            .await
        }
        .map_err(|error| backend_error(format!("server {server}: {error}")))?;
        session
            .login()
            .await
            .map_err(|error| backend_error(format!("server {server}: {error}")))?;
        let entries = session
            .query_sources(*metadata.hash.as_bytes(), metadata.size)
            .await
            .map_err(|error| backend_error(format!("server {server}: {error}")))?;
        let mut direct = Vec::new();
        let mut low = Vec::new();
        for entry in entries {
            if let Some(address) = entry.socket_addr() {
                if address.port() != 0 && direct.len() < MAX_ED2K_SOURCES {
                    direct.push(DirectSource::plain(address.into()));
                }
            } else if low.len() < MAX_ED2K_LOW_SOURCES {
                low.push(LowIdSource {
                    client_id: entry.client_id,
                    server,
                });
            }
        }
        Ok((direct, low))
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_from_peer(
        &self,
        source: DirectSource,
        metadata: &Ed2kMetadata,
        request: &DownloadRequest,
        temp_file: &Path,
        relative: &str,
        reuse_existing: bool,
        part_indices: Option<&[usize]>,
        shared_progress: Option<&AtomicU64>,
        limiter: &RateLimiters,
        source_sink: &SourceSink,
    ) -> Result<()> {
        let _permit = self
            .peer_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| backend_error("ED2K peer limiter is closed".to_string()))?;
        let address = source.address;
        let mut session = PeerSession::connect_with_proxy(
            address,
            self.peer_config(0, 0),
            request.options.proxy.as_ref(),
            &request.options.no_proxy,
        )
        .await
        .map_err(|error| backend_error(format!("peer {address}: {error}")))?;
        if let Some(hash) = self.obfuscation_hash(&source) {
            session
                .enable_obfuscation(hash)
                .await
                .map_err(|error| backend_error(format!("peer {address}: {error}")))?;
        }
        session.enable_source_exchange(*metadata.hash.as_bytes(), source_sink.clone());
        session
            .handshake()
            .await
            .map_err(|error| backend_error(format!("peer {address}: {error}")))?;
        session
            .wait_for_upload_slot(*metadata.hash.as_bytes())
            .await
            .map_err(|error| backend_error(format!("peer {address}: {error}")))?;
        self.download_from_session(
            &mut session,
            &address.to_string(),
            metadata,
            request,
            temp_file,
            relative,
            reuse_existing,
            part_indices,
            shared_progress,
            limiter,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_from_session(
        &self,
        session: &mut PeerSession,
        source: &str,
        metadata: &Ed2kMetadata,
        request: &DownloadRequest,
        temp_file: &Path,
        relative: &str,
        reuse_existing: bool,
        part_indices: Option<&[usize]>,
        shared_progress: Option<&AtomicU64>,
        limiter: &RateLimiters,
    ) -> Result<()> {
        let expected_aich_parts = if metadata.size <= PART_SIZE {
            0
        } else {
            metadata.size.div_ceil(PART_SIZE)
        };
        let mut md4_hashes = if metadata.part_hashes.is_empty() {
            None
        } else {
            Some(metadata.part_hashes.clone())
        };
        let mut aich_part_hashes = None;

        if self.config().value.verify_aich
            && let Some(root) = metadata.aich
        {
            let identifier = FileIdentifier {
                hash: *metadata.hash.as_bytes(),
                size: Some(metadata.size),
                aich: Some(*root.as_bytes()),
            };
            let attempt = tokio::time::timeout(
                Duration::from_secs(AICH_HASHSET_TIMEOUT_SECS),
                session.fetch_hashset2(&identifier, 0x03),
            )
            .await;
            match attempt {
                Ok(Ok(answer)) => {
                    if let Some(aich) = &answer.aich {
                        let count_ok = aich.part_hashes.len() as u64 == expected_aich_parts;
                        let root_ok = aich.master == *root.as_bytes();
                        let parts_ok = expected_aich_parts == 0
                            || (count_ok
                                && crate::aich::verify_part_hashes(
                                    &aich.part_hashes,
                                    root.as_bytes(),
                                ));
                        if root_ok && count_ok && parts_ok {
                            if expected_aich_parts > 0 {
                                aich_part_hashes = Some(aich.part_hashes.clone());
                            }
                        } else {
                            tracing::warn!(
                                %source,
                                "peer AICH hash set does not match the link root"
                            );
                        }
                    }
                    if md4_hashes.is_none()
                        && let Some(md4) = answer.md4
                    {
                        md4_hashes = Some(normalize_hashset(md4.hashes, metadata.size)?);
                    }
                }
                Ok(Err(error)) => {
                    tracing::warn!(%source, %error, "peer did not provide an AICH hash set");
                }
                Err(_) => {
                    tracing::warn!(%source, "peer did not answer the AICH hash-set request");
                }
            }
        }

        let part_hashes = match md4_hashes {
            Some(hashes) => hashes,
            None => {
                let hashes = session
                    .fetch_hashset(*metadata.hash.as_bytes())
                    .await
                    .map_err(|error| backend_error(format!("peer {source}: {error}")))?;
                normalize_hashset(hashes, metadata.size)?
            }
        };
        let aich_flags = aich_part_hashes
            .as_ref()
            .map(|_| crate::aich::part_left_flags(metadata.size));

        let mut file = tokio::fs::OpenOptions::new()
            .read(true)
            .write(true)
            .create(true)
            .truncate(false)
            .open(temp_file)
            .await?;
        file.set_len(metadata.size).await?;
        let mut local_progress = 0_u64;
        let mut add_progress = |bytes: u64| -> u64 {
            match shared_progress {
                Some(shared) => shared.fetch_add(bytes, Ordering::Relaxed) + bytes,
                None => {
                    local_progress += bytes;
                    local_progress
                }
            }
        };
        let indices: Vec<usize> = match part_indices {
            Some(indices) => indices.to_vec(),
            None => (0..part_hashes.len()).collect(),
        };
        for index in indices {
            let expected = &part_hashes[index];
            let part_start = index as u64 * PART_SIZE;
            let part_end = (part_start + PART_SIZE).min(metadata.size);
            let part_length = (part_end - part_start) as usize;
            let aich_expected = aich_part_hashes
                .as_ref()
                .and_then(|parts| parts.get(index))
                .copied();
            // The AICH part set has no entry for the empty trailing part that
            // the Red MD4 hash set adds to exact-multiple files.
            let is_left = aich_flags
                .as_ref()
                .and_then(|flags| flags.get(index))
                .copied();

            if reuse_existing {
                let mut existing = vec![0_u8; part_length];
                file.seek(std::io::SeekFrom::Start(part_start)).await?;
                file.read_exact(&mut existing).await?;
                if part_is_valid(&existing, expected, aich_expected.as_ref(), is_left) {
                    let progress = add_progress(part_length as u64);
                    request.events.emit(EventKind::Progress {
                        task_id: request.task_id,
                        file: relative.to_string(),
                        downloaded_bytes: progress,
                        total_bytes: Some(metadata.size),
                    });
                    continue;
                }
            }

            let mut part = Vec::with_capacity(part_length);
            let mut block_start = part_start;
            while block_start < part_end {
                if request.cancel.is_cancelled() {
                    return Err(Error::Cancelled);
                }
                let block_end = (block_start + BLOCK_SIZE).min(part_end);
                let data = session
                    .download_range(*metadata.hash.as_bytes(), block_start, block_end)
                    .await
                    .map_err(|error| backend_error(format!("peer {source}: {error}")))?;
                limiter.throttle(data.len() as u64, &request.cancel).await?;
                if data.len() as u64 != block_end - block_start {
                    return Err(backend_error(format!("peer {source}: short ED2K block")));
                }
                file.seek(std::io::SeekFrom::Start(block_start)).await?;
                file.write_all(&data).await?;
                part.extend_from_slice(&data);
                let progress = add_progress(data.len() as u64);
                request.events.emit(EventKind::Progress {
                    task_id: request.task_id,
                    file: relative.to_string(),
                    downloaded_bytes: progress,
                    total_bytes: Some(metadata.size),
                });
                block_start = block_end;
            }

            if !part_is_valid(&part, expected, aich_expected.as_ref(), is_left) {
                let repaired = match (aich_expected, is_left) {
                    (Some(expected_aich), Some(is_left)) if part_length as u64 > BLOCK_SIZE => {
                        self.repair_part(
                            session,
                            source,
                            metadata,
                            &mut file,
                            part_start,
                            index,
                            &mut part,
                            expected_aich,
                            is_left,
                        )
                        .await?
                    }
                    _ => false,
                };
                if !repaired || !part_is_valid(&part, expected, aich_expected.as_ref(), is_left) {
                    return Err(backend_error(format!(
                        "peer {source}: ED2K part {index} hash mismatch"
                    )));
                }
            }
        }
        file.flush().await?;
        file.sync_all().await?;
        Ok(())
    }

    /// Asks the LowID peer's server to call it back, then downloads from the
    /// inbound connection.
    #[allow(clippy::too_many_arguments)]
    async fn download_from_callback(
        &self,
        low: LowIdSource,
        metadata: &Ed2kMetadata,
        request: &DownloadRequest,
        temp_file: &Path,
        relative: &str,
        reuse_existing: bool,
        limiter: &RateLimiters,
        source_sink: &SourceSink,
    ) -> Result<()> {
        let _permit = self
            .peer_slots
            .clone()
            .acquire_owned()
            .await
            .map_err(|_| backend_error("ED2K peer limiter is closed".to_string()))?;
        let label = low.label();
        let listener = CallbackListener::bind(self.config().value.listen_port)
            .await
            .map_err(|error| backend_error(format!("{label}: {error}")))?;
        let listen_port = listener.port();
        let mut server = ServerSession::connect_with_proxy(
            low.server,
            self.server_config(listen_port),
            request.options.proxy.as_ref(),
            &request.options.no_proxy,
        )
        .await
        .map_err(|error| backend_error(format!("{label}: {error}")))?;
        let login = server
            .login()
            .await
            .map_err(|error| backend_error(format!("{label}: {error}")))?;
        if login.client_id < LOW_ID_LIMIT {
            return Err(backend_error(format!(
                "{label}: server assigned LowID {:08X}, so it cannot reach our callback port",
                login.client_id
            )));
        }
        match server
            .request_callback(low.client_id, Duration::from_secs(CALLBACK_FAIL_WAIT_SECS))
            .await
            .map_err(|error| backend_error(format!("{label}: {error}")))?
        {
            CallbackOutcome::Failed => {
                return Err(backend_error(format!("{label}: server callback failed")));
            }
            CallbackOutcome::Forwarded => {}
        }
        drop(server);

        let wait = Duration::from_secs(self.config().value.callback_timeout_secs.max(1));
        let mut session = listener
            .accept_matching(
                low.client_id,
                wait,
                self.peer_config(login.client_id, listen_port),
            )
            .await
            .map_err(|error| backend_error(format!("{label}: {error}")))?;
        session.enable_source_exchange(*metadata.hash.as_bytes(), source_sink.clone());
        session
            .wait_for_upload_slot(*metadata.hash.as_bytes())
            .await
            .map_err(|error| backend_error(format!("{label}: {error}")))?;
        self.download_from_session(
            &mut session,
            &label,
            metadata,
            request,
            temp_file,
            relative,
            reuse_existing,
            None,
            None,
            limiter,
        )
        .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn repair_part(
        &self,
        session: &mut PeerSession,
        source: &str,
        metadata: &Ed2kMetadata,
        file: &mut tokio::fs::File,
        part_start: u64,
        part_index: usize,
        part: &mut [u8],
        expected_aich: [u8; 20],
        is_left: bool,
    ) -> Result<bool> {
        let Some(master) = metadata.aich else {
            return Ok(false);
        };
        let parsed = session
            .request_aich_recovery(
                *metadata.hash.as_bytes(),
                part_index as u16,
                *master.as_bytes(),
                metadata.size > 4_290_048_000,
            )
            .await
            .map_err(|error| backend_error(format!("peer {source}: AICH recovery: {error}")))?;
        let AichAnswerParse::Success(answer) = parsed else {
            return Ok(false);
        };
        if answer.hash != *metadata.hash.as_bytes()
            || answer.part != part_index as u16
            || answer.master != *master.as_bytes()
        {
            return Ok(false);
        }

        let block_count = part.len().div_ceil(BLOCK_SIZE as usize);
        if answer.recovery.len() < block_count {
            return Ok(false);
        }
        let block_hashes: Vec<[u8; 20]> = answer.recovery[answer.recovery.len() - block_count..]
            .iter()
            .map(|entry| entry.hash)
            .collect();
        if crate::aich::part_hash_from_block_hashes(&block_hashes, is_left) != expected_aich {
            return Ok(false);
        }

        let our_blocks = crate::aich::block_hashes(part);
        let mut repaired = false;
        for (block_index, expected_block) in block_hashes.iter().enumerate() {
            if our_blocks[block_index] == *expected_block {
                continue;
            }
            let block_start = block_index as u64 * BLOCK_SIZE;
            let block_end = (block_start + BLOCK_SIZE).min(part.len() as u64);
            let data = session
                .download_range(
                    *metadata.hash.as_bytes(),
                    part_start + block_start,
                    part_start + block_end,
                )
                .await
                .map_err(|error| {
                    backend_error(format!("peer {source}: AICH block repair: {error}"))
                })?;
            if data.len() as u64 != block_end - block_start {
                return Ok(false);
            }
            part[block_start as usize..block_end as usize].copy_from_slice(&data);
            file.seek(std::io::SeekFrom::Start(part_start + block_start))
                .await?;
            file.write_all(&data).await?;
            repaired = true;
        }
        Ok(repaired)
    }

    async fn verify_aich_hash(&self, path: &Path, metadata: &Ed2kMetadata) -> Result<()> {
        if !self.config().value.verify_aich {
            return Ok(());
        }
        let Some(expected) = metadata.aich else {
            return Ok(());
        };
        let path = path.to_path_buf();
        let actual = tokio::task::spawn_blocking(move || crate::aich::hash_file(&path))
            .await
            .map_err(|error| backend_error(format!("AICH hashing task failed: {error}")))?
            .map_err(Error::Io)?;
        if actual != *expected.as_bytes() {
            return Err(backend_error(format!(
                "ED2K AICH hash mismatch: expected {}, got {}",
                hex::encode(expected.as_bytes()),
                hex::encode(actual)
            )));
        }
        Ok(())
    }
}

#[async_trait]
impl DownloadBackend for Ed2kBackend {
    fn name(&self) -> &'static str {
        "ed2k"
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::new(false, true, false)
    }

    fn supports(&self, resource: &Resource) -> bool {
        matches!(&resource.kind, ResourceKind::Custom { protocol } if protocol == PROTOCOL)
    }

    async fn download(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
        if request.cancel.is_cancelled() {
            return Err(Error::Cancelled);
        }
        let metadata = parse_metadata(&request.resource.metadata)?;

        let final_path = resolve_final_path(&request, &metadata)?;
        let final_path = apply_conflict_policy(final_path, &request.options).await?;
        ensure_parent(&final_path).await?;
        let relative = relative_path(&request.destination, &final_path);
        let temp_dir = temp_dir_for(&final_path)?;
        if !request.options.resume {
            remove_dir_all_if_exists(&temp_dir).await?;
        }
        create_dir_all(&temp_dir).await?;
        let temp_file = temp_dir.join("data.part");
        let mut reuse_existing = request.options.resume
            && tokio::fs::metadata(&temp_file)
                .await
                .map(|file_meta| file_meta.len() == metadata.size)
                .unwrap_or(false);
        if !reuse_existing {
            tokio::fs::File::create(&temp_file).await?;
        }

        request.events.emit(EventKind::FileStarted {
            task_id: request.task_id,
            file: relative.clone(),
            total_bytes: Some(metadata.size),
        });

        if reuse_existing
            && !metadata.part_hashes.is_empty()
            && all_parts_valid(&temp_file, &metadata).await?
        {
            request.events.emit(EventKind::Progress {
                task_id: request.task_id,
                file: relative.clone(),
                downloaded_bytes: metadata.size,
                total_bytes: Some(metadata.size),
            });
            verify_file_hash(&temp_file, &metadata).await?;
            self.verify_aich_hash(&temp_file, &metadata).await?;
            tokio::fs::rename(&temp_file, &final_path).await?;
            let _ = tokio::fs::remove_dir_all(&temp_dir).await;
            return Ok(DownloadOutcome::Completed(vec![FileOutcome::new(
                final_path,
                relative,
                metadata.size,
                None,
                true,
            )]));
        }

        let (direct_sources, low_sources) = self
            .collect_sources(&metadata, &request.options, &request.cancel)
            .await?;
        let mut sources: VecDeque<DirectSource> = direct_sources.into();
        let mut known: HashSet<SocketAddr> = sources.iter().map(|source| source.address).collect();
        let mut low_sources: VecDeque<LowIdSource> = low_sources.into();
        let mut known_low: HashSet<LowIdSource> = low_sources.iter().copied().collect();
        let source_sink = SourceSink::default();
        let part_total = part_count(metadata.size) as usize;
        let control = request.events.control(request.task_id);
        let limiter = self.rates.limiters(
            request.options.rate_limit,
            request.task_id,
            control.as_deref(),
            request.options.task_rate_limit,
        );
        let worker_limit = sources.len().min(self.peer_limit()).min(part_total);
        if worker_limit > 1 {
            let parallel: Vec<DirectSource> = sources.drain(..worker_limit).collect();
            let mut chunks = vec![Vec::new(); worker_limit];
            for index in 0..part_total {
                chunks[index % worker_limit].push(index);
            }
            let shared_progress = Arc::new(AtomicU64::new(0));
            let results = futures_util::future::join_all(parallel.iter().zip(chunks.iter()).map(
                |(source, chunk)| {
                    let progress = Arc::clone(&shared_progress);
                    let backend = self;
                    let metadata = &metadata;
                    let request = &request;
                    let temp_file = &temp_file;
                    let relative = &relative;
                    let source_sink = &source_sink;
                    let limiter = limiter.clone();
                    async move {
                        backend
                            .download_from_peer(
                                *source,
                                metadata,
                                request,
                                temp_file,
                                relative,
                                reuse_existing,
                                Some(chunk.as_slice()),
                                Some(progress.as_ref()),
                                &limiter,
                                source_sink,
                            )
                            .await
                    }
                },
            ))
            .await;

            if results.iter().all(Result::is_ok) {
                verify_file_hash(&temp_file, &metadata).await?;
                self.verify_aich_hash(&temp_file, &metadata).await?;
                tokio::fs::rename(&temp_file, &final_path).await?;
                let _ = tokio::fs::remove_dir_all(&temp_dir).await;
                return Ok(DownloadOutcome::Completed(vec![FileOutcome::new(
                    final_path,
                    relative,
                    metadata.size,
                    None,
                    true,
                )]));
            }
            for result in results {
                if let Err(error) = result {
                    tracing::warn!(%error, "ED2K parallel peer attempt failed");
                }
            }
            // Retry the parallel peers once through the sequential path, now
            // reusing any parts that were downloaded successfully.
            for source in parallel {
                sources.push_back(source);
            }
            reuse_existing = true;
        }
        enqueue_discovered_sources(
            &source_sink,
            metadata.hash.as_bytes(),
            &mut sources,
            &mut known,
            &mut low_sources,
            &mut known_low,
        );

        let mut last_error = None;
        while let Some(source) = sources.pop_front() {
            if request.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let attempt = self
                .download_from_peer(
                    source,
                    &metadata,
                    &request,
                    &temp_file,
                    &relative,
                    reuse_existing,
                    None,
                    None,
                    &limiter,
                    &source_sink,
                )
                .await;
            match attempt {
                Ok(()) => match verify_file_hash(&temp_file, &metadata).await {
                    Ok(()) => match self.verify_aich_hash(&temp_file, &metadata).await {
                        Ok(()) => {
                            tokio::fs::rename(&temp_file, &final_path).await?;
                            let _ = tokio::fs::remove_dir_all(&temp_dir).await;
                            return Ok(DownloadOutcome::Completed(vec![FileOutcome::new(
                                final_path,
                                relative,
                                metadata.size,
                                None,
                                true,
                            )]));
                        }
                        Err(error) => {
                            tracing::warn!(
                                peer = %source.address,
                                %error,
                                "ED2K AICH verification failed"
                            );
                            last_error = Some(error);
                        }
                    },
                    Err(error) => {
                        tracing::warn!(
                            peer = %source.address,
                            %error,
                            "ED2K file verification failed"
                        );
                        last_error = Some(error);
                    }
                },
                Err(error) if error.is_cancelled() => return Err(error),
                Err(error) => {
                    tracing::warn!(
                        peer = %source.address,
                        %error,
                        "ED2K peer attempt failed"
                    );
                    reuse_existing = true;
                    last_error = Some(error);
                }
            }
            enqueue_discovered_sources(
                &source_sink,
                metadata.hash.as_bytes(),
                &mut sources,
                &mut known,
                &mut low_sources,
                &mut known_low,
            );
        }

        while let Some(low) = low_sources.pop_front() {
            if request.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let label = low.label();
            let attempt = self
                .download_from_callback(
                    low,
                    &metadata,
                    &request,
                    &temp_file,
                    &relative,
                    true,
                    &limiter,
                    &source_sink,
                )
                .await;
            match attempt {
                Ok(()) => match verify_file_hash(&temp_file, &metadata).await {
                    Ok(()) => match self.verify_aich_hash(&temp_file, &metadata).await {
                        Ok(()) => {
                            tokio::fs::rename(&temp_file, &final_path).await?;
                            let _ = tokio::fs::remove_dir_all(&temp_dir).await;
                            return Ok(DownloadOutcome::Completed(vec![FileOutcome::new(
                                final_path,
                                relative,
                                metadata.size,
                                None,
                                true,
                            )]));
                        }
                        Err(error) => {
                            tracing::warn!(%label, %error, "ED2K callback AICH verification failed");
                            last_error = Some(error);
                        }
                    },
                    Err(error) => {
                        tracing::warn!(%label, %error, "ED2K callback file verification failed");
                        last_error = Some(error);
                    }
                },
                Err(error) if error.is_cancelled() => return Err(error),
                Err(error) => {
                    tracing::warn!(%label, %error, "ED2K callback attempt failed");
                    last_error = Some(error);
                }
            }
            enqueue_discovered_sources(
                &source_sink,
                metadata.hash.as_bytes(),
                &mut sources,
                &mut known,
                &mut low_sources,
                &mut known_low,
            );
        }
        Err(last_error.unwrap_or_else(|| backend_error("no ED2K source succeeded".to_string())))
    }
}

fn enqueue_discovered_sources(
    sink: &SourceSink,
    file_hash: &[u8; 16],
    sources: &mut VecDeque<DirectSource>,
    known: &mut HashSet<SocketAddr>,
    low_sources: &mut VecDeque<LowIdSource>,
    known_low: &mut HashSet<LowIdSource>,
) {
    for answer in sink.take() {
        if answer.hash != *file_hash {
            continue;
        }
        for entry in answer.sources {
            if let Some(address) = entry.socket_addr() {
                let address: SocketAddr = address.into();
                if address.port() == 0 || known.len() >= MAX_ED2K_SOURCES {
                    continue;
                }
                if known.insert(address) {
                    tracing::debug!(
                        %address,
                        "discovered an ED2K source through source exchange"
                    );
                    sources.push_back(DirectSource {
                        address,
                        user_hash: entry.user_hash,
                        crypt_options: entry.crypt_options,
                    });
                }
                continue;
            }
            let Some(server) = entry.server_socket_addr() else {
                continue;
            };
            if low_sources.len() >= MAX_ED2K_LOW_SOURCES {
                continue;
            }
            let low = LowIdSource {
                client_id: entry.client_id,
                server: server.into(),
            };
            if known_low.insert(low) {
                tracing::debug!(
                    client_id = %low.client_id,
                    %server,
                    "discovered a LowID ED2K source through source exchange"
                );
                low_sources.push_back(low);
            }
        }
    }
}

fn resolve_final_path(request: &DownloadRequest, metadata: &Ed2kMetadata) -> Result<PathBuf> {
    validate_relative_path(&metadata.name)?;
    Ok(match &request.options.output {
        Some(output) if output.is_dir() => output.join(&metadata.name),
        Some(output) => output.clone(),
        None => request.destination.join(&metadata.name),
    })
}

fn temp_dir_for(final_path: &Path) -> Result<PathBuf> {
    let name = final_path
        .file_name()
        .ok_or_else(|| backend_error("ED2K output path has no file name".to_string()))?;
    Ok(final_path.with_file_name(format!("{}.shaul.ed2k.parts", name.to_string_lossy())))
}

fn part_is_valid(
    part: &[u8],
    expected_md4: &Ed2kHash,
    expected_aich: Option<&[u8; 20]>,
    is_left: Option<bool>,
) -> bool {
    if &md4_bytes(part) != expected_md4 {
        return false;
    }
    match (expected_aich, is_left) {
        (Some(expected), Some(flag)) => crate::aich::part_hash_with_flag(part, flag) == *expected,
        _ => true,
    }
}

fn normalize_hashset(mut hashes: Vec<[u8; 16]>, size: u64) -> Result<Vec<Ed2kHash>> {
    let red = part_count(size);
    let blue = size.div_ceil(PART_SIZE);
    if hashes.len() as u64 == red {
        return Ok(hashes.into_iter().map(Ed2kHash::from_bytes).collect());
    }
    if size > 0 && hashes.len() as u64 == blue && red == blue + 1 {
        hashes.push(*Ed2kHash::md4_empty().as_bytes());
        return Ok(hashes.into_iter().map(Ed2kHash::from_bytes).collect());
    }
    Err(backend_error(format!(
        "peer hash set has {} hashes, expected {red}",
        hashes.len()
    )))
}

async fn all_parts_valid(path: &Path, metadata: &Ed2kMetadata) -> Result<bool> {
    let Ok(file_meta) = tokio::fs::metadata(path).await else {
        return Ok(false);
    };
    if file_meta.len() != metadata.size {
        return Ok(false);
    }
    let mut file = tokio::fs::File::open(path).await?;
    for (index, expected) in metadata.part_hashes.iter().enumerate() {
        let start = index as u64 * PART_SIZE;
        let end = (start + PART_SIZE).min(metadata.size);
        let mut part = vec![0_u8; (end - start) as usize];
        file.seek(std::io::SeekFrom::Start(start)).await?;
        file.read_exact(&mut part).await?;
        if &md4_bytes(&part) != expected {
            return Ok(false);
        }
    }
    Ok(true)
}

async fn verify_file_hash(path: &Path, metadata: &Ed2kMetadata) -> Result<()> {
    let path = path.to_path_buf();
    let actual = tokio::task::spawn_blocking(move || hash_file(&path))
        .await
        .map_err(|error| backend_error(format!("ED2K hashing task failed: {error}")))?
        .map_err(Error::Io)?;
    if actual != metadata.hash {
        return Err(backend_error(format!(
            "ED2K file hash mismatch: expected {}, got {actual}",
            metadata.hash
        )));
    }
    Ok(())
}

fn backend_error(message: String) -> Error {
    Error::Backend(message)
}

fn with_port(address: SocketAddr, port: u16) -> SocketAddr {
    match address {
        SocketAddr::V4(address) => SocketAddrV4::new(*address.ip(), port).into(),
        SocketAddr::V6(address) => {
            SocketAddrV6::new(*address.ip(), port, address.flowinfo(), address.scope_id()).into()
        }
    }
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::net::{Ipv4Addr, Ipv6Addr, SocketAddr, SocketAddrV4};
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};

    use async_trait::async_trait;
    use shaul_core::{
        CancellationToken, CoreConfig, DownloadBackend, DownloadOutcome, DownloadRequest,
        EventSink, RequestOptions, Resource, ResourceKind, ResumeCheckpoint, TaskOptions,
        TaskResume,
    };
    use tempfile::tempdir;
    use tokio::net::{TcpListener, TcpStream};
    use uuid::Uuid;

    use super::*;
    use crate::aich;
    use crate::hash::{BLOCK_SIZE, PART_SIZE, hash_bytes, md4_bytes, part_count};
    use crate::kad::kad_target;
    use crate::parser::{
        META_AICH, META_HASH, META_NAME, META_PART_HASHES, META_SIZE, META_SOURCES,
    };
    use crate::protocol::{
        EmuleInfo, Hello, HelloAnswer, build_emule_info, build_hello, build_hello_answer,
    };
    use crate::wire::{self, PROTOCOL_EDONKEY, PROTOCOL_EMULE, Packet, opcode};

    struct NoopCheckpoint;

    #[async_trait]
    impl ResumeCheckpoint for NoopCheckpoint {
        async fn save(&self, _resume: &TaskResume) -> shaul_core::Result<()> {
            Ok(())
        }
    }

    #[test]
    fn rates_aggregate_the_global_layer_across_tasks() {
        let rates = Ed2kRates::default();
        let first = rates.limiters(Some(1_000), Uuid::new_v4(), None, None);
        let second = rates.limiters(Some(1_000), Uuid::new_v4(), None, None);

        assert_eq!(first.reserve(500), Duration::ZERO);
        let wait = second.reserve(500);
        assert!(
            wait >= Duration::from_millis(450) && wait <= Duration::from_millis(550),
            "the shared global layer must delay the second task: {wait:?}"
        );
    }

    #[test]
    fn rates_share_the_task_layer_across_peers() {
        let rates = Ed2kRates::default();
        let task_id = Uuid::new_v4();
        let first = rates.limiters(None, task_id, None, Some(1_000));
        let second = rates.limiters(None, task_id, None, Some(1_000));

        assert_eq!(first.reserve(500), Duration::ZERO);
        let wait = second.reserve(500);
        assert!(
            wait >= Duration::from_millis(450) && wait <= Duration::from_millis(550),
            "every peer of one task must share the task limiter: {wait:?}"
        );
    }

    fn id_change(client_id: u32) -> Packet {
        Packet::new(
            PROTOCOL_EDONKEY,
            opcode::ID_CHANGE,
            client_id.to_le_bytes().to_vec(),
        )
    }

    fn emule_answer() -> Packet {
        build_emule_info(
            &EmuleInfo {
                client_version: 1,
                protocol_version: 1,
                tags: Vec::new(),
            },
            true,
        )
        .unwrap()
    }

    fn config_for(server: SocketAddrV4) -> (CoreConfig, Ed2kConfig) {
        let core = CoreConfig::default();
        let ed2k = Ed2kConfig::builder()
            .servers([server.to_string()])
            .connect_timeout_secs(2)
            .io_timeout_secs(2)
            .build();
        (core, ed2k)
    }

    fn resource(data: &[u8]) -> Resource {
        let mut metadata = BTreeMap::new();
        metadata.insert(META_HASH.to_string(), hash_bytes(data).to_hex());
        metadata.insert(META_SIZE.to_string(), data.len().to_string());
        metadata.insert(META_NAME.to_string(), "sample.bin".to_string());
        Resource {
            kind: ResourceKind::Custom {
                protocol: crate::link::PROTOCOL.to_string(),
            },
            name: "sample.bin".to_string(),
            files: Vec::new(),
            request: RequestOptions::default(),
            checksum: None,
            revision: None,
            metadata,
        }
    }

    fn download_request(
        config: &CoreConfig,
        destination: &std::path::Path,
        resource: Resource,
        cancel: CancellationToken,
    ) -> DownloadRequest {
        let options = config
            .resolve(destination, &TaskOptions::default())
            .unwrap();
        DownloadRequest {
            task_id: Uuid::new_v4(),
            resource,
            destination: destination.to_path_buf(),
            options,
            resume: None,
            cancel,
            events: EventSink::default(),
            checkpoint: Arc::new(NoopCheckpoint),
        }
    }

    async fn spawn_server(
        peer: SocketAddrV4,
        hash: [u8; 16],
    ) -> (SocketAddrV4, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = match listener.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            other => panic!("expected IPv4 listener, got {other}"),
        };
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let login = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(login.protocol, PROTOCOL_EDONKEY);
            assert_eq!(login.opcode, opcode::LOGIN_REQUEST);
            wire::write_packet(
                &mut stream,
                &Packet::new(
                    PROTOCOL_EDONKEY,
                    opcode::ID_CHANGE,
                    0x0102_0304_u32.to_le_bytes().to_vec(),
                ),
            )
            .await
            .unwrap();

            let query = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(query.opcode, opcode::GET_SOURCES);
            assert_eq!(&query.payload[..16], &hash);

            let mut payload = Vec::from(hash);
            payload.push(1);
            payload.extend_from_slice(&peer.ip().octets());
            payload.extend_from_slice(&peer.port().to_le_bytes());
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::FOUND_SOURCES, payload),
            )
            .await
            .unwrap();
        });
        (address, handle)
    }

    async fn spawn_server_multi(
        peers: Vec<SocketAddrV4>,
        hash: [u8; 16],
    ) -> (SocketAddrV4, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = match listener.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            other => panic!("expected IPv4 listener, got {other}"),
        };
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let login = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(login.protocol, PROTOCOL_EDONKEY);
            assert_eq!(login.opcode, opcode::LOGIN_REQUEST);
            wire::write_packet(
                &mut stream,
                &Packet::new(
                    PROTOCOL_EDONKEY,
                    opcode::ID_CHANGE,
                    0x0102_0304_u32.to_le_bytes().to_vec(),
                ),
            )
            .await
            .unwrap();

            let query = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(query.opcode, opcode::GET_SOURCES);
            assert_eq!(&query.payload[..16], &hash);

            let mut payload = Vec::from(hash);
            payload.push(peers.len() as u8);
            for peer in peers {
                payload.extend_from_slice(&peer.ip().octets());
                payload.extend_from_slice(&peer.port().to_le_bytes());
            }
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::FOUND_SOURCES, payload),
            )
            .await
            .unwrap();
        });
        (address, handle)
    }

    async fn spawn_serving_peer(
        data: Arc<Vec<u8>>,
        hash: [u8; 16],
        master: [u8; 20],
        counter: Arc<AtomicUsize>,
    ) -> (SocketAddrV4, tokio::task::JoinHandle<()>) {
        let size = data.len() as u64;
        let md4_parts: Vec<[u8; 16]> = (0..part_count(size))
            .map(|index| {
                let start = index as usize * PART_SIZE as usize;
                let end = (start + PART_SIZE as usize).min(data.len());
                *md4_bytes(&data[start..end]).as_bytes()
            })
            .collect();
        let aich_parts = crate::aich::part_hashes(&data);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = match listener.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            other => panic!("expected IPv4 listener, got {other}"),
        };
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hello = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(hello.opcode, opcode::HELLO);
            wire::write_packet(
                &mut stream,
                &build_hello_answer(&HelloAnswer {
                    user_hash: [1; 16],
                    client_id: 0x0102_0304,
                    tcp_port: 4662,
                    tags: Vec::new(),
                    server_ip: Ipv4Addr::LOCALHOST,
                    server_port: 4661,
                })
                .unwrap(),
            )
            .await
            .unwrap();

            let info = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(info.opcode, opcode::EMULE_INFO);
            wire::write_packet(
                &mut stream,
                &build_emule_info(
                    &EmuleInfo {
                        client_version: 1,
                        protocol_version: 1,
                        tags: Vec::new(),
                    },
                    true,
                )
                .unwrap(),
            )
            .await
            .unwrap();

            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::ACCEPT_UPLOAD_REQ, Vec::new()),
            )
            .await
            .unwrap();

            let hashset = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(hashset.protocol, PROTOCOL_EMULE);
            assert_eq!(hashset.opcode, opcode::HASHSET_REQUEST2);
            let mut answer = vec![0x07];
            answer.extend_from_slice(&hash);
            answer.extend_from_slice(&size.to_le_bytes());
            answer.extend_from_slice(&master);
            answer.push(0x03);
            answer.extend_from_slice(&hash);
            answer.extend_from_slice(&(md4_parts.len() as u16).to_le_bytes());
            for part in &md4_parts {
                answer.extend_from_slice(part);
            }
            answer.extend_from_slice(&master);
            answer.extend_from_slice(&(aich_parts.len() as u16).to_le_bytes());
            for part in &aich_parts {
                answer.extend_from_slice(part);
            }
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EMULE, opcode::HASHSET_ANSWER2, answer),
            )
            .await
            .unwrap();

            while let Ok(request) = wire::read_packet(&mut stream).await {
                if request.protocol == PROTOCOL_EDONKEY && request.opcode == opcode::REQUEST_PARTS {
                    counter.fetch_add(1, Ordering::Relaxed);
                    let start =
                        u32::from_le_bytes(request.payload[16..20].try_into().unwrap()) as usize;
                    let end =
                        u32::from_le_bytes(request.payload[28..32].try_into().unwrap()) as usize;
                    let mut payload = Vec::from(hash);
                    payload.extend_from_slice(&(start as u32).to_le_bytes());
                    payload.extend_from_slice(&(end as u32).to_le_bytes());
                    payload.extend_from_slice(&data[start..end]);
                    wire::write_packet(
                        &mut stream,
                        &Packet::new(PROTOCOL_EDONKEY, opcode::SENDING_PART, payload),
                    )
                    .await
                    .unwrap();
                }
            }
        });
        (address, handle)
    }

    async fn spawn_source_exchange_peer(
        hash: [u8; 16],
        discovered: SocketAddrV4,
    ) -> (SocketAddrV4, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = match listener.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            other => panic!("expected IPv4 listener, got {other}"),
        };
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hello = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(hello.opcode, opcode::HELLO);
            wire::write_packet(
                &mut stream,
                &build_hello_answer(&HelloAnswer {
                    user_hash: [2; 16],
                    client_id: 0x0102_0304,
                    tcp_port: 4662,
                    tags: Vec::new(),
                    server_ip: Ipv4Addr::LOCALHOST,
                    server_port: 4661,
                })
                .unwrap(),
            )
            .await
            .unwrap();

            let info = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(info.protocol, PROTOCOL_EMULE);
            assert_eq!(info.opcode, opcode::EMULE_INFO);
            wire::write_packet(
                &mut stream,
                &build_emule_info(
                    &EmuleInfo {
                        client_version: 1,
                        protocol_version: 1,
                        tags: vec![crate::tags::Tag {
                            name: crate::tags::TagName::Id(
                                crate::protocol::emule_tag_id::SOURCE_EXCHANGE,
                            ),
                            value: crate::tags::TagValue::U32(3),
                        }],
                    },
                    true,
                )
                .unwrap(),
            )
            .await
            .unwrap();

            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);

            let request = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(request.protocol, PROTOCOL_EMULE);
            assert_eq!(request.opcode, opcode::REQUESTS_SOURCES2);
            let mut expected = Vec::from(hash);
            expected.push(4);
            expected.extend_from_slice(&0_u16.to_le_bytes());
            assert_eq!(request.payload, expected);

            let mut answer = vec![4];
            answer.extend_from_slice(&hash);
            answer.extend_from_slice(&1_u16.to_le_bytes());
            answer.extend_from_slice(&discovered.ip().octets());
            answer.extend_from_slice(&discovered.port().to_le_bytes());
            answer.extend_from_slice(&0_u32.to_le_bytes());
            answer.extend_from_slice(&0_u16.to_le_bytes());
            answer.extend_from_slice(&[0x44; 16]);
            answer.push(0);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EMULE, opcode::ANSWERS_SOURCES2, answer),
            )
            .await
            .unwrap();

            wire::write_packet(
                &mut stream,
                &Packet::new(
                    PROTOCOL_EDONKEY,
                    opcode::FILE_REQ_ANS_NO_FILE,
                    hash.to_vec(),
                ),
            )
            .await
            .unwrap();
        });
        (address, handle)
    }

    async fn spawn_missing_peer(hash: [u8; 16]) -> (SocketAddrV4, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = match listener.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            other => panic!("expected IPv4 listener, got {other}"),
        };
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hello = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(hello.opcode, opcode::HELLO);
            wire::write_packet(
                &mut stream,
                &build_hello_answer(&HelloAnswer {
                    user_hash: [1; 16],
                    client_id: 0x0102_0304,
                    tcp_port: 4662,
                    tags: Vec::new(),
                    server_ip: Ipv4Addr::LOCALHOST,
                    server_port: 4661,
                })
                .unwrap(),
            )
            .await
            .unwrap();
            let info = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(info.opcode, opcode::EMULE_INFO);
            wire::write_packet(
                &mut stream,
                &build_emule_info(
                    &EmuleInfo {
                        client_version: 1,
                        protocol_version: 1,
                        tags: Vec::new(),
                    },
                    true,
                )
                .unwrap(),
            )
            .await
            .unwrap();
            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
            wire::write_packet(
                &mut stream,
                &Packet::new(
                    PROTOCOL_EDONKEY,
                    opcode::FILE_REQ_ANS_NO_FILE,
                    hash.to_vec(),
                ),
            )
            .await
            .unwrap();
            tokio::time::sleep(std::time::Duration::from_millis(100)).await;
        });
        (address, handle)
    }

    async fn spawn_peer(
        data: Arc<Vec<u8>>,
        hash: [u8; 16],
        expect_hashset: bool,
        aich_master: Option<[u8; 20]>,
    ) -> (SocketAddrV4, tokio::task::JoinHandle<()>) {
        let size = data.len() as u64;
        let md4_parts: Vec<[u8; 16]> = (0..part_count(size))
            .map(|index| {
                let start = index as usize * PART_SIZE as usize;
                let end = (start + PART_SIZE as usize).min(data.len());
                *md4_bytes(&data[start..end]).as_bytes()
            })
            .collect();
        let aich_parts: Vec<[u8; 20]> = if size <= PART_SIZE {
            Vec::new()
        } else {
            crate::aich::part_hashes(&data)
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = match listener.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            other => panic!("expected IPv4 listener, got {other}"),
        };
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hello = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(hello.protocol, PROTOCOL_EDONKEY);
            assert_eq!(hello.opcode, opcode::HELLO);
            wire::write_packet(
                &mut stream,
                &build_hello_answer(&HelloAnswer {
                    user_hash: [1; 16],
                    client_id: 0x0102_0304,
                    tcp_port: 4662,
                    tags: Vec::new(),
                    server_ip: Ipv4Addr::LOCALHOST,
                    server_port: 4661,
                })
                .unwrap(),
            )
            .await
            .unwrap();

            let info = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(info.protocol, PROTOCOL_EMULE);
            assert_eq!(info.opcode, opcode::EMULE_INFO);
            wire::write_packet(
                &mut stream,
                &build_emule_info(
                    &EmuleInfo {
                        client_version: 1,
                        protocol_version: 1,
                        tags: Vec::new(),
                    },
                    true,
                )
                .unwrap(),
            )
            .await
            .unwrap();

            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::ACCEPT_UPLOAD_REQ, Vec::new()),
            )
            .await
            .unwrap();

            if let Some(master) = aich_master {
                let request = wire::read_packet(&mut stream).await.unwrap();
                assert_eq!(request.protocol, PROTOCOL_EMULE);
                assert_eq!(request.opcode, opcode::HASHSET_REQUEST2);

                let mut answer = vec![0x07];
                answer.extend_from_slice(&hash);
                answer.extend_from_slice(&size.to_le_bytes());
                answer.extend_from_slice(&master);
                answer.push(0x03);
                answer.extend_from_slice(&hash);
                answer.extend_from_slice(&(md4_parts.len() as u16).to_le_bytes());
                for part in &md4_parts {
                    answer.extend_from_slice(part);
                }
                answer.extend_from_slice(&master);
                answer.extend_from_slice(&(aich_parts.len() as u16).to_le_bytes());
                for part in &aich_parts {
                    answer.extend_from_slice(part);
                }
                wire::write_packet(
                    &mut stream,
                    &Packet::new(PROTOCOL_EMULE, opcode::HASHSET_ANSWER2, answer),
                )
                .await
                .unwrap();
            } else if expect_hashset {
                let hashset = wire::read_packet(&mut stream).await.unwrap();
                assert_eq!(hashset.opcode, opcode::HASHSET_REQUEST);
                let mut answer = (md4_parts.len() as u16).to_le_bytes().to_vec();
                for part in &md4_parts {
                    answer.extend_from_slice(part);
                }
                wire::write_packet(
                    &mut stream,
                    &Packet::new(PROTOCOL_EDONKEY, opcode::HASHSET_ANSWER, answer),
                )
                .await
                .unwrap();
            }

            let mut block_ranges = Vec::new();
            for part_index in 0..part_count(size) {
                let part_start = part_index * PART_SIZE;
                let part_end = (part_start + PART_SIZE).min(size);
                let mut block_start = part_start;
                while block_start < part_end {
                    let block_end = (block_start + BLOCK_SIZE).min(part_end);
                    block_ranges.push((block_start as u32, block_end as u32));
                    block_start = block_end;
                }
            }

            for (start, end) in block_ranges {
                let request = wire::read_packet(&mut stream).await.unwrap();
                assert_eq!(request.opcode, opcode::REQUEST_PARTS);
                let requested_start =
                    u32::from_le_bytes(request.payload[16..20].try_into().unwrap());
                let requested_end = u32::from_le_bytes(request.payload[28..32].try_into().unwrap());
                assert_eq!((requested_start, requested_end), (start, end));

                let mut payload = Vec::from(hash);
                payload.extend_from_slice(&start.to_le_bytes());
                payload.extend_from_slice(&end.to_le_bytes());
                payload.extend_from_slice(&data[start as usize..end as usize]);
                wire::write_packet(
                    &mut stream,
                    &Packet::new(PROTOCOL_EDONKEY, opcode::SENDING_PART, payload),
                )
                .await
                .unwrap();
            }
        });
        (address, handle)
    }

    #[test]
    fn only_obfuscates_sources_that_advertise_support() {
        let source = DirectSource {
            address: SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::LOCALHOST, 4662)),
            user_hash: Some([0x42; 16]),
            crypt_options: Some(0x03),
        };
        let backend = Ed2kBackend::new(&Ed2kConfig::default());
        assert_eq!(backend.obfuscation_hash(&source), Some([0x42; 16]));

        let unsupported = DirectSource {
            crypt_options: Some(0x02),
            ..source
        };
        assert_eq!(backend.obfuscation_hash(&unsupported), None);
        let unknown = DirectSource {
            crypt_options: None,
            ..source
        };
        assert_eq!(backend.obfuscation_hash(&unknown), None);
        let no_hash = DirectSource {
            user_hash: None,
            ..source
        };
        assert_eq!(backend.obfuscation_hash(&no_hash), None);

        let disabled = Ed2kBackend::new(&Ed2kConfig::builder().obfuscation(false).build());
        assert_eq!(disabled.obfuscation_hash(&source), None);
    }

    #[tokio::test]
    async fn collects_sources_over_server_udp() {
        let data: Vec<u8> = (0..1000).map(|index| (index % 251) as u8).collect();
        let hash = *hash_bytes(&data).as_bytes();
        let udp = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let udp_port = udp.local_addr().unwrap().port();
        assert!(udp_port > 4, "ephemeral UDP port");
        let server = SocketAddrV4::new(Ipv4Addr::LOCALHOST, udp_port - 4);
        let responder = tokio::spawn(async move {
            let mut buffer = [0_u8; 64];
            let (_, from) = udp.recv_from(&mut buffer).await.unwrap();
            assert_eq!(buffer[0], PROTOCOL_EDONKEY);
            assert_eq!(buffer[1], 0x94);
            assert_eq!(&buffer[2..18], &hash);
            let mut response = vec![PROTOCOL_EDONKEY, 0x9B];
            response.extend_from_slice(&hash);
            response.push(1);
            response.extend_from_slice(&[10, 0, 0, 1]);
            response.extend_from_slice(&4662_u16.to_le_bytes());
            udp.send_to(&response, from).await.unwrap();
        });

        let core = CoreConfig::default();
        let ed2k = Ed2kConfig::builder()
            .servers([server.to_string()])
            .connect_timeout_secs(1)
            .io_timeout_secs(1)
            .build();
        let backend = Ed2kBackend::new(&ed2k);
        let metadata = parse_metadata(&resource(&data).metadata).unwrap();
        let options = core
            .resolve(Path::new("."), &TaskOptions::default())
            .unwrap();
        let (direct, low) = backend
            .collect_sources(&metadata, &options, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            direct,
            vec![DirectSource::plain(
                SocketAddrV4::new(Ipv4Addr::new(10, 0, 0, 1), 4662).into()
            )]
        );
        assert!(low.is_empty());
        responder.await.unwrap();
    }

    fn kad_packet(opcode: u8, payload: &[u8]) -> Vec<u8> {
        let mut packet = vec![0xE4, opcode];
        packet.extend_from_slice(payload);
        packet
    }

    fn kad_bootstrap_response(id: [u8; 16]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(&id);
        payload.extend_from_slice(&4662_u16.to_le_bytes());
        payload.push(5);
        payload.extend_from_slice(&0_u16.to_le_bytes());
        kad_packet(0x09, &payload)
    }

    fn kad_find_value_response(hash: &[u8; 16]) -> Vec<u8> {
        let mut payload = Vec::new();
        payload.extend_from_slice(hash);
        payload.push(0);
        kad_packet(0x29, &payload)
    }

    fn kad_push_tag(payload: &mut Vec<u8>, tag_type: u8, name: u8, value: &[u8]) {
        payload.push(tag_type);
        payload.extend_from_slice(&1_u16.to_le_bytes());
        payload.push(name);
        payload.extend_from_slice(value);
    }

    fn kad_source_response(hash: &[u8; 16], source_ip: Ipv4Addr) -> Vec<u8> {
        let mut tags = vec![4];
        kad_push_tag(&mut tags, 0x09, 0xFF, &[1]);
        kad_push_tag(&mut tags, 0x08, 0xFD, &4662_u16.to_le_bytes());
        kad_push_tag(&mut tags, 0x08, 0xFC, &5000_u16.to_le_bytes());
        let octets = source_ip.octets();
        kad_push_tag(
            &mut tags,
            0x03,
            0xFE,
            &[octets[3], octets[2], octets[1], octets[0]],
        );

        let mut payload = Vec::new();
        payload.extend_from_slice(&[0x77; 16]);
        payload.extend_from_slice(hash);
        payload.extend_from_slice(&1_u16.to_le_bytes());
        payload.extend_from_slice(&[0x88; 16]);
        payload.extend_from_slice(&tags);
        kad_packet(0x3B, &payload)
    }

    #[tokio::test]
    async fn caps_link_provided_source_lists() {
        let data = b"source cap";
        let mut resource = resource(data);
        let list = (1..=(MAX_ED2K_SOURCES + 50))
            .map(|port| format!("127.0.0.1:{}", 1000 + port))
            .collect::<Vec<_>>()
            .join(",");
        resource.metadata.insert(META_SOURCES.to_string(), list);
        let metadata = parse_metadata(&resource.metadata).unwrap();

        let backend = Ed2kBackend::new(&Ed2kConfig::builder().kad(false).build());
        let core = CoreConfig::default();
        let options = core
            .resolve(Path::new("."), &TaskOptions::default())
            .unwrap();
        let (direct, low) = backend
            .collect_sources(&metadata, &options, &CancellationToken::new())
            .await
            .unwrap();
        assert!(
            direct.len() <= MAX_ED2K_SOURCES,
            "link sources exceeded the cap: {}",
            direct.len()
        );
        assert!(low.is_empty());
    }

    #[test]
    fn caps_low_id_sources_from_source_exchange() {
        let hash = [0x42; 16];
        let sink = SourceSink::default();
        let entries = (0..(MAX_ED2K_LOW_SOURCES + 10))
            .map(|index| SourceExchangeEntry {
                client_id: 1 + index as u32,
                port: 0,
                server_ip: u32::from(Ipv4Addr::LOCALHOST),
                server_port: 4661,
                user_hash: None,
                crypt_options: None,
            })
            .collect();
        sink.push(SourceExchangeAnswer {
            version: 4,
            hash,
            sources: entries,
        });

        let mut direct = VecDeque::new();
        let mut known = HashSet::new();
        let mut low = VecDeque::new();
        let mut known_low = HashSet::new();
        enqueue_discovered_sources(
            &sink,
            &hash,
            &mut direct,
            &mut known,
            &mut low,
            &mut known_low,
        );
        assert!(direct.is_empty());
        assert!(
            low.len() <= MAX_ED2K_LOW_SOURCES,
            "LowID sources exceeded the cap: {}",
            low.len()
        );
    }

    #[test]
    fn accepts_ipv6_server_addresses() {
        let backend = Ed2kBackend::new(&Ed2kConfig::builder().servers(["[::1]:4661"]).build());
        let servers = backend.configured_servers();
        assert_eq!(servers.len(), 1);
        assert_eq!(
            servers[0].address,
            SocketAddr::from((Ipv6Addr::LOCALHOST, 4661))
        );
    }

    #[tokio::test]
    async fn collects_an_ipv6_source_from_link_metadata() {
        let data: Vec<u8> = (0..1000).map(|index| (index % 251) as u8).collect();
        let mut resource = resource(&data);
        resource
            .metadata
            .insert(META_SOURCES.to_string(), "[::1]:4662".to_string());
        let metadata = parse_metadata(&resource.metadata).unwrap();

        let backend = Ed2kBackend::new(&Ed2kConfig::builder().kad(false).build());
        let core = CoreConfig::default();
        let options = core
            .resolve(Path::new("."), &TaskOptions::default())
            .unwrap();
        let (direct, low) = backend
            .collect_sources(&metadata, &options, &CancellationToken::new())
            .await
            .unwrap();
        assert_eq!(
            direct,
            vec![DirectSource::plain(SocketAddr::from((
                Ipv6Addr::LOCALHOST,
                4662
            )))]
        );
        assert!(low.is_empty());
    }

    #[test]
    fn reads_server_obfuscation_ports_from_the_server_list() {
        let directory = tempdir().unwrap();
        let path = directory.path().join("server.met");
        let mut bytes = vec![0xE0];
        bytes.extend_from_slice(&1_u32.to_le_bytes());
        bytes.extend_from_slice(&[1, 2, 3, 4]);
        bytes.extend_from_slice(&4661_u16.to_le_bytes());
        bytes.extend_from_slice(&1_u32.to_le_bytes());
        bytes.push(0x03);
        bytes.extend_from_slice(&1_u16.to_le_bytes());
        bytes.push(0x97);
        bytes.extend_from_slice(&5000_u32.to_le_bytes());
        std::fs::write(&path, bytes).unwrap();

        let backend = Ed2kBackend::new(&Ed2kConfig::builder().server_list(&path).build());
        let servers = backend.configured_servers();
        assert_eq!(servers.len(), 1);
        assert_eq!(
            servers[0].address,
            SocketAddr::V4(SocketAddrV4::new(Ipv4Addr::new(1, 2, 3, 4), 4661))
        );
        assert_eq!(servers[0].obfuscation_port, Some(5000));
    }

    #[tokio::test]
    async fn collects_sources_over_kad() {
        let data: Vec<u8> = (0..1000).map(|index| (index % 251) as u8).collect();
        let hash = *hash_bytes(&data).as_bytes();
        let target = kad_target(hash);
        let seed = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let SocketAddr::V4(seed_addr) = seed.local_addr().unwrap() else {
            unreachable!();
        };
        let mut node_id = [0x11; 16];
        node_id[..4].copy_from_slice(&target[..4]);
        let source_ip = Ipv4Addr::new(203, 0, 113, 9);
        let responder = tokio::spawn(async move {
            let mut buffer = vec![0_u8; 1024];

            let (length, from) = seed.recv_from(&mut buffer).await.unwrap();
            assert_eq!(&buffer[..length], &[0xE4, 0x01]);
            seed.send_to(&kad_bootstrap_response(node_id), from)
                .await
                .unwrap();

            let (_, from) = seed.recv_from(&mut buffer).await.unwrap();
            assert_eq!(buffer[1], 0x21);
            assert_eq!(buffer[2], 2);
            assert_eq!(&buffer[3..19], &target);
            assert_eq!(&buffer[19..35], &node_id);
            seed.send_to(&kad_find_value_response(&target), from)
                .await
                .unwrap();

            let (length, from) = seed.recv_from(&mut buffer).await.unwrap();
            assert_eq!(buffer[1], 0x34);
            assert_eq!(&buffer[2..18], &target);
            assert_eq!(u64::from_le_bytes(buffer[20..28].try_into().unwrap()), 1000);
            assert_eq!(length, 28);
            seed.send_to(&kad_source_response(&target, source_ip), from)
                .await
                .unwrap();
        });

        let ed2k = Ed2kConfig::builder()
            .kad(true)
            .kad_bootstrap([seed_addr.to_string()])
            .kad_timeout_secs(1)
            .build();
        let backend = Ed2kBackend::new(&ed2k);
        let metadata = parse_metadata(&resource(&data).metadata).unwrap();
        let core = CoreConfig::default();
        let options = core
            .resolve(Path::new("."), &TaskOptions::default())
            .unwrap();
        let (direct, low) = backend
            .collect_sources(&metadata, &options, &CancellationToken::new())
            .await
            .unwrap();
        responder.await.unwrap();

        assert_eq!(
            direct,
            vec![DirectSource::plain(
                SocketAddrV4::new(source_ip, 4662).into()
            )]
        );
        assert!(low.is_empty());
    }

    #[test]
    fn supports_only_ed2k_custom_resources() {
        let backend = Ed2kBackend::new(&Ed2kConfig::default());
        assert_eq!(backend.name(), "ed2k");
        let capabilities = backend.capabilities();
        assert!(!capabilities.segmented);
        assert!(capabilities.resume);
        assert!(!capabilities.multi_file);
        assert!(backend.supports(&resource(b"x")));

        let mut other = resource(b"x");
        other.kind = ResourceKind::Custom {
            protocol: "other".to_string(),
        };
        assert!(!backend.supports(&other));
    }

    #[tokio::test]
    async fn canceled_requests_return_cancelled() {
        let config = CoreConfig::default();
        let backend = Ed2kBackend::new(&Ed2kConfig::default());
        let dir = tempdir().unwrap();
        let cancel = CancellationToken::new();
        cancel.cancel();
        let error = backend
            .download(download_request(
                &config,
                dir.path(),
                resource(b"data"),
                cancel,
            ))
            .await
            .unwrap_err();
        assert!(error.is_cancelled());
    }

    #[tokio::test]
    async fn resumes_a_complete_temp_file_without_network() {
        let data: Vec<u8> = (0..200_000).map(|index| (index % 251) as u8).collect();
        let config = CoreConfig::default();
        let backend = Ed2kBackend::new(&Ed2kConfig::default());
        let dir = tempdir().unwrap();

        let temp_dir = dir.path().join("sample.bin.shaul.ed2k.parts");
        std::fs::create_dir_all(&temp_dir).unwrap();
        std::fs::write(temp_dir.join("data.part"), &data).unwrap();

        let mut resource = resource(&data);
        resource
            .metadata
            .insert(META_PART_HASHES.to_string(), md4_bytes(&data).to_hex());

        let outcome = backend
            .download(download_request(
                &config,
                dir.path(),
                resource,
                CancellationToken::new(),
            ))
            .await
            .unwrap();

        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(dir.path().join("sample.bin")).unwrap(), data);
    }

    #[tokio::test]
    async fn resumes_a_partial_temp_file_and_redownloads_the_invalid_part() {
        let data: Vec<u8> = (0..200_000).map(|index| (index % 251) as u8).collect();
        let data = Arc::new(data);
        let hash = *hash_bytes(data.as_slice()).as_bytes();

        let (peer, peer_handle) = spawn_peer(Arc::clone(&data), hash, false, None).await;
        let (server, server_handle) = spawn_server(peer, hash).await;

        let (config, ed2k) = config_for(server);
        let backend = Ed2kBackend::new(&ed2k);
        let dir = tempdir().unwrap();
        let temp_dir = dir.path().join("sample.bin.shaul.ed2k.parts");
        std::fs::create_dir_all(&temp_dir).unwrap();
        let mut corrupt = data.as_ref().clone();
        corrupt[0] ^= 0xFF;
        std::fs::write(temp_dir.join("data.part"), &corrupt).unwrap();

        let mut resource = resource(data.as_slice());
        resource.metadata.insert(
            META_PART_HASHES.to_string(),
            md4_bytes(data.as_slice()).to_hex(),
        );

        let outcome = backend
            .download(download_request(
                &config,
                dir.path(),
                resource,
                CancellationToken::new(),
            ))
            .await
            .unwrap();

        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(dir.path().join("sample.bin")).unwrap(), *data);
        server_handle.await.unwrap();
        peer_handle.await.unwrap();
    }

    fn with_aich(mut resource: Resource, root: [u8; 20]) -> Resource {
        resource
            .metadata
            .insert(META_AICH.to_string(), hex::encode(root));
        resource
    }

    #[tokio::test]
    async fn verifies_the_aich_root_when_the_link_provides_one() {
        let data: Vec<u8> = (0..200_000).map(|index| (index % 251) as u8).collect();
        let data = Arc::new(data);
        let hash = *hash_bytes(data.as_slice()).as_bytes();
        let root = aich::master_hash(data.as_slice());

        let (peer, peer_handle) = spawn_peer(Arc::clone(&data), hash, true, Some(root)).await;
        let (server, server_handle) = spawn_server(peer, hash).await;

        let (config, ed2k) = config_for(server);
        let backend = Ed2kBackend::new(&ed2k);
        let dir = tempdir().unwrap();
        let outcome = backend
            .download(download_request(
                &config,
                dir.path(),
                with_aich(resource(data.as_slice()), root),
                CancellationToken::new(),
            ))
            .await
            .unwrap();

        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(dir.path().join("sample.bin")).unwrap(), *data);
        server_handle.await.unwrap();
        peer_handle.await.unwrap();
    }

    #[tokio::test]
    async fn rejects_a_mismatched_aich_root() {
        let data: Vec<u8> = (0..200_000).map(|index| (index % 251) as u8).collect();
        let data = Arc::new(data);
        let hash = *hash_bytes(data.as_slice()).as_bytes();

        let (peer, peer_handle) = spawn_peer(Arc::clone(&data), hash, true, Some([0xFF; 20])).await;
        let (server, server_handle) = spawn_server(peer, hash).await;

        let (config, ed2k) = config_for(server);
        let backend = Ed2kBackend::new(&ed2k);
        let dir = tempdir().unwrap();
        let error = backend
            .download(download_request(
                &config,
                dir.path(),
                with_aich(resource(data.as_slice()), [0xFF; 20]),
                CancellationToken::new(),
            ))
            .await
            .unwrap_err();
        assert!(error.to_string().contains("AICH"), "{error}");
        server_handle.await.unwrap();
        peer_handle.await.unwrap();
    }

    #[tokio::test]
    async fn downloads_from_a_server_and_peer_end_to_end() {
        let data: Vec<u8> = (0..200_000).map(|index| (index % 251) as u8).collect();
        let data = Arc::new(data);
        let hash = *hash_bytes(data.as_slice()).as_bytes();

        let (peer, peer_handle) = spawn_peer(Arc::clone(&data), hash, true, None).await;
        let (server, server_handle) = spawn_server(peer, hash).await;

        let (config, ed2k) = config_for(server);
        let backend = Ed2kBackend::new(&ed2k);
        let dir = tempdir().unwrap();
        let outcome = backend
            .download(download_request(
                &config,
                dir.path(),
                resource(data.as_slice()),
                CancellationToken::new(),
            ))
            .await
            .unwrap();

        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].relative_path, "sample.bin");
        assert_eq!(files[0].size, data.len() as u64);
        assert!(files[0].checksum_verified);
        let written = std::fs::read(dir.path().join("sample.bin")).unwrap();
        assert_eq!(written.as_slice(), data.as_slice());

        server_handle.await.unwrap();
        peer_handle.await.unwrap();
    }

    #[tokio::test]
    async fn queries_more_servers_until_enough_sources_are_found() {
        let data: Vec<u8> = (0..200_000).map(|index| (index % 251) as u8).collect();
        let data = Arc::new(data);
        let hash = *hash_bytes(data.as_slice()).as_bytes();

        let (good_peer, good_handle) = spawn_peer(Arc::clone(&data), hash, true, None).await;
        let (missing_peer, missing_handle) = spawn_missing_peer(hash).await;
        let (first_server, first_handle) = spawn_server(missing_peer, hash).await;
        let (second_server, second_handle) = spawn_server(good_peer, hash).await;

        let core = CoreConfig::default();
        let ed2k = Ed2kConfig::builder()
            .servers([first_server.to_string(), second_server.to_string()])
            .connect_timeout_secs(2)
            .io_timeout_secs(2)
            .build();
        let backend = Ed2kBackend::new(&ed2k);
        let dir = tempdir().unwrap();
        let outcome = backend
            .download(download_request(
                &core,
                dir.path(),
                resource(data.as_slice()),
                CancellationToken::new(),
            ))
            .await
            .unwrap();

        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert!(files[0].checksum_verified);
        let written = std::fs::read(dir.path().join("sample.bin")).unwrap();
        assert_eq!(written.as_slice(), data.as_slice());

        first_handle.await.unwrap();
        second_handle.await.unwrap();
        missing_handle.await.unwrap();
        good_handle.await.unwrap();
    }

    async fn spawn_callback_server(
        data: Arc<Vec<u8>>,
        hash: [u8; 16],
    ) -> (SocketAddrV4, tokio::task::JoinHandle<()>) {
        const LOW_ID: u32 = 0x0012_3456;
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = match listener.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            other => panic!("expected IPv4 listener, got {other}"),
        };
        let handle = tokio::spawn(async move {
            // First connection: the source query, which advertises no port.
            let (mut stream, _) = listener.accept().await.unwrap();
            let login = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(login.opcode, opcode::LOGIN_REQUEST);
            assert_eq!(
                u16::from_le_bytes(login.payload[20..22].try_into().unwrap()),
                0
            );
            wire::write_packet(&mut stream, &id_change(0x0102_0304))
                .await
                .unwrap();
            let query = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(query.opcode, opcode::GET_SOURCES);
            let mut payload = Vec::from(hash);
            payload.push(1);
            payload.extend_from_slice(&LOW_ID.to_le_bytes());
            payload.extend_from_slice(&0_u16.to_le_bytes());
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::FOUND_SOURCES, payload),
            )
            .await
            .unwrap();
            drop(stream);

            // Second connection: the callback login advertises the listener.
            let (mut stream, _) = listener.accept().await.unwrap();
            let login = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(login.opcode, opcode::LOGIN_REQUEST);
            let callback_port = u16::from_le_bytes(login.payload[20..22].try_into().unwrap());
            assert_ne!(callback_port, 0);
            wire::write_packet(&mut stream, &id_change(0x0102_0304))
                .await
                .unwrap();
            let callback = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(callback.opcode, opcode::CALLBACK_REQUEST);
            assert_eq!(callback.payload, LOW_ID.to_le_bytes().to_vec());

            // The server forwards the request; the LowID peer dials back.
            let mut peer = TcpStream::connect(("127.0.0.1", callback_port))
                .await
                .unwrap();
            serve_callback_peer(&mut peer, data, hash, LOW_ID).await;
        });
        (address, handle)
    }

    async fn serve_obfuscated_peer(
        stream: TcpStream,
        data: Arc<Vec<u8>>,
        hash: [u8; 16],
        target_user_hash: [u8; 16],
    ) {
        let mut stream = crate::crypt::CryptStream::new(stream);
        assert!(stream.accept_obfuscated(target_user_hash).await.unwrap());
        let hello = stream.read_packet().await.unwrap();
        assert_eq!(hello.opcode, opcode::HELLO);
        stream
            .write_packet(
                &build_hello_answer(&HelloAnswer {
                    user_hash: [3; 16],
                    client_id: 0x0102_0304,
                    tcp_port: 4662,
                    tags: Vec::new(),
                    server_ip: Ipv4Addr::LOCALHOST,
                    server_port: 4661,
                })
                .unwrap(),
            )
            .await
            .unwrap();
        let info = stream.read_packet().await.unwrap();
        assert_eq!(info.opcode, opcode::EMULE_INFO);
        stream.write_packet(&emule_answer()).await.unwrap();

        let start = stream.read_packet().await.unwrap();
        assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
        stream
            .write_packet(&Packet::new(
                PROTOCOL_EDONKEY,
                opcode::ACCEPT_UPLOAD_REQ,
                Vec::new(),
            ))
            .await
            .unwrap();

        let hashset = stream.read_packet().await.unwrap();
        assert_eq!(hashset.opcode, opcode::HASHSET_REQUEST);
        let part_hashes: Vec<[u8; 16]> = (0..part_count(data.len() as u64))
            .map(|index| {
                let start = index as usize * PART_SIZE as usize;
                let end = (start + PART_SIZE as usize).min(data.len());
                *md4_bytes(&data[start..end]).as_bytes()
            })
            .collect();
        let mut answer = Vec::from(hash);
        answer.extend_from_slice(&(part_hashes.len() as u16).to_le_bytes());
        for part in &part_hashes {
            answer.extend_from_slice(part);
        }
        stream
            .write_packet(&Packet::new(
                PROTOCOL_EDONKEY,
                opcode::HASHSET_ANSWER,
                answer,
            ))
            .await
            .unwrap();

        while let Ok(request) = stream.read_packet().await {
            if request.protocol == PROTOCOL_EDONKEY && request.opcode == opcode::REQUEST_PARTS {
                let start =
                    u32::from_le_bytes(request.payload[16..20].try_into().unwrap()) as usize;
                let end = u32::from_le_bytes(request.payload[28..32].try_into().unwrap()) as usize;
                let mut payload = Vec::from(hash);
                payload.extend_from_slice(&(start as u32).to_le_bytes());
                payload.extend_from_slice(&(end as u32).to_le_bytes());
                payload.extend_from_slice(&data[start..end]);
                stream
                    .write_packet(&Packet::new(
                        PROTOCOL_EDONKEY,
                        opcode::SENDING_PART,
                        payload,
                    ))
                    .await
                    .unwrap();
            }
        }
    }

    async fn serve_callback_peer(
        stream: &mut tokio::net::TcpStream,
        data: Arc<Vec<u8>>,
        hash: [u8; 16],
        client_id: u32,
    ) {
        let hello = Hello {
            user_hash: [6; 16],
            client_id,
            tcp_port: 4662,
            tags: Vec::new(),
            server_ip: Ipv4Addr::LOCALHOST,
            server_port: 4661,
        };
        wire::write_packet(stream, &build_hello(&hello).unwrap())
            .await
            .unwrap();
        let info = wire::read_packet(stream).await.unwrap();
        assert_eq!(info.protocol, PROTOCOL_EMULE);
        assert_eq!(info.opcode, opcode::EMULE_INFO);
        let answer = wire::read_packet(stream).await.unwrap();
        assert_eq!(answer.opcode, opcode::HELLO_ANSWER);
        wire::write_packet(stream, &emule_answer()).await.unwrap();

        let start = wire::read_packet(stream).await.unwrap();
        assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
        wire::write_packet(
            stream,
            &Packet::new(PROTOCOL_EDONKEY, opcode::ACCEPT_UPLOAD_REQ, Vec::new()),
        )
        .await
        .unwrap();

        let hashset = wire::read_packet(stream).await.unwrap();
        assert_eq!(hashset.opcode, opcode::HASHSET_REQUEST);
        let part_hashes: Vec<[u8; 16]> = (0..part_count(data.len() as u64))
            .map(|index| {
                let start = index as usize * PART_SIZE as usize;
                let end = (start + PART_SIZE as usize).min(data.len());
                *md4_bytes(&data[start..end]).as_bytes()
            })
            .collect();
        let mut answer = Vec::from(hash);
        answer.extend_from_slice(&(part_hashes.len() as u16).to_le_bytes());
        for part in &part_hashes {
            answer.extend_from_slice(part);
        }
        wire::write_packet(
            stream,
            &Packet::new(PROTOCOL_EDONKEY, opcode::HASHSET_ANSWER, answer),
        )
        .await
        .unwrap();

        while let Ok(request) = wire::read_packet(stream).await {
            if request.protocol == PROTOCOL_EDONKEY && request.opcode == opcode::REQUEST_PARTS {
                let start =
                    u32::from_le_bytes(request.payload[16..20].try_into().unwrap()) as usize;
                let end = u32::from_le_bytes(request.payload[28..32].try_into().unwrap()) as usize;
                let mut payload = Vec::from(hash);
                payload.extend_from_slice(&(start as u32).to_le_bytes());
                payload.extend_from_slice(&(end as u32).to_le_bytes());
                payload.extend_from_slice(&data[start..end]);
                wire::write_packet(
                    stream,
                    &Packet::new(PROTOCOL_EDONKEY, opcode::SENDING_PART, payload),
                )
                .await
                .unwrap();
            }
        }
    }

    #[tokio::test]
    async fn downloads_a_low_id_source_through_a_server_callback() {
        let data: Vec<u8> = (0..200_000).map(|index| (index % 251) as u8).collect();
        let data = Arc::new(data);
        let hash = *hash_bytes(data.as_slice()).as_bytes();
        let (server, server_handle) = spawn_callback_server(Arc::clone(&data), hash).await;

        let core = CoreConfig::default();
        let ed2k = Ed2kConfig::builder()
            .servers([server.to_string()])
            .connect_timeout_secs(2)
            .io_timeout_secs(2)
            .callback_timeout_secs(5)
            .build();
        let backend = Ed2kBackend::new(&ed2k);
        let dir = tempdir().unwrap();
        let outcome = backend
            .download(download_request(
                &core,
                dir.path(),
                resource(data.as_slice()),
                CancellationToken::new(),
            ))
            .await
            .unwrap();

        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert!(files[0].checksum_verified);
        let written = std::fs::read(dir.path().join("sample.bin")).unwrap();
        assert_eq!(written.as_slice(), data.as_slice());

        server_handle.await.unwrap();
    }

    #[tokio::test]
    async fn downloads_from_an_obfuscated_direct_source() {
        let data: Vec<u8> = (0..200_000).map(|index| (index % 251) as u8).collect();
        let data = Arc::new(data);
        let hash = *hash_bytes(data.as_slice()).as_bytes();
        let target_user_hash = [0x42; 16];
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = match listener.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            other => panic!("expected IPv4 listener, got {other}"),
        };
        let peer_data = Arc::clone(&data);
        let mock = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            serve_obfuscated_peer(stream, peer_data, hash, target_user_hash).await;
        });

        let core = CoreConfig::default();
        let backend = Ed2kBackend::new(&Ed2kConfig::default());
        let dir = tempdir().unwrap();
        let request = download_request(
            &core,
            dir.path(),
            resource(data.as_slice()),
            CancellationToken::new(),
        );
        let metadata = parse_metadata(&request.resource.metadata).unwrap();
        let temp_file = dir.path().join("data.part");
        backend
            .download_from_peer(
                DirectSource {
                    address: address.into(),
                    user_hash: Some(target_user_hash),
                    crypt_options: Some(0x01),
                },
                &metadata,
                &request,
                &temp_file,
                "sample.bin",
                false,
                None,
                None,
                &RateLimiters::default(),
                &SourceSink::default(),
            )
            .await
            .unwrap();
        assert_eq!(std::fs::read(&temp_file).unwrap(), data.as_slice());
        mock.await.unwrap();
    }

    #[tokio::test]
    async fn discovers_sources_through_source_exchange2() {
        let data: Vec<u8> = (0..1000).map(|index| (index % 251) as u8).collect();
        let data = Arc::new(data);
        let hash = *hash_bytes(data.as_slice()).as_bytes();

        let (secondary, secondary_handle) = spawn_peer(Arc::clone(&data), hash, true, None).await;
        let (primary, primary_handle) = spawn_source_exchange_peer(hash, secondary).await;
        let (server, server_handle) = spawn_server(primary, hash).await;

        let (config, ed2k) = config_for(server);
        let backend = Ed2kBackend::new(&ed2k);
        let dir = tempdir().unwrap();
        let outcome = backend
            .download(download_request(
                &config,
                dir.path(),
                resource(data.as_slice()),
                CancellationToken::new(),
            ))
            .await
            .unwrap();

        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert!(files[0].checksum_verified);
        let written = std::fs::read(dir.path().join("sample.bin")).unwrap();
        assert_eq!(written.as_slice(), data.as_slice());

        server_handle.await.unwrap();
        primary_handle.await.unwrap();
        secondary_handle.await.unwrap();
    }

    async fn spawn_repairing_peer(
        data: Arc<Vec<u8>>,
        hash: [u8; 16],
        master: [u8; 20],
    ) -> (SocketAddrV4, tokio::task::JoinHandle<()>) {
        let size = data.len() as u64;
        let md4_parts: Vec<[u8; 16]> = (0..part_count(size))
            .map(|index| {
                let start = index as usize * PART_SIZE as usize;
                let end = (start + PART_SIZE as usize).min(data.len());
                *md4_bytes(&data[start..end]).as_bytes()
            })
            .collect();
        let aich_parts = crate::aich::part_hashes(&data);
        let part0_end = (PART_SIZE as usize).min(data.len());
        let part0_blocks = crate::aich::block_hashes(&data[..part0_end]);

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = match listener.local_addr().unwrap() {
            SocketAddr::V4(address) => address,
            other => panic!("expected IPv4 listener, got {other}"),
        };
        let handle = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let hello = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(hello.opcode, opcode::HELLO);
            wire::write_packet(
                &mut stream,
                &build_hello_answer(&HelloAnswer {
                    user_hash: [1; 16],
                    client_id: 0x0102_0304,
                    tcp_port: 4662,
                    tags: Vec::new(),
                    server_ip: Ipv4Addr::LOCALHOST,
                    server_port: 4661,
                })
                .unwrap(),
            )
            .await
            .unwrap();

            let info = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(info.opcode, opcode::EMULE_INFO);
            wire::write_packet(
                &mut stream,
                &build_emule_info(
                    &EmuleInfo {
                        client_version: 1,
                        protocol_version: 1,
                        tags: Vec::new(),
                    },
                    true,
                )
                .unwrap(),
            )
            .await
            .unwrap();

            let start = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(start.opcode, opcode::START_UPLOAD_REQ);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::ACCEPT_UPLOAD_REQ, Vec::new()),
            )
            .await
            .unwrap();

            let hashset = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(hashset.protocol, PROTOCOL_EMULE);
            assert_eq!(hashset.opcode, opcode::HASHSET_REQUEST2);
            let mut answer = vec![0x07];
            answer.extend_from_slice(&hash);
            answer.extend_from_slice(&size.to_le_bytes());
            answer.extend_from_slice(&master);
            answer.push(0x03);
            answer.extend_from_slice(&hash);
            answer.extend_from_slice(&(md4_parts.len() as u16).to_le_bytes());
            for part in &md4_parts {
                answer.extend_from_slice(part);
            }
            answer.extend_from_slice(&master);
            answer.extend_from_slice(&(aich_parts.len() as u16).to_le_bytes());
            for part in &aich_parts {
                answer.extend_from_slice(part);
            }
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EMULE, opcode::HASHSET_ANSWER2, answer),
            )
            .await
            .unwrap();

            let mut block_start = 0_usize;
            let mut first_block = true;
            while block_start < part0_end {
                let block_end = (block_start + BLOCK_SIZE as usize).min(part0_end);
                let request = wire::read_packet(&mut stream).await.unwrap();
                assert_eq!(request.opcode, opcode::REQUEST_PARTS);
                let requested_start =
                    u32::from_le_bytes(request.payload[16..20].try_into().unwrap()) as usize;
                let requested_end =
                    u32::from_le_bytes(request.payload[28..32].try_into().unwrap()) as usize;
                assert_eq!((requested_start, requested_end), (block_start, block_end));

                let mut block = data[block_start..block_end].to_vec();
                if first_block {
                    block[0] ^= 0xFF;
                    first_block = false;
                }
                let mut payload = Vec::from(hash);
                payload.extend_from_slice(&(block_start as u32).to_le_bytes());
                payload.extend_from_slice(&(block_end as u32).to_le_bytes());
                payload.extend_from_slice(&block);
                wire::write_packet(
                    &mut stream,
                    &Packet::new(PROTOCOL_EDONKEY, opcode::SENDING_PART, payload),
                )
                .await
                .unwrap();
                block_start = block_end;
            }

            let recovery_request = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(recovery_request.protocol, PROTOCOL_EDONKEY);
            assert_eq!(recovery_request.opcode, opcode::AICH_REQUEST);
            assert_eq!(recovery_request.payload.len(), 38);

            let mut recovery = Vec::from(hash);
            recovery.extend_from_slice(&0_u16.to_le_bytes());
            recovery.extend_from_slice(&master);
            recovery.extend_from_slice(&((1 + part0_blocks.len()) as u16).to_le_bytes());
            recovery.extend_from_slice(&2_u16.to_le_bytes());
            recovery.extend_from_slice(&aich_parts[1]);
            for (index, block_hash) in part0_blocks.iter().enumerate() {
                recovery.extend_from_slice(&((0x100 + index) as u16).to_le_bytes());
                recovery.extend_from_slice(block_hash);
            }
            recovery.extend_from_slice(&0_u16.to_le_bytes());
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::AICH_ANSWER, recovery),
            )
            .await
            .unwrap();

            let repair_request = wire::read_packet(&mut stream).await.unwrap();
            assert_eq!(repair_request.opcode, opcode::REQUEST_PARTS);
            let repair_start =
                u32::from_le_bytes(repair_request.payload[16..20].try_into().unwrap()) as usize;
            let repair_end =
                u32::from_le_bytes(repair_request.payload[28..32].try_into().unwrap()) as usize;
            assert_eq!((repair_start, repair_end), (0, BLOCK_SIZE as usize));
            let mut payload = Vec::from(hash);
            payload.extend_from_slice(&(repair_start as u32).to_le_bytes());
            payload.extend_from_slice(&(repair_end as u32).to_le_bytes());
            payload.extend_from_slice(&data[repair_start..repair_end]);
            wire::write_packet(
                &mut stream,
                &Packet::new(PROTOCOL_EDONKEY, opcode::SENDING_PART, payload),
            )
            .await
            .unwrap();

            let mut block_start = PART_SIZE as usize;
            while block_start < data.len() {
                let block_end = (block_start + BLOCK_SIZE as usize).min(data.len());
                let request = wire::read_packet(&mut stream).await.unwrap();
                assert_eq!(request.opcode, opcode::REQUEST_PARTS);
                let requested_start =
                    u32::from_le_bytes(request.payload[16..20].try_into().unwrap()) as usize;
                let requested_end =
                    u32::from_le_bytes(request.payload[28..32].try_into().unwrap()) as usize;
                assert_eq!((requested_start, requested_end), (block_start, block_end));
                let mut payload = Vec::from(hash);
                payload.extend_from_slice(&(block_start as u32).to_le_bytes());
                payload.extend_from_slice(&(block_end as u32).to_le_bytes());
                payload.extend_from_slice(&data[block_start..block_end]);
                wire::write_packet(
                    &mut stream,
                    &Packet::new(PROTOCOL_EDONKEY, opcode::SENDING_PART, payload),
                )
                .await
                .unwrap();
                block_start = block_end;
            }
        });
        (address, handle)
    }

    #[tokio::test]
    async fn repairs_a_corrupt_block_with_aich_recovery() {
        let size = PART_SIZE as usize + 1;
        let data: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        let data = Arc::new(data);
        let hash = *hash_bytes(data.as_slice()).as_bytes();
        let root = aich::master_hash(data.as_slice());

        let (peer, peer_handle) = spawn_repairing_peer(Arc::clone(&data), hash, root).await;
        let (server, server_handle) = spawn_server(peer, hash).await;

        let (config, ed2k) = config_for(server);
        let backend = Ed2kBackend::new(&ed2k);
        let dir = tempdir().unwrap();
        let outcome = backend
            .download(download_request(
                &config,
                dir.path(),
                with_aich(resource(data.as_slice()), root),
                CancellationToken::new(),
            ))
            .await
            .unwrap();

        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(dir.path().join("sample.bin")).unwrap(), *data);
        server_handle.await.unwrap();
        peer_handle.await.unwrap();
    }

    #[tokio::test]
    async fn verifies_aich_part_hashes_for_a_multi_part_file() {
        let size = PART_SIZE as usize + 1;
        let data: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        let data = Arc::new(data);
        let hash = *hash_bytes(data.as_slice()).as_bytes();
        let root = aich::master_hash(data.as_slice());

        let (peer, peer_handle) = spawn_peer(Arc::clone(&data), hash, true, Some(root)).await;
        let (server, server_handle) = spawn_server(peer, hash).await;

        let (config, ed2k) = config_for(server);
        let backend = Ed2kBackend::new(&ed2k);
        let dir = tempdir().unwrap();
        let outcome = backend
            .download(download_request(
                &config,
                dir.path(),
                with_aich(resource(data.as_slice()), root),
                CancellationToken::new(),
            ))
            .await
            .unwrap();

        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(dir.path().join("sample.bin")).unwrap(), *data);
        server_handle.await.unwrap();
        peer_handle.await.unwrap();
    }

    #[tokio::test]
    async fn verifies_aich_part_hashes_when_the_size_is_an_exact_part_multiple() {
        // The Red MD4 set has one extra empty trailing part, while the AICH
        // part set only covers real parts. Indexing the AICH flags with the
        // trailing MD4 part index must not panic.
        let size = 2 * PART_SIZE as usize;
        let data: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        let data = Arc::new(data);
        let hash = *hash_bytes(data.as_slice()).as_bytes();
        let root = aich::master_hash(data.as_slice());
        assert_eq!(part_count(size as u64), 3);
        assert_eq!(aich::part_left_flags(size as u64).len(), 2);

        let (peer, peer_handle) = spawn_peer(Arc::clone(&data), hash, true, Some(root)).await;
        let (server, server_handle) = spawn_server(peer, hash).await;

        let (config, ed2k) = config_for(server);
        let backend = Ed2kBackend::new(&ed2k);
        let dir = tempdir().unwrap();
        let outcome = backend
            .download(download_request(
                &config,
                dir.path(),
                with_aich(resource(data.as_slice()), root),
                CancellationToken::new(),
            ))
            .await
            .unwrap();

        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(dir.path().join("sample.bin")).unwrap(), *data);
        server_handle.await.unwrap();
        peer_handle.await.unwrap();
    }

    #[tokio::test]
    async fn downloads_parts_from_multiple_peers_in_parallel() {
        let size = PART_SIZE as usize + 1;
        let data: Vec<u8> = (0..size).map(|index| (index % 251) as u8).collect();
        let data = Arc::new(data);
        let hash = *hash_bytes(data.as_slice()).as_bytes();
        let root = aich::master_hash(data.as_slice());
        let counter_a = Arc::new(AtomicUsize::new(0));
        let counter_b = Arc::new(AtomicUsize::new(0));

        let (peer_a, handle_a) =
            spawn_serving_peer(Arc::clone(&data), hash, root, counter_a.clone()).await;
        let (peer_b, handle_b) =
            spawn_serving_peer(Arc::clone(&data), hash, root, counter_b.clone()).await;
        let (server, server_handle) = spawn_server_multi(vec![peer_a, peer_b], hash).await;

        let (config, mut ed2k) = config_for(server);
        ed2k.peer_limit = Some(2);
        let backend = Ed2kBackend::new(&ed2k);
        let dir = tempdir().unwrap();
        let outcome = backend
            .download(download_request(
                &config,
                dir.path(),
                with_aich(resource(data.as_slice()), root),
                CancellationToken::new(),
            ))
            .await
            .unwrap();

        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(dir.path().join("sample.bin")).unwrap(), *data);
        assert!(counter_a.load(Ordering::Relaxed) > 0, "peer A was not used");
        assert!(counter_b.load(Ordering::Relaxed) > 0, "peer B was not used");
        server_handle.await.unwrap();
        handle_a.await.unwrap();
        handle_b.await.unwrap();
    }
}
