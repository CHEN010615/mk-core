#!/usr/bin/env bash
set -euo pipefail
cd "$(dirname "$0")/.."

exec python3 - "$@" <<'PY'
import json
import re
import subprocess
import sys

NUMBER = r"(0|[1-9][0-9]*)"
IDENTIFIERS = r"[0-9A-Za-z-]+(?:\.[0-9A-Za-z-]+)*"
SEMVER = re.compile(rf"{NUMBER}\.{NUMBER}\.{NUMBER}(?:-({IDENTIFIERS}))?(?:\+{IDENTIFIERS})?")

def version_key(value):
    match = SEMVER.fullmatch(value)
    if match is None:
        return None
    prerelease = []
    for identifier in match[4].split(".") if match[4] else ():
        if identifier.isdigit():
            if identifier.startswith("0") and len(identifier) > 1:
                return None
            prerelease.append((0, int(identifier)))
        else:
            prerelease.append((1, identifier))
    return int(match[1]), int(match[2]), int(match[3]), tuple(prerelease or [(2, "")])

def git(*arguments):
    return subprocess.check_output(["git", *arguments])

if len(sys.argv) != 2:
    sys.exit("Usage: scripts/check-release-version.sh VERSION")
version = sys.argv[1]
current = version_key(version)
if current is None:
    sys.exit(f"Invalid release version {version!r}; expected SemVer.")
tag = f"v{version}"
tags = git("tag", "--list", "v*").decode().splitlines()
if tag in tags:
    sys.exit(f"Tag {tag} already exists.")
metadata = json.loads(subprocess.check_output(
    ["cargo", "metadata", "--locked", "--no-deps", "--format-version", "1"]
))
core_version = next(package["version"] for package in metadata["packages"] if package["name"] == "mk-api")
core_base = ".".join(map(str, current[:3]))
if core_version != core_base:
    sys.exit(f"Release {version} requires mk-api version {core_base}; found {core_version}.")

# Release commits can only be reachable from their tags, so inspect all fetched tags.
previous = max(((key, name) for name in tags if (key := version_key(name[1:])) is not None), default=None)
if previous is not None:
    previous_version, previous_tag = previous
    if current <= previous_version:
        sys.exit(f"Release {version} must follow {previous_tag}.")

    # Removing an existing generated line, including a changed line, is conservatively
    # treated as breaking. Additions pass this heuristic. It cannot check semantics.
    changes = git("diff", "--numstat", "--no-renames", "-z", f"refs/tags/{previous_tag}", "HEAD", "--", "bindings/")
    removed = []
    for entry in changes.split(b"\0"):
        if entry:
            _, deleted, path = entry.split(b"\t", 2)
            if deleted != b"0":
                removed.append(path.decode())
    major_bump = current[0] > previous_version[0]
    pre_one_minor_bump = current[0] == previous_version[0] == 0 and current[1] > previous_version[1]
    if removed and not (major_bump or pre_one_minor_bump):
        required = "minor or major" if previous_version[0] == 0 else "major"
        sys.exit(
            f"Release {version} has a breaking binding change since {previous_tag}; "
            f"bump the {required} version. Files: {', '.join(removed)}"
        )
print(f"Release version {version} passed.")
PY
