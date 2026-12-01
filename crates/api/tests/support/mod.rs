use std::sync::{Arc, Mutex};

use mkcore::*;

pub struct Secrets(pub Mutex<Vec<(String, String)>>);
impl SecretStore for Secrets {
    fn get(&self, key: String) -> Result<Option<String>, AdapterError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .find(|(k, _)| *k == key)
            .map(|(_, v)| v.clone()))
    }
    fn set(&self, key: String, value: String) -> Result<(), AdapterError> {
        let mut m = self.0.lock().unwrap();
        m.retain(|(k, _)| *k != key);
        m.push((key, value));
        Ok(())
    }
    fn delete(&self, key: String) -> Result<(), AdapterError> {
        self.0.lock().unwrap().retain(|(k, _)| *k != key);
        Ok(())
    }
    fn list_keys(&self) -> Result<Vec<String>, AdapterError> {
        Ok(self
            .0
            .lock()
            .unwrap()
            .iter()
            .map(|(k, _)| k.clone())
            .collect())
    }
}
pub struct Sched;
impl BackgroundScheduler for Sched {
    fn request_run(&self, _: BackgroundWork) -> Result<(), AdapterError> {
        Ok(())
    }
    fn cancel(&self, _: BackgroundWork) -> Result<(), AdapterError> {
        Ok(())
    }
}
pub struct Resolver;
impl SourceResolver for Resolver {
    fn resolve_file(&self, _: String) -> Result<Arc<dyn FileSource>, AdapterError> {
        Err(AdapterError::NotFound)
    }
    fn resolve_folder(&self, _: String) -> Result<Arc<dyn FolderSource>, AdapterError> {
        Err(AdapterError::NotFound)
    }
    fn release(&self, _: String) {}
}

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
