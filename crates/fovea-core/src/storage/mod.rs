//! Local SQLite persistence module inside `fovea-core` (zero UI dependencies).
//!
//! Manages SQLite WAL connections, transactional schema migrations for the 7 core tables,
//! WAL-safe online backups via SQLite's Backup API with daily rotation, whole-workspace JSON
//! export and import-merge, and workspace summary queries.

pub mod backup;
pub mod folders;
pub mod forecast;
mod helpers;
pub mod migrations;
pub mod notifications;
pub mod perspectives;
pub mod projects;
pub mod search;
pub mod tags;
pub mod tasks;
pub mod transfer;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Local, NaiveDateTime, Utc};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{DEFAULT_DUE_SOON_DAYS, TaskViewFilter, UtcTimestamp, WorkspaceCounts};
use crate::error::{CoreError, CoreResult};

pub use backup::{
    DAILY_BACKUP_RETENTION, DailyBackupFile, DailyBackupReport, daily_backup_file_name,
    list_daily_backups, parse_daily_backup_date,
};
pub use folders::{CreateFolderInput, UpdateFolderInput};
pub use helpers::MAX_HIERARCHY_DEPTH;
pub use notifications::{SETTING_NOTIFIED_DUE_FINGERPRINTS, SETTING_SNOOZED_DUE_NOTIFICATIONS};
pub use perspectives::{CreatePerspectiveInput, MAX_PERSPECTIVE_KEY_CHARS, UpdatePerspectiveInput};
pub use projects::{CreateProjectInput, DEFAULT_REVIEW_INTERVAL_DAYS, UpdateProjectInput};
pub use tags::{CreateTagInput, UpdateTagInput};
pub use tasks::{CreateTaskInput, UpdateTaskInput};
pub use transfer::{
    ExportDocument, ExportSummary, FolderRecord, ImportRepairStats, ImportReport, ImportTableStats,
    PerspectiveRecord, ProjectRecord, SettingRecord, TagRecord, TaskRecord, TaskTagRecord,
};

/// Current logical schema version used by SQLite `PRAGMA user_version` and JSON exports.
pub const SCHEMA_VERSION: u32 = migrations::CURRENT_SCHEMA_VERSION;

/// Setting key storing the configurable "Due Soon" threshold in days (`settings.key`).
pub const SETTING_DUE_SOON_DAYS: &str = "due_soon_days";

/// Placement choice when auto-generating a fractional `sort_key` for newly inserted items.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum InsertPosition {
    /// Append after the last existing sibling (default).
    #[default]
    Back,
    /// Prepend before the first existing sibling.
    Front,
}

/// Identifier argument accepted by [`Storage`] repository methods.
///
/// Implemented for [`Uuid`], `&Uuid`, `&str`, `String`, and `&String` so callers holding
/// either strongly-typed domain [`Uuid`] values or string UUIDs can query and mutate
/// entities with zero boilerplate.
pub trait EntityId {
    /// Parses or returns the canonical [`Uuid`] value.
    fn parse_uuid(&self) -> CoreResult<Uuid>;
}

impl EntityId for Uuid {
    fn parse_uuid(&self) -> CoreResult<Uuid> {
        Ok(*self)
    }
}

impl EntityId for &Uuid {
    fn parse_uuid(&self) -> CoreResult<Uuid> {
        Ok(**self)
    }
}

impl EntityId for &str {
    fn parse_uuid(&self) -> CoreResult<Uuid> {
        Uuid::parse_str(self.trim())
            .map_err(|err| CoreError::Validation(format!("invalid entity UUID '{self}': {err}")))
    }
}

impl EntityId for String {
    fn parse_uuid(&self) -> CoreResult<Uuid> {
        self.as_str().parse_uuid()
    }
}

impl EntityId for &String {
    fn parse_uuid(&self) -> CoreResult<Uuid> {
        self.as_str().parse_uuid()
    }
}

/// SQLite storage engine handle for Fovea.
pub struct Storage {
    conn: Connection,
}

/// Convenient alias for [`Storage`].
pub type Database = Storage;

impl Storage {
    /// Opens (or creates) a file-backed SQLite database at `path`, automatically creating
    /// missing parent directories, configuring WAL/FK/timeout PRAGMAs, and running pending
    /// schema migrations idempotently.
    pub fn open(path: impl AsRef<Path>) -> CoreResult<Self> {
        let path = path.as_ref();
        if let Some(parent) = path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }
        let mut conn = Connection::open(path)?;
        configure_connection(&mut conn)?;
        migrations::run_migrations(&mut conn)?;
        Ok(Self { conn })
    }

    /// Opens an isolated in-memory SQLite database with the full 7-table schema applied.
    /// Intended primarily for unit tests and ephemeral validation.
    pub fn open_in_memory() -> CoreResult<Self> {
        let mut conn = Connection::open_in_memory()?;
        configure_connection(&mut conn)?;
        migrations::run_migrations(&mut conn)?;
        Ok(Self { conn })
    }

    /// Borrows the underlying `rusqlite::Connection`.
    pub fn connection(&self) -> &Connection {
        &self.conn
    }

    /// Mutably borrows the underlying `rusqlite::Connection` (e.g., to open transactions).
    pub fn connection_mut(&mut self) -> &mut Connection {
        &mut self.conn
    }

    /// Returns the active SQLite `journal_mode` (e.g. `"wal"` for file databases,
    /// `"memory"` for in-memory databases).
    pub fn journal_mode(&self) -> CoreResult<String> {
        let mode: String = self
            .conn
            .pragma_query_value(None, "journal_mode", |row| row.get(0))?;
        Ok(mode)
    }

    /// Returns whether SQLite foreign key enforcement is enabled (`PRAGMA foreign_keys`).
    pub fn foreign_keys_enabled(&self) -> CoreResult<bool> {
        let enabled: i64 = self
            .conn
            .pragma_query_value(None, "foreign_keys", |row| row.get(0))?;
        Ok(enabled != 0)
    }

    /// Returns the current SQLite schema version (`PRAGMA user_version`).
    pub fn schema_version(&self) -> CoreResult<u32> {
        let version: u32 = self
            .conn
            .pragma_query_value(None, "user_version", |row| row.get(0))?;
        Ok(version)
    }

    /// Creates a consistent, WAL-safe online snapshot of the database at `destination`
    /// using SQLite's online Backup API (`rusqlite::backup::Backup`).
    ///
    /// Writes to a compact same-directory temporary file first (`.fovea-bak-<uuid>.tmp`,
    /// avoiding compounding onto long destination filenames near Windows `MAX_PATH`),
    /// closes the destination handle, and atomically replaces `destination` via
    /// [`std::fs::rename`]. On any error, the temporary file is removed automatically.
    ///
    /// Missing parent directories for `destination` are created automatically.
    pub fn backup_to(&self, destination: impl AsRef<Path>) -> CoreResult<()> {
        let dest_path = destination.as_ref();
        if dest_path.as_os_str().is_empty() {
            return Err(CoreError::Validation(
                "backup destination path must not be empty".to_string(),
            ));
        }
        let _file_name = dest_path.file_name().ok_or_else(|| {
            CoreError::Validation(format!(
                "backup destination path '{}' must include a file name",
                dest_path.display()
            ))
        })?;
        if let Some(parent) = dest_path.parent()
            && !parent.as_os_str().is_empty()
        {
            fs::create_dir_all(parent)?;
        }

        let tmp_name = format!(".fovea-bak-{}.tmp", Uuid::new_v4().simple());
        let tmp_path = match dest_path.parent() {
            Some(parent) if !parent.as_os_str().is_empty() => parent.join(tmp_name),
            _ => PathBuf::from(tmp_name),
        };

        let mut tmp_guard = TempBackupGuard::new(tmp_path.clone());

        {
            let mut dst_conn = Connection::open(&tmp_path)?;
            {
                let backup = Backup::new(&self.conn, &mut dst_conn)?;
                backup.run_to_completion(100, Duration::from_millis(10), None)?;
            }
            dst_conn
                .close()
                .map_err(|(_, err)| CoreError::Database(err))?;
        }

        fs::rename(&tmp_path, dest_path)?;
        tmp_guard.disarm();
        Ok(())
    }

    /// Reads the configured "Due Soon" threshold in days from `settings.due_soon_days`.
    ///
    /// Falls back to [`DEFAULT_DUE_SOON_DAYS`] (`2` days / 48 hours) when the setting is absent,
    /// malformed, zero, negative, or outside the positive `u32` range.
    pub fn get_due_soon_days(&self) -> CoreResult<u32> {
        load_due_soon_days(&self.conn)
    }

    /// Persists the configurable "Due Soon" threshold in days to `settings.due_soon_days`.
    ///
    /// Rejects `0` with [`CoreError::Validation`].
    pub fn set_due_soon_days(&mut self, days: u32) -> CoreResult<u32> {
        if days == 0 {
            return Err(CoreError::Validation(
                "due_soon_days must be a positive integer".to_string(),
            ));
        }
        let now = UtcTimestamp::now();
        let value_json = days.to_string();
        self.conn.execute(
            "INSERT INTO settings (key, value_json, modified_at)
             VALUES (?1, ?2, ?3)
             ON CONFLICT(key) DO UPDATE SET
                value_json = excluded.value_json,
                modified_at = excluded.modified_at",
            (SETTING_DUE_SOON_DAYS, &value_json, now.as_str()),
        )?;
        Ok(days)
    }

    /// Queries high-level sidebar navigation counts and the current schema version at explicit
    /// `now_local` (for Forecast overdue + due-today count), `now_utc` (for due Review count),
    /// and `filter` (governing which tasks count toward `forecast_due_tasks`).
    ///
    /// - `inbox_tasks`: active (non-deleted, uncompleted, undropped) tasks with `project_id IS NULL`.
    /// - `active_projects`: non-deleted projects with `status = 'active'`.
    /// - `active_tags`: non-deleted tags with `status = 'active'`.
    /// - `flagged_tasks`: active (non-deleted, uncompleted, undropped) tasks whose owning project
    ///   and ancestor tasks are not closed, and that are flagged directly or inherit a flag from a
    ///   non-deleted ancestor task or owning project.
    /// - `forecast_due_tasks`: non-closed tasks passing `filter` (matching [`Storage::get_forecast_view`]
    ///   under the exact same `filter`) whose `effective_due_at.date() <= now_local.date()`.
    ///   Under `Remaining` / `All`, this includes overdue/today tasks in `OnHold` projects; under
    ///   `AvailableOnly` / `NextOnly`, tasks blocked by an on-hold project, sequential order, or
    ///   future defer date are excluded.
    /// - `due_review_projects`: non-deleted `active` or `on_hold` projects currently due for
    ///   periodic review (`next_review_at <= now_utc`).
    pub fn get_workspace_counts_filtered_at(
        &self,
        now_local: NaiveDateTime,
        now_utc: DateTime<Utc>,
        filter: TaskViewFilter,
    ) -> CoreResult<WorkspaceCounts> {
        let inbox_tasks = query_count(
            &self.conn,
            "SELECT COUNT(*)
             FROM tasks
             WHERE deleted_at IS NULL
               AND project_id IS NULL
               AND completed_at IS NULL
               AND dropped_at IS NULL",
        )?;

        let active_projects = query_count(
            &self.conn,
            "SELECT COUNT(*)
             FROM projects
             WHERE deleted_at IS NULL
               AND status = 'active'",
        )?;

        let active_tags = query_count(
            &self.conn,
            "SELECT COUNT(*)
             FROM tags
             WHERE deleted_at IS NULL
               AND status = 'active'",
        )?;

        let flagged_tasks = query_count(
            &self.conn,
            "WITH RECURSIVE flagged_subtrees(id) AS (
                 SELECT id
                 FROM tasks
                 WHERE deleted_at IS NULL AND flagged = 1
                 UNION
                 SELECT child.id
                 FROM tasks child
                 JOIN flagged_subtrees fs ON child.parent_task_id = fs.id
                 WHERE child.deleted_at IS NULL
             ),
             closed_subtrees(id) AS (
                 SELECT id
                 FROM tasks
                 WHERE deleted_at IS NULL
                   AND (completed_at IS NOT NULL OR dropped_at IS NOT NULL)
                 UNION
                 SELECT child.id
                 FROM tasks child
                 JOIN closed_subtrees cs ON child.parent_task_id = cs.id
                 WHERE child.deleted_at IS NULL
             )
             SELECT COUNT(*)
             FROM tasks t
             LEFT JOIN projects p
               ON t.project_id = p.id
              AND p.deleted_at IS NULL
             WHERE t.deleted_at IS NULL
               AND t.completed_at IS NULL
               AND t.dropped_at IS NULL
               AND (p.id IS NULL OR p.status IN ('active', 'on_hold'))
               AND t.id NOT IN (SELECT id FROM closed_subtrees)
               AND (
                   t.flagged = 1
                   OR (p.id IS NOT NULL AND p.flagged = 1)
                   OR t.id IN (SELECT id FROM flagged_subtrees)
               )",
        )?;

        let today = now_local.date();
        let all_views = tasks::evaluate_all_active_workspace_tasks(&self.conn, now_local)?;
        let forecast_due_tasks = all_views
            .iter()
            .filter(|v| {
                !v.is_effectively_closed()
                    && filter.matches(v.availability, v.is_next_action, false)
                    && v.effective
                        .effective_due_at
                        .as_ref()
                        .is_some_and(|due| due.date() <= today)
            })
            .count() as u64;

        let open_projects = projects::load_open_projects(&self.conn)?;
        let due_review_projects = open_projects
            .iter()
            .filter(|p| p.is_due_for_review(now_utc))
            .count() as u64;

        let schema_version = self.schema_version()?;

        Ok(WorkspaceCounts {
            inbox_tasks,
            active_projects,
            active_tags,
            flagged_tasks,
            forecast_due_tasks,
            due_review_projects,
            schema_version,
        })
    }

    /// Queries high-level sidebar navigation counts at explicit `now_local` and `now_utc`,
    /// defaulting `forecast_due_tasks` to [`TaskViewFilter::Remaining`] so it matches the default
    /// Forecast view.
    pub fn get_workspace_counts_at(
        &self,
        now_local: NaiveDateTime,
        now_utc: DateTime<Utc>,
    ) -> CoreResult<WorkspaceCounts> {
        self.get_workspace_counts_filtered_at(now_local, now_utc, TaskViewFilter::Remaining)
    }

    /// Queries high-level sidebar navigation counts using the current system local and UTC clocks
    /// with an explicit [`TaskViewFilter`] applied to `forecast_due_tasks`.
    pub fn get_workspace_counts_filtered(
        &self,
        filter: TaskViewFilter,
    ) -> CoreResult<WorkspaceCounts> {
        self.get_workspace_counts_filtered_at(Local::now().naive_local(), Utc::now(), filter)
    }

    /// Queries high-level sidebar navigation counts and the current schema version using the
    /// current system local and UTC clocks (defaulting to [`TaskViewFilter::Remaining`]).
    pub fn get_workspace_counts(&self) -> CoreResult<WorkspaceCounts> {
        self.get_workspace_counts_at(Local::now().naive_local(), Utc::now())
    }
}

pub(crate) fn load_due_soon_days(conn: &Connection) -> CoreResult<u32> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [SETTING_DUE_SOON_DAYS],
            |row| row.get(0),
        )
        .optional()?;
    let Some(raw) = raw else {
        return Ok(DEFAULT_DUE_SOON_DAYS);
    };
    Ok(parse_due_soon_days_json(&raw).unwrap_or(DEFAULT_DUE_SOON_DAYS))
}

fn parse_due_soon_days_json(raw: &str) -> Option<u32> {
    let parsed: serde_json::Value = serde_json::from_str(raw.trim()).ok()?;
    let value = match parsed {
        serde_json::Value::Number(num) => num.as_u64()?,
        serde_json::Value::String(text) => text.trim().parse::<u64>().ok()?,
        _ => return None,
    };
    if value == 0 {
        return None;
    }
    u32::try_from(value).ok()
}

fn query_count(conn: &Connection, sql: &str) -> CoreResult<u64> {
    let count: i64 = conn.query_row(sql, [], |row| row.get(0))?;
    u64::try_from(count)
        .map_err(|_| CoreError::Storage(format!("negative SQL COUNT(*) value: {count}")))
}

fn configure_connection(conn: &mut Connection) -> CoreResult<()> {
    conn.execute_batch(
        "PRAGMA busy_timeout = 5000;
         PRAGMA journal_mode = WAL;
         PRAGMA foreign_keys = ON;
         PRAGMA synchronous = NORMAL;",
    )?;
    Ok(())
}

/// RAII cleanup guard that deletes the staged temporary backup file if backup or
/// atomic rename fails before completion.
struct TempBackupGuard {
    path: PathBuf,
    armed: bool,
}

impl TempBackupGuard {
    fn new(path: PathBuf) -> Self {
        Self { path, armed: true }
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for TempBackupGuard {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}
