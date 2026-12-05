# Kani 有界验证（range 代数）

## Context

分段下载依赖 `ByteRange`、`merge_ranges`、`missing_ranges` 和 `split_range`
的正确性。proptest 已覆盖随机样本，但抽样不能穷尽边界组合；Kani 可以对有界
输入做符号执行，证明所有满足约束的输入都保持关键不变量。

## Decision

- 在 `shaul-core/src/range.rs` 增加 `#[cfg(kani)]` 模块，包含两个 proof，覆盖
  合并与补集计算中不涉及堆分配的核心步骤：
  - `extend_range_covers_the_input`：相邻/重叠范围合并后保留首个起点、取最远
    终点，且结果非空；不合并时两段确实不相接；
  - `gap_between_stays_inside_the_file`：缺失间隙从游标开始、非空、不会越过
    已完成范围，也不会超出文件长度。
- CBMC 在本仓库使用的 Kani 0.68 / CBMC 6.11 上无法完成含 `Vec` 的 harness 的
  SAT 求解（符号执行虽快，但求解阶段资源耗尽）。因此把合并与间隙逻辑提取为
  无分配的 `extend_range`/`gap_between`，生产代码实际调用它们；proof 只验证
  这些步骤，完整的 `merge_ranges`/`missing_ranges`/`split_range` 行为由单元
  测试与 proptest 覆盖。输入使用窄 `u8` 域（≤ 8）。
- 新增 `.github/workflows/kani.yml`，仅在手动触发（`workflow_dispatch`）时运行
  `cargo kani -p shaul-core`，可选 `harness` 输入只验证单个 proof。关闭内存
  安全、溢出、未定义函数和断言可达性检查，把证明时间留给代数不变量；模型检查
  不纳入 PR 必跑检查。普通 `cargo build`/`test` 不会编译这些 harness。
- Kani 结果属于验证而不是单元测试；失败时按实现缺陷处理，不放宽 proof 的
  前置约束。

## Consequences

- 合并与间隙计算的核心边界条件获得穷尽式验证；分段拼接、排序和整体循环仍由
  单元测试与 proptest 覆盖。
- proof 不覆盖堆分配、排序实现与内存安全；这些部分由 Rust 类型系统和测试
  保证。溢出安全仍由实现中的 `checked_*`/`saturating_*` 保证。
- Kani 工具链只在 CI/本地显式运行时安装，不影响日常构建时间。
