#!/usr/bin/env python3
"""Generate the small PDF fixtures with Python's standard library."""

import hashlib
import struct
from pathlib import Path


HERE = Path(__file__).resolve().parent
PADDING = bytes.fromhex(
    "28bf4e5e4e758a4164004e56fffa01082e2e00b6d0683e802f0ca9fe6453697a"
)


def digest(data):
    return hashlib.md5(data, usedforsecurity=False).digest()


def rc4(key, data):
    state = list(range(256))
    j = 0
    for i in range(256):
        j = (j + state[i] + key[i % len(key)]) % 256
        state[i], state[j] = state[j], state[i]
    i = j = 0
    result = bytearray()
    for value in data:
        i = (i + 1) % 256
        j = (j + state[i]) % 256
        state[i], state[j] = state[j], state[i]
        result.append(value ^ state[(state[i] + state[j]) % 256])
    return bytes(result)


def write(name, objects, user_password=None):
    # A bytes object encodes a dictionary. A one-tuple encodes a content stream.
    objects = list(objects)
    trailer = b""
    if user_password is not None:
        # Standard Security Handler R=2; the fixture deliberately uses legacy encryption.
        user = (user_password + PADDING)[:32]
        owner = rc4(digest((b"owner" + PADDING)[:32])[:5], user)
        permissions = -64
        identity = digest(name.encode())
        key = digest(user + owner + struct.pack("<i", permissions) + identity)[:5]
        objects.append(
            b"<< /Filter /Standard /V 1 /R 2 /P %d /O <%s> /U <%s> >>"
            % (permissions, owner.hex().encode(), rc4(key, PADDING).hex().encode())
        )
        trailer = b" /Encrypt %d 0 R /ID [<%s> <%s>]" % (
            len(objects), identity.hex().encode(), identity.hex().encode()
        )

    pdf = bytearray(b"%PDF-1.4\n%\x80\x80\x80\x80\n")
    offsets = []
    for i, obj in enumerate(objects, 1):
        if isinstance(obj, tuple):
            data, = obj
            if user_password is not None:
                data = rc4(digest(key + i.to_bytes(3, "little") + b"\0\0")[:10], data)
            obj = b"<< /Length %d >>\nstream\n" % len(data) + data + b"\nendstream"
        offsets.append(len(pdf))
        pdf.extend(b"%d 0 obj\n" % i + obj + b"\nendobj\n")
    xref = len(pdf)
    pdf.extend(b"xref\n0 %d\n0000000000 65535 f \n" % (len(objects) + 1))
    for offset in offsets:
        pdf.extend(b"%010d 00000 n \n" % offset)
    pdf.extend(
        b"trailer\n<< /Size %d /Root 1 0 R%s >>\nstartxref\n%d\n%%%%EOF\n"
        % (len(objects) + 1, trailer, xref)
    )
    (HERE / (name + ".pdf")).write_bytes(pdf)


CATALOG = b"<< /Type /Catalog /Pages 2 0 R >>"
RESOURCES = b" /Resources << /Font << /F1 5 0 R >> >>"
PAGE = b"<< /Type /Page /Parent 2 0 R"
GLYPHS = [(b"600 0 0 -200 600 750 d1 100 0 400 700 re f",), (b"300 0 0 0 0 0 d1",)]


def font(cmap, glyph):
    # Embedded Type 3 glyphs keep the box baseline independent of system fonts.
    return (
        b"<< /Type /Font /Subtype /Type3 /FontBBox [0 -200 600 750]"
        b" /FontMatrix [.001 0 0 .001 0 0] /CharProcs << /mark %d 0 R /space %d 0 R >>"
        b" /Encoding << /Type /Encoding /Differences [32 /space %s] >>"
        b" /FirstChar 32 /LastChar 232 /Widths [300 %s] /ToUnicode %d 0 R >>"
        % (glyph, glyph + 1, b"/mark " * 200, b"600 " * 200, cmap)
    )


def to_unicode(overrides=None):
    chars = {code: f"{code:04X}" for code in range(32, 127)}
    chars[232] = "00E8"
    if overrides is not None:
        chars.update(overrides)
    entries = "\n".join(f"<{code:02X}> <{value}>" for code, value in chars.items())
    return f"""/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CMapName /Synthetic def /CMapType 2 def
1 begincodespacerange
<00> <FF>
endcodespacerange
{len(chars)} beginbfchar
{entries}
endbfchar
endcmap CMapName currentdict /CMap defineresource pop end end""".encode()


ENGLISH = (
    b"The text on this page has enough glyphs for an extraction checkpoint. "
    b"The geometry is expressed in PDF units."
)
MORE_TEXT = b"Deuxi\\350me page"
STANDARD = [
    CATALOG,
    b"<< /Type /Pages /Kids [3 0 R 6 0 R] /Count 2 /MediaBox [0 0 612 792]"
    + RESOURCES + b" >>",
    PAGE + b" /Contents 4 0 R >>",
    (b"BT /F1 9 Tf 30 700 Td (" + ENGLISH + b") Tj ET",),
    font(8, 9),
    PAGE + b" /CropBox [12 24 552 744] /Rotate 90 /Contents 7 0 R >>",
    (b"BT /F1 9 Tf 30 700 Td (" + MORE_TEXT + b") Tj ET",),
    (to_unicode(),),
    *GLYPHS,
]
write("text", STANDARD)
write("encrypted", STANDARD, b"user")
write("owner-only", STANDARD, b"")
write("textless", [
    CATALOG,
    b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792] >>",
    PAGE + b" /Contents 4 0 R >>",
    (b"10 10 m 20 20 l S",),
])
(HERE / "corrupted.pdf").write_bytes(b"%PDF-1.4\nnot an object or a trailer\n")

LAYOUT = [
    CATALOG,
    b"<< /Type /Pages /Kids [3 0 R 7 0 R] /Count 2"
    b" /MediaBox [-25 -35 575 765] /CropBox [12 24 550 744] /Rotate 90"
    + RESOURCES + b" >>",
    PAGE + b" /Contents 4 0 R >>",
    (
        b"BT /F1 12 Tf 1 0 0 1 30 700 Tm (A) Tj 1 0 0 1 50 700 Tm (B C) Tj "
        b"1 0 0 1 30 665 Tm (DQZ) Tj 1 0 0 1 300 700 Tm (Right) Tj "
        b"1 0 0 1 -17 620 Tm (X) Tj ET",
    ),
    font(6, 9),
    (to_unicode({0x51: "D840DC00", 0x5A: "6F225B57"}),),
    PAGE + b" /MediaBox [-40 -50 550 710] /CropBox [10 20 540 700]"
    b" /Rotate -90 /Contents 8 0 R >>",
    (b"BT /F1 12 Tf 30 650 Td (E) Tj ET",),
    *GLYPHS,
]
write("layout", LAYOUT)
LAYOUT[5] = (to_unicode({0x51: "D840", 0x5A: "6F225B57"}),)
write("malformed", LAYOUT)
LAYOUT[2] = PAGE + b" /CropBox [12 24 550] /Contents 4 0 R >>"
LAYOUT[6] = PAGE + b" /MediaBox [-40 -50 550] /Contents 8 0 R >>"
write("invalid-boxes", LAYOUT)

write("unmapped-supplementary", [
    CATALOG,
    b"<< /Type /Pages /Kids [3 0 R] /Count 1 /MediaBox [0 0 612 792]"
    + RESOURCES + b" >>",
    PAGE + b" /Contents 4 0 R >>",
    (b"BT /F1 12 Tf 30 700 Td <4102000042> Tj ET",),
    b"<< /Type /Font /Subtype /Type0 /BaseFont /Probe /Encoding 6 0 R"
    b" /DescendantFonts [7 0 R] >>",
    (b"""/CIDInit /ProcSet findresource begin
12 dict begin
begincmap
/CMapName /MixedProbe def /CMapType 1 def
2 begincodespacerange
<00> <7f>
<020000> <0200ff>
endcodespacerange
3 begincidchar
<41> 1
<020000> 2
<42> 3
endcidchar
endcmap CMapName currentdict /CMap defineresource pop end end""",),
    b"<< /Type /Font /Subtype /CIDFontType2 /BaseFont /Probe"
    b" /CIDSystemInfo << /Registry (Adobe) /Ordering (Identity) /Supplement 0 >>"
    b" /DW 600 /CIDToGIDMap /Identity /FontDescriptor 8 0 R >>",
    b"<< /Type /FontDescriptor /FontName /Probe /Flags 4 /FontBBox [0 -200 600 750]"
    b" /ItalicAngle 0 /Ascent 750 /Descent -200 /CapHeight 700 /StemV 70 >>",
])
