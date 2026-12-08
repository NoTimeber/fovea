//! Pure Rust domain and data core for Fovea.
//!
//! As the foundational crate in Fovea's pure Rust 3-crate architecture
//! (`fovea` -> `fovea-app` -> `fovea-core`), `fovea-core` has zero UI dependencies
//! so that all GTD rules and SQLite WAL storage logic can be tested independently
//! with `cargo test` and reused across desktop and future mobile shells.

pub mod domain;
pub mod error;
pub mod storage;

pub use domain::models::{
    GlobalReminderPrefs, REMINDER_LEAD_1D, REMINDER_LEAD_1H, REMINDER_LEAD_15M,
    ReminderNotification, ReminderTriggerKind, STANDARD_REMINDER_LEAD_MINUTES,
    TaskNotificationConfig, format_reminder_lead_short, format_reminder_lead_zh,
};
pub use domain::repeat::RepeatEndCondition;
pub use domain::time::{DefaultTimes, TimeOfDay, apply_quick_offset_with_default};
pub use domain::{
    BlockReason, ComputedTaskState, ContainerEvalOutput, CoreHealth, DEFAULT_DUE_SOON_DAYS,
    DEFAULT_FORECAST_HORIZON_DAYS, DOABLE_TODAY_TITLE, DateBucket, DateCondition,
    DefaultClockPolicy, DueNotification, DueNotificationCandidate, DueNotificationKind,
    EffectiveTaskAttributes, EstimateCondition, EvaluatedTaskNode, FloatingLocalDateTime, Folder,
    ForecastDayBucket, ForecastEntryKind, ForecastItem, ForecastView, INITIAL_SORT_KEY,
    InheritableAttributes, InheritanceSource, LocalDateTimeSpec, MAX_PERSPECTIVE_RELATIVE_DAYS,
    MAX_PERSPECTIVE_RULE_DEPTH, NextRepeatSchedule, OrderMode, PERSPECTIVE_RULES_VERSION,
    Perspective, PerspectiveContext, PerspectiveGroup, PerspectiveGroupBy, PerspectiveGroupKey,
    PerspectiveResult, PerspectiveRule, PerspectiveSortBy, PerspectiveSpec, Project,
    ProjectCondition, ProjectEvalContext, ProjectSearchHit, ProjectStatus, ProjectSummary,
    ProjectType, RepeatAnchor, RepeatRule, RepeatUnit, RepeatWeekday, ReviewProjectItem,
    ScheduleKind, ScheduleQuickOffset, Setting, SortOrder, StatusCondition, Tag, TagCondition,
    TagStatus, TagSummary, Task, TaskAvailability, TaskDateField, TaskDetail, TaskEvalInput,
    TaskItemView, TaskLifecycleStatus, TaskStatusChangeResult, TaskTag, TaskUrgency,
    TaskViewFilter, ThemePreference, UtcTimestamp, WorkspaceCounts, WorkspaceSearchResults,
    apply_quick_offset, compute_project_urgency, compute_task_urgency, evaluate_container_tasks,
    evaluate_perspective, format_smart_datetime_preview, generate_n_sort_keys_between,
    is_valid_sort_key, matches_pretokenized_search, matches_search_tokens, normalize_defer_at,
    normalize_due_at, normalize_schedule_time, parse_smart_datetime, sort_key_between,
    tokenize_search_query,
};
pub use error::{CoreError, CoreResult};
pub use storage::forecast::{
    ForecastFocusItem, ForecastFocusReason, ForecastQueryOptions, ForecastSnapshot,
    SETTING_FORECAST_SHOW_FLAGGED, SETTING_FORECAST_SHOW_PLANNED, SETTING_FORECAST_TAG_ID,
};
pub use storage::notifications::{
    SETTING_GLOBAL_REMINDER_PREFS, SETTING_NOTIFIED_REMINDER_FINGERPRINTS,
};
pub use storage::{
    ConvertProjectToTaskOutcome, ConvertProjectToTaskUndoSnapshot, ConvertTaskToProjectOutcome,
    ConvertTaskToProjectUndoSnapshot, CreateFolderInput, CreatePerspectiveInput,
    CreateProjectInput, CreateTagInput, CreateTaskInput, DAILY_BACKUP_RETENTION,
    DEFAULT_GLOBAL_QUICK_ENTRY_HOTKEY, DEFAULT_REVIEW_INTERVAL_DAYS, DailyBackupFile,
    DailyBackupReport, Database, DuplicateProjectOptions, DuplicateProjectOutcome,
    DuplicateProjectUndoSnapshot, DuplicateTaskOptions, DuplicateTaskOutcome,
    DuplicateTaskUndoSnapshot, EntityId, ExportDocument, ExportSummary, FolderPlacement,
    FolderRecord, FolderSubtreeSnapshot, ImportRepairStats, ImportReport, ImportTableStats,
    InsertPosition, MAX_GLOBAL_HOTKEY_CHARS, MAX_HIERARCHY_DEPTH, MAX_PERSPECTIVE_KEY_CHARS,
    MAX_REVIEW_INTERVAL_DAYS, MIN_REVIEW_INTERVAL_DAYS, PerspectivePlacement, PerspectiveRecord,
    PerspectiveUndoSnapshot, ProjectPlacement, ProjectRecord, ProjectSubtreeSnapshot,
    SCHEMA_VERSION, SETTING_DEFAULT_REVIEW_INTERVAL_DAYS, SETTING_DUE_SOON_DAYS,
    SETTING_GLOBAL_QUICK_ENTRY_HOTKEY, SETTING_NOTIFIED_DUE_FINGERPRINTS,
    SETTING_SNOOZED_DUE_NOTIFICATIONS, SETTING_THEME_PREFERENCE, SettingRecord, SortOrderSnapshot,
    Storage, TagPlacement, TagRecord, TagSubtreeSnapshot, TaskCompletionUndoOutcome,
    TaskCompletionUndoSnapshot, TaskPlacement, TaskRecord, TaskSubtreeSnapshot, TaskTagRecord,
    TaskUndoSnapshot, UpdateFolderInput, UpdatePerspectiveInput, UpdateProjectInput,
    UpdateTagInput, UpdateTaskInput, daily_backup_file_name, list_daily_backups,
    parse_daily_backup_date,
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
