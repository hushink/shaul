# Kani 有界验证（range 代数）

## Context

分段下载依赖 `ByteRange`、`merge_ranges`、`missing_ranges` 和 `split_range`
的正确性。proptest 已覆盖随机样本，但抽样不能穷尽边界组合；Kani 可以对有界
输入做符号执行，证明所有满足约束的输入都保持关键不变量。

## Decision

- 在 `shaul-core/src/range.rs` 增加 `#[cfg(kani)]` 模块，包含三个 proof：
  - `split_range_covers_the_input`：分片首尾相接、总长度等于输入、第一片起点
    与最后一片终点正确；
  - `coalesce_sorted_preserves_completed_bytes`：合并前后覆盖字节数不变，且输出
    严格不相交；
  - `missing_ranges_partition_the_file`：缺失范围有序、非空、位于文件内，且与
    已完成范围互补后恰好覆盖整个文件。
- CBMC 无法在合理时间内符号执行标准库的 `sort_by_key`。因此把排序从合并/补集
  逻辑中拆出（`coalesce_sorted`、`missing_after_coalesce`），proof 直接验证这
  两个纯函数，排序本身由单元测试与 proptest 覆盖。输入规模有界（字节数 ≤ 8，
  范围数 ≤ 2），并用 `#[kani::unwind(6)]` 保证 CBMC 展开可终止。
  `missing_after_coalesce` 与 `split_range` 直接构造 `ByteRange`，避免
  `ByteRange::new` 的错误格式化路径进入 CBMC 的符号展开。
- 新增 `.github/workflows/kani.yml`，仅在手动触发（`workflow_dispatch`）时运行
  `cargo kani -p shaul-core`，并关闭内存安全、溢出、未定义函数和断言可达性
  检查。这些检查会为标准库的分配与 panic 路径生成大量证明义务，而 proof 的
  目标是代数不变量；模型检查耗时较长，不纳入 PR 必跑检查。普通
  `cargo build`/`test` 不会编译这些 harness。
- Kani 结果属于验证而不是单元测试；失败时按实现缺陷处理，不放宽 proof 的
  前置约束。

## Consequences

- 分段拼接和续传范围计算获得比抽样更强的保证，尤其是相邻/重叠/空范围的
  边界组合。
- proof 不覆盖排序实现与内存安全；排序由单元测试/proptest 覆盖，内存安全由
  Rust 类型系统保证。输入规模有界，溢出安全仍由实现中的
  `checked_*`/`saturating_*` 保证。
- Kani 工具链只在 CI/本地显式运行时安装，不影响日常构建时间。
