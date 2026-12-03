# shaul-bt

[![crates.io](https://img.shields.io/crates/v/shaul-bt.svg)](https://crates.io/crates/shaul-bt)
[![docs.rs](https://docs.rs/shaul-bt/badge.svg)](https://docs.rs/shaul-bt)

**English** | [简体中文](README.zh-CN.md)

BitTorrent support for [shaul](https://github.com/hushink/shaul), built on
[`librqbit`](https://crates.io/crates/librqbit).

## Supported inputs

- Magnet links (`magnet:?xt=urn:btih:...`)
- Bare 40-character BitTorrent v1 info hashes
- Local `.torrent` files

## Features

- Embedded librqbit session with DHT, trackers, listening and persistence
- File selection with include/exclude globs
- Progress delivered through shaul's typed event stream
- Leech-only by default: piece uploads are disabled and the torrent is paused
  after completion; shaul never seeds. Set `BtConfig::upload(true)` (or
  `bt.upload = true`) to serve pieces while downloading
- Existing destination files are never replaced unless overwrite/`--force` is set
- Lazy session construction: creating the backend has no filesystem side effects
- `--output` is rejected; BitTorrent always writes under a destination directory
- Optional download rate limit, an upload limit for opt-in uploads, and a
  SOCKS5 peer proxy via `BtConfig::download_limit`, `upload_limit` and `proxy`

## Usage

The usual entry point is the `shaul` facade with the `bt` feature:

```toml
[dependencies]
shaul = { version = "1.2", features = ["bt"] }
```

`shaul-bt` can also be embedded directly: `TorrentParser` parses torrent
inputs, and `BtBackend` owns the librqbit session. The backend requires a Tokio
runtime.

## Documentation

- [Project README](https://github.com/hushink/shaul#readme)
- [Leech-only ADR](https://github.com/hushink/shaul/blob/main/docs/adr/0005-bt-leech-only.md)
- [API reference](https://docs.rs/shaul-bt)
