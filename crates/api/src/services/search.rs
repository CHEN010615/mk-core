#[derive(uniffi::Object)]
pub struct SearchService {
    sh: Arc<Shared>,
}

#[uniffi::export(async_runtime = "tokio")]
impl SearchService {
    pub async fn search(
        &self,
        library_id: String,
        query: String,
        limit: i32,
    ) -> CoreResult<SearchResult> {
        let Limit(limit) = Limit::<100>::try_from(limit)?;
        if query.trim().is_empty() {
            return Err(fail(status::INVALID_ARGUMENT));
        }
        // 首次语义检索需要加载模型（§6.2），默认模拟 2 秒
        let needs_load = {
            let st = self.sh.lock();
            let li = st
                .lib_idx(&library_id)
                .ok_or_else(|| fail(status::NOT_FOUND))?;
            if st.libs[li].members.is_empty() {
                return Err(fail(status::LIBRARY_EMPTY));
            }
            let (_, cov) = st.search_hits(&st.libs[li], &query, limit);
            cov.semantic_docs > 0 && !st.model_loaded
        };
        if needs_load {
            tokio::time::sleep(Duration::from_millis(2000).div_f32(self.sh.speed)).await;
        }
        self.sh.with(|st| {
            if needs_load {
                st.model_loaded = true;
            }
            let li = st
                .lib_idx(&library_id)
                .ok_or_else(|| fail(status::NOT_FOUND))?;
            let (hits, coverage) = st.search_hits(&st.libs[li], &query, limit);
            let search_id = st.new_id("search");
            st.searches.push(SearchRec {
                id: search_id.clone(),
                query: query.clone(),
                library_name: st.libs[li].name.clone(),
                hits: hits.iter().cloned().map(Some).collect(),
                created_at: now_ms(),
            });
            st.dirty.insert(DataChange::History);
            Ok(SearchResult {
                search_id,
                query,
                hits,
                coverage,
            })
        })
    }
}
