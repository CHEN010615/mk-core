use crate::jobs::ImportJob;
use crate::types::*;
use mk_ports::{DocId, PageGeometry, Rect};
use rusqlite::{params, Connection, OptionalExtension};
use std::fs::{File, OpenOptions};
use std::path::Path;
use std::time::{SystemTime, UNIX_EPOCH};

pub(crate) const DEFAULT_GROUP: &str = "default";

pub(crate) fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("wall clock is after the Unix epoch")
        .as_millis() as i64
}

pub(crate) fn open(path: &Path) -> Result<(File, Connection)> {
    if !path.is_absolute() {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "data_dir must be absolute",
        ));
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
        std::fs::TryLockError::WouldBlock => {
            ErrorInfo::new(ErrorCode::StorageLocked, "data_dir is already open")
        }
        std::fs::TryLockError::Error(error) => disk_error(error),
    })?;
    let mut db = Connection::open(path.join("metadata.sqlite3"))?;
    db.execute_batch("PRAGMA foreign_keys = ON; PRAGMA journal_mode = WAL;")?;
    let version: i32 = db.pragma_query_value(None, "user_version", |row| row.get(0))?;
    match version {
        0 if !db.query_row("SELECT EXISTS (SELECT 1 FROM sqlite_schema)", [], |row| {
            row.get::<_, bool>(0)
        })? =>
        {
            let tx = db.transaction()?;
            tx.execute_batch("
                CREATE TABLE ids (id INTEGER PRIMARY KEY AUTOINCREMENT);
                CREATE TABLE groups (id TEXT PRIMARY KEY, name TEXT NOT NULL UNIQUE);
                INSERT INTO groups VALUES ('default', '');
                CREATE TABLE documents (
                    id TEXT PRIMARY KEY, digest BLOB NOT NULL UNIQUE, group_id TEXT NOT NULL REFERENCES groups(id),
                    name TEXT NOT NULL, file_size INTEGER NOT NULL, page_count INTEGER NOT NULL,
                    imported_at INTEGER NOT NULL, extractor_version INTEGER NOT NULL, chunker_version INTEGER NOT NULL
                );
                CREATE TABLE pages (
                    doc TEXT NOT NULL REFERENCES documents(id) ON DELETE CASCADE,
                    page INTEGER NOT NULL, media TEXT NOT NULL, crop TEXT NOT NULL, rotation INTEGER NOT NULL,
                    PRIMARY KEY (doc, page)
                );
                CREATE TABLE jobs (id TEXT PRIMARY KEY, payload TEXT NOT NULL);
                CREATE TABLE deletions (doc TEXT PRIMARY KEY REFERENCES documents(id) ON DELETE CASCADE);
                PRAGMA user_version = 1;
            ")?;
            tx.commit()?;
        }
        1 => {}
        _ => {
            return Err(ErrorInfo::new(
                ErrorCode::StorageCorrupted,
                "unknown metadata schema",
            ))
        }
    }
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
        "SELECT g.id, g.name, (SELECT COUNT(*) FROM documents d WHERE d.group_id = g.id) FROM groups g WHERE g.id = ?1",
        [id],
        read_group,
    )?)
}

pub(crate) fn groups(db: &Connection) -> Result<Vec<DocGroup>> {
    let mut query = db.prepare(
        "
        SELECT g.id, g.name, (SELECT COUNT(*) FROM documents d WHERE d.group_id = g.id)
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
        "SELECT id, name, group_id, page_count, file_size, imported_at FROM documents WHERE id = ?1",
        [&id.0],
        read_document,
    )?)
}

pub(crate) fn document_by_digest(db: &Connection, digest: &[u8; 32]) -> Result<Option<Document>> {
    Ok(db.query_row(
        "SELECT id, name, group_id, page_count, file_size, imported_at FROM documents WHERE digest = ?1",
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
        "SELECT id, name, group_id, page_count, file_size, imported_at
        FROM documents WHERE (?1 IS NULL OR group_id = ?1) ORDER BY {order}"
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
            return Err(ErrorInfo::new(
                ErrorCode::InvalidArgument,
                "invalid document cursor",
            ));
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
        embedding: EmbeddingState::NotEmbedded,
        library_count: 0,
    })
}

pub(crate) fn insert_document(
    db: &Connection,
    doc: &Document,
    digest: &[u8; 32],
    extractor_version: u32,
    pages: &[PageGeometry],
) -> Result<()> {
    db.execute(
        "INSERT INTO documents VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
        params![
            doc.id.0,
            digest.as_slice(),
            doc.group_id,
            doc.name,
            doc.file_size,
            doc.page_count,
            doc.imported_at,
            extractor_version,
            crate::CHUNKER_VERSION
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
        .map_err(|_| ErrorInfo::new(ErrorCode::Internal, "page geometry encoding"))
}

pub(crate) fn save_job(db: &Connection, job: &ImportJob) -> Result<()> {
    let payload = serde_json::to_string(job)
        .map_err(|_| ErrorInfo::new(ErrorCode::Internal, "import checkpoint encoding"))?;
    db.execute(
        "INSERT INTO jobs VALUES (?1, ?2) ON CONFLICT(id) DO UPDATE SET payload = excluded.payload",
        params![job.info.id, payload],
    )?;
    Ok(())
}

pub(crate) fn load_jobs(
    db: &mut Connection,
) -> Result<std::collections::BTreeMap<String, ImportJob>> {
    let mut query = db.prepare("SELECT payload FROM jobs ORDER BY id")?;
    let jobs: Vec<_> = query
        .query_map([], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<_>>()?;
    drop(query);
    let tx = db.transaction()?;
    let mut recovered = std::collections::BTreeMap::new();
    for payload in jobs {
        let mut job: ImportJob = serde_json::from_str(&payload).map_err(|_| {
            ErrorInfo::new(ErrorCode::StorageCorrupted, "invalid import checkpoint")
        })?;
        if job.expired(now_ms()) {
            tx.execute("DELETE FROM jobs WHERE id = ?1", [&job.info.id])?;
        } else {
            if !job.info.state.terminal() {
                job.info.state = JobState::Paused {
                    reason: PauseReason::Background,
                };
                save_job(&tx, &job)?;
            }
            recovered.insert(job.info.id.clone(), job);
        }
    }
    tx.commit()?;
    Ok(recovered)
}
