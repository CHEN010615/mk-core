use std::sync::Mutex;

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
