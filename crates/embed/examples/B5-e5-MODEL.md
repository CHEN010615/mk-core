# multilingual-e5-small-Q8_0.gguf

The candidate passed the recorded non-product thresholds with shared preprocessing. Physical-iPhone acceptance at C1 and hosting approval are pending.

| Property | Value |
| --- | --- |
| Checkpoint | intfloat/multilingual-e5-small @ 614241f622f53c4eeff9890bdc4f31cfecc418b3 |
| Converter | llama.cpp b12925 @ 58bd04a058809625c626f84ca2b0158481fa8006 |
| Format | GGUF v3, Q8_0, little-endian |
| File size | 132441760 bytes |
| SHA-256 | 613d25eb9e37f15dcac006d3172dbce1b66b05e784fd96d5ef3c28417db84159 |
| Embedding dimensions | 384 |
| Verified application body-token limit | 500 of 512 context tokens |
| Pooling | Mean, followed by L2 normalization |
| Document prefix | `"passage: "` |
| Query prefix | `"query: "` |
| License | MIT with LICENSE and NOTICE alongside the file |
| Hosting | Pending user approval and model acceptance |

Convert with CPython 3.12.12 and the pinned dependency list at
`crates/embed/examples/requirements-b5-conversion.txt` in mk-core.

```sh
HF_HUB_OFFLINE=1 PYTHONPATH="$llama_source:$llama_source/gguf-py" \
  python crates/embed/examples/convert_e5.py "$checkpoint" multilingual-e5-small-Q8_0.gguf
shasum -a 256 -c SHA256SUMS
```

Two clean virtual environments on Apple M4 produced identical bytes. The final
GGUF passed the 480-scalar/499-NFKD budget and the 500/501-token port boundary.
CPU validation matched 205 of 219 full token ID sequences and 128 of 138 vectors
at cosine ≥ 0.999. The CPU cosine minima were 0.953880255 for documents and
0.954561285 for queries. The failing cases cover combining marks and whitespace
boundaries. See the B5 validation record for the input cases, exact commands and
comparison with the unquantized model.

## B5 shared-preprocessing validation

The `e710772c9ca03d79a2a0623a4b5484ef3c274de4` candidate and the FP32 reference both apply NFC and then trim leading and trailing Rust `char::is_whitespace` from the body, keeping prefixes as specified above. Across 150 fixed PDF-style chunks, all 450 complete body, document and query ID sequences match.

| Backend | Mean cosine | Minimum | P5 | Vectors below 0.999 |
| --- | ---: | ---: | ---: | ---: |
| macOS CPU | 0.999884544 | 0.999817203 | 0.999851150 | 0/300 |
| macOS Metal | 0.999944993 | 0.999926625 | 0.999934355 | 0/300 |
| iOS Simulator Metal | 0.999883677 | 0.999824763 | 0.999849472 | 0/300 |

The table below gives full body / document / query sequences. The cosine column gives document / query in CPU, macOS Metal and iOS Simulator Metal order. Each equivalence pair uses the first spelling's cosine.

| Input | Complete token ID sequences | Cosine | Product impact |
| --- | --- | --- | --- |
| Combining sample `"e\u0301 n\u0303 a\u0323\u0301 é"` | HF = GGUF `[393 6 9461 125576 4868 393] / [0 46692 12 393 6 9461 125576 4868 393 2] / [0 41 1294 12 393 6 9461 125576 4868 393 2]` | 0.999906669 / 0.999879469 <br> 0.999954215 / 0.999940807 <br> 0.999902933 / 0.999877696 | Shared NFC aligns the accented text across tokenizers. |
| `"e\u0301"` and `"é"` | HF = GGUF `[393] / [0 46692 12 393 2] / [0 41 1294 12 393 2]` | 0.999834640 / 0.999851363 <br> 0.999953883 / 0.999955330 <br> 0.999807973 / 0.999856979 | Equivalent spellings have identical IDs and query vectors. |
| `"a\u0301\u0323"` and `"a\u0323\u0301"` | HF = GGUF `[125576 4868] / [0 46692 12 125576 4868 2] / [0 41 1294 12 125576 4868 2]` | 0.999864655 / 0.999884989 <br> 0.999949148 / 0.999945895 <br> 0.999862177 / 0.999877665 | Equivalent spellings have identical IDs and query vectors. |
| `"a "` | HF = GGUF `[10] / [0 46692 12 10 2] / [0 41 1294 12 10 2]` | 0.999828179 / 0.999827938 <br> 0.999949829 / 0.999938356 <br> 0.999824004 / 0.999823577 | Leading and trailing whitespace is removed from the body. |
| `""`, `" \t\n\u3000 "` and `"   "` | Prefix audit, HF `[] / [0 46692 12 6 2] / [0 41 1294 12 6 2]` <br> GGUF `[] / [0 46692 12 2] / [0 41 1294 12 2]` | `InvalidArgument` on each backend | Both embedding calls reject a body that is empty after preprocessing. |

Both Metal backends produced element-wise identical document vectors for each pair of equivalent spellings. CPU single-document calls also matched exactly. The CPU document batch had maximum element differences of `7.45e-9` and `1.49e-8`, with pair cosines rounding to 1. Repeating the same spelling in each batch reproduced the same outputs.

## B5 raw PDF-style baseline

The raw normal-text baseline evaluated the same 150 fixed PDF-style chunks and
300 vectors per backend. E5 was below 0.999 on 71 vectors from 36 English chunks
on each of macOS CPU, macOS Metal and iOS Simulator Metal. The lowest scores
were 0.968507186, 0.968702011 and 0.968103422 respectively. All 222 matched
controls pass when the suffix space or line break is removed from both sides.
The chunker can preserve trailing whitespace. On the raw PDF baseline, the three
backends miss the observational targets of mean ≥ 0.999 and minimum ≥ 0.998.
The matched suffix-removal controls describe the trailing-whitespace effect.
Physical-iPhone Metal acceptance at C1 and hosting approval are pending.

## Known edge differences on the raw baseline

Token ID sequences appear in body / document / query order. Cosines appear in
CPU / macOS Metal / iOS Simulator Metal order, each as document / query.
The simulator offloaded all 13 model layers to Metal. Edge inputs are recorded
for product impact. The numeric acceptance criteria apply to normal text.

| Input | Complete token ID sequences | Cosine | Product impact |
| --- | --- | --- | --- |
| combining `"e\u0301 n\u0303 a\u0323\u0301 é"` | HF `[393 6 9461 125576 393] / [0 46692 12 393 6 9461 125576 393 2] / [0 41 1294 12 393 6 9461 125576 393 2]` <br> GGUF `[393 6 9461 125576 4868 393] / [0 46692 12 393 6 9461 125576 4868 393 2] / [0 41 1294 12 393 6 9461 125576 4868 393 2]` | 0.992578906 / 0.994661491 <br> 0.992458238 / 0.994614231 <br> 0.992390750 / 0.994637280 | Combining accents can change retrieval rankings. |
| empty `""` | HF `[] / [0 46692 12 6 2] / [0 41 1294 12 6 2]` <br> GGUF `[] / [0 46692 12 2] / [0 41 1294 12 2]` | 0.960316619 / 0.954561285 <br> 0.960463570 / 0.954710952 <br> 0.960945026 / 0.954914768 | The raw baseline produces a vector from the prefix alone. |
| whitespace `" \t\n\u3000 "` | HF `[6] / [0 46692 12 6 2] / [0 41 1294 12 6 2]` <br> GGUF `[] / [0 46692 12 2] / [0 41 1294 12 2]` | 0.960316619 / 0.954561285 <br> 0.960463570 / 0.954710952 <br> 0.960945026 / 0.954914768 | The raw baseline produces a prefix vector influenced by the whitespace-only input. |
| ascii-spaces `"   "` | HF `[6] / [0 46692 12 6 2] / [0 41 1294 12 6 2]` <br> GGUF `[] / [0 46692 12 2] / [0 41 1294 12 2]` | 0.960316619 / 0.954561285 <br> 0.960463570 / 0.954710952 <br> 0.960945026 / 0.954914768 | The raw baseline produces a prefix vector influenced by the whitespace-only input. |
| trailing-space `"a "` | HF `[10 6] / [0 46692 12 10 6 2] / [0 41 1294 12 10 6 2]` <br> GGUF `[10] / [0 46692 12 10 2] / [0 41 1294 12 10 2]` | 0.953880255 / 0.968124925 <br> 0.953800025 / 0.968121362 <br> 0.954611848 / 0.967849558 | PDF chunks can retain a trailing space and change the reference vector. |

An isolated tokenizer probe also found that NFC changes the fixed E5 GGUF
for `a\u0301\u0323` from body `[392 7035]` to `[125576 4868]`. The full
prefixed sequences change at the same positions. The probe ran without model
inference. The shared-preprocessing results above show the matching HF IDs and measured cosines.

For other edges and exact reproduction commands, see the
[B5 validation in the draft pull request](https://github.com/CHEN010615/mk-core/pull/19).
