//! Main-list subtask tree (Action Group) collapse/expand state machine, keyboard navigation
//! helpers, and compact `▸/▾` + `m/n` progress pill UI components (`OPT-10`).
//!
//! Designed for zero-allocation steady-state filtering over 5,000+ virtualized task rows and
//! boundary-safe behavior under filtered views (e.g. Next Actions, Tags, Flagged) where a
//! subtask's parent may be absent from the active slice.

use std::collections::{HashMap, HashSet};

use cpui::{Color, CursorIcon, Key, Response, Style, Theme, Ui};
use fovea_core::TaskItemView;
use uuid::Uuid;

use crate::theme::Palette;
use crate::widgets::chevron_toggle_button_with_response;

/// Fixed logical square size (`18×18`) for both the interactive disclosure chevron and its
/// transparent leaf spacer so sibling status circles stay vertically aligned to the pixel.
pub const SUBTASK_CHEVRON_SIZE: f32 = 18.0;

/// Defensive upper bound on ancestor walks so malformed cyclic parent maps can never hang.
const MAX_ANCESTOR_WALK: usize = 1024;

/// Trait abstracting read-only parent lookups for [`SubtaskTreeState::expand_ancestors_of`].
pub trait ParentMapLookup {
    /// Returns the direct parent task UUID of `id`, or `None` if `id` is a root task or unknown.
    fn parent_of(&self, id: Uuid) -> Option<Uuid>;
}

impl ParentMapLookup for HashMap<Uuid, Option<Uuid>> {
    fn parent_of(&self, id: Uuid) -> Option<Uuid> {
        self.get(&id).copied().flatten()
    }
}

impl ParentMapLookup for HashMap<Uuid, Uuid> {
    fn parent_of(&self, id: Uuid) -> Option<Uuid> {
        self.get(&id).copied()
    }
}

impl ParentMapLookup for [TaskItemView] {
    fn parent_of(&self, id: Uuid) -> Option<Uuid> {
        self.iter()
            .find(|item| item.task.id == id)
            .and_then(|item| item.task.parent_task_id)
    }
}

/// Builds a `task_id -> parent_task_id` lookup table from a slice of hydrated [`TaskItemView`]s.
pub fn build_parent_map(items: &[TaskItemView]) -> HashMap<Uuid, Option<Uuid>> {
    items
        .iter()
        .map(|item| (item.task.id, item.task.parent_task_id))
        .collect()
}

/// Pure in-memory collapse/expand state machine for Action Groups in Fovea's main task list.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct SubtaskTreeState {
    collapsed_tasks: HashSet<Uuid>,
}

impl SubtaskTreeState {
    /// Creates an empty [`SubtaskTreeState`] where all action groups are expanded.
    pub fn new() -> Self {
        Self {
            collapsed_tasks: HashSet::new(),
        }
    }

    /// Returns `true` when action group `id` is currently collapsed.
    pub fn is_collapsed(&self, id: Uuid) -> bool {
        self.collapsed_tasks.contains(&id)
    }

    /// Toggles collapse state of `id` and returns its new collapsed state (`true` = collapsed).
    pub fn toggle(&mut self, id: Uuid) -> bool {
        if self.collapsed_tasks.remove(&id) {
            false
        } else {
            self.collapsed_tasks.insert(id);
            true
        }
    }

    /// Marks `id` as collapsed. Returns `true` if the state changed (it was previously expanded).
    pub fn collapse(&mut self, id: Uuid) -> bool {
        self.collapsed_tasks.insert(id)
    }

    /// Marks `id` as expanded. Returns `true` if the state changed (it was previously collapsed).
    pub fn expand(&mut self, id: Uuid) -> bool {
        self.collapsed_tasks.remove(&id)
    }

    /// Collapses every task ID yielded by `ids`.
    pub fn collapse_all(&mut self, ids: impl IntoIterator<Item = Uuid>) {
        self.collapsed_tasks.extend(ids);
    }

    /// Collapses every task in `items` that currently owns direct subtasks (`subtask_count > 0`).
    pub fn collapse_all_action_groups(&mut self, items: &[TaskItemView]) {
        self.collapsed_tasks.extend(
            items
                .iter()
                .filter(|item| item.subtask_count > 0)
                .map(|item| item.task.id),
        );
    }

    /// Expands all currently collapsed action groups.
    pub fn expand_all(&mut self) {
        self.collapsed_tasks.clear();
    }

    /// Expands every collapsed ancestor of `target_id` using `parent_map` so jumping to or
    /// selecting a deeply nested subtask immediately reveals it without altering `target_id`'s
    /// own collapse state.
    ///
    /// Returns `true` if at least one ancestor was expanded.
    pub fn expand_ancestors_of<P: ParentMapLookup + ?Sized>(
        &mut self,
        target_id: Uuid,
        parent_map: &P,
    ) -> bool {
        if self.collapsed_tasks.is_empty() {
            return false;
        }
        let mut changed = false;
        let mut current = parent_map.parent_of(target_id);
        let mut visited: Option<HashSet<Uuid>> = None;
        let mut steps = 0usize;

        while let Some(ancestor_id) = current {
            if ancestor_id == target_id || steps >= MAX_ANCESTOR_WALK {
                break;
            }
            if steps >= 8 {
                let seen = visited.get_or_insert_with(HashSet::new);
                if !seen.insert(ancestor_id) {
                    break;
                }
            }
            if self.collapsed_tasks.remove(&ancestor_id) {
                changed = true;
            }
            current = parent_map.parent_of(ancestor_id);
            steps += 1;
        }
        changed
    }

    /// Retains only collapsed task IDs present in `valid_ids`, pruning deleted or leaf tasks.
    pub fn retain_valid(&mut self, valid_ids: &HashSet<Uuid>) {
        self.collapsed_tasks.retain(|id| valid_ids.contains(id));
    }

    /// Returns the number of currently collapsed task IDs.
    pub fn collapsed_count(&self) -> usize {
        self.collapsed_tasks.len()
    }

    /// Returns a read-only view of all currently collapsed task IDs.
    pub fn collapsed_ids(&self) -> &HashSet<Uuid> {
        &self.collapsed_tasks
    }

    /// Filters `items` (in pre-order outline sequence) to only those visible under this collapse
    /// state. Delegates to [`filter_visible_tree_items`].
    pub fn filter_visible_items<'a>(&self, items: &'a [TaskItemView]) -> Vec<&'a TaskItemView> {
        filter_visible_tree_items(items, self)
    }

    /// If `selected_task_id` is hidden because a present ancestor in `items` is collapsed, returns
    /// the nearest visible collapsed ancestor `Uuid` so selection can cleanly move up to it.
    pub fn visible_ancestor_for_hidden_selection(
        &self,
        items: &[TaskItemView],
        selected_task_id: Uuid,
    ) -> Option<Uuid> {
        visible_ancestor_for_hidden_selection(items, self, selected_task_id)
    }

    /// Returns the visible ancestor `Uuid` if `selected_task_id` is hidden by a collapsed ancestor
    /// in `items`, otherwise returns `selected_task_id` unchanged.
    pub fn resolve_selection_after_collapse(
        &self,
        items: &[TaskItemView],
        selected_task_id: Option<Uuid>,
    ) -> Option<Uuid> {
        let id = selected_task_id?;
        Some(
            self.visible_ancestor_for_hidden_selection(items, id)
                .unwrap_or(id),
        )
    }
}

/// O(N) visible-tree pruning into a reusable index buffer (zero extra heap allocations in the
/// steady state when no collapsed task appears in `items`).
///
/// Expects `items` in outline pre-order (any parent present in `items` precedes its descendants).
///
/// Boundary safety: if a task's parent is absent from `items` (for example in Next Actions, Tags,
/// or Flagged filtered slices), the task is **never** falsely hidden even if that absent parent is
/// recorded in `state.collapsed_tasks`.
pub fn filter_visible_tree_indices_into(
    items: &[TaskItemView],
    state: &SubtaskTreeState,
    out: &mut Vec<usize>,
) {
    out.clear();
    if items.is_empty() {
        return;
    }
    out.reserve(items.len());

    if state.collapsed_tasks.is_empty() {
        out.extend(0..items.len());
        return;
    }

    // Lazily allocated only if at least one collapsed task is actually present in `items`.
    // Maps each present collapsed ancestor and every hidden descendant to the nearest visible
    // collapsed ancestor UUID.
    let mut hidden_ancestor_of: Option<HashMap<Uuid, Uuid>> = None;

    for (idx, item) in items.iter().enumerate() {
        let visible_collapsed_ancestor = item.task.parent_task_id.and_then(|pid| {
            hidden_ancestor_of
                .as_ref()
                .and_then(|m| m.get(&pid).copied())
        });

        if let Some(ancestor_id) = visible_collapsed_ancestor {
            if let Some(map) = hidden_ancestor_of.as_mut() {
                map.insert(item.task.id, ancestor_id);
            }
            continue;
        }

        out.push(idx);
        if state.collapsed_tasks.contains(&item.task.id) {
            hidden_ancestor_of
                .get_or_insert_with(HashMap::new)
                .insert(item.task.id, item.task.id);
        }
    }
}

/// O(N) visible-tree pruning returning the indices of all visible items in `items`.
pub fn filter_visible_tree_indices(items: &[TaskItemView], state: &SubtaskTreeState) -> Vec<usize> {
    let mut indices = Vec::with_capacity(items.len());
    filter_visible_tree_indices_into(items, state, &mut indices);
    indices
}

/// O(N) visible-tree pruning returning references to all visible [`TaskItemView`]s in `items`.
///
/// Skips any descendant whose ancestor is both present in `items` and collapsed in `state`.
/// Never hides tasks whose collapsed parent is absent from a filtered view slice.
pub fn filter_visible_tree_items<'a>(
    items: &'a [TaskItemView],
    state: &SubtaskTreeState,
) -> Vec<&'a TaskItemView> {
    if state.collapsed_tasks.is_empty() {
        return items.iter().collect();
    }

    let mut out = Vec::with_capacity(items.len());
    let mut hidden_ancestor_of: Option<HashMap<Uuid, Uuid>> = None;

    for item in items {
        let visible_collapsed_ancestor = item.task.parent_task_id.and_then(|pid| {
            hidden_ancestor_of
                .as_ref()
                .and_then(|m| m.get(&pid).copied())
        });

        if let Some(ancestor_id) = visible_collapsed_ancestor {
            if let Some(map) = hidden_ancestor_of.as_mut() {
                map.insert(item.task.id, ancestor_id);
            }
            continue;
        }

        out.push(item);
        if state.collapsed_tasks.contains(&item.task.id) {
            hidden_ancestor_of
                .get_or_insert_with(HashMap::new)
                .insert(item.task.id, item.task.id);
        }
    }

    out
}

/// If `selected_task_id` is hidden under a present collapsed ancestor in `items`, returns that
/// nearest visible collapsed ancestor's `Uuid` so selection focus moves cleanly onto it.
///
/// Returns `None` if `selected_task_id` is visible, if `state` has no collapsed tasks, or if
/// `selected_task_id` does not appear in `items`.
pub fn visible_ancestor_for_hidden_selection(
    items: &[TaskItemView],
    state: &SubtaskTreeState,
    selected_task_id: Uuid,
) -> Option<Uuid> {
    if state.collapsed_tasks.is_empty() {
        return None;
    }

    let mut hidden_ancestor_of: Option<HashMap<Uuid, Uuid>> = None;
    for item in items {
        let visible_collapsed_ancestor = item.task.parent_task_id.and_then(|pid| {
            hidden_ancestor_of
                .as_ref()
                .and_then(|m| m.get(&pid).copied())
        });

        if let Some(ancestor_id) = visible_collapsed_ancestor {
            if item.task.id == selected_task_id {
                return Some(ancestor_id);
            }
            if let Some(map) = hidden_ancestor_of.as_mut() {
                map.insert(item.task.id, ancestor_id);
            }
            continue;
        }

        if item.task.id == selected_task_id {
            return None;
        }

        if state.collapsed_tasks.contains(&item.task.id) {
            hidden_ancestor_of
                .get_or_insert_with(HashMap::new)
                .insert(item.task.id, item.task.id);
        }
    }

    None
}

/// Horizontal outline keyboard navigation direction (`ArrowLeft` / `ArrowRight`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TreeKeyDirection {
    Left,
    Right,
}

impl TreeKeyDirection {
    /// Converts a CPUI [`Key`] (`Key::Left` / `Key::Right`) into a [`TreeKeyDirection`].
    pub const fn from_cpui_key(key: Key) -> Option<Self> {
        match key {
            Key::Left => Some(Self::Left),
            Key::Right => Some(Self::Right),
            _ => None,
        }
    }
}

/// Outcome of handling `ArrowLeft` / `ArrowRight` on a selected task row in the main outline.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum TreeKeyOutcome {
    /// Collapsed the currently selected action group.
    Collapsed(Uuid),
    /// Expanded the currently selected action group.
    Expanded(Uuid),
    /// Moved focus upward to the selected task's visible parent task.
    SelectParent(Uuid),
    /// Moved focus downward to the expanded action group's first visible direct child.
    SelectFirstChild(Uuid),
    /// Key had no applicable outline tree action in the current state.
    NoOp,
}

/// Resolves OmniFocus-style `ArrowLeft` / `ArrowRight` outline tree keyboard navigation:
///
/// - `ArrowLeft`:
///   - If the selected task has `subtask_count > 0`, is currently expanded, and has at least one
///     direct child present in `items`, collapses it and returns [`TreeKeyOutcome::Collapsed`].
///   - Otherwise, if the selected task has a visible parent task in `items`, returns
///     [`TreeKeyOutcome::SelectParent`].
/// - `ArrowRight`:
///   - If the selected task has `subtask_count > 0` and is currently collapsed, expands it and
///     returns [`TreeKeyOutcome::Expanded`].
///   - Otherwise, if it is already expanded and the immediately following row in `items` is its
///     direct child, returns [`TreeKeyOutcome::SelectFirstChild`].
pub fn resolve_horizontal_tree_key(
    state: &mut SubtaskTreeState,
    direction: TreeKeyDirection,
    selected_task_id: Uuid,
    items: &[TaskItemView],
) -> TreeKeyOutcome {
    let Some(selected_idx) = items.iter().position(|it| it.task.id == selected_task_id) else {
        return TreeKeyOutcome::NoOp;
    };
    let selected = &items[selected_idx];

    match direction {
        TreeKeyDirection::Left => {
            if selected.subtask_count > 0 && !state.is_collapsed(selected_task_id) {
                let has_present_child = items
                    .get(selected_idx + 1)
                    .is_some_and(|next| next.task.parent_task_id == Some(selected_task_id))
                    || items[selected_idx + 1..]
                        .iter()
                        .any(|it| it.task.parent_task_id == Some(selected_task_id));
                if has_present_child && state.collapse(selected_task_id) {
                    return TreeKeyOutcome::Collapsed(selected_task_id);
                }
            }

            if let Some(parent_id) = selected.task.parent_task_id
                && is_task_visible_in_slice(items, state, parent_id)
            {
                return TreeKeyOutcome::SelectParent(parent_id);
            }

            TreeKeyOutcome::NoOp
        }
        TreeKeyDirection::Right => {
            if selected.subtask_count > 0 {
                if state.is_collapsed(selected_task_id) {
                    if state.expand(selected_task_id) {
                        return TreeKeyOutcome::Expanded(selected_task_id);
                    }
                } else if let Some(next) = items.get(selected_idx + 1)
                    && next.task.parent_task_id == Some(selected_task_id)
                {
                    return TreeKeyOutcome::SelectFirstChild(next.task.id);
                }
            }

            TreeKeyOutcome::NoOp
        }
    }
}

fn is_task_visible_in_slice(
    items: &[TaskItemView],
    state: &SubtaskTreeState,
    target_id: Uuid,
) -> bool {
    if state.collapsed_tasks.is_empty() {
        return items.iter().any(|it| it.task.id == target_id);
    }

    let mut hidden_ancestor_of: Option<HashMap<Uuid, Uuid>> = None;
    for item in items {
        let visible_collapsed_ancestor = item.task.parent_task_id.and_then(|pid| {
            hidden_ancestor_of
                .as_ref()
                .and_then(|m| m.get(&pid).copied())
        });

        if let Some(ancestor_id) = visible_collapsed_ancestor {
            if item.task.id == target_id {
                return false;
            }
            if let Some(map) = hidden_ancestor_of.as_mut() {
                map.insert(item.task.id, ancestor_id);
            }
            continue;
        }

        if item.task.id == target_id {
            return true;
        }

        if state.collapsed_tasks.contains(&item.task.id) {
            hidden_ancestor_of
                .get_or_insert_with(HashMap::new)
                .insert(item.task.id, item.task.id);
        }
    }

    false
}

// ---------------------------------------------------------------------------
// UI Components: Disclosure Chevron & `m/n` Progress Pill
// ---------------------------------------------------------------------------

/// Renders the compact `18×18` subtask disclosure chevron (`▸` / `▾`) for action groups, or an
/// equal-width transparent spacer for leaf tasks so status circles at the same depth stay
/// vertically aligned.
///
/// Returns `(toggled, Some(response))` for action groups (so drag-drop and row-selection click
/// handlers can exclude clicks on the chevron) and `(false, None)` for leaf tasks.
pub(crate) fn render_subtask_disclosure_chevron(
    ui: &mut Ui<'_>,
    task_id: Uuid,
    has_subtasks: bool,
    is_collapsed: bool,
    palette: &Palette,
) -> (bool, Option<Response>) {
    render_subtask_disclosure_chevron_with_title(
        ui,
        task_id,
        "",
        has_subtasks,
        is_collapsed,
        palette,
    )
}

/// Same as [`render_subtask_disclosure_chevron`], attaching a task-specific AccessKit label
/// (`"展开子任务：{title}"` / `"折叠子任务：{title}"`) when `task_title` is non-empty.
pub(crate) fn render_subtask_disclosure_chevron_with_title(
    ui: &mut Ui<'_>,
    task_id: Uuid,
    task_title: &str,
    has_subtasks: bool,
    is_collapsed: bool,
    palette: &Palette,
) -> (bool, Option<Response>) {
    if !has_subtasks {
        ui.container(
            Style::default()
                .w(SUBTASK_CHEVRON_SIZE)
                .h(SUBTASK_CHEVRON_SIZE),
        );
        return (false, None);
    }

    let aria_label = if task_title.is_empty() {
        if is_collapsed {
            "展开子任务".to_string()
        } else {
            "折叠子任务".to_string()
        }
    } else if is_collapsed {
        format!("展开子任务：{task_title}")
    } else {
        format!("折叠子任务：{task_title}")
    };

    let (toggled, resp) = ui.key(("subtask_chevron", task_id), |ui| {
        chevron_toggle_button_with_response(ui, palette, is_collapsed, &aria_label)
    });
    ui.tooltip(
        &resp,
        if is_collapsed {
            "展开子任务 (→)"
        } else {
            "折叠子任务 (←)"
        },
    );
    (toggled, Some(resp))
}

/// Public theme-deriving wrapper around [`render_subtask_disclosure_chevron`].
pub fn render_subtask_disclosure_chevron_for_theme(
    ui: &mut Ui<'_>,
    task_id: Uuid,
    has_subtasks: bool,
    is_collapsed: bool,
) -> (bool, Option<Response>) {
    let palette = Palette::from_theme(&ui.theme());
    render_subtask_disclosure_chevron(ui, task_id, has_subtasks, is_collapsed, &palette)
}

/// Resolved foreground, background, and border colors for the `m/n` subtask progress pill.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct SubtaskProgressStyle {
    pub fg: Color,
    pub bg: Color,
    pub border: Color,
    pub bold: bool,
}

/// Formats the compact `m/n` progress label for an action group, returning `None` when
/// `subtask_count == 0` and clamping `completed_subtask_count` cleanly to `subtask_count`.
pub fn format_subtask_progress_label(
    completed_subtask_count: u32,
    subtask_count: u32,
) -> Option<String> {
    if subtask_count == 0 {
        return None;
    }
    let completed = completed_subtask_count.min(subtask_count);
    Some(format!("{completed}/{subtask_count}"))
}

/// Computes [`SubtaskProgressStyle`] from the active CPUI [`Theme`].
pub fn subtask_progress_style(
    theme: &Theme,
    completed_subtask_count: u32,
    subtask_count: u32,
    is_collapsed: bool,
) -> SubtaskProgressStyle {
    let palette = Palette::from_theme(theme);
    subtask_progress_style_with_palette(
        &palette,
        completed_subtask_count,
        subtask_count,
        is_collapsed,
    )
}

/// Crate-internal helper computing [`SubtaskProgressStyle`] from an already-resolved [`Palette`].
pub(crate) fn subtask_progress_style_with_palette(
    palette: &Palette,
    completed_subtask_count: u32,
    subtask_count: u32,
    is_collapsed: bool,
) -> SubtaskProgressStyle {
    let all_done = subtask_count > 0 && completed_subtask_count >= subtask_count;
    if all_done {
        SubtaskProgressStyle {
            fg: palette.status_completed,
            bg: palette
                .status_completed
                .alpha(if palette.is_dark { 0.22 } else { 0.13 }),
            border: palette
                .status_completed
                .alpha(if palette.is_dark { 0.48 } else { 0.40 }),
            bold: true,
        }
    } else if is_collapsed {
        SubtaskProgressStyle {
            fg: palette.toolbar_active_fg,
            bg: palette
                .toolbar_active_fg
                .alpha(if palette.is_dark { 0.22 } else { 0.12 }),
            border: palette
                .toolbar_active_fg
                .alpha(if palette.is_dark { 0.45 } else { 0.34 }),
            bold: true,
        }
    } else {
        SubtaskProgressStyle {
            fg: palette.text_secondary,
            bg: palette.outline_badge_bg,
            border: palette.inspector_border,
            bold: false,
        }
    }
}

/// Renders a compact rounded `m/n` subtask progress pill when `subtask_count > 0`.
///
/// - All subtasks completed (e.g. `5/5`): soft green completion accent.
/// - Collapsed with remaining subtasks (e.g. `2/5`): calm blue accent signaling hidden work.
/// - Expanded with remaining subtasks: restrained neutral badge.
///
/// Zero steady-state repaint overhead: never calls `ui.request_repaint()`. Returns `true` if
/// clicked.
pub(crate) fn render_subtask_progress_pill(
    ui: &mut Ui<'_>,
    completed_subtask_count: u32,
    subtask_count: u32,
    is_collapsed: bool,
    palette: &Palette,
) -> bool {
    let Some(label) = format_subtask_progress_label(completed_subtask_count, subtask_count) else {
        return false;
    };
    let completed = completed_subtask_count.min(subtask_count);
    let style =
        subtask_progress_style_with_palette(palette, completed, subtask_count, is_collapsed);

    let (_, resp) = ui
        .row()
        .px(6)
        .py(1)
        .items_center()
        .bg(style.bg)
        .border(1, style.border)
        .rounded(999)
        .children_with_response(|ui| {
            ui.text(&label)
                .text_size(11)
                .when(style.bold, |t| t.font_semibold())
                .when(!style.bold, |t| t.font_medium())
                .text_color(style.fg);
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    let tip = if completed >= subtask_count {
        format!("子任务已全部完成 ({completed}/{subtask_count})")
    } else if is_collapsed {
        format!("已折叠 · 已完成 {completed} / 共 {subtask_count} 项子任务")
    } else {
        format!("已完成 {completed} / 共 {subtask_count} 项子任务")
    };
    ui.tooltip(&resp, &tip);
    resp.clicked()
}

/// Public theme-deriving wrapper around [`render_subtask_progress_pill`].
pub fn render_subtask_progress_pill_for_theme(
    ui: &mut Ui<'_>,
    completed_subtask_count: u32,
    subtask_count: u32,
    is_collapsed: bool,
) -> bool {
    let palette = Palette::from_theme(&ui.theme());
    render_subtask_progress_pill(
        ui,
        completed_subtask_count,
        subtask_count,
        is_collapsed,
        &palette,
    )
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};
    use std::time::Instant;

    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Key, Locale, Offscreen, Theme, Ui};
    use fovea_core::{
        EffectiveTaskAttributes, OrderMode, Task, TaskAvailability, TaskItemView,
        TaskLifecycleStatus, TaskUrgency, UtcTimestamp,
    };
    use uuid::Uuid;

    use super::{
        SubtaskTreeState, TreeKeyDirection, TreeKeyOutcome, build_parent_map,
        filter_visible_tree_indices, filter_visible_tree_indices_into, filter_visible_tree_items,
        format_subtask_progress_label, render_subtask_disclosure_chevron_with_title,
        render_subtask_progress_pill, resolve_horizontal_tree_key, subtask_progress_style,
        visible_ancestor_for_hidden_selection,
    };
    use crate::theme::Palette;
    use crate::widgets::{StatusCircleSpec, completion_circle_button_with_spec};

    fn make_item(
        id: Uuid,
        title: &str,
        parent_task_id: Option<Uuid>,
        depth: u32,
        subtask_count: u32,
        completed_subtask_count: u32,
    ) -> TaskItemView {
        let now = UtcTimestamp::now();
        TaskItemView {
            task: Task {
                id,
                title: title.to_string(),
                note: None,
                project_id: None,
                parent_task_id,
                order_mode: OrderMode::Parallel,
                sort_key: "a0".to_string(),
                flagged: false,
                defer_at: None,
                planned_at: None,
                due_at: None,
                estimated_minutes: None,
                repeat_rule: None,
                notification_offsets_json: None,
                completed_at: None,
                dropped_at: None,
                created_at: now.clone(),
                modified_at: now,
                deleted_at: None,
            },
            project_title: None,
            project_type: None,
            project_status: None,
            has_closed_ancestor: false,
            tags: Vec::new(),
            effective: EffectiveTaskAttributes::default(),
            due_soon_days: 2,
            availability: TaskAvailability::Available,
            block_reason: None,
            is_next_action: subtask_count == 0,
            subtask_count,
            completed_subtask_count,
            depth,
        }
    }

    fn find_bounds(ctx: &Context, role: Role, label: &str) -> Option<AccessRect> {
        ctx.accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.role() == role && n.label() == Some(label))
            .and_then(|(_, n)| n.bounds())
    }

    fn find_text_bounds(ctx: &Context, text: &str) -> Option<AccessRect> {
        ctx.accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some(text) || n.value() == Some(text))
            .and_then(|(_, n)| n.bounds())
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
        ctx.input.pressed = false;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(target, app).drawn);
        ctx.input.released = false;
    }

    #[test]
    fn subtask_tree_state_basic_toggle_collapse_expand_and_retain_valid() {
        let mut state = SubtaskTreeState::new();
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();

        assert!(!state.is_collapsed(a));
        assert!(state.toggle(a));
        assert!(state.is_collapsed(a));
        assert!(!state.collapse(a)); // already collapsed
        assert!(!state.toggle(a));
        assert!(!state.expand(a)); // already expanded

        state.collapse_all([a, b, c]);
        assert_eq!(state.collapsed_count(), 3);

        let valid: HashSet<Uuid> = [a, c].into_iter().collect();
        state.retain_valid(&valid);
        assert_eq!(state.collapsed_count(), 2);
        assert!(state.is_collapsed(a));
        assert!(!state.is_collapsed(b));
        assert!(state.is_collapsed(c));

        state.expand_all();
        assert_eq!(state.collapsed_count(), 0);

        let items = vec![
            make_item(a, "行动组 A", None, 0, 2, 1),
            make_item(b, "叶子 B", Some(a), 1, 0, 0),
        ];
        state.collapse_all_action_groups(&items);
        assert!(state.is_collapsed(a));
        assert!(!state.is_collapsed(b));
    }

    #[test]
    fn filter_visible_tree_items_multi_level_nesting_and_restore() {
        let root_a = Uuid::new_v4();
        let group_b = Uuid::new_v4();
        let leaf_c = Uuid::new_v4();
        let leaf_d = Uuid::new_v4();
        let root_e = Uuid::new_v4();

        let items = vec![
            make_item(root_a, "根行动组 A", None, 0, 2, 0),
            make_item(group_b, "子行动组 B", Some(root_a), 1, 1, 0),
            make_item(leaf_c, "深层子动作 C", Some(group_b), 2, 0, 0),
            make_item(leaf_d, "兄弟子动作 D", Some(root_a), 1, 0, 0),
            make_item(root_e, "独立根任务 E", None, 0, 0, 0),
        ];

        let mut state = SubtaskTreeState::new();
        assert_eq!(filter_visible_tree_items(&items, &state).len(), 5);

        // Collapse inner group B -> hides C only.
        state.collapse(group_b);
        let vis_ids: Vec<Uuid> = filter_visible_tree_items(&items, &state)
            .into_iter()
            .map(|it| it.task.id)
            .collect();
        assert_eq!(vis_ids, vec![root_a, group_b, leaf_d, root_e]);

        // Also collapse outer root A -> hides B, C, D; keeps A and E.
        state.collapse(root_a);
        let vis_ids: Vec<Uuid> = filter_visible_tree_items(&items, &state)
            .into_iter()
            .map(|it| it.task.id)
            .collect();
        assert_eq!(vis_ids, vec![root_a, root_e]);

        // Expand root A -> B and D return, while B stays collapsed so C remains hidden.
        state.expand(root_a);
        let vis_ids: Vec<Uuid> = filter_visible_tree_items(&items, &state)
            .into_iter()
            .map(|it| it.task.id)
            .collect();
        assert_eq!(vis_ids, vec![root_a, group_b, leaf_d, root_e]);

        // Expand group B -> all 5 restored.
        state.expand(group_b);
        assert_eq!(
            filter_visible_tree_indices(&items, &state),
            vec![0, 1, 2, 3, 4]
        );
    }

    #[test]
    fn filter_visible_tree_items_boundary_safe_when_parent_absent_from_filtered_slice() {
        let missing_parent_a = Uuid::new_v4();
        let child_b = Uuid::new_v4();
        let grandchild_c = Uuid::new_v4();
        let present_parent_p = Uuid::new_v4();
        let unrelated_missing_x = Uuid::new_v4();
        let unrelated_child_d = Uuid::new_v4();

        // Filtered slice (e.g. "已标注" / "仅下一步"):
        // 1. `missing_parent_a` is collapsed in state, but NOT present in `items`.
        //    `child_b` (parent = missing_parent_a) MUST stay visible!
        // 2. `present_parent_p` IS present & collapsed, immediately followed by
        //    `unrelated_child_d` (depth=1, parent = unrelated_missing_x).
        //    `unrelated_child_d` MUST NOT be falsely hidden just because its depth > 0!
        let items = vec![
            make_item(
                child_b,
                "父不在切片的已标注子任务",
                Some(missing_parent_a),
                1,
                1,
                0,
            ),
            make_item(grandchild_c, "孙任务 C", Some(child_b), 2, 0, 0),
            make_item(present_parent_p, "切片内折叠行动组 P", None, 0, 2, 0),
            make_item(
                unrelated_child_d,
                "其他父节点的子任务 D",
                Some(unrelated_missing_x),
                1,
                0,
                0,
            ),
        ];

        let mut state = SubtaskTreeState::new();
        state.collapse(missing_parent_a);
        state.collapse(present_parent_p);

        let vis_ids: Vec<Uuid> = filter_visible_tree_items(&items, &state)
            .into_iter()
            .map(|it| it.task.id)
            .collect();
        assert_eq!(
            vis_ids,
            vec![child_b, grandchild_c, present_parent_p, unrelated_child_d],
            "absent collapsed parents and depth-only neighbors must never falsely hide subtasks"
        );

        // Now collapsing `child_b` (which IS present) hides only `grandchild_c`.
        state.collapse(child_b);
        let vis_ids: Vec<Uuid> = filter_visible_tree_items(&items, &state)
            .into_iter()
            .map(|it| it.task.id)
            .collect();
        assert_eq!(vis_ids, vec![child_b, present_parent_p, unrelated_child_d]);
    }

    #[test]
    fn visible_ancestor_for_hidden_selection_moves_focus_to_outermost_visible_collapsed_parent() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();
        let d = Uuid::new_v4();

        let items = vec![
            make_item(a, "A", None, 0, 1, 0),
            make_item(b, "B", Some(a), 1, 1, 0),
            make_item(c, "C", Some(b), 2, 1, 0),
            make_item(d, "D", Some(c), 3, 0, 0),
        ];

        let mut state = SubtaskTreeState::new();
        assert_eq!(
            visible_ancestor_for_hidden_selection(&items, &state, d),
            None
        );

        // Collapse B while D is selected -> focus moves to B.
        state.collapse(b);
        assert_eq!(
            visible_ancestor_for_hidden_selection(&items, &state, d),
            Some(b)
        );
        assert_eq!(
            state.resolve_selection_after_collapse(&items, Some(d)),
            Some(b)
        );
        assert_eq!(
            visible_ancestor_for_hidden_selection(&items, &state, b),
            None
        );

        // Also collapse A -> B is now hidden too, so focus for D must resolve to visible A!
        state.collapse(a);
        assert_eq!(
            visible_ancestor_for_hidden_selection(&items, &state, d),
            Some(a)
        );
        assert_eq!(
            visible_ancestor_for_hidden_selection(&items, &state, b),
            Some(a)
        );
        assert_eq!(
            state.resolve_selection_after_collapse(&items, Some(c)),
            Some(a)
        );
    }

    #[test]
    fn expand_ancestors_of_reveals_deep_target_and_guards_against_cycles() {
        let a = Uuid::new_v4();
        let b = Uuid::new_v4();
        let c = Uuid::new_v4();
        let items = vec![
            make_item(a, "A", None, 0, 1, 0),
            make_item(b, "B", Some(a), 1, 1, 0),
            make_item(c, "C", Some(b), 2, 1, 0),
        ];
        let parent_map = build_parent_map(&items);

        let mut state = SubtaskTreeState::new();
        state.collapse_all([a, b, c]);

        // Jumping to C expands A and B while keeping C's own collapsed state intact.
        assert!(state.expand_ancestors_of(c, &parent_map));
        assert!(!state.is_collapsed(a));
        assert!(!state.is_collapsed(b));
        assert!(state.is_collapsed(c));

        // Second call is a no-op returning false.
        assert!(!state.expand_ancestors_of(c, &parent_map));

        // Also works directly with HashMap<Uuid, Uuid> and slices.
        state.collapse(a);
        let direct_map: HashMap<Uuid, Uuid> = [(b, a), (c, b)].into_iter().collect();
        assert!(state.expand_ancestors_of(c, &direct_map));
        assert!(!state.is_collapsed(a));

        state.collapse(b);
        assert!(state.expand_ancestors_of(c, items.as_slice()));
        assert!(!state.is_collapsed(b));

        // Cyclic parent map must terminate cleanly without hanging.
        let x = Uuid::new_v4();
        let y = Uuid::new_v4();
        let cyclic: HashMap<Uuid, Option<Uuid>> =
            [(x, Some(y)), (y, Some(x))].into_iter().collect();
        state.collapse_all([x, y]);
        let _ = state.expand_ancestors_of(x, &cyclic);
    }

    #[test]
    fn resolve_horizontal_tree_key_left_and_right_outline_navigation() {
        assert_eq!(
            TreeKeyDirection::from_cpui_key(Key::Left),
            Some(TreeKeyDirection::Left)
        );
        assert_eq!(
            TreeKeyDirection::from_cpui_key(Key::Right),
            Some(TreeKeyDirection::Right)
        );
        assert_eq!(TreeKeyDirection::from_cpui_key(Key::Up), None);

        let root = Uuid::new_v4();
        let mid_group = Uuid::new_v4();
        let leaf = Uuid::new_v4();
        let orphan_parent = Uuid::new_v4();
        let orphan_leaf = Uuid::new_v4();

        let items = vec![
            make_item(root, "根组", None, 0, 1, 0),
            make_item(mid_group, "中层组", Some(root), 1, 1, 0),
            make_item(leaf, "叶子动作", Some(mid_group), 2, 0, 0),
            make_item(
                orphan_leaf,
                "无可见父节点子项",
                Some(orphan_parent),
                1,
                0,
                0,
            ),
        ];

        let mut state = SubtaskTreeState::new();

        // Left on expanded mid_group -> collapses mid_group.
        assert_eq!(
            resolve_horizontal_tree_key(&mut state, TreeKeyDirection::Left, mid_group, &items),
            TreeKeyOutcome::Collapsed(mid_group)
        );
        assert!(state.is_collapsed(mid_group));

        // Left again on already-collapsed mid_group -> jumps to visible parent root!
        assert_eq!(
            resolve_horizontal_tree_key(&mut state, TreeKeyDirection::Left, mid_group, &items),
            TreeKeyOutcome::SelectParent(root)
        );

        // Right on collapsed mid_group -> expands mid_group.
        assert_eq!(
            resolve_horizontal_tree_key(&mut state, TreeKeyDirection::Right, mid_group, &items),
            TreeKeyOutcome::Expanded(mid_group)
        );
        assert!(!state.is_collapsed(mid_group));

        // Right again on expanded mid_group -> selects first direct child `leaf`.
        assert_eq!(
            resolve_horizontal_tree_key(&mut state, TreeKeyDirection::Right, mid_group, &items),
            TreeKeyOutcome::SelectFirstChild(leaf)
        );

        // Right on leaf -> NoOp.
        assert_eq!(
            resolve_horizontal_tree_key(&mut state, TreeKeyDirection::Right, leaf, &items),
            TreeKeyOutcome::NoOp
        );

        // Left on leaf -> selects visible parent mid_group.
        assert_eq!(
            resolve_horizontal_tree_key(&mut state, TreeKeyDirection::Left, leaf, &items),
            TreeKeyOutcome::SelectParent(mid_group)
        );

        // Left on root (after collapsing it) -> NoOp (no parent).
        assert_eq!(
            resolve_horizontal_tree_key(&mut state, TreeKeyDirection::Left, root, &items),
            TreeKeyOutcome::Collapsed(root)
        );
        assert_eq!(
            resolve_horizontal_tree_key(&mut state, TreeKeyDirection::Left, root, &items),
            TreeKeyOutcome::NoOp
        );

        // Left on orphan_leaf whose parent isn't in slice -> NoOp.
        assert_eq!(
            resolve_horizontal_tree_key(&mut state, TreeKeyDirection::Left, orphan_leaf, &items),
            TreeKeyOutcome::NoOp
        );
    }

    #[test]
    fn filter_visible_tree_items_5000_nodes_linear_performance() {
        const GROUPS: usize = 1_000;
        const CHILDREN_PER_GROUP: usize = 4; // 1_000 * 5 = 5_000 tasks
        let mut items = Vec::with_capacity(GROUPS * (1 + CHILDREN_PER_GROUP));
        let mut state = SubtaskTreeState::new();

        for g in 0..GROUPS {
            let gid = Uuid::new_v4();
            items.push(make_item(
                gid,
                &format!("行动组 #{g:04}"),
                None,
                0,
                CHILDREN_PER_GROUP as u32,
                1,
            ));
            if g % 2 == 0 {
                state.collapse(gid);
            }
            for c in 0..CHILDREN_PER_GROUP {
                items.push(make_item(
                    Uuid::new_v4(),
                    &format!("子动作 #{g:04}-{c}"),
                    Some(gid),
                    1,
                    0,
                    0,
                ));
            }
        }
        assert_eq!(items.len(), 5_000);

        let mut reusable_buf = Vec::with_capacity(5_000);
        let start = Instant::now();
        for _ in 0..20 {
            filter_visible_tree_indices_into(&items, &state, &mut reusable_buf);
        }
        let elapsed = start.elapsed();

        // 500 collapsed groups hide 500 * 4 = 2_000 children -> 3_000 visible items.
        assert_eq!(reusable_buf.len(), 3_000);
        assert!(
            elapsed.as_millis() < 2000,
            "20 passes over 5,000 hierarchical tasks took unexpectedly long: {elapsed:?}"
        );
    }

    #[test]
    fn subtask_progress_pill_formatting_and_tones_light_and_dark() {
        assert_eq!(format_subtask_progress_label(0, 0), None);
        assert_eq!(format_subtask_progress_label(2, 5).as_deref(), Some("2/5"));
        assert_eq!(format_subtask_progress_label(5, 5).as_deref(), Some("5/5"));
        assert_eq!(format_subtask_progress_label(9, 5).as_deref(), Some("5/5"));

        for theme in [Theme::light(), Theme::dark()] {
            let palette = Palette::from_theme(&theme);
            let expanded = subtask_progress_style(&theme, 2, 5, false);
            let collapsed = subtask_progress_style(&theme, 2, 5, true);
            let all_done = subtask_progress_style(&theme, 5, 5, false);

            assert_eq!(expanded.fg, palette.text_secondary);
            assert!(!expanded.bold);

            assert_eq!(collapsed.fg, palette.toolbar_active_fg);
            assert!(collapsed.bold);
            assert_ne!(collapsed.fg, expanded.fg);

            assert_eq!(all_done.fg, palette.status_completed);
            assert!(all_done.bold);
            assert_ne!(all_done.fg, collapsed.fg);
        }
    }

    struct AlignmentHarness {
        group_id: Uuid,
        leaf_id: Uuid,
        collapsed: bool,
        chevron_toggles: usize,
        group_circle_clicks: usize,
        leaf_circle_clicks: usize,
    }

    impl App for AlignmentHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let palette = Palette::from_theme(&ui.theme());
            ui.column().p(16).gap(8).children(|ui| {
                // Row 1: Action Group with interactive chevron + status circle + progress pill
                ui.row().gap(6).items_center().children(|ui| {
                    let (toggled, _) = render_subtask_disclosure_chevron_with_title(
                        ui,
                        self.group_id,
                        "阶段二交付",
                        true,
                        self.collapsed,
                        &palette,
                    );
                    if toggled {
                        self.collapsed = !self.collapsed;
                        self.chevron_toggles += 1;
                    }
                    let (circle_clicked, _) = completion_circle_button_with_spec(
                        ui,
                        self.group_id,
                        "阶段二交付",
                        StatusCircleSpec::new(
                            TaskLifecycleStatus::Active,
                            TaskUrgency::None,
                            false,
                            false,
                            true,
                        ),
                        &palette,
                    );
                    if circle_clicked {
                        self.group_circle_clicks += 1;
                    }
                    ui.text("阶段二交付").text_size(14);
                    let _ = render_subtask_progress_pill(ui, 2, 5, self.collapsed, &palette);
                });

                // Row 2: Sibling leaf task with equal-width transparent chevron spacer + status circle
                ui.row().gap(6).items_center().children(|ui| {
                    let (toggled, spacer_resp) = render_subtask_disclosure_chevron_with_title(
                        ui,
                        self.leaf_id,
                        "普通同级任务",
                        false,
                        false,
                        &palette,
                    );
                    assert!(!toggled);
                    assert!(spacer_resp.is_none());
                    let (circle_clicked, _) = completion_circle_button_with_spec(
                        ui,
                        self.leaf_id,
                        "普通同级任务",
                        StatusCircleSpec::new(
                            TaskLifecycleStatus::Active,
                            TaskUrgency::None,
                            false,
                            false,
                            false,
                        ),
                        &palette,
                    );
                    if circle_clicked {
                        self.leaf_circle_clicks += 1;
                    }
                    ui.text("普通同级任务").text_size(14);
                });
            });
        }
    }

    #[test]
    fn offscreen_disclosure_chevron_aligns_status_circles_and_isolates_clicks() {
        let mut harness = AlignmentHarness {
            group_id: Uuid::new_v4(),
            leaf_id: Uuid::new_v4(),
            collapsed: false,
            chevron_toggles: 0,
            group_circle_clicks: 0,
            leaf_circle_clicks: 0,
        };
        let mut ctx = Context::new(Theme::light());
        ctx.set_locale(Locale::zh_cn());
        let mut target = Offscreen::new(480.0, 180.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let group_circle = find_bounds(&ctx, Role::CheckBox, "完成状态：阶段二交付").unwrap();
        let leaf_circle = find_bounds(&ctx, Role::CheckBox, "完成状态：普通同级任务").unwrap();
        assert!(
            (group_circle.x0 - leaf_circle.x0).abs() < 0.5,
            "action group circle x0 ({}) and sibling leaf circle x0 ({}) must vertically align",
            group_circle.x0,
            leaf_circle.x0
        );

        // Clicking chevron toggles collapse without triggering completion circle!
        let chevron = find_bounds(&ctx, Role::Button, "折叠子任务：阶段二交付").unwrap();
        click_bounds(&mut ctx, &mut target, &mut harness, chevron);
        assert!(harness.collapsed);
        assert_eq!(harness.chevron_toggles, 1);
        assert_eq!(harness.group_circle_clicks, 0);

        // Clicking completion circle does not toggle chevron!
        click_bounds(&mut ctx, &mut target, &mut harness, group_circle);
        assert_eq!(harness.chevron_toggles, 1);
        assert_eq!(harness.group_circle_clicks, 1);
        assert_eq!(harness.leaf_circle_clicks, 0);
    }

    struct ProgressPillHarness {
        group_a: Uuid,
        group_b: Uuid,
    }

    impl App for ProgressPillHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let palette = Palette::from_theme(&ui.theme());
            ui.column().p(16).gap(10).children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    let _ = render_subtask_disclosure_chevron_with_title(
                        ui,
                        self.group_a,
                        "部分完成组",
                        true,
                        true,
                        &palette,
                    );
                    ui.text("部分完成组").text_size(14);
                    let _ = render_subtask_progress_pill(ui, 2, 5, true, &palette);
                });
                ui.row().gap(8).items_center().children(|ui| {
                    let _ = render_subtask_disclosure_chevron_with_title(
                        ui,
                        self.group_b,
                        "全部完成组",
                        true,
                        false,
                        &palette,
                    );
                    ui.text("全部完成组").text_size(14);
                    let _ = render_subtask_progress_pill(ui, 5, 5, false, &palette);
                });
                // Zero-subtask call must render nothing.
                assert!(!render_subtask_progress_pill(ui, 0, 0, false, &palette));
            });
        }
    }

    #[test]
    fn offscreen_progress_pill_150_dpi_and_30_frame_steady_state_no_repaint() {
        for theme in [Theme::light(), Theme::dark()] {
            let mut harness = ProgressPillHarness {
                group_a: Uuid::new_v4(),
                group_b: Uuid::new_v4(),
            };
            let mut ctx = Context::new(theme);
            ctx.set_locale(Locale::zh_cn());
            // 150% HiDPI scaling verification.
            let mut target = Offscreen::new(520.0, 200.0, 1.5).unwrap();
            assert!(ctx.frame(&mut target, &mut harness).drawn);
            assert!(ctx.frame(&mut target, &mut harness).drawn);

            let pill_partial = find_text_bounds(&ctx, "2/5")
                .expect("2/5 subtask progress pill must render in AccessKit at 150% DPI");
            let pill_done = find_text_bounds(&ctx, "5/5")
                .expect("5/5 subtask progress pill must render in AccessKit at 150% DPI");
            assert!(pill_partial.width() > 10.0 && pill_partial.height() > 8.0);
            assert!(pill_done.width() > 10.0 && pill_done.height() > 8.0);

            // 30 consecutive steady-state frames must maintain repaint == false (0% idle CPU).
            for frame_idx in 0..30 {
                let outcome = ctx.frame(&mut target, &mut harness);
                assert!(
                    !outcome.repaint,
                    "progress pill steady-state frame {frame_idx} unexpectedly requested repaint"
                );
            }
        }
    }
}
