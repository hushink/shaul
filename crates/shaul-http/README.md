# shaul-http

[![crates.io](https://img.shields.io/crates/v/shaul-http.svg)](https://crates.io/crates/shaul-http)
[![docs.rs](https://docs.rs/shaul-http/badge.svg)](https://docs.rs/shaul-http)

**English** | [简体中文](README.zh-CN.md)

Direct-link HTTP backend for [shaul](https://github.com/hushink/shaul), a
multi-protocol download engine.

## Features

- Segmented downloads over HTTP range requests
- Work-stealing range table with adaptive, time-bounded requests that idle
  connections can reclaim from slow ones
- Learned per-host connection limits that halve on retryable failures and
  recover gradually after an exponential cooldown
- Fresh downloads fold the probe into the first 64 KiB data slice instead of
  sending a separate 1-byte request
- Resumable transfers with `ETag`, `Last-Modified` and size validators
- Positioned writes into one preallocated `.part` file, using
  `fallocate`/allocation information when available and a `set_len` fallback
- `If-Range`, `416` and `200 + Content-Range` handling
- Single-stream fallback when a server ignores `Range`
- Manual redirect handling that keeps only safe headers across origins
- Non-GET requests (`POST`/`PUT`/`PATCH`, ...) with an optional body; sent once
  without segmentation, resume or mirrors
- Exact byte-range downloads via `HttpBackend::download_range`, with a
  full-object fallback when a server ignores `Range`
- Custom headers and bearer, basic or header authentication, plus HTTP Digest
  (`MD5`, `MD5-sess`, `SHA-256`, `SHA-256-sess`, `qop=auth`) after a `401`
  challenge; NTLM is not supported
- HTTP/HTTPS/SOCKS5 proxy, global/per-host/per-task bandwidth limits and
  active request budgets
- SHA-256/SHA-512/SHA-1/MD5 checksums, `Digest` and `Content-MD5`
- Opt-in content-addressed cache hits when checksum and size are known
- `Content-Disposition` filename support
- Cancellation that pauses with a checkpoint instead of losing partial data
- Response-header timeouts and fsync-before-checkpoint durability
- Proxy modes that distinguish ambient settings from an explicit direct connection

## Usage

The easiest entry point is the [`shaul`](https://crates.io/crates/shaul)
facade. To embed only the HTTP stack:

```rust,no_run
use shaul_core::CoreConfig;

fn main() -> shaul_core::Result<()> {
    let config = CoreConfig::builder().build();
    let router = shaul_http::default_router(&config)?;
    let _ = router;
    Ok(())
}
```

`HttpBackend` and `DirectLinkParser` can also be registered in a custom
`ParserRegistry` or `Router`.

## Documentation

- [Project README](https://github.com/hushink/shaul#readme)
- [Library guide](https://github.com/hushink/shaul/blob/main/docs/library.md)
- [API reference](https://docs.rs/shaul-http)
