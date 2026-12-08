//! Single-transaction / atomic-savepoint batch importer for structured outline documents
//! (`OPT-21`).
//!
//! Imports a [`ParsedOutlineDocument`] (parsed from Markdown Checklist, OmniFocus TaskPaper, or
//! indented plain text) into SQLite atomically, creating projects, multi-level task trees, and
//! any missing active tags while binding `task_tags` in exact encounter order.

use std::collections::{HashMap, HashSet};

use chrono::{DateTime, Local, TimeZone, Utc};
use rusqlite::{Connection, OptionalExtension, params};
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::outline_text::{OutlineProjectNode, OutlineTaskNode, ParsedOutlineDocument};
use crate::domain::{
    FloatingLocalDateTime, OrderMode, ProjectStatus, ProjectType, TaskLifecycleStatus,
    UtcTimestamp, generate_n_sort_keys_between, sort_key_between,
};
use crate::error::{CoreError, CoreResult};
use crate::storage::Storage;
use crate::storage::helpers::{
    MAX_HIERARCHY_DEPTH, ensure_hierarchy_depth_within_limit, measure_ancestor_chain_depth,
    normalize_optional_note, normalize_title, parse_opt_uuid_col, parse_uuid_col,
    query_active_entity_exists,
};

/// Destination strategy for [`Storage::import_parsed_outline`].
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutlineImportTarget {
    /// Import standalone root tasks into Inbox (`project_id = None`).
    /// If the document also declares explicit `Project:` blocks, each project is created at the
    /// workspace root (`folder_id = None`) with its tasks attached.
    #[default]
    Inbox,
    /// Import into an existing active/non-deleted project, optionally nested beneath an existing
    /// parent task (`parent_task_id`) inside that project.
    ///
    /// Explicit `Project:` blocks in the document are converted into action-group tasks inside
    /// `project_id` so targeting a specific project never leaks top-level projects unexpectedly.
    Project {
        project_id: Uuid,
        parent_task_id: Option<Uuid>,
    },
    /// Create new projects for `doc.projects` inside an optional `folder_id` (`None` = root),
    /// while placing any standalone `doc.root_tasks` into Inbox.
    CreateProjects { folder_id: Option<Uuid> },
}

/// Summary of all entity IDs created by [`Storage::import_parsed_outline`], structured so
/// `UndoStack` can soft-delete the entire batch in a single undoable command.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineImportOutcome {
    /// Newly created project IDs in outline order.
    pub created_project_ids: Vec<Uuid>,
    /// Newly created top-level task IDs (root tasks in Inbox, direct children under the target
    /// project/parent task, and top-level tasks of newly created projects).
    pub created_root_task_ids: Vec<Uuid>,
    /// All newly created task IDs (roots + every nested subtask) in pre-order traversal order.
    pub created_all_task_ids: Vec<Uuid>,
    /// Newly created active tag IDs (pre-existing matched tags are reused and omitted here).
    pub created_tag_ids: Vec<Uuid>,
}

/// RAII SQLite savepoint guard operating on `&Connection`.
///
/// When called outside an explicit transaction, SQLite's `SAVEPOINT` acts as a full atomic
/// transaction; when nested inside an existing transaction, it provides atomic partial rollback.
struct SavepointGuard<'a> {
    conn: &'a Connection,
    name: &'static str,
    committed: bool,
}

impl<'a> SavepointGuard<'a> {
    fn begin(conn: &'a Connection, name: &'static str) -> CoreResult<Self> {
        conn.execute_batch(&format!("SAVEPOINT {name};"))?;
        Ok(Self {
            conn,
            name,
            committed: false,
        })
    }

    fn commit(mut self) -> CoreResult<()> {
        self.conn
            .execute_batch(&format!("RELEASE SAVEPOINT {};", self.name))?;
        self.committed = true;
        Ok(())
    }
}

impl Drop for SavepointGuard<'_> {
    fn drop(&mut self) {
        if !self.committed {
            let _ = self.conn.execute_batch(&format!(
                "ROLLBACK TO SAVEPOINT {0}; RELEASE SAVEPOINT {0};",
                self.name
            ));
        }
    }
}

struct TagResolver<'a> {
    conn: &'a Connection,
    by_title: HashMap<String, Uuid>,
    last_root_sort_key: Option<String>,
    now: UtcTimestamp,
    created_tag_ids: Vec<Uuid>,
}

impl<'a> TagResolver<'a> {
    fn load(conn: &'a Connection, now: UtcTimestamp) -> CoreResult<Self> {
        let mut by_title = HashMap::new();
        let mut stmt = conn.prepare(
            "SELECT id, title, sort_key, parent_tag_id
             FROM tags
             WHERE deleted_at IS NULL
             ORDER BY sort_key ASC, created_at ASC, id ASC",
        )?;
        let rows: Vec<(String, String, String, Option<String>)> = stmt
            .query_map([], |row| {
                Ok((row.get(0)?, row.get(1)?, row.get(2)?, row.get(3)?))
            })?
            .collect::<rusqlite::Result<_>>()?;

        let mut last_root_sort_key: Option<String> = None;
        for (id_raw, title, sort_key, parent_raw) in rows {
            let id = parse_uuid_col(id_raw, "tags.id")?;
            if parent_raw.is_none() {
                last_root_sort_key = Some(sort_key);
            }
            by_title.entry(title).or_insert(id);
        }

        Ok(Self {
            conn,
            by_title,
            last_root_sort_key,
            now,
            created_tag_ids: Vec::new(),
        })
    }

    fn resolve_or_create(&mut self, raw_title: &str) -> CoreResult<Uuid> {
        let title = normalize_title(raw_title, "tag")?;
        if let Some(&existing_id) = self.by_title.get(&title) {
            return Ok(existing_id);
        }

        let sort_key = sort_key_between(self.last_root_sort_key.as_deref(), None)?;
        let id = Uuid::new_v4();
        self.conn.execute(
            "INSERT INTO tags (
                id, title, sort_key, parent_tag_id, status,
                children_mutually_exclusive, created_at, modified_at
             ) VALUES (?1, ?2, ?3, NULL, 'active', 0, ?4, ?5)",
            params![
                id.to_string(),
                &title,
                &sort_key,
                self.now.as_str(),
                self.now.as_str(),
            ],
        )?;
        self.last_root_sort_key = Some(sort_key);
        self.by_title.insert(title, id);
        self.created_tag_ids.push(id);
        Ok(id)
    }
}

impl Storage {
    /// Atomically imports a [`ParsedOutlineDocument`] into SQLite inside a single atomic savepoint
    /// transaction.
    ///
    /// - Creates projects, multi-level parent/child task trees, and missing active tags while
    ///   reusing existing active tags with matching titles.
    /// - Preserves exact sibling order via batch fractional `sort_key` generation.
    /// - Validates target container existence and [`MAX_HIERARCHY_DEPTH`] (`32`) before committing;
    ///   any validation or database error rolls back the entire batch cleanly.
    pub fn import_parsed_outline(
        &self,
        doc: &ParsedOutlineDocument,
        target: OutlineImportTarget,
    ) -> Result<OutlineImportOutcome, CoreError> {
        let savepoint = SavepointGuard::begin(&self.conn, "fovea_outline_import")?;
        let now = UtcTimestamp::now();
        let default_review_interval_days = self.get_default_review_interval_days()?;
        let mut tag_resolver = TagResolver::load(&self.conn, now.clone())?;
        let mut outcome = OutlineImportOutcome::default();

        match target {
            OutlineImportTarget::Inbox => {
                insert_task_forest(
                    &self.conn,
                    &doc.root_tasks,
                    None,
                    None,
                    0,
                    &now,
                    &mut tag_resolver,
                    &mut outcome,
                    true,
                )?;
                insert_projects_batch(
                    &self.conn,
                    &doc.projects,
                    None,
                    default_review_interval_days,
                    &now,
                    &mut tag_resolver,
                    &mut outcome,
                )?;
            }
            OutlineImportTarget::Project {
                project_id,
                parent_task_id,
            } => {
                if !query_active_entity_exists(&self.conn, "projects", project_id)? {
                    return Err(CoreError::NotFound(format!("project '{project_id}'")));
                }

                let parent_depth = if let Some(pid) = parent_task_id {
                    let parent_project_id = fetch_active_task_project(&self.conn, pid)?
                        .ok_or_else(|| CoreError::NotFound(format!("task '{pid}'")))?;
                    if parent_project_id != Some(project_id) {
                        return Err(CoreError::Validation(
                            "parent_task_id must belong to the target project_id".to_string(),
                        ));
                    }
                    measure_ancestor_chain_depth("task", None, pid, |node_id| {
                        fetch_active_task_parent(&self.conn, node_id)
                    })?
                } else {
                    0
                };

                // Convert any explicit `Project:` blocks into action-group tasks inside the
                // target project so targeting an existing project never leaks top-level projects.
                let mut combined_tasks: Vec<OutlineTaskNode> =
                    Vec::with_capacity(doc.root_tasks.len() + doc.projects.len());
                combined_tasks.extend(doc.root_tasks.iter().cloned());
                for proj_node in &doc.projects {
                    combined_tasks.push(project_node_as_action_group(proj_node));
                }

                for node in &combined_tasks {
                    let height = node.subtree_height();
                    ensure_hierarchy_depth_within_limit("task", parent_depth, height)?;
                }

                insert_task_forest(
                    &self.conn,
                    &combined_tasks,
                    Some(project_id),
                    parent_task_id,
                    parent_depth,
                    &now,
                    &mut tag_resolver,
                    &mut outcome,
                    true,
                )?;
            }
            OutlineImportTarget::CreateProjects { folder_id } => {
                if let Some(fid) = folder_id
                    && !query_active_entity_exists(&self.conn, "folders", fid)?
                {
                    return Err(CoreError::NotFound(format!("folder '{fid}'")));
                }

                insert_projects_batch(
                    &self.conn,
                    &doc.projects,
                    folder_id,
                    default_review_interval_days,
                    &now,
                    &mut tag_resolver,
                    &mut outcome,
                )?;
                insert_task_forest(
                    &self.conn,
                    &doc.root_tasks,
                    None,
                    None,
                    0,
                    &now,
                    &mut tag_resolver,
                    &mut outcome,
                    true,
                )?;
            }
        }

        outcome.created_tag_ids = tag_resolver.created_tag_ids;
        savepoint.commit()?;
        Ok(outcome)
    }
}

fn project_node_as_action_group(project: &OutlineProjectNode) -> OutlineTaskNode {
    let status = match project.status {
        ProjectStatus::Completed => TaskLifecycleStatus::Completed,
        ProjectStatus::Dropped => TaskLifecycleStatus::Dropped,
        ProjectStatus::Active | ProjectStatus::OnHold => TaskLifecycleStatus::Active,
    };
    let order_mode = match project.project_type {
        ProjectType::Sequential => OrderMode::Sequential,
        ProjectType::Parallel | ProjectType::SingleActions => OrderMode::Parallel,
    };
    OutlineTaskNode {
        title: project.title.clone(),
        note: project.note.clone(),
        status,
        order_mode,
        defer_at: project.defer_at.clone(),
        planned_at: project.planned_at.clone(),
        due_at: project.due_at.clone(),
        flagged: project.flagged,
        estimated_minutes: None,
        done_at: None,
        tags: Vec::new(),
        children: project.tasks.clone(),
    }
}

fn insert_projects_batch(
    conn: &Connection,
    projects: &[OutlineProjectNode],
    folder_id: Option<Uuid>,
    default_review_interval_days: Option<u32>,
    now: &UtcTimestamp,
    tag_resolver: &mut TagResolver<'_>,
    outcome: &mut OutlineImportOutcome,
) -> CoreResult<()> {
    if projects.is_empty() {
        return Ok(());
    }

    let last_sort_key = load_last_project_sort_key(conn, folder_id)?;
    let sort_keys = generate_n_sort_keys_between(last_sort_key.as_deref(), None, projects.len())?;
    let folder_str = folder_id.map(|fid| fid.to_string());
    let review_days_i64 = default_review_interval_days.map(i64::from);

    for (project_node, sort_key) in projects.iter().zip(sort_keys.iter()) {
        let title = normalize_title(&project_node.title, "project")?;
        let note = normalize_optional_note(project_node.note.clone());
        let project_id = Uuid::new_v4();

        let (completed_at, dropped_at) = match project_node.status {
            ProjectStatus::Active | ProjectStatus::OnHold => (None, None),
            ProjectStatus::Completed => (Some(now.as_str()), None),
            ProjectStatus::Dropped => (None, Some(now.as_str())),
        };

        conn.execute(
            "INSERT INTO projects (
                id, title, note, folder_id, sort_key,
                project_type, status, defer_at, planned_at, due_at, flagged, auto_complete,
                review_interval_days, last_reviewed_at, next_review_at, completed_at, dropped_at,
                created_at, modified_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10, ?11, ?12,
                ?13, ?14, NULL, ?15, ?16,
                ?17, ?18
             )",
            params![
                project_id.to_string(),
                &title,
                note.as_deref(),
                folder_str.as_deref(),
                sort_key,
                project_node.project_type.as_str(),
                project_node.status.as_str(),
                project_node
                    .defer_at
                    .as_ref()
                    .map(FloatingLocalDateTime::as_str),
                project_node
                    .planned_at
                    .as_ref()
                    .map(FloatingLocalDateTime::as_str),
                project_node
                    .due_at
                    .as_ref()
                    .map(FloatingLocalDateTime::as_str),
                i64::from(project_node.flagged),
                i64::from(project_node.auto_complete),
                review_days_i64,
                Some(now.as_str()),
                completed_at,
                dropped_at,
                now.as_str(),
                now.as_str(),
            ],
        )?;

        outcome.created_project_ids.push(project_id);

        insert_task_forest(
            conn,
            &project_node.tasks,
            Some(project_id),
            None,
            0,
            now,
            tag_resolver,
            outcome,
            true,
        )?;
    }

    Ok(())
}

#[allow(clippy::too_many_arguments)]
fn insert_task_forest(
    conn: &Connection,
    tasks: &[OutlineTaskNode],
    project_id: Option<Uuid>,
    parent_task_id: Option<Uuid>,
    parent_depth: usize,
    now: &UtcTimestamp,
    tag_resolver: &mut TagResolver<'_>,
    outcome: &mut OutlineImportOutcome,
    record_as_roots: bool,
) -> CoreResult<()> {
    if tasks.is_empty() {
        return Ok(());
    }

    let next_depth = parent_depth + 1;
    if next_depth > MAX_HIERARCHY_DEPTH {
        return Err(CoreError::Validation(format!(
            "task hierarchy depth exceeds maximum of {MAX_HIERARCHY_DEPTH} levels"
        )));
    }

    let last_sort_key = load_last_task_sort_key(conn, project_id, parent_task_id)?;
    let sort_keys = generate_n_sort_keys_between(last_sort_key.as_deref(), None, tasks.len())?;
    let project_str = project_id.map(|pid| pid.to_string());
    let parent_str = parent_task_id.map(|pid| pid.to_string());

    for (task_node, sort_key) in tasks.iter().zip(sort_keys.iter()) {
        let title = normalize_title(&task_node.title, "task")?;
        let note = normalize_optional_note(task_node.note.clone());
        let task_id = Uuid::new_v4();
        let estimated_i64 = task_node.estimated_minutes.map(i64::from);

        let completed_at_ts: Option<UtcTimestamp> = match task_node.status {
            TaskLifecycleStatus::Completed => Some(resolve_done_timestamp(task_node, now)),
            TaskLifecycleStatus::Active | TaskLifecycleStatus::Dropped => None,
        };
        let dropped_at_ts: Option<&str> = match task_node.status {
            TaskLifecycleStatus::Dropped => Some(now.as_str()),
            TaskLifecycleStatus::Active | TaskLifecycleStatus::Completed => None,
        };

        conn.execute(
            "INSERT INTO tasks (
                id, title, note, project_id, parent_task_id,
                order_mode, sort_key, defer_at, planned_at, due_at, flagged,
                estimated_minutes, repeat_rule, notification_offsets_json,
                completed_at, dropped_at, created_at, modified_at
             ) VALUES (
                ?1, ?2, ?3, ?4, ?5,
                ?6, ?7, ?8, ?9, ?10, ?11,
                ?12, NULL, NULL,
                ?13, ?14, ?15, ?16
             )",
            params![
                task_id.to_string(),
                &title,
                note.as_deref(),
                project_str.as_deref(),
                parent_str.as_deref(),
                task_node.order_mode.as_str(),
                sort_key,
                task_node
                    .defer_at
                    .as_ref()
                    .map(FloatingLocalDateTime::as_str),
                task_node
                    .planned_at
                    .as_ref()
                    .map(FloatingLocalDateTime::as_str),
                task_node.due_at.as_ref().map(FloatingLocalDateTime::as_str),
                i64::from(task_node.flagged),
                estimated_i64,
                completed_at_ts.as_ref().map(UtcTimestamp::as_str),
                dropped_at_ts,
                now.as_str(),
                now.as_str(),
            ],
        )?;

        // Resolve/create and bind tags in exact encounter order.
        if !task_node.tags.is_empty() {
            let mut unique_tag_ids: Vec<Uuid> = Vec::with_capacity(task_node.tags.len());
            let mut seen: HashSet<Uuid> = HashSet::with_capacity(task_node.tags.len());
            for raw_tag in &task_node.tags {
                if raw_tag.trim().is_empty() {
                    continue;
                }
                let tag_id = tag_resolver.resolve_or_create(raw_tag)?;
                if seen.insert(tag_id) {
                    unique_tag_ids.push(tag_id);
                }
            }

            if !unique_tag_ids.is_empty() {
                let tt_keys = generate_n_sort_keys_between(None, None, unique_tag_ids.len())?;
                for (tag_id, tt_key) in unique_tag_ids.into_iter().zip(tt_keys.iter()) {
                    let link_id = Uuid::new_v4();
                    conn.execute(
                        "INSERT INTO task_tags (id, task_id, tag_id, sort_key, created_at, modified_at)
                         VALUES (?1, ?2, ?3, ?4, ?5, ?6)",
                        params![
                            link_id.to_string(),
                            task_id.to_string(),
                            tag_id.to_string(),
                            tt_key,
                            now.as_str(),
                            now.as_str(),
                        ],
                    )?;
                }
            }
        }

        if record_as_roots {
            outcome.created_root_task_ids.push(task_id);
        }
        outcome.created_all_task_ids.push(task_id);

        if !task_node.children.is_empty() {
            insert_task_forest(
                conn,
                &task_node.children,
                project_id,
                Some(task_id),
                next_depth,
                now,
                tag_resolver,
                outcome,
                false,
            )?;
        }
    }

    Ok(())
}

fn resolve_done_timestamp(task: &OutlineTaskNode, fallback: &UtcTimestamp) -> UtcTimestamp {
    let Some(done_dt) = &task.done_at else {
        return fallback.clone();
    };
    let naive = done_dt.to_naive();
    let utc_dt = Local
        .from_local_datetime(&naive)
        .earliest()
        .map(|dt| dt.with_timezone(&Utc))
        .unwrap_or_else(|| DateTime::<Utc>::from_naive_utc_and_offset(naive, Utc));
    UtcTimestamp::from_datetime(utc_dt).unwrap_or_else(|_| fallback.clone())
}

fn load_last_project_sort_key(
    conn: &Connection,
    folder_id: Option<Uuid>,
) -> CoreResult<Option<String>> {
    let folder_str = folder_id.map(|fid| fid.to_string());
    let key: Option<String> = conn
        .query_row(
            "SELECT sort_key
             FROM projects
             WHERE deleted_at IS NULL AND folder_id IS ?1
             ORDER BY sort_key DESC, created_at DESC, id DESC
             LIMIT 1",
            [folder_str],
            |row| row.get(0),
        )
        .optional()?;
    Ok(key)
}

fn load_last_task_sort_key(
    conn: &Connection,
    project_id: Option<Uuid>,
    parent_task_id: Option<Uuid>,
) -> CoreResult<Option<String>> {
    let project_str = project_id.map(|pid| pid.to_string());
    let parent_str = parent_task_id.map(|pid| pid.to_string());
    let key: Option<String> = conn
        .query_row(
            "SELECT sort_key
             FROM tasks
             WHERE deleted_at IS NULL
               AND project_id IS ?1
               AND parent_task_id IS ?2
             ORDER BY sort_key DESC, created_at DESC, id DESC
             LIMIT 1",
            (project_str, parent_str),
            |row| row.get(0),
        )
        .optional()?;
    Ok(key)
}

fn fetch_active_task_project(conn: &Connection, task_id: Uuid) -> CoreResult<Option<Option<Uuid>>> {
    let raw: Option<Option<String>> = conn
        .query_row(
            "SELECT project_id FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
            [task_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    match raw {
        Some(opt) => Ok(Some(parse_opt_uuid_col(opt, "tasks.project_id")?)),
        None => Ok(None),
    }
}

fn fetch_active_task_parent(conn: &Connection, node_id: Uuid) -> CoreResult<Option<Uuid>> {
    let raw: Option<Option<String>> = conn
        .query_row(
            "SELECT parent_task_id FROM tasks WHERE id = ?1 AND deleted_at IS NULL",
            [node_id.to_string()],
            |row| row.get(0),
        )
        .optional()?;
    match raw {
        Some(opt) => parse_opt_uuid_col(opt, "tasks.parent_task_id"),
        None => Ok(None),
    }
}

// ---------------------------------------------------------------------------
// Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use uuid::Uuid;

    use super::{OutlineImportTarget, Storage};
    use crate::domain::outline_text::{
        OutlineExportFormat, export_project_to_outline, export_tasks_to_outline,
        parse_structured_outline,
    };
    use crate::domain::{
        ProjectType, TaskLifecycleStatus, TaskViewFilter, normalize_defer_at, normalize_due_at,
    };
    use crate::error::CoreError;
    use crate::storage::{CreateFolderInput, CreateProjectInput, CreateTagInput, CreateTaskInput};

    fn sample_now() -> chrono::NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap()
    }

    #[test]
    fn imports_markdown_checklist_into_inbox_with_nested_subtasks_tags_and_notes() {
        let mut storage = Storage::open_in_memory().expect("in-memory db");
        let existing_tag = storage
            .create_tag(CreateTagInput {
                title: "工作".to_string(),
                ..CreateTagInput::default()
            })
            .expect("create existing tag");

        let input = "\
- [ ] 准备季度评审 @flagged @tags(工作, 重点) @defer(2026-12-10 09:00) @planned(明天) @due(周五 18:00) @estimate(1h30m)
  汇总核心指标
  确认演示顺序
  - [ ] 导出数据图表 @tags(重点)
    - [x] 校验口径 @done(2026-12-08)
  - [-] 废弃旧模板
";
        let doc = parse_structured_outline(input, sample_now());
        let outcome = storage
            .import_parsed_outline(&doc, OutlineImportTarget::Inbox)
            .expect("import to inbox");

        assert!(outcome.created_project_ids.is_empty());
        assert_eq!(outcome.created_root_task_ids.len(), 1);
        assert_eq!(outcome.created_all_task_ids.len(), 4);
        // "工作" reused; only "重点" newly created.
        assert_eq!(outcome.created_tag_ids.len(), 1);

        let root_detail = storage
            .get_task_detail_at(outcome.created_root_task_ids[0], sample_now())
            .expect("get root detail")
            .expect("root exists");
        assert_eq!(root_detail.task.title, "准备季度评审");
        assert_eq!(
            root_detail.task.note.as_deref(),
            Some("汇总核心指标\n确认演示顺序")
        );
        assert!(root_detail.task.flagged);
        assert_eq!(root_detail.task.estimated_minutes, Some(90));
        assert_eq!(
            root_detail.task.defer_at,
            Some(normalize_defer_at("2026-12-10 09:00").unwrap())
        );
        assert_eq!(
            root_detail.task.planned_at,
            Some(normalize_defer_at("2026-12-09 00:00").unwrap())
        );
        assert_eq!(
            root_detail.task.due_at,
            Some(normalize_due_at("2026-12-11 18:00").unwrap())
        );
        assert_eq!(root_detail.tags.len(), 2);
        assert_eq!(root_detail.tags[0].id, existing_tag.id);
        assert_eq!(root_detail.tags[1].title, "重点");
        assert_eq!(root_detail.subtask_count, 2);

        // Verify export_tasks_to_outline -> parse round-trip directly from SQLite hydrated views!
        let inbox_views = storage
            .list_inbox_tasks_filtered(TaskViewFilter::All, sample_now())
            .expect("list inbox tasks");
        let exported_md =
            export_tasks_to_outline(&inbox_views, OutlineExportFormat::MarkdownChecklist);
        let reparsed = parse_structured_outline(&exported_md, sample_now());
        assert_eq!(reparsed.root_tasks.len(), 1);
        assert_eq!(reparsed.root_tasks[0].children.len(), 2);
        assert_eq!(reparsed.root_tasks[0].children[0].children.len(), 1);
        assert_eq!(
            reparsed.root_tasks[0].children[0].children[0].status,
            TaskLifecycleStatus::Completed
        );
        assert_eq!(
            reparsed.root_tasks[0].children[1].status,
            TaskLifecycleStatus::Dropped
        );
    }

    #[test]
    fn imports_into_existing_project_and_under_existing_parent_task() {
        let mut storage = Storage::open_in_memory().expect("in-memory db");
        let project = storage
            .create_project(CreateProjectInput {
                title: "现有研发项目".to_string(),
                ..CreateProjectInput::default()
            })
            .expect("create project");
        let parent_task = storage
            .create_task(CreateTaskInput {
                title: "父行动组".to_string(),
                project_id: Some(project.id),
                ..CreateTaskInput::default()
            })
            .expect("create parent task");

        let outline = "\
- [ ] 子步骤 A @estimate(20m)
  - [ ] 孙步骤 A1
- [ ] 子步骤 B @tags(研发)
";
        let doc = parse_structured_outline(outline, sample_now());
        let outcome = storage
            .import_parsed_outline(
                &doc,
                OutlineImportTarget::Project {
                    project_id: project.id,
                    parent_task_id: Some(parent_task.id),
                },
            )
            .expect("import into existing project subtask");

        assert!(outcome.created_project_ids.is_empty());
        assert_eq!(outcome.created_root_task_ids.len(), 2);
        assert_eq!(outcome.created_all_task_ids.len(), 3);

        for root_id in &outcome.created_root_task_ids {
            let task = storage.get_task(*root_id).unwrap().unwrap();
            assert_eq!(task.project_id, Some(project.id));
            assert_eq!(task.parent_task_id, Some(parent_task.id));
        }

        let grandchild = storage
            .get_task(outcome.created_all_task_ids[1])
            .unwrap()
            .unwrap();
        assert_eq!(grandchild.title, "孙步骤 A1");
        assert_eq!(grandchild.project_id, Some(project.id));
        assert_eq!(
            grandchild.parent_task_id,
            Some(outcome.created_root_task_ids[0])
        );
    }

    #[test]
    fn imports_taskpaper_project_header_and_creates_new_project_in_folder() {
        let mut storage = Storage::open_in_memory().expect("in-memory db");
        let folder = storage
            .create_folder(CreateFolderInput {
                title: "工作区".to_string(),
                ..CreateFolderInput::default()
            })
            .expect("create folder");

        let taskpaper = "\
发布清单: @parallel(false) @autodone(true) @flagged
\t这是项目级备注
\t- 编写发布说明 @tags(文档, 发布) @due(2026-12-12 23:59) @estimate(30m)
\t\t检查所有 PR 标题
\t\t- 补全升级指南
\t- 打包校验 @done(2026-12-08)
";
        let doc = parse_structured_outline(taskpaper, sample_now());
        let outcome = storage
            .import_parsed_outline(
                &doc,
                OutlineImportTarget::CreateProjects {
                    folder_id: Some(folder.id),
                },
            )
            .expect("import taskpaper creating project");

        assert_eq!(outcome.created_project_ids.len(), 1);
        assert_eq!(outcome.created_root_task_ids.len(), 2);
        assert_eq!(outcome.created_all_task_ids.len(), 3);
        assert_eq!(outcome.created_tag_ids.len(), 2);

        let proj_id = outcome.created_project_ids[0];
        let created_proj = storage.get_project(proj_id).unwrap().unwrap();
        assert_eq!(created_proj.title, "发布清单");
        assert_eq!(created_proj.folder_id, Some(folder.id));
        assert_eq!(created_proj.project_type, ProjectType::Sequential);
        assert!(created_proj.auto_complete);
        assert!(created_proj.flagged);
        assert_eq!(created_proj.note.as_deref(), Some("这是项目级备注"));

        // Export project back out to TaskPaper and verify lossless round-trip structure.
        let proj_tasks = storage
            .list_project_tasks_filtered(proj_id, TaskViewFilter::All, sample_now())
            .expect("list project tasks");
        let exported =
            export_project_to_outline(&created_proj, &proj_tasks, OutlineExportFormat::TaskPaper);
        let reparsed = parse_structured_outline(&exported, sample_now());
        assert_eq!(reparsed.projects.len(), 1);
        assert_eq!(reparsed.projects[0].title, "发布清单");
        assert_eq!(reparsed.projects[0].project_type, ProjectType::Sequential);
        assert!(reparsed.projects[0].auto_complete);
        assert_eq!(reparsed.projects[0].tasks.len(), 2);
        assert_eq!(reparsed.projects[0].tasks[0].children.len(), 1);
        assert_eq!(
            reparsed.projects[0].tasks[1].status,
            TaskLifecycleStatus::Completed
        );
    }

    #[test]
    fn rollback_is_atomic_when_target_validation_or_depth_check_fails() {
        let mut storage = Storage::open_in_memory().expect("in-memory db");
        let doc = parse_structured_outline("- [ ] 事务测试任务 #绝不残留标签", sample_now());

        // Missing project_id fails with NotFound and leaves zero tasks/tags behind.
        let err = storage
            .import_parsed_outline(
                &doc,
                OutlineImportTarget::Project {
                    project_id: Uuid::new_v4(),
                    parent_task_id: None,
                },
            )
            .expect_err("missing project must fail");
        assert!(matches!(err, CoreError::NotFound(_)));
        assert!(storage.list_tags(true).unwrap().is_empty());

        // Parent task belonging to a different project fails atomically.
        let proj_a = storage
            .create_project(CreateProjectInput {
                title: "项目 A".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let proj_b = storage
            .create_project(CreateProjectInput {
                title: "项目 B".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let task_in_b = storage
            .create_task(CreateTaskInput {
                title: "B 中任务".to_string(),
                project_id: Some(proj_b.id),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let err2 = storage
            .import_parsed_outline(
                &doc,
                OutlineImportTarget::Project {
                    project_id: proj_a.id,
                    parent_task_id: Some(task_in_b.id),
                },
            )
            .expect_err("cross-project parent must fail");
        assert!(matches!(err2, CoreError::Validation(_)));
        assert!(storage.list_tags(true).unwrap().is_empty());
        assert!(
            storage
                .list_project_tasks(proj_a.id, true)
                .unwrap()
                .is_empty()
        );
    }
}
