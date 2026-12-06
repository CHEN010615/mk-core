use crate::{store, types::*, Shared};
use mk_ports::{DocId, IndexStore};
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
                    return Err(ErrorInfo::new(
                        ErrorCode::NameConflict,
                        "group name already exists",
                    ));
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
                    return Err(ErrorInfo::new(
                        ErrorCode::NameConflict,
                        "group name already exists",
                    ));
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
        return Err(ErrorInfo::new(
            ErrorCode::NotAllowed,
            "default group cannot be changed",
        ));
    }
    Ok(())
}

fn valid_name(name: &str) -> Result<String> {
    let name = name.trim();
    if name.is_empty() || name.chars().count() > 200 {
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "name must contain 1 to 200 characters",
        ));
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
            return Err(ErrorInfo::new(
                ErrorCode::InvalidArgument,
                "page limit must be 1 to 200",
            ));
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
                core.change([DataChange::Documents]);
                store::document(&state.db, &id)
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
                    store::document(&state.db, id)?;
                }
            }
            for id in ids {
                core.lock()
                    .db
                    .execute("INSERT OR IGNORE INTO deletions VALUES (?1)", [&id.0])?;
                // An index error can follow partial deletion; keep the intent for retry or recovery.
                core.index.delete_document(&id)?;
                remove_file(&core.pdf_path(&id))?;
                core.lock()
                    .db
                    .execute("DELETE FROM documents WHERE id = ?1", [&id.0])?;
                core.change([DataChange::Documents, DataChange::Groups]);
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
        return Err(ErrorInfo::new(
            ErrorCode::InvalidArgument,
            "no documents selected",
        ));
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
