# FTP 多连接分段下载

## Context

FTP 没有 HTTP Range 头，`shaul-ftp` 之前只用一条控制连接和一条数据连接顺序
下载，`REST` 仅用于从连续偏移续传。大文件无法利用 `connections`，慢链路
只能单连接串行。

FTP 的范围下载依赖 `REST <offset>` + `RETR`，且每个并发数据传输都需要自己
的控制连接。服务器对提前结束的 `RETR` 可能回复 `226`（到达 EOF）或 `426`
（客户端中止），协议层没有 `Content-Range` 可用来验证 offset。

## Decision

当以下条件同时满足时启用多连接：

- `TaskOptions.connections > 1`（解析后的值）；
- `SIZE` 成功且文件大于 0；
- 缺失区间按有效分块大小切分后至少有 2 块；
- `FEAT` 明确广告 `REST STREAM`。

有效分块大小沿用 HTTP 的规则：`min(segment_size, total / (4 × connections))`，
下限 64 KiB。每个 worker：

1. 独立建立控制连接，登录并切换到二进制模式；
2. 对起点大于 0 的 chunk 调用 `REST`，随后 `RETR`；
3. 只读取该 chunk 的字节数，定位写入 `.part`；
4. `sync_all` 后在检查点锁内把该区间写入 resume manifest；
5. 关闭数据和控制连接，不等待 `226/426`——不同服务器对提前结束的回复不同。

续传读取 `FileResume.completed` 的任意区间：多连接任务只调度缺失 chunk；
单流回退路径只使用从 0 开始的连续前缀并截断其后的数据。

如果 `FEAT` 没有广告 REST，保持原来的单流路径，不改变现有行为。如果服务器
广告了 REST 但实际拒绝 `REST`/`RETR`，取消所有 worker，清空临时文件与
manifest，并回退到单流从零开始。取消与普通错误保留已完成 chunk 的
checkpoint，下一次运行继续缺失区间。

## Consequences

- 大文件可以使用 `connections` 个并发 FTP 数据连接；小文件保持一条连接。
- `REST` 被拒绝时的回退会丢弃本次已下载的 chunk，但只有异常服务器会触发。
- FTP 无法校验“服务器是否真的从 offset 开始发送”。依赖 `FEAT` 广告
  `REST STREAM`；若服务器错误地忽略 REST，只有已知 checksum 的最终校验能
  发现。此限制来自协议本身。
- 每个 chunk 一次控制连接登录；chunk 较大（≥64 KiB，通常数百 KiB 以上），
  相比数据传输开销可接受。后续可复用控制连接或改为有界 slice。
- 限速器在任务内共享，`--limit` 仍是所有 worker 的聚合上限；校验 finalizer
  与内容缓存不变。
