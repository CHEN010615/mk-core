use std::collections::{HashMap, HashSet};
use std::future::Future;
use std::path::Path;
use std::sync::Arc;

use mkcore::*;
use serde::Deserialize;
use serde_json::{json, Value};

use super::adapters::{AdapterSettings, Adapters, Scheduler};
use super::view::{result, View};
use super::{input, pattern, HarnessResult};

enum Stream {
    Answer(Arc<AnswerStream>),
    Job(Arc<JobStream>),
    Change(Arc<ChangeStream>),
}

impl Stream {
    async fn next(&self) -> Value {
        match self {
            Self::Answer(stream) => stream.next().await.view(),
            Self::Job(stream) => stream.next().await.view(),
            Self::Change(stream) => stream.next().await.view(),
        }
    }

    fn cancel(&self) {
        match self {
            Self::Answer(stream) => stream.cancel(),
            Self::Job(stream) => stream.cancel(),
            Self::Change(stream) => stream.cancel(),
        }
    }

    async fn drain(&self) -> Value {
        let mut events = Vec::new();
        loop {
            let event = self.next().await;
            let eof = event.is_null();
            events.push(event);
            if eof {
                return Value::Array(events);
            }
        }
    }

    async fn take_until(&self, expected: Value) -> HarnessResult<Value> {
        pattern::validate(&expected)?;
        let mut events = Vec::new();
        loop {
            let event = self.next().await;
            if event.is_null() {
                return Err(format!(
                    "expected {expected} before EOF, actual {}",
                    Value::Array(events)
                ));
            }
            if pattern::matches(&event, &expected) {
                return Ok(event);
            }
            events.push(event);
        }
    }
}

pub(super) struct Driver {
    config: CoreConfig,
    adapters: Arc<Adapters>,
    core: Option<Arc<Core>>,
    streams: HashMap<String, Stream>,
    next_handle: usize,
}

impl Driver {
    pub fn new(
        directory: &Path,
        fixtures: &Path,
        scenario: String,
        speed: f32,
        persist: bool,
        settings: AdapterSettings,
    ) -> HarnessResult<Self> {
        let data_dir_name = settings.data_dir_name.as_deref().unwrap_or("data");
        let data_dir = super::fixture_path(directory, data_dir_name)?;
        Ok(Self {
            config: CoreConfig {
                data_dir: data_dir.to_str().expect("test path must be UTF-8").into(),
                cache_dir: directory
                    .join("cache")
                    .to_str()
                    .expect("test path must be UTF-8")
                    .into(),
                device: DeviceProfile {
                    max_threads: 4,
                    memory_budget_mb: 512,
                    embed_batch_size: 16,
                },
                fake: Some(FakeOptions {
                    scenario,
                    speed,
                    persist,
                }),
            },
            adapters: Arc::new(Adapters::new(settings, fixtures)?),
            core: None,
            streams: HashMap::new(),
            next_handle: 0,
        })
    }

    fn add_stream(&mut self, stream: Stream) -> Value {
        let handle = format!("stream-{}", self.next_handle);
        self.next_handle += 1;
        self.streams.insert(handle.clone(), stream);
        json!(handle)
    }

    fn stream(&self, handle: &str) -> HarnessResult<&Stream> {
        self.streams
            .get(handle)
            .ok_or_else(|| format!("unknown stream handle {handle:?}"))
    }

    fn answer(&mut self, result: CoreResult<Arc<AnswerStream>>) -> Value {
        match result {
            Ok(stream) => self.add_stream(Stream::Answer(stream)),
            Err(error) => super::view::result(Err::<(), _>(error)),
        }
    }

    pub async fn call(&mut self, call: &str, args: Value) -> HarnessResult<Value> {
        match call {
            "core.open" => {
                let [] = input::<[Value; 0]>(args)?;
                let opened = open_core(
                    self.config.clone(),
                    self.adapters.secrets.clone(),
                    Arc::new(Scheduler),
                    self.adapters.clone(),
                )
                .await;
                if self.core.is_none() {
                    return Ok(result(opened.map(|core| self.core = Some(core))));
                }
                Ok(result(opened.map(|_| ())))
            }
            "file.await_read" => {
                let [key]: [String; 1] = input(args)?;
                self.adapters.await_read(&key).await?;
                Ok(Value::Null)
            }
            "file.release" => {
                let [key]: [String; 1] = input(args)?;
                self.adapters.release_read(&key)?;
                Ok(Value::Null)
            }
            "stream.next" => {
                let [handle]: [String; 1] = input(args)?;
                Ok(self.stream(&handle)?.next().await)
            }
            "stream.cancel" => {
                let [handle]: [String; 1] = input(args)?;
                self.stream(&handle)?.cancel();
                Ok(Value::Null)
            }
            "stream.drop" => {
                let [handle]: [String; 1] = input(args)?;
                self.streams
                    .remove(&handle)
                    .ok_or_else(|| format!("unknown stream handle {handle:?}"))?;
                Ok(Value::Null)
            }
            "stream.take_until" => {
                let (handle, expected): (String, Value) = input(args)?;
                self.stream(&handle)?.take_until(expected).await
            }
            "stream.drain" => {
                let [handle]: [String; 1] = input(args)?;
                Ok(self.stream(&handle)?.drain().await)
            }
            _ => self.call_core(call, args).await,
        }
    }

    async fn call_core(&mut self, call: &str, args: Value) -> HarnessResult<Value> {
        let core = self.core.as_ref().ok_or("call core.open first")?;
        let actual = match call {
            "core.watch_changes" => {
                let [] = input::<[Value; 0]>(args)?;
                self.add_stream(Stream::Change(core.watch_changes()))
            }
            "documents.import_files" => {
                let (keys, group): (Vec<String>, Option<String>) = input(args)?;
                let files = keys
                    .iter()
                    .map(|key| self.adapters.file(key))
                    .collect::<HarnessResult<_>>()?;
                match import_group(core, group).await {
                    Ok(group) => result(core.documents().import_files(files, group).await),
                    Err(error) => result(Err::<(), _>(error)),
                }
            }
            "documents.import_folder" => {
                let (key, group): (String, Option<String>) = input(args)?;
                let folder = self.adapters.folder(&key)?;
                match import_group(core, group).await {
                    Ok(group) => result(core.documents().import_folder(folder, group).await),
                    Err(error) => result(Err::<(), _>(error)),
                }
            }
            "documents.get_document" => {
                let [id] = input(args)?;
                result(core.documents().get_document(id).await)
            }
            "documents.delete_documents" => {
                let [ids] = input(args)?;
                result(core.documents().delete_documents(ids).await)
            }
            "documents.list_documents" => {
                let (query, page): (Query, Page) = input(args)?;
                result(
                    core.documents()
                        .list_documents(query.into(), page.into())
                        .await,
                )
            }
            "documents.scan" => {
                let (query, limit): (Query, i32) = input(args)?;
                let query: DocumentQuery = query.into();
                let documents = core.documents();
                return scan(limit, |page| {
                    let query = query.clone();
                    let documents = documents.clone();
                    async move {
                        let page = documents.list_documents(query, page).await?;
                        Ok((
                            page.items.into_iter().map(|item| item.id).collect(),
                            page.next_cursor,
                        ))
                    }
                })
                .await;
            }
            "groups.list_groups" => {
                let [] = input::<[Value; 0]>(args)?;
                result(core.groups().list_groups().await)
            }
            "groups.create_group" => {
                let [name] = input(args)?;
                result(core.groups().create_group(name).await)
            }
            "groups.rename_group" => {
                let (id, name) = input(args)?;
                result(core.groups().rename_group(id, name).await)
            }
            "groups.delete_group" => {
                let [id] = input(args)?;
                result(core.groups().delete_group(id).await)
            }
            "libraries.list_libraries" => {
                let [] = input::<[Value; 0]>(args)?;
                result(core.libraries().list_libraries().await)
            }
            "libraries.get_library" => {
                let [id] = input(args)?;
                result(core.libraries().get_library(id).await)
            }
            "libraries.create_library" => {
                let (name, items): (String, Vec<Selection>) = input(args)?;
                result(
                    core.libraries()
                        .create_library(name, selection(items))
                        .await,
                )
            }
            "libraries.add_members" => {
                let (id, items): (String, Vec<Selection>) = input(args)?;
                result(core.libraries().add_members(id, selection(items)).await)
            }
            "libraries.remove_members" => {
                let (id, documents) = input(args)?;
                result(core.libraries().remove_members(id, documents).await)
            }
            "libraries.delete_library" => {
                let [id] = input(args)?;
                result(core.libraries().delete_library(id).await)
            }
            "libraries.retry_failed" => {
                let [id] = input(args)?;
                result(core.libraries().retry_failed(id).await)
            }
            "search.search" => {
                let (id, query, limit) = input(args)?;
                result(core.search().search(id, query, limit).await)
            }
            "chats.create_chat" => {
                let (lib, model) = input(args)?;
                result(core.chats().create_chat(lib, model).await)
            }
            "chats.get_chat" => {
                let [id] = input(args)?;
                result(core.chats().get_chat(id).await)
            }
            "chats.ask" => {
                let (id, question) = input(args)?;
                let answer = core.chats().ask(id, question).await;
                self.answer(answer)
            }
            "chats.stop" => {
                let [id] = input(args)?;
                result(core.chats().stop(id).await)
            }
            "chats.watch_active_turn" => {
                let [id] = input(args)?;
                match core.chats().watch_active_turn(id).await {
                    Ok(None) => Value::Null,
                    Ok(Some(stream)) => self.add_stream(Stream::Answer(stream)),
                    Err(error) => result(Err::<(), _>(error)),
                }
            }
            "chats.retry_last" => {
                let [id] = input(args)?;
                let answer = core.chats().retry_last(id).await;
                self.answer(answer)
            }
            "history.list_history" => {
                let [page]: [Page; 1] = input(args)?;
                result(core.history().list_history(page.into()).await)
            }
            "history.get_search" => {
                let [id] = input(args)?;
                result(core.history().get_search(id).await)
            }
            "history.scan" => {
                let [limit] = input(args)?;
                let history = core.history();
                return scan(limit, |request| {
                    let history = history.clone();
                    async move {
                        let page = history.list_history(request).await?;
                        let ids = page.items.into_iter().map(|item| match item {
                            HistoryItem::Chat { chat } => chat.id,
                            HistoryItem::Search { search } => search.id,
                        });
                        Ok((ids.collect(), page.next_cursor))
                    }
                })
                .await;
            }
            "providers.test_connection" => {
                let [test]: [Connection; 1] = input(args)?;
                result(core.providers().test_connection(test.into()).await)
            }
            "providers.set_api_key" => {
                let (id, key) = input(args)?;
                result(core.providers().set_api_key(id, key).await)
            }
            "providers.set_default_model" => {
                let [model] = input(args)?;
                result(core.providers().set_default_model(model).await)
            }
            "providers.acknowledge_privacy_notice" => {
                let [] = input::<[Value; 0]>(args)?;
                result(core.providers().acknowledge_privacy_notice().await)
            }
            "embedding_models.switch_model" => {
                let [id] = input(args)?;
                result(core.embedding_models().switch_model(id).await)
            }
            "embedding_models.current_model" => {
                let [] = input::<[Value; 0]>(args)?;
                result(core.embedding_models().current_model().await)
            }
            "jobs.enter_background" => {
                let [] = input::<[Value; 0]>(args)?;
                result(core.jobs().enter_background().await)
            }
            "jobs.enter_foreground" => {
                let [] = input::<[Value; 0]>(args)?;
                result(core.jobs().enter_foreground().await)
            }
            "jobs.run_in_background" => {
                let [work]: [String; 1] = input(args)?;
                let work = match work.as_str() {
                    "Import" => BackgroundWork::Import,
                    "Embed" => BackgroundWork::Embed,
                    _ => return Err(format!("unsupported background work {work:?}")),
                };
                result(core.jobs().run_in_background(work).await)
            }
            "jobs.watch_job" => {
                let [id] = input(args)?;
                self.add_stream(Stream::Job(core.jobs().watch_job(id)))
            }
            "jobs.list_jobs" => {
                let [] = input::<[Value; 0]>(args)?;
                result(core.jobs().list_jobs().await)
            }
            "jobs.get_job" => {
                let [id] = input(args)?;
                result(core.jobs().get_job(id).await)
            }
            "jobs.job_result" => {
                let [id] = input(args)?;
                result(core.jobs().job_result(id).await)
            }
            "jobs.dismiss_job" => {
                let [id] = input(args)?;
                result(core.jobs().dismiss_job(id).await)
            }
            "jobs.cancel_job" => {
                let [id] = input(args)?;
                result(core.jobs().cancel_job(id).await)
            }
            _ => return Err(format!("unsupported call {call:?}")),
        };
        Ok(actual)
    }
}

impl Drop for Driver {
    fn drop(&mut self) {
        self.adapters.release_reads();
    }
}

async fn import_group(core: &Core, group: Option<String>) -> CoreResult<String> {
    if let Some(group) = group {
        return Ok(group);
    }
    Ok(core
        .groups()
        .list_groups()
        .await?
        .into_iter()
        .find(|group| group.is_default)
        .expect("core must expose a default group")
        .id)
}

async fn scan<Fut>(limit: i32, mut fetch: impl FnMut(PageRequest) -> Fut) -> HarnessResult<Value>
where
    Fut: Future<Output = CoreResult<(Vec<String>, Option<String>)>>,
{
    let mut cursor = None;
    let mut seen_cursors = HashSet::new();
    let mut ids = HashSet::new();
    let mut total = 0;
    let mut pages = 0;
    loop {
        let request = PageRequest { cursor, limit };
        let (items, next) = match fetch(request).await {
            Ok(page) => page,
            Err(error) => return Ok(result(Err::<(), _>(error))),
        };
        pages += 1;
        total += items.len();
        ids.extend(items);
        let Some(next) = next else {
            return Ok(json!({"pages": pages, "total": total, "unique": ids.len()}));
        };
        if !seen_cursors.insert(next.clone()) {
            return Err(format!("cursor repeated after {pages} pages: {next:?}"));
        }
        cursor = Some(next);
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Page {
    cursor: Option<String>,
    limit: i32,
}

impl From<Page> for PageRequest {
    fn from(page: Page) -> Self {
        Self {
            cursor: page.cursor,
            limit: page.limit,
        }
    }
}

#[derive(Deserialize)]
enum Sort {
    ImportedAtDesc,
    ImportedAtAsc,
    NameAsc,
    NameDesc,
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Query {
    group_id: Option<String>,
    name_contains: Option<String>,
    sort: Sort,
}

impl From<Query> for DocumentQuery {
    fn from(query: Query) -> Self {
        let sort = match query.sort {
            Sort::ImportedAtDesc => DocumentSort::ImportedAtDesc,
            Sort::ImportedAtAsc => DocumentSort::ImportedAtAsc,
            Sort::NameAsc => DocumentSort::NameAsc,
            Sort::NameDesc => DocumentSort::NameDesc,
        };
        Self {
            group_id: query.group_id,
            name_contains: query.name_contains,
            sort,
        }
    }
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
enum Selection {
    Document { id: String },
    Group { id: String },
}

fn selection(items: Vec<Selection>) -> Vec<MemberSelection> {
    items
        .into_iter()
        .map(|item| match item {
            Selection::Document { id } => MemberSelection::Document { id },
            Selection::Group { id } => MemberSelection::Group { id },
        })
        .collect()
}

#[derive(Deserialize)]
#[serde(deny_unknown_fields)]
struct Connection {
    api_format: ApiFormat,
    base_url: String,
    api_key: Option<String>,
    provider_id: Option<String>,
    model_name: String,
}

impl From<Connection> for ConnectionTest {
    fn from(test: Connection) -> Self {
        Self {
            api_format: test.api_format,
            base_url: test.base_url,
            api_key: test.api_key,
            provider_id: test.provider_id,
            model_name: test.model_name,
        }
    }
}
