#!/usr/bin/env bash
# 依赖图检查的自测：在临时工作区里构造合法和违规的依赖，确认检查脚本的退出状态
set -euo pipefail
here="$(cd "$(dirname "$0")" && pwd)"
tmp="$(mktemp -d)"
trap 'rm -rf "$tmp"' EXIT

mk_crate() { # 名称 依赖行...
  local name="$1"; shift
  mkdir -p "$tmp/crates/$name/src"
  {
    printf '[package]\nname = "%s"\nversion = "0.0.0"\nedition = "2021"\n\n[dependencies]\n' "$name"
    for d in "$@"; do printf '%s\n' "$d"; done
  } > "$tmp/crates/$name/Cargo.toml"
  : > "$tmp/crates/$name/src/lib.rs"
}
dep() { printf '%s = { path = "../%s" }' "$1" "$1"; }

printf '[workspace]\nresolver = "2"\nmembers = ["crates/*"]\n' > "$tmp/Cargo.toml"
mk_crate mk-ports
mk_crate mk-pdf "$(dep mk-ports)"
mk_crate mk-domain "$(dep mk-ports)"
mk_crate mk-api "$(dep mk-ports)" "$(dep mk-domain)" "$(dep mk-pdf)"

python3 "$here/check-deps.py" --manifest-path "$tmp/Cargo.toml"
echo "OK: 合法依赖通过"

expect_fail() { # 说明
  if python3 "$here/check-deps.py" --manifest-path "$tmp/Cargo.toml" 2>/dev/null; then
    echo "FAIL: $1 应该被拦截" >&2
    exit 1
  fi
  echo "OK: $1 被拦截"
}

mk_crate mk-embed "$(dep mk-ports)"
mk_crate mk-pdf "$(dep mk-ports)" "$(dep mk-embed)"
expect_fail "实现 crate 之间互相依赖（pdf -> embed）"

mk_crate mk-pdf "$(dep mk-ports)"
mk_crate mk-domain "$(dep mk-ports)" "$(dep mk-pdf)"
expect_fail "domain 依赖实现 crate（domain -> pdf）"

mk_crate mk-domain "$(dep mk-ports)"
mk_crate mk-ports "$(dep mk-domain)"
expect_fail "ports 依赖业务 crate（ports -> domain）"

mk_crate mk-ports
mk_crate mk-new
expect_fail "没有登记的 crate"
