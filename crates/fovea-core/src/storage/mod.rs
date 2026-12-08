//! Local SQLite persistence module inside `fovea-core` (zero UI dependencies).
//!
//! Manages SQLite WAL connections, transactional schema migrations for the 7 core tables,
//! WAL-safe online backups via SQLite's Backup API with daily rotation, whole-workspace JSON
//! export and import-merge, and workspace summary queries.

pub mod backup;
pub mod clone_convert;
pub mod folders;
pub mod forecast;
mod helpers;
pub mod migrations;
pub mod notifications;
mod outline_import;
pub mod perspectives;
pub mod projects;
pub mod search;
pub mod tags;
pub mod tasks;
pub mod transfer;
pub mod undo;

use std::fs;
use std::path::{Path, PathBuf};
use std::time::Duration;

use chrono::{DateTime, Local, NaiveDateTime, Utc};
use rusqlite::backup::Backup;
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::time::{DefaultTimes, ScheduleKind, TimeOfDay};
use crate::domain::{
    DEFAULT_DUE_SOON_DAYS, TaskViewFilter, ThemePreference, UtcTimestamp, WorkspaceCounts,
};
use crate::error::{CoreError, CoreResult};

pub use backup::{
    DAILY_BACKUP_RETENTION, DailyBackupFile, DailyBackupReport, daily_backup_file_name,
    list_daily_backups, parse_daily_backup_date,
};
pub use clone_convert::{
    ConvertProjectToTaskOutcome, ConvertTaskToProjectOutcome, DuplicateProjectOptions,
    DuplicateProjectOutcome, DuplicateTaskOptions, DuplicateTaskOutcome,
};
pub use folders::{CreateFolderInput, UpdateFolderInput};
pub use helpers::MAX_HIERARCHY_DEPTH;
pub use notifications::{SETTING_NOTIFIED_DUE_FINGERPRINTS, SETTING_SNOOZED_DUE_NOTIFICATIONS};
pub use outline_import::*;
pub use perspectives::{CreatePerspectiveInput, MAX_PERSPECTIVE_KEY_CHARS, UpdatePerspectiveInput};
pub use projects::{
    CreateProjectInput, DEFAULT_REVIEW_INTERVAL_DAYS, MAX_REVIEW_INTERVAL_DAYS,
    MIN_REVIEW_INTERVAL_DAYS, UpdateProjectInput,
};
pub use tags::{CreateTagInput, UpdateTagInput};
pub use tasks::{CreateTaskInput, UpdateTaskInput};
pub use transfer::{
    ExportDocument, ExportSummary, FolderRecord, ImportRepairStats, ImportReport, ImportTableStats,
    PerspectiveRecord, ProjectRecord, SettingRecord, TagRecord, TaskRecord, TaskTagRecord,
};
pub use undo::{
    ConvertProjectToTaskUndoSnapshot, ConvertTaskToProjectUndoSnapshot,
    DuplicateProjectUndoSnapshot, DuplicateTaskUndoSnapshot, FolderPlacement,
    FolderSubtreeSnapshot, PerspectivePlacement, PerspectiveUndoSnapshot, ProjectPlacement,
    ProjectSubtreeSnapshot, SortOrderSnapshot, TagPlacement, TagSubtreeSnapshot,
    TaskCompletionUndoOutcome, TaskCompletionUndoSnapshot, TaskPlacement, TaskSubtreeSnapshot,
    TaskUndoSnapshot,
};

/// Current logical schema version used by SQLite `PRAGMA user_version` and JSON exports.
pub const SCHEMA_VERSION: u32 = migrations::CURRENT_SCHEMA_VERSION;

/// Setting key storing the configurable "Due Soon" threshold in days (`settings.key`).
pub const SETTING_DUE_SOON_DAYS: &str = "due_soon_days";

/// Setting key storing the global default periodic review interval in days for newly created
/// projects (`settings.key`, `F-81`).
pub const SETTING_DEFAULT_REVIEW_INTERVAL_DAYS: &str = "default_review_interval_days";

/// Setting key storing the persisted appearance theme preference (`settings.key`, `F-82`).
pub const SETTING_THEME_PREFERENCE: &str = "theme_preference";

/// Setting key storing the global quick-entry shortcut specification (`settings.key`, `F-03`).
pub const SETTING_GLOBAL_QUICK_ENTRY_HOTKEY: &str = "global_quick_entry_hotkey";

/// Default global quick-entry shortcut when `settings.global_quick_entry_hotkey` is unset (`F-03`).
pub const DEFAULT_GLOBAL_QUICK_ENTRY_HOTKEY: &str = "Ctrl+Alt+Space";

/// Maximum allowed character length for a global quick-entry hotkey string (`F-03`).
pub const MAX_GLOBAL_HOTKEY_CHARS: usize = 64;

/// Setting key storing the default wall-clock times added to date-only defer / planned / due
/// input (`settings.key`), as a JSON object of `HH:MM` strings:
/// `{"defer":"00:00","planned":"00:00","due":"17:00"}`.
pub const SETTING_DEFAULT_SCHEDULE_TIMES: &str = "default_schedule_times";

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
        let value_json = days.to_string();
        upsert_setting(&self.conn, SETTING_DUE_SOON_DAYS, &value_json)?;
        Ok(days)
    }

    /// Reads the configured global default review interval in days for newly created projects from
    /// `settings.default_review_interval_days` (`F-81`).
    ///
    /// - Returns `Ok(Some(DEFAULT_REVIEW_INTERVAL_DAYS))` (`Some(7)`) when unset or malformed.
    /// - Returns `Ok(None)` when explicitly disabled (`"none"`, `"off"`, `"0"`, `0`, or `null`).
    /// - Returns `Ok(Some(days))` for valid values in `MIN_REVIEW_INTERVAL_DAYS..=MAX_REVIEW_INTERVAL_DAYS`.
    pub fn get_default_review_interval_days(&self) -> CoreResult<Option<u32>> {
        let raw = load_raw_setting(&self.conn, SETTING_DEFAULT_REVIEW_INTERVAL_DAYS)?;
        let Some(raw) = raw else {
            return Ok(Some(DEFAULT_REVIEW_INTERVAL_DAYS));
        };
        Ok(parse_default_review_interval_days_json(&raw)
            .unwrap_or(Some(DEFAULT_REVIEW_INTERVAL_DAYS)))
    }

    /// Persists the global default periodic review interval for newly created projects to
    /// `settings.default_review_interval_days` (`F-81`).
    ///
    /// - `Some(d)` validates `MIN_REVIEW_INTERVAL_DAYS <= d <= MAX_REVIEW_INTERVAL_DAYS` (`1..=365`),
    ///   returning [`CoreError::Validation`] if out of range.
    /// - `None` persists `"\"none\""` so new projects inherit periodic review disabled by default.
    pub fn set_default_review_interval_days(&mut self, days: Option<u32>) -> CoreResult<()> {
        let value_json = match days {
            Some(d) if (MIN_REVIEW_INTERVAL_DAYS..=MAX_REVIEW_INTERVAL_DAYS).contains(&d) => {
                d.to_string()
            }
            Some(d) => {
                return Err(CoreError::Validation(format!(
                    "default_review_interval_days must be between {MIN_REVIEW_INTERVAL_DAYS} and \
                     {MAX_REVIEW_INTERVAL_DAYS}, got {d}"
                )));
            }
            None => serde_json::to_string("none")?,
        };
        upsert_setting(
            &self.conn,
            SETTING_DEFAULT_REVIEW_INTERVAL_DAYS,
            &value_json,
        )
    }

    /// Reads the persisted application appearance theme preference from `settings.theme_preference`
    /// (`F-82`), falling back to [`ThemePreference::System`] when absent or unrecognized.
    pub fn get_theme_preference(&self) -> CoreResult<ThemePreference> {
        let raw = load_raw_setting(&self.conn, SETTING_THEME_PREFERENCE)?;
        let Some(raw) = raw else {
            return Ok(ThemePreference::System);
        };
        Ok(parse_theme_preference_json(&raw))
    }

    /// Persists the application appearance theme preference to `settings.theme_preference` (`F-82`).
    pub fn set_theme_preference(&mut self, pref: ThemePreference) -> CoreResult<()> {
        let value_json = serde_json::to_string(&pref)?;
        upsert_setting(&self.conn, SETTING_THEME_PREFERENCE, &value_json)
    }

    /// Reads the persisted global quick-entry shortcut from `settings.global_quick_entry_hotkey`
    /// (`F-03`).
    ///
    /// - Returns `Ok(Some(DEFAULT_GLOBAL_QUICK_ENTRY_HOTKEY.to_string()))` when unset.
    /// - Returns `Ok(None)` when explicitly disabled (`"disabled"`, `""`, or `null`).
    /// - Otherwise returns the trimmed shortcut specification `Ok(Some(spec))`.
    pub fn get_global_quick_entry_hotkey(&self) -> CoreResult<Option<String>> {
        let raw = load_raw_setting(&self.conn, SETTING_GLOBAL_QUICK_ENTRY_HOTKEY)?;
        let Some(raw) = raw else {
            return Ok(Some(DEFAULT_GLOBAL_QUICK_ENTRY_HOTKEY.to_string()));
        };
        Ok(parse_global_quick_entry_hotkey_json(&raw)
            .unwrap_or_else(|| Some(DEFAULT_GLOBAL_QUICK_ENTRY_HOTKEY.to_string())))
    }

    /// Persists the global quick-entry shortcut to `settings.global_quick_entry_hotkey` (`F-03`).
    ///
    /// - `Some(spec)` validates that the hotkey is non-empty, at most [`MAX_GLOBAL_HOTKEY_CHARS`]
    ///   characters, and consists of at least one unique modifier (`Ctrl`/`Alt`/`Shift`/`Win`/`Cmd`)
    ///   plus a single non-modifier primary key; invalid specs fail with [`CoreError::Validation`].
    /// - `None` persists `"\"disabled\""` to disable the global hotkey.
    pub fn set_global_quick_entry_hotkey(&mut self, hotkey: Option<&str>) -> CoreResult<()> {
        let value_json = match hotkey {
            Some(raw) => {
                let normalized = validate_and_normalize_global_hotkey(raw)?;
                serde_json::to_string(&normalized)?
            }
            None => serde_json::to_string("disabled")?,
        };
        upsert_setting(&self.conn, SETTING_GLOBAL_QUICK_ENTRY_HOTKEY, &value_json)
    }

    /// Reads the default wall-clock times for date-only defer / planned / due input from
    /// `settings.default_schedule_times`.
    ///
    /// Each entry falls back independently to its [`DefaultTimes::FACTORY`] value when the
    /// setting is absent, is not a JSON object, or holds a missing or malformed `HH:MM` string
    /// for that entry.
    pub fn get_default_times(&self) -> CoreResult<DefaultTimes> {
        let Some(raw) = load_raw_setting(&self.conn, SETTING_DEFAULT_SCHEDULE_TIMES)? else {
            return Ok(DefaultTimes::FACTORY);
        };
        Ok(parse_default_times_json(&raw))
    }

    /// Persists the default wall-clock times for date-only defer / planned / due input to
    /// `settings.default_schedule_times`.
    ///
    /// Only later date-only input is affected; stored schedule timestamps are never rewritten.
    pub fn set_default_times(&mut self, times: DefaultTimes) -> CoreResult<()> {
        let value_json = serde_json::to_string(&times)?;
        upsert_setting(&self.conn, SETTING_DEFAULT_SCHEDULE_TIMES, &value_json)
    }

    /// Reads an arbitrary string setting from `settings(key, value_json)`, unwrapping JSON-encoded
    /// string quotes when present and falling back to the raw stored string otherwise.
    pub fn get_setting_string(&self, key: &str) -> CoreResult<Option<String>> {
        let Some(raw) = load_raw_setting(&self.conn, key)? else {
            return Ok(None);
        };
        if let Ok(decoded) = serde_json::from_str::<String>(raw.trim()) {
            Ok(Some(decoded))
        } else {
            Ok(Some(raw))
        }
    }

    /// Persists an arbitrary string setting to `settings(key, value_json)` as a JSON string literal.
    pub fn set_setting_string(&mut self, key: &str, value: &str) -> CoreResult<()> {
        let value_json = serde_json::to_string(value)?;
        upsert_setting(&self.conn, key, &value_json)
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
    let Some(raw) = load_raw_setting(conn, SETTING_DUE_SOON_DAYS)? else {
        return Ok(DEFAULT_DUE_SOON_DAYS);
    };
    Ok(parse_due_soon_days_json(&raw).unwrap_or(DEFAULT_DUE_SOON_DAYS))
}

fn load_raw_setting(conn: &Connection, key: &str) -> CoreResult<Option<String>> {
    let raw: Option<String> = conn
        .query_row(
            "SELECT value_json FROM settings WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    Ok(raw)
}

fn upsert_setting(conn: &Connection, key: &str, value_json: &str) -> CoreResult<()> {
    let existing_modified: Option<String> = conn
        .query_row(
            "SELECT modified_at FROM settings WHERE key = ?1",
            [key],
            |row| row.get(0),
        )
        .optional()?;
    let next_modified = existing_modified
        .as_deref()
        .and_then(|raw| UtcTimestamp::parse(raw).ok())
        .map(|ts| ts.advance_monotonically())
        .unwrap_or_else(UtcTimestamp::now);
    conn.execute(
        "INSERT INTO settings (key, value_json, modified_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
            value_json = excluded.value_json,
            modified_at = excluded.modified_at",
        (key, value_json, next_modified.as_str()),
    )?;
    Ok(())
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

fn parse_default_review_interval_days_str(text: &str) -> Option<Option<u32>> {
    let trimmed = text.trim();
    if trimmed.eq_ignore_ascii_case("none") || trimmed.eq_ignore_ascii_case("off") || trimmed == "0"
    {
        return Some(None);
    }
    let value = trimmed.parse::<u64>().ok()?;
    let days = u32::try_from(value).ok()?;
    if (MIN_REVIEW_INTERVAL_DAYS..=MAX_REVIEW_INTERVAL_DAYS).contains(&days) {
        Some(Some(days))
    } else {
        None
    }
}

fn parse_default_review_interval_days_json(raw: &str) -> Option<Option<u32>> {
    let trimmed = raw.trim();
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Null) => Some(None),
        Ok(serde_json::Value::Number(num)) => {
            let value = num.as_u64()?;
            if value == 0 {
                return Some(None);
            }
            let days = u32::try_from(value).ok()?;
            if (MIN_REVIEW_INTERVAL_DAYS..=MAX_REVIEW_INTERVAL_DAYS).contains(&days) {
                Some(Some(days))
            } else {
                None
            }
        }
        Ok(serde_json::Value::String(text)) => parse_default_review_interval_days_str(&text),
        Ok(_) => None,
        Err(_) => parse_default_review_interval_days_str(trimmed),
    }
}

fn parse_theme_preference_json(raw: &str) -> ThemePreference {
    let trimmed = raw.trim();
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::String(text)) => ThemePreference::from_persisted_lossy(&text),
        Ok(_) => ThemePreference::System,
        Err(_) => ThemePreference::from_persisted_lossy(trimmed),
    }
}

fn parse_default_times_json(raw: &str) -> DefaultTimes {
    let Ok(serde_json::Value::Object(fields)) =
        serde_json::from_str::<serde_json::Value>(raw.trim())
    else {
        return DefaultTimes::FACTORY;
    };
    let mut times = DefaultTimes::FACTORY;
    for kind in ScheduleKind::ALL {
        let key = match kind {
            ScheduleKind::Defer => "defer",
            ScheduleKind::Planned => "planned",
            ScheduleKind::Due => "due",
        };
        if let Some(time) = fields
            .get(key)
            .and_then(serde_json::Value::as_str)
            .and_then(|text| TimeOfDay::parse(text).ok())
        {
            times = times.with_kind(kind, time);
        }
    }
    times
}

fn parse_global_quick_entry_hotkey_json(raw: &str) -> Option<Option<String>> {
    let trimmed = raw.trim();
    match serde_json::from_str::<serde_json::Value>(trimmed) {
        Ok(serde_json::Value::Null) => Some(None),
        Ok(serde_json::Value::String(text)) => {
            let spec = text.trim();
            if spec.is_empty() || spec.eq_ignore_ascii_case("disabled") {
                Some(None)
            } else {
                Some(Some(spec.to_string()))
            }
        }
        Ok(_) => None,
        Err(_) => {
            if trimmed.is_empty() || trimmed.eq_ignore_ascii_case("disabled") {
                Some(None)
            } else {
                Some(Some(trimmed.to_string()))
            }
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HotkeyModifier {
    Ctrl,
    Alt,
    Shift,
    Super,
}

fn classify_hotkey_modifier(token: &str) -> Option<HotkeyModifier> {
    if token.eq_ignore_ascii_case("ctrl") || token.eq_ignore_ascii_case("control") {
        Some(HotkeyModifier::Ctrl)
    } else if token.eq_ignore_ascii_case("alt") || token.eq_ignore_ascii_case("option") {
        Some(HotkeyModifier::Alt)
    } else if token.eq_ignore_ascii_case("shift") {
        Some(HotkeyModifier::Shift)
    } else if token.eq_ignore_ascii_case("win")
        || token.eq_ignore_ascii_case("cmd")
        || token.eq_ignore_ascii_case("command")
        || token.eq_ignore_ascii_case("super")
        || token.eq_ignore_ascii_case("meta")
    {
        Some(HotkeyModifier::Super)
    } else {
        None
    }
}

fn validate_and_normalize_global_hotkey(raw: &str) -> CoreResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Validation(
            "global_quick_entry_hotkey must not be empty; pass None to disable".to_string(),
        ));
    }
    if trimmed.chars().count() > MAX_GLOBAL_HOTKEY_CHARS {
        return Err(CoreError::Validation(format!(
            "global_quick_entry_hotkey must be at most {MAX_GLOBAL_HOTKEY_CHARS} characters"
        )));
    }
    if trimmed.chars().any(char::is_control) {
        return Err(CoreError::Validation(
            "global_quick_entry_hotkey must not contain control characters".to_string(),
        ));
    }

    let mut parts = Vec::new();
    for segment in trimmed.split('+') {
        let token = segment.trim();
        if token.is_empty() || token.chars().any(char::is_whitespace) {
            return Err(CoreError::Validation(format!(
                "invalid global_quick_entry_hotkey '{trimmed}': malformed key token"
            )));
        }
        parts.push(token);
    }

    if parts.len() < 2 {
        return Err(CoreError::Validation(format!(
            "invalid global_quick_entry_hotkey '{trimmed}': must include at least one modifier \
             (Ctrl/Alt/Shift/Win/Cmd) and a primary key"
        )));
    }

    let (modifiers, primary_key) = (&parts[..parts.len() - 1], parts[parts.len() - 1]);
    let mut seen_modifiers = Vec::with_capacity(modifiers.len());
    for modifier in modifiers {
        let Some(kind) = classify_hotkey_modifier(modifier) else {
            return Err(CoreError::Validation(format!(
                "invalid global_quick_entry_hotkey '{trimmed}': unknown modifier '{modifier}'"
            )));
        };
        if seen_modifiers.contains(&kind) {
            return Err(CoreError::Validation(format!(
                "invalid global_quick_entry_hotkey '{trimmed}': duplicate modifier '{modifier}'"
            )));
        }
        seen_modifiers.push(kind);
    }

    if classify_hotkey_modifier(primary_key).is_some() {
        return Err(CoreError::Validation(format!(
            "invalid global_quick_entry_hotkey '{trimmed}': missing non-modifier primary key"
        )));
    }

    Ok(parts.join("+"))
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
