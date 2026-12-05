# Kani 有界验证（range 代数）

## Context

分段下载依赖 `ByteRange`、`merge_ranges`、`missing_ranges` 和 `split_range`
的正确性。proptest 已覆盖随机样本，但抽样不能穷尽边界组合；Kani 可以对有界
输入做符号执行，证明所有满足约束的输入都保持关键不变量。

## Decision

- 在 `shaul-core/src/range.rs` 增加 `#[cfg(kani)]` 模块，包含三个 proof：
  - `split_range_covers_the_input`：分片首尾相接、总长度等于输入、第一片起点
    与最后一片终点正确；
  - `merge_ranges_preserves_completed_bytes`：合并前后覆盖字节数不变，且输出
    严格不相交；
  - `missing_ranges_partition_the_file`：缺失范围有序、非空、位于文件内，且与
    已完成范围互补后恰好覆盖整个文件。
- 输入规模有界（字节数/分片 ≤ 32，范围数 ≤ 4），并用
  `#[kani::unwind(40)]` 保证 CBMC 展开可终止。证明覆盖所有满足约束的输入，
  但不是对任意 u64 规模的完整证明。
- 新增 `.github/workflows/kani.yml`：在修改 `range.rs` 的 PR、每周计划任务和
  手动触发时运行 `cargo kani -p shaul-core`。普通 `cargo build`/`test` 不会
  编译这些 harness。
- Kani 结果属于验证而不是单元测试；失败时按实现缺陷处理，不放宽 proof 的
  前置约束。

## Consequences

- 分段拼接和续传范围计算获得比抽样更强的保证，尤其是相邻/重叠/空范围的
  边界组合。
- proof 规模有界，超大文件只通过“长度为 u64 的任意值”之外的算术路径验证；
  溢出安全仍由实现中的 `checked_*`/`saturating_*` 保证。
- Kani 工具链只在 CI/本地显式运行时安装，不影响日常构建时间。
