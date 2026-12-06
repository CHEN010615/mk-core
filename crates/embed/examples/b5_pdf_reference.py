"""Build an offline HF reference and collect full llama.cpp token IDs."""

import argparse
import json
from pathlib import Path
import subprocess
import unicodedata

import torch
from transformers import AutoModel, AutoTokenizer

from b5_pdf_corpus import TAILS
from generate_reference import CORPUS, MODELS, embed
from verify_b5 import BUDGET_CASES, EDGE_CASES, LIMITS


HASHES = {
    "qwen": "06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439",
    "e5": "613d25eb9e37f15dcac006d3172dbce1b66b05e784fd96d5ef3c28417db84159",
}
MODES = ("body", "document", "query")
NFC_PAIRS = (
    (("e-decomposed", "e\u0301"), ("e-composed", "é")),
    (("acute-then-dot", "a\u0301\u0323"), ("dot-then-acute", "a\u0323\u0301")),
)


def old_rows(model):
    limit, context = LIMITS[model]
    edges = EDGE_CASES | BUDGET_CASES | {
        "at-limit": " ".join(["a"] * limit),
        "limit-plus-one": " ".join(["a"] * (limit + 1)),
        "over-context": " ".join(["a"] * (context + 64)),
        "480-max-expansion-control": "ﷺ" * 480,
    }
    return [dict(id=f"reference-{i}", layer="legacy-normal", text=text) for i, text in enumerate(CORPUS)] + [
        dict(id=name, layer="legacy-edge", text=text) for name, text in edges.items()
    ]


def native_ids(probe, gguf, rows, prefixes, nfc=False):
    payload = bytearray()
    for row in rows:
        text = row.get("prepared_text", row["text"])
        if nfc:
            text = unicodedata.normalize("NFC", text)
        for mode, prefix in zip(MODES, prefixes, strict=True):
            raw = (prefix + text).encode("utf-8")
            payload.extend(f"{int(mode != 'body')} {len(raw)}\n".encode("ascii"))
            payload.extend(raw)
    result = subprocess.run([probe, gguf], input=payload, stdout=subprocess.PIPE, check=True)
    _, *lines = result.stdout.decode("ascii").splitlines()
    assert len(lines) == 3 * len(rows)
    return [dict(zip(MODES, (list(map(int, line.split())) for line in lines[i:i + 3]), strict=True))
            for i in range(0, len(lines), 3)]


def prepare(args):
    corpus = json.loads(args.corpus.read_text(encoding="utf-8"))
    rows = [*corpus, *old_rows(args.model)]
    if args.model == "e5" and not args.prepare_body:
        for row in corpus:
            suffix = TAILS[row["tail"]]
            if suffix:
                rows.append(dict(id=row["id"] + "-trimmed", layer="tail-control", text=row["text"][:-len(suffix)]))
    elif args.model == "qwen":
        rows.append(dict(id="nfc-0344-budget", layer="nfc-control", text="\u0344" * 249 + "甲"))

    if args.prepare_body:
        rows.extend(dict(id=name, layer="nfc-control", text=text)
                    for pair in NFC_PAIRS for name, text in pair)
        result = subprocess.run([args.prepare_body.resolve()], text=True, encoding="utf-8",
                                input=json.dumps([row["text"] for row in rows]),
                                stdout=subprocess.PIPE, check=True)
        for row, body in zip(rows, json.loads(result.stdout), strict=True):
            row["prepared_text"] = body

    model_name, revision, doc, query = MODELS[args.model]
    prefixes = ("", doc, query)
    limit, context = LIMITS[args.model]
    last = args.model == "qwen"
    tokenizer = AutoTokenizer.from_pretrained(args.checkpoint, local_files_only=True,
                                              padding_side="left" if last else "right")
    gguf_ids = native_ids(args.probe, args.gguf, rows, prefixes)
    old_vectors = {}
    if not args.prepare_body:
        previous = json.loads(args.legacy_fixture.read_text(encoding="utf-8"))
        assert previous["model"] == args.model
        old_vectors = {row["text"]: row for row in previous["records"]}

    new_vectors = []
    for row, actual in zip(rows, gguf_ids, strict=True):
        text = row.get("prepared_text", row["text"])
        ids = {mode: tokenizer(prefix + text, add_special_tokens=mode != "body", truncation=False,
                               verbose=False)["input_ids"]
               for mode, prefix in zip(MODES, prefixes, strict=True)}
        row.update(hf_ids=ids, gguf_ids=actual)
        row["measure"] = ((text != "" or not args.prepare_body)
                          and len(actual["body"]) <= limit and len(ids["body"]) <= limit
                          and all(0 < len(seq[mode]) <= context for seq in (ids, actual) for mode in MODES[1:]))
        if row["layer"].startswith("pdf-"):
            assert row["measure"], row["id"]
        if row["measure"]:
            if text in old_vectors:
                row.update({mode: old_vectors[text][mode] for mode in MODES[1:]})
            else:
                new_vectors.append(row)

    torch.set_num_threads(4)
    model = AutoModel.from_pretrained(args.checkpoint, local_files_only=True, use_safetensors=True,
                                      dtype=torch.float32).eval()
    for mode, prefix in zip(MODES[1:], prefixes[1:], strict=True):
        ordered = sorted(new_vectors, key=lambda row: len(row["hf_ids"][mode]))
        long = [row for row in ordered if len(row["hf_ids"][mode]) > 512]
        short = ordered[:len(ordered) - len(long)]
        for batch in [short, *([row] for row in long)]:
            vectors = embed(model, tokenizer, [prefix + row.get("prepared_text", row["text"]) for row in batch], last)
            for row, vector in zip(batch, vectors, strict=True):
                row[mode] = vector

    profile = dict(model_id="qwen3-embedding-0.6b" if last else "multilingual-e5-small",
                   sha256=list(bytes.fromhex(HASHES[args.model])), dimensions=1024 if last else 384,
                   max_tokens=limit, document_prefix=doc, query_prefix=query, last=last)
    fixture = dict(model=args.model, source=model_name, revision=revision, profile=profile, rows=rows)
    if args.prepare_body:
        fixture["preprocessing"] = "nfc-rust-whitespace"
    args.output.write_text(json.dumps(fixture, ensure_ascii=False, allow_nan=False) + "\n", encoding="utf-8")
    print(f"{args.model}: {len(rows)} inputs, {sum(row['measure'] for row in rows)} vector pairs")


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model", choices=LIMITS)
    for name in ("checkpoint", "gguf", "probe", "corpus", "legacy_fixture", "output"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--prepare-body", type=Path, metavar="B5_PREPARE_BODY",
                        help="use the Rust helper to NFC and trim each body; leave the prefix unchanged")
    prepare(parser.parse_args())


if __name__ == "__main__":
    main()
