//! 状态码与错误（api-v0.md §1.6、§12）

use std::fmt;

#[derive(
    Debug, Clone, Copy, PartialEq, Eq, uniffi::Record, serde::Serialize, serde::Deserialize,
)]
pub struct Status {
    pub code: u32,
    pub retryable: bool,
}

impl Status {
    pub(crate) fn new(code: u32) -> Self {
        Self {
            code,
            retryable: mk_ports::status::retryable(code),
        }
    }

    pub(crate) fn is_failure(self) -> bool {
        matches!(self.code / 10000, 4 | 5)
    }
}

/// 所有方法抛出的错误；只有一个变体是有意的（§1.6）。
#[derive(Debug, uniffi::Error)]
pub enum CoreError {
    Failure { status: Status },
}

impl fmt::Display for CoreError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let Self::Failure { status } = self;
        write!(f, "E{}", status.code)
    }
}

impl std::error::Error for CoreError {}

pub type CoreResult<T> = Result<T, CoreError>;

pub(crate) fn fail(code: u32) -> CoreError {
    CoreError::Failure {
        status: Status::new(code),
    }
}
