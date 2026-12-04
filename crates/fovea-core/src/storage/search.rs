//! Cross-view and in-view Unicode / CJK search (`F-54`).
//!
//! Performs zero-N+1 in-memory case-insensitive multi-token AND matching across:
//! - Tasks (title, note, full project/folder breadcrumb path, attached tag paths/titles)
//! - Projects (title, note, full folder breadcrumb path)
//! - Tags (title, full parent-tag breadcrumb path)

use std::collections::{HashMap, HashSet};

use chrono::NaiveDateTime;
use rusqlite::Connection;
use uuid::Uuid;

use crate::domain::{
    ProjectSearchHit, TaskItemView, TaskViewFilter, WorkspaceSearchResults,
    matches_pretokenized_search, tokenize_search_query,
};
use crate::error::CoreResult;
use crate::storage::Storage;
use crate::storage::helpers::{parse_opt_uuid_col, parse_uuid_col};
use crate::storage::tasks::evaluate_all_active_workspace_tasks;

impl Storage {
    /// Filters an already-loaded slice/list of [`TaskItemView`] items (e.g., the current active
    /// view's visible tasks) using Unicode/CJK-friendly case-insensitive whitespace-tokenized AND
    /// matching across each task's title, note, attached tag names/paths, and full project/folder
    /// breadcrumb path.
    ///
    /// Returns `tasks` unchanged when `query` is empty or whitespace-only.
    pub fn filter_tasks_by_query(
        &self,
        tasks: Vec<TaskItemView>,
        query: &str,
    ) -> CoreResult<Vec<TaskItemView>> {
        let tokens = tokenize_search_query(query);
        if tokens.is_empty() || tasks.is_empty() {
            return Ok(tasks);
        }

        let folder_paths = load_active_folder_paths(&self.conn)?;
        let project_paths = load_active_project_paths(&self.conn, &folder_paths)?;
        let tag_paths = load_active_tag_paths(&self.conn)?;

        Ok(tasks
            .into_iter()
            .filter(|view| task_matches_all_tokens(view, &project_paths, &tag_paths, &tokens))
            .collect())
    }

    /// Searches tasks, projects, and tags simultaneously using Unicode/CJK-friendly
    /// case-insensitive whitespace-tokenized AND matching (`F-54`).
    ///
    /// - Empty or whitespace-only queries return empty results immediately.
    /// - Builds full ancestor breadcrumb paths for nested folders, projects, and tags BEFORE
    ///   matching so queries spanning any ancestor and leaf (e.g. `"总部 验收"` or `"研发 交付"`)
    ///   match reliably.
    /// - `filter` filters task hits by orthogonal availability/lifecycle (`NextOnly`, `AvailableOnly`,
    ///   `Remaining`, `All`) evaluated at `now_local`, and controls whether closed projects / on-hold
    ///   tags are included.
    pub fn search_workspace(
        &self,
        query: &str,
        filter: TaskViewFilter,
        now_local: NaiveDateTime,
    ) -> CoreResult<WorkspaceSearchResults> {
        let trimmed = query.trim();
        let tokens = tokenize_search_query(trimmed);
        if tokens.is_empty() {
            return Ok(WorkspaceSearchResults {
                query: String::new(),
                ..Default::default()
            });
        }

        // Precompute full ancestor breadcrumb paths once in O(1) SQL before matching.
        let folder_paths = load_active_folder_paths(&self.conn)?;
        let project_paths = load_active_project_paths(&self.conn, &folder_paths)?;
        let tag_paths = load_active_tag_paths(&self.conn)?;

        // 1. Search hydrated tasks across title, note, full project/folder path, and tag paths/titles.
        let all_tasks = evaluate_all_active_workspace_tasks(&self.conn, now_local)?;
        let mut matched_tasks = Vec::new();
        for view in all_tasks {
            if !filter.matches(
                view.availability,
                view.is_next_action,
                view.is_effectively_closed(),
            ) {
                continue;
            }
            if task_matches_all_tokens(&view, &project_paths, &tag_paths, &tokens) {
                matched_tasks.push(view);
            }
        }

        // 2. Search projects across title, note, and full folder ancestor path.
        let include_closed_projects = matches!(filter, TaskViewFilter::All);
        let projects = self.list_projects(include_closed_projects)?;
        let mut matched_projects = Vec::new();
        for summary in projects {
            let folder_path = summary
                .project
                .folder_id
                .and_then(|fid| folder_paths.get(&fid).cloned());
            if project_matches_all_tokens(
                &summary.project.title,
                summary.project.note.as_deref(),
                folder_path.as_deref(),
                &tokens,
            ) {
                matched_projects.push(ProjectSearchHit {
                    summary,
                    folder_title: folder_path,
                });
            }
        }

        // 3. Search tags across title and full parent-tag ancestor path.
        let include_on_hold_tags =
            matches!(filter, TaskViewFilter::Remaining | TaskViewFilter::All);
        let tags = self.list_tags(include_on_hold_tags)?;
        let matched_tags = tags
            .into_iter()
            .filter(|summary| {
                let mut fields: Vec<&str> = vec![summary.tag.title.as_str()];
                if let Some(path) = tag_paths.get(&summary.tag.id) {
                    fields.push(path.as_str());
                }
                matches_pretokenized_search(&tokens, &fields)
            })
            .collect();

        Ok(WorkspaceSearchResults {
            query: trimmed.to_string(),
            tasks: matched_tasks,
            projects: matched_projects,
            tags: matched_tags,
        })
    }
}

fn task_matches_all_tokens(
    view: &TaskItemView,
    project_paths: &HashMap<Uuid, String>,
    tag_paths: &HashMap<Uuid, String>,
    tokens: &[String],
) -> bool {
    let mut fields: Vec<&str> = Vec::with_capacity(3 + view.tags.len() * 2);
    fields.push(view.task.title.as_str());
    if let Some(note) = view.task.note.as_deref() {
        fields.push(note);
    }
    if let Some(project_path) = view
        .task
        .project_id
        .and_then(|pid| project_paths.get(&pid))
        .map(String::as_str)
        .or(view.project_title.as_deref())
    {
        fields.push(project_path);
    }
    for tag in &view.tags {
        fields.push(tag.title.as_str());
        if let Some(path) = tag_paths.get(&tag.id) {
            fields.push(path.as_str());
        }
    }
    matches_pretokenized_search(tokens, &fields)
}

fn project_matches_all_tokens(
    title: &str,
    note: Option<&str>,
    folder_path: Option<&str>,
    tokens: &[String],
) -> bool {
    let mut fields: Vec<&str> = Vec::with_capacity(3);
    fields.push(title);
    if let Some(n) = note {
        fields.push(n);
    }
    if let Some(fp) = folder_path {
        fields.push(fp);
    }
    matches_pretokenized_search(tokens, &fields)
}

/// Builds cycle-safe `"Root / Child / Leaf"` breadcrumb paths for every non-deleted folder.
pub(crate) fn load_active_folder_paths(conn: &Connection) -> CoreResult<HashMap<Uuid, String>> {
    let mut stmt =
        conn.prepare("SELECT id, title, parent_folder_id FROM folders WHERE deleted_at IS NULL")?;
    let raw: Vec<(String, String, Option<String>)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;

    let mut nodes: HashMap<Uuid, (String, Option<Uuid>)> = HashMap::with_capacity(raw.len());
    for (id_str, title, parent_str) in raw {
        let id = parse_uuid_col(id_str, "folders.id")?;
        let parent = parse_opt_uuid_col(parent_str, "folders.parent_folder_id")?;
        nodes.insert(id, (title, parent));
    }

    Ok(resolve_breadcrumb_paths(&nodes))
}

/// Builds `"FolderA / FolderB / Project"` breadcrumb paths for every non-deleted project.
pub(crate) fn load_active_project_paths(
    conn: &Connection,
    folder_paths: &HashMap<Uuid, String>,
) -> CoreResult<HashMap<Uuid, String>> {
    let mut stmt =
        conn.prepare("SELECT id, title, folder_id FROM projects WHERE deleted_at IS NULL")?;
    let raw: Vec<(String, String, Option<String>)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;

    let mut out = HashMap::with_capacity(raw.len());
    for (id_str, title, folder_str) in raw {
        let id = parse_uuid_col(id_str, "projects.id")?;
        let folder_id = parse_opt_uuid_col(folder_str, "projects.folder_id")?;
        let full_path = match folder_id.and_then(|fid| folder_paths.get(&fid)) {
            Some(fp) => format!("{fp} / {title}"),
            None => title,
        };
        out.insert(id, full_path);
    }
    Ok(out)
}

/// Builds cycle-safe `"ParentTag / ChildTag"` breadcrumb paths for every non-deleted tag.
fn load_active_tag_paths(conn: &Connection) -> CoreResult<HashMap<Uuid, String>> {
    let mut stmt =
        conn.prepare("SELECT id, title, parent_tag_id FROM tags WHERE deleted_at IS NULL")?;
    let raw: Vec<(String, String, Option<String>)> = stmt
        .query_map([], |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)))?
        .collect::<rusqlite::Result<_>>()?;

    let mut nodes: HashMap<Uuid, (String, Option<Uuid>)> = HashMap::with_capacity(raw.len());
    for (id_str, title, parent_str) in raw {
        let id = parse_uuid_col(id_str, "tags.id")?;
        let parent = parse_opt_uuid_col(parent_str, "tags.parent_tag_id")?;
        nodes.insert(id, (title, parent));
    }

    Ok(resolve_breadcrumb_paths(&nodes))
}

fn resolve_breadcrumb_paths(
    nodes: &HashMap<Uuid, (String, Option<Uuid>)>,
) -> HashMap<Uuid, String> {
    let mut paths = HashMap::with_capacity(nodes.len());
    for &id in nodes.keys() {
        let mut segments: Vec<&str> = Vec::new();
        let mut visited: HashSet<Uuid> = HashSet::new();
        let mut cursor = Some(id);
        while let Some(curr) = cursor {
            if !visited.insert(curr) {
                break;
            }
            let Some((title, parent)) = nodes.get(&curr) else {
                break;
            };
            segments.push(title.as_str());
            cursor = *parent;
        }
        segments.reverse();
        paths.insert(id, segments.join(" / "));
    }
    paths
}
