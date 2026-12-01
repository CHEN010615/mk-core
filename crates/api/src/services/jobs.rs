#[derive(uniffi::Object)]
pub struct JobService {
    sh: Arc<Shared>,
}

#[uniffi::export(async_runtime = "tokio")]
impl JobService {
    /// 未结束的任务，加上结束后还没被 dismiss 的任务
    pub async fn list_jobs(&self) -> CoreResult<Vec<JobInfo>> {
        let st = self.sh.lock();
        Ok(st
            .jobs
            .iter()
            .filter(|j| !j.dismissed)
            .map(|j| j.info.clone())
            .collect())
    }

    pub async fn get_job(&self, id: String) -> CoreResult<JobInfo> {
        let st = self.sh.lock();
        let i = st
            .job_idx(&id)
            .ok_or_else(|| fail(ErrorCode::NotFound, "job"))?;
        Ok(st.jobs[i].info.clone())
    }

    /// 任务结束（含失败、取消）后才能取
    pub async fn job_result(&self, id: String) -> CoreResult<JobResult> {
        let st = self.sh.lock();
        let i = st
            .job_idx(&id)
            .ok_or_else(|| fail(ErrorCode::NotFound, "job"))?;
        let j = &st.jobs[i];
        if !j.info.state.is_finished() {
            return Err(fail(ErrorCode::JobNotFinished, "任务还没结束"));
        }
        Ok(j.result.as_ref().expect("已结束的任务必须写入结果").clone())
    }

    pub async fn cancel_job(&self, id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let i = st
                .job_idx(&id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "job"))?;
            if st.jobs[i].info.state.is_finished() {
                return Ok(());
            }
            match st.jobs[i].info.kind.clone() {
                JobKind::Import { .. } => {
                    st.jobs[i]
                        .import
                        .as_mut()
                        .expect("未结束的导入任务有检查点")
                        .cancel_requested = true;
                    return Ok(());
                }
                JobKind::Embed => {
                    let q: Vec<String> = st.jobs[i].embed_queue.drain(..).collect();
                    for d in q {
                        let di = st
                            .doc_idx(&d)
                            .expect("队列仅引用现存文档，删除文档时同步移出队列");
                        st.docs[di].emb = EmbeddingState::NotEmbedded;
                    }
                    st.jobs[i].result = Some(JobResult::Embed {
                        failed_docs: vec![],
                    });
                }
                JobKind::SwitchModel { .. } => {
                    for d in st.docs.iter_mut() {
                        d.switched = false;
                    }
                    st.jobs[i].result = Some(JobResult::SwitchModel);
                }
                JobKind::DownloadModel { model_id } => {
                    let m = st
                        .models
                        .iter_mut()
                        .find(|m| m.id == model_id)
                        .expect("下载任务的模型来自固定目录");
                    m.download = DownloadState::NotDownloaded;
                    st.jobs[i].result = Some(JobResult::DownloadModel);
                    // 依赖这个下载的向量化任务以 ModelDownloadFailed 结束（§10.3）
                    for k in 0..st.jobs.len() {
                        if matches!(st.jobs[k].info.kind, JobKind::Embed)
                            && !st.jobs[k].info.state.is_finished()
                        {
                            let q: Vec<String> = st.jobs[k].embed_queue.drain(..).collect();
                            for d in q {
                                let di = st
                                    .doc_idx(&d)
                                    .expect("队列仅引用现存文档，删除文档时同步移出队列");
                                st.docs[di].emb = EmbeddingState::Failed {
                                    error: ErrorInfo::new(
                                        ErrorCode::ModelDownloadFailed,
                                        "下载被取消",
                                    ),
                                };
                            }
                            st.jobs[k].result = Some(JobResult::Embed {
                                failed_docs: vec![],
                            });
                            st.set_job_state(
                                k,
                                JobState::Failed {
                                    error: ErrorInfo::new(
                                        ErrorCode::ModelDownloadFailed,
                                        "下载被取消",
                                    ),
                                },
                            );
                        }
                    }
                }
            }
            st.set_job_state(i, JobState::Cancelled);
            st.dirty.extend([
                DataChange::Documents,
                DataChange::Libraries,
                DataChange::EmbeddingModels,
            ]);
            Ok(())
        })?;
        ensure_import_worker(&self.sh);
        Ok(())
    }

    /// 用户看过结果后调用，之后不再出现在 list_jobs
    pub async fn dismiss_job(&self, id: String) -> CoreResult<()> {
        self.sh.with(|st| {
            let i = st
                .job_idx(&id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "job"))?;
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
        let model_finished = self.sh.with(|st| {
            st.background = true;
            for i in 0..st.jobs.len() {
                if matches!(st.jobs[i].info.state, JobState::Queued | JobState::Running) {
                    st.set_job_state(
                        i,
                        JobState::Paused {
                            reason: PauseReason::Background,
                        },
                    );
                }
            }
            Ok(st.model_finished.clone())
        })?;
        if let Some(mut finished) = model_finished {
            if !*finished.borrow() {
                self.sh.model_wake.notify_one();
                finished
                    .wait_for(|done| *done)
                    .await
                    .expect("向量化 worker 完成时发出信号");
            }
        }
        loop {
            let idle = self.sh.import_idle.notified();
            tokio::pin!(idle);
            idle.as_mut().enable();
            if !self.sh.lock().import_in_flight {
                return Ok(());
            }
            idle.await;
        }
    }

    /// App 回到前台时调用；open_core 之后启动完成时也要调用一次
    pub async fn enter_foreground(&self) -> CoreResult<()> {
        self.sh.with(|st| {
            st.background = false;
            for i in 0..st.jobs.len() {
                if st.jobs[i].info.state
                    == (JobState::Paused {
                        reason: PauseReason::Background,
                    })
                {
                    st.set_job_state(i, JobState::Queued);
                }
            }
            Ok(())
        })?;
        ensure_import_worker(&self.sh);
        self.sh.ensure_worker();
        Ok(())
    }

    /// 以后的后台执行（Android WorkManager、iOS 持续后台任务）使用；Fake 里立即结束
    pub async fn run_in_background(
        &self,
        _work: crate::adapters::BackgroundWork,
    ) -> CoreResult<BackgroundRunOutcome> {
        Ok(BackgroundRunOutcome::Finished)
    }
}

#[uniffi::export]
impl JobService {
    pub fn watch_job(&self, id: String) -> Arc<JobStream> {
        let mut st = self.sh.lock();
        let (rx, subscription) = match st.job_idx(&id) {
            Some(index) => st.watch_job(index),
            // 此同步接口不能返回错误；未知 ID 返回已结束流。
            None => (unbounded_channel().1, None),
        };
        Arc::new(JobStream {
            _sh: self.sh.clone(),
            subscription,
            rx: AsyncMutex::new(rx),
        })
    }

    /// 系统给的后台时间即将用完时调用：立即停止所有生成，已生成的部分以 Failed { NetworkInterrupted } 保存
    pub fn suspend_streams(&self) {
        for a in self.sh.lock().active.values() {
            a.ctl.interrupt.store(true, Ordering::SeqCst);
        }
    }

    pub fn stop_background_run(&self) {}
}
