//! Structured outline text codec for Markdown Checklist and OmniFocus-compatible TaskPaper
//! (`OPT-21`).
//!
//! Pure Rust domain module (zero UI or storage dependencies) providing:
//! - Bidirectional formatting and fault-tolerant parsing for:
//!   - **Markdown Checklist** (`- [ ]` / `- [x]` / `- [-]` with `depth * 2` space indentation,
//!     round-trippable inline metadata tags, and indented multi-line notes)
//!   - **OmniFocus-compatible TaskPaper** (`Project:` headers with `@parallel` / `@autodone`,
//!     tab-indented `- Action` lines with `@flagged`, `@tags(...)`, `@defer(...)`, `@planned(...)`,
//!     `@due(...)`, `@estimate(...)`, `@done(...)`, and deeper-indented multi-line notes)
//!   - **Mixed & plain indented text lists** (auto-inferring parent-child hierarchy from tabs or
//!     2/4-space indentation, clamped safely to [`MAX_TASK_DEPTH`]).
//! - Direct reuse of [`parse_smart_datetime`] (`OPT-06`) so natural-language expressions like
//!   `@due(周五 18:00)` and `@planned(明天)` resolve accurately relative to `now`.

use std::collections::{HashMap, HashSet};

use chrono::NaiveDateTime;
use serde::{Deserialize, Serialize};
use uuid::Uuid;

use crate::domain::models::{
    OrderMode, Project, ProjectStatus, ProjectType, TaskItemView, TaskLifecycleStatus,
};
use crate::domain::time::{
    DefaultClockPolicy, DefaultTimes, FloatingLocalDateTime, ScheduleKind, parse_smart_datetime,
};

/// Maximum permitted task nesting depth (1-based: root task is level 1, deepest task is level 32),
/// matching `fovea_core::storage::MAX_HIERARCHY_DEPTH`.
pub const MAX_TASK_DEPTH: usize = 32;

/// Number of virtual columns represented by one horizontal tab (`\t`) during indentation inference.
const TAB_WIDTH: usize = 4;

/// Supported structured outline export formats.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum OutlineExportFormat {
    /// GitHub / Obsidian-friendly Markdown task list (`- [ ]`, `- [x]`, `- [-]`, `depth * 2` spaces).
    #[default]
    MarkdownChecklist,
    /// OmniFocus-compatible TaskPaper (`Project:`, tab-indented `- Action`, `@tags(...)`, etc.).
    TaskPaper,
}

impl OutlineExportFormat {
    /// Simplified Chinese display label for UI pickers and clipboard notifications.
    pub const fn label(self) -> &'static str {
        match self {
            Self::MarkdownChecklist => "Markdown 清单",
            Self::TaskPaper => "TaskPaper (OmniFocus)",
        }
    }
}

/// Parsed or exportable structured outline document containing optional project blocks and/or
/// standalone root tasks.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct ParsedOutlineDocument {
    /// Projects declared via `Project:` (TaskPaper) or `# / ## Project` (Markdown) headers.
    pub projects: Vec<OutlineProjectNode>,
    /// Standalone root tasks not belonging to an explicit project header.
    pub root_tasks: Vec<OutlineTaskNode>,
}

/// Summary statistics computed from a [`ParsedOutlineDocument`] for live UI preview banners.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineSummaryStats {
    /// Number of top-level projects recognized in the document.
    pub project_count: usize,
    /// Total number of tasks across both `projects` and `root_tasks` (including nested subtasks).
    pub total_task_count: usize,
    /// Number of top-level tasks directly under projects or `root_tasks`.
    pub root_task_count: usize,
    /// Number of nested child subtasks (`depth >= 1`).
    pub subtask_count: usize,
    /// Count of distinct tag names referenced across all tasks (case-insensitive deduplication).
    pub unique_tag_count: usize,
    /// Deepest 1-based task nesting level observed (`0` when there are no tasks).
    pub max_depth: usize,
}

impl ParsedOutlineDocument {
    /// Returns `true` when the document contains neither projects nor standalone tasks.
    pub fn is_empty(&self) -> bool {
        self.projects.is_empty() && self.root_tasks.is_empty()
    }

    /// Aggregates project, task, subtask, unique tag, and depth statistics in a single pass.
    pub fn stats(&self) -> OutlineSummaryStats {
        let mut stats = OutlineSummaryStats {
            project_count: self.projects.len(),
            ..OutlineSummaryStats::default()
        };
        let mut unique_tags: HashSet<String> = HashSet::new();

        for project in &self.projects {
            stats.root_task_count += project.tasks.len();
            for task in &project.tasks {
                accumulate_task_stats(task, 1, &mut stats, &mut unique_tags);
            }
        }
        stats.root_task_count += self.root_tasks.len();
        for task in &self.root_tasks {
            accumulate_task_stats(task, 1, &mut stats, &mut unique_tags);
        }

        stats.unique_tag_count = unique_tags.len();
        stats
    }
}

fn accumulate_task_stats(
    node: &OutlineTaskNode,
    level: usize,
    stats: &mut OutlineSummaryStats,
    unique_tags: &mut HashSet<String>,
) {
    stats.total_task_count += 1;
    if level > 1 {
        stats.subtask_count += 1;
    }
    if level > stats.max_depth {
        stats.max_depth = level;
    }
    for tag in &node.tags {
        let trimmed = tag.trim();
        if !trimmed.is_empty() {
            unique_tags.insert(trimmed.to_lowercase());
        }
    }
    for child in &node.children {
        accumulate_task_stats(child, level + 1, stats, unique_tags);
    }
}

/// Project node in a structured outline document.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineProjectNode {
    pub title: String,
    pub note: Option<String>,
    pub project_type: ProjectType,
    pub auto_complete: bool,
    pub defer_at: Option<FloatingLocalDateTime>,
    pub planned_at: Option<FloatingLocalDateTime>,
    pub due_at: Option<FloatingLocalDateTime>,
    pub flagged: bool,
    pub status: ProjectStatus,
    pub tasks: Vec<OutlineTaskNode>,
}

/// Task/action node (with recursive child subtasks) in a structured outline document.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct OutlineTaskNode {
    pub title: String,
    pub note: Option<String>,
    pub status: TaskLifecycleStatus,
    pub order_mode: OrderMode,
    pub defer_at: Option<FloatingLocalDateTime>,
    pub planned_at: Option<FloatingLocalDateTime>,
    pub due_at: Option<FloatingLocalDateTime>,
    pub flagged: bool,
    pub estimated_minutes: Option<u32>,
    pub done_at: Option<FloatingLocalDateTime>,
    pub tags: Vec<String>,
    pub children: Vec<OutlineTaskNode>,
}

impl OutlineTaskNode {
    /// Computes the 1-based height of this task subtree (`1` for a leaf task).
    pub fn subtree_height(&self) -> usize {
        let max_child = self
            .children
            .iter()
            .map(Self::subtree_height)
            .max()
            .unwrap_or(0);
        1 + max_child
    }
}

// ---------------------------------------------------------------------------
// 1. Duration Formatting & Parsing (`@estimate(...)`)
// ---------------------------------------------------------------------------

/// Formats an estimated duration in minutes into concise OmniFocus/TaskPaper shorthand
/// (e.g. `15` -> `"15m"`, `60` -> `"1h"`, `90` -> `"1h30m"`).
pub fn format_estimate_minutes(minutes: u32) -> String {
    if minutes < 60 {
        format!("{minutes}m")
    } else if minutes.is_multiple_of(60) {
        format!("{}h", minutes / 60)
    } else {
        format!("{}h{}m", minutes / 60, minutes % 60)
    }
}

/// Parses an estimate duration expression such as `"15m"`, `"1h"`, `"1h30m"`, `"1.5h"`, `"45"`,
/// `"30分钟"`, or `"1小时30分"` into positive whole minutes.
pub fn parse_estimate_minutes(raw: &str) -> Option<u32> {
    let compact: String = raw
        .trim()
        .chars()
        .filter(|c| !c.is_whitespace())
        .map(|c| c.to_ascii_lowercase())
        .collect();
    if compact.is_empty() {
        return None;
    }

    // Pure integer (e.g. `@estimate(45)` -> 45 minutes).
    if compact.bytes().all(|b| b.is_ascii_digit()) {
        let mins: u32 = compact.parse().ok()?;
        return (mins > 0).then_some(mins);
    }

    // Normalize Chinese & long English duration words into single-letter tokens `h` and `m`.
    let normalized = compact
        .replace("小时", "h")
        .replace("hours", "h")
        .replace("hour", "h")
        .replace("hrs", "h")
        .replace("hr", "h")
        .replace("分钟", "m")
        .replace("mins", "m")
        .replace("min", "m")
        .replace('分', "m");

    let mut total_minutes: f64 = 0.0;
    let mut num_buf = String::new();
    let mut saw_unit = false;

    for ch in normalized.chars() {
        if ch.is_ascii_digit() || ch == '.' {
            num_buf.push(ch);
        } else if ch == 'h' || ch == 'm' {
            if num_buf.is_empty() {
                return None;
            }
            let val: f64 = num_buf.parse().ok()?;
            if !val.is_finite() || val < 0.0 {
                return None;
            }
            num_buf.clear();
            saw_unit = true;
            if ch == 'h' {
                total_minutes += val * 60.0;
            } else {
                total_minutes += val;
            }
        } else {
            return None;
        }
    }

    // Allow trailing bare minutes after hours (e.g. `1h30` -> 90m).
    if !num_buf.is_empty() {
        if !saw_unit {
            return None;
        }
        let val: f64 = num_buf.parse().ok()?;
        if !val.is_finite() || val < 0.0 {
            return None;
        }
        total_minutes += val;
    }

    if !saw_unit {
        return None;
    }
    let rounded = total_minutes.round();
    if !rounded.is_finite() || rounded <= 0.0 || rounded > f64::from(u32::MAX) {
        return None;
    }
    Some(rounded as u32)
}

// ---------------------------------------------------------------------------
// 2. Domain Model -> Outline Tree Builders & Exporters
// ---------------------------------------------------------------------------

/// Converts a slice of hydrated [`TaskItemView`] items into a hierarchical
/// [`ParsedOutlineDocument`] (reconstructing parent-child nesting from `parent_task_id` while
/// preserving sibling order).
pub fn outline_document_from_tasks(tasks: &[TaskItemView]) -> ParsedOutlineDocument {
    ParsedOutlineDocument {
        projects: Vec::new(),
        root_tasks: build_outline_task_tree(tasks),
    }
}

/// Converts a [`Project`] and its hydrated [`TaskItemView`] items into a
/// [`ParsedOutlineDocument`] containing a single [`OutlineProjectNode`].
pub fn outline_document_from_project(
    project: &Project,
    tasks: &[TaskItemView],
) -> ParsedOutlineDocument {
    let project_node = OutlineProjectNode {
        title: project.title.clone(),
        note: project.note.clone().filter(|s| !s.trim().is_empty()),
        project_type: project.project_type,
        auto_complete: project.auto_complete,
        defer_at: project.defer_at.clone(),
        planned_at: project.planned_at.clone(),
        due_at: project.due_at.clone(),
        flagged: project.flagged,
        status: project.status,
        tasks: build_outline_task_tree(tasks),
    };
    ParsedOutlineDocument {
        projects: vec![project_node],
        root_tasks: Vec::new(),
    }
}

/// Formats a slice of hydrated [`TaskItemView`] items directly into Markdown Checklist or
/// OmniFocus-compatible TaskPaper text.
pub fn export_tasks_to_outline(tasks: &[TaskItemView], format: OutlineExportFormat) -> String {
    let doc = outline_document_from_tasks(tasks);
    format_outline_document(&doc, format)
}

/// Formats a [`Project`] and its tasks directly into Markdown Checklist or OmniFocus-compatible
/// TaskPaper text.
pub fn export_project_to_outline(
    project: &Project,
    tasks: &[TaskItemView],
    format: OutlineExportFormat,
) -> String {
    let doc = outline_document_from_project(project, tasks);
    format_outline_document(&doc, format)
}

/// Formats a [`ParsedOutlineDocument`] into either [`OutlineExportFormat::MarkdownChecklist`] or
/// [`OutlineExportFormat::TaskPaper`].
pub fn format_outline_document(doc: &ParsedOutlineDocument, format: OutlineExportFormat) -> String {
    let mut lines: Vec<String> = Vec::new();

    // Emit standalone root tasks first so mixed documents round-trip unambiguously.
    for task in &doc.root_tasks {
        format_task_node(task, 0, format, &mut lines);
    }

    for project in &doc.projects {
        if !lines.is_empty() {
            lines.push(String::new());
        }
        format_project_node(project, format, &mut lines);
    }

    lines.join("\n")
}

fn build_outline_task_tree(tasks: &[TaskItemView]) -> Vec<OutlineTaskNode> {
    if tasks.is_empty() {
        return Vec::new();
    }

    let id_set: HashSet<Uuid> = tasks.iter().map(|v| v.task.id).collect();
    let mut children_map: HashMap<Option<Uuid>, Vec<usize>> = HashMap::new();

    for (idx, item) in tasks.iter().enumerate() {
        let parent_key = item
            .task
            .parent_task_id
            .filter(|pid| *pid != item.task.id && id_set.contains(pid));
        children_map.entry(parent_key).or_default().push(idx);
    }

    let mut visited: HashSet<Uuid> = HashSet::with_capacity(tasks.len());
    let mut roots = Vec::new();
    if let Some(root_indices) = children_map.get(&None) {
        for &idx in root_indices {
            if let Some(node) =
                build_task_node_recursive(tasks, &children_map, idx, 1, &mut visited)
            {
                roots.push(node);
            }
        }
    }

    // Safety fallback if any cycle prevented a node from reaching `None`.
    for (idx, item) in tasks.iter().enumerate() {
        if !visited.contains(&item.task.id)
            && let Some(node) =
                build_task_node_recursive(tasks, &children_map, idx, 1, &mut visited)
        {
            roots.push(node);
        }
    }

    roots
}

fn build_task_node_recursive(
    tasks: &[TaskItemView],
    children_map: &HashMap<Option<Uuid>, Vec<usize>>,
    idx: usize,
    level: usize,
    visited: &mut HashSet<Uuid>,
) -> Option<OutlineTaskNode> {
    let item = &tasks[idx];
    if !visited.insert(item.task.id) {
        return None;
    }

    let done_at = item.task.completed_at.as_ref().and_then(|utc| {
        let raw = utc.as_str();
        // Extract `YYYY-MM-DDTHH:MM` prefix cleanly from canonical RFC 3339 string.
        raw.get(..16)
            .and_then(|prefix| FloatingLocalDateTime::parse_datetime(prefix).ok())
    });

    let mut children = Vec::new();
    if level < MAX_TASK_DEPTH
        && let Some(child_indices) = children_map.get(&Some(item.task.id))
    {
        for &child_idx in child_indices {
            if let Some(child) =
                build_task_node_recursive(tasks, children_map, child_idx, level + 1, visited)
            {
                children.push(child);
            }
        }
    }

    Some(OutlineTaskNode {
        title: item.task.title.clone(),
        note: item.task.note.clone().filter(|s| !s.trim().is_empty()),
        status: item.task.lifecycle_status(),
        order_mode: item.task.order_mode,
        defer_at: item.task.defer_at.clone(),
        planned_at: item.task.planned_at.clone(),
        due_at: item.task.due_at.clone(),
        flagged: item.task.flagged,
        estimated_minutes: item.task.estimated_minutes,
        done_at,
        tags: item.tags.iter().map(|t| t.title.clone()).collect(),
        children,
    })
}

fn format_project_node(
    project: &OutlineProjectNode,
    format: OutlineExportFormat,
    lines: &mut Vec<String>,
) {
    let mut header = match format {
        OutlineExportFormat::MarkdownChecklist => format!("## {}", project.title.trim()),
        OutlineExportFormat::TaskPaper => format!("{}:", project.title.trim()),
    };

    let mut meta = Vec::new();
    match project.project_type {
        ProjectType::Sequential => meta.push("@parallel(false)".to_string()),
        ProjectType::Parallel => {
            if format == OutlineExportFormat::TaskPaper {
                meta.push("@parallel(true)".to_string());
            }
        }
        ProjectType::SingleActions => meta.push("@type(single_actions)".to_string()),
    }
    if project.auto_complete {
        meta.push("@autodone(true)".to_string());
    }
    if project.flagged {
        meta.push("@flagged".to_string());
    }
    if let Some(defer) = &project.defer_at {
        meta.push(format!("@defer({})", format_outline_datetime(defer)));
    }
    if let Some(planned) = &project.planned_at {
        meta.push(format!("@planned({})", format_outline_datetime(planned)));
    }
    if let Some(due) = &project.due_at {
        meta.push(format!("@due({})", format_outline_datetime(due)));
    }
    match project.status {
        ProjectStatus::Active => {}
        ProjectStatus::OnHold => meta.push("@onhold".to_string()),
        ProjectStatus::Completed => meta.push("@done".to_string()),
        ProjectStatus::Dropped => meta.push("@dropped".to_string()),
    }

    if !meta.is_empty() {
        header.push(' ');
        header.push_str(&meta.join(" "));
    }
    lines.push(header);

    if let Some(note) = &project.note {
        let note_indent = match format {
            OutlineExportFormat::MarkdownChecklist => "  ",
            OutlineExportFormat::TaskPaper => "\t",
        };
        push_indented_note(note, note_indent, lines);
    }

    let child_depth = match format {
        OutlineExportFormat::MarkdownChecklist => 0,
        OutlineExportFormat::TaskPaper => 1,
    };
    for task in &project.tasks {
        format_task_node(task, child_depth, format, lines);
    }
}

fn format_task_node(
    task: &OutlineTaskNode,
    depth: usize,
    format: OutlineExportFormat,
    lines: &mut Vec<String>,
) {
    let clamped_depth = depth.min(MAX_TASK_DEPTH.saturating_sub(1));
    let indent = match format {
        OutlineExportFormat::MarkdownChecklist => " ".repeat(clamped_depth * 2),
        OutlineExportFormat::TaskPaper => "\t".repeat(clamped_depth),
    };

    let prefix = match format {
        OutlineExportFormat::MarkdownChecklist => match task.status {
            TaskLifecycleStatus::Active => "- [ ] ",
            TaskLifecycleStatus::Completed => "- [x] ",
            TaskLifecycleStatus::Dropped => "- [-] ",
        },
        OutlineExportFormat::TaskPaper => "- ",
    };

    let mut line = format!("{indent}{prefix}{}", task.title.trim());
    let mut meta = Vec::new();

    if task.order_mode == OrderMode::Sequential {
        meta.push("@parallel(false)".to_string());
    }
    if task.flagged {
        meta.push("@flagged".to_string());
    }
    if !task.tags.is_empty() {
        meta.push(format!("@tags({})", task.tags.join(", ")));
    }
    if let Some(defer) = &task.defer_at {
        meta.push(format!("@defer({})", format_outline_datetime(defer)));
    }
    if let Some(planned) = &task.planned_at {
        meta.push(format!("@planned({})", format_outline_datetime(planned)));
    }
    if let Some(due) = &task.due_at {
        meta.push(format!("@due({})", format_outline_datetime(due)));
    }
    if let Some(minutes) = task.estimated_minutes
        && minutes > 0
    {
        meta.push(format!("@estimate({})", format_estimate_minutes(minutes)));
    }

    match format {
        OutlineExportFormat::MarkdownChecklist => {
            if task.status == TaskLifecycleStatus::Completed
                && let Some(done) = &task.done_at
            {
                meta.push(format!("@done({})", format_outline_done_datetime(done)));
            }
        }
        OutlineExportFormat::TaskPaper => match task.status {
            TaskLifecycleStatus::Active => {}
            TaskLifecycleStatus::Completed => {
                if let Some(done) = &task.done_at {
                    meta.push(format!("@done({})", format_outline_done_datetime(done)));
                } else {
                    meta.push("@done".to_string());
                }
            }
            TaskLifecycleStatus::Dropped => meta.push("@dropped".to_string()),
        },
    }

    if !meta.is_empty() {
        line.push(' ');
        line.push_str(&meta.join(" "));
    }
    lines.push(line);

    if let Some(note) = &task.note {
        let note_indent = match format {
            OutlineExportFormat::MarkdownChecklist => " ".repeat((clamped_depth + 1) * 2),
            OutlineExportFormat::TaskPaper => "\t".repeat(clamped_depth + 1),
        };
        push_indented_note(note, &note_indent, lines);
    }

    for child in &task.children {
        format_task_node(child, clamped_depth + 1, format, lines);
    }
}

fn format_outline_datetime(dt: &FloatingLocalDateTime) -> String {
    format!("{} {}", dt.date_part(), dt.time_part())
}

fn format_outline_done_datetime(dt: &FloatingLocalDateTime) -> String {
    if dt.time_part() == "00:00" {
        dt.date_part().to_string()
    } else {
        format_outline_datetime(dt)
    }
}

fn push_indented_note(note: &str, indent: &str, lines: &mut Vec<String>) {
    let trimmed_end = note.trim_end_matches(['\r', '\n']);
    for note_line in trimmed_end.lines() {
        if note_line.trim().is_empty() {
            lines.push(String::new());
        } else {
            lines.push(format!("{indent}{note_line}"));
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Fault-Tolerant Structured Outline Parser
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct StackEntry {
    indent: usize,
    index_in_parent: usize,
    note_base_indent: Option<usize>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskPrefixKind {
    ExplicitBullet(TaskLifecycleStatus),
    PlainLine,
}

#[derive(Debug, Clone, Default)]
struct ParsedMetadata {
    defer_at: Option<FloatingLocalDateTime>,
    planned_at: Option<FloatingLocalDateTime>,
    due_at: Option<FloatingLocalDateTime>,
    done_at: Option<FloatingLocalDateTime>,
    flagged: bool,
    estimated_minutes: Option<u32>,
    tags: Vec<String>,
    parallel: Option<bool>,
    single_actions: bool,
    auto_complete: Option<bool>,
    task_status_override: Option<TaskLifecycleStatus>,
    project_status_override: Option<ProjectStatus>,
}

/// Fault-tolerantly parses Markdown Checklist, OmniFocus TaskPaper, mixed, or plain indented
/// multi-line todo text into a [`ParsedOutlineDocument`].
///
/// - Automatically detects parent-child hierarchy from `Tab` or 2/4-space indentation and clamps
///   nesting depth safely to [`MAX_TASK_DEPTH`] (`32`).
/// - Parses inline `@due(...)`, `@defer(...)`, `@planned(...)` via [`parse_smart_datetime`],
///   `@tags(...)` / `#tag`, `@estimate(...)`, `@flagged`, `@parallel(true|false)`,
///   `@autodone(true|false)`, `@done(...)`, `@dropped`, and `@onhold`.
/// - Preserves multi-line indented notes attached to both projects and tasks.
///
/// Date-only `@due(...)` / `@defer(...)` / `@planned(...)` values receive the factory
/// [`DefaultTimes`]; use [`parse_structured_outline_with_defaults`] to apply the user's preference.
pub fn parse_structured_outline(text: &str, now: NaiveDateTime) -> ParsedOutlineDocument {
    parse_structured_outline_with_defaults(text, now, DefaultTimes::FACTORY)
}

/// Parses structured outline text exactly like [`parse_structured_outline`], filling date-only
/// `@due(...)` / `@defer(...)` / `@planned(...)` values with `default_times`. A directive that
/// spells out a time (e.g. `@due(2026-12-20 09:30)`) always keeps it.
pub fn parse_structured_outline_with_defaults(
    text: &str,
    now: NaiveDateTime,
    default_times: DefaultTimes,
) -> ParsedOutlineDocument {
    let normalized = text.replace("\r\n", "\n").replace('\r', "\n");
    let raw_lines: Vec<&str> = normalized.split('\n').collect();

    let has_explicit_markers = raw_lines.iter().any(|line| {
        let (_, trimmed) = measure_indent(line);
        !trimmed.is_empty() && strip_explicit_task_marker(trimmed).is_some()
    });

    let mut doc = ParsedOutlineDocument::default();
    let mut active_project_idx: Option<usize> = None;
    let mut active_project_indent: usize = 0;
    let mut active_project_children_indented: Option<bool> = None;
    let mut active_project_note_base_indent: Option<usize> = None;
    let mut task_stack: Vec<StackEntry> = Vec::new();
    let mut pending_blank_line = false;

    for raw_line in raw_lines {
        let (indent, rest) = measure_indent(raw_line);
        let trimmed = rest.trim();
        if trimmed.is_empty() {
            pending_blank_line = true;
            continue;
        }

        // 1. Check for Markdown heading project (`# Title` / `## Title` at indent 0).
        if indent == 0
            && let Some(heading_body) = strip_markdown_heading(trimmed)
        {
            let (title, meta) = extract_inline_metadata(heading_body, now, default_times, false);
            if !title.is_empty() {
                let project = build_project_node(title, meta);
                doc.projects.push(project);
                active_project_idx = Some(doc.projects.len() - 1);
                active_project_indent = 0;
                active_project_children_indented = None;
                active_project_note_base_indent = None;
                task_stack.clear();
                pending_blank_line = false;
                continue;
            }
        }

        // 2. Check for explicit task marker (`- [ ]`, `* [x]`, `1. [ ]`, `- `, `* `, `1. `).
        let explicit_marker = strip_explicit_task_marker(trimmed);

        // 3. Check for TaskPaper `Project:` header at indent 0 (only when NOT a bullet task).
        if explicit_marker.is_none()
            && indent == 0
            && let Some(project) = try_parse_taskpaper_project_header(trimmed, now, default_times)
        {
            doc.projects.push(project);
            active_project_idx = Some(doc.projects.len() - 1);
            active_project_indent = 0;
            active_project_children_indented = None;
            active_project_note_base_indent = None;
            task_stack.clear();
            pending_blank_line = false;
            continue;
        }

        // 4. In structured documents (with explicit markers), a non-bullet line indented strictly
        //    deeper than the current task or project is a note line for that node.
        if has_explicit_markers && explicit_marker.is_none() {
            // 4a. Note line belonging to an open task on `task_stack`.
            if let Some(top_idx) = find_note_owner_stack_index(&task_stack, indent) {
                let note_base = task_stack[top_idx].note_base_indent.get_or_insert(indent);
                let note_line = strip_indent_columns(raw_line, (*note_base).min(indent));
                let target_tasks = match active_project_idx {
                    Some(pidx) => &mut doc.projects[pidx].tasks,
                    None => &mut doc.root_tasks,
                };
                if let Some(task_node) = task_at_stack_mut(target_tasks, &task_stack[..=top_idx]) {
                    append_note_line(&mut task_node.note, note_line, pending_blank_line);
                }
                pending_blank_line = false;
                continue;
            }

            // 4b. Note line belonging to the active project (before its first task).
            if task_stack.is_empty()
                && let Some(pidx) = active_project_idx
                && indent > active_project_indent
            {
                let note_base = active_project_note_base_indent.get_or_insert(indent);
                let note_line = strip_indent_columns(raw_line, (*note_base).min(indent));
                append_note_line(&mut doc.projects[pidx].note, note_line, pending_blank_line);
                pending_blank_line = false;
                continue;
            }
        }

        // 5. Otherwise, parse as a task node (either explicit marker or plain-text task line).
        let (prefix_status, body) = match explicit_marker {
            Some((status, rest_body)) => (TaskPrefixKind::ExplicitBullet(status), rest_body),
            None => (TaskPrefixKind::PlainLine, trimmed),
        };

        let base_status = match prefix_status {
            TaskPrefixKind::ExplicitBullet(s) => s,
            TaskPrefixKind::PlainLine => TaskLifecycleStatus::Active,
        };

        let (title, meta) = extract_inline_metadata(body, now, default_times, true);
        if title.is_empty() {
            pending_blank_line = false;
            continue;
        }

        // Decide whether this task stays inside `active_project_idx` or exits to `doc.root_tasks`.
        if active_project_idx.is_some() {
            match active_project_children_indented {
                None => {
                    active_project_children_indented = Some(indent > active_project_indent);
                }
                Some(true) if indent <= active_project_indent => {
                    // Dedented back to or past project header column -> standalone root task.
                    active_project_idx = None;
                    active_project_children_indented = None;
                    active_project_note_base_indent = None;
                    task_stack.clear();
                }
                _ => {}
            }
        }

        let task_node = build_task_node(title, base_status, meta);

        // Pop stack entries whose indent is >= current task's indent.
        while task_stack.last().is_some_and(|e| e.indent >= indent) {
            task_stack.pop();
        }
        // Clamp task depth safely to `MAX_TASK_DEPTH` (root is level 1, max level is 32).
        while task_stack.len() >= MAX_TASK_DEPTH {
            task_stack.pop();
        }

        let target_tasks = match active_project_idx {
            Some(pidx) => &mut doc.projects[pidx].tasks,
            None => &mut doc.root_tasks,
        };

        let new_index = if task_stack.is_empty() {
            target_tasks.push(task_node);
            target_tasks.len() - 1
        } else if let Some(parent) = task_at_stack_mut(target_tasks, &task_stack) {
            parent.children.push(task_node);
            parent.children.len() - 1
        } else {
            target_tasks.push(task_node);
            target_tasks.len() - 1
        };

        task_stack.push(StackEntry {
            indent,
            index_in_parent: new_index,
            note_base_indent: None,
        });
        pending_blank_line = false;
    }

    doc
}

fn find_note_owner_stack_index(stack: &[StackEntry], indent: usize) -> Option<usize> {
    stack.iter().rposition(|entry| indent > entry.indent)
}

fn task_at_stack_mut<'a>(
    roots: &'a mut [OutlineTaskNode],
    stack: &[StackEntry],
) -> Option<&'a mut OutlineTaskNode> {
    let first = stack.first()?;
    let mut current = roots.get_mut(first.index_in_parent)?;
    for entry in &stack[1..] {
        current = current.children.get_mut(entry.index_in_parent)?;
    }
    Some(current)
}

fn append_note_line(slot: &mut Option<String>, line: &str, preceded_by_blank: bool) {
    let trimmed_end = line.trim_end();
    match slot {
        Some(existing) => {
            if preceded_by_blank {
                existing.push_str("\n\n");
            } else {
                existing.push('\n');
            }
            existing.push_str(trimmed_end);
        }
        None => {
            *slot = Some(trimmed_end.to_string());
        }
    }
}

fn measure_indent(line: &str) -> (usize, &str) {
    let mut cols = 0usize;
    let mut byte_idx = 0usize;
    for (i, ch) in line.char_indices() {
        match ch {
            ' ' => {
                cols += 1;
                byte_idx = i + 1;
            }
            '\t' => {
                cols += TAB_WIDTH;
                byte_idx = i + 1;
            }
            '\u{3000}' => {
                cols += 2;
                byte_idx = i + ch.len_utf8();
            }
            _ => break,
        }
    }
    (cols, &line[byte_idx..])
}

fn strip_indent_columns(line: &str, max_cols: usize) -> &str {
    let mut cols = 0usize;
    let mut byte_idx = 0usize;
    for (i, ch) in line.char_indices() {
        let step = match ch {
            ' ' => 1,
            '\t' => TAB_WIDTH,
            '\u{3000}' => 2,
            _ => break,
        };
        if cols + step > max_cols {
            break;
        }
        cols += step;
        byte_idx = i + ch.len_utf8();
    }
    &line[byte_idx..]
}

fn strip_markdown_heading(trimmed: &str) -> Option<&str> {
    let hash_count = trimmed.bytes().take_while(|&b| b == b'#').count();
    if !(1..=6).contains(&hash_count) {
        return None;
    }
    let after = &trimmed[hash_count..];
    let rest = after
        .strip_prefix(' ')
        .or_else(|| after.strip_prefix('\t'))?;
    let body = rest.trim();
    (!body.is_empty()).then_some(body)
}

/// Strips Markdown checklist (`- [ ]`, `* [x]`, `+ [-]`, `1. [ ]`), TaskPaper (`- `), or plain
/// bullet/numbered list markers (`* `, `+ `, `1. `, `1) `) from a trimmed line.
fn strip_explicit_task_marker(trimmed: &str) -> Option<(TaskLifecycleStatus, &str)> {
    // 1. Bullet markers: `- `, `* `, `+ ` (optionally followed by `[ ]` / `[x]` / `[-]`).
    let after_bullet = trimmed
        .strip_prefix("- ")
        .or_else(|| trimmed.strip_prefix("-\t"))
        .or_else(|| trimmed.strip_prefix("* "))
        .or_else(|| trimmed.strip_prefix("*\t"))
        .or_else(|| trimmed.strip_prefix("+ "))
        .or_else(|| trimmed.strip_prefix("+\t"))
        .or_else(|| strip_ordered_list_prefix(trimmed))?;

    let rest = after_bullet.trim_start();
    if let Some((status, after_box)) = strip_checkbox_prefix(rest) {
        return Some((status, after_box));
    }

    Some((TaskLifecycleStatus::Active, rest))
}

fn strip_ordered_list_prefix(trimmed: &str) -> Option<&str> {
    let digit_count = trimmed.bytes().take_while(u8::is_ascii_digit).count();
    if digit_count == 0 || digit_count > 6 {
        return None;
    }
    let after_digits = &trimmed[digit_count..];
    let after_punct = after_digits
        .strip_prefix('.')
        .or_else(|| after_digits.strip_prefix(')'))?;
    after_punct
        .strip_prefix(' ')
        .or_else(|| after_punct.strip_prefix('\t'))
}

fn strip_checkbox_prefix(rest: &str) -> Option<(TaskLifecycleStatus, &str)> {
    let bytes = rest.as_bytes();
    if bytes.len() < 3 || bytes[0] != b'[' || bytes[2] != b']' {
        return None;
    }
    let status = match bytes[1] {
        b' ' => TaskLifecycleStatus::Active,
        b'x' | b'X' => TaskLifecycleStatus::Completed,
        b'-' | b'~' => TaskLifecycleStatus::Dropped,
        _ => return None,
    };
    let after = &rest[3..];
    if after.is_empty() {
        return Some((status, ""));
    }
    if after.starts_with(' ') || after.starts_with('\t') {
        Some((status, after.trim_start()))
    } else {
        None
    }
}

fn try_parse_taskpaper_project_header(
    trimmed: &str,
    now: NaiveDateTime,
    default_times: DefaultTimes,
) -> Option<OutlineProjectNode> {
    let (cleaned, meta) = extract_inline_metadata(trimmed, now, default_times, false);
    let title = cleaned.strip_suffix(':')?.trim();
    if title.is_empty() || title.ends_with("://") {
        return None;
    }
    Some(build_project_node(title.to_string(), meta))
}

fn build_project_node(title: String, meta: ParsedMetadata) -> OutlineProjectNode {
    let project_type = if meta.single_actions {
        ProjectType::SingleActions
    } else if meta.parallel == Some(false) {
        ProjectType::Sequential
    } else {
        ProjectType::Parallel
    };
    let status = meta
        .project_status_override
        .unwrap_or(match meta.task_status_override {
            Some(TaskLifecycleStatus::Completed) => ProjectStatus::Completed,
            Some(TaskLifecycleStatus::Dropped) => ProjectStatus::Dropped,
            _ => ProjectStatus::Active,
        });
    OutlineProjectNode {
        title,
        note: None,
        project_type,
        auto_complete: meta.auto_complete.unwrap_or(false),
        defer_at: meta.defer_at,
        planned_at: meta.planned_at,
        due_at: meta.due_at,
        flagged: meta.flagged,
        status,
        tasks: Vec::new(),
    }
}

fn build_task_node(
    title: String,
    base_status: TaskLifecycleStatus,
    meta: ParsedMetadata,
) -> OutlineTaskNode {
    let status = meta.task_status_override.unwrap_or(base_status);
    let order_mode = if meta.parallel == Some(false) {
        OrderMode::Sequential
    } else {
        OrderMode::Parallel
    };
    OutlineTaskNode {
        title,
        note: None,
        status,
        order_mode,
        defer_at: meta.defer_at,
        planned_at: meta.planned_at,
        due_at: meta.due_at,
        flagged: meta.flagged,
        estimated_minutes: meta.estimated_minutes,
        done_at: meta.done_at,
        tags: meta.tags,
        children: Vec::new(),
    }
}

/// Scans `input` for recognized `@directive` / `@directive(...)` tokens (and `#tag` tokens when
/// `allow_hash_tags` is `true`) positioned at whitespace boundaries, returning the cleaned title
/// and extracted [`ParsedMetadata`].
fn extract_inline_metadata(
    input: &str,
    now: NaiveDateTime,
    default_times: DefaultTimes,
    allow_hash_tags: bool,
) -> (String, ParsedMetadata) {
    let mut meta = ParsedMetadata::default();
    let mut cleaned = String::with_capacity(input.len());
    let mut idx = 0usize;
    let mut at_boundary = true;

    while idx < input.len() {
        let rest = &input[idx..];
        let ch = rest.chars().next().expect("idx < input.len()");

        if at_boundary && ch == '@' {
            if let Some(consumed) = try_consume_at_directive(rest, now, default_times, &mut meta) {
                idx += consumed;
                at_boundary = false;
                continue;
            }
        } else if at_boundary
            && allow_hash_tags
            && ch == '#'
            && let Some((consumed, tag_name)) = try_consume_hash_tag(rest)
        {
            push_unique_tag(&mut meta.tags, tag_name);
            idx += consumed;
            at_boundary = false;
            continue;
        }

        cleaned.push(ch);
        at_boundary = ch.is_whitespace();
        idx += ch.len_utf8();
    }

    let normalized_title = collapse_whitespace(&cleaned);
    (normalized_title, meta)
}

fn try_consume_at_directive(
    rest: &str,
    now: NaiveDateTime,
    default_times: DefaultTimes,
    meta: &mut ParsedMetadata,
) -> Option<usize> {
    let after_at = rest.strip_prefix('@')?;
    let name_len = after_at
        .bytes()
        .take_while(|b| b.is_ascii_alphabetic() || *b == b'_' || *b == b'-')
        .count();
    if name_len == 0 {
        return None;
    }

    let key = after_at[..name_len].to_ascii_lowercase();
    let after_key = &after_at[name_len..];

    let (arg_opt, total_consumed) = if let Some(after_open) = after_key.strip_prefix('(') {
        let close_pos = find_matching_paren(after_open)?;
        let arg = &after_open[..close_pos];
        let consumed = 1 + name_len + 1 + close_pos + 1;
        // Must end at whitespace or end-of-string (or punctuation `,` / `;`).
        if let Some(next_ch) = rest[consumed..].chars().next()
            && !next_ch.is_whitespace()
        {
            return None;
        }
        (Some(arg), consumed)
    } else {
        let consumed = 1 + name_len;
        if let Some(next_ch) = rest[consumed..].chars().next()
            && !next_ch.is_whitespace()
        {
            return None;
        }
        (None, consumed)
    };

    let applied = apply_directive(&key, arg_opt, now, default_times, meta);
    applied.then_some(total_consumed)
}

fn find_matching_paren(s: &str) -> Option<usize> {
    let mut depth = 0usize;
    for (i, ch) in s.char_indices() {
        match ch {
            '(' => depth += 1,
            ')' => {
                if depth == 0 {
                    return Some(i);
                }
                depth -= 1;
            }
            _ => {}
        }
    }
    None
}

fn apply_directive(
    key: &str,
    arg: Option<&str>,
    now: NaiveDateTime,
    default_times: DefaultTimes,
    meta: &mut ParsedMetadata,
) -> bool {
    match key {
        "due" => {
            let Some(raw) = arg.map(str::trim).filter(|s| !s.is_empty()) else {
                return false;
            };
            let policy = default_times.clock_policy(ScheduleKind::Due);
            let Ok(dt) = parse_smart_datetime(raw, now, policy) else {
                return false;
            };
            meta.due_at = Some(dt);
            true
        }
        "defer" | "start" => {
            let Some(raw) = arg.map(str::trim).filter(|s| !s.is_empty()) else {
                return false;
            };
            let policy = default_times.clock_policy(ScheduleKind::Defer);
            let Ok(dt) = parse_smart_datetime(raw, now, policy) else {
                return false;
            };
            meta.defer_at = Some(dt);
            true
        }
        "planned" | "plan" => {
            let Some(raw) = arg.map(str::trim).filter(|s| !s.is_empty()) else {
                return false;
            };
            let policy = default_times.clock_policy(ScheduleKind::Planned);
            let Ok(dt) = parse_smart_datetime(raw, now, policy) else {
                return false;
            };
            meta.planned_at = Some(dt);
            true
        }
        "tags" | "tag" | "context" => {
            let Some(raw) = arg else {
                return false;
            };
            for part in raw.split([',', '，']) {
                let tag = part.trim();
                if !tag.is_empty() {
                    push_unique_tag(&mut meta.tags, tag);
                }
            }
            true
        }
        "estimate" | "est" => {
            let Some(raw) = arg.map(str::trim).filter(|s| !s.is_empty()) else {
                return false;
            };
            let Some(mins) = parse_estimate_minutes(raw) else {
                return false;
            };
            meta.estimated_minutes = Some(mins);
            true
        }
        "flagged" | "flag" => match arg.map(str::trim) {
            None | Some("") => {
                meta.flagged = true;
                true
            }
            Some(val) => match parse_bool_word(val) {
                Some(b) => {
                    meta.flagged = b;
                    true
                }
                None => false,
            },
        },
        "parallel" => match arg.map(str::trim) {
            None | Some("") => {
                meta.parallel = Some(true);
                true
            }
            Some(val) => match parse_bool_word(val) {
                Some(b) => {
                    meta.parallel = Some(b);
                    true
                }
                None => false,
            },
        },
        "autodone" | "autocomplete" | "auto_complete" => match arg.map(str::trim) {
            None | Some("") => {
                meta.auto_complete = Some(true);
                true
            }
            Some(val) => match parse_bool_word(val) {
                Some(b) => {
                    meta.auto_complete = Some(b);
                    true
                }
                None => false,
            },
        },
        "singleactions" | "single_actions" => {
            meta.single_actions = true;
            true
        }
        "type" => match arg.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("single_actions" | "singleactions" | "single") => {
                meta.single_actions = true;
                true
            }
            Some("sequential" | "seq") => {
                meta.parallel = Some(false);
                true
            }
            Some("parallel") => {
                meta.parallel = Some(true);
                true
            }
            _ => false,
        },
        "done" | "completed" => {
            meta.task_status_override = Some(TaskLifecycleStatus::Completed);
            meta.project_status_override = Some(ProjectStatus::Completed);
            if let Some(raw) = arg.map(str::trim).filter(|s| !s.is_empty())
                && let Ok(dt) = parse_smart_datetime(raw, now, DefaultClockPolicy::DeferStartOfDay)
            {
                meta.done_at = Some(dt);
            }
            true
        }
        "dropped" => {
            meta.task_status_override = Some(TaskLifecycleStatus::Dropped);
            meta.project_status_override = Some(ProjectStatus::Dropped);
            true
        }
        "onhold" | "on_hold" => {
            meta.project_status_override = Some(ProjectStatus::OnHold);
            true
        }
        "status" => match arg.map(|s| s.trim().to_ascii_lowercase()).as_deref() {
            Some("active") => {
                meta.task_status_override = Some(TaskLifecycleStatus::Active);
                meta.project_status_override = Some(ProjectStatus::Active);
                true
            }
            Some("on_hold" | "onhold") => {
                meta.project_status_override = Some(ProjectStatus::OnHold);
                true
            }
            Some("completed" | "done") => {
                meta.task_status_override = Some(TaskLifecycleStatus::Completed);
                meta.project_status_override = Some(ProjectStatus::Completed);
                true
            }
            Some("dropped") => {
                meta.task_status_override = Some(TaskLifecycleStatus::Dropped);
                meta.project_status_override = Some(ProjectStatus::Dropped);
                true
            }
            _ => false,
        },
        _ => false,
    }
}

fn parse_bool_word(raw: &str) -> Option<bool> {
    if raw.eq_ignore_ascii_case("true") || raw == "1" || raw.eq_ignore_ascii_case("yes") {
        Some(true)
    } else if raw.eq_ignore_ascii_case("false") || raw == "0" || raw.eq_ignore_ascii_case("no") {
        Some(false)
    } else {
        None
    }
}

fn try_consume_hash_tag(rest: &str) -> Option<(usize, &str)> {
    let after_hash = rest.strip_prefix('#')?;
    let tok_len = after_hash
        .find(char::is_whitespace)
        .unwrap_or(after_hash.len());
    let token = &after_hash[..tok_len];
    if token.is_empty() || token.starts_with('#') {
        return None;
    }
    let has_content = token.chars().any(|c| c.is_alphanumeric() || !c.is_ascii());
    if !has_content {
        return None;
    }
    Some((1 + tok_len, token))
}

fn push_unique_tag(tags: &mut Vec<String>, raw: &str) {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return;
    }
    if !tags
        .iter()
        .any(|existing| existing.eq_ignore_ascii_case(trimmed))
    {
        tags.push(trimmed.to_string());
    }
}

fn collapse_whitespace(raw: &str) -> String {
    let mut out = String::with_capacity(raw.len());
    let mut prev_space = false;
    for ch in raw.trim().chars() {
        if ch.is_whitespace() {
            if !prev_space {
                out.push(' ');
                prev_space = true;
            }
        } else {
            out.push(ch);
            prev_space = false;
        }
    }
    out
}

// ---------------------------------------------------------------------------
// 4. Unit Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;

    use super::{
        MAX_TASK_DEPTH, OutlineExportFormat, OutlineProjectNode, OutlineTaskNode,
        ParsedOutlineDocument, format_estimate_minutes, format_outline_document,
        parse_estimate_minutes, parse_structured_outline,
    };
    use crate::domain::{
        OrderMode, ProjectStatus, ProjectType, TaskLifecycleStatus, normalize_defer_at,
        normalize_due_at,
    };

    fn sample_now() -> chrono::NaiveDateTime {
        // Tuesday, 2026-12-08 10:00
        NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap()
    }

    #[test]
    fn markdown_checklist_three_level_lossless_roundtrip() {
        let now = sample_now();
        let original = ParsedOutlineDocument {
            projects: Vec::new(),
            root_tasks: vec![OutlineTaskNode {
                title: "季度产品发布准备".to_string(),
                note: Some("核对所有模块变更记录\n同步测试报告链接".to_string()),
                status: TaskLifecycleStatus::Active,
                order_mode: OrderMode::Sequential,
                defer_at: Some(normalize_defer_at("2026-12-10 09:00").unwrap()),
                planned_at: Some(normalize_defer_at("2026-12-11 09:00").unwrap()),
                due_at: Some(normalize_due_at("2026-12-12 18:00").unwrap()),
                flagged: true,
                estimated_minutes: Some(90),
                done_at: None,
                tags: vec!["发布".to_string(), "重点".to_string()],
                children: vec![
                    OutlineTaskNode {
                        title: "整理更新日志".to_string(),
                        note: Some("包含 OPT-21 与 OPT-17".to_string()),
                        status: TaskLifecycleStatus::Active,
                        order_mode: OrderMode::Parallel,
                        defer_at: None,
                        planned_at: None,
                        due_at: None,
                        flagged: false,
                        estimated_minutes: Some(30),
                        done_at: None,
                        tags: vec!["文档".to_string()],
                        children: vec![OutlineTaskNode {
                            title: "核对版本号".to_string(),
                            note: None,
                            status: TaskLifecycleStatus::Completed,
                            order_mode: OrderMode::Parallel,
                            defer_at: None,
                            planned_at: None,
                            due_at: None,
                            flagged: false,
                            estimated_minutes: Some(15),
                            done_at: Some(normalize_defer_at("2026-12-08").unwrap()),
                            tags: Vec::new(),
                            children: Vec::new(),
                        }],
                    },
                    OutlineTaskNode {
                        title: "旧版兼容方案".to_string(),
                        note: None,
                        status: TaskLifecycleStatus::Dropped,
                        order_mode: OrderMode::Parallel,
                        defer_at: None,
                        planned_at: None,
                        due_at: None,
                        flagged: false,
                        estimated_minutes: None,
                        done_at: None,
                        tags: Vec::new(),
                        children: Vec::new(),
                    },
                ],
            }],
        };

        let exported = format_outline_document(&original, OutlineExportFormat::MarkdownChecklist);
        assert!(exported.contains("- [ ] 季度产品发布准备"));
        assert!(exported.contains("@estimate(1h30m)"));
        assert!(exported.contains("  - [ ] 整理更新日志"));
        assert!(exported.contains("    - [x] 核对版本号"));
        assert!(exported.contains("  - [-] 旧版兼容方案"));

        let reparsed = parse_structured_outline(&exported, now);
        assert_eq!(reparsed, original);
        let stats = reparsed.stats();
        assert_eq!(stats.project_count, 0);
        assert_eq!(stats.total_task_count, 4);
        assert_eq!(stats.subtask_count, 3);
        assert_eq!(stats.unique_tag_count, 3);
        assert_eq!(stats.max_depth, 3);
    }

    #[test]
    fn taskpaper_project_and_nested_actions_lossless_roundtrip() {
        let now = sample_now();
        let original = ParsedOutlineDocument {
            projects: vec![OutlineProjectNode {
                title: "桌面端冲刺".to_string(),
                note: Some("项目目标：零卡顿\n覆盖浅深主题".to_string()),
                project_type: ProjectType::Sequential,
                auto_complete: true,
                defer_at: Some(normalize_defer_at("2026-12-09 08:30").unwrap()),
                planned_at: Some(normalize_defer_at("2026-12-10 09:00").unwrap()),
                due_at: Some(normalize_due_at("2026-12-20 23:59").unwrap()),
                flagged: true,
                status: ProjectStatus::Active,
                tasks: vec![
                    OutlineTaskNode {
                        title: "完成剪贴板模块".to_string(),
                        note: Some("支持 UTF-16\n支持测试注入".to_string()),
                        status: TaskLifecycleStatus::Active,
                        order_mode: OrderMode::Parallel,
                        defer_at: Some(normalize_defer_at("2026-12-10 09:00").unwrap()),
                        planned_at: Some(normalize_defer_at("2026-12-11 09:00").unwrap()),
                        due_at: Some(normalize_due_at("2026-12-12 23:59").unwrap()),
                        flagged: true,
                        estimated_minutes: Some(90),
                        done_at: None,
                        tags: vec!["工作".to_string(), "重点".to_string()],
                        children: vec![OutlineTaskNode {
                            title: "编写单元测试".to_string(),
                            note: Some("至少 16 个测试".to_string()),
                            status: TaskLifecycleStatus::Active,
                            order_mode: OrderMode::Parallel,
                            defer_at: None,
                            planned_at: None,
                            due_at: None,
                            flagged: false,
                            estimated_minutes: Some(45),
                            done_at: None,
                            tags: vec!["测试".to_string()],
                            children: vec![OutlineTaskNode {
                                title: "校验 30 帧稳态".to_string(),
                                note: None,
                                status: TaskLifecycleStatus::Completed,
                                order_mode: OrderMode::Parallel,
                                defer_at: None,
                                planned_at: None,
                                due_at: None,
                                flagged: false,
                                estimated_minutes: None,
                                done_at: Some(normalize_defer_at("2026-12-08").unwrap()),
                                tags: Vec::new(),
                                children: Vec::new(),
                            }],
                        }],
                    },
                    OutlineTaskNode {
                        title: "归档旧文档".to_string(),
                        note: None,
                        status: TaskLifecycleStatus::Completed,
                        order_mode: OrderMode::Parallel,
                        defer_at: None,
                        planned_at: None,
                        due_at: None,
                        flagged: false,
                        estimated_minutes: Some(15),
                        done_at: Some(normalize_defer_at("2026-12-08").unwrap()),
                        tags: Vec::new(),
                        children: Vec::new(),
                    },
                ],
            }],
            root_tasks: Vec::new(),
        };

        let exported = format_outline_document(&original, OutlineExportFormat::TaskPaper);
        assert!(exported.starts_with("桌面端冲刺: @parallel(false) @autodone(true)"));
        assert!(exported.contains("\t- 完成剪贴板模块"));
        assert!(exported.contains("@done(2026-12-08)"));

        let reparsed = parse_structured_outline(&exported, now);
        assert_eq!(reparsed, original);
    }

    #[test]
    fn parses_smart_chinese_dates_hash_tags_mixed_markers_and_preserves_emails() {
        let now = sample_now(); // Tuesday 2026-12-08 10:00
        let input = "\
- [ ] 交周报 @due(周五 18:00) @planned(明天) @defer(+1d 09:00) @estimate(30m) @tags(工作) #加急 @flagged
* [x] 回复 alice@example.com 邮件 #客户 @estimate(1h30m)
1. [ ] 准备演示材料 @estimate(45)
  - 核对 https://example.com/docs#intro 链接 #文档
";
        let doc = parse_structured_outline(input, now);
        assert!(doc.projects.is_empty());
        assert_eq!(doc.root_tasks.len(), 3);

        let first = &doc.root_tasks[0];
        assert_eq!(first.title, "交周报");
        assert_eq!(
            first.due_at,
            Some(normalize_due_at("2026-12-11 18:00").unwrap())
        );
        assert_eq!(
            first.planned_at,
            Some(normalize_defer_at("2026-12-09 00:00").unwrap())
        );
        assert_eq!(
            first.defer_at,
            Some(normalize_defer_at("2026-12-09 09:00").unwrap())
        );
        assert_eq!(first.estimated_minutes, Some(30));
        assert_eq!(first.tags, vec!["工作", "加急"]);
        assert!(first.flagged);

        let second = &doc.root_tasks[1];
        assert_eq!(second.title, "回复 alice@example.com 邮件");
        assert_eq!(second.status, TaskLifecycleStatus::Completed);
        assert_eq!(second.tags, vec!["客户"]);
        assert_eq!(second.estimated_minutes, Some(90));

        let third = &doc.root_tasks[2];
        assert_eq!(third.title, "准备演示材料");
        assert_eq!(third.estimated_minutes, Some(45));
        assert_eq!(third.children.len(), 1);
        assert_eq!(
            third.children[0].title,
            "核对 https://example.com/docs#intro 链接"
        );
        assert_eq!(third.children[0].tags, vec!["文档"]);
    }

    #[test]
    fn date_only_directives_use_default_times_while_explicit_times_win() {
        use super::parse_structured_outline_with_defaults;
        use crate::domain::time::{DefaultTimes, TimeOfDay};

        let now = sample_now(); // Tuesday 2026-12-08 10:00
        let input = "\
# 年终项目 @due(2026-12-31) @defer(12/10) @planned(2026-12-15)
- [ ] 只有日期 @due(2026-12-20) @defer(明天) @planned(+3d)
- [ ] 写明时刻 @due(2026-12-20 09:30) @defer(明天 07:00) @planned(+3d 23:59)
- [x] 已完成 @done(2026-12-08)
";
        let as_strs = |dt: &Option<crate::domain::FloatingLocalDateTime>| {
            dt.as_ref().map(|d| d.as_str().to_string())
        };

        // Factory defaults: defer 00:00, planned 00:00, due 17:00.
        let factory = parse_structured_outline(input, now);
        let project = &factory.projects[0];
        assert_eq!(
            as_strs(&project.due_at).as_deref(),
            Some("2026-12-31T17:00")
        );
        assert_eq!(
            as_strs(&project.defer_at).as_deref(),
            Some("2026-12-10T00:00")
        );
        assert_eq!(
            as_strs(&project.planned_at).as_deref(),
            Some("2026-12-15T00:00")
        );
        let date_only = &project.tasks[0];
        assert_eq!(
            as_strs(&date_only.due_at).as_deref(),
            Some("2026-12-20T17:00")
        );
        assert_eq!(
            as_strs(&date_only.defer_at).as_deref(),
            Some("2026-12-09T00:00")
        );
        assert_eq!(
            as_strs(&date_only.planned_at).as_deref(),
            Some("2026-12-11T00:00")
        );

        // Configured defaults apply per kind to date-only directives only.
        let times = DefaultTimes {
            defer: TimeOfDay::new(8, 0).unwrap(),
            planned: TimeOfDay::new(9, 30).unwrap(),
            due: TimeOfDay::new(18, 45).unwrap(),
        };
        let custom = parse_structured_outline_with_defaults(input, now, times);
        let project = &custom.projects[0];
        assert_eq!(
            as_strs(&project.due_at).as_deref(),
            Some("2026-12-31T18:45")
        );
        assert_eq!(
            as_strs(&project.defer_at).as_deref(),
            Some("2026-12-10T08:00")
        );
        assert_eq!(
            as_strs(&project.planned_at).as_deref(),
            Some("2026-12-15T09:30")
        );
        let date_only = &project.tasks[0];
        assert_eq!(
            as_strs(&date_only.due_at).as_deref(),
            Some("2026-12-20T18:45")
        );
        assert_eq!(
            as_strs(&date_only.defer_at).as_deref(),
            Some("2026-12-09T08:00")
        );
        assert_eq!(
            as_strs(&date_only.planned_at).as_deref(),
            Some("2026-12-11T09:30")
        );

        for doc in [&factory, &custom] {
            let explicit = &doc.projects[0].tasks[1];
            assert_eq!(
                as_strs(&explicit.due_at).as_deref(),
                Some("2026-12-20T09:30")
            );
            assert_eq!(
                as_strs(&explicit.defer_at).as_deref(),
                Some("2026-12-09T07:00")
            );
            assert_eq!(
                as_strs(&explicit.planned_at).as_deref(),
                Some("2026-12-11T23:59")
            );
            // Completion dates are not schedule defaults and stay at start of day.
            assert_eq!(
                as_strs(&doc.projects[0].tasks[2].done_at).as_deref(),
                Some("2026-12-08T00:00")
            );
        }
    }

    #[test]
    fn parses_plain_indented_text_and_clamps_depth_to_max_task_depth() {
        let now = sample_now();
        let plain = "\
准备季度汇报 @flagged
  收集部门数据
    联系研发
    联系设计
  整理幻灯片
预订会议室
";
        let doc = parse_structured_outline(plain, now);
        assert_eq!(doc.root_tasks.len(), 2);
        assert_eq!(doc.root_tasks[0].title, "准备季度汇报");
        assert!(doc.root_tasks[0].flagged);
        assert_eq!(doc.root_tasks[0].children.len(), 2);
        assert_eq!(doc.root_tasks[0].children[0].children.len(), 2);
        assert_eq!(doc.root_tasks[1].title, "预订会议室");

        // Build a 40-level nested input and ensure depth is clamped to MAX_TASK_DEPTH (32).
        let mut deep = String::new();
        for depth in 0..40 {
            deep.push_str(&"  ".repeat(depth));
            deep.push_str(&format!("- 层级 {depth}\n"));
        }
        let deep_doc = parse_structured_outline(&deep, now);
        let stats = deep_doc.stats();
        assert_eq!(stats.total_task_count, 40);
        assert_eq!(stats.max_depth, MAX_TASK_DEPTH);
    }

    #[test]
    fn estimate_minutes_parsing_and_formatting_variants() {
        assert_eq!(parse_estimate_minutes("15m"), Some(15));
        assert_eq!(parse_estimate_minutes("1h"), Some(60));
        assert_eq!(parse_estimate_minutes("1h30m"), Some(90));
        assert_eq!(parse_estimate_minutes("1.5h"), Some(90));
        assert_eq!(parse_estimate_minutes("45"), Some(45));
        assert_eq!(parse_estimate_minutes("1小时30分"), Some(90));
        assert_eq!(parse_estimate_minutes("0"), None);
        assert_eq!(parse_estimate_minutes("abc"), None);

        assert_eq!(format_estimate_minutes(15), "15m");
        assert_eq!(format_estimate_minutes(60), "1h");
        assert_eq!(format_estimate_minutes(90), "1h30m");
    }
}
