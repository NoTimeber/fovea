//! Tauri 2 desktop shell and command bridge for Fovea (Layer 2).
//!
//! Acts as a thin bridge between the Vue 3 frontend and the pure Rust
//! `fovea-core` crate, managing SQLite initialization, single-instance locking,
//! and the close-window-destroy-WebView / resident-tray lifecycle.

mod commands;
mod state;
#[cfg(desktop)]
mod tray;
mod window;

use fovea_core::storage::Storage;
use tauri::Manager;

use crate::state::{AppState, ExitFlag};

pub use commands::{AppHealth, WorkspaceCountsResponse};

#[cfg_attr(mobile, tauri::mobile_entry_point)]
pub fn run() {
    let builder = tauri::Builder::default();

    // Register single-instance lock first so secondary launches immediately
    // wake/recreate the existing process's main window without touching SQLite.
    #[cfg(desktop)]
    let builder = builder.plugin(tauri_plugin_single_instance::init(|app, _args, _cwd| {
        window::spawn_show_or_recreate_main_window(app);
    }));

    let app = builder
        .setup(|app| {
            let app_data_dir = app.path().app_data_dir()?;
            let db_path = app_data_dir.join("fovea.db");
            let storage = Storage::open(&db_path)?;

            app.manage(AppState::new(storage));
            app.manage(ExitFlag::new());

            #[cfg(desktop)]
            tray::setup_tray(app.handle())?;

            Ok(())
        })
        .invoke_handler(tauri::generate_handler![
            commands::app_health,
            commands::get_workspace_counts,
        ])
        .build(tauri::generate_context!())
        .expect("error while building Fovea desktop application");

    // Closing the main window naturally destroys its WebView2 instance to free
    // memory; ExitRequested with `code: None` is intercepted on desktop unless
    // the user explicitly requested quit via the tray menu (`ExitFlag`),
    // keeping only the pure Rust process alive.
    app.run(|app_handle, event| {
        #[cfg(desktop)]
        if let tauri::RunEvent::ExitRequested { code, api, .. } = event {
            let should_exit = app_handle
                .try_state::<ExitFlag>()
                .map(|flag| flag.is_exit_requested())
                .unwrap_or(false);
            if should_prevent_exit(code, should_exit) {
                api.prevent_exit();
            }
        }
        #[cfg(not(desktop))]
        let _ = (app_handle, event);
    });
}

#[cfg(any(desktop, test))]
fn should_prevent_exit(code: Option<i32>, exit_requested: bool) -> bool {
    code.is_none() && !exit_requested
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn exit_flag_defaults_false_and_flips_on_request() {
        let flag = ExitFlag::new();
        assert!(!flag.is_exit_requested());
        flag.request_exit();
        assert!(flag.is_exit_requested());
    }

    #[test]
    fn exit_requested_guard_only_prevents_exit_without_code_or_flag() {
        assert!(should_prevent_exit(None, false));
        assert!(!should_prevent_exit(None, true));
        assert!(!should_prevent_exit(Some(0), false));
        assert!(!should_prevent_exit(Some(1), true));
    }

    #[test]
    fn workspace_counts_response_maps_and_serializes_expected_camel_case_fields() {
        let core_counts = fovea_core::WorkspaceCounts {
            inbox_tasks: 3,
            active_projects: 2,
            active_tags: 4,
            flagged_tasks: 1,
            schema_version: fovea_core::SCHEMA_VERSION,
        };
        let dto = WorkspaceCountsResponse::from(core_counts);
        let json = serde_json::to_value(&dto).expect("WorkspaceCountsResponse should serialize");

        assert_eq!(json["inboxCount"], 3);
        assert_eq!(json["projectsCount"], 2);
        assert_eq!(json["tagsCount"], 4);
        assert_eq!(json["flaggedCount"], 1);
        assert_eq!(json["schemaVersion"], fovea_core::SCHEMA_VERSION);
    }

    #[test]
    fn app_health_serializes_database_mode_and_schema_version() {
        let health = AppHealth {
            core_name: "fovea-core".to_string(),
            core_version: "0.1.0".to_string(),
            shell_version: "0.1.0".to_string(),
            status: "ok".to_string(),
            journal_mode: "wal".to_string(),
            schema_version: 1,
            db_ready: true,
        };
        let json = serde_json::to_value(&health).expect("AppHealth should serialize");
        assert_eq!(json["coreName"], "fovea-core");
        assert_eq!(json["journalMode"], "wal");
        assert_eq!(json["schemaVersion"], 1);
        assert_eq!(json["dbReady"], true);
    }
}
