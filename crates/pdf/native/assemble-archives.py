import argparse
import hashlib
import json
from pathlib import Path
import shutil
import tarfile


TARGETS = (
    "aarch64-apple-ios",
    "aarch64-apple-ios-sim",
    "aarch64-apple-darwin",
    "aarch64-linux-android",
    "x86_64-linux-android",
    "x86_64-unknown-linux-gnu",
)
REVISIONS = {
    "pdfium": "pdfium_revision",
    "depot_tools": "depot_tools_revision",
    "packaging": "packaging_revision",
}


def read_archive(directory, target, tag):
    archive = directory / f"pdfium-{target}.tgz"
    checksum = archive.with_suffix(".tgz.sha256")
    expected, filename = checksum.read_text().split()
    hasher = hashlib.sha256()
    with archive.open("rb") as stream:
        for chunk in iter(lambda: stream.read(256 * 1024), b""):
            hasher.update(chunk)
    sha256 = hasher.hexdigest()
    if (sha256, archive.name) != (expected, filename):
        raise ValueError(f"SHA-256 mismatch for {archive.name}")

    with tarfile.open(archive, "r:gz") as tar:
        def read(name):
            with tar.extractfile(f"{target}/{name}") as file:
                return file.read().decode().strip()

        tools = read("build-tools.txt").splitlines()
        pinned = dict(line.split("=", 1) for line in tools[:len(REVISIONS)])
        source = {key: pinned[name] for name, key in REVISIONS.items()}
        if read("TARGET") != target or read("REVISION") != pinned["pdfium"]:
            raise ValueError(f"TARGET or REVISION mismatch in {archive.name}")
        chromium = read("VERSION").split(".")[2]
        if chromium != tag.split("-")[1]:
            raise ValueError(f"Release tag {tag} does not match PDFium VERSION in {archive.name}")

        for name in ("args.gn", "lib/libpdfium.a", "LICENSE", "licenses/bblanchon-build-scripts.txt"):
            tar.getmember(f"{target}/{name}")
        # macOS tar may store AppleDouble metadata alongside the notices.
        licenses = ["LICENSE"] + sorted(
            member.name.removeprefix(f"{target}/")
            for member in tar.getmembers()
            if member.isfile()
            and member.name.startswith(f"{target}/licenses/")
            and not Path(member.name).name.startswith("._")
        )

    runner, image_version = (directory / "runner.txt").read_text().splitlines()
    patches = {}
    for line in (directory / "patches.sha256").read_text().splitlines():
        digest, name = line.split()
        patches[name] = digest

    metadata = {
        "file": archive.name,
        "sha256": sha256,
        "bytes": archive.stat().st_size,
        "runner": runner,
        "image_version": image_version,
        "patches": patches,
        "licenses": licenses,
    }
    if "-apple-" in target:
        version, build = tools[-2:]
        metadata["xcode"] = f"{version} ({build.removeprefix('Build version ')})"
    return source, metadata, archive, checksum


def assemble(tag, downloads, release):
    records = [
        read_archive(downloads / f"pdfium-build-{target}", target, tag)
        for target in TARGETS
    ]
    source = records[0][0]
    if any(revisions != source for revisions, _, _, _ in records):
        raise ValueError("Archives contain different pinned revisions")

    release.mkdir(parents=True)
    archives = {}
    licenses = set()
    for target, (_, metadata, archive, checksum) in zip(TARGETS, records):
        archives[target] = metadata
        licenses.update(metadata["licenses"])
        shutil.copyfile(archive, release / archive.name)
        shutil.copyfile(checksum, release / checksum.name)

    manifest = {"tag": tag, **source, "archives": archives}
    (release / "pdfium-archives.json").write_text(json.dumps(manifest, indent=2) + "\n")
    notes = [
        "Static PDFium archives for MineKnowledge core builds.",
        "",
        f"PDFium commit `{source['pdfium_revision']}`.",
        "",
        "## Licenses",
        "",
        "Each archive contains PDFium’s `LICENSE` and its applicable third-party notices under `licenses/`.",
        "See `pdfium-archives.json` for the exact list per target.",
        "",
        *(f"- `{name}`" for name in sorted(licenses - {"LICENSE"})),
        "",
        "## SHA-256",
        "",
        "| Archive | SHA-256 |",
        "| --- | --- |",
        *(f"| `{item['file']}` | `{item['sha256']}` |" for item in archives.values()),
    ]
    (release / "release-notes.md").write_text("\n".join(notes) + "\n", encoding="utf-8")


if __name__ == "__main__":
    parser = argparse.ArgumentParser(description="Collect the six PDFium build artifacts for release.")
    parser.add_argument("tag")
    parser.add_argument("downloads", type=Path)
    parser.add_argument("release", type=Path)
    args = parser.parse_args()
    assemble(args.tag, args.downloads, args.release)
