//! Fake 版 core 的内存状态、夹具和任务队列（api-v0.md §14）

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

use crate::adapters::{BackgroundScheduler, SecretStore, SourceResolver};
use crate::error::{CoreError, CoreResult, ErrorCode, ErrorInfo};
use crate::fixtures::{self, ScenarioFixture};
use crate::persist;
use crate::services::{ImportCheckpoint, LiveImport};
use crate::types::*;

/// 每个文档在 Fake 里固定的分块数（向量化进度的单位）
pub const CHUNKS_PER_DOC: i32 = 8;
pub const DEFAULT_GROUP_ID: &str = "group-default";

pub fn runtime() -> &'static tokio::runtime::Runtime {
    static RT: OnceLock<tokio::runtime::Runtime> = OnceLock::new();
    RT.get_or_init(|| {
        tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .thread_name("mk-fake")
            .enable_time()
            .build()
            .expect("tokio runtime")
    })
}

pub fn now_ms() -> i64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .expect("system clock must not precede Unix epoch")
        .as_millis() as i64
}

// ───────────────────────── 记录类型 ─────────────────────────

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct GroupRec {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct DocRec {
    pub id: String,
    pub name: String,
    pub group_id: String,
    pub page_count: i32,
    pub file_size: i64,
    pub imported_at: i64,
    pub emb: EmbeddingState,
    pub sha: String,
    pub path: String,
    pub pool_offset: usize,
    /// 模型切换时已经用新模型重算过
    pub switched: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct LibRec {
    pub id: String,
    pub name: String,
    pub members: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ChatRec {
    pub id: String,
    pub title: String,
    pub library_id: Option<String>,
    pub library_name: String,
    pub model: ModelRef,
    pub turns: Vec<Turn>,
    pub created_at: i64,
    pub updated_at: i64,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct SearchRec {
    pub id: String,
    pub query: String,
    pub library_name: String,
    pub hits: Vec<Option<Hit>>,
    pub created_at: i64,
}

// 快照复制共享实时订阅表。取消观察只需要这个内存锁，独立于快照写盘。
type JobSubscribers = Arc<Mutex<Vec<UnboundedSender<JobEvent>>>>;

pub(super) struct JobSubscription {
    subscribers: JobSubscribers,
    sender: tokio::sync::mpsc::WeakUnboundedSender<JobEvent>,
}

impl JobSubscription {
    pub(super) fn detach(&self) {
        let mut subscribers = self
            .subscribers
            .lock()
            .expect("job subscribers mutex must not be poisoned");
        if let Some(sender) = self.sender.upgrade() {
            subscribers.retain(|sub| !sub.same_channel(&sender));
        }
    }
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct JobRec {
    pub info: JobInfo,
    pub result: Option<JobResult>,
    pub(crate) import: Option<ImportCheckpoint>,
    #[serde(skip)]
    pub(crate) live_import: Option<LiveImport>,
    #[serde(skip)]
    subs: JobSubscribers,
    pub embed_queue: VecDeque<String>,
    pub cur_chunk: i32,
    pub dismissed: bool,
    #[serde(skip)]
    pub last_progress_event: Option<Instant>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct ProviderRec {
    pub id: String,
    pub kind: ProviderKind,
    pub name: String,
    pub api_format: ApiFormat,
    pub base_url: String,
    #[serde(skip)]
    pub has_key: bool,
    pub models: Vec<ChatModel>,
    pub created_at: i64,
}

#[derive(Clone)]
pub struct ModelRec {
    pub id: &'static str,
    pub name: &'static str,
    pub dimensions: i32,
    pub size: i64,
    pub languages: &'static [String],
    pub is_default: bool,
    pub download: DownloadState,
}

#[derive(Default)]
pub struct ActiveCtl {
    pub stop: AtomicBool,
    pub interrupt: AtomicBool,
}

#[derive(Clone)]
pub struct ActiveTurn {
    pub ctl: Arc<ActiveCtl>,
    pub turn_id: String,
    pub question: String,
    pub text: String,
    pub subs: Vec<UnboundedSender<AnswerEvent>>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub struct State {
    pub counter: u64,
    #[serde(skip)]
    pub speed: f32,
    pub groups: Vec<GroupRec>,
    pub docs: Vec<DocRec>,
    pub libs: Vec<LibRec>,
    pub chats: Vec<ChatRec>,
    pub searches: Vec<SearchRec>,
    pub jobs: Vec<JobRec>,
    pub providers: Vec<ProviderRec>,
    pub default_model: Option<ModelRef>,
    pub privacy_ack: bool,
    #[serde(with = "persist::model_downloads")]
    pub models: Vec<ModelRec>,
    pub current_model: String,
    #[serde(skip)]
    pub model_loaded: bool,
    #[serde(skip)]
    pub background: bool,
    #[serde(skip)]
    pub worker_running: bool,
    #[serde(skip)]
    pub(crate) model_finished: Option<tokio::sync::watch::Receiver<bool>>,
    #[serde(skip)]
    pub active: HashMap<String, ActiveTurn>,
    #[serde(skip)]
    pub dirty: BTreeSet<DataChange>,
    #[serde(skip)]
    pub import_worker_running: bool,
    #[serde(skip)]
    pub import_in_flight: bool,
    #[serde(skip)]
    job_events: Vec<(usize, JobEvent)>,
}

pub(crate) fn catalog() -> Vec<ModelRec> {
    fixtures::get()
        .embedding_models
        .iter()
        .map(|model| ModelRec {
            id: &model.id,
            name: &model.name,
            dimensions: model.dimensions,
            size: model.download_size,
            languages: &model.languages,
            is_default: model.is_default,
            download: DownloadState::NotDownloaded,
        })
        .collect()
}

fn builtin_providers(seeded: bool) -> Vec<ProviderRec> {
    fixtures::get()
        .providers
        .iter()
        .map(|provider| ProviderRec {
            id: provider.id.clone(),
            kind: ProviderKind::Builtin {
                vendor: provider.vendor.clone(),
            },
            name: provider.name.clone(),
            api_format: provider.api_format,
            base_url: provider.base_url.clone(),
            has_key: seeded && provider.configured_in_seeded_scenarios,
            models: provider.models.clone(),
            created_at: 0,
        })
        .collect()
}

impl State {
    pub fn new(scenario: &str, speed: f32) -> State {
        let fixtures = fixtures::get();
        let models = catalog();
        let current_model = models
            .iter()
            .find(|model| model.is_default)
            .expect("embedding fixture must define a default model")
            .id
            .to_owned();
        let mut st = State {
            counter: 1000,
            speed,
            groups: vec![GroupRec {
                id: DEFAULT_GROUP_ID.into(),
                name: "未分组".into(),
                is_default: true,
            }],
            docs: vec![],
            libs: vec![],
            chats: vec![],
            searches: vec![],
            jobs: vec![],
            providers: builtin_providers(scenario != "empty"),
            default_model: None,
            privacy_ack: false,
            models,
            current_model,
            model_loaded: false,
            // open_core 之后恢复的任务处于 Paused { Background }，直到 App 调用 enter_foreground（§2）
            background: true,
            worker_running: false,
            model_finished: None,
            active: HashMap::new(),
            dirty: BTreeSet::new(),
            import_worker_running: false,
            import_in_flight: false,
            job_events: vec![],
        };
        match scenario {
            "empty" => {}
            "large" => st.fill_default(&fixtures.scenarios.large),
            _ => st.fill_default(&fixtures.scenarios.default),
        }
        st
    }

    fn restore(&mut self, speed: f32) {
        self.speed = speed;
        self.background = true;
        for job in &mut self.jobs {
            if !job.info.state.is_finished() {
                job.info.state = JobState::Paused {
                    reason: PauseReason::Background,
                };
            }
        }
        for turn in self.chats.iter_mut().flat_map(|chat| &mut chat.turns) {
            if matches!(turn.status, TurnStatus::InProgress) {
                turn.citation_spans = citation_spans(&turn.answer);
                turn.status = TurnStatus::Failed {
                    error: ErrorInfo::new(ErrorCode::NetworkInterrupted, "重启时恢复未结束的回答"),
                };
            }
        }
    }

    pub fn new_id(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}-{}", self.counter)
    }

    fn fill_default(&mut self, scenario: &ScenarioFixture) {
        let fixtures = fixtures::get();
        let seeds = &fixtures.scenarios;
        let now = now_ms();
        self.privacy_ack = true;
        self.models
            .iter_mut()
            .find(|model| model.id == self.current_model)
            .expect("default embedding model must exist in fixture catalog")
            .download = DownloadState::Downloaded;
        let model = &seeds.default_chat_model;
        self.default_model = Some(model.clone());
        for (i, name) in seeds.seeded_groups.iter().enumerate() {
            self.groups.push(GroupRec {
                id: format!("group-{}", i + 1),
                name: name.clone(),
                is_default: false,
            });
        }

        let queued_start = scenario.embedded_document_count;
        let queued_end = queued_start + scenario.queued_document_count;
        let doc_names = &fixtures.document_names;
        for i in 0..scenario.document_count {
            let name = if scenario.number_document_names {
                format!(
                    "{} {}",
                    doc_names[i % doc_names.len()],
                    i / doc_names.len() + 1
                )
            } else {
                doc_names[i].clone()
            };
            let emb = if i < queued_start {
                EmbeddingState::Embedded
            } else if i < queued_end {
                EmbeddingState::Queued
            } else {
                EmbeddingState::NotEmbedded
            };
            self.docs.push(DocRec {
                id: format!("doc-{i}"),
                name,
                group_id: self.groups[i % self.groups.len()].id.clone(),
                page_count: 10,
                file_size: 1_200_000 + (i as i64) * 37_000,
                imported_at: now - (i as i64) * 3_600_000,
                emb,
                sha: format!("fake-sha-{i}"),
                path: "samples/sample.pdf".into(),
                pool_offset: i,
                switched: false,
            });
        }
        let ids = |r: std::ops::Range<usize>| r.map(|i| format!("doc-{i}")).collect::<Vec<_>>();
        for (i, lib) in seeds.seeded_libraries.iter().enumerate() {
            self.libs.push(LibRec {
                id: format!("lib-{}", i + 1),
                name: lib.name.clone(),
                members: ids(lib.document_start..lib.document_end),
                created_at: now - lib.created_age_ms,
                updated_at: now - lib.updated_age_ms,
            });
        }
        let first_extra = self.libs.len() + 1;
        for i in first_extra..first_extra + scenario.extra_library_count {
            self.libs.push(LibRec {
                id: format!("lib-{i}"),
                name: format!("向量库 {i}"),
                members: ids((i * 7)..(i * 7 + 20)),
                created_at: now - i as i64 * 1000,
                updated_at: now - i as i64 * 1000,
            });
        }
        if scenario.queued_document_count > 0 {
            // 夹具里的排队文档对应恢复后已暂停的向量化任务。
            let id = self.new_id("job");
            let total = scenario.queued_document_count as i64 * i64::from(CHUNKS_PER_DOC);
            self.jobs.push(JobRec {
                info: JobInfo {
                    id,
                    kind: JobKind::Embed,
                    state: JobState::Paused {
                        reason: PauseReason::Background,
                    },
                    progress: JobProgress {
                        done: 0,
                        total,
                        unit: ProgressUnit::Chunks,
                        eta_seconds: None,
                    },
                    created_at: now - 120_000,
                    finished_at: None,
                },
                result: None,
                import: None,
                live_import: None,
                subs: JobSubscribers::default(),
                embed_queue: ids(queued_start..queued_end).into(),
                cur_chunk: 0,
                dismissed: false,
                last_progress_event: None,
            });
        }

        let paper_library = &self.libs[0];
        let paper_fixture = &seeds.seeded_libraries[0];
        let question = &fixtures::answers().seeded_question;
        for i in 0..scenario.history_count {
            let t = now - (i as i64) * 1_800_000;
            let doc_index = paper_fixture.document_start + i % paper_library.members.len();
            let doc = &self.docs[doc_index];
            if i % scenario.chat_every == 0 {
                let turn = fixture_turn(doc, question, model, t);
                self.chats.push(ChatRec {
                    id: format!("chat-{i}"),
                    title: question.clone(),
                    library_id: Some(paper_library.id.clone()),
                    library_name: paper_library.name.clone(),
                    model: model.clone(),
                    turns: vec![turn],
                    created_at: t - 60_000,
                    updated_at: t,
                });
            } else {
                let hit = make_hit(doc, 0, "检索", MatchKind::Lexical, 1.0);
                self.searches.push(SearchRec {
                    id: format!("search-{i}"),
                    query: "检索".into(),
                    library_name: paper_library.name.clone(),
                    hits: vec![Some(hit)],
                    created_at: t,
                });
            }
        }
    }

    // ───── 查询辅助 ─────

    pub fn doc_idx(&self, id: &str) -> Option<usize> {
        self.docs.iter().position(|d| d.id == id)
    }
    pub fn lib_idx(&self, id: &str) -> Option<usize> {
        self.libs.iter().position(|l| l.id == id)
    }
    pub fn job_idx(&self, id: &str) -> Option<usize> {
        self.jobs.iter().position(|j| j.info.id == id)
    }

    pub fn document(&self, d: &DocRec) -> Document {
        Document {
            id: d.id.clone(),
            name: d.name.clone(),
            group_id: d.group_id.clone(),
            page_count: d.page_count,
            file_size: d.file_size,
            imported_at: d.imported_at,
            embedding: d.emb.clone(),
            library_count: self
                .libs
                .iter()
                .filter(|l| l.members.contains(&d.id))
                .count() as i32,
        }
    }

    pub fn library_summary(&self, l: &LibRec) -> LibrarySummary {
        let states: Vec<&EmbeddingState> = l
            .members
            .iter()
            .map(|m| {
                self.doc_idx(m)
                    .expect("library members must reference existing documents")
            })
            .map(|i| &self.docs[i].emb)
            .collect();
        let total = states.len() as i32;
        let embedded = states
            .iter()
            .filter(|s| matches!(s, EmbeddingState::Embedded))
            .count() as i32;
        let busy = states
            .iter()
            .any(|s| matches!(s, EmbeddingState::Queued | EmbeddingState::Embedding { .. }));
        let failed = states
            .iter()
            .filter(|s| matches!(s, EmbeddingState::Failed { .. }))
            .count() as i32;
        let status = if total == 0 {
            LibraryStatus::Empty
        } else if busy {
            LibraryStatus::Embedding {
                done_docs: embedded,
                total_docs: total,
            }
        } else if failed > 0 {
            LibraryStatus::PartiallyFailed {
                failed_docs: failed,
            }
        } else {
            LibraryStatus::Ready
        };
        LibrarySummary {
            id: l.id.clone(),
            name: l.name.clone(),
            member_count: total,
            status,
            created_at: l.created_at,
            updated_at: l.updated_at,
        }
    }

    pub fn chat_summary(&self, c: &ChatRec) -> ChatSummary {
        ChatSummary {
            id: c.id.clone(),
            title: c.title.clone(),
            library_id: c.library_id.clone(),
            library_name: c.library_name.clone(),
            model: c.model.clone(),
            read_only: c.library_id.is_none(),
            turn_count: c.turns.len() as i32,
            created_at: c.created_at,
            updated_at: c.updated_at,
        }
    }

    pub fn search_summary(&self, s: &SearchRec) -> SearchSummary {
        SearchSummary {
            id: s.id.clone(),
            query: s.query.clone(),
            library_name: s.library_name.clone(),
            hit_count: s.hits.iter().flatten().count() as i32,
            created_at: s.created_at,
        }
    }

    pub fn provider(&self, p: &ProviderRec) -> Provider {
        Provider {
            id: p.id.clone(),
            kind: p.kind.clone(),
            name: p.name.clone(),
            api_format: p.api_format,
            base_url: p.base_url.clone(),
            has_api_key: p.has_key,
            models: p.models.clone(),
        }
    }

    pub fn model_info(&self, m: &ModelRec) -> EmbeddingModelInfo {
        EmbeddingModelInfo {
            id: m.id.into(),
            name: m.name.into(),
            dimensions: m.dimensions,
            download_size: m.size,
            languages: m.languages.to_vec(),
            is_default: m.is_default,
            is_current: m.id == self.current_model,
            download: m.download.clone(),
        }
    }

    pub fn current_downloaded(&self) -> bool {
        let model = self
            .models
            .iter()
            .find(|m| m.id == self.current_model)
            .expect("current model must exist in catalog");
        matches!(model.download, DownloadState::Downloaded)
    }

    // ───── 检索 ─────

    /// 在向量库成员里做关键词 + 语义检索（夹具）
    pub fn search_hits(
        &self,
        lib: &LibRec,
        query: &str,
        limit: usize,
    ) -> (Vec<Hit>, SearchCoverage) {
        let semantic_ok = self.current_downloaded();
        let mut hits: Vec<Hit> = vec![];
        let mut semantic_docs = 0;
        for did in &lib.members {
            let i = self
                .doc_idx(did)
                .expect("library members must reference existing documents");
            let d = &self.docs[i];
            let semantic = semantic_ok && matches!(d.emb, EmbeddingState::Embedded);
            if semantic {
                semantic_docs += 1;
            }
            let mut semantic_taken = false;
            for k in 0..3 {
                let passage = fixtures::passage(d.pool_offset, k);
                let lexical = !highlight_ranges(&passage.text, query).is_empty();
                match (lexical, semantic) {
                    (true, true) => hits.push(make_hit(
                        d,
                        k,
                        query,
                        MatchKind::Both,
                        1.0 - 0.02 * k as f32,
                    )),
                    (true, false) => hits.push(make_hit(
                        d,
                        k,
                        query,
                        MatchKind::Lexical,
                        0.9 - 0.02 * k as f32,
                    )),
                    (false, true) if !semantic_taken => {
                        semantic_taken = true;
                        hits.push(make_hit(
                            d,
                            k,
                            query,
                            MatchKind::Semantic,
                            0.5 - 0.01 * k as f32,
                        ));
                    }
                    _ => {}
                }
            }
        }
        hits.sort_by(|a, b| {
            b.score
                .partial_cmp(&a.score)
                .expect("fake search scores must be finite")
        });
        hits.truncate(limit);
        let total = lib.members.len() as i32;
        (
            hits,
            SearchCoverage {
                total_docs: total,
                semantic_docs,
            },
        )
    }

    // ───── 任务 ─────

    fn job_state_for_new(&self) -> JobState {
        if self.background {
            JobState::Paused {
                reason: PauseReason::Background,
            }
        } else {
            JobState::Queued
        }
    }

    pub fn add_job(&mut self, kind: JobKind, total: i64, unit: ProgressUnit) -> String {
        let id = self.new_id("job");
        let state = self.job_state_for_new();
        self.jobs.push(JobRec {
            info: JobInfo {
                id: id.clone(),
                kind,
                state,
                progress: JobProgress {
                    done: 0,
                    total,
                    unit,
                    eta_seconds: None,
                },
                created_at: now_ms(),
                finished_at: None,
            },
            result: None,
            import: None,
            live_import: None,
            subs: JobSubscribers::default(),
            embed_queue: VecDeque::new(),
            cur_chunk: 0,
            dismissed: false,
            last_progress_event: None,
        });
        self.dirty.insert(DataChange::Jobs);
        id
    }

    pub fn set_job_state(&mut self, idx: usize, state: JobState) {
        let j = &mut self.jobs[idx];
        if j.info.state == state {
            return;
        }
        if state.is_finished() && j.info.finished_at.is_none() {
            j.info.finished_at = Some(now_ms());
        }
        j.info.state = state.clone();
        self.send_job_event(idx, JobEvent::StateChanged { state });
        self.dirty.insert(DataChange::Jobs);
    }

    pub fn set_progress(&mut self, idx: usize, done: i64, total: i64) {
        let min_gap = Duration::from_millis(250).div_f32(self.speed);
        let j = &mut self.jobs[idx];
        j.info.progress.done = done;
        j.info.progress.total = total;
        let left = (total - done).max(0) as f32;
        j.info.progress.eta_seconds = if done > 0 {
            Some((left * 0.2 / self.speed).ceil() as i32)
        } else {
            None
        };
        // 尚未发过进度时立即发送；之后按时间间隔合并。
        let due = j
            .last_progress_event
            .map(|t| t.elapsed() >= min_gap)
            .unwrap_or(true)
            || done >= total;
        if due {
            j.last_progress_event = Some(Instant::now());
            let progress = j.info.progress.clone();
            self.send_job_event(idx, JobEvent::ProgressChanged { progress });
        }
    }

    pub fn send_job_event(&mut self, idx: usize, ev: JobEvent) {
        self.job_events.push((idx, ev));
    }

    pub(crate) fn dispatch_job_events(&mut self) {
        for (idx, event) in std::mem::take(&mut self.job_events) {
            let mut subscribers = self.jobs[idx]
                .subs
                .lock()
                .expect("job subscribers mutex must not be poisoned");
            // 接收方可随时释放观察流，任务继续推进（§1.4）。
            subscribers.retain(|subscriber| subscriber.send(event.clone()).is_ok());
            if matches!(&event, JobEvent::StateChanged { state } if state.is_finished()) {
                subscribers.clear();
            }
        }
    }

    pub(super) fn watch_job(
        &mut self,
        idx: usize,
    ) -> (
        tokio::sync::mpsc::UnboundedReceiver<JobEvent>,
        Option<JobSubscription>,
    ) {
        let (tx, rx) = unbounded_channel();
        let j = &mut self.jobs[idx];
        tx.send(JobEvent::StateChanged {
            state: j.info.state.clone(),
        })
        .expect("new job receiver is still alive");
        tx.send(JobEvent::ProgressChanged {
            progress: j.info.progress.clone(),
        })
        .expect("new job receiver is still alive");
        let subscription = (!j.info.state.is_finished()).then(|| {
            let sender = tx.downgrade();
            j.subs
                .lock()
                .expect("job subscribers mutex must not be poisoned")
                .push(tx);
            JobSubscription {
                subscribers: j.subs.clone(),
                sender,
            }
        });
        (rx, subscription)
    }

    /// 需要时创建当前模型之外的下载任务；已下载返回 None
    pub fn ensure_download(&mut self, model_id: &str) -> Option<String> {
        let mi = self
            .models
            .iter()
            .position(|m| m.id == model_id)
            .expect("download model must exist in catalog");
        let size = self.models[mi].size;
        if matches!(self.models[mi].download, DownloadState::Downloaded) {
            return None;
        }
        if let Some(j) = self.jobs.iter().find(|j| {
            !j.info.state.is_finished()
                && matches!(&j.info.kind, JobKind::DownloadModel { model_id: m } if m == model_id)
        }) {
            return Some(j.info.id.clone());
        }
        let id = self.add_job(
            JobKind::DownloadModel {
                model_id: model_id.into(),
            },
            size,
            ProgressUnit::Bytes,
        );
        self.models[mi].download = DownloadState::Downloading {
            done_bytes: 0,
            total_bytes: size,
        };
        self.dirty.insert(DataChange::EmbeddingModels);
        Some(id)
    }

    /// 把需要当前模型向量的文档放进向量化任务；返回 (下载任务, 向量化任务)
    pub fn request_embed(
        &mut self,
        doc_ids: &[String],
        errors_scenario: bool,
    ) -> (Option<String>, Option<String>) {
        let need: Vec<String> = doc_ids
            .iter()
            .filter(|id| {
                let i = self
                    .doc_idx(id)
                    .expect("embedding input documents must exist");
                matches!(
                    self.docs[i].emb,
                    EmbeddingState::NotEmbedded | EmbeddingState::Failed { .. }
                )
            })
            .cloned()
            .collect();
        if need.is_empty() {
            return (None, None);
        }
        let cur = self.current_model.clone();
        if errors_scenario
            && self.current_downloaded()
            && need.iter().any(|id| {
                self.first_embedding_error(id, crate::fake_errors::download)
                    .is_some()
            })
        {
            let model = self
                .models
                .iter_mut()
                .find(|m| m.id == cur)
                .expect("current model must exist in catalog");
            model.download = DownloadState::NotDownloaded;
            self.model_loaded = false;
        }
        let download = self.ensure_download(&cur);
        for id in &need {
            let i = self
                .doc_idx(id)
                .expect("queued embedding documents must exist");
            self.docs[i].emb = EmbeddingState::Queued;
        }
        let add = need.len() as i64 * CHUNKS_PER_DOC as i64;
        // 已有还没开始的向量化任务时并入（§10.3）
        let existing = self.jobs.iter().position(|j| {
            matches!(j.info.kind, JobKind::Embed)
                && !j.info.state.is_finished()
                && j.info.state != JobState::Running
                && j.cur_chunk == 0
        });
        let job_id = match existing {
            Some(ji) => {
                self.jobs[ji].embed_queue.extend(need);
                let (d, t) = (
                    self.jobs[ji].info.progress.done,
                    self.jobs[ji].info.progress.total + add,
                );
                self.set_progress(ji, d, t);
                self.jobs[ji].info.id.clone()
            }
            None => {
                let id = self.add_job(JobKind::Embed, add, ProgressUnit::Chunks);
                let ji = self.job_idx(&id).expect("new embedding job must exist");
                self.jobs[ji].embed_queue.extend(need);
                id
            }
        };
        self.dirty
            .extend([DataChange::Documents, DataChange::Libraries]);
        (download, Some(job_id))
    }

    /// 向量化队列执行一步，返回下一步前的等待时间；没有可做的任务时返回 None 并结束工作线程
    pub fn model_step(&mut self, errors_scenario: bool) -> Option<(usize, Duration)> {
        let is_model_job = |k: &JobKind| !matches!(k, JobKind::Import { .. });
        if self.background {
            for i in 0..self.jobs.len() {
                if is_model_job(&self.jobs[i].info.kind)
                    && matches!(
                        self.jobs[i].info.state,
                        JobState::Queued | JobState::Running
                    )
                {
                    self.set_job_state(
                        i,
                        JobState::Paused {
                            reason: PauseReason::Background,
                        },
                    );
                }
            }
            self.worker_running = false;
            return None;
        }
        // 优先级：下载 > 向量化 > 切换模型（Embed 优先于 SwitchModel，§10.3）
        let rank = |k: &JobKind| match k {
            JobKind::DownloadModel { .. } => 0,
            JobKind::Embed => 1,
            JobKind::SwitchModel { .. } => 2,
            JobKind::Import { .. } => 9,
        };
        let pick = self
            .jobs
            .iter()
            .enumerate()
            .filter(|(_, j)| is_model_job(&j.info.kind))
            .filter(|(_, j)| {
                matches!(
                    j.info.state,
                    JobState::Queued
                        | JobState::Running
                        | JobState::Paused {
                            reason: PauseReason::Preempted
                        }
                )
            })
            .min_by_key(|(i, j)| (rank(&j.info.kind), *i))
            .map(|(i, _)| i);
        let Some(ji) = pick else {
            self.worker_running = false;
            return None;
        };
        // 让位：被选中的不是切换任务时，正在跑的切换任务暂停
        if !matches!(self.jobs[ji].info.kind, JobKind::SwitchModel { .. }) {
            for i in 0..self.jobs.len() {
                if matches!(self.jobs[i].info.kind, JobKind::SwitchModel { .. })
                    && self.jobs[i].info.state == JobState::Running
                {
                    self.set_job_state(
                        i,
                        JobState::Paused {
                            reason: PauseReason::Preempted,
                        },
                    );
                }
            }
        }
        self.set_job_state(ji, JobState::Running);
        let kind = self.jobs[ji].info.kind.clone();
        match kind {
            JobKind::DownloadModel { model_id } => {
                self.step_download(ji, &model_id, errors_scenario)
            }
            JobKind::Embed => self.step_embed(ji, errors_scenario),
            JobKind::SwitchModel { to } => self.step_switch(ji, &to),
            JobKind::Import { .. } => unreachable!("model worker never selects import jobs"),
        }
        Some((ji, Duration::from_millis(200).div_f32(self.speed)))
    }

    fn first_embedding_error(
        &self,
        id: &str,
        scenario_error: fn(&str) -> Option<ErrorCode>,
    ) -> Option<ErrorCode> {
        let doc = &self.docs[self.doc_idx(id).expect("embedding document must exist")];
        let code = scenario_error(&doc.name)?;
        // Latch the simulated failure through the saved job result so a retry can recover.
        let failed_before = self.jobs.iter().any(|job| {
            matches!(&job.result, Some(JobResult::Embed { failed_docs }) if failed_docs.contains(&doc.id))
        });
        (!failed_before).then_some(code)
    }

    pub fn fail_model_job(&mut self, ji: usize, error: ErrorInfo) {
        let result = match self.jobs[ji].info.kind.clone() {
            JobKind::DownloadModel { model_id } => {
                let model = self
                    .models
                    .iter_mut()
                    .find(|m| m.id == model_id)
                    .expect("download job model must exist in catalog");
                model.download = DownloadState::NotDownloaded;
                self.dirty.insert(DataChange::EmbeddingModels);
                for i in 0..self.jobs.len() {
                    let dependency = !self.jobs[i].info.state.is_finished()
                        && match &self.jobs[i].info.kind {
                            JobKind::Embed => model_id == self.current_model,
                            JobKind::SwitchModel { to } => to == &model_id,
                            _ => false,
                        };
                    if dependency {
                        self.fail_model_job(
                            i,
                            ErrorInfo::new(ErrorCode::ModelDownloadFailed, "依赖的模型未能下载"),
                        );
                    }
                }
                JobResult::DownloadModel
            }
            JobKind::Embed => {
                let failed_docs: Vec<_> = self.jobs[ji].embed_queue.drain(..).collect();
                for id in &failed_docs {
                    let index = self.doc_idx(id).expect("embedding document must exist");
                    self.docs[index].emb = EmbeddingState::Failed {
                        error: error.clone(),
                    };
                }
                self.dirty
                    .extend([DataChange::Documents, DataChange::Libraries]);
                JobResult::Embed { failed_docs }
            }
            JobKind::SwitchModel { .. } => {
                for doc in &mut self.docs {
                    doc.switched = false;
                }
                self.dirty.insert(DataChange::EmbeddingModels);
                JobResult::SwitchModel
            }
            JobKind::Import { .. } => unreachable!("import jobs use a separate worker"),
        };
        self.jobs[ji].result = Some(result);
        self.set_job_state(ji, JobState::Failed { error });
    }

    fn step_download(&mut self, ji: usize, model_id: &str, errors_scenario: bool) {
        let total = self.jobs[ji].info.progress.total;
        let done = (self.jobs[ji].info.progress.done + (total / 20).max(1)).min(total);
        self.set_progress(ji, done, total);
        if errors_scenario && done == total && model_id == self.current_model {
            let error = self
                .jobs
                .iter()
                .filter(|job| {
                    matches!(job.info.kind, JobKind::Embed) && !job.info.state.is_finished()
                })
                .flat_map(|job| &job.embed_queue)
                .find_map(|id| self.first_embedding_error(id, crate::fake_errors::download));
            if let Some(code) = error {
                self.fail_model_job(ji, ErrorInfo::new(code, "Fake 模拟模型下载失败"));
                return;
            }
        }
        let model = self
            .models
            .iter_mut()
            .find(|m| m.id == model_id)
            .expect("download job model must exist in catalog");
        model.download = if done >= total {
            DownloadState::Downloaded
        } else {
            DownloadState::Downloading {
                done_bytes: done,
                total_bytes: total,
            }
        };
        self.dirty.insert(DataChange::EmbeddingModels);
        if done >= total {
            self.jobs[ji].result = Some(JobResult::DownloadModel);
            self.set_job_state(ji, JobState::Completed);
        }
    }

    fn step_embed(&mut self, ji: usize, errors_scenario: bool) {
        // 移除成员或删除文档可以清空排队任务，空队列正常结束。
        let Some(doc_id) = self.jobs[ji].embed_queue.front().cloned() else {
            self.jobs[ji].result = Some(JobResult::Embed {
                failed_docs: vec![],
            });
            self.set_job_state(ji, JobState::Completed);
            return;
        };
        if errors_scenario {
            if let Some(code) = self.first_embedding_error(&doc_id, crate::fake_errors::embedding) {
                self.fail_model_job(ji, ErrorInfo::new(code, "Fake 模拟向量化失败"));
                return;
            }
        }
        let di = self
            .doc_idx(&doc_id)
            .expect("embedding queue must reference existing documents");
        self.jobs[ji].cur_chunk += 1;
        let cur = self.jobs[ji].cur_chunk;
        let (d, t) = (
            self.jobs[ji].info.progress.done + 1,
            self.jobs[ji].info.progress.total,
        );
        self.set_progress(ji, d, t);
        if cur >= CHUNKS_PER_DOC {
            self.docs[di].emb = EmbeddingState::Embedded;
            self.jobs[ji].embed_queue.pop_front();
            self.jobs[ji].cur_chunk = 0;
        } else {
            self.docs[di].emb = EmbeddingState::Embedding {
                done_chunks: cur,
                total_chunks: CHUNKS_PER_DOC,
            };
        }
        self.dirty
            .extend([DataChange::Documents, DataChange::Libraries]);
        if self.jobs[ji].embed_queue.is_empty() {
            self.jobs[ji].result = Some(JobResult::Embed {
                failed_docs: vec![],
            });
            self.set_job_state(ji, JobState::Completed);
        }
    }

    fn step_switch(&mut self, ji: usize, to: &str) {
        let embedded = self
            .docs
            .iter()
            .filter(|d| matches!(d.emb, EmbeddingState::Embedded))
            .count() as i64;
        let total = embedded * CHUNKS_PER_DOC as i64;
        match self
            .docs
            .iter()
            .position(|d| matches!(d.emb, EmbeddingState::Embedded) && !d.switched)
        {
            Some(di) => {
                self.jobs[ji].cur_chunk += 1;
                if self.jobs[ji].cur_chunk >= CHUNKS_PER_DOC {
                    self.docs[di].switched = true;
                    self.jobs[ji].cur_chunk = 0;
                }
                let done = self.docs.iter().filter(|d| d.switched).count() as i64
                    * CHUNKS_PER_DOC as i64
                    + self.jobs[ji].cur_chunk as i64;
                self.set_progress(ji, done, total);
            }
            None => {
                // 原子切换：当前模型换成新模型，旧向量清理
                self.current_model = to.to_string();
                self.model_loaded = false;
                for d in self.docs.iter_mut() {
                    d.switched = false;
                }
                self.set_progress(ji, total, total);
                self.jobs[ji].result = Some(JobResult::SwitchModel);
                self.set_job_state(ji, JobState::Completed);
                self.dirty.extend([
                    DataChange::EmbeddingModels,
                    DataChange::Documents,
                    DataChange::Libraries,
                ]);
            }
        }
    }
}

// ───────────────────────── 检索夹具辅助 ─────────────────────────

/// 关键词在文本里的位置，按 UTF-16 码元计数，左闭右开；忽略 ASCII 大小写
pub fn highlight_ranges(text: &str, query: &str) -> Vec<CharRange> {
    let q: Vec<char> = query
        .trim()
        .chars()
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if q.is_empty() {
        return vec![];
    }
    let chars: Vec<char> = text.chars().map(|c| c.to_ascii_lowercase()).collect();
    let mut utf16_pos = Vec::with_capacity(chars.len() + 1);
    let mut p = 0;
    for c in text.chars() {
        utf16_pos.push(p);
        p += c.len_utf16() as i32;
    }
    utf16_pos.push(p);
    let mut out = vec![];
    let mut i = 0;
    while i + q.len() <= chars.len() {
        if chars[i..i + q.len()] == q[..] {
            out.push(CharRange {
                start: utf16_pos[i],
                end: utf16_pos[i + q.len()],
            });
            i += q.len();
        } else {
            i += 1;
        }
    }
    out
}

pub fn make_hit(doc: &DocRec, k: usize, query: &str, kind: MatchKind, score: f32) -> Hit {
    let passage = fixtures::passage(doc.pool_offset, k);
    Hit {
        doc_id: doc.id.clone(),
        doc_name: doc.name.clone(),
        snippet: passage.text.clone(),
        highlights: if matches!(kind, MatchKind::Semantic) {
            vec![]
        } else {
            highlight_ranges(&passage.text, query)
        },
        location: passage.location.clone(),
        score,
        matched_by: kind,
    }
}

/// 扫描回答里的 [n] 标记，返回位置（UTF-16）
pub fn citation_spans(answer: &str) -> Vec<CitationSpan> {
    let chars: Vec<char> = answer.chars().collect();
    let mut pos = Vec::with_capacity(chars.len() + 1);
    let mut p = 0;
    for c in &chars {
        pos.push(p);
        p += c.len_utf16() as i32;
    }
    pos.push(p);
    let mut out = vec![];
    let mut i = 0;
    while i < chars.len() {
        if chars[i] == '[' {
            let mut j = i + 1;
            while j < chars.len() && chars[j].is_ascii_digit() {
                j += 1;
            }
            if j > i + 1 && j < chars.len() && chars[j] == ']' {
                // 超出索引类型的模型引用无法匹配片段，保留为普通文字（§7.2）。
                if let Ok(n) = chars[i + 1..j].iter().collect::<String>().parse::<i32>() {
                    out.push(CitationSpan {
                        range: CharRange {
                            start: pos[i],
                            end: pos[j + 1],
                        },
                        index: n,
                    });
                }
                i = j + 1;
                continue;
            }
        }
        i += 1;
    }
    out
}

fn fixture_turn(doc: &DocRec, question: &str, model: &ModelRef, t: i64) -> Turn {
    let hit = make_hit(doc, 2, "混合检索", MatchKind::Both, 1.0);
    let answer = fixtures::answers().seeded_answer.clone();
    Turn {
        id: format!("turn-{}-{t}", doc.id),
        question: question.into(),
        citation_spans: citation_spans(&answer),
        answer,
        citations: vec![Citation {
            index: 1,
            source: Some(hit),
        }],
        model: model.clone(),
        status: TurnStatus::Complete,
        created_at: t,
    }
}

// ───────────────────────── 共享句柄 ─────────────────────────

struct ChangeBus {
    subs: Vec<UnboundedSender<DataChange>>,
    pending: BTreeSet<DataChange>,
    flush_scheduled: bool,
}

pub struct Shared {
    st: Mutex<State>,
    bus: Arc<Mutex<ChangeBus>>,
    pub(crate) persist: bool,
    pub(crate) import_idle: tokio::sync::Notify,
    pub(crate) model_wake: Arc<tokio::sync::Notify>,
    pub data_dir: PathBuf,
    pub secrets: Arc<dyn SecretStore>,
    pub scheduler: Arc<dyn BackgroundScheduler>,
    pub resolver: Arc<dyn SourceResolver>,
    pub speed: f32,
    pub errors_scenario: bool,
    pub locked_dir: String,
}

impl Shared {
    pub fn new(
        data_dir: PathBuf,
        fake: &FakeOptions,
        secrets: Arc<dyn SecretStore>,
        scheduler: Arc<dyn BackgroundScheduler>,
        resolver: Arc<dyn SourceResolver>,
        locked_dir: String,
    ) -> CoreResult<Arc<Shared>> {
        let saved = if fake.persist {
            persist::load(&data_dir)?
        } else {
            None
        };
        let state = match saved {
            Some(mut state) => {
                state.restore(fake.speed);
                state
            }
            None => State::new(&fake.scenario, fake.speed),
        };
        Ok(Arc::new(Shared {
            st: Mutex::new(state),
            bus: Arc::new(Mutex::new(ChangeBus {
                subs: vec![],
                pending: BTreeSet::new(),
                flush_scheduled: false,
            })),
            persist: fake.persist,
            import_idle: tokio::sync::Notify::new(),
            model_wake: Arc::new(tokio::sync::Notify::new()),
            data_dir,
            secrets,
            scheduler,
            resolver,
            speed: fake.speed,
            errors_scenario: fake.scenario == "errors",
            locked_dir,
        }))
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.st
            .lock()
            .expect("fake core state mutex must not be poisoned")
    }

    pub fn checkpoint(&self, state: &State) -> CoreResult<()> {
        if self.persist {
            persist::save(&self.data_dir, state)?;
        }
        Ok(())
    }

    /// 在锁内提交状态和快照，释放锁后发出数据变化通知。
    pub fn with<R>(self: &Arc<Self>, f: impl FnOnce(&mut State) -> CoreResult<R>) -> CoreResult<R> {
        let (r, dirty, retired) = {
            let mut st = self.lock();
            let (r, retired) = if self.persist {
                let mut pending = st.clone();
                let r = f(&mut pending).and_then(|value| {
                    self.checkpoint(&pending)?;
                    std::mem::swap(&mut *st, &mut pending);
                    Ok(value)
                });
                (r, Some(pending))
            } else {
                (f(&mut st), None)
            };
            st.dispatch_job_events();
            (r, std::mem::take(&mut st.dirty), retired)
        };
        // 最后一个实时来源的引用释放时可能调用平台适配器。
        drop(retired);
        for c in dirty {
            self.notify(c);
        }
        r
    }

    /// 同一类变化在 100 毫秒内合并为一次通知（§1.5）
    pub fn notify(self: &Arc<Self>, c: DataChange) {
        let schedule = {
            let mut bus = self
                .bus
                .lock()
                .expect("change bus mutex must not be poisoned");
            bus.pending.insert(c);
            !std::mem::replace(&mut bus.flush_scheduled, true)
        };
        if schedule {
            let bus = self.bus.clone();
            runtime().spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let mut bus = bus.lock().expect("change bus mutex must not be poisoned");
                bus.flush_scheduled = false;
                let pending = std::mem::take(&mut bus.pending);
                // 释放变化流只结束这个订阅，不影响其他接收方（§1.4）。
                bus.subs
                    .retain(|s| pending.iter().all(|c| s.send(*c).is_ok()));
            });
        }
    }

    pub fn subscribe_changes(&self) -> tokio::sync::mpsc::UnboundedReceiver<DataChange> {
        let (tx, rx) = unbounded_channel();
        self.bus
            .lock()
            .expect("change bus mutex must not be poisoned")
            .subs
            .push(tx);
        rx
    }

    pub fn ensure_worker(self: &Arc<Self>) {
        let finished = {
            let mut st = self.lock();
            if st.background || st.worker_running {
                return;
            }
            let (finished, wait) = tokio::sync::watch::channel(false);
            st.model_finished = Some(wait);
            st.worker_running = true;
            finished
        };
        let weak = Arc::downgrade(self);
        let wake = self.model_wake.clone();
        runtime().spawn(async move {
            while let Some(sh) = weak.upgrade() {
                let mut stepped = None;
                let step = sh.with(|st| {
                    stepped = st.model_step(sh.errors_scenario);
                    Ok(())
                });
                if let Err(CoreError::Failure { info }) = step {
                    sh.fail_model_checkpoint(stepped.map(|(index, _)| index), info);
                    break;
                }
                let Some((_, delay)) = stepped else {
                    break;
                };
                drop(sh);
                // 到达下一步时间或收到后台通知时，重新检查状态。
                match tokio::time::timeout(delay, wake.notified()).await {
                    Ok(()) | Err(_) => {}
                }
            }
            // 先释放本轮 Shared，再通知后台切换结束，避免立即重开时撞上目录锁。
            finished.send_replace(true);
        });
    }

    fn fail_model_checkpoint(self: &Arc<Self>, index: Option<usize>, error: ErrorInfo) {
        let dirty = {
            let mut st = self.lock();
            st.worker_running = false;
            if let Some(index) = index {
                if !st.jobs[index].info.state.is_finished() {
                    st.fail_model_job(index, error);
                    st.dispatch_job_events();
                }
            }
            std::mem::take(&mut st.dirty)
        };
        for change in dirty {
            self.notify(change);
        }
    }

    pub fn tick(&self) -> Duration {
        Duration::from_millis(40).div_f32(self.speed)
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
        let st = self
            .st
            .get_mut()
            .expect("fake core state mutex must not be poisoned");
        let live: Vec<_> = st
            .jobs
            .iter_mut()
            .filter_map(|job| job.live_import.take())
            .collect();
        let tokens: Vec<_> = if self.persist {
            vec![]
        } else {
            st.jobs
                .iter()
                .filter_map(|job| job.import.as_ref())
                .flat_map(ImportCheckpoint::remaining_tokens)
                .collect()
        };
        if !live.is_empty() || !tokens.is_empty() {
            let resolver = self.resolver.clone();
            // Core 可能在 App 主线程上释放，来源的 finish() 仍在阻塞池调用。
            runtime().spawn_blocking(move || {
                drop(live);
                for token in tokens {
                    resolver.release(token);
                }
            });
        }
        crate::release_data_dir(&self.locked_dir);
    }
}

pub fn unique<T: std::hash::Hash + Eq + Clone>(v: Vec<T>) -> Vec<T> {
    let mut seen = HashSet::new();
    v.into_iter().filter(|x| seen.insert(x.clone())).collect()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn citation_spans_ignores_overflowing_indices() {
        let spans = citation_spans("🧠[1][2147483648][2147483647][2]");
        let actual: Vec<_> = spans
            .iter()
            .map(|s| (s.index, s.range.start, s.range.end))
            .collect();
        assert_eq!(actual, vec![(1, 2, 5), (2147483647, 17, 29), (2, 29, 32)]);
    }
}
