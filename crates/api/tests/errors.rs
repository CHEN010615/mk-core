mod support;

use std::collections::BTreeSet;
use std::sync::{mpsc, Arc, Mutex};
use std::time::Duration;

use mk_ports::status;
use mkcore::*;
use support::{open, Resolver, Sched, Secrets};

#[derive(Default)]
struct Coverage(BTreeSet<u32>);

impl Coverage {
    fn record(&mut self, error: Status, expected: u32) {
        assert_eq!(
            error,
            Status {
                code: expected,
                retryable: status::retryable(expected)
            }
        );
        self.0.insert(error.code);
    }

    fn record_result<T>(&mut self, result: CoreResult<T>, expected: u32) {
        let Err(CoreError::Failure { status: info }) = result else {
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
                Err(CoreError::Failure { status: info })
                    if info.code == status::JOB_NOT_FINISHED =>
                {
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
    assert_eq!(outcome.status.code, status::OK);
    assert!(outcome.existing_doc_id.is_none() && outcome.existing_name.is_none());
    outcome.doc_id.expect("imported document ID")
}

fn import_failure(coverage: &mut Coverage, outcome: ImportOutcome, code: u32) {
    assert!(outcome.doc_id.is_none());
    assert!(outcome.existing_doc_id.is_none() && outcome.existing_name.is_none());
    coverage.record(outcome.status, code);
}

async fn errors_scenario_reports_pdf_failures_in_import_results(coverage: &mut Coverage) {
    let core = open("/tmp/mk-a3-errors-pdf", "errors").await;
    core.jobs().enter_foreground().await.unwrap();
    let normal = open("/tmp/mk-a3-default-pdf", "default").await;
    normal.jobs().enter_foreground().await.unwrap();
    for (name, expected) in [
        ("fake-encrypted.pdf", status::PDF_ENCRYPTED),
        ("fake-corrupted.pdf", status::PDF_CORRUPTED),
        ("fake-no-text.pdf", status::PDF_NO_TEXT),
        ("fake-internal.pdf", status::INTERNAL),
        ("fake-storage-full.pdf", status::STORAGE_FULL),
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
            Pdf::new(
                "unreadable.pdf",
                Err(AdapterError::Failure {
                    code: status::NOT_FOUND,
                }),
            ),
            status::FILE_UNREADABLE,
        ),
        (
            Pdf::new(
                "permission.pdf",
                Err(AdapterError::Failure {
                    code: status::FILE_PERMISSION_DENIED,
                }),
            ),
            status::FILE_PERMISSION_DENIED,
        ),
        (
            Pdf::new(
                "cloud.pdf",
                Err(AdapterError::Failure {
                    code: status::FILE_NOT_DOWNLOADED,
                }),
            ),
            status::FILE_NOT_DOWNLOADED,
        ),
        (
            Pdf::new("misnamed.pdf", Ok(b"not a PDF".to_vec())),
            status::NOT_PDF,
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
    coverage.record_result(pending, status::JOB_NOT_FINISHED);
    import_failure(
        coverage,
        import_outcome(&core, &id).await,
        status::CANCELLED,
    );
    assert_eq!(
        jobs.get_job(id).await.unwrap().state.status.code,
        status::CANCELLED
    );
    assert_eq!(
        core.groups().list_groups().await.unwrap()[0].document_count,
        0
    );
}

const CONNECTION_FAILURES: [(&str, u32); 10] = [
    ("fake-api-key-invalid", status::API_KEY_INVALID),
    ("fake-rate-limited", status::RATE_LIMITED),
    ("fake-model-not-found", status::PROVIDER_MODEL_NOT_FOUND),
    ("fake-content-rejected", status::CONTENT_REJECTED),
    ("fake-provider-unavailable", status::PROVIDER_UNAVAILABLE),
    ("fake-provider-error", status::PROVIDER_ERROR),
    ("fake-network-unavailable", status::NETWORK_UNAVAILABLE),
    ("fake-network-timeout", status::NETWORK_TIMEOUT),
    ("fake-network-interrupted", status::NETWORK_INTERRUPTED),
    ("fake-tls-error", status::TLS_ERROR),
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
        assert!(result.latency_ms.is_none());
        coverage.record(result.status, code);
        let success = normal
            .providers()
            .test_connection(connection(model))
            .await
            .unwrap();
        assert_eq!(
            success.status,
            Status {
                code: status::OK,
                retryable: false
            }
        );
        assert!(success.latency_ms.is_some());
    }
    let success = core
        .providers()
        .test_connection(connection("normal-model"))
        .await
        .unwrap();
    assert_eq!(
        success.status,
        Status {
            code: status::OK,
            retryable: false
        }
    );
    assert!(success.latency_ms.is_some());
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
        .chain([("fake-context-too-small", status::CONTEXT_TOO_SMALL)])
    {
        let stream = core
            .chats()
            .ask(chat.id.clone(), marker.into())
            .await
            .unwrap();
        let (deltas, turn) = collect_answer(stream, marker).await;
        let partial = matches!(code, status::RATE_LIMITED | status::NETWORK_INTERRUPTED);
        assert_eq!(!deltas.is_empty(), partial);
        assert_eq!(turn.answer, deltas);
        let saved = core.chats().get_chat(chat.id.clone()).await.unwrap();
        let saved = saved.turns.last().unwrap();
        assert_eq!(saved.id, turn.id);
        assert_eq!(saved.answer, deltas);
        assert_eq!(saved.status.status, turn.status.status);
        coverage.record(turn.status.status, code);
        let stream = normal
            .chats()
            .ask(normal_chat.id.clone(), marker.into())
            .await
            .unwrap();
        let (complete, turn) = collect_answer(stream, marker).await;
        assert_eq!(turn.status.status.code, status::OK);
        assert!(!complete.is_empty());
        if partial {
            assert!(complete.starts_with(&deltas) && complete.len() > deltas.len());
        }
    }
    let near_match = "fake-rate-limited ";
    let stream = core.chats().ask(chat.id, near_match.into()).await.unwrap();
    let (_, turn) = collect_answer(stream, near_match).await;
    assert_eq!(turn.status.status.code, status::OK);
}

async fn invalid_group_operations_report_natural_errors(coverage: &mut Coverage) {
    let core = open("/tmp/mk-a3-errors-group-api", "empty").await;
    let groups = core.groups();
    coverage.record_result(
        groups.delete_group("missing".into()).await,
        status::NOT_FOUND,
    );
    coverage.record_result(
        groups.create_group(" ".into()).await,
        status::INVALID_ARGUMENT,
    );
    groups.create_group("Existing".into()).await.unwrap();
    coverage.record_result(
        groups.create_group("Existing".into()).await,
        status::NAME_CONFLICT,
    );
    coverage.record_result(groups.delete_group(GROUP.into()).await, status::NOT_ALLOWED);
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
    coverage.record_result(pending, status::CHAT_BUSY);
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
        status::LIBRARY_EMPTY,
    );
    libraries.delete_library(LIBRARY.into()).await.unwrap();
    coverage.record_result(
        chats.ask(chat.id, "ordinary".into()).await,
        status::CHAT_READ_ONLY,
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
        status::MODEL_NOT_CONFIGURED,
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
        status::PRIVACY_NOTICE_REQUIRED,
    );
    empty
        .providers()
        .acknowledge_privacy_notice()
        .await
        .unwrap();
    coverage.record_result(
        empty.chats().ask(chat.id, "ordinary".into()).await,
        status::API_KEY_MISSING,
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
    coverage.record_result(models.switch_model(id).await, status::JOB_CONFLICT);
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
        Err(AdapterError::Failure {
            code: status::SECRET_UNAVAILABLE,
        })
    }

    fn set(&self, _: String, _: String) -> Result<(), AdapterError> {
        Err(AdapterError::Failure {
            code: status::SECRET_UNAVAILABLE,
        })
    }

    fn delete(&self, _: String) -> Result<(), AdapterError> {
        Err(AdapterError::Failure {
            code: status::SECRET_UNAVAILABLE,
        })
    }

    fn list_keys(&self) -> Result<Vec<String>, AdapterError> {
        Err(AdapterError::Failure {
            code: status::SECRET_UNAVAILABLE,
        })
    }
}

async fn open_reports_storage_and_secret_errors(coverage: &mut Coverage) {
    let root = "/tmp/mk-a3-errors-open";
    let secrets = Arc::new(Secrets(Mutex::new(vec![])));
    let core = open(root, "empty").await;
    coverage.record_result(
        open_with(config(root, "empty"), secrets.clone()).await,
        status::STORAGE_LOCKED,
    );
    drop(core);
    coverage.record_result(
        open_with(config(root, "empty"), Arc::new(LockedSecrets)).await,
        status::SECRET_UNAVAILABLE,
    );

    let mut request = config(root, "errors");
    request.data_dir = format!("{root}/fake-storage-corrupted");
    coverage.record_result(
        open_with(request.clone(), secrets.clone()).await,
        status::STORAGE_CORRUPTED,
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

async fn queued_embedding(core: &Core, names: &[&'static str]) -> (Vec<String>, MembershipChange) {
    let jobs = core.jobs();
    jobs.enter_foreground().await.unwrap();
    // Complete the seeded embedding job before creating the job under test.
    for job in jobs.list_jobs().await.unwrap() {
        assert_eq!(finished_job(core, &job.id).await.status.code, status::OK);
    }
    let mut docs = Vec::new();
    for name in names {
        docs.push(import_document(core, name).await);
    }
    jobs.enter_background().await.unwrap();
    let selection = docs
        .iter()
        .map(|id| MemberSelection::Document { id: id.clone() })
        .collect();
    let change = core
        .libraries()
        .create_library("取消验证".into(), selection)
        .await
        .unwrap();
    (docs, change)
}

async fn open_running_embedding_case(name: &str) -> Arc<Core> {
    let root = format!("/tmp/mk-a9-{name}-{}", std::process::id());
    let mut config = config(&root, "default");
    config.fake.as_mut().unwrap().speed = 2.0;
    open_with(config, Arc::new(Secrets(Mutex::new(vec![]))))
        .await
        .unwrap()
}

async fn assert_cancelled_embedding(core: &Core, job: &str, library: &str, doc: &str) {
    let jobs = core.jobs();
    let job_state = jobs.get_job(job.into()).await.unwrap().state;
    assert_eq!(job_state.status.code, status::CANCELLED);
    let JobResult::Embed { failed_docs } = jobs.job_result(job.into()).await.unwrap() else {
        panic!("expected an embedding result");
    };
    assert_eq!(failed_docs, [doc]);

    let detail = core.libraries().get_library(library.into()).await.unwrap();
    let member = detail
        .members
        .iter()
        .find(|member| member.doc_id == doc)
        .unwrap();
    assert_eq!(member.embedding.status.code, status::CANCELLED);
    assert!(!member.embedding.status.retryable);
    assert!(member.embedding.done_chunks.is_none() && member.embedding.total_chunks.is_none());
    assert_eq!(detail.summary.status.status.code, status::PARTIALLY_FAILED);
    assert_eq!(detail.summary.status.failed_docs, Some(1));
}

async fn retry_cancelled_embedding(core: &Core, library: &str, previous_job: &str) -> String {
    let libraries = core.libraries();
    let retry = libraries.retry_failed(library.into()).await.unwrap();
    let job = retry
        .embed_job
        .expect("cancelled member must be queued again");
    assert_ne!(job, previous_job);
    core.jobs().enter_foreground().await.unwrap();
    assert_eq!(finished_job(core, &job).await.status.code, status::OK);
    let detail = libraries.get_library(library.into()).await.unwrap();
    assert_eq!(detail.summary.status.status.code, status::OK);
    assert!(detail.summary.status.failed_docs.is_none());
    assert!(detail
        .members
        .iter()
        .all(|member| member.embedding.status.code == status::OK));
    job
}

#[tokio::test]
async fn embedding_cancel_while_queued_can_retry_and_is_idempotent() {
    let core = open("/tmp/mk-a9-queued-embedding", "default").await;
    let (docs, change) = queued_embedding(&core, &["cancel-queued.pdf"]).await;
    let job = change.embed_job.unwrap();
    let library = change.library.id;
    let jobs = core.jobs();
    let info = jobs.get_job(job.clone()).await.unwrap();
    assert_eq!(info.state.status.code, status::PAUSED_BACKGROUND);
    assert_eq!(info.progress.done, 0);
    jobs.cancel_job(job.clone()).await.unwrap();
    assert_cancelled_embedding(&core, &job, &library, &docs[0]).await;

    jobs.cancel_job(job.clone()).await.unwrap();
    assert_cancelled_embedding(&core, &job, &library, &docs[0]).await;
    let retry = retry_cancelled_embedding(&core, &library, &job).await;
    jobs.cancel_job(retry.clone()).await.unwrap();
    assert_eq!(
        jobs.get_job(retry).await.unwrap().state.status.code,
        status::OK
    );
    assert_eq!(
        core.libraries()
            .get_library(library)
            .await
            .unwrap()
            .summary
            .status
            .status
            .code,
        status::OK
    );
}

#[tokio::test]
async fn embedding_cancel_while_running_can_retry() {
    let core = open_running_embedding_case("running").await;
    let (docs, change) = queued_embedding(&core, &["cancel-running.pdf"]).await;
    let job = change.embed_job.unwrap();
    let jobs = core.jobs();
    let events = jobs.watch_job(job.clone());
    jobs.enter_foreground().await.unwrap();
    tokio::time::timeout(TIMEOUT, async {
        let mut states = Vec::new();
        while let Some(event) = events.next().await {
            if let JobEvent::StateChanged { state } = event {
                if state.status.code == status::RUNNING {
                    jobs.cancel_job(job.clone()).await.unwrap();
                }
                states.push(state.status.code);
            }
        }
        assert_eq!(
            states,
            [
                status::PAUSED_BACKGROUND,
                status::QUEUED,
                status::RUNNING,
                status::CANCELLED
            ]
        );
    })
    .await
    .expect("running cancellation must end the stream");
    assert_cancelled_embedding(&core, &job, &change.library.id, &docs[0]).await;
    retry_cancelled_embedding(&core, &change.library.id, &job).await;
}

#[tokio::test]
async fn embedding_cancel_keeps_completed_members() {
    let core = open_running_embedding_case("partly-done").await;
    let (docs, change) = queued_embedding(&core, &["first.pdf", "second.pdf"]).await;
    let job = change.embed_job.unwrap();
    let jobs = core.jobs();
    let events = jobs.watch_job(job.clone());
    jobs.enter_foreground().await.unwrap();
    tokio::time::timeout(TIMEOUT, async {
        while let Some(event) = events.next().await {
            if let JobEvent::ProgressChanged { progress } = event {
                if progress.done >= progress.total / 2 && progress.done < progress.total {
                    jobs.cancel_job(job.clone()).await.unwrap();
                    return;
                }
            }
        }
        panic!("no progress between the first and second completion");
    })
    .await
    .expect("first document must finish");
    assert_cancelled_embedding(&core, &job, &change.library.id, &docs[1]).await;
    assert_eq!(
        core.documents()
            .get_document(docs[0].clone())
            .await
            .unwrap()
            .embedding
            .status
            .code,
        status::OK
    );
}

#[tokio::test]
async fn embedding_cancel_latches_the_simulated_error_until_retry() {
    let core = open("/tmp/mk-a9-errors-embedding", "errors").await;
    let (docs, change) = queued_embedding(&core, &["fake-embedding-failed.pdf"]).await;
    let job = change.embed_job.unwrap();
    core.jobs().cancel_job(job.clone()).await.unwrap();
    assert_cancelled_embedding(&core, &job, &change.library.id, &docs[0]).await;
    retry_cancelled_embedding(&core, &change.library.id, &job).await;
}

#[tokio::test]
async fn embedding_cancel_survives_reopening_a_persisted_fake() {
    let root = format!("/tmp/mk-a9-persisted-embedding-{}", std::process::id());
    let mut request = config(&root, "default");
    request.fake.as_mut().unwrap().persist = true;
    let secrets = Arc::new(Secrets(Mutex::new(vec![])));
    let core = open_with(request.clone(), secrets.clone()).await.unwrap();
    let job = core
        .jobs()
        .list_jobs()
        .await
        .unwrap()
        .into_iter()
        .find(|job| job.kind == JobKind::Embed)
        .expect("fixture embedding job")
        .id;
    let before = core.libraries().get_library("lib-2".into()).await.unwrap();
    let mut queued: Vec<_> = before
        .members
        .into_iter()
        .filter(|member| member.embedding.status.code == status::QUEUED)
        .map(|member| member.doc_id)
        .collect();
    queued.sort_unstable();
    assert!(!queued.is_empty());
    core.jobs().cancel_job(job.clone()).await.unwrap();
    drop(core);

    let reopened = open_with(request, secrets).await.unwrap();
    let JobResult::Embed { failed_docs } = reopened.jobs().job_result(job.clone()).await.unwrap()
    else {
        panic!("expected a restored embedding result");
    };
    assert_eq!(failed_docs, queued);
    let restored = reopened
        .libraries()
        .get_library("lib-2".into())
        .await
        .unwrap();
    assert_eq!(
        restored.summary.status.status.code,
        status::PARTIALLY_FAILED
    );
    assert_eq!(
        restored.summary.status.failed_docs,
        Some(queued.len() as i32)
    );
    for member in restored.members {
        if queued.contains(&member.doc_id) {
            assert_eq!(member.embedding.status.code, status::CANCELLED);
            assert!(!member.embedding.status.retryable);
        }
    }
    retry_cancelled_embedding(&reopened, "lib-2", &job).await;
}

#[tokio::test]
async fn cancelled_download_reports_the_failed_embedding_members() {
    let core = open("/tmp/mk-a9-cancelled-current-download", "empty").await;
    let (docs, change) = queued_embedding(&core, &["dependent.pdf"]).await;
    let download = change.download_job.unwrap();
    let embed = change.embed_job.unwrap();
    let jobs = core.jobs();
    jobs.cancel_job(download.clone()).await.unwrap();
    assert_eq!(
        jobs.get_job(download).await.unwrap().state.status.code,
        status::CANCELLED
    );
    assert_eq!(
        jobs.get_job(embed.clone()).await.unwrap().state.status.code,
        status::MODEL_DOWNLOAD_FAILED
    );
    let JobResult::Embed { failed_docs } = jobs.job_result(embed).await.unwrap() else {
        panic!("expected an embedding result");
    };
    assert_eq!(failed_docs, docs);
    let library = core
        .libraries()
        .get_library(change.library.id)
        .await
        .unwrap();
    assert_eq!(
        library.members[0].embedding.status.code,
        status::MODEL_DOWNLOAD_FAILED
    );
    assert_eq!(library.summary.status.failed_docs, Some(1));
}

#[tokio::test]
async fn cancelled_target_download_only_fails_the_dependent_switch() {
    let core = open("/tmp/mk-a9-cancelled-target-download", "default").await;
    let (_, change) = queued_embedding(&core, &["unrelated.pdf"]).await;
    let jobs = core.jobs();
    let models = core.embedding_models();
    let current = models.current_model().await.unwrap().id;
    let target = models
        .list_models()
        .await
        .unwrap()
        .into_iter()
        .find(|model| !model.is_current)
        .unwrap()
        .id;
    let switch = models.switch_model(target.clone()).await.unwrap();
    let download = jobs
        .list_jobs()
        .await
        .unwrap()
        .into_iter()
        .find(|job| matches!(&job.kind, JobKind::DownloadModel { model_id } if *model_id == target))
        .unwrap()
        .id;
    jobs.cancel_job(download).await.unwrap();
    assert_eq!(
        jobs.get_job(switch).await.unwrap().state.status.code,
        status::MODEL_DOWNLOAD_FAILED
    );
    let embed = change.embed_job.unwrap();
    assert_eq!(
        jobs.get_job(embed.clone()).await.unwrap().state.status.code,
        status::PAUSED_BACKGROUND
    );
    jobs.enter_foreground().await.unwrap();
    assert_eq!(finished_job(&core, &embed).await.status.code, status::OK);
    assert_eq!(models.current_model().await.unwrap().id, current);
}

async fn model_failures_mark_documents_and_retry_failed_recovers(coverage: &mut Coverage) {
    let core = open("/tmp/mk-a3-errors-embedding", "errors").await;
    let normal = open("/tmp/mk-a3-default-embedding", "default").await;
    core.jobs().enter_foreground().await.unwrap();
    normal.jobs().enter_foreground().await.unwrap();

    for (name, download_error, embed_code) in [
        (
            "fake-model-download-failed.pdf",
            Some(status::MODEL_DOWNLOAD_FAILED),
            status::MODEL_DOWNLOAD_FAILED,
        ),
        (
            "fake-model-checksum-mismatch.pdf",
            Some(status::MODEL_CHECKSUM_MISMATCH),
            status::MODEL_DOWNLOAD_FAILED,
        ),
        (
            "fake-model-not-downloaded.pdf",
            None,
            status::MODEL_NOT_DOWNLOADED,
        ),
        ("fake-embedding-failed.pdf", None, status::EMBEDDING_FAILED),
        ("fake-out-of-memory.pdf", None, status::OUT_OF_MEMORY),
    ] {
        let (doc, change) = add_for_embedding(&core, name).await;
        if let Some(code) = download_error {
            let job = change
                .download_job
                .as_deref()
                .expect("download job for the marker");
            let state = finished_job(&core, job).await;
            coverage.record(state.status, code);
            assert_eq!(
                core.embedding_models()
                    .current_model()
                    .await
                    .unwrap()
                    .download
                    .status
                    .code,
                status::NOT_STARTED
            );
        } else {
            assert!(change.download_job.is_none());
        }
        let embed_job = change.embed_job.as_deref().unwrap();
        let state = finished_job(&core, embed_job).await;
        coverage.record(state.status, embed_code);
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
        coverage.record(state.status, embed_code);
        assert!(state.done_chunks.is_none() && state.total_chunks.is_none());
        let retry = core
            .libraries()
            .retry_failed(change.library.id)
            .await
            .unwrap();
        assert_eq!(
            finished_job(&core, retry.embed_job.as_deref().unwrap())
                .await
                .status
                .code,
            status::OK
        );
        assert_eq!(
            core.documents()
                .get_document(doc)
                .await
                .unwrap()
                .embedding
                .status
                .code,
            status::OK
        );

        let (doc, change) = add_for_embedding(&normal, name).await;
        assert!(change.download_job.is_none());
        assert_eq!(
            finished_job(&normal, change.embed_job.as_deref().unwrap())
                .await
                .status
                .code,
            status::OK
        );
        assert_eq!(
            normal
                .documents()
                .get_document(doc)
                .await
                .unwrap()
                .embedding
                .status
                .code,
            status::OK
        );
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
    assert_eq!(turn.status.status.code, status::OK);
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

    // Keep one exercised scenario for each of the 41 general errors in docs/fake-scenarios.md.
    assert_eq!(coverage.0.len(), 41, "observed statuses: {:?}", coverage.0);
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
        status::STORAGE_FULL,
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
