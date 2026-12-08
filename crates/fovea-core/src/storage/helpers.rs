//! Internal storage helpers shared across entity repositories.

use std::collections::HashSet;
use std::str::FromStr;

use rusqlite::{Connection, ErrorCode, OptionalExtension, Transaction, ffi, params_from_iter};
use uuid::Uuid;

use crate::domain::{
    FloatingLocalDateTime, Folder, OrderMode, Project, ProjectStatus, ProjectType, RepeatRule, Tag,
    TagStatus, Task, TaskTag, UtcTimestamp, generate_n_sort_keys_between, sort_key_between,
};
use crate::error::{CoreError, CoreResult};
use crate::storage::InsertPosition;

/// Safe chunk size for SQLite `IN (?1, ?2, ...)` parameter lists.
pub(crate) const SQL_IN_CHUNK_SIZE: usize = 500;

/// Maximum permitted nesting depth (1-based: root is level 1, deepest allowed node is level 32)
/// across folders, tags, and subtasks.
pub const MAX_HIERARCHY_DEPTH: usize = 32;

/// Minimal sibling metadata needed for deterministic fractional sort-key calculation.
#[derive(Debug, Clone)]
pub(crate) struct SiblingEntry {
    pub id: Uuid,
    pub sort_key: String,
    pub modified_at: UtcTimestamp,
}

/// Resulting update plan produced by [`plan_sibling_reorder`].
#[derive(Debug, Clone)]
pub(crate) enum ReorderPlan {
    /// Normal O(1) path: update only the moved row's `sort_key`.
    Single { new_key: String },
    /// Fallback when neighboring siblings share an identical or non-canonical `sort_key`:
    /// reassign canonical keys to the ordered sibling group atomically.
    Rebalance(Vec<(Uuid, String)>),
}

pub(crate) fn normalize_title(raw: &str, entity: &str) -> CoreResult<String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Validation(format!(
            "{entity} title must not be empty"
        )));
    }
    Ok(trimmed.to_string())
}

pub(crate) fn normalize_optional_note(raw: Option<String>) -> Option<String> {
    raw.filter(|s| !s.is_empty())
}

pub(crate) fn advance_from_max(timestamps: impl IntoIterator<Item = UtcTimestamp>) -> UtcTimestamp {
    match timestamps.into_iter().max() {
        Some(latest) => latest.advance_monotonically(),
        None => UtcTimestamp::now(),
    }
}

pub(crate) fn is_unique_constraint_violation(err: &rusqlite::Error) -> bool {
    matches!(
        err,
        rusqlite::Error::SqliteFailure(sqlite_err, _)
            if sqlite_err.code == ErrorCode::ConstraintViolation
                && sqlite_err.extended_code == ffi::SQLITE_CONSTRAINT_UNIQUE
    )
}

pub(crate) fn sql_placeholders(count: usize, start_index: usize) -> String {
    (start_index..start_index + count)
        .map(|i| format!("?{i}"))
        .collect::<Vec<_>>()
        .join(", ")
}

/// Computes a `sort_key` for inserting a new item at the front or back of `siblings`.
pub(crate) fn compute_insert_sort_key(
    siblings: &[SiblingEntry],
    position: InsertPosition,
) -> CoreResult<String> {
    if siblings.is_empty() {
        return sort_key_between(None, None);
    }

    match position {
        InsertPosition::Back => {
            let last_key = siblings.last().map(|s| s.sort_key.as_str());
            sort_key_between(last_key, None)
        }
        InsertPosition::Front => {
            let first_key = siblings.first().map(|s| s.sort_key.as_str());
            sort_key_between(None, first_key)
        }
    }
}

/// Plans how to move `target_id` relative to optional `prev_id` and `next_id` siblings
/// within an ordered sibling slice (`ORDER BY sort_key ASC, created_at ASC, id ASC`).
pub(crate) fn plan_sibling_reorder(
    siblings: &[SiblingEntry],
    target_id: Uuid,
    prev_id: Option<Uuid>,
    next_id: Option<Uuid>,
) -> CoreResult<ReorderPlan> {
    if prev_id == Some(target_id) || next_id == Some(target_id) {
        return Err(CoreError::Validation(
            "reorder neighbors must not reference the item being moved".to_string(),
        ));
    }
    if prev_id.is_some() && prev_id == next_id {
        return Err(CoreError::Validation(
            "prev_id and next_id must not be identical".to_string(),
        ));
    }
    if !siblings.iter().any(|s| s.id == target_id) {
        return Err(CoreError::NotFound(format!("entity '{target_id}'")));
    }

    let others: Vec<&SiblingEntry> = siblings.iter().filter(|s| s.id != target_id).collect();

    let prev_idx = match prev_id {
        Some(pid) => Some(others.iter().position(|s| s.id == pid).ok_or_else(|| {
            CoreError::Validation(format!(
                "prev_id '{pid}' is not an active sibling in the same container"
            ))
        })?),
        None => None,
    };

    let next_idx = match next_id {
        Some(nid) => Some(others.iter().position(|s| s.id == nid).ok_or_else(|| {
            CoreError::Validation(format!(
                "next_id '{nid}' is not an active sibling in the same container"
            ))
        })?),
        None => None,
    };

    let (lower_entry, upper_entry, insert_idx) = match (prev_idx, next_idx) {
        (Some(pi), Some(ni)) => {
            if pi >= ni {
                return Err(CoreError::Validation(
                    "prev_id must precede next_id in current sibling order".to_string(),
                ));
            }
            (Some(others[pi]), Some(others[ni]), pi + 1)
        }
        (Some(pi), None) => (Some(others[pi]), others.get(pi + 1).copied(), pi + 1),
        (None, Some(ni)) => (
            if ni > 0 { Some(others[ni - 1]) } else { None },
            Some(others[ni]),
            ni,
        ),
        (None, None) => (others.last().copied(), None, others.len()),
    };

    let lower_key = lower_entry.map(|s| s.sort_key.as_str());
    let upper_key = upper_entry.map(|s| s.sort_key.as_str());

    if let Ok(new_key) = sort_key_between(lower_key, upper_key) {
        return Ok(ReorderPlan::Single { new_key });
    }

    // Neighbor keys were identical (e.g. merged tie) or non-canonical; rebalance cleanly.
    let mut ordered_ids: Vec<Uuid> = others.iter().map(|s| s.id).collect();
    ordered_ids.insert(insert_idx, target_id);
    let fresh_keys = generate_n_sort_keys_between(None, None, ordered_ids.len())?;
    Ok(ReorderPlan::Rebalance(
        ordered_ids.into_iter().zip(fresh_keys).collect(),
    ))
}

/// Walks upward from `candidate_parent_id` using cycle-safe visited tracking (with no
/// artificial depth truncation), verifying no cycle is formed with `moving_entity_id` and
/// returning the 1-based chain depth of `candidate_parent_id` (a root node has depth `1`).
pub(crate) fn measure_ancestor_chain_depth<F>(
    entity_name: &str,
    moving_entity_id: Option<Uuid>,
    candidate_parent_id: Uuid,
    mut fetch_parent: F,
) -> CoreResult<usize>
where
    F: FnMut(Uuid) -> CoreResult<Option<Uuid>>,
{
    if moving_entity_id == Some(candidate_parent_id) {
        return Err(CoreError::Validation(format!(
            "{entity_name} cannot be its own parent"
        )));
    }

    let mut visited = HashSet::new();
    if let Some(id) = moving_entity_id {
        visited.insert(id);
    }
    let mut current = Some(candidate_parent_id);
    let mut chain_depth = 0usize;

    while let Some(node_id) = current {
        if moving_entity_id == Some(node_id) {
            return Err(CoreError::Validation(format!(
                "cannot move {entity_name} under one of its descendants (cycle detected)"
            )));
        }
        if !visited.insert(node_id) {
            return Err(CoreError::Storage(format!(
                "corrupted {entity_name} parent hierarchy cycle detected near '{node_id}'"
            )));
        }
        chain_depth += 1;
        current = fetch_parent(node_id)?;
    }

    Ok(chain_depth)
}

/// Computes the 1-based height of the active (non-soft-deleted) subtree rooted at `root_id`
/// via unbounded iterative BFS with cycle protection (`1` for a leaf node).
pub(crate) fn compute_active_subtree_height(
    tx: &Transaction<'_>,
    table: &str,
    parent_col: &str,
    root_id: Uuid,
) -> CoreResult<usize> {
    let mut visited: HashSet<Uuid> = HashSet::from([root_id]);
    let mut frontier: Vec<Uuid> = vec![root_id];
    let mut height = 1usize;

    while !frontier.is_empty() {
        let mut next_frontier = Vec::new();
        for chunk in frontier.chunks(SQL_IN_CHUNK_SIZE) {
            let placeholders = sql_placeholders(chunk.len(), 1);
            let sql = format!(
                "SELECT id
                 FROM {table}
                 WHERE deleted_at IS NULL AND {parent_col} IN ({placeholders})"
            );
            let mut stmt = tx.prepare(&sql)?;
            let params: Vec<String> = chunk.iter().map(Uuid::to_string).collect();
            let raw_ids: Vec<String> = stmt
                .query_map(params_from_iter(params.iter()), |row| row.get(0))?
                .collect::<rusqlite::Result<_>>()?;

            for raw_id in raw_ids {
                let child_uuid = parse_uuid_col(raw_id, &format!("{table}.id"))?;
                if visited.insert(child_uuid) {
                    next_frontier.push(child_uuid);
                }
            }
        }
        if !next_frontier.is_empty() {
            height += 1;
        }
        frontier = next_frontier;
    }

    Ok(height)
}

/// Validates that attaching a subtree of height `subtree_height` under a parent at
/// `parent_chain_depth` does not exceed [`MAX_HIERARCHY_DEPTH`].
pub(crate) fn ensure_hierarchy_depth_within_limit(
    entity_name: &str,
    parent_chain_depth: usize,
    subtree_height: usize,
) -> CoreResult<()> {
    if parent_chain_depth.saturating_add(subtree_height) > MAX_HIERARCHY_DEPTH {
        return Err(CoreError::Validation(format!(
            "{entity_name} hierarchy depth exceeds maximum of {MAX_HIERARCHY_DEPTH} levels"
        )));
    }
    Ok(())
}

// ---------------------------------------------------------------------------
// Column & entity row decoders
// ---------------------------------------------------------------------------

pub(crate) fn parse_uuid_col(raw: String, col: &str) -> CoreResult<Uuid> {
    Uuid::parse_str(&raw).map_err(|err| {
        CoreError::Storage(format!("invalid UUID in column '{col}' ('{raw}'): {err}"))
    })
}

pub(crate) fn parse_opt_uuid_col(raw: Option<String>, col: &str) -> CoreResult<Option<Uuid>> {
    raw.map(|s| parse_uuid_col(s, col)).transpose()
}

pub(crate) fn parse_utc_col(raw: String, col: &str) -> CoreResult<UtcTimestamp> {
    UtcTimestamp::parse(&raw).map_err(|err| {
        CoreError::Storage(format!(
            "invalid UTC timestamp in column '{col}' ('{raw}'): {err}"
        ))
    })
}

pub(crate) fn parse_opt_utc_col(
    raw: Option<String>,
    col: &str,
) -> CoreResult<Option<UtcTimestamp>> {
    raw.map(|s| parse_utc_col(s, col)).transpose()
}

pub(crate) fn parse_opt_local_dt_col(
    raw: Option<String>,
    col: &str,
) -> CoreResult<Option<FloatingLocalDateTime>> {
    raw.map(|s| {
        FloatingLocalDateTime::parse_datetime(&s).map_err(|err| {
            CoreError::Storage(format!(
                "invalid floating local datetime in column '{col}' ('{s}'): {err}"
            ))
        })
    })
    .transpose()
}

pub(crate) fn parse_bool_col(raw: i64, col: &str) -> CoreResult<bool> {
    match raw {
        0 => Ok(false),
        1 => Ok(true),
        other => Err(CoreError::Storage(format!(
            "invalid boolean integer in column '{col}': {other}"
        ))),
    }
}

pub(crate) fn parse_opt_u32_col(raw: Option<i64>, col: &str) -> CoreResult<Option<u32>> {
    raw.map(|v| {
        u32::try_from(v).map_err(|_| {
            CoreError::Storage(format!("integer out of u32 range in column '{col}': {v}"))
        })
    })
    .transpose()
}

pub(crate) fn parse_u64_col(raw: i64, col: &str) -> CoreResult<u64> {
    u64::try_from(raw)
        .map_err(|_| CoreError::Storage(format!("negative count in column '{col}': {raw}")))
}

pub(crate) fn parse_opt_repeat_rule_col(
    raw: Option<String>,
    _col: &str,
) -> CoreResult<Option<RepeatRule>> {
    Ok(raw.and_then(|s| RepeatRule::from_persisted_lossy(&s)))
}

// Raw row tuple helpers so rusqlite errors and storage decode errors stay cleanly separated.

pub(crate) type RawFolderRow = (
    String,
    String,
    Option<String>,
    String,
    String,
    String,
    Option<String>,
);

pub(crate) fn extract_raw_folder_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawFolderRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

pub(crate) fn decode_folder(raw: RawFolderRow) -> CoreResult<Folder> {
    let (id, title, parent_folder_id, sort_key, created_at, modified_at, deleted_at) = raw;
    Ok(Folder {
        id: parse_uuid_col(id, "folders.id")?,
        title,
        parent_folder_id: parse_opt_uuid_col(parent_folder_id, "folders.parent_folder_id")?,
        sort_key,
        created_at: parse_utc_col(created_at, "folders.created_at")?,
        modified_at: parse_utc_col(modified_at, "folders.modified_at")?,
        deleted_at: parse_opt_utc_col(deleted_at, "folders.deleted_at")?,
    })
}

pub(crate) type RawProjectRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    i64,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
);

pub(crate) fn extract_raw_project_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawProjectRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
        row.get(14)?,
        row.get(15)?,
        row.get(16)?,
        row.get(17)?,
        row.get(18)?,
        row.get(19)?,
    ))
}

pub(crate) fn decode_project(raw: RawProjectRow) -> CoreResult<Project> {
    let (
        id,
        title,
        note,
        folder_id,
        sort_key,
        project_type,
        status,
        defer_at,
        planned_at,
        due_at,
        flagged,
        auto_complete,
        review_interval_days,
        last_reviewed_at,
        next_review_at,
        completed_at,
        dropped_at,
        created_at,
        modified_at,
        deleted_at,
    ) = raw;

    Ok(Project {
        id: parse_uuid_col(id, "projects.id")?,
        title,
        note,
        folder_id: parse_opt_uuid_col(folder_id, "projects.folder_id")?,
        sort_key,
        project_type: ProjectType::from_str(&project_type)
            .map_err(|err| CoreError::Storage(err.to_string()))?,
        status: ProjectStatus::from_str(&status)
            .map_err(|err| CoreError::Storage(err.to_string()))?,
        defer_at: parse_opt_local_dt_col(defer_at, "projects.defer_at")?,
        planned_at: parse_opt_local_dt_col(planned_at, "projects.planned_at")?,
        due_at: parse_opt_local_dt_col(due_at, "projects.due_at")?,
        flagged: parse_bool_col(flagged, "projects.flagged")?,
        auto_complete: parse_bool_col(auto_complete, "projects.auto_complete")?,
        review_interval_days: parse_opt_u32_col(
            review_interval_days,
            "projects.review_interval_days",
        )?,
        last_reviewed_at: parse_opt_utc_col(last_reviewed_at, "projects.last_reviewed_at")?,
        next_review_at: parse_opt_utc_col(next_review_at, "projects.next_review_at")?,
        completed_at: parse_opt_utc_col(completed_at, "projects.completed_at")?,
        dropped_at: parse_opt_utc_col(dropped_at, "projects.dropped_at")?,
        created_at: parse_utc_col(created_at, "projects.created_at")?,
        modified_at: parse_utc_col(modified_at, "projects.modified_at")?,
        deleted_at: parse_opt_utc_col(deleted_at, "projects.deleted_at")?,
    })
}

pub(crate) type RawTagRow = (
    String,
    String,
    String,
    Option<String>,
    String,
    i64,
    String,
    String,
    Option<String>,
);

pub(crate) fn extract_raw_tag_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawTagRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
    ))
}

pub(crate) fn decode_tag(raw: RawTagRow) -> CoreResult<Tag> {
    let (
        id,
        title,
        sort_key,
        parent_tag_id,
        status,
        children_mutually_exclusive,
        created_at,
        modified_at,
        deleted_at,
    ) = raw;
    Ok(Tag {
        id: parse_uuid_col(id, "tags.id")?,
        title,
        sort_key,
        parent_tag_id: parse_opt_uuid_col(parent_tag_id, "tags.parent_tag_id")?,
        status: TagStatus::from_str(&status).map_err(|err| CoreError::Storage(err.to_string()))?,
        children_mutually_exclusive: parse_bool_col(
            children_mutually_exclusive,
            "tags.children_mutually_exclusive",
        )?,
        created_at: parse_utc_col(created_at, "tags.created_at")?,
        modified_at: parse_utc_col(modified_at, "tags.modified_at")?,
        deleted_at: parse_opt_utc_col(deleted_at, "tags.deleted_at")?,
    })
}

pub(crate) type RawTaskTagRow = (
    String,
    String,
    String,
    String,
    String,
    String,
    Option<String>,
);

pub(crate) fn extract_raw_task_tag_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawTaskTagRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
    ))
}

pub(crate) fn decode_task_tag(raw: RawTaskTagRow) -> CoreResult<TaskTag> {
    let (id, task_id, tag_id, sort_key, created_at, modified_at, deleted_at) = raw;
    Ok(TaskTag {
        id: parse_uuid_col(id, "task_tags.id")?,
        task_id: parse_uuid_col(task_id, "task_tags.task_id")?,
        tag_id: parse_uuid_col(tag_id, "task_tags.tag_id")?,
        sort_key,
        created_at: parse_utc_col(created_at, "task_tags.created_at")?,
        modified_at: parse_utc_col(modified_at, "task_tags.modified_at")?,
        deleted_at: parse_opt_utc_col(deleted_at, "task_tags.deleted_at")?,
    })
}

pub(crate) type RawTaskRow = (
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
    Option<String>,
    i64,
    Option<i64>,
    Option<String>,
    Option<String>,
    Option<String>,
    Option<String>,
    String,
    String,
    Option<String>,
);

pub(crate) fn extract_raw_task_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawTaskRow> {
    Ok((
        row.get(0)?,
        row.get(1)?,
        row.get(2)?,
        row.get(3)?,
        row.get(4)?,
        row.get(5)?,
        row.get(6)?,
        row.get(7)?,
        row.get(8)?,
        row.get(9)?,
        row.get(10)?,
        row.get(11)?,
        row.get(12)?,
        row.get(13)?,
        row.get(14)?,
        row.get(15)?,
        row.get(16)?,
        row.get(17)?,
        row.get(18)?,
    ))
}

pub(crate) fn decode_task(raw: RawTaskRow) -> CoreResult<Task> {
    let (
        id,
        title,
        note,
        project_id,
        parent_task_id,
        order_mode,
        sort_key,
        defer_at,
        planned_at,
        due_at,
        flagged,
        estimated_minutes,
        repeat_rule,
        notification_offsets_json,
        completed_at,
        dropped_at,
        created_at,
        modified_at,
        deleted_at,
    ) = raw;

    Ok(Task {
        id: parse_uuid_col(id, "tasks.id")?,
        title,
        note,
        project_id: parse_opt_uuid_col(project_id, "tasks.project_id")?,
        parent_task_id: parse_opt_uuid_col(parent_task_id, "tasks.parent_task_id")?,
        order_mode: OrderMode::from_str(&order_mode)
            .map_err(|err| CoreError::Storage(err.to_string()))?,
        sort_key,
        defer_at: parse_opt_local_dt_col(defer_at, "tasks.defer_at")?,
        planned_at: parse_opt_local_dt_col(planned_at, "tasks.planned_at")?,
        due_at: parse_opt_local_dt_col(due_at, "tasks.due_at")?,
        flagged: parse_bool_col(flagged, "tasks.flagged")?,
        estimated_minutes: parse_opt_u32_col(estimated_minutes, "tasks.estimated_minutes")?,
        repeat_rule: parse_opt_repeat_rule_col(repeat_rule, "tasks.repeat_rule")?,
        notification_offsets_json,
        completed_at: parse_opt_utc_col(completed_at, "tasks.completed_at")?,
        dropped_at: parse_opt_utc_col(dropped_at, "tasks.dropped_at")?,
        created_at: parse_utc_col(created_at, "tasks.created_at")?,
        modified_at: parse_utc_col(modified_at, "tasks.modified_at")?,
        deleted_at: parse_opt_utc_col(deleted_at, "tasks.deleted_at")?,
    })
}

pub(crate) fn query_active_entity_exists(
    conn: &Connection,
    table: &str,
    id: Uuid,
) -> CoreResult<bool> {
    let sql = format!("SELECT 1 FROM {table} WHERE id = ?1 AND deleted_at IS NULL LIMIT 1");
    let found: Option<i64> = conn
        .query_row(&sql, [id.to_string()], |row| row.get(0))
        .optional()?;
    Ok(found.is_some())
}

/// Loads active sibling metadata for a single-column nullable parent key (e.g., `parent_folder_id`,
/// `folder_id`, `parent_tag_id`).
pub(crate) fn load_single_parent_siblings(
    tx: &Transaction<'_>,
    table: &str,
    parent_col: &str,
    parent_id: Option<Uuid>,
) -> CoreResult<Vec<SiblingEntry>> {
    let sql = format!(
        "SELECT id, sort_key, modified_at
         FROM {table}
         WHERE deleted_at IS NULL AND {parent_col} IS ?1
         ORDER BY sort_key ASC, created_at ASC, id ASC"
    );
    let parent_str = parent_id.map(|id| id.to_string());
    let mut stmt = tx.prepare(&sql)?;
    let raw_rows: Vec<(String, String, String)> = stmt
        .query_map([parent_str], |row| {
            Ok((row.get(0)?, row.get(1)?, row.get(2)?))
        })?
        .collect::<rusqlite::Result<_>>()?;

    raw_rows
        .into_iter()
        .map(|(id, sort_key, modified_at)| {
            Ok(SiblingEntry {
                id: parse_uuid_col(id, "id")?,
                sort_key,
                modified_at: parse_utc_col(modified_at, "modified_at")?,
            })
        })
        .collect()
}

/// Applies a [`ReorderPlan`] to `table`, strictly advancing `modified_at` on every modified row.
pub(crate) fn apply_reorder_plan(
    tx: &Transaction<'_>,
    table: &str,
    siblings: &[SiblingEntry],
    target_id: Uuid,
    plan: ReorderPlan,
) -> CoreResult<()> {
    let sql = format!("UPDATE {table} SET sort_key = ?1, modified_at = ?2 WHERE id = ?3");
    match plan {
        ReorderPlan::Single { new_key } => {
            let current_modified = siblings
                .iter()
                .find(|s| s.id == target_id)
                .map(|s| s.modified_at.clone())
                .ok_or_else(|| CoreError::NotFound(format!("entity '{target_id}'")))?;
            let next_ts = current_modified.advance_monotonically();
            tx.execute(&sql, (new_key, next_ts.as_str(), target_id.to_string()))?;
        }
        ReorderPlan::Rebalance(pairs) => {
            let next_ts = advance_from_max(siblings.iter().map(|s| s.modified_at.clone()));
            for (row_id, new_key) in pairs {
                tx.execute(&sql, (new_key, next_ts.as_str(), row_id.to_string()))?;
            }
        }
    }
    Ok(())
}
