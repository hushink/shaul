# 低延迟分片（LL-DASH/LL-HLS）取舍

## Context

低延迟流把媒体拆成更小的块：

- LL-DASH 依赖 `availabilityTimeOffset`（`availabilityTimeComplete` 可为
  false），分片在仍以 chunked transfer 产出时就可以开始请求；
- LL-HLS 用 `#EXT-X-PART`、`#EXT-X-PRELOAD-HINT`、`#EXT-X-PART-INF` 和
  blocking playlist reload，把媒体拆成 part。

shaul 是文件下载器，不负责播放。需要判断“块级”支持对最终文件是否有价值。

## Decision

- DASH：
  - `availabilityTimeOffset` 已实现，后端会在分片对播放器可用时立即请求；
  - HTTP 响应按流式写入磁盘，服务器用 chunked transfer 边产出边发送时，
    请求会在传输完成时结束，不需要额外解析 CMAF chunk；
  - 不实现 chunk 级调度或 `availabilityTimeComplete=false` 的提前完成语义；
    若服务器在分片未完成时关闭响应，现有重试逻辑会重新请求。
- HLS：
  - 解析 `#EXT-X-PART`（`URI`、`DURATION`、`BYTERANGE`、`INDEPENDENT`、
    `GAP`、AES-128 key 继承）和 `#EXT-X-PART-INF:PART-TARGET`；
  - 直播录制以 part 为块：按 URI 去重、按出现顺序拼接；当完整分片出现且已录
    part 的总时长覆盖分片时长时跳过完整分片；若 part 不完整（轮询遗漏或
    窗口跳跃），回滚该 sequence 已录 part 并下载完整分片，保证最终字节完整；
  - 轮询间隔优先使用 `PART-TARGET`（限制在 0.05–60 秒），否则沿用
    `TARGETDURATION`；
  - 解析 `#EXT-X-SERVER-CONTROL:CAN-BLOCK-RELOAD=YES`。支持时，下一次媒体
    playlist 请求携带 `_HLS_msn`/`_HLS_part`：指向下一个未录制的 part；若当前
    playlist 的 part 已全部录制，则请求下一个 part 索引（服务端用完整分片替代
    时同样会满足）。blocking 请求失败时回退为普通请求；
  - 解析 `#EXT-X-SERVER-CONTROL:CAN-SKIP-UNTIL`；存在时请求携带
    `_HLS_skip=YES`。delta playlist 的 media sequence 是显式的，录制器只依赖
    已见 sequence/part 去重；若跳过的窗口包含未录制的分片，sequence 连续性
    检查会报错而不是静默丢失；
  - `#EXT-X-PRELOAD-HINT` 只忽略而不下载（part 尚未生成）；
  - 交替音轨使用同一套 part 录制/回滚逻辑，其 playlist 刷新同样携带
    blocking/skip 参数；音视频窗口保持在 part 边界。
- DASH 不实现 chunk 级调度或 part 级拼接；若后续需要更低的首字节延迟或
  chunk 级语义，应单独设计状态机并补充 fixture。

## Consequences

- HLS 直播录制可获得 part 级延迟；完整分片回退保证最终文件不含缺口或重复。
- 支持 blocking reload / delta updates 的服务端可减少空轮询和清单体积；
  不支持时仍按 `PART-TARGET` 轮询并返回完整清单。不引入 PRELOAD-HINT 竞态。
- DASH 服务器若不支持提前请求，仍按普通分片工作；chunk 级调度仍不存在。
- 需要“边播边下”或对视频/音频都做 part 级同步的用户应使用播放器或独立
  工具。
