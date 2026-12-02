//! In-memory implementations for developing and testing domain behavior.

mod byte_pdf;
mod chat;
mod download;
mod embedding;
mod index;

pub use byte_pdf::{FakeByteSource, FakePage, FakePdf, FakePdfExtractor};
pub use chat::FakeChatClient;
pub use download::{FakeDownload, FakeDownloader};
pub use embedding::{FakeEmbedder, FakeEmbedderFactory};
pub use index::FakeIndexStore;

use crate::{CancelToken, PortError, Result};

fn check(cancel: &CancelToken) -> Result<()> {
    if cancel.is_cancelled() {
        return Err(PortError::Cancelled);
    }
    Ok(())
}
