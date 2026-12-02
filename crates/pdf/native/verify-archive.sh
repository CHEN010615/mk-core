#!/usr/bin/env bash
set -euo pipefail

target=$1
cd -- "$2"
archive="pdfium-$target.tgz"
read -r checksum filename < "$archive.sha256"
if [[ "$filename" != "$archive" || ! "$checksum" =~ ^[a-f0-9]{64}$ ]]; then
    echo "Invalid checksum record for $archive" >&2
    exit 1
fi
printf '%s  %s\n' "$checksum" "$archive" | shasum -a 256 -c -
# Link against the verified archive contents, never the loose cache files.
mkdir -- "$3"
tar -xzf "$archive" -C "$3" "$target"
test "$(cat "$3/$target/TARGET")" = "$target"
test -f "$3/$target/lib/libpdfium.a"
