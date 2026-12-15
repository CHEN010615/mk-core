use crate::validation;

#[derive(uniffi::Object)]
pub struct ChatService {
    sh: Arc<Shared>,
}

struct Seg {
    text: String,
    cite: Option<i32>,
}

fn compose_answer(question: &str, hits: &[Hit]) -> Vec<Seg> {
    let answers = crate::fixtures::answers();
    if hits.is_empty() {
        return vec![Seg {
            text: answers.no_hits.clone(),
            cite: None,
        }];
    }
    let mut segs = vec![Seg {
        text: answers.intro.replace("{question}", question.trim()),
        cite: None,
    }];
    for (i, h) in hits.iter().take(answers.citation_limit).enumerate() {
        let sentence: String = h
            .snippet
            .split('。')
            .next()
            .expect("split 总有第一段")
            .to_string();
        segs.push(Seg {
            text: sentence,
            cite: None,
        });
        segs.push(Seg {
            text: format!("[{}]", i + 1),
            cite: Some(i as i32 + 1),
        });
        segs.push(Seg {
            text: answers.sentence_end.clone(),
            cite: None,
        });
    }
    segs.push(Seg {
        text: answers.outro.clone(),
        cite: None,
    });
    segs
}

fn emit(sh: &Arc<Shared>, chat_id: &str, ev: AnswerEvent, text: Option<&str>) {
    let mut st = sh.lock();
    let active = st
        .active
        .get_mut(chat_id)
        .expect("发事件时活动轮次仍由生成线程持有");
    if let Some(text) = text {
        active.text.push_str(text);
    }
    // §1.4：释放流只停止接收，移除已关闭的订阅者后继续生成。
    active.subs.retain(|s| s.send(ev.clone()).is_ok());
}

fn save_turn(st: &mut State, chat_id: &str, turn: &Turn) {
    if let Some(chat) = st.chats.iter_mut().find(|chat| chat.id == chat_id) {
        let saved = chat
            .turns
            .iter_mut()
            .find(|saved| saved.id == turn.id)
            .expect("正在生成的轮次在对话存在时不会删除");
        *saved = turn.clone();
        if turn.status.status.code != status::RUNNING {
            chat.updated_at = now_ms();
        }
    }
}

#[cfg(test)]
#[test]
fn saving_a_turn_only_updates_chat_recency_when_it_finishes() {
    let mut state = State::new("default", 1.0);
    let chat = &mut state.chats[0];
    let chat_id = chat.id.clone();
    chat.updated_at = 0;
    let mut turn = chat.turns[0].clone();
    turn.status.status = Status::new(status::RUNNING);

    save_turn(&mut state, &chat_id, &turn);
    assert_eq!(state.chats[0].updated_at, 0);

    turn.status.status = Status::new(status::OK);
    save_turn(&mut state, &chat_id, &turn);
    assert!(state.chats[0].updated_at > 0);
}

fn finish_turn(st: &mut State, chat_id: &str, turn: &Turn) -> ActiveTurn {
    save_turn(st, chat_id, turn);
    st.active
        .remove(chat_id)
        .expect("生成线程拥有该活动轮次，直到完成时移除")
}

async fn run_turn(
    shared: std::sync::Weak<Shared>,
    chat_id: String,
    mut turn: Turn,
    hits: Vec<Hit>,
    coverage: SearchCoverage,
    history: Result<i32, Status>,
    ctl: Arc<ActiveCtl>,
) {
    let Some(sh) = shared.upgrade() else {
        return;
    };
    let question = turn.question.clone();
    emit(
        &sh,
        &chat_id,
        AnswerEvent::Started {
            turn_id: turn.id.clone(),
            question: question.clone(),
        },
        None,
    );
    emit(
        &sh,
        &chat_id,
        AnswerEvent::Retrieved {
            hit_count: hits.len() as i32,
            coverage,
        },
        None,
    );
    if let Ok(dropped @ 1..) = history {
        emit(
            &sh,
            &chat_id,
            AnswerEvent::HistoryTrimmed {
                dropped_turns: dropped,
            },
            None,
        );
    }
    let failure = if let Err(status) = history {
        Some(status)
    } else if sh.errors_scenario {
        crate::fake_errors::answer(&question)
    } else {
        None
    };
    let tick = sh.tick();
    drop(sh);
    let mut status = TurnStatus {
        status: Status::new(status::OK),
    };
    'outer: for seg in compose_answer(&question, &hits) {
        let pieces: Vec<String> = if seg.cite.is_some() {
            vec![seg.text]
        } else {
            seg.text
                .chars()
                .collect::<Vec<_>>()
                .chunks(3)
                .map(|c| c.iter().collect())
                .collect()
        };
        for piece in pieces {
            tokio::time::sleep(tick).await;
            if ctl.interrupt.load(Ordering::SeqCst) {
                status = TurnStatus {
                    status: Status::new(status::NETWORK_INTERRUPTED),
                };
                break 'outer;
            }
            if ctl.stop.load(Ordering::SeqCst) {
                status = TurnStatus {
                    status: Status::new(status::CANCELLED),
                };
                break 'outer;
            }
            if let Some(error) = failure {
                let retain_partial = matches!(
                    error.code,
                    status::RATE_LIMITED | status::NETWORK_INTERRUPTED
                );
                if !retain_partial || !turn.answer.is_empty() {
                    status = TurnStatus { status: error };
                    break 'outer;
                }
            }
            let Some(sh) = shared.upgrade() else {
                return;
            };
            let prior_len = turn.answer.len();
            turn.answer.push_str(&piece);
            let citation = seg.cite.map(|index| Citation {
                index,
                source: Some(hits[index as usize - 1].clone()),
            });
            if let Some(citation) = &citation {
                turn.citations.push(citation.clone());
            }
            // The checkpoint must contain each delta before it reaches observers (§7.2).
            if let Err(CoreError::Failure { status: error }) = sh.with(|st| {
                save_turn(st, &chat_id, &turn);
                Ok(())
            }) {
                turn.answer.truncate(prior_len);
                if citation.is_some() {
                    turn.citations.pop();
                }
                status = TurnStatus { status: error };
                break 'outer;
            }
            emit(
                &sh,
                &chat_id,
                AnswerEvent::Delta {
                    text: piece.clone(),
                },
                Some(&piece),
            );
            if let Some(citation) = citation {
                emit(&sh, &chat_id, AnswerEvent::CitationAdded { citation }, None);
            }
        }
    }
    let Some(sh) = shared.upgrade() else {
        return;
    };
    turn.citation_spans = citation_spans(&turn.answer);
    turn.status = status;
    let published = sh.with(|st| {
        st.dirty.insert(DataChange::History);
        Ok(finish_turn(st, &chat_id, &turn))
    });
    let active = match published {
        Ok(active) => active,
        Err(CoreError::Failure { status: error }) => {
            // A failed write still ends the live stream and exposes the error to the caller.
            turn.status = TurnStatus { status: error };
            let active = finish_turn(&mut sh.lock(), &chat_id, &turn);
            sh.notify(DataChange::History);
            active
        }
    };
    for subscriber in active.subs {
        // §1.4：观察者可以先释放流，回答仍须保存并完成。
        let _ = subscriber.send(AnswerEvent::Finished { turn: turn.clone() });
    }
}

impl ChatService {
    fn begin_turn(
        &self,
        chat_id: &str,
        question: Option<String>,
        config: ChatConfig,
        api_key: &str,
    ) -> CoreResult<Arc<AnswerStream>> {
        validation::model_ref(&config.model_ref)?;
        validation::budget(config.context_window, config.max_output)?;
        validation::target(&config.target, api_key)?;
        let (tx, rx) = unbounded_channel();
        let ctl = Arc::new(ActiveCtl::default());
        let (turn, hits, coverage, dropped) = self.sh.with(|st| {
            if st.streams_suspended {
                return Err(fail(status::NETWORK_INTERRUPTED));
            }
            let ci = st
                .chats
                .iter()
                .position(|c| c.id == chat_id)
                .ok_or_else(|| fail(status::NOT_FOUND))?;
            let Some(lib_id) = st.chats[ci].library_id.clone() else {
                return Err(fail(status::CHAT_READ_ONLY));
            };
            if st.active.contains_key(chat_id) {
                return Err(fail(status::CHAT_BUSY));
            }
            let is_retry = question.is_none();
            let question = match question {
                Some(question) => question,
                None => st.chats[ci]
                    .turns
                    .last()
                    .filter(|t| t.status.status.is_failure())
                    .ok_or_else(|| fail(status::NOT_ALLOWED))?
                    .question
                    .clone(),
            };
            if !st.privacy_ack {
                return Err(fail(status::PRIVACY_NOTICE_REQUIRED));
            }
            if config.model_ref != st.chats[ci].model {
                return Err(fail(status::INVALID_ARGUMENT));
            }
            let li = st
                .lib_idx(&lib_id)
                .ok_or_else(|| fail(status::CHAT_READ_ONLY))?;
            let (hits, coverage) = st.search_hits(&st.libs[li], &question, 5);
            let turn_id = st.new_id("turn");
            if st.chats[ci].title.is_empty() {
                st.chats[ci].title = question.chars().take(30).collect();
            }
            if is_retry {
                st.chats[ci].turns.pop();
            }
            // Fake retains the fixture's eight-turn limit. A real request uses the full M3 budget.
            let input = question.chars().count()
                + hits
                    .iter()
                    .map(|h| h.snippet.chars().count())
                    .sum::<usize>();
            let dropped =
                if input > (config.context_window - config.max_output.min(2048)).max(0) as usize {
                    Err(Status::new(status::CONTEXT_TOO_SMALL))
                } else {
                    Ok((st.chats[ci].turns.len() as i32 - 8).max(0))
                };
            let turn = Turn {
                id: turn_id.clone(),
                question: question.clone(),
                answer: String::new(),
                citations: vec![],
                citation_spans: vec![],
                model: config.model_ref,
                status: TurnStatus {
                    status: Status::new(status::RUNNING),
                },
                created_at: now_ms(),
            };
            st.chats[ci].turns.push(turn.clone());
            st.active.insert(
                chat_id.to_string(),
                ActiveTurn {
                    ctl: ctl.clone(),
                    turn_id: turn_id.clone(),
                    question: question.clone(),
                    text: String::new(),
                    subs: vec![tx],
                },
            );
            st.dirty.insert(DataChange::History);
            Ok((turn, hits, coverage, dropped))
        })?;
        runtime().spawn(run_turn(
            Arc::downgrade(&self.sh),
            chat_id.to_string(),
            turn,
            hits,
            coverage,
            dropped,
            ctl.clone(),
        ));
        Ok(Arc::new(AnswerStream {
            _sh: self.sh.clone(),
            rx: AsyncMutex::new(rx),
            ctl,
        }))
    }
}

#[uniffi::export(async_runtime = "tokio")]
impl ChatService {
    pub async fn create_chat(
        &self,
        library_id: String,
        model: ModelRef,
    ) -> CoreResult<ChatSummary> {
        validation::model_ref(&model)?;
        self.sh.with(|st| {
            let li = st
                .lib_idx(&library_id)
                .ok_or_else(|| fail(status::NOT_FOUND))?;
            let id = st.new_id("chat");
            let now = now_ms();
            let rec = ChatRec {
                id,
                title: String::new(),
                library_id: Some(library_id),
                library_name: st.libs[li].name.clone(),
                model,
                turns: vec![],
                created_at: now,
                updated_at: now,
            };
            let s = st.chat_summary(&rec);
            st.chats.push(rec);
            st.dirty.insert(DataChange::History);
            Ok(s)
        })
    }

    pub async fn get_chat(&self, id: String) -> CoreResult<ChatDetail> {
        let st = self.sh.lock();
        let c = st
            .chats
            .iter()
            .find(|c| c.id == id)
            .ok_or_else(|| fail(status::NOT_FOUND))?;
        Ok(ChatDetail {
            summary: st.chat_summary(c),
            turns: c.turns.clone(),
        })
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
        self.begin_turn(&id, Some(question), config, &api_key)
    }

    pub async fn retry_last(
        &self,
        id: String,
        config: ChatConfig,
        api_key: String,
    ) -> CoreResult<Arc<AnswerStream>> {
        self.begin_turn(&id, None, config, &api_key)
    }

    pub fn fits_rag(&self, context_window: i32, max_output: i32) -> CoreResult<bool> {
        validation::budget(context_window, max_output)?;
        Ok(context_window >= 4193 + max_output.min(2048))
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
        drop(api_key);
        tokio::time::sleep(Duration::from_millis(300).div_f32(self.sh.speed)).await;
        if self.sh.errors_scenario {
            if let Some(status) = crate::fake_errors::connection(target.model_name.trim()) {
                return Ok(ConnectionTestResult {
                    status,
                    latency_ms: None,
                });
            }
        }
        Ok(ConnectionTestResult {
            status: Status::new(status::OK),
            latency_ms: Some(120),
        })
    }

    pub async fn privacy_notice_acknowledged(&self) -> CoreResult<bool> {
        Ok(self.sh.lock().privacy_ack)
    }

    pub async fn acknowledge_privacy_notice(&self) -> CoreResult<()> {
        self.sh.with(|st| {
            st.privacy_ack = true;
            Ok(())
        })
    }

    /// 重新接上正在生成的回答：先发 Started 和包含已生成全部文本的 Delta
    pub async fn watch_active_turn(&self, id: String) -> CoreResult<Option<Arc<AnswerStream>>> {
        let mut st = self.sh.lock();
        let Some(a) = st.active.get_mut(&id) else {
            return Ok(None);
        };
        let (tx, rx) = unbounded_channel();
        tx.send(AnswerEvent::Started {
            turn_id: a.turn_id.clone(),
            question: a.question.clone(),
        })
        .expect("新建回答流的接收端仍然存活");
        tx.send(AnswerEvent::Delta {
            text: a.text.clone(),
        })
        .expect("新建回答流的接收端仍然存活");
        a.subs.push(tx);
        Ok(Some(Arc::new(AnswerStream {
            _sh: self.sh.clone(),
            rx: AsyncMutex::new(rx),
            ctl: a.ctl.clone(),
        })))
    }

    pub async fn stop(&self, id: String) -> CoreResult<()> {
        if let Some(a) = self.sh.lock().active.get(&id) {
            a.ctl.stop.store(true, Ordering::SeqCst);
        }
        Ok(())
    }

    pub async fn switch_model(&self, id: String, model: ModelRef) -> CoreResult<ChatSummary> {
        validation::model_ref(&model)?;
        self.sh.with(|st| {
            let ci = st
                .chats
                .iter()
                .position(|c| c.id == id)
                .ok_or_else(|| fail(status::NOT_FOUND))?;
            if st.chats[ci].library_id.is_none() {
                return Err(fail(status::CHAT_READ_ONLY));
            }
            st.chats[ci].model = model;
            st.dirty.insert(DataChange::History);
            Ok(st.chat_summary(&st.chats[ci]))
        })
    }

    pub async fn rename_chat(&self, id: String, title: String) -> CoreResult<ChatSummary> {
        self.sh.with(|st| {
            let ci = st
                .chats
                .iter()
                .position(|c| c.id == id)
                .ok_or_else(|| fail(status::NOT_FOUND))?;
            st.chats[ci].title = title.trim().to_string();
            st.dirty.insert(DataChange::History);
            Ok(st.chat_summary(&st.chats[ci]))
        })
    }
}
