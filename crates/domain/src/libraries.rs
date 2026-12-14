use crate::documents::valid_name;
use crate::jobs::kick;
use crate::{background, embedding, store, types::*, Shared, State};
use mk_ports::{status, DocId};
use rusqlite::{params, Connection};
use std::collections::BTreeSet;
use std::sync::Arc;

pub struct VectorLibraryService(pub(crate) Arc<Shared>);

impl VectorLibraryService {
    pub async fn list_libraries(&self) -> Result<Vec<LibrarySummary>> {
        self.0
            .with(|_, state| {
                let ids = state
                    .db
                    .prepare("SELECT id FROM libraries ORDER BY updated_at DESC, id")?
                    .query_map([], |row| row.get::<_, String>(0))?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                ids.iter().map(|id| summary(&state.db, id)).collect()
            })
            .await
    }

    pub async fn get_library(&self, id: &str) -> Result<LibraryDetail> {
        let id = id.to_owned();
        self.0
            .with(move |_, state| {
                let summary = summary(&state.db, &id)?;
                let members = state
                    .db
                    .prepare(
                        "SELECT d.id, d.name, d.code, d.done, d.total
                FROM library_members m JOIN document_info d ON d.id = m.doc
                WHERE m.library_id = ?1 ORDER BY d.name, d.id",
                    )?
                    .query_map([&id], |row| {
                        Ok(LibraryMember {
                            doc_id: DocId(row.get(0)?),
                            name: row.get(1)?,
                            embedding: store::read_embedding(row, 2)?,
                        })
                    })?
                    .collect::<rusqlite::Result<_>>()?;
                Ok(LibraryDetail { summary, members })
            })
            .await
    }

    pub async fn create_library(
        &self,
        name: &str,
        selection: Vec<MemberSelection>,
    ) -> Result<MembershipChange> {
        self.membership(MembershipEdit::Create(valid_name(name)?, selection))
            .await
    }

    pub async fn add_members(
        &self,
        id: &str,
        selection: Vec<MemberSelection>,
    ) -> Result<MembershipChange> {
        self.membership(MembershipEdit::Add(id.to_owned(), selection))
            .await
    }

    pub async fn retry_failed(&self, id: &str) -> Result<MembershipChange> {
        self.membership(MembershipEdit::Retry(id.to_owned())).await
    }

    async fn membership(&self, edit: MembershipEdit) -> Result<MembershipChange> {
        self.0
            .with(move |core, state| apply_edit(core, state, edit))
            .await
    }

    pub async fn remove_members(&self, id: &str, doc_ids: &[DocId]) -> Result<LibrarySummary> {
        let id = id.to_owned();
        let docs: BTreeSet<_> = doc_ids.iter().cloned().collect();
        let core = self.0.clone();
        background(move || {
            let _writes = core
                .document_writes
                .lock()
                .expect("document publication mutex");
            let mut state = core.lock();
            let tx = state.db.transaction()?;
            require_library(&tx, &id)?;
            let mut removed = 0;
            for doc in docs {
                removed += tx.execute(
                    "DELETE FROM library_members WHERE library_id = ?1 AND doc = ?2",
                    params![id, doc.0],
                )?;
                drop_unneeded(&tx, &doc.0)?;
            }
            if removed > 0 {
                touch(&tx, &id)?;
            }
            let library = summary(&tx, &id)?;
            tx.commit()?;
            if removed > 0 {
                core.change([DataChange::Libraries, DataChange::Documents]);
            }
            Ok(library)
        })
        .await
    }

    pub async fn rename_library(&self, id: &str, name: &str) -> Result<LibrarySummary> {
        let id = id.to_owned();
        let name = valid_name(name)?;
        self.0
            .with(move |core, state| {
                let tx = state.db.transaction()?;
                require_library(&tx, &id)?;
                let count = tx.execute(
                    "UPDATE OR IGNORE libraries SET name = ?1, updated_at = ?2 WHERE id = ?3",
                    params![name, store::now_ms(), id],
                )?;
                if count == 0 {
                    return Err(Status::new(status::NAME_CONFLICT));
                }
                let changed = tx.execute(
                    "UPDATE chats SET library_name=?1 WHERE library_id=?2",
                    params![name, id],
                )?;
                tx.commit()?;
                if changed > 0 {
                    core.change([DataChange::History]);
                }
                core.change([DataChange::Libraries]);
                summary(&state.db, &id)
            })
            .await
    }

    pub async fn delete_library(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        let core = self.0.clone();
        background(move || {
            let _writes = core
                .document_writes
                .lock()
                .expect("document publication mutex");
            let mut state = core.lock();
            let tx = state.db.transaction()?;
            require_library(&tx, &id)?;
            let docs = tx
                .prepare("SELECT doc FROM library_members WHERE library_id = ?1")?
                .query_map([&id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            let has_chats: bool = tx.query_row(
                "SELECT EXISTS(SELECT 1 FROM chats WHERE library_id=?1)",
                [&id],
                |r| r.get(0),
            )?;
            tx.execute("DELETE FROM libraries WHERE id = ?1", [&id])?;
            for doc in docs {
                drop_unneeded(&tx, &doc)?;
            }
            tx.commit()?;
            if has_chats {
                core.change([DataChange::History]);
            }
            core.change([DataChange::Libraries, DataChange::Documents]);
            Ok(())
        })
        .await
    }
}

enum MembershipEdit {
    Create(String, Vec<MemberSelection>),
    Add(String, Vec<MemberSelection>),
    Retry(String),
}

fn apply_edit(
    core: &Arc<Shared>,
    state: &mut State,
    edit: MembershipEdit,
) -> Result<MembershipChange> {
    let paused = state.paused(BackgroundWork::Embed);
    let tx = state.db.transaction()?;
    let (id, docs, membership_changed) = match edit {
        MembershipEdit::Create(name, selection) => {
            let selected = expand(&tx, selection)?;
            if selected.is_empty() {
                return Err(Status::new(status::INVALID_ARGUMENT));
            }
            let id = store::next_id(&tx, "library")?;
            let inserted = tx.execute(
                "INSERT INTO libraries VALUES (?1, ?2, ?3, ?3) ON CONFLICT(name) DO NOTHING",
                params![id, name, store::now_ms()],
            )?;
            if inserted == 0 {
                return Err(Status::new(status::NAME_CONFLICT));
            }
            let docs = insert_members(&tx, &id, selected)?;
            (id, docs, true)
        }
        MembershipEdit::Add(id, selection) => {
            require_library(&tx, &id)?;
            let docs = insert_members(&tx, &id, expand(&tx, selection)?)?;
            let changed = !docs.is_empty();
            if changed {
                touch(&tx, &id)?;
            }
            (id, docs, changed)
        }
        MembershipEdit::Retry(id) => {
            require_library(&tx, &id)?;
            let docs = tx
                .prepare(
                    "SELECT d.id FROM library_members m JOIN document_info d ON d.id = m.doc
                WHERE m.library_id = ?1 AND d.code BETWEEN 40000 AND 59999 ORDER BY d.id",
                )?
                .query_map([&id], |row| row.get::<_, String>(0))?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            (id, docs, false)
        }
    };
    let queued = embedding::enqueue(&tx, core, &state.jobs, state.current_model, paused, &docs)?;
    let library = summary(&tx, &id)?;
    tx.commit()?;
    let scheduled = !queued.jobs.is_empty();
    for job in queued.jobs {
        state.jobs.insert(job.info.id.clone(), job);
    }
    if membership_changed || scheduled {
        core.change([DataChange::Libraries, DataChange::Documents]);
    }
    if scheduled {
        core.change([DataChange::Jobs, DataChange::EmbeddingModels]);
        kick(core, state, BackgroundWork::Embed);
    }
    Ok(MembershipChange {
        library,
        download_job: queued.download_job,
        embed_job: queued.embed_job,
    })
}

fn require_library(db: &Connection, id: &str) -> Result<()> {
    Ok(db.query_row("SELECT 1 FROM libraries WHERE id = ?1", [id], |_| Ok(()))?)
}

fn touch(db: &Connection, id: &str) -> Result<()> {
    db.execute(
        "UPDATE libraries SET updated_at = ?1 WHERE id = ?2",
        params![store::now_ms(), id],
    )?;
    Ok(())
}

fn expand(db: &Connection, selection: Vec<MemberSelection>) -> Result<BTreeSet<String>> {
    let mut docs = BTreeSet::new();
    let mut group_docs = db.prepare("SELECT id FROM live_documents WHERE group_id = ?1")?;
    for item in selection {
        match item {
            MemberSelection::Document { id } => {
                db.query_row(
                    "SELECT 1 FROM live_documents WHERE id = ?1",
                    [&id.0],
                    |_| Ok(()),
                )?;
                docs.insert(id.0);
            }
            MemberSelection::Group { id } => {
                store::group(db, &id)?;
                for doc in group_docs.query_map([id], |row| row.get::<_, String>(0))? {
                    docs.insert(doc?);
                }
            }
        }
    }
    Ok(docs)
}

fn insert_members(db: &Connection, id: &str, docs: BTreeSet<String>) -> Result<Vec<String>> {
    let mut added = Vec::new();
    let mut insert =
        db.prepare("INSERT INTO library_members VALUES (?1, ?2) ON CONFLICT DO NOTHING")?;
    for doc in docs {
        if insert.execute(params![id, doc])? != 0 {
            added.push(doc);
        }
    }
    Ok(added)
}

fn drop_unneeded(db: &Connection, doc: &str) -> Result<()> {
    db.execute(
        "DELETE FROM document_embeddings WHERE doc = ?1 AND code != ?2
        AND NOT EXISTS (SELECT 1 FROM library_members WHERE doc = ?1)
        AND (profile = (SELECT profile FROM current_model WHERE singleton = 1)
             OR NOT EXISTS (SELECT 1 FROM document_info WHERE id = ?1 AND code = ?2))",
        params![doc, status::OK],
    )?;
    Ok(())
}

fn summary(db: &Connection, id: &str) -> Result<LibrarySummary> {
    let (name, created_at, updated_at) = db.query_row(
        "SELECT name, created_at, updated_at FROM libraries WHERE id = ?1",
        [id],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let (member_count, done, failed): (i32, i32, i32) = db.query_row(
        "SELECT COUNT(*), COUNT(CASE WHEN d.code = ?2 THEN 1 END),
                COUNT(CASE WHEN d.code BETWEEN 40000 AND 59999 THEN 1 END)
         FROM library_members m JOIN document_info d ON d.id = m.doc WHERE m.library_id = ?1",
        params![id, status::OK],
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let code = if member_count == 0 {
        status::EMPTY
    } else if done == member_count {
        status::OK
    } else if done + failed == member_count {
        status::PARTIALLY_FAILED
    } else {
        status::RUNNING
    };
    Ok(LibrarySummary {
        id: id.to_owned(),
        name,
        member_count,
        created_at,
        updated_at,
        status: LibraryStatus {
            status: Status::new(code),
            done_docs: (code == status::RUNNING).then_some(done),
            total_docs: (code == status::RUNNING).then_some(member_count),
            failed_docs: (code == status::PARTIALLY_FAILED).then_some(failed),
        },
    })
}
