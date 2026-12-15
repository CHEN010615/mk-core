//! The module path and exported method signatures match the Fake build.
use crate::adapters::{BackgroundWork, FileSource, FolderSource};
use crate::error::{fail, CoreError, CoreResult};
use crate::real::{self, rows, Shared};
use crate::types::*;
use crate::validation::{self, Limit, Name};
use mk_domain as d;
use mk_ports::{status, ChatApiFormat, DocId, Endpoint};
use std::sync::Arc;
use std::time::Duration;

include!("../services/core.rs");

fn endpoint(target: ChatTarget, api_key: String, timeout: Duration) -> (String, Endpoint) {
    let format = match target.api_format {
        ApiFormat::OpenAi => ChatApiFormat::OpenAi,
        ApiFormat::Anthropic => ChatApiFormat::Anthropic,
    };
    (
        target.model_name.trim().to_owned(),
        Endpoint {
            format,
            base_url: target.base_url,
            api_key,
            timeout,
        },
    )
}

fn turn(config: ChatConfig, api_key: String) -> CoreResult<(d::TurnModel, Endpoint)> {
    validation::model_ref(&config.model_ref)?;
    validation::budget(config.context_window, config.max_output)?;
    validation::target(&config.target, &api_key)?;
    let (name, endpoint) = endpoint(config.target, api_key, Duration::from_secs(60));
    Ok((
        d::TurnModel {
            model_ref: config.model_ref.into(),
            name,
            context_window: config.context_window,
            max_output: config.max_output,
        },
        endpoint,
    ))
}

fn doc_ids_from(values: Vec<String>) -> Vec<DocId> {
    values.into_iter().map(DocId).collect()
}

#[derive(uniffi::Object)]
pub struct DocumentService {
    sh: Arc<Shared>,
}
#[uniffi::export(async_runtime = "tokio")]
impl DocumentService {
    /// 立即返回导入任务的 ID（§3.2）
    pub async fn import_files(
        &self,
        files: Vec<Arc<dyn FileSource>>,
        group_id: String,
    ) -> CoreResult<String> {
        Ok(self
            .sh
            .core
            .documents()
            .import_files(files.into_iter().map(real::file).collect(), &group_id)
            .await?)
    }

    pub async fn import_folder(
        &self,
        folder: Arc<dyn FolderSource>,
        group_id: String,
    ) -> CoreResult<String> {
        Ok(self
            .sh
            .core
            .documents()
            .import_folder(real::folder(folder), &group_id)
            .await?)
    }

    pub async fn list_documents(
        &self,
        query: DocumentQuery,
        page: PageRequest,
    ) -> CoreResult<DocumentPage> {
        Ok(self
            .sh
            .core
            .documents()
            .list_documents(query.into(), page.into())
            .await?
            .into())
    }

    pub async fn get_document(&self, id: String) -> CoreResult<Document> {
        Ok(self
            .sh
            .core
            .documents()
            .get_document(&DocId(id))
            .await?
            .into())
    }

    pub async fn rename_document(&self, id: String, name: String) -> CoreResult<Document> {
        Ok(self
            .sh
            .core
            .documents()
            .rename_document(&DocId(id), &Name::document(name)?.0)
            .await?
            .into())
    }

    pub async fn move_documents(&self, ids: Vec<String>, group_id: String) -> CoreResult<()> {
        self.sh
            .core
            .documents()
            .move_documents(&doc_ids_from(ids), &group_id)
            .await
            .map_err(Into::into)
    }

    pub async fn delete_documents(&self, ids: Vec<String>) -> CoreResult<()> {
        self.sh
            .core
            .documents()
            .delete_documents(&doc_ids_from(ids))
            .await
            .map_err(Into::into)
    }

    /// PDF 副本在 data_dir 里的绝对路径；App 只能读取
    pub async fn pdf_file_path(&self, id: String) -> CoreResult<String> {
        self.sh
            .core
            .documents()
            .pdf_file_path(&DocId(id))
            .await?
            .into_os_string()
            .into_string()
            .map_err(|_| fail(status::INTERNAL))
    }
}

#[derive(uniffi::Object)]
pub struct GroupService {
    sh: Arc<Shared>,
}
#[uniffi::export(async_runtime = "tokio")]
impl GroupService {
    /// “未分组”排第一，其余按名称排序
    pub async fn list_groups(&self) -> CoreResult<Vec<DocGroup>> {
        Ok(rows(self.sh.core.groups().list_groups().await?))
    }

    pub async fn create_group(&self, name: String) -> CoreResult<DocGroup> {
        Ok(self
            .sh
            .core
            .groups()
            .create_group(&Name::try_from(name)?.0)
            .await?
            .into())
    }

    pub async fn rename_group(&self, id: String, name: String) -> CoreResult<DocGroup> {
        Ok(self
            .sh
            .core
            .groups()
            .rename_group(&id, &Name::try_from(name)?.0)
            .await?
            .into())
    }

    /// 其中的文档移到“未分组”
    pub async fn delete_group(&self, id: String) -> CoreResult<()> {
        self.sh
            .core
            .groups()
            .delete_group(&id)
            .await
            .map_err(Into::into)
    }
}

#[derive(uniffi::Object)]
pub struct VectorLibraryService {
    sh: Arc<Shared>,
}
#[uniffi::export(async_runtime = "tokio")]
impl VectorLibraryService {
    /// 按更新时间倒序
    pub async fn list_libraries(&self) -> CoreResult<Vec<LibrarySummary>> {
        Ok(rows(
            self.sh.core.vector_libraries().list_libraries().await?,
        ))
    }

    pub async fn get_library(&self, id: String) -> CoreResult<LibraryDetail> {
        Ok(self
            .sh
            .core
            .vector_libraries()
            .get_library(&id)
            .await?
            .into())
    }

    pub async fn create_library(
        &self,
        name: String,
        selection: Vec<MemberSelection>,
    ) -> CoreResult<MembershipChange> {
        Ok(self
            .sh
            .core
            .vector_libraries()
            .create_library(&Name::try_from(name)?.0, rows(selection))
            .await?
            .into())
    }

    pub async fn add_members(
        &self,
        id: String,
        selection: Vec<MemberSelection>,
    ) -> CoreResult<MembershipChange> {
        Ok(self
            .sh
            .core
            .vector_libraries()
            .add_members(&id, rows(selection))
            .await?
            .into())
    }

    pub async fn remove_members(
        &self,
        id: String,
        doc_ids: Vec<String>,
    ) -> CoreResult<LibrarySummary> {
        Ok(self
            .sh
            .core
            .vector_libraries()
            .remove_members(&id, &doc_ids_from(doc_ids))
            .await?
            .into())
    }

    pub async fn rename_library(&self, id: String, name: String) -> CoreResult<LibrarySummary> {
        Ok(self
            .sh
            .core
            .vector_libraries()
            .rename_library(&id, &Name::try_from(name)?.0)
            .await?
            .into())
    }

    /// 只改成员表，不删除向量；对话变为只读
    pub async fn delete_library(&self, id: String) -> CoreResult<()> {
        self.sh
            .core
            .vector_libraries()
            .delete_library(&id)
            .await
            .map_err(Into::into)
    }

    pub async fn retry_failed(&self, id: String) -> CoreResult<MembershipChange> {
        Ok(self
            .sh
            .core
            .vector_libraries()
            .retry_failed(&id)
            .await?
            .into())
    }
}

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
        Ok(self
            .sh
            .core
            .search()
            .search(&library_id, &query, limit as i32)
            .await?
            .into())
    }
}

#[derive(uniffi::Object)]
pub struct ChatService {
    sh: Arc<Shared>,
}
#[uniffi::export(async_runtime = "tokio")]
impl ChatService {
    pub async fn create_chat(
        &self,
        library_id: String,
        model: ModelRef,
    ) -> CoreResult<ChatSummary> {
        validation::model_ref(&model)?;
        Ok(self
            .sh
            .core
            .chats()
            .create_chat(&library_id, model.into())
            .await?
            .into())
    }

    pub async fn get_chat(&self, id: String) -> CoreResult<ChatDetail> {
        Ok(self.sh.core.chats().get_chat(&id).await?.into())
    }

    pub async fn ask(
        &self,
        id: String,
        question: String,
        config: ChatConfig,
        api_key: String,
    ) -> CoreResult<Arc<AnswerStream>> {
        if question.trim().is_empty() {
            return Err(fail(status::INVALID_ARGUMENT));
        }
        let (model, endpoint) = turn(config, api_key)?;
        let inner = self
            .sh
            .core
            .chats()
            .ask(&id, &question, model, endpoint)
            .await?;
        Ok(Arc::new(AnswerStream { inner }))
    }

    pub async fn retry_last(
        &self,
        id: String,
        config: ChatConfig,
        api_key: String,
    ) -> CoreResult<Arc<AnswerStream>> {
        let (model, endpoint) = turn(config, api_key)?;
        let inner = self
            .sh
            .core
            .chats()
            .retry_last(&id, model, endpoint)
            .await?;
        Ok(Arc::new(AnswerStream { inner }))
    }

    pub fn fits_rag(&self, context_window: i32, max_output: i32) -> CoreResult<bool> {
        validation::budget(context_window, max_output)?;
        Ok(d::fits_rag(context_window, max_output))
    }

    pub async fn test_connection(
        &self,
        target: ChatTarget,
        api_key: String,
    ) -> CoreResult<ConnectionTestResult> {
        match validation::target(&target, &api_key) {
            Err(CoreError::Failure { status }) if status.code == status::API_KEY_MISSING => {
                return Ok(ConnectionTestResult {
                    status,
                    latency_ms: None,
                })
            }
            result => result?,
        }
        let (name, endpoint) = endpoint(target, api_key, Duration::from_secs(15));
        Ok(self
            .sh
            .core
            .chats()
            .test_connection(name, endpoint)
            .await?
            .into())
    }

    pub async fn privacy_notice_acknowledged(&self) -> CoreResult<bool> {
        self.sh
            .core
            .chats()
            .privacy_notice_acknowledged()
            .await
            .map_err(Into::into)
    }

    pub async fn acknowledge_privacy_notice(&self) -> CoreResult<()> {
        self.sh
            .core
            .chats()
            .acknowledge_privacy_notice()
            .await
            .map_err(Into::into)
    }

    /// 重新接上正在生成的回答：先发 Started 和包含已生成全部文本的 Delta
    pub async fn watch_active_turn(&self, id: String) -> CoreResult<Option<Arc<AnswerStream>>> {
        Ok(self
            .sh
            .core
            .chats()
            .watch_active_turn(&id)
            .await?
            .map(|inner| Arc::new(AnswerStream { inner })))
    }

    pub async fn stop(&self, id: String) -> CoreResult<()> {
        self.sh.core.chats().stop(&id).await.map_err(Into::into)
    }

    pub async fn switch_model(&self, id: String, model: ModelRef) -> CoreResult<ChatSummary> {
        validation::model_ref(&model)?;
        Ok(self
            .sh
            .core
            .chats()
            .switch_model(&id, model.into())
            .await?
            .into())
    }

    pub async fn rename_chat(&self, id: String, title: String) -> CoreResult<ChatSummary> {
        Ok(self.sh.core.chats().rename_chat(&id, &title).await?.into())
    }
}

#[derive(uniffi::Object)]
pub struct HistoryService {
    sh: Arc<Shared>,
}
#[uniffi::export(async_runtime = "tokio")]
impl HistoryService {
    /// 按最近使用时间倒序
    pub async fn list_history(&self, page: PageRequest) -> CoreResult<HistoryPage> {
        Ok(self
            .sh
            .core
            .history()
            .list_history(page.into())
            .await?
            .into())
    }

    pub async fn get_search(&self, id: String) -> CoreResult<SearchRecord> {
        Ok(self.sh.core.history().get_search(&id).await?.into())
    }

    /// 正在生成时先停止
    pub async fn delete_chat(&self, id: String) -> CoreResult<()> {
        self.sh
            .core
            .history()
            .delete_chat(&id)
            .await
            .map_err(Into::into)
    }

    pub async fn delete_search(&self, id: String) -> CoreResult<()> {
        self.sh
            .core
            .history()
            .delete_search(&id)
            .await
            .map_err(Into::into)
    }
}

#[derive(uniffi::Object)]
pub struct EmbeddingModelService {
    sh: Arc<Shared>,
}
#[uniffi::export(async_runtime = "tokio")]
impl EmbeddingModelService {
    pub async fn list_models(&self) -> CoreResult<Vec<EmbeddingModelInfo>> {
        Ok(rows(self.sh.core.embedding_models().list_models().await?))
    }

    pub async fn current_model(&self) -> CoreResult<EmbeddingModelInfo> {
        Ok(self
            .sh
            .core
            .embedding_models()
            .current_model()
            .await?
            .into())
    }

    /// 已下载时返回空
    pub async fn download_current(&self) -> CoreResult<Option<String>> {
        self.sh
            .core
            .embedding_models()
            .download_current()
            .await
            .map_err(Into::into)
    }

    /// 把当前模型加载进内存；未下载时直接返回
    pub async fn preload(&self) -> CoreResult<()> {
        self.sh
            .core
            .embedding_models()
            .preload()
            .await
            .map_err(Into::into)
    }

    pub async fn estimate_switch(&self, id: String) -> CoreResult<SwitchEstimate> {
        Ok(self
            .sh
            .core
            .embedding_models()
            .estimate_switch(&id)
            .await?
            .into())
    }

    pub async fn switch_model(&self, id: String) -> CoreResult<String> {
        self.sh
            .core
            .embedding_models()
            .switch_model(&id)
            .await
            .map_err(Into::into)
    }
}

#[derive(uniffi::Object)]
pub struct JobService {
    sh: Arc<Shared>,
}
#[uniffi::export(async_runtime = "tokio")]
impl JobService {
    /// 未结束的任务，加上结束后还没被 dismiss 的任务
    pub async fn list_jobs(&self) -> CoreResult<Vec<JobInfo>> {
        Ok(rows(self.sh.core.jobs().list_jobs().await?))
    }

    pub async fn get_job(&self, id: String) -> CoreResult<JobInfo> {
        Ok(self.sh.core.jobs().get_job(&id).await?.into())
    }

    /// 任务结束（含失败、取消）后才能取
    pub async fn job_result(&self, id: String) -> CoreResult<JobResult> {
        Ok(self.sh.core.jobs().job_result(&id).await?.into())
    }

    pub async fn cancel_job(&self, id: String) -> CoreResult<()> {
        self.sh
            .core
            .jobs()
            .cancel_job(&id)
            .await
            .map_err(Into::into)
    }

    /// 用户看过结果后调用，之后不再出现在 list_jobs
    pub async fn dismiss_job(&self, id: String) -> CoreResult<()> {
        self.sh
            .core
            .jobs()
            .dismiss_job(&id)
            .await
            .map_err(Into::into)
    }

    /// App 进入后台时调用：所有任务停止提交新的工作
    pub async fn enter_background(&self) -> CoreResult<()> {
        let jobs = self.sh.core.jobs();
        jobs.enter_background().await?;
        let mut import = false;
        let mut embed = false;
        for job in jobs.list_jobs().await? {
            if job.state.status.code / 10_000 != 1 {
                continue;
            }
            match job.kind {
                d::JobKind::Import { .. } => import = true,
                _ => embed = true,
            }
        }
        let scheduler = self.sh.scheduler.clone();
        tokio::task::spawn_blocking(move || {
            if import {
                scheduler.request_run(BackgroundWork::Import)?;
            }
            if embed {
                scheduler.request_run(BackgroundWork::Embed)?;
            }
            Ok(())
        })
        .await
        .expect("background callback must not panic")
    }

    /// App 回到前台时调用；open_core 之后启动完成时也要调用一次
    pub async fn enter_foreground(&self) -> CoreResult<()> {
        self.sh.core.jobs().enter_foreground().await?;
        let scheduler = self.sh.scheduler.clone();
        tokio::task::spawn_blocking(move || {
            scheduler.cancel(BackgroundWork::Import)?;
            scheduler.cancel(BackgroundWork::Embed)?;
            Ok(())
        })
        .await
        .expect("background callback must not panic")
    }

    /// 以后的后台执行（Android WorkManager、iOS 持续后台任务）使用；Fake 里立即结束
    pub async fn run_in_background(
        &self,
        _work: crate::adapters::BackgroundWork,
    ) -> CoreResult<BackgroundRunOutcome> {
        Ok(self
            .sh
            .core
            .jobs()
            .run_in_background(_work.into())
            .await?
            .into())
    }
}
#[uniffi::export]
impl JobService {
    pub fn watch_job(&self, id: String) -> Arc<JobStream> {
        Arc::new(JobStream {
            inner: self.sh.core.jobs().watch_job(&id),
        })
    }

    /// 系统给的后台时间即将用完时调用：立即停止所有生成，已生成的部分以 50401 保存。
    pub fn suspend_streams(&self) {
        self.sh.core.jobs().suspend_streams()
    }

    pub fn stop_background_run(&self) {
        self.sh.core.jobs().stop_background_run()
    }
}

#[derive(uniffi::Object)]
pub struct ChangeStream {
    inner: d::ChangeStream,
}
#[uniffi::export(async_runtime = "tokio")]
impl ChangeStream {
    pub async fn next(&self) -> Option<DataChange> {
        self.inner.next().await.map(Into::into)
    }

    /// 取消后直接结束，没有结束事件
    pub fn cancel(&self) {
        self.inner.cancel()
    }
}

#[derive(uniffi::Object)]
pub struct JobStream {
    inner: d::JobStream,
}
#[uniffi::export(async_runtime = "tokio")]
impl JobStream {
    /// 先发一次当前状态和进度；任务结束后发最终状态，然后返回 None
    pub async fn next(&self) -> Option<JobEvent> {
        self.inner.next().await.map(Into::into)
    }

    /// 只停止观察，不取消任务
    pub fn cancel(&self) {
        self.inner.cancel()
    }
}

#[derive(uniffi::Object)]
pub struct AnswerStream {
    inner: d::AnswerStream,
}
#[uniffi::export(async_runtime = "tokio")]
impl AnswerStream {
    pub async fn next(&self) -> Option<AnswerEvent> {
        self.inner.next().await.map(Into::into)
    }

    /// 等同于 stop：停止生成；之后 next() 先返回已排队的事件，再返回 Finished（Stopped）
    pub fn cancel(&self) {
        self.inner.cancel()
    }
}
