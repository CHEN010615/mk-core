//! PDF text and page geometry extraction through the pinned static PDFium library.

mod ffi {
    include!(concat!(env!("OUT_DIR"), "/bindings.rs"));
}

use std::any::Any;
use std::cell::RefCell;
use std::ffi::{c_int, c_ulong, c_void};
use std::io::ErrorKind;
use std::panic::{catch_unwind, resume_unwind, AssertUnwindSafe};
use std::ptr::{self, NonNull};
use std::slice;
use std::sync::{Arc, Mutex, Once};

use mk_ports::{
    ByteSource, CancelToken, CharBox, PageGeometry, PageText, PdfDocument, PdfExtractor, PortError,
    Rect, Result,
};

use ffi::*;

static PDFIUM: Mutex<()> = Mutex::new(());
static INIT: Once = Once::new();

/// Extracts pages from a random-access PDF source.
pub struct PdfiumExtractor;

impl PdfExtractor for PdfiumExtractor {
    fn open(&self, source: Arc<dyn ByteSource>) -> Result<Box<dyn PdfDocument>> {
        let file_len = source.size()?;
        // PDFium's unsigned size field is returned internally as signed FX_FILESIZE.
        i64::try_from(file_len).map_err(|_| PortError::InvalidArgument)?;
        let access = SourceAccessOwner(Box::into_raw(Box::new(SourceAccess {
            source,
            failure: RefCell::new(None),
        })));
        let mut file = FileAccess {
            file_len,
            get_block: Some(read_block),
            context: access.0.cast(),
        };

        let lock = PDFIUM.lock().expect("PDFium lock poisoned");
        INIT.call_once(|| unsafe { FPDF_InitLibrary() });
        let raw = unsafe { FPDF_LoadCustomDocument(&mut file, ptr::null()) };
        if let Some(failure) = access.context().failure.take() {
            if !raw.is_null() {
                // PDFium can tolerate a failed read and still return a document.
                unsafe { FPDF_CloseDocument(raw) };
            }
            drop(lock);
            return failure.raise();
        }

        let document = NonNull::new(raw).ok_or_else(|| {
            // The native error is only meaningful immediately after the failing call.
            match unsafe { FPDF_GetLastError() } {
                error if error == c_ulong::from(FPDF_ERR_PASSWORD) => PortError::PdfEncrypted,
                _ => PortError::PdfCorrupted,
            }
        })?;
        let count = unsafe { FPDF_GetPageCount(document.as_ptr()) };
        let count = u32::try_from(count).expect("PDFium page count is nonnegative");
        Ok(Box::new(Document {
            document,
            access,
            count,
        }))
    }

    fn extractor_version(&self) -> u32 {
        1
    }
}

struct SourceAccess {
    source: Arc<dyn ByteSource>,
    failure: RefCell<Option<ReadFailure>>,
}

// PDFium keeps a pointer to the context after open, so ownership must travel
// without moving a Box or creating a mutable reference to the allocation.
struct SourceAccessOwner(*mut SourceAccess);

impl SourceAccessOwner {
    fn context(&self) -> &SourceAccess {
        unsafe { &*self.0 }
    }
}

impl Drop for SourceAccessOwner {
    fn drop(&mut self) {
        unsafe { drop(Box::from_raw(self.0)) };
    }
}

impl SourceAccess {
    fn failed(&self) -> bool {
        self.failure.borrow().is_some()
    }
}

enum ReadFailure {
    Error(PortError),
    Panic(Box<dyn Any + Send>),
}

impl ReadFailure {
    fn raise<T>(self) -> Result<T> {
        match self {
            Self::Error(error) => Err(error),
            Self::Panic(payload) => resume_unwind(payload),
        }
    }
}

unsafe extern "C" fn read_block(
    context: *mut c_void,
    position: c_ulong,
    buffer: *mut u8,
    size: c_ulong,
) -> c_int {
    // The context outlives the document, access is serialized, and PDFium
    // guarantees a writable non-null buffer within the signed file size.
    let access = unsafe { &*context.cast::<SourceAccess>() };
    if access.failed() {
        return 0;
    }
    let length = usize::try_from(size).expect("native buffer fits address space");
    // PDFium may hand us uninitialized storage. ByteSource takes initialized bytes.
    unsafe { ptr::write_bytes(buffer, 0, length) };
    let mut rest = unsafe { slice::from_raw_parts_mut(buffer, length) };
    let mut offset = position;
    while !rest.is_empty() {
        // A Rust panic must leave the callback as a failed C read. Resume it
        // only after cleanup and after releasing the global PDFium lock.
        let result = catch_unwind(AssertUnwindSafe(|| access.source.read_at(offset, rest)));
        let failure = match result {
            // An EOF before the declared size is a failed read.
            Ok(Ok(0)) => ReadFailure::Error(PortError::Io(ErrorKind::UnexpectedEof)),
            Ok(Ok(read)) if read <= rest.len() => {
                offset += read as c_ulong;
                rest = &mut rest[read..];
                continue;
            }
            // A safe ByteSource can violate the count contract. Never slice
            // past the native buffer or panic across this boundary.
            Ok(Ok(_)) => ReadFailure::Error(PortError::Internal),
            Ok(Err(error)) => ReadFailure::Error(error),
            Err(payload) => ReadFailure::Panic(payload),
        };
        access.failure.replace(Some(failure));
        return 0;
    }
    1
}

struct Document {
    document: NonNull<DocumentOpaque>,
    access: SourceAccessOwner,
    count: u32,
}

// SAFETY: PDFium handles are usable across threads with serialized calls.
// The callback context remains at a stable address even when the handle moves.
unsafe impl Send for Document {}

impl Document {
    fn with_page<T>(
        &self,
        page: u32,
        cancel: Option<&CancelToken>,
        operation: impl FnOnce(PageHandle) -> Result<T>,
    ) -> Result<T> {
        if page >= self.count {
            return Err(PortError::InvalidArgument);
        }
        let lock = PDFIUM.lock().expect("PDFium lock poisoned");
        if let Some(cancel) = cancel {
            check_cancel(cancel)?;
        }
        let raw = unsafe { FPDF_LoadPage(self.document.as_ptr(), page as c_int) };
        let page = NonNull::new(raw).map(Page);
        let access = self.access.context();
        let result = match (page.as_ref(), access.failed()) {
            (Some(page), false) => operation(page.0.as_ptr()),
            _ => Err(PortError::PdfCorrupted),
        };
        drop(page);
        let failure = access.failure.take();
        drop(lock);
        match failure {
            Some(failure) => failure.raise(),
            None => result,
        }
    }
}

impl Drop for Document {
    fn drop(&mut self) {
        let _lock = PDFIUM.lock().expect("PDFium lock poisoned");
        unsafe { FPDF_CloseDocument(self.document.as_ptr()) };
    }
}

struct Page(NonNull<PageOpaque>);

impl Drop for Page {
    fn drop(&mut self) {
        unsafe { FPDF_ClosePage(self.0.as_ptr()) };
    }
}

struct TextPage(NonNull<TextPageOpaque>);

impl Drop for TextPage {
    fn drop(&mut self) {
        unsafe { FPDFText_ClosePage(self.0.as_ptr()) };
    }
}

impl PdfDocument for Document {
    fn page_count(&self) -> u32 {
        self.count
    }

    fn page_geometry(&self, page: u32) -> Result<PageGeometry> {
        self.with_page(page, None, |page| {
            let media_box = page_box(FPDFPage_GetMediaBox, page).ok_or(PortError::PdfCorrupted)?;
            let crop_box = page_box(FPDFPage_GetCropBox, page).unwrap_or(media_box);
            let rotation = unsafe { FPDFPage_GetRotation(page) };
            if !(0..=3).contains(&rotation) {
                return Err(PortError::PdfCorrupted);
            }
            Ok(PageGeometry {
                media_box,
                crop_box,
                rotation: rotation as u16 * 90,
            })
        })
    }

    fn extract_page(&self, page: u32, cancel: &CancelToken) -> Result<PageText> {
        check_cancel(cancel)?;
        self.with_page(page, Some(cancel), |page| extract_text(page, cancel))
    }
}

type BoxGetter =
    unsafe extern "C" fn(PageHandle, *mut f32, *mut f32, *mut f32, *mut f32) -> PdfBool;

fn page_box(get_box: BoxGetter, page: PageHandle) -> Option<Rect> {
    let (mut left, mut bottom, mut right, mut top) = (0.0, 0.0, 0.0, 0.0);
    let success = unsafe { get_box(page, &mut left, &mut bottom, &mut right, &mut top) };
    (success != 0).then(|| rect(left, bottom, right, top))
}

fn rect(left: f32, bottom: f32, right: f32, top: f32) -> Rect {
    Rect {
        x: left.min(right),
        y: bottom.min(top),
        width: (right - left).abs(),
        height: (top - bottom).abs(),
    }
}

fn check_cancel(cancel: &CancelToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(PortError::Cancelled);
    }
    Ok(())
}

fn extract_text(page: PageHandle, cancel: &CancelToken) -> Result<PageText> {
    let text = NonNull::new(unsafe { FPDFText_LoadPage(page) })
        .map(TextPage)
        .ok_or(PortError::PdfCorrupted)?;
    check_cancel(cancel)?;
    let raw = text.0.as_ptr();
    let count = unsafe { FPDFText_CountChars(raw) };
    if !(0..c_int::MAX).contains(&count) {
        return Err(PortError::PdfCorrupted);
    }

    let mut result = PageText {
        text: String::new(),
        chars: Vec::new(),
    };
    if count == 0 {
        return Ok(result);
    }

    let mut units = vec![0; count as usize + 1];
    let written = unsafe { FPDFText_GetText(raw, 0, count, units.as_mut_ptr()) };
    if !(1..=count + 1).contains(&written) || units[written as usize - 1] != 0 {
        return Err(PortError::PdfCorrupted);
    }
    // PDFium's UCS-2 conversion can omit a supplementary wchar_t while
    // leaving it in the native text index. Then glyphs would be misaligned.
    if unsafe { FPDFText_GetCharIndexFromTextIndex(raw, written - 1) } != -1 {
        return Err(PortError::PdfCorrupted);
    }
    units.truncate(written as usize - 1);

    let mut index = 0;
    let mut generated_cr = false;
    for (offset, scalar) in char::decode_utf16(units.into_iter().map(u16::from_le)).enumerate() {
        if offset % 256 == 0 {
            check_cancel(cancel)?;
        }
        let mut scalar = scalar.map_err(|_| PortError::PdfCorrupted)?;
        let mut glyph = glyph_box(raw, index)?;
        index += 1;
        if scalar.len_utf16() == 2 {
            glyph = match (glyph, glyph_box(raw, index)?) {
                (Some(a), Some(b)) => Some(union(a, b)),
                (a, b) => a.or(b),
            };
            index += 1;
        }
        let generated = glyph.is_none();
        if generated && scalar == '\n' && generated_cr {
            generated_cr = false;
            continue;
        }
        generated_cr = generated && scalar == '\r';
        if generated_cr {
            scalar = '\n';
        }
        result.text.push(scalar);
        result.chars.push(CharBox {
            offset: result.chars.len(),
            loose_box: glyph.unwrap_or(Rect {
                x: 0.0,
                y: 0.0,
                width: 0.0,
                height: 0.0,
            }),
        });
    }
    Ok(result)
}

fn glyph_box(text: TextPageHandle, index: c_int) -> Result<Option<Rect>> {
    let index = unsafe { FPDFText_GetCharIndexFromTextIndex(text, index) };
    match unsafe { FPDFText_IsGenerated(text, index) } {
        1 => Ok(None),
        0 => {
            let mut bounds = NativeRect {
                left: 0.0,
                bottom: 0.0,
                right: 0.0,
                top: 0.0,
            };
            if unsafe { FPDFText_GetLooseCharBox(text, index, &mut bounds) } == 0 {
                return Err(PortError::PdfCorrupted);
            }
            Ok(Some(rect(
                bounds.left,
                bounds.bottom,
                bounds.right,
                bounds.top,
            )))
        }
        _ => Err(PortError::PdfCorrupted),
    }
}

fn union(a: Rect, b: Rect) -> Rect {
    rect(
        a.x.min(b.x),
        a.y.min(b.y),
        (a.x + a.width).max(b.x + b.width),
        (a.y + a.height).max(b.y + b.height),
    )
}
