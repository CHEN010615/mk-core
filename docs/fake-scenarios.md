# Fake 场景

对应冻结的 api-v0 §14。通过 `CoreConfig.fake.scenario` 选择场景，`speed` 用于加快模拟进度。

| 场景 | 初始数据 |
| --- | --- |
| `default` | 3 个分组、20 个文档、2 个向量库、5 条历史、2 个已配置的厂商 |
| `empty` | 只有默认分组，没有文档或已配置厂商，向量模型尚未下载 |
| `errors` | 从 `default` 初始化，额外启用下表的失败输入 |
| `large` | 2,000 个文档、20 个向量库、500 条历史 |

## `errors` 已覆盖的触发方式

导入测试用带 `%PDF-` 文件头的输入，进入前台后以表内文件名导入。失败项出现在 `JobResult::Import.items`。目录导入按文件名匹配。

| 文件名 | 错误码 |
| --- | --- |
| `fake-encrypted.pdf` | `PdfEncrypted` |
| `fake-corrupted.pdf` | `PdfCorrupted` |
| `fake-no-text.pdf` | `PdfNoText` |

调用 `providers().test_connection(...)` 时，使用合法地址（例如 `https://example.invalid/v1`）和非空测试 Key。以下 `model_name` 值会在 `ConnectionTestResult.error` 返回对应错误。也可使用已配置厂商的保存 Key，缺少 Key 时先返回 `ApiKeyMissing`。Fake 不发网络请求。

| `model_name` | 错误码 |
| --- | --- |
| `fake-api-key-invalid` | `ApiKeyInvalid` |
| `fake-rate-limited` | `RateLimited` |
| `fake-model-not-found` | `ProviderModelNotFound` |
| `fake-content-rejected` | `ContentRejected` |
| `fake-provider-unavailable` | `ProviderUnavailable` |
| `fake-provider-error` | `ProviderError` |
| `fake-network-unavailable` | `NetworkUnavailable` |
| `fake-network-timeout` | `NetworkTimeout` |
| `fake-network-interrupted` | `NetworkInterrupted` |
| `fake-tls-error` | `TlsError` |

`cargo test -p mk-api --test errors` 覆盖上述 13 个触发输入，并验证其他场景不受影响。其余错误码及对应测试仍待补齐。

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

[示例 PDF](../crates/api/fixtures/pdf/sample.pdf) 与 [片段坐标 JSON](../crates/api/fixtures/pdf/passages.json) 已生成。PDFium 从每行字符框测得原始矩形，并用实际渲染检查显示矩形。

| 用例 | 叠加效果 |
| --- | --- |
| 普通页的跨行片段 | [高亮截图](../crates/api/fixtures/pdf/ordinary-multiline.png) |
| 顺时针旋转 90° | [高亮截图](../crates/api/fixtures/pdf/rotated.png) |
| 裁剪框左下角为 (36, 48) 点 | [高亮截图](../crates/api/fixtures/pdf/offset-crop.png) |

[生成步骤和坐标换算](../crates/api/fixtures/pdf/README.md)记录了字体来源和校验方法。运行时接入仍待完成。

## A3 待完成

- 补齐错误码触发清单和测试，对已可自然触发的错误复用对应服务行为。
- 让运行时使用示例 PDF 的 JSON 坐标，并将内嵌夹具数据迁出 Rust，供 A5 读取。
- `persist` 保存带版本的状态快照。重开时先恢复厂商配置，再同步 `SecretStore`。快照保留任务进度和待处理来源令牌，不保存 API Key。重启集成测试验证任务先暂停，再从上次进度继续，失效来源记为 `Interrupted`。

## 首批改动验证

- `cargo fmt --all --check` 和 `rustfmt --edition 2021 --check crates/api/src/services/*.rs` 通过。
- `cargo clippy --workspace --all-targets -- -D warnings` 通过，`cargo test --workspace` 共 20 项通过。
- `python3 scripts/check-deps.py` 和 `scripts/test-check-deps.sh` 通过。
- `scripts/build-ios-fake.sh` 的设备、模拟器切片均构建成功，Swift 绑定、FFI 头文件和 modulemap 与 A2 基线的 `diff -ru` 无差异。
- PDF 生成器重复运行的五个产物各自逐字一致。生成器核对了 10 页、20 个矩形的实际渲染位置，旋转和裁剪页已有截图。App 真机渲染未验证。
