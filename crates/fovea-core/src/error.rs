//! Error types for `fovea-core`.
//!
//! Kept completely independent from any UI shell or platform runtime.

use thiserror::Error;

/// Unified error type for Fovea's domain and storage layers.
#[derive(Debug, Error)]
pub enum CoreError {
    /// Validation or invariant violation inside the GTD domain layer.
    #[error("validation error: {0}")]
    Validation(String),

    /// Referenced entity could not be found.
    #[error("entity not found: {0}")]
    NotFound(String),

    /// Storage invariant or migration error.
    #[error("storage error: {0}")]
    Storage(String),

    /// Underlying SQLite error from `rusqlite`.
    #[error("database error: {0}")]
    Database(#[from] rusqlite::Error),

    /// Filesystem I/O error (e.g., creating database or backup directories).
    #[error("io error: {0}")]
    Io(#[from] std::io::Error),

    /// JSON serialization or deserialization failure.
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

/// Convenience result alias for `fovea-core` APIs.
pub type CoreResult<T> = Result<T, CoreError>;
