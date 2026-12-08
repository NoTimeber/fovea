//! OmniFocus 4-inspired cross-view global search stage (`F-54`).
//!
//! Renders strictly from an in-memory [`GlobalSearchViewModel`] with zero SQLite I/O during frame
//! rendering. Supports scope switching (`仅当前视图` vs `全部内容`), grouped results across
//! projects, tags, and tasks, UTF-8 safe match snippet extraction, and viewport-culled virtual
//! scrolling for multi-thousand-item result sets.

use std::collections::HashSet;
use std::ops::Range;

use chrono::{Datelike, NaiveDateTime};
use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, Rect, Response, Style, Ui};
use fovea_core::{
    DefaultTimes, FloatingLocalDateTime, ProjectStatus, ProjectSummary, ProjectType, ScheduleKind,
    TagStatus, TagSummary, TaskAvailability, TaskItemView, TaskLifecycleStatus, TaskUrgency,
};
use uuid::Uuid;

use crate::context_menu::{ContextMenuState, Point, context_menu_trigger_point};
use crate::multi_select::ClickModifiers;
use crate::note_links::{
    ExpandedNoteCardAction, ExpandedNotesState, extract_note_urls_from_opt,
    note_expand_toggle_button, render_inline_expanded_note_card_with_palette,
    render_note_link_pills_with_palette,
};
use crate::theme::{
    Palette, format_compact_schedule_for_kind, project_status_label, project_type_short_label,
    tag_status_label,
};
use crate::views::BuiltInView;
use crate::widgets::{
    StatusCircleSpec, canvas_activated, completion_circle_button_with_spec, due_soon_schedule_chip,
    flag_button, focusable_button_canvas, inherited_flag_chip, meta_inline_item,
    mini_solid_flag_indicator, outline_icon_button,
};

/// Extra virtual rows rendered above and below the scroll viewport for smooth scrolling.
const SEARCH_LIST_OVERSCAN_ROWS: usize = 4;

/// Default fallback viewport height before the first layout measurement completes.
const DEFAULT_FALLBACK_VIEWPORT_H: f32 = 560.0;

/// Estimated logical slot height for section headers in the virtualized search list.
const SECTION_HEADER_SLOT_H: f32 = 34.0;

/// Estimated logical slot height for a compact project hit row without a note snippet.
const PROJECT_ROW_SLOT_H: f32 = 52.0;

/// Estimated logical slot height for a project hit row displaying a matched note snippet.
const PROJECT_ROW_WITH_SNIPPET_SLOT_H: f32 = 72.0;

/// Estimated logical slot height for a tag hit row.
const TAG_ROW_SLOT_H: f32 = 44.0;

/// Estimated logical slot height for an unselected task hit row without a note snippet.
const TASK_ROW_SLOT_H: f32 = 64.0;

/// Estimated logical slot height for an unselected task hit row with a note snippet.
const TASK_ROW_WITH_SNIPPET_SLOT_H: f32 = 84.0;

/// Estimated logical slot height for a selected blue task card without a note snippet.
const TASK_SELECTED_SLOT_H: f32 = 88.0;

/// Estimated logical slot height for a selected blue task card with a note snippet.
const TASK_SELECTED_WITH_SNIPPET_SLOT_H: f32 = 108.0;

/// Extra estimated height added to a task hit row whose inline multiline note card is expanded.
const TASK_EXPANDED_NOTE_EXTRA_H: f32 = 124.0;

/// Scope controlling whether global search restricts matches to the active view or searches
/// across the entire workspace (`搜索此处` vs `搜索全部内容`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum SearchScope {
    /// Restrict results to the currently active perspective/view (`仅当前视图`).
    CurrentView,
    /// Search across all projects, folders, tags, and tasks (`全部内容`).
    #[default]
    Everywhere,
}

impl SearchScope {
    /// Concise Simplified Chinese label displayed inside the header segmented toggle.
    pub const fn label(self) -> &'static str {
        match self {
            Self::CurrentView => "仅当前视图",
            Self::Everywhere => "全部内容",
        }
    }

    /// Descriptive Simplified Chinese phrase matching OmniFocus search scope wording.
    pub const fn description(self) -> &'static str {
        match self {
            Self::CurrentView => "搜索此处",
            Self::Everywhere => "搜索全部内容",
        }
    }

    /// Returns the opposite search scope.
    pub const fn toggle(self) -> Self {
        match self {
            Self::CurrentView => Self::Everywhere,
            Self::Everywhere => Self::CurrentView,
        }
    }
}

/// Matched project row displayed in the "项目" section of the global search stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchProjectHit {
    pub project_id: Uuid,
    pub title: String,
    /// Ancestor folder titles from root to direct parent (empty indicates workspace root).
    pub folder_path: Vec<String>,
    pub status: ProjectStatus,
    pub project_type: ProjectType,
    pub remaining_task_count: u64,
    pub flagged: bool,
    pub due_at: Option<FloatingLocalDateTime>,
    /// Context snippet around a note match extracted safely at UTF-8 char boundaries.
    pub matched_note_snippet: Option<String>,
}

impl SearchProjectHit {
    /// Builds a [`SearchProjectHit`] from a [`ProjectSummary`], resolved folder breadcrumb path,
    /// and active search query.
    pub fn from_summary(
        summary: &ProjectSummary,
        folder_path: Vec<String>,
        query: &str,
        max_snippet_chars: usize,
    ) -> Self {
        let project = &summary.project;
        let matched_note_snippet = project
            .note
            .as_deref()
            .and_then(|note| extract_match_snippet(note, query, max_snippet_chars));
        Self {
            project_id: project.id,
            title: project.title.clone(),
            folder_path,
            status: project.status,
            project_type: project.project_type,
            remaining_task_count: summary.remaining_task_count,
            flagged: project.flagged,
            due_at: project.due_at.clone(),
            matched_note_snippet,
        }
    }

    /// Formats the project's folder breadcrumb path (falling back to `"根目录"` when at root).
    pub fn folder_path_label(&self) -> String {
        if self.folder_path.is_empty() {
            "根目录".to_string()
        } else {
            self.folder_path.join(" / ")
        }
    }
}

/// Matched tag row displayed in the "标签" section of the global search stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchTagHit {
    pub tag_id: Uuid,
    pub name: String,
    /// Full hierarchy path from root tag to this tag (e.g. `["工作", "办公桌"]`).
    pub hierarchy_path: Vec<String>,
    pub status: TagStatus,
    pub available_task_count: u64,
}

impl SearchTagHit {
    /// Builds a [`SearchTagHit`] from a [`TagSummary`] and its ancestor tag path.
    pub fn from_summary(summary: &TagSummary, mut ancestor_path: Vec<String>) -> Self {
        ancestor_path.push(summary.tag.title.clone());
        Self {
            tag_id: summary.tag.id,
            name: summary.tag.title.clone(),
            hierarchy_path: ancestor_path,
            status: summary.tag.status,
            available_task_count: summary.active_task_count,
        }
    }

    /// Returns the full hierarchy display label when nested, or the tag name for root tags.
    pub fn hierarchy_label(&self) -> String {
        if self.hierarchy_path.is_empty() {
            self.name.clone()
        } else {
            self.hierarchy_path.join(" / ")
        }
    }
}

/// Matched task/action card displayed in the "动作" section of the global search stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SearchTaskHit {
    pub item: TaskItemView,
    /// Formatted owning project path (e.g. `"工作 / Q4 规划"`), or `None` when in Inbox.
    pub project_path: Option<String>,
    /// Tag display names attached to this task.
    pub tag_names: Vec<String>,
    /// Orthogonal availability badge (`Available`, `Blocked`, `Completed`, `Dropped`).
    pub availability: TaskAvailability,
    /// Whether this task is currently a "next action" (`下一步`).
    pub is_next: bool,
    /// Orthogonal time urgency (`None`, `DueSoon`, `Overdue`).
    pub urgency: TaskUrgency,
    /// Context snippet around a note match extracted safely at UTF-8 char boundaries.
    pub matched_note_snippet: Option<String>,
}

impl SearchTaskHit {
    /// Builds a [`SearchTaskHit`] from a hydrated [`TaskItemView`] and orthogonal status metadata.
    pub fn from_task_view(
        item: TaskItemView,
        project_path: Option<String>,
        availability: TaskAvailability,
        is_next: bool,
        urgency: TaskUrgency,
        query: &str,
        max_snippet_chars: usize,
    ) -> Self {
        let tag_names = item.tags.iter().map(|tag| tag.title.clone()).collect();
        let matched_note_snippet = item
            .task
            .note
            .as_deref()
            .and_then(|note| extract_match_snippet(note, query, max_snippet_chars));
        Self {
            item,
            project_path,
            tag_names,
            availability,
            is_next,
            urgency,
            matched_note_snippet,
        }
    }
}

/// Categorized cross-view search results rendered by [`render_global_search_stage`].
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct GlobalSearchViewModel {
    pub query: String,
    pub scope: SearchScope,
    /// Optional human-readable label of the current view (e.g. `"收件箱"`), shown in scope hints.
    pub current_view_label: Option<String>,
    /// Whether completed and dropped items are included in the search result set.
    pub include_closed: bool,
    pub matched_projects: Vec<SearchProjectHit>,
    pub matched_tags: Vec<SearchTagHit>,
    pub matched_tasks: Vec<SearchTaskHit>,
}

impl GlobalSearchViewModel {
    /// Returns the total number of matched entities across projects, tags, and tasks.
    pub fn total_hits(&self) -> usize {
        self.matched_projects.len() + self.matched_tags.len() + self.matched_tasks.len()
    }

    /// Returns `true` when none of the three sections contains a match.
    pub fn is_empty(&self) -> bool {
        self.total_hits() == 0
    }
}

/// Interactive action emitted by [`render_global_search_stage`] for the host application to execute.
#[derive(Debug, Clone, Copy, PartialEq)]
pub enum SearchUiAction {
    SetScope(SearchScope),
    ClearSearch,
    JumpToProject(Uuid),
    JumpToTag(Uuid),
    SelectTask(Uuid),
    JumpToTaskContext(Uuid),
    ToggleTaskComplete(Uuid),
    ToggleTaskFlag(Uuid),
    ContextMenuTask { task_id: Uuid, anchor: Point },
}

/// Upgraded interactive action emitted by [`render_global_search_stage_with_options`] (`OPT-23` /
/// `OPT-24`), adding `ClickModifiers` pass-through for multi-selection, inline note
/// expand/collapse, and clickable `🔗` URL launches.
#[derive(Debug, Clone, PartialEq)]
pub enum SearchStageAction {
    SetScope(SearchScope),
    ClearSearch,
    JumpToProject(Uuid),
    JumpToTag(Uuid),
    /// Clicked a task result row with desktop modifier keys (`plain`, `Ctrl/Cmd`, `Shift`).
    SelectTask {
        task_id: Uuid,
        modifiers: ClickModifiers,
    },
    JumpToTaskContext(Uuid),
    ToggleTaskComplete(Uuid),
    ToggleTaskFlag(Uuid),
    ContextMenuTask {
        task_id: Uuid,
        anchor: Point,
    },
    /// Clicked the task row's note icon button or expanded card's「收起」control (`OPT-08` / `OPT-24`).
    ToggleNoteExpanded(Uuid),
    /// Clicked the expanded note card's「编辑」control (`OPT-24`).
    EditTaskNote(Uuid),
    /// Clicked a validated `http://` / `https://` hyperlink capsule inside a task's note (`OPT-08`).
    OpenNoteUrl {
        task_id: Uuid,
        url: String,
    },
}

impl SearchStageAction {
    /// Projects this upgraded action into a legacy [`SearchUiAction`] when representable.
    pub fn into_legacy(self) -> Option<SearchUiAction> {
        match self {
            Self::SetScope(scope) => Some(SearchUiAction::SetScope(scope)),
            Self::ClearSearch => Some(SearchUiAction::ClearSearch),
            Self::JumpToProject(id) => Some(SearchUiAction::JumpToProject(id)),
            Self::JumpToTag(id) => Some(SearchUiAction::JumpToTag(id)),
            Self::SelectTask { task_id, .. } => Some(SearchUiAction::SelectTask(task_id)),
            Self::JumpToTaskContext(id) => Some(SearchUiAction::JumpToTaskContext(id)),
            Self::ToggleTaskComplete(id) => Some(SearchUiAction::ToggleTaskComplete(id)),
            Self::ToggleTaskFlag(id) => Some(SearchUiAction::ToggleTaskFlag(id)),
            Self::ContextMenuTask { task_id, anchor } => {
                Some(SearchUiAction::ContextMenuTask { task_id, anchor })
            }
            Self::ToggleNoteExpanded(_) | Self::EditTaskNote(_) | Self::OpenNoteUrl { .. } => None,
        }
    }

    fn from_legacy(action: SearchUiAction) -> Self {
        match action {
            SearchUiAction::SetScope(scope) => Self::SetScope(scope),
            SearchUiAction::ClearSearch => Self::ClearSearch,
            SearchUiAction::JumpToProject(id) => Self::JumpToProject(id),
            SearchUiAction::JumpToTag(id) => Self::JumpToTag(id),
            SearchUiAction::SelectTask(task_id) => Self::SelectTask {
                task_id,
                modifiers: ClickModifiers::plain(),
            },
            SearchUiAction::JumpToTaskContext(id) => Self::JumpToTaskContext(id),
            SearchUiAction::ToggleTaskComplete(id) => Self::ToggleTaskComplete(id),
            SearchUiAction::ToggleTaskFlag(id) => Self::ToggleTaskFlag(id),
            SearchUiAction::ContextMenuTask { task_id, anchor } => {
                Self::ContextMenuTask { task_id, anchor }
            }
        }
    }
}

/// Returns all matched task IDs in visual display order, suitable for passing as `visible_order`
/// into [`crate::multi_select::MultiSelectState`] (`Shift+Click` range selection and `Ctrl+A`)
/// (`OPT-23`).
pub fn visible_search_task_ids(model: &GlobalSearchViewModel) -> Vec<Uuid> {
    model
        .matched_tasks
        .iter()
        .map(|hit| hit.item.task.id)
        .collect()
}

/// Persistent scroll & viewport-culling telemetry retained across frames for
/// [`render_global_search_stage`].
#[derive(Debug, Clone, Default)]
pub struct SearchStageScrollState {
    pub viewport_rect: Rect,
    pub content_rect: Rect,
    pub last_scroll_y: f32,
    /// Virtual row range actually submitted to CPUI on the most recent render pass.
    pub last_rendered_range: Range<usize>,
    /// Total virtual rows (section headers + hit rows) on the most recent render pass.
    pub total_virtual_items: usize,
}

impl SearchStageScrollState {
    /// Resets cached scroll tracking (e.g. when the search query or scope changes).
    pub fn reset(&mut self) {
        self.last_scroll_y = 0.0;
        self.last_rendered_range = 0..0;
        self.total_virtual_items = 0;
    }
}

/// Safely extracts a single-line context snippet around the first case-insensitive match of
/// `query` within `text`, strictly slicing on Unicode `char` boundaries.
///
/// Guarantees:
/// - Never panics on multi-byte UTF-8 sequences (Chinese/CJK, 4-byte emoji, combining marks, or
///   characters whose lowercase expansion changes byte/char length such as Turkish `'İ'`).
/// - Returns `None` when `query` (after trimming) or `text` is empty, `max_chars == 0`, or no
///   match is present.
/// - Normalizes newlines and repeated whitespace into single spaces for clean single-line display.
/// - Bounds the returned snippet to at most `max_chars` Unicode scalar values (`chars().count()`),
///   adding `'…'` indicators on truncated sides whenever space permits.
pub fn extract_match_snippet(text: &str, query: &str, max_chars: usize) -> Option<String> {
    if max_chars == 0 {
        return None;
    }

    let normalized_query = collapse_whitespace(query);
    if normalized_query.is_empty() {
        return None;
    }

    let normalized_text = collapse_whitespace(text);
    if normalized_text.is_empty() {
        return None;
    }

    let chars: Vec<char> = normalized_text.chars().collect();
    let (match_start, match_end) = find_case_insensitive_char_range(&chars, &normalized_query)?;

    if chars.len() <= max_chars {
        return Some(normalized_text);
    }

    // For extremely small budgets (1..=2 chars), avoid spending the entire budget on ellipses.
    if max_chars <= 2 {
        let end = (match_start + max_chars).min(chars.len());
        return Some(chars[match_start..end].iter().collect());
    }

    let total = chars.len();
    let match_len = match_end.saturating_sub(match_start);

    // If the matched query itself fills or exceeds `max_chars`, anchor at `match_start`.
    if match_len >= max_chars {
        let has_prefix = match_start > 0;
        let prefix_cost = usize::from(has_prefix);
        let available_after_prefix = max_chars.saturating_sub(prefix_cost);
        let has_suffix = match_start + available_after_prefix < total;
        let suffix_cost = usize::from(has_suffix && available_after_prefix > 1);
        let take_len = max_chars.saturating_sub(prefix_cost + suffix_cost).max(1);
        let end = (match_start + take_len).min(total);

        let mut out = String::new();
        if has_prefix {
            out.push('…');
        }
        out.extend(&chars[match_start..end]);
        if has_suffix && end < total && out.chars().count() < max_chars {
            out.push('…');
        }
        return Some(out);
    }

    // Compute a centered window around `[match_start, match_end)` while accounting for ellipses.
    let mut win_start = match_start.saturating_sub((max_chars - match_len) / 2);
    let mut win_end = (win_start + max_chars).min(total);
    if win_end - win_start < max_chars {
        win_start = win_end.saturating_sub(max_chars);
    }

    // Iteratively tighten window bounds so `content + prefix_ellipsis + suffix_ellipsis <= max_chars`.
    loop {
        let has_prefix = win_start > 0;
        let has_suffix = win_end < total;
        let needed = (win_end - win_start) + usize::from(has_prefix) + usize::from(has_suffix);
        if needed <= max_chars {
            let mut out = String::new();
            if has_prefix {
                out.push('…');
            }
            out.extend(&chars[win_start..win_end]);
            if has_suffix {
                out.push('…');
            }
            return Some(out);
        }

        let excess = needed - max_chars;
        // Prefer trimming from the side further away from the matched span.
        let left_context = match_start.saturating_sub(win_start);
        let right_context = win_end.saturating_sub(match_end);

        if left_context == 0 && right_context == 0 {
            // Shrink match tail as last resort when ellipses collide with tight budget.
            win_end = win_end.saturating_sub(excess).max(win_start + 1);
        } else if right_context >= left_context {
            let trim = excess.min(right_context).max(1);
            win_end = win_end.saturating_sub(trim);
        } else {
            let trim = excess.min(left_context).max(1);
            win_start = (win_start + trim).min(match_start);
        }
    }
}

/// Splits `text` into `(before, Some(matched), after)` around the first case-insensitive match
/// of `query`, strictly using validated UTF-8 char byte offsets.
pub fn split_highlight_segments<'a>(
    text: &'a str,
    query: &str,
) -> (&'a str, Option<&'a str>, &'a str) {
    let normalized_query = collapse_whitespace(query);
    if normalized_query.is_empty() || text.is_empty() {
        return (text, None, "");
    }

    let mut chars = Vec::new();
    let mut char_byte_starts = Vec::new();
    for (byte_idx, ch) in text.char_indices() {
        chars.push(ch);
        char_byte_starts.push(byte_idx);
    }
    char_byte_starts.push(text.len());

    let Some((start_char, end_char)) = find_case_insensitive_char_range(&chars, &normalized_query)
    else {
        return (text, None, "");
    };

    let start_byte = char_byte_starts[start_char];
    let end_byte = char_byte_starts[end_char];
    (
        &text[..start_byte],
        Some(&text[start_byte..end_byte]),
        &text[end_byte..],
    )
}

fn collapse_whitespace(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut pending_space = false;
    for ch in input.chars() {
        if ch.is_whitespace() {
            if !out.is_empty() {
                pending_space = true;
            }
        } else {
            if pending_space {
                out.push(' ');
                pending_space = false;
            }
            out.push(ch);
        }
    }
    out
}

fn find_case_insensitive_char_range(chars: &[char], query: &str) -> Option<(usize, usize)> {
    let query_lower: Vec<char> = query.chars().flat_map(char::to_lowercase).collect();
    if query_lower.is_empty() {
        return None;
    }

    let mut lowered_with_origin: Vec<(char, usize)> = Vec::with_capacity(chars.len());
    for (idx, &ch) in chars.iter().enumerate() {
        for lc in ch.to_lowercase() {
            lowered_with_origin.push((lc, idx));
        }
    }

    if query_lower.len() > lowered_with_origin.len() {
        return None;
    }

    let last_start = lowered_with_origin.len() - query_lower.len();
    for pos in 0..=last_start {
        if lowered_with_origin[pos..pos + query_lower.len()]
            .iter()
            .zip(query_lower.iter())
            .all(|((hay_ch, _), needle_ch)| hay_ch == needle_ch)
        {
            let start_orig = lowered_with_origin[pos].1;
            let end_orig = lowered_with_origin[pos + query_lower.len() - 1].1 + 1;
            return Some((start_orig, end_orig));
        }
    }

    None
}

/// Virtualized slice geometry over a heterogeneous list of search rows.
#[derive(Debug, Clone, PartialEq)]
pub struct SearchVirtualWindow {
    pub start_idx: usize,
    pub end_idx: usize,
    pub top_spacer_h: f32,
    pub bottom_spacer_h: f32,
    pub total_height: f32,
}

/// Computes the visible virtual row range plus top/bottom spacer heights in `O(N)` prefix-sum +
/// `O(log N)` binary-search time, preventing CPUI from building thousands of off-screen rows.
pub fn compute_search_virtual_window(
    row_heights: &[f32],
    scroll_y: f32,
    viewport_h: f32,
    overscan: usize,
) -> SearchVirtualWindow {
    let total = row_heights.len();
    if total == 0 {
        return SearchVirtualWindow {
            start_idx: 0,
            end_idx: 0,
            top_spacer_h: 0.0,
            bottom_spacer_h: 0.0,
            total_height: 0.0,
        };
    }

    let mut tops = Vec::with_capacity(total + 1);
    tops.push(0.0_f32);
    let mut acc = 0.0_f32;
    for &h in row_heights {
        acc += h.max(1.0);
        tops.push(acc);
    }

    let total_height = acc;
    let viewport_h = viewport_h.max(1.0);
    let clamped_scroll = scroll_y.clamp(0.0, (total_height - viewport_h).max(0.0));
    let view_bottom = clamped_scroll + viewport_h;

    let first_vis = tops[1..]
        .partition_point(|&bottom| bottom <= clamped_scroll)
        .min(total - 1);
    let last_vis = tops[1..]
        .partition_point(|&bottom| bottom < view_bottom)
        .min(total - 1);

    let start_idx = first_vis.saturating_sub(overscan);
    let end_idx = (last_vis + 1 + overscan).min(total);
    let top_spacer_h = tops[start_idx];
    let bottom_spacer_h = (total_height - tops[end_idx]).max(0.0);

    SearchVirtualWindow {
        start_idx,
        end_idx,
        top_spacer_h,
        bottom_spacer_h,
        total_height,
    }
}

#[derive(Debug, Clone, Copy)]
enum SearchVirtualRow {
    ProjectsHeader { count: usize },
    Project(usize),
    TagsHeader { count: usize },
    Tag(usize),
    TasksHeader { count: usize },
    Task(usize),
}

fn build_virtual_rows(
    model: &GlobalSearchViewModel,
    primary_selected_task_id: Option<Uuid>,
    selected_task_ids: &HashSet<Uuid>,
    expanded_note_ids: Option<&HashSet<Uuid>>,
) -> (Vec<SearchVirtualRow>, Vec<f32>) {
    let capacity = model.total_hits() + 3;
    let mut rows = Vec::with_capacity(capacity);
    let mut heights = Vec::with_capacity(capacity);

    if !model.matched_projects.is_empty() {
        rows.push(SearchVirtualRow::ProjectsHeader {
            count: model.matched_projects.len(),
        });
        heights.push(SECTION_HEADER_SLOT_H);
        for (idx, hit) in model.matched_projects.iter().enumerate() {
            rows.push(SearchVirtualRow::Project(idx));
            let h = if hit.matched_note_snippet.is_some() {
                PROJECT_ROW_WITH_SNIPPET_SLOT_H
            } else {
                PROJECT_ROW_SLOT_H
            };
            heights.push(h);
        }
    }

    if !model.matched_tags.is_empty() {
        rows.push(SearchVirtualRow::TagsHeader {
            count: model.matched_tags.len(),
        });
        heights.push(SECTION_HEADER_SLOT_H);
        for idx in 0..model.matched_tags.len() {
            rows.push(SearchVirtualRow::Tag(idx));
            heights.push(TAG_ROW_SLOT_H);
        }
    }

    if !model.matched_tasks.is_empty() {
        rows.push(SearchVirtualRow::TasksHeader {
            count: model.matched_tasks.len(),
        });
        heights.push(SECTION_HEADER_SLOT_H);
        for (idx, hit) in model.matched_tasks.iter().enumerate() {
            rows.push(SearchVirtualRow::Task(idx));
            let task_id = hit.item.task.id;
            let selected =
                primary_selected_task_id == Some(task_id) || selected_task_ids.contains(&task_id);
            let has_snippet = hit.matched_note_snippet.is_some();
            let note_expanded = expanded_note_ids.is_some_and(|set| set.contains(&task_id));
            let mut h = match (selected, has_snippet) {
                (true, true) => TASK_SELECTED_WITH_SNIPPET_SLOT_H,
                (true, false) => TASK_SELECTED_SLOT_H,
                (false, true) => TASK_ROW_WITH_SNIPPET_SLOT_H,
                (false, false) => TASK_ROW_SLOT_H,
            };
            if note_expanded {
                h += TASK_EXPANDED_NOTE_EXTRA_H;
            }
            heights.push(h);
        }
    }

    (rows, heights)
}

/// Renders the OmniFocus 4-styled cross-view global search stage (`F-54`).
///
/// Resolves colors automatically from `ui.theme()` via Fovea's [`Palette`] so Light and Dark modes
/// match the rest of the application seamlessly. Returns the first interactive [`SearchUiAction`]
/// triggered on this frame, if any.
///
/// Preserved verbatim for backwards compatibility; callers integrating `OPT-23` multi-selection
/// (`ClickModifiers` + `&HashSet<Uuid>`) and `OPT-24` inline note expand/URL pills should prefer
/// [`render_global_search_stage_with_options`].
pub fn render_global_search_stage(
    ui: &mut Ui<'_>,
    model: &GlobalSearchViewModel,
    selected_task_id: Option<Uuid>,
    now_local: NaiveDateTime,
    scroll_state: &mut SearchStageScrollState,
) -> Option<SearchUiAction> {
    let theme = ui.theme();
    let palette = Palette::from_theme(&theme);
    render_global_search_stage_with_palette(
        ui,
        &palette,
        model,
        selected_task_id,
        now_local,
        scroll_state,
        None,
    )
}

#[allow(clippy::too_many_arguments)]
pub(crate) fn render_global_search_stage_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    model: &GlobalSearchViewModel,
    selected_task_id: Option<Uuid>,
    now_local: NaiveDateTime,
    scroll_state: &mut SearchStageScrollState,
    context_menu: Option<&ContextMenuState>,
) -> Option<SearchUiAction> {
    let empty_selected = HashSet::new();
    render_global_search_stage_with_palette_and_options(
        ui,
        palette,
        model,
        selected_task_id,
        &empty_selected,
        None,
        now_local,
        scroll_state,
        context_menu,
    )
    .and_then(SearchStageAction::into_legacy)
}

/// Upgraded global search stage renderer (`OPT-23` + `OPT-24`), deriving [`Palette`] from the
/// active CPUI theme:
/// - Highlights multi-selected task rows from `selected_task_ids` and emits [`ClickModifiers`] on
///   row click so search results support `Ctrl/Cmd+Click`, `Shift+Click`, and batch editing;
/// - Integrates [`crate::note_links`] note expand/collapse toggle buttons and inline multiline note
///   reading cards with clickable `🔗` URL hyperlink capsules.
#[allow(clippy::too_many_arguments)]
pub fn render_global_search_stage_with_options(
    ui: &mut Ui<'_>,
    model: &GlobalSearchViewModel,
    primary_selected_task_id: Option<Uuid>,
    selected_task_ids: &HashSet<Uuid>,
    expanded_notes: Option<&mut ExpandedNotesState>,
    now_local: NaiveDateTime,
    scroll_state: &mut SearchStageScrollState,
    context_menu: Option<&ContextMenuState>,
) -> Option<SearchStageAction> {
    let theme = ui.theme();
    let palette = Palette::from_theme(&theme);
    render_global_search_stage_with_palette_and_options(
        ui,
        &palette,
        model,
        primary_selected_task_id,
        selected_task_ids,
        expanded_notes,
        now_local,
        scroll_state,
        context_menu,
    )
}

/// Upgraded global search stage renderer reusing an already-resolved [`Palette`] (`OPT-23` +
/// `OPT-24`), folding [`DefaultTimes::FACTORY`].
#[allow(clippy::too_many_arguments)]
pub fn render_global_search_stage_with_palette_and_options(
    ui: &mut Ui<'_>,
    palette: &Palette,
    model: &GlobalSearchViewModel,
    primary_selected_task_id: Option<Uuid>,
    selected_task_ids: &HashSet<Uuid>,
    expanded_notes: Option<&mut ExpandedNotesState>,
    now_local: NaiveDateTime,
    scroll_state: &mut SearchStageScrollState,
    context_menu: Option<&ContextMenuState>,
) -> Option<SearchStageAction> {
    render_global_search_stage_with_palette_and_defaults(
        ui,
        palette,
        model,
        primary_selected_task_id,
        selected_task_ids,
        expanded_notes,
        now_local,
        scroll_state,
        context_menu,
        DefaultTimes::FACTORY,
    )
}

/// Upgraded global search stage renderer reusing an already-resolved [`Palette`] and folding the
/// user's active [`DefaultTimes`] in compact schedule chips.
#[allow(clippy::too_many_arguments)]
pub fn render_global_search_stage_with_palette_and_defaults(
    ui: &mut Ui<'_>,
    palette: &Palette,
    model: &GlobalSearchViewModel,
    primary_selected_task_id: Option<Uuid>,
    selected_task_ids: &HashSet<Uuid>,
    expanded_notes: Option<&mut ExpandedNotesState>,
    now_local: NaiveDateTime,
    scroll_state: &mut SearchStageScrollState,
    context_menu: Option<&ContextMenuState>,
    default_times: DefaultTimes,
) -> Option<SearchStageAction> {
    let mut action: Option<SearchStageAction> = None;
    let mut toggled_notes: Vec<Uuid> = Vec::new();
    let expanded_note_ids = expanded_notes
        .as_deref()
        .map(ExpandedNotesState::expanded_ids);
    let is_multi_select_active = selected_task_ids.len() > 1;

    ui.column().fill().bg(palette.stage_bg).children(|ui| {
        // 1. Top search header with title, total hit count, segmented scope toggle, and clear CTA
        if let Some(header_action) = render_search_header(ui, palette, model) {
            action = Some(SearchStageAction::from_legacy(header_action));
        }

        // Hairline header separator
        ui.container(Style::default().w_fill().h(1).bg(palette.row_divider));

        // 2. Empty state or viewport-culled categorized result stream
        if model.is_empty() {
            scroll_state.last_rendered_range = 0..0;
            scroll_state.total_virtual_items = 0;
            if let Some(empty_action) = render_empty_search_state(ui, palette, model)
                && action.is_none()
            {
                action = Some(SearchStageAction::from_legacy(empty_action));
            }
            return;
        }

        let (virtual_rows, row_heights) = build_virtual_rows(
            model,
            primary_selected_task_id,
            selected_task_ids,
            expanded_note_ids,
        );
        let (_, window_h) = ui.window_size();
        let prev_viewport = scroll_state.viewport_rect;
        let prev_content = scroll_state.content_rect;
        let viewport_h = if prev_viewport.h > 1.0 {
            prev_viewport.h
        } else if window_h > 1.0 {
            window_h
        } else {
            DEFAULT_FALLBACK_VIEWPORT_H
        };

        let pointer_in_viewport = ui
            .pointer()
            .is_some_and(|(px, py)| prev_viewport.h > 1.0 && prev_viewport.contains(px, py));
        let wheel_dy = if pointer_in_viewport {
            ui.input().scroll
        } else {
            0.0
        };

        let mut rendered_range = 0..0;
        let ((content_rect, list_action), viewport_resp) =
            ui.column().fill().children_with_response(|ui| {
                let ((content_rect, list_action), _scroll_resp) =
                    ui.scroll().fill().children_with_response(|ui| {
                        // Probe live scroll offset from CPUI layout pass before slicing rows.
                        let (_, anchor_resp) =
                            ui.column().w_fill().h(0).children_with_response(|_| {});
                        let anchor_rect = anchor_resp.rect();
                        let raw_scroll_y = if prev_viewport.h > 1.0 && anchor_rect.w > 0.0 {
                            (prev_viewport.y - anchor_rect.y).max(0.0)
                        } else if prev_viewport.h > 1.0 && prev_content.h > 1.0 {
                            (prev_viewport.y - prev_content.y).max(0.0)
                        } else {
                            scroll_state.last_scroll_y.max(0.0)
                        };
                        scroll_state.last_scroll_y = raw_scroll_y;

                        let effective_scroll_y = (raw_scroll_y + wheel_dy).max(0.0);
                        let window = compute_search_virtual_window(
                            &row_heights,
                            effective_scroll_y,
                            viewport_h,
                            SEARCH_LIST_OVERSCAN_ROWS,
                        );
                        rendered_range = window.start_idx..window.end_idx;

                        let mut inner_action: Option<SearchStageAction> = None;
                        let (_, content_resp) = ui
                            .column()
                            .w_fill()
                            .px(18)
                            .pt(8)
                            .pb(24)
                            .children_with_response(|ui| {
                                if window.top_spacer_h > 0.0 {
                                    ui.container(Style::default().w_fill().h(window.top_spacer_h));
                                }

                                for &row in &virtual_rows[window.start_idx..window.end_idx] {
                                    let row_act = match row {
                                        SearchVirtualRow::ProjectsHeader { count } => {
                                            render_section_header(
                                                ui,
                                                palette,
                                                IconName::Folders,
                                                BuiltInView::Projects.accent_color(palette.is_dark),
                                                "项目",
                                                count,
                                            );
                                            None
                                        }
                                        SearchVirtualRow::Project(proj_idx) => {
                                            let hit = &model.matched_projects[proj_idx];
                                            ui.key(("search-proj", hit.project_id), |ui| {
                                                render_project_hit_row(
                                                    ui,
                                                    palette,
                                                    hit,
                                                    &model.query,
                                                    now_local,
                                                    default_times,
                                                )
                                                .map(SearchStageAction::from_legacy)
                                            })
                                        }
                                        SearchVirtualRow::TagsHeader { count } => {
                                            render_section_header(
                                                ui,
                                                palette,
                                                IconName::Tag,
                                                BuiltInView::Tags.accent_color(palette.is_dark),
                                                "标签",
                                                count,
                                            );
                                            None
                                        }
                                        SearchVirtualRow::Tag(tag_idx) => {
                                            let hit = &model.matched_tags[tag_idx];
                                            ui.key(("search-tag", hit.tag_id), |ui| {
                                                render_tag_hit_row(ui, palette, hit)
                                                    .map(SearchStageAction::from_legacy)
                                            })
                                        }
                                        SearchVirtualRow::TasksHeader { count } => {
                                            render_section_header(
                                                ui,
                                                palette,
                                                IconName::Inbox,
                                                BuiltInView::Inbox.accent_color(palette.is_dark),
                                                "动作",
                                                count,
                                            );
                                            None
                                        }
                                        SearchVirtualRow::Task(task_idx) => {
                                            let hit = &model.matched_tasks[task_idx];
                                            let task_id = hit.item.task.id;
                                            let is_primary =
                                                primary_selected_task_id == Some(task_id);
                                            let is_selected =
                                                is_primary || selected_task_ids.contains(&task_id);
                                            let is_multi_selected =
                                                is_selected && is_multi_select_active;
                                            let is_note_expanded = expanded_note_ids
                                                .is_some_and(|set| set.contains(&task_id));
                                            let is_last_task =
                                                task_idx + 1 == model.matched_tasks.len();
                                            let next_selected = !is_last_task && {
                                                let next_id =
                                                    model.matched_tasks[task_idx + 1].item.task.id;
                                                primary_selected_task_id == Some(next_id)
                                                    || selected_task_ids.contains(&next_id)
                                            };
                                            ui.key(("search-task", task_id), |ui| {
                                                let (act, note_toggled) = render_task_hit_row(
                                                    ui,
                                                    palette,
                                                    hit,
                                                    &model.query,
                                                    is_selected,
                                                    is_multi_selected,
                                                    is_note_expanded,
                                                    now_local,
                                                    context_menu,
                                                    default_times,
                                                );
                                                if note_toggled {
                                                    toggled_notes.push(task_id);
                                                }
                                                if !is_selected && !next_selected && !is_last_task {
                                                    ui.row().w_fill().px(14).py(1).children(|ui| {
                                                        ui.container(
                                                            Style::default()
                                                                .w_fill()
                                                                .h(1)
                                                                .bg(palette.row_divider),
                                                        );
                                                    });
                                                } else if !is_last_task {
                                                    ui.container(Style::default().w_fill().h(3));
                                                }
                                                act
                                            })
                                        }
                                    };
                                    if inner_action.is_none() && row_act.is_some() {
                                        inner_action = row_act;
                                    }
                                }

                                if window.bottom_spacer_h > 0.0 {
                                    ui.container(
                                        Style::default().w_fill().h(window.bottom_spacer_h),
                                    );
                                }
                            });

                        (content_resp.rect(), inner_action)
                    });
                (content_rect, list_action)
            });

        scroll_state.viewport_rect = viewport_resp.rect();
        scroll_state.content_rect = content_rect;
        scroll_state.last_rendered_range = rendered_range;
        scroll_state.total_virtual_items = virtual_rows.len();

        if action.is_none() {
            action = list_action;
        }
    });

    if let Some(notes_state) = expanded_notes {
        for task_id in toggled_notes {
            notes_state.toggle(task_id);
        }
    }

    action
}

fn render_search_header(
    ui: &mut Ui<'_>,
    palette: &Palette,
    model: &GlobalSearchViewModel,
) -> Option<SearchUiAction> {
    let mut action: Option<SearchUiAction> = None;
    let total = model.total_hits();

    ui.column()
        .w_fill()
        .px(24)
        .pt(14)
        .pb(12)
        .gap(8)
        .children(|ui| {
            // Top row: "搜索 “<query>”" + right-hand scope segmented toggle + Clear button
            ui.row().w_fill().gap(12).items_center().children(|ui| {
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    ui.icon(IconName::Search)
                        .size(20)
                        .text_color(BuiltInView::Projects.accent_color(palette.is_dark));
                    let title = if model.query.trim().is_empty() {
                        "全局搜索".to_string()
                    } else {
                        format!("搜索 “{}”", model.query.trim())
                    };
                    ui.text(&title)
                        .text_size(20)
                        .font_bold()
                        .text_color(palette.text_primary)
                        .w_fill()
                        .truncate();
                });

                // Segmented capsule switcher: 仅当前视图 | 全部内容
                if let Some(scope_action) = render_scope_segmented_control(ui, palette, model.scope)
                {
                    action = Some(scope_action);
                }

                // Clear search button
                if ui
                    .button("清除搜索")
                    .outline()
                    .small()
                    .aria_label("清除搜索")
                    .clicked()
                    && action.is_none()
                {
                    action = Some(SearchUiAction::ClearSearch);
                }
            });

            // Subtitle: total hit count + section breakdown + scope hint
            ui.flow()
                .w_fill()
                .gap_x(10)
                .gap_y(4)
                .items_center()
                .children(|ui| {
                    let count_summary = format!("共 {total} 项命中");
                    ui.text(&count_summary)
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_secondary);

                    if total > 0 {
                        let mut parts = Vec::new();
                        if !model.matched_projects.is_empty() {
                            parts.push(format!("项目 {}", model.matched_projects.len()));
                        }
                        if !model.matched_tags.is_empty() {
                            parts.push(format!("标签 {}", model.matched_tags.len()));
                        }
                        if !model.matched_tasks.is_empty() {
                            parts.push(format!("动作 {}", model.matched_tasks.len()));
                        }
                        ui.text(parts.join(" · "))
                            .text_size(12)
                            .text_color(palette.text_muted);
                    }

                    let scope_hint = match (model.scope, model.current_view_label.as_deref()) {
                        (SearchScope::CurrentView, Some(view_name)) => {
                            format!("范围：{view_name}（{}）", model.scope.description())
                        }
                        (scope, _) => format!("范围：{}", scope.description()),
                    };
                    ui.text(&scope_hint)
                        .text_size(12)
                        .text_color(palette.text_muted);

                    if model.include_closed {
                        ui.text("· 含已完成/已放弃")
                            .text_size(12)
                            .text_color(palette.text_muted);
                    }
                });
        });

    action
}

fn render_scope_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: SearchScope,
) -> Option<SearchUiAction> {
    let mut action: Option<SearchUiAction> = None;

    ui.row()
        .p(2)
        .gap(2)
        .items_center()
        .bg(palette.inspector_pill_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            for scope in [SearchScope::CurrentView, SearchScope::Everywhere] {
                let active = current == scope;
                let label = scope.label();
                let width = match scope {
                    SearchScope::CurrentView => 78.0,
                    SearchScope::Everywhere => 68.0,
                };
                const HEIGHT: f32 = 24.0;
                let aria = format!("搜索范围：{label}");
                let resp = focusable_button_canvas(ui, width, HEIGHT, &[Key::Space, Key::Enter])
                    .aria_role(Role::Button)
                    .aria_label(&aria)
                    .aria_value(if active { "已选中" } else { "未选中" })
                    .rounded(6)
                    .paint(|p| {
                        let hovered = p.response().hovered();
                        let pressed = p.response().pressed();
                        if active {
                            p.rounded(
                                Rect::new(0.0, 0.0, width, HEIGHT),
                                6.0,
                                palette.toolbar_active_bg,
                            );
                        } else if pressed {
                            p.rounded(
                                Rect::new(0.0, 0.0, width, HEIGHT),
                                6.0,
                                palette.inspector_seg_pressed_bg,
                            );
                        } else if hovered {
                            p.rounded(
                                Rect::new(0.0, 0.0, width, HEIGHT),
                                6.0,
                                palette.inspector_seg_hover_bg,
                            );
                        }

                        let font = if active {
                            Font::ui(11.5).weight(FontWeight::SEMIBOLD)
                        } else {
                            Font::ui(11.5)
                        };
                        let fg = if active {
                            palette.toolbar_active_fg
                        } else {
                            palette.text_secondary
                        };
                        let text_w = p.measure(font, label);
                        let tx = ((width - text_w) / 2.0).max(3.0);
                        p.text(font, (tx, 5.0), label, fg);
                    });
                if resp.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                ui.tooltip(&resp, scope.description());
                if canvas_activated(ui, &resp, false) && !active && action.is_none() {
                    action = Some(SearchUiAction::SetScope(scope));
                }
            }
        });

    action
}

fn render_empty_search_state(
    ui: &mut Ui<'_>,
    palette: &Palette,
    model: &GlobalSearchViewModel,
) -> Option<SearchUiAction> {
    let mut action: Option<SearchUiAction> = None;
    let headline = if model.query.trim().is_empty() {
        "输入关键词开始全局搜索".to_string()
    } else {
        format!("未找到与 “{}” 匹配的内容", model.query.trim())
    };
    let description = match model.scope {
        SearchScope::CurrentView => match model.current_view_label.as_deref() {
            Some(view_name) => format!(
                "当前视图「{view_name}」中没有匹配的项目、标签或动作。你可以一键切换到「全部内容」扩大搜索范围。"
            ),
            None => {
                "当前视图中没有匹配的项目、标签或动作。你可以一键切换到「全部内容」扩大搜索范围。"
                    .to_string()
            }
        },
        SearchScope::Everywhere => {
            "所有项目、标签与动作中均无匹配记录。可尝试缩短关键词、核对拼写，或切换包含已完成/已放弃项。"
                .to_string()
        }
    };

    ui.column()
        .fill()
        .px(28)
        .py(36)
        .items_center()
        .justify_start()
        .children(|ui| {
            ui.column()
                .w_fill()
                .max_w(480)
                .px(24)
                .py(24)
                .gap(12)
                .items_center()
                .bg(palette.outline_bg)
                .border(1, palette.outline_divider)
                .rounded(12)
                .children(|ui| {
                    ui.icon(IconName::Search)
                        .size(28)
                        .text_color(palette.text_muted);

                    ui.text(&headline)
                        .text_size(15)
                        .font_semibold()
                        .text_color(palette.text_primary);

                    ui.text(&description)
                        .text_size(12)
                        .text_color(palette.text_secondary);

                    ui.flow().gap(8).items_center().children(|ui| {
                        if model.scope == SearchScope::CurrentView
                            && ui
                                .button("切换到「全部内容」搜索")
                                .primary()
                                .small()
                                .aria_label("切换到全部内容搜索")
                                .clicked()
                        {
                            action = Some(SearchUiAction::SetScope(SearchScope::Everywhere));
                        }

                        if ui
                            .button("清除搜索")
                            .outline()
                            .small()
                            .aria_label("空白提示清除搜索")
                            .clicked()
                            && action.is_none()
                        {
                            action = Some(SearchUiAction::ClearSearch);
                        }
                    });
                });
        });

    action
}

fn render_section_header(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    accent: Color,
    title: &str,
    count: usize,
) {
    ui.row()
        .w_fill()
        .px(8)
        .pt(10)
        .pb(4)
        .gap(6)
        .items_center()
        .children(|ui| {
            ui.icon(icon).size(14).text_color(accent);
            ui.text(title)
                .text_size(12)
                .font_semibold()
                .text_color(palette.text_secondary);
            ui.row()
                .px(6)
                .py(1)
                .bg(palette.outline_badge_bg)
                .rounded(999)
                .children(|ui| {
                    ui.text(count.to_string())
                        .text_size(10)
                        .font_semibold()
                        .text_color(palette.text_secondary);
                });
        });
}

fn render_project_hit_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    hit: &SearchProjectHit,
    query: &str,
    now_local: NaiveDateTime,
    default_times: DefaultTimes,
) -> Option<SearchUiAction> {
    let project_accent = BuiltInView::Projects.accent_color(palette.is_dark);
    let status_color = palette.project_status_color(hit.status);
    let folder_path = hit.folder_path_label();
    let remaining_text = format!("剩余 {} 项", hit.remaining_task_count);

    let (jump_btn_clicked, row_resp) = ui
        .column()
        .w_fill()
        .px(12)
        .py(8)
        .gap(4)
        .bg(palette.outline_bg)
        .border(1, palette.outline_divider)
        .rounded(8)
        .hover(|s| s.bg(palette.row_hover))
        .children_with_response(|ui| {
            let mut jump_clicked = false;
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                ui.icon(IconName::Folders)
                    .size(16)
                    .text_color(project_accent);

                ui.text(&hit.title)
                    .text_size(13)
                    .font_semibold()
                    .text_color(palette.text_primary)
                    .w_fill()
                    .truncate();

                if hit.flagged {
                    let _ = mini_solid_flag_indicator(ui, palette);
                }

                // Status badge
                render_micro_badge(
                    ui,
                    project_status_label(hit.status),
                    status_color,
                    status_color.alpha(0.12),
                    status_color.alpha(0.32),
                );

                // Project type badge when sequential or single actions
                if hit.project_type != ProjectType::Parallel {
                    render_micro_badge(
                        ui,
                        project_type_short_label(hit.project_type),
                        palette.text_secondary,
                        palette.outline_badge_bg,
                        palette.outline_divider,
                    );
                }

                if render_jump_pill_button(
                    ui,
                    palette,
                    &format!("跳转到项目：{}", hit.title),
                    project_accent,
                ) {
                    jump_clicked = true;
                }
            });

            // Folder breadcrumb + remaining count + due date
            ui.flow()
                .w_fill()
                .pl(24)
                .gap_x(10)
                .gap_y(2)
                .items_center()
                .children(|ui| {
                    let _ = meta_inline_item(
                        ui,
                        IconName::Folder,
                        &folder_path,
                        palette.text_muted,
                        false,
                    );
                    ui.text(&remaining_text)
                        .text_size(11)
                        .text_color(palette.text_secondary);
                    if let Some(due) = &hit.due_at {
                        let formatted = format!(
                            "截止 {}",
                            format_compact_schedule_for_kind(
                                due,
                                ScheduleKind::Due,
                                default_times,
                                now_local.year()
                            )
                        );
                        let _ = meta_inline_item(
                            ui,
                            IconName::Calendar,
                            &formatted,
                            palette.text_muted,
                            false,
                        );
                    }
                });

            if let Some(snippet) = hit.matched_note_snippet.as_deref() {
                render_highlighted_snippet_row(ui, palette, snippet, query, false);
            }

            jump_clicked
        });

    if row_resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.container(Style::default().w_fill().h(4));
    if jump_btn_clicked || row_resp.clicked() {
        Some(SearchUiAction::JumpToProject(hit.project_id))
    } else {
        None
    }
}

fn render_tag_hit_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    hit: &SearchTagHit,
) -> Option<SearchUiAction> {
    let tag_accent = BuiltInView::Tags.accent_color(palette.is_dark);
    let hierarchy = hit.hierarchy_label();
    let count_text = format!("{} 项可执行", hit.available_task_count);

    let (jump_btn_clicked, row_resp) = ui
        .row()
        .w_fill()
        .px(12)
        .py(7)
        .gap(8)
        .items_center()
        .bg(palette.outline_bg)
        .border(1, palette.outline_divider)
        .rounded(8)
        .hover(|s| s.bg(palette.row_hover))
        .children_with_response(|ui| {
            // Purple capsule pill with Tag icon + tag name
            ui.row()
                .px(8)
                .py(3)
                .gap(5)
                .items_center()
                .bg(tag_accent.alpha(if palette.is_dark { 0.22 } else { 0.11 }))
                .border(1, tag_accent.alpha(0.35))
                .rounded(999)
                .children(|ui| {
                    ui.icon(IconName::Tag).size(12).text_color(tag_accent);
                    ui.text(&hit.name)
                        .text_size(12)
                        .font_semibold()
                        .text_color(tag_accent);
                });

            // Full hierarchy path when nested
            if hit.hierarchy_path.len() > 1 {
                ui.text(&hierarchy)
                    .text_size(11)
                    .text_color(palette.text_muted)
                    .w_fill()
                    .truncate();
            } else {
                ui.container(Style::default().w_fill());
            }

            if hit.status == TagStatus::OnHold {
                render_micro_badge(
                    ui,
                    tag_status_label(hit.status),
                    palette.status_on_hold,
                    palette.status_on_hold.alpha(0.14),
                    palette.status_on_hold.alpha(0.35),
                );
            }

            ui.text(&count_text)
                .text_size(11)
                .text_color(palette.text_secondary);

            render_jump_pill_button(
                ui,
                palette,
                &format!("跳转到标签：{}", hit.name),
                tag_accent,
            )
        });

    if row_resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.container(Style::default().w_fill().h(4));
    if jump_btn_clicked || row_resp.clicked() {
        Some(SearchUiAction::JumpToTag(hit.tag_id))
    } else {
        None
    }
}

#[allow(clippy::too_many_arguments)]
fn render_task_hit_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    hit: &SearchTaskHit,
    query: &str,
    selected: bool,
    is_multi_selected: bool,
    is_note_expanded: bool,
    now_local: NaiveDateTime,
    context_menu: Option<&ContextMenuState>,
    default_times: DefaultTimes,
) -> (Option<SearchStageAction>, bool) {
    let item = &hit.item;
    let task = &item.task;
    let status = task.lifecycle_status();
    let is_closed = status != TaskLifecycleStatus::Active;
    let has_note = task.note.as_deref().is_some_and(|n| !n.trim().is_empty());
    let mut action: Option<SearchStageAction> = None;
    let mut note_toggled = false;
    let mut child_interacted = false;

    let bg = if selected {
        palette.selected_card_bg
    } else {
        palette.stage_bg
    };
    let multi_select_border =
        palette
            .toolbar_active_fg
            .alpha(if palette.is_dark { 0.45 } else { 0.32 });

    let (bubble_clicked, card_resp) = ui
        .column()
        .w_fill()
        .px(14)
        .py(if selected { 10 } else { 8 })
        .gap(5)
        .bg(bg)
        .rounded(8)
        .when(is_multi_selected, |s| s.border(1, multi_select_border))
        .when(!selected, |s| s.hover(|h| h.bg(palette.row_hover)))
        .children_with_response(|ui| {
            let mut bubble = false;

            // Row 1: completion circle + title + availability/next/urgency badges + note icon + context jump + flag
            ui.row().w_fill().gap(8).items_center().children(|ui| {
                let circle_spec = StatusCircleSpec::from_task_item(item, hit.urgency);
                if completion_circle_button_with_spec(
                    ui,
                    task.id,
                    &task.title,
                    circle_spec,
                    palette,
                )
                .0
                {
                    action = Some(SearchStageAction::ToggleTaskComplete(task.id));
                    child_interacted = true;
                }

                let title_color = if selected {
                    if is_closed {
                        palette.selected_placeholder_fg
                    } else {
                        palette.selected_card_fg
                    }
                } else if is_closed {
                    palette.text_muted
                } else {
                    palette.text_primary
                };
                ui.text(&task.title)
                    .text_size(14)
                    .when(selected, |t| t.font_bold())
                    .text_color(title_color)
                    .w_fill()
                    .truncate();

                // Next action / availability badge
                if hit.is_next && hit.availability == TaskAvailability::Available {
                    let next_color = BuiltInView::Inbox.accent_color(palette.is_dark);
                    render_micro_badge(
                        ui,
                        "下一步",
                        next_color,
                        next_color.alpha(0.14),
                        next_color.alpha(0.36),
                    );
                } else if hit.availability == TaskAvailability::Blocked {
                    render_micro_badge(
                        ui,
                        "被阻塞",
                        palette.text_muted,
                        palette.outline_badge_bg,
                        palette.outline_divider,
                    );
                } else if is_closed {
                    let chip = match status {
                        TaskLifecycleStatus::Completed => "已完成",
                        TaskLifecycleStatus::Dropped => "已放弃",
                        TaskLifecycleStatus::Active => "",
                    };
                    render_micro_badge(
                        ui,
                        chip,
                        palette.text_muted,
                        palette.outline_badge_bg,
                        palette.outline_divider,
                    );
                }

                // Urgency badge (Overdue / DueSoon)
                if !is_closed && let Some(due) = &item.effective.effective_due_at {
                    let compact = format_compact_schedule_for_kind(
                        due,
                        ScheduleKind::Due,
                        default_times,
                        now_local.year(),
                    );
                    match hit.urgency {
                        TaskUrgency::Overdue => {
                            let label = format!("已逾期 {compact}");
                            render_micro_badge(
                                ui,
                                &label,
                                palette.overdue,
                                palette.overdue.alpha(0.12),
                                palette.overdue.alpha(0.42),
                            );
                        }
                        TaskUrgency::DueSoon => {
                            bubble |=
                                due_soon_schedule_chip(ui, palette, &compact, selected, false);
                        }
                        TaskUrgency::None => {}
                    }
                }

                if !task.flagged && item.effective.inherited_flagged {
                    bubble |= inherited_flag_chip(
                        ui,
                        palette,
                        selected,
                        item.effective.flag_inheritance_source,
                    );
                }

                // Inline note expand/collapse icon button (`OPT-08` / `OPT-24`)
                if has_note {
                    let (toggled, _) = note_expand_toggle_button(
                        ui,
                        palette,
                        task.id,
                        true,
                        is_note_expanded,
                        selected,
                        false,
                    );
                    if toggled {
                        note_toggled = true;
                        child_interacted = true;
                        if action.is_none() {
                            action = Some(SearchStageAction::ToggleNoteExpanded(task.id));
                        }
                    }
                }

                // Quick icon button: "在所属项目中打开" (or "在收件箱中打开")
                let jump_tooltip = if hit.project_path.is_some() {
                    "在所属项目中打开"
                } else {
                    "在收件箱中打开"
                };
                let jump_aria = format!("在所属项目中打开：{}", task.title);
                if outline_icon_button(
                    ui,
                    palette,
                    IconName::ArrowUpRight,
                    &jump_aria,
                    jump_tooltip,
                    false,
                    false,
                    false,
                ) && action.is_none()
                {
                    action = Some(SearchStageAction::JumpToTaskContext(task.id));
                    child_interacted = true;
                }

                if flag_button(ui, palette, task, &item.effective) && action.is_none() {
                    action = Some(SearchStageAction::ToggleTaskFlag(task.id));
                    child_interacted = true;
                }
            });

            // Row 2: owning project path + tag list + normal due/defer schedule
            let meta_color = if selected {
                palette.selected_meta_fg
            } else {
                palette.text_secondary
            };
            let muted_color = if selected {
                palette.selected_placeholder_fg
            } else {
                palette.text_muted
            };

            ui.flow()
                .w_fill()
                .pl(30)
                .gap_x(10)
                .gap_y(3)
                .items_center()
                .children(|ui| {
                    if let Some(path) = hit.project_path.as_deref() {
                        bubble |= meta_inline_item(ui, IconName::Folders, path, meta_color, false);
                    } else {
                        bubble |=
                            meta_inline_item(ui, IconName::Inbox, "收件箱", muted_color, false);
                    }

                    if !hit.tag_names.is_empty() {
                        let joined = hit.tag_names.join("、");
                        bubble |= meta_inline_item(
                            ui,
                            IconName::Tag,
                            &joined,
                            BuiltInView::Tags.accent_color(palette.is_dark),
                            false,
                        );
                    }

                    let ref_year = now_local.year();
                    if hit.urgency == TaskUrgency::None
                        && let Some(due) = &item.effective.effective_due_at
                    {
                        let formatted = format!(
                            "截止 {}",
                            format_compact_schedule_for_kind(
                                due,
                                ScheduleKind::Due,
                                default_times,
                                ref_year
                            )
                        );
                        bubble |= meta_inline_item(
                            ui,
                            IconName::Calendar,
                            &formatted,
                            muted_color,
                            false,
                        );
                    }
                    if let Some(defer) = &item.effective.effective_defer_at {
                        let formatted = format!(
                            "推迟 {}",
                            format_compact_schedule_for_kind(
                                defer,
                                ScheduleKind::Defer,
                                default_times,
                                ref_year
                            )
                        );
                        bubble |=
                            meta_inline_item(ui, IconName::Clock, &formatted, muted_color, false);
                    }
                });

            // Row 3: full inline expanded note reading card OR highlighted match snippet + URL pills
            if is_note_expanded
                && let Some(full_note) = task.note.as_deref().filter(|n| !n.trim().is_empty())
            {
                let card = render_inline_expanded_note_card_with_palette(
                    ui, palette, task.id, full_note, selected, 30.0, false,
                );
                if card.card_response.clicked()
                    || card.control_responses.iter().any(Response::clicked)
                {
                    child_interacted = true;
                }
                if let Some(card_act) = card.action {
                    child_interacted = true;
                    match card_act {
                        ExpandedNoteCardAction::OpenUrl(url) => {
                            if action.is_none() {
                                action = Some(SearchStageAction::OpenNoteUrl {
                                    task_id: task.id,
                                    url,
                                });
                            }
                        }
                        ExpandedNoteCardAction::Collapse(_) => {
                            note_toggled = true;
                            if action.is_none() {
                                action = Some(SearchStageAction::ToggleNoteExpanded(task.id));
                            }
                        }
                        ExpandedNoteCardAction::EditNote(_) => {
                            if action.is_none() {
                                action = Some(SearchStageAction::EditTaskNote(task.id));
                            }
                        }
                    }
                }
            } else {
                if let Some(snippet) = hit.matched_note_snippet.as_deref() {
                    render_highlighted_snippet_row(ui, palette, snippet, query, selected);
                }
                if selected {
                    let note_urls = extract_note_urls_from_opt(task.note.as_deref());
                    if !note_urls.is_empty() {
                        ui.row().w_fill().pl(30).children(|ui| {
                            let pills = render_note_link_pills_with_palette(
                                ui,
                                palette,
                                ("search_selected_links", task.id),
                                &note_urls,
                                true,
                                false,
                            );
                            if let Some(url) = pills.clicked_url {
                                child_interacted = true;
                                if action.is_none() {
                                    action = Some(SearchStageAction::OpenNoteUrl {
                                        task_id: task.id,
                                        url,
                                    });
                                }
                            }
                        });
                    }
                }
            }

            bubble
        });

    if card_resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    if let Some(cm) = context_menu
        && let Some(anchor) = context_menu_trigger_point(ui, &card_resp, cm, false)
    {
        action = Some(SearchStageAction::ContextMenuTask {
            task_id: task.id,
            anchor,
        });
    } else if action.is_none() && !child_interacted && (card_resp.clicked() || bubble_clicked) {
        let modifiers = ClickModifiers {
            ctrl_or_cmd: ui.input().command,
            shift: ui.input().shift,
        };
        action = Some(SearchStageAction::SelectTask {
            task_id: task.id,
            modifiers,
        });
    }
    (action, note_toggled)
}

fn render_highlighted_snippet_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    snippet: &str,
    query: &str,
    selected: bool,
) {
    let base_color = if selected {
        palette.selected_meta_fg
    } else {
        palette.text_muted
    };
    let highlight_fg = palette.toolbar_active_fg;
    let highlight_bg = if selected {
        palette.toolbar_active_fg.alpha(0.18)
    } else {
        palette.toolbar_active_bg
    };

    let (before, matched, after) = split_highlight_segments(snippet, query);

    ui.row()
        .w_fill()
        .pl(30)
        .gap(4)
        .items_center()
        .children(|ui| {
            ui.icon(IconName::FileText).size(12).text_color(base_color);
            if let Some(hit_text) = matched {
                if !before.is_empty() {
                    ui.text(before).text_size(11.5).text_color(base_color);
                }
                ui.row().px(3).bg(highlight_bg).rounded(3).children(|ui| {
                    ui.text(hit_text)
                        .text_size(11.5)
                        .font_semibold()
                        .text_color(highlight_fg);
                });
                if !after.is_empty() {
                    ui.text(after)
                        .text_size(11.5)
                        .text_color(base_color)
                        .truncate();
                }
            } else {
                ui.text(snippet)
                    .text_size(11.5)
                    .text_color(base_color)
                    .truncate();
            }
        });
}

fn render_micro_badge(ui: &mut Ui<'_>, text: &str, fg: Color, bg: Color, border: Color) {
    ui.row()
        .px(6)
        .py(1)
        .bg(bg)
        .border(1, border)
        .rounded(999)
        .children(|ui| {
            ui.text(text).text_size(10.5).font_medium().text_color(fg);
        });
}

fn render_jump_pill_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    aria_label: &str,
    accent: Color,
) -> bool {
    const W: f32 = 52.0;
    const H: f32 = 22.0;
    let resp = focusable_button_canvas(ui, W, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .rounded(5)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let bg = if pressed {
                accent.alpha(0.22)
            } else if hovered {
                accent.alpha(0.14)
            } else {
                palette.outline_badge_bg.alpha(0.75)
            };
            p.rounded(Rect::new(0.0, 0.0, W, H), 5.0, bg);
            let font = Font::ui(11.0).weight(FontWeight::MEDIUM);
            let fg = if hovered || pressed {
                accent
            } else {
                palette.text_secondary
            };
            p.text(font, (8.0, 4.0), "跳转", fg);
            p.icon(IconName::ChevronRight, Rect::new(34.0, 5.0, 12.0, 12.0), fg);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Locale, Offscreen, Theme, Ui};
    use fovea_core::{
        EffectiveTaskAttributes, OrderMode, ProjectStatus, ProjectType, Tag, TagStatus, Task,
        TaskAvailability, TaskItemView, TaskUrgency, UtcTimestamp, normalize_due_at,
    };
    use uuid::Uuid;

    use super::{
        GlobalSearchViewModel, SearchProjectHit, SearchScope, SearchStageScrollState, SearchTagHit,
        SearchTaskHit, SearchUiAction, compute_search_virtual_window, extract_match_snippet,
        render_global_search_stage, split_highlight_segments,
    };

    fn sample_now() -> chrono::NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 4)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap()
    }

    #[allow(clippy::too_many_arguments)]
    fn make_task_hit(
        title: &str,
        note: Option<&str>,
        project_path: Option<&str>,
        tags: &[&str],
        due: Option<&str>,
        urgency: TaskUrgency,
        availability: TaskAvailability,
        is_next: bool,
        query: &str,
    ) -> SearchTaskHit {
        let now_utc = UtcTimestamp::parse("2026-12-04T02:00:00.000Z").unwrap();
        let due_dt = due.map(|raw| normalize_due_at(raw).unwrap());
        let task = Task {
            id: Uuid::new_v4(),
            title: title.to_string(),
            note: note.map(str::to_string),
            project_id: project_path.map(|_| Uuid::new_v4()),
            parent_task_id: None,
            order_mode: OrderMode::Parallel,
            sort_key: "a0".to_string(),
            defer_at: None,
            planned_at: None,
            due_at: due_dt.clone(),
            flagged: false,
            estimated_minutes: Some(30),
            repeat_rule: None,
            notification_offsets_json: None,
            completed_at: (availability == TaskAvailability::Completed).then(|| now_utc.clone()),
            dropped_at: (availability == TaskAvailability::Dropped).then(|| now_utc.clone()),
            created_at: now_utc.clone(),
            modified_at: now_utc.clone(),
            deleted_at: None,
        };
        let tag_models: Vec<Tag> = tags
            .iter()
            .enumerate()
            .map(|(i, name)| Tag {
                id: Uuid::new_v4(),
                title: (*name).to_string(),
                sort_key: format!("a{i}"),
                parent_tag_id: None,
                status: TagStatus::Active,
                children_mutually_exclusive: false,
                created_at: now_utc.clone(),
                modified_at: now_utc.clone(),
                deleted_at: None,
            })
            .collect();
        let item = TaskItemView {
            task,
            project_title: project_path.map(str::to_string),
            project_type: project_path.map(|_| ProjectType::Parallel),
            project_status: project_path.map(|_| ProjectStatus::Active),
            has_closed_ancestor: false,
            tags: tag_models,
            effective: EffectiveTaskAttributes {
                effective_due_at: due_dt,
                ..Default::default()
            },
            due_soon_days: 2,
            availability,
            block_reason: None,
            is_next_action: is_next,
            subtask_count: 0,
            completed_subtask_count: 0,
            depth: 0,
        };
        SearchTaskHit::from_task_view(
            item,
            project_path.map(str::to_string),
            availability,
            is_next,
            urgency,
            query,
            40,
        )
    }

    struct SearchHarness {
        model: GlobalSearchViewModel,
        selected_task_id: Option<Uuid>,
        scroll_state: SearchStageScrollState,
        actions: Vec<SearchUiAction>,
    }

    impl App for SearchHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(act) = render_global_search_stage(
                ui,
                &self.model,
                self.selected_task_id,
                sample_now(),
                &mut self.scroll_state,
            ) {
                match act {
                    SearchUiAction::SetScope(scope) => self.model.scope = scope,
                    SearchUiAction::SelectTask(id) => self.selected_task_id = Some(id),
                    _ => {}
                }
                self.actions.push(act);
            }
        }
    }

    fn headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
        ctx.set_locale(Locale::zh_cn());
        ctx
    }

    fn has_text(ctx: &Context, text: &str) -> bool {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .any(|(_, node)| node.value() == Some(text))
    }

    fn find_button_bounds(ctx: &Context, label: &str) -> Option<AccessRect> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Button && node.label() == Some(label))
            .and_then(|(_, node)| node.bounds())
    }

    fn click_bounds<A: App>(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut A,
        bounds: AccessRect,
    ) {
        let center = (
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(target, app).drawn);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(target, app).drawn);
    }

    #[test]
    fn extract_match_snippet_handles_cjk_emoji_case_folding_and_tight_budgets_without_panic() {
        // Multi-byte Chinese + 4-byte emoji + newlines
        let note = "前置背景说明：请在下周评审前\n整理🚀火箭发射清单与中文需求文档，\n确保每个子项均有负责人。";
        let snippet = extract_match_snippet(note, "🚀火箭", 18)
            .expect("should match multi-byte emoji + CJK substring");
        assert!(snippet.contains("🚀火箭"), "snippet was: {snippet}");
        assert!(
            snippet.chars().count() <= 18,
            "snippet exceeded max_chars: {} ({snippet})",
            snippet.chars().count()
        );
        assert!(snippet.starts_with('…') || snippet.ends_with('…'));

        // Case-insensitive match preserving original casing
        let mixed = "Prepare OmniFocus Q4 Release Notes";
        assert_eq!(
            extract_match_snippet(mixed, "omnifocus q4", 60),
            Some("Prepare OmniFocus Q4 Release Notes".to_string())
        );

        // Turkish dotted capital 'İ' expands to 2 chars when lowercased — must never panic!
        let turkish = "İstanbul planlama belgesi ve 中文测试";
        let t_snip =
            extract_match_snippet(turkish, "中文", 12).expect("match after expanding char");
        assert!(t_snip.contains("中文"));
        assert!(t_snip.chars().count() <= 12);
        let i_snip =
            extract_match_snippet(turkish, "İstan", 10).expect("match starting at expanding char");
        assert!(i_snip.contains("İstan"));
        assert!(i_snip.chars().count() <= 10);

        // Extreme tiny max_chars budgets (0, 1, 2, 3) with 4-byte emoji
        assert_eq!(extract_match_snippet("🔥🎉中文", "🎉", 0), None);
        assert_eq!(
            extract_match_snippet("🔥🎉中文", "🎉", 1),
            Some("🎉".into())
        );
        assert_eq!(
            extract_match_snippet("🔥🎉中文", "🎉中", 2),
            Some("🎉中".into())
        );
        let three = extract_match_snippet("前文🔥🎉中文后文", "🎉", 3).unwrap();
        assert!(three.contains('🎉'));
        assert!(three.chars().count() <= 3);

        // Empty query / miss returns None
        assert_eq!(extract_match_snippet("中文备注", "", 20), None);
        assert_eq!(extract_match_snippet("中文备注", "   ", 20), None);
        assert_eq!(extract_match_snippet("中文备注", "不存在", 20), None);

        // Highlight splitter preserves valid UTF-8 slices on multi-byte text
        let (before, matched, after) = split_highlight_segments("…整理🚀火箭发射…", "🚀火箭");
        assert_eq!(before, "…整理");
        assert_eq!(matched, Some("🚀火箭"));
        assert_eq!(after, "发射…");
    }

    #[test]
    fn compute_search_virtual_window_culls_large_result_sets_accurately() {
        let heights = vec![60.0; 2_500];
        let top_win = compute_search_virtual_window(&heights, 0.0, 600.0, 4);
        assert_eq!(top_win.start_idx, 0);
        assert!(top_win.end_idx <= 16, "got end_idx={}", top_win.end_idx);
        assert_eq!(top_win.top_spacer_h, 0.0);
        assert!(top_win.bottom_spacer_h > 100_000.0);

        // Scroll mid-way down (y = 60_000 => rows 1000..=1009 visible, +4 overscan => 996..1014)
        let mid_win = compute_search_virtual_window(&heights, 60_000.0, 600.0, 4);
        assert_eq!(mid_win.start_idx, 996);
        assert_eq!(mid_win.end_idx, 1014);
        assert!((mid_win.top_spacer_h - 996.0 * 60.0).abs() < 0.01);
        assert!((mid_win.bottom_spacer_h - (2500.0 - 1014.0) * 60.0).abs() < 0.01);
    }

    #[test]
    fn offscreen_scope_switching_and_empty_state_expand_scope_action() {
        let mut harness = SearchHarness {
            model: GlobalSearchViewModel {
                query: "季度复盘".to_string(),
                scope: SearchScope::CurrentView,
                current_view_label: Some("收件箱".to_string()),
                include_closed: false,
                matched_projects: Vec::new(),
                matched_tags: Vec::new(),
                matched_tasks: Vec::new(),
            },
            selected_task_id: None,
            scroll_state: SearchStageScrollState::default(),
            actions: Vec::new(),
        };

        let mut target = Offscreen::new(900.0, 620.0, 1.0).unwrap();
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Empty state in CurrentView offers a one-click CTA to expand to Everywhere
        let expand_bounds = find_button_bounds(&ctx, "切换到全部内容搜索")
            .expect("empty state should expose expand-to-everywhere button");
        click_bounds(&mut ctx, &mut target, &mut harness, expand_bounds);
        assert_eq!(harness.model.scope, SearchScope::Everywhere);
        assert_eq!(
            harness.actions.last(),
            Some(&SearchUiAction::SetScope(SearchScope::Everywhere))
        );

        // Switch back to CurrentView via header segmented pill
        let cur_bounds = find_button_bounds(&ctx, "搜索范围：仅当前视图")
            .expect("header segmented pill for CurrentView should exist");
        click_bounds(&mut ctx, &mut target, &mut harness, cur_bounds);
        assert_eq!(harness.model.scope, SearchScope::CurrentView);

        // Clear search button in header
        let clear_bounds = find_button_bounds(&ctx, "清除搜索").expect("clear search button");
        click_bounds(&mut ctx, &mut target, &mut harness, clear_bounds);
        assert_eq!(harness.actions.last(), Some(&SearchUiAction::ClearSearch));
    }

    #[test]
    fn offscreen_grouped_project_tag_and_task_hits_emit_jump_and_toggle_actions() {
        let project_id = Uuid::new_v4();
        let tag_id = Uuid::new_v4();
        let task_hit = make_task_hit(
            "撰写 Q4 评审报告",
            Some("汇总 Q4 核心指标与评审意见"),
            Some("工作 / 产品规划"),
            &["办公桌", "深度工作"],
            Some("2026-12-03T18:00"),
            TaskUrgency::Overdue,
            TaskAvailability::Available,
            true,
            "评审",
        );
        let task_id = task_hit.item.task.id;

        let mut harness = SearchHarness {
            model: GlobalSearchViewModel {
                query: "评审".to_string(),
                scope: SearchScope::Everywhere,
                current_view_label: Some("项目".to_string()),
                include_closed: false,
                matched_projects: vec![SearchProjectHit {
                    project_id,
                    title: "年底评审专项".to_string(),
                    folder_path: vec!["工作".to_string(), "研发".to_string()],
                    status: ProjectStatus::Active,
                    project_type: ProjectType::Sequential,
                    remaining_task_count: 6,
                    flagged: true,
                    due_at: Some(normalize_due_at("2026-12-10").unwrap()),
                    matched_note_snippet: Some("…年底评审材料汇总…".to_string()),
                }],
                matched_tags: vec![SearchTagHit {
                    tag_id,
                    name: "评审会议".to_string(),
                    hierarchy_path: vec!["沟通".to_string(), "评审会议".to_string()],
                    status: TagStatus::Active,
                    available_task_count: 4,
                }],
                matched_tasks: vec![task_hit],
            },
            selected_task_id: Some(task_id),
            scroll_state: SearchStageScrollState::default(),
            actions: Vec::new(),
        };

        let mut target = Offscreen::new(980.0, 680.0, 1.0).unwrap();
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // 1. Click project jump button
        let proj_jump = find_button_bounds(&ctx, "跳转到项目：年底评审专项")
            .expect("project jump button should render");
        click_bounds(&mut ctx, &mut target, &mut harness, proj_jump);
        assert_eq!(
            harness.actions.last(),
            Some(&SearchUiAction::JumpToProject(project_id))
        );

        // 2. Click tag jump button
        let tag_jump = find_button_bounds(&ctx, "跳转到标签：评审会议")
            .expect("tag jump button should render");
        click_bounds(&mut ctx, &mut target, &mut harness, tag_jump);
        assert_eq!(
            harness.actions.last(),
            Some(&SearchUiAction::JumpToTag(tag_id))
        );

        // 3. Click task context jump ("在所属项目中打开")
        let ctx_jump = find_button_bounds(&ctx, "在所属项目中打开：撰写 Q4 评审报告")
            .expect("task context jump icon button should render");
        click_bounds(&mut ctx, &mut target, &mut harness, ctx_jump);
        assert_eq!(
            harness.actions.last(),
            Some(&SearchUiAction::JumpToTaskContext(task_id))
        );

        // 4. Click task flag toggle
        let flag_btn = find_button_bounds(&ctx, "切换旗标：撰写 Q4 评审报告")
            .expect("task flag button should render");
        click_bounds(&mut ctx, &mut target, &mut harness, flag_btn);
        assert_eq!(
            harness.actions.last(),
            Some(&SearchUiAction::ToggleTaskFlag(task_id))
        );

        // 5. Click completion circle checkbox
        let tree = ctx.accessibility();
        let check_bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| {
                node.role() == Role::CheckBox && node.label() == Some("完成状态：撰写 Q4 评审报告")
            })
            .and_then(|(_, node)| node.bounds())
            .expect("task completion circle should render");
        click_bounds(&mut ctx, &mut target, &mut harness, check_bounds);
        assert_eq!(
            harness.actions.last(),
            Some(&SearchUiAction::ToggleTaskComplete(task_id))
        );

        // Dark theme render sanity check
        let mut dark_ctx = headless_context(Theme::dark());
        assert!(dark_ctx.frame(&mut target, &mut harness).drawn);
    }

    #[test]
    fn offscreen_large_result_set_uses_viewport_culling_to_bound_rendered_rows() {
        let tasks: Vec<SearchTaskHit> = (0..2_000)
            .map(|i| {
                make_task_hit(
                    &format!("批量检索任务 #{i}"),
                    None,
                    Some("性能测试项目"),
                    &["批量"],
                    None,
                    TaskUrgency::None,
                    TaskAvailability::Available,
                    i == 0,
                    "检索",
                )
            })
            .collect();

        let mut harness = SearchHarness {
            model: GlobalSearchViewModel {
                query: "检索".to_string(),
                scope: SearchScope::Everywhere,
                current_view_label: None,
                include_closed: false,
                matched_projects: Vec::new(),
                matched_tags: Vec::new(),
                matched_tasks: tasks,
            },
            selected_task_id: None,
            scroll_state: SearchStageScrollState::default(),
            actions: Vec::new(),
        };

        let mut target = Offscreen::new(900.0, 600.0, 1.0).unwrap();
        let mut ctx = headless_context(Theme::light());
        // Run two frames so viewport_rect settles to the actual scroll container height.
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert_eq!(harness.scroll_state.total_virtual_items, 2_001);
        let rendered_count = harness.scroll_state.last_rendered_range.len();
        assert!(
            rendered_count > 0 && rendered_count <= 25,
            "expected viewport culling to render <= 25 rows out of 2001, got {rendered_count}"
        );
    }

    #[test]
    fn search_hit_constructors_and_scope_helpers_format_paths_and_snippets() {
        assert_eq!(SearchScope::CurrentView.toggle(), SearchScope::Everywhere);
        assert_eq!(SearchScope::Everywhere.toggle(), SearchScope::CurrentView);
        assert_eq!(SearchScope::CurrentView.description(), "搜索此处");
        assert_eq!(SearchScope::Everywhere.description(), "搜索全部内容");

        let now_utc = UtcTimestamp::parse("2026-12-04T02:00:00.000Z").unwrap();
        let proj_summary = fovea_core::ProjectSummary {
            project: fovea_core::Project {
                id: Uuid::new_v4(),
                title: "年度目标".to_string(),
                note: Some("关键里程碑：完成核心架构升级与回归验证。".to_string()),
                folder_id: None,
                sort_key: "a0".to_string(),
                project_type: ProjectType::Sequential,
                status: ProjectStatus::Active,
                defer_at: None,
                planned_at: None,
                due_at: None,
                flagged: true,
                auto_complete: false,
                review_interval_days: Some(7),
                last_reviewed_at: None,
                next_review_at: None,
                completed_at: None,
                dropped_at: None,
                created_at: now_utc.clone(),
                modified_at: now_utc.clone(),
                deleted_at: None,
            },
            remaining_task_count: 3,
            due_soon_days: 2,
        };
        let root_hit = SearchProjectHit::from_summary(&proj_summary, Vec::new(), "架构升级", 20);
        assert_eq!(root_hit.folder_path_label(), "根目录");
        assert!(
            root_hit
                .matched_note_snippet
                .as_deref()
                .is_some_and(|s| s.contains("架构升级"))
        );

        let nested_hit = SearchProjectHit::from_summary(
            &proj_summary,
            vec!["公司".to_string(), "技术部".to_string()],
            "不存在",
            20,
        );
        assert_eq!(nested_hit.folder_path_label(), "公司 / 技术部");
        assert_eq!(nested_hit.matched_note_snippet, None);

        let tag_summary = fovea_core::TagSummary {
            tag: Tag {
                id: Uuid::new_v4(),
                title: "深度工作".to_string(),
                sort_key: "a0".to_string(),
                parent_tag_id: Some(Uuid::new_v4()),
                status: TagStatus::OnHold,
                children_mutually_exclusive: false,
                created_at: now_utc.clone(),
                modified_at: now_utc,
                deleted_at: None,
            },
            active_task_count: 5,
        };
        let tag_hit = SearchTagHit::from_summary(&tag_summary, vec!["专注场景".to_string()]);
        assert_eq!(tag_hit.hierarchy_label(), "专注场景 / 深度工作");
        assert_eq!(tag_hit.available_task_count, 5);

        let model = GlobalSearchViewModel {
            query: "架构".to_string(),
            scope: SearchScope::Everywhere,
            current_view_label: None,
            include_closed: false,
            matched_projects: vec![root_hit],
            matched_tags: vec![tag_hit],
            matched_tasks: Vec::new(),
        };
        assert_eq!(model.total_hits(), 2);
        assert!(!model.is_empty());
    }

    #[test]
    fn offscreen_selecting_unselected_task_card_emits_select_task_and_scroll_shifts_window() {
        let task_a = make_task_hit(
            "第一条待选动作",
            Some("点击卡片主体选中此动作"),
            None,
            &["收件箱标签"],
            Some("2026-12-05T18:00"),
            TaskUrgency::DueSoon,
            TaskAvailability::Blocked,
            false,
            "动作",
        );
        let task_a_id = task_a.item.task.id;

        let mut tasks = vec![task_a];
        for i in 1..400 {
            tasks.push(make_task_hit(
                &format!("滚动测试动作 #{i}"),
                None,
                Some("大列表"),
                &[],
                None,
                TaskUrgency::None,
                TaskAvailability::Available,
                false,
                "动作",
            ));
        }

        let mut harness = SearchHarness {
            model: GlobalSearchViewModel {
                query: "动作".to_string(),
                scope: SearchScope::Everywhere,
                current_view_label: None,
                include_closed: true,
                matched_projects: Vec::new(),
                matched_tags: Vec::new(),
                matched_tasks: tasks,
            },
            selected_task_id: None,
            scroll_state: SearchStageScrollState::default(),
            actions: Vec::new(),
        };

        let mut target = Offscreen::new(900.0, 560.0, 1.0).unwrap();
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Click on the title label of task_a to select it.
        let tree = ctx.accessibility();
        let title_bounds = tree
            .nodes
            .iter()
            .find(|(_, node)| node.value() == Some("第一条待选动作"))
            .and_then(|(_, node)| node.bounds())
            .expect("unselected task title should render");
        click_bounds(&mut ctx, &mut target, &mut harness, title_bounds);
        assert_eq!(harness.selected_task_id, Some(task_a_id));
        assert_eq!(
            harness.actions.last(),
            Some(&SearchUiAction::SelectTask(task_a_id))
        );

        // Scroll downward inside viewport and verify virtual window advances past row 0.
        let vp = harness.scroll_state.viewport_rect;
        ctx.input.pointer = Some((vp.x + vp.w * 0.5, vp.y + vp.h * 0.5));
        ctx.input.scroll = 1_200.0;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(
            harness.scroll_state.last_rendered_range.start > 0,
            "scrolling down should advance virtual window start, got {:?}",
            harness.scroll_state.last_rendered_range
        );
    }

    // -----------------------------------------------------------------------
    // OPT-23 / OPT-24: Search Multi-Select & Inline Note Expand / URL Pills
    // -----------------------------------------------------------------------

    #[test]
    fn visible_search_task_ids_and_stage_action_legacy_projection() {
        use crate::multi_select::ClickModifiers;

        use super::{SearchStageAction, visible_search_task_ids};

        let hit_a = make_task_hit(
            "搜索排序 A",
            None,
            Some("项目 X"),
            &[],
            None,
            TaskUrgency::None,
            TaskAvailability::Available,
            true,
            "搜索",
        );
        let hit_b = make_task_hit(
            "搜索排序 B",
            None,
            None,
            &[],
            None,
            TaskUrgency::None,
            TaskAvailability::Available,
            false,
            "搜索",
        );
        let (id_a, id_b) = (hit_a.item.task.id, hit_b.item.task.id);
        let model = GlobalSearchViewModel {
            query: "搜索".to_string(),
            scope: SearchScope::Everywhere,
            current_view_label: None,
            include_closed: false,
            matched_projects: Vec::new(),
            matched_tags: Vec::new(),
            matched_tasks: vec![hit_a, hit_b],
        };
        assert_eq!(visible_search_task_ids(&model), vec![id_a, id_b]);

        assert_eq!(
            SearchStageAction::SelectTask {
                task_id: id_a,
                modifiers: ClickModifiers::ctrl(),
            }
            .into_legacy(),
            Some(SearchUiAction::SelectTask(id_a))
        );
        assert_eq!(
            SearchStageAction::ToggleNoteExpanded(id_a).into_legacy(),
            None
        );
        assert_eq!(
            SearchStageAction::OpenNoteUrl {
                task_id: id_a,
                url: "https://example.com".to_string(),
            }
            .into_legacy(),
            None
        );
    }

    #[test]
    fn offscreen_search_ctrl_and_shift_multi_select_modifiers_and_highlight() {
        use crate::multi_select::{ClickModifiers, MultiSelectState};
        use crate::note_links::ExpandedNotesState;

        use super::{
            SearchStageAction, render_global_search_stage_with_options, visible_search_task_ids,
        };

        let tasks = vec![
            make_task_hit(
                "搜索多选任务一",
                None,
                Some("核心项目"),
                &["电脑"],
                None,
                TaskUrgency::None,
                TaskAvailability::Available,
                true,
                "搜索",
            ),
            make_task_hit(
                "搜索多选任务二",
                None,
                Some("核心项目"),
                &[],
                None,
                TaskUrgency::None,
                TaskAvailability::Available,
                false,
                "搜索",
            ),
            make_task_hit(
                "搜索多选任务三",
                None,
                None,
                &[],
                None,
                TaskUrgency::None,
                TaskAvailability::Available,
                false,
                "搜索",
            ),
        ];
        let (id0, id1, id2) = (
            tasks[0].item.task.id,
            tasks[1].item.task.id,
            tasks[2].item.task.id,
        );

        struct SearchMultiSelectHarness {
            model: GlobalSearchViewModel,
            multi: MultiSelectState,
            expanded_notes: ExpandedNotesState,
            scroll_state: SearchStageScrollState,
            actions: Vec<SearchStageAction>,
        }

        impl App for SearchMultiSelectHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let act = render_global_search_stage_with_options(
                    ui,
                    &self.model,
                    self.multi.primary_id(),
                    self.multi.selected_set(),
                    Some(&mut self.expanded_notes),
                    sample_now(),
                    &mut self.scroll_state,
                    None,
                );
                if let Some(a) = act {
                    if let SearchStageAction::SelectTask { task_id, modifiers } = a {
                        let visible = visible_search_task_ids(&self.model);
                        self.multi.handle_click(task_id, &visible, modifiers);
                    }
                    self.actions.push(a);
                }
            }
        }

        let click_text_with_mods = |ctx: &mut Context,
                                    target: &mut Offscreen,
                                    app: &mut SearchMultiSelectHarness,
                                    text: &str,
                                    command: bool,
                                    shift: bool| {
            let bounds = ctx
                .accessibility()
                .nodes
                .iter()
                .find(|(_, n)| n.value() == Some(text))
                .and_then(|(_, n)| n.bounds())
                .unwrap_or_else(|| panic!("expected search task text '{text}'"));
            let pt = (
                ((bounds.x0 + bounds.x1) / 2.0) as f32,
                ((bounds.y0 + bounds.y1) / 2.0) as f32,
            );
            ctx.input.command = command;
            ctx.input.shift = shift;
            ctx.input.pointer = Some(pt);
            ctx.input.pressed = true;
            ctx.input.down = true;
            assert!(ctx.frame(target, app).drawn);
            ctx.input.pressed = false;
            ctx.input.released = true;
            ctx.input.down = false;
            assert!(ctx.frame(target, app).drawn);
            ctx.input.released = false;
            ctx.input.command = false;
            ctx.input.shift = false;
            ctx.input.pointer = None;
            assert!(ctx.frame(target, app).drawn);
        };

        let mut app = SearchMultiSelectHarness {
            model: GlobalSearchViewModel {
                query: "搜索".to_string(),
                scope: SearchScope::Everywhere,
                current_view_label: None,
                include_closed: false,
                matched_projects: Vec::new(),
                matched_tags: Vec::new(),
                matched_tasks: tasks,
            },
            multi: MultiSelectState::new(),
            expanded_notes: ExpandedNotesState::new(),
            scroll_state: SearchStageScrollState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(900.0, 560.0, 1.0).unwrap();
        for _ in 0..3 {
            assert!(ctx.frame(&mut target, &mut app).drawn);
        }

        // Plain click row 0
        click_text_with_mods(
            &mut ctx,
            &mut target,
            &mut app,
            "搜索多选任务一",
            false,
            false,
        );
        assert_eq!(app.multi.selected_ids(), &[id0]);
        assert!(matches!(
            app.actions.last(),
            Some(SearchStageAction::SelectTask { task_id, modifiers })
                if *task_id == id0 && *modifiers == ClickModifiers::plain()
        ));

        // Ctrl+Click row 2 -> discrete multi-select {id0, id2}
        click_text_with_mods(
            &mut ctx,
            &mut target,
            &mut app,
            "搜索多选任务三",
            true,
            false,
        );
        assert_eq!(app.multi.len(), 2);
        assert!(app.multi.is_selected(id0) && app.multi.is_selected(id2));
        assert!(matches!(
            app.actions.last(),
            Some(SearchStageAction::SelectTask { task_id, modifiers })
                if *task_id == id2 && *modifiers == ClickModifiers::ctrl()
        ));

        // Plain click row 0 then Shift+Click row 2 -> contiguous range {id0, id1, id2}
        click_text_with_mods(
            &mut ctx,
            &mut target,
            &mut app,
            "搜索多选任务一",
            false,
            false,
        );
        click_text_with_mods(
            &mut ctx,
            &mut target,
            &mut app,
            "搜索多选任务三",
            false,
            true,
        );
        assert_eq!(app.multi.len(), 3);
        assert!(
            app.multi.is_selected(id0) && app.multi.is_selected(id1) && app.multi.is_selected(id2)
        );
        assert!(matches!(
            app.actions.last(),
            Some(SearchStageAction::SelectTask { task_id, modifiers })
                if *task_id == id2 && *modifiers == ClickModifiers::shift()
        ));
    }

    #[test]
    fn offscreen_search_note_expand_toggle_and_url_pill_click() {
        use std::collections::HashSet;

        use crate::note_links::ExpandedNotesState;

        use super::{SearchStageAction, render_global_search_stage_with_options};

        let hit = make_task_hit(
            "带文档链接的搜索任务",
            Some("第一行需求说明\n第二行接口文档：https://docs.rs/cpui"),
            Some("研发中心"),
            &["文档"],
            None,
            TaskUrgency::None,
            TaskAvailability::Available,
            true,
            "文档",
        );
        let task_id = hit.item.task.id;

        struct SearchNoteHarness {
            model: GlobalSearchViewModel,
            selected_set: HashSet<Uuid>,
            expanded_notes: ExpandedNotesState,
            scroll_state: SearchStageScrollState,
            actions: Vec<SearchStageAction>,
        }

        impl App for SearchNoteHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                if let Some(act) = render_global_search_stage_with_options(
                    ui,
                    &self.model,
                    None,
                    &self.selected_set,
                    Some(&mut self.expanded_notes),
                    sample_now(),
                    &mut self.scroll_state,
                    None,
                ) {
                    self.actions.push(act);
                }
            }
        }

        let mut app = SearchNoteHarness {
            model: GlobalSearchViewModel {
                query: "文档".to_string(),
                scope: SearchScope::Everywhere,
                current_view_label: None,
                include_closed: false,
                matched_projects: Vec::new(),
                matched_tags: Vec::new(),
                matched_tasks: vec![hit],
            },
            selected_set: HashSet::new(),
            expanded_notes: ExpandedNotesState::new(),
            scroll_state: SearchStageScrollState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(900.0, 560.0, 1.0).unwrap();
        for _ in 0..3 {
            assert!(ctx.frame(&mut target, &mut app).drawn);
        }

        // Click note expand toggle button
        let toggle_bounds = find_button_bounds(&ctx, "展开行内备注")
            .expect("search task hit with note must render expand note icon button");
        click_bounds(&mut ctx, &mut target, &mut app, toggle_bounds);
        assert!(app.expanded_notes.is_expanded(task_id));
        assert!(
            app.actions
                .contains(&SearchStageAction::ToggleNoteExpanded(task_id))
        );
        assert!(
            !app.actions
                .iter()
                .any(|a| matches!(a, SearchStageAction::SelectTask { .. })),
            "clicking note toggle icon must not bubble row selection"
        );
        assert!(has_text(&ctx, "第一行需求说明"));

        // Click URL hyperlink capsule
        let link_bounds = {
            let tree = ctx.accessibility();
            tree.nodes
                .iter()
                .find(|(_, n)| n.role() == Role::Link && n.value() == Some("https://docs.rs/cpui"))
                .and_then(|(_, n)| n.bounds())
                .expect("expected clickable URL pill inside expanded search note card")
        };
        click_bounds(&mut ctx, &mut target, &mut app, link_bounds);
        assert!(app.actions.contains(&SearchStageAction::OpenNoteUrl {
            task_id,
            url: "https://docs.rs/cpui".to_string(),
        }));

        // Click collapse button
        let collapse_bounds = find_button_bounds(&ctx, "收起备注").expect("collapse button");
        click_bounds(&mut ctx, &mut target, &mut app, collapse_bounds);
        assert!(!app.expanded_notes.is_expanded(task_id));
    }

    #[test]
    fn offscreen_search_multi_select_and_expanded_note_150_dpi_light_dark_steady_state() {
        use std::collections::HashSet;

        use crate::note_links::ExpandedNotesState;

        use super::render_global_search_stage_with_options;

        let tasks = vec![
            make_task_hit(
                "150% DPI 搜索多选项 A",
                Some("稳态备注第一行\n详情：https://example.com/search"),
                Some("核心工程"),
                &["高优"],
                Some("2026-12-09T18:00"),
                TaskUrgency::DueSoon,
                TaskAvailability::Available,
                true,
                "搜索",
            ),
            make_task_hit(
                "150% DPI 搜索多选项 B",
                None,
                None,
                &[],
                None,
                TaskUrgency::None,
                TaskAvailability::Available,
                false,
                "搜索",
            ),
        ];
        let mut selected_set = HashSet::new();
        selected_set.insert(tasks[0].item.task.id);
        selected_set.insert(tasks[1].item.task.id);
        let mut expanded_notes = ExpandedNotesState::new();
        expanded_notes.expand(tasks[0].item.task.id);

        let model = GlobalSearchViewModel {
            query: "搜索".to_string(),
            scope: SearchScope::Everywhere,
            current_view_label: Some("收件箱".to_string()),
            include_closed: false,
            matched_projects: Vec::new(),
            matched_tags: Vec::new(),
            matched_tasks: tasks,
        };

        struct SteadySearchHarness {
            model: GlobalSearchViewModel,
            primary: Option<Uuid>,
            selected_set: HashSet<Uuid>,
            expanded_notes: ExpandedNotesState,
            scroll_state: SearchStageScrollState,
        }

        impl App for SteadySearchHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let _ = render_global_search_stage_with_options(
                    ui,
                    &self.model,
                    self.primary,
                    &self.selected_set,
                    Some(&mut self.expanded_notes),
                    sample_now(),
                    &mut self.scroll_state,
                    None,
                );
            }
        }

        for (theme_name, theme) in [("light", Theme::light()), ("dark", Theme::dark())] {
            let mut app = SteadySearchHarness {
                model: model.clone(),
                primary: Some(model.matched_tasks[0].item.task.id),
                selected_set: selected_set.clone(),
                expanded_notes: expanded_notes.clone(),
                scroll_state: SearchStageScrollState::default(),
            };
            let mut ctx = headless_context(theme);
            let mut target = Offscreen::new(980.0, 680.0, 1.5).unwrap();
            for _ in 0..4 {
                assert!(ctx.frame(&mut target, &mut app).drawn);
            }
            assert!(has_text(&ctx, "150% DPI 搜索多选项 A"));
            assert!(has_text(&ctx, "稳态备注第一行"));

            for frame_idx in 0..30 {
                let out = ctx.frame(&mut target, &mut app);
                assert!(
                    !out.repaint,
                    "{theme_name} 150% DPI search multi-select+note steady-state frame #{frame_idx} must keep repaint == false"
                );
            }
        }
    }
}
