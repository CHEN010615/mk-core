use std::{error::Error, fmt, io};

use crate::status;

pub type Result<T> = std::result::Result<T, PortError>;

/// Phase that raised an embedding error. Both phases use [`status::EMBEDDING_FAILED`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EmbeddingFailure {
    Load,
    Inference,
}

impl fmt::Display for EmbeddingFailure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        fmt::Display::fmt(&PortError::EmbeddingFailed(*self), f)
    }
}

impl Error for EmbeddingFailure {}

/// Errors safe to classify at the API boundary. Do not attach inputs or provider messages.
///
/// | Variant | Status constant |
/// | --- | --- |
/// | Cancelled | [`status::CANCELLED`] |
/// | Io(_) | [`status::FILE_UNREADABLE`] |
/// | InvalidArgument | [`status::INVALID_ARGUMENT`] |
/// | StorageFull | [`status::STORAGE_FULL`] |
/// | StorageCorrupted | [`status::STORAGE_CORRUPTED`] |
/// | PdfEncrypted | [`status::PDF_ENCRYPTED`] |
/// | PdfCorrupted | [`status::PDF_CORRUPTED`] |
/// | ModelNotDownloaded | [`status::MODEL_NOT_DOWNLOADED`] |
/// | ModelDownloadFailed | [`status::MODEL_DOWNLOAD_FAILED`] |
/// | ModelChecksumMismatch | [`status::MODEL_CHECKSUM_MISMATCH`] |
/// | EmbeddingFailed(_) | [`status::EMBEDDING_FAILED`] |
/// | OutOfMemory | [`status::OUT_OF_MEMORY`] |
/// | ContextTooSmall | [`status::CONTEXT_TOO_SMALL`] |
/// | ApiKeyInvalid | [`status::API_KEY_INVALID`] |
/// | RateLimited | [`status::RATE_LIMITED`] |
/// | ProviderModelNotFound | [`status::PROVIDER_MODEL_NOT_FOUND`] |
/// | ContentRejected | [`status::CONTENT_REJECTED`] |
/// | ProviderUnavailable | [`status::PROVIDER_UNAVAILABLE`] |
/// | ProviderError | [`status::PROVIDER_ERROR`] |
/// | NetworkUnavailable | [`status::NETWORK_UNAVAILABLE`] |
/// | NetworkTimeout | [`status::NETWORK_TIMEOUT`] |
/// | NetworkInterrupted | [`status::NETWORK_INTERRUPTED`] |
/// | TlsError | [`status::TLS_ERROR`] |
/// | Internal | [`status::INTERNAL`] |
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PortError {
    Cancelled,
    Io(io::ErrorKind),
    InvalidArgument,
    StorageFull,
    StorageCorrupted,
    PdfEncrypted,
    PdfCorrupted,
    ModelNotDownloaded,
    ModelDownloadFailed,
    ModelChecksumMismatch,
    EmbeddingFailed(EmbeddingFailure),
    OutOfMemory,
    ContextTooSmall,
    ApiKeyInvalid,
    RateLimited,
    ProviderModelNotFound,
    ContentRejected,
    ProviderUnavailable,
    ProviderError,
    NetworkUnavailable,
    NetworkTimeout,
    NetworkInterrupted,
    TlsError,
    Internal,
}

impl PortError {
    pub fn code(&self) -> u32 {
        match self {
            Self::Cancelled => status::CANCELLED,
            Self::Io(_) => status::FILE_UNREADABLE,
            Self::InvalidArgument => status::INVALID_ARGUMENT,
            Self::StorageFull => status::STORAGE_FULL,
            Self::StorageCorrupted => status::STORAGE_CORRUPTED,
            Self::PdfEncrypted => status::PDF_ENCRYPTED,
            Self::PdfCorrupted => status::PDF_CORRUPTED,
            Self::ModelNotDownloaded => status::MODEL_NOT_DOWNLOADED,
            Self::ModelDownloadFailed => status::MODEL_DOWNLOAD_FAILED,
            Self::ModelChecksumMismatch => status::MODEL_CHECKSUM_MISMATCH,
            Self::EmbeddingFailed(_) => status::EMBEDDING_FAILED,
            Self::OutOfMemory => status::OUT_OF_MEMORY,
            Self::ContextTooSmall => status::CONTEXT_TOO_SMALL,
            Self::ApiKeyInvalid => status::API_KEY_INVALID,
            Self::RateLimited => status::RATE_LIMITED,
            Self::ProviderModelNotFound => status::PROVIDER_MODEL_NOT_FOUND,
            Self::ContentRejected => status::CONTENT_REJECTED,
            Self::ProviderUnavailable => status::PROVIDER_UNAVAILABLE,
            Self::ProviderError => status::PROVIDER_ERROR,
            Self::NetworkUnavailable => status::NETWORK_UNAVAILABLE,
            Self::NetworkTimeout => status::NETWORK_TIMEOUT,
            Self::NetworkInterrupted => status::NETWORK_INTERRUPTED,
            Self::TlsError => status::TLS_ERROR,
            Self::Internal => status::INTERNAL,
        }
    }
}

impl fmt::Display for PortError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "E{}", self.code())
    }
}

impl Error for PortError {}
