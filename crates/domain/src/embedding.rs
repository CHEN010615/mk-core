use crate::jobs::{check_cancel, Job, Payload};
use crate::{models, store, types::*, Shared, State};
use mk_ports::{status, CancelToken, DocId, Vector};
use rusqlite::{params, Connection, OptionalExtension, Row};
use serde::{Deserialize, Serialize};
use std::{collections::BTreeMap, sync::Arc};

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct EmbedJob {
    pub profile: String,
    pub download: Option<String>,
    pub started: bool,
    failed: Vec<String>,
    settled_done: i64,
    settled_total: i64,
}

impl EmbedJob {
    pub fn new(profile: String, download: Option<String>) -> Self {
        Self {
            profile,
            download,
            started: false,
            failed: Vec::new(),
            settled_done: 0,
            settled_total: 0,
        }
    }

    pub fn failed(&self) -> &[String] {
        &self.failed
    }
}

pub(crate) struct Queued {
    pub download_job: Option<String>,
    pub embed_job: Option<String>,
    pub jobs: Vec<Job>,
}

pub(crate) fn enqueue(
    db: &Connection,
    core: &Shared,
    jobs: &BTreeMap<String, Job>,
    current: usize,
    paused: bool,
    docs: &[String],
) -> Result<Queued> {
    let empty = Queued {
        download_job: None,
        embed_job: None,
        jobs: vec![],
    };
    let profile = core.models.key(current);
    let mut unclaimed = Vec::new();
    let mut existing = None;
    let mut lookup =
        db.prepare("SELECT job, code FROM document_embeddings WHERE doc = ?1 AND profile = ?2")?;
    for doc in docs {
        match lookup
            .query_row(params![doc, profile], |row| {
                Ok((row.get::<_, Option<String>>(0)?, row.get::<_, u32>(1)?))
            })
            .optional()?
        {
            Some((Some(owner), _)) => {
                if existing.is_none() || !payload(&jobs[&owner]).started {
                    existing = Some(owner);
                }
            }
            Some((None, status::OK)) => {}
            _ => unclaimed.push(doc),
        }
    }
    if unclaimed.is_empty() {
        return match existing {
            Some(id) => Ok(Queued {
                download_job: if core.models.installed(db, current)? {
                    None
                } else {
                    payload(&jobs[&id]).download.clone()
                },
                embed_job: Some(id),
                ..empty
            }),
            None => Ok(empty),
        };
    }

    let (mut job, download_job, new_download) = if let Some(queued) = jobs.values().find(|job| {
        !job.cancelled && !job.info.state.terminal() && !dependency_failed(job, jobs)
            && matches!(&job.payload, Payload::Embed(embed) if !embed.started && embed.profile == profile)
    }) {
        let download = if core.models.installed(db, current)? { None } else { payload(queued).download.clone() };
        (queued.clone(), download, None)
    } else {
        let (download, new_download) = models::queue_download(db, core, jobs, current, paused)?;
        let job = Job::new(store::next_id(db, "embed")?, JobKind::Embed, Payload::Embed(EmbedJob::new(profile.to_owned(), download.clone())), JobProgress { done: 0, total: 0, unit: ProgressUnit::Chunks, eta_seconds: None }, paused);
        store::save_job(db, &job)?;
        (job, download, new_download)
    };
    let id = &job.info.id;
    for doc in unclaimed {
        db.execute("INSERT INTO document_embeddings
            SELECT id, ?2, ?3,
                (SELECT COALESCE(MAX(position), -1) + 1 FROM document_embeddings WHERE job = ?3),
                ?4, 0, chunk_count FROM live_documents WHERE id = ?1
            ON CONFLICT(doc, profile) DO UPDATE SET job = excluded.job, position = excluded.position, code = excluded.code",
            params![doc, profile, id, status::QUEUED])?;
    }
    update_progress(db, &mut job)?;
    let id = job.info.id.clone();
    store::save_job(db, &job)?;
    Ok(Queued {
        download_job,
        embed_job: Some(id),
        jobs: new_download.into_iter().chain([job]).collect(),
    })
}

pub(crate) fn dependency_failed(job: &Job, jobs: &BTreeMap<String, Job>) -> bool {
    job.dependency().is_some_and(|id| {
        let dependency = &jobs[id];
        dependency.info.state.terminal() && dependency.info.state.status.code != status::OK
    })
}

pub(crate) fn ready(job: &Job, jobs: &BTreeMap<String, Job>) -> bool {
    job.dependency()
        .is_none_or(|id| jobs[id].info.state.terminal())
}

pub(crate) fn recover(
    db: &Connection,
    models: &models::Models,
    current: usize,
    jobs: &BTreeMap<String, Job>,
) -> Result<()> {
    let current_key = models.key(current);
    let mut switch = None;
    for job in jobs.values() {
        if let Some(id) = job.dependency().filter(|_| !job.info.state.terminal()) {
            let matching_download = jobs.get(id).is_some_and(|dependency| {
                let key = &payload(job).profile;
                matches!(&dependency.payload, Payload::Download(download)
                    if models.index(key).is_some_and(|model| *models.sha(model) == download.sha))
            });
            if !matching_download {
                return Err(Status::new(status::STORAGE_CORRUPTED));
            }
        }
        match &job.payload {
            Payload::Embed(embed) if !job.info.state.terminal() && embed.profile != current_key => {
                return Err(Status::new(status::STORAGE_CORRUPTED));
            }
            Payload::Switch(next) if next.pending() => {
                if switch.is_some() {
                    return Err(Status::new(status::STORAGE_CORRUPTED));
                }
                next.validate_models(models, current, &job.info.kind)?;
                switch = Some(next);
            }
            _ => {}
        }
    }
    let mut query = db.prepare("SELECT DISTINCT job, profile, code FROM document_embeddings")?;
    let rows = query.query_map([], |row| {
        Ok((
            row.get::<_, Option<String>>(0)?,
            row.get::<_, String>(1)?,
            row.get::<_, u32>(2)?,
        ))
    })?;
    for row in rows {
        let (owner, profile, code) = row?;
        let known = profile == current_key
            || switch.is_some_and(|switch| switch.retired_or_target() == profile);
        let valid = known
            && match (owner, code) {
                (Some(id), status::QUEUED | status::RUNNING) => {
                    jobs.get(&id).is_some_and(|job| match &job.payload {
                        Payload::Embed(embed) => {
                            !job.info.state.terminal() && embed.profile == profile
                        }
                        Payload::Switch(switch) => {
                            switch.owns_work() && switch.target.profile == profile
                        }
                        _ => false,
                    })
                }
                (None, code) => code == status::OK || model_failure(code),
                _ => false,
            };
        if !valid {
            return Err(Status::new(status::STORAGE_CORRUPTED));
        }
    }
    Ok(())
}

pub(crate) fn model_failure(code: u32) -> bool {
    matches!(
        code,
        status::INVALID_ARGUMENT
            | status::CANCELLED
            | status::INTERNAL
            | status::FILE_UNREADABLE
            | status::EMBEDDING_FAILED
            | status::MODEL_NOT_CONFIGURED
            | status::MODEL_NOT_DOWNLOADED
            | status::STORAGE_CORRUPTED
            | status::MODEL_CHECKSUM_MISMATCH
            | status::MODEL_DOWNLOAD_FAILED
            | status::NETWORK_UNAVAILABLE
            | status::NETWORK_TIMEOUT
            | status::NETWORK_INTERRUPTED
            | status::STORAGE_FULL
            | status::OUT_OF_MEMORY
            | status::TLS_ERROR
    )
}

fn payload(job: &Job) -> &EmbedJob {
    match &job.payload {
        Payload::Embed(embed) => embed,
        Payload::Switch(switch) => &switch.target,
        _ => unreachable!("job has embedding work"),
    }
}

fn payload_mut(job: &mut Job) -> &mut EmbedJob {
    match &mut job.payload {
        Payload::Embed(embed) => embed,
        Payload::Switch(switch) => &mut switch.target,
        _ => unreachable!("job has embedding work"),
    }
}

pub(crate) fn update_progress(db: &Connection, job: &mut Job) -> Result<()> {
    let (done, total): (i64, i64) = db.query_row(
        "SELECT COALESCE(SUM(done), 0), COALESCE(SUM(total), 0) FROM document_embeddings WHERE job = ?1",
        [&job.info.id], |row| Ok((row.get(0)?, row.get(1)?)))?;
    job.info.progress.done = payload(job).settled_done + done;
    job.info.progress.total = payload(job).settled_total + total;
    Ok(())
}

struct Work {
    doc: DocId,
    done: usize,
    total: usize,
}

fn work(row: &Row<'_>) -> rusqlite::Result<Work> {
    Ok(Work {
        doc: DocId(row.get(0)?),
        done: row.get::<_, u32>(1)? as usize,
        total: row.get::<_, u32>(2)? as usize,
    })
}

pub(crate) fn step(core: &Arc<Shared>, job: &mut Job, cancel: &CancelToken) -> Result<bool> {
    check_cancel(cancel)?;
    let profile = payload(job).profile.clone();
    let model = core
        .models
        .index(&profile)
        .expect("job profile is in the catalog");
    let next = {
        let state = core.lock();
        if dependency_failed(job, &state.jobs) {
            return Err(Status::new(status::MODEL_DOWNLOAD_FAILED));
        }
        if state.paused(BackgroundWork::Embed) {
            return Ok(false);
        }
        let next = state.db.query_row("SELECT doc, done, total FROM document_embeddings WHERE job = ?1 ORDER BY position LIMIT 1",
            [&job.info.id], work).optional()?;
        if let Some(next) = &next {
            let changed = state.db.execute(
                "UPDATE document_embeddings SET code = ?1
                WHERE doc = ?2 AND profile = ?3 AND code != ?1",
                params![status::RUNNING, next.doc.0, profile],
            )?;
            if changed > 0 {
                core.change([DataChange::Documents, DataChange::Libraries]);
            }
        } else {
            update_progress(&state.db, job)?;
        }
        next
    };
    let Some(next) = next else {
        return Ok(true);
    };
    if next.done == next.total {
        publish(core, job, model, &next, cancel)?;
        return Ok(false);
    }

    let result = infer(core, model, &next, cancel);
    let mut state = core.lock();
    if !owns(&state.db, job, &profile, &next.doc)? {
        return Ok(false);
    }
    check_cancel(cancel)?;
    match result {
        Ok(Some(vectors)) => {
            let bytes: Vec<_> = vectors
                .iter()
                .flat_map(|vector| vector.0.iter().flat_map(|value| value.to_le_bytes()))
                .collect();
            let tx = state.db.transaction()?;
            tx.execute(
                "INSERT INTO embedding_batches VALUES (?1, ?2, ?3, ?4)",
                params![next.doc.0, profile, next.done as i64, bytes],
            )?;
            tx.execute(
                "UPDATE document_embeddings SET done = ?1 WHERE doc = ?2 AND profile = ?3",
                params![(next.done + vectors.len()) as i64, next.doc.0, profile],
            )?;
            update_progress(&tx, job)?;
            store::save_job(&tx, job)?;
            tx.commit()?;
            core.change([DataChange::Documents, DataChange::Libraries]);
        }
        Ok(None) => {}
        Err(_) if state.paused(BackgroundWork::Embed) => {}
        Err(error) => settle(core, &mut state, job, &profile, &next, error.code)?,
    }
    Ok(false)
}

fn infer(
    core: &Shared,
    model: usize,
    next: &Work,
    cancel: &CancelToken,
) -> Result<Option<Vec<Vector>>> {
    let chunks = core
        .lock()
        .embedding_chunks
        .as_ref()
        .filter(|(doc, _)| *doc == next.doc)
        .map(|(_, chunks)| chunks.clone());
    let chunks = match chunks {
        Some(chunks) => chunks,
        None => {
            let chunks = Arc::new(core.index.document_chunks(&next.doc)?);
            if chunks.len() != next.total {
                return Err(Status::new(status::STORAGE_CORRUPTED));
            }
            core.lock().embedding_chunks = Some((next.doc.clone(), chunks.clone()));
            chunks
        }
    };
    let end = next.done + core.models.batch_size().min(next.total - next.done);
    let texts: Vec<_> = chunks[next.done..end]
        .iter()
        .map(|chunk| chunk.text.as_str())
        .collect();
    let _inference = core.inference.blocking_lock();
    check_cancel(cancel)?;
    if !core.waiting_searches.is_closed() || core.lock().paused(BackgroundWork::Embed) {
        return Ok(None);
    }
    let embedder = core.models.load(core, model)?;
    check_cancel(cancel)?;
    if !core.waiting_searches.is_closed() || core.lock().paused(BackgroundWork::Embed) {
        return Ok(None);
    }
    let vectors = embedder.embed_documents(&texts, cancel)?;
    let dimensions = core.models.entry(model).descriptor.profile.dimensions.get();
    if vectors.len() != texts.len() || vectors.iter().any(|vector| vector.0.len() != dimensions) {
        return Err(Status::new(status::EMBEDDING_FAILED));
    }
    Ok(Some(vectors))
}

fn owns(db: &Connection, job: &Job, profile: &str, doc: &DocId) -> Result<bool> {
    Ok(db.query_row(
        "SELECT EXISTS (SELECT 1 FROM document_embeddings e
        JOIN live_documents d ON d.id = e.doc WHERE e.job = ?1 AND e.doc = ?2 AND e.profile = ?3)",
        params![job.info.id, doc.0, profile],
        |row| row.get(0),
    )?)
}

fn publish(
    core: &Arc<Shared>,
    job: &mut Job,
    model: usize,
    next: &Work,
    cancel: &CancelToken,
) -> Result<()> {
    let _publication = core
        .document_writes
        .lock()
        .expect("document publication mutex");
    let profile = &core.models.entry(model).descriptor.profile;
    let key = core.models.key(model);
    {
        let state = core.lock();
        if !owns(&state.db, job, key, &next.doc)? || state.paused(BackgroundWork::Embed) {
            return Ok(());
        }
    }
    check_cancel(cancel)?;
    // The batch cursor is the publication intent. A committed index write can survive
    // a crash before the metadata confirmation.
    let code = match core.index.vector_profiles(&next.doc) {
        Ok(profiles) if profiles.contains(profile) => status::OK,
        Ok(_) => {
            let vectors = staged_vectors(&core.lock().db, key, next, profile.dimensions.get())?;
            check_cancel(cancel)?;
            match core.index.put_vectors(&next.doc, profile, &vectors) {
                Ok(()) => status::OK,
                Err(error) => error.code(),
            }
        }
        Err(error) => error.code(),
    };
    let mut state = core.lock();
    settle(core, &mut state, job, key, next, code)
}

fn staged_vectors(
    db: &Connection,
    key: &str,
    next: &Work,
    dimensions: usize,
) -> Result<Vec<Vector>> {
    let mut stmt = db.prepare(
        "SELECT first_chunk, vectors FROM embedding_batches
        WHERE doc = ?1 AND profile = ?2 ORDER BY first_chunk",
    )?;
    let mut batches = stmt.query(params![next.doc.0, key])?;
    let mut vectors = Vec::with_capacity(next.total);
    let stride = dimensions * size_of::<f32>();
    while let Some(batch) = batches.next()? {
        let first = batch.get::<_, u32>(0)? as usize;
        let bytes = batch
            .get_ref(1)?
            .as_blob()
            .map_err(|_| Status::new(status::STORAGE_CORRUPTED))?;
        if first != vectors.len() || bytes.is_empty() || bytes.len() % stride != 0 {
            return Err(Status::new(status::STORAGE_CORRUPTED));
        }
        vectors.extend(bytes.chunks_exact(stride).map(|values| {
            Vector(
                values
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .map(|value| f32::from_le_bytes(*value))
                    .collect(),
            )
        }));
    }
    if vectors.len() != next.total {
        return Err(Status::new(status::STORAGE_CORRUPTED));
    }
    Ok(vectors)
}

fn settle(
    core: &Arc<Shared>,
    state: &mut State,
    job: &mut Job,
    profile: &str,
    next: &Work,
    code: u32,
) -> Result<()> {
    if code != status::OK && matches!(job.payload, Payload::Switch(_)) {
        return Err(Status::new(code));
    }
    let mut committed = job.clone();
    committed.cancelled |= state.jobs[&job.info.id].cancelled;
    let tx = state.db.transaction()?;
    tx.execute(
        "UPDATE document_embeddings SET job = NULL, code = ?1 WHERE doc = ?2 AND profile = ?3",
        params![code, next.doc.0, profile],
    )?;
    if code == status::OK {
        tx.execute(
            "DELETE FROM embedding_batches WHERE doc = ?1 AND profile = ?2",
            params![next.doc.0, profile],
        )?;
    } else {
        payload_mut(&mut committed).failed.push(next.doc.0.clone());
    }
    payload_mut(&mut committed).settled_done += next.done as i64;
    payload_mut(&mut committed).settled_total += next.total as i64;
    update_progress(&tx, &mut committed)?;
    store::save_job(&tx, &committed)?;
    tx.commit()?;
    *job = committed;
    state.embedding_chunks = None;
    core.change([DataChange::Documents, DataChange::Libraries]);
    Ok(())
}

pub(crate) fn fail(db: &Connection, job: &mut Job, code: u32) -> Result<()> {
    update_progress(db, job)?;
    let failed = db
        .prepare(
            "UPDATE document_embeddings SET job = NULL, code = ?2 WHERE job = ?1 RETURNING doc",
        )?
        .query_map(params![job.info.id, code], |row| row.get::<_, String>(0))?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    payload_mut(job).failed.extend(failed);
    payload_mut(job).failed.sort_unstable();
    Ok(())
}
