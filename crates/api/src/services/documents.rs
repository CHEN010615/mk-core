#[derive(uniffi::Object)]
pub struct DocumentService {
    sh: Arc<Shared>,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
pub(crate) struct ImportCheckpoint {
    source: ImportSource,
    items: Vec<ImportItem>,
    pub(crate) cancel_requested: bool,
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
enum ImportSource {
    Files(Vec<ImportFile>),
    Folder {
        name: String,
        token: Option<String>,
        entries: Option<Vec<String>>,
    },
}

#[derive(Clone, serde::Serialize, serde::Deserialize)]
struct ImportFile {
    name: String,
    token: Option<String>,
}

pub(crate) struct OpenFile {
    source: Arc<dyn FileSource>,
    resumed: bool,
}
impl Drop for OpenFile {
    fn drop(&mut self) {
        self.source.finish();
    }
}

pub(crate) struct OpenFolder(Arc<dyn FolderSource>);
impl Drop for OpenFolder {
    fn drop(&mut self) {
        self.0.finish();
    }
}

#[derive(Clone)]
pub(crate) enum LiveImport {
    Files(std::collections::VecDeque<Arc<OpenFile>>),
    Folder(Option<Arc<OpenFolder>>, bool),
}

impl LiveImport {
    fn prepare(input: ImportInput) -> (ImportCheckpoint, Self, usize) {
        let (source, live, total) = match input {
            ImportInput::Files(files) => {
                let dest = files
                    .iter()
                    .map(|file| ImportFile {
                        name: file.name(),
                        token: file.persistent_token(),
                    })
                    .collect();
                let total = files.len();
                let live = files
                    .into_iter()
                    .map(|source| {
                        Arc::new(OpenFile {
                            source,
                            resumed: false,
                        })
                    })
                    .collect();
                (ImportSource::Files(dest), Self::Files(live), total)
            }
            ImportInput::Folder(folder) => (
                ImportSource::Folder {
                    name: folder.name(),
                    token: folder.persistent_token(),
                    entries: None,
                },
                Self::Folder(Some(Arc::new(OpenFolder(folder))), false),
                0,
            ),
        };
        (
            ImportCheckpoint {
                source,
                items: vec![],
                cancel_requested: false,
            },
            live,
            total,
        )
    }
}

enum ImportInput {
    Files(Vec<Arc<dyn FileSource>>),
    Folder(Arc<dyn FolderSource>),
}

fn strip_pdf(name: &str) -> String {
    let base = name.rsplit('/').next().expect("split 总有第一段");
    if base.len() > 4 && base.as_bytes()[base.len() - 4..].eq_ignore_ascii_case(b".pdf") {
        base[..base.len() - 4].to_string()
    } else {
        base.to_string()
    }
}

fn read_pdf(
    sh: &Shared,
    job_index: usize,
    file: &OpenFile,
    rel: &str,
    tmp: &std::path::Path,
) -> Result<Option<(String, i64)>, ErrorInfo> {
    let io_error = |error: std::io::Error| {
        ErrorInfo::new(
            ErrorCode::StorageFull,
            format!("复制 PDF 失败：{:?}", error.kind()),
        )
    };
    let mut out = std::fs::File::create(tmp).map_err(io_error)?;
    let mut hasher = Sha256::new();
    let (mut size, mut head) = (0_i64, Vec::<u8>::new());
    loop {
        if import_cancelled(&sh.lock().jobs[job_index]) {
            return Err(ErrorInfo::new(ErrorCode::Cancelled, "复制时取消导入"));
        }
        let bytes = match file.source.read(1 << 20) {
            Ok(bytes) => bytes,
            // 适配器可能到第一次 read 才取得访问权限（§13.2）。
            Err(_) if file.resumed && size == 0 => return Ok(None),
            Err(error) => return Err(info_of(error)),
        };
        if bytes.is_empty() {
            break;
        }
        if head.len() < 5 {
            head.extend(bytes.iter().take(5 - head.len()));
        }
        hasher.update(&bytes);
        out.write_all(&bytes).map_err(io_error)?;
        size += bytes.len() as i64;
    }
    if !head.starts_with(b"%PDF-") {
        return Err(ErrorInfo::new(ErrorCode::NotPdf, "缺少 %PDF- 文件头"));
    }
    if sh.errors_scenario {
        let file_name = rel.rsplit('/').next().expect("split 总有第一段");
        if let Some(error) = crate::fake_errors::pdf(file_name) {
            return Err(error);
        }
    }
    Ok(Some((format!("{:x}", hasher.finalize()), size)))
}

fn finish_import(st: &mut State, i: usize, state: JobState) {
    let pending = st.jobs[i].import.take().expect("结束前存在导入记录");
    st.jobs[i].result = Some(JobResult::Import {
        items: pending.items,
    });
    st.set_job_state(i, state);
}

fn remove_part(path: &std::path::Path) -> CoreResult<()> {
    match std::fs::remove_file(path) {
        Ok(()) => Ok(()),
        // 成功导入已移动暂存文件；创建失败时暂存文件可能不存在。
        Err(error) if error.kind() == std::io::ErrorKind::NotFound => Ok(()),
        Err(error) => Err(fail(
            ErrorCode::Internal,
            format!("清理导入暂存文件失败：{:?}", error.kind()),
        )),
    }
}

fn copy_import_file(
    sh: &Arc<Shared>,
    i: usize,
    job_id: &str,
    group_id: &str,
    name: String,
    source: Result<Option<Arc<OpenFile>>, AdapterError>,
    token: Option<String>,
) -> CoreResult<()> {
    // 同一文件重启后重新从头读，覆盖未完成的暂存副本。
    let tmp = sh.data_dir.join("files").join(format!("{job_id}.part"));
    let (file, staged) = match source {
        Ok(Some(file)) => {
            let staged = read_pdf(sh, i, &file, &name, &tmp);
            (Some(file), staged)
        }
        Ok(None) => (None, Ok(None)),
        Err(error) => (None, Err(info_of(error))),
    };
    let mut moved = None;
    let committed = sh.with(|st| {
        let job = &st.jobs[i];
        let cancelled = import_cancelled(job);
        let outcome = if cancelled {
            ImportOutcome::Failed {
                error: ErrorInfo::new(ErrorCode::Cancelled, "复制时取消导入"),
            }
        } else {
            match staged {
                Ok(None) => ImportOutcome::Interrupted,
                Err(error) => ImportOutcome::Failed { error },
                Ok(Some((sha, size))) => {
                    if let Some(doc) = st.docs.iter().find(|doc| doc.sha == sha) {
                        ImportOutcome::Skipped {
                            existing_doc_id: doc.id.clone(),
                            existing_name: doc.name.clone(),
                        }
                    } else {
                        let id = st.new_id("doc");
                        let path = format!("files/{id}.pdf");
                        let dest = sh.data_dir.join(&path);
                        match std::fs::rename(&tmp, &dest) {
                            Err(error) => ImportOutcome::Failed {
                                error: ErrorInfo::new(
                                    ErrorCode::StorageFull,
                                    format!("移动 PDF 失败：{:?}", error.kind()),
                                ),
                            },
                            Ok(()) => {
                                moved = Some(dest);
                                let group = if st.groups.iter().any(|group| group.id == group_id) {
                                    group_id
                                } else {
                                    DEFAULT_GROUP_ID
                                };
                                st.docs.push(DocRec {
                                    id: id.clone(),
                                    name: strip_pdf(&name),
                                    group_id: group.into(),
                                    page_count: 10,
                                    file_size: size,
                                    imported_at: now_ms(),
                                    emb: EmbeddingState::NotEmbedded,
                                    sha,
                                    path,
                                    pool_offset: st.docs.len(),
                                    switched: false,
                                });
                                ImportOutcome::Imported { doc_id: id }
                            }
                        }
                    }
                }
            }
        };
        remove_part(&tmp)?;
        record_import_item(
            st,
            i,
            ImportItem {
                relative_path: name,
                outcome,
            },
        );
        Ok(())
    });
    if let Err(error) = committed {
        if let Some(dest) = moved {
            std::fs::remove_file(dest).map_err(|e| {
                fail(
                    ErrorCode::Internal,
                    format!("撤回 PDF 副本失败：{:?}", e.kind()),
                )
            })?;
        }
        return Err(error);
    }
    drop(file);
    if let Some(token) = token {
        sh.resolver.release(token);
    }
    Ok(())
}

fn record_import_item(st: &mut State, i: usize, item: ImportItem) {
    let job = &mut st.jobs[i];
    if let Some(LiveImport::Files(files)) = &mut job.live_import {
        files.pop_front().expect("每个待处理文件对应一个实时来源");
    }
    let pending = job.import.as_mut().expect("任务处理中存在导入记录");
    pending.items.push(item.clone());
    let done = pending.items.len() as i64;
    st.send_job_event(i, JobEvent::ImportItemDone { item });
    st.set_progress(i, done, st.jobs[i].info.progress.total);
    st.dirty.extend([DataChange::Documents, DataChange::Groups]);
}

enum ImportStep {
    ListFolder,
    File(ImportFile, Option<Arc<OpenFile>>),
    FolderFile(String),
    Finish(JobState),
}

impl ImportCheckpoint {
    fn next(&self, job: &JobRec) -> ImportStep {
        if self.cancel_requested {
            return ImportStep::Finish(JobState::Cancelled);
        }
        let n = self.items.len();
        match &self.source {
            ImportSource::Files(files) => files.get(n).map(|file| {
                let opened = match &job.live_import {
                    Some(LiveImport::Files(opened)) => {
                        Some(opened.front().expect("待处理文件有对应来源").clone())
                    }
                    None => None,
                    Some(LiveImport::Folder(..)) => unreachable!("文件任务只能持有文件来源"),
                };
                ImportStep::File(file.clone(), opened)
            }),
            ImportSource::Folder { entries: None, .. } => return ImportStep::ListFolder,
            ImportSource::Folder {
                entries: Some(entries),
                ..
            } => entries.get(n).cloned().map(ImportStep::FolderFile),
        }
        .unwrap_or(ImportStep::Finish(JobState::Completed))
    }

    pub(crate) fn valid(&self, progress: &JobProgress) -> bool {
        let paths: Vec<_> = match &self.source {
            ImportSource::Files(files) => files.iter().map(|file| file.name.as_str()).collect(),
            ImportSource::Folder {
                entries: Some(entries),
                ..
            } => entries.iter().map(String::as_str).collect(),
            ImportSource::Folder { entries: None, .. } => vec![],
        };
        progress.total == paths.len() as i64
            && progress.done == self.items.len() as i64
            && self.items.len() <= paths.len()
            && self
                .items
                .iter()
                .zip(paths)
                .all(|(item, path)| item.relative_path == path)
    }

    pub(crate) fn remaining_tokens(&self) -> Vec<String> {
        match &self.source {
            ImportSource::Files(files) => files[self.items.len()..]
                .iter()
                .filter_map(|file| file.token.clone())
                .collect(),
            ImportSource::Folder { token, .. } => token.iter().cloned().collect(),
        }
    }

    fn cancel_remaining(&mut self) {
        let count = self.items.len();
        let names: Vec<String> = match &self.source {
            ImportSource::Files(files) => files[count..]
                .iter()
                .map(|file| file.name.clone())
                .collect(),
            ImportSource::Folder {
                name,
                entries: None,
                ..
            } => vec![name.clone()],
            ImportSource::Folder {
                entries: Some(entries),
                ..
            } => entries[count..].to_vec(),
        };
        self.items
            .extend(names.into_iter().map(|relative_path| ImportItem {
                relative_path,
                outcome: ImportOutcome::NotProcessed,
            }));
    }
}

fn import_cancelled(job: &JobRec) -> bool {
    job.import
        .as_ref()
        .is_some_and(|pending| pending.cancel_requested)
}

fn folder_for_step(
    sh: &Arc<Shared>,
    i: usize,
    token: Option<&str>,
) -> (Option<Arc<OpenFolder>>, bool) {
    match &sh.lock().jobs[i].live_import {
        Some(LiveImport::Folder(folder, resumed)) => return (folder.clone(), *resumed),
        None => {}
        Some(LiveImport::Files(_)) => unreachable!("文件夹任务只能持有文件夹来源"),
    }
    // 只有重启后才重新解析令牌，恢复失败不能假装成空目录。
    let reopened = token.and_then(|token| {
        sh.resolver
            .resolve_folder(token.into())
            .ok()
            .map(|folder| Arc::new(OpenFolder(folder)))
    });
    sh.lock().jobs[i].live_import = Some(LiveImport::Folder(reopened.clone(), true));
    (reopened, true)
}

fn process_import_step(
    sh: &Arc<Shared>,
    i: usize,
    group: &str,
    job_id: &str,
    step: ImportStep,
) -> CoreResult<()> {
    match step {
        ImportStep::File(file, opened) => {
            let source = opened.or_else(|| {
                file.token.as_ref().and_then(|token| {
                    sh.resolver.resolve_file(token.clone()).ok().map(|source| {
                        Arc::new(OpenFile {
                            source,
                            resumed: true,
                        })
                    })
                })
            });
            copy_import_file(sh, i, job_id, group, file.name, Ok(source), file.token)
        }
        ImportStep::ListFolder | ImportStep::FolderFile(_) => {
            let (name, token) = {
                let st = sh.lock();
                let pending = st.jobs[i].import.as_ref().expect("正在处理的导入任务存在");
                let ImportSource::Folder { name, token, .. } = &pending.source else {
                    unreachable!("必须是文件夹任务")
                };
                (name.clone(), token.clone())
            };
            let (folder, resumed) = folder_for_step(sh, i, token.as_deref());
            match step {
                ImportStep::FolderFile(path) => {
                    let source = folder
                        .map(|folder| {
                            folder
                                .0
                                .open_file(path.clone())
                                .map(|source| Arc::new(OpenFile { source, resumed }))
                        })
                        .transpose();
                    // 重开的目录可能仍在，但其未复制的子文件已失效。
                    let source = match source {
                        Err(_) if resumed => Ok(None),
                        source => source,
                    };
                    copy_import_file(sh, i, job_id, group, path, source, None)
                }
                ImportStep::ListFolder => {
                    let entries = folder
                        .as_ref()
                        .map(|folder| folder.0.list_entries())
                        .transpose();
                    let entries = match entries {
                        Err(_) if resumed => Ok(None),
                        entries => entries,
                    };
                    let (live, terminal) = sh.with(|st| {
                        let pending = st.jobs[i].import.as_mut().expect("正在处理的导入任务存在");
                        let ImportSource::Folder { entries: paths, .. } = &mut pending.source
                        else {
                            unreachable!("必须是文件夹任务")
                        };
                        let terminal = match entries {
                            Ok(Some(entries)) => {
                                let paths = paths.insert(
                                    entries
                                        .into_iter()
                                        .map(|entry| entry.relative_path)
                                        .collect(),
                                );
                                let total = paths.len() as i64;
                                st.set_progress(i, 0, total);
                                return Ok((None, false));
                            }
                            Ok(None) => {
                                pending.items.push(ImportItem {
                                    relative_path: name,
                                    outcome: ImportOutcome::Interrupted,
                                });
                                JobState::Completed
                            }
                            Err(error) => JobState::Failed {
                                error: info_of(error),
                            },
                        };
                        let live = st.jobs[i].live_import.take();
                        let state = if import_cancelled(&st.jobs[i]) {
                            JobState::Cancelled
                        } else {
                            terminal
                        };
                        finish_import(st, i, state);
                        Ok((live, true))
                    })?;
                    if terminal {
                        drop(live);
                        drop(folder);
                        if let Some(token) = token {
                            sh.resolver.release(token);
                        }
                    }
                    Ok(())
                }
                _ => unreachable!("只处理文件夹步骤"),
            }
        }
        ImportStep::Finish(state) => {
            let (live, tokens) = sh.with(|st| {
                let job = &mut st.jobs[i];
                let pending = job.import.as_mut().expect("结束前存在导入记录");
                let tokens = pending.remaining_tokens();
                let state = if pending.cancel_requested {
                    JobState::Cancelled
                } else {
                    state
                };
                if state == JobState::Cancelled {
                    pending.cancel_remaining();
                }
                let live = job.live_import.take();
                finish_import(st, i, state);
                Ok((live, tokens))
            })?;
            drop(live);
            for token in tokens {
                sh.resolver.release(token);
            }
            Ok(())
        }
    }
}

fn ensure_import_worker(sh: &Arc<Shared>) {
    {
        let mut st = sh.lock();
        if st.import_worker_running
            || !st
                .jobs
                .iter()
                .any(|job| job.import.is_some() && (!st.background || import_cancelled(job)))
        {
            return;
        }
        st.import_worker_running = true;
    }
    let weak = Arc::downgrade(sh);
    runtime().spawn_blocking(move || 'worker: loop {
        let delay = {
            let Some(sh) = weak.upgrade() else { return };
            let work = {
                let mut st = sh.lock();
                let Some(i) = st.jobs.iter().position(|job| {
                    job.import.is_some() && (!st.background || import_cancelled(job))
                }) else {
                    st.import_worker_running = false;
                    break 'worker;
                };
                let job = &st.jobs[i];
                let JobKind::Import { group_id } = &job.info.kind else {
                    unreachable!("导入记录只能属于导入任务")
                };
                let step = job
                    .import
                    .as_ref()
                    .expect("筛选时已确认导入记录存在")
                    .next(job);
                (i, job.info.id.clone(), group_id.clone(), step)
            };
            let (i, job_id, group, mut step) = work;
            let result = sh
                .with(|st| {
                    if import_cancelled(&st.jobs[i]) {
                        step = ImportStep::Finish(JobState::Cancelled);
                    } else if st.background {
                        return Ok(false);
                    } else {
                        st.set_job_state(i, JobState::Running);
                    }
                    st.import_in_flight = true;
                    Ok(true)
                })
                .and_then(|proceed| {
                    if proceed {
                        process_import_step(&sh, i, &group, &job_id, step)
                    } else {
                        Ok(())
                    }
                });
            if let Err(CoreError::Failure { info }) = result {
                let live = {
                    let mut st = sh.lock();
                    let live = st.jobs[i].live_import.take();
                    finish_import(&mut st, i, JobState::Failed { error: info });
                    st.dispatch_job_events();
                    live
                };
                drop(live);
                sh.notify(DataChange::Jobs);
            }
            sh.lock().import_in_flight = false;
            sh.import_idle.notify_waiters();
            Duration::from_millis(60).div_f32(sh.speed)
        };
        std::thread::sleep(delay);
    });
}

fn remove_docs(st: &mut State, ids: &[String]) {
    let removed: HashSet<&String> = ids.iter().collect();
    st.docs.retain(|doc| !removed.contains(&doc.id));
    for l in st.libs.iter_mut() {
        l.members.retain(|m| !removed.contains(m));
    }
    for j in st.jobs.iter_mut() {
        let before = j.embed_queue.len();
        j.embed_queue.retain(|d| !removed.contains(d));
        let dropped = (before - j.embed_queue.len()) as i64;
        if dropped > 0 {
            j.info.progress.total =
                (j.info.progress.total - dropped * CHUNKS_PER_DOC as i64).max(j.info.progress.done);
        }
    }
    for c in st.chats.iter_mut() {
        for t in c.turns.iter_mut() {
            for ci in t.citations.iter_mut() {
                if ci
                    .source
                    .as_ref()
                    .is_some_and(|h| removed.contains(&h.doc_id))
                {
                    ci.source = None;
                }
            }
        }
    }
    for s in st.searches.iter_mut() {
        for h in s.hits.iter_mut() {
            if h.as_ref().is_some_and(|h| removed.contains(&h.doc_id)) {
                *h = None;
            }
        }
    }
    st.dirty.extend([
        DataChange::Documents,
        DataChange::Groups,
        DataChange::Libraries,
        DataChange::History,
    ]);
}

#[uniffi::export(async_runtime = "tokio")]
impl DocumentService {
    /// 立即返回导入任务的 ID（§3.2）
    pub async fn import_files(
        &self,
        files: Vec<Arc<dyn FileSource>>,
        group_id: String,
    ) -> CoreResult<String> {
        if files.is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "files 为空"));
        }
        self.start_import(group_id, ImportInput::Files(files)).await
    }

    pub async fn import_folder(
        &self,
        folder: Arc<dyn FolderSource>,
        group_id: String,
    ) -> CoreResult<String> {
        self.start_import(group_id, ImportInput::Folder(folder))
            .await
    }

    pub async fn list_documents(
        &self,
        query: DocumentQuery,
        page: PageRequest,
    ) -> CoreResult<DocumentPage> {
        let page = ValidPage::try_from(page)?;
        let st = self.sh.lock();
        let needle = query.name_contains.as_ref().map(|s| s.to_lowercase());
        let mut docs: Vec<&DocRec> = st
            .docs
            .iter()
            .filter(|d| query.group_id.as_ref().is_none_or(|g| &d.group_id == g))
            .filter(|d| {
                needle
                    .as_ref()
                    .is_none_or(|n| d.name.to_lowercase().contains(n))
            })
            .collect();
        match query.sort {
            DocumentSort::ImportedAtDesc => docs.sort_by_key(|a| std::cmp::Reverse(a.imported_at)),
            DocumentSort::ImportedAtAsc => docs.sort_by_key(|a| a.imported_at),
            DocumentSort::NameAsc => docs.sort_by(|a, b| a.name.cmp(&b.name)),
            DocumentSort::NameDesc => docs.sort_by(|a, b| b.name.cmp(&a.name)),
        }
        let all: Vec<Document> = docs.into_iter().map(|d| st.document(d)).collect();
        let (items, next_cursor) = page_of(all, page);
        Ok(DocumentPage { items, next_cursor })
    }

    pub async fn get_document(&self, id: String) -> CoreResult<Document> {
        let st = self.sh.lock();
        let i = st
            .doc_idx(&id)
            .ok_or_else(|| fail(ErrorCode::NotFound, "document"))?;
        Ok(st.document(&st.docs[i]))
    }

    pub async fn rename_document(&self, id: String, name: String) -> CoreResult<Document> {
        let Name(name) = Name::document(name)?;
        self.sh.with(|st| {
            let i = st
                .doc_idx(&id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "document"))?;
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
                let i = st
                    .doc_idx(id)
                    .ok_or_else(|| fail(ErrorCode::NotFound, "document"))?;
                st.docs[i].group_id = group_id.clone();
            }
            st.dirty.extend([DataChange::Documents, DataChange::Groups]);
            Ok(())
        })
    }

    pub async fn delete_documents(&self, ids: Vec<String>) -> CoreResult<()> {
        let ids = unique(ids);
        let io_error = |error: std::io::Error| {
            fail(
                ErrorCode::Internal,
                format!("删除 PDF 副本失败：{:?}", error.kind()),
            )
        };
        let mut staged = Vec::new();
        let result = self.sh.with(|st| {
            for id in &ids {
                st.doc_idx(id)
                    .ok_or_else(|| fail(ErrorCode::NotFound, "document"))?;
            }
            for id in &ids {
                let i = st.doc_idx(id).expect("删除前已验证文档存在，且持有状态锁");
                let path = &st.docs[i].path;
                // 默认场景的文档共用示例 PDF，不属于导入的私有副本。
                if path.starts_with("files/") {
                    let path = self.sh.data_dir.join(path);
                    if self.sh.persist {
                        // 快照失败时还可以恢复副本。快照成功后再释放磁盘空间。
                        if !std::fs::symlink_metadata(&path)
                            .map_err(io_error)?
                            .is_file()
                        {
                            return Err(fail(ErrorCode::Internal, "PDF 副本不是普通文件"));
                        }
                        let pending = crate::persist::staged_deletion(&path);
                        std::fs::rename(&path, &pending).map_err(io_error)?;
                        staged.push((path, pending));
                    } else {
                        std::fs::remove_file(path).map_err(io_error)?;
                    }
                }
                remove_docs(st, std::slice::from_ref(id));
            }
            Ok(())
        });
        for (path, pending) in staged {
            if result.is_ok() {
                std::fs::remove_file(pending).map_err(io_error)?;
            } else {
                std::fs::rename(pending, path).map_err(io_error)?;
            }
        }
        result
    }

    /// PDF 副本在 data_dir 里的绝对路径；App 只能读取
    pub async fn pdf_file_path(&self, id: String) -> CoreResult<String> {
        let st = self.sh.lock();
        let i = st
            .doc_idx(&id)
            .ok_or_else(|| fail(ErrorCode::NotFound, "document"))?;
        Ok(self
            .sh
            .data_dir
            .join(&st.docs[i].path)
            .to_string_lossy()
            .into_owned())
    }
}

impl DocumentService {
    async fn start_import(&self, group_id: String, input: ImportInput) -> CoreResult<String> {
        let sh = self.sh.clone();
        let id = blocking(move || {
            let (pending, live, total) = LiveImport::prepare(input);
            let result = sh.with(|st| {
                if !st.groups.iter().any(|g| g.id == group_id) {
                    return Err(fail(ErrorCode::NotFound, "group"));
                }
                let id = st.add_job(
                    JobKind::Import { group_id },
                    total as i64,
                    ProgressUnit::Files,
                );
                let i = st.job_idx(&id).expect("已创建的导入任务存在");
                st.jobs[i].import = Some(pending.clone());
                st.jobs[i].live_import = Some(live.clone());
                Ok(id)
            });
            if result.is_err() {
                drop(live);
                for token in pending.remaining_tokens() {
                    sh.resolver.release(token);
                }
            }
            result
        })
        .await?;
        ensure_import_worker(&self.sh);
        Ok(id)
    }
}
