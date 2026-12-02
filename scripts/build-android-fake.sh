#!/usr/bin/env bash
set -euo pipefail

version=${1:?Usage: scripts/build-android-fake.sh VERSION OUTPUT_DIRECTORY}
mkdir -p "${2:?Specify the artifact directory}"
output=$(cd "$2" && pwd)
cd "$(dirname "$0")/.."

export ANDROID_NDK_HOME="${ANDROID_HOME:?Set ANDROID_HOME to the Android SDK directory}/ndk/28.2.13676358"
# NDK packages expose one LLVM toolchain for the download host.
toolchains=("$ANDROID_NDK_HOME"/toolchains/llvm/prebuilt/*)
llvm="${toolchains[0]}/bin"
test -x "$llvm/llvm-strip"
test "$(cargo ndk --version)" = "cargo-ndk 4.1.2"

scratch=$(mktemp -d)
trap 'rm -rf "$scratch"' EXIT
rustup target add aarch64-linux-android x86_64-linux-android
# Keep debug information until the symbol archives have been captured.
CARGO_PROFILE_RELEASE_DEBUG=2 CARGO_PROFILE_RELEASE_STRIP=none \
    cargo ndk --platform 34 -t arm64-v8a -t x86_64 -o "$scratch/symbols" \
    rustc --locked --release -p mk-api --no-default-features --features fake \
    -- -C link-arg=-Wl,-soname,libmkcore.so

{
    printf '| Android ABI | Packaged libmkcore.so (bytes) |\n| --- | ---: |\n'
    for abi in arm64-v8a x86_64; do
        source="$scratch/symbols/$abi/libmkcore.so"
        "$llvm/llvm-readelf" -S "$source" | grep -F .debug_info > /dev/null
        mkdir -p "$scratch/jni/$abi"
        so="$scratch/jni/$abi/libmkcore.so"
        "$llvm/llvm-strip" --strip-unneeded -o "$so" "$source"
        "$llvm/llvm-readelf" -d "$so" | grep -F 'Library soname: [libmkcore.so]' > /dev/null
        case "$abi" in
            arm64-v8a) machine='AArch64' ;;
            x86_64) machine='X86-64' ;;
        esac
        "$llvm/llvm-readelf" -h "$so" | grep -E "Machine:.*${machine}$" > /dev/null
        bytes=$(wc -c < "$so")
        if ((bytes > 8 * 1024 * 1024)); then
            printf '%s exceeds the Fake binary limit of 8 MiB (%s bytes)\n' "$abi" "$bytes" >&2
            exit 1
        fi
        printf '| %s | %d |\n' "$abi" "$bytes"
    done
} > "$scratch/android-sizes.md"

gradle --project-dir android assembleRelease "-PjniDir=$scratch/jni"
aar=android/build/outputs/aar/core-fake-release.aar
python3 - "$aar" "$scratch/jni" <<'PYTHON'
import io
from pathlib import Path
import sys
import zipfile

with zipfile.ZipFile(sys.argv[1]) as aar:
    native_entries = {"jni/arm64-v8a/libmkcore.so", "jni/x86_64/libmkcore.so"}
    if {name for name in aar.namelist() if name.endswith(".so")} != native_entries:
        raise SystemExit("AAR must contain libmkcore.so for exactly arm64-v8a and x86_64")
    for entry in native_entries:
        if aar.read(entry) != (Path(sys.argv[2]) / entry.removeprefix("jni/")).read_bytes():
            raise SystemExit(f"AAR modified the measured library {entry}")
    with zipfile.ZipFile(io.BytesIO(aar.read("classes.jar"))) as classes:
        if "uniffi/mkcore/MkcoreKt.class" not in classes.namelist():
            raise SystemExit("AAR is missing the compiled Kotlin bindings")
PYTHON

(cd "$scratch/symbols" && zip -q -r "$scratch/android-debug-symbols.zip" arm64-v8a x86_64)
cp "$aar" "$output/core-fake-$version.aar"
cp "$scratch/android-debug-symbols.zip" "$scratch/android-sizes.md" "$output/"
cat "$output/android-sizes.md"
