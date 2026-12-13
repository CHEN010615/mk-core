mod chat;
mod index;
pub use chat::chat;
pub use index::TestIndex;

use mk_domain::{AdapterError, ChatConfig, EmbeddingConfig, ModelCatalogEntry, SecretStore};
use mk_ports::{Downloader, EmbedderFactory, EmbeddingProfile, ModelDescriptor, Pooling};
use sha2::{Digest, Sha256};
use std::num::NonZeroUsize;
use std::sync::Arc;

pub const URL: &str = "https://models.example/test";
pub const GGUF: &[u8] = b"known model bytes";

pub fn embedding(
    factory: Arc<dyn EmbedderFactory>,
    downloader: Arc<dyn Downloader>,
) -> EmbeddingConfig {
    EmbeddingConfig {
        batch_size: NonZeroUsize::new(1).unwrap(),
        catalog: vec![ModelCatalogEntry {
            descriptor: ModelDescriptor {
                profile: EmbeddingProfile {
                    model_id: "test".into(),
                    model_sha256: Sha256::digest(GGUF).into(),
                    dimensions: NonZeroUsize::new(4).unwrap(),
                    max_tokens: 512,
                    document_prefix: "doc: ".into(),
                    query_prefix: "query: ".into(),
                    pooling: Pooling::Mean,
                    quantization: "test".into(),
                    preprocessing_version: 1,
                },
                name: "Test model".into(),
                download_urls: vec![URL.into()],
            },
            download_size: GGUF.len() as u64,
            languages: vec!["zh".into()],
            is_default: true,
        }],
        factory,
        downloader,
        available_space: Arc::new(|_| Ok(u64::MAX)),
    }
}
