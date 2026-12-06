use std::path::Path;
use std::sync::Arc;

use unicode_normalization::UnicodeNormalization;

use crate::{
    CancelToken, Embedder, EmbedderFactory, EmbeddingProfile, ModelDescriptor, PortError, Result,
    Vector,
};

use super::check;

fn preprocess(text: &str) -> String {
    text.nfc().collect::<String>().trim().to_owned()
}

pub struct FakeEmbedder(EmbeddingProfile);

impl FakeEmbedder {
    pub fn new(profile: EmbeddingProfile) -> Self {
        Self(profile)
    }

    fn embed(&self, text: &str, prefix: &str) -> Result<Vector> {
        let text = preprocess(text);
        if text.is_empty() || text.chars().count() > self.0.max_tokens as usize {
            return Err(PortError::InvalidArgument);
        }
        // Fixed arithmetic keeps fixtures reproducible across host toolchains.
        let mut state = 14_695_981_039_346_656_037_u64;
        for byte in self
            .0
            .model_sha256
            .into_iter()
            .chain(prefix.bytes())
            .chain(text.bytes())
        {
            state = (state ^ u64::from(byte)).wrapping_mul(1_099_511_628_211);
        }
        let mut values: Vec<_> = (0..self.0.dimensions.get())
            .map(|_| {
                state = state
                    .wrapping_mul(6_364_136_223_846_793_005)
                    .wrapping_add(1);
                (state >> 56) as f32 - 127.5
            })
            .collect();
        let norm = values.iter().map(|value| value * value).sum::<f32>().sqrt();
        for value in &mut values {
            *value /= norm;
        }
        Ok(Vector(values))
    }
}

impl Embedder for FakeEmbedder {
    fn profile(&self) -> EmbeddingProfile {
        self.0.clone()
    }

    fn embed_documents(&self, texts: &[&str], cancel: &CancelToken) -> Result<Vec<Vector>> {
        check(cancel)?;
        texts
            .iter()
            .map(|text| {
                check(cancel)?;
                self.embed(text, &self.0.document_prefix)
            })
            .collect()
    }

    fn embed_query(&self, text: &str, cancel: &CancelToken) -> Result<Vector> {
        check(cancel)?;
        self.embed(text, &self.0.query_prefix)
    }

    // The Fake treats each body Unicode scalar as one token.
    fn count_tokens(&self, text: &str) -> usize {
        preprocess(text).chars().count()
    }
}

/// Loads independent in-memory embedders from the given profiles.
pub struct FakeEmbedderFactory;

impl EmbedderFactory for FakeEmbedderFactory {
    fn load(&self, descriptor: &ModelDescriptor, _: &Path) -> Result<Arc<dyn Embedder>> {
        if descriptor.profile.preprocessing_version != 1 {
            return Err(PortError::InvalidArgument);
        }
        Ok(Arc::new(FakeEmbedder::new(descriptor.profile.clone())))
    }
}
