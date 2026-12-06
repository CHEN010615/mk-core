"""Create a fixed 150-chunk PDF-style corpus from two Gutenberg texts."""

import argparse
from hashlib import file_digest
import json
from pathlib import Path
import re
import textwrap
import unicodedata


SOURCES = {
    "zh": ("23950", "ed422e10c16c19af7ca7b09ca0320012e60776b3d7cb054769b8f7d9a19aea7d", "第一回："),
    "en": ("77416", "bc8ca79746fe1b7b2ad3bdc2bcb0f4b979b7ff10194201cfb4fb3ed2940e3953", "\nCHAPTER I.\n"),
}
TAILS = {"none": "", "space": " ", "newline": "\n", "space-newline": " \n"}


def read_book(root, language):
    number, digest, start = SOURCES[language]
    path = root / f"{number}.txt"
    with path.open("rb") as source:
        assert file_digest(source, "sha256").hexdigest() == digest, path
    story = path.read_text(encoding="utf-8-sig").split(start, 1)[1]
    story = story.split("*** END OF THE PROJECT GUTENBERG EBOOK", 1)[0]
    # PDF layout is reapplied below, independently of Gutenberg's line widths.
    return ("" if language == "zh" else " ").join(story.split())


def excerpt(book, ordinal, length, language):
    start = (ordinal + 1) * len(book) // 101
    if language == "en":
        start = book.index(" ", start) + 1
        end = book.rindex(" ", start, start + length + 1)
    else:
        end = start + length
    return book[start:end]


def layout(text, language):
    if language == "zh":
        lines = [text[i:i + 38] for i in range(0, len(text), 38)]
        lines[1] = "  " + lines[1]  # A paragraph indent in extracted text.
    else:
        lines = textwrap.wrap(text, width=67, break_long_words=False, break_on_hyphens=False)
        # Carry part of the first sufficiently long line-end word onto the next line.
        for i, line in enumerate(lines[:-1]):
            match = re.search(r"\b([A-Za-z]{8,})$", line)
            if match:
                word = match[1]
                lines[i] = line[:match.start()] + word[:4] + "-"
                lines[i + 1] = word[4:] + " " + lines[i + 1]
                break
        lines[1] = lines[1].replace(" ", "  ", 1)
    lines[0] += " "  # A line-end blank inside the chunk.
    return "\n".join(lines)


def main():
    parser = argparse.ArgumentParser(description=__doc__)
    parser.add_argument("sources", type=Path)
    parser.add_argument("corpus", type=Path)
    args = parser.parse_args()
    zh, en = (read_book(args.sources, language) for language in ("zh", "en"))
    tails = tuple(TAILS.items())

    rows = []
    for group in ("zh", "en", "mixed"):
        for i in range(50):
            if group == "mixed":
                text = layout(excerpt(zh, 2 * i + 1, 180, "zh"), "zh") + "\n\n" + layout(
                    excerpt(en, 2 * i + 1, 200, "en"), "en"
                )
            else:
                book = zh if group == "zh" else en
                text = layout(excerpt(book, 2 * i, 340 + (i % 7) * 18, group), group)
            assert " \n" in text and "  " in text
            tail, suffix = tails[i % len(tails)]
            text += suffix
            assert 300 <= len(text) <= 480, (group, i, len(text))
            assert sum(len(unicodedata.normalize("NFKD", char)) for char in text) <= 499
            rows.append({"id": f"pdf-{group}-{i:02d}", "layer": f"pdf-{group}", "tail": tail, "text": text})

    assert len({row["text"] for row in rows}) == 150
    assert any(re.search(r"[a-zA-Z]-\n[a-zA-Z]", row["text"]) for row in rows)
    assert any(re.search(r"[，。！？；：]", row["text"]) for row in rows)
    args.corpus.write_text(json.dumps(rows, ensure_ascii=False, indent=2) + "\n", encoding="utf-8")


if __name__ == "__main__":
    main()
