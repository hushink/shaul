# DRM 不在支持范围

## Context

DASH 清单中的 `ContentProtection`（Widevine、PlayReady、FairPlay、CENC）
会加密媒体分片，播放器需要对应的 CDM、设备密钥和许可证服务器才能解密。
DASH 后端目前遇到 `ContentProtection` 会显式报错，crate README 将 DRM 列为
未实现项。

## Decision

DRM 不作为 shaul 的支持目标：

- Widevine/PlayReady/FairPlay 的 decryption module 与设备密钥受许可证约束，
  开源下载器无法合法地内置或绕过它们；
- 解析 `ContentProtection` 而不解密没有任何下载价值，反而会让用户误以为
  可以下载受保护内容；
- 常见的“清除密钥”（clear key）CENC 需要调用方额外提供密钥，数量少、语义
  与普通下载差异大，暂不为它单独设计密钥传递接口；
- 保持现状：解析清单时拒绝 `ContentProtection` 并返回明确错误。

需要处理自行拥有密钥的受保护内容的用户，应先用具备相应授权的工具解密，再
用 shaul 下载明文资源。

## Consequences

- 受保护清单会得到清晰的“DRM 不支持”错误，而不是下载出无法播放的密文。
- 不引入 CDM 依赖、许可证交互或密钥管理接口，避免法律与安全问题。
- 如果未来出现只依赖调用方提供密钥的标准接口需求，应单独评估，不与普通
  下载路径混在一起。
