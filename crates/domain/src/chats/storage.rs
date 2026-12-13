use crate::{history, store, types::*, ModelRef, State};
use mk_ports::status;
use rusqlite::{params, Connection};

pub(crate) fn summary(db: &Connection, id: &str) -> Result<ChatSummary> {
    Ok(db
        .prepare_cached(
            "SELECT title,library_id,library_name,provider,model,created_at,updated_at,
        (SELECT count(*) FROM turns WHERE chat = ?1) FROM chats WHERE id = ?1",
        )?
        .query_row([id], |r| {
            let library_id: Option<String> = r.get(1)?;
            Ok(ChatSummary {
                id: id.to_owned(),
                title: r.get(0)?,
                read_only: library_id.is_none(),
                library_id,
                library_name: r.get(2)?,
                model: ModelRef {
                    provider_id: r.get(3)?,
                    model_id: r.get(4)?,
                },
                created_at: r.get(5)?,
                updated_at: r.get(6)?,
                turn_count: r.get(7)?,
            })
        })?)
}

pub(super) fn detail(db: &Connection, id: &str) -> Result<ChatDetail> {
    let summary = summary(db, id)?;
    let mut turns = Vec::new();
    let mut stmt = db.prepare(
        "SELECT id, question, answer, spans, code, provider, model, created_at
         FROM turns WHERE chat = ?1 ORDER BY id",
    )?;
    let mut sources = db.prepare(
        "SELECT c.snapshot,d.name,c.number FROM citations c
        LEFT JOIN live_documents d ON d.id=c.doc WHERE c.turn=?1 ORDER BY c.position",
    )?;
    let mut rows = stmt.query([id])?;
    while let Some(r) = rows.next()? {
        let id: String = r.get(0)?;
        let mut hits = sources.query([&id])?;
        let mut citations = Vec::new();
        while let Some(row) = hits.next()? {
            citations.push(Citation {
                index: row.get(2)?,
                source: history::source(row)?,
            });
        }
        let spans: String = r.get(3)?;
        turns.push(Turn {
            id,
            question: r.get(1)?,
            answer: r.get(2)?,
            citations,
            citation_spans: serde_json::from_str(&spans)
                .map_err(|_| Status::new(status::STORAGE_CORRUPTED))?,
            status: TurnStatus {
                status: Status::new(r.get(4)?),
            },
            model: ModelRef {
                provider_id: r.get(5)?,
                model_id: r.get(6)?,
            },
            created_at: r.get(7)?,
        });
    }
    Ok(ChatDetail { summary, turns })
}

pub(super) fn begin(
    state: &mut State,
    chat: &ChatSummary,
    question: Option<String>,
) -> Result<Turn> {
    let tx = state.db.transaction()?;
    let (question, replaced) = match question {
        Some(q) => (q, None),
        None => tx.query_row(
            "DELETE FROM turns WHERE id = (SELECT max(id) FROM turns WHERE chat = ?1)
             RETURNING question,id",
            [&chat.id],
            |r| Ok((r.get(0)?, Some(r.get::<_, String>(1)?))),
        )?,
    };
    let id = store::next_id(&tx, "turn")?;
    let created_at = store::now_ms();
    let title = if chat.title.is_empty() && chat.turn_count == 0 {
        question.chars().take(30).collect()
    } else {
        chat.title.clone()
    };
    tx.execute(
        "UPDATE chats SET title=?1,updated_at=?2 WHERE id=?3",
        params![title, created_at, chat.id],
    )?;
    tx.execute(
        "INSERT INTO turns VALUES(?1,?2,?3,'','[]',?4,?5,?6,?7)",
        params![
            id,
            chat.id,
            question,
            status::RUNNING,
            chat.model.provider_id,
            chat.model.model_id,
            created_at
        ],
    )?;
    tx.commit()?;
    if let Some(replaced) = replaced {
        state.unsaved_statuses.remove(&replaced);
    }
    Ok(Turn {
        id,
        question,
        answer: String::new(),
        citations: vec![],
        citation_spans: vec![],
        model: chat.model.clone(),
        status: TurnStatus {
            status: Status::new(status::RUNNING),
        },
        created_at,
    })
}

pub(super) fn save(db: &mut Connection, chat: &str, turn: &Turn) -> Result<()> {
    let tx = db.transaction()?;
    let spans = serde_json::to_string(&turn.citation_spans).expect("scalar ranges serialize");
    tx.execute(
        "UPDATE turns SET answer=?1, spans=?2, code=?3 WHERE id=?4",
        params![turn.answer, spans, turn.status.status.code, turn.id],
    )?;
    for (position, citation) in turn.citations.iter().enumerate() {
        let hit = citation.source.as_ref();
        let doc = hit.map(|h| &h.doc_id.0);
        let snapshot = hit.map(|h| serde_json::to_string(h).expect("hits serialize"));
        tx.execute(
            "INSERT INTO citations VALUES(?1,?2,?3,?4,?5) ON CONFLICT(turn,position) DO NOTHING",
            params![turn.id, position as i32, citation.index, doc, snapshot],
        )?;
    }
    tx.execute(
        "UPDATE chats SET updated_at=?1 WHERE id=?2",
        params![store::now_ms(), chat],
    )?;
    tx.commit()?;
    Ok(())
}
