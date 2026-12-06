#!/usr/bin/env bash
# 绑定变化必须伴随版本号变化（architecture.md §5.5 第 2 条）。
# 用法：check-bindings-version.sh <基线引用>，例如 origin/main。
# 和基线的合并基点相比，bindings/ 有变化而 [workspace.package] 的 version 没变时，以非零状态退出。
# 是小版本还是大版本由接口提案的评审决定，这里不判断。
set -euo pipefail
base="${1:?用法：$0 <基线引用>}"

workspace_version() { # 提交
  git show "$1:Cargo.toml" | awk '
    /^\[/ { section = $0; next }
    section == "[workspace.package]" && $1 == "version" { gsub(/"/, "", $3); print $3; exit }
  '
}

merge_base="$(git merge-base "$base" HEAD)"
if git diff --quiet "$merge_base" HEAD -- bindings/; then
  echo "绑定没有变化"
  exit 0
fi

old="$(workspace_version "$merge_base")"
new="$(workspace_version HEAD)"
if [[ -z "$old" || -z "$new" ]]; then
  echo "读不到根目录 Cargo.toml 里 [workspace.package] 的 version" >&2
  exit 1
fi
if [[ "$old" == "$new" ]]; then
  echo "bindings/ 相对 $base 有变化，但版本号仍是 $new。按接口提案的评审结论提升版本号（architecture.md §7.2）。" >&2
  exit 1
fi
echo "绑定有变化，版本号 $old -> $new"
