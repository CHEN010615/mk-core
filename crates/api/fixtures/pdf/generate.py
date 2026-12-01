"""Regenerate the Fake PDF, measured passage locations, and highlight evidence."""

import json
import sys
from hashlib import sha256
from pathlib import Path
from tempfile import TemporaryDirectory

import pypdfium2 as pdfium
from fontTools.subset import Subsetter
from fontTools.ttLib import TTFont as VariableFont
from fontTools.varLib.instancer import instantiateVariableFont
from PIL import ImageDraw
from reportlab.pdfbase import pdfmetrics
from reportlab.pdfbase.ttfonts import TTFont
from reportlab.pdfgen.canvas import Canvas


EVIDENCE = {
    0: ("普通页 · 跨行片段", "ordinary-multiline.png"),
    1: ("顺时针旋转 90°", "rotated.png"),
    2: ("裁剪框原点 (36, 48)", "offset-crop.png"),
}
FONT_SHA256 = "d68bafcb48a2707749396aa12bbbd833cb70401f3a9a689fd2902c7e0d295964"
WIDTH, HEIGHT = 504, 252
OFFSET_CROP = (36, 48, 540, 300)
SCALE = 2


def generate_pdf(path, font_path, passages):
    pdf = Canvas(str(path), pagesize=(WIDTH, HEIGHT), invariant=1)
    pdf.setTitle("MineKnowledge Fake")
    with VariableFont(font_path, recalcTimestamp=False) as variable_font:
        subset = Subsetter()
        subset.populate(text="".join(
            ["MineKnowledge / Fake 0123456789 检索片段"]
            + [title for title, _ in EVIDENCE.values()]
            + [line for _, *lines in passages for line in lines]
        ))
        subset.subset(variable_font)
        with TemporaryDirectory() as temporary:
            static_font = Path(temporary) / "NotoSansSC-Regular.ttf"
            instantiateVariableFont(variable_font, {"wght": 400}).save(static_font)
            pdfmetrics.registerFont(TTFont("NotoSansSC", static_font))

    for page, *lines in sorted(passages):
        pdf.setPageRotation(90 if page == 1 else 0)
        pdf.setPageSize((576, 348) if page == 2 else (WIDTH, HEIGHT))
        pdf.setCropBox(OFFSET_CROP if page == 2 else None)
        if page == 1:
            # Counter-rotate the content so the text is upright in the viewer.
            pdf.transform(0, 1, -1, 0, HEIGHT, 0)
        elif page == 2:
            pdf.translate(*OFFSET_CROP[:2])

        pdf.setFont("NotoSansSC", 12)
        pdf.setFillColorRGB(0.30, 0.33, 0.37)
        pdf.drawString(42, 207, "MineKnowledge / Fake")
        pdf.drawRightString(WIDTH - 42, 207, f"{page + 1:02d} / {len(passages)}")
        pdf.setFont("NotoSansSC", 24)
        title = EVIDENCE[page][0] if page in EVIDENCE else "检索片段"
        pdf.drawString(42, 169, title)
        pdf.setStrokeColorRGB(0.84, 0.86, 0.89)
        pdf.line(42, 148, WIDTH - 42, 148)

        pdf.setFont("NotoSansSC", 16)
        pdf.setFillColorRGB(0.10, 0.23, 0.42)
        for line, y in zip(lines, (110, 80), strict=True):
            assert pdf.stringWidth(line) <= WIDTH - 84, line
            pdf.drawString(42, y, line)
        pdf.showPage()
    pdf.save()


def rect(left, bottom, right, top):
    return dict(x=left, y=bottom, width=right - left, height=top - bottom)


def measure_line(text_page, extracted, line):
    assert extracted.count(line) == 1, (line, extracted)
    start = extracted.index(line)
    boxes = [
        text_page.get_charbox(index, loose=True)
        for index in range(start, start + len(line))
        if not extracted[index].isspace()
    ]
    left, bottom, right, top = zip(*boxes, strict=True)
    return min(left), min(bottom), max(right), max(top)


def normalize(box, crop, rotation):
    left, bottom, right, top = box
    crop_left, crop_bottom, crop_right, crop_top = crop
    width, height = crop_right - crop_left, crop_top - crop_bottom
    if rotation == 90:
        return rect(
            (bottom - crop_bottom) / height, (left - crop_left) / width,
            (top - crop_bottom) / height, (right - crop_left) / width,
        )
    assert rotation == 0
    return rect(
        (left - crop_left) / width, (crop_top - top) / height,
        (right - crop_left) / width, (crop_top - bottom) / height,
    )


def measure_passage(page, page_index, lines, evidence_dir):
    media_left, media_bottom, *_ = page.get_mediabox()
    crop = page.get_cropbox()
    rotation = page.get_rotation()
    assert rotation == (90 if page_index == 1 else 0)
    assert crop == (OFFSET_CROP if page_index == 2 else page.get_mediabox())

    text_page = page.get_textpage()
    extracted = "".join(
        chr(pdfium.raw.FPDFText_GetUnicode(text_page, index))
        for index in range(text_page.count_chars())
    )
    boxes = [measure_line(text_page, extracted, line) for line in lines]
    display_rects = [normalize(box, crop, rotation) for box in boxes]
    bitmap = page.render(scale=SCALE)
    image = bitmap.to_pil().convert("RGB")
    width, height = image.size
    assert (width, height) == (WIDTH * SCALE, HEIGHT * SCALE)

    converter = bitmap.get_posconv(page)
    projected = []
    for (left, bottom, right, top), display in zip(boxes, display_rects, strict=True):
        x0 = display["x"] * width
        y0 = display["y"] * height
        x1 = x0 + display["width"] * width
        y1 = y0 + display["height"] * height
        assert 0 <= x0 < x1 <= width and 0 <= y0 < y1 <= height
        first = converter.to_bitmap(left, bottom)
        second = converter.to_bitmap(right, top)
        expected = (
            min(first[0], second[0]), min(first[1], second[1]),
            max(first[0], second[0]), max(first[1], second[1]),
        )
        assert all(abs(a - b) <= 1 for a, b in zip((x0, y0, x1, y1), expected, strict=True))
        projected.append((x0, y0, x1, y1))

    glyphs = [
        (index % width, index // width)
        for index, (red, _, blue) in enumerate(image.get_flattened_data())
        if blue - red >= 40
    ]
    assert all(
        any(x0 - 2 <= x <= x1 + 2 and y0 - 2 <= y <= y1 + 2 for x0, y0, x1, y1 in projected)
        for x, y in glyphs
    ), page_index
    draw = ImageDraw.Draw(image, "RGBA")
    for x0, y0, x1, y1 in projected:
        assert any(x0 <= x <= x1 and y0 <= y <= y1 for x, y in glyphs), page_index
        draw.rectangle((x0, y0, x1, y1), fill=(255, 198, 56, 72), outline=(173, 108, 0, 255))
    if page_index in EVIDENCE:
        image.save(evidence_dir / EVIDENCE[page_index][1])

    return {
        "page": page_index,
        "rects": [
            rect(left - media_left, bottom - media_bottom, right - media_left, top - media_bottom)
            for left, bottom, right, top in boxes
        ],
        "crop_box": rect(
            crop[0] - media_left, crop[1] - media_bottom,
            crop[2] - media_left, crop[3] - media_bottom,
        ),
        "rotation": rotation,
        "display_rects": display_rects,
    }


def main():
    font_path = Path(sys.argv[1])
    assert sha256(font_path.read_bytes()).hexdigest() == FONT_SHA256
    directory = Path(__file__).resolve().parent
    path = directory / "sample.pdf"
    passages_path = directory / "passages.json"
    passages = json.loads(passages_path.read_text(encoding="utf-8"))
    lines = []
    for entry in passages:
        text = entry["text"]
        line_break = entry["line_break"]
        lines.append((entry["location"]["page"], text[:line_break], text[line_break:]))
    generate_pdf(path, font_path, lines)
    with pdfium.PdfDocument(path) as document:
        assert len(document) == len(passages)
        for entry, (page, *page_lines) in zip(passages, lines, strict=True):
            entry["location"] = measure_passage(document[page], page, page_lines, directory)
    passages_path.write_text(
        json.dumps(passages, ensure_ascii=False, indent=2) + "\n", encoding="utf-8"
    )


if __name__ == "__main__":
    main()
