# Changelog

All notable changes to this project will be documented in this file.

The format is based on [Keep a Changelog](https://keepachangelog.com/en/1.0.0/),
and this project adheres to [Semantic Versioning](https://semver.org/spec/v2.0.0.html).

## [Unreleased]

## [5.0.0](https://github.com/hushink/shaul/compare/shaul-v4.1.0...shaul-v5.0.0) - 2026-12-05

### Other

- *(core)* [**breaking**] rename SidecarStore to FileTaskStore

## [4.1.0](https://github.com/hushink/shaul/compare/shaul-v4.0.1...shaul-v4.1.0) - 2026-12-05

### Added

- *(cli)* parse commands with zora instead of clap

## [4.0.1](https://github.com/hushink/shaul/compare/shaul-v4.0.0...shaul-v4.0.1) - 2026-12-05

### Fixed

- *(ci)* prove the allocation-free range steps with kani
- *(ci)* shrink the split_range proof domain
- *(ci)* reduce the checks generated for the kani proofs

## [4.0.0](https://github.com/hushink/shaul/compare/shaul-v3.4.0...shaul-v4.0.0) - 2026-12-05

### Added

- *(hls)* record low-latency parts
- *(dash)* transcode incompatible Periods
- *(dash)* honor availabilityTimeOffset and add live-from-start
- *(core)* add task handles with live controls
- *(cache)* reuse assembled DASH and HLS outputs
- *(rate)* add hierarchical GCRA rate limiting
- *(core)* cache backend-verified final outputs
- *(core)* preallocate part files where the filesystem supports it
- *(http)* report single-stream outcomes to the host budget
- *(http)* support digest authentication
- *(hls)* send reload hints for alternate audio
- *(hls)* request delta playlist updates
- *(hls)* use blocking playlist reload for parts
- *(hls)* record low-latency parts for alternate audio
- *(cli)* add MCP stdio server

### Fixed

- *(core)* construct range gaps and chunks infallibly
- *(ci)* annotate the vector types in the kani harnesses
- *(ci)* keep sorting out of the kani range proofs
- *(ci)* bound the kani range proofs so they finish
- *(ci)* call the kani assume function in range proofs

### Other

- close the remaining DASH follow-ups
- *(testserver)* add FTP, HLS and DASH fixtures
- *(core)* add bounded Kani proofs for range algebra
- *(core)* record proptest regression seeds
- *(core)* property-test missing range partitioning
- *(ftp)* reuse control connections across chunks
- record the low-latency segment trade-off
- mark DRM as out of scope
- *(cli)* remove the MCP stdio server

## [3.4.0](https://github.com/hushink/shaul/compare/shaul-v3.3.0...shaul-v3.4.0) - 2026-12-05

### Added

- *(ftp)* download large files over parallel connections

## [3.3.0](https://github.com/hushink/shaul/compare/shaul-v3.2.0...shaul-v3.3.0) - 2026-12-05

### Added

- *(http)* learn host limits and prefetch through the probe

## [3.2.0](https://github.com/hushink/shaul/compare/shaul-v3.1.0...shaul-v3.2.0) - 2026-12-04

### Added

- *(http)* use work-stealing bounded segment requests

## [3.1.0](https://github.com/hushink/shaul/compare/shaul-v3.0.1...shaul-v3.1.0) - 2026-12-04

### Added

- *(hub)* read provider cache and Xet switches from the config cell
- *(runtime)* apply only changed configuration sections
- *(bt)* apply session settings without rebuilding the router
- *(runtime)* read backend configuration from shared cells
- *(runtime)* reload task stores and configuration at run time
- *(runtime)* reload all backend configuration without rebuilding the queue
- *(core)* add a SQLite task store and select it in the CLI by feature

### Fixed

- *(runtime)* share config cells with the default engines

### Other

- *(sqlite)* avoid a redundant intra-doc link
- *(sqlite)* push task-state filters into the query
- *(runtime)* cover dynamic Hub and BitTorrent configuration
- refresh the release status and the ED2K obfuscation note

## [3.0.1](https://github.com/hushink/shaul/compare/shaul-v3.0.0...shaul-v3.0.1) - 2026-12-03

### Fixed

- *(net)* keep tunneled bytes after an HTTP CONNECT response

## [3.0.0](https://github.com/hushink/shaul/compare/shaul-v2.0.0...shaul-v3.0.0) - 2026-12-03

### Added

- *(ftp)* support explicit FTPS
- *(ed2k)* add download-only ED2K backend
- *(dash)* fall back to mirror manifests
- *(dash)* download image tracks as thumbnail sidecars
- *(dash)* download subtitle tracks as sidecar files
- *(dash)* remux incompatible static Periods with ffmpeg
- *(dash)* download a single Period on demand
- *(streaming)* add explicit audio rendition filters
- *(ftp)* honor global and per-task bandwidth limits
- *(net)* proxy and rate-limit ED2K TCP traffic
- *(streaming)* mux separate HLS and DASH audio with ffmpeg
- *(bt)* make uploads opt-in and validate managed torrents
- *(bt)* add rate limits and a SOCKS5 peer proxy
- *(ed2k)* support IPv6 peers and servers
- *(ed2k)* obfuscate server connections with DH
- *(ed2k)* add Kad DHT source lookup
- *(ed2k)* query sources over server UDP
- *(ed2k)* support eMule CryptLayer obfuscation
- *(ed2k)* reach LowID peers through server callbacks
- *(ed2k)* accept zlib-compressed file parts
- *(ftp)* download directories recursively
- *(ftp)* support implicit FTPS
- *(ftp)* proxy control and passive data connections
- *(streaming)* record alternate audio for live HLS and DASH
- *(hls)* mux alternate audio renditions via ffmpeg
- *(dash)* resolve xlink:href manifest references
- *(dash)* expand SegmentBase sidx into byte-range segments
- *(dash)* follow dynamic multi-period manifests

### Fixed

- *(ftp)* check completed files before the conflict policy
- *(core)* drop unknown headers across origins
- *(hub)* honor the current endpoint and allow disabling Xet
- *(core)* isolate per-task cancellation tokens
- *(store)* quarantine unreadable legacy sidecars
- *(hub)* validate cached non-LFS blobs with a recorded SHA-1
- *(hub)* make Xet honor network policy and cancellation
- *(hub)* paginate repository tree listings
- *(hub)* show live progress during Xet downloads
- *(bt)* reject torrent paths that escape the output folder
- *(ed2k)* cap sources and source-exchange queues
- *(ed2k)* avoid AICH flag panic for exact part multiples
- *(ed2k)* gather sources from several servers
- *(ed2k)* interoperate with live eMule peers
- *(ftp)* parse CA certificates with rustls-pki-types
- *(ftp)* bound directory listing time
- *(ftp)* harden passive connections and listing names
- *(hls)* keep the resumable output path before conflict handling
- *(dash)* bound sidecars and parallelize live segments
- *(dash)* keep the resumable output path before conflict handling
- *(dash)* bound manifest parsing and xlink expansion
- *(cli)* redact backend credentials in config output
- *(cli)* accept common boolean environment spellings
- *(cli)* reduce progress flicker with many files

### Other

- refresh third-party notices
- *(config)* [**breaking**] decouple config and protocol types from core
- *(core)* start queued tasks as soon as a slot frees up
- raise default transfer concurrency
- *(http)* sync segment data outside the checkpoint lock
- describe the cross-origin header allowlist
- format the recent backend changes
- *(http)* use HTTP/1.1 for bulk file transfers
- *(hub)* explain the per-file Xet download group
- *(hub)* cover Xet downloads through a local CAS
- document leech-only BT and Xet network fallbacks
- *(bt)* document rate limits and the SOCKS5 proxy
- update the ed2k third-party notice
- *(ed2k)* add an opt-in live UDP source test
- *(ed2k)* add opt-in live first-part test
- *(ftp)* add an opt-in live FTPS test
- *(hls)* download live segments concurrently

## [2.0.0](https://github.com/hushink/shaul/compare/shaul-v1.4.0...shaul-v2.0.0) - 2026-12-02

### Added

- harden transfer security and add network controls
- *(core)* store resume manifests in per-task files
- *(core)* declare TaskStore run-lock support
- *(core)* report per-file download states
- add CA certificate support and test TLS/proxy paths
- *(core)* [**breaking**] default config and state paths to ~/.shaul

### Fixed

- *(core)* saturate range splitting at u64::MAX
- harden archive extraction and resume reuse
- *(core)* reject resuming a running task
- *(core)* make ParserRegistry first-claim authoritative
- *(http)* accept HTTP-date Retry-After headers
- *(dash)* cap total segments across Periods
- *(cli)* redact bearer and provider tokens in messages

### Other

- *(licenses)* cover new targets and refresh notices
- *(core)* clamp the extraction space budget
- *(core)* throttle resume checkpoints and flush on pause
- share HLS/DASH/Hub client helpers
- share HLS/DASH path and origin helpers
- share HLS/DASH segment checkpoint and concat helpers
- *(http)* cover HTTPS CONNECT through a proxy
- *(http)* fetch whole media segments without a Range probe

## [1.4.0](https://github.com/hushink/shaul/compare/shaul-v1.3.0...shaul-v1.4.0) - 2026-11-30

### Other

- *(deps)* update aes, cbc, and quick-xml
- *(msrv)* raise MSRV to 1.95 and remove Dependabot
- *(licenses)* add per-crate LICENSE and NOTICE files

## [1.3.0](https://github.com/hushink/shaul/compare/shaul-v1.2.2...shaul-v1.3.0) - 2026-11-25

### Added

- *(dash)* concatenate compatible static multi-period manifests
- *(dash,cli)* record constant-duration dynamic DASH manifests
- *(dash,cli)* record bounded dynamic DASH manifests
- *(hls,cli)* record live HLS streams with bounded limits
- *(dash)* add optional static VOD DASH backend
- *(http,hls)* support exact byte-range downloads and EXT-X-BYTERANGE
- *(hls)* add AES-128 decryption with key rotation
- add non-GET HTTP downloads, HLS support and batch queue commands
- *(cli)* clean HLS temp directories with clean --orphans

### Other

- *(dash)* track remaining work in the crate README

### Added

- *(http,cli)* support non-GET direct downloads with an optional request body
  (`--method`, `--data`, `--data-file`), including single-shot semantics,
  RFC-style redirect handling and `--json` body redaction
- *(hls)* add the optional `shaul-hls` crate and `hls` feature: VOD `.m3u8`
  master/media playlists, highest-bandwidth variant selection, concurrent
  segment downloads, TS/fMP4 concatenation and segment-level resume
- *(hls)* add AES-128 decryption with key rotation, explicit or media-sequence
  IVs, and encrypted-segment staging
- *(http,hls)* add exact byte-range downloads (`HttpBackend::download_range`)
  and support `#EXT-X-BYTERANGE` segments and init maps, including implicit
  offsets and a full-object fallback
- *(dash)* add the optional `shaul-dash` crate and `dash` feature: static
  single-period VOD `.mpd` manifests, highest-bandwidth representation
  selection, SegmentTemplate/SegmentList/SegmentBase addressing, byte ranges,
  concurrent segment downloads and segment-level resume
- *(hls,cli)* record live HLS playlists with `--live-duration` and/or
  `--live-segments`: target-duration polling, media-sequence deduplication,
  AES-128 and `#EXT-X-ENDLIST` early stop; live captures are not resumable and
  `clean --orphans` also removes temp files from failed live captures
- *(dash,cli)* record bounded dynamic DASH manifests (`type="dynamic"`) using
  SegmentTemplate + SegmentTimeline: `minimumUpdatePeriod` polling,
  presentation-time deduplication, representation-id pinning and static-MPD
  early stop; dynamic captures share the live limits and cleanup behavior
- *(dash)* support constant-duration dynamic DASH templates: availability
  windows from `availabilityStartTime`/`publishTime`, live-edge start,
  `timeShiftBufferDepth` expiry checks, and static/Period-end finalization
- *(dash)* concatenate compatible static multi-period manifests: per-period
  representation selection, identical init or no init, MIME/codecs checks, and
  flattened segments with the common init written once
- *(core)* add `TaskOptions::live_duration_secs` and
  `TaskOptions::live_segments` for bounded live capture
- *(cli)* batch `pause`/`resume`/`cancel` with multiple ids or `--all`, plus
  `list --status` state filters
- *(cli)* `clean --orphans` removes HLS/DASH segment temp directories for
  completed/cancelled tasks, reporting their recursive size and skipping
  symlinked or unsafe paths

## [1.2.2](https://github.com/hushink/shaul/compare/shaul-v1.2.1...shaul-v1.2.2) - 2026-11-24

### Fixed

- *(http,hub,bt)* harden transfers, provider paths and overwrite behavior
- *(core)* validate configuration and harden task execution
- *(cli)* stop rendering a duplicate progress bar
- *(cli)* redact secrets and make config edits safe

### Other

- add bilingual READMEs and document hardening

## [1.2.1](https://github.com/hushink/shaul/compare/shaul-v1.2.0...shaul-v1.2.1) - 2026-11-21

### Fixed

- *(cli)* show live download progress

### Other

- rewrite READMEs for users
- update release status to 1.2.0

## [1.2.0](https://github.com/hushink/shaul/compare/shaul-v1.1.0...shaul-v1.2.0) - 2026-11-19

### Added

- add Xet downloads and per-host rate limiting
- add content cache and maintenance commands
- harden downloads and cache maintenance

### Fixed

- keep Xet on the 1.92 MSRV

## [1.1.0](https://github.com/hushink/shaul/compare/shaul-v1.0.3...shaul-v1.1.0) - 2026-11-19

### Added

- add queue priority and observable retries
- fall back to compatible HTTP mirrors
- enforce global and per-host HTTP request budgets
- download multi-file tasks with bounded concurrency
- add an optional FTP backend
- add proxy, bandwidth limits and blocking lifecycle parity
- make archive extraction replaceable
- expose custom protocols, telemetry and finalizer injection

### Fixed

- fall back gracefully when resume is unsupported
- preserve 1.x semver compatibility

### Other

- add library embedding guide and examples
- document custom protocols, telemetry and tracing
- add local HTTP throughput and resume baseline
- keep finalizer context unwind-safe

## [1.0.3](https://github.com/hushink/shaul/compare/shaul-v1.0.2...shaul-v1.0.3) - 2026-11-18

### Fixed

- reject cancelling completed tasks

### Other

- document all public APIs and enforce missing_docs
- add extension guide, FAQ and a custom parser example
- cover corrupt sidecars and worker crash recovery

## [1.0.2](https://github.com/hushink/shaul/compare/shaul-v1.0.1...shaul-v1.0.2) - 2026-11-18

### Other

- *(cli)* cover queue, config precedence and JSON redaction

## [1.0.1](https://github.com/hushink/shaul/compare/shaul-v1.0.0...shaul-v1.0.1) - 2026-11-18

### Other

- update Cargo.toml dependencies
- update Cargo.lock dependencies

## [1.0.0](https://github.com/hushink/shaul/releases/tag/shaul-v1.0.0) - 2026-11-18

### Added

- initial shaul 0.3.0 download engine

### Other

- add per-crate README files
- prepare 1.0 release automation with release-plz
- audit 1.0 API and add cross-platform CI
