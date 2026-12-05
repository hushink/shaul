# FAQ

## How do I install the CLI?

```console
$ cargo install shaul-cli
```

Prebuilt archives and installers are attached to `shaul-cli-v*` GitHub
releases. The crate installs a binary named `shaul`.

## Where are tasks and partial files stored?

Each task has a JSON sidecar under the configured state directory. Partial
HTTP files use a sibling `.shaul.part` file and a resume map in the sidecar.
The default state directory is per-user; override it with `SHAUL_STATE_DIR`,
`state_dir` in `config.toml`, or `--config`.

Killing a `shaul run` worker is safe: the next worker requeues tasks left in
`Running` and resumes from the checkpointed byte ranges.

## Is resume enabled by default?

Yes. Disable it per task with `--no-resume` or in config with
`download.resume = false`. A changed `ETag`, `Last-Modified` or size restarts
the file safely instead of appending to stale data. Live HLS and dynamic DASH
captures are never resumed; every run starts from the current playlist or
manifest window.

Services that ignore `Range` are handled with a single-stream fallback;
`200 + Content-Range` is treated as a partial response. Segment size shrinks
adaptively for small files so all configured connections can participate,
while large files keep the configured `download.segment_size` as an upper
bound. Each worker fetches a bounded slice of its segment (about one second of
measured throughput, at least 64 KiB), checkpoints it, and returns the tail to
a shared work table, so an idle connection can take over the remainder of a
slow connection's segment. If the selected backend declares that it cannot resume, the engine
discards the saved manifest and starts from zero. FTP automatically restarts
from zero when the server rejects
`REST`. See [resume and hardening](resume.md).

## Can I send a POST or another non-GET request?

Yes, for direct HTTP(S) links. Use `--method POST` (or `PUT`, `PATCH`, ...)
together with `--data '<body>'` or `--data-file PATH`; `--data` implies `POST`
when `--method` is omitted. These requests are single-shot: shaul streams the
probe response directly, so the request is sent exactly once, but resume and
mirror fallback are disabled and `POST`/`PATCH` are not retried automatically.
Redirects follow the usual browser/RFC rules: `301`/`302` switch `POST` to
`GET`, `303` switches any non-`HEAD` method to `GET`, and `307`/`308` keep the
method and body. A cross-origin `307`/`308` that would forward the body is
refused unless `allow_cross_origin_auth` is enabled. Like headers, the body is
stored in the task sidecar (mode
0600 on Unix); use `${env:NAME}` placeholders for secrets, and note that
`--json` output redacts the body. Hub, FTP and BitTorrent tasks reject
method/body settings.

## How does verification work?

- `--checksum sha256:<hex>` / `--checksum-file PATH` supplies an expected
  digest (SHA-256, SHA-512, SHA-1 or MD5).
- `--verify` requires a checksum and fails if none is available.
- `--no-verify` disables optional checksums; BitTorrent piece verification
  still counts as verification.
- Hugging Face `X-Linked-Etag`, HTTP `Digest`/`Content-MD5` and ModelScope
  SHA-256 values are detected when present.

## When does extraction happen?

After verification. Archives are extracted into a temporary directory and
atomically moved into place. Path traversal and symlink entries are rejected
or skipped. Built-in extraction rejects archives with more than 100,000
entries or more than 100 GiB of expanded content. Supported formats: zip, tar,
tar.gz, tar.zst, gzip and zstd.

Use `--extract-dir` for a custom destination and `--delete-archive` to remove
the archive after extraction; `--no-delete-archive` keeps it even when the
config sets `delete_archive = true`. With `--rename`, an existing extraction
target is suffixed (`name-1`, `name-2`, ...) instead of failing. Extraction is
off by default.

## How do Hub caches work?

Caching is opt-in (`hub.use_cache` or `--cache`). Hugging Face uses the
Python-compatible `models--org--repo/{blobs,refs,snapshots}` layout (or
`datasets--...`); ModelScope uses shaul's own layout. Snapshot and destination
files are hardlinked when possible and copied otherwise.

Provider tokens come from the environment or official credential files and are
never written into task sidecars. User-supplied `--bearer-token`/`--basic`/
headers are stored in the sidecar; prefer `${env:NAME}` placeholders.

## What is the content-addressed cache?

It is an opt-in cache for files with a known checksum and size, independent of
the Hub provider cache. Enable it with `download.content_cache = true`,
`SHAUL_CONTENT_CACHE=1`, `--content-cache`, or `TaskOptions::content_cache`.
The root defaults to `~/.shaul/cache/content` and can be changed with
`download.content_cache_dir` / `SHAUL_CONTENT_CACHE_DIR`.

A hit is re-hashed before use; corrupt or truncated entries are discarded. New
entries are written only after verification succeeds, so `--no-verify`
downloads are not cached. `shaul stats` reports entries/bytes and
`shaul clean --cache` removes them.

## What do `doctor`, `stats` and `clean` do?

- `doctor` checks config readability, state/download/cache directory
  writability, proxy syntax and whether provider credentials are available
  from the environment or official credential files. It exits non-zero when a
  check fails.
- `stats` summarizes task states, known/downloaded bytes, queue depth and the
  content cache.
- `clean --finished` removes completed/cancelled/failed sidecars;
  `--completed`, `--cancelled` and `--failed` select individual states;
  `--orphans` removes destination-relative `.shaul.part` files plus HLS
  `.shaul.hls.parts/` and DASH `.shaul.dash.parts/` directories left by
  completed/cancelled tasks (and by failed live HLS/DASH captures, which
  cannot resume; unsafe paths in a sidecar are ignored);
  `--cache` removes content-cache entries (it refuses a directory whose top
  level does not look like a content cache). With `--cache`, add
  `--cache-older-than 30d` and/or `--cache-max-size 50GiB` to prune instead of
  clearing everything. Add `--dry-run` to preview and `--json` for
  machine-readable output. Destination files are never deleted by `clean`.

## Can a Hub snapshot download files in parallel?

Yes. Set `download.file_jobs` (or `--file-jobs N`) to the number of files a
multi-file task may download concurrently. The default is 4. Per-file
checkpoints are merged into the same sidecar, so pause/resume still works
across the whole task.

## Can I supply mirrors for a direct link?

Yes. Repeat `--mirror URL` (or set `TaskOptions::mirrors`) to add alternate
full URLs for the same file. Mirrors are tried only after the primary URL
fails. A mirror must match the primary's size and, when no checksum is known,
must not expose a different strong ETag; incompatible mirrors are skipped with
a warning. Cross-origin auth stripping still applies. For DASH, each mirror is
an alternate `.mpd` URL; the successful manifest's URL becomes the base for
segment resolution.

## Does shaul use Hugging Face Xet?

When the `shaul` crate is built with the `xet` feature, the CLI enables it by
default. A Hub snapshot file whose tree entry contains `xetHash` is downloaded
through `hf-xet` (Apache-2.0) using the Hub `xet-read-token` endpoint. Auth,
protocol or token failures fall back to the normal HTTP resolve path, so a
missing or expired token never blocks a file that is available over HTTP.
Direct-link Xet URLs and non-Hub providers use HTTP.

Xet can be disabled with `--no-xet`, `hub.xet = false`, `SHAUL_HUB_XET=0`, or
`HF_HUB_DISABLE_XET=1`. Plain HTTP uses the configured `HF_ENDPOINT` and
reports byte-level progress. Xet progress is estimated from network transfer
bytes until reconstructed blocks complete, because the Xet progress API only
reports reconstructed bytes at block boundaries. HTTP resolve URLs are rebuilt
from the current endpoint at run time, so changing `HF_ENDPOINT` also applies
to tasks created earlier. If a task was started with the wrong endpoint, cancel
it and run it again.

File transfers use HTTP/1.1. Some CDNs throttle many range requests
multiplexed over one HTTP/2 connection; HTTP/1.1 gives each segment its own
connection. On a slow mirror, combine `--no-xet` with multiple connections,
for example `shaul --no-xet download ... -n 16` (raise `--per-host-active` if
you use more than 16).

The Xet path currently has unit coverage for metadata/header construction and
fallback, but no external-network test; Xet CAS downloads are verified through
`hf-xet` and the normal checksum finalizer.

## Does shaul support FTP?

Yes: plain `ftp://` links are available through the optional `ftp` feature (the
CLI enables it). FTP has no HTTP Range semantics, so downloads are
single-stream; resume uses `REST` plus `SIZE`/`MDTM` when the server supports
them. FTP authentication uses Basic credentials (`--basic` or URL userinfo).
`ftps://` links enable explicit FTPS with `AUTH TLS` on the control and data
connections; verification uses the operating-system trust store plus
`network.ca_certificate`. Implicit FTPS, FTP proxies and recursive directory
downloads are not enabled yet.

## Does shaul support HLS?

Yes, through the optional `hls` feature (the CLI enables it). Point shaul at an
HTTP(S) `.m3u8` URL. A master playlist selects the highest-bandwidth variant;
`--include`/`--exclude` globs can pick a different `NAME`, `RESOLUTION`,
`BANDWIDTH`, `CODECS` or URI. Segments download concurrently through the
shared HTTP stack and are concatenated into one `.ts` file, or `.mp4` for fMP4
playlists with a single `#EXT-X-MAP`.

HLS supports VOD playlists with `#EXT-X-ENDLIST` and resumes at segment
granularity. AES-128 encrypted segments are supported, including key rotation
and explicit or media-sequence IVs; keys are fetched at run time and never
persisted. Encrypted segments are staged as `.enc` and decrypted to the `.bin`
files used for resume and concatenation. `#EXT-X-BYTERANGE` segments and init
maps are supported, including implicit offsets; a server that ignores `Range`
is handled by reading the full object and discarding the prefix. Bounded live
capture is supported with `--live-duration` and/or `--live-segments` (see
below). Low-latency playlists record `#EXT-X-PART` parts and poll at
`#EXT-X-PART-INF:PART-TARGET`; incomplete parts fall back to the completed
segment. SAMPLE-AES is not supported yet. Alternate audio renditions can be
muxed with `--mux-audio`, and live audio uses the same part-level recording.
`--mirror` does
not apply to HLS tasks, while VOD outputs participate in the source-keyed
content cache when caching is enabled. Completed segments live in
`<output>.shaul.hls.parts/`; `shaul clean --orphans` removes that directory for
completed or cancelled tasks, along with the concatenation `.part`.

## Can I record a live HLS stream?

Yes, as a bounded capture. Pass `--live-duration 10m`, `--live-segments 300`,
or both; at least one limit is required. The media playlist must be live (no
`#EXT-X-ENDLIST`) and must declare `#EXT-X-TARGETDURATION`. Recording starts
from the playlist window present when the task runs, polls the playlist every
target duration, downloads only new media sequence numbers, and stops when a
limit is reached or `#EXT-X-ENDLIST` appears. Durations are measured from
`#EXTINF` values, not wall-clock time. Low-latency playlists use
`#EXT-X-PART` sizes and poll at `PART-TARGET`; recorded parts are deduplicated
by URI, and an incomplete part sequence is discarded in favor of the completed
segment.

Live captures are not resumable: each run starts from a fresh temp directory
and the current window. Cancelling or failing leaves the recorded segments for
inspection; `shaul clean --orphans` removes temp files from failed live
captures as well as completed/cancelled tasks. The output file is written only
when recording stops.

## Can I record a live DASH stream?

Yes, as a bounded capture, when the `type="dynamic"` MPD uses either
`SegmentTemplate` + `SegmentTimeline`, or a constant-duration
`SegmentTemplate` with `availabilityStartTime`. Pass `--live-duration`,
`--live-segments`, or both. The backend polls at `minimumUpdatePeriod`
(clamped to 1-60 seconds), keeps the initially selected representation id,
deduplicates by presentation time, requires continuous segment timing, and
stops at a limit, when the MPD becomes `type="static"`, or when the Period
ends.

Constant-duration captures start at the live edge (adjusted by
`suggestedPresentationDelay`) by default; pass `--live-from-start` to record
from the start of the DVR window instead. `availabilityTimeOffset` is honored
and makes segments available before their nominal end time. Captures use
`publishTime` as the reference clock when present (otherwise the local clock),
and use `timeShiftBufferDepth` (or a 30-second lookback) to detect segments
that expired before download. A clock or availability mismatch fails explicitly
instead of producing a silent gap.

Dynamic captures are not resumable and always start from a fresh temp directory
and the current window. `shaul clean --orphans` removes temp files from failed
dynamic captures as well as completed/cancelled tasks. Dynamic multi-period
manifests and alternate audio muxing (`--mux-audio`) are supported. Static text
and image tracks can be downloaded as sidecars with `--subtitles` and
`--thumbnails`. DRM and low-latency chunked DASH delivery are not supported.

## Does shaul support multi-period DASH?

Yes, for static and dynamic manifests, with a safe subset. shaul selects a
representation in each Period (preferring the previous representation `id` when
available), then concatenates the Periods in order. Every Period must have the
same default extension and compatible MIME type/codecs, and either no
initialization segment in all Periods or exactly the same initialization
segment in every Period. The common init is written once.

For live multi-Period manifests, each poll records the still-available tail of
the previous Period and the current window of any new Period. Timeline state is
kept per Period, so timing may restart at a Period boundary.

If the Periods use different init segments, MIME types or codecs, shaul fails
with an explicit error because byte-concatenating them would produce an
invalid file. Pass `--remux-periods` (or `TaskOptions::remux_periods`) to
download each Period separately and join them with an external `ffmpeg` stream
copy; this requires `ffmpeg` and does not re-encode incompatible codecs.
Alternatively, select one Period with `--period <Period@id|1-based index>`
(also `TaskOptions::period`), which downloads only that Period's video and,
with `--mux-audio`, audio from the same Period. `--period` is only valid for
static manifests; live captures cannot select a Period.

## Does shaul support DASH?

Yes, through the optional `dash` feature (the CLI enables it). Point shaul at
an HTTP(S) `.mpd` URL. It accepts static (`type="static"`) and dynamic
(`type="dynamic"`) manifests and selects the highest-bandwidth
video representation; audio-only manifests fall back to the best audio
representation. `--include`/`--exclude`
globs match `id`, `mimeType`, `codecs`, `lang`, resolution or `bandwidth`.
SegmentTemplate (constant duration, `endNumber` or SegmentTimeline),
SegmentList and SegmentBase/BaseURL single-object representations are
supported, including BaseURL inheritance and byte ranges. When
`SegmentBase@indexRange` is present, the `sidx` is fetched with a Range
request and expanded into byte-range subsegments (including the
`Initialization` range). Initialization and media segments
download concurrently through the shared HTTP stack and are concatenated into
one `.mp4` or `.webm` file.

DASH resumes VOD at segment granularity using a manifest SHA-256, the
representation id and the segment count. Dynamic (`type="dynamic"`) manifests
can also be recorded as bounded live captures with SegmentTemplate +
SegmentTimeline or constant-duration SegmentTemplate + `availabilityStartTime`;
see the live questions below. Static and dynamic multi-period manifests are
supported when all periods use compatible representations (see below), and
`--mux-audio` remuxes a separate audio AdaptationSet through an external
`ffmpeg`. `--subtitles` downloads static text AdaptationSets as sidecar files
named `<output>.<lang>.<ext>`, and `--thumbnails` saves image segments under
`<output>.thumbnails/`. DRM (`ContentProtection`) and low-latency chunked DASH
delivery are not supported yet. `--mirror` URLs are alternate
DASH manifest sources; `xlink:href` references are resolved while loading the
manifest. The final-output content cache does not apply. Completed
segments live in `<output>.shaul.dash.parts/`; `shaul clean --orphans` removes
that directory for completed or cancelled tasks, along with the concatenation
`.part`.

## Does BitTorrent seed after completion?

No. shaul is leech-only by default: piece uploads are disabled and the torrent
is paused after completion. Set `bt.upload = true` (or
`BtConfig::upload(true)`) to serve pieces while downloading. Piece state and
fastresume data are owned by librqbit under `<state_dir>/bt`. Existing
destination files are never replaced unless `--force`/`--overwrite` is passed;
resume normally works through librqbit's persisted state.

## Does ED2K upload or seed?

No. The ED2K backend is strictly download-only: file, hash-set and upload
requests from peers are refused with `OP_FILEREQANSNOFIL`, files are never
offered to servers or peers, and source-exchange answers are never sent. It
uses only the configured server list and downloads from dialable IPv4 peers;
AICH block repair re-downloads corrupt blocks and uploads nothing.

## How do `add`, `run`, `pause` and `resume` interact?

`shaul add` persists a task and exits. `shaul run` is a long-running worker
that processes pending tasks; it holds a state-directory lock so only one
worker runs per state directory. `pause`/`resume`/`cancel` edit the sidecar,
and a running worker notices within about 500 ms. They accept several ids or
`--all`; `--all` defaults to pending/running/paused for pause and cancel and to
paused/failed for resume, while `--status` overrides the filter.
`list --status` accepts repeated state names. Tasks are claimed atomically
and protected by a per-task OS lock, so a second `shaul download`/`shaul run`
cannot execute the same task concurrently. If a runner process dies, the OS
releases its lock and the next `run` recovers the task immediately.

## How does queue priority work?

`shaul add --priority N` stores a per-task priority; larger values are selected
first by `shaul run`. Tasks with the same priority run in creation order. The
default priority is 0.

## What is the configuration precedence?

**CLI flags > config file > environment variables > defaults.**

`shaul config path` prints the resolved file (default
`~/.shaul/config.toml`). `--config PATH` or `SHAUL_CONFIG` overrides the
location. Common environment variables include
`SHAUL_DIR`, `SHAUL_CONNECTIONS`, `SHAUL_RATE_LIMIT`, `SHAUL_FILE_JOBS`,
`SHAUL_CONTENT_CACHE`, `SHAUL_CONTENT_CACHE_DIR`, `SHAUL_DISK_SPACE_CHECK`,
`SHAUL_PER_HOST_ACTIVE`, `SHAUL_PER_HOST_RATE_LIMIT`, `SHAUL_GLOBAL`,
`SHAUL_PROXY`, `SHAUL_NO_PROXY`, `SHAUL_CA_CERTIFICATE`, `SHAUL_STATE_DIR`,
`SHAUL_VERIFY`, `HF_TOKEN`
and `MODELSCOPE_API_TOKEN`; see the README for the full list.

## How do I enable logs and metrics?

Add `tracing-subscriber` in your application and install a subscriber; the
library only emits `tracing` spans/events. The CLI already initializes one:

```console
$ RUST_LOG=shaul_core=debug,shaul_http=debug shaul download https://example.com/file.bin
```

For numeric metrics, implement `shaul::Telemetry` and attach it with
`engine.with_telemetry(...)`. Stable names include `shaul.tasks.*`,
`shaul.bytes.downloaded`, `shaul.task.duration_seconds`,
`shaul.active_tasks`, `shaul.retries`, `shaul.http.active_connections`,
`shaul.queue.depth` and `shaul.cache.*`. Task events (`engine.subscribe()`)
carry per-task detail and avoid the high-cardinality labels you would not want
in a metrics backend.

See [docs/extending.md](extending.md) for complete parser, backend, finalizer
and telemetry examples.

## Does shaul support proxies, bandwidth or connection limits?

Yes in the 1.1 line:

- `network.proxy` / `--proxy` accepts `http://`, `https://` and `socks5://`.
  HTTP/Hub and HLS/DASH use `reqwest`; ED2K server/peer connections use
  `http://` CONNECT or `socks5://`; BitTorrent uses `bt.proxy` with
  `socks5://`. Set the shared proxy to an empty string to bypass environment
  proxies and connect directly.
- `network.no_proxy` / `--no-proxy` is a comma-separated bypass list.
- `network.ca_certificate` / `--cacert` adds PEM root certificates for
  private or corporate HTTPS endpoints.
- `HTTP_PROXY`, `HTTPS_PROXY`, `ALL_PROXY` and `NO_PROXY` are read by the CLI
  configuration layering; explicit config and CLI values win.
- `download.rate_limit` sets a global bytes-per-second cap.
- `download.per_host_rate_limit` / `--per-host-limit` adds a cap shared by all
  transfers to one host.
- `TaskOptions::rate_limit` adds a per-task cap. `shaul download --limit` and
  `shaul add --limit` set that field (and `add` persists it); `shaul run
  --limit` sets the worker's global cap.
- `download.global` caps active HTTP file-transfer requests across tasks, while
  `download.per_host_active` caps them per host. File-level concurrency uses
  `download.file_jobs`; the connection budget still applies across all files.
  Hub metadata requests and FTP transfers are not counted.

The proxy covers HTTP/Hub, ED2K server and peer TCP, FTP control and
passive-mode data connections, and the BitTorrent peer TCP transport
(`bt.proxy`). BitTorrent DHT/UDP traffic does not follow a SOCKS TCP proxy.
Rate limits cover HTTP/Hub, ED2K, FTP and BitTorrent; implicit FTPS is not
implemented yet. The library facade does not read config files or environment variables;
only the CLI does. Library callers fill the fields they need with the config
builders or their own deserialization.

## What do the JSON outputs contain?

`--json` emits NDJSON for progress events and pretty JSON for `add`, `list`,
`status`, `info`, `config show`, `doctor`, `stats` and `clean`. Sensitive
headers and direct-download request bodies are replaced with `<redacted>`,
HTTP query strings are stripped from task views, and provider tokens are never
included.

## Why did a download fail with 416 or an HTML file?

- `416` usually means the partial file no longer matches the remote object;
  shaul restarts the file safely.
- An HTML file where a model file was expected usually means a Hub URL was
  parsed as a direct link, or the repository is gated/private. Check
  `shaul info <link>` and the provider token.
- A `checksum mismatch` means the bytes differ from the expected digest. After
  the automatic retry the output is renamed to `<name>.shaul.failed` so a
  corrupt file cannot be mistaken for a successful download.
- `insufficient disk space` means the preflight found less free space than the
  known remaining size. Free space, disable `download.disk_space_check`, or
  download to another filesystem.

## Which platforms are supported?

The library and CLI target Rust 1.95. CI covers Linux, Windows and macOS.
Prebuilt CLI binaries cover Linux x86_64/aarch64, macOS Intel/Apple Silicon
and Windows x86_64.
