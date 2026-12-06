import hashlib
import io
import json
from pathlib import Path
import subprocess
import sys
import tarfile
import tempfile
import unittest
import zipfile


ASSEMBLE = Path(__file__).resolve().parents[1] / "native/assemble-archives.py"
TAG = "pdfium-8193-1"
TARGETS = (
    "aarch64-apple-ios",
    "aarch64-apple-ios-sim",
    "aarch64-apple-darwin",
    "aarch64-linux-android",
    "x86_64-linux-android",
    "x86_64-unknown-linux-gnu",
)
REVISION = "a" * 40
CLANG_PATCH = "packaging/patches/clang_rt.patch"


class AssembleArchivesTest(unittest.TestCase):
    def setUp(self):
        scratch = tempfile.TemporaryDirectory()
        self.addCleanup(scratch.cleanup)
        self.root = Path(scratch.name)
        self.downloads = self.root / "downloads"
        self.release = self.root / "release"
        self.archives = {target: self.make_artifact(target) for target in TARGETS}

    def make_artifact(self, target, revision=REVISION):
        name = f"pdfium-{target}.tgz"
        archive = io.BytesIO()
        apple = "-apple-" in target
        tools = f"pdfium={revision}\ndepot_tools={'b' * 40}\npackaging={'c' * 40}\n"
        tools += "2612 (98f6dd2be85d)\n1.13.2\nclang version 24.0.0git\n"
        if apple:
            tools += "Xcode 27.1\nBuild version 27A9275\n"
        files = {
            "TARGET": target,
            "REVISION": revision,
            "VERSION": "160.0.8193.0",
            "build-tools.txt": tools,
            "args.gn": "pdf_is_complete_lib = true",
            "LICENSE": "PDFium license",
            "licenses/bblanchon-build-scripts.txt": "Build scripts license",
            "licenses/android-ndk.txt" if "android" in target else "licenses/zlib.txt": "Third-party license",
            "lib/libpdfium.a": "static library fixture",
        }
        if apple:
            files["licenses/._bblanchon-build-scripts.txt"] = "AppleDouble metadata"
        with tarfile.open(fileobj=archive, mode="w:gz") as tar:
            for path, content in files.items():
                data = content.encode()
                member = tarfile.TarInfo(f"{target}/{path}")
                member.size = len(data)
                tar.addfile(member, io.BytesIO(data))

        data = archive.getvalue()
        sha256 = hashlib.sha256(data).hexdigest()
        runner = "xcode-27" if apple else "ubuntu-24.04"
        with zipfile.ZipFile(self.root / f"{target}.zip", "w") as artifact:
            artifact.writestr(name, data)
            artifact.writestr(f"{name}.sha256", f"{sha256}  {name}\n")
            artifact.writestr("runner.txt", f"{runner}\n20261206.1\n")
            artifact.writestr("patches.sha256", f"{'d' * 64}  {CLANG_PATCH}\n")
            artifact.extractall(self.downloads / f"pdfium-build-{target}")
        return self.downloads / f"pdfium-build-{target}" / name

    def assemble(self, tag=TAG):
        return subprocess.run(
            [sys.executable, str(ASSEMBLE), tag, str(self.downloads), str(self.release)],
            capture_output=True,
            text=True,
        )

    def test_collects_six_artifacts_and_writes_release_metadata(self):
        result = self.assemble()
        self.assertEqual(result.returncode, 0, result.stderr)
        manifest = json.loads((self.release / "pdfium-archives.json").read_text())
        self.assertEqual(manifest["tag"], TAG)
        self.assertEqual(manifest["pdfium_revision"], REVISION)
        self.assertEqual(manifest["depot_tools_revision"], "b" * 40)
        self.assertEqual(manifest["packaging_revision"], "c" * 40)
        self.assertEqual(set(manifest["archives"]), set(TARGETS))
        self.assertEqual(len(list(self.release.iterdir())), 14)
        notes = (self.release / "release-notes.md").read_text()
        self.assertIn(REVISION, notes)
        self.assertIn("`licenses/android-ndk.txt`", notes)
        self.assertNotIn("licenses/._", notes)
        for target, archive in self.archives.items():
            with self.subTest(target=target):
                metadata = manifest["archives"][target]
                sha256 = hashlib.sha256(archive.read_bytes()).hexdigest()
                self.assertEqual(metadata["file"], archive.name)
                self.assertEqual(metadata["sha256"], sha256)
                self.assertEqual(metadata["bytes"], archive.stat().st_size)
                self.assertEqual(metadata["patches"][CLANG_PATCH], "d" * 64)
                self.assertIn("LICENSE", metadata["licenses"])
                self.assertNotIn("licenses/._bblanchon-build-scripts.txt", metadata["licenses"])
                self.assertIn(f"| `{archive.name}` | `{sha256}` |", notes)
                self.assertEqual(archive.read_bytes(), (self.release / archive.name).read_bytes())
                if "-apple-" in target:
                    self.assertEqual(metadata["runner"], "xcode-27")
                    self.assertEqual(metadata["xcode"], "Xcode 27.1 (27A9275)")
                else:
                    self.assertEqual(metadata["runner"], "ubuntu-24.04")

    def test_rejects_corrupt_archive(self):
        archive = self.archives[TARGETS[-1]]
        archive.write_bytes(archive.read_bytes() + b"corrupted")
        result = self.assemble()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("SHA-256 mismatch", result.stderr)

    def test_rejects_inconsistent_source_revision(self):
        self.make_artifact(TARGETS[-1], revision="e" * 40)
        result = self.assemble()
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("different pinned revisions", result.stderr)

    def test_rejects_tag_for_different_chromium_version(self):
        result = self.assemble("pdfium-9999-1")
        self.assertNotEqual(result.returncode, 0)
        self.assertIn("does not match PDFium VERSION", result.stderr)


if __name__ == "__main__":
    unittest.main()
