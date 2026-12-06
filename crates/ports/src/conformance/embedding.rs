use std::path::Path;

use crate::{CancelToken, Embedder, EmbedderFactory, ModelDescriptor, PortError, Result, Vector};

use super::{require, SuiteResult};

const EPSILON: f32 = 1e-5;

fn same_vector(left: &Vector, right: &Vector) -> bool {
    left.0.len() == right.0.len()
        && left
            .0
            .iter()
            .zip(&right.0)
            .all(|(a, b)| (a - b).abs() <= EPSILON)
}

fn check_vector(vector: &Vector, dimensions: usize) -> SuiteResult {
    require(
        vector.0.len() == dimensions,
        "embedding dimensions match the profile",
    )?;
    let squared_norm = vector.0.iter().map(|value| value * value).sum::<f32>();
    require((squared_norm - 1.0).abs() <= EPSILON, "unit embedding norm")
}

/// Configure the backend fixture so the 64 cancellation inputs span multiple batches
/// with at least three cancellation checkpoints (for example, entry and two batch boundaries).
/// Use a profile with distinct document and query prefixes, and supply bodies containing
/// exactly `max_tokens` and `max_tokens + 1` tokens according to the model's tokenizer.
pub fn embedder_suite(
    make: impl Fn() -> Result<Box<dyn Embedder>>,
    at_limit: &str,
    over_limit: &str,
) -> SuiteResult {
    let embedder = make()?;
    let cancel = CancelToken::new();
    let profile = embedder.profile();
    let dimensions = profile.dimensions.get();
    let texts = ["alpha", "two words"];
    let batch = embedder.embed_documents(&texts, &cancel)?;
    require(batch.len() == texts.len(), "one vector per batch input")?;
    let repeated = embedder.embed_documents(&texts, &cancel)?;
    require(
        repeated.len() == batch.len()
            && repeated.iter().zip(&batch).all(|(a, b)| same_vector(a, b)),
        "same batch produces the same vectors",
    )?;
    for (text, vector) in texts.into_iter().zip(&batch) {
        check_vector(vector, dimensions)?;
        let single = embedder.embed_documents(&[text], &cancel)?;
        require(
            single.len() == 1 && same_vector(vector, &single[0]),
            "batch and single embeddings agree",
        )?;
    }
    let query = embedder.embed_query("alpha", &cancel)?;
    check_vector(&query, dimensions)?;
    require(
        same_vector(&query, &embedder.embed_query("alpha", &cancel)?),
        "same query produces the same vector",
    )?;

    let samples: Vec<_> = (0..64).map(|n| format!("batch sample {n}")).collect();
    let inputs: Vec<_> = samples.iter().map(String::as_str).collect();
    require(
        embedder.embed_documents(&inputs, &CancelToken::at_check(3)) == Err(PortError::Cancelled),
        "cancellation between embedding batches",
    )?;

    require(
        profile.document_prefix != profile.query_prefix && !same_vector(&batch[0], &query),
        "document and query prefixes produce different vectors for the same body",
    )?;
    let max_tokens = profile.max_tokens as usize;
    require(
        embedder.count_tokens(at_limit) == max_tokens
            && embedder.count_tokens(over_limit).checked_sub(1) == Some(max_tokens),
        "count_tokens counts only body tokens at the model limit",
    )?;
    let at_limit_batch = embedder.embed_documents(&[at_limit], &cancel)?;
    require(
        at_limit_batch.len() == 1,
        "one document vector at token limit",
    )?;
    check_vector(&at_limit_batch[0], dimensions)?;
    check_vector(&embedder.embed_query(at_limit, &cancel)?, dimensions)?;
    require(
        embedder.embed_documents(&[texts[0], over_limit], &cancel)
            == Err(PortError::InvalidArgument),
        "document input over token limit is rejected",
    )?;
    require(
        embedder.embed_query(over_limit, &cancel) == Err(PortError::InvalidArgument),
        "query input over token limit is rejected",
    )?;

    for (body, equivalent, behavior) in [
        (
            "alpha",
            "\talpha \u{2003}",
            "surrounding whitespace does not change embeddings",
        ),
        (
            "café 가나다",
            "cafe\u{301} \u{1100}\u{1161}나다",
            "canonically equivalent bodies produce the same embeddings",
        ),
    ] {
        let batch = embedder.embed_documents(&[body, equivalent], &cancel)?;
        require(
            batch.len() == 2
                && same_vector(&batch[0], &batch[1])
                && same_vector(
                    &embedder.embed_query(body, &cancel)?,
                    &embedder.embed_query(equivalent, &cancel)?,
                ),
            behavior,
        )?;
        require(
            embedder.count_tokens(body) == embedder.count_tokens(equivalent),
            "count_tokens counts the preprocessed body",
        )?;
    }
    for blank in ["", " \t\u{2003}"] {
        require(
            embedder.embed_documents(&[texts[0], blank], &cancel)
                == Err(PortError::InvalidArgument)
                && embedder.embed_query(blank, &cancel) == Err(PortError::InvalidArgument),
            "empty preprocessed bodies are rejected",
        )?;
    }
    Ok(())
}

/// Loads two fixture models without unloading the first handle. Paths refer to local test resources.
pub fn embedder_factory_suite(
    make: impl Fn() -> Result<Box<dyn EmbedderFactory>>,
    models: [(&ModelDescriptor, &Path); 2],
) -> SuiteResult {
    let [(first, first_path), (second, second_path)] = models;
    require(
        first.profile != second.profile,
        "factory fixtures have distinct profiles",
    )?;
    let factory = make()?;
    let cancel = CancelToken::new();
    let a = factory.load(first, first_path)?;
    require(a.profile() == first.profile, "first loaded model profile")?;
    let before = a.embed_query("alpha", &cancel)?;
    check_vector(&before, first.profile.dimensions.get())?;

    let b = factory.load(second, second_path)?;
    require(b.profile() == second.profile, "second loaded model profile")?;
    let b_query = b.embed_query("alpha", &cancel)?;
    check_vector(&b_query, second.profile.dimensions.get())?;
    require(
        a.profile() == first.profile && same_vector(&a.embed_query("alpha", &cancel)?, &before),
        "second load leaves first model unaffected",
    )?;
    require(
        b.profile() == second.profile && same_vector(&b.embed_query("alpha", &cancel)?, &b_query),
        "first model use leaves second model unaffected",
    )?;

    let mut unsupported = first.clone();
    unsupported.profile.preprocessing_version = u32::MAX;
    require(
        matches!(
            factory.load(&unsupported, first_path),
            Err(PortError::InvalidArgument)
        ),
        "unsupported preprocessing version is rejected",
    )
}
