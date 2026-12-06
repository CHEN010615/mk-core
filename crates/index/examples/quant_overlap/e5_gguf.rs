//! Standalone driver for a read-only checkout of the pinned mk-embed adapter.
use std::fs;
use std::io::{BufWriter, Write};
use std::num::NonZeroUsize;
use std::path::PathBuf;
use std::time::Instant;

use mk_embed::{EmbedOptions, LlamaEmbedderFactory};
use mk_ports::{CancelToken, EmbedderFactory, EmbeddingProfile, ModelDescriptor, Pooling, Vector};

fn write_vectors(output: &mut impl Write, vectors: impl IntoIterator<Item = Vector>) {
    for vector in vectors {
        for value in vector.0 {
            output.write_all(&value.to_le_bytes()).unwrap();
        }
    }
}

fn main() {
    let args: Vec<PathBuf> = std::env::args_os().skip(1).map(PathBuf::from).collect();
    let [model, dataset, output] = args.as_slice() else {
        panic!("usage: e5_gguf <candidate.gguf> <dataset-dir> <output-dir>");
    };
    let hash = "3a98dd889ee152d923991c60df2fad21e39f7441a5ee302a0a050d5137993b60";
    let descriptor = ModelDescriptor {
        profile: EmbeddingProfile {
            model_id: "multilingual-e5-small-public-candidate".into(),
            model_sha256: std::array::from_fn(|i| {
                u8::from_str_radix(&hash[2 * i..2 * i + 2], 16).unwrap()
            }),
            dimensions: NonZeroUsize::new(384).unwrap(),
            max_tokens: 500,
            document_prefix: "passage: ".into(),
            query_prefix: "query: ".into(),
            pooling: Pooling::Mean,
            quantization: "Q8_0".into(),
            preprocessing_version: 1,
        },
        name: "multilingual-e5-small public candidate".into(),
        download_urls: Vec::new(),
    };
    let factory = LlamaEmbedderFactory::new(EmbedOptions {
        threads: NonZeroUsize::new(4).unwrap(),
        batch_size: NonZeroUsize::new(16).unwrap(),
    });
    let embedder = factory
        .load(&descriptor, model)
        .expect("load candidate GGUF");
    let corpus = fs::read_to_string(dataset.join("corpus.tsv")).unwrap();
    let queries = fs::read_to_string(dataset.join("queries.tsv")).unwrap();
    let documents: Vec<_> = corpus
        .lines()
        .map(|row| row.split_once('\t').unwrap().1)
        .collect();
    fs::create_dir_all(output).unwrap();
    let cancel = CancelToken::new();
    let started = Instant::now();
    let mut doc_file = BufWriter::new(fs::File::create(output.join("corpus.f32le")).unwrap());
    for batch in documents.chunks(64) {
        let vectors = embedder
            .embed_documents(batch, &cancel)
            .expect("embed candidate documents");
        write_vectors(&mut doc_file, vectors);
    }
    doc_file.flush().unwrap();
    let mut query_file = BufWriter::new(fs::File::create(output.join("queries.f32le")).unwrap());
    for row in queries.lines() {
        let query = row.rsplit_once('\t').unwrap().1;
        let vector = embedder
            .embed_query(query, &cancel)
            .expect("embed candidate query");
        write_vectors(&mut query_file, [vector]);
    }
    query_file.flush().unwrap();
    eprintln!("E5 GGUF inference: {:.2}s", started.elapsed().as_secs_f64());
}
