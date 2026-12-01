#[derive(uniffi::Object)]
pub struct ChatService {
    sh: Arc<Shared>,
}

struct Seg {
    text: String,
    cite: Option<i32>,
}

fn compose_answer(question: &str, hits: &[Hit]) -> Vec<Seg> {
    if hits.is_empty() {
        return vec![Seg {
            text: "资料中没有找到与这个问题相关的内容。".into(),
            cite: None,
        }];
    }
    let mut segs = vec![Seg {
        text: format!("关于「{}」，资料中提到：", question.trim()),
        cite: None,
    }];
    for (i, h) in hits.iter().take(3).enumerate() {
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
            text: "。".into(),
            cite: None,
        });
    }
    segs.push(Seg {
        text: "以上内容来自你选择的向量库。".into(),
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

async fn run_turn(
    sh: Arc<Shared>,
    chat_id: String,
    turn: Turn,
    hits: Vec<Hit>,
    coverage: SearchCoverage,
    dropped: i32,
    ctl: Arc<ActiveCtl>,
) {
    let turn_id = turn.id.clone();
    let question = turn.question.clone();
    emit(
        &sh,
        &chat_id,
        AnswerEvent::Started {
            turn_id: turn_id.clone(),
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
    if dropped > 0 {
        emit(
            &sh,
            &chat_id,
            AnswerEvent::HistoryTrimmed {
                dropped_turns: dropped,
            },
            None,
        );
    }
    let mut answer = String::new();
    let mut citations: Vec<Citation> = vec![];
    let mut status = TurnStatus::Complete;
    'outer: for seg in compose_answer(&question, &hits) {
        let pieces: Vec<String> = if seg.cite.is_some() {
            vec![seg.text.clone()]
        } else {
            seg.text
                .chars()
                .collect::<Vec<_>>()
                .chunks(3)
                .map(|c| c.iter().collect())
                .collect()
        };
        for piece in pieces {
            tokio::time::sleep(sh.tick()).await;
            if ctl.interrupt.load(Ordering::SeqCst) {
                status = TurnStatus::Failed {
                    error: ErrorInfo::new(ErrorCode::NetworkInterrupted, "后台时间用完"),
                };
                break 'outer;
            }
            if ctl.stop.load(Ordering::SeqCst) {
                status = TurnStatus::Stopped;
                break 'outer;
            }
            answer.push_str(&piece);
            {
                // 边生成边保存（§7.2）
                let mut st = sh.lock();
                if let Some(c) = st.chats.iter_mut().find(|c| c.id == chat_id) {
                    let t = c
                        .turns
                        .iter_mut()
                        .find(|t| t.id == turn_id)
                        .expect("正在生成的轮次在对话存在时不会删除");
                    t.answer = answer.clone();
                }
            }
            emit(
                &sh,
                &chat_id,
                AnswerEvent::Delta {
                    text: piece.clone(),
                },
                Some(&piece),
            );
        }
        if let Some(n) = seg.cite {
            let c = Citation {
                index: n,
                source: Some(hits[n as usize - 1].clone()),
            };
            citations.push(c.clone());
            emit(
                &sh,
                &chat_id,
                AnswerEvent::CitationAdded { citation: c },
                None,
            );
        }
    }
    let turn = Turn {
        citation_spans: citation_spans(&answer),
        answer,
        citations,
        status,
        ..turn
    };
    sh.with(|st| {
        if let Some(c) = st.chats.iter_mut().find(|c| c.id == chat_id) {
            let t = c
                .turns
                .iter_mut()
                .find(|t| t.id == turn_id)
                .expect("正在生成的轮次在对话存在时不会删除");
            *t = turn.clone();
            c.updated_at = now_ms();
        }
        let active = st
            .active
            .remove(&chat_id)
            .expect("生成线程拥有该活动轮次，直到完成时移除");
        for subscriber in active.subs {
            // §1.4：观察者可以先释放流，回答仍须保存并完成。
            let _ = subscriber.send(AnswerEvent::Finished { turn: turn.clone() });
        }
        st.dirty.insert(DataChange::History);
    });
}

impl ChatService {
    fn begin_turn(
        &self,
        chat_id: &str,
        question: String,
        is_retry: bool,
    ) -> CoreResult<Arc<AnswerStream>> {
        let (tx, rx) = unbounded_channel();
        let ctl = Arc::new(ActiveCtl::default());
        let (turn, hits, coverage, dropped) = self.sh.with(|st| {
            let ci = st
                .chats
                .iter()
                .position(|c| c.id == chat_id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "chat"))?;
            let Some(lib_id) = st.chats[ci].library_id.clone() else {
                return Err(fail(ErrorCode::ChatReadOnly, "向量库已删除"));
            };
            if st.active.contains_key(chat_id) {
                return Err(fail(ErrorCode::ChatBusy, "上一轮还在生成"));
            }
            if is_retry {
                match st.chats[ci].turns.last().map(|t| t.status.clone()) {
                    Some(TurnStatus::Stopped) | Some(TurnStatus::Failed { .. }) => {}
                    _ => {
                        return Err(fail(
                            ErrorCode::NotAllowed,
                            "只能重新生成 Stopped 或 Failed 的最后一轮",
                        ))
                    }
                }
            }
            if !st.privacy_ack {
                return Err(fail(ErrorCode::PrivacyNoticeRequired, "需要先确认联网提示"));
            }
            let model = st.chats[ci].model.clone();
            let p = st
                .providers
                .iter()
                .find(|p| {
                    p.id == model.provider_id && p.models.iter().any(|m| m.id == model.model_id)
                })
                .ok_or_else(|| fail(ErrorCode::ModelNotConfigured, "模型不存在"))?;
            if !p.has_key {
                return Err(fail(ErrorCode::ApiKeyMissing, "没有设置 API Key"));
            }
            let li = st
                .lib_idx(&lib_id)
                .ok_or_else(|| fail(ErrorCode::ChatReadOnly, "向量库已删除"))?;
            let (hits, coverage) = st.search_hits(&st.libs[li], &question, 5);
            let turn_id = st.new_id("turn");
            if st.chats[ci].title.is_empty() {
                st.chats[ci].title = question.chars().take(30).collect();
            }
            if is_retry {
                st.chats[ci].turns.pop();
            }
            let dropped = (st.chats[ci].turns.len() as i32 - 8).max(0);
            let turn = Turn {
                id: turn_id.clone(),
                question: question.clone(),
                answer: String::new(),
                citations: vec![],
                citation_spans: vec![],
                model: model.clone(),
                status: TurnStatus::InProgress,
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
            self.sh.clone(),
            chat_id.to_string(),
            turn,
            hits,
            coverage,
            dropped,
            ctl.clone(),
        ));
        Ok(Arc::new(AnswerStream {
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
        model: Option<ModelRef>,
    ) -> CoreResult<ChatSummary> {
        self.sh.with(|st| {
            let li = st
                .lib_idx(&library_id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "library"))?;
            let model = model
                .or_else(|| st.default_model.clone())
                .ok_or_else(|| fail(ErrorCode::ModelNotConfigured, "没有默认模型"))?;
            if !st.providers.iter().any(|p| {
                p.id == model.provider_id && p.models.iter().any(|m| m.id == model.model_id)
            }) {
                return Err(fail(ErrorCode::ModelNotConfigured, "模型不存在"));
            }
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
            .ok_or_else(|| fail(ErrorCode::NotFound, "chat"))?;
        Ok(ChatDetail {
            summary: st.chat_summary(c),
            turns: c.turns.clone(),
        })
    }

    pub async fn ask(&self, id: String, question: String) -> CoreResult<Arc<AnswerStream>> {
        if question.trim().is_empty() {
            return Err(fail(ErrorCode::InvalidArgument, "问题为空"));
        }
        self.begin_turn(&id, question, false)
    }

    /// 只能用于状态为 Stopped 或 Failed 的最后一轮
    pub async fn retry_last(&self, id: String) -> CoreResult<Arc<AnswerStream>> {
        let question = {
            let st = self.sh.lock();
            let c = st
                .chats
                .iter()
                .find(|c| c.id == id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "chat"))?;
            c.turns
                .last()
                .map(|t| t.question.clone())
                .ok_or_else(|| fail(ErrorCode::NotAllowed, "没有可重新生成的轮次"))?
        };
        self.begin_turn(&id, question, true)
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
        self.sh.with(|st| {
            let ci = st
                .chats
                .iter()
                .position(|c| c.id == id)
                .ok_or_else(|| fail(ErrorCode::NotFound, "chat"))?;
            if st.chats[ci].library_id.is_none() {
                return Err(fail(ErrorCode::ChatReadOnly, "向量库已删除"));
            }
            if !st.providers.iter().any(|p| {
                p.id == model.provider_id && p.models.iter().any(|m| m.id == model.model_id)
            }) {
                return Err(fail(ErrorCode::ModelNotConfigured, "模型不存在"));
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
                .ok_or_else(|| fail(ErrorCode::NotFound, "chat"))?;
            st.chats[ci].title = title.trim().to_string();
            st.dirty.insert(DataChange::History);
            Ok(st.chat_summary(&st.chats[ci]))
        })
    }
}
