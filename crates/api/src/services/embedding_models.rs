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
        let m = st
            .models
            .iter()
            .find(|m| m.id == st.current_model)
            .ok_or_else(|| fail(ErrorCode::Internal, "no current model"))?;
        Ok(st.model_info(m))
    }

    /// 已下载时返回空
    pub async fn download_current(&self) -> CoreResult<Option<String>> {
        let job = self.sh.with(|st| {
            let cur = st.current_model.clone();
            Ok(st.ensure_download(&cur))
        })?;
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
            tokio::time::sleep(Duration::from_millis(2000).div_f32(self.sh.speed)).await;
            self.sh.lock().model_loaded = true;
        }
        Ok(())
    }

    pub async fn estimate_switch(&self, id: String) -> CoreResult<SwitchEstimate> {
        let st = self.sh.lock();
        let m = st
            .models
            .iter()
            .find(|m| m.id == id)
            .ok_or_else(|| fail(ErrorCode::NotFound, "model"))?;
        let embedded = st
            .docs
            .iter()
            .filter(|d| matches!(d.emb, EmbeddingState::Embedded))
            .count() as i64;
        let download_bytes = if matches!(m.download, DownloadState::Downloaded) {
            0
        } else {
            m.size
        };
        Ok(SwitchEstimate {
            download_bytes,
            extra_storage_bytes: download_bytes
                + embedded * CHUNKS_PER_DOC as i64 * m.dimensions as i64,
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
            if st.jobs.iter().any(|j| {
                !j.info.state.is_finished() && matches!(j.info.kind, JobKind::SwitchModel { .. })
            }) {
                return Err(fail(ErrorCode::JobConflict, "已有切换任务在进行"));
            }
            st.ensure_download(&id);
            let embedded = st
                .docs
                .iter()
                .filter(|d| matches!(d.emb, EmbeddingState::Embedded))
                .count() as i64;
            let job = st.add_job(
                JobKind::SwitchModel { to: id.clone() },
                embedded * CHUNKS_PER_DOC as i64,
                ProgressUnit::Chunks,
            );
            st.dirty.insert(DataChange::EmbeddingModels);
            Ok(job)
        })?;
        self.sh.ensure_worker();
        Ok(job)
    }
}
