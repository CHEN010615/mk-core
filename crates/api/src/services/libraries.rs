#[derive(uniffi::Object)]
pub struct VectorLibraryService {
    sh: Arc<Shared>,
}

fn expand(st: &State, selection: &[MemberSelection]) -> CoreResult<Vec<String>> {
    let mut out = vec![];
    for s in selection {
        match s {
            MemberSelection::Document { id } => {
                st.doc_idx(id)
                    .ok_or_else(|| fail(ErrorCode::NotFound, "document"))?;
                out.push(id.clone());
            }
            MemberSelection::Group { id } => {
                if !st.groups.iter().any(|g| &g.id == id) {
                    return Err(fail(ErrorCode::NotFound, "group"));
                }
                out.extend(
                    st.docs
                        .iter()
                        .filter(|d| &d.group_id == id)
                        .map(|d| d.id.clone()),
                );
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
        v.sort_by_key(|a| std::cmp::Reverse(a.updated_at));
        Ok(v)
    }

    pub async fn get_library(&self, id: String) -> CoreResult<LibraryDetail> {
        let st = self.sh.lock();
        let l = &st.libs[st
            .lib_idx(&id)
            .ok_or_else(|| fail(ErrorCode::NotFound, "library"))?];
        let mut members: Vec<LibraryMember> = l
            .members
            .iter()
            .map(|m| st.doc_idx(m).expect("向量库成员必然引用现存文档"))
            .map(|i| LibraryMember {
                doc_id: st.docs[i].id.clone(),
                name: st.docs[i].name.clone(),
                embedding: st.docs[i].emb.clone(),
            })
            .collect();
        members.sort_by(|a, b| a.name.cmp(&b.name));
        Ok(LibraryDetail {
            summary: st.library_summary(l),
            members,
        })
    }

    pub async fn create_library(
        &self,
        name: String,
        selection: Vec<MemberSelection>,
    ) -> CoreResult<MembershipChange> {
        let Name(name) = Name::try_from(name)?;
        let change = self.sh.with(|st| {
            let docs = expand(st, &selection)?;
            if docs.is_empty() {
                return Err(fail(ErrorCode::InvalidArgument, "selection 展开后为空"));
            }
            if st.libs.iter().any(|l| l.name == name) {
                return Err(fail(ErrorCode::NameConflict, "向量库重名"));
            }
            let id = st.new_id("lib");
            let now = now_ms();
            st.libs.push(LibRec {
                id: id.clone(),
                name,
                members: docs.clone(),
                created_at: now,
                updated_at: now,
            });
            let (download_job, embed_job) = st.request_embed(&docs, self.sh.errors_scenario);
            st.dirty.insert(DataChange::Libraries);
            let l = st.libs.last().expect("刚加入的向量库必然存在");
            Ok::<_, CoreError>(MembershipChange {
                library: st.library_summary(l),
                download_job,
                embed_job,
            })
        })?;
        self.sh.ensure_worker();
        Ok(change)
    }

    pub async fn add_members(
        &self,
        id: String,
        selection: Vec<MemberSelection>,
    ) -> CoreResult<MembershipChange> {
        let change = self.sh.with(|st| {
            let li = st
                .lib_idx(&id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
            let docs = expand(st, &selection)?;
            for d in &docs {
                if !st.libs[li].members.contains(d) {
                    st.libs[li].members.push(d.clone());
                }
            }
            st.libs[li].updated_at = now_ms();
            let (download_job, embed_job) = st.request_embed(&docs, self.sh.errors_scenario);
            st.dirty.insert(DataChange::Libraries);
            Ok::<_, CoreError>(MembershipChange {
                library: st.library_summary(&st.libs[li]),
                download_job,
                embed_job,
            })
        })?;
        self.sh.ensure_worker();
        Ok(change)
    }

    pub async fn remove_members(
        &self,
        id: String,
        doc_ids: Vec<String>,
    ) -> CoreResult<LibrarySummary> {
        self.sh.with(|st| {
            let li = st
                .lib_idx(&id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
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
                            j.info.progress.total = (j.info.progress.total - CHUNKS_PER_DOC as i64)
                                .max(j.info.progress.done);
                            in_queue = true;
                        }
                    }
                }
                if in_queue {
                    let i = st
                        .doc_idx(d)
                        .expect("队列仅引用现存文档，删除文档时同步移出队列");
                    st.docs[i].emb = EmbeddingState::NotEmbedded;
                }
            }
            st.dirty
                .extend([DataChange::Libraries, DataChange::Documents]);
            Ok(st.library_summary(&st.libs[li]))
        })
    }

    pub async fn rename_library(&self, id: String, name: String) -> CoreResult<LibrarySummary> {
        let Name(name) = Name::try_from(name)?;
        self.sh.with(|st| {
            let li = st
                .lib_idx(&id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
            if st.libs.iter().any(|l| l.name == name && l.id != id) {
                return Err(fail(ErrorCode::NameConflict, "向量库重名"));
            }
            st.libs[li].name = name.clone();
            st.libs[li].updated_at = now_ms();
            for c in st
                .chats
                .iter_mut()
                .filter(|c| c.library_id.as_deref() == Some(&id))
            {
                c.library_name = name.clone();
            }
            st.dirty
                .extend([DataChange::Libraries, DataChange::History]);
            Ok(st.library_summary(&st.libs[li]))
        })
    }

    /// 只改成员表，不删除向量；对话变为只读
    pub async fn delete_library(&self, id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let li = st
                .lib_idx(&id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
            st.libs.remove(li);
            for c in st
                .chats
                .iter_mut()
                .filter(|c| c.library_id.as_deref() == Some(&id))
            {
                c.library_id = None;
            }
            st.dirty
                .extend([DataChange::Libraries, DataChange::History]);
            Ok(())
        })
    }

    pub async fn retry_failed(&self, id: String) -> CoreResult<MembershipChange> {
        let change = self.sh.with(|st| {
            let li = st
                .lib_idx(&id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
            let failed: Vec<String> = st.libs[li]
                .members
                .iter()
                .filter(|m| {
                    matches!(
                        st.docs[st.doc_idx(m).expect("向量库成员必然引用现存文档")].emb,
                        EmbeddingState::Failed { .. }
                    )
                })
                .cloned()
                .collect();
            let (download_job, embed_job) = st.request_embed(&failed, self.sh.errors_scenario);
            Ok::<_, CoreError>(MembershipChange {
                library: st.library_summary(&st.libs[li]),
                download_job,
                embed_job,
            })
        })?;
        self.sh.ensure_worker();
        Ok(change)
    }
}
