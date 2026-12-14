use crate::documents::{remove_file, DocumentService};
use crate::store::{self, now_ms};
use crate::{background, embedding, models, split_page, switching, types::*, Shared, State};
use mk_ports::{status, ByteSource, CancelToken, DocId, PageGeometry, PortError};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use std::collections::BTreeMap;
use std::fs::{self, File};
use std::io::{Read, Seek, SeekFrom, Write};
use std::path::{Component, Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use std::time::{Duration, Instant};
use switching::SwitchPhase;

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct Job {
    pub info: JobInfo,
    pub(crate) payload: Payload,
    pub(crate) cancelled: bool,
    dismissed: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) enum Payload {
    Import(ImportJob),
    Embed(crate::embedding::EmbedJob),
    Download(crate::models::DownloadJob),
    Switch(switching::SwitchJob),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
pub(crate) struct ImportJob {
    entries: Vec<Entry>,
    folder: Option<Folder>,
}

impl Job {
    fn import(&self) -> &ImportJob {
        let Payload::Import(import) = &self.payload else {
            unreachable!("import job payload")
        };
        import
    }

    fn import_mut(&mut self) -> &mut ImportJob {
        let Payload::Import(import) = &mut self.payload else {
            unreachable!("import job payload")
        };
        import
    }

    pub(crate) fn new(
        id: String,
        kind: JobKind,
        payload: Payload,
        progress: JobProgress,
        paused: bool,
    ) -> Self {
        Self {
            info: JobInfo {
                id,
                kind,
                state: JobState::new(if paused {
                    status::PAUSED_BACKGROUND
                } else {
                    status::QUEUED
                }),
                progress,
                created_at: now_ms(),
                finished_at: None,
            },
            payload,
            cancelled: false,
            dismissed: false,
        }
    }

    pub(crate) fn finish(&mut self, code: u32) {
        self.info.state = JobState::new(code);
        self.info.finished_at = Some(now_ms());
    }

    pub(crate) fn dependency(&self) -> Option<&str> {
        match &self.payload {
            Payload::Embed(embed) => embed.download.as_deref(),
            Payload::Switch(switch) if switch.phase == SwitchPhase::Recompute => {
                switch.target.download.as_deref()
            }
            _ => None,
        }
    }

    pub(crate) fn cleanup_pending(&self) -> bool {
        matches!(&self.payload, Payload::Switch(switch) if matches!(switch.phase, SwitchPhase::Abort(_) | SwitchPhase::Committed))
    }

    pub(crate) fn validate_checkpoint(&self, id: &str) -> Result<()> {
        let (prefix, kind_matches) = match (&self.payload, &self.info.kind, self.info.progress.unit)
        {
            (Payload::Import(_), JobKind::Import { .. }, ProgressUnit::Files) => ("import", true),
            (Payload::Embed(_), JobKind::Embed, ProgressUnit::Chunks) => ("embed", true),
            (Payload::Download(_), JobKind::DownloadModel { .. }, ProgressUnit::Bytes) => {
                ("download", true)
            }
            (Payload::Switch(_), JobKind::SwitchModel { .. }, ProgressUnit::Chunks) => {
                ("switch", true)
            }
            _ => ("", false),
        };
        let state = &self.info.state;
        let valid_code = match &self.payload {
            Payload::Import(import) => {
                let valid_state = matches!(
                    state.status.code,
                    status::QUEUED
                        | status::RUNNING
                        | status::PAUSED_BACKGROUND
                        | status::PAUSED_PREEMPTED
                        | status::OK
                ) || is_import_failure(state.status.code);
                valid_state
                    && import.entries.iter().all(|entry| match &entry.phase {
                        Phase::Done(outcome) => valid_checkpoint_outcome(outcome),
                        Phase::Pending | Phase::Staged(_) => true,
                    })
            }
            Payload::Switch(switch) => {
                let code = state.status.code;
                let phase_valid = match &switch.phase {
                    SwitchPhase::Recompute => !state.terminal(),
                    SwitchPhase::Committed => !self.cancelled && code != status::OK,
                    SwitchPhase::Abort(reason) => {
                        embedding::model_failure(reason.code)
                            && reason.retryable == status::retryable(reason.code)
                            && code != status::OK
                    }
                    SwitchPhase::Done => state.terminal(),
                };
                phase_valid
                    && (matches!(
                        code,
                        status::QUEUED
                            | status::RUNNING
                            | status::PAUSED_BACKGROUND
                            | status::PAUSED_PREEMPTED
                            | status::OK
                    ) || embedding::model_failure(code))
            }
            _ => {
                matches!(
                    state.status.code,
                    status::QUEUED | status::RUNNING | status::PAUSED_BACKGROUND | status::OK
                ) || crate::embedding::model_failure(state.status.code)
            }
        };
        let valid_id = id.split_once('-').is_some_and(|(kind, suffix)| {
            kind == prefix && suffix.len() == 19 && suffix.bytes().all(|byte| byte.is_ascii_digit())
        });
        if !kind_matches
            || !valid_id
            || self.info.id != id
            || !valid_code
            || state.status.retryable != status::retryable(state.status.code)
            || state.terminal() != self.info.finished_at.is_some()
            || !(0..=self.info.progress.total).contains(&self.info.progress.done)
        {
            return Err(Status::new(status::STORAGE_CORRUPTED));
        }
        Ok(())
    }

    pub(crate) fn expired(&self, now: i64) -> bool {
        !self.cleanup_pending()
            && self
                .info
                .finished_at
                .is_some_and(|finished| now - finished >= 30 * 24 * 60 * 60 * 1000)
    }
}

// The failure codes the original M1 ErrorCode enum could store.
fn is_import_failure(code: u32) -> bool {
    matches!(
        code,
        status::INVALID_ARGUMENT
            | status::NOT_FOUND
            | status::NAME_CONFLICT
            | status::NOT_ALLOWED
            | status::CANCELLED
            | status::FILE_UNREADABLE
            | status::FILE_PERMISSION_DENIED
            | status::FILE_NOT_DOWNLOADED
            | status::NOT_PDF
            | status::PDF_NO_TEXT
            | status::PDF_ENCRYPTED
            | status::PDF_CORRUPTED
            | status::STORAGE_FULL
            | status::STORAGE_LOCKED
            | status::STORAGE_CORRUPTED
            | status::OUT_OF_MEMORY
            | status::JOB_NOT_FINISHED
            | status::JOB_CONFLICT
            | status::INTERNAL
    )
}

fn valid_checkpoint_outcome(outcome: &ImportOutcome) -> bool {
    let code = outcome.status.code;
    if outcome.status.retryable != status::retryable(code) {
        return false;
    }
    let fields = (
        outcome.doc_id.is_some(),
        outcome.existing_doc_id.is_some(),
        outcome.existing_name.is_some(),
    );
    let expected = match code {
        status::OK => (true, false, false),
        status::ALREADY_EXISTS => (false, true, true),
        status::SOURCE_GONE | status::NOT_PROCESSED => (false, false, false),
        _ if is_import_failure(code) => (false, false, false),
        _ => return false,
    };
    fields == expected
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Folder {
    name: String,
    token: Option<String>,
    listed: bool,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Entry {
    path: String,
    token: Option<String>,
    phase: Phase,
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
enum Phase {
    Pending,
    Staged(Staged),
    Done(ImportOutcome),
}

#[derive(Clone, PartialEq, Eq, Serialize, Deserialize)]
struct Staged {
    digest: [u8; 32],
    size: i64,
    doc_id: String,
}

struct OpenFile(Box<dyn FileSource>);
struct OpenFolder(Box<dyn FolderSource>, bool);

impl Drop for OpenFile {
    fn drop(&mut self) {
        self.0.finish();
    }
}

impl Drop for OpenFolder {
    fn drop(&mut self) {
        self.0.finish();
    }
}

#[derive(Default)]
pub(crate) struct LiveSources {
    files: BTreeMap<usize, OpenFile>,
    folder: Option<OpenFolder>,
    folder_unavailable: bool,
}

pub struct JobService(pub(crate) Arc<Shared>);

impl JobService {
    pub async fn list_jobs(&self) -> Result<Vec<JobInfo>> {
        self.0
            .with(|_, state| {
                let now = now_ms();
                Ok(state
                    .jobs
                    .values()
                    .filter(|job| !job.dismissed && !job.expired(now))
                    .map(|job| job.info.clone())
                    .collect())
            })
            .await
    }

    pub async fn get_job(&self, id: &str) -> Result<JobInfo> {
        let id = id.to_owned();
        self.0
            .with(move |_, state| Ok(find_job(state, &id)?.info.clone()))
            .await
    }

    pub fn watch_job(&self, id: &str) -> crate::JobStream {
        let mut state = self.0.lock();
        let Ok(job) = find_job(&state, id) else {
            return crate::JobStream(crate::streams::Watchers::default().subscribe([], true));
        };
        let terminal = job.info.state.terminal();
        let initial = [
            JobEvent::StateChanged {
                state: job.info.state.clone(),
            },
            JobEvent::ProgressChanged {
                progress: job.info.progress.clone(),
            },
        ];
        if terminal {
            crate::JobStream(crate::streams::Watchers::default().subscribe(initial, true))
        } else {
            crate::JobStream(
                state
                    .watchers
                    .entry(id.to_owned())
                    .or_default()
                    .subscribe(initial, false),
            )
        }
    }

    pub async fn job_result(&self, id: &str) -> Result<JobResult> {
        let id = id.to_owned();
        self.0
            .with(move |_, state| {
                let job = find_job(state, &id)?;
                if !job.info.state.terminal() {
                    return Err(Status::new(status::JOB_NOT_FINISHED));
                }
                Ok(match &job.payload {
                    Payload::Import(import) => JobResult::Import {
                        items: import
                            .entries
                            .iter()
                            .map(|entry| ImportItem {
                                relative_path: entry.path.clone(),
                                outcome: match &entry.phase {
                                    Phase::Done(outcome) => outcome.clone(),
                                    _ => ImportOutcome::new(Status::new(status::NOT_PROCESSED)),
                                },
                            })
                            .collect(),
                    },
                    Payload::Embed(embed) => JobResult::Embed {
                        failed_docs: embed.failed().iter().cloned().map(DocId).collect(),
                    },
                    Payload::Download(_) => JobResult::DownloadModel,
                    Payload::Switch(_) => JobResult::SwitchModel,
                })
            })
            .await
    }

    pub async fn dismiss_job(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.0
            .with(move |core, state| {
                let mut job = find_job(state, &id)?.clone();
                if !job.info.state.terminal() {
                    return Err(Status::new(status::JOB_NOT_FINISHED));
                }
                job.dismissed = true;
                store::save_job(&state.db, &job)?;
                state.jobs.insert(id, job);
                core.change([DataChange::Jobs]);
                Ok(())
            })
            .await
    }

    pub async fn cancel_job(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.0
            .with(move |core, state| {
                let mut job = find_job(state, &id)?.clone();
                if matches!(&job.payload, Payload::Switch(switch) if switch.phase == SwitchPhase::Committed) {
                    return Err(Status::new(status::NOT_ALLOWED));
                }
                if !job.info.state.terminal() {
                    job.cancelled = true;
                    let download = switching::prepare_abort(core, state, &job);
                    let tx = state.db.transaction()?;
                    store::save_job(&tx, &job)?;
                    if let Some(download) = &download {
                        store::save_job(&tx, download)?;
                    }
                    tx.commit()?;
                    let lane = job.info.kind.queue();
                    if let Some((active, token)) = state.active.get(&lane) {
                        if *active == id || download.as_ref().is_some_and(|download| *active == download.info.id) {
                            token.cancel();
                        }
                    }
                    if let Some(download) = download {
                        state.jobs.insert(download.info.id.clone(), download);
                    }
                    state.jobs.insert(id, job);
                    kick(core, state, lane);
                }
                Ok(())
            })
            .await
    }

    pub async fn enter_background(&self) -> Result<()> {
        let _transition = self.0.lifecycle.lock().await;
        self.0
            .with(|core, state| {
                state.background = true;
                stop_paused_download(state);
                suspend_ready(core, state, true)
            })
            .await?;
        loop {
            let idle = self.0.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if self.0.lock().active.is_empty() {
                let core = self.0.clone();
                return background(move || {
                    let _idle = core.inference.blocking_lock();
                    core.lock().embedding_chunks = None;
                    core.models.unload();
                    Ok(())
                })
                .await;
            }
            idle.await;
        }
    }

    pub async fn enter_foreground(&self) -> Result<()> {
        let _transition = self.0.lifecycle.lock().await;
        self.0
            .with(|core, state| {
                suspend_ready(core, state, false)?;
                state.background = false;
                if state.streams_suspended.is_cancelled() {
                    state.streams_suspended = CancelToken::new();
                }
                for lane in BackgroundWork::ALL {
                    kick(core, state, lane);
                }
                Ok(())
            })
            .await
    }

    pub async fn run_in_background(&self, work: BackgroundWork) -> Result<BackgroundRunOutcome> {
        let stop = self
            .0
            .with(move |core, state| {
                if state.background_runs.contains_key(&work) {
                    return Err(Status::new(status::JOB_CONFLICT));
                }
                let stop = Arc::new(AtomicBool::new(false));
                state.background_runs.insert(work, stop.clone());
                kick(core, state, work);
                Ok(stop)
            })
            .await?;
        loop {
            let idle = self.0.idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            {
                let mut state = self.0.lock();
                let stopped = stop.load(Ordering::Acquire);
                if !state.workers.contains(&work) || (stopped && !state.active.contains_key(&work))
                {
                    state.background_runs.remove(&work);
                    return Ok(BackgroundRunOutcome {
                        status: Status::new(if stopped {
                            status::PAUSED_BACKGROUND
                        } else {
                            status::OK
                        }),
                    });
                }
            }
            idle.await;
        }
    }

    pub fn stop_background_run(&self) {
        let state = self.0.lock();
        for stop in state.background_runs.values() {
            stop.store(true, Ordering::Release);
        }
        stop_paused_download(&state);
        self.0.idle.notify_waiters();
    }

    pub fn suspend_streams(&self) {
        let mut state = self.0.lock();
        state.streams_suspended.cancel();
        while let Some(id) = state.answers.keys().next().cloned() {
            crate::chats::stop(&self.0, &mut state, &id, status::NETWORK_INTERRUPTED);
        }
    }
}

fn stop_paused_download(state: &State) {
    if let Some((id, cancel)) = state.active.get(&BackgroundWork::Embed) {
        if state.paused(BackgroundWork::Embed)
            && matches!(state.jobs[id].payload, Payload::Download(_))
        {
            cancel.cancel();
        }
    }
}

fn find_job<'a>(state: &'a State, id: &str) -> Result<&'a Job> {
    state
        .jobs
        .get(id)
        .filter(|job| !job.expired(now_ms()))
        .ok_or_else(|| Status::new(status::NOT_FOUND))
}

fn suspend_ready(core: &Arc<Shared>, state: &mut State, suspend: bool) -> Result<()> {
    let mut changed = Vec::new();
    let tx = state.db.transaction()?;
    for (id, job) in &state.jobs {
        if state.active.values().any(|(active, _)| active == id) || job.info.state.terminal() {
            continue;
        }
        let next = if suspend {
            JobState::new(status::PAUSED_BACKGROUND)
        } else if job.info.state.status.code == status::PAUSED_BACKGROUND {
            JobState::new(status::QUEUED)
        } else {
            continue;
        };
        if next != job.info.state {
            let mut job = job.clone();
            job.info.state = next;
            store::save_job(&tx, &job)?;
            changed.push((id.clone(), job));
        }
    }
    tx.commit()?;
    for (id, job) in changed {
        if let Some(watcher) = state.watchers.get(&id) {
            watcher.send(JobEvent::StateChanged {
                state: job.info.state.clone(),
            });
        }
        state.jobs.insert(id, job);
        core.change([DataChange::Jobs]);
    }
    Ok(())
}

impl DocumentService {
    pub async fn import_files(
        &self,
        files: Vec<Box<dyn FileSource>>,
        group_id: &str,
    ) -> Result<String> {
        if files.is_empty() {
            return Err(Status::new(status::INVALID_ARGUMENT));
        }
        let live = LiveSources {
            files: files.into_iter().map(OpenFile).enumerate().collect(),
            ..LiveSources::default()
        };
        submit(&self.0, live, group_id).await
    }

    pub async fn import_folder(
        &self,
        folder: Box<dyn FolderSource>,
        group_id: &str,
    ) -> Result<String> {
        submit(
            &self.0,
            LiveSources {
                folder: Some(OpenFolder(folder, false)),
                ..LiveSources::default()
            },
            group_id,
        )
        .await
    }
}

async fn submit(core: &Arc<Shared>, live: LiveSources, group: &str) -> Result<String> {
    let group = group.to_owned();
    let core = core.clone();
    background(move || {
        let _permissions = core
            .permission_writes
            .lock()
            .expect("source permission mutex");
        let id = {
            let state = core.lock();
            store::group(&state.db, &group)?;
            store::next_id(&state.db, "import")?
        };
        let entries: Vec<_> = live
            .files
            .values()
            .map(|file| Entry {
                path: file.0.name(),
                token: file.0.persistent_token(),
                phase: Phase::Pending,
            })
            .collect();
        let folder = live.folder.as_ref().map(|folder| Folder {
            name: folder.0.name(),
            token: folder.0.persistent_token(),
            listed: false,
        });
        let mut state = core.lock();
        let total = entries.len() as i64;
        let job = Job::new(
            id.clone(),
            JobKind::Import { group_id: group },
            Payload::Import(ImportJob { entries, folder }),
            JobProgress {
                done: 0,
                total,
                unit: ProgressUnit::Files,
                eta_seconds: None,
            },
            state.background,
        );
        if let Err(error) = store::save_job(&state.db, &job) {
            drop(state);
            drop(live);
            let tokens: std::collections::BTreeSet<_> = job
                .import()
                .entries
                .iter()
                .filter_map(|entry| entry.token.as_deref())
                .chain(
                    job.import()
                        .folder
                        .iter()
                        .filter_map(|folder| folder.token.as_deref()),
                )
                .collect();
            for token in tokens {
                release(&core, &id, token);
            }
            return Err(error);
        }
        state.jobs.insert(id.clone(), job);
        state.live.insert(id.clone(), live);
        core.change([DataChange::Jobs]);
        kick(&core, &mut state, BackgroundWork::Import);
        Ok(id)
    })
    .await
}

fn preempting(core: &Shared, state: &State, job: &Job) -> bool {
    matches!(&job.payload, Payload::Switch(switch) if switch.phase == SwitchPhase::Recompute)
        && job.info.state.status.code == status::RUNNING
        && switching::pending_old_work(core, state)
        && !state.paused(BackgroundWork::Embed)
}

fn runnable(core: &Shared, job: &Job, state: &State, lane: BackgroundWork) -> bool {
    if job.info.kind.queue() != lane || job.info.state.terminal() {
        return false;
    }
    if let Payload::Switch(switch) = &job.payload {
        match switch.phase {
            SwitchPhase::Abort(_) => return true,
            SwitchPhase::Committed => return !state.paused(lane) && switch.can_run(core, state),
            SwitchPhase::Recompute
                if !job.cancelled
                    && !embedding::dependency_failed(job, &state.jobs)
                    && switching::pending_old_work(core, state) =>
            {
                return preempting(core, state, job)
            }
            SwitchPhase::Recompute => {}
            SwitchPhase::Done => unreachable!("finished switch is terminal"),
        }
    }
    job.cancelled
        || embedding::dependency_failed(job, &state.jobs)
        || (!state.paused(lane) && embedding::ready(job, &state.jobs))
}

pub(crate) fn kick(core: &Arc<Shared>, state: &mut State, lane: BackgroundWork) {
    if state.workers.contains(&lane)
        || !state
            .jobs
            .values()
            .any(|job| runnable(core, job, state, lane))
    {
        return;
    }
    state.workers.insert(lane);
    let weak = Arc::downgrade(core);
    core.runtime.spawn(async move {
        while let Some(core) = weak.upgrade() {
            let operation = core
                .capacity
                .clone()
                .acquire_owned()
                .await
                .expect("domain capacity stays open");
            // Yield even a previously queued worker permit to a waiting search.
            if !core.waiting_searches.is_closed() {
                drop(operation);
                core.waiting_searches.closed().await;
                continue;
            }
            let keep_running = background(move || {
                let _operation = operation;
                Ok(run_one(&core, lane))
            })
            .await
            .expect("worker returns a scheduling decision");
            if !keep_running {
                break;
            }
        }
    });
}

fn run_one(core: &Arc<Shared>, lane: BackgroundWork) -> bool {
    let (mut job, mut live, cancel, started) = {
        let mut state = core.lock();
        let Some((id, job)) = state
            .jobs
            .iter()
            .filter(|(_, job)| runnable(core, job, &state, lane))
            .min_by_key(|(id, job)| {
                (
                    !preempting(core, &state, job),
                    id.rsplit_once('-').expect("monotonic job ID").1,
                )
            })
        else {
            state.workers.remove(&lane);
            core.idle.notify_waiters();
            return false;
        };
        let (id, mut job) = (id.clone(), job.clone());
        let cancel = CancelToken::new();
        let mut started = Ok(());
        if job.cancelled {
            cancel.cancel();
        } else if job.info.state.status.code != status::RUNNING
            && !embedding::dependency_failed(&job, &state.jobs)
        {
            job.info.state = JobState::new(status::RUNNING);
            if let Payload::Embed(embed) = &mut job.payload {
                embed.started = true;
            }
            started = store::save_job(&state.db, &job);
            if started.is_ok() {
                state.jobs.insert(id.clone(), job.clone());
                if let Some(watcher) = state.watchers.get(&id) {
                    watcher.send(JobEvent::StateChanged {
                        state: job.info.state.clone(),
                    });
                }
                core.change([DataChange::Jobs]);
                if matches!(job.payload, Payload::Download(_)) {
                    core.change([DataChange::EmbeddingModels]);
                }
            }
        }
        state.active.insert(lane, (id.clone(), cancel.clone()));
        (
            job,
            state.live.remove(&id).unwrap_or_default(),
            cancel,
            started,
        )
    };

    let id = job.info.id.clone();
    let progress_before = job.info.progress.clone();
    if lane == BackgroundWork::Embed {
        let result = started.and_then(|()| match &job.payload {
            Payload::Embed(_) => {
                if embedding::step(core, &mut job, &cancel)? {
                    job.finish(status::OK);
                }
                Ok(())
            }
            Payload::Switch(_) => switching::step(core, &mut job, &cancel),
            Payload::Download(_) => models::download_step(core, &mut job, &cancel),
            Payload::Import(_) => unreachable!("embedding lane handles model jobs"),
        });
        finish_model_step(core, job, result, &progress_before);
        core.lock().active.remove(&lane);
        core.idle.notify_waiters();
        return true;
    }
    let result = started.and_then(|()| import_step(core, &mut job, &mut live, &cancel));
    let (previous_state, checkpoint) = {
        let mut state = core.lock();
        let previous = &state.jobs[&id];
        let previous_state = previous.info.state.clone();
        job.cancelled |= previous.cancelled;
        if job.cancelled && job.info.state.status.code == status::OK {
            job.info.state = JobState::new(status::CANCELLED);
        }
        if job.info.state.terminal() {
            job.info.finished_at = Some(now_ms());
        } else if state.paused(lane) && !job.cancelled {
            job.info.state = JobState::new(status::PAUSED_BACKGROUND);
        }
        let checkpoint = match &result {
            Err(error) => Err(error.clone()),
            Ok(_) if &job == previous => Ok(()),
            Ok(_) => store::save_job(&state.db, &job),
        };
        if checkpoint.is_ok() && &job != previous {
            state.jobs.insert(id.clone(), job.clone());
        }
        (previous_state, checkpoint)
    };

    if let Err(error) = checkpoint.and_then(|()| cleanup_finished_stage(core, &id, &result)) {
        fail_job(core, job, live, error);
    } else {
        let terminal = job.info.state.terminal();
        let live = if terminal {
            drop(live);
            None
        } else {
            Some(live)
        };
        let mut state = core.lock();
        if let Some(live) = live.filter(|live| {
            !live.files.is_empty() || live.folder.is_some() || live.folder_unavailable
        }) {
            state.live.insert(id.clone(), live);
        }
        if let Ok(Some((_, item))) = result {
            if let Some(watcher) = state.watchers.get(&id) {
                watcher.send(JobEvent::ImportItemDone { item });
            }
        }
        if progress_before != job.info.progress {
            progress_event(&mut state, &job.info);
        }
        if previous_state != job.info.state {
            if let Some(watcher) = state.watchers.get(&id) {
                watcher.send(JobEvent::StateChanged {
                    state: job.info.state.clone(),
                });
            }
            core.change([DataChange::Jobs]);
        }
        if terminal {
            state.last_progress.remove(&id);
            if let Some(watcher) = state.watchers.remove(&id) {
                watcher.close();
            }
        }
    }
    core.lock().active.remove(&lane);
    core.idle.notify_waiters();
    true
}

fn progress_event(state: &mut State, info: &JobInfo) {
    if state
        .last_progress
        .get(&info.id)
        .is_none_or(|last| last.elapsed() >= Duration::from_millis(250))
    {
        state.last_progress.insert(info.id.clone(), Instant::now());
        if let Some(watcher) = state.watchers.get(&info.id) {
            watcher.send(JobEvent::ProgressChanged {
                progress: info.progress.clone(),
            });
        }
    }
}

pub(crate) fn transfer_progress(core: &Arc<Shared>, info: &JobInfo) {
    let mut state = core.lock();
    let job = state.jobs.get_mut(&info.id).expect("active download");
    if job.info.progress != info.progress {
        job.info.progress = info.progress.clone();
        progress_event(&mut state, info);
    }
}

fn finish_model_step(
    core: &Arc<Shared>,
    mut job: Job,
    result: Result<()>,
    progress_before: &JobProgress,
) {
    let id = job.info.id.clone();
    let mut state = core.lock();
    let previous = &state.jobs[&id];
    let previous_state = previous.info.state.clone();
    job.cancelled |= previous.cancelled;
    let paused = state.paused(BackgroundWork::Embed);
    let download = matches!(job.payload, Payload::Download(_));
    let failed = match &job.payload {
        Payload::Switch(switch) if switch.phase != SwitchPhase::Recompute => {
            result.err().map(|error| error.code)
        }
        _ => match result {
            Ok(()) if job.info.state.status.code == status::OK => None,
            _ if job.cancelled => Some(status::CANCELLED),
            Err(error) if !(paused && error.code == status::CANCELLED) => Some(error.code),
            _ => None,
        },
    };
    if paused && failed.is_none() && !job.info.state.terminal() {
        job.info.state = JobState::new(status::PAUSED_BACKGROUND);
    }
    let updated = (|| -> Result<()> {
        let tx = state.db.transaction()?;
        if matches!(job.payload, Payload::Switch(_)) {
            switching::checkpoint(&mut job, failed);
        } else if let Some(code) = failed {
            if !download {
                embedding::fail(&tx, &mut job, code)?;
            }
            job.finish(code);
        }
        store::save_job(&tx, &job)?;
        tx.commit()?;
        Ok(())
    })();
    if let Err(error) = updated {
        // Keep the durable switch intent exclusive until a later open can finish cleanup.
        if matches!(job.payload, Payload::Switch(_)) {
            job = state.jobs[&id].clone();
            switching::checkpoint(&mut job, failed.or(Some(error.code)));
        }
        job.finish(error.code);
    }
    if progress_before != &job.info.progress {
        progress_event(&mut state, &job.info);
    }
    if job.info.state != previous_state {
        if let Some(watcher) = state.watchers.get(&id) {
            watcher.send(JobEvent::StateChanged {
                state: job.info.state.clone(),
            });
        }
        core.change([DataChange::Jobs]);
        if download {
            core.change([DataChange::EmbeddingModels]);
        }
    }
    if job.info.state.terminal() {
        if !download {
            state.embedding_chunks = None;
            core.change([DataChange::Documents, DataChange::Libraries]);
        }
        state.last_progress.remove(&id);
        if let Some(watcher) = state.watchers.remove(&id) {
            watcher.close();
        }
    }
    state.jobs.insert(id, job);
}

fn cleanup_finished_stage(
    core: &Shared,
    job: &str,
    result: &Result<Option<(usize, ImportItem)>>,
) -> Result<()> {
    if let Ok(Some((index, _))) = result {
        remove_file(&stage_path(core, job, *index))?;
    }
    Ok(())
}

fn fail_job(core: &Arc<Shared>, mut job: Job, live: LiveSources, error: Status) {
    drop(live);
    let mut tokens = std::collections::BTreeSet::new();
    for entry in &mut job.import_mut().entries {
        tokens.extend(entry.token.take());
    }
    tokens.extend(
        job.import_mut()
            .folder
            .as_mut()
            .and_then(|folder| folder.token.take()),
    );
    {
        let _permissions = core
            .permission_writes
            .lock()
            .expect("source permission mutex");
        for token in tokens {
            release(core, &job.info.id, &token);
        }
    }
    job.info.state = JobState { status: error };
    job.info.finished_at = Some(now_ms());
    let cleanup = job
        .import()
        .entries
        .iter()
        .enumerate()
        .filter(|(_, entry)| !matches!(entry.phase, Phase::Done(_)))
        .try_for_each(|(index, entry)| {
            if let Phase::Staged(staged) = &entry.phase {
                discard_unpublished(core, staged)?;
            }
            remove_file(&stage_path(core, &job.info.id, index))
        });
    let mut state = core.lock();
    job.cancelled |= state.jobs[&job.info.id].cancelled;
    if let Err(error) = cleanup.and_then(|()| store::save_job(&state.db, &job)) {
        // Preserve the last durable checkpoint if cleanup or storage still fails.
        job.info.state = JobState { status: error };
    }
    if let Some(watcher) = state.watchers.remove(&job.info.id) {
        watcher.send(JobEvent::StateChanged {
            state: job.info.state.clone(),
        });
        watcher.close();
    }
    state.last_progress.remove(&job.info.id);
    state.jobs.insert(job.info.id.clone(), job);
    core.change([DataChange::Jobs]);
}

pub(crate) fn reap_staging(dir: &Path, jobs: &BTreeMap<String, Job>) -> Result<()> {
    let mut keep = std::collections::BTreeSet::new();
    for job in jobs
        .values()
        .filter(|job| !job.info.state.terminal() && matches!(job.payload, Payload::Import(_)))
    {
        for (index, entry) in job.import().entries.iter().enumerate() {
            if matches!(entry.phase, Phase::Staged(_)) {
                keep.insert(stage_name(&job.info.id, index));
            }
        }
    }
    for file in fs::read_dir(dir.join("staging")).map_err(disk_error)? {
        let file = file.map_err(disk_error)?;
        let name = file.file_name();
        if let Some(name) = name
            .to_str()
            .filter(|name| name.starts_with("import-") && name.ends_with(".part"))
        {
            if !keep.contains(name) {
                remove_file(&file.path())?;
            }
        }
    }
    Ok(())
}

fn import_step(
    core: &Arc<Shared>,
    job: &mut Job,
    live: &mut LiveSources,
    cancel: &CancelToken,
) -> Result<Option<(usize, ImportItem)>> {
    let id = job.info.id.clone();
    if let Some(index) = job
        .import()
        .entries
        .iter()
        .position(|entry| entry.token.is_some() && !matches!(entry.phase, Phase::Pending))
    {
        let token = job.import_mut().entries[index]
            .token
            .take()
            .expect("entry has a release checkpoint");
        release_if_last(core, job, &token);
        return Ok(None);
    }

    if job.cancelled {
        if let Some(folder) = job
            .import_mut()
            .folder
            .as_mut()
            .filter(|folder| !folder.listed)
        {
            folder.listed = true;
            let path = folder.name.clone();
            job.info.progress.total = 1;
            job.import_mut().entries.push(Entry {
                path,
                token: None,
                phase: Phase::Pending,
            });
        }
        if let Some(index) = job
            .import()
            .entries
            .iter()
            .position(|entry| !matches!(entry.phase, Phase::Done(_)))
        {
            drop(live.files.remove(&index));
            if let Phase::Staged(staged) = &job.import().entries[index].phase {
                discard_unpublished(core, staged)?;
            }
            return Ok(Some(record(
                job,
                index,
                ImportOutcome::new(Status::new(status::NOT_PROCESSED)),
            )));
        }
        close_folder(core, job, live);
        job.info.state = JobState::new(status::CANCELLED);
        return Ok(None);
    }

    if let Some(folder) = &mut job.import_mut().folder {
        if !folder.listed {
            let listing = folder_source(core, folder, live).and_then(|source| match source {
                Some(source) => match source.0.list_entries() {
                    Ok(entries) => Ok(Some(entries)),
                    Err(AdapterError {
                        code: status::NOT_FOUND | status::FILE_PERMISSION_DENIED,
                    }) if source.1 => Ok(None),
                    Err(error) => Err(error),
                },
                None => Ok(None),
            });
            folder.listed = true;
            match listing {
                Ok(Some(entries)) => {
                    job.import_mut().entries = entries
                        .into_iter()
                        .map(|entry| Entry {
                            path: entry.relative_path,
                            token: None,
                            phase: Phase::Pending,
                        })
                        .collect();
                    job.info.progress.total = job.import().entries.len() as i64;
                }
                Ok(None) => {
                    let path = folder.name.clone();
                    job.import_mut().entries.push(Entry {
                        path,
                        token: None,
                        phase: Phase::Pending,
                    });
                    job.info.progress.total = 1;
                    return Ok(Some(record(
                        job,
                        0,
                        ImportOutcome::new(Status::new(status::SOURCE_GONE)),
                    )));
                }
                Err(error) => {
                    close_folder(core, job, live);
                    return Err(error.into());
                }
            }
            return Ok(None);
        }
    }

    if let Some(index) = job
        .import()
        .entries
        .iter()
        .position(|entry| matches!(entry.phase, Phase::Pending))
    {
        let path = stage_path(core, &id, index);
        let source = file_source(core, job, live, index);
        let copied = match source {
            Ok(Some((mut source, reopened))) => copy(&mut source, &path, reopened, cancel),
            Ok(None) => Ok(None),
            Err(error) => Err(error.into()),
        };
        match copied {
            Ok(Some((digest, size))) => {
                let doc_id = store::next_id(&core.lock().db, "doc")?;
                job.import_mut().entries[index].phase = Phase::Staged(Staged {
                    digest,
                    size,
                    doc_id,
                });
                return Ok(None);
            }
            result => {
                let outcome = match result {
                    Ok(None) => ImportOutcome::new(Status::new(status::SOURCE_GONE)),
                    Err(error) => ImportOutcome::new(error),
                    Ok(Some(_)) => unreachable!("completed copy handled above"),
                };
                return Ok(Some(record(job, index, outcome)));
            }
        }
    }

    close_folder(core, job, live);
    if let Some(index) = job
        .import()
        .entries
        .iter()
        .position(|entry| matches!(entry.phase, Phase::Staged(_)))
    {
        let Phase::Staged(staged) = &job.import().entries[index].phase else {
            unreachable!("selected staged file")
        };
        let path = stage_path(core, &id, index);
        let staged = staged.clone();
        let name = job.import().entries[index].path.clone();
        let item = match publish(core, job, index, &staged, &path, &name, cancel) {
            Ok(item) => item,
            Err(error) => {
                discard_unpublished(core, &staged)?;
                record(job, index, ImportOutcome::new(error))
            }
        };
        return Ok(Some(item));
    }
    job.info.state = JobState::new(status::OK);
    Ok(None)
}

fn record(job: &mut Job, index: usize, outcome: ImportOutcome) -> (usize, ImportItem) {
    job.info.progress.done += 1;
    let entry = &mut job.import_mut().entries[index];
    entry.phase = Phase::Done(outcome.clone());
    (
        index,
        ImportItem {
            relative_path: entry.path.clone(),
            outcome,
        },
    )
}

// The caller serializes permission acquisition and release using permission_writes.
fn release(core: &Shared, own: &str, token: &str) {
    let retained = core.lock().jobs.iter().any(|(id, job)| {
        id != own
            && !job.info.state.terminal()
            && matches!(job.payload, Payload::Import(_))
            && has_token(job, token)
    });
    if !retained {
        core.resolver.release(token);
    }
}

fn has_token(job: &Job, token: &str) -> bool {
    job.import()
        .entries
        .iter()
        .any(|entry| entry.token.as_deref() == Some(token))
        || job
            .import()
            .folder
            .as_ref()
            .and_then(|folder| folder.token.as_deref())
            == Some(token)
}

fn release_if_last(core: &Shared, job: &Job, token: &str) {
    if !has_token(job, token) {
        let _permissions = core
            .permission_writes
            .lock()
            .expect("source permission mutex");
        release(core, &job.info.id, token);
    }
}

fn close_folder(core: &Shared, job: &mut Job, live: &mut LiveSources) {
    drop(live.folder.take());
    live.folder_unavailable = false;
    if let Some(token) = job
        .import_mut()
        .folder
        .as_mut()
        .and_then(|folder| folder.token.take())
    {
        release_if_last(core, job, &token);
    }
}

fn folder_source<'a>(
    core: &Shared,
    folder: &Folder,
    live: &'a mut LiveSources,
) -> std::result::Result<Option<&'a mut OpenFolder>, AdapterError> {
    if live.folder.is_none() && !live.folder_unavailable {
        if let Some(token) = folder.token.as_deref() {
            live.folder = resolve(core.resolver.resolve_folder(token))?
                .map(|folder| OpenFolder(folder, true));
        }
        live.folder_unavailable = live.folder.is_none();
    }
    Ok(live.folder.as_mut())
}

fn file_source(
    core: &Shared,
    job: &Job,
    live: &mut LiveSources,
    index: usize,
) -> std::result::Result<Option<(OpenFile, bool)>, AdapterError> {
    let entry = &job.import().entries[index];
    if let Some(folder) = &job.import().folder {
        let mut components = Path::new(&entry.path).components().peekable();
        if components.peek().is_none()
            || components.any(|component| !matches!(component, Component::Normal(_)))
        {
            return Err(AdapterError {
                code: status::INTERNAL,
            });
        }
        return match folder_source(core, folder, live)? {
            Some(folder) if folder.1 => {
                Ok(resolve(folder.0.open_file(&entry.path))?.map(|file| (OpenFile(file), true)))
            }
            Some(folder) => Ok(Some((OpenFile(folder.0.open_file(&entry.path)?), false))),
            None => Ok(None),
        };
    }
    if let Some(file) = live.files.remove(&index) {
        return Ok(Some((file, false)));
    }
    match entry.token.as_deref() {
        Some(token) => {
            Ok(resolve(core.resolver.resolve_file(token))?.map(|file| (OpenFile(file), true)))
        }
        None => Ok(None),
    }
}

fn resolve<T>(
    result: std::result::Result<T, AdapterError>,
) -> std::result::Result<Option<T>, AdapterError> {
    match result {
        Ok(source) => Ok(Some(source)),
        Err(AdapterError {
            code: status::NOT_FOUND | status::FILE_PERMISSION_DENIED,
        }) => Ok(None),
        Err(error) => Err(error),
    }
}

fn stage_path(core: &Shared, id: &str, entry: usize) -> PathBuf {
    core.data_dir.join("staging").join(stage_name(id, entry))
}

fn stage_name(id: &str, entry: usize) -> String {
    format!("{id}-{entry}.part")
}

fn copy(
    source: &mut OpenFile,
    path: &Path,
    reopened: bool,
    cancel: &CancelToken,
) -> Result<Option<([u8; 32], i64)>> {
    const READ_SIZE: i32 = 64 * 1024;
    let mut file = File::create(path).map_err(disk_error)?;
    let mut head = Vec::<u8>::with_capacity(5);
    let mut digest = Sha256::new();
    let mut size = 0_i64;
    loop {
        check_cancel(cancel)?;
        let bytes = match source.0.read(READ_SIZE) {
            Ok(bytes) => bytes,
            Err(AdapterError {
                code: status::NOT_FOUND | status::FILE_PERMISSION_DENIED,
            }) if reopened && size == 0 => return Ok(None),
            Err(error) => return Err(error.into()),
        };
        if bytes.len() > READ_SIZE as usize {
            return Err(Status::new(status::FILE_UNREADABLE));
        }
        if bytes.is_empty() {
            break;
        }
        head.extend(bytes.iter().take(5 - head.len()));
        digest.update(&bytes);
        file.write_all(&bytes).map_err(disk_error)?;
        size += bytes.len() as i64;
    }
    if head != b"%PDF-" {
        return Err(Status::new(status::NOT_PDF));
    }
    file.sync_all().map_err(disk_error)?;
    Ok(Some((digest.finalize().into(), size)))
}

pub(crate) fn check_cancel(cancel: &CancelToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(PortError::Cancelled.into());
    }
    Ok(())
}

fn publish(
    core: &Arc<Shared>,
    job: &mut Job,
    entry: usize,
    staged: &Staged,
    path: &Path,
    name: &str,
    cancel: &CancelToken,
) -> Result<(usize, ImportItem)> {
    let id = DocId(staged.doc_id.clone());
    check_cancel(cancel)?;
    if let Some(existing) = store::document_by_digest(&core.lock().db, &staged.digest)? {
        let outcome = if existing.id == id {
            ImportOutcome {
                doc_id: Some(id),
                ..ImportOutcome::new(Status::new(status::OK))
            }
        } else {
            ImportOutcome {
                existing_doc_id: Some(existing.id),
                existing_name: Some(existing.name),
                ..ImportOutcome::new(Status::new(status::ALREADY_EXISTS))
            }
        };
        return Ok(record(job, entry, outcome));
    }
    let source = PrivateCopy {
        file: Mutex::new(File::open(path).map_err(disk_error)?),
        size: staged.size as u64,
    };
    let pdf = core.pdf.open(Arc::new(source))?;
    let page_count =
        i32::try_from(pdf.page_count()).map_err(|_| Status::new(status::PDF_CORRUPTED))?;
    let mut pages: Vec<PageGeometry> = Vec::new();
    let mut chunks = Vec::new();
    let mut offset = 0;
    for page in 0..pdf.page_count() {
        check_cancel(cancel)?;
        pages.push(pdf.page_geometry(page)?);
        let text = pdf.extract_page(page, cancel)?;
        chunks.extend(split_page(&id, staged.digest, page, offset, &text));
        offset += text.chars.len() as u64;
    }
    if chunks.is_empty() {
        return Err(Status::new(status::PDF_NO_TEXT));
    }
    let _publishing = core
        .document_writes
        .lock()
        .expect("document publication mutex");
    check_cancel(cancel)?;
    match fs::hard_link(path, core.pdf_path(&id)) {
        Ok(()) => {}
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {}
        Err(error) => return Err(disk_error(error)),
    }
    core.index.put_chunks(&id, &chunks)?;
    let mut state = core.lock();
    check_cancel(cancel)?;
    job.cancelled |= state.jobs[&job.info.id].cancelled;
    let JobKind::Import { group_id } = &job.info.kind else {
        unreachable!("ingest handles import jobs")
    };
    let group_id = match store::group(&state.db, group_id) {
        Ok(group) => group.id,
        // The group may have been removed after the user queued this import.
        Err(error) if error.code == status::NOT_FOUND => store::DEFAULT_GROUP.to_owned(),
        Err(error) => return Err(error),
    };
    let name = name.rsplit('/').next().expect("file name segment");
    let name = name
        .as_bytes()
        .rsplitn(2, |&byte| byte == b'.')
        .next()
        .filter(|suffix| suffix.eq_ignore_ascii_case(b"pdf") && name.len() > 4)
        .map_or(name, |_| &name[..name.len() - 4]);
    let document = Document {
        id: id.clone(),
        name: name.to_owned(),
        group_id,
        page_count,
        file_size: staged.size,
        imported_at: now_ms(),
        embedding: EmbeddingState::not_started(),
        library_count: 0,
    };
    let tx = state.db.transaction()?;
    store::insert_document(
        &tx,
        &document,
        &staged.digest,
        (core.pdf.extractor_version(), core.index.format_version()),
        i32::try_from(chunks.len()).map_err(|_| Status::new(status::PDF_CORRUPTED))?,
        &pages,
    )?;
    let mut committed = job.clone();
    let item = record(
        &mut committed,
        entry,
        ImportOutcome {
            doc_id: Some(id),
            ..ImportOutcome::new(Status::new(status::OK))
        },
    );
    store::save_job(&tx, &committed)?;
    tx.commit()?;
    state
        .jobs
        .insert(committed.info.id.clone(), committed.clone());
    *job = committed;
    core.change([DataChange::Documents, DataChange::Groups]);
    Ok(item)
}

fn discard_unpublished(core: &Shared, staged: &Staged) -> Result<()> {
    let id = DocId(staged.doc_id.clone());
    let path = core.pdf_path(&id);
    if path.try_exists().map_err(disk_error)? {
        core.index.delete_document(&id)?;
        remove_file(&path)?;
    }
    Ok(())
}

struct PrivateCopy {
    file: Mutex<File>,
    size: u64,
}

impl ByteSource for PrivateCopy {
    fn size(&self) -> mk_ports::Result<u64> {
        Ok(self.size)
    }
    fn read_at(&self, offset: u64, buffer: &mut [u8]) -> mk_ports::Result<usize> {
        if offset >= self.size {
            return Ok(0);
        }
        let mut file = self.file.lock().expect("private PDF reader mutex");
        file.seek(SeekFrom::Start(offset))
            .map_err(|error| PortError::Io(error.kind()))?;
        file.read(buffer)
            .map_err(|error| PortError::Io(error.kind()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn staged_pdf_source_passes_the_random_access_contract() {
        mk_ports::conformance::byte_source_suite(|bytes| {
            let mut file = tempfile::tempfile().map_err(|error| PortError::Io(error.kind()))?;
            file.write_all(bytes)
                .map_err(|error| PortError::Io(error.kind()))?;
            Ok(Box::new(PrivateCopy {
                file: Mutex::new(file),
                size: bytes.len() as u64,
            }))
        })
        .unwrap();
    }
}
