mod support;

use mk_domain::{
    AdapterError, Config, Core, EmbeddingConfig, FileSource, FolderSource, JobEvent, JobResult,
    MemberSelection, SourceResolver,
};
use mk_ports::fake::{
    FakeDownload, FakeDownloader, FakeEmbedder, FakeEmbedderFactory, FakeIndexStore, FakePage,
    FakePdf, FakePdfExtractor,
};
use mk_ports::{
    status, CancelToken, CharBox, DocId, Embedder, EmbedderFactory, EmbeddingFailure,
    EmbeddingProfile, IndexStore, ModelDescriptor, PageGeometry, PageText, PortError, Rect, Vector,
};
use std::{
    path::Path,
    sync::{mpsc, Arc, Mutex},
    time::Duration,
};
use support::{embedding, GGUF, URL};

struct Resolver;

impl SourceResolver for Resolver {
    fn resolve_file(&self, _: &str) -> Result<Box<dyn FileSource>, AdapterError> {
        unreachable!("fixture inputs have no persistent token")
    }
    fn resolve_folder(&self, _: &str) -> Result<Box<dyn FolderSource>, AdapterError> {
        unreachable!("fixture uses individual files")
    }
    fn release(&self, _: &str) {
        unreachable!("fixture inputs have no persistent token")
    }
}

struct Input(&'static str, Option<&'static [u8]>);

impl FileSource for Input {
    fn name(&self) -> String {
        self.0.into()
    }
    fn size(&self) -> Option<i64> {
        None
    }
    fn persistent_token(&self) -> Option<String> {
        None
    }
    fn read(&mut self, _: i32) -> Result<Vec<u8>, AdapterError> {
        Ok(self.1.take().map_or_else(Vec::new, <[u8]>::to_vec))
    }
    fn finish(&mut self) {}
}

fn page(text: &str) -> FakePage {
    let rect = Rect {
        x: 0.,
        y: 0.,
        width: 10.,
        height: 20.,
    };
    FakePage {
        geometry: PageGeometry {
            media_box: rect,
            crop_box: rect,
            rotation: 0,
        },
        text: PageText {
            text: text.into(),
            chars: text
                .chars()
                .enumerate()
                .map(|(offset, _)| CharBox {
                    offset,
                    loose_box: rect,
                })
                .collect(),
        },
    }
}

async fn open(path: &Path, index: Arc<dyn IndexStore>, embedding: EmbeddingConfig) -> Core {
    Core::open(
        Config {
            data_dir: path.to_owned(),
            max_threads: 2,
            embedding,
        },
        Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![
            page("first"),
            page("e\u{301} second"),
        ]))),
        index,
        Arc::new(Resolver),
    )
    .await
    .unwrap()
}

async fn before_restart<T, F>(
    dir: &tempfile::TempDir,
    index: &Arc<FakeIndexStore>,
    scenario: impl FnOnce(std::path::PathBuf, Arc<FakeIndexStore>) -> F + Send + 'static,
) -> T
where
    T: Send + 'static,
    F: std::future::Future<Output = T>,
{
    let path = dir.path().to_owned();
    let index = index.clone();
    // Dropping the runtime joins its blocking workers, as process exit would.
    tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(scenario(path, index))
    })
    .await
    .unwrap()
}

fn response(bytes: &[u8]) -> FakeDownload {
    FakeDownload::Response {
        chunks: vec![Ok(bytes.to_vec())],
        supports_range: true,
        total: None,
    }
}

fn config(response: FakeDownload) -> EmbeddingConfig {
    embedding(
        Arc::new(FakeEmbedderFactory),
        Arc::new(FakeDownloader::new([(URL.into(), response)])),
    )
}

async fn result(core: &Core, id: &str) -> JobResult {
    let stream = core.jobs().watch_job(id);
    tokio::time::timeout(Duration::from_secs(5), async {
        while stream.next().await.is_some() {}
    })
    .await
    .expect("job did not finish");
    core.jobs().job_result(id).await.unwrap()
}

async fn import(core: &Core, files: &[(&'static str, &'static [u8])], group: &str) -> Vec<DocId> {
    let job = core
        .documents()
        .import_files(
            files
                .iter()
                .map(|(name, bytes)| Box::new(Input(name, Some(bytes))) as Box<dyn FileSource>)
                .collect(),
            group,
        )
        .await
        .unwrap();
    let JobResult::Import { items } = result(core, &job).await else {
        panic!("expected import result")
    };
    items
        .into_iter()
        .map(|item| item.outcome.doc_id.unwrap())
        .collect()
}

fn select(id: &DocId) -> MemberSelection {
    MemberSelection::Document { id: id.clone() }
}

#[tokio::test]
async fn group_snapshot_and_cross_library_demand_share_one_atomic_queue() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let settings = config(response(GGUF));
    let profile = settings.catalog[0].descriptor.profile.clone();
    let core = open(dir.path(), index.clone(), settings).await;
    let libs = core.vector_libraries();
    assert_eq!(
        libs.create_library("empty", vec![]).await.unwrap_err().code,
        status::INVALID_ARGUMENT
    );
    core.jobs().enter_foreground().await.unwrap();
    let group = core.groups().create_group("group").await.unwrap();
    let docs = import(
        &core,
        &[("Z.pdf", b"%PDF-Z"), ("A.pdf", b"%PDF-A")],
        &group.id,
    )
    .await;
    core.jobs().enter_background().await.unwrap();

    let bogus = select(&DocId("missing".into()));
    assert_eq!(
        libs.create_library("rollback", vec![select(&docs[0]), bogus.clone()])
            .await
            .unwrap_err()
            .code,
        status::NOT_FOUND
    );
    assert!(libs.list_libraries().await.unwrap().is_empty());
    assert_eq!(core.jobs().list_jobs().await.unwrap().len(), 1);
    assert_eq!(
        core.documents()
            .get_document(&docs[0])
            .await
            .unwrap()
            .library_count,
        0
    );
    let first = libs
        .create_library(
            "one",
            vec![select(&docs[0]), MemberSelection::Group { id: group.id }],
        )
        .await
        .unwrap();
    assert_eq!(first.library.member_count, 2);
    assert_eq!(first.library.status.total_docs, Some(2));
    assert_eq!(first.library.status.done_docs, Some(0));
    let second = libs
        .create_library("two", vec![select(&docs[0])])
        .await
        .unwrap();
    assert_eq!(second.embed_job, first.embed_job);
    assert_eq!(second.download_job, first.download_job);
    let new = libs
        .add_members(&second.library.id, vec![select(&docs[1]), bogus])
        .await
        .unwrap_err();
    assert_eq!(new.code, status::NOT_FOUND);
    assert_eq!(
        libs.get_library(&second.library.id)
            .await
            .unwrap()
            .summary
            .member_count,
        1
    );
    let duplicate = libs
        .add_members(&second.library.id, vec![select(&docs[0])])
        .await
        .unwrap();
    assert!(duplicate.embed_job.is_none() && duplicate.download_job.is_none());
    assert_eq!(
        libs.rename_library(&second.library.id, "one")
            .await
            .unwrap_err()
            .code,
        status::NAME_CONFLICT
    );
    core.documents()
        .move_documents(&docs, "default")
        .await
        .unwrap();
    let detail = libs.get_library(&first.library.id).await.unwrap();
    assert_eq!(
        detail
            .members
            .iter()
            .map(|m| m.name.as_str())
            .collect::<Vec<_>>(),
        ["A", "Z"]
    );
    assert_eq!(
        core.documents()
            .get_document(&docs[0])
            .await
            .unwrap()
            .library_count,
        2
    );
    libs.remove_members(&first.library.id, &docs).await.unwrap();
    assert_eq!(
        libs.get_library(&first.library.id)
            .await
            .unwrap()
            .summary
            .status
            .status
            .code,
        status::EMPTY
    );
    core.jobs().enter_foreground().await.unwrap();
    assert_eq!(
        result(&core, first.embed_job.as_deref().unwrap()).await,
        JobResult::Embed {
            failed_docs: vec![]
        }
    );
    assert_eq!(index.vector_profiles(&docs[0]).unwrap(), [profile]);
    assert!(index.vector_profiles(&docs[1]).unwrap().is_empty());
    libs.delete_library(&second.library.id).await.unwrap();
    let reused = libs
        .create_library("reuse", vec![select(&docs[0])])
        .await
        .unwrap();
    assert!(reused.embed_job.is_none() && reused.download_job.is_none());
    assert_eq!(reused.library.status.status.code, status::OK);
}

#[tokio::test]
async fn download_failure_is_preserved_and_retry_resumes_with_new_ids() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let (library, download, embed) = before_restart(&dir, &index, move |path, index| async move {
        let core = open(
            &path,
            index.clone(),
            config(FakeDownload::Response {
                chunks: vec![Ok(GGUF[..5].to_vec()), Err(PortError::NetworkInterrupted)],
                supports_range: true,
                total: Some(GGUF.len() as u64),
            }),
        )
        .await;
        core.jobs().enter_foreground().await.unwrap();
        let doc = import(&core, &[("one.pdf", b"%PDF-one")], "default")
            .await
            .remove(0);
        let first = core
            .vector_libraries()
            .create_library("lib", vec![select(&doc)])
            .await
            .unwrap();
        let download = first.download_job.unwrap();
        let embed = first.embed_job.unwrap();
        let _ = result(&core, &embed).await;
        assert_eq!(
            core.jobs()
                .get_job(&download)
                .await
                .unwrap()
                .state
                .status
                .code,
            status::NETWORK_INTERRUPTED
        );
        assert_eq!(
            core.jobs().get_job(&embed).await.unwrap().state.status.code,
            status::MODEL_DOWNLOAD_FAILED
        );
        assert_eq!(
            core.documents()
                .get_document(&doc)
                .await
                .unwrap()
                .embedding
                .status
                .code,
            status::MODEL_DOWNLOAD_FAILED
        );
        assert_eq!(
            core.vector_libraries()
                .get_library(&first.library.id)
                .await
                .unwrap()
                .summary
                .status
                .failed_docs,
            Some(1)
        );
        core.jobs().enter_background().await.unwrap();
        (first.library.id, download, embed)
    })
    .await;

    let mut settings = config(response(GGUF));
    settings.available_space = Arc::new(|_| Ok((GGUF.len() - 5) as u64));
    let core = open(dir.path(), index, settings).await;
    let second = core
        .vector_libraries()
        .retry_failed(&library)
        .await
        .unwrap();
    let active = core.embedding_models().download_current().await.unwrap();
    assert_eq!(second.download_job, active);
    assert_ne!(second.download_job.as_deref(), Some(download.as_str()));
    assert_ne!(second.embed_job.as_deref(), Some(embed.as_str()));
    let retry = core
        .vector_libraries()
        .retry_failed(&library)
        .await
        .unwrap();
    assert!(retry.embed_job.is_none() && retry.download_job.is_none());
    core.jobs().enter_foreground().await.unwrap();
    assert_eq!(
        result(&core, second.embed_job.as_deref().unwrap()).await,
        JobResult::Embed {
            failed_docs: vec![]
        }
    );
    assert_eq!(
        core.embedding_models().download_current().await.unwrap(),
        None
    );
    assert_eq!(
        core.jobs().get_job(&embed).await.unwrap().state.status.code,
        status::MODEL_DOWNLOAD_FAILED
    );
}

#[tokio::test]
async fn cancelled_download_fails_dependent_and_cancelled_members_can_retry() {
    let dir = tempfile::tempdir().unwrap();
    let core = open(
        dir.path(),
        Arc::new(FakeIndexStore::default()),
        config(response(GGUF)),
    )
    .await;
    core.jobs().enter_foreground().await.unwrap();
    let doc = import(&core, &[("one.pdf", b"%PDF-one")], "default")
        .await
        .remove(0);
    core.jobs().enter_background().await.unwrap();
    let change = core
        .vector_libraries()
        .create_library("lib", vec![select(&doc)])
        .await
        .unwrap();
    let download = change.download_job.unwrap();
    let embed = change.embed_job.unwrap();
    core.jobs().cancel_job(&download).await.unwrap();
    assert_eq!(result(&core, &download).await, JobResult::DownloadModel);
    assert_eq!(
        core.jobs()
            .get_job(&download)
            .await
            .unwrap()
            .state
            .status
            .code,
        status::CANCELLED
    );
    assert_eq!(
        result(&core, &embed).await,
        JobResult::Embed {
            failed_docs: vec![doc.clone()]
        }
    );
    assert_eq!(
        core.jobs().get_job(&embed).await.unwrap().state.status.code,
        status::MODEL_DOWNLOAD_FAILED
    );

    let retry = core
        .vector_libraries()
        .retry_failed(&change.library.id)
        .await
        .unwrap();
    let retry_embed = retry.embed_job.unwrap();
    core.jobs().cancel_job(&retry_embed).await.unwrap();
    let _ = result(&core, &retry_embed).await;
    let failed = core
        .documents()
        .get_document(&doc)
        .await
        .unwrap()
        .embedding
        .status;
    assert_eq!(failed.code, status::CANCELLED);
    assert!(!failed.retryable);
    let newer = core
        .vector_libraries()
        .retry_failed(&change.library.id)
        .await
        .unwrap();
    assert_ne!(newer.embed_job.as_deref(), Some(retry_embed.as_str()));
    assert_eq!(newer.download_job, retry.download_job);
    core.jobs().enter_foreground().await.unwrap();
    let _ = result(&core, &newer.embed_job.unwrap()).await;
    assert_eq!(
        core.documents()
            .get_document(&doc)
            .await
            .unwrap()
            .embedding
            .status
            .code,
        status::OK
    );
}

#[tokio::test]
async fn checksum_failure_discards_partial_and_preload_requires_installed_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let factory = Arc::new(Probe::default());
    let first_factory = factory.clone();
    before_restart(&dir, &index, move |path, index| async move {
        let mut settings = config(response(b"wrong model bytes"));
        settings.factory = first_factory.clone();
        let core = open(&path, index.clone(), settings).await;
        core.embedding_models().preload().await.unwrap();
        let id = core
            .embedding_models()
            .download_current()
            .await
            .unwrap()
            .unwrap();
        core.jobs().enter_foreground().await.unwrap();
        let _ = result(&core, &id).await;
        assert_eq!(
            core.jobs().get_job(&id).await.unwrap().state.status.code,
            status::MODEL_CHECKSUM_MISMATCH
        );
        assert_eq!(std::fs::read_dir(path.join("models")).unwrap().count(), 0);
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
        assert_eq!(*first_factory.loads.lock().unwrap(), 0);
        core.jobs().enter_background().await.unwrap();
    })
    .await;
    let mut settings = config(response(GGUF));
    settings.factory = factory.clone();
    let core = open(dir.path(), index, settings).await;
    core.jobs().enter_foreground().await.unwrap();
    let id = core
        .embedding_models()
        .download_current()
        .await
        .unwrap()
        .unwrap();
    let _ = result(&core, &id).await;
    assert_eq!(*factory.loads.lock().unwrap(), 0);
    let models = core.embedding_models();
    let (a, b) = tokio::join!(models.preload(), models.preload());
    a.unwrap();
    b.unwrap();
    assert_eq!(*factory.loads.lock().unwrap(), 1);
    core.jobs().enter_background().await.unwrap();
    core.jobs().enter_foreground().await.unwrap();
    models.preload().await.unwrap();
    assert_eq!(*factory.loads.lock().unwrap(), 2);
}

#[derive(Default)]
struct Probe {
    loads: Mutex<usize>,
    calls: Arc<Mutex<Vec<String>>>,
    next: Mutex<Option<BatchGate>>,
}

struct BatchGate {
    arrived: tokio::sync::oneshot::Sender<()>,
    release: mpsc::Receiver<Result<(), PortError>>,
}

impl Probe {
    fn gate(
        &self,
    ) -> (
        tokio::sync::oneshot::Receiver<()>,
        mpsc::Sender<Result<(), PortError>>,
    ) {
        let (arrived, waiting) = tokio::sync::oneshot::channel();
        let (release, blocking) = mpsc::channel();
        *self.next.lock().unwrap() = Some(BatchGate {
            arrived,
            release: blocking,
        });
        (waiting, release)
    }
}

impl EmbedderFactory for Probe {
    fn load(
        &self,
        descriptor: &ModelDescriptor,
        file: &Path,
    ) -> mk_ports::Result<Arc<dyn Embedder>> {
        assert_eq!(std::fs::read(file).unwrap(), GGUF);
        *self.loads.lock().unwrap() += 1;
        Ok(Arc::new(EmbeddingProbe {
            fake: FakeEmbedder::new(descriptor.profile.clone()),
            calls: self.calls.clone(),
            next: Mutex::new(self.next.lock().unwrap().take()),
        }))
    }
}

struct EmbeddingProbe {
    fake: FakeEmbedder,
    calls: Arc<Mutex<Vec<String>>>,
    next: Mutex<Option<BatchGate>>,
}

impl Embedder for EmbeddingProbe {
    fn profile(&self) -> EmbeddingProfile {
        self.fake.profile()
    }
    fn embed_documents(
        &self,
        texts: &[&str],
        cancel: &CancelToken,
    ) -> mk_ports::Result<Vec<Vector>> {
        self.calls
            .lock()
            .unwrap()
            .extend(texts.iter().map(|text| (*text).to_owned()));
        if let Some(gate) = self.next.lock().unwrap().take() {
            gate.arrived.send(()).unwrap();
            gate.release.recv_timeout(Duration::from_secs(5)).unwrap()?;
        }
        self.fake.embed_documents(texts, cancel)
    }
    fn embed_query(&self, text: &str, cancel: &CancelToken) -> mk_ports::Result<Vector> {
        self.fake.embed_query(text, cancel)
    }
    fn count_tokens(&self, text: &str) -> usize {
        self.fake.count_tokens(text)
    }
}

async fn pause_during_batch(
    core: &Core,
    id: &str,
    queued_doc: &DocId,
    release: mpsc::Sender<Result<(), PortError>>,
    batch_result: Result<(), PortError>,
) {
    let jobs = core.jobs();
    let pending = core
        .vector_libraries()
        .create_library("waiting", vec![select(queued_doc)])
        .await
        .unwrap()
        .embed_job
        .unwrap();
    let stream = jobs.watch_job(&pending);
    let pause = jobs.enter_background();
    tokio::pin!(pause);
    tokio::select! {
        done = &mut pause => panic!("pause finished before the inference checkpoint: {done:?}"),
        _ = async {
            while let Some(event) = stream.next().await {
                if matches!(event, JobEvent::StateChanged { state } if state.status.code == status::PAUSED_BACKGROUND) { return; }
            }
            panic!("waiting job finished before entering background");
        } => {}
    }
    release.send(batch_result).unwrap();
    pause.await.unwrap();
    assert_eq!(
        jobs.get_job(id).await.unwrap().state.status.code,
        status::PAUSED_BACKGROUND
    );
}

#[tokio::test]
async fn in_flight_batch_is_durable_before_pause_and_reopen_resumes_same_job() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let factory = Arc::new(Probe::default());
    let first_factory = factory.clone();
    let (id, docs) = before_restart(&dir, &index, move |path, index| async move {
        let mut settings = config(response(GGUF));
        settings.factory = first_factory.clone();
        let core = open(&path, index.clone(), settings).await;
        core.jobs().enter_foreground().await.unwrap();
        let docs = import(
            &core,
            &[("one.pdf", b"%PDF-one"), ("other.pdf", b"%PDF-other")],
            "default",
        )
        .await;
        let (waiting, release) = first_factory.gate();
        let id = core
            .vector_libraries()
            .create_library("active", vec![select(&docs[0])])
            .await
            .unwrap()
            .embed_job
            .unwrap();
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        pause_during_batch(&core, &id, &docs[1], release, Ok(())).await;
        assert_eq!(core.jobs().get_job(&id).await.unwrap().progress.done, 1);
        assert!(index.vector_profiles(&docs[0]).unwrap().is_empty());
        assert_eq!(*first_factory.calls.lock().unwrap(), ["first"]);
        (id, docs)
    })
    .await;

    let mut settings = config(response(GGUF));
    settings.factory = factory.clone();
    let core = open(dir.path(), index.clone(), settings).await;
    assert_eq!(
        core.jobs().get_job(&id).await.unwrap().state.status.code,
        status::PAUSED_BACKGROUND
    );
    assert_eq!(*factory.calls.lock().unwrap(), ["first"]);
    core.jobs().enter_foreground().await.unwrap();
    assert_eq!(
        result(&core, &id).await,
        JobResult::Embed {
            failed_docs: vec![]
        }
    );
    assert_eq!(factory.calls.lock().unwrap()[1], "e\u{301} second");
    assert_eq!(index.vector_profiles(&docs[0]).unwrap().len(), 1);
}

#[tokio::test]
async fn background_inference_error_pauses_without_marking_document_failed() {
    let dir = tempfile::tempdir().unwrap();
    let factory = Arc::new(Probe::default());
    let mut settings = config(response(GGUF));
    settings.factory = factory.clone();
    let core = open(dir.path(), Arc::new(FakeIndexStore::default()), settings).await;
    core.jobs().enter_foreground().await.unwrap();
    let docs = import(
        &core,
        &[("one.pdf", b"%PDF-one"), ("other.pdf", b"%PDF-other")],
        "default",
    )
    .await;
    let (waiting, release) = factory.gate();
    let id = core
        .vector_libraries()
        .create_library("active", vec![select(&docs[0])])
        .await
        .unwrap()
        .embed_job
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    pause_during_batch(
        &core,
        &id,
        &docs[1],
        release,
        Err(PortError::EmbeddingFailed(EmbeddingFailure::Inference)),
    )
    .await;
    assert_eq!(core.jobs().get_job(&id).await.unwrap().progress.done, 0);
    assert_eq!(
        core.documents()
            .get_document(&docs[0])
            .await
            .unwrap()
            .embedding
            .status
            .code,
        status::RUNNING
    );
    core.jobs().enter_foreground().await.unwrap();
    assert_eq!(
        result(&core, &id).await,
        JobResult::Embed {
            failed_docs: vec![]
        }
    );
    assert_eq!(&factory.calls.lock().unwrap()[..2], ["first", "first"]);
}

#[tokio::test]
async fn deleting_a_document_during_inference_cannot_publish_its_batch() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let factory = Arc::new(Probe::default());
    let mut settings = config(response(GGUF));
    settings.factory = factory.clone();
    let core = open(dir.path(), index.clone(), settings).await;
    core.jobs().enter_foreground().await.unwrap();
    let doc = import(&core, &[("one.pdf", b"%PDF-one")], "default")
        .await
        .remove(0);
    let (waiting, release) = factory.gate();
    let change = core
        .vector_libraries()
        .create_library("active", vec![select(&doc)])
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    core.documents()
        .delete_documents(std::slice::from_ref(&doc))
        .await
        .unwrap();
    release.send(Ok(())).unwrap();
    let id = change.embed_job.unwrap();
    assert_eq!(
        result(&core, &id).await,
        JobResult::Embed {
            failed_docs: vec![]
        }
    );
    assert_eq!(
        core.jobs().get_job(&id).await.unwrap().state.status.code,
        status::OK
    );
    assert!(index.document_chunks(&doc).is_err());
    assert_eq!(
        core.vector_libraries()
            .get_library(&change.library.id)
            .await
            .unwrap()
            .summary
            .status
            .status
            .code,
        status::EMPTY
    );
    assert_eq!(*factory.calls.lock().unwrap(), ["first"]);
}

#[tokio::test]
async fn older_schemas_are_rejected_without_overwriting_metadata() {
    for version in [2, 3, 4] {
        let dir = tempfile::tempdir().unwrap();
        let metadata = dir.path().join("metadata.sqlite3");
        let db = rusqlite::Connection::open(&metadata).unwrap();
        db.execute_batch(
            "CREATE TABLE jobs (id TEXT PRIMARY KEY, payload TEXT NOT NULL);
            INSERT INTO jobs VALUES ('old-job', 'retained data');
    ",
        )
        .unwrap();
        db.pragma_update(None, "user_version", version).unwrap();
        drop(db);
        let bytes = std::fs::read(&metadata).unwrap();
        let error = Core::open(
            Config {
                data_dir: dir.path().to_owned(),
                max_threads: 1,
                embedding: config(response(GGUF)),
            },
            Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![]))),
            Arc::new(FakeIndexStore::default()),
            Arc::new(Resolver),
        )
        .await
        .err()
        .unwrap();
        assert_eq!(error.code, status::STORAGE_CORRUPTED);
        assert_eq!(std::fs::read(metadata).unwrap(), bytes);
    }
}

#[tokio::test]
async fn download_capacity_failure_rolls_back_new_members_and_jobs() {
    let dir = tempfile::tempdir().unwrap();
    let mut settings = config(response(GGUF));
    settings.available_space = Arc::new(|_| Ok(0));
    let core = open(dir.path(), Arc::new(FakeIndexStore::default()), settings).await;
    core.jobs().enter_foreground().await.unwrap();
    let doc = import(&core, &[("one.pdf", b"%PDF-one")], "default")
        .await
        .remove(0);
    let error = core
        .vector_libraries()
        .create_library("atomic", vec![select(&doc)])
        .await
        .unwrap_err();
    assert_eq!(error.code, status::STORAGE_FULL);
    assert!(core
        .vector_libraries()
        .list_libraries()
        .await
        .unwrap()
        .is_empty());
    assert_eq!(
        core.documents()
            .get_document(&doc)
            .await
            .unwrap()
            .library_count,
        0
    );
    assert_eq!(core.jobs().list_jobs().await.unwrap().len(), 1);
    assert_eq!(
        core.embedding_models()
            .download_current()
            .await
            .unwrap_err()
            .code,
        status::STORAGE_FULL
    );
}

#[tokio::test]
async fn mirror_change_discards_prior_bytes_and_catalog_preserves_default() {
    const MIRROR: &str = "https://models.example/second";
    let dir = tempfile::tempdir().unwrap();
    let downloader = FakeDownloader::new([
        (
            URL.into(),
            FakeDownload::Response {
                chunks: vec![Ok(b"wrong".to_vec()), Err(PortError::ModelDownloadFailed)],
                supports_range: true,
                total: None,
            },
        ),
        (MIRROR.into(), response(GGUF)),
    ]);
    let mut settings = embedding(Arc::new(FakeEmbedderFactory), Arc::new(downloader));
    settings.catalog[0]
        .descriptor
        .download_urls
        .push(MIRROR.into());
    let mut alias = settings.catalog[0].descriptor.clone();
    alias.profile.model_id = "other".into();
    alias.name = "Other".into();
    settings.catalog.insert(
        0,
        mk_domain::ModelCatalogEntry {
            descriptor: alias,
            download_size: GGUF.len() as u64,
            languages: vec!["en".into()],
            is_default: false,
        },
    );
    let core = open(dir.path(), Arc::new(FakeIndexStore::default()), settings).await;
    let models = core.embedding_models();
    assert_eq!(models.current_model().await.unwrap().id, "test");
    let queued = models.download_current().await.unwrap().unwrap();
    assert_eq!(
        models.download_current().await.unwrap().as_deref(),
        Some(queued.as_str())
    );
    core.jobs().enter_foreground().await.unwrap();
    assert_eq!(result(&core, &queued).await, JobResult::DownloadModel);
    let listed = models.list_models().await.unwrap();
    assert_eq!(listed[0].name, "Other");
    assert_eq!(listed[0].languages, ["en"]);
    assert!(!listed[0].is_current && !listed[0].is_default);
    assert!(listed[1].is_current && listed[1].is_default);
    assert_eq!(listed[0].download.status.code, status::OK);
    assert_eq!(listed[1].download.status.code, status::OK);
    let files = std::fs::read_dir(dir.path().join("models"))
        .unwrap()
        .collect::<std::io::Result<Vec<_>>>()
        .unwrap();
    assert_eq!(files.len(), 1);
    assert_eq!(std::fs::read(files[0].path()).unwrap(), GGUF);
}

struct PausableDownload(Mutex<Option<tokio::sync::oneshot::Sender<()>>>);

impl mk_ports::Downloader for PausableDownload {
    fn download(
        &self,
        _: &str,
        path: &Path,
        progress: &mut dyn FnMut(u64, Option<u64>),
        cancel: &CancelToken,
    ) -> mk_ports::Result<()> {
        std::fs::write(path, &GGUF[..5]).unwrap();
        progress(5, None);
        self.0.lock().unwrap().take().unwrap().send(()).unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cancel.is_cancelled() {
            assert!(
                std::time::Instant::now() < deadline,
                "download cancellation was not propagated"
            );
            std::thread::park_timeout(Duration::from_millis(1));
        }
        Err(PortError::Cancelled)
    }
}

#[tokio::test]
async fn background_cancels_transport_and_reopens_download_from_durable_bytes() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let id = before_restart(&dir, &index, move |path, index| async move {
        let (arrived, waiting) = tokio::sync::oneshot::channel();
        let settings = embedding(
            Arc::new(FakeEmbedderFactory),
            Arc::new(PausableDownload(Mutex::new(Some(arrived)))),
        );
        let core = open(&path, index.clone(), settings).await;
        let id = core
            .embedding_models()
            .download_current()
            .await
            .unwrap()
            .unwrap();
        core.jobs().enter_foreground().await.unwrap();
        tokio::time::timeout(Duration::from_secs(5), waiting)
            .await
            .unwrap()
            .unwrap();
        let progress = core
            .embedding_models()
            .current_model()
            .await
            .unwrap()
            .download;
        assert_eq!(progress.done_bytes, Some(5));
        assert_eq!(progress.total_bytes, Some(GGUF.len() as i64));
        core.jobs().enter_background().await.unwrap();
        assert_eq!(
            core.jobs().get_job(&id).await.unwrap().state.status.code,
            status::PAUSED_BACKGROUND
        );
        id
    })
    .await;
    // File writes can survive a process exit before the metadata progress is persisted.
    let db = rusqlite::Connection::open(dir.path().join("metadata.sqlite3")).unwrap();
    db.execute(
        "UPDATE jobs SET payload = json_set(payload, '$.info.progress.done', 1) WHERE id = ?1",
        [&id],
    )
    .unwrap();
    drop(db);
    let mut settings = config(response(GGUF));
    settings.available_space = Arc::new(|_| Ok((GGUF.len() - 5) as u64));
    let core = open(dir.path(), index, settings).await;
    assert_eq!(
        core.embedding_models()
            .current_model()
            .await
            .unwrap()
            .download
            .done_bytes,
        Some(5)
    );
    assert_eq!(
        core.embedding_models()
            .download_current()
            .await
            .unwrap()
            .as_deref(),
        Some(id.as_str())
    );
    core.jobs().enter_foreground().await.unwrap();
    let _ = result(&core, &id).await;
    assert_eq!(
        core.jobs().get_job(&id).await.unwrap().state.status.code,
        status::OK
    );
}

#[tokio::test]
async fn independent_document_failure_does_not_block_the_next_document() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let factory = Arc::new(Probe::default());
    let mut settings = config(response(GGUF));
    settings.factory = factory.clone();
    let core = open(dir.path(), index.clone(), settings).await;
    core.jobs().enter_foreground().await.unwrap();
    let docs = import(
        &core,
        &[("one.pdf", b"%PDF-one"), ("other.pdf", b"%PDF-other")],
        "default",
    )
    .await;
    let (waiting, release) = factory.gate();
    let change = core
        .vector_libraries()
        .create_library("active", docs.iter().map(select).collect())
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    release
        .send(Err(PortError::EmbeddingFailed(EmbeddingFailure::Inference)))
        .unwrap();
    let first = change.embed_job.unwrap();
    assert_eq!(
        result(&core, &first).await,
        JobResult::Embed {
            failed_docs: vec![docs[0].clone()]
        }
    );
    let failed = core
        .documents()
        .get_document(&docs[0])
        .await
        .unwrap()
        .embedding
        .status;
    assert_eq!(failed.code, status::EMBEDDING_FAILED);
    assert!(failed.retryable);
    assert_eq!(index.vector_profiles(&docs[1]).unwrap().len(), 1);
    let retry = core
        .vector_libraries()
        .retry_failed(&change.library.id)
        .await
        .unwrap();
    assert!(retry.download_job.is_none());
    assert_ne!(retry.embed_job.as_deref(), Some(first.as_str()));
    assert_eq!(
        result(&core, &retry.embed_job.unwrap()).await,
        JobResult::Embed {
            failed_docs: vec![]
        }
    );
    assert_eq!(
        *factory.calls.lock().unwrap(),
        [
            "first",
            "first",
            "e\u{301} second",
            "first",
            "e\u{301} second"
        ]
    );
}

#[tokio::test]
async fn reopened_publication_confirms_existing_complete_vectors_without_reembedding() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let factory = Arc::new(Probe::default());
    let first_factory = factory.clone();
    let (id, doc) = before_restart(&dir, &index, move |path, index| async move {
        let mut settings = config(response(GGUF));
        settings.factory = first_factory.clone();
        let core = open(&path, index.clone(), settings).await;
        core.jobs().enter_foreground().await.unwrap();
        let doc = import(&core, &[("one.pdf", b"%PDF-one")], "default")
            .await
            .remove(0);
        let id = core
            .vector_libraries()
            .create_library("lib", vec![select(&doc)])
            .await
            .unwrap()
            .embed_job
            .unwrap();
        let _ = result(&core, &id).await;
        assert_eq!(index.vector_profiles(&doc).unwrap().len(), 1);
        core.jobs().enter_background().await.unwrap();
        (id, doc)
    })
    .await;

    // Restore a metadata checkpoint from just before the index write was acknowledged.
    let db = rusqlite::Connection::open(dir.path().join("metadata.sqlite3")).unwrap();
    db.execute(
        "UPDATE document_embeddings SET job = ?1, code = 10200 WHERE doc = ?2",
        rusqlite::params![id, doc.0],
    )
    .unwrap();
    db.execute("UPDATE jobs SET payload = json_set(payload, '$.info.state.status.code', 10200,
        '$.info.finished_at', NULL, '$.payload.Embed.settled_done', 0, '$.payload.Embed.settled_total', 0)
        WHERE id = ?1", [&id]).unwrap();
    drop(db);
    let mut settings = config(response(GGUF));
    settings.factory = factory.clone();
    let core = open(dir.path(), index, settings).await;
    assert_eq!(
        core.jobs().get_job(&id).await.unwrap().state.status.code,
        status::PAUSED_BACKGROUND
    );
    core.jobs().enter_foreground().await.unwrap();
    assert_eq!(
        result(&core, &id).await,
        JobResult::Embed {
            failed_docs: vec![]
        }
    );
    assert_eq!(
        core.documents()
            .get_document(&doc)
            .await
            .unwrap()
            .embedding
            .status
            .code,
        status::OK
    );
    assert_eq!(*factory.calls.lock().unwrap(), ["first", "e\u{301} second"]);
}

#[tokio::test]
async fn startup_confirms_installation_after_the_final_rename() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    before_restart(&dir, &index, move |path, index| async move {
        let core = open(&path, index.clone(), config(response(GGUF))).await;
        let id = core
            .embedding_models()
            .download_current()
            .await
            .unwrap()
            .unwrap();
        core.jobs().enter_foreground().await.unwrap();
        let _ = result(&core, &id).await;
        core.jobs().enter_background().await.unwrap();
    })
    .await;
    let db = rusqlite::Connection::open(dir.path().join("metadata.sqlite3")).unwrap();
    db.execute(
        "UPDATE model_files SET pending = 1, installed_bytes = NULL",
        [],
    )
    .unwrap();
    drop(db);
    let core = open(
        dir.path(),
        index,
        config(FakeDownload::Error(PortError::NetworkUnavailable)),
    )
    .await;
    assert_eq!(
        core.embedding_models()
            .current_model()
            .await
            .unwrap()
            .download
            .status
            .code,
        status::OK
    );
    assert_eq!(
        core.embedding_models().download_current().await.unwrap(),
        None
    );
    core.embedding_models().preload().await.unwrap();
}

#[tokio::test]
async fn invalid_model_job_status_is_rejected_before_recovering_other_checkpoints() {
    let dir = tempfile::tempdir().unwrap();
    let core = open(
        dir.path(),
        Arc::new(FakeIndexStore::default()),
        config(response(GGUF)),
    )
    .await;
    let id = core
        .embedding_models()
        .download_current()
        .await
        .unwrap()
        .unwrap();
    drop(core);
    let metadata = dir.path().join("metadata.sqlite3");
    let db = rusqlite::Connection::open(&metadata).unwrap();
    db.execute("UPDATE jobs SET payload = json_set(payload, '$.info.state.status.code', 20600) WHERE id = ?1",
        [&id]).unwrap();
    drop(db);
    let before = std::fs::read(&metadata).unwrap();
    let error = Core::open(
        Config {
            data_dir: dir.path().to_owned(),
            max_threads: 1,
            embedding: config(response(GGUF)),
        },
        Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![]))),
        Arc::new(FakeIndexStore::default()),
        Arc::new(Resolver),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.code, status::STORAGE_CORRUPTED);
    assert_eq!(std::fs::read(metadata).unwrap(), before);
}

struct CompletedTransfer {
    bytes: &'static [u8],
    arrived: Mutex<Option<tokio::sync::oneshot::Sender<()>>>,
}

impl mk_ports::Downloader for CompletedTransfer {
    fn download(
        &self,
        _: &str,
        path: &Path,
        progress: &mut dyn FnMut(u64, Option<u64>),
        cancel: &CancelToken,
    ) -> mk_ports::Result<()> {
        std::fs::write(path, self.bytes).unwrap();
        progress(self.bytes.len() as u64, Some(self.bytes.len() as u64));
        self.arrived
            .lock()
            .unwrap()
            .take()
            .unwrap()
            .send(())
            .unwrap();
        let deadline = std::time::Instant::now() + Duration::from_secs(5);
        while !cancel.is_cancelled() {
            assert!(std::time::Instant::now() < deadline);
            std::thread::park_timeout(Duration::from_millis(1));
        }
        Ok(())
    }
}

#[tokio::test]
async fn full_partial_file_is_verified_without_resuming_at_eof() {
    for (bytes, expected) in [
        (GGUF, status::OK),
        (&b"wrong model bytes"[..], status::MODEL_CHECKSUM_MISMATCH),
    ] {
        assert_eq!(bytes.len(), GGUF.len());
        let dir = tempfile::tempdir().unwrap();
        let index = Arc::new(FakeIndexStore::default());
        let id = before_restart(&dir, &index, move |path, index| async move {
            let (arrived, waiting) = tokio::sync::oneshot::channel();
            let downloader = Arc::new(CompletedTransfer {
                bytes,
                arrived: Mutex::new(Some(arrived)),
            });
            let core = open(
                &path,
                index.clone(),
                embedding(Arc::new(FakeEmbedderFactory), downloader),
            )
            .await;
            let id = core
                .embedding_models()
                .download_current()
                .await
                .unwrap()
                .unwrap();
            core.jobs().enter_foreground().await.unwrap();
            tokio::time::timeout(Duration::from_secs(5), waiting)
                .await
                .unwrap()
                .unwrap();
            core.jobs().enter_background().await.unwrap();
            assert_eq!(
                core.jobs().get_job(&id).await.unwrap().state.status.code,
                status::PAUSED_BACKGROUND
            );
            id
        })
        .await;

        // The transport would reject a request for bytes starting at EOF (HTTP 416).
        let core = open(
            dir.path(),
            index,
            config(FakeDownload::Error(PortError::ModelDownloadFailed)),
        )
        .await;
        core.jobs().enter_foreground().await.unwrap();
        let _ = result(&core, &id).await;
        assert_eq!(
            core.jobs().get_job(&id).await.unwrap().state.status.code,
            expected
        );
        assert_eq!(
            std::fs::read_dir(dir.path().join("models"))
                .unwrap()
                .count(),
            usize::from(expected == status::OK)
        );
    }
}

#[tokio::test]
async fn preload_does_not_wait_for_the_only_permit_while_the_model_downloads() {
    let dir = tempfile::tempdir().unwrap();
    let (arrived, waiting) = tokio::sync::oneshot::channel();
    let core = Core::open(
        Config {
            data_dir: dir.path().to_owned(),
            max_threads: 1,
            embedding: embedding(
                Arc::new(FakeEmbedderFactory),
                Arc::new(PausableDownload(Mutex::new(Some(arrived)))),
            ),
        },
        Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![]))),
        Arc::new(FakeIndexStore::default()),
        Arc::new(Resolver),
    )
    .await
    .unwrap();
    let id = core
        .embedding_models()
        .download_current()
        .await
        .unwrap()
        .unwrap();
    core.jobs().enter_foreground().await.unwrap();
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    let preload =
        tokio::time::timeout(Duration::from_secs(1), core.embedding_models().preload()).await;
    core.jobs().enter_background().await.unwrap();
    assert_eq!(
        core.jobs().get_job(&id).await.unwrap().state.status.code,
        status::PAUSED_BACKGROUND
    );
    preload
        .expect("preload cannot wait for an uninstalled model")
        .unwrap();
}

#[tokio::test]
async fn rolled_back_document_failure_is_counted_once_when_the_job_fails() {
    let dir = tempfile::tempdir().unwrap();
    let factory = Arc::new(Probe::default());
    let mut settings = config(response(GGUF));
    settings.factory = factory.clone();
    let core = open(dir.path(), Arc::new(FakeIndexStore::default()), settings).await;
    core.jobs().enter_foreground().await.unwrap();
    let doc = import(&core, &[("one.pdf", b"%PDF-one")], "default")
        .await
        .remove(0);
    let (waiting, release) = factory.gate();
    let id = core
        .vector_libraries()
        .create_library("active", vec![select(&doc)])
        .await
        .unwrap()
        .embed_job
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), waiting)
        .await
        .unwrap()
        .unwrap();
    let db = rusqlite::Connection::open(dir.path().join("metadata.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_running_failure BEFORE INSERT ON jobs
        WHEN json_extract(NEW.payload, '$.payload.Embed.failed[0]') IS NOT NULL
          AND json_extract(NEW.payload, '$.info.state.status.code') = 10200
        BEGIN SELECT RAISE(FAIL, 'fault injection'); END;",
    )
    .unwrap();
    drop(db);
    release
        .send(Err(PortError::EmbeddingFailed(EmbeddingFailure::Inference)))
        .unwrap();
    assert_eq!(
        result(&core, &id).await,
        JobResult::Embed {
            failed_docs: vec![doc]
        }
    );
    let job = core.jobs().get_job(&id).await.unwrap();
    assert_eq!(job.state.status.code, status::INTERNAL);
    assert_eq!(job.progress.total, 2);
    assert_eq!(job.progress.done, 0);
}

#[tokio::test]
async fn accepting_cancel_during_vector_publication_cannot_be_undone_by_settlement() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(support::TestIndex::default());
    let (entered, publishing) = tokio::sync::oneshot::channel();
    let (release, wait) = mpsc::channel();
    *index.put_gate.lock().unwrap() = Some((entered, wait));
    let core = open(dir.path(), index.clone(), config(response(GGUF))).await;
    core.jobs().enter_foreground().await.unwrap();
    let docs = import(
        &core,
        &[("one.pdf", b"%PDF-one"), ("other.pdf", b"%PDF-other")],
        "default",
    )
    .await;
    let id = core
        .vector_libraries()
        .create_library("active", docs.iter().map(select).collect())
        .await
        .unwrap()
        .embed_job
        .unwrap();
    tokio::time::timeout(Duration::from_secs(5), publishing)
        .await
        .unwrap()
        .unwrap();
    let db = rusqlite::Connection::open(dir.path().join("metadata.sqlite3")).unwrap();
    db.execute_batch("CREATE TABLE observed_cancellation (cancelled INTEGER NOT NULL);
        CREATE TRIGGER observe_cancellation AFTER UPDATE ON jobs WHEN NEW.id LIKE 'embed-%'
        BEGIN INSERT INTO observed_cancellation VALUES (json_extract(NEW.payload, '$.cancelled')); END;").unwrap();
    core.jobs().cancel_job(&id).await.unwrap();
    release.send(()).unwrap();
    assert_eq!(
        result(&core, &id).await,
        JobResult::Embed {
            failed_docs: vec![docs[1].clone()]
        }
    );
    assert_eq!(
        core.jobs().get_job(&id).await.unwrap().state.status.code,
        status::CANCELLED
    );
    assert_eq!(index.vector_profiles(&docs[0]).unwrap().len(), 1);
    assert!(index.vector_profiles(&docs[1]).unwrap().is_empty());
    let writes = db
        .prepare("SELECT cancelled FROM observed_cancellation ORDER BY rowid")
        .unwrap()
        .query_map([], |row| row.get::<_, bool>(0))
        .unwrap()
        .collect::<rusqlite::Result<Vec<_>>>()
        .unwrap();
    assert!(writes.len() >= 2);
    assert!(writes.iter().all(|cancelled| *cancelled), "{writes:?}");
}
