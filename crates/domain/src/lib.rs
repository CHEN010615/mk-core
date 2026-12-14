//! Domain composition for documents, vector libraries, models, search, chats, providers, history and jobs.
mod chats;
mod chunking;
mod citations;
mod documents;
mod embedding;
mod history;
mod jobs;
mod libraries;
mod models;
mod providers;
mod rag;
mod search;
mod store;
mod streams;
mod switching;
mod types;

pub use chats::{AnswerStream, ChatService};
pub use chunking::{split_page, CHUNKER_VERSION};
pub use documents::{DocumentService, GroupService};
pub use history::HistoryService;
pub use jobs::JobService;
pub use libraries::VectorLibraryService;
pub use models::{AvailableSpace, EmbeddingConfig, EmbeddingModelService, ModelCatalogEntry};
pub use providers::*;
pub use search::SearchService;
pub use streams::{ChangeStream, JobStream};
pub use types::*;

use jobs::{Job, LiveSources};
use mk_ports::{status, CancelToken, IndexStore, PdfExtractor};
use rusqlite::Connection;
use std::collections::{BTreeMap, BTreeSet};
use std::fs::File;
use std::path::{Path, PathBuf};
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex, MutexGuard, Weak,
};
use std::time::{Duration, Instant};
use streams::Watchers;
use tokio::runtime::Handle;
use tokio::sync::{Notify, Semaphore};

pub struct Config {
    pub data_dir: PathBuf,
    pub max_threads: usize,
    pub embedding: EmbeddingConfig,
    pub chat: ChatConfig,
}

pub struct ChatConfig {
    pub client: Arc<dyn mk_ports::ChatClient>,
    pub secrets: Arc<dyn SecretStore>,
}

#[derive(Clone)]
pub struct Core(Arc<Shared>);

impl Core {
    pub async fn open(
        config: Config,
        pdf: Arc<dyn PdfExtractor>,
        index: Arc<dyn IndexStore>,
        resolver: Arc<dyn SourceResolver>,
    ) -> Result<Self> {
        if config.max_threads == 0 || config.max_threads > Semaphore::MAX_PERMITS {
            return Err(Status::new(status::INVALID_ARGUMENT));
        }
        let runtime = Handle::current();
        background(move || {
            let (directory_lock, mut db) = store::open(&config.data_dir)?;
            documents::resume_deletions(&mut db, &config.data_dir, index.as_ref())?;
            let (models, current_model) =
                models::Models::open(config.embedding, &mut db, &config.data_dir)?;
            providers::cleanup(&db, config.chat.secrets.as_ref())?;
            let jobs = store::load_jobs(&mut db, &config.data_dir, &models, current_model)?;
            jobs::reap_staging(&config.data_dir, &jobs)?;
            Ok(Self(Arc::new(Shared {
                state: Mutex::new(State {
                    db,
                    jobs,
                    current_model,
                    profile_readers: BTreeMap::new(),
                    live: BTreeMap::new(),
                    background: true,
                    workers: BTreeSet::new(),
                    active: BTreeMap::new(),
                    background_runs: BTreeMap::new(),
                    watchers: BTreeMap::new(),
                    answers: BTreeMap::new(),
                    streams_suspended: CancelToken::new(),
                    deleted_sources: Weak::new(),
                    unsaved_statuses: BTreeMap::new(),
                    last_progress: BTreeMap::new(),
                    embedding_chunks: None,
                }),
                data_dir: config.data_dir,
                runtime,
                pdf,
                models,
                chat: config.chat,
                provider_writes: Mutex::new(()),
                index,
                resolver,
                capacity: Arc::new(Semaphore::new(config.max_threads)),
                waiting_searches: tokio::sync::watch::Sender::new(()),
                inference: Arc::default(),
                document_writes: Mutex::new(()),
                permission_writes: Mutex::new(()),
                idle: Notify::new(),
                lifecycle: tokio::sync::Mutex::new(()),
                changes: Watchers::default(),
                pending_changes: Mutex::default(),
                _directory_lock: directory_lock,
            })))
        })
        .await
    }

    pub fn groups(&self) -> GroupService {
        GroupService(self.0.clone())
    }
    pub fn documents(&self) -> DocumentService {
        DocumentService(self.0.clone())
    }
    pub fn vector_libraries(&self) -> VectorLibraryService {
        VectorLibraryService(self.0.clone())
    }
    pub fn search(&self) -> SearchService {
        SearchService(self.0.clone())
    }
    pub fn chats(&self) -> ChatService {
        ChatService(self.0.clone())
    }
    pub fn providers(&self) -> ProviderService {
        ProviderService(self.0.clone())
    }
    pub fn history(&self) -> HistoryService {
        HistoryService(self.0.clone())
    }
    pub fn embedding_models(&self) -> EmbeddingModelService {
        EmbeddingModelService(self.0.clone())
    }
    pub fn jobs(&self) -> JobService {
        JobService(self.0.clone())
    }
    pub fn watch_changes(&self) -> ChangeStream {
        ChangeStream::new(&self.0.changes)
    }
}

pub(crate) async fn background<T: Send + 'static>(
    work: impl FnOnce() -> Result<T> + Send + 'static,
) -> Result<T> {
    tokio::task::spawn_blocking(work)
        .await
        .expect("domain blocking operation panicked")
}

pub(crate) struct Shared {
    state: Mutex<State>,
    data_dir: PathBuf,
    runtime: Handle,
    pdf: Arc<dyn PdfExtractor>,
    models: models::Models,
    chat: ChatConfig,
    provider_writes: Mutex<()>,
    index: Arc<dyn IndexStore>,
    resolver: Arc<dyn SourceResolver>,
    capacity: Arc<Semaphore>,
    waiting_searches: tokio::sync::watch::Sender<()>,
    inference: Arc<tokio::sync::Mutex<()>>,
    document_writes: Mutex<()>,
    permission_writes: Mutex<()>,
    idle: Notify,
    lifecycle: tokio::sync::Mutex<()>,
    changes: Watchers<DataChange>,
    pending_changes: Mutex<BTreeSet<DataChange>>,
    _directory_lock: File,
}

impl Shared {
    fn lock(&self) -> MutexGuard<'_, State> {
        self.state.lock().expect("domain state mutex")
    }

    async fn with<T: Send + 'static>(
        self: &Arc<Self>,
        work: impl FnOnce(&Arc<Self>, &mut State) -> Result<T> + Send + 'static,
    ) -> Result<T> {
        let core = self.clone();
        background(move || {
            let mut state = core.lock();
            work(&core, &mut state)
        })
        .await
    }

    fn change(self: &Arc<Self>, changes: impl IntoIterator<Item = DataChange>) {
        let mut pending = self.pending_changes.lock().expect("change mutex");
        let start_timer = pending.is_empty();
        pending.extend(changes);
        if start_timer {
            let core = Arc::downgrade(self);
            self.runtime.spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                if let Some(core) = core.upgrade() {
                    let mut pending = core.pending_changes.lock().expect("change mutex");
                    for change in std::mem::take(&mut *pending) {
                        core.changes.send(change);
                    }
                }
            });
        }
    }

    fn pdf_path(&self, id: &mk_ports::DocId) -> PathBuf {
        pdf_path(&self.data_dir, id)
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.changes.close();
        let state = self.state.get_mut().expect("domain state mutex");
        for answer in state.answers.values() {
            answer.cancel.cancel();
        }
        for watcher in state.watchers.values() {
            watcher.close();
        }
        if !state.live.is_empty() {
            let live = std::mem::take(&mut state.live);
            self.runtime.spawn_blocking(move || drop(live));
        }
    }
}

pub(crate) fn pdf_path(dir: &Path, id: &mk_ports::DocId) -> PathBuf {
    dir.join("pdf").join(format!("{}.pdf", id.0))
}

pub(crate) struct State {
    db: Connection,
    jobs: BTreeMap<String, Job>,
    current_model: usize,
    profile_readers: BTreeMap<usize, usize>,
    embedding_chunks: Option<(mk_ports::DocId, Arc<Vec<mk_ports::Chunk>>)>,
    live: BTreeMap<String, LiveSources>,
    background: bool,
    workers: BTreeSet<BackgroundWork>,
    active: BTreeMap<BackgroundWork, (String, CancelToken)>,
    background_runs: BTreeMap<BackgroundWork, Arc<AtomicBool>>,
    watchers: BTreeMap<String, Watchers<JobEvent>>,
    answers: BTreeMap<String, chats::Active>,
    streams_suspended: CancelToken,
    deleted_sources: Weak<Mutex<BTreeSet<mk_ports::DocId>>>,
    unsaved_statuses: BTreeMap<String, (String, Status)>,
    last_progress: BTreeMap<String, Instant>,
}

impl State {
    fn paused(&self, lane: BackgroundWork) -> bool {
        self.background
            && self
                .background_runs
                .get(&lane)
                .is_none_or(|stop| stop.load(Ordering::Acquire))
    }
}
