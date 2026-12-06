use std::io::ErrorKind;

use mk_ports::{EmbeddingFailure, PortError};

const CASES: [(PortError, u32); 26] = [
    (PortError::Cancelled, 49900),
    (PortError::Io(ErrorKind::NotFound), 50001),
    (PortError::Io(ErrorKind::PermissionDenied), 50001),
    (PortError::InvalidArgument, 40000),
    (PortError::StorageFull, 50700),
    (PortError::StorageCorrupted, 50003),
    (PortError::PdfEncrypted, 42201),
    (PortError::PdfCorrupted, 42200),
    (PortError::ModelNotDownloaded, 40403),
    (PortError::ModelDownloadFailed, 50201),
    (PortError::ModelChecksumMismatch, 50004),
    (PortError::EmbeddingFailed(EmbeddingFailure::Load), 50002),
    (
        PortError::EmbeddingFailed(EmbeddingFailure::Inference),
        50002,
    ),
    (PortError::OutOfMemory, 50701),
    (PortError::ContextTooSmall, 40002),
    (PortError::ApiKeyInvalid, 40100),
    (PortError::RateLimited, 42900),
    (PortError::ProviderModelNotFound, 40401),
    (PortError::ContentRejected, 45100),
    (PortError::ProviderUnavailable, 50300),
    (PortError::ProviderError, 50200),
    (PortError::NetworkUnavailable, 50301),
    (PortError::NetworkTimeout, 50400),
    (PortError::NetworkInterrupted, 50401),
    (PortError::TlsError, 52600),
    (PortError::Internal, 50000),
];

#[test]
fn port_errors_display_only_their_status_code() {
    for (error, code) in CASES {
        assert_eq!(error.code(), code, "{error:?}");
        assert_eq!(error.to_string(), format!("E{code}"), "{error:?}");
    }
}

#[test]
fn embedding_phases_display_the_same_status_code() {
    assert_eq!(EmbeddingFailure::Load.to_string(), "E50002");
    assert_eq!(EmbeddingFailure::Inference.to_string(), "E50002");
}
