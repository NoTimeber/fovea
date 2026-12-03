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

    /// Persistence or serialization error from the local storage layer.
    #[error("storage error: {0}")]
    Storage(String),

    /// JSON serialization or deserialization failure.
    #[error("serialization error: {0}")]
    Serialization(#[from] serde_json::Error),
}

/// Convenience result alias for `fovea-core` APIs.
pub type CoreResult<T> = Result<T, CoreError>;
