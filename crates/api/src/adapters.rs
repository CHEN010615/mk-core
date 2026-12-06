//! 平台适配器（api-v0.md §13），由 App 实现

use std::{fmt, sync::Arc};

use crate::error::{CoreError, Status};
use mk_ports::status;

#[derive(Debug, uniffi::Error)]
pub enum AdapterError {
    Failure { code: u32 },
}

impl fmt::Display for AdapterError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self::Failure { code } = self;
        write!(f, "E{code}")
    }
}

impl std::error::Error for AdapterError {}

// 未声明的外语回调错误仅保留稳定状态码。
impl From<uniffi::UnexpectedUniFFICallbackError> for AdapterError {
    fn from(_: uniffi::UnexpectedUniFFICallbackError) -> Self {
        Self::Failure {
            code: status::INTERNAL,
        }
    }
}

impl From<AdapterError> for Status {
    fn from(AdapterError::Failure { code }: AdapterError) -> Self {
        Self::new(match code {
            status::NOT_FOUND => status::FILE_UNREADABLE,
            status::FILE_PERMISSION_DENIED
            | status::FILE_NOT_DOWNLOADED
            | status::SECRET_UNAVAILABLE
            | status::FILE_UNREADABLE => code,
            _ => status::INTERNAL,
        })
    }
}

impl From<AdapterError> for CoreError {
    fn from(error: AdapterError) -> Self {
        Self::Failure {
            status: error.into(),
        }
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
    fn finish(&self);
}

#[uniffi::export(with_foreign)]
pub trait FolderSource: Send + Sync {
    fn name(&self) -> String;
    fn list_entries(&self) -> Result<Vec<FolderEntry>, AdapterError>;
    fn open_file(&self, relative_path: String) -> Result<Arc<dyn FileSource>, AdapterError>;
    fn persistent_token(&self) -> Option<String>;
    fn finish(&self);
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
    fn callback_failure_exposes_only_the_internal_status_code() {
        let unexpected = uniffi::UnexpectedUniFFICallbackError::new("external error text");
        let adapter = AdapterError::from(unexpected);
        assert_eq!(adapter.to_string(), "E50000");
        let error = CoreError::from(adapter);
        assert_eq!(error.to_string(), "E50000");
        let CoreError::Failure { status } = error;
        assert_eq!(
            status,
            Status {
                code: 50000,
                retryable: false
            }
        );
        for code in [status::OK, status::RATE_LIMITED] {
            assert_eq!(Status::from(AdapterError::Failure { code }), status);
        }
    }
}
