# shaul

[![CI](https://github.com/hushink/shaul/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/hushink/shaul/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/shaul.svg)](https://crates.io/crates/shaul)
[![docs.rs](https://docs.rs/shaul/badge.svg)](https://docs.rs/shaul)
[![MSRV](https://img.shields.io/badge/MSRV-1.95-blue)](https://github.com/hushink/shaul/blob/main/Cargo.toml)
[![License](https://img.shields.io/badge/license-Apache--2.0-blue)](https://github.com/hushink/shaul/blob/main/LICENSE)

[English](README.md) | **简体中文**

可续传、可插拔的 Rust 下载引擎 —— 用一套 API 处理 HTTP(S)、HLS、DASH、
Hugging Face、ModelScope、BitTorrent、FTP、ED2K 与可选 Xet。

shaul 把分片传输、安全续传、校验、解压、持久队列和可选内容寻址缓存组合在
一组可替换组件之后。你可以把它作为库嵌入应用，也可以直接使用 `shaul` 命令。

> [!NOTE]
> CLI 默认启用 BitTorrent、ED2K、FTP、HLS、DASH 与 Xet。库用户从默认 feature
> 开始，按需启用 `features = ["bt"]`、`["ed2k"]`、`["ftp"]`、`["hls"]`、
> `["dash"]` 和/或 `["xet"]`。

## 为什么选择 shaul

- **一套模型处理多种协议。** `LinkParser` 把输入解析为与协议无关的
  `Resource`；`Router` 选择第一个能处理它的后端；`DownloadEngine` 负责
  任务、状态与持久化。
- **续传会校验前提。** 续传 manifest 记录字节区间、校验值和 validator。`ETag`、
  `Last-Modified` 或文件大小发生变化时会安全地重新开始；服务器忽略 `Range`
  时自动回退单流。
- **面向大型模型仓库。** Hugging Face / ModelScope 快照支持 revision、
  include/exclude glob、provider 凭据和可选 provider 缓存；多文件任务可以
  并发下载。
- **生产控制。** 全局、单主机和单任务限速，活动连接预算，代理，兼容镜像
  回退，以及按优先级调度的持久队列。
- **可扩展。** Parser、Backend、TaskStore、Finalizer 与解压器都是 trait，
  不依赖不稳定的动态插件 ABI。

## 工作原理

```text
Link -> LinkParser -> Resource -> Router -> DownloadBackend
                                   |
                            DownloadEngine
                                   |
                     Task -> FileItem -> Segment / Piece
                                   |
                    Finalizer: merge -> verify -> extract -> rename
```

Parser 负责理解输入格式；Resource 以协议无关的方式描述文件；Router 选择后端；
DownloadEngine 负责任务状态、重试、checkpoint 与 finalizer。

## 安装

### CLI

```console
$ cargo install shaul-cli
```

预编译包与安装脚本附在
[`shaul-cli` 的 GitHub Releases](https://github.com/hushink/shaul/releases) 中。

### 库

```toml
[dependencies]
shaul = "1.4"
```

按需启用协议支持：

```toml
[dependencies]
shaul = { version = "1.4", features = ["bt", "dash", "ed2k", "ftp", "hls", "xet"] }
```

`shaul` 默认不启用任何可选协议；所有协议 feature 都需显式开启。

## 快速开始

### 使用 CLI

```console
# 直链：续传与校验
$ shaul download https://example.com/model.bin \
      --checksum sha256:<hex> --connections 8

# 向返回文件的 API 发送 POST 请求体
$ shaul download https://example.com/api/export \
      --method POST --data '{"id":42}' \
      -H 'Content-Type: application/json'

# HLS：默认最高码率，分片拼接成一个文件
$ shaul download https://example.com/video/master.m3u8 --connections 8
$ shaul download https://example.com/video/master.m3u8 --include '*1080*'

# HLS 直播：录到时长或分片上限（出现 ENDLIST 也会提前结束）
$ shaul download https://example.com/live/index.m3u8 --live-duration 10m
$ shaul download https://example.com/live/index.m3u8 --live-segments 300

# DASH：从静态点播 MPD 中选择最高码率视频 Representation
$ shaul download https://example.com/video/manifest.mpd --connections 8
$ shaul download https://example.com/video/manifest.mpd --include '*1080*'

# DASH 直播：有界录制动态清单
$ shaul download https://example.com/live/manifest.mpd --live-duration 10m
$ shaul download https://example.com/live/manifest.mpd --live-segments 300

# 供 Agent 客户端使用的 Model Context Protocol 服务（stdin/stdout 上的 JSON-RPC）
$ shaul mcp

# Hugging Face 仓库快照
$ export HF_TOKEN=hf_...
$ shaul download https://huggingface.co/org/repo \
      --revision main --include '*.safetensors' --cache

# ModelScope 仓库快照
$ export MODELSCOPE_API_TOKEN=...
$ shaul download https://modelscope.cn/models/org/repo

# BitTorrent
$ shaul download 'magnet:?xt=urn:btih:<info-hash>&dn=example'
$ shaul download ./example.torrent --include '*.mkv' --dir ./media

# FTP；以 / 结尾的 URL 会递归下载目录
$ shaul download ftp://user:password@example.com/pub/file.bin --dir ./downloads
$ shaul download ftp://user:password@example.com/pub/ --dir ./downloads

# ED2K：先登记服务器，再下载 ed2k:// 文件链接
$ shaul ed2k add-server 'ed2k://|server|1.2.3.4|4661|/'
$ shaul download 'ed2k://|file|example.bin|123456789|<ed2k-hash>|/'

# 代理、全局/单主机限速
$ shaul download https://example.com/file.bin \
      --proxy socks5://127.0.0.1:1080 \
      --limit 10MiB --per-host-limit 5MiB

# 持久队列
$ shaul add --input-file links.txt
$ shaul run --limit 50MiB
$ shaul list --status pending
$ shaul status <id 或后缀>
$ shaul pause <id> <id>     # 一个或多个 id
$ shaul pause --all         # pending、running、paused
$ shaul resume --all        # paused、failed
$ shaul cancel --all        # pending、running、paused
$ shaul resume <id>         # 运行中的 worker 约 500ms 内感知

# 诊断、统计与清理
$ shaul doctor
$ shaul stats
$ shaul clean --finished --cache
```

### 嵌入库

```rust
use shaul::{Config, Link, TaskOptions};
use std::path::PathBuf;

#[tokio::main]
async fn main() -> shaul::Result<()> {
    let (engine, _store) = shaul::default_engine(Config::default())?;

    let options = TaskOptions {
        connections: Some(8),
        extract: Some(true),
        ..TaskOptions::default()
    };

    let task = engine
        .add(
            Link::new("https://example.com/data.tar.gz")?,
            PathBuf::from("./downloads"),
            options,
        )
        .await?;

    engine.run_task(task.id).await?;
    Ok(())
}
```

`default_engine` 注册 Hub 与直链 HTTP 的 parser/backend。启用
`bt`、`ed2k`、`ftp` 和/或 `xet` 可加入对应后端。通过 `engine.subscribe()`
订阅类型化进度事件；不想自己持有 Tokio runtime 时使用
`default_blocking_engine`。

## 支持的输入

| 输入 | 示例 |
| --- | --- |
| HTTP(S) 直链 | `https://example.com/file.bin` |
| HLS | `https://example.com/video/master.m3u8` |
| DASH | `https://example.com/video/manifest.mpd` |
| Hugging Face | `hf://org/repo`、`hf://datasets/org/repo`、仓库 URL |
| ModelScope | `ms://org/repo`、`ms://datasets/org/repo`、仓库 URL |
| BitTorrent | 磁力链、40 位 v1 info hash、本地 `.torrent` |
| ED2K | 带大小与 ED2K 哈希的 `ed2k://` 文件链接 |
| FTP | `ftp://user:password@example.com/path/file.bin`、`ftps://…`（显式 TLS）或 `ftpsi://…`（隐式 TLS） |
| 自定义协议 | `ResourceKind::Custom { protocol }` + 自定义 parser/backend |

Hugging Face / ModelScope 链接支持 `--revision`、`--include` 与
`--exclude`；`--revision` 会覆盖 URL 中携带的 revision。仓库 HTTPS URL 也接受
`/tree/<rev>`、`/blob/<rev>/<path>` 和 `/resolve/<rev>/<path>` 形式。HLS 与
DASH 链接用 `--include`/`--exclude` 选择变体或 Representation。

## 核心能力

### 传输

- HTTP 分片下载：工作窃取式区间队列与自适应分片大小。
- 安全续传：`ETag`、`Last-Modified` 与大小 validator；显式处理 `416`；
  服务器忽略 `Range` 时回退单流。
- 兼容镜像回退：镜像必须通过大小与 validator（或 checksum）检查才会使用。
- HTTP/HTTPS/SOCKS5 代理与 `NO_PROXY`；全局、单主机和单任务限速；
  跨任务/单主机的活动请求预算。
- 非 GET HTTP 请求（`POST`、`PUT`、`PATCH` 等）与可选请求体，支持
  `--data-file`。这类请求按单请求发送，不分片、不续传、不使用镜像。
- 多文件任务通过 `file_jobs` 并发下载。

### HLS

- HTTP(S) `.m3u8` master/media playlist。默认选择最高码率变体；可用
  `--include`/`--exclude` glob 匹配 `NAME`、`RESOLUTION`、`BANDWIDTH`、
  `CODECS` 或 URI 选择其他变体。
- 分片通过共享 HTTP 栈并发下载，代理、认证、超时、重试、限速和连接预算都生效。
- 支持 AES-128 加密分片，包括密钥轮换、显式 IV 和按 media sequence 推导的
  IV。密钥在运行时获取，只驻留内存，不写入任务存储。
- 支持 `#EXT-X-BYTERANGE` 分片和 init map，包括隐式偏移。
- 分片级续传：用 playlist 的 SHA-256 校验 `<output>.shaul.hls.parts/` 中已完成
  的分片。
- 直播 media playlist 可用 `--live-duration` 或 `--live-segments` 录制。后端
  按 `#EXT-X-TARGETDURATION` 轮询，只记录新的 media sequence，达到上限或出现
  `#EXT-X-ENDLIST` 时停止。新分片按 `--connections` 并发下载。直播录制不支持
  续传。
- 低延迟 playlist 会按顺序录制 `#EXT-X-PART`，按
  `#EXT-X-PART-INF:PART-TARGET` 轮询，并在服务器声明
  `CAN-BLOCK-RELOAD=YES` 时使用 `_HLS_msn`/`_HLS_part` blocking 请求。完整
  分片到达时若 part 未录完会回滚该分片的 part，保证输出无缺口、无重复。
  `#EXT-X-PRELOAD-HINT` 会被忽略。
- 支持 TS，以及带单个 `#EXT-X-MAP` 的 fMP4。暂不支持 SAMPLE-AES。

### DASH

- HTTP(S) `.mpd`：静态（`type="static"`）与动态（`type="dynamic"`）清单均
  支持一个或多个 Period。默认选择最高码率的视频 Representation；可用
  `--include`/`--exclude` glob 匹配 `id`、`mimeType`、`codecs`、`lang`、
  分辨率和 `bandwidth`。
- 支持 `SegmentTemplate`（`$Number$`、`$Time$`、`$RepresentationID$`、
  `$Bandwidth$`、constant duration、`endNumber` 或 `SegmentTimeline`）、
  `SegmentList`，以及 `SegmentBase`/BaseURL 单对象 Representation。存在
  `SegmentBase@indexRange` 时，会用 Range 请求抓取 `sidx` 并展开为字节范围
  子分片，包括 `Initialization` 范围。
- BaseURL 沿 MPD → Period → AdaptationSet → Representation 继承；字节范围复用
  精确 `Range` HTTP 路径。
- init 与媒体分片通过共享 HTTP 栈并发下载，拼接为一个 `.mp4` 或 `.webm`
  文件。点播续传由 MPD SHA-256、Representation id 和分片数量共同保护。
- 静态多 Period 清单在 MIME/codecs 一致、且所有 Period 都没有 init 或使用
  同一 init 时按顺序拼接；公共 init 只写一次。Period 互不兼容时，可用
  `--period <id|1 起始索引>` 只下载其中一个 Period（视频和，在启用
  `--mux-audio` 时的同一 Period 音轨），或用 `--remux-periods` 分别下载
  每个 Period，再通过外部 `ffmpeg` 流拷贝拼接。流拷贝无法拼接的 codecs 可用
  `--transcode-periods` 先重新编码为 H.264/AAC（MP4）或 VP9/Opus（WebM），
  该选项隐含 `--remux-periods`。
- 独立音频 AdaptationSet 可通过外部 `ffmpeg` 以 `--mux-audio` 混流；
  `--audio-include`/`--audio-exclude` 用于选择音轨。
- `--subtitles` 把静态文本 AdaptationSet 下载为
  `<output>.<lang>.<ext>`（`vtt`、`ttml`、`srt` 等）sidecar 文件，跨 Period
  按 AdaptationSet id 或语言匹配；指定 `--period` 时只选择该 Period 的字幕轨。
- `--thumbnails` 把静态图片 AdaptationSet 下载到 `<output>.thumbnails/`，
  每个分片保存为独立的 `NNNNN.jpg`/`.png`/`.webp` 文件；多个图片轨使用
  `<output>.thumbnails.<label>/`。sidecar 输出遵循 `--overwrite`/`--rename`，
  其分片计入全局分片预算。
- `--mirror` URL 作为 DASH 备用清单源：先尝试主清单，分片相对于成功的清单
  解析；跨源镜像默认不会收到主清单的自定义头或凭据。
- Period、AdaptationSet、Representation 上的 `xlink:href` 会在加载清单时
  解析；相对 URL 以引用它的文档为基准。
- 动态（直播）清单在 `SegmentTemplate` + `SegmentTimeline`，或
  constant-duration `SegmentTemplate` + `availabilityStartTime` 下可用
  `--live-duration` 或 `--live-segments` 录制。后端按 `minimumUpdatePeriod`
  轮询、按 presentation time 去重，达到上限、清单变为静态或 Period 结束时
  停止。constant-duration 录制从 live edge 开始，用 `publishTime`（缺失时用
  本机时钟）计算可用窗口；`availabilityTimeOffset` 会提前分片可用时间，
  `--live-from-start` 改为从 DVR 窗口起点录制。新分片按 `--connections`
  并发下载。动态录制不支持续传。
- 暂不支持 DRM（`ContentProtection`）与 DASH 低延迟分块传输。

### ED2K

- `ed2k://|file|...` 文件链接：eD2K 服务器 TCP 登录、文件源查询、peer 直连
  下载，以及只收不发的 SX2 源交换。
- 使用 eMule Red 变体 ED2K 哈希与 part 哈希校验数据。链接带 AICH 根时按 AICH
  树校验；损坏数据定位到 184,320 字节块，通过 `OP_AICHREQUEST` 块级修复。
- 续传逐 part 复核 MD4/AICH 哈希；完整临时文件可完全不联网直接完成。
- 接受 peer 发来的 zlib 压缩文件分片（`OP_COMPRESSEDPART` /
  `OP_COMPRESSEDPART_I64`），解压后按 MD4/AICH 校验；本客户端从不发送压缩
  数据或压缩控制包。
- 严格仅下载：拒绝一切上传请求，不向服务器或 peer 发布文件，也从不发送源交换
  应答。
- 服务器来自 `[ed2k]` 配置（`servers` / `server_list`），不内置任何服务器。
  `shaul ed2k add-server` 与 `shaul ed2k update-serverlist` 显式管理列表。
- 支持 IPv4 与 IPv6 peer 以及配置的 IPv6 服务器直连。链接源可写
  `[2001:db8::1]:4662`，服务器链接和 `servers` 配置也接受 IPv6。LowID
  回调、SX2 源交换、`server.met` 条目与 Kad 仍仅支持 IPv4。配置可达监听
  端口时通过服务器回调连接 LowID peer；SX2 提供 peer user hash 时支持
  eMule CryptLayer 混淆；server.met 声明 `ST_TCPPORTOBFUSCATION` 的服务器
  使用 768 位 Diffie-Hellman 握手上线；配置的服务器也会通过 UDP 查询源。
- 只读 Kad（Kademlia DHT）：加载 eMule `nodes.dat`（v1/v2/v3）和/或
  bootstrap 种子，沿文件哈希向 DHT 靠近，并向最近的节点查询源。发出的请求
  使用 Kad2 UDP 混淆，也接受 zlib 压缩的 Kad 响应。从不写入 Kad：不发布源、
  关键词、注释，也不应答任何 Kad 请求。

### 校验与后处理

- SHA-256、SHA-512、SHA-1、MD5 校验；自动识别 provider checksum 与常见
  HTTP digest 头。
- 先校验再解压；损坏的压缩包不会被展开。
- 支持 zip、tar、tar.gz、tar.zst、gzip、zstd；路径穿越防护、原子替换与
  解压膨胀限制。
- 可通过 `ArchiveExtractor` 接入自定义压缩格式。

### Hub 与可选 Xet

- Hugging Face / ModelScope 快照下载，token 来自环境变量或官方凭据文件。
- 可选 HF 兼容 / ModelScope 缓存，优先硬链接，失败时复制。
- 可选 Xet：带 `xetHash` 的 Hugging Face 文件走 Xet CAS；token 或协议失败
  自动回退普通 HTTP。可用 `--no-xet`、`hub.xet = false`、
  `SHAUL_HUB_XET=0` 或 `HF_HUB_DISABLE_XET=1` 关闭 Xet。Xet 在重建块完成
  前按网络已传输字节数估算进度。文件传输使用 HTTP/1.1，避免部分 CDN 对
  HTTP/2 多路复用 Range 请求限速；慢镜像上可组合 `--no-xet -n 16`。Xet 使用
  独立的 HTTP 栈，配置了代理、no-proxy 列表、自定义 CA 或限速时会回退到
  HTTP 后端；配置的连接/读取超时对 Xet 生效。下载 URL 会在运行时按当前
  endpoint 重建，因此修改 `HF_ENDPOINT` 也会作用于已创建的任务。

### 队列与自动化

- 持久任务存储（默认 JSON sidecar，可选 SQLite），支持跨进程
  pause/resume/cancel；`shaul store migrate` 可在两种表示之间迁移已有队列。
- 可重载的运行时配置（`DownloadRuntime`）：重建所有后端，同时保留队列、
  续传 manifest 与事件订阅。CLI 通过 `--reload-on-change`（或 SIGHUP）在
  批次之间应用配置修改。
- 批量队列控制：`pause`/`resume`/`cancel` 支持多个 id 或 `--all`；
  `list --status` 按状态过滤。
- 优先级调度与带 jitter 的重试，重试可通过类型化事件观测。
- NDJSON、类型化事件、`tracing` span 与可插拔 telemetry。
- `doctor`、`stats`、`clean` 运维命令。

### 内容缓存

启用 `download.content_cache`（或 `--content-cache`）后，已知 checksum +
size 的文件可以从内容寻址缓存复用。命中会再次校验；只有校验成功后才会写入
缓存。可用 `shaul clean --cache` 按时间或总大小淘汰缓存；破坏性清理会拒绝
顶层布局不像内容缓存的目录。

## 配置

优先级：

```text
CLI 参数 > 配置文件 > 环境变量 > 默认值
```

配置文件与目录归 CLI 所有。库用户通过 `Config::builder()` 构造
`shaul::Config`，或自行反序列化；门面不读取文件或环境变量。

`shaul config path` 打印实际路径；`--config PATH` 或 `SHAUL_CONFIG` 可覆盖。
默认路径为 `~/.shaul/config.toml`，任务状态默认保存在 `~/.shaul/tasks`，
缓存默认位于 `~/.shaul/cache`。`shaul config init|show|get|set|edit` 管理配置。
未知键会被拒绝；配置文件以原子方式写入，在 Unix 上权限为 0600。
`config set` 会原地修改文件，保留注释和键顺序。

```toml
[download]
dir = "."
connections = 16
per_host = 16
per_host_active = 16
global = 64
segment_size = 8388608
rate_limit = 0
per_host_rate_limit = 0
file_jobs = 4
content_cache = false
# content_cache_dir = "/var/cache/shaul/content"
disk_space_check = true
resume = true
verify = "auto"        # auto | require | disabled
extract = false
# extract_dir = "/path/to/extract"
delete_archive = false

[network]
timeout_secs = 60
connect_timeout_secs = 15
retries = 5            # HTTP 传输
user_agent = "shaul/1.4.0"
allow_cross_origin_auth = false
# proxy = "http://127.0.0.1:8080"
# no_proxy = "localhost,127.0.0.1"
# ca_certificate = "/etc/ssl/certs/corporate-ca.pem"

[hub]
use_cache = false
# hf_cache = "/path/to/huggingface/hub"
# modelscope_cache = "/path/to/modelscope"
# hf_endpoint = "https://hf-mirror.com"
# modelscope_endpoint = "https://modelscope.cn"

[bt]
dht = true
trackers = true
listen = true
persistence = true
upload = false
# peer_limit = 50
# initial_peers = ["1.2.3.4:6881"]

# state_dir = "/path/to/tasks"

[headers]
# X-Test = "value"
# Authorization = "Bearer ${env:MY_TOKEN}"
```

将 `network.proxy` 设为空字符串（或传 `--proxy ""`）可禁用环境代理、直接连接。

常用环境变量包括 `SHAUL_CONFIG`、`SHAUL_DIR`、`SHAUL_STATE_DIR`、
`SHAUL_CONNECTIONS`、`SHAUL_RATE_LIMIT`、`SHAUL_PER_HOST_RATE_LIMIT`、
`SHAUL_FILE_JOBS`、`SHAUL_CONTENT_CACHE`、`SHAUL_CONTENT_CACHE_DIR`、
`SHAUL_DISK_SPACE_CHECK`、`SHAUL_PROXY`、`SHAUL_NO_PROXY`、
`SHAUL_CA_CERTIFICATE`、`HF_TOKEN` 与
`MODELSCOPE_API_TOKEN`。完整配置项可通过 `shaul config` 命令查看。

provider token 在运行时解析，不会写入任务存储。Unix 上文件存储的 sidecar 以
0600 权限创建。`--json` 输出会脱敏敏感 header，并去掉 HTTP 任务视图中的查询串。

## 关键语义

- HTTP 分片写入同一个预分配 `.part` 文件的不同偏移，不做“每片一文件”的合并。
- 非 GET 方法、或任何携带请求体的请求都按单请求处理：探测响应直接流式写入
  文件，请求只发送一次。这类任务不续传、不使用镜像，`POST`/`PATCH` 不会
  自动重试。`301`/`302` 会把 `POST` 改为 `GET`，`303` 会把所有非 `HEAD`
  方法改为 `GET`，`307`/`308` 保留方法和请求体。跨源 `307`/`308` 如果要
  转发请求体，需要开启 `allow_cross_origin_auth`。请求体支持 `${env:NAME}`
  占位符，`--json` 输出会对请求体脱敏。
- 续传默认开启。后端通过 `BackendCapabilities` 声明能力；不支持续传时，
  引擎丢弃旧 manifest 并从零开始。FTP 服务器拒绝 `REST` 时会自动从零重试。
- HLS 和 DASH 任务只产生一个输出文件。分片写入 `<output>.shaul.hls.parts/`
  或 `<output>.shaul.dash.parts/`，通过 `<output>.shaul.part` 拼接，成功后
  删除临时目录。续传是分片级的；playlist 或清单指纹变化会从零开始。
  `--mirror` 适用于 DASH 清单但不适用于 HLS playlist；最终输出的内容寻址缓存
  不适用。
  跨源 playlist/密钥/分片 URL 只保留安全允许列表中的请求头；自定义头和凭据
  默认剥离，除非开启 `allow_cross_origin_auth`。直播 HLS 和动态 DASH 每次都从新窗口开始，不支持
  续传；取消或失败会保留已录分片供检查，`clean --orphans` 也会清理失败直播
  任务的临时文件。AES-128 密钥在运行时获取且不落盘；加密分片
  先保存为 `.enc`，解密后的 `.bin` 用于续传和拼接。BYTERANGE 分片使用精确
  `Range` 请求；服务器忽略 `Range` 时退化为完整对象加前缀丢弃。
- `--verify` 要求存在校验值；`--no-verify` 关闭可选校验。BitTorrent piece
  校验由协议内部完成，并视为已校验。
- 解压默认关闭。先校验压缩包，再解压到临时目录，最后原子 rename。
  `--rename` 会为已存在的解压目标加后缀；`--no-delete-archive` 可覆盖配置中的
  删除行为。
- `--output` 用于单文件 HTTP/FTP/HLS/DASH/ED2K 直链；Hub 仓库和 BitTorrent
  请用 `--dir`，这两个后端会拒绝 `--output`。
- BitTorrent 默认严格只做 leech：禁止分片上传，完成后暂停，不常驻做种；需要
  下载期间响应对端时设置 `bt.upload = true`。目标位置
  已有文件时默认拒绝覆盖，需显式 `--force`；正常情况下续传由 librqbit 的
  持久化状态负责。
- 从 2.x 升级：Hub 与 BitTorrent 资源不再使用专属 `ResourceKind` 变体，旧
  sidecar 中 `kind` 为 `hub` 或 `bit_torrent` 的任务无法读取。无法读取的
  sidecar 会自动移动到 `<state_dir>/tasks/legacy/`，之后需要重新添加任务。
- ED2K 严格只下载，且只使用配置中的服务器列表：拒绝 peer 上传请求、从不发布
  文件，临时 part 写入 `<output>.shaul.ed2k.parts/`，完成后校验 Red ED2K
  哈希，链接带 AICH 根时同时校验 AICH。`--mirror` 与内容缓存不适用。

## 库文档

[库使用指南](docs/library.md) 覆盖配置、事件、持久队列、取消、阻塞 API、
telemetry 与 tracing，并附可直接运行的示例：

- [`library_basic`](crates/shaul/examples/library_basic.rs) —— 添加并运行单个任务
- [`library_events`](crates/shaul/examples/library_events.rs) —— 类型化事件流
- [`library_blocking`](crates/shaul/examples/library_blocking.rs) —— 同步 API
- [`library_queue`](crates/shaul/examples/library_queue.rs) —— 暂停/恢复与批量运行

新增协议时，实现 `LinkParser` 和/或 `DownloadBackend`，再用
`ParserRegistry` 组装 `Router`。参考
[扩展开发指南](docs/extending.md)、
[`custom_parser`](crates/shaul/examples/custom_parser.rs)、
[`custom_protocol`](crates/shaul/examples/custom_protocol.rs) 与
[`custom_extractor`](crates/shaul/examples/custom_extractor.rs) 示例。

## 文档

- [库使用指南](docs/library.md)
- [扩展开发指南](docs/extending.md)
- [续传与加固](docs/resume.md)
- [FAQ](docs/faq.md)
- [API 参考](https://docs.rs/shaul)
