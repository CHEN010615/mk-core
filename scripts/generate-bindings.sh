#!/usr/bin/env bash
# Generate raw UniFFI bindings using the locked host build.
set -euo pipefail
cd "$(dirname "$0")/.."

output=${1:-bindings}
case "$(uname -s)" in
    Darwin) extension=dylib ;;
    Linux) extension=so ;;
    *) printf 'Binding generation requires macOS or Linux.\n' >&2; exit 1 ;;
esac

target_dir=$(cargo metadata --locked --no-deps --format-version 1 | python3 -c 'import json, sys; print(json.load(sys.stdin)["target_directory"])')
case "${MK_CORE_VARIANT:-fake}" in
    fake|real) cargo build --locked -p mk-api --no-default-features --features "${MK_CORE_VARIANT:-fake}" ;;
    *) printf 'Expected MK_CORE_VARIANT=fake or real.\n' >&2; exit 2 ;;
esac
library="$target_dir/debug/libmkcore.$extension"

generated=$(mktemp -d "${TMPDIR:-/tmp}/mk-bindings.XXXXXXXX")
trap 'rm -r "$generated"' EXIT
for language in swift kotlin; do
    cargo run --locked -p uniffi-bindgen -- generate --library "$library" \
        --language "$language" --no-format --out-dir "$generated/$language"
done

swift="$output/swift/MKCore"
ffi="$output/swift/mkcoreFFI"
kotlin="$output/kotlin/uniffi/mkcore"
mkdir -p "$swift" "$ffi" "$kotlin"
cp "$generated/swift/mkcore.swift" "$swift/mkcore.swift"
cp "$generated/swift/mkcoreFFI.h" "$ffi/mkcoreFFI.h"
cp "$generated/swift/mkcoreFFI.modulemap" "$ffi/module.modulemap"
cp "$generated/kotlin/uniffi/mkcore/mkcore.kt" "$kotlin/mkcore.kt"
