# SQLite int8 向量检索评估

[来源清单](sources.json)固定两部 Project Gutenberg 公版文本、两个官方 Transformers 快照和第三方 E5 GGUF 候选。下载后校验文本与权重的 SHA-256。把原文、权重和输出目录放在仓库外。

## 生成官方模型向量

在仓库根目录运行以下命令。实测使用 Python 3.12.12、PyTorch 2.9.1、Transformers 4.57.6、NumPy 2.5.5 和 huggingface-hub 0.36.2。

```sh
scratch="$(mktemp -d)"
script=crates/index/examples/quant_overlap/generate.py
python "$script" prepare "$scratch/cache" "$scratch/dataset"
python "$script" embed qwen "$scratch/dataset" "$scratch/qwen" --device mps --batch-size 8
python "$script" embed e5 "$scratch/dataset" "$scratch/e5" --device mps --batch-size 32
cargo run --locked --release -p mk-index --example quant_overlap -- "$scratch/qwen"
cargo run --locked --release -p mk-index --example quant_overlap -- "$scratch/e5"
```

`--device cpu` 可在 CPU 上推理。`--local-model` 接受清单中固定版本的本地快照。Qwen 权重文件保存为 BF16，加载时转换为 FP32。E5 权重文件保存为 FP32。两者推理和归一化输出均为 FP32，前缀与池化规则沿用 [#11 的参考生成脚本](https://github.com/CHEN010615/mk-core/blob/0fda6989d10f30032517d0a07797a012014b57c5/crates/embed/examples/generate_reference.py)。

清理 Gutenberg 书首尾标记并把连续空白替换为一个空格。每种语言从开头取 2,500 个连续不重叠的分块，每块 350 个 Unicode 标量。每种语言从分块内部连续句末标点之间、长度至少 16 个标量的句子候选中等距取 75 条，另加脚本中固定的 25 条短查询。各模型使用完全相同的 5,000 个分块、200 条查询和行顺序。按 token 数分桶，MPS 将批内长度补齐至 32 的倍数以限制编译形状数。推理保留每条输入的完整 token 序列，写回矩阵时恢复原行序。

## 生成第三方 E5 候选向量

使用 [#11 中固定的 CPU 适配器](https://github.com/CHEN010615/mk-core/tree/0fda6989d10f30032517d0a07797a012014b57c5/crates/embed)及其 llama.cpp b12925 原生构建工具链。这里的 Cargo 项目建立在临时目录。它直接使用该快照的 `Embedder`，输出归一化 f32，与候选 GGUF 文件的 Q8_0 权重编码分别记录。

```sh
git fetch origin refs/pull/11/head
git worktree add --detach "$scratch/embed-adapter" 0fda6989d10f30032517d0a07797a012014b57c5
mkdir -p "$scratch/driver/src"
cp crates/index/examples/quant_overlap/e5_gguf.rs "$scratch/driver/src/main.rs"
printf '%s\n' '[package]' 'name = "e5-gguf-driver"' 'version = "0.0.0"' 'edition = "2021"' \
  '[dependencies]' \
  "mk-embed = { path = \"$scratch/embed-adapter/crates/embed\" }" \
  "mk-ports = { path = \"$scratch/embed-adapter/crates/ports\" }" > "$scratch/driver/Cargo.toml"
cp "$scratch/embed-adapter/Cargo.lock" "$scratch/driver/Cargo.lock"
curl -fL https://huggingface.co/janusz-bit/multilingual-e5-small-gguf/resolve/57c0a8f1481a66ca991375e4f87311c9e4bd0cc5/multilingual-e5-small-q8_0.gguf \
  -o "$scratch/e5-q8.gguf"
printf '%s  %s\n' 3a98dd889ee152d923991c60df2fad21e39f7441a5ee302a0a050d5137993b60 "$scratch/e5-q8.gguf" | shasum -a 256 -c
cargo run --release --manifest-path "$scratch/driver/Cargo.toml" -- \
  "$scratch/e5-q8.gguf" "$scratch/dataset" "$scratch/e5-gguf"
python "$script" record-gguf "$scratch/dataset" "$scratch/e5-gguf" "$scratch/e5-q8.gguf"
cargo run --locked --release -p mk-index --example quant_overlap -- "$scratch/e5-gguf"
```

## 文件格式与判定

- `corpus.tsv` 每行是语言和分块文本，中文在前。 `queries.tsv` 每行是语言、`sentence` 或 `short`、查询文本。
- `corpus.f32le` 和 `queries.f32le` 按对应 TSV 行序写入，无文件头，值为 little-endian f32。程序核对维度、行数、字节数和 L2 范数。
- `manifest.tsv` 是一行 11 列，依次为 `v1`、模型 ID、权重 SHA-256、维度、正文 token 上限、池化、权重格式、分块行数、查询行数、文档前缀、查询前缀。前缀的换行编码为字面量 `\n`。

评估把两本书各作为一个文档，从公开的 `put_chunks` 和 `put_vectors` 写入临时 SQLite 索引，用 `search_vector` 在两本书中取 top-10。基准按同一输入矩阵全量计算 f32 内积。两边按分数降序，分数相同时以先插入的块优先。第 10 名以外的同分块不计作额外命中，重复内容也保留各自的块 ID。

每条查询的重合率为两个 top-10 共有块的个数除以 10。P5 用最近秩，即升序后的第 `ceil(0.05 × 查询数)` 项。报告总体和各分组的均值、最小值与 P5，验收线为平均重合率 ≥95%。
