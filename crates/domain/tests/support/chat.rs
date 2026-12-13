use super::{AdapterError, ChatConfig, SecretStore};
use mk_ports::{fake::FakeChatClient, ChatEvent};
use std::{
    collections::BTreeMap,
    sync::{Arc, Mutex},
};

#[derive(Default)]
struct Secrets(Mutex<BTreeMap<String, String>>);

impl SecretStore for Secrets {
    fn get(&self, key: &str) -> Result<Option<String>, AdapterError> {
        Ok(self.0.lock().unwrap().get(key).cloned())
    }
    fn set(&self, key: &str, value: &str) -> Result<(), AdapterError> {
        self.0.lock().unwrap().insert(key.into(), value.into());
        Ok(())
    }
    fn delete(&self, key: &str) -> Result<(), AdapterError> {
        self.0.lock().unwrap().remove(key);
        Ok(())
    }
    fn list_keys(&self) -> Result<Vec<String>, AdapterError> {
        Ok(self.0.lock().unwrap().keys().cloned().collect())
    }
}

pub fn chat() -> ChatConfig {
    ChatConfig {
        client: Arc::new(FakeChatClient::new(vec![Ok(ChatEvent::Finished)])),
        secrets: Arc::new(Secrets::default()),
    }
}
