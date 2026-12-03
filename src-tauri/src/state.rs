//! Managed runtime state for the Fovea desktop shell.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::Mutex;

use fovea_core::storage::Storage;

/// Shared handle to the local SQLite WAL storage engine.
pub struct AppState {
    pub storage: Mutex<Storage>,
}

impl AppState {
    pub fn new(storage: Storage) -> Self {
        Self {
            storage: Mutex::new(storage),
        }
    }
}

/// Process exit flag distinguishing explicit user quit (via tray menu) from
/// closing the main window (which destroys the WebView while keeping the pure
/// Rust process resident in the system tray).
pub struct ExitFlag(AtomicBool);

impl ExitFlag {
    pub fn new() -> Self {
        Self(AtomicBool::new(false))
    }

    pub fn request_exit(&self) {
        self.0.store(true, Ordering::SeqCst);
    }

    pub fn is_exit_requested(&self) -> bool {
        self.0.load(Ordering::SeqCst)
    }
}

impl Default for ExitFlag {
    fn default() -> Self {
        Self::new()
    }
}
