//! `errors` 场景的固定输入，仅模拟失败结果，不访问外部服务。

use mk_ports::status;

use crate::Status;

pub(super) fn pdf(file_name: &str) -> Option<Status> {
    let code = match file_name {
        "fake-encrypted.pdf" => status::PDF_ENCRYPTED,
        "fake-corrupted.pdf" => status::PDF_CORRUPTED,
        "fake-no-text.pdf" => status::PDF_NO_TEXT,
        "fake-internal.pdf" => status::INTERNAL,
        "fake-storage-full.pdf" => status::STORAGE_FULL,
        _ => return None,
    };
    Some(Status::new(code))
}

pub(super) fn connection(model_name: &str) -> Option<Status> {
    let code = match model_name {
        "fake-api-key-invalid" => status::API_KEY_INVALID,
        "fake-rate-limited" => status::RATE_LIMITED,
        "fake-model-not-found" => status::PROVIDER_MODEL_NOT_FOUND,
        "fake-content-rejected" => status::CONTENT_REJECTED,
        "fake-provider-unavailable" => status::PROVIDER_UNAVAILABLE,
        "fake-provider-error" => status::PROVIDER_ERROR,
        "fake-network-unavailable" => status::NETWORK_UNAVAILABLE,
        "fake-network-timeout" => status::NETWORK_TIMEOUT,
        "fake-network-interrupted" => status::NETWORK_INTERRUPTED,
        "fake-tls-error" => status::TLS_ERROR,
        _ => return None,
    };
    Some(Status::new(code))
}

pub(super) fn answer(question: &str) -> Option<Status> {
    if question == "fake-context-too-small" {
        return Some(Status::new(status::CONTEXT_TOO_SMALL));
    }
    connection(question)
}

pub(super) fn download(document_name: &str) -> Option<u32> {
    match document_name {
        "fake-model-download-failed" => Some(status::MODEL_DOWNLOAD_FAILED),
        "fake-model-checksum-mismatch" => Some(status::MODEL_CHECKSUM_MISMATCH),
        _ => None,
    }
}

pub(super) fn embedding(document_name: &str) -> Option<u32> {
    match document_name {
        "fake-model-not-downloaded" => Some(status::MODEL_NOT_DOWNLOADED),
        "fake-embedding-failed" => Some(status::EMBEDDING_FAILED),
        "fake-out-of-memory" => Some(status::OUT_OF_MEMORY),
        _ => None,
    }
}
