# shaul-ftp

[![crates.io](https://img.shields.io/crates/v/shaul-ftp.svg)](https://crates.io/crates/shaul-ftp)
[![docs.rs](https://docs.rs/shaul-ftp/badge.svg)](https://docs.rs/shaul-ftp)

**English** | [简体中文](README.zh-CN.md)

FTP backend for [shaul](https://crates.io/crates/shaul).

This crate adds an optional `ftp://` / `ftps://` / `ftpsi://` parser and a
resumable FTP backend. It uses [`suppaftp`](https://crates.io/crates/suppaftp)
and supports `SIZE`, `MDTM` and `REST` when the server provides them. FTP has
no Range requests, but when the server advertises `REST STREAM` via `FEAT`
large files are split across up to `connections` parallel control/data
connections; small files and servers without REST stay on one stream. A URL
ending in `/` downloads the directory recursively.

## Usage

Most applications should depend on the `shaul` facade with the `ftp` feature:

```toml
[dependencies]
shaul = { version = "1.2", features = ["ftp"] }
```

```console
$ shaul download ftp://user:password@example.com/pub/file.bin --dir ./downloads
$ shaul download ftp://user:password@example.com/pub/ --dir ./downloads
```

`FtpParser` and `FtpBackend` can also be registered in a custom router. The
backend is protocol-isolated: `shaul-core` does not depend on FTP or
`suppaftp`.

## Notes

- Authentication uses Basic credentials from URL userinfo or `--basic`.
- Directory URLs (`ftp://…/dir/`) are listed with `MLSD` and fall back to
  `LIST`. Symbolic links are skipped, nesting is capped at 8 levels and 10,000
  files, and unsafe listing names are rejected.
- Resume uses `REST` plus `SIZE`/`MDTM` and stores completed byte ranges. If
  the server advertises `REST STREAM` but rejects a restart, shaul reconnects
  and restarts from zero with a single stream.
- Large downloads use one control/data connection per worker and record each
  completed range, so a cancelled multi-connection transfer resumes only the
  missing chunks.
- FTP transfers participate in the opt-in content-addressed cache when a
  checksum and size are known.
- Global and per-task bandwidth limits apply to the FTP data stream.
- `ftps://` enables explicit FTPS (`AUTH TLS`) on the control and data
  connections. `ftpsi://` selects implicit FTPS, where TLS starts on the first
  byte (default port 990) and `PBSZ 0`/`PROT P` protect the data channel.
  Certificates are verified against the operating-system trust store;
  `FtpBackend::with_ca_certificate` (or `network.ca_certificate` in the CLI)
  adds private PEM roots.
- Control and passive-mode data connections honor `network.proxy` /
  `no_proxy` (`http://` CONNECT or `socks5://`), including explicit and
  implicit FTPS over a proxy.

## Live-network test

Hermetic tests use a local FTPS server with a private CA. The opt-in live test
downloads from a public FTPS server and verifies its certificate against the
operating-system trust store:

```console
$env:SHAUL_FTPS_TEST_URL = 'ftps://user:password@example.com/readme.txt'
# Or implicit FTPS:
$env:SHAUL_FTPS_TEST_URL = 'ftpsi://user:password@example.com:990/readme.txt'
cargo test -p shaul-ftp --test live_ftps -- --ignored --nocapture
```

Directory recursion has its own opt-in live test:

```console
$env:SHAUL_FTP_DIR_TEST_URL = 'ftp://user:password@example.com/pub/'
cargo test -p shaul-ftp --test live_ftp_directory -- --ignored --nocapture
```

## Documentation

- [Project README](https://github.com/hushink/shaul#readme)
- [FAQ](https://github.com/hushink/shaul/blob/main/docs/faq.md)
- [API reference](https://docs.rs/shaul-ftp)
