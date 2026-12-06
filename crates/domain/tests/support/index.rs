use mk_ports::{fake::FakeIndexStore, IndexStore};
use std::{sync::Mutex, time::Duration};

type IndexGate = (
    tokio::sync::oneshot::Sender<()>,
    std::sync::mpsc::Receiver<()>,
);

#[derive(Default)]
pub struct TestIndex {
    pub index: FakeIndexStore,
    pub fail_delete: std::sync::atomic::AtomicBool,
    pub delete_gate: Mutex<Option<IndexGate>>,
    pub put_gate: Mutex<Option<IndexGate>>,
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
        if let Some((entered, release)) = self.put_gate.lock().unwrap().take() {
            entered.send(()).unwrap();
            release.recv_timeout(Duration::from_secs(5)).unwrap();
        }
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
