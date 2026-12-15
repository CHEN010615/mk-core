# 真实版 Core 0.3.0

## iOS 接入

SwiftPM 精确依赖本仓库的 `0.3.0`。正式 App 选择 `MKCore`，模拟数据和 UI 回归选择 `MKCoreFake`，Swift 代码都使用 `import MKCore`。标签中的清单指向同一版本的 GitHub Release 附件并校验 SHA-256。

从 0.2 升级时移除 `SecretStore` 和 `ProviderService`，由 App 保存目录、默认模型和密钥。创建会话时必传 `ModelRef`。问答和重试传入本轮 `ChatConfig` 与独立密钥，连接测试传入 `ChatTarget` 与独立密钥。旧 Fake 的一次性交接见[迁移说明](fake-scenarios.md)。真实版使用独立目录，旧开发版 SQLite v7 不会自动升级到 v8。

`mk-api` 默认构建 Fake。真实版使用 `--no-default-features --features real`，iOS 还要开启 `metal`。同一个进程只能链接一种实现。两版使用同一套生成绑定和同一个 `open_core` 签名。

## 主机开发

准备 CMake、Ninja、libclang 和 [PDFium 归档](../crates/pdf/README.md)。llama.cpp 依赖和离线构建方法见 [mk-embed](../crates/embed/README.md)。

```sh
target=$(rustc -vV | awk '/^host:/ {print $2}')
manifest=crates/pdf/native/archives.json
url=$(jq -er --arg t "$target" '.[$t].url' "$manifest")
sha=$(jq -er --arg t "$target" '.[$t].sha256' "$manifest")
MK_PDFIUM_DIR=$(crates/pdf/native/install.sh "$target" "$url" "$sha" "$HOME/.cache/mk-pdfium")
export MK_PDFIUM_DIR

cargo test --locked -p mk-api --no-default-features --features real
cargo clippy --locked -p mk-api --no-default-features --features real --all-targets -- -D warnings
MK_CORE_VARIANT=real scripts/check-bindings.sh
```

真实版忽略 `FakeOptions`。使用独立的绝对数据和缓存目录。索引读连接数取设备线程数和 4 的较小值，向量缓存分配设备内存预算的四分之一。模型目录包含 Qwen3-Embedding-0.6B 和 multilingual-e5-small。向量化模型由用户使用时下载。

联网问答将本轮配置和独立 Key 交给领域服务。连接测试使用 15 秒超时，问答使用 60 秒超时。两者均走 `mk-llm` 的出站检查和 TLS。App 负责厂商配置、密钥保管和联网确认交互。

## 契约测试

两个执行器共用 JSON 用例。Kotlin/JVM 需要 JDK 17 和 Gradle 8.14.3。依次运行以下命令。

```sh
scripts/run-contract-rust.sh
scripts/run-contract-kotlin.sh
MK_CORE_VARIANT=real scripts/run-contract-rust.sh
MK_CORE_VARIANT=real scripts/run-contract-kotlin.sh
```

真实契约构建单独开启 `real-contract`，只允许调试构建。它通过下载端口提供校验过 SHA-256 的 stories260K GGUF，仍使用 PDFium、llama.cpp、SQLite 和 HTTP 客户端。首次运行会获取约 1.2 MB 的模型，也可从 `MK_EMBED_MODELS_DIR` 复用 `stories260k.gguf`。回环服务占用 `127.0.0.1:18080`，只处理合成对话。真实版只排除标有 `fake_only` 的用例。

取消用例先用第二个观察者确认已经收到增量，再取消原流，验证排队事件和唯一终态。真实版单独覆盖刚收到 `Started` 就取消的情形，此时检索可能尚未完成。

### PDF 坐标

正文框按 [样例 PDF](../crates/api/fixtures/pdf/README.md) 的最后两行对照。真实分块还包含页眉、页码与标题。旋转页的正文字形沿 PDF 的纵轴排列。

原生 PDFium chromium/8193 和生成参考文件的 pypdfium2 5.3.0 对字形底边的计算有差异。独立调用 `FPDFText_GetLooseCharBox` 测得正文高度通常为 15.936 点，第 3、8 页首行分别为 16.720 和 18.000 点，页号从 0 开始。测试检查原生字形框的并集和归一化显示框，允许 0.01 点及 0.0001 的舍入误差。对原始 Fake 夹具的最大差为 2.080002 点和 0.008254。使用真实正文框在 PDFKit 上提取的十段文字与样例一致。

## Apple 本地产物

用 Xcode 27.1 和仓库锁定的 Rust 工具链，在 macOS 上运行以下命令。构建脚本分别核对 iPhone 和模拟器的链接体积及调试符号 UUID。

```sh
scripts/build-ios-release.sh 0.3.0 dist/real-0.3.0 real
(cd dist/real-0.3.0 && shasum -a 256 -c MKCore.xcframework.zip.sha256)
unzip -oq dist/real-0.3.0/MKCore.xcframework.zip -d dist
```

解压后，SwiftPM 可选本地 `MKCore` product。Fake 使用 `MKCoreFake`。两者共享 Swift 模块 `MKCore` 与 C 声明模块 `mkcoreFFI`。本地构建不产生远端标签或公开下载地址。
