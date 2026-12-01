//! Fake core 冒烟测试：用 Rust 实现适配器，走一遍主要流程

use std::sync::{Arc, Mutex};
use std::time::Duration;

use mkcore::*;

struct MemFile {
    name: String,
    data: Mutex<Vec<u8>>,
    closed: Mutex<u32>,
}
impl FileSource for MemFile {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn size(&self) -> Option<i64> {
        Some(self.data.lock().unwrap().len() as i64)
    }
    fn read(&self, max_len: i32) -> Result<Vec<u8>, AdapterError> {
        let mut d = self.data.lock().unwrap();
        let n = (max_len as usize).min(d.len());
        Ok(d.drain(..n).collect())
    }
    fn persistent_token(&self) -> Option<String> {
        None
    }
    fn close(&self) {
        *self.closed.lock().unwrap() += 1;
    }
}

struct Secrets(Mutex<Vec<(String, String)>>);
impl SecretStore for Secrets {
    fn get(&self, key: String) -> Result<Option<String>, AdapterError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.clone()))
    }
    fn set(&self, key: String, value: String) -> Result<(), AdapterError> {
        let mut m = self.0.lock().unwrap();
        m.retain(|(k, _)| *k != key);
        m.push((key, value));
        Ok(())
    }
    fn delete(&self, key: String) -> Result<(), AdapterError> {
        self.0.lock().unwrap().retain(|(k, _)| *k != key);
        Ok(())
    }
    fn list_keys(&self) -> Result<Vec<String>, AdapterError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(k, _)| k.clone())
            .collect())
    }
}
struct Sched;
impl BackgroundScheduler for Sched {
    fn request_run(&self, _: BackgroundWork) -> Result<(), AdapterError> {
        Ok(())
    }
    fn cancel(&self, _: BackgroundWork) -> Result<(), AdapterError> {
        Ok(())
    }
}
struct Resolver;
impl SourceResolver for Resolver {
    fn resolve_file(&self, _: String) -> Result<Arc<dyn FileSource>, AdapterError> {
        Err(AdapterError::NotFound)
    }
    fn resolve_folder(&self, _: String) -> Result<Arc<dyn FolderSource>, AdapterError> {
        Err(AdapterError::NotFound)
    }
    fn release(&self, _: String) {}
}

async fn open(dir: &str, scenario: &str) -> Arc<Core> {
    let _ = std::fs::remove_dir_all(dir);
    open_core(
        CoreConfig {
            data_dir: format!("{dir}/data"),
            cache_dir: format!("{dir}/cache"),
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
        },
        Arc::new(Secrets(Mutex::new(vec![]))),
        Arc::new(Sched),
        Arc::new(Resolver),
    )
    .await
    .expect("open_core")
}

fn page(limit: i32) -> PageRequest {
    PageRequest {
        cursor: None,
        limit,
    }
}
fn q() -> DocumentQuery {
    DocumentQuery {
        group_id: None,
        name_contains: None,
        sort: DocumentSort::NameAsc,
    }
}

async fn wait_job(core: &Core, id: &str) -> JobInfo {
    for _ in 0..400 {
        let j = core.jobs().get_job(id.to_string()).await.unwrap();
        if j.state.is_finished_for_test() {
            return j;
        }
        tokio::time::sleep(Duration::from_millis(25)).await;
    }
    panic!("job {id} 超时");
}
trait Fin {
    fn is_finished_for_test(&self) -> bool;
}
impl Fin for JobState {
    fn is_finished_for_test(&self) -> bool {
        matches!(
            self,
            JobState::Completed | JobState::Failed { .. } | JobState::Cancelled
        )
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn default_scenario_flow() {
    let core = open("/tmp/mk-smoke-default", "default").await;
    assert_eq!(core_version(), "0.1.0");

    // 场景内容（§14.3）：3 个分组、20 个文档、2 个向量库、5 条历史
    assert_eq!(core.groups().list_groups().await.unwrap().len(), 3);
    assert_eq!(
        core.documents()
            .list_documents(q(), page(200))
            .await
            .unwrap()
            .items
            .len(),
        20
    );
    assert_eq!(core.libraries().list_libraries().await.unwrap().len(), 2);
    assert_eq!(
        core.history()
            .list_history(page(50))
            .await
            .unwrap()
            .items
            .len(),
        5
    );

    // 分页
    let p1 = core.documents().list_documents(q(), page(8)).await.unwrap();
    assert_eq!(p1.items.len(), 8);
    let p2 = core
        .documents()
        .list_documents(
            q(),
            PageRequest {
                cursor: p1.next_cursor,
                limit: 8,
            },
        )
        .await
        .unwrap();
    assert_eq!(p2.items.len(), 8);

    // 笔记库在向量化中，恢复的任务处于后台暂停，直到 enter_foreground
    let libs = core.libraries().list_libraries().await.unwrap();
    let notes = libs.iter().find(|l| l.name == "笔记库").unwrap();
    assert!(matches!(notes.status, LibraryStatus::Embedding { .. }));
    let jobs = core.jobs().list_jobs().await.unwrap();
    assert_eq!(jobs.len(), 1);
    assert!(matches!(
        jobs[0].state,
        JobState::Paused {
            reason: PauseReason::Background
        }
    ));
    let changes = core.watch_changes();
    core.jobs().enter_foreground().await.unwrap();
    let done = wait_job(&core, &jobs[0].id).await;
    assert!(
        matches!(done.state, JobState::Completed),
        "{:?}",
        done.state
    );
    let notes = core
        .libraries()
        .get_library(notes.id.clone())
        .await
        .unwrap();
    assert!(matches!(notes.summary.status, LibraryStatus::Ready));
    assert!(tokio::time::timeout(Duration::from_secs(2), changes.next())
        .await
        .unwrap()
        .is_some());

    // 检索：关键词 + 语义，写入历史
    let lib1 = libs.iter().find(|l| l.name == "论文库").unwrap();
    let r = core
        .search()
        .search(lib1.id.clone(), "检索".into(), 20)
        .await
        .unwrap();
    assert!(!r.hits.is_empty());
    assert!(!r.hits[0].highlights.is_empty());
    assert_eq!(r.coverage.total_docs, 8);
    assert_eq!(
        core.history()
            .list_history(page(50))
            .await
            .unwrap()
            .items
            .len(),
        6
    );
    assert!(
        matches!(core.search().search("nope".into(), "x".into(), 5).await, Err(CoreError::Failure { info }) if info.code == ErrorCode::NotFound)
    );

    // 问答：流式输出，以 Finished 结束；引用已规范化
    let chat = core
        .chats()
        .create_chat(lib1.id.clone(), None)
        .await
        .unwrap();
    let stream = core
        .chats()
        .ask(chat.id.clone(), "什么是混合检索？".into())
        .await
        .unwrap();
    assert!(
        matches!(core.chats().ask(chat.id.clone(), "再问".into()).await, Err(CoreError::Failure { info }) if info.code == ErrorCode::ChatBusy)
    );
    let (mut deltas, mut cites, mut finished) = (0, 0, None);
    while let Some(ev) = stream.next().await {
        match ev {
            AnswerEvent::Delta { .. } => deltas += 1,
            AnswerEvent::CitationAdded { .. } => cites += 1,
            AnswerEvent::Finished { turn } => finished = Some(turn),
            _ => {}
        }
    }
    let turn = finished.expect("Finished");
    assert!(deltas > 3 && cites >= 1, "deltas={deltas} cites={cites}");
    assert!(matches!(turn.status, TurnStatus::Complete));
    assert_eq!(turn.citation_spans.len(), turn.citations.len());
    let detail = core.chats().get_chat(chat.id.clone()).await.unwrap();
    assert_eq!(detail.turns.len(), 1);
    assert_eq!(detail.summary.title, "什么是混合检索？");

    // 停止：状态 Stopped，之后可以重新生成
    let stream = core
        .chats()
        .ask(chat.id.clone(), "介绍滑动窗口".into())
        .await
        .unwrap();
    stream.cancel();
    let mut last = None;
    while let Some(ev) = stream.next().await {
        if let AnswerEvent::Finished { turn } = ev {
            last = Some(turn);
        }
    }
    assert!(matches!(last.unwrap().status, TurnStatus::Stopped));
    let again = core.chats().retry_last(chat.id.clone()).await.unwrap();
    while again.next().await.is_some() {}
    assert!(
        matches!(core.chats().retry_last(chat.id.clone()).await, Err(CoreError::Failure { info }) if info.code == ErrorCode::NotAllowed)
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn import_dedupe_and_library_embedding() {
    let core = open("/tmp/mk-smoke-empty", "empty").await;
    assert_eq!(
        core.documents()
            .list_documents(q(), page(10))
            .await
            .unwrap()
            .items
            .len(),
        0
    );
    core.jobs().enter_foreground().await.unwrap();

    let pdf = |name: &str, body: &str| -> Arc<MemFile> {
        Arc::new(MemFile {
            name: name.into(),
            data: Mutex::new(format!("%PDF-1.4 {body}").into_bytes()),
            closed: Mutex::new(0),
        })
    };
    let (a, a2, bad) = (
        pdf("甲.pdf", "A"),
        pdf("甲副本.pdf", "A"),
        Arc::new(MemFile {
            name: "x.txt".into(),
            data: Mutex::new(b"hello".to_vec()),
            closed: Mutex::new(0),
        }),
    );
    let job = core
        .documents()
        .import_files(
            vec![a.clone(), a2.clone(), bad.clone()],
            "group-default".into(),
        )
        .await
        .unwrap();
    let info = wait_job(&core, &job).await;
    assert!(matches!(info.state, JobState::Completed));
    let JobResult::Import { items } = core.jobs().job_result(job).await.unwrap() else {
        panic!()
    };
    assert!(matches!(items[0].outcome, ImportOutcome::Imported { .. }));
    assert!(
        matches!(items[1].outcome, ImportOutcome::Skipped { .. }),
        "重复内容应跳过"
    );
    assert!(
        matches!(&items[2].outcome, ImportOutcome::Failed { error } if error.code == ErrorCode::NotPdf)
    );
    for f in [&a, &a2, &bad] {
        assert_eq!(*f.closed.lock().unwrap(), 1, "每个 FileSource 恰好关闭一次");
    }

    let docs = core
        .documents()
        .list_documents(q(), page(10))
        .await
        .unwrap()
        .items;
    assert_eq!(docs.len(), 1);
    assert_eq!(docs[0].name, "甲");
    let path = core
        .documents()
        .pdf_file_path(docs[0].id.clone())
        .await
        .unwrap();
    assert!(std::fs::read(path).unwrap().starts_with(b"%PDF-"));

    // 建库：模型没下载，先创建下载任务，再向量化
    let ch = core
        .libraries()
        .create_library(
            "库".into(),
            vec![MemberSelection::Document {
                id: docs[0].id.clone(),
            }],
        )
        .await
        .unwrap();
    let (dl, emb) = (
        ch.download_job.expect("download"),
        ch.embed_job.expect("embed"),
    );
    assert!(matches!(
        wait_job(&core, &dl).await.state,
        JobState::Completed
    ));
    assert!(matches!(
        wait_job(&core, &emb).await.state,
        JobState::Completed
    ));
    assert!(matches!(
        core.documents()
            .get_document(docs[0].id.clone())
            .await
            .unwrap()
            .embedding,
        EmbeddingState::Embedded
    ));
    assert!(
        matches!(core.libraries().create_library("库".into(), vec![MemberSelection::Group { id: "group-default".into() }]).await, Err(CoreError::Failure { info }) if info.code == ErrorCode::NameConflict)
    );

    // 同一个 data_dir 不能被两个 Core 同时打开
    let second = open_core(
        CoreConfig {
            data_dir: "/tmp/mk-smoke-empty/data".into(),
            cache_dir: "/tmp/mk-smoke-empty/cache".into(),
            device: DeviceProfile {
                max_threads: 4,
                memory_budget_mb: 512,
                embed_batch_size: 16,
            },
            fake: None,
        },
        Arc::new(Secrets(Mutex::new(vec![]))),
        Arc::new(Sched),
        Arc::new(Resolver),
    )
    .await;
    assert!(
        matches!(second, Err(CoreError::Failure { info }) if info.code == ErrorCode::StorageLocked)
    );

    // 删除文档后，向量库成员同步减少
    core.documents()
        .delete_documents(vec![docs[0].id.clone()])
        .await
        .unwrap();
    let libs = core.libraries().list_libraries().await.unwrap();
    assert!(matches!(libs[0].status, LibraryStatus::Empty));
}

#[tokio::test(flavor = "multi_thread")]
async fn model_switch_with_preemption() {
    let core = open("/tmp/mk-smoke-switch", "default").await;
    core.jobs().enter_foreground().await.unwrap();
    let est = core
        .embedding_models()
        .estimate_switch("multilingual-e5-small".into())
        .await
        .unwrap();
    assert!(est.download_bytes > 0 && est.docs_to_embed > 0);
    let job = core
        .embedding_models()
        .switch_model("multilingual-e5-small".into())
        .await
        .unwrap();
    assert!(
        matches!(core.embedding_models().switch_model("multilingual-e5-small".into()).await, Err(CoreError::Failure { info }) if info.code == ErrorCode::JobConflict)
    );
    assert!(matches!(
        wait_job(&core, &job).await.state,
        JobState::Completed
    ));
    assert_eq!(
        core.embedding_models().current_model().await.unwrap().id,
        "multilingual-e5-small"
    );
    assert!(
        matches!(core.embedding_models().switch_model("multilingual-e5-small".into()).await, Err(CoreError::Failure { info }) if info.code == ErrorCode::InvalidArgument)
    );
}

fn assert_error<T>(result: CoreResult<T>, code: ErrorCode) {
    match result {
        Err(CoreError::Failure { info }) => assert_eq!(info.code, code),
        Ok(_) => panic!("expected {code:?}"),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn pagination_rejects_malformed_cursor_without_overflow() {
    let core = open("/tmp/mk-a2-pagination", "default").await;
    for cursor in [
        "oops".to_string(),
        "-1".into(),
        "18446744073709551616".into(),
    ] {
        assert_error(
            core.documents()
                .list_documents(
                    q(),
                    PageRequest {
                        cursor: Some(cursor.clone()),
                        limit: 20,
                    },
                )
                .await,
            ErrorCode::InvalidArgument,
        );
        assert_error(
            core.history()
                .list_history(PageRequest {
                    cursor: Some(cursor),
                    limit: 20,
                })
                .await,
            ErrorCode::InvalidArgument,
        );
    }
    for limit in [0, 201] {
        assert_error(
            core.documents().list_documents(q(), page(limit)).await,
            ErrorCode::InvalidArgument,
        );
        assert_error(
            core.history().list_history(page(limit)).await,
            ErrorCode::InvalidArgument,
        );
    }
    for limit in [1, 200] {
        assert!(!core
            .documents()
            .list_documents(q(), page(limit))
            .await
            .unwrap()
            .items
            .is_empty());
        assert!(!core
            .history()
            .list_history(page(limit))
            .await
            .unwrap()
            .items
            .is_empty());
    }
    let page = PageRequest {
        cursor: Some(usize::MAX.to_string()),
        limit: 200,
    };
    let docs = core
        .documents()
        .list_documents(q(), page.clone())
        .await
        .unwrap();
    assert!(docs.items.is_empty());
    assert!(docs.next_cursor.is_none());
    let history = core.history().list_history(page).await.unwrap();
    assert!(history.items.is_empty());
    assert!(history.next_cursor.is_none());
}

#[tokio::test(flavor = "multi_thread")]
async fn provider_inputs_are_validated_on_create_and_update() {
    let core = open("/tmp/mk-a2-provider-input", "empty").await;
    let input = |name: &str, base_url: &str| CustomProviderInput {
        name: name.into(),
        api_format: ApiFormat::OpenAi,
        base_url: base_url.into(),
    };
    let provider = core
        .providers()
        .create_custom_provider(input("  自定义  ", "https://example.com/v1"))
        .await
        .unwrap();
    assert_eq!(provider.name, "自定义");
    assert_error(
        core.providers()
            .update_custom_provider(provider.id.clone(), input("  ", "https://example.com"))
            .await,
        ErrorCode::InvalidArgument,
    );
    for url in [
        "https:// ",
        "https:///v1",
        "https://:443",
        "https://example.com:bad",
        "http://10.evil.example",
        "http://192.168.evil.example",
        "http://10.999.0.1",
        "http://example.com",
        r"http://example.com\@127.0.0.1",
        r"http://example.com\@localhost",
    ] {
        assert_error(
            core.providers()
                .create_custom_provider(input("测试", url))
                .await,
            ErrorCode::InvalidArgument,
        );
        assert_error(
            core.providers()
                .update_custom_provider(provider.id.clone(), input("测试", url))
                .await,
            ErrorCode::InvalidArgument,
        );
        assert_error(
            core.providers()
                .test_connection(ConnectionTest {
                    api_format: ApiFormat::OpenAi,
                    base_url: url.into(),
                    api_key: Some("key".into()),
                    provider_id: None,
                    model_name: "model".into(),
                })
                .await,
            ErrorCode::InvalidArgument,
        );
    }
    for url in [
        "https://example.com/v1",
        "https://[::1]:8443/v1",
        "http://localhost:8000/v1",
        "http://127.0.0.1",
        "http://10.0.0.1",
        "http://192.168.0.1",
        "http://172.16.0.1",
        "http://172.31.255.255",
    ] {
        core.providers()
            .update_custom_provider(provider.id.clone(), input("测试", url))
            .await
            .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deletion_failure_keeps_document_and_membership_for_retry() {
    let core = open("/tmp/mk-a2-delete", "empty").await;
    core.jobs().enter_foreground().await.unwrap();
    let file = Arc::new(MemFile {
        name: "test.pdf".into(),
        data: Mutex::new(b"%PDF-1.4 delete".to_vec()),
        closed: Mutex::new(0),
    });
    let job = core
        .documents()
        .import_files(vec![file], "group-default".into())
        .await
        .unwrap();
    wait_job(&core, &job).await;
    let doc = core
        .documents()
        .list_documents(q(), page(10))
        .await
        .unwrap()
        .items
        .remove(0);
    let library = core
        .libraries()
        .create_library(
            "库".into(),
            vec![MemberSelection::Document { id: doc.id.clone() }],
        )
        .await
        .unwrap();
    let path = core
        .documents()
        .pdf_file_path(doc.id.clone())
        .await
        .unwrap();
    std::fs::remove_file(&path).unwrap();
    std::fs::create_dir(&path).unwrap();
    assert_error(
        core.documents()
            .delete_documents(vec![doc.id.clone()])
            .await,
        ErrorCode::Internal,
    );
    assert_eq!(
        core.documents()
            .get_document(doc.id.clone())
            .await
            .unwrap()
            .id,
        doc.id
    );
    assert_eq!(
        core.libraries()
            .get_library(library.library.id.clone())
            .await
            .unwrap()
            .members
            .len(),
        1
    );
    std::fs::remove_dir(&path).unwrap();
    std::fs::write(&path, b"%PDF-1.4 delete").unwrap();
    core.documents()
        .delete_documents(vec![doc.id.clone()])
        .await
        .unwrap();
    assert!(!std::path::Path::new(&path).exists());
    assert_error(
        core.documents().get_document(doc.id).await,
        ErrorCode::NotFound,
    );
    assert!(core
        .libraries()
        .get_library(library.library.id)
        .await
        .unwrap()
        .members
        .is_empty());
}

struct FailingSecrets {
    fail_list: bool,
    orphan: bool,
}
impl SecretStore for FailingSecrets {
    fn get(&self, _: String) -> Result<Option<String>, AdapterError> {
        Ok(None)
    }
    fn set(&self, _: String, _: String) -> Result<(), AdapterError> {
        Ok(())
    }
    fn delete(&self, _: String) -> Result<(), AdapterError> {
        Err(AdapterError::Unavailable)
    }
    fn list_keys(&self) -> Result<Vec<String>, AdapterError> {
        if self.fail_list {
            Err(AdapterError::Unavailable)
        } else if self.orphan {
            Ok(vec!["mk.provider.orphan".into()])
        } else {
            Ok(vec![])
        }
    }
}

fn config(dir: &str) -> CoreConfig {
    CoreConfig {
        data_dir: format!("{dir}/data"),
        cache_dir: format!("{dir}/cache"),
        device: DeviceProfile {
            max_threads: 4,
            memory_budget_mb: 512,
            embed_batch_size: 16,
        },
        fake: Some(FakeOptions {
            scenario: "empty".into(),
            speed: 50.0,
            persist: false,
        }),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn opening_propagates_secret_failures_and_releases_directory_lock() {
    for (dir, fail_list, orphan) in [
        ("/tmp/mk-a2-secret-list", true, false),
        ("/tmp/mk-a2-secret-orphan", false, true),
    ] {
        assert_error(
            open_core(
                config(dir),
                Arc::new(FailingSecrets { fail_list, orphan }),
                Arc::new(Sched),
                Arc::new(Resolver),
            )
            .await,
            ErrorCode::SecretUnavailable,
        );
        open_core(
            config(dir),
            Arc::new(Secrets(Mutex::new(vec![]))),
            Arc::new(Sched),
            Arc::new(Resolver),
        )
        .await
        .unwrap();
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn deleting_provider_propagates_secret_failure_and_keeps_provider() {
    let core = open_core(
        config("/tmp/mk-a2-secret-delete"),
        Arc::new(FailingSecrets {
            fail_list: false,
            orphan: false,
        }),
        Arc::new(Sched),
        Arc::new(Resolver),
    )
    .await
    .unwrap();
    let provider = core
        .providers()
        .create_custom_provider(CustomProviderInput {
            name: "test".into(),
            api_format: ApiFormat::OpenAi,
            base_url: "https://example.com".into(),
        })
        .await
        .unwrap();
    assert_error(
        core.providers()
            .delete_custom_provider(provider.id.clone())
            .await,
        ErrorCode::SecretUnavailable,
    );
    assert!(core
        .providers()
        .list_providers()
        .await
        .unwrap()
        .iter()
        .any(|p| p.id == provider.id));
}

#[tokio::test(flavor = "multi_thread")]
async fn names_and_search_limits_keep_their_contract_boundaries() {
    let core = open("/tmp/mk-a2-name-limits", "default").await;
    let doc = core
        .documents()
        .list_documents(q(), page(1))
        .await
        .unwrap()
        .items
        .remove(0);
    let name = "字".repeat(200);
    assert_eq!(
        core.documents()
            .rename_document(doc.id.clone(), format!("  {name}  "))
            .await
            .unwrap()
            .name,
        name
    );
    for name in [" ".to_string(), "字".repeat(201)] {
        assert_error(
            core.documents().rename_document(doc.id.clone(), name).await,
            ErrorCode::InvalidArgument,
        );
    }
    for name in [" ", "\t"] {
        assert_error(
            core.groups().create_group(name.into()).await,
            ErrorCode::InvalidArgument,
        );
        assert_error(
            core.libraries()
                .create_library(
                    name.into(),
                    vec![MemberSelection::Document { id: doc.id.clone() }],
                )
                .await,
            ErrorCode::InvalidArgument,
        );
    }
    let library = core.libraries().list_libraries().await.unwrap().remove(0);
    for limit in [0, 101] {
        assert_error(
            core.search()
                .search(library.id.clone(), "检索".into(), limit)
                .await,
            ErrorCode::InvalidArgument,
        );
    }
    for limit in [1, 100] {
        assert!(
            core.search()
                .search(library.id.clone(), "检索".into(), limit)
                .await
                .unwrap()
                .hits
                .len()
                <= limit as usize
        );
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn failed_retry_keeps_the_previous_turn() {
    let core = open("/tmp/mk-a2-failed-retry", "default").await;
    let library = core.libraries().list_libraries().await.unwrap().remove(0);
    let chat = core.chats().create_chat(library.id, None).await.unwrap();
    let stream = core
        .chats()
        .ask(chat.id.clone(), "保留已停止回答".into())
        .await
        .unwrap();
    stream.cancel();
    while stream.next().await.is_some() {}
    let before = core.chats().get_chat(chat.id.clone()).await.unwrap();
    assert_eq!(before.turns.len(), 1);
    assert!(matches!(before.turns[0].status, TurnStatus::Stopped));
    let provider = before.turns[0].model.provider_id.clone();
    core.providers().clear_api_key(provider).await.unwrap();
    assert_error(
        core.chats().retry_last(chat.id.clone()).await,
        ErrorCode::ApiKeyMissing,
    );
    let after = core.chats().get_chat(chat.id).await.unwrap();
    assert_eq!(after.turns.len(), 1);
    assert_eq!(after.turns[0].id, before.turns[0].id);
    assert_eq!(after.turns[0].answer, before.turns[0].answer);
}

#[tokio::test(flavor = "multi_thread")]
async fn model_names_are_validated_and_defaults_remain_explicit() {
    let core = open("/tmp/mk-a2-model-name", "empty").await;
    let provider = core.providers().list_providers().await.unwrap().remove(0);
    let input = |name: &str| ChatModelInput {
        name: name.into(),
        context_window: None,
        max_output: None,
    };
    let model = core
        .providers()
        .add_model(provider.id.clone(), input("  custom  "))
        .await
        .unwrap();
    assert_eq!(model.name, "custom");
    assert_eq!((model.context_window, model.max_output), (8192, 2048));
    assert_error(
        core.providers()
            .update_model(provider.id.clone(), model.id.clone(), input("  "))
            .await,
        ErrorCode::InvalidArgument,
    );
    let provider = core
        .providers()
        .list_providers()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.id == provider.id)
        .unwrap();
    assert_eq!(
        provider
            .models
            .iter()
            .find(|m| m.id == model.id)
            .unwrap()
            .name,
        "custom"
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn invalid_model_budgets_are_rejected_at_the_boundary() {
    let core = open("/tmp/mk-a2-model-budgets", "empty").await;
    let provider = core.providers().list_providers().await.unwrap().remove(0);
    let model = provider.models[0].id.clone();
    for (context_window, max_output) in [
        (Some(0), None),
        (Some(-1), None),
        (None, Some(0)),
        (None, Some(i32::MIN)),
    ] {
        let input = || ChatModelInput {
            name: "model".into(),
            context_window,
            max_output,
        };
        assert_error(
            core.providers()
                .add_model(provider.id.clone(), input())
                .await,
            ErrorCode::InvalidArgument,
        );
        assert_error(
            core.providers()
                .update_model(provider.id.clone(), model.clone(), input())
                .await,
            ErrorCode::InvalidArgument,
        );
    }
}

struct BlockedFile {
    entered: std::sync::mpsc::SyncSender<()>,
    gate: Arc<(Mutex<bool>, std::sync::Condvar)>,
    data: Mutex<Vec<u8>>,
}
impl FileSource for BlockedFile {
    fn name(&self) -> String {
        "blocked.pdf".into()
    }
    fn size(&self) -> Option<i64> {
        None
    }
    fn read(&self, _: i32) -> Result<Vec<u8>, AdapterError> {
        let mut data = self.data.lock().unwrap();
        if data.is_empty() {
            return Ok(vec![]);
        }
        self.entered.send(()).unwrap();
        let (lock, wake) = &*self.gate;
        let _released = wake
            .wait_while(lock.lock().unwrap(), |ready| !*ready)
            .unwrap();
        Ok(std::mem::take(&mut *data))
    }
    fn persistent_token(&self) -> Option<String> {
        None
    }
    fn close(&self) {}
}

#[tokio::test(flavor = "multi_thread")]
async fn cancelled_import_does_not_fabricate_an_empty_report() {
    let core = open("/tmp/mk-a2-cancelled-import", "empty").await;
    core.jobs().enter_foreground().await.unwrap();
    let (entered, reading) = std::sync::mpsc::sync_channel(1);
    let gate = Arc::new((Mutex::new(false), std::sync::Condvar::new()));
    let file = Arc::new(BlockedFile {
        entered,
        gate: gate.clone(),
        data: Mutex::new(b"%PDF-1.4 blocked".to_vec()),
    });
    let job = core
        .documents()
        .import_files(vec![file], "group-default".into())
        .await
        .unwrap();
    reading.recv_timeout(Duration::from_secs(2)).unwrap();
    core.jobs().cancel_job(job.clone()).await.unwrap();
    let pending = core.jobs().job_result(job.clone()).await;
    *gate.0.lock().unwrap() = true;
    gate.1.notify_one();
    assert_error(pending, ErrorCode::JobNotFinished);
    tokio::time::timeout(Duration::from_secs(2), async {
        loop {
            match core.jobs().job_result(job.clone()).await {
                Ok(JobResult::Import { items }) => {
                    assert_eq!(items.len(), 1);
                    break;
                }
                Err(CoreError::Failure { info }) if info.code == ErrorCode::JobNotFinished => {
                    tokio::time::sleep(Duration::from_millis(10)).await
                }
                other => panic!("unexpected import result: {other:?}"),
            }
        }
    })
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn opening_rejects_invalid_fake_speeds() {
    let dir = "/tmp/mk-a2-speed";
    for speed in [0.0, -1.0, f32::NAN, f32::INFINITY, f32::MIN_POSITIVE] {
        let mut input = config(dir);
        input.fake.as_mut().unwrap().speed = speed;
        assert_error(
            open_core(
                input,
                Arc::new(Secrets(Mutex::new(vec![]))),
                Arc::new(Sched),
                Arc::new(Resolver),
            )
            .await,
            ErrorCode::InvalidArgument,
        );
    }
    open_core(
        config(dir),
        Arc::new(Secrets(Mutex::new(vec![]))),
        Arc::new(Sched),
        Arc::new(Resolver),
    )
    .await
    .unwrap();
}

#[tokio::test(flavor = "multi_thread")]
async fn retry_counts_only_the_turns_kept_in_history() {
    let core = open("/tmp/mk-a2-retry-history", "default").await;
    let library = core.libraries().list_libraries().await.unwrap().remove(0);
    let chat = core.chats().create_chat(library.id, None).await.unwrap();
    for _ in 0..9 {
        let stream = core
            .chats()
            .ask(chat.id.clone(), "history".into())
            .await
            .unwrap();
        stream.cancel();
        while stream.next().await.is_some() {}
    }
    let stream = core.chats().retry_last(chat.id).await.unwrap();
    stream.cancel();
    while let Some(event) = stream.next().await {
        assert!(!matches!(event, AnswerEvent::HistoryTrimmed { .. }));
    }
}
