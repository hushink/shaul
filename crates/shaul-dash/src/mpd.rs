use std::collections::BTreeMap;
use std::time::{SystemTime, UNIX_EPOCH};

use globset::{Glob, GlobSet, GlobSetBuilder};
use quick_xml::events::Event;
use quick_xml::{Reader, XmlVersion};
use sha2::{Digest, Sha256};
use shaul_core::{ByteRange, Error, Result};
use url::Url;

pub(crate) const MAX_SEGMENTS: u64 = 100_000;
/// Maximum element nesting accepted from a manifest. Real manifests are only
/// a handful of levels deep; the limit keeps recursive resolution and drop
/// glue from exhausting the stack.
pub(crate) const MAX_XML_DEPTH: usize = 64;
/// Maximum number of XML elements accepted from one manifest. The segment
/// expansion limit is 100k, so this leaves room for the surrounding structure.
pub(crate) const MAX_XML_NODES: usize = 250_000;
/// Maximum size of one expanded segment URL template.
pub(crate) const MAX_TEMPLATE_OUTPUT_BYTES: usize = 64 * 1024;

/// A parsed DASH manifest.
#[derive(Clone, Debug)]
pub struct DashManifest {
    media_duration: Option<f64>,
    dynamic: bool,
    minimum_update_period: Option<f64>,
    availability_start: Option<f64>,
    publish_time: Option<f64>,
    suggested_presentation_delay: Option<f64>,
    time_shift_buffer_depth: Option<f64>,
    availability_time_offset: Option<f64>,
    periods: Vec<Period>,
}

/// One initialization or media segment selected from a representation.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct SegmentRef {
    /// Absolute segment URL.
    pub url: Url,
    /// Optional exact byte range within `url`.
    pub range: Option<ByteRange>,
    /// Presentation timing from a SegmentTemplate, when known.
    pub timing: Option<SegmentTiming>,
}

/// Timing of one template-expanded segment, in `timescale` units.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct SegmentTiming {
    /// Presentation start time.
    pub start: u64,
    /// Duration in timescale units.
    pub duration: u64,
    /// Timescale of `start` and `duration`.
    pub timescale: u64,
}

impl SegmentTiming {
    /// Duration in seconds.
    pub fn seconds(&self) -> f64 {
        self.duration as f64 / self.timescale as f64
    }

    /// Exclusive presentation end time.
    pub fn end(&self) -> Option<u64> {
        self.start.checked_add(self.duration)
    }
}

/// The representation chosen for a DASH download.
#[derive(Clone, Debug)]
pub struct SelectedRepresentation {
    /// Representation `id`.
    pub id: String,
    /// Declared bandwidth in bits per second.
    pub bandwidth: Option<u64>,
    /// Effective MIME type.
    pub mime_type: Option<String>,
    /// Effective codecs string.
    pub codecs: Option<String>,
    /// Effective `lang` attribute.
    pub lang: Option<String>,
    /// Default output extension (`mp4` or `webm`).
    pub extension: &'static str,
    /// Whether the manifest was dynamic (`type="dynamic"`).
    pub live: bool,
    /// `minimumUpdatePeriod` in seconds for dynamic manifests.
    pub minimum_update_period_secs: Option<f64>,
    /// Constant-duration dynamic template, when the manifest uses one.
    pub dynamic: Option<DynamicTemplate>,
    /// Optional initialization segment.
    pub initialization: Option<SegmentRef>,
    /// Media segments in presentation order.
    pub segments: Vec<SegmentRef>,
    /// Per-Period initialization and media segments. Single-Period
    /// representations have one part.
    pub parts: Vec<RepresentationPart>,
    /// SegmentBase addressing details when the selection is a single object
    /// with a `sidx` index.
    pub segment_base: Option<SegmentBaseInfo>,
}

/// SegmentBase byte ranges used to expand a single-file Representation.
#[derive(Clone, Debug)]
pub struct SegmentBaseInfo {
    /// Byte range of the `sidx` box inside the object.
    pub index_range: ByteRange,
    /// Optional byte range of the initialization segment.
    pub initialization_range: Option<ByteRange>,
}

/// A manifest selection and whether its static Periods can be concatenated
/// directly.
#[derive(Clone, Debug)]
pub struct ManifestSelection {
    /// Selected representation. For static multi-Period manifests,
    /// `parts` carries each Period's initialization and media segments.
    pub representation: SelectedRepresentation,
    /// True when the static Periods use different initialization segments,
    /// MIME types or codecs and must be materialized separately before an
    /// external remux.
    pub requires_remux: bool,
}

/// One text track selected for sidecar download.
#[derive(Clone, Debug)]
pub struct SubtitleTrack {
    /// Stable output label, preferring `lang`, then the AdaptationSet id.
    pub label: String,
    /// Declared language, when present.
    pub lang: Option<String>,
    /// Effective MIME type.
    pub mime_type: Option<String>,
    /// Sidecar file extension (`vtt`, `ttml`, `srt`, `txt`, ...).
    pub extension: &'static str,
    /// Optional initialization segment, written once.
    pub initialization: Option<SegmentRef>,
    /// Media segments in Period order.
    pub segments: Vec<SegmentRef>,
}

/// One image track selected for sidecar download.
#[derive(Clone, Debug)]
pub struct ThumbnailTrack {
    /// Stable output label, preferring `lang`, then the AdaptationSet id.
    pub label: String,
    /// Declared language, when present.
    pub lang: Option<String>,
    /// Effective MIME type.
    pub mime_type: Option<String>,
    /// Image file extension (`jpg`, `png`, `webp`, ...).
    pub extension: &'static str,
    /// Image segments in Period order.
    pub segments: Vec<SegmentRef>,
}

/// One Period's initialization and media segments within a selected
/// representation.
#[derive(Clone, Debug)]
pub struct RepresentationPart {
    /// Initialization segment for this Period, when present.
    pub initialization: Option<SegmentRef>,
    /// Media segments for this Period in presentation order.
    pub segments: Vec<SegmentRef>,
}

/// A constant-duration `SegmentTemplate` on a dynamic manifest. The backend
/// uses the manifest timing attributes to compute the currently available
/// segment window.
#[derive(Clone, Debug)]
pub struct DynamicTemplate {
    pub(crate) base_url: Url,
    pub(crate) representation_id: String,
    pub(crate) bandwidth: Option<u64>,
    pub(crate) media: String,
    pub(crate) start_number: u64,
    pub(crate) duration_units: u64,
    pub(crate) timescale: u64,
    pub(crate) presentation_time_offset: u64,
    pub(crate) availability_start: f64,
    pub(crate) publish_time: Option<f64>,
    pub(crate) period_start_secs: f64,
    pub(crate) period_duration_secs: Option<f64>,
    pub(crate) suggested_delay_secs: f64,
    pub(crate) time_shift_buffer_secs: Option<f64>,
    pub(crate) availability_time_offset_secs: f64,
}

struct LiveWindow {
    latest: u64,
    earliest: u64,
    edge: u64,
}

impl DynamicTemplate {
    fn duration_secs(&self) -> Result<f64> {
        let duration_secs = self.duration_units as f64 / self.timescale as f64;
        if !duration_secs.is_finite() || duration_secs <= 0.0 {
            return Err(Error::Backend(
                "dynamic DASH segment duration must be positive".to_string(),
            ));
        }
        Ok(duration_secs)
    }

    /// Segment indices currently inside the available/DVR window, and whether
    /// the Period has ended. `availabilityTimeOffset` moves availability and
    /// the live edge earlier by that many seconds.
    fn window(&self) -> Result<(Option<LiveWindow>, bool)> {
        let duration_secs = self.duration_secs()?;
        let reference = self.publish_time.unwrap_or_else(now_epoch_secs);
        let period_elapsed = reference - self.availability_start - self.period_start_secs;
        let (elapsed, ended_by_period) = match self.period_duration_secs {
            Some(period_duration) if period_elapsed >= period_duration => (period_duration, true),
            _ => (period_elapsed, false),
        };
        let available = if self.availability_time_offset_secs.is_finite() {
            elapsed + self.availability_time_offset_secs
        } else {
            self.period_duration_secs.unwrap_or(elapsed)
        };
        let available = match self.period_duration_secs {
            Some(period_duration) => available.min(period_duration),
            None => available,
        };
        let latest = (available / duration_secs).floor() as i64 - 1;
        if latest < 0 {
            return Ok((None, ended_by_period));
        }
        let latest = latest as u64;
        let lookback_secs = self
            .time_shift_buffer_secs
            .filter(|depth| *depth > 0.0)
            .unwrap_or(30.0);
        let lookback = (lookback_secs / duration_secs).ceil() as u64;
        let lookback = lookback.max(1);
        let earliest = (latest + 1).saturating_sub(lookback);
        let playhead =
            (elapsed + self.availability_time_offset_secs - self.suggested_delay_secs).max(0.0);
        let edge = ((playhead / duration_secs).floor() as i64 - 1).max(0) as u64;
        let edge = edge.max(earliest).min(latest);
        Ok((
            Some(LiveWindow {
                latest,
                earliest,
                edge,
            }),
            ended_by_period,
        ))
    }

    /// Segment number at the start of the current DVR window.
    pub(crate) fn window_start(&self) -> Result<Option<u64>> {
        let (window, _) = self.window()?;
        let Some(window) = window else {
            return Ok(None);
        };
        Ok(Some(
            window
                .earliest
                .checked_add(self.start_number)
                .ok_or_else(|| Error::Backend("DASH segment number overflows u64".to_string()))?,
        ))
    }

    /// Return available segments starting at segment number `from` (or at the
    /// current live edge when `None`), the next segment number, and whether
    /// the period has ended.
    pub(crate) fn segments_from(
        &self,
        from: Option<u64>,
    ) -> Result<(Vec<SegmentRef>, Option<u64>, bool)> {
        let (window, ended_by_period) = self.window()?;
        let Some(window) = window else {
            return Ok((Vec::new(), from, ended_by_period));
        };
        let latest = window.latest;
        let earliest = window.earliest;
        let start = match from {
            Some(number) => {
                if number < self.start_number {
                    return Err(Error::Backend(format!(
                        "dynamic DASH segment number {number} is before startNumber {}",
                        self.start_number
                    )));
                }
                let index = number - self.start_number;
                if index < earliest {
                    return Err(Error::Backend(
                        "dynamic DASH segments expired before they could be recorded".to_string(),
                    ));
                }
                index
            }
            None => window.edge,
        };
        if start > latest {
            return Ok((Vec::new(), from, ended_by_period));
        }
        let end = latest.min(start.saturating_add(MAX_SEGMENTS - 1));
        let mut segments = Vec::new();
        for index in start..=end {
            let number = self
                .start_number
                .checked_add(index)
                .ok_or_else(|| Error::Backend("DASH segment number overflows u64".to_string()))?;
            let time =
                self.presentation_time_offset
                    .checked_add(index.checked_mul(self.duration_units).ok_or_else(|| {
                        Error::Backend("DASH segment time overflows u64".to_string())
                    })?)
                    .ok_or_else(|| Error::Backend("DASH segment time overflows u64".to_string()))?;
            let expanded = expand_template(
                &self.media,
                &self.representation_id,
                self.bandwidth,
                number,
                time,
            )?;
            segments.push(SegmentRef {
                url: join_url(&self.base_url, &expanded)?,
                range: None,
                timing: Some(SegmentTiming {
                    start: time,
                    duration: self.duration_units,
                    timescale: self.timescale,
                }),
            });
        }
        let next = Some(self.start_number + end + 1);
        let ended = ended_by_period && end >= latest;
        Ok((segments, next, ended))
    }
}

fn now_epoch_secs() -> f64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|duration| duration.as_secs_f64())
        .unwrap_or(0.0)
}

#[derive(Clone, Debug)]
struct Period {
    id: Option<String>,
    start: Option<f64>,
    duration: Option<f64>,
    availability_time_offset: Option<f64>,
    adaptation_sets: Vec<AdaptationSet>,
}

/// Stable identity of one Period during a live capture.
#[derive(Clone, Debug, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct PeriodKey {
    /// `Period@id`, when present.
    pub id: Option<String>,
    /// Computed presentation start in milliseconds, when known.
    pub start_ms: Option<i64>,
}

#[derive(Clone, Debug)]
struct AdaptationSet {
    id: Option<String>,
    content_type: Option<String>,
    mime_type: Option<String>,
    codecs: Option<String>,
    lang: Option<String>,
    width: Option<u64>,
    height: Option<u64>,
    availability_time_offset: Option<f64>,
    template: Option<Template>,
    list: Option<SegmentList>,
    representations: Vec<Representation>,
}

#[derive(Clone, Debug)]
struct Representation {
    id: String,
    bandwidth: Option<u64>,
    mime_type: Option<String>,
    codecs: Option<String>,
    lang: Option<String>,
    width: Option<u64>,
    height: Option<u64>,
    base_url: Url,
    has_base: bool,
    availability_time_offset: Option<f64>,
    template: Option<Template>,
    list: Option<SegmentList>,
    segment_base: Option<SegmentBase>,
}

#[derive(Clone, Debug, Default)]
struct SegmentBase {
    index_range: Option<ByteRange>,
    initialization_range: Option<ByteRange>,
}

#[derive(Clone, Debug, Default)]
struct Template {
    attributes: BTreeMap<String, String>,
    has_timeline: bool,
    timeline: Vec<TimelineEntry>,
}

#[derive(Clone, Debug)]
struct TimelineEntry {
    t: Option<u64>,
    d: u64,
    r: u64,
}

#[derive(Clone, Debug, Default)]
struct SegmentList {
    initialization: Option<(Option<String>, Option<String>)>,
    urls: Vec<(Option<String>, Option<String>)>,
}

#[derive(Clone, Debug)]
pub(crate) struct Node {
    pub(crate) name: String,
    pub(crate) attributes: BTreeMap<String, String>,
    pub(crate) children: Vec<Node>,
    pub(crate) text: String,
}

impl DashManifest {
    /// Parse an MPD document fetched from `url`.
    ///
    /// This synchronous entry point rejects `xlink:href`. The parser and
    /// backend resolve XLinks asynchronously before building the manifest.
    pub fn parse(url: &Url, text: &str) -> Result<Self> {
        Self::from_node(url, &parse_xml(text)?)
    }

    /// Builds a manifest from an already parsed XML tree. Any remaining
    /// `xlink:href` references are rejected.
    pub(crate) fn from_node(url: &Url, root: &Node) -> Result<Self> {
        if root.name != "MPD" {
            return Err(Error::Backend("DASH manifest root is not MPD".to_string()));
        }
        if root.attributes.contains_key("href") {
            return Err(Error::Backend(
                "DASH xlink:href is not supported".to_string(),
            ));
        }
        let manifest_type = root.attr("type").unwrap_or("static");
        let dynamic = match manifest_type {
            "static" => false,
            "dynamic" => true,
            other => {
                return Err(Error::Backend(format!(
                    "unsupported DASH manifest type: {other}"
                )));
            }
        };
        let media_duration = root
            .attr("mediaPresentationDuration")
            .map(parse_iso_duration)
            .transpose()?;
        let minimum_update_period = root
            .attr("minimumUpdatePeriod")
            .map(parse_iso_duration)
            .transpose()?;
        let availability_start = root
            .attr("availabilityStartTime")
            .map(parse_utc_timestamp)
            .transpose()?;
        let publish_time = root
            .attr("publishTime")
            .map(parse_utc_timestamp)
            .transpose()?;
        let suggested_presentation_delay = root
            .attr("suggestedPresentationDelay")
            .map(parse_iso_duration)
            .transpose()?;
        let time_shift_buffer_depth = root
            .attr("timeShiftBufferDepth")
            .map(parse_iso_duration)
            .transpose()?;
        let availability_time_offset = root
            .attr("availabilityTimeOffset")
            .map(parse_availability_time_offset)
            .transpose()?;
        let base_url = resolve_base(url, root)?;
        let has_base = root.child("BaseURL").is_some();

        let period_nodes: Vec<&Node> = root.children("Period").collect();
        if period_nodes.is_empty() {
            return Err(Error::Backend(
                "DASH manifest contains no Period".to_string(),
            ));
        }
        let mut periods = Vec::new();
        for period_node in period_nodes {
            if period_node.attributes.contains_key("href") {
                return Err(Error::Backend(
                    "DASH xlink:href is not supported".to_string(),
                ));
            }
            let period_start = period_node
                .attr("start")
                .map(parse_iso_duration)
                .transpose()?;
            let period_duration = period_node
                .attr("duration")
                .map(parse_iso_duration)
                .transpose()?;
            let period_availability_time_offset = period_node
                .attr("availabilityTimeOffset")
                .map(parse_availability_time_offset)
                .transpose()?;
            let period_base = resolve_base(&base_url, period_node)?;
            let period_has_base = has_base || period_node.child("BaseURL").is_some();
            let adaptation_sets = period_node
                .children("AdaptationSet")
                .map(|set_node| parse_adaptation_set(set_node, &period_base, period_has_base))
                .collect::<Result<Vec<_>>>()?;
            if adaptation_sets.is_empty() {
                return Err(Error::Backend(
                    "DASH Period contains no AdaptationSet".to_string(),
                ));
            }
            periods.push(Period {
                id: period_node.attr("id").map(str::to_string),
                start: period_start,
                duration: period_duration,
                availability_time_offset: period_availability_time_offset,
                adaptation_sets,
            });
        }

        Ok(Self {
            media_duration,
            dynamic,
            minimum_update_period,
            availability_start,
            publish_time,
            suggested_presentation_delay,
            time_shift_buffer_depth,
            availability_time_offset,
            periods,
        })
    }

    /// Select the best audio/video representation that matches `include` and
    /// does not match `exclude`. Video is preferred over audio; higher
    /// bandwidth wins within the same category.
    ///
    /// Static multi-Period manifests select one representation per Period,
    /// prefer the first Period's representation id when it is available, and
    /// require compatible MIME/codecs and identical initialization segments.
    pub fn select(&self, include: &[String], exclude: &[String]) -> Result<SelectedRepresentation> {
        self.select_with_remux(include, exclude, false)
            .map(|selection| selection.representation)
    }

    /// Selects the best representation. When `allow_remux` is true, static
    /// Periods with different initialization segments, MIME types or codecs
    /// are selected separately and [`ManifestSelection::requires_remux`] is
    /// set instead of failing.
    pub fn select_with_remux(
        &self,
        include: &[String],
        exclude: &[String],
        allow_remux: bool,
    ) -> Result<ManifestSelection> {
        self.select_with_category(include, exclude, None, allow_remux)
    }

    /// Selects the best audio Representation, or `None` when the manifest has
    /// no audio AdaptationSet.
    pub fn select_audio(
        &self,
        include: &[String],
        exclude: &[String],
    ) -> Result<Option<SelectedRepresentation>> {
        Ok(self
            .select_audio_with_remux(include, exclude, false)?
            .map(|selection| selection.representation))
    }

    /// Selects the best audio Representation, allowing static Periods that
    /// require remuxing when `allow_remux` is true.
    pub fn select_audio_with_remux(
        &self,
        include: &[String],
        exclude: &[String],
        allow_remux: bool,
    ) -> Result<Option<ManifestSelection>> {
        if !self.has_audio() {
            return Ok(None);
        }
        self.select_with_category(include, exclude, Some(1), allow_remux)
            .map(Some)
    }

    /// Selects every text track in a static manifest for sidecar download.
    ///
    /// Tracks are matched across Periods by AdaptationSet id, then language.
    /// Within one AdaptationSet the highest-bandwidth text Representation is
    /// chosen. A track's Period segments must share the same format and
    /// initialization segment.
    pub fn select_subtitles(&self) -> Result<Vec<SubtitleTrack>> {
        self.select_subtitles_in_period(None)
    }

    /// Selects text tracks from one Period, or from all Periods when
    /// `only_period` is `None`.
    pub(crate) fn select_subtitles_in_period(
        &self,
        only_period: Option<usize>,
    ) -> Result<Vec<SubtitleTrack>> {
        struct Track {
            key: String,
            label: String,
            lang: Option<String>,
            mime_type: Option<String>,
            extension: &'static str,
            initialization: Option<SegmentRef>,
            segments: Vec<SegmentRef>,
        }

        if self.dynamic {
            return Err(Error::Backend(
                "DASH subtitle sidecars require a static manifest".to_string(),
            ));
        }
        let mut tracks: Vec<Track> = Vec::new();
        for (period_index, period) in self.periods.iter().enumerate() {
            if only_period.is_some_and(|index| index != period_index) {
                continue;
            }
            let mut position = 0usize;
            for set in &period.adaptation_sets {
                let Some(representation) = best_text_representation(set) else {
                    continue;
                };
                let resolved = resolve_selected(
                    self,
                    period,
                    set,
                    representation,
                    self.period_total_duration(period_index),
                )?;
                let key = subtitle_track_key(set, &resolved, position);
                let label = resolved
                    .lang
                    .clone()
                    .or_else(|| set.id.clone())
                    .unwrap_or_else(|| format!("track-{}", position + 1));
                let extension = subtitle_extension(resolved.mime_type.as_deref());
                position += 1;

                if let Some(track) = tracks.iter_mut().find(|track| track.key == key) {
                    if track.extension != extension {
                        return Err(Error::Backend(
                            "multi-period DASH subtitle formats differ between Periods".to_string(),
                        ));
                    }
                    if let (Some(first), Some(next)) = (&track.mime_type, &resolved.mime_type)
                        && first != next
                    {
                        return Err(Error::Backend(
                            "multi-period DASH subtitle MIME types differ between Periods"
                                .to_string(),
                        ));
                    }
                    if track.initialization != resolved.initialization {
                        return Err(Error::Backend(
                            "multi-period DASH subtitles require identical initialization segments \
                             across Periods"
                                .to_string(),
                        ));
                    }
                    track.segments.extend(resolved.segments);
                } else {
                    tracks.push(Track {
                        key,
                        label,
                        lang: resolved.lang.clone(),
                        mime_type: resolved.mime_type.clone(),
                        extension,
                        initialization: resolved.initialization,
                        segments: resolved.segments,
                    });
                }
            }
        }
        Ok(tracks
            .into_iter()
            .map(|track| SubtitleTrack {
                label: track.label,
                lang: track.lang,
                mime_type: track.mime_type,
                extension: track.extension,
                initialization: track.initialization,
                segments: track.segments,
            })
            .collect())
    }

    /// Selects every image track in a static manifest for sidecar download.
    ///
    /// Tracks are matched across Periods by AdaptationSet id, then language.
    /// Within one AdaptationSet the highest-bandwidth image Representation is
    /// chosen. Each Period contributes its image segments in order.
    pub fn select_thumbnails(&self) -> Result<Vec<ThumbnailTrack>> {
        self.select_thumbnails_in_period(None)
    }

    /// Selects image tracks from one Period, or from all Periods when
    /// `only_period` is `None`.
    pub(crate) fn select_thumbnails_in_period(
        &self,
        only_period: Option<usize>,
    ) -> Result<Vec<ThumbnailTrack>> {
        struct Track {
            key: String,
            label: String,
            lang: Option<String>,
            mime_type: Option<String>,
            extension: &'static str,
            segments: Vec<SegmentRef>,
        }

        if self.dynamic {
            return Err(Error::Backend(
                "DASH thumbnail sidecars require a static manifest".to_string(),
            ));
        }
        let mut tracks: Vec<Track> = Vec::new();
        for (period_index, period) in self.periods.iter().enumerate() {
            if only_period.is_some_and(|index| index != period_index) {
                continue;
            }
            let mut position = 0usize;
            for set in &period.adaptation_sets {
                let Some(representation) = best_image_representation(set) else {
                    continue;
                };
                let resolved = resolve_selected(
                    self,
                    period,
                    set,
                    representation,
                    self.period_total_duration(period_index),
                )?;
                let key = image_track_key(set, &resolved, position);
                let label = resolved
                    .lang
                    .clone()
                    .or_else(|| set.id.clone())
                    .unwrap_or_else(|| format!("thumbnails-{}", position + 1));
                let extension = image_extension(resolved.mime_type.as_deref());
                position += 1;

                if let Some(track) = tracks.iter_mut().find(|track| track.key == key) {
                    if track.extension != extension {
                        return Err(Error::Backend(
                            "multi-period DASH thumbnail formats differ between Periods"
                                .to_string(),
                        ));
                    }
                    if let (Some(first), Some(next)) = (&track.mime_type, &resolved.mime_type)
                        && first != next
                    {
                        return Err(Error::Backend(
                            "multi-period DASH thumbnail MIME types differ between Periods"
                                .to_string(),
                        ));
                    }
                    track.segments.extend(resolved.segments);
                } else {
                    tracks.push(Track {
                        key,
                        label,
                        lang: resolved.lang.clone(),
                        mime_type: resolved.mime_type.clone(),
                        extension,
                        segments: resolved.segments,
                    });
                }
            }
        }
        Ok(tracks
            .into_iter()
            .map(|track| ThumbnailTrack {
                label: track.label,
                lang: track.lang,
                mime_type: track.mime_type,
                extension: track.extension,
                segments: track.segments,
            })
            .collect())
    }

    /// Whether any Period declares an audio AdaptationSet.
    pub fn has_audio(&self) -> bool {
        self.periods.iter().any(|period| {
            period.adaptation_sets.iter().any(|set| {
                set.representations
                    .iter()
                    .any(|representation| media_category(set, representation) == Some(1))
            })
        })
    }

    fn select_with_category(
        &self,
        include: &[String],
        exclude: &[String],
        required_category: Option<u8>,
        allow_remux: bool,
    ) -> Result<ManifestSelection> {
        let include = glob_set(include)?;
        let exclude = glob_set(exclude)?;
        if self.dynamic {
            // A live manifest lists the current Period last; earlier entries
            // are usually already expired.
            let index = self.periods.len() - 1;
            let period = &self.periods[index];
            let (set, representation) =
                best_representation(period, &include, &exclude, None, required_category)?;
            return Ok(ManifestSelection {
                representation: resolve_selected(
                    self,
                    period,
                    set,
                    representation,
                    self.period_total_duration(index),
                )?,
                requires_remux: false,
            });
        }

        let mut parts = Vec::new();
        let mut segments = Vec::new();
        let mut ids = Vec::new();
        let mut initialization: Option<SegmentRef> = None;
        let mut first: Option<SelectedRepresentation> = None;
        let mut selected_id: Option<String> = None;
        let mut total_segments = 0u64;
        let mut requires_remux = false;
        for (index, period) in self.periods.iter().enumerate() {
            let (set, representation) = best_representation(
                period,
                &include,
                &exclude,
                selected_id.as_deref(),
                required_category,
            )?;
            let resolved = resolve_selected(
                self,
                period,
                set,
                representation,
                self.period_total_duration(index),
            )?;
            total_segments = total_segments.saturating_add(resolved.segments.len() as u64);
            if total_segments > MAX_SEGMENTS {
                return Err(Error::Backend(format!(
                    "DASH manifest expands beyond {MAX_SEGMENTS} segments across Periods"
                )));
            }
            if let Some(first) = &first {
                let initialization_mismatch = match (&initialization, &resolved.initialization) {
                    (None, None) => false,
                    (Some(first), Some(next)) => first != next,
                    _ => true,
                };
                let incompatible = if first.extension != resolved.extension {
                    Some("multi-period DASH MIME types differ between Periods")
                } else if let (Some(first), Some(next)) = (&first.mime_type, &resolved.mime_type)
                    && first != next
                {
                    Some("multi-period DASH MIME types differ between Periods")
                } else if let (Some(first), Some(next)) = (&first.codecs, &resolved.codecs)
                    && first != next
                {
                    Some("multi-period DASH codecs differ between Periods")
                } else if initialization_mismatch {
                    Some(
                        "multi-period DASH requires identical initialization segments \
                         across Periods; different init segments require remuxing",
                    )
                } else {
                    None
                };
                if let Some(message) = incompatible {
                    if !allow_remux {
                        return Err(Error::Backend(message.to_string()));
                    }
                    requires_remux = true;
                }
            } else {
                initialization = resolved.initialization.clone();
                selected_id = Some(resolved.id.clone());
                first = Some(resolved.clone());
            }
            parts.push(RepresentationPart {
                initialization: resolved.initialization.clone(),
                segments: resolved.segments.clone(),
            });
            segments.extend(resolved.segments.iter().cloned());
            ids.push(resolved.id.clone());
        }
        let first = first.expect("a manifest always has at least one Period");
        if requires_remux {
            // Each part keeps its own init; a single init must not be used.
            initialization = None;
        }
        Ok(ManifestSelection {
            representation: SelectedRepresentation {
                id: ids.join("|"),
                bandwidth: first.bandwidth,
                mime_type: first.mime_type,
                codecs: first.codecs,
                lang: first.lang,
                extension: first.extension,
                live: false,
                minimum_update_period_secs: None,
                dynamic: None,
                initialization,
                segments,
                parts,
                segment_base: if ids.len() == 1 {
                    first.segment_base.clone()
                } else {
                    None
                },
            },
            requires_remux,
        })
    }

    /// Resolve a previously selected representation by its stable `id`.
    /// Dynamic live captures use this so a newly added higher-bandwidth
    /// representation does not change the recording mid-stream.
    pub fn select_representation(&self, id: &str) -> Result<SelectedRepresentation> {
        let period = &self.periods[0];
        let total_duration = self.period_total_duration(0);
        for set in &period.adaptation_sets {
            for representation in &set.representations {
                if representation.id == id {
                    return resolve_selected(self, period, set, representation, total_duration);
                }
            }
        }
        Err(Error::Backend(format!(
            "DASH representation {id} disappeared from the manifest"
        )))
    }

    /// Number of Periods in this manifest.
    pub fn period_count(&self) -> usize {
        self.periods.len()
    }

    /// Resolves a Period selector to its zero-based index.
    ///
    /// A selector that matches a `Period@id` exactly takes precedence;
    /// otherwise a positive integer selects the Period by its 1-based
    /// position.
    pub fn period_index(&self, selector: &str) -> Result<usize> {
        let selector = selector.trim();
        if selector.is_empty() {
            return Err(Error::Backend(
                "DASH Period selector is empty; use a Period id or a 1-based index".to_string(),
            ));
        }
        if let Some(index) = self
            .periods
            .iter()
            .position(|period| period.id.as_deref() == Some(selector))
        {
            return Ok(index);
        }
        if let Ok(position) = selector.parse::<usize>() {
            if position >= 1 && position <= self.periods.len() {
                return Ok(position - 1);
            }
            return Err(Error::Backend(format!(
                "DASH Period index {position} is out of range; the manifest has {} Period(s)",
                self.periods.len()
            )));
        }
        Err(Error::Backend(format!(
            "DASH Period {selector} was not found; use a Period id or a 1-based index"
        )))
    }

    /// Stable identity for `index`, used to follow Periods across live polls.
    pub fn period_key(&self, index: usize) -> Option<PeriodKey> {
        let period = self.periods.get(index)?;
        Some(PeriodKey {
            id: period.id.clone(),
            start_ms: self
                .period_start_seconds(index)
                .map(|seconds| (seconds * 1000.0).round() as i64),
        })
    }

    /// Selects a representation inside one Period, preferring `preferred_id`.
    pub fn select_in_period(
        &self,
        index: usize,
        preferred_id: Option<&str>,
        include: &[String],
        exclude: &[String],
        required_category: Option<u8>,
    ) -> Result<SelectedRepresentation> {
        let period = self
            .periods
            .get(index)
            .ok_or_else(|| Error::Backend(format!("DASH Period {index} is out of range")))?;
        let include = glob_set(include)?;
        let exclude = glob_set(exclude)?;
        let (set, representation) =
            best_representation(period, &include, &exclude, preferred_id, required_category)?;
        resolve_selected(
            self,
            period,
            set,
            representation,
            self.period_total_duration(index),
        )
    }

    /// Selects the best audio Representation inside one Period.
    ///
    /// Returns `None` when that Period declares no audio AdaptationSet, and an
    /// error when `index` is out of range.
    pub fn select_audio_in_period(
        &self,
        index: usize,
        include: &[String],
        exclude: &[String],
    ) -> Result<Option<SelectedRepresentation>> {
        let period = self
            .periods
            .get(index)
            .ok_or_else(|| Error::Backend(format!("DASH Period {index} is out of range")))?;
        let has_audio = period.adaptation_sets.iter().any(|set| {
            set.representations
                .iter()
                .any(|representation| media_category(set, representation) == Some(1))
        });
        if !has_audio {
            return Ok(None);
        }
        self.select_in_period(index, None, include, exclude, Some(1))
            .map(Some)
    }

    /// Selects an exact representation id inside one Period.
    pub fn select_representation_in_period(
        &self,
        index: usize,
        id: &str,
    ) -> Result<SelectedRepresentation> {
        let period = self
            .periods
            .get(index)
            .ok_or_else(|| Error::Backend(format!("DASH Period {index} is out of range")))?;
        let total_duration = self.period_total_duration(index);
        for set in &period.adaptation_sets {
            for representation in &set.representations {
                if representation.id == id {
                    return resolve_selected(self, period, set, representation, total_duration);
                }
            }
        }
        Err(Error::Backend(format!(
            "DASH representation {id} disappeared from Period {index}"
        )))
    }

    fn period_start_seconds(&self, index: usize) -> Option<f64> {
        let mut start = 0.0;
        for current in 0..=index {
            let period = &self.periods[current];
            if let Some(explicit) = period.start {
                start = explicit;
            }
            if current == index {
                return Some(start);
            }
            if self.periods[current + 1].start.is_none() {
                start += period.duration?;
            }
        }
        None
    }

    fn period_total_duration(&self, index: usize) -> Option<f64> {
        let period = &self.periods[index];
        if let Some(duration) = period.duration {
            return Some(duration);
        }
        let start = self.period_start_seconds(index)?;
        if index + 1 < self.periods.len() {
            let next_start = self.period_start_seconds(index + 1)?;
            return Some((next_start - start).max(0.0));
        }
        self.media_duration.map(|total| (total - start).max(0.0))
    }

    /// Whether the manifest was declared with `type="dynamic"`.
    pub fn is_dynamic(&self) -> bool {
        self.dynamic
    }
}

fn best_representation<'a>(
    period: &'a Period,
    include: &GlobSet,
    exclude: &GlobSet,
    preferred_id: Option<&str>,
    required_category: Option<u8>,
) -> Result<(&'a AdaptationSet, &'a Representation)> {
    if let Some(id) = preferred_id {
        for set in &period.adaptation_sets {
            for representation in &set.representations {
                if representation.id == id
                    && media_category(set, representation).is_some_and(|category| {
                        required_category.is_none_or(|wanted| category == wanted)
                    })
                    && !matches_any(exclude, set, representation)
                    && (include.is_empty() || matches_any(include, set, representation))
                {
                    return Ok((set, representation));
                }
            }
        }
    }
    let mut best: Option<(&AdaptationSet, &Representation, u8, u64)> = None;
    for set in &period.adaptation_sets {
        for representation in &set.representations {
            let Some(category) = media_category(set, representation) else {
                continue;
            };
            if required_category.is_some_and(|wanted| category != wanted) {
                continue;
            }
            if matches_any(exclude, set, representation) {
                continue;
            }
            if !include.is_empty() && !matches_any(include, set, representation) {
                continue;
            }
            let bandwidth = representation.bandwidth.unwrap_or(0);
            let better = best.is_none_or(|(_, _, best_category, best_bandwidth)| {
                category < best_category
                    || (category == best_category && bandwidth > best_bandwidth)
            });
            if better {
                best = Some((set, representation, category, bandwidth));
            }
        }
    }
    best.map(|(set, representation, _, _)| (set, representation))
        .ok_or_else(|| {
            Error::InvalidLink("no DASH representation matched --include/--exclude".to_string())
        })
}

/// Return a stable SHA-256 fingerprint for an MPD body.
pub fn fingerprint(text: &str) -> String {
    hex::encode(Sha256::digest(text.as_bytes()))
}

fn resolve_selected(
    manifest: &DashManifest,
    period: &Period,
    set: &AdaptationSet,
    representation: &Representation,
    total_duration: Option<f64>,
) -> Result<SelectedRepresentation> {
    let dynamic = manifest.dynamic;
    let template = merge_template(set.template.as_ref(), representation.template.as_ref());
    let list = merge_segment_list(set.list.as_ref(), representation.list.as_ref());
    let mut dynamic_template = None;
    if dynamic {
        let Some(template) = template
            .as_ref()
            .filter(|template| template.attributes.contains_key("media"))
        else {
            return Err(Error::Backend(
                "dynamic DASH requires a SegmentTemplate with media".to_string(),
            ));
        };
        if !template.has_timeline {
            let duration_units = template
                .attributes
                .get("duration")
                .map(|value| parse_u64(value, "duration"))
                .transpose()?
                .ok_or_else(|| {
                    Error::Backend(
                        "dynamic DASH SegmentTemplate requires SegmentTimeline or duration"
                            .to_string(),
                    )
                })?;
            if duration_units == 0 {
                return Err(Error::Backend(
                    "dynamic DASH segment duration must be positive".to_string(),
                ));
            }
            let timescale = template
                .attributes
                .get("timescale")
                .map(|value| parse_u64(value, "timescale"))
                .transpose()?
                .unwrap_or(1);
            if timescale == 0 {
                return Err(Error::Backend(
                    "dynamic DASH SegmentTemplate timescale must be greater than zero".to_string(),
                ));
            }
            let availability_start = manifest.availability_start.ok_or_else(|| {
                Error::Backend(
                    "dynamic constant-duration DASH requires availabilityStartTime".to_string(),
                )
            })?;
            let availability_time_offset = template
                .attributes
                .get("availabilityTimeOffset")
                .map(|value| parse_availability_time_offset(value))
                .transpose()?
                .or(representation.availability_time_offset)
                .or(set.availability_time_offset)
                .or(period.availability_time_offset)
                .or(manifest.availability_time_offset)
                .unwrap_or(0.0);
            let media = template
                .attributes
                .get("media")
                .expect("template media was checked")
                .clone();
            let period_start_secs = period.start.unwrap_or(0.0);
            let period_duration_secs = period.duration.or_else(|| {
                manifest
                    .media_duration
                    .map(|duration| (duration - period_start_secs).max(0.0))
            });
            dynamic_template = Some(DynamicTemplate {
                base_url: representation.base_url.clone(),
                representation_id: representation.id.clone(),
                bandwidth: representation.bandwidth,
                media,
                start_number: template
                    .attributes
                    .get("startNumber")
                    .map(|value| parse_u64(value, "startNumber"))
                    .transpose()?
                    .unwrap_or(1),
                duration_units,
                timescale,
                presentation_time_offset: template
                    .attributes
                    .get("presentationTimeOffset")
                    .map(|value| parse_u64(value, "presentationTimeOffset"))
                    .transpose()?
                    .unwrap_or(0),
                availability_start,
                publish_time: manifest.publish_time,
                period_start_secs,
                period_duration_secs,
                suggested_delay_secs: manifest.suggested_presentation_delay.unwrap_or(0.0),
                time_shift_buffer_secs: manifest.time_shift_buffer_depth,
                availability_time_offset_secs: availability_time_offset,
            });
        }
    }
    let (initialization, segments) = if let Some(template) = template
        .as_ref()
        .filter(|template| template.attributes.contains_key("media"))
    {
        if dynamic_template.is_some() {
            (
                resolve_initialization(&representation.base_url, representation, template)?,
                Vec::new(),
            )
        } else {
            resolve_template(
                &representation.base_url,
                representation,
                template,
                total_duration,
                dynamic,
            )?
        }
    } else if let Some(list) = &list
        && !list.urls.is_empty()
    {
        resolve_segment_list(&representation.base_url, list)?
    } else {
        resolve_base_object(representation)?
    };

    if segments.is_empty() && !dynamic {
        return Err(Error::Backend(format!(
            "DASH representation {} has no media segments",
            representation.id
        )));
    }
    let mime_type = representation
        .mime_type
        .clone()
        .or_else(|| set.mime_type.clone());
    let codecs = representation.codecs.clone().or_else(|| set.codecs.clone());
    let extension = if mime_type
        .as_deref()
        .is_some_and(|mime| mime.contains("webm"))
    {
        "webm"
    } else {
        "mp4"
    };
    let segment_base = if template.is_none() && list.is_none() {
        representation.segment_base.as_ref().and_then(|base| {
            base.index_range.map(|index_range| SegmentBaseInfo {
                index_range,
                initialization_range: base.initialization_range,
            })
        })
    } else {
        None
    };
    let parts = vec![RepresentationPart {
        initialization: initialization.clone(),
        segments: segments.clone(),
    }];
    Ok(SelectedRepresentation {
        id: representation.id.clone(),
        bandwidth: representation.bandwidth,
        mime_type,
        codecs,
        lang: representation.lang.clone().or_else(|| set.lang.clone()),
        extension,
        live: dynamic,
        minimum_update_period_secs: dynamic.then_some(manifest.minimum_update_period).flatten(),
        dynamic: dynamic_template,
        initialization,
        segments,
        parts,
        segment_base,
    })
}

fn resolve_initialization(
    base: &Url,
    representation: &Representation,
    template: &Template,
) -> Result<Option<SegmentRef>> {
    let Some(value) = template.attributes.get("initialization") else {
        return Ok(None);
    };
    let start_number = template
        .attributes
        .get("startNumber")
        .map(|value| parse_u64(value, "startNumber"))
        .transpose()?
        .unwrap_or(1);
    let time_offset = template
        .attributes
        .get("presentationTimeOffset")
        .map(|value| parse_u64(value, "presentationTimeOffset"))
        .transpose()?
        .unwrap_or(0);
    let expanded = expand_template(
        value,
        &representation.id,
        representation.bandwidth,
        start_number,
        time_offset,
    )?;
    Ok(Some(SegmentRef {
        url: join_url(base, &expanded)?,
        range: None,
        timing: None,
    }))
}

fn resolve_template(
    base: &Url,
    representation: &Representation,
    template: &Template,
    total_duration: Option<f64>,
    dynamic: bool,
) -> Result<(Option<SegmentRef>, Vec<SegmentRef>)> {
    let media = template
        .attributes
        .get("media")
        .ok_or_else(|| Error::Backend("SegmentTemplate is missing media".to_string()))?;
    let timescale = template
        .attributes
        .get("timescale")
        .map(|value| parse_u64(value, "timescale"))
        .transpose()?
        .unwrap_or(1);
    if timescale == 0 {
        return Err(Error::Backend(
            "SegmentTemplate timescale must be greater than zero".to_string(),
        ));
    }
    let start_number = template
        .attributes
        .get("startNumber")
        .map(|value| parse_u64(value, "startNumber"))
        .transpose()?
        .unwrap_or(1);
    let time_offset = template
        .attributes
        .get("presentationTimeOffset")
        .map(|value| parse_u64(value, "presentationTimeOffset"))
        .transpose()?
        .unwrap_or(0);
    let duration = template
        .attributes
        .get("duration")
        .map(|value| parse_u64(value, "duration"))
        .transpose()?;

    let initialization = resolve_initialization(base, representation, template)?;

    let mut segments = Vec::new();
    if template.has_timeline && template.timeline.is_empty() {
        if !dynamic {
            return Err(Error::Backend(
                "SegmentTimeline has no S entries".to_string(),
            ));
        }
    } else if !template.timeline.is_empty() {
        let mut number = start_number;
        let mut previous_end: Option<u64> = None;
        for entry in &template.timeline {
            let mut time = entry.t.unwrap_or(previous_end.unwrap_or(0));
            for _ in 0..=entry.r {
                if segments.len() as u64 >= MAX_SEGMENTS {
                    return Err(Error::Backend(
                        "DASH SegmentTimeline contains too many segments".to_string(),
                    ));
                }
                let expanded = expand_template(
                    media,
                    &representation.id,
                    representation.bandwidth,
                    number,
                    time,
                )?;
                segments.push(SegmentRef {
                    url: join_url(base, &expanded)?,
                    range: None,
                    timing: Some(SegmentTiming {
                        start: time,
                        duration: entry.d,
                        timescale,
                    }),
                });
                number = number.checked_add(1).ok_or_else(|| {
                    Error::Backend("DASH segment number overflows u64".to_string())
                })?;
                time = time
                    .checked_add(entry.d)
                    .ok_or_else(|| Error::Backend("DASH segment time overflows u64".to_string()))?;
            }
            previous_end = Some(time);
        }
    } else {
        let end_number = template
            .attributes
            .get("endNumber")
            .map(|value| parse_u64(value, "endNumber"))
            .transpose()?;
        let count = if let Some(end) = end_number {
            end.checked_sub(start_number)
                .and_then(|count| count.checked_add(1))
                .ok_or_else(|| {
                    Error::Backend("SegmentTemplate endNumber is before startNumber".to_string())
                })?
        } else {
            let duration = duration.ok_or_else(|| {
                Error::Backend(
                    "SegmentTemplate needs SegmentTimeline, endNumber or a constant duration"
                        .to_string(),
                )
            })?;
            if duration == 0 {
                return Err(Error::Backend(
                    "SegmentTemplate duration must be greater than zero".to_string(),
                ));
            }
            let total = total_duration.ok_or_else(|| {
                Error::Backend(
                    "SegmentTemplate with a constant duration needs the period or manifest duration"
                        .to_string(),
                )
            })?;
            let count = (total * timescale as f64 / duration as f64).ceil();
            if !count.is_finite() || count < 1.0 || count > MAX_SEGMENTS as f64 {
                return Err(Error::Backend(
                    "SegmentTemplate produces an invalid segment count".to_string(),
                ));
            }
            count as u64
        };
        if count == 0 || count > MAX_SEGMENTS {
            return Err(Error::Backend(
                "SegmentTemplate produces an invalid segment count".to_string(),
            ));
        }
        if duration.is_none() && media.contains("$Time") {
            return Err(Error::Backend(
                "SegmentTemplate $Time$ requires a constant duration".to_string(),
            ));
        }
        for index in 0..count {
            let number = start_number
                .checked_add(index)
                .ok_or_else(|| Error::Backend("DASH segment number overflows u64".to_string()))?;
            let time = match duration {
                Some(duration) => time_offset
                    .checked_add(index.checked_mul(duration).ok_or_else(|| {
                        Error::Backend("DASH segment time overflows u64".to_string())
                    })?)
                    .ok_or_else(|| Error::Backend("DASH segment time overflows u64".to_string()))?,
                None => time_offset,
            };
            let expanded = expand_template(
                media,
                &representation.id,
                representation.bandwidth,
                number,
                time,
            )?;
            segments.push(SegmentRef {
                url: join_url(base, &expanded)?,
                range: None,
                timing: duration.map(|duration| SegmentTiming {
                    start: time,
                    duration,
                    timescale,
                }),
            });
        }
    }
    Ok((initialization, segments))
}

fn resolve_segment_list(
    base: &Url,
    list: &SegmentList,
) -> Result<(Option<SegmentRef>, Vec<SegmentRef>)> {
    let initialization = list
        .initialization
        .as_ref()
        .map(|(source, range)| {
            let url = match source {
                Some(source) => join_url(base, source)?,
                None => base.clone(),
            };
            Ok::<SegmentRef, Error>(SegmentRef {
                url,
                range: range.as_deref().map(parse_byte_range).transpose()?,
                timing: None,
            })
        })
        .transpose()?;
    let mut segments = Vec::new();
    for (media, range) in &list.urls {
        let url = match media {
            Some(media) => join_url(base, media)?,
            None => base.clone(),
        };
        segments.push(SegmentRef {
            url,
            range: range.as_deref().map(parse_byte_range).transpose()?,
            timing: None,
        });
    }
    Ok((initialization, segments))
}

fn resolve_base_object(
    representation: &Representation,
) -> Result<(Option<SegmentRef>, Vec<SegmentRef>)> {
    if !representation.has_base {
        return Err(Error::Backend(format!(
            "DASH representation {} has no supported segment addressing",
            representation.id
        )));
    }
    Ok((
        None,
        vec![SegmentRef {
            url: representation.base_url.clone(),
            range: None,
            timing: None,
        }],
    ))
}

fn merge_template(parent: Option<&Template>, child: Option<&Template>) -> Option<Template> {
    match (parent, child) {
        (None, None) => None,
        (Some(template), None) | (None, Some(template)) => Some(template.clone()),
        (Some(parent), Some(child)) => {
            let mut attributes = parent.attributes.clone();
            attributes.extend(child.attributes.clone());
            let (timeline, has_timeline) = if child.has_timeline {
                (child.timeline.clone(), true)
            } else if parent.has_timeline {
                (parent.timeline.clone(), true)
            } else {
                (Vec::new(), false)
            };
            Some(Template {
                attributes,
                has_timeline,
                timeline,
            })
        }
    }
}

fn merge_segment_list(
    parent: Option<&SegmentList>,
    child: Option<&SegmentList>,
) -> Option<SegmentList> {
    match (parent, child) {
        (None, None) => None,
        (Some(list), None) | (None, Some(list)) => Some(list.clone()),
        (Some(parent), Some(child)) => Some(SegmentList {
            initialization: child
                .initialization
                .clone()
                .or_else(|| parent.initialization.clone()),
            urls: if child.urls.is_empty() {
                parent.urls.clone()
            } else {
                child.urls.clone()
            },
        }),
    }
}

fn resolve_base(parent: &Url, node: &Node) -> Result<Url> {
    let Some(base) = node.child("BaseURL") else {
        return Ok(parent.clone());
    };
    let value = base.text.trim();
    if value.is_empty() {
        return Ok(parent.clone());
    }
    parent
        .join(value)
        .map_err(|error| Error::Backend(format!("invalid DASH BaseURL {value}: {error}")))
}

fn join_url(base: &Url, value: &str) -> Result<Url> {
    base.join(value)
        .map_err(|error| Error::Backend(format!("invalid DASH segment URL {value}: {error}")))
}

fn parse_byte_range(value: &str) -> Result<ByteRange> {
    let (start, end) = value
        .split_once('-')
        .ok_or_else(|| Error::Backend(format!("invalid DASH byte range: {value}")))?;
    let start = parse_u64(start, "byte range start")?;
    let end = parse_u64(end, "byte range end")?
        .checked_add(1)
        .ok_or_else(|| Error::Backend(format!("DASH byte range overflows u64: {value}")))?;
    ByteRange::new(start, end)
        .map_err(|error| Error::Backend(format!("invalid DASH byte range {value}: {error}")))
}

fn parse_u64(value: &str, name: &str) -> Result<u64> {
    value
        .trim()
        .parse::<u64>()
        .map_err(|_| Error::Backend(format!("invalid DASH {name}: {value}")))
}

fn parse_u64_attr(node: &Node, name: &str) -> Result<Option<u64>> {
    node.attr(name)
        .map(|value| parse_u64(value, name))
        .transpose()
}

fn image_extension(mime: Option<&str>) -> &'static str {
    let mime = mime.unwrap_or_default().to_ascii_lowercase();
    if mime.contains("jpeg") || mime.contains("jpg") {
        "jpg"
    } else if mime.contains("png") {
        "png"
    } else if mime.contains("webp") {
        "webp"
    } else if mime.contains("gif") {
        "gif"
    } else {
        "img"
    }
}

fn is_image_track(set: &AdaptationSet, representation: &Representation) -> bool {
    let mime = representation
        .mime_type
        .as_deref()
        .or(set.mime_type.as_deref())
        .unwrap_or("");
    set.content_type.as_deref() == Some("image") || mime.starts_with("image/")
}

fn best_image_representation(set: &AdaptationSet) -> Option<&Representation> {
    let mut best: Option<&Representation> = None;
    for representation in &set.representations {
        if !is_image_track(set, representation) {
            continue;
        }
        let bandwidth = representation.bandwidth.unwrap_or(0);
        match best {
            Some(current) if current.bandwidth.unwrap_or(0) >= bandwidth => {}
            _ => best = Some(representation),
        }
    }
    best
}

fn image_track_key(
    set: &AdaptationSet,
    selected: &SelectedRepresentation,
    position: usize,
) -> String {
    if let Some(id) = &set.id {
        format!("id:{id}")
    } else if let Some(lang) = &selected.lang {
        format!("lang:{lang}")
    } else {
        format!("position:{position}")
    }
}

fn subtitle_extension(mime: Option<&str>) -> &'static str {
    let mime = mime.unwrap_or_default().to_ascii_lowercase();
    if mime.contains("vtt") {
        "vtt"
    } else if mime.contains("ttml") {
        "ttml"
    } else if mime.contains("srt") || mime.contains("subrip") {
        "srt"
    } else if mime.contains("sbv") {
        "sbv"
    } else if mime.starts_with("text/") {
        "txt"
    } else {
        "mp4"
    }
}

fn is_text_track(set: &AdaptationSet, representation: &Representation) -> bool {
    let mime = representation
        .mime_type
        .as_deref()
        .or(set.mime_type.as_deref())
        .unwrap_or("");
    let codecs = representation
        .codecs
        .as_deref()
        .or(set.codecs.as_deref())
        .unwrap_or("");
    set.content_type.as_deref() == Some("text")
        || mime.starts_with("text/")
        || mime.contains("ttml")
        || codecs.contains("stpp")
        || codecs.contains("wvtt")
}

fn best_text_representation(set: &AdaptationSet) -> Option<&Representation> {
    let mut best: Option<&Representation> = None;
    for representation in &set.representations {
        if !is_text_track(set, representation) {
            continue;
        }
        let bandwidth = representation.bandwidth.unwrap_or(0);
        match best {
            Some(current) if current.bandwidth.unwrap_or(0) >= bandwidth => {}
            _ => best = Some(representation),
        }
    }
    best
}

fn subtitle_track_key(
    set: &AdaptationSet,
    selected: &SelectedRepresentation,
    position: usize,
) -> String {
    if let Some(id) = &set.id {
        format!("id:{id}")
    } else if let Some(lang) = &selected.lang {
        format!("lang:{lang}")
    } else {
        format!("position:{position}")
    }
}

fn media_category(set: &AdaptationSet, representation: &Representation) -> Option<u8> {
    let mime = representation
        .mime_type
        .as_deref()
        .or(set.mime_type.as_deref())
        .unwrap_or("");
    let content = set.content_type.as_deref().unwrap_or("");
    if mime.starts_with("video/") || content == "video" {
        return Some(0);
    }
    if mime.starts_with("audio/") || content == "audio" {
        return Some(1);
    }
    if mime.starts_with("text/")
        || mime.starts_with("image/")
        || mime.starts_with("application/")
        || matches!(content, "text" | "image")
    {
        return None;
    }
    Some(2)
}

fn glob_set(patterns: &[String]) -> Result<GlobSet> {
    let mut builder = GlobSetBuilder::new();
    for pattern in patterns {
        let glob = Glob::new(pattern)
            .map_err(|error| Error::Config(format!("invalid glob {pattern}: {error}")))?;
        builder.add(glob);
    }
    builder
        .build()
        .map_err(|error| Error::Config(format!("invalid glob set: {error}")))
}

fn matches_any(set: &GlobSet, adaptation: &AdaptationSet, representation: &Representation) -> bool {
    if set.is_empty() {
        return false;
    }
    let mut candidates = vec![representation.id.clone()];
    if let Some(id) = &adaptation.id {
        candidates.push(id.clone());
    }
    for mime in [&representation.mime_type, &adaptation.mime_type]
        .into_iter()
        .flatten()
    {
        candidates.push(mime.clone());
    }
    for codecs in [&representation.codecs, &adaptation.codecs]
        .into_iter()
        .flatten()
    {
        candidates.push(codecs.clone());
    }
    for lang in [&representation.lang, &adaptation.lang]
        .into_iter()
        .flatten()
    {
        candidates.push(lang.clone());
    }
    let width = representation.width.or(adaptation.width);
    let height = representation.height.or(adaptation.height);
    if let (Some(width), Some(height)) = (width, height) {
        candidates.push(format!("{width}x{height}"));
    }
    if let Some(bandwidth) = representation.bandwidth {
        candidates.push(bandwidth.to_string());
    }
    if let Some(content) = &adaptation.content_type {
        candidates.push(content.clone());
    }
    candidates.iter().any(|candidate| set.is_match(candidate))
}

fn expand_template(
    template: &str,
    representation_id: &str,
    bandwidth: Option<u64>,
    number: u64,
    time: u64,
) -> Result<String> {
    let mut output = String::new();
    let mut rest = template;
    while let Some(start) = rest.find('$') {
        push_template_output(&mut output, &rest[..start])?;
        let after = &rest[start + 1..];
        if let Some(after) = after.strip_prefix('$') {
            push_template_output(&mut output, "$")?;
            rest = after;
            continue;
        }
        let Some(end) = after.find('$') else {
            return Err(Error::Backend(format!(
                "unterminated DASH template placeholder: {template}"
            )));
        };
        let value = format_placeholder(&after[..end], representation_id, bandwidth, number, time)?;
        push_template_output(&mut output, &value)?;
        rest = &after[end + 1..];
    }
    push_template_output(&mut output, rest)?;
    Ok(output)
}

fn push_template_output(output: &mut String, value: &str) -> Result<()> {
    output.push_str(value);
    if output.len() > MAX_TEMPLATE_OUTPUT_BYTES {
        return Err(Error::Backend(format!(
            "expanded DASH template is too large (limit {MAX_TEMPLATE_OUTPUT_BYTES} bytes)"
        )));
    }
    Ok(())
}

fn format_placeholder(
    token: &str,
    representation_id: &str,
    bandwidth: Option<u64>,
    number: u64,
    time: u64,
) -> Result<String> {
    let (name, format) = match token.split_once('%') {
        Some((name, format)) => (name, Some(format)),
        None => (token, None),
    };
    match name {
        "RepresentationID" => {
            if format.is_some() {
                return Err(Error::Backend(
                    "$RepresentationID$ does not support a format specifier".to_string(),
                ));
            }
            Ok(representation_id.to_string())
        }
        "Bandwidth" => {
            if format.is_some() {
                return Err(Error::Backend(
                    "$Bandwidth$ does not support a format specifier".to_string(),
                ));
            }
            bandwidth
                .map(|value| value.to_string())
                .ok_or_else(|| Error::Backend("$Bandwidth$ used without bandwidth".to_string()))
        }
        "Number" => format_number(number, format),
        "Time" => format_number(time, format),
        other => Err(Error::Backend(format!(
            "unsupported DASH template placeholder: ${other}$"
        ))),
    }
}

fn format_number(value: u64, format: Option<&str>) -> Result<String> {
    let Some(format) = format else {
        return Ok(value.to_string());
    };
    let Some(width) = format.strip_suffix('d') else {
        return Err(Error::Backend(format!(
            "unsupported DASH number format: %{format}"
        )));
    };
    if width.is_empty() {
        return Ok(value.to_string());
    }
    let Some(width) = width.strip_prefix('0') else {
        return Err(Error::Backend(format!(
            "unsupported DASH number format: %{format}"
        )));
    };
    let width = width
        .parse::<usize>()
        .map_err(|_| Error::Backend(format!("unsupported DASH number format: %{format}")))?;
    if width > 20 {
        return Err(Error::Backend(format!(
            "DASH number format width is too large: %{format}"
        )));
    }
    Ok(format!("{value:0width$}"))
}

fn parse_utc_timestamp(value: &str) -> Result<f64> {
    let value = value.trim();
    let (date, time) = value
        .split_once('T')
        .ok_or_else(|| Error::Backend(format!("invalid DASH date-time (missing T): {value}")))?;
    let mut date_parts = date.split('-');
    let year = date_parts
        .next()
        .ok_or_else(|| Error::Backend(format!("invalid DASH date-time: {value}")))?
        .parse::<i64>()
        .map_err(|_| Error::Backend(format!("invalid DASH date-time: {value}")))?;
    let month = date_parts
        .next()
        .ok_or_else(|| Error::Backend(format!("invalid DASH date-time: {value}")))?
        .parse::<u32>()
        .map_err(|_| Error::Backend(format!("invalid DASH date-time: {value}")))?;
    let day = date_parts
        .next()
        .ok_or_else(|| Error::Backend(format!("invalid DASH date-time: {value}")))?
        .parse::<u32>()
        .map_err(|_| Error::Backend(format!("invalid DASH date-time: {value}")))?;
    if date_parts.next().is_some() {
        return Err(Error::Backend(format!("invalid DASH date-time: {value}")));
    }

    let (time, offset_seconds) =
        if let Some(time) = time.strip_suffix('Z').or_else(|| time.strip_suffix('z')) {
            (time, 0_i64)
        } else if let Some(index) = time.rfind(['+', '-']) {
            let (time, offset) = time.split_at(index);
            let sign = if offset.starts_with('-') { -1 } else { 1 };
            let mut offset_parts = offset[1..].split(':');
            let hours = offset_parts
                .next()
                .ok_or_else(|| Error::Backend(format!("invalid DASH timezone: {value}")))?
                .parse::<i64>()
                .map_err(|_| Error::Backend(format!("invalid DASH timezone: {value}")))?;
            let minutes = offset_parts
                .next()
                .ok_or_else(|| Error::Backend(format!("invalid DASH timezone: {value}")))?
                .parse::<i64>()
                .map_err(|_| Error::Backend(format!("invalid DASH timezone: {value}")))?;
            if offset_parts.next().is_some() || hours > 23 || minutes > 59 {
                return Err(Error::Backend(format!("invalid DASH timezone: {value}")));
            }
            (time, sign * (hours * 3600 + minutes * 60))
        } else {
            (time, 0)
        };

    let mut time_parts = time.split(':');
    let hour = time_parts
        .next()
        .ok_or_else(|| Error::Backend(format!("invalid DASH time: {value}")))?
        .parse::<u32>()
        .map_err(|_| Error::Backend(format!("invalid DASH time: {value}")))?;
    let minute = time_parts
        .next()
        .ok_or_else(|| Error::Backend(format!("invalid DASH time: {value}")))?
        .parse::<u32>()
        .map_err(|_| Error::Backend(format!("invalid DASH time: {value}")))?;
    let seconds = time_parts
        .next()
        .ok_or_else(|| Error::Backend(format!("invalid DASH time: {value}")))?
        .parse::<f64>()
        .map_err(|_| Error::Backend(format!("invalid DASH time: {value}")))?;
    if time_parts.next().is_some()
        || !(1..=12).contains(&month)
        || !(1..=31).contains(&day)
        || hour > 23
        || minute > 59
        || !seconds.is_finite()
        || !(0.0..60.0).contains(&seconds)
    {
        return Err(Error::Backend(format!("invalid DASH date-time: {value}")));
    }
    let days = days_from_civil(year, month, day);
    Ok(
        days as f64 * 86_400.0 + hour as f64 * 3_600.0 + minute as f64 * 60.0 + seconds
            - offset_seconds as f64,
    )
}

fn days_from_civil(year: i64, month: u32, day: u32) -> i64 {
    let year = if month <= 2 { year - 1 } else { year };
    let era = if year >= 0 { year } else { year - 399 } / 400;
    let year_of_era = year - era * 400;
    let month_prime = if month > 2 {
        month as i64 - 3
    } else {
        month as i64 + 9
    };
    let day_of_year = (153 * month_prime + 2) / 5 + day as i64 - 1;
    let day_of_era = year_of_era * 365 + year_of_era / 4 - year_of_era / 100 + day_of_year;
    era * 146_097 + day_of_era - 719_468
}

/// Parses `availabilityTimeOffset` (`xs:double` seconds or `INF`).
fn parse_availability_time_offset(value: &str) -> Result<f64> {
    let value = value.trim();
    if value.eq_ignore_ascii_case("INF") {
        return Ok(f64::INFINITY);
    }
    match value.parse::<f64>() {
        Ok(seconds) if seconds.is_finite() && seconds >= 0.0 => Ok(seconds),
        _ => Err(Error::Backend(format!(
            "invalid DASH availabilityTimeOffset: {value}"
        ))),
    }
}

fn parse_iso_duration(value: &str) -> Result<f64> {
    let value = value.trim();
    let Some(rest) = value.strip_prefix('P') else {
        return Err(Error::Backend(format!(
            "invalid ISO 8601 duration: {value}"
        )));
    };
    let mut seconds = 0.0;
    let mut number = String::new();
    let mut in_time = false;
    for character in rest.chars() {
        match character {
            'T' => {
                if !number.is_empty() {
                    return Err(Error::Backend(format!(
                        "invalid ISO 8601 duration: {value}"
                    )));
                }
                in_time = true;
            }
            '0'..='9' | '.' => number.push(character),
            'D' if !in_time => {
                seconds += parse_duration_number(&number, value)? * 86_400.0;
                number.clear();
            }
            'H' if in_time => {
                seconds += parse_duration_number(&number, value)? * 3_600.0;
                number.clear();
            }
            'M' if in_time => {
                seconds += parse_duration_number(&number, value)? * 60.0;
                number.clear();
            }
            'S' if in_time => {
                seconds += parse_duration_number(&number, value)?;
                number.clear();
            }
            _ => {
                return Err(Error::Backend(format!(
                    "unsupported ISO 8601 duration: {value}"
                )));
            }
        }
    }
    if !number.is_empty() || !seconds.is_finite() || seconds < 0.0 {
        return Err(Error::Backend(format!(
            "invalid ISO 8601 duration: {value}"
        )));
    }
    Ok(seconds)
}

fn parse_duration_number(number: &str, original: &str) -> Result<f64> {
    if number.is_empty() {
        return Err(Error::Backend(format!(
            "invalid ISO 8601 duration: {original}"
        )));
    }
    number
        .parse::<f64>()
        .map_err(|_| Error::Backend(format!("invalid ISO 8601 duration: {original}")))
}

fn parse_adaptation_set(
    set_node: &Node,
    period_base: &Url,
    period_has_base: bool,
) -> Result<AdaptationSet> {
    if set_node.attributes.contains_key("href") {
        return Err(Error::Backend(
            "DASH xlink:href is not supported".to_string(),
        ));
    }
    if set_node.child("ContentProtection").is_some() {
        return Err(Error::Backend(
            "DASH ContentProtection (DRM) is not supported".to_string(),
        ));
    }
    let set_base = resolve_base(period_base, set_node)?;
    let set_has_base = period_has_base || set_node.child("BaseURL").is_some();
    let template = parse_template(set_node)?;
    let list = parse_segment_list(set_node)?;
    let segment_base = parse_segment_base(set_node)?;

    let mut representations = Vec::new();
    for rep_node in set_node.children("Representation") {
        if rep_node.attributes.contains_key("href") {
            return Err(Error::Backend(
                "DASH xlink:href is not supported".to_string(),
            ));
        }
        if rep_node.child("ContentProtection").is_some() {
            return Err(Error::Backend(
                "DASH ContentProtection (DRM) is not supported".to_string(),
            ));
        }
        let id = rep_node.attr("id").ok_or_else(|| {
            Error::Backend("DASH Representation is missing required id".to_string())
        })?;
        let rep_base = resolve_base(&set_base, rep_node)?;
        let rep_segment_base = parse_segment_base(rep_node)?;
        representations.push(Representation {
            id: id.to_string(),
            bandwidth: parse_u64_attr(rep_node, "bandwidth")?,
            mime_type: rep_node.attr("mimeType").map(str::to_string),
            codecs: rep_node.attr("codecs").map(str::to_string),
            lang: rep_node.attr("lang").map(str::to_string),
            width: parse_u64_attr(rep_node, "width")?,
            height: parse_u64_attr(rep_node, "height")?,
            base_url: rep_base,
            has_base: set_has_base || rep_node.child("BaseURL").is_some(),
            availability_time_offset: rep_node
                .attr("availabilityTimeOffset")
                .map(parse_availability_time_offset)
                .transpose()?,
            template: parse_template(rep_node)?,
            list: parse_segment_list(rep_node)?,
            segment_base: merge_segment_base(segment_base.as_ref(), rep_segment_base.as_ref()),
        });
    }
    Ok(AdaptationSet {
        id: set_node.attr("id").map(str::to_string),
        content_type: set_node.attr("contentType").map(str::to_string),
        mime_type: set_node.attr("mimeType").map(str::to_string),
        codecs: set_node.attr("codecs").map(str::to_string),
        lang: set_node.attr("lang").map(str::to_string),
        width: parse_u64_attr(set_node, "width")?,
        height: parse_u64_attr(set_node, "height")?,
        availability_time_offset: set_node
            .attr("availabilityTimeOffset")
            .map(parse_availability_time_offset)
            .transpose()?,
        template,
        list,
        representations,
    })
}

fn parse_segment_base(node: &Node) -> Result<Option<SegmentBase>> {
    let Some(base) = node.child("SegmentBase") else {
        return Ok(None);
    };
    if base.attributes.contains_key("href") {
        return Err(Error::Backend(
            "DASH xlink:href is not supported".to_string(),
        ));
    }
    let index_range = base.attr("indexRange").map(parse_byte_range).transpose()?;
    let initialization_range = base
        .child("Initialization")
        .and_then(|initialization| initialization.attr("range"))
        .map(parse_byte_range)
        .transpose()?;
    Ok(Some(SegmentBase {
        index_range,
        initialization_range,
    }))
}

fn merge_segment_base(
    set: Option<&SegmentBase>,
    representation: Option<&SegmentBase>,
) -> Option<SegmentBase> {
    match (set, representation) {
        (None, None) => None,
        (Some(set), None) => Some(set.clone()),
        (None, Some(representation)) => Some(representation.clone()),
        (Some(set), Some(representation)) => Some(SegmentBase {
            index_range: representation.index_range.or(set.index_range),
            initialization_range: representation
                .initialization_range
                .or(set.initialization_range),
        }),
    }
}

fn parse_template(node: &Node) -> Result<Option<Template>> {
    let Some(template) = node.child("SegmentTemplate") else {
        return Ok(None);
    };
    if template.attributes.contains_key("href") {
        return Err(Error::Backend(
            "DASH xlink:href is not supported".to_string(),
        ));
    }
    let attributes = template.attributes.clone();
    let has_timeline = template.child("SegmentTimeline").is_some();
    let timeline = match template.child("SegmentTimeline") {
        Some(timeline) => timeline
            .children("S")
            .map(|entry| {
                let d = entry
                    .attr("d")
                    .ok_or_else(|| Error::Backend("SegmentTimeline S is missing d".to_string()))
                    .and_then(|value| parse_u64(value, "SegmentTimeline d"))?;
                let t = entry
                    .attr("t")
                    .map(|value| parse_u64(value, "SegmentTimeline t"))
                    .transpose()?;
                let r = entry
                    .attr("r")
                    .map(|value| value.trim().parse::<i64>())
                    .transpose()
                    .map_err(|_| Error::Backend("invalid SegmentTimeline r".to_string()))?
                    .unwrap_or(0);
                if r < 0 {
                    return Err(Error::Backend(
                        "negative SegmentTimeline repeat counts are not supported".to_string(),
                    ));
                }
                Ok(TimelineEntry { t, d, r: r as u64 })
            })
            .collect::<Result<Vec<_>>>()?,
        None => Vec::new(),
    };
    Ok(Some(Template {
        attributes,
        has_timeline,
        timeline,
    }))
}

fn parse_segment_list(node: &Node) -> Result<Option<SegmentList>> {
    let Some(list) = node.child("SegmentList") else {
        return Ok(None);
    };
    if list.attributes.contains_key("href") {
        return Err(Error::Backend(
            "DASH xlink:href is not supported".to_string(),
        ));
    }
    let initialization = list.child("Initialization").map(|init| {
        if init.attributes.contains_key("href") {
            return Err(Error::Backend(
                "DASH xlink:href is not supported".to_string(),
            ));
        }
        Ok((
            init.attr("sourceURL").map(str::to_string),
            init.attr("range").map(str::to_string),
        ))
    });
    let initialization = initialization.transpose()?;
    let urls = list
        .children("SegmentURL")
        .map(|url| {
            if url.attributes.contains_key("href") {
                return Err(Error::Backend(
                    "DASH xlink:href is not supported".to_string(),
                ));
            }
            Ok((
                url.attr("media").map(str::to_string),
                url.attr("mediaRange").map(str::to_string),
            ))
        })
        .collect::<Result<Vec<_>>>()?;
    Ok(Some(SegmentList {
        initialization,
        urls,
    }))
}

pub(crate) fn parse_xml(text: &str) -> Result<Node> {
    parse_xml_limited(text, MAX_XML_DEPTH, MAX_XML_NODES)
}

fn parse_xml_limited(text: &str, max_depth: usize, max_nodes: usize) -> Result<Node> {
    let mut reader = Reader::from_str(text);
    reader.config_mut().trim_text(true);
    let mut stack: Vec<Node> = Vec::new();
    let mut root: Option<Node> = None;
    let mut nodes = 0_usize;
    loop {
        match reader.read_event() {
            Ok(Event::Start(start)) => {
                nodes += 1;
                if nodes > max_nodes {
                    return Err(Error::Backend(format!(
                        "DASH manifest contains too many elements (limit {max_nodes})"
                    )));
                }
                stack.push(node_from_start(&start)?);
                if stack.len() > max_depth {
                    return Err(Error::Backend(format!(
                        "DASH manifest XML nesting is too deep (limit {max_depth})"
                    )));
                }
            }
            Ok(Event::Empty(start)) => {
                nodes += 1;
                if nodes > max_nodes {
                    return Err(Error::Backend(format!(
                        "DASH manifest contains too many elements (limit {max_nodes})"
                    )));
                }
                if stack.len() + 1 > max_depth {
                    return Err(Error::Backend(format!(
                        "DASH manifest XML nesting is too deep (limit {max_depth})"
                    )));
                }
                let node = node_from_start(&start)?;
                attach_node(&mut stack, &mut root, node)?;
            }
            Ok(Event::End(_)) => {
                let Some(node) = stack.pop() else {
                    return Err(Error::Backend(
                        "invalid DASH manifest: unmatched closing tag".to_string(),
                    ));
                };
                attach_node(&mut stack, &mut root, node)?;
            }
            Ok(Event::Text(text)) => {
                if let Some(parent) = stack.last_mut() {
                    parent
                        .text
                        .push_str(&text.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Ok(Event::CData(data)) => {
                if let Some(parent) = stack.last_mut() {
                    parent
                        .text
                        .push_str(&data.xml_content(XmlVersion::Implicit1_0));
                }
            }
            Ok(Event::GeneralRef(reference)) => {
                if let Some(parent) = stack.last_mut() {
                    parent
                        .text
                        .push_str(&resolve_reference(reference.as_ref())?);
                }
            }
            Ok(Event::DocType(_)) => {
                return Err(Error::Backend(
                    "DASH manifests with a DOCTYPE are not supported".to_string(),
                ));
            }
            Ok(Event::Eof) => break,
            Ok(_) => {}
            Err(error) => {
                return Err(Error::Backend(format!(
                    "invalid DASH manifest XML: {error}"
                )));
            }
        }
    }
    if !stack.is_empty() {
        return Err(Error::Backend(
            "invalid DASH manifest: unclosed element".to_string(),
        ));
    }
    root.ok_or_else(|| Error::Backend("DASH manifest is empty".to_string()))
}

fn node_from_start(start: &quick_xml::events::BytesStart<'_>) -> Result<Node> {
    let name = local_name(start.name().as_ref());
    let mut attributes = BTreeMap::new();
    for attribute in start.attributes() {
        let attribute = attribute
            .map_err(|error| Error::Backend(format!("invalid DASH manifest attribute: {error}")))?;
        let key = local_name(attribute.key.as_ref());
        let value = attribute
            .normalized_value(XmlVersion::Implicit1_0)
            .map_err(|error| {
                Error::Backend(format!("invalid DASH manifest attribute value: {error}"))
            })?
            .into_owned();
        attributes.insert(key, value);
    }
    Ok(Node {
        name,
        attributes,
        children: Vec::new(),
        text: String::new(),
    })
}

fn local_name(name: &str) -> String {
    let local = name.rsplit(':').next().unwrap_or(name);
    local.to_string()
}

fn attach_node(stack: &mut [Node], root: &mut Option<Node>, node: Node) -> Result<()> {
    if let Some(parent) = stack.last_mut() {
        parent.children.push(node);
    } else if root.is_none() {
        *root = Some(node);
    } else {
        return Err(Error::Backend(
            "DASH manifest contains multiple root elements".to_string(),
        ));
    }
    Ok(())
}

fn resolve_reference(reference: &str) -> Result<String> {
    match reference {
        "amp" => Ok("&".to_string()),
        "lt" => Ok("<".to_string()),
        "gt" => Ok(">".to_string()),
        "quot" => Ok("\"".to_string()),
        "apos" => Ok("'".to_string()),
        _ => {
            let code = reference
                .strip_prefix("#x")
                .or_else(|| reference.strip_prefix("#X"))
                .and_then(|hex| u32::from_str_radix(hex, 16).ok())
                .or_else(|| {
                    reference
                        .strip_prefix('#')
                        .and_then(|decimal| decimal.parse::<u32>().ok())
                })
                .and_then(char::from_u32)
                .ok_or_else(|| {
                    Error::Backend(format!("unsupported DASH manifest entity: &{reference};"))
                })?;
            Ok(code.to_string())
        }
    }
}

impl Node {
    fn attr(&self, name: &str) -> Option<&str> {
        self.attributes.get(name).map(String::as_str)
    }

    fn child(&self, name: &str) -> Option<&Node> {
        self.children.iter().find(|child| child.name == name)
    }

    fn children<'a>(&'a self, name: &'a str) -> impl Iterator<Item = &'a Node> + 'a {
        self.children.iter().filter(move |child| child.name == name)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn base() -> Url {
        Url::parse("https://example.com/media/manifest.mpd").unwrap()
    }

    fn template_manifest() -> &'static str {
        r#"<?xml version="1.0" encoding="UTF-8"?>
<MPD xmlns="urn:mpeg:dash:schema:mpd:2011" type="static"
     mediaPresentationDuration="PT20S">
  <Period>
    <AdaptationSet id="video" mimeType="video/mp4" contentType="video">
      <SegmentTemplate timescale="1000" duration="4000" startNumber="1"
          initialization="init-$RepresentationID$.mp4"
          media="seg-$Number%05d$.m4s"/>
      <Representation id="720p" bandwidth="800000" width="1280" height="720" codecs="avc1.4d401f"/>
      <Representation id="1080p" bandwidth="2400000" width="1920" height="1080" codecs="avc1.640028"/>
    </AdaptationSet>
    <AdaptationSet id="audio" mimeType="audio/mp4" contentType="audio" lang="en">
      <SegmentTemplate timescale="1000" duration="4000"
          initialization="audio/init.mp4" media="audio/seg-$Number$.m4s"/>
      <Representation id="audio" bandwidth="128000" codecs="mp4a.40.2"/>
    </AdaptationSet>
  </Period>
</MPD>
"#
    }

    #[test]
    fn selects_the_highest_bandwidth_video_and_expands_templates() {
        let manifest = DashManifest::parse(&base(), template_manifest()).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        assert_eq!(selected.id, "1080p");
        assert_eq!(selected.extension, "mp4");
        assert_eq!(
            selected.initialization.unwrap().url.as_str(),
            "https://example.com/media/init-1080p.mp4"
        );
        assert_eq!(selected.segments.len(), 5);
        assert_eq!(
            selected.segments[0].url.as_str(),
            "https://example.com/media/seg-00001.m4s"
        );
        assert_eq!(
            selected.segments[4].url.as_str(),
            "https://example.com/media/seg-00005.m4s"
        );
    }

    #[test]
    fn selects_a_matching_representation() {
        let manifest = DashManifest::parse(&base(), template_manifest()).unwrap();
        let selected = manifest.select(&["*720*".to_string()], &[]).unwrap();
        assert_eq!(selected.id, "720p");
        let selected = manifest
            .select(&[], &["*avc1.640028*".to_string()])
            .unwrap();
        assert_eq!(selected.id, "720p");
    }

    #[test]
    fn selects_audio_representations_separately() {
        let manifest = DashManifest::parse(&base(), template_manifest()).unwrap();
        assert!(manifest.has_audio());
        let audio = manifest.select_audio(&[], &[]).unwrap().unwrap();
        assert_eq!(audio.id, "audio");
        assert_eq!(audio.mime_type.as_deref(), Some("audio/mp4"));
        assert_eq!(audio.lang.as_deref(), Some("en"));
        assert_eq!(
            audio.initialization.unwrap().url.as_str(),
            "https://example.com/media/audio/init.mp4"
        );
        assert_eq!(audio.segments.len(), 5);
        let audio = manifest
            .select_audio(&["*en*".to_string()], &[])
            .unwrap()
            .unwrap();
        assert_eq!(audio.lang.as_deref(), Some("en"));
        assert!(manifest.select_audio(&["*fr*".to_string()], &[]).is_err());
    }

    #[test]
    fn manifests_without_audio_report_no_audio_rendition() {
        let text = r#"<MPD type="static"><Period>
          <AdaptationSet mimeType="video/mp4" contentType="video">
            <Representation id="v" bandwidth="1">
              <SegmentTemplate media="s-$Number$.m4s" initialization="init.mp4"
                  timescale="1000" duration="4000" endNumber="1"/>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        assert!(!manifest.has_audio());
        assert!(manifest.select_audio(&[], &[]).unwrap().is_none());
    }

    #[test]
    fn parses_a_segment_timeline_with_time_templates() {
        let text = r#"<MPD type="static"><Period>
          <AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <SegmentTemplate media="t$Time$.m4s" initialization="init.mp4" timescale="1000">
                <SegmentTimeline>
                  <S t="0" d="4000" r="1"/>
                  <S d="2000"/>
                </SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        let urls: Vec<&str> = selected
            .segments
            .iter()
            .map(|segment| segment.url.as_str())
            .collect();
        assert_eq!(
            urls,
            vec![
                "https://example.com/media/t0.m4s",
                "https://example.com/media/t4000.m4s",
                "https://example.com/media/t8000.m4s"
            ]
        );
    }

    #[test]
    fn uses_end_number_without_a_total_duration() {
        let text = r#"<MPD type="static"><Period><AdaptationSet mimeType="video/mp4">
          <Representation id="v" bandwidth="1">
            <SegmentTemplate media="s-$Number$.m4s" initialization="init.mp4"
                timescale="1000" duration="4000" startNumber="3" endNumber="5"/>
          </Representation>
        </AdaptationSet></Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        assert_eq!(selected.segments.len(), 3);
        assert_eq!(
            selected.segments[0].url.as_str(),
            "https://example.com/media/s-3.m4s"
        );
        assert_eq!(
            selected.segments[2].url.as_str(),
            "https://example.com/media/s-5.m4s"
        );
    }

    #[test]
    fn selects_period_parts_for_static_multi_period_manifests() {
        let text = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="p1-$Number$.m4s" initialization="init.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="p2-$Number$.m4s" initialization="init.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000" r="1"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        assert_eq!(selected.parts.len(), 2);
        assert_eq!(selected.segments.len(), 4);
        assert_eq!(selected.parts[0].segments.len(), 2);
        assert_eq!(selected.parts[1].segments.len(), 2);
        assert!(selected.initialization.is_some());
        assert_eq!(
            selected.parts[0].initialization,
            selected.parts[1].initialization
        );
    }

    #[test]
    fn rejects_multi_period_manifests_over_the_global_segment_budget() {
        let text = r#"<MPD type="static">
          <Period id="p1" start="PT0S" duration="PT60000S">
            <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
              <SegmentTemplate media="p1-$Number$.m4s" initialization="init.mp4"
                  timescale="1" duration="1" startNumber="1"/>
            </Representation></AdaptationSet>
          </Period>
          <Period id="p2" start="PT60000S" duration="PT60000S">
            <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
              <SegmentTemplate media="p2-$Number$.m4s" initialization="init.mp4"
                  timescale="1" duration="1" startNumber="1"/>
            </Representation></AdaptationSet>
          </Period>
        </MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        assert!(manifest.select(&[], &[]).is_err());
    }

    #[test]
    fn selects_constant_duration_multi_period_parts() {
        let text = r#"<MPD type="static">
          <Period id="p1" start="PT0S" duration="PT4S">
            <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
              <SegmentTemplate media="p1-$Number$.m4s" initialization="init.mp4"
                  timescale="1000" duration="2000" startNumber="1"/>
            </Representation></AdaptationSet>
          </Period>
          <Period id="p2" start="PT4S" duration="PT4S">
            <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
              <SegmentTemplate media="p2-$Number$.m4s" initialization="init.mp4"
                  timescale="1000" duration="2000" startNumber="1"/>
            </Representation></AdaptationSet>
          </Period>
        </MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        assert_eq!(selected.parts.len(), 2);
        assert_eq!(selected.parts[0].segments.len(), 2);
        assert_eq!(selected.parts[1].segments.len(), 2);
        assert_eq!(selected.segments.len(), 4);
        assert_eq!(
            selected.parts[0].segments[1].url.as_str(),
            "https://example.com/media/p1-2.m4s"
        );
        assert_eq!(
            selected.parts[1].segments[1].url.as_str(),
            "https://example.com/media/p2-2.m4s"
        );
    }

    #[test]
    fn rejects_multi_period_manifests_with_incompatible_segments() {
        let different_init = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="p1-$Number$.m4s" initialization="a.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="p2-$Number$.m4s" initialization="b.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), different_init).unwrap();
        assert!(manifest.select(&[], &[]).is_err());

        let different_codecs = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1" codecs="avc1">
            <SegmentTemplate media="p1-$Number$.m4s" timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1" codecs="hev1">
            <SegmentTemplate media="p2-$Number$.m4s" timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), different_codecs).unwrap();
        assert!(manifest.select(&[], &[]).is_err());
    }

    #[test]
    fn selects_incompatible_static_periods_for_remuxing() {
        let text = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="p1-$Number$.m4s" initialization="a.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="p2-$Number$.m4s" initialization="b.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        assert!(manifest.select(&[], &[]).is_err());
        assert!(manifest.select_with_remux(&[], &[], false).is_err());

        let outcome = manifest.select_with_remux(&[], &[], true).unwrap();
        assert!(outcome.requires_remux);
        let selected = outcome.representation;
        assert_eq!(selected.parts.len(), 2);
        assert_eq!(selected.segments.len(), 2);
        assert!(selected.initialization.is_none());
        assert_eq!(
            selected.parts[0]
                .initialization
                .as_ref()
                .unwrap()
                .url
                .as_str(),
            "https://example.com/media/a.mp4"
        );
        assert_eq!(
            selected.parts[1]
                .initialization
                .as_ref()
                .unwrap()
                .url
                .as_str(),
            "https://example.com/media/b.mp4"
        );
        assert_eq!(
            selected.parts[1].segments[0].url.as_str(),
            "https://example.com/media/p2-1.m4s"
        );
    }

    #[test]
    fn selects_compatible_static_periods_without_remuxing() {
        let text = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="p1-$Number$.m4s" initialization="init.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="p2-$Number$.m4s" initialization="init.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let outcome = manifest.select_with_remux(&[], &[], true).unwrap();
        assert!(!outcome.requires_remux);
        assert!(outcome.representation.initialization.is_some());
        assert_eq!(outcome.representation.parts.len(), 2);
    }

    #[test]
    fn selects_incompatible_audio_periods_for_remuxing() {
        let text = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="v-$Number$.m4s" initialization="v.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
          <AdaptationSet mimeType="audio/mp4"><Representation id="a" bandwidth="1">
            <SegmentTemplate media="a1-$Number$.m4s" initialization="a1.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="v-$Number$.m4s" initialization="v.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
          <AdaptationSet mimeType="audio/mp4"><Representation id="a" bandwidth="1">
            <SegmentTemplate media="a2-$Number$.m4s" initialization="a2.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        assert!(manifest.select_audio(&[], &[]).is_err());
        assert!(manifest.select_audio_with_remux(&[], &[], false).is_err());

        let audio = manifest
            .select_audio_with_remux(&[], &[], true)
            .unwrap()
            .unwrap();
        assert!(audio.requires_remux);
        assert_eq!(audio.representation.parts.len(), 2);
        assert_eq!(
            audio.representation.parts[1]
                .initialization
                .as_ref()
                .unwrap()
                .url
                .as_str(),
            "https://example.com/media/a2.mp4"
        );

        let video = manifest.select_with_remux(&[], &[], true).unwrap();
        assert!(!video.requires_remux);
    }

    #[test]
    fn selects_subtitle_tracks_across_static_periods() {
        let text = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="v-$Number$.m4s" initialization="v.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
          <AdaptationSet id="sub-en" contentType="text" mimeType="text/vtt" lang="en">
            <Representation id="en" bandwidth="1">
              <SegmentTemplate media="p1-en-$Number$.vtt" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
          <AdaptationSet id="sub-fr" contentType="text" mimeType="text/vtt" lang="fr">
            <Representation id="fr" bandwidth="1">
              <SegmentTemplate media="p1-fr-$Number$.vtt" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="v-$Number$.m4s" initialization="v.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
          <AdaptationSet id="sub-en" contentType="text" mimeType="text/vtt" lang="en">
            <Representation id="en" bandwidth="1">
              <SegmentTemplate media="p2-en-$Number$.vtt" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
          <AdaptationSet id="sub-fr" contentType="text" mimeType="text/vtt" lang="fr">
            <Representation id="fr" bandwidth="1">
              <SegmentTemplate media="p2-fr-$Number$.vtt" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let tracks = manifest.select_subtitles().unwrap();
        assert_eq!(tracks.len(), 2);
        assert_eq!(tracks[0].label, "en");
        assert_eq!(tracks[0].lang.as_deref(), Some("en"));
        assert_eq!(tracks[0].extension, "vtt");
        assert_eq!(tracks[0].segments.len(), 2);
        assert_eq!(
            tracks[0].segments[0].url.as_str(),
            "https://example.com/media/p1-en-1.vtt"
        );
        assert_eq!(
            tracks[0].segments[1].url.as_str(),
            "https://example.com/media/p2-en-1.vtt"
        );
        assert_eq!(tracks[1].label, "fr");
        assert_eq!(
            tracks[1].segments[1].url.as_str(),
            "https://example.com/media/p2-fr-1.vtt"
        );
    }

    #[test]
    fn selects_subtitles_from_only_the_requested_period() {
        let text = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet id="sub-en" contentType="text" mimeType="text/vtt" lang="en">
            <Representation id="en" bandwidth="1">
              <SegmentTemplate media="p1-en-$Number$.vtt" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet id="sub-en" contentType="text" mimeType="text/vtt" lang="en">
            <Representation id="en" bandwidth="1">
              <SegmentTemplate media="p2-en-$Number$.vtt" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let tracks = manifest.select_subtitles_in_period(Some(1)).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].segments.len(), 1);
        assert_eq!(
            tracks[0].segments[0].url.as_str(),
            "https://example.com/media/p2-en-1.vtt"
        );
    }

    #[test]
    fn selects_thumbnails_from_only_the_requested_period() {
        let text = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet id="thumbs" contentType="image" mimeType="image/jpeg">
            <Representation id="t" bandwidth="1">
              <SegmentTemplate media="p1-thumb-$Number$.jpg" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet id="thumbs" contentType="image" mimeType="image/jpeg">
            <Representation id="t" bandwidth="1">
              <SegmentTemplate media="p2-thumb-$Number$.jpg" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let tracks = manifest.select_thumbnails_in_period(Some(1)).unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].segments.len(), 1);
        assert_eq!(
            tracks[0].segments[0].url.as_str(),
            "https://example.com/media/p2-thumb-1.jpg"
        );
    }

    #[test]
    fn selects_the_highest_bandwidth_subtitle_representation() {
        let text = r#"<MPD type="static"><Period>
          <AdaptationSet id="subs" contentType="text" mimeType="text/vtt" lang="en">
            <Representation id="low" bandwidth="1">
              <SegmentTemplate media="low-$Number$.vtt" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
            <Representation id="high" bandwidth="2">
              <SegmentTemplate media="high-$Number$.vtt" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let tracks = manifest.select_subtitles().unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(
            tracks[0].segments[0].url.as_str(),
            "https://example.com/media/high-1.vtt"
        );
    }

    #[test]
    fn rejects_incompatible_subtitle_formats_across_periods() {
        let text = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet id="subs" contentType="text" mimeType="text/vtt" lang="en">
            <Representation id="en" bandwidth="1">
              <SegmentTemplate media="p1-$Number$.vtt" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet id="subs" contentType="text" mimeType="application/ttml+xml" lang="en">
            <Representation id="en" bandwidth="1">
              <SegmentTemplate media="p2-$Number$.ttml" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        assert!(manifest.select_subtitles().is_err());
    }

    #[test]
    fn rejects_subtitle_selection_for_dynamic_manifests() {
        let text = r#"<MPD type="dynamic" minimumUpdatePeriod="PT1S"><Period>
          <AdaptationSet id="subs" contentType="text" mimeType="text/vtt" lang="en">
            <Representation id="en" bandwidth="1">
              <SegmentTemplate media="p1-$Time$.vtt" timescale="1000">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        assert!(manifest.select_subtitles().is_err());
    }

    #[test]
    fn selects_thumbnail_tracks_across_static_periods() {
        let text = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="v-$Number$.m4s" initialization="v.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
          <AdaptationSet id="thumbs" contentType="image" mimeType="image/jpeg">
            <Representation id="t" bandwidth="1">
              <SegmentTemplate media="p1-thumb-$Number$.jpg" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="v-$Number$.m4s" initialization="v.mp4"
                timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
          <AdaptationSet id="thumbs" contentType="image" mimeType="image/jpeg">
            <Representation id="t" bandwidth="1">
              <SegmentTemplate media="p2-thumb-$Number$.jpg" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let tracks = manifest.select_thumbnails().unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].label, "thumbs");
        assert_eq!(tracks[0].extension, "jpg");
        assert_eq!(tracks[0].segments.len(), 2);
        assert_eq!(
            tracks[0].segments[0].url.as_str(),
            "https://example.com/media/p1-thumb-1.jpg"
        );
        assert_eq!(
            tracks[0].segments[1].url.as_str(),
            "https://example.com/media/p2-thumb-1.jpg"
        );
    }

    #[test]
    fn selects_the_highest_bandwidth_thumbnail_representation() {
        let text = r#"<MPD type="static"><Period>
          <AdaptationSet id="thumbs" contentType="image" mimeType="image/webp">
            <Representation id="low" bandwidth="1">
              <SegmentTemplate media="low-$Number$.webp" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
            <Representation id="high" bandwidth="2">
              <SegmentTemplate media="high-$Number$.webp" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let tracks = manifest.select_thumbnails().unwrap();
        assert_eq!(tracks.len(), 1);
        assert_eq!(tracks[0].extension, "webp");
        assert_eq!(
            tracks[0].segments[0].url.as_str(),
            "https://example.com/media/high-1.webp"
        );
    }

    #[test]
    fn rejects_incompatible_thumbnail_formats_across_periods() {
        let text = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet id="thumbs" contentType="image" mimeType="image/jpeg">
            <Representation id="t" bandwidth="1">
              <SegmentTemplate media="p1-$Number$.jpg" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet id="thumbs" contentType="image" mimeType="image/png">
            <Representation id="t" bandwidth="1">
              <SegmentTemplate media="p2-$Number$.png" timescale="1000" startNumber="1">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        assert!(manifest.select_thumbnails().is_err());
    }

    #[test]
    fn rejects_thumbnail_selection_for_dynamic_manifests() {
        let text = r#"<MPD type="dynamic" minimumUpdatePeriod="PT1S"><Period>
          <AdaptationSet id="thumbs" contentType="image" mimeType="image/jpeg">
            <Representation id="t" bandwidth="1">
              <SegmentTemplate media="thumb-$Time$.jpg" timescale="1000">
                <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        assert!(manifest.select_thumbnails().is_err());
    }

    #[test]
    fn rejects_dynamic_multi_period_manifests() {
        let text = r#"<MPD type="dynamic"><Period/><Period/></MPD>"#;
        assert!(DashManifest::parse(&base(), text).is_err());
    }

    #[test]
    fn selects_periods_of_a_dynamic_multi_period_manifest() {
        let text = r#"<MPD type="dynamic" minimumUpdatePeriod="PT1S">
          <Period id="p1" start="PT0S">
            <AdaptationSet mimeType="video/mp4">
              <SegmentTemplate media="p1-$Time$.m4s" initialization="init.mp4" timescale="1">
                <SegmentTimeline><S t="0" d="2" r="1"/></SegmentTimeline>
              </SegmentTemplate>
              <Representation id="v1" bandwidth="1"/>
            </AdaptationSet>
          </Period>
          <Period id="p2" start="PT4S">
            <AdaptationSet mimeType="video/mp4">
              <SegmentTemplate media="p2-$Time$.m4s" initialization="init.mp4" timescale="1">
                <SegmentTimeline><S t="4" d="2" r="1"/></SegmentTimeline>
              </SegmentTemplate>
              <Representation id="v2" bandwidth="1"/>
            </AdaptationSet>
          </Period>
        </MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        assert_eq!(manifest.period_count(), 2);
        assert_eq!(manifest.period_key(0).unwrap().id.as_deref(), Some("p1"));
        assert_ne!(manifest.period_key(0), manifest.period_key(1));

        let selected = manifest.select(&[], &[]).unwrap();
        assert_eq!(selected.id, "v2");
        let first = manifest.select_in_period(0, None, &[], &[], None).unwrap();
        assert_eq!(first.id, "v1");
        assert_eq!(
            manifest
                .select_representation_in_period(1, "v2")
                .unwrap()
                .id,
            "v2"
        );
        assert!(manifest.select_representation_in_period(1, "v1").is_err());
    }

    #[test]
    fn resolves_period_selectors_by_id_or_one_based_index() {
        let text = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="p1-$Number$.m4s" timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="p2-$Number$.m4s" timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        assert_eq!(manifest.period_index("p1").unwrap(), 0);
        assert_eq!(manifest.period_index("p2").unwrap(), 1);
        assert_eq!(manifest.period_index("1").unwrap(), 0);
        assert_eq!(manifest.period_index("2").unwrap(), 1);
        assert!(manifest.period_index("p3").is_err());
        assert!(manifest.period_index("0").is_err());
        assert!(manifest.period_index("3").is_err());
        assert!(manifest.period_index("").is_err());
        assert!(manifest.period_index("  ").is_err());

        let selected = manifest
            .select_in_period(manifest.period_index("p2").unwrap(), None, &[], &[], None)
            .unwrap();
        assert_eq!(
            selected.segments[0].url.as_str(),
            "https://example.com/media/p2-1.m4s"
        );
    }

    #[test]
    fn period_ids_take_precedence_over_numeric_indexes() {
        let text = r#"<MPD type="static"><Period id="2">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="first-$Number$.m4s" timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet mimeType="video/mp4"><Representation id="v" bandwidth="1">
            <SegmentTemplate media="second-$Number$.m4s" timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        assert_eq!(manifest.period_index("2").unwrap(), 0);
        assert_eq!(manifest.period_index("1").unwrap(), 0);
        let selected = manifest
            .select_in_period(manifest.period_index("2").unwrap(), None, &[], &[], None)
            .unwrap();
        assert_eq!(
            selected.segments[0].url.as_str(),
            "https://example.com/media/first-1.m4s"
        );
    }

    #[test]
    fn selects_audio_only_from_the_requested_period() {
        let text = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet mimeType="video/mp4"><Representation id="v1" bandwidth="1">
            <SegmentTemplate media="v1-$Number$.m4s" timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
          <AdaptationSet mimeType="audio/mp4"><Representation id="a1" bandwidth="1">
            <SegmentTemplate media="a1-$Number$.m4s" timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet mimeType="video/mp4"><Representation id="v2" bandwidth="1">
            <SegmentTemplate media="v2-$Number$.m4s" timescale="1000" startNumber="1">
              <SegmentTimeline><S t="0" d="2000"/></SegmentTimeline>
            </SegmentTemplate>
          </Representation></AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let first = manifest
            .select_audio_in_period(0, &[], &[])
            .unwrap()
            .unwrap();
        assert_eq!(first.id, "a1");
        assert!(
            manifest
                .select_audio_in_period(1, &[], &[])
                .unwrap()
                .is_none()
        );
        assert!(manifest.select_audio_in_period(2, &[], &[]).is_err());
    }

    #[test]
    fn accepts_dynamic_manifests_with_a_segment_timeline() {
        let text = r#"<MPD type="dynamic" minimumUpdatePeriod="PT2S"><Period>
          <AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <SegmentTemplate media="s$Time$.m4s" initialization="init.mp4" timescale="1000">
                <SegmentTimeline>
                  <S t="0" d="2000" r="1"/>
                </SegmentTimeline>
              </SegmentTemplate>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        assert!(manifest.is_dynamic());
        let selected = manifest.select(&[], &[]).unwrap();
        assert!(selected.live);
        assert_eq!(selected.minimum_update_period_secs, Some(2.0));
        assert_eq!(selected.segments.len(), 2);
        assert_eq!(
            selected.segments[0].url.as_str(),
            "https://example.com/media/s0.m4s"
        );
        let timing = selected.segments[1].timing.unwrap();
        assert_eq!(timing.start, 2000);
        assert_eq!(timing.seconds(), 2.0);
        let again = manifest.select_representation("v").unwrap();
        assert_eq!(again.segments[1].url, selected.segments[1].url);
        assert!(manifest.select_representation("missing").is_err());
    }

    #[test]
    fn rejects_dynamic_manifests_without_a_timeline() {
        let text = r#"<MPD type="dynamic"><Period>
          <AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <SegmentTemplate media="s-$Number$.m4s" duration="2000" timescale="1000"/>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        assert!(manifest.select(&[], &[]).is_err());
    }

    #[test]
    fn parses_segment_list_ranges_and_base_url_inheritance() {
        let text = r#"<MPD type="static"><Period>
          <BaseURL>video/</BaseURL>
          <AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <BaseURL>1080/</BaseURL>
              <SegmentList>
                <Initialization sourceURL="init.mp4" range="0-99"/>
                <SegmentURL media="seg-1.m4s" mediaRange="100-199"/>
                <SegmentURL media="https://cdn.example.com/seg-2.m4s"/>
              </SegmentList>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        let init = selected.initialization.unwrap();
        assert_eq!(
            init.url.as_str(),
            "https://example.com/media/video/1080/init.mp4"
        );
        assert_eq!(init.range.unwrap(), ByteRange::new(0, 100).unwrap());
        assert_eq!(
            selected.segments[0].url.as_str(),
            "https://example.com/media/video/1080/seg-1.m4s"
        );
        assert_eq!(
            selected.segments[0].range.unwrap(),
            ByteRange::new(100, 200).unwrap()
        );
        assert_eq!(
            selected.segments[1].url.as_str(),
            "https://cdn.example.com/seg-2.m4s"
        );
    }

    #[test]
    fn treats_segment_base_as_a_single_base_url_object() {
        let text = r#"<MPD type="static"><Period>
          <AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <BaseURL>movie.mp4</BaseURL>
              <SegmentBase indexRange="0-999"/>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        assert!(selected.initialization.is_none());
        assert_eq!(selected.segments.len(), 1);
        assert_eq!(
            selected.segments[0].url.as_str(),
            "https://example.com/media/movie.mp4"
        );
    }

    #[test]
    fn exposes_segment_base_sidx_ranges() {
        let text = r#"<MPD type="static"><Period>
          <AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <BaseURL>movie.mp4</BaseURL>
              <SegmentBase indexRange="1000-1099">
                <Initialization range="0-999"/>
              </SegmentBase>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        let segment_base = selected.segment_base.as_ref().unwrap();
        assert_eq!(
            segment_base.index_range,
            ByteRange::new(1000, 1100).unwrap()
        );
        assert_eq!(
            segment_base.initialization_range,
            Some(ByteRange::new(0, 1000).unwrap())
        );
        assert_eq!(selected.segments.len(), 1);
        assert!(selected.initialization.is_none());
    }

    #[test]
    fn inherits_segment_base_from_the_adaptation_set() {
        let text = r#"<MPD type="static"><Period>
          <AdaptationSet mimeType="video/mp4">
            <SegmentBase indexRange="100-199"/>
            <Representation id="v" bandwidth="1">
              <BaseURL>movie.mp4</BaseURL>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        let segment_base = selected.segment_base.as_ref().unwrap();
        assert_eq!(segment_base.index_range, ByteRange::new(100, 200).unwrap());
        assert!(segment_base.initialization_range.is_none());
    }

    #[test]
    fn ignores_segment_base_without_an_index_range() {
        let text = r#"<MPD type="static"><Period>
          <AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <BaseURL>movie.mp4</BaseURL>
              <SegmentBase>
                <Initialization range="0-999"/>
              </SegmentBase>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        assert!(selected.segment_base.is_none());
        assert_eq!(selected.segments.len(), 1);
    }

    #[test]
    fn does_not_expand_a_sidx_across_multiple_periods() {
        let text = r#"<MPD type="static"><Period id="p1">
          <AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <BaseURL>one.mp4</BaseURL>
              <SegmentBase indexRange="1000-1099"/>
            </Representation>
          </AdaptationSet>
        </Period><Period id="p2">
          <AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <BaseURL>two.mp4</BaseURL>
              <SegmentBase indexRange="1000-1099"/>
            </Representation>
          </AdaptationSet>
        </Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        assert!(selected.segment_base.is_none());
        assert_eq!(selected.segments.len(), 2);
    }

    #[test]
    fn rejects_unsupported_manifests() {
        let dynamic = r#"<MPD type="dynamic"><Period/></MPD>"#;
        assert!(DashManifest::parse(&base(), dynamic).is_err());

        let multi = r#"<MPD type="static"><Period/><Period/></MPD>"#;
        assert!(DashManifest::parse(&base(), multi).is_err());

        let drm = r#"<MPD type="static"><Period><AdaptationSet>
          <ContentProtection schemeIdUri="urn:mpeg:dash:mp4protection:2011"/>
          <Representation id="v"/>
        </AdaptationSet></Period></MPD>"#;
        assert!(DashManifest::parse(&base(), drm).is_err());

        let xlink = r#"<MPD type="static"><Period><AdaptationSet href="remote.xml">
        </AdaptationSet></Period></MPD>"#;
        assert!(DashManifest::parse(&base(), xlink).is_err());
    }

    #[test]
    fn parses_utc_timestamps() {
        assert_eq!(parse_utc_timestamp("1970-01-01T00:00:00Z").unwrap(), 0.0);
        assert_eq!(
            parse_utc_timestamp("2026-01-01T00:00:00Z").unwrap(),
            1_767_225_600.0
        );
        assert_eq!(
            parse_utc_timestamp("2024-01-01T00:00:00.5Z").unwrap(),
            1_704_067_200.5
        );
        assert_eq!(
            parse_utc_timestamp("2026-01-01T02:00:00+02:00").unwrap(),
            1_767_225_600.0
        );
        assert!(parse_utc_timestamp("not-a-date").is_err());
        assert!(parse_utc_timestamp("2026-13-01T00:00:00Z").is_err());
        assert!(parse_utc_timestamp("2026-01-01T24:00:00Z").is_err());
    }

    #[test]
    fn computes_constant_duration_dynamic_windows() {
        let text = r#"<MPD type="dynamic" minimumUpdatePeriod="PT1S"
            availabilityStartTime="2026-01-01T00:00:00Z"
            publishTime="2026-01-01T00:00:14Z"
            suggestedPresentationDelay="PT0S" timeShiftBufferDepth="PT30S">
          <Period start="PT0S"><AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <SegmentTemplate media="s-$Number$.m4s" initialization="init.mp4"
                  timescale="1000" duration="2000" startNumber="1"/>
            </Representation>
          </AdaptationSet></Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        assert!(selected.live);
        assert!(selected.segments.is_empty());
        let template = selected.dynamic.unwrap();
        let (segments, next, ended) = template.segments_from(None).unwrap();
        assert_eq!(segments.len(), 1);
        assert_eq!(
            segments[0].url.as_str(),
            "https://example.com/media/s-7.m4s"
        );
        assert_eq!(next, Some(8));
        assert!(!ended);

        let later_text = text.replace("00:00:14Z", "00:00:20Z");
        let later = DashManifest::parse(&base(), &later_text).unwrap();
        let later_selected = later.select(&[], &[]).unwrap();
        let later_template = later_selected.dynamic.unwrap();
        let (segments, next, ended) = later_template.segments_from(Some(8)).unwrap();
        assert_eq!(segments.len(), 3);
        assert_eq!(
            segments[0].url.as_str(),
            "https://example.com/media/s-8.m4s"
        );
        assert_eq!(
            segments[2].url.as_str(),
            "https://example.com/media/s-10.m4s"
        );
        assert_eq!(next, Some(11));
        assert!(!ended);

        let expired_text = later_text.replace("PT30S", "PT2S");
        let expired = DashManifest::parse(&base(), &expired_text).unwrap();
        let expired_selected = expired.select(&[], &[]).unwrap();
        let expired_template = expired_selected.dynamic.unwrap();
        assert!(expired_template.segments_from(Some(1)).is_err());
    }

    #[test]
    fn availability_time_offset_moves_the_window_earlier() {
        let text = r#"<MPD type="dynamic"
            availabilityStartTime="2026-01-01T00:00:00Z"
            publishTime="2026-01-01T00:00:22Z"
            suggestedPresentationDelay="PT0S" timeShiftBufferDepth="PT30S"
            availabilityTimeOffset="2">
          <Period start="PT0S"><AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <SegmentTemplate media="s-$Number$.m4s" timescale="1000"
                  duration="2000" startNumber="1"/>
            </Representation>
          </AdaptationSet></Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        let template = selected.dynamic.unwrap();

        let (segments, next, _) = template.segments_from(None).unwrap();
        assert_eq!(segments.len(), 1);
        assert_eq!(
            segments[0].url.as_str(),
            "https://example.com/media/s-12.m4s"
        );
        assert_eq!(next, Some(13));
    }

    #[test]
    fn segment_template_availability_time_offset_overrides_the_manifest() {
        let text = r#"<MPD type="dynamic"
            availabilityStartTime="2026-01-01T00:00:00Z"
            publishTime="2026-01-01T00:00:22Z"
            suggestedPresentationDelay="PT0S" timeShiftBufferDepth="PT30S"
            availabilityTimeOffset="2">
          <Period start="PT0S"><AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <SegmentTemplate media="s-$Number$.m4s" timescale="1000"
                  duration="2000" startNumber="1" availabilityTimeOffset="0"/>
            </Representation>
          </AdaptationSet></Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let template = manifest.select(&[], &[]).unwrap().dynamic.unwrap();

        let (segments, _, _) = template.segments_from(None).unwrap();
        assert_eq!(
            segments[0].url.as_str(),
            "https://example.com/media/s-11.m4s"
        );
    }

    #[test]
    fn window_start_points_at_the_oldest_available_segment() {
        let text = r#"<MPD type="dynamic"
            availabilityStartTime="2026-01-01T00:00:00Z"
            publishTime="2026-01-01T00:00:22Z"
            suggestedPresentationDelay="PT0S" timeShiftBufferDepth="PT6S">
          <Period start="PT0S"><AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <SegmentTemplate media="s-$Number$.m4s" timescale="1000"
                  duration="2000" startNumber="1"/>
            </Representation>
          </AdaptationSet></Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let template = manifest.select(&[], &[]).unwrap().dynamic.unwrap();

        assert_eq!(template.window_start().unwrap(), Some(9));
        let (segments, _, _) = template.segments_from(Some(9)).unwrap();
        assert_eq!(segments.len(), 3);
        assert_eq!(
            segments[0].url.as_str(),
            "https://example.com/media/s-9.m4s"
        );
        assert_eq!(
            segments[2].url.as_str(),
            "https://example.com/media/s-11.m4s"
        );
    }

    #[test]
    fn infinite_availability_time_offset_uses_the_period_duration() {
        let text = r#"<MPD type="dynamic"
            availabilityStartTime="2026-01-01T00:00:00Z"
            publishTime="2026-01-01T00:00:22Z"
            suggestedPresentationDelay="PT0S" availabilityTimeOffset="INF">
          <Period start="PT0S" duration="PT6S"><AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <SegmentTemplate media="s-$Number$.m4s" timescale="1000"
                  duration="2000" startNumber="1"/>
            </Representation>
          </AdaptationSet></Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let template = manifest.select(&[], &[]).unwrap().dynamic.unwrap();

        let (segments, _, ended) = template.segments_from(None).unwrap();
        assert_eq!(segments.len(), 1);
        assert_eq!(
            segments[0].url.as_str(),
            "https://example.com/media/s-3.m4s"
        );
        assert!(ended);
        assert_eq!(template.window_start().unwrap(), Some(1));
    }

    #[test]
    fn rejects_invalid_availability_time_offsets() {
        for value in ["abc", "-1", "NaN"] {
            let text = format!(
                r#"<MPD type="dynamic" availabilityTimeOffset="{value}"
                    availabilityStartTime="2026-01-01T00:00:00Z">
                  <Period><AdaptationSet><Representation id="v">
                    <SegmentTemplate media="s-$Number$.m4s" duration="2"
                        timescale="1" startNumber="1"/>
                  </Representation></AdaptationSet></Period></MPD>"#
            );
            assert!(
                DashManifest::parse(&base(), &text).is_err(),
                "availabilityTimeOffset={value} must be rejected"
            );
        }
    }

    #[test]
    fn detects_the_end_of_a_constant_duration_period() {
        let text = r#"<MPD type="dynamic"
            availabilityStartTime="2026-01-01T00:00:00Z"
            publishTime="2026-01-01T00:00:20Z">
          <Period start="PT0S" duration="PT20S"><AdaptationSet mimeType="video/mp4">
            <Representation id="v" bandwidth="1">
              <SegmentTemplate media="s-$Number$.m4s" timescale="1000"
                  duration="2000" startNumber="1"/>
            </Representation>
          </AdaptationSet></Period></MPD>"#;
        let manifest = DashManifest::parse(&base(), text).unwrap();
        let selected = manifest.select(&[], &[]).unwrap();
        let template = selected.dynamic.unwrap();
        let (segments, _, ended) = template.segments_from(Some(8)).unwrap();
        assert_eq!(segments.len(), 3);
        assert!(ended);
    }

    #[test]
    fn parses_iso_durations() {
        assert_eq!(parse_iso_duration("PT20S").unwrap(), 20.0);
        assert_eq!(parse_iso_duration("PT1H2M3.5S").unwrap(), 3723.5);
        assert_eq!(parse_iso_duration("P1DT1S").unwrap(), 86_401.0);
        assert!(parse_iso_duration("20").is_err());
        assert!(parse_iso_duration("P1Y").is_err());
    }

    #[test]
    fn expands_templates_and_formats_numbers() {
        assert_eq!(
            expand_template(
                "$RepresentationID$/seg-$Number%05d$-$Time$-$Bandwidth$.m4s",
                "v",
                Some(42),
                7,
                9000
            )
            .unwrap(),
            "v/seg-00007-9000-42.m4s"
        );
        assert_eq!(expand_template("a$$b", "v", None, 1, 0).unwrap(), "a$b");
        assert!(expand_template("$Unknown$", "v", None, 1, 0).is_err());
    }

    #[test]
    fn rejects_manifests_nested_beyond_the_depth_limit() {
        let error = parse_xml_limited("<a><b><c><d/></c></b></a>", 3, 100).unwrap_err();
        assert!(error.to_string().contains("too deep"), "{error}");
        assert!(parse_xml_limited("<a><b/></a>", 3, 100).is_ok());
    }

    #[test]
    fn rejects_manifests_with_too_many_elements() {
        let error = parse_xml_limited("<a><b/><c/></a>", 10, 2).unwrap_err();
        assert!(error.to_string().contains("too many"), "{error}");
        assert!(parse_xml_limited("<a><b/></a>", 10, 2).is_ok());
    }

    #[test]
    fn rejects_template_output_beyond_the_limit() {
        let huge = "a".repeat(MAX_TEMPLATE_OUTPUT_BYTES + 1);
        let error = expand_template(&huge, "v", None, 1, 0).unwrap_err();
        assert!(error.to_string().contains("too large"), "{error}");
        let error = expand_template("$RepresentationID$", &huge, None, 1, 0).unwrap_err();
        assert!(error.to_string().contains("too large"), "{error}");
    }

    #[test]
    fn rejects_dtds_and_unknown_entities() {
        let dtd = r#"<!DOCTYPE MPD [<!ENTITY x "y">]><MPD type="static"><Period/></MPD>"#;
        assert!(DashManifest::parse(&base(), dtd).is_err());
        let entity = r#"<MPD type="static"><Period><BaseURL>&bogus;</BaseURL></Period></MPD>"#;
        assert!(DashManifest::parse(&base(), entity).is_err());
    }
}
