//! 真实版组合根。只装配各端口，数据与任务生命周期由 domain 管理。
mod adapters;
mod catalog;
mod convert;
pub(crate) use convert::rows;

use crate::services::Core;
use crate::{fail, BackgroundScheduler, CoreConfig, CoreResult, SourceResolver};
use mk_domain as domain;
use mk_embed::{EmbedOptions, LlamaEmbedderFactory};
use mk_index::{IndexOptions, SqliteIndexStore};
use mk_llm::HttpChatClient;
use mk_ports::status;
use std::num::NonZeroUsize;
use std::path::{Path, PathBuf};
use std::sync::{Arc, OnceLock};
use tokio::runtime::Runtime;

pub struct Shared {
    pub core: domain::Core,
    pub scheduler: Arc<dyn BackgroundScheduler>,
}

fn positive(n: i32) -> CoreResult<NonZeroUsize> {
    usize::try_from(n)
        .ok()
        .and_then(NonZeroUsize::new)
        .ok_or_else(|| fail(status::INVALID_ARGUMENT))
}

fn available_space(path: &Path) -> domain::Result<u64> {
    let stats = rustix::fs::statvfs(path).map_err(|_| domain::Status {
        code: status::INTERNAL,
        retryable: false,
    })?;
    Ok(stats.f_bavail.saturating_mul(stats.f_frsize))
}

// A shared I/O runtime lives for the process. Dropping the last Runtime from a
// UniFFI async callback would block the caller and panic inside Tokio.
fn network() -> Arc<Runtime> {
    static NETWORK: OnceLock<Arc<Runtime>> = OnceLock::new();
    NETWORK
        .get_or_init(|| {
            Arc::new(
                tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                    .expect("create network runtime"),
            )
        })
        .clone()
}

pub(crate) async fn open(
    config: CoreConfig,
    scheduler: Arc<dyn BackgroundScheduler>,
    resolver: Arc<dyn SourceResolver>,
) -> CoreResult<Arc<Core>> {
    let data_dir = PathBuf::from(config.data_dir);
    let cache_dir = PathBuf::from(config.cache_dir);
    if !data_dir.is_absolute() || !cache_dir.is_absolute() {
        return Err(fail(status::INVALID_ARGUMENT));
    }
    let threads = positive(config.device.max_threads)?;
    let batch_size = positive(config.device.embed_batch_size)?;
    let memory = positive(config.device.memory_budget_mb)?
        .get()
        .checked_mul(1024 * 1024)
        .ok_or_else(|| fail(status::INVALID_ARGUMENT))?;
    // Keep one quarter for the optional vector cache. More than four concurrent
    // SQLite readers are unnecessary on mobile.
    let options = IndexOptions {
        read_connections: threads.min(NonZeroUsize::new(4).expect("nonzero")),
        vector_cache_bytes: memory / 4,
    };
    let index_dir = data_dir.clone();
    let index = tokio::task::spawn_blocking(move || {
        for dir in [&index_dir, &cache_dir] {
            std::fs::create_dir_all(dir).map_err(|error| {
                fail(match error.kind() {
                    std::io::ErrorKind::StorageFull => status::STORAGE_FULL,
                    _ => status::INTERNAL,
                })
            })?;
        }
        SqliteIndexStore::open(index_dir.join("index.sqlite"), options).map_err(|e| fail(e.code()))
    })
    .await
    .expect("index open must not panic")?;
    let network = network();
    #[cfg(not(feature = "real-contract"))]
    let (catalog, downloader) = (
        catalog::models(),
        Arc::new(
            mk_llm::HttpDownloader::new(network.clone(), std::time::Duration::from_secs(60))
                .map_err(|e| fail(e.code()))?,
        ),
    );
    #[cfg(feature = "real-contract")]
    let (catalog, downloader) = catalog::contract_models()?;
    let embedding = domain::EmbeddingConfig {
        batch_size,
        catalog,
        factory: Arc::new(LlamaEmbedderFactory::new(EmbedOptions {
            threads,
            batch_size,
        })),
        downloader,
        available_space: Arc::new(available_space),
    };
    let core = domain::Core::open(
        domain::Config {
            data_dir,
            max_threads: threads.get(),
            embedding,
            chat_client: Arc::new(HttpChatClient::new(network)),
        },
        Arc::new(mk_pdf::PdfiumExtractor),
        Arc::new(index),
        Arc::new(adapters::Resolver(resolver)),
    )
    .await?;
    Ok(Arc::new(Core::new(Arc::new(Shared { core, scheduler }))))
}

pub(crate) use adapters::{file, folder};
