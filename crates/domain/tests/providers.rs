#[path = "support/inputs.rs"]
mod inputs;
mod support;

use mk_domain::{
    AdapterError, AnswerEvent, AnswerStream, ChatConfig, ChatModelInput, Config, ConnectionTest,
    Core, CustomProviderInput, DataChange, ModelRef, ProviderKind, SecretStore,
};
use mk_ports::{
    fake::{FakeChatClient, FakeDownloader, FakeEmbedderFactory, FakePdf, FakePdfExtractor},
    status, CancelToken, ChatApiFormat, ChatClient, ChatEvent, ChatEventStream, ChatRequest,
    ChatRole, Endpoint, PortError,
};
use std::{
    collections::BTreeMap,
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};

type Gate = Mutex<Option<(tokio::sync::oneshot::Sender<()>, mpsc::Receiver<()>)>>;

fn pause(gate: &Gate) -> (tokio::sync::oneshot::Receiver<()>, mpsc::Sender<()>) {
    let (entered, wait) = tokio::sync::oneshot::channel();
    let (release, resume) = mpsc::channel();
    *gate.lock().unwrap() = Some((entered, resume));
    (wait, release)
}

fn block(gate: &Gate) {
    if let Some((entered, resume)) = gate.lock().unwrap().take() {
        entered.send(()).unwrap();
        resume.recv_timeout(Duration::from_secs(5)).unwrap();
    }
}

#[derive(Default)]
struct Secrets {
    read: Gate,
    entries: Mutex<BTreeMap<String, String>>,
    failure: Mutex<Option<(&'static str, u32)>>,
}

impl Secrets {
    fn check(&self, operation: &str) -> Result<(), AdapterError> {
        let mut failure = self.failure.lock().unwrap();
        if let Some((_, code)) = failure.take_if(|(name, _)| *name == operation) {
            return Err(AdapterError { code });
        }
        Ok(())
    }

    fn fail(&self, operation: &'static str, code: u32) {
        *self.failure.lock().unwrap() = Some((operation, code));
    }
}

impl SecretStore for Secrets {
    fn get(&self, key: &str) -> Result<Option<String>, AdapterError> {
        block(&self.read);
        self.check("get")?;
        Ok(self.entries.lock().unwrap().get(key).cloned())
    }
    fn set(&self, key: &str, value: &str) -> Result<(), AdapterError> {
        self.check("set")?;
        self.entries
            .lock()
            .unwrap()
            .insert(key.into(), value.into());
        Ok(())
    }
    fn delete(&self, key: &str) -> Result<(), AdapterError> {
        self.check("delete")?;
        self.entries.lock().unwrap().remove(key);
        Ok(())
    }
    fn list_keys(&self) -> Result<Vec<String>, AdapterError> {
        self.check("list")?;
        Ok(self.entries.lock().unwrap().keys().cloned().collect())
    }
}

#[derive(Default)]
struct Client {
    connect: Gate,
    calls: Mutex<Vec<(Endpoint, String)>>,
    failure: Mutex<Option<PortError>>,
}

impl ChatClient for Client {
    fn stream(
        &self,
        endpoint: &Endpoint,
        request: ChatRequest,
        cancel: &CancelToken,
    ) -> mk_ports::Result<Box<dyn ChatEventStream>> {
        block(&self.connect);
        assert_eq!(endpoint.timeout, Duration::from_secs(15));
        assert_eq!(request.messages.len(), 1);
        assert_eq!(request.messages[0].role, ChatRole::User);
        assert_eq!(request.messages[0].text, "Reply OK.");
        assert!((1..=16).contains(&request.max_output_tokens));
        self.calls
            .lock()
            .unwrap()
            .push((endpoint.clone(), request.model.clone()));
        let terminal = match self.failure.lock().unwrap().take() {
            Some(PortError::NetworkInterrupted) => Err(PortError::NetworkInterrupted),
            Some(error) => return Err(error),
            None => Ok(ChatEvent::Finished),
        };
        FakeChatClient::new(vec![Ok(ChatEvent::Delta { text: "OK".into() }), terminal])
            .stream(endpoint, request, cancel)
    }
}

struct Fixture {
    dir: tempfile::TempDir,
    secrets: Arc<Secrets>,
    client: Arc<Client>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            secrets: Arc::default(),
            client: Arc::default(),
        }
    }
    async fn open(&self) -> mk_domain::Result<Core> {
        self.open_with(ChatConfig {
            client: self.client.clone(),
            secrets: self.secrets.clone(),
        })
        .await
    }
    async fn open_with(&self, chat: ChatConfig) -> mk_domain::Result<Core> {
        Core::open(
            Config {
                data_dir: self.dir.path().into(),
                max_threads: 2,
                embedding: support::embedding(
                    Arc::new(FakeEmbedderFactory),
                    Arc::new(FakeDownloader::new([])),
                ),
                chat,
            },
            Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![inputs::page(
                "Private material",
            )]))),
            Arc::new(support::TestIndex::default()),
            Arc::new(inputs::Resolver),
        )
        .await
    }
}

const URL: &str = "https://first.example/v1";
const EDIT: &str = "https://second.example/v1";

fn custom(url: &str) -> CustomProviderInput {
    CustomProviderInput {
        name: "Local".into(),
        api_format: ChatApiFormat::OpenAi,
        base_url: url.into(),
    }
}

fn manual(name: &str) -> ChatModelInput {
    ChatModelInput {
        name: name.into(),
        context_window: None,
        max_output: None,
    }
}

fn test(url: &str, provider: Option<&str>, key: Option<&str>) -> ConnectionTest {
    ConnectionTest {
        api_format: ChatApiFormat::Anthropic,
        base_url: url.into(),
        api_key: key.map(str::to_owned),
        provider_id: provider.map(str::to_owned),
        model_name: "draft".into(),
    }
}

#[tokio::test]
async fn builtin_catalog_is_ordered_and_only_context_can_be_edited() {
    let fixture = Fixture::new();
    let providers = fixture
        .open_with(support::chat())
        .await
        .unwrap()
        .providers();
    let list = providers.list_providers().await.unwrap();
    assert_eq!(list.len(), 3);
    for (p, (name, format, url, model, window, output)) in list.iter().zip([
        (
            "OpenAI",
            ChatApiFormat::OpenAi,
            "https://api.openai.com/v1",
            "gpt-6-luna",
            1_050_000,
            128_000,
        ),
        (
            "Anthropic",
            ChatApiFormat::Anthropic,
            "https://api.anthropic.com",
            "claude-haiku-5-5",
            1_000_000,
            128_000,
        ),
        (
            "DeepSeek",
            ChatApiFormat::OpenAi,
            "https://api.deepseek.com",
            "deepseek-flash",
            1_000_000,
            384_000,
        ),
    ]) {
        assert_eq!(
            p.kind,
            ProviderKind::Builtin {
                vendor: name.to_ascii_lowercase()
            }
        );
        assert_eq!((&*p.name, p.api_format, &*p.base_url), (name, format, url));
        assert!(!p.has_api_key);
        assert_eq!(p.models.len(), 1);
        let m = &p.models[0];
        assert_eq!(
            (&*m.name, m.context_window, m.max_output),
            (model, window, output)
        );
        assert!(m.is_builtin && m.fits_rag);
    }
    let p = &list[0];
    let model = &p.models[0];
    assert_eq!(
        providers
            .update_custom_provider(&p.id, custom(URL))
            .await
            .unwrap_err()
            .code,
        status::NOT_ALLOWED
    );
    assert_eq!(
        providers
            .delete_custom_provider(&p.id)
            .await
            .unwrap_err()
            .code,
        status::NOT_ALLOWED
    );
    assert_eq!(
        providers
            .remove_model(&p.id, &model.id)
            .await
            .unwrap_err()
            .code,
        status::NOT_ALLOWED
    );
    for input in [
        manual("rename"),
        ChatModelInput {
            max_output: Some(100),
            ..manual(&model.name)
        },
    ] {
        assert_eq!(
            providers
                .update_model(&p.id, &model.id, input)
                .await
                .unwrap_err()
                .code,
            status::NOT_ALLOWED
        );
    }
    let updated = providers
        .update_model(
            &p.id,
            &model.id,
            ChatModelInput {
                context_window: Some(6240),
                ..manual(&model.name)
            },
        )
        .await
        .unwrap();
    assert!(updated.is_builtin && !updated.fits_rag);
    assert_eq!(updated.max_output, model.max_output);
    let extra = providers.add_model(&p.id, manual("extra")).await.unwrap();
    providers.remove_model(&p.id, &extra.id).await.unwrap();
    assert_eq!(
        providers.list_providers().await.unwrap()[0].models,
        [updated]
    );
}

#[tokio::test]
async fn custom_models_settings_and_notifications_survive_reopen_and_delete() {
    let fixture = Fixture::new();
    let core = fixture.open().await.unwrap();
    let changes = core.watch_changes();
    let providers = core.providers();
    drop(core);
    assert_eq!(providers.default_model().await.unwrap(), None);
    assert!(!providers.privacy_notice_acknowledged().await.unwrap());
    let first = providers.create_custom_provider(custom(URL)).await.unwrap();
    assert_eq!(first.kind, ProviderKind::Custom);
    assert!(!first.has_api_key && first.models.is_empty());
    let second = providers
        .create_custom_provider(CustomProviderInput {
            name: "Another".into(),
            ..custom(EDIT)
        })
        .await
        .unwrap();
    assert_eq!(
        &providers.list_providers().await.unwrap()[3..],
        &[first.clone(), second.clone()]
    );
    let added = providers
        .add_model(&first.id, manual("test"))
        .await
        .unwrap();
    assert_eq!((added.context_window, added.max_output), (8192, 2048));
    assert!(added.fits_rag && !added.is_builtin);
    let updated = providers
        .update_model(
            &first.id,
            &added.id,
            ChatModelInput {
                name: "edited".into(),
                context_window: Some(1024),
                max_output: Some(512),
            },
        )
        .await
        .unwrap();
    assert_eq!(updated.id, added.id);
    assert_eq!(
        (&*updated.name, updated.context_window, updated.max_output),
        ("edited", 1024, 512)
    );
    assert!(!updated.fits_rag);
    let model = ModelRef {
        provider_id: first.id.clone(),
        model_id: added.id,
    };
    assert_eq!(
        providers
            .set_default_model(ModelRef {
                provider_id: second.id,
                ..model.clone()
            })
            .await
            .unwrap_err()
            .code,
        status::MODEL_NOT_CONFIGURED
    );
    providers.set_default_model(model.clone()).await.unwrap();
    providers.acknowledge_privacy_notice().await.unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), changes.next())
            .await
            .unwrap(),
        Some(DataChange::Providers)
    );
    drop(providers);
    let providers = fixture.open().await.unwrap().providers();
    assert_eq!(
        providers.default_model().await.unwrap(),
        Some(model.clone())
    );
    assert!(providers.privacy_notice_acknowledged().await.unwrap());
    assert_eq!(
        providers.list_providers().await.unwrap()[3].models,
        [updated]
    );
    providers
        .remove_model(&first.id, &model.model_id)
        .await
        .unwrap();
    assert_eq!(providers.default_model().await.unwrap(), None);
    let model = providers
        .add_model(&first.id, manual("next"))
        .await
        .unwrap();
    providers
        .set_default_model(ModelRef {
            provider_id: first.id.clone(),
            model_id: model.id,
        })
        .await
        .unwrap();
    providers.delete_custom_provider(&first.id).await.unwrap();
    assert_eq!(providers.default_model().await.unwrap(), None);
    assert_eq!(
        providers
            .add_model(&first.id, manual("ghost"))
            .await
            .unwrap_err()
            .code,
        status::NOT_FOUND
    );
}

#[tokio::test]
async fn validates_provider_model_key_and_probe_inputs_before_io() {
    let fixture = Fixture::new();
    let providers = fixture.open().await.unwrap().providers();
    for url in [
        "not a url",
        "https:missing.example",
        "https:user@host/next://target",
        "https://",
        "ftp://localhost",
        "http://example.org",
        "http://localhost.example",
        "http://127.0.0.2",
        "http://172.32.0.1",
        "https://@host",
        "https://user@host",
        "https://host?secret",
        "https://host#secret",
    ] {
        assert_eq!(
            providers
                .create_custom_provider(custom(url))
                .await
                .unwrap_err()
                .code,
            status::INVALID_ARGUMENT
        );
        assert_eq!(
            providers
                .test_connection(test(url, None, Some("draft")))
                .await
                .unwrap_err()
                .code,
            status::INVALID_ARGUMENT
        );
    }
    assert_eq!(
        providers
            .create_custom_provider(CustomProviderInput {
                name: " ".into(),
                ..custom(URL)
            })
            .await
            .unwrap_err()
            .code,
        status::INVALID_ARGUMENT
    );
    let p = providers.create_custom_provider(custom(URL)).await.unwrap();
    for input in [
        manual(" "),
        ChatModelInput {
            context_window: Some(0),
            ..manual("a")
        },
        ChatModelInput {
            max_output: Some(-1),
            ..manual("b")
        },
    ] {
        assert_eq!(
            providers.add_model(&p.id, input).await.unwrap_err().code,
            status::INVALID_ARGUMENT
        );
    }
    for key in ["  ", "a\nb"] {
        assert_eq!(
            providers.set_api_key(&p.id, key).await.unwrap_err().code,
            status::INVALID_ARGUMENT
        );
        assert_eq!(
            providers
                .test_connection(test(URL, Some(&p.id), Some(key)))
                .await
                .unwrap_err()
                .code,
            status::INVALID_ARGUMENT
        );
    }
    assert_eq!(
        providers
            .test_connection(ConnectionTest {
                model_name: " ".into(),
                ..test(URL, None, Some("draft"))
            })
            .await
            .unwrap_err()
            .code,
        status::INVALID_ARGUMENT
    );
    assert!(fixture.secrets.entries.lock().unwrap().is_empty());
    assert!(fixture.client.calls.lock().unwrap().is_empty());
    for url in [
        "http://localhost:8080",
        "http://127.0.0.1",
        "http://10.1.1.1",
        "http://172.16.0.5",
        "http://192.168.1.2",
    ] {
        assert_eq!(
            providers
                .test_connection(test(url, None, Some("draft")))
                .await
                .unwrap()
                .status
                .code,
            status::OK
        );
    }
}

async fn private_library(core: &Core) -> String {
    core.jobs().enter_foreground().await.unwrap();
    let docs = inputs::import(core, &[("private.pdf", b"%PDF-private")], "default").await;
    core.vector_libraries()
        .create_library("Private", vec![inputs::select(&docs[0])])
        .await
        .unwrap()
        .library
        .id
}

#[tokio::test]
async fn probe_uses_only_draft_fields_and_never_forwards_saved_key_to_another_url() {
    let fixture = Fixture::new();
    let core = fixture.open().await.unwrap();
    private_library(&core).await;
    let providers = core.providers();
    let p = providers.create_custom_provider(custom(URL)).await.unwrap();
    providers.set_api_key(&p.id, "stored").await.unwrap();
    for input in [test(URL, None, None), test(EDIT, Some(&p.id), None)] {
        let result = providers.test_connection(input).await.unwrap();
        assert_eq!(result.status.code, status::API_KEY_MISSING);
        assert!(result.latency_ms.is_none());
    }
    assert!(fixture.client.calls.lock().unwrap().is_empty());
    for input in [
        test(EDIT, Some(&p.id), Some("override")),
        test(URL, Some(&p.id), None),
    ] {
        let result = providers.test_connection(input).await.unwrap();
        assert_eq!(result.status.code, status::OK);
        assert!(result.latency_ms.is_some());
    }
    let calls = fixture.client.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    for ((endpoint, model), (url, key)) in calls.iter().zip([(EDIT, "override"), (URL, "stored")]) {
        assert!(endpoint.api_key == key);
        assert_eq!(endpoint.base_url, url);
        assert_eq!(endpoint.format, ChatApiFormat::Anthropic);
        assert_eq!(model, "draft");
    }
}

#[tokio::test]
async fn probe_returns_transport_and_terminal_statuses_without_retries_or_latency() {
    let fixture = Fixture::new();
    let providers = fixture.open().await.unwrap().providers();
    let failures = [
        PortError::ApiKeyInvalid,
        PortError::RateLimited,
        PortError::ProviderModelNotFound,
        PortError::ContentRejected,
        PortError::ProviderUnavailable,
        PortError::ProviderError,
        PortError::NetworkUnavailable,
        PortError::NetworkTimeout,
        PortError::NetworkInterrupted,
        PortError::TlsError,
    ];
    for (index, failure) in failures.into_iter().enumerate() {
        let code = failure.code();
        *fixture.client.failure.lock().unwrap() = Some(failure);
        let result = providers
            .test_connection(test(URL, None, Some("draft")))
            .await
            .unwrap();
        assert_eq!(result.status.code, code);
        assert_eq!(result.status.retryable, status::retryable(code));
        assert_eq!(result.latency_ms, None);
        assert_eq!(fixture.client.calls.lock().unwrap().len(), index + 1);
    }
}

#[tokio::test]
async fn keys_stay_in_secure_storage_and_only_unlinked_provider_keys_are_swept() {
    let fixture = Fixture::new();
    let providers = fixture.open().await.unwrap().providers();
    let p = providers.create_custom_provider(custom(URL)).await.unwrap();
    let key = format!("mk.provider.{}", p.id);
    let value = "fixture-credential-never-in-metadata";
    providers.set_api_key(&p.id, value).await.unwrap();
    assert!(providers.list_providers().await.unwrap()[3].has_api_key);
    assert!(fixture.secrets.get(&key).unwrap().as_deref() == Some(value));
    assert!(
        providers
            .update_custom_provider(
                &p.id,
                CustomProviderInput {
                    name: "Renamed".into(),
                    ..custom(URL)
                }
            )
            .await
            .unwrap()
            .has_api_key
    );
    for file in std::fs::read_dir(fixture.dir.path()).unwrap() {
        let file = file.unwrap();
        if file
            .file_name()
            .to_str()
            .unwrap()
            .starts_with("metadata.sqlite3")
        {
            let bytes = std::fs::read(file.path()).unwrap();
            assert!(!bytes.windows(value.len()).any(|w| w == value.as_bytes()));
        }
    }
    drop(providers);
    fixture
        .secrets
        .set("mk.provider.deleted", "orphan")
        .unwrap();
    fixture.secrets.set("mk.other", "related").unwrap();
    fixture.secrets.set("outside.provider", "external").unwrap();
    let providers = fixture.open().await.unwrap().providers();
    assert_eq!(
        fixture.secrets.list_keys().unwrap(),
        [
            "mk.other".to_owned(),
            key.clone(),
            "outside.provider".into()
        ]
    );
    assert!(providers.list_providers().await.unwrap()[3].has_api_key);
    providers.clear_api_key(&p.id).await.unwrap();
    assert!(!providers.list_providers().await.unwrap()[3].has_api_key);
    assert!(fixture.secrets.get(&key).unwrap().is_none());
    providers.set_api_key(&p.id, value).await.unwrap();
    providers.delete_custom_provider(&p.id).await.unwrap();
    assert!(fixture.secrets.get(&key).unwrap().is_none());
}

#[tokio::test]
async fn unlink_survives_failed_secret_deletion_and_cleanup_reports_failures() {
    let fixture = Fixture::new();
    let providers = fixture.open().await.unwrap().providers();
    let p = providers.create_custom_provider(custom(URL)).await.unwrap();
    let key = format!("mk.provider.{}", p.id);
    providers.set_api_key(&p.id, "saved").await.unwrap();
    fixture.secrets.fail("delete", status::SECRET_UNAVAILABLE);
    assert_eq!(
        providers
            .update_custom_provider(&p.id, custom(EDIT))
            .await
            .unwrap_err()
            .code,
        status::SECRET_UNAVAILABLE
    );
    let changed = providers.list_providers().await.unwrap().remove(3);
    assert_eq!(changed.base_url, EDIT);
    assert!(!changed.has_api_key);
    assert!(fixture.secrets.get(&key).unwrap().is_some());
    let result = providers
        .test_connection(test(EDIT, Some(&p.id), None))
        .await
        .unwrap();
    assert_eq!(result.status.code, status::API_KEY_MISSING);
    assert!(fixture.client.calls.lock().unwrap().is_empty());
    drop(providers);
    for operation in ["list", "delete"] {
        fixture.secrets.fail(operation, status::SECRET_UNAVAILABLE);
        assert_eq!(
            fixture.open().await.err().unwrap().code,
            status::SECRET_UNAVAILABLE
        );
    }
    let providers = fixture.open().await.unwrap().providers();
    assert!(fixture.secrets.get(&key).unwrap().is_none());
    providers.set_api_key(&p.id, "new").await.unwrap();
    let changed = providers
        .update_custom_provider(&p.id, custom(URL))
        .await
        .unwrap();
    assert!(!changed.has_api_key && fixture.secrets.get(&key).unwrap().is_none());
}

#[tokio::test]
async fn unavailable_storage_differs_from_missing_key_and_unknown_errors_are_sanitized() {
    let fixture = Fixture::new();
    let providers = fixture.open().await.unwrap().providers();
    let id = providers
        .create_custom_provider(custom(URL))
        .await
        .unwrap()
        .id;
    fixture.secrets.fail("set", status::SECRET_UNAVAILABLE);
    let error = providers.set_api_key(&id, "test").await.unwrap_err();
    assert_eq!(error.code, status::SECRET_UNAVAILABLE);
    assert!(error.retryable);
    assert!(!providers.list_providers().await.unwrap()[3].has_api_key);
    providers.set_api_key(&id, "test").await.unwrap();
    for (code, expected, retryable) in [
        (status::NOT_FOUND, status::NOT_FOUND, false),
        (
            status::FILE_PERMISSION_DENIED,
            status::FILE_PERMISSION_DENIED,
            false,
        ),
        (status::FILE_UNREADABLE, status::FILE_UNREADABLE, true),
        (status::SECRET_UNAVAILABLE, status::SECRET_UNAVAILABLE, true),
        (
            status::FILE_NOT_DOWNLOADED,
            status::FILE_NOT_DOWNLOADED,
            true,
        ),
        (status::INTERNAL, status::INTERNAL, false),
        (12345, status::INTERNAL, false),
    ] {
        fixture.secrets.fail("get", code);
        let result = providers
            .test_connection(test(URL, Some(&id), None))
            .await
            .unwrap();
        assert_eq!(result.status.code, expected);
        assert_eq!(result.status.retryable, retryable);
        assert_eq!(result.latency_ms, None);
    }
    fixture.secrets.entries.lock().unwrap().clear();
    let result = providers
        .test_connection(test(URL, Some(&id), None))
        .await
        .unwrap();
    assert_eq!(result.status.code, status::API_KEY_MISSING);
    assert!(!providers.list_providers().await.unwrap()[3].has_api_key);
    assert!(
        !providers
            .update_custom_provider(&id, custom(URL))
            .await
            .unwrap()
            .has_api_key
    );
    assert!(fixture.client.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn secret_io_allows_database_reads_and_probes_allow_provider_writes() {
    let fixture = Fixture::new();
    let core = fixture.open().await.unwrap();
    let providers = core.providers();
    let p = providers.create_custom_provider(custom(URL)).await.unwrap();
    providers.set_api_key(&p.id, "initial").await.unwrap();
    let (reading, release_secret) = pause(&fixture.secrets.read);
    let (connecting, release_network) = pause(&fixture.client.connect);
    let request = test(URL, Some(&p.id), None);
    let probe = tokio::spawn(async move { providers.test_connection(request).await.unwrap() });
    let wait = Duration::from_secs(2);
    tokio::time::timeout(wait, reading).await.unwrap().unwrap();
    tokio::time::timeout(wait, core.groups().list_groups())
        .await
        .unwrap()
        .unwrap();
    release_secret.send(()).unwrap();
    tokio::time::timeout(wait, connecting)
        .await
        .unwrap()
        .unwrap();
    let updated = tokio::time::timeout(
        wait,
        core.providers().update_custom_provider(&p.id, custom(EDIT)),
    )
    .await
    .unwrap()
    .unwrap();
    assert!(!updated.has_api_key);
    release_network.send(()).unwrap();
    assert_eq!(probe.await.unwrap().status.code, status::OK);
    let calls = fixture.client.calls.lock().unwrap();
    assert_eq!(calls[0].0.base_url, URL);
    assert!(calls[0].0.api_key == "initial");
}

#[derive(Default)]
struct ChatCalls(Mutex<Vec<(Endpoint, String)>>);

impl ChatClient for ChatCalls {
    fn stream(
        &self,
        endpoint: &Endpoint,
        request: ChatRequest,
        cancel: &CancelToken,
    ) -> mk_ports::Result<Box<dyn ChatEventStream>> {
        self.0
            .lock()
            .unwrap()
            .push((endpoint.clone(), request.model.clone()));
        FakeChatClient::new(vec![
            Ok(ChatEvent::Delta { text: "OK".into() }),
            Ok(ChatEvent::Finished),
        ])
        .stream(endpoint, request, cancel)
    }
}

async fn finished_model(stream: AnswerStream) -> ModelRef {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(5), stream.next())
            .await
            .unwrap()
            .unwrap();
        if let AnswerEvent::Finished { turn } = event {
            assert_eq!(turn.status.status.code, status::OK);
            return turn.model;
        }
    }
}

#[tokio::test]
async fn background_expiry_during_secret_read_prevents_a_late_request() {
    let fixture = Fixture::new();
    let client = Arc::new(ChatCalls::default());
    let core = fixture
        .open_with(ChatConfig {
            client: client.clone(),
            secrets: fixture.secrets.clone(),
        })
        .await
        .unwrap();
    let library = private_library(&core).await;
    let providers = core.providers();
    providers.acknowledge_privacy_notice().await.unwrap();
    let p = providers.list_providers().await.unwrap().remove(0);
    providers.set_api_key(&p.id, "key").await.unwrap();
    let model = ModelRef {
        provider_id: p.id,
        model_id: p.models[0].id.clone(),
    };
    let chats = core.chats();
    let chat = chats
        .create_chat(&library, Some(model.clone()))
        .await
        .unwrap();
    let (reading, release) = pause(&fixture.secrets.read);
    let id = chat.id.clone();
    let pending = tokio::spawn(async move { chats.ask(&id, "private").await });
    tokio::time::timeout(Duration::from_secs(2), reading)
        .await
        .unwrap()
        .unwrap();
    core.jobs().enter_background().await.unwrap();
    core.jobs().suspend_streams();
    release.send(()).unwrap();
    let code = match pending.await.unwrap() {
        Err(error) => error.code,
        Ok(stream) => loop {
            if let AnswerEvent::Finished { turn } = stream.next().await.unwrap() {
                break turn.status.status.code;
            }
        },
    };
    assert_eq!(code, status::NETWORK_INTERRUPTED);
    assert!(client.0.lock().unwrap().is_empty());
    core.jobs().enter_foreground().await.unwrap();
    let fresh = core.chats().ask(&chat.id, "new").await.unwrap();
    assert_eq!(finished_model(fresh).await, model);
}

#[tokio::test]
async fn model_switch_during_secret_read_applies_only_to_the_next_turn() {
    let fixture = Fixture::new();
    let client = Arc::new(ChatCalls::default());
    let core = fixture
        .open_with(ChatConfig {
            client: client.clone(),
            secrets: fixture.secrets.clone(),
        })
        .await
        .unwrap();
    let library = private_library(&core).await;
    let providers = core.providers();
    providers.acknowledge_privacy_notice().await.unwrap();
    let catalog = providers.list_providers().await.unwrap();
    let [first, next] = [&catalog[0], &catalog[1]].map(|provider| ModelRef {
        provider_id: provider.id.clone(),
        model_id: provider.models[0].id.clone(),
    });
    providers
        .set_api_key(&first.provider_id, "first")
        .await
        .unwrap();
    providers
        .set_api_key(&next.provider_id, "next")
        .await
        .unwrap();
    let chats = core.chats();
    let chat = chats
        .create_chat(&library, Some(first.clone()))
        .await
        .unwrap();
    let (reading, release) = pause(&fixture.secrets.read);
    let id = chat.id.clone();
    let pending = tokio::spawn(async move { chats.ask(&id, "first question").await.unwrap() });
    let wait = Duration::from_secs(2);
    tokio::time::timeout(wait, reading).await.unwrap().unwrap();
    let chats = core.chats();
    tokio::time::timeout(wait, chats.switch_model(&chat.id, next.clone()))
        .await
        .unwrap()
        .unwrap();
    release.send(()).unwrap();
    assert_eq!(finished_model(pending.await.unwrap()).await, first);
    let saved = chats.get_chat(&chat.id).await.unwrap();
    assert_eq!(saved.summary.model, next);
    assert_eq!(saved.turns[0].model, first);
    let second = chats.ask(&chat.id, "follow up").await.unwrap();
    assert_eq!(finished_model(second).await, next);
    let calls = client.0.lock().unwrap();
    assert_eq!(calls.len(), 2);
    for ((endpoint, model), (provider, key)) in calls
        .iter()
        .zip([(&catalog[0], "first"), (&catalog[1], "next")])
    {
        assert_eq!(endpoint.base_url, provider.base_url);
        assert!(endpoint.api_key == key);
        assert_eq!(model, &provider.models[0].name);
    }
}
