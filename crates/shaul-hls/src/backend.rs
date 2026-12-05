use std::collections::{BTreeMap, HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use aes::Aes128;
use async_trait::async_trait;
use cbc::cipher::{Array, BlockModeDecrypt, KeyIvInit, block_padding::Pkcs7};
use futures_util::stream::{self, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use shaul_core::{
    BackendCapabilities, ByteRange, Checksum, ContentCache, DownloadBackend, DownloadOutcome,
    DownloadRequest, Error, EventKind, EventSink, FileOutcome, FileResume, RequestOptions,
    ResolvedOptions, Resource, ResourceFile, ResourceKind, Result, VerifyMode, ensure_free_space,
    metrics, part_path,
};
use shaul_http::HttpBackend;
use shaul_http::segment::{
    CheckpointWriter, apply_conflict_policy, concat, copy_file, create_dir_all, emit_progress,
    ensure_parent, options_for_origin, origin_url, path_for_manifest, relative_path,
    remove_dir_all_if_exists, remove_if_exists, request_for_origin, resolve_final_path,
    resumed_bytes, scan_completed, segment_name, segment_path, stored_state, total_bytes,
};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use url::Url;

use crate::client::HlsClient;
use crate::parser::{AUDIO_URI_KEY, HLS_PROTOCOL, validate_live_media, validate_media};
use crate::playlist::{
    ByteRange as HlsByteRange, MediaPlaylist, Part, Playlist, Segment, fingerprint,
};
use crate::remux::{FfmpegRemuxer, Remuxer};

const STATE_KEY: &str = "hls.state";
const TEMP_DIR_KEY: &str = "hls.temp_dir";
const AUDIO_TEMP_DIR_KEY: &str = "hls.audio_temp_dir";
const LIVE_KEY: &str = "hls.live";
const ORIGIN_KEY: &str = "hls.origin";
const SEGMENT_DIR_SUFFIX: &str = ".shaul.hls.parts";
const VIDEO_TRACK_NAME: &str = "video.track";
const AUDIO_TRACK_NAME: &str = "audio.track";
const INIT_NAME: &str = "init.bin";
const INIT_ENC_NAME: &str = "init.enc";

struct AudioTrack {
    text: String,
    media: MediaPlaylist,
}

/// Alternate audio recorded alongside a live video playlist.
struct LiveAudio {
    url: Url,
    request: RequestOptions,
    media: MediaPlaylist,
    keys: HashMap<Url, [u8; 16]>,
    dir: PathBuf,
    init_path: Option<PathBuf>,
    seen: HashSet<u64>,
    seen_parts: HashSet<Url>,
    part_records: HashMap<u64, Vec<RecordedPart>>,
    recorded_sequences: HashSet<u64>,
    chunks: Vec<String>,
    last_sequence: Option<u64>,
}

/// HLS backend. Segments are downloaded concurrently through a shared
/// [`HttpBackend`] and concatenated into one output file.
#[derive(Clone)]
pub struct HlsBackend {
    client: Arc<HlsClient>,
    http: HttpBackend,
    remuxer: Arc<dyn Remuxer>,
}

impl HlsBackend {
    /// Creates an HLS backend that uses `client` for playlists and `http` for
    /// segment transfers.
    pub fn new(client: Arc<HlsClient>, http: HttpBackend) -> Self {
        Self {
            client,
            http,
            remuxer: Arc::new(FfmpegRemuxer::from_environment()),
        }
    }

    /// Overrides the `ffmpeg` executable used to mux a separate audio
    /// rendition into the video output.
    pub fn with_ffmpeg(mut self, binary: impl Into<PathBuf>) -> Self {
        self.remuxer = Arc::new(FfmpegRemuxer::new(binary));
        self
    }

    async fn load_audio_track(
        &self,
        request: &DownloadRequest,
        file: &ResourceFile,
        trust_origin: &Url,
    ) -> Result<Option<AudioTrack>> {
        let Some(raw) = file
            .metadata
            .get(AUDIO_URI_KEY)
            .or_else(|| request.resource.metadata.get(AUDIO_URI_KEY))
        else {
            return Ok(None);
        };
        let uri = Url::parse(raw)
            .map_err(|error| Error::Backend(format!("invalid HLS audio URI: {error}")))?;
        let audio_request = request_for_origin(&request.options.request, trust_origin, &uri);
        let (text, media_url) = self
            .client
            .fetch_text(&uri, &audio_request, &request.cancel)
            .await?;
        let playlist = Playlist::parse(&media_url, &text)?;
        let Playlist::Media(media) = playlist else {
            return Err(Error::Backend(
                "HLS audio rendition does not point to a media playlist".to_string(),
            ));
        };
        validate_media(&media)?;
        Ok(Some(AudioTrack { text, media }))
    }

    async fn load_live_audio_track(
        &self,
        request: &DownloadRequest,
        file: &ResourceFile,
        trust_origin: &Url,
    ) -> Result<Option<(Url, MediaPlaylist)>> {
        let Some(raw) = file
            .metadata
            .get(AUDIO_URI_KEY)
            .or_else(|| request.resource.metadata.get(AUDIO_URI_KEY))
        else {
            return Ok(None);
        };
        let uri = Url::parse(raw)
            .map_err(|error| Error::Backend(format!("invalid HLS audio URI: {error}")))?;
        let audio_request = request_for_origin(&request.options.request, trust_origin, &uri);
        let (text, media_url) = self
            .client
            .fetch_text(&uri, &audio_request, &request.cancel)
            .await?;
        let playlist = Playlist::parse(&media_url, &text)?;
        let Playlist::Media(media) = playlist else {
            return Err(Error::Backend(
                "HLS audio rendition does not point to a media playlist".to_string(),
            ));
        };
        validate_live_media(&media)?;
        Ok(Some((media_url, media)))
    }

    #[allow(clippy::too_many_arguments)]
    async fn record_live_audio(
        &self,
        request: &DownloadRequest,
        trust_origin: &Url,
        audio: &mut LiveAudio,
        progress: &Arc<AtomicU64>,
        relative: &str,
        segment_events: &EventSink,
        writer: &Arc<Mutex<CheckpointWriter>>,
    ) -> Result<()> {
        if let Some(last) = audio.last_sequence
            && let Some(first) = audio.media.segments.first()
            && first.sequence > last.saturating_add(1)
        {
            return Err(Error::Backend(format!(
                "live HLS audio window advanced past unrecorded segments (last recorded {last}, \
                 playlist starts at {})",
                first.sequence
            )));
        }
        let parts_active = !audio.media.parts.is_empty() || !audio.part_records.is_empty();
        if parts_active {
            let mut batch = Vec::new();
            for segment in &audio.media.segments {
                if audio.seen.contains(&segment.sequence) {
                    continue;
                }
                if let Some(records) = audio.part_records.get(&segment.sequence) {
                    let recorded: f64 = records.iter().map(|record| record.duration).sum();
                    let tolerance = audio.media.part_target.unwrap_or(0.001).max(0.001);
                    if recorded + tolerance >= segment.duration {
                        audio.seen.insert(segment.sequence);
                        audio.recorded_sequences.insert(segment.sequence);
                        audio.last_sequence = Some(
                            audio
                                .last_sequence
                                .map_or(segment.sequence, |last| last.max(segment.sequence)),
                        );
                        continue;
                    }
                    let _ = rollback_parts(
                        segment.sequence,
                        &mut audio.part_records,
                        &mut audio.seen_parts,
                        &mut audio.chunks,
                        &audio.dir,
                    )
                    .await;
                }
                batch.push(segment.clone());
            }
            if !batch.is_empty() {
                let downloaded = self
                    .download_live_segments_batch(
                        request,
                        trust_origin,
                        batch,
                        &audio.dir,
                        &audio.keys,
                        segment_events,
                        progress,
                        relative,
                    )
                    .await?;
                for (sequence, _, _) in downloaded {
                    audio.seen.insert(sequence);
                    audio.recorded_sequences.insert(sequence);
                    audio.chunks.push(live_segment_name(sequence));
                    audio.last_sequence = Some(
                        audio
                            .last_sequence
                            .map_or(sequence, |last| last.max(sequence)),
                    );
                }
                writer
                    .lock()
                    .await
                    .save_progress(request, progress.load(Ordering::Relaxed))
                    .await?;
            }

            let sequence = audio.media.parts_sequence;
            let part_batch: Vec<(usize, Part)> = audio
                .media
                .parts
                .iter()
                .enumerate()
                .filter(|(_, part)| !part.gap && !audio.seen_parts.contains(&part.uri))
                .map(|(index, part)| (index, part.clone()))
                .collect();
            if !part_batch.is_empty() {
                let concurrency = request.options.connections.max(1).min(part_batch.len());
                let audio_dir = &audio.dir;
                let audio_keys = &audio.keys;
                let mut results = stream::iter(part_batch.into_iter().enumerate())
                    .map(|(position, (index, part)): (usize, (usize, Part))| {
                        let name = live_part_name(sequence, index);
                        let segment = Segment {
                            uri: part.uri.clone(),
                            duration: part.duration,
                            byte_range: part.byte_range,
                            discontinuity: false,
                            key: part.key.clone(),
                            sequence,
                        };
                        let options =
                            options_for_origin(&request.options, trust_origin, &segment.uri);
                        let segment_events = segment_events.clone();
                        async move {
                            let size = self
                                .download_live_segment_named(
                                    request,
                                    &options,
                                    &segment,
                                    audio_dir,
                                    audio_keys,
                                    &segment_events,
                                    &name,
                                )
                                .await?;
                            Ok::<_, Error>((position, part, name, size))
                        }
                    })
                    .buffer_unordered(concurrency)
                    .try_collect::<Vec<_>>()
                    .await?;
                results.sort_by_key(|(position, _, _, _)| *position);
                for (_, part, name, size) in results {
                    audio.seen_parts.insert(part.uri.clone());
                    audio
                        .part_records
                        .entry(sequence)
                        .or_default()
                        .push(RecordedPart {
                            url: part.uri,
                            file: name.clone(),
                            duration: part.duration,
                        });
                    audio.chunks.push(name);
                    audio.recorded_sequences.insert(sequence);
                    audio.last_sequence = Some(
                        audio
                            .last_sequence
                            .map_or(sequence, |last| last.max(sequence)),
                    );
                    let current = progress.fetch_add(size, Ordering::Relaxed) + size;
                    request.events.emit(EventKind::Progress {
                        task_id: request.task_id,
                        file: relative.to_string(),
                        downloaded_bytes: current,
                        total_bytes: None,
                    });
                }
                writer
                    .lock()
                    .await
                    .save_progress(request, progress.load(Ordering::Relaxed))
                    .await?;
            }
            return Ok(());
        }

        let new_segments: Vec<Segment> = audio
            .media
            .segments
            .iter()
            .filter(|segment| !audio.seen.contains(&segment.sequence))
            .cloned()
            .collect();
        if new_segments.is_empty() {
            return Ok(());
        }
        let concurrency = request.options.connections.max(1).min(new_segments.len());
        let audio_dir = &audio.dir;
        let audio_keys = &audio.keys;
        let mut results = stream::iter(new_segments.into_iter().enumerate())
            .map(|(position, segment)| {
                let options = options_for_origin(&request.options, trust_origin, &segment.uri);
                let segment_events = segment_events.clone();
                async move {
                    let sequence = segment.sequence;
                    let size = self
                        .download_live_segment(
                            request,
                            &options,
                            &segment,
                            audio_dir,
                            audio_keys,
                            &segment_events,
                        )
                        .await?;
                    Ok::<_, Error>((position, sequence, size))
                }
            })
            .buffer_unordered(concurrency)
            .try_collect::<Vec<_>>()
            .await?;
        results.sort_by_key(|(position, _, _)| *position);
        for (_, sequence, size) in results {
            audio.seen.insert(sequence);
            audio.recorded_sequences.insert(sequence);
            audio.chunks.push(live_segment_name(sequence));
            audio.last_sequence = Some(
                audio
                    .last_sequence
                    .map_or(sequence, |last| last.max(sequence)),
            );
            let current = progress.fetch_add(size, Ordering::Relaxed) + size;
            request.events.emit(EventKind::Progress {
                task_id: request.task_id,
                file: relative.to_string(),
                downloaded_bytes: current,
                total_bytes: None,
            });
        }
        writer
            .lock()
            .await
            .save_progress(request, progress.load(Ordering::Relaxed))
            .await?;
        Ok(())
    }

    async fn refresh_live_audio(
        &self,
        request: &DownloadRequest,
        trust_origin: &Url,
        audio: &mut LiveAudio,
    ) -> Result<()> {
        if audio.media.end_list {
            return Ok(());
        }
        let blocking = audio.media.can_block_reload;
        let skip = audio.media.can_skip_until.is_some();
        let request_url = if blocking {
            with_reload_params(
                &audio.url,
                blocking_target(&audio.media, &audio.seen_parts, audio.last_sequence),
                skip,
            )
        } else if skip {
            with_reload_params(&audio.url, None, true)
        } else {
            audio.url.clone()
        };
        let fetched = self
            .client
            .fetch_text(&request_url, &audio.request, &request.cancel)
            .await;
        let (text, next_url) = match fetched {
            Ok(value) => value,
            Err(_) if blocking => {
                self.client
                    .fetch_text(&audio.url, &audio.request, &request.cancel)
                    .await?
            }
            Err(error) => return Err(error),
        };
        let next_url = without_reload_hints(&next_url);
        let Playlist::Media(next) = Playlist::parse(&next_url, &text)? else {
            return Err(Error::Backend(
                "live HLS audio URL stopped returning a media playlist".to_string(),
            ));
        };
        validate_live_media(&next)?;
        if !same_init(&audio.media, &next) {
            return Err(Error::Backend(
                "live HLS audio initialization segment changed during capture".to_string(),
            ));
        }
        self.extend_keys(&next, request, trust_origin, &mut audio.keys)
            .await?;
        if next_url != audio.url {
            audio.url = next_url;
            audio.request = request_for_origin(&request.options.request, trust_origin, &audio.url);
        }
        audio.media = next;
        Ok(())
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_audio_track(
        &self,
        request: &DownloadRequest,
        trust_origin: &Url,
        media: &MediaPlaylist,
        temp_dir: &Path,
        completed: &[usize],
        progress: &Arc<AtomicU64>,
        writer: &Arc<Mutex<CheckpointWriter>>,
        relative: &str,
        segment_events: &EventSink,
    ) -> Result<()> {
        let keys = Arc::new(self.fetch_keys(media, request, trust_origin).await?);
        decrypt_cached_segments(media, &keys, temp_dir).await?;
        let init_path = media.init.as_ref().map(|_| temp_dir.join(INIT_NAME));
        let init_done = match &init_path {
            Some(path) => tokio::fs::try_exists(path).await.unwrap_or(false),
            None => true,
        };
        if media.init.is_some() && !init_done {
            let plaintext_size = self
                .download_init(
                    request,
                    trust_origin,
                    media,
                    temp_dir,
                    &keys,
                    segment_events,
                )
                .await?;
            let current = progress.fetch_add(plaintext_size, Ordering::Relaxed) + plaintext_size;
            emit_progress(request, relative, progress);
            writer.lock().await.save_progress(request, current).await?;
        }

        let segment_ranges: Vec<Option<ByteRange>> = media
            .segments
            .iter()
            .map(|segment| segment.byte_range.map(core_range).transpose())
            .collect::<Result<_>>()?;
        let pending: Vec<usize> = (0..media.segments.len())
            .filter(|index| !completed.contains(index))
            .collect();
        if pending.is_empty() {
            return Ok(());
        }
        let concurrency = request.options.connections.max(1).min(pending.len());
        let http = &self.http;
        let request_ref = request;
        let temp_dir_ref = temp_dir.to_path_buf();
        let segment_events = segment_events.clone();
        let progress = progress.clone();
        let relative = relative.to_string();
        let writer = writer.clone();
        let segment_ranges_ref = &segment_ranges;
        stream::iter(pending)
            .map(|index| {
                let url = media.segments[index].uri.clone();
                let key = media.segments[index].key.clone();
                let sequence = media.segments[index].sequence;
                let range = segment_ranges_ref[index];
                let download_name = if key.is_some() {
                    encrypted_segment_name(index)
                } else {
                    segment_name(index)
                };
                let options = options_for_origin(&request_ref.options, trust_origin, &url);
                let segment_events = segment_events.clone();
                let progress = progress.clone();
                let relative = relative.clone();
                let temp_dir = temp_dir_ref.clone();
                let writer = writer.clone();
                let keys = keys.clone();
                async move {
                    let downloaded_size = download_one(
                        http,
                        request_ref,
                        &options,
                        &url,
                        &temp_dir,
                        &download_name,
                        range,
                        &segment_events,
                    )
                    .await?;
                    let plaintext_size = if let Some(key) = &key {
                        let key_bytes = keys.get(&key.uri).ok_or_else(|| {
                            Error::Backend("HLS segment key was not fetched".to_string())
                        })?;
                        let iv = key.iv.unwrap_or_else(|| sequence_iv(sequence));
                        let encrypted = encrypted_segment_path(&temp_dir, index);
                        let output = segment_path(&temp_dir, index);
                        decrypt_file(&encrypted, &output, key_bytes, &iv).await?;
                        let _ = tokio::fs::remove_file(&encrypted).await;
                        tokio::fs::metadata(&output).await?.len()
                    } else {
                        downloaded_size
                    };
                    let current =
                        progress.fetch_add(plaintext_size, Ordering::Relaxed) + plaintext_size;
                    request_ref.events.emit(EventKind::Progress {
                        task_id: request_ref.task_id,
                        file: relative,
                        downloaded_bytes: current,
                        total_bytes: None,
                    });
                    writer
                        .lock()
                        .await
                        .save_progress(request_ref, current)
                        .await?;
                    Ok::<usize, Error>(index)
                }
            })
            .buffer_unordered(concurrency)
            .try_collect::<Vec<_>>()
            .await?;
        Ok(())
    }

    async fn fetch_keys(
        &self,
        media: &MediaPlaylist,
        request: &DownloadRequest,
        trust_origin: &Url,
    ) -> Result<HashMap<Url, [u8; 16]>> {
        let mut keys = HashMap::new();
        self.extend_keys(media, request, trust_origin, &mut keys)
            .await?;
        Ok(keys)
    }

    async fn extend_keys(
        &self,
        media: &MediaPlaylist,
        request: &DownloadRequest,
        trust_origin: &Url,
        keys: &mut HashMap<Url, [u8; 16]>,
    ) -> Result<()> {
        let mut urls = HashSet::new();
        for segment in &media.segments {
            if let Some(key) = &segment.key {
                urls.insert(key.uri.clone());
            }
        }
        if let Some(key) = &media.init_key {
            urls.insert(key.uri.clone());
        }
        for url in urls {
            if keys.contains_key(&url) {
                continue;
            }
            let options = request_for_origin(&request.options.request, trust_origin, &url);
            let key = self
                .client
                .fetch_key(&url, &options, &request.cancel)
                .await?;
            keys.insert(url, key);
        }
        Ok(())
    }

    async fn download_init(
        &self,
        request: &DownloadRequest,
        trust_origin: &Url,
        media: &MediaPlaylist,
        temp_dir: &Path,
        keys: &HashMap<Url, [u8; 16]>,
        events: &EventSink,
    ) -> Result<u64> {
        let Some(init_url) = &media.init else {
            return Err(Error::Backend(
                "HLS playlist has no initialization segment".to_string(),
            ));
        };
        let options = options_for_origin(&request.options, trust_origin, init_url);
        let range = media.init_byte_range.map(core_range).transpose()?;
        if let Some(init_key) = &media.init_key {
            download_one(
                &self.http,
                request,
                &options,
                init_url,
                temp_dir,
                INIT_ENC_NAME,
                range,
                events,
            )
            .await?;
            let key_bytes = keys.get(&init_key.uri).ok_or_else(|| {
                Error::Backend("HLS initialization key was not fetched".to_string())
            })?;
            let iv = init_key.iv.ok_or_else(|| {
                Error::Backend("encrypted #EXT-X-MAP without an IV is not supported".to_string())
            })?;
            let encrypted = temp_dir.join(INIT_ENC_NAME);
            let output = temp_dir.join(INIT_NAME);
            decrypt_file(&encrypted, &output, key_bytes, &iv).await?;
            let _ = tokio::fs::remove_file(&encrypted).await;
            Ok(tokio::fs::metadata(&output).await?.len())
        } else {
            download_one(
                &self.http, request, &options, init_url, temp_dir, INIT_NAME, range, events,
            )
            .await
        }
    }
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ResumeState {
    fingerprint: String,
    segment_count: usize,
    #[serde(default)]
    audio_fingerprint: Option<String>,
    #[serde(default)]
    audio_segment_count: usize,
}

/// Source-addressed key for the assembled HLS output.
fn keyed_cache_key(state: &ResumeState, extension: &str) -> String {
    let state = serde_json::to_string(state).unwrap_or_default();
    format!("hls:v1:{}:{extension}:{state}", env!("CARGO_PKG_VERSION"))
}

#[async_trait]
impl DownloadBackend for HlsBackend {
    fn name(&self) -> &'static str {
        HLS_PROTOCOL
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::new(false, true, false)
    }

    fn supports(&self, resource: &Resource) -> bool {
        matches!(
            &resource.kind,
            ResourceKind::Custom { protocol } if protocol == HLS_PROTOCOL
        )
    }

    async fn download(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
        if request.resource.files.len() != 1 {
            return Err(Error::Backend(
                "HLS resources must contain exactly one file".to_string(),
            ));
        }
        let file = request.resource.files[0].clone();
        if !request.options.mirrors.is_empty() {
            request.events.emit(EventKind::Warning {
                task_id: Some(request.task_id),
                message: "mirror fallback is not supported for HLS tasks".to_string(),
            });
        }
        let key = file.url.as_str().to_string();
        let checksum = request
            .options
            .checksum
            .clone()
            .or_else(|| file.checksum.clone());
        if request.options.verify == VerifyMode::Require && checksum.is_none() {
            return Err(Error::ChecksumMissing);
        }

        let trust_origin = request
            .resource
            .metadata
            .get(ORIGIN_KEY)
            .and_then(|value| Url::parse(value).ok())
            .unwrap_or_else(|| origin_url(&file.url));
        let playlist_request =
            request_for_origin(&request.options.request, &trust_origin, &file.url);
        let (text, media_url) = self
            .client
            .fetch_text(&file.url, &playlist_request, &request.cancel)
            .await?;
        let playlist = Playlist::parse(&media_url, &text)?;
        let Playlist::Media(media) = playlist else {
            return Err(Error::Backend(
                "HLS resource does not point to a media playlist".to_string(),
            ));
        };
        if media.is_vod() {
            validate_media(&media)?;
        } else {
            validate_live_media(&media)?;
            return self
                .download_live(request, file, checksum, trust_origin, media_url, media)
                .await;
        }
        let audio = if request.options.mux_audio {
            self.load_audio_track(&request, &file, &trust_origin)
                .await?
        } else {
            None
        };

        let extension = if media.init.is_some() { "mp4" } else { "ts" };
        let (base_final, _) = resolve_final_path(&request, &file, extension)?;
        let base_manifest = path_for_manifest(&request.destination, &base_final);
        let base_temp_dir = request.destination.join(format!(
            "{}{SEGMENT_DIR_SUFFIX}",
            relative_path(&request.destination, &base_final)
        ));
        let stored = request
            .resume
            .as_ref()
            .and_then(|resume| resume.files.get(&key).cloned())
            .filter(FileResume::has_safe_final_path);
        // While the partial segment directory proves this task owns the
        // resume state, keep the stored output path even when --rename is
        // set; renaming would move the temp directory and lose the segments.
        let resume_path_matches = stored
            .as_ref()
            .is_some_and(|stored| stored.final_path == base_manifest);
        let final_path = if resume_path_matches && tokio::fs::try_exists(&base_temp_dir).await? {
            base_final
        } else {
            apply_conflict_policy(base_final, &request.options).await?
        };
        let relative = relative_path(&request.destination, &final_path);
        let part = part_path(&final_path);
        let temp_relative = format!("{relative}{SEGMENT_DIR_SUFFIX}");
        let temp_dir = request.destination.join(&temp_relative);
        let audio_temp_relative = audio
            .as_ref()
            .map(|_| format!("{relative}.audio{SEGMENT_DIR_SUFFIX}"));
        let audio_temp_dir = audio_temp_relative
            .as_ref()
            .map(|relative| request.destination.join(relative));
        let segment_count = media.segments.len();
        let audio_segment_count = audio.as_ref().map_or(0, |audio| audio.media.segments.len());
        let current_state = ResumeState {
            fingerprint: fingerprint(&text),
            segment_count,
            audio_fingerprint: audio.as_ref().map(|audio| fingerprint(&audio.text)),
            audio_segment_count,
        };
        let expected_final = path_for_manifest(&request.destination, &final_path);
        let can_resume = stored
            .as_ref()
            .is_some_and(|stored| stored.final_path == expected_final)
            && stored_state(stored.as_ref(), STATE_KEY).is_some_and(|state: ResumeState| {
                state.fingerprint == current_state.fingerprint
                    && state.segment_count == current_state.segment_count
                    && state.audio_fingerprint == current_state.audio_fingerprint
                    && state.audio_segment_count == current_state.audio_segment_count
            });
        if let Some(stored) = &stored {
            // The output path (and therefore the temp directory name) can
            // change if --output changed or the playlist switched between TS
            // and fMP4. Remove the old segment directory instead of leaking it.
            let old_temp = request
                .destination
                .join(format!("{}{SEGMENT_DIR_SUFFIX}", stored.final_path));
            if old_temp != temp_dir {
                remove_dir_all_if_exists(&old_temp).await?;
            }
            if let Some(old_relative) = stored.metadata.get(AUDIO_TEMP_DIR_KEY) {
                let old_audio = request.destination.join(old_relative);
                if Some(&old_audio) != audio_temp_dir.as_ref() {
                    remove_dir_all_if_exists(&old_audio).await?;
                }
            }
        }
        if !can_resume {
            remove_dir_all_if_exists(&temp_dir).await?;
            if let Some(audio_temp_dir) = &audio_temp_dir {
                remove_dir_all_if_exists(audio_temp_dir).await?;
            }
        }
        let cache_key = (request.options.content_cache
            && request.options.verify != VerifyMode::Disabled)
            .then(|| keyed_cache_key(&current_state, extension));
        if !can_resume && let Some(key) = &cache_key {
            match ContentCache::new(&request.options.content_cache_dir) {
                Ok(cache) => match cache.lookup_keyed(key).await {
                    Ok(Some(entry)) => {
                        match cache
                            .materialize(&entry.path, &final_path, entry.size)
                            .await
                        {
                            Ok(()) => {
                                request
                                    .events
                                    .telemetry()
                                    .counter(metrics::CACHE_HITS, 1, &[]);
                                request.events.telemetry().counter(
                                    metrics::CACHE_BYTES,
                                    entry.size,
                                    &[],
                                );
                                request.events.emit(EventKind::FileStarted {
                                    task_id: request.task_id,
                                    file: relative.clone(),
                                    total_bytes: Some(entry.size),
                                });
                                request.events.emit(EventKind::Progress {
                                    task_id: request.task_id,
                                    file: relative.clone(),
                                    downloaded_bytes: entry.size,
                                    total_bytes: Some(entry.size),
                                });
                                return Ok(DownloadOutcome::Completed(vec![FileOutcome::new(
                                    final_path,
                                    relative,
                                    entry.size,
                                    Some(entry.checksum),
                                    true,
                                )]));
                            }
                            Err(error) => tracing::debug!(
                                path = %entry.path.display(),
                                %error,
                                "could not materialize a cached HLS output"
                            ),
                        }
                    }
                    Ok(None) => request
                        .events
                        .telemetry()
                        .counter(metrics::CACHE_MISSES, 1, &[]),
                    Err(error) => {
                        tracing::debug!(%error, "could not read the HLS output cache")
                    }
                },
                Err(error) => tracing::debug!(%error, "could not open the HLS output cache"),
            }
        }
        create_dir_all(&temp_dir).await?;
        if let Some(audio_temp_dir) = &audio_temp_dir {
            create_dir_all(audio_temp_dir).await?;
        }
        let keys = Arc::new(self.fetch_keys(&media, &request, &trust_origin).await?);
        decrypt_cached_segments(&media, &keys, &temp_dir).await?;

        let completed = if can_resume {
            scan_completed(&temp_dir, segment_count).await
        } else {
            Vec::new()
        };
        let audio_completed = match (&audio, can_resume) {
            (Some(audio), true) => {
                scan_completed(
                    audio_temp_dir.as_ref().expect("audio temp dir"),
                    audio.media.segments.len(),
                )
                .await
            }
            _ => Vec::new(),
        };
        let init_path = media.init.as_ref().map(|_| temp_dir.join(INIT_NAME));
        let init_done = match &init_path {
            Some(path) => tokio::fs::try_exists(path).await.unwrap_or(false),
            None => true,
        };

        request.events.emit(EventKind::FileStarted {
            task_id: request.task_id,
            file: relative.clone(),
            total_bytes: None,
        });
        let mut resumed = resumed_bytes(&temp_dir, &completed, init_path.as_deref()).await?;
        if let Some(audio) = &audio {
            let audio_dir = audio_temp_dir.as_ref().expect("audio temp dir");
            let audio_init = audio.media.init.as_ref().map(|_| audio_dir.join(INIT_NAME));
            resumed += resumed_bytes(audio_dir, &audio_completed, audio_init.as_deref()).await?;
        }
        let progress = Arc::new(AtomicU64::new(resumed));
        emit_progress(&request, &relative, &progress);

        let mut resume_metadata = BTreeMap::from([
            (
                STATE_KEY.to_string(),
                serde_json::to_string(&current_state).map_err(|error| {
                    Error::Backend(format!("could not serialize HLS state: {error}"))
                })?,
            ),
            (TEMP_DIR_KEY.to_string(), temp_relative),
        ]);
        if let Some(relative) = &audio_temp_relative {
            resume_metadata.insert(AUDIO_TEMP_DIR_KEY.to_string(), relative.clone());
        }
        let file_resume = FileResume {
            url: key.clone(),
            final_path: expected_final,
            part_path: path_for_manifest(&request.destination, &part),
            validator: Default::default(),
            total_size: None,
            segment_size: request.options.segment_size,
            completed: Vec::new(),
            checksum: checksum.clone(),
            metadata: resume_metadata,
            updated_at_ms: 0,
        };
        let writer = Arc::new(Mutex::new(CheckpointWriter::new(
            request.resume.clone().unwrap_or_default(),
            file_resume,
            key.clone(),
        )));
        writer
            .lock()
            .await
            .save_progress(&request, progress.load(Ordering::Relaxed))
            .await?;

        let segment_events =
            EventSink::default().with_telemetry(request.events.telemetry().clone());
        if media.init.is_some() && !init_done {
            let plaintext_size = self
                .download_init(
                    &request,
                    &trust_origin,
                    &media,
                    &temp_dir,
                    &keys,
                    &segment_events,
                )
                .await?;
            let current = progress.fetch_add(plaintext_size, Ordering::Relaxed) + plaintext_size;
            emit_progress(&request, &relative, &progress);
            writer.lock().await.save_progress(&request, current).await?;
        }

        let segment_ranges: Vec<Option<ByteRange>> = media
            .segments
            .iter()
            .map(|segment| segment.byte_range.map(core_range).transpose())
            .collect::<Result<_>>()?;
        let pending: Vec<usize> = (0..segment_count)
            .filter(|index| !completed.contains(index))
            .collect();
        if !pending.is_empty() {
            let concurrency = request.options.connections.max(1).min(pending.len());
            let http = &self.http;
            let request_ref = &request;
            let temp_dir_ref = temp_dir.clone();
            let segment_events = segment_events.clone();
            let progress = progress.clone();
            let relative = relative.clone();
            let writer = writer.clone();
            let segment_ranges_ref = &segment_ranges;
            stream::iter(pending)
                .map(|index| {
                    let url = media.segments[index].uri.clone();
                    let key = media.segments[index].key.clone();
                    let sequence = media.segments[index].sequence;
                    let range = segment_ranges_ref[index];
                    let download_name = if key.is_some() {
                        encrypted_segment_name(index)
                    } else {
                        segment_name(index)
                    };
                    let options = options_for_origin(&request_ref.options, &trust_origin, &url);
                    let segment_events = segment_events.clone();
                    let progress = progress.clone();
                    let relative = relative.clone();
                    let temp_dir = temp_dir_ref.clone();
                    let writer = writer.clone();
                    let keys = keys.clone();
                    async move {
                        let downloaded_size = download_one(
                            http,
                            request_ref,
                            &options,
                            &url,
                            &temp_dir,
                            &download_name,
                            range,
                            &segment_events,
                        )
                        .await?;
                        let plaintext_size = if let Some(key) = &key {
                            let key_bytes = keys.get(&key.uri).ok_or_else(|| {
                                Error::Backend("HLS segment key was not fetched".to_string())
                            })?;
                            let iv = key.iv.unwrap_or_else(|| sequence_iv(sequence));
                            let encrypted = encrypted_segment_path(&temp_dir, index);
                            let output = segment_path(&temp_dir, index);
                            decrypt_file(&encrypted, &output, key_bytes, &iv).await?;
                            let _ = tokio::fs::remove_file(&encrypted).await;
                            tokio::fs::metadata(&output).await?.len()
                        } else {
                            downloaded_size
                        };
                        let current =
                            progress.fetch_add(plaintext_size, Ordering::Relaxed) + plaintext_size;
                        request_ref.events.emit(EventKind::Progress {
                            task_id: request_ref.task_id,
                            file: relative,
                            downloaded_bytes: current,
                            total_bytes: None,
                        });
                        writer
                            .lock()
                            .await
                            .save_progress(request_ref, current)
                            .await?;
                        Ok::<usize, Error>(index)
                    }
                })
                .buffer_unordered(concurrency)
                .try_collect::<Vec<_>>()
                .await?;
        }

        if let Some(audio) = &audio {
            let audio_dir = audio_temp_dir.as_ref().expect("audio temp dir");
            self.download_audio_track(
                &request,
                &trust_origin,
                &audio.media,
                audio_dir,
                &audio_completed,
                &progress,
                &writer,
                &relative,
                &segment_events,
            )
            .await?;
        }

        let mut total = total_bytes(&temp_dir, segment_count, init_path.as_deref()).await?;
        if let Some(audio) = &audio {
            let audio_dir = audio_temp_dir.as_ref().expect("audio temp dir");
            let audio_init = audio.media.init.as_ref().map(|_| audio_dir.join(INIT_NAME));
            total +=
                total_bytes(audio_dir, audio.media.segments.len(), audio_init.as_deref()).await?;
        }
        if request.options.disk_space_check {
            ensure_free_space(&request.destination, total)?;
        }
        let written = if let Some(audio) = &audio {
            let audio_dir = audio_temp_dir.as_ref().expect("audio temp dir");
            let video_track = temp_dir.join(VIDEO_TRACK_NAME);
            let audio_track = audio_dir.join(AUDIO_TRACK_NAME);
            concat(&video_track, &temp_dir, init_path.as_deref(), segment_count).await?;
            let audio_init = audio.media.init.as_ref().map(|_| audio_dir.join(INIT_NAME));
            concat(
                &audio_track,
                audio_dir,
                audio_init.as_deref(),
                audio.media.segments.len(),
            )
            .await?;
            let output_part = part_path(&final_path);
            let remuxer = self.remuxer.clone();
            let video = video_track.clone();
            let audio_path = audio_track.clone();
            let output = output_part.clone();
            let result =
                tokio::task::spawn_blocking(move || remuxer.remux(&video, &audio_path, &output))
                    .await
                    .map_err(|error| Error::Backend(format!("ffmpeg task failed: {error}")))?;
            if let Err(error) = result {
                let _ = remove_if_exists(&output_part).await;
                return Err(error);
            }
            let written = tokio::fs::metadata(&output_part).await?.len();
            remove_if_exists(&final_path).await?;
            tokio::fs::rename(&output_part, &final_path).await?;
            written
        } else {
            concat(&final_path, &temp_dir, init_path.as_deref(), segment_count).await?
        };

        {
            let mut writer = writer.lock().await;
            writer.save_total(&request, written).await?;
        }
        let _ = tokio::fs::remove_dir_all(&temp_dir).await;
        if let Some(audio_dir) = &audio_temp_dir {
            let _ = tokio::fs::remove_dir_all(audio_dir).await;
        }

        request.events.emit(EventKind::Progress {
            task_id: request.task_id,
            file: relative.clone(),
            downloaded_bytes: written,
            total_bytes: Some(written),
        });
        if let Some(key) = &cache_key {
            match ContentCache::new(&request.options.content_cache_dir) {
                Ok(cache) => match cache.insert_keyed(key, &final_path).await {
                    Ok(_) => request
                        .events
                        .telemetry()
                        .counter(metrics::CACHE_INSERTS, 1, &[]),
                    Err(error) => tracing::debug!(
                        path = %final_path.display(),
                        %error,
                        "could not cache the HLS output"
                    ),
                },
                Err(error) => tracing::debug!(%error, "could not open the HLS output cache"),
            }
        }
        Ok(DownloadOutcome::Completed(vec![FileOutcome::new(
            final_path, relative, written, checksum, false,
        )]))
    }
}

impl HlsBackend {
    async fn download_live(
        &self,
        request: DownloadRequest,
        file: ResourceFile,
        checksum: Option<Checksum>,
        trust_origin: Url,
        mut media_url: Url,
        mut media: MediaPlaylist,
    ) -> Result<DownloadOutcome> {
        let duration_limit = request.options.live_duration_secs;
        let segment_limit = request.options.live_segments;
        if duration_limit == Some(0) || segment_limit == Some(0) {
            return Err(Error::Config(
                "live HLS limits must be greater than zero".to_string(),
            ));
        }
        if duration_limit.is_none() && segment_limit.is_none() {
            return Err(Error::Config(
                "live HLS capture requires --live-duration or --live-segments".to_string(),
            ));
        }

        let audio_source = if request.options.mux_audio {
            self.load_live_audio_track(&request, &file, &trust_origin)
                .await?
        } else {
            None
        };

        let extension = if media.init.is_some() { "mp4" } else { "ts" };
        let (final_path, _) = resolve_final_path(&request, &file, extension)?;
        let final_path = apply_conflict_policy(final_path, &request.options).await?;
        let relative = relative_path(&request.destination, &final_path);
        let part = part_path(&final_path);
        let temp_relative = format!("{relative}{SEGMENT_DIR_SUFFIX}");
        let temp_dir = request.destination.join(&temp_relative);
        // Live captures are not resumable: always start from a clean window.
        remove_dir_all_if_exists(&temp_dir).await?;
        create_dir_all(&temp_dir).await?;
        let audio_temp_relative = audio_source
            .as_ref()
            .map(|_| format!("{relative}.audio{SEGMENT_DIR_SUFFIX}"));
        let audio_temp_dir = audio_temp_relative
            .as_ref()
            .map(|relative| request.destination.join(relative));
        if let Some(dir) = &audio_temp_dir {
            remove_dir_all_if_exists(dir).await?;
            create_dir_all(dir).await?;
        }

        let mut playlist_request =
            request_for_origin(&request.options.request, &trust_origin, &media_url);
        let mut keys = HashMap::new();

        request.events.emit(EventKind::FileStarted {
            task_id: request.task_id,
            file: relative.clone(),
            total_bytes: None,
        });
        let progress = Arc::new(AtomicU64::new(0));
        let key = file.url.as_str().to_string();
        let mut resume_metadata = BTreeMap::from([
            (TEMP_DIR_KEY.to_string(), temp_relative),
            (LIVE_KEY.to_string(), "true".to_string()),
        ]);
        if let Some(relative) = &audio_temp_relative {
            resume_metadata.insert(AUDIO_TEMP_DIR_KEY.to_string(), relative.clone());
        }
        let file_resume = FileResume {
            url: key.clone(),
            final_path: path_for_manifest(&request.destination, &final_path),
            part_path: path_for_manifest(&request.destination, &part),
            validator: Default::default(),
            total_size: None,
            segment_size: request.options.segment_size,
            completed: Vec::new(),
            checksum: checksum.clone(),
            metadata: resume_metadata,
            updated_at_ms: 0,
        };
        let writer = Arc::new(Mutex::new(CheckpointWriter::new(
            request.resume.clone().unwrap_or_default(),
            file_resume,
            key.clone(),
        )));
        writer.lock().await.save_progress(&request, 0).await?;

        // Fetch keys only after the temp directory is registered, so a key
        // failure still leaves a cleanable live temp directory.
        self.extend_keys(&media, &request, &trust_origin, &mut keys)
            .await?;

        let segment_events =
            EventSink::default().with_telemetry(request.events.telemetry().clone());
        let init_path = media.init.as_ref().map(|_| temp_dir.join(INIT_NAME));
        if init_path.is_some() {
            let size = self
                .download_init(
                    &request,
                    &trust_origin,
                    &media,
                    &temp_dir,
                    &keys,
                    &segment_events,
                )
                .await?;
            let current = progress.fetch_add(size, Ordering::Relaxed) + size;
            emit_progress(&request, &relative, &progress);
            writer.lock().await.save_progress(&request, current).await?;
        }

        let mut audio = match audio_source {
            Some((url, media)) => {
                let dir = audio_temp_dir
                    .clone()
                    .expect("audio temp dir exists when an audio source is present");
                let mut keys = HashMap::new();
                self.extend_keys(&media, &request, &trust_origin, &mut keys)
                    .await?;
                let audio_init = media.init.as_ref().map(|_| dir.join(INIT_NAME));
                if audio_init.is_some() {
                    let size = self
                        .download_init(
                            &request,
                            &trust_origin,
                            &media,
                            &dir,
                            &keys,
                            &segment_events,
                        )
                        .await?;
                    let current = progress.fetch_add(size, Ordering::Relaxed) + size;
                    emit_progress(&request, &relative, &progress);
                    writer.lock().await.save_progress(&request, current).await?;
                }
                Some(LiveAudio {
                    request: request_for_origin(&request.options.request, &trust_origin, &url),
                    url,
                    media,
                    keys,
                    dir,
                    init_path: audio_init,
                    seen: HashSet::new(),
                    seen_parts: HashSet::new(),
                    part_records: HashMap::new(),
                    recorded_sequences: HashSet::new(),
                    chunks: Vec::new(),
                    last_sequence: None,
                })
            }
            None => None,
        };

        let mut ordered: Vec<u64> = Vec::new();
        let mut chunks: Vec<String> = Vec::new();
        let mut seen: HashSet<u64> = HashSet::new();
        let mut seen_parts: HashSet<Url> = HashSet::new();
        let mut part_records: HashMap<u64, Vec<RecordedPart>> = HashMap::new();
        let mut recorded_sequences: HashSet<u64> = HashSet::new();
        let mut total_duration = 0.0_f64;
        let mut last_sequence: Option<u64> = None;

        loop {
            if let Some(last) = last_sequence
                && let Some(first) = media.segments.first()
                && first.sequence > last.saturating_add(1)
            {
                return Err(Error::Backend(format!(
                    "live HLS window advanced past unrecorded segments (last recorded {last}, \
                     playlist starts at {})",
                    first.sequence
                )));
            }

            if let Some(audio) = &mut audio {
                self.record_live_audio(
                    &request,
                    &trust_origin,
                    audio,
                    &progress,
                    &relative,
                    &segment_events,
                    &writer,
                )
                .await?;
            }

            let parts_active = !media.parts.is_empty() || !part_records.is_empty();
            if parts_active {
                // Download completed segments, but skip ones whose recorded
                // parts already cover them. If the parts are incomplete,
                // discard them and download the whole segment instead.
                let mut batch = Vec::new();
                for segment in &media.segments {
                    if seen.contains(&segment.sequence) {
                        continue;
                    }
                    if let Some(records) = part_records.get(&segment.sequence) {
                        let recorded: f64 = records.iter().map(|record| record.duration).sum();
                        let tolerance = media.part_target.unwrap_or(0.001).max(0.001);
                        if recorded + tolerance >= segment.duration {
                            seen.insert(segment.sequence);
                            recorded_sequences.insert(segment.sequence);
                            last_sequence = Some(
                                last_sequence
                                    .map_or(segment.sequence, |last| last.max(segment.sequence)),
                            );
                            continue;
                        }
                        let removed = rollback_parts(
                            segment.sequence,
                            &mut part_records,
                            &mut seen_parts,
                            &mut chunks,
                            &temp_dir,
                        )
                        .await;
                        total_duration = (total_duration - removed).max(0.0);
                    }
                    batch.push(segment.clone());
                }
                let mut download = Vec::new();
                for segment in batch {
                    if segment_limit
                        .is_some_and(|limit| recorded_sequences.len() + download.len() >= limit)
                    {
                        break;
                    }
                    let planned: f64 = download
                        .iter()
                        .map(|segment: &Segment| segment.duration)
                        .sum();
                    if duration_limit.is_some_and(|limit| total_duration + planned >= limit as f64)
                    {
                        break;
                    }
                    download.push(segment);
                }
                if !download.is_empty() {
                    let downloaded = self
                        .download_live_segments_batch(
                            &request,
                            &trust_origin,
                            download,
                            &temp_dir,
                            &keys,
                            &segment_events,
                            &progress,
                            &relative,
                        )
                        .await?;
                    for (sequence, duration, _) in downloaded {
                        seen.insert(sequence);
                        ordered.push(sequence);
                        recorded_sequences.insert(sequence);
                        chunks.push(live_segment_name(sequence));
                        total_duration += duration;
                        last_sequence =
                            Some(last_sequence.map_or(sequence, |last| last.max(sequence)));
                    }
                    writer
                        .lock()
                        .await
                        .save_progress(&request, progress.load(Ordering::Relaxed))
                        .await?;
                }

                let sequence = media.parts_sequence;
                let mut part_batch = Vec::new();
                for (index, part) in media.parts.iter().enumerate() {
                    if part.gap || seen_parts.contains(&part.uri) {
                        continue;
                    }
                    if segment_limit.is_some_and(|limit| {
                        recorded_sequences.len() >= limit && !recorded_sequences.contains(&sequence)
                    }) {
                        break;
                    }
                    let planned: f64 = part_batch
                        .iter()
                        .map(|(_, part): &(usize, Part)| part.duration)
                        .sum();
                    if duration_limit.is_some_and(|limit| total_duration + planned >= limit as f64)
                    {
                        break;
                    }
                    part_batch.push((index, part.clone()));
                }
                if !part_batch.is_empty() {
                    let concurrency = request.options.connections.max(1).min(part_batch.len());
                    let request_ref = &request;
                    let temp_dir_ref = &temp_dir;
                    let keys_ref = &keys;
                    let mut results = stream::iter(part_batch.into_iter().enumerate())
                        .map(|(position, (index, part)): (usize, (usize, Part))| {
                            let name = live_part_name(sequence, index);
                            let segment = Segment {
                                uri: part.uri.clone(),
                                duration: part.duration,
                                byte_range: part.byte_range,
                                discontinuity: false,
                                key: part.key.clone(),
                                sequence,
                            };
                            let options = options_for_origin(
                                &request_ref.options,
                                &trust_origin,
                                &segment.uri,
                            );
                            let segment_events = segment_events.clone();
                            async move {
                                let size = self
                                    .download_live_segment_named(
                                        request_ref,
                                        &options,
                                        &segment,
                                        temp_dir_ref,
                                        keys_ref,
                                        &segment_events,
                                        &name,
                                    )
                                    .await?;
                                Ok::<_, Error>((position, part, name, size))
                            }
                        })
                        .buffer_unordered(concurrency)
                        .try_collect::<Vec<_>>()
                        .await?;
                    results.sort_by_key(|(position, _, _, _)| *position);
                    for (_, part, name, size) in results {
                        seen_parts.insert(part.uri.clone());
                        part_records
                            .entry(sequence)
                            .or_default()
                            .push(RecordedPart {
                                url: part.uri,
                                file: name.clone(),
                                duration: part.duration,
                            });
                        chunks.push(name);
                        recorded_sequences.insert(sequence);
                        total_duration += part.duration;
                        last_sequence =
                            Some(last_sequence.map_or(sequence, |last| last.max(sequence)));
                        let current = progress.fetch_add(size, Ordering::Relaxed) + size;
                        request.events.emit(EventKind::Progress {
                            task_id: request.task_id,
                            file: relative.clone(),
                            downloaded_bytes: current,
                            total_bytes: None,
                        });
                    }
                    writer
                        .lock()
                        .await
                        .save_progress(&request, progress.load(Ordering::Relaxed))
                        .await?;
                }
            } else {
                let batch: Vec<Segment> = live_batch(
                    &media.segments,
                    &seen,
                    ordered.len(),
                    total_duration,
                    duration_limit,
                    segment_limit,
                )
                .into_iter()
                .cloned()
                .collect();
                if !batch.is_empty() {
                    let downloaded = self
                        .download_live_segments_batch(
                            &request,
                            &trust_origin,
                            batch,
                            &temp_dir,
                            &keys,
                            &segment_events,
                            &progress,
                            &relative,
                        )
                        .await?;
                    for (sequence, duration, _) in downloaded {
                        seen.insert(sequence);
                        ordered.push(sequence);
                        recorded_sequences.insert(sequence);
                        chunks.push(live_segment_name(sequence));
                        total_duration += duration;
                        last_sequence =
                            Some(last_sequence.map_or(sequence, |last| last.max(sequence)));
                    }
                    writer
                        .lock()
                        .await
                        .save_progress(&request, progress.load(Ordering::Relaxed))
                        .await?;
                }
            }

            if media.end_list {
                break;
            }
            if parts_active {
                let reached = segment_limit.is_some_and(|limit| recorded_sequences.len() >= limit)
                    || duration_limit.is_some_and(|limit| total_duration >= limit as f64);
                if reached {
                    break;
                }
            } else if live_limit_reached(&ordered, total_duration, duration_limit, segment_limit) {
                break;
            }

            let target = live_poll_interval(&media);
            tokio::select! {
                _ = request.cancel.cancelled() => return Err(Error::Cancelled),
                _ = tokio::time::sleep(target) => {}
            }

            let blocking = media.can_block_reload;
            let skip = media.can_skip_until.is_some();
            let request_url = if blocking {
                with_reload_params(
                    &media_url,
                    blocking_target(&media, &seen_parts, last_sequence),
                    skip,
                )
            } else if skip {
                with_reload_params(&media_url, None, true)
            } else {
                media_url.clone()
            };
            let fetched = self
                .client
                .fetch_text(&request_url, &playlist_request, &request.cancel)
                .await;
            let (text, next_url) = match fetched {
                Ok(value) => value,
                Err(_) if blocking => {
                    self.client
                        .fetch_text(&media_url, &playlist_request, &request.cancel)
                        .await?
                }
                Err(error) => return Err(error),
            };
            let next_url = without_reload_hints(&next_url);
            let Playlist::Media(next) = Playlist::parse(&next_url, &text)? else {
                return Err(Error::Backend(
                    "live HLS URL stopped returning a media playlist".to_string(),
                ));
            };
            validate_live_media(&next)?;
            if !same_init(&media, &next) {
                return Err(Error::Backend(
                    "live HLS initialization segment changed during capture".to_string(),
                ));
            }
            self.extend_keys(&next, &request, &trust_origin, &mut keys)
                .await?;
            if next_url != media_url {
                media_url = next_url;
                playlist_request =
                    request_for_origin(&request.options.request, &trust_origin, &media_url);
            }
            media = next;
            if let Some(audio) = &mut audio {
                self.refresh_live_audio(&request, &trust_origin, audio)
                    .await?;
            }
        }

        if chunks.is_empty() {
            return Err(Error::Backend(
                "live HLS capture recorded no segments".to_string(),
            ));
        }
        let mut total = total_live_bytes_named(&temp_dir, init_path.as_deref(), &chunks).await?;
        let has_audio = audio.as_ref().is_some_and(|audio| !audio.chunks.is_empty());
        if let Some(audio) = &audio {
            total += total_live_bytes_named(&audio.dir, audio.init_path.as_deref(), &audio.chunks)
                .await?;
        }
        if request.options.disk_space_check {
            ensure_free_space(&request.destination, total)?;
        }
        let written = if let Some(audio) = &audio
            && has_audio
        {
            let video_track = temp_dir.join(VIDEO_TRACK_NAME);
            let audio_track = audio.dir.join(AUDIO_TRACK_NAME);
            concat_live_named(&video_track, &temp_dir, init_path.as_deref(), &chunks).await?;
            concat_live_named(
                &audio_track,
                &audio.dir,
                audio.init_path.as_deref(),
                &audio.chunks,
            )
            .await?;
            let output_part = part_path(&final_path);
            let remuxer = self.remuxer.clone();
            let video = video_track.clone();
            let audio_path = audio_track.clone();
            let output = output_part.clone();
            let result =
                tokio::task::spawn_blocking(move || remuxer.remux(&video, &audio_path, &output))
                    .await
                    .map_err(|error| Error::Backend(format!("ffmpeg task failed: {error}")))?;
            if let Err(error) = result {
                let _ = remove_if_exists(&output_part).await;
                return Err(error);
            }
            let written = tokio::fs::metadata(&output_part).await?.len();
            remove_if_exists(&final_path).await?;
            tokio::fs::rename(&output_part, &final_path).await?;
            written
        } else {
            concat_live_named(&final_path, &temp_dir, init_path.as_deref(), &chunks).await?
        };

        {
            let mut writer = writer.lock().await;
            writer.save_total(&request, written).await?;
        }
        let _ = tokio::fs::remove_dir_all(&temp_dir).await;
        if let Some(audio) = &audio {
            let _ = tokio::fs::remove_dir_all(&audio.dir).await;
        }

        request.events.emit(EventKind::Progress {
            task_id: request.task_id,
            file: relative.clone(),
            downloaded_bytes: written,
            total_bytes: Some(written),
        });
        Ok(DownloadOutcome::Completed(vec![FileOutcome::new(
            final_path, relative, written, checksum, false,
        )]))
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_live_segments_batch(
        &self,
        request: &DownloadRequest,
        trust_origin: &Url,
        batch: Vec<Segment>,
        temp_dir: &Path,
        keys: &HashMap<Url, [u8; 16]>,
        segment_events: &EventSink,
        progress: &Arc<AtomicU64>,
        relative: &str,
    ) -> Result<Vec<(u64, f64, u64)>> {
        if batch.is_empty() {
            return Ok(Vec::new());
        }
        let concurrency = request.options.connections.max(1).min(batch.len());
        let mut results = stream::iter(batch.into_iter().enumerate())
            .map(|(position, segment)| {
                let options = options_for_origin(&request.options, trust_origin, &segment.uri);
                let segment_events = segment_events.clone();
                async move {
                    let sequence = segment.sequence;
                    let duration = segment.duration;
                    let size = self
                        .download_live_segment(
                            request,
                            &options,
                            &segment,
                            temp_dir,
                            keys,
                            &segment_events,
                        )
                        .await?;
                    Ok::<_, Error>((position, sequence, duration, size))
                }
            })
            .buffer_unordered(concurrency)
            .try_collect::<Vec<_>>()
            .await?;
        results.sort_by_key(|(position, _, _, _)| *position);
        let mut downloaded = Vec::with_capacity(results.len());
        for (_, sequence, duration, size) in results {
            let current = progress.fetch_add(size, Ordering::Relaxed) + size;
            request.events.emit(EventKind::Progress {
                task_id: request.task_id,
                file: relative.to_string(),
                downloaded_bytes: current,
                total_bytes: None,
            });
            downloaded.push((sequence, duration, size));
        }
        Ok(downloaded)
    }

    async fn download_live_segment(
        &self,
        request: &DownloadRequest,
        options: &ResolvedOptions,
        segment: &Segment,
        temp_dir: &Path,
        keys: &HashMap<Url, [u8; 16]>,
        events: &EventSink,
    ) -> Result<u64> {
        let name = live_segment_name(segment.sequence);
        self.download_live_segment_named(request, options, segment, temp_dir, keys, events, &name)
            .await
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_live_segment_named(
        &self,
        request: &DownloadRequest,
        options: &ResolvedOptions,
        segment: &Segment,
        temp_dir: &Path,
        keys: &HashMap<Url, [u8; 16]>,
        events: &EventSink,
        name: &str,
    ) -> Result<u64> {
        let range = segment.byte_range.map(core_range).transpose()?;
        let encrypted_name = encrypted_name(name);
        let download_name = if segment.key.is_some() {
            encrypted_name.as_str()
        } else {
            name
        };
        let size = download_one(
            &self.http,
            request,
            options,
            &segment.uri,
            temp_dir,
            download_name,
            range,
            events,
        )
        .await?;
        if let Some(key) = &segment.key {
            let key_bytes = keys.get(&key.uri).ok_or_else(|| {
                Error::Backend("HLS live segment key was not fetched".to_string())
            })?;
            let iv = key.iv.unwrap_or_else(|| sequence_iv(segment.sequence));
            let encrypted = temp_dir.join(&encrypted_name);
            let output = temp_dir.join(name);
            decrypt_file(&encrypted, &output, key_bytes, &iv).await?;
            let _ = tokio::fs::remove_file(&encrypted).await;
            Ok(tokio::fs::metadata(&output).await?.len())
        } else {
            Ok(size)
        }
    }
}

/// Selects the unseen segments that fit within the remaining capture limits.
fn live_batch<'a>(
    segments: &'a [Segment],
    seen: &HashSet<u64>,
    ordered_len: usize,
    total_duration: f64,
    duration_limit: Option<u64>,
    segment_limit: Option<usize>,
) -> Vec<&'a Segment> {
    let mut batch = Vec::new();
    let mut duration = total_duration;
    for segment in segments {
        if seen.contains(&segment.sequence) {
            continue;
        }
        if segment_limit.is_some_and(|limit| ordered_len + batch.len() >= limit) {
            break;
        }
        if duration_limit.is_some_and(|limit| duration >= limit as f64) {
            break;
        }
        batch.push(segment);
        duration += segment.duration;
    }
    batch
}

fn live_limit_reached(
    ordered: &[u64],
    total_duration: f64,
    duration_limit: Option<u64>,
    segment_limit: Option<usize>,
) -> bool {
    segment_limit.is_some_and(|limit| ordered.len() >= limit)
        || duration_limit.is_some_and(|limit| total_duration >= limit as f64)
}

fn same_init(left: &MediaPlaylist, right: &MediaPlaylist) -> bool {
    left.init == right.init
        && left.init_key == right.init_key
        && left.init_byte_range == right.init_byte_range
}

fn live_segment_name(sequence: u64) -> String {
    format!("live-{sequence}.bin")
}

fn encrypted_name(name: &str) -> String {
    format!("{}.enc", name.strip_suffix(".bin").unwrap_or(name))
}

fn live_part_name(sequence: u64, index: usize) -> String {
    format!("live-{sequence}-part-{index}.bin")
}

fn live_poll_interval(media: &MediaPlaylist) -> Duration {
    if let Some(target) = media.part_target {
        return Duration::from_secs_f64(target.clamp(0.05, 60.0));
    }
    Duration::from_secs(media.target_duration.unwrap_or(1).max(1))
}

/// Next `(_HLS_msn, _HLS_part)` the recorder is waiting for.
fn blocking_target(
    media: &MediaPlaylist,
    seen_parts: &HashSet<Url>,
    last_sequence: Option<u64>,
) -> Option<(u64, Option<usize>)> {
    if !media.parts.is_empty() {
        if let Some((index, _)) = media
            .parts
            .iter()
            .enumerate()
            .find(|(_, part)| !part.gap && !seen_parts.contains(&part.uri))
        {
            return Some((media.parts_sequence, Some(index)));
        }
        // All listed parts are recorded; block until the next part appears or
        // the completed segment replaces them.
        return Some((media.parts_sequence, Some(media.parts.len())));
    }
    let next = last_sequence
        .map(|last| last.saturating_add(1))
        .unwrap_or(media.media_sequence);
    Some((next, None))
}

/// Adds blocking-reload and delta-update hints to a media playlist URL.
fn with_reload_params(base: &Url, target: Option<(u64, Option<usize>)>, skip: bool) -> Url {
    let mut url = without_reload_hints(base);
    {
        let mut pairs = url.query_pairs_mut();
        if let Some((msn, part)) = target {
            pairs.append_pair("_HLS_msn", &msn.to_string());
            if let Some(part) = part {
                pairs.append_pair("_HLS_part", &part.to_string());
            }
        }
        if skip {
            pairs.append_pair("_HLS_skip", "YES");
        }
    }
    url
}

/// Removes blocking/delta hints while keeping unrelated query parameters.
fn without_reload_hints(url: &Url) -> Url {
    let retained: Vec<(String, String)> = url
        .query_pairs()
        .filter(|(name, _)| name != "_HLS_msn" && name != "_HLS_part" && name != "_HLS_skip")
        .map(|(name, value)| (name.into_owned(), value.into_owned()))
        .collect();
    let mut clean = url.clone();
    clean.set_query(None);
    if !retained.is_empty() {
        clean.query_pairs_mut().extend_pairs(retained);
    }
    clean
}

/// One recorded low-latency part, kept so an incomplete sequence can be
/// rolled back if the completed segment arrives.
struct RecordedPart {
    url: Url,
    file: String,
    duration: f64,
}

async fn total_live_bytes_named(
    temp_dir: &Path,
    init: Option<&Path>,
    names: &[String],
) -> Result<u64> {
    let mut total = 0;
    if let Some(init) = init {
        total += tokio::fs::metadata(init).await?.len();
    }
    for name in names {
        total += tokio::fs::metadata(temp_dir.join(name)).await?.len();
    }
    Ok(total)
}

async fn concat_live_named(
    final_path: &Path,
    temp_dir: &Path,
    init: Option<&Path>,
    names: &[String],
) -> Result<u64> {
    let part = part_path(final_path);
    ensure_parent(&part).await?;
    remove_if_exists(&part).await?;
    let mut output = tokio::fs::File::create(&part).await?;
    let mut written = 0u64;
    if let Some(init) = init {
        written += copy_file(init, &mut output).await?;
    }
    for name in names {
        written += copy_file(&temp_dir.join(name), &mut output).await?;
    }
    output.flush().await?;
    output.sync_all().await?;
    drop(output);
    remove_if_exists(final_path).await?;
    tokio::fs::rename(&part, final_path).await?;
    Ok(written)
}

async fn rollback_parts(
    sequence: u64,
    part_records: &mut HashMap<u64, Vec<RecordedPart>>,
    seen_parts: &mut HashSet<Url>,
    chunks: &mut Vec<String>,
    temp_dir: &Path,
) -> f64 {
    let Some(records) = part_records.remove(&sequence) else {
        return 0.0;
    };
    let mut removed = 0.0;
    for record in records.into_iter().rev() {
        if chunks.last().is_some_and(|last| last == &record.file) {
            chunks.pop();
        } else if let Some(position) = chunks.iter().position(|name| name == &record.file) {
            chunks.remove(position);
        }
        seen_parts.remove(&record.url);
        let _ = tokio::fs::remove_file(temp_dir.join(&record.file)).await;
        removed += record.duration;
    }
    removed
}

#[allow(clippy::too_many_arguments)]
async fn download_one(
    http: &HttpBackend,
    request: &DownloadRequest,
    options: &ResolvedOptions,
    url: &Url,
    destination: &Path,
    file_name: &str,
    range: Option<ByteRange>,
    events: &EventSink,
) -> Result<u64> {
    http.download_segment(request, options, url, destination, file_name, range, events)
        .await
}

fn encrypted_segment_name(index: usize) -> String {
    format!("segment-{index:05}.enc")
}

fn encrypted_segment_path(temp_dir: &Path, index: usize) -> PathBuf {
    temp_dir.join(encrypted_segment_name(index))
}

fn sequence_iv(sequence: u64) -> [u8; 16] {
    let mut iv = [0u8; 16];
    iv[8..].copy_from_slice(&sequence.to_be_bytes());
    iv
}

fn core_range(range: HlsByteRange) -> Result<ByteRange> {
    let start = range.offset.unwrap_or(0);
    let end = start
        .checked_add(range.length)
        .ok_or_else(|| Error::Backend("HLS byte range overflows u64".to_string()))?;
    ByteRange::new(start, end)
}

async fn decrypt_cached_segments(
    media: &MediaPlaylist,
    keys: &HashMap<Url, [u8; 16]>,
    temp_dir: &Path,
) -> Result<()> {
    for (index, segment) in media.segments.iter().enumerate() {
        let Some(key) = &segment.key else {
            continue;
        };
        let output = segment_path(temp_dir, index);
        if tokio::fs::try_exists(&output).await? {
            continue;
        }
        let encrypted = encrypted_segment_path(temp_dir, index);
        if !tokio::fs::try_exists(&encrypted).await? {
            continue;
        }
        let Some(key_bytes) = keys.get(&key.uri) else {
            return Err(Error::Backend(
                "HLS segment key was not fetched".to_string(),
            ));
        };
        let iv = key.iv.unwrap_or_else(|| sequence_iv(segment.sequence));
        match decrypt_file(&encrypted, &output, key_bytes, &iv).await {
            Ok(()) => {
                let _ = tokio::fs::remove_file(&encrypted).await;
            }
            Err(error) => {
                tracing::warn!(
                    index,
                    error = %error,
                    "could not decrypt a cached HLS segment; re-downloading"
                );
                let _ = tokio::fs::remove_file(&encrypted).await;
            }
        }
    }
    if let Some(init_key) = &media.init_key {
        let output = temp_dir.join(INIT_NAME);
        let encrypted = temp_dir.join(INIT_ENC_NAME);
        if !tokio::fs::try_exists(&output).await? && tokio::fs::try_exists(&encrypted).await? {
            let Some(key_bytes) = keys.get(&init_key.uri) else {
                return Err(Error::Backend(
                    "HLS initialization key was not fetched".to_string(),
                ));
            };
            let Some(iv) = init_key.iv else {
                return Err(Error::Backend(
                    "encrypted #EXT-X-MAP without an IV is not supported".to_string(),
                ));
            };
            match decrypt_file(&encrypted, &output, key_bytes, &iv).await {
                Ok(()) => {
                    let _ = tokio::fs::remove_file(&encrypted).await;
                }
                Err(error) => {
                    tracing::warn!(
                        error = %error,
                        "could not decrypt a cached HLS init segment; re-downloading"
                    );
                    let _ = tokio::fs::remove_file(&encrypted).await;
                }
            }
        }
    }
    Ok(())
}

async fn decrypt_file(
    encrypted: &Path,
    output: &Path,
    key: &[u8; 16],
    iv: &[u8; 16],
) -> Result<()> {
    let ciphertext = tokio::fs::read(encrypted).await?;
    let plaintext = decrypt_aes128(key, iv, &ciphertext)?;
    let temporary = output.with_extension("dec");
    tokio::fs::write(&temporary, &plaintext).await?;
    remove_if_exists(output).await?;
    tokio::fs::rename(&temporary, output).await?;
    Ok(())
}

fn decrypt_aes128(key: &[u8; 16], iv: &[u8; 16], ciphertext: &[u8]) -> Result<Vec<u8>> {
    if ciphertext.is_empty() || !ciphertext.len().is_multiple_of(16) {
        return Err(Error::Backend(
            "AES-128 HLS ciphertext is not a whole number of blocks".to_string(),
        ));
    }
    let mut buffer = ciphertext.to_vec();
    let key = Array::from(*key);
    let iv = Array::from(*iv);
    let decryptor = cbc::Decryptor::<Aes128>::new(&key, &iv);
    let plaintext = decryptor
        .decrypt_padded::<Pkcs7>(&mut buffer)
        .map_err(|_| Error::Backend("invalid AES-128 HLS padding or key".to_string()))?;
    Ok(plaintext.to_vec())
}

#[cfg(test)]
mod tests {
    use cbc::cipher::BlockModeEncrypt;
    use shaul_core::{
        CancellationToken, CoreConfig, DownloadRequest, EventSink, RequestOptions, Resource,
        ResourceFile, ResourceKind, ResumeCheckpoint, TaskId, TaskOptions, TaskResume,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    fn segment(sequence: u64, duration: f64) -> Segment {
        Segment {
            uri: format!("https://example.com/{sequence}.ts")
                .parse()
                .unwrap(),
            duration,
            byte_range: None,
            discontinuity: false,
            key: None,
            sequence,
        }
    }

    #[test]
    fn blocking_reload_urls_round_trip() {
        let base = Url::parse("https://example.com/live.m3u8?token=x").unwrap();
        let with = with_reload_params(&base, Some((42, Some(3))), true);
        let pairs: HashMap<_, _> = with.query_pairs().into_owned().collect();
        assert_eq!(pairs.get("_HLS_msn").map(String::as_str), Some("42"));
        assert_eq!(pairs.get("_HLS_part").map(String::as_str), Some("3"));
        assert_eq!(pairs.get("_HLS_skip").map(String::as_str), Some("YES"));
        assert_eq!(pairs.get("token").map(String::as_str), Some("x"));

        let clean = without_reload_hints(&with);
        assert_eq!(clean.as_str(), "https://example.com/live.m3u8?token=x");
    }

    #[test]
    fn blocking_target_prefers_unrecorded_parts() {
        let text = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n\
            #EXT-X-PART-INF:PART-TARGET=0.5\n#EXT-X-MEDIA-SEQUENCE:0\n\
            #EXTINF:2.0,\nv0.ts\n\
            #EXT-X-PART:DURATION=0.5,URI=\"p1.0.ts\"\n\
            #EXT-X-PART:DURATION=0.5,URI=\"p1.1.ts\"\n";
        let Playlist::Media(media) =
            Playlist::parse(&Url::parse("https://example.com/live.m3u8").unwrap(), text).unwrap()
        else {
            panic!("expected a media playlist");
        };

        assert_eq!(
            blocking_target(&media, &HashSet::new(), Some(0)),
            Some((1, Some(0)))
        );
        let mut seen = HashSet::new();
        seen.insert(media.parts[0].uri.clone());
        assert_eq!(blocking_target(&media, &seen, Some(0)), Some((1, Some(1))));
        let seen: HashSet<Url> = media.parts.iter().map(|part| part.uri.clone()).collect();
        assert_eq!(blocking_target(&media, &seen, Some(0)), Some((1, Some(2))));

        let no_parts = "#EXTM3U\n#EXT-X-TARGETDURATION:2\n#EXT-X-MEDIA-SEQUENCE:5\n\
            #EXTINF:2.0,\nv5.ts\n";
        let Playlist::Media(media) = Playlist::parse(
            &Url::parse("https://example.com/live.m3u8").unwrap(),
            no_parts,
        )
        .unwrap() else {
            panic!("expected a media playlist");
        };
        assert_eq!(
            blocking_target(&media, &HashSet::new(), Some(5)),
            Some((6, None))
        );
    }

    #[test]
    fn live_batches_respect_seen_sequences_and_limits() {
        let segments = vec![segment(10, 4.0), segment(11, 4.0), segment(12, 4.0)];
        let batch = live_batch(&segments, &HashSet::from([11]), 0, 0.0, None, None);
        assert_eq!(
            batch
                .iter()
                .map(|segment| segment.sequence)
                .collect::<Vec<_>>(),
            vec![10, 12]
        );

        let batch = live_batch(&segments, &HashSet::new(), 0, 0.0, None, Some(2));
        assert_eq!(
            batch
                .iter()
                .map(|segment| segment.sequence)
                .collect::<Vec<_>>(),
            vec![10, 11]
        );

        let batch = live_batch(&segments, &HashSet::new(), 1, 9.0, Some(10), None);
        assert_eq!(
            batch
                .iter()
                .map(|segment| segment.sequence)
                .collect::<Vec<_>>(),
            vec![10]
        );
    }

    const VIDEO_PLAYLIST: &str = "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4.0,\nv0.ts\n#EXTINF:4.0,\nv1.ts\n#EXT-X-ENDLIST\n";
    const AUDIO_PLAYLIST: &str = "#EXTM3U\n#EXT-X-PLAYLIST-TYPE:VOD\n#EXTINF:4.0,\na0.ts\n#EXTINF:4.0,\na1.ts\n#EXT-X-ENDLIST\n";

    struct NoopCheckpoint;

    #[async_trait]
    impl ResumeCheckpoint for NoopCheckpoint {
        async fn save(&self, _resume: &TaskResume) -> Result<()> {
            Ok(())
        }
    }

    #[derive(Default)]
    struct FakeRemuxer {
        calls: Arc<AtomicU64>,
    }

    impl Remuxer for FakeRemuxer {
        fn remux(&self, video: &Path, audio: &Path, output: &Path) -> Result<()> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let mut bytes = std::fs::read(video).map_err(Error::Io)?;
            bytes.extend(std::fs::read(audio).map_err(Error::Io)?);
            std::fs::write(output, bytes).map_err(Error::Io)
        }
    }

    async fn spawn_media_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let read = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let (status, content_type, body): (&str, &str, Vec<u8>) = match path.as_str() {
                        "/video.m3u8" => (
                            "200 OK",
                            "application/vnd.apple.mpegurl",
                            VIDEO_PLAYLIST.as_bytes().to_vec(),
                        ),
                        "/audio.m3u8" => (
                            "200 OK",
                            "application/vnd.apple.mpegurl",
                            AUDIO_PLAYLIST.as_bytes().to_vec(),
                        ),
                        "/v0.ts" => ("200 OK", "video/mp2t", b"VIDEO-0".to_vec()),
                        "/v1.ts" => ("200 OK", "video/mp2t", b"VIDEO-1".to_vec()),
                        "/a0.ts" => ("200 OK", "audio/mp4", b"AUDIO-0".to_vec()),
                        "/a1.ts" => ("200 OK", "audio/mp4", b"AUDIO-1".to_vec()),
                        _ => ("404 Not Found", "text/plain", Vec::new()),
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                    let _ = stream.flush().await;
                });
            }
        });
        (origin, handle)
    }

    fn live_media_playlist(sequence: u64, prefix: &str) -> String {
        format!(
            "#EXTM3U\n#EXT-X-VERSION:3\n#EXT-X-TARGETDURATION:1\n#EXT-X-MEDIA-SEQUENCE:{sequence}\n\
             #EXTINF:2.0,\n{prefix}{sequence}.ts\n#EXTINF:2.0,\n{prefix}{}.ts\n",
            sequence + 1
        )
    }

    async fn spawn_live_audio_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let video_fetches = Arc::new(AtomicU64::new(0));
        let audio_fetches = Arc::new(AtomicU64::new(0));
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let video_fetches = video_fetches.clone();
                let audio_fetches = audio_fetches.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let read = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let (content_type, body): (&str, Vec<u8>) = match path.as_str() {
                        "/video.m3u8" => {
                            let fetch = video_fetches.fetch_add(1, Ordering::SeqCst);
                            (
                                "application/vnd.apple.mpegurl",
                                live_media_playlist(fetch * 2, "v").into_bytes(),
                            )
                        }
                        "/audio.m3u8" => {
                            let fetch = audio_fetches.fetch_add(1, Ordering::SeqCst);
                            (
                                "application/vnd.apple.mpegurl",
                                live_media_playlist(fetch * 2, "a").into_bytes(),
                            )
                        }
                        "/v0.ts" => ("video/mp2t", b"V0".to_vec()),
                        "/v1.ts" => ("video/mp2t", b"V1".to_vec()),
                        "/v2.ts" => ("video/mp2t", b"V2".to_vec()),
                        "/v3.ts" => ("video/mp2t", b"V3".to_vec()),
                        "/a0.ts" => ("audio/mp4", b"A0".to_vec()),
                        "/a1.ts" => ("audio/mp4", b"A1".to_vec()),
                        "/a2.ts" => ("audio/mp4", b"A2".to_vec()),
                        "/a3.ts" => ("audio/mp4", b"A3".to_vec()),
                        _ => ("text/plain", Vec::new()),
                    };
                    let status = if body.is_empty() {
                        "404 Not Found"
                    } else {
                        "200 OK"
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                    let _ = stream.flush().await;
                });
            }
        });
        (origin, handle)
    }

    #[tokio::test]
    async fn downloads_and_remuxes_an_alternate_audio_rendition() {
        let (origin, server) = spawn_media_server().await;
        let destination = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let client = Arc::new(HlsClient::new(&core).unwrap());
        let http = HttpBackend::new(&core).unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let mut backend = HlsBackend::new(client, http);
        backend.remuxer = Arc::new(FakeRemuxer {
            calls: calls.clone(),
        });

        let metadata = BTreeMap::from([
            (ORIGIN_KEY.to_string(), origin.clone()),
            (AUDIO_URI_KEY.to_string(), format!("{origin}/audio.m3u8")),
        ]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/video.m3u8").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: HLS_PROTOCOL.to_string(),
            },
            name: "out".to_string(),
            files: vec![file],
            request: Default::default(),
            checksum: None,
            revision: None,
            metadata,
        };
        let options = core
            .resolve(
                destination.path(),
                &TaskOptions {
                    mux_audio: Some(true),
                    ..TaskOptions::default()
                },
            )
            .unwrap();
        let request = DownloadRequest {
            task_id: TaskId::nil(),
            resource,
            destination: destination.path().to_path_buf(),
            options,
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(NoopCheckpoint),
        };

        let outcome = backend.download(request).await.unwrap();
        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert_eq!(
            std::fs::read(&files[0].path).unwrap(),
            b"VIDEO-0VIDEO-1AUDIO-0AUDIO-1"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn caches_and_reuses_the_assembled_hls_output() {
        struct CountingTelemetry {
            hits: AtomicU64,
            inserts: AtomicU64,
        }

        impl shaul_core::Telemetry for CountingTelemetry {
            fn counter(&self, name: &str, value: u64, _labels: &[(&str, &str)]) {
                match name {
                    metrics::CACHE_HITS => {
                        self.hits.fetch_add(value, Ordering::Relaxed);
                    }
                    metrics::CACHE_INSERTS => {
                        self.inserts.fetch_add(value, Ordering::Relaxed);
                    }
                    _ => {}
                }
            }
        }

        fn media_request(
            origin: &str,
            destination: &Path,
            config: &CoreConfig,
            task_options: TaskOptions,
            events: EventSink,
        ) -> DownloadRequest {
            let metadata = BTreeMap::from([(ORIGIN_KEY.to_string(), origin.to_string())]);
            let file = ResourceFile {
                path: "out".to_string(),
                url: format!("{origin}/video.m3u8").parse().unwrap(),
                size: None,
                checksum: None,
                headers: Vec::new(),
                metadata: metadata.clone(),
                use_response_filename: false,
            };
            let resource = Resource {
                kind: ResourceKind::Custom {
                    protocol: HLS_PROTOCOL.to_string(),
                },
                name: "out".to_string(),
                files: vec![file],
                request: Default::default(),
                checksum: None,
                revision: None,
                metadata,
            };
            let options = config.resolve(destination, &task_options).unwrap();
            DownloadRequest {
                task_id: TaskId::nil(),
                resource,
                destination: destination.to_path_buf(),
                options,
                resume: None,
                cancel: CancellationToken::new(),
                events,
                checkpoint: Arc::new(NoopCheckpoint),
            }
        }

        let (origin, server) = spawn_media_server().await;
        let state = tempfile::tempdir().unwrap();
        let mut config = CoreConfig::default();
        config.download.content_cache_dir = Some(state.path().join("cache"));
        let backend = HlsBackend::new(
            Arc::new(HlsClient::new(&config).unwrap()),
            HttpBackend::new(&config).unwrap(),
        );
        let telemetry = Arc::new(CountingTelemetry {
            hits: AtomicU64::new(0),
            inserts: AtomicU64::new(0),
        });
        let events = EventSink::default().with_telemetry(telemetry.clone());
        let task_options = TaskOptions {
            content_cache: Some(true),
            ..TaskOptions::default()
        };

        let first_destination = tempfile::tempdir().unwrap();
        let first = backend
            .download(media_request(
                &origin,
                first_destination.path(),
                &config,
                task_options.clone(),
                events.clone(),
            ))
            .await
            .unwrap();
        let DownloadOutcome::Completed(first_files) = first else {
            panic!("expected a completed download");
        };
        assert_eq!(
            std::fs::read(&first_files[0].path).unwrap(),
            b"VIDEO-0VIDEO-1"
        );
        assert_eq!(telemetry.inserts.load(Ordering::Relaxed), 1);

        let second_destination = tempfile::tempdir().unwrap();
        let second = backend
            .download(media_request(
                &origin,
                second_destination.path(),
                &config,
                task_options,
                events,
            ))
            .await
            .unwrap();
        let DownloadOutcome::Completed(second_files) = second else {
            panic!("expected a completed download");
        };
        assert_eq!(
            std::fs::read(&second_files[0].path).unwrap(),
            b"VIDEO-0VIDEO-1"
        );
        assert_eq!(telemetry.hits.load(Ordering::Relaxed), 1);
        server.abort();
    }

    const LL_FIRST: &str = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n\
        #EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n\
        #EXT-X-PART-INF:PART-TARGET=0.05\n#EXT-X-MEDIA-SEQUENCE:0\n\
        #EXTINF:2.0,\nv0.ts\n\
        #EXT-X-PART:DURATION=1.0,URI=\"p1.0.ts\"\n\
        #EXT-X-PART:DURATION=1.0,URI=\"p1.1.ts\"\n";
    // A delta update: media sequence 1 and v0 omitted (the client already has
    // it). Parts still belong to sequence 2.
    const LL_SECOND: &str = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n\
        #EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n\
        #EXT-X-PART-INF:PART-TARGET=0.05\n#EXT-X-MEDIA-SEQUENCE:1\n\
        #EXTINF:2.0,\nv1.ts\n\
        #EXT-X-PART:DURATION=1.0,URI=\"p2.0.ts\"\n#EXT-X-ENDLIST\n";
    const LL_PARTIAL_FIRST: &str = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n\
        #EXT-X-PART-INF:PART-TARGET=0.05\n#EXT-X-MEDIA-SEQUENCE:0\n\
        #EXTINF:2.0,\nv0.ts\n#EXT-X-PART:DURATION=1.0,URI=\"p1.0.ts\"\n";
    const LL_PARTIAL_SECOND: &str = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n\
        #EXT-X-PART-INF:PART-TARGET=0.05\n#EXT-X-MEDIA-SEQUENCE:0\n\
        #EXTINF:2.0,\nv0.ts\n#EXTINF:2.0,\nv1.ts\n\
        #EXT-X-PART:DURATION=1.0,URI=\"p2.0.ts\"\n#EXT-X-ENDLIST\n";
    const LL_AUDIO_FIRST: &str = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n\
        #EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n\
        #EXT-X-PART-INF:PART-TARGET=0.05\n#EXT-X-MEDIA-SEQUENCE:0\n\
        #EXTINF:2.0,\na0.ts\n\
        #EXT-X-PART:DURATION=1.0,URI=\"q1.0.ts\"\n\
        #EXT-X-PART:DURATION=1.0,URI=\"q1.1.ts\"\n";
    // Delta update: a0 is omitted, so the media sequence advances to 1.
    const LL_AUDIO_SECOND: &str = "#EXTM3U\n#EXT-X-VERSION:9\n#EXT-X-TARGETDURATION:2\n\
        #EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES,CAN-SKIP-UNTIL=12.0\n\
        #EXT-X-PART-INF:PART-TARGET=0.05\n#EXT-X-MEDIA-SEQUENCE:1\n\
        #EXTINF:2.0,\na1.ts\n\
        #EXT-X-PART:DURATION=1.0,URI=\"q2.0.ts\"\n#EXT-X-ENDLIST\n";

    async fn spawn_ll_audio_server() -> (
        String,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let video_fetches = Arc::new(AtomicU64::new(0));
        let audio_fetches = Arc::new(AtomicU64::new(0));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let video_fetches = video_fetches.clone();
                let audio_fetches = audio_fetches.clone();
                let requests = recorded.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let read = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let target = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                    requests.lock().unwrap().push(target.clone());
                    let path = target.split('?').next().unwrap_or("/").to_string();
                    let body: Vec<u8> = match path.as_str() {
                        "/video.m3u8" => {
                            let fetch = video_fetches.fetch_add(1, Ordering::SeqCst);
                            if fetch == 0 { LL_FIRST } else { LL_SECOND }
                                .as_bytes()
                                .to_vec()
                        }
                        "/audio.m3u8" => {
                            let fetch = audio_fetches.fetch_add(1, Ordering::SeqCst);
                            if fetch == 0 {
                                LL_AUDIO_FIRST
                            } else {
                                LL_AUDIO_SECOND
                            }
                            .as_bytes()
                            .to_vec()
                        }
                        "/v0.ts" => b"V0".to_vec(),
                        "/v1.ts" => b"V1".to_vec(),
                        "/p1.0.ts" => b"P1.0".to_vec(),
                        "/p1.1.ts" => b"P1.1".to_vec(),
                        "/p2.0.ts" => b"P2.0".to_vec(),
                        "/a0.ts" => b"A0".to_vec(),
                        "/a1.ts" => b"A1".to_vec(),
                        "/q1.0.ts" => b"Q1.0".to_vec(),
                        "/q1.1.ts" => b"Q1.1".to_vec(),
                        "/q2.0.ts" => b"Q2.0".to_vec(),
                        _ => Vec::new(),
                    };
                    let status = if body.is_empty() {
                        "404 Not Found"
                    } else {
                        "200 OK"
                    };
                    let content_type = if path.ends_with(".m3u8") {
                        "application/vnd.apple.mpegurl"
                    } else {
                        "video/mp2t"
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                    let _ = stream.flush().await;
                });
            }
        });
        (origin, handle, requests)
    }

    async fn spawn_ll_hls_server(
        first: &'static str,
        second: &'static str,
    ) -> (
        String,
        tokio::task::JoinHandle<()>,
        Arc<std::sync::Mutex<Vec<String>>>,
    ) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let fetches = Arc::new(AtomicU64::new(0));
        let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
        let recorded = requests.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let fetches = fetches.clone();
                let requests = recorded.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let read = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let target = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                    requests.lock().unwrap().push(target.clone());
                    let path = target.split('?').next().unwrap_or("/").to_string();
                    let body: Vec<u8> = match path.as_str() {
                        "/live.m3u8" => {
                            let fetch = fetches.fetch_add(1, Ordering::SeqCst);
                            if fetch == 0 { first } else { second }.as_bytes().to_vec()
                        }
                        "/v0.ts" => b"V0".to_vec(),
                        "/v1.ts" => b"V1".to_vec(),
                        "/p1.0.ts" => b"P1.0".to_vec(),
                        "/p1.1.ts" => b"P1.1".to_vec(),
                        "/p2.0.ts" => b"P2.0".to_vec(),
                        _ => Vec::new(),
                    };
                    let status = if body.is_empty() {
                        "404 Not Found"
                    } else {
                        "200 OK"
                    };
                    let content_type = if path == "/live.m3u8" {
                        "application/vnd.apple.mpegurl"
                    } else {
                        "video/mp2t"
                    };
                    let response = format!(
                        "HTTP/1.1 {status}\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(response.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                    let _ = stream.flush().await;
                });
            }
        });
        (origin, handle, requests)
    }

    async fn record_ll_hls(
        first: &'static str,
        second: &'static str,
        task_options: TaskOptions,
    ) -> (Vec<u8>, Vec<String>) {
        let (origin, server, requests) = spawn_ll_hls_server(first, second).await;
        let destination = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let backend = HlsBackend::new(
            Arc::new(HlsClient::new(&core).unwrap()),
            HttpBackend::new(&core).unwrap(),
        );
        let metadata = BTreeMap::from([(ORIGIN_KEY.to_string(), origin.clone())]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/live.m3u8").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: HLS_PROTOCOL.to_string(),
            },
            name: "out".to_string(),
            files: vec![file],
            request: Default::default(),
            checksum: None,
            revision: None,
            metadata,
        };
        let options = core.resolve(destination.path(), &task_options).unwrap();
        let request = DownloadRequest {
            task_id: TaskId::nil(),
            resource,
            destination: destination.path().to_path_buf(),
            options,
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(NoopCheckpoint),
        };
        let outcome = backend.download(request).await.unwrap();
        server.abort();
        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        let requests = requests.lock().unwrap().clone();
        (std::fs::read(&files[0].path).unwrap(), requests)
    }

    #[tokio::test]
    async fn records_low_latency_parts_and_skips_covered_segments() {
        let (bytes, requests) = record_ll_hls(
            LL_FIRST,
            LL_SECOND,
            TaskOptions {
                live_segments: Some(3),
                ..TaskOptions::default()
            },
        )
        .await;
        assert_eq!(bytes, b"V0P1.0P1.1P2.0");
        assert!(
            requests
                .iter()
                .any(|path| path.contains("_HLS_msn=1") && path.contains("_HLS_part=2")),
            "blocking reload hints were not sent: {requests:?}"
        );
        assert!(
            requests.iter().any(|path| path.contains("_HLS_skip=YES")),
            "delta-update hints were not sent: {requests:?}"
        );
    }

    #[tokio::test]
    async fn falls_back_to_the_completed_segment_when_parts_are_incomplete() {
        let (bytes, _requests) = record_ll_hls(
            LL_PARTIAL_FIRST,
            LL_PARTIAL_SECOND,
            TaskOptions {
                live_segments: Some(3),
                ..TaskOptions::default()
            },
        )
        .await;
        assert_eq!(bytes, b"V0V1P2.0");
    }

    #[tokio::test]
    async fn records_low_latency_parts_for_alternate_audio() {
        let (origin, server, requests) = spawn_ll_audio_server().await;
        let destination = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let calls = Arc::new(AtomicU64::new(0));
        let mut backend = HlsBackend::new(
            Arc::new(HlsClient::new(&core).unwrap()),
            HttpBackend::new(&core).unwrap(),
        );
        backend.remuxer = Arc::new(FakeRemuxer {
            calls: calls.clone(),
        });

        let metadata = BTreeMap::from([
            (ORIGIN_KEY.to_string(), origin.clone()),
            (AUDIO_URI_KEY.to_string(), format!("{origin}/audio.m3u8")),
        ]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/video.m3u8").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: HLS_PROTOCOL.to_string(),
            },
            name: "out".to_string(),
            files: vec![file],
            request: Default::default(),
            checksum: None,
            revision: None,
            metadata,
        };
        let options = core
            .resolve(
                destination.path(),
                &TaskOptions {
                    mux_audio: Some(true),
                    live_segments: Some(3),
                    ..TaskOptions::default()
                },
            )
            .unwrap();
        let request = DownloadRequest {
            task_id: TaskId::nil(),
            resource,
            destination: destination.path().to_path_buf(),
            options,
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(NoopCheckpoint),
        };

        let outcome = backend.download(request).await.unwrap();
        server.abort();
        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(
            std::fs::read(&files[0].path).unwrap(),
            b"V0P1.0P1.1P2.0A0Q1.0Q1.1Q2.0"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        let requests = requests.lock().unwrap().clone();
        assert!(
            requests.iter().any(|path| path.starts_with("/audio.m3u8?")
                && path.contains("_HLS_msn=")
                && path.contains("_HLS_skip=YES")),
            "audio blocking/delta hints were not sent: {requests:?}"
        );
    }

    #[tokio::test]
    async fn records_and_remuxes_alternate_audio_for_live_hls() {
        let (origin, server) = spawn_live_audio_server().await;
        let destination = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let client = Arc::new(HlsClient::new(&core).unwrap());
        let http = HttpBackend::new(&core).unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let mut backend = HlsBackend::new(client, http);
        backend.remuxer = Arc::new(FakeRemuxer {
            calls: calls.clone(),
        });

        let metadata = BTreeMap::from([
            (ORIGIN_KEY.to_string(), origin.clone()),
            (AUDIO_URI_KEY.to_string(), format!("{origin}/audio.m3u8")),
        ]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/video.m3u8").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: HLS_PROTOCOL.to_string(),
            },
            name: "out".to_string(),
            files: vec![file],
            request: Default::default(),
            checksum: None,
            revision: None,
            metadata,
        };
        let options = core
            .resolve(
                destination.path(),
                &TaskOptions {
                    mux_audio: Some(true),
                    live_segments: Some(4),
                    ..TaskOptions::default()
                },
            )
            .unwrap();
        let request = DownloadRequest {
            task_id: TaskId::nil(),
            resource,
            destination: destination.path().to_path_buf(),
            options,
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(NoopCheckpoint),
        };

        let outcome = backend.download(request).await.unwrap();
        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        assert_eq!(files.len(), 1);
        assert_eq!(std::fs::read(&files[0].path).unwrap(), b"V0V1V2V3A0A1A2A3");
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[test]
    fn decrypts_aes_128_cbc_with_pkcs7() {
        let key = [7u8; 16];
        let iv = sequence_iv(42);
        let plaintext = b"hello HLS AES-128";
        let encryptor = cbc::Encryptor::<Aes128>::new(&Array::from(key), &Array::from(iv));
        let ciphertext = encryptor.encrypt_padded_vec::<Pkcs7>(plaintext);
        assert!(ciphertext.len().is_multiple_of(16));
        assert_ne!(ciphertext, plaintext);
        assert_eq!(decrypt_aes128(&key, &iv, &ciphertext).unwrap(), plaintext);
    }

    #[test]
    fn builds_sequence_ivs_as_big_endian() {
        assert_eq!(sequence_iv(0), [0u8; 16]);
        let mut expected = [0u8; 16];
        expected[15] = 1;
        assert_eq!(sequence_iv(1), expected);
        expected[8..].copy_from_slice(&42u64.to_be_bytes());
        assert_eq!(sequence_iv(42), expected);
    }

    #[test]
    fn strips_credentials_for_cross_origin_key_urls() {
        let request = RequestOptions {
            headers: vec![shaul_core::Header::new("Authorization", "Bearer secret").unwrap()],
            auth: Some(shaul_core::Auth::bearer("token")),
            ..RequestOptions::default()
        };
        let trust = Url::parse("https://origin.example/media.m3u8").unwrap();
        let cross = Url::parse("https://cdn.example/key.bin").unwrap();
        let filtered = request_for_origin(&request, &trust, &cross);
        assert!(filtered.auth.is_none());
        assert!(filtered.headers.is_empty());

        let same = request_for_origin(
            &request,
            &trust,
            &Url::parse("https://origin.example/key.bin").unwrap(),
        );
        assert!(same.auth.is_some());
        assert_eq!(same.headers.len(), 1);
    }
}
