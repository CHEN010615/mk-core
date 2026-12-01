use crate::{
    CancelToken, Chunk, ChunkId, DocId, DocSet, EmbeddingProfile, HitKind, IndexStore, Pooling,
    PortError, Result, Vector,
};

use super::{require, SuiteResult};

/// Verifies document-scoped retrieval, profile isolation, cleanup, and cancellation.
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
    index.put_chunks(&alpha, &[a0.clone(), a1.clone()])?;
    index.put_chunks(&beta, std::slice::from_ref(&b0))?;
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
    };
    let mut new = old.clone();
    new.model_sha256[0] ^= 1;
    let query = Vector(vec![1.0, 0.0]);
    let lower = Vector(vec![0.0, 1.0]);
    index.put_vectors(&alpha, &old, &[lower.clone(), query.clone()])?;
    index.put_vectors(&alpha, &new, &[query.clone(), lower])?;
    for profile in [&old, &new] {
        index.put_vectors(&beta, profile, std::slice::from_ref(&query))?;
    }

    let only_alpha = [alpha.clone()].into_iter().collect::<DocSet>();
    let only_beta = [beta.clone()].into_iter().collect::<DocSet>();
    let both = [alpha.clone(), beta.clone()]
        .into_iter()
        .collect::<DocSet>();
    let cancel = CancelToken::new();
    let lexical = index.search_lexical("marker", 10, &only_alpha, &cancel)?;
    require(
        lexical
            .iter()
            .all(|hit| hit.chunk.doc_id == alpha && hit.kind == HitKind::Lexical),
        "lexical search document scope",
    )?;
    require(
        lexical.len() == 2
            && lexical.iter().any(|hit| hit.chunk == a0)
            && lexical.iter().any(|hit| hit.chunk == a1)
            && lexical[0].score >= lexical[1].score,
        "lexical matches in descending score order",
    )?;
    let lexical_top = index.search_lexical("marker", 1, &only_alpha, &cancel)?;
    require(
        lexical_top.len() == 1
            && lexical_top[0].chunk.doc_id == alpha
            && lexical_top[0].score == lexical[0].score,
        "lexical search honors k",
    )?;

    let vectors = index.search_vector(&old, &query, 10, &only_alpha, &cancel)?;
    require(
        vectors
            .iter()
            .all(|hit| hit.chunk.doc_id == alpha && hit.kind == HitKind::Vector),
        "vector search document scope",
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

    index.delete_document(&alpha)?;
    require(
        index.get_chunks(&[a0.id, a1.id, b0.id.clone()])? == [b0.clone()]
            && index.vector_profiles(&alpha)?.is_empty(),
        "deleting a document removes its chunks and vector profiles",
    )?;
    let lexical = index.search_lexical("marker", 10, &both, &cancel)?;
    let vectors = index.search_vector(&new, &query, 10, &both, &cancel)?;
    require(
        lexical.len() == 1 && lexical[0].chunk == b0,
        "deleting a document removes only its lexical hits",
    )?;
    require(
        vectors.len() == 1
            && vectors[0].chunk == b0
            && index.vector_profiles(&beta)? == [new.clone()]
            && index.search_vector(&new, &query, 1, &only_beta, &cancel)? == vectors,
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
