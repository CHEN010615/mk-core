//! Map public Rust types to the language-neutral values in FORMAT.md.

use mkcore::*;
use serde_json::{json, Value};

pub(super) trait View {
    fn view(self) -> Value;
}

impl<T: View> View for Vec<T> {
    fn view(self) -> Value {
        Value::Array(self.into_iter().map(View::view).collect())
    }
}

impl<T: View> View for Option<T> {
    fn view(self) -> Value {
        self.map_or(Value::Null, View::view)
    }
}

macro_rules! serde_view {
    ($($ty:ty),+ $(,)?) => {
        $(impl View for $ty {
            fn view(self) -> Value {
                json!(self)
            }
        })+
    };
}

serde_view!(
    (),
    bool,
    i32,
    i64,
    String,
    EmbeddingState,
    Hit,
    ModelRef,
    Citation,
    Turn,
    DownloadState,
    JobState,
    JobInfo,
    JobResult,
    ErrorInfo,
);

macro_rules! record_view {
    ($ty:ty, $($field:ident),+ $(,)?) => {
        impl View for $ty {
            fn view(self) -> Value {
                json!({ $(stringify!($field): self.$field.view()),+ })
            }
        }
    };
}

record_view!(
    Document,
    id,
    name,
    group_id,
    page_count,
    file_size,
    imported_at,
    embedding,
    library_count,
);
record_view!(DocumentPage, items, next_cursor);
record_view!(DocGroup, id, name, document_count, is_default);
record_view!(
    LibrarySummary,
    id,
    name,
    member_count,
    status,
    created_at,
    updated_at
);
record_view!(LibraryMember, doc_id, name, embedding);
record_view!(LibraryDetail, summary, members);
record_view!(MembershipChange, library, download_job, embed_job);
record_view!(SearchCoverage, total_docs, semantic_docs);
record_view!(SearchResult, search_id, query, hits, coverage);
record_view!(
    ChatSummary,
    id,
    title,
    library_id,
    library_name,
    model,
    read_only,
    turn_count,
    created_at,
    updated_at,
);
record_view!(ChatDetail, summary, turns);
record_view!(
    SearchSummary,
    id,
    query,
    library_name,
    hit_count,
    created_at
);
record_view!(HistoryPage, items, next_cursor);
record_view!(SearchRecord, summary, hits);
record_view!(
    EmbeddingModelInfo,
    id,
    name,
    dimensions,
    download_size,
    languages,
    is_default,
    is_current,
    download,
);
record_view!(ConnectionTestResult, ok, error, latency_ms);

impl View for LibraryStatus {
    fn view(self) -> Value {
        match self {
            Self::Empty => json!("Empty"),
            Self::Ready => json!("Ready"),
            Self::Embedding {
                done_docs,
                total_docs,
            } => json!({"Embedding": {"done_docs": done_docs, "total_docs": total_docs}}),
            Self::PartiallyFailed { failed_docs } => {
                json!({"PartiallyFailed": {"failed_docs": failed_docs}})
            }
        }
    }
}

impl View for HistoryItem {
    fn view(self) -> Value {
        match self {
            Self::Chat { chat } => json!({"Chat": {"chat": chat.view()}}),
            Self::Search { search } => json!({"Search": {"search": search.view()}}),
        }
    }
}

impl View for DataChange {
    fn view(self) -> Value {
        let name = match self {
            Self::Documents => "Documents",
            Self::Groups => "Groups",
            Self::Libraries => "Libraries",
            Self::History => "History",
            Self::Providers => "Providers",
            Self::EmbeddingModels => "EmbeddingModels",
            Self::Jobs => "Jobs",
        };
        json!(name)
    }
}

impl View for JobEvent {
    fn view(self) -> Value {
        match self {
            Self::StateChanged { state } => json!({"StateChanged": {"state": state}}),
            Self::ProgressChanged { progress } => {
                json!({"ProgressChanged": {"progress": progress}})
            }
            Self::ImportItemDone { item } => json!({"ImportItemDone": {"item": item}}),
        }
    }
}

impl View for AnswerEvent {
    fn view(self) -> Value {
        match self {
            Self::Started { turn_id, question } => {
                json!({"Started": {"turn_id": turn_id, "question": question}})
            }
            Self::Retrieved {
                hit_count,
                coverage,
            } => json!({"Retrieved": {"hit_count": hit_count, "coverage": coverage.view()}}),
            Self::HistoryTrimmed { dropped_turns } => {
                json!({"HistoryTrimmed": {"dropped_turns": dropped_turns}})
            }
            Self::Delta { text } => json!({"Delta": {"text": text}}),
            Self::CitationAdded { citation } => json!({"CitationAdded": {"citation": citation}}),
            Self::Finished { turn } => json!({"Finished": {"turn": turn}}),
        }
    }
}

pub(super) fn result<T: View>(result: CoreResult<T>) -> Value {
    match result {
        Ok(value) => value.view(),
        Err(CoreError::Failure { info }) => json!({"error": info}),
    }
}
