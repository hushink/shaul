# 发布流程（release-plz）

发布由 `.github/workflows/release-plz.yml` 驱动，配置在 `release-plz.toml`。

当前状态：3.3.0 已发布（2026-12-05）；十个 crate 已在 crates.io 可见。
`shaul-ed2k` 3.0.0 已通过一次性 bootstrap token 完成首次发布；3.1.0 起
trusted publishing 已接管，`CARGO_REGISTRY_TOKEN` secret 已删除。3.2.0 与
3.3.0 均由 release-plz 通过 GitHub OIDC 自动发布，没有重新引入长期 token。
Xet 作为 `shaul-hub/xet` 与 `shaul/xet` 的可选 feature 发布，没有新增顶层
crate。`shaul-hls` / `shaul-dash` 的 trusted publishing 配置见下文。

## 流程

1. 在分支上提交，并通过 Pull Request 合并到 `main`。`main` 已保护，不能直接
   push。
2. PR 必须通过所有必需 checks（包括 `third-party notices`）。
3. 合并后，`release-plz release-pr` 创建或更新 release PR，内容包括：
   - workspace 版本号；
   - 各内部依赖的版本要求；
   - `CHANGELOG.md`。
4. 人工审查 release PR。版本不对时，可在本地检出该分支后用
   `release-plz set-version <version>` 修正，再 push 回 PR 分支。
5. 合并 release PR；checks 必须全绿。
6. `release-plz release` 在 `main` 上运行，按依赖顺序发布 crate、创建 tag
   和 GitHub Release。

`release_always = false`：只有合并 release PR 才会真正发布，普通 PR 合并不会
触发 `cargo publish`。

## 必需的仓库配置

### Secrets

#### 首次发布：一次性 bootstrap token

crates.io 不允许通过 trusted publishing 创建全新 crate。六个 crate 都是首次
发布，因此 1.0.0 必须先用一次性 API token bootstrap：

1. crates.io → Account Settings → API Tokens → New Token；
2. scope 勾选 `publish-new` 和 `publish-update`；
3. 添加为 GitHub 仓库 secret `CARGO_REGISTRY_TOKEN`；
4. 合并 release PR。workflow 检测到该 secret 后会注入
   `CARGO_REGISTRY_TOKEN`，release-plz 发布六个 crate 并创建 tag/GitHub
   Release；
5. 确认六个 crate 在 crates.io 可见后，立即撤销这个 API token；
6. 删除 GitHub secret `CARGO_REGISTRY_TOKEN`。

#### `shaul-ftp` 首次发布（1.1.0 已完成）

`shaul-ftp` 是新增 crate，crates.io trusted publishing 不能创建全新 crate。
1.1.0 已通过临时 `CARGO_REGISTRY_TOKEN` 完成首次发布；trusted publishing
已接管，后续版本通过 OIDC 发布。

#### `shaul-hls` / `shaul-dash` 首次发布（1.3.0 已完成）

两个新 crate 在 1.3.0 首次发布，使用临时 `CARGO_REGISTRY_TOKEN`
（`publish-new` + `publish-update`）完成，该 secret 已删除。后续发布前请确认
crates.io 已为两者配置 trusted publisher：

1. Repository owner：`hushink`
2. Repository name：`shaul`
3. Workflow filename：`release-plz.yml`
4. Environment：留空

如果尚未配置，下一次发布仍需要临时 bootstrap token。

#### `shaul-ed2k` 首次发布（3.0.0，已完成）

`shaul-ed2k` 是新增 crate。crates.io trusted publishing 不能创建全新 crate，
因此 3.0.0 的首次发布使用了 release job 中的 `CARGO_REGISTRY_TOKEN`
（scope 包含 `publish-new` 与 `publish-update`）。3.0.0、3.0.1 与 3.1.0
均已发布。

首次发布后已完成：

1. crates.io 已为 `shaul-ed2k` 配置 trusted publisher（参数同上）；
2. bootstrap token 已撤销；
3. 仓库 secret `CARGO_REGISTRY_TOKEN` 已删除。

3.1.0–3.3.0 的 release job 日志均确认 `CARGO_REGISTRY_TOKEN is unset; using
crates.io trusted publishing.`。以后新增 crate 仍需要重复本节的 bootstrap
流程。

#### 本地 bootstrap（不配置 GitHub secret 的替代方案）

本地没有 GitHub OIDC，因此仍然需要一个 crates.io token：

```console
$ cargo login
$ cp release-plz.toml release-plz.local.toml
# 在 release-plz.local.toml 中设置 release_always = true
# 如工作区有未跟踪文件，另设 publish_allow_dirty = true
$ release-plz release --config release-plz.local.toml --dry-run
$ release-plz release --config release-plz.local.toml
```

本地 release 也会创建 git tag / GitHub Release，需要 `GITHUB_TOKEN` 或
`--git-token`。如果只想发布、不创建 tag/Release，在本地配置中设置
`git_tag_enable = false` 与 `git_release_enable = false`，之后手动创建。
完成后删除 `release-plz.local.toml`、执行 `cargo logout` 并撤销 token。

#### 切换到 trusted publishing（首次发布后）

1. 在 crates.io 为每个 crate 配置 trusted publisher：
   - Repository owner：`hushink`
   - Repository name：`shaul`
   - Workflow filename：`release-plz.yml`
   - Environment：留空（workflow 未使用 environment）
2. 删除仓库 secret `CARGO_REGISTRY_TOKEN`。
3. workflow 的 `Select crates.io credentials` 步骤检测不到 token，会保持
   `CARGO_REGISTRY_TOKEN` 未设置。
4. release job 已声明 `id-token: write`；release-plz 会通过 GitHub OIDC
   向 crates.io 换取短期 token，无需长期 secret。

注意：使用 trusted publishing 时不要在 workflow 中设置空字符串的
`CARGO_REGISTRY_TOKEN`，也不要使用 `rust-lang/crates-io-auth-action`；
release-plz 自己实现这套换取流程。

`CARGO_REGISTRY_TOKEN` secret 只存在于 GitHub Secrets；workflow 仅在 release
job 内把它写入 `$GITHUB_ENV`，不会写入文件或日志。

#### RELEASE_PLZ_TOKEN（必需）

fine-grained PAT，授予当前仓库的 **Contents: read/write** 和
**Pull requests: read/write**。由于 `main` 要求 PR + 必需 checks，
release-plz 必须使用该 PAT 创建 release PR；`GITHUB_TOKEN` 创建的 PR 不会
触发 `pull_request` CI，checks 不会运行，PR 无法合并。

```console
$ gh secret set RELEASE_PLZ_TOKEN --repo hushink/shaul
```

- CLI 二进制发布不依赖该 PAT：release job 会在发布后通过
  `workflow_dispatch` 主动触发 cargo-dist。
- 该 token 只影响 GitHub 操作，与 crates.io 发布凭据无关。
- PAT 过期或被撤销后，release PR 不会自动跑 CI；需要更新 secret。

### CLI 二进制分发

`.github/workflows/shaul-cli-release.yml` 由 cargo-dist 生成，支持
`shaul-cli-v*` tag 和手动 `workflow_dispatch`：

- 构建 Linux x86_64/aarch64、macOS x86_64/aarch64、Windows x86_64；
- 附带 `.tar.xz`/`.zip`、SHA-256、shell 安装器和 PowerShell 安装器；
- 由 cargo-dist 创建该 tag 的 GitHub Release，并上传全部产物。

release-plz 对 `shaul-cli` 关闭了 `git_release_enable`，但保留 tag 创建，
避免与 cargo-dist 重复创建 Release。

发布后，release-plz job 会从 `releases` 输出中取出 `shaul-cli-v*` tag，并用
`gh workflow run` 触发 cargo-dist。`workflow_dispatch` 不受
“`GITHUB_TOKEN` 创建的事件不触发新 workflow”这一限制，因此不需要 PAT。

`shaul-cli-v1.0.0` Release 早于该流程，因此没有二进制附件；从
`shaul-cli-v1.0.1` 起，Release 会附带预编译包、校验和及安装脚本。
`shaul-cli-v1.3.0` 已包含 Linux x86_64/aarch64、macOS x86_64/aarch64、
Windows x86_64 的压缩包、SHA-256、shell 与 PowerShell 安装器。dist 配置现已
加入 Linux x86_64 musl 与 Windows ARM64；新增目标先由 CI 的 `cross-build`
job 验证工具链，再随下一次 CLI 发布产出。
`shaul-cli-v1.2.2` 的 host job 因 artifact 偶发竞态失败，未生成 CLI
Release；该版本由 v1.3.0 取代。

### 第三方许可证清单

每个发布 crate 都包含 `LICENSE`（项目自身的 Apache-2.0 文本）和 `NOTICE`
（第三方依赖 notices）。`NOTICE` 由 `cargo-about` 按该 crate 的
`--all-features` 依赖图生成，`LICENSE` 从仓库根目录复制。CI 的
`third-party notices` job 会重新生成并检查两者差异；依赖、根许可证或
workspace 版本变化后重新运行。release PR 升版本后必须在 release 分支重新
生成并推送，否则该 check 会失败：

```console
$ ./scripts/generate-third-party-licenses.sh
# Windows:
$ pwsh ./scripts/generate-third-party-licenses.ps1
```

生成文件需要提交到仓库，发布时会随 crate 一起打包；`release-plz` 不需要在
发布 job 中额外生成。

### 分支保护（main）

`main` 已启用分支保护：

- 必须通过 Pull Request 合并（`required_approving_review_count = 0`）；
- `strict`：PR 必须基于最新的 `main`；
- 必需 checks：`rustfmt`、`cargo-deny`、`clippy`、`test (ubuntu-latest)`、
  `test (windows-latest)`、`test (macos-latest)`、`feature matrix`、
  `msrv (1.95.0)`、`rustdoc`、`release build`、`third-party notices`；
- `enforce_admins = true`：管理员也不能绕过；
- 禁止 force push 和删除分支；要求 conversation resolution。

因此普通提交和 release PR 都必须走 PR；只有合并 release PR 才会触发实际发布。

### GitHub Actions 设置

仓库 Settings → Actions → General：

- 允许 GitHub Actions 创建和批准 pull request（release PR 需要）。
- Workflow 内已按 job 声明最小权限：release job 需要 `contents: write`，
  PR job 需要 `contents: write` 与 `pull-requests: write`。

## 版本规则

- 只有 `feat`、`fix`、`perf`、`refactor`、`chore(deps)` 提交会触发 release
  PR；`test`、`docs`、`ci`、普通 `chore` 不会发版。CI 专用改动请用 `ci:`
  而不是 `fix(ci):`。
- 常规提交：`fix:` → patch，`feat:` → minor，`feat!:`/`BREAKING CHANGE:`
  → major。
- 首次 1.0 发布前，workspace 版本已手动设为 `1.0.0`；release-plz 对未发布
  crate 的首次 release PR 会沿用当前版本，不会再次自增。
- `semver_check = true`；release-plz 使用 crates.io 上已发布的版本作为
  baseline，并由 `cargo-semver-checks` 决定是否提升 major。`TaskOptions`
  等刻意保持可穷举构造的例外在 `shaul-core/Cargo.toml` 的
  `[package.metadata.cargo-semver-checks.lints]` 中声明为 minor。

## 发布顺序

release-plz 根据 workspace 依赖自动确定顺序：

1. `shaul-core`
2. `shaul-http`、`shaul-hub`、`shaul-bt`、`shaul-ed2k`、`shaul-ftp`、`shaul-hls`、`shaul-dash`
3. `shaul`
4. `shaul-cli`

`shaul-cli` 安装后的二进制名仍是 `shaul`：

```console
$ cargo install shaul-cli
```

## 本地检查

```console
$ cargo package -p shaul-core --list
$ cargo publish --dry-run -p shaul-core
```

对依赖尚未发布的 crate，`cargo publish --dry-run` 在校验阶段会查找 registry
版本；首次发布时以 release-plz 的依赖顺序为准。
