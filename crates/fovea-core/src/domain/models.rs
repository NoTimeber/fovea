//! Core GTD entity models and enumerations for Fovea.
//!
//! All entity schemas align directly with the 7 core tables in the requirements spec:
//! `folders`, `projects`, `tasks`, `tags`, `task_tags`, `perspectives`, and `settings`.

use std::fmt;
use std::str::FromStr;

use serde::{Deserialize, Serialize};
use uuid::Uuid;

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
