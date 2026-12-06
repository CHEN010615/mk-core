use std::num::NonZeroUsize;
use std::sync::{Arc, Barrier};

use mk_index::{IndexOptions, SqliteIndexStore};
use mk_ports::conformance::index_store_suite;
use mk_ports::{
    CancelToken, Chunk, ChunkId, DocId, DocSet, EmbeddingProfile, IndexStore, Pooling, PortError,
    Rect, Vector,
};
use rusqlite::Connection;
use tempfile::TempDir;

fn options(vector_cache_bytes: usize) -> IndexOptions {
    IndexOptions {
        read_connections: NonZeroUsize::new(2).unwrap(),
        vector_cache_bytes,
    }
}

fn open(dir: &TempDir) -> SqliteIndexStore {
    SqliteIndexStore::open(dir.path().join("index.sqlite"), options(16 * 1024 * 1024)).unwrap()
}

fn profile() -> EmbeddingProfile {
    EmbeddingProfile {
        model_id: "model".into(),
        model_sha256: [77; 32],
        dimensions: NonZeroUsize::new(2).unwrap(),
        max_tokens: 512,
        document_prefix: "passage: ".into(),
        query_prefix: "query: ".into(),
        pooling: Pooling::Mean,
        quantization: "q8".into(),
        preprocessing_version: 1,
    }
}

fn chunk(doc: &DocId, id: &str, text: &str) -> Chunk {
    Chunk {
        doc_id: doc.clone(),
        id: ChunkId(id.into()),
        page: 2,
        char_range: 3..3 + text.chars().count(),
        text: text.into(),
        line_rects: vec![Rect {
            x: 10.0,
            y: 20.0,
            width: 30.0,
            height: 5.0,
        }],
    }
}

#[test]
fn sqlite_index_passes_the_store_contract() {
    let dir = TempDir::new().unwrap();
    index_store_suite(|| Ok(Box::new(open(&dir)))).unwrap();
}

#[test]
fn replacement_rolls_back_after_a_storage_constraint_failure() {
    let dir = TempDir::new().unwrap();
    let index = open(&dir);
    let doc = DocId("first".into());
    let other = DocId("second".into());
    let old = chunk(&doc, "old", "中文 original");
    let replacement = chunk(&doc, "replacement", "new");
    let conflicting = chunk(&doc, "occupied", "conflict");
    index.put_chunks(&doc, std::slice::from_ref(&old)).unwrap();
    index
        .put_chunks(&other, &[chunk(&other, "occupied", "other")])
        .unwrap();
    index
        .put_vectors(&doc, &profile(), &[Vector(vec![1.0, 0.0])])
        .unwrap();
    assert!(index.put_chunks(&doc, &[replacement, conflicting]).is_err());
    let docs = [doc.clone()].into_iter().collect();
    let cancel = CancelToken::new();
    assert_eq!(
        index.document_chunks(&doc).unwrap(),
        std::slice::from_ref(&old)
    );
    assert_eq!(
        index
            .search_lexical("中 original new", 4, &docs, &cancel)
            .unwrap()[0]
            .matches,
        [0..1, 3..11]
    );
    assert_eq!(
        index
            .search_vector(&profile(), &Vector(vec![1.0, 0.0]), 1, &docs, &cancel)
            .unwrap()[0]
            .chunk,
        old
    );
}

#[test]
fn reopens_and_keeps_full_profile_identity_and_write_order() {
    let dir = TempDir::new().unwrap();
    let doc = DocId("doc".into());
    let chunks = [
        chunk(&doc, "b", "alpha 中文"),
        chunk(&doc, "a", "beta 检索"),
    ];
    let old = profile();
    let mut new = old.clone();
    new.quantization = "q4".into();
    let mut other = old.clone();
    other.query_prefix.push('!');
    let vectors = [Vector(vec![0.0, 1.0]), Vector(vec![1.0, 0.0])];
    {
        let index = open(&dir);
        index.put_chunks(&doc, &chunks).unwrap();
        index.put_vectors(&doc, &old, &vectors).unwrap();
        index
            .put_vectors(&doc, &new, &[vectors[1].clone(), vectors[0].clone()])
            .unwrap();
        index.put_vectors(&doc, &other, &vectors).unwrap();
        assert_eq!(
            index.put_vectors(&doc, &old, &[vectors[0].clone()]),
            Err(PortError::InvalidArgument)
        );
        assert_eq!(
            index.put_vectors(&doc, &old, &[Vector(vec![1.0]), vectors[0].clone()]),
            Err(PortError::InvalidArgument)
        );
    }
    let index = open(&dir);
    assert_eq!(index.format_version(), 1);
    assert_eq!(index.document_chunks(&doc).unwrap(), chunks);
    assert_eq!(
        index
            .get_chunks(&[
                chunks[1].id.clone(),
                ChunkId("missing".into()),
                chunks[0].id.clone(),
                chunks[1].id.clone()
            ])
            .unwrap(),
        [chunks[1].clone(), chunks[0].clone(), chunks[1].clone()]
    );
    let docs = [doc.clone()].into_iter().collect();
    let cancel = CancelToken::new();
    assert_eq!(index.vector_profiles(&doc).unwrap().len(), 3);
    let search = |p| {
        index
            .search_vector(p, &vectors[1], 1, &docs, &cancel)
            .unwrap()
    };
    assert_eq!(search(&old)[0].chunk, chunks[1]);
    assert_eq!(search(&new)[0].chunk, chunks[0]);
    index.delete_vectors(&new).unwrap();
    assert!(search(&new).is_empty());
    assert_eq!(search(&other)[0].chunk, chunks[1]);
    assert_eq!(
        index.search_lexical("检", 1, &docs, &cancel).unwrap()[0].chunk,
        chunks[1]
    );
}

#[test]
fn rejects_unknown_format_on_a_nonempty_database() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("index.sqlite");
    let db = Connection::open(&path).unwrap();
    db.execute_batch("CREATE TABLE previous(a); PRAGMA user_version=0;")
        .unwrap();
    drop(db);
    assert!(matches!(
        SqliteIndexStore::open(path, options(0)),
        Err(PortError::StorageCorrupted)
    ));
}

#[test]
fn exact_words_and_trigrams_share_scope_ranking_and_scalar_highlights() {
    let dir = TempDir::new().unwrap();
    let index = open(&dir);
    let doc = DocId("included".into());
    let outside = DocId("excluded".into());
    let full = chunk(&doc, "full", "😀ＡＩ go 中文检索 ﬁsh cafe\u{301} ｶﾞ나");
    let prefix = chunk(&doc, "prefix", "aim going category");
    let short = chunk(&doc, "short", "ai 检索");
    let once = chunk(&doc, "once", "cat filler filler filler");
    let twice = chunk(&doc, "twice", "cat cat cat");
    let cyrillic = chunk(&doc, "cyrillic", "КОТ котик ΟΣ");
    index
        .put_chunks(
            &doc,
            &[
                full.clone(),
                prefix,
                short.clone(),
                once,
                twice.clone(),
                cyrillic.clone(),
            ],
        )
        .unwrap();
    index
        .put_chunks(
            &outside,
            &[chunk(&outside, "outside", "ai go 中文检索 fish café")],
        )
        .unwrap();
    let docs = [doc].into_iter().collect();
    let cancel = CancelToken::new();
    let hits = index
        .search_lexical("ＡＩ go 文检索", 4, &docs, &cancel)
        .unwrap();
    assert_eq!(hits[0].chunk, full);
    assert_eq!(hits[0].matches, [1..3, 4..6, 8..11]);
    assert_eq!(hits[1].chunk, short);
    assert!(hits[0].score > hits[1].score);
    assert_eq!(hits.len(), 2);
    let hits = index
        .search_lexical("中 检索 ＦＩＳＨ CAFÉ ガ나", 1, &docs, &cancel)
        .unwrap();
    assert_eq!(hits[0].matches, [7..8, 9..11, 12..15, 16..21, 22..25]);
    let exact = index.search_lexical("go", 5, &docs, &cancel).unwrap();
    assert_eq!(
        exact,
        index
            .search_lexical("go unobtainium", 5, &docs, &cancel)
            .unwrap()
    );
    let hits = index.search_lexical("cat", 5, &docs, &cancel).unwrap();
    assert_eq!(hits.len(), 2);
    assert_eq!(hits[0].chunk, twice);
    assert!(hits[0].score >= hits[1].score);
    assert_eq!(
        index.search_lexical("кот ος", 1, &docs, &cancel).unwrap()[0].chunk,
        cyrillic
    );
    assert!(index
        .search_lexical(r#""*()-"#, 4, &docs, &cancel)
        .unwrap()
        .is_empty());
    assert!(index
        .search_lexical("ai", 4, &DocSet::default(), &cancel)
        .unwrap()
        .is_empty());
    assert_eq!(
        index
            .search_vector(&profile(), &Vector(vec![1.0, 0.0]), 4, &docs, &cancel)
            .unwrap()
            .len(),
        0
    );
}

#[test]
fn counts_distinct_trigrams_and_ranks_equal_counts_with_bm25() {
    let dir = TempDir::new().unwrap();
    let index = open(&dir);
    let doc = DocId("trigrams".into());
    let query: Vec<String> = (0..40)
        .map(|i| {
            [char::from_u32(0x4E90 + i).unwrap(), '甲', '乙']
                .into_iter()
                .collect()
        })
        .collect();
    let last = &query[39];
    let first = &query[0];
    let one = chunk(&doc, "one", &format!("{last} 中文文字"));
    let repeated = chunk(&doc, "repeated", &format!("{last} {last} {last}"));
    let distinct = chunk(&doc, "distinct", &format!("{first} {last}"));
    index
        .put_chunks(&doc, &[one.clone(), repeated.clone(), distinct.clone()])
        .unwrap();
    let docs = [doc].into_iter().collect();
    let hits = index
        .search_lexical(&query.join(" "), 3, &docs, &CancelToken::new())
        .unwrap();
    assert_eq!(
        hits.iter().map(|hit| &hit.chunk).collect::<Vec<_>>(),
        [&distinct, &repeated, &one]
    );
    assert!(hits[0].score > hits[1].score);
}

#[test]
fn batched_and_sparse_fts_trigram_paths_agree() {
    let dir = TempDir::new().unwrap();
    let index = open(&dir);
    let doc = DocId("included".into());
    let outside = DocId("excluded".into());
    let repeated = chunk(&doc, "repeated", "中文检 AI 中文检");
    let longer = chunk(&doc, "longer", "😀中文检索与相似度 alpha 证据");
    index
        .put_chunks(&doc, &[longer.clone(), repeated.clone()])
        .unwrap();
    index
        .put_chunks(
            &outside,
            &[chunk(&outside, "outside", "中文检中文检中文检")],
        )
        .unwrap();
    let unrelated = DocId("unrelated".into());
    let fillers: Vec<_> = (0..8)
        .map(|pos| chunk(&unrelated, &format!("filler-{pos}"), "无关内容"))
        .collect();
    index.put_chunks(&unrelated, &fillers).unwrap();
    let docs = [doc].into_iter().collect();
    let cancel = CancelToken::new();

    // Three corpus hits select the batched path at k=2 and FTS5 at k=3.
    let packed = index.search_lexical("中文检", 2, &docs, &cancel).unwrap();
    let sparse = index.search_lexical("中文检", 3, &docs, &cancel).unwrap();
    assert_eq!(packed, sparse);
    assert_eq!(packed[0].chunk, repeated);
    assert_eq!(packed[0].matches, [0..3, 7..10]);
    assert_eq!(packed[1].chunk, longer);
    assert_eq!(packed[1].matches, std::slice::from_ref(&(1..4)));

    index.delete_document(&outside).unwrap();
    let packed = index.search_lexical("中文检", 1, &docs, &cancel).unwrap();
    let sparse = index.search_lexical("中文检", 2, &docs, &cancel).unwrap();
    assert_eq!(packed, &sparse[..1]);
}

#[test]
fn posting_batches_preserve_late_ordinals_and_high_frequency() {
    let dir = TempDir::new().unwrap();
    let index = open(&dir);
    let doc = DocId("many-chunks".into());
    let repeated = "文".repeat(260);
    let late = format!("key only {repeated}");
    let chunks: Vec<_> = (0..=257)
        .map(|i| {
            let text = match i {
                2 => "key",
                257 => &late,
                _ => "filler",
            };
            chunk(&doc, &i.to_string(), text)
        })
        .collect();
    index.put_chunks(&doc, &chunks).unwrap();

    let docs = [doc].into_iter().collect();
    let cancel = CancelToken::new();
    let search = |text| index.search_lexical(text, 10, &docs, &cancel).unwrap();
    let keys = search("key");
    assert_eq!(keys.len(), 2);
    assert!(keys.iter().any(|hit| hit.chunk == chunks[2]));
    assert!(keys.iter().any(|hit| hit.chunk == chunks[257]));
    assert_eq!(search("only")[0].chunk, chunks[257]);
    let cjk = search("文");
    assert_eq!(cjk[0].chunk, chunks[257]);
    assert_eq!(cjk[0].matches, std::slice::from_ref(&(9..269)));
}

#[test]
fn corrupt_lexical_metadata_cannot_return_an_out_of_scope_chunk() {
    let dir = TempDir::new().unwrap();
    let index = open(&dir);
    let doc = DocId("included".into());
    let outside = DocId("excluded".into());
    index
        .put_chunks(&doc, &[chunk(&doc, "in", "needle")])
        .unwrap();
    index
        .put_chunks(&outside, &[chunk(&outside, "out", "private")])
        .unwrap();
    let db = Connection::open(dir.path().join("index.sqlite")).unwrap();
    db.execute(
        "UPDATE documents SET lexical_metadata = (
            SELECT lexical_metadata FROM documents WHERE doc_id='excluded'
        ) WHERE doc_id='included'",
        [],
    )
    .unwrap();

    let result = index.search_lexical(
        "needle",
        1,
        &[doc].into_iter().collect(),
        &CancelToken::new(),
    );
    assert!(matches!(result, Err(PortError::StorageCorrupted)));
}

#[test]
fn admits_forty_thousand_existing_documents_without_binding_an_in_list() {
    let dir = TempDir::new().unwrap();
    let index = open(&dir);
    // Bulk-load ordinary empty chunks through the production schema. The test
    // exercises the query scope without measuring 40,000 separate commits.
    let db = Connection::open(dir.path().join("index.sqlite")).unwrap();
    db.execute_batch(
        "BEGIN;
         WITH RECURSIVE ids(n) AS (VALUES(0) UNION ALL SELECT n+1 FROM ids WHERE n<39998)
         INSERT INTO documents(doc_id) SELECT CAST(n AS TEXT) FROM ids;
         INSERT INTO chunks(doc_key, ordinal, chunk_id, page, char_start, char_end, text, line_rects, cjk_text, exact_len)
         SELECT doc_key, 0, doc_id, 0, 0, 0, '', x'', '', 0 FROM documents;
         COMMIT;",
    ).unwrap();
    drop(db);
    let docs: DocSet = (0..40_000).map(|id| DocId(id.to_string())).collect();
    let needle = DocId("39999".into());
    index
        .put_chunks(&needle, &[chunk(&needle, "39999", "稀有")])
        .unwrap();
    let excluded = DocId("excluded".into());
    index
        .put_chunks(&excluded, &[chunk(&excluded, "excluded", "稀有")])
        .unwrap();
    let profile = profile();
    let query = Vector(vec![1.0, 0.0]);
    for doc in [&needle, &excluded] {
        index
            .put_vectors(doc, &profile, std::slice::from_ref(&query))
            .unwrap();
    }
    let cancel = CancelToken::new();
    let lexical = index.search_lexical("稀有", 10, &docs, &cancel).unwrap();
    let vector = index
        .search_vector(&profile, &query, 10, &docs, &cancel)
        .unwrap();
    assert_eq!(lexical.len(), 1);
    assert_eq!(vector.len(), 1);
    assert_eq!(lexical[0].chunk.doc_id, needle);
    assert_eq!(vector[0].chunk.doc_id, needle);
}

#[test]
fn searches_consistent_snapshots_during_vector_replacement() {
    let dir = TempDir::new().unwrap();
    let index = Arc::new(open(&dir));
    let doc = DocId("concurrent".into());
    let chunks = [chunk(&doc, "a", "first"), chunk(&doc, "b", "second")];
    let profile = profile();
    let a = Vector(vec![1.0, 0.0]);
    let b = Vector(vec![0.0, 1.0]);
    index.put_chunks(&doc, &chunks).unwrap();
    index
        .put_vectors(&doc, &profile, &[a.clone(), b.clone()])
        .unwrap();
    let start = Barrier::new(2);
    std::thread::scope(|scope| {
        let writer = scope.spawn(|| {
            start.wait();
            for pos in 0..100 {
                let vectors = if pos % 2 == 0 {
                    [b.clone(), a.clone()]
                } else {
                    [a.clone(), b.clone()]
                };
                index.put_vectors(&doc, &profile, &vectors).unwrap();
            }
        });
        start.wait();
        let docs = [doc.clone()].into_iter().collect();
        for _ in 0..100 {
            let hits = index
                .search_vector(&profile, &a, 2, &docs, &CancelToken::new())
                .unwrap();
            assert_eq!(hits.iter().map(|h| h.score).collect::<Vec<_>>(), [1.0, 0.0]);
            assert_ne!(hits[0].chunk.id, hits[1].chunk.id);
        }
        writer.join().unwrap();
    });
}

#[test]
fn quantized_cosine_agrees_across_cached_and_bounded_sqlite_scan() {
    let dir = TempDir::new().unwrap();
    let path = dir.path().join("index.sqlite");
    let doc = DocId("doc".into());
    let docs = [doc.clone()].into_iter().collect();
    let query = Vector(vec![1.0, 0.0]);
    let mut scores = Vec::new();
    for budget in [16384, 0] {
        let index = SqliteIndexStore::open(&path, options(budget)).unwrap();
        index
            .put_chunks(&doc, &[chunk(&doc, "one", "text")])
            .unwrap();
        index
            .put_vectors(&doc, &profile(), &[Vector(vec![0.8, 0.6])])
            .unwrap();
        scores.push(
            index
                .search_vector(&profile(), &query, 1, &docs, &CancelToken::new())
                .unwrap()[0]
                .score,
        );
    }
    assert_eq!(scores[0], scores[1]);
    assert!((scores[0] - 127.0 / (127.0_f32.powi(2) + 95.0_f32.powi(2)).sqrt()).abs() < 1e-6);
}
