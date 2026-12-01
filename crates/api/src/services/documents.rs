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
    let base = name.rsplit('/').next().expect("split 总有第一段");
    if base.len() > 4 && base.as_bytes()[base.len() - 4..].eq_ignore_ascii_case(b".pdf") {
        base[..base.len() - 4].to_string()
    } else {
        base.to_string()
    }
}

/// 复制一个文件并去重；调用方负责 close
fn import_one(
    sh: &Arc<Shared>,
    file: &Arc<dyn FileSource>,
    rel: &str,
    group_id: &str,
    seq: usize,
) -> ImportOutcome {
    let token = file.persistent_token();
    let tmp = sh
        .data_dir
        .join("files")
        .join(format!("tmp-{seq}-{}.part", now_ms()));
    let mut outcome = (|| -> Result<ImportOutcome, ErrorInfo> {
        let mut out = std::fs::File::create(&tmp)
            .map_err(|e| ErrorInfo::new(ErrorCode::StorageFull, e.to_string()))?;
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
            out.write_all(&buf)
                .map_err(|e| ErrorInfo::new(ErrorCode::StorageFull, e.to_string()))?;
            size += buf.len() as i64;
        }
        drop(out);
        if !head.starts_with(b"%PDF-") {
            return Err(ErrorInfo::new(ErrorCode::NotPdf, "缺少 %PDF- 文件头"));
        }
        if sh.errors_scenario {
            let file_name = rel.rsplit('/').next().expect("split 总有第一段");
            if let Some(error) = crate::fake_errors::pdf(file_name) {
                return Err(error);
            }
        }
        let sha = format!("{:x}", hasher.finalize());
        let name = strip_pdf(&if rel.is_empty() {
            file.name()
        } else {
            rel.to_string()
        });
        Ok(sh.with(|st| {
            if let Some(d) = st.docs.iter().find(|d| d.sha == sha) {
                return ImportOutcome::Skipped {
                    existing_doc_id: d.id.clone(),
                    existing_name: d.name.clone(),
                };
            }
            let id = st.new_id("doc");
            let rel_path = format!("files/{id}.pdf");
            if std::fs::rename(&tmp, sh.data_dir.join(&rel_path)).is_err() {
                return ImportOutcome::Failed {
                    error: ErrorInfo::new(ErrorCode::StorageFull, "rename"),
                };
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
    // 成功时临时文件已移走；创建失败时它尚不存在。
    if let Err(error) = std::fs::remove_file(&tmp) {
        if error.kind() != std::io::ErrorKind::NotFound {
            outcome = Err(ErrorInfo::new(
                ErrorCode::Internal,
                format!("清理导入临时文件失败：{:?}", error.kind()),
            ));
        }
    }
    if let Some(t) = token {
        sh.resolver.release(t);
    }
    match outcome {
        Ok(outcome) => outcome,
        Err(error) => ImportOutcome::Failed { error },
    }
}

fn run_import(sh: Arc<Shared>, job_id: String, group_id: String, input: ImportInput) {
    // 列出要处理的条目
    let mut folder: Option<Arc<dyn FolderSource>> = None;
    let entries: Vec<(String, Src)> = match input {
        ImportInput::Files(files) => files
            .into_iter()
            .map(|f| (f.name(), Src::Ready(f)))
            .collect(),
        ImportInput::Folder(f) => {
            let list = f.list_entries();
            folder = Some(f);
            match list {
                Ok(v) => v
                    .into_iter()
                    .map(|e| (e.relative_path.clone(), Src::Folder(e.relative_path)))
                    .collect(),
                Err(e) => {
                    sh.with(|st| {
                        let i = st
                            .job_idx(&job_id)
                            .expect("导入线程存活期间任务记录不会删除");
                        st.jobs[i].result = Some(JobResult::Import { items: vec![] });
                        st.set_job_state(i, JobState::Failed { error: info_of(e) });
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
        let i = st
            .job_idx(&job_id)
            .expect("导入线程存活期间任务记录不会删除");
        st.set_progress(i, 0, total);
    });
    let mut items: Vec<ImportItem> = vec![];
    for (n, (rel, src)) in entries.into_iter().enumerate() {
        // 后台时暂停，已取消时不再处理
        let cancelled = loop {
            let (bg, cancelled) = {
                let st = sh.lock();
                let i = st
                    .job_idx(&job_id)
                    .expect("导入线程存活期间任务记录不会删除");
                (st.background, st.jobs[i].info.state == JobState::Cancelled)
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
            items.push(ImportItem {
                relative_path: rel,
                outcome: ImportOutcome::NotProcessed,
            });
            continue;
        }
        sh.with(|st| {
            let i = st
                .job_idx(&job_id)
                .expect("导入线程存活期间任务记录不会删除");
            st.set_job_state(i, JobState::Running);
        });
        let file = match src {
            Src::Ready(f) => Ok(f),
            Src::Folder(p) => folder
                .as_ref()
                .expect("folder")
                .open_file(p)
                .map_err(info_of),
        };
        let outcome = match file {
            Ok(f) => {
                let o = import_one(&sh, &f, &rel, &group_id, n);
                f.close(); // 每个 FileSource 恰好关闭一次
                o
            }
            Err(error) => ImportOutcome::Failed { error },
        };
        let item = ImportItem {
            relative_path: rel,
            outcome,
        };
        items.push(item.clone());
        sh.with(|st| {
            let i = st
                .job_idx(&job_id)
                .expect("导入线程存活期间任务记录不会删除");
            st.send_job_event(i, JobEvent::ImportItemDone { item });
            st.set_progress(i, n as i64 + 1, total);
            st.dirty.extend([DataChange::Documents, DataChange::Groups]);
        });
        std::thread::sleep(Duration::from_millis(60).div_f32(sh.speed));
    }
    if let Some(f) = folder {
        f.close();
    }
    sh.with(|st| {
        let i = st
            .job_idx(&job_id)
            .expect("导入线程存活期间任务记录不会删除");
        st.jobs[i].result = Some(JobResult::Import { items });
        if st.jobs[i].info.state != JobState::Cancelled {
            st.set_job_state(i, JobState::Completed);
        }
        st.dirty.extend([DataChange::Documents, DataChange::Groups]);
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
        let job = self.start_import(group_id, ImportInput::Files(files))?;
        Ok(job)
    }

    pub async fn import_folder(
        &self,
        folder: Arc<dyn FolderSource>,
        group_id: String,
    ) -> CoreResult<String> {
        self.start_import(group_id, ImportInput::Folder(folder))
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
        self.sh.with(|st| {
            for id in &ids {
                st.doc_idx(id)
                    .ok_or_else(|| fail(ErrorCode::NotFound, "document"))?;
            }
            for id in &ids {
                let i = st.doc_idx(id).expect("删除前已验证文档存在，且持有状态锁");
                let path = &st.docs[i].path;
                // 默认场景的文档共用示例 PDF，不属于导入的私有副本。
                if path.starts_with("files/") {
                    std::fs::remove_file(self.sh.data_dir.join(path)).map_err(|error| {
                        fail(
                            ErrorCode::Internal,
                            format!("删除 PDF 副本失败：{:?}", error.kind()),
                        )
                    })?;
                }
                remove_docs(st, std::slice::from_ref(id));
            }
            Ok(())
        })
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
    fn start_import(&self, group_id: String, input: ImportInput) -> CoreResult<String> {
        let id = self.sh.with(|st| {
            if !st.groups.iter().any(|g| g.id == group_id) {
                return Err(fail(ErrorCode::NotFound, "group"));
            }
            Ok(st.add_job(
                JobKind::Import {
                    group_id: group_id.clone(),
                },
                0,
                ProgressUnit::Files,
            ))
        })?;
        let (sh, job) = (self.sh.clone(), id.clone());
        runtime().spawn_blocking(move || run_import(sh, job, group_id, input));
        Ok(id)
    }
}
