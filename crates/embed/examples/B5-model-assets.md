# B5 模型转换、验证与托管准备

两款模型的分块预算均通过。本文保留初轮转换、73 输入结果和目录数据。[两层一致性复验](B5-pdf-validation.md)记录现行门槛、PDF 风格语料和各后端结果。发布与启用等待该门槛的正式验收。

## 复现 E5 Q8_0

使用 CPython 3.12.12 与 [转换环境锁定清单](requirements-b5-conversion.txt)。在 macOS 27.0.1、Apple M4、16 GiB 上，用两个独立虚拟环境和输入目录各转换一次，`cmp` 逐字节相同。转换约 5–11 秒，最大 RSS 约 1.2 GB。已实测的复现范围是这台机器及下列固定工具版本。

```sh
set -eu
examples="$PWD/crates/embed/examples"
work="$(mktemp -d)"
llama_sha=58bd04a058809625c626f84ca2b0158481fa8006
e5_sha=614241f622f53c4eeff9890bdc4f31cfecc418b3
e5_url="https://huggingface.co/intfloat/multilingual-e5-small/resolve/$e5_sha"

curl -qfLsS "https://codeload.github.com/ggml-org/llama.cpp/tar.gz/$llama_sha" -o "$work/llama.tar.gz"
printf '%s  %s\n' ebab783358365de81bab7883420a4c514745cbba1b7a9386ba51d8241f1f9983 \
  "$work/llama.tar.gz" | shasum -a 256 -c
mkdir -p "$work/llama" "$work/e5/1_Pooling"
tar -xzf "$work/llama.tar.gz" -C "$work/llama" --strip-components 1
for file in config.json model.safetensors tokenizer.json tokenizer_config.json special_tokens_map.json \
  modules.json 1_Pooling/config.json README.md; do
  curl -qfLsS "$e5_url/$file" -o "$work/e5/$file"
done

uv venv --python 3.12.12 "$work/convert-venv"
uv pip sync --python "$work/convert-venv/bin/python" "$examples/requirements-b5-conversion.txt"
gguf="$work/multilingual-e5-small-Q8_0.gguf"
HF_HUB_OFFLINE=1 PYTHONPATH="$work/llama:$work/llama/gguf-py" \
  "$work/convert-venv/bin/python" "$examples/convert_e5.py" "$work/e5" "$gguf"
printf '%s  %s\n' 613d25eb9e37f15dcac006d3172dbce1b66b05e784fd96d5ef3c28417db84159 \
  "$gguf" | shasum -a 256 -c
wc -c < "$gguf"
```

原版 b12925 转换器按 `BertModel` 选择 WordPiece 导出路径，然后因无法识别 E5 的 Unigram 分词器而报 `NotImplementedError`。`convert_e5.py` 沿用 b12925 的 BERT 张量转换、绝对位置和 Q8_0 量化，补充词表导出。它保留 Transformers 词表 ID、分数、预编译字符映射、BOS/EOS 及官方 mean pooling 配置，直接从官方 safetensors 量化。b12925 的 UGM 空白合并还会去掉首尾空白。 [E5 固定源版本](https://huggingface.co/intfloat/multilingual-e5-small/tree/614241f622f53c4eeff9890bdc4f31cfecc418b3) · [llama.cpp b12925 固定源版本](https://github.com/ggml-org/llama.cpp/commit/58bd04a058809625c626f84ca2b0158481fa8006)

## 复验两款模型

验证使用 #11 的 [`0fda6989d10f30032517d0a07797a012014b57c5`](https://github.com/CHEN010615/mk-core/tree/0fda6989d10f30032517d0a07797a012014b57c5) 快照。`generate_reference.py` 生成 52 条原语料的 FP32 向量，`verify_b5.py` 复用其前缀、池化和向量生成函数，添加 13 条边界和语言样本及 4 条合规预算样本。每款模型另用 4 个超长或精确边界样本逐项比较 ID，合计 73 个正文，分别比较纯正文、文档前缀和查询前缀。ID 比较保留完整超长序列。超出正文限制的样本没有向量，实际拒绝语义由 Rust 例程验证。

在上述临时目录中编译 b12925 CPU 共享库与分词探针。探针按 `mk-embed` 的参数调用 `llama_tokenize`，正文不加特殊 token，文档与查询添加模型的特殊 token，两种调用都使用 `parse_special=false`。在 macOS 上执行以下命令。

```sh
cmake -S "$work/llama" -B "$work/build" -G Ninja -DCMAKE_BUILD_TYPE=Release \
  -DBUILD_SHARED_LIBS=ON -DGGML_METAL=OFF -DGGML_NATIVE=OFF \
  -DLLAMA_BUILD_COMMON=OFF -DLLAMA_BUILD_TOOLS=OFF -DLLAMA_BUILD_APP=OFF \
  -DLLAMA_BUILD_TESTS=OFF -DLLAMA_BUILD_SERVER=OFF -DLLAMA_BUILD_EXAMPLES=OFF
cmake --build "$work/build" --target llama --parallel 4
bin="$work/build/bin"
xcrun clang++ -std=c++17 -O2 -I"$work/llama/include" -I"$work/llama/ggml/include" \
  -L"$bin" -Wl,-rpath,"$bin" "$examples/b5_tokenize.cpp" -lllama -o "$work/b5-tokenize"

mkdir -p "$work/reference-tree" "$work/qwen"
git fetch origin 0fda6989d10f30032517d0a07797a012014b57c5
git archive 0fda6989d10f30032517d0a07797a012014b57c5 | tar -xf - -C "$work/reference-tree"
ref="$work/reference-tree/crates/embed/examples/generate_reference.py"
qwen_source=https://huggingface.co/Qwen/Qwen3-Embedding-0.6B/resolve/97b0c614be4d77ee51c0cef4e5f07c00f9eb65b3
for file in config.json model.safetensors tokenizer.json tokenizer_config.json; do
  curl -qfLsS "$qwen_source/$file" -o "$work/qwen/$file"
done
qwen_gguf="$work/Qwen3-Embedding-0.6B-Q8_0.gguf"
curl -qfLsS 'https://huggingface.co/Qwen/Qwen3-Embedding-0.6B-GGUF/resolve/370f27d7550e0def9b39c1f16d3fbaa13aa67728/Qwen3-Embedding-0.6B-Q8_0.gguf' \
  -o "$qwen_gguf"
printf '%s  %s\n' 06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439 \
  "$qwen_gguf" | shasum -a 256 -c
wc -c < "$qwen_gguf"

uv venv --python 3.12.12 "$work/reference-venv"
ref_python="$work/reference-venv/bin/python"
uv pip install --python "$ref_python" torch==2.9.1 transformers==4.57.6 tokenizers==0.22.2 \
  numpy==2.5.5 safetensors==0.8.0 huggingface-hub==0.36.2
export HF_HUB_OFFLINE=1 PYTHONDONTWRITEBYTECODE=1
"$ref_python" "$ref" e5 "$work/e5-base.json" --local-model "$work/e5"
"$ref_python" "$ref" qwen "$work/qwen-base.json" --local-model "$work/qwen"
```

以下两条命令分别运行。只要有 token ID 差异，`verify_b5.py` 在写完本地向量夹具后以状态 1 退出，输出包含首个不同的 ID 或序列长度。夹具包含完整 FP32 数组，保存于临时目录。

```sh
"$ref_python" "$examples/verify_b5.py" e5 "$work/e5" "$gguf" \
  "$work/b5-tokenize" "$ref" "$work/e5-base.json" "$work/e5-b5.json"
"$ref_python" "$examples/verify_b5.py" qwen "$work/qwen" "$qwen_gguf" \
  "$work/b5-tokenize" "$ref" "$work/qwen-base.json" "$work/qwen-b5.json"
```

仅在快照内替换 E5 候选的 SHA-256，保留 #11 的 profile、余弦阈值与边界断言。实测额外打印两种用途的最小值和失败行号。用本地文件路径运行，两个哈希均由参考例程复核。按 #11 README 安装 CMake、Ninja 和 libclang。

```sh
source_file="$work/reference-tree/crates/embed/examples/reference.rs"
sed 's/3a98dd889ee152d923991c60df2fad21e39f7441a5ee302a0a050d5137993b60/613d25eb9e37f15dcac006d3172dbce1b66b05e784fd96d5ef3c28417db84159/' \
  "$source_file" > "$(dirname "$source_file")/reference_b5.rs"
cd "$work/reference-tree"
export LIBCLANG_PATH="$(dirname "$(xcrun --find clang)")/../lib"
export MK_EMBED_LLAMA_ARCHIVE="$work/llama.tar.gz"
cargo build --locked --release -p mk-embed --example reference_b5
target/release/examples/reference_b5 e5 "$gguf" "$work/e5-b5.json"
target/release/examples/reference_b5 qwen "$qwen_gguf" "$work/qwen-b5.json"
```

复验 macOS Metal 时，给上面的 `cargo build` 增加 `--features metal` 后重新运行这两个例程。#11 的构建脚本应用固定的主机传输补丁，Metal 按单条输入推理。

## 初轮历史结果

实测为 Apple M4 CPU，Transformers 和 `mk-embed` 均使用 4 线程。Rust 例程的文档批上限为 16，按实际上下文再分批。按初轮全测试集逐向量门槛，两款模型均未通过。现行分层判定、原样基线和统一预处理复验状态见 [B5 两层一致性复验](B5-pdf-validation.md)。

| 模型 | 完整 ID 序列 | 文档最小余弦 | 查询最小余弦 | 低于 0.999 | 正文边界 |
| --- | ---: | ---: | ---: | ---: | --- |
| multilingual-e5-small | 205 / 219 | 0.953880255 | 0.954561285 | 10 / 138 | 文档与查询接受 500，拒绝 501 |
| Qwen3-Embedding-0.6B | 216 / 219 | 0.752780218 | 0.688859149 | 13 / 138 | 文档与查询接受 8160，拒绝 8161 |

| Apple M4 Metal | 文档最小余弦 | 查询最小余弦 | 低于 0.999 |
| --- | ---: | ---: | ---: |
| multilingual-e5-small | 0.953800024 | 0.954710951 | 10 / 138 |
| Qwen3-Embedding-0.6B | 0.753943770 | 0.686612385 | 4 / 138 |

Metal 也通过两款模型的接受/拒绝边界。Qwen Metal 的 4 个失败来自组合附加符号和空字符串的文档和查询路径。

- E5 的组合附加符号样本在正文、文档、查询中均有 ID 差异。`"a "` 的正文 HF 得到 `[10, 6]`、GGUF 得到 `[10]`。纯空白的 HF 正文得到 `[6]`、GGUF 得到 `[]`。空串正文一致，带前缀的 HF 序列在 EOS 前保留空格 token `6`，GGUF 丢弃它。关闭 UGM 空白合并的对照仍有 12 个 ID 差异，其中 `"a  b"` 开始分歧。原 B3b 52 条语料通过（最小值 0.999790678），扩展样本中的组合附加符号、空字符串、两种纯空白和尾随空格共产生 10 个余弦失败。
- Qwen 的三处 ID 差异均来自组合附加符号样本，HF 源 tokenizer 使用 NFC，b12925 的 qwen2 BPE 分支直接切分原文。例如 `e\u0301` 开头的正文首个 ID 为 HF `963`、GGUF `68`。原 B3b 52 条语料在本轮 CPU 上也有一处文档低于阈值（零起算行 6，0.998953280）。扩展集的最低值出现在组合附加符号的查询，其他低于阈值的样本包含 token ID 一致的输入。

## 分块预算

使用 B3e 的 XCDA 完整枚举和 `unicode-normalization =0.1.26`（UCD 18.0.0），对最终 E5 GGUF 重新逐条验证 `rhs.chars().count() <= Σ NFKD(lhs_scalar).count()`。224,711 条映射的最大输入长度为 4 标量，低估 0 条，字符映射与源 HF tokenizer 字节完全一致，SHA-256 为 `0942789e0111452f1cc446f70036e26d24458c3c7858c53cc12ca4d87531279b`。运行时 `BYTE` 与 `USER_DEFINED` 均为 0。每个 Unigram token 消耗至少 1 个规范化标量，dummy `▁` 最多增加 1 个标量。正文上界 `499 + 1 = 500`，最长前缀与两个特殊 token 加入后上界 `499 + 9 + 1 + 2 = 511`，低于 512。

Qwen 的官方 GGUF 词表覆盖 256 个 byte alphabet 符号，151,387 条合并结果全有对应 token。b12925 的 qwen2 byte BPE 每个正文 token 至少消耗一个原 UTF-8 字节，480 标量最多 1,920 字节。查询前缀为 91 ASCII 字节，加 EOS 的保守上界为 2,012 token，低于实测 profile 的 8,192（GGUF 元数据为 32,768）。

| 样本 | 标量 / NFKD / UTF-8 字节 | E5 正文 / 文档 / 查询 | Qwen 正文 / 文档 / 查询 |
| --- | ---: | ---: | ---: |
| 480 个 `甲` | 480 / 480 / 1440 | 481 / 485 / 486 | 480 / 481 / 500 |
| 480 个 `𰻞` | 480 / 480 / 1920 | 2 / 6 / 7 | 1920 / 1921 / 1940 |
| `ﷺﬁﬁ` + 477 个 `甲` | 480 / 499 / 1440 | 483 / 487 / 488 | 480 / 481 / 500 |
| 27 个 `ﷺ` + `abcdef ghijkl` | 40 / 499 / 94 | 114 / 118 / 119 | 30 / 31 / 50 |
| 480 个 `ﷺ`，超预算对照 | 480 / 8640 / 1440 | 1920 / 1924 / 1925 | 480 / 481 / 500 |

实际接受样本的正文、文档和查询序列长度为 E5 `500 / 504 / 505`、Qwen `8160 / 8161 / 8179`。超上下文对照保留完整 ID，正文实际分别是 576 和 8,256 token。分块上限保持 480/499。

## 目录数据

| 字段 | Qwen3-Embedding-0.6B |
| --- | --- |
| 模型 ID | `qwen3-embedding-0.6b` |
| 下载顺序 | 仅 [官方 Q8_0 固定地址](https://huggingface.co/Qwen/Qwen3-Embedding-0.6B-GGUF/resolve/370f27d7550e0def9b39c1f16d3fbaa13aa67728/Qwen3-Embedding-0.6B-Q8_0.gguf) |
| SHA-256 | `06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439` |
| 字节数 | `639150592`，本轮匿名下载并核对 |
| `dimensions` / 正文 `max_tokens` | `1024` / `8160` |
| 文档前缀 | `""` |
| 查询前缀 | `"Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery:"`（末尾无空格，`\n` 为真实换行） |
| 池化与量化 | `LastToken`、L2 归一化、`Q8_0` |
| 语言 / 默认 / 许可证 | 多语种，官方说明 100+ 种 / 是 / Apache-2.0 |
| 已知边缘偏差 | 统一 NFC 和去首尾空白后，组合附加符号及 U+0344 扩张对照的完整 ID 与 HF 一致，规整后为空的正文由两个推理入口拒绝。部分边缘余弦仍低于 0.999。参见[规整后的完整 ID 和实测余弦](B5-edge-cases.md#82-统一预处理)，[原样对照](B5-edge-cases.md#qwen3-embedding-06b-基线)保留。 |
| 权重精度对照 | 同版本官方 F16 用于[原样精度诊断](B5-qwen-precision.md)。目录下载保留上方 Q8_0 固定版本。 |

| 字段 | multilingual-e5-small |
| --- | --- |
| 模型 ID | `multilingual-e5-small` |
| 下载顺序 | 待用户确认。候选为 mk-core GitHub Release 的单一匿名附件 |
| SHA-256 | `613d25eb9e37f15dcac006d3172dbce1b66b05e784fd96d5ef3c28417db84159` |
| 字节数 | `132441760` |
| `dimensions` / 正文 `max_tokens` | `384` / `500` |
| 文档 / 查询前缀 | `"passage: "` / `"query: "`（均含末尾空格） |
| 池化与量化 | `Mean`、L2 归一化、`Q8_0` |
| 语言 / 默认 / 许可证 | 多语种，模型卡说明 100 种 / 否 / MIT |

## 发布准备

准备可以并排交付的 GGUF、`SHA256SUMS`、`LICENSE`、`NOTICE` 和 `MODEL.md`。E5 应随文件保留原始 MIT 许可及版权声明，将[模型说明](B5-e5-MODEL.md)复制为交付目录的 `MODEL.md`，其中记录源版本、转换、验收和已知边缘偏差。 [固定 E5 模型卡](https://huggingface.co/intfloat/multilingual-e5-small/resolve/614241f622f53c4eeff9890bdc4f31cfecc418b3/README.md) · [Microsoft UniLM MIT 许可原文](https://github.com/microsoft/unilm/blob/0e31c7c09737df491e7ff74ded19614b884c52b4/LICENSE)

一致性通过且用户选定 GitHub 托管时，由编排者按最终字节生成清单，在 `CHEN010615/mk-core` 创建单独的模型资产草稿 Release（建议标签 `models-multilingual-e5-small-1`），附上上述五个文件，核对后由用户发布。模型标签用 `models-` 前缀以区别 `v*` core 发布。E5 的最终下载地址以已发布附件为准。匿名核验使用 `curl -qfLsS "$e5_asset_url" -o multilingual-e5-small-Q8_0.gguf`、`shasum -a 256 -c SHA256SUMS` 及 `wc -c < multilingual-e5-small-Q8_0.gguf`，并与该资产最终目录值逐项核对。
