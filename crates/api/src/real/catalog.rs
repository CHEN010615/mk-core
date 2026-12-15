use mk_domain::ModelCatalogEntry;
use mk_ports::{EmbeddingProfile, ModelDescriptor, Pooling};
use std::num::NonZeroUsize;

fn digest(hex: &str) -> [u8; 32] {
    std::array::from_fn(|i| u8::from_str_radix(&hex[2 * i..2 * i + 2], 16).expect("B5 SHA-256"))
}

pub(super) fn models() -> Vec<ModelCatalogEntry> {
    vec![
        ModelCatalogEntry {
            descriptor: ModelDescriptor {
                profile: EmbeddingProfile {
                    model_id: "qwen3-embedding-0.6b".into(),
                    model_sha256: digest("06507c7b42688469c4e7298b0a1e16deff06caf291cf0a5b278c308249c3e439"),
                    dimensions: NonZeroUsize::new(1024).expect("nonzero"),
                    max_tokens: 8160,
                    document_prefix: String::new(),
                    query_prefix: "Instruct: Given a web search query, retrieve relevant passages that answer the query\nQuery:".into(),
                    pooling: Pooling::LastToken,
                    quantization: "Q8_0".into(),
                    preprocessing_version: mk_embed::PREPROCESSING_VERSION,
                },
                name: "Qwen3-Embedding-0.6B".into(),
                download_urls: vec!["https://huggingface.co/Qwen/Qwen3-Embedding-0.6B-GGUF/resolve/370f27d7550e0def9b39c1f16d3fbaa13aa67728/Qwen3-Embedding-0.6B-Q8_0.gguf".into()],
            },
            download_size: 639_150_592,
            languages: vec!["zh".into(), "en".into()],
            is_default: true,
        },
        ModelCatalogEntry {
            descriptor: ModelDescriptor {
                profile: EmbeddingProfile {
                    model_id: "multilingual-e5-small".into(),
                    model_sha256: digest("613d25eb9e37f15dcac006d3172dbce1b66b05e784fd96d5ef3c28417db84159"),
                    dimensions: NonZeroUsize::new(384).expect("nonzero"),
                    max_tokens: 500,
                    document_prefix: "passage: ".into(),
                    query_prefix: "query: ".into(),
                    pooling: Pooling::Mean,
                    quantization: "Q8_0".into(),
                    preprocessing_version: mk_embed::PREPROCESSING_VERSION,
                },
                name: "multilingual-e5-small".into(),
                download_urls: vec!["https://github.com/CHEN010615/mk-core/releases/download/models-multilingual-e5-small-1/multilingual-e5-small-Q8_0.gguf".into()],
            },
            download_size: 132_441_760,
            languages: vec!["zh".into(), "en".into()],
            is_default: false,
        },
    ]
}

// Both contract runners use the same small, checksum-pinned GGUF. Only the
// transfer is scripted. FFI, PDFium, llama.cpp, SQLite and HTTP are real.
#[cfg(feature = "real-contract")]
pub(super) fn contract_models() -> crate::CoreResult<(
    Vec<ModelCatalogEntry>,
    std::sync::Arc<dyn mk_ports::Downloader>,
)> {
    use mk_ports::{
        fake::{FakeDownload, FakeDownloader},
        status,
    };
    let path = std::env::var_os("MK_CONTRACT_GGUF")
        .ok_or_else(|| crate::fail(status::INVALID_ARGUMENT))?;
    let bytes = std::fs::read(path).map_err(|_| crate::fail(status::FILE_UNREADABLE))?;
    let mut entries = models();
    let entry = &mut entries[0];
    let profile = &mut entry.descriptor.profile;
    profile.model_sha256 =
        digest("270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d");
    profile.dimensions = NonZeroUsize::new(64).expect("nonzero");
    profile.max_tokens = 512;
    profile.quantization = "F32".into();
    entry.download_size = 1_185_376;
    let response = FakeDownload::Response {
        chunks: vec![Ok(bytes)],
        supports_range: true,
        total: Some(entry.download_size),
    };
    let downloader = FakeDownloader::new([(entry.descriptor.download_urls[0].clone(), response)]);
    Ok((entries, std::sync::Arc::new(downloader)))
}
