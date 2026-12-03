//! Folder repository operations (`folders` table).

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{Folder, UtcTimestamp, generate_n_sort_keys_between};
use crate::error::{CoreError, CoreResult};
use crate::storage::helpers::{
    advance_from_max, apply_reorder_plan, compute_active_subtree_height, compute_insert_sort_key,
    decode_folder, ensure_hierarchy_depth_within_limit, extract_raw_folder_row,
    load_single_parent_siblings, measure_ancestor_chain_depth, normalize_title, parse_opt_uuid_col,
    parse_utc_col, parse_uuid_col, plan_sibling_reorder, query_active_entity_exists,
};
use crate::storage::{EntityId, InsertPosition, Storage};

/// Input payload for creating a new folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateFolderInput {
    pub title: String,
    pub parent_folder_id: Option<Uuid>,
    pub position: InsertPosition,
}

/// Partial update payload for modifying an existing active folder.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateFolderInput {
    pub title: Option<String>,
    /// `None` = unchanged, `Some(None)` = promote to root, `Some(Some(id))` = move under folder `id`.
    pub parent_folder_id: Option<Option<Uuid>>,
}

impl Storage {
    /// Creates a new active folder inside a transaction with a UUID v4 primary key and
    /// fractional `sort_key`.
    pub fn create_folder(&mut self, input: CreateFolderInput) -> CoreResult<Folder> {
        let title = normalize_title(&input.title, "folder")?;
        let tx = self.conn.transaction()?;

        if let Some(parent_id) = input.parent_folder_id {
            if !query_active_entity_exists(&tx, "folders", parent_id)? {
                return Err(CoreError::NotFound(format!("folder '{parent_id}'")));
            }
            let parent_depth =
                measure_ancestor_chain_depth("folder", None, parent_id, |node_id| {
                    fetch_active_folder_parent(&tx, node_id)
                })?;
            ensure_hierarchy_depth_within_limit("folder", parent_depth, 1)?;
        }

        let siblings = load_single_parent_siblings(
            &tx,
            "folders",
            "parent_folder_id",
            input.parent_folder_id,
        )?;
        let sort_key = compute_insert_sort_key(&siblings, input.position)?;

        let id = Uuid::new_v4();
        let now = UtcTimestamp::now();
        let parent_str = input.parent_folder_id.map(|pid| pid.to_string());

        tx.execute(
            "INSERT INTO folders (id, title, parent_folder_id, sort_key, created_at, modified_at)
             VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
            (
                id.to_string(),
                &title,
                parent_str.as_deref(),
                &sort_key,
                now.as_str(),
                now.as_str(),
            ),
        )?;

        tx.commit()?;

        Ok(Folder {
            id,
            title,
            parent_folder_id: input.parent_folder_id,
            sort_key,
            created_at: now.clone(),
            modified_at: now,
            deleted_at: None,
        })
    }

    /// Retrieves an active (non-soft-deleted) folder by ID.
    pub fn get_folder(&self, id: impl EntityId) -> CoreResult<Option<Folder>> {
        let uuid = id.parse_uuid()?;
        load_active_folder(&self.conn, uuid)
    }

    /// Updates an active folder's title and/or parent folder, preventing self-references
    /// and descendant cycles, and strictly advancing `modified_at`.
    pub fn update_folder(
        &mut self,
        id: impl EntityId,
        input: UpdateFolderInput,
    ) -> CoreResult<Folder> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_folder(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("folder '{uuid}'")))?;

        let new_title = match input.title {
            Some(raw) => normalize_title(&raw, "folder")?,
            None => existing.title.clone(),
        };

        let mut new_parent = existing.parent_folder_id;
        let mut new_sort_key = existing.sort_key.clone();

        if let Some(requested_parent) = input.parent_folder_id
            && requested_parent != existing.parent_folder_id
        {
            if let Some(pid) = requested_parent {
                if pid == uuid {
                    return Err(CoreError::Validation(
                        "folder cannot be its own parent".to_string(),
                    ));
                }
                if !query_active_entity_exists(&tx, "folders", pid)? {
                    return Err(CoreError::NotFound(format!("folder '{pid}'")));
                }
                let parent_depth =
                    measure_ancestor_chain_depth("folder", Some(uuid), pid, |node_id| {
                        fetch_active_folder_parent(&tx, node_id)
                    })?;
                let subtree_height =
                    compute_active_subtree_height(&tx, "folders", "parent_folder_id", uuid)?;
                ensure_hierarchy_depth_within_limit("folder", parent_depth, subtree_height)?;
            }

            let target_siblings =
                load_single_parent_siblings(&tx, "folders", "parent_folder_id", requested_parent)?;
            new_sort_key = compute_insert_sort_key(&target_siblings, InsertPosition::Back)?;
            new_parent = requested_parent;
        }

        let next_modified = existing.modified_at.advance_monotonically();
        let parent_str = new_parent.map(|pid| pid.to_string());

        tx.execute(
            "UPDATE folders
             SET title = ?1, parent_folder_id = ?2, sort_key = ?3, modified_at = ?4
             WHERE id = ?5",
            (
                &new_title,
                parent_str.as_deref(),
                &new_sort_key,
                next_modified.as_str(),
                uuid.to_string(),
            ),
        )?;

        tx.commit()?;

        Ok(Folder {
            id: existing.id,
            title: new_title,
            parent_folder_id: new_parent,
            sort_key: new_sort_key,
            created_at: existing.created_at,
            modified_at: next_modified,
            deleted_at: None,
        })
    }

    /// Reorders an active folder among siblings sharing the same `parent_folder_id`.
    pub fn reorder_folder(
        &mut self,
        id: impl EntityId,
        prev_id: Option<Uuid>,
        next_id: Option<Uuid>,
    ) -> CoreResult<Folder> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_folder(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("folder '{uuid}'")))?;

        let siblings = load_single_parent_siblings(
            &tx,
            "folders",
            "parent_folder_id",
            existing.parent_folder_id,
        )?;
        let plan = plan_sibling_reorder(&siblings, uuid, prev_id, next_id)?;
        apply_reorder_plan(&tx, "folders", &siblings, uuid, plan)?;

        let updated = load_active_folder(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("folder '{uuid}'")))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Soft-deletes an active folder transactionally, promoting all active child folders
    /// and non-deleted projects up to the deleted folder's parent (or root) so no projects
    /// are lost or left with dangling references.
    pub fn soft_delete_folder(&mut self, id: impl EntityId) -> CoreResult<Folder> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_folder(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("folder '{uuid}'")))?;
        let promoted_parent = existing.parent_folder_id;
        let promoted_parent_str = promoted_parent.map(|pid| pid.to_string());

        // Gather active child folders to promote.
        let child_folders: Vec<(Uuid, UtcTimestamp)> = {
            let mut stmt = tx.prepare(
                "SELECT id, modified_at
                 FROM folders
                 WHERE parent_folder_id = ?1 AND deleted_at IS NULL
                 ORDER BY sort_key ASC, created_at ASC, id ASC",
            )?;
            let raw: Vec<(String, String)> = stmt
                .query_map([uuid.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            raw.into_iter()
                .map(|(cid, cmod)| {
                    Ok((
                        parse_uuid_col(cid, "folders.id")?,
                        parse_utc_col(cmod, "folders.modified_at")?,
                    ))
                })
                .collect::<CoreResult<_>>()?
        };

        // Gather non-deleted child projects (all statuses) to promote.
        let child_projects: Vec<(Uuid, UtcTimestamp)> = {
            let mut stmt = tx.prepare(
                "SELECT id, modified_at
                 FROM projects
                 WHERE folder_id = ?1 AND deleted_at IS NULL
                 ORDER BY sort_key ASC, created_at ASC, id ASC",
            )?;
            let raw: Vec<(String, String)> = stmt
                .query_map([uuid.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            raw.into_iter()
                .map(|(pid, pmod)| {
                    Ok((
                        parse_uuid_col(pid, "projects.id")?,
                        parse_utc_col(pmod, "projects.modified_at")?,
                    ))
                })
                .collect::<CoreResult<_>>()?
        };

        let commit_ts = advance_from_max(
            std::iter::once(existing.modified_at.clone())
                .chain(child_folders.iter().map(|(_, m)| m.clone()))
                .chain(child_projects.iter().map(|(_, m)| m.clone())),
        );

        // Compute collision-free appended sort_keys in the promoted parent for child folders.
        if !child_folders.is_empty() {
            let target_folder_siblings =
                load_single_parent_siblings(&tx, "folders", "parent_folder_id", promoted_parent)?;
            let last_key = target_folder_siblings
                .iter()
                .rfind(|s| s.id != uuid)
                .map(|s| s.sort_key.as_str());
            let new_keys = generate_n_sort_keys_between(last_key, None, child_folders.len())?;

            for ((child_id, _), new_key) in child_folders.into_iter().zip(new_keys) {
                tx.execute(
                    "UPDATE folders
                     SET parent_folder_id = ?1, sort_key = ?2, modified_at = ?3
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

        // Compute collision-free appended sort_keys in the promoted parent for child projects.
        if !child_projects.is_empty() {
            let target_project_siblings =
                load_single_parent_siblings(&tx, "projects", "folder_id", promoted_parent)?;
            let last_key = target_project_siblings.last().map(|s| s.sort_key.as_str());
            let new_keys = generate_n_sort_keys_between(last_key, None, child_projects.len())?;

            for ((proj_id, _), new_key) in child_projects.into_iter().zip(new_keys) {
                tx.execute(
                    "UPDATE projects
                     SET folder_id = ?1, sort_key = ?2, modified_at = ?3
                     WHERE id = ?4",
                    (
                        promoted_parent_str.as_deref(),
                        &new_key,
                        commit_ts.as_str(),
                        proj_id.to_string(),
                    ),
                )?;
            }
        }

        // Soft-delete the folder itself (never physical DELETE).
        tx.execute(
            "UPDATE folders SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
            (commit_ts.as_str(), uuid.to_string()),
        )?;

        tx.commit()?;

        Ok(Folder {
            deleted_at: Some(commit_ts.clone()),
            modified_at: commit_ts,
            ..existing
        })
    }

    /// Lists all active (non-soft-deleted) folders in deterministic order:
    /// `ORDER BY sort_key ASC, created_at ASC, id ASC`.
    pub fn list_active_folders(&self) -> CoreResult<Vec<Folder>> {
        let mut stmt = self.conn.prepare(
            "SELECT id, title, parent_folder_id, sort_key, created_at, modified_at, deleted_at
             FROM folders
             WHERE deleted_at IS NULL
             ORDER BY sort_key ASC, created_at ASC, id ASC",
        )?;
        let raw_rows = stmt
            .query_map([], extract_raw_folder_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        raw_rows.into_iter().map(decode_folder).collect()
    }
}

fn load_active_folder(conn: &Connection, id: Uuid) -> CoreResult<Option<Folder>> {
    let raw = conn
        .query_row(
            "SELECT id, title, parent_folder_id, sort_key, created_at, modified_at, deleted_at
             FROM folders
             WHERE id = ?1 AND deleted_at IS NULL",
            [id.to_string()],
            extract_raw_folder_row,
        )
        .optional()?;
    raw.map(decode_folder).transpose()
}

fn fetch_active_folder_parent(conn: &Connection, node_id: Uuid) -> CoreResult<Option<Uuid>> {
    let parent_raw: Option<Option<String>> = conn
        .query_row(
            "SELECT parent_folder_id FROM folders WHERE id = ?1 AND deleted_at IS NULL",
            [node_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    match parent_raw {
        Some(opt) => parse_opt_uuid_col(opt, "folders.parent_folder_id"),
        None => Ok(None),
    }
}
