"""Prepare the pinned evaluation rows and generate normalized HF float32 matrices."""

import argparse
import hashlib
import json
from pathlib import Path
import re
import shutil
import time
from urllib.request import urlopen


SOURCES = json.loads(Path(__file__).with_name("sources.json").read_text(encoding="utf-8"))
CHUNKS = 2_500
SCALARS = 350
SENTENCES = 75
END = {"zh": r"[。！？]+", "en": r"""[.!?]+["'”’]*(?=\s|$)"""}
SHORT = {
    "zh": (
        "寶玉|黛玉|寶釵|賈母|王熙鳳|大觀園|林妹妹|劉姥姥|怡紅院|瀟湘館|"
        "榮國府|寧國府|薛姨媽|史湘雲|香菱|襲人|晴雯|平兒|元春|賈政|"
        "通靈寶玉|姐妹|詩社|宴席|婚事"
    ),
    "en": (
        "white whale|Captain Ahab|harpoon line|open sea|whale oil|ship deck|"
        "sperm whale|sea captain|gold doubloon|Nantucket sailors|ship captain|"
        "whaling ship|whale boat|sea voyage|first mate|whale bones|Pacific Ocean|"
        "whale hunt|old sailor|ship carpenter|sailing ship|whale blubber|"
        "whale fins|ocean waves|ship crew"
    ),
}


def verify_sha(path, expected):
    digest = hashlib.sha256()
    with path.open("rb") as source:
        for block in iter(lambda: source.read(1024 * 1024), b""):
            digest.update(block)
    if digest.hexdigest() != expected:
        raise ValueError(f"{path}: expected SHA-256 {expected}, got {digest.hexdigest()}")


def prepare(cache, output):
    cache.mkdir(parents=True, exist_ok=True)
    corpus, queries = [], []
    for lang, source in SOURCES["corpora"].items():
        path = cache / source["file"]
        if not path.exists():
            with urlopen(source["url"], timeout=60) as response:
                data = response.read()
            if hashlib.sha256(data).hexdigest() != source["sha256"]:
                raise ValueError(f"{source['url']}: downloaded text differs from pinned SHA-256")
            path.write_bytes(data)
        else:
            verify_sha(path, source["sha256"])
        text = path.read_text(encoding="utf-8-sig")
        body = re.search(
            r"^\*\*\* START OF THE PROJECT GUTENBERG EBOOK [^\n]+\n(.*?)"
            r"^\*\*\* END OF THE PROJECT GUTENBERG EBOOK ",
            text,
            re.MULTILINE | re.DOTALL,
        ).group(1)
        body = " ".join(body.split())
        assert len(body) >= CHUNKS * SCALARS
        sentences = []
        for offset in range(0, CHUNKS * SCALARS, SCALARS):
            chunk = body[offset : offset + SCALARS]
            corpus.append(f"{lang}\t{chunk}\n")
            edges = list(re.finditer(END[lang], chunk))
            for first, second in zip(edges, edges[1:]):
                sentence = chunk[first.end() : second.end()].strip()
                if len(sentence) >= 16:
                    sentences.append(sentence)
        assert len(sentences) >= SENTENCES
        queries.extend(
            f"{lang}\tsentence\t{sentences[(2 * i + 1) * len(sentences) // (2 * SENTENCES)]}\n"
            for i in range(SENTENCES)
        )
        short = SHORT[lang].split("|")
        assert len(short) == 25
        queries.extend(f"{lang}\tshort\t{query}\n" for query in short)
        print(f"{lang}: {CHUNKS} chunks, {len(sentences)} sentence candidates, {SENTENCES + len(short)} queries")
    output.mkdir(parents=True, exist_ok=True)
    (output / "corpus.tsv").write_text("".join(corpus), encoding="utf-8", newline="\n")
    (output / "queries.tsv").write_text("".join(queries), encoding="utf-8", newline="\n")


def encode(model, tokenizer, inputs, spec, device, batch_size):
    import numpy as np
    import torch
    import torch.nn.functional as F

    lengths = tokenizer(inputs, return_length=True, verbose=False)["length"]
    assert max(lengths) <= spec["context"], "input exceeds the model context"
    order = sorted(range(len(inputs)), key=lengths.__getitem__)
    vectors = np.empty((len(inputs), spec["dimensions"]), dtype="<f4")
    # Bound the number of compiled shapes retained by MPS.
    padding_multiple = 32 if device == "mps" else None
    with torch.inference_mode():
        for start in range(0, len(inputs), batch_size):
            rows = order[start : start + batch_size]
            batch = tokenizer(
                [inputs[i] for i in rows], padding=True, pad_to_multiple_of=padding_multiple,
                return_tensors="pt",
            ).to(device)
            mask = batch["attention_mask"]
            states = model(**batch).last_hidden_state
            if spec["pooling"] == "last":
                assert bool(mask[:, -1].all()), "last-token pooling requires left padding"
                pooled = states[:, -1]
            else:
                pooled = states.masked_fill(~mask[..., None].bool(), 0).sum(dim=1)
                pooled /= mask.sum(dim=1, keepdim=True)
            vectors[rows] = F.normalize(pooled, p=2, dim=1).cpu().numpy()
            if (start // batch_size + 1) % 25 == 0 or start + batch_size >= len(inputs):
                print(f"encoded {min(start + batch_size, len(inputs))}/{len(inputs)}", flush=True)
    assert np.isfinite(vectors).all()
    return vectors


def write_manifest(output, spec, counts):
    fields = [
        "v1", spec["model_id"], spec["sha256"], spec["dimensions"], spec["max_tokens"],
        spec["pooling"], spec["weight_format"], *counts,
        spec["document_prefix"], spec["query_prefix"].replace("\n", "\\n"),
    ]
    (output / "manifest.tsv").write_text(
        "\t".join(map(str, fields)) + "\n", encoding="utf-8", newline="\n",
    )


def record_gguf(dataset, output, model_file):
    candidate = SOURCES["e5_gguf_candidate"]
    spec = SOURCES["models"]["e5"] | candidate
    verify_sha(model_file, spec["sha256"])
    counts = []
    for name in ("corpus", "queries"):
        table = dataset / f"{name}.tsv"
        rows = len(table.read_text(encoding="utf-8").splitlines())
        matrix = output / f"{name}.f32le"
        if matrix.stat().st_size != rows * spec["dimensions"] * 4:
            raise ValueError(f"{matrix}: expected {rows} rows of {spec['dimensions']} float32 values")
        shutil.copyfile(table, output / table.name)
        counts.append(rows)
    write_manifest(output, spec, counts)


def embed(args):
    import torch
    from huggingface_hub import snapshot_download
    from transformers import AutoModel, AutoTokenizer

    started = time.perf_counter()
    spec = SOURCES["models"][args.model]
    assert args.batch_size > 0
    source = args.local_model or Path(snapshot_download(
        repo_id=spec["repo"], revision=spec["revision"], token=False,
        allow_patterns=["*.json", "model.safetensors", "sentencepiece.bpe.model"],
    ))
    verify_sha(source / "model.safetensors", spec["sha256"])
    torch.set_num_threads(4)
    tokenizer = AutoTokenizer.from_pretrained(
        source, token=False, padding_side="left" if spec["pooling"] == "last" else "right",
    )
    model = AutoModel.from_pretrained(
        source, token=False, use_safetensors=True, dtype=torch.float32,
    ).eval().to(args.device)
    args.output.mkdir(parents=True)
    counts = []
    for name, prefix in (("corpus", spec["document_prefix"]), ("queries", spec["query_prefix"])):
        table = args.dataset / f"{name}.tsv"
        inputs = [prefix + row.rsplit("\t", 1)[1] for row in table.read_text(encoding="utf-8").splitlines()]
        print(f"{args.model} {name}: {len(inputs)} rows on {args.device}", flush=True)
        encode(model, tokenizer, inputs, spec, args.device, args.batch_size).tofile(args.output / f"{name}.f32le")
        shutil.copyfile(table, args.output / table.name)
        counts.append(len(inputs))
    write_manifest(args.output, spec, counts)
    print(f"{args.model}: {sum(counts)} rows in {time.perf_counter() - started:.1f} s", flush=True)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    commands = parser.add_subparsers(dest="command", required=True)
    prep = commands.add_parser("prepare")
    prep.add_argument("cache", type=Path)
    prep.add_argument("output", type=Path)
    embeddings = commands.add_parser("embed")
    embeddings.add_argument("model", choices=SOURCES["models"])
    embeddings.add_argument("dataset", type=Path)
    embeddings.add_argument("output", type=Path)
    embeddings.add_argument("--local-model", type=Path, help="local copy of the pinned HF snapshot")
    embeddings.add_argument("--device", choices=("mps", "cpu"), default="mps")
    embeddings.add_argument("--batch-size", type=int, default=8)
    gguf = commands.add_parser("record-gguf", help="attach metadata to external E5 candidate matrices")
    gguf.add_argument("dataset", type=Path)
    gguf.add_argument("output", type=Path)
    gguf.add_argument("model_file", type=Path)
    args = parser.parse_args()
    if args.command == "prepare":
        prepare(args.cache, args.output)
    elif args.command == "record-gguf":
        record_gguf(args.dataset, args.output, args.model_file)
    else:
        embed(args)


if __name__ == "__main__":
    main()
