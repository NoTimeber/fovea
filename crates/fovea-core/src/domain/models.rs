//! Core GTD entity models and enumerations for Fovea.
//!
//! All entity schemas align directly with the 7 core tables in the requirements spec:
//! `folders`, `projects`, `tasks`, `tags`, `task_tags`, `perspectives`, and `settings`.

use std::fmt;
use std::str::FromStr;

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::state::{
    DEFAULT_DUE_SOON_DAYS, EffectiveTaskAttributes, TaskUrgency, compute_project_urgency,
    compute_task_urgency,
};
use crate::domain::time::{FloatingLocalDateTime, UtcTimestamp};
use crate::error::CoreError;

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
    pub due_at: Option<FloatingLocalDateTime>,
    pub flagged: bool,
    pub review_interval_days: Option<u32>,
    pub last_reviewed_at: Option<UtcTimestamp>,
    pub completed_at: Option<UtcTimestamp>,
    pub dropped_at: Option<UtcTimestamp>,
    pub created_at: UtcTimestamp,
    pub modified_at: UtcTimestamp,
    pub deleted_at: Option<UtcTimestamp>,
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
    pub due_at: Option<FloatingLocalDateTime>,
    pub flagged: bool,
    pub estimated_minutes: Option<u32>,
    pub repeat_rule: Option<String>,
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
}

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
