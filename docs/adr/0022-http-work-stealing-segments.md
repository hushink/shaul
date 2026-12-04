# HTTP 分段下载的工作窃取与有界请求

## Context

`shaul-http` 的分段传输曾把缺失区间按 `segment_size` 切块后放进 FIFO 队列，
每个 worker 领取一块并一直下载到该块结束。这样做有两个问题：

- 慢连接领取大块后会长时间占用该块，其他 worker 完成后无法接管剩余字节，
  队尾延迟由最慢的连接决定；
- 断点续传只在整块完成后才写入检查点，取消时可能丢掉整块的进度。

`connections = 1` 时后端本来就使用单流路径，不经过分段队列。

## Decision

分段传输改为共享工作表 + 有界请求：

1. `SegmentTable` 把 `missing_ranges` 的结果按 `segment_size` 切成 piece，
   用最大堆保存；worker 领取“剩余长度最大、起点最小”的 piece。
2. worker 每次只请求 `slice = min(piece 剩余, slice_size)`。初始
   `slice_size = 256 KiB`；每次完成后按“实测吞吐 × 1 s”调整，下限
   64 KiB、上限 `segment_size`。快链路上第一个请求之后立即放大到整段，
   慢链路上稳定在约 1 秒的数据量。
3. 每个 slice 完成后先 `sync_all`，再在检查点锁内写入 resume manifest，
   然后才把字节计入完成量；未完成的尾部通过 `release(Some(tail))` 放回工作表，
   worker 重新领取。空闲 worker 因此可以接管慢连接留下的尾部。
4. worker 数量固定为 `connections`，即使初始 piece 更少；多出的 worker
   在表上等待，直到尾部被归还。
5. 取消、`RangeBroken`、致命错误都会把仍持有的区间还回工作表并递减活动计数；
   `RangeBroken` 的单流回退、连接预算、限速与校验逻辑保持不变。

不变式：

- 每个缺失字节恰好属于一个 piece，且同一时刻只被一个 worker 持有；
- `remaining` 只统计已持久化并写入 manifest 的字节，归零即完成；
- 任一退出路径都必须释放活动计数，否则等待者会永久阻塞；
- `connections = 1` 继续走单流路径。

## Consequences

- 慢链路的请求数增加，但每个请求约 1 秒、至少 64 KiB，队尾不再被整段拖住；
- 检查点更频繁，resume manifest 中会出现非 `segment_size` 对齐的区间；
  `missing_ranges` 本就能处理任意区间，无需迁移旧 manifest；
- 快链路的请求数接近每段一次（首请求探测后立即放大），不会明显增加开销；
- 没有公开 API 变化，`TaskOptions`、配置项与任务级参数不受影响。

新增 `shaul-testserver`（`publish = false`）作为测试基础设施：按偏移确定性
生成内容、注入状态码/截断/限速/重定向/认证等故障，并记录每个请求的
Range、连接 id、并发度与耗时，用于验证切片、偷取和续传行为。
