use mk_ports::{DocId, PortError};
use serde::{Deserialize, Serialize};

pub type Result<T> = std::result::Result<T, ErrorInfo>;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum ErrorCode {
    InvalidArgument,
    NotFound,
    NameConflict,
    NotAllowed,
    Cancelled,
    FileUnreadable,
    FilePermissionDenied,
    FileNotDownloaded,
    NotPdf,
    PdfNoText,
    PdfEncrypted,
    PdfCorrupted,
    StorageFull,
    StorageLocked,
    StorageCorrupted,
    OutOfMemory,
    JobNotFinished,
    JobConflict,
    Internal,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ErrorInfo {
    pub code: ErrorCode,
    pub retryable: bool,
    pub detail: String,
}

impl ErrorInfo {
    pub(crate) fn new(code: ErrorCode, detail: &'static str) -> Self {
        Self {
            code,
            retryable: matches!(
                code,
                ErrorCode::FileUnreadable
                    | ErrorCode::FileNotDownloaded
                    | ErrorCode::StorageFull
                    | ErrorCode::OutOfMemory
                    | ErrorCode::JobNotFinished
            ),
            detail: detail.to_owned(),
        }
    }
}

impl std::fmt::Display for ErrorInfo {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{:?}: {}", self.code, self.detail)
    }
}

impl std::error::Error for ErrorInfo {}

impl From<rusqlite::Error> for ErrorInfo {
    fn from(error: rusqlite::Error) -> Self {
        use rusqlite::ErrorCode as Sqlite;
        let code = match error {
            rusqlite::Error::SqliteFailure(error, _) => match error.code {
                Sqlite::DiskFull => ErrorCode::StorageFull,
                Sqlite::OutOfMemory => ErrorCode::OutOfMemory,
                Sqlite::DatabaseCorrupt | Sqlite::NotADatabase => ErrorCode::StorageCorrupted,
                _ => ErrorCode::Internal,
            },
            rusqlite::Error::QueryReturnedNoRows => ErrorCode::NotFound,
            _ => ErrorCode::Internal,
        };
        Self::new(code, "metadata database")
    }
}

impl From<PortError> for ErrorInfo {
    fn from(error: PortError) -> Self {
        let code = match error {
            PortError::Cancelled => ErrorCode::Cancelled,
            PortError::Io(_) => ErrorCode::FileUnreadable,
            PortError::InvalidArgument => ErrorCode::InvalidArgument,
            PortError::StorageFull => ErrorCode::StorageFull,
            PortError::OutOfMemory => ErrorCode::OutOfMemory,
            PortError::StorageCorrupted => ErrorCode::StorageCorrupted,
            PortError::PdfEncrypted => ErrorCode::PdfEncrypted,
            PortError::PdfCorrupted => ErrorCode::PdfCorrupted,
            _ => ErrorCode::Internal,
        };
        Self::new(code, "document processing")
    }
}

pub(crate) fn disk_error(error: std::io::Error) -> ErrorInfo {
    let code = if error.kind() == std::io::ErrorKind::StorageFull {
        ErrorCode::StorageFull
    } else {
        ErrorCode::Internal
    };
    ErrorInfo::new(code, "private storage")
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AdapterError {
    NotFound,
    PermissionDenied,
    NotDownloaded,
    Io,
    Unavailable,
    Unexpected,
}

impl From<AdapterError> for ErrorInfo {
    fn from(error: AdapterError) -> Self {
        let code = match error {
            AdapterError::PermissionDenied => ErrorCode::FilePermissionDenied,
            AdapterError::NotDownloaded => ErrorCode::FileNotDownloaded,
            AdapterError::NotFound | AdapterError::Io | AdapterError::Unavailable => {
                ErrorCode::FileUnreadable
            }
            AdapterError::Unexpected => ErrorCode::Internal,
        };
        Self::new(code, "file source")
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingState {
    NotEmbedded,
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
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub enum PauseReason {
    Background,
    Preempted,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobKind {
    Import { group_id: String },
    Embed,
    DownloadModel { model_id: String },
    SwitchModel { to: String },
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum JobState {
    Queued,
    Running,
    Paused { reason: PauseReason },
    Completed,
    Failed { error: ErrorInfo },
    Cancelled,
}

impl JobState {
    pub(crate) fn terminal(&self) -> bool {
        matches!(
            self,
            Self::Completed | Self::Failed { .. } | Self::Cancelled
        )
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

#[derive(Serialize, Deserialize)]
#[serde(remote = "DocId")]
struct StoredDocId(String);

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub enum ImportOutcome {
    Imported {
        #[serde(with = "StoredDocId")]
        doc_id: DocId,
    },
    Skipped {
        #[serde(with = "StoredDocId")]
        existing_doc_id: DocId,
        existing_name: String,
    },
    Failed {
        error: ErrorInfo,
    },
    Interrupted,
    NotProcessed,
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ImportItem {
    pub relative_path: String,
    pub outcome: ImportOutcome,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobResult {
    Import { items: Vec<ImportItem> },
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

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum BackgroundRunOutcome {
    Finished,
    Stopped,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub enum JobEvent {
    StateChanged { state: JobState },
    ProgressChanged { progress: JobProgress },
    ImportItemDone { item: ImportItem },
}
