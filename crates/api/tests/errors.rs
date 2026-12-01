mod support;

use std::collections::BTreeSet;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use mkcore::*;
use serde::Deserialize;
use support::{open, Resolver, Sched, Secrets};

#[derive(Default)]
struct Coverage(BTreeSet<String>);

impl Coverage {
    fn record(&mut self, error: ErrorInfo, expected: ErrorCode) {
        assert_eq!(error.code, expected);
        assert_eq!(error.retryable, expected.retryable());
        self.0.insert(format!("{:?}", error.code));
    }

    fn record_result<T>(&mut self, result: CoreResult<T>, expected: ErrorCode) {
        let Err(CoreError::Failure { info }) = result else {
            panic!("expected {expected:?}, got success");
        };
        self.record(info, expected);
    }
}

const TIMEOUT: Duration = Duration::from_secs(5);
const GROUP: &str = "group-default";
const LIBRARY: &str = "lib-1";

struct Pdf {
    name: &'static str,
    response: Mutex<Result<Vec<u8>, AdapterError>>,
    gate: Option<(mpsc::SyncSender<()>, Mutex<mpsc::Receiver<()>>)>,
}

impl Pdf {
    fn new(name: &'static str, response: Result<Vec<u8>, AdapterError>) -> Self {
        Self {
            name,
            response: Mutex::new(response),
            gate: None,
        }
    }

    fn input(name: &'static str) -> Self {
        Self::new(name, Ok(format!("%PDF-1.4 {name}").into_bytes()))
    }
}

impl FileSource for Pdf {
    fn name(&self) -> String {
        self.name.into()
    }

    fn size(&self) -> Option<i64> {
        None
    }

    fn read(&self, max_len: i32) -> Result<Vec<u8>, AdapterError> {
        let response = std::mem::replace(&mut *self.response.lock().unwrap(), Ok(Vec::new()))?;
        if let Some((entered, resume)) = &self.gate {
            if !response.is_empty() {
                entered.send(()).unwrap();
                resume.lock().unwrap().recv_timeout(TIMEOUT).unwrap();
            }
        }
        assert!(response.len() <= max_len as usize);
        Ok(response)
    }

    fn persistent_token(&self) -> Option<String> {
        None
    }

    fn finish(&self) {}
}

async fn start_import(core: &Core, file: Pdf) -> String {
    core.documents()
        .import_files(vec![Arc::new(file)], GROUP.into())
        .await
        .unwrap()
}

async fn import_outcome(core: &Core, id: &str) -> ImportOutcome {
    let jobs = core.jobs();
    let events = jobs.watch_job(id.into());
    let result = tokio::time::timeout(TIMEOUT, async {
        while events.next().await.is_some() {}
        // A cancelled job publishes its terminal state before the file closes.
        loop {
            match jobs.job_result(id.into()).await {
                Err(CoreError::Failure { info }) if info.code == ErrorCode::JobNotFinished => {
                    tokio::time::sleep(Duration::from_millis(5)).await;
                }
                result => break result.unwrap(),
            }
        }
    })
    .await
    .expect("import job must finish");
    let JobResult::Import { mut items } = result else {
        panic!("expected import result, got {result:?}");
    };
    assert_eq!(items.len(), 1);
    items.remove(0).outcome
}

async fn import_document(core: &Core, name: &'static str) -> String {
    let job = start_import(core, Pdf::input(name)).await;
    let outcome = import_outcome(core, &job).await;
    let ImportOutcome::Imported { doc_id } = outcome else {
        panic!("expected imported document, got {outcome:?}");
    };
    doc_id
}

fn import_failure(coverage: &mut Coverage, outcome: ImportOutcome, code: ErrorCode) {
    let ImportOutcome::Failed { error } = outcome else {
        panic!("expected {code:?}, got {outcome:?}");
    };
    coverage.record(error, code);
}

async fn errors_scenario_reports_pdf_failures_in_import_results(coverage: &mut Coverage) {
    let core = open("/tmp/mk-a3-errors-pdf", "errors").await;
    core.jobs().enter_foreground().await.unwrap();
    let normal = open("/tmp/mk-a3-default-pdf", "default").await;
    normal.jobs().enter_foreground().await.unwrap();
    for (name, expected) in [
        ("fake-encrypted.pdf", ErrorCode::PdfEncrypted),
        ("fake-corrupted.pdf", ErrorCode::PdfCorrupted),
        ("fake-no-text.pdf", ErrorCode::PdfNoText),
        ("fake-internal.pdf", ErrorCode::Internal),
        ("fake-storage-full.pdf", ErrorCode::StorageFull),
    ] {
        let id = start_import(&core, Pdf::input(name)).await;
        import_failure(coverage, import_outcome(&core, &id).await, expected);
        import_document(&normal, name).await;
    }
}

async fn imports_surface_adapter_errors_and_non_pdf_content(coverage: &mut Coverage) {
    let core = open("/tmp/mk-a3-errors-import-input", "empty").await;
    core.jobs().enter_foreground().await.unwrap();
    for (file, expected) in [
        (
            Pdf::new("unreadable.pdf", Err(AdapterError::NotFound)),
            ErrorCode::FileUnreadable,
        ),
        (
            Pdf::new("permission.pdf", Err(AdapterError::PermissionDenied)),
            ErrorCode::FilePermissionDenied,
        ),
        (
            Pdf::new("cloud.pdf", Err(AdapterError::NotDownloaded)),
            ErrorCode::FileNotDownloaded,
        ),
        (
            Pdf::new("misnamed.pdf", Ok(b"not a PDF".to_vec())),
            ErrorCode::NotPdf,
        ),
    ] {
        let id = start_import(&core, file).await;
        import_failure(coverage, import_outcome(&core, &id).await, expected);
    }
}

async fn cancelling_an_active_import_reports_the_discarded_file(coverage: &mut Coverage) {
    let core = open("/tmp/mk-a3-errors-cancel-import", "empty").await;
    core.jobs().enter_foreground().await.unwrap();
    let (entered, reading) = mpsc::sync_channel(1);
    let (resume, gate) = mpsc::channel();
    let mut file = Pdf::input("cancelled.pdf");
    file.gate = Some((entered, Mutex::new(gate)));
    let id = start_import(&core, file).await;
    reading.recv_timeout(TIMEOUT).unwrap();
    let jobs = core.jobs();
    jobs.cancel_job(id.clone()).await.unwrap();
    let pending = jobs.job_result(id.clone()).await;
    resume.send(()).unwrap();
    coverage.record_result(pending, ErrorCode::JobNotFinished);
    import_failure(
        coverage,
        import_outcome(&core, &id).await,
        ErrorCode::Cancelled,
    );
    assert!(matches!(
        jobs.get_job(id).await.unwrap().state,
        JobState::Cancelled
    ));
    assert_eq!(
        core.groups().list_groups().await.unwrap()[0].document_count,
        0
    );
}

const CONNECTION_FAILURES: [(&str, ErrorCode); 10] = [
    ("fake-api-key-invalid", ErrorCode::ApiKeyInvalid),
    ("fake-rate-limited", ErrorCode::RateLimited),
    ("fake-model-not-found", ErrorCode::ProviderModelNotFound),
    ("fake-content-rejected", ErrorCode::ContentRejected),
    ("fake-provider-unavailable", ErrorCode::ProviderUnavailable),
    ("fake-provider-error", ErrorCode::ProviderError),
    ("fake-network-unavailable", ErrorCode::NetworkUnavailable),
    ("fake-network-timeout", ErrorCode::NetworkTimeout),
    ("fake-network-interrupted", ErrorCode::NetworkInterrupted),
    ("fake-tls-error", ErrorCode::TlsError),
];

fn connection(model_name: &str) -> ConnectionTest {
    ConnectionTest {
        api_format: ApiFormat::OpenAi,
        base_url: "https://example.invalid/v1".into(),
        api_key: Some("fake-key".into()),
        provider_id: None,
        model_name: model_name.into(),
    }
}

async fn errors_scenario_reports_connection_failures_without_network(coverage: &mut Coverage) {
    let core = open("/tmp/mk-a3-errors-connection", "errors").await;
    let normal = open("/tmp/mk-a3-default-connection", "default").await;
    for (model, code) in CONNECTION_FAILURES {
        let result = core
            .providers()
            .test_connection(connection(model))
            .await
            .unwrap();
        assert!(!result.ok, "{model} unexpectedly passed");
        assert!(result.latency_ms.is_none());
        let error = result.error.unwrap();
        assert!(!error.detail.contains("fake-key"));
        coverage.record(error, code);
        assert!(
            normal
                .providers()
                .test_connection(connection(model))
                .await
                .unwrap()
                .ok
        );
    }
    assert!(
        core.providers()
            .test_connection(connection("normal-model"))
            .await
            .unwrap()
            .ok
    );
}

async fn collect_answer(stream: Arc<AnswerStream>, question: &str) -> (String, Turn) {
    tokio::time::timeout(TIMEOUT, async {
        assert!(matches!(
            stream.next().await,
            Some(AnswerEvent::Started { question: actual, .. }) if actual == question
        ));
        let mut deltas = String::new();
        loop {
            match stream.next().await.expect("Finished event") {
                AnswerEvent::Delta { text } => deltas.push_str(&text),
                AnswerEvent::Finished { turn } => {
                    assert!(stream.next().await.is_none());
                    return (deltas, turn);
                }
                _ => {}
            }
        }
    })
    .await
    .expect("answer stream must finish")
}

async fn errors_scenario_ends_failed_turns_and_keeps_partial_answers(coverage: &mut Coverage) {
    let core = open("/tmp/mk-a3-errors-chat", "errors").await;
    let normal = open("/tmp/mk-a3-default-chat", "default").await;
    let chat = core
        .chats()
        .create_chat(LIBRARY.into(), None)
        .await
        .unwrap();
    let normal_chat = normal
        .chats()
        .create_chat(LIBRARY.into(), None)
        .await
        .unwrap();
    for (marker, code) in CONNECTION_FAILURES
        .into_iter()
        .chain([("fake-context-too-small", ErrorCode::ContextTooSmall)])
    {
        let stream = core
            .chats()
            .ask(chat.id.clone(), marker.into())
            .await
            .unwrap();
        let (deltas, turn) = collect_answer(stream, marker).await;
        let TurnStatus::Failed { error } = turn.status else {
            panic!("expected {code:?}, got {:?}", turn.status);
        };
        let partial = matches!(code, ErrorCode::RateLimited | ErrorCode::NetworkInterrupted);
        assert_eq!(!deltas.is_empty(), partial);
        assert_eq!(turn.answer, deltas);
        assert!(!error.detail.contains(marker));
        let saved = core.chats().get_chat(chat.id.clone()).await.unwrap();
        let saved = saved.turns.last().unwrap();
        assert_eq!(saved.id, turn.id);
        assert_eq!(saved.answer, deltas);
        let TurnStatus::Failed { error: saved_error } = &saved.status else {
            panic!("failed turn was not saved");
        };
        assert_eq!(saved_error.code, error.code);
        coverage.record(error, code);
        let stream = normal
            .chats()
            .ask(normal_chat.id.clone(), marker.into())
            .await
            .unwrap();
        let (complete, turn) = collect_answer(stream, marker).await;
        assert!(matches!(turn.status, TurnStatus::Complete));
        assert!(!complete.is_empty());
        if partial {
            assert!(complete.starts_with(&deltas) && complete.len() > deltas.len());
        }
    }
    let near_match = "fake-rate-limited ";
    let stream = core.chats().ask(chat.id, near_match.into()).await.unwrap();
    let (_, turn) = collect_answer(stream, near_match).await;
    assert!(matches!(turn.status, TurnStatus::Complete));
}

async fn invalid_group_operations_report_natural_errors(coverage: &mut Coverage) {
    let core = open("/tmp/mk-a3-errors-group-api", "empty").await;
    let groups = core.groups();
    coverage.record_result(
        groups.delete_group("missing".into()).await,
        ErrorCode::NotFound,
    );
    coverage.record_result(
        groups.create_group(" ".into()).await,
        ErrorCode::InvalidArgument,
    );
    groups.create_group("Existing".into()).await.unwrap();
    coverage.record_result(
        groups.create_group("Existing".into()).await,
        ErrorCode::NameConflict,
    );
    coverage.record_result(
        groups.delete_group(GROUP.into()).await,
        ErrorCode::NotAllowed,
    );
}

async fn chat_and_search_preconditions_report_natural_errors(coverage: &mut Coverage) {
    let mut request = config("/tmp/mk-a3-errors-chat-api", "default");
    request.fake.as_mut().unwrap().speed = 1.0;
    let core = open_with(request, Arc::new(Secrets(Mutex::new(vec![]))))
        .await
        .unwrap();
    let chats = core.chats();
    let chat = chats.create_chat(LIBRARY.into(), None).await.unwrap();
    let stream = chats.ask(chat.id.clone(), "ordinary".into()).await.unwrap();
    stream.next().await.expect("active turn");
    let pending = chats.ask(chat.id.clone(), "next".into()).await;
    stream.cancel();
    coverage.record_result(pending, ErrorCode::ChatBusy);
    tokio::time::timeout(TIMEOUT, async { while stream.next().await.is_some() {} })
        .await
        .unwrap();

    let libraries = core.libraries();
    let members = libraries.get_library(LIBRARY.into()).await.unwrap().members;
    libraries
        .remove_members(
            LIBRARY.into(),
            members.into_iter().map(|m| m.doc_id).collect(),
        )
        .await
        .unwrap();
    coverage.record_result(
        core.search()
            .search(LIBRARY.into(), "query".into(), 5)
            .await,
        ErrorCode::LibraryEmpty,
    );
    libraries.delete_library(LIBRARY.into()).await.unwrap();
    coverage.record_result(
        chats.ask(chat.id, "ordinary".into()).await,
        ErrorCode::ChatReadOnly,
    );

    let empty = open("/tmp/mk-a3-errors-privacy", "empty").await;
    empty.jobs().enter_foreground().await.unwrap();
    let doc_id = import_document(&empty, "privacy.pdf").await;
    let library_id = empty
        .libraries()
        .create_library(
            "Privacy".into(),
            vec![MemberSelection::Document { id: doc_id }],
        )
        .await
        .unwrap()
        .library
        .id;
    coverage.record_result(
        empty.chats().create_chat(library_id.clone(), None).await,
        ErrorCode::ModelNotConfigured,
    );
    let provider = empty.providers().list_providers().await.unwrap().remove(0);
    let model = ModelRef {
        provider_id: provider.id,
        model_id: provider.models[0].id.clone(),
    };
    let chat = empty
        .chats()
        .create_chat(library_id, Some(model))
        .await
        .unwrap();
    coverage.record_result(
        empty.chats().ask(chat.id.clone(), "ordinary".into()).await,
        ErrorCode::PrivacyNoticeRequired,
    );
    empty
        .providers()
        .acknowledge_privacy_notice()
        .await
        .unwrap();
    coverage.record_result(
        empty.chats().ask(chat.id, "ordinary".into()).await,
        ErrorCode::ApiKeyMissing,
    );
}

async fn a_second_model_switch_conflicts(coverage: &mut Coverage) {
    let core = open("/tmp/mk-a3-errors-model-switch", "empty").await;
    let models = core.embedding_models();
    let id = models
        .list_models()
        .await
        .unwrap()
        .into_iter()
        .find(|m| !m.is_current)
        .unwrap()
        .id;
    models.switch_model(id.clone()).await.unwrap();
    coverage.record_result(models.switch_model(id).await, ErrorCode::JobConflict);
}

fn config(root: &str, scenario: &str) -> CoreConfig {
    CoreConfig {
        data_dir: format!("{root}/data"),
        cache_dir: format!("{root}/cache"),
        device: DeviceProfile {
            max_threads: 4,
            memory_budget_mb: 512,
            embed_batch_size: 16,
        },
        fake: Some(FakeOptions {
            scenario: scenario.into(),
            speed: 50.0,
            persist: false,
        }),
    }
}

async fn open_with(config: CoreConfig, secrets: Arc<dyn SecretStore>) -> CoreResult<Arc<Core>> {
    open_core(config, secrets, Arc::new(Sched), Arc::new(Resolver)).await
}

struct LockedSecrets;

impl SecretStore for LockedSecrets {
    fn get(&self, _: String) -> Result<Option<String>, AdapterError> {
        Err(AdapterError::Unavailable)
    }

    fn set(&self, _: String, _: String) -> Result<(), AdapterError> {
        Err(AdapterError::Unavailable)
    }

    fn delete(&self, _: String) -> Result<(), AdapterError> {
        Err(AdapterError::Unavailable)
    }

    fn list_keys(&self) -> Result<Vec<String>, AdapterError> {
        Err(AdapterError::Unavailable)
    }
}

async fn open_reports_storage_and_secret_errors(coverage: &mut Coverage) {
    let root = "/tmp/mk-a3-errors-open";
    let secrets = Arc::new(Secrets(Mutex::new(vec![])));
    let core = open(root, "empty").await;
    coverage.record_result(
        open_with(config(root, "empty"), secrets.clone()).await,
        ErrorCode::StorageLocked,
    );
    drop(core);
    coverage.record_result(
        open_with(config(root, "empty"), Arc::new(LockedSecrets)).await,
        ErrorCode::SecretUnavailable,
    );

    let mut request = config(root, "errors");
    request.data_dir = format!("{root}/fake-storage-corrupted");
    coverage.record_result(
        open_with(request.clone(), secrets.clone()).await,
        ErrorCode::StorageCorrupted,
    );
    request.fake.as_mut().unwrap().scenario = "default".into();
    open_with(request, secrets).await.unwrap();
}

async fn finished_job(core: &Core, id: &str) -> JobState {
    let jobs = core.jobs();
    let events = jobs.watch_job(id.into());
    tokio::time::timeout(TIMEOUT, async { while events.next().await.is_some() {} })
        .await
        .expect("model job must finish");
    jobs.get_job(id.into()).await.unwrap().state
}

async fn add_for_embedding(core: &Core, name: &'static str) -> (String, MembershipChange) {
    let id = import_document(core, name).await;
    let change = core
        .libraries()
        .create_library(
            name.into(),
            vec![MemberSelection::Document { id: id.clone() }],
        )
        .await
        .unwrap();
    (id, change)
}

async fn model_failures_mark_documents_and_retry_failed_recovers(coverage: &mut Coverage) {
    let core = open("/tmp/mk-a3-errors-embedding", "errors").await;
    let normal = open("/tmp/mk-a3-default-embedding", "default").await;
    core.jobs().enter_foreground().await.unwrap();
    normal.jobs().enter_foreground().await.unwrap();

    for (name, download_error, embed_code) in [
        (
            "fake-model-download-failed.pdf",
            Some(ErrorCode::ModelDownloadFailed),
            ErrorCode::ModelDownloadFailed,
        ),
        (
            "fake-model-checksum-mismatch.pdf",
            Some(ErrorCode::ModelChecksumMismatch),
            ErrorCode::ModelDownloadFailed,
        ),
        (
            "fake-model-not-downloaded.pdf",
            None,
            ErrorCode::ModelNotDownloaded,
        ),
        (
            "fake-embedding-failed.pdf",
            None,
            ErrorCode::EmbeddingFailed,
        ),
        ("fake-out-of-memory.pdf", None, ErrorCode::OutOfMemory),
    ] {
        let (doc, change) = add_for_embedding(&core, name).await;
        if let Some(code) = download_error {
            let job = change
                .download_job
                .as_deref()
                .expect("download job for the marker");
            let state = finished_job(&core, job).await;
            let JobState::Failed { error } = state else {
                panic!("expected failed download, got {state:?}");
            };
            coverage.record(error, code);
            assert!(matches!(
                core.embedding_models()
                    .current_model()
                    .await
                    .unwrap()
                    .download,
                DownloadState::NotDownloaded
            ));
        } else {
            assert!(change.download_job.is_none());
        }
        let embed_job = change.embed_job.as_deref().unwrap();
        let state = finished_job(&core, embed_job).await;
        let JobState::Failed { error } = state else {
            panic!("expected failed embedding job, got {state:?}");
        };
        coverage.record(error, embed_code.clone());
        let JobResult::Embed { failed_docs } =
            core.jobs().job_result(embed_job.into()).await.unwrap()
        else {
            panic!("expected embedding result");
        };
        assert!(failed_docs.contains(&doc));
        let state = core
            .documents()
            .get_document(doc.clone())
            .await
            .unwrap()
            .embedding;
        let EmbeddingState::Failed { error } = state else {
            panic!("expected failed document, got {state:?}");
        };
        coverage.record(error, embed_code);
        let retry = core
            .libraries()
            .retry_failed(change.library.id)
            .await
            .unwrap();
        assert!(matches!(
            finished_job(&core, retry.embed_job.as_deref().unwrap()).await,
            JobState::Completed
        ));
        assert_eq!(
            core.documents().get_document(doc).await.unwrap().embedding,
            EmbeddingState::Embedded
        );

        let (doc, change) = add_for_embedding(&normal, name).await;
        assert!(change.download_job.is_none());
        assert!(matches!(
            finished_job(&normal, change.embed_job.as_deref().unwrap()).await,
            JobState::Completed
        ));
        assert_eq!(
            normal
                .documents()
                .get_document(doc)
                .await
                .unwrap()
                .embedding,
            EmbeddingState::Embedded
        );
    }
}

#[derive(Debug, thiserror::Error)]
#[error("unknown error code")]
struct UnknownErrorCode(&'static [&'static str]);

impl serde::de::Error for UnknownErrorCode {
    fn custom<T: std::fmt::Display>(message: T) -> Self {
        panic!("unexpected enum decoding error: {message}");
    }

    fn unknown_variant(_: &str, expected: &'static [&'static str]) -> Self {
        Self(expected)
    }
}

#[tokio::test]
async fn an_answer_stream_keeps_its_session_until_finished() {
    let core = open("/tmp/mk-a3-error-stream-ownership", "default").await;
    let chat = core
        .chats()
        .create_chat(LIBRARY.into(), None)
        .await
        .unwrap();
    let question = "normal question";
    let stream = core.chats().ask(chat.id, question.into()).await.unwrap();
    drop(core);
    let (_, turn) = collect_answer(stream, question).await;
    assert!(matches!(turn.status, TurnStatus::Complete));
}

#[tokio::test]
async fn all_frozen_error_codes_have_scenarios() {
    let mut coverage = Coverage::default();
    model_failures_mark_documents_and_retry_failed_recovers(&mut coverage).await;
    errors_scenario_reports_pdf_failures_in_import_results(&mut coverage).await;
    errors_scenario_reports_connection_failures_without_network(&mut coverage).await;
    errors_scenario_ends_failed_turns_and_keeps_partial_answers(&mut coverage).await;
    imports_surface_adapter_errors_and_non_pdf_content(&mut coverage).await;
    cancelling_an_active_import_reports_the_discarded_file(&mut coverage).await;
    invalid_group_operations_report_natural_errors(&mut coverage).await;
    chat_and_search_preconditions_report_natural_errors(&mut coverage).await;
    a_second_model_switch_conflicts(&mut coverage).await;
    open_reports_storage_and_secret_errors(&mut coverage).await;

    // Serde supplies the complete variant inventory when it sees an unknown code.
    let unknown = serde::de::value::StrDeserializer::<UnknownErrorCode>::new("__unknown__");
    let variants = ErrorCode::deserialize(unknown)
        .unwrap_err()
        .0
        .iter()
        .map(|code| (*code).to_owned())
        .collect::<BTreeSet<_>>();
    assert_eq!(coverage.0, variants);
}

#[tokio::test]
async fn failed_provider_deletion_reports_the_cleared_key() {
    let root = format!("/tmp/mk-a3-errors-provider-{}", std::process::id());
    let mut request = config(&root, "empty");
    request.fake.as_mut().unwrap().persist = true;
    let staging_path = std::path::Path::new(&request.data_dir).join("fake-state.tmp");
    let secrets = Arc::new(Secrets(Mutex::new(vec![])));
    let core = open_with(request, secrets.clone()).await.unwrap();
    let providers = core.providers();
    let provider = providers
        .create_custom_provider(CustomProviderInput {
            name: "Example".into(),
            api_format: ApiFormat::OpenAi,
            base_url: "https://example.invalid/v1".into(),
        })
        .await
        .unwrap();
    providers
        .set_api_key(provider.id.clone(), "sample-key".into())
        .await
        .unwrap();
    std::fs::create_dir(staging_path).unwrap();

    let mut coverage = Coverage::default();
    coverage.record_result(
        providers.delete_custom_provider(provider.id.clone()).await,
        ErrorCode::StorageFull,
    );
    let remaining = providers
        .list_providers()
        .await
        .unwrap()
        .into_iter()
        .find(|stored| stored.id == provider.id)
        .expect("provider remains after a failed checkpoint");
    assert!(secrets
        .get(format!("mk.provider.{}", provider.id))
        .unwrap()
        .is_none());
    assert!(!remaining.has_api_key);

    drop(providers);
    drop(core);
    std::fs::remove_dir_all(root).unwrap();
}
