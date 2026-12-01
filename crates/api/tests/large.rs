use std::collections::{BTreeMap, HashSet};
use std::future::Future;
use std::time::{Duration, Instant};

use mkcore::{CoreResult, DocumentQuery, DocumentSort, HistoryItem, PageRequest};

mod support;

async fn time_list<T>(
    times: &mut BTreeMap<&str, Vec<Duration>>,
    method: &'static str,
    call: impl Future<Output = CoreResult<T>>,
) -> T {
    let start = Instant::now();
    let result = call.await;
    let elapsed = start.elapsed();
    times.entry(method).or_default().push(elapsed);
    result.expect(method)
}

#[tokio::test(flavor = "multi_thread")]
async fn large_scenario_lists_all_records() {
    let dir = std::env::temp_dir().join(format!("mk-large-{}", std::process::id()));
    let core = support::open(dir.to_str().expect("UTF-8 temp directory"), "large").await;
    let mut times = BTreeMap::new();

    let query = DocumentQuery {
        group_id: None,
        name_contains: None,
        sort: DocumentSort::ImportedAtDesc,
    };
    let mut cursor = None;
    let mut document_cursors = HashSet::new();
    let mut document_ids = HashSet::new();
    let mut previous_import = i64::MAX;
    for index in 1..=10 {
        let page = time_list(
            &mut times,
            "list_documents",
            core.documents()
                .list_documents(query.clone(), PageRequest { cursor, limit: 200 }),
        )
        .await;
        assert_eq!(page.items.len(), 200, "document page {index}");
        assert_eq!(
            page.next_cursor.is_some(),
            index < 10,
            "document page {index}"
        );
        cursor = page.next_cursor;
        assert!(
            document_cursors.insert(cursor.clone()),
            "repeated document cursor"
        );
        for document in page.items {
            assert!(
                document_ids.insert(document.id),
                "duplicate document on page {index}"
            );
            assert!(
                document.imported_at <= previous_import,
                "document order on page {index}"
            );
            previous_import = document.imported_at;
        }
    }
    assert_eq!(document_ids.len(), 2_000);

    let mut cursor = None;
    let mut history_cursors = HashSet::new();
    let mut history_ids = HashSet::new();
    let mut previous_use = i64::MAX;
    for (index, expected_size) in [200, 200, 100].into_iter().enumerate() {
        let page_number = index + 1;
        let page = time_list(
            &mut times,
            "list_history",
            core.history()
                .list_history(PageRequest { cursor, limit: 200 }),
        )
        .await;
        assert_eq!(
            page.items.len(),
            expected_size,
            "history page {page_number}"
        );
        assert_eq!(
            page.next_cursor.is_some(),
            index < 2,
            "history page {page_number}"
        );
        cursor = page.next_cursor;
        assert!(
            history_cursors.insert(cursor.clone()),
            "repeated history cursor"
        );
        for item in page.items {
            let kind = std::mem::discriminant(&item);
            let (id, used_at) = match item {
                HistoryItem::Chat { chat } => (chat.id, chat.updated_at),
                HistoryItem::Search { search } => (search.id, search.created_at),
            };
            assert!(
                history_ids.insert((kind, id)),
                "duplicate history record on page {page_number}"
            );
            assert!(
                used_at <= previous_use,
                "history order on page {page_number}"
            );
            previous_use = used_at;
        }
    }
    assert_eq!(history_ids.len(), 500);

    let libraries = time_list(
        &mut times,
        "list_libraries",
        core.libraries().list_libraries(),
    )
    .await;
    assert_eq!(libraries.len(), 20);
    assert_eq!(
        libraries
            .into_iter()
            .map(|library| library.id)
            .collect::<HashSet<_>>()
            .len(),
        20
    );
    time_list(&mut times, "list_groups", core.groups().list_groups()).await;
    time_list(&mut times, "list_jobs", core.jobs().list_jobs()).await;
    time_list(
        &mut times,
        "list_models",
        core.embedding_models().list_models(),
    )
    .await;
    time_list(
        &mut times,
        "list_providers",
        core.providers().list_providers(),
    )
    .await;

    for (method, calls) in times {
        eprintln!(
            "large {method}: {} calls, first {:?}, max {:?}, total {:?}",
            calls.len(),
            calls[0],
            calls.iter().max().expect("at least one call per method"),
            calls.iter().sum::<Duration>(),
        );
    }

    drop(core);
    std::fs::remove_dir_all(dir).expect("remove large scenario temp directory");
}
