# shaul-dash

[![crates.io](https://img.shields.io/crates/v/shaul-dash.svg)](https://crates.io/crates/shaul-dash)
[![docs.rs](https://docs.rs/shaul-dash/badge.svg)](https://docs.rs/shaul-dash)

[English](README.md) | **简体中文**

[shaul](https://crates.io/crates/shaul) 的 DASH 后端。

本 crate 为 HTTP(S) `.mpd` 链接提供可选的 parser 与 backend。它选择最高码率
的视频 Representation，下载 init 与媒体分片，并拼接成一个输出文件；支持静态
点播清单和有界动态（直播）录制。分片是内部细节：任务仍然只产生一个文件。

## 用法

大多数应用应依赖带 `dash` feature 的 `shaul` 门面 crate：

```toml
[dependencies]
shaul = { version = "5.0", features = ["dash"] }
```

```console
$ shaul download https://example.com/video/manifest.mpd --connections 8
```

可用 `--include` / `--exclude` glob 按 `id`、`mimeType`、`codecs`、`lang`、
分辨率和 `bandwidth` 选择 Representation：

```console
$ shaul download https://example.com/video/manifest.mpd --include '*1080*'
```

用时长或分片上限录制动态直播清单：

```console
$ shaul download https://example.com/live/manifest.mpd --live-duration 10m
$ shaul download https://example.com/live/manifest.mpd --live-segments 300
$ shaul download https://example.com/live/manifest.mpd --live-segments 300 --live-from-start
```

constant-duration 录制默认从 live edge 开始；`--live-from-start` 改为从 DVR
窗口中最旧的分片开始。后端的 `availabilityTimeOffset` 支持从 MPD、Period、
AdaptationSet、Representation 到 SegmentTemplate 的继承（包括 `INF`），因此
分片会按声明的提前量变为可用。

按 `Period@id` 或 1 起始的位置只下载静态多 Period 清单中的一个 Period。
当整个拼接需要转封装时，这是可用的回退方案：

```console
$ shaul download https://example.com/video/manifest.mpd --period p2
$ shaul download https://example.com/video/manifest.mpd --period 2
```

当各 Period 的 init 段、MIME 类型或 codecs 不一致时，可用
`--remux-periods` 分别下载每个 Period，再通过外部 `ffmpeg` 流拷贝拼接：

```console
$ shaul download https://example.com/video/manifest.mpd --remux-periods
```

codecs 无法通过流拷贝拼接时，`--transcode-periods` 会先把每个 Period 重新
编码为 MP4 的 H.264/AAC 或 WebM 的 VP9/Opus，再拼接输出。该选项隐含
`--remux-periods`，并要求 ffmpeg 构建包含对应编码器：

```console
$ shaul download https://example.com/video/manifest.mpd --transcode-periods
```

把静态文本轨下载为输出文件旁边的 sidecar 文件：

```console
$ shaul download https://example.com/video/manifest.mpd --subtitles
```

把静态图片轨（缩略图）下载到 sidecar 目录：

```console
$ shaul download https://example.com/video/manifest.mpd --thumbnails
```

`DashParser` 与 `DashBackend` 也可以注册到自定义 router。后端与协议解耦：
`shaul-core` 不依赖 DASH。

## 支持范围

- 静态（`type="static"`）多 Period 清单，以及只有一个 Period 的动态
  （`type="dynamic"`）清单
- 默认选择最高码率的视频 Representation；纯音频清单回退到最佳音频
- 静态多 Period 清单在 MIME/codecs 一致、且所有 Period 都没有 init 或使用
  同一 init 时按顺序拼接；公共 init 只写一次。Period 互不兼容时，可用
  `--period <id|1 起始索引>` 只下载其中一个 Period；`--mux-audio` 会从同一个
  Period 选择音轨。也可以用 `--remux-periods`（或
  `TaskOptions::remux_periods`）把每个 Period 下载到独立临时目录，再用外部
  `ffmpeg` 流拷贝拼接。直播录制不支持 Period 选择
- `SegmentTemplate`：`$Number$`、`$Time$`、`$RepresentationID$`、
  `$Bandwidth$`、`%0Nd` 补零、constant `duration`、`endNumber` 或
  `SegmentTimeline`（非负重复次数）
- 动态清单支持 `SegmentTemplate` + `SegmentTimeline`，也支持 constant
  duration 的 `SegmentTemplate` + `availabilityStartTime`。后端按
  `minimumUpdatePeriod` 轮询、按 presentation time 去重，并在达到时长/分片
  上限、清单变为静态或 Period 结束时停止。constant-duration 录制从 live
  edge（按 `suggestedPresentationDelay` 与 `availabilityTimeOffset` 调整）
  开始；`--live-from-start` 改为从 DVR 窗口起点开始
- 动态多 Period 清单：新 Period 优先沿用之前的 Representation id，要求
  MIME/codecs 兼容且 init 段相同，并按 Period 顺序记录分片。每个 Period 独立
  维护 SegmentTimeline 状态，时间戳可以在新 Period 中重新开始
- `SegmentList`，包括可选 `Initialization` 与 `mediaRange` 字节范围
- `SegmentBase`/BaseURL 单对象 Representation。存在
  `SegmentBase@indexRange` 时，后端用 Range 请求抓取 `sidx`，把媒体引用展开为
  字节范围子分片，并单独下载 `Initialization` 范围，因此对象内部也能进行
  分片级续传。层级索引引用或无法读取的索引会回退为下载整个对象
- BaseURL 沿 MPD → Period → AdaptationSet → Representation 继承
- 通过共享 HTTP 后端并发下载分片，代理、认证、超时、重试、限速和连接预算
  都生效
- 点播分片级续传：暂停或失败后复用已完成分片文件（动态录制不可续传）
- 启用 `download.content_cache` 时，点播输出按清单指纹、选中的 Representation、
  分片数量、remux/转码模式与 shaul 版本写入源键控输出缓存；再次下载同一清单
  时直接复用校验过的输出，不再抓取分片。`--no-verify` 会禁用；请求
  `--subtitles` 或 `--thumbnails` 的任务不经过该缓存
- 可选的点播与有界直播交替音轨混流：`--mux-audio`（或
  `TaskOptions::mux_audio`）会把最佳音频 AdaptationSet 下载到独立的可续传
  临时目录，并通过外部 `ffmpeg` 与视频混流（`SHAUL_FFMPEG` 可覆盖可执行文件
  路径）；`--audio-include` / `--audio-exclude` 可按 Representation id、
  Adaptation id、MIME、codecs、语言、分辨率或码率选择音轨。直播会同时录制
  音视频窗口，停止后混流
- 静态清单可选字幕 sidecar：`--subtitles`（或 `TaskOptions::subtitles`）
  会把每个文本 AdaptationSet 下载为 `<output>.<lang>.<ext>`（`vtt`、
  `ttml`、`srt` 等）。跨 Period 按 AdaptationSet id、再按语言匹配；每个
  AdaptationSet 选择最高码率的 Representation，标签重复时追加数字后缀。
  直播录制不包含字幕
- 静态清单可选缩略图 sidecar：`--thumbnails`（或
  `TaskOptions::thumbnails`）会把每个图片 AdaptationSet 写入
  `<output>.thumbnails/NNNNN.jpg`（`png`、`webp` 等）。多个图片轨使用
  `<output>.thumbnails.<label>/`。图片分片保持独立文件，不做拼接。直播录制
  不包含缩略图
- `--mirror` URL 作为备用清单源：先请求主清单，失败后按顺序尝试镜像，分片
  相对于成功的清单 URL 解析。跨源镜像只接收安全允许列表中的请求头，默认不会
  收到主清单的自定义头或凭据，除非开启 `allow_cross_origin_auth`
- 加载清单时会解析 Period、AdaptationSet、Representation 等元素上的
  `xlink:href`。相对 URL 相对于引用它的文档解析；跨源 XLink 文档默认不会
  收到主清单凭据。`actuate="onRequest"`、MPD 级 XLink、XLink 元素带本地内容
  以及超过 8 层的嵌套都会被拒绝

## TODO / future work

没有未完成的 DASH 实现项。

不再计划：

- DRM（`ContentProtection`、CENC）。受保护清单会返回明确错误，见
  [ADR 0036](../../docs/adr/0036-drm-out-of-scope.md)
- chunk 级播放调度。chunked HTTP 响应会边到达边写入磁盘，
  `availabilityTimeOffset` 控制分片请求时机；shaul 是文件下载器而非播放器，
  见 [ADR 0037](../../docs/adr/0037-low-latency-segments.md)

输出扩展名：WebM Representation 为 `.webm`，其余为 `.mp4`。`--output` 优先。

## 说明

- 后端在下载时重新抓取清单，并用其 SHA-256、选中的 Representation id 和
  分片数量作为续传指纹。
- 已完成分片存放在 `<output>.shaul.dash.parts/`，通过
  `<output>.shaul.part` 拼接；成功后删除临时目录。已完成或已取消任务遗留的
  目录及拼接 `.part` 可由 `shaul clean --orphans` 清理。
- 使用 `--remux-periods` 时，每个静态 Period 下载到
  `<output>.shaul.dash.parts/period-NNNNN/`（音轨在
  `period-NNNNN.audio/`），生成 `period-NNNNN.<ext>`，最后由 ffmpeg 拼接为
  最终输出。
- 缩略图与字幕分片同样下载到 `<output>.shaul.dash.parts/` 下，主输出写完后
  移动到各自的 sidecar 位置。续传会复用已完成的 sidecar 分片。
- 跨源清单和分片 URL 默认剥离敏感请求头，除非开启
  `allow_cross_origin_auth`。
- 当清单使用独立音频 AdaptationSet 时，视频 Representation 会产出无音轨的
  视频文件。
- 静态多 Period 清单通过 `SelectedRepresentation.parts` 暴露每个 Period 的
  init/分片；后端把公共 init 写一次，再顺序拼接扁平分片。
- 动态录制每次都从新的临时目录和当前窗口开始。constant-duration 录制优先用
  `publishTime` 作为参考时钟（缺失时用本机时钟），从 live edge 开始，并用
  `timeShiftBufferDepth`（或 30 秒的回看）判断分片是否过期。取消或失败会
  保留已录分片供检查；`clean --orphans` 也会清理失败动态任务的临时文件。输出
  只在录制停止后一次性收尾。

## 文档

- [项目 README](https://github.com/hushink/shaul/blob/main/README.zh-CN.md)
- [DASH ADR](https://github.com/hushink/shaul/blob/main/docs/adr/0016-dash-backend.md)
- [直播 ADR](https://github.com/hushink/shaul/blob/main/docs/adr/0018-dash-live.md)
- [常量时长直播 ADR](https://github.com/hushink/shaul/blob/main/docs/adr/0019-dash-live-constant-duration.md)
- [多 Period ADR](https://github.com/hushink/shaul/blob/main/docs/adr/0020-dash-multi-period.md)
- [FAQ](https://github.com/hushink/shaul/blob/main/docs/faq.md)
- [API reference](https://docs.rs/shaul-dash)
