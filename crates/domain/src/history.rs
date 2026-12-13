use crate::{jobs::check_cancel, store, types::*, Shared};
use mk_ports::{status, CancelToken};
use rusqlite::{params, Connection, OptionalExtension, Row};
use std::sync::Arc;

pub struct HistoryService(pub(crate) Arc<Shared>);

impl HistoryService {
    pub async fn list_history(&self, page: PageRequest) -> Result<HistoryPage> {
        if !(1..=200).contains(&page.limit) {
            return Err(Status::new(status::INVALID_ARGUMENT));
        }
        self.0
            .with(move |_, state| {
                let db = &state.db;
                let before = match &page.cursor {
                    Some(id) => Some(
                        db.query_row(
                            "SELECT created_at FROM searches WHERE id = ?1",
                            [id],
                            |row| row.get::<_, i64>(0),
                        )
                        .optional()?
                        .ok_or_else(|| Status::new(status::INVALID_ARGUMENT))?,
                    ),
                    None => None,
                };
                let mut statement = db.prepare(
                    "SELECT id, query, library_name, hit_count, created_at FROM searches
                     WHERE ?1 IS NULL OR (created_at, id) < (?1, ?2)
                     ORDER BY created_at DESC, id DESC LIMIT ?3",
                )?;
                let mut searches = statement
                    .query_map(params![before, page.cursor, page.limit + 1], summary)?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let next_cursor = if searches.len() > page.limit as usize {
                    searches.pop();
                    searches.last().map(|s| s.id.clone())
                } else {
                    None
                };
                let items = searches
                    .into_iter()
                    .map(|search| HistoryItem::Search { search })
                    .collect();
                Ok(HistoryPage { items, next_cursor })
            })
            .await
    }

    pub async fn get_search(&self, id: &str) -> Result<SearchRecord> {
        let id = id.to_owned();
        self.0
            .with(move |_, state| {
                let db = &state.db;
                let summary = db.query_row(
                    "SELECT id, query, library_name, hit_count, created_at FROM searches WHERE id = ?1",
                    [&id],
                    summary,
                )?;
                let mut statement = db.prepare(
                    "SELECT h.snapshot, d.name FROM search_hits h
                     LEFT JOIN live_documents d ON d.id = h.doc WHERE h.search = ?1 ORDER BY h.rank",
                )?;
                let mut rows = statement.query([id])?;
                let mut hits = Vec::new();
                while let Some(row) = rows.next()? {
                    let snapshot: Option<String> = row.get(0)?;
                    let hit = match snapshot {
                        Some(text) => {
                            let mut hit: Hit = serde_json::from_str(&text)
                                .map_err(|_| Status::new(status::STORAGE_CORRUPTED))?;
                            hit.doc_name = row.get(1)?;
                            Some(hit)
                        }
                        None => None,
                    };
                    hits.push(hit);
                }
                Ok(SearchRecord { summary, hits })
            })
            .await
    }

    pub async fn delete_search(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.0
            .with(move |core, state| {
                if state
                    .db
                    .execute("DELETE FROM searches WHERE id = ?1", [id])?
                    == 0
                {
                    return Err(Status::new(status::NOT_FOUND));
                }
                core.change([DataChange::History]);
                Ok(())
            })
            .await
    }
}

fn summary(row: &Row<'_>) -> rusqlite::Result<SearchSummary> {
    Ok(SearchSummary {
        id: row.get(0)?,
        query: row.get(1)?,
        library_name: row.get(2)?,
        hit_count: row.get(3)?,
        created_at: row.get(4)?,
    })
}

pub(crate) fn save(
    db: &mut Connection,
    library: &str,
    query: &str,
    hits: &[Hit],
    cancel: &CancelToken,
) -> Result<String> {
    let tx = db.transaction()?;
    let id = store::next_id(&tx, "search")?;
    tx.execute(
        "INSERT INTO searches VALUES (?1, ?2, ?3, ?4, ?5)",
        params![id, query, library, hits.len() as i32, store::now_ms()],
    )?;
    {
        let mut insert = tx.prepare("INSERT INTO search_hits VALUES (?1, ?2, ?3, ?4)")?;
        for (rank, hit) in hits.iter().enumerate() {
            let snapshot = serde_json::to_string(hit).map_err(|_| Status::new(status::INTERNAL))?;
            insert.execute(params![id, rank as i32, hit.doc_id.0, snapshot])?;
        }
    }
    check_cancel(cancel)?;
    tx.commit()?;
    Ok(id)
}
