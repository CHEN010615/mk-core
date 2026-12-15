#[path = "support/chat.rs"]
mod chat;
mod support;

use mk_domain::{
    AdapterError, Config, Core, FileSource, FolderSource, JobKind, JobResult, MemberSelection,
    ModelCatalogEntry, SourceResolver,
};
use mk_ports::{
    fake::{FakeDownload, FakeDownloader, FakeEmbedder, FakePage, FakePdf, FakePdfExtractor},
    status, CancelToken, CharBox, DocId, DocSet, Embedder, EmbedderFactory, EmbeddingProfile,
    IndexStore, ModelDescriptor, PageGeometry, PageText, PortError, Rect, Vector,
};
use sha2::{Digest, Sha256};
use std::{
    collections::BTreeMap,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    sync::{
        atomic::{AtomicU64, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};
use support::{embedding, TestIndex, GGUF, URL};
use tokio::sync::oneshot;

const SOURCE_ID: &str = "test";
const TARGET_ID: &str = "target";
const TARGET_URL: &str = "https://models.example/target";
const TARGET_GGUF: &[u8] = b"verified target model bytes";
const WAIT: Duration = Duration::from_secs(10);

struct Resolver;

impl SourceResolver for Resolver {
    fn resolve_file(&self, _: &str) -> Result<Box<dyn FileSource>, AdapterError> {
        unreachable!("fixture inputs have no persistent token")
    }
    fn resolve_folder(&self, _: &str) -> Result<Box<dyn FolderSource>, AdapterError> {
        unreachable!("fixture imports individual files")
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

#[derive(Clone, Default)]
struct Probe {
    gates: Arc<Mutex<BTreeMap<&'static str, BatchGate>>>,
    paths: Arc<Mutex<BTreeMap<String, PathBuf>>>,
}

struct BatchGate {
    remaining: usize,
    entered: oneshot::Sender<()>,
    release: mpsc::Receiver<()>,
}

impl Probe {
    fn gate(&self, model: &'static str, batch: usize) -> (oneshot::Receiver<()>, mpsc::Sender<()>) {
        let (entered, wait) = oneshot::channel();
        let (release, blocking) = mpsc::channel();
        let previous = self.gates.lock().unwrap().insert(
            model,
            BatchGate {
                remaining: batch,
                entered,
                release: blocking,
            },
        );
        assert!(previous.is_none(), "fixture has one gate per model");
        (wait, release)
    }
}

impl EmbedderFactory for Probe {
    fn load(
        &self,
        descriptor: &ModelDescriptor,
        file: &Path,
    ) -> mk_ports::Result<Arc<dyn Embedder>> {
        let model = &descriptor.profile.model_id;
        let expected = match model.as_str() {
            SOURCE_ID => GGUF,
            TARGET_ID => TARGET_GGUF,
            _ => unreachable!("fixture only registers source and target"),
        };
        assert_eq!(std::fs::read(file).unwrap(), expected);
        self.paths
            .lock()
            .unwrap()
            .insert(model.clone(), file.to_owned());
        Ok(Arc::new(GatedEmbedder {
            fake: FakeEmbedder::new(descriptor.profile.clone()),
            probe: self.clone(),
        }))
    }
}

struct GatedEmbedder {
    fake: FakeEmbedder,
    probe: Probe,
}

impl Embedder for GatedEmbedder {
    fn profile(&self) -> EmbeddingProfile {
        self.fake.profile()
    }

    fn embed_documents(
        &self,
        texts: &[&str],
        cancel: &CancelToken,
    ) -> mk_ports::Result<Vec<Vector>> {
        let profile = self.fake.profile();
        let model = profile.model_id.as_str();
        let gate = {
            let mut gates = self.probe.gates.lock().unwrap();
            if let Some(gate) = gates.get_mut(model) {
                gate.remaining -= 1;
                if gate.remaining == 0 {
                    gates.remove(model)
                } else {
                    None
                }
            } else {
                None
            }
        };
        if let Some(gate) = gate {
            gate.entered.send(()).expect("fixture waits for this batch");
            gate.release
                .recv_timeout(WAIT)
                .expect("fixture releases the batch");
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

struct Fixture {
    core: Core,
    index: Arc<TestIndex>,
    probe: Probe,
    source: EmbeddingProfile,
    target: EmbeddingProfile,
    space: Arc<AtomicU64>,
    _dir: tempfile::TempDir,
}

impl Fixture {
    async fn new(target: FakeDownload) -> Self {
        Self::with_index(target, TestIndex::default()).await
    }

    async fn with_index(target: FakeDownload, index: TestIndex) -> Self {
        let dir = tempfile::tempdir().unwrap();
        let index = Arc::new(index);
        let probe = Probe::default();
        let sources =
            FakeDownloader::new([(URL.into(), response(GGUF)), (TARGET_URL.into(), target)]);
        let mut config = embedding(Arc::new(probe.clone()), Arc::new(sources));
        let mut target = ModelCatalogEntry {
            descriptor: config.catalog[0].descriptor.clone(),
            download_size: TARGET_GGUF.len() as u64,
            languages: config.catalog[0].languages.clone(),
            is_default: false,
        };
        target.descriptor.profile.model_id = TARGET_ID.into();
        target.descriptor.profile.model_sha256 = Sha256::digest(TARGET_GGUF).into();
        target.descriptor.profile.dimensions = NonZeroUsize::new(3).unwrap();
        target.descriptor.name = "Target model".into();
        target.descriptor.download_urls = vec![TARGET_URL.into()];
        let source = config.catalog[0].descriptor.profile.clone();
        let target_profile = target.descriptor.profile.clone();
        config.catalog.push(target);
        let space = Arc::new(AtomicU64::new(u64::MAX));
        let available = space.clone();
        config.available_space = Arc::new(move |_| Ok(available.load(Ordering::Relaxed)));

        let core = Core::open(
            Config {
                data_dir: dir.path().to_owned(),
                chat_client: chat::client(),
                max_threads: 2,
                embedding: config,
            },
            Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![
                page("first"),
                page("second"),
            ]))),
            index.clone(),
            Arc::new(Resolver),
        )
        .await
        .unwrap();
        core.jobs().enter_foreground().await.unwrap();

        Self {
            core,
            index,
            probe,
            source,
            target: target_profile,
            space,
            _dir: dir,
        }
    }

    async fn import(&self, files: &[(&'static str, &'static [u8])]) -> Vec<DocId> {
        let id = self
            .core
            .documents()
            .import_files(
                files
                    .iter()
                    .map(|(name, bytes)| Box::new(Input(name, Some(bytes))) as Box<dyn FileSource>)
                    .collect(),
                "default",
            )
            .await
            .unwrap();
        let (code, JobResult::Import { items }) = finished(&self.core, &id).await else {
            panic!("expected import result");
        };
        assert_eq!(code, status::OK);
        items
            .into_iter()
            .map(|item| item.outcome.doc_id.unwrap())
            .collect()
    }

    async fn ready_library(&self, docs: &[DocId]) -> String {
        let change = self
            .core
            .vector_libraries()
            .create_library("library", docs.iter().map(select).collect())
            .await
            .unwrap();
        assert_eq!(
            finished(&self.core, change.embed_job.as_deref().unwrap()).await,
            (
                status::OK,
                JobResult::Embed {
                    failed_docs: vec![]
                },
            )
        );
        change.library.id
    }

    async fn current_id(&self) -> String {
        self.core
            .embedding_models()
            .current_model()
            .await
            .unwrap()
            .id
    }

    async fn target_download_id(&self) -> String {
        self.core
            .jobs()
            .list_jobs()
            .await
            .unwrap()
            .into_iter()
            .find_map(|job| match job.kind {
                JobKind::DownloadModel { model_id } if model_id == TARGET_ID => Some(job.id),
                _ => None,
            })
            .expect("switch schedules a visible target download")
    }

    fn profiles(&self, doc: &DocId) -> Vec<EmbeddingProfile> {
        self.index.vector_profiles(doc).unwrap()
    }
}

fn response(bytes: &[u8]) -> FakeDownload {
    FakeDownload::Response {
        chunks: vec![Ok(bytes.to_vec())],
        supports_range: true,
        total: Some(bytes.len() as u64),
    }
}

fn select(doc: &DocId) -> MemberSelection {
    MemberSelection::Document { id: doc.clone() }
}

async fn finished(core: &Core, id: &str) -> (u32, JobResult) {
    let stream = core.jobs().watch_job(id);
    tokio::time::timeout(WAIT, async { while stream.next().await.is_some() {} })
        .await
        .expect("fixture job did not reach a terminal state");
    let jobs = core.jobs();
    (
        jobs.get_job(id).await.unwrap().state.status.code,
        jobs.job_result(id).await.unwrap(),
    )
}

async fn reached(gate: oneshot::Receiver<()>) {
    tokio::time::timeout(WAIT, gate)
        .await
        .expect("fixture batch never entered")
        .unwrap();
}

#[tokio::test]
async fn estimate_counts_retained_vectors_and_rejections_leave_no_jobs() {
    let fixture = Fixture::new(response(TARGET_GGUF)).await;
    let docs = fixture.import(&[("one.pdf", b"%PDF-one")]).await;
    let library = fixture.ready_library(&docs).await;
    fixture
        .core
        .vector_libraries()
        .remove_members(&library, &docs)
        .await
        .unwrap();
    let models = fixture.core.embedding_models();
    let before = fixture.core.jobs().list_jobs().await.unwrap();

    let estimate = models.estimate_switch(TARGET_ID).await.unwrap();
    assert_eq!(estimate.docs_to_embed, 1);
    assert_eq!(estimate.download_bytes, TARGET_GGUF.len() as i64);
    let chunks = fixture.index.document_chunks(&docs[0]).unwrap().len();
    let vector_values = i64::try_from(chunks * fixture.target.dimensions.get()).unwrap();
    let index_bytes = vector_values;
    let staging_bytes = vector_values * i64::try_from(size_of::<f32>()).unwrap();
    assert!(estimate.extra_storage_bytes >= estimate.download_bytes + index_bytes + staging_bytes);
    assert_eq!(
        models.switch_model(SOURCE_ID).await.unwrap_err().code,
        status::INVALID_ARGUMENT
    );

    fixture
        .space
        .store((estimate.extra_storage_bytes - 1) as u64, Ordering::Relaxed);
    assert_eq!(
        models.switch_model(TARGET_ID).await.unwrap_err().code,
        status::STORAGE_FULL
    );
    assert_eq!(fixture.core.jobs().list_jobs().await.unwrap(), before);
    assert_eq!(fixture.current_id().await, SOURCE_ID);
    assert_eq!(
        fixture.profiles(&docs[0]),
        std::slice::from_ref(&fixture.source)
    );
}

#[tokio::test]
async fn downloaded_target_replaces_the_current_profile_and_conflicts_while_queued() {
    let fixture = Fixture::new(response(TARGET_GGUF)).await;
    let docs = fixture
        .import(&[
            ("one.pdf", b"%PDF-one"),
            ("unselected.pdf", b"%PDF-unselected"),
        ])
        .await;
    fixture.ready_library(&docs[..1]).await;
    fixture.core.jobs().enter_background().await.unwrap();
    let models = fixture.core.embedding_models();

    let switch = models.switch_model(TARGET_ID).await.unwrap();
    let download = fixture.target_download_id().await;
    assert_ne!(switch, download);
    assert_eq!(
        models.switch_model(TARGET_ID).await.unwrap_err().code,
        status::JOB_CONFLICT
    );
    assert_eq!(fixture.current_id().await, SOURCE_ID);
    assert_eq!(
        fixture.profiles(&docs[0]),
        std::slice::from_ref(&fixture.source)
    );

    fixture.core.jobs().enter_foreground().await.unwrap();
    assert_eq!(
        finished(&fixture.core, &download).await,
        (status::OK, JobResult::DownloadModel)
    );
    assert_eq!(
        finished(&fixture.core, &switch).await,
        (status::OK, JobResult::SwitchModel)
    );
    assert_eq!(fixture.current_id().await, TARGET_ID);
    assert_eq!(
        fixture.profiles(&docs[0]),
        std::slice::from_ref(&fixture.target)
    );
    assert!(fixture.profiles(&docs[1]).is_empty());

    let files = fixture.probe.paths.lock().unwrap();
    assert!(
        !files[SOURCE_ID].exists(),
        "the source GGUF should be removed after switching"
    );
    assert_eq!(std::fs::read(&files[TARGET_ID]).unwrap(), TARGET_GGUF);
}

#[tokio::test]
async fn target_download_failure_keeps_the_source_model_and_vectors() {
    let prefix = &TARGET_GGUF[..4];
    let fixture = Fixture::new(FakeDownload::Response {
        chunks: vec![Ok(prefix.to_vec()), Err(PortError::NetworkUnavailable)],
        supports_range: true,
        total: Some(TARGET_GGUF.len() as u64),
    })
    .await;
    let docs = fixture.import(&[("one.pdf", b"%PDF-one")]).await;
    fixture.ready_library(&docs).await;

    let switch = fixture
        .core
        .embedding_models()
        .switch_model(TARGET_ID)
        .await
        .unwrap();
    let download = fixture.target_download_id().await;
    assert_eq!(
        finished(&fixture.core, &download).await,
        (status::NETWORK_UNAVAILABLE, JobResult::DownloadModel)
    );
    assert_eq!(
        finished(&fixture.core, &switch).await,
        (status::MODEL_DOWNLOAD_FAILED, JobResult::SwitchModel)
    );
    assert_eq!(fixture.current_id().await, SOURCE_ID);
    assert_eq!(
        fixture.profiles(&docs[0]),
        std::slice::from_ref(&fixture.source)
    );
    assert!(fixture.probe.paths.lock().unwrap()[SOURCE_ID].exists());
    let cancel = CancelToken::new();
    let query = FakeEmbedder::new(fixture.source.clone())
        .embed_query("first", &cancel)
        .unwrap();
    let scope: DocSet = docs.iter().cloned().collect();
    let hits = fixture
        .index
        .search_vector(&fixture.source, &query, 1, &scope, &cancel)
        .unwrap();
    assert_eq!(hits[0].chunk.doc_id, docs[0]);
    let estimate = fixture
        .core
        .embedding_models()
        .estimate_switch(TARGET_ID)
        .await
        .unwrap();
    assert_eq!(
        estimate.download_bytes,
        (TARGET_GGUF.len() - prefix.len()) as i64
    );
}

#[tokio::test]
async fn precommit_cancel_cleans_an_already_published_target_document_only() {
    let fixture = Fixture::new(response(TARGET_GGUF)).await;
    let docs = fixture
        .import(&[("one.pdf", b"%PDF-one"), ("two.pdf", b"%PDF-two")])
        .await;
    fixture.ready_library(&docs).await;
    // Two one-chunk batches per document. The third target batch starts after one target document is published.
    let (entered, release) = fixture.probe.gate(TARGET_ID, 3);
    let switch = fixture
        .core
        .embedding_models()
        .switch_model(TARGET_ID)
        .await
        .unwrap();
    reached(entered).await;
    assert_eq!(fixture.current_id().await, SOURCE_ID);
    assert_eq!(
        docs.iter()
            .filter(|doc| fixture.profiles(doc).contains(&fixture.target))
            .count(),
        1
    );

    fixture.core.jobs().cancel_job(&switch).await.unwrap();
    release.send(()).unwrap();
    assert_eq!(
        finished(&fixture.core, &switch).await,
        (status::CANCELLED, JobResult::SwitchModel)
    );
    assert_eq!(fixture.current_id().await, SOURCE_ID);
    for doc in docs {
        assert_eq!(
            fixture.profiles(&doc),
            std::slice::from_ref(&fixture.source)
        );
    }
    let files = fixture.probe.paths.lock().unwrap();
    assert!(files[SOURCE_ID].exists());
    assert!(
        files[TARGET_ID].exists(),
        "the verified target can be reused"
    );
}

#[tokio::test]
async fn new_member_preempts_switch_at_a_batch_boundary_and_joins_target_profile() {
    let fixture = Fixture::new(response(TARGET_GGUF)).await;
    let docs = fixture
        .import(&[("one.pdf", b"%PDF-one"), ("two.pdf", b"%PDF-two")])
        .await;
    let library = fixture.ready_library(&docs[..1]).await;

    let (target_entered, release_target) = fixture.probe.gate(TARGET_ID, 1);
    let (source_entered, release_source) = fixture.probe.gate(SOURCE_ID, 1);
    let switch = fixture
        .core
        .embedding_models()
        .switch_model(TARGET_ID)
        .await
        .unwrap();
    reached(target_entered).await;
    let change = fixture
        .core
        .vector_libraries()
        .add_members(&library, vec![select(&docs[1])])
        .await
        .unwrap();
    let embed = change.embed_job.unwrap();
    release_target.send(()).unwrap();
    reached(source_entered).await;

    let during = fixture.core.jobs().get_job(&switch).await.unwrap();
    assert_eq!(during.state.status.code, status::PAUSED_PREEMPTED);
    assert_eq!(
        during.progress.done, 1,
        "the in-flight target batch is saved before yielding"
    );
    assert_eq!(fixture.current_id().await, SOURCE_ID);

    release_source.send(()).unwrap();
    assert_eq!(
        finished(&fixture.core, &embed).await,
        (
            status::OK,
            JobResult::Embed {
                failed_docs: vec![]
            }
        )
    );
    assert_eq!(
        finished(&fixture.core, &switch).await,
        (status::OK, JobResult::SwitchModel)
    );
    assert_eq!(fixture.current_id().await, TARGET_ID);
    for doc in docs {
        assert_eq!(
            fixture.profiles(&doc),
            std::slice::from_ref(&fixture.target)
        );
    }
}

const SOURCE_SECOND: &str = "https://models.example/test-second";
const TARGET_SECOND: &str = "https://models.example/target-second";
const PARTIAL_BYTES: usize = 4;

#[tokio::test]
async fn switching_shared_sha_after_partial_on_source_second_mirror() {
    switch_after_partial(&[TARGET_URL], &[(TARGET_URL, 0)]).await;
}

#[tokio::test]
async fn switching_shared_sha_at_same_mirror_position_starts_from_zero() {
    switch_after_partial(
        &[TARGET_URL, TARGET_SECOND],
        &[(TARGET_URL, 0), (TARGET_SECOND, 0)],
    )
    .await;
}

#[tokio::test]
async fn switching_shared_sha_with_reordered_mirror_resumes_the_same_url() {
    switch_after_partial(&[SOURCE_SECOND], &[(SOURCE_SECOND, PARTIAL_BYTES as u64)]).await;
}

struct MirrorRequests {
    fake: FakeDownloader,
    requests: Mutex<Vec<(String, u64)>>,
}

impl mk_ports::Downloader for MirrorRequests {
    fn download(
        &self,
        url: &str,
        dest: &Path,
        progress: &mut dyn FnMut(u64, Option<u64>),
        cancel: &CancelToken,
    ) -> mk_ports::Result<()> {
        let offset = match std::fs::metadata(dest) {
            Ok(file) => file.len(),
            Err(error) if error.kind() == std::io::ErrorKind::NotFound => 0,
            Err(error) => return Err(PortError::Io(error.kind())),
        };
        self.requests.lock().unwrap().push((url.to_owned(), offset));
        self.fake.download(url, dest, progress, cancel)
    }
}

async fn open_shared_sha(
    dir: &Path,
    downloader: Arc<dyn mk_ports::Downloader>,
    target_urls: &[&str],
) -> Core {
    let mut settings = embedding(Arc::new(mk_ports::fake::FakeEmbedderFactory), downloader);
    settings.catalog[0]
        .descriptor
        .download_urls
        .push(SOURCE_SECOND.into());
    let mut target = settings.catalog[0].descriptor.clone();
    target.profile.model_id = TARGET_ID.into();
    target.download_urls = target_urls.iter().map(|url| (*url).into()).collect();
    settings.catalog.push(ModelCatalogEntry {
        descriptor: target,
        download_size: GGUF.len() as u64,
        languages: vec![],
        is_default: false,
    });
    Core::open(
        Config {
            data_dir: dir.to_owned(),
            chat_client: chat::client(),
            max_threads: 2,
            embedding: settings,
        },
        Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![page("first")]))),
        Arc::new(TestIndex::default()),
        Arc::new(Resolver),
    )
    .await
    .unwrap()
}

async fn switch_after_partial(
    target_urls: &'static [&'static str],
    expected_requests: &[(&str, u64)],
) {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().to_owned();
    tokio::task::spawn_blocking(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        runtime.block_on(async {
            let downloader = FakeDownloader::new([
                (
                    URL.into(),
                    FakeDownload::Error(PortError::NetworkUnavailable),
                ),
                (
                    SOURCE_SECOND.into(),
                    FakeDownload::Response {
                        chunks: vec![
                            Ok(GGUF[..PARTIAL_BYTES].to_vec()),
                            Err(PortError::NetworkUnavailable),
                        ],
                        supports_range: true,
                        total: Some(GGUF.len() as u64),
                    },
                ),
            ]);
            let core = open_shared_sha(&path, Arc::new(downloader), target_urls).await;
            core.jobs().enter_foreground().await.unwrap();
            let job = core
                .embedding_models()
                .download_current()
                .await
                .unwrap()
                .unwrap();
            assert_eq!(finished(&core, &job).await.0, status::NETWORK_UNAVAILABLE);
        });
    })
    .await
    .unwrap();

    let (healthy_url, expected_offset) = *expected_requests.last().unwrap();
    let downloader = Arc::new(MirrorRequests {
        fake: FakeDownloader::new(target_urls.iter().map(|url| {
            let response = if *url == healthy_url {
                response(GGUF)
            } else {
                FakeDownload::Error(PortError::NetworkUnavailable)
            };
            ((*url).into(), response)
        })),
        requests: Mutex::new(Vec::new()),
    });
    let core = open_shared_sha(dir.path(), downloader.clone(), target_urls).await;
    let models = core.embedding_models();
    assert_eq!(
        models
            .estimate_switch(TARGET_ID)
            .await
            .unwrap()
            .download_bytes,
        GGUF.len() as i64 - expected_offset as i64
    );
    let switch = models.switch_model(TARGET_ID).await.unwrap();
    let jobs = core.jobs();
    let download = jobs
        .list_jobs()
        .await
        .unwrap()
        .into_iter()
        .find(
            |job| matches!(&job.kind, JobKind::DownloadModel { model_id } if model_id == TARGET_ID),
        )
        .unwrap();
    assert_eq!(download.progress.done, expected_offset as i64);
    core.jobs().enter_foreground().await.unwrap();
    assert_eq!(
        finished(&core, &download.id).await,
        (status::OK, JobResult::DownloadModel)
    );
    assert_eq!(
        finished(&core, &switch).await,
        (status::OK, JobResult::SwitchModel)
    );
    assert_eq!(models.current_model().await.unwrap().id, TARGET_ID);
    assert_eq!(
        *downloader.requests.lock().unwrap(),
        expected_requests
            .iter()
            .map(|(url, offset)| ((*url).into(), *offset))
            .collect::<Vec<_>>()
    );
    let paths: Vec<_> = std::fs::read_dir(dir.path().join("models"))
        .unwrap()
        .map(|file| file.unwrap().path())
        .collect();
    assert_eq!(paths.len(), 1);
    assert_eq!(std::fs::read(&paths[0]).unwrap(), GGUF);
}

#[tokio::test]
async fn switch_keeps_old_search_alive_through_commit() {
    let (entered, wait) = oneshot::channel();
    let (release, resume) = mpsc::channel();
    let gate = Mutex::new(Some((entered, resume)));
    let f = Fixture::with_index(
        response(TARGET_GGUF),
        TestIndex {
            searched: Some(Box::new(move |route, model, _, _, _, hits| {
                if route == mk_ports::HitKind::Vector {
                    assert!(!hits.is_empty());
                    if model == SOURCE_ID {
                        let (entered, resume) = gate.lock().unwrap().take().unwrap();
                        entered.send(()).unwrap();
                        resume.recv_timeout(WAIT).unwrap();
                    } else {
                        assert_eq!(model, TARGET_ID);
                    }
                }
                Ok(())
            })),
            ..Default::default()
        },
    )
    .await;
    let docs = f.import(&[("A.pdf", b"%PDF-A")]).await;
    let lib = f.ready_library(&docs).await;
    let search = f.core.search();
    let old_lib = lib.clone();
    let old = tokio::spawn(async move { search.search(&old_lib, "query", 5).await });
    reached(wait).await;
    let changes = f.core.watch_changes();
    let switch = f
        .core
        .embedding_models()
        .switch_model(TARGET_ID)
        .await
        .unwrap();
    tokio::time::timeout(WAIT, async {
        while f.current_id().await != TARGET_ID {
            changes.next().await.unwrap();
        }
    })
    .await
    .unwrap();
    assert!(f.profiles(&docs[0]).contains(&f.source));
    let new = f.core.search().search(&lib, "query", 5).await.unwrap();
    assert_eq!(new.coverage.semantic_docs, 1);
    release.send(()).unwrap();
    assert_eq!(old.await.unwrap().unwrap().coverage.semantic_docs, 1);
    assert_eq!(finished(&f.core, &switch).await.0, status::OK);
    assert_eq!(f.profiles(&docs[0]), [f.target]);
}
