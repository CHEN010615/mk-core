//! 平台适配器（api-v0.md §13），由 App 实现

use std::sync::Arc;

use crate::error::{fail, CoreError, ErrorCode};

#[derive(Debug, thiserror::Error, uniffi::Error)]
pub enum AdapterError {
    #[error("not found")]
    NotFound,
    #[error("permission denied")]
    PermissionDenied,
    /// 云端文件未下载到本机
    #[error("not downloaded")]
    NotDownloaded,
    /// 暂时不可用（例如安全存储未解锁）
    #[error("unavailable")]
    Unavailable,
    #[error("io: {message}")]
    Io { message: String },
    #[error("unexpected: {message}")]
    Unexpected { message: String },
}

// App 抛出未声明的错误时转成 Unexpected，不会导致崩溃
impl From<uniffi::UnexpectedUniFFICallbackError> for AdapterError {
    fn from(e: uniffi::UnexpectedUniFFICallbackError) -> Self {
        AdapterError::Unexpected { message: e.reason }
    }
}

impl From<AdapterError> for CoreError {
    fn from(e: AdapterError) -> Self {
        let code = match &e {
            AdapterError::NotFound | AdapterError::Io { .. } => ErrorCode::FileUnreadable,
            AdapterError::PermissionDenied => ErrorCode::FilePermissionDenied,
            AdapterError::NotDownloaded => ErrorCode::FileNotDownloaded,
            AdapterError::Unavailable => ErrorCode::SecretUnavailable,
            AdapterError::Unexpected { .. } => ErrorCode::Internal,
        };
        fail(code, "平台适配器调用失败")
    }
}

#[derive(Debug, Clone, uniffi::Record)]
pub struct FolderEntry {
    pub relative_path: String,
    pub size: Option<i64>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, uniffi::Enum)]
pub enum BackgroundWork {
    Import,
    Embed,
}

#[uniffi::export(with_foreign)]
pub trait FileSource: Send + Sync {
    /// 文件名，含扩展名
    fn name(&self) -> String;
    /// 拿不到时为空
    fn size(&self) -> Option<i64>;
    /// 顺序读取；返回空数组表示读完
    fn read(&self, max_len: i32) -> Result<Vec<u8>, AdapterError>;
    /// 供 App 被终止后重新打开；做不到时为空
    fn persistent_token(&self) -> Option<String>;
    fn close(&self);
}

#[uniffi::export(with_foreign)]
pub trait FolderSource: Send + Sync {
    fn name(&self) -> String;
    fn list_entries(&self) -> Result<Vec<FolderEntry>, AdapterError>;
    fn open_file(&self, relative_path: String) -> Result<Arc<dyn FileSource>, AdapterError>;
    fn persistent_token(&self) -> Option<String>;
    fn close(&self);
}

#[uniffi::export(with_foreign)]
pub trait SourceResolver: Send + Sync {
    fn resolve_file(&self, token: String) -> Result<Arc<dyn FileSource>, AdapterError>;
    fn resolve_folder(&self, token: String) -> Result<Arc<dyn FolderSource>, AdapterError>;
    /// core 不再需要这个令牌，App 释放持久权限
    fn release(&self, token: String);
}

#[uniffi::export(with_foreign)]
pub trait SecretStore: Send + Sync {
    fn get(&self, key: String) -> Result<Option<String>, AdapterError>;
    fn set(&self, key: String, value: String) -> Result<(), AdapterError>;
    fn delete(&self, key: String) -> Result<(), AdapterError>;
    /// 只列出 core 写入的键，用于清理孤立条目
    fn list_keys(&self) -> Result<Vec<String>, AdapterError>;
}

#[uniffi::export(with_foreign)]
pub trait BackgroundScheduler: Send + Sync {
    fn request_run(&self, work: BackgroundWork) -> Result<(), AdapterError>;
    fn cancel(&self, work: BackgroundWork) -> Result<(), AdapterError>;
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn adapter_error_detail_does_not_expose_external_messages() {
        for error in [
            AdapterError::Io {
                message: "sensitive-api-key".into(),
            },
            AdapterError::Unexpected {
                message: "sensitive-api-key".into(),
            },
        ] {
            let CoreError::Failure { info } = CoreError::from(error);
            assert!(!info.detail.contains("sensitive-api-key"));
        }
    }
}
