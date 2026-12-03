//! Task repository operations and zero-N+1 view queries (`tasks` table).

use std::collections::{HashMap, HashSet, VecDeque};
use std::str::FromStr;

use rusqlite::{Connection, OptionalExtension, Transaction, params_from_iter};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{
    EffectiveTaskAttributes, FloatingLocalDateTime, InheritableAttributes, OrderMode,
    ProjectStatus, Tag, Task, TaskItemView, TaskLifecycleStatus, UtcTimestamp,
    generate_n_sort_keys_between,
};
use crate::error::{CoreError, CoreResult};
use crate::storage::helpers::{
    SQL_IN_CHUNK_SIZE, SiblingEntry, advance_from_max, apply_reorder_plan,
    compute_active_subtree_height, compute_insert_sort_key, decode_tag, decode_task,
    ensure_hierarchy_depth_within_limit, extract_raw_task_row, measure_ancestor_chain_depth,
    normalize_optional_note, normalize_optional_trimmed, normalize_title, parse_bool_col,
    parse_opt_local_dt_col, parse_opt_uuid_col, parse_utc_col, parse_uuid_col,
    plan_sibling_reorder, query_active_entity_exists, sql_placeholders,
};
use crate::storage::tags::attach_or_restore_task_tag;
use crate::storage::{EntityId, InsertPosition, Storage};

/// Input payload for creating a new task (in Inbox when `project_id` is `None`).
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTaskInput {
    pub title: String,
    pub note: Option<String>,
    /// `None` places the task in Inbox (unless `parent_task_id` belongs to a project,
    /// in which case the parent's `project_id` is inherited).
    pub project_id: Option<Uuid>,
    pub parent_task_id: Option<Uuid>,
    pub order_mode: OrderMode,
    pub defer_at: Option<FloatingLocalDateTime>,
    pub due_at: Option<FloatingLocalDateTime>,
    pub flagged: bool,
    pub estimated_minutes: Option<u32>,
    pub repeat_rule: Option<String>,
    /// Optional initial tags attached atomically in the given order.
    pub tag_ids: Vec<Uuid>,
    /// Insert at the back (default) or front of the sibling list.
    pub position: InsertPosition,
}

/// Partial update payload for modifying an existing non-deleted task.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTaskInput {
    pub title: Option<String>,
    /// `None` = unchanged, `Some(None)` = clear note, `Some(Some(text))` = set note.
    pub note: Option<Option<String>>,
    /// `None` = unchanged, `Some(None)` = move to Inbox, `Some(Some(id))` = move to project `id`.
    /// When the task has subtasks, the entire non-deleted subtree migrates atomically.
    pub project_id: Option<Option<Uuid>>,
    /// `None` = unchanged, `Some(None)` = promote to top-level, `Some(Some(id))` = nest under task `id`.
    pub parent_task_id: Option<Option<Uuid>>,
    pub order_mode: Option<OrderMode>,
    /// `None` = unchanged, `Some(None)` = clear defer date, `Some(Some(dt))` = set defer date.
    pub defer_at: Option<Option<FloatingLocalDateTime>>,
    /// `None` = unchanged, `Some(None)` = clear due date, `Some(Some(dt))` = set due date.
    pub due_at: Option<Option<FloatingLocalDateTime>>,
    pub flagged: Option<bool>,
    /// `None` = unchanged, `Some(None)` = clear estimate, `Some(Some(mins))` = set estimate.
    pub estimated_minutes: Option<Option<u32>>,
    /// `None` = unchanged, `Some(None)` = clear repeat rule, `Some(Some(rule))` = set repeat rule.
    pub repeat_rule: Option<Option<String>>,
}

struct ProjectInheritInfo {
    title: String,
    status: ProjectStatus,
    defer_at: Option<FloatingLocalDateTime>,
    due_at: Option<FloatingLocalDateTime>,
    flagged: bool,
}

struct TaskInheritInfo {
    parent_task_id: Option<Uuid>,
    defer_at: Option<FloatingLocalDateTime>,
    due_at: Option<FloatingLocalDateTime>,
    flagged: bool,
    is_closed: bool,
}

const TASK_SELECT_COLUMNS: &str = "
    t.id, t.title, t.note, t.project_id, t.parent_task_id,
    t.order_mode, t.sort_key, t.defer_at, t.due_at, t.flagged,
    t.estimated_minutes, t.repeat_rule, t.completed_at, t.dropped_at,
    t.created_at, t.modified_at, t.deleted_at
";

impl Storage {
    /// Creates a new active task transactionally with UUID v4 primary key, auto-generated
    /// fractional `sort_key` (back or front), and optional initial tags.
    pub fn create_task(&mut self, input: CreateTaskInput) -> CoreResult<Task> {
        let title = normalize_title(&input.title, "task")?;
        let note = normalize_optional_note(input.note);
        let repeat_rule = normalize_optional_trimmed(input.repeat_rule);

        let tx = self.conn.transaction()?;

        // Validate parent task, hierarchy depth, & project consistency (subtasks always share parent's project).
        let resolved_project_id = if let Some(parent_id) = input.parent_task_id {
            let parent = load_active_task(&tx, parent_id)?
                .ok_or_else(|| CoreError::NotFound(format!("task '{parent_id}'")))?;
            let parent_depth = measure_ancestor_chain_depth("task", None, parent_id, |node_id| {
                fetch_active_task_parent(&tx, node_id)
            })?;
            ensure_hierarchy_depth_within_limit("task", parent_depth, 1)?;
            match (input.project_id, parent.project_id) {
                (None, parent_proj) => parent_proj,
                (Some(req_proj), Some(parent_proj)) if req_proj == parent_proj => Some(parent_proj),
                (Some(_), _) => {
                    return Err(CoreError::Validation(
                        "subtask must belong to the same project as its parent task".to_string(),
                    ));
                }
            }
        } else {
            input.project_id
        };

        if let Some(project_id) = resolved_project_id
            && !query_active_entity_exists(&tx, "projects", project_id)?
        {
            return Err(CoreError::NotFound(format!("project '{project_id}'")));
        }

        // Deduplicate & validate initial tags before writing.
        let mut unique_tags = Vec::with_capacity(input.tag_ids.len());
        let mut seen_tags = HashSet::with_capacity(input.tag_ids.len());
        for tag_id in input.tag_ids {
            if seen_tags.insert(tag_id) {
                if !query_active_entity_exists(&tx, "tags", tag_id)? {
                    return Err(CoreError::NotFound(format!("tag '{tag_id}'")));
                }
                unique_tags.push(tag_id);
            }
        }

        let siblings = load_task_siblings(&tx, resolved_project_id, input.parent_task_id)?;
        let sort_key = compute_insert_sort_key(&siblings, input.position)?;

        let id = Uuid::new_v4();
        let now = UtcTimestamp::now();
        let project_str = resolved_project_id.map(|pid| pid.to_string());
        let parent_str = input.parent_task_id.map(|pid| pid.to_string());
        let estimated_i64 = input.estimated_minutes.map(i64::from);

        tx.execute(
            "INSERT INTO tasks (
                id, title, note, project_id, parent_task_id,
                order_mode, sort_key, defer_at, due_at, flagged,
                estimated_minutes, repeat_rule, completed_at, dropped_at,
                created_at, modified_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10,
                ?11, ?12, NULL, NULL,
                ?13, ?14
             )",
            (
                id.to_string(),
                &title,
                note.as_deref(),
                project_str.as_deref(),
                parent_str.as_deref(),
                input.order_mode.as_str(),
                &sort_key,
                input.defer_at.as_ref().map(FloatingLocalDateTime::as_str),
                input.due_at.as_ref().map(FloatingLocalDateTime::as_str),
                i64::from(input.flagged),
                estimated_i64,
                repeat_rule.as_deref(),
                now.as_str(),
                now.as_str(),
            ),
        )?;

        if !unique_tags.is_empty() {
            let tag_sort_keys = generate_n_sort_keys_between(None, None, unique_tags.len())?;
            for (tag_id, tt_sort_key) in unique_tags.into_iter().zip(tag_sort_keys.iter()) {
                let _ = attach_or_restore_task_tag(&tx, id, tag_id, tt_sort_key)?;
            }
        }

        tx.commit()?;

        Ok(Task {
            id,
            title,
            note,
            project_id: resolved_project_id,
            parent_task_id: input.parent_task_id,
            order_mode: input.order_mode,
            sort_key,
            defer_at: input.defer_at,
            due_at: input.due_at,
            flagged: input.flagged,
            estimated_minutes: input.estimated_minutes,
            repeat_rule,
            completed_at: None,
            dropped_at: None,
            created_at: now.clone(),
            modified_at: now,
            deleted_at: None,
        })
    }

    /// Retrieves a non-soft-deleted raw task record by ID.
    pub fn get_task(&self, id: impl EntityId) -> CoreResult<Option<Task>> {
        let uuid = id.parse_uuid()?;
        load_active_task(&self.conn, uuid)
    }

    /// Updates a non-deleted task's fields transactionally.
    ///
    /// - Enforces parent-task cycle detection when `parent_task_id` changes.
    /// - Automatically migrates the entire non-deleted subtask subtree's `project_id`
    ///   (and advances every migrated row's `modified_at`) when the task's project changes.
    /// - Detaches `parent_task_id` to `None` if a child task is explicitly moved to a
    ///   different project than its former parent.
    pub fn update_task(&mut self, id: impl EntityId, input: UpdateTaskInput) -> CoreResult<Task> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_task(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("task '{uuid}'")))?;

        let new_title = match input.title {
            Some(raw) => normalize_title(&raw, "task")?,
            None => existing.title.clone(),
        };
        let new_note = match input.note {
            Some(opt) => normalize_optional_note(opt),
            None => existing.note.clone(),
        };
        let new_order_mode = input.order_mode.unwrap_or(existing.order_mode);
        let new_defer_at = input.defer_at.unwrap_or_else(|| existing.defer_at.clone());
        let new_due_at = input.due_at.unwrap_or_else(|| existing.due_at.clone());
        let new_flagged = input.flagged.unwrap_or(existing.flagged);
        let new_estimated_minutes = input
            .estimated_minutes
            .unwrap_or(existing.estimated_minutes);
        let new_repeat_rule = match input.repeat_rule {
            Some(opt) => normalize_optional_trimmed(opt),
            None => existing.repeat_rule.clone(),
        };

        // Resolve target (project_id, parent_task_id) with cycle & cross-project checks.
        let (new_project_id, new_parent_task_id) = match input.parent_task_id {
            Some(Some(req_parent_id)) => {
                if req_parent_id == uuid {
                    return Err(CoreError::Validation(
                        "task cannot be its own parent".to_string(),
                    ));
                }
                let parent = load_active_task(&tx, req_parent_id)?
                    .ok_or_else(|| CoreError::NotFound(format!("task '{req_parent_id}'")))?;
                if Some(req_parent_id) != existing.parent_task_id {
                    let parent_depth = measure_ancestor_chain_depth(
                        "task",
                        Some(uuid),
                        req_parent_id,
                        |node_id| fetch_active_task_parent(&tx, node_id),
                    )?;
                    let subtree_height =
                        compute_active_subtree_height(&tx, "tasks", "parent_task_id", uuid)?;
                    ensure_hierarchy_depth_within_limit("task", parent_depth, subtree_height)?;
                }

                if let Some(req_proj) = input.project_id
                    && req_proj != parent.project_id
                {
                    return Err(CoreError::Validation(
                        "subtask must belong to the same project as its parent task".to_string(),
                    ));
                }
                (parent.project_id, Some(req_parent_id))
            }
            Some(None) => {
                let target_proj = input.project_id.unwrap_or(existing.project_id);
                (target_proj, None)
            }
            None => match input.project_id {
                Some(req_proj) if req_proj != existing.project_id => {
                    // Moving a subtask directly to another project promotes it to top-level
                    // in that project so subtasks never span across different projects.
                    (req_proj, None)
                }
                _ => (existing.project_id, existing.parent_task_id),
            },
        };

        if new_project_id != existing.project_id
            && let Some(pid) = new_project_id
            && !query_active_entity_exists(&tx, "projects", pid)?
        {
            return Err(CoreError::NotFound(format!("project '{pid}'")));
        }

        let container_changed =
            new_project_id != existing.project_id || new_parent_task_id != existing.parent_task_id;
        let new_sort_key = if container_changed {
            let target_siblings = load_task_siblings(&tx, new_project_id, new_parent_task_id)?;
            compute_insert_sort_key(&target_siblings, InsertPosition::Back)?
        } else {
            existing.sort_key.clone()
        };

        // Gather non-deleted descendants whenever project_id changes so the entire subtree moves.
        let descendants = if new_project_id != existing.project_id {
            collect_active_descendant_tasks(&tx, uuid)?
        } else {
            Vec::new()
        };

        let commit_ts = advance_from_max(
            std::iter::once(existing.modified_at.clone())
                .chain(descendants.iter().map(|(_, m)| m.clone())),
        );

        let project_str = new_project_id.map(|pid| pid.to_string());
        let parent_str = new_parent_task_id.map(|pid| pid.to_string());
        let estimated_i64 = new_estimated_minutes.map(i64::from);

        tx.execute(
            "UPDATE tasks
             SET title = ?1,
                 note = ?2,
                 project_id = ?3,
                 parent_task_id = ?4,
                 order_mode = ?5,
                 sort_key = ?6,
                 defer_at = ?7,
                 due_at = ?8,
                 flagged = ?9,
                 estimated_minutes = ?10,
                 repeat_rule = ?11,
                 modified_at = ?12
             WHERE id = ?13",
            (
                &new_title,
                new_note.as_deref(),
                project_str.as_deref(),
                parent_str.as_deref(),
                new_order_mode.as_str(),
                &new_sort_key,
                new_defer_at.as_ref().map(FloatingLocalDateTime::as_str),
                new_due_at.as_ref().map(FloatingLocalDateTime::as_str),
                i64::from(new_flagged),
                estimated_i64,
                new_repeat_rule.as_deref(),
                commit_ts.as_str(),
                uuid.to_string(),
            ),
        )?;

        for (desc_id, _) in descendants {
            tx.execute(
                "UPDATE tasks SET project_id = ?1, modified_at = ?2 WHERE id = ?3",
                (
                    project_str.as_deref(),
                    commit_ts.as_str(),
                    desc_id.to_string(),
                ),
            )?;
        }

        tx.commit()?;

        Ok(Task {
            id: existing.id,
            title: new_title,
            note: new_note,
            project_id: new_project_id,
            parent_task_id: new_parent_task_id,
            order_mode: new_order_mode,
            sort_key: new_sort_key,
            defer_at: new_defer_at,
            due_at: new_due_at,
            flagged: new_flagged,
            estimated_minutes: new_estimated_minutes,
            repeat_rule: new_repeat_rule,
            completed_at: existing.completed_at,
            dropped_at: existing.dropped_at,
            created_at: existing.created_at,
            modified_at: commit_ts,
            deleted_at: None,
        })
    }

    /// Switches a task's lifecycle status (`Active | Completed | Dropped`), strictly
    /// maintaining mutual exclusivity between `completed_at` and `dropped_at` and
    /// monotonically advancing `modified_at`.
    pub fn set_task_status(
        &mut self,
        id: impl EntityId,
        status: TaskLifecycleStatus,
    ) -> CoreResult<Task> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_task(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("task '{uuid}'")))?;
        let next_ts = existing.modified_at.advance_monotonically();

        let (new_completed_at, new_dropped_at) = match status {
            TaskLifecycleStatus::Active => (None, None),
            TaskLifecycleStatus::Completed => (
                Some(
                    existing
                        .completed_at
                        .clone()
                        .unwrap_or_else(|| next_ts.clone()),
                ),
                None,
            ),
            TaskLifecycleStatus::Dropped => (
                None,
                Some(
                    existing
                        .dropped_at
                        .clone()
                        .unwrap_or_else(|| next_ts.clone()),
                ),
            ),
        };

        tx.execute(
            "UPDATE tasks
             SET completed_at = ?1, dropped_at = ?2, modified_at = ?3
             WHERE id = ?4",
            (
                new_completed_at.as_ref().map(UtcTimestamp::as_str),
                new_dropped_at.as_ref().map(UtcTimestamp::as_str),
                next_ts.as_str(),
                uuid.to_string(),
            ),
        )?;

        tx.commit()?;

        Ok(Task {
            completed_at: new_completed_at,
            dropped_at: new_dropped_at,
            modified_at: next_ts,
            ..existing
        })
    }

    /// Toggles a task's own `flagged` boolean and monotonically advances `modified_at`.
    pub fn toggle_task_flagged(&mut self, id: impl EntityId) -> CoreResult<Task> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_task(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("task '{uuid}'")))?;
        let new_flagged = !existing.flagged;
        let next_ts = existing.modified_at.advance_monotonically();

        tx.execute(
            "UPDATE tasks SET flagged = ?1, modified_at = ?2 WHERE id = ?3",
            (i64::from(new_flagged), next_ts.as_str(), uuid.to_string()),
        )?;

        tx.commit()?;

        Ok(Task {
            flagged: new_flagged,
            modified_at: next_ts,
            ..existing
        })
    }

    /// Reorders a non-deleted task among siblings sharing the same `(project_id, parent_task_id)`.
    pub fn reorder_task(
        &mut self,
        id: impl EntityId,
        prev_id: Option<Uuid>,
        next_id: Option<Uuid>,
    ) -> CoreResult<Task> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_task(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("task '{uuid}'")))?;

        let siblings = load_task_siblings(&tx, existing.project_id, existing.parent_task_id)?;
        let plan = plan_sibling_reorder(&siblings, uuid, prev_id, next_id)?;
        apply_reorder_plan(&tx, "tasks", &siblings, uuid, plan)?;

        let updated = load_active_task(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("task '{uuid}'")))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Soft-deletes a task transactionally, cascading soft-deletion to all non-deleted
    /// descendant subtasks and all active `task_tags` attached to the task or its subtree,
    /// advancing `modified_at` strictly above all affected rows.
    pub fn soft_delete_task(&mut self, id: impl EntityId) -> CoreResult<Task> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_task(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("task '{uuid}'")))?;

        let descendants = collect_active_descendant_tasks(&tx, uuid)?;
        let mut subtree_ids: Vec<Uuid> = Vec::with_capacity(1 + descendants.len());
        subtree_ids.push(uuid);
        subtree_ids.extend(descendants.iter().map(|(did, _)| *did));

        // Gather all active task_tags attached to any task in the subtree.
        let mut active_links: Vec<(Uuid, UtcTimestamp)> = Vec::new();
        for chunk in subtree_ids.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len(), 1);
            let sql = format!(
                "SELECT id, modified_at
                 FROM task_tags
                 WHERE deleted_at IS NULL AND task_id IN ({placeholders})"
            );
            let mut stmt = tx.prepare(&sql)?;
            let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
            let raw: Vec<(String, String)> = stmt
                .query_map(params_from_iter(params.iter()), |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?;
            for (lid, lmod) in raw {
                active_links.push((
                    parse_uuid_col(lid, "task_tags.id")?,
                    parse_utc_col(lmod, "task_tags.modified_at")?,
                ));
            }
        }

        let commit_ts = advance_from_max(
            std::iter::once(existing.modified_at.clone())
                .chain(descendants.iter().map(|(_, m)| m.clone()))
                .chain(active_links.iter().map(|(_, m)| m.clone())),
        );

        for (link_id, _) in active_links {
            tx.execute(
                "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
                (commit_ts.as_str(), link_id.to_string()),
            )?;
        }

        for task_id in subtree_ids {
            tx.execute(
                "UPDATE tasks SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
                (commit_ts.as_str(), task_id.to_string()),
            )?;
        }

        tx.commit()?;

        Ok(Task {
            deleted_at: Some(commit_ts.clone()),
            modified_at: commit_ts,
            ..existing
        })
    }

    // -----------------------------------------------------------------------
    // Zero-N+1 rich view queries
    // -----------------------------------------------------------------------

    /// Lists Inbox tasks (`project_id IS NULL`) as hydrated [`TaskItemView`] items.
    pub fn list_inbox_tasks(&self, include_closed: bool) -> CoreResult<Vec<TaskItemView>> {
        let sql = format!(
            "SELECT {TASK_SELECT_COLUMNS}
             FROM tasks t
             WHERE t.deleted_at IS NULL
               AND t.project_id IS NULL
               AND (?1 = 1 OR (t.completed_at IS NULL AND t.dropped_at IS NULL))
             ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
        );
        let tasks = query_tasks_with_flag(&self.conn, &sql, include_closed)?;
        hydrate_task_views(&self.conn, tasks)
    }

    /// Lists tasks belonging to a specific non-deleted project as hydrated [`TaskItemView`] items.
    pub fn list_project_tasks(
        &self,
        project_id: impl EntityId,
        include_closed: bool,
    ) -> CoreResult<Vec<TaskItemView>> {
        let project_uuid = project_id.parse_uuid()?;
        let sql = format!(
            "SELECT {TASK_SELECT_COLUMNS}
             FROM tasks t
             JOIN projects p
               ON p.id = t.project_id
              AND p.deleted_at IS NULL
             WHERE t.deleted_at IS NULL
               AND t.project_id = ?1
               AND (?2 = 1 OR (t.completed_at IS NULL AND t.dropped_at IS NULL))
             ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let raw_rows = stmt
            .query_map(
                (project_uuid.to_string(), i64::from(include_closed)),
                extract_raw_task_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let tasks = raw_rows
            .into_iter()
            .map(decode_task)
            .collect::<CoreResult<Vec<_>>>()?;
        hydrate_task_views(&self.conn, tasks)
    }

    /// Lists tasks carrying a specific non-deleted tag as hydrated [`TaskItemView`] items.
    pub fn list_tag_tasks(
        &self,
        tag_id: impl EntityId,
        include_closed: bool,
    ) -> CoreResult<Vec<TaskItemView>> {
        let tag_uuid = tag_id.parse_uuid()?;
        let sql = format!(
            "SELECT {TASK_SELECT_COLUMNS}
             FROM tasks t
             JOIN task_tags tt
               ON tt.task_id = t.id
              AND tt.tag_id = ?1
              AND tt.deleted_at IS NULL
             JOIN tags tg
               ON tg.id = tt.tag_id
              AND tg.deleted_at IS NULL
             WHERE t.deleted_at IS NULL
               AND (?2 = 1 OR (t.completed_at IS NULL AND t.dropped_at IS NULL))
             ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let raw_rows = stmt
            .query_map(
                (tag_uuid.to_string(), i64::from(include_closed)),
                extract_raw_task_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let tasks = raw_rows
            .into_iter()
            .map(decode_task)
            .collect::<CoreResult<Vec<_>>>()?;
        hydrate_task_views(&self.conn, tasks)
    }

    /// Lists tasks whose `effective.effective_flagged` is `true` — i.e. logical OR across the
    /// task itself, any non-deleted ancestor task, and the non-deleted owning project
    /// (requirements spec line 113).
    ///
    /// - When `include_closed` is `false`, excludes completed/dropped tasks, tasks with
    ///   completed/dropped ancestor tasks, and tasks belonging to `completed` / `dropped`
    ///   projects (matching [`Storage::get_workspace_counts`]).
    /// - When `include_closed` is `true`, returns every non-deleted task whose
    ///   `effective.effective_flagged` is `true`, including tasks inheriting a flag from a
    ///   completed or dropped project or ancestor task.
    pub fn list_flagged_tasks(&self, include_closed: bool) -> CoreResult<Vec<TaskItemView>> {
        let sql = format!(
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
             SELECT {TASK_SELECT_COLUMNS}
             FROM tasks t
             LEFT JOIN projects p
               ON t.project_id = p.id
              AND p.deleted_at IS NULL
             WHERE t.deleted_at IS NULL
               AND (
                   ?1 = 1
                   OR (
                       t.completed_at IS NULL
                       AND t.dropped_at IS NULL
                       AND (p.id IS NULL OR p.status IN ('active', 'on_hold'))
                       AND t.id NOT IN (SELECT id FROM closed_subtrees)
                   )
               )
               AND (
                   t.flagged = 1
                   OR (p.id IS NOT NULL AND p.flagged = 1)
                   OR t.id IN (SELECT id FROM flagged_subtrees)
               )
             ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
        );
        let tasks = query_tasks_with_flag(&self.conn, &sql, include_closed)?;
        hydrate_task_views(&self.conn, tasks)
    }

    /// Performs Unicode/CJK-friendly case-insensitive substring search across task titles and notes.
    ///
    /// Returns an empty list when `query` is empty or whitespace-only.
    pub fn search_tasks(&self, query: &str, include_closed: bool) -> CoreResult<Vec<TaskItemView>> {
        let needle = query.trim().to_lowercase();
        if needle.is_empty() {
            return Ok(Vec::new());
        }

        let sql = format!(
            "SELECT {TASK_SELECT_COLUMNS}
             FROM tasks t
             WHERE t.deleted_at IS NULL
               AND (?1 = 1 OR (t.completed_at IS NULL AND t.dropped_at IS NULL))
             ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
        );
        let candidates = query_tasks_with_flag(&self.conn, &sql, include_closed)?;
        let matched: Vec<Task> = candidates
            .into_iter()
            .filter(|task| {
                task.title.to_lowercase().contains(&needle)
                    || task
                        .note
                        .as_deref()
                        .is_some_and(|n| n.to_lowercase().contains(&needle))
            })
            .collect();

        hydrate_task_views(&self.conn, matched)
    }

    /// Retrieves a single hydrated [`TaskItemView`] for a non-deleted task, or `None` if absent.
    pub fn get_task_detail(&self, task_id: impl EntityId) -> CoreResult<Option<TaskItemView>> {
        let uuid = task_id.parse_uuid()?;
        let Some(task) = load_active_task(&self.conn, uuid)? else {
            return Ok(None);
        };
        let mut views = hydrate_task_views(&self.conn, vec![task])?;
        Ok(views.pop())
    }
}

// ---------------------------------------------------------------------------
// Internal helpers & zero-N+1 batch hydration
// ---------------------------------------------------------------------------

fn load_active_task(conn: &Connection, id: Uuid) -> CoreResult<Option<Task>> {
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

fn fetch_active_task_parent(conn: &Connection, node_id: Uuid) -> CoreResult<Option<Uuid>> {
    let parent_raw: Option<Option<String>> = conn
        .query_row(
            "SELECT parent_task_id FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
            [node_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    match parent_raw {
        Some(opt) => parse_opt_uuid_col(opt, "tasks.parent_task_id"),
        None => Ok(None),
    }
}

fn query_tasks_with_flag(
    conn: &Connection,
    sql: &str,
    include_closed: bool,
) -> CoreResult<Vec<Task>> {
    let mut stmt = conn.prepare(sql)?;
    let raw_rows = stmt
        .query_map([i64::from(include_closed)], extract_raw_task_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    raw_rows.into_iter().map(decode_task).collect()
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

/// Unbounded cycle-safe BFS traversal collecting all non-deleted descendant tasks of `root_id`
/// (excluding `root_id`).
fn collect_active_descendant_tasks(
    tx: &Transaction<'_>,
    root_id: Uuid,
) -> CoreResult<Vec<(Uuid, UtcTimestamp)>> {
    let mut visited: HashSet<Uuid> = HashSet::from([root_id]);
    let mut frontier: Vec<Uuid> = vec![root_id];
    let mut descendants: Vec<(Uuid, UtcTimestamp)> = Vec::new();

    while !frontier.is_empty() {
        let mut next_frontier = Vec::new();
        for chunk in frontier.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len(), 1);
            let sql = format!(
                "SELECT id, modified_at
                 FROM tasks
                 WHERE deleted_at IS NULL AND parent_task_id IN ({placeholders})"
            );
            let mut stmt = tx.prepare(&sql)?;
            let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
            let raw: Vec<(String, String)> = stmt
                .query_map(params_from_iter(params.iter()), |row| {
                    Ok((row.get(0)?, row.get(1)?))
                })?
                .collect::<rusqlite::Result<_>>()?;

            for (cid, cmod) in raw {
                let child_uuid = parse_uuid_col(cid, "tasks.id")?;
                if visited.insert(child_uuid) {
                    let child_mod = parse_utc_col(cmod, "tasks.modified_at")?;
                    descendants.push((child_uuid, child_mod));
                    next_frontier.push(child_uuid);
                }
            }
        }
        frontier = next_frontier;
    }

    Ok(descendants)
}

/// Batch-hydrates a list of tasks into [`TaskItemView`] items using zero per-task N+1 queries.
fn hydrate_task_views(conn: &Connection, tasks: Vec<Task>) -> CoreResult<Vec<TaskItemView>> {
    if tasks.is_empty() {
        return Ok(Vec::new());
    }

    let task_ids: Vec<Uuid> = tasks.iter().map(|t| t.id).collect();
    let mut tags_by_task = load_batch_tags_for_tasks(conn, &task_ids)?;

    let project_ids: Vec<Uuid> = tasks
        .iter()
        .filter_map(|t| t.project_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let projects_by_id = load_batch_project_inherit_info(conn, &project_ids)?;

    // Build initial task inheritance map from already-loaded tasks, then batch-fetch
    // any missing ancestor tasks level-by-level (unbounded, cycle-safe via `queued_parents`).
    let mut task_inherit_map: HashMap<Uuid, TaskInheritInfo> = HashMap::with_capacity(tasks.len());
    let mut missing_parents: VecDeque<Uuid> = VecDeque::new();
    let mut queued_parents: HashSet<Uuid> = HashSet::new();

    for task in &tasks {
        task_inherit_map.insert(
            task.id,
            TaskInheritInfo {
                parent_task_id: task.parent_task_id,
                defer_at: task.defer_at.clone(),
                due_at: task.due_at.clone(),
                flagged: task.flagged,
                is_closed: task.lifecycle_status().is_closed(),
            },
        );
    }
    for task in &tasks {
        if let Some(pid) = task.parent_task_id
            && !task_inherit_map.contains_key(&pid)
            && queued_parents.insert(pid)
        {
            missing_parents.push_back(pid);
        }
    }

    while !missing_parents.is_empty() {
        let frontier: Vec<Uuid> = missing_parents.drain(..).collect();
        let fetched = load_batch_task_inherit_info(conn, &frontier)?;
        for (aid, info) in fetched {
            if let Some(next_pid) = info.parent_task_id
                && !task_inherit_map.contains_key(&next_pid)
                && queued_parents.insert(next_pid)
            {
                missing_parents.push_back(next_pid);
            }
            task_inherit_map.insert(aid, info);
        }
    }

    let due_soon_days = crate::storage::load_due_soon_days(conn)?;

    let mut views = Vec::with_capacity(tasks.len());
    for task in tasks {
        let project_info = task.project_id.and_then(|pid| projects_by_id.get(&pid));
        let project_title = project_info.map(|p| p.title.clone());
        let project_status = project_info.map(|p| p.status);

        // Per requirements spec line 113, effective_flagged is logical OR across task,
        // non-deleted ancestor tasks, and non-deleted owning project (even when closed).
        let project_attrs = project_info.map(|proj| InheritableAttributes {
            defer_at: proj.defer_at.as_ref(),
            due_at: proj.due_at.as_ref(),
            flagged: proj.flagged,
        });

        // Walk ancestor task chain with cycle guard.
        let mut ancestor_tasks: Vec<InheritableAttributes<'_>> = Vec::new();
        let mut visited_ancestors: HashSet<Uuid> = HashSet::from([task.id]);
        let mut has_closed_ancestor = false;
        let mut cursor = task.parent_task_id;
        while let Some(anc_id) = cursor {
            if !visited_ancestors.insert(anc_id) {
                break;
            }
            if let Some(anc) = task_inherit_map.get(&anc_id) {
                if anc.is_closed {
                    has_closed_ancestor = true;
                }
                ancestor_tasks.push(InheritableAttributes {
                    defer_at: anc.defer_at.as_ref(),
                    due_at: anc.due_at.as_ref(),
                    flagged: anc.flagged,
                });
                cursor = anc.parent_task_id;
            } else {
                break;
            }
        }

        let effective = EffectiveTaskAttributes::resolve_with_sources(
            InheritableAttributes {
                defer_at: task.defer_at.as_ref(),
                due_at: task.due_at.as_ref(),
                flagged: task.flagged,
            },
            project_attrs,
            ancestor_tasks,
        );
        let tags = tags_by_task.remove(&task.id).unwrap_or_default();

        views.push(TaskItemView {
            task,
            project_title,
            project_status,
            has_closed_ancestor,
            tags,
            effective,
            due_soon_days,
        });
    }

    Ok(views)
}

fn load_batch_tags_for_tasks(
    conn: &Connection,
    task_ids: &[Uuid],
) -> CoreResult<HashMap<Uuid, Vec<Tag>>> {
    let mut map: HashMap<Uuid, Vec<Tag>> = HashMap::new();
    for chunk in task_ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len(), 1);
        let sql = format!(
            "SELECT
                tt.task_id,
                tg.id, tg.title, tg.sort_key, tg.parent_tag_id, tg.status,
                tg.created_at, tg.modified_at, tg.deleted_at
             FROM task_tags tt
             JOIN tags tg
               ON tg.id = tt.tag_id
              AND tg.deleted_at IS NULL
             WHERE tt.deleted_at IS NULL
               AND tt.task_id IN ({placeholders})
             ORDER BY tt.sort_key ASC, tt.created_at ASC, tt.id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
        let raw_rows = stmt
            .query_map(params_from_iter(params.iter()), |row| {
                let task_id_str: String = row.get(0)?;
                let raw_tag = (
                    row.get::<_, String>(1)?,
                    row.get::<_, String>(2)?,
                    row.get::<_, String>(3)?,
                    row.get::<_, Option<String>>(4)?,
                    row.get::<_, String>(5)?,
                    row.get::<_, String>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, Option<String>>(8)?,
                );
                Ok((task_id_str, raw_tag))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        for (task_id_str, raw_tag) in raw_rows {
            let tid = parse_uuid_col(task_id_str, "task_tags.task_id")?;
            let tag = decode_tag(raw_tag)?;
            map.entry(tid).or_default().push(tag);
        }
    }
    Ok(map)
}

type RawProjectInheritRow = (String, String, String, Option<String>, Option<String>, i64);
type RawTaskInheritRow = (
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    i64,
);

fn load_batch_project_inherit_info(
    conn: &Connection,
    project_ids: &[Uuid],
) -> CoreResult<HashMap<Uuid, ProjectInheritInfo>> {
    let mut map: HashMap<Uuid, ProjectInheritInfo> = HashMap::new();
    for chunk in project_ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len(), 1);
        let sql = format!(
            "SELECT id, title, status, defer_at, due_at, flagged
             FROM projects
             WHERE deleted_at IS NULL AND id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
        let raw_rows: Vec<RawProjectInheritRow> = stmt
            .query_map(params_from_iter(params.iter()), |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;

        for (id_str, title, status_raw, defer_raw, due_raw, flagged_i64) in raw_rows {
            let pid = parse_uuid_col(id_str, "projects.id")?;
            let status = ProjectStatus::from_str(&status_raw)
                .map_err(|err| CoreError::Storage(err.to_string()))?;
            map.insert(
                pid,
                ProjectInheritInfo {
                    title,
                    status,
                    defer_at: parse_opt_local_dt_col(defer_raw, "projects.defer_at")?,
                    due_at: parse_opt_local_dt_col(due_raw, "projects.due_at")?,
                    flagged: parse_bool_col(flagged_i64, "projects.flagged")?,
                },
            );
        }
    }
    Ok(map)
}

fn load_batch_task_inherit_info(
    conn: &Connection,
    task_ids: &[Uuid],
) -> CoreResult<HashMap<Uuid, TaskInheritInfo>> {
    let mut map: HashMap<Uuid, TaskInheritInfo> = HashMap::new();
    for chunk in task_ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len(), 1);
        let sql = format!(
            "SELECT id, parent_task_id, defer_at, due_at, flagged,
                    CASE WHEN completed_at IS NOT NULL OR dropped_at IS NOT NULL THEN 1 ELSE 0 END
             FROM tasks
             WHERE deleted_at IS NULL AND id IN ({placeholders})"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
        let raw_rows: Vec<RawTaskInheritRow> = stmt
            .query_map(params_from_iter(params.iter()), |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;

        for (id_str, parent_raw, defer_raw, due_raw, flagged_i64, is_closed_i64) in raw_rows {
            let tid = parse_uuid_col(id_str, "tasks.id")?;
            map.insert(
                tid,
                TaskInheritInfo {
                    parent_task_id: parse_opt_uuid_col(parent_raw, "tasks.parent_task_id")?,
                    defer_at: parse_opt_local_dt_col(defer_raw, "tasks.defer_at")?,
                    due_at: parse_opt_local_dt_col(due_raw, "tasks.due_at")?,
                    flagged: parse_bool_col(flagged_i64, "tasks.flagged")?,
                    is_closed: parse_bool_col(is_closed_i64, "tasks.is_closed")?,
                },
            );
        }
    }
    Ok(map)
}
