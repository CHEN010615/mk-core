//! 对外数据类型（api-v0.md §2～§11）。ID 一律是不透明字符串。

use mk_ports::status;

use crate::error::Status;

// ───── §2 初始化 ─────

#[derive(Debug, Clone, uniffi::Record)]
pub struct DeviceProfile {
    pub max_threads: i32,
    pub memory_budget_mb: i32,
    pub embed_batch_size: i32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FakeOptions {
    /// default | empty | errors | large
    pub scenario: String,
    /// 进度推进速度倍数，1.0 为默认节奏
    pub speed: f32,
    /// 状态写入 data_dir。
    pub persist: bool,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct CoreConfig {
    pub data_dir: String,
    pub cache_dir: String,
    pub device: DeviceProfile,
    pub fake: Option<FakeOptions>,
}

// ───── §1.5 / §1.7 ─────

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, PartialOrd, Ord, uniffi::Enum)]
pub enum DataChange {
    Documents,
    Groups,
    Libraries,
    History,
    Providers,
    EmbeddingModels,
    Jobs,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct PageRequest {
    pub cursor: Option<String>,
    pub limit: i32,
}

// ───── §3 文档 ─────

#[derive(Debug, Clone, PartialEq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct EmbeddingState {
    pub status: Status,
    /// 状态为 10200 时必有。
    pub done_chunks: Option<i32>,
    /// 状态为 10200 时必有。
    pub total_chunks: Option<i32>,
}

impl EmbeddingState {
    pub(crate) fn without_progress(status: Status) -> Self {
        Self {
            status,
            done_chunks: None,
            total_chunks: None,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct Document {
    pub id: String,
    pub name: String,
    pub group_id: String,
    pub page_count: i32,
    pub file_size: i64,
    pub imported_at: i64,
    pub embedding: EmbeddingState,
    pub library_count: i32,
}

#[derive(Debug, Clone, Copy, uniffi::Enum)]
pub enum DocumentSort {
    ImportedAtDesc,
    ImportedAtAsc,
    NameAsc,
    NameDesc,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct DocumentQuery {
    pub group_id: Option<String>,
    pub name_contains: Option<String>,
    pub sort: DocumentSort,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct DocumentPage {
    pub items: Vec<Document>,
    pub next_cursor: Option<String>,
}

// ───── §4 分组 ─────

#[derive(Debug, Clone, uniffi::Record)]
pub struct DocGroup {
    pub id: String,
    pub name: String,
    pub document_count: i32,
    pub is_default: bool,
}

// ───── §5 向量库 ─────

#[derive(Debug, Clone, uniffi::Record)]
pub struct LibraryStatus {
    pub status: Status,
    /// 状态为 10200 时必有。
    pub done_docs: Option<i32>,
    /// 状态为 10200 时必有。
    pub total_docs: Option<i32>,
    /// 状态为 20600 时必有。
    pub failed_docs: Option<i32>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct LibrarySummary {
    pub id: String,
    pub name: String,
    pub member_count: i32,
    pub status: LibraryStatus,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct LibraryMember {
    pub doc_id: String,
    pub name: String,
    pub embedding: EmbeddingState,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct LibraryDetail {
    pub summary: LibrarySummary,
    pub members: Vec<LibraryMember>,
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum MemberSelection {
    Document { id: String },
    Group { id: String },
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct MembershipChange {
    pub library: LibrarySummary,
    pub download_job: Option<String>,
    pub embed_job: Option<String>,
}

// ───── §6 检索 ─────

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct PdfRect {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
}

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct Location {
    pub page: i32,
    pub rects: Vec<PdfRect>,
    pub crop_box: PdfRect,
    pub rotation: i32,
    pub display_rects: Vec<PdfRect>,
}

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct CharRange {
    pub start: i32,
    pub end: i32,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum, serde::Serialize, serde::Deserialize)]
pub enum MatchKind {
    Lexical,
    Semantic,
    Both,
}

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct Hit {
    pub doc_id: String,
    pub doc_name: String,
    pub snippet: String,
    pub highlights: Vec<CharRange>,
    pub location: Location,
    pub score: f32,
    pub matched_by: MatchKind,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SearchCoverage {
    pub total_docs: i32,
    pub semantic_docs: i32,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SearchResult {
    pub search_id: String,
    pub query: String,
    pub hits: Vec<Hit>,
    pub coverage: SearchCoverage,
}

// ───── §7 对话 ─────

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct ModelRef {
    pub provider_id: String,
    pub model_id: String,
}

#[derive(Debug, Clone, uniffi::Record)]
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

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct Citation {
    pub index: i32,
    pub source: Option<Hit>,
}

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct CitationSpan {
    pub range: CharRange,
    pub index: i32,
}

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct TurnStatus {
    pub status: Status,
}

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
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

#[derive(Debug, Clone, uniffi::Record)]
pub struct ChatDetail {
    pub summary: ChatSummary,
    pub turns: Vec<Turn>,
}

#[derive(Debug, Clone, uniffi::Enum)]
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

// ───── §8 历史 ─────

#[derive(Debug, Clone, uniffi::Record)]
pub struct SearchSummary {
    pub id: String,
    pub query: String,
    pub library_name: String,
    pub hit_count: i32,
    pub created_at: i64,
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum HistoryItem {
    Chat { chat: ChatSummary },
    Search { search: SearchSummary },
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct HistoryPage {
    pub items: Vec<HistoryItem>,
    pub next_cursor: Option<String>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct SearchRecord {
    pub summary: SearchSummary,
    pub hits: Vec<Option<Hit>>,
}

// ───── §9 向量化模型 ─────

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct DownloadState {
    pub status: Status,
    /// 状态为 10200 时必有。
    pub done_bytes: Option<i64>,
    /// 状态为 10200 时必有。
    pub total_bytes: Option<i64>,
}

impl DownloadState {
    pub(crate) fn without_progress(code: u32) -> Self {
        Self {
            status: Status::new(code),
            done_bytes: None,
            total_bytes: None,
        }
    }

    pub(crate) fn running(done_bytes: i64, total_bytes: i64) -> Self {
        Self {
            status: Status::new(status::RUNNING),
            done_bytes: Some(done_bytes),
            total_bytes: Some(total_bytes),
        }
    }
}

#[derive(Debug, Clone, uniffi::Record)]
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

#[derive(Debug, Clone, uniffi::Record)]
pub struct SwitchEstimate {
    pub download_bytes: i64,
    pub extra_storage_bytes: i64,
    pub docs_to_embed: i32,
}

// ───── §10 任务 ─────

#[derive(Debug, Clone, PartialEq, uniffi::Enum, serde::Serialize, serde::Deserialize)]
pub enum JobKind {
    Import { group_id: String },
    Embed,
    DownloadModel { model_id: String },
    SwitchModel { to: String },
}

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct JobState {
    pub status: Status,
}

impl JobState {
    pub(crate) fn new(code: u32) -> Self {
        Self {
            status: Status::new(code),
        }
    }

    pub fn is_finished(&self) -> bool {
        self.status.code == status::OK || self.status.is_failure()
    }
}

#[derive(Debug, Clone, Copy, uniffi::Enum, serde::Serialize, serde::Deserialize)]
pub enum ProgressUnit {
    Files,
    Chunks,
    Bytes,
}

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct JobProgress {
    pub done: i64,
    pub total: i64,
    pub unit: ProgressUnit,
    pub eta_seconds: Option<i32>,
}

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct JobInfo {
    pub id: String,
    pub kind: JobKind,
    pub state: JobState,
    pub progress: JobProgress,
    pub created_at: i64,
    pub finished_at: Option<i64>,
}

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct ImportOutcome {
    pub status: Status,
    /// 状态为 20000 时必有。
    pub doc_id: Option<String>,
    /// 状态为 20800 时必有。
    pub existing_doc_id: Option<String>,
    /// 状态为 20800 时必有。
    pub existing_name: Option<String>,
}

impl ImportOutcome {
    pub(crate) fn without_document(status: Status) -> Self {
        Self {
            status,
            doc_id: None,
            existing_doc_id: None,
            existing_name: None,
        }
    }
}

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct ImportItem {
    pub relative_path: String,
    pub outcome: ImportOutcome,
}

#[derive(Debug, Clone, uniffi::Enum, serde::Serialize, serde::Deserialize)]
pub enum JobResult {
    Import { items: Vec<ImportItem> },
    Embed { failed_docs: Vec<String> },
    DownloadModel,
    SwitchModel,
}

#[derive(Debug, Clone, uniffi::Enum)]
pub enum JobEvent {
    StateChanged { state: JobState },
    ProgressChanged { progress: JobProgress },
    ImportItemDone { item: ImportItem },
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Record)]
pub struct BackgroundRunOutcome {
    pub status: Status,
}

// ───── §11 厂商 ─────

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum, serde::Serialize, serde::Deserialize)]
pub enum ApiFormat {
    OpenAi,
    Anthropic,
}

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct ChatModel {
    pub id: String,
    pub name: String,
    pub context_window: i32,
    pub max_output: i32,
    pub is_builtin: bool,
    pub fits_rag: bool,
}

#[derive(Debug, Clone, uniffi::Enum, serde::Serialize, serde::Deserialize)]
pub enum ProviderKind {
    Builtin { vendor: String },
    Custom,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct Provider {
    pub id: String,
    pub kind: ProviderKind,
    pub name: String,
    pub api_format: ApiFormat,
    pub base_url: String,
    pub has_api_key: bool,
    pub models: Vec<ChatModel>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct CustomProviderInput {
    pub name: String,
    pub api_format: ApiFormat,
    pub base_url: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct ChatModelInput {
    pub name: String,
    pub context_window: Option<i32>,
    pub max_output: Option<i32>,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct ConnectionTest {
    pub api_format: ApiFormat,
    pub base_url: String,
    pub api_key: Option<String>,
    pub provider_id: Option<String>,
    pub model_name: String,
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct ConnectionTestResult {
    pub status: Status,
    /// 状态为 20000 时必有。
    pub latency_ms: Option<i32>,
}
