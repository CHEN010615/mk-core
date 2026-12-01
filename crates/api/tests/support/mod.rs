use std::sync::{Arc, Mutex};

use mkcore::*;

mod adapters;
mod resolver;

pub use adapters::{Sched, Secrets};
pub use resolver::Resolver;

pub async fn open(dir: &str, scenario: &str) -> Arc<Core> {
    let _ = std::fs::remove_dir_all(dir);
    open_core(
        CoreConfig {
            data_dir: format!("{dir}/data"),
            cache_dir: format!("{dir}/cache"),
            device: DeviceProfile {
                max_threads: 4,
                memory_budget_mb: 512,
                embed_batch_size: 16,
            },
            fake: Some(FakeOptions {
                scenario: scenario.into(),
                speed: 50.0,
                persist: false,
            }),
        },
        Arc::new(Secrets(Mutex::new(vec![]))),
        Arc::new(Sched),
        Arc::new(Resolver),
    )
    .await
    .expect("open_core")
}
