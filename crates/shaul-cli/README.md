# shaul-cli

[![crates.io](https://img.shields.io/crates/v/shaul-cli.svg)](https://crates.io/crates/shaul-cli)

**English** | [简体中文](README.zh-CN.md)

Command-line interface for [shaul](https://github.com/hushink/shaul), a
unified download engine for HTTP, HLS, DASH, Hugging Face, ModelScope,
BitTorrent, FTP and optional Xet.

The crate installs a binary named `shaul`.

## Install

```console
$ cargo install shaul-cli
# Or build with the built-in SQLite task store:
$ cargo install shaul-cli --features sqlite
```

The `sqlite` feature compiles `SqliteTaskStore` and makes it the default
(`<state_dir>/tasks.sqlite3`). Both stores share the same queue semantics and
cross-process locks. On a build with the feature you can switch stores at run
time:

```console
$ shaul config set store sqlite     # or "sidecar"; also SHAUL_STORE
$ shaul store migrate --to sqlite   # copy tasks and resume manifests
```

`shaul run --reload-on-change` applies config.toml edits between scheduling
batches without interrupting running transfers. On Unix, `kill -HUP <pid>`
triggers the same reload.

Prebuilt archives and installers for Linux (x86_64/aarch64), macOS
(x86_64/aarch64) and Windows (x86_64) are attached to the
[`shaul-cli` releases](https://github.com/hushink/shaul/releases).

## Usage

```console
# Direct HTTP
$ shaul download https://example.com/file.tar.gz
$ shaul download https://example.com/file.bin --connections 8 \
      --checksum sha256:<hex>
$ shaul download https://example.com/api/export --method POST \
      --data '{"id":42}' -H 'Content-Type: application/json'

# Hugging Face and ModelScope
$ shaul download hf://org/repo --revision main --include '*.safetensors' --cache
$ shaul download https://modelscope.cn/models/org/repo

# BitTorrent and FTP
$ shaul download 'magnet:?xt=urn:btih:<info-hash>'
$ shaul download ./example.torrent --include '*.mkv' --dir ./media
$ shaul download ftp://user:password@example.com/pub/file.bin

# HLS: highest-bandwidth variant, concatenated into one file
$ shaul download https://example.com/video/master.m3u8 --connections 8
$ shaul download https://example.com/video/master.m3u8 --include '*1080*'

# HLS live: record until a duration or segment limit (ENDLIST also stops it)
$ shaul download https://example.com/live/index.m3u8 --live-duration 10m
$ shaul download https://example.com/live/index.m3u8 --live-segments 300

# DASH: highest-bandwidth video representation from a static VOD manifest
$ shaul download https://example.com/video/manifest.mpd --connections 8
$ shaul download https://example.com/video/manifest.mpd --include '*1080*'

# DASH live: bounded dynamic-manifest capture
$ shaul download https://example.com/live/manifest.mpd --live-duration 10m
$ shaul download https://example.com/live/manifest.mpd --live-segments 300

# Proxy and bandwidth limits
$ shaul download https://example.com/file.bin \
      --proxy socks5://127.0.0.1:1080 \
      --limit 10MiB --per-host-limit 5MiB

# Persistent queue
$ shaul add --input-file links.txt
$ shaul run --limit 50MiB
$ shaul list --status pending
$ shaul status <id-or-suffix>
$ shaul pause <id> <id>     # one or more ids
$ shaul pause --all         # pending, running and paused tasks
$ shaul resume --all        # paused and failed tasks
$ shaul cancel --all        # pending, running and paused tasks
$ shaul resume <id>         # a running worker notices within ~500 ms

# Diagnostics and maintenance
$ shaul info <link>
$ shaul doctor
$ shaul stats
$ shaul clean --finished --cache
$ shaul config init|show|get|set|edit|path
$ shaul completions bash

# Model Context Protocol server for agent clients (JSON-RPC over stdio)
$ shaul mcp
```

`shaul mcp` serves the Model Context Protocol (`2024-11-05`) over stdin/stdout.
Tools are `add_download`, `list_tasks`, `task_status`, `start_task`,
`pause_task`, `resume_task` and `cancel_task`. Downloads run in the background;
stdout carries protocol messages only and diagnostics go to stderr. Task
summaries redact link, header and mirror credentials.

Common flags: `--dir`, `--output`, `--checksum`, `--verify/--no-verify`,
`--extract/--no-extract`, `--extract-dir`, `--delete-archive`,
`--no-delete-archive`, `--header`,
`--header-file`, `--bearer-token`, `--basic`, `--method`, `--data`,
`--data-file`, `--revision`, `--include`,
`--exclude`, `--cache/--no-cache`, `--content-cache/--no-content-cache`,
`--file-jobs`, `--mirror`, `--priority`, `--live-duration`, `--live-segments`,
`--live-from-start`, `--global-connections`, `--per-host-active`, `--per-host-limit`, `--retries`,
`--timeout`, `--connect-timeout`, `--user-agent`, `--cacert`, `--json`,
`--force`, `--overwrite` and `--rename`.

`pause` / `resume` / `cancel` accept several ids, or `--all`. `--all` defaults
to pending/running/paused tasks for pause and cancel, and to paused/failed
tasks for resume; `--status` overrides the default.
`list --status` accepts repeated state names.

`--include` / `--exclude` also choose an HLS variant by `NAME`, `RESOLUTION`,
`BANDWIDTH`, `CODECS` or URI, and a DASH Representation by `id`, `mimeType`,
`codecs`, `lang`, resolution or `bandwidth`. HLS supports VOD TS and
single-init-map fMP4 playlists, AES-128 encrypted segments,
`#EXT-X-BYTERANGE` and segment-level resume. Live HLS playlists can be recorded
with `--live-duration` and/or `--live-segments`; recording polls at the
playlist's target duration and stops at the limit or `#EXT-X-ENDLIST`.
Low-latency playlists record `#EXT-X-PART` parts and poll at `PART-TARGET`;
incomplete parts fall back to the completed segment. Live captures are not
resumable. DASH supports static manifests with one or more
Periods using SegmentTemplate, SegmentList or SegmentBase addressing and
segment-level resume; static multi-Period lists concatenate only when
MIME/codecs match and every Period has no init or the same init. Dynamic
single-Period manifests use SegmentTemplate + SegmentTimeline or a
constant-duration SegmentTemplate with `availabilityStartTime`; dynamic
captures use the same `--live-duration` / `--live-segments` limits, poll at
`minimumUpdatePeriod`, and stop when the manifest becomes static or the Period
ends. Dynamic multi-Period manifests are followed across polls.
`availabilityTimeOffset` is honored, and `--live-from-start` records
constant-duration captures from the start of the DVR window. Static Periods
with incompatible init/MIME/codecs can be joined with `--remux-periods` (stream
copy) or `--transcode-periods` (H.264/AAC for MP4, VP9/Opus for WebM; implies
`--remux-periods`). SAMPLE-AES and DRM are not supported.

`--method`, `--data` and `--data-file` apply to direct HTTP(S) links only.
`--data` implies `POST` when `--method` is not given. These requests are
single-shot: they do not segment, resume, use mirrors or retry `POST`/`PATCH`
automatically. The body supports `${env:NAME}` placeholders and is redacted
from `--json` output. `--data-file` is read when the command runs and its
contents are persisted in the task sidecar like an inline `--data` body.

`shaul run --jobs N` processes tasks concurrently. `shaul download --limit`
and `shaul add --limit` cap one task; `shaul run --limit` caps the worker
globally.

## Configuration

The CLI exclusively owns the config directory, `config.toml` and environment
layering; the `shaul` library facade exposes programmatic configuration only.
Precedence is **CLI flags > config file > environment variables > defaults**.

`shaul config path` prints the resolved config path. `--config PATH` or
`SHAUL_CONFIG` overrides it. The default is `~/.shaul/config.toml`; task state
is stored in `~/.shaul/tasks`, and a single `shaul run` worker owns a state
directory at a time.

On Unix, task sidecars are written with mode 0600. Provider tokens read from
the environment or official credential files are never persisted. `--json`
output redacts sensitive headers and strips query strings from task views.

Configuration files reject unknown keys, so a typo fails loudly instead of
being ignored. `shaul config set` edits the TOML document in place and keeps
existing comments and formatting. `shaul doctor` also checks the official
Hugging Face and ModelScope credential files. Verification failures are renamed
to `<name>.shaul.failed`, and `clean --orphans` ignores unsafe paths recorded in
a sidecar. It removes leftover `.shaul.part` files plus HLS
`.shaul.hls.parts/` and DASH `.shaul.dash.parts/` directories for completed or
cancelled tasks (and for failed live HLS/DASH captures, which cannot resume),
does not follow symlinks while sizing them, and never deletes destination
files.

## Documentation

- [Project README](https://github.com/hushink/shaul#readme)
- [FAQ](https://github.com/hushink/shaul/blob/main/docs/faq.md)
- [Library guide](https://github.com/hushink/shaul/blob/main/docs/library.md)
