# 源键控输出缓存（DASH/HLS 点播）

## Context

内容寻址缓存以“期望 checksum”为键，只有在调用方提供 checksum 时才能命中。
DASH/HLS 点播的最终文件由清单动态决定，通常没有预先知道的整文件 checksum，
因此每次重新下载都会重新抓取全部分片并重新拼接/混流。

## Decision

- `ContentCache` 新增源键控条目：
  - 条目位于 `<root>/index/<key-hash 前两位>/<key-hash>.<输出 sha256>`；
  - 键是任意字符串，缓存内部用 SHA-256 归一化；
  - 查找时重新计算输出 SHA-256 并与文件名比对，损坏条目删除并按未命中处理；
  - `ensure_cache_layout` 允许 `index/`，因此 `stats`/`prune`/`clear` 无需特殊
    分支即可统计和清理这些条目。
- DASH 点播在拼接成功后写入键控条目，键由以下内容组成：
  - `shaul` 版本（转码/拼接行为变化时自动失效）；
  - 清单 SHA-256（`ResumeState.fingerprint`）；
  - 选中的 Representation、分片数量、可选音轨及其分片数量；
  - 是否 remux 以及 `--transcode-periods`。
  key 使用 `dash:v1:<version>:<transcode>:<resume-state>`。
- HLS 点播同理，键由视频/音频 playlist 指纹、分片数量、输出扩展名与版本组成：
  `hls:v1:<version>:<extension>:<resume-state>`。
- 仅在 `content_cache` 开启且 `verify != Disabled` 时启用；DASH 请求
  `--subtitles`/`--thumbnails` 时绕过（缓存只覆盖主输出）。直播路径不写入。
- 命中时把条目 hardlink/copy 到目标路径，发出 `FileStarted`/`Progress`、
  `shaul.cache.hits`/`bytes`，并以 `checksum_verified = true` 返回；插入时发出
  `shaul.cache.inserts`。
- 续传优先：已有匹配 resume 状态时继续下载分片，不查键控缓存。

## Consequences

- 重复下载同一 DASH/HLS 点播清单会跳过全部分片请求和 ffmpeg 拼接，直接得到
  校验过的输出；`shaul stats`/`clean --cache` 能看到并清理这些条目。
- 如果源站在不修改清单的情况下替换媒体内容，缓存会返回旧输出。清单指纹是
  失效依据；需要强一致时应关闭 `content_cache` 或使用新的清单 URL。
- 键包含 shaul 版本，升级后不会复用旧版本生成的输出。
- 命中后引擎仍会按返回的 checksum 写入普通 checksum 条目；同一缓存根内是
  hardlink，不会重复占用数据块（跨卷 copy 回退除外）。
