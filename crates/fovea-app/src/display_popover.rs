//! Topbar "显示" (Display Options) popover panel (`F-56` availability filter & `F-80` due-soon
//! threshold), project execution & auto-complete controls (`F-22` / `F-24`), action-group subtask
//! controls (`F-12`), and main-stage availability/blocking status badges.
//!
//! All components render strictly from in-memory state with zero SQLite I/O and emit typed
//! actions for the host shell (`FoveaApp` / `inspector.rs`) to persist.

use std::cmp::Ordering;
use std::collections::{HashMap, HashSet};

use chrono::Datelike;
use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, Rect, Sizing, Style, Ui};
use fovea_core::{
    CoreResult, DEFAULT_DUE_SOON_DAYS, DefaultTimes, FloatingLocalDateTime, OrderMode, ProjectType,
    ScheduleKind, Storage, TaskItemView, TaskViewFilter,
};
use uuid::Uuid;

use crate::theme::{
    COLOR_INBOX, COLOR_PROJECTS, COLOR_TAGS, Palette, first_note_line,
    format_compact_schedule_for_kind, format_duration_long,
};
use crate::views::{AppCommand, BuiltInView};
use crate::widgets::{canvas_activated, chevron_toggle_button, focusable_button_canvas};

/// Quick due-soon threshold presets (in days) shown in the topbar Display popover (`F-80`).
pub const DUE_SOON_PRESETS: [u32; 5] = [1, 2, 3, 7, 14];

/// Minimum allowed custom due-soon threshold in days.
pub const DUE_SOON_MIN_DAYS: u32 = 1;

/// Maximum allowed custom due-soon threshold in days.
pub const DUE_SOON_MAX_DAYS: u32 = 365;

/// Persistence setting key for unselected task row metadata field visibility (`OPT-11`).
pub const SETTING_ROW_FIELD_VISIBILITY: &str = "row_field_visibility";

/// Persistence setting key for built-in view task sorting mode (`OPT-11`).
pub const SETTING_BUILTIN_SORT_MODE: &str = "builtin_sort_mode";

/// Persistence setting key for per-view display options (`OPT-27`).
pub const SETTING_PER_VIEW_DISPLAY_V1: &str = "per_view_display_options_v1";

/// Stable group key used for tasks without an owning project when `group_by_project` is enabled.
pub const INBOX_PROJECT_GROUP_KEY: &str = "inbox";

/// Primary built-in views with independently persisted display options (`OPT-27`).
pub const PER_VIEW_DISPLAY_VIEWS: [BuiltInView; 6] = [
    BuiltInView::Inbox,
    BuiltInView::Projects,
    BuiltInView::Tags,
    BuiltInView::Flagged,
    BuiltInView::Forecast,
    BuiltInView::Review,
];

/// Maximum number of individual tag pills shown on an unselected compact task row before folding
/// remaining tags into a `+N` overflow badge (`OPT-11`).
pub const MAX_UNSELECTED_ROW_TAGS: usize = 2;

const COLOR_TRANSPARENT: Color = Color::hex(0x000000).alpha(0.0);
const COLOR_WHITE: Color = Color::hex(0xFFFFFF);

// ---------------------------------------------------------------------------
// 0. Unselected Row Field Visibility & Built-in View Sort Mode (`OPT-11`)
// ---------------------------------------------------------------------------

/// Controls which compact metadata chips are shown on unselected task rows (`OPT-11`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct RowFieldVisibility {
    /// Automatically show the owning project capsule in cross-project views (Flagged, Tags,
    /// Forecast, Perspectives). Default: `true`.
    pub show_project_in_cross_views: bool,
    /// Force showing the owning project capsule in all views (even single-project views).
    /// Default: `false`.
    pub show_project_always: bool,
    /// Show up to 2 compact tag pills plus a `+N` overflow count on unselected rows.
    /// Default: `true`.
    pub show_tags: bool,
    /// Show a compact estimated duration pill (e.g. `15m`, `1h`, `1h 30m`) when set.
    /// Default: `true`.
    pub show_estimated_minutes: bool,
    /// Optionally show the effective defer date hint beside the due date.
    /// Default: `false`.
    pub show_defer_date: bool,
}

impl Default for RowFieldVisibility {
    fn default() -> Self {
        Self {
            show_project_in_cross_views: true,
            show_project_always: false,
            show_tags: true,
            show_estimated_minutes: true,
            show_defer_date: false,
        }
    }
}

impl RowFieldVisibility {
    /// Returns whether the owning project pill should be rendered for the current view context.
    pub const fn should_show_project(&self, is_cross_project_view: bool) -> bool {
        self.show_project_always || (is_cross_project_view && self.show_project_in_cross_views)
    }

    /// Counts how many row metadata field toggles are currently enabled (for popover header badge).
    pub const fn active_field_count(&self) -> usize {
        (self.show_project_in_cross_views as usize)
            + (self.show_project_always as usize)
            + (self.show_tags as usize)
            + (self.show_estimated_minutes as usize)
            + (self.show_defer_date as usize)
    }

    /// Serializes field toggles into a compact deterministic wire string for `settings`.
    pub fn to_persisted_string(&self) -> String {
        const fn bit(val: bool) -> u8 {
            if val { 1 } else { 0 }
        }
        format!(
            "project_cross={};project_always={};tags={};duration={};defer={}",
            bit(self.show_project_in_cross_views),
            bit(self.show_project_always),
            bit(self.show_tags),
            bit(self.show_estimated_minutes),
            bit(self.show_defer_date),
        )
    }

    /// Parses a persisted wire string lossily, gracefully falling back to [`Self::default`] for
    /// missing, unknown, or malformed entries.
    pub fn from_persisted_lossy(raw: &str) -> Self {
        let mut out = Self::default();
        for token in raw.split([';', ',', '\n']) {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((key, val)) = trimmed.split_once('=').or_else(|| trimmed.split_once(':'))
            else {
                continue;
            };
            let Some(parsed_bool) = parse_persisted_bool(val) else {
                continue;
            };
            match key.trim().to_ascii_lowercase().as_str() {
                "project_cross" | "show_project_in_cross_views" | "project" => {
                    out.show_project_in_cross_views = parsed_bool;
                }
                "project_always" | "show_project_always" => {
                    out.show_project_always = parsed_bool;
                }
                "tags" | "show_tags" => {
                    out.show_tags = parsed_bool;
                }
                "duration" | "estimated_minutes" | "show_estimated_minutes" | "estimate" => {
                    out.show_estimated_minutes = parsed_bool;
                }
                "defer" | "defer_date" | "show_defer_date" => {
                    out.show_defer_date = parsed_bool;
                }
                _ => {}
            }
        }
        out
    }
}

fn parse_persisted_bool(raw: &str) -> Option<bool> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "1" | "true" | "yes" | "on" => Some(true),
        "0" | "false" | "no" | "off" => Some(false),
        _ => None,
    }
}

/// Returns `true` for built-in views that aggregate tasks across multiple projects (Flagged, Tags,
/// Forecast, Perspectives), where revealing the owning project pill adds immediate context.
pub const fn is_cross_project_builtin_view(view: BuiltInView) -> bool {
    matches!(
        view,
        BuiltInView::Flagged
            | BuiltInView::Tags
            | BuiltInView::Forecast
            | BuiltInView::Perspectives
    )
}

/// Built-in view task ordering mode selectable from the topbar "显示" popover (`OPT-11`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum BuiltInSortMode {
    /// Manual user drag order (`sort_key`), preserving exact parent-child outline order.
    #[default]
    Manual,
    /// Ascending by effective due date (`None` last), tie-breaking stably by manual order.
    DueDateAsc,
    /// Ascending by estimated duration (`None` last, quick wins first), tie-breaking stably.
    EstimatedDurationAsc,
    /// Effectively flagged tasks first, then ascending due date, then manual order.
    FlaggedFirst,
    /// Case-insensitive ascending task title, tie-breaking stably.
    TitleAsc,
}

impl BuiltInSortMode {
    /// All built-in sort modes in display order.
    pub const ALL: [Self; 5] = [
        Self::Manual,
        Self::DueDateAsc,
        Self::EstimatedDurationAsc,
        Self::FlaggedFirst,
        Self::TitleAsc,
    ];

    /// Canonical wire string for persistence in `settings`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Manual => "manual",
            Self::DueDateAsc => "due_date_asc",
            Self::EstimatedDurationAsc => "estimated_duration_asc",
            Self::FlaggedFirst => "flagged_first",
            Self::TitleAsc => "title_asc",
        }
    }

    /// Parses a persisted sort mode string lossily, defaulting to [`Self::Manual`] on invalid input.
    pub fn from_persisted_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "manual" | "custom" | "order" => Self::Manual,
            "due_date_asc" | "due_date" | "due_asc" | "due" => Self::DueDateAsc,
            "estimated_duration_asc"
            | "estimated_duration"
            | "estimated_minutes"
            | "duration_asc"
            | "duration" => Self::EstimatedDurationAsc,
            "flagged_first" | "flagged" | "flag" => Self::FlaggedFirst,
            "title_asc" | "title" | "name" => Self::TitleAsc,
            _ => Self::Manual,
        }
    }

    /// Full Simplified Chinese label for headers and tooltips.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Manual => "手动排序",
            Self::DueDateAsc => "按截止日期",
            Self::EstimatedDurationAsc => "按预计时长",
            Self::FlaggedFirst => "旗标优先",
            Self::TitleAsc => "按标题名称",
        }
    }

    /// Concise Simplified Chinese capsule label rendered inside the popover selector.
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Manual => "手动排序",
            Self::DueDateAsc => "截止日期",
            Self::EstimatedDurationAsc => "预计时长",
            Self::FlaggedFirst => "旗标优先",
            Self::TitleAsc => "标题",
        }
    }

    /// Concise Simplified Chinese explanation displayed below the sort selector.
    pub const fn description(self) -> &'static str {
        match self {
            Self::Manual => "保持用户拖拽顺序与父子大纲结构，允许同容器拖拽调整顺序。",
            Self::DueDateAsc => {
                "按生效截止日期由近到远排序，无截止日期项排后（切回手动排序可拖拽改序）。"
            }
            Self::EstimatedDurationAsc => {
                "按预计时长由短到长排序，未设时长项排后，便于先完成快捷事项。"
            }
            Self::FlaggedFirst => {
                "已标旗（含继承旗标）任务优先置顶，其次按截止日期与手动顺序排列。"
            }
            Self::TitleAsc => "按任务标题不区分大小写升序稳定排序，同级子任务保持在父任务下方。",
        }
    }

    /// Returns `true` only when manual drag-and-drop reordering within the same container is allowed.
    pub const fn allows_manual_reorder(&self) -> bool {
        matches!(self, Self::Manual)
    }
}

/// Tree-aware stable sorter for built-in view task lists (`OPT-11`).
///
/// - In [`BuiltInSortMode::Manual`], returns an exact clone of `items` preserving user drag order
///   and outline hierarchy.
/// - In attribute-based modes, sorts top-level roots and sibling subtasks within each parent
///   container using the chosen comparator, emitting a pre-order DFS traversal so parent-child
///   indentation and subtask folding remain intact and no task (including orphan subtasks whose
///   parent is filtered out) is ever dropped.
pub fn sort_builtin_task_items(items: &[TaskItemView], mode: BuiltInSortMode) -> Vec<TaskItemView> {
    if mode == BuiltInSortMode::Manual || items.len() <= 1 {
        return items.to_vec();
    }

    let id_to_idx: HashMap<Uuid, usize> = items
        .iter()
        .enumerate()
        .map(|(idx, item)| (item.task.id, idx))
        .collect();

    let mut roots: Vec<usize> = Vec::new();
    let mut children_map: HashMap<usize, Vec<usize>> = HashMap::new();

    for (idx, item) in items.iter().enumerate() {
        if let Some(parent_id) = item.task.parent_task_id
            && let Some(&parent_idx) = id_to_idx.get(&parent_id)
            && parent_idx != idx
        {
            children_map.entry(parent_idx).or_default().push(idx);
        } else {
            roots.push(idx);
        }
    }

    let compare_indices = |a_idx: &usize, b_idx: &usize| -> Ordering {
        compare_task_items(&items[*a_idx], *a_idx, &items[*b_idx], *b_idx, mode)
    };

    roots.sort_by(&compare_indices);
    for child_list in children_map.values_mut() {
        child_list.sort_by(&compare_indices);
    }

    let mut ordered_indices: Vec<usize> = Vec::with_capacity(items.len());
    let mut visited = vec![false; items.len()];

    fn emit_subtree(
        node_idx: usize,
        children_map: &HashMap<usize, Vec<usize>>,
        visited: &mut [bool],
        ordered_indices: &mut Vec<usize>,
    ) {
        if visited[node_idx] {
            return;
        }
        visited[node_idx] = true;
        ordered_indices.push(node_idx);
        if let Some(children) = children_map.get(&node_idx) {
            for &child_idx in children {
                emit_subtree(child_idx, children_map, visited, ordered_indices);
            }
        }
    }

    for root_idx in roots {
        emit_subtree(root_idx, &children_map, &mut visited, &mut ordered_indices);
    }

    // Defensive fallback: if synthetic malformed input contains a parent cycle, still emit every
    // remaining node in deterministic sorted order so no task is ever lost.
    if ordered_indices.len() < items.len() {
        let mut remaining: Vec<usize> = (0..items.len()).filter(|&i| !visited[i]).collect();
        remaining.sort_by(&compare_indices);
        for idx in remaining {
            emit_subtree(idx, &children_map, &mut visited, &mut ordered_indices);
        }
    }

    ordered_indices
        .into_iter()
        .map(|idx| items[idx].clone())
        .collect()
}

fn compare_optional_due(
    a: Option<&FloatingLocalDateTime>,
    b: Option<&FloatingLocalDateTime>,
) -> Ordering {
    match (a, b) {
        (Some(da), Some(db)) => da.cmp(db),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn compare_optional_duration(a: Option<u32>, b: Option<u32>) -> Ordering {
    match (a, b) {
        (Some(ma), Some(mb)) => ma.cmp(&mb),
        (Some(_), None) => Ordering::Less,
        (None, Some(_)) => Ordering::Greater,
        (None, None) => Ordering::Equal,
    }
}

fn compare_manual_tiebreak(
    a: &TaskItemView,
    a_idx: usize,
    b: &TaskItemView,
    b_idx: usize,
) -> Ordering {
    a.task
        .sort_key
        .cmp(&b.task.sort_key)
        .then_with(|| a_idx.cmp(&b_idx))
}

fn compare_task_items(
    a: &TaskItemView,
    a_idx: usize,
    b: &TaskItemView,
    b_idx: usize,
    mode: BuiltInSortMode,
) -> Ordering {
    match mode {
        BuiltInSortMode::Manual => a_idx.cmp(&b_idx),
        BuiltInSortMode::DueDateAsc => compare_optional_due(
            a.effective.effective_due_at.as_ref(),
            b.effective.effective_due_at.as_ref(),
        )
        .then_with(|| compare_manual_tiebreak(a, a_idx, b, b_idx)),
        BuiltInSortMode::EstimatedDurationAsc => {
            compare_optional_duration(a.task.estimated_minutes, b.task.estimated_minutes)
                .then_with(|| compare_manual_tiebreak(a, a_idx, b, b_idx))
        }
        BuiltInSortMode::FlaggedFirst => b
            .effective
            .effective_flagged
            .cmp(&a.effective.effective_flagged)
            .then_with(|| {
                compare_optional_due(
                    a.effective.effective_due_at.as_ref(),
                    b.effective.effective_due_at.as_ref(),
                )
            })
            .then_with(|| compare_manual_tiebreak(a, a_idx, b, b_idx)),
        BuiltInSortMode::TitleAsc => a
            .task
            .title
            .to_lowercase()
            .cmp(&b.task.title.to_lowercase())
            .then_with(|| compare_manual_tiebreak(a, a_idx, b, b_idx)),
    }
}

/// Formats an estimated duration in minutes into a compact chip label (`OPT-11`):
/// - `< 60` -> `"5m"`, `"15m"`
/// - exact hours -> `"1h"`, `"2h"`
/// - hours and minutes -> `"1h 30m"`
pub fn format_compact_duration(minutes: u32) -> String {
    if minutes < 60 {
        format!("{minutes}m")
    } else if minutes.is_multiple_of(60) {
        format!("{}h", minutes / 60)
    } else {
        format!("{}h {}m", minutes / 60, minutes % 60)
    }
}

/// Precomputed compact metadata chips to display on an unselected task row (`OPT-11`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct UnselectedRowMetaChips {
    /// Owning project name pill (in cross-project views or when `show_project_always` is enabled).
    pub project_label: Option<String>,
    /// Up to [`MAX_UNSELECTED_ROW_TAGS`] (`2`) visible tag titles.
    pub visible_tags: Vec<String>,
    /// Number of additional tags folded into a `+N` overflow badge.
    pub overflow_tag_count: usize,
    /// Names of omitted overflow tags (for hover tooltip).
    pub overflow_tag_names: Vec<String>,
    /// Compact estimated duration badge (e.g. `15m`, `1h`, `1h 30m`).
    pub duration_label: Option<String>,
    /// Raw estimated minutes (for verbose tooltip).
    pub duration_minutes: Option<u32>,
    /// Compact effective defer date chip (e.g. `推迟 12/8`).
    pub defer_label: Option<String>,
}

impl UnselectedRowMetaChips {
    /// Returns `true` when no compact metadata chips need to be rendered for this row.
    pub fn is_empty(&self) -> bool {
        self.project_label.is_none()
            && self.visible_tags.is_empty()
            && self.overflow_tag_count == 0
            && self.duration_label.is_none()
            && self.defer_label.is_none()
    }
}

/// Computes the compact unselected-row metadata chip plan for a task given the active
/// [`RowFieldVisibility`] configuration and view context, folding [`DefaultTimes::FACTORY`].
pub fn compute_unselected_row_meta_chips(
    item: &TaskItemView,
    visibility: RowFieldVisibility,
    is_cross_project_view: bool,
    reference_year: i32,
) -> UnselectedRowMetaChips {
    compute_unselected_row_meta_chips_with_defaults(
        item,
        visibility,
        is_cross_project_view,
        reference_year,
        DefaultTimes::FACTORY,
    )
}

/// Computes the compact unselected-row metadata chip plan for a task, folding `default_times`
/// when formatting schedule dates.
pub fn compute_unselected_row_meta_chips_with_defaults(
    item: &TaskItemView,
    visibility: RowFieldVisibility,
    is_cross_project_view: bool,
    reference_year: i32,
    default_times: DefaultTimes,
) -> UnselectedRowMetaChips {
    let project_label = if visibility.should_show_project(is_cross_project_view) {
        item.project_title
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
    } else {
        None
    };

    let mut visible_tags = Vec::new();
    let mut overflow_tag_names = Vec::new();
    if visibility.show_tags {
        for tag in &item.tags {
            let trimmed = tag.title.trim();
            if trimmed.is_empty() {
                continue;
            }
            if visible_tags.len() < MAX_UNSELECTED_ROW_TAGS {
                visible_tags.push(trimmed.to_string());
            } else {
                overflow_tag_names.push(trimmed.to_string());
            }
        }
    }
    let overflow_tag_count = overflow_tag_names.len();

    let (duration_label, duration_minutes) = if visibility.show_estimated_minutes {
        match item.task.estimated_minutes.filter(|&m| m > 0) {
            Some(mins) => (Some(format_compact_duration(mins)), Some(mins)),
            None => (None, None),
        }
    } else {
        (None, None)
    };

    let defer_label = if visibility.show_defer_date {
        item.effective.effective_defer_at.as_ref().map(|defer_at| {
            format!(
                "推迟 {}",
                format_compact_schedule_for_kind(
                    defer_at,
                    ScheduleKind::Defer,
                    default_times,
                    reference_year
                )
            )
        })
    } else {
        None
    };

    UnselectedRowMetaChips {
        project_label,
        visible_tags,
        overflow_tag_count,
        overflow_tag_names,
        duration_label,
        duration_minutes,
        defer_label,
    }
}

/// Renders compact metadata chips (project, up to 2 tags + `+N`, estimated duration, optional
/// defer date) for an unselected task row (`OPT-11`).
///
/// Returns `true` if any chip was clicked so the surrounding unselected task row can bubble
/// selection seamlessly.
pub fn render_unselected_row_meta_chips(
    ui: &mut Ui<'_>,
    item: &TaskItemView,
    visibility: RowFieldVisibility,
    is_cross_project_view: bool,
    reference_year: i32,
) -> bool {
    let palette = Palette::from_theme(&ui.theme());
    render_unselected_row_meta_chips_with_palette(
        ui,
        &palette,
        item,
        visibility,
        is_cross_project_view,
        reference_year,
    )
}

const MAX_PROJECT_CHIP_CHARS: usize = 10;
const MAX_TAG_CHIP_CHARS: usize = 8;

fn truncate_chip_text(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        let keep = max_chars.saturating_sub(1);
        let mut out: String = text.chars().take(keep).collect();
        out.push('…');
        out
    } else {
        prefix
    }
}

/// Renders compact unselected-row metadata chips reusing an already-resolved [`Palette`].
///
/// Each project/tag label applies a disciplined character & width cap with ellipsis truncation
/// (while preserving full text on hover tooltip) so metadata chips never crush the task title on
/// narrow viewports.
pub fn render_unselected_row_meta_chips_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    item: &TaskItemView,
    visibility: RowFieldVisibility,
    is_cross_project_view: bool,
    reference_year: i32,
) -> bool {
    render_unselected_row_meta_chips_with_palette_and_defaults(
        ui,
        palette,
        item,
        visibility,
        is_cross_project_view,
        reference_year,
        DefaultTimes::FACTORY,
    )
}

/// Renders compact unselected-row metadata chips reusing an already-resolved [`Palette`] and
/// folding the user's configured [`DefaultTimes`].
#[allow(clippy::too_many_arguments)]
pub fn render_unselected_row_meta_chips_with_palette_and_defaults(
    ui: &mut Ui<'_>,
    palette: &Palette,
    item: &TaskItemView,
    visibility: RowFieldVisibility,
    is_cross_project_view: bool,
    reference_year: i32,
    default_times: DefaultTimes,
) -> bool {
    let plan = compute_unselected_row_meta_chips_with_defaults(
        item,
        visibility,
        is_cross_project_view,
        reference_year,
        default_times,
    );
    if plan.is_empty() {
        return false;
    }

    let mut clicked = false;
    ui.row().gap(4).items_center().children(|ui| {
        if let Some(project_title) = &plan.project_label {
            let fg = if palette.is_dark {
                Color::hex(0x7CC4FF)
            } else {
                COLOR_PROJECTS
            };
            let bg = fg.alpha(if palette.is_dark { 0.16 } else { 0.10 });
            let border = fg.alpha(if palette.is_dark { 0.36 } else { 0.28 });
            let tip = format!("所属项目：{project_title}");
            let display = truncate_chip_text(project_title, MAX_PROJECT_CHIP_CHARS);
            clicked |= compact_meta_chip(
                ui,
                Some(IconName::Folder),
                &display,
                Some(124.0),
                fg,
                bg,
                border,
                &tip,
            );
        }

        if !plan.visible_tags.is_empty() {
            let tag_fg = if palette.is_dark {
                Color::hex(0xC4B5FD)
            } else {
                COLOR_TAGS
            };
            let tag_bg = tag_fg.alpha(if palette.is_dark { 0.16 } else { 0.10 });
            let tag_border = tag_fg.alpha(if palette.is_dark { 0.36 } else { 0.26 });

            for tag_title in &plan.visible_tags {
                let tip = format!("标签：{tag_title}");
                let display = truncate_chip_text(tag_title, MAX_TAG_CHIP_CHARS);
                clicked |= compact_meta_chip(
                    ui,
                    Some(IconName::Tag),
                    &display,
                    Some(92.0),
                    tag_fg,
                    tag_bg,
                    tag_border,
                    &tip,
                );
            }

            if plan.overflow_tag_count > 0 {
                let overflow_text = format!("+{}", plan.overflow_tag_count);
                let overflow_tip = format!("其余标签：{}", plan.overflow_tag_names.join("、"));
                clicked |= compact_meta_chip(
                    ui,
                    None,
                    &overflow_text,
                    None,
                    palette.text_secondary,
                    palette.inspector_pill_bg,
                    palette.inspector_border,
                    &overflow_tip,
                );
            }
        }

        if let Some(duration) = &plan.duration_label {
            let tip = match plan.duration_minutes {
                Some(mins) => format!("预计时长：{}", format_duration_long(mins)),
                None => format!("预计时长：{duration}"),
            };
            clicked |= compact_meta_chip(
                ui,
                Some(IconName::Timer),
                duration,
                None,
                palette.text_secondary,
                palette.inspector_pill_bg,
                palette.inspector_border,
                &tip,
            );
        }

        if let Some(defer_text) = &plan.defer_label {
            let fg = if palette.is_dark {
                Color::hex(0x93C5FD)
            } else {
                COLOR_INBOX
            };
            let bg = fg.alpha(if palette.is_dark { 0.15 } else { 0.09 });
            let border = fg.alpha(if palette.is_dark { 0.35 } else { 0.26 });
            let tip = format!("生效推迟日期：{defer_text}");
            clicked |= compact_meta_chip(
                ui,
                Some(IconName::Clock),
                defer_text,
                None,
                fg,
                bg,
                border,
                &tip,
            );
        }
    });

    clicked
}

#[allow(clippy::too_many_arguments)]
fn compact_meta_chip(
    ui: &mut Ui<'_>,
    icon: Option<IconName>,
    label: &str,
    max_chip_w: Option<f32>,
    fg: Color,
    bg: Color,
    border: Color,
    tooltip: &str,
) -> bool {
    let mut row = ui
        .row()
        .px(5)
        .py(1)
        .gap(3)
        .items_center()
        .bg(bg)
        .border(1, border)
        .rounded(999);
    if let Some(mw) = max_chip_w {
        row = row.max_w(mw);
    }
    let (icon_clicked, row_resp) = row.children_with_response(|ui| {
        let icon_clicked = if let Some(icon_name) = icon {
            ui.canvas(10, 10)
                .paint(|p| {
                    p.icon(icon_name, Rect::new(0.0, 0.0, 10.0, 10.0), fg);
                })
                .clicked()
        } else {
            false
        };
        ui.text(label)
            .text_size(10.5)
            .font_medium()
            .text_color(fg)
            .truncate();
        icon_clicked
    });

    ui.tooltip(&row_resp, tooltip);
    icon_clicked || row_resp.clicked()
}

// ---------------------------------------------------------------------------
// 1. Topbar Display Options Popover (`F-56` & `F-80`)
// ---------------------------------------------------------------------------

/// Four-level availability filter rendered in the topbar "显示" popover (`F-56`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ViewAvailabilityFilter {
    /// Only the immediate next executable action(s) in each container.
    NextOnly,
    /// Only immediately actionable tasks (hides future-deferred, on-hold, and sequentially blocked).
    Available,
    /// All unfinished, non-dropped tasks (including deferred and blocked).
    #[default]
    Remaining,
    /// All tasks in the current view including completed and dropped items.
    All,
}

impl ViewAvailabilityFilter {
    /// All filter modes in segmented-bar display order.
    pub const ALL: [Self; 4] = [Self::NextOnly, Self::Available, Self::Remaining, Self::All];

    /// Short Simplified Chinese segmented-control label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::NextOnly => "仅下一步",
            Self::Available => "仅可执行",
            Self::Remaining => "剩余",
            Self::All => "全部",
        }
    }

    /// Descriptive Simplified Chinese subtitle shown beneath the filter segmented bar.
    pub const fn description(self) -> &'static str {
        match self {
            Self::NextOnly => {
                "仅展示各项目或动作组当前的第一个可执行下一步，适合聚焦当下立即动手的唯一重点。"
            }
            Self::Available => {
                "仅展示当前可立即动手的任务，自动隐藏推迟未到期、项目已搁置与前序阻塞项。"
            }
            Self::Remaining => {
                "展示全部未完成且未放弃的任务，包含推迟未到期与等待前序动作的阻塞项。"
            }
            Self::All => "展示当前视图中的全部任务，包含已完成与已放弃的历史项。",
        }
    }

    /// Canonical wire string for persistence in `settings`.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::NextOnly => "next_only",
            Self::Available => "available",
            Self::Remaining => "remaining",
            Self::All => "all",
        }
    }

    /// Parses a persisted filter string (case-insensitive).
    pub fn from_str_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "next" | "next_only" | "nextonly" | "first_available" => Some(Self::NextOnly),
            "available" | "actionable" => Some(Self::Available),
            "remaining" | "incomplete" | "active" => Some(Self::Remaining),
            "all" | "everything" => Some(Self::All),
            _ => None,
        }
    }

    /// Converts a domain [`TaskViewFilter`] into the 4-level popover filter.
    pub const fn from_core(filter: TaskViewFilter) -> Self {
        match filter {
            TaskViewFilter::NextOnly => Self::NextOnly,
            TaskViewFilter::AvailableOnly => Self::Available,
            TaskViewFilter::Remaining => Self::Remaining,
            TaskViewFilter::All => Self::All,
        }
    }

    /// Converts this 4-level popover filter into a domain [`TaskViewFilter`].
    pub const fn to_core(self) -> TaskViewFilter {
        match self {
            Self::NextOnly => TaskViewFilter::NextOnly,
            Self::Available => TaskViewFilter::AvailableOnly,
            Self::Remaining => TaskViewFilter::Remaining,
            Self::All => TaskViewFilter::All,
        }
    }
}

/// In-memory UI state for the topbar "显示" popover panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DisplayOptionsState {
    /// Active 4-level availability filter (`仅下一步 | 仅可执行 | 剩余 | 全部`).
    pub filter: ViewAvailabilityFilter,
    /// Configured `due_soon_days` highlight window (`1..=365`, default `2`).
    pub due_soon_days: u32,
    /// Editable text buffer for custom due-soon days input.
    pub due_soon_text: String,
    /// Focus tracking flag for committing custom days on blur.
    pub due_soon_was_focused: bool,
    /// Unselected task row metadata field visibility configuration (`OPT-11`).
    pub row_fields: RowFieldVisibility,
    /// Built-in view task sorting mode (`OPT-11`).
    pub sort_mode: BuiltInSortMode,
}

impl Default for DisplayOptionsState {
    fn default() -> Self {
        Self::new(ViewAvailabilityFilter::Remaining, DEFAULT_DUE_SOON_DAYS)
    }
}

impl DisplayOptionsState {
    /// Creates a new [`DisplayOptionsState`] clamped to valid due-soon bounds.
    pub fn new(filter: ViewAvailabilityFilter, due_soon_days: u32) -> Self {
        let clamped = due_soon_days.clamp(DUE_SOON_MIN_DAYS, DUE_SOON_MAX_DAYS);
        Self {
            filter,
            due_soon_days: clamped,
            due_soon_text: clamped.to_string(),
            due_soon_was_focused: false,
            row_fields: RowFieldVisibility::default(),
            sort_mode: BuiltInSortMode::default(),
        }
    }

    /// Builder helper to initialize unselected-row metadata field visibility (`OPT-11`).
    pub const fn with_row_fields(mut self, row_fields: RowFieldVisibility) -> Self {
        self.row_fields = row_fields;
        self
    }

    /// Builder helper to initialize built-in view sort mode (`OPT-11`).
    pub const fn with_sort_mode(mut self, sort_mode: BuiltInSortMode) -> Self {
        self.sort_mode = sort_mode;
        self
    }

    /// Synchronizes state from persisted settings without interrupting an actively focused input.
    pub fn sync_from(&mut self, filter: ViewAvailabilityFilter, due_soon_days: u32) {
        self.filter = filter;
        let clamped = due_soon_days.clamp(DUE_SOON_MIN_DAYS, DUE_SOON_MAX_DAYS);
        self.due_soon_days = clamped;
        if !self.due_soon_was_focused {
            self.due_soon_text = clamped.to_string();
        }
    }

    /// Synchronizes `OPT-11` row field visibility and built-in sort mode from persisted settings.
    pub fn sync_display_preferences(
        &mut self,
        row_fields: RowFieldVisibility,
        sort_mode: BuiltInSortMode,
    ) {
        self.row_fields = row_fields;
        self.sort_mode = sort_mode;
    }

    /// Synchronizes all popover settings (filter, due-soon days, row fields, and sort mode).
    pub fn sync_all(
        &mut self,
        filter: ViewAvailabilityFilter,
        due_soon_days: u32,
        row_fields: RowFieldVisibility,
        sort_mode: BuiltInSortMode,
    ) {
        self.sync_from(filter, due_soon_days);
        self.sync_display_preferences(row_fields, sort_mode);
    }
}

/// Legacy deferred action emitted by [`render_display_options_panel`].
///
/// Preserved verbatim for backwards compatibility; callers integrating `OPT-11` row field
/// visibility and built-in view sorting should prefer [`render_display_options_panel_full`] and
/// [`DisplayOptionsAction`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayPanelAction {
    /// User switched the view availability filter (`F-56`).
    SetViewFilter(ViewAvailabilityFilter),
    /// User updated the "即将到期" highlight threshold in days (`F-80`).
    SetDueSoonDays(u32),
    /// Validation message for invalid custom due-soon day input.
    ReportValidationError(String),
}

/// Full deferred action set emitted by [`render_display_options_panel_full`], covering `F-56`
/// availability filter, `F-80` due-soon threshold, and `OPT-11` unselected-row fields & sorting.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DisplayOptionsAction {
    /// User switched the view availability filter (`F-56`).
    SetViewFilter(ViewAvailabilityFilter),
    /// User updated the "即将到期" highlight threshold in days (`F-80`).
    SetDueSoonDays(u32),
    /// User toggled unselected task row field visibility (`OPT-11`).
    SetRowFieldVisibility(RowFieldVisibility),
    /// User switched the built-in view sorting mode (`OPT-11`).
    SetBuiltInSortMode(BuiltInSortMode),
    /// Validation message for invalid custom due-soon day input.
    ReportValidationError(String),
}

impl DisplayOptionsAction {
    /// Projects this full action into a legacy [`DisplayPanelAction`] when applicable.
    pub fn into_legacy(self) -> Option<DisplayPanelAction> {
        match self {
            Self::SetViewFilter(filter) => Some(DisplayPanelAction::SetViewFilter(filter)),
            Self::SetDueSoonDays(days) => Some(DisplayPanelAction::SetDueSoonDays(days)),
            Self::ReportValidationError(msg) => {
                Some(DisplayPanelAction::ReportValidationError(msg))
            }
            Self::SetRowFieldVisibility(_) | Self::SetBuiltInSortMode(_) => None,
        }
    }
}

/// Parses a user-entered custom due-soon days string (`1..=365`).
pub fn parse_due_soon_days_input(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err(format!(
            "即将到期天数不能为空，请输入 {DUE_SOON_MIN_DAYS} 至 {DUE_SOON_MAX_DAYS} 的正整数。"
        ));
    }
    let parsed = trimmed.parse::<u32>().map_err(|_| {
        format!(
            "即将到期天数格式无效，请输入 {DUE_SOON_MIN_DAYS} 至 {DUE_SOON_MAX_DAYS} 的正整数。"
        )
    })?;
    if !(DUE_SOON_MIN_DAYS..=DUE_SOON_MAX_DAYS).contains(&parsed) {
        return Err(format!(
            "即将到期天数需在 {DUE_SOON_MIN_DAYS} 至 {DUE_SOON_MAX_DAYS} 之间。"
        ));
    }
    Ok(parsed)
}

/// Renders the topbar "显示" popover content: 4-level availability filter (`F-56`),
/// "即将到期" highlight threshold presets + custom stepper (`F-80`), unselected-row field
/// visibility checkboxes (`OPT-11`), and built-in sort mode selector (`OPT-11`).
///
/// Returns legacy [`DisplayPanelAction`] events while still updating `state.row_fields` and
/// `state.sort_mode` in place. Use [`render_display_options_panel_full`] to receive typed
/// [`DisplayOptionsAction`] events for all four sections.
pub fn render_display_options_panel(
    ui: &mut Ui<'_>,
    state: &mut DisplayOptionsState,
) -> Vec<DisplayPanelAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_display_options_panel_with_palette(ui, &palette, state)
}

/// Crate-internal helper reusing an already-resolved [`Palette`] (legacy action projection).
pub(crate) fn render_display_options_panel_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut DisplayOptionsState,
) -> Vec<DisplayPanelAction> {
    render_display_options_panel_full_with_palette(ui, palette, state)
        .into_iter()
        .filter_map(DisplayOptionsAction::into_legacy)
        .collect()
}

/// Renders the upgraded topbar "显示" popover content and emits full [`DisplayOptionsAction`]
/// events including `OPT-11` row field visibility and built-in view sort mode changes.
pub fn render_display_options_panel_full(
    ui: &mut Ui<'_>,
    state: &mut DisplayOptionsState,
) -> Vec<DisplayOptionsAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_display_options_panel_full_with_palette(ui, &palette, state)
}

/// Renders the upgraded topbar "显示" popover reusing an already-resolved [`Palette`].
pub fn render_display_options_panel_full_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut DisplayOptionsState,
) -> Vec<DisplayOptionsAction> {
    let mut actions = Vec::new();

    ui.column().w_fill().min_w(0).p(10).gap(9).children(|ui| {
        // Panel title row
        ui.row()
            .w_fill()
            .min_w(0)
            .justify_between()
            .items_center()
            .gap(8)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Eye)
                            .size(14)
                            .text_color(palette.toolbar_active_fg);
                        ui.text("显示选项")
                            .w_fill()
                            .text_size(13)
                            .font_semibold()
                            .text_color(palette.text_primary)
                            .truncate();
                    });
                ui.text(state.filter.label())
                    .text_size(11)
                    .font_medium()
                    .text_color(palette.toolbar_active_fg);
            });

        // Section 1: Availability 4-level filter (`仅下一步 | 仅可执行 | 剩余 | 全部`)
        ui.column().w_fill().min_w(0).gap(5).children(|ui| {
            ui.text("任务状态过滤")
                .w_fill()
                .text_size(12)
                .font_semibold()
                .text_color(palette.text_primary);

            if let Some(next_filter) =
                availability_filter_segmented_control(ui, palette, state.filter)
                && next_filter != state.filter
            {
                state.filter = next_filter;
                actions.push(DisplayOptionsAction::SetViewFilter(next_filter));
            }

            ui.column()
                .w_fill()
                .min_w(0)
                .px(8)
                .py(5)
                .bg(palette.inspector_pill_bg)
                .border(1, palette.inspector_border)
                .rounded(6)
                .children(|ui| {
                    ui.text(state.filter.description())
                        .w_fill()
                        .text_size(10.5)
                        .text_color(palette.text_secondary);
                });
        });

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // Section 2: Due-soon threshold presets (`1 天 | 2 天 | 3 天 | 7 天 | 14 天`) + custom
        ui.column().w_fill().min_w(0).gap(5).children(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.text("即将到期高亮阈值")
                        .w_fill()
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_primary)
                        .truncate();
                    ui.text(format!("未来 {} 天内", state.due_soon_days))
                        .text_size(11)
                        .font_semibold()
                        .text_color(palette.due_soon);
                });

            if let Some(preset_days) = due_soon_presets_bar(ui, palette, state.due_soon_days)
                && preset_days != state.due_soon_days
            {
                state.due_soon_days = preset_days;
                state.due_soon_text = preset_days.to_string();
                actions.push(DisplayOptionsAction::SetDueSoonDays(preset_days));
            }

            // Custom stepper + text input
            ui.row()
                .w_fill()
                .min_w(0)
                .gap(8)
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("自定义天数")
                        .w_fill()
                        .text_size(11)
                        .text_color(palette.text_secondary)
                        .truncate();

                    ui.row().gap(5).items_center().children(|ui| {
                        if mini_stepper_button(
                            ui,
                            palette,
                            IconName::Minus,
                            "减少即将到期天数",
                            "减少 1 天",
                            state.due_soon_days <= DUE_SOON_MIN_DAYS,
                        ) {
                            let next = (state.due_soon_days - 1).max(DUE_SOON_MIN_DAYS);
                            state.due_soon_days = next;
                            state.due_soon_text = next.to_string();
                            actions.push(DisplayOptionsAction::SetDueSoonDays(next));
                        }

                        let resp = ui
                            .text_input(&mut state.due_soon_text)
                            .small()
                            .w(54)
                            .placeholder("2")
                            .aria_label("即将到期自定义天数")
                            .response();
                        let blurred = state.due_soon_was_focused && !resp.focused();
                        state.due_soon_was_focused = resp.focused();

                        if resp.submitted() || blurred {
                            match parse_due_soon_days_input(&state.due_soon_text) {
                                Ok(parsed) => {
                                    state.due_soon_text = parsed.to_string();
                                    if parsed != state.due_soon_days {
                                        state.due_soon_days = parsed;
                                        actions.push(DisplayOptionsAction::SetDueSoonDays(parsed));
                                    }
                                }
                                Err(msg) => {
                                    state.due_soon_text = state.due_soon_days.to_string();
                                    actions.push(DisplayOptionsAction::ReportValidationError(msg));
                                }
                            }
                        }

                        if mini_stepper_button(
                            ui,
                            palette,
                            IconName::Plus,
                            "增加即将到期天数",
                            "增加 1 天",
                            state.due_soon_days >= DUE_SOON_MAX_DAYS,
                        ) {
                            let next = (state.due_soon_days + 1).min(DUE_SOON_MAX_DAYS);
                            state.due_soon_days = next;
                            state.due_soon_text = next.to_string();
                            actions.push(DisplayOptionsAction::SetDueSoonDays(next));
                        }

                        ui.text("天").text_size(11).text_color(palette.text_muted);
                    });
                });

            ui.text("截止日期落入此窗口的未终结任务将以暖琥珀色高亮提醒。")
                .w_fill()
                .text_size(10.5)
                .text_color(palette.text_muted);
        });

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // Section 3: Unselected task row display fields (`OPT-11`)
        ui.column().w_fill().min_w(0).gap(5).children(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.text("列表行显示字段")
                        .w_fill()
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_primary)
                        .truncate();
                    ui.text(format!(
                        "已开启 {} 项",
                        state.row_fields.active_field_count()
                    ))
                    .text_size(10.5)
                    .text_color(palette.text_muted);
                });

            if let Some(next_fields) =
                row_field_visibility_checkboxes(ui, palette, state.row_fields)
                && next_fields != state.row_fields
            {
                state.row_fields = next_fields;
                actions.push(DisplayOptionsAction::SetRowFieldVisibility(next_fields));
            }
        });

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // Section 4: Built-in view sorting mode (`OPT-11`)
        ui.column().w_fill().min_w(0).gap(5).children(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.text("列表排序方式")
                        .w_fill()
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_primary)
                        .truncate();
                    ui.text(state.sort_mode.label())
                        .text_size(11)
                        .font_medium()
                        .text_color(palette.toolbar_active_fg);
                });

            if let Some(next_sort) = sort_mode_selector_grid(ui, palette, state.sort_mode)
                && next_sort != state.sort_mode
            {
                state.sort_mode = next_sort;
                actions.push(DisplayOptionsAction::SetBuiltInSortMode(next_sort));
            }

            ui.text(state.sort_mode.description())
                .w_fill()
                .text_size(10.5)
                .text_color(palette.text_muted);
        });
    });

    actions
}

// ---------------------------------------------------------------------------
// 1B. Per-View Display Options, Fluid Two-Line Density & Project Grouping (`OPT-27`)
// ---------------------------------------------------------------------------

/// Semantic alias for the 4-level availability filter (`NextOnly | Available | Remaining | All`)
/// used inside [`ViewDisplayConfig`].
pub type VisibilityFilter = ViewAvailabilityFilter;

/// Returns `true` for cross-project built-in task list views (`Tags`, `Flagged`) where grouping
/// rows by owning project provides structured context (`OPT-27`).
pub const fn view_supports_group_by_project(view: BuiltInView) -> bool {
    matches!(view, BuiltInView::Tags | BuiltInView::Flagged)
}

/// Unselected task row layout density (`OPT-27`, aligned with OmniFocus 4 Fluid Outline).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum RowDensity {
    /// Default compact single-line unselected row (`紧凑单行`).
    #[default]
    CompactSingleLine,
    /// Fluid two-line unselected row: title on line 1 + secondary metadata chips on line 2 (`流体双行`).
    FluidTwoLine,
}

impl RowDensity {
    /// All row densities in segmented-control display order.
    pub const ALL: [Self; 2] = [Self::CompactSingleLine, Self::FluidTwoLine];

    /// Canonical wire string for SQLite `settings` persistence.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::CompactSingleLine => "compact",
            Self::FluidTwoLine => "fluid",
        }
    }

    /// Parses a persisted wire string lossily, defaulting to [`Self::CompactSingleLine`].
    pub fn from_persisted_lossy(raw: &str) -> Self {
        match raw.trim().to_ascii_lowercase().as_str() {
            "fluid" | "fluid_two_line" | "two_line" | "twoline" | "comfortable" => {
                Self::FluidTwoLine
            }
            _ => Self::CompactSingleLine,
        }
    }

    /// Concise Simplified Chinese label for segmented controls.
    pub const fn label(self) -> &'static str {
        match self {
            Self::CompactSingleLine => "紧凑单行",
            Self::FluidTwoLine => "流体双行",
        }
    }

    /// Descriptive Simplified Chinese explanation rendered beneath the density switcher.
    pub const fn description(self) -> &'static str {
        match self {
            Self::CompactSingleLine => "未选中任务单行紧凑排布，同屏浏览更多行动项。",
            Self::FluidTwoLine => {
                "未选中任务采用双行流体卡片：首行标题、次行展示项目/标签/时长/推迟芯片。"
            }
        }
    }

    /// Estimated logical height (in px) for an unselected task row in virtualized list layouts.
    pub const fn estimated_unselected_row_height(self) -> f32 {
        match self {
            Self::CompactSingleLine => 36.0,
            Self::FluidTwoLine => 56.0,
        }
    }
}

/// Complete per-view display configuration (`OPT-27`): availability filter, sort mode,
/// unselected-row metadata fields, row layout density, and optional cross-project grouping.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ViewDisplayConfig {
    /// Four-level availability filter (`NextOnly | Available | Remaining | All`).
    pub visibility_filter: VisibilityFilter,
    /// Built-in view ordering mode (`Manual | DueDateAsc | EstimatedDurationAsc | FlaggedFirst | TitleAsc`).
    pub sort_mode: BuiltInSortMode,
    /// Unselected task row metadata field visibility toggles.
    pub row_fields: RowFieldVisibility,
    /// Unselected task row density (`CompactSingleLine` vs `FluidTwoLine`).
    pub row_density: RowDensity,
    /// Group tasks by owning project in cross-project views (`Tags` / `Flagged`), placing
    /// unassigned tasks under「收件箱」.
    pub group_by_project: bool,
}

impl Default for ViewDisplayConfig {
    fn default() -> Self {
        Self::default_for_view(BuiltInView::Inbox)
    }
}

impl ViewDisplayConfig {
    /// Returns the curated default display configuration for `view`:
    /// - `Tags` defaults to [`VisibilityFilter::Available`] (focusing on actionable context items);
    /// - All other built-in views default to [`VisibilityFilter::Remaining`].
    pub fn default_for_view(view: BuiltInView) -> Self {
        let visibility_filter = match view {
            BuiltInView::Tags => VisibilityFilter::Available,
            BuiltInView::Inbox
            | BuiltInView::Projects
            | BuiltInView::Flagged
            | BuiltInView::Forecast
            | BuiltInView::Review
            | BuiltInView::Perspectives => VisibilityFilter::Remaining,
        };
        Self {
            visibility_filter,
            sort_mode: BuiltInSortMode::Manual,
            row_fields: RowFieldVisibility::default(),
            row_density: RowDensity::CompactSingleLine,
            group_by_project: false,
        }
    }

    /// Returns `true` if every field matches [`Self::default_for_view`].
    pub fn is_default_for_view(&self, view: BuiltInView) -> bool {
        *self == Self::default_for_view(view)
    }

    /// Returns `true` when project grouping should actively be applied for `view`.
    pub const fn effective_group_by_project(&self, view: BuiltInView) -> bool {
        self.group_by_project && view_supports_group_by_project(view)
    }

    /// Converts `visibility_filter` into `fovea_core::TaskViewFilter`.
    pub const fn to_core_filter(&self) -> TaskViewFilter {
        self.visibility_filter.to_core()
    }

    /// Serializes this single-view config into a compact comma-separated wire string.
    pub fn to_persisted_string(&self) -> String {
        const fn bit(val: bool) -> u8 {
            if val { 1 } else { 0 }
        }
        format!(
            "filter={},sort={},density={},group_project={},project_cross={},project_always={},tags={},duration={},defer={}",
            self.visibility_filter.as_str(),
            self.sort_mode.as_str(),
            self.row_density.as_str(),
            bit(self.group_by_project),
            bit(self.row_fields.show_project_in_cross_views),
            bit(self.row_fields.show_project_always),
            bit(self.row_fields.show_tags),
            bit(self.row_fields.show_estimated_minutes),
            bit(self.row_fields.show_defer_date),
        )
    }

    /// Lossily parses a comma-separated single-view config string over `baseline`.
    pub fn from_persisted_lossy(raw: &str, baseline: Self) -> Self {
        let mut out = baseline;
        for token in raw.split([',', ';']) {
            let trimmed = token.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((key, val)) = trimmed.split_once('=') else {
                continue;
            };
            let k = key.trim().to_ascii_lowercase();
            let v = val.trim();
            match k.as_str() {
                "filter" | "visibility_filter" => {
                    if let Some(parsed) = ViewAvailabilityFilter::from_str_loose(v) {
                        out.visibility_filter = parsed;
                    }
                }
                "sort" | "sort_mode" => {
                    out.sort_mode = BuiltInSortMode::from_persisted_lossy(v);
                }
                "density" | "row_density" => {
                    out.row_density = RowDensity::from_persisted_lossy(v);
                }
                "group_project" | "group_by_project" => {
                    if let Some(b) = parse_persisted_bool(v) {
                        out.group_by_project = b;
                    }
                }
                "project_cross" | "show_project_in_cross_views" => {
                    if let Some(b) = parse_persisted_bool(v) {
                        out.row_fields.show_project_in_cross_views = b;
                    }
                }
                "project_always" | "show_project_always" => {
                    if let Some(b) = parse_persisted_bool(v) {
                        out.row_fields.show_project_always = b;
                    }
                }
                "tags" | "show_tags" => {
                    if let Some(b) = parse_persisted_bool(v) {
                        out.row_fields.show_tags = b;
                    }
                }
                "duration" | "show_estimated_minutes" => {
                    if let Some(b) = parse_persisted_bool(v) {
                        out.row_fields.show_estimated_minutes = b;
                    }
                }
                "defer" | "show_defer_date" => {
                    if let Some(b) = parse_persisted_bool(v) {
                        out.row_fields.show_defer_date = b;
                    }
                }
                _ => {}
            }
        }
        out
    }
}

const fn view_wire_key(view: BuiltInView) -> &'static str {
    match view {
        BuiltInView::Inbox => "inbox",
        BuiltInView::Projects => "projects",
        BuiltInView::Tags => "tags",
        BuiltInView::Flagged => "flagged",
        BuiltInView::Forecast => "forecast",
        BuiltInView::Review => "review",
        BuiltInView::Perspectives => "perspectives",
    }
}

fn parse_view_wire_key(raw: &str) -> Option<BuiltInView> {
    match raw.trim().to_ascii_lowercase().as_str() {
        "inbox" => Some(BuiltInView::Inbox),
        "projects" | "project" => Some(BuiltInView::Projects),
        "tags" | "tag" => Some(BuiltInView::Tags),
        "flagged" | "flag" => Some(BuiltInView::Flagged),
        "forecast" => Some(BuiltInView::Forecast),
        "review" => Some(BuiltInView::Review),
        "perspectives" | "perspective" => Some(BuiltInView::Perspectives),
        _ => None,
    }
}

/// Multi-view display options store persisting an independent [`ViewDisplayConfig`] for each
/// built-in view (`Inbox`, `Projects`, `Tags`, `Flagged`, `Forecast`, `Review`) under
/// [`SETTING_PER_VIEW_DISPLAY_V1`] (`OPT-27`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerViewDisplayStore {
    configs: HashMap<BuiltInView, ViewDisplayConfig>,
}

impl Default for PerViewDisplayStore {
    fn default() -> Self {
        Self::new()
    }
}

impl PerViewDisplayStore {
    /// Creates a store initialized with built-in defaults for every view (`Tags` -> `Available`,
    /// others -> `Remaining`).
    pub fn new() -> Self {
        let mut configs = HashMap::with_capacity(BuiltInView::ALL.len());
        for view in BuiltInView::ALL {
            configs.insert(view, ViewDisplayConfig::default_for_view(view));
        }
        Self { configs }
    }

    /// Initializes every view from legacy global `OPT-11` settings (`SETTING_ROW_FIELD_VISIBILITY`,
    /// `SETTING_BUILTIN_SORT_MODE`) and an optional legacy filter for smooth zero-loss migration.
    pub fn from_legacy_globals(
        legacy_filter: Option<VisibilityFilter>,
        legacy_row_fields: Option<RowFieldVisibility>,
        legacy_sort_mode: Option<BuiltInSortMode>,
    ) -> Self {
        let mut store = Self::new();
        for view in BuiltInView::ALL {
            let mut cfg = ViewDisplayConfig::default_for_view(view);
            if let Some(filter) = legacy_filter {
                cfg.visibility_filter = filter;
            }
            if let Some(fields) = legacy_row_fields {
                cfg.row_fields = fields;
            }
            if let Some(sort) = legacy_sort_mode {
                cfg.sort_mode = sort;
            }
            store.configs.insert(view, cfg);
        }
        store
    }

    /// Returns the active [`ViewDisplayConfig`] for `view`.
    pub fn get(&self, view: BuiltInView) -> ViewDisplayConfig {
        self.configs
            .get(&view)
            .copied()
            .unwrap_or_else(|| ViewDisplayConfig::default_for_view(view))
    }

    /// Returns a mutable reference to `view`'s [`ViewDisplayConfig`].
    pub fn get_mut(&mut self, view: BuiltInView) -> &mut ViewDisplayConfig {
        self.configs
            .entry(view)
            .or_insert_with(|| ViewDisplayConfig::default_for_view(view))
    }

    /// Replaces `view`'s display config, returning `true` if the configuration changed.
    pub fn set(&mut self, view: BuiltInView, config: ViewDisplayConfig) -> bool {
        let prev = self.get(view);
        if prev == config {
            return false;
        }
        self.configs.insert(view, config);
        true
    }

    /// Resets `view` back to [`ViewDisplayConfig::default_for_view`] and returns the restored config.
    pub fn reset_view(&mut self, view: BuiltInView) -> ViewDisplayConfig {
        let def = ViewDisplayConfig::default_for_view(view);
        self.configs.insert(view, def);
        def
    }

    /// Returns `true` if `view` currently differs from its built-in default configuration.
    pub fn is_customized(&self, view: BuiltInView) -> bool {
        !self.get(view).is_default_for_view(view)
    }

    /// Serializes all per-view display configs deterministically (one `<view>:<fields>` line per view).
    pub fn to_persisted_string(&self) -> String {
        let mut lines = Vec::with_capacity(BuiltInView::ALL.len());
        for view in PER_VIEW_DISPLAY_VIEWS {
            let cfg = self.get(view);
            lines.push(format!(
                "{}:{}",
                view_wire_key(view),
                cfg.to_persisted_string()
            ));
        }
        if let Some(persp) = self.configs.get(&BuiltInView::Perspectives)
            && !persp.is_default_for_view(BuiltInView::Perspectives)
        {
            lines.push(format!(
                "{}:{}",
                view_wire_key(BuiltInView::Perspectives),
                persp.to_persisted_string()
            ));
        }
        lines.join("\n")
    }

    /// Lossily parses a persisted wire string produced by [`Self::to_persisted_string`],
    /// preserving defaults for any missing or corrupted view entries.
    pub fn from_persisted_lossy(raw: &str) -> Self {
        let mut store = Self::new();
        for line in raw.lines() {
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let Some((view_part, body)) = trimmed.split_once(':') else {
                continue;
            };
            let Some(view) = parse_view_wire_key(view_part) else {
                continue;
            };
            let baseline = ViewDisplayConfig::default_for_view(view);
            let parsed = ViewDisplayConfig::from_persisted_lossy(body, baseline);
            store.configs.insert(view, parsed);
        }
        store
    }

    /// Loads per-view display options from SQLite `settings` under [`SETTING_PER_VIEW_DISPLAY_V1`].
    ///
    /// **Smooth upgrade migration**: when [`SETTING_PER_VIEW_DISPLAY_V1`] has not yet been written,
    /// automatically reads existing legacy global settings ([`SETTING_ROW_FIELD_VISIBILITY`] and
    /// [`SETTING_BUILTIN_SORT_MODE`]) and applies them as the baseline for every view so zero user
    /// preferences are lost on upgrade.
    pub fn load_from_storage(storage: &Storage) -> CoreResult<Self> {
        if let Some(raw) = storage.get_setting_string(SETTING_PER_VIEW_DISPLAY_V1)?
            && !raw.trim().is_empty()
        {
            return Ok(Self::from_persisted_lossy(&raw));
        }

        let legacy_row_fields = storage
            .get_setting_string(SETTING_ROW_FIELD_VISIBILITY)?
            .map(|raw| RowFieldVisibility::from_persisted_lossy(&raw));
        let legacy_sort_mode = storage
            .get_setting_string(SETTING_BUILTIN_SORT_MODE)?
            .map(|raw| BuiltInSortMode::from_persisted_lossy(&raw));

        Ok(Self::from_legacy_globals(
            None,
            legacy_row_fields,
            legacy_sort_mode,
        ))
    }

    /// Persists all per-view display options to SQLite `settings` under
    /// [`SETTING_PER_VIEW_DISPLAY_V1`].
    pub fn save_to_storage(&self, storage: &mut Storage) -> CoreResult<()> {
        let wire = self.to_persisted_string();
        storage.set_setting_string(SETTING_PER_VIEW_DISPLAY_V1, &wire)
    }
}

/// Typed deferred action emitted by [`render_display_options_panel_per_view`] (`OPT-27`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum PerViewDisplayAction {
    /// Updated the per-view display options for `view`.
    UpdateViewConfig {
        view: BuiltInView,
        config: ViewDisplayConfig,
    },
    /// User clicked `[恢复默认]` to restore `view` back to its curated default config.
    ResetViewToDefault {
        view: BuiltInView,
        config: ViewDisplayConfig,
    },
    /// User updated the global "即将到期" highlight threshold in days (`F-80`).
    SetDueSoonDays(u32),
    /// Validation error message for invalid custom due-soon day input.
    ReportValidationError(String),
}

/// Renders the upgraded per-view topbar "显示" popover (`OPT-27`), deriving [`Palette`] from the
/// active CPUI theme.
///
/// Features:
/// - Header banner clearly displaying `"当前视图：<视图名>（独立保存）"` plus a compact top-right
///   `[恢复默认]` button;
/// - Four-level availability filter, due-soon highlight threshold, **row layout density**
///   (`紧凑单行 | 流体双行`), cross-project **group by project** toggle (in `Tags` / `Flagged`),
///   unselected-row field toggles, and built-in view sort mode selector.
pub fn render_display_options_panel_per_view(
    ui: &mut Ui<'_>,
    view: BuiltInView,
    config: &mut ViewDisplayConfig,
    due_soon_state: &mut DisplayOptionsState,
) -> Vec<PerViewDisplayAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_display_options_panel_per_view_with_palette(ui, &palette, view, config, due_soon_state)
}

/// Renders [`render_display_options_panel_per_view`] reusing an already-resolved [`Palette`].
pub fn render_display_options_panel_per_view_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    view: BuiltInView,
    config: &mut ViewDisplayConfig,
    due_soon_state: &mut DisplayOptionsState,
) -> Vec<PerViewDisplayAction> {
    let mut actions = Vec::new();
    let view_accent = view.accent_color(palette.is_dark);
    let view_banner_text = format!("当前视图：{}（独立保存）", view.label());
    let is_default = config.is_default_for_view(view);
    let mut config_changed = false;

    ui.column().w_fill().min_w(0).p(10).gap(9).children(|ui| {
        // Panel header: `"当前视图：<视图名>（独立保存）"` + compact `[恢复默认]` button
        ui.row()
            .w_fill()
            .min_w(0)
            .justify_between()
            .items_center()
            .gap(6)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .min_w(0)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        ui.icon(IconName::Eye).size(14).text_color(view_accent);
                        ui.text(&view_banner_text)
                            .w_fill()
                            .text_size(12.5)
                            .font_semibold()
                            .text_color(palette.text_primary)
                            .truncate();
                    });

                if compact_reset_default_button(ui, palette, view, is_default) {
                    let restored = ViewDisplayConfig::default_for_view(view);
                    *config = restored;
                    due_soon_state.filter = restored.visibility_filter;
                    due_soon_state.row_fields = restored.row_fields;
                    due_soon_state.sort_mode = restored.sort_mode;
                    actions.push(PerViewDisplayAction::ResetViewToDefault {
                        view,
                        config: restored,
                    });
                }
            });

        // Section 1: Availability 4-level filter (`仅下一步 | 仅可执行 | 剩余 | 全部`)
        ui.column().w_fill().min_w(0).gap(5).children(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.text("任务状态过滤")
                        .w_fill()
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_primary)
                        .truncate();
                    ui.text(config.visibility_filter.label())
                        .text_size(11)
                        .font_medium()
                        .text_color(palette.toolbar_active_fg);
                });

            if let Some(next_filter) =
                availability_filter_segmented_control(ui, palette, config.visibility_filter)
                && next_filter != config.visibility_filter
            {
                config.visibility_filter = next_filter;
                due_soon_state.filter = next_filter;
                config_changed = true;
            }

            ui.column()
                .w_fill()
                .min_w(0)
                .px(8)
                .py(5)
                .bg(palette.inspector_pill_bg)
                .border(1, palette.inspector_border)
                .rounded(6)
                .children(|ui| {
                    ui.text(config.visibility_filter.description())
                        .w_fill()
                        .text_size(10.5)
                        .text_color(palette.text_secondary);
                });
        });

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // Section 2: Row layout density (`紧凑单行 | 流体双行`) + cross-project grouping (`OPT-27`)
        ui.column().w_fill().min_w(0).gap(5).children(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.text("行布局密度")
                        .w_fill()
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_primary)
                        .truncate();
                    ui.text(config.row_density.label())
                        .text_size(11)
                        .font_medium()
                        .text_color(palette.toolbar_active_fg);
                });

            if let Some(next_density) =
                row_density_segmented_control(ui, palette, config.row_density)
                && next_density != config.row_density
            {
                config.row_density = next_density;
                config_changed = true;
            }

            ui.text(config.row_density.description())
                .w_fill()
                .text_size(10.5)
                .text_color(palette.text_muted);

            if view_supports_group_by_project(view)
                && field_checkbox_button(
                    ui,
                    palette,
                    "按所属项目分组",
                    "显示选项：按所属项目分组",
                    "开启后按所属项目分组展示标题栏，无项目任务归入「收件箱」分组",
                    config.group_by_project,
                    280.0,
                )
            {
                config.group_by_project = !config.group_by_project;
                config_changed = true;
            }
        });

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // Section 3: Unselected task row display fields
        ui.column().w_fill().min_w(0).gap(5).children(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.text("列表行显示字段")
                        .w_fill()
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_primary)
                        .truncate();
                    ui.text(format!(
                        "已开启 {} 项",
                        config.row_fields.active_field_count()
                    ))
                    .text_size(10.5)
                    .text_color(palette.text_muted);
                });

            if let Some(next_fields) =
                row_field_visibility_checkboxes(ui, palette, config.row_fields)
                && next_fields != config.row_fields
            {
                config.row_fields = next_fields;
                due_soon_state.row_fields = next_fields;
                config_changed = true;
            }
        });

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // Section 4: Built-in view sorting mode
        ui.column().w_fill().min_w(0).gap(5).children(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.text("列表排序方式")
                        .w_fill()
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_primary)
                        .truncate();
                    ui.text(config.sort_mode.label())
                        .text_size(11)
                        .font_medium()
                        .text_color(palette.toolbar_active_fg);
                });

            if let Some(next_sort) = sort_mode_selector_grid(ui, palette, config.sort_mode)
                && next_sort != config.sort_mode
            {
                config.sort_mode = next_sort;
                due_soon_state.sort_mode = next_sort;
                config_changed = true;
            }

            ui.text(config.sort_mode.description())
                .w_fill()
                .text_size(10.5)
                .text_color(palette.text_muted);
        });

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // Section 5: Global due-soon threshold presets (`F-80`)
        ui.column().w_fill().min_w(0).gap(5).children(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.text("即将到期高亮阈值")
                        .w_fill()
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_primary)
                        .truncate();
                    ui.text(format!("未来 {} 天内", due_soon_state.due_soon_days))
                        .text_size(11)
                        .font_semibold()
                        .text_color(palette.due_soon);
                });

            if let Some(preset_days) =
                due_soon_presets_bar(ui, palette, due_soon_state.due_soon_days)
                && preset_days != due_soon_state.due_soon_days
            {
                due_soon_state.due_soon_days = preset_days;
                due_soon_state.due_soon_text = preset_days.to_string();
                actions.push(PerViewDisplayAction::SetDueSoonDays(preset_days));
            }

            ui.row()
                .w_fill()
                .min_w(0)
                .gap(8)
                .items_center()
                .justify_between()
                .children(|ui| {
                    ui.text("自定义天数")
                        .w_fill()
                        .text_size(11)
                        .text_color(palette.text_secondary)
                        .truncate();

                    ui.row().gap(5).items_center().children(|ui| {
                        if mini_stepper_button(
                            ui,
                            palette,
                            IconName::Minus,
                            "减少即将到期天数",
                            "减少 1 天",
                            due_soon_state.due_soon_days <= DUE_SOON_MIN_DAYS,
                        ) {
                            let next = (due_soon_state.due_soon_days - 1).max(DUE_SOON_MIN_DAYS);
                            due_soon_state.due_soon_days = next;
                            due_soon_state.due_soon_text = next.to_string();
                            actions.push(PerViewDisplayAction::SetDueSoonDays(next));
                        }

                        let resp = ui
                            .text_input(&mut due_soon_state.due_soon_text)
                            .small()
                            .w(54)
                            .placeholder("2")
                            .aria_label("即将到期自定义天数")
                            .response();
                        let blurred = due_soon_state.due_soon_was_focused && !resp.focused();
                        due_soon_state.due_soon_was_focused = resp.focused();

                        if resp.submitted() || blurred {
                            match parse_due_soon_days_input(&due_soon_state.due_soon_text) {
                                Ok(parsed) => {
                                    due_soon_state.due_soon_text = parsed.to_string();
                                    if parsed != due_soon_state.due_soon_days {
                                        due_soon_state.due_soon_days = parsed;
                                        actions.push(PerViewDisplayAction::SetDueSoonDays(parsed));
                                    }
                                }
                                Err(msg) => {
                                    due_soon_state.due_soon_text =
                                        due_soon_state.due_soon_days.to_string();
                                    actions.push(PerViewDisplayAction::ReportValidationError(msg));
                                }
                            }
                        }

                        if mini_stepper_button(
                            ui,
                            palette,
                            IconName::Plus,
                            "增加即将到期天数",
                            "增加 1 天",
                            due_soon_state.due_soon_days >= DUE_SOON_MAX_DAYS,
                        ) {
                            let next = (due_soon_state.due_soon_days + 1).min(DUE_SOON_MAX_DAYS);
                            due_soon_state.due_soon_days = next;
                            due_soon_state.due_soon_text = next.to_string();
                            actions.push(PerViewDisplayAction::SetDueSoonDays(next));
                        }

                        ui.text("天").text_size(11).text_color(palette.text_muted);
                    });
                });
        });
    });

    if config_changed {
        actions.push(PerViewDisplayAction::UpdateViewConfig {
            view,
            config: *config,
        });
    }

    actions
}

/// Renders the secondary metadata chip line of an unselected task row in
/// [`RowDensity::FluidTwoLine`] mode (`OPT-27`), deriving [`Palette`] from the active theme.
///
/// Returns `true` if any metadata chip was clicked so the surrounding row can bubble selection.
pub fn render_fluid_two_line_secondary_row(
    ui: &mut Ui<'_>,
    item: &TaskItemView,
    visibility: RowFieldVisibility,
    is_cross_project_view: bool,
    reference_year: i32,
    indent_px: f32,
) -> bool {
    let palette = Palette::from_theme(&ui.theme());
    render_fluid_two_line_secondary_row_with_palette(
        ui,
        &palette,
        item,
        visibility,
        is_cross_project_view,
        reference_year,
        indent_px,
    )
}

/// Renders the indented secondary metadata line for [`RowDensity::FluidTwoLine`] unselected rows,
/// combining compact project/tag/duration/defer chips, optional effective planned date, and an
/// optional first-line note hint. Returns `true` if any chip or hint was clicked.
#[allow(clippy::too_many_arguments)]
pub fn render_fluid_two_line_secondary_row_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    item: &TaskItemView,
    visibility: RowFieldVisibility,
    is_cross_project_view: bool,
    reference_year: i32,
    indent_px: f32,
) -> bool {
    render_fluid_two_line_secondary_row_with_palette_and_defaults(
        ui,
        palette,
        item,
        visibility,
        is_cross_project_view,
        reference_year,
        indent_px,
        DefaultTimes::FACTORY,
    )
}

/// Renders the indented secondary metadata line for [`RowDensity::FluidTwoLine`] unselected rows,
/// folding the user's configured [`DefaultTimes`].
#[allow(clippy::too_many_arguments)]
pub fn render_fluid_two_line_secondary_row_with_palette_and_defaults(
    ui: &mut Ui<'_>,
    palette: &Palette,
    item: &TaskItemView,
    visibility: RowFieldVisibility,
    is_cross_project_view: bool,
    reference_year: i32,
    indent_px: f32,
    default_times: DefaultTimes,
) -> bool {
    let plan = compute_unselected_row_meta_chips_with_defaults(
        item,
        visibility,
        is_cross_project_view,
        reference_year,
        default_times,
    );
    let planned_label = item.effective.effective_planned_at.as_ref().map(|planned| {
        format!(
            "计划 {}",
            format_compact_schedule_for_kind(
                planned,
                ScheduleKind::Planned,
                default_times,
                reference_year
            )
        )
    });
    let note_hint = first_note_line(item.task.note.as_deref());

    if plan.is_empty() && planned_label.is_none() && note_hint.is_none() {
        return false;
    }

    let mut clicked = false;
    ui.row()
        .w_fill()
        .min_w(0)
        .pl(indent_px.max(0.0))
        .pt(2)
        .gap(5)
        .items_center()
        .children(|ui| {
            if !plan.is_empty() {
                clicked |= render_unselected_row_meta_chips_with_palette_and_defaults(
                    ui,
                    palette,
                    item,
                    visibility,
                    is_cross_project_view,
                    reference_year,
                    default_times,
                );
            }

            if let Some(planned_text) = &planned_label {
                let fg = if palette.is_dark {
                    Color::hex(0x34D399)
                } else {
                    Color::hex(0x059669)
                };
                let bg = fg.alpha(if palette.is_dark { 0.16 } else { 0.10 });
                let border = fg.alpha(if palette.is_dark { 0.36 } else { 0.26 });
                let tip = format!("生效计划日期：{planned_text}");
                clicked |= compact_meta_chip(
                    ui,
                    Some(IconName::Calendar),
                    planned_text,
                    None,
                    fg,
                    bg,
                    border,
                    &tip,
                );
            }

            if let Some(note_line) = note_hint {
                let (_, resp) = ui
                    .row()
                    .w_fill()
                    .min_w(0)
                    .gap(3)
                    .items_center()
                    .children_with_response(|ui| {
                        ui.icon(IconName::FileText)
                            .size(10)
                            .text_color(palette.text_muted);
                        ui.text(note_line)
                            .w_fill()
                            .text_size(10.5)
                            .text_color(palette.text_muted)
                            .truncate();
                    });
                clicked |= resp.clicked();
            }
        });

    clicked
}

/// Renders a complete standalone two-line Fluid Outline unselected task row body (line 1: title +
/// optional due date; line 2: indented metadata chips via
/// [`render_fluid_two_line_secondary_row_with_palette`]).
///
/// Useful both for host stage wiring and direct headless `cpui::Offscreen` verification.
#[allow(clippy::too_many_arguments)]
pub fn render_unselected_fluid_two_line_row_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    item: &TaskItemView,
    visibility: RowFieldVisibility,
    is_cross_project_view: bool,
    reference_year: i32,
) -> bool {
    render_unselected_fluid_two_line_row_with_palette_and_defaults(
        ui,
        palette,
        item,
        visibility,
        is_cross_project_view,
        reference_year,
        DefaultTimes::FACTORY,
    )
}

/// Renders a complete standalone two-line Fluid Outline unselected task row body, folding the
/// user's configured [`DefaultTimes`].
#[allow(clippy::too_many_arguments)]
pub fn render_unselected_fluid_two_line_row_with_palette_and_defaults(
    ui: &mut Ui<'_>,
    palette: &Palette,
    item: &TaskItemView,
    visibility: RowFieldVisibility,
    is_cross_project_view: bool,
    reference_year: i32,
    default_times: DefaultTimes,
) -> bool {
    let due_label = item.effective.effective_due_at.as_ref().map(|due| {
        format_compact_schedule_for_kind(due, ScheduleKind::Due, default_times, reference_year)
    });

    let (chip_clicked, row_resp) = ui
        .column()
        .w_fill()
        .min_w(0)
        .px(12)
        .py(7)
        .gap(3)
        .rounded(8)
        .hover(|s| s.bg(palette.row_hover))
        .children_with_response(|ui| {
            // Line 1: title + trailing due date
            ui.row()
                .w_fill()
                .min_w(0)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.text(&item.task.title)
                        .w_fill()
                        .text_size(13.5)
                        .font_medium()
                        .text_color(palette.text_primary)
                        .truncate();
                    if let Some(due) = &due_label {
                        ui.text(due).text_size(11).text_color(palette.text_muted);
                    }
                });

            // Line 2: metadata chips
            render_fluid_two_line_secondary_row_with_palette_and_defaults(
                ui,
                palette,
                item,
                visibility,
                is_cross_project_view,
                reference_year,
                0.0,
                default_times,
            )
        });

    chip_clicked || row_resp.clicked()
}

/// Returns the deterministic collapse/UI group key for an owning project (`Some(id)` ->
/// `"project:<uuid>"`, `None` -> [`INBOX_PROJECT_GROUP_KEY`]).
pub fn project_group_key(project_id: Option<Uuid>) -> String {
    match project_id {
        Some(id) => format!("project:{id}"),
        None => INBOX_PROJECT_GROUP_KEY.to_string(),
    }
}

/// Group header metadata emitted by [`group_tasks_by_project`] (`OPT-27`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectTaskGroupHeader {
    /// Owning project UUID, or `None` for the「收件箱」group.
    pub project_id: Option<Uuid>,
    /// Deterministic group key (`"project:<uuid>"` or `"inbox"`) for collapse state and CPUI keying.
    pub group_key: String,
    /// Display title (project title, or `"收件箱"` when `project_id` is `None`).
    pub title: String,
    /// Total number of tasks belonging to this group.
    pub task_count: usize,
}

/// Flattened virtualized list row produced by [`group_tasks_by_project`] (`OPT-27`).
#[derive(Debug, Clone)]
pub enum GroupedTaskListRow {
    /// Collapsible project (or「收件箱」) section header.
    GroupHeader(ProjectTaskGroupHeader),
    /// Task belonging to `group_key`.
    Task {
        group_key: String,
        item: Box<TaskItemView>,
    },
}

/// Groups a slice of tasks by their owning project into a flat virtualized row stream (`OPT-27`).
///
/// - Tasks with `project_id == Some(pid)` are grouped under their project title (falling back to
///   `"未命名项目"` if `project_title` is absent).
/// - Tasks with `project_id == None` are grouped under「收件箱」(`group_key = "inbox"`), placed
///   after named project groups.
/// - When `project_order` is supplied, named project groups follow that explicit outline order
///   before any remaining projects in first-seen order; tasks within each group preserve their
///   input order (respecting any prior [`sort_builtin_task_items`] pass).
/// - Groups whose `group_key` is present in `collapsed_groups` emit only their
///   [`GroupedTaskListRow::GroupHeader`] and hide their child task rows.
pub fn group_tasks_by_project(
    items: &[TaskItemView],
    project_order: Option<&[Uuid]>,
    collapsed_groups: &HashSet<String>,
) -> Vec<GroupedTaskListRow> {
    if items.is_empty() {
        return Vec::new();
    }

    let mut project_buckets: HashMap<Uuid, (String, Vec<TaskItemView>)> = HashMap::new();
    let mut first_seen_projects: Vec<Uuid> = Vec::new();
    let mut inbox_tasks: Vec<TaskItemView> = Vec::new();

    for item in items {
        match item.task.project_id {
            Some(pid) => {
                let title = item
                    .project_title
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .unwrap_or("未命名项目");
                match project_buckets.get_mut(&pid) {
                    Some((_, bucket)) => bucket.push(item.clone()),
                    None => {
                        first_seen_projects.push(pid);
                        project_buckets.insert(pid, (title.to_string(), vec![item.clone()]));
                    }
                }
            }
            None => inbox_tasks.push(item.clone()),
        }
    }

    let mut ordered_project_ids: Vec<Uuid> = Vec::with_capacity(first_seen_projects.len());
    let mut emitted_projects: HashSet<Uuid> = HashSet::with_capacity(first_seen_projects.len());
    if let Some(preferred) = project_order {
        for &pid in preferred {
            if project_buckets.contains_key(&pid) && emitted_projects.insert(pid) {
                ordered_project_ids.push(pid);
            }
        }
    }
    for pid in first_seen_projects {
        if emitted_projects.insert(pid) {
            ordered_project_ids.push(pid);
        }
    }

    let mut flat = Vec::with_capacity(items.len() + ordered_project_ids.len() + 1);

    for pid in ordered_project_ids {
        let Some((title, tasks)) = project_buckets.remove(&pid) else {
            continue;
        };
        let group_key = project_group_key(Some(pid));
        let collapsed = collapsed_groups.contains(&group_key);
        flat.push(GroupedTaskListRow::GroupHeader(ProjectTaskGroupHeader {
            project_id: Some(pid),
            group_key: group_key.clone(),
            title,
            task_count: tasks.len(),
        }));
        if !collapsed {
            for item in tasks {
                flat.push(GroupedTaskListRow::Task {
                    group_key: group_key.clone(),
                    item: Box::new(item),
                });
            }
        }
    }

    if !inbox_tasks.is_empty() {
        let group_key = project_group_key(None);
        let collapsed = collapsed_groups.contains(&group_key);
        flat.push(GroupedTaskListRow::GroupHeader(ProjectTaskGroupHeader {
            project_id: None,
            group_key: group_key.clone(),
            title: "收件箱".to_string(),
            task_count: inbox_tasks.len(),
        }));
        if !collapsed {
            for item in inbox_tasks {
                flat.push(GroupedTaskListRow::Task {
                    group_key: group_key.clone(),
                    item: Box::new(item),
                });
            }
        }
    }

    flat
}

/// Renders a collapsible project (or「收件箱」) section header row for cross-project grouped lists
/// (`OPT-27`). Returns `true` when clicked to toggle collapse state.
pub fn render_project_group_header(
    ui: &mut Ui<'_>,
    palette: &Palette,
    header: &ProjectTaskGroupHeader,
    collapsed: bool,
) -> bool {
    let is_inbox = header.project_id.is_none();
    let accent = if is_inbox {
        if palette.is_dark {
            Color::hex(0x7C88E8)
        } else {
            COLOR_INBOX
        }
    } else if palette.is_dark {
        Color::hex(0x53A8FF)
    } else {
        COLOR_PROJECTS
    };
    let icon = if is_inbox {
        IconName::Inbox
    } else {
        IconName::Folder
    };
    let aria = format!("折叠或展开项目分组：{}", header.title);
    let count_text = format!("{} 项", header.task_count);

    let (chevron_clicked, resp) = ui
        .row()
        .w_fill()
        .px(10)
        .pt(8)
        .pb(5)
        .gap(6)
        .items_center()
        .rounded(6)
        .hover(|h| h.bg(palette.row_hover))
        .children_with_response(|ui| {
            let chev = ui.key(("proj_group_chev", &header.group_key), |ui| {
                chevron_toggle_button(ui, palette, collapsed, &aria)
            });
            ui.icon(icon).size(13).text_color(accent);
            ui.text(&header.title)
                .text_size(12.5)
                .font_semibold()
                .text_color(palette.text_primary)
                .truncate();
            ui.row()
                .px(6)
                .py(1)
                .bg(accent.alpha(if palette.is_dark { 0.20 } else { 0.11 }))
                .rounded(999)
                .children(|ui| {
                    ui.text(&count_text)
                        .text_size(10)
                        .font_medium()
                        .text_color(accent);
                });
            ui.spacer();
            chev
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &resp,
        if collapsed {
            format!("点击展开「{}」（{} 项）", header.title, header.task_count)
        } else {
            format!("点击折叠「{}」", header.title)
        },
    );
    chevron_clicked || resp.clicked()
}

// ---------------------------------------------------------------------------
// 2. Project Type (`F-22`) & Auto-Complete (`F-24`) Inspector Card
// ---------------------------------------------------------------------------

/// UI state for a project's execution ordering (`F-22`) and auto-complete switch (`F-24`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProjectExecutionState {
    pub project_type: ProjectType,
    pub completed_by_children: bool,
}

impl Default for ProjectExecutionState {
    fn default() -> Self {
        Self {
            project_type: ProjectType::Parallel,
            completed_by_children: false,
        }
    }
}

impl ProjectExecutionState {
    /// Returns whether auto-completion is effectively active.
    ///
    /// Per `F-24`, `ProjectType::SingleActions` never auto-completes even if
    /// `completed_by_children` was previously enabled.
    pub const fn effective_auto_complete(&self) -> bool {
        self.completed_by_children && !matches!(self.project_type, ProjectType::SingleActions)
    }

    /// Returns `true` when the auto-complete toggle must be disabled.
    pub const fn auto_complete_disabled(&self) -> bool {
        matches!(self.project_type, ProjectType::SingleActions)
    }
}

/// Deferred action emitted by [`render_project_execution_card`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ProjectExecutionAction {
    /// User changed the project execution type (`F-22`).
    SetProjectType(ProjectType),
    /// User toggled "完成最后一个动作时自动完成项目" (`F-24`).
    SetCompletedByChildren(bool),
}

/// Concise Simplified Chinese label for [`ProjectType`] inside the execution card.
pub const fn project_execution_type_label(ty: ProjectType) -> &'static str {
    match ty {
        ProjectType::Parallel => "并行项目",
        ProjectType::Sequential => "顺序项目",
        ProjectType::SingleActions => "单项列表",
    }
}

/// Semantic explanation for [`ProjectType`] displayed beneath the 3-state selector.
pub const fn project_execution_type_hint(ty: ProjectType) -> &'static str {
    match ty {
        ProjectType::Parallel => "并行项目：项目内所有未阻塞的子动作可同时推进。",
        ProjectType::Sequential => {
            "顺序项目：仅首个未完成且未放弃的子动作可执行，后续动作自动排队等待。"
        }
        ProjectType::SingleActions => {
            "单项列表：汇集彼此独立的零散行动，所有可执行任务均视为「下一步」。"
        }
    }
}

/// Renders the OmniFocus 4-styled white rounded card for Project Type (`F-22`) and
/// Project Auto-Complete (`F-24`), automatically disabling auto-complete for `SingleActions`.
pub fn render_project_execution_card(
    ui: &mut Ui<'_>,
    state: &mut ProjectExecutionState,
) -> Vec<ProjectExecutionAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_project_execution_card_with_palette(ui, &palette, state)
}

/// Crate-internal helper reusing an already-resolved [`Palette`].
pub(crate) fn render_project_execution_card_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut ProjectExecutionState,
) -> Vec<ProjectExecutionAction> {
    let mut actions = Vec::new();
    let accent = if palette.is_dark {
        Color::hex(0x53A8FF)
    } else {
        COLOR_PROJECTS
    };

    ui.column()
        .w_fill()
        .min_w(0)
        .p(8)
        .gap(6)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            // Header row
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    let type_icon = match state.project_type {
                        ProjectType::Parallel => IconName::List,
                        ProjectType::Sequential => IconName::ListOrdered,
                        ProjectType::SingleActions => IconName::Layers,
                    };
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .gap(5)
                        .items_center()
                        .children(|ui| {
                            ui.icon(type_icon).size(13).text_color(accent);
                            ui.text("项目执行方式")
                                .w_fill()
                                .text_size(13)
                                .font_semibold()
                                .text_color(palette.text_primary)
                                .truncate();
                        });
                    ui.text(project_execution_type_label(state.project_type))
                        .text_size(11)
                        .font_medium()
                        .text_color(accent);
                });

            // 3-state Project Type segmented bar: `并行项目 | 顺序项目 | 单项列表`
            if let Some(next_type) = project_type_selector_bar(ui, palette, state.project_type)
                && next_type != state.project_type
            {
                state.project_type = next_type;
                actions.push(ProjectExecutionAction::SetProjectType(next_type));
            }

            // Semantic explanation
            ui.text(project_execution_type_hint(state.project_type))
                .w_fill()
                .text_size(11)
                .text_color(palette.text_muted);

            ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

            // F-24 Auto-complete toggle (disabled for SingleActions)
            let disabled = state.auto_complete_disabled();
            let effective_on = state.effective_auto_complete();
            let subtitle = if disabled {
                "单项列表不自动完成，已自动禁用此开关"
            } else if effective_on {
                "最后一个动作完成后，项目将自动标记为已完成"
            } else {
                "所有动作完成后仍保留项目进行中，待回顾时手动收尾"
            };

            if auto_complete_switch_row(ui, palette, accent, effective_on, disabled, subtitle) {
                let next_val = !state.completed_by_children;
                state.completed_by_children = next_val;
                actions.push(ProjectExecutionAction::SetCompletedByChildren(next_val));
            }
        });

    actions
}

// ---------------------------------------------------------------------------
// 3. Action-Group (Subtask) Control Bar (`F-12`)
// ---------------------------------------------------------------------------

/// UI state for the subtask / action-group control bar (`F-12`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SubtaskControlState {
    /// Child execution ordering when this task acts as an action group.
    pub order_mode: OrderMode,
    /// Number of direct non-deleted child subtasks.
    pub child_count: usize,
    /// Whether this task can be indented beneath its preceding sibling (`Ctrl+]` / `⌘]`).
    pub can_indent: bool,
    /// Whether this task currently has a parent task and can be promoted (`Ctrl+[` / `⌘[`).
    pub can_outdent: bool,
}

/// Deferred action emitted by [`render_subtask_control_bar`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum SubtaskControlAction {
    /// Switch child ordering mode between parallel and sequential (`F-12`).
    SetOrderMode(OrderMode),
    /// Create a new subtask beneath the current task.
    AddSubtask,
    /// Indent the current task as a child of its preceding sibling (`Ctrl+]` / `⌘]`).
    IndentTask,
    /// Outdent (promote) the current task one level up (`Ctrl+[` / `⌘[`).
    OutdentTask,
}

/// Renders the Action Group (Subtask) control card: `并行子任务 | 顺序子任务` segmented control
/// plus quick action buttons (`+ 添加子动作`, `缩进为子动作`, `提升层级`) whose tooltips name the
/// keymap's keys.
pub fn render_subtask_control_bar(
    ui: &mut Ui<'_>,
    state: &mut SubtaskControlState,
) -> Vec<SubtaskControlAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_subtask_control_bar_with_palette(ui, &palette, state)
}

/// Crate-internal helper reusing an already-resolved [`Palette`].
pub(crate) fn render_subtask_control_bar_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut SubtaskControlState,
) -> Vec<SubtaskControlAction> {
    let mut actions = Vec::new();
    let accent = if palette.is_dark {
        Color::hex(0x9E77ED)
    } else {
        COLOR_TAGS
    };

    ui.column()
        .w_fill()
        .min_w(0)
        .p(10)
        .gap(8)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            // Header row
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.row()
                        .w_fill()
                        .min_w(0)
                        .gap(5)
                        .items_center()
                        .children(|ui| {
                            ui.icon(IconName::ListTree).size(13).text_color(accent);
                            ui.text("行动组与子动作")
                                .w_fill()
                                .text_size(13)
                                .font_semibold()
                                .text_color(palette.text_primary)
                                .truncate();
                        });
                    let count_label = if state.child_count == 0 {
                        "无子动作".to_string()
                    } else {
                        format!("{} 个子动作", state.child_count)
                    };
                    ui.text(&count_label)
                        .text_size(11)
                        .text_color(palette.text_muted);
                });

            // 2-state subtask order selector: `并行子任务 | 顺序子任务`
            if let Some(next_mode) = subtask_order_segmented_control(ui, palette, state.order_mode)
                && next_mode != state.order_mode
            {
                state.order_mode = next_mode;
                actions.push(SubtaskControlAction::SetOrderMode(next_mode));
            }

            let order_hint = match state.order_mode {
                OrderMode::Parallel => "并行子任务：所有未阻塞的子动作可同时执行。",
                OrderMode::Sequential => {
                    "顺序子任务：仅首个未完成且未放弃的子动作可执行，完成后解锁下一项。"
                }
            };
            ui.text(order_hint)
                .w_fill()
                .text_size(11)
                .text_color(palette.text_muted);

            // Tooltips name the keymap's live keys (`Tab` itself moves focus between widgets).
            let key_hint = |ui: &Ui<'_>, command: AppCommand| {
                ui.key_for(command)
                    .map(|key| format!(" ({key})"))
                    .unwrap_or_default()
            };
            let add_tip = format!(
                "在当前任务下新建一条子动作（使其成为行动组）{}",
                key_hint(ui, AppCommand::AddSubtask)
            );
            let indent_tip = if state.can_indent {
                format!(
                    "缩进为上一条同级任务的子动作{}",
                    key_hint(ui, AppCommand::IndentTask)
                )
            } else {
                "当前任务无前序同级任务或已达最大层级深度".to_string()
            };
            let outdent_tip = if state.can_outdent {
                format!(
                    "将当前子动作提升一级{}",
                    key_hint(ui, AppCommand::OutdentTask)
                )
            } else {
                "当前任务已位于顶层，无法继续提升".to_string()
            };

            // Quick add-subtask button
            if hierarchy_action_button(
                ui,
                palette,
                IconName::Plus,
                "+ 添加子动作",
                "添加子动作",
                &add_tip,
                false,
                true,
                accent,
            ) {
                actions.push(SubtaskControlAction::AddSubtask);
            }

            // Indent & outdent buttons
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                if hierarchy_action_button(
                    ui,
                    palette,
                    IconName::Indent,
                    "缩进为子动作",
                    "缩进为子动作",
                    &indent_tip,
                    !state.can_indent,
                    false,
                    accent,
                ) {
                    actions.push(SubtaskControlAction::IndentTask);
                }

                if hierarchy_action_button(
                    ui,
                    palette,
                    IconName::Outdent,
                    "提升层级",
                    "提升层级",
                    &outdent_tip,
                    !state.can_outdent,
                    false,
                    accent,
                ) {
                    actions.push(SubtaskControlAction::OutdentTask);
                }
            });
        });

    actions
}

// ---------------------------------------------------------------------------
// 4. Main-Stage Availability / Blocking Visual Badges
// ---------------------------------------------------------------------------

/// Visual availability or blocking state badge rendered on main-stage task rows.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum AvailabilityBadgeKind {
    /// Actionable "next action" (`下一步`).
    NextAction,
    /// Blocked by a future effective defer date (`推迟至 MM/DD`).
    DeferredUntil(String),
    /// Blocked by an earlier unfinished sibling in a sequential project or action group (`等待前序动作`).
    WaitingOnPreceding,
    /// Blocked because its owning project is on hold (`项目已搁置`).
    ProjectOnHold,
    /// Blocked because an attached tag (or ancestor tag) is on hold (`标签已搁置`).
    TagOnHold,
    /// Container parent task blocked while unfinished subtasks remain (`行动组 · N 项`).
    ActionGroupContainer { remaining_children: usize },
}

impl AvailabilityBadgeKind {
    /// Constructs a [`Self::DeferredUntil`] badge formatted as `MM/DD` from a floating local
    /// schedule timestamp.
    pub fn deferred_from_schedule(defer_at: &FloatingLocalDateTime) -> Self {
        let naive = defer_at.to_naive();
        Self::DeferredUntil(format!("{:02}/{:02}", naive.month(), naive.day()))
    }
}

/// Formats the concise Simplified Chinese text shown inside [`render_availability_badge`].
pub fn format_availability_badge_label(kind: &AvailabilityBadgeKind) -> String {
    match kind {
        AvailabilityBadgeKind::NextAction => "下一步".to_string(),
        AvailabilityBadgeKind::DeferredUntil(date) => format!("推迟至 {date}"),
        AvailabilityBadgeKind::WaitingOnPreceding => "等待前序动作".to_string(),
        AvailabilityBadgeKind::ProjectOnHold => "项目已搁置".to_string(),
        AvailabilityBadgeKind::TagOnHold => "标签已搁置".to_string(),
        AvailabilityBadgeKind::ActionGroupContainer { remaining_children } => {
            format!("行动组 · {remaining_children} 项")
        }
    }
}

/// Renders a compact, high-contrast status badge on main-stage task rows clearly distinguishing
/// `下一步`, `推迟至 MM/DD`, `等待前序动作`, `项目已搁置`, and `行动组 · N 项`.
///
/// Returns `true` if clicked so surrounding task row selection stays seamless.
pub fn render_availability_badge(
    ui: &mut Ui<'_>,
    kind: &AvailabilityBadgeKind,
    selected: bool,
) -> bool {
    let palette = Palette::from_theme(&ui.theme());
    render_availability_badge_with_palette(ui, &palette, kind, selected)
}

/// Crate-internal helper reusing an already-resolved [`Palette`].
pub(crate) fn render_availability_badge_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    kind: &AvailabilityBadgeKind,
    selected: bool,
) -> bool {
    let label = format_availability_badge_label(kind);
    let (icon, fg, bg, border, tooltip) = match kind {
        AvailabilityBadgeKind::NextAction => {
            let fg = if palette.is_dark {
                Color::hex(0x4ADE80)
            } else {
                Color::hex(0x15803D)
            };
            let bg = fg.alpha(if selected {
                if palette.is_dark { 0.24 } else { 0.16 }
            } else if palette.is_dark {
                0.16
            } else {
                0.11
            });
            let border = fg.alpha(if palette.is_dark { 0.45 } else { 0.34 });
            (IconName::Play, fg, bg, border, "下一步动作：当前可立即执行")
        }
        AvailabilityBadgeKind::DeferredUntil(_) => {
            let fg = if palette.is_dark {
                Color::hex(0x93C5FD)
            } else {
                COLOR_INBOX
            };
            let bg = fg.alpha(if selected {
                if palette.is_dark { 0.22 } else { 0.15 }
            } else if palette.is_dark {
                0.14
            } else {
                0.10
            });
            let border = fg.alpha(if palette.is_dark { 0.42 } else { 0.32 });
            (
                IconName::Clock,
                fg,
                bg,
                border,
                "推迟未到期：到达推迟日期后自动转为可执行",
            )
        }
        AvailabilityBadgeKind::WaitingOnPreceding => {
            let fg = if palette.is_dark {
                Color::hex(0xCBD5E1)
            } else {
                palette.text_secondary
            };
            let bg = palette.text_muted.alpha(if selected {
                if palette.is_dark { 0.26 } else { 0.18 }
            } else if palette.is_dark {
                0.18
            } else {
                0.12
            });
            let border = palette.text_muted.alpha(0.38);
            (
                IconName::Hourglass,
                fg,
                bg,
                border,
                "顺序阻塞：需先完成或放弃前序动作",
            )
        }
        AvailabilityBadgeKind::ProjectOnHold => {
            let fg = palette.status_on_hold;
            let bg = fg.alpha(if selected {
                if palette.is_dark { 0.24 } else { 0.18 }
            } else if palette.is_dark {
                0.16
            } else {
                0.12
            });
            let border = fg.alpha(0.42);
            (
                IconName::Pause,
                fg,
                bg,
                border,
                "所属项目当前已搁置，恢复项目后变为可执行",
            )
        }
        AvailabilityBadgeKind::TagOnHold => {
            let fg = palette.status_on_hold;
            let bg = fg.alpha(if selected {
                if palette.is_dark { 0.24 } else { 0.18 }
            } else if palette.is_dark {
                0.16
            } else {
                0.12
            });
            let border = fg.alpha(0.42);
            (
                IconName::Pause,
                fg,
                bg,
                border,
                "关联标签当前已搁置，恢复标签后变为可执行",
            )
        }
        AvailabilityBadgeKind::ActionGroupContainer { .. } => {
            let fg = if palette.is_dark {
                Color::hex(0xC4B5FD)
            } else {
                COLOR_TAGS
            };
            let bg = fg.alpha(if selected { 0.20 } else { 0.12 });
            let border = fg.alpha(0.38);
            (
                IconName::ListTree,
                fg,
                bg,
                border,
                "行动组容器：优先推进其下可执行子动作",
            )
        }
    };

    let (icon_clicked, row_resp) = ui
        .row()
        .px(6)
        .py(1)
        .gap(4)
        .items_center()
        .bg(bg)
        .border(1, border)
        .rounded(999)
        .children_with_response(|ui| {
            let icon_clicked = ui
                .canvas(11, 11)
                .paint(|p| {
                    p.icon(icon, Rect::new(0.0, 0.0, 11.0, 11.0), fg);
                })
                .clicked();
            ui.text(&label).text_size(10.5).font_medium().text_color(fg);
            icon_clicked
        });

    ui.tooltip(&row_resp, tooltip);
    icon_clicked || row_resp.clicked()
}

// ---------------------------------------------------------------------------
// Internal Sub-widgets
// ---------------------------------------------------------------------------

fn availability_filter_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: ViewAvailabilityFilter,
) -> Option<ViewAvailabilityFilter> {
    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(28)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .items_center()
        .children(|ui| {
            for (idx, &filter) in ViewAvailabilityFilter::ALL.iter().enumerate() {
                if idx > 0 {
                    let prev_active = ViewAvailabilityFilter::ALL[idx - 1] == current;
                    let this_active = filter == current;
                    let div_color = if prev_active || this_active {
                        COLOR_TRANSPARENT
                    } else {
                        palette.inspector_seg_divider
                    };
                    ui.container(Style::default().w(1).h(14).bg(div_color));
                }
                let aria = format!("显示过滤：{}", filter.label());
                if segment_text_button(
                    ui,
                    palette,
                    filter.label(),
                    &aria,
                    filter.description(),
                    filter == current,
                    false,
                    64.0,
                    24.0,
                ) {
                    chosen = Some(filter);
                }
            }
        });
    chosen
}

fn due_soon_presets_bar(ui: &mut Ui<'_>, palette: &Palette, current_days: u32) -> Option<u32> {
    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(26)
        .p(1)
        .bg(palette.inspector_field_bg)
        .rounded(6)
        .items_center()
        .children(|ui| {
            for (idx, &days) in DUE_SOON_PRESETS.iter().enumerate() {
                if idx > 0 {
                    let prev_active = DUE_SOON_PRESETS[idx - 1] == current_days;
                    let this_active = days == current_days;
                    let div_color = if prev_active || this_active {
                        COLOR_TRANSPARENT
                    } else {
                        palette.inspector_seg_divider
                    };
                    ui.container(Style::default().w(1).h(12).bg(div_color));
                }
                let text = format!("{days} 天");
                let aria = format!("即将到期预设：{days} 天");
                let tip = format!("将即将到期高亮窗口设为未来 {days} 天内");
                if segment_text_button(
                    ui,
                    palette,
                    &text,
                    &aria,
                    &tip,
                    days == current_days,
                    false,
                    48.0,
                    24.0,
                ) {
                    chosen = Some(days);
                }
            }
        });
    chosen
}

fn project_type_selector_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: ProjectType,
) -> Option<ProjectType> {
    const TYPES: [ProjectType; 3] = [
        ProjectType::Parallel,
        ProjectType::Sequential,
        ProjectType::SingleActions,
    ];
    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(28)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .items_center()
        .children(|ui| {
            for (idx, &ty) in TYPES.iter().enumerate() {
                if idx > 0 {
                    let prev_active = TYPES[idx - 1] == current;
                    let this_active = ty == current;
                    let div_color = if prev_active || this_active {
                        COLOR_TRANSPARENT
                    } else {
                        palette.inspector_seg_divider
                    };
                    ui.container(Style::default().w(1).h(14).bg(div_color));
                }
                let label = project_execution_type_label(ty);
                let aria = format!("项目类型：{label}");
                let tip = project_execution_type_hint(ty);
                if segment_text_button(
                    ui,
                    palette,
                    label,
                    &aria,
                    tip,
                    ty == current,
                    false,
                    76.0,
                    24.0,
                ) {
                    chosen = Some(ty);
                }
            }
        });
    chosen
}

fn subtask_order_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: OrderMode,
) -> Option<OrderMode> {
    const MODES: [(OrderMode, &str, &str, &str); 2] = [
        (
            OrderMode::Parallel,
            "并行子任务",
            "子任务顺序：并行子任务",
            "并行子任务：所有子动作可同时执行",
        ),
        (
            OrderMode::Sequential,
            "顺序子任务",
            "子任务顺序：顺序子任务",
            "顺序子任务：仅首个未完成子动作可执行",
        ),
    ];
    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(28)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .items_center()
        .children(|ui| {
            for (idx, &(mode, label, aria, tip)) in MODES.iter().enumerate() {
                if idx > 0 {
                    ui.container(Style::default().w(1).h(14).bg(COLOR_TRANSPARENT));
                }
                if segment_text_button(
                    ui,
                    palette,
                    label,
                    aria,
                    tip,
                    mode == current,
                    false,
                    110.0,
                    24.0,
                ) {
                    chosen = Some(mode);
                }
            }
        });
    chosen
}

fn auto_complete_switch_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    active: bool,
    disabled: bool,
    subtitle: &str,
) -> bool {
    const TRACK_W: f32 = 30.0;
    const TRACK_H: f32 = 16.0;
    const KNOB_SIZE: f32 = 12.0;

    let aria_val = if disabled {
        "已禁用"
    } else if active {
        "已开启"
    } else {
        "已关闭"
    };
    let base_bg = if disabled {
        palette.inspector_pill_bg.alpha(0.65)
    } else if active {
        accent.alpha(0.10)
    } else {
        palette.inspector_pill_bg
    };
    let hover_bg = if disabled {
        base_bg
    } else if active {
        accent.alpha(0.15)
    } else {
        palette.inspector_seg_hover_bg
    };
    let pressed_bg = if disabled {
        base_bg
    } else if active {
        accent.alpha(0.20)
    } else {
        palette.inspector_seg_pressed_bg
    };
    let title_fg = if disabled {
        palette.text_muted
    } else {
        palette.text_primary
    };
    let sub_fg = if disabled {
        palette.status_on_hold.alpha(0.88)
    } else {
        palette.text_muted
    };

    let (switch_activated, card_resp) = ui
        .column()
        .w_fill()
        .min_w(0)
        .px(8)
        .py(7)
        .gap(5)
        .bg(base_bg)
        .hover(|s| s.bg(hover_bg))
        .active(|s| s.bg(pressed_bg))
        .rounded(6)
        .children_with_response(|ui| {
            // Header row: flexible wrapping title on the left + fixed-width switch on the right.
            let switch_activated = ui
                .row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(12)
                .children(|ui| {
                    ui.column().w_fill().min_w(0).children(|ui| {
                        ui.text("完成最后一个动作时自动完成项目")
                            .w_fill()
                            .text_size(11.5)
                            .font_medium()
                            .text_color(title_fg);
                    });

                    let switch_resp =
                        focusable_button_canvas(ui, TRACK_W, TRACK_H, &[Key::Space, Key::Enter])
                            .aria_role(Role::Switch)
                            .aria_label("完成最后一个动作时自动完成项目")
                            .aria_value(aria_val)
                            .rounded(TRACK_H / 2.0)
                            .paint(|p| {
                                let track_color = if disabled {
                                    palette.inspector_seg_divider.alpha(0.55)
                                } else if active {
                                    accent
                                } else {
                                    palette.inspector_seg_divider
                                };
                                p.rounded(
                                    Rect::new(0.0, 0.0, TRACK_W, TRACK_H),
                                    TRACK_H / 2.0,
                                    track_color,
                                );
                                let knob_x = if active && !disabled {
                                    TRACK_W - KNOB_SIZE - 2.0
                                } else {
                                    2.0
                                };
                                let knob_color = if disabled {
                                    COLOR_WHITE.alpha(0.65)
                                } else {
                                    COLOR_WHITE
                                };
                                p.rounded(
                                    Rect::new(knob_x, 2.0, KNOB_SIZE, KNOB_SIZE),
                                    KNOB_SIZE / 2.0,
                                    knob_color,
                                );
                            });
                    if !disabled && switch_resp.hovered() {
                        ui.set_cursor(CursorIcon::Pointer);
                    }
                    ui.tooltip(&switch_resp, subtitle);
                    canvas_activated(ui, &switch_resp, disabled)
                });

            // Description row: full-width independent container below the header row so long
            // Simplified Chinese explanations wrap cleanly without colliding with the switch.
            ui.column().w_fill().min_w(0).children(|ui| {
                ui.text(subtitle)
                    .w_fill()
                    .text_size(10.0)
                    .text_color(sub_fg);
            });

            switch_activated
        });

    if !disabled && card_resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&card_resp, subtitle);
    switch_activated || (!disabled && card_resp.clicked())
}

#[allow(clippy::too_many_arguments)]
fn hierarchy_action_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    disabled: bool,
    primary: bool,
    accent: Color,
) -> bool {
    const HEIGHT: f32 = 27.0;
    let resp = focusable_button_canvas(ui, Sizing::FILL, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if disabled { "禁用" } else { "可用" })
        .rounded(6)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { 118.0 };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let bg = if disabled {
                palette.inspector_pill_bg.alpha(0.65)
            } else if primary {
                if pressed {
                    accent.alpha(0.22)
                } else if hovered {
                    accent.alpha(0.16)
                } else {
                    accent.alpha(0.11)
                }
            } else if pressed {
                palette.inspector_seg_pressed_bg
            } else if hovered {
                palette.inspector_seg_hover_bg
            } else {
                palette.inspector_field_bg
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);

            let fg = if disabled {
                palette.toolbar_icon_muted
            } else if primary {
                accent
            } else {
                palette.text_primary
            };
            let font = if primary {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            };
            let tw = p.measure(font, label);
            let total_w = 12.0 + 4.0 + tw;
            let start_x = ((w - total_w) / 2.0).max(4.0);
            p.icon(icon, Rect::new(start_x, (h - 12.0) / 2.0, 12.0, 12.0), fg);
            p.text(
                font,
                (start_x + 16.0, ((h - 13.0) / 2.0).max(2.0)),
                label,
                fg,
            );
        });
    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

fn mini_stepper_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    aria_label: &str,
    tooltip: &str,
    disabled: bool,
) -> bool {
    const SIZE: f32 = 24.0;
    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if disabled { "禁用" } else { "可用" })
        .rounded(5)
        .paint(|p| {
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let bg = if pressed {
                palette.inspector_seg_pressed_bg
            } else if hovered {
                palette.inspector_seg_hover_bg
            } else {
                palette.inspector_field_bg
            };
            p.rounded(Rect::new(0.0, 0.0, SIZE, SIZE), 5.0, bg);
            let fg = if disabled {
                palette.toolbar_icon_muted
            } else {
                palette.text_primary
            };
            p.icon(icon, Rect::new(6.0, 6.0, 12.0, 12.0), fg);
        });
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

#[allow(clippy::too_many_arguments)]
fn segment_text_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    text: &str,
    aria_label: &str,
    tooltip: &str,
    active: bool,
    disabled: bool,
    fallback_w: f32,
    height: f32,
) -> bool {
    let resp = focusable_button_canvas(ui, Sizing::FILL, height, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if active { "已选中" } else { text })
        .rounded(5)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { fallback_w };
            let h = if raw_h > 1.0 { raw_h } else { height };
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            if active {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    palette.inspector_seg_active_bg,
                );
            } else if pressed {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    palette.inspector_seg_pressed_bg,
                );
            } else if hovered {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    palette.inspector_seg_hover_bg,
                );
            }

            let fg = if disabled {
                palette.toolbar_icon_muted
            } else if active {
                palette.inspector_seg_active_fg
            } else {
                palette.text_primary
            };
            let font = if active {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            };
            let tw = p.measure(font, text);
            let tx = ((w - tw) / 2.0).max(2.0);
            let ty = ((h - 13.0) / 2.0).max(2.0);
            p.text(font, (tx, ty), text, fg);
        });
    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

fn row_field_visibility_checkboxes(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: RowFieldVisibility,
) -> Option<RowFieldVisibility> {
    let mut next = current;
    let mut changed = false;

    ui.column().w_fill().min_w(0).gap(5).children(|ui| {
        // Row 1: Cross-view project + Tags
        ui.row()
            .w_fill()
            .min_w(0)
            .gap(5)
            .items_center()
            .children(|ui| {
                if field_checkbox_button(
                    ui,
                    palette,
                    "跨视图项目",
                    "显示字段：跨视图显示所属项目",
                    "在已标注、标签、预测、透视等跨项目视图中显示所属项目胶囊",
                    current.show_project_in_cross_views,
                    136.0,
                ) {
                    next.show_project_in_cross_views = !current.show_project_in_cross_views;
                    changed = true;
                }
                if field_checkbox_button(
                    ui,
                    palette,
                    "标签",
                    "显示字段：标签",
                    "在未选中任务行显示前 2 个标签微胶囊及溢出 +N 计数",
                    current.show_tags,
                    136.0,
                ) {
                    next.show_tags = !current.show_tags;
                    changed = true;
                }
            });

        // Row 2: Estimated minutes + Defer date
        ui.row()
            .w_fill()
            .min_w(0)
            .gap(5)
            .items_center()
            .children(|ui| {
                if field_checkbox_button(
                    ui,
                    palette,
                    "预计时长",
                    "显示字段：预计时长",
                    "任务设有预计时长时在未选中行展示紧凑徽章（如 15m / 1h 30m）",
                    current.show_estimated_minutes,
                    136.0,
                ) {
                    next.show_estimated_minutes = !current.show_estimated_minutes;
                    changed = true;
                }
                if field_checkbox_button(
                    ui,
                    palette,
                    "推迟日期",
                    "显示字段：推迟日期",
                    "按需在未选中任务行截止日期旁展示生效推迟日期微芯片",
                    current.show_defer_date,
                    136.0,
                ) {
                    next.show_defer_date = !current.show_defer_date;
                    changed = true;
                }
            });

        // Row 3: Always show project (optional force-show in all views)
        if field_checkbox_button(
            ui,
            palette,
            "所有视图始终显示所属项目",
            "显示字段：始终显示所属项目",
            "开启后在所有内置视图（包括单项目视图）均强制显示所属项目胶囊",
            current.show_project_always,
            280.0,
        ) {
            next.show_project_always = !current.show_project_always;
            changed = true;
        }
    });

    changed.then_some(next)
}

#[allow(clippy::too_many_arguments)]
fn field_checkbox_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    checked: bool,
    fallback_w: f32,
) -> bool {
    const HEIGHT: f32 = 24.0;
    const BOX_SIZE: f32 = 13.0;
    let accent = palette.toolbar_active_fg;

    let resp = focusable_button_canvas(ui, Sizing::FILL, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::CheckBox)
        .aria_label(aria_label)
        .aria_value(if checked { "已勾选" } else { "未勾选" })
        .rounded(6)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { fallback_w };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            let bg = if checked {
                if pressed {
                    accent.alpha(if palette.is_dark { 0.26 } else { 0.18 })
                } else if hovered {
                    accent.alpha(if palette.is_dark { 0.20 } else { 0.14 })
                } else {
                    accent.alpha(if palette.is_dark { 0.14 } else { 0.09 })
                }
            } else if pressed {
                palette.inspector_seg_pressed_bg
            } else if hovered {
                palette.inspector_seg_hover_bg
            } else {
                palette.inspector_pill_bg
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);

            let box_x = 7.0;
            let box_y = (h - BOX_SIZE) / 2.0;
            let box_rect = Rect::new(box_x, box_y, BOX_SIZE, BOX_SIZE);
            if checked {
                p.rounded(box_rect, 3.5, accent);
                p.icon(
                    IconName::Check,
                    Rect::new(box_x + 2.0, box_y + 2.0, BOX_SIZE - 4.0, BOX_SIZE - 4.0),
                    COLOR_WHITE,
                );
            } else {
                p.rounded(box_rect, 3.5, palette.inspector_seg_divider);
                p.rounded(
                    Rect::new(box_x + 1.2, box_y + 1.2, BOX_SIZE - 2.4, BOX_SIZE - 2.4),
                    2.5,
                    palette.inspector_card_bg,
                );
            }

            let fg = if checked {
                palette.text_primary
            } else {
                palette.text_secondary
            };
            let font = if checked {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            } else {
                Font::ui(11.0).weight(FontWeight::NORMAL)
            };
            let text_x = box_x + BOX_SIZE + 6.0;
            let text_y = ((h - 13.0) / 2.0).max(2.0);
            p.text(font, (text_x, text_y), label, fg);
        });

    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

fn sort_mode_selector_grid(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: BuiltInSortMode,
) -> Option<BuiltInSortMode> {
    const ROW_ONE: [BuiltInSortMode; 3] = [
        BuiltInSortMode::Manual,
        BuiltInSortMode::DueDateAsc,
        BuiltInSortMode::EstimatedDurationAsc,
    ];
    const ROW_TWO: [BuiltInSortMode; 2] =
        [BuiltInSortMode::FlaggedFirst, BuiltInSortMode::TitleAsc];

    let mut chosen = None;
    ui.column()
        .w_fill()
        .min_w(0)
        .p(2)
        .gap(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .children(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .h(24)
                .items_center()
                .children(|ui| {
                    for (idx, &mode) in ROW_ONE.iter().enumerate() {
                        if idx > 0 {
                            let prev_active = ROW_ONE[idx - 1] == current;
                            let this_active = mode == current;
                            let div_color = if prev_active || this_active {
                                COLOR_TRANSPARENT
                            } else {
                                palette.inspector_seg_divider
                            };
                            ui.container(Style::default().w(1).h(12).bg(div_color));
                        }
                        let aria = format!("列表排序：{}", mode.short_label());
                        if segment_text_button(
                            ui,
                            palette,
                            mode.short_label(),
                            &aria,
                            mode.description(),
                            mode == current,
                            false,
                            88.0,
                            24.0,
                        ) {
                            chosen = Some(mode);
                        }
                    }
                });

            ui.row()
                .w_fill()
                .min_w(0)
                .h(24)
                .items_center()
                .children(|ui| {
                    for (idx, &mode) in ROW_TWO.iter().enumerate() {
                        if idx > 0 {
                            let prev_active = ROW_TWO[idx - 1] == current;
                            let this_active = mode == current;
                            let div_color = if prev_active || this_active {
                                COLOR_TRANSPARENT
                            } else {
                                palette.inspector_seg_divider
                            };
                            ui.container(Style::default().w(1).h(12).bg(div_color));
                        }
                        let aria = format!("列表排序：{}", mode.short_label());
                        if segment_text_button(
                            ui,
                            palette,
                            mode.short_label(),
                            &aria,
                            mode.description(),
                            mode == current,
                            false,
                            136.0,
                            24.0,
                        ) {
                            chosen = Some(mode);
                        }
                    }
                });
        });

    chosen
}

fn row_density_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: RowDensity,
) -> Option<RowDensity> {
    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(28)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .items_center()
        .children(|ui| {
            for (idx, &density) in RowDensity::ALL.iter().enumerate() {
                if idx > 0 {
                    let div_color = COLOR_TRANSPARENT;
                    ui.container(Style::default().w(1).h(14).bg(div_color));
                }
                let aria = format!("行布局密度：{}", density.label());
                if segment_text_button(
                    ui,
                    palette,
                    density.label(),
                    &aria,
                    density.description(),
                    density == current,
                    false,
                    128.0,
                    24.0,
                ) {
                    chosen = Some(density);
                }
            }
        });
    chosen
}

fn compact_reset_default_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    view: BuiltInView,
    disabled: bool,
) -> bool {
    const LABEL: &str = "恢复默认";
    const WIDTH: f32 = 64.0;
    const HEIGHT: f32 = 22.0;

    let aria_label = format!("恢复默认显示选项：{}", view.label());
    let tooltip = if disabled {
        format!("「{}」当前已使用默认显示选项", view.label())
    } else {
        format!("将「{}」的显示选项恢复为默认配置", view.label())
    };
    let resp = focusable_button_canvas(ui, WIDTH, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(&aria_label)
        .aria_value(if disabled { "已为默认" } else { LABEL })
        .rounded(5)
        .paint(|p| {
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let accent = palette.toolbar_active_fg;
            let (bg, border, fg) = if disabled {
                (
                    palette.inspector_pill_bg.alpha(0.65),
                    palette.inspector_border.alpha(0.60),
                    palette.text_muted.alpha(0.70),
                )
            } else if pressed {
                (
                    accent.alpha(if palette.is_dark { 0.28 } else { 0.18 }),
                    accent.alpha(0.62),
                    accent,
                )
            } else if hovered {
                (
                    accent.alpha(if palette.is_dark { 0.20 } else { 0.12 }),
                    accent.alpha(0.48),
                    accent,
                )
            } else {
                (
                    palette.inspector_pill_bg,
                    palette.inspector_border,
                    palette.text_secondary,
                )
            };

            p.rounded(Rect::new(0.0, 0.0, WIDTH, HEIGHT), 5.0, border);
            p.rounded(Rect::new(1.0, 1.0, WIDTH - 2.0, HEIGHT - 2.0), 4.0, bg);

            let font = Font::ui(10.5).weight(FontWeight::MEDIUM);
            let tw = p.measure(font, LABEL);
            let tx = ((WIDTH - tw) / 2.0).max(2.0);
            let ty = ((HEIGHT - 12.5) / 2.0).max(1.0);
            p.text(font, (tx, ty), LABEL, fg);
        });

    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, &tooltip);
    canvas_activated(ui, &resp, disabled)
}

#[cfg(test)]
mod tests {
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Locale, Offscreen, Theme, Ui};
    use fovea_core::{
        DEFAULT_DUE_SOON_DAYS, EffectiveTaskAttributes, OrderMode, ProjectType, Tag, TagStatus,
        Task, TaskAvailability, TaskItemView, UtcTimestamp, normalize_defer_at, normalize_due_at,
    };
    use uuid::Uuid;

    use crate::views::BuiltInView;

    use super::{
        AvailabilityBadgeKind, BuiltInSortMode, DUE_SOON_MAX_DAYS, DUE_SOON_MIN_DAYS,
        DisplayOptionsAction, DisplayOptionsState, DisplayPanelAction, MAX_UNSELECTED_ROW_TAGS,
        ProjectExecutionAction, ProjectExecutionState, RowFieldVisibility,
        SETTING_BUILTIN_SORT_MODE, SETTING_ROW_FIELD_VISIBILITY, SubtaskControlAction,
        SubtaskControlState, ViewAvailabilityFilter, compute_unselected_row_meta_chips,
        format_availability_badge_label, format_compact_duration, is_cross_project_builtin_view,
        parse_due_soon_days_input, render_availability_badge, render_display_options_panel,
        render_display_options_panel_full, render_project_execution_card,
        render_subtask_control_bar, render_unselected_row_meta_chips, sort_builtin_task_items,
    };

    struct DisplaySuiteHarness {
        display: DisplayOptionsState,
        project_exec: ProjectExecutionState,
        subtasks: SubtaskControlState,
        badges: Vec<AvailabilityBadgeKind>,
        display_actions: Vec<DisplayPanelAction>,
        project_actions: Vec<ProjectExecutionAction>,
        subtask_actions: Vec<SubtaskControlAction>,
    }

    impl App for DisplaySuiteHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.column().w(340).p(12).gap(10).children(|ui| {
                self.display_actions
                    .extend(render_display_options_panel(ui, &mut self.display));
                self.project_actions
                    .extend(render_project_execution_card(ui, &mut self.project_exec));
                self.subtask_actions
                    .extend(render_subtask_control_bar(ui, &mut self.subtasks));
                ui.flow().w_fill().gap(6).children(|ui| {
                    for badge in &self.badges {
                        let _ = render_availability_badge(ui, badge, false);
                    }
                });
            });
        }
    }

    fn new_headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
        ctx.set_locale(Locale::zh_cn());
        ctx
    }

    fn find_node_bounds(ctx: &Context, role: Role, label: &str) -> Option<AccessRect> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == role && node.label() == Some(label))
            .and_then(|(_, node)| node.bounds())
    }

    fn find_node_value(ctx: &Context, role: Role, label: &str) -> Option<String> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == role && node.label() == Some(label))
            .and_then(|(_, node)| node.value().map(str::to_string))
    }

    fn has_label_text(ctx: &Context, text: &str) -> bool {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .any(|(_, node)| node.role() == Role::Label && node.value() == Some(text))
    }

    fn settle_frames<A: App>(ctx: &mut Context, target: &mut Offscreen, app: &mut A) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        for _ in 0..2 {
            assert!(ctx.frame(target, app).drawn);
        }
    }

    fn click_node<A: App>(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut A,
        role: Role,
        label: &str,
    ) {
        let bounds = find_node_bounds(ctx, role, label)
            .unwrap_or_else(|| panic!("expected node ({role:?}, '{label}') to exist"));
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
        settle_frames(ctx, target, app);
    }

    fn default_harness() -> DisplaySuiteHarness {
        DisplaySuiteHarness {
            display: DisplayOptionsState::default(),
            project_exec: ProjectExecutionState::default(),
            subtasks: SubtaskControlState {
                order_mode: OrderMode::Parallel,
                child_count: 2,
                can_indent: true,
                can_outdent: true,
            },
            badges: vec![
                AvailabilityBadgeKind::NextAction,
                AvailabilityBadgeKind::deferred_from_schedule(
                    &normalize_defer_at("2026-12-08").expect("valid defer date"),
                ),
                AvailabilityBadgeKind::WaitingOnPreceding,
                AvailabilityBadgeKind::ProjectOnHold,
                AvailabilityBadgeKind::ActionGroupContainer {
                    remaining_children: 3,
                },
            ],
            display_actions: Vec::new(),
            project_actions: Vec::new(),
            subtask_actions: Vec::new(),
        }
    }

    #[test]
    fn view_filter_wire_roundtrip_and_due_soon_validation() {
        for filter in ViewAvailabilityFilter::ALL {
            assert_eq!(
                ViewAvailabilityFilter::from_str_loose(filter.as_str()),
                Some(filter)
            );
        }
        assert_eq!(parse_due_soon_days_input("1").unwrap(), DUE_SOON_MIN_DAYS);
        assert_eq!(parse_due_soon_days_input("365").unwrap(), DUE_SOON_MAX_DAYS);
        assert!(parse_due_soon_days_input("0").is_err());
        assert!(parse_due_soon_days_input("366").is_err());
        assert!(parse_due_soon_days_input("abc").is_err());
    }

    #[test]
    fn availability_badge_labels_match_spec_semantics() {
        let deferred = AvailabilityBadgeKind::deferred_from_schedule(
            &normalize_defer_at("2026-05-09").expect("valid defer"),
        );
        assert_eq!(
            format_availability_badge_label(&AvailabilityBadgeKind::NextAction),
            "下一步"
        );
        assert_eq!(format_availability_badge_label(&deferred), "推迟至 05/09");
        assert_eq!(
            format_availability_badge_label(&AvailabilityBadgeKind::WaitingOnPreceding),
            "等待前序动作"
        );
        assert_eq!(
            format_availability_badge_label(&AvailabilityBadgeKind::ProjectOnHold),
            "项目已搁置"
        );
        assert_eq!(
            format_availability_badge_label(&AvailabilityBadgeKind::ActionGroupContainer {
                remaining_children: 4
            }),
            "行动组 · 4 项"
        );
    }

    #[test]
    fn project_execution_single_actions_disables_effective_auto_complete() {
        let mut state = ProjectExecutionState {
            project_type: ProjectType::Sequential,
            completed_by_children: true,
        };
        assert!(state.effective_auto_complete());
        assert!(!state.auto_complete_disabled());

        state.project_type = ProjectType::SingleActions;
        assert!(!state.effective_auto_complete());
        assert!(state.auto_complete_disabled());
    }

    #[test]
    fn offscreen_display_popover_switches_view_filter_and_due_soon_presets() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 960.0, 1.0).expect("offscreen init");
        let mut app = default_harness();
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(app.display.filter, ViewAvailabilityFilter::Remaining);
        assert_eq!(app.display.due_soon_days, 2);

        // 0. Switch filter to `仅下一步`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "显示过滤：仅下一步",
        );
        assert_eq!(app.display.filter, ViewAvailabilityFilter::NextOnly);
        assert_eq!(
            app.display_actions.last(),
            Some(&DisplayPanelAction::SetViewFilter(
                ViewAvailabilityFilter::NextOnly
            ))
        );

        // 1. Switch filter to `仅可执行`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "显示过滤：仅可执行",
        );
        assert_eq!(app.display.filter, ViewAvailabilityFilter::Available);
        assert_eq!(
            app.display_actions.last(),
            Some(&DisplayPanelAction::SetViewFilter(
                ViewAvailabilityFilter::Available
            ))
        );

        // 2. Switch filter to `全部`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "显示过滤：全部",
        );
        assert_eq!(app.display.filter, ViewAvailabilityFilter::All);
        assert_eq!(
            app.display_actions.last(),
            Some(&DisplayPanelAction::SetViewFilter(
                ViewAvailabilityFilter::All
            ))
        );

        // 3. Click due-soon preset `7 天`
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "即将到期预设：7 天",
        );
        assert_eq!(app.display.due_soon_days, 7);
        assert_eq!(app.display.due_soon_text, "7");
        assert_eq!(
            app.display_actions.last(),
            Some(&DisplayPanelAction::SetDueSoonDays(7))
        );

        // 4. Increment custom due-soon days via `+` stepper -> 8 days
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "增加即将到期天数",
        );
        assert_eq!(app.display.due_soon_days, 8);
        assert_eq!(
            app.display_actions.last(),
            Some(&DisplayPanelAction::SetDueSoonDays(8))
        );
    }

    #[test]
    fn offscreen_project_type_and_auto_complete_coupling_disables_single_actions() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 960.0, 1.0).expect("offscreen init");
        let mut app = default_harness();
        settle_frames(&mut ctx, &mut target, &mut app);

        // 1. Switch to Sequential project
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "项目类型：顺序项目",
        );
        assert_eq!(app.project_exec.project_type, ProjectType::Sequential);
        assert_eq!(
            app.project_actions.last(),
            Some(&ProjectExecutionAction::SetProjectType(
                ProjectType::Sequential
            ))
        );

        // 2. Enable auto-complete while Sequential
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Switch,
            "完成最后一个动作时自动完成项目",
        );
        assert!(app.project_exec.completed_by_children);
        assert_eq!(
            find_node_value(&ctx, Role::Switch, "完成最后一个动作时自动完成项目").as_deref(),
            Some("已开启")
        );
        assert_eq!(
            app.project_actions.last(),
            Some(&ProjectExecutionAction::SetCompletedByChildren(true))
        );

        // 3. Switch to SingleActions -> auto-complete switch becomes disabled & ignores clicks
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "项目类型：单项列表",
        );
        assert_eq!(app.project_exec.project_type, ProjectType::SingleActions);
        assert_eq!(
            find_node_value(&ctx, Role::Switch, "完成最后一个动作时自动完成项目").as_deref(),
            Some("已禁用")
        );

        let action_count_before = app.project_actions.len();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Switch,
            "完成最后一个动作时自动完成项目",
        );
        assert_eq!(
            app.project_actions.len(),
            action_count_before,
            "clicking disabled auto-complete switch in SingleActions must emit no action"
        );
    }

    #[test]
    fn offscreen_subtask_control_bar_and_availability_badges_render_and_trigger() {
        let mut ctx = new_headless_context(Theme::dark());
        let mut target = Offscreen::new(400.0, 960.0, 1.0).expect("offscreen init");
        let mut app = default_harness();
        settle_frames(&mut ctx, &mut target, &mut app);

        // Verify all availability & blocking badges render clearly
        assert!(has_label_text(&ctx, "下一步"));
        assert!(has_label_text(&ctx, "推迟至 12/08"));
        assert!(has_label_text(&ctx, "等待前序动作"));
        assert!(has_label_text(&ctx, "项目已搁置"));
        assert!(has_label_text(&ctx, "行动组 · 3 项"));

        // Switch subtask order mode to Sequential
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "子任务顺序：顺序子任务",
        );
        assert_eq!(app.subtasks.order_mode, OrderMode::Sequential);
        assert!(
            app.subtask_actions
                .contains(&SubtaskControlAction::SetOrderMode(OrderMode::Sequential))
        );

        // Click `+ 添加子动作`, `缩进为子动作`, and `提升层级`
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "添加子动作");
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "缩进为子动作",
        );
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "提升层级");
        assert!(
            app.subtask_actions
                .contains(&SubtaskControlAction::AddSubtask)
        );
        assert!(
            app.subtask_actions
                .contains(&SubtaskControlAction::IndentTask)
        );
        assert!(
            app.subtask_actions
                .contains(&SubtaskControlAction::OutdentTask)
        );

        // Verify disabled indent/outdent buttons emit no action
        app.subtasks.can_indent = false;
        app.subtasks.can_outdent = false;
        settle_frames(&mut ctx, &mut target, &mut app);
        let actions_before = app.subtask_actions.len();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "缩进为子动作",
        );
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "提升层级");
        assert_eq!(app.subtask_actions.len(), actions_before);
    }

    #[test]
    fn offscreen_custom_due_soon_input_commits_valid_and_rejects_invalid() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(400.0, 960.0, 1.0).expect("offscreen init");
        let mut app = default_harness();
        settle_frames(&mut ctx, &mut target, &mut app);

        let input_bounds = find_node_bounds(&ctx, Role::TextInput, "即将到期自定义天数")
            .expect("due soon custom text input should exist");
        let center = (
            ((input_bounds.x0 + input_bounds.x1) / 2.0) as f32,
            ((input_bounds.y0 + input_bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Enter valid custom days "10" and press Enter
        ctx.input.pointer = None;
        ctx.input.keys.push(cpui::Key::SelectAll);
        ctx.input.keys.push(cpui::Key::Backspace);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str("10");
        ctx.input.keys.push(cpui::Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(app.display.due_soon_days, 10);
        assert_eq!(app.display.due_soon_text, "10");
        assert_eq!(
            app.display_actions.last(),
            Some(&DisplayPanelAction::SetDueSoonDays(10))
        );

        // Enter out-of-range "999" and submit -> reverts to 10 and reports validation error
        ctx.input.keys.push(cpui::Key::SelectAll);
        ctx.input.keys.push(cpui::Key::Backspace);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str("999");
        ctx.input.keys.push(cpui::Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(app.display.due_soon_days, 10);
        assert_eq!(app.display.due_soon_text, "10");
        assert!(matches!(
            app.display_actions.last(),
            Some(DisplayPanelAction::ReportValidationError(_))
        ));
    }

    #[test]
    fn display_options_sync_respects_focus_and_clamps_bounds() {
        let mut state = DisplayOptionsState::new(ViewAvailabilityFilter::Available, 0);
        assert_eq!(state.due_soon_days, DUE_SOON_MIN_DAYS);
        assert_eq!(state.due_soon_text, "1");

        state.due_soon_was_focused = true;
        state.due_soon_text = "21".to_string();
        state.sync_from(ViewAvailabilityFilter::All, 500);
        assert_eq!(state.filter, ViewAvailabilityFilter::All);
        assert_eq!(state.due_soon_days, DUE_SOON_MAX_DAYS);
        assert_eq!(state.due_soon_text, "21");

        state.due_soon_was_focused = false;
        state.sync_from(ViewAvailabilityFilter::Remaining, 3);
        assert_eq!(state.due_soon_days, 3);
        assert_eq!(state.due_soon_text, "3");
    }

    #[test]
    fn offscreen_narrow_inspector_150_dpi_project_card_auto_complete_no_overlap_and_toggles() {
        struct NarrowProjectCardHarness {
            width: f32,
            state: ProjectExecutionState,
            actions: Vec<ProjectExecutionAction>,
        }

        impl App for NarrowProjectCardHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().w(self.width).p(10).gap(8).children(|ui| {
                    self.actions
                        .extend(render_project_execution_card(ui, &mut self.state));
                });
            }
        }

        fn find_label_bounds(ctx: &Context, text: &str) -> Option<AccessRect> {
            let tree = ctx.accessibility();
            tree.nodes
                .iter()
                .find(|(_, node)| node.role() == Role::Label && node.value() == Some(text))
                .and_then(|(_, node)| node.bounds())
        }

        fn settle_narrow(
            ctx: &mut Context,
            target: &mut Offscreen,
            app: &mut NarrowProjectCardHarness,
        ) {
            ctx.input.pointer = None;
            ctx.input.pressed = false;
            ctx.input.released = false;
            ctx.input.down = false;
            for _ in 0..2 {
                assert!(ctx.frame(target, app).drawn);
            }
        }

        fn click_switch(
            ctx: &mut Context,
            target: &mut Offscreen,
            app: &mut NarrowProjectCardHarness,
        ) {
            let bounds = find_node_bounds(ctx, Role::Switch, "完成最后一个动作时自动完成项目")
                .expect("auto-complete switch must exist");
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
            settle_narrow(ctx, target, app);
        }

        fn assert_auto_complete_geometry(ctx: &Context, container_width: f64, subtitle: &str) {
            let title_bounds = find_label_bounds(ctx, "完成最后一个动作时自动完成项目")
                .expect("auto-complete title label must render");
            let switch_bounds =
                find_node_bounds(ctx, Role::Switch, "完成最后一个动作时自动完成项目")
                    .expect("auto-complete switch must render");
            let desc_bounds = find_label_bounds(ctx, subtitle)
                .unwrap_or_else(|| panic!("expected description label '{subtitle}' to render"));

            let switch_w = switch_bounds.x1 - switch_bounds.x0;
            assert!(
                switch_w >= 29.0,
                "switch must keep its fixed 30px width without shrinking, got {switch_w}"
            );
            assert!(
                switch_bounds.x1 <= container_width + 0.5,
                "switch right edge ({}) must stay inside narrow inspector ({container_width})",
                switch_bounds.x1
            );
            assert!(
                title_bounds.x1 <= switch_bounds.x0 + 0.5,
                "header title right ({}) must not overlap right-hand switch left ({})",
                title_bounds.x1,
                switch_bounds.x0
            );
            assert!(
                desc_bounds.y0 >= title_bounds.y1 - 0.5,
                "description top ({}) must be below header title bottom ({})",
                desc_bounds.y0,
                title_bounds.y1
            );
            assert!(
                desc_bounds.y0 >= switch_bounds.y1 - 0.5,
                "description top ({}) must be below switch bottom ({}) so switch never covers text",
                desc_bounds.y0,
                switch_bounds.y1
            );
            assert!(
                desc_bounds.x1 <= container_width + 0.5,
                "description right edge ({}) must wrap within inspector width ({container_width})",
                desc_bounds.x1
            );
        }

        for width in [260.0_f32, 280.0_f32] {
            let mut ctx = new_headless_context(Theme::light());
            // Simulate 150% DPI scaling (`scale_factor = 1.5`) at narrow inspector widths.
            let mut target = Offscreen::new(width, 420.0, 1.5).expect("150% DPI offscreen init");
            let mut app = NarrowProjectCardHarness {
                width,
                state: ProjectExecutionState {
                    project_type: ProjectType::Parallel,
                    completed_by_children: false,
                },
                actions: Vec::new(),
            };
            settle_narrow(&mut ctx, &mut target, &mut app);

            // OFF state: long description wraps cleanly below the switch with zero overlap.
            assert_eq!(
                find_node_value(&ctx, Role::Switch, "完成最后一个动作时自动完成项目").as_deref(),
                Some("已关闭")
            );
            assert_auto_complete_geometry(
                &ctx,
                f64::from(width),
                "所有动作完成后仍保留项目进行中，待回顾时手动收尾",
            );

            // Click switch -> ON state toggles cleanly and remains geometrically overlap-free.
            click_switch(&mut ctx, &mut target, &mut app);
            assert!(app.state.completed_by_children);
            assert_eq!(
                app.actions.last(),
                Some(&ProjectExecutionAction::SetCompletedByChildren(true))
            );
            assert_eq!(
                find_node_value(&ctx, Role::Switch, "完成最后一个动作时自动完成项目").as_deref(),
                Some("已开启")
            );
            assert_auto_complete_geometry(
                &ctx,
                f64::from(width),
                "最后一个动作完成后，项目将自动标记为已完成",
            );

            // Click switch again -> returns to OFF state cleanly.
            click_switch(&mut ctx, &mut target, &mut app);
            assert!(!app.state.completed_by_children);
            assert_eq!(
                app.actions.last(),
                Some(&ProjectExecutionAction::SetCompletedByChildren(false))
            );
            assert_auto_complete_geometry(
                &ctx,
                f64::from(width),
                "所有动作完成后仍保留项目进行中，待回顾时手动收尾",
            );
        }
    }

    // -----------------------------------------------------------------------
    // OPT-11: RowFieldVisibility, BuiltInSortMode, Meta Chips & Popover Tests
    // -----------------------------------------------------------------------

    fn make_test_tag(title: &str) -> Tag {
        let now = UtcTimestamp::now();
        Tag {
            id: Uuid::new_v4(),
            title: title.to_string(),
            sort_key: "a0".to_string(),
            parent_tag_id: None,
            status: TagStatus::Active,
            children_mutually_exclusive: false,
            created_at: now.clone(),
            modified_at: now,
            deleted_at: None,
        }
    }

    struct TestTaskSpec<'a> {
        title: &'a str,
        sort_key: &'a str,
        parent_task_id: Option<Uuid>,
        depth: u32,
        project_title: Option<&'a str>,
        tags: &'a [&'a str],
        due: Option<&'a str>,
        defer: Option<&'a str>,
        estimated_minutes: Option<u32>,
        own_flagged: bool,
        inherited_flagged: bool,
    }

    impl<'a> Default for TestTaskSpec<'a> {
        fn default() -> Self {
            Self {
                title: "任务",
                sort_key: "a0",
                parent_task_id: None,
                depth: 0,
                project_title: None,
                tags: &[],
                due: None,
                defer: None,
                estimated_minutes: None,
                own_flagged: false,
                inherited_flagged: false,
            }
        }
    }

    fn make_test_task_item(spec: TestTaskSpec<'_>) -> TaskItemView {
        let now = UtcTimestamp::now();
        let due_at = spec
            .due
            .map(|raw| normalize_due_at(raw).expect("valid test due date"));
        let defer_at = spec
            .defer
            .map(|raw| normalize_defer_at(raw).expect("valid test defer date"));
        let task = Task {
            id: Uuid::new_v4(),
            title: spec.title.to_string(),
            note: None,
            project_id: spec.project_title.map(|_| Uuid::new_v4()),
            parent_task_id: spec.parent_task_id,
            order_mode: OrderMode::Parallel,
            sort_key: spec.sort_key.to_string(),
            defer_at: defer_at.clone(),
            planned_at: None,
            due_at: due_at.clone(),
            flagged: spec.own_flagged,
            estimated_minutes: spec.estimated_minutes,
            repeat_rule: None,
            notification_offsets_json: None,
            completed_at: None,
            dropped_at: None,
            created_at: now.clone(),
            modified_at: now,
            deleted_at: None,
        };
        let effective = EffectiveTaskAttributes {
            effective_defer_at: defer_at,
            effective_due_at: due_at,
            own_flagged: spec.own_flagged,
            inherited_flagged: spec.inherited_flagged,
            effective_flagged: spec.own_flagged || spec.inherited_flagged,
            ..EffectiveTaskAttributes::default()
        };
        TaskItemView {
            task,
            project_title: spec.project_title.map(str::to_string),
            project_type: spec.project_title.map(|_| ProjectType::Parallel),
            project_status: None,
            has_closed_ancestor: false,
            tags: spec.tags.iter().map(|t| make_test_tag(t)).collect(),
            effective,
            due_soon_days: DEFAULT_DUE_SOON_DAYS,
            availability: TaskAvailability::Available,
            block_reason: None,
            is_next_action: true,
            subtask_count: 0,
            completed_subtask_count: 0,
            depth: spec.depth,
        }
    }

    #[test]
    fn row_field_visibility_defaults_and_persisted_roundtrip() {
        assert_eq!(SETTING_ROW_FIELD_VISIBILITY, "row_field_visibility");
        let defaults = RowFieldVisibility::default();
        assert!(defaults.show_project_in_cross_views);
        assert!(!defaults.show_project_always);
        assert!(defaults.show_tags);
        assert!(defaults.show_estimated_minutes);
        assert!(!defaults.show_defer_date);
        assert_eq!(defaults.active_field_count(), 3);

        // Cross-project vs single-project helper semantics
        assert!(defaults.should_show_project(true));
        assert!(!defaults.should_show_project(false));
        let always_on = RowFieldVisibility {
            show_project_in_cross_views: false,
            show_project_always: true,
            ..defaults
        };
        assert!(always_on.should_show_project(true));
        assert!(always_on.should_show_project(false));

        // Exhaustive 32-state roundtrip
        for mask in 0u8..32 {
            let cfg = RowFieldVisibility {
                show_project_in_cross_views: (mask & 1) != 0,
                show_project_always: (mask & 2) != 0,
                show_tags: (mask & 4) != 0,
                show_estimated_minutes: (mask & 8) != 0,
                show_defer_date: (mask & 16) != 0,
            };
            let encoded = cfg.to_persisted_string();
            let decoded = RowFieldVisibility::from_persisted_lossy(&encoded);
            assert_eq!(decoded, cfg, "roundtrip mismatch for '{encoded}'");
        }
    }

    #[test]
    fn row_field_visibility_from_persisted_lossy_degrades_gracefully() {
        assert_eq!(
            RowFieldVisibility::from_persisted_lossy(""),
            RowFieldVisibility::default()
        );
        assert_eq!(
            RowFieldVisibility::from_persisted_lossy("totally-invalid-garbage;;;==="),
            RowFieldVisibility::default()
        );

        // Partial + alias + mixed-case + invalid value for one field preserves defaults for rest
        let parsed = RowFieldVisibility::from_persisted_lossy(
            " TAGS=false , defer_date:yes ; unknown_key=1 ; duration=notabool ; show_project_always=ON ",
        );
        assert_eq!(
            parsed,
            RowFieldVisibility {
                show_project_in_cross_views: true,
                show_project_always: true,
                show_tags: false,
                show_estimated_minutes: true,
                show_defer_date: true,
            }
        );
    }

    #[test]
    fn builtin_sort_mode_roundtrip_labels_manual_reorder_and_cross_views() {
        assert_eq!(SETTING_BUILTIN_SORT_MODE, "builtin_sort_mode");
        for mode in BuiltInSortMode::ALL {
            assert_eq!(BuiltInSortMode::from_persisted_lossy(mode.as_str()), mode);
            assert!(!mode.label().is_empty());
            assert!(!mode.short_label().is_empty());
            assert!(!mode.description().is_empty());
            assert_eq!(
                mode.allows_manual_reorder(),
                mode == BuiltInSortMode::Manual
            );
        }

        // Lossy fallbacks & aliases
        assert_eq!(
            BuiltInSortMode::from_persisted_lossy("unknown_mode"),
            BuiltInSortMode::Manual
        );
        assert_eq!(
            BuiltInSortMode::from_persisted_lossy("  DUE_DATE "),
            BuiltInSortMode::DueDateAsc
        );
        assert_eq!(
            BuiltInSortMode::from_persisted_lossy("duration"),
            BuiltInSortMode::EstimatedDurationAsc
        );
        assert_eq!(
            BuiltInSortMode::from_persisted_lossy("flagged"),
            BuiltInSortMode::FlaggedFirst
        );
        assert_eq!(
            BuiltInSortMode::from_persisted_lossy("TITLE"),
            BuiltInSortMode::TitleAsc
        );

        assert!(is_cross_project_builtin_view(BuiltInView::Flagged));
        assert!(is_cross_project_builtin_view(BuiltInView::Tags));
        assert!(is_cross_project_builtin_view(BuiltInView::Forecast));
        assert!(is_cross_project_builtin_view(BuiltInView::Perspectives));
        assert!(!is_cross_project_builtin_view(BuiltInView::Inbox));
        assert!(!is_cross_project_builtin_view(BuiltInView::Projects));
        assert!(!is_cross_project_builtin_view(BuiltInView::Review));
    }

    #[test]
    fn sort_builtin_task_items_manual_preserves_exact_order() {
        let t1 = make_test_task_item(TestTaskSpec {
            title: "Zeta",
            sort_key: "c0",
            due: None,
            ..Default::default()
        });
        let t2 = make_test_task_item(TestTaskSpec {
            title: "Alpha",
            sort_key: "a0",
            due: Some("2026-12-01"),
            own_flagged: true,
            estimated_minutes: Some(5),
            ..Default::default()
        });
        let t3 = make_test_task_item(TestTaskSpec {
            title: "Mid",
            sort_key: "b0",
            ..Default::default()
        });

        let sorted = sort_builtin_task_items(
            &[t1.clone(), t2.clone(), t3.clone()],
            BuiltInSortMode::Manual,
        );
        let titles: Vec<&str> = sorted.iter().map(|i| i.task.title.as_str()).collect();
        assert_eq!(titles, vec!["Zeta", "Alpha", "Mid"]);
    }

    #[test]
    fn sort_builtin_task_items_due_date_asc_handles_none_and_stable_ties() {
        let no_due_1 = make_test_task_item(TestTaskSpec {
            title: "无截止甲",
            sort_key: "a0",
            due: None,
            ..Default::default()
        });
        let due_late_b = make_test_task_item(TestTaskSpec {
            title: "十日乙",
            sort_key: "b0",
            due: Some("2026-12-10"),
            ..Default::default()
        });
        let due_early = make_test_task_item(TestTaskSpec {
            title: "八日早",
            sort_key: "z0",
            due: Some("2026-12-08T09:00"),
            ..Default::default()
        });
        let due_late_a = make_test_task_item(TestTaskSpec {
            title: "十日甲",
            sort_key: "a0",
            due: Some("2026-12-10"),
            ..Default::default()
        });
        let no_due_2 = make_test_task_item(TestTaskSpec {
            title: "无截止乙",
            sort_key: "c0",
            due: None,
            ..Default::default()
        });

        let sorted = sort_builtin_task_items(
            &[no_due_1, due_late_b, due_early, due_late_a, no_due_2],
            BuiltInSortMode::DueDateAsc,
        );
        let titles: Vec<&str> = sorted.iter().map(|i| i.task.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["八日早", "十日甲", "十日乙", "无截止甲", "无截止乙"]
        );
    }

    #[test]
    fn sort_builtin_task_items_estimated_duration_asc_handles_none_and_ties() {
        let none_dur = make_test_task_item(TestTaskSpec {
            title: "未估时",
            sort_key: "a0",
            estimated_minutes: None,
            ..Default::default()
        });
        let long_60 = make_test_task_item(TestTaskSpec {
            title: "一小时",
            sort_key: "b0",
            estimated_minutes: Some(60),
            ..Default::default()
        });
        let quick_5 = make_test_task_item(TestTaskSpec {
            title: "五分钟快事",
            sort_key: "z0",
            estimated_minutes: Some(5),
            ..Default::default()
        });
        let mid_15_b = make_test_task_item(TestTaskSpec {
            title: "十五分乙",
            sort_key: "d0",
            estimated_minutes: Some(15),
            ..Default::default()
        });
        let mid_15_a = make_test_task_item(TestTaskSpec {
            title: "十五分甲",
            sort_key: "c0",
            estimated_minutes: Some(15),
            ..Default::default()
        });

        let sorted = sort_builtin_task_items(
            &[none_dur, long_60, quick_5, mid_15_b, mid_15_a],
            BuiltInSortMode::EstimatedDurationAsc,
        );
        let titles: Vec<&str> = sorted.iter().map(|i| i.task.title.as_str()).collect();
        assert_eq!(
            titles,
            vec!["五分钟快事", "十五分甲", "十五分乙", "一小时", "未估时"]
        );
    }

    #[test]
    fn sort_builtin_task_items_flagged_first_prioritizes_effective_flag_and_due() {
        let unflagged_early = make_test_task_item(TestTaskSpec {
            title: "未标旗但最早",
            sort_key: "a0",
            due: Some("2026-12-01"),
            ..Default::default()
        });
        let flagged_no_due = make_test_task_item(TestTaskSpec {
            title: "标旗无截止",
            sort_key: "a0",
            own_flagged: true,
            ..Default::default()
        });
        let inherited_flag_later = make_test_task_item(TestTaskSpec {
            title: "继承标旗十日",
            sort_key: "b0",
            due: Some("2026-12-10"),
            inherited_flagged: true,
            ..Default::default()
        });
        let flagged_earlier = make_test_task_item(TestTaskSpec {
            title: "标旗八日",
            sort_key: "z0",
            due: Some("2026-12-08"),
            own_flagged: true,
            ..Default::default()
        });
        let unflagged_no_due = make_test_task_item(TestTaskSpec {
            title: "未标旗无截止",
            sort_key: "b0",
            ..Default::default()
        });

        let sorted = sort_builtin_task_items(
            &[
                unflagged_early,
                flagged_no_due,
                inherited_flag_later,
                flagged_earlier,
                unflagged_no_due,
            ],
            BuiltInSortMode::FlaggedFirst,
        );
        let titles: Vec<&str> = sorted.iter().map(|i| i.task.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "标旗八日",
                "继承标旗十日",
                "标旗无截止",
                "未标旗但最早",
                "未标旗无截止"
            ]
        );
    }

    #[test]
    fn sort_builtin_task_items_title_asc_is_case_insensitive_and_stable() {
        let zebra = make_test_task_item(TestTaskSpec {
            title: "zebra",
            sort_key: "a0",
            ..Default::default()
        });
        let alpha_upper = make_test_task_item(TestTaskSpec {
            title: "Alpha",
            sort_key: "a0",
            ..Default::default()
        });
        let alpha_lower = make_test_task_item(TestTaskSpec {
            title: "alpha",
            sort_key: "a0",
            ..Default::default()
        });
        let beta = make_test_task_item(TestTaskSpec {
            title: "Beta",
            sort_key: "a0",
            ..Default::default()
        });

        let sorted = sort_builtin_task_items(
            &[zebra, alpha_upper, alpha_lower, beta],
            BuiltInSortMode::TitleAsc,
        );
        let titles: Vec<&str> = sorted.iter().map(|i| i.task.title.as_str()).collect();
        assert_eq!(titles, vec!["Alpha", "alpha", "Beta", "zebra"]);
    }

    #[test]
    fn sort_builtin_task_items_preserves_subtask_trees_and_keeps_orphan_subtasks() {
        let parent_late = make_test_task_item(TestTaskSpec {
            title: "父任务晚",
            sort_key: "a0",
            due: Some("2026-12-20"),
            ..Default::default()
        });
        let child_late_2 = make_test_task_item(TestTaskSpec {
            title: "晚父子二",
            sort_key: "a0",
            parent_task_id: Some(parent_late.task.id),
            depth: 1,
            due: Some("2026-12-18"),
            ..Default::default()
        });
        let child_late_1 = make_test_task_item(TestTaskSpec {
            title: "晚父子一",
            sort_key: "b0",
            parent_task_id: Some(parent_late.task.id),
            depth: 1,
            due: Some("2026-12-12"),
            ..Default::default()
        });

        let parent_early = make_test_task_item(TestTaskSpec {
            title: "父任务早",
            sort_key: "c0",
            due: Some("2026-12-05"),
            ..Default::default()
        });
        let child_early_none = make_test_task_item(TestTaskSpec {
            title: "早父子无截止",
            sort_key: "a0",
            parent_task_id: Some(parent_early.task.id),
            depth: 1,
            due: None,
            ..Default::default()
        });
        let child_early_due = make_test_task_item(TestTaskSpec {
            title: "早父子有截止",
            sort_key: "b0",
            parent_task_id: Some(parent_early.task.id),
            depth: 1,
            due: Some("2026-12-06"),
            ..Default::default()
        });

        // Orphan subtask whose parent is NOT present in the current filtered slice
        let orphan_child = make_test_task_item(TestTaskSpec {
            title: "孤儿子任务",
            sort_key: "a0",
            parent_task_id: Some(Uuid::new_v4()),
            depth: 1,
            due: Some("2026-12-09"),
            ..Default::default()
        });

        let input = vec![
            parent_late,
            child_late_2,
            child_late_1,
            parent_early,
            child_early_none,
            child_early_due,
            orphan_child,
        ];
        let sorted = sort_builtin_task_items(&input, BuiltInSortMode::DueDateAsc);
        assert_eq!(sorted.len(), input.len(), "no task may ever be dropped");

        let titles: Vec<&str> = sorted.iter().map(|i| i.task.title.as_str()).collect();
        assert_eq!(
            titles,
            vec![
                "父任务早",
                "早父子有截止",
                "早父子无截止",
                "孤儿子任务",
                "父任务晚",
                "晚父子一",
                "晚父子二",
            ]
        );
    }

    #[test]
    fn format_compact_duration_and_unselected_row_meta_chips_plan() {
        assert_eq!(format_compact_duration(5), "5m");
        assert_eq!(format_compact_duration(15), "15m");
        assert_eq!(format_compact_duration(60), "1h");
        assert_eq!(format_compact_duration(90), "1h 30m");
        assert_eq!(format_compact_duration(120), "2h");
        assert_eq!(format_compact_duration(135), "2h 15m");

        let item = make_test_task_item(TestTaskSpec {
            title: "整理季度汇报",
            project_title: Some("产品规划"),
            tags: &["办公室", "高优先级", "等待反馈", "会议"],
            defer: Some("2026-12-09"),
            estimated_minutes: Some(90),
            ..Default::default()
        });

        // Default visibility in cross-project view: project + 2 tags + `+2` + duration, no defer
        let plan_cross =
            compute_unselected_row_meta_chips(&item, RowFieldVisibility::default(), true, 2026);
        assert_eq!(plan_cross.project_label.as_deref(), Some("产品规划"));
        assert_eq!(plan_cross.visible_tags.len(), MAX_UNSELECTED_ROW_TAGS);
        assert_eq!(plan_cross.visible_tags, vec!["办公室", "高优先级"]);
        assert_eq!(plan_cross.overflow_tag_count, 2);
        assert_eq!(plan_cross.overflow_tag_names, vec!["等待反馈", "会议"]);
        assert_eq!(plan_cross.duration_label.as_deref(), Some("1h 30m"));
        assert_eq!(plan_cross.defer_label, None);

        // Default visibility in single-project view hides project pill unless show_project_always
        let plan_single =
            compute_unselected_row_meta_chips(&item, RowFieldVisibility::default(), false, 2026);
        assert_eq!(plan_single.project_label, None);

        let vis_all = RowFieldVisibility {
            show_project_always: true,
            show_defer_date: true,
            ..RowFieldVisibility::default()
        };
        let plan_all = compute_unselected_row_meta_chips(&item, vis_all, false, 2026);
        assert_eq!(plan_all.project_label.as_deref(), Some("产品规划"));
        assert_eq!(plan_all.defer_label.as_deref(), Some("推迟 12/9"));

        // Disabling everything yields an empty plan
        let vis_none = RowFieldVisibility {
            show_project_in_cross_views: false,
            show_project_always: false,
            show_tags: false,
            show_estimated_minutes: false,
            show_defer_date: false,
        };
        assert!(compute_unselected_row_meta_chips(&item, vis_none, true, 2026).is_empty());
    }

    struct FullPopoverHarness {
        width: f32,
        state: DisplayOptionsState,
        actions: Vec<DisplayOptionsAction>,
    }

    impl App for FullPopoverHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.column().w(self.width).children(|ui| {
                self.actions
                    .extend(render_display_options_panel_full(ui, &mut self.state));
            });
        }
    }

    fn settle_popover(ctx: &mut Context, target: &mut Offscreen, app: &mut FullPopoverHarness) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        for _ in 0..3 {
            assert!(ctx.frame(target, app).drawn);
        }
    }

    fn click_popover_node(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut FullPopoverHarness,
        role: Role,
        label: &str,
    ) {
        let bounds = find_node_bounds(ctx, role, label)
            .unwrap_or_else(|| panic!("expected popover node ({role:?}, '{label}') to exist"));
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
        settle_popover(ctx, target, app);
    }

    #[test]
    fn offscreen_display_popover_toggles_row_fields_and_sort_mode_capsules() {
        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(340.0, 680.0, 1.0).expect("offscreen init");
        let mut app = FullPopoverHarness {
            width: 324.0,
            state: DisplayOptionsState::default(),
            actions: Vec::new(),
        };
        settle_popover(&mut ctx, &mut target, &mut app);

        // Verify initial checkbox accessibility states
        assert_eq!(
            find_node_value(&ctx, Role::CheckBox, "显示字段：跨视图显示所属项目").as_deref(),
            Some("已勾选")
        );
        assert_eq!(
            find_node_value(&ctx, Role::CheckBox, "显示字段：推迟日期").as_deref(),
            Some("未勾选")
        );

        // Toggle all 5 row field checkboxes
        click_popover_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::CheckBox,
            "显示字段：跨视图显示所属项目",
        );
        assert!(!app.state.row_fields.show_project_in_cross_views);
        assert_eq!(
            app.actions.last(),
            Some(&DisplayOptionsAction::SetRowFieldVisibility(
                app.state.row_fields
            ))
        );

        click_popover_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::CheckBox,
            "显示字段：标签",
        );
        assert!(!app.state.row_fields.show_tags);

        click_popover_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::CheckBox,
            "显示字段：预计时长",
        );
        assert!(!app.state.row_fields.show_estimated_minutes);

        click_popover_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::CheckBox,
            "显示字段：推迟日期",
        );
        assert!(app.state.row_fields.show_defer_date);
        assert_eq!(
            find_node_value(&ctx, Role::CheckBox, "显示字段：推迟日期").as_deref(),
            Some("已勾选")
        );

        click_popover_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::CheckBox,
            "显示字段：始终显示所属项目",
        );
        assert!(app.state.row_fields.show_project_always);
        assert_eq!(
            app.actions.last(),
            Some(&DisplayOptionsAction::SetRowFieldVisibility(
                RowFieldVisibility {
                    show_project_in_cross_views: false,
                    show_project_always: true,
                    show_tags: false,
                    show_estimated_minutes: false,
                    show_defer_date: true,
                }
            ))
        );

        // Click through all sort mode capsules
        for (label, expected) in [
            ("列表排序：截止日期", BuiltInSortMode::DueDateAsc),
            ("列表排序：预计时长", BuiltInSortMode::EstimatedDurationAsc),
            ("列表排序：旗标优先", BuiltInSortMode::FlaggedFirst),
            ("列表排序：标题", BuiltInSortMode::TitleAsc),
            ("列表排序：手动排序", BuiltInSortMode::Manual),
        ] {
            click_popover_node(&mut ctx, &mut target, &mut app, Role::Button, label);
            assert_eq!(app.state.sort_mode, expected);
            assert_eq!(
                app.actions.last(),
                Some(&DisplayOptionsAction::SetBuiltInSortMode(expected))
            );
        }
    }

    #[test]
    fn offscreen_display_popover_150_dpi_no_overflow_or_overlap() {
        for width in [280.0_f32, 324.0_f32] {
            let mut ctx = new_headless_context(Theme::dark());
            let mut target = Offscreen::new(width, 720.0, 1.5).expect("150% DPI offscreen init");
            let mut app = FullPopoverHarness {
                width,
                state: DisplayOptionsState::default(),
                actions: Vec::new(),
            };
            settle_popover(&mut ctx, &mut target, &mut app);

            let checkboxes = [
                "显示字段：跨视图显示所属项目",
                "显示字段：标签",
                "显示字段：预计时长",
                "显示字段：推迟日期",
                "显示字段：始终显示所属项目",
            ];
            let mut cb_bounds = Vec::new();
            for label in checkboxes {
                let b = find_node_bounds(&ctx, Role::CheckBox, label)
                    .unwrap_or_else(|| panic!("checkbox '{label}' missing at width {width}"));
                assert!(
                    b.x0 >= 0.0 && b.x1 <= f64::from(width) + 0.5,
                    "checkbox '{label}' overflowed width {width}: {b:?}"
                );
                assert!(
                    (b.x1 - b.x0) >= 80.0 && (b.y1 - b.y0) >= 20.0,
                    "checkbox '{label}' collapsed at 150% DPI: {b:?}"
                );
                cb_bounds.push(b);
            }
            // Sibling columns on row 1 and row 2 must not overlap horizontally
            assert!(cb_bounds[0].x1 <= cb_bounds[1].x0 + 0.5);
            assert!(cb_bounds[2].x1 <= cb_bounds[3].x0 + 0.5);

            let sort_buttons = [
                "列表排序：手动排序",
                "列表排序：截止日期",
                "列表排序：预计时长",
                "列表排序：旗标优先",
                "列表排序：标题",
            ];
            let mut sort_bounds = Vec::new();
            for label in sort_buttons {
                let b = find_node_bounds(&ctx, Role::Button, label)
                    .unwrap_or_else(|| panic!("sort button '{label}' missing at width {width}"));
                assert!(
                    b.x0 >= 0.0 && b.x1 <= f64::from(width) + 0.5,
                    "sort button '{label}' overflowed width {width}: {b:?}"
                );
                assert!(
                    (b.x1 - b.x0) >= 60.0 && (b.y1 - b.y0) >= 20.0,
                    "sort button '{label}' collapsed at 150% DPI: {b:?}"
                );
                sort_bounds.push(b);
            }
            // Row 1 sort buttons non-overlapping; Row 2 sort buttons non-overlapping & below Row 1
            assert!(sort_bounds[0].x1 <= sort_bounds[1].x0 + 0.5);
            assert!(sort_bounds[1].x1 <= sort_bounds[2].x0 + 0.5);
            assert!(sort_bounds[3].x1 <= sort_bounds[4].x0 + 0.5);
            assert!(sort_bounds[3].y0 >= sort_bounds[0].y1 - 0.5);
        }
    }

    #[test]
    fn offscreen_display_popover_30_frame_steady_state_zero_repaint() {
        for theme in [Theme::light(), Theme::dark()] {
            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(340.0, 680.0, 1.0).expect("offscreen init");
            let mut app = FullPopoverHarness {
                width: 324.0,
                state: DisplayOptionsState::default()
                    .with_sort_mode(BuiltInSortMode::DueDateAsc)
                    .with_row_fields(RowFieldVisibility {
                        show_defer_date: true,
                        ..RowFieldVisibility::default()
                    }),
                actions: Vec::new(),
            };
            // Warm up initial layout frames
            settle_popover(&mut ctx, &mut target, &mut app);

            // Assert 30 consecutive idle frames request zero repaints
            for frame_idx in 0..30 {
                let outcome = ctx.frame(&mut target, &mut app);
                assert!(
                    !outcome.repaint,
                    "display popover requested unexpected repaint on steady-state frame {frame_idx}"
                );
            }
        }
    }

    #[test]
    fn offscreen_unselected_row_meta_chips_renders_light_dark_and_preserves_title() {
        struct UnselectedRowHarness {
            item: TaskItemView,
            visibility: RowFieldVisibility,
            is_cross_project_view: bool,
            chip_clicked_count: usize,
        }

        impl App for UnselectedRowHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.row()
                    .w(620)
                    .px(12)
                    .py(6)
                    .gap(8)
                    .items_center()
                    .children(|ui| {
                        ui.text(&self.item.task.title)
                            .text_size(14)
                            .w_fill()
                            .truncate();
                        if render_unselected_row_meta_chips(
                            ui,
                            &self.item,
                            self.visibility,
                            self.is_cross_project_view,
                            2026,
                        ) {
                            self.chip_clicked_count += 1;
                        }
                    });
            }
        }

        let item = make_test_task_item(TestTaskSpec {
            title: "完成跨区域容灾演练与验收评审报告",
            project_title: Some("2026年度基础设施全面升级与高可用重构专项"),
            tags: &["办公室", "高优先级", "等待法务", "会议"],
            defer: Some("2026-12-10"),
            estimated_minutes: Some(90),
            ..Default::default()
        });
        let visibility = RowFieldVisibility {
            show_defer_date: true,
            ..RowFieldVisibility::default()
        };

        for theme in [Theme::light(), Theme::dark()] {
            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(640.0, 120.0, 1.0).expect("offscreen init");
            let mut app = UnselectedRowHarness {
                item: item.clone(),
                visibility,
                is_cross_project_view: true,
                chip_clicked_count: 0,
            };
            for _ in 0..3 {
                assert!(ctx.frame(&mut target, &mut app).drawn);
            }

            let find_label_value_bounds = |ctx: &Context, text: &str| -> Option<AccessRect> {
                let tree = ctx.accessibility();
                tree.nodes
                    .iter()
                    .find(|(_, node)| node.role() == Role::Label && node.value() == Some(text))
                    .and_then(|(_, node)| node.bounds())
            };

            // Title remains visible with healthy width (not crushed by chips)
            let title_bounds = find_label_value_bounds(&ctx, "完成跨区域容灾演练与验收评审报告")
                .expect("task title label should render");
            assert!(
                (title_bounds.x1 - title_bounds.x0) >= 80.0,
                "task title must retain readable width beside chips, got {:?}",
                title_bounds
            );

            // First 2 tags + `+2` overflow + `1h 30m` + defer chip render; 3rd & 4th tags stay folded
            assert!(has_label_text(&ctx, "办公室"));
            assert!(has_label_text(&ctx, "高优先级"));
            assert!(has_label_text(&ctx, "+2"));
            assert!(!has_label_text(&ctx, "等待法务"));
            assert!(!has_label_text(&ctx, "会议"));
            assert!(has_label_text(&ctx, "1h 30m"));
            assert!(has_label_text(&ctx, "推迟 12/10"));

            // Click `+2` overflow chip -> bubbles click back to row caller
            let overflow_bounds =
                find_label_value_bounds(&ctx, "+2").expect("+2 overflow chip should exist");
            assert!(
                overflow_bounds.x1 <= 620.5,
                "chips must remain inside row width: {overflow_bounds:?}"
            );
            let center = (
                ((overflow_bounds.x0 + overflow_bounds.x1) / 2.0) as f32,
                ((overflow_bounds.y0 + overflow_bounds.y1) / 2.0) as f32,
            );
            ctx.input.pointer = Some(center);
            ctx.input.pressed = true;
            ctx.input.down = true;
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.released = true;
            ctx.input.down = false;
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert!(
                app.chip_clicked_count >= 1,
                "clicking a compact meta chip must bubble click to select the task row"
            );
        }
    }

    // -----------------------------------------------------------------------
    // OPT-27: Per-View Display Options, Fluid Two-Line & Project Grouping Tests
    // -----------------------------------------------------------------------

    #[test]
    fn per_view_display_store_isolates_views_and_persists_across_sqlite() {
        use std::collections::HashSet;

        use fovea_core::Storage;

        use super::{
            PER_VIEW_DISPLAY_VIEWS, PerViewDisplayStore, RowDensity, SETTING_PER_VIEW_DISPLAY_V1,
            ViewDisplayConfig, VisibilityFilter,
        };

        let mut store = PerViewDisplayStore::new();
        assert_eq!(
            store.get(BuiltInView::Inbox).visibility_filter,
            VisibilityFilter::Remaining
        );
        assert_eq!(
            store.get(BuiltInView::Tags).visibility_filter,
            VisibilityFilter::Available
        );
        assert!(!store.is_customized(BuiltInView::Inbox));
        assert!(!store.is_customized(BuiltInView::Tags));

        // Configure Inbox: Remaining + Manual + CompactSingleLine
        let inbox_cfg = ViewDisplayConfig {
            visibility_filter: VisibilityFilter::Remaining,
            sort_mode: BuiltInSortMode::Manual,
            row_fields: RowFieldVisibility {
                show_defer_date: true,
                ..RowFieldVisibility::default()
            },
            row_density: RowDensity::CompactSingleLine,
            group_by_project: false,
        };
        assert!(store.set(BuiltInView::Inbox, inbox_cfg));

        // Configure Tags: Available + EstimatedDurationAsc + group_by_project + FluidTwoLine
        let tags_cfg = ViewDisplayConfig {
            visibility_filter: VisibilityFilter::Available,
            sort_mode: BuiltInSortMode::EstimatedDurationAsc,
            row_fields: RowFieldVisibility {
                show_project_in_cross_views: true,
                show_project_always: true,
                show_tags: false,
                show_estimated_minutes: true,
                show_defer_date: true,
            },
            row_density: RowDensity::FluidTwoLine,
            group_by_project: true,
        };
        assert!(store.set(BuiltInView::Tags, tags_cfg));

        // Verify Flagged & Projects remain untouched at their defaults
        assert_eq!(
            store.get(BuiltInView::Flagged),
            ViewDisplayConfig::default_for_view(BuiltInView::Flagged)
        );
        assert_eq!(
            store.get(BuiltInView::Projects),
            ViewDisplayConfig::default_for_view(BuiltInView::Projects)
        );
        assert!(store.is_customized(BuiltInView::Tags));
        assert!(
            store
                .get(BuiltInView::Tags)
                .effective_group_by_project(BuiltInView::Tags)
        );
        assert!(
            !store
                .get(BuiltInView::Tags)
                .effective_group_by_project(BuiltInView::Inbox)
        );

        // Persist into SQLite `settings` and restore into a brand-new store
        let mut storage = Storage::open_in_memory().expect("in-memory sqlite");
        store
            .save_to_storage(&mut storage)
            .expect("save per-view display store");
        let raw = storage
            .get_setting_string(SETTING_PER_VIEW_DISPLAY_V1)
            .expect("read setting")
            .expect("per-view display setting must be stored");
        assert!(raw.contains("inbox:"));
        assert!(raw.contains("tags:"));

        let restored = PerViewDisplayStore::load_from_storage(&storage).expect("reload store");
        assert_eq!(restored.get(BuiltInView::Inbox), inbox_cfg);
        assert_eq!(restored.get(BuiltInView::Tags), tags_cfg);
        for view in PER_VIEW_DISPLAY_VIEWS {
            assert_eq!(restored.get(view), store.get(view));
        }

        // Resetting Tags only resets Tags, never touching Inbox
        let reset_tags = store.reset_view(BuiltInView::Tags);
        assert_eq!(
            reset_tags,
            ViewDisplayConfig::default_for_view(BuiltInView::Tags)
        );
        assert_eq!(store.get(BuiltInView::Inbox), inbox_cfg);
        let _ = HashSet::<String>::new();
    }

    #[test]
    fn per_view_display_store_migrates_legacy_global_settings_smoothly() {
        use fovea_core::Storage;

        use super::{
            PER_VIEW_DISPLAY_VIEWS, PerViewDisplayStore, RowDensity, SETTING_PER_VIEW_DISPLAY_V1,
            VisibilityFilter,
        };

        let mut storage = Storage::open_in_memory().expect("in-memory sqlite");
        let legacy_fields = RowFieldVisibility {
            show_project_in_cross_views: true,
            show_project_always: true,
            show_tags: false,
            show_estimated_minutes: true,
            show_defer_date: true,
        };
        storage
            .set_setting_string(
                SETTING_ROW_FIELD_VISIBILITY,
                &legacy_fields.to_persisted_string(),
            )
            .expect("write legacy row fields");
        storage
            .set_setting_string(
                SETTING_BUILTIN_SORT_MODE,
                BuiltInSortMode::DueDateAsc.as_str(),
            )
            .expect("write legacy sort mode");

        // New key is absent: load must migrate legacy globals smoothly across all views
        assert!(
            storage
                .get_setting_string(SETTING_PER_VIEW_DISPLAY_V1)
                .unwrap()
                .is_none()
        );
        let migrated = PerViewDisplayStore::load_from_storage(&storage).expect("migrate legacy");
        for view in PER_VIEW_DISPLAY_VIEWS {
            let cfg = migrated.get(view);
            assert_eq!(cfg.row_fields, legacy_fields);
            assert_eq!(cfg.sort_mode, BuiltInSortMode::DueDateAsc);
            assert_eq!(cfg.row_density, RowDensity::CompactSingleLine);
            let expected_filter = if view == BuiltInView::Tags {
                VisibilityFilter::Available
            } else {
                VisibilityFilter::Remaining
            };
            assert_eq!(cfg.visibility_filter, expected_filter);
        }

        // Once saved under the new key, subsequent loads read per-view overrides directly
        let mut updated = migrated;
        updated.get_mut(BuiltInView::Inbox).sort_mode = BuiltInSortMode::TitleAsc;
        updated
            .save_to_storage(&mut storage)
            .expect("save migrated store");
        let reloaded = PerViewDisplayStore::load_from_storage(&storage).expect("reload v1");
        assert_eq!(
            reloaded.get(BuiltInView::Inbox).sort_mode,
            BuiltInSortMode::TitleAsc
        );
        assert_eq!(
            reloaded.get(BuiltInView::Flagged).sort_mode,
            BuiltInSortMode::DueDateAsc
        );
    }

    #[test]
    fn group_tasks_by_project_orders_projects_places_inbox_last_and_respects_collapse() {
        use std::collections::HashSet;

        use super::{
            GroupedTaskListRow, INBOX_PROJECT_GROUP_KEY, group_tasks_by_project, project_group_key,
        };

        let proj_a = Uuid::new_v4();
        let proj_b = Uuid::new_v4();

        let make_item = |title: &str, pid: Option<Uuid>, ptitle: Option<&str>| {
            let now = UtcTimestamp::parse("2026-12-08T10:00:00.000Z").unwrap();
            TaskItemView {
                task: Task {
                    id: Uuid::new_v4(),
                    title: title.to_string(),
                    note: None,
                    project_id: pid,
                    parent_task_id: None,
                    order_mode: OrderMode::Parallel,
                    sort_key: "a0".to_string(),
                    flagged: false,
                    defer_at: None,
                    planned_at: None,
                    due_at: None,
                    estimated_minutes: None,
                    repeat_rule: None,
                    completed_at: None,
                    dropped_at: None,
                    created_at: now.clone(),
                    modified_at: now,
                    deleted_at: None,
                    notification_offsets_json: None,
                },
                tags: Vec::new(),
                effective: EffectiveTaskAttributes::default(),
                due_soon_days: 2,
                availability: TaskAvailability::Available,
                block_reason: None,
                is_next_action: false,
                project_title: ptitle.map(str::to_string),
                project_type: pid.map(|_| ProjectType::Parallel),
                project_status: None,
                has_closed_ancestor: false,
                depth: 0,
                subtask_count: 0,
                completed_subtask_count: 0,
            }
        };

        let items = vec![
            make_item("收件箱零散项 1", None, None),
            make_item("项目 B 任务 1", Some(proj_b), Some("前端重构")),
            make_item("项目 A 任务 1", Some(proj_a), Some("后端内核")),
            make_item("收件箱零散项 2", None, None),
            make_item("项目 A 任务 2", Some(proj_a), Some("后端内核")),
        ];

        // Explicit project order: proj_a before proj_b, unassigned placed in「收件箱」group at end
        let collapsed = HashSet::new();
        let rows = group_tasks_by_project(&items, Some(&[proj_a, proj_b]), &collapsed);
        let labels: Vec<String> = rows
            .iter()
            .map(|r| match r {
                GroupedTaskListRow::GroupHeader(h) => format!("H:{}({})", h.title, h.task_count),
                GroupedTaskListRow::Task { item, .. } => format!("T:{}", item.task.title),
            })
            .collect();
        assert_eq!(
            labels,
            vec![
                "H:后端内核(2)",
                "T:项目 A 任务 1",
                "T:项目 A 任务 2",
                "H:前端重构(1)",
                "T:项目 B 任务 1",
                "H:收件箱(2)",
                "T:收件箱零散项 1",
                "T:收件箱零散项 2",
            ]
        );

        // Collapse proj_a and Inbox: headers remain with accurate counts, child tasks hidden
        let mut collapsed = HashSet::new();
        collapsed.insert(project_group_key(Some(proj_a)));
        collapsed.insert(INBOX_PROJECT_GROUP_KEY.to_string());
        let rows_collapsed = group_tasks_by_project(&items, Some(&[proj_a, proj_b]), &collapsed);
        let labels_collapsed: Vec<String> = rows_collapsed
            .iter()
            .map(|r| match r {
                GroupedTaskListRow::GroupHeader(h) => format!("H:{}({})", h.title, h.task_count),
                GroupedTaskListRow::Task { item, .. } => format!("T:{}", item.task.title),
            })
            .collect();
        assert_eq!(
            labels_collapsed,
            vec![
                "H:后端内核(2)",
                "H:前端重构(1)",
                "T:项目 B 任务 1",
                "H:收件箱(2)",
            ]
        );
    }

    #[test]
    fn offscreen_per_view_display_popover_switches_density_group_by_project_and_resets_default() {
        use super::{
            PerViewDisplayAction, PerViewDisplayStore, RowDensity, ViewDisplayConfig,
            render_display_options_panel_per_view,
        };

        struct PerViewPopoverHarness {
            active_view: BuiltInView,
            store: PerViewDisplayStore,
            due_soon: DisplayOptionsState,
            actions: Vec<PerViewDisplayAction>,
        }

        impl App for PerViewPopoverHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().w(340).p(8).children(|ui| {
                    let cfg = self.store.get_mut(self.active_view);
                    let emitted = render_display_options_panel_per_view(
                        ui,
                        self.active_view,
                        cfg,
                        &mut self.due_soon,
                    );
                    self.actions.extend(emitted);
                });
            }
        }

        let mut ctx = new_headless_context(Theme::light());
        let mut target = Offscreen::new(380.0, 820.0, 1.0).unwrap();
        let mut app = PerViewPopoverHarness {
            active_view: BuiltInView::Tags,
            store: PerViewDisplayStore::new(),
            due_soon: DisplayOptionsState::default(),
            actions: Vec::new(),
        };

        for _ in 0..3 {
            assert!(ctx.frame(&mut target, &mut app).drawn);
        }

        // Header clearly displays current view + independent save note
        assert!(has_label_text(&ctx, "当前视图：标签（独立保存）"));
        // Cross-project view (`Tags`) exposes "按所属项目分组" checkbox
        assert!(find_node_bounds(&ctx, Role::CheckBox, "显示选项：按所属项目分组").is_some());

        // Switch density to FluidTwoLine
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行布局密度：流体双行",
        );
        assert_eq!(
            app.store.get(BuiltInView::Tags).row_density,
            RowDensity::FluidTwoLine
        );

        // Enable group_by_project
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::CheckBox,
            "显示选项：按所属项目分组",
        );
        assert!(app.store.get(BuiltInView::Tags).group_by_project);

        // Switch active view to Inbox: Inbox retains its own defaults and hides project grouping
        app.active_view = BuiltInView::Inbox;
        for _ in 0..3 {
            assert!(ctx.frame(&mut target, &mut app).drawn);
        }
        assert!(has_label_text(&ctx, "当前视图：收件箱（独立保存）"));
        assert!(find_node_bounds(&ctx, Role::CheckBox, "显示选项：按所属项目分组").is_none());
        assert_eq!(
            app.store.get(BuiltInView::Inbox).row_density,
            RowDensity::CompactSingleLine
        );

        // Switch back to Tags and click [恢复默认]
        app.active_view = BuiltInView::Tags;
        for _ in 0..3 {
            assert!(ctx.frame(&mut target, &mut app).drawn);
        }
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "恢复默认显示选项：标签",
        );
        assert_eq!(
            app.store.get(BuiltInView::Tags),
            ViewDisplayConfig::default_for_view(BuiltInView::Tags)
        );
        assert!(app.actions.iter().any(|a| matches!(
            a,
            PerViewDisplayAction::ResetViewToDefault {
                view: BuiltInView::Tags,
                ..
            }
        )));
    }

    #[test]
    fn offscreen_fluid_two_line_and_project_group_header_150_dpi_light_dark_steady_state() {
        use std::collections::HashSet;

        use super::{
            GroupedTaskListRow, PerViewDisplayStore, RowDensity, group_tasks_by_project,
            render_display_options_panel_per_view, render_project_group_header,
            render_unselected_fluid_two_line_row_with_palette,
        };
        use crate::theme::Palette;

        let proj_id = Uuid::new_v4();
        let now = UtcTimestamp::parse("2026-12-08T09:00:00.000Z").unwrap();
        let tag_work = Tag {
            id: Uuid::new_v4(),
            title: "办公桌".to_string(),
            sort_key: "a0".to_string(),
            parent_tag_id: None,
            status: TagStatus::Active,
            children_mutually_exclusive: false,
            created_at: now.clone(),
            modified_at: now.clone(),
            deleted_at: None,
        };
        let items = vec![
            TaskItemView {
                task: Task {
                    id: Uuid::new_v4(),
                    title: "梳理架构评审材料".to_string(),
                    note: Some("汇总性能基线与监控指标".to_string()),
                    project_id: Some(proj_id),
                    parent_task_id: None,
                    order_mode: OrderMode::Parallel,
                    sort_key: "a0".to_string(),
                    flagged: true,
                    defer_at: Some(normalize_defer_at("2026-12-09").unwrap()),
                    planned_at: Some(normalize_defer_at("2026-12-10").unwrap()),
                    due_at: Some(normalize_due_at("2026-12-12").unwrap()),
                    estimated_minutes: Some(45),
                    repeat_rule: None,
                    completed_at: None,
                    dropped_at: None,
                    created_at: now.clone(),
                    modified_at: now.clone(),
                    deleted_at: None,
                    notification_offsets_json: None,
                },
                tags: vec![tag_work],
                effective: EffectiveTaskAttributes {
                    effective_defer_at: Some(normalize_defer_at("2026-12-09").unwrap()),
                    effective_planned_at: Some(normalize_defer_at("2026-12-10").unwrap()),
                    effective_due_at: Some(normalize_due_at("2026-12-12").unwrap()),
                    effective_flagged: true,
                    ..EffectiveTaskAttributes::default()
                },
                due_soon_days: 2,
                availability: TaskAvailability::Available,
                block_reason: None,
                is_next_action: true,
                project_title: Some("Q4 架构升级".to_string()),
                project_type: Some(ProjectType::Parallel),
                project_status: None,
                has_closed_ancestor: false,
                depth: 0,
                subtask_count: 0,
                completed_subtask_count: 0,
            },
            TaskItemView {
                task: Task {
                    id: Uuid::new_v4(),
                    title: "收件箱待整理事项".to_string(),
                    note: None,
                    project_id: None,
                    parent_task_id: None,
                    order_mode: OrderMode::Parallel,
                    sort_key: "a1".to_string(),
                    flagged: false,
                    defer_at: None,
                    planned_at: None,
                    due_at: None,
                    estimated_minutes: Some(15),
                    repeat_rule: None,
                    completed_at: None,
                    dropped_at: None,
                    created_at: now.clone(),
                    modified_at: now,
                    deleted_at: None,
                    notification_offsets_json: None,
                },
                tags: Vec::new(),
                effective: EffectiveTaskAttributes::default(),
                due_soon_days: 2,
                availability: TaskAvailability::Available,
                block_reason: None,
                is_next_action: false,
                project_title: None,
                project_type: None,
                project_status: None,
                has_closed_ancestor: false,
                depth: 0,
                subtask_count: 0,
                completed_subtask_count: 0,
            },
        ];

        struct FluidGroupedHarness {
            store: PerViewDisplayStore,
            due_soon: DisplayOptionsState,
            items: Vec<TaskItemView>,
            collapsed: HashSet<String>,
        }

        impl App for FluidGroupedHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                let palette = Palette::from_theme(&ui.theme());
                let cfg = self.store.get_mut(BuiltInView::Tags);
                ui.row().fill().p(10).gap(12).children(|ui| {
                    ui.column().w(330).children(|ui| {
                        let _ = render_display_options_panel_per_view(
                            ui,
                            BuiltInView::Tags,
                            cfg,
                            &mut self.due_soon,
                        );
                    });
                    ui.column().w_fill().gap(4).children(|ui| {
                        let rows = group_tasks_by_project(&self.items, None, &self.collapsed);
                        for row in rows {
                            match row {
                                GroupedTaskListRow::GroupHeader(header) => {
                                    let is_col = self.collapsed.contains(&header.group_key);
                                    if render_project_group_header(ui, &palette, &header, is_col) {
                                        if is_col {
                                            self.collapsed.remove(&header.group_key);
                                        } else {
                                            self.collapsed.insert(header.group_key);
                                        }
                                    }
                                }
                                GroupedTaskListRow::Task { item, .. } => {
                                    let _ = render_unselected_fluid_two_line_row_with_palette(
                                        ui,
                                        &palette,
                                        &item,
                                        cfg.row_fields,
                                        true,
                                        2026,
                                    );
                                }
                            }
                        }
                    });
                });
            }
        }

        for (theme_name, theme) in [("light", Theme::light()), ("dark", Theme::dark())] {
            let mut store = PerViewDisplayStore::new();
            store.get_mut(BuiltInView::Tags).row_density = RowDensity::FluidTwoLine;
            store.get_mut(BuiltInView::Tags).group_by_project = true;
            store.get_mut(BuiltInView::Tags).row_fields.show_defer_date = true;

            let mut app = FluidGroupedHarness {
                store,
                due_soon: DisplayOptionsState::default(),
                items: items.clone(),
                collapsed: HashSet::new(),
            };
            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(980.0, 840.0, 1.5).unwrap();

            for _ in 0..4 {
                assert!(ctx.frame(&mut target, &mut app).drawn);
            }

            assert!(has_label_text(&ctx, "当前视图：标签（独立保存）"));
            assert!(has_label_text(&ctx, "Q4 架构升级"));
            assert!(has_label_text(&ctx, "收件箱"));
            assert!(has_label_text(&ctx, "梳理架构评审材料"));
            assert!(has_label_text(&ctx, "45m"));
            assert!(has_label_text(&ctx, "办公桌"));

            // 30 consecutive steady-state frames at 150% DPI must report `repaint == false`
            for frame_idx in 0..30 {
                let out = ctx.frame(&mut target, &mut app);
                assert!(
                    !out.repaint,
                    "{theme_name} 150% DPI fluid+grouped steady-state frame #{frame_idx} must keep repaint == false"
                );
            }
        }
    }
}
