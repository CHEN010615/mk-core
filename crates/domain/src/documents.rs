use crate::{store, types::*, Shared};
use mk_ports::{status, DocId, IndexStore};
use rusqlite::{params, Connection};
use std::path::{Path, PathBuf};
use std::sync::Arc;

pub struct GroupService(pub(crate) Arc<Shared>);

impl GroupService {
    pub async fn list_groups(&self) -> Result<Vec<DocGroup>> {
        self.0.with(|_, state| store::groups(&state.db)).await
    }

    pub async fn create_group(&self, name: &str) -> Result<DocGroup> {
        let name = valid_name(name)?;
        self.0
            .with(move |core, state| {
                let id = store::next_id(&state.db, "group")?;
                let inserted = state.db.execute(
                    "INSERT INTO groups VALUES (?1, ?2) ON CONFLICT(name) DO NOTHING",
                    params![id, name],
                )?;
                if inserted == 0 {
                    return Err(Status::new(status::NAME_CONFLICT));
                }
                core.change([DataChange::Groups]);
                store::group(&state.db, &id)
            })
            .await
    }

    pub async fn rename_group(&self, id: &str, name: &str) -> Result<DocGroup> {
        require_custom_group(id)?;
        let name = valid_name(name)?;
        let id = id.to_owned();
        self.0
            .with(move |core, state| {
                store::group(&state.db, &id)?;
                let updated = state.db.execute(
                    "UPDATE OR IGNORE groups SET name = ?1 WHERE id = ?2",
                    params![name, id],
                )?;
                if updated == 0 {
                    return Err(Status::new(status::NAME_CONFLICT));
                }
                core.change([DataChange::Groups]);
                store::group(&state.db, &id)
            })
            .await
    }

    pub async fn delete_group(&self, id: &str) -> Result<()> {
        require_custom_group(id)?;
        let id = id.to_owned();
        self.0
            .with(move |core, state| {
                let tx = state.db.transaction()?;
                store::group(&tx, &id)?;
                let moved = tx.execute(
                    "UPDATE documents SET group_id = ?1 WHERE group_id = ?2",
                    params![store::DEFAULT_GROUP, id],
                )?;
                tx.execute("DELETE FROM groups WHERE id = ?1", [id])?;
                tx.commit()?;
                core.change([DataChange::Groups]);
                if moved > 0 {
                    core.change([DataChange::Documents]);
                }
                Ok(())
            })
            .await
    }
}

fn require_custom_group(id: &str) -> Result<()> {
    if id == store::DEFAULT_GROUP {
        return Err(Status::new(status::NOT_ALLOWED));
    }
    Ok(())
}

pub(crate) fn valid_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 200 {
        return Err(Status::new(status::INVALID_ARGUMENT));
    }
    Ok(name.to_owned())
}

pub struct DocumentService(pub(crate) Arc<Shared>);

impl DocumentService {
    pub async fn list_documents(
        &self,
        query: DocumentQuery,
        page: PageRequest,
    ) -> Result<DocumentPage> {
        if !(1..=200).contains(&page.limit) {
            return Err(Status::new(status::INVALID_ARGUMENT));
        }
        self.0
            .with(move |_, state| store::documents(&state.db, query, page))
            .await
    }

    pub async fn get_document(&self, id: &DocId) -> Result<Document> {
        let id = id.clone();
        self.0
            .with(move |_, state| store::document(&state.db, &id))
            .await
    }

    pub async fn rename_document(&self, id: &DocId, name: &str) -> Result<Document> {
        let name = valid_name(name)?;
        let id = id.clone();
        self.0
            .with(move |core, state| {
                store::document(&state.db, &id)?;
                state.db.execute(
                    "UPDATE documents SET name = ?1 WHERE id = ?2",
                    params![name, id.0],
                )?;
                let document = store::document(&state.db, &id)?;
                let in_history: bool = state.db.query_row(
                    "SELECT EXISTS(SELECT 1 FROM search_hits WHERE doc = ?1
                     UNION ALL SELECT 1 FROM citations WHERE doc = ?1)",
                    [&id.0],
                    |row| row.get(0),
                )?;
                for active in state.answers.values_mut() {
                    active.update_document(&id, Some(&name));
                }
                if document.library_count > 0 {
                    core.change([DataChange::Libraries]);
                }
                if in_history {
                    core.change([DataChange::History]);
                }
                core.change([DataChange::Documents]);
                Ok(document)
            })
            .await
    }

    pub async fn move_documents(&self, ids: &[DocId], group_id: &str) -> Result<()> {
        let ids = document_ids(ids)?;
        let group_id = group_id.to_owned();
        self.0
            .with(move |core, state| {
                let tx = state.db.transaction()?;
                store::group(&tx, &group_id)?;
                for id in ids {
                    store::document(&tx, &id)?;
                    tx.execute(
                        "UPDATE documents SET group_id = ?1 WHERE id = ?2",
                        params![group_id, id.0],
                    )?;
                }
                tx.commit()?;
                core.change([DataChange::Documents, DataChange::Groups]);
                Ok(())
            })
            .await
    }

    pub async fn delete_documents(&self, ids: &[DocId]) -> Result<()> {
        let ids = document_ids(ids)?;
        let core = self.0.clone();
        crate::background(move || {
            let _exclusive = core
                .document_writes
                .lock()
                .expect("document publication mutex");
            {
                let state = core.lock();
                for id in &ids {
                    state
                        .db
                        .query_row("SELECT 1 FROM documents WHERE id = ?1", [&id.0], |_| Ok(()))?;
                }
            }
            for id in ids {
                {
                    let mut state = core.lock();
                    let tx = state.db.transaction()?;
                    tx.execute("INSERT OR IGNORE INTO deletions VALUES (?1)", [&id.0])?;
                    tx.execute(
                        "UPDATE libraries SET updated_at = ?1 WHERE id IN
                        (SELECT library_id FROM library_members WHERE doc = ?2)",
                        params![store::now_ms(), id.0],
                    )?;
                    tx.execute("DELETE FROM library_members WHERE doc = ?1", [&id.0])?;
                    tx.execute("DELETE FROM document_embeddings WHERE doc = ?1", [&id.0])?;
                    let cleared = tx.execute(
                        "UPDATE search_hits SET doc = NULL, snapshot = NULL WHERE doc = ?1",
                        [&id.0],
                    )?;
                    let cited = tx.execute(
                        "UPDATE citations SET doc = NULL, snapshot = NULL WHERE doc = ?1",
                        [&id.0],
                    )?;
                    tx.commit()?;
                    if let Some(deleted) = state.deleted_sources.upgrade() {
                        deleted
                            .lock()
                            .expect("deleted sources mutex")
                            .insert(id.clone());
                    }
                    for active in state.answers.values_mut() {
                        active.update_document(&id, None);
                    }
                    if cleared + cited > 0 {
                        core.change([DataChange::History]);
                    }
                }
                core.change([
                    DataChange::Documents,
                    DataChange::Groups,
                    DataChange::Libraries,
                ]);
                // An index error can follow partial deletion; keep the intent for retry or recovery.
                core.index.delete_document(&id)?;
                remove_file(&core.pdf_path(&id))?;
                core.lock()
                    .db
                    .execute("DELETE FROM documents WHERE id = ?1", [&id.0])?;
            }
            Ok(())
        })
        .await
    }

    pub async fn pdf_file_path(&self, id: &DocId) -> Result<PathBuf> {
        let id = id.clone();
        self.0
            .with(move |core, state| {
                store::document(&state.db, &id)?;
                Ok(core.pdf_path(&id))
            })
            .await
    }
}

fn document_ids(ids: &[DocId]) -> Result<std::collections::BTreeSet<DocId>> {
    if ids.is_empty() {
        return Err(Status::new(status::INVALID_ARGUMENT));
    }
    Ok(ids.iter().cloned().collect())
}

pub(crate) fn resume_deletions(
    db: &mut Connection,
    dir: &Path,
    index: &dyn IndexStore,
) -> Result<()> {
    let ids: Vec<_> = {
        let mut query = db.prepare("SELECT doc FROM deletions")?;
        let rows = query.query_map([], |row| row.get::<_, String>(0).map(DocId))?;
        rows.collect::<rusqlite::Result<_>>()?
    };
    for id in ids {
        index.delete_document(&id)?;
        finish_deletion(db, dir, &id)?;
    }
    Ok(())
}

fn finish_deletion(db: &Connection, dir: &Path, id: &DocId) -> Result<()> {
    remove_file(&crate::pdf_path(dir, id))?;
    db.execute("DELETE FROM documents WHERE id = ?1", [&id.0])?;
    Ok(())
}

pub(crate) fn remove_file(path: &Path) -> Result<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(disk_error(error)),
    }
}
