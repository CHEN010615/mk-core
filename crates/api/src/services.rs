//! 九组服务与流对象（api-v0.md §2～§11）的 Fake 实现

use std::collections::HashSet;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Arc;
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::mpsc::{unbounded_channel, UnboundedReceiver};
use tokio::sync::Mutex as AsyncMutex;

use crate::adapters::{AdapterError, FileSource, FolderSource};
use crate::error::{fail, CoreError, CoreResult, ErrorCode, ErrorInfo};
use crate::state::*;
use crate::types::*;
use crate::validation::{BaseUrl, Limit, ModelInput, Name, ValidPage};

fn info_of(e: AdapterError) -> ErrorInfo {
    match CoreError::from(e) {
        CoreError::Failure { info } => info,
    }
}

/// 适配器是阻塞调用，放到 core 自己的阻塞线程池里（§13.2 第 1 条）
async fn blocking<T: Send + 'static>(f: impl FnOnce() -> T + Send + 'static) -> T {
    runtime()
        .spawn_blocking(f)
        .await
        .expect("阻塞适配器任务不应 panic")
}

fn page_of<T>(all: Vec<T>, page: ValidPage) -> (Vec<T>, Option<String>) {
    let start = page.start.0;
    let end = start.saturating_add(page.limit.0).min(all.len());
    let next = (end < all.len()).then(|| end.to_string());
    (
        all.into_iter().skip(start).take(page.limit.0).collect(),
        next,
    )
}

// UniFFI 将 Rust 模块路径写入校验和；按服务拆文件时保留 services 路径。
include!("services/core.rs");
include!("services/streams.rs");
include!("services/documents.rs");
include!("services/groups.rs");
include!("services/libraries.rs");
include!("services/search.rs");
include!("services/chats.rs");
include!("services/history.rs");
include!("services/embedding_models.rs");
include!("services/jobs.rs");
include!("services/providers.rs");
