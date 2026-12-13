#[path = "../../tests/support/chat.rs"]
mod chat;

use crate::{types::*, ChatConfig, Config, Core, EmbeddingConfig, ModelCatalogEntry};
use mk_ports::fake::{
    FakeDownload, FakeDownloader, FakeEmbedder, FakeEmbedderFactory, FakeIndexStore, FakePdf,
    FakePdfExtractor,
};
use mk_ports::{
    status, CancelToken, Chunk, ChunkId, DocId, DocSet, Embedder, EmbeddingProfile, IndexStore,
    ModelDescriptor, Pooling,
};
use sha2::{Digest, Sha256};
use std::{num::NonZeroUsize, path::Path, sync::Arc, time::Duration};

struct NoSources;

impl SourceResolver for NoSources {
    fn resolve_file(&self, _: &str) -> std::result::Result<Box<dyn FileSource>, AdapterError> {
        unreachable!("no input in model tests")
    }
    fn resolve_folder(&self, _: &str) -> std::result::Result<Box<dyn FolderSource>, AdapterError> {
        unreachable!("no input in model tests")
    }
    fn release(&self, _: &str) {
        unreachable!("no input in model tests")
    }
}

const DISTINCT_FILES: [&[u8]; 2] = [b"old", b"new"];

async fn open_fixture(path: &Path, index: Arc<FakeIndexStore>, bytes: [&[u8]; 2]) -> Core {
    let mut catalog = Vec::new();
    let mut responses = Vec::new();
    for ((name, is_default), bytes) in [("old", true), ("new", false)].into_iter().zip(bytes) {
        let url = format!("https://models.example/{name}");
        catalog.push(ModelCatalogEntry {
            descriptor: ModelDescriptor {
                profile: EmbeddingProfile {
                    model_id: name.into(),
                    model_sha256: Sha256::digest(bytes).into(),
                    dimensions: NonZeroUsize::new(2).unwrap(),
                    max_tokens: 32,
                    document_prefix: String::new(),
                    query_prefix: String::new(),
                    pooling: Pooling::Mean,
                    quantization: "test".into(),
                    preprocessing_version: 1,
                },
                name: name.into(),
                download_urls: vec![url.clone()],
            },
            download_size: bytes.len() as u64,
            languages: vec![],
            is_default,
        });
        responses.push((
            url,
            FakeDownload::Response {
                chunks: vec![Ok(bytes.to_vec())],
                supports_range: true,
                total: Some(bytes.len() as u64),
            },
        ));
    }
    Core::open(
        Config {
            data_dir: path.into(),
            chat: chat::chat(),
            max_threads: 1,
            embedding: EmbeddingConfig {
                batch_size: NonZeroUsize::new(1).unwrap(),
                catalog,
                factory: Arc::new(FakeEmbedderFactory),
                downloader: Arc::new(FakeDownloader::new(responses)),
                available_space: Arc::new(|_| Ok(u64::MAX)),
            },
        },
        Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![]))),
        index,
        Arc::new(NoSources),
    )
    .await
    .unwrap()
}

#[tokio::test]
async fn old_model_lease_delays_cleanup_without_holding_the_worker_permit() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let core = open_fixture(dir.path(), index.clone(), DISTINCT_FILES).await;
    core.jobs().enter_foreground().await.unwrap();
    let models = core.embedding_models();
    let old_download = models.download_current().await.unwrap().unwrap();
    finish(&core, &old_download).await;
    let old = core.0.profile_lease(&mut core.0.lock());
    let profile = &core.0.models.entry(old.model()).descriptor.profile;
    let cancel = CancelToken::new();
    let vector = FakeEmbedder::new(profile.clone())
        .embed_query("old", &cancel)
        .unwrap();
    let doc = DocId("old-query-document".into());
    index
        .put_chunks(
            &doc,
            &[Chunk {
                id: ChunkId("old-query-chunk".into()),
                doc_id: doc.clone(),
                page: 0,
                char_range: 0..3,
                text: "old".into(),
                line_rects: vec![],
            }],
        )
        .unwrap();
    index
        .put_vectors(&doc, profile, std::slice::from_ref(&vector))
        .unwrap();
    let switch = models.switch_model("new").await.unwrap();
    let changes = core.watch_changes();
    tokio::time::timeout(Duration::from_secs(5), async {
        while models.current_model().await.unwrap().id != "new" {
            changes.next().await.expect("model change stream is open");
        }
    })
    .await
    .expect("publish new current model");
    assert_eq!(
        core.jobs().cancel_job(&switch).await.unwrap_err().code,
        status::NOT_ALLOWED
    );
    tokio::time::timeout(Duration::from_secs(2), models.preload())
        .await
        .expect("old reader cannot occupy the only permit")
        .unwrap();
    assert_eq!(
        core.jobs().job_result(&switch).await.unwrap_err().code,
        status::JOB_NOT_FINISHED
    );
    assert_eq!(
        std::fs::read_dir(dir.path().join("models"))
            .unwrap()
            .count(),
        2
    );
    let scope: DocSet = [doc.clone()].into_iter().collect();
    let hits = index
        .search_vector(profile, &vector, 1, &scope, &cancel)
        .unwrap();
    assert_eq!(hits[0].chunk.doc_id, doc);
    drop(old);
    finish(&core, &switch).await;
    assert!(index.vector_profiles(&doc).unwrap().is_empty());
    assert_eq!(
        core.jobs().job_result(&switch).await.unwrap(),
        JobResult::SwitchModel
    );
    assert_eq!(
        std::fs::read_dir(dir.path().join("models"))
            .unwrap()
            .count(),
        1
    );
}

async fn finish(core: &Core, job: &str) {
    assert_eq!(finish_code(core, job).await, status::OK);
}

async fn finish_code(core: &Core, job: &str) -> u32 {
    let watch = core.jobs().watch_job(job);
    tokio::time::timeout(Duration::from_secs(5), async {
        while watch.next().await.is_some() {}
    })
    .await
    .expect("job should complete");
    core.jobs().get_job(job).await.unwrap().state.status.code
}

#[tokio::test]
async fn failed_cleanup_checkpoint_keeps_committed_switch_exclusive_until_reopen() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    let index = Arc::new(FakeIndexStore::default());
    let first_index = index.clone();
    let switch = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let core = open_fixture(&path, first_index, DISTINCT_FILES).await;
            let models = core.embedding_models();
            core.jobs().enter_foreground().await.unwrap();
            let download = models.download_current().await.unwrap().unwrap();
            finish(&core, &download).await;
            let db = rusqlite::Connection::open(path.join("metadata.sqlite3")).unwrap();
            db.execute_batch(
                "CREATE TRIGGER reject_switch_done BEFORE INSERT ON jobs
                WHEN json_extract(new.payload, '$.payload.Switch.phase') = 'Done'
                BEGIN SELECT RAISE(ABORT, 'cannot write terminal checkpoint'); END;",
            )
            .unwrap();
            let switch = models.switch_model("new").await.unwrap();
            assert_eq!(finish_code(&core, &switch).await, status::INTERNAL);
            assert_eq!(models.current_model().await.unwrap().id, "new");
            assert_eq!(
                core.jobs().cancel_job(&switch).await.unwrap_err().code,
                status::NOT_ALLOWED
            );
            assert_eq!(
                models.switch_model("old").await.unwrap_err().code,
                status::JOB_CONFLICT
            );
            assert_eq!(std::fs::read_dir(path.join("models")).unwrap().count(), 1);
            db.execute_batch("DROP TRIGGER reject_switch_done").unwrap();
            switch
        })
    })
    .await
    .unwrap();

    let core = open_fixture(dir.path(), index, DISTINCT_FILES).await;
    assert_eq!(
        core.embedding_models().current_model().await.unwrap().id,
        "new"
    );
    assert_eq!(
        core.jobs()
            .get_job(&switch)
            .await
            .unwrap()
            .state
            .status
            .code,
        status::PAUSED_BACKGROUND
    );
    core.jobs().enter_foreground().await.unwrap();
    finish(&core, &switch).await;
    let back = core.embedding_models().switch_model("old").await.unwrap();
    finish(&core, &back).await;
    assert_eq!(
        core.embedding_models().current_model().await.unwrap().id,
        "old"
    );
}

#[tokio::test]
async fn dismiss_after_abort_checkpoint_error_preserves_a_reopenable_switch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    let index = Arc::new(FakeIndexStore::default());
    let first_index = index.clone();
    let switch = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let core = open_fixture(&path, first_index, DISTINCT_FILES).await;
            let switch = core.embedding_models().switch_model("new").await.unwrap();
            let db = rusqlite::Connection::open(path.join("metadata.sqlite3")).unwrap();
            db.execute_batch(
                "CREATE TRIGGER reject_switch_abort BEFORE INSERT ON jobs
                WHEN json_type(new.payload, '$.payload.Switch.phase.Abort') = 'object'
                BEGIN SELECT RAISE(ABORT, 'cannot write abort checkpoint'); END;",
            )
            .unwrap();
            core.jobs().cancel_job(&switch).await.unwrap();
            assert_eq!(finish_code(&core, &switch).await, status::INTERNAL);
            db.execute_batch("DROP TRIGGER reject_switch_abort")
                .unwrap();
            core.jobs().dismiss_job(&switch).await.unwrap();
            switch
        })
    })
    .await
    .unwrap();

    let core = open_fixture(dir.path(), index, DISTINCT_FILES).await;
    assert_eq!(
        core.embedding_models().current_model().await.unwrap().id,
        "old"
    );
    core.jobs().enter_foreground().await.unwrap();
    assert_eq!(finish_code(&core, &switch).await, status::CANCELLED);
    assert!(core
        .jobs()
        .list_jobs()
        .await
        .unwrap()
        .iter()
        .all(|job| job.id != switch));
}

#[tokio::test]
async fn switching_between_profiles_with_the_same_sha_keeps_the_shared_file() {
    let dir = tempfile::tempdir().unwrap();
    let core = open_fixture(
        dir.path(),
        Arc::new(FakeIndexStore::default()),
        [b"shared"; 2],
    )
    .await;
    core.jobs().enter_foreground().await.unwrap();
    let models = core.embedding_models();
    let download = models.download_current().await.unwrap().unwrap();
    finish(&core, &download).await;
    assert_eq!(
        models.estimate_switch("new").await.unwrap().download_bytes,
        0
    );

    let switch = models.switch_model("new").await.unwrap();
    finish(&core, &switch).await;
    assert_eq!(models.current_model().await.unwrap().id, "new");
    assert_eq!(
        models.current_model().await.unwrap().download.status.code,
        status::OK
    );
    models.preload().await.unwrap();
    assert_eq!(
        std::fs::read_dir(dir.path().join("models"))
            .unwrap()
            .count(),
        1
    );
}

#[tokio::test]
async fn reopening_before_commit_resumes_the_original_download_and_switch() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    let index = Arc::new(FakeIndexStore::default());
    let first_index = index.clone();
    let (switch, download) = tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread().enable_all().build().unwrap();
        runtime.block_on(async {
            let core = open_fixture(&path, first_index, DISTINCT_FILES).await;
            let switch = core.embedding_models().switch_model("new").await.unwrap();
            let download = core.jobs().list_jobs().await.unwrap().into_iter()
                .find(|job| matches!(&job.kind, JobKind::DownloadModel { model_id } if model_id == "new"))
                .unwrap().id;
            (switch, download)
        })
    }).await.unwrap();

    let core = open_fixture(dir.path(), index, DISTINCT_FILES).await;
    assert_eq!(
        core.embedding_models().current_model().await.unwrap().id,
        "old"
    );
    for id in [&switch, &download] {
        assert_eq!(
            core.jobs().get_job(id).await.unwrap().state.status.code,
            status::PAUSED_BACKGROUND
        );
    }
    core.jobs().enter_foreground().await.unwrap();
    finish(&core, &download).await;
    finish(&core, &switch).await;
    assert_eq!(
        core.embedding_models().current_model().await.unwrap().id,
        "new"
    );
}
