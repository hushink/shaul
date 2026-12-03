# ED2K 后端只做下载、走服务器路线

新增 `shaul-ed2k` crate，以 `ResourceKind::Custom { protocol: "ed2k" }` 集成到
现有 router：解析阶段把文件哈希、大小、名称、AICH 根和 `sources` 写进
`Resource::metadata`，`files` 留空；下载中由后端自行上报进度，完成后用
`FileOutcome` 回填。v1 只做 eD2K 服务器 TCP 登录、文件源查询、peer 直连下载、
只收不发的 SX2 源交换，并接收 `0xD4` zlib 压缩控制包；不做 Kad、UDP 源查询、
关键词搜索、混淆层、IPv6、代理、限速与压缩数据传输。

ED2K 网络的上传是协议常态，但本项目的需求是"仅下载、不分享、不做种"。因此
后端**硬性拒绝一切上传请求**（文件请求、hashset 请求、开始上传请求都以
`OP_FILEREQANSNOFIL` 回应），不发送 `OP_OFFERFILES`，不向服务器或 Kad 发布
任何文件，也不声明上传能力。代价是纯 leech 在部分 DLP/行为分析 mod 上会被
降权或拒绝，冷门文件可能长期处于等待源状态；这一点在文档中明确说明。

数据完整性使用 eMule 的 **Red 变体** ED2K 哈希（大小恰为 9,728,000 整数倍时
补一个空分块），分块 MD4 与最终文件 MD4 强制校验。链接携带 AICH 根时，后端
按 eMule 的 AICH 树规则（part 内按 184,320 字节分块、奇数额外单元按分支方向
偏置）对完整文件重建 AICH 主哈希，并与链接根强制比对。若 peer 支持
`OP_HASHSETANSWER2`（0xB2），后端还会拉取 AICH part 哈希：先用 part 哈希重建
顶层树并与链接根比对，再逐 part 校验。part 内损坏时，后端通过
`OP_AICHREQUEST`（0x9B）请求恢复哈希，只重下校验失败的 184,320 字节块并在
本地修补 part，然后重新校验 part 与整文件。参考实现 Ember-P2P 为 GPL-3.0，
仅用于理解协议行为，不引入依赖、不复制代码。

## Consequences

- 后端仅支持 IPv4 与出站连接（LowID），无法直连 LowID 源，也不做服务器回调。
- 服务器-only 的源有限：热门文件通常可下载，冷门文件可能无源；Kad 作为后续
  独立阶段，不混入本次交付。
- 新增 `[ed2k]` 配置段与 `shaul ed2k add-server`、`shaul ed2k update-serverlist`
  命令；服务器列表不内置、不自动联网更新。
- 续传按 part 的 MD4/AICH 校验复用临时文件；完整临时文件可在不联网的情况下
  直接完成。
- 损坏数据先由 MD4 part 哈希与 AICH part 哈希定位到 part（9,728,000 字节）；
  part 内再比对 AICH 块哈希，通过 `OP_AICHREQUEST` 只重下损坏的 184,320 字节
  块。恢复失败或 peer 不支持时，退化为整 part 重下或更换 peer。
- SX2 源交换只收不发：仅向声明 source exchange 版本 ≥ 3 的 peer 请求源，收集
  高 ID 新源；从不向 peer 发送源列表。单次下载最多跟踪 512 个源。
- 接收 `0xD4` zlib 压缩控制包，解压上限 1 MiB；不发送压缩包，也不协商压缩数据
  传输，避免压缩作为新的攻击面。
- 大于 4 GiB 的文件使用 64 位分块请求/响应 opcode，服务器源查询使用 v2large
  大小编码。该路径有边界单元测试，但真实超大文件传输未在 CI 中验证。
- 协议的 16 位 part 计数把文件上限定为 65,535 个 part（`MAX_FILE_SIZE`，约
  637 GB）；超过上限的链接和元数据在解析阶段直接拒绝，避免用不可表示的分块
  数量调度下载。
- 上传能力在代码层面不存在，未来若要支持分享需要作为新能力重新设计，而不是
  增加一个开关。
