use crate::{
    CancelToken, Chunk, ChunkId, DocId, DocSet, EmbeddingProfile, HitKind, IndexStore, Pooling,
    PortError, Result, Vector,
};

use super::{require, SuiteResult};

/// Verifies lexical and vector retrieval, replacement, profile isolation, and cancellation.
/// The constructor must supply a fresh empty store.
pub fn index_store_suite(make: impl Fn() -> Result<Box<dyn IndexStore>>) -> SuiteResult {
    let index = make()?;
    let alpha = DocId("alpha".into());
    let beta = DocId("beta".into());
    let a0 = chunk(&alpha, [0; 32], 0, "marker in the opening paragraph");
    let a1 = chunk(
        &alpha,
        [0; 32],
        32,
        "marker in the next paragraph with another marker",
    );
    let b0 = chunk(&beta, [1; 32], 0, "marker in a different document");
    index.put_chunks(&alpha, &[a1.clone(), a0.clone()])?;
    index.put_chunks(&beta, std::slice::from_ref(&b0))?;
    require(
        index.document_chunks(&alpha)? == [a1.clone(), a0.clone()],
        "document chunks preserve write order",
    )?;
    require(
        matches!(
            index.document_chunks(&DocId("missing".into())),
            Err(PortError::InvalidArgument)
        ),
        "listing chunks of an absent document is invalid",
    )?;
    require(
        index.get_chunks(&[a1.id.clone(), b0.id.clone(), a0.id.clone()])?
            == [a1.clone(), b0.clone(), a0.clone()],
        "stored chunks in request order",
    )?;

    let old = EmbeddingProfile {
        model_id: "test-embedding".into(),
        model_sha256: [0; 32],
        dimensions: 2.try_into().unwrap(),
        max_tokens: 512,
        document_prefix: "passage: ".into(),
        query_prefix: "query: ".into(),
        pooling: Pooling::Mean,
        quantization: "fixture".into(),
        preprocessing_version: 1,
    };
    let mut new = old.clone();
    new.model_sha256[0] ^= 1;
    let query = Vector(vec![1.0, 0.0]);
    let lower = Vector(vec![0.0, 1.0]);
    index.put_vectors(&alpha, &old, &[query.clone(), lower.clone()])?;
    index.put_vectors(&alpha, &new, &[lower.clone(), query.clone()])?;
    for profile in [&old, &new] {
        index.put_vectors(&beta, profile, std::slice::from_ref(&query))?;
    }

    let only_alpha = [alpha.clone()].into_iter().collect::<DocSet>();
    let only_beta = [beta.clone()].into_iter().collect::<DocSet>();
    let both = [alpha.clone(), beta.clone()]
        .into_iter()
        .collect::<DocSet>();
    let cancel = CancelToken::new();
    let lexical = index.search_lexical("marker another", 10, &only_alpha, &cancel)?;
    require(
        lexical
            .iter()
            .all(|hit| hit.chunk.doc_id == alpha && hit.kind == HitKind::Lexical),
        "lexical search document scope",
    )?;
    require(
        lexical.len() == 2
            && lexical[0].chunk == a1
            && lexical[1].chunk == a0
            && lexical[0].score > lexical[1].score,
        "lexical matches in descending score order",
    )?;
    let lexical_top = index.search_lexical("marker another", 1, &only_alpha, &cancel)?;
    require(
        lexical_top.len() == 1 && lexical_top[0].chunk == a1,
        "lexical search honors k",
    )?;

    let vectors = index.search_vector(&old, &query, 10, &only_alpha, &cancel)?;
    require(
        vectors.iter().all(|hit| {
            hit.chunk.doc_id == alpha && hit.kind == HitKind::Vector && hit.matches.is_empty()
        }),
        "vector search document scope and empty lexical ranges",
    )?;
    require(
        vectors.len() == 2
            && vectors[0].chunk == a1
            && vectors[1].chunk == a0
            && vectors[0].score > vectors[1].score,
        "vector matches in descending score order",
    )?;
    let old_top = index.search_vector(&old, &query, 1, &only_alpha, &cancel)?;
    let new_top = index.search_vector(&new, &query, 1, &only_alpha, &cancel)?;
    require(
        old_top.len() == 1 && old_top[0].chunk == a1,
        "vector search honors k",
    )?;
    require(
        new_top.len() == 1 && new_top[0].chunk == a0,
        "each profile retains its own vectors",
    )?;
    let profiles = index.vector_profiles(&alpha)?;
    require(
        profiles.len() == 2 && profiles.contains(&old) && profiles.contains(&new),
        "both profiles available for the same document",
    )?;

    let reprocessed = EmbeddingProfile {
        preprocessing_version: 2,
        ..old.clone()
    };
    index.put_vectors(&alpha, &reprocessed, &[lower.clone(), query.clone()])?;
    let profiles = index.vector_profiles(&alpha)?;
    require(
        profiles.len() == 3
            && profiles.contains(&old)
            && profiles.contains(&new)
            && profiles.contains(&reprocessed)
            && index
                .search_vector(&old, &query, 1, &only_alpha, &cancel)?
                .iter()
                .map(|hit| &hit.chunk)
                .eq([&a1])
            && index
                .search_vector(&reprocessed, &query, 1, &only_alpha, &cancel)?
                .iter()
                .map(|hit| &hit.chunk)
                .eq([&a0]),
        "profiles that differ only by preprocessing version retain separate vectors",
    )?;
    index.delete_vectors(&reprocessed)?;

    let before = index.search_vector(&old, &query, 10, &only_alpha, &cancel)?;
    require(
        index.put_vectors(&alpha, &old, std::slice::from_ref(&lower))
            == Err(PortError::InvalidArgument),
        "a mismatched vector count is rejected",
    )?;
    require(
        index.vector_profiles(&alpha)?.contains(&old)
            && index.search_vector(&old, &query, 10, &only_alpha, &cancel)? == before,
        "a failed vector write preserves the original vectors",
    )?;

    index.delete_vectors(&old)?;
    require(
        index
            .search_vector(&old, &query, 10, &both, &cancel)?
            .is_empty()
            && index.vector_profiles(&alpha)? == [new.clone()]
            && index.vector_profiles(&beta)? == [new.clone()],
        "deleting a profile removes only its vectors across documents",
    )?;
    let retained = index.search_vector(&new, &query, 1, &only_alpha, &cancel)?;
    require(
        retained.len() == 1 && retained[0].chunk == a0,
        "retained profile is still searchable",
    )?;

    lexical_rules(&*index, &cancel)?;

    index.put_vectors(&alpha, &old, &[query.clone(), lower])?;
    require(
        matches!(
            index.put_chunks(&alpha, &[]),
            Err(PortError::InvalidArgument)
        ),
        "empty chunk replacement is invalid",
    )?;
    let profiles = index.vector_profiles(&alpha)?;
    let preserved_lexical = index.search_lexical("marker another", 10, &only_alpha, &cancel)?;
    require(
        index.document_chunks(&alpha)? == [a1.clone(), a0.clone()]
            && preserved_lexical.len() == 2
            && preserved_lexical[0].chunk == a1
            && preserved_lexical[1].chunk == a0
            && profiles.len() == 2
            && profiles.contains(&old)
            && profiles.contains(&new),
        "failed chunk replacement preserves chunks, lexical hits, and vector profiles",
    )?;
    let preserved_old = index.search_vector(&old, &query, 10, &only_alpha, &cancel)?;
    let preserved_new = index.search_vector(&new, &query, 10, &only_alpha, &cancel)?;
    require(
        preserved_old.iter().map(|hit| &hit.chunk).eq([&a1, &a0])
            && preserved_new.iter().map(|hit| &hit.chunk).eq([&a0, &a1]),
        "failed chunk replacement keeps vectors searchable in both profiles",
    )?;

    let replacement = chunk(&alpha, [4; 32], 0, "replacement entry");
    index.put_chunks(&alpha, std::slice::from_ref(&replacement))?;
    let replacement_hits = index.search_lexical("replacement", 10, &only_alpha, &cancel)?;
    require(
        index.document_chunks(&alpha)? == [replacement.clone()]
            && index.get_chunks(&[a0.id.clone(), a1.id.clone(), replacement.id.clone()])?
                == [replacement.clone()]
            && index
                .search_lexical("marker", 10, &only_alpha, &cancel)?
                .is_empty()
            && replacement_hits.len() == 1
            && replacement_hits[0].chunk == replacement,
        "chunk replacement removes old chunks and updates the lexical index",
    )?;
    require(
        index.vector_profiles(&alpha)?.is_empty()
            && index
                .search_vector(&old, &query, 10, &only_alpha, &cancel)?
                .is_empty()
            && index
                .search_vector(&new, &query, 10, &only_alpha, &cancel)?
                .is_empty()
            && index.vector_profiles(&beta)? == [new.clone()],
        "chunk replacement deletes all profiles of only the replaced document",
    )?;

    index.put_vectors(&alpha, &new, std::slice::from_ref(&query))?;

    index.delete_document(&alpha)?;
    require(
        index.get_chunks(&[replacement.id, b0.id.clone()])? == [b0.clone()]
            && index.vector_profiles(&alpha)?.is_empty()
            && matches!(
                index.document_chunks(&alpha),
                Err(PortError::InvalidArgument)
            ),
        "deleting a document removes its chunks and vector profiles",
    )?;
    let lexical = index.search_lexical("marker replacement", 10, &both, &cancel)?;
    let vectors = index.search_vector(&new, &query, 10, &both, &cancel)?;
    let beta_vectors = index.search_vector(&new, &query, 1, &only_beta, &cancel)?;
    require(
        lexical.len() == 1 && lexical[0].chunk == b0,
        "deleting a document removes only its lexical hits",
    )?;
    require(
        vectors.len() == 1
            && vectors[0].chunk == b0
            && index.vector_profiles(&beta)? == [new.clone()]
            && beta_vectors.len() == 1
            && beta_vectors[0].chunk == b0,
        "deleting a document removes only its vector hits",
    )?;

    // Use enough rows for cancellation to fall within batched scans.
    let scan_doc = DocId("scan".into());
    let scan_chunks: Vec<_> = (0..1_024)
        .map(|i| {
            chunk(
                &scan_doc,
                [2; 32],
                i * 32,
                "marker for the cancellation scan",
            )
        })
        .collect();
    index.put_chunks(&scan_doc, &scan_chunks)?;
    index.put_vectors(&scan_doc, &new, &vec![query.clone(); scan_chunks.len()])?;
    let scan_scope = [scan_doc].into_iter().collect();
    require(
        matches!(
            index.search_lexical("marker", 10, &scan_scope, &CancelToken::at_check(3)),
            Err(PortError::Cancelled)
        ),
        "cancellation during lexical scan",
    )?;
    require(
        matches!(
            index.search_vector(&new, &query, 10, &scan_scope, &CancelToken::at_check(3)),
            Err(PortError::Cancelled)
        ),
        "cancellation during vector scan",
    )
}

fn lexical_rules(index: &dyn IndexStore, cancel: &CancelToken) -> SuiteResult {
    let doc = DocId("lexical".into());
    let full = chunk(&doc, [3; 32], 0, "甲中文检索乙");
    let partial = chunk(&doc, [3; 32], 32, "中文检章");
    let words = chunk(&doc, [3; 32], 64, "中文cat，category");
    let normalized = chunk(&doc, [3; 32], 96, "ＡＬＰＨＡ ﬁsh cafe\u{301}");
    let literals = chunk(&doc, [3; 32], 128, "and near");
    let category = chunk(&doc, [3; 32], 160, "category");
    let mixed_scripts = chunk(&doc, [3; 32], 192, "xｶﾞ나y ㄱㅏz");
    index.put_chunks(
        &doc,
        &[
            full.clone(),
            partial.clone(),
            words.clone(),
            normalized.clone(),
            literals.clone(),
            category,
            mixed_scripts.clone(),
        ],
    )?;
    let docs = [doc].into_iter().collect();
    let search = |query| index.search_lexical(query, 10, &docs, cancel);

    for (query, full_range, partial_range) in [("检", 3..4, 2..3), ("文检", 2..4, 1..3)] {
        let hits = search(query)?;
        require(
            hits.len() == 2
                && hits.iter().any(|hit| hit.chunk == full)
                && hits.iter().any(|hit| hit.chunk == partial),
            "one or two CJK scalars match contiguous substrings",
        )?;
        require(
            hits.iter().any(|hit| {
                hit.chunk == full && hit.matches.as_slice() == std::slice::from_ref(&full_range)
            }) && hits.iter().any(|hit| {
                hit.chunk == partial
                    && hit.matches.as_slice() == std::slice::from_ref(&partial_range)
            }),
            "short CJK matches include original-text highlights",
        )?;
    }
    let hits = search("中文检索")?;
    require(
        hits.len() == 2
            && hits[0].chunk == full
            && hits[1].chunk == partial
            && hits[0].score > hits[1].score,
        "overlapping CJK trigrams recall on any term and rank more matches first",
    )?;
    require(
        hits[0].matches.as_slice() == std::slice::from_ref(&(1..5))
            && hits[1].matches.as_slice() == std::slice::from_ref(&(0..3)),
        "overlapping CJK highlights are merged",
    )?;
    let hits = search("cat")?;
    require(
        hits.len() == 1 && hits[0].chunk == words,
        "Latin words use whole-word matching at CJK boundaries",
    )?;
    require(
        hits[0].matches.as_slice() == std::slice::from_ref(&(2..5)),
        "lexical ranges count Unicode scalars rather than bytes",
    )?;
    let hits = search("中 文")?;
    require(
        hits.iter()
            .find(|hit| hit.chunk == words)
            .is_some_and(|hit| hit.matches.as_slice() == std::slice::from_ref(&(0..2))),
        "adjacent lexical highlights are merged",
    )?;
    let hits = search("AlPhA ＦＩＳＨ CAFÉ")?;
    require(
        hits.len() == 1 && hits[0].chunk == normalized && hits[0].matches == [0..5, 6..9, 10..15],
        "NFKC and lowercase preserve highlights in the original text",
    )?;
    let hits = search("ガ나 가 x y z")?;
    require(
        hits.len() == 1 && hits[0].chunk == mixed_scripts && hits[0].matches == [0..5, 6..9],
        "kana and Hangul normalize and split from neighboring Latin words",
    )?;
    let hits = search(r#""*AND NEAR(-"#)?;
    require(
        hits.len() == 1
            && hits[0].chunk == literals
            && hits[0].matches == [0..3, 4..8]
            && search(r#""*()-"#)?.is_empty(),
        "FTS punctuation and operators are plain user input",
    )
}

fn chunk(doc: &DocId, hash: [u8; 32], start: usize, text: &str) -> Chunk {
    Chunk {
        id: ChunkId::from_document(hash, 1, start as u64),
        doc_id: doc.clone(),
        page: 0,
        char_range: start..start + text.chars().count(),
        text: text.into(),
        line_rects: Vec::new(),
    }
}
