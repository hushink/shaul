# 层级 GCRA 限速

## Context

限速此前由 `RateLimiter` 的虚拟令牌桶实现，每个传输各自创建一个实例：

- HTTP 已经有 global/per-host/task 三层，但类型是 `shaul-http` 私有实现；
- FTP 用 `min_with_shared(global, task)` 把两个速率合并成一个 limiter，多个
  并发任务各自拥有全局层，实际总吞吐可以超过 `download.rate_limit`；
- ED2K 每个任务创建一个 `rate_limit_bps()` limiter，同样不跨任务聚合；
- 令牌桶没有突发容差，第一块数据之后立即按平均速率排队。

配置语义一直是“全局共享字节/秒”和“每主机共享字节/秒”，因此并发任务必须
共享同一层的调度，而不是各自按该速率运行。

## Decision

- `shaul-core::rate::RateLimiter` 采用 TAT（theoretical arrival time）形式的
  GCRA：每次预约推进同一个虚拟时间线，并发调用方共享聚合速率。
- 新增 `RateLimiter::with_burst(rate, burst_bytes)`，按 GCRA 容差允许初始突发；
  `new`/`shared`/`min_with_shared` 保持零容差，行为不变。
- 新增 `shaul-core::rate::RateLimiters`，固定三层：global、per-host、per-task。
  `reserve` 在每一层预约并等待最长的结果，因此在任何一层都不会超速。
- HTTP 保留自己的运行时注册表，但直接复用 core 的 `RateLimiters`
  （`shaul-http::rate` 只做 re-export，原有测试不变）。
- FTP 与 ED2K 各自新增按后端实例共享的注册表：
  - global limiter 按速率值缓存，跨任务共享；
  - FTP 的 per-host limiter 按主机缓存并随配置速率更新；
  - task limiter 按 `TaskId` 缓存，同一任务的多个文件/多个 peer 共享；
  - 引擎注册了 `TaskControl` 时，任务层读取其原子速率，支持运行中改速。
- BitTorrent 继续使用 librqbit 会话级限速；Hub 复用 HTTP 后端，自动获得层级
  限速。

## Consequences

- `download.rate_limit` 与 `download.per_host_rate_limit` 在 HTTP、FTP、ED2K
  后端内成为真正的聚合上限；标准 facade 每个后端实例一个，因此等价于进程内
  全局。
- 任务结束后 task limiter 仍保留在注册表，内存随任务数增长；与 HTTP 现有行为
  一致，后续可由引擎注销钩子清理。
- 突发容差默认关闭，现有吞吐与测试窗口不变；嵌入方可按需启用。
- 未覆盖 BitTorrent 的跨后端聚合：其限速仍由 librqbit 的会话配置决定。
