#[path = "support/adapters.rs"]
mod adapters;
#[path = "support/resolver.rs"]
mod resolver;

use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

use adapters::{Sched, Secrets};
use mkcore::*;
use resolver::Resolver;

const SNAPSHOT: &str = "fake-state.json";

struct TestDir(PathBuf);

impl TestDir {
    fn new(name: &str) -> Self {
        let dir = Self(PathBuf::from(format!("target/persist-{name}")));
        match std::fs::remove_dir_all(&dir.0) {
            Ok(()) => {}
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => {}
            Err(error) => panic!("remove prior test directory: {error}"),
        }
        dir
    }

    fn snapshot(&self) -> PathBuf {
        self.0.join("data").join(SNAPSHOT)
    }
}

impl Drop for TestDir {
    fn drop(&mut self) {
        std::fs::remove_dir_all(&self.0).expect("remove persistence test directory");
    }
}

async fn open(
    dir: &Path,
    scenario: &str,
    persist: bool,
    secrets: Arc<Secrets>,
) -> CoreResult<Arc<Core>> {
    open_core(
        CoreConfig {
            data_dir: dir.join("data").to_str().unwrap().into(),
            cache_dir: dir.join("cache").to_str().unwrap().into(),
            device: DeviceProfile {
                max_threads: 4,
                memory_budget_mb: 512,
                embed_batch_size: 16,
            },
            fake: Some(FakeOptions {
                scenario: scenario.into(),
                speed: 10.0,
                persist,
            }),
        },
        secrets,
        Arc::new(Sched),
        Arc::new(Resolver),
    )
    .await
}

#[tokio::test]
async fn reopening_restores_groups_and_provider_configuration_without_storing_keys() {
    let dir = TestDir::new("reopen");
    let secrets = Arc::new(Secrets(Mutex::new(vec![])));
    let core = open(&dir.0, "empty", true, secrets.clone()).await.unwrap();
    let group = core
        .groups()
        .create_group("保存的分组".into())
        .await
        .unwrap();
    let provider = core
        .providers()
        .create_custom_provider(CustomProviderInput {
            name: "持久化的厂商".into(),
            api_format: ApiFormat::OpenAi,
            base_url: "https://example.com/v1".into(),
        })
        .await
        .unwrap();
    let key = "secret-only-in-platform-store";
    core.providers()
        .set_api_key(provider.id.clone(), key.into())
        .await
        .unwrap();
    core.providers().acknowledge_privacy_notice().await.unwrap();
    drop(core);

    let core = open(&dir.0, "empty", true, secrets.clone()).await.unwrap();
    assert!(core
        .groups()
        .list_groups()
        .await
        .unwrap()
        .iter()
        .any(|g| g.id == group.id && g.name == "保存的分组"));
    let restored = core
        .providers()
        .list_providers()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.id == provider.id)
        .expect("saved custom provider");
    assert_eq!(restored.base_url, "https://example.com/v1");
    assert!(restored.has_api_key);
    assert_eq!(
        secrets.get(format!("mk.provider.{}", provider.id)).unwrap(),
        Some(key.into())
    );
    assert!(core
        .providers()
        .privacy_notice_acknowledged()
        .await
        .unwrap());
    assert!(!std::fs::read_to_string(dir.snapshot())
        .unwrap()
        .contains(key));

    drop(core);
    secrets
        .delete(format!("mk.provider.{}", provider.id))
        .unwrap();
    let core = open(&dir.0, "empty", true, secrets).await.unwrap();
    let restored = core
        .providers()
        .list_providers()
        .await
        .unwrap()
        .into_iter()
        .find(|p| p.id == provider.id)
        .expect("saved custom provider");
    assert!(!restored.has_api_key);
    let next_group = core
        .groups()
        .create_group("重启后的分组".into())
        .await
        .unwrap();
    assert_ne!(next_group.id, group.id);
}

#[tokio::test]
async fn embedding_resumes_at_saved_chunk_after_reopen() {
    let dir = TestDir::new("embed");
    let secrets = Arc::new(Secrets(Mutex::new(vec![])));
    let core = open(&dir.0, "default", true, secrets.clone())
        .await
        .unwrap();
    let jobs = core.jobs();
    let job = jobs
        .list_jobs()
        .await
        .unwrap()
        .into_iter()
        .find(|j| j.kind == JobKind::Embed)
        .expect("fixture embed job");
    let stream = jobs.watch_job(job.id.clone());
    jobs.enter_foreground().await.unwrap();
    tokio::time::timeout(std::time::Duration::from_secs(3), async {
        while let Some(event) = stream.next().await {
            if matches!(event, JobEvent::ProgressChanged { progress } if progress.done > 0) {
                return;
            }
        }
        panic!("embedding stream closed before progress");
    })
    .await
    .unwrap();
    jobs.enter_background().await.unwrap();
    let saved = jobs.get_job(job.id.clone()).await.unwrap().progress;
    assert!(saved.done > 0 && saved.done < saved.total);
    drop(stream);
    drop(jobs);
    drop(core);

    let reopened = open(&dir.0, "default", true, secrets).await.unwrap();
    let jobs = reopened.jobs();
    let restored = jobs.get_job(job.id.clone()).await.unwrap();
    assert_eq!(
        restored.state,
        JobState::Paused {
            reason: PauseReason::Background,
        }
    );
    assert_eq!(restored.progress.done, saved.done);
    assert_eq!(restored.progress.total, saved.total);
    let stream = jobs.watch_job(job.id.clone());
    jobs.enter_foreground().await.unwrap();
    // 每个分块都同步保存快照，CI 上的磁盘耗时不是恢复契约的性能指标。
    let completion = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while let Some(event) = stream.next().await {
            if matches!(
                event,
                JobEvent::StateChanged {
                    state: JobState::Completed
                }
            ) {
                return;
            }
        }
        panic!("embedding stream closed before completion");
    })
    .await;
    if completion.is_err() {
        let pending = jobs.get_job(job.id.clone()).await.unwrap();
        panic!("embedding did not finish after reopening: {pending:?}");
    }
    let finished = jobs.get_job(job.id).await.unwrap();
    assert_eq!(finished.progress.done, saved.total);
}

#[tokio::test]
async fn opening_rejects_corrupted_and_unknown_snapshot_versions() {
    let dir = TestDir::new("corrupt");
    let secrets = Arc::new(Secrets(Mutex::new(vec![])));
    std::fs::create_dir_all(dir.0.join("data")).unwrap();
    let snapshot = dir.snapshot();
    std::fs::write(&snapshot, "{").unwrap();
    assert!(matches!(
        open(&dir.0, "empty", true, secrets.clone()).await,
        Err(CoreError::Failure { info }) if info.code == ErrorCode::StorageCorrupted
    ));
    assert_eq!(std::fs::read_to_string(&snapshot).unwrap(), "{");
    std::fs::remove_file(&snapshot).unwrap();
    drop(open(&dir.0, "empty", true, secrets.clone()).await.unwrap());

    let mut contents: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    contents["version"] = serde_json::json!(2);
    std::fs::write(&snapshot, serde_json::to_vec(&contents).unwrap()).unwrap();
    assert!(matches!(
        open(&dir.0, "empty", true, secrets).await,
        Err(CoreError::Failure { info }) if info.code == ErrorCode::StorageCorrupted
    ));
}

#[tokio::test]
async fn disabled_persistence_leaves_mutations_in_memory() {
    let dir = TestDir::new("disabled");
    let secrets = Arc::new(Secrets(Mutex::new(vec![])));
    let core = open(&dir.0, "empty", false, secrets.clone()).await.unwrap();
    core.groups()
        .create_group("仅在内存中".into())
        .await
        .unwrap();
    drop(core);
    assert!(!dir.snapshot().exists());
    let reopened = open(&dir.0, "empty", false, secrets).await.unwrap();
    assert_eq!(reopened.groups().list_groups().await.unwrap().len(), 1);
}

#[tokio::test]
async fn failed_checkpoint_keeps_the_last_saved_state() {
    let dir = TestDir::new("write-failure");
    let secrets = Arc::new(Secrets(Mutex::new(vec![])));
    let core = open(&dir.0, "empty", true, secrets.clone()).await.unwrap();
    core.groups()
        .create_group("上次保存成功".into())
        .await
        .unwrap();
    let saved = std::fs::read(dir.snapshot()).unwrap();
    let temporary = dir.0.join("data/fake-state.tmp");
    std::fs::create_dir(&temporary).unwrap();
    assert!(matches!(
        core.groups().create_group("写入失败".into()).await,
        Err(CoreError::Failure { info }) if info.code == ErrorCode::StorageFull
    ));
    assert_eq!(core.groups().list_groups().await.unwrap().len(), 2);
    assert_eq!(std::fs::read(dir.snapshot()).unwrap(), saved);

    std::fs::remove_dir(temporary).unwrap();
    core.groups()
        .create_group("修复后保存".into())
        .await
        .unwrap();
    drop(core);
    let reopened = open(&dir.0, "empty", true, secrets).await.unwrap();
    let groups = reopened.groups().list_groups().await.unwrap();
    assert_eq!(groups.len(), 3);
    assert!(groups.iter().all(|g| g.name != "写入失败"));
}

#[tokio::test]
async fn reopening_marks_an_active_answer_interrupted_and_keeps_its_text() {
    let dir = TestDir::new("answer");
    let secrets = Arc::new(Secrets(Mutex::new(vec![])));
    let core = open(&dir.0, "default", true, secrets.clone())
        .await
        .unwrap();
    let chat_id = "chat-0";
    let seeded = core.chats().get_chat(chat_id.into()).await.unwrap();
    let citations = serde_json::to_value(&seeded.turns[0].citations).unwrap();
    assert_eq!(citations.as_array().unwrap().len(), 1);
    assert_eq!(citations[0]["index"], 1);
    assert!(citations[0]["source"].is_object());
    drop(core);

    // Model an interruption between saved answer deltas without racing the writer.
    let snapshot = dir.snapshot();
    let mut contents: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    let chat = &mut contents["state"]["chats"][0];
    assert_eq!(chat["id"], chat_id);
    let turn = &mut chat["turns"][0];
    let partial = "📚 参考[1]，未完成";
    turn["answer"] = serde_json::json!(partial);
    turn["citation_spans"] = serde_json::json!([]);
    turn["status"] = serde_json::json!("InProgress");
    std::fs::write(snapshot, serde_json::to_vec(&contents).unwrap()).unwrap();

    let reopened = open(&dir.0, "default", true, secrets).await.unwrap();
    let detail = reopened.chats().get_chat(chat_id.into()).await.unwrap();
    assert_eq!(detail.turns.len(), 1);
    let turn = &detail.turns[0];
    assert_eq!(turn.answer, partial);
    assert_eq!(serde_json::to_value(&turn.citations).unwrap(), citations);
    assert_eq!(
        serde_json::to_value(&turn.citation_spans).unwrap(),
        serde_json::json!([{"index": 1, "range": {"start": 5, "end": 8}}])
    );

    assert!(matches!(
        &turn.status,
        TurnStatus::Failed { error }
            if error.code == ErrorCode::NetworkInterrupted && error.retryable
    ));
    assert!(reopened
        .chats()
        .watch_active_turn(chat_id.into())
        .await
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn opening_rejects_snapshot_paths_outside_the_data_directory() {
    let dir = TestDir::new("path");
    let secrets = Arc::new(Secrets(Mutex::new(vec![])));
    drop(
        open(&dir.0, "default", true, secrets.clone())
            .await
            .unwrap(),
    );
    let snapshot = dir.snapshot();
    let saved = std::fs::read(&snapshot).unwrap();
    for (pointer, invalid) in [
        ("/state/docs/0/path", "files/../../outside.pdf"),
        ("/state/jobs/0/info/id", "../outside"),
    ] {
        let mut contents: serde_json::Value = serde_json::from_slice(&saved).unwrap();
        *contents.pointer_mut(pointer).unwrap() = serde_json::json!(invalid);
        std::fs::write(&snapshot, serde_json::to_vec(&contents).unwrap()).unwrap();
        assert!(matches!(
            open(&dir.0, "default", true, secrets.clone()).await,
            Err(CoreError::Failure { info }) if info.code == ErrorCode::StorageCorrupted
        ));
    }
}

#[tokio::test]
async fn reopening_recovers_staged_pdf_deletions_using_the_snapshot() {
    let dir = TestDir::new("staged-deletion");
    let secrets = Arc::new(Secrets(Mutex::new(vec![])));
    drop(
        open(&dir.0, "default", true, secrets.clone())
            .await
            .unwrap(),
    );
    let snapshot = dir.snapshot();
    let mut contents: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    contents["state"]["docs"][0]["path"] = serde_json::json!("files/doc-0.pdf");
    std::fs::write(&snapshot, serde_json::to_vec(&contents).unwrap()).unwrap();

    let files = dir.0.join("data/files");
    let referenced = files.join("doc-0.pdf.deleting");
    let orphaned = files.join("doc-9999.pdf.deleting");
    std::fs::write(&referenced, b"PDF for a document in the saved snapshot").unwrap();
    std::fs::write(&orphaned, b"PDF for a deleted document").unwrap();

    let core = open(&dir.0, "default", true, secrets).await.unwrap();
    let pdf = core
        .documents()
        .pdf_file_path("doc-0".into())
        .await
        .unwrap();
    assert_eq!(
        std::fs::read(pdf).unwrap(),
        b"PDF for a document in the saved snapshot"
    );
    assert!(!referenced.exists());
    assert!(!orphaned.exists());
}

#[tokio::test]
async fn opening_rejects_an_import_progress_checkpoint_with_missing_sources() {
    let dir = TestDir::new("import-progress");
    let secrets = Arc::new(Secrets(Mutex::new(vec![])));
    drop(
        open(&dir.0, "default", true, secrets.clone())
            .await
            .unwrap(),
    );
    let snapshot = dir.snapshot();
    let mut contents: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    let job = &mut contents["state"]["jobs"][0];
    job["info"]["kind"] = serde_json::json!({"Import": {"group_id": "group-default"}});
    job["info"]["progress"]["unit"] = serde_json::json!("Files");
    job["info"]["progress"]["done"] = serde_json::json!(1);
    job["info"]["progress"]["total"] = serde_json::json!(1);
    job["embed_queue"] = serde_json::json!([]);
    job["import"] = serde_json::json!({
        "source": {"Files": []},
        "items": [{"relative_path": "missing.pdf", "outcome": "Interrupted"}],
        "cancel_requested": true
    });
    std::fs::write(&snapshot, serde_json::to_vec(&contents).unwrap()).unwrap();

    assert!(matches!(
        open(&dir.0, "default", true, secrets).await,
        Err(CoreError::Failure { info }) if info.code == ErrorCode::StorageCorrupted
    ));
}
