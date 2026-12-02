use std::io;

pub type Result<T> = std::result::Result<T, PortError>;

/// Phase that raised an embedding error. Both phases map to api-v0 EmbeddingFailed.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum EmbeddingFailure {
    #[error("model load")]
    Load,
    #[error("inference")]
    Inference,
}

/// Errors safe to classify at the API boundary. Do not attach inputs or provider messages.
///
/// | Variant | api-v0 §12 code |
/// | --- | --- |
/// | Cancelled | Cancelled |
/// | Io | FileUnreadable |
/// | InvalidArgument | InvalidArgument |
/// | StorageFull | StorageFull |
/// | StorageCorrupted | StorageCorrupted |
/// | PdfEncrypted | PdfEncrypted |
/// | PdfCorrupted | PdfCorrupted |
/// | ModelNotDownloaded | ModelNotDownloaded |
/// | ModelDownloadFailed | ModelDownloadFailed |
/// | ModelChecksumMismatch | ModelChecksumMismatch |
/// | EmbeddingFailed | EmbeddingFailed |
/// | OutOfMemory | OutOfMemory |
/// | ContextTooSmall | ContextTooSmall |
/// | ApiKeyInvalid | ApiKeyInvalid |
/// | RateLimited | RateLimited |
/// | ProviderModelNotFound | ProviderModelNotFound |
/// | ContentRejected | ContentRejected |
/// | ProviderUnavailable | ProviderUnavailable |
/// | ProviderError | ProviderError |
/// | NetworkUnavailable | NetworkUnavailable |
/// | NetworkTimeout | NetworkTimeout |
/// | NetworkInterrupted | NetworkInterrupted |
/// | TlsError | TlsError |
/// | Internal | Internal |
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum PortError {
    #[error("cancelled")]
    Cancelled,
    #[error("I/O failed: {0}")]
    Io(io::ErrorKind),
    #[error("invalid argument")]
    InvalidArgument,
    #[error("storage full")]
    StorageFull,
    #[error("storage corrupted")]
    StorageCorrupted,
    #[error("PDF encrypted")]
    PdfEncrypted,
    #[error("PDF corrupted")]
    PdfCorrupted,
    #[error("model not downloaded")]
    ModelNotDownloaded,
    #[error("model download failed")]
    ModelDownloadFailed,
    #[error("model checksum mismatch")]
    ModelChecksumMismatch,
    #[error("embedding failed during {0}")]
    EmbeddingFailed(EmbeddingFailure),
    #[error("out of memory")]
    OutOfMemory,
    #[error("model context too small")]
    ContextTooSmall,
    #[error("API key invalid")]
    ApiKeyInvalid,
    #[error("rate limited")]
    RateLimited,
    #[error("provider model not found")]
    ProviderModelNotFound,
    #[error("content rejected")]
    ContentRejected,
    #[error("provider unavailable")]
    ProviderUnavailable,
    #[error("provider error")]
    ProviderError,
    #[error("network unavailable")]
    NetworkUnavailable,
    #[error("network timeout")]
    NetworkTimeout,
    #[error("network interrupted")]
    NetworkInterrupted,
    #[error("TLS error")]
    TlsError,
    #[error("internal error")]
    Internal,
}
