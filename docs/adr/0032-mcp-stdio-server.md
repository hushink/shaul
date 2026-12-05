# MCP stdio 服务

## Context

路线图的“MCP/本地 IPC”希望让 Agent 或本地父进程直接驱动下载任务，而不必解析
CLI 文本输出。MCP（Model Context Protocol）已经定义了基于 JSON-RPC 2.0 的
工具调用约定；stdio 传输不需要监听端口、权限配置或跨平台 socket 抽象，适合
作为第一步的本地 IPC。

## Decision

- 新增 CLI 子命令 `shaul mcp`，在 stdin/stdout 上提供换行分隔的 JSON-RPC 2.0
  服务，MCP 协议版本 `2024-11-05`。日志只写 stderr，stdout 只承载协议消息。
- 支持 `initialize`、`ping`、`tools/list`、`tools/call`；未知方法返回
  `-32601`，未知工具或参数错误返回 `-32602`，协议内工具执行失败返回
  `result.isError = true`。
- 工具集：
  - `add_download`：解析链接、创建任务并可后台启动（`start` 默认 true）；
  - `list_tasks`：按可选状态过滤；
  - `task_status`：单任务状态与逐文件进度；
  - `start_task` / `pause_task` / `resume_task` / `cancel_task`：任务控制。
- 下载通过 `tokio::spawn(engine.run_task(id))` 在后台运行，工具调用立即返回；
  调用方轮询 `task_status` 或 `list_tasks` 获取进度。
- 任务摘要复用 CLI 的 `redacted_task`，链接、请求头、镜像和错误信息中的凭据
  不会出现在响应里。
- 引擎使用 `DownloadRuntime`，配置在进程启动时读取；进程退出即停止服务，未
  完成的任务留在 sidecar 中，下一次 `shaul run` 或 MCP 启动可继续。

## Consequences

- Agent 客户端无需解析人类可读输出，也无需额外开端口。
- 当前不发送 MCP 进度通知或 resources；调用方需要轮询。任务完成后后台
  `run_task` 的错误只写 stderr，`task_status` 中仍能看到持久化的失败状态。
- stdio 传输意味着一个 MCP 进程服务一个客户端；多客户端场景应各自启动进程，
  任务存储与运行锁保证不会并发执行同一任务。
- 后续可在同一模块上增加 sockets/named pipes 或 MCP 通知，不影响现有工具。
