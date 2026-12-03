//! Project repository operations (`projects` table).

use rusqlite::{Connection, OptionalExtension};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::{
    FloatingLocalDateTime, Project, ProjectStatus, ProjectSummary, ProjectType, UtcTimestamp,
};
use crate::error::{CoreError, CoreResult};
use crate::storage::helpers::{
    advance_from_max, apply_reorder_plan, compute_insert_sort_key, decode_project,
    extract_raw_project_row, load_single_parent_siblings, normalize_optional_note, normalize_title,
    parse_u64_col, parse_utc_col, parse_uuid_col, plan_sibling_reorder, query_active_entity_exists,
};
use crate::storage::{EntityId, InsertPosition, Storage};

/// Default periodic review cadence (7 days) applied to new projects.
pub const DEFAULT_REVIEW_INTERVAL_DAYS: u32 = 7;

/// Input payload for creating a new project.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct CreateProjectInput {
    pub title: String,
    pub note: Option<String>,
    pub folder_id: Option<Uuid>,
    pub project_type: ProjectType,
    pub defer_at: Option<FloatingLocalDateTime>,
    pub due_at: Option<FloatingLocalDateTime>,
    pub flagged: bool,
    /// Review interval in days; defaults to `Some(7)` via [`Default`]. Pass `None` to disable.
    pub review_interval_days: Option<u32>,
    pub position: InsertPosition,
}

impl Default for CreateProjectInput {
    fn default() -> Self {
        Self {
            title: String::new(),
            note: None,
            folder_id: None,
            project_type: ProjectType::Parallel,
            defer_at: None,
            due_at: None,
            flagged: false,
            review_interval_days: Some(DEFAULT_REVIEW_INTERVAL_DAYS),
            position: InsertPosition::Back,
        }
    }
}

/// Partial update payload for modifying an existing non-deleted project.
#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct UpdateProjectInput {
    pub title: Option<String>,
    /// `None` = unchanged, `Some(None)` = clear note, `Some(Some(text))` = set note.
    pub note: Option<Option<String>>,
    /// `None` = unchanged, `Some(None)` = move to root, `Some(Some(id))` = move into folder.
    pub folder_id: Option<Option<Uuid>>,
    pub project_type: Option<ProjectType>,
    pub status: Option<ProjectStatus>,
    /// `None` = unchanged, `Some(None)` = clear defer date, `Some(Some(dt))` = set defer date.
    pub defer_at: Option<Option<FloatingLocalDateTime>>,
    /// `None` = unchanged, `Some(None)` = clear due date, `Some(Some(dt))` = set due date.
    pub due_at: Option<Option<FloatingLocalDateTime>>,
    pub flagged: Option<bool>,
    /// `None` = unchanged, `Some(None)` = disable review, `Some(Some(days))` = set positive interval.
    pub review_interval_days: Option<Option<u32>>,
    pub last_reviewed_at: Option<Option<UtcTimestamp>>,
}

impl Storage {
    /// Creates a new active project with UUID v4 primary key, fractional `sort_key`,
    /// default 7-day review interval (configurable via `input.review_interval_days`),
    /// and `last_reviewed_at = created_at`.
    pub fn create_project(&mut self, input: CreateProjectInput) -> CoreResult<Project> {
        let title = normalize_title(&input.title, "project")?;
        let note = normalize_optional_note(input.note);
        if input.review_interval_days == Some(0) {
            return Err(CoreError::Validation(
                "review_interval_days must be greater than 0".to_string(),
            ));
        }

        let tx = self.conn.transaction()?;

        if let Some(folder_id) = input.folder_id
            && !query_active_entity_exists(&tx, "folders", folder_id)?
        {
            return Err(CoreError::NotFound(format!("folder '{folder_id}'")));
        }

        let siblings = load_single_parent_siblings(&tx, "projects", "folder_id", input.folder_id)?;
        let sort_key = compute_insert_sort_key(&siblings, input.position)?;

        let id = Uuid::new_v4();
        let now = UtcTimestamp::now();
        let folder_str = input.folder_id.map(|fid| fid.to_string());
        let review_days_i64 = input.review_interval_days.map(i64::from);

        tx.execute(
            "INSERT INTO projects (
                id, title, note, folder_id, sort_key,
                project_type, status, defer_at, due_at, flagged,
                review_interval_days, last_reviewed_at, completed_at, dropped_at,
                created_at, modified_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, 'active', ?7, ?8, ?9,
                ?10, ?11, NULL, NULL,
                ?12, ?13
             )",
            (
                id.to_string(),
                &title,
                note.as_deref(),
                folder_str.as_deref(),
                &sort_key,
                input.project_type.as_str(),
                input.defer_at.as_ref().map(FloatingLocalDateTime::as_str),
                input.due_at.as_ref().map(FloatingLocalDateTime::as_str),
                i64::from(input.flagged),
                review_days_i64,
                Some(now.as_str()),
                now.as_str(),
                now.as_str(),
            ),
        )?;

        tx.commit()?;

        Ok(Project {
            id,
            title,
            note,
            folder_id: input.folder_id,
            sort_key,
            project_type: input.project_type,
            status: ProjectStatus::Active,
            defer_at: input.defer_at,
            due_at: input.due_at,
            flagged: input.flagged,
            review_interval_days: input.review_interval_days,
            last_reviewed_at: Some(now.clone()),
            completed_at: None,
            dropped_at: None,
            created_at: now.clone(),
            modified_at: now,
            deleted_at: None,
        })
    }

    /// Retrieves a non-soft-deleted project by ID.
    pub fn get_project(&self, id: impl EntityId) -> CoreResult<Option<Project>> {
        let uuid = id.parse_uuid()?;
        load_active_project(&self.conn, uuid)
    }

    /// Updates a non-soft-deleted project's attributes and/or status while enforcing
    /// mutual exclusivity between `completed_at` and `dropped_at` and strictly advancing
    /// `modified_at`.
    pub fn update_project(
        &mut self,
        id: impl EntityId,
        input: UpdateProjectInput,
    ) -> CoreResult<Project> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_project(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("project '{uuid}'")))?;

        let new_title = match input.title {
            Some(raw) => normalize_title(&raw, "project")?,
            None => existing.title.clone(),
        };
        let new_note = match input.note {
            Some(opt) => normalize_optional_note(opt),
            None => existing.note.clone(),
        };

        let new_review_interval_days = match input.review_interval_days {
            Some(Some(0)) => {
                return Err(CoreError::Validation(
                    "review_interval_days must be greater than 0".to_string(),
                ));
            }
            Some(opt) => opt,
            None => existing.review_interval_days,
        };

        let mut new_folder_id = existing.folder_id;
        let mut new_sort_key = existing.sort_key.clone();
        if let Some(requested_folder) = input.folder_id
            && requested_folder != existing.folder_id
        {
            if let Some(fid) = requested_folder
                && !query_active_entity_exists(&tx, "folders", fid)?
            {
                return Err(CoreError::NotFound(format!("folder '{fid}'")));
            }
            let target_siblings =
                load_single_parent_siblings(&tx, "projects", "folder_id", requested_folder)?;
            new_sort_key = compute_insert_sort_key(&target_siblings, InsertPosition::Back)?;
            new_folder_id = requested_folder;
        }

        let new_project_type = input.project_type.unwrap_or(existing.project_type);
        let new_status = input.status.unwrap_or(existing.status);
        let new_defer_at = input.defer_at.unwrap_or_else(|| existing.defer_at.clone());
        let new_due_at = input.due_at.unwrap_or_else(|| existing.due_at.clone());
        let new_flagged = input.flagged.unwrap_or(existing.flagged);
        let new_last_reviewed_at = input
            .last_reviewed_at
            .unwrap_or_else(|| existing.last_reviewed_at.clone());

        let next_modified = existing.modified_at.advance_monotonically();

        // Enforce strict mutual exclusion between completed_at and dropped_at.
        let (new_completed_at, new_dropped_at) = match new_status {
            ProjectStatus::Active | ProjectStatus::OnHold => (None, None),
            ProjectStatus::Completed => (
                Some(
                    existing
                        .completed_at
                        .clone()
                        .unwrap_or_else(|| next_modified.clone()),
                ),
                None,
            ),
            ProjectStatus::Dropped => (
                None,
                Some(
                    existing
                        .dropped_at
                        .clone()
                        .unwrap_or_else(|| next_modified.clone()),
                ),
            ),
        };

        let folder_str = new_folder_id.map(|fid| fid.to_string());
        let review_days_i64 = new_review_interval_days.map(i64::from);

        tx.execute(
            "UPDATE projects
             SET title = ?1,
                 note = ?2,
                 folder_id = ?3,
                 sort_key = ?4,
                 project_type = ?5,
                 status = ?6,
                 defer_at = ?7,
                 due_at = ?8,
                 flagged = ?9,
                 review_interval_days = ?10,
                 last_reviewed_at = ?11,
                 completed_at = ?12,
                 dropped_at = ?13,
                 modified_at = ?14
             WHERE id = ?15",
            (
                &new_title,
                new_note.as_deref(),
                folder_str.as_deref(),
                &new_sort_key,
                new_project_type.as_str(),
                new_status.as_str(),
                new_defer_at.as_ref().map(FloatingLocalDateTime::as_str),
                new_due_at.as_ref().map(FloatingLocalDateTime::as_str),
                i64::from(new_flagged),
                review_days_i64,
                new_last_reviewed_at.as_ref().map(UtcTimestamp::as_str),
                new_completed_at.as_ref().map(UtcTimestamp::as_str),
                new_dropped_at.as_ref().map(UtcTimestamp::as_str),
                next_modified.as_str(),
                uuid.to_string(),
            ),
        )?;

        tx.commit()?;

        Ok(Project {
            id: existing.id,
            title: new_title,
            note: new_note,
            folder_id: new_folder_id,
            sort_key: new_sort_key,
            project_type: new_project_type,
            status: new_status,
            defer_at: new_defer_at,
            due_at: new_due_at,
            flagged: new_flagged,
            review_interval_days: new_review_interval_days,
            last_reviewed_at: new_last_reviewed_at,
            completed_at: new_completed_at,
            dropped_at: new_dropped_at,
            created_at: existing.created_at,
            modified_at: next_modified,
            deleted_at: None,
        })
    }

    /// Reorders a non-deleted project among sibling projects sharing the same `folder_id`.
    pub fn reorder_project(
        &mut self,
        id: impl EntityId,
        prev_id: Option<Uuid>,
        next_id: Option<Uuid>,
    ) -> CoreResult<Project> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_project(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("project '{uuid}'")))?;

        let siblings =
            load_single_parent_siblings(&tx, "projects", "folder_id", existing.folder_id)?;
        let plan = plan_sibling_reorder(&siblings, uuid, prev_id, next_id)?;
        apply_reorder_plan(&tx, "projects", &siblings, uuid, plan)?;

        let updated = load_active_project(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("project '{uuid}'")))?;
        tx.commit()?;
        Ok(updated)
    }

    /// Soft-deletes a project transactionally, cascading soft-deletion to all non-deleted
    /// tasks in the project and all active `task_tags` attached to those tasks while strictly
    /// advancing `modified_at` on every modified row.
    pub fn soft_delete_project(&mut self, id: impl EntityId) -> CoreResult<Project> {
        let uuid = id.parse_uuid()?;
        let tx = self.conn.transaction()?;

        let existing = load_active_project(&tx, uuid)?
            .ok_or_else(|| CoreError::NotFound(format!("project '{uuid}'")))?;

        let task_rows: Vec<(Uuid, UtcTimestamp)> = {
            let mut stmt = tx.prepare(
                "SELECT id, modified_at
                 FROM tasks
                 WHERE project_id = ?1 AND deleted_at IS NULL",
            )?;
            let raw: Vec<(String, String)> = stmt
                .query_map([uuid.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            raw.into_iter()
                .map(|(tid, tmod)| {
                    Ok((
                        parse_uuid_col(tid, "tasks.id")?,
                        parse_utc_col(tmod, "tasks.modified_at")?,
                    ))
                })
                .collect::<CoreResult<_>>()?
        };

        let task_tag_rows: Vec<(Uuid, UtcTimestamp)> = {
            let mut stmt = tx.prepare(
                "SELECT tt.id, tt.modified_at
                 FROM task_tags tt
                 JOIN tasks t ON t.id = tt.task_id
                 WHERE t.project_id = ?1 AND tt.deleted_at IS NULL",
            )?;
            let raw: Vec<(String, String)> = stmt
                .query_map([uuid.to_string()], |row| Ok((row.get(0)?, row.get(1)?)))?
                .collect::<rusqlite::Result<_>>()?;
            raw.into_iter()
                .map(|(ttid, ttmod)| {
                    Ok((
                        parse_uuid_col(ttid, "task_tags.id")?,
                        parse_utc_col(ttmod, "task_tags.modified_at")?,
                    ))
                })
                .collect::<CoreResult<_>>()?
        };

        let commit_ts = advance_from_max(
            std::iter::once(existing.modified_at.clone())
                .chain(task_rows.iter().map(|(_, m)| m.clone()))
                .chain(task_tag_rows.iter().map(|(_, m)| m.clone())),
        );

        for (tt_id, _) in task_tag_rows {
            tx.execute(
                "UPDATE task_tags SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
                (commit_ts.as_str(), tt_id.to_string()),
            )?;
        }

        for (task_id, _) in task_rows {
            tx.execute(
                "UPDATE tasks SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
                (commit_ts.as_str(), task_id.to_string()),
            )?;
        }

        tx.execute(
            "UPDATE projects SET deleted_at = ?1, modified_at = ?1 WHERE id = ?2",
            (commit_ts.as_str(), uuid.to_string()),
        )?;

        tx.commit()?;

        Ok(Project {
            deleted_at: Some(commit_ts.clone()),
            modified_at: commit_ts,
            ..existing
        })
    }

    /// Lists non-deleted projects with their active remaining task counts in a single
    /// zero-N+1 query, deterministically ordered by `sort_key ASC, created_at ASC, id ASC`.
    ///
    /// When `include_closed` is `false`, returns `active` and `on_hold` projects only.
    /// When `include_closed` is `true`, also includes `completed` and `dropped` projects.
    pub fn list_projects(&self, include_closed: bool) -> CoreResult<Vec<ProjectSummary>> {
        let mut stmt = self.conn.prepare(
            "SELECT
                p.id, p.title, p.note, p.folder_id, p.sort_key,
                p.project_type, p.status, p.defer_at, p.due_at, p.flagged,
                p.review_interval_days, p.last_reviewed_at, p.completed_at, p.dropped_at,
                p.created_at, p.modified_at, p.deleted_at,
                COUNT(t.id) AS remaining_task_count
             FROM projects p
             LEFT JOIN tasks t
               ON t.project_id = p.id
              AND t.deleted_at IS NULL
              AND t.completed_at IS NULL
              AND t.dropped_at IS NULL
             WHERE p.deleted_at IS NULL
               AND (?1 = 1 OR p.status IN ('active', 'on_hold'))
             GROUP BY p.id
             ORDER BY p.sort_key ASC, p.created_at ASC, p.id ASC",
        )?;

        let raw_rows = stmt
            .query_map([i64::from(include_closed)], |row| {
                let raw_project = extract_raw_project_row(row)?;
                let count: i64 = row.get(17)?;
                Ok((raw_project, count))
            })?
            .collect::<rusqlite::Result<Vec<_>>>()?;

        let due_soon_days = crate::storage::load_due_soon_days(&self.conn)?;

        raw_rows
            .into_iter()
            .map(|(raw_project, count)| {
                Ok(ProjectSummary {
                    project: decode_project(raw_project)?,
                    remaining_task_count: parse_u64_col(count, "remaining_task_count")?,
                    due_soon_days,
                })
            })
            .collect()
    }
}

fn load_active_project(conn: &Connection, id: Uuid) -> CoreResult<Option<Project>> {
    let raw = conn
        .query_row(
            "SELECT
                id, title, note, folder_id, sort_key,
                project_type, status, defer_at, due_at, flagged,
                review_interval_days, last_reviewed_at, completed_at, dropped_at,
                created_at, modified_at, deleted_at
             FROM projects
             WHERE id = ?1 AND deleted_at IS NULL",
            [id.to_string()],
            extract_raw_project_row,
        )
        .optional()?;
    raw.map(decode_project).transpose()
}
