//! `errors` 场景的固定输入，仅模拟失败结果，不访问外部服务。

use crate::{ErrorCode, ErrorInfo};

pub(super) fn pdf(file_name: &str) -> Option<ErrorInfo> {
    let (code, detail) = match file_name {
        "fake-encrypted.pdf" => (ErrorCode::PdfEncrypted, "示例 PDF 已加密"),
        "fake-corrupted.pdf" => (ErrorCode::PdfCorrupted, "示例 PDF 已损坏"),
        "fake-no-text.pdf" => (ErrorCode::PdfNoText, "示例 PDF 没有文字层"),
        _ => return None,
    };
    Some(ErrorInfo::new(code, detail))
}

pub(super) fn connection(model_name: &str) -> Option<ErrorInfo> {
    let code = match model_name {
        "fake-api-key-invalid" => ErrorCode::ApiKeyInvalid,
        "fake-rate-limited" => ErrorCode::RateLimited,
        "fake-model-not-found" => ErrorCode::ProviderModelNotFound,
        "fake-content-rejected" => ErrorCode::ContentRejected,
        "fake-provider-unavailable" => ErrorCode::ProviderUnavailable,
        "fake-provider-error" => ErrorCode::ProviderError,
        "fake-network-unavailable" => ErrorCode::NetworkUnavailable,
        "fake-network-timeout" => ErrorCode::NetworkTimeout,
        "fake-network-interrupted" => ErrorCode::NetworkInterrupted,
        "fake-tls-error" => ErrorCode::TlsError,
        _ => return None,
    };
    Some(ErrorInfo::new(code, "Fake 模拟连接失败"))
}
