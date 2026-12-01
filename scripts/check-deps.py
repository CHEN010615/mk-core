#!/usr/bin/env python3
"""依赖图检查（architecture.md §4.1、§4.2）。

工作区里的 crate 之间出现规则表以外的依赖（含 dev-dependencies、build-dependencies），
或者出现没有登记的 crate 时，以非零状态退出。新增 crate 要先在 ALLOWED 里登记。
"""
import argparse
import json
import subprocess
import sys

IMPLEMENTATIONS = {"mk-pdf", "mk-embed", "mk-index", "mk-llm"}

ALLOWED = {
    "mk-ports": set(),
    **{name: {"mk-ports"} for name in IMPLEMENTATIONS},
    "mk-domain": {"mk-ports"},
    "mk-api": {"mk-ports", "mk-domain", *IMPLEMENTATIONS},
    "uniffi-bindgen": set(),  # 绑定生成工具，不依赖任何业务 crate
}


def main() -> int:
    parser = argparse.ArgumentParser()
    parser.add_argument("--manifest-path", default="Cargo.toml")
    args = parser.parse_args()

    out = subprocess.run(
        ["cargo", "metadata", "--format-version", "1", "--no-deps", "--manifest-path", args.manifest_path],
        check=True,
        capture_output=True,
        text=True,
    ).stdout
    packages = json.loads(out)["packages"]
    members = {p["name"] for p in packages}

    violations = []
    for pkg in packages:
        name = pkg["name"]
        if name not in ALLOWED:
            violations.append(f"{name}: 没有在 scripts/check-deps.py 的 ALLOWED 里登记")
            continue
        for dep in pkg["dependencies"]:
            if dep["name"] in members and dep["name"] not in ALLOWED[name]:
                kind = dep["kind"] or "normal"
                violations.append(f"{name} 不允许依赖 {dep['name']}（{kind}）")

    for v in violations:
        print(f"违规：{v}", file=sys.stderr)
    if not violations:
        print(f"依赖图检查通过（{len(members)} 个 crate）")
    return 1 if violations else 0


if __name__ == "__main__":
    sys.exit(main())
