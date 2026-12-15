# api-v0 契约用例

`cases/*.json` 的每个文件是用例数组。Rust 直接调用 `mkcore`，Kotlin 用 JVM 上生成的 UniFFI 绑定调用宿主机动态库。执行器把返回值和事件转换成以下 JSON 形式，再与用例比较。B3f 将在真实 core 上运行适用的用例。

## 用例

```json
{
  "id": "rename-group",
  "scenario": "empty",
  "speed": 32,
  "fake_only": false,
  "steps": [
    {"call": "core.open", "expect": null},
    {"call": "groups.create_group", "args": ["实验"], "expect": {"name": "实验"}, "save": {"group": "/id"}},
    {"call": "groups.rename_group", "args": [{"$var": "group"}, "复盘"], "expect": {"name": "复盘"}}
  ]
}
```

- `id` 在所有文件中唯一。`scenario`、`speed` 和可省略的 `persist` 对应 `FakeOptions`。省略 `persist` 时使用内存状态。每个用例使用独立的临时数据目录。
- `fake_only: true` 用于依赖 Fake 固定触发词、预置数量或队列脚本的用例。其余用例描述真实 core 也要满足的行为。B3f 需要为联网问答和模型任务配置确定性的测试提供方及模型下载源。
- `call` 使用形如 `service.method` 的 snake_case 名字。`args` 是按签名顺序传入的 JSON 数组，省略表示无参。每步使用 `expect` 或 `events`。方法失败时比较 `{"error":{"code":40000,"retryable":false}}`。成功的无返回值方法使用 `null`。
- 记录使用 snake_case 字段。枚举用 PascalCase 字符串或带字段的对象，例如 `"Files"` 或 `{"Import":{"items":[]}}`。任务、导入、文档向量化、向量库、下载、对话轮次、连接测试和后台运行都用状态记录，其中 `status` 包含数字 `code` 和布尔值 `retryable`。例如已暂停的任务状态是 `{"state":{"status":{"code":10300,"retryable":false}}}`。对象匹配期望中列出的字段，数组按长度和顺序比较。用例省略动态时间戳。按 [状态码表](https://github.com/CHEN010615/MineKnowledge/blob/aae1aae05bd58d0aef9089ab9c8788c947111bfc/docs/status-codes.md) 在期望中列出该状态的可选字段。无值用 `null` 断言，有值用确定值或 `{"$not":null}` 断言。
- `save` 把实际结果中的值按 JSON Pointer 存入变量。`""` 表示整个结果。后续步骤在参数和期望中使用 `{"$var":"group"}` 引用。`{"$fixture":"chat.json#/config/model_ref"}` 从 `crates/api/fixtures/` 读取值。变量和夹具引用都可以嵌套。
- `{"$any":true}` 匹配任何存在的值。`{"$nonempty":true}` 匹配非空字符串或数组。`{"$not":pattern}` 检查值与模式不匹配。`{"$starts_with":"prefix"}` 检查文本前缀。`{"$excludes":["sensitive"]}` 检查字符串中没有指定子串。

`known_failure` 放在用例最后一步，包含 `section`（api-v0 条目）、`reason` 和当前错误行为的 `actual` 模式。用例仍执行并检查契约期望，只接受已记录的那种不一致。错误行为改变、用例配置无效或契约意外通过均使执行器失败。

## 流

打开流的调用返回一个句柄。用 `save` 保存句柄，再传给下列操作。

| 操作 | 行为 |
| --- | --- |
| `stream.next(handle)` | 读取一次，流关闭时返回 `null`。 |
| `stream.take_until(handle, pattern)` | 逐个读取直到匹配指定事件，返回该事件。先关闭会导致用例失败。 |
| `stream.drain(handle)` | 读取到关闭为止。结果包含事件和最后一次读取到的 `null`。 |
| `stream.cancel(handle)` / `stream.drop(handle)` | 分别调用流的取消方法或释放句柄。 |

`stream.drain` 可以用事件序列检查返回值。

```json
{
  "call": "stream.drain",
  "args": [{"$var": "answer"}],
  "events": {
    "mode": "ordered",
    "sequence": [
      {"Started": {}},
      {"$one_or_more": {"Delta": {"text": {"$nonempty": true}}}},
      {"Finished": {"turn": {"status": {"status": {"code": 20000, "retryable": false}}}}},
      null
    ]
  }
}
```

`exact` 消费整个序列。`ordered` 可以跳过无关事件。`{"$one_or_more":pattern}` 需要至少一个匹配项。相邻模式应匹配不同的事件。以事件加 `null` 收尾时，该事件必须紧邻流结束。用例按实际事件和回调同步，超时只用于报告卡住的调用。

App 的默认分支由 App 侧验证（api-v0 §1.8）。生成的绑定和 core 库一起发布，执行器收到的都是绑定已声明的事件。

## 适配器和扫描

- `adapters.files` 以测试文件键为索引。文件配置包含 `name`，以及 UTF-8 的 `content` 或 `crates/api/fixtures/` 内的 `pdf` 路径。可选 `token` 提供持久令牌。适配器使用 `AdapterError::Failure { code }`（Kotlin `AdapterException.Failure(code)`）返回配置的错误码。`read_error` 指定回调错误的数字状态码，`fail_after` 指定在故障前可读的字节数。
- `adapters.folders` 以测试目录键为索引。`name` 指定目录名，`entries` 把相对路径映射到测试文件键，可用 `token` 配置目录令牌。导入调用的首参是文件键清单或目录键，第二个参数是实际分组 ID。
- `adapters.data_dir_name` 指定用例临时目录内的数据目录名。
- `block_read: true` 将首次读取停在适配器边界。`file.await_read(file_key)` 等待回调到达，`file.release(file_key)` 放行。用例可在两步之间观察正在进行的任务或取消任务。
- `documents.scan(query, limit)` 和 `history.scan(limit)` 循环调用公开列表方法，跟随每个游标直到末页，返回 `total`、`unique` 和 `pages`。游标重复时失败。

## 运行

从仓库根目录运行 `scripts/run-contract-rust.sh` 或 `scripts/run-contract-kotlin.sh`。Kotlin 工程使用 JDK 17、Gradle 8.14.3 和 Kotlin 2.2.20。绑定由宿主机动态库生成到临时目录。

`MK_CONTRACT_CASES_DIR` 可指向临时的用例目录，用于验证误写的期望会触发失败。`MK_CONTRACT_SPEED` 是用例速度的乘数，默认 1。

## 联网问答（0.3.0）

`chats.create_chat` 必传引用。`chats.ask` 和 `chats.retry_last` 在原参数后传入 `chat.json#/config` 和独立的合成 Key。`chats.test_connection` 接收目标和合成 Key，`chats.fits_rag` 接收两个整数。授权由 `chats` 管理。回环目标仅供模拟服务使用。不要在用例中写真实凭据。

`error-secret-unavailable` 和缺少默认模型的 40402 由 App 覆盖。`chat-config-boundaries` 覆盖预算、空 Key 与 URL，主流程检查过期引用，停止用例检查重新生成失败后仍可读取原轮次。
