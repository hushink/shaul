# NTLM 认证评估

## Context

HTTP Digest 已实现（RFC 7616），路线图把 NTLM 列为“单独评估”。NTLM 仍出现在
部分企业 IIS、SharePoint 和内网代理中，但与 Digest/Basic 不同，它是
**面向连接**的认证：

1. 客户端发送无凭据请求，服务器在 401 中返回 `WWW-Authenticate: NTLM`；
2. 客户端在同一 TCP 连接上发送 Type 1（Negotiate），服务器返回 Type 2
   （Challenge）；
3. 客户端在同一连接上发送 Type 3（Authenticate），服务器才返回内容。

如果中间任意一步换到另一条连接，服务器会重新发起挑战。代理认证使用
`407 Proxy Authentication Required`，握手发生在 CONNECT 或转发请求上，语义
又不同。

## Options considered

- **在现有 reqwest 客户端中插入握手**：reqwest 不暴露连接固定（connection
  pinning），连接池可能在 Type 1/Type 3 之间复用另一条连接，导致握手随机失败。
- **为 NTLM 主机使用专用 hyper 客户端**：可以手工控制单连接完成握手，但需要
  单独实现重定向、代理、超时、TLS、连接预算和分段下载的整套路径，且与现有
  工作窃取分段、学习型主机上限重复。代理的 407 NTLM 仍无法通过 reqwest 配置
  表达。
- **依赖外部认证代理**：使用 cntlm、px 等本地代理完成 NTLM，shaul 通过普通
  HTTP 代理访问。现有 `network.proxy`/`no_proxy` 已支持，无需改代码。
- **实现 NTLMv2 密码学**：MD4/HMAC-MD5 等原语本身可做，但即使实现正确，连接
  亲和性与代理场景仍然缺失，收益有限。

## Decision

暂不在 shaul 内实现 NTLM。推荐需要 NTLM 的用户通过本地认证代理转发；shaul
继续支持 Basic、Bearer 与 Digest，并在文档中明确 NTLM 不在支持范围。

## Consequences

- 不引入只覆盖“直连 IIS”而无法覆盖“NTLM 代理”的半成品实现。
- 避免依赖已弃用、易受中继攻击的 NTLMv1/v2；企业环境优先使用
  Kerberos/Negotiate 或本地代理。
- 若未来 reqwest/hyper 提供稳定的连接固定与代理认证扩展，可重新评估；届时应
  同时覆盖服务器 401 与代理 407 两条路径。
