use std::path::PathBuf;
use thiserror::Error;

#[derive(Error, Debug)]
pub enum CrateError {
    #[error("Database error: {0}")]
    Database(#[from] rusqlite::Error),

    #[allow(dead_code)]
    #[error("Audio error: {0}")]
    Audio(String),

    #[allow(dead_code)]
    #[error("File not found: {0}")]
    FileNotFound(PathBuf),

    #[allow(dead_code)]
    #[error("Import error: {0}")]
    Import(String),

    #[allow(dead_code)]
    #[error("Export error: {0}")]
    Export(String),

    #[allow(dead_code)]
    #[error("Device error: {0}")]
    Device(String),

    #[error("Invalid operation: {0}")]
    InvalidOperation(String),

    #[error("IO error: {0}")]
    Io(#[from] std::io::Error),

    #[allow(dead_code)]
    #[error("Metadata error: {0}")]
    Metadata(String),

    #[error("Artwork error: {0}")]
    Artwork(String),

    #[allow(dead_code)]
    #[error("Track not found: {0}")]
    TrackNotFound(String),

    #[allow(dead_code)]
    #[error("Analysis error: {0}")]
    Analysis(String),

    #[error("Discovery error: {0}")]
    Discovery(String),

    /// Discogs has no usable credential from us: none was baked into this build, or it rejected
    /// the one we sent. Not fixable by the user retrying, so the UI words it differently.
    #[error("Discogs access error: {0}")]
    DiscogsAuth(String),

    #[error("Backup error: {0}")]
    Backup(String),

    #[error("Key storage error: {0}")]
    KeyStorage(String),

    #[allow(dead_code)]
    #[error("Cloud sync error: {0}")]
    CloudSync(String),

    #[allow(dead_code)]
    #[error("Cloud sync conflict (manifest etag mismatch)")]
    CloudSyncConflict,

    #[allow(dead_code)]
    #[error("Cloud sync blob not found: {0}")]
    CloudSyncBlobNotFound(String),

    #[allow(dead_code)]
    #[error("Cloud sync auth error: {0}")]
    CloudSyncAuth(String),

    /// A non-success HTTP response from the sync backend. `code` is a sanitized server
    /// error token (e.g. "PERMISSION_DENIED"), never the raw body or a URL.
    #[error("Cloud sync HTTP {status} ({context}): {code}")]
    CloudSyncHttp {
        context: String,
        status: u16,
        code: String,
    },

    /// A failure applying a pulled bucket to the local database (parse or SQL error),
    /// attributed to the bucket it happened in.
    #[error("Cloud sync merge error ({bucket}): {message}")]
    CloudSyncMerge { bucket: String, message: String },

    /// The sync backend couldn't be reached at all (DNS, connect or TLS failure). The only
    /// failure that suggests the device is offline.
    #[error("Cloud sync network error: {0}")]
    CloudSyncNetwork(String),

    /// A sync request was cut off or timed out after connecting, e.g. on a pooled connection
    /// that died during sleep. Worth retrying, but not evidence of being offline.
    #[error("Cloud sync connection interrupted: {0}")]
    CloudSyncInterrupted(String),

    #[error("Internal lock error")]
    LockPoisoned,
}

impl CrateError {
    /// Whether this failure may clear on its own and is worth retrying before it's shown:
    /// connectivity failures, rate limits, server errors, and manifest CAS conflicts (the
    /// dirty queue survives an aborted push, so the debounce loop retries it automatically).
    pub fn is_transient(&self) -> bool {
        match self {
            CrateError::CloudSyncNetwork(_) | CrateError::CloudSyncInterrupted(_) => true,
            CrateError::CloudSyncHttp { status, .. } => {
                matches!(*status, 408 | 429) || *status >= 500
            }
            CrateError::CloudSyncConflict => true,
            _ => false,
        }
    }
}

impl serde::Serialize for CrateError {
    fn serialize<S>(&self, serializer: S) -> std::result::Result<S::Ok, S::Error>
    where
        S: serde::Serializer,
    {
        serializer.serialize_str(&self.to_string())
    }
}

pub type Result<T> = std::result::Result<T, CrateError>;
