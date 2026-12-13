use crate::{DataChange, JobEvent};
use std::collections::BTreeMap;
use std::sync::{
    atomic::{AtomicBool, Ordering},
    Arc, Mutex,
};
use tokio::sync::{mpsc, Mutex as AsyncMutex};

pub(crate) struct Watchers<T>(Arc<Mutex<Subscriptions<T>>>);

struct Subscriptions<T> {
    next_id: u64,
    receivers: BTreeMap<u64, mpsc::UnboundedSender<T>>,
}

impl<T> Default for Watchers<T> {
    fn default() -> Self {
        Self(Arc::new(Mutex::new(Subscriptions {
            next_id: 0,
            receivers: BTreeMap::new(),
        })))
    }
}

impl<T: Clone> Watchers<T> {
    pub(crate) fn send(&self, value: T) {
        self.0
            .lock()
            .expect("watchers mutex")
            .receivers
            .retain(|_, sender| sender.send(value.clone()).is_ok());
    }
    pub(crate) fn close(&self) {
        self.0.lock().expect("watchers mutex").receivers.clear();
    }
    pub(crate) fn subscribe(
        &self,
        initial: impl IntoIterator<Item = T>,
        terminal: bool,
    ) -> Subscription<T> {
        let (tx, rx) = mpsc::unbounded_channel();
        for value in initial {
            tx.send(value).expect("new receiver is alive");
        }
        let mut inner = self.0.lock().expect("watchers mutex");
        let id = inner.next_id;
        inner.next_id += 1;
        if !terminal {
            inner.receivers.insert(id, tx);
        }
        Subscription {
            watchers: Self(self.0.clone()),
            id,
            receiver: AsyncMutex::new(rx),
        }
    }
}

pub(crate) struct Subscription<T> {
    watchers: Watchers<T>,
    id: u64,
    receiver: AsyncMutex<mpsc::UnboundedReceiver<T>>,
}

impl<T> Subscription<T> {
    fn detach(&self) {
        self.watchers
            .0
            .lock()
            .expect("watchers mutex")
            .receivers
            .remove(&self.id);
    }
    pub(crate) async fn next(&self) -> Option<T> {
        self.receiver.lock().await.recv().await
    }
}

impl<T> Drop for Subscription<T> {
    fn drop(&mut self) {
        self.detach();
    }
}

pub struct JobStream(pub(crate) Subscription<JobEvent>);

impl JobStream {
    pub async fn next(&self) -> Option<JobEvent> {
        self.0.next().await
    }
    pub fn cancel(&self) {
        self.0.detach();
    }
}

pub struct ChangeStream {
    subscription: Subscription<DataChange>,
    cancelled: AtomicBool,
}

impl ChangeStream {
    pub(crate) fn new(watchers: &Watchers<DataChange>) -> Self {
        Self {
            subscription: watchers.subscribe([], false),
            cancelled: AtomicBool::new(false),
        }
    }
    pub async fn next(&self) -> Option<DataChange> {
        if self.cancelled.load(Ordering::Acquire) {
            return None;
        }
        let next = self.subscription.next().await;
        if self.cancelled.load(Ordering::Acquire) {
            None
        } else {
            next
        }
    }
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::Release);
        self.subscription.detach();
    }
}
