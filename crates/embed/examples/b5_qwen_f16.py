"""Use the fixed raw Qwen PDF reference with the official F16 GGUF."""

import argparse
import hashlib
import json
from pathlib import Path

from b5_pdf_reference import HASHES, native_ids

BYTES = 1197629632
SHA256 = "421a27e58d165478cc7acb984a688c2aa41404968b0203e7cd743ece44c54340"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("reference", "probe", "gguf", "output"):
        parser.add_argument(name, type=Path)
    args = parser.parse_args()
    with args.gguf.open("rb") as file:
        digest = hashlib.file_digest(file, "sha256").hexdigest()
    assert (args.gguf.stat().st_size, digest) == (BYTES, SHA256)

    ref = json.loads(args.reference.read_text(encoding="utf-8"))
    assert ref["model"] == "qwen" and ref.get("preprocessing", "raw") == "raw"
    rows = [row for row in ref["rows"] if row["layer"].startswith("pdf-")]
    assert len(rows) == 150 and all(row["measure"] for row in rows)
    profile = ref["profile"]
    assert bytes(profile["sha256"]).hex() == HASHES["qwen"]
    prefixes = ("", profile["document_prefix"], profile["query_prefix"])
    for row, ids in zip(rows, native_ids(args.probe, args.gguf, rows, prefixes), strict=True):
        assert ids == row["hf_ids"] == row["gguf_ids"], row["id"]
    ref["rows"] = rows
    profile["sha256"] = list(bytes.fromhex(digest))
    args.output.write_text(json.dumps(ref, ensure_ascii=False, allow_nan=False) + "\n", encoding="utf-8")
    print(f"F16 matches Q8_0 and HF for all {len(rows)} inputs and all three token ID sequences")


if __name__ == "__main__":
    main()
