use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;

#[cfg(feature = "testing")]
use std::sync::atomic::AtomicUsize;

/// Shared, one-way cancellation signal. Clones observe the same state.
#[derive(Clone, Default)]
pub struct CancelToken(Arc<State>);

#[derive(Default)]
struct State {
    cancelled: AtomicBool,
    #[cfg(feature = "testing")]
    remaining_checks: Option<AtomicUsize>,
}

impl CancelToken {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn cancel(&self) {
        self.0.cancelled.store(true, Ordering::Relaxed);
    }

    pub fn is_cancelled(&self) -> bool {
        #[cfg(feature = "testing")]
        if let Some(remaining) = &self.0.remaining_checks {
            // Exercise in-operation checkpoints without a racing timer or backend hook.
            if remaining.try_update(Ordering::Relaxed, Ordering::Relaxed, |n| n.checked_sub(1))
                == Ok(1)
            {
                self.cancel();
            }
        }
        self.0.cancelled.load(Ordering::Relaxed)
    }

    #[cfg(feature = "testing")]
    pub(crate) fn at_check(n: usize) -> Self {
        assert!(n > 0, "the first cancellation check is numbered one");
        Self(Arc::new(State {
            cancelled: AtomicBool::new(false),
            remaining_checks: Some(AtomicUsize::new(n)),
        }))
    }
}
