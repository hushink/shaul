use std::collections::{BTreeMap, BTreeSet};
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::Duration;

use async_trait::async_trait;
use futures_util::stream::{self, StreamExt, TryStreamExt};
use serde::{Deserialize, Serialize};
use shaul_core::{
    BackendCapabilities, ByteRange, Checksum, ContentCache, DownloadBackend, DownloadOutcome,
    DownloadRequest, Error, EventKind, EventSink, FileOutcome, FileResume, ResolvedOptions,
    Resource, ResourceFile, ResourceKind, Result, VerifyMode, ensure_free_space, metrics,
    part_path, sanitize_file_name,
};
use shaul_http::HttpBackend;
use shaul_http::segment::{
    CheckpointWriter, apply_conflict_policy, concat, copy_file, create_dir_all, emit_progress,
    ensure_parent, options_for_origin, origin_url, path_for_manifest, relative_path,
    remove_dir_all_if_exists, remove_if_exists, request_for_origin, resolve_final_path,
    resumed_bytes, scan_completed, segment_name, stored_state, total_bytes, unique_path,
};
use tokio::io::AsyncWriteExt;
use tokio::sync::Mutex;
use url::Url;

use crate::client::DashClient;
use crate::mpd::{
    DashManifest, MAX_SEGMENTS, ManifestSelection, PeriodKey, RepresentationPart, SegmentBaseInfo,
    SegmentRef, SegmentTiming, SelectedRepresentation, SubtitleTrack, ThumbnailTrack, fingerprint,
};
use crate::parser::DASH_PROTOCOL;
use crate::remux::{FfmpegRemuxer, Remuxer};
use crate::sidx::parse_sidx;

const STATE_KEY: &str = "dash.state";
const TEMP_DIR_KEY: &str = "dash.temp_dir";
const AUDIO_TEMP_DIR_KEY: &str = "dash.audio_temp_dir";
const LIVE_KEY: &str = "dash.live";
const ORIGIN_KEY: &str = "dash.origin";
const SEGMENT_DIR_SUFFIX: &str = ".shaul.dash.parts";
const VIDEO_TRACK_NAME: &str = "video.track";
const AUDIO_TRACK_NAME: &str = "audio.track";
const INIT_NAME: &str = "init.bin";

/// Per-Period segment tracking for one live track.
#[derive(Clone)]
struct LivePeriodState {
    representation_id: String,
    last_timing: Option<SegmentTiming>,
    next_number: Option<u64>,
    timescale: Option<u64>,
}

/// One video or audio track recorded from a dynamic multi-Period manifest.
struct LiveTrack {
    category: Option<u8>,
    include: Vec<String>,
    exclude: Vec<String>,
    preferred_id: Option<String>,
    states: BTreeMap<PeriodKey, LivePeriodState>,
    ordered: Vec<u64>,
    total_duration: f64,
    next_file: u64,
    extension: Option<&'static str>,
    mime_type: Option<String>,
    codecs: Option<String>,
    initialization: Option<SegmentRef>,
    dir: PathBuf,
    init_path: Option<PathBuf>,
    initialized: bool,
    started: bool,
}

impl LiveTrack {
    fn new(
        category: Option<u8>,
        include: Vec<String>,
        exclude: Vec<String>,
        preferred_id: Option<String>,
        dir: PathBuf,
    ) -> Self {
        Self {
            category,
            include,
            exclude,
            preferred_id,
            states: BTreeMap::new(),
            ordered: Vec::new(),
            total_duration: 0.0,
            next_file: 0,
            extension: None,
            mime_type: None,
            codecs: None,
            initialization: None,
            dir,
            init_path: None,
            initialized: false,
            started: false,
        }
    }

    fn check_compatible(&self, selected: &SelectedRepresentation) -> Result<()> {
        if !self.initialized {
            return Ok(());
        }
        let label = if self.category == Some(1) {
            "audio"
        } else {
            "video"
        };
        if Some(selected.extension) != self.extension {
            return Err(Error::Backend(format!(
                "dynamic DASH {label} MIME types changed between Periods"
            )));
        }
        if let (Some(first), Some(next)) = (&self.mime_type, &selected.mime_type)
            && first != next
        {
            return Err(Error::Backend(format!(
                "dynamic DASH {label} MIME types changed between Periods"
            )));
        }
        if let (Some(first), Some(next)) = (&self.codecs, &selected.codecs)
            && first != next
        {
            return Err(Error::Backend(format!(
                "dynamic DASH {label} codecs changed between Periods"
            )));
        }
        if selected.initialization != self.initialization {
            return Err(Error::Backend(format!(
                "dynamic DASH {label} initialization segment changed between Periods"
            )));
        }
        Ok(())
    }

    fn initialize(&mut self, selected: &SelectedRepresentation) {
        if self.initialized {
            return;
        }
        self.extension = Some(selected.extension);
        self.mime_type = selected.mime_type.clone();
        self.codecs = selected.codecs.clone();
        self.initialization = selected.initialization.clone();
        self.preferred_id = Some(selected.id.clone());
        self.initialized = true;
    }

    /// First manifest Period that already has recorded state; older Periods
    /// are skipped so a live capture never re-downloads expired windows.
    ///
    /// The first poll starts at the last Period, because earlier entries in a
    /// live manifest are normally already expired.
    fn start_index(&self, manifest: &DashManifest) -> usize {
        if !self.started {
            return manifest.period_count().saturating_sub(1);
        }
        for index in 0..manifest.period_count() {
            if let Some(key) = manifest.period_key(index)
                && self.states.contains_key(&key)
            {
                return index;
            }
        }
        0
    }
}

/// DASH backend. Segments are downloaded concurrently through a shared
/// [`HttpBackend`] and concatenated into one output file.
#[derive(Clone)]
pub struct DashBackend {
    client: Arc<DashClient>,
    http: HttpBackend,
    remuxer: Arc<dyn Remuxer>,
}

impl DashBackend {
    /// Creates a DASH backend that uses `client` for manifests and `http` for
    /// segment transfers.
    pub fn new(client: Arc<DashClient>, http: HttpBackend) -> Self {
        Self {
            client,
            http,
            remuxer: Arc::new(FfmpegRemuxer::from_environment()),
        }
    }

    /// Overrides the `ffmpeg` executable used to mux a separate audio
    /// AdaptationSet into the video output.
    pub fn with_ffmpeg(mut self, binary: impl Into<PathBuf>) -> Self {
        self.remuxer = Arc::new(FfmpegRemuxer::new(binary));
        self
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_track(
        &self,
        request: &DownloadRequest,
        trust_origin: &Url,
        initialization: Option<&SegmentRef>,
        segments: &[SegmentRef],
        temp_dir: &Path,
        completed: &[usize],
        progress: &Arc<AtomicU64>,
        writer: &Arc<Mutex<CheckpointWriter>>,
        relative: &str,
        segment_events: &EventSink,
    ) -> Result<()> {
        let init_path = initialization.map(|_| temp_dir.join(INIT_NAME));
        let init_done = match &init_path {
            Some(path) => tokio::fs::try_exists(path).await.unwrap_or(false),
            None => true,
        };
        if let Some(init) = initialization
            && !init_done
        {
            let options = options_for_origin(&request.options, trust_origin, &init.url);
            let size = download_one(
                &self.http,
                request,
                &options,
                init,
                temp_dir,
                INIT_NAME,
                segment_events,
            )
            .await?;
            let current = progress.fetch_add(size, Ordering::Relaxed) + size;
            emit_progress(request, relative, progress);
            writer.lock().await.save_progress(request, current).await?;
        }

        let pending: Vec<usize> = (0..segments.len())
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
        stream::iter(pending)
            .map(|index| {
                let segment = &segments[index];
                let options = options_for_origin(&request_ref.options, trust_origin, &segment.url);
                let segment_events = segment_events.clone();
                let progress = progress.clone();
                let relative = relative.clone();
                let temp_dir = temp_dir_ref.clone();
                let writer = writer.clone();
                async move {
                    let size = download_one(
                        http,
                        request_ref,
                        &options,
                        segment,
                        &temp_dir,
                        &segment_name(index),
                        &segment_events,
                    )
                    .await?;
                    let current = progress.fetch_add(size, Ordering::Relaxed) + size;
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

    /// Fetches a SegmentBase `sidx` and replaces the single whole-object
    /// segment with byte-range subsegments.
    async fn expand_sidx(
        &self,
        request: &DownloadRequest,
        trust_origin: &Url,
        selected: &mut SelectedRepresentation,
        base: &SegmentBaseInfo,
        temp_dir: &Path,
    ) -> Result<()> {
        let [object] = &selected.segments[..] else {
            return Err(Error::Backend(
                "DASH SegmentBase sidx requires a single base object".to_string(),
            ));
        };
        if object.range.is_some() {
            return Err(Error::Backend(
                "DASH SegmentBase sidx cannot index a partial object".to_string(),
            ));
        }
        let object_url = object.url.clone();
        let options = options_for_origin(&request.options, trust_origin, &object_url);
        let segment_events =
            EventSink::default().with_telemetry(request.events.telemetry().clone());
        let index = SegmentRef {
            url: object_url.clone(),
            range: Some(base.index_range),
            timing: None,
        };
        download_one(
            &self.http,
            request,
            &options,
            &index,
            temp_dir,
            "index.sidx",
            &segment_events,
        )
        .await?;
        let bytes = tokio::fs::read(temp_dir.join("index.sidx")).await?;
        let sidx = parse_sidx(&bytes)?;
        if sidx
            .references
            .iter()
            .any(|reference| reference.reference_type != 0)
        {
            return Err(Error::Backend(
                "hierarchical DASH sidx references are not supported".to_string(),
            ));
        }
        let mut start = base
            .index_range
            .start
            .checked_add(sidx.box_end)
            .and_then(|value| value.checked_add(sidx.first_offset))
            .ok_or_else(|| Error::Backend("DASH sidx byte offset overflows".to_string()))?;
        let mut segments = Vec::with_capacity(sidx.references.len());
        for reference in &sidx.references {
            if reference.size == 0 {
                return Err(Error::Backend(
                    "DASH sidx reference has zero size".to_string(),
                ));
            }
            let end = start
                .checked_add(reference.size)
                .ok_or_else(|| Error::Backend("DASH sidx byte range overflows".to_string()))?;
            segments.push(SegmentRef {
                url: object_url.clone(),
                range: Some(ByteRange::new(start, end)?),
                timing: None,
            });
            start = end;
        }
        if segments.is_empty() {
            return Err(Error::Backend(
                "DASH sidx contains no media references".to_string(),
            ));
        }
        let initialization = base.initialization_range.map(|range| SegmentRef {
            url: object_url.clone(),
            range: Some(range),
            timing: None,
        });
        selected.initialization = initialization.clone();
        selected.parts = vec![RepresentationPart {
            initialization,
            segments: segments.clone(),
        }];
        selected.segments = segments;
        Ok(())
    }

    /// Downloads each static Period into its own directory, remuxes each
    /// Period's video and optional audio, then concatenates the Period files.
    #[allow(clippy::too_many_arguments)]
    async fn download_remuxed_periods(
        &self,
        request: &DownloadRequest,
        trust_origin: &Url,
        selected: &SelectedRepresentation,
        audio: Option<&SelectedRepresentation>,
        temp_dir: &Path,
        final_path: &Path,
        relative: &str,
        progress: &Arc<AtomicU64>,
        writer: &Arc<Mutex<CheckpointWriter>>,
        segment_events: &EventSink,
    ) -> Result<u64> {
        let mut period_files = Vec::with_capacity(selected.parts.len());
        for (index, part) in selected.parts.iter().enumerate() {
            let period_dir = temp_dir.join(format!("period-{index:05}"));
            create_dir_all(&period_dir).await?;
            let completed = scan_completed(&period_dir, part.segments.len()).await;
            let init_path = part
                .initialization
                .as_ref()
                .map(|_| period_dir.join(INIT_NAME));
            let resumed = resumed_bytes(&period_dir, &completed, init_path.as_deref()).await?;
            if resumed > 0 {
                let current = progress.fetch_add(resumed, Ordering::Relaxed) + resumed;
                emit_progress(request, relative, progress);
                writer.lock().await.save_progress(request, current).await?;
            }
            self.download_track(
                request,
                trust_origin,
                part.initialization.as_ref(),
                &part.segments,
                &period_dir,
                &completed,
                progress,
                writer,
                relative,
                segment_events,
            )
            .await?;
            let video_track = period_dir.join(VIDEO_TRACK_NAME);
            concat(
                &video_track,
                &period_dir,
                init_path.as_deref(),
                part.segments.len(),
            )
            .await?;

            let period_file = if let Some(audio) = audio {
                let audio_part = audio.parts.get(index).ok_or_else(|| {
                    Error::Backend(
                        "DASH audio Period count does not match the video selection".to_string(),
                    )
                })?;
                let audio_dir = temp_dir.join(format!("period-{index:05}.audio"));
                create_dir_all(&audio_dir).await?;
                let audio_completed = scan_completed(&audio_dir, audio_part.segments.len()).await;
                let audio_init = audio_part
                    .initialization
                    .as_ref()
                    .map(|_| audio_dir.join(INIT_NAME));
                let audio_resumed =
                    resumed_bytes(&audio_dir, &audio_completed, audio_init.as_deref()).await?;
                if audio_resumed > 0 {
                    let current =
                        progress.fetch_add(audio_resumed, Ordering::Relaxed) + audio_resumed;
                    emit_progress(request, relative, progress);
                    writer.lock().await.save_progress(request, current).await?;
                }
                self.download_track(
                    request,
                    trust_origin,
                    audio_part.initialization.as_ref(),
                    &audio_part.segments,
                    &audio_dir,
                    &audio_completed,
                    progress,
                    writer,
                    relative,
                    segment_events,
                )
                .await?;
                let audio_track = audio_dir.join(AUDIO_TRACK_NAME);
                concat(
                    &audio_track,
                    &audio_dir,
                    audio_init.as_deref(),
                    audio_part.segments.len(),
                )
                .await?;

                let output = temp_dir.join(format!("period-{index:05}.{}", selected.extension));
                let remuxer = self.remuxer.clone();
                let video = video_track.clone();
                let audio_path = audio_track.clone();
                let output_for_task = output.clone();
                let result = tokio::task::spawn_blocking(move || {
                    remuxer.remux(&video, &audio_path, &output_for_task)
                })
                .await
                .map_err(|error| Error::Backend(format!("ffmpeg task failed: {error}")))?;
                if let Err(error) = result {
                    let _ = remove_if_exists(&output).await;
                    return Err(error);
                }
                output
            } else {
                video_track
            };
            period_files.push(period_file);
        }

        let mut total = 0u64;
        for (index, part) in selected.parts.iter().enumerate() {
            let period_dir = temp_dir.join(format!("period-{index:05}"));
            let init_path = part
                .initialization
                .as_ref()
                .map(|_| period_dir.join(INIT_NAME));
            total += total_bytes(&period_dir, part.segments.len(), init_path.as_deref()).await?;
            if let Some(audio_part) = audio.and_then(|audio| audio.parts.get(index)) {
                let audio_dir = temp_dir.join(format!("period-{index:05}.audio"));
                let audio_init = audio_part
                    .initialization
                    .as_ref()
                    .map(|_| audio_dir.join(INIT_NAME));
                total += total_bytes(&audio_dir, audio_part.segments.len(), audio_init.as_deref())
                    .await?;
            }
        }
        if request.options.disk_space_check {
            ensure_free_space(&request.destination, total)?;
        }

        let output_part = part_path(final_path);
        let remuxer = self.remuxer.clone();
        let inputs = period_files;
        let output = output_part.clone();
        let format = selected.extension;
        let transcode = request.options.transcode_periods;
        let result = tokio::task::spawn_blocking(move || {
            if transcode {
                remuxer.transcode_periods(&inputs, &output, format)
            } else {
                remuxer.concat_periods(&inputs, &output, format)
            }
        })
        .await
        .map_err(|error| Error::Backend(format!("ffmpeg task failed: {error}")))?;
        if let Err(error) = result {
            let _ = remove_if_exists(&output_part).await;
            return Err(error);
        }
        let written = tokio::fs::metadata(&output_part).await?.len();
        remove_if_exists(final_path).await?;
        tokio::fs::rename(&output_part, final_path).await?;
        Ok(written)
    }

    /// Downloads text tracks as sidecar files next to the primary output.
    async fn download_subtitle_sidecars(
        &self,
        request: &DownloadRequest,
        trust_origin: &Url,
        tracks: &[SubtitleTrack],
        temp_dir: &Path,
        final_path: &Path,
    ) -> Result<Vec<FileOutcome>> {
        let segment_events =
            EventSink::default().with_telemetry(request.events.telemetry().clone());
        let mut used_labels = BTreeSet::new();
        let mut outcomes = Vec::with_capacity(tracks.len());
        for (index, track) in tracks.iter().enumerate() {
            let dir = temp_dir.join(format!("subtitle-{index:05}"));
            create_dir_all(&dir).await?;
            let init_path = track.initialization.as_ref().map(|_| dir.join(INIT_NAME));
            if let Some(init) = &track.initialization {
                let init_path = init_path.as_ref().expect("subtitle init path");
                if !tokio::fs::try_exists(init_path).await.unwrap_or(false) {
                    let options = options_for_origin(&request.options, trust_origin, &init.url);
                    download_one(
                        &self.http,
                        request,
                        &options,
                        init,
                        &dir,
                        INIT_NAME,
                        &segment_events,
                    )
                    .await?;
                }
            }
            let completed = scan_completed(&dir, track.segments.len()).await;
            for (segment_index, segment) in track.segments.iter().enumerate() {
                if completed.contains(&segment_index) {
                    continue;
                }
                let options = options_for_origin(&request.options, trust_origin, &segment.url);
                download_one(
                    &self.http,
                    request,
                    &options,
                    segment,
                    &dir,
                    &segment_name(segment_index),
                    &segment_events,
                )
                .await?;
            }
            let mut output = subtitle_output_path(final_path, track, index, &mut used_labels);
            if request.resume.is_none() {
                output = apply_conflict_policy(output, &request.options).await?;
            }
            concat(&output, &dir, init_path.as_deref(), track.segments.len()).await?;
            let size = tokio::fs::metadata(&output).await?.len();
            let relative = relative_path(&request.destination, &output);
            // Sidecars are auxiliary outputs; a task-level checksum and the
            // verify policy apply to the primary media file.
            outcomes.push(FileOutcome::new(output, relative, size, None, true));
        }
        Ok(outcomes)
    }

    /// Downloads image tracks into sidecar directories next to the output.
    async fn download_thumbnail_sidecars(
        &self,
        request: &DownloadRequest,
        trust_origin: &Url,
        tracks: &[ThumbnailTrack],
        temp_dir: &Path,
        final_path: &Path,
    ) -> Result<Vec<FileOutcome>> {
        let segment_events =
            EventSink::default().with_telemetry(request.events.telemetry().clone());
        let labels = thumbnail_labels(tracks);
        let multiple = tracks.len() > 1;
        let mut outcomes = Vec::new();
        for (track_index, track) in tracks.iter().enumerate() {
            let dir = temp_dir.join(format!("thumbnails-{track_index:05}"));
            create_dir_all(&dir).await?;
            let completed = scan_completed(&dir, track.segments.len()).await;
            for (segment_index, segment) in track.segments.iter().enumerate() {
                if completed.contains(&segment_index) {
                    continue;
                }
                let options = options_for_origin(&request.options, trust_origin, &segment.url);
                download_one(
                    &self.http,
                    request,
                    &options,
                    segment,
                    &dir,
                    &segment_name(segment_index),
                    &segment_events,
                )
                .await?;
            }

            let output_dir = thumbnail_output_dir(final_path, &labels[track_index], multiple);
            let output_dir = if request.resume.is_none() {
                apply_directory_conflict_policy(output_dir, &request.options).await?
            } else {
                output_dir
            };
            create_dir_all(&output_dir).await?;
            for segment_index in 0..track.segments.len() {
                let source = dir.join(segment_name(segment_index));
                let target =
                    output_dir.join(format!("{:05}.{}", segment_index + 1, track.extension));
                remove_if_exists(&target).await?;
                tokio::fs::rename(&source, &target).await?;
                let size = tokio::fs::metadata(&target).await?.len();
                let relative = relative_path(&request.destination, &target);
                // Thumbnails are auxiliary outputs; a task-level checksum and
                // the verify policy apply to the primary media file.
                outcomes.push(FileOutcome::new(target, relative, size, None, true));
            }
        }
        Ok(outcomes)
    }
}

async fn apply_directory_conflict_policy(
    path: PathBuf,
    options: &ResolvedOptions,
) -> Result<PathBuf> {
    if !tokio::fs::try_exists(&path).await? {
        return Ok(path);
    }
    if options.overwrite {
        tokio::fs::remove_dir_all(&path).await?;
        return Ok(path);
    }
    if options.rename_on_conflict {
        return unique_path(&path).await;
    }
    Err(Error::Backend(format!(
        "destination already exists: {} (use --force or --rename)",
        path.display()
    )))
}

fn segments_exceed_budget(primary: usize, audio: usize, sidecar: u64) -> bool {
    (primary as u64)
        .saturating_add(audio as u64)
        .saturating_add(sidecar)
        > MAX_SEGMENTS
}

fn thumbnail_labels(tracks: &[ThumbnailTrack]) -> Vec<String> {
    let mut used = BTreeSet::new();
    tracks
        .iter()
        .enumerate()
        .map(|(index, track)| {
            let mut label = sanitize_file_name(&track.label);
            if label.is_empty() || label == "." {
                label = format!("track-{}", index + 1);
            }
            let mut candidate = label.clone();
            let mut suffix = 2usize;
            while !used.insert(candidate.clone()) {
                candidate = format!("{label}-{suffix}");
                suffix += 1;
            }
            candidate
        })
        .collect()
}

fn thumbnail_output_dir(final_path: &Path, label: &str, multiple: bool) -> PathBuf {
    let stem = final_path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "stream".to_string());
    let name = if multiple {
        format!("{stem}.thumbnails.{label}")
    } else {
        format!("{stem}.thumbnails")
    };
    final_path.with_file_name(name)
}

fn subtitle_output_path(
    final_path: &Path,
    track: &SubtitleTrack,
    index: usize,
    used_labels: &mut BTreeSet<String>,
) -> PathBuf {
    let stem = final_path
        .file_stem()
        .map(|stem| stem.to_string_lossy().to_string())
        .unwrap_or_else(|| "stream".to_string());
    let mut label = sanitize_file_name(&track.label);
    if label.is_empty() || label == "." {
        label = format!("track-{}", index + 1);
    }
    let mut candidate = label.clone();
    let mut suffix = 2usize;
    while !used_labels.insert(candidate.clone()) {
        candidate = format!("{label}-{suffix}");
        suffix += 1;
    }
    final_path.with_file_name(format!("{stem}.{candidate}.{}", track.extension))
}

#[derive(Clone, Debug, Default, Serialize, Deserialize)]
struct ResumeState {
    fingerprint: String,
    representation: String,
    segment_count: usize,
    #[serde(default)]
    audio_representation: Option<String>,
    #[serde(default)]
    audio_segment_count: usize,
    #[serde(default)]
    remuxed: bool,
    #[serde(default)]
    period_segment_counts: Vec<usize>,
    #[serde(default)]
    period_audio_segment_counts: Vec<usize>,
}

/// Source-addressed key for the assembled DASH output.
fn keyed_cache_key(state: &ResumeState, transcode: bool) -> String {
    let state = serde_json::to_string(state).unwrap_or_default();
    format!("dash:v1:{}:{transcode}:{state}", env!("CARGO_PKG_VERSION"))
}

#[async_trait]
impl DownloadBackend for DashBackend {
    fn name(&self) -> &'static str {
        DASH_PROTOCOL
    }

    fn capabilities(&self) -> BackendCapabilities {
        BackendCapabilities::new(false, true, false)
    }

    fn supports(&self, resource: &Resource) -> bool {
        matches!(
            &resource.kind,
            ResourceKind::Custom { protocol } if protocol == DASH_PROTOCOL
        )
    }

    async fn download(&self, request: DownloadRequest) -> Result<DownloadOutcome> {
        if request.resource.files.len() != 1 {
            return Err(Error::Backend(
                "DASH resources must contain exactly one file".to_string(),
            ));
        }
        let file = request.resource.files[0].clone();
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
        let (text, manifest_url) = self
            .client
            .fetch_text_with_mirrors(
                &file.url,
                &request.options.mirrors,
                &request.options.request,
                &trust_origin,
                &request.cancel,
                |message| {
                    request.events.emit(EventKind::Warning {
                        task_id: Some(request.task_id),
                        message,
                    });
                },
            )
            .await?;
        let manifest = crate::xlink::parse_manifest(
            &manifest_url,
            &text,
            &self.client,
            &request.options.request,
            &trust_origin,
            &request.cancel,
        )
        .await?;
        let period = request
            .options
            .period
            .as_deref()
            .map(|selector| manifest.period_index(selector))
            .transpose()?;
        if period.is_some() && manifest.is_dynamic() {
            return Err(Error::Backend(
                "DASH Period selection is not supported for live manifests".to_string(),
            ));
        }
        let selection = match period {
            Some(index) => ManifestSelection {
                representation: manifest.select_in_period(
                    index,
                    None,
                    &request.options.include,
                    &request.options.exclude,
                    None,
                )?,
                requires_remux: false,
            },
            None => manifest.select_with_remux(
                &request.options.include,
                &request.options.exclude,
                request.options.remux_periods || request.options.transcode_periods,
            )?,
        };
        let audio_selection = if request.options.mux_audio {
            match period {
                Some(index) => manifest
                    .select_audio_in_period(
                        index,
                        &request.options.audio_include,
                        &request.options.audio_exclude,
                    )?
                    .map(|representation| ManifestSelection {
                        representation,
                        requires_remux: false,
                    }),
                None => manifest.select_audio_with_remux(
                    &request.options.audio_include,
                    &request.options.audio_exclude,
                    request.options.remux_periods || request.options.transcode_periods,
                )?,
            }
        } else {
            None
        };
        let requires_remux = selection.requires_remux
            || audio_selection
                .as_ref()
                .is_some_and(|audio| audio.requires_remux);
        let selected = selection.representation;
        let audio = audio_selection.map(|audio| audio.representation);
        let subtitle_tracks = if request.options.subtitles {
            if manifest.is_dynamic() {
                request.events.emit(EventKind::Warning {
                    task_id: Some(request.task_id),
                    message: "DASH subtitle sidecars are not supported for live captures"
                        .to_string(),
                });
                Vec::new()
            } else {
                manifest.select_subtitles_in_period(period)?
            }
        } else {
            Vec::new()
        };
        let thumbnail_tracks = if request.options.thumbnails {
            if manifest.is_dynamic() {
                request.events.emit(EventKind::Warning {
                    task_id: Some(request.task_id),
                    message: "DASH thumbnail sidecars are not supported for live captures"
                        .to_string(),
                });
                Vec::new()
            } else {
                manifest.select_thumbnails_in_period(period)?
            }
        } else {
            Vec::new()
        };
        let sidecar_segments = subtitle_tracks
            .iter()
            .map(|track| track.segments.len() as u64)
            .sum::<u64>()
            + thumbnail_tracks
                .iter()
                .map(|track| track.segments.len() as u64)
                .sum::<u64>();
        if segments_exceed_budget(
            selected.segments.len(),
            audio.as_ref().map_or(0, |audio| audio.segments.len()),
            sidecar_segments,
        ) {
            return Err(Error::Backend(format!(
                "DASH selection exceeds {MAX_SEGMENTS} segments including sidecars"
            )));
        }
        if manifest.is_dynamic() {
            return self
                .download_live(
                    request,
                    file,
                    checksum,
                    trust_origin,
                    manifest_url,
                    manifest,
                    selected,
                    audio,
                )
                .await;
        }

        let (base_final, _) = resolve_final_path(&request, &file, selected.extension)?;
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

        let mut selected = selected;
        if let Some(base) = selected.segment_base.clone() {
            create_dir_all(&temp_dir).await?;
            if let Err(error) = self
                .expand_sidx(&request, &trust_origin, &mut selected, &base, &temp_dir)
                .await
            {
                request.events.emit(EventKind::Warning {
                    task_id: Some(request.task_id),
                    message: format!(
                        "could not use the DASH SegmentBase index ({error}); \
                         downloading the whole object"
                    ),
                });
            }
            selected.segment_base = None;
        }

        let segment_count = selected.segments.len();
        let audio_segment_count = audio.as_ref().map_or(0, |audio| audio.segments.len());
        let current_state = ResumeState {
            fingerprint: fingerprint(&text),
            representation: selected.id.clone(),
            segment_count,
            audio_representation: audio.as_ref().map(|audio| audio.id.clone()),
            audio_segment_count,
            remuxed: requires_remux,
            period_segment_counts: if requires_remux {
                selected
                    .parts
                    .iter()
                    .map(|part| part.segments.len())
                    .collect()
            } else {
                Vec::new()
            },
            period_audio_segment_counts: if requires_remux {
                audio
                    .as_ref()
                    .map(|audio| audio.parts.iter().map(|part| part.segments.len()).collect())
                    .unwrap_or_default()
            } else {
                Vec::new()
            },
        };
        let expected_final = path_for_manifest(&request.destination, &final_path);
        let can_resume = stored
            .as_ref()
            .is_some_and(|stored| stored.final_path == expected_final)
            && stored_state(stored.as_ref(), STATE_KEY).is_some_and(|state: ResumeState| {
                state.fingerprint == current_state.fingerprint
                    && state.representation == current_state.representation
                    && state.segment_count == current_state.segment_count
                    && state.audio_representation == current_state.audio_representation
                    && state.audio_segment_count == current_state.audio_segment_count
                    && state.remuxed == current_state.remuxed
                    && state.period_segment_counts == current_state.period_segment_counts
                    && state.period_audio_segment_counts
                        == current_state.period_audio_segment_counts
            });
        if let Some(stored) = &stored {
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
            && request.options.verify != VerifyMode::Disabled
            && !request.options.subtitles
            && !request.options.thumbnails)
            .then(|| keyed_cache_key(&current_state, request.options.transcode_periods));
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
                                "could not materialize a cached DASH output"
                            ),
                        }
                    }
                    Ok(None) => request
                        .events
                        .telemetry()
                        .counter(metrics::CACHE_MISSES, 1, &[]),
                    Err(error) => {
                        tracing::debug!(%error, "could not read the DASH output cache")
                    }
                },
                Err(error) => tracing::debug!(%error, "could not open the DASH output cache"),
            }
        }
        create_dir_all(&temp_dir).await?;
        if let Some(audio_temp_dir) = &audio_temp_dir {
            create_dir_all(audio_temp_dir).await?;
        }

        let completed = if can_resume {
            scan_completed(&temp_dir, segment_count).await
        } else {
            Vec::new()
        };
        let audio_completed = match (&audio, can_resume) {
            (Some(audio), true) => {
                scan_completed(
                    audio_temp_dir.as_ref().expect("audio temp dir"),
                    audio.segments.len(),
                )
                .await
            }
            _ => Vec::new(),
        };
        let init_path = selected
            .initialization
            .as_ref()
            .map(|_| temp_dir.join(INIT_NAME));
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
            let audio_init = audio
                .initialization
                .as_ref()
                .map(|_| audio_dir.join(INIT_NAME));
            resumed += resumed_bytes(audio_dir, &audio_completed, audio_init.as_deref()).await?;
        }
        let progress = Arc::new(AtomicU64::new(resumed));
        emit_progress(&request, &relative, &progress);

        let mut resume_metadata = BTreeMap::from([
            (
                STATE_KEY.to_string(),
                serde_json::to_string(&current_state).map_err(|error| {
                    Error::Backend(format!("could not serialize DASH state: {error}"))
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
        let written = if requires_remux {
            self.download_remuxed_periods(
                &request,
                &trust_origin,
                &selected,
                audio.as_ref(),
                &temp_dir,
                &final_path,
                &relative,
                &progress,
                &writer,
                &segment_events,
            )
            .await?
        } else {
            if let Some(init) = &selected.initialization
                && !init_done
            {
                let options = options_for_origin(&request.options, &trust_origin, &init.url);
                let size = download_one(
                    &self.http,
                    &request,
                    &options,
                    init,
                    &temp_dir,
                    INIT_NAME,
                    &segment_events,
                )
                .await?;
                let current = progress.fetch_add(size, Ordering::Relaxed) + size;
                emit_progress(&request, &relative, &progress);
                writer.lock().await.save_progress(&request, current).await?;
            }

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
                let segments = &selected.segments;
                let trust_origin = &trust_origin;
                stream::iter(pending)
                    .map(|index| {
                        let segment = &segments[index];
                        let options =
                            options_for_origin(&request_ref.options, trust_origin, &segment.url);
                        let segment_events = segment_events.clone();
                        let progress = progress.clone();
                        let relative = relative.clone();
                        let temp_dir = temp_dir_ref.clone();
                        let writer = writer.clone();
                        async move {
                            let size = download_one(
                                http,
                                request_ref,
                                &options,
                                segment,
                                &temp_dir,
                                &segment_name(index),
                                &segment_events,
                            )
                            .await?;
                            let current = progress.fetch_add(size, Ordering::Relaxed) + size;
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
                self.download_track(
                    &request,
                    &trust_origin,
                    audio.initialization.as_ref(),
                    &audio.segments,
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
                let audio_init = audio
                    .initialization
                    .as_ref()
                    .map(|_| audio_dir.join(INIT_NAME));
                total +=
                    total_bytes(audio_dir, audio.segments.len(), audio_init.as_deref()).await?;
            }
            if request.options.disk_space_check {
                ensure_free_space(&request.destination, total)?;
            }
            if let Some(audio) = &audio {
                let audio_dir = audio_temp_dir.as_ref().expect("audio temp dir");
                let video_track = temp_dir.join(VIDEO_TRACK_NAME);
                let audio_track = audio_dir.join(AUDIO_TRACK_NAME);
                concat(&video_track, &temp_dir, init_path.as_deref(), segment_count).await?;
                let audio_init = audio
                    .initialization
                    .as_ref()
                    .map(|_| audio_dir.join(INIT_NAME));
                concat(
                    &audio_track,
                    audio_dir,
                    audio_init.as_deref(),
                    audio.segments.len(),
                )
                .await?;
                let output_part = part_path(&final_path);
                let remuxer = self.remuxer.clone();
                let video = video_track.clone();
                let audio_path = audio_track.clone();
                let output = output_part.clone();
                let result = tokio::task::spawn_blocking(move || {
                    remuxer.remux(&video, &audio_path, &output)
                })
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
            }
        };

        let subtitle_outcomes = if subtitle_tracks.is_empty() {
            Vec::new()
        } else {
            self.download_subtitle_sidecars(
                &request,
                &trust_origin,
                &subtitle_tracks,
                &temp_dir,
                &final_path,
            )
            .await?
        };
        let thumbnail_outcomes = if thumbnail_tracks.is_empty() {
            Vec::new()
        } else {
            self.download_thumbnail_sidecars(
                &request,
                &trust_origin,
                &thumbnail_tracks,
                &temp_dir,
                &final_path,
            )
            .await?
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
                        "could not cache the DASH output"
                    ),
                },
                Err(error) => tracing::debug!(%error, "could not open the DASH output cache"),
            }
        }
        let mut outcomes = Vec::with_capacity(1 + subtitle_outcomes.len());
        outcomes.push(FileOutcome::new(
            final_path, relative, written, checksum, false,
        ));
        outcomes.extend(subtitle_outcomes);
        outcomes.extend(thumbnail_outcomes);
        Ok(DownloadOutcome::Completed(outcomes))
    }
}

impl DashBackend {
    #[allow(clippy::too_many_arguments)]
    async fn download_live(
        &self,
        request: DownloadRequest,
        file: ResourceFile,
        checksum: Option<Checksum>,
        trust_origin: Url,
        mut manifest_url: Url,
        mut manifest: DashManifest,
        selected: SelectedRepresentation,
        audio: Option<SelectedRepresentation>,
    ) -> Result<DownloadOutcome> {
        let duration_limit = request.options.live_duration_secs;
        let segment_limit = request.options.live_segments;
        if duration_limit == Some(0) || segment_limit == Some(0) {
            return Err(Error::Config(
                "live DASH limits must be greater than zero".to_string(),
            ));
        }
        if duration_limit.is_none() && segment_limit.is_none() {
            return Err(Error::Config(
                "live DASH capture requires --live-duration or --live-segments".to_string(),
            ));
        }

        let extension = selected.extension;
        let (final_path, _) = resolve_final_path(&request, &file, extension)?;
        let final_path = apply_conflict_policy(final_path, &request.options).await?;
        let relative = relative_path(&request.destination, &final_path);
        let part = part_path(&final_path);
        let temp_relative = format!("{relative}{SEGMENT_DIR_SUFFIX}");
        let temp_dir = request.destination.join(&temp_relative);
        // Live captures are not resumable: always start from a clean window.
        remove_dir_all_if_exists(&temp_dir).await?;
        create_dir_all(&temp_dir).await?;
        let audio_temp_relative = audio
            .as_ref()
            .map(|_| format!("{relative}.audio{SEGMENT_DIR_SUFFIX}"));
        let audio_temp_dir = audio_temp_relative
            .as_ref()
            .map(|relative| request.destination.join(relative));
        if let Some(dir) = &audio_temp_dir {
            remove_dir_all_if_exists(dir).await?;
            create_dir_all(dir).await?;
        }

        let mut manifest_request =
            request_for_origin(&request.options.request, &trust_origin, &manifest_url);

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

        let segment_events =
            EventSink::default().with_telemetry(request.events.telemetry().clone());
        let mut video_track = LiveTrack::new(
            None,
            request.options.include.clone(),
            request.options.exclude.clone(),
            Some(selected.id.clone()),
            temp_dir.clone(),
        );
        let mut audio_track = audio.map(|audio| {
            LiveTrack::new(
                Some(1),
                request.options.audio_include.clone(),
                request.options.audio_exclude.clone(),
                Some(audio.id),
                audio_temp_dir
                    .clone()
                    .expect("audio temp dir exists when audio is selected"),
            )
        });
        let interval = selected.minimum_update_period_secs.unwrap_or(5.0);

        loop {
            if let Some(track) = &mut audio_track {
                self.record_live_track(
                    &request,
                    &trust_origin,
                    &manifest,
                    track,
                    &progress,
                    &relative,
                    &segment_events,
                    &writer,
                    None,
                    None,
                )
                .await?;
            }
            let (limit_reached, last_ended) = self
                .record_live_track(
                    &request,
                    &trust_origin,
                    &manifest,
                    &mut video_track,
                    &progress,
                    &relative,
                    &segment_events,
                    &writer,
                    duration_limit,
                    segment_limit,
                )
                .await?;
            if limit_reached || last_ended || !manifest.is_dynamic() {
                break;
            }

            let wait = Duration::from_secs_f64(interval.clamp(1.0, 60.0));
            tokio::select! {
                _ = request.cancel.cancelled() => return Err(Error::Cancelled),
                _ = tokio::time::sleep(wait) => {}
            }

            let (text, next_url) = self
                .client
                .fetch_text(&manifest_url, &manifest_request, &request.cancel)
                .await?;
            let next_manifest = DashManifest::parse(&next_url, &text)?;
            if next_url != manifest_url {
                manifest_url = next_url;
                manifest_request =
                    request_for_origin(&request.options.request, &trust_origin, &manifest_url);
            }
            manifest = next_manifest;
        }

        if video_track.ordered.is_empty() {
            return Err(Error::Backend(
                "dynamic DASH capture recorded no segments".to_string(),
            ));
        }
        let mut total = total_live_bytes(
            &temp_dir,
            video_track.init_path.as_deref(),
            &video_track.ordered,
        )
        .await?;
        if let Some(track) = &audio_track {
            total +=
                total_live_bytes(&track.dir, track.init_path.as_deref(), &track.ordered).await?;
        }
        if request.options.disk_space_check {
            ensure_free_space(&request.destination, total)?;
        }
        let written = if let Some(track) = &audio_track
            && !track.ordered.is_empty()
        {
            let video_path = temp_dir.join(VIDEO_TRACK_NAME);
            let audio_path = track.dir.join(AUDIO_TRACK_NAME);
            concat_live(
                &video_path,
                &temp_dir,
                video_track.init_path.as_deref(),
                &video_track.ordered,
            )
            .await?;
            concat_live(
                &audio_path,
                &track.dir,
                track.init_path.as_deref(),
                &track.ordered,
            )
            .await?;
            let output_part = part_path(&final_path);
            let remuxer = self.remuxer.clone();
            let video = video_path.clone();
            let audio_path_for_remux = audio_path.clone();
            let output = output_part.clone();
            let result = tokio::task::spawn_blocking(move || {
                remuxer.remux(&video, &audio_path_for_remux, &output)
            })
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
            concat_live(
                &final_path,
                &temp_dir,
                video_track.init_path.as_deref(),
                &video_track.ordered,
            )
            .await?
        };

        {
            let mut writer = writer.lock().await;
            writer.save_total(&request, written).await?;
        }
        let _ = tokio::fs::remove_dir_all(&temp_dir).await;
        if let Some(track) = &audio_track {
            let _ = tokio::fs::remove_dir_all(&track.dir).await;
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

    /// Records every currently available segment of `track` across the
    /// manifest's Periods.
    ///
    /// Returns `(limit_reached, last_period_ended)`. Limits are applied only
    /// when `track.category` is `None` (the video track).
    #[allow(clippy::too_many_arguments)]
    async fn record_live_track(
        &self,
        request: &DownloadRequest,
        trust_origin: &Url,
        manifest: &DashManifest,
        track: &mut LiveTrack,
        progress: &Arc<AtomicU64>,
        relative: &str,
        segment_events: &EventSink,
        writer: &Arc<Mutex<CheckpointWriter>>,
        duration_limit: Option<u64>,
        segment_limit: Option<usize>,
    ) -> Result<(bool, bool)> {
        let label = if track.category == Some(1) {
            "audio"
        } else {
            "video"
        };
        let start = track.start_index(manifest);
        track.started = true;
        let last_index = manifest.period_count().saturating_sub(1);
        let mut last_ended = false;

        for index in start..manifest.period_count() {
            if request.cancel.is_cancelled() {
                return Err(Error::Cancelled);
            }
            let Some(key) = manifest.period_key(index) else {
                continue;
            };
            let selected = if let Some(state) = track.states.get(&key) {
                manifest.select_representation_in_period(index, &state.representation_id)?
            } else {
                manifest.select_in_period(
                    index,
                    track.preferred_id.as_deref(),
                    &track.include,
                    &track.exclude,
                    track.category,
                )?
            };
            track.check_compatible(&selected)?;
            if !track.initialized {
                track.initialize(&selected);
                if selected.initialization.is_some() {
                    let size = self
                        .download_init(request, trust_origin, &selected, &track.dir, segment_events)
                        .await?;
                    let current = progress.fetch_add(size, Ordering::Relaxed) + size;
                    emit_progress(request, relative, progress);
                    writer.lock().await.save_progress(request, current).await?;
                    track.init_path = Some(track.dir.join(INIT_NAME));
                }
            }

            let mut state = track
                .states
                .remove(&key)
                .unwrap_or_else(|| LivePeriodState {
                    representation_id: selected.id.clone(),
                    last_timing: None,
                    next_number: None,
                    timescale: None,
                });
            if state.representation_id != selected.id {
                return Err(Error::Backend(format!(
                    "dynamic DASH {label} representation changed inside Period {index}"
                )));
            }
            let (new_segments, ended) = if let Some(template) = &selected.dynamic {
                let from = match state.next_number {
                    Some(number) => Some(number),
                    None if request.options.live_from_start => template.window_start()?,
                    None => None,
                };
                let (segments, next, ended) = template.segments_from(from)?;
                state.next_number = next;
                (segments, ended)
            } else {
                let last_end = state.last_timing.and_then(|timing| timing.end());
                let segments = selected
                    .segments
                    .iter()
                    .filter(|segment| {
                        segment
                            .timing
                            .is_some_and(|timing| last_end.is_none_or(|end| timing.start >= end))
                    })
                    .cloned()
                    .collect();
                (segments, false)
            };

            let mut limit_reached = false;
            let mut pending = Vec::new();
            for segment in new_segments {
                let Some(timing) = segment.timing else {
                    return Err(Error::Backend(format!(
                        "dynamic DASH {label} segment is missing SegmentTimeline timing"
                    )));
                };
                if let Some(expected) = state.timescale {
                    if timing.timescale != expected {
                        return Err(Error::Backend(format!(
                            "dynamic DASH {label} SegmentTimeline timescale changed during capture"
                        )));
                    }
                } else {
                    state.timescale = Some(timing.timescale);
                }
                if let Some(last) = state.last_timing {
                    let expected = last.end().ok_or_else(|| {
                        Error::Backend("DASH segment timing overflows u64".to_string())
                    })?;
                    if timing.start != expected {
                        let issue = if timing.start > expected {
                            "skipped segments"
                        } else {
                            "overlaps segments"
                        };
                        return Err(Error::Backend(format!(
                            "dynamic DASH {label} SegmentTimeline {issue}: expected start \
                             {expected}, got {}",
                            timing.start
                        )));
                    }
                }
                let file = track.next_file;
                track.next_file += 1;
                track.ordered.push(file);
                track.total_duration += timing.seconds();
                state.last_timing = Some(timing);
                pending.push((segment, file));
                if track.category.is_none()
                    && live_limit_reached(
                        &track.ordered,
                        track.total_duration,
                        duration_limit,
                        segment_limit,
                    )
                {
                    limit_reached = true;
                    break;
                }
            }
            if !pending.is_empty() {
                let concurrency = request.options.connections.max(1).min(pending.len());
                let dir = &track.dir;
                let http = &self.http;
                let sizes = stream::iter(pending)
                    .map(|(segment, file)| {
                        let options =
                            options_for_origin(&request.options, trust_origin, &segment.url);
                        let events = segment_events.clone();
                        async move {
                            download_one(
                                http,
                                request,
                                &options,
                                &segment,
                                dir,
                                &live_segment_name(file),
                                &events,
                            )
                            .await
                        }
                    })
                    .buffer_unordered(concurrency)
                    .try_collect::<Vec<u64>>()
                    .await?;
                let downloaded: u64 = sizes.iter().sum();
                let current = progress.fetch_add(downloaded, Ordering::Relaxed) + downloaded;
                request.events.emit(EventKind::Progress {
                    task_id: request.task_id,
                    file: relative.to_string(),
                    downloaded_bytes: current,
                    total_bytes: None,
                });
                writer.lock().await.save_progress(request, current).await?;
            }

            track.states.insert(key, state);
            if index == last_index {
                last_ended = ended;
            }
            if limit_reached {
                return Ok((true, last_ended));
            }
        }
        Ok((false, last_ended))
    }

    async fn download_init(
        &self,
        request: &DownloadRequest,
        trust_origin: &Url,
        selected: &SelectedRepresentation,
        temp_dir: &Path,
        events: &EventSink,
    ) -> Result<u64> {
        let Some(init) = &selected.initialization else {
            return Err(Error::Backend(
                "DASH representation has no initialization segment".to_string(),
            ));
        };
        let options = options_for_origin(&request.options, trust_origin, &init.url);
        download_one(
            &self.http, request, &options, init, temp_dir, INIT_NAME, events,
        )
        .await
    }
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

fn live_segment_name(start: u64) -> String {
    format!("live-{start}.bin")
}

async fn total_live_bytes(temp_dir: &Path, init: Option<&Path>, starts: &[u64]) -> Result<u64> {
    let mut total = 0;
    if let Some(init) = init {
        total += tokio::fs::metadata(init).await?.len();
    }
    for start in starts {
        total += tokio::fs::metadata(temp_dir.join(live_segment_name(*start)))
            .await?
            .len();
    }
    Ok(total)
}

async fn concat_live(
    final_path: &Path,
    temp_dir: &Path,
    init: Option<&Path>,
    starts: &[u64],
) -> Result<u64> {
    let part = part_path(final_path);
    ensure_parent(&part).await?;
    remove_if_exists(&part).await?;
    let mut output = tokio::fs::File::create(&part).await?;
    let mut written = 0u64;
    if let Some(init) = init {
        written += copy_file(init, &mut output).await?;
    }
    for start in starts {
        written += copy_file(&temp_dir.join(live_segment_name(*start)), &mut output).await?;
    }
    output.flush().await?;
    output.sync_all().await?;
    drop(output);
    remove_if_exists(final_path).await?;
    tokio::fs::rename(&part, final_path).await?;
    Ok(written)
}

#[allow(clippy::too_many_arguments)]
async fn download_one(
    http: &HttpBackend,
    request: &DownloadRequest,
    options: &ResolvedOptions,
    segment: &SegmentRef,
    destination: &Path,
    file_name: &str,
    events: &EventSink,
) -> Result<u64> {
    http.download_segment(
        request,
        options,
        &segment.url,
        destination,
        file_name,
        segment.range,
        events,
    )
    .await
}

#[cfg(test)]
mod tests {
    use shaul_core::{
        CancellationToken, CoreConfig, DownloadBackend, DownloadRequest, EventSink, Header,
        RequestOptions, Resource, ResourceFile, ResourceKind, ResumeCheckpoint, TaskId,
        TaskOptions, TaskResume,
    };
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use super::*;

    #[tokio::test]
    async fn directory_conflicts_follow_the_resolved_options() {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("out.thumbnails");
        std::fs::create_dir(&path).unwrap();
        let mut options = CoreConfig::default()
            .resolve(dir.path(), &TaskOptions::default())
            .unwrap();
        assert!(
            apply_directory_conflict_policy(path.clone(), &options)
                .await
                .is_err()
        );
        options.rename_on_conflict = true;
        let renamed = apply_directory_conflict_policy(path.clone(), &options)
            .await
            .unwrap();
        assert_eq!(renamed.file_name().unwrap(), "out-1.thumbnails");
        options.rename_on_conflict = false;
        options.overwrite = true;
        let same = apply_directory_conflict_policy(path.clone(), &options)
            .await
            .unwrap();
        assert_eq!(same, path);
        assert!(!path.exists());
    }

    #[test]
    fn sidecar_segments_share_the_global_segment_budget() {
        assert!(!segments_exceed_budget(MAX_SEGMENTS as usize, 0, 0));
        assert!(segments_exceed_budget(MAX_SEGMENTS as usize, 0, 1));
        assert!(segments_exceed_budget(0, 0, MAX_SEGMENTS + 1));
        assert!(segments_exceed_budget(1, 1, MAX_SEGMENTS - 1));
    }

    const AUDIO_MANIFEST: &str = r#"<?xml version="1.0"?>
<MPD type="static" mediaPresentationDuration="PT8S">
  <Period>
    <AdaptationSet id="video" mimeType="video/mp4" contentType="video">
      <SegmentTemplate initialization="v-init.mp4" media="v$Number$.m4s"
          duration="4" timescale="1" startNumber="0"/>
      <Representation id="v" bandwidth="1000"/>
    </AdaptationSet>
    <AdaptationSet id="audio" mimeType="audio/mp4" contentType="audio" lang="en">
      <SegmentTemplate initialization="a-init.mp4" media="a$Number$.m4s"
          duration="4" timescale="1" startNumber="0"/>
      <Representation id="a" bandwidth="100"/>
    </AdaptationSet>
  </Period>
</MPD>"#;

    const PERIOD_REMUX_MANIFEST: &str = r#"<MPD type="static">
      <Period id="p1">
        <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="2">
          <SegmentTemplate media="p1-$Number$.m4s" initialization="p1-init.mp4"
              timescale="1000" startNumber="1">
            <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation></AdaptationSet>
        <AdaptationSet mimeType="audio/mp4"><Representation id="a" bandwidth="1">
          <SegmentTemplate media="a1-$Number$.m4s" initialization="a1-init.mp4"
              timescale="1000" startNumber="1">
            <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation></AdaptationSet>
      </Period>
      <Period id="p2">
        <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="2">
          <SegmentTemplate media="p2-$Number$.m4s" initialization="p2-init.mp4"
              timescale="1000" startNumber="1">
            <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation></AdaptationSet>
        <AdaptationSet mimeType="audio/mp4"><Representation id="a" bandwidth="1">
          <SegmentTemplate media="a2-$Number$.m4s" initialization="a2-init.mp4"
              timescale="1000" startNumber="1">
            <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation></AdaptationSet>
      </Period>
    </MPD>"#;

    const SUBTITLE_MANIFEST: &str = r#"<MPD type="static">
      <Period>
        <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
          <SegmentTemplate media="v-$Number$.m4s" initialization="v-init.mp4"
              timescale="1000" startNumber="1">
            <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation></AdaptationSet>
        <AdaptationSet id="sub-en" contentType="text" mimeType="text/vtt" lang="en">
          <Representation id="en" bandwidth="1">
            <SegmentTemplate media="en-$Number$.vtt" timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
        <AdaptationSet id="sub-fr" contentType="text" mimeType="text/vtt" lang="fr">
          <Representation id="fr" bandwidth="1">
            <SegmentTemplate media="fr-$Number$.vtt" timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;

    const THUMBNAIL_MANIFEST: &str = r#"<MPD type="static">
      <Period>
        <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
          <SegmentTemplate media="v-$Number$.m4s" initialization="v-init.mp4"
              timescale="1000" startNumber="1">
            <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation></AdaptationSet>
        <AdaptationSet id="thumbs" contentType="image" mimeType="image/jpeg">
          <Representation id="t" bandwidth="1">
            <SegmentTemplate media="t-$Number$.jpg" timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation>
        </AdaptationSet>
      </Period>
    </MPD>"#;

    const MIRROR_MANIFEST: &str = r#"<MPD type="static">
      <Period>
        <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
          <SegmentTemplate media="m-$Number$.m4s" initialization="m-init.mp4"
              timescale="1000" startNumber="1">
            <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
          </SegmentTemplate>
        </Representation></AdaptationSet>
      </Period>
    </MPD>"#;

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

        fn concat_periods(&self, inputs: &[PathBuf], output: &Path, _format: &str) -> Result<()> {
            self.calls.fetch_add(1, Ordering::Relaxed);
            let mut bytes = Vec::new();
            for input in inputs {
                bytes.extend(std::fs::read(input).map_err(Error::Io)?);
            }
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
                        "/manifest.mpd" => (
                            "200 OK",
                            "application/dash+xml",
                            AUDIO_MANIFEST.as_bytes().to_vec(),
                        ),
                        "/v-init.mp4" => ("200 OK", "video/mp4", b"VINIT".to_vec()),
                        "/v0.m4s" => ("200 OK", "video/mp4", b"V0".to_vec()),
                        "/v1.m4s" => ("200 OK", "video/mp4", b"V1".to_vec()),
                        "/a-init.mp4" => ("200 OK", "audio/mp4", b"AINIT".to_vec()),
                        "/a0.m4s" => ("200 OK", "audio/mp4", b"A0".to_vec()),
                        "/a1.m4s" => ("200 OK", "audio/mp4", b"A1".to_vec()),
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

    async fn spawn_period_remux_server() -> (String, tokio::task::JoinHandle<()>) {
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
                        "/manifest.mpd" => (
                            "200 OK",
                            "application/dash+xml",
                            PERIOD_REMUX_MANIFEST.as_bytes().to_vec(),
                        ),
                        "/p1-init.mp4" => ("200 OK", "video/mp4", b"P1I".to_vec()),
                        "/p2-init.mp4" => ("200 OK", "video/mp4", b"P2I".to_vec()),
                        "/p1-1.m4s" => ("200 OK", "video/mp4", b"A1".to_vec()),
                        "/p1-2.m4s" => ("200 OK", "video/mp4", b"A2".to_vec()),
                        "/p2-1.m4s" => ("200 OK", "video/mp4", b"B1".to_vec()),
                        "/p2-2.m4s" => ("200 OK", "video/mp4", b"B2".to_vec()),
                        "/a1-init.mp4" => ("200 OK", "audio/mp4", b"AI1".to_vec()),
                        "/a2-init.mp4" => ("200 OK", "audio/mp4", b"BI1".to_vec()),
                        "/a1-1.m4s" => ("200 OK", "audio/mp4", b"a1".to_vec()),
                        "/a1-2.m4s" => ("200 OK", "audio/mp4", b"a2".to_vec()),
                        "/a2-1.m4s" => ("200 OK", "audio/mp4", b"b1".to_vec()),
                        "/a2-2.m4s" => ("200 OK", "audio/mp4", b"b2".to_vec()),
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

    async fn spawn_subtitle_server()
    -> (String, tokio::task::JoinHandle<()>, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = requests.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let requests = server_requests.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let read = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                    requests.lock().await.push(path.clone());
                    let (status, content_type, body): (&str, &str, Vec<u8>) = match path.as_str() {
                        "/manifest.mpd" => (
                            "200 OK",
                            "application/dash+xml",
                            SUBTITLE_MANIFEST.as_bytes().to_vec(),
                        ),
                        "/v-init.mp4" => ("200 OK", "video/mp4", b"VI".to_vec()),
                        "/v-1.m4s" => ("200 OK", "video/mp4", b"V1".to_vec()),
                        "/v-2.m4s" => ("200 OK", "video/mp4", b"V2".to_vec()),
                        "/en-1.vtt" => ("200 OK", "text/vtt", b"en1".to_vec()),
                        "/en-2.vtt" => ("200 OK", "text/vtt", b"en2".to_vec()),
                        "/fr-1.vtt" => ("200 OK", "text/vtt", b"fr1".to_vec()),
                        "/fr-2.vtt" => ("200 OK", "text/vtt", b"fr2".to_vec()),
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
        (origin, handle, requests)
    }

    async fn spawn_thumbnail_server()
    -> (String, tokio::task::JoinHandle<()>, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = requests.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let requests = server_requests.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let read = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                    requests.lock().await.push(path.clone());
                    let (status, content_type, body): (&str, &str, Vec<u8>) = match path.as_str() {
                        "/manifest.mpd" => (
                            "200 OK",
                            "application/dash+xml",
                            THUMBNAIL_MANIFEST.as_bytes().to_vec(),
                        ),
                        "/v-init.mp4" => ("200 OK", "video/mp4", b"VI".to_vec()),
                        "/v-1.m4s" => ("200 OK", "video/mp4", b"V1".to_vec()),
                        "/v-2.m4s" => ("200 OK", "video/mp4", b"V2".to_vec()),
                        "/t-1.jpg" => ("200 OK", "image/jpeg", b"J1".to_vec()),
                        "/t-2.jpg" => ("200 OK", "image/jpeg", b"J2".to_vec()),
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
        (origin, handle, requests)
    }

    async fn spawn_manifest_mirror_server()
    -> (String, tokio::task::JoinHandle<()>, Arc<Mutex<Vec<String>>>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = requests.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let requests = server_requests.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let read = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                    requests.lock().await.push(path.clone());
                    if path == "/primary.mpd" {
                        let response = "HTTP/1.1 500 Internal Server Error\r\nContent-Length: 6\r\nConnection: close\r\n\r\nbroken";
                        let _ = stream.write_all(response.as_bytes()).await;
                        let _ = stream.flush().await;
                        return;
                    }
                    let (status, content_type, body): (&str, &str, Vec<u8>) = match path.as_str() {
                        "/mirror.mpd" => (
                            "200 OK",
                            "application/dash+xml",
                            MIRROR_MANIFEST.as_bytes().to_vec(),
                        ),
                        "/m-init.mp4" => ("200 OK", "video/mp4", b"MI".to_vec()),
                        "/m-1.m4s" => ("200 OK", "video/mp4", b"M1".to_vec()),
                        "/m-2.m4s" => ("200 OK", "video/mp4", b"M2".to_vec()),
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
        (origin, handle, requests)
    }

    fn sidx_object() -> (Vec<u8>, String, (u64, u64)) {
        let sidx = crate::sidx::test_sidx_box(0, 0, &[(0, 4, 2000), (0, 4, 2000)]);
        let index_start = 4u64;
        let index_end = index_start + sidx.len() as u64;
        let mut object = Vec::new();
        object.extend_from_slice(b"INIT");
        object.extend_from_slice(&sidx);
        object.extend_from_slice(b"AAAA");
        object.extend_from_slice(b"BBBB");
        let manifest = format!(
            r#"<MPD type="static"><Period>
              <AdaptationSet mimeType="video/mp4">
                <Representation id="v" bandwidth="1">
                  <BaseURL>object.mp4</BaseURL>
                  <SegmentBase indexRange="{index_start}-{}">
                    <Initialization range="0-3"/>
                  </SegmentBase>
                </Representation>
              </AdaptationSet>
            </Period></MPD>"#,
            index_end - 1
        );
        (object, manifest, (index_start, index_end - 1))
    }

    async fn spawn_sidx_server(
        fail_index: bool,
    ) -> (String, tokio::task::JoinHandle<()>, Arc<Mutex<Vec<String>>>) {
        let (object, manifest, index_range) = sidx_object();
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let server_requests = requests.clone();
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let requests = server_requests.clone();
                let object = object.clone();
                let manifest = manifest.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let read = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let path = request
                        .split_whitespace()
                        .nth(1)
                        .unwrap_or("/")
                        .split('?')
                        .next()
                        .unwrap_or("/")
                        .to_string();
                    let range = request
                        .lines()
                        .skip(1)
                        .filter_map(|line| line.split_once(':'))
                        .find(|(name, _)| name.trim().eq_ignore_ascii_case("range"))
                        .and_then(|(_, value)| {
                            let (start, end) =
                                value.trim().strip_prefix("bytes=")?.split_once('-')?;
                            Some((start.parse::<u64>().ok()?, end.parse::<u64>().ok()?))
                        });
                    requests.lock().await.push(format!(
                        "{path} {}",
                        range.map_or(String::new(), |(s, e)| format!("{s}-{e}"))
                    ));

                    let (status, extra, body) = if path == "/manifest.mpd" {
                        ("200 OK".to_string(), String::new(), manifest.into_bytes())
                    } else if path == "/object.mp4" {
                        if fail_index && range == Some(index_range) {
                            (
                                "500 Internal Server Error".to_string(),
                                String::new(),
                                b"broken".to_vec(),
                            )
                        } else {
                            match range {
                                Some((start, end)) if start <= end && end < object.len() as u64 => {
                                    let body = object[start as usize..=end as usize].to_vec();
                                    (
                                        "206 Partial Content".to_string(),
                                        format!(
                                            "Content-Range: bytes {start}-{end}/{}\r\n",
                                            object.len()
                                        ),
                                        body,
                                    )
                                }
                                _ => ("200 OK".to_string(), String::new(), object),
                            }
                        }
                    } else {
                        ("404 Not Found".to_string(), String::new(), Vec::new())
                    };
                    let headers = format!(
                        "HTTP/1.1 {status}\r\nContent-Length: {}\r\n{extra}Content-Type: video/mp4\r\nConnection: close\r\n\r\n",
                        body.len()
                    );
                    let _ = stream.write_all(headers.as_bytes()).await;
                    let _ = stream.write_all(&body).await;
                    let _ = stream.flush().await;
                });
            }
        });
        (origin, handle, requests)
    }

    async fn download_sidx(fail_index: bool) -> (Vec<u8>, Vec<u8>, Vec<String>, tempfile::TempDir) {
        let (origin, server, requests) = spawn_sidx_server(fail_index).await;
        let (object, _, _) = sidx_object();
        let destination = tempfile::tempdir().unwrap();
        let mut core = CoreConfig::default();
        core.network.retries = 0;
        let client = Arc::new(DashClient::new(&core).unwrap());
        let http = HttpBackend::new(&core).unwrap();
        let backend = DashBackend::new(client, http);

        let metadata = BTreeMap::from([(ORIGIN_KEY.to_string(), origin.clone())]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/manifest.mpd").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: DASH_PROTOCOL.to_string(),
            },
            name: "out".to_string(),
            files: vec![file],
            request: Default::default(),
            checksum: None,
            revision: None,
            metadata,
        };
        let options = core
            .resolve(destination.path(), &TaskOptions::default())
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
        let bytes = std::fs::read(&files[0].path).unwrap();
        let requested = std::mem::take(&mut *requests.lock().await);
        server.abort();
        (bytes, object, requested, destination)
    }

    #[tokio::test]
    async fn expands_a_segment_base_sidx_into_byte_ranges() {
        let (bytes, _object, requests, _destination) = download_sidx(false).await;
        assert_eq!(bytes, b"INITAAAABBBB");
        let ranged: Vec<_> = requests
            .iter()
            .filter(|request| request.contains("object.mp4") && !request.ends_with(' '))
            .collect();
        assert_eq!(ranged.len(), 4, "requests: {requests:?}");
    }

    #[tokio::test]
    async fn falls_back_to_the_whole_object_when_the_index_cannot_be_read() {
        let (bytes, object, _requests, _destination) = download_sidx(true).await;
        assert_eq!(bytes, object);
    }

    fn live_audio_manifest(start: u64) -> String {
        format!(
            r#"<MPD type="dynamic" minimumUpdatePeriod="PT1S"><Period>
              <AdaptationSet id="video" mimeType="video/mp4" contentType="video">
                <SegmentTemplate timescale="1" initialization="v-init.mp4" media="v$Time$.m4s">
                  <SegmentTimeline><S t="{start}" d="2" r="1"/></SegmentTimeline>
                </SegmentTemplate>
                <Representation id="v" bandwidth="1000"/>
              </AdaptationSet>
              <AdaptationSet id="audio" mimeType="audio/mp4" contentType="audio" lang="en">
                <SegmentTemplate timescale="1" initialization="a-init.mp4" media="a$Time$.m4s">
                  <SegmentTimeline><S t="{start}" d="2" r="1"/></SegmentTimeline>
                </SegmentTemplate>
                <Representation id="a" bandwidth="100"/>
              </AdaptationSet>
            </Period></MPD>"#
        )
    }

    async fn spawn_live_audio_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let fetches = Arc::new(AtomicU64::new(0));
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let fetches = fetches.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let read = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let (content_type, body): (&str, Vec<u8>) = match path.as_str() {
                        "/manifest.mpd" => {
                            let fetch = fetches.fetch_add(1, Ordering::SeqCst);
                            (
                                "application/dash+xml",
                                live_audio_manifest(fetch * 4).into_bytes(),
                            )
                        }
                        "/v-init.mp4" => ("video/mp4", b"VINIT".to_vec()),
                        "/a-init.mp4" => ("audio/mp4", b"AINIT".to_vec()),
                        "/v0.m4s" => ("video/mp4", b"V0".to_vec()),
                        "/v2.m4s" => ("video/mp4", b"V2".to_vec()),
                        "/v4.m4s" => ("video/mp4", b"V4".to_vec()),
                        "/v6.m4s" => ("video/mp4", b"V6".to_vec()),
                        "/a0.m4s" => ("audio/mp4", b"A0".to_vec()),
                        "/a2.m4s" => ("audio/mp4", b"A2".to_vec()),
                        "/a4.m4s" => ("audio/mp4", b"A4".to_vec()),
                        "/a6.m4s" => ("audio/mp4", b"A6".to_vec()),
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

    fn dynamic_multi_period_manifest(fetch: usize) -> String {
        if fetch == 0 {
            return r#"<MPD type="dynamic" minimumUpdatePeriod="PT1S">
              <Period id="p1" start="PT0S">
                <AdaptationSet mimeType="video/mp4" contentType="video">
                  <SegmentTemplate timescale="1" initialization="v-init.mp4" media="v$Time$.m4s">
                    <SegmentTimeline><S t="0" d="2" r="1"/></SegmentTimeline>
                  </SegmentTemplate>
                  <Representation id="v1" bandwidth="1000"/>
                </AdaptationSet>
                <AdaptationSet mimeType="audio/mp4" contentType="audio" lang="en">
                  <SegmentTemplate timescale="1" initialization="a-init.mp4" media="a$Time$.m4s">
                    <SegmentTimeline><S t="0" d="2" r="1"/></SegmentTimeline>
                  </SegmentTemplate>
                  <Representation id="a1" bandwidth="100"/>
                </AdaptationSet>
              </Period>
            </MPD>"#
                .to_string();
        }
        r#"<MPD type="dynamic" minimumUpdatePeriod="PT1S">
          <Period id="p1" start="PT0S">
            <AdaptationSet mimeType="video/mp4" contentType="video">
              <SegmentTemplate timescale="1" initialization="v-init.mp4" media="v$Time$.m4s">
                <SegmentTimeline><S t="4" d="2" r="0"/></SegmentTimeline>
              </SegmentTemplate>
              <Representation id="v1" bandwidth="1000"/>
            </AdaptationSet>
            <AdaptationSet mimeType="audio/mp4" contentType="audio" lang="en">
              <SegmentTemplate timescale="1" initialization="a-init.mp4" media="a$Time$.m4s">
                <SegmentTimeline><S t="4" d="2" r="0"/></SegmentTimeline>
              </SegmentTemplate>
              <Representation id="a1" bandwidth="100"/>
            </AdaptationSet>
          </Period>
          <Period id="p2" start="PT6S">
            <AdaptationSet mimeType="video/mp4" contentType="video">
              <SegmentTemplate timescale="1" initialization="v-init.mp4" media="v$Time$.m4s">
                <SegmentTimeline><S t="6" d="2" r="1"/></SegmentTimeline>
              </SegmentTemplate>
              <Representation id="v2" bandwidth="1000"/>
            </AdaptationSet>
            <AdaptationSet mimeType="audio/mp4" contentType="audio" lang="en">
              <SegmentTemplate timescale="1" initialization="a-init.mp4" media="a$Time$.m4s">
                <SegmentTimeline><S t="6" d="2" r="1"/></SegmentTimeline>
              </SegmentTemplate>
              <Representation id="a2" bandwidth="100"/>
            </AdaptationSet>
          </Period>
        </MPD>"#
            .to_string()
    }

    async fn spawn_dynamic_multi_period_server() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let fetches = Arc::new(AtomicU64::new(0));
        let handle = tokio::spawn(async move {
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    break;
                };
                let fetches = fetches.clone();
                tokio::spawn(async move {
                    let mut buf = vec![0_u8; 4096];
                    let read = stream.read(&mut buf).await.unwrap_or(0);
                    let request = String::from_utf8_lossy(&buf[..read]);
                    let path = request.split_whitespace().nth(1).unwrap_or("/").to_string();
                    let (content_type, body): (&str, Vec<u8>) = match path.as_str() {
                        "/manifest.mpd" => {
                            let fetch = fetches.fetch_add(1, Ordering::SeqCst) as usize;
                            (
                                "application/dash+xml",
                                dynamic_multi_period_manifest(fetch).into_bytes(),
                            )
                        }
                        "/v-init.mp4" => ("video/mp4", b"VINIT".to_vec()),
                        "/a-init.mp4" => ("audio/mp4", b"AINIT".to_vec()),
                        "/v0.m4s" => ("video/mp4", b"V0".to_vec()),
                        "/v2.m4s" => ("video/mp4", b"V2".to_vec()),
                        "/v4.m4s" => ("video/mp4", b"V4".to_vec()),
                        "/v6.m4s" => ("video/mp4", b"V6".to_vec()),
                        "/a0.m4s" => ("audio/mp4", b"A0".to_vec()),
                        "/a2.m4s" => ("audio/mp4", b"A2".to_vec()),
                        "/a4.m4s" => ("audio/mp4", b"A4".to_vec()),
                        "/a6.m4s" => ("audio/mp4", b"A6".to_vec()),
                        "/a8.m4s" => ("audio/mp4", b"A8".to_vec()),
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
    async fn records_across_dynamic_periods() {
        let (origin, server) = spawn_dynamic_multi_period_server().await;
        let destination = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let client = Arc::new(DashClient::new(&core).unwrap());
        let http = HttpBackend::new(&core).unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let mut backend = DashBackend::new(client, http);
        backend.remuxer = Arc::new(FakeRemuxer {
            calls: calls.clone(),
        });

        let metadata = BTreeMap::from([(ORIGIN_KEY.to_string(), origin.clone())]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/manifest.mpd").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: DASH_PROTOCOL.to_string(),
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
        assert_eq!(
            std::fs::read(&files[0].path).unwrap(),
            b"VINITV0V2V4V6AINITA0A2A4A6A8"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn records_and_remuxes_alternate_audio_for_live_dash() {
        let (origin, server) = spawn_live_audio_server().await;
        let destination = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let client = Arc::new(DashClient::new(&core).unwrap());
        let http = HttpBackend::new(&core).unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let mut backend = DashBackend::new(client, http);
        backend.remuxer = Arc::new(FakeRemuxer {
            calls: calls.clone(),
        });

        let metadata = BTreeMap::from([(ORIGIN_KEY.to_string(), origin.clone())]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/manifest.mpd").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: DASH_PROTOCOL.to_string(),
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
        assert_eq!(
            std::fs::read(&files[0].path).unwrap(),
            b"VINITV0V2V4V6AINITA0A2A4A6"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        server.abort();
    }

    const CONSTANT_LIVE_MANIFEST: &str = r#"<MPD type="dynamic" minimumUpdatePeriod="PT1S"
        availabilityStartTime="2026-01-01T00:00:00Z"
        publishTime="2026-01-01T00:00:22Z"
        suggestedPresentationDelay="PT0S" timeShiftBufferDepth="PT6S">
      <Period start="PT0S"><AdaptationSet mimeType="video/mp4" contentType="video">
        <SegmentTemplate timescale="1" duration="2" startNumber="1" media="s$Number$.m4s"/>
        <Representation id="v" bandwidth="1000"/>
      </AdaptationSet></Period></MPD>"#;

    fn constant_live_response(path: &str) -> (&'static str, Vec<u8>, &'static str) {
        if path == "/manifest.mpd" {
            return (
                "application/dash+xml",
                CONSTANT_LIVE_MANIFEST.as_bytes().to_vec(),
                "200 OK",
            );
        }
        let number = path
            .strip_prefix("/s")
            .and_then(|rest| rest.strip_suffix(".m4s"))
            .and_then(|digits| digits.parse::<u64>().ok());
        match number {
            Some(number) if (1..=12).contains(&number) => {
                ("video/mp4", format!("S{number}").into_bytes(), "200 OK")
            }
            _ => ("text/plain", Vec::new(), "404 Not Found"),
        }
    }

    async fn spawn_constant_live_server() -> (String, tokio::task::JoinHandle<()>) {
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
                    let (content_type, body, status) = constant_live_response(&path);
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

    fn constant_live_request(
        origin: &str,
        destination: &std::path::Path,
        task_options: TaskOptions,
    ) -> DownloadRequest {
        let core = CoreConfig::default();
        let metadata = BTreeMap::from([(ORIGIN_KEY.to_string(), origin.to_string())]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/manifest.mpd").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: DASH_PROTOCOL.to_string(),
            },
            name: "out".to_string(),
            files: vec![file],
            request: Default::default(),
            checksum: None,
            revision: None,
            metadata,
        };
        let options = core.resolve(destination, &task_options).unwrap();
        DownloadRequest {
            task_id: TaskId::nil(),
            resource,
            destination: destination.to_path_buf(),
            options,
            resume: None,
            cancel: CancellationToken::new(),
            events: EventSink::default(),
            checkpoint: Arc::new(NoopCheckpoint),
        }
    }

    async fn record_constant_live(task_options: TaskOptions) -> Vec<u8> {
        let (origin, server) = spawn_constant_live_server().await;
        let destination = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let backend = DashBackend::new(
            Arc::new(DashClient::new(&core).unwrap()),
            HttpBackend::new(&core).unwrap(),
        );
        let request = constant_live_request(&origin, destination.path(), task_options);
        let outcome = backend.download(request).await.unwrap();
        server.abort();
        let DownloadOutcome::Completed(files) = outcome else {
            panic!("expected a completed download");
        };
        std::fs::read(&files[0].path).unwrap()
    }

    #[tokio::test]
    async fn live_dash_starts_at_the_dvr_window_when_requested() {
        let bytes = record_constant_live(TaskOptions {
            live_segments: Some(3),
            live_from_start: Some(true),
            ..TaskOptions::default()
        })
        .await;
        assert_eq!(bytes, b"S9S10S11");
    }

    #[tokio::test]
    async fn live_dash_defaults_to_the_live_edge() {
        let bytes = record_constant_live(TaskOptions {
            live_segments: Some(1),
            ..TaskOptions::default()
        })
        .await;
        assert_eq!(bytes, b"S11");
    }

    #[tokio::test]
    async fn caches_and_reuses_the_assembled_dash_output() {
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
                url: format!("{origin}/manifest.mpd").parse().unwrap(),
                size: None,
                checksum: None,
                headers: Vec::new(),
                metadata: metadata.clone(),
                use_response_filename: false,
            };
            let resource = Resource {
                kind: ResourceKind::Custom {
                    protocol: DASH_PROTOCOL.to_string(),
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
        let backend = DashBackend::new(
            Arc::new(DashClient::new(&config).unwrap()),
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
        assert_eq!(std::fs::read(&first_files[0].path).unwrap(), b"VINITV0V1");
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
        assert_eq!(std::fs::read(&second_files[0].path).unwrap(), b"VINITV0V1");
        assert_eq!(telemetry.hits.load(Ordering::Relaxed), 1);
        server.abort();
    }

    #[tokio::test]
    async fn downloads_and_remuxes_a_separate_audio_adaptation_set() {
        let (origin, server) = spawn_media_server().await;
        let destination = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let client = Arc::new(DashClient::new(&core).unwrap());
        let http = HttpBackend::new(&core).unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let mut backend = DashBackend::new(client, http);
        backend.remuxer = Arc::new(FakeRemuxer {
            calls: calls.clone(),
        });

        let metadata = BTreeMap::from([(ORIGIN_KEY.to_string(), origin.clone())]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/manifest.mpd").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: DASH_PROTOCOL.to_string(),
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
            b"VINITV0V1AINITA0A1"
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
        server.abort();
    }

    async fn download_period_remux(options: TaskOptions) -> (Vec<u8>, u64) {
        let (origin, server) = spawn_period_remux_server().await;
        let destination = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let client = Arc::new(DashClient::new(&core).unwrap());
        let http = HttpBackend::new(&core).unwrap();
        let calls = Arc::new(AtomicU64::new(0));
        let mut backend = DashBackend::new(client, http);
        backend.remuxer = Arc::new(FakeRemuxer {
            calls: calls.clone(),
        });

        let metadata = BTreeMap::from([(ORIGIN_KEY.to_string(), origin.clone())]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/manifest.mpd").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: DASH_PROTOCOL.to_string(),
            },
            name: "out".to_string(),
            files: vec![file],
            request: Default::default(),
            checksum: None,
            revision: None,
            metadata,
        };
        let options = core.resolve(destination.path(), &options).unwrap();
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
        let bytes = std::fs::read(&files[0].path).unwrap();
        server.abort();
        (bytes, calls.load(Ordering::Relaxed))
    }

    #[tokio::test]
    async fn remuxes_periods_with_different_initialization_segments() {
        let (bytes, calls) = download_period_remux(TaskOptions {
            remux_periods: Some(true),
            ..TaskOptions::default()
        })
        .await;
        assert_eq!(bytes, b"P1IA1A2P2IB1B2");
        assert_eq!(calls, 1);
    }

    #[tokio::test]
    async fn remuxes_periods_with_different_audio_and_video_initializations() {
        let (bytes, calls) = download_period_remux(TaskOptions {
            remux_periods: Some(true),
            mux_audio: Some(true),
            ..TaskOptions::default()
        })
        .await;
        assert_eq!(bytes, b"P1IA1A2AI1a1a2P2IB1B2BI1b1b2");
        assert_eq!(calls, 3);
    }

    #[derive(Default)]
    struct TranscodeRecorder {
        concat_calls: Arc<AtomicU64>,
        transcode_calls: Arc<AtomicU64>,
    }

    impl Remuxer for TranscodeRecorder {
        fn remux(&self, video: &Path, audio: &Path, output: &Path) -> Result<()> {
            let mut bytes = std::fs::read(video).map_err(Error::Io)?;
            bytes.extend(std::fs::read(audio).map_err(Error::Io)?);
            std::fs::write(output, bytes).map_err(Error::Io)
        }

        fn concat_periods(&self, inputs: &[PathBuf], output: &Path, _format: &str) -> Result<()> {
            self.concat_calls.fetch_add(1, Ordering::Relaxed);
            write_joined(inputs, output)
        }

        fn transcode_periods(
            &self,
            inputs: &[PathBuf],
            output: &Path,
            _format: &str,
        ) -> Result<()> {
            self.transcode_calls.fetch_add(1, Ordering::Relaxed);
            write_joined(inputs, output)
        }
    }

    fn write_joined(inputs: &[PathBuf], output: &Path) -> Result<()> {
        let mut bytes = Vec::new();
        for input in inputs {
            bytes.extend(std::fs::read(input).map_err(Error::Io)?);
        }
        std::fs::write(output, bytes).map_err(Error::Io)
    }

    #[tokio::test]
    async fn transcode_periods_reencodes_incompatible_periods() {
        let (origin, server) = spawn_period_remux_server().await;
        let destination = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let client = Arc::new(DashClient::new(&core).unwrap());
        let http = HttpBackend::new(&core).unwrap();
        let concat_calls = Arc::new(AtomicU64::new(0));
        let transcode_calls = Arc::new(AtomicU64::new(0));
        let mut backend = DashBackend::new(client, http);
        backend.remuxer = Arc::new(TranscodeRecorder {
            concat_calls: concat_calls.clone(),
            transcode_calls: transcode_calls.clone(),
        });

        let metadata = BTreeMap::from([(ORIGIN_KEY.to_string(), origin.clone())]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/manifest.mpd").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: DASH_PROTOCOL.to_string(),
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
                    // Transcoding implies remuxing even when remux_periods is
                    // not set explicitly.
                    transcode_periods: Some(true),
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
        assert_eq!(std::fs::read(&files[0].path).unwrap(), b"P1IA1A2P2IB1B2");
        assert_eq!(concat_calls.load(Ordering::Relaxed), 0);
        assert_eq!(transcode_calls.load(Ordering::Relaxed), 1);
        server.abort();
    }

    async fn download_subtitles(
        options: TaskOptions,
    ) -> (Vec<FileOutcome>, Vec<String>, tempfile::TempDir) {
        let (origin, server, requests) = spawn_subtitle_server().await;
        let destination = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let client = Arc::new(DashClient::new(&core).unwrap());
        let http = HttpBackend::new(&core).unwrap();
        let backend = DashBackend::new(client, http);

        let metadata = BTreeMap::from([(ORIGIN_KEY.to_string(), origin.clone())]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/manifest.mpd").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: DASH_PROTOCOL.to_string(),
            },
            name: "out".to_string(),
            files: vec![file],
            request: Default::default(),
            checksum: None,
            revision: None,
            metadata,
        };
        let options = core.resolve(destination.path(), &options).unwrap();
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
        let requested = std::mem::take(&mut *requests.lock().await);
        server.abort();
        (files, requested, destination)
    }

    #[tokio::test]
    async fn downloads_subtitle_sidecars() {
        let (files, requests, _destination) = download_subtitles(TaskOptions {
            subtitles: Some(true),
            ..TaskOptions::default()
        })
        .await;
        assert_eq!(files.len(), 3);
        let find = |name: &str| {
            files
                .iter()
                .find(|file| file.relative_path == name)
                .unwrap_or_else(|| panic!("missing output {name}"))
        };
        assert_eq!(std::fs::read(&find("out.mp4").path).unwrap(), b"VIV1V2");
        assert!(!find("out.mp4").checksum_verified);
        assert!(find("out.en.vtt").checksum_verified);
        assert_eq!(std::fs::read(&find("out.en.vtt").path).unwrap(), b"en1en2");
        assert_eq!(std::fs::read(&find("out.fr.vtt").path).unwrap(), b"fr1fr2");
        assert!(requests.iter().any(|path| path == "/en-1.vtt"));
    }

    #[tokio::test]
    async fn leaves_subtitles_alone_by_default() {
        let (files, requests, _destination) = download_subtitles(TaskOptions::default()).await;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].relative_path, "out.mp4");
        assert!(!requests.iter().any(|path| path.ends_with(".vtt")));
    }

    async fn download_thumbnails(
        options: TaskOptions,
    ) -> (Vec<FileOutcome>, Vec<String>, tempfile::TempDir) {
        let (origin, server, requests) = spawn_thumbnail_server().await;
        let destination = tempfile::tempdir().unwrap();
        let core = CoreConfig::default();
        let client = Arc::new(DashClient::new(&core).unwrap());
        let http = HttpBackend::new(&core).unwrap();
        let backend = DashBackend::new(client, http);

        let metadata = BTreeMap::from([(ORIGIN_KEY.to_string(), origin.clone())]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/manifest.mpd").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: DASH_PROTOCOL.to_string(),
            },
            name: "out".to_string(),
            files: vec![file],
            request: Default::default(),
            checksum: None,
            revision: None,
            metadata,
        };
        let options = core.resolve(destination.path(), &options).unwrap();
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
        let requested = std::mem::take(&mut *requests.lock().await);
        server.abort();
        (files, requested, destination)
    }

    #[tokio::test]
    async fn downloads_thumbnail_sidecars() {
        let (files, requests, _destination) = download_thumbnails(TaskOptions {
            thumbnails: Some(true),
            ..TaskOptions::default()
        })
        .await;
        assert_eq!(files.len(), 3);
        let find = |name: &str| {
            files
                .iter()
                .find(|file| file.relative_path == name)
                .unwrap_or_else(|| panic!("missing output {name}"))
        };
        assert_eq!(std::fs::read(&find("out.mp4").path).unwrap(), b"VIV1V2");
        assert_eq!(
            std::fs::read(&find("out.thumbnails/00001.jpg").path).unwrap(),
            b"J1"
        );
        assert_eq!(
            std::fs::read(&find("out.thumbnails/00002.jpg").path).unwrap(),
            b"J2"
        );
        assert!(find("out.thumbnails/00001.jpg").checksum_verified);
        assert!(requests.iter().any(|path| path == "/t-1.jpg"));
    }

    #[tokio::test]
    async fn leaves_thumbnails_alone_by_default() {
        let (files, requests, _destination) = download_thumbnails(TaskOptions::default()).await;
        assert_eq!(files.len(), 1);
        assert_eq!(files[0].relative_path, "out.mp4");
        assert!(!requests.iter().any(|path| path.ends_with(".jpg")));
    }

    #[tokio::test]
    async fn falls_back_to_a_manifest_mirror_in_the_backend() {
        let (origin, server, requests) = spawn_manifest_mirror_server().await;
        let destination = tempfile::tempdir().unwrap();
        let mut core = CoreConfig::default();
        core.network.retries = 0;
        let client = Arc::new(DashClient::new(&core).unwrap());
        let http = HttpBackend::new(&core).unwrap();
        let backend = DashBackend::new(client, http);

        let metadata = BTreeMap::from([(ORIGIN_KEY.to_string(), origin.clone())]);
        let file = ResourceFile {
            path: "out".to_string(),
            url: format!("{origin}/primary.mpd").parse().unwrap(),
            size: None,
            checksum: None,
            headers: Vec::new(),
            metadata: metadata.clone(),
            use_response_filename: false,
        };
        let resource = Resource {
            kind: ResourceKind::Custom {
                protocol: DASH_PROTOCOL.to_string(),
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
                    mirrors: vec![format!("{origin}/mirror.mpd").parse().unwrap()],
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
        assert_eq!(std::fs::read(&files[0].path).unwrap(), b"MIM1M2");
        let requested = std::mem::take(&mut *requests.lock().await);
        assert!(requested.iter().any(|path| path == "/primary.mpd"));
        assert!(requested.iter().any(|path| path == "/mirror.mpd"));
        assert!(requested.iter().any(|path| path == "/m-1.m4s"));
        server.abort();
    }

    #[test]
    fn strips_credentials_for_cross_origin_segment_urls() {
        let request = RequestOptions {
            headers: vec![Header::new("Authorization", "Bearer secret").unwrap()],
            auth: Some(shaul_core::Auth::bearer("token")),
            ..RequestOptions::default()
        };
        let trust = Url::parse("https://origin.example/manifest.mpd").unwrap();
        let cross = Url::parse("https://cdn.example/segment.m4s").unwrap();
        let filtered = request_for_origin(&request, &trust, &cross);
        assert!(filtered.auth.is_none());
        assert!(filtered.headers.is_empty());

        let same = request_for_origin(
            &request,
            &trust,
            &Url::parse("https://origin.example/segment.m4s").unwrap(),
        );
        assert!(same.auth.is_some());
        assert_eq!(same.headers.len(), 1);
    }
}
