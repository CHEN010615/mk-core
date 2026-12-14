mod storage;
mod streaming;

pub(crate) use storage::summary;
pub use streaming::AnswerStream;
pub(crate) use streaming::{stop, Active};

use crate::{background, providers, store, types::*, ModelRef, Shared, State};
use mk_ports::status;
use rusqlite::{params, OptionalExtension};
use std::sync::Arc;

pub struct ChatService(pub(crate) Arc<Shared>);

impl ChatService {
    pub async fn create_chat(
        &self,
        library_id: &str,
        model: Option<ModelRef>,
    ) -> Result<ChatSummary> {
        let library_id = library_id.to_owned();
        self.0
            .with(move |core, state| {
                let tx = state.db.transaction()?;
                let name: String = tx.query_row(
                    "SELECT name FROM libraries WHERE id=?1",
                    [&library_id],
                    |r| r.get(0),
                )?;
                let model = match model {
                    Some(m) => m,
                    None => providers::default_model(&tx)?
                        .ok_or_else(|| Status::new(status::MODEL_NOT_CONFIGURED))?,
                };
                providers::model(&tx, &model)?;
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
                providers::model(&state.db, &model)?;
                state.db.execute(
                    "UPDATE chats SET provider=?1, model=?2, updated_at=?3 WHERE id=?4",
                    params![model.provider_id, model.model_id, store::now_ms(), id],
                )?;
                core.change([DataChange::History]);
                summary(&state.db, &id)
            })
            .await
    }

    pub async fn ask(&self, id: &str, question: &str) -> Result<AnswerStream> {
        if question.trim().is_empty() {
            return Err(Status::new(status::INVALID_ARGUMENT));
        }
        self.begin(id, Some(question.to_owned())).await
    }

    pub async fn retry_last(&self, id: &str) -> Result<AnswerStream> {
        self.begin(id, None).await
    }

    async fn begin(&self, id: &str, question: Option<String>) -> Result<AnswerStream> {
        let core = self.0.clone();
        let id = id.to_owned();
        background(move || {
            let (selected, suspended) = {
                let state = core.lock();
                let chat = available(&state, &id, question.is_none())?;
                if !providers::acknowledged(&state.db)? {
                    return Err(Status::new(status::PRIVACY_NOTICE_REQUIRED));
                }
                (chat.model, state.streams_suspended.clone())
            };
            // A platform key lookup can block. Recheck the chat before replacing any turn.
            let endpoint = providers::endpoint(&core, &selected)?;
            let mut state = core.lock();
            if suspended.is_cancelled() {
                return Err(Status::new(status::NETWORK_INTERRUPTED));
            }
            let mut chat = available(&state, &id, question.is_none())?;
            // A switch during the key lookup applies to the next question.
            chat.model = selected;
            let model = providers::model(&state.db, &chat.model)?;
            let turn = storage::begin(&mut state, &chat, question)?;
            let library = chat.library_id.expect("writable chat");
            let active = Active::new(turn);
            let stream = active.subscribe(&core, &id, &mut state.deleted_sources, false);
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

fn available(state: &State, id: &str, retry: bool) -> Result<ChatSummary> {
    let chat = summary(&state.db, id)?;
    if chat.read_only {
        return Err(Status::new(status::CHAT_READ_ONLY));
    }
    if state.answers.contains_key(id) {
        return Err(Status::new(status::CHAT_BUSY));
    }
    if retry {
        let last = state
            .db
            .query_row(
                "SELECT id,code FROM turns WHERE chat=?1 ORDER BY id DESC LIMIT 1",
                [id],
                |r| Ok((r.get::<_, String>(0)?, r.get::<_, u32>(1)?)),
            )
            .optional()?;
        if !last.is_some_and(|(id, code)| code >= 40000 || state.unsaved_statuses.contains_key(&id))
        {
            return Err(Status::new(status::NOT_ALLOWED));
        }
    }
    Ok(chat)
}
