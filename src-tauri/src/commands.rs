//! Tauri IPC command handlers bridging the Vue 3 UI layer to `fovea-core`.

use serde::Serialize;
use tauri::State;

use crate::state::AppState;

/// Health payload exposed to the frontend via `app_health`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct AppHealth {
    /// Pure Rust core crate name.
    pub core_name: String,
    /// Pure Rust core crate semantic version.
    pub core_version: String,
    /// Tauri desktop shell semantic version.
    pub shell_version: String,
    /// Overall health status reported by `fovea-core`.
    pub status: String,
    /// Active SQLite journal mode (e.g. `"wal"`).
    pub journal_mode: String,
    /// Current SQLite schema version (`PRAGMA user_version`).
    pub schema_version: u32,
    /// Whether the SQLite storage engine is initialized and responsive.
    pub db_ready: bool,
}

/// Workspace sidebar counters exposed to the frontend via `get_workspace_counts`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceCountsResponse {
    pub inbox_count: u64,
    pub projects_count: u64,
    pub tags_count: u64,
    pub flagged_count: u64,
    pub schema_version: u32,
}

impl From<fovea_core::WorkspaceCounts> for WorkspaceCountsResponse {
    fn from(counts: fovea_core::WorkspaceCounts) -> Self {
        Self {
            inbox_count: counts.inbox_tasks,
            projects_count: counts.active_projects,
            tags_count: counts.active_tags,
            flagged_count: counts.flagged_tasks,
            schema_version: counts.schema_version,
        }
    }
}

/// Returns core engine health together with live SQLite WAL mode and schema version.
#[tauri::command]
pub fn app_health(state: State<'_, AppState>) -> Result<AppHealth, String> {
    let core = fovea_core::health();
    let storage = state
        .storage
        .lock()
        .map_err(|_| "storage mutex poisoned".to_string())?;
    let journal_mode = storage
        .journal_mode()
        .map_err(|err| format!("failed to query SQLite journal_mode: {err}"))?;
    let schema_version = storage
        .schema_version()
        .map_err(|err| format!("failed to query SQLite schema_version: {err}"))?;

    Ok(AppHealth {
        core_name: core.core_name,
        core_version: core.core_version,
        shell_version: env!("CARGO_PKG_VERSION").to_string(),
        status: core.status,
        journal_mode,
        schema_version,
        db_ready: true,
    })
}

/// Returns live sidebar navigation counts from SQLite.
#[tauri::command]
pub fn get_workspace_counts(
    state: State<'_, AppState>,
) -> Result<WorkspaceCountsResponse, String> {
    let storage = state
        .storage
        .lock()
        .map_err(|_| "storage mutex poisoned".to_string())?;
    let counts = storage
        .get_workspace_counts()
        .map_err(|err| format!("failed to query workspace counts: {err}"))?;

    Ok(WorkspaceCountsResponse::from(counts))
}
