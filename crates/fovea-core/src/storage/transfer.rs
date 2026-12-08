//! Whole-workspace JSON export (`F-70`) and import-merge (`F-71`).
//!
//! # File format
//!
//! An export is a single JSON object whose top level carries `schema_version` and `exported_at`
//! followed by one array per core table (`folders`, `projects`, `tasks`, `tags`, `task_tags`,
//! `perspectives`, `settings`). Every record mirrors its SQLite row column-for-column in
//! `snake_case`, **including soft-deleted tombstones**, so that importing a snapshot can never
//! resurrect a record that was deleted after the snapshot was taken.
//!
//! # Merge semantics
//!
//! Import merges by primary key (`id`, or `key` for `settings`): a record absent locally is
//! inserted, a record whose incoming `modified_at` is strictly newer replaces the local row, and
//! anything else keeps the local row untouched. After merging, dangling references are repaired
//! exactly as the requirements document specifies (see [`ImportRepairStats`]). The whole import
//! runs inside one `IMMEDIATE` transaction, so a rejected file leaves the database unchanged.

mod merge;

use std::fs;
use std::io::Write;
use std::path::{Path, PathBuf};
use std::str::FromStr;

use rusqlite::{Connection, TransactionBehavior, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{
    FloatingLocalDateTime, OrderMode, ProjectStatus, ProjectType, SortOrder, TagStatus,
    UtcTimestamp,
};
use crate::error::{CoreError, CoreResult};
use crate::storage::helpers::{
    parse_bool_col, parse_opt_local_dt_col, parse_opt_u32_col, parse_opt_utc_col,
    parse_opt_uuid_col, parse_utc_col, parse_uuid_col,
};
use crate::storage::{SCHEMA_VERSION, Storage, TempBackupGuard};

/// Exported `folders` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct FolderRecord {
    pub id: Uuid,
    pub title: String,
    pub parent_folder_id: Option<Uuid>,
    pub sort_key: String,
    pub created_at: UtcTimestamp,
    pub modified_at: UtcTimestamp,
    pub deleted_at: Option<UtcTimestamp>,
}

/// Exported `projects` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProjectRecord {
    pub id: Uuid,
    pub title: String,
    pub note: Option<String>,
    pub folder_id: Option<Uuid>,
    pub sort_key: String,
    pub project_type: ProjectType,
    pub status: ProjectStatus,
    pub defer_at: Option<FloatingLocalDateTime>,
    /// Added in schema version 3; absent in older exports.
    #[serde(default)]
    pub planned_at: Option<FloatingLocalDateTime>,
    pub due_at: Option<FloatingLocalDateTime>,
    pub flagged: bool,
    /// Added in schema version 2; absent in older exports.
    #[serde(default)]
    pub auto_complete: bool,
    pub review_interval_days: Option<u32>,
    pub last_reviewed_at: Option<UtcTimestamp>,
    /// Explicit next review override. Added in schema version 3; absent in older exports.
    #[serde(default)]
    pub next_review_at: Option<UtcTimestamp>,
    pub completed_at: Option<UtcTimestamp>,
    pub dropped_at: Option<UtcTimestamp>,
    pub created_at: UtcTimestamp,
    pub modified_at: UtcTimestamp,
    pub deleted_at: Option<UtcTimestamp>,
}

/// Exported `tasks` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskRecord {
    pub id: Uuid,
    pub title: String,
    pub note: Option<String>,
    pub project_id: Option<Uuid>,
    pub parent_task_id: Option<Uuid>,
    pub order_mode: OrderMode,
    pub sort_key: String,
    pub defer_at: Option<FloatingLocalDateTime>,
    /// Added in schema version 3; absent in older exports.
    #[serde(default)]
    pub planned_at: Option<FloatingLocalDateTime>,
    pub due_at: Option<FloatingLocalDateTime>,
    pub flagged: bool,
    pub estimated_minutes: Option<u32>,
    /// Persisted repeat rule text exactly as stored, so the round trip is byte-for-byte lossless.
    pub repeat_rule: Option<String>,
    /// Per-task reminder offset configuration JSON. Added in schema version 3; absent in older exports.
    #[serde(default)]
    pub notification_offsets_json: Option<String>,
    /// Repeat-series lineage pointer. Added in schema version 2; absent in older exports.
    #[serde(default)]
    pub spawned_next_task_id: Option<Uuid>,
    pub completed_at: Option<UtcTimestamp>,
    pub dropped_at: Option<UtcTimestamp>,
    pub created_at: UtcTimestamp,
    pub modified_at: UtcTimestamp,
    pub deleted_at: Option<UtcTimestamp>,
}

/// Exported `tags` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TagRecord {
    pub id: Uuid,
    pub title: String,
    pub sort_key: String,
    pub parent_tag_id: Option<Uuid>,
    pub status: TagStatus,
    /// Mutually exclusive child tag group toggle. Added in schema version 3; absent in older exports.
    #[serde(default)]
    pub children_mutually_exclusive: bool,
    pub created_at: UtcTimestamp,
    pub modified_at: UtcTimestamp,
    pub deleted_at: Option<UtcTimestamp>,
}

/// Exported `task_tags` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct TaskTagRecord {
    pub id: Uuid,
    pub task_id: Uuid,
    pub tag_id: Uuid,
    pub sort_key: String,
    pub created_at: UtcTimestamp,
    pub modified_at: UtcTimestamp,
    pub deleted_at: Option<UtcTimestamp>,
}

/// Exported `perspectives` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct PerspectiveRecord {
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

/// Exported `settings` row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct SettingRecord {
    pub key: String,
    pub value_json: String,
    pub modified_at: UtcTimestamp,
}

/// Complete workspace snapshot as written to and read from an export file.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ExportDocument {
    /// SQLite schema version the snapshot was taken at ([`SCHEMA_VERSION`]).
    pub schema_version: u32,
    /// UTC instant at which the snapshot was taken.
    pub exported_at: UtcTimestamp,
    /// Version of `fovea-core` that produced the file (informational only).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub app_version: Option<String>,
    #[serde(default)]
    pub folders: Vec<FolderRecord>,
    #[serde(default)]
    pub projects: Vec<ProjectRecord>,
    #[serde(default)]
    pub tasks: Vec<TaskRecord>,
    #[serde(default)]
    pub tags: Vec<TagRecord>,
    #[serde(default)]
    pub task_tags: Vec<TaskTagRecord>,
    #[serde(default)]
    pub perspectives: Vec<PerspectiveRecord>,
    #[serde(default)]
    pub settings: Vec<SettingRecord>,
}

impl ExportDocument {
    /// Parses and structurally validates an export file's JSON text.
    pub fn from_json(json: &str) -> CoreResult<Self> {
        Ok(serde_json::from_str(json)?)
    }

    /// Serializes this snapshot as human-readable, indented JSON.
    pub fn to_json(&self) -> CoreResult<String> {
        Ok(serde_json::to_string_pretty(self)?)
    }

    /// Total number of records across all seven tables (tombstones included).
    pub fn record_count(&self) -> usize {
        self.folders.len()
            + self.projects.len()
            + self.tasks.len()
            + self.tags.len()
            + self.task_tags.len()
            + self.perspectives.len()
            + self.settings.len()
    }
}

/// Outcome of writing an export file with [`Storage::export_json_to_file`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ExportSummary {
    pub path: PathBuf,
    pub schema_version: u32,
    pub exported_at: UtcTimestamp,
    /// Total records written across all tables (tombstones included).
    pub record_count: usize,
    pub bytes_written: u64,
}

/// Per-table merge counters reported by an import.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportTableStats {
    /// Incoming records that did not exist locally and were inserted.
    pub inserted: usize,
    /// Incoming records strictly newer than the local row, which they replaced.
    pub updated: usize,
    /// Incoming records ignored because the local row is identical or newer.
    pub unchanged: usize,
}

impl ImportTableStats {
    /// Number of incoming records that changed the local database.
    pub const fn applied(&self) -> usize {
        self.inserted + self.updated
    }
}

/// Counters for the post-merge dangling-reference repairs.
///
/// Counts cover records visible to the user (non-deleted rows) unless stated otherwise.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportRepairStats {
    /// Tasks whose project was missing or deleted and that fell back to the Inbox.
    pub tasks_moved_to_inbox: usize,
    /// Tasks whose parent was missing, deleted, or in another project and that became top-level.
    pub tasks_promoted_to_top_level: usize,
    /// Projects whose folder was missing or deleted and that moved to the root level.
    pub projects_promoted_to_root: usize,
    /// Folders whose parent folder was missing or deleted and that moved to the root level.
    pub folders_promoted_to_root: usize,
    /// Tags whose parent tag was missing or deleted and that moved to the root level.
    pub tags_promoted_to_root: usize,
    /// Active tags folded into an older active tag carrying the identical title.
    pub tags_merged_by_title: usize,
    /// Parent links cleared to break a folder, tag, or subtask cycle produced by the merge.
    pub hierarchy_cycles_broken: usize,
    /// Task-tag links soft-deleted because their task or tag is deleted.
    pub task_tags_soft_deleted: usize,
    /// Redundant active links for the same task and tag that were soft-deleted.
    pub task_tags_deduplicated: usize,
    /// Incoming task-tag links (tombstones included) ignored because their task or tag does not
    /// exist anywhere.
    pub task_tags_discarded: usize,
}

impl ImportRepairStats {
    /// Total number of repairs performed.
    pub const fn total(&self) -> usize {
        self.tasks_moved_to_inbox
            + self.tasks_promoted_to_top_level
            + self.projects_promoted_to_root
            + self.folders_promoted_to_root
            + self.tags_promoted_to_root
            + self.tags_merged_by_title
            + self.hierarchy_cycles_broken
            + self.task_tags_soft_deleted
            + self.task_tags_deduplicated
            + self.task_tags_discarded
    }
}

/// Result of a successful import-merge.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ImportReport {
    /// `schema_version` declared by the imported file.
    pub source_schema_version: u32,
    /// `exported_at` declared by the imported file.
    pub source_exported_at: UtcTimestamp,
    pub folders: ImportTableStats,
    pub projects: ImportTableStats,
    pub tasks: ImportTableStats,
    pub tags: ImportTableStats,
    pub task_tags: ImportTableStats,
    pub perspectives: ImportTableStats,
    pub settings: ImportTableStats,
    pub repairs: ImportRepairStats,
}

impl ImportReport {
    fn tables(&self) -> [&ImportTableStats; 7] {
        [
            &self.folders,
            &self.projects,
            &self.tasks,
            &self.tags,
            &self.task_tags,
            &self.perspectives,
            &self.settings,
        ]
    }

    /// Total incoming records inserted across all tables.
    pub fn total_inserted(&self) -> usize {
        self.tables().iter().map(|t| t.inserted).sum()
    }

    /// Total incoming records that replaced an older local row across all tables.
    pub fn total_updated(&self) -> usize {
        self.tables().iter().map(|t| t.updated).sum()
    }

    /// Total incoming records ignored because the local row is identical or newer.
    pub fn total_unchanged(&self) -> usize {
        self.tables().iter().map(|t| t.unchanged).sum()
    }

    /// Returns `true` when the import left the database exactly as it was.
    pub fn is_noop(&self) -> bool {
        self.total_inserted() == 0 && self.total_updated() == 0 && self.repairs.total() == 0
    }
}

impl Storage {
    /// Captures a consistent snapshot of the entire workspace (`F-70`), tombstones included.
    ///
    /// All seven tables are read inside a single read transaction, so the snapshot is internally
    /// consistent even while another connection is writing to the WAL database.
    pub fn export_document(&self) -> CoreResult<ExportDocument> {
        let tx = self.conn.unchecked_transaction()?;
        let document = read_document(&tx, UtcTimestamp::now())?;
        tx.finish()?;
        Ok(document)
    }

    /// Exports the entire workspace as indented JSON text (`F-70`).
    pub fn export_json(&self) -> CoreResult<String> {
        self.export_document()?.to_json()
    }

    /// Exports the entire workspace to a JSON file at `destination` (`F-70`).
    ///
    /// Writes to a same-directory temporary file first and atomically renames it over
    /// `destination`, so a crash or full disk never leaves a truncated export behind. Missing
    /// parent directories are created automatically.
    pub fn export_json_to_file(&self, destination: impl AsRef<Path>) -> CoreResult<ExportSummary> {
        let dest_path = destination.as_ref();
        if dest_path.file_name().is_none() {
            return Err(CoreError::Validation(format!(
                "export destination path '{}' must include a file name",
                dest_path.display()
            )));
        }
        let parent = dest_path.parent().filter(|p| !p.as_os_str().is_empty());
        if let Some(parent) = parent {
            fs::create_dir_all(parent)?;
        }

        let document = self.export_document()?;
        let json = document.to_json()?;

        let tmp_name = format!(".fovea-export-{}.tmp", Uuid::new_v4().simple());
        let tmp_path = match parent {
            Some(parent) => parent.join(tmp_name),
            None => PathBuf::from(tmp_name),
        };
        let mut tmp_guard = TempBackupGuard::new(tmp_path.clone());
        {
            let mut file = fs::File::create(&tmp_path)?;
            file.write_all(json.as_bytes())?;
            file.sync_all()?;
        }
        fs::rename(&tmp_path, dest_path)?;
        tmp_guard.disarm();

        Ok(ExportSummary {
            path: dest_path.to_path_buf(),
            schema_version: document.schema_version,
            exported_at: document.exported_at.clone(),
            record_count: document.record_count(),
            bytes_written: json.len() as u64,
        })
    }

    /// Merges `incoming` into the local database (`F-71`) using the current UTC clock for any
    /// repaired rows. See [`Storage::import_document_at`].
    pub fn import_document(&mut self, incoming: &ExportDocument) -> CoreResult<ImportReport> {
        self.import_document_at(incoming, UtcTimestamp::now())
    }

    /// Merges `incoming` into the local database (`F-71`), stamping rows changed by a repair with
    /// `now` (or 1 ms past their previous `modified_at`, whichever is later).
    ///
    /// Records merge by `id` with the newer `modified_at` winning; afterwards dangling references
    /// are repaired:
    ///
    /// - a task whose project is missing or deleted falls back to the Inbox;
    /// - a task whose parent is missing, deleted, or in another project becomes a top-level task
    ///   of its own project;
    /// - a project, folder, or tag whose parent is missing or deleted moves to the root level;
    /// - a task-tag link whose task or tag is deleted is soft-deleted, and one whose task or tag
    ///   does not exist at all is ignored.
    ///
    /// Two further repairs keep the merged data loadable: active tags sharing a title collapse
    /// into the oldest one (their task links follow), and parent cycles created by conflicting
    /// moves are broken at the most recently modified member.
    ///
    /// Fails with [`CoreError::Validation`] when the file was written by a newer schema version
    /// or contains structurally invalid records. Any failure rolls the whole import back.
    pub fn import_document_at(
        &mut self,
        incoming: &ExportDocument,
        now: UtcTimestamp,
    ) -> CoreResult<ImportReport> {
        ensure_supported_schema_version(incoming.schema_version)?;

        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;
        let local = read_document(&tx, now.clone())?;
        let plan = merge::plan_merge(local, incoming, &now)?;
        // Merged rows are written in table order, so a row may briefly point at a parent that is
        // inserted later. The plan is already reference-complete; SQLite re-checks at commit.
        tx.execute_batch("PRAGMA defer_foreign_keys = ON;")?;
        apply_plan(&tx, &plan)?;
        tx.commit()?;
        Ok(plan.report)
    }

    /// Parses `json` as an export file and merges it into the local database (`F-71`).
    pub fn import_json(&mut self, json: &str) -> CoreResult<ImportReport> {
        let document = ExportDocument::from_json(json)?;
        self.import_document(&document)
    }

    /// Reads the export file at `source` and merges it into the local database (`F-71`).
    pub fn import_json_from_file(&mut self, source: impl AsRef<Path>) -> CoreResult<ImportReport> {
        let json = fs::read_to_string(source.as_ref())?;
        self.import_json(&json)
    }
}

fn ensure_supported_schema_version(version: u32) -> CoreResult<()> {
    if version == 0 {
        return Err(CoreError::Validation(
            "import file declares an invalid schema_version 0".to_string(),
        ));
    }
    if version > SCHEMA_VERSION {
        return Err(CoreError::Validation(format!(
            "import file schema_version {version} is newer than supported version \
             {SCHEMA_VERSION}; update Fovea before importing it"
        )));
    }
    Ok(())
}

fn decode_enum<T>(raw: &str) -> CoreResult<T>
where
    T: FromStr<Err = CoreError>,
{
    T::from_str(raw).map_err(|err| CoreError::Storage(err.to_string()))
}

/// Reads every row of all seven tables through `conn`. Callers needing a consistent snapshot
/// must invoke this inside a transaction.
fn read_document(conn: &Connection, exported_at: UtcTimestamp) -> CoreResult<ExportDocument> {
    Ok(ExportDocument {
        schema_version: SCHEMA_VERSION,
        exported_at,
        app_version: Some(env!("CARGO_PKG_VERSION").to_string()),
        folders: read_folders(conn)?,
        projects: read_projects(conn)?,
        tasks: read_tasks(conn)?,
        tags: read_tags(conn)?,
        task_tags: read_task_tags(conn)?,
        perspectives: read_perspectives(conn)?,
        settings: read_settings(conn)?,
    })
}

fn read_folders(conn: &Connection) -> CoreResult<Vec<FolderRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, parent_folder_id, sort_key, created_at, modified_at, deleted_at
         FROM folders
         ORDER BY created_at ASC, id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        records.push(FolderRecord {
            id: parse_uuid_col(row.get(0)?, "folders.id")?,
            title: row.get(1)?,
            parent_folder_id: parse_opt_uuid_col(row.get(2)?, "folders.parent_folder_id")?,
            sort_key: row.get(3)?,
            created_at: parse_utc_col(row.get(4)?, "folders.created_at")?,
            modified_at: parse_utc_col(row.get(5)?, "folders.modified_at")?,
            deleted_at: parse_opt_utc_col(row.get(6)?, "folders.deleted_at")?,
        });
    }
    Ok(records)
}

fn read_projects(conn: &Connection) -> CoreResult<Vec<ProjectRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, note, folder_id, sort_key, project_type, status, defer_at, planned_at,
                due_at, flagged, auto_complete, review_interval_days, last_reviewed_at,
                next_review_at, completed_at, dropped_at, created_at, modified_at, deleted_at
         FROM projects
         ORDER BY created_at ASC, id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let project_type: String = row.get(5)?;
        let status: String = row.get(6)?;
        records.push(ProjectRecord {
            id: parse_uuid_col(row.get(0)?, "projects.id")?,
            title: row.get(1)?,
            note: row.get(2)?,
            folder_id: parse_opt_uuid_col(row.get(3)?, "projects.folder_id")?,
            sort_key: row.get(4)?,
            project_type: decode_enum(&project_type)?,
            status: decode_enum(&status)?,
            defer_at: parse_opt_local_dt_col(row.get(7)?, "projects.defer_at")?,
            planned_at: parse_opt_local_dt_col(row.get(8)?, "projects.planned_at")?,
            due_at: parse_opt_local_dt_col(row.get(9)?, "projects.due_at")?,
            flagged: parse_bool_col(row.get(10)?, "projects.flagged")?,
            auto_complete: parse_bool_col(row.get(11)?, "projects.auto_complete")?,
            review_interval_days: parse_opt_u32_col(row.get(12)?, "projects.review_interval_days")?,
            last_reviewed_at: parse_opt_utc_col(row.get(13)?, "projects.last_reviewed_at")?,
            next_review_at: parse_opt_utc_col(row.get(14)?, "projects.next_review_at")?,
            completed_at: parse_opt_utc_col(row.get(15)?, "projects.completed_at")?,
            dropped_at: parse_opt_utc_col(row.get(16)?, "projects.dropped_at")?,
            created_at: parse_utc_col(row.get(17)?, "projects.created_at")?,
            modified_at: parse_utc_col(row.get(18)?, "projects.modified_at")?,
            deleted_at: parse_opt_utc_col(row.get(19)?, "projects.deleted_at")?,
        });
    }
    Ok(records)
}

fn read_tasks(conn: &Connection) -> CoreResult<Vec<TaskRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, note, project_id, parent_task_id, order_mode, sort_key, defer_at,
                planned_at, due_at, flagged, estimated_minutes, repeat_rule,
                notification_offsets_json, spawned_next_task_id, completed_at, dropped_at,
                created_at, modified_at, deleted_at
         FROM tasks
         ORDER BY created_at ASC, id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let order_mode: String = row.get(5)?;
        records.push(TaskRecord {
            id: parse_uuid_col(row.get(0)?, "tasks.id")?,
            title: row.get(1)?,
            note: row.get(2)?,
            project_id: parse_opt_uuid_col(row.get(3)?, "tasks.project_id")?,
            parent_task_id: parse_opt_uuid_col(row.get(4)?, "tasks.parent_task_id")?,
            order_mode: decode_enum(&order_mode)?,
            sort_key: row.get(6)?,
            defer_at: parse_opt_local_dt_col(row.get(7)?, "tasks.defer_at")?,
            planned_at: parse_opt_local_dt_col(row.get(8)?, "tasks.planned_at")?,
            due_at: parse_opt_local_dt_col(row.get(9)?, "tasks.due_at")?,
            flagged: parse_bool_col(row.get(10)?, "tasks.flagged")?,
            estimated_minutes: parse_opt_u32_col(row.get(11)?, "tasks.estimated_minutes")?,
            repeat_rule: row.get(12)?,
            notification_offsets_json: row.get(13)?,
            spawned_next_task_id: parse_opt_uuid_col(row.get(14)?, "tasks.spawned_next_task_id")?,
            completed_at: parse_opt_utc_col(row.get(15)?, "tasks.completed_at")?,
            dropped_at: parse_opt_utc_col(row.get(16)?, "tasks.dropped_at")?,
            created_at: parse_utc_col(row.get(17)?, "tasks.created_at")?,
            modified_at: parse_utc_col(row.get(18)?, "tasks.modified_at")?,
            deleted_at: parse_opt_utc_col(row.get(19)?, "tasks.deleted_at")?,
        });
    }
    Ok(records)
}

fn read_tags(conn: &Connection) -> CoreResult<Vec<TagRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, sort_key, parent_tag_id, status, children_mutually_exclusive,
                created_at, modified_at, deleted_at
         FROM tags
         ORDER BY created_at ASC, id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let status: String = row.get(4)?;
        records.push(TagRecord {
            id: parse_uuid_col(row.get(0)?, "tags.id")?,
            title: row.get(1)?,
            sort_key: row.get(2)?,
            parent_tag_id: parse_opt_uuid_col(row.get(3)?, "tags.parent_tag_id")?,
            status: decode_enum(&status)?,
            children_mutually_exclusive: parse_bool_col(
                row.get(5)?,
                "tags.children_mutually_exclusive",
            )?,
            created_at: parse_utc_col(row.get(6)?, "tags.created_at")?,
            modified_at: parse_utc_col(row.get(7)?, "tags.modified_at")?,
            deleted_at: parse_opt_utc_col(row.get(8)?, "tags.deleted_at")?,
        });
    }
    Ok(records)
}

fn read_task_tags(conn: &Connection) -> CoreResult<Vec<TaskTagRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, task_id, tag_id, sort_key, created_at, modified_at, deleted_at
         FROM task_tags
         ORDER BY created_at ASC, id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        records.push(TaskTagRecord {
            id: parse_uuid_col(row.get(0)?, "task_tags.id")?,
            task_id: parse_uuid_col(row.get(1)?, "task_tags.task_id")?,
            tag_id: parse_uuid_col(row.get(2)?, "task_tags.tag_id")?,
            sort_key: row.get(3)?,
            created_at: parse_utc_col(row.get(4)?, "task_tags.created_at")?,
            modified_at: parse_utc_col(row.get(5)?, "task_tags.modified_at")?,
            deleted_at: parse_opt_utc_col(row.get(6)?, "task_tags.deleted_at")?,
        });
    }
    Ok(records)
}

fn read_perspectives(conn: &Connection) -> CoreResult<Vec<PerspectiveRecord>> {
    let mut stmt = conn.prepare(
        "SELECT id, title, icon, sort_key, filter_rules_json, group_by, sort_by, sort_order,
                created_at, modified_at, deleted_at
         FROM perspectives
         ORDER BY created_at ASC, id ASC",
    )?;
    let mut rows = stmt.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        let sort_order: String = row.get(7)?;
        records.push(PerspectiveRecord {
            id: parse_uuid_col(row.get(0)?, "perspectives.id")?,
            title: row.get(1)?,
            icon: row.get(2)?,
            sort_key: row.get(3)?,
            filter_rules_json: row.get(4)?,
            group_by: row.get(5)?,
            sort_by: row.get(6)?,
            sort_order: decode_enum(&sort_order)?,
            created_at: parse_utc_col(row.get(8)?, "perspectives.created_at")?,
            modified_at: parse_utc_col(row.get(9)?, "perspectives.modified_at")?,
            deleted_at: parse_opt_utc_col(row.get(10)?, "perspectives.deleted_at")?,
        });
    }
    Ok(records)
}

fn read_settings(conn: &Connection) -> CoreResult<Vec<SettingRecord>> {
    let mut stmt =
        conn.prepare("SELECT key, value_json, modified_at FROM settings ORDER BY key ASC")?;
    let mut rows = stmt.query([])?;
    let mut records = Vec::new();
    while let Some(row) = rows.next()? {
        records.push(SettingRecord {
            key: row.get(0)?,
            value_json: row.get(1)?,
            modified_at: parse_utc_col(row.get(2)?, "settings.modified_at")?,
        });
    }
    Ok(records)
}

fn opt_id(id: Option<Uuid>) -> Option<String> {
    id.map(|id| id.to_string())
}

fn opt_utc(ts: &Option<UtcTimestamp>) -> Option<&str> {
    ts.as_ref().map(UtcTimestamp::as_str)
}

fn opt_local(dt: &Option<FloatingLocalDateTime>) -> Option<&str> {
    dt.as_ref().map(FloatingLocalDateTime::as_str)
}

/// Writes every row of `plan` with full-column upserts.
fn apply_plan(conn: &Connection, plan: &merge::MergePlan) -> CoreResult<()> {
    // `tags.title` and `task_tags (task_id, tag_id)` are unique among non-deleted rows. The plan's
    // final state satisfies both, but writing it row by row could collide transiently (e.g. two
    // tags swapping titles). Parking every row about to be rewritten outside the partial indexes
    // first makes the write order irrelevant.
    {
        let mut park_tag = conn.prepare(
            "UPDATE tags SET deleted_at = COALESCE(deleted_at, modified_at) WHERE id = ?1",
        )?;
        for tag in &plan.tags {
            park_tag.execute([tag.id.to_string()])?;
        }
        let mut park_link = conn.prepare(
            "UPDATE task_tags SET deleted_at = COALESCE(deleted_at, modified_at) WHERE id = ?1",
        )?;
        for link in &plan.task_tags {
            park_link.execute([link.id.to_string()])?;
        }
    }

    let mut stmt = conn.prepare(
        "INSERT INTO folders (
            id, title, parent_folder_id, sort_key, created_at, modified_at, deleted_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET
            title = excluded.title,
            parent_folder_id = excluded.parent_folder_id,
            sort_key = excluded.sort_key,
            created_at = excluded.created_at,
            modified_at = excluded.modified_at,
            deleted_at = excluded.deleted_at",
    )?;
    for folder in &plan.folders {
        stmt.execute(params![
            folder.id.to_string(),
            folder.title,
            opt_id(folder.parent_folder_id),
            folder.sort_key,
            folder.created_at.as_str(),
            folder.modified_at.as_str(),
            opt_utc(&folder.deleted_at),
        ])?;
    }

    let mut stmt = conn.prepare(
        "INSERT INTO projects (
            id, title, note, folder_id, sort_key, project_type, status, defer_at, planned_at,
            due_at, flagged, auto_complete, review_interval_days, last_reviewed_at,
            next_review_at, completed_at, dropped_at, created_at, modified_at, deleted_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
         ON CONFLICT(id) DO UPDATE SET
            title = excluded.title,
            note = excluded.note,
            folder_id = excluded.folder_id,
            sort_key = excluded.sort_key,
            project_type = excluded.project_type,
            status = excluded.status,
            defer_at = excluded.defer_at,
            planned_at = excluded.planned_at,
            due_at = excluded.due_at,
            flagged = excluded.flagged,
            auto_complete = excluded.auto_complete,
            review_interval_days = excluded.review_interval_days,
            last_reviewed_at = excluded.last_reviewed_at,
            next_review_at = excluded.next_review_at,
            completed_at = excluded.completed_at,
            dropped_at = excluded.dropped_at,
            created_at = excluded.created_at,
            modified_at = excluded.modified_at,
            deleted_at = excluded.deleted_at",
    )?;
    for project in &plan.projects {
        stmt.execute(params![
            project.id.to_string(),
            project.title,
            project.note,
            opt_id(project.folder_id),
            project.sort_key,
            project.project_type.as_str(),
            project.status.as_str(),
            opt_local(&project.defer_at),
            opt_local(&project.planned_at),
            opt_local(&project.due_at),
            project.flagged,
            project.auto_complete,
            project.review_interval_days,
            opt_utc(&project.last_reviewed_at),
            opt_utc(&project.next_review_at),
            opt_utc(&project.completed_at),
            opt_utc(&project.dropped_at),
            project.created_at.as_str(),
            project.modified_at.as_str(),
            opt_utc(&project.deleted_at),
        ])?;
    }

    let mut stmt = conn.prepare(
        "INSERT INTO tasks (
            id, title, note, project_id, parent_task_id, order_mode, sort_key, defer_at,
            planned_at, due_at, flagged, estimated_minutes, repeat_rule,
            notification_offsets_json, spawned_next_task_id, completed_at, dropped_at,
            created_at, modified_at, deleted_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11, ?12, ?13, ?14, ?15, ?16, ?17, ?18, ?19, ?20)
         ON CONFLICT(id) DO UPDATE SET
            title = excluded.title,
            note = excluded.note,
            project_id = excluded.project_id,
            parent_task_id = excluded.parent_task_id,
            order_mode = excluded.order_mode,
            sort_key = excluded.sort_key,
            defer_at = excluded.defer_at,
            planned_at = excluded.planned_at,
            due_at = excluded.due_at,
            flagged = excluded.flagged,
            estimated_minutes = excluded.estimated_minutes,
            repeat_rule = excluded.repeat_rule,
            notification_offsets_json = excluded.notification_offsets_json,
            spawned_next_task_id = excluded.spawned_next_task_id,
            completed_at = excluded.completed_at,
            dropped_at = excluded.dropped_at,
            created_at = excluded.created_at,
            modified_at = excluded.modified_at,
            deleted_at = excluded.deleted_at",
    )?;
    for task in &plan.tasks {
        stmt.execute(params![
            task.id.to_string(),
            task.title,
            task.note,
            opt_id(task.project_id),
            opt_id(task.parent_task_id),
            task.order_mode.as_str(),
            task.sort_key,
            opt_local(&task.defer_at),
            opt_local(&task.planned_at),
            opt_local(&task.due_at),
            task.flagged,
            task.estimated_minutes,
            task.repeat_rule,
            task.notification_offsets_json,
            opt_id(task.spawned_next_task_id),
            opt_utc(&task.completed_at),
            opt_utc(&task.dropped_at),
            task.created_at.as_str(),
            task.modified_at.as_str(),
            opt_utc(&task.deleted_at),
        ])?;
    }

    let mut stmt = conn.prepare(
        "INSERT INTO tags (
            id, title, sort_key, parent_tag_id, status, children_mutually_exclusive,
            created_at, modified_at, deleted_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)
         ON CONFLICT(id) DO UPDATE SET
            title = excluded.title,
            sort_key = excluded.sort_key,
            parent_tag_id = excluded.parent_tag_id,
            status = excluded.status,
            children_mutually_exclusive = excluded.children_mutually_exclusive,
            created_at = excluded.created_at,
            modified_at = excluded.modified_at,
            deleted_at = excluded.deleted_at",
    )?;
    for tag in &plan.tags {
        stmt.execute(params![
            tag.id.to_string(),
            tag.title,
            tag.sort_key,
            opt_id(tag.parent_tag_id),
            tag.status.as_str(),
            tag.children_mutually_exclusive,
            tag.created_at.as_str(),
            tag.modified_at.as_str(),
            opt_utc(&tag.deleted_at),
        ])?;
    }

    let mut stmt = conn.prepare(
        "INSERT INTO task_tags (
            id, task_id, tag_id, sort_key, created_at, modified_at, deleted_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)
         ON CONFLICT(id) DO UPDATE SET
            task_id = excluded.task_id,
            tag_id = excluded.tag_id,
            sort_key = excluded.sort_key,
            created_at = excluded.created_at,
            modified_at = excluded.modified_at,
            deleted_at = excluded.deleted_at",
    )?;
    for link in &plan.task_tags {
        stmt.execute(params![
            link.id.to_string(),
            link.task_id.to_string(),
            link.tag_id.to_string(),
            link.sort_key,
            link.created_at.as_str(),
            link.modified_at.as_str(),
            opt_utc(&link.deleted_at),
        ])?;
    }

    let mut stmt = conn.prepare(
        "INSERT INTO perspectives (
            id, title, icon, sort_key, filter_rules_json, group_by, sort_by, sort_order,
            created_at, modified_at, deleted_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)
         ON CONFLICT(id) DO UPDATE SET
            title = excluded.title,
            icon = excluded.icon,
            sort_key = excluded.sort_key,
            filter_rules_json = excluded.filter_rules_json,
            group_by = excluded.group_by,
            sort_by = excluded.sort_by,
            sort_order = excluded.sort_order,
            created_at = excluded.created_at,
            modified_at = excluded.modified_at,
            deleted_at = excluded.deleted_at",
    )?;
    for perspective in &plan.perspectives {
        stmt.execute(params![
            perspective.id.to_string(),
            perspective.title,
            perspective.icon,
            perspective.sort_key,
            perspective.filter_rules_json,
            perspective.group_by,
            perspective.sort_by,
            perspective.sort_order.as_str(),
            perspective.created_at.as_str(),
            perspective.modified_at.as_str(),
            opt_utc(&perspective.deleted_at),
        ])?;
    }

    let mut stmt = conn.prepare(
        "INSERT INTO settings (key, value_json, modified_at)
         VALUES (?1, ?2, ?3)
         ON CONFLICT(key) DO UPDATE SET
            value_json = excluded.value_json,
            modified_at = excluded.modified_at",
    )?;
    for setting in &plan.settings {
        stmt.execute(params![
            setting.key,
            setting.value_json,
            setting.modified_at.as_str(),
        ])?;
    }

    Ok(())
}
