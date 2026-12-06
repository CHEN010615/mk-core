# AGENTS.md（mk-core）

本仓库遵守整合仓库 [MineKnowledge](https://github.com/CHEN010615/MineKnowledge) 的 `AGENTS.md`（归属、协作流程、完成标准、§3 不写防御性代码）；本文只补充本仓库特有的命令和约定，不改写那份规则。离文件越近的 `AGENTS.md` 优先级越高，用户在对话中的明确要求优先于所有 `AGENTS.md`。

开工前先读整合仓库的 `docs/architecture.md`（§4 crate 划分与黑盒规则）、`docs/api-v0.md`（已冻结的接口，§15 是 `ports`）。

## 目录与归属

| 目录 | 内容 | 归属 |
|---|---|---|
| `crates/ports/` | 内部接口、Fake、一致性测试套件 | 共享接口，修改需要评审 |
| `crates/api/` | UniFFI 对外接口、组合根、Fake 版 core | 共享接口，修改需要评审 |
| `crates/pdf/`、`embed/`、`index/`、`llm/`、`domain/` | 各实现 crate | 每个 crate 一个负责方 |
| `crates/uniffi-bindgen/` | 绑定生成工具 | 编排者 |
| `scripts/` | 构建、检查脚本 | 编排者 |
| `.github/` | CI 和发布流水线 | 编排者 |

CODEOWNERS 按这张表划分。

## 命令

所有命令在仓库根目录运行，Rust 版本由 `rust-toolchain.toml` 锁定。

| 用途 | 命令 |
|---|---|
| 格式检查 | `cargo fmt --all --check` |
| lint | `cargo clippy --workspace --exclude mk-pdf --exclude mk-embed --all-targets -- -D warnings` |
| 测试 | `cargo test --workspace --exclude mk-pdf --exclude mk-embed` |
| `pdf`、`embed` 的检查 | 需要原生工具链（pdfium、llama.cpp），不在上面两条里；用各自的 `pdf.yml`、`embed.yml`，命令见 `crates/pdf/README.md`、`crates/embed/README.md` |
| 依赖图检查 | `python3 scripts/check-deps.py`（规则来自 architecture.md §4.1；新增 crate 要先在脚本的规则表里登记） |
| 依赖图检查的自测 | `scripts/test-check-deps.sh` |
| 绑定变化时版本号必须变化（只在 PR 上检查） | `scripts/check-bindings-version.sh origin/main`；自测 `scripts/test-check-bindings-version.sh` |
| 构建 iOS 的 Fake 版产物 | `scripts/build-ios-fake.sh`（只能在 Mac 上运行，产物在 `dist/`） |

声明完成前，以上命令都要实际运行并贴出结果（整合仓库 AGENTS.md §2.4）。

## 本仓库的约定

1. crate 的包名是 `mk-<目录名>`，例如目录 `crates/pdf` 的包名是 `mk-pdf`（工具 crate `uniffi-bindgen` 除外）；`api` 对外的库名是 `mkcore`。
2. 实现 crate 之间不互相依赖（含 dev-dependencies 和 build-dependencies），也不依赖 `domain`；`domain` 只依赖 `ports`。依赖图检查会拦截违规。
3. 导出给 App 的类型和方法只在 `crates/api` 里定义。改动导出项的形状属于接口变更，要先在整合仓库的 `docs/proposals/` 提案。
4. `bindings/`（生成的 Swift 和 Kotlin 绑定）只能由脚本生成，不手改。
