# TaskHandle 与运行中控制

## Context

引擎的 `pause`/`cancel`/`resume` 只能通过 `DownloadEngine` 调用，调用方无法
为单个任务保留一个轻量句柄；运行中的连接数、任务限速也固定在启动时的
`ResolvedOptions` 快照里。Prism 等下载库提供运行中调整并发与限速的能力，
用于交互式下载器与长期运行的服务。

## Decision

- `shaul-core` 新增 `TaskControl`（连接上限、任务限速、变更通知）和
  `EventSink` 中的按任务注册表；后端通过 `request.events.control(task_id)`
  读取。
- `DownloadEngine::run_task` 在缺少控制时按解析后的任务参数注册默认控制，
  因此不调用 `handle` 的旧代码行为不变。
- `DownloadEngine::handle(id)` 返回可克隆的 `TaskHandle`，提供：
  - `status()`、`subscribe()`；
  - `pause()`/`cancel()`/`resume()`（与引擎方法共享实现）；
  - `set_connections()`、`set_rate_limit()` 与对应读取器。
- 后端接入：
  - HTTP 任务限速使用 `RateLimiter::shared`，每次预约都读取当前原子值；
    0 表示不限速，可在传输过程中开启、调整或关闭。
  - HTTP 分段 worker 在每次领取区间前检查连接上限；降低上限会暂停多余
    worker，提高上限会唤醒它们。worker 池大小在任务启动时按
    `TaskOptions.connections` 创建，因此超过该池的增大在下次运行时生效。
  - FTP 单流/多连接限速使用 `RateLimiter::shared` 或
    `min_with_shared(global, task)`；多连接 worker 同样在领取 chunk 前检查
    连接上限，队列为空时安全退出。
- 控制状态只存在于进程内，不写入 sidecar；任务完成后句柄仍可读取状态，
  但 `resume` 只把任务改回 Pending，实际启动仍需调用 `engine.run_task`。

## Consequences

- 现有 API 行为不变；新增项均为 additive。
- 交互式调用方可以实时降速/升速、降低并发并观察单任务事件。
- 提高连接数受启动时的 worker 池限制；如需任意增大，下一次运行使用新的
  `TaskOptions.connections`。
- 控制注册表按任务保留在引擎生命周期内；任务数量很大时内存占用与任务数
  成正比，可接受。
