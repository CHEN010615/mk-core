//! The SQLite implementation of the index port.

mod lexical;
mod storage;
mod vector;

use std::num::NonZeroUsize;
use std::path::Path;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Mutex, MutexGuard, RwLock};

use mk_ports::{
    CancelToken, Chunk, ChunkId, DocId, DocSet, EmbeddingProfile, IndexHit, IndexStore, PortError,
    Result, Vector,
};
use rusqlite::{params, Connection, OptionalExtension};

use storage::{
    check, chunk, doc_key, open_database, profile_key, read_profile, read_snapshot, sql,
    CHUNK_COLUMNS, FORMAT_VERSION,
};
use vector::{Query, VectorCache};

/// Resource budget assigned to the index by the composition root.
pub struct IndexOptions {
    pub read_connections: NonZeroUsize,
    /// Budget for the resident int8 cache. A smaller budget uses batched reads from SQLite.
    pub vector_cache_bytes: usize,
}

/// SQLite-backed lexical and vector index. Writes commit per document.
pub struct SqliteIndexStore {
    writer: Mutex<Connection>,
    readers: Vec<Mutex<Connection>>,
    next_reader: AtomicUsize,
    cache: RwLock<Option<VectorCache>>,
    vector_cache_bytes: usize,
}

impl SqliteIndexStore {
    pub fn open(path: impl AsRef<Path>, options: IndexOptions) -> Result<Self> {
        let path = path.as_ref();
        let writer = open_database(path, true)?;
        let readers = (0..options.read_connections.get())
            .map(|_| open_database(path, false).map(Mutex::new))
            .collect::<Result<_>>()?;
        Ok(Self {
            writer: Mutex::new(writer),
            readers,
            next_reader: AtomicUsize::new(0),
            cache: RwLock::new(None),
            vector_cache_bytes: options.vector_cache_bytes,
        })
    }

    fn reader(&self) -> MutexGuard<'_, Connection> {
        let index = self.next_reader.fetch_add(1, Ordering::Relaxed) % self.readers.len();
        self.readers[index]
            .lock()
            .expect("index reader mutex poisoned")
    }
}

impl IndexStore for SqliteIndexStore {
    fn put_chunks(&self, doc: &DocId, chunks: &[Chunk]) -> Result<()> {
        if chunks.is_empty() || chunks.iter().any(|c| &c.doc_id != doc) {
            return Err(PortError::InvalidArgument);
        }
        let mut writer = self.writer.lock().expect("index writer mutex poisoned");
        let tx = sql(writer.transaction())?;
        let key = sql(tx.query_row(
            "INSERT INTO documents(doc_id) VALUES (?1)
             ON CONFLICT(doc_id) DO UPDATE SET doc_id=excluded.doc_id RETURNING doc_key",
            [&doc.0],
            |row| row.get(0),
        ))?;
        sql(tx.execute("DELETE FROM lexical_postings WHERE doc_key=?1", [key]))?;
        sql(tx.execute("DELETE FROM chunks WHERE doc_key=?1", [key]))?;
        storage::insert_chunks(&tx, key, chunks)?;
        let mut cache = self.cache.write().expect("index cache lock poisoned");
        sql(tx.commit())?;
        if let Some(cache) = cache.as_mut() {
            cache.remove_document(key);
        }
        Ok(())
    }

    fn document_chunks(&self, doc: &DocId) -> Result<Vec<Chunk>> {
        let reader = self.reader();
        let mut stmt = sql(reader.prepare_cached(&format!(
            "SELECT {CHUNK_COLUMNS} FROM documents d JOIN chunks c USING(doc_key)
             WHERE d.doc_id=?1 ORDER BY c.ordinal"
        )))?;
        let chunks =
            sql(sql(stmt.query_map([&doc.0], chunk))?.collect::<rusqlite::Result<Vec<_>>>())?;
        if chunks.is_empty() {
            return Err(PortError::InvalidArgument);
        }
        Ok(chunks)
    }

    fn put_vectors(
        &self,
        doc: &DocId,
        profile: &EmbeddingProfile,
        vectors: &[Vector],
    ) -> Result<()> {
        let dimensions = profile.dimensions.get();
        if vectors.iter().any(|v| v.0.len() != dimensions) {
            return Err(PortError::InvalidArgument);
        }
        let mut writer = self.writer.lock().expect("index writer mutex poisoned");
        let tx = sql(writer.transaction())?;
        let key = doc_key(&tx, doc)?.ok_or(PortError::InvalidArgument)?;
        let rowids: Vec<i64> = {
            let mut stmt = sql(
                tx.prepare_cached("SELECT rowid FROM chunks WHERE doc_key=?1 ORDER BY ordinal")
            )?;
            let rows = sql(stmt.query_map([key], |row| row.get(0)))?;
            sql(rows.collect())?
        };
        if rowids.len() != vectors.len() {
            return Err(PortError::InvalidArgument);
        }
        let profile_key = storage::insert_profile(&tx, profile)?;
        vector::put_document(&tx, profile_key, &rowids, vectors)?;
        // Publish invalidation with the commit. The next read refreshes only this document.
        let mut cache = self.cache.write().expect("index cache lock poisoned");
        sql(tx.commit())?;
        if let Some(active) = cache.as_mut().filter(|cache| &cache.profile == profile) {
            if !active.invalidate_document(key, doc, rowids.len(), self.vector_cache_bytes) {
                *cache = None;
            }
        }
        Ok(())
    }

    fn vector_profiles(&self, doc: &DocId) -> Result<Vec<EmbeddingProfile>> {
        let reader = self.reader();
        let mut stmt = sql(reader.prepare_cached(
            "SELECT model_id, model_sha256, dimensions, max_tokens, document_prefix, query_prefix,
                    pooling, quantization, preprocessing_version
             FROM profiles p WHERE EXISTS (
                 SELECT 1 FROM documents d JOIN chunks c USING(doc_key) JOIN vectors v ON v.chunk_rowid=c.rowid
                 WHERE d.doc_id=?1 AND v.profile_key=p.profile_key
             )",
        ))?;
        let rows = sql(stmt.query_map([&doc.0], read_profile))?;
        sql(rows.collect())
    }

    fn delete_vectors(&self, profile: &EmbeddingProfile) -> Result<()> {
        let mut writer = self.writer.lock().expect("index writer mutex poisoned");
        let tx = sql(writer.transaction())?;
        if let Some(key) = profile_key(&tx, profile)? {
            sql(tx.execute("DELETE FROM profiles WHERE profile_key=?1", [key]))?;
        }
        let mut cache = self.cache.write().expect("index cache lock poisoned");
        sql(tx.commit())?;
        if cache
            .as_ref()
            .is_some_and(|active| &active.profile == profile)
        {
            *cache = None;
        }
        Ok(())
    }

    fn delete_document(&self, doc: &DocId) -> Result<()> {
        let mut writer = self.writer.lock().expect("index writer mutex poisoned");
        let tx = sql(writer.transaction())?;
        let deleted = sql(tx
            .query_row(
                "DELETE FROM documents WHERE doc_id=?1 RETURNING doc_key",
                [&doc.0],
                |row| row.get(0),
            )
            .optional())?;
        let mut cache = self.cache.write().expect("index cache lock poisoned");
        sql(tx.commit())?;
        if let (Some(cache), Some(key)) = (cache.as_mut(), deleted) {
            cache.remove_document(key);
        }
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
        check(cancel)?;
        if v.0.len() != profile.dimensions.get() || v.0.iter().any(|value| !value.is_finite()) {
            return Err(PortError::InvalidArgument);
        }
        if k == 0 || docs.0.is_empty() {
            return Ok(Vec::new());
        }
        let query = Query::new(&v.0, k, docs, cancel);
        // A busy SQLite reader must never keep writers from publishing their commit.
        let mut reader = self.reader();
        check(cancel)?;
        let cache = self.cache.read().expect("index cache lock poisoned");
        check(cancel)?;
        if let Some(active) = cache
            .as_ref()
            .filter(|cache| &cache.profile == profile && !cache.needs_refresh())
        {
            return read_snapshot(&mut reader, cancel, |db| active.search(db, &query));
        }
        drop(cache);

        let mut cache = self.cache.write().expect("index cache lock poisoned");
        check(cancel)?;
        read_snapshot(&mut reader, cancel, |db| {
            if let Some(active) = cache.as_mut().filter(|cache| &cache.profile == profile) {
                active.refresh(db, cancel)?;
                return active.search(db, &query);
            }
            let Some(key) = profile_key(db, profile)? else {
                return Ok(Vec::new());
            };
            if let Some(plan) =
                vector::cache_plan(db, key, profile, self.vector_cache_bytes, cancel)?
            {
                // Release the old profile before allocating the new profile.
                *cache = None;
                let mut active = VectorCache::from_plan(key, profile, plan);
                active.refresh(db, cancel)?;
                return cache.insert(active).search(db, &query);
            }
            drop(cache);
            vector::search_sqlite(db, key, &query)
        })
    }

    fn search_lexical(
        &self,
        q: &str,
        k: usize,
        docs: &DocSet,
        cancel: &CancelToken,
    ) -> Result<Vec<IndexHit>> {
        check(cancel)?;
        if k == 0 || docs.0.is_empty() {
            return Ok(Vec::new());
        }
        let terms = lexical::query_terms(q);
        if terms.is_empty() {
            check(cancel)?;
            return Ok(Vec::new());
        }
        read_snapshot(&mut self.reader(), cancel, |db| {
            lexical::search(db, &terms, k, docs, cancel)
        })
    }

    fn get_chunks(&self, ids: &[ChunkId]) -> Result<Vec<Chunk>> {
        let mut reader = self.reader();
        let tx = sql(reader.transaction())?;
        let mut stmt = sql(tx.prepare_cached(&format!(
            "SELECT {CHUNK_COLUMNS} FROM chunks c JOIN documents d USING(doc_key) WHERE c.chunk_id=?1"
        )))?;
        let mut chunks = Vec::new();
        for id in ids {
            if let Some(chunk) = sql(stmt.query_row(params![id.0], chunk).optional())? {
                chunks.push(chunk);
            }
        }
        Ok(chunks)
    }

    fn format_version(&self) -> u32 {
        FORMAT_VERSION
    }
}

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use mk_ports::Pooling;

    use super::*;

    #[test]
    fn vector_waiting_for_a_reader_does_not_block_a_write_commit() {
        let dir = tempfile::tempdir().unwrap();
        let index = SqliteIndexStore::open(
            dir.path().join("index.sqlite"),
            IndexOptions {
                read_connections: NonZeroUsize::MIN,
                vector_cache_bytes: 4096,
            },
        )
        .unwrap();
        let profile = EmbeddingProfile {
            model_id: "model".into(),
            model_sha256: [0; 32],
            dimensions: NonZeroUsize::new(2).unwrap(),
            max_tokens: 1,
            document_prefix: String::new(),
            query_prefix: String::new(),
            pooling: Pooling::Mean,
            quantization: String::new(),
            preprocessing_version: 1,
        };
        let doc = DocId("example".into());
        let chunk = Chunk {
            id: ChunkId("chunk".into()),
            doc_id: doc.clone(),
            page: 0,
            char_range: 0..1,
            text: "x".into(),
            line_rects: Vec::new(),
        };
        let query = Vector(vec![1.0, 0.0]);
        index.put_chunks(&doc, &[chunk]).unwrap();
        index
            .put_vectors(&doc, &profile, std::slice::from_ref(&query))
            .unwrap();
        let docs = [doc.clone()].into_iter().collect();
        let cancel = CancelToken::new();
        assert_eq!(
            index
                .search_vector(&profile, &query, 1, &docs, &cancel)
                .unwrap()[0]
                .score,
            1.0
        );

        let occupied = index.readers[0].lock().unwrap();
        let prior = index.next_reader.load(Ordering::Relaxed);
        std::thread::scope(|scope| {
            let wait = scope.spawn(|| index.search_vector(&profile, &query, 1, &docs, &cancel));
            // The reader advances the counter before taking its lock.
            let deadline = Instant::now() + Duration::from_secs(5);
            while index.next_reader.load(Ordering::Relaxed) == prior && Instant::now() < deadline {
                std::thread::yield_now();
            }
            let waiting = index.next_reader.load(Ordering::Relaxed) != prior;
            let cache_available = index.cache.try_write().is_ok();
            let write = (waiting && cache_available)
                .then(|| index.put_vectors(&doc, &profile, &[Vector(vec![0.0, 1.0])]));
            drop(occupied);
            let hits = wait.join().unwrap().unwrap();
            assert!(waiting, "vector search must be waiting for the reader");
            assert!(
                cache_available,
                "waiting for a reader must not hold the cache lock"
            );
            write.unwrap().unwrap();
            assert_eq!(hits[0].score, 0.0);
        });
    }
}
