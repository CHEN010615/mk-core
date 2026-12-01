//! 错误（api-v0.md §1.6、§12）

#[derive(Debug, Clone, PartialEq, Eq, uniffi::Enum, serde::Serialize, serde::Deserialize)]
pub enum ErrorCode {
    Internal,
    Cancelled,
    NotFound,
    InvalidArgument,
    NameConflict,
    NotAllowed,
    StorageFull,
    StorageLocked,
    StorageCorrupted,
    SecretUnavailable,
    FileUnreadable,
    FilePermissionDenied,
    FileNotDownloaded,
    NotPdf,
    PdfEncrypted,
    PdfCorrupted,
    PdfNoText,
    ModelNotDownloaded,
    ModelDownloadFailed,
    ModelChecksumMismatch,
    EmbeddingFailed,
    OutOfMemory,
    JobConflict,
    JobNotFinished,
    LibraryEmpty,
    ChatReadOnly,
    ChatBusy,
    PrivacyNoticeRequired,
    ModelNotConfigured,
    ContextTooSmall,
    ApiKeyMissing,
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
}

impl ErrorCode {
    /// 原样重试是否可能成功（§12 表）
    pub fn retryable(&self) -> bool {
        use ErrorCode::*;
        matches!(
            self,
            StorageFull
                | SecretUnavailable
                | FileUnreadable
                | FileNotDownloaded
                | ModelNotDownloaded
                | ModelDownloadFailed
                | ModelChecksumMismatch
                | EmbeddingFailed
                | OutOfMemory
                | JobNotFinished
                | ChatBusy
                | RateLimited
                | ProviderUnavailable
                | NetworkUnavailable
                | NetworkTimeout
                | NetworkInterrupted
        )
    }
}

#[derive(Debug, Clone, uniffi::Record, serde::Serialize, serde::Deserialize)]
pub struct ErrorInfo {
    pub code: ErrorCode,
    pub retryable: bool,
    /// 只用于日志的脱敏说明，不含 API Key、文档正文、用户问题
    pub detail: String,
}

impl ErrorInfo {
    pub fn new(code: ErrorCode, detail: impl Into<String>) -> Self {
        let retryable = code.retryable();
        Self {
            code,
            retryable,
            detail: detail.into(),
        }
    }
}

/// 所有方法抛出的错误；只有一个变体是有意的（§1.6）
#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum CoreError {
    #[error("{info:?}")]
    Failure { info: ErrorInfo },
}

pub type CoreResult<T> = Result<T, CoreError>;

pub fn fail(code: ErrorCode, detail: impl Into<String>) -> CoreError {
    CoreError::Failure {
        info: ErrorInfo::new(code, detail),
    }
}
