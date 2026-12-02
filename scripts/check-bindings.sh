#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

generated=$(mktemp -d "${TMPDIR:-/tmp}/mk-bindings-check.XXXXXXXX")
trap 'rm -r "$generated"' EXIT
scripts/generate-bindings.sh "$generated"
if ! diff -ru bindings "$generated"; then
    printf 'Committed bindings differ. Run scripts/generate-bindings.sh and remove any obsolete generated files.\n' >&2
    exit 1
fi
