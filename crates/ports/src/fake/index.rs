use std::collections::BTreeMap;
use std::ops::Range;
use std::sync::{Mutex, MutexGuard};

use crate::{
    CancelToken, Chunk, ChunkId, DocId, DocSet, EmbeddingProfile, HitKind, IndexHit, IndexStore,
    PortError, Result, Vector,
};

use super::check;

mod lexical;

use lexical::LexicalText;

struct IndexedChunk {
    chunk: Chunk,
    lexical: LexicalText,
}

struct IndexedDocument {
    chunks: Vec<IndexedChunk>,
    vectors: BTreeMap<EmbeddingProfile, Vec<Vector>>,
}

/// In-memory lexical search and exact vector search over separate profiles.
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
        score: impl Fn(&IndexedDocument, usize, &IndexedChunk) -> Option<(f32, Vec<Range<usize>>)>,
    ) -> Result<Vec<IndexHit>> {
        let documents = self.lock();
        let mut hits = Vec::new();
        for doc in &docs.0 {
            check(cancel)?;
            if let Some(document) = documents.get(doc) {
                for (index, chunk) in document.chunks.iter().enumerate() {
                    check(cancel)?;
                    if let Some((score, matches)) = score(document, index, chunk) {
                        hits.push(IndexHit {
                            chunk: chunk.chunk.clone(),
                            score,
                            kind,
                            matches,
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
        if chunks.is_empty() || chunks.iter().any(|chunk| &chunk.doc_id != doc) {
            return Err(PortError::InvalidArgument);
        }
        let indexed_chunks = chunks
            .iter()
            .cloned()
            .map(|chunk| IndexedChunk {
                lexical: LexicalText::new(&chunk.text),
                chunk,
            })
            .collect();
        // Replacing chunks invalidates vectors that used their old contents or order.
        self.lock().insert(
            doc.clone(),
            IndexedDocument {
                chunks: indexed_chunks,
                vectors: BTreeMap::new(),
            },
        );
        Ok(())
    }

    fn document_chunks(&self, doc: &DocId) -> Result<Vec<Chunk>> {
        let documents = self.lock();
        let document = documents.get(doc).ok_or(PortError::InvalidArgument)?;
        Ok(document
            .chunks
            .iter()
            .map(|entry| entry.chunk.clone())
            .collect())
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
            let score = stored.0.iter().zip(&v.0).map(|(a, b)| a * b).sum();
            Some((score, Vec::new()))
        })
    }

    fn search_lexical(
        &self,
        q: &str,
        k: usize,
        docs: &DocSet,
        cancel: &CancelToken,
    ) -> Result<Vec<IndexHit>> {
        let terms = LexicalText::query(q);
        if terms.is_empty() {
            check(cancel)?;
            return Ok(Vec::new());
        }
        self.search(docs, k, HitKind::Lexical, cancel, |_, _, chunk| {
            chunk.lexical.score(&terms)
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
                    .map(|entry| &entry.chunk)
                    .find(|chunk| &chunk.id == id)
                    .cloned()
            })
            .collect())
    }

    fn format_version(&self) -> u32 {
        1
    }
}
