//! Shared synchronous interfaces between the core implementation crates (api-v0 §15).
//!
//! Callers own scheduling and run blocking inference, extraction and network I/O away
//! from the UI thread. The testing feature exposes Fakes and reusable contract suites.

use std::path::Path;
use std::sync::Arc;

mod cancel;
mod error;
mod types;

#[cfg(feature = "testing")]
pub mod conformance;
#[cfg(feature = "testing")]
pub mod fake;

pub use cancel::CancelToken;
pub use error::{EmbeddingFailure, PortError, Result};
pub use types::*;

/// Random access to a private PDF copy.
pub trait ByteSource: Send + Sync {
    fn size(&self) -> Result<u64>;

    /// Reads up to buf.len() bytes, returning zero at or beyond EOF.
    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize>;
}

pub trait PdfExtractor: Send + Sync {
    fn open(&self, source: Arc<dyn ByteSource>) -> Result<Box<dyn PdfDocument>>;

    /// Version of the extraction rules, used to decide when to rebuild.
    fn extractor_version(&self) -> u32;
}

pub trait PdfDocument: Send {
    fn page_count(&self) -> u32;

    /// Pages are zero-based.
    fn page_geometry(&self, page: u32) -> Result<PageGeometry>;

    /// Extracts one page and checks cancellation while processing its glyphs.
    fn extract_page(&self, page: u32, cancel: &CancelToken) -> Result<PageText>;
}

pub trait Embedder: Send + Sync {
    fn profile(&self) -> EmbeddingProfile;

    /// Produces one unit vector per input in order. Checks cancellation between batches.
    fn embed_documents(&self, texts: &[&str], cancel: &CancelToken) -> Result<Vec<Vector>>;
    fn embed_query(&self, text: &str, cancel: &CancelToken) -> Result<Vector>;

    /// Token count for validating the model's length limit.
    fn count_tokens(&self, text: &str) -> usize;
}

pub trait EmbedderFactory: Send + Sync {
    /// Loading another model leaves previously loaded handles usable.
    fn load(&self, descriptor: &ModelDescriptor, model_file: &Path) -> Result<Arc<dyn Embedder>>;
}

pub trait IndexStore: Send + Sync {
    fn put_chunks(&self, doc: &DocId, chunks: &[Chunk]) -> Result<()>;

    /// Vectors correspond to the document's chunks in their stored order.
    fn put_vectors(
        &self,
        doc: &DocId,
        profile: &EmbeddingProfile,
        vectors: &[Vector],
    ) -> Result<()>;
    fn vector_profiles(&self, doc: &DocId) -> Result<Vec<EmbeddingProfile>>;
    fn delete_vectors(&self, profile: &EmbeddingProfile) -> Result<()>;
    fn delete_document(&self, doc: &DocId) -> Result<()>;

    /// Returns up to k matches in descending score order, restricted to docs and profile.
    fn search_vector(
        &self,
        profile: &EmbeddingProfile,
        v: &Vector,
        k: usize,
        docs: &DocSet,
        cancel: &CancelToken,
    ) -> Result<Vec<IndexHit>>;

    /// Returns up to k matches in descending score order, restricted to docs.
    fn search_lexical(
        &self,
        q: &str,
        k: usize,
        docs: &DocSet,
        cancel: &CancelToken,
    ) -> Result<Vec<IndexHit>>;

    /// Returns the existing chunks in request order.
    fn get_chunks(&self, ids: &[ChunkId]) -> Result<Vec<Chunk>>;
    fn format_version(&self) -> u32;
}

pub trait ChatClient: Send + Sync {
    fn stream(
        &self,
        endpoint: &Endpoint,
        request: ChatRequest,
        cancel: &CancelToken,
    ) -> Result<Box<dyn ChatEventStream>>;
}
