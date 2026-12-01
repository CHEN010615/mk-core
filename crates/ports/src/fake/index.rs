use std::collections::BTreeMap;
use std::sync::{Mutex, MutexGuard};

use crate::{
    CancelToken, Chunk, ChunkId, DocId, DocSet, EmbeddingProfile, HitKind, IndexHit, IndexStore,
    PortError, Result, Vector,
};

use super::check;

struct IndexedDocument {
    chunks: Vec<Chunk>,
    vectors: BTreeMap<EmbeddingProfile, Vec<Vector>>,
}

/// In-memory exact search with one lexical index and separate vectors per profile.
#[derive(Default)]
pub struct FakeIndexStore {
    documents: Mutex<BTreeMap<DocId, IndexedDocument>>,
}

impl FakeIndexStore {
    fn lock(&self) -> MutexGuard<'_, BTreeMap<DocId, IndexedDocument>> {
        self.documents.lock().expect("fake index mutex poisoned")
    }

    fn search(
        &self,
        docs: &DocSet,
        k: usize,
        kind: HitKind,
        cancel: &CancelToken,
        score: impl Fn(&IndexedDocument, usize, &Chunk) -> Option<f32>,
    ) -> Result<Vec<IndexHit>> {
        let documents = self.lock();
        let mut hits = Vec::new();
        for doc in &docs.0 {
            check(cancel)?;
            if let Some(document) = documents.get(doc) {
                for (index, chunk) in document.chunks.iter().enumerate() {
                    check(cancel)?;
                    if let Some(score) = score(document, index, chunk) {
                        hits.push(IndexHit {
                            chunk: chunk.clone(),
                            score,
                            kind,
                        });
                    }
                }
            }
        }
        check(cancel)?;
        hits.sort_by(|left, right| right.score.total_cmp(&left.score));
        hits.truncate(k);
        Ok(hits)
    }
}

impl IndexStore for FakeIndexStore {
    fn put_chunks(&self, doc: &DocId, chunks: &[Chunk]) -> Result<()> {
        if chunks.iter().any(|chunk| &chunk.doc_id != doc) {
            return Err(PortError::InvalidArgument);
        }
        // Replacing chunks invalidates vectors that used their old contents or order.
        self.lock().insert(
            doc.clone(),
            IndexedDocument {
                chunks: chunks.to_vec(),
                vectors: BTreeMap::new(),
            },
        );
        Ok(())
    }

    fn put_vectors(
        &self,
        doc: &DocId,
        profile: &EmbeddingProfile,
        vectors: &[Vector],
    ) -> Result<()> {
        let mut documents = self.lock();
        let document = documents.get_mut(doc).ok_or(PortError::InvalidArgument)?;
        if vectors.len() != document.chunks.len()
            || vectors
                .iter()
                .any(|vector| vector.0.len() != profile.dimensions.get())
        {
            return Err(PortError::InvalidArgument);
        }
        document.vectors.insert(profile.clone(), vectors.to_vec());
        Ok(())
    }

    fn vector_profiles(&self, doc: &DocId) -> Result<Vec<EmbeddingProfile>> {
        Ok(self
            .lock()
            .get(doc)
            .into_iter()
            .flat_map(|document| document.vectors.keys().cloned())
            .collect())
    }

    fn delete_vectors(&self, profile: &EmbeddingProfile) -> Result<()> {
        for document in self.lock().values_mut() {
            document.vectors.remove(profile);
        }
        Ok(())
    }

    fn delete_document(&self, doc: &DocId) -> Result<()> {
        self.lock().remove(doc);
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
        if v.0.len() != profile.dimensions.get() {
            return Err(PortError::InvalidArgument);
        }
        self.search(docs, k, HitKind::Vector, cancel, |document, index, _| {
            let stored = &document.vectors.get(profile)?[index];
            Some(stored.0.iter().zip(&v.0).map(|(a, b)| a * b).sum())
        })
    }

    fn search_lexical(
        &self,
        q: &str,
        k: usize,
        docs: &DocSet,
        cancel: &CancelToken,
    ) -> Result<Vec<IndexHit>> {
        self.search(docs, k, HitKind::Lexical, cancel, |_, _, chunk| {
            if q.is_empty() {
                return None;
            }
            let occurrences = chunk.text.matches(q).count();
            (occurrences > 0).then_some(occurrences as f32)
        })
    }

    fn get_chunks(&self, ids: &[ChunkId]) -> Result<Vec<Chunk>> {
        let documents = self.lock();
        Ok(ids
            .iter()
            .filter_map(|id| {
                documents
                    .values()
                    .flat_map(|document| &document.chunks)
                    .find(|chunk| &chunk.id == id)
                    .cloned()
            })
            .collect())
    }

    fn format_version(&self) -> u32 {
        1
    }
}
