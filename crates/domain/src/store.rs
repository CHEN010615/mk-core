use crate::jobs::{Job, Payload};
use crate::types::*;
use mk_ports::{status, DocId, PageGeometry, Rect};
use rusqlite::{params, Connection, OptionalExtension};
use std::collections::{BTreeMap, BTreeSet};
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const DEFAULT_GROUP: &str = "default";
const METADATA_SCHEMA_VERSION: i32 = 8;

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("wall clock is after the Unix epoch")
        .as_millis() as i64
}

pub(crate) fn open(path: &Path) -> Result<(File, Connection)> {
    if !path.is_absolute() {
        return Err(Status::new(status::INVALID_ARGUMENT));
    }
    std::fs::create_dir_all(path.join("pdf")).map_err(disk_error)?;
    std::fs::create_dir_all(path.join("staging")).map_err(disk_error)?;
    let lock = OpenOptions::new()
        .create(true)
        .truncate(false)
        .write(true)
        .open(path.join("metadata.lock"))
        .map_err(disk_error)?;
    lock.try_lock().map_err(|error| match error {
        std::fs::TryLockError::WouldBlock => Status::new(status::STORAGE_LOCKED),
        std::fs::TryLockError::Error(error) => disk_error(error),
    })?;
    let mut db = Connection::open(path.join("metadata.sqlite3"))?;
    let version: i32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    if version != METADATA_SCHEMA_VERSION
        && (version != 0
            || db.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_schema)", [], |row| {
                row.get::<_, bool>(0)
            })?)
    {
        return Err(Status::new(status::STORAGE_CORRUPTED));
    }
    db.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")?;
    if version == 0 {
        let tx = db.transaction()?;
        tx.execute_batch("
            CREATE TABLE ids (id INTEGER PRIMARY KEY AUTOINCREMENT);
            CREATE TABLE groups (id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE);
            INSERT INTO groups VALUES ('default', '');
            CREATE TABLE documents (
                id TEXT PRIMARY KEY, digest BLOB NOT NULL UNIQUE, group_id TEXT NOT NULL REFERENCES groups(id),
                name TEXT NOT NULL, file_size INTEGER NOT NULL, page_count INTEGER NOT NULL,
                imported_at INTEGER NOT NULL, extractor_version INTEGER NOT NULL, chunker_version INTEGER NOT NULL,
                index_format_version INTEGER NOT NULL, chunk_count INTEGER NOT NULL CHECK(chunk_count > 0)
            );
            CREATE TABLE pages (
                doc TEXT NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
                page INTEGER NOT NULL, media TEXT NOT NULL, crop TEXT NOT NULL, rotation INTEGER NOT NULL,
                PRIMARY KEY (doc, page)
            );
            CREATE TABLE jobs (id TEXT PRIMARY KEY, payload TEXT NOT NULL);
            CREATE TABLE deletions (doc TEXT PRIMARY KEY REFERENCES documents(id) ON DELETE CASCADE);
            CREATE VIEW live_documents AS
                SELECT * FROM documents d WHERE NOT EXISTS (SELECT 1 FROM deletions WHERE doc = d.id);
            CREATE TABLE current_model (singleton INTEGER PRIMARY KEY CHECK(singleton = 1), profile TEXT NOT NULL);
            CREATE TABLE model_files (
                sha BLOB PRIMARY KEY, source_url TEXT NOT NULL, pending INTEGER NOT NULL CHECK(pending IN (0, 1)),
                installed_bytes INTEGER CHECK(installed_bytes >= 0)
            );
            CREATE TABLE libraries (
                id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
            );
            CREATE TABLE library_members (
                library_id TEXT NOT NULL REFERENCES libraries(id) ON DELETE CASCADE,
                doc TEXT NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
                PRIMARY KEY (library_id, doc)
            );
            CREATE INDEX library_members_by_doc ON library_members (doc);
            CREATE TABLE searches (
                id TEXT PRIMARY KEY, query TEXT NOT NULL, library_name TEXT NOT NULL,
                hit_count INTEGER NOT NULL, created_at INTEGER NOT NULL
            );
            CREATE INDEX searches_by_time ON searches(created_at, id);
            CREATE TABLE search_hits (
                search TEXT NOT NULL REFERENCES searches(id) ON DELETE CASCADE, rank INTEGER NOT NULL,
                doc TEXT REFERENCES documents(id), snapshot TEXT,
                PRIMARY KEY(search, rank), CHECK ((doc IS NULL) = (snapshot IS NULL))
            );
            CREATE INDEX search_hits_by_doc ON search_hits(doc);
            CREATE TABLE chat_privacy (
                acknowledged INTEGER PRIMARY KEY CHECK(acknowledged = 1)
            );
            CREATE TABLE chats (
                id TEXT PRIMARY KEY, title TEXT NOT NULL,
                library_id TEXT REFERENCES libraries(id) ON DELETE SET NULL, library_name TEXT NOT NULL,
                provider TEXT NOT NULL, model TEXT NOT NULL, created_at INTEGER NOT NULL, updated_at INTEGER NOT NULL
            );
            CREATE INDEX chats_by_time ON chats(updated_at, id);
            CREATE TABLE turns (
                id TEXT PRIMARY KEY, chat TEXT NOT NULL REFERENCES chats(id) ON DELETE CASCADE,
                question TEXT NOT NULL, answer TEXT NOT NULL, spans TEXT NOT NULL, code INTEGER NOT NULL,
                provider TEXT NOT NULL, model TEXT NOT NULL, created_at INTEGER NOT NULL
            );
            CREATE INDEX turns_by_chat ON turns(chat, id);
            CREATE TABLE citations (
                turn TEXT NOT NULL REFERENCES turns(id) ON DELETE CASCADE,
                position INTEGER NOT NULL, number INTEGER NOT NULL, doc TEXT REFERENCES documents(id), snapshot TEXT,
                PRIMARY KEY(turn, position), CHECK ((doc IS NULL) = (snapshot IS NULL))
            );
            CREATE INDEX citations_by_doc ON citations(doc);
            CREATE VIEW history AS
                SELECT id, updated_at AS used_at, 1 AS is_chat FROM chats
                UNION ALL SELECT id, created_at, 0 FROM searches;
            CREATE TABLE document_embeddings (
                doc TEXT NOT NULL REFERENCES documents(id) ON DELETE CASCADE, profile TEXT NOT NULL,
                job TEXT REFERENCES jobs(id), position INTEGER NOT NULL, code INTEGER NOT NULL,
                done INTEGER NOT NULL CHECK(done >= 0), total INTEGER NOT NULL CHECK(total > 0 AND done <= total),
                PRIMARY KEY (doc, profile)
            );
            CREATE INDEX document_embeddings_by_job ON document_embeddings (job, position);
            CREATE TABLE embedding_batches (
                doc TEXT NOT NULL, profile TEXT NOT NULL, first_chunk INTEGER NOT NULL, vectors BLOB NOT NULL,
                PRIMARY KEY (doc, profile, first_chunk),
                FOREIGN KEY (doc, profile) REFERENCES document_embeddings(doc, profile) ON DELETE CASCADE
            );
            CREATE VIEW document_info AS
                SELECT d.*, e.code, e.done, e.total,
                    (SELECT COUNT(*) FROM library_members m WHERE m.doc = d.id) AS libraries
                FROM live_documents d CROSS JOIN current_model c
                LEFT JOIN document_embeddings e ON e.doc = d.id AND e.profile = c.profile;

        ")?;
        tx.pragma_update(None, "user_version", METADATA_SCHEMA_VERSION)?;
        tx.commit()?;
    }
    db.execute(
        "UPDATE turns SET code = ?1 WHERE code = ?2",
        params![status::NETWORK_INTERRUPTED, status::RUNNING],
    )?;
    Ok((lock, db))
}

pub(crate) fn next_id(db: &Connection, prefix: &str) -> Result<String> {
    let id: i64 = db.query_row("INSERT INTO ids DEFAULT VALUES RETURNING id", [], |row| {
        row.get(0)
    })?;
    db.execute("DELETE FROM ids WHERE id = ?1", [id])?;
    Ok(format!("{prefix}-{id:019}"))
}

pub(crate) fn group(db: &Connection, id: &str) -> Result<DocGroup> {
    Ok(db.query_row(
        "SELECT g.id, g.name, (SELECT COUNT(*) FROM live_documents d WHERE d.group_id = g.id) FROM groups g WHERE g.id = ?1",
        [id],
        read_group,
    )?)
}

pub(crate) fn groups(db: &Connection) -> Result<Vec<DocGroup>> {
    let mut query = db.prepare(
        "
        SELECT g.id, g.name, (SELECT COUNT(*) FROM live_documents d WHERE d.group_id = g.id)
        FROM groups g ORDER BY g.id != 'default', g.name, g.id
    ",
    )?;
    let rows = query.query_map([], read_group)?;
    Ok(rows.collect::<rusqlite::Result<_>>()?)
}

fn read_group(row: &rusqlite::Row<'_>) -> rusqlite::Result<DocGroup> {
    let id: String = row.get(0)?;
    Ok(DocGroup {
        is_default: id == DEFAULT_GROUP,
        id,
        name: row.get(1)?,
        document_count: row.get(2)?,
    })
}

pub(crate) fn document(db: &Connection, id: &DocId) -> Result<Document> {
    Ok(db.query_row(
        "SELECT id, name, group_id, page_count, file_size, imported_at, code, done, total, libraries FROM document_info WHERE id = ?1",
        [&id.0],
        read_document,
    )?)
}

pub(crate) fn document_by_digest(db: &Connection, digest: &[u8; 32]) -> Result<Option<Document>> {
    Ok(db.query_row(
        "SELECT id, name, group_id, page_count, file_size, imported_at, code, done, total, libraries FROM document_info WHERE digest = ?1",
        [digest.as_slice()],
        read_document,
    ).optional()?)
}

pub(crate) fn documents(
    db: &Connection,
    query: DocumentQuery,
    page: PageRequest,
) -> Result<DocumentPage> {
    let limit = page.limit as usize;
    let order = match query.sort {
        DocumentSort::ImportedAtAsc => "imported_at ASC, id",
        DocumentSort::ImportedAtDesc => "imported_at DESC, id",
        DocumentSort::NameAsc => "name ASC, id",
        DocumentSort::NameDesc => "name DESC, id",
    };
    let sql = format!(
        "SELECT id, name, group_id, page_count, file_size, imported_at, code, done, total, libraries
        FROM document_info WHERE (?1 IS NULL OR group_id = ?1) ORDER BY {order}"
    );
    let mut statement = db.prepare(&sql)?;
    let needle = query.name_contains.map(|name| name.to_lowercase());
    let mut rows = statement.query_map([query.group_id], read_document)?;
    if let Some(cursor) = page.cursor {
        let mut found = false;
        for row in rows.by_ref() {
            let doc = row?;
            if doc.id.0 == cursor && matches_filter(&doc, &needle) {
                found = true;
                break;
            }
        }
        if !found {
            return Err(Status::new(status::INVALID_ARGUMENT));
        }
    }
    let mut items = Vec::new();
    let mut next_cursor = None;
    for row in rows {
        let doc = row?;
        if matches_filter(&doc, &needle) {
            if items.len() == limit {
                next_cursor = items.last().map(|doc: &Document| doc.id.0.clone());
                break;
            }
            items.push(doc);
        }
    }
    Ok(DocumentPage { items, next_cursor })
}

fn matches_filter(doc: &Document, needle: &Option<String>) -> bool {
    needle
        .as_ref()
        .is_none_or(|needle| doc.name.to_lowercase().contains(needle))
}

fn read_document(row: &rusqlite::Row<'_>) -> rusqlite::Result<Document> {
    Ok(Document {
        id: DocId(row.get(0)?),
        name: row.get(1)?,
        group_id: row.get(2)?,
        page_count: row.get(3)?,
        file_size: row.get(4)?,
        imported_at: row.get(5)?,
        embedding: read_embedding(row, 6)?,
        library_count: row.get(9)?,
    })
}

pub(crate) fn read_embedding(
    row: &rusqlite::Row<'_>,
    offset: usize,
) -> rusqlite::Result<EmbeddingState> {
    let Some(code) = row.get::<_, Option<u32>>(offset)? else {
        return Ok(EmbeddingState::not_started());
    };
    let (done_chunks, total_chunks) = if code == status::RUNNING {
        (Some(row.get(offset + 1)?), Some(row.get(offset + 2)?))
    } else {
        (None, None)
    };
    Ok(EmbeddingState {
        status: Status::new(code),
        done_chunks,
        total_chunks,
    })
}

pub(crate) fn insert_document(
    db: &Connection,
    doc: &Document,
    digest: &[u8; 32],
    versions: (u32, u32),
    chunk_count: i32,
    pages: &[PageGeometry],
) -> Result<()> {
    db.execute(
        "INSERT INTO documents VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
        params![
            doc.id.0,
            digest.as_slice(),
            doc.group_id,
            doc.name,
            doc.file_size,
            doc.page_count,
            doc.imported_at,
            versions.0,
            crate::CHUNKER_VERSION,
            versions.1,
            chunk_count
        ],
    )?;
    let mut store_page = db.prepare("INSERT INTO pages VALUES (?1, ?2, ?3, ?4, ?5)")?;
    for (index, page) in pages.iter().enumerate() {
        store_page.execute(params![
            doc.id.0,
            index as i64,
            encode_rect(page.media_box)?,
            encode_rect(page.crop_box)?,
            page.rotation
        ])?;
    }
    Ok(())
}

fn encode_rect(rect: Rect) -> Result<String> {
    serde_json::to_string(&[rect.x, rect.y, rect.width, rect.height])
        .map_err(|_| Status::new(status::INTERNAL))
}

pub(crate) fn save_job(db: &Connection, job: &Job) -> Result<()> {
    let payload = serde_json::to_string(job).map_err(|_| Status::new(status::INTERNAL))?;
    db.execute(
        "INSERT INTO jobs VALUES (?1, ?2) ON CONFLICT(id) DO UPDATE SET payload = excluded.payload",
        params![job.info.id, payload],
    )?;
    Ok(())
}

pub(crate) fn load_jobs(
    db: &mut Connection,
    dir: &Path,
    models: &crate::models::Models,
    current: usize,
) -> Result<BTreeMap<String, Job>> {
    let mut jobs = {
        let mut query = db.prepare("SELECT id, payload FROM jobs ORDER BY id")?;
        let rows = query.query_map([], |row| {
            Ok((row.get::<_, String>(0)?, row.get::<_, String>(1)?))
        })?;
        rows.map(|row| {
            let (id, payload) = row?;
            let job: Job = serde_json::from_str(&payload)
                .map_err(|_| Status::new(status::STORAGE_CORRUPTED))?;
            job.validate_checkpoint(&id)?;
            Ok((id, job))
        })
        .collect::<Result<BTreeMap<_, _>>>()?
    };
    crate::embedding::recover(db, models, current, &jobs)?;
    let dependencies: BTreeSet<_> = jobs
        .values()
        .filter(|job| !job.info.state.terminal())
        .filter_map(|job| job.dependency().map(str::to_owned))
        .collect();
    let now = now_ms();
    let tx = db.transaction()?;
    let mut expired = Vec::new();
    for (id, job) in &mut jobs {
        if job.expired(now) && !dependencies.contains(id) {
            tx.execute("DELETE FROM jobs WHERE id = ?1", [id])?;
            expired.push(id.clone());
        } else if !job.info.state.terminal() || job.cleanup_pending() {
            match &job.payload {
                Payload::Embed(_) => crate::embedding::update_progress(&tx, job)?,
                Payload::Switch(switch) if switch.owns_work() => {
                    crate::embedding::update_progress(&tx, job)?
                }
                Payload::Download(_) => models.recover_progress(&tx, dir, job)?,
                Payload::Import(_) | Payload::Switch(_) => {}
            }
            job.info.finished_at = None;
            job.info.state = JobState::new(status::PAUSED_BACKGROUND);
            save_job(&tx, job)?;
        }
    }
    tx.commit()?;
    for id in expired {
        jobs.remove(&id);
    }
    Ok(jobs)
}
