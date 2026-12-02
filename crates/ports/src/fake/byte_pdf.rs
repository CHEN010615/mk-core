use std::sync::Arc;

use crate::{
    ByteSource, CancelToken, PageGeometry, PageText, PdfDocument, PdfExtractor, PortError, Result,
};

use super::check;

/// A seekable source backed by immutable bytes.
pub struct FakeByteSource(Vec<u8>);

impl FakeByteSource {
    pub fn new(bytes: Vec<u8>) -> Self {
        Self(bytes)
    }
}

impl ByteSource for FakeByteSource {
    fn size(&self) -> Result<u64> {
        Ok(self.0.len() as u64)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        if offset >= self.0.len() as u64 {
            return Ok(0);
        }
        let available = &self.0[offset as usize..];
        let n = buf.len().min(available.len());
        buf[..n].copy_from_slice(&available[..n]);
        Ok(n)
    }
}

#[derive(Clone)]
pub struct FakePage {
    pub geometry: PageGeometry,
    pub text: PageText,
}

/// The expected contents or open error for a PDF fixture.
pub enum FakePdf {
    /// Supply empty PageText records for pages with no text layer.
    Pages(Vec<FakePage>),
    Encrypted,
    Corrupted,
}

pub struct FakePdfExtractor(FakePdf);

impl FakePdfExtractor {
    pub fn new(fixture: FakePdf) -> Self {
        Self(fixture)
    }
}

impl PdfExtractor for FakePdfExtractor {
    fn open(&self, _: Arc<dyn ByteSource>) -> Result<Box<dyn PdfDocument>> {
        match &self.0 {
            FakePdf::Pages(pages) => Ok(Box::new(FakePdfDocument(pages.clone()))),
            FakePdf::Encrypted => Err(PortError::PdfEncrypted),
            FakePdf::Corrupted => Err(PortError::PdfCorrupted),
        }
    }

    fn extractor_version(&self) -> u32 {
        1
    }
}

struct FakePdfDocument(Vec<FakePage>);

impl PdfDocument for FakePdfDocument {
    fn page_count(&self) -> u32 {
        self.0
            .len()
            .try_into()
            .expect("fixture page count fits u32")
    }

    fn page_geometry(&self, page: u32) -> Result<PageGeometry> {
        Ok(self
            .0
            .get(page as usize)
            .ok_or(PortError::InvalidArgument)?
            .geometry)
    }

    fn extract_page(&self, page: u32, cancel: &CancelToken) -> Result<PageText> {
        check(cancel)?;
        let page = self
            .0
            .get(page as usize)
            .ok_or(PortError::InvalidArgument)?;
        let mut chars = Vec::with_capacity(page.text.chars.len());
        for record in &page.text.chars {
            check(cancel)?;
            chars.push(*record);
        }
        Ok(PageText {
            text: page.text.text.clone(),
            chars,
        })
    }
}
