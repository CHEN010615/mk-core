#!/usr/bin/env bash
# check-bindings-version.sh 的自测：在临时仓库里构造三种情况，确认退出状态
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT
cd "$tmp"
git init -q -b main
git config user.name test
git config user.email test@example.invalid

write_version() { printf '[workspace]\nmembers = []\n\n[workspace.package]\nversion = "%s"\nedition = "2021"\n' "$1" > Cargo.toml; }
mkdir bindings
write_version 0.1.0
echo "fun a()" > bindings/core.kt
git add -A && git commit -q -m base

check() { "$here/check-bindings-version.sh" main >/dev/null 2>&1; }

git switch -q -c unchanged
echo "readme" > README.md && git add -A && git commit -q -m other
check || { echo "FAIL: 绑定没变时应该通过" >&2; exit 1; }
echo "OK: 绑定没变时通过"

git switch -q -c no-bump main
echo "fun b()" >> bindings/core.kt && git add -A && git commit -q -m bindings
if check; then echo "FAIL: 绑定变了但版本号没变，应该被拦截" >&2; exit 1; fi
echo "OK: 绑定变了但版本号没变时被拦截"

write_version 0.2.0 && git add -A && git commit -q -m bump
check || { echo "FAIL: 绑定变了且版本号变了，应该通过" >&2; exit 1; }
echo "OK: 绑定和版本号一起变时通过"
