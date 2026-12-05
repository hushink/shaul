# shaul-ftp

[![crates.io](https://img.shields.io/crates/v/shaul-ftp.svg)](https://crates.io/crates/shaul-ftp)
[![docs.rs](https://docs.rs/shaul-ftp/badge.svg)](https://docs.rs/shaul-ftp)

[English](README.md) | **简体中文**

[shaul](https://crates.io/crates/shaul) 的 FTP 后端。

该 crate 提供可选的 `ftp://` / `ftps://` / `ftpsi://` parser，以及可续传的
FTP backend；以 `/` 结尾的 URL 会递归下载目录。它使用
[`suppaftp`](https://crates.io/crates/suppaftp)，并在服务器支持时使用
`SIZE`、`MDTM` 与 `REST`。FTP 没有 Range 请求，但服务器通过 `FEAT` 广告
`REST STREAM` 时，大文件会按 `connections` 拆分到多个控制/数据连接；小文件
与不支持 REST 的服务器仍走单流。

## 用法

大多数应用应依赖带 `ftp` feature 的 `shaul` 门面：

```toml
[dependencies]
shaul = { version = "5.0", features = ["ftp"] }
```

```console
$ shaul download ftp://user:password@example.com/pub/file.bin --dir ./downloads
```

`FtpParser` 与 `FtpBackend` 也可以注册到自定义 router。该 backend 与协议
隔离：`shaul-core` 不依赖 FTP 或 `suppaftp`。

## 说明

- 认证使用 URL userinfo 或 `--basic` 提供的 Basic 凭据。
- 续传使用 `REST` 加 `SIZE`/`MDTM`，并记录已完成的字节区间。若服务器广告
  `REST STREAM` 后仍拒绝重启，shaul 会重新连接并以单流从零开始。
- 大文件下载为每个 worker 建立独立的控制/数据连接，并逐块记录完成区间；
  取消后的多连接任务只续传缺失的 chunk。
- 已知校验值和文件大小时，FTP 传输也会参与可选的内容寻址缓存。
- 全局与单任务限速会作用于 FTP 数据流。
- `ftps://` 启用显式 FTPS（`AUTH TLS`），`ftpsi://` 启用隐式 FTPS（从第一个
  字节开始 TLS，默认 990 端口，并通过 `PBSZ 0`/`PROT P` 加密数据连接）。
  控制连接与数据连接都会加密。证书
  默认使用操作系统信任库校验；`FtpBackend::with_ca_certificate`（CLI 中的
  `network.ca_certificate`）可追加私有 PEM 根证书。
- 控制连接与被动模式数据连接都遵循 `network.proxy` / `no_proxy`
  （`http://` CONNECT 或 `socks5://`），FTPS 也可以经代理传输。
- 显式与隐式 FTPS 均可经代理传输。

## 真实网络测试

hermetic 测试使用本地 FTPS 服务器和私有 CA。可选的 live 测试会从公开 FTPS
服务器下载，并使用操作系统信任库校验证书：

```console
$env:SHAUL_FTPS_TEST_URL = 'ftps://user:password@example.com/readme.txt'
cargo test -p shaul-ftp --test live_ftps -- --ignored --nocapture
```

## 文档

- [项目 README](https://github.com/hushink/shaul/blob/main/README.zh-CN.md)
- [常见问题](https://github.com/hushink/shaul/blob/main/docs/faq.md)
- [API 参考](https://docs.rs/shaul-ftp)
