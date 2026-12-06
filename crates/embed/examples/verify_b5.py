"""Check B5 token IDs and extend the B3b Transformers vector fixture."""

import argparse
from importlib.util import module_from_spec, spec_from_file_location
import json
from pathlib import Path
import subprocess
import unicodedata

import torch
from transformers import AutoModel, AutoTokenizer


EDGE_CASES = {
    "zh": "知识库里的段落与引用。",
    "en": "A short sentence with punctuation.",
    "mixed": "中文 and English 42 混排。",
    "ja": "日本語の文章を検索します。",
    "ko": "한국어 문장을 검색합니다.",
    "compat": "ＡＢＣ １２３ ㎏ ① ﬁ ﷺ",
    "combining": "e\u0301 n\u0303 a\u0323\u0301 é",
    "emoji": "😀🚀🫠👍🏽 👩‍💻 🇨🇳",
    "empty": "",
    "whitespace": " \t\n\u3000 ",
    "ascii-spaces": "   ",
    "trailing-space": "a ",
    "internal-spaces": "a  b",
}
BUDGET_CASES = {
    "480-cjk": "甲" * 480,
    "480-four-byte": "𰻞" * 480,
    "both-chunk-limits": "ﷺﬁﬁ" + "甲" * 477,
    "499-dense-expansion": "ﷺ" * 27 + "abcdef ghijkl",
}
LIMITS = {"e5": (500, 512), "qwen": (8160, 8192)}


def describe_difference(expected, actual):
    for index, (hf_id, gguf_id) in enumerate(zip(expected, actual)):
        if hf_id != gguf_id:
            return f"first mismatch at {index}: HF={hf_id}, GGUF={gguf_id}"
    return f"same prefix, lengths HF={len(expected)}, GGUF={len(actual)}"


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("model", choices=LIMITS)
    parser.add_argument("checkpoint", type=Path)
    parser.add_argument("gguf", type=Path)
    parser.add_argument("probe", type=Path)
    parser.add_argument("reference_script", type=Path)
    parser.add_argument("base_fixture", type=Path)
    parser.add_argument("output_fixture", type=Path)
    args = parser.parse_args()

    spec = spec_from_file_location("b3b_reference", args.reference_script)
    reference = module_from_spec(spec)
    spec.loader.exec_module(reference)
    _, _, doc_prefix, query_prefix = reference.MODELS[args.model]
    body_limit, context = LIMITS[args.model]
    fixture = json.loads(args.base_fixture.read_text(encoding="utf-8"))
    assert fixture["model"] == args.model
    assert [record["text"] for record in fixture["records"]] == reference.CORPUS
    edge = EDGE_CASES | BUDGET_CASES
    texts = {f"reference-{i}": text for i, text in enumerate(reference.CORPUS)} | edge | {
        "at-limit": " ".join(["a"] * body_limit),
        "limit-plus-one": " ".join(["a"] * (body_limit + 1)),
        "over-context": " ".join(["a"] * (context + 64)),
        "480-max-expansion-control": "ﷺ" * 480,
    }
    cases = [(name, mode, prefix + text) for name, text in texts.items()
             for mode, prefix in [("body", ""), ("document", doc_prefix), ("query", query_prefix)]]

    payload = bytearray()
    for _, mode, text in cases:
        data = text.encode("utf-8")
        payload.extend(f"{int(mode != 'body')} {len(data)}\n".encode("ascii"))
        payload.extend(data)
    result = subprocess.run([args.probe, args.gguf], input=payload, stdout=subprocess.PIPE, check=True)
    metadata, *rows = result.stdout.decode("ascii").splitlines()
    byte, user_defined = map(int, metadata.split())
    print(f"Runtime vocabulary: BYTE={byte}, USER_DEFINED={user_defined}")
    assert not (args.model == "e5" and (byte or user_defined))

    last = args.model == "qwen"
    tokenizer = AutoTokenizer.from_pretrained(args.checkpoint, local_files_only=True,
                                              padding_side="left" if last else "right")
    lengths = {}
    hf_body_lengths = {}
    mismatches = 0
    for (name, mode, text), row in zip(cases, rows, strict=True):
        expected = tokenizer(text, add_special_tokens=mode != "body", truncation=False,
                             verbose=False)["input_ids"]
        actual = list(map(int, row.split()))
        lengths[name, mode] = len(actual)
        if mode == "body":
            hf_body_lengths[name] = len(expected)
        if expected != actual:
            mismatches += 1
            print(f"{name} {mode}: {describe_difference(expected, actual)}")
    print(f"ID comparison: {len(cases) - mismatches}/{len(cases)} exact")

    for name in (*BUDGET_CASES, "480-max-expansion-control", "at-limit", "limit-plus-one", "over-context"):
        text = texts[name]
        lengths_by_mode = [lengths[name, mode] for mode in ("body", "document", "query")]
        expanded = sum(len(unicodedata.normalize("NFKD", scalar)) for scalar in text)
        print(f"{name}: {len(text)} scalars, {expanded} NFKD, {len(text.encode())} bytes, "
              f"body/document/query={lengths_by_mode}")
        if name in BUDGET_CASES:
            assert len(text) <= 480 and expanded <= 499
            assert lengths_by_mode[0] <= body_limit and max(lengths_by_mode[1:]) <= context
    assert lengths["at-limit", "body"] == body_limit
    assert lengths["limit-plus-one", "body"] == body_limit + 1
    assert lengths["over-context", "body"] > context

    torch.set_num_threads(4)
    model = AutoModel.from_pretrained(args.checkpoint, local_files_only=True, use_safetensors=True,
                                      dtype=torch.float32).eval()
    docs = reference.embed(model, tokenizer, [doc_prefix + text for text in edge.values()], last)
    queries = reference.embed(model, tokenizer, [query_prefix + text for text in edge.values()], last)
    fixture["records"].extend({"text": text, "body_tokens": hf_body_lengths[name],
                               "document": doc, "query": query}
                              for (name, text), doc, query in zip(edge.items(), docs, queries, strict=True))
    args.output_fixture.write_text(json.dumps(fixture, ensure_ascii=False, allow_nan=False) + "\n",
                                   encoding="utf-8")
    return int(mismatches != 0)


if __name__ == "__main__":
    raise SystemExit(main())
