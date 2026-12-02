use std::collections::BTreeSet;
use std::fmt::Write;
use std::num::NonZeroUsize;
use std::ops::Range;
use std::time::Duration;

use crate::Result;

/// Opaque document identifier supplied by the domain.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct DocId(pub String);

/// Stable chunk identifier independent of models and indexes.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct ChunkId(pub String);

impl ChunkId {
    /// A content hash plus the chunking rules version and document-wide Unicode scalar offset.
    pub fn from_document(sha256: [u8; 32], chunker_version: u32, char_offset: u64) -> Self {
        let mut id = String::with_capacity(64);
        for byte in sha256 {
            write!(&mut id, "{byte:02x}").expect("writing to a String cannot fail");
        }
        write!(&mut id, ":{chunker_version}:{char_offset}")
            .expect("writing to a String cannot fail");
        Self(id)
    }
}

/// Document IDs admitted by a search. An empty set admits no documents.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct DocSet(pub BTreeSet<DocId>);

impl FromIterator<DocId> for DocSet {
    fn from_iter<I: IntoIterator<Item = DocId>>(ids: I) -> Self {
        Self(ids.into_iter().collect())
    }
}

/// Axis-aligned extent in PDF user space.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct Rect {
    /// Left edge.
    pub x: f32,
    /// Bottom edge.
    pub y: f32,
    /// Horizontal extent.
    pub width: f32,
    /// Vertical extent.
    pub height: f32,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PageGeometry {
    /// Physical page boundary in PDF user space.
    pub media_box: Rect,
    /// Visible page boundary in the same coordinates.
    pub crop_box: Rect,
    /// Clockwise rotation in degrees (0, 90, 180 or 270).
    pub rotation: u16,
}

#[derive(Debug, Clone, Copy, PartialEq)]
pub struct CharBox {
    /// Zero-based Unicode scalar offset in PageText.text.
    pub offset: usize,
    /// Full glyph extent (loose box) in PDF user space.
    pub loose_box: Rect,
}

#[derive(Debug, Clone, PartialEq)]
pub struct PageText {
    /// Extracted page text. A page with no text layer returns an empty string.
    pub text: String,
    /// One character record per Unicode scalar in logical text order.
    pub chars: Vec<CharBox>,
}

/// Reduces hidden states into one embedding.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub enum Pooling {
    Mean,
    LastToken,
}

/// Identity of an embedding configuration. Index entries are keyed by all fields.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord)]
pub struct EmbeddingProfile {
    /// Stable ID in the model catalog.
    pub model_id: String,
    /// SHA-256 of the exact GGUF file.
    pub model_sha256: [u8; 32],
    /// Nonzero number of values in each vector.
    pub dimensions: NonZeroUsize,
    /// Maximum body token count for both documents and queries. Excludes the longer
    /// prefix, special tokens and the reserved context headroom.
    pub max_tokens: u32,
    /// Text prepended when embedding a stored document.
    pub document_prefix: String,
    /// Text prepended when embedding the user's query.
    pub query_prefix: String,
    /// Pooling rule used to obtain the embedding.
    pub pooling: Pooling,
    /// Model weight encoding from the catalog.
    pub quantization: String,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelDescriptor {
    /// Inference configuration and expected model checksum.
    pub profile: EmbeddingProfile,
    /// Model name shown in the catalog.
    pub name: String,
    /// Download URLs in attempt order.
    pub download_urls: Vec<String>,
}

/// Inference output with one float per profile dimension and unit L2 norm.
#[derive(Debug, Clone, PartialEq)]
pub struct Vector(pub Vec<f32>);

#[derive(Debug, Clone, PartialEq)]
pub struct Chunk {
    /// Stable ID derived from the document content and chunking rules.
    pub id: ChunkId,
    /// Owning document.
    pub doc_id: DocId,
    /// Zero-based page. Chunks stay within one page.
    pub page: u32,
    /// Half-open page-relative range in Unicode scalars.
    pub char_range: Range<usize>,
    /// Chunk text used for lexical indexing and embeddings.
    pub text: String,
    /// One rectangle per line in PDF user space.
    pub line_rects: Vec<Rect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HitKind {
    Lexical,
    Vector,
}

#[derive(Debug, Clone, PartialEq)]
pub struct IndexHit {
    /// Matching chunk, including its source and location.
    pub chunk: Chunk,
    /// Higher scores rank first. Scores are comparable only within a single search.
    pub score: f32,
    /// Path that produced this hit. The domain combines searches.
    pub kind: HitKind,
    /// Sorted, nonoverlapping half-open Unicode scalar ranges in the original chunk
    /// text. Adjacent ranges are merged. Vector hits have no lexical matches.
    pub matches: Vec<Range<usize>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatApiFormat {
    OpenAi,
    Anthropic,
}

/// Connection parameters. Omit Debug so API credentials do not leak into diagnostics.
#[derive(Clone)]
pub struct Endpoint {
    /// Provider protocol.
    pub format: ChatApiFormat,
    /// Validated provider base URL.
    pub base_url: String,
    /// API credential fetched from the platform's secret store.
    pub api_key: String,
    /// Connection timeout and maximum idle duration between received data.
    pub timeout: Duration,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ChatRole {
    System,
    User,
    Assistant,
}

pub struct ChatMessage {
    /// Role of the message in the request.
    pub role: ChatRole,
    /// Message payload.
    pub text: String,
}

pub struct ChatRequest {
    /// Provider's wire name for the selected model.
    pub model: String,
    /// Ordered messages sent to the model.
    pub messages: Vec<ChatMessage>,
    /// Maximum tokens the model may produce.
    pub max_output_tokens: u32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChatEvent {
    /// Next piece of model output.
    Delta { text: String },
    /// Successful end of the stream, regardless of the provider's finish reason.
    Finished,
}

/// Blocking event consumption. `Finished` and `Err` are terminal. Later calls return `None`.
pub trait ChatEventStream: Send {
    fn next(&mut self) -> Option<Result<ChatEvent>>;
}
