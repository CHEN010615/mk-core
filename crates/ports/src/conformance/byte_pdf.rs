use std::sync::Arc;

use crate::{ByteSource, CancelToken, PageGeometry, PdfExtractor, PortError, Rect, Result};

use super::{require, SuiteResult};

/// The constructor opens a random-access source over the supplied fixture bytes.
pub fn byte_source_suite(make: impl Fn(&[u8]) -> Result<Box<dyn ByteSource>>) -> SuiteResult {
    let bytes = b"abcdefgh";
    let source = make(bytes)?;
    require(source.size()? == bytes.len() as u64, "byte source size")?;

    let mut buf = [0; 4];
    for (offset, expected) in [(3, b"defg"), (0, b"abcd")] {
        require(
            source.read_at(offset, &mut buf)? == expected.len() && buf == *expected,
            "random reads do not depend on the previous position",
        )?;
    }
    require(
        source.read_at(6, &mut buf)? == 2 && &buf[..2] == b"gh",
        "short read at EOF",
    )?;
    require(source.read_at(8, &mut buf)? == 0, "read at EOF")?;
    require(source.read_at(u64::MAX, &mut buf)? == 0, "read past EOF")
}

/// Documents an extractor backend supplies for the suite.
pub enum PdfCase {
    /// Two text pages with PDF_GEOMETRY and PDF_TEXT in page index order.
    Text,
    Encrypted,
    Corrupted,
    /// One valid page with no text layer.
    Textless,
}

pub struct PdfInput {
    pub extractor: Box<dyn PdfExtractor>,
    pub source: Arc<dyn ByteSource>,
}

const MEDIA_BOX: Rect = Rect {
    x: 0.0,
    y: 0.0,
    width: 612.0,
    height: 792.0,
};

pub const PDF_GEOMETRY: [PageGeometry; 2] = [
    PageGeometry {
        media_box: MEDIA_BOX,
        crop_box: MEDIA_BOX,
        rotation: 0,
    },
    PageGeometry {
        media_box: MEDIA_BOX,
        crop_box: Rect {
            x: 12.0,
            y: 24.0,
            width: 540.0,
            height: 720.0,
        },
        rotation: 90,
    },
];
pub const PDF_TEXT: [&str; 2] = [
    "The text on this page has enough glyphs for an extraction checkpoint. The geometry is expressed in PDF units.",
    "Deuxième page",
];

/// Builds one PDF fixture per case. The text fixture must exercise at least three checkpoints
/// in one page so the suite can request cancellation inside extraction.
pub fn pdf_suite(make: impl Fn(PdfCase) -> Result<PdfInput>) -> SuiteResult {
    let cancel = CancelToken::new();
    let sample = make(PdfCase::Text)?;
    let doc = sample.extractor.open(sample.source)?;
    require(doc.page_count() == 2, "PDF page count")?;
    for (page, (geometry, expected_text)) in PDF_GEOMETRY.into_iter().zip(PDF_TEXT).enumerate() {
        let page = page as u32;
        require(doc.page_geometry(page)? == geometry, "PDF page geometry")?;
        let text = doc.extract_page(page, &cancel)?;
        require(
            text.text == expected_text,
            "page text is extracted in logical order",
        )?;
        require(
            text.chars.len() == text.text.chars().count()
                && text
                    .chars
                    .iter()
                    .enumerate()
                    .all(|(i, glyph)| glyph.offset == i),
            "page character offsets are continuous",
        )?;
    }
    require(
        doc.extract_page(0, &CancelToken::at_check(3)) == Err(PortError::Cancelled),
        "cancellation while extracting one page",
    )?;
    for (case, expected, behavior) in [
        (
            PdfCase::Encrypted,
            PortError::PdfEncrypted,
            "encrypted PDF error",
        ),
        (
            PdfCase::Corrupted,
            PortError::PdfCorrupted,
            "corrupted PDF error",
        ),
    ] {
        let input = make(case)?;
        require(
            input.extractor.open(input.source).err() == Some(expected),
            behavior,
        )?;
    }
    let textless = make(PdfCase::Textless)?;
    let doc = textless.extractor.open(textless.source)?;
    let page = doc.extract_page(0, &cancel)?;
    require(
        doc.page_count() == 1 && page.text.is_empty() && page.chars.is_empty(),
        "valid PDF with no text layer",
    )
}
