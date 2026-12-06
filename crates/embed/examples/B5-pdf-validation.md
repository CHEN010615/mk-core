# B5 两层一致性复验

正文结果以合入 #11 的 `461db51` 为基线。按架构 §11，PDF 风格的正常层要求在产品后端逐向量 ≥ 0.999，CPU 和其他后端同样记录。边缘层记录可观测偏差及影响。Qwen NFC 候选 `a99c1bc2d7910f51c4f2dc0565ea7cd77f0bee23` 使用同一语料、HF 向量、GGUF 与推理脚本，独立于正式合入 `main` 后的复验。

## 固定语料

采用《三國志演義》和 C. H. Brewitt-Taylor 的公开英译，两份都是 Project Gutenberg 固定字节输入。脚本核验 SHA-256，并去掉书前说明和书后许可。中英文各分 100 个等间距采样位置。偶数位置分别组成中、英文样本，奇数位置取两个短段落排成混排样本。同一著作的混排并排段落独立取样，无平行对齐假设。样本模拟 PDF 提取形状，字词来自公开正文。 [中文 #23950](https://www.gutenberg.org/ebooks/23950) · [英文 #77416](https://www.gutenberg.org/ebooks/77416)

`b5_pdf_corpus.py` 对实测 150 个切片添加 38/67 列断行、行内空格、行尾空格和英文断词连字符。每组 50 条，有效长度 336–464 标量，均符合 480 标量和 499 NFKD 展开预算。21 条包含英文跨行断词，100 条含全角标点。尾部形状为无尾部空白 39、空格 39、LF 36、空格与 LF 36。E5 的 111 个尾部空白样本各搭配一条仅去掉尾部的对照。

旧 73 输入单独列为 52 条一般参考文本和 21 条边缘或预算控制。旧一般组用于保留原 B3b 对照，其中有超出 300–480 标量范围的输入。两组都单列，150 条 PDF 风格样本用于正常层门槛。超出正文额度的输入仍比较完整 token ID，两个推理入口须实际返回 `InvalidArgument`。恰好达到额度的输入实际推理并比较向量。

## 复现

在 [初轮 B5 手册](B5-model-assets.md) 的 `$work` 中准备固定的 HF/GGUF 文件、C++ 词表探针及 `e5-b5.json` 和 `qwen-b5.json`。复用 CPython 3.12.12、PyTorch 2.9.1、Transformers 4.57.6、b12925 及两套固定模型。HF 只在 CPU 生成参考，4 线程、batch 4，超过 512 token 的样本单条运行。旧 69 条已生成的 HF 向量直接复用。

```sh
mkdir -p "$work/sources"
for book in 23950 77416; do
  curl -qfLsS "https://www.gutenberg.org/cache/epub/$book/pg$book.txt" -o "$work/sources/$book.txt"
done
"$ref_python" "$examples/b5_pdf_corpus.py" "$work/sources" "$work/pdf-corpus.json"
printf '%s  %s\n' aac9c1d432c2ebe6cbb0410549791fbd3e9fffff52f7146d5b27e3845d13347d \
  "$work/pdf-corpus.json" | shasum -a 256 -c

"$ref_python" "$examples/b5_pdf_reference.py" e5 "$work/e5" "$gguf" \
  "$work/b5-tokenize" "$work/pdf-corpus.json" "$work/e5-b5.json" "$work/e5-reference.json"
"$ref_python" "$examples/b5_pdf_reference.py" qwen "$work/qwen" "$qwen_gguf" \
  "$work/b5-tokenize" "$work/pdf-corpus.json" "$work/qwen-b5.json" "$work/qwen-reference.json"
```

在指定生产源码的检出或快照中，把 `b5_pdf_embed.rs` 放入 `crates/embed/examples/`。使用生产 `Embedder` 的文件、正文计数、批量文档和单条查询入口。CPU/macOS Metal 共用 4 个线程配置和 16 条文档批上限，Metal 实现以单条提交。便于比较延迟，按语料组分别提交文档批。使用不同 `CARGO_TARGET_DIR` 保留各后端可执行文件。

```sh
# macOS CPU；macOS Metal 另用 --features metal 并选独立 target 路径。
cargo build --locked --release -p mk-embed --example b5_pdf_embed
target/release/examples/b5_pdf_embed "$gguf" "$work/e5-reference.json" "$work/e5-cpu.json"
"$ref_python" "$examples/b5_pdf_report.py" "$work/e5-reference.json" \
  "$work/e5-cpu.json" "$work/e5-cpu-report.json"

# iOS Simulator Metal，模拟器 ID 来自 xcrun simctl list devices booted。
IPHONEOS_DEPLOYMENT_TARGET=27.0 cargo build --locked --release -p mk-embed \
  --target aarch64-apple-ios-sim --features metal --example b5_pdf_embed
xcrun simctl spawn "$sim" target/aarch64-apple-ios-sim/release/examples/b5_pdf_embed \
  "$gguf" "$work/e5-reference.json" "$work/e5-ios-sim.json"
```

Qwen 换用 Qwen 的文件和参考夹具即可。候选的实际向量仍将未处理正文交给 Rust。候选的完整 ID 用 `b5_pdf_report.py ... --nfc-probe "$work/b5-tokenize" "$qwen_gguf"` 记录，从同一 b12925 词表探针得到 NFC 正文加固定前缀的 ID，每条正文长度与真实 Rust `count_tokens` 核对。HF 始终使用原文。所有源书、语料、向量和完整 ID 记录留在本机 scratch。

对每个模型、后端和输入模式单独统计余弦。P5 用线性插值，门槛计数以未四舍五入的值逐向量计算，另记去重输入数。分词比例的分母分别为正文、文档和查询的输入数，统计不依赖向量是否允许计算。CPU 与 Metal 调用同一词表，报告脚本每次核对 Rust 的正文 token 数。

## NFC 候选的分块预算

原始正文最多 480 标量，UTF-8 至多 1,920 字节。NFC 可能扩张单个标量，例如 U+0344 变成 U+0308、U+0301。NFC 前后的 NFKD 规范分解相同，现有逐标量 NFKD 成本 499 仍给出归一化后最多 499 标量。因此归一化正文按 UTF-8 保守界为 1,996 字节和 1,996 个 byte BPE token，低于正文额度 8,160。加入 91 字节查询前缀和 EOS 后保守界为 2,088，低于 8,192 上下文。用 `U+0344 × 249 + 甲` 复验扩张，正文从 250 标量、501 字节变为 499 标量、999 字节。[Unicode 规范化附录](https://www.unicode.org/reports/tr15/tr15-58.html)

## E5 尾随空白的配对测量

111 个含尾随空白的样本去掉后缀后，GGUF 的正文、文档和查询 ID 三者分别完全相同，HF 的文档与查询各少一个 EOS 前的 `6`（`▁`）。其余 39 个无尾随空白的实际正文三种模式均逐 ID 一致。

| 尾部 | 配对样本 | HF 自身含 / 不含尾部的余弦均值 | 最小 | P5 | 低于 0.999 的向量对 |
| --- | ---: | ---: | ---: | ---: | ---: | ---: |
| 空格 | 39 | 0.995905539 | 0.968649071 | 0.981529471 | 25 / 78 |
| LF | 36 | 0.995612680 | 0.975647914 | 0.979483147 | 24 / 72 |
| 空格 + LF | 36 | 0.995630654 | 0.970739024 | 0.980030771 | 22 / 72 |

macOS Metal 和 iOS 27.1 Simulator Metal 的原样正常层均有 71/300 个向量低于 0.999，对应同一批 36/150 个英文输入。按尾随形状分别是空格 25/78、LF 24/72、空格加 LF 22/72。两个后端的去尾部对照均为 0/222 失败，最低余弦分别是 0.999926625 和 0.999824763。GPU 上 GGUF 两边的配对向量一致。当前真实形状下，一个尾随空白 token 的差异足以让 E5 未过样本门槛。

在相同 `461db51` 的 iOS Simulator 快照中单独启用 llama.cpp 原有日志。E5 日志列出 `MTL0 (Apple iOS simulator GPU)`、`offloaded 13/13 layers to GPU` 和 `MTL0_Private` 计算缓冲区，证明实际 Metal offload。正式产物仍使用仓库原有日志设置。模拟器使用本机 Apple M4，实体 iPhone GPU 的结果仍待实测。
