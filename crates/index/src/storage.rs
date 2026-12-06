use std::cmp::{Ordering, Reverse};
use std::collections::{BinaryHeap, HashMap};
use std::num::NonZeroUsize;
use std::path::Path;

use mk_ports::{
    CancelToken, Chunk, ChunkId, DocId, EmbeddingProfile, Pooling, PortError, Rect, Result,
};
use rusqlite::types::{FromSqlError, Type};
use rusqlite::{params, Connection, Error, ErrorCode, OpenFlags, OptionalExtension, Params, Row};

use crate::lexical;

// Increase this for changes to schema, vector encoding or lexical normalization and tokenization.
pub(crate) const FORMAT_VERSION: u32 = 1;
pub(crate) const CHUNK_COLUMNS: &str =
    "c.chunk_id, d.doc_id, c.page, c.char_start, c.char_end, c.text, c.line_rects";

pub(crate) fn open_database(path: &Path, writer: bool) -> Result<Connection> {
    let flags = if writer {
        OpenFlags::SQLITE_OPEN_READ_WRITE | OpenFlags::SQLITE_OPEN_CREATE
    } else {
        OpenFlags::SQLITE_OPEN_READ_WRITE
    };
    let mut db = sql(Connection::open_with_flags(path, flags))?;
    if writer {
        let version: u32 = sql(db.pragma_query_value(None, "user_version", |r| r.get(0)))?;
        let initialize = version == 0
            && !sql(
                db.query_row("SELECT EXISTS(SELECT 1 FROM sqlite_schema)", [], |r| {
                    r.get::<_, bool>(0)
                }),
            )?;
        if version != FORMAT_VERSION && !initialize {
            return Err(PortError::StorageCorrupted);
        }
        let mode: String = sql(db.query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0)))?;
        if mode != "wal" {
            return Err(PortError::Internal);
        }
        if initialize {
            let tx = sql(db.transaction())?;
            sql(tx.execute_batch(include_str!("schema.sql")))?;
            sql(tx.pragma_update(None, "user_version", FORMAT_VERSION))?;
            sql(tx.commit())?;
        }
    }
    sql(db.pragma_update(None, "foreign_keys", true))?;
    sql(db.pragma_update(None, "synchronous", "NORMAL"))?;
    Ok(db)
}

pub(crate) fn sql<T>(result: rusqlite::Result<T>) -> Result<T> {
    result.map_err(|error| match error {
        // SQLite result codes are classified here and never expose SQL or input data.
        Error::SqliteFailure(error, _) => match error.code {
            ErrorCode::DiskFull => PortError::StorageFull,
            ErrorCode::DatabaseCorrupt | ErrorCode::NotADatabase => PortError::StorageCorrupted,
            ErrorCode::OutOfMemory => PortError::OutOfMemory,
            // Only the index's cancellation hook interrupts its private connections.
            ErrorCode::OperationInterrupted => PortError::Cancelled,
            _ => PortError::Internal,
        },
        Error::FromSqlConversionFailure(..)
        | Error::InvalidColumnType(..)
        | Error::IntegralValueOutOfRange(..)
        | Error::Utf8Error(..) => PortError::StorageCorrupted,
        _ => PortError::Internal,
    })
}

pub(crate) fn check(cancel: &CancelToken) -> Result<()> {
    if cancel.is_cancelled() {
        Err(PortError::Cancelled)
    } else {
        Ok(())
    }
}

pub(crate) fn read_snapshot<T>(
    connection: &mut Connection,
    cancel: &CancelToken,
    read: impl FnOnce(&Connection) -> Result<T>,
) -> Result<T> {
    // A reader may have waited for the pool lock since its entry-point check.
    check(cancel)?;
    let token = cancel.clone();
    sql(connection.progress_handler(2048, Some(move || token.is_cancelled())))?;
    let result = sql(connection.transaction()).and_then(|tx| read(&tx));
    sql(connection.progress_handler(0, None::<fn() -> bool>))?;
    result
}

pub(crate) fn doc_key(db: &Connection, doc: &DocId) -> Result<Option<i64>> {
    sql(db
        .query_row(
            "SELECT doc_key FROM documents WHERE doc_id=?1",
            [&doc.0],
            |r| r.get(0),
        )
        .optional())
}

pub(crate) fn chunk(row: &Row<'_>) -> rusqlite::Result<Chunk> {
    let bytes = row.get_ref(6)?.as_blob()?;
    let (rects, extra) = bytes.as_chunks::<16>();
    if !extra.is_empty() {
        return Err(corrupt_column(6, Type::Blob));
    }
    let line_rects = rects
        .iter()
        .map(|bytes| {
            let [x, y, width, height] = bytes.as_chunks::<4>().0 else {
                unreachable!()
            };
            Rect {
                x: f32::from_le_bytes(*x),
                y: f32::from_le_bytes(*y),
                width: f32::from_le_bytes(*width),
                height: f32::from_le_bytes(*height),
            }
        })
        .collect();
    Ok(Chunk {
        id: ChunkId(row.get(0)?),
        doc_id: DocId(row.get(1)?),
        page: row.get(2)?,
        char_range: row.get(3)?..row.get(4)?,
        text: row.get(5)?,
        line_rects,
    })
}

pub(crate) fn chunk_by_rowid(db: &Connection, id: i64) -> Result<Chunk> {
    let mut stmt = sql(db.prepare_cached(&format!(
        "SELECT {CHUNK_COLUMNS} FROM chunks c JOIN documents d USING(doc_key) WHERE c.rowid=?1"
    )))?;
    sql(stmt.query_row([id], chunk))
}

pub(crate) fn insert_chunks(db: &Connection, doc: i64, chunks: &[Chunk]) -> Result<()> {
    let mut put = sql(db.prepare_cached(
        "INSERT INTO chunks(doc_key, ordinal, chunk_id, page, char_start, char_end, text,
                            line_rects, cjk_text, exact_len, trigram_len)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11) RETURNING rowid",
    ))?;
    let mut postings: HashMap<_, Vec<(u32, u32)>> = HashMap::new();
    let mut metadata = Vec::new();
    for (ordinal, chunk) in chunks.iter().enumerate() {
        let ordinal = u32::try_from(ordinal).map_err(|_| PortError::InvalidArgument)?;
        let rects: Vec<u8> = chunk
            .line_rects
            .iter()
            .flat_map(|r| {
                [r.x, r.y, r.width, r.height]
                    .into_iter()
                    .flat_map(f32::to_le_bytes)
            })
            .collect();
        let (cjk, terms, exact_len, trigram_len) = lexical::index_terms(&chunk.text);
        let exact_len = u32::try_from(exact_len).map_err(|_| PortError::InvalidArgument)?;
        let trigram_len = u32::try_from(trigram_len).map_err(|_| PortError::InvalidArgument)?;
        let rowid: i64 = sql(put.query_row(
            params![
                doc,
                ordinal,
                chunk.id.0,
                chunk.page,
                chunk.char_range.start,
                chunk.char_range.end,
                chunk.text,
                rects,
                cjk,
                exact_len,
                trigram_len
            ],
            |row| row.get(0),
        ))?;
        // The metadata position is the chunk ordinal encoded by each posting.
        metadata.extend_from_slice(&rowid.to_le_bytes());
        metadata.extend_from_slice(&exact_len.to_le_bytes());
        metadata.extend_from_slice(&trigram_len.to_le_bytes());
        for (term, frequency) in terms {
            let frequency = u32::try_from(frequency).map_err(|_| PortError::InvalidArgument)?;
            postings.entry(term).or_default().push((ordinal, frequency));
        }
    }
    sql(db.execute(
        "UPDATE documents SET lexical_metadata=?1 WHERE doc_key=?2",
        params![metadata, doc],
    ))?;
    let mut post = sql(db.prepare_cached(
        "INSERT INTO lexical_postings(kind, term, doc_key, postings, posting_count)
         VALUES (?1, ?2, ?3, ?4, ?5)",
    ))?;
    // Small deltas keep common dense postings in SQLite leaf pages.
    for ((kind, term), records) in postings {
        let mut previous = 0;
        let small = records.iter().all(|&(ordinal, frequency)| {
            let fits = u8::try_from(ordinal - previous).is_ok() && u8::try_from(frequency).is_ok();
            previous = ordinal;
            fits
        });
        let mut bytes = Vec::with_capacity(records.len() * if small { 2 } else { 8 });
        if small {
            previous = 0;
            for &(ordinal, frequency) in &records {
                bytes.extend_from_slice(&[(ordinal - previous) as u8, frequency as u8]);
                previous = ordinal;
            }
        } else {
            for &(ordinal, frequency) in &records {
                bytes.extend_from_slice(&ordinal.to_le_bytes());
                bytes.extend_from_slice(&frequency.to_le_bytes());
            }
        }
        sql(post.execute(params![kind as i64, term, doc, bytes, records.len()]))?;
    }
    Ok(())
}

fn profile_params(p: &EmbeddingProfile) -> impl Params + '_ {
    let pool = match p.pooling {
        Pooling::Mean => 0,
        Pooling::LastToken => 1,
    };
    (
        &p.model_id,
        p.model_sha256.as_slice(),
        p.dimensions.get(),
        p.max_tokens,
        &p.document_prefix,
        &p.query_prefix,
        pool,
        &p.quantization,
        p.preprocessing_version,
    )
}

pub(crate) fn profile_key(db: &Connection, p: &EmbeddingProfile) -> Result<Option<i64>> {
    let mut stmt = sql(db.prepare_cached(
        "SELECT profile_key FROM profiles WHERE
         (model_id, model_sha256, dimensions, max_tokens, document_prefix, query_prefix,
          pooling, quantization, preprocessing_version)
         = (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
    ))?;
    sql(stmt
        .query_row(profile_params(p), |row| row.get(0))
        .optional())
}

pub(crate) fn insert_profile(db: &Connection, p: &EmbeddingProfile) -> Result<i64> {
    if let Some(key) = profile_key(db, p)? {
        return Ok(key);
    }
    let mut stmt = sql(db.prepare_cached(
        "INSERT INTO profiles(model_id, model_sha256, dimensions, max_tokens, document_prefix,
                              query_prefix, pooling, quantization, preprocessing_version)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9) RETURNING profile_key",
    ))?;
    sql(stmt.query_row(profile_params(p), |row| row.get(0)))
}

pub(crate) fn read_profile(row: &Row<'_>) -> rusqlite::Result<EmbeddingProfile> {
    let pooling = match row.get::<_, i64>(6)? {
        0 => Pooling::Mean,
        1 => Pooling::LastToken,
        _ => return Err(corrupt_column(6, Type::Integer)),
    };
    Ok(EmbeddingProfile {
        model_id: row.get(0)?,
        model_sha256: row.get(1)?,
        dimensions: NonZeroUsize::new(row.get(2)?)
            .ok_or_else(|| corrupt_column(2, Type::Integer))?,
        max_tokens: row.get(3)?,
        document_prefix: row.get(4)?,
        query_prefix: row.get(5)?,
        pooling,
        quantization: row.get(7)?,
        preprocessing_version: row.get(8)?,
    })
}

fn corrupt_column(index: usize, kind: Type) -> Error {
    Error::FromSqlConversionFailure(index, kind, Box::new(FromSqlError::InvalidType))
}

struct Ranked {
    score: f64,
    id: i64,
}

impl PartialEq for Ranked {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}

impl Eq for Ranked {}

impl PartialOrd for Ranked {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

impl Ord for Ranked {
    fn cmp(&self, other: &Self) -> Ordering {
        self.score
            .total_cmp(&other.score)
            .then_with(|| other.id.cmp(&self.id))
    }
}

pub(crate) struct TopHits {
    capacity: usize,
    hits: BinaryHeap<Reverse<Ranked>>,
}

impl TopHits {
    pub(crate) fn new(capacity: usize) -> Self {
        Self {
            capacity,
            hits: BinaryHeap::new(),
        }
    }

    pub(crate) fn push(&mut self, id: i64, score: f64) {
        let hit = Reverse(Ranked { id, score });
        if self.hits.len() < self.capacity {
            self.hits.push(hit);
        } else if let Some(mut worst) = self.hits.peek_mut().filter(|worst| hit < **worst) {
            *worst = hit;
        }
    }

    pub(crate) fn finish(self) -> Vec<(i64, f32)> {
        self.hits
            .into_sorted_vec()
            .into_iter()
            .map(|Reverse(hit)| (hit.id, hit.score as f32))
            .collect()
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn cancellation_interrupts_sql_and_the_reader_can_be_reused() {
        let mut reader = Connection::open_in_memory().unwrap();
        let cancel = CancelToken::new();
        let result = read_snapshot(&mut reader, &cancel, |db| {
            cancel.cancel();
            sql(db.query_row(
                "WITH RECURSIVE t(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM t WHERE n<100000)
                 SELECT sum(n) FROM t",
                [],
                |row| row.get::<_, i64>(0),
            ))
        });
        assert_eq!(result, Err(PortError::Cancelled));
        let fresh = CancelToken::new();
        assert_eq!(
            read_snapshot(&mut reader, &fresh, |db| sql(db.query_row(
                "WITH RECURSIVE t(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM t WHERE n<100000)
             SELECT sum(n) FROM t",
                [],
                |row| row.get::<_, i64>(0),
            ))),
            Ok(5_000_050_000)
        );
    }
}
