# shaul-dash

[![crates.io](https://img.shields.io/crates/v/shaul-dash.svg)](https://crates.io/crates/shaul-dash)
[![docs.rs](https://docs.rs/shaul-dash/badge.svg)](https://docs.rs/shaul-dash)

**English** | [简体中文](README.zh-CN.md)

DASH backend for [shaul](https://crates.io/crates/shaul).

This crate adds an optional parser and backend for HTTP(S) `.mpd` links. It
selects the highest-bandwidth video representation, downloads its
initialization and media segments, and concatenates them into one output file.
Static VOD manifests and bounded dynamic (live) captures are supported.
Segments are internal: the task still produces a single file.

## Usage

Most applications should depend on the `shaul` facade with the `dash` feature:

```toml
[dependencies]
shaul = { version = "5.0", features = ["dash"] }
```

```console
$ shaul download https://example.com/video/manifest.mpd --connections 8
```

Use `--include` / `--exclude` globs to choose a representation by `id`,
`mimeType`, `codecs`, `lang`, resolution or `bandwidth`:

```console
$ shaul download https://example.com/video/manifest.mpd --include '*1080*'
```

Record a dynamic live stream with a duration or segment limit:

```console
$ shaul download https://example.com/live/manifest.mpd --live-duration 10m
$ shaul download https://example.com/live/manifest.mpd --live-segments 300
$ shaul download https://example.com/live/manifest.mpd --live-segments 300 --live-from-start
```

Constant-duration captures start at the live edge by default. `--live-from-start`
records from the oldest segment still inside the DVR window instead.
`availabilityTimeOffset` is honored (inherited from MPD, Period, AdaptationSet,
Representation or SegmentTemplate, including `INF`), so segments become
available before their nominal end time.

Download a single Period of a static multi-Period manifest by `Period@id` or by
its 1-based position. This is the fallback when a full concatenation needs
remuxing:

```console
$ shaul download https://example.com/video/manifest.mpd --period p2
$ shaul download https://example.com/video/manifest.mpd --period 2
```

When the Periods use different initialization segments, MIME types or codecs,
`--remux-periods` downloads each Period separately and joins them with an
external `ffmpeg` stream copy:

```console
$ shaul download https://example.com/video/manifest.mpd --remux-periods
```

When the codecs cannot be joined with a stream copy, `--transcode-periods`
re-encodes every Period to H.264/AAC for MP4 or VP9/Opus for WebM before
joining. It implies `--remux-periods` and requires an `ffmpeg` build with those
encoders:

```console
$ shaul download https://example.com/video/manifest.mpd --transcode-periods
```

Download static text tracks as sidecar files next to the output:

```console
$ shaul download https://example.com/video/manifest.mpd --subtitles
```

Download static image tracks (thumbnails) into a sidecar directory:

```console
$ shaul download https://example.com/video/manifest.mpd --thumbnails
```

`DashParser` and `DashBackend` can also be registered in a custom router. The
backend is protocol-isolated: `shaul-core` does not depend on DASH.

## Supported

- Static (`type="static"`) manifests with one or more Periods, and dynamic
  (`type="dynamic"`) manifests with one Period
- Highest-bandwidth video representation by default; audio-only manifests fall
  back to the best audio representation
- Static multi-Period manifests concatenate compatible representations:
  identical MIME/codecs and either no initialization segments or the same
  initialization segment in every Period. The common init is written once.
  When the Periods are incompatible, `--period <id|1-based index>` downloads
  only one Period; `--mux-audio` then selects audio from that same Period.
  Alternatively, `--remux-periods` (or `TaskOptions::remux_periods`) downloads
  each Period into its own temp directory and joins them with an external
  `ffmpeg` stream copy. Period selection is not supported for live captures
- `SegmentTemplate` with `$Number$`, `$Time$`, `$RepresentationID$`,
  `$Bandwidth$`, `%0Nd` formatting, constant `duration`, `endNumber` or
  `SegmentTimeline` (non-negative repeat counts)
- Dynamic manifests with `SegmentTemplate` + `SegmentTimeline`, or
  constant-duration `SegmentTemplate` + `availabilityStartTime`. The backend
  polls at `minimumUpdatePeriod`, deduplicates by presentation time, and stops
  at a duration/segment limit, when the MPD becomes static, or when the Period
  ends. Constant-duration captures start at the live edge (adjusted by
  `suggestedPresentationDelay` and `availabilityTimeOffset`); `--live-from-start`
  records from the start of the DVR window instead
- Dynamic multi-Period manifests: each new Period is selected with the previous
  representation id when available, must use compatible MIME/codecs and the
  same initialization segment, and its segments are recorded in Period order.
  Per-Period Timeline state is kept separately, so timing may restart in each
  Period
- `SegmentList` with optional `Initialization` and `mediaRange` byte ranges
- `SegmentBase`/BaseURL single-object representations. When
  `SegmentBase@indexRange` is present, the backend fetches the `sidx` with a
  range request, expands its media references into byte-range subsegments, and
  downloads the `Initialization` range separately, so segment-level resume
  works inside the object. Hierarchical index references or unreadable indexes
  fall back to downloading the whole object
- BaseURL inheritance across MPD, Period, AdaptationSet and Representation
- Concurrent segment downloads through the shared HTTP backend, so proxy,
  authentication, timeouts, retries, rate limits and connection budgets apply
- Segment-level VOD resume: completed segment files are reused after a pause or
  failure (dynamic captures are not resumable)
- Source-keyed output cache for VOD when `download.content_cache` is enabled:
  the assembled output is stored against the manifest fingerprint, selected
  representation, segment counts, remux/transcode mode and shaul version. A
  later download of the same manifest reuses the verified output without
  fetching segments. `--no-verify` disables it, and tasks requesting
  `--subtitles` or `--thumbnails` bypass it
- Optional alternate-audio muxing for VOD and bounded live captures with
  `--mux-audio` (or `TaskOptions::mux_audio`): the best audio AdaptationSet is
  downloaded into a second resumable temp directory and muxed with the video
  through an external `ffmpeg` (`SHAUL_FFMPEG` overrides the executable path).
  `--audio-include` / `--audio-exclude` globs select audio by representation id,
  adaptation id, MIME, codecs, language, resolution or bandwidth. Live captures
  record audio and video windows together and remux when the capture stops
- Optional subtitle sidecars for static manifests with `--subtitles` (or
  `TaskOptions::subtitles`): every text AdaptationSet becomes
  `<output>.<lang>.<ext>` (`vtt`, `ttml`, `srt`, ...). Tracks are matched
  across Periods by AdaptationSet id, then language; the highest-bandwidth
  Representation is chosen and duplicate labels get a numeric suffix. Live
  captures do not record subtitles
- Optional thumbnail sidecars for static manifests with `--thumbnails` (or
  `TaskOptions::thumbnails`): every image AdaptationSet is written to
  `<output>.thumbnails/NNNNN.jpg` (`png`, `webp`, ...). Multiple image tracks
  use `<output>.thumbnails.<label>/`. Image segments stay separate files and
  are never concatenated. Live captures do not record thumbnails
- `--mirror` URLs are alternate manifest sources. The primary manifest is
  tried first; on failure mirrors are tried in order and segments resolve
  relative to the successful manifest. Mirrors on other origins only receive
  a safe allowlist of headers, not the primary manifest's custom headers or
  credentials, unless `allow_cross_origin_auth` is enabled
- `xlink:href` on Period, AdaptationSet, Representation and other elements is
  resolved while loading the manifest. Relative URLs resolve against the
  referencing document, and cross-origin XLink documents do not receive the
  primary credentials by default. `actuate="onRequest"`, MPD-level XLink,
  local content on an XLink element, and nesting deeper than 8 levels are
  rejected

## TODO / future work

No open DASH-specific implementation items.

Not planned:

- DRM (`ContentProtection`, CENC). Protected manifests are rejected with an
  explicit error; see [ADR 0036](../../docs/adr/0036-drm-out-of-scope.md)
- Per-chunk playback scheduling. Chunked HTTP bodies are written to disk as
  they arrive and `availabilityTimeOffset` controls when a segment is
  requested; shaul is a file downloader, not a player. See
  [ADR 0037](../../docs/adr/0037-low-latency-segments.md)

The output extension is `.webm` for WebM representations, otherwise `.mp4`.
`--output` overrides it.

## Notes

- The backend re-fetches the manifest at download time and uses its SHA-256,
  the selected representation id and the segment count as the resume
  fingerprint.
- Completed segments live in `<output>.shaul.dash.parts/` and are concatenated
  through `<output>.shaul.part`; the temporary directory is removed on success.
  `shaul clean --orphans` removes the directory (and the concatenation
  `.part`) left by completed or cancelled tasks.
- With `--remux-periods`, each static Period is downloaded into
  `<output>.shaul.dash.parts/period-NNNNN/` (audio in
  `period-NNNNN.audio/`), materialized as `period-NNNNN.<ext>`, and joined by
  ffmpeg into the final output.
- Thumbnail and subtitle segments are downloaded under the same
  `<output>.shaul.dash.parts/` root and moved into their sidecar locations
  after the primary output is written. Completed sidecar segments are reused
  on resume.
- Cross-origin manifest and segment URLs have sensitive headers stripped unless
  `allow_cross_origin_auth` is enabled.
- A video-only representation will produce a video-only output when the
  manifest uses separate audio AdaptationSets.
- For static multi-Period manifests, `SelectedRepresentation.parts` exposes
  per-Period initialization/segments; the backend concatenates the flattened
  segments with the common initialization segment written once.
- Dynamic captures always start from a fresh temp directory and the current
  window. Constant-duration captures use `publishTime` as the reference clock
  when present (otherwise the local clock), start at the live edge, and use
  `timeShiftBufferDepth` (or a 30-second lookback) to detect expired
  segments. Cancelling or failing keeps the recorded segments;
  `clean --orphans` removes temp files from failed dynamic captures as well as
  completed/cancelled tasks. The output is finalized only when the capture
  stops.

## Documentation

- [Project README](https://github.com/hushink/shaul#readme)
- [DASH ADR](https://github.com/hushink/shaul/blob/main/docs/adr/0016-dash-backend.md)
- [Live ADR](https://github.com/hushink/shaul/blob/main/docs/adr/0018-dash-live.md)
- [Constant-duration live ADR](https://github.com/hushink/shaul/blob/main/docs/adr/0019-dash-live-constant-duration.md)
- [Multi-period ADR](https://github.com/hushink/shaul/blob/main/docs/adr/0020-dash-multi-period.md)
- [FAQ](https://github.com/hushink/shaul/blob/main/docs/faq.md)
- [API reference](https://docs.rs/shaul-dash)
