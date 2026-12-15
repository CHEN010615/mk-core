use mk_ports::status;
use mkcore::*;
use serde_json::Value;

#[path = "support/chat.rs"]
mod chat;
mod support;
use chat::chat_config;
use support::open;

const PDF: &[u8] = include_bytes!("../fixtures/pdf/sample.pdf");
const PASSAGES: &str = include_str!("../fixtures/pdf/passages.json");

fn assert_rect(rect: &PdfRect, expected: &Value) {
    assert_eq!(rect.x, expected["x"].as_f64().unwrap() as f32);
    assert_eq!(rect.y, expected["y"].as_f64().unwrap() as f32);
    assert_eq!(rect.width, expected["width"].as_f64().unwrap() as f32);
    assert_eq!(rect.height, expected["height"].as_f64().unwrap() as f32);
}

async fn assert_pdf_hit(core: &Core, hit: &Hit) {
    let passages: Vec<Value> = serde_json::from_str(PASSAGES).unwrap();
    let passage = passages
        .iter()
        .find(|passage| passage["text"] == hit.snippet)
        .expect("hit snippet must come from the sample PDF");
    let expected = &passage["location"];
    let location = &hit.location;
    assert_eq!(location.page, expected["page"].as_i64().unwrap() as i32);
    assert_eq!(
        location.rotation,
        expected["rotation"].as_i64().unwrap() as i32
    );
    assert_rect(&location.crop_box, &expected["crop_box"]);
    for (actual, key) in [
        (&location.rects, "rects"),
        (&location.display_rects, "display_rects"),
    ] {
        let expected = expected[key].as_array().unwrap();
        assert_eq!(actual.len(), expected.len());
        for (rect, coords) in actual.iter().zip(expected) {
            assert_rect(rect, coords);
        }
    }
    let path = core
        .documents()
        .pdf_file_path(hit.doc_id.clone())
        .await
        .unwrap();
    assert_eq!(std::fs::read(path).unwrap(), PDF);
}

#[tokio::test(flavor = "multi_thread")]
async fn search_results_and_saved_hits_use_sample_pdf_coordinates() {
    let core = open("/tmp/mk-search-pdf-fixture", "default").await;
    let search = core
        .search()
        .search("lib-1".into(), "检索".into(), 20)
        .await
        .unwrap();
    assert!(search.hits.iter().any(|hit| hit.location.page == 1));
    assert!(search.hits.iter().any(|hit| hit.location.page == 2));
    for hit in &search.hits {
        assert_pdf_hit(&core, hit).await;
    }

    for id in [search.search_id, "search-1".into()] {
        let record = core.history().get_search(id).await.unwrap();
        assert!(!record.hits.is_empty());
        for hit in &record.hits {
            assert_pdf_hit(&core, hit.as_ref().unwrap()).await;
        }
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn live_and_seeded_citations_use_sample_pdf_coordinates() {
    let core = open("/tmp/mk-citation-pdf-fixture", "default").await;
    let chats = core.chats();
    let seeded = chats.get_chat("chat-0".into()).await.unwrap();
    assert_pdf_hit(&core, seeded.turns[0].citations[0].source.as_ref().unwrap()).await;

    let chat = chats
        .create_chat("lib-1".into(), chat_config().model_ref)
        .await
        .unwrap();
    let stream = chats
        .ask(
            chat.id.clone(),
            "混合检索".into(),
            chat_config(),
            "test-key".into(),
        )
        .await
        .unwrap();
    let turn = loop {
        if let AnswerEvent::Finished { turn } = stream.next().await.unwrap() {
            break turn;
        }
    };
    assert_eq!(turn.status.status.code, status::OK);
    assert!(!turn.citations.is_empty());
    for citation in &turn.citations {
        assert_pdf_hit(&core, citation.source.as_ref().unwrap()).await;
    }
    let saved = chats.get_chat(chat.id).await.unwrap();
    assert_eq!(saved.turns[0].citations.len(), turn.citations.len());
    for citation in &saved.turns[0].citations {
        assert_pdf_hit(&core, citation.source.as_ref().unwrap()).await;
    }
}
