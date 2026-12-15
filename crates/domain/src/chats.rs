mod storage;
mod streaming;

pub(crate) use storage::summary;
pub use streaming::AnswerStream;
pub(crate) use streaming::{stop, Active};

use crate::{background, store, types::*, Shared, State};
use mk_ports::{status, CancelToken, ChatEvent, ChatMessage, ChatRequest, ChatRole, Endpoint};
use rusqlite::params;
use std::{
    sync::Arc,
    time::{Duration, Instant},
};

pub struct ChatService(pub(crate) Arc<Shared>);

impl ChatService {
    pub async fn create_chat(&self, library_id: &str, model: ModelRef) -> Result<ChatSummary> {
        let library_id = library_id.to_owned();
        self.0
            .with(move |core, state| {
                let tx = state.db.transaction()?;
                let name: String = tx.query_row(
                    "SELECT name FROM libraries WHERE id=?1",
                    [&library_id],
                    |r| r.get(0),
                )?;
                let id = store::next_id(&tx, "chat")?;
                tx.execute(
                    "INSERT INTO chats VALUES(?1,'',?2,?3,?4,?5,?6,?6)",
                    params![
                        id,
                        library_id,
                        name,
                        model.provider_id,
                        model.model_id,
                        store::now_ms()
                    ],
                )?;
                let chat = summary(&tx, &id)?;
                tx.commit()?;
                core.change([DataChange::History]);
                Ok(chat)
            })
            .await
    }

    pub async fn get_chat(&self, id: &str) -> Result<ChatDetail> {
        let id = id.to_owned();
        self.0
            .with(move |_, state| {
                let mut detail = storage::detail(&state.db, &id)?;
                for turn in &mut detail.turns {
                    if let Some((_, status)) = state.unsaved_statuses.get(&turn.id) {
                        turn.status.status = status.clone();
                    }
                }
                if let Some(active) = state.answers.get(&id) {
                    *detail.turns.last_mut().expect("active turn is registered") =
                        active.turn.clone();
                }
                Ok(detail)
            })
            .await
    }

    pub async fn rename_chat(&self, id: &str, title: &str) -> Result<ChatSummary> {
        let id = id.to_owned();
        let title = title.trim().to_owned();
        self.0
            .with(move |core, state| {
                state.db.execute(
                    "UPDATE chats SET title=?1, updated_at=?2 WHERE id=?3",
                    params![title, store::now_ms(), id],
                )?;
                let chat = summary(&state.db, &id)?;
                core.change([DataChange::History]);
                Ok(chat)
            })
            .await
    }

    pub async fn switch_model(&self, id: &str, model: ModelRef) -> Result<ChatSummary> {
        let id = id.to_owned();
        self.0
            .with(move |core, state| {
                if summary(&state.db, &id)?.read_only {
                    return Err(Status::new(status::CHAT_READ_ONLY));
                }
                state.db.execute(
                    "UPDATE chats SET provider=?1, model=?2, updated_at=?3 WHERE id=?4",
                    params![model.provider_id, model.model_id, store::now_ms(), id],
                )?;
                core.change([DataChange::History]);
                summary(&state.db, &id)
            })
            .await
    }

    pub async fn privacy_notice_acknowledged(&self) -> Result<bool> {
        self.0
            .with(|_, state| storage::acknowledged(&state.db))
            .await
    }

    pub async fn acknowledge_privacy_notice(&self) -> Result<()> {
        self.0
            .with(|_, state| {
                state.db.execute(
                    "INSERT INTO chat_privacy VALUES(1) ON CONFLICT DO NOTHING",
                    [],
                )?;
                Ok(())
            })
            .await
    }

    pub async fn test_connection(
        &self,
        model_name: String,
        endpoint: Endpoint,
    ) -> Result<ConnectionTestResult> {
        let core = self.0.clone();
        background(move || {
            Ok(match probe(&core, model_name, endpoint) {
                Ok(ms) => ConnectionTestResult {
                    status: Status::new(status::OK),
                    latency_ms: Some(ms),
                },
                Err(status) => ConnectionTestResult {
                    status,
                    latency_ms: None,
                },
            })
        })
        .await
    }

    pub async fn ask(
        &self,
        id: &str,
        question: &str,
        model: TurnModel,
        endpoint: Endpoint,
    ) -> Result<AnswerStream> {
        if question.trim().is_empty() {
            return Err(Status::new(status::INVALID_ARGUMENT));
        }
        self.begin(id, Some(question.to_owned()), model, endpoint)
            .await
    }

    pub async fn retry_last(
        &self,
        id: &str,
        model: TurnModel,
        endpoint: Endpoint,
    ) -> Result<AnswerStream> {
        self.begin(id, None, model, endpoint).await
    }

    async fn begin(
        &self,
        id: &str,
        question: Option<String>,
        model: TurnModel,
        mut endpoint: Endpoint,
    ) -> Result<AnswerStream> {
        let id = id.to_owned();
        self.0
            .with(move |core, state| {
                if state.streams_suspended {
                    return Err(Status::new(status::NETWORK_INTERRUPTED));
                }
                let (turn, library) = storage::begin(state, &id, &model.model_ref, question)?;
                endpoint.timeout = Duration::from_secs(60);
                let active = Active::new(turn);
                let stream = active.subscribe(core, &id, &mut state.deleted_sources, false);
                let cancel = active.cancel.clone();
                state.answers.insert(id.clone(), active);
                core.change([DataChange::History]);
                core.runtime.spawn(streaming::run(
                    core.clone(),
                    id,
                    library,
                    model,
                    endpoint,
                    cancel,
                ));
                Ok(stream)
            })
            .await
    }

    pub async fn watch_active_turn(&self, id: &str) -> Result<Option<AnswerStream>> {
        let State {
            answers,
            deleted_sources,
            ..
        } = &mut *self.0.lock();
        Ok(answers
            .get(id)
            .map(|a| a.subscribe(&self.0, id, deleted_sources, true)))
    }

    pub async fn stop(&self, id: &str) -> Result<()> {
        let id = id.to_owned();
        self.0
            .with(move |core, state| {
                stop(core, state, &id, status::CANCELLED);
                Ok(())
            })
            .await
    }
}

fn probe(core: &Shared, model_name: String, mut endpoint: Endpoint) -> Result<i32> {
    endpoint.timeout = Duration::from_secs(15);
    let request = ChatRequest {
        model: model_name,
        messages: vec![ChatMessage {
            role: ChatRole::User,
            text: "Reply OK.".into(),
        }],
        max_output_tokens: 8,
    };
    let start = Instant::now();
    let mut stream = core
        .chat_client
        .stream(&endpoint, request, &CancelToken::new())?;
    loop {
        if let ChatEvent::Finished = stream.next().expect("chat streams have a terminal event")? {
            return i32::try_from(start.elapsed().as_millis())
                .map_err(|_| Status::new(status::INTERNAL));
        }
    }
}
