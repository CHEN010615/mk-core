use crate::embedding::{self, EmbedJob};
use crate::jobs::{check_cancel, kick, Job, Payload};
use crate::{models, store, types::*, Shared, State};
use mk_ports::{status, CancelToken};
use rusqlite::{named_params, Connection};
use serde::{Deserialize, Serialize};
use std::sync::Arc;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct SwitchJob {
    pub source: String,
    pub target: EmbedJob,
    pub phase: SwitchPhase,
    owns_download: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum SwitchPhase {
    Recompute,
    Abort(Status),
    Committed,
    Done,
}

impl SwitchJob {
    pub fn pending(&self) -> bool {
        self.phase != SwitchPhase::Done
    }

    pub fn owns_work(&self) -> bool {
        matches!(self.phase, SwitchPhase::Recompute | SwitchPhase::Abort(_))
    }

    pub fn retired_or_target(&self) -> &str {
        match self.phase {
            SwitchPhase::Committed => &self.source,
            _ => &self.target.profile,
        }
    }

    pub fn validate_models(
        &self,
        models: &models::Models,
        current: usize,
        kind: &JobKind,
    ) -> Result<()> {
        let source = models.index(&self.source);
        let target = models.index(&self.target.profile);
        let (Some(source), Some(target)) = (source, target) else {
            return Err(Status::new(status::STORAGE_CORRUPTED));
        };
        let expected_current = if self.phase == SwitchPhase::Committed {
            target
        } else {
            source
        };
        let valid = (!self.owns_download || self.target.download.is_some())
            && source != target
            && current == expected_current
            && matches!(kind, JobKind::SwitchModel { to } if *to == models.entry(target).descriptor.profile.model_id);
        if !valid {
            return Err(Status::new(status::STORAGE_CORRUPTED));
        }
        Ok(())
    }

    pub fn can_run(&self, core: &Shared, state: &State) -> bool {
        self.phase != SwitchPhase::Committed
            || !state.profile_readers.contains_key(
                &core
                    .models
                    .index(&self.source)
                    .expect("switch source is in the catalog"),
            )
    }
}

pub(crate) struct ProfileLease {
    core: Arc<Shared>,
    model: usize,
}

impl Shared {
    /// Hold this snapshot until all reads of its index profile have finished.
    pub(crate) fn profile_lease(self: &Arc<Self>) -> ProfileLease {
        let mut state = self.lock();
        let model = state.current_model;
        *state.profile_readers.entry(model).or_default() += 1;
        ProfileLease {
            core: self.clone(),
            model,
        }
    }
}

impl ProfileLease {
    pub fn model(&self) -> usize {
        self.model
    }
}

impl Drop for ProfileLease {
    fn drop(&mut self) {
        let mut state = self.core.lock();
        let readers = state
            .profile_readers
            .get_mut(&self.model)
            .expect("live profile reader");
        *readers -= 1;
        if *readers == 0 {
            state.profile_readers.remove(&self.model);
            kick(&self.core, &mut state, BackgroundWork::Embed);
        }
    }
}

// Both the estimate and the final coverage check use all retained source vectors and live members.
const COVERAGE: &str = "
    FROM live_documents d
    WHERE EXISTS(
        SELECT 1 FROM document_embeddings e WHERE e.doc = d.id AND e.profile = :source AND e.code = :ok
    ) OR EXISTS(SELECT 1 FROM library_members m WHERE m.doc = d.id)";

pub(crate) fn estimate(core: &Shared, state: &State, target: usize) -> Result<SwitchEstimate> {
    let source = state.current_model;
    let (docs, chunks, largest): (i32, i64, i64) = state.db.query_row(
        &format!("SELECT COUNT(*), COALESCE(SUM(d.chunk_count), 0), COALESCE(MAX(d.chunk_count), 0) {COVERAGE}"),
        named_params! {":source": core.models.key(source), ":ok": status::OK},
        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
    )?;
    let download = core
        .models
        .remaining_bytes(&state.db, &core.data_dir, target)?;
    let target_dims = core
        .models
        .entry(target)
        .descriptor
        .profile
        .dimensions
        .get() as i128;
    let source_dims = core
        .models
        .entry(source)
        .descriptor
        .profile
        .dimensions
        .get() as i128;
    // Each index vector has int8 values, one f32 scale and an allowance for SQLite
    // records and indexing. Keep room for staged f32 vectors on both sides of a preemption.
    let index = i128::from(chunks) * (target_dims + 4 + 64);
    let staged = i128::from(largest) * (target_dims + source_dims) * 4;
    let extra_storage_bytes = i64::try_from(i128::from(download) + index + staged)
        .map_err(|_| Status::new(status::STORAGE_FULL))?;
    Ok(SwitchEstimate {
        download_bytes: download as i64,
        extra_storage_bytes,
        docs_to_embed: docs,
    })
}

pub(crate) fn enqueue(core: &Arc<Shared>, state: &mut State, target: usize) -> Result<String> {
    let current = state.current_model;
    if target == current {
        return Err(Status::new(status::INVALID_ARGUMENT));
    }
    if state
        .jobs
        .values()
        .any(|job| matches!(&job.payload, Payload::Switch(switch) if switch.pending()))
    {
        return Err(Status::new(status::JOB_CONFLICT));
    }
    let required = estimate(core, state, target)?.extra_storage_bytes as u64;
    core.models.check_space(&core.data_dir, required)?;
    let paused = state.paused(BackgroundWork::Embed);
    let tx = state.db.transaction()?;
    let (download, new_download) = models::queue_download(&tx, core, &state.jobs, target, paused)?;
    let id = store::next_id(&tx, "switch")?;
    let mut job = Job::new(
        id.clone(),
        JobKind::SwitchModel {
            to: core
                .models
                .entry(target)
                .descriptor
                .profile
                .model_id
                .clone(),
        },
        Payload::Switch(SwitchJob {
            source: core.models.key(current).to_owned(),
            target: EmbedJob::new(core.models.key(target).to_owned(), download),
            phase: SwitchPhase::Recompute,
            owns_download: new_download.is_some(),
        }),
        JobProgress {
            done: 0,
            total: 0,
            unit: ProgressUnit::Chunks,
            eta_seconds: None,
        },
        paused,
    );
    store::save_job(&tx, &job)?;
    enqueue_missing(&tx, &job)?;
    embedding::update_progress(&tx, &mut job)?;
    store::save_job(&tx, &job)?;
    tx.commit()?;
    if let Some(download) = new_download {
        state.jobs.insert(download.info.id.clone(), download);
        core.change([DataChange::EmbeddingModels]);
    }
    state.jobs.insert(id.clone(), job);
    core.change([DataChange::Jobs]);
    kick(core, state, BackgroundWork::Embed);
    Ok(id)
}

fn enqueue_missing(db: &Connection, job: &Job) -> Result<usize> {
    let switch = payload(job);
    let sql = format!("INSERT INTO document_embeddings (doc, profile, job, position, code, done, total)
        SELECT desired.id, :target, :job, ROW_NUMBER() OVER (ORDER BY desired.id), :queued, 0, desired.chunk_count
        FROM (SELECT d.id, d.chunk_count {COVERAGE}) desired
        WHERE NOT EXISTS (SELECT 1 FROM document_embeddings e WHERE e.doc = desired.id AND e.profile = :target AND e.code = :ok)");
    Ok(db.execute(
        &sql,
        named_params! {
            ":source": switch.source, ":target": switch.target.profile, ":job": job.info.id,
            ":queued": status::QUEUED, ":ok": status::OK,
        },
    )?)
}

fn payload(job: &Job) -> &SwitchJob {
    let Payload::Switch(switch) = &job.payload else {
        unreachable!("switch payload")
    };
    switch
}

fn set_phase(job: &mut Job, phase: SwitchPhase) {
    let Payload::Switch(switch) = &mut job.payload else {
        unreachable!("switch payload")
    };
    switch.phase = phase;
}

pub(crate) fn pending_old_work(core: &Shared, state: &State) -> bool {
    state.jobs.values().any(|job| {
        !job.info.state.terminal()
            && match &job.payload {
                Payload::Embed(_) => true,
                Payload::Download(download) => {
                    download.sha == *core.models.sha(state.current_model)
                }
                _ => false,
            }
    })
}

pub(crate) fn prepare_abort(core: &Shared, state: &State, job: &Job) -> Option<Job> {
    let Payload::Switch(switch) = &job.payload else {
        return None;
    };
    if !switch.owns_download || switch.phase != SwitchPhase::Recompute {
        return None;
    }
    let id = switch.target.download.as_ref().expect("owned download ID");
    let mut download = state.jobs[id].clone();
    let Payload::Download(file) = &download.payload else {
        unreachable!("switch download payload")
    };
    // A same-SHA download also serves the current model and its ordinary embedding jobs.
    if download.info.state.terminal() || file.sha == *core.models.sha(state.current_model) {
        return None;
    }
    download.cancelled = true;
    Some(download)
}

pub(crate) fn step(core: &Arc<Shared>, job: &mut Job, cancel: &CancelToken) -> Result<()> {
    match payload(job).phase.clone() {
        SwitchPhase::Recompute => {
            {
                let state = core.lock();
                if !job.cancelled
                    && !embedding::dependency_failed(job, &state.jobs)
                    && !state.paused(BackgroundWork::Embed)
                    && pending_old_work(core, &state)
                {
                    job.info.state = JobState::new(status::PAUSED_PREEMPTED);
                    return Ok(());
                }
            }
            if embedding::step(core, job, cancel)? {
                commit_or_extend(core, job, cancel)?;
            }
            Ok(())
        }
        SwitchPhase::Abort(reason) => clean(core, job, reason.code, false),
        SwitchPhase::Committed => clean(core, job, status::OK, true),
        SwitchPhase::Done => unreachable!("finished switch does not run"),
    }
}

fn commit_or_extend(core: &Arc<Shared>, job: &mut Job, cancel: &CancelToken) -> Result<()> {
    let mut state = core.lock();
    check_cancel(cancel)?;
    if state.paused(BackgroundWork::Embed) || pending_old_work(core, &state) {
        return Ok(());
    }
    let switch = payload(job);
    let target = core
        .models
        .index(&switch.target.profile)
        .expect("switch target is in the catalog");
    let tx = state.db.transaction()?;
    let added = enqueue_missing(&tx, job)?;
    embedding::update_progress(&tx, job)?;
    if added != 0 {
        store::save_job(&tx, job)?;
        tx.commit()?;
        return Ok(());
    }
    tx.execute(
        "UPDATE current_model SET profile = ?1 WHERE singleton = 1",
        [core.models.key(target)],
    )?;
    let mut committed = job.clone();
    set_phase(&mut committed, SwitchPhase::Committed);
    store::save_job(&tx, &committed)?;
    tx.commit()?;
    state.current_model = target;
    state
        .jobs
        .insert(committed.info.id.clone(), committed.clone());
    *job = committed;
    core.change([
        DataChange::EmbeddingModels,
        DataChange::Documents,
        DataChange::Libraries,
    ]);
    Ok(())
}

fn clean(core: &Arc<Shared>, job: &mut Job, result: u32, committed: bool) -> Result<()> {
    let switch = payload(job);
    let key = switch.retired_or_target();
    let model = core
        .models
        .index(key)
        .expect("cleanup profile is in the catalog");
    {
        let _writes = core
            .document_writes
            .lock()
            .expect("document publication mutex");
        core.index
            .delete_vectors(&core.models.entry(model).descriptor.profile)?;
        core.lock()
            .db
            .execute("DELETE FROM document_embeddings WHERE profile = ?1", [key])?;
    }
    core.models.evict(model);
    if committed {
        let current = core.lock().current_model;
        if core.models.sha(model) != core.models.sha(current) {
            core.models.remove_file(core, model)?;
        }
        core.change([DataChange::EmbeddingModels]);
    }
    set_phase(job, SwitchPhase::Done);
    job.finish(result);
    Ok(())
}

pub(crate) fn checkpoint(job: &mut Job, failed: Option<u32>) {
    if let Some(code) = failed {
        match payload(job).phase {
            SwitchPhase::Recompute => set_phase(job, SwitchPhase::Abort(Status::new(code))),
            SwitchPhase::Abort(_) | SwitchPhase::Committed => job.finish(code),
            SwitchPhase::Done => {}
        }
    }
}

#[cfg(test)]
mod tests;
