//! Transactional, idempotent, lossless snapshot capture and restoration primitives for global
//! Undo / Redo (`OPT-01`).
//!
//! Every restoration helper runs inside a single SQLite transaction, preserves original primary
//! keys (`id`) and `created_at` timestamps, strictly advances `modified_at` monotonically so
//! JSON export/import merge invariants remain intact, and clears stale due-notification state
//! whenever task schedules or containers change.

use std::collections::{HashMap, HashSet, VecDeque};
use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension, Transaction, params, params_from_iter};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{
    Folder, Perspective, Project, ProjectStatus, RepeatRule, SortOrder, Tag, Task, TaskTag,
    UtcTimestamp, generate_n_sort_keys_between,
};
use crate::error::{CoreError, CoreResult};
use crate::storage::helpers::{
    SQL_IN_CHUNK_SIZE, advance_from_max, decode_folder, decode_project, decode_tag, decode_task,
    decode_task_tag, extract_raw_folder_row, extract_raw_project_row, extract_raw_tag_row,
    extract_raw_task_row, extract_raw_task_tag_row, is_unique_constraint_violation,
    parse_opt_utc_col, parse_opt_uuid_col, parse_utc_col, parse_uuid_col,
    query_active_entity_exists, sql_placeholders,
};
use crate::storage::notifications::clear_task_notification_state;
use crate::storage::tags::attach_or_restore_task_tag;
use crate::storage::tasks::TASK_SELECT_COLUMNS;
use crate::storage::{EntityId, Storage};

// ---------------------------------------------------------------------------
// Snapshot data structures
// ---------------------------------------------------------------------------

/// Complete, lossless database snapshot of a single task row together with its repeat-series
/// lineage (`spawned_next_task_id`) and ordered tag attachments (`task_tags` & `tag_ids`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskUndoSnapshot {
    /// Complete task row columns (including `id`, `project_id`, `parent_task_id`, `title`,
    /// `note`, `order_mode`, `sort_key`, `defer_at`, `due_at`, `flagged`, `estimated_minutes`,
    /// `repeat_rule`, `completed_at`, `dropped_at`, `created_at`, `modified_at`, `deleted_at`).
    pub task: Task,
    /// Repeat-series lineage column (`tasks.spawned_next_task_id`, schema v2).
    #[serde(default)]
    pub spawned_next_task_id: Option<Uuid>,
    /// Ordered active `tag_ids` attached to this task (`task_tags.sort_key ASC`).
    #[serde(default)]
    pub tag_ids: Vec<Uuid>,
    /// Full active `task_tags` rows captured for exact ID & `sort_key` restoration.
    #[serde(default)]
    pub task_tags: Vec<TaskTag>,
}

/// Complete snapshot of a root task and all of its non-deleted descendant subtasks in
/// parent-before-child topological order.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskSubtreeSnapshot {
    /// Primary key of the root task of this subtree.
    pub root_task_id: Uuid,
    /// Root task followed by every descendant in topological parent-before-child order.
    pub tasks: Vec<TaskUndoSnapshot>,
}

/// Complete before/after snapshot for a task completion / drop / reopen / repeat-skip transition,
/// including any repeat successor spawned by the transition and any `F-24` auto-completed project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskCompletionUndoSnapshot {
    /// Task state immediately before the status transition.
    pub before_task: TaskUndoSnapshot,
    /// Task state immediately after the status transition.
    pub after_task: TaskUndoSnapshot,
    /// Newly spawned next repeat occurrence (if completing/skipping a repeating task created one).
    #[serde(default)]
    pub spawned_next_task: Option<TaskUndoSnapshot>,
    /// Owning project state before the transition if `F-24` auto-complete closed the project.
    #[serde(default)]
    pub auto_completed_project_before: Option<Project>,
    /// Owning project state after `F-24` auto-complete closed the project.
    #[serde(default)]
    pub auto_completed_project_after: Option<Project>,
}

/// Result returned by [`Storage::undo_task_completion`] and [`Storage::redo_task_completion`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskCompletionUndoOutcome {
    /// The restored primary task row.
    pub task: Task,
    /// Present when undo soft-deleted an untouched auto-spawned repeat successor.
    pub cleaned_spawned_task_id: Option<Uuid>,
    /// Present when undo preserved a spawned repeat successor because the user had independently
    /// edited, closed, or added subtasks to it.
    pub preserved_edited_successor_id: Option<Uuid>,
    /// Present when redo resurrected the spawned repeat successor.
    pub restored_spawned_task_id: Option<Uuid>,
    /// Present when an `F-24` auto-completed project was also restored.
    pub restored_project: Option<Project>,
}

/// Complete snapshot of a project together with all non-deleted tasks (and their tag bindings)
/// that belong to the project, enabling full rollback of `soft_delete_project`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectSubtreeSnapshot {
    /// Complete project row.
    pub project: Project,
    /// All active tasks belonging to this project in topological parent-before-child order.
    #[serde(default)]
    pub tasks: Vec<TaskUndoSnapshot>,
}

/// Complete snapshot of a folder together with its direct child folders and direct child projects,
/// enabling full rollback of `soft_delete_folder` (which promotes child folders & projects).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderSubtreeSnapshot {
    /// Complete folder row.
    pub folder: Folder,
    /// Direct active child folders whose `parent_folder_id == folder.id`.
    #[serde(default)]
    pub child_folders: Vec<Folder>,
    /// Direct non-deleted child projects whose `folder_id == folder.id`.
    #[serde(default)]
    pub child_projects: Vec<Project>,
}

/// Complete snapshot of a tag together with its direct child tags and active `task_tags` links,
/// enabling full rollback of `soft_delete_tag`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagSubtreeSnapshot {
    /// Complete tag row.
    pub tag: Tag,
    /// Direct active child tags whose `parent_tag_id == tag.id`.
    #[serde(default)]
    pub child_tags: Vec<Tag>,
    /// Active `task_tags` associations referencing `tag.id`.
    #[serde(default)]
    pub task_tags: Vec<TaskTag>,
}

/// Complete snapshot of a custom perspective row (`perspectives` table).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerspectiveUndoSnapshot {
    /// Complete perspective row.
    pub perspective: Perspective,
}

/// Single task's container ownership and fractional `sort_key` for batch reorder / indent /
/// outdent / cross-project drag-drop undo & redo.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskPlacement {
    pub id: Uuid,
    pub project_id: Option<Uuid>,
    pub parent_task_id: Option<Uuid>,
    pub sort_key: String,
}

/// Single project's folder ownership and fractional `sort_key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ProjectPlacement {
    pub id: Uuid,
    pub folder_id: Option<Uuid>,
    pub sort_key: String,
}

/// Single folder's parent folder ownership and fractional `sort_key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct FolderPlacement {
    pub id: Uuid,
    pub parent_folder_id: Option<Uuid>,
    pub sort_key: String,
}

/// Single tag's parent tag ownership and fractional `sort_key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct TagPlacement {
    pub id: Uuid,
    pub parent_tag_id: Option<Uuid>,
    pub sort_key: String,
}

/// Single custom perspective's fractional `sort_key`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PerspectivePlacement {
    pub id: Uuid,
    pub sort_key: String,
}

/// Batch order & container-ownership snapshot for tasks, projects, folders, tags, or perspectives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", content = "entries", rename_all = "camelCase")]
pub enum SortOrderSnapshot {
    Tasks(Vec<TaskPlacement>),
    Projects(Vec<ProjectPlacement>),
    Folders(Vec<FolderPlacement>),
    Tags(Vec<TagPlacement>),
    Perspectives(Vec<PerspectivePlacement>),
}

impl SortOrderSnapshot {
    /// Returns `true` when the snapshot contains zero entries.
    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Returns the number of entity placements captured in this snapshot.
    pub fn len(&self) -> usize {
        match self {
            Self::Tasks(v) => v.len(),
            Self::Projects(v) => v.len(),
            Self::Folders(v) => v.len(),
            Self::Tags(v) => v.len(),
            Self::Perspectives(v) => v.len(),
        }
    }
}

/// Complete lossless undo/redo snapshot for duplicating a task or action-group subtree (`OPT-18`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateTaskUndoSnapshot {
    /// Original source task ID that was duplicated (used as focus target on Undo).
    pub source_task_id: Uuid,
    /// Full snapshot of the newly duplicated root task, all cloned descendants, and their `task_tags`.
    pub duplicated_subtree: TaskSubtreeSnapshot,
    /// Optional sibling order captured before duplication (populated only if fractional key
    /// tie-rebalancing ran).
    #[serde(default)]
    pub sibling_order_before: Option<SortOrderSnapshot>,
    /// Optional sibling order captured after duplication (populated only if fractional key
    /// tie-rebalancing ran).
    #[serde(default)]
    pub sibling_order_after: Option<SortOrderSnapshot>,
}

/// Complete lossless undo/redo snapshot for duplicating a project or instantiating a template
/// project (`OPT-18`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateProjectUndoSnapshot {
    /// Original source project ID that was duplicated (used as focus target on Undo).
    pub source_project_id: Uuid,
    /// Full snapshot of the newly created project and every cloned task + `task_tags`.
    pub duplicated_project: ProjectSubtreeSnapshot,
    /// Optional sibling project order captured before duplication (only if tie-rebalancing ran).
    #[serde(default)]
    pub sibling_order_before: Option<SortOrderSnapshot>,
    /// Optional sibling project order captured after duplication (only if tie-rebalancing ran).
    #[serde(default)]
    pub sibling_order_after: Option<SortOrderSnapshot>,
}

/// Complete lossless undo/redo snapshot for converting a task / action group into a project
/// (`OPT-19`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertTaskToProjectUndoSnapshot {
    /// Complete pre-conversion source task subtree (source root task + all descendants + exact
    /// original `task_tags` and `sort_key`s).
    pub before_task_subtree: TaskSubtreeSnapshot,
    /// Newly created project promoted from the source task.
    pub created_project: Project,
    /// Post-conversion snapshots of all migrated descendant tasks in topological parent-before-child
    /// order.
    #[serde(default)]
    pub after_migrated_tasks: Vec<TaskUndoSnapshot>,
}

/// Complete lossless undo/redo snapshot for converting a project into an action-group task
/// (`OPT-19`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertProjectToTaskUndoSnapshot {
    /// Complete pre-conversion source project and all of its tasks + `task_tags`.
    pub before_project_subtree: ProjectSubtreeSnapshot,
    /// Complete post-conversion action-group task subtree (newly created parent wrapper task + all
    /// migrated tasks in topological order).
    pub after_action_group_subtree: TaskSubtreeSnapshot,
}

// ---------------------------------------------------------------------------
// Storage implementation
// ---------------------------------------------------------------------------

impl Storage {
    // -----------------------------------------------------------------------
    // 1. Task & Task Subtree snapshots
    // -----------------------------------------------------------------------

    /// Captures a complete, lossless [`TaskUndoSnapshot`] for `id` (regardless of whether the row
    /// is currently active or soft-deleted), including `spawned_next_task_id` and active
    /// `task_tags` in exact display order.
    pub fn capture_task_snapshot(&self, id: impl EntityId) -> CoreResult<Option<TaskUndoSnapshot>> {
        let uuid = id.parse_uuid()?;
        load_task_undo_snapshot(&self.conn, uuid)
    }

    /// Captures a [`TaskSubtreeSnapshot`] rooted at `root_id`, containing the root task followed
    /// by all of its non-deleted descendant subtasks in topological parent-before-child order.
    ///
    /// Returns `Ok(None)` if `root_id` does not exist in `tasks`.
    pub fn capture_task_subtree_snapshot(
        &self,
        root_id: impl EntityId,
    ) -> CoreResult<Option<TaskSubtreeSnapshot>> {
        let root_uuid = root_id.parse_uuid()?;
        let Some(root_snap) = load_task_undo_snapshot(&self.conn, root_uuid)? else {
            return Ok(None);
        };

        let mut tasks = vec![root_snap];
        let mut visited: HashSet<Uuid> = HashSet::from([root_uuid]);
        let mut frontier: Vec<Uuid> = vec![root_uuid];

        while !frontier.is_empty() {
            let mut next_frontier = Vec::new();
            for chunk in frontier.chunks(SQL_IN_CHUNK_SIZE) {
                let placeholders = sql_placeholders(chunk.len(), 1);
                let sql = format!(
                    "SELECT id
                     FROM tasks
                     WHERE deleted_at IS NULL AND parent_task_id IN ({placeholders})
                     ORDER BY sort_key ASC, created_at ASC, id ASC"
                );
                let mut stmt = self.conn.prepare(&sql)?;
                let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
                let raw_ids: Vec<String> = stmt
                    .query_map(params_from_iter(params.iter()), |row| row.get(0))?
                    .collect::<rusqlite::Result<_>>()?;
                for raw_id in raw_ids {
                    let child_id = parse_uuid_col(raw_id, "tasks.id")?;
                    if visited.insert(child_id) {
                        if let Some(child_snap) = load_task_undo_snapshot(&self.conn, child_id)? {
                            tasks.push(child_snap);
                        }
                        next_frontier.push(child_id);
                    }
                }
            }
            frontier = next_frontier;
        }

        Ok(Some(TaskSubtreeSnapshot {
            root_task_id: root_uuid,
            tasks,
        }))
    }

    /// Transactionally and idempotently restores a single [`TaskUndoSnapshot`] (all columns,
    /// `deleted_at`, `spawned_next_task_id`, and exact `task_tags` bindings).
    pub fn restore_task_snapshot(&mut self, snapshot: &TaskUndoSnapshot) -> CoreResult<Task> {
        let tx = self.conn.transaction()?;
        let restored_ids = HashSet::from([snapshot.task.id]);
        let restored = restore_task_snapshot_in_tx(&tx, snapshot, &restored_ids, None)?;
        clear_task_notification_state(&tx, &[restored.id])?;
        tx.commit()?;
        Ok(restored)
    }

    /// Transactionally and idempotently restores an entire [`TaskSubtreeSnapshot`] (root and all
    /// captured descendants plus every task's `task_tags`), resurrecting soft-deleted rows when
    /// `deleted_at == None`.
    pub fn restore_task_subtree_snapshot(
        &mut self,
        snapshot: &TaskSubtreeSnapshot,
    ) -> CoreResult<Task> {
        if snapshot.tasks.is_empty() {
            return Err(CoreError::Validation(
                "task subtree snapshot must contain at least one task".to_string(),
            ));
        }
        let tx = self.conn.transaction()?;
        let restored_ids: HashSet<Uuid> = snapshot.tasks.iter().map(|s| s.task.id).collect();
        let mut root_task: Option<Task> = None;
        let mut affected_ids = Vec::with_capacity(snapshot.tasks.len());

        for item in &snapshot.tasks {
            let restored = restore_task_snapshot_in_tx(&tx, item, &restored_ids, None)?;
            affected_ids.push(restored.id);
            if restored.id == snapshot.root_task_id {
                root_task = Some(restored);
            }
        }

        clear_task_notification_state(&tx, &affected_ids)?;
        tx.commit()?;

        root_task.ok_or_else(|| {
            CoreError::Validation(format!(
                "task subtree snapshot missing root task '{}'",
                snapshot.root_task_id
            ))
        })
    }

    /// Transactionally and idempotently soft-deletes all tasks (and their active `task_tags`)
    /// listed in `snapshot`. Used for undoing task creation or redoing task subtree deletion.
    pub fn soft_delete_task_subtree_snapshot(
        &mut self,
        snapshot: &TaskSubtreeSnapshot,
    ) -> CoreResult<()> {
        if snapshot.tasks.is_empty() {
            return Ok(());
        }
        let tx = self.conn.transaction()?;
        let ids: Vec<Uuid> = snapshot.tasks.iter().map(|s| s.task.id).collect();
        soft_delete_tasks_by_ids_in_tx(&tx, &ids)?;
        tx.commit()?;
        Ok(())
    }

    // -----------------------------------------------------------------------
    // 2. Repeating task completion / skip undo & redo
    // -----------------------------------------------------------------------

    /// Transactionally rolls back a task status transition (including repeating task completion
    /// or skip and `F-24` project auto-completion).
    ///
    /// - If `snapshot.spawned_next_task` is present and the spawned successor is still active and
    ///   unedited (all business fields & tags match the spawned snapshot, not closed, no child
    ///   tasks, and no further spawned generation), the successor is soft-deleted cleanly and
    ///   `spawned_next_task_id` is reverted to `before_task.spawned_next_task_id`.
    /// - If the user has already edited, completed/dropped, or added subtasks to the spawned
    ///   successor, the successor is preserved untouched and `spawned_next_task_id` stays linked
    ///   to it so future re-completion never forks a duplicate occurrence.
    /// - If `auto_completed_project_before` is present and the project is currently non-deleted
    ///   and `Completed`, the project is restored to its pre-completion state in the same
    ///   transaction.
    pub fn undo_task_completion(
        &mut self,
        snapshot: &TaskCompletionUndoSnapshot,
    ) -> CoreResult<TaskCompletionUndoOutcome> {
        let tx = self.conn.transaction()?;

        let mut cleaned_spawned_task_id = None;
        let mut preserved_edited_successor_id = None;
        let mut override_spawned_next: Option<Option<Uuid>> = None;
        let mut affected_notification_ids = vec![snapshot.before_task.task.id];

        if let Some(spawned) = &snapshot.spawned_next_task {
            let succ_id = spawned.task.id;
            if let Some(current_succ) = load_task_undo_snapshot(&tx, succ_id)?
                && current_succ.task.deleted_at.is_none()
            {
                let unedited = is_spawned_successor_unedited(&tx, &current_succ, spawned)?;
                if unedited {
                    soft_delete_tasks_by_ids_in_tx(&tx, &[succ_id])?;
                    cleaned_spawned_task_id = Some(succ_id);
                    affected_notification_ids.push(succ_id);
                } else {
                    preserved_edited_successor_id = Some(succ_id);
                    // Keep lineage pointer so a later re-completion does not fork a second copy.
                    override_spawned_next = Some(Some(succ_id));
                }
            }
        }

        let restored_ids = HashSet::from([snapshot.before_task.task.id]);
        let restored_task = restore_task_snapshot_in_tx(
            &tx,
            &snapshot.before_task,
            &restored_ids,
            override_spawned_next,
        )?;

        let mut restored_project = None;
        if let Some(proj_before) = &snapshot.auto_completed_project_before
            && let Some(current_proj) = load_any_project(&tx, proj_before.id)?
            && current_proj.deleted_at.is_none()
            && current_proj.status == ProjectStatus::Completed
        {
            restored_project = Some(restore_project_row_in_tx(
                &tx,
                proj_before,
                &HashSet::new(),
            )?);
        }

        clear_task_notification_state(&tx, &affected_notification_ids)?;
        tx.commit()?;

        Ok(TaskCompletionUndoOutcome {
            task: restored_task,
            cleaned_spawned_task_id,
            preserved_edited_successor_id,
            restored_spawned_task_id: None,
            restored_project,
        })
    }

    /// Transactionally reapplies a previously undone task status transition (including
    /// resurrecting its spawned repeat successor and reapplying any `F-24` auto-completed project
    /// state).
    pub fn redo_task_completion(
        &mut self,
        snapshot: &TaskCompletionUndoSnapshot,
    ) -> CoreResult<TaskCompletionUndoOutcome> {
        let tx = self.conn.transaction()?;
        let mut affected_notification_ids = vec![snapshot.after_task.task.id];

        let restored_ids = HashSet::from([snapshot.after_task.task.id]);
        let restored_task =
            restore_task_snapshot_in_tx(&tx, &snapshot.after_task, &restored_ids, None)?;

        let mut restored_spawned_task_id = None;
        if let Some(spawned) = &snapshot.spawned_next_task {
            let succ_id = spawned.task.id;
            let current_succ = load_task_undo_snapshot(&tx, succ_id)?;
            let needs_resurrect = match current_succ {
                None => true,
                Some(ref cur) => cur.task.deleted_at.is_some(),
            };
            if needs_resurrect {
                let succ_set = HashSet::from([succ_id]);
                let _ = restore_task_snapshot_in_tx(&tx, spawned, &succ_set, None)?;
                restored_spawned_task_id = Some(succ_id);
                affected_notification_ids.push(succ_id);
            }
        }

        let mut restored_project = None;
        if let Some(proj_after) = &snapshot.auto_completed_project_after
            && let Some(current_proj) = load_any_project(&tx, proj_after.id)?
            && current_proj.deleted_at.is_none()
        {
            restored_project = Some(restore_project_row_in_tx(&tx, proj_after, &HashSet::new())?);
        }

        clear_task_notification_state(&tx, &affected_notification_ids)?;
        tx.commit()?;

        Ok(TaskCompletionUndoOutcome {
            task: restored_task,
            cleaned_spawned_task_id: None,
            preserved_edited_successor_id: None,
            restored_spawned_task_id,
            restored_project,
        })
    }

    // -----------------------------------------------------------------------
    // 3. Project snapshots
    // -----------------------------------------------------------------------

    /// Captures a complete [`ProjectSubtreeSnapshot`] for `id` (project row + every non-deleted
    /// task in the project in topological parent-before-child order, with tag attachments).
    pub fn capture_project_subtree_snapshot(
        &self,
        id: impl EntityId,
    ) -> CoreResult<Option<ProjectSubtreeSnapshot>> {
        let uuid = id.parse_uuid()?;
        let Some(project) = load_any_project(&self.conn, uuid)? else {
            return Ok(None);
        };

        let sql = format!(
            "SELECT {TASK_SELECT_COLUMNS}
             FROM tasks t
             WHERE t.project_id = ?1 AND t.deleted_at IS NULL
             ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let raw_rows = stmt
            .query_map([uuid.to_string()], extract_raw_task_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let raw_tasks: Vec<Task> = raw_rows
            .into_iter()
            .map(decode_task)
            .collect::<CoreResult<_>>()?;

        let ordered_ids = topological_task_ids(&raw_tasks);
        let mut tasks = Vec::with_capacity(ordered_ids.len());
        for tid in ordered_ids {
            if let Some(snap) = load_task_undo_snapshot(&self.conn, tid)? {
                tasks.push(snap);
            }
        }

        Ok(Some(ProjectSubtreeSnapshot { project, tasks }))
    }

    /// Transactionally restores a single project row's attributes/status/placement without
    /// modifying its tasks.
    pub fn restore_project_snapshot(&mut self, project: &Project) -> CoreResult<Project> {
        let tx = self.conn.transaction()?;
        let restored = restore_project_row_in_tx(&tx, project, &HashSet::new())?;
        tx.commit()?;
        Ok(restored)
    }

    /// Transactionally and idempotently restores a [`ProjectSubtreeSnapshot`] (resurrecting the
    /// project row, every captured task, and all their `task_tags`).
    pub fn restore_project_subtree_snapshot(
        &mut self,
        snapshot: &ProjectSubtreeSnapshot,
    ) -> CoreResult<Project> {
        let tx = self.conn.transaction()?;
        let restored_project = restore_project_row_in_tx(&tx, &snapshot.project, &HashSet::new())?;
        let restored_task_ids: HashSet<Uuid> = snapshot.tasks.iter().map(|t| t.task.id).collect();
        let mut affected_ids = Vec::with_capacity(snapshot.tasks.len());

        for task_snap in &snapshot.tasks {
            let t = restore_task_snapshot_in_tx(&tx, task_snap, &restored_task_ids, None)?;
            affected_ids.push(t.id);
        }

        clear_task_notification_state(&tx, &affected_ids)?;
        tx.commit()?;
        Ok(restored_project)
    }

    // -----------------------------------------------------------------------
    // 4. Folder snapshots
    // -----------------------------------------------------------------------

    /// Captures a complete [`FolderSubtreeSnapshot`] for `id` (the folder itself, its direct
    /// active child folders, and its direct non-deleted child projects).
    pub fn capture_folder_subtree_snapshot(
        &self,
        id: impl EntityId,
    ) -> CoreResult<Option<FolderSubtreeSnapshot>> {
        let uuid = id.parse_uuid()?;
        let Some(folder) = load_any_folder(&self.conn, uuid)? else {
            return Ok(None);
        };

        let child_folders = {
            let mut stmt = self.conn.prepare(
                "SELECT id, title, parent_folder_id, sort_key, created_at, modified_at, deleted_at
                 FROM folders
                 WHERE parent_folder_id = ?1 AND deleted_at IS NULL
                 ORDER BY sort_key ASC, created_at ASC, id ASC",
            )?;
            let raw = stmt
                .query_map([uuid.to_string()], extract_raw_folder_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            raw.into_iter()
                .map(decode_folder)
                .collect::<CoreResult<Vec<_>>>()?
        };

        let child_projects = {
            let mut stmt = self.conn.prepare(
                "SELECT
                    id, title, note, folder_id, sort_key,
                    project_type, status, defer_at, planned_at, due_at,
                    flagged, auto_complete, review_interval_days,
                    last_reviewed_at, next_review_at, completed_at, dropped_at,
                    created_at, modified_at, deleted_at
                 FROM projects
                 WHERE folder_id = ?1 AND deleted_at IS NULL
                 ORDER BY sort_key ASC, created_at ASC, id ASC",
            )?;
            let raw = stmt
                .query_map([uuid.to_string()], extract_raw_project_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            raw.into_iter()
                .map(decode_project)
                .collect::<CoreResult<Vec<_>>>()?
        };

        Ok(Some(FolderSubtreeSnapshot {
            folder,
            child_folders,
            child_projects,
        }))
    }

    /// Transactionally restores a single folder row's attributes/parent/sort_key.
    pub fn restore_folder_snapshot(&mut self, folder: &Folder) -> CoreResult<Folder> {
        let tx = self.conn.transaction()?;
        let restored = restore_folder_row_in_tx(&tx, folder, &HashSet::new())?;
        tx.commit()?;
        Ok(restored)
    }

    /// Transactionally and idempotently restores a [`FolderSubtreeSnapshot`] (resurrecting the
    /// folder and moving its captured direct child folders and direct child projects back under
    /// `snapshot.folder.id` with their original `sort_key`s).
    pub fn restore_folder_subtree_snapshot(
        &mut self,
        snapshot: &FolderSubtreeSnapshot,
    ) -> CoreResult<Folder> {
        let tx = self.conn.transaction()?;
        let mut restored_folder_ids = HashSet::with_capacity(1 + snapshot.child_folders.len());
        restored_folder_ids.insert(snapshot.folder.id);
        for child in &snapshot.child_folders {
            restored_folder_ids.insert(child.id);
        }

        let restored = restore_folder_row_in_tx(&tx, &snapshot.folder, &restored_folder_ids)?;

        for child in &snapshot.child_folders {
            if let Some(current) = load_any_folder(&tx, child.id)? {
                if current.deleted_at.is_none() {
                    let next_ts =
                        advance_from_max([current.modified_at, child.modified_at.clone()]);
                    let parent_str = child.parent_folder_id.map(|p| p.to_string());
                    tx.execute(
                        "UPDATE folders
                         SET parent_folder_id = ?1, sort_key = ?2, modified_at = ?3
                         WHERE id = ?4",
                        (
                            parent_str.as_deref(),
                            &child.sort_key,
                            next_ts.as_str(),
                            child.id.to_string(),
                        ),
                    )?;
                } else {
                    let _ = restore_folder_row_in_tx(&tx, child, &restored_folder_ids)?;
                }
            } else {
                let _ = restore_folder_row_in_tx(&tx, child, &restored_folder_ids)?;
            }
        }

        for proj in &snapshot.child_projects {
            if let Some(current) = load_any_project(&tx, proj.id)? {
                if current.deleted_at.is_none() {
                    let next_ts = advance_from_max([current.modified_at, proj.modified_at.clone()]);
                    let folder_str = proj.folder_id.map(|f| f.to_string());
                    tx.execute(
                        "UPDATE projects
                         SET folder_id = ?1, sort_key = ?2, modified_at = ?3
                         WHERE id = ?4",
                        (
                            folder_str.as_deref(),
                            &proj.sort_key,
                            next_ts.as_str(),
                            proj.id.to_string(),
                        ),
                    )?;
                } else {
                    let _ = restore_project_row_in_tx(&tx, proj, &restored_folder_ids)?;
                }
            } else {
                let _ = restore_project_row_in_tx(&tx, proj, &restored_folder_ids)?;
            }
        }

        tx.commit()?;
        Ok(restored)
    }

    // -----------------------------------------------------------------------
    // 5. Tag snapshots
    // -----------------------------------------------------------------------

    /// Captures a complete [`TagSubtreeSnapshot`] for `id` (the tag itself, its direct active
    /// child tags, and all active `task_tags` links referencing `id`).
    pub fn capture_tag_subtree_snapshot(
        &self,
        id: impl EntityId,
    ) -> CoreResult<Option<TagSubtreeSnapshot>> {
        let uuid = id.parse_uuid()?;
        let Some(tag) = load_any_tag(&self.conn, uuid)? else {
            return Ok(None);
        };

        let child_tags = {
            let mut stmt = self.conn.prepare(
                "SELECT id, title, sort_key, parent_tag_id, status, children_mutually_exclusive,
                        created_at, modified_at, deleted_at
                 FROM tags
                 WHERE parent_tag_id = ?1 AND deleted_at IS NULL
                 ORDER BY sort_key ASC, created_at ASC, id ASC",
            )?;
            let raw = stmt
                .query_map([uuid.to_string()], extract_raw_tag_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            raw.into_iter()
                .map(decode_tag)
                .collect::<CoreResult<Vec<_>>>()?
        };

        let task_tags = {
            let mut stmt = self.conn.prepare(
                "SELECT id, task_id, tag_id, sort_key, created_at, modified_at, deleted_at
                 FROM task_tags
                 WHERE tag_id = ?1 AND deleted_at IS NULL
                 ORDER BY sort_key ASC, created_at ASC, id ASC",
            )?;
            let raw = stmt
                .query_map([uuid.to_string()], extract_raw_task_tag_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            raw.into_iter()
                .map(decode_task_tag)
                .collect::<CoreResult<Vec<_>>>()?
        };

        Ok(Some(TagSubtreeSnapshot {
            tag,
            child_tags,
            task_tags,
        }))
    }

    /// Transactionally restores a single tag row's attributes/parent/status/sort_key.
    pub fn restore_tag_snapshot(&mut self, tag: &Tag) -> CoreResult<Tag> {
        let tx = self.conn.transaction()?;
        let restored = restore_tag_row_in_tx(&tx, tag, &HashSet::new())?;
        tx.commit()?;
        Ok(restored)
    }

    /// Transactionally and idempotently restores a [`TagSubtreeSnapshot`] (resurrecting the tag,
    /// moving its captured direct child tags back under `snapshot.tag.id`, and re-activating all
    /// captured `task_tags` links for currently non-deleted tasks).
    ///
    /// Fails cleanly with [`CoreError::Validation`] if another active tag with the same title
    /// already exists (preserving SQLite's `idx_tags_active_title_unique` constraint).
    pub fn restore_tag_subtree_snapshot(
        &mut self,
        snapshot: &TagSubtreeSnapshot,
    ) -> CoreResult<Tag> {
        let tx = self.conn.transaction()?;
        let mut restored_tag_ids = HashSet::with_capacity(1 + snapshot.child_tags.len());
        restored_tag_ids.insert(snapshot.tag.id);
        for child in &snapshot.child_tags {
            restored_tag_ids.insert(child.id);
        }

        let restored = restore_tag_row_in_tx(&tx, &snapshot.tag, &restored_tag_ids)?;

        for child in &snapshot.child_tags {
            if let Some(current) = load_any_tag(&tx, child.id)? {
                if current.deleted_at.is_none() {
                    let next_ts =
                        advance_from_max([current.modified_at, child.modified_at.clone()]);
                    let parent_str = child.parent_tag_id.map(|p| p.to_string());
                    tx.execute(
                        "UPDATE tags
                         SET parent_tag_id = ?1, sort_key = ?2, modified_at = ?3
                         WHERE id = ?4",
                        (
                            parent_str.as_deref(),
                            &child.sort_key,
                            next_ts.as_str(),
                            child.id.to_string(),
                        ),
                    )?;
                } else {
                    let _ = restore_tag_row_in_tx(&tx, child, &restored_tag_ids)?;
                }
            } else {
                let _ = restore_tag_row_in_tx(&tx, child, &restored_tag_ids)?;
            }
        }

        if restored.deleted_at.is_none() {
            for link in &snapshot.task_tags {
                if link.deleted_at.is_some() {
                    continue;
                }
                if !query_active_entity_exists(&tx, "tasks", link.task_id)? {
                    continue;
                }
                restore_single_task_tag_link_in_tx(&tx, link)?;
            }
        }

        tx.commit()?;
        Ok(restored)
    }

    // -----------------------------------------------------------------------
    // 6. Custom Perspective snapshots
    // -----------------------------------------------------------------------

    /// Captures a complete [`PerspectiveUndoSnapshot`] for `id` (active or soft-deleted).
    pub fn capture_perspective_snapshot(
        &self,
        id: impl EntityId,
    ) -> CoreResult<Option<PerspectiveUndoSnapshot>> {
        let uuid = id.parse_uuid()?;
        Ok(load_any_perspective(&self.conn, uuid)?
            .map(|perspective| PerspectiveUndoSnapshot { perspective }))
    }

    /// Transactionally and idempotently restores a [`PerspectiveUndoSnapshot`].
    pub fn restore_perspective_snapshot(
        &mut self,
        snapshot: &PerspectiveUndoSnapshot,
    ) -> CoreResult<Perspective> {
        let tx = self.conn.transaction()?;
        let p = &snapshot.perspective;
        let existing = load_any_perspective(&tx, p.id)?;
        let next_ts = match &existing {
            Some(cur) => advance_from_max([cur.modified_at.clone(), p.modified_at.clone()]),
            None => p.modified_at.advance_monotonically(),
        };

        if existing.is_some() {
            tx.execute(
                "UPDATE perspectives
                 SET title = ?1,
                     icon = ?2,
                     sort_key = ?3,
                     filter_rules_json = ?4,
                     group_by = ?5,
                     sort_by = ?6,
                     sort_order = ?7,
                     created_at = ?8,
                     modified_at = ?9,
                     deleted_at = ?10
                 WHERE id = ?11",
                (
                    &p.title,
                    p.icon.as_deref(),
                    &p.sort_key,
                    &p.filter_rules_json,
                    p.group_by.as_deref(),
                    p.sort_by.as_deref(),
                    p.sort_order.as_str(),
                    p.created_at.as_str(),
                    next_ts.as_str(),
                    p.deleted_at.as_ref().map(UtcTimestamp::as_str),
                    p.id.to_string(),
                ),
            )?;
        } else {
            tx.execute(
                "INSERT INTO perspectives (
                    id, title, icon, sort_key, filter_rules_json, group_by, sort_by, sort_order,
                    created_at, modified_at, deleted_at
                 ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10, ?11)",
                (
                    p.id.to_string(),
                    &p.title,
                    p.icon.as_deref(),
                    &p.sort_key,
                    &p.filter_rules_json,
                    p.group_by.as_deref(),
                    p.sort_by.as_deref(),
                    p.sort_order.as_str(),
                    p.created_at.as_str(),
                    next_ts.as_str(),
                    p.deleted_at.as_ref().map(UtcTimestamp::as_str),
                ),
            )?;
        }

        tx.commit()?;
        Ok(Perspective {
            modified_at: next_ts,
            ..p.clone()
        })
    }

    // -----------------------------------------------------------------------
    // 7. Batch SortOrder & Parent-Container snapshots
    // -----------------------------------------------------------------------

    /// Captures the current `(id, project_id, parent_task_id, sort_key)` placements for the given
    /// active task IDs.
    pub fn capture_task_order_snapshot(&self, task_ids: &[Uuid]) -> CoreResult<SortOrderSnapshot> {
        let mut entries = Vec::with_capacity(task_ids.len());
        for chunk in task_ids.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len(), 1);
            let sql = format!(
                "SELECT id, project_id, parent_task_id, sort_key
                 FROM tasks
                 WHERE deleted_at IS NULL AND id IN ({placeholders})
                 ORDER BY sort_key ASC, created_at ASC, id ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
            let raw: Vec<(String, Option<String>, Option<String>, String)> = stmt
                .query_map(params_from_iter(params.iter()), |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            for (id_s, proj_s, parent_s, sort_key) in raw {
                entries.push(TaskPlacement {
                    id: parse_uuid_col(id_s, "tasks.id")?,
                    project_id: parse_opt_uuid_col(proj_s, "tasks.project_id")?,
                    parent_task_id: parse_opt_uuid_col(parent_s, "tasks.parent_task_id")?,
                    sort_key,
                });
            }
        }
        Ok(SortOrderSnapshot::Tasks(entries))
    }

    /// Captures placements for every active task in Inbox (`project_id == None`) or in the given
    /// project (`project_id == Some(pid)`). Ideal before/after reorder, indent, or outdent.
    pub fn capture_task_container_order_snapshot(
        &self,
        project_id: Option<Uuid>,
    ) -> CoreResult<SortOrderSnapshot> {
        let project_str = project_id.map(|id| id.to_string());
        let mut stmt = self.conn.prepare(
            "SELECT id, project_id, parent_task_id, sort_key
             FROM tasks
             WHERE deleted_at IS NULL AND project_id IS ?1
             ORDER BY sort_key ASC, created_at ASC, id ASC",
        )?;
        let raw: Vec<(String, Option<String>, Option<String>, String)> = stmt
            .query_map([project_str.as_deref()], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        let mut entries = Vec::with_capacity(raw.len());
        for (id_s, proj_s, parent_s, sort_key) in raw {
            entries.push(TaskPlacement {
                id: parse_uuid_col(id_s, "tasks.id")?,
                project_id: parse_opt_uuid_col(proj_s, "tasks.project_id")?,
                parent_task_id: parse_opt_uuid_col(parent_s, "tasks.parent_task_id")?,
                sort_key,
            });
        }
        Ok(SortOrderSnapshot::Tasks(entries))
    }

    /// Captures `(id, folder_id, sort_key)` placements for the specified active project IDs.
    pub fn capture_project_order_snapshot(
        &self,
        project_ids: &[Uuid],
    ) -> CoreResult<SortOrderSnapshot> {
        let mut entries = Vec::with_capacity(project_ids.len());
        for chunk in project_ids.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len(), 1);
            let sql = format!(
                "SELECT id, folder_id, sort_key
                 FROM projects
                 WHERE deleted_at IS NULL AND id IN ({placeholders})
                 ORDER BY sort_key ASC, created_at ASC, id ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
            let raw: Vec<(String, Option<String>, String)> = stmt
                .query_map(params_from_iter(params.iter()), |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            for (id_s, folder_s, sort_key) in raw {
                entries.push(ProjectPlacement {
                    id: parse_uuid_col(id_s, "projects.id")?,
                    folder_id: parse_opt_uuid_col(folder_s, "projects.folder_id")?,
                    sort_key,
                });
            }
        }
        Ok(SortOrderSnapshot::Projects(entries))
    }

    /// Captures placements for every non-deleted project in the workspace.
    pub fn capture_all_projects_order_snapshot(&self) -> CoreResult<SortOrderSnapshot> {
        let mut stmt = self.conn.prepare(
            "SELECT id, folder_id, sort_key
             FROM projects
             WHERE deleted_at IS NULL
             ORDER BY sort_key ASC, created_at ASC, id ASC",
        )?;
        let raw: Vec<(String, Option<String>, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut entries = Vec::with_capacity(raw.len());
        for (id_s, folder_s, sort_key) in raw {
            entries.push(ProjectPlacement {
                id: parse_uuid_col(id_s, "projects.id")?,
                folder_id: parse_opt_uuid_col(folder_s, "projects.folder_id")?,
                sort_key,
            });
        }
        Ok(SortOrderSnapshot::Projects(entries))
    }

    /// Captures `(id, parent_folder_id, sort_key)` placements for the specified active folder IDs.
    pub fn capture_folder_order_snapshot(
        &self,
        folder_ids: &[Uuid],
    ) -> CoreResult<SortOrderSnapshot> {
        let mut entries = Vec::with_capacity(folder_ids.len());
        for chunk in folder_ids.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len(), 1);
            let sql = format!(
                "SELECT id, parent_folder_id, sort_key
                 FROM folders
                 WHERE deleted_at IS NULL AND id IN ({placeholders})
                 ORDER BY sort_key ASC, created_at ASC, id ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
            let raw: Vec<(String, Option<String>, String)> = stmt
                .query_map(params_from_iter(params.iter()), |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            for (id_s, parent_s, sort_key) in raw {
                entries.push(FolderPlacement {
                    id: parse_uuid_col(id_s, "folders.id")?,
                    parent_folder_id: parse_opt_uuid_col(parent_s, "folders.parent_folder_id")?,
                    sort_key,
                });
            }
        }
        Ok(SortOrderSnapshot::Folders(entries))
    }

    /// Captures placements for every active folder in the workspace.
    pub fn capture_all_folders_order_snapshot(&self) -> CoreResult<SortOrderSnapshot> {
        let mut stmt = self.conn.prepare(
            "SELECT id, parent_folder_id, sort_key
             FROM folders
             WHERE deleted_at IS NULL
             ORDER BY sort_key ASC, created_at ASC, id ASC",
        )?;
        let raw: Vec<(String, Option<String>, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut entries = Vec::with_capacity(raw.len());
        for (id_s, parent_s, sort_key) in raw {
            entries.push(FolderPlacement {
                id: parse_uuid_col(id_s, "folders.id")?,
                parent_folder_id: parse_opt_uuid_col(parent_s, "folders.parent_folder_id")?,
                sort_key,
            });
        }
        Ok(SortOrderSnapshot::Folders(entries))
    }

    /// Captures `(id, parent_tag_id, sort_key)` placements for the specified active tag IDs.
    pub fn capture_tag_order_snapshot(&self, tag_ids: &[Uuid]) -> CoreResult<SortOrderSnapshot> {
        let mut entries = Vec::with_capacity(tag_ids.len());
        for chunk in tag_ids.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len(), 1);
            let sql = format!(
                "SELECT id, parent_tag_id, sort_key
                 FROM tags
                 WHERE deleted_at IS NULL AND id IN ({placeholders})
                 ORDER BY sort_key ASC, created_at ASC, id ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
            let raw: Vec<(String, Option<String>, String)> = stmt
                .query_map(params_from_iter(params.iter()), |row| {
                    Ok((row.get(0)?, row.get(1)?, row.get(2)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            for (id_s, parent_s, sort_key) in raw {
                entries.push(TagPlacement {
                    id: parse_uuid_col(id_s, "tags.id")?,
                    parent_tag_id: parse_opt_uuid_col(parent_s, "tags.parent_tag_id")?,
                    sort_key,
                });
            }
        }
        Ok(SortOrderSnapshot::Tags(entries))
    }

    /// Captures placements for every active tag in the workspace.
    pub fn capture_all_tags_order_snapshot(&self) -> CoreResult<SortOrderSnapshot> {
        let mut stmt = self.conn.prepare(
            "SELECT id, parent_tag_id, sort_key
             FROM tags
             WHERE deleted_at IS NULL
             ORDER BY sort_key ASC, created_at ASC, id ASC",
        )?;
        let raw: Vec<(String, Option<String>, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut entries = Vec::with_capacity(raw.len());
        for (id_s, parent_s, sort_key) in raw {
            entries.push(TagPlacement {
                id: parse_uuid_col(id_s, "tags.id")?,
                parent_tag_id: parse_opt_uuid_col(parent_s, "tags.parent_tag_id")?,
                sort_key,
            });
        }
        Ok(SortOrderSnapshot::Tags(entries))
    }

    /// Captures `(id, sort_key)` placements for the specified active custom perspective IDs.
    pub fn capture_perspective_order_snapshot(
        &self,
        perspective_ids: &[Uuid],
    ) -> CoreResult<SortOrderSnapshot> {
        let mut entries = Vec::with_capacity(perspective_ids.len());
        for chunk in perspective_ids.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len(), 1);
            let sql = format!(
                "SELECT id, sort_key
                 FROM perspectives
                 WHERE deleted_at IS NULL AND id IN ({placeholders})
                 ORDER BY sort_key ASC, created_at ASC, id ASC"
            );
            let mut stmt = self.conn.prepare(&sql)?;
            let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
            let raw: Vec<(String, String)> = stmt
                .query_map(params_from_iter(params.iter()), |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            for (id_s, sort_key) in raw {
                entries.push(PerspectivePlacement {
                    id: parse_uuid_col(id_s, "perspectives.id")?,
                    sort_key,
                });
            }
        }
        Ok(SortOrderSnapshot::Perspectives(entries))
    }

    /// Captures placements for every active custom perspective in the workspace.
    pub fn capture_all_perspectives_order_snapshot(&self) -> CoreResult<SortOrderSnapshot> {
        let mut stmt = self.conn.prepare(
            "SELECT id, sort_key
             FROM perspectives
             WHERE deleted_at IS NULL
             ORDER BY sort_key ASC, created_at ASC, id ASC",
        )?;
        let raw: Vec<(String, String)> = stmt
            .query_map([], |row| Ok((row.get(0)?, row.get(1)?)))?
            .collect::<rusqlite::Result<_>>()?;
        let mut entries = Vec::with_capacity(raw.len());
        for (id_s, sort_key) in raw {
            entries.push(PerspectivePlacement {
                id: parse_uuid_col(id_s, "perspectives.id")?,
                sort_key,
            });
        }
        Ok(SortOrderSnapshot::Perspectives(entries))
    }

    /// Transactionally restores every `(id, parent/container, sort_key)` entry in `snapshot` for
    /// non-deleted rows, strictly advancing `modified_at` on changed rows and clearing stale
    /// notification state when task containers or parents change.
    ///
    /// Returns the count of rows updated.
    pub fn restore_sort_order_snapshot(
        &mut self,
        snapshot: &SortOrderSnapshot,
    ) -> CoreResult<usize> {
        if snapshot.is_empty() {
            return Ok(0);
        }
        let tx = self.conn.transaction()?;
        let updated = restore_sort_order_snapshot_in_tx(&tx, snapshot)?;
        tx.commit()?;
        Ok(updated)
    }

    // -----------------------------------------------------------------------
    // 8. Duplicate & Convert atomic Undo / Redo (`OPT-18`, `OPT-19`)
    // -----------------------------------------------------------------------

    /// Transactionally and idempotently undoes [`Storage::duplicate_task_subtree`] by
    /// soft-deleting the entire duplicated subtree (and its `task_tags`) and restoring any
    /// tie-rebalanced sibling `sort_key`s.
    pub fn undo_duplicate_task(&mut self, snapshot: &DuplicateTaskUndoSnapshot) -> CoreResult<()> {
        let tx = self.conn.transaction()?;
        let ids: Vec<Uuid> = snapshot
            .duplicated_subtree
            .tasks
            .iter()
            .map(|t| t.task.id)
            .collect();
        soft_delete_tasks_by_ids_in_tx(&tx, &ids)?;
        if let Some(before_order) = &snapshot.sibling_order_before {
            let _ = restore_sort_order_snapshot_in_tx(&tx, before_order)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Transactionally and idempotently redoes [`Storage::duplicate_task_subtree`] by
    /// resurrecting the duplicated subtree (preserving original duplicate UUIDs, `sort_key`s, and
    /// `task_tags`) and reapplying any tie-rebalanced sibling `sort_key`s.
    pub fn redo_duplicate_task(
        &mut self,
        snapshot: &DuplicateTaskUndoSnapshot,
    ) -> CoreResult<Task> {
        if snapshot.duplicated_subtree.tasks.is_empty() {
            return Err(CoreError::Validation(
                "duplicate task snapshot must contain at least one task".to_string(),
            ));
        }
        let tx = self.conn.transaction()?;
        if let Some(after_order) = &snapshot.sibling_order_after {
            let _ = restore_sort_order_snapshot_in_tx(&tx, after_order)?;
        }
        let restoring_ids: HashSet<Uuid> = snapshot
            .duplicated_subtree
            .tasks
            .iter()
            .map(|t| t.task.id)
            .collect();
        let mut root_task: Option<Task> = None;
        let mut affected_ids = Vec::with_capacity(snapshot.duplicated_subtree.tasks.len());
        for item in &snapshot.duplicated_subtree.tasks {
            let restored = restore_task_snapshot_in_tx(&tx, item, &restoring_ids, None)?;
            affected_ids.push(restored.id);
            if restored.id == snapshot.duplicated_subtree.root_task_id {
                root_task = Some(restored);
            }
        }
        clear_task_notification_state(&tx, &affected_ids)?;
        tx.commit()?;
        root_task.ok_or_else(|| {
            CoreError::Validation(format!(
                "duplicate task snapshot missing root task '{}'",
                snapshot.duplicated_subtree.root_task_id
            ))
        })
    }

    /// Transactionally and idempotently undoes [`Storage::duplicate_project`] by soft-deleting
    /// the duplicated project, all cloned tasks (and their `task_tags`), and restoring any
    /// tie-rebalanced sibling project `sort_key`s.
    pub fn undo_duplicate_project(
        &mut self,
        snapshot: &DuplicateProjectUndoSnapshot,
    ) -> CoreResult<()> {
        let tx = self.conn.transaction()?;
        let task_ids: Vec<Uuid> = snapshot
            .duplicated_project
            .tasks
            .iter()
            .map(|t| t.task.id)
            .collect();
        soft_delete_project_and_tasks_in_tx(
            &tx,
            snapshot.duplicated_project.project.id,
            &task_ids,
        )?;
        if let Some(before_order) = &snapshot.sibling_order_before {
            let _ = restore_sort_order_snapshot_in_tx(&tx, before_order)?;
        }
        tx.commit()?;
        Ok(())
    }

    /// Transactionally and idempotently redoes [`Storage::duplicate_project`] by resurrecting the
    /// duplicated project and all of its cloned tasks + `task_tags` with their exact original IDs.
    pub fn redo_duplicate_project(
        &mut self,
        snapshot: &DuplicateProjectUndoSnapshot,
    ) -> CoreResult<Project> {
        let tx = self.conn.transaction()?;
        if let Some(after_order) = &snapshot.sibling_order_after {
            let _ = restore_sort_order_snapshot_in_tx(&tx, after_order)?;
        }
        let restored_project =
            restore_project_row_in_tx(&tx, &snapshot.duplicated_project.project, &HashSet::new())?;
        let restoring_task_ids: HashSet<Uuid> = snapshot
            .duplicated_project
            .tasks
            .iter()
            .map(|t| t.task.id)
            .collect();
        let mut affected_ids = Vec::with_capacity(snapshot.duplicated_project.tasks.len());
        for task_snap in &snapshot.duplicated_project.tasks {
            let restored = restore_task_snapshot_in_tx(&tx, task_snap, &restoring_task_ids, None)?;
            affected_ids.push(restored.id);
        }
        clear_task_notification_state(&tx, &affected_ids)?;
        tx.commit()?;
        Ok(restored_project)
    }

    /// Transactionally and idempotently undoes [`Storage::convert_task_to_project`]: resurrects
    /// the original source task (with its exact original ID, tags, and `sort_key`), restores all
    /// migrated descendants back to their pre-conversion `project_id`, `parent_task_id`, and
    /// `sort_key`, and soft-deletes the created project.
    pub fn undo_convert_task_to_project(
        &mut self,
        snapshot: &ConvertTaskToProjectUndoSnapshot,
    ) -> CoreResult<Task> {
        if snapshot.before_task_subtree.tasks.is_empty() {
            return Err(CoreError::Validation(
                "convert task-to-project snapshot missing source task".to_string(),
            ));
        }
        let tx = self.conn.transaction()?;
        let restoring_ids: HashSet<Uuid> = snapshot
            .before_task_subtree
            .tasks
            .iter()
            .map(|t| t.task.id)
            .collect();
        let mut root_task: Option<Task> = None;
        let mut affected_ids = Vec::with_capacity(snapshot.before_task_subtree.tasks.len());
        for item in &snapshot.before_task_subtree.tasks {
            let restored = restore_task_snapshot_in_tx(&tx, item, &restoring_ids, None)?;
            affected_ids.push(restored.id);
            if restored.id == snapshot.before_task_subtree.root_task_id {
                root_task = Some(restored);
            }
        }
        soft_delete_project_row_only_in_tx(&tx, snapshot.created_project.id)?;
        clear_task_notification_state(&tx, &affected_ids)?;
        tx.commit()?;
        root_task.ok_or_else(|| {
            CoreError::Validation(format!(
                "convert task-to-project snapshot missing root task '{}'",
                snapshot.before_task_subtree.root_task_id
            ))
        })
    }

    /// Transactionally and idempotently redoes [`Storage::convert_task_to_project`]: resurrects
    /// the created project, re-migrates all descendant tasks into it (promoting direct children to
    /// top-level), and soft-deletes the source task and its own `task_tags`.
    pub fn redo_convert_task_to_project(
        &mut self,
        snapshot: &ConvertTaskToProjectUndoSnapshot,
    ) -> CoreResult<Project> {
        let tx = self.conn.transaction()?;
        // Resurrect the target project first so `restore_task_snapshot_in_tx` sees it as active.
        let restored_project =
            restore_project_row_in_tx(&tx, &snapshot.created_project, &HashSet::new())?;
        let restoring_task_ids: HashSet<Uuid> = snapshot
            .after_migrated_tasks
            .iter()
            .map(|t| t.task.id)
            .collect();
        let mut affected_ids = Vec::with_capacity(1 + snapshot.after_migrated_tasks.len());
        affected_ids.push(snapshot.before_task_subtree.root_task_id);
        for task_snap in &snapshot.after_migrated_tasks {
            let restored = restore_task_snapshot_in_tx(&tx, task_snap, &restoring_task_ids, None)?;
            affected_ids.push(restored.id);
        }
        soft_delete_tasks_by_ids_in_tx(&tx, &[snapshot.before_task_subtree.root_task_id])?;
        clear_task_notification_state(&tx, &affected_ids)?;
        tx.commit()?;
        Ok(restored_project)
    }

    /// Transactionally and idempotently undoes [`Storage::convert_project_to_action_group`]:
    /// resurrects the original source project (with exact ID, folder, `sort_key`, `auto_complete`,
    /// review settings, and type), restores every task back into the project with its original
    /// `parent_task_id`, `sort_key`, and tags, and soft-deletes the created wrapper task.
    pub fn undo_convert_project_to_action_group(
        &mut self,
        snapshot: &ConvertProjectToTaskUndoSnapshot,
    ) -> CoreResult<Project> {
        let tx = self.conn.transaction()?;
        // Resurrect the source project first so restored tasks retain `project_id = Some(source)`.
        let restored_project = restore_project_row_in_tx(
            &tx,
            &snapshot.before_project_subtree.project,
            &HashSet::new(),
        )?;
        let restoring_task_ids: HashSet<Uuid> = snapshot
            .before_project_subtree
            .tasks
            .iter()
            .map(|t| t.task.id)
            .collect();
        let mut affected_ids = Vec::with_capacity(1 + snapshot.before_project_subtree.tasks.len());
        affected_ids.push(snapshot.after_action_group_subtree.root_task_id);
        for task_snap in &snapshot.before_project_subtree.tasks {
            let restored = restore_task_snapshot_in_tx(&tx, task_snap, &restoring_task_ids, None)?;
            affected_ids.push(restored.id);
        }
        soft_delete_tasks_by_ids_in_tx(&tx, &[snapshot.after_action_group_subtree.root_task_id])?;
        clear_task_notification_state(&tx, &affected_ids)?;
        tx.commit()?;
        Ok(restored_project)
    }

    /// Transactionally and idempotently redoes [`Storage::convert_project_to_action_group`]:
    /// resurrects the wrapper action-group task and moves all migrated tasks back under it in the
    /// target project (or Inbox), then soft-deletes the source project row.
    pub fn redo_convert_project_to_action_group(
        &mut self,
        snapshot: &ConvertProjectToTaskUndoSnapshot,
    ) -> CoreResult<Task> {
        if snapshot.after_action_group_subtree.tasks.is_empty() {
            return Err(CoreError::Validation(
                "convert project-to-task snapshot missing action group task".to_string(),
            ));
        }
        let tx = self.conn.transaction()?;
        let restoring_ids: HashSet<Uuid> = snapshot
            .after_action_group_subtree
            .tasks
            .iter()
            .map(|t| t.task.id)
            .collect();
        let mut root_task: Option<Task> = None;
        let mut affected_ids = Vec::with_capacity(snapshot.after_action_group_subtree.tasks.len());
        for item in &snapshot.after_action_group_subtree.tasks {
            let restored = restore_task_snapshot_in_tx(&tx, item, &restoring_ids, None)?;
            affected_ids.push(restored.id);
            if restored.id == snapshot.after_action_group_subtree.root_task_id {
                root_task = Some(restored);
            }
        }
        soft_delete_project_row_only_in_tx(&tx, snapshot.before_project_subtree.project.id)?;
        clear_task_notification_state(&tx, &affected_ids)?;
        tx.commit()?;
        root_task.ok_or_else(|| {
            CoreError::Validation(format!(
                "convert project-to-task snapshot missing action group root task '{}'",
                snapshot.after_action_group_subtree.root_task_id
            ))
        })
    }
}

// ---------------------------------------------------------------------------
// Internal transactional helpers
// ---------------------------------------------------------------------------

fn restore_sort_order_snapshot_in_tx(
    tx: &Transaction<'_>,
    snapshot: &SortOrderSnapshot,
) -> CoreResult<usize> {
    if snapshot.is_empty() {
        return Ok(0);
    }
    let mut updated = 0usize;

    match snapshot {
        SortOrderSnapshot::Tasks(entries) => {
            let mut moved_task_ids = Vec::new();
            for entry in entries {
                if entry.parent_task_id == Some(entry.id) {
                    return Err(CoreError::Validation(
                        "task cannot be its own parent".to_string(),
                    ));
                }
                let current: Option<(Option<String>, Option<String>, String, String)> = tx
                    .query_row(
                        "SELECT project_id, parent_task_id, sort_key, modified_at
                         FROM tasks
                         WHERE id = ?1 AND deleted_at IS NULL",
                        [entry.id.to_string()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?)),
                    )
                    .optional()?;
                let Some((cur_proj_s, cur_parent_s, cur_key, cur_mod_s)) = current else {
                    continue;
                };
                let cur_proj = parse_opt_uuid_col(cur_proj_s, "tasks.project_id")?;
                let cur_parent = parse_opt_uuid_col(cur_parent_s, "tasks.parent_task_id")?;
                if cur_proj == entry.project_id
                    && cur_parent == entry.parent_task_id
                    && cur_key == entry.sort_key
                {
                    continue;
                }
                if let Some(pid) = entry.project_id
                    && !query_active_entity_exists(tx, "projects", pid)?
                {
                    return Err(CoreError::NotFound(format!("project '{pid}'")));
                }
                if let Some(parent_id) = entry.parent_task_id
                    && !query_active_entity_exists(tx, "tasks", parent_id)?
                {
                    return Err(CoreError::NotFound(format!("task '{parent_id}'")));
                }
                let next_ts =
                    parse_utc_col(cur_mod_s, "tasks.modified_at")?.advance_monotonically();
                let proj_str = entry.project_id.map(|id| id.to_string());
                let parent_str = entry.parent_task_id.map(|id| id.to_string());
                tx.execute(
                    "UPDATE tasks
                     SET project_id = ?1, parent_task_id = ?2, sort_key = ?3, modified_at = ?4
                     WHERE id = ?5",
                    (
                        proj_str.as_deref(),
                        parent_str.as_deref(),
                        &entry.sort_key,
                        next_ts.as_str(),
                        entry.id.to_string(),
                    ),
                )?;
                if cur_proj != entry.project_id || cur_parent != entry.parent_task_id {
                    moved_task_ids.push(entry.id);
                }
                updated += 1;
            }
            if !moved_task_ids.is_empty() {
                clear_task_notification_state(tx, &moved_task_ids)?;
            }
        }
        SortOrderSnapshot::Projects(entries) => {
            for entry in entries {
                let current: Option<(Option<String>, String, String)> = tx
                    .query_row(
                        "SELECT folder_id, sort_key, modified_at
                         FROM projects
                         WHERE id = ?1 AND deleted_at IS NULL",
                        [entry.id.to_string()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                let Some((cur_folder_s, cur_key, cur_mod_s)) = current else {
                    continue;
                };
                let cur_folder = parse_opt_uuid_col(cur_folder_s, "projects.folder_id")?;
                if cur_folder == entry.folder_id && cur_key == entry.sort_key {
                    continue;
                }
                if let Some(fid) = entry.folder_id
                    && !query_active_entity_exists(tx, "folders", fid)?
                {
                    return Err(CoreError::NotFound(format!("folder '{fid}'")));
                }
                let next_ts =
                    parse_utc_col(cur_mod_s, "projects.modified_at")?.advance_monotonically();
                let folder_str = entry.folder_id.map(|id| id.to_string());
                tx.execute(
                    "UPDATE projects
                     SET folder_id = ?1, sort_key = ?2, modified_at = ?3
                     WHERE id = ?4",
                    (
                        folder_str.as_deref(),
                        &entry.sort_key,
                        next_ts.as_str(),
                        entry.id.to_string(),
                    ),
                )?;
                updated += 1;
            }
        }
        SortOrderSnapshot::Folders(entries) => {
            for entry in entries {
                if entry.parent_folder_id == Some(entry.id) {
                    return Err(CoreError::Validation(
                        "folder cannot be its own parent".to_string(),
                    ));
                }
                let current: Option<(Option<String>, String, String)> = tx
                    .query_row(
                        "SELECT parent_folder_id, sort_key, modified_at
                         FROM folders
                         WHERE id = ?1 AND deleted_at IS NULL",
                        [entry.id.to_string()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                let Some((cur_parent_s, cur_key, cur_mod_s)) = current else {
                    continue;
                };
                let cur_parent = parse_opt_uuid_col(cur_parent_s, "folders.parent_folder_id")?;
                if cur_parent == entry.parent_folder_id && cur_key == entry.sort_key {
                    continue;
                }
                if let Some(pid) = entry.parent_folder_id
                    && !query_active_entity_exists(tx, "folders", pid)?
                {
                    return Err(CoreError::NotFound(format!("folder '{pid}'")));
                }
                let next_ts =
                    parse_utc_col(cur_mod_s, "folders.modified_at")?.advance_monotonically();
                let parent_str = entry.parent_folder_id.map(|id| id.to_string());
                tx.execute(
                    "UPDATE folders
                     SET parent_folder_id = ?1, sort_key = ?2, modified_at = ?3
                     WHERE id = ?4",
                    (
                        parent_str.as_deref(),
                        &entry.sort_key,
                        next_ts.as_str(),
                        entry.id.to_string(),
                    ),
                )?;
                updated += 1;
            }
        }
        SortOrderSnapshot::Tags(entries) => {
            for entry in entries {
                if entry.parent_tag_id == Some(entry.id) {
                    return Err(CoreError::Validation(
                        "tag cannot be its own parent".to_string(),
                    ));
                }
                let current: Option<(Option<String>, String, String)> = tx
                    .query_row(
                        "SELECT parent_tag_id, sort_key, modified_at
                         FROM tags
                         WHERE id = ?1 AND deleted_at IS NULL",
                        [entry.id.to_string()],
                        |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
                    )
                    .optional()?;
                let Some((cur_parent_s, cur_key, cur_mod_s)) = current else {
                    continue;
                };
                let cur_parent = parse_opt_uuid_col(cur_parent_s, "tags.parent_tag_id")?;
                if cur_parent == entry.parent_tag_id && cur_key == entry.sort_key {
                    continue;
                }
                if let Some(pid) = entry.parent_tag_id
                    && !query_active_entity_exists(tx, "tags", pid)?
                {
                    return Err(CoreError::NotFound(format!("tag '{pid}'")));
                }
                let next_ts = parse_utc_col(cur_mod_s, "tags.modified_at")?.advance_monotonically();
                let parent_str = entry.parent_tag_id.map(|id| id.to_string());
                tx.execute(
                    "UPDATE tags
                     SET parent_tag_id = ?1, sort_key = ?2, modified_at = ?3
                     WHERE id = ?4",
                    (
                        parent_str.as_deref(),
                        &entry.sort_key,
                        next_ts.as_str(),
                        entry.id.to_string(),
                    ),
                )?;
                updated += 1;
            }
        }
        SortOrderSnapshot::Perspectives(entries) => {
            for entry in entries {
                let current: Option<(String, String)> = tx
                    .query_row(
                        "SELECT sort_key, modified_at
                         FROM perspectives
                         WHERE id = ?1 AND deleted_at IS NULL",
                        [entry.id.to_string()],
                        |row| Ok((row.get(0)?, row.get(1)?)),
                    )
                    .optional()?;
                let Some((cur_key, cur_mod_s)) = current else {
                    continue;
                };
                if cur_key == entry.sort_key {
                    continue;
                }
                let next_ts =
                    parse_utc_col(cur_mod_s, "perspectives.modified_at")?.advance_monotonically();
                tx.execute(
                    "UPDATE perspectives
                     SET sort_key = ?1, modified_at = ?2
                     WHERE id = ?3",
                    (&entry.sort_key, next_ts.as_str(), entry.id.to_string()),
                )?;
                updated += 1;
            }
        }
    }

    Ok(updated)
}

fn soft_delete_project_row_only_in_tx(tx: &Transaction<'_>, project_id: Uuid) -> CoreResult<()> {
    let existing: Option<String> = tx
        .query_row(
            "SELECT modified_at FROM projects WHERE id = ?1 AND deleted_at IS NULL",
            [project_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    let Some(mod_str) = existing else {
        return Ok(());
    };
    let commit_ts = parse_utc_col(mod_str, "projects.modified_at")?.advance_monotonically();
    tx.execute(
        "UPDATE projects SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
        (commit_ts.as_str(), project_id.to_string()),
    )?;
    Ok(())
}

fn soft_delete_project_and_tasks_in_tx(
    tx: &Transaction<'_>,
    project_id: Uuid,
    extra_task_ids: &[Uuid],
) -> CoreResult<()> {
    let mut task_id_set: HashSet<Uuid> = extra_task_ids.iter().copied().collect();
    {
        let mut stmt =
            tx.prepare("SELECT id FROM tasks WHERE project_id = ?1 AND deleted_at IS NULL")?;
        let raw: Vec<String> = stmt
            .query_map([project_id.to_string()], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        for raw_id in raw {
            task_id_set.insert(parse_uuid_col(raw_id, "tasks.id")?);
        }
    }
    let all_task_ids: Vec<Uuid> = task_id_set.into_iter().collect();
    soft_delete_tasks_by_ids_in_tx(tx, &all_task_ids)?;
    soft_delete_project_row_only_in_tx(tx, project_id)?;
    Ok(())
}

pub(crate) fn load_task_undo_snapshot(
    conn: &Connection,
    id: Uuid,
) -> CoreResult<Option<TaskUndoSnapshot>> {
    let sql = format!(
        "SELECT {TASK_SELECT_COLUMNS}, t.spawned_next_task_id
         FROM tasks t
         WHERE t.id = ?1"
    );
    let raw = conn
        .query_row(&sql, [id.to_string()], |row| {
            let task_row = extract_raw_task_row(row)?;
            let spawned: Option<String> = row.get(19)?;
            Ok((task_row, spawned))
        })
        .optional()?;
    let Some((raw_task, raw_spawned)) = raw else {
        return Ok(None);
    };
    let task = decode_task(raw_task)?;
    let spawned_next_task_id = parse_opt_uuid_col(raw_spawned, "tasks.spawned_next_task_id")?;

    let task_tags = {
        let mut stmt = conn.prepare(
            "SELECT id, task_id, tag_id, sort_key, created_at, modified_at, deleted_at
             FROM task_tags
             WHERE task_id = ?1 AND deleted_at IS NULL
             ORDER BY sort_key ASC, created_at ASC, id ASC",
        )?;
        let rows = stmt
            .query_map([id.to_string()], extract_raw_task_tag_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        rows.into_iter()
            .map(decode_task_tag)
            .collect::<CoreResult<Vec<_>>>()?
    };
    let tag_ids = task_tags.iter().map(|tt| tt.tag_id).collect();

    Ok(Some(TaskUndoSnapshot {
        task,
        spawned_next_task_id,
        tag_ids,
        task_tags,
    }))
}

fn load_any_project(conn: &Connection, id: Uuid) -> CoreResult<Option<Project>> {
    let raw = conn
        .query_row(
            "SELECT
                id, title, note, folder_id, sort_key,
                project_type, status, defer_at, planned_at, due_at,
                flagged, auto_complete, review_interval_days,
                last_reviewed_at, next_review_at, completed_at, dropped_at,
                created_at, modified_at, deleted_at
             FROM projects
             WHERE id = ?1",
            [id.to_string()],
            extract_raw_project_row,
        )
        .optional()?;
    raw.map(decode_project).transpose()
}

fn load_any_folder(conn: &Connection, id: Uuid) -> CoreResult<Option<Folder>> {
    let raw = conn
        .query_row(
            "SELECT id, title, parent_folder_id, sort_key, created_at, modified_at, deleted_at
             FROM folders
             WHERE id = ?1",
            [id.to_string()],
            extract_raw_folder_row,
        )
        .optional()?;
    raw.map(decode_folder).transpose()
}

fn load_any_tag(conn: &Connection, id: Uuid) -> CoreResult<Option<Tag>> {
    let raw = conn
        .query_row(
            "SELECT id, title, sort_key, parent_tag_id, status, children_mutually_exclusive,
                    created_at, modified_at, deleted_at
             FROM tags
             WHERE id = ?1",
            [id.to_string()],
            extract_raw_tag_row,
        )
        .optional()?;
    raw.map(decode_tag).transpose()
}

fn load_any_perspective(conn: &Connection, id: Uuid) -> CoreResult<Option<Perspective>> {
    let raw = conn
        .query_row(
            "SELECT id, title, icon, sort_key, filter_rules_json, group_by,
                    sort_by, sort_order, created_at, modified_at, deleted_at
             FROM perspectives
             WHERE id = ?1",
            [id.to_string()],
            |row| {
                Ok((
                    row.get::<_, String>(0)?,
                    row.get::<_, String>(1)?,
                    row.get::<_, Option<String>>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, String>(4)?,
                    row.get::<_, Option<String>>(5)?,
                    row.get::<_, Option<String>>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, String>(9)?,
                    row.get::<_, Option<String>>(10)?,
                ))
            },
        )
        .optional()?;
    let Some((
        id_s,
        title,
        icon,
        sort_key,
        filter_rules_json,
        group_by,
        sort_by,
        sort_order_s,
        created_at_s,
        modified_at_s,
        deleted_at_s,
    )) = raw
    else {
        return Ok(None);
    };
    Ok(Some(Perspective {
        id: parse_uuid_col(id_s, "perspectives.id")?,
        title,
        icon,
        sort_key,
        filter_rules_json,
        group_by,
        sort_by,
        sort_order: SortOrder::from_str(&sort_order_s)
            .map_err(|err| CoreError::Storage(err.to_string()))?,
        created_at: parse_utc_col(created_at_s, "perspectives.created_at")?,
        modified_at: parse_utc_col(modified_at_s, "perspectives.modified_at")?,
        deleted_at: parse_opt_utc_col(deleted_at_s, "perspectives.deleted_at")?,
    }))
}

fn restore_task_snapshot_in_tx(
    tx: &Transaction<'_>,
    snapshot: &TaskUndoSnapshot,
    restoring_task_ids: &HashSet<Uuid>,
    override_spawned_next: Option<Option<Uuid>>,
) -> CoreResult<Task> {
    let t = &snapshot.task;
    let existing_mod: Option<String> = tx
        .query_row(
            "SELECT modified_at FROM tasks WHERE id = ?1",
            [t.id.to_string()],
            |row| row.get(0),
        )
        .optional()?;

    let next_ts = match &existing_mod {
        Some(raw) => {
            let cur = parse_utc_col(raw.clone(), "tasks.modified_at")?;
            advance_from_max([cur, t.modified_at.clone()])
        }
        None => t.modified_at.advance_monotonically(),
    };

    // Guard parent/project references if the target container was deleted outside this snapshot.
    let resolved_project_id = match t.project_id {
        Some(pid) if t.deleted_at.is_none() => {
            if query_active_entity_exists(tx, "projects", pid)? {
                Some(pid)
            } else {
                None
            }
        }
        other => other,
    };

    let resolved_parent_id = match t.parent_task_id {
        Some(pid) if pid == t.id => None,
        Some(pid) if t.deleted_at.is_none() => {
            if restoring_task_ids.contains(&pid) || query_active_entity_exists(tx, "tasks", pid)? {
                Some(pid)
            } else {
                None
            }
        }
        other => other,
    };

    let repeat_rule_json = t
        .repeat_rule
        .as_ref()
        .map(RepeatRule::to_json_string)
        .transpose()?;
    let spawned_next = override_spawned_next.unwrap_or(snapshot.spawned_next_task_id);

    let project_str = resolved_project_id.map(|pid| pid.to_string());
    let parent_str = resolved_parent_id.map(|pid| pid.to_string());
    let spawned_str = spawned_next.map(|sid| sid.to_string());
    let estimated_i64 = t.estimated_minutes.map(i64::from);

    if existing_mod.is_some() {
        tx.execute(
            "UPDATE tasks
             SET title = ?1,
                 note = ?2,
                 project_id = ?3,
                 parent_task_id = ?4,
                 order_mode = ?5,
                 sort_key = ?6,
                 defer_at = ?7,
                 planned_at = ?8,
                 due_at = ?9,
                 flagged = ?10,
                 estimated_minutes = ?11,
                 repeat_rule = ?12,
                 notification_offsets_json = ?13,
                 spawned_next_task_id = ?14,
                 completed_at = ?15,
                 dropped_at = ?16,
                 created_at = ?17,
                 modified_at = ?18,
                 deleted_at = ?19
             WHERE id = ?20",
            params![
                &t.title,
                t.note.as_deref(),
                project_str.as_deref(),
                parent_str.as_deref(),
                t.order_mode.as_str(),
                &t.sort_key,
                t.defer_at.as_ref().map(|d| d.as_str()),
                t.planned_at.as_ref().map(|d| d.as_str()),
                t.due_at.as_ref().map(|d| d.as_str()),
                i64::from(t.flagged),
                estimated_i64,
                repeat_rule_json.as_deref(),
                t.notification_offsets_json.as_deref(),
                spawned_str.as_deref(),
                t.completed_at.as_ref().map(UtcTimestamp::as_str),
                t.dropped_at.as_ref().map(UtcTimestamp::as_str),
                t.created_at.as_str(),
                next_ts.as_str(),
                t.deleted_at.as_ref().map(UtcTimestamp::as_str),
                t.id.to_string(),
            ],
        )?;
    } else {
        tx.execute(
            "INSERT INTO tasks (
                id, title, note, project_id, parent_task_id,
                order_mode, sort_key, defer_at, planned_at, due_at, flagged,
                estimated_minutes, repeat_rule, notification_offsets_json,
                spawned_next_task_id, completed_at, dropped_at,
                created_at, modified_at, deleted_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10, ?11,
                ?12, ?13, ?14,
                ?15, ?16, ?17,
                ?18, ?19, ?20
             )",
            params![
                t.id.to_string(),
                &t.title,
                t.note.as_deref(),
                project_str.as_deref(),
                parent_str.as_deref(),
                t.order_mode.as_str(),
                &t.sort_key,
                t.defer_at.as_ref().map(|d| d.as_str()),
                t.planned_at.as_ref().map(|d| d.as_str()),
                t.due_at.as_ref().map(|d| d.as_str()),
                i64::from(t.flagged),
                estimated_i64,
                repeat_rule_json.as_deref(),
                t.notification_offsets_json.as_deref(),
                spawned_str.as_deref(),
                t.completed_at.as_ref().map(UtcTimestamp::as_str),
                t.dropped_at.as_ref().map(UtcTimestamp::as_str),
                t.created_at.as_str(),
                next_ts.as_str(),
                t.deleted_at.as_ref().map(UtcTimestamp::as_str),
            ],
        )?;
    }

    restore_task_tags_for_task_in_tx(tx, snapshot, &next_ts)?;

    Ok(Task {
        project_id: resolved_project_id,
        parent_task_id: resolved_parent_id,
        modified_at: next_ts,
        ..t.clone()
    })
}

fn restore_task_tags_for_task_in_tx(
    tx: &Transaction<'_>,
    snapshot: &TaskUndoSnapshot,
    commit_ts: &UtcTimestamp,
) -> CoreResult<()> {
    let task_id = snapshot.task.id;

    // Load all currently active task_tags for this task.
    let current_active: Vec<TaskTag> = {
        let mut stmt = tx.prepare(
            "SELECT id, task_id, tag_id, sort_key, created_at, modified_at, deleted_at
             FROM task_tags
             WHERE task_id = ?1 AND deleted_at IS NULL",
        )?;
        let raw = stmt
            .query_map([task_id.to_string()], extract_raw_task_tag_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        raw.into_iter()
            .map(decode_task_tag)
            .collect::<CoreResult<Vec<_>>>()?
    };

    // If the restored task itself is soft-deleted, soft-delete all active links on it.
    if snapshot.task.deleted_at.is_some() {
        for link in current_active {
            let link_ts = advance_from_max([link.modified_at, commit_ts.clone()]);
            tx.execute(
                "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
                (link_ts.as_str(), link.id.to_string()),
            )?;
        }
        return Ok(());
    }

    if !snapshot.task_tags.is_empty() {
        let desired_by_id: HashMap<Uuid, &TaskTag> = snapshot
            .task_tags
            .iter()
            .filter(|tt| tt.deleted_at.is_none())
            .map(|tt| (tt.id, tt))
            .collect();

        // Soft-delete any active link that is not one of the exact desired link rows so
        // resurrecting the snapshot's exact link rows can never collide with
        // `idx_task_tags_active_pair_unique`.
        for cur in &current_active {
            if !desired_by_id.contains_key(&cur.id) {
                let link_ts = advance_from_max([cur.modified_at.clone(), commit_ts.clone()]);
                tx.execute(
                    "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
                    (link_ts.as_str(), cur.id.to_string()),
                )?;
            }
        }

        for link in &snapshot.task_tags {
            if link.deleted_at.is_some() {
                continue;
            }
            if !tag_row_exists(tx, link.tag_id)? {
                continue;
            }
            restore_single_task_tag_link_in_tx(tx, link)?;
        }
        return Ok(());
    }

    // Fallback path when caller constructed `TaskUndoSnapshot` with `tag_ids` only.
    let desired_set: HashSet<Uuid> = snapshot.tag_ids.iter().copied().collect();
    for cur in &current_active {
        if !desired_set.contains(&cur.tag_id) {
            let link_ts = advance_from_max([cur.modified_at.clone(), commit_ts.clone()]);
            tx.execute(
                "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
                (link_ts.as_str(), cur.id.to_string()),
            )?;
        }
    }

    if !snapshot.tag_ids.is_empty() {
        let keys = generate_n_sort_keys_between(None, None, snapshot.tag_ids.len())?;
        let active_by_tag: HashMap<Uuid, TaskTag> = current_active
            .into_iter()
            .filter(|l| desired_set.contains(&l.tag_id))
            .map(|l| (l.tag_id, l))
            .collect();
        for (&tag_id, sort_key) in snapshot.tag_ids.iter().zip(keys.iter()) {
            if !tag_row_exists(tx, tag_id)? {
                continue;
            }
            if let Some(existing) = active_by_tag.get(&tag_id) {
                if existing.sort_key != *sort_key {
                    let link_ts =
                        advance_from_max([existing.modified_at.clone(), commit_ts.clone()]);
                    tx.execute(
                        "UPDATE task_tags SET sort_key = ?1, modified_at = ?2 WHERE id = ?3",
                        (sort_key, link_ts.as_str(), existing.id.to_string()),
                    )?;
                }
            } else {
                let _ = attach_or_restore_task_tag(tx, task_id, tag_id, sort_key)?;
            }
        }
    }

    Ok(())
}

fn restore_single_task_tag_link_in_tx(tx: &Transaction<'_>, link: &TaskTag) -> CoreResult<()> {
    // Check if another active row already covers `(task_id, tag_id)` with a different `id`.
    let conflicting: Option<(String, String)> = tx
        .query_row(
            "SELECT id, modified_at
             FROM task_tags
             WHERE task_id = ?1 AND tag_id = ?2 AND deleted_at IS NULL AND id <> ?3",
            (
                link.task_id.to_string(),
                link.tag_id.to_string(),
                link.id.to_string(),
            ),
            |row| Ok((row.get(0)?, row.get(1)?)),
        )
        .optional()?;
    if let Some((conflict_id, conflict_mod)) = conflicting {
        let ts = parse_utc_col(conflict_mod, "task_tags.modified_at")?.advance_monotonically();
        tx.execute(
            "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
            (ts.as_str(), conflict_id),
        )?;
    }

    let existing_mod: Option<String> = tx
        .query_row(
            "SELECT modified_at FROM task_tags WHERE id = ?1",
            [link.id.to_string()],
            |row| row.get(0),
        )
        .optional()?;

    match existing_mod {
        Some(raw) => {
            let cur = parse_utc_col(raw, "task_tags.modified_at")?;
            let next_ts = advance_from_max([cur, link.modified_at.clone()]);
            tx.execute(
                "UPDATE task_tags
                 SET task_id = ?1, tag_id = ?2, sort_key = ?3, deleted_at = NULL, modified_at = ?4
                 WHERE id = ?5",
                (
                    link.task_id.to_string(),
                    link.tag_id.to_string(),
                    &link.sort_key,
                    next_ts.as_str(),
                    link.id.to_string(),
                ),
            )?;
        }
        None => {
            let next_ts = link.modified_at.advance_monotonically();
            tx.execute(
                "INSERT INTO task_tags (id, task_id, tag_id, sort_key, created_at, modified_at, deleted_at)
                 VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
                (
                    link.id.to_string(),
                    link.task_id.to_string(),
                    link.tag_id.to_string(),
                    &link.sort_key,
                    link.created_at.as_str(),
                    next_ts.as_str(),
                ),
            )?;
        }
    }
    Ok(())
}

fn tag_row_exists(tx: &Transaction<'_>, tag_id: Uuid) -> CoreResult<bool> {
    let found: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM tags WHERE id = ?1 LIMIT 1",
            [tag_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

fn soft_delete_tasks_by_ids_in_tx(tx: &Transaction<'_>, task_ids: &[Uuid]) -> CoreResult<()> {
    if task_ids.is_empty() {
        return Ok(());
    }

    let mut active_tasks: Vec<(Uuid, UtcTimestamp)> = Vec::new();
    let mut active_links: Vec<(Uuid, UtcTimestamp)> = Vec::new();

    for chunk in task_ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len(), 1);
        let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();

        let task_sql = format!(
            "SELECT id, modified_at FROM tasks WHERE deleted_at IS NULL AND id IN ({placeholders})"
        );
        let mut stmt = tx.prepare(&task_sql)?;
        let raw_tasks: Vec<(String, String)> = stmt
            .query_map(params_from_iter(params.iter()), |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        for (tid, tmod) in raw_tasks {
            active_tasks.push((
                parse_uuid_col(tid, "tasks.id")?,
                parse_utc_col(tmod, "tasks.modified_at")?,
            ));
        }

        let link_sql = format!(
            "SELECT id, modified_at
             FROM task_tags
             WHERE deleted_at IS NULL AND task_id IN ({placeholders})"
        );
        let mut link_stmt = tx.prepare(&link_sql)?;
        let raw_links: Vec<(String, String)> = link_stmt
            .query_map(params_from_iter(params.iter()), |row| {
                Ok((row.get(0)?, row.get(1)?))
            })?
            .collect::<rusqlite::Result<_>>()?;
        for (lid, lmod) in raw_links {
            active_links.push((
                parse_uuid_col(lid, "task_tags.id")?,
                parse_utc_col(lmod, "task_tags.modified_at")?,
            ));
        }
    }

    if active_tasks.is_empty() && active_links.is_empty() {
        return Ok(());
    }

    let commit_ts = advance_from_max(
        active_tasks
            .iter()
            .map(|(_, m)| m.clone())
            .chain(active_links.iter().map(|(_, m)| m.clone())),
    );

    for (link_id, _) in active_links {
        tx.execute(
            "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
            (commit_ts.as_str(), link_id.to_string()),
        )?;
    }

    let deleted_ids: Vec<Uuid> = active_tasks.iter().map(|(tid, _)| *tid).collect();
    for tid in &deleted_ids {
        tx.execute(
            "UPDATE tasks SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
            (commit_ts.as_str(), tid.to_string()),
        )?;
    }

    clear_task_notification_state(tx, &deleted_ids)?;
    Ok(())
}

/// Checks whether a spawned repeating successor is still completely untouched relative to its
/// originally spawned snapshot (so repeated Undo -> Redo -> Undo cycles remain cleanly reversible
/// while any genuine user edit preserves the successor).
fn is_spawned_successor_unedited(
    tx: &Transaction<'_>,
    current: &TaskUndoSnapshot,
    spawned: &TaskUndoSnapshot,
) -> CoreResult<bool> {
    let c = &current.task;
    let s = &spawned.task;

    if c.deleted_at.is_some()
        || c.completed_at.is_some()
        || c.dropped_at.is_some()
        || current.spawned_next_task_id.is_some()
    {
        return Ok(false);
    }

    let has_children: Option<i64> = tx
        .query_row(
            "SELECT 1 FROM tasks WHERE parent_task_id = ?1 AND deleted_at IS NULL LIMIT 1",
            [c.id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    if has_children.is_some() {
        return Ok(false);
    }

    let business_fields_match = c.title == s.title
        && c.note == s.note
        && c.project_id == s.project_id
        && c.parent_task_id == s.parent_task_id
        && c.order_mode == s.order_mode
        && c.sort_key == s.sort_key
        && c.defer_at == s.defer_at
        && c.planned_at == s.planned_at
        && c.due_at == s.due_at
        && c.flagged == s.flagged
        && c.estimated_minutes == s.estimated_minutes
        && c.repeat_rule == s.repeat_rule
        && c.notification_offsets_json == s.notification_offsets_json
        && current.tag_ids == spawned.tag_ids;

    Ok(business_fields_match)
}

fn restore_project_row_in_tx(
    tx: &Transaction<'_>,
    p: &Project,
    restoring_folder_ids: &HashSet<Uuid>,
) -> CoreResult<Project> {
    let existing = load_any_project(tx, p.id)?;
    let next_ts = match &existing {
        Some(cur) => advance_from_max([cur.modified_at.clone(), p.modified_at.clone()]),
        None => p.modified_at.advance_monotonically(),
    };

    let resolved_folder_id = match p.folder_id {
        Some(fid) if p.deleted_at.is_none() => {
            if restoring_folder_ids.contains(&fid)
                || query_active_entity_exists(tx, "folders", fid)?
            {
                Some(fid)
            } else {
                None
            }
        }
        other => other,
    };

    let folder_str = resolved_folder_id.map(|fid| fid.to_string());
    let review_days_i64 = p.review_interval_days.map(i64::from);

    if existing.is_some() {
        tx.execute(
            "UPDATE projects
             SET title = ?1,
                 note = ?2,
                 folder_id = ?3,
                 sort_key = ?4,
                 project_type = ?5,
                 status = ?6,
                 defer_at = ?7,
                 planned_at = ?8,
                 due_at = ?9,
                 flagged = ?10,
                 auto_complete = ?11,
                 review_interval_days = ?12,
                 last_reviewed_at = ?13,
                 next_review_at = ?14,
                 completed_at = ?15,
                 dropped_at = ?16,
                 created_at = ?17,
                 modified_at = ?18,
                 deleted_at = ?19
             WHERE id = ?20",
            params![
                &p.title,
                p.note.as_deref(),
                folder_str.as_deref(),
                &p.sort_key,
                p.project_type.as_str(),
                p.status.as_str(),
                p.defer_at.as_ref().map(|d| d.as_str()),
                p.planned_at.as_ref().map(|d| d.as_str()),
                p.due_at.as_ref().map(|d| d.as_str()),
                i64::from(p.flagged),
                i64::from(p.auto_complete),
                review_days_i64,
                p.last_reviewed_at.as_ref().map(UtcTimestamp::as_str),
                p.next_review_at.as_ref().map(UtcTimestamp::as_str),
                p.completed_at.as_ref().map(UtcTimestamp::as_str),
                p.dropped_at.as_ref().map(UtcTimestamp::as_str),
                p.created_at.as_str(),
                next_ts.as_str(),
                p.deleted_at.as_ref().map(UtcTimestamp::as_str),
                p.id.to_string(),
            ],
        )?;
    } else {
        tx.execute(
            "INSERT INTO projects (
                id, title, note, folder_id, sort_key,
                project_type, status, defer_at, planned_at, due_at,
                flagged, auto_complete, review_interval_days,
                last_reviewed_at, next_review_at, completed_at, dropped_at,
                created_at, modified_at, deleted_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10,
                ?11, ?12, ?13,
                ?14, ?15, ?16, ?17,
                ?18, ?19, ?20
             )",
            params![
                p.id.to_string(),
                &p.title,
                p.note.as_deref(),
                folder_str.as_deref(),
                &p.sort_key,
                p.project_type.as_str(),
                p.status.as_str(),
                p.defer_at.as_ref().map(|d| d.as_str()),
                p.planned_at.as_ref().map(|d| d.as_str()),
                p.due_at.as_ref().map(|d| d.as_str()),
                i64::from(p.flagged),
                i64::from(p.auto_complete),
                review_days_i64,
                p.last_reviewed_at.as_ref().map(UtcTimestamp::as_str),
                p.next_review_at.as_ref().map(UtcTimestamp::as_str),
                p.completed_at.as_ref().map(UtcTimestamp::as_str),
                p.dropped_at.as_ref().map(UtcTimestamp::as_str),
                p.created_at.as_str(),
                next_ts.as_str(),
                p.deleted_at.as_ref().map(UtcTimestamp::as_str),
            ],
        )?;
    }

    Ok(Project {
        folder_id: resolved_folder_id,
        modified_at: next_ts,
        ..p.clone()
    })
}

fn restore_folder_row_in_tx(
    tx: &Transaction<'_>,
    f: &Folder,
    restoring_folder_ids: &HashSet<Uuid>,
) -> CoreResult<Folder> {
    let existing = load_any_folder(tx, f.id)?;
    let next_ts = match &existing {
        Some(cur) => advance_from_max([cur.modified_at.clone(), f.modified_at.clone()]),
        None => f.modified_at.advance_monotonically(),
    };

    let resolved_parent = match f.parent_folder_id {
        Some(pid) if pid == f.id => None,
        Some(pid) if f.deleted_at.is_none() => {
            if restoring_folder_ids.contains(&pid)
                || query_active_entity_exists(tx, "folders", pid)?
            {
                Some(pid)
            } else {
                None
            }
        }
        other => other,
    };

    let parent_str = resolved_parent.map(|pid| pid.to_string());
    if existing.is_some() {
        tx.execute(
            "UPDATE folders
             SET title = ?1,
                 parent_folder_id = ?2,
                 sort_key = ?3,
                 created_at = ?4,
                 modified_at = ?5,
                 deleted_at = ?6
             WHERE id = ?7",
            (
                &f.title,
                parent_str.as_deref(),
                &f.sort_key,
                f.created_at.as_str(),
                next_ts.as_str(),
                f.deleted_at.as_ref().map(UtcTimestamp::as_str),
                f.id.to_string(),
            ),
        )?;
    } else {
        tx.execute(
            "INSERT INTO folders (id, title, parent_folder_id, sort_key, created_at, modified_at, deleted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7)",
            (
                f.id.to_string(),
                &f.title,
                parent_str.as_deref(),
                &f.sort_key,
                f.created_at.as_str(),
                next_ts.as_str(),
                f.deleted_at.as_ref().map(UtcTimestamp::as_str),
            ),
        )?;
    }

    Ok(Folder {
        parent_folder_id: resolved_parent,
        modified_at: next_ts,
        ..f.clone()
    })
}

fn restore_tag_row_in_tx(
    tx: &Transaction<'_>,
    tg: &Tag,
    restoring_tag_ids: &HashSet<Uuid>,
) -> CoreResult<Tag> {
    let existing = load_any_tag(tx, tg.id)?;
    let next_ts = match &existing {
        Some(cur) => advance_from_max([cur.modified_at.clone(), tg.modified_at.clone()]),
        None => tg.modified_at.advance_monotonically(),
    };

    let resolved_parent = match tg.parent_tag_id {
        Some(pid) if pid == tg.id => None,
        Some(pid) if tg.deleted_at.is_none() => {
            if restoring_tag_ids.contains(&pid) || query_active_entity_exists(tx, "tags", pid)? {
                Some(pid)
            } else {
                None
            }
        }
        other => other,
    };

    let parent_str = resolved_parent.map(|pid| pid.to_string());
    let write_res = if existing.is_some() {
        tx.execute(
            "UPDATE tags
             SET title = ?1,
                 sort_key = ?2,
                 parent_tag_id = ?3,
                 status = ?4,
                 children_mutually_exclusive = ?5,
                 created_at = ?6,
                 modified_at = ?7,
                 deleted_at = ?8
             WHERE id = ?9",
            (
                &tg.title,
                &tg.sort_key,
                parent_str.as_deref(),
                tg.status.as_str(),
                i64::from(tg.children_mutually_exclusive),
                tg.created_at.as_str(),
                next_ts.as_str(),
                tg.deleted_at.as_ref().map(UtcTimestamp::as_str),
                tg.id.to_string(),
            ),
        )
    } else {
        tx.execute(
            "INSERT INTO tags (
                id, title, sort_key, parent_tag_id, status,
                children_mutually_exclusive, created_at, modified_at, deleted_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9)",
            (
                tg.id.to_string(),
                &tg.title,
                &tg.sort_key,
                parent_str.as_deref(),
                tg.status.as_str(),
                i64::from(tg.children_mutually_exclusive),
                tg.created_at.as_str(),
                next_ts.as_str(),
                tg.deleted_at.as_ref().map(UtcTimestamp::as_str),
            ),
        )
    };

    if let Err(err) = write_res {
        if is_unique_constraint_violation(&err) {
            return Err(CoreError::Validation(format!(
                "tag '{}' already exists",
                tg.title
            )));
        }
        return Err(CoreError::Database(err));
    }

    Ok(Tag {
        parent_tag_id: resolved_parent,
        modified_at: next_ts,
        ..tg.clone()
    })
}

/// Orders tasks in topological parent-before-child order (preserving deterministic sibling order).
pub(crate) fn topological_task_ids(tasks: &[Task]) -> Vec<Uuid> {
    let id_set: HashSet<Uuid> = tasks.iter().map(|t| t.id).collect();
    let mut children_by_parent: HashMap<Option<Uuid>, Vec<Uuid>> = HashMap::new();
    for t in tasks {
        let parent_key = t.parent_task_id.filter(|pid| id_set.contains(pid));
        children_by_parent.entry(parent_key).or_default().push(t.id);
    }

    let mut ordered = Vec::with_capacity(tasks.len());
    let mut visited = HashSet::with_capacity(tasks.len());
    let mut queue = VecDeque::new();

    if let Some(roots) = children_by_parent.get(&None) {
        for &id in roots {
            if visited.insert(id) {
                queue.push_back(id);
            }
        }
    }

    while let Some(id) = queue.pop_front() {
        ordered.push(id);
        if let Some(children) = children_by_parent.get(&Some(id)) {
            for &cid in children {
                if visited.insert(cid) {
                    queue.push_back(cid);
                }
            }
        }
    }

    // Safety fallback for any disconnected/cyclic rows.
    for t in tasks {
        if visited.insert(t.id) {
            ordered.push(t.id);
        }
    }
    ordered
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::*;
    use crate::domain::{
        OrderMode, ProjectType, RepeatAnchor, RepeatRule, RepeatUnit, TagStatus,
        TaskLifecycleStatus, normalize_defer_at, normalize_due_at,
    };
    use crate::storage::{
        CreateFolderInput, CreatePerspectiveInput, CreateProjectInput, CreateTagInput,
        CreateTaskInput, UpdateTaskInput,
    };

    fn fixed_now_local() -> chrono::NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap()
    }

    #[test]
    fn task_and_action_group_subtree_delete_and_restore_is_lossless_and_idempotent() {
        let mut storage = Storage::open_in_memory().unwrap();
        let project = storage
            .create_project(CreateProjectInput {
                title: "Q4 发布".to_string(),
                ..Default::default()
            })
            .unwrap();
        let tag_a = storage
            .create_tag(CreateTagInput {
                title: "高优先".to_string(),
                ..Default::default()
            })
            .unwrap();
        let tag_b = storage
            .create_tag(CreateTagInput {
                title: "电脑前".to_string(),
                ..Default::default()
            })
            .unwrap();

        let parent = storage
            .create_task(CreateTaskInput {
                title: "上线准备行动组".to_string(),
                note: Some("检查所有发布清单".to_string()),
                project_id: Some(project.id),
                order_mode: OrderMode::Sequential,
                defer_at: Some(normalize_defer_at("2026-12-07 08:00").unwrap()),
                due_at: Some(normalize_due_at("2026-12-10 18:00").unwrap()),
                flagged: true,
                estimated_minutes: Some(90),
                tag_ids: vec![tag_a.id, tag_b.id],
                ..Default::default()
            })
            .unwrap();

        let child = storage
            .create_task(CreateTaskInput {
                title: "编写发布说明".to_string(),
                note: Some("附变更记录".to_string()),
                project_id: Some(project.id),
                parent_task_id: Some(parent.id),
                estimated_minutes: Some(30),
                tag_ids: vec![tag_b.id],
                ..Default::default()
            })
            .unwrap();

        let grandchild = storage
            .create_task(CreateTaskInput {
                title: "核对版本号".to_string(),
                project_id: Some(project.id),
                parent_task_id: Some(child.id),
                flagged: true,
                tag_ids: vec![tag_a.id],
                ..Default::default()
            })
            .unwrap();

        let before_subtree = storage
            .capture_task_subtree_snapshot(parent.id)
            .unwrap()
            .expect("subtree snapshot should exist");
        assert_eq!(before_subtree.tasks.len(), 3);
        assert_eq!(before_subtree.tasks[0].task.id, parent.id);
        assert_eq!(before_subtree.tasks[0].tag_ids, vec![tag_a.id, tag_b.id]);
        assert_eq!(before_subtree.tasks[1].task.id, child.id);
        assert_eq!(before_subtree.tasks[1].tag_ids, vec![tag_b.id]);
        assert_eq!(before_subtree.tasks[2].task.id, grandchild.id);
        assert_eq!(before_subtree.tasks[2].tag_ids, vec![tag_a.id]);

        // Soft-delete the entire action group.
        storage.soft_delete_task(parent.id).unwrap();
        assert!(storage.get_task(parent.id).unwrap().is_none());
        assert!(storage.get_task(child.id).unwrap().is_none());
        assert!(storage.get_task(grandchild.id).unwrap().is_none());

        // Restore subtree (and call a second time to verify idempotency).
        for _ in 0..2 {
            let restored_root = storage
                .restore_task_subtree_snapshot(&before_subtree)
                .unwrap();
            assert_eq!(restored_root.id, parent.id);
            assert_eq!(restored_root.deleted_at, None);
            assert_eq!(restored_root.title, parent.title);
            assert_eq!(restored_root.note, parent.note);
            assert_eq!(restored_root.project_id, Some(project.id));
            assert_eq!(restored_root.order_mode, OrderMode::Sequential);
            assert_eq!(restored_root.sort_key, parent.sort_key);
            assert_eq!(restored_root.defer_at, parent.defer_at);
            assert_eq!(restored_root.due_at, parent.due_at);
            assert!(restored_root.flagged);
            assert_eq!(restored_root.estimated_minutes, Some(90));
            assert_eq!(restored_root.created_at, parent.created_at);
        }

        let parent_detail = storage.get_task_detail(parent.id).unwrap().unwrap();
        let parent_tags: Vec<Uuid> = parent_detail.tags.iter().map(|t| t.id).collect();
        assert_eq!(parent_tags, vec![tag_a.id, tag_b.id]);

        let child_detail = storage.get_task_detail(child.id).unwrap().unwrap();
        assert_eq!(child_detail.task.parent_task_id, Some(parent.id));
        assert_eq!(
            child_detail.tags.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![tag_b.id]
        );

        let grand_detail = storage.get_task_detail(grandchild.id).unwrap().unwrap();
        assert_eq!(grand_detail.task.parent_task_id, Some(child.id));
        assert_eq!(
            grand_detail.tags.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![tag_a.id]
        );

        // Redo deletion cleanly soft-deletes all 3 rows again.
        storage
            .soft_delete_task_subtree_snapshot(&before_subtree)
            .unwrap();
        assert!(storage.get_task(parent.id).unwrap().is_none());
        assert!(storage.get_task(child.id).unwrap().is_none());
        assert!(storage.get_task(grandchild.id).unwrap().is_none());
    }

    #[test]
    fn repeating_task_completion_undo_cleans_untouched_successor_and_redo_restores_across_cycles() {
        let mut storage = Storage::open_in_memory().unwrap();
        let tag = storage
            .create_tag(CreateTagInput {
                title: "例行".to_string(),
                ..Default::default()
            })
            .unwrap();

        let rule = RepeatRule {
            anchor: RepeatAnchor::FixedSchedule,
            unit: RepeatUnit::Weeks,
            interval: 1,
            weekdays: Vec::new(),
            anchor_day: None,
            ..RepeatRule::default()
        };

        let task = storage
            .create_task(CreateTaskInput {
                title: "每周周报".to_string(),
                due_at: Some(normalize_due_at("2026-12-07 18:00").unwrap()),
                repeat_rule: Some(rule),
                tag_ids: vec![tag.id],
                ..Default::default()
            })
            .unwrap();

        let before = storage.capture_task_snapshot(task.id).unwrap().unwrap();
        let res = storage
            .set_task_status_at(task.id, TaskLifecycleStatus::Completed, fixed_now_local())
            .unwrap();
        let spawned_view = res
            .spawned_next_task
            .as_ref()
            .expect("completing repeating task must spawn successor");
        let spawned_id = spawned_view.task.id;

        let after = storage.capture_task_snapshot(task.id).unwrap().unwrap();
        let spawned_snap = storage.capture_task_snapshot(spawned_id).unwrap().unwrap();
        assert_eq!(after.spawned_next_task_id, Some(spawned_id));

        let completion_snap = TaskCompletionUndoSnapshot {
            before_task: before,
            after_task: after,
            spawned_next_task: Some(spawned_snap),
            auto_completed_project_before: None,
            auto_completed_project_after: None,
        };

        // Run TWO full Undo -> Redo cycles to confirm Undo #2 still recognizes the resurrected
        // successor as unedited and cleans it up cleanly.
        for cycle in 0..2 {
            let undo_out = storage.undo_task_completion(&completion_snap).unwrap();
            assert_eq!(
                undo_out.task.lifecycle_status(),
                TaskLifecycleStatus::Active,
                "cycle {cycle}: original task should be reopened"
            );
            assert_eq!(undo_out.cleaned_spawned_task_id, Some(spawned_id));
            assert_eq!(undo_out.preserved_edited_successor_id, None);
            assert!(
                storage.get_task(spawned_id).unwrap().is_none(),
                "cycle {cycle}: untouched spawned successor should be soft-deleted"
            );
            let reopened_snap = storage.capture_task_snapshot(task.id).unwrap().unwrap();
            assert_eq!(reopened_snap.spawned_next_task_id, None);

            let redo_out = storage.redo_task_completion(&completion_snap).unwrap();
            assert_eq!(
                redo_out.task.lifecycle_status(),
                TaskLifecycleStatus::Completed
            );
            assert_eq!(redo_out.restored_spawned_task_id, Some(spawned_id));
            let succ_detail = storage
                .get_task_detail(spawned_id)
                .unwrap()
                .expect("cycle {cycle}: redo must resurrect spawned successor");
            assert_eq!(succ_detail.task.title, "每周周报");
            assert_eq!(
                succ_detail.tags.iter().map(|t| t.id).collect::<Vec<_>>(),
                vec![tag.id]
            );
        }
    }

    #[test]
    fn repeating_task_undo_preserves_independently_edited_successor() {
        let mut storage = Storage::open_in_memory().unwrap();
        let rule = RepeatRule {
            anchor: RepeatAnchor::FixedSchedule,
            unit: RepeatUnit::Days,
            interval: 1,
            weekdays: Vec::new(),
            anchor_day: None,
            ..RepeatRule::default()
        };
        let task = storage
            .create_task(CreateTaskInput {
                title: "每日打卡".to_string(),
                due_at: Some(normalize_due_at("2026-12-07 20:00").unwrap()),
                repeat_rule: Some(rule),
                ..Default::default()
            })
            .unwrap();

        let before = storage.capture_task_snapshot(task.id).unwrap().unwrap();
        let res = storage
            .set_task_status_at(task.id, TaskLifecycleStatus::Completed, fixed_now_local())
            .unwrap();
        let spawned_id = res.spawned_next_task.unwrap().task.id;
        let after = storage.capture_task_snapshot(task.id).unwrap().unwrap();
        let spawned_snap = storage.capture_task_snapshot(spawned_id).unwrap().unwrap();

        // User independently edits the spawned successor.
        storage
            .update_task(
                spawned_id,
                UpdateTaskInput {
                    title: Some("明日特别打卡".to_string()),
                    ..Default::default()
                },
            )
            .unwrap();

        let completion_snap = TaskCompletionUndoSnapshot {
            before_task: before,
            after_task: after,
            spawned_next_task: Some(spawned_snap),
            auto_completed_project_before: None,
            auto_completed_project_after: None,
        };

        let undo_out = storage.undo_task_completion(&completion_snap).unwrap();
        assert_eq!(
            undo_out.task.lifecycle_status(),
            TaskLifecycleStatus::Active
        );
        assert_eq!(undo_out.cleaned_spawned_task_id, None);
        assert_eq!(undo_out.preserved_edited_successor_id, Some(spawned_id));

        // Edited successor stays alive with user's edits intact, and lineage pointer stays set.
        let preserved = storage.get_task(spawned_id).unwrap().unwrap();
        assert_eq!(preserved.title, "明日特别打卡");
        let reopened_snap = storage.capture_task_snapshot(task.id).unwrap().unwrap();
        assert_eq!(reopened_snap.spawned_next_task_id, Some(spawned_id));
    }

    #[test]
    fn auto_complete_project_rolls_back_and_redoes_atomically_with_task() {
        let mut storage = Storage::open_in_memory().unwrap();
        let project = storage
            .create_project(CreateProjectInput {
                title: "自动完成项目".to_string(),
                auto_complete: true,
                project_type: ProjectType::Sequential,
                ..Default::default()
            })
            .unwrap();
        let task = storage
            .create_task(CreateTaskInput {
                title: "唯一任务".to_string(),
                project_id: Some(project.id),
                ..Default::default()
            })
            .unwrap();

        let before_task = storage.capture_task_snapshot(task.id).unwrap().unwrap();
        let res = storage
            .set_task_status_at(task.id, TaskLifecycleStatus::Completed, fixed_now_local())
            .unwrap();
        let after_project = res
            .auto_completed_project
            .expect("project should auto-complete");
        assert_eq!(after_project.status, ProjectStatus::Completed);

        let after_task = storage.capture_task_snapshot(task.id).unwrap().unwrap();
        let snap = TaskCompletionUndoSnapshot {
            before_task,
            after_task,
            spawned_next_task: None,
            auto_completed_project_before: Some(project.clone()),
            auto_completed_project_after: Some(after_project),
        };

        let undo_out = storage.undo_task_completion(&snap).unwrap();
        assert_eq!(
            undo_out.task.lifecycle_status(),
            TaskLifecycleStatus::Active
        );
        assert_eq!(
            storage.get_project(project.id).unwrap().unwrap().status,
            ProjectStatus::Active
        );

        let redo_out = storage.redo_task_completion(&snap).unwrap();
        assert_eq!(
            redo_out.task.lifecycle_status(),
            TaskLifecycleStatus::Completed
        );
        assert_eq!(
            storage.get_project(project.id).unwrap().unwrap().status,
            ProjectStatus::Completed
        );
    }

    #[test]
    fn project_folder_tag_and_perspective_cascade_delete_and_full_restore() {
        let mut storage = Storage::open_in_memory().unwrap();

        // 1. Folder with child folder + child project
        let parent_folder = storage
            .create_folder(CreateFolderInput {
                title: "工作".to_string(),
                ..Default::default()
            })
            .unwrap();
        let child_folder = storage
            .create_folder(CreateFolderInput {
                title: "研发".to_string(),
                parent_folder_id: Some(parent_folder.id),
                ..Default::default()
            })
            .unwrap();
        let project = storage
            .create_project(CreateProjectInput {
                title: "核心重构".to_string(),
                folder_id: Some(parent_folder.id),
                flagged: true,
                ..Default::default()
            })
            .unwrap();

        // 2. Tags (parent + child) attached to tasks inside the project
        let parent_tag = storage
            .create_tag(CreateTagInput {
                title: "办公室".to_string(),
                ..Default::default()
            })
            .unwrap();
        let child_tag = storage
            .create_tag(CreateTagInput {
                title: "会议室".to_string(),
                parent_tag_id: Some(parent_tag.id),
                status: TagStatus::OnHold,
                ..Default::default()
            })
            .unwrap();

        let p_task = storage
            .create_task(CreateTaskInput {
                title: "架构评审".to_string(),
                project_id: Some(project.id),
                tag_ids: vec![parent_tag.id, child_tag.id],
                ..Default::default()
            })
            .unwrap();
        let p_subtask = storage
            .create_task(CreateTaskInput {
                title: "整理会议纪要".to_string(),
                project_id: Some(project.id),
                parent_task_id: Some(p_task.id),
                tag_ids: vec![parent_tag.id],
                ..Default::default()
            })
            .unwrap();

        // Test Project cascade soft-delete + full restore
        let proj_snap = storage
            .capture_project_subtree_snapshot(project.id)
            .unwrap()
            .unwrap();
        assert_eq!(proj_snap.tasks.len(), 2);
        storage.soft_delete_project(project.id).unwrap();
        assert!(storage.get_project(project.id).unwrap().is_none());
        assert!(storage.get_task(p_task.id).unwrap().is_none());
        assert!(storage.get_task(p_subtask.id).unwrap().is_none());

        storage
            .restore_project_subtree_snapshot(&proj_snap)
            .unwrap();
        assert!(storage.get_project(project.id).unwrap().is_some());
        let restored_p_task = storage.get_task_detail(p_task.id).unwrap().unwrap();
        assert_eq!(
            restored_p_task
                .tags
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![parent_tag.id, child_tag.id]
        );
        assert_eq!(
            storage
                .get_task(p_subtask.id)
                .unwrap()
                .unwrap()
                .parent_task_id,
            Some(p_task.id)
        );

        // Test Folder soft-delete (promotes child_folder & project to root) + restore
        let folder_snap = storage
            .capture_folder_subtree_snapshot(parent_folder.id)
            .unwrap()
            .unwrap();
        assert_eq!(folder_snap.child_folders.len(), 1);
        assert_eq!(folder_snap.child_projects.len(), 1);

        storage.soft_delete_folder(parent_folder.id).unwrap();
        assert!(storage.get_folder(parent_folder.id).unwrap().is_none());
        assert_eq!(
            storage
                .get_folder(child_folder.id)
                .unwrap()
                .unwrap()
                .parent_folder_id,
            None
        );
        assert_eq!(
            storage.get_project(project.id).unwrap().unwrap().folder_id,
            None
        );

        storage
            .restore_folder_subtree_snapshot(&folder_snap)
            .unwrap();
        assert!(storage.get_folder(parent_folder.id).unwrap().is_some());
        assert_eq!(
            storage
                .get_folder(child_folder.id)
                .unwrap()
                .unwrap()
                .parent_folder_id,
            Some(parent_folder.id)
        );
        assert_eq!(
            storage.get_project(project.id).unwrap().unwrap().folder_id,
            Some(parent_folder.id)
        );

        // Test Tag soft-delete (promotes child_tag + deletes task_tags) + restore
        let tag_snap = storage
            .capture_tag_subtree_snapshot(parent_tag.id)
            .unwrap()
            .unwrap();
        assert_eq!(tag_snap.child_tags.len(), 1);
        assert_eq!(tag_snap.task_tags.len(), 2);

        storage.soft_delete_tag(parent_tag.id).unwrap();
        assert!(storage.get_tag(parent_tag.id).unwrap().is_none());
        assert_eq!(
            storage
                .get_tag(child_tag.id)
                .unwrap()
                .unwrap()
                .parent_tag_id,
            None
        );
        assert_eq!(
            storage
                .get_task_detail(p_task.id)
                .unwrap()
                .unwrap()
                .tags
                .iter()
                .map(|t| t.id)
                .collect::<Vec<_>>(),
            vec![child_tag.id]
        );

        storage.restore_tag_subtree_snapshot(&tag_snap).unwrap();
        assert!(storage.get_tag(parent_tag.id).unwrap().is_some());
        assert_eq!(
            storage
                .get_tag(child_tag.id)
                .unwrap()
                .unwrap()
                .parent_tag_id,
            Some(parent_tag.id)
        );
        let restored_tags: Vec<Uuid> = storage
            .get_task_detail(p_task.id)
            .unwrap()
            .unwrap()
            .tags
            .iter()
            .map(|t| t.id)
            .collect();
        assert_eq!(restored_tags, vec![parent_tag.id, child_tag.id]);

        // Test duplicate tag title conflict on restore returns Validation error cleanly
        storage.soft_delete_tag(parent_tag.id).unwrap();
        let _duplicate = storage
            .create_tag(CreateTagInput {
                title: "办公室".to_string(),
                ..Default::default()
            })
            .unwrap();
        let err = storage
            .restore_tag_subtree_snapshot(&tag_snap)
            .expect_err("restoring deleted tag when active duplicate title exists should fail");
        assert!(matches!(err, CoreError::Validation(_)));

        // Test Custom Perspective soft-delete + restore
        let persp = storage
            .create_perspective(CreatePerspectiveInput {
                title: "今日重点".to_string(),
                icon: Some("⭐".to_string()),
                filter_rules_json: r#"{"version":1,"rule":{"kind":"all","rules":[]}}"#.to_string(),
                group_by: Some("project".to_string()),
                sort_by: Some("due".to_string()),
                sort_order: SortOrder::Asc,
                ..Default::default()
            })
            .unwrap();
        let persp_snap = storage
            .capture_perspective_snapshot(persp.id)
            .unwrap()
            .unwrap();
        storage.soft_delete_perspective(persp.id).unwrap();
        assert!(storage.get_perspective(persp.id).unwrap().is_none());
        let restored_persp = storage.restore_perspective_snapshot(&persp_snap).unwrap();
        assert_eq!(restored_persp.title, "今日重点");
        assert_eq!(restored_persp.icon.as_deref(), Some("⭐"));
        assert!(storage.get_perspective(persp.id).unwrap().is_some());
    }

    #[test]
    fn sort_order_snapshot_restores_drag_reorder_indent_outdent_and_cross_project_moves() {
        let mut storage = Storage::open_in_memory().unwrap();
        let proj_a = storage
            .create_project(CreateProjectInput {
                title: "项目 A".to_string(),
                ..Default::default()
            })
            .unwrap();
        let proj_b = storage
            .create_project(CreateProjectInput {
                title: "项目 B".to_string(),
                ..Default::default()
            })
            .unwrap();

        let t1 = storage
            .create_task(CreateTaskInput {
                title: "任务 1".to_string(),
                project_id: Some(proj_a.id),
                ..Default::default()
            })
            .unwrap();
        let t2 = storage
            .create_task(CreateTaskInput {
                title: "任务 2".to_string(),
                project_id: Some(proj_a.id),
                ..Default::default()
            })
            .unwrap();
        let t3 = storage
            .create_task(CreateTaskInput {
                title: "任务 3".to_string(),
                project_id: Some(proj_a.id),
                ..Default::default()
            })
            .unwrap();

        let before_order = storage
            .capture_task_container_order_snapshot(Some(proj_a.id))
            .unwrap();

        // 1. Reorder t3 before t1, then indent t2 under t3, then move t1 to proj_b.
        storage.reorder_task(t3.id, None, Some(t1.id)).unwrap();
        storage.indent_task(t2.id).unwrap();
        storage
            .update_task(
                t1.id,
                UpdateTaskInput {
                    project_id: Some(Some(proj_b.id)),
                    ..Default::default()
                },
            )
            .unwrap();

        let after_order = storage
            .capture_task_order_snapshot(&[t1.id, t2.id, t3.id])
            .unwrap();

        assert_eq!(
            storage.get_task(t1.id).unwrap().unwrap().project_id,
            Some(proj_b.id)
        );
        assert!(
            storage
                .get_task(t2.id)
                .unwrap()
                .unwrap()
                .parent_task_id
                .is_some()
        );

        // Restore `before_order` -> all 3 tasks back in proj_a, top-level, in [t1, t2, t3] order.
        let changed = storage.restore_sort_order_snapshot(&before_order).unwrap();
        assert!(changed > 0);
        let restored_ids: Vec<Uuid> = storage
            .list_project_tasks(proj_a.id, false)
            .unwrap()
            .into_iter()
            .map(|v| v.task.id)
            .collect();
        assert_eq!(restored_ids, vec![t1.id, t2.id, t3.id]);
        assert_eq!(
            storage.get_task(t2.id).unwrap().unwrap().parent_task_id,
            None
        );
        assert!(
            storage
                .list_project_tasks(proj_b.id, false)
                .unwrap()
                .is_empty()
        );

        // Redo `after_order` -> t1 back in proj_b, t2 indented again.
        storage.restore_sort_order_snapshot(&after_order).unwrap();
        assert_eq!(
            storage.get_task(t1.id).unwrap().unwrap().project_id,
            Some(proj_b.id)
        );
        assert!(
            storage
                .get_task(t2.id)
                .unwrap()
                .unwrap()
                .parent_task_id
                .is_some()
        );
    }
}

#[cfg(test)]
mod sort_order_entity_tests {
    use super::*;
    use crate::domain::SortOrder;
    use crate::storage::{
        CreateFolderInput, CreatePerspectiveInput, CreateProjectInput, CreateTagInput,
    };

    #[test]
    fn sort_order_snapshot_restores_projects_folders_tags_and_perspectives() {
        let mut storage = Storage::open_in_memory().unwrap();

        // Folders
        let f1 = storage
            .create_folder(CreateFolderInput {
                title: "F1".to_string(),
                ..Default::default()
            })
            .unwrap();
        let f2 = storage
            .create_folder(CreateFolderInput {
                title: "F2".to_string(),
                ..Default::default()
            })
            .unwrap();
        let before_folders = storage.capture_all_folders_order_snapshot().unwrap();
        storage.reorder_folder(f2.id, None, Some(f1.id)).unwrap();
        assert_eq!(storage.list_active_folders().unwrap()[0].id, f2.id);
        storage
            .restore_sort_order_snapshot(&before_folders)
            .unwrap();
        assert_eq!(storage.list_active_folders().unwrap()[0].id, f1.id);

        // Projects
        let p1 = storage
            .create_project(CreateProjectInput {
                title: "P1".to_string(),
                folder_id: Some(f1.id),
                ..Default::default()
            })
            .unwrap();
        let p2 = storage
            .create_project(CreateProjectInput {
                title: "P2".to_string(),
                folder_id: Some(f1.id),
                ..Default::default()
            })
            .unwrap();
        let before_projects = storage.capture_all_projects_order_snapshot().unwrap();
        storage.reorder_project(p2.id, None, Some(p1.id)).unwrap();
        assert_eq!(storage.list_projects(false).unwrap()[0].project.id, p2.id);
        storage
            .restore_sort_order_snapshot(&before_projects)
            .unwrap();
        assert_eq!(storage.list_projects(false).unwrap()[0].project.id, p1.id);

        // Tags
        let t1 = storage
            .create_tag(CreateTagInput {
                title: "T1".to_string(),
                ..Default::default()
            })
            .unwrap();
        let t2 = storage
            .create_tag(CreateTagInput {
                title: "T2".to_string(),
                ..Default::default()
            })
            .unwrap();
        let before_tags = storage.capture_all_tags_order_snapshot().unwrap();
        storage.reorder_tag(t2.id, None, Some(t1.id)).unwrap();
        assert_eq!(storage.list_tags(true).unwrap()[0].tag.id, t2.id);
        storage.restore_sort_order_snapshot(&before_tags).unwrap();
        assert_eq!(storage.list_tags(true).unwrap()[0].tag.id, t1.id);

        // Perspectives
        let v1 = storage
            .create_perspective(CreatePerspectiveInput {
                title: "V1".to_string(),
                filter_rules_json: r#"{"version":1,"rule":{"kind":"all","rules":[]}}"#.to_string(),
                sort_order: SortOrder::Asc,
                ..Default::default()
            })
            .unwrap();
        let v2 = storage
            .create_perspective(CreatePerspectiveInput {
                title: "V2".to_string(),
                filter_rules_json: r#"{"version":1,"rule":{"kind":"all","rules":[]}}"#.to_string(),
                sort_order: SortOrder::Asc,
                ..Default::default()
            })
            .unwrap();
        let before_persp = storage.capture_all_perspectives_order_snapshot().unwrap();
        storage
            .reorder_perspective(v2.id, None, Some(v1.id))
            .unwrap();
        assert_eq!(storage.list_perspectives().unwrap()[0].id, v2.id);
        storage.restore_sort_order_snapshot(&before_persp).unwrap();
        assert_eq!(storage.list_perspectives().unwrap()[0].id, v1.id);
    }
}

#[cfg(test)]
mod skip_repeat_undo_tests {
    use chrono::NaiveDate;

    use super::*;
    use crate::domain::{
        RepeatAnchor, RepeatRule, RepeatUnit, TaskLifecycleStatus, normalize_due_at,
    };
    use crate::storage::CreateTaskInput;

    #[test]
    fn skip_repeating_occurrence_undo_and_redo_reverses_dropped_status_and_successor() {
        let mut storage = Storage::open_in_memory().unwrap();
        let now = NaiveDate::from_ymd_opt(2026, 12, 7)
            .unwrap()
            .and_hms_opt(9, 0, 0)
            .unwrap();
        let task = storage
            .create_task(CreateTaskInput {
                title: "每周复盘".to_string(),
                due_at: Some(normalize_due_at("2026-12-07 18:00").unwrap()),
                repeat_rule: Some(RepeatRule {
                    anchor: RepeatAnchor::FixedSchedule,
                    unit: RepeatUnit::Weeks,
                    interval: 1,
                    weekdays: Vec::new(),
                    anchor_day: None,
                    ..RepeatRule::default()
                }),
                ..Default::default()
            })
            .unwrap();

        let before = storage.capture_task_snapshot(task.id).unwrap().unwrap();
        let skip_res = storage.skip_repeating_occurrence_at(task.id, now).unwrap();
        let spawned_id = skip_res.spawned_next_task.unwrap().task.id;
        let after = storage.capture_task_snapshot(task.id).unwrap().unwrap();
        let spawned_snap = storage.capture_task_snapshot(spawned_id).unwrap().unwrap();

        let snap = TaskCompletionUndoSnapshot {
            before_task: before,
            after_task: after,
            spawned_next_task: Some(spawned_snap),
            auto_completed_project_before: None,
            auto_completed_project_after: None,
        };

        let undo_out = storage.undo_task_completion(&snap).unwrap();
        assert_eq!(
            undo_out.task.lifecycle_status(),
            TaskLifecycleStatus::Active
        );
        assert_eq!(undo_out.cleaned_spawned_task_id, Some(spawned_id));
        assert!(storage.get_task(spawned_id).unwrap().is_none());

        let redo_out = storage.redo_task_completion(&snap).unwrap();
        assert_eq!(
            redo_out.task.lifecycle_status(),
            TaskLifecycleStatus::Dropped
        );
        assert_eq!(redo_out.restored_spawned_task_id, Some(spawned_id));
        assert!(storage.get_task(spawned_id).unwrap().is_some());
    }
}
