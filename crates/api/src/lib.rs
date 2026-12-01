//! mk-core 对外接口（UniFFI）。0.1.0 只有 Fake 实现（api-v0.md §14）。

use std::collections::HashSet;
use std::path::PathBuf;
use std::sync::{Arc, Mutex, OnceLock};

uniffi::setup_scaffolding!();

mod adapters;
mod error;
mod fake_errors;
mod fixtures;
mod persist;
mod services;
mod state;
mod types;
mod validation;

pub use adapters::*;
pub use error::*;
pub use services::*;
pub use types::*;

fn open_dirs() -> &'static Mutex<HashSet<String>> {
    static D: OnceLock<Mutex<HashSet<String>>> = OnceLock::new();
    D.get_or_init(|| Mutex::new(HashSet::new()))
}

pub(crate) fn release_data_dir(dir: &str) {
    open_dirs()
        .lock()
        .expect("data_dir 锁中毒，不能继续访问打开目录集合")
        .remove(dir);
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
    let mut fake = match config.fake {
        Some(fake) => fake,
        None => FakeOptions {
            scenario: "default".into(),
            speed: 1.0,
            persist: false,
        },
    };
    let validation::Speed(speed) = validation::Speed::try_from(fake.speed)?;
    fake.speed = speed;
    let dir = config.data_dir.clone();
    if dir.is_empty() {
        return Err(fail(ErrorCode::InvalidArgument, "data_dir 为空"));
    }
    let data_dir = PathBuf::from(&dir);
    if fake.scenario == "errors"
        && data_dir
            .file_name()
            .is_some_and(|name| name == "fake-storage-corrupted")
    {
        return Err(fail(ErrorCode::StorageCorrupted, "Fake 模拟快照损坏"));
    }
    if !open_dirs()
        .lock()
        .expect("data_dir 锁中毒，不能继续访问打开目录集合")
        .insert(dir.clone())
    {
        return Err(fail(
            ErrorCode::StorageLocked,
            "data_dir 已被另一个 Core 打开",
        ));
    }
    let prepared = (|| -> std::io::Result<()> {
        std::fs::create_dir_all(data_dir.join("files"))?;
        std::fs::create_dir_all(data_dir.join("samples"))?;
        std::fs::write(data_dir.join("samples/sample.pdf"), fixtures::SAMPLE_PDF)?;
        std::fs::create_dir_all(&config.cache_dir)
    })();
    if let Err(e) = prepared {
        release_data_dir(&dir);
        return Err(fail(
            ErrorCode::StorageFull,
            format!("准备数据目录失败：{:?}", e.kind()),
        ));
    }
    let sh = match state::Shared::new(
        data_dir,
        &fake,
        secret_store.clone(),
        background_scheduler,
        source_resolver,
        dir.clone(),
    ) {
        Ok(sh) => sh,
        Err(error) => {
            release_data_dir(&dir);
            return Err(error);
        }
    };

    // 清理孤立的密钥，并恢复“已设置 Key”的标记（§13.2 第 5 条）
    let sh2 = sh.clone();
    let store = secret_store;
    state::runtime()
        .spawn_blocking(move || -> CoreResult<()> {
            let keys = store.list_keys().map_err(CoreError::from)?;
            for key in keys
                .into_iter()
                .filter(|key| key.starts_with("mk.provider."))
            {
                let id = &key["mk.provider.".len()..];
                let known = match sh2.lock().providers.iter_mut().find(|p| p.id == id) {
                    Some(provider) => {
                        provider.has_key = true;
                        true
                    }
                    None => false,
                };
                if !known {
                    store.delete(key).map_err(CoreError::from)?;
                }
            }
            sh2.checkpoint(&sh2.lock())
        })
        .await
        .expect("安全存储初始化线程不应 panic")?;
    Ok(Arc::new(Core::new(sh)))
}
