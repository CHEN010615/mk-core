mod support;

use mk_domain::{
    AdapterError, Config, Core, DocumentQuery, DocumentSort, FileSource, FolderSource,
    ImportOutcome, JobEvent, PageRequest, SourceResolver, Status,
};
use mk_ports::fake::{
    FakeDownloader, FakeEmbedderFactory, FakeIndexStore, FakePage, FakePdf, FakePdfExtractor,
};
use mk_ports::{status, CharBox, IndexStore, PageGeometry, PageText, Rect};
use std::sync::{Arc, Mutex};
use std::time::Duration;

const BOX: Rect = Rect {
    x: 10.,
    y: 30.,
    width: 3.,
    height: 4.,
};
const GENERATED: Rect = Rect {
    x: 0.,
    y: 0.,
    width: 0.,
    height: 0.,
};

fn page(text: &str) -> FakePage {
    FakePage {
        geometry: PageGeometry {
            media_box: BOX,
            crop_box: BOX,
            rotation: 0,
        },
        text: PageText {
            text: text.into(),
            chars: text
                .chars()
                .enumerate()
                .map(|(offset, ch)| CharBox {
                    offset,
                    loose_box: if ch == '\n' { GENERATED } else { BOX },
                })
                .collect(),
        },
    }
}

#[derive(Default)]
struct Resolver(Mutex<Vec<String>>);

impl SourceResolver for Resolver {
    fn resolve_file(&self, token: &str) -> Result<Box<dyn FileSource>, AdapterError> {
        if token != "live" {
            return Err(AdapterError {
                code: status::FILE_PERMISSION_DENIED,
            });
        }
        Ok(Box::new(Input::new(
            "reopened.pdf",
            b"%PDF-resumed",
            None,
            Arc::default(),
        )))
    }
    fn resolve_folder(&self, _: &str) -> Result<Box<dyn FolderSource>, AdapterError> {
        Err(AdapterError {
            code: status::NOT_FOUND,
        })
    }
    fn release(&self, token: &str) {
        self.0.lock().unwrap().push(token.to_owned());
    }
}

struct Input {
    name: String,
    bytes: &'static [u8],
    offset: usize,
    token: Option<&'static str>,
    finished: Arc<Mutex<Vec<String>>>,
}

impl Input {
    fn new(
        name: &str,
        bytes: &'static [u8],
        token: Option<&'static str>,
        finished: Arc<Mutex<Vec<String>>>,
    ) -> Self {
        Self {
            name: name.into(),
            bytes,
            offset: 0,
            token,
            finished,
        }
    }
}
impl FileSource for Input {
    fn name(&self) -> String {
        self.name.clone()
    }
    fn size(&self) -> Option<i64> {
        None
    }
    fn persistent_token(&self) -> Option<String> {
        self.token.map(str::to_owned)
    }
    fn read(&mut self, max_len: i32) -> Result<Vec<u8>, AdapterError> {
        let end = (self.offset + 2.min(max_len as usize)).min(self.bytes.len());
        let result = self.bytes[self.offset..end].to_owned();
        self.offset = end;
        Ok(result)
    }
    fn finish(&mut self) {
        self.finished.lock().unwrap().push(self.name.clone());
    }
}

fn unused_embedding() -> mk_domain::EmbeddingConfig {
    support::embedding(
        Arc::new(FakeEmbedderFactory),
        Arc::new(FakeDownloader::new([])),
    )
}

async fn open(
    dir: &tempfile::TempDir,
    pages: Vec<FakePage>,
    index: Arc<FakeIndexStore>,
    resolver: Arc<Resolver>,
) -> Core {
    Core::open(
        Config {
            data_dir: dir.path().to_owned(),
            max_threads: 2,
            embedding: unused_embedding(),
        },
        Arc::new(FakePdfExtractor::new(FakePdf::Pages(pages))),
        index,
        resolver,
    )
    .await
    .unwrap()
}

async fn finish(core: &Core, id: &str) -> Vec<mk_domain::ImportItem> {
    let stream = core.jobs().watch_job(id);
    tokio::time::timeout(Duration::from_secs(5), async {
        while stream.next().await.is_some() {}
    })
    .await
    .expect("job must finish");
    let mk_domain::JobResult::Import { items } = core.jobs().job_result(id).await.unwrap() else {
        panic!("expected import result");
    };
    items
}

#[tokio::test]
async fn copies_then_imports_once_and_keeps_pdf_and_scalar_coordinates() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let resolver = Arc::new(Resolver::default());
    let core = open(
        &dir,
        vec![page("𠀀é\n中"), page("\t\u{2003}\n"), page("你好。")],
        index.clone(),
        resolver.clone(),
    )
    .await;
    let changes = core.watch_changes();
    let group = core.groups().create_group("  学习  ").await.unwrap();
    assert_eq!(
        core.groups().create_group("学习").await.unwrap_err().code,
        status::NAME_CONFLICT
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), changes.next())
            .await
            .unwrap(),
        Some(mk_domain::DataChange::Groups)
    );
    let closed = Arc::default();
    let id = core
        .documents()
        .import_files(
            vec![
                Box::new(Input::new(
                    "bad.pdf",
                    b"%not-pdf",
                    Some("bad"),
                    Arc::clone(&closed),
                )),
                Box::new(Input::new(
                    "first.pdf",
                    b"%PDF-body",
                    Some("first"),
                    Arc::clone(&closed),
                )),
                Box::new(Input::new(
                    "again.pdf",
                    b"%PDF-body",
                    Some("again"),
                    Arc::clone(&closed),
                )),
            ],
            &group.id,
        )
        .await
        .unwrap();
    core.jobs().enter_foreground().await.unwrap();
    let result = finish(&core, &id).await;
    assert_eq!(result[0].outcome.status.code, status::NOT_PDF);
    assert_eq!(result[1].outcome.status.code, status::OK);
    let doc_id = result[1].outcome.doc_id.as_ref().unwrap();
    assert_eq!(result[2].outcome.status.code, status::ALREADY_EXISTS);
    assert_eq!(result[2].outcome.existing_doc_id.as_ref(), Some(doc_id));
    assert_eq!(result[2].outcome.existing_name.as_deref(), Some("first"));
    assert!(result[0].outcome.doc_id.is_none());
    assert!(result[1].outcome.existing_doc_id.is_none());
    assert!(result[2].outcome.doc_id.is_none());
    assert_eq!(
        *closed.lock().unwrap(),
        ["bad.pdf", "first.pdf", "again.pdf"]
    );
    assert_eq!(*resolver.0.lock().unwrap(), ["bad", "first", "again"]);
    let chunks = index.document_chunks(doc_id).unwrap();
    assert_eq!(chunks.len(), 2);
    assert_eq!(
        (chunks[0].char_range.clone(), chunks[1].char_range.clone()),
        (0..5, 0..3)
    );
    assert!(chunks[0].id.0.ends_with(":1:0"));
    assert_eq!(chunks[1].page, 2);
    assert!(chunks[1].id.0.ends_with(":1:8"));
    assert_eq!(chunks[0].line_rects, [BOX, BOX]);
    let path = core.documents().pdf_file_path(doc_id).await.unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), b"%PDF-body");
    let matching = core
        .documents()
        .list_documents(
            DocumentQuery {
                group_id: Some(group.id.clone()),
                name_contains: Some("FIRST".into()),
                sort: DocumentSort::NameAsc,
            },
            PageRequest {
                cursor: None,
                limit: 1,
            },
        )
        .await
        .unwrap();
    assert_eq!(matching.items[0].id, *doc_id);
    assert_eq!(matching.items[0].page_count, 3);
    let embedding = &matching.items[0].embedding;
    assert_eq!(embedding.status.code, status::NOT_STARTED);
    assert!(embedding.done_chunks.is_none());
    assert!(embedding.total_chunks.is_none());
    core.groups().delete_group(&group.id).await.unwrap();
    assert!(core.groups().list_groups().await.unwrap()[0].is_default);
    assert_ne!(
        core.documents()
            .get_document(doc_id)
            .await
            .unwrap()
            .group_id,
        group.id
    );
    core.documents()
        .delete_documents(std::slice::from_ref(doc_id))
        .await
        .unwrap();
    assert!(!path.exists());
    assert!(index.document_chunks(doc_id).is_err());
    core.jobs().enter_background().await.unwrap();
    drop(core);
    let core = open(&dir, vec![], index, resolver).await;
    assert_eq!(finish(&core, &id).await, result);
    core.jobs().dismiss_job(&id).await.unwrap();
    assert!(core.jobs().list_jobs().await.unwrap().is_empty());
}

#[tokio::test]
async fn reopened_jobs_wait_for_foreground_and_classify_unavailable_sources() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let resolver = Arc::new(Resolver::default());
    let core = open(&dir, vec![page("First")], index.clone(), resolver.clone()).await;
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let closed = Arc::default();
    let id = core
        .documents()
        .import_files(
            vec![
                Box::new(Input::new(
                    "offline.pdf",
                    b"%PDF-local",
                    None,
                    Arc::clone(&closed),
                )),
                Box::new(Input::new(
                    "expired.pdf",
                    b"%PDF-old",
                    Some("old"),
                    Arc::clone(&closed),
                )),
                Box::new(Input::new(
                    "reopened.pdf",
                    b"%PDF-resumed",
                    Some("live"),
                    Arc::clone(&closed),
                )),
            ],
            &group.id,
        )
        .await
        .unwrap();
    core.jobs().enter_background().await.unwrap();
    drop(core);
    tokio::time::timeout(Duration::from_secs(2), async {
        while closed.lock().unwrap().len() != 3 {
            tokio::task::yield_now().await;
        }
    })
    .await
    .expect("source closure is dispatched to the blocking pool");
    let core = open(&dir, vec![page("First")], index, resolver.clone()).await;
    assert_eq!(
        core.jobs().get_job(&id).await.unwrap().state.status.code,
        status::PAUSED_BACKGROUND
    );
    assert_eq!(
        core.jobs().job_result(&id).await.unwrap_err().code,
        status::JOB_NOT_FINISHED
    );
    let observation = core.jobs().watch_job(&id);
    observation.cancel();
    assert!(matches!(
        observation.next().await,
        Some(JobEvent::StateChanged { .. })
    ));
    assert!(matches!(
        observation.next().await,
        Some(JobEvent::ProgressChanged { .. })
    ));
    assert!(observation.next().await.is_none());
    core.jobs().enter_foreground().await.unwrap();
    let items = finish(&core, &id).await;
    assert_eq!(items[0].outcome.status.code, status::SOURCE_GONE);
    assert_eq!(items[1].outcome.status.code, status::SOURCE_GONE);
    assert_eq!(items[2].outcome.status.code, status::OK);
    assert_eq!(*resolver.0.lock().unwrap(), ["old", "live"]);
}

#[tokio::test]
async fn cancelling_queued_jobs_finishes_sources_and_returns_unprocessed_items() {
    let dir = tempfile::tempdir().unwrap();
    let resolver = Arc::new(Resolver::default());
    let core = open(
        &dir,
        vec![page("First")],
        Arc::new(FakeIndexStore::default()),
        resolver.clone(),
    )
    .await;
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let closed = Arc::default();
    let id = core
        .documents()
        .import_files(
            vec![Box::new(Input::new(
                "unused.pdf",
                b"%PDF-unused",
                Some("live"),
                Arc::clone(&closed),
            ))],
            &group.id,
        )
        .await
        .unwrap();
    core.jobs().cancel_job(&id).await.unwrap();
    let items = finish(&core, &id).await;
    assert_eq!(items[0].outcome.status.code, status::NOT_PROCESSED);
    assert_eq!(
        core.jobs().get_job(&id).await.unwrap().state.status.code,
        status::CANCELLED
    );
    assert_eq!(*closed.lock().unwrap(), ["unused.pdf"]);
    assert_eq!(*resolver.0.lock().unwrap(), ["live"]);
}

struct FailsOnePage(std::sync::atomic::AtomicBool);

impl mk_ports::PdfExtractor for FailsOnePage {
    fn open(
        &self,
        _source: Arc<dyn mk_ports::ByteSource>,
    ) -> mk_ports::Result<Box<dyn mk_ports::PdfDocument>> {
        Ok(Box::new(PageFailure {
            fails: !self.0.swap(true, std::sync::atomic::Ordering::SeqCst),
        }))
    }
    fn extractor_version(&self) -> u32 {
        1
    }
}

struct PageFailure {
    fails: bool,
}

impl mk_ports::PdfDocument for PageFailure {
    fn page_count(&self) -> u32 {
        2
    }
    fn page_geometry(&self, _: u32) -> mk_ports::Result<PageGeometry> {
        Ok(page("").geometry)
    }
    fn extract_page(&self, number: u32, _: &mk_ports::CancelToken) -> mk_ports::Result<PageText> {
        if self.fails && number == 1 {
            return Err(mk_ports::PortError::PdfCorrupted);
        }
        Ok(page("内容").text)
    }
}

#[tokio::test]
async fn a_failed_page_never_publishes_a_partial_document_or_dedup_id() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let core = Core::open(
        Config {
            data_dir: dir.path().to_owned(),
            max_threads: 2,
            embedding: unused_embedding(),
        },
        Arc::new(FailsOnePage(false.into())),
        index.clone(),
        Arc::new(Resolver::default()),
    )
    .await
    .unwrap();
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let id = core
        .documents()
        .import_files(
            vec![
                Box::new(Input::new(
                    "failed.pdf",
                    b"%PDF-duplicate",
                    None,
                    Arc::default(),
                )),
                Box::new(Input::new(
                    "second.pdf",
                    b"%PDF-duplicate",
                    None,
                    Arc::default(),
                )),
            ],
            &group.id,
        )
        .await
        .unwrap();
    core.jobs().enter_foreground().await.unwrap();
    let items = finish(&core, &id).await;
    assert_eq!(items[0].outcome.status.code, status::PDF_CORRUPTED);
    assert_eq!(items[1].outcome.status.code, status::OK);
    let doc_id = items[1].outcome.doc_id.as_ref().unwrap();
    assert_eq!(
        core.groups().list_groups().await.unwrap()[0].document_count,
        1
    );
    assert_eq!(index.document_chunks(doc_id).unwrap().len(), 2);
    assert_eq!(
        std::fs::read_dir(dir.path().join("pdf")).unwrap().count(),
        1
    );
}

#[tokio::test]
async fn whitespace_on_every_page_rejects_the_whole_pdf() {
    let dir = tempfile::tempdir().unwrap();
    let core = open(
        &dir,
        vec![page(""), page(" \n"), page("\t\u{2003}\r")],
        Arc::new(FakeIndexStore::default()),
        Arc::new(Resolver::default()),
    )
    .await;
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let id = core
        .documents()
        .import_files(
            vec![Box::new(Input::new(
                "empty.pdf",
                b"%PDF-empty",
                None,
                Arc::default(),
            ))],
            &group.id,
        )
        .await
        .unwrap();
    core.jobs().enter_foreground().await.unwrap();
    let items = finish(&core, &id).await;
    assert_eq!(items[0].outcome.status.code, status::PDF_NO_TEXT);
    assert_eq!(
        core.groups().list_groups().await.unwrap()[0].document_count,
        0
    );
    assert_eq!(
        std::fs::read_dir(dir.path().join("pdf")).unwrap().count(),
        0
    );
    assert_eq!(
        std::fs::read_dir(dir.path().join("staging"))
            .unwrap()
            .count(),
        0
    );
}

struct FolderInput {
    finished: Arc<Mutex<Vec<String>>>,
}

impl FolderSource for FolderInput {
    fn name(&self) -> String {
        "folder".into()
    }
    fn list_entries(&mut self) -> Result<Vec<mk_domain::FolderEntry>, AdapterError> {
        Ok(["a/one.pdf", "b/two.pdf"]
            .into_iter()
            .map(|relative_path| mk_domain::FolderEntry {
                relative_path: relative_path.into(),
                size: None,
            })
            .collect())
    }
    fn open_file(&mut self, relative_path: &str) -> Result<Box<dyn FileSource>, AdapterError> {
        Ok(Box::new(Input::new(
            relative_path,
            b"%PDF-folder",
            None,
            self.finished.clone(),
        )))
    }
    fn persistent_token(&self) -> Option<String> {
        Some("tree".into())
    }
    fn finish(&mut self) {
        self.finished.lock().unwrap().push("folder".into());
    }
}

#[tokio::test]
async fn folder_closes_after_child_sources_and_keeps_relative_paths() {
    let dir = tempfile::tempdir().unwrap();
    let resolver = Arc::new(Resolver::default());
    let core = open(
        &dir,
        vec![page("First")],
        Arc::new(FakeIndexStore::default()),
        resolver.clone(),
    )
    .await;
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let finished = Arc::default();
    let id = core
        .documents()
        .import_folder(
            Box::new(FolderInput {
                finished: Arc::clone(&finished),
            }),
            &group.id,
        )
        .await
        .unwrap();
    core.jobs().enter_foreground().await.unwrap();
    let items = finish(&core, &id).await;
    assert_eq!(
        items
            .iter()
            .map(|item| item.relative_path.as_str())
            .collect::<Vec<_>>(),
        ["a/one.pdf", "b/two.pdf"]
    );
    assert_eq!(
        *finished.lock().unwrap(),
        ["a/one.pdf", "b/two.pdf", "folder"]
    );
    assert_eq!(*resolver.0.lock().unwrap(), ["tree"]);
}

#[tokio::test]
async fn cancelling_unlisted_folder_retains_its_unprocessed_result() {
    let dir = tempfile::tempdir().unwrap();
    let core = open(
        &dir,
        vec![page("First")],
        Arc::new(FakeIndexStore::default()),
        Arc::new(Resolver::default()),
    )
    .await;
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let finished = Arc::default();
    let id = core
        .documents()
        .import_folder(
            Box::new(FolderInput {
                finished: Arc::clone(&finished),
            }),
            &group.id,
        )
        .await
        .unwrap();
    core.jobs().cancel_job(&id).await.unwrap();
    let items = finish(&core, &id).await;
    assert_eq!(
        items,
        [mk_domain::ImportItem {
            relative_path: "folder".to_owned(),
            outcome: ImportOutcome {
                status: Status {
                    code: status::NOT_PROCESSED,
                    retryable: false,
                },
                doc_id: None,
                existing_doc_id: None,
                existing_name: None,
            }
        }]
    );
    assert_eq!(*finished.lock().unwrap(), ["folder"]);
}

#[tokio::test]
async fn reopening_discards_staging_left_after_a_committed_result() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let resolver = Arc::new(Resolver::default());
    let core = open(&dir, vec![page("First")], index.clone(), resolver.clone()).await;
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let id = core
        .documents()
        .import_files(
            vec![Box::new(Input::new(
                "one.pdf",
                b"%PDF-one",
                None,
                Arc::default(),
            ))],
            &group.id,
        )
        .await
        .unwrap();
    core.jobs().enter_foreground().await.unwrap();
    let expected = finish(&core, &id).await;
    core.jobs().enter_background().await.unwrap();
    drop(core);
    let orphan = dir.path().join("staging").join(format!("{id}-0.part"));
    std::fs::write(&orphan, b"%PDF-one").unwrap();
    let core = open(&dir, vec![page("First")], index, resolver).await;
    assert_eq!(finish(&core, &id).await, expected);
    assert!(!orphan.exists());
}

fn metadata_trigger(dir: &tempfile::TempDir, name: &str, predicate: &str) {
    let db = rusqlite::Connection::open(dir.path().join("metadata.sqlite3")).unwrap();
    db.execute_batch(&format!(
        "CREATE TRIGGER {name} BEFORE UPDATE ON jobs WHEN {predicate} BEGIN SELECT RAISE(FAIL, 'injected checkpoint write'); END;"
    )).unwrap();
}

#[tokio::test]
async fn a_failed_running_checkpoint_closes_sources_and_releases_permissions_before_terminal() {
    let dir = tempfile::tempdir().unwrap();
    let resolver = Arc::new(Resolver::default());
    let index = Arc::new(FakeIndexStore::default());
    let core = open(&dir, vec![page("First")], index.clone(), resolver.clone()).await;
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let closed = Arc::default();
    let id = core
        .documents()
        .import_files(
            vec![Box::new(Input::new(
                "one.pdf",
                b"%PDF-one",
                Some("live"),
                Arc::clone(&closed),
            ))],
            &group.id,
        )
        .await
        .unwrap();
    metadata_trigger(
        &dir,
        "deny_running",
        &format!(
            "json_extract(new.payload, '$.info.state.status.code') = {}",
            status::RUNNING
        ),
    );
    core.jobs().enter_foreground().await.unwrap();
    let items = finish(&core, &id).await;
    assert_eq!(items[0].outcome.status.code, status::NOT_PROCESSED);
    assert_eq!(
        core.jobs().get_job(&id).await.unwrap().state.status.code,
        status::INTERNAL
    );
    assert_eq!(*closed.lock().unwrap(), ["one.pdf"]);
    assert_eq!(*resolver.0.lock().unwrap(), ["live"]);
    core.jobs().enter_background().await.unwrap();
    drop(core);
    let core = open(&dir, vec![page("First")], index, resolver).await;
    assert_eq!(
        core.jobs().get_job(&id).await.unwrap().state.status.code,
        status::INTERNAL
    );
}

#[tokio::test]
async fn a_failed_success_checkpoint_rolls_back_document_and_pdf() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let core = open(
        &dir,
        vec![page("First")],
        index.clone(),
        Arc::new(Resolver::default()),
    )
    .await;
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let id = core
        .documents()
        .import_files(
            vec![Box::new(Input::new(
                "one.pdf",
                b"%PDF-one",
                None,
                Arc::default(),
            ))],
            &group.id,
        )
        .await
        .unwrap();
    metadata_trigger(
        &dir,
        "deny_imported",
        &format!(
            "json_extract(new.payload, '$.payload.Import.entries[0].phase.Done.status.code') = {}",
            status::OK
        ),
    );
    core.jobs().enter_foreground().await.unwrap();
    let items = finish(&core, &id).await;
    assert_eq!(items[0].outcome.status.code, status::INTERNAL);
    assert_eq!(
        core.groups().list_groups().await.unwrap()[0].document_count,
        0
    );
    assert_eq!(
        std::fs::read_dir(dir.path().join("pdf")).unwrap().count(),
        0
    );
    assert!(index
        .document_chunks(&mk_ports::DocId("doc-0000000000000000002".into()))
        .is_err());
}

struct GatedPdf(Mutex<Option<PdfGate>>);
struct GatedPage(Mutex<Option<PdfGate>>);
type PdfGate = (
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

impl mk_ports::PdfExtractor for GatedPdf {
    fn open(
        &self,
        _source: Arc<dyn mk_ports::ByteSource>,
    ) -> mk_ports::Result<Box<dyn mk_ports::PdfDocument>> {
        Ok(Box::new(GatedPage(Mutex::new(
            self.0.lock().unwrap().take(),
        ))))
    }
    fn extractor_version(&self) -> u32 {
        1
    }
}

impl mk_ports::PdfDocument for GatedPage {
    fn page_count(&self) -> u32 {
        1
    }
    fn page_geometry(&self, _: u32) -> mk_ports::Result<PageGeometry> {
        Ok(page("").geometry)
    }
    fn extract_page(&self, _: u32, cancel: &mk_ports::CancelToken) -> mk_ports::Result<PageText> {
        if let Some((entered, continue_)) = self.0.lock().unwrap().take() {
            entered.send(()).unwrap();
            continue_.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        if cancel.is_cancelled() {
            return Err(mk_ports::PortError::Cancelled);
        }
        Ok(page("Text").text)
    }
}

#[tokio::test]
async fn checkpoint_writes_cannot_clear_an_accepted_cancel_during_extraction() {
    let dir = tempfile::tempdir().unwrap();
    let (entered, extracting) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let core = Core::open(
        Config {
            data_dir: dir.path().to_owned(),
            max_threads: 2,
            embedding: unused_embedding(),
        },
        Arc::new(GatedPdf(Mutex::new(Some((entered, wait))))),
        Arc::new(FakeIndexStore::default()),
        Arc::new(Resolver::default()),
    )
    .await
    .unwrap();
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let id = core
        .documents()
        .import_files(
            vec![Box::new(Input::new(
                "one.pdf",
                b"%PDF-one",
                None,
                Arc::default(),
            ))],
            &group.id,
        )
        .await
        .unwrap();
    metadata_trigger(&dir, "deny_cancel_reset", "json_extract(old.payload, '$.cancelled') = 1 AND json_extract(new.payload, '$.cancelled') = 0");
    core.jobs().enter_foreground().await.unwrap();
    tokio::time::timeout(Duration::from_secs(2), extracting)
        .await
        .unwrap()
        .unwrap();
    core.jobs().cancel_job(&id).await.unwrap();
    release.send(()).unwrap();
    let items = finish(&core, &id).await;
    assert_eq!(items[0].outcome.status.code, status::CANCELLED);
    assert_eq!(
        core.jobs().get_job(&id).await.unwrap().state.status.code,
        status::CANCELLED
    );
}

#[derive(Default)]
struct TestIndex {
    index: FakeIndexStore,
    fail_delete: std::sync::atomic::AtomicBool,
    delete_gate: Mutex<Option<PdfGate>>,
}

impl IndexStore for TestIndex {
    fn put_chunks(
        &self,
        doc: &mk_ports::DocId,
        chunks: &[mk_ports::Chunk],
    ) -> mk_ports::Result<()> {
        self.index.put_chunks(doc, chunks)
    }
    fn document_chunks(&self, doc: &mk_ports::DocId) -> mk_ports::Result<Vec<mk_ports::Chunk>> {
        self.index.document_chunks(doc)
    }
    fn put_vectors(
        &self,
        doc: &mk_ports::DocId,
        profile: &mk_ports::EmbeddingProfile,
        vectors: &[mk_ports::Vector],
    ) -> mk_ports::Result<()> {
        self.index.put_vectors(doc, profile, vectors)
    }
    fn vector_profiles(
        &self,
        doc: &mk_ports::DocId,
    ) -> mk_ports::Result<Vec<mk_ports::EmbeddingProfile>> {
        self.index.vector_profiles(doc)
    }
    fn delete_vectors(&self, profile: &mk_ports::EmbeddingProfile) -> mk_ports::Result<()> {
        self.index.delete_vectors(profile)
    }
    fn delete_document(&self, doc: &mk_ports::DocId) -> mk_ports::Result<()> {
        if let Some((entered, release)) = self.delete_gate.lock().unwrap().take() {
            entered.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(5)).unwrap();
        }
        if self.fail_delete.load(std::sync::atomic::Ordering::SeqCst) {
            return Err(mk_ports::PortError::StorageFull);
        }
        self.index.delete_document(doc)
    }
    fn search_vector(
        &self,
        profile: &mk_ports::EmbeddingProfile,
        v: &mk_ports::Vector,
        k: usize,
        docs: &mk_ports::DocSet,
        cancel: &mk_ports::CancelToken,
    ) -> mk_ports::Result<Vec<mk_ports::IndexHit>> {
        self.index.search_vector(profile, v, k, docs, cancel)
    }
    fn search_lexical(
        &self,
        q: &str,
        k: usize,
        docs: &mk_ports::DocSet,
        cancel: &mk_ports::CancelToken,
    ) -> mk_ports::Result<Vec<mk_ports::IndexHit>> {
        self.index.search_lexical(q, k, docs, cancel)
    }
    fn get_chunks(&self, ids: &[mk_ports::ChunkId]) -> mk_ports::Result<Vec<mk_ports::Chunk>> {
        self.index.get_chunks(ids)
    }
    fn format_version(&self) -> u32 {
        self.index.format_version()
    }
}

#[tokio::test]
async fn a_retry_error_does_not_erase_a_partially_completed_deletion() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(TestIndex::default());
    let pdf = Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![page("body")])));
    let resolver = Arc::new(Resolver::default());
    let config = || Config {
        data_dir: dir.path().to_owned(),
        max_threads: 2,
        embedding: unused_embedding(),
    };
    let core = Core::open(config(), pdf.clone(), index.clone(), resolver.clone())
        .await
        .unwrap();
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let job = core
        .documents()
        .import_files(
            vec![Box::new(Input::new(
                "one.pdf",
                b"%PDF-one",
                None,
                Arc::default(),
            ))],
            &group.id,
        )
        .await
        .unwrap();
    core.jobs().enter_foreground().await.unwrap();
    let items = finish(&core, &job).await;
    assert_eq!(items[0].outcome.status.code, status::OK);
    let doc_id = items[0].outcome.doc_id.as_ref().unwrap();
    let path = core.documents().pdf_file_path(doc_id).await.unwrap();
    let db = rusqlite::Connection::open(dir.path().join("metadata.sqlite3")).unwrap();
    db.execute_batch("CREATE TRIGGER deny_delete BEFORE DELETE ON documents BEGIN SELECT RAISE(FAIL, 'injected deletion'); END;").unwrap();
    assert!(core
        .documents()
        .delete_documents(std::slice::from_ref(doc_id))
        .await
        .is_err());
    assert!(!path.exists());
    assert!(index.document_chunks(doc_id).is_err());
    index.fail_delete.store(true, Ordering::SeqCst);
    assert_eq!(
        core.documents()
            .delete_documents(std::slice::from_ref(doc_id))
            .await
            .unwrap_err()
            .code,
        status::STORAGE_FULL
    );
    db.execute_batch("DROP TRIGGER deny_delete;").unwrap();
    index.fail_delete.store(false, Ordering::SeqCst);
    core.jobs().enter_background().await.unwrap();
    drop(core);
    let core = Core::open(config(), pdf, index, resolver).await.unwrap();
    assert_eq!(
        core.documents()
            .get_document(doc_id)
            .await
            .unwrap_err()
            .code,
        status::NOT_FOUND
    );
    assert_eq!(
        core.groups().list_groups().await.unwrap()[0].document_count,
        0
    );
}

#[tokio::test]
async fn system_background_lanes_drain_independently_and_stop_at_a_checkpoint() {
    use mk_domain::BackgroundWork;
    let dir = tempfile::tempdir().unwrap();
    let (entered, extracting) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    let core = Core::open(
        Config {
            data_dir: dir.path().to_owned(),
            max_threads: 2,
            embedding: unused_embedding(),
        },
        Arc::new(GatedPdf(Mutex::new(Some((entered, wait))))),
        Arc::new(FakeIndexStore::default()),
        Arc::new(Resolver::default()),
    )
    .await
    .unwrap();
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let closed = Arc::default();
    let id = core
        .documents()
        .import_files(
            vec![
                Box::new(Input::new(
                    "one.pdf",
                    b"%PDF-one",
                    None,
                    Arc::clone(&closed),
                )),
                Box::new(Input::new(
                    "two.pdf",
                    b"%PDF-two",
                    None,
                    Arc::clone(&closed),
                )),
            ],
            &group.id,
        )
        .await
        .unwrap();
    let jobs = core.jobs();
    let mut running =
        tokio::spawn(async move { jobs.run_in_background(BackgroundWork::Import).await });
    tokio::time::timeout(Duration::from_secs(2), extracting)
        .await
        .unwrap()
        .unwrap();
    assert_eq!(*closed.lock().unwrap(), ["one.pdf", "two.pdf"]);
    assert_eq!(
        tokio::time::timeout(
            Duration::from_secs(2),
            core.jobs().run_in_background(BackgroundWork::Embed)
        )
        .await
        .unwrap()
        .unwrap()
        .status
        .code,
        status::OK,
    );
    assert_eq!(
        core.jobs()
            .run_in_background(BackgroundWork::Import)
            .await
            .unwrap_err()
            .code,
        status::JOB_CONFLICT
    );
    core.jobs().stop_background_run();
    assert!(
        tokio::time::timeout(Duration::from_millis(20), &mut running)
            .await
            .is_err()
    );
    release.send(()).unwrap();
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(2), running)
            .await
            .unwrap()
            .unwrap()
            .unwrap()
            .status
            .code,
        status::PAUSED_BACKGROUND
    );
    let paused = core.jobs().get_job(&id).await.unwrap();
    assert_eq!(paused.state.status.code, status::PAUSED_BACKGROUND);
    assert_eq!(paused.progress.done, 1);
    core.jobs().enter_foreground().await.unwrap();
    assert!(finish(&core, &id)
        .await
        .iter()
        .all(|item| item.outcome.status.code == status::OK));
}

struct FolderRecovery;

impl SourceResolver for FolderRecovery {
    fn resolve_file(&self, _: &str) -> Result<Box<dyn FileSource>, AdapterError> {
        Err(AdapterError {
            code: status::NOT_FOUND,
        })
    }
    fn resolve_folder(&self, _: &str) -> Result<Box<dyn FolderSource>, AdapterError> {
        Ok(Box::new(ReopenedFolder))
    }
    fn release(&self, _: &str) {}
}

struct ReopenedFolder;

impl FolderSource for ReopenedFolder {
    fn name(&self) -> String {
        "folder".into()
    }
    fn list_entries(&mut self) -> Result<Vec<mk_domain::FolderEntry>, AdapterError> {
        Ok(["available.pdf", "revoked.pdf"]
            .into_iter()
            .map(|relative_path| mk_domain::FolderEntry {
                relative_path: relative_path.into(),
                size: None,
            })
            .collect())
    }
    fn open_file(&mut self, path: &str) -> Result<Box<dyn FileSource>, AdapterError> {
        if path == "revoked.pdf" {
            return Err(AdapterError {
                code: status::FILE_PERMISSION_DENIED,
            });
        }
        Ok(Box::new(Input::new(
            path,
            b"%PDF-folder",
            None,
            Arc::default(),
        )))
    }
    fn persistent_token(&self) -> Option<String> {
        Some("tree".into())
    }
    fn finish(&mut self) {}
}

#[tokio::test]
async fn a_revoked_child_in_a_reopened_folder_is_interrupted_even_after_other_children() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let pdf = Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![page("body")])));
    let config = || Config {
        data_dir: dir.path().to_owned(),
        max_threads: 2,
        embedding: unused_embedding(),
    };
    let core = Core::open(
        config(),
        pdf.clone(),
        index.clone(),
        Arc::new(FolderRecovery),
    )
    .await
    .unwrap();
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let id = core
        .documents()
        .import_folder(Box::new(ReopenedFolder), &group.id)
        .await
        .unwrap();
    drop(core);
    let core = Core::open(config(), pdf, index, Arc::new(FolderRecovery))
        .await
        .unwrap();
    core.jobs().enter_foreground().await.unwrap();
    let items = finish(&core, &id).await;
    assert_eq!(items[0].outcome.status.code, status::OK);
    assert_eq!(items[1].outcome.status.code, status::SOURCE_GONE);
}

#[tokio::test]
async fn job_observation_does_not_wait_for_index_deletion() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(TestIndex::default());
    let (entered, deleting) = tokio::sync::oneshot::channel();
    let (release, wait) = std::sync::mpsc::channel();
    *index.delete_gate.lock().unwrap() = Some((entered, wait));
    let core = Core::open(
        Config {
            data_dir: dir.path().to_owned(),
            max_threads: 2,
            embedding: unused_embedding(),
        },
        Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![page("body")]))),
        index,
        Arc::new(Resolver::default()),
    )
    .await
    .unwrap();
    let group = core.groups().list_groups().await.unwrap().remove(0);
    let job = core
        .documents()
        .import_files(
            vec![Box::new(Input::new(
                "one.pdf",
                b"%PDF-one",
                None,
                Arc::default(),
            ))],
            &group.id,
        )
        .await
        .unwrap();
    core.jobs().enter_foreground().await.unwrap();
    let items = finish(&core, &job).await;
    assert_eq!(items[0].outcome.status.code, status::OK);
    let doc_id = items[0].outcome.doc_id.as_ref().unwrap();
    let document = doc_id.clone();
    let service = core.documents();
    let deleted = tokio::spawn(async move { service.delete_documents(&[document]).await });
    tokio::time::timeout(Duration::from_secs(2), deleting)
        .await
        .unwrap()
        .unwrap();
    let jobs = core.jobs();
    let observer = tokio::task::spawn_blocking(move || jobs.watch_job(&job));
    let result = tokio::time::timeout(Duration::from_secs(1), observer).await;
    release.send(()).unwrap();
    let stream = result
        .expect("job observation must not wait for index operations")
        .unwrap();
    assert!(matches!(
        stream.next().await,
        Some(JobEvent::StateChanged { state }) if state.status.code == status::OK
    ));
    deleted.await.unwrap().unwrap();
}

#[tokio::test]
async fn document_cursor_orders_renamed_documents_and_group_counts_follow_moves() {
    let dir = tempfile::tempdir().unwrap();
    let core = open(
        &dir,
        vec![page("text")],
        Arc::new(FakeIndexStore::default()),
        Arc::new(Resolver::default()),
    )
    .await;
    let group = core.groups().create_group("Zeta").await.unwrap();
    let group = core
        .groups()
        .rename_group(&group.id, "Alpha")
        .await
        .unwrap();
    let default = core.groups().list_groups().await.unwrap().remove(0);
    assert_eq!(
        core.groups()
            .rename_group(&default.id, "Forbidden")
            .await
            .unwrap_err()
            .code,
        status::NOT_ALLOWED
    );
    assert_eq!(
        core.groups()
            .delete_group(&default.id)
            .await
            .unwrap_err()
            .code,
        status::NOT_ALLOWED
    );
    let result = core
        .documents()
        .import_files(
            vec![
                Box::new(Input::new("z.pdf", b"%PDF-z", None, Arc::default())),
                Box::new(Input::new("y.pdf", b"%PDF-y", None, Arc::default())),
            ],
            &default.id,
        )
        .await
        .unwrap();
    core.jobs().enter_foreground().await.unwrap();
    let items = finish(&core, &result).await;
    assert_eq!(items[0].outcome.status.code, status::OK);
    let doc_id = items[0].outcome.doc_id.as_ref().unwrap();
    assert_eq!(items[1].outcome.status.code, status::OK);
    let second_id = items[1].outcome.doc_id.as_ref().unwrap();
    let docs = core.documents();
    assert_eq!(
        docs.rename_document(doc_id, &"𠀀".repeat(201))
            .await
            .unwrap_err()
            .code,
        status::INVALID_ARGUMENT
    );
    assert_eq!(
        docs.rename_document(doc_id, "  apple   ")
            .await
            .unwrap()
            .name,
        "apple"
    );
    docs.move_documents(&[doc_id.clone(), second_id.clone()], &group.id)
        .await
        .unwrap();
    assert_eq!(
        core.groups()
            .list_groups()
            .await
            .unwrap()
            .iter()
            .map(|group| group.document_count)
            .collect::<Vec<_>>(),
        [0, 2]
    );
    let query = DocumentQuery {
        group_id: Some(group.id),
        name_contains: None,
        sort: DocumentSort::NameAsc,
    };
    let first = docs
        .list_documents(
            query.clone(),
            PageRequest {
                cursor: None,
                limit: 1,
            },
        )
        .await
        .unwrap();
    assert_eq!(&first.items[0].id, doc_id);
    assert!(first.next_cursor.is_some());
    let second = docs
        .list_documents(
            query.clone(),
            PageRequest {
                cursor: first.next_cursor,
                limit: 1,
            },
        )
        .await
        .unwrap();
    assert_eq!(&second.items[0].id, second_id);
    assert!(second.next_cursor.is_none());
    assert_eq!(
        docs.list_documents(
            query,
            PageRequest {
                cursor: None,
                limit: 0
            }
        )
        .await
        .unwrap_err()
        .code,
        status::INVALID_ARGUMENT
    );
}

#[tokio::test]
async fn an_open_metadata_directory_stays_exclusive_and_unknown_schema_is_rejected() {
    let dir = tempfile::tempdir().unwrap();
    let index = Arc::new(FakeIndexStore::default());
    let pdf = Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![page("body")])));
    let config = || Config {
        data_dir: dir.path().to_owned(),
        max_threads: 1,
        embedding: unused_embedding(),
    };
    let core = Core::open(
        config(),
        pdf.clone(),
        index.clone(),
        Arc::new(Resolver::default()),
    )
    .await
    .unwrap();
    let error = Core::open(
        config(),
        pdf.clone(),
        index.clone(),
        Arc::new(Resolver::default()),
    )
    .await
    .err()
    .unwrap();
    assert_eq!(error.code, status::STORAGE_LOCKED);
    drop(core);
    let db = rusqlite::Connection::open(dir.path().join("metadata.sqlite3")).unwrap();
    db.pragma_update(None, "user_version", 99).unwrap();
    let error = Core::open(config(), pdf, index, Arc::new(Resolver::default()))
        .await
        .err()
        .unwrap();
    assert_eq!(error.code, status::STORAGE_CORRUPTED);
}

#[test]
fn file_source_status_preserves_m1_error_classifications() {
    for (adapter_code, expected, retryable) in [
        (status::NOT_FOUND, status::FILE_UNREADABLE, true),
        (
            status::FILE_PERMISSION_DENIED,
            status::FILE_PERMISSION_DENIED,
            false,
        ),
        (
            status::FILE_NOT_DOWNLOADED,
            status::FILE_NOT_DOWNLOADED,
            true,
        ),
        (status::SECRET_UNAVAILABLE, status::FILE_UNREADABLE, true),
        (status::INTERNAL, status::INTERNAL, false),
    ] {
        assert_eq!(
            Status::from(AdapterError { code: adapter_code }),
            Status {
                code: expected,
                retryable
            }
        );
    }
}

#[tokio::test]
async fn legacy_import_checkpoint_is_rejected_without_changing_data() {
    let dir = tempfile::tempdir().unwrap();
    let metadata = dir.path().join("metadata.sqlite3");
    let db = rusqlite::Connection::open(&metadata).unwrap();
    db.execute_batch(
        "CREATE TABLE jobs (id TEXT PRIMARY KEY, payload TEXT NOT NULL);
         CREATE TABLE deletions (doc TEXT PRIMARY KEY);
         PRAGMA user_version = 1;",
    )
    .unwrap();
    db.execute(
        "INSERT INTO jobs VALUES (?1, ?2)",
        rusqlite::params![
            "job-1",
            serde_json::json!({
                "info": {
                    "id": "job-1",
                    "kind": { "Import": { "group_id": "default" } },
                    "state": "Queued",
                    "progress": { "done": 1, "total": 2, "unit": "Files", "eta_seconds": null },
                    "created_at": 1,
                    "finished_at": null
                },
                "entries": [
                    { "path": "saved.pdf", "token": null, "phase": {
                        "Done": { "Imported": { "doc_id": "doc-1" } }
                    }},
                    { "path": "queued.pdf", "token": "live", "phase": "Pending" }
                ],
                "folder": null,
                "cancelled": false,
                "dismissed": false
            })
            .to_string()
        ],
    )
    .unwrap();
    drop(db);
    let before = std::fs::read(&metadata).unwrap();
    std::fs::create_dir(dir.path().join("pdf")).unwrap();
    let saved = dir.path().join("pdf/doc-1.pdf");
    std::fs::write(&saved, b"%PDF-saved").unwrap();
    std::fs::create_dir(dir.path().join("staging")).unwrap();
    let staged = dir.path().join("staging/job-1-1.part");
    std::fs::write(&staged, b"%PDF-queued").unwrap();

    let error = Core::open(
        Config {
            data_dir: dir.path().to_owned(),
            max_threads: 1,
            embedding: unused_embedding(),
        },
        Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![]))),
        Arc::new(FakeIndexStore::default()),
        Arc::new(Resolver::default()),
    )
    .await
    .err()
    .expect("v1 metadata must be rejected");

    assert_eq!(error.code, status::STORAGE_CORRUPTED);
    assert!(!error.retryable);
    assert_eq!(error.to_string(), "E50003");
    assert_eq!(std::fs::read(&metadata).unwrap(), before);
    assert_eq!(std::fs::read(&saved).unwrap(), b"%PDF-saved");
    assert_eq!(std::fs::read(&staged).unwrap(), b"%PDF-queued");
}

#[tokio::test]
async fn invalid_import_checkpoints_are_rejected_without_recovery_writes() {
    use serde_json::{json, Value};

    let outcome = |code, retryable| {
        json!({
            "status": {"code": code, "retryable": retryable},
            "doc_id": null, "existing_doc_id": null, "existing_name": null
        })
    };
    let mut missing_duplicate_name = outcome(status::ALREADY_EXISTS, false);
    missing_duplicate_name["existing_doc_id"] = json!("doc-1");
    missing_duplicate_name
        .as_object_mut()
        .unwrap()
        .remove("existing_name");
    let mut failure_with_doc_id = outcome(status::PDF_NO_TEXT, false);
    failure_with_doc_id["doc_id"] = json!("doc-1");
    let staged = json!({"Staged": {"digest": vec![0u8; 32], "size": 10, "doc_id": "doc-2"}});
    let cases = [
        (
            "library-only job state",
            status::EMPTY,
            false,
            staged.clone(),
            false,
        ),
        ("unknown job class", 60000, false, staged.clone(), false),
        ("unknown job error", 50199, false, staged.clone(), false),
        (
            "job retryability",
            status::FILE_UNREADABLE,
            false,
            staged,
            false,
        ),
        (
            "expired import without doc ID",
            status::OK,
            false,
            json!({"Done": outcome(status::OK, false)}),
            true,
        ),
        (
            "duplicate without name",
            status::OK,
            false,
            json!({"Done": missing_duplicate_name}),
            false,
        ),
        (
            "running import outcome",
            status::OK,
            false,
            json!({"Done": outcome(status::RUNNING, false)}),
            false,
        ),
        (
            "outcome retryability",
            status::OK,
            false,
            json!({"Done": outcome(status::FILE_UNREADABLE, false)}),
            false,
        ),
        (
            "failure with doc ID",
            status::OK,
            false,
            json!({"Done": failure_with_doc_id}),
            false,
        ),
    ];
    let now = std::time::SystemTime::now()
        .duration_since(std::time::UNIX_EPOCH)
        .unwrap()
        .as_millis() as i64;
    let mut accepted = Vec::new();
    for (label, code, retryable, phase, expired) in cases {
        let dir = tempfile::tempdir().unwrap();
        drop(
            open(
                &dir,
                vec![],
                Arc::new(FakeIndexStore::default()),
                Arc::new(Resolver::default()),
            )
            .await,
        );
        let db_path = dir.path().join("metadata.sqlite3");
        let first = "import-0000000000000000001";
        let target = "import-0000000000000000002";
        let payload = |id, code, retryable, phase: Value, finished_at| {
            json!({
                "info": {
                    "id": id, "kind": {"Import": {"group_id": "default"}},
                    "state": {"status": {"code": code, "retryable": retryable}},
                    "progress": {"done": i64::from(phase.get("Done").is_some()), "total": 1, "unit": "Files", "eta_seconds": null},
                    "created_at": 1, "finished_at": finished_at
                },
                "payload": {"Import": {
                    "entries": [{"path": "one.pdf", "token": null, "phase": phase}],
                    "folder": null
                }},
                "cancelled": false, "dismissed": false
            })
            .to_string()
        };
        let original = [
            (
                first,
                payload(first, status::QUEUED, false, json!("Pending"), None),
            ),
            (
                target,
                payload(
                    target,
                    code,
                    retryable,
                    phase,
                    (code / 10_000 != 1 && code != 60000).then_some(if expired { 1 } else { now }),
                ),
            ),
        ];
        let db = rusqlite::Connection::open(&db_path).unwrap();
        let version: i32 = db
            .pragma_query_value(None, "user_version", |row| row.get(0))
            .unwrap();
        assert_eq!(version, 3);
        for (id, payload) in &original {
            db.execute(
                "INSERT INTO jobs VALUES (?1, ?2)",
                rusqlite::params![id, payload],
            )
            .unwrap();
        }
        drop(db);
        let stage = dir.path().join("staging").join(format!("{target}-0.part"));
        std::fs::write(&stage, b"%PDF-stage").unwrap();

        let result = Core::open(
            Config {
                data_dir: dir.path().to_owned(),
                max_threads: 1,
                embedding: unused_embedding(),
            },
            Arc::new(FakePdfExtractor::new(FakePdf::Pages(vec![]))),
            Arc::new(FakeIndexStore::default()),
            Arc::new(Resolver::default()),
        )
        .await;
        match result {
            Ok(_) => accepted.push(label),
            Err(error) => {
                assert_eq!(error.code, status::STORAGE_CORRUPTED, "{label}");
                assert!(!error.retryable, "{label}");
                let db = rusqlite::Connection::open(&db_path).unwrap();
                for (id, payload) in &original {
                    let saved: String = db
                        .query_row("SELECT payload FROM jobs WHERE id = ?1", [id], |row| {
                            row.get(0)
                        })
                        .unwrap();
                    assert_eq!(&saved, payload, "{label}: {id}");
                }
                assert_eq!(std::fs::read(&stage).unwrap(), b"%PDF-stage", "{label}");
            }
        }
    }
    assert!(accepted.is_empty(), "accepted corrupt cases: {accepted:?}");
}
