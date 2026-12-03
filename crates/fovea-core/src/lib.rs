//! Pure Rust domain and data core for Fovea.
//!
//! By architectural design, `fovea-core` has zero dependency on Tauri or any frontend
//! runtime so that all GTD rules and storage logic can be tested independently with
//! `cargo test` and reused across future desktop and mobile shells.

pub mod domain;
pub mod error;
pub mod storage;

pub use domain::{
    normalize_defer_at, normalize_due_at, normalize_schedule_time, ComputedTaskState, CoreHealth,
    EffectiveTaskAttributes, FloatingLocalDateTime, Folder, InheritableAttributes,
    LocalDateTimeSpec, OrderMode, Perspective, Project, ProjectStatus, ProjectType, ScheduleKind,
    Setting, SortOrder, Tag, TagStatus, Task, TaskAvailability, TaskTag, TaskUrgency, UtcTimestamp,
    WorkspaceCounts,
};
pub use error::{CoreError, CoreResult};
pub use storage::{Database, Storage, SCHEMA_VERSION};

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
