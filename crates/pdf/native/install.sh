#!/usr/bin/env bash
set -euo pipefail

if [[ $# != 4 || "$2" != https://* || ! "$3" =~ ^[a-f0-9]{64}$ ]]; then
    echo "Usage: $0 <target triple> <https archive URL> <SHA-256> <cache directory>" >&2
    exit 2
fi

target=$1
case "$target" in
    aarch64-apple-ios|aarch64-apple-ios-sim|aarch64-apple-darwin|aarch64-linux-android|x86_64-linux-android|x86_64-unknown-linux-gnu) ;;
    *) echo "unsupported target: $target" >&2; exit 2 ;;
esac

mkdir -p "$4"
cache=$(cd -- "$4" && pwd)
destination="$cache/$3/$target"

if [[ ! -d "$destination" ]]; then
    temp=$(mktemp -d "$cache/.pdfium.XXXXXX")
    trap 'rm -rf "$temp"' EXIT
    curl -qfsSL --retry 3 "$2" -o "$temp/pdfium.tgz"
    printf '%s  %s\n' "$3" "$temp/pdfium.tgz" | shasum -a 256 -c - >&2
    tar -xzf "$temp/pdfium.tgz" -C "$temp"
    test "$(cat "$temp/$target/REVISION")" = ae33e57aff13857a4dd73b4bf59d399ab6d51da7
    test "$(cat "$temp/$target/TARGET")" = "$target"
    test -f "$temp/$target/lib/libpdfium.a"
    mkdir -p "$cache/$3"
    mv "$temp/$target" "$cache/$3/"
fi
printf '%s\n' "$destination"
