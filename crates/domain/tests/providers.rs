#[path = "support/inputs.rs"]
mod inputs;
mod support;

use mk_domain::{Config, Core, PageRequest};
use mk_ports::{
    fake::{FakeChatClient, FakeDownloader, FakeEmbedderFactory, FakePdf, FakePdfExtractor},
    status, CancelToken, ChatApiFormat, ChatClient, ChatEvent, ChatEventStream, ChatRequest,
    ChatRole, Endpoint, PortError,
};
use std::{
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
        assert_eq!(request.max_output_tokens, 8);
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
    client: Arc<Client>,
}

impl Fixture {
    fn new() -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            client: Arc::default(),
        }
    }
    async fn open(&self) -> mk_domain::Result<Core> {
        Core::open(
            Config {
                data_dir: self.dir.path().into(),
                max_threads: 2,
                embedding: support::embedding(
                    Arc::new(FakeEmbedderFactory),
                    Arc::new(FakeDownloader::new([])),
                ),
                chat_client: self.client.clone(),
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

fn target(url: &str, key: &str) -> Endpoint {
    Endpoint {
        format: ChatApiFormat::Anthropic,
        base_url: url.into(),
        api_key: key.into(),
        timeout: Duration::from_secs(15),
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
async fn probe_uses_only_this_calls_target_and_does_not_include_private_material() {
    let fixture = Fixture::new();
    let core = fixture.open().await.unwrap();
    private_library(&core).await;
    let chats = core.chats();
    for (url, key) in [(EDIT, "override"), (URL, "original")] {
        let result = chats
            .test_connection("draft".into(), target(url, key))
            .await
            .unwrap();
        assert_eq!(result.status.code, status::OK);
        assert!(result.latency_ms.is_some());
    }
    assert!(!chats.privacy_notice_acknowledged().await.unwrap());
    let page = core
        .history()
        .list_history(PageRequest {
            cursor: None,
            limit: 10,
        })
        .await
        .unwrap();
    assert!(page.items.is_empty());
    let calls = fixture.client.calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    for ((endpoint, model), (url, key)) in calls.iter().zip([(EDIT, "override"), (URL, "original")])
    {
        assert!(endpoint.api_key == key);
        assert_eq!(endpoint.base_url, url);
        assert_eq!(endpoint.format, ChatApiFormat::Anthropic);
        assert_eq!(model, "draft");
    }
}

#[tokio::test]
async fn probe_returns_transport_and_terminal_statuses_without_retries_or_latency() {
    let fixture = Fixture::new();
    let chats = fixture.open().await.unwrap().chats();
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
        let result = chats
            .test_connection("draft".into(), target(URL, "draft"))
            .await
            .unwrap();
        assert_eq!(result.status.code, code);
        assert_eq!(result.status.retryable, status::retryable(code));
        assert_eq!(result.latency_ms, None);
        assert_eq!(fixture.client.calls.lock().unwrap().len(), index + 1);
    }
}

#[tokio::test]
async fn probe_releases_database_lock_and_does_not_persist_target_or_credentials() {
    let fixture = Fixture::new();
    let core = fixture.open().await.unwrap();
    let (connecting, release) = pause(&fixture.client.connect);
    let chats = core.chats();
    let probe = tokio::spawn(async move {
        chats
            .test_connection("draft".into(), target(URL, "probe-only-marker"))
            .await
            .unwrap()
    });
    tokio::time::timeout(Duration::from_secs(2), connecting)
        .await
        .unwrap()
        .unwrap();
    tokio::time::timeout(
        Duration::from_secs(2),
        core.chats().acknowledge_privacy_notice(),
    )
    .await
    .unwrap()
    .unwrap();
    release.send(()).unwrap();
    assert_eq!(probe.await.unwrap().status.code, status::OK);
    let path = fixture.dir.path().join("metadata.sqlite3");
    let db = rusqlite::Connection::open(&path).unwrap();
    let tables:i32=db.query_row("SELECT COUNT(*) FROM sqlite_schema WHERE name IN ('providers','chat_models','provider_settings')",[],|r|r.get(0)).unwrap();
    assert_eq!(tables, 0);
    for entry in std::fs::read_dir(fixture.dir.path()).unwrap() {
        let path = entry.unwrap().path();
        if path.is_file() {
            let bytes = std::fs::read(path).unwrap();
            for marker in [URL, "probe-only-marker"] {
                assert!(!bytes
                    .windows(marker.len())
                    .any(|chunk| chunk == marker.as_bytes()));
            }
        }
    }
    drop(db);
    drop(core);
    assert!(fixture
        .open()
        .await
        .unwrap()
        .chats()
        .privacy_notice_acknowledged()
        .await
        .unwrap());
}
