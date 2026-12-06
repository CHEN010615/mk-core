#![cfg(feature = "testing")]

use std::path::Path;
use std::sync::Arc;
use std::time::Duration;

use mk_ports::conformance::*;
use mk_ports::fake::*;
use mk_ports::*;

fn profile(model_id: &str, dimensions: usize) -> EmbeddingProfile {
    EmbeddingProfile {
        model_id: model_id.to_owned(),
        model_sha256: [0; 32],
        dimensions: dimensions.try_into().unwrap(),
        max_tokens: 512,
        document_prefix: "passage: ".to_owned(),
        query_prefix: "query: ".to_owned(),
        pooling: Pooling::Mean,
        quantization: "fixture".to_owned(),
        preprocessing_version: 1,
    }
}

#[test]
fn memory_bytes_follow_the_random_read_contract() {
    byte_source_suite(|bytes| Ok(Box::new(FakeByteSource::new(bytes.to_vec())))).unwrap();
}

struct WrongSize(FakeByteSource);

impl ByteSource for WrongSize {
    fn size(&self) -> Result<u64> {
        Ok(self.0.size()? + 1)
    }

    fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        self.0.read_at(offset, buf)
    }
}

#[test]
fn byte_suite_rejects_the_wrong_source_size() {
    let result =
        byte_source_suite(|bytes| Ok(Box::new(WrongSize(FakeByteSource::new(bytes.to_vec())))));
    assert_eq!(result, Err(SuiteError::Violation("byte source size")));
}

fn pdf(case: PdfCase) -> FakePdfExtractor {
    let pages = || {
        PDF_TEXT
            .iter()
            .zip(PDF_GEOMETRY)
            .map(|(text, geometry)| FakePage {
                geometry,
                text: PageText {
                    text: (*text).to_owned(),
                    chars: text
                        .chars()
                        .enumerate()
                        .map(|(offset, _)| CharBox {
                            offset,
                            loose_box: Rect {
                                x: (offset * 10) as f32,
                                y: 30.0,
                                width: 8.0,
                                height: 10.0,
                            },
                        })
                        .collect(),
                },
            })
            .collect()
    };
    FakePdfExtractor::new(match case {
        PdfCase::Text => FakePdf::Pages(pages()),
        PdfCase::Encrypted => FakePdf::Encrypted,
        PdfCase::Corrupted => FakePdf::Corrupted,
        PdfCase::Textless => FakePdf::Pages(vec![FakePage {
            geometry: PDF_GEOMETRY[0],
            text: PageText {
                text: String::new(),
                chars: Vec::new(),
            },
        }]),
    })
}

#[test]
fn pdf_extractor_and_pages_follow_the_contract() {
    pdf_suite(|case| {
        Ok(PdfInput {
            extractor: Box::new(pdf(case)),
            source: Arc::new(FakeByteSource::new(Vec::new())),
        })
    })
    .unwrap();
}

struct IgnoringPdfCancellation(FakePdfExtractor);
struct UncancellablePage(Box<dyn PdfDocument>);

impl PdfExtractor for IgnoringPdfCancellation {
    fn open(&self, source: Arc<dyn ByteSource>) -> Result<Box<dyn PdfDocument>> {
        Ok(Box::new(UncancellablePage(self.0.open(source)?)))
    }

    fn extractor_version(&self) -> u32 {
        self.0.extractor_version()
    }
}

impl PdfDocument for UncancellablePage {
    fn page_count(&self) -> u32 {
        self.0.page_count()
    }

    fn page_geometry(&self, page: u32) -> Result<PageGeometry> {
        self.0.page_geometry(page)
    }

    fn extract_page(&self, page: u32, _: &CancelToken) -> Result<PageText> {
        self.0.extract_page(page, &CancelToken::new())
    }
}

#[test]
fn pdf_suite_rejects_an_extractor_that_ignores_mid_page_cancellation() {
    assert_eq!(
        pdf_suite(|case| Ok(PdfInput {
            extractor: Box::new(IgnoringPdfCancellation(pdf(case))),
            source: Arc::new(FakeByteSource::new(Vec::new())),
        })),
        Err(SuiteError::Violation(
            "cancellation while extracting one page"
        ))
    );
}

#[test]
fn embeddings_follow_the_contract_and_respect_both_prefixes() {
    embedder_suite(
        || Ok(Box::new(FakeEmbedder::new(profile("one", 5)))),
        &"x".repeat(512),
        &"x".repeat(513),
    )
    .unwrap();

    let base = profile("one", 5);
    let documents_changed = FakeEmbedder::new(EmbeddingProfile {
        document_prefix: "changed document instructions: ".to_owned(),
        ..base.clone()
    });
    let query_changed = FakeEmbedder::new(EmbeddingProfile {
        query_prefix: "changed query instructions: ".to_owned(),
        ..base.clone()
    });
    let base = FakeEmbedder::new(base);
    let cancel = CancelToken::new();
    let documents = base.embed_documents(&["same"], &cancel).unwrap();
    let query = base.embed_query("same", &cancel).unwrap();
    assert_ne!(
        documents_changed
            .embed_documents(&["same"], &cancel)
            .unwrap(),
        documents
    );
    assert_eq!(
        documents_changed.embed_query("same", &cancel).unwrap(),
        query
    );
    assert_eq!(
        query_changed.embed_documents(&["same"], &cancel).unwrap(),
        documents
    );
    assert_ne!(query_changed.embed_query("same", &cancel).unwrap(), query);
}

struct IgnoringBatchCancellation(FakeEmbedder);

impl Embedder for IgnoringBatchCancellation {
    fn profile(&self) -> EmbeddingProfile {
        self.0.profile()
    }

    fn embed_documents(&self, texts: &[&str], _: &CancelToken) -> Result<Vec<Vector>> {
        self.0.embed_documents(texts, &CancelToken::new())
    }

    fn embed_query(&self, text: &str, cancel: &CancelToken) -> Result<Vector> {
        self.0.embed_query(text, cancel)
    }

    fn count_tokens(&self, text: &str) -> usize {
        self.0.count_tokens(text)
    }
}

#[test]
fn embedder_suite_rejects_ignoring_batch_cancellation() {
    assert_eq!(
        embedder_suite(
            || Ok(Box::new(IgnoringBatchCancellation(FakeEmbedder::new(
                profile("one", 5),
            )))),
            &"x".repeat(512),
            &"x".repeat(513)
        ),
        Err(SuiteError::Violation(
            "cancellation between embedding batches"
        ))
    );
}

struct IgnoringTokenLimit(EmbeddingProfile);

impl Embedder for IgnoringTokenLimit {
    fn profile(&self) -> EmbeddingProfile {
        self.0.clone()
    }

    fn embed_documents(&self, texts: &[&str], cancel: &CancelToken) -> Result<Vec<Vector>> {
        FakeEmbedder::new(EmbeddingProfile {
            max_tokens: self.0.max_tokens + 1,
            ..self.profile()
        })
        .embed_documents(texts, cancel)
    }

    fn embed_query(&self, text: &str, cancel: &CancelToken) -> Result<Vector> {
        FakeEmbedder::new(self.profile()).embed_query(text, cancel)
    }

    fn count_tokens(&self, text: &str) -> usize {
        FakeEmbedder::new(self.profile()).count_tokens(text)
    }
}

#[test]
fn embedder_suite_rejects_accepting_documents_over_the_token_limit() {
    let profile = profile("one", 5);
    assert_eq!(
        embedder_suite(
            || Ok(Box::new(IgnoringTokenLimit(profile.clone()))),
            &"x".repeat(512),
            &"x".repeat(513),
        ),
        Err(SuiteError::Violation(
            "document input over token limit is rejected"
        ))
    );
}

#[derive(Clone, Copy)]
enum PreprocessingFault {
    Whitespace,
    Nfc,
    EmptyBody,
    RawTokenCount,
}

struct IncorrectPreprocessing(FakeEmbedder, PreprocessingFault);

impl IncorrectPreprocessing {
    fn body<'a>(&self, text: &'a str) -> &'a str {
        match self.1 {
            PreprocessingFault::Whitespace
                if text.ends_with('\u{2003}') && !text.trim().is_empty() =>
            {
                "retained trailing space"
            }
            PreprocessingFault::Nfc if text.contains('\u{301}') => "retained decomposed body",
            PreprocessingFault::EmptyBody if !text.is_empty() && text.trim().is_empty() => {
                "accepted empty body"
            }
            _ => text,
        }
    }
}

impl Embedder for IncorrectPreprocessing {
    fn profile(&self) -> EmbeddingProfile {
        self.0.profile()
    }

    fn embed_documents(&self, texts: &[&str], cancel: &CancelToken) -> Result<Vec<Vector>> {
        let texts: Vec<_> = texts.iter().map(|text| self.body(text)).collect();
        self.0.embed_documents(&texts, cancel)
    }

    fn embed_query(&self, text: &str, cancel: &CancelToken) -> Result<Vector> {
        self.0.embed_query(self.body(text), cancel)
    }

    fn count_tokens(&self, text: &str) -> usize {
        match self.1 {
            PreprocessingFault::RawTokenCount => text.chars().count(),
            _ => self.0.count_tokens(self.body(text)),
        }
    }
}

#[test]
fn embedder_suite_detects_wrong_preprocessing() {
    for (fault, violation) in [
        (
            PreprocessingFault::Whitespace,
            "surrounding whitespace does not change embeddings",
        ),
        (
            PreprocessingFault::Nfc,
            "canonically equivalent bodies produce the same embeddings",
        ),
        (
            PreprocessingFault::EmptyBody,
            "empty preprocessed bodies are rejected",
        ),
        (
            PreprocessingFault::RawTokenCount,
            "count_tokens counts the preprocessed body",
        ),
    ] {
        assert_eq!(
            embedder_suite(
                || Ok(Box::new(IncorrectPreprocessing(
                    FakeEmbedder::new(profile("one", 5)),
                    fault
                ))),
                &"x".repeat(512),
                &"x".repeat(513),
            ),
            Err(SuiteError::Violation(violation))
        );
    }
}

fn descriptor(model_id: &str, dimensions: usize) -> ModelDescriptor {
    ModelDescriptor {
        profile: profile(model_id, dimensions),
        name: model_id.to_owned(),
        download_urls: Vec::new(),
    }
}

#[test]
fn model_factory_keeps_two_loaded_profiles_available() {
    let a = descriptor("one", 5);
    let b = descriptor("two", 7);
    embedder_factory_suite(
        || Ok(Box::new(FakeEmbedderFactory)),
        [(&a, Path::new("one.gguf")), (&b, Path::new("two.gguf"))],
    )
    .unwrap();
}

struct OnlyOneModel(EmbeddingProfile);

impl EmbedderFactory for OnlyOneModel {
    fn load(&self, _: &ModelDescriptor, _: &Path) -> Result<Arc<dyn Embedder>> {
        Ok(Arc::new(FakeEmbedder::new(self.0.clone())))
    }
}

#[test]
fn factory_suite_rejects_returning_the_first_model_for_a_new_profile() {
    let a = descriptor("one", 5);
    let b = descriptor("two", 7);
    assert_eq!(
        embedder_factory_suite(
            || Ok(Box::new(OnlyOneModel(a.profile.clone()))),
            [(&a, Path::new("one.gguf")), (&b, Path::new("two.gguf"))],
        ),
        Err(SuiteError::Violation("second loaded model profile"))
    );
}

struct IgnoringPreprocessingVersion;

impl EmbedderFactory for IgnoringPreprocessingVersion {
    fn load(&self, descriptor: &ModelDescriptor, _: &Path) -> Result<Arc<dyn Embedder>> {
        Ok(Arc::new(FakeEmbedder::new(EmbeddingProfile {
            preprocessing_version: 1,
            ..descriptor.profile.clone()
        })))
    }
}

#[test]
fn factory_suite_rejects_accepting_an_unsupported_preprocessing_version() {
    let a = descriptor("one", 5);
    let b = descriptor("two", 7);
    assert_eq!(
        embedder_factory_suite(
            || Ok(Box::new(IgnoringPreprocessingVersion)),
            [(&a, Path::new("one.gguf")), (&b, Path::new("two.gguf"))],
        ),
        Err(SuiteError::Violation(
            "unsupported preprocessing version is rejected"
        ))
    );
}
fn chat_client(case: ChatCase) -> FakeChatClient {
    let delta = |text: &str| {
        Ok(ChatEvent::Delta {
            text: text.to_owned(),
        })
    };
    match case {
        ChatCase::Complete | ChatCase::Cancel => {
            FakeChatClient::new(vec![delta("one"), delta(" two"), Ok(ChatEvent::Finished)])
                .with_delay(Duration::from_millis(1))
        }
        ChatCase::Fail => {
            FakeChatClient::new(vec![delta("partial"), Err(PortError::NetworkInterrupted)])
        }
        ChatCase::CancelWhileIdle => FakeChatClient::new(vec![Ok(ChatEvent::Finished)])
            .with_delay(Duration::from_millis(400)),
    }
}

fn chat_input(client: Box<dyn ChatClient>) -> ChatInput {
    ChatInput {
        client,
        endpoint: Endpoint {
            format: ChatApiFormat::OpenAi,
            base_url: "http://localhost".to_owned(),
            api_key: "test-key".to_owned(),
            timeout: Duration::from_secs(1),
        },
        request: ChatRequest {
            model: "test-model".to_owned(),
            messages: vec![ChatMessage {
                role: ChatRole::User,
                text: "test prompt".to_owned(),
            }],
            max_output_tokens: 32,
        },
    }
}

#[test]
fn scripted_chat_follows_the_stream_contract() {
    chat_client_suite(|case| Ok(chat_input(Box::new(chat_client(case))))).unwrap();
}

struct HidingChatError(FakeChatClient);
struct HidingStream(Box<dyn ChatEventStream>);

impl ChatClient for HidingChatError {
    fn stream(
        &self,
        endpoint: &Endpoint,
        request: ChatRequest,
        cancel: &CancelToken,
    ) -> Result<Box<dyn ChatEventStream>> {
        Ok(Box::new(HidingStream(
            self.0.stream(endpoint, request, cancel)?,
        )))
    }
}

impl ChatEventStream for HidingStream {
    fn next(&mut self) -> Option<Result<ChatEvent>> {
        match self.0.next() {
            Some(Err(PortError::NetworkInterrupted)) => None,
            event => event,
        }
    }
}

#[test]
fn chat_suite_rejects_silent_end_after_provider_error() {
    assert_eq!(
        chat_client_suite(|case| Ok(chat_input(Box::new(HidingChatError(chat_client(case)))))),
        Err(SuiteError::Violation("terminal stream error"))
    );
}

struct UninterruptibleIdleRead(FakeChatClient);

impl ChatClient for UninterruptibleIdleRead {
    fn stream(
        &self,
        endpoint: &Endpoint,
        request: ChatRequest,
        _: &CancelToken,
    ) -> Result<Box<dyn ChatEventStream>> {
        self.0.stream(endpoint, request, &CancelToken::new())
    }
}

#[test]
fn chat_suite_rejects_ignoring_cancellation_while_waiting_for_body() {
    let result = chat_client_suite(|case| {
        let idle = matches!(case, ChatCase::CancelWhileIdle);
        let client = chat_client(case);
        let client: Box<dyn ChatClient> = if idle {
            Box::new(UninterruptibleIdleRead(client))
        } else {
            Box::new(client)
        };
        Ok(chat_input(client))
    });

    assert_eq!(
        result,
        Err(SuiteError::Violation(
            "idle stream returns Cancelled within 100 ms"
        ))
    );
}
