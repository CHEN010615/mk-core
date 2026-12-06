//! Shared synchronous interfaces between the core implementation crates (api-v0 §15).
//!
//! Callers own scheduling and run blocking inference, extraction and network I/O away
//! from the UI thread. The testing feature exposes Fakes and reusable contract suites.

use std::path::Path;
use std::sync::Arc;

mod cancel;
mod error;
pub mod status;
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
    /// Opens a source whose PDF signature was checked by the domain.
    /// A required password returns [`PortError::PdfEncrypted`]. Other PDF parsing
    /// failures return [`PortError::PdfCorrupted`]. Propagate [`PortError::Io`]
    /// from [`ByteSource::read_at`] unchanged.
    ///
    /// The domain checks the leading `%PDF-` marker and reports `NotPdf` if absent.
    /// It also checks for an empty text layer across all pages.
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

/// Accepts raw body text. The embedder preprocesses it according to
/// [`EmbeddingProfile::preprocessing_version`] before prepending the document or query
/// prefix unchanged.
/// Both embedding methods return [`PortError::InvalidArgument`] if the preprocessed
/// body is empty or exceeds [`EmbeddingProfile::max_tokens`], without truncation.
pub trait Embedder: Send + Sync {
    fn profile(&self) -> EmbeddingProfile;

    /// Produces one unit vector per input in order. Checks cancellation between batches.
    fn embed_documents(&self, texts: &[&str], cancel: &CancelToken) -> Result<Vec<Vector>>;
    fn embed_query(&self, text: &str, cancel: &CancelToken) -> Result<Vector>;

    /// Counts tokens in the preprocessed body, excluding prefixes and special tokens.
    fn count_tokens(&self, text: &str) -> usize;
}

pub trait EmbedderFactory: Send + Sync {
    /// Loading another model leaves previously loaded handles usable.
    /// Returns [`PortError::InvalidArgument`] if `descriptor.profile.preprocessing_version`
    /// is unsupported.
    fn load(&self, descriptor: &ModelDescriptor, model_file: &Path) -> Result<Arc<dyn Embedder>>;
}

pub trait IndexStore: Send + Sync {
    /// Atomically replaces a document's chunks and lexical index entries, removing its
    /// vectors under every embedding profile. An error leaves the previous state intact.
    /// An empty slice returns [`PortError::InvalidArgument`].
    fn put_chunks(&self, doc: &DocId, chunks: &[Chunk]) -> Result<()>;

    /// Returns all chunks in their original write order. An unknown document returns
    /// [`PortError::InvalidArgument`].
    fn document_chunks(&self, doc: &DocId) -> Result<Vec<Chunk>>;

    /// Atomically replaces all vectors for this document and profile. Vectors correspond
    /// to chunks in their stored order. A mismatched count or dimension returns
    /// [`PortError::InvalidArgument`]. An error preserves the existing vectors.
    /// Repeating the same write leaves the same result.
    fn put_vectors(
        &self,
        doc: &DocId,
        profile: &EmbeddingProfile,
        vectors: &[Vector],
    ) -> Result<()>;
    /// Lists only profiles with a complete vector set for the document.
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
    ///
    /// Treats the query as literal user input and escapes any FTS syntax. Normalize both
    /// the query and chunk text with NFKC, then lowercase. Split on whitespace,
    /// punctuation and symbols, and at boundaries between Han, kana or Hangul and
    /// other scripts. Match Latin letters and digits as whole words without stemming.
    /// Split CJK runs of at least three scalars into overlapping trigrams. Shorter
    /// runs are contiguous substring queries.
    ///
    /// A match on any query term recalls a chunk. Score by relevance (negated BM25
    /// for a BM25 index) and rank more matched terms higher. Scores are comparable
    /// only within the same call. A query with no searchable terms returns no hits.
    /// Map each match back to a range in the original chunk text and merge adjacent
    /// or overlapping ranges.
    fn search_lexical(
        &self,
        q: &str,
        k: usize,
        docs: &DocSet,
        cancel: &CancelToken,
    ) -> Result<Vec<IndexHit>>;

    /// Returns the existing chunks in request order, skipping missing IDs.
    fn get_chunks(&self, ids: &[ChunkId]) -> Result<Vec<Chunk>>;

    /// Index format version, including the lexical normalization and tokenization rules.
    fn format_version(&self) -> u32;
}

pub trait ChatClient: Send + Sync {
    /// Returns connection, TLS and non-success HTTP status errors from this call.
    /// Once the response headers arrive, the stream reports disconnects, provider
    /// events containing errors and invalid responses through [`ChatEventStream::next`].
    ///
    /// [`Endpoint::timeout`] limits connection time and idle time between received data.
    /// If an open stream is cancelled, a pending or subsequent `next` must close the connection
    /// and return [`PortError::Cancelled`] within 100 ms even when the server sends no data.
    fn stream(
        &self,
        endpoint: &Endpoint,
        request: ChatRequest,
        cancel: &CancelToken,
    ) -> Result<Box<dyn ChatEventStream>>;
}

/// Blocking transfer of a model file. The caller owns mirror selection and checksum verification.
pub trait Downloader: Send + Sync {
    /// Writes the contents of `url` to `dest`. Resume a partial file with a Range
    /// request from its existing length. If the server replies with 200, truncate
    /// the destination and write from the beginning.
    ///
    /// Report cumulative bytes written and the total length when known. Cancellation
    /// preserves the partial file. Non-success HTTP status maps to
    /// [`PortError::ModelDownloadFailed`]. Transport errors use
    /// [`PortError::NetworkUnavailable`], [`PortError::NetworkTimeout`],
    /// [`PortError::NetworkInterrupted`] or [`PortError::TlsError`].
    /// File errors map to [`PortError::StorageFull`] or [`PortError::Io`].
    fn download(
        &self,
        url: &str,
        dest: &Path,
        progress: &mut dyn FnMut(u64, Option<u64>),
        cancel: &CancelToken,
    ) -> Result<()>;
}
