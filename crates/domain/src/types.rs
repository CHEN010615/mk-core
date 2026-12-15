use mk_ports::{status, DocId, PortError};
use serde::{Deserialize, Serialize};

pub type Result<T> = std::result::Result<T, Status>;

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct Status {
    pub code: u32,
    pub retryable: bool,
}

impl Status {
    pub(crate) fn new(code: u32) -> Self {
        Self {
            code,
            retryable: status::retryable(code),
        }
    }
}

impl std::fmt::Display for Status {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "E{}", self.code)
    }
}

impl std::error::Error for Status {}

impl From<rusqlite::Error> for Status {
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode as Sqlite;
        let code = match error {
            rusqlite::Error::SqliteFailure(error, _) => match error.code {
                Sqlite::DiskFull => status::STORAGE_FULL,
                Sqlite::OutOfMemory => status::OUT_OF_MEMORY,
                Sqlite::DatabaseCorrupt | Sqlite::NotADatabase => status::STORAGE_CORRUPTED,
                _ => status::INTERNAL,
            },
            rusqlite::Error::QueryReturnedNoRows => status::NOT_FOUND,
            _ => status::INTERNAL,
        };
        Self::new(code)
    }
}

impl From<PortError> for Status {
    fn from(error: PortError) -> Self {
        Self::new(error.code())
    }
}

pub(crate) fn disk_error(error: std::io::Error) -> Status {
    let code = if error.kind() == std::io::ErrorKind::StorageFull {
        status::STORAGE_FULL
    } else {
        status::INTERNAL
    };
    Status::new(code)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct AdapterError {
    pub code: u32,
}

impl From<AdapterError> for Status {
    fn from(error: AdapterError) -> Self {
        let code = match error.code {
            status::FILE_PERMISSION_DENIED | status::FILE_NOT_DOWNLOADED => error.code,
            status::NOT_FOUND | status::FILE_UNREADABLE | status::SECRET_UNAVAILABLE => {
                status::FILE_UNREADABLE
            }
            _ => status::INTERNAL,
        };
        Self::new(code)
    }
}

pub trait FileSource: Send {
    fn name(&self) -> String;
    fn size(&self) -> Option<i64>;
    fn read(&mut self, max_len: i32) -> std::result::Result<Vec<u8>, AdapterError>;
    fn persistent_token(&self) -> Option<String>;
    fn finish(&mut self);
}

#[derive(Debug, Clone)]
pub struct FolderEntry {
    pub relative_path: String,
    pub size: Option<i64>,
}

pub trait FolderSource: Send {
    fn name(&self) -> String;
    fn list_entries(&mut self) -> std::result::Result<Vec<FolderEntry>, AdapterError>;
    fn open_file(
        &mut self,
        relative_path: &str,
    ) -> std::result::Result<Box<dyn FileSource>, AdapterError>;
    fn persistent_token(&self) -> Option<String>;
    fn finish(&mut self);
}

pub trait SourceResolver: Send + Sync {
    fn resolve_file(&self, token: &str) -> std::result::Result<Box<dyn FileSource>, AdapterError>;
    fn resolve_folder(
        &self,
        token: &str,
    ) -> std::result::Result<Box<dyn FolderSource>, AdapterError>;
    /// May be repeated if the process stops before the release checkpoint is saved.
    fn release(&self, token: &str);
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocGroup {
    pub id: String,
    pub name: String,
    pub document_count: i32,
    pub is_default: bool,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Document {
    pub id: DocId,
    pub name: String,
    pub group_id: String,
    pub page_count: i32,
    pub file_size: i64,
    pub imported_at: i64,
    pub embedding: EmbeddingState,
    pub library_count: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingState {
    pub status: Status,
    pub done_chunks: Option<i32>,
    pub total_chunks: Option<i32>,
}

impl EmbeddingState {
    pub(crate) fn not_started() -> Self {
        Self {
            status: Status::new(status::NOT_STARTED),
            done_chunks: None,
            total_chunks: None,
        }
    }
}

#[derive(Debug, Clone)]
pub struct DocumentQuery {
    pub group_id: Option<String>,
    pub name_contains: Option<String>,
    pub sort: DocumentSort,
}

#[derive(Debug, Clone, Copy)]
pub enum DocumentSort {
    ImportedAtAsc,
    ImportedAtDesc,
    NameAsc,
    NameDesc,
}

#[derive(Debug, Clone)]
pub struct PageRequest {
    pub cursor: Option<String>,
    pub limit: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DocumentPage {
    pub items: Vec<Document>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum DataChange {
    Documents,
    Groups,
    Jobs,
    Libraries,
    EmbeddingModels,
    History,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobKind {
    Import { group_id: String },
    Embed,
    DownloadModel { model_id: String },
    SwitchModel { to: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobState {
    pub status: Status,
}

impl JobState {
    pub(crate) fn new(code: u32) -> Self {
        Self {
            status: Status::new(code),
        }
    }

    pub(crate) fn terminal(&self) -> bool {
        matches!(self.status.code / 10_000, 2 | 4 | 5)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ProgressUnit {
    Files,
    Chunks,
    Bytes,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobProgress {
    pub done: i64,
    pub total: i64,
    pub unit: ProgressUnit,
    pub eta_seconds: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct JobInfo {
    pub id: String,
    pub kind: JobKind,
    pub state: JobState,
    pub progress: JobProgress,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportOutcome {
    pub status: Status,
    #[serde(with = "optional_doc_id")]
    pub doc_id: Option<DocId>,
    #[serde(with = "optional_doc_id")]
    pub existing_doc_id: Option<DocId>,
    pub existing_name: Option<String>,
}

impl ImportOutcome {
    pub(crate) fn new(status: Status) -> Self {
        Self {
            status,
            doc_id: None,
            existing_doc_id: None,
            existing_name: None,
        }
    }
}

mod optional_doc_id {
    use super::DocId;
    use serde::{Deserialize, Deserializer, Serialize, Serializer};

    pub fn serialize<S: Serializer>(id: &Option<DocId>, serializer: S) -> Result<S::Ok, S::Error> {
        id.as_ref().map(|id| id.0.as_str()).serialize(serializer)
    }

    pub fn deserialize<'de, D: Deserializer<'de>>(
        deserializer: D,
    ) -> Result<Option<DocId>, D::Error> {
        Option::<String>::deserialize(deserializer).map(|id| id.map(DocId))
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportItem {
    pub relative_path: String,
    pub outcome: ImportOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobResult {
    Import { items: Vec<ImportItem> },
    Embed { failed_docs: Vec<DocId> },
    DownloadModel,
    SwitchModel,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
pub enum BackgroundWork {
    Import,
    Embed,
}

impl BackgroundWork {
    pub(crate) const ALL: [Self; 2] = [Self::Import, Self::Embed];
}

impl JobKind {
    pub(crate) fn queue(&self) -> BackgroundWork {
        match self {
            Self::Import { .. } => BackgroundWork::Import,
            Self::Embed | Self::DownloadModel { .. } | Self::SwitchModel { .. } => {
                BackgroundWork::Embed
            }
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BackgroundRunOutcome {
    pub status: Status,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobEvent {
    StateChanged { state: JobState },
    ProgressChanged { progress: JobProgress },
    ImportItemDone { item: ImportItem },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibrarySummary {
    pub id: String,
    pub name: String,
    pub member_count: i32,
    pub status: LibraryStatus,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryStatus {
    pub status: Status,
    pub done_docs: Option<i32>,
    pub total_docs: Option<i32>,
    pub failed_docs: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryMember {
    pub doc_id: DocId,
    pub name: String,
    pub embedding: EmbeddingState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LibraryDetail {
    pub summary: LibrarySummary,
    pub members: Vec<LibraryMember>,
}

#[derive(Debug, Clone)]
pub enum MemberSelection {
    Document { id: DocId },
    Group { id: String },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct MembershipChange {
    pub library: LibrarySummary,
    pub download_job: Option<String>,
    pub embed_job: Option<String>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct EmbeddingModelInfo {
    pub id: String,
    pub name: String,
    pub dimensions: i32,
    pub download_size: i64,
    pub languages: Vec<String>,
    pub is_default: bool,
    pub is_current: bool,
    pub download: DownloadState,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadState {
    pub status: Status,
    pub done_bytes: Option<i64>,
    pub total_bytes: Option<i64>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SwitchEstimate {
    pub download_bytes: i64,
    pub extra_storage_bytes: i64,
    pub docs_to_embed: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum MatchKind {
    Lexical,
    Semantic,
    Both,
}

#[derive(Serialize, Deserialize)]
#[serde(remote = "DocId")]
struct StoredDocId(String);

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Hit {
    #[serde(with = "StoredDocId")]
    pub doc_id: DocId,
    pub doc_name: String,
    pub snippet: String,
    pub highlights: Vec<std::ops::Range<usize>>,
    pub location: Location,
    pub score: f32,
    pub matched_by: MatchKind,
}

#[derive(Debug, Clone, Copy, PartialEq, Serialize, Deserialize)]
pub struct PdfRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

impl From<mk_ports::Rect> for PdfRect {
    fn from(rect: mk_ports::Rect) -> Self {
        let mk_ports::Rect {
            x,
            y,
            width,
            height,
        } = rect;
        Self {
            x,
            y,
            width,
            height,
        }
    }
}

#[derive(Debug, Clone, PartialEq, Serialize, Deserialize)]
pub struct Location {
    pub page: u32,
    pub rects: Vec<PdfRect>,
    pub crop_box: PdfRect,
    pub rotation: u16,
    pub display_rects: Vec<PdfRect>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct SearchCoverage {
    pub total_docs: i32,
    pub semantic_docs: i32,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchResult {
    pub search_id: String,
    pub query: String,
    pub hits: Vec<Hit>,
    pub coverage: SearchCoverage,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchSummary {
    pub id: String,
    pub query: String,
    pub library_name: String,
    pub hit_count: i32,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HistoryItem {
    Chat { chat: ChatSummary },
    Search { search: SearchSummary },
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct HistoryPage {
    pub items: Vec<HistoryItem>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, PartialEq)]
pub struct SearchRecord {
    pub summary: SearchSummary,
    pub hits: Vec<Option<Hit>>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ModelRef {
    pub provider_id: String,
    pub model_id: String,
}

#[derive(Debug, Clone)]
pub struct TurnModel {
    pub model_ref: ModelRef,
    pub name: String,
    pub context_window: i32,
    pub max_output: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionTestResult {
    pub status: Status,
    pub latency_ms: Option<i32>,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ChatSummary {
    pub id: String,
    pub title: String,
    pub library_id: Option<String>,
    pub library_name: String,
    pub model: ModelRef,
    pub read_only: bool,
    pub turn_count: i32,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Citation {
    pub index: i32,
    pub source: Option<Hit>,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct CitationSpan {
    pub range: std::ops::Range<usize>,
    pub index: i32,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TurnStatus {
    pub status: Status,
}

#[derive(Debug, Clone, PartialEq)]
pub struct Turn {
    pub id: String,
    pub question: String,
    pub answer: String,
    pub citations: Vec<Citation>,
    pub citation_spans: Vec<CitationSpan>,
    pub model: ModelRef,
    pub status: TurnStatus,
    pub created_at: i64,
}

#[derive(Debug, Clone, PartialEq)]
pub struct ChatDetail {
    pub summary: ChatSummary,
    pub turns: Vec<Turn>,
}

#[derive(Debug, Clone, PartialEq)]
pub enum AnswerEvent {
    Started {
        turn_id: String,
        question: String,
    },
    Retrieved {
        hit_count: i32,
        coverage: SearchCoverage,
    },
    HistoryTrimmed {
        dropped_turns: i32,
    },
    Delta {
        text: String,
    },
    CitationAdded {
        citation: Citation,
    },
    Finished {
        turn: Turn,
    },
}
