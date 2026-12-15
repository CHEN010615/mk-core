//! mk-core 对外接口（UniFFI）。构建时选择 Fake 或真实版（api-v0.md §14）。

use std::sync::Arc;

#[cfg(any(
    all(feature = "fake", feature = "real"),
    not(any(feature = "fake", feature = "real"))
))]
compile_error!("select exactly one of fake and real");

#[cfg(all(feature = "real-contract", not(debug_assertions)))]
compile_error!("real-contract is for host development tests only");

uniffi::setup_scaffolding!();

mod adapters;
mod error;
#[cfg(feature = "fake")]
mod fake_errors;
#[cfg(feature = "fake")]
mod fixtures;
#[cfg(feature = "fake")]
mod persist;
#[cfg(feature = "real")]
mod real;
#[cfg_attr(feature = "real", path = "real/services.rs")]
mod services;
#[cfg(feature = "fake")]
mod state;
mod types;
mod validation;

pub use adapters::*;
pub use error::*;
pub use services::*;
pub use types::*;

#[cfg(feature = "fake")]
mod fake;
#[cfg(feature = "fake")]
use fake::release_data_dir;

/// core 的语义版本号
#[uniffi::export]
pub fn core_version() -> String {
    env!("CARGO_PKG_VERSION").to_string()
}

/// 打开 core。同一个 data_dir 不能被两个 Core 同时打开，第二个返回 42300。
/// 恢复的任务处于 10300 状态，直到 App 调用 jobs().enter_foreground()。
#[uniffi::export(async_runtime = "tokio")]
pub async fn open_core(
    config: CoreConfig,
    background_scheduler: Arc<dyn BackgroundScheduler>,
    source_resolver: Arc<dyn SourceResolver>,
) -> CoreResult<Arc<Core>> {
    #[cfg(feature = "fake")]
    {
        fake::open(config, background_scheduler, source_resolver)
    }
    #[cfg(feature = "real")]
    {
        real::open(config, background_scheduler, source_resolver).await
    }
}
