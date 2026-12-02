#!/usr/bin/env bash
set -euo pipefail

abi=$1
root=$(cd -- "$(dirname -- "$0")/../../../.." && pwd)
work=$(mktemp -d)
trap 'rm -rf "$work"' EXIT
mkdir "$work/src"
cp "$root/crates/pdf/tests/android/probe.rs" "$work/src/lib.rs"
cp "$root/crates/pdf/tests/fixtures/text.pdf" "$work/src/"
cp "$root/Cargo.lock" "$root/rust-toolchain.toml" "$work/"
cat > "$work/Cargo.toml" <<EOF
[package]
name = "pdf-size-probe"
version = "0.1.0"
edition = "2021"

[lib]
crate-type = ["cdylib"]

[features]
real-pdf = ["dep:mk-pdf"]

[dependencies]
mk-ports = { path = "$root/crates/ports", features = ["testing"] }
mk-pdf = { path = "$root/crates/pdf", optional = true }

[profile.release]
opt-level = "s"
lto = true
codegen-units = 1
strip = "debuginfo"
EOF

export CARGO_TARGET_DIR="$work/target"
cd "$work"
# Add the temporary probe package while preserving the workspace's locked dependencies.
cargo update --workspace --offline
cargo ndk --platform 34 -t "$abi" -o "$work/fake" build --locked --release
cargo ndk --platform 34 -t "$abi" -o "$work/real" build --locked --release --features real-pdf

toolchains=("${ANDROID_NDK_HOME:?}"/toolchains/llvm/prebuilt/*)
llvm="${toolchains[0]}/bin"
fake="$work/fake/$abi/libpdf_size_probe.so"
real="$work/real/$abi/libpdf_size_probe.so"
"$llvm/llvm-nm" --defined-only "$real" > "$work/symbols"
grep -Eq ' FPDF_LoadCustomDocument$' "$work/symbols"
"$llvm/llvm-strip" --strip-all "$fake" "$real"
"$llvm/llvm-readelf" -dW "$real" | tee "$work/dynamic"
if grep -Ei 'NEEDED.*(pdfium|libc\+\+_shared)' "$work/dynamic"; then
    echo "PDFium and the C++ runtime must be static" >&2
    exit 1
fi
"$llvm/llvm-readelf" -lW "$real" | tee "$work/segments"
alignments=$(awk '$1 == "LOAD" { print $NF }' "$work/segments")
test -n "$alignments"
while IFS= read -r alignment; do
    if (( alignment < 0x4000 )); then
        echo "LOAD alignment $alignment is smaller than 16 KiB" >&2
        exit 1
    fi
done <<< "$alignments"
fake_bytes=$(wc -c < "$fake")
real_bytes=$(wc -c < "$real")
printf '%s: Fake %d bytes, PDFium %d bytes, delta %+d bytes (llvm-strip --strip-all)\n' \
    "$abi" "$fake_bytes" "$real_bytes" "$((real_bytes - fake_bytes))"
