#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 2 ]]; then
    echo "Usage: $0 <Rust target triple> <build directory>" >&2
    exit 2
fi

target=$1
script_dir=$(cd -- "$(dirname -- "$0")" && pwd)
revision=ae33e57aff13857a4dd73b4bf59d399ab6d51da7
depot_revision=82cb3177e00595767b494da5a1674e01c7e36594
packaging_revision=02feff9f75486f5caac18147db45087b6ffbbec6
packaging_sha256=ce22b4274d235be341e5b7ba6f3b2ea7fa8b1de53a815a3401739bfbfe1899b8
pdfium_url=https://pdfium.googlesource.com/pdfium.git
depot_url=https://chromium.googlesource.com/chromium/tools/depot_tools.git
ios_environment=
case "$target" in
    aarch64-apple-ios)        os=ios;     cpu=arm64; ios_environment=device ;;
    aarch64-apple-ios-sim)    os=ios;     cpu=arm64; ios_environment=simulator ;;
    aarch64-apple-darwin)     os=mac;     cpu=arm64 ;;
    aarch64-linux-android)   os=android; cpu=arm64 ;;
    x86_64-linux-android)    os=android; cpu=x64 ;;
    x86_64-unknown-linux-gnu) os=linux;   cpu=x64 ;;
    *) echo "unsupported target: $target" >&2; exit 2 ;;
esac

case "$os:$(uname -s):$(uname -m)" in
    ios:Darwin:arm64|mac:Darwin:arm64|linux:Linux:x86_64|android:Linux:x86_64) ;;
    *) echo "unsupported build host for $target (Apple Silicon macOS or x86_64 Linux required)" >&2; exit 2 ;;
esac

mkdir -p "$2"
cd "$2"
root=$PWD
ninja_bin=$(command -v ninja)

fetch_checkout() {
    local directory=$1 url=$2 commit=$3
    if [[ ! -d "$directory/.git" ]]; then
        git init --quiet "$directory"
        git -C "$directory" remote add origin "$url"
        git -C "$directory" -c http.version=HTTP/1.1 fetch --depth=1 --no-tags origin "$commit"
        git -C "$directory" checkout --detach FETCH_HEAD
    fi
    if [[ "$(git -C "$directory" rev-parse HEAD)" != "$commit" ]]; then
        echo "wrong revision in $root/$directory, choose a fresh build directory" >&2
        exit 1
    fi
}

fetch_checkout depot_tools "$depot_url" "$depot_revision"
fetch_checkout pdfium "$pdfium_url" "$revision"
host_path=$PATH
export PATH="$root/depot_tools:$PATH"
export DEPOT_TOOLS_UPDATE=0
export DEPOT_TOOLS_METRICS=0
unset FORCE_MAC_TOOLCHAIN
export VPYTHON_VIRTUALENV_ROOT="$root/vpython"
# Google public dependency mirrors sometimes reset long HTTP/2 Git fetches.
export GIT_CONFIG_COUNT=1 GIT_CONFIG_KEY_0=http.version GIT_CONFIG_VALUE_0=HTTP/1.1
export GIT_TERMINAL_PROMPT=0

if [[ ! -f .gclient ]]; then
    printf '%s\n' \
        "solutions = [{'name': 'pdfium', 'url': '$pdfium_url@$revision', 'managed': False, 'deps_file': 'DEPS.mk-pdf', 'custom_vars': {'checkout_configuration': 'minimal'}}]" \
        "target_os = ['$os']" "target_cpu = ['$cpu']" > .gclient
fi
grep -Fx "target_os = ['$os']" .gclient > /dev/null
grep -Fx "target_cpu = ['$cpu']" .gclient > /dev/null

if [[ ! -f .dependencies-synced ]]; then
    # gclient's custom_deps URL overrides do not disable GCS objects. Keep
    # every dependency except the Rust compiler unused by this C++ build.
    python3 - <<'PY'
from pathlib import Path

deps = Path("pdfium/DEPS").read_text()
entry = "  'third_party/rust-toolchain': {\n"
assert deps.count(entry) == 1
Path("pdfium/DEPS.mk-pdf").write_text(deps.replace(entry, entry + "    'condition': 'False',\n"))
PY
    gclient sync --no-history --shallow --nohooks --noprehooks --revision "pdfium@$revision" --jobs 8
    gclient runhooks
    touch .dependencies-synced
fi
export PATH="$host_path"
test "$(git -C pdfium rev-parse HEAD)" = "$revision"

if [[ ! -f packaging.tgz ]]; then
    curl -qfsSL --retry 3 "https://github.com/bblanchon/pdfium-binaries/archive/$packaging_revision.tar.gz" -o packaging.tgz
fi
printf '%s  %s\n' "$packaging_sha256" packaging.tgz | shasum -a 256 -c -
mkdir -p packaging
tar -xzf packaging.tgz --strip-components 1 -C packaging

apply_patch() {
    local checkout=$1 patch_file=$2
    if ! git -C "$checkout" apply --reverse --check "$patch_file" 2>/dev/null; then
        git -C "$checkout" apply "$patch_file"
    fi
}

apply_patch pdfium "$script_dir/inherited-boxes.patch"
apply_patch pdfium/build "$root/packaging/patches/clang_rt.patch"
if [[ "$os" == ios ]]; then
    apply_patch pdfium "$root/packaging/patches/ios/pdfium.patch"
elif [[ "$os" == linux ]]; then
    apply_patch pdfium "$script_dir/linux-unicode-table.patch"
fi

out="$root/pdfium/out/$target"
mkdir -p "$out"
cat > "$out/args.gn" <<EOF
is_debug = false
is_component_build = false
pdf_is_standalone = true
pdf_is_complete_lib = true
pdf_enable_v8 = false
pdf_enable_xfa = false
pdf_use_skia = false
pdf_enable_fontations = false
pdf_enable_rust_bmp = false
pdf_enable_rust_jpeg = false
pdf_enable_rust_png = false
pdf_use_partition_alloc = false
enable_rust = false
enable_rust_cxx = false
use_custom_libcxx = false
clang_use_chrome_plugins = false
treat_warnings_as_errors = false
symbol_level = 0
target_cpu = "$cpu"
target_os = "$os"
EOF

case "$os" in
    ios) printf '%s\n' "target_environment = \"$ios_environment\"" \
        'ios_deployment_target = "27.0"' 'ios_enable_code_signing = false' 'use_blink = true' >> "$out/args.gn" ;;
    android) printf '%s\n' 'default_min_sdk_version = 34' 'use_mold = false' >> "$out/args.gn" ;;
esac

export ZERO_AR_DATE=1
export SOURCE_DATE_EPOCH=$(git -C pdfium show -s --format=%ct "$revision")
case "$os" in
    ios|mac) gn_bin="$root/pdfium/buildtools/mac/gn" ;;
    *) gn_bin="$root/pdfium/buildtools/linux64/gn" ;;
esac
(cd pdfium && "$gn_bin" gen "$out")
"$ninja_bin" -C "$out" pdfium

stage="$root/artifact/$target"
mkdir -p "$stage/lib" "$stage/include" "$stage/licenses"
cp "$out/obj/libpdfium.a" "$stage/lib/"
cp pdfium/public/*.h "$stage/include/"
cp pdfium/LICENSE "$stage/LICENSE"
cp packaging/LICENSE "$stage/licenses/bblanchon-build-scripts.txt"
cp "$out/args.gn" "$stage/args.gn"
printf '%s\n' "$revision" > "$stage/REVISION"
printf '%s\n' "$target" > "$stage/TARGET"
printf '%s\n' '160.0.8193.0' > "$stage/VERSION"
(cd pdfium && "$gn_bin" desc "$out" //:pdfium deps --all) > "$stage/dependencies.txt"
(
    cd "$stage"
    PDFium_SOURCE_DIR="$root/pdfium" PDFium_BUILD_DIR="$out" \
        bash "$root/packaging/steps/08-licenses.sh"
    cp staging/licenses/* licenses/
    rm -r staging
)
if grep -q '//third_party/brotli:' "$stage/dependencies.txt"; then
    cp pdfium/third_party/brotli/LICENSE "$stage/licenses/brotli.txt"
fi
if grep -q '//third_party/libyuv:' "$stage/dependencies.txt"; then
    cp pdfium/third_party/libyuv/LICENSE "$stage/licenses/libyuv.txt"
    cp pdfium/third_party/libyuv/PATENTS "$stage/licenses/libyuv-patents.txt"
fi
# Chromium's Linux NDK package retains the sysroot notice. The final Android
# package also needs the consumer NDK runtime's notice.
if [[ "$os" == android ]]; then
    cp pdfium/third_party/android_toolchain/ndk/toolchains/llvm/prebuilt/linux-x86_64/sysroot/NOTICE \
        "$stage/licenses/android-ndk.txt"
fi

{
    printf 'pdfium=%s\ndepot_tools=%s\npackaging=%s\n' "$revision" "$depot_revision" "$packaging_revision"
    printf 'inherited_boxes_patch=%s\n' "$(shasum -a 256 "$script_dir/inherited-boxes.patch" | cut -d ' ' -f1)"
    "$gn_bin" --version
    "$ninja_bin" --version
    pdfium/third_party/llvm-build/Release+Asserts/bin/clang --version
    if [[ "$os" == ios || "$os" == mac ]]; then
        xcodebuild -version
    elif [[ "$os" == linux ]]; then
        printf 'linux_unicode_table_patch=%s\n' "$(shasum -a 256 "$script_dir/linux-unicode-table.patch" | cut -d ' ' -f1)"
    fi
} > "$stage/build-tools.txt"

(cd "$root/artifact" && tar -czf "pdfium-$target.tgz" "$target" &&
    shasum -a 256 "pdfium-$target.tgz" > "pdfium-$target.tgz.sha256")
printf '%s\n' "$stage"
