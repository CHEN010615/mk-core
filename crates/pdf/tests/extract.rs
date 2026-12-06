use std::fmt::Write;
use std::io::ErrorKind;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

use mk_pdf::PdfiumExtractor;
use mk_ports::conformance::{pdf_suite, PdfCase, PdfInput, PDF_GEOMETRY, PDF_TEXT};
use mk_ports::fake::FakeByteSource;
use mk_ports::{ByteSource, CancelToken, PdfDocument, PdfExtractor, PortError, Rect, Result};

const TEXT: &[u8] = include_bytes!("fixtures/text.pdf");
const LAYOUT: &[u8] = include_bytes!("fixtures/layout.pdf");

fn source(bytes: &[u8]) -> Arc<dyn ByteSource> {
    Arc::new(FakeByteSource::new(bytes.to_vec()))
}

fn open(bytes: &[u8]) -> Box<dyn PdfDocument> {
    PdfiumExtractor.open(source(bytes)).expect("open fixture")
}

#[test]
fn native_pdf_conformance() {
    pdf_suite(|case| {
        let bytes = match case {
            PdfCase::Text => TEXT,
            PdfCase::Encrypted => include_bytes!("fixtures/encrypted.pdf"),
            PdfCase::Corrupted => include_bytes!("fixtures/corrupted.pdf"),
            PdfCase::Textless => include_bytes!("fixtures/textless.pdf"),
        };
        Ok(PdfInput {
            extractor: Box::new(PdfiumExtractor),
            source: source(bytes),
        })
    })
    .unwrap();
    assert_eq!(PdfiumExtractor.extractor_version(), 1);
}

struct ShortReader {
    bytes: FakeByteSource,
    failed: AtomicBool,
    fault: ReadFault,
}

enum ReadFault {
    Io,
    Panic,
    Oversize,
}

fn short_reader(fault: ReadFault) -> Arc<ShortReader> {
    Arc::new(ShortReader {
        bytes: FakeByteSource::new(TEXT.to_vec()),
        failed: AtomicBool::new(false),
        fault,
    })
}

impl ByteSource for ShortReader {
    fn size(&self) -> Result<u64> {
        self.bytes.size()
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if self.failed.load(Ordering::Relaxed) {
            return match self.fault {
                ReadFault::Io => Err(PortError::Io(ErrorKind::PermissionDenied)),
                ReadFault::Panic => panic!("synthetic read failure"),
                ReadFault::Oversize => Ok(buf.len() + 1),
            };
        }
        let length = buf.len().min(23);
        self.bytes.read_at(offset, &mut buf[..length])
    }
}

#[test]
fn short_reads_work_and_io_is_preserved_after_open() {
    let reader = short_reader(ReadFault::Io);
    let doc = PdfiumExtractor.open(reader.clone()).unwrap();
    assert_eq!(
        doc.extract_page(0, &CancelToken::new()).unwrap().text,
        PDF_TEXT[0]
    );
    reader.failed.store(true, Ordering::Relaxed);
    let cancelled = CancelToken::new();
    cancelled.cancel();
    assert_eq!(doc.extract_page(1, &cancelled), Err(PortError::Cancelled));
    assert_eq!(
        doc.extract_page(1, &CancelToken::new()),
        Err(PortError::Io(ErrorKind::PermissionDenied))
    );
    assert_eq!(
        PdfiumExtractor.open(reader.clone()).err(),
        Some(PortError::Io(ErrorKind::PermissionDenied))
    );
    reader.failed.store(false, Ordering::Relaxed);
    assert_eq!(
        doc.extract_page(0, &CancelToken::new()).unwrap().text,
        PDF_TEXT[0]
    );
}

#[test]
fn reader_panic_is_resumed_after_releasing_native_resources() {
    let reader = short_reader(ReadFault::Panic);
    let doc = PdfiumExtractor.open(reader.clone()).unwrap();
    reader.failed.store(true, Ordering::Relaxed);
    let failure = catch_unwind(AssertUnwindSafe(|| {
        doc.extract_page(1, &CancelToken::new())
    }))
    .unwrap_err();
    assert_eq!(
        failure.downcast_ref::<&str>(),
        Some(&"synthetic read failure")
    );
    drop(doc);

    let failure = catch_unwind(AssertUnwindSafe(|| PdfiumExtractor.open(reader)))
        .err()
        .expect("panic returned to caller");
    assert_eq!(
        failure.downcast_ref::<&str>(),
        Some(&"synthetic read failure")
    );
    assert_eq!(open(TEXT).page_count(), 2);
}

#[test]
fn reader_count_must_fit_the_requested_buffer() {
    let reader = short_reader(ReadFault::Oversize);
    reader.failed.store(true, Ordering::Relaxed);
    assert_eq!(
        PdfiumExtractor.open(reader).err(),
        Some(PortError::Internal)
    );
}

#[test]
fn only_owner_password_allows_text_extraction() {
    let doc = open(include_bytes!("fixtures/owner-only.pdf"));
    assert_eq!(
        doc.extract_page(0, &CancelToken::new()).unwrap().text,
        PDF_TEXT[0]
    );
}

#[test]
fn inherited_and_explicit_geometry_uses_original_user_space() {
    let doc = open(LAYOUT);
    let first = doc.page_geometry(0).unwrap();
    assert_eq!(
        first.media_box,
        Rect {
            x: -25.0,
            y: -35.0,
            width: 600.0,
            height: 800.0
        }
    );
    assert_eq!(
        first.crop_box,
        Rect {
            x: 12.0,
            y: 24.0,
            width: 538.0,
            height: 720.0
        }
    );
    assert_eq!(first.rotation, 90);

    let second = doc.page_geometry(1).unwrap();
    assert_eq!(
        second.media_box,
        Rect {
            x: -40.0,
            y: -50.0,
            width: 590.0,
            height: 760.0
        }
    );
    assert_eq!(
        second.crop_box,
        Rect {
            x: 10.0,
            y: 20.0,
            width: 530.0,
            height: 680.0
        }
    );
    assert_eq!(second.rotation, 270);
    assert_eq!(doc.page_geometry(2), Err(PortError::InvalidArgument));
}

#[test]
fn preserves_real_boxes_and_normalizes_generated_whitespace_at_scalar_offsets() {
    let doc = open(LAYOUT);
    let page = doc.extract_page(0, &CancelToken::new()).unwrap();
    let no_box = Rect {
        x: 0.0,
        y: 0.0,
        width: 0.0,
        height: 0.0,
    };
    assert!(page.text.contains("A B C\n"));
    assert!(page.text.contains("D𠀀漢字"));
    assert!(page.text.ends_with('X'));
    assert_eq!(page.chars.len(), page.text.chars().count());
    for (i, ch) in page.text.chars().enumerate() {
        let char_box = &page.chars[i];
        assert_eq!(char_box.offset, i);
        if ch == '\n' || i == 1 {
            assert_eq!(char_box.loose_box, no_box);
        } else {
            assert!(char_box.loose_box.width > 0.0);
            assert!(char_box.loose_box.height > 0.0);
        }
    }
    let supplementary = page.text.chars().position(|ch| ch == '𠀀').unwrap();
    assert_ne!(page.chars[supplementary].loose_box, no_box);
    assert_eq!(
        page.chars[supplementary + 1].loose_box,
        page.chars[supplementary + 2].loose_box
    );
}

#[test]
fn malformed_utf16_is_a_page_error() {
    let doc = open(include_bytes!("fixtures/malformed.pdf"));
    assert_eq!(
        doc.extract_page(0, &CancelToken::new()),
        Err(PortError::PdfCorrupted)
    );
    assert_eq!(doc.extract_page(1, &CancelToken::new()).unwrap().text, "E");
}

#[test]
fn mismatched_text_and_character_indices_is_a_page_error() {
    let doc = open(include_bytes!("fixtures/unmapped-supplementary.pdf"));
    assert_eq!(
        doc.extract_page(0, &CancelToken::new()),
        Err(PortError::PdfCorrupted)
    );
}

#[test]
fn incomplete_page_boxes_are_not_padded_with_zeroes() {
    let doc = open(include_bytes!("fixtures/invalid-boxes.pdf"));
    let first = doc.page_geometry(0).unwrap();
    assert_eq!(first.crop_box, first.media_box);
    assert_eq!(doc.page_geometry(1), Err(PortError::PdfCorrupted));
}

#[test]
fn supports_parallel_extraction() {
    std::thread::scope(|scope| {
        for _ in 0..4 {
            let doc = open(TEXT);
            scope.spawn(move || {
                assert_eq!(doc.page_geometry(1).unwrap(), PDF_GEOMETRY[1]);
                assert_eq!(
                    doc.extract_page(1, &CancelToken::new()).unwrap().text,
                    PDF_TEXT[1]
                );
            });
        }
    });
}

#[test]
fn matches_text_and_box_baselines() {
    for (pdf, expected) in [
        (TEXT, include_str!("fixtures/text.golden")),
        (LAYOUT, include_str!("fixtures/layout.golden")),
    ] {
        let doc = open(pdf);
        let mut actual = String::new();
        for i in 0..doc.page_count() {
            let page = doc.extract_page(i, &CancelToken::new()).unwrap();
            writeln!(actual, "{:?}", page.text).unwrap();
            for glyph in page.chars {
                let b = glyph.loose_box;
                writeln!(
                    actual,
                    "{} {:.2} {:.2} {:.2} {:.2}",
                    glyph.offset, b.x, b.y, b.width, b.height
                )
                .unwrap();
            }
        }
        assert_eq!(actual, expected);
    }
}
