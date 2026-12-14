# mk-embed

Implements the embedding ports with llama.cpp b12925. Cargo builds static archives with CMake and Ninja and generates private FFI from the same headers with bindgen 0.73.2. Install CMake, Ninja, libclang, curl and tar before building. The build verifies the SHA-256 of the pinned public archive before extraction. An offline build can provide that same archive via the absolute path `MK_EMBED_LLAMA_ARCHIVE`.

```sh
cargo test --locked -p mk-embed
cargo clippy --locked -p mk-embed --all-targets -- -D warnings
```

The tests use the fixed MiniLM and TinyStories fixtures. They download the files on a cold cache and verify both checksums before loading. Set `MK_EMBED_MODELS_DIR` to an absolute path to reuse the files `minilm-q8.gguf` and `stories260k.gguf`.

For every model, `mk-embed` normalizes the body to NFC, then trims leading and trailing `char::is_whitespace` characters. Token counting, budget checks, and document and query embedding use that same body. Embedding appends it to the verbatim prefix. An empty prepared body counts as zero tokens and returns `InvalidArgument` when embedded. Changing this rule changes stored vectors. Versioning is tracked in the integration repo proposal `2026-12-07-embedding-preprocessing-version`.

NFC can expand individual characters such as U+0344. The chunker's 499-scalar NFKD budget still bounds the NFC body because `NFKD(NFC(text)) == NFKD(text)` and compatibility decomposition emits at least one scalar per input scalar. This bounds the Qwen body to 499 NFC scalars and 1,996 UTF-8 bytes, below its 8,160 body-token budget for byte-level BPE. [Unicode normalization](https://www.unicode.org/reports/tr15/)

On iOS, build both targets with Xcode, libclang and the `metal` feature. The final consumer must link libc++, Foundation, Metal and MetalKit. The shader source is in the static archive.

After verifying the b12925 archive, Metal builds apply `llama-metal.patch` with the system `patch` command. It stages transfers through Metal-owned buffers for sub-page host regions. It also exposes the Metal abort callback to llama.cpp. For last-token embeddings, the default Metal encoder submits about 48 graph nodes at a time, keeping fused operations together. During encoding it checks cancellation after each operation and can discard the uncommitted buffer, including during first-use pipeline setup. After submission it waits for the group to finish before checking cancellation and submitting more work. This bounds the work already queued on the GPU without changing token batches or pooling. Mean pooling and CPU builds keep their existing submission behavior.

Run `cargo test --locked -p mk-embed --features metal` on an Apple Silicon Mac. On iPhone, time cancellation from `cancel_job` to the terminal job event while Qwen is computing. Vary the delay after entering `embed_documents` (80, 140, 200 and 260 ms) and check every sample against the 100 ms limit. Check throughput and per-vector cosine similarity again when changing the graph group size.

```sh
export IPHONEOS_DEPLOYMENT_TARGET=27.0
export LIBCLANG_PATH="$(dirname "$(xcrun --find clang)")/../lib"
cargo build --locked -p mk-embed --release --target aarch64-apple-ios --features metal
cargo build --locked -p mk-embed --release --target aarch64-apple-ios-sim --features metal
```

For Android, set `ANDROID_NDK_HOME` to the NDK r28c directory and use cargo-ndk 4.1.2 with API 34 and default CPU features.

```sh
cargo ndk --platform 34 -t arm64-v8a -t x86_64 build --locked -p mk-embed --release
```

## Catalog candidate verification

The manual workflow uses Python 3.12, PyTorch 2.9.1 and Transformers 4.57.6. It writes the reference JSON to a temporary directory and checks both document and query outputs at cosine ≥ 0.999. The E5 candidate is a public conversion. B5 supplies the project catalog file.

```sh
scratch="$(mktemp -d)"
python crates/embed/examples/generate_reference.py qwen "$scratch/reference.json"
cargo run --locked --release -p mk-embed --example reference -- \
  qwen "$scratch/qwen.gguf" "$scratch/reference.json"
```

Use `e5` in both commands to check the E5 candidate. With only the model and GGUF path, the Rust example checks canonical equivalents, surrounding whitespace, empty bodies, and the body token limit. Add `--features metal` before `--` to run on macOS Metal. A digest-verified existing GGUF can be used in either mode.
