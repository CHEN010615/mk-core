#[path = "support/chat.rs"]
mod chat;
#[path = "support/inputs.rs"]
mod inputs;
mod support;

use inputs::{import, page, result, select, Resolver};
use mk_domain::{
    ChangeStream, Config, Core, DataChange, HistoryItem, JobResult, MatchKind, PageRequest,
    PdfRect, SearchCoverage, SearchResult,
};
use mk_ports::{
    fake::{
        FakeDownload, FakeDownloader, FakeEmbedder, FakeEmbedderFactory, FakePage, FakePdf,
        FakePdfExtractor,
    },
    status, CancelToken, DocId, DocSet, Embedder, EmbedderFactory, EmbeddingFailure,
    EmbeddingProfile, HitKind, ModelDescriptor, PortError, Rect, Vector,
};
use std::{
    path::Path,
    sync::{
        atomic::{AtomicUsize, Ordering},
        mpsc, Arc, Mutex,
    },
    time::Duration,
};
use support::{embedding, TestIndex, GGUF, URL};

const WAIT: Duration = Duration::from_secs(5);

struct Fixture {
    dir: tempfile::TempDir,
    index: Arc<TestIndex>,
}

impl Fixture {
    fn new(index: TestIndex) -> Self {
        Self {
            dir: tempfile::tempdir().unwrap(),
            index: Arc::new(index),
        }
    }

    async fn open(
        &self,
        pages: Vec<FakePage>,
        factory: Arc<dyn EmbedderFactory>,
        threads: usize,
    ) -> Core {
        let response = FakeDownload::Response {
            chunks: vec![Ok(GGUF.to_vec())],
            supports_range: true,
            total: Some(GGUF.len() as u64),
        };
        let core = Core::open(
            Config {
                data_dir: self.dir.path().to_owned(),
                chat_client: chat::client(),
                max_threads: threads,
                embedding: embedding(
                    factory,
                    Arc::new(FakeDownloader::new([(URL.into(), response)])),
                ),
            },
            Arc::new(FakePdfExtractor::new(FakePdf::Pages(pages))),
            self.index.clone(),
            Arc::new(Resolver),
        )
        .await
        .unwrap();
        core.jobs().enter_foreground().await.unwrap();
        core
    }

    async fn start(&self) -> Core {
        self.open(
            vec![page("first"), page("second")],
            Arc::new(FakeEmbedderFactory),
            2,
        )
        .await
    }
}

async fn ready(core: &Core, docs: &[DocId]) -> String {
    let change = core
        .vector_libraries()
        .create_library("library", docs.iter().map(select).collect())
        .await
        .unwrap();
    assert_eq!(
        result(core, &change.embed_job.unwrap()).await,
        JobResult::Embed {
            failed_docs: vec![]
        }
    );
    change.library.id
}

#[tokio::test]
async fn search_during_build_covers_all_lexically_and_only_ready_semantically() {
    let calls = Arc::new(Mutex::new(Vec::new()));
    let log = calls.clone();
    let fixture = Fixture::new(TestIndex {
        searched: Some(Box::new(move |route, value, k, docs, _, hits| {
            let lexical = match route {
                HitKind::Lexical => {
                    assert_eq!(value, "first");
                    true
                }
                HitKind::Vector => {
                    assert_eq!(value, "test");
                    hits.clear();
                    false
                }
            };
            log.lock().unwrap().push((lexical, k, docs.clone()));
            Ok(())
        })),
        ..Default::default()
    });
    let core = fixture.start().await;
    let docs = import(
        &core,
        &[
            ("A.pdf", b"%PDF-A"),
            ("B.pdf", b"%PDF-B"),
            ("C.pdf", b"%PDF-C"),
        ],
        "default",
    )
    .await;
    let lib = ready(&core, &docs[..1]).await;
    let (entered, wait) = tokio::sync::oneshot::channel();
    let (release, resume) = mpsc::channel();
    *fixture.index.put_gate.lock().unwrap() = Some((entered, resume));
    let change = core
        .vector_libraries()
        .add_members(&lib, vec![select(&docs[1])])
        .await
        .unwrap();
    tokio::time::timeout(WAIT, wait).await.unwrap().unwrap();
    let found = tokio::time::timeout(WAIT, core.search().search(&lib, "first", 20))
        .await
        .unwrap()
        .unwrap();
    release.send(()).unwrap();
    result(&core, &change.embed_job.unwrap()).await;
    let calls = calls.lock().unwrap();
    assert_eq!(calls.len(), 2);
    assert!(calls.contains(&(true, 50, docs[..2].iter().cloned().collect::<DocSet>())));
    assert!(calls.contains(&(false, 50, docs[..1].iter().cloned().collect())));
    assert_eq!(
        found.coverage,
        SearchCoverage {
            total_docs: 2,
            semantic_docs: 1
        }
    );
    assert_eq!(found.hits.len(), 2);
    assert!(found.hits.iter().any(|h| h.doc_id == docs[1]));
    assert!(found
        .hits
        .iter()
        .all(|h| h.matched_by == MatchKind::Lexical && h.doc_id != docs[2]));
}

#[tokio::test]
async fn exact_identifier_beats_an_unrelated_semantic_tie_only_for_codes() {
    let fixture = Fixture::new(TestIndex {
        searched: Some(Box::new(|route, _, _, _, _, hits| {
            if matches!(route, HitKind::Vector) {
                hits.retain(|h| h.chunk.page == 0);
            }
            Ok(())
        })),
        ..Default::default()
    });
    let core = fixture
        .open(
            vec![page("other"), page("Ticket RefX572")],
            Arc::new(FakeEmbedderFactory),
            2,
        )
        .await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    let code = core.search().search(&lib, " refx572 ", 2).await.unwrap();
    assert_eq!(code.hits[0].matched_by, MatchKind::Lexical);
    assert_eq!(code.hits[0].highlights, vec![7..14]);
    assert_eq!(code.hits[1].matched_by, MatchKind::Semantic);
    assert_eq!(code.hits[0].score, code.hits[1].score);
    for query in ["Ticket", "Ticket RefX572"] {
        let result = core.search().search(&lib, query, 1).await.unwrap();
        assert_eq!(result.hits[0].snippet, "other");
    }
}

#[tokio::test]
async fn weak_english_matches_do_not_bury_a_semantic_answer_or_change_top_ten() {
    let fixture = Fixture::new(TestIndex {
        searched: Some(Box::new(|route, _, _, _, _, hits| {
            if matches!(route, HitKind::Vector) {
                hits.sort_by_key(|h| h.chunk.page);
            }
            Ok(())
        })),
        ..Default::default()
    });
    let pages = std::iter::once(page("停车场在北门"))
        .chain(std::iter::once(page("where to buy tickets")))
        .chain((0..9).map(|_| page("tickets")))
        .collect();
    let core = fixture.open(pages, Arc::new(FakeEmbedderFactory), 2).await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    let search = core.search();
    let result = search.search(&lib, "Where can I park?", 2).await.unwrap();
    assert_eq!(result.hits[0].snippet, "停车场在北门");
    assert_eq!(result.hits[0].matched_by, MatchKind::Semantic);
    assert_eq!(result.hits[1].matched_by, MatchKind::Both);
    assert!(result.hits[0].score > result.hits[1].score);
    for query in ["where to park today", "where is 12", "where can I park 2"] {
        let first = search.search(&lib, query, 1).await.unwrap();
        assert_eq!(first.hits[0].matched_by, MatchKind::Both);
    }
    let result = search
        .search(&lib, "Can I return tickets?", 11)
        .await
        .unwrap();
    assert_eq!(result.hits[10].snippet, "停车场在北门");
}

#[tokio::test]
async fn semantic_first_already_matched_lexically_does_not_get_a_third_vote() {
    let fixture = Fixture::new(TestIndex {
        searched: Some(Box::new(|route, _, _, _, _, hits| {
            hits.sort_by_key(|h| h.chunk.page);
            if matches!(route, HitKind::Vector) {
                hits.rotate_right(1);
            }
            Ok(())
        })),
        ..Default::default()
    });
    let core = fixture
        .open(
            vec![page("park"), page("can"), page("where")],
            Arc::new(FakeEmbedderFactory),
            2,
        )
        .await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    let result = core
        .search()
        .search(&lib, "Where can I park?", 1)
        .await
        .unwrap();
    assert_eq!(result.hits[0].snippet, "park");
    assert_eq!(result.hits[0].matched_by, MatchKind::Both);
}

#[tokio::test]
async fn search_fuses_ranks_by_chunk_and_never_downloads() {
    let sizes = Arc::new(Mutex::new(Vec::new()));
    let log = sizes.clone();
    let fixture = Fixture::new(TestIndex {
        searched: Some(Box::new(move |route, _, k, _, _, hits| {
            log.lock().unwrap().push(k);
            hits.sort_by_key(|h| h.chunk.page);
            if matches!(route, HitKind::Vector) {
                hits.swap(0, 1);
                hits.remove(2);
            }
            Ok(())
        })),
        ..Default::default()
    });
    let core = fixture
        .open(
            ["word A", "word B", "word C", "D"]
                .into_iter()
                .map(page)
                .collect(),
            Arc::new(FakeEmbedderFactory),
            2,
        )
        .await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    let before = core.jobs().list_jobs().await.unwrap();
    let found = core.search().search(&lib, "word", 100).await.unwrap();
    assert_eq!(found.hits.len(), 4);
    for (hit, (text, kind)) in found.hits.iter().zip([
        ("word A", MatchKind::Both),
        ("word B", MatchKind::Both),
        ("word C", MatchKind::Lexical),
        ("D", MatchKind::Semantic),
    ]) {
        assert_eq!(hit.snippet, text);
        assert_eq!(hit.matched_by, kind);
        if kind == MatchKind::Semantic {
            assert!(hit.highlights.is_empty());
        } else {
            assert_eq!(hit.highlights, vec![0..4]);
        }
        let expected = if kind == MatchKind::Both {
            1.0_f64 / 61.0 + 1.0 / 62.0
        } else {
            1.0 / 63.0
        };
        assert_eq!(hit.score, expected as f32);
    }
    assert_eq!(
        core.search().search(&lib, "word", 1).await.unwrap().hits,
        found.hits[..1]
    );
    assert_eq!(*sizes.lock().unwrap(), [100, 100, 50, 50]);
    assert_eq!(core.jobs().list_jobs().await.unwrap(), before);
}

#[tokio::test]
async fn search_enforces_limit_and_rejects_empty_or_missing_library() {
    let fixture = Fixture::new(TestIndex::default());
    let core = fixture.start().await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    for (q, k) in [("first", 0), ("first", 101), (" \n", 1)] {
        assert_eq!(
            core.search().search(&lib, q, k).await.unwrap_err().code,
            status::INVALID_ARGUMENT
        );
    }
    assert_eq!(
        core.search()
            .search("missing", "first", 1)
            .await
            .unwrap_err()
            .code,
        status::NOT_FOUND
    );
    core.vector_libraries()
        .remove_members(&lib, &docs)
        .await
        .unwrap();
    assert_eq!(
        core.search()
            .search(&lib, "first", 1)
            .await
            .unwrap_err()
            .code,
        status::LIBRARY_EMPTY
    );
}

#[derive(Default, Clone)]
struct Probe {
    loads: Arc<AtomicUsize>,
    drops: Arc<AtomicUsize>,
    query_gate: Arc<Mutex<Option<Batch>>>,
    batch: Arc<Mutex<Option<Batch>>>,
    events: Arc<Mutex<Vec<String>>>,
    load_error: Arc<Mutex<Option<PortError>>>,
    inference_error: Arc<Mutex<Option<PortError>>>,
    queries: Arc<Mutex<Vec<String>>>,
}

impl EmbedderFactory for Probe {
    fn load(&self, model: &ModelDescriptor, _: &Path) -> mk_ports::Result<Arc<dyn Embedder>> {
        self.loads.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.load_error.lock().unwrap().clone() {
            return Err(error);
        }
        Ok(Arc::new(TestEmbedder(
            FakeEmbedder::new(model.profile.clone()),
            self.clone(),
        )))
    }
}

struct Batch {
    entered: tokio::sync::oneshot::Sender<()>,
    release: mpsc::Receiver<()>,
}

struct TestEmbedder(FakeEmbedder, Probe);
impl Drop for TestEmbedder {
    fn drop(&mut self) {
        self.1.drops.fetch_add(1, Ordering::SeqCst);
    }
}

impl Embedder for TestEmbedder {
    fn profile(&self) -> EmbeddingProfile {
        self.0.profile()
    }
    fn count_tokens(&self, q: &str) -> usize {
        self.0.count_tokens(q)
    }
    fn embed_documents(
        &self,
        texts: &[&str],
        cancel: &CancelToken,
    ) -> mk_ports::Result<Vec<Vector>> {
        if let Some(batch) = self.1.batch.lock().unwrap().take() {
            batch.entered.send(()).unwrap();
            batch.release.recv_timeout(WAIT).unwrap();
        }
        self.1.events.lock().unwrap().push(texts[0].into());
        self.0.embed_documents(texts, cancel)
    }
    fn embed_query(&self, q: &str, cancel: &CancelToken) -> mk_ports::Result<Vector> {
        if let Some(gate) = self.1.query_gate.lock().unwrap().take() {
            gate.entered.send(()).unwrap();
            gate.release.recv_timeout(WAIT).unwrap();
        }
        self.1.events.lock().unwrap().push("query".into());
        self.1.queries.lock().unwrap().push(q.to_owned());
        if let Some(error) = self.1.inference_error.lock().unwrap().clone() {
            return Err(error);
        }
        self.0.embed_query(q, cancel)
    }
}

#[tokio::test]
async fn search_at_limit_embeds_and_over_limit_saves_lexical_history() {
    let lexical = Arc::new(Mutex::new(Vec::new()));
    let log = lexical.clone();
    let fixture = Fixture::new(TestIndex {
        searched: Some(Box::new(move |route, q, _, _, _, _| {
            if let HitKind::Lexical = route {
                log.lock().unwrap().push(q.to_owned());
            }
            Ok(())
        })),
        ..Default::default()
    });
    let probe = Arc::new(Probe::default());
    let core = fixture.open(vec![page("first")], probe.clone(), 1).await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    let at = format!(" \n{} first\t", "e\u{301}".repeat(506));
    let over = format!("x{}", at.trim_start());
    let result = core.search().search(&lib, &at, 10).await.unwrap();
    assert_eq!(result.coverage.semantic_docs, 1);
    assert_eq!(result.hits[0].matched_by, MatchKind::Both);
    let result = core.search().search(&lib, &over, 10).await.unwrap();
    assert_eq!(result.coverage.semantic_docs, 0);
    assert_eq!(result.hits[0].matched_by, MatchKind::Lexical);
    assert_eq!(result.query, over);
    assert_saved(&core, &result).await;
    assert_eq!(*probe.queries.lock().unwrap(), std::slice::from_ref(&at));
    assert_eq!(*lexical.lock().unwrap(), [at, over]);
}

#[tokio::test]
async fn search_uses_lexical_only_for_missing_or_unloadable_model() {
    let probe = Arc::new(Probe::default());
    let fixture = Fixture::new(TestIndex {
        searched: Some(Box::new(|route, _, _, _, _, _| {
            assert!(matches!(route, HitKind::Lexical));
            Ok(())
        })),
        ..Default::default()
    });
    let core = fixture.open(vec![page("first")], probe.clone(), 2).await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let jobs = core.jobs();
    jobs.enter_background().await.unwrap();
    let change = core
        .vector_libraries()
        .create_library("library", vec![select(&docs[0])])
        .await
        .unwrap();
    let lib = &change.library.id;
    let before = jobs.list_jobs().await.unwrap();
    core.embedding_models().preload().await.unwrap();
    let found = core.search().search(lib, "first", 20).await.unwrap();
    assert_eq!(
        found.coverage,
        SearchCoverage {
            total_docs: 1,
            semantic_docs: 0
        }
    );
    assert_eq!(found.hits[0].matched_by, MatchKind::Lexical);
    assert_saved(&core, &found).await;
    assert_eq!(jobs.list_jobs().await.unwrap(), before);
    assert_eq!(probe.loads.load(Ordering::SeqCst), 0);
    jobs.enter_foreground().await.unwrap();
    result(&core, &change.embed_job.unwrap()).await;
    jobs.enter_background().await.unwrap();
    jobs.enter_foreground().await.unwrap();
    for error in [
        PortError::EmbeddingFailed(EmbeddingFailure::Load),
        PortError::OutOfMemory,
        PortError::ModelNotDownloaded,
    ] {
        *probe.load_error.lock().unwrap() = Some(error.clone());
        assert_eq!(
            core.embedding_models().preload().await.unwrap_err().code,
            error.code()
        );
        let found = core.search().search(lib, "first", 20).await.unwrap();
        assert_eq!(found.coverage.semantic_docs, 0);
        assert_eq!(found.hits[0].matched_by, MatchKind::Lexical);
        assert_saved(&core, &found).await;
    }
    assert!(probe.queries.lock().unwrap().is_empty());
}

#[tokio::test]
async fn search_propagates_index_inference_and_cancellation_errors() {
    let probe = Arc::new(Probe::default());
    let fixture = Fixture::new(TestIndex {
        searched: Some(Box::new(|route, q, _, _, _, _| match (route, q) {
            (HitKind::Lexical, "fail") => Err(PortError::StorageCorrupted),
            (HitKind::Lexical, "cancel") => Err(PortError::Cancelled),
            (HitKind::Vector, _) => Err(PortError::StorageFull),
            _ => Ok(()),
        })),
        ..Default::default()
    });
    let core = fixture.open(vec![page("first")], probe.clone(), 1).await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    for (q, code) in [
        ("fail", status::STORAGE_CORRUPTED),
        ("cancel", status::CANCELLED),
        ("vector", status::STORAGE_FULL),
    ] {
        assert_eq!(
            core.search().search(&lib, q, 1).await.unwrap_err().code,
            code
        );
    }
    for e in [
        PortError::EmbeddingFailed(EmbeddingFailure::Inference),
        PortError::OutOfMemory,
        PortError::Cancelled,
    ] {
        *probe.inference_error.lock().unwrap() = Some(e.clone());
        let error = core.search().search(&lib, "first", 1).await.unwrap_err();
        assert_eq!(
            (error.code, error.retryable),
            (e.code(), status::retryable(e.code()))
        );
    }
    assert!(core
        .history()
        .list_history(first_page())
        .await
        .unwrap()
        .items
        .is_empty());
}

#[tokio::test]
async fn preload_and_first_search_share_model_load() {
    let fixture = Fixture::new(TestIndex::default());
    let probe = Arc::new(Probe::default());
    let core = fixture.open(vec![page("first")], probe.clone(), 2).await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    core.jobs().enter_background().await.unwrap();
    core.jobs().enter_foreground().await.unwrap();
    let models = core.embedding_models();
    let search = core.search();
    let (_, first) = tokio::try_join!(models.preload(), search.search(&lib, "first", 5)).unwrap();
    let second = search.search(&lib, "first", 5).await.unwrap();
    assert_eq!(first.hits, second.hits);
    assert_eq!(probe.loads.load(Ordering::SeqCst), 2);
}

#[tokio::test]
async fn search_runs_before_next_embedding_batch() {
    let (lexical, started) = tokio::sync::oneshot::channel();
    let lexical = Mutex::new(Some(lexical));
    let fixture = Fixture::new(TestIndex {
        searched: Some(Box::new(move |route, _, _, _, _, _| {
            if route == HitKind::Lexical {
                lexical.lock().unwrap().take().unwrap().send(()).unwrap();
            }
            Ok(())
        })),
        ..Default::default()
    });
    let probe = Arc::new(Probe::default());
    let core = fixture
        .open(vec![page("first"), page("second")], probe.clone(), 3)
        .await;
    let docs = import(
        &core,
        &[("A.pdf", b"%PDF-A"), ("B.pdf", b"%PDF-B")],
        "default",
    )
    .await;
    let lib = ready(&core, &docs[..1]).await;
    let (entered, wait) = tokio::sync::oneshot::channel();
    let (release, resume) = mpsc::channel();
    *probe.batch.lock().unwrap() = Some(Batch {
        entered,
        release: resume,
    });
    probe.events.lock().unwrap().clear();
    let job = core
        .vector_libraries()
        .add_members(&lib, vec![select(&docs[1])])
        .await
        .unwrap()
        .embed_job
        .unwrap();
    tokio::time::timeout(WAIT, wait).await.unwrap().unwrap();
    let search = core.search();
    let running = tokio::spawn(async move { search.search(&lib, "first", 5).await });
    tokio::time::timeout(WAIT, started).await.unwrap().unwrap();
    release.send(()).unwrap();
    running.await.unwrap().unwrap();
    result(&core, &job).await;
    assert_eq!(*probe.events.lock().unwrap(), ["first", "query", "second"]);
}

#[tokio::test]
async fn background_does_not_submit_query_inference() {
    let fixture = Fixture::new(TestIndex::default());
    let probe = Arc::new(Probe::default());
    let core = fixture.open(vec![page("first")], probe.clone(), 1).await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    core.jobs().enter_background().await.unwrap();
    assert_eq!(
        core.search()
            .search(&lib, "first", 1)
            .await
            .unwrap_err()
            .code,
        status::CANCELLED
    );
    assert!(probe.queries.lock().unwrap().is_empty());
    core.jobs().enter_foreground().await.unwrap();
    assert_eq!(
        core.search()
            .search(&lib, "first", 1)
            .await
            .unwrap()
            .coverage
            .semantic_docs,
        1
    );
}

#[tokio::test]
async fn search_preserves_line_boxes_and_transforms_all_page_rotations() {
    let crop = Rect {
        x: 10.,
        y: 20.,
        width: 100.,
        height: 200.,
    };
    let clipped = Rect {
        x: 5.,
        y: 60.,
        width: 30.,
        height: 50.,
    };
    let outside = Rect {
        x: 12.,
        y: 240.,
        width: 30.,
        height: 2.,
    };
    let pages = [0, 90, 180, 270].map(|rotation| {
        let mut p = page("ab");
        p.geometry.media_box = Rect {
            x: 0.,
            y: 0.,
            width: 180.,
            height: 260.,
        };
        p.geometry.crop_box = crop;
        p.geometry.rotation = rotation;
        p.text.chars[0].loose_box = clipped;
        p.text.chars[1].loose_box = outside;
        p
    });
    let fixture = Fixture::new(TestIndex::default());
    let core = fixture
        .open(pages.into(), Arc::new(FakeEmbedderFactory), 2)
        .await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    let mut hits = core.search().search(&lib, "ab", 20).await.unwrap().hits;
    hits.sort_by_key(|hit| hit.location.page);
    assert_eq!(hits.len(), 4);
    for (i, h) in hits.iter().enumerate() {
        let loc = &h.location;
        assert_eq!(loc.page, i as u32);
        assert_eq!(loc.rotation, i as u16 * 90);
        assert_eq!(loc.crop_box, PdfRect::from(crop));
        assert_eq!(loc.rects, [PdfRect::from(clipped), PdfRect::from(outside)]);
        let (x, y) = [(0., 0.55), (0.2, 0.), (0.75, 0.2), (0.55, 0.75)][i];
        assert_eq!(
            loc.display_rects,
            [PdfRect {
                x,
                y,
                width: 0.25,
                height: 0.25
            }]
        );
    }
}

#[tokio::test]
async fn search_uses_original_scalar_matches_for_lexical_hits() {
    let fixture = Fixture::new(TestIndex::default());
    let core = fixture
        .open(
            vec![page("🧭 e\u{301} book"), page("other")],
            Arc::new(FakeEmbedderFactory),
            2,
        )
        .await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    let found = core.search().search(&lib, "É book", 5).await.unwrap();
    assert_eq!(found.hits[0].snippet, "🧭 e\u{301} book");
    assert_eq!(found.hits[0].highlights, [2..4, 5..9]);
    assert_eq!(found.hits[0].matched_by, MatchKind::Both);
    assert_eq!(found.hits[1].matched_by, MatchKind::Semantic);
    assert!(found.hits[1].highlights.is_empty());
}

fn first_page() -> PageRequest {
    PageRequest {
        cursor: None,
        limit: 200,
    }
}

async fn assert_saved(core: &Core, found: &SearchResult) {
    let record = core.history().get_search(&found.search_id).await.unwrap();
    assert_eq!(record.summary.query, found.query);
    assert_eq!(record.summary.library_name, "library");
    assert_eq!(record.summary.hit_count, found.hits.len() as i32);
    assert_eq!(
        record.hits,
        found.hits.iter().cloned().map(Some).collect::<Vec<_>>()
    );
}

async fn history_changed(changes: &ChangeStream) {
    tokio::time::timeout(WAIT, async {
        while changes.next().await.unwrap() != DataChange::History {}
    })
    .await
    .unwrap();
}

#[tokio::test]
async fn search_commits_snapshot_even_with_zero_hits() {
    let fixture = Fixture::new(TestIndex::default());
    let core = fixture.start().await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    let changes = core.watch_changes();
    let first = core.search().search(&lib, "first", 10).await.unwrap();
    assert_saved(&core, &first).await;
    let zero = core
        .search()
        .search(&lib, &"x".repeat(513), 10)
        .await
        .unwrap();
    assert!(zero.hits.is_empty());
    assert_saved(&core, &zero).await;
    history_changed(&changes).await;
    drop(core);
    let core = fixture.start().await;
    assert_saved(&core, &first).await;
    assert_saved(&core, &zero).await;
    let history = core.history();
    let page = history
        .list_history(PageRequest {
            cursor: None,
            limit: 1,
        })
        .await
        .unwrap();
    assert_eq!(page.items.len(), 1);
    let HistoryItem::Search { search } = &page.items[0] else {
        panic!("expected search")
    };
    assert_eq!(search.id, zero.search_id);
    assert_eq!(search.hit_count, 0);
    assert!(page.next_cursor.is_some());
    let next = history
        .list_history(PageRequest {
            cursor: page.next_cursor,
            limit: 1,
        })
        .await
        .unwrap();
    let HistoryItem::Search { search } = &next.items[0] else {
        panic!("expected search")
    };
    assert_eq!(search.id, first.search_id);
    assert!(next.next_cursor.is_none());
    for (cursor, limit) in [(None, 0), (None, 201), (Some("missing".into()), 1)] {
        assert_eq!(
            history
                .list_history(PageRequest { cursor, limit })
                .await
                .unwrap_err()
                .code,
            status::INVALID_ARGUMENT
        );
    }
    let changes = core.watch_changes();
    history.delete_search(&first.search_id).await.unwrap();
    history_changed(&changes).await;
    assert_eq!(
        history.get_search(&first.search_id).await.unwrap_err().code,
        status::NOT_FOUND
    );
    assert_eq!(
        history
            .delete_search(&first.search_id)
            .await
            .unwrap_err()
            .code,
        status::NOT_FOUND
    );
    assert_eq!(
        history
            .list_history(first_page())
            .await
            .unwrap()
            .items
            .len(),
        1
    );
}

#[tokio::test]
async fn cancelling_inflight_search_reaches_index_and_does_not_save() {
    let (entered, wait) = tokio::sync::oneshot::channel();
    let (release, resume) = mpsc::channel();
    let (done, cancelled) = tokio::sync::oneshot::channel();
    let gate = Mutex::new(Some((entered, resume, done)));
    let fixture = Fixture::new(TestIndex {
        searched: Some(Box::new(move |route, _, _, _, cancel, _| {
            if route == HitKind::Vector {
                let (entered, resume, done) = gate.lock().unwrap().take().unwrap();
                entered.send(()).unwrap();
                resume.recv_timeout(WAIT).unwrap();
                done.send(cancel.is_cancelled()).unwrap();
            }
            Ok(())
        })),
        ..Default::default()
    });
    let core = fixture.start().await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    let search = core.search();
    let task = tokio::spawn(async move { search.search(&lib, "first", 20).await });
    tokio::time::timeout(WAIT, wait).await.unwrap().unwrap();
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    release.send(()).unwrap();
    assert!(tokio::time::timeout(WAIT, cancelled)
        .await
        .unwrap()
        .unwrap());
    assert!(core
        .history()
        .list_history(first_page())
        .await
        .unwrap()
        .items
        .is_empty());
}

#[tokio::test]
async fn snapshot_write_failure_rolls_back_summary_and_hits() {
    let fixture = Fixture::new(TestIndex::default());
    let core = fixture.start().await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    let db = rusqlite::Connection::open(fixture.dir.path().join("metadata.sqlite3")).unwrap();
    db.execute_batch(
        "CREATE TRIGGER fail_snapshot BEFORE INSERT ON search_hits WHEN NEW.rank = 1
        BEGIN SELECT RAISE(ABORT, 'fixture'); END;",
    )
    .unwrap();
    assert_eq!(
        core.search()
            .search(&lib, "first", 2)
            .await
            .unwrap_err()
            .code,
        status::INTERNAL
    );
    assert!(core
        .history()
        .list_history(first_page())
        .await
        .unwrap()
        .items
        .is_empty());
    assert_eq!(
        db.query_row("SELECT COUNT(*) FROM search_hits", [], |r| r
            .get::<_, i32>(0))
            .unwrap(),
        0
    );
}

#[tokio::test]
async fn history_returns_saved_snapshot_after_rename() {
    let fixture = Fixture::new(TestIndex::default());
    let core = fixture.start().await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    let changes = core.watch_changes();
    let mut found = core.search().search(&lib, "first", 20).await.unwrap();
    history_changed(&changes).await;
    core.documents()
        .rename_document(&docs[0], "new.pdf")
        .await
        .unwrap();
    core.vector_libraries()
        .rename_library(&lib, "another")
        .await
        .unwrap();
    core.vector_libraries().delete_library(&lib).await.unwrap();
    for hit in &mut found.hits {
        hit.doc_name = "new.pdf".into();
    }
    assert_saved(&core, &found).await;
    history_changed(&changes).await;
    drop(core);
    let core = fixture.start().await;
    assert_saved(&core, &found).await;
}

#[tokio::test]
async fn delete_document_clears_live_search_and_historical_snapshot() {
    let fixture = Fixture::new(TestIndex::default());
    let core = fixture.start().await;
    let docs = import(
        &core,
        &[("A.pdf", b"%PDF-A"), ("B.pdf", b"%PDF-B")],
        "default",
    )
    .await;
    let lib = ready(&core, &docs).await;
    let changes = core.watch_changes();
    let found = core.search().search(&lib, "first", 20).await.unwrap();
    history_changed(&changes).await;
    let expected: Vec<_> = found
        .hits
        .iter()
        .map(|h| (h.doc_id != docs[0]).then_some(h.clone()))
        .collect();
    assert_eq!(expected.iter().filter(|h| h.is_none()).count(), 2);
    fixture.index.fail_delete.store(true, Ordering::SeqCst);
    assert_eq!(
        core.documents()
            .delete_documents(&docs[..1])
            .await
            .unwrap_err()
            .code,
        status::STORAGE_FULL
    );
    let record = core.history().get_search(&found.search_id).await.unwrap();
    assert_eq!(record.hits, expected);
    assert_eq!(record.summary.hit_count, 4);
    history_changed(&changes).await;
    let other = core.search().search(&lib, "first", 20).await.unwrap();
    assert_eq!(
        other.coverage,
        SearchCoverage {
            total_docs: 1,
            semantic_docs: 1
        }
    );
    assert!(other.hits.iter().all(|h| h.doc_id == docs[1]));
    drop(core);
    fixture.index.fail_delete.store(false, Ordering::SeqCst);
    let core = fixture.start().await;
    assert_eq!(
        core.history()
            .get_search(&found.search_id)
            .await
            .unwrap()
            .hits,
        expected
    );
    let db = rusqlite::Connection::open(fixture.dir.path().join("metadata.sqlite3")).unwrap();
    assert_eq!(
        db.query_row(
            "SELECT COUNT(*) FROM search_hits WHERE search=?1 AND doc IS NULL AND snapshot IS NULL",
            [found.search_id],
            |r| r.get::<_, i32>(0)
        )
        .unwrap(),
        2
    );
}

#[tokio::test]
async fn delete_document_prevents_inflight_search_republishing() {
    let (entered, wait) = tokio::sync::oneshot::channel();
    let (release, resume) = mpsc::channel();
    let gate = Mutex::new(Some((entered, resume)));
    let fixture = Fixture::new(TestIndex {
        searched: Some(Box::new(move |route, _, _, _, _, hits| {
            if route == HitKind::Vector {
                assert_eq!(hits.len(), 4);
                let (entered, resume) = gate.lock().unwrap().take().unwrap();
                entered.send(()).unwrap();
                resume.recv_timeout(WAIT).unwrap();
            }
            Ok(())
        })),
        ..Default::default()
    });
    let core = fixture.start().await;
    let docs = import(
        &core,
        &[("A.pdf", b"%PDF-A"), ("B.pdf", b"%PDF-B")],
        "default",
    )
    .await;
    let lib = ready(&core, &docs).await;
    let search = core.search();
    let task = tokio::spawn(async move { search.search(&lib, "first", 20).await });
    tokio::time::timeout(WAIT, wait).await.unwrap().unwrap();
    core.documents().delete_documents(&docs[..1]).await.unwrap();
    release.send(()).unwrap();
    let found = task.await.unwrap().unwrap();
    assert_eq!(
        found.coverage,
        SearchCoverage {
            total_docs: 1,
            semantic_docs: 1
        }
    );
    assert_eq!(found.hits.len(), 2);
    assert!(found.hits.iter().all(|hit| hit.doc_id == docs[1]));
    assert_saved(&core, &found).await;
    drop(core);
    let core = fixture.start().await;
    assert_saved(&core, &found).await;
}

#[tokio::test]
async fn waiting_query_overtakes_unsubmitted_batch() {
    let (entered, waiting) = tokio::sync::oneshot::channel();
    let lexical = Mutex::new(Some(entered));
    let fixture = Fixture::new(TestIndex {
        searched: Some(Box::new(move |route, q, _, _, _, _| {
            if route == HitKind::Lexical && q == "later" {
                lexical.lock().unwrap().take().unwrap().send(()).unwrap();
            }
            Ok(())
        })),
        ..Default::default()
    });
    let probe = Arc::new(Probe::default());
    let core = fixture.open(vec![page("text")], probe.clone(), 4).await;
    let docs = import(
        &core,
        &[("A.pdf", b"%PDF-A"), ("B.pdf", b"%PDF-B")],
        "default",
    )
    .await;
    let lib = ready(&core, &docs[..1]).await;
    probe.events.lock().unwrap().clear();
    let (entered, active) = tokio::sync::oneshot::channel();
    let (release, resume) = mpsc::channel();
    *probe.query_gate.lock().unwrap() = Some(Batch {
        entered,
        release: resume,
    });
    let start = |q: &'static str| {
        let search = core.search();
        let id = lib.clone();
        tokio::spawn(async move { search.search(&id, q, 5).await })
    };
    let first = start("early");
    tokio::time::timeout(WAIT, active).await.unwrap().unwrap();
    let changes = core.watch_changes();
    let job = core
        .vector_libraries()
        .add_members(&lib, vec![select(&docs[1])])
        .await
        .unwrap()
        .embed_job
        .unwrap();
    tokio::time::timeout(WAIT, async {
        loop {
            if changes.next().await == Some(DataChange::Documents)
                && core
                    .documents()
                    .get_document(&docs[1])
                    .await
                    .unwrap()
                    .embedding
                    .status
                    .code
                    == status::RUNNING
            {
                break;
            }
        }
    })
    .await
    .unwrap();
    let later = start("later");
    tokio::time::timeout(WAIT, waiting).await.unwrap().unwrap();
    release.send(()).unwrap();
    first.await.unwrap().unwrap();
    later.await.unwrap().unwrap();
    result(&core, &job).await;
    assert_eq!(*probe.events.lock().unwrap(), ["query", "query", "text"]);
}

#[tokio::test]
async fn background_releases_model_while_vector_read_keeps_profile() {
    let (entered, wait) = tokio::sync::oneshot::channel();
    let (release, resume) = mpsc::channel();
    let gate = Mutex::new(Some(Batch {
        entered,
        release: resume,
    }));
    let fixture = Fixture::new(TestIndex {
        searched: Some(Box::new(move |route, _, _, _, _, _| {
            if route == HitKind::Vector {
                let batch = gate.lock().unwrap().take().unwrap();
                batch.entered.send(()).unwrap();
                batch.release.recv_timeout(WAIT).unwrap();
            }
            Ok(())
        })),
        ..Default::default()
    });
    let probe = Arc::new(Probe::default());
    let core = fixture.open(vec![page("text")], probe.clone(), 2).await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    let search = core.search();
    let task = tokio::spawn(async move { search.search(&lib, "text", 1).await });
    tokio::time::timeout(WAIT, wait).await.unwrap().unwrap();
    core.jobs().enter_background().await.unwrap();
    let drops = probe.drops.load(Ordering::SeqCst);
    release.send(()).unwrap();
    assert_eq!(task.await.unwrap().unwrap().coverage.semantic_docs, 1);
    assert_eq!(drops, 1);
}

#[tokio::test]
async fn fractional_crop_keeps_clipped_edges_inside_display() {
    let mut p = page("A");
    p.geometry.media_box = Rect {
        x: 0.,
        y: 0.,
        width: 1000.,
        height: 1000.,
    };
    p.geometry.crop_box = Rect {
        x: 128.1,
        y: 128.1,
        width: 792.3,
        height: 792.3,
    };
    p.text.chars[0].loose_box = Rect {
        x: 920.1,
        y: 920.1,
        width: 12.,
        height: 12.,
    };
    let pages = [0, 180, 270].map(|rotation| {
        let mut copy = p.clone();
        copy.geometry.rotation = rotation;
        copy
    });
    let fixture = Fixture::new(TestIndex::default());
    let core = fixture
        .open(pages.into(), Arc::new(FakeEmbedderFactory), 2)
        .await;
    let docs = import(&core, &[("A.pdf", b"%PDF-A")], "default").await;
    let lib = ready(&core, &docs).await;
    let hits = core.search().search(&lib, "A", 5).await.unwrap().hits;
    assert_eq!(hits.len(), 3);
    for hit in hits {
        let rect = hit.location.display_rects[0];
        assert!(
            (0.0..=1.0).contains(&rect.x) && (0.0..=1.0).contains(&rect.y),
            "{rect:?}"
        );
    }
}
