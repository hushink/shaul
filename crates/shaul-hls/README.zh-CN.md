# shaul-hls

[![crates.io](https://img.shields.io/crates/v/shaul-hls.svg)](https://crates.io/crates/shaul-hls)
[![docs.rs](https://docs.rs/shaul-hls/badge.svg)](https://docs.rs/shaul-hls)

[English](README.md) | **简体中文**

[shaul](https://crates.io/crates/shaul) 的 HLS 后端。

这个 crate 增加可选的 HTTP(S) `.m3u8` 解析器与后端：从 master playlist 选择
最高码率变体，并发下载分片，并拼接成一个输出文件；支持点播和有界直播录制。
分片是内部细节，任务仍然只产出一个文件。

## 用法

大多数应用应通过 `shaul` 门面启用 `hls` feature：

```toml
[dependencies]
shaul = { version = "5.0", features = ["hls"] }
```

```console
$ shaul download https://example.com/video/master.m3u8 --connections 8
```

用 `--include` / `--exclude` glob 按 `NAME`、`RESOLUTION`、`BANDWIDTH`、
`CODECS` 或 URI 选择变体：

```console
$ shaul download https://example.com/video/master.m3u8 --include '*1080*'
```

用时长或分片上限录制直播：

```console
$ shaul download https://example.com/live/index.m3u8 --live-duration 10m
$ shaul download https://example.com/live/index.m3u8 --live-segments 300
```

`HlsParser` 与 `HlsBackend` 也可以注册到自定义 router。后端保持协议隔离：
`shaul-core` 不依赖 HLS。

## 支持范围

- 带 `#EXT-X-ENDLIST` 的点播 media playlist
- master/media playlist，默认选择最高码率变体
- TS 输出，以及带单个 `#EXT-X-MAP` 的 fMP4
- AES-128 加密，支持密钥轮换，以及显式 IV 或按 media sequence 推导的 IV
- `#EXT-X-BYTERANGE` 分片和 init map，包括隐式偏移
- 通过共享 HTTP 后端并发下载分片，因此代理、认证、超时、重试、限速和连接预算
  都生效
- 点播分片级续传：暂停或失败后复用已完成的分片文件
- 启用 `download.content_cache` 时，点播输出按视频/音频 playlist 指纹写入源键控
  输出缓存；再次下载同一 playlist 时直接复用校验过的 `.ts`/`.mp4`。
  `--no-verify` 会禁用
- 有界直播录制：`live_duration_secs`（`--live-duration`）或
  `live_segments`（`--live-segments`）；后端按 target duration 轮询，只录制
  新的 media sequence，达到上限或出现 `#EXT-X-ENDLIST` 时停止
- 低延迟直播 playlist：`#EXT-X-PART` 分块（含 `BYTERANGE`、`INDEPENDENT`、
  `GAP` 与 AES-128 key 继承）按 URI 去重并按顺序录制；轮询间隔优先使用
  `#EXT-X-PART-INF:PART-TARGET`，并在
  `#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES` 时使用
  `_HLS_msn`/`_HLS_part` blocking 请求（失败回退普通请求），
  `CAN-SKIP-UNTIL` 存在时使用 `_HLS_skip=YES` delta 清单。如果完整分片出现
  时仍有 part 未录完，会回滚该分片的 part 并改为下载完整分片，避免缺口或
  重复。`#EXT-X-PRELOAD-HINT` 会被忽略。见
  [ADR 0037](../../docs/adr/0037-low-latency-segments.md)
- 点播与有界直播的交替音轨（`#EXT-X-MEDIA`）配合 `--mux-audio`（或
  `TaskOptions::mux_audio`）：按 `DEFAULT`、`AUTOSELECT`、声明顺序选择音轨，
  并通过外部 `ffmpeg` 与视频混流（`SHAUL_FFMPEG` 可覆盖可执行文件路径）；
  `--audio-include` / `--audio-exclude` 可按 URI、名称、语言、组或声道选择音轨。
  直播会同时录制音视频窗口，停止后用 ffmpeg 混流

暂不支持：

- SAMPLE-AES 加密（见
  [ADR 0038](../../docs/adr/0038-sample-aes-out-of-scope.md)）
- 无限直播录制（必须提供时长或分片上限）
- 直播续传（每次运行从当前窗口重新开始）
- DASH（请使用独立的 `shaul-dash` crate）
- `--mirror`（HLS 任务会忽略）

输出扩展名：有 init map 时为 `.mp4`，否则为 `.ts`；`--output` 优先。

## 说明

- 后端在下载时重新抓取 media playlist，并用其 SHA-256 作为续传指纹。
- 已完成分片存放在 `<output>.shaul.hls.parts/`，通过
  `<output>.shaul.part` 拼接；成功后删除临时目录。已完成或已取消任务遗留的
  目录及拼接 `.part` 可由 `shaul clean --orphans` 清理。
- 跨源 playlist/密钥/分片 URL 只保留安全允许列表中的请求头；自定义头和凭据
  默认剥离，开启 `allow_cross_origin_auth` 后保留。
- 直播录制每次都从新的临时目录开始。取消或失败会保留已录分片供检查；
  `clean --orphans` 也会清理失败直播任务的临时文件。输出只在录制停止后
  一次性收尾。
- AES-128 密钥在运行时获取，只驻留内存，不写入任务 sidecar。加密分片先保存为
  `.enc`，解密后的 `.bin` 才用于续传和拼接。
- BYTERANGE 分片使用精确的 `Range` 请求；如果服务器忽略 `Range` 并返回完整
  对象，会退化为丢弃前缀。
- 如果 master 使用独立的音频 rendition，目前只会下载选中的视频变体，输出可能
  没有音轨。

## 文档

- [项目 README](https://github.com/hushink/shaul#readme)
- [HLS ADR](https://github.com/hushink/shaul/blob/main/docs/adr/0013-hls-backend.md)
- [AES-128 ADR](https://github.com/hushink/shaul/blob/main/docs/adr/0014-hls-aes128.md)
- [BYTERANGE ADR](https://github.com/hushink/shaul/blob/main/docs/adr/0015-hls-byterange.md)
- [直播 ADR](https://github.com/hushink/shaul/blob/main/docs/adr/0017-hls-live.md)
- [FAQ](https://github.com/hushink/shaul/blob/main/docs/faq.md)
- [API 参考](https://docs.rs/shaul-hls)
