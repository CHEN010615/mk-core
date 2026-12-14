use crate::{jobs::check_cancel, store, types::*, Shared};
use mk_ports::{status, CancelToken};
use rusqlite::{params, Connection, Row};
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
                let (before, anchor) = match &page.cursor {
                    Some(cursor) => {
                        let (time, id): (i64, &str) = serde_json::from_str(cursor)
                            .map_err(|_| Status::new(status::INVALID_ARGUMENT))?;
                        if !db
                            .prepare("SELECT 1 FROM history WHERE id=?1")?
                            .exists([id])?
                        {
                            return Err(Status::new(status::INVALID_ARGUMENT));
                        }
                        (Some(time), Some(id))
                    }
                    None => (None, None),
                };
                let mut statement = db.prepare(
                    "SELECT id, is_chat, used_at FROM history
                     WHERE ?1 IS NULL OR (used_at, id) < (?1, ?2)
                     ORDER BY used_at DESC, id DESC LIMIT ?3",
                )?;
                let mut rows = statement
                    .query_map(params![before, anchor, page.limit + 1], |row| {
                        Ok((
                            row.get::<_, String>(0)?,
                            row.get::<_, bool>(1)?,
                            row.get::<_, i64>(2)?,
                        ))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                let next_cursor = if rows.len() > page.limit as usize {
                    rows.pop();
                    rows.last().map(|(id, _, time)| {
                        serde_json::to_string(&(time, id)).expect("history cursor serializes")
                    })
                } else {
                    None
                };
                let items = rows
                    .into_iter()
                    .map(|(id, is_chat, _)| {
                        Ok(if is_chat {
                            HistoryItem::Chat {
                                chat: crate::chats::summary(db, &id)?,
                            }
                        } else {
                            HistoryItem::Search {
                                search: summary(db, &id)?,
                            }
                        })
                    })
                    .collect::<Result<_>>()?;
                Ok(HistoryPage { items, next_cursor })
            })
            .await
    }

    pub async fn get_search(&self, id: &str) -> Result<SearchRecord> {
        let id = id.to_owned();
        self.0
            .with(move |_, state| {
                let db = &state.db;
                let summary = summary(db, &id)?;
                let mut statement = db.prepare(
                    "SELECT h.snapshot, d.name FROM search_hits h
                     LEFT JOIN live_documents d ON d.id = h.doc WHERE h.search = ?1 ORDER BY h.rank",
                )?;
                let mut rows = statement.query([id])?;
                let mut hits = Vec::new();
                while let Some(row) = rows.next()? {
                    hits.push(source(row)?);
                }
                Ok(SearchRecord { summary, hits })
            })
            .await
    }

    pub async fn delete_chat(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.0
            .with(move |core, state| {
                crate::chats::stop(core, state, &id, status::CANCELLED);
                if state.db.execute("DELETE FROM chats WHERE id=?1", [&id])? == 0 {
                    return Err(Status::new(status::NOT_FOUND));
                }
                state.unsaved_statuses.retain(|_, (chat, _)| *chat != id);
                core.change([DataChange::History]);
                Ok(())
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

pub(crate) fn source(row: &Row<'_>) -> Result<Option<Hit>> {
    let snapshot: Option<String> = row.get(0)?;
    let hit = match snapshot {
        Some(text) => {
            let mut hit: Hit =
                serde_json::from_str(&text).map_err(|_| Status::new(status::STORAGE_CORRUPTED))?;
            hit.doc_name = row.get(1)?;
            Some(hit)
        }
        None => None,
    };
    Ok(hit)
}

fn summary(db: &Connection, id: &str) -> Result<SearchSummary> {
    Ok(db
        .prepare_cached(
            "SELECT id, query, library_name, hit_count, created_at FROM searches WHERE id = ?1",
        )?
        .query_row([id], |row| {
            Ok(SearchSummary {
                id: row.get(0)?,
                query: row.get(1)?,
                library_name: row.get(2)?,
                hit_count: row.get(3)?,
                created_at: row.get(4)?,
            })
        })?)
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
