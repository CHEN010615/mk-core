# B3e M2 向量库、模型与本地检索

评审稿，已纳入 2026-12-07 的检索决定、2026-12-16 保留的排序实验和已批准的预处理版本、数字状态码契约。P4 等 P2 合并后开始，M2a 等 P4 合并后开始。

依据为 MineKnowledge 的 `B3-followups-2026-12-06.md` §5、§7.5、§9–11，`B3e-domain.md` §2–5，`api-v0.md` §1.6、§1.8、§5、§6、§8–10、§12、§15，`status-codes.md`，以及 `v1-scope.md` §3.2、§3.3、§3.5、§3.6.2、§3.7 和 `architecture.md` §4、§6、§6.4、§11。实现以 mk-core 的 M1 和批准后的 [ports](../../ports/src/lib.rs) 为基础。`domain` 在阻塞线程池调用同步端口。B3f 注入模型目录、`EmbedderFactory`、`Downloader`、`DeviceProfile` 预算和可用空间查询，负责公开类型与 Unicode 标量到 UTF-16 的转换。

## 1. 元数据与状态

建议扩展 [M1 的 SQLite 元数据库](../src/store.rs)，保留独立的索引库、目录锁、单调 ID 和文档删除意图。在首版建库 SQL 直接定义完整结构，提升 `user_version`，旧的开发库显式拒绝并重新初始化；首版没有需要迁移的用户数据。

| 数据 | 键与约束 |
|---|---|
| `libraries` 与 `library_members` | 库有名称唯一约束、创建和修改时间。成员键为 `(library_id, doc_id)`，两个外键级联删除，按 `doc_id` 建反向索引。分组选项在成员事务中展开为快照，多个选项取并集。修改成员和排队同一事务提交。 |
| `document_embeddings` | 键为 `(doc_id, profile)`，持久化完整的 `EmbeddingProfile`，包括 SHA-256、维度、token 上限、前缀、池化、量化及 `preprocessing_version`。保存状态码、批次游标和总块数。缺少记录表示该 profile 尚未开始（10000）；索引提交整篇向量后才标为 20000。向量由索引库保存。 |
| 任务与检查点 | 扩展 M1 按 ID 保存任务的结构为带类型的负载。保存 `JobInfo`、终态结果、下载依赖 ID、待处理文档与次序、profile 和文档游标；切换负载额外保存源和目标、阶段、重算集合及待清理资源。用于恢复的批次输出按 `(doc_id, profile, first_chunk)` 存在独立暂存表，和游标同一事务提交。 |
| 当前模型与文件 | 保存当前 profile、已验证的文件身份和安装/清理意图。首次初始化用目录中唯一的默认项。模型 ID 用于 App 选择，内容身份用 SHA-256。 |
| 文档与检索历史 | 在 M1 已记的 `extractor_version`、`chunker_version` 旁记录索引 `format_version`。检索头存查询、库名快照、时间和命中数，明细以 `(search_id, rank)` 定位并带源 `doc_id`，删除文档时保留序位。 |

成员详情取当前 profile 的文档状态并按名称、ID 排序，库列表按更新时间倒序、ID 决定并列顺序。`LibraryStatus` 按成员现算，空库为 20400，全部完成为 20000，有排队、下载等待、运行或暂停中的工作为 10200（必有 `done_docs`、`total_docs`），工作结束后仍有失败为 20600（必有 `failed_docs`）。`EmbeddingState` 用 10000、10100、10200、20000 和具体的 4xxxx/5xxxx，`done_chunks`、`total_chunks` 只在 10200 时必有。文档的 `library_count` 从成员表得出。`create_library` 拒绝空展开集，`add_members` 忽略已存在成员，跨库共用向量。移除最后一个需求时从活动任务摘掉该文档、丢弃未发布的暂存；已提交向量保留。删除库保留历史库名，M3 接上对话只读。提交事务后按 M1 的 100 ms 合并机制通知数据变化，任务进度走 `JobStream`。

任务、模型下载和领域错误按 api-v0 §1.6、§9–10 暴露 `Status { code: u32, retryable: bool }`。状态码和重试标记来自 `mk_ports::status`，`PortError` 在领域边界只映射一次。公开错误为 `CoreError::Failure { status }`。状态、持久化错误和日志错误字段只存数字状态，App 负责文案。

备选为把库状态物化、把任务按类型拆表。当前库状态可从少数关系查询得出，复用 M1 的任务生命周期也能避免多份任务状态相互失配。

## 2. 向量化、调度与恢复

- **合并。** 按 `(doc_id, current_profile)` 认领未完成工作。先复用运行任务已认领的文档，新文档加入尚未开始的 `Embed`，复用同一任务 ID；没有可合并任务时创建一个。一次请求跨运行和排队任务时，返回承担新增工作的 ID；只有已有运行工作时返回该运行任务 ID。多个库通过成员关系表达需求，一个已开始的任务不会因同一文档再次被选中而重复工作。未下载时复用或创建同 profile 的下载依赖。导入队列和向量化队列各自串行，可并行运行。
- **批次。** 用 `document_chunks` 的写入顺序取分块，按 `DeviceProfile.embed_batch_size` 调 `embed_documents`。每批成功就持久化向量和下一个分块序号，然后更新 `Chunks` 进度。完成文档后整篇调用 `put_vectors`，再把状态改为 20000、释放暂存。跨数据库用“待发布 → 索引写入 → 确认”顺序。重启后用 `vector_profiles` 确认该 profile 的向量已完整发布，必要时用已存的全篇向量重放。文档发布与 M1 删除使用同一写入次序，检查删除意图和任务是否仍拥有该文档后才写索引。删除后到达的批次不能重新发布。
- **取消与前后台。** 任务以 10100 排队、10200 执行。在提交阻塞工作、批次前后及整篇发布前检查所属任务的 `CancelToken`，按 `ports` 约定传到底。进入后台先关闭新工作的许可，等已提交推理批次结束并持久化，标记 10300（`PausedBackground`）才返回。切入后台后才返回的推理错误按暂停处理，下次从上个成功批次继续。下载用合作取消结束当前网络调用，保留已写入部分和字节检查点。显式取消使用任务令牌，终态为 49900。重开先恢复删除意图和持久化检查点，非终态任务置为 10300，等 `enter_foreground` 后继续。首版 App 沿用 M1 生命周期入口。
- **失败与重试。** 文档推理或写入失败时保存该文档的数字失败状态，继续独立的下一篇。`JobResult::Embed.failed_docs` 列出失败文档。下载失败的依赖任务以 50201（`ModelDownloadFailed`）结束，下载任务保留原状态码。任务级存储/索引错误向上传播，恢复时根据事务和发布意图判定进度。`retry_failed` 只从当前库的失败成员取未完成需求，复用有效检查点，必要时重建下载依赖。没有失败成员时两个 ID 均为空。显式取消后，仍有需求的未完成成员标为 49900（`Cancelled`，`retryable=false`）；用户可通过 `retry_failed` 发起新任务。

备选为只持久化整篇结果并在重启时重算未完成文档，省空间但丢失已做且已报告的批次。逐批直接写索引需要新的原子发布接口。先用现有全篇端口，集成验证须测最大实际单篇的分块和 f32 装配峰值，见 §10。

## 3. 模型下载与安装

建议按 SHA-256 在 `data_dir/models/` 存 `<sha256>.gguf` 和同目录的 `<sha256>.part`。同一模型身份只允许一个下载任务。开始前以目录中的下载大小减可续传字节数估算增量，并用构造时注入的空间查询检查目标卷。切换还要计入新索引向量（int8、每向量缩放及数据库开销）和峰值批次暂存（含抢占时暂存的切换批次）。旧模型和旧向量一直占空间，不能提前抵扣。估算与启动复用同一计算，执行中遇到空间不足仍返回 50700（`StorageFull`）。下载记录使用 10000、10200（含 `done_bytes`、`total_bytes`）或 20000，已下载时 `download_current` 返回空。

1. 按目录中同一模型、同一 SHA-256 的 HTTPS 地址顺序调用 `Downloader`。出站策略由传输边界逐次执行；镜像重定向被拒绝时，该次请求停止，`Downloader` 返回 `ModelDownloadFailed`（50201），领域层可尝试该模型的下一个登记镜像。外部请求被策略拒绝时不回退到其他提供方，也不换模型。连接、HTTP、TLS 等传输失败可尝试同模型下一镜像，取消及磁盘错误结束任务。同址使用部分文件续传；换镜像先持久化清除旧的未验证字节，再记录新镜像 URL，避免重启时拼接。重启根据目录中匹配的 URL 和实际文件长度继续，HTTP 200 清空重写由 `Downloader` 负责。进度用文件累计字节，服务端没有总量时用目录大小。
2. 下载返回成功后计算文件 SHA-256。不符则删除部分文件并以 50004（`ModelChecksumMismatch`）结束下载任务。校验成功后刷盘，写入安装意图，同卷原子改名并同步目录，再提交已安装状态。重开时用安装意图与已改名文件对账，必要时重校验。只有已验证的最终文件能报告 20000。
3. 下载、验证和安装可被暂停或终止；下载部分文件保留供继续或用户重试。只有已安装文件能传给 `EmbedderFactory::load`。`preload` 在未下载时直接返回，模型已安装时与首次语义检索共用加载路径；下载成功本身不触发加载。

备选为使用 `cache_dir` 暂存。系统可清理缓存且目录可能跨卷，因此跨进程续传和原子安装都更难保证。`cache_dir` 仍由 B3f 按公开约定提供。

## 4. Embedder 生命周期与检索优先

建议由共享 `Core` 按完整 profile 缓存成功的 `Arc<dyn Embedder>`，同 profile 的并发首次调用共用一次加载。普通状态只保留当前实例，切换需要时再加载目标实例。加载、推理在受 `DeviceProfile.max_threads` 控制的阻塞线程池执行，持有实例的读者可完成既有调用。前台关闭后先等正在执行的工作结束，再释放缓存；恢复时按需加载。切换期允许两个驻留实例，真机测量双模型与峰值内存。加载或推理失败映射为 50002（`EmbeddingFailed`），内存不足为 50701（`OutOfMemory`），切换失败保留当前模型。备选是后台保留实例以减少冷启动，代价是后台常驻内存和进程被终止的概率；每批重新加载会有明显开销。

`embed` 串行同一实例上的推理。调度器只许可一个已经提交的后台推理批次，不在实例后面预排多个批次；出现等待的查询时，下一推理许可先给查询。检索的词法路独立启动；有可用线程时，语义路的推理只等待已提交批次、已启动的冷加载和更早的查询。调度器也优先给待检索工作分配下一个阻塞线程许可，`max_threads = 1` 时仍需等已占用的线程释放。索引读写和数据库事务不持有推理调度许可。批大小和首次冷载延迟按照 architecture.md §11 真机验证。

## 5. 模型切换状态机

建议用独立的持久化阶段；App 继续观察 api-v0 的任务状态。覆盖集合从所有当前 profile 已完成的文档开始，包括已移出库但按规则保留向量的文档。纯导入且从未产生向量需求的文档保持关键词可用。

| 阶段 | 转移与恢复 |
|---|---|
| 估算、排队 | `estimate_switch` 给剩余下载量、额外空间和待重算文档数。`switch_model` 拒绝当前模型（40000）、已有活动切换（40901）、空间不足（50700）。目标未下载就先创建下载任务，同一事务持久化切换和依赖。依赖失败时切换以 50201 结束，当前模型仍可用。 |
| 下载完成 → 重算 | 目标模型按需加载，逐文档、逐批写目标 profile。断点与 §2 相同。检索始终取当前 profile，直到切换提交生效。 |
| 重算 → 抢占 → 重算 | 新的 `Embed` 在切换完成当前批次并写入检查点后接手，切换任务进入 10301（`PausedPreempted`）。先用旧模型完成新成员向量化，使其可被检索。切换继续时纳入新成员；仍为成员的文档即使旧模型推理失败也要尝试目标模型，目标失败则切换失败，避免提交不完整的新库。已删除文档从两类任务移除。 |
| 重算 → 原子切换 | 在同一短事务中复核成员变化、待旧模型工作以及目标集合的完整性。并发新增若先提交，则纳入切换；若后提交，则直接用新的当前模型排队。原子写入当前 profile 和旧资源清理意图。提交前接受取消，提交后清理阶段的取消返回 40300（`NotAllowed`）。 |
| 原子切换 → 清理 → 完成 | 新检索取目标 profile，已开始的检索保留旧 profile 的读引用直到索引查询结束。等旧查询释放后清理旧 profile 的向量和缓存，旧 GGUF 仅在目标 profile 未共用同一文件时删除，随后保存 20000。重启识别已提交阶段并继续清理，后续切换须等清理结束。清理 I/O 失败保留数字错误状态和清理意图，已切换的当前模型仍可用。 |
| 提交前取消或失败 → 清理 | 停止新批次，等待在途写入退出，仅清除目标 profile 的部分或已完成向量、暂存和领域状态，保留当前模型及向量，已验证的目标 GGUF 可供再次切换。独占且尚在下载的依赖可取消，已有共享需求的下载继续。保存取消或失败终态前完成清理；重开按清理意图继续。 |

前后台暂停覆盖等待、重算和抢占阶段；重启先重建下载依赖及清理意图，再从保存的阶段恢复。旧模型和新模型的 profile 都从目录与索引契约取得，维度跟随 profile。备选是阻止建库直到切换结束，该做法会延迟新文档可用并违反 api-v0 §10.3。另一备选是切换后才异步补算新成员，会使切换瞬间语义覆盖倒退。

## 6. 检索、定位与历史

入口校验 `limit ∈ 1..=100`（无效值为 40000），库不存在返回 40400，库无成员返回 40001。读取当前 profile、全部可见成员与其中已完成的成员快照。用全部成员 `DocSet` 跑 `search_lexical`，用已完成集合和当前 profile 跑 `embed_query` 与 `search_vector`。即使向量命中数为零，`semantic_docs` 也记录实际提交给语义路的文档数，`total_docs` 记该次快照成员数。两路都接收用户原文，全程离线。

### 已确认的融合与超长规则

- 两路各取 `max(50, limit)` 个候选，融合后取前 `limit`。RRF 用 `k = 60`、从 1 开始的名次和两路等权，`score = Σ 1/(k + rank)`。按 f64 分数降序排列，导出为 f32。端口 top-k 边界的完全同分项按端口返回次序处理。
- 查询去掉首尾空白后只含 ASCII 字母和数字且两者都有，词法命中唯一时，同分优先该编号。其余同分按 `ChunkId` 升序。
- 无数字的 ASCII 问句按连续英文字母计词。至少四个词、有词法命中且每条命中的高亮段数均少于词数一半时，若语义路第一名是 `Semantic` 且位居融合结果第 2 至 10 位，给它加 `1/61` 并移到第一位。`Both` 已有两路贡献，不能重复加分。其余结果保持相对顺序。检索和问答在截断前共用此规则，已保存的历史保持原序。见 [F2D665 分组回归](../../../docs/search-F2D665.md)。
- 同一 `ChunkId` 同时进入两路候选才标 `Both`，保留词法路的 `matches`。单路分别标 `Lexical`、`Semantic`，同文档的不同块分别计分。
- `Embedder::count_tokens` 接收原文并对预处理后的正文计数。超过 `max_tokens` 时，只对完整原文做关键词检索，`semantic_docs = 0`，照常写历史；等于上限仍执行语义检索。M3 合并当前问题和上一轮问题后沿用这条规则。

实现后用中英文集比较 Recall@10，以 architecture.md §11 的 20 万分块目标验证延迟与内存。

**仅词法检索。** 模型未下载、模型加载失败（含加载阶段内存不足）、没有已完成的文档或查询超长时，返回词法结果，`coverage.semantic_docs` 为 0。`SearchCoverage` 保持 `total_docs` 和 `semantic_docs` 两个字段，首版不加 `semantic_status`。App 可统一提示“本次未使用语义检索”，也可独立查看模型下载状态。显式 `preload` 可以提前加载并报告数字失败状态。正常执行语义路时，推理失败、索引读失败和取消按对应状态返回。

**坐标与高亮。** `Hit.snippet` 用 `IndexHit.chunk.text`，文档名称取当前值。词法命中直接取 `IndexHit.matches` 的 Unicode 标量半开区间，语义单路为空，B3f 在公开出口换算成 UTF-16。页号沿用分块的零基页，`rects` 直接用 M1 的逐行 loose-box 合并结果，`crop_box`、`rotation` 读同页几何。显示框先取与 crop 的交集，再减 crop 左下原点得到 `(x,y,w,h)`，设 crop 尺寸为 `W,H`。转换到旋转后左上原点，然后以显示宽高分别归一化。无交集的框只保留原始 `rects`。

| 顺时针角度 | 显示空间矩形（归一化前） | 显示宽高 |
|---|---|---|
| 0° | `(x, H-y-h, w, h)` | `W,H` |
| 90° | `(y, x, h, w)` | `H,W` |
| 180° | `(W-x-w, y, w, h)` | `W,H` |
| 270° | `(H-y-h, W-x-w, h, w)` | `H,W` |

**历史与删除。** 每次成功检索在返回 `SearchId` 前用同一事务保存查询、库名、顺序和每条 `Hit` 快照（包括名称、原文、高亮、页和坐标）。零命中和仅词法检索照存，失败和取消不写。重新打开历史直接读快照。复用 M1 删除意图：标记删除时从查询可见集排除、撤掉向量化需求，并清空历史中该文档的快照内容，仅留 `None` 的原序位。再完成索引、PDF 副本和元数据的可恢复清理。检索提交历史时复核删除意图和文档存活，剔除并发删除项并重算覆盖分母、分子，防止删除后写回片段。向量库删除保留已有检索记录和库名快照。

只存 `ChunkId` 无法在改名、删除或重建后还原当时的快照，因此保存检索时的命中内容。

## 7. 文本预处理与版本

每个文档分块直接把 `Chunk.text` 原样交给 `embed_documents`；`count_tokens`、`embed_query` 接收查询原文。`preprocessing_version = 1` 对所有模型使用 `unicode-normalization 0.1.26` 做 NFC，再按 `char::is_whitespace` 去掉首尾空白，然后原样拼接各模型的前缀。预处理后正文为空的推理请求返回 40000。`EmbedderFactory::load` 对不支持的版本返回 40000。

M1 用 Unicode 标量和 NFKD 展开预算划分原文，只省略纯空白块。所有页去掉空白后都为空时才返回 42202（`PdfNoText`）。其余分块的正文、ID、偏移、几何和 `chunker_version = 1` 保持不变。词法索引独立做 NFKC、小写和切词。预处理版本变化时，新旧 profile 的向量不可比，沿用 §5 切换流程重算向量，原分块和词法索引继续使用。B5 用最终目录文件复验 M1 最大分块边界。

## 8. 测试矩阵

建议用 `ports` 的 `FakePdfExtractor`、`FakeIndexStore`、`FakeEmbedderFactory`、`FakeEmbedder`、`FakeDownloader` 和临时目录。需要控制时序时，由测试夹具给 Fake 调用加探针、屏障或错误脚本，控制批次、下载及索引返回顺序，避免用睡眠模拟竞态。恢复测试丢弃 `Core`，用同一 `data_dir` 和保留已提交内容的索引 Fake 重开，确认任务在前台通知前无端口调用。断言只依赖冻结的端口契约；词法排序夹具给定可区分的名次。备选为用真实 PDFium、推理或 SQLite 索引跨进程验收，留给一致性与 C1 集成测试，领域规则矩阵可独立判断失败。

| api-v0 依据 | 拟新增测试 | 可观察断言 |
|---|---|---|
| §5.2 `create_library` | `create_library_expands_group_once_and_queues_missing_vectors`、`create_library_rejects_empty_selection` | 展开、去重、固化成员；已完成不排队，缺模型先下载；空选择返回 40000。 |
| §5.2 `add_members` | `add_members_ignores_duplicates_and_shares_embedding` | 重复成员没有新工作，跨库同文档只进一个任务。 |
| §5.2 `remove_members` / `delete_library` | `remove_and_delete_drop_only_unshared_work_and_keep_vectors` | 已存向量保留；仍被其他库需要的工作保留；其他工作移除。 |
| §5.2 `retry_failed` | `retry_failed_enqueues_only_failed_members_and_restarts_download`、`cancelled_member_can_start_a_new_job` | 失败成员和标为 49900 的未完成成员可以重排，下载依赖重建；无失败时两个 ID 为空。 |
| §5.1 状态、读取及重名 | `library_states_and_order_follow_current_profile`、`create_and_rename_reject_duplicate_library_names` | 断言 20400、10200、20600、20000 的记录和各自进度字段。重名为 40900，未知 ID 为 40400。 |
| §6.2 两路合并、限定成员、全程离线 | `search_fuses_ranks_by_chunk_and_never_downloads` | 每路候选边界、名次公式、同块和同分、两个 `DocSet`、无网络调用。 |
| §6.2 `limit`、空库 | `search_enforces_limit_and_rejects_empty_or_missing_library` | 1 和 100 生效，0 和 101 返回 40000；空库为 40001，未知库为 40400。 |
| §6.2 成功写历史；§8 读快照 | `search_commits_snapshot_even_with_zero_hits`、`history_returns_saved_snapshot_after_rename` | 返回 ID 可立即读出，零命中也保存，失败或取消不建记录。文档/库改名及库删除后历史仍读原快照。 |
| §6.2 无模型；任务 §5 的加载失败 | `search_uses_lexical_only_for_missing_or_unloadable_model` | 原文走词法，语义覆盖为零，无向量查询，结果可从历史读取。显式 `preload` 加载失败返回对应数字状态。 |
| §6.1 覆盖与查询超长 | `search_during_build_covers_all_lexically_and_only_ready_semantically`、`search_at_limit_embeds_and_over_limit_saves_lexical_history` | 未完成文档和无命中的已完成文档正确计入各自集合。等于上限执行语义，上限加一时完整原文只走词法，语义覆盖为零，历史可读。 |
| §6.2 首次加载及排队 | `preload_and_first_search_share_model_load`、`search_runs_before_next_embedding_batch` | 无下载时 preload 不加载，已有文件时共用一次加载；稳态复用；查询先于下一批。 |
| §6.3 单页、按行、loose box、平台坐标 | `search_preserves_line_boxes_and_transforms_all_page_rotations`、`search_uses_original_scalar_matches_for_lexical_hits` | 保持页号和 M1 行框，断言非零 crop 原点、裁剪及四种旋转，对应 iOS 原框及 Android 显示框；包含补充平面字符、组合字符和零高亮语义命中。B3f 用契约验证公开 UTF-16，C1 用 PDFKit 验收原文定位。 |
| §9 目录、当前模型 | `model_listing_uses_injected_catalog_and_default` | 两个目录角色、默认/当前标志和下载状态由注入目录及当前指针产生；领域测试用假名称和维度。 |
| §9 下载及 `preload` | `download_current_deduplicates_and_returns_none_when_installed`、`download_resumes_and_publishes_only_verified_file`、`checksum_mismatch_removes_partial_and_fails_job`、`download_tries_next_registered_mirror_after_50201` | 合并下载；同址 Range/200 由 Fake 模拟；异址重启，同模型镜像失败码为 50201 时可换登记镜像；校验通过才发布，坏摘要以 50004 结束。 |
| §9 `estimate_switch`、切换拒绝条件 | `estimate_switch_counts_retained_docs_remaining_bytes_and_peak_space`、`switch_rejects_current_active_or_insufficient_space` | 已向量化且移出库的文档仍计入；未完成下载只计剩余量；注入可用空间，分别断言 40000、40901、50700，无任务副作用。 |
| §9 下载依赖及取消 | `switch_lists_download_before_dependent_switch`、`cancel_switch_cleans_only_target_vectors`、`cancel_committed_switch_returns_not_allowed` | 两个任务可见；提交前显式取消为 49900，只清目标向量；提交后清理时取消返回 40300。 |
| §10.3 两条队列 | `import_and_embedding_lanes_run_independently` | 阻塞任一队列，另一队列仍有进展；各队列内只一个活动工作。 |
| §10.3 向量化队列的顺序 | `embed_preempts_switch_at_checkpoint_and_extends_target_set` | 下载先于依赖；批次提交后进入 10301；旧模型向量化完再恢复切换；提交前补齐新成员。 |
| §10.3 下载失败 | `failed_download_fails_dependents_with_model_download_failed` | 下载保留原数字状态，依赖任务失败码为 50201，用户重试生成新任务。 |
| §10.3 合并 | `queued_embed_merges_demands_and_returns_same_job_id` | 多次排队同 ID，集合并集，已认领文档不重复。 |
| §10.3 进入后台 | `background_waits_for_batch_commit_and_pauses_inference_error` | 进入后台方法等已提交批次结果和检查点、无新推理；后台时返回的推理失败只暂停。 |
| §10.3 回到前台 | `foreground_resumes_same_embed_job_at_next_chunk`、`reopen_pauses_jobs_and_resumes_durable_batch` | 暂停/重开为 10300，保留 job ID 与进度，回到前台后从下一块继续；索引先于元数据的崩溃窗口可恢复。 |
| §10.3 后台中的回答 | M3 `suspend_streams_persists_partial_answer_as_network_interrupted` | 回答在后台短时继续，系统到期调用后以 50401 保存部分内容；M2 沿用 M1 入口。 |
| §10.3 保持屏幕常亮 | `running_embedding_jobs_are_observable_for_idle_timer` | 通过状态流观察三种任务何时进入或离开 10200；App 屏幕常亮开关由 B3f 所用契约及客户端验证。 |
| §10.3 进度频率 | `embedding_progress_coalesces_within_250_ms` | 向量和下载进度每 250 ms 最多一次，终态和最终进度可读。 |
| §10.3 结束任务；§10.2 结果、取消与流 | `terminal_jobs_keep_results_until_dismiss_or_30_days`、`watch_cancel_drains_events_without_canceling_job` | 未结束取结果为 42500；已结束结果可读，dismiss 或过期后不再列出；取消观察不取消任务。 |
| B3 后续任务第五节与 architecture.md §11 | `switch_reopen_resumes_target_checkpoint_and_cleans_after_commit`、`switch_keeps_old_search_alive_through_commit` | 重算和清理两个崩溃点；当前指针原子切换，旧查询能完成，最后删除旧向量及 GGUF。 |
| §3.2 删除；§8 历史快照占位 | `delete_document_clears_live_search_and_historical_snapshot`、`delete_document_prevents_inflight_search_or_embed_republishing` | 任务、成员、索引、PDF 副本和历史快照同时覆盖，历史仅保留占位，重开完成待清理；M3 对话引用补同类断言。 |
| §12 数字状态与 §15 原文 | `embedding_persists_retryable_inference_and_storage_errors`、`search_propagates_index_inference_and_cancellation_errors`、`embed_receives_original_chunk_and_query_text` | 断言实际分支的状态码和重试标记，覆盖 40403、49900、50000、50002、50003、50004、50201、50301、50400、50401、50700、50701、52600。原文保留组合字符、换行、首尾空白。 |

集成与真机验收按 architecture.md §11，另测 20 万分块上向量 top-50 P95 ≤ 150 ms、词法 P95 ≤ 50 ms、检索常驻增量 ≤ 300 MB、发出取消到停止 < 100 ms。记录冷载、文档暂存装配峰值、两模型并存及 iPhone 前台/后台切换。中英文评测分别记录混合和向量 Recall@10，中文混合召回不能低于纯向量。B5 最终模型仍须验证分块上限和 GGUF 一致性；int8 与 f32 top-10 重合率门槛为各模型 ≥ 95%。Fake 测试验证行为，性能和向量质量由实测验收。

## 9. 实现拆分

| PR | 依赖与交付 | 独立验证 |
|---|---|---|
| M2a 成员、向量化、模型下载 | 等 P4 合并，基于 M1 空白分块修正与批准后的 `ports`。加入成员、模型与任务持久化、下载、`preload` 和普通向量化，使用数字状态码及批准的存储与取消规则。 | 运行 §8 的成员、下载、队列、前后台、恢复用例，Fake 验证整篇发布与失败重试。 |
| M2b 模型切换 | 依赖 M2a 的下载、嵌入状态和批次执行。加入估算、切换阶段、抢占、旧 profile 引用及清理。 | 用 Fake 同时检索两个 profile，验证下载依赖、抢占、取消、进程终止和提交后清理；公共检索在 M2c 接入。 |
| M2c 检索与检索历史 | 依赖 M2a 的库和当前向量、M2b 的切换快照与引用，按 §6 已确认的规则实现。追加检索快照和删除集成；M3 接入对话历史。 | 用 Fake 验证覆盖、RRF、定位、高亮、历史、并发删除；B3f 验证绑定和公开契约，C1 运行真实集成与真机指标。 |

各 PR 验证 `cargo test --locked -p mk-domain`、`cargo clippy --locked -p mk-domain --all-targets -- -D warnings` 和 `python3 scripts/check-deps.py`。备选为一次合入全部 M2，跨服务的状态与错误难以逐块验收；按 M2a → M2b → M2c 评审可先锁定持久化和恢复行为。

## 10. 已批准的接口决定

| 事项 | M2 使用的契约 | 实现归属 |
|---|---|---|
| 搜索范围与历史 | `SearchCoverage { total_docs, semantic_docs }`，首版不加 `semantic_status`。超长词法检索和零命中都按成功写历史，失败和取消不写。 | M2c 按 api-v0 §6 与 §8 实现，Swift、Kotlin 以覆盖数展示。 |
| 整篇向量发布 | `put_vectors(doc, profile, vectors)` 按分块写入顺序原子替换整篇向量。数量或维度不符返回 40000，失败保留原向量，同样参数可重放。`vector_profiles(doc)` 只列完整 profile。 | P1 将语义写入端口及一致性套件，M2a 据此恢复。整篇 f32 装配若超过实测内存预算，再评审流式暂存接口。 |
| 正文版本 | `EmbeddingProfile.preprocessing_version: u32` 参与完整 profile 身份；`EmbedderFactory::load` 校验支持的版本；`count_tokens` 与推理使用同一正文规则。 | P1 和 #22 完成端口及 embed 支持，B3f 构造目录时使用 embed 提供的版本常量。索引格式版本和 App 绑定无需因该字段调整。 |
| 模型镜像 | 沿用 `Downloader::download(...) -> Result<()>`，不新增 `OutboundDenied`。模型目录内的 HTTPS 镜像对应同一模型和同一 SHA-256，镜像重定向被出站策略拒绝后按 50201 处理，可尝试同模型的下一登记地址。外部策略拒绝不可回退到其他提供方。 | B3d 的传输边界执行出站策略，M2a 负责目录内顺序及 SHA-256 校验。 |
| 取消与重试 | 取消向量化后，尚未完成的成员保存 49900，`retryable=false`；`retry_failed` 可为这些成员开启新任务。模型切换提交后清理期间取消返回 40300。 | M2a、M2b 分别按 api-v0 §5、§9 实现。 |
| 可用空间 | `domain::Core` 构造时接收查询 `data_dir` 所在卷可用字节数的函数或 trait。真实实现由 B3f 注入，测试注入确定值。领域层无需平台相关代码，App 签名无需增加容量查询适配器。 | B3f 提供平台能力，M2a、M2b 用于下载前检查和切换估算。 |
| 数字状态 | 对外使用 `Status { code: u32, retryable: bool }`、`CoreError::Failure { status }` 和 api-v0 的状态记录。删除 `ErrorInfo.detail`，错误与状态不携带描述文字。 | P2 提供唯一的 `mk_ports::status`，P3 和 P4 在 P2 合并后分别更新公开 API 和领域层。P4 合并后再开发 M2a。 |
