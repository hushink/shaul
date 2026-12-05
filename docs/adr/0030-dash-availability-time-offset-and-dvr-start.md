# DASH availabilityTimeOffset 与 DVR 窗口起点

## Context

DASH constant-duration 直播此前只用 `publishTime`（或本机时钟）和
`availabilityStartTime` 计算可用窗口，忽略 `availabilityTimeOffset`。低延迟
清单会在分片名义结束时间之前就让分片可用，忽略该属性会推迟录制。录制起点
固定为按 `suggestedPresentationDelay` 调整后的 live edge，无法显式从
`timeShiftBufferDepth` 窗口起点补录。

## Decision

- 在 MPD、Period、AdaptationSet、Representation 和 SegmentTemplate 上解析
  `availabilityTimeOffset`（`xs:double` 秒，或 `INF`）。按 DASH 继承规则
  由近到远取值：SegmentTemplate → Representation → AdaptationSet → Period →
  MPD。
- constant-duration 的可用窗口按 `available = elapsed + offset` 计算，并
  夹在 Period 时长内；live edge 同样加上 offset 后再应用
  `suggestedPresentationDelay`。`INF` 表示整个 Period 可用，用 Period 时长
  界定窗口；没有 Period 时长时退回到 `elapsed`，避免生成无限分片列表。
- 新增 `TaskOptions::live_from_start` 与 CLI `--live-from-start`。首次轮询
  时从 DVR 窗口最旧的分片开始（`window_start()`），之后沿用现有的
  `next_number` 续录逻辑。
- HLS 直播本来就录制 playlist 当前窗口中的所有未见分片，因此该选项只影响
  constant-duration DASH；文档中明确这一点。
- SegmentTimeline 动态清单仍以清单列出的分片为准，`availabilityTimeOffset`
  只影响 constant-duration 的可用性计算。

## Consequences

- 低延迟 DASH 清单会按声明的提前量下载分片；`INF` 不再被静默忽略。
- 非法或负的 `availabilityTimeOffset` 在解析清单时报错。
- 动态多 Period 捕获中，每个新 Period 在启用 `--live-from-start` 时从自己的
  窗口起点开始。
- chunked CMAF（LL-DASH 分块传输）仍未实现；本次只处理清单级的可用时间与
  录制起点。
