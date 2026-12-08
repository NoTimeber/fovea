//! Pure Rust GTD domain module inside `fovea-core` (zero UI dependencies).
//!
//! Hosts core entities (`folders`, `projects`, `tasks`, `tags`, `task_tags`,
//! `perspectives`, `settings`), strict UTC vs. floating local time semantics,
//! and orthogonal task state / attribute inheritance types.

pub mod models;
pub mod outline_text;
pub mod perspective;
pub mod repeat;
pub mod sort_key;
pub mod state;
pub mod time;

use serde::{Deserialize, Serialize};

pub use models::{
    DEFAULT_FORECAST_HORIZON_DAYS, DueNotification, DueNotificationCandidate, DueNotificationKind,
    Folder, ForecastDayBucket, ForecastEntryKind, ForecastItem, ForecastView, OrderMode,
    Perspective, Project, ProjectSearchHit, ProjectStatus, ProjectSummary, ProjectType,
    ReviewProjectItem, Setting, SortOrder, Tag, TagStatus, TagSummary, Task, TaskDetail,
    TaskItemView, TaskLifecycleStatus, TaskStatusChangeResult, TaskTag, ThemePreference,
    WorkspaceCounts, WorkspaceSearchResults,
};
pub use perspective::{
    DOABLE_TODAY_TITLE, DateBucket, DateCondition, EstimateCondition,
    MAX_PERSPECTIVE_RELATIVE_DAYS, MAX_PERSPECTIVE_RULE_DEPTH, PERSPECTIVE_RULES_VERSION,
    PerspectiveContext, PerspectiveGroup, PerspectiveGroupBy, PerspectiveGroupKey,
    PerspectiveResult, PerspectiveRule, PerspectiveSortBy, PerspectiveSpec, ProjectCondition,
    StatusCondition, TagCondition, TaskDateField, evaluate_perspective,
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
    DefaultClockPolicy, FloatingLocalDateTime, LocalDateTimeSpec, ScheduleKind,
    ScheduleQuickOffset, UtcTimestamp, apply_quick_offset, format_smart_datetime_preview,
    normalize_defer_at, normalize_due_at, normalize_schedule_time, parse_smart_datetime,
};

/// Splits a search query into lowercased, whitespace-delimited tokens (Unicode & CJK safe).
pub fn tokenize_search_query(query: &str) -> Vec<String> {
    query.split_whitespace().map(str::to_lowercase).collect()
}

/// Returns `true` when every pre-lowercased token in `tokens` matches at least one string in
/// `fields` (case-insensitive substring match). An empty `tokens` slice returns `true`.
pub fn matches_pretokenized_search(tokens: &[String], fields: &[&str]) -> bool {
    if tokens.is_empty() {
        return true;
    }
    let lowered: Vec<String> = fields
        .iter()
        .filter(|f| !f.is_empty())
        .map(|f| f.to_lowercase())
        .collect();
    tokens
        .iter()
        .all(|tok| lowered.iter().any(|field| field.contains(tok)))
}

/// Unicode/CJK-friendly case-insensitive multi-token AND search matcher.
///
/// Splits `query` on whitespace and returns `true` iff every token appears in at least one
/// entry of `fields` (e.g. `"验收 付款"` matches `&["验收里程碑", "确认付款"]`).
/// Returns `true` when `query` is empty or whitespace-only.
pub fn matches_search_tokens(query: &str, fields: &[&str]) -> bool {
    let tokens = tokenize_search_query(query);
    matches_pretokenized_search(&tokens, fields)
}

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
