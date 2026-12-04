//! Pure Rust GTD domain module inside `fovea-core` (zero UI dependencies).
//!
//! Hosts core entities (`folders`, `projects`, `tasks`, `tags`, `task_tags`,
//! `perspectives`, `settings`), strict UTC vs. floating local time semantics,
//! and orthogonal task state / attribute inheritance types.

pub mod models;
pub mod repeat;
pub mod sort_key;
pub mod state;
pub mod time;

use serde::{Deserialize, Serialize};

pub use models::{
    DEFAULT_FORECAST_HORIZON_DAYS, DueNotification, DueNotificationKind, Folder, ForecastDayBucket,
    ForecastEntryKind, ForecastItem, ForecastView, OrderMode, Perspective, Project,
    ProjectSearchHit, ProjectStatus, ProjectSummary, ProjectType, ReviewProjectItem, Setting,
    SortOrder, Tag, TagStatus, TagSummary, Task, TaskDetail, TaskItemView, TaskLifecycleStatus,
    TaskStatusChangeResult, TaskTag, WorkspaceCounts, WorkspaceSearchResults,
};
pub use repeat::{NextRepeatSchedule, RepeatAnchor, RepeatRule, RepeatUnit, RepeatWeekday};
pub use sort_key::{
    INITIAL_SORT_KEY, generate_n_sort_keys_between, is_valid_sort_key, sort_key_between,
};
pub use state::{
    BlockReason, ComputedTaskState, ContainerEvalOutput, DEFAULT_DUE_SOON_DAYS,
    EffectiveTaskAttributes, EvaluatedTaskNode, InheritableAttributes, InheritanceSource,
    ProjectEvalContext, TaskAvailability, TaskEvalInput, TaskUrgency, TaskViewFilter,
    compute_project_urgency, compute_task_urgency, evaluate_container_tasks,
};
pub use time::{
    FloatingLocalDateTime, LocalDateTimeSpec, ScheduleKind, ScheduleQuickOffset, UtcTimestamp,
    apply_quick_offset, normalize_defer_at, normalize_due_at, normalize_schedule_time,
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
