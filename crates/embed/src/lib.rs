//! The llama.cpp implementation of the embedding ports.

mod native;

#[cfg(test)]
#[path = "../tests/support/mod.rs"]
mod test_support;

use std::{
    num::NonZeroUsize,
    path::Path,
    sync::{Arc, Mutex},
};

use mk_ports::{
    CancelToken, Embedder, EmbedderFactory, EmbeddingProfile, ModelDescriptor, PortError, Result,
    Vector,
};

use native::{check_cancelled, Session};

/// Version of body preprocessing supported by this backend.
pub const PREPROCESSING_VERSION: u32 = 1;

/// Thread and document batch limits from the device profile.
#[derive(Clone, Copy, Debug)]
pub struct EmbedOptions {
    pub threads: NonZeroUsize,
    pub batch_size: NonZeroUsize,
}

/// Loads independent GGUF models using the selected native backend.
pub struct LlamaEmbedderFactory(EmbedOptions);

impl LlamaEmbedderFactory {
    pub fn new(options: EmbedOptions) -> Self {
        Self(options)
    }
}

impl EmbedderFactory for LlamaEmbedderFactory {
    fn load(&self, descriptor: &ModelDescriptor, model_file: &Path) -> Result<Arc<dyn Embedder>> {
        if descriptor.profile.preprocessing_version != PREPROCESSING_VERSION {
            return Err(PortError::InvalidArgument);
        }
        // Domain verifies the full GGUF SHA-256 when publishing the downloaded file.
        let profile = descriptor.profile.clone();
        let session = Session::load(model_file, &profile, self.0)?;
        Ok(Arc::new(LlamaEmbedder {
            profile,
            session: Mutex::new(session),
        }))
    }
}

struct LlamaEmbedder {
    profile: EmbeddingProfile,
    session: Mutex<Session>,
}

impl LlamaEmbedder {
    fn embed(&self, texts: &[&str], prefix: &str, cancel: &CancelToken) -> Result<Vec<Vector>> {
        check_cancelled(cancel)?;
        let mut session = self
            .session
            .lock()
            .expect("embedding context mutex poisoned");
        check_cancelled(cancel)?;
        let mut output = Vec::new();
        output
            .try_reserve_exact(texts.len())
            .map_err(|_| PortError::OutOfMemory)?;
        let mut batch = Vec::with_capacity(session.batch_size);
        let mut token_count = 0;
        for text in texts {
            let tokens = session.prepare(text, prefix, self.profile.max_tokens)?;
            // Keep the 512-row split of a long sequence independent of surrounding inputs.
            if !batch.is_empty()
                && (batch.len() == session.batch_size
                    || token_count + tokens.len() > session.submit_limit)
            {
                session.run(&batch, self.profile.dimensions.get(), &mut output, cancel)?;
                batch.clear();
                token_count = 0;
            }
            token_count += tokens.len();
            batch.push(tokens);
        }
        if !batch.is_empty() {
            session.run(&batch, self.profile.dimensions.get(), &mut output, cancel)?;
        }
        check_cancelled(cancel)?;
        Ok(output)
    }
}

impl Embedder for LlamaEmbedder {
    fn profile(&self) -> EmbeddingProfile {
        self.profile.clone()
    }

    fn count_tokens(&self, text: &str) -> usize {
        self.session
            .lock()
            .expect("embedding context mutex poisoned")
            .count_tokens(text)
    }

    fn embed_documents(&self, texts: &[&str], cancel: &CancelToken) -> Result<Vec<Vector>> {
        self.embed(texts, &self.profile.document_prefix, cancel)
    }

    fn embed_query(&self, text: &str, cancel: &CancelToken) -> Result<Vector> {
        let [vector]: [Vector; 1] = self
            .embed(&[text], &self.profile.query_prefix, cancel)?
            .try_into()
            .expect("one vector for one query");
        Ok(vector)
    }
}
