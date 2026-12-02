#![cfg(feature = "testing")]

use std::sync::Mutex;

use mk_ports::conformance::{index_store_suite, SuiteError};
use mk_ports::fake::FakeIndexStore;
use mk_ports::{
    CancelToken, Chunk, ChunkId, DocId, DocSet, EmbeddingProfile, IndexHit, IndexStore, Result,
    Vector,
};

#[test]
fn fake_index_passes_the_store_contract() {
    index_store_suite(|| Ok(Box::new(FakeIndexStore::default()))).unwrap();
}

#[derive(Default)]
struct BrokenIndex {
    index: FakeIndexStore,
    stored_docs: Mutex<DocSet>,
    ignore_scope: bool,
}

impl IndexStore for BrokenIndex {
    fn put_chunks(&self, doc: &DocId, chunks: &[Chunk]) -> Result<()> {
        self.index.put_chunks(doc, chunks)?;
        self.stored_docs.lock().unwrap().0.insert(doc.clone());
        Ok(())
    }

    fn document_chunks(&self, doc: &DocId) -> Result<Vec<Chunk>> {
        self.index.document_chunks(doc)
    }

    fn put_vectors(
        &self,
        doc: &DocId,
        profile: &EmbeddingProfile,
        vectors: &[Vector],
    ) -> Result<()> {
        self.index.put_vectors(doc, profile, vectors)
    }

    fn vector_profiles(&self, doc: &DocId) -> Result<Vec<EmbeddingProfile>> {
        self.index.vector_profiles(doc)
    }

    fn delete_vectors(&self, profile: &EmbeddingProfile) -> Result<()> {
        self.index.delete_vectors(profile)
    }

    fn delete_document(&self, doc: &DocId) -> Result<()> {
        self.index.delete_document(doc)?;
        self.stored_docs.lock().unwrap().0.remove(doc);
        Ok(())
    }

    fn search_vector(
        &self,
        profile: &EmbeddingProfile,
        v: &Vector,
        k: usize,
        docs: &DocSet,
        cancel: &CancelToken,
    ) -> Result<Vec<IndexHit>> {
        self.index.search_vector(profile, v, k, docs, cancel)
    }

    fn search_lexical(
        &self,
        q: &str,
        k: usize,
        docs: &DocSet,
        cancel: &CancelToken,
    ) -> Result<Vec<IndexHit>> {
        if self.ignore_scope {
            return self
                .index
                .search_lexical(q, k, &self.stored_docs.lock().unwrap(), cancel);
        }
        let mut hits = self.index.search_lexical(q, k, docs, cancel)?;
        for hit in &mut hits {
            hit.matches.clear();
        }
        Ok(hits)
    }

    fn get_chunks(&self, ids: &[ChunkId]) -> Result<Vec<Chunk>> {
        self.index.get_chunks(ids)
    }

    fn format_version(&self) -> u32 {
        self.index.format_version()
    }
}

#[test]
fn index_suite_rejects_lexical_hits_outside_the_requested_documents() {
    assert_eq!(
        index_store_suite(|| Ok(Box::new(BrokenIndex {
            ignore_scope: true,
            ..BrokenIndex::default()
        }))),
        Err(SuiteError::Violation("lexical search document scope")),
    );
}

#[test]
fn index_suite_rejects_lexical_hits_missing_highlight_ranges() {
    assert_eq!(
        index_store_suite(|| Ok(Box::new(BrokenIndex::default()))),
        Err(SuiteError::Violation(
            "short CJK matches include original-text highlights"
        )),
    );
}
