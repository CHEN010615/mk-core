use crate::{CancelToken, ChatClient, ChatEvent, ChatRequest, Endpoint, PortError, Result};

use super::{require, SuiteResult};

/// Scenarios for the chat backend's local test peer or Fake.
pub enum ChatCase {
    /// One or more non-empty deltas, a usage report, then Finished.
    Complete,
    /// One delta, then NetworkInterrupted.
    Fail,
    /// The first delta arrives while more output is available. The suite then cancels.
    Cancel,
}

pub struct ChatInput {
    pub client: Box<dyn ChatClient>,
    pub endpoint: Endpoint,
    pub request: ChatRequest,
}

/// The test peer returns at most 16 deltas in the completion scenario.
pub fn chat_client_suite(make: impl Fn(ChatCase) -> Result<ChatInput>) -> SuiteResult {
    let input = make(ChatCase::Complete)?;
    let cancel = CancelToken::new();
    let mut stream = input
        .client
        .stream(&input.endpoint, input.request, &cancel)?;
    let events: Vec<_> = std::iter::from_fn(|| stream.next()).take(19).collect();
    require(
        matches!(events.as_slice(), [deltas @ .., Ok(ChatEvent::Usage { .. }), Ok(ChatEvent::Finished)]
            if !deltas.is_empty()
                && deltas.len() <= 16
                && deltas.iter().all(|event| matches!(event, Ok(ChatEvent::Delta { text }) if !text.is_empty()))),
        "deltas then usage then end",
    )?;
    require(stream.next().is_none(), "completed stream stays closed")?;

    let input = make(ChatCase::Fail)?;
    let mut stream = input
        .client
        .stream(&input.endpoint, input.request, &cancel)?;
    require(
        matches!(stream.next(), Some(Ok(ChatEvent::Delta { .. }))),
        "partial delta before failure",
    )?;
    require(
        stream.next() == Some(Err(PortError::NetworkInterrupted)),
        "terminal stream error",
    )?;
    require(stream.next().is_none(), "stream error emitted once")?;

    let input = make(ChatCase::Cancel)?;
    let mut stream = input
        .client
        .stream(&input.endpoint, input.request, &cancel)?;
    require(
        matches!(stream.next(), Some(Ok(ChatEvent::Delta { .. }))),
        "delta before cancellation",
    )?;
    cancel.cancel();
    require(
        stream.next() == Some(Err(PortError::Cancelled)),
        "cancel terminates generation without another delta",
    )?;
    require(stream.next().is_none(), "cancelled stream stays closed")
}
