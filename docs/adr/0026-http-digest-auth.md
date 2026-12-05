# HTTP Digest 认证

## Context

`shaul-http` 之前只支持主动发送凭据：`Auth::Basic`、`Auth::Bearer` 或自定义头。
不少对象存储、镜像站与企业服务器要求 HTTP Digest 认证：先返回
`401 Unauthorized` 与 `WWW-Authenticate: Digest ...`，客户端再按 RFC 7616
计算带 nonce 的 `Authorization` 头。

Digest 不是一次性握手：nonce 绑定服务器会话，`qop=auth` 还要求每次请求
递增 `nc` 并携带 `cnonce`。分段下载的探测、首个数据切片与多个 range worker
都必须使用同一份挑战状态。

## Decision

- 只在探测阶段处理一次 Digest 挑战，且仅针对可安全重放的 GET（非 single-shot）。
- 服务器返回 `401` 且带 Digest 挑战、任务凭据为 `Auth::Basic` 时，解析
  `realm`、`nonce`、`opaque`、`algorithm` 与 `qop`，按 host:port 存入
  `HttpRuntime` 的进程内缓存，然后重发一次探测请求。
- 支持 `MD5`、`MD5-sess`、`SHA-256`、`SHA-256-sess` 与 `qop=auth`；
  `qop=auth-int`（需要请求体哈希）和未知算法直接放弃 Digest。
- 后续所有请求（首个数据切片、range worker）由 `send_follow` 查询缓存并
  生成 `Authorization: Digest ...`，每次请求原子递增 `nc`；缓存条目同时校验
  用户名，避免不同凭据复用同一挑战。
- 挑战按 host:port 缓存；`HttpRuntime` 重建（配置 reload）会清空缓存。
- NTLM/Negotiate 是连接导向的多步握手，不在此实现；任务仍可使用
  `Auth::Header` 手动提供这类凭据。

## Consequences

- 现有 Basic 行为不变：首个请求仍发送 Basic，收到 Digest 挑战后才切换。
- 非 GET/带 body 的请求不会自动重试，避免重复副作用。
- nonce 在传输中途过期时，该 range 请求会失败；下一次任务运行重新探测并
  获取新 nonce。长传输若需要可在未来加入 401 自动刷新。
- 没有公开 API 或配置变化；Digest 凭据复用 `Auth::Basic` 的用户名与密码。
