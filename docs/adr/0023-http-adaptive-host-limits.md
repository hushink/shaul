# HTTP 每主机自适应连接上限

## Context

`shaul-http` 之前用静态 `ConnectionBudget` 限制活动请求数：全局
`download.global` 与每主机 `download.per_host_active`。当某个主机返回
429/503、请求超时或连接被重置时，所有 worker 仍会以配置的并发继续重试，
容易放大限流并拖慢其他任务。

## Decision

全局上限保持静态；每个主机的并发上限改为可学习的值：

- 初始 `limit = download.per_host_active`，健康主机的默认并发不变。
- 可重试失败（5xx、408、429、连接/请求超时、body 流错误）使
  `limit = max(1, limit / 2)`。
- 每次减半后进入指数冷却（1 秒起，翻倍，最多 30 秒）；同一冷却窗口内的
  重复失败不再继续减半，避免一次故障被多个 worker 重复惩罚。
- 冷却结束后的每次成功请求使 `limit += 1`，直到回到配置上限；恢复是渐进的，
  不会瞬间重新打满。
- 每个 `ConnectionPermit` 只记录一次结果（成功或失败）；取消或未报告结果的
  drop 视为中性。等待全局配额时取消，必须归还已预占的 host 槽位。
- 空闲 host 状态按数量上限与 TTL 清理，避免主机很多时 map 无限增长。

失败信号来自探测、分段请求、probe 数据流以及单流
`download_range`/`download_whole`；每次请求通过 `ConnectionPermit` 只记录一次
成功或可重试失败。

## Consequences

- 健康主机行为不变；故障主机会自动降并发并在恢复后逐步升回。
- 全局并发语义、`TaskOptions.connections` 和限速器不变。
- 学习状态是进程内的，不做持久化；重启后从配置上限开始。
- 退避常量目前是内部策略，不暴露为新配置键；如需要再增加配置项。
