use std::collections::BTreeMap;
use std::mem::size_of;

use mk_ports::{
    CancelToken, DocId, DocSet, EmbeddingProfile, HitKind, IndexHit, PortError, Result, Vector,
};
use rusqlite::{params, Connection, Row};
use wide::{f32x4, i32x4, u8x16};

use crate::storage::{check, chunk_by_rowid, sql, TopHits};

const BATCH: usize = 512;

fn encode(vector: &Vector, blob: &mut Vec<u8>) -> Result<()> {
    let mut max = 0.0_f32;
    for value in &vector.0 {
        if !value.is_finite() {
            return Err(PortError::InvalidArgument);
        }
        max = max.max(value.abs());
    }
    let scale = max / 127.0;
    if scale <= 0.0 {
        return Err(PortError::InvalidArgument);
    }
    blob.clear();
    blob.extend_from_slice(&scale.to_le_bytes());
    blob.extend(
        vector
            .0
            .iter()
            .map(|v| (v / scale).round().clamp(-127.0, 127.0) as i8 as u8),
    );
    Ok(())
}

fn read_blob<'a>(row: &'a Row<'_>, column: usize, dimensions: usize) -> Result<(&'a [u8], f32)> {
    let blob = sql(row.get_ref(column))?;
    let blob = blob.as_blob().map_err(|_| PortError::StorageCorrupted)?;
    let (scale, bytes) = blob
        .split_first_chunk::<4>()
        .ok_or(PortError::StorageCorrupted)?;
    let scale = f32::from_le_bytes(*scale);
    if bytes.len() != dimensions || !scale.is_finite() || scale <= 0.0 {
        return Err(PortError::StorageCorrupted);
    }
    Ok((
        bytes,
        inverse_norm(bytes).ok_or(PortError::StorageCorrupted)?,
    ))
}

fn inverse_norm(bytes: &[u8]) -> Option<f32> {
    let squared: u64 = bytes
        .iter()
        .map(|&byte| {
            let value = i32::from(byte as i8);
            (value * value) as u64
        })
        .sum();
    (squared != 0).then(|| (squared as f32).sqrt().recip())
}

struct DocumentVectors {
    doc: DocId,
    count: usize,
    data: Option<DocumentData>,
}

impl DocumentVectors {
    fn cost(doc: &DocId, count: usize, dimensions: usize) -> usize {
        // Include per-document allocation and hash table overhead as well as vector payload.
        count
            .saturating_mul(dimensions.saturating_add(size_of::<(i64, f32)>()))
            .saturating_add(2 * size_of::<Self>())
            .saturating_add(doc.0.len())
    }
}

struct DocumentData {
    rows: Vec<(i64, f32)>,
    bytes: Vec<u8>,
}

impl DocumentData {
    fn new(count: usize, dimensions: usize) -> Result<Self> {
        let mut rows = Vec::new();
        let mut bytes = Vec::new();
        reserve(&mut rows, count)?;
        let length = count
            .checked_mul(dimensions)
            .ok_or(PortError::OutOfMemory)?;
        reserve(&mut bytes, length)?;
        Ok(Self { rows, bytes })
    }
}

fn reserve<T>(vec: &mut Vec<T>, count: usize) -> Result<()> {
    vec.try_reserve_exact(count)
        .map_err(|_| PortError::OutOfMemory)
}

pub(crate) fn put_document(
    db: &Connection,
    profile: i64,
    rowids: &[i64],
    vectors: &[Vector],
) -> Result<()> {
    let mut put = sql(db.prepare_cached(
        "INSERT INTO vectors(profile_key, chunk_rowid, data) VALUES (?1, ?2, ?3)
         ON CONFLICT(profile_key, chunk_rowid) DO UPDATE SET data=excluded.data",
    ))?;
    let mut blob = Vec::new();
    for (&rowid, vector) in rowids.iter().zip(vectors) {
        encode(vector, &mut blob)?;
        sql(put.execute(params![profile, rowid, blob]))?;
    }
    Ok(())
}

// Unpacking a byte with itself fills each i32 lane with copies of that byte.
// The arithmetic shift then sign-extends the result on either byte order.
fn signed_lanes(spread: u8x16) -> f32x4 {
    (i32x4::from_ne_bytes(spread.to_array()) >> 24_i32).round_float()
}

pub(crate) struct Query<'a> {
    vector: &'a [f32],
    lanes: Vec<f32x4>,
    count: usize,
    docs: &'a DocSet,
    cancel: &'a CancelToken,
}

impl<'a> Query<'a> {
    pub(crate) fn new(
        vector: &'a [f32],
        count: usize,
        docs: &'a DocSet,
        cancel: &'a CancelToken,
    ) -> Self {
        let lanes = vector
            .as_chunks::<4>()
            .0
            .iter()
            .copied()
            .map(f32x4::new)
            .collect();
        Self {
            vector,
            lanes,
            count,
            docs,
            cancel,
        }
    }

    fn score(&self, bytes: &[u8], inverse_norm: f32) -> f64 {
        let (groups, tail) = bytes.as_chunks::<16>();
        let mut sums = [f32x4::ZERO; 4];
        for (group, query) in groups.iter().zip(self.lanes.as_chunks::<4>().0) {
            let packed = u8x16::new(*group);
            let low = u8x16::unpack_low(packed, packed);
            let high = u8x16::unpack_high(packed, packed);
            sums[0] = signed_lanes(u8x16::unpack_low(low, low)).mul_add(query[0], sums[0]);
            sums[1] = signed_lanes(u8x16::unpack_high(low, low)).mul_add(query[1], sums[1]);
            sums[2] = signed_lanes(u8x16::unpack_low(high, high)).mul_add(query[2], sums[2]);
            sums[3] = signed_lanes(u8x16::unpack_high(high, high)).mul_add(query[3], sums[3]);
        }
        let mut dot = (sums[0] + sums[1] + sums[2] + sums[3]).reduce_add();
        for (&q, &b) in self.vector[groups.len() * 16..].iter().zip(tail) {
            dot += q * f32::from(b as i8);
        }
        f64::from(dot * inverse_norm)
    }

    fn finish(&self, db: &Connection, top: TopHits) -> Result<Vec<IndexHit>> {
        check(self.cancel)?;
        top.finish()
            .into_iter()
            .map(|(id, score)| {
                check(self.cancel)?;
                let chunk = chunk_by_rowid(db, id)?;
                Ok(IndexHit {
                    chunk,
                    score,
                    kind: HitKind::Vector,
                    matches: Vec::new(),
                })
            })
            .collect()
    }
}

type CachePlan = Vec<(i64, DocId, usize)>;

pub(crate) fn cache_plan(
    db: &Connection,
    key: i64,
    profile: &EmbeddingProfile,
    budget: usize,
    cancel: &CancelToken,
) -> Result<Option<CachePlan>> {
    if budget == 0 {
        return Ok(None);
    }
    let mut stmt = sql(db.prepare_cached(
        "SELECT d.doc_key, d.doc_id, count(*)
         FROM documents d
         CROSS JOIN chunks c INDEXED BY chunks_rank_metadata USING(doc_key)
         CROSS JOIN vectors v INDEXED BY vector_profile_membership ON c.rowid=v.chunk_rowid
         WHERE v.profile_key=?1 GROUP BY d.doc_key",
    ))?;
    let mut rows = sql(stmt.query([key]))?;
    let mut cost = 0_usize;
    let mut plan = Vec::new();
    while let Some(row) = sql(rows.next())? {
        check(cancel)?;
        let doc = DocId(sql(row.get(1))?);
        let count = sql(row.get(2))?;
        cost = cost.saturating_add(DocumentVectors::cost(&doc, count, profile.dimensions.get()));
        if cost > budget {
            return Ok(None);
        }
        plan.push((sql(row.get(0))?, doc, count));
    }
    Ok(Some(plan))
}

pub(crate) struct VectorCache {
    pub(crate) profile: EmbeddingProfile,
    profile_key: i64,
    documents: BTreeMap<i64, DocumentVectors>,
    cost: usize,
}

impl VectorCache {
    pub(crate) fn from_plan(profile_key: i64, profile: &EmbeddingProfile, plan: CachePlan) -> Self {
        let mut cache = Self {
            profile: profile.clone(),
            profile_key,
            documents: BTreeMap::new(),
            cost: 0,
        };
        let dimensions = profile.dimensions.get();
        for (key, doc, count) in plan {
            cache.cost += DocumentVectors::cost(&doc, count, dimensions);
            cache.documents.insert(
                key,
                DocumentVectors {
                    doc,
                    count,
                    data: None,
                },
            );
        }
        cache
    }

    pub(crate) fn invalidate_document(
        &mut self,
        key: i64,
        doc: &DocId,
        count: usize,
        budget: usize,
    ) -> bool {
        // Free the old payload now. This reserves room for a lazy refresh without
        // allocating a second int8 copy during the write transaction.
        self.remove_document(key);
        let cost = DocumentVectors::cost(doc, count, self.profile.dimensions.get());
        if self.cost.saturating_add(cost) > budget {
            return false;
        }
        self.cost += cost;
        self.documents.insert(
            key,
            DocumentVectors {
                doc: doc.clone(),
                count,
                data: None,
            },
        );
        true
    }

    pub(crate) fn remove_document(&mut self, key: i64) {
        if let Some(doc) = self.documents.remove(&key) {
            self.cost -= DocumentVectors::cost(&doc.doc, doc.count, self.profile.dimensions.get());
        }
    }

    pub(crate) fn needs_refresh(&self) -> bool {
        self.documents.values().any(|doc| doc.data.is_none())
    }

    pub(crate) fn refresh(&mut self, db: &Connection, cancel: &CancelToken) -> Result<()> {
        let dimensions = self.profile.dimensions.get();
        let mut stmt = sql(db.prepare_cached(
            "SELECT c.rowid, v.data FROM chunks c JOIN vectors v ON v.chunk_rowid=c.rowid
             WHERE c.doc_key=?1 AND v.profile_key=?2",
        ))?;
        for (&key, doc) in self
            .documents
            .iter_mut()
            .filter(|(_, doc)| doc.data.is_none())
        {
            let mut data = DocumentData::new(doc.count, dimensions)?;
            let mut rows = sql(stmt.query(params![key, self.profile_key]))?;
            while let Some(row) = sql(rows.next())? {
                if data.rows.len() % BATCH == 0 {
                    check(cancel)?;
                }
                let (bytes, factor) = read_blob(row, 1, dimensions)?;
                data.rows.push((sql(row.get(0))?, factor));
                data.bytes.extend_from_slice(bytes);
            }
            doc.data = Some(data);
        }
        Ok(())
    }

    pub(crate) fn search(&self, db: &Connection, query: &Query<'_>) -> Result<Vec<IndexHit>> {
        let mut top = TopHits::new(query.count);
        let mut scanned = 0;
        for document in self.documents.values() {
            check(query.cancel)?;
            if !query.docs.0.contains(&document.doc) {
                continue;
            }
            let data = document
                .data
                .as_ref()
                .expect("cache refreshed before searching");
            for (&(id, factor), bytes) in data
                .rows
                .iter()
                .zip(data.bytes.chunks_exact(query.vector.len()))
            {
                if scanned % BATCH == 0 {
                    check(query.cancel)?;
                }
                top.push(id, query.score(bytes, factor));
                scanned += 1;
            }
        }
        query.finish(db, top)
    }
}

pub(crate) fn search_sqlite(db: &Connection, key: i64, query: &Query<'_>) -> Result<Vec<IndexHit>> {
    let mut top = TopHits::new(query.count);
    let mut stmt = sql(db.prepare_cached(
        "SELECT c.rowid, v.data FROM documents d JOIN chunks c USING(doc_key)
         JOIN vectors v ON v.chunk_rowid=c.rowid WHERE d.doc_id=?1 AND v.profile_key=?2",
    ))?;
    let mut scanned = 0;
    for doc in &query.docs.0 {
        check(query.cancel)?;
        let mut rows = sql(stmt.query(params![doc.0, key]))?;
        while let Some(row) = sql(rows.next())? {
            if scanned % BATCH == 0 {
                check(query.cancel)?;
            }
            let (bytes, factor) = read_blob(row, 1, query.vector.len())?;
            top.push(sql(row.get(0))?, query.score(bytes, factor));
            scanned += 1;
        }
    }
    query.finish(db, top)
}

#[cfg(test)]
mod tests {
    use super::*;
    use mk_ports::Pooling;
    use std::num::NonZeroUsize;

    #[test]
    fn simd_dot_uses_signed_lanes_and_a_scalar_tail() {
        let docs = DocSet::default();
        let cancel = CancelToken::new();
        let bytes: Vec<u8> = (0..23).map(|i| (i * 17 + 61) as u8).collect();
        let query: Vec<f32> = (0..23).map(|i| (i as f32 - 13.0) / 23.0).collect();
        let factor = inverse_norm(&bytes).unwrap();
        let exact = query
            .iter()
            .zip(&bytes)
            .map(|(q, b)| q * f32::from(*b as i8))
            .sum::<f32>()
            * factor;
        let indexed = Query::new(&query, 1, &docs, &cancel).score(&bytes, factor);
        assert!((indexed - f64::from(exact)).abs() < 1e-6);
    }

    #[test]
    fn replacing_a_cached_document_releases_its_payload_before_refresh() {
        let profile = EmbeddingProfile {
            model_id: "model".into(),
            model_sha256: [0; 32],
            dimensions: NonZeroUsize::new(2).unwrap(),
            max_tokens: 0,
            document_prefix: String::new(),
            query_prefix: String::new(),
            pooling: Pooling::Mean,
            quantization: String::new(),
            preprocessing_version: 1,
        };
        let mut cache = VectorCache::from_plan(1, &profile, Vec::new());
        let doc = DocId("one".into());
        let cost = DocumentVectors::cost(&doc, 100, 2);
        assert!(cache.invalidate_document(1, &doc, 100, cost));
        let cached = cache.documents.get_mut(&1).unwrap();
        cached.data = Some(DocumentData::new(100, 2).unwrap());
        assert!(!cache.needs_refresh());
        assert!(cache.invalidate_document(1, &doc, 100, cost));
        assert!(cache.needs_refresh());
        assert!(cache.documents[&1].data.is_none());
        assert_eq!(cache.cost, cost);
        assert!(!cache.invalidate_document(1, &doc, 101, cost));
        assert!(cache.documents.is_empty());
    }
}
