#![cfg(feature = "real")]

#[path = "support/adapters.rs"]
mod adapters;
#[path = "support/chat.rs"]
mod chat;
#[path = "support/resolver.rs"]
mod resolver;

use mk_ports::status;
use mkcore::*;
use std::io::{BufRead, BufReader, Read, Write};
use std::net::TcpListener;
use std::sync::{Arc, Mutex};
use std::time::Duration;

fn config(dir: &tempfile::TempDir) -> CoreConfig {
    CoreConfig {
        data_dir: dir.path().join("data").to_str().unwrap().into(),
        cache_dir: dir.path().join("cache").to_str().unwrap().into(),
        device: DeviceProfile {
            max_threads: 2,
            memory_budget_mb: 128,
            embed_batch_size: 8,
        },
        fake: Some(FakeOptions {
            scenario: "errors".into(),
            speed: 0.0,
            persist: true,
        }),
    }
}

async fn open(config: CoreConfig) -> CoreResult<Arc<Core>> {
    open_core(
        config,
        Arc::new(adapters::Sched),
        Arc::new(resolver::Resolver),
    )
    .await
}

fn code(e: CoreError) -> u32 {
    let CoreError::Failure { status } = e;
    status.code
}

#[tokio::test]
async fn real_open_validates_resources_and_ignores_fake_options() {
    let dir = tempfile::tempdir().unwrap();
    let mut invalid = config(&dir);
    invalid.device.embed_batch_size = 0;
    assert_eq!(
        open(invalid).await.err().map(code),
        Some(status::INVALID_ARGUMENT)
    );
    let mut relative = config(&dir);
    relative.cache_dir = "relative".into();
    assert_eq!(
        open(relative).await.err().map(code),
        Some(status::INVALID_ARGUMENT)
    );
    let core = open(config(&dir)).await.unwrap();
    assert_eq!(
        open(config(&dir)).await.err().map(code),
        Some(status::STORAGE_LOCKED)
    );
    let models = core.embedding_models().list_models().await.unwrap();
    assert_eq!(models.len(), 2);
    assert_eq!(
        models.iter().find(|m| m.is_default).unwrap().download_size,
        639150592
    );
    assert!(core.libraries().list_libraries().await.unwrap().is_empty());
    let changes = core.watch_changes();
    core.groups().create_group("持久分组".into()).await.unwrap();
    assert!(matches!(changes.next().await, Some(DataChange::Groups)));
    changes.cancel();
    drop(changes);
    drop(core);
    let reopened = open(config(&dir)).await.unwrap();
    assert!(reopened
        .groups()
        .list_groups()
        .await
        .unwrap()
        .iter()
        .any(|g| g.name == "持久分组"));
}

struct Pdf(Mutex<&'static [u8]>, Mutex<usize>);
impl FileSource for Pdf {
    fn name(&self) -> String {
        "sample.pdf".into()
    }
    fn size(&self) -> Option<i64> {
        None
    }
    fn read(&self, max_len: i32) -> Result<Vec<u8>, AdapterError> {
        let mut bytes = self.0.lock().unwrap();
        let (chunk, rest) = bytes.split_at(bytes.len().min(max_len as usize));
        *bytes = rest;
        Ok(chunk.to_vec())
    }
    fn persistent_token(&self) -> Option<String> {
        None
    }
    fn finish(&self) {
        *self.1.lock().unwrap() += 1;
    }
}

fn provider(
    replies: Vec<&'static str>,
) -> (String, std::thread::JoinHandle<Vec<serde_json::Value>>) {
    let server = TcpListener::bind("127.0.0.1:0").unwrap();
    let url = format!("http://{}/v1", server.local_addr().unwrap());
    let thread = std::thread::spawn(move || {
        replies.into_iter().map(|reply| {
            let (mut client, _) = server.accept().unwrap();
            client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
            let mut reader = BufReader::new(&client);
            let headers: Vec<_> = reader.by_ref().lines().map(Result::unwrap)
                .take_while(|s| !s.is_empty()).map(|s| s.to_ascii_lowercase()).collect();
            assert!(headers[0].starts_with("post /v1/chat/completions "));
            assert!(headers.iter().any(|s| s == "authorization: bearer test-only"));
            let size = headers.iter().find_map(|s| s.strip_prefix("content-length: ")).unwrap();
            let mut body = vec![0; size.parse().unwrap()];
            reader.read_exact(&mut body).unwrap();
            write!(client, "HTTP/1.1 200 OK\r\nContent-Type: text/event-stream\r\nConnection: close\r\n\r\n{reply}").unwrap();
            serde_json::from_slice(&body).unwrap()
        }).collect()
    });
    (url, thread)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn probe_sends_only_the_short_prompt() {
    let dir = tempfile::tempdir().unwrap();
    let core = open(config(&dir)).await.unwrap();
    let (url, requests) = provider(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"OK\"}}]}\n\ndata: [DONE]\n\n",
    ]);
    let mut target = chat::chat_config().target;
    target.base_url = url;
    let chats = core.chats();
    let missing = chats
        .test_connection(target.clone(), "  ".into())
        .await
        .unwrap();
    assert_eq!(missing.status.code, 40101);
    let result = chats
        .test_connection(target, "test-only".into())
        .await
        .unwrap();
    assert_eq!(result.status.code, 20000);
    assert!(result.latency_ms.is_some());
    let requests = requests.join().unwrap();
    assert_eq!(
        requests[0]["messages"],
        serde_json::json!([{"role":"user","content":"Reply OK."}])
    );
    assert_eq!(requests[0]["max_tokens"], 8);
    assert!(!chats.privacy_notice_acknowledged().await.unwrap());
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn answer_retries_with_real_pdf_evidence_and_utf16_citations() {
    tokio::time::timeout(Duration::from_secs(25), exercise_chat())
        .await
        .unwrap();
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn cancelling_just_after_started_still_delivers_one_terminal_event() {
    let dir = tempfile::tempdir().unwrap();
    let core = open(config(&dir)).await.unwrap();
    let library = import_sample(&core).await;
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let mut cfg = chat::chat_config();
    cfg.target.base_url = format!("http://{}/v1", listener.local_addr().unwrap());
    let chats = core.chats();
    chats.acknowledge_privacy_notice().await.unwrap();
    let chat = chats
        .create_chat(library.id, cfg.model_ref.clone())
        .await
        .unwrap();
    let stream = chats
        .ask(chat.id, "向量".into(), cfg, "test-only".into())
        .await
        .unwrap();
    assert!(matches!(
        stream.next().await,
        Some(AnswerEvent::Started { .. })
    ));
    stream.cancel();
    let turn = tokio::time::timeout(Duration::from_secs(5), terminal(stream))
        .await
        .unwrap();
    assert_eq!(turn.status.status.code, status::CANCELLED);
}

async fn exercise_chat() {
    let dir = tempfile::tempdir().unwrap();
    let core = open(config(&dir)).await.unwrap();
    let library = import_sample(&core).await;
    let result = core
        .search()
        .search(library.id.clone(), "向量".into(), 4)
        .await
        .unwrap();
    assert!(!result.hits[0].location.rects.is_empty());
    let (url, requests) = provider(vec![
        "data: {\"choices\":[{\"delta\":{\"content\":\"部分\"}}]}\n\n",
        "data: {\"choices\":[{\"delta\":{\"content\":\"😀𠀀\"}}]}\n\ndata: {\"choices\":[{\"delta\":{\"content\":\"[1]\"}}]}\n\ndata: [DONE]\n\n",
    ]);
    let chats = core.chats();
    let mut cfg = chat::chat_config();
    cfg.target.base_url = url;
    let id = chats
        .create_chat(library.id, cfg.model_ref.clone())
        .await
        .unwrap()
        .id;
    let ask = || chats.ask(id.clone(), "向量".into(), cfg.clone(), "test-only".into());
    assert_eq!(ask().await.err().map(code), Some(40302));
    chats.acknowledge_privacy_notice().await.unwrap();
    let stream = ask().await.unwrap();
    let partial = terminal(stream).await;
    assert_eq!(partial.status.status.code, 50401);
    assert_eq!(partial.answer, "部分");
    let retried = chats
        .retry_last(id.clone(), cfg, "test-only".into())
        .await
        .unwrap();
    let turn = terminal(retried).await;
    assert_eq!(turn.status.status.code, 20000);
    assert_eq!(turn.answer, "😀𠀀[1]");
    assert_eq!(turn.citation_spans[0].range.start, 4);
    assert_eq!(turn.citation_spans[0].range.end, 7);
    assert!(turn.citations[0].source.is_some());
    let history = chats.get_chat(id).await.unwrap();
    assert_eq!(history.turns.len(), 1);
    assert_eq!(history.turns[0].answer, turn.answer);
    let requests = requests.join().unwrap();
    assert_eq!(requests.len(), 2);
    for body in requests {
        assert_eq!(body["model"], "demo-chat");
        assert_eq!(body["stream"], true);
        assert!(body["messages"][0]["content"]
            .as_str()
            .unwrap()
            .contains("向量"));
    }
}

async fn terminal(stream: Arc<AnswerStream>) -> Turn {
    let mut text = String::new();
    while let Some(event) = stream.next().await {
        match event {
            AnswerEvent::Delta { text: delta } => text.push_str(&delta),
            AnswerEvent::Finished { turn } => {
                assert_eq!(turn.answer, text);
                assert!(stream.next().await.is_none());
                return turn;
            }
            _ => {}
        }
    }
    panic!("missing terminal event")
}

async fn import_sample(core: &Core) -> LibrarySummary {
    let jobs = core.jobs();
    jobs.enter_foreground().await.unwrap();
    let group = core
        .groups()
        .list_groups()
        .await
        .unwrap()
        .into_iter()
        .find(|g| g.is_default)
        .unwrap();
    let file = Arc::new(Pdf(
        Mutex::new(include_bytes!("../fixtures/pdf/sample.pdf")),
        Mutex::new(0),
    ));
    let id = core
        .documents()
        .import_files(vec![file.clone()], group.id)
        .await
        .unwrap();
    let stream = jobs.watch_job(id.clone());
    while stream.next().await.is_some() {}
    let JobResult::Import { items } = jobs.job_result(id).await.unwrap() else {
        panic!()
    };
    assert_eq!(items[0].outcome.status.code, 20000);
    assert_eq!(*file.1.lock().unwrap(), 1);
    let doc = items[0].outcome.doc_id.clone().unwrap();
    // Keep the model download queued. Lexical retrieval must work without an installed GGUF.
    jobs.enter_background().await.unwrap();
    core.libraries()
        .create_library("检索".into(), vec![MemberSelection::Document { id: doc }])
        .await
        .unwrap()
        .library
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pdfium_rectangles_match_all_ten_reference_pages() {
    let dir = tempfile::tempdir().unwrap();
    let core = open(config(&dir)).await.unwrap();
    let library = import_sample(&core).await;
    let passages: Vec<serde_json::Value> =
        serde_json::from_str(include_str!("../fixtures/pdf/passages.json")).unwrap();
    let mut errors = [0.0_f64; 2];
    for passage in passages {
        let text = passage["text"].as_str().unwrap();
        let expected = &passage["location"];
        let results = core
            .search()
            .search(library.id.clone(), text.into(), 10)
            .await
            .unwrap();
        let hit = results
            .hits
            .into_iter()
            .find(|h| h.location.page as i64 == expected["page"].as_i64().unwrap())
            .expect("reference page");
        assert_eq!(
            hit.location.rotation as i64,
            expected["rotation"].as_i64().unwrap()
        );
        // Independent FPDFText_GetLooseCharBox measurement with chromium/8193.
        // For this fixture only the descender differs from pypdfium2 5.3.0.
        let rotated = hit.location.rotation == 90;
        let crop = &hit.location.crop_box;
        let display_height = if rotated { crop.width } else { crop.height };
        let first_height = match hit.location.page {
            3 => 16.720,
            8 => 18.000,
            _ => 15.936,
        };
        for ((actual, name), max_error) in [
            (&hit.location.rects, "rects"),
            (&hit.location.display_rects, "display_rects"),
        ]
        .into_iter()
        .zip(&mut errors)
        {
            // Real chunks include the header and title. passages.json records the last two lines.
            let rects = expected[name].as_array().unwrap();
            let passage = &actual[actual.len() - rects.len()..];
            for ((r, goal), height) in passage.iter().zip(rects).zip([first_height, 15.936]) {
                let mut reference = goal.clone();
                if name == "display_rects" {
                    reference["height"] = (height / f64::from(display_height)).into();
                } else if rotated {
                    reference["width"] = height.into();
                } else {
                    let top = goal["y"].as_f64().unwrap() + goal["height"].as_f64().unwrap();
                    reference["y"] = (top - height).into();
                    reference["height"] = height.into();
                }
                for (value, field) in [
                    (r.x, "x"),
                    (r.y, "y"),
                    (r.width, "width"),
                    (r.height, "height"),
                ] {
                    let value = f64::from(value);
                    *max_error = max_error.max((value - goal[field].as_f64().unwrap()).abs());
                    let tolerance = if name == "rects" { 0.01 } else { 0.0001 };
                    assert!(
                        (value - reference[field].as_f64().unwrap()).abs() < tolerance,
                        "page {} {name} {field}",
                        hit.location.page
                    );
                }
            }
        }
    }
    println!(
        "max deviation from Fake: {} PDF points, {} normalized",
        errors[0], errors[1]
    );
}
