//! Numeric execution statuses defined in MineKnowledge docs/status-codes.md.

pub const NOT_STARTED: u32 = 10000;
pub const QUEUED: u32 = 10100;
pub const RUNNING: u32 = 10200;
pub const PAUSED_BACKGROUND: u32 = 10300;
pub const PAUSED_PREEMPTED: u32 = 10301;

pub const OK: u32 = 20000;
pub const EMPTY: u32 = 20400;
pub const PARTIALLY_FAILED: u32 = 20600;
pub const ALREADY_EXISTS: u32 = 20800;

pub const INVALID_ARGUMENT: u32 = 40000;
pub const LIBRARY_EMPTY: u32 = 40001;
pub const CONTEXT_TOO_SMALL: u32 = 40002;
pub const API_KEY_INVALID: u32 = 40100;
pub const API_KEY_MISSING: u32 = 40101;
pub const NOT_ALLOWED: u32 = 40300;
pub const FILE_PERMISSION_DENIED: u32 = 40301;
pub const PRIVACY_NOTICE_REQUIRED: u32 = 40302;
pub const CHAT_READ_ONLY: u32 = 40303;
pub const NOT_FOUND: u32 = 40400;
pub const PROVIDER_MODEL_NOT_FOUND: u32 = 40401;
pub const MODEL_NOT_CONFIGURED: u32 = 40402;
pub const MODEL_NOT_DOWNLOADED: u32 = 40403;
pub const NAME_CONFLICT: u32 = 40900;
pub const JOB_CONFLICT: u32 = 40901;
pub const CHAT_BUSY: u32 = 40902;
pub const SOURCE_GONE: u32 = 41000;
pub const NOT_PDF: u32 = 41500;
pub const PDF_CORRUPTED: u32 = 42200;
pub const PDF_ENCRYPTED: u32 = 42201;
pub const PDF_NO_TEXT: u32 = 42202;
pub const STORAGE_LOCKED: u32 = 42300;
pub const JOB_NOT_FINISHED: u32 = 42500;
pub const RATE_LIMITED: u32 = 42900;
pub const CONTENT_REJECTED: u32 = 45100;
pub const CANCELLED: u32 = 49900;
pub const NOT_PROCESSED: u32 = 49901;

pub const INTERNAL: u32 = 50000;
pub const FILE_UNREADABLE: u32 = 50001;
pub const EMBEDDING_FAILED: u32 = 50002;
pub const STORAGE_CORRUPTED: u32 = 50003;
pub const MODEL_CHECKSUM_MISMATCH: u32 = 50004;
pub const PROVIDER_ERROR: u32 = 50200;
pub const MODEL_DOWNLOAD_FAILED: u32 = 50201;
pub const PROVIDER_UNAVAILABLE: u32 = 50300;
pub const NETWORK_UNAVAILABLE: u32 = 50301;
pub const SECRET_UNAVAILABLE: u32 = 50302;
pub const FILE_NOT_DOWNLOADED: u32 = 50303;
pub const NETWORK_TIMEOUT: u32 = 50400;
pub const NETWORK_INTERRUPTED: u32 = 50401;
pub const STORAGE_FULL: u32 = 50700;
pub const OUT_OF_MEMORY: u32 = 50701;
pub const TLS_ERROR: u32 = 52600;

/// Whether retrying the operation as-is can succeed for this status code.
pub fn retryable(code: u32) -> bool {
    matches!(
        code,
        MODEL_NOT_DOWNLOADED
            | CHAT_BUSY
            | JOB_NOT_FINISHED
            | RATE_LIMITED
            | FILE_UNREADABLE
            | EMBEDDING_FAILED
            | MODEL_CHECKSUM_MISMATCH
            | MODEL_DOWNLOAD_FAILED
            | PROVIDER_UNAVAILABLE
            | NETWORK_UNAVAILABLE
            | SECRET_UNAVAILABLE
            | FILE_NOT_DOWNLOADED
            | NETWORK_TIMEOUT
            | NETWORK_INTERRUPTED
            | STORAGE_FULL
            | OUT_OF_MEMORY
    )
}
