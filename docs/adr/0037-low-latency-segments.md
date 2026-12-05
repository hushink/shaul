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
  - 解析器仍忽略 `#EXT-X-PART`、`#EXT-X-PRELOAD-HINT`、`#EXT-X-SERVER-CONTROL`
    和 `#EXT-X-SKIP`；
  - 录制使用播放列表中的完整分片（`#EXTINF` + URI）。LL-HLS 播放列表在分片
    完成后仍会列出完整分片，因此最终文件内容完整，代价是比 part 级录制多
    等待一个分片的完成时间；
  - 不发送 blocking reload 查询参数，也不需要处理 delta updates。
- 本次不实现 part/chunk 级拼接。若后续需要更低的首字节延迟或尾部 part，
  应单独设计状态机并补充 fixture；当前取舍已记录在此。

## Consequences

- 文件内容正确、可续传/可清理；低延迟只影响录制启动和尾部延迟，不影响
  最终字节。
- 不引入 part 编号、PRELOAD-HINT 竞态、blocking reload 超时和 SKIP 合并的
  复杂度。
- DASH 服务器若不支持提前请求，仍按普通分片工作。
- 需要“边播边下”或秒级延迟的用户应使用播放器或独立工具。
