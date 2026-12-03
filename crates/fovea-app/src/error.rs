//! Unified error types for the `fovea-app` desktop UI layer.

use std::path::PathBuf;

use thiserror::Error;

/// Errors that can occur while initializing or running the Fovea desktop application.
#[derive(Debug, Error)]
pub enum AppError {
    /// Failed to locate a writable platform data directory for the local SQLite database.
    #[error("无法解析本地应用数据目录：{0}")]
    DataDirUnavailable(String),

    /// Local database path is invalid (for example, occupied by a directory or non-regular file).
    #[error("本地数据库路径无效（{}）：{reason}", path.display())]
    InvalidDatabasePath {
        /// Offending database path.
        path: PathBuf,
        /// Human-readable reason explaining why the path cannot be used.
        reason: String,
    },

    /// Filesystem I/O failure while probing or atomically publishing database files.
    #[error("本地数据库文件系统错误（{}）：{source}", path.display())]
    DatabaseIo {
        /// Path associated with the failed filesystem operation.
        path: PathBuf,
        /// Underlying operating system I/O error.
        #[source]
        source: std::io::Error,
    },

    /// Underlying domain or SQLite storage error from `fovea-core`.
    #[error("核心存储错误：{0}")]
    Core(#[from] fovea_core::CoreError),

    /// Window creation, event loop, or renderer initialization error from `cpui`.
    #[error("界面引擎错误：{0}")]
    Ui(#[from] cpui::Error),
}

/// Convenience result alias for `fovea-app` entry points and helpers.
pub type AppResult<T> = Result<T, AppError>;
