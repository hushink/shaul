# zora 作为 CLI 解析框架

## Context

`shaul-cli` 原先使用 clap derive 定义参数、帮助与 shell completion。zora 是项目
自有的 cobra 风格命令行框架，提供运行时命令树、持久 flags、帮助/错误渲染与
completion；迁移后 CLI 不再依赖 clap。

## Decision

- `args.rs` 保留 `Cli`、`Commands` 及各子命令参数结构体，作为解析后的数据模型；
  用 zora builder 在 `args::command()` 中声明同一套命令树。
- `args::cli_from(path, matches)` 把 zora 的 `Matches` 映射回数据模型，并执行
  clap 原先声明的条件约束（`required unless`、冲突、`requires`）。这些校验
  失败按运行时错误处理。
- 每个叶子命令注册 `action_async(crate::run_action)`；`run_action` 调用现有
  `run(Cli)`，错误仍以 `error: ...` 输出并返回非零退出码。
- shell completion 由 zora 内置的 `completion` 命令生成；为兼容旧用法，入口
  在 `completions` 作为第一个参数时重写为 `completion`。
- 移除 `clap`/`clap_complete` 依赖及对应 workspace 依赖；新增 `zora`（启用
  `async` feature）。

## Consequences

- 参数行为由现有 CLI 集成测试与新增的解析单元测试保护。
- 帮助与 completion 的排版由 zora 决定，与 clap 的文本不再逐字一致；`--version`
  仍输出 `shaul <version>`。
- 条件约束（clap 的 `conflicts_with`/`requires`/`required_unless_present`）由
  `cli_from` 手动实现，新增 flag 时需同步维护。
