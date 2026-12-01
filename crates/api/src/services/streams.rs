#[derive(uniffi::Object)]
pub struct ChangeStream {
    rx: AsyncMutex<UnboundedReceiver<DataChange>>,
    cancelled: AtomicBool,
}

#[uniffi::export(async_runtime = "tokio")]
impl ChangeStream {
    pub async fn next(&self) -> Option<DataChange> {
        if self.cancelled.load(Ordering::SeqCst) {
            return None;
        }
        self.rx.lock().await.recv().await
    }
    /// 取消后直接结束，没有结束事件
    pub fn cancel(&self) {
        self.cancelled.store(true, Ordering::SeqCst);
    }
}

#[derive(uniffi::Object)]
pub struct JobStream {
    _sh: Arc<Shared>,
    subscription: Option<JobSubscription>,
    rx: AsyncMutex<UnboundedReceiver<JobEvent>>,
}

#[uniffi::export(async_runtime = "tokio")]
impl JobStream {
    /// 先发一次当前状态和进度；任务结束后发最终状态，然后返回 None
    pub async fn next(&self) -> Option<JobEvent> {
        self.rx.lock().await.recv().await
    }

    /// 只停止观察，不取消任务
    pub fn cancel(&self) {
        if let Some(subscription) = &self.subscription {
            // 断开发送端会唤醒等待者，通道在排空已入队事件后自然结束。
            subscription.detach();
        }
    }
}

#[derive(uniffi::Object)]
pub struct AnswerStream {
    // A held stream can finish after the Core handle is released.
    _sh: Arc<Shared>,
    rx: AsyncMutex<UnboundedReceiver<AnswerEvent>>,
    ctl: Arc<ActiveCtl>,
}

#[uniffi::export(async_runtime = "tokio")]
impl AnswerStream {
    pub async fn next(&self) -> Option<AnswerEvent> {
        self.rx.lock().await.recv().await
    }
    /// 等同于 stop：停止生成；之后 next() 先返回已排队的事件，再返回 Finished（Stopped）
    pub fn cancel(&self) {
        self.ctl.stop.store(true, Ordering::SeqCst);
    }
}
