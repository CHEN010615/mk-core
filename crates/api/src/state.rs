//! Fake 版 core 的内存状态、夹具和任务队列（api-v0.md §14）

use std::collections::{BTreeSet, HashMap, HashSet, VecDeque};
use std::path::PathBuf;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex, MutexGuard, OnceLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

use crate::adapters::{BackgroundScheduler, SecretStore, SourceResolver};
use crate::types::*;

/// 每个文档在 Fake 里固定的分块数（向量化进度的单位）
pub const CHUNKS_PER_DOC: i32 = 8;
pub const DEFAULT_GROUP_ID: &str = "group-default";
pub const MODEL_QWEN: &str = "qwen3-embedding-0.6b";
pub const MODEL_E5: &str = "multilingual-e5-small";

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

// ───────────────────────── 夹具 ─────────────────────────

const PASSAGES: &[(&str, i32)] = &[
    (
        "向量检索通过把文本映射为高维向量，再用内积或余弦相似度找出语义相近的片段。",
        3,
    ),
    (
        "全文检索基于倒排索引，适合精确匹配关键词，对专有名词和编号尤其有效。",
        5,
    ),
    (
        "混合检索把关键词结果和语义结果用 RRF 融合，兼顾精确匹配与语义相近。",
        7,
    ),
    (
        "分块不跨页，每个片段只落在一页上，便于在 PDF 中定位并高亮。",
        2,
    ),
    (
        "Embedding 模型把句子编码为固定维度的向量，维度越高表达能力越强，存储也越大。",
        9,
    ),
    (
        "大语言模型回答问题时，引用标记 [n] 对应检索到的第 n 个片段，用户可以点开核对出处。",
        4,
    ),
    (
        "本地索引保存在设备上，只有问题和被选中的片段会发送给云端模型。",
        6,
    ),
    (
        "导入 PDF 时先计算 SHA-256 去重，再提取文字、分块并写入词法索引。",
        1,
    ),
    (
        "模型切换在后台重新生成向量，期间检索继续使用旧模型，完成后原子切换。",
        8,
    ),
    (
        "滑动窗口保留最近几轮对话，超出上下文预算时丢弃最早的几轮。",
        10,
    ),
];

const DOC_NAMES: &[&str] = &[
    "深度学习综述",
    "Rust 程序设计",
    "信息检索导论",
    "操作系统概念",
    "数据库系统原理",
    "自然语言处理",
    "分布式系统设计",
    "计算机网络",
    "编译原理",
    "机器学习实战",
    "算法导论",
    "Swift 并发编程",
    "Kotlin 协程指南",
    "向量数据库笔记",
    "SQLite 内部机制",
    "隐私计算入门",
    "读书笔记 2026",
    "会议纪要合集",
    "产品需求文档",
    "技术周报",
];

pub fn passage_text(pool_offset: usize, k: usize) -> (&'static str, i32) {
    PASSAGES[(pool_offset * 3 + k) % PASSAGES.len()]
}

pub const SAMPLE_PDF: &[u8] = b"%PDF-1.4\n1 0 obj<</Type/Catalog/Pages 2 0 R>>endobj\n2 0 obj<</Type/Pages/Kids[3 0 R]/Count 1>>endobj\n3 0 obj<</Type/Page/Parent 2 0 R/MediaBox[0 0 612 792]/Contents 4 0 R/Resources<</Font<</F1 5 0 R>>>>>>endobj\n4 0 obj<</Length 44>>stream\nBT /F1 24 Tf 72 700 Td (MineKnowledge Fake) Tj ET\nendstream\nendobj\n5 0 obj<</Type/Font/Subtype/Type1/BaseFont/Helvetica>>endobj\ntrailer<</Root 1 0 R/Size 6>>\n%%EOF\n";

// ───────────────────────── 记录类型 ─────────────────────────

pub struct GroupRec {
    pub id: String,
    pub name: String,
    pub is_default: bool,
}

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

pub struct LibRec {
    pub id: String,
    pub name: String,
    pub members: Vec<String>,
    pub created_at: i64,
    pub updated_at: i64,
}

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

pub struct SearchRec {
    pub id: String,
    pub query: String,
    pub library_name: String,
    pub hits: Vec<Option<Hit>>,
    pub created_at: i64,
}

pub struct JobRec {
    pub info: JobInfo,
    pub result: Option<JobResult>,
    pub subs: Vec<UnboundedSender<JobEvent>>,
    pub embed_queue: VecDeque<String>,
    pub cur_chunk: i32,
    pub dismissed: bool,
    pub last_progress_event: Option<Instant>,
}

pub struct ProviderRec {
    pub id: String,
    pub kind: ProviderKind,
    pub name: String,
    pub api_format: ApiFormat,
    pub base_url: String,
    pub has_key: bool,
    pub models: Vec<ChatModel>,
    pub created_at: i64,
}

pub struct ModelRec {
    pub id: &'static str,
    pub name: &'static str,
    pub dimensions: i32,
    pub size: i64,
    pub languages: &'static [&'static str],
    pub is_default: bool,
    pub download: DownloadState,
}

#[derive(Default)]
pub struct ActiveCtl {
    pub stop: AtomicBool,
    pub interrupt: AtomicBool,
}

pub struct ActiveTurn {
    pub ctl: Arc<ActiveCtl>,
    pub turn_id: String,
    pub question: String,
    pub text: String,
    pub subs: Vec<UnboundedSender<AnswerEvent>>,
}

pub struct State {
    pub counter: u64,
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
    pub models: Vec<ModelRec>,
    pub current_model: String,
    pub model_loaded: bool,
    pub background: bool,
    pub worker_running: bool,
    pub active: HashMap<String, ActiveTurn>,
    pub dirty: BTreeSet<DataChange>,
}

fn catalog() -> Vec<ModelRec> {
    vec![
        ModelRec {
            id: MODEL_QWEN,
            name: "Qwen3-Embedding-0.6B",
            dimensions: 1024,
            size: 639_000_000,
            languages: &["zh", "en"],
            is_default: true,
            download: DownloadState::NotDownloaded,
        },
        ModelRec {
            id: MODEL_E5,
            name: "multilingual-e5-small",
            dimensions: 384,
            size: 118_000_000,
            languages: &["zh", "en"],
            is_default: false,
            download: DownloadState::NotDownloaded,
        },
    ]
}

fn builtin_providers() -> Vec<ProviderRec> {
    let m = |id: &str, name: &str, ctx: i32, out: i32| ChatModel {
        id: id.into(),
        name: name.into(),
        context_window: ctx,
        max_output: out,
        is_builtin: true,
        fits_rag: ctx >= 16_000,
    };
    let p = |id: &str, vendor: &str, name: &str, fmt, url: &str, models| ProviderRec {
        id: id.into(),
        kind: ProviderKind::Builtin {
            vendor: vendor.into(),
        },
        name: name.into(),
        api_format: fmt,
        base_url: url.into(),
        has_key: false,
        models,
        created_at: 0,
    };
    vec![
        p(
            "provider-openai",
            "openai",
            "OpenAI",
            ApiFormat::OpenAi,
            "https://api.openai.com/v1",
            vec![
                m("gpt-4o", "gpt-4o", 128_000, 16_384),
                m("gpt-4o-mini", "gpt-4o-mini", 128_000, 16_384),
            ],
        ),
        p(
            "provider-anthropic",
            "anthropic",
            "Anthropic",
            ApiFormat::Anthropic,
            "https://api.anthropic.com",
            vec![
                m("claude-sonnet", "claude-sonnet-5-5", 200_000, 64_000),
                m("claude-haiku", "claude-haiku-5-5", 200_000, 64_000),
            ],
        ),
        p(
            "provider-deepseek",
            "deepseek",
            "DeepSeek",
            ApiFormat::OpenAi,
            "https://api.deepseek.com/v1",
            vec![m("deepseek-chat", "deepseek-chat", 64_000, 8_192)],
        ),
    ]
}

impl State {
    pub fn new(scenario: &str, speed: f32) -> State {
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
            providers: builtin_providers(),
            default_model: None,
            privacy_ack: false,
            models: catalog(),
            current_model: MODEL_QWEN.into(),
            model_loaded: false,
            // open_core 之后恢复的任务处于 Paused { Background }，直到 App 调用 enter_foreground（§2）
            background: true,
            worker_running: false,
            active: HashMap::new(),
            dirty: BTreeSet::new(),
        };
        match scenario {
            "empty" => {}
            "large" => st.fill_default(true),
            _ => st.fill_default(false),
        }
        st
    }

    pub fn new_id(&mut self, prefix: &str) -> String {
        self.counter += 1;
        format!("{prefix}-{}", self.counter)
    }

    fn fill_default(&mut self, large: bool) {
        let now = now_ms();
        self.privacy_ack = true;
        self.set_model_downloaded(MODEL_QWEN);
        for p in self
            .providers
            .iter_mut()
            .filter(|p| p.id != "provider-deepseek")
        {
            p.has_key = true;
        }
        self.default_model = Some(ModelRef {
            provider_id: "provider-openai".into(),
            model_id: "gpt-4o".into(),
        });
        for (i, n) in ["论文", "笔记"].iter().enumerate() {
            self.groups.push(GroupRec {
                id: format!("group-{}", i + 1),
                name: (*n).into(),
                is_default: false,
            });
        }
        let n_docs = if large { 2000 } else { 20 };
        for i in 0..n_docs {
            let name = if large {
                format!(
                    "{} {}",
                    DOC_NAMES[i % DOC_NAMES.len()],
                    i / DOC_NAMES.len() + 1
                )
            } else {
                DOC_NAMES[i].to_string()
            };
            let emb = if i < 12 || large {
                EmbeddingState::Embedded
            } else if i < 16 {
                EmbeddingState::Queued
            } else {
                EmbeddingState::NotEmbedded
            };
            let group = match i % 3 {
                0 => DEFAULT_GROUP_ID.to_string(),
                1 => "group-1".into(),
                _ => "group-2".into(),
            };
            self.docs.push(DocRec {
                id: format!("doc-{i}"),
                name,
                group_id: group,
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
        self.libs.push(LibRec {
            id: "lib-1".into(),
            name: "论文库".into(),
            members: ids(0..8),
            created_at: now - 86_400_000 * 3,
            updated_at: now - 86_400_000,
        });
        self.libs.push(LibRec {
            id: "lib-2".into(),
            name: "笔记库".into(),
            members: ids(8..16),
            created_at: now - 3_600_000,
            updated_at: now - 60_000,
        });
        if large {
            for i in 3..=20 {
                self.libs.push(LibRec {
                    id: format!("lib-{i}"),
                    name: format!("向量库 {i}"),
                    members: ids((i * 7)..(i * 7 + 20)),
                    created_at: now - i as i64 * 1000,
                    updated_at: now - i as i64 * 1000,
                });
            }
        } else {
            // 笔记库里排队的 4 个文档对应一个被恢复、暂停中的向量化任务
            let id = self.new_id("job");
            let total = 4 * CHUNKS_PER_DOC as i64;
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
                subs: vec![],
                embed_queue: ids(12..16).into(),
                cur_chunk: 0,
                dismissed: false,
                last_progress_event: None,
            });
        }
        // 历史记录
        let model = self
            .default_model
            .clone()
            .expect("default fixture configures a chat model");
        let n_hist = if large { 500 } else { 5 };
        for i in 0..n_hist {
            let t = now - (i as i64) * 1_800_000;
            if i % 2 == 0 && !large || (large && i % 3 == 0) {
                let doc = &self.docs[i % 8];
                let turn = fixture_turn(doc, "什么是混合检索？", &model, t);
                self.chats.push(ChatRec {
                    id: format!("chat-{i}"),
                    title: "什么是混合检索？".into(),
                    library_id: Some("lib-1".into()),
                    library_name: "论文库".into(),
                    model: model.clone(),
                    turns: vec![turn],
                    created_at: t - 60_000,
                    updated_at: t,
                });
            } else {
                let doc = &self.docs[i % 8];
                let hit = make_hit(doc, 0, "检索", MatchKind::Lexical, 1.0);
                self.searches.push(SearchRec {
                    id: format!("search-{i}"),
                    query: "检索".into(),
                    library_name: "论文库".into(),
                    hits: vec![Some(hit)],
                    created_at: t,
                });
            }
        }
    }

    pub fn set_model_downloaded(&mut self, id: &str) {
        self.models
            .iter_mut()
            .find(|m| m.id == id)
            .expect("fixture model must exist in catalog")
            .download = DownloadState::Downloaded;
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
            languages: m.languages.iter().map(|s| s.to_string()).collect(),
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
                let (text, _) = passage_text(d.pool_offset, k);
                let lexical = !highlight_ranges(text, query).is_empty();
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
            subs: vec![],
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
        // 释放观察流只移除接收方，不取消任务（§1.4）。
        j.subs.retain(|s| {
            s.send(JobEvent::StateChanged {
                state: state.clone(),
            })
            .is_ok()
        });
        if state.is_finished() {
            j.subs.clear(); // 发完最终状态后结束流
        }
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
            let p = j.info.progress.clone();
            // 接收方可随时释放观察流，任务继续推进（§1.4）。
            j.subs.retain(|s| {
                s.send(JobEvent::ProgressChanged {
                    progress: p.clone(),
                })
                .is_ok()
            });
        }
    }

    pub fn send_job_event(&mut self, idx: usize, ev: JobEvent) {
        // 接收方可随时释放观察流，任务继续推进（§1.4）。
        self.jobs[idx].subs.retain(|s| s.send(ev.clone()).is_ok());
    }

    pub fn watch_job(&mut self, idx: usize) -> tokio::sync::mpsc::UnboundedReceiver<JobEvent> {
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
        if !j.info.state.is_finished() {
            j.subs.push(tx);
        }
        rx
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
    pub fn request_embed(&mut self, doc_ids: &[String]) -> (Option<String>, Option<String>) {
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
    pub fn model_step(&mut self) -> Option<Duration> {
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
            JobKind::DownloadModel { model_id } => self.step_download(ji, &model_id),
            JobKind::Embed => self.step_embed(ji),
            JobKind::SwitchModel { to } => self.step_switch(ji, &to),
            JobKind::Import { .. } => unreachable!("model worker never selects import jobs"),
        }
        Some(Duration::from_millis(200).div_f32(self.speed))
    }

    fn step_download(&mut self, ji: usize, model_id: &str) {
        let total = self.jobs[ji].info.progress.total;
        let done = (self.jobs[ji].info.progress.done + (total / 20).max(1)).min(total);
        self.set_progress(ji, done, total);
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

    fn step_embed(&mut self, ji: usize) {
        // 移除成员或删除文档可以清空排队任务，空队列正常结束。
        let Some(doc_id) = self.jobs[ji].embed_queue.front().cloned() else {
            self.jobs[ji].result = Some(JobResult::Embed {
                failed_docs: vec![],
            });
            self.set_job_state(ji, JobState::Completed);
            return;
        };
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
    let (text, page) = passage_text(doc.pool_offset, k);
    let (w, h) = (612.0_f32, 792.0_f32);
    let y = 640.0 - 48.0 * k as f32;
    let rects = vec![
        PdfRect {
            x: 72.0,
            y,
            width: 468.0,
            height: 14.0,
        },
        PdfRect {
            x: 72.0,
            y: y - 16.0,
            width: 220.0,
            height: 14.0,
        },
    ];
    let display_rects = rects
        .iter()
        .map(|r| PdfRect {
            x: r.x / w,
            y: (h - r.y - r.height) / h,
            width: r.width / w,
            height: r.height / h,
        })
        .collect();
    Hit {
        doc_id: doc.id.clone(),
        doc_name: doc.name.clone(),
        snippet: text.to_string(),
        highlights: if matches!(kind, MatchKind::Semantic) {
            vec![]
        } else {
            highlight_ranges(text, query)
        },
        location: Location {
            page: page - 1,
            rects,
            crop_box: PdfRect {
                x: 0.0,
                y: 0.0,
                width: w,
                height: h,
            },
            rotation: 0,
            display_rects,
        },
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
    let answer = "混合检索把关键词结果和语义结果用 RRF 融合[1]。".to_string();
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
    bus: Mutex<ChangeBus>,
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
        scenario: &str,
        speed: f32,
        secrets: Arc<dyn SecretStore>,
        scheduler: Arc<dyn BackgroundScheduler>,
        resolver: Arc<dyn SourceResolver>,
        locked_dir: String,
    ) -> Arc<Shared> {
        Arc::new(Shared {
            st: Mutex::new(State::new(scenario, speed)),
            bus: Mutex::new(ChangeBus {
                subs: vec![],
                pending: BTreeSet::new(),
                flush_scheduled: false,
            }),
            data_dir,
            secrets,
            scheduler,
            resolver,
            speed,
            errors_scenario: scenario == "errors",
            locked_dir,
        })
    }

    pub fn lock(&self) -> MutexGuard<'_, State> {
        self.st
            .lock()
            .expect("fake core state mutex must not be poisoned")
    }

    /// 在锁内修改状态，释放锁后发出数据变化通知
    pub fn with<R>(self: &Arc<Self>, f: impl FnOnce(&mut State) -> R) -> R {
        let (r, dirty) = {
            let mut st = self.lock();
            let r = f(&mut st);
            (r, std::mem::take(&mut st.dirty))
        };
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
            let me = self.clone();
            runtime().spawn(async move {
                tokio::time::sleep(Duration::from_millis(100)).await;
                let mut bus = me
                    .bus
                    .lock()
                    .expect("change bus mutex must not be poisoned");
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
        let start = self.with(|st| !std::mem::replace(&mut st.worker_running, true));
        if start {
            let me = self.clone();
            runtime().spawn(async move {
                loop {
                    let d = me.with(|st| st.model_step());
                    match d {
                        Some(d) => tokio::time::sleep(d).await,
                        None => break,
                    }
                }
            });
        }
    }

    pub fn tick(&self) -> Duration {
        Duration::from_millis(40).div_f32(self.speed)
    }
}

impl Drop for Shared {
    fn drop(&mut self) {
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
