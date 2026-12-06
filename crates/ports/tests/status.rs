use std::collections::BTreeSet;

use mk_ports::status;

// MineKnowledge docs/status-codes.md §2.
const CASES: [(u32, u32, bool); 52] = [
    (status::NOT_STARTED, 10000, false),
    (status::QUEUED, 10100, false),
    (status::RUNNING, 10200, false),
    (status::PAUSED_BACKGROUND, 10300, false),
    (status::PAUSED_PREEMPTED, 10301, false),
    (status::OK, 20000, false),
    (status::EMPTY, 20400, false),
    (status::PARTIALLY_FAILED, 20600, false),
    (status::ALREADY_EXISTS, 20800, false),
    (status::INVALID_ARGUMENT, 40000, false),
    (status::LIBRARY_EMPTY, 40001, false),
    (status::CONTEXT_TOO_SMALL, 40002, false),
    (status::API_KEY_INVALID, 40100, false),
    (status::API_KEY_MISSING, 40101, false),
    (status::NOT_ALLOWED, 40300, false),
    (status::FILE_PERMISSION_DENIED, 40301, false),
    (status::PRIVACY_NOTICE_REQUIRED, 40302, false),
    (status::CHAT_READ_ONLY, 40303, false),
    (status::NOT_FOUND, 40400, false),
    (status::PROVIDER_MODEL_NOT_FOUND, 40401, false),
    (status::MODEL_NOT_CONFIGURED, 40402, false),
    (status::MODEL_NOT_DOWNLOADED, 40403, true),
    (status::NAME_CONFLICT, 40900, false),
    (status::JOB_CONFLICT, 40901, false),
    (status::CHAT_BUSY, 40902, true),
    (status::SOURCE_GONE, 41000, false),
    (status::NOT_PDF, 41500, false),
    (status::PDF_CORRUPTED, 42200, false),
    (status::PDF_ENCRYPTED, 42201, false),
    (status::PDF_NO_TEXT, 42202, false),
    (status::STORAGE_LOCKED, 42300, false),
    (status::JOB_NOT_FINISHED, 42500, true),
    (status::RATE_LIMITED, 42900, true),
    (status::CONTENT_REJECTED, 45100, false),
    (status::CANCELLED, 49900, false),
    (status::NOT_PROCESSED, 49901, false),
    (status::INTERNAL, 50000, false),
    (status::FILE_UNREADABLE, 50001, true),
    (status::EMBEDDING_FAILED, 50002, true),
    (status::STORAGE_CORRUPTED, 50003, false),
    (status::MODEL_CHECKSUM_MISMATCH, 50004, true),
    (status::PROVIDER_ERROR, 50200, false),
    (status::MODEL_DOWNLOAD_FAILED, 50201, true),
    (status::PROVIDER_UNAVAILABLE, 50300, true),
    (status::NETWORK_UNAVAILABLE, 50301, true),
    (status::SECRET_UNAVAILABLE, 50302, true),
    (status::FILE_NOT_DOWNLOADED, 50303, true),
    (status::NETWORK_TIMEOUT, 50400, true),
    (status::NETWORK_INTERRUPTED, 50401, true),
    (status::STORAGE_FULL, 50700, true),
    (status::OUT_OF_MEMORY, 50701, true),
    (status::TLS_ERROR, 52600, false),
];

#[test]
fn status_codes_and_retryability_match_the_table() {
    let mut seen = BTreeSet::new();
    for (code, expected_code, expected_retryable) in CASES {
        assert_eq!(code, expected_code);
        assert!(seen.insert(code), "duplicate status code {code}");
        assert!(matches!(code / 10_000, 1 | 2 | 4 | 5), "status code {code}");
        assert_eq!(
            status::retryable(code),
            expected_retryable,
            "status code {code}"
        );
    }
}

#[test]
fn unassigned_codes_are_not_retryable() {
    assert!(!status::retryable(50304));
}
