//! Core GTD entity models and enumerations for Fovea.
//!
//! All entity schemas align directly with the 7 core tables in the requirements spec:
//! `folders`, `projects`, `tasks`, `tags`, `task_tags`, `perspectives`, and `settings`.

use std::fmt;
use std::str::FromStr;

use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeDelta, Utc};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::repeat::RepeatRule;
use crate::domain::state::{
    BlockReason, DEFAULT_DUE_SOON_DAYS, EffectiveTaskAttributes, TaskAvailability, TaskUrgency,
    compute_project_urgency, compute_task_urgency,
};
use crate::domain::time::{FloatingLocalDateTime, UtcTimestamp};
use crate::error::CoreError;

/// Default number of consecutive daily buckets shown in the Forecast view (today + next 13 days).
pub const DEFAULT_FORECAST_HORIZON_DAYS: u32 = 14;

/// Execution ordering semantics for a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectType {
    /// Only the first non-completed, non-dropped child action is unblocked.
    Sequential,
    /// Child actions can be executed concurrently.
    #[default]
    Parallel,
    /// Loose collection of independent actions; every available task is a "next" action
    /// and the project never auto-completes.
    SingleActions,
}

impl ProjectType {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Sequential => "sequential",
            Self::Parallel => "parallel",
            Self::SingleActions => "single_actions",
        }
    }
}

impl fmt::Display for ProjectType {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProjectType {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "sequential" => Ok(Self::Sequential),
            "parallel" => Ok(Self::Parallel),
            "single_actions" => Ok(Self::SingleActions),
            other => Err(CoreError::Validation(format!(
                "invalid project_type '{other}'"
            ))),
        }
    }
}

/// Lifecycle status of a project.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ProjectStatus {
    #[default]
    Active,
    OnHold,
    Completed,
    Dropped,
}

impl ProjectStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::OnHold => "on_hold",
            Self::Completed => "completed",
            Self::Dropped => "dropped",
        }
    }

    /// Returns `true` when the project is in a terminal (`Completed` or `Dropped`) state.
    pub const fn is_closed(self) -> bool {
        matches!(self, Self::Completed | Self::Dropped)
    }
}

impl fmt::Display for ProjectStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ProjectStatus {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(Self::Active),
            "on_hold" => Ok(Self::OnHold),
            "completed" => Ok(Self::Completed),
            "dropped" => Ok(Self::Dropped),
            other => Err(CoreError::Validation(format!(
                "invalid project status '{other}'"
            ))),
        }
    }
}

/// Child ordering mode when a task acts as an action group (subtask container).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OrderMode {
    #[default]
    Parallel,
    Sequential,
}

impl OrderMode {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Parallel => "parallel",
            Self::Sequential => "sequential",
        }
    }
}

impl fmt::Display for OrderMode {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for OrderMode {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "parallel" => Ok(Self::Parallel),
            "sequential" => Ok(Self::Sequential),
            other => Err(CoreError::Validation(format!(
                "invalid task order_mode '{other}'"
            ))),
        }
    }
}

/// Tag availability status (reserved for post-1.0 tag on-hold support).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TagStatus {
    #[default]
    Active,
    OnHold,
}

impl TagStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::OnHold => "on_hold",
        }
    }
}

impl fmt::Display for TagStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TagStatus {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(Self::Active),
            "on_hold" => Ok(Self::OnHold),
            other => Err(CoreError::Validation(format!(
                "invalid tag status '{other}'"
            ))),
        }
    }
}

/// Sort direction used by custom perspectives.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortOrder {
    #[default]
    Asc,
    Desc,
}

impl SortOrder {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Asc => "asc",
            Self::Desc => "desc",
        }
    }
}

impl fmt::Display for SortOrder {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for SortOrder {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "asc" => Ok(Self::Asc),
            "desc" => Ok(Self::Desc),
            other => Err(CoreError::Validation(format!(
                "invalid sort_order '{other}'"
            ))),
        }
    }
}

/// Persisted application appearance theme preference (`F-82`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ThemePreference {
    /// Follow the operating system's light/dark appearance (default).
    #[default]
    System,
    /// Always render the light theme.
    Light,
    /// Always render the dark theme.
    Dark,
}

impl ThemePreference {
    /// Returns the canonical persisted lowercase string identifier (`"system"`, `"light"`, `"dark"`).
    pub const fn as_str(&self) -> &'static str {
        match self {
            Self::System => "system",
            Self::Light => "light",
            Self::Dark => "dark",
        }
    }

    /// Lossily parses a persisted theme preference value (accepting raw strings or JSON-quoted
    /// strings, case-insensitively), falling back to [`ThemePreference::System`] for any unknown
    /// or malformed value.
    pub fn from_persisted_lossy(raw: &str) -> Self {
        let trimmed = raw.trim();
        let unquoted = serde_json::from_str::<String>(trimmed).ok();
        let candidate = unquoted.as_deref().unwrap_or(trimmed).trim();
        if candidate.eq_ignore_ascii_case("light") {
            Self::Light
        } else if candidate.eq_ignore_ascii_case("dark") {
            Self::Dark
        } else {
            Self::System
        }
    }
}

impl fmt::Display for ThemePreference {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for ThemePreference {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s.trim() {
            "system" => Ok(Self::System),
            "light" => Ok(Self::Light),
            "dark" => Ok(Self::Dark),
            other => Err(CoreError::Validation(format!(
                "invalid theme_preference '{other}'"
            ))),
        }
    }
}

/// Nestable container for organizing projects (`folders` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Folder {
    pub id: Uuid,
    pub title: String,
    pub parent_folder_id: Option<Uuid>,
    pub sort_key: String,
    pub created_at: UtcTimestamp,
    pub modified_at: UtcTimestamp,
    pub deleted_at: Option<UtcTimestamp>,
}

/// Project containing tasks with inheritable schedule and flag attributes (`projects` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Project {
    pub id: Uuid,
    pub title: String,
    pub note: Option<String>,
    pub folder_id: Option<Uuid>,
    pub sort_key: String,
    pub project_type: ProjectType,
    pub status: ProjectStatus,
    pub defer_at: Option<FloatingLocalDateTime>,
    /// Optional planned schedule timestamp (floating local time; propagates to tasks without
    /// triggering overdue urgency or availability blocking, `OPT-17`).
    #[serde(default)]
    pub planned_at: Option<FloatingLocalDateTime>,
    pub due_at: Option<FloatingLocalDateTime>,
    pub flagged: bool,
    /// When `true` and `project_type != ProjectType::SingleActions`, completing the project's
    /// last remaining unfinished task automatically completes the project (`F-24`).
    #[serde(default)]
    pub auto_complete: bool,
    pub review_interval_days: Option<u32>,
    pub last_reviewed_at: Option<UtcTimestamp>,
    /// Optional explicit override for the next scheduled UTC review timestamp (`OPT-29`).
    /// When set, takes precedence over `last_reviewed_at + review_interval_days`, and is
    /// automatically cleared on `mark_project_reviewed` to resume periodic progression.
    #[serde(default)]
    pub next_review_at: Option<UtcTimestamp>,
    pub completed_at: Option<UtcTimestamp>,
    pub dropped_at: Option<UtcTimestamp>,
    pub created_at: UtcTimestamp,
    pub modified_at: UtcTimestamp,
    pub deleted_at: Option<UtcTimestamp>,
}

impl Project {
    /// Computes the next scheduled UTC review timestamp.
    ///
    /// Returns `None` when the project is closed (`Completed` or `Dropped`). Otherwise, if an
    /// explicit `self.next_review_at` override is set, returns it directly; else falls back to
    /// `last_reviewed_at + review_interval_days` (returning `None` when periodic review is
    /// disabled, or anchoring at `created_at` when `last_reviewed_at` is `None`).
    pub fn next_review_at(&self) -> Option<UtcTimestamp> {
        if self.status.is_closed() {
            return None;
        }
        if let Some(explicit) = &self.next_review_at {
            return Some(explicit.clone());
        }
        let interval_days = self.review_interval_days?;
        let Some(last_reviewed) = &self.last_reviewed_at else {
            return Some(self.created_at.clone());
        };
        let delta = TimeDelta::try_days(i64::from(interval_days))?;
        let next_dt = last_reviewed.to_datetime().checked_add_signed(delta)?;
        UtcTimestamp::from_datetime(next_dt).ok()
    }

    /// Returns `true` when this project is `Active` or `OnHold`, has a review interval configured,
    /// and its next review timestamp is at or before `now_utc`.
    pub fn is_due_for_review(&self, now_utc: DateTime<Utc>) -> bool {
        if self.status.is_closed() {
            return false;
        }
        let Some(next) = self.next_review_at() else {
            return false;
        };
        next.to_datetime() <= now_utc
    }
}

/// Explicit task lifecycle status corresponding to the inspector's 3-way segmented control
/// (`活跃 / 完成 / 放弃`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskLifecycleStatus {
    /// Neither completed nor dropped (`completed_at IS NULL AND dropped_at IS NULL`).
    #[default]
    Active,
    /// Marked completed (`completed_at IS NOT NULL`, `dropped_at IS NULL`).
    Completed,
    /// Marked dropped (`dropped_at IS NOT NULL`, `completed_at IS NULL`).
    Dropped,
}

impl TaskLifecycleStatus {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Completed => "completed",
            Self::Dropped => "dropped",
        }
    }

    /// Returns `true` when the task is in a terminal (`Completed` or `Dropped`) state.
    pub const fn is_closed(self) -> bool {
        matches!(self, Self::Completed | Self::Dropped)
    }
}

impl fmt::Display for TaskLifecycleStatus {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        f.write_str(self.as_str())
    }
}

impl FromStr for TaskLifecycleStatus {
    type Err = CoreError;

    fn from_str(s: &str) -> Result<Self, Self::Err> {
        match s {
            "active" => Ok(Self::Active),
            "completed" => Ok(Self::Completed),
            "dropped" => Ok(Self::Dropped),
            other => Err(CoreError::Validation(format!(
                "invalid task lifecycle status '{other}'"
            ))),
        }
    }
}

/// Atomic executable action or parent action group (`tasks` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Task {
    pub id: Uuid,
    pub title: String,
    pub note: Option<String>,
    pub project_id: Option<Uuid>,
    pub parent_task_id: Option<Uuid>,
    pub order_mode: OrderMode,
    pub sort_key: String,
    pub defer_at: Option<FloatingLocalDateTime>,
    /// Optional planned schedule timestamp (floating local time; never triggers overdue urgency
    /// or blocks availability, `OPT-17`).
    #[serde(default)]
    pub planned_at: Option<FloatingLocalDateTime>,
    pub due_at: Option<FloatingLocalDateTime>,
    pub flagged: bool,
    pub estimated_minutes: Option<u32>,
    pub repeat_rule: Option<RepeatRule>,
    /// Optional per-task custom reminder offset configuration serialized as JSON (`OPT-28`).
    #[serde(default)]
    pub notification_offsets_json: Option<String>,
    pub completed_at: Option<UtcTimestamp>,
    pub dropped_at: Option<UtcTimestamp>,
    pub created_at: UtcTimestamp,
    pub modified_at: UtcTimestamp,
    pub deleted_at: Option<UtcTimestamp>,
}

impl Task {
    /// Derives the task's explicit lifecycle status from `completed_at` and `dropped_at`.
    pub fn lifecycle_status(&self) -> TaskLifecycleStatus {
        if self.completed_at.is_some() {
            TaskLifecycleStatus::Completed
        } else if self.dropped_at.is_some() {
            TaskLifecycleStatus::Dropped
        } else {
            TaskLifecycleStatus::Active
        }
    }
}

/// Cross-cutting label for context, person, or energy (`tags` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Tag {
    pub id: Uuid,
    pub title: String,
    pub sort_key: String,
    pub parent_tag_id: Option<Uuid>,
    pub status: TagStatus,
    /// When `true`, direct child tags under this tag form a mutually exclusive group (`OPT-20`).
    #[serde(default)]
    pub children_mutually_exclusive: bool,
    pub created_at: UtcTimestamp,
    pub modified_at: UtcTimestamp,
    pub deleted_at: Option<UtcTimestamp>,
}

/// Soft-deletable many-to-many link between a task and a tag (`task_tags` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskTag {
    pub id: Uuid,
    pub task_id: Uuid,
    pub tag_id: Uuid,
    pub sort_key: String,
    pub created_at: UtcTimestamp,
    pub modified_at: UtcTimestamp,
    pub deleted_at: Option<UtcTimestamp>,
}

/// Saved custom perspective query and display configuration (`perspectives` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Perspective {
    pub id: Uuid,
    pub title: String,
    pub icon: Option<String>,
    pub sort_key: String,
    pub filter_rules_json: String,
    pub group_by: Option<String>,
    pub sort_by: Option<String>,
    pub sort_order: SortOrder,
    pub created_at: UtcTimestamp,
    pub modified_at: UtcTimestamp,
    pub deleted_at: Option<UtcTimestamp>,
}

/// Local key-value preference entry (`settings` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct Setting {
    pub key: String,
    pub value_json: String,
    pub modified_at: UtcTimestamp,
}

/// High-level workspace navigation counters for the desktop sidebar.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceCounts {
    /// Active (uncompleted, undropped, undeleted) tasks with no assigned project.
    pub inbox_tasks: u64,
    /// Active (`status = 'active'`, undeleted) projects.
    pub active_projects: u64,
    /// Active (`status = 'active'`, undeleted) tags.
    pub active_tags: u64,
    /// Active (uncompleted, undropped, undeleted) tasks flagged directly or via their project.
    pub flagged_tasks: u64,
    /// Remaining active tasks (in Inbox or active projects) whose `effective_due_at` is overdue
    /// or due today (`effective_due_at.date() <= today`).
    #[serde(default)]
    pub forecast_due_tasks: u64,
    /// Non-closed (`active` or `on_hold`) projects currently due for periodic review (`F-52`).
    #[serde(default)]
    pub due_review_projects: u64,
    /// Current SQLite schema version (`PRAGMA user_version`).
    pub schema_version: u32,
}

fn default_due_soon_days() -> u32 {
    DEFAULT_DUE_SOON_DAYS
}

/// Project entity paired with its active (non-deleted, uncompleted, undropped) remaining task count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSummary {
    pub project: Project,
    /// Count of active remaining tasks assigned to this project.
    pub remaining_task_count: u64,
    /// Configured `settings.due_soon_days` threshold active when this summary was hydrated.
    #[serde(default = "default_due_soon_days")]
    pub due_soon_days: u32,
}

impl ProjectSummary {
    /// Computes this project's [`TaskUrgency`] relative to `now_local` with a custom due-soon
    /// threshold in days.
    pub fn urgency_with_threshold(
        &self,
        now_local: NaiveDateTime,
        due_soon_days: u32,
    ) -> TaskUrgency {
        compute_project_urgency(
            self.project.status,
            self.project.due_at.as_ref(),
            now_local,
            due_soon_days,
        )
    }

    /// Computes this project's [`TaskUrgency`] relative to `now_local` using the database's
    /// configured `settings.due_soon_days` threshold (falling back to [`DEFAULT_DUE_SOON_DAYS`]).
    pub fn urgency(&self, now_local: NaiveDateTime) -> TaskUrgency {
        let threshold = if self.due_soon_days > 0 {
            self.due_soon_days
        } else {
            DEFAULT_DUE_SOON_DAYS
        };
        self.urgency_with_threshold(now_local, threshold)
    }
}

/// Tag entity paired with its active (non-deleted, uncompleted, undropped) task count.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagSummary {
    pub tag: Tag,
    /// Count of active remaining tasks carrying this tag.
    pub active_task_count: u64,
}

/// Hydrated task view item returned by zero-N+1 list and detail queries.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskItemView {
    pub task: Task,
    /// Title of the task's non-deleted project, or `None` when in Inbox.
    pub project_title: Option<String>,
    /// Execution ordering type of the task's non-deleted project, or `None` when in Inbox.
    #[serde(default)]
    pub project_type: Option<ProjectType>,
    /// Lifecycle status of the task's non-deleted project, or `None` when in Inbox.
    #[serde(default)]
    pub project_status: Option<ProjectStatus>,
    /// Whether any non-deleted ancestor task along `parent_task_id` is completed or dropped.
    #[serde(default)]
    pub has_closed_ancestor: bool,
    /// Active tags currently attached to this task, ordered deterministically by `task_tags.sort_key`.
    pub tags: Vec<Tag>,
    /// Effective schedule and flag attributes resolved along `Project -> Ancestor Tasks -> Task`.
    pub effective: EffectiveTaskAttributes,
    /// Configured `settings.due_soon_days` threshold active when this view was hydrated.
    #[serde(default = "default_due_soon_days")]
    pub due_soon_days: u32,
    /// Mutually exclusive orthogonal availability state computed at query time.
    #[serde(default)]
    pub availability: TaskAvailability,
    /// Specific reason why `availability == TaskAvailability::Blocked` (`None` otherwise).
    #[serde(default)]
    pub block_reason: Option<BlockReason>,
    /// Whether this task is a GTD Next Action (`true` only when `availability == Available`).
    #[serde(default)]
    pub is_next_action: bool,
    /// Count of non-deleted direct child subtasks.
    #[serde(default)]
    pub subtask_count: u32,
    /// Count of completed direct child subtasks.
    #[serde(default)]
    pub completed_subtask_count: u32,
    /// Zero-based nesting depth within its container (`0` for top-level tasks).
    #[serde(default)]
    pub depth: u32,
}

/// Alias emphasizing full task detail semantics returned by detail queries.
pub type TaskDetail = TaskItemView;

impl TaskItemView {
    /// Returns `true` when the task itself, its owning project, or any ancestor task is in a
    /// terminal (`Completed` or `Dropped`) state.
    pub fn is_effectively_closed(&self) -> bool {
        self.task.lifecycle_status().is_closed()
            || self.project_status.is_some_and(ProjectStatus::is_closed)
            || self.has_closed_ancestor
    }

    /// Computes this task's [`TaskUrgency`] relative to `now_local` with a custom due-soon
    /// threshold in days.
    pub fn urgency_with_threshold(
        &self,
        now_local: NaiveDateTime,
        due_soon_days: u32,
    ) -> TaskUrgency {
        compute_task_urgency(
            self.task.lifecycle_status(),
            self.project_status,
            self.has_closed_ancestor,
            self.effective.effective_due_at.as_ref(),
            now_local,
            due_soon_days,
        )
    }

    /// Computes this task's [`TaskUrgency`] relative to `now_local` using the database's
    /// configured `settings.due_soon_days` threshold (falling back to [`DEFAULT_DUE_SOON_DAYS`]).
    pub fn urgency(&self, now_local: NaiveDateTime) -> TaskUrgency {
        let threshold = if self.due_soon_days > 0 {
            self.due_soon_days
        } else {
            DEFAULT_DUE_SOON_DAYS
        };
        self.urgency_with_threshold(now_local, threshold)
    }
}

/// Transactional outcome returned when changing a task's status or skipping a repeating occurrence.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskStatusChangeResult {
    /// The updated task record.
    pub task: Task,
    /// Newly created next occurrence (fresh UUID, inherited tags and attributes) when a repeating
    /// task was completed or skipped.
    pub spawned_next_task: Option<TaskDetail>,
    /// Populated when completing this task automatically completed its owning project (`F-24`).
    pub auto_completed_project: Option<Project>,
}

/// Classification of how a task appears inside a Forecast bucket (`F-51`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum ForecastEntryKind {
    /// Task's `effective_due_at` falls in this bucket (or in `past_overdue`).
    Due,
    /// Task's `effective_defer_at` becomes available on this date.
    DeferredAvailable,
    /// Both `effective_defer_at` and `effective_due_at` fall on this same date.
    DeferredAndDue,
}

/// Single task entry inside a Forecast bucket (`F-51`, `OPT-17`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastItem {
    pub task: TaskItemView,
    pub kind: ForecastEntryKind,
    /// Primary schedule timestamp used to order entries within the bucket.
    pub bucket_time: FloatingLocalDateTime,
    /// `true` when the task's `effective_planned_at` also lands in this bucket (either coalesced
    /// with a same-day due/defer entry or as a standalone planned entry, `OPT-17`).
    #[serde(default)]
    pub has_planned: bool,
    /// `true` when this entry was placed in the bucket solely because of `effective_planned_at`
    /// (neither due nor deferred-available on this date, `OPT-17`).
    #[serde(default)]
    pub is_planned_entry: bool,
}

/// Single calendar day bucket in the Forecast horizon (`today .. today + horizon_days`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastDayBucket {
    pub date: NaiveDate,
    pub is_today: bool,
    pub due_count: usize,
    pub deferred_count: usize,
    /// Count of tasks whose `effective_planned_at` lands on this calendar date (including both
    /// standalone planned entries and entries coalesced with same-day due/defer items, `OPT-17`).
    #[serde(default)]
    pub planned_count: usize,
    pub items: Vec<ForecastItem>,
    /// Standalone planned-date entries for this calendar date (`OPT-17`), strictly deduplicated
    /// against `items` (same-day due/defer items set `has_planned = true` instead of duplicating).
    #[serde(default)]
    pub planned_items: Vec<ForecastItem>,
}

impl ForecastDayBucket {
    /// Returns an iterator over all scheduled entries in this day bucket (`items` followed by
    /// standalone `planned_items`).
    pub fn all_items(&self) -> impl Iterator<Item = &ForecastItem> {
        self.items.iter().chain(self.planned_items.iter())
    }

    /// Returns `true` when `task_id` appears in this day bucket (either in `items` or
    /// `planned_items`).
    pub fn contains_task(&self, task_id: Uuid) -> bool {
        self.all_items().any(|item| item.task.task.id == task_id)
    }
}

/// Complete Forecast view snapshot (`F-51`, `OPT-17`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ForecastView {
    pub today: NaiveDate,
    pub horizon_days: u32,
    pub past_overdue: Vec<ForecastItem>,
    /// Incomplete tasks whose `effective_planned_at` is earlier than `today` and not already in
    /// `past_overdue` (`OPT-17`). Kept strictly separate from `past_overdue` so elapsed planned
    /// dates never trigger `TaskUrgency::Overdue` red overdue warnings.
    #[serde(default)]
    pub past_planned: Vec<ForecastItem>,
    pub days: Vec<ForecastDayBucket>,
    pub future: Vec<ForecastItem>,
    /// Tasks whose `effective_planned_at` falls on or after `today + horizon_days` and is not
    /// already coalesced into a same-date entry in `future` (`OPT-17`).
    #[serde(default)]
    pub future_planned: Vec<ForecastItem>,
}

/// Hydrated project entry in the periodic Review queue (`F-52`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReviewProjectItem {
    pub project: Project,
    /// Title of the project's non-deleted folder, if any.
    pub folder_title: Option<String>,
    /// Scheduled next UTC review timestamp (`last_reviewed_at + review_interval_days`).
    pub next_review_at: Option<UtcTimestamp>,
    /// `true` when `next_review_at <= now_utc` (and project is `Active` or `OnHold`).
    pub is_due_for_review: bool,
    /// Total remaining (non-closed) tasks inside the project.
    pub remaining_task_count: u64,
    /// Number of currently `Available` tasks inside the project.
    pub available_task_count: u64,
    /// Number of tasks designated as a Next Action (`is_next_action == true`).
    pub next_action_count: u64,
    /// GTD health signal: `true` when `next_action_count > 0`.
    pub has_next_action: bool,
}

/// Project match returned by global workspace search (`F-54`), enriched with folder context.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSearchHit {
    pub summary: ProjectSummary,
    pub folder_title: Option<String>,
}

/// Cross-view global search results spanning tasks, projects, and tags (`F-54`).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct WorkspaceSearchResults {
    pub query: String,
    pub tasks: Vec<TaskItemView>,
    pub projects: Vec<ProjectSearchHit>,
    pub tags: Vec<TagSummary>,
}

/// Urgency stage for a local due notification (`F-60`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DueNotificationKind {
    /// Task's `effective_due_at` entered the configured `due_soon_days` window.
    DueSoon,
    /// Task reached or passed its `effective_due_at` (`effective_due_at <= now_local`).
    DueOrOverdue,
}

impl DueNotificationKind {
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::DueSoon => "due_soon",
            Self::DueOrOverdue => "due_or_overdue",
        }
    }
}

/// Deduplicated local due notification payload emitted for desktop notification polling (`F-60`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DueNotification {
    pub task_id: Uuid,
    pub task_title: String,
    pub project_title: Option<String>,
    pub effective_due_at: FloatingLocalDateTime,
    pub kind: DueNotificationKind,
    /// Persistent deduplication fingerprint (`<task_id>|<effective_due_at>|<kind>`).
    pub fingerprint: String,
}

/// Alias emphasizing bulk active due candidate semantics returned by
/// [`Storage::list_active_due_candidates_at`](crate::storage::Storage::list_active_due_candidates_at).
pub type DueNotificationCandidate = DueNotification;

/// Standard before-due reminder lead times in minutes (`15m`, `1h`, `1d`) (`OPT-28`).
pub const REMINDER_LEAD_15M: u32 = 15;
pub const REMINDER_LEAD_1H: u32 = 60;
pub const REMINDER_LEAD_1D: u32 = 24 * 60;
pub const STANDARD_REMINDER_LEAD_MINUTES: [u32; 3] =
    [REMINDER_LEAD_15M, REMINDER_LEAD_1H, REMINDER_LEAD_1D];

const fn default_reminder_true() -> bool {
    true
}

fn default_before_due_minutes() -> Vec<u32> {
    vec![REMINDER_LEAD_15M]
}

/// Formats a reminder lead time in minutes into concise Simplified Chinese (`15 分钟` / `1 小时` / `1 天`).
pub fn format_reminder_lead_zh(lead_minutes: u32) -> String {
    if lead_minutes >= REMINDER_LEAD_1D && lead_minutes.is_multiple_of(REMINDER_LEAD_1D) {
        format!("{} 天", lead_minutes / REMINDER_LEAD_1D)
    } else if lead_minutes >= REMINDER_LEAD_1H && lead_minutes.is_multiple_of(REMINDER_LEAD_1H) {
        format!("{} 小时", lead_minutes / REMINDER_LEAD_1H)
    } else {
        format!("{lead_minutes} 分钟")
    }
}

/// Formats a reminder lead time in minutes into a compact chip label (`15m` / `1h` / `1d`).
pub fn format_reminder_lead_short(lead_minutes: u32) -> String {
    if lead_minutes >= REMINDER_LEAD_1D && lead_minutes.is_multiple_of(REMINDER_LEAD_1D) {
        format!("{}d", lead_minutes / REMINDER_LEAD_1D)
    } else if lead_minutes >= REMINDER_LEAD_1H && lead_minutes.is_multiple_of(REMINDER_LEAD_1H) {
        format!("{}h", lead_minutes / REMINDER_LEAD_1H)
    } else {
        format!("{lead_minutes}m")
    }
}

fn normalize_lead_minutes(raw: &[u32]) -> Vec<u32> {
    let mut out: Vec<u32> = raw
        .iter()
        .copied()
        .filter(|&m| m > 0 && m <= 60 * 24 * 30)
        .collect();
    out.sort_unstable();
    out.dedup();
    out
}

/// Workspace-wide default local reminder preferences persisted under `settings` (`OPT-28`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct GlobalReminderPrefs {
    /// Master switch enabling or muting all local reminders by default.
    #[serde(default = "default_reminder_true")]
    pub enabled: bool,
    /// Default lead offsets (in minutes before `effective_due_at`), sorted ascending.
    #[serde(default = "default_before_due_minutes")]
    pub before_due_minutes: Vec<u32>,
    /// Trigger a reminder when `effective_due_at` is reached / overdue (default `true`).
    #[serde(default = "default_reminder_true")]
    pub notify_at_due: bool,
    /// Trigger a reminder when `effective_defer_at` is reached (task becomes available).
    #[serde(default)]
    pub notify_on_defer: bool,
    /// Trigger a reminder when `effective_planned_at` arrives.
    #[serde(default)]
    pub notify_on_planned: bool,
}

impl Default for GlobalReminderPrefs {
    fn default() -> Self {
        Self {
            enabled: true,
            before_due_minutes: default_before_due_minutes(),
            notify_at_due: true,
            notify_on_defer: false,
            notify_on_planned: false,
        }
    }
}

impl GlobalReminderPrefs {
    /// Returns a normalized copy with sorted, deduplicated positive `before_due_minutes`.
    pub fn normalized(&self) -> Self {
        Self {
            enabled: self.enabled,
            before_due_minutes: normalize_lead_minutes(&self.before_due_minutes),
            notify_at_due: self.notify_at_due,
            notify_on_defer: self.notify_on_defer,
            notify_on_planned: self.notify_on_planned,
        }
    }

    /// Returns `true` when `lead_minutes` is present in `before_due_minutes`.
    pub fn has_before_due_lead(&self, lead_minutes: u32) -> bool {
        self.before_due_minutes.contains(&lead_minutes)
    }

    /// Toggles `lead_minutes` in `before_due_minutes` while preserving ascending order.
    pub fn toggle_before_due_lead(&mut self, lead_minutes: u32) {
        if let Some(pos) = self
            .before_due_minutes
            .iter()
            .position(|&m| m == lead_minutes)
        {
            self.before_due_minutes.remove(pos);
        } else if lead_minutes > 0 {
            self.before_due_minutes.push(lead_minutes);
            self.before_due_minutes = normalize_lead_minutes(&self.before_due_minutes);
        }
    }

    /// Formats a concise Simplified Chinese summary for preferences headers and tooltips.
    pub fn summary_zh(&self) -> String {
        if !self.enabled {
            return "已静音".to_string();
        }
        let mut parts = Vec::new();
        let leads = normalize_lead_minutes(&self.before_due_minutes);
        if !leads.is_empty() {
            let joined = leads
                .iter()
                .map(|&m| format_reminder_lead_short(m))
                .collect::<Vec<_>>()
                .join("/");
            parts.push(format!("提前 {joined}"));
        }
        if self.notify_on_defer {
            parts.push("推迟到达".to_string());
        }
        if self.notify_on_planned {
            parts.push("计划到达".to_string());
        }
        if parts.is_empty() {
            if self.notify_at_due {
                "仅截止时刻".to_string()
            } else {
                "无提醒项".to_string()
            }
        } else {
            parts.join(" · ")
        }
    }
}

/// Per-task custom reminder configuration stored in `tasks.notification_offsets_json` (`OPT-28`).
///
/// When `tasks.notification_offsets_json` is `None` or empty, the task follows
/// [`GlobalReminderPrefs`]. When present, this struct defines per-task custom rules or muting.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskNotificationConfig {
    /// When `true`, all local reminders for this task are muted.
    #[serde(default)]
    pub muted: bool,
    /// Custom lead times in minutes before `effective_due_at`, e.g. `[15, 60, 1440]`.
    #[serde(default)]
    pub before_due_minutes: Vec<u32>,
    /// Trigger a reminder when `effective_due_at` is reached / overdue.
    #[serde(default = "default_reminder_true")]
    pub notify_at_due: bool,
    /// Trigger a reminder when `effective_defer_at` arrives (task becomes available).
    #[serde(default)]
    pub notify_on_defer: bool,
    /// Trigger a reminder when `effective_planned_at` arrives.
    #[serde(default)]
    pub notify_on_planned: bool,
}

impl Default for TaskNotificationConfig {
    fn default() -> Self {
        Self::from_global(&GlobalReminderPrefs::default())
    }
}

impl TaskNotificationConfig {
    /// Copies the active strategy from [`GlobalReminderPrefs`] as a per-task starting point.
    pub fn from_global(prefs: &GlobalReminderPrefs) -> Self {
        Self {
            muted: false,
            before_due_minutes: normalize_lead_minutes(&prefs.before_due_minutes),
            notify_at_due: prefs.notify_at_due,
            notify_on_defer: prefs.notify_on_defer,
            notify_on_planned: prefs.notify_on_planned,
        }
    }

    /// Creates a muted per-task reminder configuration.
    pub fn muted() -> Self {
        Self {
            muted: true,
            before_due_minutes: Vec::new(),
            notify_at_due: false,
            notify_on_defer: false,
            notify_on_planned: false,
        }
    }

    /// Returns a normalized copy with sorted, deduplicated positive `before_due_minutes`.
    pub fn normalized(&self) -> Self {
        Self {
            muted: self.muted,
            before_due_minutes: normalize_lead_minutes(&self.before_due_minutes),
            notify_at_due: self.notify_at_due,
            notify_on_defer: self.notify_on_defer,
            notify_on_planned: self.notify_on_planned,
        }
    }

    /// Returns `true` when `lead_minutes` is enabled for this task.
    pub fn has_before_due_lead(&self, lead_minutes: u32) -> bool {
        self.before_due_minutes.contains(&lead_minutes)
    }

    /// Toggles `lead_minutes` in `before_due_minutes`.
    pub fn toggle_before_due_lead(&mut self, lead_minutes: u32) {
        self.muted = false;
        if let Some(pos) = self
            .before_due_minutes
            .iter()
            .position(|&m| m == lead_minutes)
        {
            self.before_due_minutes.remove(pos);
        } else if lead_minutes > 0 {
            self.before_due_minutes.push(lead_minutes);
            self.before_due_minutes = normalize_lead_minutes(&self.before_due_minutes);
        }
    }

    /// Lossily parses `tasks.notification_offsets_json`, returning `None` when unset/empty/null
    /// (indicating "follow global default").
    pub fn from_json_opt(raw: Option<&str>) -> Option<Self> {
        let trimmed = raw?.trim();
        if trimmed.is_empty() || trimmed == "null" {
            return None;
        }
        serde_json::from_str::<Self>(trimmed)
            .ok()
            .map(|cfg| cfg.normalized())
    }

    /// Serializes this normalized configuration to compact JSON for `tasks.notification_offsets_json`.
    pub fn to_json_string(&self) -> Result<String, CoreError> {
        Ok(serde_json::to_string(&self.normalized())?)
    }

    /// Formats a concise Simplified Chinese summary for inspector headers and badges.
    pub fn summary_zh(&self) -> String {
        if self.muted {
            return "已静音".to_string();
        }
        let mut parts = Vec::new();
        let leads = normalize_lead_minutes(&self.before_due_minutes);
        if !leads.is_empty() {
            let joined = leads
                .iter()
                .map(|&m| format_reminder_lead_short(m))
                .collect::<Vec<_>>()
                .join("/");
            parts.push(format!("提前 {joined}"));
        }
        if self.notify_on_defer {
            parts.push("推迟到达".to_string());
        }
        if self.notify_on_planned {
            parts.push("计划到达".to_string());
        }
        if parts.is_empty() {
            if self.notify_at_due {
                "仅截止时刻".to_string()
            } else {
                "无提醒项".to_string()
            }
        } else {
            parts.join(" · ")
        }
    }
}

/// Fine-grained local reminder trigger classification (`OPT-28`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
pub enum ReminderTriggerKind {
    /// Task's `effective_planned_at` has arrived.
    PlannedArrived,
    /// Task's `effective_defer_at` has arrived (task is now available).
    DeferAvailable,
    /// Task's `effective_due_at` is within `lead_minutes` of `now_local` (still in the future).
    BeforeDue { lead_minutes: u32 },
    /// Task reached or passed its `effective_due_at`.
    DueOrOverdue,
}

impl ReminderTriggerKind {
    /// Stable token embedded in persistent deduplication fingerprints.
    pub fn fingerprint_tag(self) -> String {
        match self {
            Self::PlannedArrived => "planned_arrived".to_string(),
            Self::DeferAvailable => "defer_available".to_string(),
            Self::BeforeDue { lead_minutes } => format!("before_due_{lead_minutes}m"),
            Self::DueOrOverdue => "due_or_overdue".to_string(),
        }
    }

    /// Formats a clear Simplified Chinese desktop notification headline (`OPT-28`).
    pub fn headline_zh(self, task_title: &str) -> String {
        match self {
            Self::BeforeDue { lead_minutes } => format!(
                "⏰ {}后截止：{task_title}",
                format_reminder_lead_zh(lead_minutes)
            ),
            Self::DueOrOverdue => format!("🔴 已到期：{task_title}"),
            Self::DeferAvailable => format!("🟢 已达推迟时间，现在可做：{task_title}"),
            Self::PlannedArrived => format!("📅 今日计划事项：{task_title}"),
        }
    }

    /// Maps into the legacy two-tier [`DueNotificationKind`] for backwards-compatible banner UI.
    pub const fn to_due_notification_kind(self) -> DueNotificationKind {
        match self {
            Self::DueOrOverdue => DueNotificationKind::DueOrOverdue,
            Self::BeforeDue { .. } | Self::DeferAvailable | Self::PlannedArrived => {
                DueNotificationKind::DueSoon
            }
        }
    }
}

/// Deduplicated fine-grained local reminder payload (`OPT-28`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ReminderNotification {
    pub task_id: Uuid,
    pub task_title: String,
    pub project_title: Option<String>,
    /// The schedule timestamp that triggered this reminder (`effective_due_at`, `effective_defer_at`,
    /// or `effective_planned_at`).
    pub trigger_time: FloatingLocalDateTime,
    pub trigger_kind: ReminderTriggerKind,
    /// Persistent deduplication fingerprint (`<task_id>|<trigger_time>|<trigger_tag>`).
    pub fingerprint: String,
}
