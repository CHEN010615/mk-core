# A2 Fake 整改交接

- 日期：2026-12-01
- 分支：`refactor/a2-fake`，基线 `045da16`
- 依赖接口：冻结的 api-v0（mk-core 0.1.x）；无导出类型、方法签名、错误码变更。
- 范围：只改 `crates/api/src/`、`crates/api/tests/`；未进入 A3 的场景、夹具与持久化任务。

## 改动

1. `validation.rs`：入口统一转换名称、分页 limit/cursor、检索 limit、厂商 URL、模型参数和 Fake 速度。只给文档名称施加契约规定的 200 字符上限。URL 判断真实私网 IP，拒绝伪装域名和反斜杠；分页处理超大 cursor 不溢出。
2. `lib.rs` / `adapters.rs`：启动时传播安全存储枚举与孤立 Key 清理失败，失败后释放目录锁；适配器错误不透传外部消息。内部锁中毒和后台线程 panic 直接失败。
3. `services/documents.rs`：删除 PDF 失败返回 `Internal`，保留失败文档及成员/引用以便重试；成功删除才同步清除记录。批量删除可能已有部分成功，不伪装成全部成功。临时文件清理失败明确记录为导入失败。
4. `services/providers.rs`：删除 Key 成功后再删除厂商记录；创建和更新复用同一参数校验，保留模型预算的契约默认值。
5. `services/chats.rs`：重新生成前完成所有前置检查，失败时保留旧轮次；内部轮次/活动状态缺失不再静默跳过。
6. `services/jobs.rs`：不再伪造缺失的任务结果。取消导入后，线程仍在关闭当前文件和汇总结果时，`job_result` 返回现有的 `JobNotFinished`（可重试），汇总完成后返回真实结果。文件夹枚举失败时，明确保存没有条目的真实失败汇总。
7. `state.rs`：删除 poisoning 恢复、默认假时间、无效引用编号 0、库成员或队列文档缺失时的静默跳过；保留真实业务可空状态。
8. `services.rs` 从 1540 行减到约 54 行，服务和流实现分别放入 11 个源文件。使用 `include!` 保留原 Rust 模块路径：普通子模块会改变 UniFFI 校验和，违反本任务绑定必须完全一致的要求。
9. 测试覆盖原 3 个流程及 14 个新增回归；整理所改 API 源码的 rustfmt 格式，并修复 clippy 要求的等价写法。`types.rs` / `error.rs` 只有格式变化。

## 保留的防御及理由

| 位置/写法 | 真实边界或契约 |
|---|---|
| `lib.rs` 没有 FakeOptions 时使用 default / 1.0 | §14 的默认 Fake 配置；不是缺失内部数据的兜底。 |
| `validation.rs` None cursor → 0；分页 saturating_add | §1.7 的首屏语义；外部 cursor 可为最大整数，越过末页返回空页且不继续分页。 |
| `providers.rs` context_window / max_output 的 `unwrap_or(8192/2048)` | §11.1 明确指定的新建模型默认值；更新时的 None 保留已有预算。 |
| `state.rs` 首次进度时间 `unwrap_or(true)` | 从未发过进度时立即发一次；之后合并频率。 |
| `state.rs` 的 4 处 `retain(send.is_ok())` | §1.4 允许释放 JobStream / ChangeStream；移除关闭订阅者，后台工作继续。 |
| `chats.rs::emit` 的 `retain(send.is_ok())` | §1.4 允许释放 AnswerStream；继续保存和生成回答。 |
| `chats.rs` Finished 发送的 `let _ = send(...)` | 接收者可能已释放；回答已经保存，发送失败只表示不再被观察。 |
| `documents.rs` 临时文件删除忽略 `NotFound` | 成功导入已 rename；文件创建失败时也可能没有临时文件。其他删除错误映射 `Internal`。 |
| `documents.rs` 只删除 `files/` 的副本 | 默认场景文档共用 `samples/sample.pdf`；共享示例不能按单个文档删除。 |
| `documents.rs` 文件/文件夹分支、可选 persistent_token | §13 平台适配器的真实输入形式；FileSource / FolderSource 均关闭，存在令牌时释放权限。 |
| `documents.rs` 文件/适配器错误 → ImportOutcome::Failed | §3.2 导入需要逐项报告失败；没有把错误当作空列表或成功。 |
| `state.rs::citation_spans` 的 `if let Ok(parse)` | 回答文本边界；溢出编号保留普通文字，不伪造引用位置。 |
| `chats.rs` 保存前查询对话的 `if let Some` | §8 允许用户在生成过程中删除对话；不重新创建已删除的记录，流仍正常结束。 |
| `providers.rs` 安全存储调用后的 `if let Some(provider)` | 异步调用期间厂商可能被另一个调用删除；成功的密钥操作无需重新创建厂商。 |
| `jobs.rs::watch_job` 未知 ID 返回已结束流 | 保留既有行为；冻结的同步签名不提供错误返回，不新增伪造任务状态。 |
| 可选筛选条件、默认模型、无活动回答、无预估 ETA | §1.7、§2、§7、§10、§11 定义的合法业务状态。 |
| 历史引用的 None、is_some_and / flatten | §3、§8 要求删除文档后保留“文档已删除”的占位。 |
| 已下载模型、已有任务复用、无待运行任务、空向量化队列 | 正常业务状态；成员移除/文档删除会清空队列，任务据此结束。 |
| 进度/剩余时间的 min / max、下载至少前进一字节 | 进度计算和移除排队成员的业务语义，没有把失败替换成默认记录。 |

## 验证

- `cargo fmt --all --check`：通过。
- `rustfmt --edition 2021 --check crates/api/src/services/*.rs`：通过（独立检查 include 文件）。
- `cargo clippy --workspace --all-targets -- -D warnings`：通过。
- `cargo test --workspace`：17 项通过（2 个单元测试、15 个集成测试）。
- `python3 scripts/check-deps.py`：通过，2 个 crate。
- `scripts/test-check-deps.sh`：合法依赖通过，4 类违规依赖全部被拦截。
- `scripts/build-ios-fake.sh`：设备和模拟器两切片构建及 XCFramework 打包通过。
- 绑定基线在整改前从宿主机 dylib 重新生成；最终比较 `diff -ru /tmp/mk-a2-bindings-before dist/swift`，结果 0 行差异、退出码 0，覆盖 Swift、FFI 头文件与 modulemap。

新增失败路径先以回归测试复现，再修改：分页溢出、删除失败、启动/删除厂商吞安全存储错误、非法 URL、模型名称/预算、失败重试丢轮次、重试轮次裁剪统计、取消导入的空汇总、过小速度、适配器原文泄露、引用整数溢出。

## 未验证与后续

- 以上均为本地验证。GitHub CI 结果见 A2 PR。
- 不包含 A3 的 errors / persist 场景、完整 PDF 坐标夹具，也未做 App 真机流程验证。
- 无接口升级或其他负责方必须跟进的改动。App 按既有 retryable 规则重试 `JobNotFinished` 即可取得取消导入的最终汇总。
