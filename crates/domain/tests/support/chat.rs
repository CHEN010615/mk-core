use mk_ports::{fake::FakeChatClient, ChatClient, ChatEvent};
use std::sync::Arc;

pub fn client() -> Arc<dyn ChatClient> {
    Arc::new(FakeChatClient::new(vec![Ok(ChatEvent::Finished)]))
}
