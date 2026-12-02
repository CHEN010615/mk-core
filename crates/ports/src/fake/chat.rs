use std::collections::VecDeque;
use std::time::{Duration, Instant};

use crate::{CancelToken, ChatClient, ChatEvent, ChatEventStream, ChatRequest, Endpoint, Result};

use super::check;

/// Plays a script per request. End each script with Finished or an error.
pub struct FakeChatClient {
    script: Vec<Result<ChatEvent>>,
    delay: Duration,
}

impl FakeChatClient {
    pub fn new(script: Vec<Result<ChatEvent>>) -> Self {
        Self {
            script,
            delay: Duration::ZERO,
        }
    }

    pub fn with_delay(mut self, delay: Duration) -> Self {
        self.delay = delay;
        self
    }
}

impl ChatClient for FakeChatClient {
    fn stream(
        &self,
        _: &Endpoint,
        _: ChatRequest,
        cancel: &CancelToken,
    ) -> Result<Box<dyn ChatEventStream>> {
        check(cancel)?;
        Ok(Box::new(FakeChatStream {
            events: self.script.clone().into(),
            delay: self.delay,
            cancel: cancel.clone(),
        }))
    }
}

struct FakeChatStream {
    events: VecDeque<Result<ChatEvent>>,
    delay: Duration,
    cancel: CancelToken,
}

impl ChatEventStream for FakeChatStream {
    fn next(&mut self) -> Option<Result<ChatEvent>> {
        let next = self.events.pop_front()?;
        let start = Instant::now();
        let event = loop {
            if let Err(error) = check(&self.cancel) {
                break Err(error);
            }
            let remaining_delay = self.delay.saturating_sub(start.elapsed());
            if remaining_delay.is_zero() {
                break next;
            }
            // Waiting for a scripted event must remain interruptible.
            std::thread::sleep(remaining_delay.min(Duration::from_millis(10)));
        };
        if matches!(event, Err(_) | Ok(ChatEvent::Finished)) {
            self.events.clear();
        }
        Some(event)
    }
}
