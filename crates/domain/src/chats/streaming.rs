use super::storage;
use crate::{
    citations::Parser,
    jobs::check_cancel,
    rag,
    streams::{Subscription, Watchers},
    types::*,
    SearchService, Shared, State,
};
use mk_ports::{status, CancelToken, ChatEvent, DocId, Endpoint};
use std::{
    collections::BTreeSet,
    sync::{Arc, Mutex, Weak},
    time::Duration,
};

pub struct AnswerStream {
    core: Arc<Shared>,
    chat: String,
    turn: String,
    cancel: CancelToken,
    deleted: Arc<Mutex<BTreeSet<DocId>>>,
    subscription: Subscription<AnswerEvent>,
}

impl AnswerStream {
    pub async fn next(&self) -> Option<AnswerEvent> {
        let mut event = self.subscription.next().await?;
        let citations = match &mut event {
            AnswerEvent::CitationAdded { citation } => std::slice::from_mut(citation),
            AnswerEvent::Finished { turn } => turn.citations.as_mut_slice(),
            _ => return Some(event),
        };
        // Queued snapshots can outlive both the turn and its source document.
        let deleted = self.deleted.lock().expect("deleted sources mutex");
        for citation in citations {
            citation.source.take_if(|hit| deleted.contains(&hit.doc_id));
        }
        Some(event)
    }
    pub fn cancel(&self) {
        if self.cancel.is_cancelled() {
            return;
        }
        self.cancel.cancel();
        let core = self.core.clone();
        let chat = self.chat.clone();
        let turn = self.turn.clone();
        self.core.runtime.spawn_blocking(move || {
            let mut state = core.lock();
            if state.answers.get(&chat).is_some_and(|a| a.turn.id == turn) {
                finish(&core, &mut state, &chat, status::CANCELLED);
            }
        });
    }
}

pub(crate) struct Active {
    pub(super) turn: Turn,
    pub(crate) cancel: CancelToken,
    events: Watchers<AnswerEvent>,
    parser: Parser,
    sources: Vec<Option<Hit>>,
    dirty: bool,
}

impl Active {
    pub(super) fn new(turn: Turn) -> Self {
        Self {
            turn,
            cancel: CancelToken::new(),
            events: Watchers::default(),
            parser: Parser::default(),
            sources: Vec::new(),
            dirty: false,
        }
    }

    pub(super) fn subscribe(
        &self,
        core: &Arc<Shared>,
        id: &str,
        deleted_sources: &mut Weak<Mutex<BTreeSet<DocId>>>,
        replay: bool,
    ) -> AnswerStream {
        let mut initial = vec![AnswerEvent::Started {
            turn_id: self.turn.id.clone(),
            question: self.turn.question.clone(),
        }];
        if replay {
            initial.push(AnswerEvent::Delta {
                text: self.turn.answer.clone(),
            });
        }
        AnswerStream {
            core: core.clone(),
            chat: id.into(),
            turn: self.turn.id.clone(),
            cancel: self.cancel.clone(),
            deleted: deleted_sources.upgrade().unwrap_or_else(|| {
                let deleted = Arc::default();
                *deleted_sources = Arc::downgrade(&deleted);
                deleted
            }),
            subscription: self.events.subscribe(initial, false),
        }
    }

    pub(crate) fn update_document(&mut self, id: &DocId, name: Option<&str>) {
        let cited = self.turn.citations.iter_mut().map(|c| &mut c.source);
        for source in self.sources.iter_mut().chain(cited) {
            if let Some(hit) = source.as_mut().filter(|h| h.doc_id == *id) {
                match name {
                    Some(name) => hit.doc_name = name.into(),
                    None => *source = None,
                }
            }
        }
    }

    fn delta(&mut self, text: String) {
        if !text.is_empty() {
            self.turn.answer.push_str(&text);
            self.dirty = true;
            self.events.send(AnswerEvent::Delta { text });
        }
    }

    fn push(&mut self, text: &str) {
        let start = self.turn.citation_spans.len();
        let text = self
            .parser
            .push(text, self.sources.len(), &mut self.turn.citation_spans);
        self.delta(text);
        for span in &self.turn.citation_spans[start..] {
            let index = span.index;
            if !self.turn.citations.iter().any(|c| c.index == index) {
                let citation = Citation {
                    index,
                    source: self.sources[index as usize - 1].clone(),
                };
                self.turn.citations.push(citation.clone());
                self.events.send(AnswerEvent::CitationAdded { citation });
            }
        }
    }
}

pub(crate) fn stop(core: &Arc<Shared>, state: &mut State, id: &str, code: u32) {
    if let Some(active) = state.answers.get(id) {
        if active.cancel.is_cancelled() {
            finish(core, state, id, status::CANCELLED);
        } else {
            active.cancel.cancel();
            finish(core, state, id, code);
        }
    }
}

fn finish(core: &Arc<Shared>, state: &mut State, id: &str, code: u32) {
    let mut active = state.answers.remove(id).expect("registered turn");
    let pending = std::mem::take(&mut active.parser.pending);
    active.delta(pending);
    active.turn.status.status = Status::new(code);
    if let Err(error) = storage::save(&mut state.db, id, &active.turn) {
        // If the answer cannot be written, close the last committed checkpoint.
        active.turn.status.status = match state.db.execute(
            "UPDATE turns SET code = ?1 WHERE id = ?2",
            rusqlite::params![error.code, active.turn.id],
        ) {
            Ok(_) => error,
            Err(failure) => {
                let status = Status::from(failure);
                state
                    .unsaved_statuses
                    .insert(active.turn.id.clone(), (id.into(), status.clone()));
                status
            }
        };
    }
    core.change([DataChange::History]);
    active
        .events
        .send(AnswerEvent::Finished { turn: active.turn });
    active.events.close();
}

pub(super) async fn run(
    core: Arc<Shared>,
    id: String,
    library: String,
    model: TurnModel,
    endpoint: Endpoint,
    cancel: CancelToken,
) {
    let session = Session {
        core: Arc::downgrade(&core),
        id,
        cancel,
    };
    let result = session.answer(core, library, model, endpoint).await;
    tokio::task::spawn_blocking(move || {
        if let Some(core) = session.live_core() {
            let mut state = core.lock();
            if !session.cancel.is_cancelled() {
                if result.is_err() {
                    session.cancel.cancel();
                }
                finish(
                    &core,
                    &mut state,
                    &session.id,
                    result.map_or_else(|e| e.code, |_| status::OK),
                );
            }
        }
    })
    .await
    .expect("chat save panicked");
}

#[derive(Clone)]
struct Session {
    core: Weak<Shared>,
    id: String,
    cancel: CancelToken,
}

impl Session {
    // A late port result must not prolong the directory lock after stop.
    fn live_core(&self) -> Option<Arc<Shared>> {
        if self.cancel.is_cancelled() {
            return None;
        }
        self.core.upgrade()
    }

    async fn answer(
        &self,
        core: Arc<Shared>,
        library: String,
        model: TurnModel,
        endpoint: Endpoint,
    ) -> Result<()> {
        let id = self.id.clone();
        let cancel = self.cancel.clone();
        let (question, history) = core
            .with(move |_, state| {
                check_cancel(&cancel)?;
                let turn = &state.answers[&id].turn;
                let history = state
                    .db
                    .prepare(
                        "SELECT question,answer FROM turns WHERE chat=?1 AND id<?2 ORDER BY id",
                    )?
                    .query_map([&id, &turn.id], |r| {
                        Ok((r.get::<_, String>(0)?, r.get::<_, String>(1)?))
                    })?
                    .collect::<rusqlite::Result<Vec<_>>>()?;
                Ok((turn.question.clone(), history))
            })
            .await?;
        let query = match history.last() {
            Some((previous, _)) => format!("{question}\n{previous}"),
            None => question.clone(),
        };
        let results = SearchService(core.clone())
            .retrieve(library, query, rag::LIMIT, self.cancel.clone())
            .await?;
        let permit = core
            .capacity
            .clone()
            .acquire_owned()
            .await
            .expect("domain capacity stays open");
        let worker = self.clone();
        let mut reader = tokio::task::spawn_blocking(move || {
            let _permit = permit;
            let request = {
                let mut state = core.lock();
                check_cancel(&worker.cancel)?;
                let (hits, coverage) = results.resolve(&state.db)?;
                let active = state.answers.get_mut(&worker.id).expect("uncancelled turn");
                active.events.send(AnswerEvent::Retrieved {
                    hit_count: hits.len() as i32,
                    coverage,
                });
                let prompt = rag::system(&question, hits.iter().map(|h| h.snippet.as_str()));
                let (request, dropped) = rag::request(&model, prompt, question, history)?;
                if dropped > 0 {
                    active.events.send(AnswerEvent::HistoryTrimmed {
                        dropped_turns: dropped,
                    });
                }
                active.sources = hits.into_iter().map(Some).collect();
                request
            };
            check_cancel(&worker.cancel)?;
            let client = core.chat_client.clone();
            drop(core);
            let mut stream = client.stream(&endpoint, request, &worker.cancel)?;
            loop {
                match stream.next().expect("chat streams have a terminal event")? {
                    ChatEvent::Finished => return Ok(()),
                    ChatEvent::Delta { text } => {
                        let Some(core) = worker.live_core() else {
                            return Ok(());
                        };
                        let mut state = core.lock();
                        check_cancel(&worker.cancel)?;
                        state
                            .answers
                            .get_mut(&worker.id)
                            .expect("uncancelled turn")
                            .push(&text);
                    }
                }
            }
        });
        loop {
            tokio::select! {
                result = &mut reader => return result.expect("chat worker panicked"),
                _ = tokio::time::sleep(Duration::from_millis(500)) => self.checkpoint().await?,
            }
        }
    }

    async fn checkpoint(&self) -> Result<()> {
        let session = self.clone();
        // Release the strong reference on the writer, before the async task resumes.
        crate::background(move || {
            let Some(core) = session.live_core() else {
                return Err(Status::new(status::CANCELLED));
            };
            let mut state = core.lock();
            check_cancel(&session.cancel)?;
            let State { db, answers, .. } = &mut *state;
            let active = answers.get_mut(&session.id).expect("uncancelled turn");
            if active.dirty {
                storage::save(db, &session.id, &active.turn)?;
                active.dirty = false;
                core.change([DataChange::History]);
            }
            Ok(())
        })
        .await
    }
}
