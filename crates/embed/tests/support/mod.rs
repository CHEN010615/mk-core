use std::{num::NonZeroUsize, path::PathBuf, sync::OnceLock};

use mk_ports::{EmbeddingProfile, ModelDescriptor, Pooling};

#[path = "../../artifact.rs"]
mod artifact;

const MINI: &str = "https://huggingface.co/Mungert/all-MiniLM-L6-v2-GGUF/resolve/03fafbc9f3f0084a85f48f0308c94eb6519d2136/all-MiniLM-L6-v2-q8_0.gguf";
const STORIES: &str = "https://huggingface.co/ggml-org/models/resolve/499bc8821c6b12b4e53c5bffcb21ec206f212d81/tinyllamas/stories260K.gguf";

pub(crate) fn model(stories: bool) -> &'static (ModelDescriptor, PathBuf) {
    static MINILM: OnceLock<(ModelDescriptor, PathBuf)> = OnceLock::new();
    static TINY: OnceLock<(ModelDescriptor, PathBuf)> = OnceLock::new();
    let (slot, name, url, sha, dimensions, pooling, quantization) = if stories {
        (
            &TINY,
            "stories260k",
            STORIES,
            "270cba1bd5109f42d03350f60406024560464db173c0e387d91f0426d3bd256d",
            64,
            Pooling::LastToken,
            "F32",
        )
    } else {
        (
            &MINILM,
            "minilm-q8",
            MINI,
            "8bec6c677af5e1dfff565df35c959be92fb9b8ce0ae3d800aa541780d5f78c12",
            384,
            Pooling::Mean,
            "Q8_0",
        )
    };
    slot.get_or_init(|| {
        let directory = std::env::var_os("MK_EMBED_MODELS_DIR").map_or_else(
            || std::env::temp_dir().join(format!("mk-embed-tests-{}", std::process::id())),
            PathBuf::from,
        );
        let path = directory.join(format!("{name}.gguf"));
        let hash = artifact::sha256(sha);
        artifact::fetch(&path, url, hash);
        (
            ModelDescriptor {
                profile: EmbeddingProfile {
                    model_id: name.into(),
                    model_sha256: hash,
                    dimensions: NonZeroUsize::new(dimensions).unwrap(),
                    max_tokens: 32,
                    document_prefix: "passage: ".into(),
                    query_prefix: "query: ".into(),
                    pooling,
                    quantization: quantization.into(),
                    preprocessing_version: 1,
                },
                name: name.into(),
                download_urls: vec![url.into()],
            },
            path,
        )
    })
}
