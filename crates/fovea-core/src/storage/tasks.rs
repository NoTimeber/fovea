//! Task repository operations, repeat-rule spawning, auto-completion (`F-24`),
//! and zero-N+1 orthogonal-state view queries (`tasks` table).

use std::collections::{HashMap, HashSet};
use std::str::FromStr;

use chrono::{Local, NaiveDateTime};
use rusqlite::{Connection, OptionalExtension, Transaction, params, params_from_iter};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{
    FloatingLocalDateTime, OrderMode, Project, ProjectEvalContext, ProjectStatus, ProjectType,
    RepeatRule, Tag, TagStatus, Task, TaskDetail, TaskEvalInput, TaskItemView, TaskLifecycleStatus,
    TaskStatusChangeResult, TaskViewFilter, UtcTimestamp, evaluate_container_tasks,
    generate_n_sort_keys_between, sort_key_between,
};
use crate::error::{CoreError, CoreResult};
use crate::storage::helpers::{
    SQL_IN_CHUNK_SIZE, SiblingEntry, advance_from_max, apply_reorder_plan,
    compute_active_subtree_height, compute_insert_sort_key, decode_tag, decode_task,
    ensure_hierarchy_depth_within_limit, extract_raw_task_row, measure_ancestor_chain_depth,
    normalize_optional_note, normalize_title, parse_bool_col, parse_opt_local_dt_col,
    parse_opt_uuid_col, parse_utc_col, parse_uuid_col, plan_sibling_reorder,
    query_active_entity_exists, sql_placeholders,
};
use crate::storage::notifications::clear_task_notification_state;
use crate::storage::projects::load_active_project;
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
    /// Optional planned schedule timestamp (`OPT-17`).
    #[serde(default)]
    pub planned_at: Option<FloatingLocalDateTime>,
    pub due_at: Option<FloatingLocalDateTime>,
    pub flagged: bool,
    pub estimated_minutes: Option<u32>,
    pub repeat_rule: Option<RepeatRule>,
    /// Optional per-task custom reminder offset configuration JSON (`OPT-28`).
    #[serde(default)]
    pub notification_offsets_json: Option<String>,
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
    /// `None` = unchanged, `Some(None)` = clear planned date, `Some(Some(dt))` = set planned date.
    #[serde(default)]
    pub planned_at: Option<Option<FloatingLocalDateTime>>,
    /// `None` = unchanged, `Some(None)` = clear due date, `Some(Some(dt))` = set due date.
    pub due_at: Option<Option<FloatingLocalDateTime>>,
    pub flagged: Option<bool>,
    /// `None` = unchanged, `Some(None)` = clear estimate, `Some(Some(mins))` = set estimate.
    pub estimated_minutes: Option<Option<u32>>,
    /// `None` = unchanged, `Some(None)` = clear repeat rule, `Some(Some(rule))` = set repeat rule.
    pub repeat_rule: Option<Option<RepeatRule>>,
    /// `None` = unchanged, `Some(None)` = clear custom reminder offsets, `Some(Some(json))` = set.
    #[serde(default)]
    pub notification_offsets_json: Option<Option<String>>,
}

struct ProjectInheritInfo {
    title: String,
    project_type: ProjectType,
    status: ProjectStatus,
    defer_at: Option<FloatingLocalDateTime>,
    planned_at: Option<FloatingLocalDateTime>,
    due_at: Option<FloatingLocalDateTime>,
    flagged: bool,
}

pub(crate) const TASK_SELECT_COLUMNS: &str = "
    t.id, t.title, t.note, t.project_id, t.parent_task_id,
    t.order_mode, t.sort_key, t.defer_at, t.planned_at, t.due_at, t.flagged,
    t.estimated_minutes, t.repeat_rule, t.notification_offsets_json,
    t.completed_at, t.dropped_at, t.created_at, t.modified_at, t.deleted_at
";

impl Storage {
    /// Creates a new active task transactionally with UUID v4 primary key, auto-generated
    /// fractional `sort_key` (back or front), and optional initial tags.
    pub fn create_task(&mut self, input: CreateTaskInput) -> CoreResult<Task> {
        let title = normalize_title(&input.title, "task")?;
        let note = normalize_optional_note(input.note);
        let notification_offsets_json = input
            .notification_offsets_json
            .filter(|s| !s.trim().is_empty());
        let repeat_rule = input.repeat_rule.map(|r| r.normalized()).transpose()?;
        let repeat_rule_json = repeat_rule
            .as_ref()
            .map(RepeatRule::to_json_string)
            .transpose()?;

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
                order_mode, sort_key, defer_at, planned_at, due_at, flagged,
                estimated_minutes, repeat_rule, notification_offsets_json,
                completed_at, dropped_at, created_at, modified_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10, ?11,
                ?12, ?13, ?14,
                NULL, NULL, ?15, ?16
             )",
            params![
                id.to_string(),
                &title,
                note.as_deref(),
                project_str.as_deref(),
                parent_str.as_deref(),
                input.order_mode.as_str(),
                &sort_key,
                input.defer_at.as_ref().map(FloatingLocalDateTime::as_str),
                input.planned_at.as_ref().map(FloatingLocalDateTime::as_str),
                input.due_at.as_ref().map(FloatingLocalDateTime::as_str),
                i64::from(input.flagged),
                estimated_i64,
                repeat_rule_json.as_deref(),
                notification_offsets_json.as_deref(),
                now.as_str(),
                now.as_str(),
            ],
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
            planned_at: input.planned_at,
            due_at: input.due_at,
            flagged: input.flagged,
            estimated_minutes: input.estimated_minutes,
            repeat_rule,
            notification_offsets_json,
            completed_at: None,
            dropped_at: None,
            created_at: now.clone(),
            modified_at: now,
            deleted_at: None,
        })
    }

    /// Creates a new top-level active task inside `project_id` positioned immediately before the
    /// project's first active (non-completed, non-dropped) top-level task, and returns its
    /// hydrated [`TaskItemView`] evaluated at `now_local`.
    ///
    /// This guarantees that adding an inline next action to a `Sequential` project (even when its
    /// existing first task is deferred to the future) or a `Parallel` / `SingleActions` project
    /// places the new task first so it immediately becomes an executable `Available` Next Action
    /// (`is_next_action == true`) unless the project itself is deferred, on hold, or closed.
    pub fn create_project_next_action_at(
        &mut self,
        project_id: impl EntityId,
        title: &str,
        now_local: NaiveDateTime,
    ) -> CoreResult<TaskItemView> {
        let project_uuid = project_id.parse_uuid()?;
        let normalized_title = normalize_title(title, "task")?;
        let tx = self.conn.transaction()?;

        if load_active_project(&tx, project_uuid)?.is_none() {
            return Err(CoreError::NotFound(format!("project '{project_uuid}'")));
        }

        let top_siblings = load_top_level_project_siblings_with_status(&tx, project_uuid)?;
        let (sort_key, rebalanced_siblings) = plan_insert_before_first_active(&top_siblings)?;

        let id = Uuid::new_v4();
        let now = UtcTimestamp::now();
        let project_str = project_uuid.to_string();

        if let Some(pairs) = rebalanced_siblings {
            let rebalance_ts = advance_from_max(
                top_siblings
                    .iter()
                    .map(|s| s.entry.modified_at.clone())
                    .chain(std::iter::once(now.clone())),
            );
            for (sid, skey) in pairs {
                tx.execute(
                    "UPDATE tasks SET sort_key = ?1, modified_at = ?2 WHERE id = ?3",
                    (skey, rebalance_ts.as_str(), sid.to_string()),
                )?;
            }
        }

        tx.execute(
            "INSERT INTO tasks (
                id, title, note, project_id, parent_task_id,
                order_mode, sort_key, defer_at, due_at, flagged,
                estimated_minutes, repeat_rule, completed_at, dropped_at,
                created_at, modified_at
             ) VALUES (
                ?1, ?2, NULL, ?3, NULL,
                'parallel', ?4, NULL, NULL, 0,
                NULL, NULL, NULL, NULL,
                ?5, ?6
             )",
            (
                id.to_string(),
                &normalized_title,
                &project_str,
                &sort_key,
                now.as_str(),
                now.as_str(),
            ),
        )?;

        let created = Task {
            id,
            title: normalized_title,
            note: None,
            project_id: Some(project_uuid),
            parent_task_id: None,
            order_mode: OrderMode::Parallel,
            sort_key,
            defer_at: None,
            planned_at: None,
            due_at: None,
            flagged: false,
            estimated_minutes: None,
            repeat_rule: None,
            notification_offsets_json: None,
            completed_at: None,
            dropped_at: None,
            created_at: now.clone(),
            modified_at: now,
            deleted_at: None,
        };

        let view = hydrate_task_views_at(&tx, vec![created], now_local)?
            .pop()
            .ok_or_else(|| {
                CoreError::Storage(format!("failed to hydrate newly created task '{id}'"))
            })?;

        tx.commit()?;
        Ok(view)
    }

    /// Convenience wrapper over [`Storage::create_project_next_action_at`] using the current
    /// local wall clock.
    pub fn create_project_next_action(
        &mut self,
        project_id: impl EntityId,
        title: &str,
    ) -> CoreResult<TaskItemView> {
        self.create_project_next_action_at(project_id, title, Local::now().naive_local())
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
        let new_planned_at = input
            .planned_at
            .unwrap_or_else(|| existing.planned_at.clone());
        let new_due_at = input.due_at.unwrap_or_else(|| existing.due_at.clone());
        let new_flagged = input.flagged.unwrap_or(existing.flagged);
        let new_estimated_minutes = input
            .estimated_minutes
            .unwrap_or(existing.estimated_minutes);
        let new_repeat_rule = match input.repeat_rule {
            Some(Some(rule)) => Some(rule.normalized()?),
            Some(None) => None,
            None => existing.repeat_rule.clone(),
        };
        let new_repeat_rule_json = new_repeat_rule
            .as_ref()
            .map(RepeatRule::to_json_string)
            .transpose()?;
        let new_notification_offsets_json = match input.notification_offsets_json {
            Some(opt) => opt.filter(|s| !s.trim().is_empty()),
            None => existing.notification_offsets_json.clone(),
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
                 planned_at = ?8,
                 due_at = ?9,
                 flagged = ?10,
                 estimated_minutes = ?11,
                 repeat_rule = ?12,
                 notification_offsets_json = ?13,
                 modified_at = ?14
             WHERE id = ?15",
            params![
                &new_title,
                new_note.as_deref(),
                project_str.as_deref(),
                parent_str.as_deref(),
                new_order_mode.as_str(),
                &new_sort_key,
                new_defer_at.as_ref().map(FloatingLocalDateTime::as_str),
                new_planned_at.as_ref().map(FloatingLocalDateTime::as_str),
                new_due_at.as_ref().map(FloatingLocalDateTime::as_str),
                i64::from(new_flagged),
                estimated_i64,
                new_repeat_rule_json.as_deref(),
                new_notification_offsets_json.as_deref(),
                commit_ts.as_str(),
                uuid.to_string(),
            ],
        )?;

        for (desc_id, _) in &descendants {
            tx.execute(
                "UPDATE tasks SET project_id = ?1, modified_at = ?2 WHERE id = ?3",
                (
                    project_str.as_deref(),
                    commit_ts.as_str(),
                    desc_id.to_string(),
                ),
            )?;
        }

        // Clear stale notification fingerprints/snoozes whenever schedule timestamps,
        // per-task reminder offsets, or container hierarchy changes (which can change
        // effective_defer_at / effective_planned_at / effective_due_at for this task or its descendants).
        let schedule_or_container_changed = new_due_at != existing.due_at
            || new_defer_at != existing.defer_at
            || new_planned_at != existing.planned_at
            || new_project_id != existing.project_id
            || new_parent_task_id != existing.parent_task_id;
        if schedule_or_container_changed
            || new_notification_offsets_json != existing.notification_offsets_json
        {
            let mut affected_ids = vec![uuid];
            if new_due_at != existing.due_at
                || new_defer_at != existing.defer_at
                || new_planned_at != existing.planned_at
                || new_project_id != existing.project_id
            {
                if !descendants.is_empty() {
                    affected_ids.extend(descendants.iter().map(|(did, _)| *did));
                } else {
                    let sub_desc = collect_active_descendant_tasks(&tx, uuid)?;
                    affected_ids.extend(sub_desc.into_iter().map(|(did, _)| did));
                }
            }
            clear_task_notification_state(&tx, &affected_ids)?;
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
            planned_at: new_planned_at,
            due_at: new_due_at,
            flagged: new_flagged,
            estimated_minutes: new_estimated_minutes,
            repeat_rule: new_repeat_rule,
            notification_offsets_json: new_notification_offsets_json,
            completed_at: existing.completed_at,
            dropped_at: existing.dropped_at,
            created_at: existing.created_at,
            modified_at: commit_ts,
            deleted_at: None,
        })
    }

    /// Switches a task's lifecycle status (`Active | Completed | Dropped`) at an explicit
    /// `now_local` clock, strictly maintaining mutual exclusivity between `completed_at` and
    /// `dropped_at`, monotonically advancing `modified_at`, atomically spawning the next
    /// occurrence for repeating tasks when transitioning from `Active` -> `Completed` (`F-42`/`F-43`),
    /// and automatically completing eligible `auto_complete` projects (`F-24`).
    pub fn set_task_status_at(
        &mut self,
        id: impl EntityId,
        status: TaskLifecycleStatus,
        now_local: NaiveDateTime,
    ) -> CoreResult<TaskStatusChangeResult> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_task(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("task '{uuid}'")))?;
        let existing_spawned_next_id = load_spawned_next_task_id(&tx, uuid)?;
        let was_open = !existing.lifecycle_status().is_closed();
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

        if status.is_closed() {
            let desc = collect_active_descendant_tasks(&tx, uuid)?;
            let mut affected = Vec::with_capacity(1 + desc.len());
            affected.push(uuid);
            affected.extend(desc.into_iter().map(|(did, _)| did));
            clear_task_notification_state(&tx, &affected)?;
        } else if status == TaskLifecycleStatus::Active
            && let Some(next_id) = existing_spawned_next_id
        {
            // When reopening a previously completed/dropped repeating task:
            // - Only soft-delete its auto-spawned successor B and clear A's link when B is still
            //   completely untouched: Active, non-deleted, has NOT spawned a further generation,
            //   has never been edited (`modified_at == created_at`), and has NO non-deleted child
            //   tasks. Then re-completing A later regenerates a single fresh successor without
            //   forking.
            // - If B is already completed/dropped, spawned a further generation, was edited by the
            //   user, or has any non-deleted subtasks, keep B (and its subtree) intact AND keep
            //   `A.spawned_next_task_id = Some(B.id)` so re-completing A never forks a duplicate
            //   occurrence.
            match load_task_lineage_row(&tx, next_id)? {
                Some(successor) if successor.deleted_at.is_none() => {
                    let successor_is_untouched_active = successor.completed_at.is_none()
                        && successor.dropped_at.is_none()
                        && successor.spawned_next_task_id.is_none()
                        && successor.modified_at == successor.created_at
                        && !has_active_child_tasks(&tx, next_id)?;
                    if successor_is_untouched_active {
                        soft_delete_task_subtree_in_tx(&tx, next_id, &successor.modified_at)?;
                        tx.execute(
                            "UPDATE tasks SET spawned_next_task_id = NULL WHERE id = ?1",
                            [uuid.to_string()],
                        )?;
                    }
                }
                _ => {
                    tx.execute(
                        "UPDATE tasks SET spawned_next_task_id = NULL WHERE id = ?1",
                        [uuid.to_string()],
                    )?;
                }
            }
        }

        let has_live_successor = match existing_spawned_next_id {
            Some(next_id) => query_active_entity_exists(&tx, "tasks", next_id)?,
            None => false,
        };

        let spawned_raw = if was_open
            && status == TaskLifecycleStatus::Completed
            && !has_live_successor
            && let Some(rule) = &existing.repeat_rule
        {
            if let Some(next_task) = spawn_next_repeating_task(&tx, &existing, rule, now_local)? {
                tx.execute(
                    "UPDATE tasks SET spawned_next_task_id = ?1 WHERE id = ?2",
                    (next_task.id.to_string(), uuid.to_string()),
                )?;
                Some(next_task)
            } else {
                None
            }
        } else {
            None
        };

        let auto_completed_project = if status == TaskLifecycleStatus::Completed
            && spawned_raw.is_none()
            && let Some(project_id) = existing.project_id
        {
            maybe_auto_complete_project(&tx, project_id)?
        } else {
            None
        };

        // Hydrate return value INSIDE the transaction before committing so any read/assembly
        // failure automatically rolls back the write (no half-committed Err!).
        let spawned_next_task = match spawned_raw {
            Some(next_task) => hydrate_task_views_at(&tx, vec![next_task], now_local)?.pop(),
            None => None,
        };

        tx.commit()?;

        let updated_task = Task {
            completed_at: new_completed_at,
            dropped_at: new_dropped_at,
            modified_at: next_ts,
            ..existing
        };

        Ok(TaskStatusChangeResult {
            task: updated_task,
            spawned_next_task,
            auto_completed_project,
        })
    }

    /// Switches a task's lifecycle status (`Active | Completed | Dropped`), strictly
    /// maintaining mutual exclusivity between `completed_at` and `dropped_at`, monotonically
    /// advancing `modified_at`, spawning the next occurrence for repeating tasks, and triggering
    /// project auto-completion (`F-24`) when applicable.
    pub fn set_task_status(
        &mut self,
        id: impl EntityId,
        status: TaskLifecycleStatus,
    ) -> CoreResult<Task> {
        self.set_task_status_at(id, status, Local::now().naive_local())
            .map(|res| res.task)
    }

    /// Skips the current occurrence of an active repeating task at `now_local`: inside a single
    /// transaction, marks the current occurrence `Dropped` and spawns the next `Active` occurrence
    /// with a fresh UUID, inherited tags, and newly computed schedule dates.
    ///
    /// To stop a repeating series permanently without generating a new occurrence, call
    /// [`Storage::set_task_status_at`] with [`TaskLifecycleStatus::Dropped`] or clear `repeat_rule`.
    pub fn skip_repeating_occurrence_at(
        &mut self,
        id: impl EntityId,
        now_local: NaiveDateTime,
    ) -> CoreResult<TaskStatusChangeResult> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_task(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("task '{uuid}'")))?;
        if existing.lifecycle_status().is_closed() {
            return Err(CoreError::Validation(
                "cannot skip an already completed or dropped task".to_string(),
            ));
        }
        let rule = existing.repeat_rule.clone().ok_or_else(|| {
            CoreError::Validation("cannot skip occurrence of a non-repeating task".to_string())
        })?;
        let existing_spawned_next_id = load_spawned_next_task_id(&tx, uuid)?;

        let next_ts = existing.modified_at.advance_monotonically();
        tx.execute(
            "UPDATE tasks
             SET completed_at = NULL, dropped_at = ?1, modified_at = ?1
             WHERE id = ?2",
            (next_ts.as_str(), uuid.to_string()),
        )?;

        let desc = collect_active_descendant_tasks(&tx, uuid)?;
        let mut affected = Vec::with_capacity(1 + desc.len());
        affected.push(uuid);
        affected.extend(desc.into_iter().map(|(did, _)| did));
        clear_task_notification_state(&tx, &affected)?;

        let has_live_successor = match existing_spawned_next_id {
            Some(next_id) => query_active_entity_exists(&tx, "tasks", next_id)?,
            None => false,
        };

        let spawned_raw = if !has_live_successor {
            if let Some(next_task) = spawn_next_repeating_task(&tx, &existing, &rule, now_local)? {
                tx.execute(
                    "UPDATE tasks SET spawned_next_task_id = ?1 WHERE id = ?2",
                    (next_task.id.to_string(), uuid.to_string()),
                )?;
                Some(next_task)
            } else {
                None
            }
        } else {
            None
        };

        // Hydrate INSIDE the transaction before commit so any failure rolls back cleanly.
        let spawned_next_task = match spawned_raw {
            Some(next_task) => hydrate_task_views_at(&tx, vec![next_task], now_local)?.pop(),
            None => None,
        };

        tx.commit()?;

        let updated_task = Task {
            completed_at: None,
            dropped_at: Some(next_ts.clone()),
            modified_at: next_ts,
            ..existing
        };

        Ok(TaskStatusChangeResult {
            task: updated_task,
            spawned_next_task,
            auto_completed_project: None,
        })
    }

    /// Convenience wrapper over [`Storage::skip_repeating_occurrence_at`] using the current local clock.
    pub fn skip_repeating_occurrence(
        &mut self,
        id: impl EntityId,
    ) -> CoreResult<TaskStatusChangeResult> {
        self.skip_repeating_occurrence_at(id, Local::now().naive_local())
    }

    /// Indents a task under its immediately preceding **visible** sibling at the same
    /// `parent_task_id` level under `(filter, now_local)`, enforcing cycle protection and
    /// [`MAX_HIERARCHY_DEPTH`](crate::storage::MAX_HIERARCHY_DEPTH), and returns the hydrated
    /// [`TaskDetail`] atomically within the same transaction.
    ///
    /// Returns [`CoreError::Validation`] if no preceding sibling at the same hierarchy level is
    /// visible under `filter`.
    pub fn indent_task_with_filter(
        &mut self,
        id: impl EntityId,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
    ) -> CoreResult<TaskDetail> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_task(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("task '{uuid}'")))?;

        // Compute the exact visible task set for this container under `(filter, now_local)`
        // using the same container evaluation pipeline as `list_*_tasks_filtered`.
        let container_tasks = match existing.project_id {
            Some(pid) => load_tasks_for_containers(&tx, false, &[pid])?,
            None => load_tasks_for_containers(&tx, true, &[])?,
        };
        let evaluated_views = hydrate_single_container_in_dfs_order(
            &tx,
            existing.project_id,
            container_tasks,
            now_local,
        )?;
        let visible_ids: HashSet<Uuid> = evaluated_views
            .into_iter()
            .filter(|v| filter.matches(v.availability, v.is_next_action, v.is_effectively_closed()))
            .map(|v| v.task.id)
            .collect();

        let siblings = load_task_siblings(&tx, existing.project_id, existing.parent_task_id)?;
        let pos = siblings
            .iter()
            .position(|s| s.id == uuid)
            .ok_or_else(|| CoreError::NotFound(format!("task '{uuid}'")))?;

        let new_parent_id = siblings[..pos]
            .iter()
            .rev()
            .find(|s| visible_ids.contains(&s.id))
            .map(|s| s.id)
            .ok_or_else(|| {
                CoreError::Validation(
                    "cannot indent task without a visible preceding sibling".to_string(),
                )
            })?;

        let parent_depth =
            measure_ancestor_chain_depth("task", Some(uuid), new_parent_id, |nid| {
                fetch_active_task_parent(&tx, nid)
            })?;
        let subtree_height = compute_active_subtree_height(&tx, "tasks", "parent_task_id", uuid)?;
        ensure_hierarchy_depth_within_limit("task", parent_depth, subtree_height)?;

        let new_siblings = load_task_siblings(&tx, existing.project_id, Some(new_parent_id))?;
        let new_sort_key = compute_insert_sort_key(&new_siblings, InsertPosition::Back)?;
        let next_ts = existing.modified_at.advance_monotonically();

        tx.execute(
            "UPDATE tasks
             SET parent_task_id = ?1, sort_key = ?2, modified_at = ?3
             WHERE id = ?4",
            (
                new_parent_id.to_string(),
                &new_sort_key,
                next_ts.as_str(),
                uuid.to_string(),
            ),
        )?;

        clear_task_notification_state(&tx, &[uuid])?;

        let updated = Task {
            parent_task_id: Some(new_parent_id),
            sort_key: new_sort_key,
            modified_at: next_ts,
            ..existing
        };
        let detail = hydrate_task_views_at(&tx, vec![updated], now_local)?
            .pop()
            .ok_or_else(|| {
                CoreError::Storage(format!("failed to hydrate indented task '{uuid}'"))
            })?;

        tx.commit()?;
        Ok(detail)
    }

    /// Indents a task under its immediately preceding sibling in the same container, enforcing
    /// cycle protection and [`MAX_HIERARCHY_DEPTH`](crate::storage::MAX_HIERARCHY_DEPTH).
    ///
    /// When the task being indented is [`TaskLifecycleStatus::Active`], defaults to
    /// [`TaskViewFilter::Remaining`] (skipping completed/dropped preceding siblings) so active
    /// tasks are never silently hidden beneath closed siblings.
    pub fn indent_task(&mut self, id: impl EntityId) -> CoreResult<Task> {
        let uuid = id.parse_uuid()?;
        let existing = load_active_task(&self.conn, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("task '{uuid}'")))?;
        let filter = if existing.lifecycle_status() == TaskLifecycleStatus::Active {
            TaskViewFilter::Remaining
        } else {
            TaskViewFilter::All
        };
        self.indent_task_with_filter(uuid, filter, Local::now().naive_local())
            .map(|detail| detail.task)
    }

    /// Outdents a subtask one level up, placing it immediately after its former parent among the
    /// parent's siblings.
    pub fn outdent_task(&mut self, id: impl EntityId) -> CoreResult<Task> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_task(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("task '{uuid}'")))?;
        let Some(parent_id) = existing.parent_task_id else {
            return Err(CoreError::Validation(
                "top-level task cannot be outdented".to_string(),
            ));
        };

        let parent = load_active_task(&tx, parent_id)?;
        let target_parent_id = parent.as_ref().and_then(|p| p.parent_task_id);
        let target_siblings = load_task_siblings(&tx, existing.project_id, target_parent_id)?;

        let (new_sort_key, rebalanced_siblings) = if let Some(ref p) = parent
            && let Some(p_idx) = target_siblings.iter().position(|s| s.id == p.id)
        {
            let prev_key = Some(p.sort_key.as_str());
            let next_key = target_siblings.get(p_idx + 1).map(|s| s.sort_key.as_str());
            if let Ok(key) = sort_key_between(prev_key, next_key) {
                (key, None)
            } else {
                let mut ordered_ids: Vec<Uuid> = target_siblings.iter().map(|s| s.id).collect();
                ordered_ids.insert(p_idx + 1, uuid);
                let fresh_keys = generate_n_sort_keys_between(None, None, ordered_ids.len())?;
                let mut pairs: Vec<(Uuid, String)> =
                    ordered_ids.into_iter().zip(fresh_keys).collect();
                let my_key = pairs
                    .iter()
                    .find(|(tid, _)| *tid == uuid)
                    .map(|(_, k)| k.clone())
                    .unwrap_or_else(|| "a0".to_string());
                pairs.retain(|(tid, _)| *tid != uuid);
                (my_key, Some(pairs))
            }
        } else {
            (
                compute_insert_sort_key(&target_siblings, InsertPosition::Back)?,
                None,
            )
        };

        let next_ts = advance_from_max(
            std::iter::once(existing.modified_at.clone())
                .chain(target_siblings.iter().map(|s| s.modified_at.clone())),
        );

        if let Some(pairs) = rebalanced_siblings {
            for (sid, skey) in pairs {
                tx.execute(
                    "UPDATE tasks SET sort_key = ?1, modified_at = ?2 WHERE id = ?3",
                    (skey, next_ts.as_str(), sid.to_string()),
                )?;
            }
        }

        let target_parent_str = target_parent_id.map(|pid| pid.to_string());
        tx.execute(
            "UPDATE tasks
             SET parent_task_id = ?1, sort_key = ?2, modified_at = ?3
             WHERE id = ?4",
            (
                target_parent_str.as_deref(),
                &new_sort_key,
                next_ts.as_str(),
                uuid.to_string(),
            ),
        )?;

        tx.commit()?;

        Ok(Task {
            parent_task_id: target_parent_id,
            sort_key: new_sort_key,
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

        for task_id in &subtree_ids {
            tx.execute(
                "UPDATE tasks SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
                (commit_ts.as_str(), task_id.to_string()),
            )?;
        }

        clear_task_notification_state(&tx, &subtree_ids)?;

        tx.commit()?;

        Ok(Task {
            deleted_at: Some(commit_ts.clone()),
            modified_at: commit_ts,
            ..existing
        })
    }

    // -----------------------------------------------------------------------
    // Zero-N+1 rich view queries with orthogonal state & F-56 status filtering
    // -----------------------------------------------------------------------

    /// Lists Inbox tasks (`project_id IS NULL`) filtered by [`TaskViewFilter`] at `now_local`,
    /// ordered deterministically in container DFS pre-order (`sort_key ASC, created_at ASC, id ASC`).
    pub fn list_inbox_tasks_filtered(
        &self,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
    ) -> CoreResult<Vec<TaskItemView>> {
        let sql = format!(
            "SELECT {TASK_SELECT_COLUMNS}
             FROM tasks t
             WHERE t.deleted_at IS NULL
               AND t.project_id IS NULL
             ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
        );
        let container_tasks = query_tasks_no_params(&self.conn, &sql)?;
        let views =
            hydrate_single_container_in_dfs_order(&self.conn, None, container_tasks, now_local)?;
        Ok(views
            .into_iter()
            .filter(|v| filter.matches(v.availability, v.is_next_action, v.is_effectively_closed()))
            .collect())
    }

    /// Lists Inbox tasks (`project_id IS NULL`) as hydrated [`TaskItemView`] items.
    ///
    /// Convenience wrapper over [`Storage::list_inbox_tasks_filtered`] mapping `false -> Remaining`
    /// and `true -> All`.
    pub fn list_inbox_tasks(&self, include_closed: bool) -> CoreResult<Vec<TaskItemView>> {
        self.list_inbox_tasks_filtered(
            TaskViewFilter::from_include_closed(include_closed),
            Local::now().naive_local(),
        )
    }

    /// Lists tasks belonging to a specific non-deleted project filtered by [`TaskViewFilter`]
    /// at `now_local`, ordered deterministically in container DFS pre-order.
    pub fn list_project_tasks_filtered(
        &self,
        project_id: impl EntityId,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
    ) -> CoreResult<Vec<TaskItemView>> {
        let project_uuid = project_id.parse_uuid()?;
        if load_active_project(&self.conn, project_uuid)?.is_none() {
            return Ok(Vec::new());
        }
        let sql = format!(
            "SELECT {TASK_SELECT_COLUMNS}
             FROM tasks t
             WHERE t.deleted_at IS NULL
               AND t.project_id = ?1
             ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let raw_rows = stmt
            .query_map([project_uuid.to_string()], extract_raw_task_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let container_tasks = raw_rows
            .into_iter()
            .map(decode_task)
            .collect::<CoreResult<Vec<_>>>()?;
        let views = hydrate_single_container_in_dfs_order(
            &self.conn,
            Some(project_uuid),
            container_tasks,
            now_local,
        )?;
        Ok(views
            .into_iter()
            .filter(|v| filter.matches(v.availability, v.is_next_action, v.is_effectively_closed()))
            .collect())
    }

    /// Lists tasks belonging to a specific non-deleted project as hydrated [`TaskItemView`] items.
    ///
    /// Convenience wrapper over [`Storage::list_project_tasks_filtered`] mapping `false -> Remaining`
    /// and `true -> All`.
    pub fn list_project_tasks(
        &self,
        project_id: impl EntityId,
        include_closed: bool,
    ) -> CoreResult<Vec<TaskItemView>> {
        self.list_project_tasks_filtered(
            project_id,
            TaskViewFilter::from_include_closed(include_closed),
            Local::now().naive_local(),
        )
    }

    /// Lists tasks carrying a specific non-deleted tag filtered by [`TaskViewFilter`] at `now_local`.
    pub fn list_tag_tasks_filtered(
        &self,
        tag_id: impl EntityId,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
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
             ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let raw_rows = stmt
            .query_map([tag_uuid.to_string()], extract_raw_task_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        let tasks = raw_rows
            .into_iter()
            .map(decode_task)
            .collect::<CoreResult<Vec<_>>>()?;
        let views = hydrate_task_views_at(&self.conn, tasks, now_local)?;
        Ok(views
            .into_iter()
            .filter(|v| filter.matches(v.availability, v.is_next_action, v.is_effectively_closed()))
            .collect())
    }

    /// Lists tasks carrying a specific non-deleted tag as hydrated [`TaskItemView`] items.
    ///
    /// Convenience wrapper over [`Storage::list_tag_tasks_filtered`] mapping `false -> Remaining`
    /// and `true -> All`.
    pub fn list_tag_tasks(
        &self,
        tag_id: impl EntityId,
        include_closed: bool,
    ) -> CoreResult<Vec<TaskItemView>> {
        self.list_tag_tasks_filtered(
            tag_id,
            TaskViewFilter::from_include_closed(include_closed),
            Local::now().naive_local(),
        )
    }

    /// Lists tasks whose `effective.effective_flagged` is `true`, filtered by [`TaskViewFilter`]
    /// at `now_local`.
    pub fn list_flagged_tasks_filtered(
        &self,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
    ) -> CoreResult<Vec<TaskItemView>> {
        let include_closed = matches!(filter, TaskViewFilter::All);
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
        let views = hydrate_task_views_at(&self.conn, tasks, now_local)?;
        Ok(views
            .into_iter()
            .filter(|v| filter.matches(v.availability, v.is_next_action, v.is_effectively_closed()))
            .collect())
    }

    /// Lists tasks whose `effective.effective_flagged` is `true` — i.e. logical OR across the
    /// task itself, any non-deleted ancestor task, and the non-deleted owning project
    /// (requirements spec line 113).
    pub fn list_flagged_tasks(&self, include_closed: bool) -> CoreResult<Vec<TaskItemView>> {
        self.list_flagged_tasks_filtered(
            TaskViewFilter::from_include_closed(include_closed),
            Local::now().naive_local(),
        )
    }

    /// Performs Unicode/CJK-friendly case-insensitive whitespace-tokenized AND search across task
    /// titles, notes, attached tags, and full project/folder breadcrumb paths.
    ///
    /// Returns an empty list when `query` is empty or whitespace-only.
    /// For strict in-view filtering over an already-loaded task list, see
    /// [`Storage::filter_tasks_by_query`]. For cross-view search across tasks, projects, and tags,
    /// see [`Storage::search_workspace`].
    pub fn search_tasks(&self, query: &str, include_closed: bool) -> CoreResult<Vec<TaskItemView>> {
        if query.trim().is_empty() {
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
        let views = hydrate_task_views_at(&self.conn, candidates, Local::now().naive_local())?;
        self.filter_tasks_by_query(views, query)
    }

    /// Retrieves a single hydrated [`TaskDetail`] (alias of [`TaskItemView`]) at an explicit
    /// `now_local` clock, or `None` if absent/soft-deleted.
    pub fn get_task_detail_at(
        &self,
        task_id: impl EntityId,
        now_local: NaiveDateTime,
    ) -> CoreResult<Option<TaskDetail>> {
        let uuid = task_id.parse_uuid()?;
        let Some(task) = load_active_task(&self.conn, uuid)? else {
            return Ok(None);
        };
        let mut views = hydrate_task_views_at(&self.conn, vec![task], now_local)?;
        Ok(views.pop())
    }

    /// Retrieves a single hydrated [`TaskDetail`] for a non-deleted task, or `None` if absent.
    pub fn get_task_detail(&self, task_id: impl EntityId) -> CoreResult<Option<TaskDetail>> {
        self.get_task_detail_at(task_id, Local::now().naive_local())
    }
}

// ---------------------------------------------------------------------------
// Repeat-rule spawning & F-24 auto-complete transactional helpers
// ---------------------------------------------------------------------------

struct TaskLineageRow {
    completed_at: Option<String>,
    dropped_at: Option<String>,
    deleted_at: Option<String>,
    spawned_next_task_id: Option<Uuid>,
    created_at: UtcTimestamp,
    modified_at: UtcTimestamp,
}

fn load_spawned_next_task_id(conn: &Connection, id: Uuid) -> CoreResult<Option<Uuid>> {
    let raw: Option<Option<String>> = conn
        .query_row(
            "SELECT spawned_next_task_id FROM tasks WHERE id = ?1",
            [id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    match raw {
        Some(opt) => parse_opt_uuid_col(opt, "tasks.spawned_next_task_id"),
        None => Ok(None),
    }
}

fn has_active_child_tasks(conn: &Connection, parent_id: Uuid) -> CoreResult<bool> {
    let found: Option<i64> = conn
        .query_row(
            "SELECT 1 FROM tasks WHERE parent_task_id = ?1 AND deleted_at IS NULL LIMIT 1",
            [parent_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(found.is_some())
}

type RawTaskLineageRow = (
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
);

fn load_task_lineage_row(conn: &Connection, id: Uuid) -> CoreResult<Option<TaskLineageRow>> {
    let raw: Option<RawTaskLineageRow> = conn
        .query_row(
            "SELECT completed_at, dropped_at, deleted_at, spawned_next_task_id, created_at, modified_at
             FROM tasks
             WHERE id = ?1",
            [id.to_string()],
            |row| {
                Ok((
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ))
            },
        )
        .optional()?;
    match raw {
        Some((completed_at, dropped_at, deleted_at, spawned_raw, created_raw, modified_raw)) => {
            Ok(Some(TaskLineageRow {
                completed_at,
                dropped_at,
                deleted_at,
                spawned_next_task_id: parse_opt_uuid_col(
                    spawned_raw,
                    "tasks.spawned_next_task_id",
                )?,
                created_at: parse_utc_col(created_raw, "tasks.created_at")?,
                modified_at: parse_utc_col(modified_raw, "tasks.modified_at")?,
            }))
        }
        None => Ok(None),
    }
}

fn soft_delete_task_subtree_in_tx(
    tx: &Transaction<'_>,
    root_id: Uuid,
    root_modified_at: &UtcTimestamp,
) -> CoreResult<()> {
    let descendants = collect_active_descendant_tasks(tx, root_id)?;
    let mut subtree_ids: Vec<Uuid> = Vec::with_capacity(1 + descendants.len());
    subtree_ids.push(root_id);
    subtree_ids.extend(descendants.iter().map(|(did, _)| *did));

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
        std::iter::once(root_modified_at.clone())
            .chain(descendants.iter().map(|(_, m)| m.clone()))
            .chain(active_links.iter().map(|(_, m)| m.clone())),
    );

    for (link_id, _) in active_links {
        tx.execute(
            "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
            (commit_ts.as_str(), link_id.to_string()),
        )?;
    }
    for task_id in &subtree_ids {
        tx.execute(
            "UPDATE tasks SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
            (commit_ts.as_str(), task_id.to_string()),
        )?;
    }

    clear_task_notification_state(tx, &subtree_ids)?;
    Ok(())
}

struct TopLevelSiblingWithStatus {
    entry: SiblingEntry,
    is_active: bool,
}

type RawTopLevelSiblingRow = (String, String, String, Option<String>, Option<String>);

fn load_top_level_project_siblings_with_status(
    tx: &Transaction<'_>,
    project_id: Uuid,
) -> CoreResult<Vec<TopLevelSiblingWithStatus>> {
    let mut stmt = tx.prepare(
        "SELECT id, sort_key, modified_at, completed_at, dropped_at
         FROM tasks
         WHERE deleted_at IS NULL
           AND project_id = ?1
           AND parent_task_id IS NULL
         ORDER BY sort_key ASC, created_at ASC, id ASC",
    )?;
    let raw_rows: Vec<RawTopLevelSiblingRow> = stmt
        .query_map([project_id.to_string()], |row| {
            Ok((
                row.get(0)?,
                row.get(1)?,
                row.get(2)?,
                row.get(3)?,
                row.get(4)?,
            ))
        })?
        .collect::<rusqlite::Result<_>>()?;

    raw_rows
        .into_iter()
        .map(|(id, sort_key, modified_at, completed_at, dropped_at)| {
            Ok(TopLevelSiblingWithStatus {
                entry: SiblingEntry {
                    id: parse_uuid_col(id, "tasks.id")?,
                    sort_key,
                    modified_at: parse_utc_col(modified_at, "tasks.modified_at")?,
                },
                is_active: completed_at.is_none() && dropped_at.is_none(),
            })
        })
        .collect()
}

type InsertBeforePlan = (String, Option<Vec<(Uuid, String)>>);

fn plan_insert_before_first_active(
    siblings: &[TopLevelSiblingWithStatus],
) -> CoreResult<InsertBeforePlan> {
    if siblings.is_empty() {
        return Ok((sort_key_between(None, None)?, None));
    }

    let Some(first_active_idx) = siblings.iter().position(|s| s.is_active) else {
        let entries: Vec<SiblingEntry> = siblings.iter().map(|s| s.entry.clone()).collect();
        return Ok((
            compute_insert_sort_key(&entries, InsertPosition::Back)?,
            None,
        ));
    };

    let prev_key = if first_active_idx > 0 {
        Some(siblings[first_active_idx - 1].entry.sort_key.as_str())
    } else {
        None
    };
    let next_key = Some(siblings[first_active_idx].entry.sort_key.as_str());

    if let Ok(key) = sort_key_between(prev_key, next_key) {
        return Ok((key, None));
    }

    // Fallback 1: insert strictly ahead of all top-level siblings.
    if let Ok(key) = sort_key_between(None, Some(siblings[0].entry.sort_key.as_str())) {
        return Ok((key, None));
    }

    // Fallback 2: rebalance all top-level siblings cleanly so the new task sits right before
    // `first_active_idx`.
    let total = siblings.len() + 1;
    let fresh_keys = generate_n_sort_keys_between(None, None, total)?;
    let mut new_task_key = String::new();
    let mut existing_updates = Vec::with_capacity(siblings.len());
    for (slot_idx, key) in fresh_keys.into_iter().enumerate() {
        if slot_idx < first_active_idx {
            existing_updates.push((siblings[slot_idx].entry.id, key));
        } else if slot_idx == first_active_idx {
            new_task_key = key;
        } else {
            existing_updates.push((siblings[slot_idx - 1].entry.id, key));
        }
    }
    Ok((new_task_key, Some(existing_updates)))
}

fn spawn_next_repeating_task(
    tx: &Transaction<'_>,
    existing: &Task,
    rule: &RepeatRule,
    now_local: NaiveDateTime,
) -> CoreResult<Option<Task>> {
    let Some(next_sched) = rule.compute_next_schedule_with_planned(
        existing.defer_at.as_ref(),
        existing.planned_at.as_ref(),
        existing.due_at.as_ref(),
        now_local,
    )?
    else {
        return Ok(None);
    };
    let next_rule_json = next_sched.next_rule.to_json_string()?;

    // Place the new occurrence immediately after `existing` among its siblings.
    let siblings = load_task_siblings(tx, existing.project_id, existing.parent_task_id)?;
    let sort_key = if let Some(idx) = siblings.iter().position(|s| s.id == existing.id) {
        let next_key = siblings.get(idx + 1).map(|s| s.sort_key.as_str());
        match sort_key_between(Some(&existing.sort_key), next_key) {
            Ok(key) => key,
            Err(_) => compute_insert_sort_key(&siblings, InsertPosition::Back)?,
        }
    } else {
        compute_insert_sort_key(&siblings, InsertPosition::Back)?
    };

    let new_id = Uuid::new_v4();
    let now = UtcTimestamp::now();
    let project_str = existing.project_id.map(|pid| pid.to_string());
    let parent_str = existing.parent_task_id.map(|pid| pid.to_string());
    let estimated_i64 = existing.estimated_minutes.map(i64::from);

    tx.execute(
        "INSERT INTO tasks (
            id, title, note, project_id, parent_task_id,
            order_mode, sort_key, defer_at, planned_at, due_at, flagged,
            estimated_minutes, repeat_rule, notification_offsets_json,
            completed_at, dropped_at, created_at, modified_at
         ) VALUES (
            ?1, ?2, ?3, ?4, ?5,
            ?6, ?7, ?8, ?9, ?10, ?11,
            ?12, ?13, ?14,
            NULL, NULL, ?15, ?16
         )",
        params![
            new_id.to_string(),
            &existing.title,
            existing.note.as_deref(),
            project_str.as_deref(),
            parent_str.as_deref(),
            existing.order_mode.as_str(),
            &sort_key,
            next_sched
                .defer_at
                .as_ref()
                .map(FloatingLocalDateTime::as_str),
            next_sched
                .planned_at
                .as_ref()
                .map(FloatingLocalDateTime::as_str),
            next_sched
                .due_at
                .as_ref()
                .map(FloatingLocalDateTime::as_str),
            i64::from(existing.flagged),
            estimated_i64,
            Some(next_rule_json.as_str()),
            existing.notification_offsets_json.as_deref(),
            now.as_str(),
            now.as_str(),
        ],
    )?;

    // Copy all active (non-deleted) tags in exact original display order.
    let active_tag_ids: Vec<Uuid> = {
        let mut stmt = tx.prepare(
            "SELECT tt.tag_id
             FROM task_tags tt
             JOIN tags tg ON tg.id = tt.tag_id AND tg.deleted_at IS NULL
             WHERE tt.task_id = ?1 AND tt.deleted_at IS NULL
             ORDER BY tt.sort_key ASC, tt.created_at ASC, tt.id ASC",
        )?;
        let raw: Vec<String> = stmt
            .query_map([existing.id.to_string()], |row| row.get(0))?
            .collect::<rusqlite::Result<_>>()?;
        raw.into_iter()
            .map(|tid| parse_uuid_col(tid, "task_tags.tag_id"))
            .collect::<CoreResult<_>>()?
    };

    if !active_tag_ids.is_empty() {
        let tag_sort_keys = generate_n_sort_keys_between(None, None, active_tag_ids.len())?;
        for (tag_id, tt_sort_key) in active_tag_ids.into_iter().zip(tag_sort_keys.iter()) {
            let _ = attach_or_restore_task_tag(tx, new_id, tag_id, tt_sort_key)?;
        }
    }

    Ok(Some(Task {
        id: new_id,
        title: existing.title.clone(),
        note: existing.note.clone(),
        project_id: existing.project_id,
        parent_task_id: existing.parent_task_id,
        order_mode: existing.order_mode,
        sort_key,
        defer_at: next_sched.defer_at,
        planned_at: next_sched.planned_at,
        due_at: next_sched.due_at,
        flagged: existing.flagged,
        estimated_minutes: existing.estimated_minutes,
        repeat_rule: Some(next_sched.next_rule),
        notification_offsets_json: existing.notification_offsets_json.clone(),
        completed_at: None,
        dropped_at: None,
        created_at: now.clone(),
        modified_at: now,
        deleted_at: None,
    }))
}

/// Evaluates `F-24`: if the project is `Active`, has `auto_complete == true`, is NOT a
/// `SingleActions` list, contains at least one non-deleted task, and has zero effectively
/// remaining unfinished tasks, marks the project `Completed` inside the current transaction.
fn maybe_auto_complete_project(
    tx: &Transaction<'_>,
    project_id: Uuid,
) -> CoreResult<Option<Project>> {
    let Some(project) = load_active_project(tx, project_id)? else {
        return Ok(None);
    };
    if project.status != ProjectStatus::Active
        || project.project_type == ProjectType::SingleActions
        || !project.auto_complete
    {
        return Ok(None);
    }

    let total_tasks: i64 = tx.query_row(
        "SELECT COUNT(*) FROM tasks WHERE project_id = ?1 AND deleted_at IS NULL",
        [project_id.to_string()],
        |row| row.get(0),
    )?;
    if total_tasks == 0 {
        return Ok(None);
    }

    // Count tasks that are neither closed themselves nor nested under a closed ancestor.
    let remaining_tasks: i64 = tx.query_row(
        "WITH RECURSIVE closed_subtrees(id) AS (
            SELECT id
            FROM tasks
            WHERE project_id = ?1
              AND deleted_at IS NULL
              AND (completed_at IS NOT NULL OR dropped_at IS NOT NULL)
            UNION
            SELECT child.id
            FROM tasks child
            JOIN closed_subtrees cs ON child.parent_task_id = cs.id
            WHERE child.deleted_at IS NULL
         )
         SELECT COUNT(*)
         FROM tasks t
         WHERE t.project_id = ?1
           AND t.deleted_at IS NULL
           AND t.completed_at IS NULL
           AND t.dropped_at IS NULL
           AND t.id NOT IN (SELECT id FROM closed_subtrees)",
        [project_id.to_string()],
        |row| row.get(0),
    )?;
    if remaining_tasks > 0 {
        return Ok(None);
    }

    let next_proj_ts = project.modified_at.advance_monotonically();
    tx.execute(
        "UPDATE projects
         SET status = 'completed',
             completed_at = ?1,
             dropped_at = NULL,
             modified_at = ?1
         WHERE id = ?2",
        (next_proj_ts.as_str(), project_id.to_string()),
    )?;

    Ok(Some(Project {
        status: ProjectStatus::Completed,
        completed_at: Some(next_proj_ts.clone()),
        dropped_at: None,
        modified_at: next_proj_ts,
        ..project
    }))
}

// ---------------------------------------------------------------------------
// Internal helpers & zero-N+1 container-aware batch hydration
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

fn query_tasks_no_params(conn: &Connection, sql: &str) -> CoreResult<Vec<Task>> {
    let mut stmt = conn.prepare(sql)?;
    let raw_rows = stmt
        .query_map([], extract_raw_task_row)?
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

/// Evaluates and hydrates EVERY non-deleted task in the workspace in a fixed O(1) number of SQL
/// queries (zero N+1), returning full [`TaskItemView`] items evaluated at `now_local`.
pub(crate) fn evaluate_all_active_workspace_tasks(
    conn: &Connection,
    now_local: NaiveDateTime,
) -> CoreResult<Vec<TaskItemView>> {
    let sql = format!(
        "SELECT {TASK_SELECT_COLUMNS}
         FROM tasks t
         WHERE t.deleted_at IS NULL
         ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
    );
    let all_tasks = query_tasks_no_params(conn, &sql)?;
    if all_tasks.is_empty() {
        return Ok(Vec::new());
    }
    hydrate_with_preloaded_containers(conn, all_tasks, None, now_local)
}

/// Hydrates all tasks of a single container (Inbox or one project) and returns them ordered
/// in exact DFS pre-order (`sort_key ASC, created_at ASC, id ASC` per sibling level).
fn hydrate_single_container_in_dfs_order(
    conn: &Connection,
    container_project_id: Option<Uuid>,
    container_tasks: Vec<Task>,
    now_local: NaiveDateTime,
) -> CoreResult<Vec<TaskItemView>> {
    if container_tasks.is_empty() {
        return Ok(Vec::new());
    }

    let project_ids: Vec<Uuid> = container_project_id.into_iter().collect();
    let projects_by_id = load_batch_project_inherit_info(conn, &project_ids)?;
    let on_hold_tag_ids = load_effective_on_hold_tag_ids(conn)?;

    let task_ids: Vec<Uuid> = container_tasks.iter().map(|t| t.id).collect();
    let mut tags_by_task = load_batch_tags_for_tasks(conn, &task_ids)?;
    let due_soon_days = crate::storage::load_due_soon_days(conn)?;

    let project_info = container_project_id.and_then(|pid| projects_by_id.get(&pid));
    let project_ctx = project_info.map(|p| ProjectEvalContext {
        project_type: p.project_type,
        status: p.status,
        defer_at: p.defer_at.clone(),
        planned_at: p.planned_at.clone(),
        due_at: p.due_at.clone(),
        flagged: p.flagged,
    });

    let eval_inputs: Vec<TaskEvalInput> = container_tasks
        .iter()
        .map(|t| build_eval_input(t, tags_by_task.get(&t.id), &on_hold_tag_ids))
        .collect();
    let mut eval_out = evaluate_container_tasks(project_ctx.as_ref(), &eval_inputs, now_local);

    let mut tasks_by_id: HashMap<Uuid, Task> =
        container_tasks.into_iter().map(|t| (t.id, t)).collect();

    let project_title = project_info.map(|p| p.title.clone());
    let project_type = project_info.map(|p| p.project_type);
    let project_status = project_info.map(|p| p.status);

    let mut views = Vec::with_capacity(eval_out.dfs_order.len());
    for tid in eval_out.dfs_order {
        let Some(task) = tasks_by_id.remove(&tid) else {
            continue;
        };
        let eval = eval_out
            .by_id
            .remove(&tid)
            .expect("every task in dfs_order has an evaluated node");
        let tags = tags_by_task.remove(&tid).unwrap_or_default();
        views.push(TaskItemView {
            task,
            project_title: project_title.clone(),
            project_type,
            project_status,
            has_closed_ancestor: eval.has_closed_ancestor,
            tags,
            effective: eval.effective,
            due_soon_days,
            availability: eval.availability,
            block_reason: eval.block_reason,
            is_next_action: eval.is_next_action,
            subtask_count: eval.subtask_count,
            completed_subtask_count: eval.completed_subtask_count,
            depth: eval.depth,
        });
    }

    Ok(views)
}

/// Batch-hydrates an arbitrary list of target tasks into [`TaskItemView`] items with full
/// container-accurate orthogonal state (`availability`, `block_reason`, `is_next_action`,
/// `subtask_count`, `completed_subtask_count`, `depth`) using zero per-task N+1 queries.
pub(crate) fn hydrate_task_views_at(
    conn: &Connection,
    tasks: Vec<Task>,
    now_local: NaiveDateTime,
) -> CoreResult<Vec<TaskItemView>> {
    if tasks.is_empty() {
        return Ok(Vec::new());
    }

    // Load all non-deleted tasks for every container touched by `tasks` so sequential sibling
    // order, action-group subtasks, and project-wide Next Action computation are 100% exact
    // even for single-task detail queries or cross-project Tag / Flagged views.
    let mut has_inbox = false;
    let mut project_id_set: HashSet<Uuid> = HashSet::new();
    for t in &tasks {
        match t.project_id {
            Some(pid) => {
                project_id_set.insert(pid);
            }
            None => has_inbox = true,
        }
    }
    let project_ids: Vec<Uuid> = project_id_set.into_iter().collect();
    let container_tasks = load_tasks_for_containers(conn, has_inbox, &project_ids)?;
    hydrate_with_preloaded_containers(conn, tasks, Some(container_tasks), now_local)
}

fn hydrate_with_preloaded_containers(
    conn: &Connection,
    target_tasks: Vec<Task>,
    preloaded_containers: Option<Vec<Task>>,
    now_local: NaiveDateTime,
) -> CoreResult<Vec<TaskItemView>> {
    let container_slice: &[Task] = match &preloaded_containers {
        Some(v) => v.as_slice(),
        None => target_tasks.as_slice(),
    };

    let project_ids: Vec<Uuid> = container_slice
        .iter()
        .filter_map(|t| t.project_id)
        .collect::<HashSet<_>>()
        .into_iter()
        .collect();
    let projects_by_id = load_batch_project_inherit_info(conn, &project_ids)?;
    let on_hold_tag_ids = load_effective_on_hold_tag_ids(conn)?;

    let all_container_task_ids: Vec<Uuid> = container_slice.iter().map(|t| t.id).collect();
    let mut tags_by_task = load_batch_tags_for_tasks(conn, &all_container_task_ids)?;
    let due_soon_days = crate::storage::load_due_soon_days(conn)?;

    // Group container tasks by `project_id` (`Option<Uuid>`) and evaluate each container once.
    let mut by_container: HashMap<Option<Uuid>, Vec<TaskEvalInput>> = HashMap::new();
    for t in container_slice {
        let input = build_eval_input(t, tags_by_task.get(&t.id), &on_hold_tag_ids);
        by_container.entry(t.project_id).or_default().push(input);
    }

    let mut evaluated_by_id: HashMap<Uuid, crate::domain::EvaluatedTaskNode> =
        HashMap::with_capacity(container_slice.len());
    for (container_pid, inputs) in by_container {
        let project_ctx = container_pid
            .and_then(|pid| projects_by_id.get(&pid))
            .map(|p| ProjectEvalContext {
                project_type: p.project_type,
                status: p.status,
                defer_at: p.defer_at.clone(),
                planned_at: p.planned_at.clone(),
                due_at: p.due_at.clone(),
                flagged: p.flagged,
            });
        let out = evaluate_container_tasks(project_ctx.as_ref(), &inputs, now_local);
        evaluated_by_id.extend(out.by_id);
    }

    let mut views = Vec::with_capacity(target_tasks.len());
    for task in target_tasks {
        let project_info = task.project_id.and_then(|pid| projects_by_id.get(&pid));
        let project_title = project_info.map(|p| p.title.clone());
        let project_type = project_info.map(|p| p.project_type);
        let project_status = project_info.map(|p| p.status);
        let tags = tags_by_task.remove(&task.id).unwrap_or_default();
        let eval = evaluated_by_id
            .remove(&task.id)
            .expect("every target task is present in its container evaluation");

        views.push(TaskItemView {
            task,
            project_title,
            project_type,
            project_status,
            has_closed_ancestor: eval.has_closed_ancestor,
            tags,
            effective: eval.effective,
            due_soon_days,
            availability: eval.availability,
            block_reason: eval.block_reason,
            is_next_action: eval.is_next_action,
            subtask_count: eval.subtask_count,
            completed_subtask_count: eval.completed_subtask_count,
            depth: eval.depth,
        });
    }

    Ok(views)
}

fn build_eval_input(
    task: &Task,
    tags: Option<&Vec<Tag>>,
    on_hold_tag_ids: &HashSet<Uuid>,
) -> TaskEvalInput {
    let has_on_hold_tag = tags.is_some_and(|list| {
        list.iter()
            .any(|tag| tag.status == TagStatus::OnHold || on_hold_tag_ids.contains(&tag.id))
    });
    TaskEvalInput {
        id: task.id,
        parent_task_id: task.parent_task_id,
        order_mode: task.order_mode,
        sort_key: task.sort_key.clone(),
        created_at: task.created_at.clone(),
        defer_at: task.defer_at.clone(),
        planned_at: task.planned_at.clone(),
        due_at: task.due_at.clone(),
        flagged: task.flagged,
        lifecycle_status: task.lifecycle_status(),
        has_on_hold_tag,
    }
}

fn load_tasks_for_containers(
    conn: &Connection,
    include_inbox: bool,
    project_ids: &[Uuid],
) -> CoreResult<Vec<Task>> {
    let mut out = Vec::new();
    if include_inbox {
        let sql = format!(
            "SELECT {TASK_SELECT_COLUMNS}
             FROM tasks t
             WHERE t.deleted_at IS NULL AND t.project_id IS NULL
             ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
        );
        out.extend(query_tasks_no_params(conn, &sql)?);
    }

    for chunk in project_ids.chunks(SQL_IN_CHUNK_SIZE) {
        let placeholders = sql_placeholders(chunk.len(), 1);
        let sql = format!(
            "SELECT {TASK_SELECT_COLUMNS}
             FROM tasks t
             WHERE t.deleted_at IS NULL AND t.project_id IN ({placeholders})
             ORDER BY t.sort_key ASC, t.created_at ASC, t.id ASC"
        );
        let mut stmt = conn.prepare(&sql)?;
        let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
        let raw_rows = stmt
            .query_map(params_from_iter(params.iter()), extract_raw_task_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        for row in raw_rows {
            out.push(decode_task(row)?);
        }
    }

    Ok(out)
}

/// Computes the set of all active tag IDs that are effectively `OnHold` (either directly
/// `status = 'on_hold'` or nested beneath an `OnHold` ancestor tag).
fn load_effective_on_hold_tag_ids(conn: &Connection) -> CoreResult<HashSet<Uuid>> {
    let mut stmt = conn.prepare(
        "SELECT id, parent_tag_id, status
         FROM tags
         WHERE deleted_at IS NULL",
    )?;
    let raw: Vec<(String, Option<String>, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;

    let mut parent_by_id: HashMap<Uuid, Option<Uuid>> = HashMap::with_capacity(raw.len());
    let mut direct_on_hold: HashSet<Uuid> = HashSet::new();
    for (id_str, parent_str, status_str) in raw {
        let id = parse_uuid_col(id_str, "tags.id")?;
        let parent = parse_opt_uuid_col(parent_str, "tags.parent_tag_id")?;
        let status =
            TagStatus::from_str(&status_str).map_err(|err| CoreError::Storage(err.to_string()))?;
        parent_by_id.insert(id, parent);
        if status == TagStatus::OnHold {
            direct_on_hold.insert(id);
        }
    }

    if direct_on_hold.is_empty() {
        return Ok(direct_on_hold);
    }

    let mut effective = direct_on_hold.clone();
    for &tag_id in parent_by_id.keys() {
        if effective.contains(&tag_id) {
            continue;
        }
        let mut visited = HashSet::from([tag_id]);
        let mut cursor = parent_by_id.get(&tag_id).copied().flatten();
        while let Some(anc_id) = cursor {
            if !visited.insert(anc_id) {
                break;
            }
            if direct_on_hold.contains(&anc_id) {
                effective.insert(tag_id);
                break;
            }
            cursor = parent_by_id.get(&anc_id).copied().flatten();
        }
    }

    Ok(effective)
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
                tg.children_mutually_exclusive,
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
                    row.get::<_, i64>(6)?,
                    row.get::<_, String>(7)?,
                    row.get::<_, String>(8)?,
                    row.get::<_, Option<String>>(9)?,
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

type RawProjectInheritRow = (
    String,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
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
            "SELECT id, title, project_type, status, defer_at, planned_at, due_at, flagged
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
                    row.get(6)?,
                    row.get(7)?,
                ))
            })?
            .collect::<rusqlite::Result<_>>()?;

        for (
            id_str,
            title,
            project_type_raw,
            status_raw,
            defer_raw,
            planned_raw,
            due_raw,
            flagged_i64,
        ) in raw_rows
        {
            let pid = parse_uuid_col(id_str, "projects.id")?;
            let project_type = ProjectType::from_str(&project_type_raw)
                .map_err(|err| CoreError::Storage(err.to_string()))?;
            let status = ProjectStatus::from_str(&status_raw)
                .map_err(|err| CoreError::Storage(err.to_string()))?;
            map.insert(
                pid,
                ProjectInheritInfo {
                    title,
                    project_type,
                    status,
                    defer_at: parse_opt_local_dt_col(defer_raw, "projects.defer_at")?,
                    planned_at: parse_opt_local_dt_col(planned_raw, "projects.planned_at")?,
                    due_at: parse_opt_local_dt_col(due_raw, "projects.due_at")?,
                    flagged: parse_bool_col(flagged_i64, "projects.flagged")?,
                },
            );
        }
    }
    Ok(map)
}

#[cfg(test)]
mod opt22_repeat_storage_tests {
    use chrono::NaiveDate;

    use crate::RepeatEndCondition;
    use crate::domain::{
        RepeatAnchor, RepeatRule, RepeatUnit, TaskLifecycleStatus, normalize_defer_at,
        normalize_due_at,
    };
    use crate::storage::{CreateTaskInput, Storage, TaskCompletionUndoSnapshot};

    #[test]
    fn opt22_complete_task_stops_at_remaining_zero_and_advances_planned_at_with_undo() {
        let mut storage = Storage::open_in_memory().unwrap();
        let now1 = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let rule = RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1)
            .unwrap()
            .with_end_condition(Some(RepeatEndCondition::RemainingOccurrences(2)));

        let task1 = storage
            .create_task(CreateTaskInput {
                title: "每日同步计划与截止".to_string(),
                defer_at: Some(normalize_defer_at("2026-12-08T08:00").unwrap()),
                planned_at: Some(normalize_defer_at("2026-12-08T10:00").unwrap()),
                due_at: Some(normalize_due_at("2026-12-08T18:00").unwrap()),
                repeat_rule: Some(rule),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let before1 = storage.capture_task_snapshot(task1.id).unwrap().unwrap();
        let res1 = storage
            .set_task_status_at(task1.id, TaskLifecycleStatus::Completed, now1)
            .unwrap();
        let spawned = res1
            .spawned_next_task
            .expect("RemainingOccurrences(2) must spawn 2nd occurrence");
        assert_eq!(
            spawned.task.planned_at.as_ref().map(|d| d.as_str()),
            Some("2026-12-09T10:00"),
            "planned_at must advance synchronously with due_at"
        );
        assert_eq!(
            spawned.task.repeat_rule.as_ref().unwrap().end_condition,
            Some(RepeatEndCondition::RemainingOccurrences(1))
        );

        // Verify Undo & Redo compatibility with planned_at + end_condition.
        let after1 = storage.capture_task_snapshot(task1.id).unwrap().unwrap();
        let spawned_snap = storage
            .capture_task_snapshot(spawned.task.id)
            .unwrap()
            .unwrap();
        let snap = TaskCompletionUndoSnapshot {
            before_task: before1,
            after_task: after1,
            spawned_next_task: Some(spawned_snap),
            auto_completed_project_before: None,
            auto_completed_project_after: None,
        };
        let undo_out = storage.undo_task_completion(&snap).unwrap();
        assert_eq!(undo_out.cleaned_spawned_task_id, Some(spawned.task.id));
        let redo_out = storage.redo_task_completion(&snap).unwrap();
        assert_eq!(redo_out.restored_spawned_task_id, Some(spawned.task.id));

        // Completing the 2nd (last) occurrence decrements 1 -> 0 and stops spawning.
        let now2 = NaiveDate::from_ymd_opt(2026, 12, 9)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let res2 = storage
            .set_task_status_at(spawned.task.id, TaskLifecycleStatus::Completed, now2)
            .unwrap();
        assert!(
            res2.spawned_next_task.is_none(),
            "final occurrence must not spawn a 3rd task"
        );
    }

    #[test]
    fn opt22_complete_task_until_date_and_catch_up_false_end_to_end() {
        let mut storage = Storage::open_in_memory().unwrap();
        let until = NaiveDate::from_ymd_opt(2026, 12, 3).unwrap();
        let rule = RepeatRule::new(RepeatAnchor::FixedSchedule, RepeatUnit::Days, 1)
            .unwrap()
            .with_catch_up_automatically(false)
            .with_end_condition(Some(RepeatEndCondition::UntilDate(until)));

        let task = storage
            .create_task(CreateTaskInput {
                title: "逐期补完到 12 月 3 日".to_string(),
                due_at: Some(normalize_due_at("2026-12-01T18:00").unwrap()),
                repeat_rule: Some(rule),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // Completing on Dec 10 with catch_up_automatically=false steps Dec 1 -> Dec 2 -> Dec 3 -> stop!
        let now_late = NaiveDate::from_ymd_opt(2026, 12, 10)
            .unwrap()
            .and_hms_opt(15, 0, 0)
            .unwrap();
        let r1 = storage
            .set_task_status_at(task.id, TaskLifecycleStatus::Completed, now_late)
            .unwrap();
        let t2 = r1.spawned_next_task.expect("Dec 2 <= Dec 3 must spawn");
        assert_eq!(
            t2.task.due_at.as_ref().map(|d| d.as_str()),
            Some("2026-12-02T18:00")
        );

        let r2 = storage
            .set_task_status_at(t2.task.id, TaskLifecycleStatus::Completed, now_late)
            .unwrap();
        let t3 = r2.spawned_next_task.expect("Dec 3 <= Dec 3 must spawn");
        assert_eq!(
            t3.task.due_at.as_ref().map(|d| d.as_str()),
            Some("2026-12-03T18:00")
        );

        let r3 = storage
            .set_task_status_at(t3.task.id, TaskLifecycleStatus::Completed, now_late)
            .unwrap();
        assert!(
            r3.spawned_next_task.is_none(),
            "Dec 4 > UntilDate Dec 3 must stop spawning"
        );
    }
}
