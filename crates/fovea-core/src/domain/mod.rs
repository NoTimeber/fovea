//! Pure Rust GTD domain module inside `fovea-core` (zero UI dependencies).
//!
//! Hosts core entities (`folders`, `projects`, `tasks`, `tags`, `task_tags`,
//! `perspectives`, `settings`), strict UTC vs. floating local time semantics,
//! and orthogonal task state / attribute inheritance types.

pub mod models;
pub mod state;
pub mod time;

use serde::{Deserialize, Serialize};

pub use models::{
    Folder, OrderMode, Perspective, Project, ProjectStatus, ProjectType, Setting, SortOrder, Tag,
    TagStatus, Task, TaskTag, WorkspaceCounts,
};
pub use state::{
    ComputedTaskState, EffectiveTaskAttributes, InheritableAttributes, TaskAvailability,
    TaskUrgency,
};
pub use time::{
    normalize_defer_at, normalize_due_at, normalize_schedule_time, FloatingLocalDateTime,
    LocalDateTimeSpec, ScheduleKind, UtcTimestamp,
};

/// Health snapshot reported by the pure Rust core crate.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CoreHealth {
    /// Crate name (`fovea-core`).
    pub core_name: String,
    /// Semantic version of `fovea-core`.
    pub core_version: String,
    /// Current runtime status (`"ok"` when healthy).
    pub status: String,
}
