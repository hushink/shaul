# DASH Period 转码

## Context

`--remux-periods` 把每个静态 Period 下载到独立目录，再用 ffmpeg concat
demuxer 做流拷贝。如果 Period 的 codecs 不一致（例如广告段使用不同编码），
流拷贝无法拼接，用户只能手动下载单个 Period。DASH crate README 将“必须重新
编码的 Period codecs”列为后续项。

## Decision

- 新增 `TaskOptions::transcode_periods` 与 CLI `--transcode-periods`；该选项
  隐含 `--remux-periods`，后端在选择 Representation 时把二者视为同一许可。
- `Remuxer` trait 新增带默认实现的
  `transcode_periods(inputs, output, format)`，默认调用 `concat_periods`。
  自定义 remuxer 不需要改动即可继续工作；测试中的 fake remuxer 也保持原样。
- `FfmpegRemuxer` 复用 concat 列表与进程执行逻辑，只替换编码参数：
  - MP4：`libx264`（`veryfast`、CRF 20）+ AAC 192k；
  - WebM：`libvpx-vp9`（CRF 30、`-b:v 0`）+ libopus 160k。
- 转码在 `spawn_blocking` 中执行，失败时删除 `.part` 并返回 ffmpeg 的错误；
  不会静默回退到流拷贝，避免输出 codecs 不一致。
- 需要用户安装包含对应编码器的 ffmpeg；`SHAUL_FFMPEG` 仍可覆盖可执行文件。

## Consequences

- 不兼容 Period 可以端到端拼接，代价是重新编码带来的 CPU 开销、质量/体积变化
  和明显更慢的处理时间。
- 不自动探测或选择 codec：目标 codec 由输出容器决定，保持可预测；需要其它
  codec 的用户可自行下载单个 Period 或使用外部工具。
- 流拷贝仍是默认路径；本次改动不影响已有 `--remux-periods` 行为。
