//! Custom perspective repository operations (`perspectives` table, `F-53`).
//!
//! A perspective is a saved query (filter rules plus optional grouping and sorting) together with
//! display metadata. It never stores tasks: the perspective engine evaluates the rules in memory
//! against the whole-workspace task set returned by [`Storage::list_workspace_tasks_at`].
//!
//! Storage deliberately treats `filter_rules_json`, `group_by`, and `sort_by` as opaque strings and
//! checks only their structure, so this layer does not depend on the rule model. Every create and
//! every update that changes the query configuration funnels through `validate_definition` in this
//! module, which is the single place to plug in the rule engine's semantic validation.

use std::str::FromStr;

use chrono::{Local, NaiveDateTime};
use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{Perspective, PerspectiveSpec, SortOrder, TaskItemView, UtcTimestamp};
use crate::error::{CoreError, CoreResult};
use crate::storage::helpers::{
    SiblingEntry, apply_reorder_plan, compute_insert_sort_key, normalize_title, parse_opt_utc_col,
    parse_utc_col, parse_uuid_col, plan_sibling_reorder,
};
use crate::storage::tasks::evaluate_all_active_workspace_tasks;
use crate::storage::{EntityId, InsertPosition, Storage};

/// Maximum length, in characters, of a perspective's `group_by` or `sort_by` key.
///
/// These columns name a grouping or sort field (for example `"project"` or `"due_at"`), so a value
/// longer than this is almost certainly pasted rule text rather than a key.
pub const MAX_PERSPECTIVE_KEY_CHARS: usize = 64;

/// Input payload for creating a new perspective.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreatePerspectiveInput {
    pub title: String,
    /// Optional display icon (emoji or icon name). Blank input is stored as `NULL`.
    pub icon: Option<String>,
    /// Filter rules as JSON text. Must be a JSON object; stored as given apart from trimming
    /// surrounding whitespace, so the engine sees exactly what the editor produced.
    pub filter_rules_json: String,
    /// Grouping key, or `None` for an ungrouped list.
    pub group_by: Option<String>,
    /// Sort key, or `None` for the engine's default order.
    pub sort_by: Option<String>,
    pub sort_order: SortOrder,
    pub position: InsertPosition,
}

/// Partial update payload for modifying an existing active perspective.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdatePerspectiveInput {
    pub title: Option<String>,
    /// `None` = unchanged, `Some(None)` = clear icon, `Some(Some(icon))` = set icon.
    pub icon: Option<Option<String>>,
    /// `None` = unchanged, `Some(json)` = replace the filter rules (must be a JSON object).
    pub filter_rules_json: Option<String>,
    /// `None` = unchanged, `Some(None)` = stop grouping, `Some(Some(key))` = group by `key`.
    pub group_by: Option<Option<String>>,
    /// `None` = unchanged, `Some(None)` = default order, `Some(Some(key))` = sort by `key`.
    pub sort_by: Option<Option<String>>,
    pub sort_order: Option<SortOrder>,
}

/// Normalized query configuration of a perspective, exactly as it will be written.
struct PerspectiveDefinition {
    filter_rules_json: String,
    group_by: Option<String>,
    sort_by: Option<String>,
    sort_order: SortOrder,
}

impl Storage {
    /// Creates a new active perspective with a UUID v4 primary key and a fractional `sort_key`
    /// placed at the front or back of the sidebar list.
    ///
    /// The title must be non-empty after trimming; duplicate titles are allowed. Fails with
    /// [`CoreError::Validation`] when `filter_rules_json` is not a JSON object or `group_by` /
    /// `sort_by` is blank or longer than [`MAX_PERSPECTIVE_KEY_CHARS`].
    pub fn create_perspective(&mut self, input: CreatePerspectiveInput) -> CoreResult<Perspective> {
        let title = normalize_title(&input.title, "perspective")?;
        let icon = normalize_icon(input.icon);
        let definition = PerspectiveDefinition {
            filter_rules_json: input.filter_rules_json.trim().to_string(),
            group_by: normalize_view_key(input.group_by, "group_by")?,
            sort_by: normalize_view_key(input.sort_by, "sort_by")?,
            sort_order: input.sort_order,
        };
        validate_definition(&definition)?;

        let tx = self.conn.transaction()?;
        let siblings = load_perspective_siblings(&tx)?;
        let sort_key = compute_insert_sort_key(&siblings, input.position)?;

        let id = Uuid::new_v4();
        let now = UtcTimestamp::now();

        tx.execute(
            "INSERT INTO perspectives (
                id, title, icon, sort_key, filter_rules_json, group_by, sort_by, sort_order,
                created_at, modified_at
             ) VALUES (?1, ?2, ?3, ?4, ?5, ?6, ?7, ?8, ?9, ?10)",
            (
                id.to_string(),
                &title,
                icon.as_deref(),
                &sort_key,
                &definition.filter_rules_json,
                definition.group_by.as_deref(),
                definition.sort_by.as_deref(),
                definition.sort_order.as_str(),
                now.as_str(),
                now.as_str(),
            ),
        )?;

        tx.commit()?;

        Ok(Perspective {
            id,
            title,
            icon,
            sort_key,
            filter_rules_json: definition.filter_rules_json,
            group_by: definition.group_by,
            sort_by: definition.sort_by,
            sort_order: definition.sort_order,
            created_at: now.clone(),
            modified_at: now,
            deleted_at: None,
        })
    }

    /// Retrieves a non-soft-deleted perspective by ID.
    pub fn get_perspective(&self, id: impl EntityId) -> CoreResult<Option<Perspective>> {
        let uuid = id.parse_uuid()?;
        load_active_perspective(&self.conn, uuid)
    }

    /// Lists all non-soft-deleted perspectives in sidebar order:
    /// `ORDER BY sort_key ASC, created_at ASC, id ASC`.
    pub fn list_perspectives(&self) -> CoreResult<Vec<Perspective>> {
        let sql = format!(
            "SELECT {PERSPECTIVE_COLUMNS}
             FROM perspectives
             WHERE deleted_at IS NULL
             ORDER BY sort_key ASC, created_at ASC, id ASC"
        );
        let mut stmt = self.conn.prepare(&sql)?;
        let raw_rows = stmt
            .query_map([], extract_raw_perspective_row)?
            .collect::<rusqlite::Result<Vec<_>>>()?;
        raw_rows.into_iter().map(decode_perspective).collect()
    }

    /// Updates a non-soft-deleted perspective's title, icon, and/or query configuration,
    /// strictly advancing `modified_at`.
    ///
    /// When any of `filter_rules_json`, `group_by`, `sort_by`, or `sort_order` is supplied, the
    /// merged configuration is validated as a whole (the stored values included). Title- and
    /// icon-only edits skip that check, so a perspective whose stored rules no longer validate can
    /// still be renamed or deleted. Any validation failure leaves the row untouched.
    pub fn update_perspective(
        &mut self,
        id: impl EntityId,
        input: UpdatePerspectiveInput,
    ) -> CoreResult<Perspective> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_perspective(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("perspective '{uuid}'")))?;

        let new_title = match input.title {
            Some(raw) => normalize_title(&raw, "perspective")?,
            None => existing.title.clone(),
        };
        let new_icon = match input.icon {
            Some(opt) => normalize_icon(opt),
            None => existing.icon.clone(),
        };

        let definition_changed = input.filter_rules_json.is_some()
            || input.group_by.is_some()
            || input.sort_by.is_some()
            || input.sort_order.is_some();
        let definition = PerspectiveDefinition {
            filter_rules_json: match input.filter_rules_json {
                Some(raw) => raw.trim().to_string(),
                None => existing.filter_rules_json.clone(),
            },
            group_by: match input.group_by {
                Some(opt) => normalize_view_key(opt, "group_by")?,
                None => existing.group_by.clone(),
            },
            sort_by: match input.sort_by {
                Some(opt) => normalize_view_key(opt, "sort_by")?,
                None => existing.sort_by.clone(),
            },
            sort_order: input.sort_order.unwrap_or(existing.sort_order),
        };
        if definition_changed {
            validate_definition(&definition)?;
        }

        let next_modified = existing.modified_at.advance_monotonically();

        tx.execute(
            "UPDATE perspectives
             SET title = ?1,
                 icon = ?2,
                 filter_rules_json = ?3,
                 group_by = ?4,
                 sort_by = ?5,
                 sort_order = ?6,
                 modified_at = ?7
             WHERE id = ?8",
            (
                &new_title,
                new_icon.as_deref(),
                &definition.filter_rules_json,
                definition.group_by.as_deref(),
                definition.sort_by.as_deref(),
                definition.sort_order.as_str(),
                next_modified.as_str(),
                uuid.to_string(),
            ),
        )?;

        tx.commit()?;

        Ok(Perspective {
            id: existing.id,
            title: new_title,
            icon: new_icon,
            sort_key: existing.sort_key,
            filter_rules_json: definition.filter_rules_json,
            group_by: definition.group_by,
            sort_by: definition.sort_by,
            sort_order: definition.sort_order,
            created_at: existing.created_at,
            modified_at: next_modified,
            deleted_at: None,
        })
    }

    /// Reorders an active perspective between `prev_id` and `next_id` (both optional, both active
    /// perspectives), using the same fractional `sort_key` planning as tags and folders.
    pub fn reorder_perspective(
        &mut self,
        id: impl EntityId,
        prev_id: Option<Uuid>,
        next_id: Option<Uuid>,
    ) -> CoreResult<Perspective> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        if load_active_perspective(&tx, uuid)?.is_none() {
            return Err(CoreError::NotFound(format!("perspective '{uuid}'")));
        }

        let siblings = load_perspective_siblings(&tx)?;
        let plan = plan_sibling_reorder(&siblings, uuid, prev_id, next_id)?;
        apply_reorder_plan(&tx, "perspectives", &siblings, uuid, plan)?;

        let updated = load_active_perspective(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("perspective '{uuid}'")))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Moves an active perspective one slot toward the front of the sidebar list.
    ///
    /// Already-first perspectives are returned unchanged without a write (`modified_at` stays put).
    pub fn move_perspective_up(&mut self, id: impl EntityId) -> CoreResult<Perspective> {
        let uuid = id.parse_uuid()?;
        self.step_perspective(uuid, true)
    }

    /// Moves an active perspective one slot toward the back of the sidebar list.
    ///
    /// Already-last perspectives are returned unchanged without a write (`modified_at` stays put).
    pub fn move_perspective_down(&mut self, id: impl EntityId) -> CoreResult<Perspective> {
        let uuid = id.parse_uuid()?;
        self.step_perspective(uuid, false)
    }

    /// Soft-deletes an active perspective by stamping `deleted_at` (never a physical `DELETE`, so
    /// the tombstone survives export/import merges) and strictly advancing `modified_at`.
    pub fn soft_delete_perspective(&mut self, id: impl EntityId) -> CoreResult<Perspective> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_perspective(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("perspective '{uuid}'")))?;
        let commit_ts = existing.modified_at.advance_monotonically();

        tx.execute(
            "UPDATE perspectives SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
            (commit_ts.as_str(), uuid.to_string()),
        )?;

        tx.commit()?;

        Ok(Perspective {
            deleted_at: Some(commit_ts.clone()),
            modified_at: commit_ts,
            ..existing
        })
    }

    /// Hydrates every non-deleted task in the workspace at `now_local`: the candidate set a custom
    /// perspective filters in memory (`F-53`).
    ///
    /// Nothing is pre-filtered: completed and dropped tasks, blocked tasks, and tasks in on-hold,
    /// completed, or dropped projects are all included. Each item carries the same effective
    /// attributes, availability, block reason, Next Action flag, tags, and project info that
    /// [`Storage::list_inbox_tasks_filtered`] and [`Storage::list_project_tasks_filtered`]
    /// compute for it. Runs a handful of batched queries (tag links in chunks of 500 tasks), never
    /// one query per task.
    ///
    /// Items are ordered by `sort_key ASC, created_at ASC, id ASC` across the whole workspace,
    /// which does not group them by container; callers apply the perspective's own sort.
    pub fn list_workspace_tasks_at(
        &self,
        now_local: NaiveDateTime,
    ) -> CoreResult<Vec<TaskItemView>> {
        evaluate_all_active_workspace_tasks(&self.conn, now_local)
    }

    /// Convenience wrapper over [`Storage::list_workspace_tasks_at`] using the current local clock.
    pub fn list_workspace_tasks(&self) -> CoreResult<Vec<TaskItemView>> {
        self.list_workspace_tasks_at(Local::now().naive_local())
    }

    /// Shared implementation of [`Storage::move_perspective_up`] / [`Storage::move_perspective_down`].
    fn step_perspective(&mut self, uuid: Uuid, toward_front: bool) -> CoreResult<Perspective> {
        let tx = self.conn.transaction()?;

        let existing = load_active_perspective(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("perspective '{uuid}'")))?;

        let siblings = load_perspective_siblings(&tx)?;
        let index = siblings
            .iter()
            .position(|s| s.id == uuid)
            .ok_or_else(|| CoreError::NotFound(format!("perspective '{uuid}'")))?;

        // Moving up means "place directly before the neighbor above"; moving down means "place
        // directly after the neighbor below". At either edge there is nothing to do.
        let neighbors = if toward_front {
            index
                .checked_sub(1)
                .and_then(|i| siblings.get(i))
                .map(|above| (None, Some(above.id)))
        } else {
            siblings.get(index + 1).map(|below| (Some(below.id), None))
        };
        let Some((prev_id, next_id)) = neighbors else {
            return Ok(existing);
        };

        let plan = plan_sibling_reorder(&siblings, uuid, prev_id, next_id)?;
        apply_reorder_plan(&tx, "perspectives", &siblings, uuid, plan)?;

        let updated = load_active_perspective(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("perspective '{uuid}'")))?;
        tx.commit()?;
        Ok(updated)
    }
}

/// Validates a perspective's complete query configuration right before it is written.
///
/// Every create, and every update that touches `filter_rules_json`, `group_by`, `sort_by`, or
/// `sort_order`, passes the merged final values through here. Storage only checks structure
/// (the rules must be a JSON object; the keys were already trimmed and length-checked by
/// [`normalize_view_key`]). Semantic validation by the perspective rule engine (parsing the rules
/// into its model, checking that `group_by` / `sort_by` name supported keys) belongs here too.
fn validate_definition(definition: &PerspectiveDefinition) -> CoreResult<()> {
    let rules: serde_json::Value =
        serde_json::from_str(&definition.filter_rules_json).map_err(|err| {
            CoreError::Validation(format!(
                "perspective filter_rules_json is not valid JSON: {err}"
            ))
        })?;
    if !rules.is_object() {
        return Err(CoreError::Validation(
            "perspective filter_rules_json must be a JSON object".to_string(),
        ));
    }
    // Semantic check: the rules must parse into the engine's model and `group_by` / `sort_by`
    // must name keys it supports, so a perspective that was saved can always be evaluated.
    PerspectiveSpec::from_columns(
        &definition.filter_rules_json,
        definition.group_by.as_deref(),
        definition.sort_by.as_deref(),
        definition.sort_order,
    )?;
    Ok(())
}

/// Trims an optional `group_by` / `sort_by` key. `None` stays `None` (meaning "no grouping" or
/// "default order"); a blank or overlong key is rejected rather than silently cleared, because it
/// signals a caller bug, not a user choice.
fn normalize_view_key(raw: Option<String>, field: &str) -> CoreResult<Option<String>> {
    let Some(raw) = raw else {
        return Ok(None);
    };
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(CoreError::Validation(format!(
            "perspective {field} must not be blank (use None to clear it)"
        )));
    }
    if trimmed.chars().count() > MAX_PERSPECTIVE_KEY_CHARS {
        return Err(CoreError::Validation(format!(
            "perspective {field} must be at most {MAX_PERSPECTIVE_KEY_CHARS} characters"
        )));
    }
    Ok(Some(trimmed.to_string()))
}

/// Trims an optional display icon, storing blank input as `NULL` (an empty icon is just "no icon").
fn normalize_icon(raw: Option<String>) -> Option<String> {
    raw.map(|icon| icon.trim().to_string())
        .filter(|icon| !icon.is_empty())
}

const PERSPECTIVE_COLUMNS: &str = "id, title, icon, sort_key, filter_rules_json, group_by, \
                                   sort_by, sort_order, created_at, modified_at, deleted_at";

type RawPerspectiveRow = (
    String,
    String,
    Option<String>,
    String,
    String,
    Option<String>,
    Option<String>,
    String,
    String,
    String,
    Option<String>,
);

fn extract_raw_perspective_row(row: &rusqlite::Row<'_>) -> rusqlite::Result<RawPerspectiveRow> {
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
    ))
}

fn decode_perspective(raw: RawPerspectiveRow) -> CoreResult<Perspective> {
    let (
        id,
        title,
        icon,
        sort_key,
        filter_rules_json,
        group_by,
        sort_by,
        sort_order,
        created_at,
        modified_at,
        deleted_at,
    ) = raw;

    Ok(Perspective {
        id: parse_uuid_col(id, "perspectives.id")?,
        title,
        icon,
        sort_key,
        filter_rules_json,
        group_by,
        sort_by,
        sort_order: SortOrder::from_str(&sort_order)
            .map_err(|err| CoreError::Storage(err.to_string()))?,
        created_at: parse_utc_col(created_at, "perspectives.created_at")?,
        modified_at: parse_utc_col(modified_at, "perspectives.modified_at")?,
        deleted_at: parse_opt_utc_col(deleted_at, "perspectives.deleted_at")?,
    })
}

fn load_active_perspective(conn: &Connection, id: Uuid) -> CoreResult<Option<Perspective>> {
    let sql = format!(
        "SELECT {PERSPECTIVE_COLUMNS}
         FROM perspectives
         WHERE id = ?1 AND deleted_at IS NULL"
    );
    let raw = conn
        .query_row(&sql, [id.to_string()], extract_raw_perspective_row)
        .optional()?;
    raw.map(decode_perspective).transpose()
}

/// Loads every active perspective as reorder siblings. Perspectives form a single flat list (no
/// parent column), so the folder/tag sibling loader keyed by a parent column does not apply.
fn load_perspective_siblings(conn: &Connection) -> CoreResult<Vec<SiblingEntry>> {
    let mut stmt = conn.prepare(
        "SELECT id, sort_key, modified_at
         FROM perspectives
         WHERE deleted_at IS NULL
         ORDER BY sort_key ASC, created_at ASC, id ASC",
    )?;
    let raw_rows: Vec<(String, String, String)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;

    raw_rows
        .into_iter()
        .map(|(id, sort_key, modified_at)| {
            Ok(SiblingEntry {
                id: parse_uuid_col(id, "perspectives.id")?,
                sort_key,
                modified_at: parse_utc_col(modified_at, "perspectives.modified_at")?,
            })
        })
        .collect()
}
