//! Cross-view Unicode / CJK global workspace search (`F-54`).
//!
//! Performs zero-N+1 in-memory case-insensitive multi-token AND matching across:
//! - Tasks (title, note, owning project title, attached tag titles)
//! - Projects (title, note, owning folder title)
//! - Tags (title)

use chrono::NaiveDateTime;

use crate::domain::{ProjectSearchHit, TaskViewFilter, WorkspaceSearchResults};
use crate::error::CoreResult;
use crate::storage::Storage;
use crate::storage::projects::load_active_folder_titles;
use crate::storage::tasks::evaluate_all_active_workspace_tasks;

impl Storage {
    /// Searches tasks, projects, and tags simultaneously using Unicode/CJK-friendly
    /// case-insensitive whitespace-tokenized AND matching (`F-54`).
    ///
    /// - Empty or whitespace-only queries return empty results immediately.
    /// - Every whitespace-separated token in `query` must match at least one searchable field
    ///   of an entity (e.g. `"周会 Rust"` matches a task titled `"准备周会"` carrying tag `"Rust"`).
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
        let tokens: Vec<String> = trimmed.split_whitespace().map(str::to_lowercase).collect();
        if tokens.is_empty() {
            return Ok(WorkspaceSearchResults {
                query: String::new(),
                ..Default::default()
            });
        }

        // 1. Search hydrated tasks across title, note, owning project title, and attached tag titles.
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
            if task_matches_all_tokens(&view, &tokens) {
                matched_tasks.push(view);
            }
        }

        // 2. Search projects across title, note, and owning folder title.
        let include_closed_projects = matches!(filter, TaskViewFilter::All);
        let projects = self.list_projects(include_closed_projects)?;
        let folder_titles = load_active_folder_titles(&self.conn)?;
        let mut matched_projects = Vec::new();
        for summary in projects {
            let folder_title = summary
                .project
                .folder_id
                .and_then(|fid| folder_titles.get(&fid).cloned());
            if project_matches_all_tokens(
                &summary.project.title,
                summary.project.note.as_deref(),
                folder_title.as_deref(),
                &tokens,
            ) {
                matched_projects.push(ProjectSearchHit {
                    summary,
                    folder_title,
                });
            }
        }

        // 3. Search tags across title.
        let include_on_hold_tags =
            matches!(filter, TaskViewFilter::Remaining | TaskViewFilter::All);
        let tags = self.list_tags(include_on_hold_tags)?;
        let matched_tags = tags
            .into_iter()
            .filter(|summary| {
                let lower_title = summary.tag.title.to_lowercase();
                tokens.iter().all(|tok| lower_title.contains(tok))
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

fn task_matches_all_tokens(view: &crate::domain::TaskItemView, tokens: &[String]) -> bool {
    let title_lower = view.task.title.to_lowercase();
    let note_lower = view.task.note.as_deref().map(str::to_lowercase);
    let project_lower = view.project_title.as_deref().map(str::to_lowercase);
    let tag_lowers: Vec<String> = view
        .tags
        .iter()
        .map(|tag| tag.title.to_lowercase())
        .collect();

    tokens.iter().all(|tok| {
        title_lower.contains(tok)
            || note_lower.as_deref().is_some_and(|n| n.contains(tok))
            || project_lower.as_deref().is_some_and(|p| p.contains(tok))
            || tag_lowers.iter().any(|t| t.contains(tok))
    })
}

fn project_matches_all_tokens(
    title: &str,
    note: Option<&str>,
    folder_title: Option<&str>,
    tokens: &[String],
) -> bool {
    let title_lower = title.to_lowercase();
    let note_lower = note.map(str::to_lowercase);
    let folder_lower = folder_title.map(str::to_lowercase);

    tokens.iter().all(|tok| {
        title_lower.contains(tok)
            || note_lower.as_deref().is_some_and(|n| n.contains(tok))
            || folder_lower.as_deref().is_some_and(|f| f.contains(tok))
    })
}
