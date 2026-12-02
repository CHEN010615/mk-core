//! Reusable behavioral tests for every port.
//!
//! A backend supplies the constructor and fixture resources. Suite failures distinguish
//! an unmet assertion from an unexpected port error.

mod byte_pdf;
mod chat;
mod download;
mod embedding;
mod index;

pub use byte_pdf::{byte_source_suite, pdf_suite, PdfCase, PdfInput, PDF_GEOMETRY, PDF_TEXT};
pub use chat::{chat_client_suite, ChatCase, ChatInput};
pub use download::downloader_suite;
pub use embedding::{embedder_factory_suite, embedder_suite};
pub use index::index_store_suite;

use crate::PortError;

#[derive(Debug, PartialEq, Eq, thiserror::Error)]
pub enum SuiteError {
    #[error("contract violation: {0}")]
    Violation(&'static str),
    #[error("test fixture I/O failed: {0}")]
    FixtureIo(std::io::ErrorKind),
    #[error(transparent)]
    Port(#[from] PortError),
}

pub type SuiteResult = std::result::Result<(), SuiteError>;

fn require(condition: bool, behavior: &'static str) -> SuiteResult {
    if condition {
        Ok(())
    } else {
        Err(SuiteError::Violation(behavior))
    }
}
