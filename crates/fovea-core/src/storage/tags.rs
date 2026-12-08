//! Tag and task-tag association repository operations (`tags` & `task_tags` tables).

use std::collections::{HashMap, HashSet};

use rusqlite::{Connection, OptionalExtension, Transaction, TransactionBehavior};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{
    Tag, TagStatus, TagSummary, TaskTag, UtcTimestamp, generate_n_sort_keys_between,
    sort_key_between,
};
use crate::error::{CoreError, CoreResult};
use crate::storage::helpers::{
    advance_from_max, apply_reorder_plan, compute_active_subtree_height, compute_insert_sort_key,
    decode_tag, decode_task_tag, ensure_hierarchy_depth_within_limit, extract_raw_tag_row,
    extract_raw_task_tag_row, is_unique_constraint_violation, load_single_parent_siblings,
    measure_ancestor_chain_depth, normalize_title, parse_opt_uuid_col, parse_u64_col,
    parse_utc_col, parse_uuid_col, plan_sibling_reorder, query_active_entity_exists,
};
use crate::storage::{EntityId, InsertPosition, Storage};

/// Input payload for creating a new tag.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateTagInput {
    pub title: String,
    pub parent_tag_id: Option<Uuid>,
    pub status: TagStatus,
    /// When `true`, direct child tags under this tag form a mutually exclusive group (`OPT-20`).
    #[serde(default)]
    pub children_mutually_exclusive: bool,
    pub position: InsertPosition,
}

/// Partial update payload for modifying an existing active tag.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateTagInput {
    pub title: Option<String>,
    /// `None` = unchanged, `Some(None)` = promote to root, `Some(Some(id))` = nest under tag `id`.
    pub parent_tag_id: Option<Option<Uuid>>,
    pub status: Option<TagStatus>,
    #[serde(default)]
    pub children_mutually_exclusive: Option<bool>,
}

impl Storage {
    /// Creates a new active tag after trimming whitespace and validating non-empty uniqueness.
    ///
    /// Leverages SQLite's partial unique index `idx_tags_active_title_unique` so soft-deleted
    /// tags can be recreated with the same title while active duplicates return a friendly
    /// [`CoreError::Validation`] error.
    pub fn create_tag(&mut self, input: CreateTagInput) -> CoreResult<Tag> {
        let tx = self.conn.transaction()?;
        let tag = create_tag_in_tx(&tx, input)?;
        tx.commit()?;
        Ok(tag)
    }

    /// Atomically creates a new active tag and attaches it to an active task inside a single
    /// `IMMEDIATE` SQLite transaction.
    ///
    /// Verifies the target task exists and is not soft-deleted before inserting the tag, runs the
    /// exact same normalization, uniqueness, parent existence, [`MAX_HIERARCHY_DEPTH`], and
    /// fractional `sort_key` rules as [`Storage::create_tag`], and creates the `task_tags` link.
    /// Any failure rolls back the entire transaction so zero orphan tags remain in SQLite.
    ///
    /// [`MAX_HIERARCHY_DEPTH`]: crate::storage::MAX_HIERARCHY_DEPTH
    pub fn create_and_attach_tag_to_task(
        &mut self,
        task_id: impl EntityId,
        input: CreateTagInput,
    ) -> CoreResult<Tag> {
        let task_uuid = task_id.parse_uuid()?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        if !query_active_entity_exists(&tx, "tasks", task_uuid)? {
            return Err(CoreError::NotFound(format!("task '{task_uuid}'")));
        }

        let tag = create_tag_in_tx(&tx, input)?;

        let last_sort_key = load_last_task_tag_sort_key(&tx, task_uuid)?;
        let link_sort_key = sort_key_between(last_sort_key.as_deref(), None)?;
        let _ = attach_or_restore_task_tag(&tx, task_uuid, tag.id, &link_sort_key)?;
        touch_task_modified_at(&tx, task_uuid)?;

        tx.commit()?;
        Ok(tag)
    }

    /// Atomically finds an existing active tag with `title` (or creates one if absent, including
    /// when a previous tag with the same title was soft-deleted by another connection) and
    /// attaches it to an active task inside a single `IMMEDIATE` SQLite transaction.
    ///
    /// - Verifies `task_id` exists and is not soft-deleted first (returning [`CoreError::NotFound`]
    ///   without creating any tag if the task was deleted concurrently).
    /// - If an active tag with the normalized `title` already exists (even if inserted concurrently
    ///   by another connection), reuses and idempotently attaches it (restoring any soft-deleted
    ///   `task_tags` tombstone if needed).
    /// - Otherwise creates the new tag (applying `parent_tag_id`, depth limit, and fractional
    ///   `sort_key` rules) and attaches it in the same transaction.
    pub fn ensure_and_attach_tag_to_task(
        &mut self,
        task_id: impl EntityId,
        title: &str,
        parent_tag_id: Option<Uuid>,
    ) -> CoreResult<Tag> {
        let task_uuid = task_id.parse_uuid()?;
        let normalized_title = normalize_title(title, "tag")?;
        let tx = self
            .conn
            .transaction_with_behavior(TransactionBehavior::Immediate)?;

        if !query_active_entity_exists(&tx, "tasks", task_uuid)? {
            return Err(CoreError::NotFound(format!("task '{task_uuid}'")));
        }

        let tag = if let Some(existing) = load_active_tag_by_title(&tx, &normalized_title)? {
            existing
        } else {
            create_tag_in_tx(
                &tx,
                CreateTagInput {
                    title: normalized_title,
                    parent_tag_id,
                    ..CreateTagInput::default()
                },
            )?
        };

        if load_active_task_tag(&tx, task_uuid, tag.id)?.is_none() {
            let last_sort_key = load_last_task_tag_sort_key(&tx, task_uuid)?;
            let link_sort_key = sort_key_between(last_sort_key.as_deref(), None)?;
            let _ = attach_or_restore_task_tag(&tx, task_uuid, tag.id, &link_sort_key)?;
            touch_task_modified_at(&tx, task_uuid)?;
        }

        tx.commit()?;
        Ok(tag)
    }

    /// Retrieves a non-soft-deleted tag by ID.
    pub fn get_tag(&self, id: impl EntityId) -> CoreResult<Option<Tag>> {
        let uuid = id.parse_uuid()?;
        load_active_tag(&self.conn, uuid)
    }

    /// Updates a non-soft-deleted tag's title, parent tag (with cycle detection), and/or
    /// status, strictly advancing `modified_at`.
    pub fn update_tag(&mut self, id: impl EntityId, input: UpdateTagInput) -> CoreResult<Tag> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_tag(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("tag '{uuid}'")))?;

        let new_title = match input.title {
            Some(raw) => normalize_title(&raw, "tag")?,
            None => existing.title.clone(),
        };

        let mut new_parent = existing.parent_tag_id;
        let mut new_sort_key = existing.sort_key.clone();

        if let Some(requested_parent) = input.parent_tag_id
            && requested_parent != existing.parent_tag_id
        {
            if let Some(pid) = requested_parent {
                if pid == uuid {
                    return Err(CoreError::Validation(
                        "tag cannot be its own parent".to_string(),
                    ));
                }
                if !query_active_entity_exists(&tx, "tags", pid)? {
                    return Err(CoreError::NotFound(format!("tag '{pid}'")));
                }
                let parent_depth =
                    measure_ancestor_chain_depth("tag", Some(uuid), pid, |node_id| {
                        fetch_active_tag_parent(&tx, node_id)
                    })?;
                let subtree_height =
                    compute_active_subtree_height(&tx, "tags", "parent_tag_id", uuid)?;
                ensure_hierarchy_depth_within_limit("tag", parent_depth, subtree_height)?;
            }

            let target_siblings =
                load_single_parent_siblings(&tx, "tags", "parent_tag_id", requested_parent)?;
            new_sort_key = compute_insert_sort_key(&target_siblings, InsertPosition::Back)?;
            new_parent = requested_parent;
        }

        let new_status = input.status.unwrap_or(existing.status);
        let new_children_mutually_exclusive = input
            .children_mutually_exclusive
            .unwrap_or(existing.children_mutually_exclusive);
        let next_modified = existing.modified_at.advance_monotonically();
        let parent_str = new_parent.map(|pid| pid.to_string());

        let update_res = tx.execute(
            "UPDATE tags
             SET title = ?1,
                 sort_key = ?2,
                 parent_tag_id = ?3,
                 status = ?4,
                 children_mutually_exclusive = ?5,
                 modified_at = ?6
             WHERE id = ?7",
            (
                &new_title,
                &new_sort_key,
                parent_str.as_deref(),
                new_status.as_str(),
                i64::from(new_children_mutually_exclusive),
                next_modified.as_str(),
                uuid.to_string(),
            ),
        );

        if let Err(err) = update_res {
            if is_unique_constraint_violation(&err) {
                return Err(CoreError::Validation(format!(
                    "tag '{new_title}' already exists"
                )));
            }
            return Err(CoreError::Database(err));
        }

        tx.commit()?;

        Ok(Tag {
            id: existing.id,
            title: new_title,
            sort_key: new_sort_key,
            parent_tag_id: new_parent,
            status: new_status,
            children_mutually_exclusive: new_children_mutually_exclusive,
            created_at: existing.created_at,
            modified_at: next_modified,
            deleted_at: None,
        })
    }

    /// Reorders an active tag among siblings sharing the same `parent_tag_id`.
    pub fn reorder_tag(
        &mut self,
        id: impl EntityId,
        prev_id: Option<Uuid>,
        next_id: Option<Uuid>,
    ) -> CoreResult<Tag> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_tag(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("tag '{uuid}'")))?;

        let siblings =
            load_single_parent_siblings(&tx, "tags", "parent_tag_id", existing.parent_tag_id)?;
        let plan = plan_sibling_reorder(&siblings, uuid, prev_id, next_id)?;
        apply_reorder_plan(&tx, "tags", &siblings, uuid, plan)?;

        let updated = load_active_tag(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("tag '{uuid}'")))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Soft-deletes a tag transactionally, promoting any active child tags up to its parent
    /// and soft-deleting all active `task_tags` rows referencing this tag while strictly
    /// advancing `modified_at`.
    pub fn soft_delete_tag(&mut self, id: impl EntityId) -> CoreResult<Tag> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_tag(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("tag '{uuid}'")))?;
        let promoted_parent = existing.parent_tag_id;
        let promoted_parent_str = promoted_parent.map(|pid| pid.to_string());

        let child_tags: Vec<(Uuid, UtcTimestamp)> = {
            let mut stmt = tx.prepare(
                "SELECT id, modified_at
                 FROM tags
                 WHERE parent_tag_id = ?1 AND deleted_at IS NULL
                 ORDER BY sort_key ASC, created_at ASC, id ASC",
            )?;
            let raw: Vec<(String, String)> = stmt
                .query_map([uuid.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            raw.into_iter()
                .map(|(cid, cmod)| {
                    Ok((
                        parse_uuid_col(cid, "tags.id")?,
                        parse_utc_col(cmod, "tags.modified_at")?,
                    ))
                })
                .collect::<CoreResult<_>>()?
        };

        let link_rows: Vec<(Uuid, UtcTimestamp)> = {
            let mut stmt = tx.prepare(
                "SELECT id, modified_at
                 FROM task_tags
                 WHERE tag_id = ?1 AND deleted_at IS NULL",
            )?;
            let raw: Vec<(String, String)> = stmt
                .query_map([uuid.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            raw.into_iter()
                .map(|(lid, lmod)| {
                    Ok((
                        parse_uuid_col(lid, "task_tags.id")?,
                        parse_utc_col(lmod, "task_tags.modified_at")?,
                    ))
                })
                .collect::<CoreResult<_>>()?
        };

        let commit_ts = advance_from_max(
            std::iter::once(existing.modified_at.clone())
                .chain(child_tags.iter().map(|(_, m)| m.clone()))
                .chain(link_rows.iter().map(|(_, m)| m.clone())),
        );

        if !child_tags.is_empty() {
            let target_siblings =
                load_single_parent_siblings(&tx, "tags", "parent_tag_id", promoted_parent)?;
            let last_key = target_siblings
                .iter()
                .rfind(|s| s.id != uuid)
                .map(|s| s.sort_key.as_str());
            let new_keys = generate_n_sort_keys_between(last_key, None, child_tags.len())?;

            for ((child_id, _), new_key) in child_tags.into_iter().zip(new_keys) {
                tx.execute(
                    "UPDATE tags
                     SET parent_tag_id = ?1, sort_key = ?2, modified_at = ?3
                     WHERE id = ?4",
                    (
                        promoted_parent_str.as_deref(),
                        &new_key,
                        commit_ts.as_str(),
                        child_id.to_string(),
                    ),
                )?;
            }
        }

        for (link_id, _) in link_rows {
            tx.execute(
                "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
                (commit_ts.as_str(), link_id.to_string()),
            )?;
        }

        tx.execute(
            "UPDATE tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
            (commit_ts.as_str(), uuid.to_string()),
        )?;

        tx.commit()?;

        Ok(Tag {
            deleted_at: Some(commit_ts.clone()),
            modified_at: commit_ts,
            ..existing
        })
    }

    /// Lists non-deleted tags with their active remaining task counts in a single zero-N+1 query,
    /// deterministically ordered by `sort_key ASC, created_at ASC, id ASC`.
    pub fn list_tags(&self, include_on_hold: bool) -> CoreResult<Vec<TagSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT
                tg.id, tg.title, tg.sort_key, tg.parent_tag_id, tg.status,
                tg.children_mutually_exclusive,
                tg.created_at, tg.modified_at, tg.deleted_at,
                COUNT(t.id) AS active_task_count
             FROM tags tg
             LEFT JOIN task_tags tt
               ON tt.tag_id = tg.id
              AND tt.deleted_at IS NULL
             LEFT JOIN tasks t
               ON t.id = tt.task_id
              AND t.deleted_at IS NULL
              AND t.completed_at IS NULL
              AND t.dropped_at IS NULL
             WHERE tg.deleted_at IS NULL
               AND (?1 = 1 OR tg.status = 'active')
             GROUP BY tg.id
             ORDER BY tg.sort_key ASC, tg.created_at ASC, tg.id ASC",
        )?;

        let raw_rows = stmt
            .query_map([i64::from(include_on_hold)], |row| {
                let raw_tag = extract_raw_tag_row(row)?;
                let count: i64 = row.get(9)?;
                Ok((raw_tag, count))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        raw_rows
            .into_iter()
            .map(|(raw_tag, count)| {
                Ok(TagSummary {
                    tag: decode_tag(raw_tag)?,
                    active_task_count: parse_u64_col(count, "active_task_count")?,
                })
            })
            .collect()
    }

    /// Attaches an active tag to an active task.
    ///
    /// - If already actively attached, returns the existing [`TaskTag`] idempotently.
    /// - If a soft-deleted association exists for `(task_id, tag_id)`, restores that row
    ///   (`deleted_at = NULL`), updates its `sort_key`, and monotonically advances `modified_at`.
    /// - Otherwise inserts a new UUID v4 `task_tags` row.
    pub fn add_task_tag(
        &mut self,
        task_id: impl EntityId,
        tag_id: impl EntityId,
    ) -> CoreResult<TaskTag> {
        let task_uuid = task_id.parse_uuid()?;
        let tag_uuid = tag_id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        if !query_active_entity_exists(&tx, "tasks", task_uuid)? {
            return Err(CoreError::NotFound(format!("task '{task_uuid}'")));
        }
        if !query_active_entity_exists(&tx, "tags", tag_uuid)? {
            return Err(CoreError::NotFound(format!("tag '{tag_uuid}'")));
        }

        // Idempotent when already attached.
        if let Some(existing) = load_active_task_tag(&tx, task_uuid, tag_uuid)? {
            tx.commit()?;
            return Ok(existing);
        }

        let last_sort_key = load_last_task_tag_sort_key(&tx, task_uuid)?;
        let new_sort_key = sort_key_between(last_sort_key.as_deref(), None)?;

        let result = attach_or_restore_task_tag(&tx, task_uuid, tag_uuid, &new_sort_key)?;
        touch_task_modified_at(&tx, task_uuid)?;
        tx.commit()?;
        Ok(result)
    }

    /// Soft-deletes an active `(task_id, tag_id)` association by writing `deleted_at` and
    /// advancing `modified_at` (never performs a physical `DELETE`).
    ///
    /// Returns `Ok(true)` if an active association was removed, or `Ok(false)` if it was not
    /// currently attached.
    pub fn remove_task_tag(
        &mut self,
        task_id: impl EntityId,
        tag_id: impl EntityId,
    ) -> CoreResult<bool> {
        let task_uuid = task_id.parse_uuid()?;
        let tag_uuid = tag_id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        if !query_active_entity_exists(&tx, "tasks", task_uuid)? {
            return Err(CoreError::NotFound(format!("task '{task_uuid}'")));
        }

        let Some(existing) = load_active_task_tag(&tx, task_uuid, tag_uuid)? else {
            tx.commit()?;
            return Ok(false);
        };

        let next_ts = existing.modified_at.advance_monotonically();
        tx.execute(
            "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
            (next_ts.as_str(), existing.id.to_string()),
        )?;
        touch_task_modified_at(&tx, task_uuid)?;

        tx.commit()?;
        Ok(true)
    }

    /// Atomically replaces the set (and display order) of tags attached to an active task.
    ///
    /// Removed tags are soft-deleted with advanced `modified_at`; previously soft-deleted
    /// pairs being re-added are restored with advanced `modified_at`; brand-new pairs receive
    /// fresh UUID v4 rows. Returns the resulting active tags in exact order.
    pub fn set_task_tags(
        &mut self,
        task_id: impl EntityId,
        tag_ids: &[Uuid],
    ) -> CoreResult<Vec<Tag>> {
        let task_uuid = task_id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        if !query_active_entity_exists(&tx, "tasks", task_uuid)? {
            return Err(CoreError::NotFound(format!("task '{task_uuid}'")));
        }

        // Deduplicate desired tag IDs while preserving caller order.
        let mut desired: Vec<Uuid> = Vec::with_capacity(tag_ids.len());
        let mut desired_set: HashSet<Uuid> = HashSet::with_capacity(tag_ids.len());
        for &tid in tag_ids {
            if desired_set.insert(tid) {
                desired.push(tid);
            }
        }

        // Validate every desired tag exists and is active before mutating anything.
        let mut tag_map: HashMap<Uuid, Tag> = HashMap::with_capacity(desired.len());
        for &tid in &desired {
            let tag = load_active_tag(&tx, tid)?
                .ok_or_else(|| CoreError::NotFound(format!("tag '{tid}'")))?;
            tag_map.insert(tid, tag);
        }

        // Load all currently active links for this task.
        let current_links = load_active_task_tags_for_task(&tx, task_uuid)?;
        let mut tags_mutated = false;

        // Soft-delete active links no longer in `desired`.
        let mut active_by_tag: HashMap<Uuid, TaskTag> = HashMap::new();
        for link in current_links {
            if desired_set.contains(&link.tag_id) {
                active_by_tag.insert(link.tag_id, link);
            } else {
                let next_ts = link.modified_at.advance_monotonically();
                tx.execute(
                    "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
                    (next_ts.as_str(), link.id.to_string()),
                )?;
                tags_mutated = true;
            }
        }

        // Align active links to exact desired order, restoring tombstones or inserting new rows.
        let target_keys = generate_n_sort_keys_between(None, None, desired.len())?;
        for (&tid, target_key) in desired.iter().zip(target_keys.iter()) {
            if let Some(existing) = active_by_tag.get(&tid) {
                if existing.sort_key != *target_key {
                    let next_ts = existing.modified_at.advance_monotonically();
                    tx.execute(
                        "UPDATE task_tags SET sort_key = ?1, modified_at = ?2 WHERE id = ?3",
                        (target_key, next_ts.as_str(), existing.id.to_string()),
                    )?;
                    tags_mutated = true;
                }
            } else {
                let _ = attach_or_restore_task_tag(&tx, task_uuid, tid, target_key)?;
                tags_mutated = true;
            }
        }

        if tags_mutated {
            touch_task_modified_at(&tx, task_uuid)?;
        }

        tx.commit()?;

        Ok(desired
            .into_iter()
            .filter_map(|tid| tag_map.remove(&tid))
            .collect())
    }
}

/// Shared transactional implementation for creating a new active tag.
fn create_tag_in_tx(tx: &Transaction<'_>, input: CreateTagInput) -> CoreResult<Tag> {
    let title = normalize_title(&input.title, "tag")?;

    if let Some(parent_id) = input.parent_tag_id {
        if !query_active_entity_exists(tx, "tags", parent_id)? {
            return Err(CoreError::NotFound(format!("tag '{parent_id}'")));
        }
        let parent_depth = measure_ancestor_chain_depth("tag", None, parent_id, |node_id| {
            fetch_active_tag_parent(tx, node_id)
        })?;
        ensure_hierarchy_depth_within_limit("tag", parent_depth, 1)?;
    }

    let siblings = load_single_parent_siblings(tx, "tags", "parent_tag_id", input.parent_tag_id)?;
    let sort_key = compute_insert_sort_key(&siblings, input.position)?;

    let id = Uuid::new_v4();
    let now = UtcTimestamp::now();
    let parent_str = input.parent_tag_id.map(|pid| pid.to_string());

    let insert_res = tx.execute(
        "INSERT INTO tags (
            id, title, sort_key, parent_tag_id, status,
            children_mutually_exclusive, created_at, modified_at
         ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8)",
        (
            id.to_string(),
            &title,
            &sort_key,
            parent_str.as_deref(),
            input.status.as_str(),
            i64::from(input.children_mutually_exclusive),
            now.as_str(),
            now.as_str(),
        ),
    );

    if let Err(err) = insert_res {
        if is_unique_constraint_violation(&err) {
            return Err(CoreError::Validation(format!(
                "tag '{title}' already exists"
            )));
        }
        return Err(CoreError::Database(err));
    }

    Ok(Tag {
        id,
        title,
        sort_key,
        parent_tag_id: input.parent_tag_id,
        status: input.status,
        children_mutually_exclusive: input.children_mutually_exclusive,
        created_at: now.clone(),
        modified_at: now,
        deleted_at: None,
    })
}

fn fetch_active_tag_parent(conn: &Connection, node_id: Uuid) -> CoreResult<Option<Uuid>> {
    let parent_raw: Option<Option<String>> = conn
        .query_row(
            "SELECT parent_tag_id FROM tags WHERE id = ?1 AND deleted_at IS NULL",
            [node_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    match parent_raw {
        Some(opt) => parse_opt_uuid_col(opt, "tags.parent_tag_id"),
        None => Ok(None),
    }
}

/// Strictly advances an active task's `modified_at` timestamp (by at least 1 ms even within the
/// same wall-clock millisecond) whenever user-initiated tag mutations modify the task's tag set.
fn touch_task_modified_at(tx: &Transaction<'_>, task_id: Uuid) -> CoreResult<()> {
    let current_raw: Option<String> = tx
        .query_row(
            "SELECT modified_at FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
            [task_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    if let Some(raw) = current_raw {
        let current = parse_utc_col(raw, "tasks.modified_at")?;
        let next_ts = current.advance_monotonically();
        tx.execute(
            "UPDATE tasks SET modified_at = ?1 WHERE id = ?2",
            (next_ts.as_str(), task_id.to_string()),
        )?;
    }
    Ok(())
}

/// Restores the most recently modified soft-deleted `(task_id, tag_id)` link if present,
/// or inserts a fresh UUID v4 link otherwise.
pub(crate) fn attach_or_restore_task_tag(
    tx: &Transaction<'_>,
    task_id: Uuid,
    tag_id: Uuid,
    sort_key: &str,
) -> CoreResult<TaskTag> {
    let tombstone = load_latest_deleted_task_tag(tx, task_id, tag_id)?;
    if let Some(old) = tombstone {
        let next_ts = old.modified_at.advance_monotonically();
        tx.execute(
            "UPDATE task_tags
             SET deleted_at = NULL, sort_key = ?1, modified_at = ?2
             WHERE id = ?3",
            (sort_key, next_ts.as_str(), old.id.to_string()),
        )?;
        return Ok(TaskTag {
            sort_key: sort_key.to_string(),
            modified_at: next_ts,
            deleted_at: None,
            ..old
        });
    }

    let id = Uuid::new_v4();
    let now = UtcTimestamp::now();
    tx.execute(
        "INSERT INTO task_tags (id, task_id, tag_id, sort_key, created_at, modified_at)
         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
        (
            id.to_string(),
            task_id.to_string(),
            tag_id.to_string(),
            sort_key,
            now.as_str(),
            now.as_str(),
        ),
    )?;

    Ok(TaskTag {
        id,
        task_id,
        tag_id,
        sort_key: sort_key.to_string(),
        created_at: now.clone(),
        modified_at: now,
        deleted_at: None,
    })
}

fn load_active_tag(conn: &Connection, id: Uuid) -> CoreResult<Option<Tag>> {
    let raw = conn
        .query_row(
            "SELECT id, title, sort_key, parent_tag_id, status, children_mutually_exclusive,
                    created_at, modified_at, deleted_at
             FROM tags
             WHERE id = ?1 AND deleted_at IS NULL",
            [id.to_string()],
            extract_raw_tag_row,
        )
        .optional()?;
    raw.map(decode_tag).transpose()
}

fn load_active_tag_by_title(conn: &Connection, title: &str) -> CoreResult<Option<Tag>> {
    let raw = conn
        .query_row(
            "SELECT id, title, sort_key, parent_tag_id, status, children_mutually_exclusive,
                    created_at, modified_at, deleted_at
             FROM tags
             WHERE title = ?1 AND deleted_at IS NULL",
            [title],
            extract_raw_tag_row,
        )
        .optional()?;
    raw.map(decode_tag).transpose()
}

fn load_active_task_tag(
    conn: &Connection,
    task_id: Uuid,
    tag_id: Uuid,
) -> CoreResult<Option<TaskTag>> {
    let raw = conn
        .query_row(
            "SELECT id, task_id, tag_id, sort_key, created_at, modified_at, deleted_at
             FROM task_tags
             WHERE task_id = ?1 AND tag_id = ?2 AND deleted_at IS NULL",
            (task_id.to_string(), tag_id.to_string()),
            extract_raw_task_tag_row,
        )
        .optional()?;
    raw.map(decode_task_tag).transpose()
}

fn load_latest_deleted_task_tag(
    conn: &Connection,
    task_id: Uuid,
    tag_id: Uuid,
) -> CoreResult<Option<TaskTag>> {
    let raw = conn
        .query_row(
            "SELECT id, task_id, tag_id, sort_key, created_at, modified_at, deleted_at
             FROM task_tags
             WHERE task_id = ?1 AND tag_id = ?2 AND deleted_at IS NOT NULL
             ORDER BY modified_at DESC, id ASC
             LIMIT 1",
            (task_id.to_string(), tag_id.to_string()),
            extract_raw_task_tag_row,
        )
        .optional()?;
    raw.map(decode_task_tag).transpose()
}

fn load_active_task_tags_for_task(conn: &Connection, task_id: Uuid) -> CoreResult<Vec<TaskTag>> {
    let mut stmt = conn.prepare(
        "SELECT id, task_id, tag_id, sort_key, created_at, modified_at, deleted_at
         FROM task_tags
         WHERE task_id = ?1 AND deleted_at IS NULL
         ORDER BY sort_key ASC, created_at ASC, id ASC",
    )?;
    let raw_rows = stmt
        .query_map([task_id.to_string()], extract_raw_task_tag_row)?
        .collect::<rusqlite::Result<Vec<_>>>()?;
    raw_rows.into_iter().map(decode_task_tag).collect()
}

fn load_last_task_tag_sort_key(conn: &Connection, task_id: Uuid) -> CoreResult<Option<String>> {
    let key: Option<String> = conn
        .query_row(
            "SELECT sort_key
             FROM task_tags
             WHERE task_id = ?1 AND deleted_at IS NULL
             ORDER BY sort_key DESC, created_at DESC, id DESC
             LIMIT 1",
            [task_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    Ok(key)
}
