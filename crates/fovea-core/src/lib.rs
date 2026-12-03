//! Pure Rust domain and data core for Fovea.
//!
//! As the foundational crate in Fovea's pure Rust 3-crate architecture
//! (`fovea` -> `fovea-app` -> `fovea-core`), `fovea-core` has zero UI dependencies
//! so that all GTD rules and SQLite WAL storage logic can be tested independently
//! with `cargo test` and reused across desktop and future mobile shells.

pub mod domain;
pub mod error;
pub mod storage;

pub use domain::{
    ComputedTaskState, CoreHealth, DEFAULT_DUE_SOON_DAYS, EffectiveTaskAttributes,
    FloatingLocalDateTime, Folder, INITIAL_SORT_KEY, InheritableAttributes, InheritanceSource,
    LocalDateTimeSpec, OrderMode, Perspective, Project, ProjectStatus, ProjectSummary, ProjectType,
    ScheduleKind, ScheduleQuickOffset, Setting, SortOrder, Tag, TagStatus, TagSummary, Task,
    TaskAvailability, TaskItemView, TaskLifecycleStatus, TaskTag, TaskUrgency, UtcTimestamp,
    WorkspaceCounts, apply_quick_offset, compute_project_urgency, compute_task_urgency,
    generate_n_sort_keys_between, is_valid_sort_key, normalize_defer_at, normalize_due_at,
    normalize_schedule_time, sort_key_between,
};
pub use error::{CoreError, CoreResult};
pub use storage::{
    CreateFolderInput, CreateProjectInput, CreateTagInput, CreateTaskInput,
    DEFAULT_REVIEW_INTERVAL_DAYS, Database, EntityId, InsertPosition, MAX_HIERARCHY_DEPTH,
    SCHEMA_VERSION, SETTING_DUE_SOON_DAYS, Storage, UpdateFolderInput, UpdateProjectInput,
    UpdateTagInput, UpdateTaskInput,
};

/// Crate name exposed for health checks and diagnostics.
pub const CORE_NAME: &str = env!("CARGO_PKG_NAME");

/// Crate version exposed for health checks and diagnostics.
pub const CORE_VERSION: &str = env!("CARGO_PKG_VERSION");

/// Returns the current health status of `fovea-core`.
pub fn health() -> CoreHealth {
    CoreHealth {
        core_name: CORE_NAME.to_string(),
        core_version: CORE_VERSION.to_string(),
        status: "ok".to_string(),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn health_reports_ok_and_crate_version() {
        let report = health();
        assert_eq!(report.core_name, "fovea-core");
        assert_eq!(report.core_version, env!("CARGO_PKG_VERSION"));
        assert_eq!(report.status, "ok");
    }

    #[test]
    fn health_serializes_with_camel_case_fields() {
        let report = health();
        let json = serde_json::to_value(&report).expect("CoreHealth should serialize to JSON");
        assert_eq!(json["coreName"], "fovea-core");
        assert_eq!(json["coreVersion"], env!("CARGO_PKG_VERSION"));
        assert_eq!(json["status"], "ok");
    }
}
