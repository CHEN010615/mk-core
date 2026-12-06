//! Measure the production Embedder against the offline B5 two-layer corpus.

use std::{env, fs, io, num::NonZeroUsize, path::PathBuf, time::Instant};

use mk_embed::{EmbedOptions, LlamaEmbedderFactory, PREPROCESSING_VERSION};
use mk_ports::{
    CancelToken, EmbedderFactory, EmbeddingProfile, ModelDescriptor, Pooling, PortError,
};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};

#[derive(Deserialize)]
struct Reference {
    profile: Profile,
    rows: Vec<Input>,
}

#[derive(Deserialize)]
struct Profile {
    model_id: String,
    sha256: [u8; 32],
    dimensions: NonZeroUsize,
    max_tokens: u32,
    document_prefix: String,
    query_prefix: String,
    last: bool,
}

#[derive(Deserialize)]
struct Input {
    id: String,
    layer: String,
    text: String,
    measure: bool,
}

#[derive(Serialize)]
struct Output<'a> {
    id: &'a str,
    body_tokens: usize,
    document: Option<Vec<f32>>,
    query: Option<Vec<f32>>,
}

fn main() {
    let args: Vec<_> = env::args_os().skip(1).map(PathBuf::from).collect();
    let [path, input, output, threads] = args.as_slice() else {
        panic!("usage: b5_pdf_embed <GGUF> <reference.json> <actual.json> <threads>");
    };
    let threads: NonZeroUsize = threads.to_str().unwrap().parse().unwrap();
    let reference: Reference = serde_json::from_slice(&fs::read(input).unwrap()).unwrap();
    let profile = reference.profile;
    let mut digest = Sha256::new();
    io::copy(&mut fs::File::open(path).unwrap(), &mut digest).unwrap();
    assert_eq!(<[u8; 32]>::from(digest.finalize()), profile.sha256);
    let descriptor = ModelDescriptor {
        name: profile.model_id.clone(),
        download_urls: Vec::new(),
        profile: EmbeddingProfile {
            model_id: profile.model_id,
            model_sha256: profile.sha256,
            dimensions: profile.dimensions,
            max_tokens: profile.max_tokens,
            document_prefix: profile.document_prefix,
            query_prefix: profile.query_prefix,
            pooling: if profile.last {
                Pooling::LastToken
            } else {
                Pooling::Mean
            },
            quantization: "Q8_0".into(),
            preprocessing_version: PREPROCESSING_VERSION,
        },
    };
    let load = Instant::now();
    let factory = LlamaEmbedderFactory::new(EmbedOptions {
        threads,
        batch_size: NonZeroUsize::new(16).unwrap(),
    });
    let embedder = factory.load(&descriptor, path).unwrap();
    println!(
        "load {:.3}s, metal={}, threads={threads}",
        load.elapsed().as_secs_f64(),
        cfg!(feature = "metal")
    );
    let start = Instant::now();
    let cancel = CancelToken::new();
    let mut outputs = Vec::new();
    for layer in reference.rows.chunk_by(|a, b| a.layer == b.layer) {
        let layer_start = Instant::now();
        let texts: Vec<_> = layer
            .iter()
            .filter(|row| row.measure)
            .map(|row| row.text.as_str())
            .collect();
        let docs = embedder.embed_documents(&texts, &cancel).unwrap();
        assert_eq!(docs.len(), texts.len());
        let mut docs = docs.into_iter();
        for row in layer {
            let count = embedder.count_tokens(&row.text);
            let (document, query) = if row.measure {
                (
                    Some(docs.next().unwrap().0),
                    Some(embedder.embed_query(&row.text, &cancel).unwrap().0),
                )
            } else {
                assert_eq!(
                    embedder.embed_documents(&[&row.text], &cancel),
                    Err(PortError::InvalidArgument)
                );
                assert_eq!(
                    embedder.embed_query(&row.text, &cancel),
                    Err(PortError::InvalidArgument)
                );
                (None, None)
            };
            outputs.push(Output {
                id: &row.id,
                body_tokens: count,
                document,
                query,
            });
        }
        println!(
            "{}: {} evaluated of {} in {:.3}s",
            layer[0].layer,
            texts.len(),
            layer.len(),
            layer_start.elapsed().as_secs_f64()
        );
    }
    println!("inference {:.3}s", start.elapsed().as_secs_f64());
    serde_json::to_writer(fs::File::create(output).unwrap(), &outputs).unwrap();
}
