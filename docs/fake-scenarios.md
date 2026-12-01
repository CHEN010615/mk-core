# Fake 场景

对应冻结的 api-v0 §14。通过 `CoreConfig.fake.scenario` 选择场景，`speed` 用于加快模拟进度。

| 场景 | 初始数据 |
| --- | --- |
| `default` | 3 个分组、20 个文档、2 个向量库、5 条历史、2 个已配置的厂商 |
| `empty` | 只有默认分组，没有文档或已配置厂商，向量模型尚未下载 |
| `errors` | 从 `default` 初始化，额外启用下表的失败输入 |
| `large` | 2,000 个文档、20 个向量库、500 条历史 |

## 错误码触发方式

标为「任意场景」的错误按服务本身的规则触发。其余固定输入只在 `errors` 中生效。导入场景用带 `%PDF-` 文件头的输入，除非该行另有说明。上传的文档内容可以任意，只需避免 SHA-256 去重。问答的触发词与问题全文精确匹配。连接测试填写有效 HTTPS 地址和非空测试 Key。Fake 的问答和连接测试均无外网请求。

| 错误码 | 场景与触发方式 | 测试函数 |
| --- | --- | --- |
| `Internal` | `errors`，导入 `fake-internal.pdf`，检查 `JobResult::Import` 的失败项 | `errors_scenario_reports_pdf_failures_in_import_results` |
| `Cancelled` | 任意场景，文件正在读取时取消导入，当前文件的失败项带该错误，尚未开始的文件为 `NotProcessed` | `cancelling_an_active_import_reports_the_discarded_file` |
| `NotFound` | 任意场景，删除不存在的分组 | `invalid_group_operations_report_natural_errors` |
| `InvalidArgument` | 任意场景，创建名称全为空白的分组 | `invalid_group_operations_report_natural_errors` |
| `NameConflict` | 任意场景，创建与现有分组同名的分组 | `invalid_group_operations_report_natural_errors` |
| `NotAllowed` | 任意场景，删除默认分组「未分组」 | `invalid_group_operations_report_natural_errors` |
| `StorageFull` | `errors`，导入 `fake-storage-full.pdf`，检查 `JobResult::Import` 的失败项 | `errors_scenario_reports_pdf_failures_in_import_results` |
| `StorageLocked` | 任意场景，在已打开的 `data_dir` 上再次调用 `open_core` | `open_reports_storage_and_secret_errors` |
| `StorageCorrupted` | `errors`，以末级目录名为 `fake-storage-corrupted` 的 `data_dir` 打开。使用持久化时，任意场景上的损坏快照或未知快照版本也会报此错误 | `open_reports_storage_and_secret_errors`、`opening_rejects_corrupted_and_unknown_snapshot_versions` |
| `SecretUnavailable` | 任意场景，打开时 `SecretStore.list_keys` 返回 `Unavailable` | `open_reports_storage_and_secret_errors` |
| `FileUnreadable` | 任意场景，导入时 `FileSource.read` 返回 `NotFound` | `imports_surface_adapter_errors_and_non_pdf_content` |
| `FilePermissionDenied` | 任意场景，导入时 `FileSource.read` 返回 `PermissionDenied` | `imports_surface_adapter_errors_and_non_pdf_content` |
| `FileNotDownloaded` | 任意场景，导入时 `FileSource.read` 返回 `NotDownloaded` | `imports_surface_adapter_errors_and_non_pdf_content` |
| `NotPdf` | 任意场景，导入文件名带 `.pdf` 且缺少 `%PDF-` 文件头的文件 | `imports_surface_adapter_errors_and_non_pdf_content` |
| `PdfEncrypted` | `errors`，导入 `fake-encrypted.pdf` | `errors_scenario_reports_pdf_failures_in_import_results` |
| `PdfCorrupted` | `errors`，导入 `fake-corrupted.pdf` | `errors_scenario_reports_pdf_failures_in_import_results` |
| `PdfNoText` | `errors`，导入 `fake-no-text.pdf` | `errors_scenario_reports_pdf_failures_in_import_results` |
| `ModelNotDownloaded` | `errors`，在向量库中加入新导入的 `fake-model-not-downloaded.pdf` | `model_failures_mark_documents_and_retry_failed_recovers` |
| `ModelDownloadFailed` | `errors`，在向量库中加入新导入的 `fake-model-download-failed.pdf`，检查下载任务与依赖它的文档 | `model_failures_mark_documents_and_retry_failed_recovers` |
| `ModelChecksumMismatch` | `errors`，在向量库中加入新导入的 `fake-model-checksum-mismatch.pdf`，检查下载任务。依赖任务报 `ModelDownloadFailed` | `model_failures_mark_documents_and_retry_failed_recovers` |
| `EmbeddingFailed` | `errors`，在向量库中加入新导入的 `fake-embedding-failed.pdf` | `model_failures_mark_documents_and_retry_failed_recovers` |
| `OutOfMemory` | `errors`，在向量库中加入新导入的 `fake-out-of-memory.pdf` | `model_failures_mark_documents_and_retry_failed_recovers` |
| `JobConflict` | 任意场景，向量模型切换任务结束前再次调用 `switch_model` | `a_second_model_switch_conflicts` |
| `JobNotFinished` | 任意场景，导入任务正在读取文件且结果尚未汇总时调用 `job_result` | `cancelling_an_active_import_reports_the_discarded_file` |
| `LibraryEmpty` | 任意场景，移除向量库的所有成员后检索 | `chat_and_search_preconditions_report_natural_errors` |
| `ChatReadOnly` | 任意场景，删除对话所属的向量库后提问 | `chat_and_search_preconditions_report_natural_errors` |
| `ChatBusy` | 任意场景，一轮生成期间对同一对话再次提问 | `chat_and_search_preconditions_report_natural_errors` |
| `PrivacyNoticeRequired` | `empty`，指定模型创建对话，在确认联网提示前提问 | `chat_and_search_preconditions_report_natural_errors` |
| `ModelNotConfigured` | 任意场景，在默认模型未设置时用默认模型创建对话，可用 `empty` | `chat_and_search_preconditions_report_natural_errors` |
| `ContextTooSmall` | `errors`，问题为 `fake-context-too-small` | `errors_scenario_ends_failed_turns_and_keeps_partial_answers` |
| `ApiKeyMissing` | 任意场景，确认联网提示后用未设置 Key 的模型提问，可用 `empty` | `chat_and_search_preconditions_report_natural_errors` |
| `ApiKeyInvalid` | `errors`，模型名或问题为 `fake-api-key-invalid` | `errors_scenario_reports_connection_failures_without_network`、`errors_scenario_ends_failed_turns_and_keeps_partial_answers` |
| `RateLimited` | `errors`，模型名或问题为 `fake-rate-limited`，问答先发 `Delta` | `errors_scenario_reports_connection_failures_without_network`、`errors_scenario_ends_failed_turns_and_keeps_partial_answers` |
| `ProviderModelNotFound` | `errors`，模型名或问题为 `fake-model-not-found` | `errors_scenario_reports_connection_failures_without_network`、`errors_scenario_ends_failed_turns_and_keeps_partial_answers` |
| `ContentRejected` | `errors`，模型名或问题为 `fake-content-rejected` | `errors_scenario_reports_connection_failures_without_network`、`errors_scenario_ends_failed_turns_and_keeps_partial_answers` |
| `ProviderUnavailable` | `errors`，模型名或问题为 `fake-provider-unavailable` | `errors_scenario_reports_connection_failures_without_network`、`errors_scenario_ends_failed_turns_and_keeps_partial_answers` |
| `ProviderError` | `errors`，模型名或问题为 `fake-provider-error` | `errors_scenario_reports_connection_failures_without_network`、`errors_scenario_ends_failed_turns_and_keeps_partial_answers` |
| `NetworkUnavailable` | `errors`，模型名或问题为 `fake-network-unavailable` | `errors_scenario_reports_connection_failures_without_network`、`errors_scenario_ends_failed_turns_and_keeps_partial_answers` |
| `NetworkTimeout` | `errors`，模型名或问题为 `fake-network-timeout` | `errors_scenario_reports_connection_failures_without_network`、`errors_scenario_ends_failed_turns_and_keeps_partial_answers` |
| `NetworkInterrupted` | `errors`，模型名或问题为 `fake-network-interrupted`，问答先发 `Delta` | `errors_scenario_reports_connection_failures_without_network`、`errors_scenario_ends_failed_turns_and_keeps_partial_answers` |
| `TlsError` | `errors`，模型名或问题为 `fake-tls-error` | `errors_scenario_reports_connection_failures_without_network`、`errors_scenario_ends_failed_turns_and_keeps_partial_answers` |

连接失败出现在 `ConnectionTestResult.error`。问答失败通过 `Finished { turn }` 返回，轮次状态为 `Failed`。限流和连接中断已经流出的文本可在历史中查看。

向量化固定输入首次进入队列时触发。包含下载失败触发文档的任务会先模拟一次新的下载，哪怕当前模型已缓存。查看下载任务及 `EmbeddingState::Failed`，然后对文档所在向量库调用 `retry_failed`。同一任务里的下载只有一次模拟失败，受其影响的文档重试时正常处理。

`cargo test -p mk-api --test errors` 运行表内的场景函数，核对实际观察到的错误码与冻结的 `ErrorCode` 枚举一致。该测试也确认普通场景中的固定输入可正常使用。

## `large` 分页与耗时

运行 `cargo test -p mk-api --test large -- --nocapture`。测试遍历全部文档与历史，检查唯一 ID、顺序、游标和末页，并打印各列表接口耗时。以下为本机 Debug 构建的一次实测，测试不以该数字作为阈值。

| 列表 | 调用次数 | 合计耗时 | 单次最长 |
| --- | ---: | ---: | ---: |
| 文档 | 10 | 57.604 ms | 10.129 ms |
| 历史 | 3 | 302.501 µs | 115.792 µs |
| 向量库 | 1 | 241.041 µs | 241.041 µs |
| 分组 | 1 | 64.625 µs | 64.625 µs |
| 向量模型 | 1 | 3.542 µs | 3.542 µs |
| 厂商 | 1 | 2.625 µs | 2.625 µs |
| 任务 | 1 | 0.417 µs | 0.417 µs |

## 示例 PDF 坐标夹具

[示例 PDF](../crates/api/fixtures/pdf/sample.pdf) 与 [片段坐标 JSON](../crates/api/fixtures/pdf/passages.json) 已生成。PDFium 用每个字符的完整字形框合并得到行矩形。Fake 在打开时将 PDF 写到 `data_dir/samples/sample.pdf`，检索、回答引用和历史快照共用片段 JSON 里的页码与坐标。

| 用例 | 叠加效果 |
| --- | --- |
| 普通页的跨行片段 | [高亮截图](../crates/api/fixtures/pdf/ordinary-multiline.png) |
| 顺时针旋转 90° | [高亮截图](../crates/api/fixtures/pdf/rotated.png) |
| 裁剪框左下角为 (36, 48) 点 | [高亮截图](../crates/api/fixtures/pdf/offset-crop.png) |

[生成步骤和坐标换算](../crates/api/fixtures/pdf/README.md)记录了字体来源和校验方法。

## 重启与持久化

设 `CoreConfig.fake.persist = true` 后，同一个 `data_dir` 会载入 `fake-state.json`。初次打开时用所选场景初始化，之后用保存的文档、分组、向量库、历史、厂商配置和任务恢复。需要完整重置时，请换一个测试数据目录。

- 未完成的任务在重开时暂停，调用 `jobs().enter_foreground()` 后继续。仍需复制的文件从头读取，已完成文件不再读取。缺少令牌或无法恢复的来源记为 `Interrupted`。
- 生成中的回答保留已流出的文字，状态改为 `Failed { NetworkInterrupted }`。
- Key 留在 `SecretStore`。重开时由 `SecretStore.list_keys` 同步配置状态。
- 损坏或版本不匹配的快照返回 `StorageCorrupted`。设为 `false` 时使用内存场景，不读写快照。

## 可复用的夹具

[`crates/api/fixtures`](../crates/api/fixtures) 中的 `scenarios.json` 定义初始数量，`document_names.json` 定义文档名称，`providers.json` 和 `embedding_models.json` 定义厂商与模型，`answers.json` 定义模拟回答模板。`pdf/passages.json` 定义片段原文及坐标。Fake 将它们嵌入产物，A5 可以直接读取这些文件。
