use std::{num::NonZeroUsize, thread};

use mk_embed::{EmbedOptions, LlamaEmbedderFactory};
use mk_ports::{
    conformance::{embedder_factory_suite, embedder_suite},
    CancelToken, Embedder, EmbedderFactory, EmbeddingFailure, EmbeddingProfile, PortError,
};

mod support;
use support::model;

fn factory() -> LlamaEmbedderFactory {
    LlamaEmbedderFactory::new(EmbedOptions {
        threads: NonZeroUsize::new(2).unwrap(),
        batch_size: NonZeroUsize::new(16).unwrap(),
    })
}

struct TestHandle(std::sync::Arc<dyn Embedder>);

impl Embedder for TestHandle {
    fn profile(&self) -> EmbeddingProfile {
        self.0.profile()
    }
    fn embed_documents(
        &self,
        texts: &[&str],
        cancel: &CancelToken,
    ) -> mk_ports::Result<Vec<mk_ports::Vector>> {
        self.0.embed_documents(texts, cancel)
    }
    fn embed_query(&self, text: &str, cancel: &CancelToken) -> mk_ports::Result<mk_ports::Vector> {
        self.0.embed_query(text, cancel)
    }
    fn count_tokens(&self, text: &str) -> usize {
        self.0.count_tokens(text)
    }
}

#[test]
fn minilm_embeds_with_the_port_contract() {
    let (descriptor, path) = model(false);
    let at_limit = vec!["a"; descriptor.profile.max_tokens as usize].join(" ");
    let over_limit = format!("{at_limit} a");
    embedder_suite(
        || Ok(Box::new(TestHandle(factory().load(descriptor, path)?))),
        &at_limit,
        &over_limit,
    )
    .unwrap();
}

#[test]
fn factory_loads_independent_models() {
    let (a, a_path) = model(false);
    let (b, b_path) = model(true);
    embedder_factory_suite(|| Ok(Box::new(factory())), [(a, a_path), (b, b_path)]).unwrap();
}

#[test]
fn last_token_keeps_document_order_across_native_submissions() {
    let (descriptor, path) = model(true);
    let mut descriptor = descriptor.clone();
    descriptor.profile.max_tokens = 768;
    let embedder = factory().load(&descriptor, path).unwrap();
    let first = vec!["a"; 600].join(" ");
    let last = format!("{first} result");
    let texts = ["alpha", first.as_str(), "two words", last.as_str()];
    let cancel = CancelToken::new();
    assert_eq!(embedder.count_tokens(&first), 600);
    let batch = embedder.embed_documents(&texts, &cancel).unwrap();
    for (actual, text) in batch.iter().zip(texts) {
        let individual = embedder.embed_documents(&[text], &cancel).unwrap();
        assert!(actual
            .0
            .iter()
            .zip(&individual[0].0)
            .all(|(a, b)| (a - b).abs() <= 1e-5));
    }
    assert_ne!(batch[1], batch[3]);
}

#[test]
fn short_query_is_independent_of_previous_long_sequences() {
    let (descriptor, path) = model(true);
    let mut descriptor = descriptor.clone();
    descriptor.profile.max_tokens = 768;
    let embedder = factory().load(&descriptor, path).unwrap();
    let cancel = CancelToken::new();
    let reference = embedder.embed_query("short", &cancel).unwrap();
    let long = " a".repeat(600);
    embedder
        .embed_documents(&[&long, "other"], &cancel)
        .unwrap();
    assert_eq!(embedder.embed_query("short", &cancel).unwrap(), reference);
}

#[test]
fn concurrent_queries_equal_serial_queries() {
    let (descriptor, path) = model(false);
    let embedder = factory().load(descriptor, path).unwrap();
    let texts = ["alpha", "two words", "the third input", "four"];
    let serial = texts.map(|text| embedder.embed_query(text, &CancelToken::new()).unwrap());
    let parallel = thread::scope(|scope| {
        texts
            .map(|text| {
                scope.spawn({
                    let embedder = &embedder;
                    move || embedder.embed_query(text, &CancelToken::new()).unwrap()
                })
            })
            .map(|handle| handle.join().unwrap())
    });
    assert_eq!(parallel, serial);
}

#[test]
fn load_distinguishes_bad_file_and_dimension_mismatch() {
    let (descriptor, path) = model(false);
    let factory = factory();
    assert_eq!(
        factory
            .load(descriptor, &path.with_extension("missing"))
            .err(),
        Some(PortError::EmbeddingFailed(EmbeddingFailure::Load))
    );

    let mut wrong = descriptor.clone();
    wrong.profile.dimensions = NonZeroUsize::new(1).unwrap();
    assert_eq!(factory.load(&wrong, path).err(), Some(PortError::Internal));
}
