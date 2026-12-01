#[derive(uniffi::Object)]
pub struct HistoryService {
    sh: Arc<Shared>,
}

#[uniffi::export(async_runtime = "tokio")]
impl HistoryService {
    /// 按最近使用时间倒序
    pub async fn list_history(&self, page: PageRequest) -> CoreResult<HistoryPage> {
        let page = ValidPage::try_from(page)?;
        let st = self.sh.lock();
        let mut all: Vec<(i64, HistoryItem)> = vec![];
        all.extend(st.chats.iter().map(|c| {
            (
                c.updated_at,
                HistoryItem::Chat {
                    chat: st.chat_summary(c),
                },
            )
        }));
        all.extend(st.searches.iter().map(|s| {
            (
                s.created_at,
                HistoryItem::Search {
                    search: st.search_summary(s),
                },
            )
        }));
        all.sort_by_key(|a| std::cmp::Reverse(a.0));
        let (items, next_cursor) = page_of(all.into_iter().map(|(_, i)| i).collect(), page);
        Ok(HistoryPage { items, next_cursor })
    }

    pub async fn get_search(&self, id: String) -> CoreResult<SearchRecord> {
        let st = self.sh.lock();
        let s = st
            .searches
            .iter()
            .find(|s| s.id == id)
            .ok_or_else(|| fail(ErrorCode::NotFound, "search"))?;
        Ok(SearchRecord {
            summary: st.search_summary(s),
            hits: s.hits.clone(),
        })
    }

    /// 正在生成时先停止
    pub async fn delete_chat(&self, id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let ci = st
                .chats
                .iter()
                .position(|c| c.id == id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "chat"))?;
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
            let i = st
                .searches
                .iter()
                .position(|s| s.id == id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "search"))?;
            st.searches.remove(i);
            st.dirty.insert(DataChange::History);
            Ok(())
        })
    }
}
