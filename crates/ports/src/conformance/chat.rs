use std::sync::mpsc;
use std::thread;
use std::time::{Duration, Instant};

use crate::{CancelToken, ChatClient, ChatEvent, ChatRequest, Endpoint, PortError, Result};

use super::{require, SuiteResult};

/// Scenarios for the chat backend's local test peer or Fake.
pub enum ChatCase {
    /// One or more non-empty deltas, then Finished.
    Complete,
    /// One delta, then NetworkInterrupted.
    Fail,
    /// The first delta arrives while more output is available. The suite then cancels.
    Cancel,
    /// The peer sends response headers, then keeps the connection open without any body bytes.
    /// Give the endpoint enough inactivity time to still be waiting when the suite cancels it.
    CancelWhileIdle,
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
    let events: Vec<_> = std::iter::from_fn(|| stream.next()).take(18).collect();
    require(
        matches!(events.as_slice(), [deltas @ .., Ok(ChatEvent::Finished)]
            if !deltas.is_empty()
                && deltas.len() <= 16
                && deltas.iter().all(|event| matches!(event, Ok(ChatEvent::Delta { text }) if !text.is_empty()))),
        "deltas then end",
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
    require(stream.next().is_none(), "cancelled stream stays closed")?;

    cancel_while_idle(make(ChatCase::CancelWhileIdle)?)
}

fn cancel_while_idle(input: ChatInput) -> SuiteResult {
    const QUIET_PERIOD: Duration = Duration::from_millis(20);
    const CANCEL_DEADLINE: Duration = Duration::from_millis(100);

    let cancel = CancelToken::new();
    let mut stream = input
        .client
        .stream(&input.endpoint, input.request, &cancel)?;
    let (starting, started) = mpsc::sync_channel(0);
    let (events, next) = mpsc::channel();
    // Run next off-thread so a backend that cannot interrupt its read cannot block the suite.
    let reader = thread::spawn(move || {
        starting.send(()).expect("suite awaits reader");
        let event = stream.next();
        let cancelled = event == Some(Err(PortError::Cancelled));
        if events.send((event, Instant::now())).is_ok() && cancelled {
            let _ = events.send((stream.next(), Instant::now()));
        }
    });
    started.recv().expect("reader signals before calling next");
    let while_idle = next.recv_timeout(QUIET_PERIOD);
    let cancelled_at = Instant::now();
    cancel.cancel();
    require(
        matches!(while_idle, Err(mpsc::RecvTimeoutError::Timeout)),
        "next waits for the silent response body",
    )?;
    require(
        matches!(
            next.recv_timeout(CANCEL_DEADLINE),
            Ok((Some(Err(PortError::Cancelled)), returned_at))
                if returned_at.saturating_duration_since(cancelled_at) <= CANCEL_DEADLINE
        ),
        "idle stream returns Cancelled within 100 ms",
    )?;
    require(
        matches!(next.recv_timeout(CANCEL_DEADLINE), Ok((None, _))),
        "idle stream stays closed after cancellation",
    )?;
    reader.join().expect("reader completed both calls");
    Ok(())
}
