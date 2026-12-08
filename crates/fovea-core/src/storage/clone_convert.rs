//! Transactional deep-cloning (`OPT-18`) and lossless bidirectional Task ↔ Project conversion
//! (`OPT-19`) on [`Storage`].
//!
//! All mutations execute inside a single SQLite transaction, preserve fractional `sort_key`
//! ordering and `MAX_HIERARCHY_DEPTH` (`32`) invariants, monotonically advance `modified_at`
//! timestamps, clear stale due-notification state on container moves, and capture complete
//! pre-/post-operation snapshots for single-step atomic Undo / Redo.

use std::collections::{HashMap, HashSet, VecDeque};

use rusqlite::{Connection, OptionalExtension, Transaction, params, params_from_iter};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{
    FloatingLocalDateTime, OrderMode, Project, ProjectStatus, ProjectType, RepeatRule, Task,
    TaskLifecycleStatus, TaskTag, UtcTimestamp, generate_n_sort_keys_between, sort_key_between,
};
use crate::error::{CoreError, CoreResult};
use crate::storage::helpers::{
    SQL_IN_CHUNK_SIZE, SiblingEntry, advance_from_max, compute_insert_sort_key, decode_task,
    decode_task_tag, ensure_hierarchy_depth_within_limit, extract_raw_task_row,
    extract_raw_task_tag_row, load_single_parent_siblings, normalize_title, parse_utc_col,
    parse_uuid_col, query_active_entity_exists, sql_placeholders,
};
use crate::storage::notifications::clear_task_notification_state;
use crate::storage::projects::load_active_project;
use crate::storage::tasks::TASK_SELECT_COLUMNS;
use crate::storage::undo::{
    ConvertProjectToTaskUndoSnapshot, ConvertTaskToProjectUndoSnapshot,
    DuplicateProjectUndoSnapshot, DuplicateTaskUndoSnapshot, ProjectPlacement,
    ProjectSubtreeSnapshot, SortOrderSnapshot, TaskPlacement, TaskSubtreeSnapshot,
    TaskUndoSnapshot, load_task_undo_snapshot, topological_task_ids,
};
use crate::storage::{EntityId, InsertPosition, Storage};

// ---------------------------------------------------------------------------
// Options & Outcome data structures
// ---------------------------------------------------------------------------

/// Configuration options for duplicating a task or action-group subtree (`OPT-18`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateTaskOptions {
    /// When `true` (default), resets completion/drop timestamps (`completed_at = None`,
    /// `dropped_at = None`) on every cloned descendant subtask so action-group templates with
    /// completed steps instantiate cleanly as `Active` actions.
    ///
    /// The duplicated root task is always reset to `Active`.
    pub reset_subtask_completion: bool,
    /// Optional suffix appended to the duplicated root task's title (e.g. `Some(" (副本)".into())`).
    /// Defaults to `None` (exact title copy).
    #[serde(default)]
    pub title_suffix: Option<String>,
}

impl Default for DuplicateTaskOptions {
    fn default() -> Self {
        Self {
            reset_subtask_completion: true,
            title_suffix: None,
        }
    }
}

/// Result returned by [`Storage::duplicate_task_subtree`] and
/// [`Storage::duplicate_task_subtree_with_options`] (`OPT-18`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateTaskOutcome {
    /// Original source task ID that was duplicated.
    pub source_task_id: Uuid,
    /// Newly created root task row inserted immediately below the source task.
    pub root_task: Task,
    /// All newly created tasks in parent-before-child topological pre-order (root first).
    pub duplicated_tasks: Vec<Task>,
    /// Mapping of `(original_task_id, duplicated_task_id)` in topological pre-order.
    pub id_map: Vec<(Uuid, Uuid)>,
    /// Total number of active `task_tags` links copied across the duplicated subtree.
    pub copied_tag_link_count: usize,
    /// Complete lossless snapshot for single-step atomic Undo / Redo.
    pub undo_snapshot: DuplicateTaskUndoSnapshot,
}

/// Configuration options for duplicating a project or instantiating a template project (`OPT-18`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateProjectOptions {
    /// When `true` (default), duplicating an `OnHold` template project instantiates the copy as
    /// [`ProjectStatus::Active`]. When `false`, an `OnHold` source remains `OnHold`.
    ///
    /// Closed projects (`Completed` / `Dropped`) are always instantiated as [`ProjectStatus::Active`].
    pub activate_if_on_hold: bool,
    /// Optional explicit title override for the duplicated project (takes precedence over
    /// `title_suffix` when `Some`).
    #[serde(default)]
    pub title_override: Option<String>,
    /// Optional suffix appended to the source project title when `title_override` is `None`.
    /// Defaults to `Some(" (副本)".to_string())`; set to `None` to keep the source title cleanly.
    #[serde(default)]
    pub title_suffix: Option<String>,
    /// Optional target folder override:
    /// - `None`: place in the same folder immediately below the source project (default).
    /// - `Some(folder_id)`: place in `folder_id` (`None` = root level).
    #[serde(default)]
    pub target_folder_id: Option<Option<Uuid>>,
    /// When `true` (default), resets completion/drop timestamps on every cloned task to `Active`.
    pub reset_task_completion: bool,
}

impl Default for DuplicateProjectOptions {
    fn default() -> Self {
        Self {
            activate_if_on_hold: true,
            title_override: None,
            title_suffix: Some(" (副本)".to_string()),
            target_folder_id: None,
            reset_task_completion: true,
        }
    }
}

impl DuplicateProjectOptions {
    /// Preset for instantiating an `OnHold` template project into a fresh `Active` project with a
    /// clean title (no `" (副本)"` suffix unless explicitly supplied in `title_override`).
    pub fn from_template(title_override: Option<String>) -> Self {
        Self {
            activate_if_on_hold: true,
            title_override,
            title_suffix: None,
            target_folder_id: None,
            reset_task_completion: true,
        }
    }

    /// Preset for duplicating a project with its exact original title (no suffix) and all tasks
    /// reset to `Active`.
    pub fn plain_copy() -> Self {
        Self {
            activate_if_on_hold: true,
            title_override: None,
            title_suffix: None,
            target_folder_id: None,
            reset_task_completion: true,
        }
    }
}

/// Result returned by [`Storage::duplicate_project`] (`OPT-18`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct DuplicateProjectOutcome {
    /// Original source project ID that was duplicated.
    pub source_project_id: Uuid,
    /// Newly created project row.
    pub project: Project,
    /// All newly created tasks belonging to `project` in topological parent-before-child order.
    pub duplicated_tasks: Vec<Task>,
    /// Mapping of `(original_task_id, duplicated_task_id)` in topological order.
    pub task_id_map: Vec<(Uuid, Uuid)>,
    /// Total number of active `task_tags` links copied across the duplicated project.
    pub copied_tag_link_count: usize,
    /// Complete lossless snapshot for single-step atomic Undo / Redo.
    pub undo_snapshot: DuplicateProjectUndoSnapshot,
}

/// Result returned by [`Storage::convert_task_to_project`] (`OPT-19`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertTaskToProjectOutcome {
    /// The soft-deleted source task ID.
    pub source_task_id: Uuid,
    /// The newly created project promoted from the source task.
    pub project: Project,
    /// IDs of direct child tasks promoted to top-level actions (`parent_task_id = None`) in `project`.
    pub promoted_child_task_ids: Vec<Uuid>,
    /// Total number of descendant tasks migrated into `project` (direct children + deeper subtasks).
    pub migrated_descendant_count: usize,
    /// Active tag IDs attached directly to the source task before conversion (recorded verbatim in
    /// `undo_snapshot` for 100% lossless rollback).
    pub source_tag_ids: Vec<Uuid>,
    /// Complete lossless snapshot for single-step atomic Undo / Redo.
    pub undo_snapshot: ConvertTaskToProjectUndoSnapshot,
}

/// Result returned by [`Storage::convert_project_to_action_group`] (`OPT-19`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ConvertProjectToTaskOutcome {
    /// The soft-deleted source project ID.
    pub source_project_id: Uuid,
    /// The newly created parent action-group task appended to `target_project_id` (or Inbox).
    pub action_group_task: Task,
    /// IDs of former top-level project tasks now nested directly under `action_group_task`.
    pub nested_top_level_task_ids: Vec<Uuid>,
    /// Total number of project tasks migrated under `action_group_task` (including deeper subtasks).
    pub migrated_task_count: usize,
    /// Complete lossless snapshot for single-step atomic Undo / Redo.
    pub undo_snapshot: ConvertProjectToTaskUndoSnapshot,
}

// ---------------------------------------------------------------------------
// Storage implementation
// ---------------------------------------------------------------------------

impl Storage {
    /// Transactionally deep-clones `task_id` and all of its non-deleted descendant subtasks (and
    /// active `task_tags`), resetting all cloned nodes to `Active` and inserting the root duplicate
    /// immediately below `task_id` in the same container (`OPT-18`).
    ///
    /// Equivalent to calling [`Storage::duplicate_task_subtree_with_options`] with
    /// [`DuplicateTaskOptions::default()`].
    pub fn duplicate_task_subtree(
        &mut self,
        task_id: impl EntityId,
    ) -> CoreResult<DuplicateTaskOutcome> {
        self.duplicate_task_subtree_with_options(task_id, DuplicateTaskOptions::default())
    }

    /// Transactionally deep-clones `task_id` and its entire non-deleted subtask tree with explicit
    /// [`DuplicateTaskOptions`] (`OPT-18`).
    pub fn duplicate_task_subtree_with_options(
        &mut self,
        task_id: impl EntityId,
        options: DuplicateTaskOptions,
    ) -> CoreResult<DuplicateTaskOutcome> {
        let source_id = task_id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let source_nodes = collect_active_task_subtree_preorder(&tx, source_id)?;
        let Some(source_root) = source_nodes.first() else {
            return Err(CoreError::NotFound(format!("task '{source_id}'")));
        };

        let root_title = match options.title_suffix.as_deref() {
            Some(suffix) if !suffix.is_empty() => {
                normalize_title(&format!("{}{}", source_root.title, suffix), "task")?
            }
            _ => source_root.title.clone(),
        };

        // Load active `task_tags` (for active tags only) across the entire source subtree in batch.
        let source_ids: Vec<Uuid> = source_nodes.iter().map(|t| t.id).collect();
        let tags_by_source = load_batch_active_task_tags(&tx, &source_ids)?;

        // Compute fractional `sort_key` immediately after `source_root` among its siblings.
        let siblings = load_task_siblings(&tx, source_root.project_id, source_root.parent_task_id)?;
        let now = UtcTimestamp::now();
        let (root_sort_key, sibling_order_before, sibling_order_after) =
            plan_and_apply_task_insert_after(
                &tx,
                source_root.project_id,
                source_root.parent_task_id,
                &siblings,
                source_root.id,
                &now,
            )?;

        // Pre-allocate fresh UUID v4 identifiers for every node in topological pre-order.
        let mut id_map_lookup: HashMap<Uuid, Uuid> = HashMap::with_capacity(source_nodes.len());
        let mut id_map: Vec<(Uuid, Uuid)> = Vec::with_capacity(source_nodes.len());
        for orig in &source_nodes {
            let new_id = Uuid::new_v4();
            id_map_lookup.insert(orig.id, new_id);
            id_map.push((orig.id, new_id));
        }

        let new_root_id = id_map_lookup[&source_root.id];
        let mut duplicated_tasks: Vec<Task> = Vec::with_capacity(source_nodes.len());
        let mut snapshot_tasks: Vec<TaskUndoSnapshot> = Vec::with_capacity(source_nodes.len());
        let mut copied_tag_link_count = 0usize;

        for (idx, orig) in source_nodes.iter().enumerate() {
            let is_root = idx == 0;
            let new_id = id_map_lookup[&orig.id];
            let new_title = if is_root {
                root_title.clone()
            } else {
                orig.title.clone()
            };
            let new_parent_id = if is_root {
                orig.parent_task_id
            } else {
                orig.parent_task_id
                    .and_then(|pid| id_map_lookup.get(&pid).copied())
            };
            let new_sort_key = if is_root {
                root_sort_key.clone()
            } else {
                orig.sort_key.clone()
            };
            let (completed_at, dropped_at) = if is_root || options.reset_subtask_completion {
                (None, None)
            } else {
                (orig.completed_at.clone(), orig.dropped_at.clone())
            };

            let cloned_task = Task {
                id: new_id,
                title: new_title,
                note: orig.note.clone(),
                project_id: orig.project_id,
                parent_task_id: new_parent_id,
                order_mode: orig.order_mode,
                sort_key: new_sort_key,
                defer_at: orig.defer_at.clone(),
                planned_at: orig.planned_at.clone(),
                due_at: orig.due_at.clone(),
                flagged: orig.flagged,
                estimated_minutes: orig.estimated_minutes,
                repeat_rule: orig.repeat_rule.clone(),
                notification_offsets_json: orig.notification_offsets_json.clone(),
                completed_at,
                dropped_at,
                created_at: now.clone(),
                modified_at: now.clone(),
                deleted_at: None,
            };

            insert_task_row_in_tx(&tx, &cloned_task)?;

            let orig_links = tags_by_source
                .get(&orig.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let cloned_links = insert_cloned_task_tags_in_tx(&tx, new_id, orig_links, &now)?;
            copied_tag_link_count += cloned_links.len();
            let cloned_tag_ids = cloned_links.iter().map(|tt| tt.tag_id).collect();

            snapshot_tasks.push(TaskUndoSnapshot {
                task: cloned_task.clone(),
                spawned_next_task_id: None,
                tag_ids: cloned_tag_ids,
                task_tags: cloned_links,
            });
            duplicated_tasks.push(cloned_task);
        }

        tx.commit()?;

        let root_task = duplicated_tasks[0].clone();
        let undo_snapshot = DuplicateTaskUndoSnapshot {
            source_task_id: source_id,
            duplicated_subtree: TaskSubtreeSnapshot {
                root_task_id: new_root_id,
                tasks: snapshot_tasks,
            },
            sibling_order_before,
            sibling_order_after,
        };

        Ok(DuplicateTaskOutcome {
            source_task_id: source_id,
            root_task,
            duplicated_tasks,
            id_map,
            copied_tag_link_count,
            undo_snapshot,
        })
    }

    /// Transactionally deep-clones `project_id` together with all of its non-deleted multi-level
    /// tasks and active `task_tags` (`OPT-18`).
    ///
    /// Supports both regular project duplication and instantiating an `OnHold` template project
    /// into a fresh `Active` project with all cloned tasks reset to `Active`.
    pub fn duplicate_project(
        &mut self,
        project_id: impl EntityId,
        options: DuplicateProjectOptions,
    ) -> CoreResult<DuplicateProjectOutcome> {
        let source_id = project_id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let source_project = load_active_project(&tx, source_id)?
            .ok_or_else(|| CoreError::NotFound(format!("project '{source_id}'")))?;

        let new_title = if let Some(override_title) = options.title_override.as_deref() {
            normalize_title(override_title, "project")?
        } else if let Some(suffix) = options.title_suffix.as_deref()
            && !suffix.is_empty()
        {
            normalize_title(&format!("{}{}", source_project.title, suffix), "project")?
        } else {
            source_project.title.clone()
        };

        let target_folder_id = match options.target_folder_id {
            Some(explicit) => {
                if let Some(fid) = explicit
                    && !query_active_entity_exists(&tx, "folders", fid)?
                {
                    return Err(CoreError::NotFound(format!("folder '{fid}'")));
                }
                explicit
            }
            None => source_project.folder_id,
        };

        let now = UtcTimestamp::now();
        let siblings = load_single_parent_siblings(&tx, "projects", "folder_id", target_folder_id)?;
        let (new_sort_key, sibling_order_before, sibling_order_after) =
            if target_folder_id == source_project.folder_id {
                plan_and_apply_project_insert_after(
                    &tx,
                    target_folder_id,
                    &siblings,
                    source_project.id,
                    &now,
                )?
            } else {
                let key = compute_insert_sort_key(&siblings, InsertPosition::Back)?;
                (key, None, None)
            };

        let new_status = match source_project.status {
            ProjectStatus::OnHold if !options.activate_if_on_hold => ProjectStatus::OnHold,
            ProjectStatus::Active
            | ProjectStatus::OnHold
            | ProjectStatus::Completed
            | ProjectStatus::Dropped => ProjectStatus::Active,
        };

        let new_project_id = Uuid::new_v4();
        let new_project = Project {
            id: new_project_id,
            title: new_title,
            note: source_project.note.clone(),
            folder_id: target_folder_id,
            sort_key: new_sort_key,
            project_type: source_project.project_type,
            status: new_status,
            defer_at: source_project.defer_at.clone(),
            planned_at: source_project.planned_at.clone(),
            due_at: source_project.due_at.clone(),
            flagged: source_project.flagged,
            auto_complete: source_project.auto_complete,
            review_interval_days: source_project.review_interval_days,
            last_reviewed_at: Some(now.clone()),
            next_review_at: None,
            completed_at: None,
            dropped_at: None,
            created_at: now.clone(),
            modified_at: now.clone(),
            deleted_at: None,
        };

        insert_project_row_in_tx(&tx, &new_project)?;

        // Load all non-deleted tasks in the source project and order parent-before-child.
        let raw_source_tasks = load_active_project_tasks(&tx, source_id)?;
        let ordered_source_ids = topological_task_ids(&raw_source_tasks);
        let mut source_by_id: HashMap<Uuid, Task> = raw_source_tasks
            .into_iter()
            .map(|task| (task.id, task))
            .collect();
        let ordered_source_tasks: Vec<Task> = ordered_source_ids
            .iter()
            .filter_map(|tid| source_by_id.remove(tid))
            .collect();

        let tags_by_source = load_batch_active_task_tags(&tx, &ordered_source_ids)?;

        let mut id_map_lookup: HashMap<Uuid, Uuid> =
            HashMap::with_capacity(ordered_source_tasks.len());
        let mut task_id_map: Vec<(Uuid, Uuid)> = Vec::with_capacity(ordered_source_tasks.len());
        for orig in &ordered_source_tasks {
            let new_tid = Uuid::new_v4();
            id_map_lookup.insert(orig.id, new_tid);
            task_id_map.push((orig.id, new_tid));
        }

        let mut duplicated_tasks: Vec<Task> = Vec::with_capacity(ordered_source_tasks.len());
        let mut snapshot_tasks: Vec<TaskUndoSnapshot> =
            Vec::with_capacity(ordered_source_tasks.len());
        let mut copied_tag_link_count = 0usize;

        for orig in &ordered_source_tasks {
            let new_tid = id_map_lookup[&orig.id];
            let new_parent_id = orig
                .parent_task_id
                .and_then(|pid| id_map_lookup.get(&pid).copied());
            let (completed_at, dropped_at) = if options.reset_task_completion {
                (None, None)
            } else {
                (orig.completed_at.clone(), orig.dropped_at.clone())
            };

            let cloned_task = Task {
                id: new_tid,
                title: orig.title.clone(),
                note: orig.note.clone(),
                project_id: Some(new_project_id),
                parent_task_id: new_parent_id,
                order_mode: orig.order_mode,
                sort_key: orig.sort_key.clone(),
                defer_at: orig.defer_at.clone(),
                planned_at: orig.planned_at.clone(),
                due_at: orig.due_at.clone(),
                flagged: orig.flagged,
                estimated_minutes: orig.estimated_minutes,
                repeat_rule: orig.repeat_rule.clone(),
                notification_offsets_json: orig.notification_offsets_json.clone(),
                completed_at,
                dropped_at,
                created_at: now.clone(),
                modified_at: now.clone(),
                deleted_at: None,
            };

            insert_task_row_in_tx(&tx, &cloned_task)?;

            let orig_links = tags_by_source
                .get(&orig.id)
                .map(Vec::as_slice)
                .unwrap_or(&[]);
            let cloned_links = insert_cloned_task_tags_in_tx(&tx, new_tid, orig_links, &now)?;
            copied_tag_link_count += cloned_links.len();
            let cloned_tag_ids = cloned_links.iter().map(|tt| tt.tag_id).collect();

            snapshot_tasks.push(TaskUndoSnapshot {
                task: cloned_task.clone(),
                spawned_next_task_id: None,
                tag_ids: cloned_tag_ids,
                task_tags: cloned_links,
            });
            duplicated_tasks.push(cloned_task);
        }

        tx.commit()?;

        let undo_snapshot = DuplicateProjectUndoSnapshot {
            source_project_id: source_id,
            duplicated_project: ProjectSubtreeSnapshot {
                project: new_project.clone(),
                tasks: snapshot_tasks,
            },
            sibling_order_before,
            sibling_order_after,
        };

        Ok(DuplicateProjectOutcome {
            source_project_id: source_id,
            project: new_project,
            duplicated_tasks,
            task_id_map,
            copied_tag_link_count,
            undo_snapshot,
        })
    }

    /// Transactionally promotes a task or action group (from Inbox or any project) into a new
    /// [`Project`] (`OPT-19`).
    ///
    /// - Inherits `title`, `note`, `flagged`, `defer_at`, `planned_at`, `due_at`, and maps
    ///   `OrderMode` -> `ProjectType` (`Sequential` -> `Sequential`, `Parallel` -> `Parallel`).
    /// - Inherits `review_interval_days` from the global default setting
    ///   ([`Storage::get_default_review_interval_days`]).
    /// - When `target_folder_id` is `None` and the source task belonged to an active project,
    ///   defaults to that owning project's `folder_id`.
    /// - Promotes every direct subtask to a top-level task (`parent_task_id = None`) of the new
    ///   project and migrates the entire descendant subtree's `project_id` to `Some(new_project_id)`,
    ///   leaving all subtasks' own tags intact.
    /// - Soft-deletes the source container task (and its own `task_tags`), while capturing a 100%
    ///   lossless [`ConvertTaskToProjectUndoSnapshot`] for single-step atomic Undo / Redo.
    pub fn convert_task_to_project(
        &mut self,
        task_id: impl EntityId,
        target_folder_id: Option<Uuid>,
    ) -> CoreResult<ConvertTaskToProjectOutcome> {
        let source_id = task_id.parse_uuid()?;
        let default_review_interval_days = self.get_default_review_interval_days()?;
        let tx = self.conn.transaction()?;

        let source_nodes = collect_active_task_subtree_preorder(&tx, source_id)?;
        let Some(source_root) = source_nodes.first().cloned() else {
            return Err(CoreError::NotFound(format!("task '{source_id}'")));
        };

        // Capture 100% lossless pre-conversion snapshots (including `spawned_next_task_id` and
        // exact `task_tags` rows) BEFORE mutating any row.
        let mut before_snapshots: Vec<TaskUndoSnapshot> = Vec::with_capacity(source_nodes.len());
        for node in &source_nodes {
            if let Some(snap) = load_task_undo_snapshot(&tx, node.id)? {
                before_snapshots.push(snap);
            }
        }
        let source_tag_ids = before_snapshots
            .first()
            .map(|s| s.tag_ids.clone())
            .unwrap_or_default();
        let source_task_tags = before_snapshots
            .first()
            .map(|s| s.task_tags.clone())
            .unwrap_or_default();

        // Resolve destination folder: explicit override -> owning project's folder -> root (`None`).
        let resolved_folder_id = match target_folder_id {
            Some(fid) => {
                if !query_active_entity_exists(&tx, "folders", fid)? {
                    return Err(CoreError::NotFound(format!("folder '{fid}'")));
                }
                Some(fid)
            }
            None => match source_root.project_id {
                Some(orig_pid) => match load_active_project(&tx, orig_pid)? {
                    Some(orig_proj) => match orig_proj.folder_id {
                        Some(fid) if query_active_entity_exists(&tx, "folders", fid)? => Some(fid),
                        _ => None,
                    },
                    None => None,
                },
                None => None,
            },
        };

        let project_siblings =
            load_single_parent_siblings(&tx, "projects", "folder_id", resolved_folder_id)?;
        let new_project_sort_key =
            compute_insert_sort_key(&project_siblings, InsertPosition::Back)?;

        let now = UtcTimestamp::now();
        let commit_ts = advance_from_max(
            std::iter::once(now.clone())
                .chain(source_nodes.iter().map(|t| t.modified_at.clone()))
                .chain(source_task_tags.iter().map(|tt| tt.modified_at.clone())),
        );

        let project_type = match source_root.order_mode {
            OrderMode::Sequential => ProjectType::Sequential,
            OrderMode::Parallel => ProjectType::Parallel,
        };
        let (project_status, completed_at, dropped_at) = match source_root.lifecycle_status() {
            TaskLifecycleStatus::Active => (ProjectStatus::Active, None, None),
            TaskLifecycleStatus::Completed => (
                ProjectStatus::Completed,
                source_root
                    .completed_at
                    .clone()
                    .or_else(|| Some(commit_ts.clone())),
                None,
            ),
            TaskLifecycleStatus::Dropped => (
                ProjectStatus::Dropped,
                None,
                source_root
                    .dropped_at
                    .clone()
                    .or_else(|| Some(commit_ts.clone())),
            ),
        };

        let new_project_id = Uuid::new_v4();
        let new_project = Project {
            id: new_project_id,
            title: source_root.title.clone(),
            note: source_root.note.clone(),
            folder_id: resolved_folder_id,
            sort_key: new_project_sort_key,
            project_type,
            status: project_status,
            defer_at: source_root.defer_at.clone(),
            planned_at: source_root.planned_at.clone(),
            due_at: source_root.due_at.clone(),
            flagged: source_root.flagged,
            auto_complete: false,
            review_interval_days: default_review_interval_days,
            last_reviewed_at: Some(commit_ts.clone()),
            next_review_at: None,
            completed_at,
            dropped_at,
            created_at: commit_ts.clone(),
            modified_at: commit_ts.clone(),
            deleted_at: None,
        };

        insert_project_row_in_tx(&tx, &new_project)?;

        let new_project_str = new_project_id.to_string();
        let mut promoted_child_task_ids: Vec<Uuid> = Vec::new();
        let mut after_migrated_tasks: Vec<TaskUndoSnapshot> =
            Vec::with_capacity(before_snapshots.len().saturating_sub(1));
        let mut notification_affected_ids: Vec<Uuid> = Vec::with_capacity(before_snapshots.len());
        notification_affected_ids.push(source_id);

        for snap in before_snapshots.iter().skip(1) {
            let desc = &snap.task;
            let is_direct_child = desc.parent_task_id == Some(source_id);
            let new_parent_id = if is_direct_child {
                promoted_child_task_ids.push(desc.id);
                None
            } else {
                desc.parent_task_id
            };

            if is_direct_child {
                tx.execute(
                    "UPDATE tasks
                     SET project_id = ?1, parent_task_id = NULL, modified_at = ?2
                     WHERE id = ?3",
                    (&new_project_str, commit_ts.as_str(), desc.id.to_string()),
                )?;
            } else {
                tx.execute(
                    "UPDATE tasks
                     SET project_id = ?1, modified_at = ?2
                     WHERE id = ?3",
                    (&new_project_str, commit_ts.as_str(), desc.id.to_string()),
                )?;
            }

            notification_affected_ids.push(desc.id);
            after_migrated_tasks.push(TaskUndoSnapshot {
                task: Task {
                    project_id: Some(new_project_id),
                    parent_task_id: new_parent_id,
                    modified_at: commit_ts.clone(),
                    ..desc.clone()
                },
                spawned_next_task_id: snap.spawned_next_task_id,
                tag_ids: snap.tag_ids.clone(),
                task_tags: snap.task_tags.clone(),
            });
        }

        // Soft-delete only the source task's own active `task_tags` and the source task row itself.
        for link in &source_task_tags {
            tx.execute(
                "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
                (commit_ts.as_str(), link.id.to_string()),
            )?;
        }
        tx.execute(
            "UPDATE tasks SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
            (commit_ts.as_str(), source_id.to_string()),
        )?;

        clear_task_notification_state(&tx, &notification_affected_ids)?;
        tx.commit()?;

        let migrated_descendant_count = after_migrated_tasks.len();
        let undo_snapshot = ConvertTaskToProjectUndoSnapshot {
            before_task_subtree: TaskSubtreeSnapshot {
                root_task_id: source_id,
                tasks: before_snapshots,
            },
            created_project: new_project.clone(),
            after_migrated_tasks,
        };

        Ok(ConvertTaskToProjectOutcome {
            source_task_id: source_id,
            project: new_project,
            promoted_child_task_ids,
            migrated_descendant_count,
            source_tag_ids,
            undo_snapshot,
        })
    }

    /// Transactionally demotes `project_id` into a new parent action-group task appended to
    /// `target_project_id` (`None` = Inbox) (`OPT-19`).
    ///
    /// - Rejects self-looping (`target_project_id == Some(project_id)`) with
    ///   [`CoreError::Validation`].
    /// - Enforces [`MAX_HIERARCHY_DEPTH`] (`32`): wrapping existing project tasks beneath a new
    ///   parent action group increases every task's depth by `+1`; if the resulting depth would
    ///   exceed `32`, returns [`CoreError::Validation`] and leaves the database untouched.
    /// - Inherits `title`, `note`, `flagged`, `defer_at`, `planned_at`, `due_at`, and maps
    ///   `ProjectType` -> `OrderMode` (`Sequential` -> `Sequential`, `Parallel` / `SingleActions`
    ///   -> `Parallel`).
    /// - Nests every non-deleted top-level task of the source project under the new parent task
    ///   and updates `project_id` to `target_project_id` across all migrated tasks (preserving
    ///   all relative `sort_key`s and `task_tags`).
    /// - Soft-deletes the source project row and captures a 100% lossless
    ///   [`ConvertProjectToTaskUndoSnapshot`] for single-step atomic Undo / Redo.
    ///
    /// [`MAX_HIERARCHY_DEPTH`]: crate::storage::MAX_HIERARCHY_DEPTH
    pub fn convert_project_to_action_group(
        &mut self,
        project_id: impl EntityId,
        target_project_id: Option<Uuid>,
    ) -> CoreResult<ConvertProjectToTaskOutcome> {
        let source_id = project_id.parse_uuid()?;
        if target_project_id == Some(source_id) {
            return Err(CoreError::Validation(
                "cannot convert a project into an action group inside itself".to_string(),
            ));
        }

        let tx = self.conn.transaction()?;

        let source_project = load_active_project(&tx, source_id)?
            .ok_or_else(|| CoreError::NotFound(format!("project '{source_id}'")))?;

        if let Some(target_pid) = target_project_id
            && !query_active_entity_exists(&tx, "projects", target_pid)?
        {
            return Err(CoreError::NotFound(format!("project '{target_pid}'")));
        }

        let raw_project_tasks = load_active_project_tasks(&tx, source_id)?;
        let max_existing_depth = compute_task_forest_max_depth(&raw_project_tasks)?;
        if max_existing_depth > 0 {
            // The new action group sits at depth 1 (top-level in target project / Inbox), so the
            // deepest migrated task lands at `1 + max_existing_depth`.
            ensure_hierarchy_depth_within_limit("task", 1, max_existing_depth)?;
        }

        let ordered_task_ids = topological_task_ids(&raw_project_tasks);
        let active_task_id_set: HashSet<Uuid> = ordered_task_ids.iter().copied().collect();

        // Capture 100% lossless pre-conversion snapshots BEFORE mutating any row.
        let mut before_task_snapshots: Vec<TaskUndoSnapshot> =
            Vec::with_capacity(ordered_task_ids.len());
        for tid in &ordered_task_ids {
            if let Some(snap) = load_task_undo_snapshot(&tx, *tid)? {
                before_task_snapshots.push(snap);
            }
        }

        let target_siblings = load_task_siblings(&tx, target_project_id, None)?;
        let new_task_sort_key = compute_insert_sort_key(&target_siblings, InsertPosition::Back)?;

        let now = UtcTimestamp::now();
        let commit_ts = advance_from_max(
            std::iter::once(now.clone())
                .chain(std::iter::once(source_project.modified_at.clone()))
                .chain(
                    before_task_snapshots
                        .iter()
                        .map(|s| s.task.modified_at.clone()),
                ),
        );

        let order_mode = match source_project.project_type {
            ProjectType::Sequential => OrderMode::Sequential,
            ProjectType::Parallel | ProjectType::SingleActions => OrderMode::Parallel,
        };
        let (completed_at, dropped_at) = match source_project.status {
            ProjectStatus::Active | ProjectStatus::OnHold => (None, None),
            ProjectStatus::Completed => (
                source_project
                    .completed_at
                    .clone()
                    .or_else(|| Some(commit_ts.clone())),
                None,
            ),
            ProjectStatus::Dropped => (
                None,
                source_project
                    .dropped_at
                    .clone()
                    .or_else(|| Some(commit_ts.clone())),
            ),
        };

        let new_task_id = Uuid::new_v4();
        let action_group_task = Task {
            id: new_task_id,
            title: source_project.title.clone(),
            note: source_project.note.clone(),
            project_id: target_project_id,
            parent_task_id: None,
            order_mode,
            sort_key: new_task_sort_key,
            defer_at: source_project.defer_at.clone(),
            planned_at: source_project.planned_at.clone(),
            due_at: source_project.due_at.clone(),
            flagged: source_project.flagged,
            estimated_minutes: None,
            repeat_rule: None,
            notification_offsets_json: None,
            completed_at,
            dropped_at,
            created_at: commit_ts.clone(),
            modified_at: commit_ts.clone(),
            deleted_at: None,
        };

        insert_task_row_in_tx(&tx, &action_group_task)?;

        let target_proj_str = target_project_id.map(|pid| pid.to_string());
        let new_task_id_str = new_task_id.to_string();

        let mut nested_top_level_task_ids: Vec<Uuid> = Vec::new();
        let mut after_subtree_tasks: Vec<TaskUndoSnapshot> =
            Vec::with_capacity(1 + before_task_snapshots.len());
        after_subtree_tasks.push(TaskUndoSnapshot {
            task: action_group_task.clone(),
            spawned_next_task_id: None,
            tag_ids: Vec::new(),
            task_tags: Vec::new(),
        });

        let mut notification_affected_ids: Vec<Uuid> =
            Vec::with_capacity(1 + before_task_snapshots.len());
        notification_affected_ids.push(new_task_id);

        for snap in &before_task_snapshots {
            let orig = &snap.task;
            let is_top_level = orig
                .parent_task_id
                .is_none_or(|pid| !active_task_id_set.contains(&pid));
            let new_parent_id = if is_top_level {
                nested_top_level_task_ids.push(orig.id);
                Some(new_task_id)
            } else {
                orig.parent_task_id
            };

            if is_top_level {
                tx.execute(
                    "UPDATE tasks
                     SET project_id = ?1, parent_task_id = ?2, modified_at = ?3
                     WHERE id = ?4",
                    (
                        target_proj_str.as_deref(),
                        &new_task_id_str,
                        commit_ts.as_str(),
                        orig.id.to_string(),
                    ),
                )?;
            } else {
                tx.execute(
                    "UPDATE tasks
                     SET project_id = ?1, modified_at = ?2
                     WHERE id = ?3",
                    (
                        target_proj_str.as_deref(),
                        commit_ts.as_str(),
                        orig.id.to_string(),
                    ),
                )?;
            }

            notification_affected_ids.push(orig.id);
            after_subtree_tasks.push(TaskUndoSnapshot {
                task: Task {
                    project_id: target_project_id,
                    parent_task_id: new_parent_id,
                    modified_at: commit_ts.clone(),
                    ..orig.clone()
                },
                spawned_next_task_id: snap.spawned_next_task_id,
                tag_ids: snap.tag_ids.clone(),
                task_tags: snap.task_tags.clone(),
            });
        }

        // Soft-delete only the source project row (its tasks have been migrated out).
        tx.execute(
            "UPDATE projects SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
            (commit_ts.as_str(), source_id.to_string()),
        )?;

        clear_task_notification_state(&tx, &notification_affected_ids)?;
        tx.commit()?;

        let migrated_task_count = before_task_snapshots.len();
        let undo_snapshot = ConvertProjectToTaskUndoSnapshot {
            before_project_subtree: ProjectSubtreeSnapshot {
                project: source_project,
                tasks: before_task_snapshots,
            },
            after_action_group_subtree: TaskSubtreeSnapshot {
                root_task_id: new_task_id,
                tasks: after_subtree_tasks,
            },
        };

        Ok(ConvertProjectToTaskOutcome {
            source_project_id: source_id,
            action_group_task,
            nested_top_level_task_ids,
            migrated_task_count,
            undo_snapshot,
        })
    }
}

// ---------------------------------------------------------------------------
// Internal transactional helpers
// ---------------------------------------------------------------------------

fn load_active_task_row(conn: &Connection, id: Uuid) -> CoreResult<Option<Task>> {
    let sql = format!(
        "SELECT {TASK_SELECT_COLUMNS}
         FROM tasks t
         WHERE t.id = ?1 AND t.deleted_at IS NULL"
    );
    let raw = conn
        .query_row(&sql, [id.to_string()], extract_raw_task_row)
        .optional()?;
    raw.map(decode_task).transpose()
}

fn load_active_project_tasks(conn: &Connection, project_id: Uuid) -> CoreResult<Vec<Task>> {
    let sql = format!(
        "SELECT {TASK_SELECT_COLUMNS}
         FROM tasks t
         WHERE t.project_id = ?1 AND t.deleted_at IS NULL
         ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
    );
    let mut stmt = conn.prepare(&sql)?;
    let raw_rows = stmt
        .query_map([project_id.to_string()], extract_raw_task_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    raw_rows.into_iter().map(decode_task).collect()
}

/// Collects `root_id` and every non-deleted descendant in deterministic DFS pre-order
/// (`sort_key ASC, created_at ASC, id ASC` among siblings at every level) with cycle protection.
fn collect_active_task_subtree_preorder(
    tx: &Transaction<'_>,
    root_id: Uuid,
) -> CoreResult<Vec<Task>> {
    let Some(root) = load_active_task_row(tx, root_id)? else {
        return Ok(Vec::new());
    };

    // Load all active tasks in the subtree iteratively via BFS first, then emit in deterministic
    // sibling-ordered DFS pre-order so SQL round-trips stay proportional to tree height.
    let mut visited: HashSet<Uuid> = HashSet::from([root.id]);
    let mut children_by_parent: HashMap<Uuid, Vec<Task>> = HashMap::new();
    let mut frontier: Vec<Uuid> = vec![root.id];

    while !frontier.is_empty() {
        let mut next_frontier = Vec::new();
        for chunk in frontier.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len(), 1);
            let sql = format!(
                "SELECT {TASK_SELECT_COLUMNS}
                 FROM tasks t
                 WHERE t.deleted_at IS NULL AND t.parent_task_id IN ({placeholders})
                 ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
            );
            let mut stmt = tx.prepare(&sql)?;
            let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
            let raw_rows = stmt
                .query_map(params_from_iter(params.iter()), extract_raw_task_row)?
                .collect::<rusqlite::Result<Vec<_>>>()?;
            for raw in raw_rows {
                let child = decode_task(raw)?;
                if visited.insert(child.id) {
                    if let Some(pid) = child.parent_task_id {
                        children_by_parent
                            .entry(pid)
                            .or_default()
                            .push(child.clone());
                    }
                    next_frontier.push(child.id);
                }
            }
        }
        frontier = next_frontier;
    }

    // Re-sort each parent's direct children deterministically (in case parents spanned chunks).
    for children in children_by_parent.values_mut() {
        children.sort_by(|a, b| {
            (a.sort_key.as_str(), a.created_at.as_str(), a.id).cmp(&(
                b.sort_key.as_str(),
                b.created_at.as_str(),
                b.id,
            ))
        });
    }

    let mut preorder = Vec::with_capacity(visited.len());
    let mut stack: Vec<Task> = vec![root];
    while let Some(node) = stack.pop() {
        let node_id = node.id;
        preorder.push(node);
        if let Some(children) = children_by_parent.remove(&node_id) {
            for child in children.into_iter().rev() {
                stack.push(child);
            }
        }
    }

    Ok(preorder)
}

fn load_task_siblings(
    tx: &Transaction<'_>,
    project_id: Option<Uuid>,
    parent_task_id: Option<Uuid>,
) -> CoreResult<Vec<SiblingEntry>> {
    let mut stmt = tx.prepare(
        "SELECT id, sort_key, modified_at
         FROM tasks
         WHERE deleted_at IS NULL
           AND project_id IS ?1
           AND parent_task_id IS ?2
         ORDER BY sort_key ASC, created_at ASC, id ASC",
    )?;
    let project_str = project_id.map(|id| id.to_string());
    let parent_str = parent_task_id.map(|id| id.to_string());
    let raw_rows: Vec<(String, String, String)> = stmt
        .query_map((project_str.as_deref(), parent_str.as_deref()), |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;

    raw_rows
        .into_iter()
        .map(|(id, sort_key, modified_at)| {
            Ok(SiblingEntry {
                id: parse_uuid_col(id, "tasks.id")?,
                sort_key,
                modified_at: parse_utc_col(modified_at, "tasks.modified_at")?,
            })
        })
        .collect()
}

/// Computes a `sort_key` placing a newly duplicated task immediately after `source_id` among
/// `siblings`. If neighboring siblings share an identical or non-canonical `sort_key`, cleanly
/// rebalances the sibling group inside `tx` and returns before/after [`SortOrderSnapshot`]s.
fn plan_and_apply_task_insert_after(
    tx: &Transaction<'_>,
    project_id: Option<Uuid>,
    parent_task_id: Option<Uuid>,
    siblings: &[SiblingEntry],
    source_id: Uuid,
    now: &UtcTimestamp,
) -> CoreResult<(String, Option<SortOrderSnapshot>, Option<SortOrderSnapshot>)> {
    let Some(source_idx) = siblings.iter().position(|s| s.id == source_id) else {
        let key = compute_insert_sort_key(siblings, InsertPosition::Back)?;
        return Ok((key, None, None));
    };

    let lower_key = siblings[source_idx].sort_key.as_str();
    let upper_key = siblings.get(source_idx + 1).map(|s| s.sort_key.as_str());
    if let Ok(key) = sort_key_between(Some(lower_key), upper_key) {
        return Ok((key, None, None));
    }

    // Fallback: rebalance siblings + the new slot right after `source_idx`.
    let fresh_keys = generate_n_sort_keys_between(None, None, siblings.len() + 1)?;
    let rebalance_ts = advance_from_max(
        siblings
            .iter()
            .map(|s| s.modified_at.clone())
            .chain(std::iter::once(now.clone())),
    );
    let insert_slot = source_idx + 1;
    let mut new_task_key = String::new();
    let mut before_entries = Vec::with_capacity(siblings.len());
    let mut after_entries = Vec::with_capacity(siblings.len());

    for (slot, key) in fresh_keys.into_iter().enumerate() {
        if slot == insert_slot {
            new_task_key = key;
        } else {
            let orig_idx = if slot < insert_slot { slot } else { slot - 1 };
            let sib = &siblings[orig_idx];
            before_entries.push(TaskPlacement {
                id: sib.id,
                project_id,
                parent_task_id,
                sort_key: sib.sort_key.clone(),
            });
            tx.execute(
                "UPDATE tasks SET sort_key = ?1, modified_at = ?2 WHERE id = ?3",
                (&key, rebalance_ts.as_str(), sib.id.to_string()),
            )?;
            after_entries.push(TaskPlacement {
                id: sib.id,
                project_id,
                parent_task_id,
                sort_key: key,
            });
        }
    }

    Ok((
        new_task_key,
        Some(SortOrderSnapshot::Tasks(before_entries)),
        Some(SortOrderSnapshot::Tasks(after_entries)),
    ))
}

/// Computes a `sort_key` placing a newly duplicated project immediately after `source_id` among
/// sibling projects in `folder_id`, rebalancing cleanly on key ties.
fn plan_and_apply_project_insert_after(
    tx: &Transaction<'_>,
    folder_id: Option<Uuid>,
    siblings: &[SiblingEntry],
    source_id: Uuid,
    now: &UtcTimestamp,
) -> CoreResult<(String, Option<SortOrderSnapshot>, Option<SortOrderSnapshot>)> {
    let Some(source_idx) = siblings.iter().position(|s| s.id == source_id) else {
        let key = compute_insert_sort_key(siblings, InsertPosition::Back)?;
        return Ok((key, None, None));
    };

    let lower_key = siblings[source_idx].sort_key.as_str();
    let upper_key = siblings.get(source_idx + 1).map(|s| s.sort_key.as_str());
    if let Ok(key) = sort_key_between(Some(lower_key), upper_key) {
        return Ok((key, None, None));
    }

    let fresh_keys = generate_n_sort_keys_between(None, None, siblings.len() + 1)?;
    let rebalance_ts = advance_from_max(
        siblings
            .iter()
            .map(|s| s.modified_at.clone())
            .chain(std::iter::once(now.clone())),
    );
    let insert_slot = source_idx + 1;
    let mut new_project_key = String::new();
    let mut before_entries = Vec::with_capacity(siblings.len());
    let mut after_entries = Vec::with_capacity(siblings.len());

    for (slot, key) in fresh_keys.into_iter().enumerate() {
        if slot == insert_slot {
            new_project_key = key;
        } else {
            let orig_idx = if slot < insert_slot { slot } else { slot - 1 };
            let sib = &siblings[orig_idx];
            before_entries.push(ProjectPlacement {
                id: sib.id,
                folder_id,
                sort_key: sib.sort_key.clone(),
            });
            tx.execute(
                "UPDATE projects SET sort_key = ?1, modified_at = ?2 WHERE id = ?3",
                (&key, rebalance_ts.as_str(), sib.id.to_string()),
            )?;
            after_entries.push(ProjectPlacement {
                id: sib.id,
                folder_id,
                sort_key: key,
            });
        }
    }

    Ok((
        new_project_key,
        Some(SortOrderSnapshot::Projects(before_entries)),
        Some(SortOrderSnapshot::Projects(after_entries)),
    ))
}

fn load_batch_active_task_tags(
    tx: &Transaction<'_>,
    task_ids: &[Uuid],
) -> CoreResult<HashMap<Uuid, Vec<TaskTag>>> {
    let mut map: HashMap<Uuid, Vec<TaskTag>> = HashMap::new();
    for chunk in task_ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len(), 1);
        let sql = format!(
            "SELECT tt.id, tt.task_id, tt.tag_id, tt.sort_key, tt.created_at, tt.modified_at, tt.deleted_at
             FROM task_tags tt
             JOIN tags tg
               ON tg.id = tt.tag_id
              AND tg.deleted_at IS NULL
             WHERE tt.deleted_at IS NULL
               AND tt.task_id IN ({placeholders})
             ORDER BY tt.sort_key ASC, tt.created_at ASC, tt.id ASC"
        );
        let mut stmt = tx.prepare(&sql)?;
        let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
        let raw_rows = stmt
            .query_map(params_from_iter(params.iter()), extract_raw_task_tag_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for raw in raw_rows {
            let link = decode_task_tag(raw)?;
            map.entry(link.task_id).or_default().push(link);
        }
    }
    Ok(map)
}

fn insert_cloned_task_tags_in_tx(
    tx: &Transaction<'_>,
    new_task_id: Uuid,
    source_links: &[TaskTag],
    now: &UtcTimestamp,
) -> CoreResult<Vec<TaskTag>> {
    if source_links.is_empty() {
        return Ok(Vec::new());
    }
    let sort_keys = generate_n_sort_keys_between(None, None, source_links.len())?;
    let mut created = Vec::with_capacity(source_links.len());
    for (orig, sort_key) in source_links.iter().zip(sort_keys) {
        let new_link_id = Uuid::new_v4();
        tx.execute(
            "INSERT INTO task_tags (id, task_id, tag_id, sort_key, created_at, modified_at, deleted_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6, NULL)",
            (
                new_link_id.to_string(),
                new_task_id.to_string(),
                orig.tag_id.to_string(),
                &sort_key,
                now.as_str(),
                now.as_str(),
            ),
        )?;
        created.push(TaskTag {
            id: new_link_id,
            task_id: new_task_id,
            tag_id: orig.tag_id,
            sort_key,
            created_at: now.clone(),
            modified_at: now.clone(),
            deleted_at: None,
        });
    }
    Ok(created)
}

fn insert_task_row_in_tx(tx: &Transaction<'_>, task: &Task) -> CoreResult<()> {
    let repeat_rule_json = task
        .repeat_rule
        .as_ref()
        .map(RepeatRule::to_json_string)
        .transpose()?;
    let project_str = task.project_id.map(|id| id.to_string());
    let parent_str = task.parent_task_id.map(|id| id.to_string());
    let estimated_i64 = task.estimated_minutes.map(i64::from);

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
            NULL, ?15, ?16,
            ?17, ?18, ?19
         )",
        params![
            task.id.to_string(),
            &task.title,
            task.note.as_deref(),
            project_str.as_deref(),
            parent_str.as_deref(),
            task.order_mode.as_str(),
            &task.sort_key,
            task.defer_at.as_ref().map(FloatingLocalDateTime::as_str),
            task.planned_at.as_ref().map(FloatingLocalDateTime::as_str),
            task.due_at.as_ref().map(FloatingLocalDateTime::as_str),
            i64::from(task.flagged),
            estimated_i64,
            repeat_rule_json.as_deref(),
            task.notification_offsets_json.as_deref(),
            task.completed_at.as_ref().map(UtcTimestamp::as_str),
            task.dropped_at.as_ref().map(UtcTimestamp::as_str),
            task.created_at.as_str(),
            task.modified_at.as_str(),
            task.deleted_at.as_ref().map(UtcTimestamp::as_str),
        ],
    )?;
    Ok(())
}

fn insert_project_row_in_tx(tx: &Transaction<'_>, project: &Project) -> CoreResult<()> {
    let folder_str = project.folder_id.map(|id| id.to_string());
    let review_days_i64 = project.review_interval_days.map(i64::from);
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
            project.id.to_string(),
            &project.title,
            project.note.as_deref(),
            folder_str.as_deref(),
            &project.sort_key,
            project.project_type.as_str(),
            project.status.as_str(),
            project.defer_at.as_ref().map(FloatingLocalDateTime::as_str),
            project
                .planned_at
                .as_ref()
                .map(FloatingLocalDateTime::as_str),
            project.due_at.as_ref().map(FloatingLocalDateTime::as_str),
            i64::from(project.flagged),
            i64::from(project.auto_complete),
            review_days_i64,
            project.last_reviewed_at.as_ref().map(UtcTimestamp::as_str),
            project.next_review_at.as_ref().map(UtcTimestamp::as_str),
            project.completed_at.as_ref().map(UtcTimestamp::as_str),
            project.dropped_at.as_ref().map(UtcTimestamp::as_str),
            project.created_at.as_str(),
            project.modified_at.as_str(),
            project.deleted_at.as_ref().map(UtcTimestamp::as_str),
        ],
    )?;
    Ok(())
}

/// Computes the 1-based maximum nesting depth of a forest of tasks (`0` if empty, `1` if flat,
/// `k` for a chain of `k` tasks) with cycle detection.
fn compute_task_forest_max_depth(tasks: &[Task]) -> CoreResult<usize> {
    if tasks.is_empty() {
        return Ok(0);
    }

    let id_set: HashSet<Uuid> = tasks.iter().map(|t| t.id).collect();
    let mut children_by_parent: HashMap<Option<Uuid>, Vec<Uuid>> = HashMap::new();
    for task in tasks {
        let parent_key = task.parent_task_id.filter(|pid| id_set.contains(pid));
        children_by_parent
            .entry(parent_key)
            .or_default()
            .push(task.id);
    }

    let mut visited: HashSet<Uuid> = HashSet::with_capacity(tasks.len());
    let mut queue: VecDeque<(Uuid, usize)> = VecDeque::new();
    if let Some(roots) = children_by_parent.get(&None) {
        for &rid in roots {
            if visited.insert(rid) {
                queue.push_back((rid, 1));
            }
        }
    }

    let mut max_depth = 0usize;
    while let Some((node_id, depth)) = queue.pop_front() {
        if depth > max_depth {
            max_depth = depth;
        }
        if let Some(children) = children_by_parent.get(&Some(node_id)) {
            for &cid in children {
                if !visited.insert(cid) {
                    return Err(CoreError::Storage(format!(
                        "corrupted task parent hierarchy cycle detected near '{cid}'"
                    )));
                }
                queue.push_back((cid, depth + 1));
            }
        }
    }

    if visited.len() != tasks.len() {
        return Err(CoreError::Storage(
            "corrupted task parent hierarchy cycle detected in project".to_string(),
        ));
    }

    Ok(max_depth)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::domain::{RepeatAnchor, RepeatUnit};
    use crate::storage::{
        CreateFolderInput, CreateProjectInput, CreateTagInput, CreateTaskInput,
        MAX_HIERARCHY_DEPTH, UpdateProjectInput,
    };

    fn dt(s: &str) -> FloatingLocalDateTime {
        FloatingLocalDateTime::parse_datetime(s).expect("valid local datetime")
    }

    fn utc(s: &str) -> UtcTimestamp {
        UtcTimestamp::parse(s).expect("valid utc timestamp")
    }

    #[test]
    fn duplicate_task_subtree_clones_three_levels_tags_planned_at_and_inserts_adjacent() {
        let mut storage = Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "季度发布".to_string(),
                ..Default::default()
            })
            .unwrap();
        let tag_alpha = storage
            .create_tag(CreateTagInput {
                title: "核心".to_string(),
                ..Default::default()
            })
            .unwrap();
        let tag_beta = storage
            .create_tag(CreateTagInput {
                title: "深度工作".to_string(),
                ..Default::default()
            })
            .unwrap();
        let tag_gamma = storage
            .create_tag(CreateTagInput {
                title: "复盘".to_string(),
                ..Default::default()
            })
            .unwrap();

        let before = storage
            .create_task(CreateTaskInput {
                title: "前置任务".to_string(),
                project_id: Some(proj.id),
                ..Default::default()
            })
            .unwrap();
        let repeat_rule = RepeatRule {
            anchor: RepeatAnchor::FixedSchedule,
            interval: 2,
            unit: RepeatUnit::Weeks,
            weekdays: Vec::new(),
            anchor_day: None,
            ..RepeatRule::default()
        };
        let root = storage
            .create_task(CreateTaskInput {
                title: "发布检查清单".to_string(),
                note: Some("完整 SOP 说明".to_string()),
                project_id: Some(proj.id),
                order_mode: OrderMode::Sequential,
                defer_at: Some(dt("2026-12-10T09:00")),
                planned_at: Some(dt("2026-12-11T10:30")),
                due_at: Some(dt("2026-12-15T18:00")),
                flagged: true,
                estimated_minutes: Some(45),
                repeat_rule: Some(repeat_rule.clone()),
                notification_offsets_json: Some(r#"[-30,-10]"#.to_string()),
                tag_ids: vec![tag_alpha.id, tag_beta.id],
                ..Default::default()
            })
            .unwrap();
        let after = storage
            .create_task(CreateTaskInput {
                title: "后续任务".to_string(),
                project_id: Some(proj.id),
                ..Default::default()
            })
            .unwrap();

        let child_a = storage
            .create_task(CreateTaskInput {
                title: "步骤 A".to_string(),
                project_id: Some(proj.id),
                parent_task_id: Some(root.id),
                planned_at: Some(dt("2026-12-12T14:00")),
                tag_ids: vec![tag_beta.id],
                ..Default::default()
            })
            .unwrap();
        let child_b = storage
            .create_task(CreateTaskInput {
                title: "步骤 B".to_string(),
                project_id: Some(proj.id),
                parent_task_id: Some(root.id),
                ..Default::default()
            })
            .unwrap();
        let deleted_child = storage
            .create_task(CreateTaskInput {
                title: "已删除子步骤".to_string(),
                project_id: Some(proj.id),
                parent_task_id: Some(root.id),
                ..Default::default()
            })
            .unwrap();
        storage.soft_delete_task(deleted_child.id).unwrap();

        let grandchild = storage
            .create_task(CreateTaskInput {
                title: "步骤 A.1（三层嵌套）".to_string(),
                project_id: Some(proj.id),
                parent_task_id: Some(child_a.id),
                tag_ids: vec![tag_gamma.id, tag_alpha.id],
                ..Default::default()
            })
            .unwrap();

        let outcome = storage.duplicate_task_subtree(root.id).unwrap();
        assert_eq!(outcome.source_task_id, root.id);
        assert_eq!(outcome.duplicated_tasks.len(), 4);
        assert_eq!(outcome.copied_tag_link_count, 5);

        // Adjacent sort_key placement: before < root < dup_root < after
        assert!(before.sort_key < root.sort_key);
        assert!(root.sort_key < outcome.root_task.sort_key);
        assert!(outcome.root_task.sort_key < after.sort_key);

        // Every cloned ID is brand new and distinct from all source IDs.
        let src_ids: HashSet<Uuid> = [root.id, child_a.id, child_b.id, grandchild.id]
            .into_iter()
            .collect();
        let dup_ids: HashSet<Uuid> = outcome.duplicated_tasks.iter().map(|t| t.id).collect();
        assert_eq!(dup_ids.len(), 4);
        assert!(src_ids.is_disjoint(&dup_ids));

        // Root fields copied completely.
        let dup_root = &outcome.root_task;
        assert_eq!(dup_root.title, root.title);
        assert_eq!(dup_root.note, root.note);
        assert_eq!(dup_root.project_id, Some(proj.id));
        assert_eq!(dup_root.parent_task_id, None);
        assert_eq!(dup_root.order_mode, OrderMode::Sequential);
        assert_eq!(dup_root.defer_at, root.defer_at);
        assert_eq!(dup_root.planned_at, root.planned_at);
        assert_eq!(dup_root.due_at, root.due_at);
        assert!(dup_root.flagged);
        assert_eq!(dup_root.estimated_minutes, Some(45));
        assert_eq!(dup_root.repeat_rule, Some(repeat_rule));
        assert_eq!(
            dup_root.notification_offsets_json.as_deref(),
            Some(r#"[-30,-10]"#)
        );

        let id_map: HashMap<Uuid, Uuid> = outcome.id_map.iter().copied().collect();
        let dup_child_a = storage.get_task(id_map[&child_a.id]).unwrap().unwrap();
        let dup_child_b = storage.get_task(id_map[&child_b.id]).unwrap().unwrap();
        let dup_grand = storage.get_task(id_map[&grandchild.id]).unwrap().unwrap();
        assert_eq!(dup_child_a.parent_task_id, Some(dup_root.id));
        assert_eq!(dup_child_b.parent_task_id, Some(dup_root.id));
        assert_eq!(dup_grand.parent_task_id, Some(dup_child_a.id));
        assert_eq!(dup_child_a.planned_at, Some(dt("2026-12-12T14:00")));
        assert!(dup_child_a.sort_key < dup_child_b.sort_key);

        // Exact tag display order preserved on every level.
        assert_eq!(
            storage
                .capture_task_snapshot(dup_root.id)
                .unwrap()
                .unwrap()
                .tag_ids,
            vec![tag_alpha.id, tag_beta.id]
        );
        assert_eq!(
            storage
                .capture_task_snapshot(dup_child_a.id)
                .unwrap()
                .unwrap()
                .tag_ids,
            vec![tag_beta.id]
        );
        assert_eq!(
            storage
                .capture_task_snapshot(dup_grand.id)
                .unwrap()
                .unwrap()
                .tag_ids,
            vec![tag_gamma.id, tag_alpha.id]
        );
    }

    #[test]
    fn duplicate_task_subtree_resets_completed_and_dropped_subtasks_by_default_and_respects_option()
    {
        let mut storage = Storage::open_in_memory().unwrap();
        let root = storage
            .create_task(CreateTaskInput {
                title: "周度模板".to_string(),
                ..Default::default()
            })
            .unwrap();
        let child_done = storage
            .create_task(CreateTaskInput {
                title: "已完成子任务".to_string(),
                parent_task_id: Some(root.id),
                ..Default::default()
            })
            .unwrap();
        let child_drop = storage
            .create_task(CreateTaskInput {
                title: "已放弃子任务".to_string(),
                parent_task_id: Some(root.id),
                ..Default::default()
            })
            .unwrap();
        let child_active = storage
            .create_task(CreateTaskInput {
                title: "活跃子任务".to_string(),
                parent_task_id: Some(root.id),
                ..Default::default()
            })
            .unwrap();

        storage
            .set_task_status(child_done.id, TaskLifecycleStatus::Completed)
            .unwrap();
        storage
            .set_task_status(child_drop.id, TaskLifecycleStatus::Dropped)
            .unwrap();
        storage
            .set_task_status(root.id, TaskLifecycleStatus::Completed)
            .unwrap();

        // Default (`reset_subtask_completion = true`): all nodes reset to Active.
        let default_dup = storage.duplicate_task_subtree(root.id).unwrap();
        for task in &default_dup.duplicated_tasks {
            assert_eq!(task.lifecycle_status(), TaskLifecycleStatus::Active);
            assert!(task.completed_at.is_none());
            assert!(task.dropped_at.is_none());
        }

        // With `reset_subtask_completion = false` and custom suffix:
        let preserved_dup = storage
            .duplicate_task_subtree_with_options(
                root.id,
                DuplicateTaskOptions {
                    reset_subtask_completion: false,
                    title_suffix: Some(" (副本)".to_string()),
                },
            )
            .unwrap();
        assert_eq!(preserved_dup.root_task.title, "周度模板 (副本)");
        assert_eq!(
            preserved_dup.root_task.lifecycle_status(),
            TaskLifecycleStatus::Active
        );
        let map: HashMap<Uuid, Uuid> = preserved_dup.id_map.iter().copied().collect();
        assert_eq!(
            storage
                .get_task(map[&child_done.id])
                .unwrap()
                .unwrap()
                .lifecycle_status(),
            TaskLifecycleStatus::Completed
        );
        assert_eq!(
            storage
                .get_task(map[&child_drop.id])
                .unwrap()
                .unwrap()
                .lifecycle_status(),
            TaskLifecycleStatus::Dropped
        );
        assert_eq!(
            storage
                .get_task(map[&child_active.id])
                .unwrap()
                .unwrap()
                .lifecycle_status(),
            TaskLifecycleStatus::Active
        );
    }

    #[test]
    fn duplicate_task_subtree_handles_sibling_sort_key_tie_rebalance_and_undo_redo() {
        let mut storage = Storage::open_in_memory().unwrap();
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "同键任务 1".to_string(),
                ..Default::default()
            })
            .unwrap();
        let t2 = storage
            .create_task(CreateTaskInput {
                title: "同键任务 2".to_string(),
                ..Default::default()
            })
            .unwrap();

        // Force identical sort_key on t1 and t2 (with t1 strictly ordered before t2 by created_at)
        // to deterministically exercise the tie-rebalance fallback.
        let t2_later_created = t1.created_at.advance_monotonically();
        storage
            .connection()
            .execute(
                "UPDATE tasks SET sort_key = ?1, created_at = ?2 WHERE id = ?3",
                (&t1.sort_key, t2_later_created.as_str(), t2.id.to_string()),
            )
            .unwrap();

        let outcome = storage.duplicate_task_subtree(t1.id).unwrap();
        assert!(outcome.undo_snapshot.sibling_order_before.is_some());
        assert!(outcome.undo_snapshot.sibling_order_after.is_some());

        let t1_after = storage.get_task(t1.id).unwrap().unwrap();
        let t2_after = storage.get_task(t2.id).unwrap().unwrap();
        assert!(t1_after.sort_key < outcome.root_task.sort_key);
        assert!(outcome.root_task.sort_key < t2_after.sort_key);

        // Undo reverts duplicate and restores original sibling sort keys atomically.
        storage.undo_duplicate_task(&outcome.undo_snapshot).unwrap();
        assert!(storage.get_task(outcome.root_task.id).unwrap().is_none());
        assert_eq!(
            storage.get_task(t1.id).unwrap().unwrap().sort_key,
            t1.sort_key
        );
        assert_eq!(
            storage.get_task(t2.id).unwrap().unwrap().sort_key,
            t1.sort_key
        );

        // Redo resurrects duplicate and reapplies rebalanced keys.
        let redone = storage.redo_duplicate_task(&outcome.undo_snapshot).unwrap();
        assert_eq!(redone.id, outcome.root_task.id);
        let t1_redone = storage.get_task(t1.id).unwrap().unwrap();
        let t2_redone = storage.get_task(t2.id).unwrap().unwrap();
        assert!(t1_redone.sort_key < redone.sort_key);
        assert!(redone.sort_key < t2_redone.sort_key);
    }

    #[test]
    fn duplicate_task_subtree_preserves_nested_parent_and_rejects_missing_task() {
        let mut storage = Storage::open_in_memory().unwrap();
        let parent = storage
            .create_task(CreateTaskInput {
                title: "父行动组".to_string(),
                ..Default::default()
            })
            .unwrap();
        let child = storage
            .create_task(CreateTaskInput {
                title: "子行动".to_string(),
                parent_task_id: Some(parent.id),
                ..Default::default()
            })
            .unwrap();
        let grand = storage
            .create_task(CreateTaskInput {
                title: "孙行动".to_string(),
                parent_task_id: Some(child.id),
                ..Default::default()
            })
            .unwrap();

        let dup = storage.duplicate_task_subtree(child.id).unwrap();
        assert_eq!(dup.root_task.parent_task_id, Some(parent.id));
        assert!(child.sort_key < dup.root_task.sort_key);
        let map: HashMap<Uuid, Uuid> = dup.id_map.iter().copied().collect();
        let dup_grand = storage.get_task(map[&grand.id]).unwrap().unwrap();
        assert_eq!(dup_grand.parent_task_id, Some(dup.root_task.id));

        // Missing or soft-deleted task returns CoreError::NotFound.
        assert!(matches!(
            storage.duplicate_task_subtree(Uuid::new_v4()),
            Err(CoreError::NotFound(_))
        ));
        storage.soft_delete_task(dup.root_task.id).unwrap();
        assert!(matches!(
            storage.duplicate_task_subtree(dup.root_task.id),
            Err(CoreError::NotFound(_))
        ));
    }

    #[test]
    fn duplicate_project_instantiates_on_hold_template_to_active_with_reset_tasks_and_adjacent_order()
     {
        let mut storage = Storage::open_in_memory().unwrap();
        let folder = storage
            .create_folder(CreateFolderInput {
                title: "SOP 模板库".to_string(),
                ..Default::default()
            })
            .unwrap();
        let p_before = storage
            .create_project(CreateProjectInput {
                title: "前面项目".to_string(),
                folder_id: Some(folder.id),
                ..Default::default()
            })
            .unwrap();
        let template = storage
            .create_project(CreateProjectInput {
                title: "发版模板".to_string(),
                note: Some("标准发版流程".to_string()),
                folder_id: Some(folder.id),
                project_type: ProjectType::Sequential,
                defer_at: Some(dt("2026-12-10T08:00")),
                planned_at: Some(dt("2026-12-12T09:00")),
                due_at: Some(dt("2026-12-20T18:00")),
                flagged: true,
                auto_complete: true,
                review_interval_days: Some(14),
                next_review_at: Some(utc("2026-12-25T00:00:00.000Z")),
                ..Default::default()
            })
            .unwrap();
        let template = storage
            .update_project(
                template.id,
                UpdateProjectInput {
                    status: Some(ProjectStatus::OnHold),
                    ..Default::default()
                },
            )
            .unwrap();
        let p_after = storage
            .create_project(CreateProjectInput {
                title: "后面项目".to_string(),
                folder_id: Some(folder.id),
                ..Default::default()
            })
            .unwrap();

        let tag_qa = storage
            .create_tag(CreateTagInput {
                title: "QA".to_string(),
                ..Default::default()
            })
            .unwrap();
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "准备变更日志".to_string(),
                project_id: Some(template.id),
                tag_ids: vec![tag_qa.id],
                ..Default::default()
            })
            .unwrap();
        let t1_sub = storage
            .create_task(CreateTaskInput {
                title: "核对版本号".to_string(),
                project_id: Some(template.id),
                parent_task_id: Some(t1.id),
                ..Default::default()
            })
            .unwrap();
        storage
            .set_task_status(t1_sub.id, TaskLifecycleStatus::Completed)
            .unwrap();
        storage
            .set_task_status(t1.id, TaskLifecycleStatus::Completed)
            .unwrap();

        let outcome = storage
            .duplicate_project(
                template.id,
                DuplicateProjectOptions::from_template(Some("v2.0 正式发布".to_string())),
            )
            .unwrap();

        assert_eq!(outcome.source_project_id, template.id);
        assert_ne!(outcome.project.id, template.id);
        assert_eq!(outcome.project.title, "v2.0 正式发布");
        assert_eq!(outcome.project.status, ProjectStatus::Active);
        assert_eq!(outcome.project.completed_at, None);
        assert_eq!(outcome.project.dropped_at, None);
        assert!(outcome.project.last_reviewed_at.is_some());
        assert_eq!(outcome.project.next_review_at, None);
        assert_eq!(outcome.project.project_type, ProjectType::Sequential);
        assert!(outcome.project.auto_complete);
        assert!(outcome.project.flagged);
        assert_eq!(outcome.project.planned_at, Some(dt("2026-12-12T09:00")));
        assert_eq!(outcome.project.review_interval_days, Some(14));
        assert_eq!(outcome.project.folder_id, Some(folder.id));

        // Adjacent placement in folder: p_before < template < new_project < p_after
        assert!(p_before.sort_key < template.sort_key);
        assert!(template.sort_key < outcome.project.sort_key);
        assert!(outcome.project.sort_key < p_after.sort_key);

        // Tasks cloned with hierarchy, tags, and reset to Active.
        assert_eq!(outcome.duplicated_tasks.len(), 2);
        assert_eq!(outcome.copied_tag_link_count, 1);
        let map: HashMap<Uuid, Uuid> = outcome.task_id_map.iter().copied().collect();
        let dup_t1 = storage.get_task(map[&t1.id]).unwrap().unwrap();
        let dup_sub = storage.get_task(map[&t1_sub.id]).unwrap().unwrap();
        assert_eq!(dup_t1.project_id, Some(outcome.project.id));
        assert_eq!(dup_t1.parent_task_id, None);
        assert_eq!(dup_t1.lifecycle_status(), TaskLifecycleStatus::Active);
        assert_eq!(dup_sub.project_id, Some(outcome.project.id));
        assert_eq!(dup_sub.parent_task_id, Some(dup_t1.id));
        assert_eq!(dup_sub.lifecycle_status(), TaskLifecycleStatus::Active);
        assert_eq!(
            storage
                .capture_task_snapshot(dup_t1.id)
                .unwrap()
                .unwrap()
                .tag_ids,
            vec![tag_qa.id]
        );

        // Original template stays OnHold with completed tasks untouched.
        let orig_template = storage.get_project(template.id).unwrap().unwrap();
        assert_eq!(orig_template.status, ProjectStatus::OnHold);
        assert_eq!(
            storage.get_task(t1.id).unwrap().unwrap().lifecycle_status(),
            TaskLifecycleStatus::Completed
        );
    }

    #[test]
    fn duplicate_project_default_suffix_preserve_on_hold_and_target_folder() {
        let mut storage = Storage::open_in_memory().unwrap();
        let f_dest = storage
            .create_folder(CreateFolderInput {
                title: "目标目录".to_string(),
                ..Default::default()
            })
            .unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "年度规划".to_string(),
                ..Default::default()
            })
            .unwrap();
        let proj = storage
            .update_project(
                proj.id,
                UpdateProjectInput {
                    status: Some(ProjectStatus::OnHold),
                    ..Default::default()
                },
            )
            .unwrap();

        let default_copy = storage
            .duplicate_project(proj.id, DuplicateProjectOptions::default())
            .unwrap();
        assert_eq!(default_copy.project.title, "年度规划 (副本)");
        assert_eq!(default_copy.project.status, ProjectStatus::Active);

        let on_hold_copy = storage
            .duplicate_project(
                proj.id,
                DuplicateProjectOptions {
                    activate_if_on_hold: false,
                    title_override: None,
                    title_suffix: None,
                    target_folder_id: Some(Some(f_dest.id)),
                    reset_task_completion: true,
                },
            )
            .unwrap();
        assert_eq!(on_hold_copy.project.title, "年度规划");
        assert_eq!(on_hold_copy.project.status, ProjectStatus::OnHold);
        assert_eq!(on_hold_copy.project.folder_id, Some(f_dest.id));

        assert!(matches!(
            storage.duplicate_project(Uuid::new_v4(), DuplicateProjectOptions::default()),
            Err(CoreError::NotFound(_))
        ));
    }

    #[test]
    fn duplicate_project_undo_and_redo_cycle_is_atomic_and_lossless() {
        let mut storage = Storage::open_in_memory().unwrap();
        let tag = storage
            .create_tag(CreateTagInput {
                title: "模板标签".to_string(),
                ..Default::default()
            })
            .unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "原项目".to_string(),
                ..Default::default()
            })
            .unwrap();
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "动作一".to_string(),
                project_id: Some(proj.id),
                tag_ids: vec![tag.id],
                ..Default::default()
            })
            .unwrap();
        let _t2 = storage
            .create_task(CreateTaskInput {
                title: "动作一的子步骤".to_string(),
                project_id: Some(proj.id),
                parent_task_id: Some(t1.id),
                ..Default::default()
            })
            .unwrap();

        let dup = storage
            .duplicate_project(proj.id, DuplicateProjectOptions::default())
            .unwrap();
        let dup_proj_id = dup.project.id;
        let dup_task_ids: Vec<Uuid> = dup.duplicated_tasks.iter().map(|t| t.id).collect();

        // Undo soft-deletes duplicated project + all cloned tasks.
        storage.undo_duplicate_project(&dup.undo_snapshot).unwrap();
        assert!(storage.get_project(dup_proj_id).unwrap().is_none());
        for tid in &dup_task_ids {
            assert!(storage.get_task(*tid).unwrap().is_none());
        }
        // Source untouched.
        assert!(storage.get_project(proj.id).unwrap().is_some());

        // Redo resurrects exact same project ID, task IDs, and tags.
        let redone = storage.redo_duplicate_project(&dup.undo_snapshot).unwrap();
        assert_eq!(redone.id, dup_proj_id);
        for tid in &dup_task_ids {
            assert!(storage.get_task(*tid).unwrap().is_some());
        }
        let map: HashMap<Uuid, Uuid> = dup.task_id_map.iter().copied().collect();
        assert_eq!(
            storage
                .capture_task_snapshot(map[&t1.id])
                .unwrap()
                .unwrap()
                .tag_ids,
            vec![tag.id]
        );

        // Second Undo is idempotent.
        storage.undo_duplicate_project(&dup.undo_snapshot).unwrap();
        assert!(storage.get_project(dup_proj_id).unwrap().is_none());
    }

    #[test]
    fn convert_inbox_action_group_to_project_inherits_fields_default_review_and_promotes_children()
    {
        let mut storage = Storage::open_in_memory().unwrap();
        storage.set_default_review_interval_days(Some(14)).unwrap();

        let tag_root = storage
            .create_tag(CreateTagInput {
                title: "待厘清".to_string(),
                ..Default::default()
            })
            .unwrap();
        let tag_child = storage
            .create_tag(CreateTagInput {
                title: "执行中".to_string(),
                ..Default::default()
            })
            .unwrap();

        let root = storage
            .create_task(CreateTaskInput {
                title: "搭建家庭书房".to_string(),
                note: Some("预算与布局方案".to_string()),
                order_mode: OrderMode::Sequential,
                defer_at: Some(dt("2026-12-10T08:00")),
                planned_at: Some(dt("2026-12-12T10:00")),
                due_at: Some(dt("2026-12-30T20:00")),
                flagged: true,
                estimated_minutes: Some(120),
                tag_ids: vec![tag_root.id],
                ..Default::default()
            })
            .unwrap();
        let c1 = storage
            .create_task(CreateTaskInput {
                title: "量尺选书桌".to_string(),
                parent_task_id: Some(root.id),
                tag_ids: vec![tag_child.id],
                ..Default::default()
            })
            .unwrap();
        let c2 = storage
            .create_task(CreateTaskInput {
                title: "采购护眼台灯".to_string(),
                parent_task_id: Some(root.id),
                ..Default::default()
            })
            .unwrap();
        let g1 = storage
            .create_task(CreateTaskInput {
                title: "测量墙面净宽".to_string(),
                parent_task_id: Some(c1.id),
                ..Default::default()
            })
            .unwrap();

        let outcome = storage.convert_task_to_project(root.id, None).unwrap();
        assert_eq!(outcome.source_task_id, root.id);
        assert_eq!(outcome.promoted_child_task_ids, vec![c1.id, c2.id]);
        assert_eq!(outcome.migrated_descendant_count, 3);
        assert_eq!(outcome.source_tag_ids, vec![tag_root.id]);

        let proj = &outcome.project;
        assert_eq!(proj.title, "搭建家庭书房");
        assert_eq!(proj.note.as_deref(), Some("预算与布局方案"));
        assert_eq!(proj.project_type, ProjectType::Sequential);
        assert_eq!(proj.status, ProjectStatus::Active);
        assert_eq!(proj.folder_id, None);
        assert_eq!(proj.defer_at, Some(dt("2026-12-10T08:00")));
        assert_eq!(proj.planned_at, Some(dt("2026-12-12T10:00")));
        assert_eq!(proj.due_at, Some(dt("2026-12-30T20:00")));
        assert!(proj.flagged);
        assert_eq!(proj.review_interval_days, Some(14));

        // Source container task soft-deleted; direct children promoted to top-level; grandchild migrated.
        assert!(storage.get_task(root.id).unwrap().is_none());
        let c1_after = storage.get_task(c1.id).unwrap().unwrap();
        let c2_after = storage.get_task(c2.id).unwrap().unwrap();
        let g1_after = storage.get_task(g1.id).unwrap().unwrap();
        assert_eq!(c1_after.project_id, Some(proj.id));
        assert_eq!(c1_after.parent_task_id, None);
        assert_eq!(c1_after.sort_key, c1.sort_key);
        assert_eq!(c2_after.project_id, Some(proj.id));
        assert_eq!(c2_after.parent_task_id, None);
        assert_eq!(g1_after.project_id, Some(proj.id));
        assert_eq!(g1_after.parent_task_id, Some(c1.id));
        assert_eq!(
            storage
                .capture_task_snapshot(c1.id)
                .unwrap()
                .unwrap()
                .tag_ids,
            vec![tag_child.id]
        );

        // Undo restores 100% original Inbox action-group topology, root ID, sort_key, and tags!
        let restored_root = storage
            .undo_convert_task_to_project(&outcome.undo_snapshot)
            .unwrap();
        assert_eq!(restored_root.id, root.id);
        assert_eq!(restored_root.project_id, None);
        assert_eq!(restored_root.parent_task_id, None);
        assert_eq!(restored_root.sort_key, root.sort_key);
        assert_eq!(restored_root.estimated_minutes, Some(120));
        assert!(storage.get_project(proj.id).unwrap().is_none());
        assert_eq!(
            storage
                .capture_task_snapshot(root.id)
                .unwrap()
                .unwrap()
                .tag_ids,
            vec![tag_root.id]
        );
        let c1_undone = storage.get_task(c1.id).unwrap().unwrap();
        let g1_undone = storage.get_task(g1.id).unwrap().unwrap();
        assert_eq!(c1_undone.project_id, None);
        assert_eq!(c1_undone.parent_task_id, Some(root.id));
        assert_eq!(g1_undone.project_id, None);
        assert_eq!(g1_undone.parent_task_id, Some(c1.id));

        // Redo re-applies conversion with exact same project ID.
        let redone_proj = storage
            .redo_convert_task_to_project(&outcome.undo_snapshot)
            .unwrap();
        assert_eq!(redone_proj.id, proj.id);
        assert!(storage.get_task(root.id).unwrap().is_none());
        let c1_redone = storage.get_task(c1.id).unwrap().unwrap();
        assert_eq!(c1_redone.project_id, Some(proj.id));
        assert_eq!(c1_redone.parent_task_id, None);
    }

    #[test]
    fn convert_project_task_to_project_inherits_source_project_folder_by_default() {
        let mut storage = Storage::open_in_memory().unwrap();
        storage.set_default_review_interval_days(None).unwrap();

        let folder_work = storage
            .create_folder(CreateFolderInput {
                title: "工作".to_string(),
                ..Default::default()
            })
            .unwrap();
        let folder_other = storage
            .create_folder(CreateFolderInput {
                title: "研发".to_string(),
                ..Default::default()
            })
            .unwrap();
        let parent_proj = storage
            .create_project(CreateProjectInput {
                title: "年度大项目".to_string(),
                folder_id: Some(folder_work.id),
                ..Default::default()
            })
            .unwrap();
        let t_inherit = storage
            .create_task(CreateTaskInput {
                title: "拆分子项目 A".to_string(),
                project_id: Some(parent_proj.id),
                ..Default::default()
            })
            .unwrap();
        let t_override = storage
            .create_task(CreateTaskInput {
                title: "拆分子项目 B".to_string(),
                project_id: Some(parent_proj.id),
                ..Default::default()
            })
            .unwrap();

        let out_inherit = storage.convert_task_to_project(t_inherit.id, None).unwrap();
        assert_eq!(out_inherit.project.folder_id, Some(folder_work.id));
        assert_eq!(out_inherit.project.review_interval_days, None);

        let out_override = storage
            .convert_task_to_project(t_override.id, Some(folder_other.id))
            .unwrap();
        assert_eq!(out_override.project.folder_id, Some(folder_other.id));
    }

    #[test]
    fn convert_project_to_action_group_into_target_project_and_inbox() {
        let mut storage = Storage::open_in_memory().unwrap();
        let target_proj = storage
            .create_project(CreateProjectInput {
                title: "主项目".to_string(),
                ..Default::default()
            })
            .unwrap();
        let existing_task = storage
            .create_task(CreateTaskInput {
                title: "主项目既有任务".to_string(),
                project_id: Some(target_proj.id),
                ..Default::default()
            })
            .unwrap();

        let tag = storage
            .create_tag(CreateTagInput {
                title: "开发".to_string(),
                ..Default::default()
            })
            .unwrap();
        let seq_proj = storage
            .create_project(CreateProjectInput {
                title: "子模块重构".to_string(),
                note: Some("重构计划".to_string()),
                project_type: ProjectType::Sequential,
                defer_at: Some(dt("2026-12-10T09:00")),
                planned_at: Some(dt("2026-12-11T10:00")),
                due_at: Some(dt("2026-12-18T18:00")),
                flagged: true,
                auto_complete: true,
                ..Default::default()
            })
            .unwrap();
        let s1 = storage
            .create_task(CreateTaskInput {
                title: "梳理接口".to_string(),
                project_id: Some(seq_proj.id),
                tag_ids: vec![tag.id],
                ..Default::default()
            })
            .unwrap();
        let s1_child = storage
            .create_task(CreateTaskInput {
                title: "补充单测".to_string(),
                project_id: Some(seq_proj.id),
                parent_task_id: Some(s1.id),
                ..Default::default()
            })
            .unwrap();

        let out = storage
            .convert_project_to_action_group(seq_proj.id, Some(target_proj.id))
            .unwrap();
        assert_eq!(out.source_project_id, seq_proj.id);
        assert_eq!(out.nested_top_level_task_ids, vec![s1.id]);
        assert_eq!(out.migrated_task_count, 2);

        let group = &out.action_group_task;
        assert_eq!(group.title, "子模块重构");
        assert_eq!(group.note.as_deref(), Some("重构计划"));
        assert_eq!(group.project_id, Some(target_proj.id));
        assert_eq!(group.parent_task_id, None);
        assert_eq!(group.order_mode, OrderMode::Sequential);
        assert_eq!(group.defer_at, Some(dt("2026-12-10T09:00")));
        assert_eq!(group.planned_at, Some(dt("2026-12-11T10:00")));
        assert_eq!(group.due_at, Some(dt("2026-12-18T18:00")));
        assert!(group.flagged);
        assert!(existing_task.sort_key < group.sort_key);

        assert!(storage.get_project(seq_proj.id).unwrap().is_none());
        let s1_after = storage.get_task(s1.id).unwrap().unwrap();
        let s1_child_after = storage.get_task(s1_child.id).unwrap().unwrap();
        assert_eq!(s1_after.project_id, Some(target_proj.id));
        assert_eq!(s1_after.parent_task_id, Some(group.id));
        assert_eq!(s1_child_after.project_id, Some(target_proj.id));
        assert_eq!(s1_child_after.parent_task_id, Some(s1.id));
        assert_eq!(
            storage
                .capture_task_snapshot(s1.id)
                .unwrap()
                .unwrap()
                .tag_ids,
            vec![tag.id]
        );

        // SingleActions project converted into Inbox (`target_project_id = None`) maps to Parallel.
        let single_proj = storage
            .create_project(CreateProjectInput {
                title: "杂项清单".to_string(),
                project_type: ProjectType::SingleActions,
                ..Default::default()
            })
            .unwrap();
        let m1 = storage
            .create_task(CreateTaskInput {
                title: "买电池".to_string(),
                project_id: Some(single_proj.id),
                ..Default::default()
            })
            .unwrap();

        let inbox_out = storage
            .convert_project_to_action_group(single_proj.id, None)
            .unwrap();
        assert_eq!(inbox_out.action_group_task.project_id, None);
        assert_eq!(inbox_out.action_group_task.order_mode, OrderMode::Parallel);
        let m1_after = storage.get_task(m1.id).unwrap().unwrap();
        assert_eq!(m1_after.project_id, None);
        assert_eq!(
            m1_after.parent_task_id,
            Some(inbox_out.action_group_task.id)
        );
    }

    #[test]
    fn convert_project_to_action_group_rejects_self_loop_atomically() {
        let mut storage = Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "防自环项目".to_string(),
                ..Default::default()
            })
            .unwrap();
        let task = storage
            .create_task(CreateTaskInput {
                title: "内部任务".to_string(),
                project_id: Some(proj.id),
                ..Default::default()
            })
            .unwrap();

        let err = storage
            .convert_project_to_action_group(proj.id, Some(proj.id))
            .unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)));

        // Database untouched.
        assert!(storage.get_project(proj.id).unwrap().is_some());
        let intact = storage.get_task(task.id).unwrap().unwrap();
        assert_eq!(intact.project_id, Some(proj.id));
        assert_eq!(intact.parent_task_id, None);
    }

    #[test]
    fn convert_project_to_action_group_enforces_max_32_depth_boundary() {
        let mut storage = Storage::open_in_memory().unwrap();

        // Build a project with a 31-level deep task chain: wrapping under a new action group lands
        // at depth 32 == MAX_HIERARCHY_DEPTH and MUST succeed.
        let proj_31 = storage
            .create_project(CreateProjectInput {
                title: "31 层项目".to_string(),
                ..Default::default()
            })
            .unwrap();
        let mut parent_id = None;
        for level in 1..=(MAX_HIERARCHY_DEPTH - 1) {
            let t = storage
                .create_task(CreateTaskInput {
                    title: format!("层级 {level}"),
                    project_id: Some(proj_31.id),
                    parent_task_id: parent_id,
                    ..Default::default()
                })
                .unwrap();
            parent_id = Some(t.id);
        }
        let ok_out = storage
            .convert_project_to_action_group(proj_31.id, None)
            .unwrap();
        assert_eq!(ok_out.migrated_task_count, MAX_HIERARCHY_DEPTH - 1);
        assert!(storage.get_project(proj_31.id).unwrap().is_none());

        // Build a project with a 32-level deep task chain: wrapping under a new action group would
        // reach depth 33 > MAX_HIERARCHY_DEPTH and MUST fail cleanly without mutating DB.
        let proj_32 = storage
            .create_project(CreateProjectInput {
                title: "32 层满深项目".to_string(),
                ..Default::default()
            })
            .unwrap();
        let mut parent_id = None;
        let mut first_task_id = None;
        for level in 1..=MAX_HIERARCHY_DEPTH {
            let t = storage
                .create_task(CreateTaskInput {
                    title: format!("深层 {level}"),
                    project_id: Some(proj_32.id),
                    parent_task_id: parent_id,
                    ..Default::default()
                })
                .unwrap();
            if first_task_id.is_none() {
                first_task_id = Some(t.id);
            }
            parent_id = Some(t.id);
        }

        let err = storage
            .convert_project_to_action_group(proj_32.id, None)
            .unwrap_err();
        assert!(matches!(err, CoreError::Validation(_)));
        // Project and top-level task remain completely untouched.
        assert!(storage.get_project(proj_32.id).unwrap().is_some());
        let top = storage.get_task(first_task_id.unwrap()).unwrap().unwrap();
        assert_eq!(top.project_id, Some(proj_32.id));
        assert_eq!(top.parent_task_id, None);
    }

    #[test]
    fn convert_project_to_action_group_undo_and_redo_lossless_round_trip() {
        let mut storage = Storage::open_in_memory().unwrap();
        let folder = storage
            .create_folder(CreateFolderInput {
                title: "产品目录".to_string(),
                ..Default::default()
            })
            .unwrap();
        let target_proj = storage
            .create_project(CreateProjectInput {
                title: "大版本计划".to_string(),
                folder_id: Some(folder.id),
                ..Default::default()
            })
            .unwrap();
        let src_proj = storage
            .create_project(CreateProjectInput {
                title: "支付重构".to_string(),
                note: Some("保留全部项目属性".to_string()),
                folder_id: Some(folder.id),
                project_type: ProjectType::Sequential,
                auto_complete: true,
                review_interval_days: Some(21),
                ..Default::default()
            })
            .unwrap();
        let tag = storage
            .create_tag(CreateTagInput {
                title: "后端".to_string(),
                ..Default::default()
            })
            .unwrap();
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "升级网关".to_string(),
                project_id: Some(src_proj.id),
                tag_ids: vec![tag.id],
                ..Default::default()
            })
            .unwrap();
        let t2 = storage
            .create_task(CreateTaskInput {
                title: "回归压测".to_string(),
                project_id: Some(src_proj.id),
                parent_task_id: Some(t1.id),
                ..Default::default()
            })
            .unwrap();

        let out = storage
            .convert_project_to_action_group(src_proj.id, Some(target_proj.id))
            .unwrap();
        let group_id = out.action_group_task.id;

        // First Undo -> exact original project + tasks restored, wrapper task soft-deleted.
        let undone_proj = storage
            .undo_convert_project_to_action_group(&out.undo_snapshot)
            .unwrap();
        assert_eq!(undone_proj.id, src_proj.id);
        assert_eq!(undone_proj.folder_id, Some(folder.id));
        assert_eq!(undone_proj.sort_key, src_proj.sort_key);
        assert_eq!(undone_proj.project_type, ProjectType::Sequential);
        assert!(undone_proj.auto_complete);
        assert_eq!(undone_proj.review_interval_days, Some(21));
        assert!(storage.get_task(group_id).unwrap().is_none());

        let t1_undone = storage.get_task(t1.id).unwrap().unwrap();
        let t2_undone = storage.get_task(t2.id).unwrap().unwrap();
        assert_eq!(t1_undone.project_id, Some(src_proj.id));
        assert_eq!(t1_undone.parent_task_id, None);
        assert_eq!(t1_undone.sort_key, t1.sort_key);
        assert_eq!(t2_undone.project_id, Some(src_proj.id));
        assert_eq!(t2_undone.parent_task_id, Some(t1.id));
        assert_eq!(
            storage
                .capture_task_snapshot(t1.id)
                .unwrap()
                .unwrap()
                .tag_ids,
            vec![tag.id]
        );

        // Redo -> exact wrapper task resurrected, tasks moved back, source project soft-deleted.
        let redone_group = storage
            .redo_convert_project_to_action_group(&out.undo_snapshot)
            .unwrap();
        assert_eq!(redone_group.id, group_id);
        assert_eq!(redone_group.project_id, Some(target_proj.id));
        assert!(storage.get_project(src_proj.id).unwrap().is_none());
        assert_eq!(
            storage.get_task(t1.id).unwrap().unwrap().parent_task_id,
            Some(group_id)
        );

        // Second Undo -> idempotency check.
        let undone_again = storage
            .undo_convert_project_to_action_group(&out.undo_snapshot)
            .unwrap();
        assert_eq!(undone_again.id, src_proj.id);
        assert!(storage.get_task(group_id).unwrap().is_none());
    }

    #[test]
    fn convert_empty_task_and_empty_project_round_trip() {
        let mut storage = Storage::open_in_memory().unwrap();
        let tag = storage
            .create_tag(CreateTagInput {
                title: "灵感".to_string(),
                ..Default::default()
            })
            .unwrap();
        let solo_task = storage
            .create_task(CreateTaskInput {
                title: "写一本技术书".to_string(),
                tag_ids: vec![tag.id],
                ..Default::default()
            })
            .unwrap();

        let to_proj = storage.convert_task_to_project(solo_task.id, None).unwrap();
        assert_eq!(to_proj.migrated_descendant_count, 0);
        assert_eq!(to_proj.source_tag_ids, vec![tag.id]);
        assert!(storage.get_task(solo_task.id).unwrap().is_none());

        storage
            .undo_convert_task_to_project(&to_proj.undo_snapshot)
            .unwrap();
        assert!(storage.get_task(solo_task.id).unwrap().is_some());
        assert_eq!(
            storage
                .capture_task_snapshot(solo_task.id)
                .unwrap()
                .unwrap()
                .tag_ids,
            vec![tag.id]
        );
        storage
            .redo_convert_task_to_project(&to_proj.undo_snapshot)
            .unwrap();
        assert!(storage.get_project(to_proj.project.id).unwrap().is_some());

        // Now demote that empty project back into an Inbox action group.
        let to_task = storage
            .convert_project_to_action_group(to_proj.project.id, None)
            .unwrap();
        assert_eq!(to_task.migrated_task_count, 0);
        assert!(storage.get_project(to_proj.project.id).unwrap().is_none());
        assert!(
            storage
                .get_task(to_task.action_group_task.id)
                .unwrap()
                .is_some()
        );

        storage
            .undo_convert_project_to_action_group(&to_task.undo_snapshot)
            .unwrap();
        assert!(storage.get_project(to_proj.project.id).unwrap().is_some());
        assert!(
            storage
                .get_task(to_task.action_group_task.id)
                .unwrap()
                .is_none()
        );
    }
}
