//! Tauri 2 desktop shell and command bridge for Fovea (Layer 2).
//!
//! Acts as a thin bridge between the Vue 3 frontend and the pure Rust
//! `fovea-core` crate.

use serde::Serialize;

/// Health payload exposed to the frontend through the `app_health` command.
#[derive(Debug, Clone, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppHealth {
    /// Pure Rust core crate name.
    pub core_name: String,
    /// Pure Rust core crate semantic version.
    pub core_version: String,
    /// Tauri shell crate semantic version.
    pub shell_version: String,
    /// Overall health status reported by `fovea-core`.
    pub status: String,
}

/// Minimal health check command bridging the UI layer to `fovea-core`.
#[tauri::command]
fn app_health() -> AppHealth {
    let core = fovea_core::health();
    AppHealth {
        core_name: core.core_name,
        core_version: core.core_version,
        shell_version: env!("CARGO_PKG_VERSION").to_string(),
        status: core.status,
    }
}

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    tauri::Builder::default()
        .invoke_handler(tauri::generate_handler![app_health])
        .run(tauri::generate_context!())
        .expect("error while running Fovea desktop application");
}
