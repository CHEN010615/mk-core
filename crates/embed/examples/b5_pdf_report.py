"""Report the two-layer B5 gate and retain exact edge sequences off-repo."""

import argparse
from collections import Counter
import json
from pathlib import Path

import numpy as np

from b5_pdf_reference import MODES, NFC_PAIRS, native_ids


def cosine(a, b):
    a, b = np.asarray(a, dtype=np.float64), np.asarray(b, dtype=np.float64)
    assert a.shape == b.shape
    value = float(np.dot(a, b) / (np.linalg.norm(a) * np.linalg.norm(b)))
    assert np.isfinite(value)
    return value


def stats(values):
    return dict(n=len(values), mean=float(np.mean(values)), min=min(values),
                p5=float(np.quantile(values, 0.05)), below_0999=sum(value < 0.999 for value in values))


def summarize(rows, mode):
    values = [row["cosine"][item] for row in rows if row["cosine"]
              for item in (MODES[1:] if mode == "both" else (mode,))]
    return stats(values) if values else None


def without_space_id(tail, trimmed):
    return tail[-2:-1] == [6] and tail[:-2] + tail[-1:] == trimmed


def vector_agreement(left, right):
    left, right = (np.asarray(vector, dtype=np.float32).astype(np.float64) for vector in (left, right))
    return dict(equal=np.array_equal(left, right), cosine=cosine(left, right),
                max_abs_delta=float(np.max(np.abs(left - right))))


def qwen_length_analysis(groups):
    analysis = {}
    for language in ("zh", "en", "mixed"):
        cases = sorted(groups.get(f"pdf-{language}", []),
                       key=lambda row: (len(row["hf_ids"]["body"]), row["id"]))
        midpoint = len(cases) // 2
        for name, rows in (("all", cases), ("shorter", cases[:midpoint]), ("longer", cases[midpoint:])):
            if not rows:
                continue
            lengths = {mode: [len(row["hf_ids"][mode]) for row in rows] for mode in MODES}
            analysis.setdefault(language, {})[name] = dict(
                tokens={mode: [min(values), max(values)] for mode, values in lengths.items()},
                cosine={mode: summarize(rows, mode) for mode in MODES[1:]},
            )
    return analysis


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    for name in ("reference", "actual", "output"):
        parser.add_argument(name, type=Path)
    parser.add_argument("--nfc-probe", nargs=2, type=Path, metavar=("PROBE", "GGUF"),
                        help="probe the candidate's NFC of the Qwen body before adding its fixed prefix")
    args = parser.parse_args()
    ref = json.loads(args.reference.read_text(encoding="utf-8"))
    actual = json.loads(args.actual.read_text(encoding="utf-8"))
    rows = ref["rows"]
    preprocessing = ref.get("preprocessing", "raw")
    if args.nfc_probe:
        assert ref["model"] == "qwen" and preprocessing == "raw"
        preprocessing = "historical-qwen-nfc-probe"
        prefixes = ("", ref["profile"]["document_prefix"], ref["profile"]["query_prefix"])
        for row, ids in zip(rows, native_ids(*args.nfc_probe, rows, prefixes, nfc=True), strict=True):
            row["gguf_ids"] = ids

    for row, measured in zip(rows, actual, strict=True):
        assert row["id"] == measured["id"]
        assert len(row["gguf_ids"]["body"]) == measured["body_tokens"], row["id"]
        if not row["measure"]:
            assert all(measured[mode] is None for mode in MODES[1:]), row["id"]
        row["status"] = "embedded" if row["measure"] else "InvalidArgument (document and query)"
        row["cosine"] = ({mode: cosine(row[mode], measured[mode]) for mode in MODES[1:]}
                         if row["measure"] else None)

    groups = {"pdf-all": [row for row in rows if row["layer"].startswith("pdf-")]}
    for row in rows:
        groups.setdefault(row["layer"], []).append(row)
    summary = {}
    for group, cases in groups.items():
        summary[group] = dict(rows=len(cases), ids={
            mode: sum(row["hf_ids"][mode] == row["gguf_ids"][mode] for row in cases) for mode in MODES
        }, cosine={mode: summarize(cases, mode) for mode in (*MODES[1:], "both")})

    tail_stats = {}
    if ref["model"] == "e5" and preprocessing == "raw":
        by_id = {row["id"]: (row, native) for row, native in zip(rows, actual, strict=True)}
        for tail in ("space", "newline", "space-newline"):
            pairs = [(row, *by_id[row["id"] + "-trimmed"], by_id[row["id"]][1])
                     for row in groups["pdf-all"] if row["tail"] == tail]
            tail_stats[tail] = {
                mode: dict(
                    hf_loses_last_space=sum(without_space_id(row["hf_ids"][mode], trim["hf_ids"][mode])
                                            for row, trim, _, _ in pairs),
                    gguf_same_ids=sum(row["gguf_ids"][mode] == trim["gguf_ids"][mode]
                                     for row, trim, _, _ in pairs),
                    hf_pair=stats([cosine(row[mode], trim[mode]) for row, trim, _, _ in pairs]),
                    gguf_pair=stats([cosine(native[mode], native_trim[mode])
                                     for _, _, native_trim, native in pairs]),
                    with_tail=stats([row["cosine"][mode] for row, _, _, _ in pairs]),
                    trimmed=stats([trim["cosine"][mode] for _, trim, _, _ in pairs]),
                ) for mode in MODES[1:]
            }

    edge_fields = ("id", "text", "hf_ids", "gguf_ids", "cosine", "status")
    if preprocessing == "nfc-rust-whitespace":
        edge_fields += ("prepared_text",)
    edges = [{key: row[key] for key in edge_fields}
             for row in rows if row["layer"] in ("legacy-edge", "nfc-control")]
    failures = [{"id": row["id"], "mode": mode, "cosine": score,
                 "same_ids": row["hf_ids"][mode] == row["gguf_ids"][mode]}
                for row in groups["pdf-all"] for mode, score in row["cosine"].items() if score < 0.999]
    report = dict(model=ref["model"], preprocessing=preprocessing,
                  groups=summary, tail=tail_stats, pdf_failures=failures,
                  pdf_failed_inputs=len({row["id"] for row in failures}), edges=edges)
    if ref["model"] == "qwen":
        report["pdf_length_analysis"] = qwen_length_analysis(groups)
    if preprocessing == "nfc-rust-whitespace":
        report["token_mismatches"] = [{key: row[key] for key in edge_fields}
                                      for row in rows if row["hf_ids"] != row["gguf_ids"]]
        measured_by_id = {row["id"]: row for row in actual}
        tested_by_id = {row["id"]: row for row in rows}
        report["canonical_pairs"] = []
        for ((first, _), (second, _)) in NFC_PAIRS:
            left, right = tested_by_id[first], tested_by_id[second]
            same_ids = {key: left[key] == right[key] for key in ("hf_ids", "gguf_ids")}
            vectors = {
                "hf": {mode: vector_agreement(left[mode], right[mode]) for mode in MODES[1:]},
                "core": {mode: vector_agreement(measured_by_id[first][mode], measured_by_id[second][mode])
                         for mode in MODES[1:]},
            }
            report["canonical_pairs"].append(dict(inputs=[first, second],
                                                  same_prepared_body=left["prepared_text"] == right["prepared_text"],
                                                  same_ids=same_ids, vectors=vectors))
    args.output.write_text(json.dumps(report, ensure_ascii=False, indent=2, allow_nan=False) + "\n", encoding="utf-8")
    print(ref["model"], preprocessing)
    for group, values in summary.items():
        print(group, values)
    print("normal-text failures by mode:", dict(Counter(item["mode"] for item in failures)))


if __name__ == "__main__":
    main()
