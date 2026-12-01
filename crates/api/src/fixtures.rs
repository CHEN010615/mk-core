//! Fake 场景与 PDF 使用编译期内嵌的夹具。

use std::sync::LazyLock;

use serde::Deserialize;

use crate::{ApiFormat, ChatModel, Location, ModelRef};

pub(crate) const SAMPLE_PDF: &[u8] = include_bytes!("../fixtures/pdf/sample.pdf");

pub(crate) struct Fixtures {
    pub(crate) document_names: Vec<String>,
    pub(crate) providers: Vec<ProviderFixture>,
    pub(crate) embedding_models: Vec<EmbeddingModelFixture>,
    pub(crate) scenarios: Scenarios,
    passages: Vec<Passage>,
    answers: AnswerFixture,
}

#[derive(Deserialize)]
pub(crate) struct ProviderFixture {
    pub(crate) id: String,
    pub(crate) vendor: String,
    pub(crate) name: String,
    pub(crate) api_format: ApiFormat,
    pub(crate) base_url: String,
    pub(crate) configured_in_seeded_scenarios: bool,
    pub(crate) models: Vec<ChatModel>,
}

#[derive(Deserialize)]
pub(crate) struct EmbeddingModelFixture {
    pub(crate) id: String,
    pub(crate) name: String,
    pub(crate) dimensions: i32,
    pub(crate) download_size: i64,
    pub(crate) languages: Vec<String>,
    pub(crate) is_default: bool,
}

#[derive(Deserialize)]
pub(crate) struct Scenarios {
    pub(crate) default_chat_model: ModelRef,
    pub(crate) seeded_groups: Vec<String>,
    pub(crate) seeded_libraries: Vec<LibraryFixture>,
    pub(crate) default: ScenarioFixture,
    pub(crate) large: ScenarioFixture,
}

#[derive(Deserialize)]
pub(crate) struct LibraryFixture {
    pub(crate) name: String,
    pub(crate) document_start: usize,
    pub(crate) document_end: usize,
    pub(crate) created_age_ms: i64,
    pub(crate) updated_age_ms: i64,
}

#[derive(Deserialize)]
pub(crate) struct ScenarioFixture {
    pub(crate) document_count: usize,
    pub(crate) number_document_names: bool,
    pub(crate) embedded_document_count: usize,
    pub(crate) queued_document_count: usize,
    pub(crate) extra_library_count: usize,
    pub(crate) history_count: usize,
    pub(crate) chat_every: usize,
}

#[derive(Deserialize)]
pub(crate) struct Passage {
    pub(crate) text: String,
    pub(crate) location: Location,
}

#[derive(Deserialize)]
pub(crate) struct AnswerFixture {
    pub(crate) seeded_question: String,
    pub(crate) seeded_answer: String,
    pub(crate) no_hits: String,
    pub(crate) intro: String,
    pub(crate) sentence_end: String,
    pub(crate) outro: String,
    pub(crate) citation_limit: usize,
}

pub(crate) fn get() -> &'static Fixtures {
    static FIXTURES: LazyLock<Fixtures> = LazyLock::new(|| Fixtures {
        document_names: serde_json::from_str(include_str!("../fixtures/document_names.json"))
            .expect("document names fixture"),
        providers: serde_json::from_str(include_str!("../fixtures/providers.json"))
            .expect("providers fixture"),
        embedding_models: serde_json::from_str(include_str!("../fixtures/embedding_models.json"))
            .expect("embedding models fixture"),
        scenarios: serde_json::from_str(include_str!("../fixtures/scenarios.json"))
            .expect("scenarios fixture"),
        passages: serde_json::from_str(include_str!("../fixtures/pdf/passages.json"))
            .expect("PDF passages fixture"),
        answers: serde_json::from_str(include_str!("../fixtures/answers.json"))
            .expect("answers fixture"),
    });
    &FIXTURES
}

pub(crate) fn passage(pool_offset: usize, index: usize) -> &'static Passage {
    let passages = &get().passages;
    &passages[(pool_offset * 3 + index) % passages.len()]
}

pub(crate) fn answers() -> &'static AnswerFixture {
    &get().answers
}
