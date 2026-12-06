//! Manually run real catalog candidates and compare their vectors with Transformers.

use std::{
    env, fs,
    num::NonZeroUsize,
    path::{Path, PathBuf},
    time::Instant,
};

use mk_embed::{EmbedOptions, LlamaEmbedderFactory};
use mk_ports::{
    CancelToken, EmbedderFactory, EmbeddingProfile, ModelDescriptor, Pooling, PortError, Vector,
};
use serde::Deserialize;

#[path = "../artifact.rs"]
mod artifact;

const QWEN_QUERY: &str =
    "Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery:";

#[derive(Deserialize)]
struct Reference {
    model: String,
    records: Vec<Record>,
}

#[derive(Deserialize)]
struct Record {
    text: String,
    body_tokens: usize,
    document: Vec<f32>,
    query: Vec<f32>,
}

fn descriptor(model: &str) -> ModelDescriptor {
    let (name, url, hash, dimensions, max_tokens, document_prefix, query_prefix, pooling) =
        match model {
            "qwen" => (
                "qwen3-embedding-0.6b",
                "https://huggingface.co/Qwen/Qwen3-Embedding-0.6B-GGUF/resolve/370f27d7550e0def9b39c1f16d3fbaa13aa67728/Qwen3-Embedding-0.6B-Q8_0.gguf",
                "06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439",
                1024, 8160, "", QWEN_QUERY, Pooling::LastToken,
            ),
            // Public conversion for candidate tests. B5 owns the final project GGUF.
            "e5" => (
                "multilingual-e5-small",
                "https://huggingface.co/janusz-bit/multilingual-e5-small-gguf/resolve/57c0a8f1481a66ca991375e4f87311c9e4bd0cc5/multilingual-e5-small-q8_0.gguf",
                "3a98dd889ee152d923991c60df2fad21e39f7441a5ee302a0a050d5137993b60",
                384, 500, "passage: ", "query: ", Pooling::Mean,
            ),
            _ => panic!("choose qwen or e5"),
        };
    ModelDescriptor {
        profile: EmbeddingProfile {
            model_id: name.into(),
            model_sha256: artifact::sha256(hash),
            dimensions: NonZeroUsize::new(dimensions).unwrap(),
            max_tokens,
            document_prefix: document_prefix.into(),
            query_prefix: query_prefix.into(),
            pooling,
            quantization: "Q8_0".into(),
            preprocessing_version: 1,
        },
        name: name.into(),
        download_urls: vec![url.into()],
    }
}

fn cosine(actual: &Vector, reference: &[f32]) -> f64 {
    assert_eq!(actual.0.len(), reference.len());
    let mut dot = 0.0;
    let mut actual_sq = 0.0;
    let mut reference_sq = 0.0;
    for (&a, &b) in actual.0.iter().zip(reference) {
        let (a, b) = (f64::from(a), f64::from(b));
        dot += a * b;
        actual_sq += a * a;
        reference_sq += b * b;
    }
    dot / (actual_sq * reference_sq).sqrt()
}

fn main() {
    let mut args = env::args_os().skip(1);
    let model = args
        .next()
        .expect("usage: reference <qwen|e5> <model-path> [reference.json]");
    let model = model.to_str().expect("UTF-8 model name");
    let path = PathBuf::from(args.next().expect("GGUF path"));
    let reference = args.next();
    assert!(args.next().is_none(), "unexpected extra argument");

    let descriptor = descriptor(model);
    artifact::fetch(
        &path,
        &descriptor.download_urls[0],
        descriptor.profile.model_sha256,
    );
    let factory = LlamaEmbedderFactory::new(EmbedOptions {
        threads: NonZeroUsize::new(4).unwrap(),
        batch_size: NonZeroUsize::new(16).unwrap(),
    });
    let embedder = factory.load(&descriptor, &path).unwrap();
    let cancel = CancelToken::new();

    for (left, right) in [
        ("e\u{301}", "é"),
        ("a\u{301}\u{323}", "a\u{323}\u{301}"),
        (" alpha", "alpha"),
        ("alpha ", "alpha"),
        ("alpha\n", "alpha"),
        ("\u{a0}e\u{301}\u{3000}", "é"),
    ] {
        assert_eq!(embedder.count_tokens(left), embedder.count_tokens(right));
        assert_eq!(
            embedder.embed_documents(&[left], &cancel).unwrap(),
            embedder.embed_documents(&[right], &cancel).unwrap()
        );
        assert_eq!(
            embedder.embed_query(left, &cancel).unwrap(),
            embedder.embed_query(right, &cancel).unwrap()
        );
    }
    for blank in ["", " \t\n\u{a0}\u{3000}"] {
        assert_eq!(embedder.count_tokens(blank), 0);
        assert_eq!(
            embedder.embed_documents(&[blank], &cancel),
            Err(PortError::InvalidArgument)
        );
        assert_eq!(
            embedder.embed_query(blank, &cancel),
            Err(PortError::InvalidArgument)
        );
    }

    let max_tokens = descriptor.profile.max_tokens as usize;
    let filler = " a".repeat(max_tokens - embedder.count_tokens("é"));
    let at_limit = format!(" e\u{301}{filler} \n");
    let over_limit = format!(" e\u{301}{filler} a \n");
    assert_eq!(embedder.count_tokens(&at_limit), max_tokens);
    assert_eq!(embedder.count_tokens(&over_limit), max_tokens + 1);
    let start = Instant::now();
    let doc = embedder.embed_documents(&[&at_limit], &cancel).unwrap();
    let query = embedder.embed_query(&at_limit, &cancel).unwrap();
    assert_eq!(doc[0].0.len(), descriptor.profile.dimensions.get());
    assert_eq!(query.0.len(), descriptor.profile.dimensions.get());
    assert_eq!(
        embedder.embed_documents(&["short", &over_limit], &cancel),
        Err(PortError::InvalidArgument)
    );
    assert_eq!(
        embedder.embed_query(&over_limit, &cancel),
        Err(PortError::InvalidArgument)
    );
    println!(
        "{model}: both paths accept {max_tokens} body tokens and reject {}, {:.2}s",
        max_tokens + 1,
        start.elapsed().as_secs_f64()
    );

    if let Some(reference) = reference {
        let json = fs::read(Path::new(&reference)).expect("read Transformers reference");
        let reference: Reference =
            serde_json::from_slice(&json).expect("parse Transformers reference");
        assert_eq!(reference.model, model);
        assert!(reference.records.len() >= 50);
        let texts: Vec<_> = reference
            .records
            .iter()
            .map(|row| row.text.as_str())
            .collect();
        let documents = embedder.embed_documents(&texts, &cancel).unwrap();
        assert_eq!(documents.len(), texts.len());
        let mut min_cos: f64 = 1.0;
        let mut token_mismatches = Vec::new();
        let mut failed = Vec::new();
        for (i, (record, doc)) in reference.records.iter().zip(&documents).enumerate() {
            let token_count = embedder.count_tokens(&record.text);
            if token_count != record.body_tokens {
                token_mismatches.push((i, token_count, record.body_tokens));
            }
            let query = embedder.embed_query(&record.text, &cancel).unwrap();
            for (kind, value) in [
                ("document", cosine(doc, &record.document)),
                ("query", cosine(&query, &record.query)),
            ] {
                if !value.is_finite() || value < 0.999 {
                    failed.push((i, kind, value));
                }
                min_cos = min_cos.min(value);
            }
        }
        println!(
            "{model}: {} texts, minimum cosine {min_cos:.9}, {} tokenizer count mismatches",
            reference.records.len(),
            token_mismatches.len()
        );
        assert!(
            failed.is_empty(),
            "vectors below cosine 0.999 (row, kind, cosine): {failed:?}"
        );
        assert!(
            token_mismatches.is_empty(),
            "token counts differ (row, GGUF, HF): {token_mismatches:?}"
        );
    }
}
