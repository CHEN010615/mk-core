//! mk-core 对外接口（UniFFI）。0.1.0 只有 Fake 实现（api-v0.md §14）。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

uniffi::setup_scaffolding!();

mod adapters;
mod error;
mod services;
mod state;
mod types;

pub use adapters::*;
pub use error::*;
pub use services::*;
pub use types::*;

fn open_dirs() -> &'static Mutex<HashSet<String>> {
    static D: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    D.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) fn release_data_dir(dir: &str) {
    open_dirs().lock().unwrap_or_else(|e| e.into_inner()).remove(dir);
}

/// core 的语义版本号
#[uniffi::export]
pub fn core_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// 打开 core。同一个 data_dir 不能被两个 Core 同时打开，第二个返回 StorageLocked。
/// 恢复的任务处于 Paused { Background } 状态，直到 App 调用 jobs().enter_foreground()。
#[uniffi::export(async_runtime = "tokio")]
pub async fn open_core(
    config: CoreConfig,
    secret_store: Arc<dyn SecretStore>,
    background_scheduler: Arc<dyn BackgroundScheduler>,
    source_resolver: Arc<dyn SourceResolver>,
) -> CoreResult<Arc<Core>> {
    let dir = config.data_dir.clone();
    if dir.is_empty() {
        return Err(fail(ErrorCode::InvalidArgument, "data_dir 为空"));
    }
    if !open_dirs().lock().unwrap_or_else(|e| e.into_inner()).insert(dir.clone()) {
        return Err(fail(ErrorCode::StorageLocked, "data_dir 已被另一个 Core 打开"));
    }
    let data_dir = PathBuf::from(&dir);
    let prepared = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir.join("files"))?;
        std::fs::create_dir_all(data_dir.join("samples"))?;
        std::fs::write(data_dir.join("samples/sample.pdf"), state::SAMPLE_PDF)?;
        std::fs::create_dir_all(&config.cache_dir)
    })();
    if let Err(e) = prepared {
        release_data_dir(&dir);
        return Err(fail(ErrorCode::StorageFull, e.to_string()));
    }
    let fake = config.fake.clone();
    let scenario = fake.as_ref().map(|f| f.scenario.clone()).unwrap_or_else(|| "default".into());
    let speed = fake.as_ref().map(|f| f.speed).unwrap_or(1.0);
    let sh = state::Shared::new(data_dir, &scenario, speed, secret_store.clone(), background_scheduler, source_resolver, dir);

    // 清理孤立的密钥，并恢复“已设置 Key”的标记（§13.2 第 5 条）
    let sh2 = sh.clone();
    let store = secret_store;
    let _ = tokio::task::spawn_blocking(move || {
        if let Ok(keys) = store.list_keys() {
            sh2.with(|st| {
                for k in keys.iter().filter(|k| k.starts_with("mk.provider.")) {
                    let id = &k["mk.provider.".len()..];
                    match st.providers.iter_mut().find(|p| p.id == id) {
                        Some(p) => p.has_key = true,
                        None => {
                            let _ = store.delete(k.clone());
                        }
                    }
                }
            });
        }
    })
    .await;
    Ok(Arc::new(Core::new(sh)))
}
