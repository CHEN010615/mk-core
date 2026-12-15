//! Typed domain ↔ UniFFI conversions. No JSON intermediate or status remapping.
use crate::*;
use mk_domain as d;
use mk_ports::DocId;
use std::ops::Range;

impl From<d::Status> for CoreError {
    fn from(status: d::Status) -> Self {
        Self::Failure {
            status: status.into(),
        }
    }
}

pub(crate) fn rows<T, U: From<T>>(items: Vec<T>) -> Vec<U> {
    items.into_iter().map(U::from).collect()
}

// Identical fields move directly. Fields after => have their own typed conversions.
macro_rules! record {
    ($name:ident { $($same:ident),* $(=> $($nested:ident),+)? }) => {
        impl From<d::$name> for $name {
            fn from(value: d::$name) -> Self {
                Self { $($same: value.$same,)* $($($nested: value.$nested.into(),)+)? }
            }
        }
    };
}

record!(Status { code, retryable });
record!(DocGroup {
    id,
    name,
    document_count,
    is_default
});
record!(EmbeddingState {done_chunks, total_chunks => status});
record!(LibraryStatus {done_docs, total_docs, failed_docs => status});
record!(LibrarySummary {id, name, member_count, created_at, updated_at => status});
record!(MembershipChange {download_job, embed_job => library});
record!(DownloadState {done_bytes, total_bytes => status});
record!(EmbeddingModelInfo {id, name, dimensions, download_size, languages, is_default, is_current => download});
record!(SwitchEstimate {
    download_bytes,
    extra_storage_bytes,
    docs_to_embed
});
record!(PdfRect {
    x,
    y,
    width,
    height
});
record!(SearchCoverage {
    total_docs,
    semantic_docs
});
record!(SearchSummary {
    id,
    query,
    library_name,
    hit_count,
    created_at
});
record!(ModelRef {
    provider_id,
    model_id
});
record!(ChatSummary {id, title, library_id, library_name, read_only, turn_count, created_at, updated_at => model});
record!(ConnectionTestResult {latency_ms => status});
record!(TurnStatus { => status});
record!(JobState { => status});
record!(JobProgress {done, total, eta_seconds => unit});
record!(JobInfo {id, created_at, finished_at => kind, state, progress});
record!(ImportItem {relative_path => outcome});
record!(BackgroundRunOutcome { => status});

macro_rules! variants {
    ($name:ident { $($variant:ident),+ }) => {
        impl From<d::$name> for $name {
            fn from(value: d::$name) -> Self {
                match value { $(d::$name::$variant => Self::$variant,)+ }
            }
        }
    };
}
variants!(DataChange {
    Documents,
    Groups,
    Libraries,
    History,
    Jobs,
    EmbeddingModels
});
variants!(ProgressUnit {
    Files,
    Chunks,
    Bytes
});
variants!(MatchKind {
    Lexical,
    Semantic,
    Both
});

impl From<ModelRef> for d::ModelRef {
    fn from(v: ModelRef) -> Self {
        Self {
            provider_id: v.provider_id,
            model_id: v.model_id,
        }
    }
}
impl From<PageRequest> for d::PageRequest {
    fn from(v: PageRequest) -> Self {
        Self {
            cursor: v.cursor,
            limit: v.limit,
        }
    }
}
impl From<DocumentQuery> for d::DocumentQuery {
    fn from(v: DocumentQuery) -> Self {
        Self {
            group_id: v.group_id,
            name_contains: v.name_contains,
            sort: match v.sort {
                DocumentSort::NameAsc => d::DocumentSort::NameAsc,
                DocumentSort::NameDesc => d::DocumentSort::NameDesc,
                DocumentSort::ImportedAtAsc => d::DocumentSort::ImportedAtAsc,
                DocumentSort::ImportedAtDesc => d::DocumentSort::ImportedAtDesc,
            },
        }
    }
}
impl From<d::Document> for Document {
    fn from(v: d::Document) -> Self {
        Self {
            id: v.id.0,
            name: v.name,
            group_id: v.group_id,
            page_count: v.page_count,
            file_size: v.file_size,
            imported_at: v.imported_at,
            embedding: v.embedding.into(),
            library_count: v.library_count,
        }
    }
}
impl From<d::DocumentPage> for DocumentPage {
    fn from(v: d::DocumentPage) -> Self {
        Self {
            items: rows(v.items),
            next_cursor: v.next_cursor,
        }
    }
}
impl From<MemberSelection> for d::MemberSelection {
    fn from(v: MemberSelection) -> Self {
        match v {
            MemberSelection::Document { id } => Self::Document { id: DocId(id) },
            MemberSelection::Group { id } => Self::Group { id },
        }
    }
}
impl From<d::LibraryMember> for LibraryMember {
    fn from(v: d::LibraryMember) -> Self {
        Self {
            doc_id: v.doc_id.0,
            name: v.name,
            embedding: v.embedding.into(),
        }
    }
}
impl From<d::LibraryDetail> for LibraryDetail {
    fn from(v: d::LibraryDetail) -> Self {
        Self {
            summary: v.summary.into(),
            members: rows(v.members),
        }
    }
}
impl From<d::Location> for Location {
    fn from(v: d::Location) -> Self {
        Self {
            page: v.page.try_into().expect("PDFium page fits i32"),
            rects: rows(v.rects),
            crop_box: v.crop_box.into(),
            rotation: v.rotation.into(),
            display_rects: rows(v.display_rects),
        }
    }
}

// Scalar offsets refer to the exact string crossing the boundary, including
// surrogate pairs. Build a single boundary table even for thousands of citations.
fn utf16(text: &str) -> impl Fn(Range<usize>) -> CharRange + use<> {
    let mut offsets = vec![0i32];
    let mut units = 0;
    for c in text.chars() {
        units += c.len_utf16() as i32;
        offsets.push(units);
    }
    move |r| CharRange {
        start: offsets[r.start],
        end: offsets[r.end],
    }
}

impl From<d::Hit> for Hit {
    fn from(v: d::Hit) -> Self {
        let highlights = v.highlights.into_iter().map(utf16(&v.snippet)).collect();
        Self {
            doc_id: v.doc_id.0,
            doc_name: v.doc_name,
            snippet: v.snippet,
            highlights,
            location: v.location.into(),
            score: v.score,
            matched_by: v.matched_by.into(),
        }
    }
}
impl From<d::SearchResult> for SearchResult {
    fn from(v: d::SearchResult) -> Self {
        Self {
            search_id: v.search_id,
            query: v.query,
            hits: rows(v.hits),
            coverage: v.coverage.into(),
        }
    }
}
impl From<d::SearchRecord> for SearchRecord {
    fn from(v: d::SearchRecord) -> Self {
        Self {
            summary: v.summary.into(),
            hits: v.hits.into_iter().map(|hit| hit.map(Into::into)).collect(),
        }
    }
}
impl From<d::HistoryItem> for HistoryItem {
    fn from(v: d::HistoryItem) -> Self {
        match v {
            d::HistoryItem::Chat { chat } => Self::Chat { chat: chat.into() },
            d::HistoryItem::Search { search } => Self::Search {
                search: search.into(),
            },
        }
    }
}
impl From<d::HistoryPage> for HistoryPage {
    fn from(v: d::HistoryPage) -> Self {
        Self {
            items: rows(v.items),
            next_cursor: v.next_cursor,
        }
    }
}
impl From<d::Citation> for Citation {
    fn from(v: d::Citation) -> Self {
        Self {
            index: v.index,
            source: v.source.map(Into::into),
        }
    }
}
impl From<d::Turn> for Turn {
    fn from(v: d::Turn) -> Self {
        let range = utf16(&v.answer);
        Self {
            id: v.id,
            question: v.question,
            answer: v.answer,
            citations: rows(v.citations),
            citation_spans: v
                .citation_spans
                .into_iter()
                .map(|s| CitationSpan {
                    range: range(s.range),
                    index: s.index,
                })
                .collect(),
            model: v.model.into(),
            status: v.status.into(),
            created_at: v.created_at,
        }
    }
}
impl From<d::ChatDetail> for ChatDetail {
    fn from(v: d::ChatDetail) -> Self {
        Self {
            summary: v.summary.into(),
            turns: rows(v.turns),
        }
    }
}
impl From<d::AnswerEvent> for AnswerEvent {
    fn from(v: d::AnswerEvent) -> Self {
        use d::AnswerEvent as Event;
        match v {
            Event::Started { turn_id, question } => Self::Started { turn_id, question },
            Event::Retrieved {
                hit_count,
                coverage,
            } => Self::Retrieved {
                hit_count,
                coverage: coverage.into(),
            },
            Event::HistoryTrimmed { dropped_turns } => Self::HistoryTrimmed { dropped_turns },
            Event::Delta { text } => Self::Delta { text },
            Event::CitationAdded { citation } => Self::CitationAdded {
                citation: citation.into(),
            },
            Event::Finished { turn } => Self::Finished { turn: turn.into() },
        }
    }
}
impl From<d::JobKind> for JobKind {
    fn from(v: d::JobKind) -> Self {
        match v {
            d::JobKind::Import { group_id } => Self::Import { group_id },
            d::JobKind::Embed => Self::Embed,
            d::JobKind::DownloadModel { model_id } => Self::DownloadModel { model_id },
            d::JobKind::SwitchModel { to } => Self::SwitchModel { to },
        }
    }
}
impl From<d::ImportOutcome> for ImportOutcome {
    fn from(v: d::ImportOutcome) -> Self {
        Self {
            status: v.status.into(),
            doc_id: v.doc_id.map(|id| id.0),
            existing_doc_id: v.existing_doc_id.map(|id| id.0),
            existing_name: v.existing_name,
        }
    }
}
impl From<d::JobResult> for JobResult {
    fn from(v: d::JobResult) -> Self {
        match v {
            d::JobResult::Import { items } => Self::Import { items: rows(items) },
            d::JobResult::Embed { failed_docs } => Self::Embed {
                failed_docs: failed_docs.into_iter().map(|id| id.0).collect(),
            },
            d::JobResult::DownloadModel => Self::DownloadModel,
            d::JobResult::SwitchModel => Self::SwitchModel,
        }
    }
}
impl From<d::JobEvent> for JobEvent {
    fn from(v: d::JobEvent) -> Self {
        match v {
            d::JobEvent::StateChanged { state } => Self::StateChanged {
                state: state.into(),
            },
            d::JobEvent::ProgressChanged { progress } => Self::ProgressChanged {
                progress: progress.into(),
            },
            d::JobEvent::ImportItemDone { item } => Self::ImportItemDone { item: item.into() },
        }
    }
}
impl From<BackgroundWork> for d::BackgroundWork {
    fn from(v: BackgroundWork) -> Self {
        match v {
            BackgroundWork::Import => Self::Import,
            BackgroundWork::Embed => Self::Embed,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    #[test]
    fn highlights_follow_utf16_boundaries() {
        let range = utf16("😀𠀀向量");
        let hit = range(2..4);
        assert_eq!((hit.start, hit.end), (4, 6));
    }
}
