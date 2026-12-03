# 配置与协议类型的四层所有权

## Context

`shaul-core` 曾同时拥有：

- 共享运行时配置（`DownloadConfig`、`NetworkConfig`、`state_dir`、`headers`）；
- 协议专属配置（`HubConfig`、`BtConfig`、`Ed2kConfig`）及其环境变量、TOML
  partial、点号键和默认路径 helper；
- 配置文件读写、路径解析与环境变量分层；
- `ResourceKind::Hub` / `BitTorrent` 及 `HubProvider`、`HubRepoType`、
  `BitTorrentSource` 等协议领域类型。

这使 core 每新增一个后端都要改动，并让 facade、CLI 和库使用者共享同一套
文件/环境语义。

## Decision

配置按四层所有权拆分：

1. **shaul-core**：只保留 `CoreConfig`（`DownloadConfig`、`NetworkConfig`、
   `state_dir`、`headers`）、`ResolvedOptions`、`resolve()`、路径/代理 helper
   和共享值解析函数。删除全部协议段、文件读写、环境变量、partial 与
   `config get/set` 逻辑。
2. **各后端 crate**：`shaul-hub::HubConfig`、`shaul-bt::BtConfig`、
   `shaul-ed2k::Ed2kConfig` 各自持有字段、默认值、serde 和路径/端点 helper；
   构造器显式接收 `&CoreConfig` 与自身配置。
3. **shaul 门面**：`shaul::Config` 聚合共享配置与后端配置，提供
   `Deref`/`DerefMut` 到 `CoreConfig`，只派生 `Deserialize`，不提供任何文件
   路径、读写或环境变量方法。配置通过手写 fluent builder 构造：
   `XxxConfig::builder()` 链式 setter，`build()` 直接返回配置（不返回
   `Result`）。
4. **shaul-cli**：独占 `~/.shaul/config.toml`、`--config`、`SHAUL_CONFIG`、
   TOML partial 解析、全部 `SHAUL_*`/`HF_*`/`MODELSCOPE_*`/BT/ED2K 环境变量、
   `config path|show|get|set|init|edit` 与原子写入。CLI 使用自己的
   `ConfigView` 进行序列化，因为门面只有反序列化能力。

协议领域类型同步去 core：

- `ResourceKind` 收缩为 `Http` / `Custom { protocol }`。
- Hub 资源使用 `Custom { protocol: "hub" }` +
  `hub.provider` / `hub.repo` / `hub.repo_type` / `hub.revision` metadata；
  `HubProvider`、`HubRepoType` 与 `HubResourceSpec` 归 `shaul-hub`。
- BitTorrent 资源使用 `Custom { protocol: "bittorrent" }` 和既有
  `bt.magnet` / `bt.torrent_path` metadata；`BitTorrentSource` 归 `shaul-bt`。
- 后端通过 protocol 字符串与本地 metadata 解码匹配，不再依赖 core 的协议变体。

`ResolvedOptions.cache` 改为 `Option<bool>`：core 只透传任务显式覆盖，
Hub 后端用 `request.options.cache.unwrap_or(hub.use_cache)` 解析默认值，core
不再读取 Hub 专属配置。

## Consequences

- 公开 API 破坏：`shaul_core::Config` → `CoreConfig`；门面 `Config` 结构、
  后端构造器、`ResourceKind` 变体与 `ResolvedOptions.cache` 类型均有变化，
  需要 major 版本。
- 旧 sidecar 中 `kind` 为 `hub` / `bit_torrent` 的任务直接失效，不做兼容层
  （按明确决策）；升级文档要求重新添加这些任务。其余 `Http` / `Custom` 任务
  不受影响。
- 库用户不再获得 CLI 同款的文件/环境分层；需要时自行反序列化
  `shaul::Config` 或调用 builder。CLI 行为与 TOML schema 保持兼容。
- Provider token（`HF_TOKEN`、`MODELSCOPE_API_TOKEN`）与 `${env:NAME}` 占位符
  仍在请求时读取，不属于配置分层。
