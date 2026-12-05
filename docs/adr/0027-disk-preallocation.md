# 磁盘预分配（fallocate / space_needed）

## Context

分段下载会先把 `.part` 文件设为最终大小，再按区间定位写入。之前只调用
`set_len`：在多数 Unix 文件系统上这会产生稀疏文件，并不真正保留磁盘块；
磁盘空间不足的错误被推迟到实际写入时才出现。Windows 上也缺少显式的空间
预留语义。

`download.disk_space_check` 只做启动前检查，检查与写入之间的空间仍可能被
其他进程占用。

## Decision

- `shaul-core` 新增 `disk::preallocate(file, len)`：
  - 优先使用 `fs4` 的 `allocate`（Unix 上的 `fallocate`、Windows 上的文件
    分配信息），真正预留磁盘块。
  - 文件系统/平台不支持时（`Unsupported`、`InvalidInput` 或
    `PermissionDenied`）回退到 `set_len`，保持旧行为。
  - 其他错误（例如磁盘已满）直接返回，让任务在写入前失败。
- 保留已有数据：只扩展文件；续传时对已存在的前缀不做修改。
- 接入位置：HTTP 分段 `.part` 创建、FTP 单流与多连接 `.part` 创建，以及
  FTP 拒绝 REST 后重置文件时。
- 不新增配置键；`disk_space_check` 仍是预检，`preallocate` 负责实际预留。

## Consequences

- 磁盘不足更早暴露；减少写入过程中的块分配与碎片。
- 对不支持预分配的文件系统（部分网络/容器文件系统），行为与之前一致。
- 预分配会立即占用最终大小的块；用户仍可通过 `disk_space_check` 在启动前
  看到可用空间不足的错误。
- `preallocate` 是 `shaul-core` 的新增公开函数（additive）。
