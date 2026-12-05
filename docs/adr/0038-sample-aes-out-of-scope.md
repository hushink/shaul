# HLS SAMPLE-AES 不在支持范围

## Context

HLS 支持 AES-128 全分片加密（`#EXT-X-KEY:METHOD=AES-128`），但
`METHOD=SAMPLE-AES`（以及 `SAMPLE-AES-CTR`、`SAMPLE-AES-CENC`）加密的是
媒体样本本身：

- H.264 需要按 NAL 单元解密并处理 emulation-prevention 字节；
- AAC 需要按 ADTS 帧解密；
- 密钥轮换、显式 IV、pattern encryption 与 CENC 变体进一步增加组合；
- 实际部署中 SAMPLE-AES 几乎总与 FairPlay 等 DRM 或许可证服务器一起使用。

## Decision

SAMPLE-AES 不实现，解析到该 `METHOD` 时保持明确的“不支持”错误。理由：

- 仅实现密码学部分而不接 DRM 只覆盖极窄的 clear-key SAMPLE-AES 场景；
- 需要引入 codec-aware 的样本级解密与 pattern encryption，维护成本高；
- 与 [ADR 0036](0036-drm-out-of-scope.md) 的 DRM 边界一致，避免让用户误以为
  受保护内容可以下载；
- 当前 AES-128 全分片路径已经覆盖普通加密 HLS，且实现简单、可验证。

## Consequences

- 受 SAMPLE-AES 保护的播放列表会得到明确错误，而不是输出无法播放的密文。
- 需要处理 SAMPLE-AES 的用户应使用具备相应授权的播放器/工具先解密，再用
  shaul 下载明文资源。
- 如果未来出现只依赖调用方提供密钥的标准 clear-key 需求，应作为独立 feature
  与 codec-aware 解密器评估，不混入现有 AES-128 路径。
