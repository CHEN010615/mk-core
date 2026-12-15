#[path = "support/inputs.rs"]
mod inputs;
mod support;

use inputs::{import, page, result, select, Resolver};
use mk_domain::*;
use mk_ports::{
    fake::{
        FakeChatClient, FakeDownload, FakeDownloader, FakeEmbedderFactory, FakePdf,
        FakePdfExtractor,
    },
    status, CancelToken, ChatApiFormat, ChatClient, ChatEvent, ChatEventStream, ChatRequest,
    ChatRole, DocId, Endpoint, HitKind, PortError,
};
use std::{
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};
use support::{embedding, TestIndex, GGUF, URL};

const WAIT: Duration = Duration::from_secs(5);
const INITIAL_CREDENTIAL: &str = "fixture-a";
const REPLACEMENT_CREDENTIAL: &str = "fixture-b";

fn turn_model() -> TurnModel {
    TurnModel {
        model_ref: ModelRef {
            provider_id: "app-id".into(),
            model_id: "local-model".into(),
        },
        name: "remote-model".into(),
        context_window: 8192,
        max_output: 2048,
    }
}

fn endpoint() -> Endpoint {
    Endpoint {
        format: ChatApiFormat::OpenAi,
        base_url: "https://example.invalid/v1".into(),
        api_key: INITIAL_CREDENTIAL.into(),
        timeout: Duration::from_secs(60),
    }
}

struct Client {
    calls: Mutex<Vec<(ChatRequest, CancelToken)>>,
    response: Mutex<Vec<mk_ports::Result<ChatEvent>>>,
    gate: Mutex<Option<mpsc::Receiver<()>>>,
}

impl Client {
    fn pause_after_first(&self) -> mpsc::Sender<()> {
        let (tx, rx) = mpsc::channel();
        *self.gate.lock().unwrap() = Some(rx);
        tx
    }
}

struct Paused {
    stream: Box<dyn ChatEventStream>,
    first: bool,
    gate: Option<mpsc::Receiver<()>>,
}

impl ChatEventStream for Paused {
    fn next(&mut self) -> Option<mk_ports::Result<ChatEvent>> {
        if self.first {
            self.first = false;
        } else if let Some(rx) = self.gate.take() {
            rx.recv_timeout(WAIT).unwrap();
        }
        self.stream.next()
    }
}

impl ChatClient for Client {
    fn stream(
        &self,
        endpoint: &Endpoint,
        request: ChatRequest,
        cancel: &CancelToken,
    ) -> mk_ports::Result<Box<dyn ChatEventStream>> {
        assert_eq!(endpoint.timeout, Duration::from_secs(60));
        if request.model == "replacement" {
            assert!(endpoint.api_key == REPLACEMENT_CREDENTIAL);
            assert_eq!(endpoint.format, ChatApiFormat::Anthropic);
            assert_eq!(endpoint.base_url, "https://second.invalid");
        } else {
            assert!(endpoint.api_key == INITIAL_CREDENTIAL);
        }
        self.calls.lock().unwrap().push((request, cancel.clone()));
        let stream = FakeChatClient::new(self.response.lock().unwrap().clone()).stream(
            endpoint,
            ChatRequest {
                model: "fake".into(),
                messages: vec![],
                max_output_tokens: 1,
            },
            cancel,
        )?;
        match self.gate.lock().unwrap().take() {
            Some(rx) => Ok(Box::new(Paused {
                stream,
                first: true,
                gate: Some(rx),
            })),
            None => Ok(stream),
        }
    }
}

fn delta(s: &str) -> mk_ports::Result<ChatEvent> {
    Ok(ChatEvent::Delta { text: s.into() })
}

struct Fixture {
    dir: tempfile::TempDir,
    index: Arc<TestIndex>,
    client: Arc<Client>,
    queries: Arc<Mutex<Vec<String>>>,
}

impl Fixture {
    fn new() -> Self {
        let queries = Arc::new(Mutex::new(Vec::new()));
        let log = queries.clone();
        Self {
            dir: tempfile::tempdir().unwrap(),
            index: Arc::new(TestIndex {
                searched: Some(Box::new(move |kind, q, _, _, _, _| {
                    if kind == HitKind::Lexical {
                        log.lock().unwrap().push(q.into());
                    }
                    Ok(())
                })),
                ..TestIndex::default()
            }),
            client: Arc::new(Client {
                calls: Mutex::default(),
                response: Mutex::new(vec![
                    delta("🧭据[1,"),
                    delta(" 2]【1】[5]"),
                    Ok(ChatEvent::Finished),
                ]),
                gate: Mutex::default(),
            }),
            queries,
        }
    }

    async fn open(&self) -> Core {
        let response = FakeDownload::Response {
            chunks: vec![Ok(GGUF.to_vec())],
            supports_range: true,
            total: Some(GGUF.len() as u64),
        };
        let core = Core::open(
            Config {
                data_dir: self.dir.path().into(),
                max_threads: 2,
                chat_client: self.client.clone(),
                embedding: embedding(
                    Arc::new(FakeEmbedderFactory),
                    Arc::new(FakeDownloader::new([(URL.into(), response)])),
                ),
            },
            Arc::new(FakePdfExtractor::new(FakePdf::Pages(
                (1..=5).map(|i| page(&format!("book page {i}"))).collect(),
            ))),
            self.index.clone(),
            Arc::new(Resolver),
        )
        .await
        .unwrap();
        core.jobs().enter_foreground().await.unwrap();
        core
    }

    async fn setup(&self) -> (Core, DocId, String, ModelRef) {
        let core = self.open().await;
        let doc = import(&core, &[("private-name.pdf", b"%PDF-source")], "default")
            .await
            .remove(0);
        let change = core
            .vector_libraries()
            .create_library("books", vec![select(&doc)])
            .await
            .unwrap();
        assert!(
            matches!(result(&core,&change.embed_job.unwrap()).await,JobResult::Embed{failed_docs} if failed_docs.is_empty())
        );
        (core, doc, change.library.id, turn_model().model_ref)
    }
    async fn start(&self) -> (Core, DocId, ChatSummary) {
        let (core, doc, lib, model) = self.setup().await;
        core.chats().acknowledge_privacy_notice().await.unwrap();
        let chat = core.chats().create_chat(&lib, model).await.unwrap();
        (core, doc, chat)
    }
}

async fn next(stream: &AnswerStream) -> AnswerEvent {
    tokio::time::timeout(WAIT, stream.next())
        .await
        .unwrap()
        .unwrap()
}

async fn finish(stream: AnswerStream, code: u32) -> Turn {
    loop {
        if let AnswerEvent::Finished { turn } = next(&stream).await {
            assert_eq!(turn.status.status.code, code);
            assert!(stream.next().await.is_none());
            return turn;
        }
    }
}

fn code<T>(result: mk_domain::Result<T>) -> u32 {
    result.err().unwrap().code
}

#[tokio::test]
async fn privacy_and_model_checks_precede_registration_and_network() {
    let f = Fixture::new();
    let (core, _, lib, model) = f.setup().await;
    let chats = core.chats();
    assert_eq!(
        code(chats.create_chat("missing", model.clone()).await),
        40400
    );
    let chat = chats.create_chat(&lib, model).await.unwrap();
    let id = &chat.id;
    assert!(chat.title.is_empty());
    assert_eq!(
        code(chats.ask("unknown", "book", turn_model(), endpoint()).await),
        40400
    );
    assert_eq!(
        code(chats.ask(id, "  ", turn_model(), endpoint()).await),
        40000
    );
    assert_eq!(
        code(chats.retry_last(id, turn_model(), endpoint()).await),
        40300
    );
    assert_eq!(
        code(chats.ask(id, "book", turn_model(), endpoint()).await),
        40302
    );
    chats.acknowledge_privacy_notice().await.unwrap();
    let mut stale = turn_model();
    stale.model_ref.provider_id = "previous".into();
    assert_eq!(code(chats.ask(id, "book", stale, endpoint()).await), 40000);
    assert!(chats.get_chat(id).await.unwrap().turns.is_empty());
    assert!(f.client.calls.lock().unwrap().is_empty());
    let q = "🧭".repeat(32);
    finish(
        chats.ask(id, &q, turn_model(), endpoint()).await.unwrap(),
        20000,
    )
    .await;
    assert_eq!(
        chats.get_chat(id).await.unwrap().summary.title,
        "🧭".repeat(30)
    );
    assert_eq!(
        code(chats.retry_last(id, turn_model(), endpoint()).await),
        40300
    );
    assert_eq!(
        chats.rename_chat(id, "  reading  ").await.unwrap().title,
        "reading"
    );
}

#[tokio::test]
async fn follow_up_reuses_retrieval_but_sends_only_current_evidence_and_logs_one_chat() {
    let f = Fixture::new();
    let (core, doc, chat) = f.start().await;
    let chats = core.chats();
    let stream = chats
        .ask(&chat.id, "book", turn_model(), endpoint())
        .await
        .unwrap();
    assert!(matches!(next(&stream).await,AnswerEvent::Started{question,..} if question=="book"));
    assert!(matches!(
        next(&stream).await,
        AnswerEvent::Retrieved {
            hit_count: 4,
            coverage: SearchCoverage {
                total_docs: 1,
                semantic_docs: 1
            }
        }
    ));
    assert_eq!(
        next(&stream).await,
        AnswerEvent::Delta {
            text: "🧭据".into()
        }
    );
    assert_eq!(
        next(&stream).await,
        AnswerEvent::Delta {
            text: "[1][2][1][5]".into()
        }
    );
    for i in [1, 2] {
        assert!(
            matches!(next(&stream).await,AnswerEvent::CitationAdded{citation} if citation.index==i && citation.source.as_ref().unwrap().doc_id==doc)
        );
    }
    let first = finish(stream, 20000).await;
    assert_eq!(first.answer, "🧭据[1][2][1][5]");
    assert_eq!(
        first
            .citation_spans
            .iter()
            .map(|s| (s.range.clone(), s.index))
            .collect::<Vec<_>>(),
        [(2..5, 1), (5..8, 2), (8..11, 1)]
    );
    assert_eq!(first.citations.len(), 2);
    let second = finish(
        chats
            .ask(&chat.id, "几本？", turn_model(), endpoint())
            .await
            .unwrap(),
        20000,
    )
    .await;
    assert_eq!(*f.queries.lock().unwrap(), ["book", "几本？\nbook"]);
    {
        let calls = f.client.calls.lock().unwrap();
        let prompt = &calls[0].0.messages[0].text;
        assert!(prompt.starts_with("You answer questions"));
        assert!(!prompt.contains("private-name"));
        assert_eq!(prompt.matches("book page").count(), 4);
        let request = &calls[1].0;
        assert_eq!(request.max_output_tokens, 2048);
        assert_eq!(request.messages.len(), 4);
        assert!(request.messages[0].text.starts_with("你是资料问答助手"));
        assert_eq!(request.messages[1].text, "book");
        assert_eq!(request.messages[2].role, ChatRole::Assistant);
        assert_eq!(request.messages[2].text, first.answer);
        assert_eq!(request.messages[3].text, second.question);
    }
    assert_eq!(
        chats.get_chat(&chat.id).await.unwrap().turns,
        [first, second]
    );
    assert!(chats.watch_active_turn(&chat.id).await.unwrap().is_none());
    let page = core
        .history()
        .list_history(PageRequest {
            cursor: None,
            limit: 10,
        })
        .await
        .unwrap();
    assert!(
        matches!(&page.items[..],[HistoryItem::Chat{chat:c}] if c.id==chat.id && c.turn_count==2)
    );
}

#[tokio::test]
async fn cancellation_replay_and_retry_preserve_partial_answer_and_isolate_turns() {
    let f = Fixture::new();
    let (core, _, chat) = f.start().await;
    let chats = core.chats();
    let id = &chat.id;
    let release = f.client.pause_after_first();
    let stream = chats
        .ask(id, "book", turn_model(), endpoint())
        .await
        .unwrap();
    assert!(matches!(next(&stream).await, AnswerEvent::Started { .. }));
    assert!(matches!(next(&stream).await, AnswerEvent::Retrieved { .. }));
    assert!(matches!(next(&stream).await, AnswerEvent::Delta { .. }));
    drop(stream);
    let replay = chats.watch_active_turn(id).await.unwrap().unwrap();
    assert!(matches!(next(&replay).await, AnswerEvent::Started { .. }));
    assert_eq!(
        next(&replay).await,
        AnswerEvent::Delta {
            text: "🧭据".into()
        }
    );
    assert_eq!(
        code(chats.ask(id, "other", turn_model(), endpoint()).await),
        40902
    );
    assert_eq!(
        code(chats.retry_last(id, turn_model(), endpoint()).await),
        40902
    );
    let second = chats.watch_active_turn(id).await.unwrap().unwrap();
    replay.cancel();
    assert_eq!(
        next(&replay).await,
        AnswerEvent::Delta { text: "[1,".into() }
    );
    let partial = finish(replay, 49900).await;
    assert_eq!(partial.answer, "🧭据[1,");
    assert!(partial.citations.is_empty());
    assert!(f.client.calls.lock().unwrap()[0].1.is_cancelled());
    release.send(()).unwrap();
    let retry = chats
        .retry_last(id, turn_model(), endpoint())
        .await
        .unwrap();
    second.cancel();
    assert_eq!(finish(second, 49900).await, partial);
    let done = finish(retry, 20000).await;
    assert_ne!(partial.id, done.id);
    assert_eq!(partial.question, done.question);
    assert_eq!(chats.get_chat(id).await.unwrap().turns, [done]);
    assert_eq!(*f.queries.lock().unwrap(), ["book", "book"]);
}

#[tokio::test]
async fn cancel_signals_the_client_without_waiting_for_a_database_writer() {
    let f = Fixture::new();
    let (core, _, chat) = f.start().await;
    let gate = f.client.pause_after_first();
    let stream = core
        .chats()
        .ask(&chat.id, "book", turn_model(), endpoint())
        .await
        .unwrap();
    while !matches!(next(&stream).await, AnswerEvent::Delta { .. }) {}
    let db = rusqlite::Connection::open(f.dir.path().join("metadata.sqlite3")).unwrap();
    db.execute_batch("BEGIN IMMEDIATE").unwrap();
    let cancelled = tokio::task::spawn_blocking(move || {
        stream.cancel();
        stream
    });
    let returned = tokio::time::timeout(Duration::from_secs(1), cancelled).await;
    db.execute_batch("ROLLBACK").unwrap();
    let stream = returned.unwrap().unwrap();
    assert!(f.client.calls.lock().unwrap()[0].1.is_cancelled());
    let turn = finish(stream, 49900).await;
    gate.send(()).unwrap();
    assert_eq!(core.chats().get_chat(&chat.id).await.unwrap().turns, [turn]);
}

#[tokio::test]
async fn checkpoint_background_expiry_and_startup_recovery_do_not_resend() {
    let f = Fixture::new();
    let (core, _, chat) = f.start().await;
    *f.client.response.lock().unwrap() = vec![delta("first【1】"), Ok(ChatEvent::Finished)];
    let release = f.client.pause_after_first();
    let stream = core
        .chats()
        .ask(&chat.id, "book", turn_model(), endpoint())
        .await
        .unwrap();
    while !matches!(next(&stream).await, AnswerEvent::CitationAdded { .. }) {}
    core.jobs().enter_background().await.unwrap();
    let db = rusqlite::Connection::open(f.dir.path().join("metadata.sqlite3")).unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            let saved: String = db
                .query_row("SELECT answer FROM turns WHERE code=10200", [], |r| {
                    r.get(0)
                })
                .unwrap();
            if saved == "first[1]" {
                break;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    })
    .await
    .unwrap();
    core.jobs().suspend_streams();
    let saved: u32 = db
        .query_row("SELECT code FROM turns", [], |r| r.get(0))
        .unwrap();
    assert_eq!(saved, 50401);
    release.send(()).unwrap();
    let partial = finish(stream, 50401).await;
    assert_eq!(partial.citations.len(), 1);
    assert_eq!(partial.answer, "first[1]");
    assert_eq!(
        code(
            core.chats()
                .retry_last(&chat.id, turn_model(), endpoint())
                .await
        ),
        status::NETWORK_INTERRUPTED
    );
    drop(core);
    // Recreate the last committed checkpoint as left by a process killed before Finished.
    db.execute("UPDATE turns SET code=10200", []).unwrap();
    drop(db);
    let core = f.open().await;
    assert_eq!(
        core.chats().get_chat(&chat.id).await.unwrap().turns,
        [partial]
    );
    assert_eq!(f.client.calls.lock().unwrap().len(), 1);
}

#[tokio::test]
async fn history_cursor_keeps_its_original_position_when_the_chat_moves() {
    let f = Fixture::new();
    let (core, _, older) = f.start().await;
    let lib = older.library_id.as_ref().unwrap();
    let chat = core
        .chats()
        .create_chat(lib, older.model.clone())
        .await
        .unwrap();
    let search = core.search().search(lib, "book", 1).await.unwrap();
    let history = core.history();
    let page = history
        .list_history(PageRequest {
            cursor: None,
            limit: 2,
        })
        .await
        .unwrap();
    assert!(
        matches!(&page.items[..], [HistoryItem::Search {search: s}, HistoryItem::Chat {chat: c}]
        if s.id == search.search_id && c.id == chat.id)
    );
    let db = rusqlite::Connection::open(f.dir.path().join("metadata.sqlite3")).unwrap();
    db.execute(
        "UPDATE chats SET updated_at = (SELECT max(used_at)+1 FROM history) WHERE id=?1",
        [&chat.id],
    )
    .unwrap();
    let next = history
        .list_history(PageRequest {
            cursor: page.next_cursor.clone(),
            limit: 2,
        })
        .await
        .unwrap();
    assert!(matches!(&next.items[..], [HistoryItem::Chat {chat: c}] if c.id == older.id));
    assert!(next.next_cursor.is_none());
    history.delete_chat(&chat.id).await.unwrap();
    assert_eq!(
        code(
            history
                .list_history(PageRequest {
                    cursor: page.next_cursor,
                    limit: 2
                })
                .await
        ),
        40000
    );
}

#[tokio::test]
async fn mixed_history_and_deleted_sources_survive_reopen_and_deleted_library_is_read_only() {
    let f = Fixture::new();
    let (core, doc, chat) = f.start().await;
    let lib = chat.library_id.as_ref().unwrap();
    let id = &chat.id;
    let first = finish(
        core.chats()
            .ask(id, "book", turn_model(), endpoint())
            .await
            .unwrap(),
        20000,
    )
    .await;
    let search = core.search().search(lib, "book", 1).await.unwrap();
    let page = core
        .history()
        .list_history(PageRequest {
            cursor: None,
            limit: 1,
        })
        .await
        .unwrap();
    assert!(matches!(&page.items[0],HistoryItem::Search{search:s} if s.id==search.search_id));
    let page = core
        .history()
        .list_history(PageRequest {
            cursor: page.next_cursor,
            limit: 1,
        })
        .await
        .unwrap();
    assert!(matches!(&page.items[0],HistoryItem::Chat{chat:c} if c.id==chat.id));
    assert!(page.next_cursor.is_none());
    core.documents().rename_document(&doc, "new").await.unwrap();
    assert_eq!(
        core.chats().get_chat(id).await.unwrap().turns[0].citations[0]
            .source
            .as_ref()
            .unwrap()
            .doc_name,
        "new"
    );
    core.documents().delete_documents(&[doc]).await.unwrap();
    finish(
        core.chats()
            .ask(id, "book", turn_model(), endpoint())
            .await
            .unwrap(),
        40001,
    )
    .await;
    assert_eq!(f.client.calls.lock().unwrap().len(), 1);
    core.vector_libraries()
        .rename_library(lib, "after")
        .await
        .unwrap();
    assert_eq!(
        core.chats()
            .get_chat(id)
            .await
            .unwrap()
            .summary
            .library_name,
        "after"
    );
    core.vector_libraries().delete_library(lib).await.unwrap();
    drop(core);
    let core = f.open().await;
    let chats = core.chats();
    let detail = chats.get_chat(id).await.unwrap();
    assert!(detail.summary.read_only);
    assert_eq!(detail.summary.library_name, "after");
    assert!(detail.summary.library_id.is_none());
    assert_eq!(detail.turns[0].answer, first.answer);
    assert_eq!(detail.turns[0].citation_spans, first.citation_spans);
    assert!(detail.turns[0].citations.iter().all(|c| c.source.is_none()));
    assert_eq!(
        code(chats.ask(id, "book", turn_model(), endpoint()).await),
        40303
    );
    assert_eq!(
        code(chats.retry_last(id, turn_model(), endpoint()).await),
        40303
    );
    assert_eq!(code(chats.switch_model(id, chat.model).await), 40303);
    core.history().delete_chat(id).await.unwrap();
    assert_eq!(code(chats.get_chat(id).await), 40400);
    assert_eq!(code(core.history().delete_chat(id).await), 40400);
    let record = core.history().get_search(&search.search_id).await.unwrap();
    assert_eq!(record.summary.library_name, "books");
    assert_eq!(record.hits, [None]);
}

#[tokio::test]
async fn switch_pins_active_turn_and_stale_retry_preserves_history() {
    let f = Fixture::new();
    let (core, _, chat) = f.start().await;
    let chats = core.chats();
    let id = &chat.id;
    let selected = ModelRef {
        provider_id: "second".into(),
        model_id: "other".into(),
    };
    let mut updated = TurnModel {
        model_ref: selected.clone(),
        name: "replacement".into(),
        context_window: 1,
        max_output: 32,
    };
    let mut target = endpoint();
    target.format = ChatApiFormat::Anthropic;
    target.base_url = "https://second.invalid".into();
    target.api_key = REPLACEMENT_CREDENTIAL.into();
    let gate = f.client.pause_after_first();
    let stream = chats
        .ask(id, "book", turn_model(), endpoint())
        .await
        .unwrap();
    while !matches!(next(&stream).await, AnswerEvent::Delta { .. }) {}
    assert_eq!(
        chats
            .switch_model(id, selected.clone())
            .await
            .unwrap()
            .model,
        selected
    );
    gate.send(()).unwrap();
    let first = finish(stream, 20000).await;
    assert_eq!(first.model, chat.model);
    let failed = finish(
        chats
            .ask(id, "again", updated.clone(), target.clone())
            .await
            .unwrap(),
        40002,
    )
    .await;
    assert_eq!(failed.model, selected);
    assert_eq!(f.client.calls.lock().unwrap().len(), 1);
    assert_eq!(
        code(chats.retry_last(id, turn_model(), endpoint()).await),
        40000
    );
    assert_eq!(chats.get_chat(id).await.unwrap().turns[1], failed);
    updated.context_window = 8192;
    let retry = finish(chats.retry_last(id, updated, target).await.unwrap(), 20000).await;
    assert_eq!(retry.model, selected);
    assert_ne!(retry.id, failed.id);
    assert_eq!(retry.question, failed.question);
    {
        let calls = f.client.calls.lock().unwrap();
        assert_eq!(calls.len(), 2);
        assert_eq!(calls[0].0.model, "remote-model");
        assert_eq!(calls[1].0.model, "replacement");
        assert_eq!(calls[1].0.max_output_tokens, 32);
    }
    drop(chats);
    drop(core);
    let core = f.open().await;
    assert!(core.chats().privacy_notice_acknowledged().await.unwrap());
    assert_eq!(
        core.chats().get_chat(id).await.unwrap().turns,
        [first, retry]
    );
    core.chats().switch_model(id, chat.model).await.unwrap();
    for name in ["metadata.sqlite3", "metadata.sqlite3-wal"] {
        let path = f.dir.path().join(name);
        if path.is_file() {
            let bytes = std::fs::read(path).unwrap();
            for marker in [
                INITIAL_CREDENTIAL,
                REPLACEMENT_CREDENTIAL,
                "https://second.invalid",
                "remote-model",
            ] {
                assert!(!bytes
                    .windows(marker.len())
                    .any(|chunk| chunk == marker.as_bytes()));
            }
        }
    }
}

#[tokio::test]
async fn long_followup_is_lexical_only_and_trimming_never_removes_saved_turns() {
    let f = Fixture::new();
    let (core, _, chat) = f.start().await;
    let chats = core.chats();
    let id = &chat.id;
    let q = "book ".repeat(600);
    let first = finish(
        chats.ask(id, &q, turn_model(), endpoint()).await.unwrap(),
        20000,
    )
    .await;
    let mut short = turn_model();
    short.model_ref.model_id = "short".into();
    short.name = "short".into();
    short.context_window = 900;
    short.max_output = 32;
    chats
        .switch_model(id, short.model_ref.clone())
        .await
        .unwrap();
    let stream = chats.ask(id, "next", short, endpoint()).await.unwrap();
    assert!(matches!(next(&stream).await, AnswerEvent::Started { .. }));
    assert!(matches!(
        next(&stream).await,
        AnswerEvent::Retrieved {
            hit_count: 4,
            coverage: SearchCoverage {
                total_docs: 1,
                semantic_docs: 0
            }
        }
    ));
    assert_eq!(
        next(&stream).await,
        AnswerEvent::HistoryTrimmed { dropped_turns: 1 }
    );
    let second = finish(stream, 20000).await;
    assert_eq!(f.queries.lock().unwrap()[1], format!("next\n{q}"));
    assert_eq!(f.client.calls.lock().unwrap()[1].0.messages.len(), 2);
    assert_eq!(chats.get_chat(id).await.unwrap().turns, [first, second]);
}

#[tokio::test]
async fn no_hits_send_empty_evidence_and_provider_failures_keep_text_without_automatic_retry() {
    let f = Fixture::new();
    let (core, _, chat) = f.start().await;
    let id = &chat.id;
    let q = "absent ".repeat(600);
    for (i, error) in [
        PortError::ApiKeyInvalid,
        PortError::ProviderModelNotFound,
        PortError::RateLimited,
        PortError::ContentRejected,
        PortError::ProviderError,
        PortError::ProviderUnavailable,
        PortError::NetworkUnavailable,
        PortError::NetworkTimeout,
        PortError::NetworkInterrupted,
        PortError::TlsError,
    ]
    .into_iter()
    .enumerate()
    {
        *f.client.response.lock().unwrap() = vec![delta("partial [1]【"), Err(error.clone())];
        let stream = if i == 0 {
            core.chats().ask(id, &q, turn_model(), endpoint()).await
        } else {
            core.chats().retry_last(id, turn_model(), endpoint()).await
        }
        .unwrap();
        assert!(matches!(next(&stream).await, AnswerEvent::Started { .. }));
        assert!(matches!(
            next(&stream).await,
            AnswerEvent::Retrieved { hit_count: 0, .. }
        ));
        let turn = finish(stream, error.code()).await;
        assert_eq!(
            turn.status.status.retryable,
            status::retryable(error.code())
        );
        assert_eq!(turn.answer, "partial [1]【");
        assert!(turn.citations.is_empty());
        assert!(turn.citation_spans.is_empty());
        let calls = f.client.calls.lock().unwrap();
        assert_eq!(calls.len(), i + 1);
        assert!(calls[i].0.messages[0].text.ends_with("\n\nEvidence\n"));
    }
}

#[tokio::test]
async fn deleting_a_document_redacts_unread_citation_and_finished_events() {
    let f = Fixture::new();
    let (core, doc, chat) = f.start().await;
    let gate = f.client.pause_after_first();
    let stream = core
        .chats()
        .ask(&chat.id, "book", turn_model(), endpoint())
        .await
        .unwrap();
    while !matches!(next(&stream).await, AnswerEvent::Delta { .. }) {}
    let unread = core
        .chats()
        .watch_active_turn(&chat.id)
        .await
        .unwrap()
        .unwrap();
    gate.send(()).unwrap();
    let mut expected = finish(stream, 20000).await;
    assert_eq!(expected.citations.len(), 2);
    core.documents().delete_documents(&[doc]).await.unwrap();
    for citation in &mut expected.citations {
        assert!(citation.source.take().is_some());
        loop {
            if let AnswerEvent::CitationAdded { citation: queued } = next(&unread).await {
                assert_eq!(queued, *citation);
                break;
            }
        }
    }
    assert_eq!(finish(unread, 20000).await, expected);
}

#[tokio::test]
async fn deleting_a_document_mid_stream_clears_both_already_cited_and_later_sources() {
    let f = Fixture::new();
    let (core, doc, chat) = f.start().await;
    *f.client.response.lock().unwrap() = vec![
        delta("start [1]"),
        delta("later [2]"),
        Ok(ChatEvent::Finished),
    ];
    let gate = f.client.pause_after_first();
    let stream = core
        .chats()
        .ask(&chat.id, "book", turn_model(), endpoint())
        .await
        .unwrap();
    while !matches!(next(&stream).await, AnswerEvent::CitationAdded { .. }) {}
    core.documents().delete_documents(&[doc]).await.unwrap();
    gate.send(()).unwrap();
    assert!(matches!(next(&stream).await, AnswerEvent::Delta { .. }));
    assert!(
        matches!(next(&stream).await,AnswerEvent::CitationAdded{citation} if citation.index==2 && citation.source.is_none())
    );
    let turn = finish(stream, 20000).await;
    assert_eq!(turn.citations.len(), 2);
    assert!(turn.citations.iter().all(|c| c.source.is_none()));
    assert_eq!(core.chats().get_chat(&chat.id).await.unwrap().turns, [turn]);
}

#[tokio::test]
async fn separate_chats_run_concurrently_and_stop_or_delete_cancels_only_its_own_stream() {
    let f = Fixture::new();
    let (core, _, chat) = f.start().await;
    let chats = core.chats();
    let other = chats
        .create_chat(chat.library_id.as_ref().unwrap(), chat.model.clone())
        .await
        .unwrap();
    let gate = f.client.pause_after_first();
    let first = chats
        .ask(&chat.id, "book", turn_model(), endpoint())
        .await
        .unwrap();
    while !matches!(next(&first).await, AnswerEvent::Delta { .. }) {}
    let gate2 = f.client.pause_after_first();
    let second = chats
        .ask(&other.id, "book", turn_model(), endpoint())
        .await
        .unwrap();
    while !matches!(next(&second).await, AnswerEvent::Delta { .. }) {}
    chats.stop(&chat.id).await.unwrap();
    let partial = finish(first, 49900).await;
    gate.send(()).unwrap();
    assert_eq!(chats.get_chat(&chat.id).await.unwrap().turns, [partial]);
    assert!(!f.client.calls.lock().unwrap()[1].1.is_cancelled());
    core.history().delete_chat(&other.id).await.unwrap();
    assert!(f.client.calls.lock().unwrap()[1].1.is_cancelled());
    gate2.send(()).unwrap();
    finish(second, 49900).await;
    assert_eq!(code(chats.get_chat(&other.id).await), 40400);
}

#[tokio::test]
async fn cancellation_during_retrieval_never_starts_a_remote_request() {
    let mut f = Fixture::new();
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let (release, gate) = mpsc::channel();
    let once = Mutex::new(Some((entered, gate)));
    Arc::get_mut(&mut f.index).unwrap().searched =
        Some(Box::new(move |kind, _, _, _, token, _| {
            if kind == HitKind::Lexical {
                let (entered, gate) = once.lock().unwrap().take().unwrap();
                assert!(entered.send(token.clone()).is_ok());
                gate.recv_timeout(WAIT).unwrap();
            }
            Ok(())
        }));
    let (core, _, chat) = f.start().await;
    let stream = core
        .chats()
        .ask(&chat.id, "book", turn_model(), endpoint())
        .await
        .unwrap();
    let token = tokio::time::timeout(WAIT, waiting).await.unwrap().unwrap();
    core.chats().stop(&chat.id).await.unwrap();
    assert!(token.is_cancelled());
    release.send(()).unwrap();
    assert!(matches!(next(&stream).await, AnswerEvent::Started { .. }));
    assert!(
        matches!(next(&stream).await,AnswerEvent::Finished{turn} if turn.status.status.code==49900)
    );
    assert!(stream.next().await.is_none());
    assert!(f.client.calls.lock().unwrap().is_empty());
}

#[tokio::test]
async fn failed_turn_write_closes_the_checkpoint_and_allows_manual_regeneration() {
    failed_write("UPDATE OF answer").await;
}

#[tokio::test]
async fn failed_status_write_still_exposes_a_terminal_turn_and_allows_manual_regeneration() {
    failed_write("UPDATE").await;
}

async fn failed_write(operation: &str) {
    let f = Fixture::new();
    let (core, _, chat) = f.start().await;
    let db = rusqlite::Connection::open(f.dir.path().join("metadata.sqlite3")).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER fail_answer BEFORE {operation} ON turns
                      BEGIN SELECT RAISE(ABORT,'failed write'); END;"
    ))
    .unwrap();
    let turn = finish(
        core.chats()
            .ask(&chat.id, "book", turn_model(), endpoint())
            .await
            .unwrap(),
        50000,
    )
    .await;
    assert!(!turn.answer.is_empty());
    let saved = core
        .chats()
        .get_chat(&chat.id)
        .await
        .unwrap()
        .turns
        .remove(0);
    assert_eq!(saved.status.status.code, 50000);
    assert!(saved.answer.is_empty());
    assert!(core
        .chats()
        .watch_active_turn(&chat.id)
        .await
        .unwrap()
        .is_none());
    db.execute_batch("DROP TRIGGER fail_answer").unwrap();
    let retry = finish(
        core.chats()
            .retry_last(&chat.id, turn_model(), endpoint())
            .await
            .unwrap(),
        20000,
    )
    .await;
    assert_ne!(retry.id, saved.id);
    assert_eq!(
        core.chats().get_chat(&chat.id).await.unwrap().turns,
        [retry]
    );
}
