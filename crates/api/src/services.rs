//! 九组服务与流对象（api-v0.md §2～§11）的 Fake 实现

use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::sync::Mutex as AsyncMutex;

use crate::adapters::{AdapterError, FileSource, FolderSource};
use crate::error::{fail, CoreError, CoreResult, ErrorCode, ErrorInfo};
use crate::state::*;
use crate::types::*;

fn info_of(e: AdapterError) -> ErrorInfo {
    match CoreError::from(e) {
        CoreError::Failure { info } => info,
    }
}

/// 适配器是阻塞调用，放到 core 自己的阻塞线程池里（§13.2 第 1 条）
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> CoreResult<T> {
    runtime().spawn_blocking(f).await.map_err(|e| fail(ErrorCode::Internal, e.to_string()))
}

fn page_of<T>(all: Vec<T>, page: &PageRequest) -> CoreResult<(Vec<T>, Option<String>)> {
    if !(1..=200).contains(&page.limit) {
        return Err(fail(ErrorCode::InvalidArgument, "limit 取 1～200"));
    }
    let start = match &page.cursor {
        None => 0,
        Some(c) => c.parse::<usize>().map_err(|_| fail(ErrorCode::InvalidArgument, "cursor"))?,
    };
    let end = (start + page.limit as usize).min(all.len());
    let next = if end < all.len() { Some(end.to_string()) } else { None };
    Ok((all.into_iter().skip(start).take(end.saturating_sub(start)).collect(), next))
}

// ───────────────────────── Core ─────────────────────────

#[derive(uniffi::Object)]
pub struct Core {
    sh: Arc<Shared>,
    documents: Arc<DocumentService>,
    groups: Arc<GroupService>,
    libraries: Arc<VectorLibraryService>,
    search: Arc<SearchService>,
    chats: Arc<ChatService>,
    history: Arc<HistoryService>,
    providers: Arc<ProviderService>,
    embedding_models: Arc<EmbeddingModelService>,
    jobs: Arc<JobService>,
}

impl Core {
    pub fn new(sh: Arc<Shared>) -> Core {
        Core {
            documents: Arc::new(DocumentService { sh: sh.clone() }),
            groups: Arc::new(GroupService { sh: sh.clone() }),
            libraries: Arc::new(VectorLibraryService { sh: sh.clone() }),
            search: Arc::new(SearchService { sh: sh.clone() }),
            chats: Arc::new(ChatService { sh: sh.clone() }),
            history: Arc::new(HistoryService { sh: sh.clone() }),
            providers: Arc::new(ProviderService { sh: sh.clone() }),
            embedding_models: Arc::new(EmbeddingModelService { sh: sh.clone() }),
            jobs: Arc::new(JobService { sh: sh.clone() }),
            sh,
        }
    }
}

#[uniffi::export]
impl Core {
    pub fn documents(&self) -> Arc<DocumentService> { self.documents.clone() }
    pub fn groups(&self) -> Arc<GroupService> { self.groups.clone() }
    pub fn libraries(&self) -> Arc<VectorLibraryService> { self.libraries.clone() }
    pub fn search(&self) -> Arc<SearchService> { self.search.clone() }
    pub fn chats(&self) -> Arc<ChatService> { self.chats.clone() }
    pub fn history(&self) -> Arc<HistoryService> { self.history.clone() }
    pub fn providers(&self) -> Arc<ProviderService> { self.providers.clone() }
    pub fn embedding_models(&self) -> Arc<EmbeddingModelService> { self.embedding_models.clone() }
    pub fn jobs(&self) -> Arc<JobService> { self.jobs.clone() }

    /// 可以多处订阅，每次调用返回一个新的流
    pub fn watch_changes(&self) -> Arc<ChangeStream> {
        Arc::new(ChangeStream { rx: AsyncMutex::new(self.sh.subscribe_changes()), cancelled: AtomicBool::new(false) })
    }
}

// ───────────────────────── 流对象 ─────────────────────────

#[derive(uniffi::Object)]
pub struct ChangeStream {
    rx: AsyncMutex<UnboundedReceiver<DataChange>>,
    cancelled: AtomicBool,
}

#[uniffi::export(async_runtime = "tokio")]
impl ChangeStream {
    pub async fn next(&self) -> Option<DataChange> {
        if self.cancelled.load(Ordering::SeqCst) {
            return None;
        }
        self.rx.lock().await.recv().await
    }
    /// 取消后直接结束，没有结束事件
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
}

#[derive(uniffi::Object)]
pub struct JobStream {
    rx: AsyncMutex<UnboundedReceiver<JobEvent>>,
    cancelled: AtomicBool,
}

#[uniffi::export(async_runtime = "tokio")]
impl JobStream {
    /// 先发一次当前状态和进度；任务结束后发最终状态，然后返回 None
    pub async fn next(&self) -> Option<JobEvent> {
        if self.cancelled.load(Ordering::SeqCst) {
            return None;
        }
        self.rx.lock().await.recv().await
    }
    /// 只停止观察，不取消任务
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
}

#[derive(uniffi::Object)]
pub struct AnswerStream {
    rx: AsyncMutex<UnboundedReceiver<AnswerEvent>>,
    ctl: Arc<ActiveCtl>,
}

#[uniffi::export(async_runtime = "tokio")]
impl AnswerStream {
    pub async fn next(&self) -> Option<AnswerEvent> {
        self.rx.lock().await.recv().await
    }
    /// 等同于 stop：停止生成；之后 next() 先返回已排队的事件，再返回 Finished（Stopped）
    pub fn cancel(&self) {
        self.ctl.stop.store(true, Ordering::SeqCst);
    }
}

// ───────────────────────── DocumentService ─────────────────────────

#[derive(uniffi::Object)]
pub struct DocumentService {
    sh: Arc<Shared>,
}

enum Src {
    Ready(Arc<dyn FileSource>),
    Folder(String),
}

enum ImportInput {
    Files(Vec<Arc<dyn FileSource>>),
    Folder(Arc<dyn FolderSource>),
}

fn strip_pdf(name: &str) -> String {
    let base = name.rsplit('/').next().unwrap_or(name);
    if base.len() > 4 && base[base.len() - 4..].eq_ignore_ascii_case(".pdf") {
        base[..base.len() - 4].to_string()
    } else {
        base.to_string()
    }
}

/// 复制一个文件并去重；调用方负责 close
fn import_one(sh: &Arc<Shared>, file: &Arc<dyn FileSource>, rel: &str, group_id: &str, seq: usize) -> ImportOutcome {
    let token = file.persistent_token();
    let tmp = sh.data_dir.join("files").join(format!("tmp-{seq}-{}.part", now_ms()));
    let outcome = (|| -> Result<ImportOutcome, ErrorInfo> {
        let mut out = std::fs::File::create(&tmp).map_err(|e| ErrorInfo::new(ErrorCode::StorageFull, e.to_string()))?;
        let mut hasher = Sha256::new();
        let (mut size, mut head) = (0_i64, Vec::<u8>::new());
        loop {
            let buf = file.read(1 << 20).map_err(info_of)?;
            if buf.is_empty() {
                break;
            }
            if head.len() < 5 {
                head.extend(buf.iter().take(5 - head.len()));
            }
            hasher.update(&buf);
            out.write_all(&buf).map_err(|e| ErrorInfo::new(ErrorCode::StorageFull, e.to_string()))?;
            size += buf.len() as i64;
        }
        drop(out);
        if !head.starts_with(b"%PDF-") {
            return Err(ErrorInfo::new(ErrorCode::NotPdf, "缺少 %PDF- 文件头"));
        }
        let sha = format!("{:x}", hasher.finalize());
        let name = strip_pdf(&if rel.is_empty() { file.name() } else { rel.to_string() });
        Ok(sh.with(|st| {
            if let Some(d) = st.docs.iter().find(|d| d.sha == sha) {
                return ImportOutcome::Skipped { existing_doc_id: d.id.clone(), existing_name: d.name.clone() };
            }
            let id = st.new_id("doc");
            let rel_path = format!("files/{id}.pdf");
            if std::fs::rename(&tmp, sh.data_dir.join(&rel_path)).is_err() {
                return ImportOutcome::Failed { error: ErrorInfo::new(ErrorCode::StorageFull, "rename") };
            }
            let offset = st.docs.len();
            st.docs.push(DocRec {
                id: id.clone(),
                name,
                group_id: group_id.to_string(),
                page_count: 10,
                file_size: size,
                imported_at: now_ms(),
                emb: EmbeddingState::NotEmbedded,
                sha,
                path: rel_path,
                pool_offset: offset,
                switched: false,
            });
            ImportOutcome::Imported { doc_id: id }
        }))
    })();
    let _ = std::fs::remove_file(&tmp);
    if let Some(t) = token {
        sh.resolver.release(t);
    }
    outcome.unwrap_or_else(|error| ImportOutcome::Failed { error })
}

fn run_import(sh: Arc<Shared>, job_id: String, group_id: String, input: ImportInput) {
    // 列出要处理的条目
    let mut folder: Option<Arc<dyn FolderSource>> = None;
    let entries: Vec<(String, Src)> = match input {
        ImportInput::Files(files) => files.into_iter().map(|f| (f.name(), Src::Ready(f))).collect(),
        ImportInput::Folder(f) => {
            let list = f.list_entries();
            folder = Some(f);
            match list {
                Ok(v) => v.into_iter().map(|e| (e.relative_path.clone(), Src::Folder(e.relative_path))).collect(),
                Err(e) => {
                    sh.with(|st| {
                        if let Some(i) = st.job_idx(&job_id) {
                            st.set_job_state(i, JobState::Failed { error: info_of(e) });
                        }
                    });
                    if let Some(f) = folder {
                        f.close();
                    }
                    return;
                }
            }
        }
    };
    let total = entries.len() as i64;
    sh.with(|st| {
        if let Some(i) = st.job_idx(&job_id) {
            st.set_progress(i, 0, total);
        }
    });
    let mut items: Vec<ImportItem> = vec![];
    for (n, (rel, src)) in entries.into_iter().enumerate() {
        // 后台时暂停，已取消时不再处理
        let cancelled = loop {
            let (bg, cancelled) = {
                let st = sh.lock();
                match st.job_idx(&job_id) {
                    Some(i) => (st.background, st.jobs[i].info.state == JobState::Cancelled),
                    None => (false, true),
                }
            };
            if cancelled || !bg {
                break cancelled;
            }
            std::thread::sleep(Duration::from_millis(100));
        };
        if cancelled {
            if let Src::Ready(f) = &src {
                f.close();
            }
            items.push(ImportItem { relative_path: rel, outcome: ImportOutcome::NotProcessed });
            continue;
        }
        sh.with(|st| {
            if let Some(i) = st.job_idx(&job_id) {
                st.set_job_state(i, JobState::Running);
            }
        });
        let file = match src {
            Src::Ready(f) => Ok(f),
            Src::Folder(p) => folder.as_ref().expect("folder").open_file(p).map_err(info_of),
        };
        let outcome = match file {
            Ok(f) => {
                let o = import_one(&sh, &f, &rel, &group_id, n);
                f.close(); // 每个 FileSource 恰好关闭一次
                o
            }
            Err(error) => ImportOutcome::Failed { error },
        };
        let item = ImportItem { relative_path: rel, outcome };
        items.push(item.clone());
        sh.with(|st| {
            if let Some(i) = st.job_idx(&job_id) {
                st.send_job_event(i, JobEvent::ImportItemDone { item });
                st.set_progress(i, n as i64 + 1, total);
                st.dirty.extend([DataChange::Documents, DataChange::Groups]);
            }
        });
        std::thread::sleep(Duration::from_millis(60).div_f32(sh.speed.max(0.01)));
    }
    if let Some(f) = folder {
        f.close();
    }
    sh.with(|st| {
        if let Some(i) = st.job_idx(&job_id) {
            st.jobs[i].result = Some(JobResult::Import { items });
            if st.jobs[i].info.state != JobState::Cancelled {
                st.set_job_state(i, JobState::Completed);
            }
        }
        st.dirty.extend([DataChange::Documents, DataChange::Groups]);
    });
}

fn remove_docs(st: &mut State, ids: &[String]) {
    let removed: HashSet<&String> = ids.iter().collect();
    for id in ids {
        if let Some(i) = st.doc_idx(id) {
            let d = st.docs.remove(i);
            if d.path.starts_with("files/") {
                // 文件在 data_dir 里，路径由调用方拼接；这里只删记录，文件由 Shared 清理
                let _ = d;
            }
        }
    }
    for l in st.libs.iter_mut() {
        l.members.retain(|m| !removed.contains(m));
    }
    for j in st.jobs.iter_mut() {
        let before = j.embed_queue.len();
        j.embed_queue.retain(|d| !removed.contains(d));
        let dropped = (before - j.embed_queue.len()) as i64;
        if dropped > 0 {
            j.info.progress.total = (j.info.progress.total - dropped * CHUNKS_PER_DOC as i64).max(j.info.progress.done);
        }
    }
    for c in st.chats.iter_mut() {
        for t in c.turns.iter_mut() {
            for ci in t.citations.iter_mut() {
                if ci.source.as_ref().map(|h| removed.contains(&h.doc_id)).unwrap_or(false) {
                    ci.source = None;
                }
            }
        }
    }
    for s in st.searches.iter_mut() {
        for h in s.hits.iter_mut() {
            if h.as_ref().map(|h| removed.contains(&h.doc_id)).unwrap_or(false) {
                *h = None;
            }
        }
    }
    st.dirty.extend([DataChange::Documents, DataChange::Groups, DataChange::Libraries, DataChange::History]);
}

#[uniffi::export(async_runtime = "tokio")]
impl DocumentService {
    /// 立即返回导入任务的 ID（§3.2）
    pub async fn import_files(&self, files: Vec<Arc<dyn FileSource>>, group_id: String) -> CoreResult<String> {
        if files.is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "files 为空"));
        }
        let job = self.start_import(group_id, ImportInput::Files(files))?;
        Ok(job)
    }

    pub async fn import_folder(&self, folder: Arc<dyn FolderSource>, group_id: String) -> CoreResult<String> {
        self.start_import(group_id, ImportInput::Folder(folder))
    }

    pub async fn list_documents(&self, query: DocumentQuery, page: PageRequest) -> CoreResult<DocumentPage> {
        let st = self.sh.lock();
        let needle = query.name_contains.as_ref().map(|s| s.to_lowercase());
        let mut docs: Vec<&DocRec> = st
            .docs
            .iter()
            .filter(|d| query.group_id.as_ref().map(|g| &d.group_id == g).unwrap_or(true))
            .filter(|d| needle.as_ref().map(|n| d.name.to_lowercase().contains(n)).unwrap_or(true))
            .collect();
        match query.sort {
            DocumentSort::ImportedAtDesc => docs.sort_by(|a, b| b.imported_at.cmp(&a.imported_at)),
            DocumentSort::ImportedAtAsc => docs.sort_by(|a, b| a.imported_at.cmp(&b.imported_at)),
            DocumentSort::NameAsc => docs.sort_by(|a, b| a.name.cmp(&b.name)),
            DocumentSort::NameDesc => docs.sort_by(|a, b| b.name.cmp(&a.name)),
        }
        let all: Vec<Document> = docs.into_iter().map(|d| st.document(d)).collect();
        let (items, next_cursor) = page_of(all, &page)?;
        Ok(DocumentPage { items, next_cursor })
    }

    pub async fn get_document(&self, id: String) -> CoreResult<Document> {
        let st = self.sh.lock();
        let i = st.doc_idx(&id).ok_or_else(|| fail(ErrorCode::NotFound, "document"))?;
        Ok(st.document(&st.docs[i]))
    }

    pub async fn rename_document(&self, id: String, name: String) -> CoreResult<Document> {
        let name = name.trim().to_string();
        if name.is_empty() || name.chars().count() > 200 {
            return Err(fail(ErrorCode::InvalidArgument, "名称为空或超过 200 个字符"));
        }
        self.sh.with(|st| {
            let i = st.doc_idx(&id).ok_or_else(|| fail(ErrorCode::NotFound, "document"))?;
            st.docs[i].name = name;
            st.dirty.insert(DataChange::Documents);
            Ok(st.document(&st.docs[i]))
        })
    }

    pub async fn move_documents(&self, ids: Vec<String>, group_id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            if !st.groups.iter().any(|g| g.id == group_id) {
                return Err(fail(ErrorCode::NotFound, "group"));
            }
            for id in &ids {
                let i = st.doc_idx(id).ok_or_else(|| fail(ErrorCode::NotFound, "document"))?;
                st.docs[i].group_id = group_id.clone();
            }
            st.dirty.extend([DataChange::Documents, DataChange::Groups]);
            Ok(())
        })
    }

    pub async fn delete_documents(&self, ids: Vec<String>) -> CoreResult<()> {
        let paths: Vec<String> = self.sh.with(|st| {
            let paths = ids.iter().filter_map(|id| st.doc_idx(id)).map(|i| st.docs[i].path.clone()).collect();
            remove_docs(st, &ids);
            paths
        });
        for p in paths.into_iter().filter(|p| p.starts_with("files/")) {
            let _ = std::fs::remove_file(self.sh.data_dir.join(p));
        }
        Ok(())
    }

    /// PDF 副本在 data_dir 里的绝对路径；App 只能读取
    pub async fn pdf_file_path(&self, id: String) -> CoreResult<String> {
        let st = self.sh.lock();
        let i = st.doc_idx(&id).ok_or_else(|| fail(ErrorCode::NotFound, "document"))?;
        Ok(self.sh.data_dir.join(&st.docs[i].path).to_string_lossy().into_owned())
    }
}

impl DocumentService {
    fn start_import(&self, group_id: String, input: ImportInput) -> CoreResult<String> {
        let id = self.sh.with(|st| {
            if !st.groups.iter().any(|g| g.id == group_id) {
                return Err(fail(ErrorCode::NotFound, "group"));
            }
            Ok(st.add_job(JobKind::Import { group_id: group_id.clone() }, 0, ProgressUnit::Files))
        })?;
        let (sh, job) = (self.sh.clone(), id.clone());
        runtime().spawn_blocking(move || run_import(sh, job, group_id, input));
        Ok(id)
    }
}

// ───────────────────────── GroupService ─────────────────────────

#[derive(uniffi::Object)]
pub struct GroupService {
    sh: Arc<Shared>,
}

fn group_of(st: &State, g: &GroupRec) -> DocGroup {
    DocGroup {
        id: g.id.clone(),
        name: g.name.clone(),
        document_count: st.docs.iter().filter(|d| d.group_id == g.id).count() as i32,
        is_default: g.is_default,
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl GroupService {
    /// “未分组”排第一，其余按名称排序
    pub async fn list_groups(&self) -> CoreResult<Vec<DocGroup>> {
        let st = self.sh.lock();
        let mut v: Vec<DocGroup> = st.groups.iter().map(|g| group_of(&st, g)).collect();
        v.sort_by(|a, b| b.is_default.cmp(&a.is_default).then(a.name.cmp(&b.name)));
        Ok(v)
    }

    pub async fn create_group(&self, name: String) -> CoreResult<DocGroup> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "名称为空"));
        }
        self.sh.with(|st| {
            if st.groups.iter().any(|g| g.name == name) {
                return Err(fail(ErrorCode::NameConflict, "分组重名"));
            }
            let id = st.new_id("group");
            st.groups.push(GroupRec { id: id.clone(), name, is_default: false });
            st.dirty.insert(DataChange::Groups);
            let g = st.groups.last().unwrap();
            Ok(group_of(st, g))
        })
    }

    pub async fn rename_group(&self, id: String, name: String) -> CoreResult<DocGroup> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "名称为空"));
        }
        self.sh.with(|st| {
            let i = st.groups.iter().position(|g| g.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "group"))?;
            if st.groups[i].is_default {
                return Err(fail(ErrorCode::NotAllowed, "“未分组”不能改名"));
            }
            if st.groups.iter().any(|g| g.name == name && g.id != id) {
                return Err(fail(ErrorCode::NameConflict, "分组重名"));
            }
            st.groups[i].name = name;
            st.dirty.insert(DataChange::Groups);
            Ok(group_of(st, &st.groups[i]))
        })
    }

    /// 其中的文档移到“未分组”
    pub async fn delete_group(&self, id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let i = st.groups.iter().position(|g| g.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "group"))?;
            if st.groups[i].is_default {
                return Err(fail(ErrorCode::NotAllowed, "“未分组”不能删除"));
            }
            st.groups.remove(i);
            for d in st.docs.iter_mut().filter(|d| d.group_id == id) {
                d.group_id = DEFAULT_GROUP_ID.into();
            }
            st.dirty.extend([DataChange::Groups, DataChange::Documents]);
            Ok(())
        })
    }
}

// ───────────────────────── VectorLibraryService ─────────────────────────

#[derive(uniffi::Object)]
pub struct VectorLibraryService {
    sh: Arc<Shared>,
}

fn expand(st: &State, selection: &[MemberSelection]) -> CoreResult<Vec<String>> {
    let mut out = vec![];
    for s in selection {
        match s {
            MemberSelection::Document { id } => {
                st.doc_idx(id).ok_or_else(|| fail(ErrorCode::NotFound, "document"))?;
                out.push(id.clone());
            }
            MemberSelection::Group { id } => {
                if !st.groups.iter().any(|g| &g.id == id) {
                    return Err(fail(ErrorCode::NotFound, "group"));
                }
                out.extend(st.docs.iter().filter(|d| &d.group_id == id).map(|d| d.id.clone()));
            }
        }
    }
    Ok(unique(out))
}

#[uniffi::export(async_runtime = "tokio")]
impl VectorLibraryService {
    /// 按更新时间倒序
    pub async fn list_libraries(&self) -> CoreResult<Vec<LibrarySummary>> {
        let st = self.sh.lock();
        let mut v: Vec<LibrarySummary> = st.libs.iter().map(|l| st.library_summary(l)).collect();
        v.sort_by(|a, b| b.updated_at.cmp(&a.updated_at));
        Ok(v)
    }

    pub async fn get_library(&self, id: String) -> CoreResult<LibraryDetail> {
        let st = self.sh.lock();
        let l = &st.libs[st.lib_idx(&id).ok_or_else(|| fail(ErrorCode::NotFound, "library"))?];
        let mut members: Vec<LibraryMember> = l
            .members
            .iter()
            .filter_map(|m| st.doc_idx(m))
            .map(|i| LibraryMember { doc_id: st.docs[i].id.clone(), name: st.docs[i].name.clone(), embedding: st.docs[i].emb.clone() })
            .collect();
        members.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(LibraryDetail { summary: st.library_summary(l), members })
    }

    pub async fn create_library(&self, name: String, selection: Vec<MemberSelection>) -> CoreResult<MembershipChange> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "名称为空"));
        }
        let (change, start) = self.sh.with(|st| {
            let docs = expand(st, &selection)?;
            if docs.is_empty() {
                return Err(fail(ErrorCode::InvalidArgument, "selection 展开后为空"));
            }
            if st.libs.iter().any(|l| l.name == name) {
                return Err(fail(ErrorCode::NameConflict, "向量库重名"));
            }
            let id = st.new_id("lib");
            let now = now_ms();
            st.libs.push(LibRec { id: id.clone(), name, members: docs.clone(), created_at: now, updated_at: now });
            let (download_job, embed_job) = st.request_embed(&docs);
            st.dirty.insert(DataChange::Libraries);
            let l = st.libs.last().unwrap();
            Ok((MembershipChange { library: st.library_summary(l), download_job, embed_job }, true))
        })?;
        if start {
            self.sh.ensure_worker();
        }
        Ok(change)
    }

    pub async fn add_members(&self, id: String, selection: Vec<MemberSelection>) -> CoreResult<MembershipChange> {
        let change = self.sh.with(|st| {
            let li = st.lib_idx(&id).ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
            let docs = expand(st, &selection)?;
            for d in &docs {
                if !st.libs[li].members.contains(d) {
                    st.libs[li].members.push(d.clone());
                }
            }
            st.libs[li].updated_at = now_ms();
            let (download_job, embed_job) = st.request_embed(&docs);
            st.dirty.insert(DataChange::Libraries);
            Ok::<_, CoreError>(MembershipChange { library: st.library_summary(&st.libs[li]), download_job, embed_job })
        })?;
        self.sh.ensure_worker();
        Ok(change)
    }

    pub async fn remove_members(&self, id: String, doc_ids: Vec<String>) -> CoreResult<LibrarySummary> {
        self.sh.with(|st| {
            let li = st.lib_idx(&id).ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
            st.libs[li].members.retain(|m| !doc_ids.contains(m));
            st.libs[li].updated_at = now_ms();
            // 向量化任务里只属于这个库的文档移出任务
            for d in &doc_ids {
                let elsewhere = st.libs.iter().any(|l| l.members.contains(d));
                if elsewhere {
                    continue;
                }
                let mut in_queue = false;
                for j in st.jobs.iter_mut() {
                    if let Some(p) = j.embed_queue.iter().position(|q| q == d) {
                        if p > 0 || j.cur_chunk == 0 {
                            j.embed_queue.remove(p);
                            j.info.progress.total = (j.info.progress.total - CHUNKS_PER_DOC as i64).max(j.info.progress.done);
                            in_queue = true;
                        }
                    }
                }
                if in_queue {
                    if let Some(i) = st.doc_idx(d) {
                        st.docs[i].emb = EmbeddingState::NotEmbedded;
                    }
                }
            }
            st.dirty.extend([DataChange::Libraries, DataChange::Documents]);
            Ok(st.library_summary(&st.libs[li]))
        })
    }

    pub async fn rename_library(&self, id: String, name: String) -> CoreResult<LibrarySummary> {
        let name = name.trim().to_string();
        if name.is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "名称为空"));
        }
        self.sh.with(|st| {
            let li = st.lib_idx(&id).ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
            if st.libs.iter().any(|l| l.name == name && l.id != id) {
                return Err(fail(ErrorCode::NameConflict, "向量库重名"));
            }
            st.libs[li].name = name.clone();
            st.libs[li].updated_at = now_ms();
            for c in st.chats.iter_mut().filter(|c| c.library_id.as_deref() == Some(&id)) {
                c.library_name = name.clone();
            }
            st.dirty.extend([DataChange::Libraries, DataChange::History]);
            Ok(st.library_summary(&st.libs[li]))
        })
    }

    /// 只改成员表，不删除向量；对话变为只读
    pub async fn delete_library(&self, id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let li = st.lib_idx(&id).ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
            st.libs.remove(li);
            for c in st.chats.iter_mut().filter(|c| c.library_id.as_deref() == Some(&id)) {
                c.library_id = None;
            }
            st.dirty.extend([DataChange::Libraries, DataChange::History]);
            Ok(())
        })
    }

    pub async fn retry_failed(&self, id: String) -> CoreResult<MembershipChange> {
        let change = self.sh.with(|st| {
            let li = st.lib_idx(&id).ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
            let failed: Vec<String> = st.libs[li]
                .members
                .iter()
                .filter(|m| st.doc_idx(m).map(|i| matches!(st.docs[i].emb, EmbeddingState::Failed { .. })).unwrap_or(false))
                .cloned()
                .collect();
            let (download_job, embed_job) = st.request_embed(&failed);
            Ok::<_, CoreError>(MembershipChange { library: st.library_summary(&st.libs[li]), download_job, embed_job })
        })?;
        self.sh.ensure_worker();
        Ok(change)
    }
}

// ───────────────────────── SearchService ─────────────────────────

#[derive(uniffi::Object)]
pub struct SearchService {
    sh: Arc<Shared>,
}

#[uniffi::export(async_runtime = "tokio")]
impl SearchService {
    pub async fn search(&self, library_id: String, query: String, limit: i32) -> CoreResult<SearchResult> {
        if !(1..=100).contains(&limit) || query.trim().is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "limit 取 1～100，query 不能为空"));
        }
        // 首次语义检索需要加载模型（§6.2），默认模拟 2 秒
        let needs_load = {
            let st = self.sh.lock();
            let li = st.lib_idx(&library_id).ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
            if st.libs[li].members.is_empty() {
                return Err(fail(ErrorCode::LibraryEmpty, "向量库没有成员"));
            }
            let (_, cov) = st.search_hits(&st.libs[li], &query, limit as usize);
            cov.semantic_docs > 0 && !st.model_loaded
        };
        if needs_load {
            tokio::time::sleep(Duration::from_millis(2000).div_f32(self.sh.speed.max(0.01))).await;
        }
        self.sh.with(|st| {
            if needs_load {
                st.model_loaded = true;
            }
            let li = st.lib_idx(&library_id).ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
            let (hits, coverage) = st.search_hits(&st.libs[li], &query, limit as usize);
            let search_id = st.new_id("search");
            st.searches.push(SearchRec {
                id: search_id.clone(),
                query: query.clone(),
                library_name: st.libs[li].name.clone(),
                hits: hits.iter().cloned().map(Some).collect(),
                created_at: now_ms(),
            });
            st.dirty.insert(DataChange::History);
            Ok(SearchResult { search_id, query, hits, coverage })
        })
    }
}

// ───────────────────────── ChatService ─────────────────────────

#[derive(uniffi::Object)]
pub struct ChatService {
    sh: Arc<Shared>,
}

struct Seg {
    text: String,
    cite: Option<i32>,
}

fn compose_answer(question: &str, hits: &[Hit]) -> Vec<Seg> {
    if hits.is_empty() {
        return vec![Seg { text: "资料中没有找到与这个问题相关的内容。".into(), cite: None }];
    }
    let mut segs = vec![Seg { text: format!("关于「{}」，资料中提到：", question.trim()), cite: None }];
    for (i, h) in hits.iter().take(3).enumerate() {
        let sentence: String = h.snippet.split('。').next().unwrap_or(&h.snippet).to_string();
        segs.push(Seg { text: sentence, cite: None });
        segs.push(Seg { text: format!("[{}]", i + 1), cite: Some(i as i32 + 1) });
        segs.push(Seg { text: "。".into(), cite: None });
    }
    segs.push(Seg { text: "以上内容来自你选择的向量库。".into(), cite: None });
    segs
}

fn emit(sh: &Arc<Shared>, chat_id: &str, ev: AnswerEvent, text: Option<&str>) {
    let mut st = sh.lock();
    if let Some(a) = st.active.get_mut(chat_id) {
        if let Some(t) = text {
            a.text.push_str(t);
        }
        a.subs.retain(|s| s.send(ev.clone()).is_ok());
    }
}

async fn run_turn(
    sh: Arc<Shared>,
    chat_id: String,
    turn_id: String,
    question: String,
    hits: Vec<Hit>,
    coverage: SearchCoverage,
    dropped: i32,
    model: ModelRef,
    ctl: Arc<ActiveCtl>,
) {
    emit(&sh, &chat_id, AnswerEvent::Started { turn_id: turn_id.clone(), question: question.clone() }, None);
    emit(&sh, &chat_id, AnswerEvent::Retrieved { hit_count: hits.len() as i32, coverage }, None);
    if dropped > 0 {
        emit(&sh, &chat_id, AnswerEvent::HistoryTrimmed { dropped_turns: dropped }, None);
    }
    let mut answer = String::new();
    let mut citations: Vec<Citation> = vec![];
    let mut status = TurnStatus::Complete;
    'outer: for seg in compose_answer(&question, &hits) {
        let pieces: Vec<String> = if seg.cite.is_some() {
            vec![seg.text.clone()]
        } else {
            seg.text.chars().collect::<Vec<_>>().chunks(3).map(|c| c.iter().collect()).collect()
        };
        for piece in pieces {
            tokio::time::sleep(sh.tick()).await;
            if ctl.interrupt.load(Ordering::SeqCst) {
                status = TurnStatus::Failed { error: ErrorInfo::new(ErrorCode::NetworkInterrupted, "后台时间用完") };
                break 'outer;
            }
            if ctl.stop.load(Ordering::SeqCst) {
                status = TurnStatus::Stopped;
                break 'outer;
            }
            answer.push_str(&piece);
            {
                // 边生成边保存（§7.2）
                let mut st = sh.lock();
                if let Some(c) = st.chats.iter_mut().find(|c| c.id == chat_id) {
                    if let Some(t) = c.turns.iter_mut().find(|t| t.id == turn_id) {
                        t.answer = answer.clone();
                    }
                }
            }
            emit(&sh, &chat_id, AnswerEvent::Delta { text: piece.clone() }, Some(&piece));
        }
        if let Some(n) = seg.cite {
            let c = Citation { index: n, source: hits.get(n as usize - 1).cloned() };
            citations.push(c.clone());
            emit(&sh, &chat_id, AnswerEvent::CitationAdded { citation: c }, None);
        }
    }
    let turn = Turn {
        id: turn_id.clone(),
        question: question.clone(),
        citation_spans: citation_spans(&answer),
        answer,
        citations,
        model,
        status,
        created_at: now_ms(),
    };
    sh.with(|st| {
        if let Some(c) = st.chats.iter_mut().find(|c| c.id == chat_id) {
            if let Some(t) = c.turns.iter_mut().find(|t| t.id == turn_id) {
                let created = t.created_at;
                *t = Turn { created_at: created, ..turn.clone() };
            }
            c.updated_at = now_ms();
        }
        if let Some(a) = st.active.remove(&chat_id) {
            for s in a.subs {
                let _ = s.send(AnswerEvent::Finished { turn: turn.clone() });
            }
        }
        st.dirty.insert(DataChange::History);
    });
}

impl ChatService {
    fn begin_turn(&self, chat_id: &str, question: String, is_retry: bool) -> CoreResult<Arc<AnswerStream>> {
        let (tx, rx) = unbounded_channel();
        let ctl = Arc::new(ActiveCtl::default());
        let (turn_id, hits, coverage, dropped, model) = self.sh.with(|st| {
            let ci = st.chats.iter().position(|c| c.id == chat_id).ok_or_else(|| fail(ErrorCode::NotFound, "chat"))?;
            let Some(lib_id) = st.chats[ci].library_id.clone() else {
                return Err(fail(ErrorCode::ChatReadOnly, "向量库已删除"));
            };
            if st.active.contains_key(chat_id) {
                return Err(fail(ErrorCode::ChatBusy, "上一轮还在生成"));
            }
            if is_retry {
                match st.chats[ci].turns.last().map(|t| t.status.clone()) {
                    Some(TurnStatus::Stopped) | Some(TurnStatus::Failed { .. }) => {
                        st.chats[ci].turns.pop();
                    }
                    _ => return Err(fail(ErrorCode::NotAllowed, "只能重新生成 Stopped 或 Failed 的最后一轮")),
                }
            }
            if !st.privacy_ack {
                return Err(fail(ErrorCode::PrivacyNoticeRequired, "需要先确认联网提示"));
            }
            let model = st.chats[ci].model.clone();
            let p = st
                .providers
                .iter()
                .find(|p| p.id == model.provider_id && p.models.iter().any(|m| m.id == model.model_id))
                .ok_or_else(|| fail(ErrorCode::ModelNotConfigured, "模型不存在"))?;
            if !p.has_key {
                return Err(fail(ErrorCode::ApiKeyMissing, "没有设置 API Key"));
            }
            let li = st.lib_idx(&lib_id).ok_or_else(|| fail(ErrorCode::ChatReadOnly, "向量库已删除"))?;
            let (hits, coverage) = st.search_hits(&st.libs[li], &question, 5);
            let turn_id = st.new_id("turn");
            let dropped = (st.chats[ci].turns.len() as i32 - 8).max(0);
            if st.chats[ci].title.is_empty() {
                st.chats[ci].title = question.chars().take(30).collect();
            }
            st.chats[ci].turns.push(Turn {
                id: turn_id.clone(),
                question: question.clone(),
                answer: String::new(),
                citations: vec![],
                citation_spans: vec![],
                model: model.clone(),
                status: TurnStatus::InProgress,
                created_at: now_ms(),
            });
            st.active.insert(
                chat_id.to_string(),
                ActiveTurn { ctl: ctl.clone(), turn_id: turn_id.clone(), question: question.clone(), text: String::new(), subs: vec![tx] },
            );
            st.dirty.insert(DataChange::History);
            Ok((turn_id, hits, coverage, dropped, model))
        })?;
        runtime().spawn(run_turn(self.sh.clone(), chat_id.to_string(), turn_id, question, hits, coverage, dropped, model, ctl.clone()));
        Ok(Arc::new(AnswerStream { rx: AsyncMutex::new(rx), ctl }))
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl ChatService {
    pub async fn create_chat(&self, library_id: String, model: Option<ModelRef>) -> CoreResult<ChatSummary> {
        self.sh.with(|st| {
            let li = st.lib_idx(&library_id).ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
            let model = model.or_else(|| st.default_model.clone()).ok_or_else(|| fail(ErrorCode::ModelNotConfigured, "没有默认模型"))?;
            if !st.providers.iter().any(|p| p.id == model.provider_id && p.models.iter().any(|m| m.id == model.model_id)) {
                return Err(fail(ErrorCode::ModelNotConfigured, "模型不存在"));
            }
            let id = st.new_id("chat");
            let now = now_ms();
            let rec = ChatRec { id, title: String::new(), library_id: Some(library_id), library_name: st.libs[li].name.clone(), model, turns: vec![], created_at: now, updated_at: now };
            let s = st.chat_summary(&rec);
            st.chats.push(rec);
            st.dirty.insert(DataChange::History);
            Ok(s)
        })
    }

    pub async fn get_chat(&self, id: String) -> CoreResult<ChatDetail> {
        let st = self.sh.lock();
        let c = st.chats.iter().find(|c| c.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "chat"))?;
        Ok(ChatDetail { summary: st.chat_summary(c), turns: c.turns.clone() })
    }

    pub async fn ask(&self, id: String, question: String) -> CoreResult<Arc<AnswerStream>> {
        if question.trim().is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "问题为空"));
        }
        self.begin_turn(&id, question, false)
    }

    /// 只能用于状态为 Stopped 或 Failed 的最后一轮
    pub async fn retry_last(&self, id: String) -> CoreResult<Arc<AnswerStream>> {
        let question = {
            let st = self.sh.lock();
            let c = st.chats.iter().find(|c| c.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "chat"))?;
            c.turns.last().map(|t| t.question.clone()).ok_or_else(|| fail(ErrorCode::NotAllowed, "没有可重新生成的轮次"))?
        };
        self.begin_turn(&id, question, true)
    }

    /// 重新接上正在生成的回答：先发 Started 和包含已生成全部文本的 Delta
    pub async fn watch_active_turn(&self, id: String) -> CoreResult<Option<Arc<AnswerStream>>> {
        let mut st = self.sh.lock();
        let Some(a) = st.active.get_mut(&id) else { return Ok(None) };
        let (tx, rx) = unbounded_channel();
        let _ = tx.send(AnswerEvent::Started { turn_id: a.turn_id.clone(), question: a.question.clone() });
        let _ = tx.send(AnswerEvent::Delta { text: a.text.clone() });
        a.subs.push(tx);
        Ok(Some(Arc::new(AnswerStream { rx: AsyncMutex::new(rx), ctl: a.ctl.clone() })))
    }

    pub async fn stop(&self, id: String) -> CoreResult<()> {
        if let Some(a) = self.sh.lock().active.get(&id) {
            a.ctl.stop.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    pub async fn switch_model(&self, id: String, model: ModelRef) -> CoreResult<ChatSummary> {
        self.sh.with(|st| {
            let ci = st.chats.iter().position(|c| c.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "chat"))?;
            if st.chats[ci].library_id.is_none() {
                return Err(fail(ErrorCode::ChatReadOnly, "向量库已删除"));
            }
            if !st.providers.iter().any(|p| p.id == model.provider_id && p.models.iter().any(|m| m.id == model.model_id)) {
                return Err(fail(ErrorCode::ModelNotConfigured, "模型不存在"));
            }
            st.chats[ci].model = model;
            st.dirty.insert(DataChange::History);
            Ok(st.chat_summary(&st.chats[ci]))
        })
    }

    pub async fn rename_chat(&self, id: String, title: String) -> CoreResult<ChatSummary> {
        self.sh.with(|st| {
            let ci = st.chats.iter().position(|c| c.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "chat"))?;
            st.chats[ci].title = title.trim().to_string();
            st.dirty.insert(DataChange::History);
            Ok(st.chat_summary(&st.chats[ci]))
        })
    }
}

// ───────────────────────── HistoryService ─────────────────────────

#[derive(uniffi::Object)]
pub struct HistoryService {
    sh: Arc<Shared>,
}

#[uniffi::export(async_runtime = "tokio")]
impl HistoryService {
    /// 按最近使用时间倒序
    pub async fn list_history(&self, page: PageRequest) -> CoreResult<HistoryPage> {
        let st = self.sh.lock();
        let mut all: Vec<(i64, HistoryItem)> = vec![];
        all.extend(st.chats.iter().map(|c| (c.updated_at, HistoryItem::Chat { chat: st.chat_summary(c) })));
        all.extend(st.searches.iter().map(|s| (s.created_at, HistoryItem::Search { search: st.search_summary(s) })));
        all.sort_by(|a, b| b.0.cmp(&a.0));
        let (items, next_cursor) = page_of(all.into_iter().map(|(_, i)| i).collect(), &page)?;
        Ok(HistoryPage { items, next_cursor })
    }

    pub async fn get_search(&self, id: String) -> CoreResult<SearchRecord> {
        let st = self.sh.lock();
        let s = st.searches.iter().find(|s| s.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "search"))?;
        Ok(SearchRecord { summary: st.search_summary(s), hits: s.hits.clone() })
    }

    /// 正在生成时先停止
    pub async fn delete_chat(&self, id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let ci = st.chats.iter().position(|c| c.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "chat"))?;
            if let Some(a) = st.active.get(&id) {
                a.ctl.stop.store(true, Ordering::SeqCst);
            }
            st.chats.remove(ci);
            st.dirty.insert(DataChange::History);
            Ok(())
        })
    }

    pub async fn delete_search(&self, id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let i = st.searches.iter().position(|s| s.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "search"))?;
            st.searches.remove(i);
            st.dirty.insert(DataChange::History);
            Ok(())
        })
    }
}

// ───────────────────────── EmbeddingModelService ─────────────────────────

#[derive(uniffi::Object)]
pub struct EmbeddingModelService {
    sh: Arc<Shared>,
}

#[uniffi::export(async_runtime = "tokio")]
impl EmbeddingModelService {
    pub async fn list_models(&self) -> CoreResult<Vec<EmbeddingModelInfo>> {
        let st = self.sh.lock();
        Ok(st.models.iter().map(|m| st.model_info(m)).collect())
    }

    pub async fn current_model(&self) -> CoreResult<EmbeddingModelInfo> {
        let st = self.sh.lock();
        let m = st.models.iter().find(|m| m.id == st.current_model).ok_or_else(|| fail(ErrorCode::Internal, "no current model"))?;
        Ok(st.model_info(m))
    }

    /// 已下载时返回空
    pub async fn download_current(&self) -> CoreResult<Option<String>> {
        let job = self.sh.with(|st| {
            let cur = st.current_model.clone();
            st.ensure_download(&cur)
        });
        self.sh.ensure_worker();
        Ok(job)
    }

    /// 把当前模型加载进内存；未下载时直接返回
    pub async fn preload(&self) -> CoreResult<()> {
        let need = {
            let st = self.sh.lock();
            st.current_downloaded() && !st.model_loaded
        };
        if need {
            tokio::time::sleep(Duration::from_millis(2000).div_f32(self.sh.speed.max(0.01))).await;
            self.sh.lock().model_loaded = true;
        }
        Ok(())
    }

    pub async fn estimate_switch(&self, id: String) -> CoreResult<SwitchEstimate> {
        let st = self.sh.lock();
        let m = st.models.iter().find(|m| m.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "model"))?;
        let embedded = st.docs.iter().filter(|d| matches!(d.emb, EmbeddingState::Embedded)).count() as i64;
        let download_bytes = if matches!(m.download, DownloadState::Downloaded) { 0 } else { m.size };
        Ok(SwitchEstimate {
            download_bytes,
            extra_storage_bytes: download_bytes + embedded * CHUNKS_PER_DOC as i64 * m.dimensions as i64,
            docs_to_embed: embedded as i32,
        })
    }

    pub async fn switch_model(&self, id: String) -> CoreResult<String> {
        let job = self.sh.with(|st| {
            if !st.models.iter().any(|m| m.id == id) {
                return Err(fail(ErrorCode::NotFound, "model"));
            }
            if id == st.current_model {
                return Err(fail(ErrorCode::InvalidArgument, "目标就是当前模型"));
            }
            if st.jobs.iter().any(|j| !j.info.state.is_finished() && matches!(j.info.kind, JobKind::SwitchModel { .. })) {
                return Err(fail(ErrorCode::JobConflict, "已有切换任务在进行"));
            }
            st.ensure_download(&id);
            let embedded = st.docs.iter().filter(|d| matches!(d.emb, EmbeddingState::Embedded)).count() as i64;
            let job = st.add_job(JobKind::SwitchModel { to: id.clone() }, embedded * CHUNKS_PER_DOC as i64, ProgressUnit::Chunks);
            st.dirty.insert(DataChange::EmbeddingModels);
            Ok(job)
        })?;
        self.sh.ensure_worker();
        Ok(job)
    }
}

// ───────────────────────── JobService ─────────────────────────

#[derive(uniffi::Object)]
pub struct JobService {
    sh: Arc<Shared>,
}

#[uniffi::export(async_runtime = "tokio")]
impl JobService {
    /// 未结束的任务，加上结束后还没被 dismiss 的任务
    pub async fn list_jobs(&self) -> CoreResult<Vec<JobInfo>> {
        let st = self.sh.lock();
        Ok(st.jobs.iter().filter(|j| !j.dismissed).map(|j| j.info.clone()).collect())
    }

    pub async fn get_job(&self, id: String) -> CoreResult<JobInfo> {
        let st = self.sh.lock();
        let i = st.job_idx(&id).ok_or_else(|| fail(ErrorCode::NotFound, "job"))?;
        Ok(st.jobs[i].info.clone())
    }

    /// 任务结束（含失败、取消）后才能取
    pub async fn job_result(&self, id: String) -> CoreResult<JobResult> {
        let st = self.sh.lock();
        let i = st.job_idx(&id).ok_or_else(|| fail(ErrorCode::NotFound, "job"))?;
        let j = &st.jobs[i];
        match (&j.result, j.info.state.is_finished()) {
            (Some(r), true) => Ok(r.clone()),
            (None, true) if matches!(j.info.state, JobState::Failed { .. } | JobState::Cancelled) => match &j.info.kind {
                JobKind::Import { .. } => Ok(JobResult::Import { items: vec![] }),
                JobKind::Embed => Ok(JobResult::Embed { failed_docs: vec![] }),
                JobKind::DownloadModel { .. } => Ok(JobResult::DownloadModel),
                JobKind::SwitchModel { .. } => Ok(JobResult::SwitchModel),
            },
            _ => Err(fail(ErrorCode::JobNotFinished, "任务还没结束")),
        }
    }

    pub async fn cancel_job(&self, id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let i = st.job_idx(&id).ok_or_else(|| fail(ErrorCode::NotFound, "job"))?;
            if st.jobs[i].info.state.is_finished() {
                return Ok(());
            }
            match st.jobs[i].info.kind.clone() {
                JobKind::Import { .. } => {} // 运行线程发现取消后，把没处理的文件记为 NotProcessed
                JobKind::Embed => {
                    let q: Vec<String> = st.jobs[i].embed_queue.drain(..).collect();
                    for d in q {
                        if let Some(di) = st.doc_idx(&d) {
                            st.docs[di].emb = EmbeddingState::NotEmbedded;
                        }
                    }
                    st.jobs[i].result = Some(JobResult::Embed { failed_docs: vec![] });
                }
                JobKind::SwitchModel { .. } => {
                    for d in st.docs.iter_mut() {
                        d.switched = false;
                    }
                    st.jobs[i].result = Some(JobResult::SwitchModel);
                }
                JobKind::DownloadModel { model_id } => {
                    if let Some(m) = st.models.iter_mut().find(|m| m.id == model_id) {
                        m.download = DownloadState::NotDownloaded;
                    }
                    st.jobs[i].result = Some(JobResult::DownloadModel);
                    // 依赖这个下载的向量化任务以 ModelDownloadFailed 结束（§10.3）
                    for k in 0..st.jobs.len() {
                        if matches!(st.jobs[k].info.kind, JobKind::Embed) && !st.jobs[k].info.state.is_finished() {
                            let q: Vec<String> = st.jobs[k].embed_queue.drain(..).collect();
                            for d in q {
                                if let Some(di) = st.doc_idx(&d) {
                                    st.docs[di].emb = EmbeddingState::Failed { error: ErrorInfo::new(ErrorCode::ModelDownloadFailed, "下载被取消") };
                                }
                            }
                            st.jobs[k].result = Some(JobResult::Embed { failed_docs: vec![] });
                            st.set_job_state(k, JobState::Failed { error: ErrorInfo::new(ErrorCode::ModelDownloadFailed, "下载被取消") });
                        }
                    }
                }
            }
            st.set_job_state(i, JobState::Cancelled);
            st.dirty.extend([DataChange::Documents, DataChange::Libraries, DataChange::EmbeddingModels]);
            Ok(())
        })
    }

    /// 用户看过结果后调用，之后不再出现在 list_jobs
    pub async fn dismiss_job(&self, id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let i = st.job_idx(&id).ok_or_else(|| fail(ErrorCode::NotFound, "job"))?;
            if !st.jobs[i].info.state.is_finished() {
                return Err(fail(ErrorCode::JobNotFinished, "任务还没结束"));
            }
            st.jobs[i].dismissed = true;
            st.dirty.insert(DataChange::Jobs);
            Ok(())
        })
    }

    /// App 进入后台时调用：所有任务停止提交新的工作
    pub async fn enter_background(&self) -> CoreResult<()> {
        self.sh.with(|st| {
            st.background = true;
            for i in 0..st.jobs.len() {
                if matches!(st.jobs[i].info.state, JobState::Queued | JobState::Running) {
                    st.set_job_state(i, JobState::Paused { reason: PauseReason::Background });
                }
            }
        });
        Ok(())
    }

    /// App 回到前台时调用；open_core 之后启动完成时也要调用一次
    pub async fn enter_foreground(&self) -> CoreResult<()> {
        self.sh.with(|st| {
            st.background = false;
            for i in 0..st.jobs.len() {
                if st.jobs[i].info.state == (JobState::Paused { reason: PauseReason::Background }) {
                    let next = if matches!(st.jobs[i].info.kind, JobKind::Import { .. }) { JobState::Running } else { JobState::Queued };
                    st.set_job_state(i, next);
                }
            }
        });
        self.sh.ensure_worker();
        Ok(())
    }

    /// 以后的后台执行（Android WorkManager、iOS 持续后台任务）使用；Fake 里立即结束
    pub async fn run_in_background(&self, _work: crate::adapters::BackgroundWork) -> CoreResult<BackgroundRunOutcome> {
        Ok(BackgroundRunOutcome::Finished)
    }
}

#[uniffi::export]
impl JobService {
    pub fn watch_job(&self, id: String) -> Arc<JobStream> {
        let mut st = self.sh.lock();
        let rx = match st.job_idx(&id) {
            Some(i) => st.watch_job(i),
            None => unbounded_channel().1,
        };
        Arc::new(JobStream { rx: AsyncMutex::new(rx), cancelled: AtomicBool::new(false) })
    }

    /// 系统给的后台时间即将用完时调用：立即停止所有生成，已生成的部分以 Failed { NetworkInterrupted } 保存
    pub fn suspend_streams(&self) {
        for a in self.sh.lock().active.values() {
            a.ctl.interrupt.store(true, Ordering::SeqCst);
        }
    }

    pub fn stop_background_run(&self) {}
}

// ───────────────────────── ProviderService ─────────────────────────

#[derive(uniffi::Object)]
pub struct ProviderService {
    sh: Arc<Shared>,
}

fn validate_url(url: &str) -> CoreResult<()> {
    let ok = if let Some(rest) = url.strip_prefix("https://") {
        !rest.is_empty()
    } else if let Some(rest) = url.strip_prefix("http://") {
        let host = rest.split(['/', ':']).next().unwrap_or("");
        let private = host == "localhost"
            || host == "127.0.0.1"
            || host.starts_with("10.")
            || host.starts_with("192.168.")
            || (16..=31).any(|n| host.starts_with(&format!("172.{n}.")));
        private
    } else {
        false
    };
    if ok { Ok(()) } else { Err(fail(ErrorCode::InvalidArgument, "请求地址必须是 https://（本机和局域网可以用 http://）")) }
}

fn secret_key(id: &str) -> String {
    format!("mk.provider.{id}")
}

#[uniffi::export(async_runtime = "tokio")]
impl ProviderService {
    /// 总是列出全部内置厂商（含未设置 Key 的），自定义的按创建时间排在后面
    pub async fn list_providers(&self) -> CoreResult<Vec<Provider>> {
        let st = self.sh.lock();
        let mut v: Vec<&ProviderRec> = st.providers.iter().collect();
        v.sort_by_key(|p| (matches!(p.kind, ProviderKind::Custom), p.created_at));
        Ok(v.into_iter().map(|p| st.provider(p)).collect())
    }

    pub async fn create_custom_provider(&self, input: CustomProviderInput) -> CoreResult<Provider> {
        validate_url(&input.base_url)?;
        if input.name.trim().is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "名称为空"));
        }
        self.sh.with(|st| {
            let id = st.new_id("provider-custom");
            st.providers.push(ProviderRec {
                id,
                kind: ProviderKind::Custom,
                name: input.name.trim().to_string(),
                api_format: input.api_format,
                base_url: input.base_url,
                has_key: false,
                models: vec![],
                created_at: now_ms(),
            });
            st.dirty.insert(DataChange::Providers);
            Ok(st.provider(st.providers.last().unwrap()))
        })
    }

    pub async fn update_custom_provider(&self, id: String, input: CustomProviderInput) -> CoreResult<Provider> {
        validate_url(&input.base_url)?;
        self.sh.with(|st| {
            let i = st.providers.iter().position(|p| p.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "provider"))?;
            if !matches!(st.providers[i].kind, ProviderKind::Custom) {
                return Err(fail(ErrorCode::NotAllowed, "内置厂商不能修改"));
            }
            let p = &mut st.providers[i];
            p.name = input.name.trim().to_string();
            p.api_format = input.api_format;
            p.base_url = input.base_url;
            st.dirty.insert(DataChange::Providers);
            Ok(st.provider(&st.providers[i]))
        })
    }

    pub async fn delete_custom_provider(&self, id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let i = st.providers.iter().position(|p| p.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "provider"))?;
            if !matches!(st.providers[i].kind, ProviderKind::Custom) {
                return Err(fail(ErrorCode::NotAllowed, "内置厂商不能删除"));
            }
            st.providers.remove(i);
            if st.default_model.as_ref().map(|m| m.provider_id == id).unwrap_or(false) {
                st.default_model = None;
            }
            st.dirty.insert(DataChange::Providers);
            Ok(())
        })?;
        let secrets = self.sh.secrets.clone();
        let _ = blocking(move || secrets.delete(secret_key(&id))).await?;
        Ok(())
    }

    pub async fn set_api_key(&self, id: String, key: String) -> CoreResult<()> {
        let key = key.trim().to_string();
        if key.is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "Key 为空"));
        }
        if !self.sh.lock().providers.iter().any(|p| p.id == id) {
            return Err(fail(ErrorCode::NotFound, "provider"));
        }
        let secrets = self.sh.secrets.clone();
        let pid = id.clone();
        blocking(move || secrets.set(secret_key(&pid), key)).await?.map_err(CoreError::from)?;
        self.sh.with(|st| {
            if let Some(p) = st.providers.iter_mut().find(|p| p.id == id) {
                p.has_key = true;
            }
            st.dirty.insert(DataChange::Providers);
        });
        Ok(())
    }

    pub async fn clear_api_key(&self, id: String) -> CoreResult<()> {
        if !self.sh.lock().providers.iter().any(|p| p.id == id) {
            return Err(fail(ErrorCode::NotFound, "provider"));
        }
        let secrets = self.sh.secrets.clone();
        let pid = id.clone();
        blocking(move || secrets.delete(secret_key(&pid))).await?.map_err(CoreError::from)?;
        self.sh.with(|st| {
            if let Some(p) = st.providers.iter_mut().find(|p| p.id == id) {
                p.has_key = false;
            }
            st.dirty.insert(DataChange::Providers);
        });
        Ok(())
    }

    pub async fn add_model(&self, id: String, input: ChatModelInput) -> CoreResult<ChatModel> {
        if input.name.trim().is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "模型名为空"));
        }
        self.sh.with(|st| {
            let mid = st.new_id("model");
            let p = st.providers.iter_mut().find(|p| p.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "provider"))?;
            let (ctx, out) = (input.context_window.unwrap_or(8192), input.max_output.unwrap_or(2048));
            let m = ChatModel { id: mid, name: input.name.trim().to_string(), context_window: ctx, max_output: out, is_builtin: false, fits_rag: ctx - out >= 6000 };
            p.models.push(m.clone());
            st.dirty.insert(DataChange::Providers);
            Ok(m)
        })
    }

    pub async fn update_model(&self, id: String, model_id: String, input: ChatModelInput) -> CoreResult<ChatModel> {
        self.sh.with(|st| {
            let p = st.providers.iter_mut().find(|p| p.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "provider"))?;
            let m = p.models.iter_mut().find(|m| m.id == model_id).ok_or_else(|| fail(ErrorCode::NotFound, "model"))?;
            if !m.is_builtin && !input.name.trim().is_empty() {
                m.name = input.name.trim().to_string();
            }
            if let Some(c) = input.context_window {
                m.context_window = c;
            }
            if let Some(o) = input.max_output {
                m.max_output = o;
            }
            m.fits_rag = m.context_window - m.max_output >= 6000;
            let m = m.clone();
            st.dirty.insert(DataChange::Providers);
            Ok(m)
        })
    }

    pub async fn remove_model(&self, id: String, model_id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let p = st.providers.iter_mut().find(|p| p.id == id).ok_or_else(|| fail(ErrorCode::NotFound, "provider"))?;
            let i = p.models.iter().position(|m| m.id == model_id).ok_or_else(|| fail(ErrorCode::NotFound, "model"))?;
            if p.models[i].is_builtin {
                return Err(fail(ErrorCode::NotAllowed, "内置厂商预置的模型不能删除"));
            }
            p.models.remove(i);
            if st.default_model.as_ref().map(|m| m.provider_id == id && m.model_id == model_id).unwrap_or(false) {
                st.default_model = None;
            }
            st.dirty.insert(DataChange::Providers);
            Ok(())
        })
    }

    /// 不需要先保存；连接本身的失败放在结果里，只有参数不合法时才抛出
    pub async fn test_connection(&self, test: ConnectionTest) -> CoreResult<ConnectionTestResult> {
        validate_url(&test.base_url)?;
        if test.model_name.trim().is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "模型名为空"));
        }
        let has_key = test.api_key.as_ref().map(|k| !k.trim().is_empty()).unwrap_or(false)
            || test.provider_id.as_ref().map(|id| self.sh.lock().providers.iter().any(|p| &p.id == id && p.has_key)).unwrap_or(false);
        tokio::time::sleep(Duration::from_millis(300).div_f32(self.sh.speed.max(0.01))).await;
        if !has_key {
            return Ok(ConnectionTestResult { ok: false, error: Some(ErrorInfo::new(ErrorCode::ApiKeyMissing, "没有 API Key")), latency_ms: None });
        }
        Ok(ConnectionTestResult { ok: true, error: None, latency_ms: Some(120) })
    }

    pub async fn default_model(&self) -> CoreResult<Option<ModelRef>> {
        Ok(self.sh.lock().default_model.clone())
    }

    pub async fn set_default_model(&self, model: ModelRef) -> CoreResult<()> {
        self.sh.with(|st| {
            if !st.providers.iter().any(|p| p.id == model.provider_id && p.models.iter().any(|m| m.id == model.model_id)) {
                return Err(fail(ErrorCode::ModelNotConfigured, "模型不存在"));
            }
            st.default_model = Some(model);
            st.dirty.insert(DataChange::Providers);
            Ok(())
        })
    }

    pub async fn privacy_notice_acknowledged(&self) -> CoreResult<bool> {
        Ok(self.sh.lock().privacy_ack)
    }

    pub async fn acknowledge_privacy_notice(&self) -> CoreResult<()> {
        self.sh.lock().privacy_ack = true;
        Ok(())
    }
}
