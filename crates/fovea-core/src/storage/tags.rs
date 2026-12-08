//! Tag and task-tag association repository operations (`tags` & `task_tags` tables).

use std::borrow::Borrow;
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

        let _ = remove_conflicting_exclusive_siblings_in_tx(&tx, task_uuid, &tag)?;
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
    /// - If the attached tag's direct active parent has `children_mutually_exclusive == true`,
    ///   automatically soft-deletes any conflicting sibling tags on the same task within the same
    ///   transaction (`OPT-20`).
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

        let replaced = remove_conflicting_exclusive_siblings_in_tx(&tx, task_uuid, &tag)?;
        if load_active_task_tag(&tx, task_uuid, tag.id)?.is_none() {
            let last_sort_key = load_last_task_tag_sort_key(&tx, task_uuid)?;
            let link_sort_key = sort_key_between(last_sort_key.as_deref(), None)?;
            let _ = attach_or_restore_task_tag(&tx, task_uuid, tag.id, &link_sort_key)?;
            touch_task_modified_at(&tx, task_uuid)?;
        } else if !replaced.is_empty() {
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

    /// Attaches an active tag to an active task inside a single SQLite transaction.
    ///
    /// - If the target tag's direct active parent has `children_mutually_exclusive == true`,
    ///   automatically soft-deletes all other direct sibling tags under that same parent on
    ///   `task_id` within the same transaction (`OPT-20`).
    /// - If already actively attached (and no conflicting siblings needed removal), returns the
    ///   existing [`TaskTag`] idempotently.
    /// - If a soft-deleted association exists for `(task_id, tag_id)`, restores that row
    ///   (`deleted_at = NULL`), updates its `sort_key`, and monotonically advances `modified_at`.
    /// - Otherwise inserts a new UUID v4 `task_tags` row.
    pub fn add_task_tag(
        &mut self,
        task_id: impl EntityId,
        tag_id: impl EntityId,
    ) -> CoreResult<TaskTag> {
        let (task_tag, _) = self.add_task_tag_with_replaced(task_id, tag_id)?;
        Ok(task_tag)
    }

    /// Attaches an active tag to an active task inside a single SQLite transaction, enforcing
    /// direct-sibling mutual exclusivity (`OPT-20`), and returns the list of replaced sibling
    /// tag IDs in deterministic display order (`sort_key ASC, created_at ASC, id ASC`).
    ///
    /// Callers can capture a [`crate::TaskUndoSnapshot`] right before invoking this method so
    /// Undo (`Ctrl+Z`) automatically restores every replaced sibling tag alongside the task.
    pub fn add_task_tag_returning_replaced(
        &mut self,
        task_id: impl EntityId,
        tag_id: impl EntityId,
    ) -> CoreResult<Vec<Uuid>> {
        let (_, replaced) = self.add_task_tag_with_replaced(task_id, tag_id)?;
        Ok(replaced)
    }

    /// Lists all active sibling tags (excluding `tag_id` itself) sharing the same active
    /// mutually-exclusive parent tag (`children_mutually_exclusive == true`), ordered by
    /// `sort_key ASC, created_at ASC, id ASC` (`OPT-20`).
    ///
    /// Returns an empty vector when `tag_id` has no active mutually-exclusive parent tag, or
    /// [`CoreError::NotFound`] if `tag_id` itself does not exist or is soft-deleted.
    pub fn list_exclusive_siblings(&self, tag_id: impl EntityId) -> CoreResult<Vec<Tag>> {
        let tag_uuid = tag_id.parse_uuid()?;
        let tag = load_active_tag(&self.conn, tag_uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("tag '{tag_uuid}'")))?;
        let Some(parent_id) = tag.parent_tag_id.filter(|&pid| pid != tag_uuid) else {
            return Ok(Vec::new());
        };
        let Some(parent) = load_active_tag(&self.conn, parent_id)? else {
            return Ok(Vec::new());
        };
        if !parent.children_mutually_exclusive {
            return Ok(Vec::new());
        }

        let mut stmt = self.conn.prepare(
            "SELECT id, title, sort_key, parent_tag_id, status, children_mutually_exclusive,
                    created_at, modified_at, deleted_at
             FROM tags
             WHERE parent_tag_id = ?1
               AND id != ?2
               AND deleted_at IS NULL
             ORDER BY sort_key ASC, created_at ASC, id ASC",
        )?;
        let raw_rows = stmt
            .query_map(
                (parent_id.to_string(), tag_uuid.to_string()),
                extract_raw_tag_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        raw_rows.into_iter().map(decode_tag).collect()
    }

    fn add_task_tag_with_replaced(
        &mut self,
        task_id: impl EntityId,
        tag_id: impl EntityId,
    ) -> CoreResult<(TaskTag, Vec<Uuid>)> {
        let task_uuid = task_id.parse_uuid()?;
        let tag_uuid = tag_id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        if !query_active_entity_exists(&tx, "tasks", task_uuid)? {
            return Err(CoreError::NotFound(format!("task '{task_uuid}'")));
        }
        let tag = load_active_tag(&tx, tag_uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("tag '{tag_uuid}'")))?;

        let replaced = remove_conflicting_exclusive_siblings_in_tx(&tx, task_uuid, &tag)?;

        // Idempotent when already attached (still commits any exclusive-sibling cleanup above).
        if let Some(existing) = load_active_task_tag(&tx, task_uuid, tag_uuid)? {
            if !replaced.is_empty() {
                touch_task_modified_at(&tx, task_uuid)?;
            }
            tx.commit()?;
            return Ok((existing, replaced));
        }

        let last_sort_key = load_last_task_tag_sort_key(&tx, task_uuid)?;
        let new_sort_key = sort_key_between(last_sort_key.as_deref(), None)?;

        let result = attach_or_restore_task_tag(&tx, task_uuid, tag_uuid, &new_sort_key)?;
        touch_task_modified_at(&tx, task_uuid)?;
        tx.commit()?;
        Ok((result, replaced))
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
    /// - Validates every tag ID in `tag_ids` exists and is active before mutating anything.
    /// - Enforces direct-sibling mutual exclusivity (`OPT-20`): if `tag_ids` contains multiple
    ///   direct children of the same active parent tag with `children_mutually_exclusive == true`,
    ///   deterministically keeps only the **last** occurrence from that exclusive group.
    /// - Removed tags are soft-deleted with advanced `modified_at`; previously soft-deleted
    ///   pairs being re-added are restored with advanced `modified_at`; brand-new pairs receive
    ///   fresh UUID v4 rows. Returns the resulting active tags in exact order.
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

        // Validate every requested tag exists and is active before mutating anything.
        let mut tag_map: HashMap<Uuid, Tag> = HashMap::with_capacity(tag_ids.len());
        for &tid in tag_ids {
            if let std::collections::hash_map::Entry::Vacant(entry) = tag_map.entry(tid) {
                let tag = load_active_tag(&tx, tid)?
                    .ok_or_else(|| CoreError::NotFound(format!("tag '{tid}'")))?;
                entry.insert(tag);
            }
        }

        // Resolve which requested tags belong to an active mutually-exclusive parent group.
        let mut exclusive_parent_by_tag: HashMap<Uuid, Uuid> = HashMap::new();
        let mut parent_exclusive_cache: HashMap<Uuid, bool> = HashMap::new();
        for (&tid, tag) in &tag_map {
            if let Some(pid) = tag.parent_tag_id
                && pid != tid
            {
                let is_exclusive = match parent_exclusive_cache.get(&pid) {
                    Some(&flag) => flag,
                    None => {
                        let flag = load_active_tag(&tx, pid)?
                            .is_some_and(|parent| parent.children_mutually_exclusive);
                        parent_exclusive_cache.insert(pid, flag);
                        flag
                    }
                };
                if is_exclusive {
                    exclusive_parent_by_tag.insert(tid, pid);
                }
            }
        }

        // For each mutually-exclusive group present in `tag_ids`, record the last index so the
        // final sibling in caller order wins deterministically.
        let mut last_idx_by_exclusive_group: HashMap<Uuid, usize> = HashMap::new();
        for (idx, &tid) in tag_ids.iter().enumerate() {
            if let Some(&group_parent_id) = exclusive_parent_by_tag.get(&tid) {
                last_idx_by_exclusive_group.insert(group_parent_id, idx);
            }
        }

        // Deduplicate desired tag IDs while enforcing last-wins mutual exclusivity per group.
        let mut desired: Vec<Uuid> = Vec::with_capacity(tag_ids.len());
        let mut desired_set: HashSet<Uuid> = HashSet::with_capacity(tag_ids.len());
        for (idx, &tid) in tag_ids.iter().enumerate() {
            if let Some(&group_parent_id) = exclusive_parent_by_tag.get(&tid)
                && last_idx_by_exclusive_group.get(&group_parent_id) != Some(&idx)
            {
                continue;
            }
            if desired_set.insert(tid) {
                desired.push(tid);
            }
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

/// Pure helper returning the active mutually-exclusive parent tag ID governing `tag` (`OPT-20`).
///
/// Returns `Some(parent_id)` iff:
/// - `tag` is non-deleted (`deleted_at.is_none()`),
/// - `tag.parent_tag_id == Some(parent_id)` with `parent_id != tag.id`, and
/// - `tags_by_id.get(&parent_id)` is non-deleted and has `children_mutually_exclusive == true`.
///
/// Only direct children of a mutually-exclusive parent form a single-choice sibling group; the
/// parent tag itself and grandchildren are governed strictly by their own direct parent.
pub fn exclusive_sibling_group_parent<T>(tag: &Tag, tags_by_id: &HashMap<Uuid, T>) -> Option<Uuid>
where
    T: Borrow<Tag>,
{
    if tag.deleted_at.is_some() {
        return None;
    }
    let parent_id = tag.parent_tag_id?;
    if parent_id == tag.id {
        return None;
    }
    let parent = tags_by_id.get(&parent_id)?.borrow();
    if parent.deleted_at.is_none() && parent.children_mutually_exclusive {
        Some(parent_id)
    } else {
        None
    }
}

/// Soft-deletes all currently active `task_tags` links on `task_id` that belong to direct siblings
/// of `tag` under the same active mutually-exclusive parent tag (`children_mutually_exclusive == 1`),
/// returning the replaced sibling `tag_id`s in deterministic order (`sort_key ASC, created_at ASC, id ASC`).
fn remove_conflicting_exclusive_siblings_in_tx(
    tx: &Transaction<'_>,
    task_id: Uuid,
    tag: &Tag,
) -> CoreResult<Vec<Uuid>> {
    let Some(parent_id) = tag.parent_tag_id.filter(|&pid| pid != tag.id) else {
        return Ok(Vec::new());
    };
    let Some(parent) = load_active_tag(tx, parent_id)? else {
        return Ok(Vec::new());
    };
    if !parent.children_mutually_exclusive {
        return Ok(Vec::new());
    }

    let conflicting_links: Vec<TaskTag> = {
        let mut stmt = tx.prepare(
            "SELECT tt.id, tt.task_id, tt.tag_id, tt.sort_key,
                    tt.created_at, tt.modified_at, tt.deleted_at
             FROM task_tags tt
             JOIN tags tg ON tg.id = tt.tag_id
             WHERE tt.task_id = ?1
               AND tt.deleted_at IS NULL
               AND tt.tag_id != ?2
               AND tg.deleted_at IS NULL
               AND tg.parent_tag_id = ?3
             ORDER BY tt.sort_key ASC, tt.created_at ASC, tt.id ASC",
        )?;
        let raw_rows = stmt
            .query_map(
                (
                    task_id.to_string(),
                    tag.id.to_string(),
                    parent_id.to_string(),
                ),
                extract_raw_task_tag_row,
            )?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        raw_rows
            .into_iter()
            .map(decode_task_tag)
            .collect::<CoreResult<Vec<_>>>()?
    };

    let mut replaced_tag_ids = Vec::with_capacity(conflicting_links.len());
    for link in conflicting_links {
        let next_ts = link.modified_at.advance_monotonically();
        tx.execute(
            "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
            (next_ts.as_str(), link.id.to_string()),
        )?;
        replaced_tag_ids.push(link.tag_id);
    }

    Ok(replaced_tag_ids)
}

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use uuid::Uuid;

    use crate::storage::tags::{CreateTagInput, UpdateTagInput, exclusive_sibling_group_parent};
    use crate::storage::{CreateTaskInput, Storage};

    fn create_sample_task(storage: &mut Storage, title: &str) -> Uuid {
        storage
            .create_task(CreateTaskInput {
                title: title.to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create task")
            .id
    }

    fn active_task_tag_ids(storage: &Storage, task_id: Uuid) -> Vec<Uuid> {
        storage
            .capture_task_snapshot(task_id)
            .expect("capture task snapshot")
            .expect("task should exist")
            .tag_ids
    }

    #[test]
    fn exclusive_parent_replaces_existing_sibling_on_add_task_tag_and_soft_deletes_tombstone() {
        let mut storage = Storage::open_in_memory().unwrap();
        let task_id = create_sample_task(&mut storage, "整理季度规划");

        let energy = storage
            .create_tag(CreateTagInput {
                title: "精力".to_string(),
                children_mutually_exclusive: true,
                ..CreateTagInput::default()
            })
            .unwrap();
        let high = storage
            .create_tag(CreateTagInput {
                title: "高".to_string(),
                parent_tag_id: Some(energy.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let low = storage
            .create_tag(CreateTagInput {
                title: "低".to_string(),
                parent_tag_id: Some(energy.id),
                ..CreateTagInput::default()
            })
            .unwrap();

        let first_replaced = storage
            .add_task_tag_returning_replaced(task_id, high.id)
            .unwrap();
        assert!(first_replaced.is_empty());
        assert_eq!(active_task_tag_ids(&storage, task_id), vec![high.id]);

        // Adding `低` under mutually-exclusive `精力` automatically replaces `高` in one tx.
        let replaced = storage
            .add_task_tag_returning_replaced(task_id, low.id)
            .unwrap();
        assert_eq!(replaced, vec![high.id]);
        assert_eq!(active_task_tag_ids(&storage, task_id), vec![low.id]);

        // Verify soft-delete tombstone (never physical DELETE) on `高`.
        let high_deleted_at: Option<String> = storage
            .connection()
            .query_row(
                "SELECT deleted_at FROM task_tags WHERE task_id = ?1 AND tag_id = ?2",
                (task_id.to_string(), high.id.to_string()),
                |row| row.get(0),
            )
            .unwrap();
        assert!(
            high_deleted_at.is_some(),
            "replaced exclusive sibling must be soft-deleted, not physically removed"
        );

        // Switching back to `高` via `add_task_tag` replaces `低` and restores `高`'s row.
        let restored = storage.add_task_tag(task_id, high.id).unwrap();
        assert_eq!(restored.tag_id, high.id);
        assert!(restored.deleted_at.is_none());
        assert_eq!(active_task_tag_ids(&storage, task_id), vec![high.id]);
    }

    #[test]
    fn non_exclusive_parent_retains_multiple_sibling_tags() {
        let mut storage = Storage::open_in_memory().unwrap();
        let task_id = create_sample_task(&mut storage, "跨场景待办");

        let place = storage
            .create_tag(CreateTagInput {
                title: "地点".to_string(),
                children_mutually_exclusive: false,
                ..CreateTagInput::default()
            })
            .unwrap();
        let office = storage
            .create_tag(CreateTagInput {
                title: "办公室".to_string(),
                parent_tag_id: Some(place.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let home = storage
            .create_tag(CreateTagInput {
                title: "家里".to_string(),
                parent_tag_id: Some(place.id),
                ..CreateTagInput::default()
            })
            .unwrap();

        assert!(
            storage
                .add_task_tag_returning_replaced(task_id, office.id)
                .unwrap()
                .is_empty()
        );
        assert!(
            storage
                .add_task_tag_returning_replaced(task_id, home.id)
                .unwrap()
                .is_empty()
        );
        assert_eq!(
            active_task_tag_ids(&storage, task_id),
            vec![office.id, home.id]
        );
    }

    #[test]
    fn independent_exclusive_groups_do_not_interfere_with_each_other() {
        let mut storage = Storage::open_in_memory().unwrap();
        let task_id = create_sample_task(&mut storage, "双维度分类任务");

        let energy = storage
            .create_tag(CreateTagInput {
                title: "精力".to_string(),
                children_mutually_exclusive: true,
                ..CreateTagInput::default()
            })
            .unwrap();
        let energy_high = storage
            .create_tag(CreateTagInput {
                title: "高精力".to_string(),
                parent_tag_id: Some(energy.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let energy_low = storage
            .create_tag(CreateTagInput {
                title: "低精力".to_string(),
                parent_tag_id: Some(energy.id),
                ..CreateTagInput::default()
            })
            .unwrap();

        let priority = storage
            .create_tag(CreateTagInput {
                title: "优先级".to_string(),
                children_mutually_exclusive: true,
                ..CreateTagInput::default()
            })
            .unwrap();
        let p1 = storage
            .create_tag(CreateTagInput {
                title: "P1".to_string(),
                parent_tag_id: Some(priority.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let p2 = storage
            .create_tag(CreateTagInput {
                title: "P2".to_string(),
                parent_tag_id: Some(priority.id),
                ..CreateTagInput::default()
            })
            .unwrap();

        let standalone = storage
            .create_tag(CreateTagInput {
                title: "重点".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();

        storage.add_task_tag(task_id, energy_high.id).unwrap();
        storage.add_task_tag(task_id, p1.id).unwrap();
        storage.add_task_tag(task_id, standalone.id).unwrap();

        let replaced_energy = storage
            .add_task_tag_returning_replaced(task_id, energy_low.id)
            .unwrap();
        assert_eq!(replaced_energy, vec![energy_high.id]);
        assert_eq!(
            active_task_tag_ids(&storage, task_id),
            vec![p1.id, standalone.id, energy_low.id]
        );

        let replaced_prio = storage
            .add_task_tag_returning_replaced(task_id, p2.id)
            .unwrap();
        assert_eq!(replaced_prio, vec![p1.id]);
        assert_eq!(
            active_task_tag_ids(&storage, task_id),
            vec![standalone.id, energy_low.id, p2.id]
        );
    }

    #[test]
    fn exclusive_scope_applies_only_to_direct_children_not_parent_or_grandchildren() {
        let mut storage = Storage::open_in_memory().unwrap();
        let task_id = create_sample_task(&mut storage, "层级边界测试");

        let energy = storage
            .create_tag(CreateTagInput {
                title: "精力".to_string(),
                children_mutually_exclusive: true,
                ..CreateTagInput::default()
            })
            .unwrap();
        let high = storage
            .create_tag(CreateTagInput {
                title: "高".to_string(),
                parent_tag_id: Some(energy.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let low = storage
            .create_tag(CreateTagInput {
                title: "低".to_string(),
                parent_tag_id: Some(energy.id),
                children_mutually_exclusive: false,
                ..CreateTagInput::default()
            })
            .unwrap();
        let grand_a = storage
            .create_tag(CreateTagInput {
                title: "碎片".to_string(),
                parent_tag_id: Some(low.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let grand_b = storage
            .create_tag(CreateTagInput {
                title: "通勤".to_string(),
                parent_tag_id: Some(low.id),
                ..CreateTagInput::default()
            })
            .unwrap();

        storage.add_task_tag(task_id, energy.id).unwrap();
        storage.add_task_tag(task_id, high.id).unwrap();
        storage.add_task_tag(task_id, grand_a.id).unwrap();
        storage.add_task_tag(task_id, grand_b.id).unwrap();

        // Switching `高` -> `低` must leave parent `精力` and grandchildren `碎片`/`通勤` untouched.
        let replaced = storage
            .add_task_tag_returning_replaced(task_id, low.id)
            .unwrap();
        assert_eq!(replaced, vec![high.id]);
        assert_eq!(
            active_task_tag_ids(&storage, task_id),
            vec![energy.id, grand_a.id, grand_b.id, low.id]
        );
    }

    #[test]
    fn set_task_tags_converges_multiple_exclusive_siblings_to_last_occurrence() {
        let mut storage = Storage::open_in_memory().unwrap();
        let task_id = create_sample_task(&mut storage, "批量替换标签");

        let energy = storage
            .create_tag(CreateTagInput {
                title: "精力".to_string(),
                children_mutually_exclusive: true,
                ..CreateTagInput::default()
            })
            .unwrap();
        let high = storage
            .create_tag(CreateTagInput {
                title: "高".to_string(),
                parent_tag_id: Some(energy.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let mid = storage
            .create_tag(CreateTagInput {
                title: "中".to_string(),
                parent_tag_id: Some(energy.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let low = storage
            .create_tag(CreateTagInput {
                title: "低".to_string(),
                parent_tag_id: Some(energy.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let prio = storage
            .create_tag(CreateTagInput {
                title: "优先级".to_string(),
                children_mutually_exclusive: true,
                ..CreateTagInput::default()
            })
            .unwrap();
        let p1 = storage
            .create_tag(CreateTagInput {
                title: "P1".to_string(),
                parent_tag_id: Some(prio.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let p2 = storage
            .create_tag(CreateTagInput {
                title: "P2".to_string(),
                parent_tag_id: Some(prio.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let focus = storage
            .create_tag(CreateTagInput {
                title: "专注".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();

        // Multiple siblings in one group -> last appearance (`低`) wins deterministically.
        let res = storage
            .set_task_tags(task_id, &[high.id, focus.id, mid.id, low.id])
            .unwrap();
        let res_ids: Vec<Uuid> = res.iter().map(|t| t.id).collect();
        assert_eq!(res_ids, vec![focus.id, low.id]);
        assert_eq!(
            active_task_tag_ids(&storage, task_id),
            vec![focus.id, low.id]
        );

        // Two exclusive groups + repeated non-exclusive tag.
        let res2 = storage
            .set_task_tags(
                task_id,
                &[focus.id, high.id, p1.id, low.id, focus.id, p2.id],
            )
            .unwrap();
        let res2_ids: Vec<Uuid> = res2.iter().map(|t| t.id).collect();
        assert_eq!(res2_ids, vec![focus.id, low.id, p2.id]);

        // Repeated winning member at end `[高, 低, 高]` -> last occurrence (`高`) wins.
        let res3 = storage
            .set_task_tags(task_id, &[high.id, low.id, high.id])
            .unwrap();
        assert_eq!(res3.iter().map(|t| t.id).collect::<Vec<_>>(), vec![high.id]);
    }

    #[test]
    fn create_and_ensure_and_attach_tag_enforce_exclusivity_in_single_transaction() {
        let mut storage = Storage::open_in_memory().unwrap();
        let task_id = create_sample_task(&mut storage, "看板卡片");

        let board = storage
            .create_tag(CreateTagInput {
                title: "看板状态".to_string(),
                children_mutually_exclusive: true,
                ..CreateTagInput::default()
            })
            .unwrap();
        let todo = storage
            .create_and_attach_tag_to_task(
                task_id,
                CreateTagInput {
                    title: "待办".to_string(),
                    parent_tag_id: Some(board.id),
                    ..CreateTagInput::default()
                },
            )
            .unwrap();
        assert_eq!(active_task_tag_ids(&storage, task_id), vec![todo.id]);

        // Creating and attaching `进行中` under exclusive `看板状态` replaces `待办`.
        let doing = storage
            .create_and_attach_tag_to_task(
                task_id,
                CreateTagInput {
                    title: "进行中".to_string(),
                    parent_tag_id: Some(board.id),
                    ..CreateTagInput::default()
                },
            )
            .unwrap();
        assert_eq!(active_task_tag_ids(&storage, task_id), vec![doing.id]);

        // `ensure_and_attach_tag_to_task` creating a new sibling `已完成` replaces `进行中`.
        let done = storage
            .ensure_and_attach_tag_to_task(task_id, "已完成", Some(board.id))
            .unwrap();
        assert_eq!(active_task_tag_ids(&storage, task_id), vec![done.id]);

        // Reusing existing `待办` via `ensure_and_attach_tag_to_task` replaces `已完成`.
        let reused_todo = storage
            .ensure_and_attach_tag_to_task(task_id, "待办", None)
            .unwrap();
        assert_eq!(reused_todo.id, todo.id);
        assert_eq!(active_task_tag_ids(&storage, task_id), vec![todo.id]);
    }

    #[test]
    fn undo_snapshot_losslessly_restores_replaced_exclusive_sibling_tag() {
        let mut storage = Storage::open_in_memory().unwrap();
        let task_id = create_sample_task(&mut storage, "可撤销互斥标签切换");

        let energy = storage
            .create_tag(CreateTagInput {
                title: "精力".to_string(),
                children_mutually_exclusive: true,
                ..CreateTagInput::default()
            })
            .unwrap();
        let high = storage
            .create_tag(CreateTagInput {
                title: "高".to_string(),
                parent_tag_id: Some(energy.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let low = storage
            .create_tag(CreateTagInput {
                title: "低".to_string(),
                parent_tag_id: Some(energy.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let office = storage
            .create_tag(CreateTagInput {
                title: "办公室".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();

        storage.add_task_tag(task_id, office.id).unwrap();
        storage.add_task_tag(task_id, high.id).unwrap();
        let before_snapshot = storage
            .capture_task_snapshot(task_id)
            .unwrap()
            .expect("snapshot before switch");
        assert_eq!(before_snapshot.tag_ids, vec![office.id, high.id]);

        // Switch `精力:高` -> `精力:低`.
        let replaced = storage
            .add_task_tag_returning_replaced(task_id, low.id)
            .unwrap();
        assert_eq!(replaced, vec![high.id]);
        assert_eq!(
            active_task_tag_ids(&storage, task_id),
            vec![office.id, low.id]
        );

        // Undo via `restore_task_snapshot` cleanly restores `精力:高` and removes `精力:低`.
        storage.restore_task_snapshot(&before_snapshot).unwrap();
        assert_eq!(
            active_task_tag_ids(&storage, task_id),
            vec![office.id, high.id]
        );
    }

    #[test]
    fn exclusive_sibling_group_parent_and_list_exclusive_siblings_helpers() {
        let mut storage = Storage::open_in_memory().unwrap();
        let energy = storage
            .create_tag(CreateTagInput {
                title: "精力".to_string(),
                children_mutually_exclusive: true,
                ..CreateTagInput::default()
            })
            .unwrap();
        let high = storage
            .create_tag(CreateTagInput {
                title: "高".to_string(),
                parent_tag_id: Some(energy.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let mid = storage
            .create_tag(CreateTagInput {
                title: "中".to_string(),
                parent_tag_id: Some(energy.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let low = storage
            .create_tag(CreateTagInput {
                title: "低".to_string(),
                parent_tag_id: Some(energy.id),
                ..CreateTagInput::default()
            })
            .unwrap();
        let normal = storage
            .create_tag(CreateTagInput {
                title: "普通".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();

        let owned_map: HashMap<Uuid, _> = [
            (energy.id, energy.clone()),
            (high.id, high.clone()),
            (mid.id, mid.clone()),
            (low.id, low.clone()),
            (normal.id, normal.clone()),
        ]
        .into_iter()
        .collect();
        let ref_map: HashMap<Uuid, &_> = owned_map.iter().map(|(&id, t)| (id, t)).collect();

        assert_eq!(
            exclusive_sibling_group_parent(&high, &owned_map),
            Some(energy.id)
        );
        assert_eq!(
            exclusive_sibling_group_parent(&mid, &ref_map),
            Some(energy.id)
        );
        assert_eq!(exclusive_sibling_group_parent(&energy, &owned_map), None);
        assert_eq!(exclusive_sibling_group_parent(&normal, &ref_map), None);

        let siblings = storage.list_exclusive_siblings(high.id).unwrap();
        assert_eq!(
            siblings.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![mid.id, low.id]
        );
        assert!(
            storage
                .list_exclusive_siblings(energy.id)
                .unwrap()
                .is_empty()
        );

        // Disabling `children_mutually_exclusive` clears the exclusive group immediately.
        let updated_energy = storage
            .update_tag(
                energy.id,
                UpdateTagInput {
                    children_mutually_exclusive: Some(false),
                    ..UpdateTagInput::default()
                },
            )
            .unwrap();
        let updated_map =
            HashMap::from([(updated_energy.id, updated_energy), (high.id, high.clone())]);
        assert_eq!(exclusive_sibling_group_parent(&high, &updated_map), None);
        assert!(storage.list_exclusive_siblings(high.id).unwrap().is_empty());
    }
}
