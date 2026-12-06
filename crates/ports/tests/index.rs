#![cfg(feature = "testing")]

use std::sync::Mutex;

use mk_ports::conformance::{index_store_suite, SuiteError};
use mk_ports::fake::FakeIndexStore;
use mk_ports::{
    CancelToken, Chunk, ChunkId, DocId, DocSet, EmbeddingProfile, IndexHit, IndexStore, PortError,
    Result, Vector,
};

#[test]
fn fake_index_passes_the_store_contract() {
    index_store_suite(|| Ok(Box::new(FakeIndexStore::default()))).unwrap();
}

#[derive(Clone, Copy)]
enum IndexFault {
    LexicalScope,
    LexicalHighlights,
    ProfileVersion,
    VectorCount,
    FailedVectorWrite,
}

struct BrokenIndex {
    index: FakeIndexStore,
    stored_docs: Mutex<DocSet>,
    fault: IndexFault,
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
        if matches!(self.fault, IndexFault::ProfileVersion) {
            let profile = EmbeddingProfile {
                preprocessing_version: 1,
                ..profile.clone()
            };
            return self.index.put_vectors(doc, &profile, vectors);
        }
        let result = self.index.put_vectors(doc, profile, vectors);
        if result == Err(PortError::InvalidArgument) {
            match self.fault {
                IndexFault::VectorCount => return Ok(()),
                IndexFault::FailedVectorWrite => {
                    // The changed top score stays higher than the second hit's score.
                    self.index.put_vectors(
                        doc,
                        profile,
                        &[Vector(vec![0.8, 0.6]), vectors[0].clone()],
                    )?;
                }
                _ => {}
            }
        }
        result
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
        if matches!(self.fault, IndexFault::LexicalScope) {
            return self
                .index
                .search_lexical(q, k, &self.stored_docs.lock().unwrap(), cancel);
        }
        let mut hits = self.index.search_lexical(q, k, docs, cancel)?;
        if matches!(self.fault, IndexFault::LexicalHighlights) {
            for hit in &mut hits {
                hit.matches.clear();
            }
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

fn rejects(fault: IndexFault, violation: &'static str) {
    assert_eq!(
        index_store_suite(|| Ok(Box::new(BrokenIndex {
            index: FakeIndexStore::default(),
            stored_docs: Mutex::default(),
            fault,
        }))),
        Err(SuiteError::Violation(violation)),
    );
}

#[test]
fn index_suite_rejects_lexical_hits_outside_the_requested_documents() {
    rejects(IndexFault::LexicalScope, "lexical search document scope");
}

#[test]
fn index_suite_rejects_lexical_hits_missing_highlight_ranges() {
    rejects(
        IndexFault::LexicalHighlights,
        "short CJK matches include original-text highlights",
    );
}

#[test]
fn index_suite_detects_aliasing_preprocessing_versions() {
    rejects(
        IndexFault::ProfileVersion,
        "profiles that differ only by preprocessing version retain separate vectors",
    );
}

#[test]
fn index_suite_detects_bad_vector_count_handling() {
    rejects(
        IndexFault::VectorCount,
        "a mismatched vector count is rejected",
    );
    rejects(
        IndexFault::FailedVectorWrite,
        "a failed vector write preserves the original vectors",
    );
}
