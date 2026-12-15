#[path = "support/adapters.rs"]
mod adapters;
#[path = "support/chat.rs"]
mod chat;
#[path = "support/resolver.rs"]
mod resolver;

use std::path::{Path, PathBuf};
use std::sync::Arc;

use adapters::Sched;
use mk_ports::status;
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

async fn open(dir: &Path, scenario: &str, persist: bool) -> CoreResult<Arc<Core>> {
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
        Arc::new(Sched),
        Arc::new(Resolver),
    )
    .await
}

#[tokio::test]
async fn reopening_restores_groups_and_consent_without_persisting_credentials() {
    let dir = TestDir::new("reopen");
    let core = open(&dir.0, "default", true).await.unwrap();
    let group = core
        .groups()
        .create_group("保存的分组".into())
        .await
        .unwrap();
    let chats = core.chats();
    chats.acknowledge_privacy_notice().await.unwrap();
    let cfg = chat::chat_config();
    let id = chats
        .create_chat("lib-1".into(), cfg.model_ref.clone())
        .await
        .unwrap()
        .id;
    let stream = chats
        .ask(
            id.clone(),
            "sample".into(),
            cfg,
            "synthetic-credential".into(),
        )
        .await
        .unwrap();
    while stream.next().await.is_some() {}
    drop(stream);
    drop(chats);
    drop(core);
    let saved = std::fs::read_to_string(dir.snapshot()).unwrap();
    for forbidden in [
        "synthetic-credential",
        "example.invalid",
        "demo-chat",
        "default_model",
        "providers",
    ] {
        assert!(!saved.contains(forbidden));
    }
    assert!(!dir.0.join("data/provider-export-v1.json").exists());
    let core = open(&dir.0, "default", true).await.unwrap();
    assert!(core
        .groups()
        .list_groups()
        .await
        .unwrap()
        .iter()
        .any(|g| g.id == group.id && g.name == "保存的分组"));
    assert!(core.chats().privacy_notice_acknowledged().await.unwrap());
    let detail = core.chats().get_chat(id).await.unwrap();
    assert_eq!(detail.turns[0].model, chat::chat_config().model_ref);
    let next = core
        .groups()
        .create_group("重启后的分组".into())
        .await
        .unwrap();
    assert_ne!(next.id, group.id);
}

// Generated with the 0.2 Fake using only synthetic data.
const OLD: &[u8] = include_bytes!("support/fake-v2.json");

#[tokio::test]
async fn v2_handoff_precedes_snapshot_replacement_and_is_not_replayed() {
    let dir = TestDir::new("handoff");
    let data = dir.0.join("data");
    let export = data.join("provider-export-v1.json");
    std::fs::create_dir_all(&export).unwrap();
    std::fs::write(dir.snapshot(), OLD).unwrap();
    assert!(
        matches!(open(&dir.0,"default",true).await, Err(CoreError::Failure {status: s}) if s.code == status::STORAGE_FULL)
    );
    assert_eq!(std::fs::read(dir.snapshot()).unwrap(), OLD);
    std::fs::remove_dir(&export).unwrap();
    std::fs::create_dir(data.join("fake-state.tmp")).unwrap();
    assert!(
        matches!(open(&dir.0,"default",true).await, Err(CoreError::Failure {status: s}) if s.code == status::STORAGE_FULL)
    );
    let first = std::fs::read(&export).unwrap();
    assert_eq!(std::fs::read(dir.snapshot()).unwrap(), OLD);
    std::fs::remove_dir(data.join("fake-state.tmp")).unwrap();
    let core = open(&dir.0, "default", true).await.unwrap();
    let old: serde_json::Value = serde_json::from_slice(OLD).unwrap();
    let new: serde_json::Value =
        serde_json::from_slice(&std::fs::read(dir.snapshot()).unwrap()).unwrap();
    assert_eq!(new["version"], 3);
    assert!(new["state"].get("providers").is_none());
    assert!(new["state"].get("default_model").is_none());
    assert_eq!(new["state"]["chats"], old["state"]["chats"]);
    assert!(core.chats().privacy_notice_acknowledged().await.unwrap());
    assert_eq!(std::fs::read(&export).unwrap(), first);
    let output: serde_json::Value = serde_json::from_slice(&first).unwrap();
    assert_eq!(output["version"], 1);
    assert_eq!(output["default_model"], old["state"]["default_model"]);
    assert_eq!(output["providers"][0]["models"][0]["context_window"], 9876);
    assert_eq!(
        output["providers"].as_array().unwrap().last().unwrap()["kind"],
        "Custom"
    );
    for forbidden in [
        "fits_rag",
        "privacy_ack",
        "api_key",
        "has_key",
        "chats",
        "docs",
    ] {
        assert!(!output.to_string().contains(forbidden));
    }
    drop(core);
    std::fs::remove_file(&export).unwrap();
    drop(open(&dir.0, "empty", true).await.unwrap());
    assert!(!export.exists());
}

#[tokio::test]
async fn v2_handoff_redacts_addresses_and_rejects_incomplete_configuration() {
    let dir = TestDir::new("redact");
    let data = dir.0.join("data");
    std::fs::create_dir_all(&data).unwrap();
    let mut old: serde_json::Value = serde_json::from_slice(OLD).unwrap();
    for (provider, url) in old["state"]["providers"]
        .as_array_mut()
        .unwrap()
        .iter_mut()
        .zip([
            "https://private@host",
            "https://host?private",
            "https://host#private",
        ])
    {
        provider["base_url"] = serde_json::json!(url);
    }
    let export = data.join("provider-export-v1.json");
    for (pointer, value) in [
        ("/state/providers", serde_json::Value::Null),
        (
            "/state/providers/0/models/0/context_window",
            serde_json::json!(0),
        ),
        (
            "/state/default_model/provider_id",
            serde_json::json!("missing"),
        ),
    ] {
        let mut invalid = old.clone();
        *invalid.pointer_mut(pointer).unwrap() = value;
        let bad = serde_json::to_vec(&invalid).unwrap();
        std::fs::write(dir.snapshot(), &bad).unwrap();
        assert!(
            matches!(open(&dir.0,"default",true).await,Err(CoreError::Failure {status:s}) if s.code==status::STORAGE_CORRUPTED)
        );
        assert_eq!(std::fs::read(dir.snapshot()).unwrap(), bad);
        assert!(!export.exists());
    }
    old["state"]["default_model"] = serde_json::Value::Null;
    std::fs::write(dir.snapshot(), serde_json::to_vec(&old).unwrap()).unwrap();
    drop(open(&dir.0, "default", true).await.unwrap());
    let text = std::fs::read_to_string(export).unwrap();
    assert!(!text.contains("private"));
    let out: serde_json::Value = serde_json::from_str(&text).unwrap();
    assert!(out["default_model"].is_null());
    assert!(out["providers"]
        .as_array()
        .unwrap()
        .iter()
        .take(3)
        .all(|p| p["base_url"].is_null()));
}

#[tokio::test]
async fn embedding_resumes_at_saved_chunk_after_reopen() {
    let dir = TestDir::new("embed");
    let core = open(&dir.0, "default", true).await.unwrap();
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

    let reopened = open(&dir.0, "default", true).await.unwrap();
    let jobs = reopened.jobs();
    let restored = jobs.get_job(job.id.clone()).await.unwrap();
    assert_eq!(restored.state.status.code, status::PAUSED_BACKGROUND);
    assert_eq!(restored.progress.done, saved.done);
    assert_eq!(restored.progress.total, saved.total);
    let stream = jobs.watch_job(job.id.clone());
    jobs.enter_foreground().await.unwrap();
    // 每个分块都同步保存快照，CI 上的磁盘耗时不是恢复契约的性能指标。
    let completion = tokio::time::timeout(std::time::Duration::from_secs(15), async {
        while let Some(event) = stream.next().await {
            if matches!(
                event,
                JobEvent::StateChanged { state } if state.status.code == status::OK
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
    std::fs::create_dir_all(dir.0.join("data")).unwrap();
    let snapshot = dir.snapshot();
    std::fs::write(&snapshot, "{").unwrap();
    assert!(matches!(
        open(&dir.0, "empty", true).await,
        Err(CoreError::Failure { status: info }) if info.code == status::STORAGE_CORRUPTED
    ));
    assert_eq!(std::fs::read_to_string(&snapshot).unwrap(), "{");
    std::fs::remove_file(&snapshot).unwrap();
    drop(open(&dir.0, "empty", true).await.unwrap());

    let mut contents: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    contents["version"] = serde_json::json!(999);
    std::fs::write(&snapshot, serde_json::to_vec(&contents).unwrap()).unwrap();
    assert!(matches!(
        open(&dir.0, "empty", true).await,
        Err(CoreError::Failure { status: info }) if info.code == status::STORAGE_CORRUPTED
    ));
}

#[tokio::test]
async fn opening_rejects_a_version_one_snapshot_and_preserves_its_data() {
    let dir = TestDir::new("old-format");
    drop(open(&dir.0, "default", true).await.unwrap());
    let snapshot = dir.snapshot();
    let mut contents: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    assert_eq!(contents["version"], 3);
    contents["version"] = serde_json::json!(1);
    for entry in contents["state"]["models"].as_array_mut().unwrap() {
        let download = &mut entry[1];
        *download = match download["status"]["code"].as_u64().unwrap() {
            code if code == u64::from(status::NOT_STARTED) => serde_json::json!("NotDownloaded"),
            code if code == u64::from(status::OK) => serde_json::json!("Downloaded"),
            code => panic!("unexpected seeded download status {code}"),
        };
    }
    let state = &mut contents["state"];
    for doc in state["docs"].as_array_mut().unwrap() {
        doc["emb"] = match doc["emb"]["status"]["code"].as_u64().unwrap() as u32 {
            status::NOT_STARTED => serde_json::json!("NotEmbedded"),
            status::QUEUED => serde_json::json!("Queued"),
            status::OK => serde_json::json!("Embedded"),
            code => panic!("unexpected seeded embedding status {code}"),
        };
    }
    for job in state["jobs"].as_array_mut().unwrap() {
        job["info"]["state"] = serde_json::json!({"Paused": {"reason": "Background"}});
    }
    for chat in state["chats"].as_array_mut().unwrap() {
        for turn in chat["turns"].as_array_mut().unwrap() {
            turn["status"] = serde_json::json!("Complete");
        }
    }
    state["docs"][0]["path"] = serde_json::json!("files/doc-0.pdf");
    let old_pdf = dir.0.join("data/files/doc-0.pdf");
    let old_sample = dir.0.join("data/samples/sample.pdf");
    let pdf_bytes = b"%PDF-1.4 preserved copy";
    std::fs::write(&old_pdf, pdf_bytes).unwrap();
    std::fs::write(&old_sample, pdf_bytes).unwrap();
    let old_bytes = serde_json::to_vec(&contents).unwrap();
    std::fs::write(&snapshot, &old_bytes).unwrap();

    assert!(matches!(
        open(&dir.0, "default", true).await,
        Err(CoreError::Failure {
            status: Status {
                code: 50003,
                retryable: false
            }
        })
    ));
    assert_eq!(std::fs::read(&snapshot).unwrap(), old_bytes);
    assert_eq!(std::fs::read(old_pdf).unwrap(), pdf_bytes);
    assert_eq!(std::fs::read(old_sample).unwrap(), pdf_bytes);
}

#[tokio::test]
async fn opening_rejects_invalid_status_records_in_current_snapshots() {
    let dir = TestDir::new("status-records");
    drop(open(&dir.0, "default", true).await.unwrap());
    let snapshot = dir.snapshot();
    let pristine: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();
    for (pointer, invalid) in [
        (
            "/state/models/0/1",
            serde_json::json!({"status": {"code": 10200, "retryable": false}}),
        ),
        (
            "/state/docs/0/emb",
            serde_json::json!({"status": {"code": 20000, "retryable": false}, "done_chunks": 1}),
        ),
        (
            "/state/chats/0/turns/0/status/status",
            serde_json::json!({"code": 49999, "retryable": false}),
        ),
        (
            "/state/jobs/0/info/state/status/retryable",
            serde_json::json!(true),
        ),
    ] {
        let mut contents = pristine.clone();
        *contents.pointer_mut(pointer).unwrap() = invalid;
        let bytes = serde_json::to_vec(&contents).unwrap();
        std::fs::write(&snapshot, &bytes).unwrap();
        assert!(
            matches!(
                open(&dir.0, "default", true).await,
                Err(CoreError::Failure {
                    status: Status {
                        code: 50003,
                        retryable: false
                    }
                })
            ),
            "accepted invalid snapshot field {pointer}"
        );
        assert_eq!(std::fs::read(&snapshot).unwrap(), bytes);
    }
}

#[tokio::test]
async fn opening_validates_import_outcomes_in_checkpoints_and_results() {
    let dir = TestDir::new("import-outcomes");
    drop(open(&dir.0, "default", true).await.unwrap());
    let snapshot = dir.snapshot();
    let seed: serde_json::Value =
        serde_json::from_slice(&std::fs::read(&snapshot).unwrap()).unwrap();

    for finished in [false, true] {
        let mut contents = seed.clone();
        let job = &mut contents["state"]["jobs"][0];
        job["info"]["kind"] = serde_json::json!({"Import": {"group_id": "group-default"}});
        job["info"]["progress"] = serde_json::json!({"unit": "Files", "done": 1, "total": 1});
        job["embed_queue"] = serde_json::json!([]);
        // An earlier import can refer to a document that has since been deleted.
        let items = serde_json::json!([{"relative_path": "deleted.pdf", "outcome": {
            "status": {"code": 20000, "retryable": false}, "doc_id": "doc-9999"
        }}]);
        let path = if finished {
            job["info"]["state"]["status"]["code"] = serde_json::json!(20000);
            job["info"]["finished_at"] = job["info"]["created_at"].clone();
            job["result"] = serde_json::json!({"Import": {"items": items}});
            "/state/jobs/0/result/Import/items/0/outcome"
        } else {
            job["import"] = serde_json::json!({
                "source": {"Files": [{"name": "deleted.pdf", "token": null}]},
                "items": items,
                "cancel_requested": false
            });
            "/state/jobs/0/import/items/0/outcome"
        };
        std::fs::write(&snapshot, serde_json::to_vec(&contents).unwrap()).unwrap();
        drop(open(&dir.0, "default", true).await.unwrap());

        contents.pointer_mut(path).unwrap()["doc_id"] = serde_json::Value::Null;
        let invalid = serde_json::to_vec(&contents).unwrap();
        std::fs::write(&snapshot, &invalid).unwrap();
        assert!(
            matches!(
                open(&dir.0, "default", true).await,
                Err(CoreError::Failure {
                    status: Status {
                        code: 50003,
                        retryable: false
                    }
                })
            ),
            "accepted an imported outcome without a document ID in {path}"
        );
        assert_eq!(std::fs::read(&snapshot).unwrap(), invalid);
    }
}

#[tokio::test]
async fn disabled_persistence_leaves_mutations_in_memory() {
    let dir = TestDir::new("disabled");
    let core = open(&dir.0, "empty", false).await.unwrap();
    core.groups()
        .create_group("仅在内存中".into())
        .await
        .unwrap();
    drop(core);
    assert!(!dir.snapshot().exists());
    let reopened = open(&dir.0, "empty", false).await.unwrap();
    assert_eq!(reopened.groups().list_groups().await.unwrap().len(), 1);
}

#[tokio::test]
async fn failed_checkpoint_keeps_the_last_saved_state() {
    let dir = TestDir::new("write-failure");
    let core = open(&dir.0, "empty", true).await.unwrap();
    core.groups()
        .create_group("上次保存成功".into())
        .await
        .unwrap();
    let saved = std::fs::read(dir.snapshot()).unwrap();
    let temporary = dir.0.join("data/fake-state.tmp");
    std::fs::create_dir(&temporary).unwrap();
    assert!(matches!(
        core.groups().create_group("写入失败".into()).await,
        Err(CoreError::Failure { status: info }) if info.code == status::STORAGE_FULL
    ));
    assert_eq!(core.groups().list_groups().await.unwrap().len(), 2);
    assert_eq!(std::fs::read(dir.snapshot()).unwrap(), saved);

    std::fs::remove_dir(temporary).unwrap();
    core.groups()
        .create_group("修复后保存".into())
        .await
        .unwrap();
    drop(core);
    let reopened = open(&dir.0, "empty", true).await.unwrap();
    let groups = reopened.groups().list_groups().await.unwrap();
    assert_eq!(groups.len(), 3);
    assert!(groups.iter().all(|g| g.name != "写入失败"));
}

#[tokio::test]
async fn reopening_marks_an_active_answer_interrupted_and_keeps_its_text() {
    let dir = TestDir::new("answer");
    let core = open(&dir.0, "default", true).await.unwrap();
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
    turn["status"] = serde_json::json!({"status": {"code": 10200, "retryable": false}});
    std::fs::write(snapshot, serde_json::to_vec(&contents).unwrap()).unwrap();

    let reopened = open(&dir.0, "default", true).await.unwrap();
    let detail = reopened.chats().get_chat(chat_id.into()).await.unwrap();
    assert_eq!(detail.turns.len(), 1);
    let turn = &detail.turns[0];
    assert_eq!(turn.answer, partial);
    assert_eq!(serde_json::to_value(&turn.citations).unwrap(), citations);
    assert_eq!(
        serde_json::to_value(&turn.citation_spans).unwrap(),
        serde_json::json!([{"index": 1, "range": {"start": 5, "end": 8}}])
    );

    assert_eq!(
        turn.status.status,
        Status {
            code: 50401,
            retryable: true
        }
    );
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
    drop(open(&dir.0, "default", true).await.unwrap());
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
            open(&dir.0, "default", true).await,
            Err(CoreError::Failure { status: info }) if info.code == status::STORAGE_CORRUPTED
        ));
    }
}

#[tokio::test]
async fn reopening_recovers_staged_pdf_deletions_using_the_snapshot() {
    let dir = TestDir::new("staged-deletion");
    drop(open(&dir.0, "default", true).await.unwrap());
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

    let core = open(&dir.0, "default", true).await.unwrap();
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
    drop(open(&dir.0, "default", true).await.unwrap());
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
        "items": [{"relative_path": "missing.pdf", "outcome": {"status": {"code": 41000, "retryable": false}}}],
        "cancel_requested": true
    });
    std::fs::write(&snapshot, serde_json::to_vec(&contents).unwrap()).unwrap();

    assert!(matches!(
        open(&dir.0, "default", true).await,
        Err(CoreError::Failure { status: info }) if info.code == status::STORAGE_CORRUPTED
    ));
}
