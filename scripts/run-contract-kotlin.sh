#!/usr/bin/env bash
set -euo pipefail

cd "$(dirname "$0")/.."
source scripts/contract-env.sh
repo=$(pwd)
case "$(uname -s)" in
    Darwin) extension=dylib ;;
    Linux) extension=so ;;
    *) printf 'Kotlin contract tests support Linux and macOS.\n' >&2; exit 1 ;;
esac

cargo build --locked -p mk-api --no-default-features --features "$contract_features"
native_dir="$(cd "${CARGO_TARGET_DIR:-$repo/target}/debug" && pwd)"
bindings=$(mktemp -d "${TMPDIR:-/tmp}/mk-contract-kotlin.XXXXXXXX")
trap 'rm -rf "$bindings"' EXIT
cargo run --locked -p uniffi-bindgen -- generate \
    --library "$native_dir/libmkcore.$extension" --language kotlin --no-format --out-dir "$bindings"

MK_CONTRACT_BINDINGS_DIR="$bindings" MK_CONTRACT_NATIVE_DIR="$native_dir" \
    run_contract gradle --project-dir crates/api/contract/kotlin \
    --project-cache-dir "$repo/target/contract-gradle-cache" \
    -Pkotlin.project.persistent.dir="$repo/target/contract-kotlin-cache" --console=plain run
