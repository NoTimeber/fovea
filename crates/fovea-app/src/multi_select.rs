//! Desktop-grade task list multi-selection state machine, batch attribute aggregation,
//! and right-hand Batch Inspector grouped-card UI (`OPT-04`, fulfilling `F-15`).
//!
//! This module is intentionally decoupled from `FoveaApp` shell internals so it can be
//! verified directly with pure unit tests and headless `cpui::Offscreen` renders.
//!
//! # Key Capabilities
//!
//! 1. **Multi-Selection State Machine ([`MultiSelectState`])**:
//!    - Maintains synchronized `anchor_id`, `primary_id`, ordered `selected_ids`, and O(1)
//!      `selected_set` (`len() <= 1` stays 100% compatible with the existing single-task inspector).
//!    - Supports plain click, `Ctrl/Cmd+Click` (discrete toggle), `Shift+Click` (forward &
//!      backward contiguous range), `Ctrl/Cmd+Shift+Click` (additive range), `Shift+ArrowUp/Down`
//!      (keyboard range expand/contract), `Ctrl/Cmd+A` (select all visible), `Escape` (collapse
//!      multi-select back to primary single selection), and `prune_to_visible` after view refresh.
//! 2. **Batch Attribute Summary ([`BatchSelectionSummary`])**:
//!    - Computes uniform vs `"多项不同"` (mixed) state across `selected_tasks: &[&TaskItemView]`
//!      for lifecycle status, own/effective flags, owning project, common vs partial tags,
//!      defer dates, and due dates.
//! 3. **Right-Hand Batch Inspector ([`render_batch_inspector`])**:
//!    - Matches `inspector.rs`'s OmniFocus 4 light-gray canvas + white rounded grouped cards in
//!      both Light and Dark [`Palette`] themes.
//!    - Reuses `OPT-06` natural-language schedule parsing (`parse_schedule_input_at`,
//!      `preview_schedule_input`), calendar date selection, and wall-clock time preset bars.
//!    - Emits typed [`BatchInspectorAction`]s ready for single-step `UndoOperation::Batch`
//!      execution (`Ctrl+Z` / `Ctrl+Y`), and guarantees **zero idle repaint** (`repaint == false`
//!      across 30+ steady-state frames).

use std::collections::{HashMap, HashSet};

use chrono::{NaiveDate, NaiveDateTime};
use cpui::accesskit::Role;
use cpui::{
    Align, Color, CursorIcon, Font, FontWeight, IconName, Input, Key, KeyCode, Mods, Rect, Sizing,
    Style, Ui,
};
use fovea_core::{
    CoreResult, DefaultTimes, FloatingLocalDateTime, ProjectStatus, ProjectSummary, ScheduleKind,
    ScheduleQuickOffset, TagStatus, TagSummary, TaskItemView, TaskLifecycleStatus,
    apply_quick_offset_with_default,
};
use uuid::Uuid;

use crate::inspector::{
    ScheduleInputPreview, apply_planned_quick_offset, date_from_calendar,
    parse_planned_schedule_input_at, parse_schedule_input_with_defaults,
    planned_date_from_calendar, preview_planned_schedule_input, preview_schedule_input,
    render_calendar_time_preset_bar, render_planned_time_preset_bar, to_cpui_date,
};
use crate::theme::{
    COLOR_PROJECTS, COLOR_TAGS, Palette, format_inspector_schedule, project_status_label,
    tag_status_label, task_status_label,
};
use crate::widgets::{canvas_activated, focusable_button_canvas, paint_solid_flag};

const COLOR_WHITE: Color = Color::hex(0xFFFFFF);
const COLOR_BLACK: Color = Color::hex(0x000000);

// ---------------------------------------------------------------------------
// 1. Desktop Multi-Selection State Machine
// ---------------------------------------------------------------------------

/// Pointer modifier snapshot for list row click selection.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct ClickModifiers {
    /// `Ctrl` on Windows/Linux or `Cmd` on macOS.
    pub ctrl_or_cmd: bool,
    /// `Shift` modifier for contiguous range selection.
    pub shift: bool,
}

impl ClickModifiers {
    /// Plain unmodified click.
    pub const fn plain() -> Self {
        Self {
            ctrl_or_cmd: false,
            shift: false,
        }
    }

    /// Discrete multi-select toggle click (`Ctrl+Click` / `Cmd+Click`).
    pub const fn ctrl() -> Self {
        Self {
            ctrl_or_cmd: true,
            shift: false,
        }
    }

    /// Contiguous range selection click (`Shift+Click`).
    pub const fn shift() -> Self {
        Self {
            ctrl_or_cmd: false,
            shift: true,
        }
    }

    /// Additive contiguous range click (`Ctrl+Shift+Click` / `Cmd+Shift+Click`).
    pub const fn ctrl_shift() -> Self {
        Self {
            ctrl_or_cmd: true,
            shift: true,
        }
    }

    /// Extracts platform-aware selection modifiers from [`cpui::Mods`].
    pub const fn from_cpui_mods(mods: Mods) -> Self {
        let ctrl_or_cmd = if cfg!(target_os = "macos") {
            mods.cmd
        } else {
            mods.ctrl
        };
        Self {
            ctrl_or_cmd,
            shift: mods.shift,
        }
    }
}

/// Direction for keyboard range expansion/contraction (`Shift+ArrowUp` / `Shift+ArrowDown`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum SelectionDirection {
    Up,
    Down,
}

/// Keyboard-driven multi-select command detected from a frame's [`cpui::Input`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MultiSelectKeyAction {
    /// `Ctrl+A` / `Cmd+A` — select all visible tasks in the active view.
    SelectAll,
    /// `Shift+ArrowUp` — extend or contract contiguous selection upward.
    ExtendUp,
    /// `Shift+ArrowDown` — extend or contract contiguous selection downward.
    ExtendDown,
    /// `Escape` while `len() > 1` — collapse multi-select back to the primary focused task.
    CollapseToSingle,
}

/// Pure keyboard detector for list multi-selection shortcuts (`Ctrl+A`, `Shift+Up/Down`, `Esc`),
/// strictly guarding active text inputs and blocking modal dialogs so typing is never hijacked.
pub fn detect_multi_select_key_action(
    input: &Input,
    is_multi_selected: bool,
    has_active_text_editor: bool,
    modal_blocks: bool,
) -> Option<MultiSelectKeyAction> {
    if has_active_text_editor || modal_blocks {
        return None;
    }

    for shortcut in &input.shortcuts {
        let mods = shortcut.mods;
        if mods.alt {
            continue;
        }
        let primary_mod = if cfg!(target_os = "macos") {
            mods.cmd && !mods.ctrl
        } else {
            mods.ctrl && !mods.cmd
        };
        if primary_mod && !mods.shift && matches!(shortcut.key, KeyCode::Char('a' | 'A')) {
            return Some(MultiSelectKeyAction::SelectAll);
        }
        if !mods.ctrl && !mods.cmd && mods.shift {
            match shortcut.key {
                KeyCode::Named(Key::Up) => return Some(MultiSelectKeyAction::ExtendUp),
                KeyCode::Named(Key::Down) => return Some(MultiSelectKeyAction::ExtendDown),
                _ => {}
            }
        }
        if is_multi_selected
            && !mods.ctrl
            && !mods.cmd
            && !mods.shift
            && matches!(shortcut.key, KeyCode::Named(Key::Escape))
        {
            return Some(MultiSelectKeyAction::CollapseToSingle);
        }
    }

    let has_non_shift_modifier_for = |key: Key| {
        input.shortcuts.iter().any(|shortcut| {
            shortcut.key == KeyCode::Named(key)
                && (shortcut.mods.ctrl || shortcut.mods.cmd || shortcut.mods.alt)
        })
    };

    if input.shift {
        if input.keys.contains(&Key::Up) && !has_non_shift_modifier_for(Key::Up) {
            return Some(MultiSelectKeyAction::ExtendUp);
        }
        if input.keys.contains(&Key::Down) && !has_non_shift_modifier_for(Key::Down) {
            return Some(MultiSelectKeyAction::ExtendDown);
        }
    }

    if is_multi_selected
        && !input.shift
        && input.keys.contains(&Key::Escape)
        && !has_non_shift_modifier_for(Key::Escape)
    {
        return Some(MultiSelectKeyAction::CollapseToSingle);
    }

    None
}

/// Synchronized desktop multi-selection state machine for Fovea's task lists.
///
/// # Invariants
///
/// - `selected_ids` has no duplicates and contains the exact same set of UUIDs as `selected_set`.
/// - When `selected_ids.is_empty()`, both `primary_id` and `anchor_id` are `None`.
/// - When `!selected_ids.is_empty()`, `primary_id` is always `Some(id)` with `is_selected(id)`.
/// - When `len() <= 1`, the host shell behaves identically to single-task selection.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct MultiSelectState {
    anchor_id: Option<Uuid>,
    primary_id: Option<Uuid>,
    selected_ids: Vec<Uuid>,
    selected_set: HashSet<Uuid>,
}

impl MultiSelectState {
    /// Creates an empty [`MultiSelectState`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Creates a [`MultiSelectState`] with a single selected task.
    pub fn single(id: Uuid) -> Self {
        let mut state = Self::new();
        state.select_single(id);
        state
    }

    /// Returns the primary focused task ID (mirrors legacy `selected_task_id`).
    pub const fn primary_id(&self) -> Option<Uuid> {
        self.primary_id
    }

    /// Returns the range-selection anchor ID used by `Shift+Click` and `Shift+Arrow`.
    pub const fn anchor_id(&self) -> Option<Uuid> {
        self.anchor_id
    }

    /// Returns selected task IDs in stable selection order (no duplicates).
    pub fn selected_ids(&self) -> &[Uuid] {
        &self.selected_ids
    }

    /// Returns the O(1) lookup set of selected task IDs.
    pub fn selected_set(&self) -> &HashSet<Uuid> {
        &self.selected_set
    }

    /// Number of currently selected tasks.
    pub fn len(&self) -> usize {
        self.selected_ids.len()
    }

    /// Returns `true` when zero tasks are selected.
    pub fn is_empty(&self) -> bool {
        self.selected_ids.is_empty()
    }

    /// Returns `true` when 2 or more tasks are selected (triggers the right-hand Batch Inspector).
    pub fn is_multi_select(&self) -> bool {
        self.selected_ids.len() >= 2
    }

    /// Returns `true` if `id` is part of the current selection.
    pub fn is_selected(&self, id: Uuid) -> bool {
        self.selected_set.contains(&id)
    }

    /// Returns `true` if `id` is the primary focused task.
    pub fn is_primary(&self, id: Uuid) -> bool {
        self.primary_id == Some(id)
    }

    /// Clears all selected tasks, anchor, and primary focus.
    pub fn clear(&mut self) {
        self.anchor_id = None;
        self.primary_id = None;
        self.selected_ids.clear();
        self.selected_set.clear();
    }

    /// Plain left-click: resets selection to only `id` and sets both `anchor_id` and `primary_id`.
    pub fn select_single(&mut self, id: Uuid) {
        self.selected_ids.clear();
        self.selected_set.clear();
        self.selected_ids.push(id);
        self.selected_set.insert(id);
        self.primary_id = Some(id);
        self.anchor_id = Some(id);
    }

    /// Synchronizes state from a legacy single-selection `selected_task_id: Option<Uuid>`.
    ///
    /// If `primary` is already the current `primary_id` (and selected), preserves multi-selection;
    /// otherwise resets cleanly to `primary`.
    pub fn sync_from_primary(&mut self, primary: Option<Uuid>) {
        match primary {
            None => self.clear(),
            Some(id) => {
                if self.primary_id != Some(id) || !self.selected_set.contains(&id) {
                    self.select_single(id);
                }
            }
        }
    }

    /// `Ctrl/Cmd+Click` discrete toggle without an explicit visible-order hint.
    pub fn toggle_select(&mut self, id: Uuid) {
        self.toggle_select_in(id, &[]);
    }

    /// `Ctrl/Cmd+Click` discrete toggle:
    /// - If `id` is unselected, adds it and moves `primary_id` and `anchor_id` to `id`.
    /// - If `id` is selected, removes it; if it was `primary_id`, advances `primary_id` to the
    ///   nearest remaining selected item (preferring `visible_order` proximity, else last selected).
    pub fn toggle_select_in(&mut self, id: Uuid, visible_order: &[Uuid]) {
        if self.selected_set.insert(id) {
            self.selected_ids.push(id);
            self.primary_id = Some(id);
            self.anchor_id = Some(id);
            return;
        }

        self.selected_set.remove(&id);
        self.selected_ids.retain(|&existing| existing != id);

        if self.selected_ids.is_empty() {
            self.primary_id = None;
            self.anchor_id = None;
            return;
        }

        if self.primary_id == Some(id) {
            self.primary_id = nearest_remaining_visible(id, visible_order, &self.selected_set)
                .or_else(|| self.selected_ids.last().copied());
        }
        if self.anchor_id == Some(id) {
            self.anchor_id = self.primary_id;
        }
    }

    /// `Shift+Click` contiguous range selection over `visible_order`:
    /// selects the closed interval between `anchor_id` (falling back to `primary_id`) and
    /// `target_id`, preserving `anchor_id` so subsequent `Shift+Click`s pivot around the same
    /// anchor while moving `primary_id` to `target_id`.
    pub fn select_range(&mut self, target_id: Uuid, visible_order: &[Uuid]) {
        let Some(target_idx) = visible_order.iter().position(|&id| id == target_id) else {
            self.select_single(target_id);
            return;
        };

        let anchor_candidate = self.anchor_id.or(self.primary_id);
        let Some(anchor_idx) =
            anchor_candidate.and_then(|aid| visible_order.iter().position(|&id| id == aid))
        else {
            self.select_single(target_id);
            return;
        };

        let (start, end) = if anchor_idx <= target_idx {
            (anchor_idx, target_idx)
        } else {
            (target_idx, anchor_idx)
        };

        let anchor_kept = visible_order[anchor_idx];
        self.selected_ids.clear();
        self.selected_set.clear();
        for &id in &visible_order[start..=end] {
            if self.selected_set.insert(id) {
                self.selected_ids.push(id);
            }
        }
        self.anchor_id = Some(anchor_kept);
        self.primary_id = Some(target_id);
    }

    /// `Ctrl/Cmd+Shift+Click` additive range selection: adds the closed interval between
    /// `anchor_id` and `target_id` into the existing selection without clearing unrelated items.
    pub fn add_range(&mut self, target_id: Uuid, visible_order: &[Uuid]) {
        let Some(target_idx) = visible_order.iter().position(|&id| id == target_id) else {
            self.toggle_select_in(target_id, visible_order);
            return;
        };
        let anchor_candidate = self.anchor_id.or(self.primary_id);
        let Some(anchor_idx) =
            anchor_candidate.and_then(|aid| visible_order.iter().position(|&id| id == aid))
        else {
            self.select_single(target_id);
            return;
        };

        let (start, end) = if anchor_idx <= target_idx {
            (anchor_idx, target_idx)
        } else {
            (target_idx, anchor_idx)
        };

        let anchor_kept = visible_order[anchor_idx];
        for &id in &visible_order[start..=end] {
            if self.selected_set.insert(id) {
                self.selected_ids.push(id);
            }
        }
        self.anchor_id = Some(anchor_kept);
        self.primary_id = Some(target_id);
    }

    /// Unified pointer click dispatcher handling plain click, `Ctrl/Cmd+Click`, `Shift+Click`,
    /// and `Ctrl/Cmd+Shift+Click`.
    pub fn handle_click(&mut self, target_id: Uuid, visible_order: &[Uuid], mods: ClickModifiers) {
        match (mods.ctrl_or_cmd, mods.shift) {
            (false, false) => self.select_single(target_id),
            (true, false) => self.toggle_select_in(target_id, visible_order),
            (false, true) => self.select_range(target_id, visible_order),
            (true, true) => self.add_range(target_id, visible_order),
        }
    }

    /// `Shift+ArrowUp` / `Shift+ArrowDown` keyboard range extension/contraction along
    /// `visible_order`. Returns the newly focused `primary_id`, or `None` if `visible_order` is
    /// empty.
    pub fn extend_selection(
        &mut self,
        direction: SelectionDirection,
        visible_order: &[Uuid],
    ) -> Option<Uuid> {
        if visible_order.is_empty() {
            return None;
        }

        let cursor_idx = self
            .primary_id
            .or(self.anchor_id)
            .and_then(|id| visible_order.iter().position(|&v| v == id));

        let Some(current_idx) = cursor_idx else {
            let initial = match direction {
                SelectionDirection::Down => visible_order[0],
                SelectionDirection::Up => *visible_order.last().unwrap(),
            };
            self.select_single(initial);
            return Some(initial);
        };

        // Ensure anchor is anchored in `visible_order` before shifting cursor.
        let anchor_in_visible = self
            .anchor_id
            .is_some_and(|aid| visible_order.contains(&aid));
        if !anchor_in_visible {
            self.anchor_id = Some(visible_order[current_idx]);
        }

        let next_idx = match direction {
            SelectionDirection::Up => current_idx.saturating_sub(1),
            SelectionDirection::Down => (current_idx + 1).min(visible_order.len() - 1),
        };
        let next_id = visible_order[next_idx];
        self.select_range(next_id, visible_order);
        Some(next_id)
    }

    /// Convenience helper for `Shift+ArrowUp`.
    pub fn extend_up(&mut self, visible_order: &[Uuid]) -> Option<Uuid> {
        self.extend_selection(SelectionDirection::Up, visible_order)
    }

    /// Convenience helper for `Shift+ArrowDown`.
    pub fn extend_down(&mut self, visible_order: &[Uuid]) -> Option<Uuid> {
        self.extend_selection(SelectionDirection::Down, visible_order)
    }

    /// `Ctrl/Cmd+A`: selects every unique task ID in `visible_order` and returns the count.
    pub fn select_all(&mut self, visible_order: &[Uuid]) -> usize {
        if visible_order.is_empty() {
            self.clear();
            return 0;
        }

        let prev_primary = self.primary_id;
        let prev_anchor = self.anchor_id;
        self.selected_ids.clear();
        self.selected_set.clear();
        for &id in visible_order {
            if self.selected_set.insert(id) {
                self.selected_ids.push(id);
            }
        }

        let first = self.selected_ids[0];
        self.primary_id = prev_primary
            .filter(|id| self.selected_set.contains(id))
            .or(Some(first));
        self.anchor_id = prev_anchor
            .filter(|id| self.selected_set.contains(id))
            .or(self.primary_id);
        self.selected_ids.len()
    }

    /// `Escape`: when `len() > 1`, collapses back to the primary focused task and returns `true`.
    /// When `len() <= 1`, leaves state unchanged and returns `false`.
    pub fn collapse_to_primary(&mut self) -> bool {
        if self.selected_ids.len() <= 1 {
            return false;
        }
        let target = self
            .primary_id
            .filter(|id| self.selected_set.contains(id))
            .or_else(|| self.selected_ids.first().copied());
        if let Some(id) = target {
            self.select_single(id);
            true
        } else {
            self.clear();
            false
        }
    }

    /// Prunes stale IDs not present in `valid_ids` after a view switch, filter change, or reload.
    ///
    /// Returns `true` if any selected ID, primary focus, or anchor was removed or reassigned.
    pub fn prune_to_visible(&mut self, valid_ids: &[Uuid]) -> bool {
        let valid_set: HashSet<Uuid> = valid_ids.iter().copied().collect();
        self.prune_to_set(&valid_set)
    }

    /// Set-backed counterpart to [`Self::prune_to_visible`].
    pub fn prune_to_set(&mut self, valid_ids: &HashSet<Uuid>) -> bool {
        let prev_len = self.selected_ids.len();
        let prev_primary = self.primary_id;
        let prev_anchor = self.anchor_id;

        self.selected_ids.retain(|id| valid_ids.contains(id));
        self.selected_set.retain(|id| valid_ids.contains(id));

        if self.selected_ids.is_empty() {
            self.primary_id = None;
            self.anchor_id = None;
        } else {
            if !self
                .primary_id
                .is_some_and(|id| self.selected_set.contains(&id))
            {
                self.primary_id = self.selected_ids.first().copied();
            }
            if !self
                .anchor_id
                .is_some_and(|id| self.selected_set.contains(&id))
            {
                self.anchor_id = self.primary_id;
            }
        }

        self.selected_ids.len() != prev_len
            || self.primary_id != prev_primary
            || self.anchor_id != prev_anchor
    }

    /// Returns currently selected task IDs ordered strictly according to `visible_order`,
    /// followed by any selected IDs not present in `visible_order` in selection order.
    pub fn selected_in_visible_order(&self, visible_order: &[Uuid]) -> Vec<Uuid> {
        if self.selected_ids.is_empty() {
            return Vec::new();
        }
        let mut ordered = Vec::with_capacity(self.selected_ids.len());
        let mut emitted = HashSet::with_capacity(self.selected_ids.len());
        for &id in visible_order {
            if self.selected_set.contains(&id) && emitted.insert(id) {
                ordered.push(id);
            }
        }
        for &id in &self.selected_ids {
            if emitted.insert(id) {
                ordered.push(id);
            }
        }
        ordered
    }
}

fn nearest_remaining_visible(
    removed_id: Uuid,
    visible_order: &[Uuid],
    remaining: &HashSet<Uuid>,
) -> Option<Uuid> {
    let removed_idx = visible_order.iter().position(|&id| id == removed_id)?;
    let mut best: Option<(usize, Uuid)> = None;
    for (idx, &id) in visible_order.iter().enumerate() {
        if remaining.contains(&id) {
            let dist = idx.abs_diff(removed_idx);
            if best.is_none_or(|(best_dist, _)| dist < best_dist) {
                best = Some((dist, id));
            }
        }
    }
    best.map(|(_, id)| id)
}

// ---------------------------------------------------------------------------
// 2. Batch Attribute Summary & Schedule Resolution
// ---------------------------------------------------------------------------

/// Aggregated consistency state of a single field across multi-selected tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchFieldValue<T> {
    /// All selected tasks share this exact value.
    Uniform(T),
    /// Selected tasks have two or more distinct values (`"多项不同"`).
    Mixed,
}

impl<T> BatchFieldValue<T> {
    /// Returns `Some(&value)` if all selected tasks agree, or `None` when mixed.
    pub const fn uniform(&self) -> Option<&T> {
        match self {
            Self::Uniform(v) => Some(v),
            Self::Mixed => None,
        }
    }

    /// Returns `true` when selected tasks disagree on this field.
    pub const fn is_mixed(&self) -> bool {
        matches!(self, Self::Mixed)
    }
}

/// Tag coverage summary across a batch of selected tasks.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchTagItem {
    pub tag_id: Uuid,
    pub title: String,
    pub status: TagStatus,
    pub attached_count: usize,
    pub total_count: usize,
}

/// Pure aggregated snapshot of all editable properties across `selected_tasks`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BatchSelectionSummary {
    pub count: usize,
    pub status: BatchFieldValue<TaskLifecycleStatus>,
    pub active_count: usize,
    pub completed_count: usize,
    pub dropped_count: usize,
    pub own_flagged: BatchFieldValue<bool>,
    pub flagged_count: usize,
    pub effective_flagged_count: usize,
    pub project_id: BatchFieldValue<Option<Uuid>>,
    pub project_display_label: String,
    pub common_tags: Vec<BatchTagItem>,
    pub partial_tags: Vec<BatchTagItem>,
    pub defer_at: BatchFieldValue<Option<FloatingLocalDateTime>>,
    pub any_defer_set: bool,
    pub planned_at: BatchFieldValue<Option<FloatingLocalDateTime>>,
    pub any_planned_set: bool,
    pub due_at: BatchFieldValue<Option<FloatingLocalDateTime>>,
    pub any_due_set: bool,
}

/// Computes the deterministic uniform-vs-mixed summary for `selected_tasks`.
pub fn summarize_batch_selection(
    selected_tasks: &[&TaskItemView],
    all_projects: &[ProjectSummary],
    all_tags: &[TagSummary],
) -> BatchSelectionSummary {
    let total = selected_tasks.len();
    if total == 0 {
        return BatchSelectionSummary {
            count: 0,
            status: BatchFieldValue::Uniform(TaskLifecycleStatus::Active),
            active_count: 0,
            completed_count: 0,
            dropped_count: 0,
            own_flagged: BatchFieldValue::Uniform(false),
            flagged_count: 0,
            effective_flagged_count: 0,
            project_id: BatchFieldValue::Uniform(None),
            project_display_label: "收件箱（无所属项目）".to_string(),
            common_tags: Vec::new(),
            partial_tags: Vec::new(),
            defer_at: BatchFieldValue::Uniform(None),
            any_defer_set: false,
            planned_at: BatchFieldValue::Uniform(None),
            any_planned_set: false,
            due_at: BatchFieldValue::Uniform(None),
            any_due_set: false,
        };
    }

    let first = selected_tasks[0];
    let mut active_count = 0usize;
    let mut completed_count = 0usize;
    let mut dropped_count = 0usize;
    let mut flagged_count = 0usize;
    let mut effective_flagged_count = 0usize;
    let mut any_defer_set = false;
    let mut any_planned_set = false;
    let mut any_due_set = false;

    let first_status = first.task.lifecycle_status();
    let mut status_uniform = true;

    let first_flagged = first.task.flagged;
    let mut flagged_uniform = true;

    let first_project_id = first.task.project_id;
    let mut project_uniform = true;

    let first_defer = &first.task.defer_at;
    let mut defer_uniform = true;

    let first_planned = &first.task.planned_at;
    let mut planned_uniform = true;

    let first_due = &first.task.due_at;
    let mut due_uniform = true;

    // Count tag coverage across selected tasks (deduplicating per task defensively).
    let mut tag_counts: HashMap<Uuid, (String, TagStatus, usize)> = HashMap::new();
    for item in selected_tasks {
        let task = &item.task;
        let st = task.lifecycle_status();
        match st {
            TaskLifecycleStatus::Active => active_count += 1,
            TaskLifecycleStatus::Completed => completed_count += 1,
            TaskLifecycleStatus::Dropped => dropped_count += 1,
        }
        if st != first_status {
            status_uniform = false;
        }
        if task.flagged {
            flagged_count += 1;
        }
        if item.effective.effective_flagged {
            effective_flagged_count += 1;
        }
        if task.flagged != first_flagged {
            flagged_uniform = false;
        }
        if task.project_id != first_project_id {
            project_uniform = false;
        }
        if task.defer_at.is_some() {
            any_defer_set = true;
        }
        if &task.defer_at != first_defer {
            defer_uniform = false;
        }
        if task.planned_at.is_some() {
            any_planned_set = true;
        }
        if &task.planned_at != first_planned {
            planned_uniform = false;
        }
        if task.due_at.is_some() {
            any_due_set = true;
        }
        if &task.due_at != first_due {
            due_uniform = false;
        }

        let mut seen_in_task = HashSet::with_capacity(item.tags.len());
        for tag in &item.tags {
            if seen_in_task.insert(tag.id) {
                tag_counts
                    .entry(tag.id)
                    .and_modify(|entry| entry.2 += 1)
                    .or_insert_with(|| (tag.title.clone(), tag.status, 1));
            }
        }
    }

    let project_id = if project_uniform {
        BatchFieldValue::Uniform(first_project_id)
    } else {
        BatchFieldValue::Mixed
    };
    let project_display_label = match project_id {
        BatchFieldValue::Uniform(None) => "收件箱（无所属项目）".to_string(),
        BatchFieldValue::Uniform(Some(pid)) => all_projects
            .iter()
            .find(|p| p.project.id == pid)
            .map(|p| match p.project.status {
                ProjectStatus::Active => p.project.title.clone(),
                other => format!("{}（{}）", p.project.title, project_status_label(other)),
            })
            .or_else(|| first.project_title.clone())
            .unwrap_or_else(|| "已选项目".to_string()),
        BatchFieldValue::Mixed => "多项不同".to_string(),
    };

    // Order tags deterministically following `all_tags` order, then title/UUID for any unindexed tag.
    let tag_rank: HashMap<Uuid, usize> = all_tags
        .iter()
        .enumerate()
        .map(|(idx, s)| (s.tag.id, idx))
        .collect();
    let mut common_tags = Vec::new();
    let mut partial_tags = Vec::new();
    for (tag_id, (title, status, attached_count)) in tag_counts {
        let item = BatchTagItem {
            tag_id,
            title,
            status,
            attached_count,
            total_count: total,
        };
        if attached_count == total {
            common_tags.push(item);
        } else {
            partial_tags.push(item);
        }
    }
    let sort_tag_items = |items: &mut Vec<BatchTagItem>| {
        items.sort_by(|a, b| {
            let ra = tag_rank.get(&a.tag_id).copied().unwrap_or(usize::MAX);
            let rb = tag_rank.get(&b.tag_id).copied().unwrap_or(usize::MAX);
            ra.cmp(&rb)
                .then_with(|| a.title.cmp(&b.title))
                .then_with(|| a.tag_id.cmp(&b.tag_id))
        });
    };
    sort_tag_items(&mut common_tags);
    sort_tag_items(&mut partial_tags);

    BatchSelectionSummary {
        count: total,
        status: if status_uniform {
            BatchFieldValue::Uniform(first_status)
        } else {
            BatchFieldValue::Mixed
        },
        active_count,
        completed_count,
        dropped_count,
        own_flagged: if flagged_uniform {
            BatchFieldValue::Uniform(first_flagged)
        } else {
            BatchFieldValue::Mixed
        },
        flagged_count,
        effective_flagged_count,
        project_id,
        project_display_label,
        common_tags,
        partial_tags,
        defer_at: if defer_uniform {
            BatchFieldValue::Uniform(first_defer.clone())
        } else {
            BatchFieldValue::Mixed
        },
        any_defer_set,
        planned_at: if planned_uniform {
            BatchFieldValue::Uniform(first_planned.clone())
        } else {
            BatchFieldValue::Mixed
        },
        any_planned_set,
        due_at: if due_uniform {
            BatchFieldValue::Uniform(first_due.clone())
        } else {
            BatchFieldValue::Mixed
        },
        any_due_set,
    }
}

/// Computes the resulting timestamp for one task under a batch quick-offset button
/// (`今天` / `+1 天` / `+1 周` / `+1 个月`), delegating to `fovea-core`'s
/// [`apply_quick_offset_with_default`]: a task whose `kind` date is still empty receives the
/// configured default time for `kind`.
pub fn resolve_batch_quick_offset(
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    offset: ScheduleQuickOffset,
    kind: ScheduleKind,
    default_times: DefaultTimes,
) -> CoreResult<FloatingLocalDateTime> {
    apply_quick_offset_with_default(current, today, offset, default_times.for_kind(kind))
}

/// Computes the resulting planned timestamp for one task under a batch quick-offset button
/// (`今天` / `+1 天` / `+1 周` / `+1 个月`, `OPT-17`).
pub fn resolve_batch_planned_quick_offset(
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    offset: ScheduleQuickOffset,
    default_times: DefaultTimes,
) -> CoreResult<FloatingLocalDateTime> {
    apply_planned_quick_offset(current, today, offset, default_times)
}

// ---------------------------------------------------------------------------
// 3. Batch Inspector Actions, State & Render Context
// ---------------------------------------------------------------------------

/// Deferred batch mutation emitted by [`render_batch_inspector`] on user interaction.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchInspectorAction {
    /// Collapse multi-selection back to the primary focused task (`[取消多选]`).
    ClearMultiSelect,
    /// Set lifecycle status (`Completed` / `Dropped` / `Active`) across all selected tasks.
    SetStatus(TaskLifecycleStatus),
    /// Set own `flagged` state (`true` = 全部标旗, `false` = 取消旗标) across all selected tasks.
    SetFlagged(bool),
    /// Assign all selected tasks to `Some(project_id)` or move back to Inbox (`None`).
    AssignProject(Option<Uuid>),
    /// Attach `tag_id` to all selected tasks (idempotent for tasks already bearing it).
    AddTag { tag_id: Uuid },
    /// Remove `tag_id` from all selected tasks that currently bear it.
    RemoveTag { tag_id: Uuid },
    /// Create a tag named `title` (or reuse an exact case-insensitive match) and attach it to all
    /// selected tasks.
    CreateAndAddTag { title: String },
    /// Set every selected task's `defer_at` to a concrete timestamp (or `None` to clear).
    SetDefer(Option<FloatingLocalDateTime>),
    /// Shift every selected task's `defer_at` using `ScheduleQuickOffset`.
    OffsetDefer(ScheduleQuickOffset),
    /// Set every selected task's `due_at` to a concrete timestamp (or `None` to clear).
    SetDue(Option<FloatingLocalDateTime>),
    /// Shift every selected task's `due_at` using `ScheduleQuickOffset`.
    OffsetDue(ScheduleQuickOffset),
    /// Export selected tasks to clipboard as a Markdown Checklist (`OPT-21`).
    CopySelectedAsMarkdown,
    /// Export selected tasks to clipboard as OmniFocus TaskPaper (`OPT-21`).
    CopySelectedAsTaskPaper,
    /// Open the structured outline batch-import modal targeting the current container (`OPT-21`).
    OpenOutlineImport,
    /// Soft-delete all selected tasks as a single undoable `UndoOperation::Batch`.
    DeleteSelected,
    /// Non-blocking Chinese validation error surfaced in the stage alert banner.
    ReportValidationError(String),
}

/// Typed batch mutation for the third schedule tier (`计划于` / `planned_at`, `OPT-17`).
///
/// Queued on [`BatchInspectorState::pending_planned_actions`] and drained via
/// [`BatchInspectorState::take_planned_actions`] so existing [`BatchInspectorAction`] consumers
/// stay compile-compatible while integration wires atomic batch `planned_at` Undo in one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum BatchPlannedAction {
    /// Set every selected task's `planned_at` to a concrete timestamp (or `None` to clear).
    SetPlanned(Option<FloatingLocalDateTime>),
    /// Shift every selected task's `planned_at` using `ScheduleQuickOffset`.
    OffsetPlanned(ScheduleQuickOffset),
}

/// Read-only cached context passed into [`render_batch_inspector`] each frame (zero SQLite I/O).
pub struct BatchInspectorContext<'a> {
    pub selected_tasks: &'a [&'a TaskItemView],
    pub all_projects: &'a [ProjectSummary],
    pub all_tags: &'a [TagSummary],
    pub now_local: NaiveDateTime,
    /// Default times added to date-only defer / planned / due input (Preferences「日期与时间」).
    pub default_times: DefaultTimes,
}

/// In-memory editable draft and popover filter state owned by the host for the Batch Inspector.
#[derive(Debug, Clone)]
pub struct BatchInspectorState {
    pub project_filter: String,
    pub tag_filter: String,
    pub defer_text: String,
    pub planned_text: String,
    pub due_text: String,
    project_filter_was_focused: bool,
    tag_filter_was_focused: bool,
    defer_was_focused: bool,
    planned_was_focused: bool,
    due_was_focused: bool,
    selection_fingerprint: Vec<Uuid>,
    last_synced_defer: BatchFieldValue<Option<FloatingLocalDateTime>>,
    last_synced_planned: BatchFieldValue<Option<FloatingLocalDateTime>>,
    last_synced_due: BatchFieldValue<Option<FloatingLocalDateTime>>,
    /// Pending batch planned-date mutations (`OPT-17`), drained via [`Self::take_planned_actions`].
    pub pending_planned_actions: Vec<BatchPlannedAction>,
}

impl Default for BatchInspectorState {
    fn default() -> Self {
        Self::new()
    }
}

impl BatchInspectorState {
    /// Creates an empty [`BatchInspectorState`].
    pub fn new() -> Self {
        Self {
            project_filter: String::new(),
            tag_filter: String::new(),
            defer_text: String::new(),
            planned_text: String::new(),
            due_text: String::new(),
            project_filter_was_focused: false,
            tag_filter_was_focused: false,
            defer_was_focused: false,
            planned_was_focused: false,
            due_was_focused: false,
            selection_fingerprint: Vec::new(),
            last_synced_defer: BatchFieldValue::Uniform(None),
            last_synced_planned: BatchFieldValue::Uniform(None),
            last_synced_due: BatchFieldValue::Uniform(None),
            pending_planned_actions: Vec::new(),
        }
    }

    /// Drains all pending batch planned-date mutations queued during [`render_batch_inspector`]
    /// (`OPT-17`).
    pub fn take_planned_actions(&mut self) -> Vec<BatchPlannedAction> {
        std::mem::take(&mut self.pending_planned_actions)
    }

    /// Returns `true` if any batch inspector input field currently holds editing focus
    /// (used to prevent global `Ctrl+Z`, `Ctrl+A`, or single-key shortcuts from hijacking input).
    pub const fn has_focused_input(&self) -> bool {
        self.project_filter_was_focused
            || self.tag_filter_was_focused
            || self.defer_was_focused
            || self.planned_was_focused
            || self.due_was_focused
    }

    /// Clears all per-field focus tracking flags (e.g. when switching back to single inspector).
    pub fn clear_focus_flags(&mut self) {
        self.project_filter_was_focused = false;
        self.tag_filter_was_focused = false;
        self.defer_was_focused = false;
        self.planned_was_focused = false;
        self.due_was_focused = false;
    }

    /// Resets all drafts and cached selection baselines.
    pub fn reset(&mut self) {
        *self = Self::new();
    }

    /// Synchronizes date text drafts from `summary` without clobbering actively focused inputs.
    pub fn sync_from_summary(&mut self, selected_ids: &[Uuid], summary: &BatchSelectionSummary) {
        let selection_changed = self.selection_fingerprint != selected_ids;
        if selection_changed {
            self.selection_fingerprint.clear();
            self.selection_fingerprint.extend_from_slice(selected_ids);
            self.project_filter.clear();
            self.tag_filter.clear();
            self.defer_text = schedule_draft_for_summary(&summary.defer_at);
            self.planned_text = schedule_draft_for_summary(&summary.planned_at);
            self.due_text = schedule_draft_for_summary(&summary.due_at);
            self.last_synced_defer = summary.defer_at.clone();
            self.last_synced_planned = summary.planned_at.clone();
            self.last_synced_due = summary.due_at.clone();
            self.clear_focus_flags();
            return;
        }

        if !self.defer_was_focused && self.last_synced_defer != summary.defer_at {
            self.defer_text = schedule_draft_for_summary(&summary.defer_at);
            self.last_synced_defer = summary.defer_at.clone();
        }
        if !self.planned_was_focused && self.last_synced_planned != summary.planned_at {
            self.planned_text = schedule_draft_for_summary(&summary.planned_at);
            self.last_synced_planned = summary.planned_at.clone();
        }
        if !self.due_was_focused && self.last_synced_due != summary.due_at {
            self.due_text = schedule_draft_for_summary(&summary.due_at);
            self.last_synced_due = summary.due_at.clone();
        }
    }
}

fn schedule_draft_for_summary(field: &BatchFieldValue<Option<FloatingLocalDateTime>>) -> String {
    match field {
        BatchFieldValue::Uniform(Some(dt)) => format_inspector_schedule(dt),
        BatchFieldValue::Uniform(None) | BatchFieldValue::Mixed => String::new(),
    }
}

// ---------------------------------------------------------------------------
// 4. Right-Hand Batch Inspector Grouped-Card UI
// ---------------------------------------------------------------------------

/// Renders the OmniFocus 4-styled right-hand Batch Inspector panel (`已选中 N 项任务`).
///
/// Uses `palette.inspector_bg` + white rounded grouped cards (`palette.inspector_card_bg`)
/// across Light and Dark themes, and never calls `ui.request_repaint()`, preserving 30-frame
/// idle steady-state `repaint == false`.
pub fn render_batch_inspector(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut BatchInspectorState,
    ctx: &BatchInspectorContext<'_>,
) -> Vec<BatchInspectorAction> {
    let mut actions = Vec::new();
    if ctx.selected_tasks.is_empty() {
        state.clear_focus_flags();
        return actions;
    }

    let selected_ids: Vec<Uuid> = ctx.selected_tasks.iter().map(|t| t.task.id).collect();
    let summary = summarize_batch_selection(ctx.selected_tasks, ctx.all_projects, ctx.all_tags);
    state.sync_from_summary(&selected_ids, &summary);

    ui.key("fovea_batch_inspector", |ui| {
        ui.column().fill().bg(palette.inspector_bg).children(|ui| {
            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().px(12).py(10).gap(8).children(|ui| {
                    // 1. Top summary card ("已选中 N 项任务" + [取消多选])
                    render_summary_card(ui, palette, summary.count, &mut actions);

                    // 2. Batch status & flag card
                    render_status_and_flag_card(ui, palette, &summary, &mut actions);

                    // 3. Batch project assignment card (with searchable popover)
                    render_project_card(
                        ui,
                        palette,
                        state,
                        &summary,
                        ctx.all_projects,
                        &mut actions,
                    );

                    // 4. Batch tags card (common pills, partial pills, + 添加标签 popover)
                    render_tags_card(ui, palette, state, &summary, ctx.all_tags, &mut actions);

                    // 5. Batch schedule card (推迟至 / 截止于 with smart input, calendar & quick bar)
                    render_schedule_card(
                        ui,
                        palette,
                        state,
                        &summary,
                        ctx.now_local,
                        ctx.default_times,
                        &mut actions,
                    );

                    // 5b. Outline clipboard export/import card (`OPT-21`)
                    render_outline_clipboard_card(ui, palette, &mut actions);

                    // 6. Bottom danger action card ([批量删除这 N 项任务])
                    render_danger_card(ui, palette, summary.count, &mut actions);
                });
            });
        });
    });

    actions
}

/// Card 1: Top selection count summary & `[取消多选]` exit button.
fn render_summary_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    count: usize,
    actions: &mut Vec<BatchInspectorAction>,
) {
    let accent = palette.toolbar_active_fg;
    ui.column()
        .w_fill()
        .p(10)
        .gap(6)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(8)
                .children(|ui| {
                    ui.row().gap(6).items_center().children(|ui| {
                        ui.container(
                            Style::default()
                                .w(22)
                                .h(22)
                                .rounded(6)
                                .bg(accent.alpha(if palette.is_dark { 0.22 } else { 0.12 })),
                        )
                        .items_center()
                        .justify_center()
                        .children(|ui| {
                            ui.icon(IconName::Check).size(13).text_color(accent);
                        });
                        ui.text(format!("已选中 {count} 项任务"))
                            .text_size(13.5)
                            .font_semibold()
                            .text_color(palette.text_primary);
                    });

                    if batch_compact_button(
                        ui,
                        palette,
                        "取消多选",
                        "取消多选",
                        "退出多选并回到当前主焦点任务 (Esc)",
                        64.0,
                        24.0,
                        BatchButtonTone::Subtle,
                    ) {
                        actions.push(BatchInspectorAction::ClearMultiSelect);
                    }
                });

            ui.text("批量编辑将作为单次事务提交，可按 Ctrl+Z 整体撤销")
                .text_size(11)
                .text_color(palette.text_muted)
                .truncate();
        });
}

/// Card 2: Batch lifecycle status (`[全部完成]` / `[全部放弃]` / `[重新激活]`) and flag controls.
fn render_status_and_flag_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    summary: &BatchSelectionSummary,
    actions: &mut Vec<BatchInspectorAction>,
) {
    ui.column()
        .w_fill()
        .p(10)
        .gap(8)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            // Status header + consistency badge
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(6)
                .children(|ui| {
                    batch_section_heading(ui, palette, "批量状态");
                    match summary.status {
                        BatchFieldValue::Uniform(st) => {
                            let label = format!("全部{}", task_status_label(st));
                            ui.text(&label)
                                .text_size(11)
                                .font_medium()
                                .text_color(palette.text_secondary);
                        }
                        BatchFieldValue::Mixed => {
                            mixed_indicator_pill(ui, palette, "多项不同");
                        }
                    }
                });

            // 3 status buttons: [全部完成] [全部放弃] [重新激活]
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                let is_all_done =
                    summary.status == BatchFieldValue::Uniform(TaskLifecycleStatus::Completed);
                let is_all_dropped =
                    summary.status == BatchFieldValue::Uniform(TaskLifecycleStatus::Dropped);
                let is_all_active =
                    summary.status == BatchFieldValue::Uniform(TaskLifecycleStatus::Active);

                if batch_flex_button(
                    ui,
                    palette,
                    "全部完成",
                    "批量设为已完成",
                    "将所选任务全部标记为已完成",
                    if is_all_done {
                        BatchButtonTone::ActiveAccent
                    } else {
                        BatchButtonTone::Neutral
                    },
                ) {
                    actions.push(BatchInspectorAction::SetStatus(
                        TaskLifecycleStatus::Completed,
                    ));
                }

                if batch_flex_button(
                    ui,
                    palette,
                    "全部放弃",
                    "批量设为已放弃",
                    "将所选任务全部标记为已放弃",
                    if is_all_dropped {
                        BatchButtonTone::ActiveAccent
                    } else {
                        BatchButtonTone::Neutral
                    },
                ) {
                    actions.push(BatchInspectorAction::SetStatus(
                        TaskLifecycleStatus::Dropped,
                    ));
                }

                if batch_flex_button(
                    ui,
                    palette,
                    "重新激活",
                    "批量重新激活",
                    "将所选任务全部恢复为活跃状态",
                    if is_all_active {
                        BatchButtonTone::ActiveAccent
                    } else {
                        BatchButtonTone::Neutral
                    },
                ) {
                    actions.push(BatchInspectorAction::SetStatus(TaskLifecycleStatus::Active));
                }
            });

            batch_card_divider(ui, palette);

            // Flag header + state badge (explicitly indicates mixed state)
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(6)
                .children(|ui| {
                    batch_section_heading(ui, palette, "旗标");
                    match summary.own_flagged {
                        BatchFieldValue::Uniform(true) => {
                            ui.row().gap(4).items_center().children(|ui| {
                                ui.icon(IconName::Flag)
                                    .size(11)
                                    .text_color(palette.flag_active);
                                ui.text("全部已标旗")
                                    .text_size(11)
                                    .font_medium()
                                    .text_color(palette.flag_active);
                            });
                        }
                        BatchFieldValue::Uniform(false) => {
                            ui.text("未标旗")
                                .text_size(11)
                                .text_color(palette.text_muted);
                        }
                        BatchFieldValue::Mixed => {
                            let label = format!(
                                "多项不同（{}/{} 已标旗）",
                                summary.flagged_count, summary.count
                            );
                            mixed_flag_indicator_pill(ui, palette, &label);
                        }
                    }
                });

            // 2 flag toggle buttons: [全部标旗] / [取消旗标]
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                let all_flagged = summary.own_flagged == BatchFieldValue::Uniform(true);
                let none_flagged = summary.own_flagged == BatchFieldValue::Uniform(false);

                if batch_flag_action_button(
                    ui,
                    palette,
                    "全部标旗",
                    "批量全部标旗",
                    "为所有选中任务添加橙色旗标",
                    true,
                    all_flagged,
                ) {
                    actions.push(BatchInspectorAction::SetFlagged(true));
                }

                if batch_flag_action_button(
                    ui,
                    palette,
                    "取消旗标",
                    "批量取消旗标",
                    "取消所有选中任务的自身旗标",
                    false,
                    none_flagged,
                ) {
                    actions.push(BatchInspectorAction::SetFlagged(false));
                }
            });
        });
}

/// Card 3: Batch project assignment card with filterable popover (`移回收件箱` + active projects).
fn render_project_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut BatchInspectorState,
    summary: &BatchSelectionSummary,
    all_projects: &[ProjectSummary],
    actions: &mut Vec<BatchInspectorAction>,
) {
    ui.column()
        .w_fill()
        .p(10)
        .gap(6)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(6)
                .children(|ui| {
                    batch_section_heading(ui, palette, "所属项目");
                    if summary.project_id.is_mixed() {
                        mixed_indicator_pill(ui, palette, "多项不同");
                    } else if summary.project_id == BatchFieldValue::Uniform(None) {
                        ui.text("收件箱")
                            .text_size(11)
                            .text_color(palette.text_muted);
                    }
                });

            let is_mixed = summary.project_id.is_mixed();
            let display = summary.project_display_label.as_str();
            let trigger_resp =
                focusable_button_canvas(ui, Sizing::FILL, 30, &[Key::Space, Key::Enter])
                    .aria_role(Role::Button)
                    .aria_label("批量选择所属项目")
                    .aria_value(display)
                    .rounded(6)
                    .paint(|p| {
                        let (w, h) = p.size();
                        let w = if w > 1.0 { w } else { 220.0 };
                        let h = if h > 1.0 { h } else { 30.0 };
                        let hovered = p.response().hovered();
                        let pressed = p.response().pressed();
                        let bg = if pressed {
                            palette.inspector_seg_pressed_bg
                        } else if hovered {
                            palette.inspector_seg_hover_bg
                        } else {
                            palette.inspector_field_bg
                        };
                        p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);
                        p.icon(
                            IconName::Folders,
                            Rect::new(9.0, (h - 13.0) / 2.0, 13.0, 13.0),
                            if is_mixed {
                                palette.text_muted
                            } else {
                                COLOR_PROJECTS
                            },
                        );

                        let font = Font::ui(12.0);
                        let fg = if is_mixed {
                            palette.text_muted
                        } else {
                            palette.text_primary
                        };
                        let max_chars = (((w - 52.0).max(40.0)) / 12.0).floor() as usize;
                        let truncated = truncate_label(display, max_chars.max(4));
                        p.text(font, (28.0, (h - 14.0) / 2.0), &truncated, fg);

                        p.icon(
                            IconName::ChevronDown,
                            Rect::new(w - 22.0, (h - 13.0) / 2.0, 13.0, 13.0),
                            palette.text_muted,
                        );
                    });

            if trigger_resp.hovered() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            ui.tooltip(&trigger_resp, "点击批量分配所属项目或移回收件箱");

            let popover_open = ui
                .popover(&trigger_resp)
                .w(248)
                .align(Align::Start)
                .children(|ui| {
                    render_batch_project_popover(
                        ui,
                        palette,
                        state,
                        summary,
                        all_projects,
                        actions,
                    );
                })
                .is_some();

            if !popover_open {
                state.project_filter_was_focused = false;
            }
        });
}

fn render_batch_project_popover(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut BatchInspectorState,
    summary: &BatchSelectionSummary,
    all_projects: &[ProjectSummary],
    actions: &mut Vec<BatchInspectorAction>,
) {
    ui.column().w_fill().gap(6).children(|ui| {
        let input_resp = ui
            .text_input(&mut state.project_filter)
            .small()
            .placeholder("筛选项目…")
            .aria_label("批量筛选所属项目")
            .w_fill()
            .response();
        state.project_filter_was_focused = input_resp.focused();

        let needle = state.project_filter.trim().to_lowercase();
        let show_inbox = needle.is_empty()
            || "移回收件箱".contains(&needle)
            || "收件箱".contains(&needle)
            || "无".contains(&needle)
            || "inbox".contains(&needle);

        let uniform_project = summary.project_id.uniform().copied().flatten();
        let matching_projects: Vec<&ProjectSummary> = all_projects
            .iter()
            .filter(|p| {
                let eligible = p.project.status == ProjectStatus::Active
                    || uniform_project == Some(p.project.id);
                eligible && (needle.is_empty() || p.project.title.to_lowercase().contains(&needle))
            })
            .collect();

        ui.scroll().w_fill().max_h(192).children(|ui| {
            ui.column().w_fill().gap(2).children(|ui| {
                if show_inbox {
                    let is_selected = summary.project_id == BatchFieldValue::Uniform(None);
                    if popover_option_row(
                        ui,
                        palette,
                        "batch_proj_inbox",
                        "移回收件箱",
                        "批量项目选项：移回收件箱",
                        if is_selected {
                            IconName::Check
                        } else {
                            IconName::Inbox
                        },
                        if is_selected {
                            COLOR_PROJECTS
                        } else {
                            palette.text_muted
                        },
                        is_selected,
                        None,
                    ) {
                        actions.push(BatchInspectorAction::AssignProject(None));
                        state.project_filter.clear();
                        ui.close_popover();
                    }
                }

                for proj in &matching_projects {
                    let pid = proj.project.id;
                    let is_selected = summary.project_id == BatchFieldValue::Uniform(Some(pid));
                    let status_suffix = match proj.project.status {
                        ProjectStatus::Active => None,
                        other => Some(project_status_label(other)),
                    };
                    let aria = format!("批量项目选项：{}", proj.project.title);
                    if popover_option_row(
                        ui,
                        palette,
                        ("batch_proj", pid),
                        &proj.project.title,
                        &aria,
                        if is_selected {
                            IconName::Check
                        } else {
                            IconName::Folders
                        },
                        if is_selected {
                            COLOR_PROJECTS
                        } else {
                            palette.status_active
                        },
                        is_selected,
                        status_suffix,
                    ) {
                        actions.push(BatchInspectorAction::AssignProject(Some(pid)));
                        state.project_filter.clear();
                        ui.close_popover();
                    }
                }

                if !show_inbox && matching_projects.is_empty() {
                    ui.text("没有匹配的活跃项目")
                        .text_size(11.5)
                        .text_color(palette.text_muted);
                }
            });
        });
    });
}

/// Card 4: Batch tags card showing common pills (solid), partial pills (dashed/muted `"部分"`),
/// and `[+ 添加标签]` searchable/creatable popover.
fn render_tags_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut BatchInspectorState,
    summary: &BatchSelectionSummary,
    all_tags: &[TagSummary],
    actions: &mut Vec<BatchInspectorAction>,
) {
    ui.column()
        .w_fill()
        .p(10)
        .gap(6)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .gap(6)
                .children(|ui| {
                    batch_section_heading(ui, palette, "标签");
                    if summary.common_tags.is_empty() && summary.partial_tags.is_empty() {
                        ui.text("无标签")
                            .text_size(11)
                            .text_color(palette.text_muted);
                    } else if !summary.partial_tags.is_empty() {
                        mixed_indicator_pill(
                            ui,
                            palette,
                            &format!(
                                "共有 {} · 部分 {}",
                                summary.common_tags.len(),
                                summary.partial_tags.len()
                            ),
                        );
                    } else {
                        ui.text(format!("共有 {} 个", summary.common_tags.len()))
                            .text_size(11)
                            .text_color(palette.text_secondary);
                    }
                });

            let add_btn_resp = ui.flow().w_fill().gap(6).items_center().children(|ui| {
                // Solid pills for tags present on ALL selected tasks
                for tag in &summary.common_tags {
                    if batch_common_tag_pill(ui, palette, &tag.title) {
                        actions.push(BatchInspectorAction::RemoveTag { tag_id: tag.tag_id });
                    }
                }

                // Soft dashed-style "部分" pills for tags present on SOME selected tasks
                for tag in &summary.partial_tags {
                    match batch_partial_tag_pill(
                        ui,
                        palette,
                        &tag.title,
                        tag.attached_count,
                        tag.total_count,
                    ) {
                        PartialTagPillAction::ApplyToAll => {
                            actions.push(BatchInspectorAction::AddTag { tag_id: tag.tag_id });
                        }
                        PartialTagPillAction::RemoveFromAll => {
                            actions.push(BatchInspectorAction::RemoveTag { tag_id: tag.tag_id });
                        }
                        PartialTagPillAction::None => {}
                    }
                }

                // [+ 添加标签] trigger button
                let resp = focusable_button_canvas(ui, 84, 24, &[Key::Space, Key::Enter])
                    .aria_role(Role::Button)
                    .aria_label("批量添加标签")
                    .rounded(6)
                    .paint(|p| {
                        let hovered = p.response().hovered();
                        let pressed = p.response().pressed();
                        let bg = if pressed {
                            palette.inspector_seg_pressed_bg
                        } else if hovered {
                            palette.inspector_seg_hover_bg
                        } else {
                            palette.inspector_field_bg
                        };
                        p.rounded(Rect::new(0.0, 0.0, 84.0, 24.0), 6.0, bg);
                        let fg = if hovered {
                            COLOR_TAGS
                        } else {
                            palette.text_secondary
                        };
                        p.icon(IconName::Plus, Rect::new(7.0, 6.0, 12.0, 12.0), fg);
                        p.text(
                            Font::ui(11.5).weight(FontWeight::MEDIUM),
                            (22.0, 4.5),
                            "添加标签",
                            fg,
                        );
                    });
                if resp.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                ui.tooltip(&resp, "为所有选中任务批量追加已有标签或新建标签");
                resp
            });

            if !summary.partial_tags.is_empty() {
                ui.text("提示：点击虚线「部分」标签可补齐到全部任务，点击 × 全部移除")
                    .text_size(10.5)
                    .text_color(palette.text_muted);
            }

            let popover_open = ui
                .popover(&add_btn_resp)
                .w(248)
                .align(Align::Start)
                .children(|ui| {
                    render_batch_tag_popover(ui, palette, state, summary, all_tags, actions);
                })
                .is_some();

            if !popover_open {
                state.tag_filter_was_focused = false;
            }
        });
}

fn render_batch_tag_popover(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut BatchInspectorState,
    summary: &BatchSelectionSummary,
    all_tags: &[TagSummary],
    actions: &mut Vec<BatchInspectorAction>,
) {
    let common_set: HashSet<Uuid> = summary.common_tags.iter().map(|t| t.tag_id).collect();
    let partial_map: HashMap<Uuid, usize> = summary
        .partial_tags
        .iter()
        .map(|t| (t.tag_id, t.attached_count))
        .collect();

    ui.column().w_fill().gap(6).children(|ui| {
        let input_resp = ui
            .text_input(&mut state.tag_filter)
            .small()
            .placeholder("搜索或新建标签…")
            .aria_label("批量搜索或新建标签")
            .w_fill()
            .response();
        state.tag_filter_was_focused = input_resp.focused();

        let trimmed = state.tag_filter.trim().to_string();
        let needle = trimmed.to_lowercase();

        let exact_match = if trimmed.is_empty() {
            None
        } else {
            all_tags
                .iter()
                .find(|s| s.tag.title.trim().eq_ignore_ascii_case(&trimmed))
        };

        if input_resp.submitted() && !trimmed.is_empty() {
            if let Some(existing) = exact_match {
                actions.push(BatchInspectorAction::AddTag {
                    tag_id: existing.tag.id,
                });
            } else {
                actions.push(BatchInspectorAction::CreateAndAddTag { title: trimmed });
            }
            state.tag_filter.clear();
            ui.close_popover();
            return;
        }

        // Offer "+ 新建并添加标签「...」" when user typed a novel tag title
        if !trimmed.is_empty() && exact_match.is_none() {
            let create_label = format!("+ 新建并添加标签「{trimmed}」");
            if popover_option_row(
                ui,
                palette,
                "batch_tag_create",
                &create_label,
                "批量新建并添加标签",
                IconName::Plus,
                COLOR_TAGS,
                false,
                None,
            ) {
                actions.push(BatchInspectorAction::CreateAndAddTag { title: trimmed });
                state.tag_filter.clear();
                ui.close_popover();
                return;
            }
        }

        let matching: Vec<&TagSummary> = all_tags
            .iter()
            .filter(|s| needle.is_empty() || s.tag.title.to_lowercase().contains(&needle))
            .collect();

        if matching.is_empty() {
            ui.text(if all_tags.is_empty() {
                "暂无标签，输入名称按回车即可新建并添加。"
            } else {
                "无匹配标签，按回车即可新建并批量添加。"
            })
            .text_size(11)
            .text_color(palette.text_muted);
            return;
        }

        ui.scroll().w_fill().max_h(176).children(|ui| {
            ui.column().w_fill().gap(2).children(|ui| {
                for tag_summary in matching {
                    let tag = &tag_summary.tag;
                    let is_common = common_set.contains(&tag.id);
                    let partial_count = partial_map.get(&tag.id).copied();
                    let suffix_owned = if is_common {
                        Some("全部".to_string())
                    } else if let Some(k) = partial_count {
                        Some(format!("部分 {k}/{}", summary.count))
                    } else if tag.status == TagStatus::OnHold {
                        Some(tag_status_label(tag.status).to_string())
                    } else {
                        None
                    };
                    let icon = if is_common {
                        IconName::Check
                    } else if partial_count.is_some() {
                        IconName::Minus
                    } else {
                        IconName::Tag
                    };
                    let icon_color = if is_common || partial_count.is_some() {
                        COLOR_TAGS
                    } else if tag.status == TagStatus::OnHold {
                        palette.status_on_hold
                    } else {
                        palette.text_muted
                    };
                    let aria = format!("批量标签选项：{}", tag.title);

                    if popover_option_row(
                        ui,
                        palette,
                        ("batch_tag_opt", tag.id),
                        &tag.title,
                        &aria,
                        icon,
                        icon_color,
                        is_common,
                        suffix_owned.as_deref(),
                    ) {
                        if is_common {
                            actions.push(BatchInspectorAction::RemoveTag { tag_id: tag.id });
                        } else {
                            actions.push(BatchInspectorAction::AddTag { tag_id: tag.id });
                        }
                    }
                }
            });
        });
    });
}

/// Card 5: Batch schedule card (`推迟至` & `截止于`) featuring smart natural-language input
/// (`OPT-06`), calendar + wall-clock time presets popover, and 5-segment quick offset bar.
fn render_schedule_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut BatchInspectorState,
    summary: &BatchSelectionSummary,
    now_local: NaiveDateTime,
    default_times: DefaultTimes,
    actions: &mut Vec<BatchInspectorAction>,
) {
    ui.column()
        .w_fill()
        .p(10)
        .gap(8)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            // Defer sub-section
            let defer_labels = BatchScheduleLabels {
                heading: "推迟至",
                input_aria: "批量推迟日期输入",
                calendar_aria: "批量选择推迟日期",
                time_preset_aria_prefix: "批量推迟时刻",
                today_aria: "批量推迟：今天",
                plus_day_aria: "批量推迟：+1 天",
                plus_week_aria: "批量推迟：+1 周",
                plus_month_aria: "批量推迟：+1 个月",
                clear_aria: "批量清除推迟",
            };
            render_batch_schedule_subsection(
                ui,
                palette,
                ScheduleKind::Defer,
                &defer_labels,
                &mut state.defer_text,
                &mut state.defer_was_focused,
                &summary.defer_at,
                summary.any_defer_set,
                now_local,
                default_times,
                actions,
            );

            batch_card_divider(ui, palette);

            // Planned sub-section (`OPT-17`, between 推迟至 and 截止于)
            let planned_labels = BatchScheduleLabels {
                heading: "计划于",
                input_aria: "批量计划日期输入",
                calendar_aria: "批量选择计划日期",
                time_preset_aria_prefix: "批量计划时刻",
                today_aria: "批量计划：今天",
                plus_day_aria: "批量计划：+1 天",
                plus_week_aria: "批量计划：+1 周",
                plus_month_aria: "批量计划：+1 个月",
                clear_aria: "批量清除计划",
            };
            render_batch_planned_subsection(
                ui,
                palette,
                &planned_labels,
                &mut state.planned_text,
                &mut state.planned_was_focused,
                &summary.planned_at,
                summary.any_planned_set,
                now_local,
                default_times,
                actions,
                &mut state.pending_planned_actions,
            );

            batch_card_divider(ui, palette);

            // Due sub-section
            let due_labels = BatchScheduleLabels {
                heading: "截止于",
                input_aria: "批量截止日期输入",
                calendar_aria: "批量选择截止日期",
                time_preset_aria_prefix: "批量截止时刻",
                today_aria: "批量截止：今天",
                plus_day_aria: "批量截止：+1 天",
                plus_week_aria: "批量截止：+1 周",
                plus_month_aria: "批量截止：+1 个月",
                clear_aria: "批量清除截止",
            };
            render_batch_schedule_subsection(
                ui,
                palette,
                ScheduleKind::Due,
                &due_labels,
                &mut state.due_text,
                &mut state.due_was_focused,
                &summary.due_at,
                summary.any_due_set,
                now_local,
                default_times,
                actions,
            );
        });
}

struct BatchScheduleLabels<'a> {
    heading: &'a str,
    input_aria: &'a str,
    calendar_aria: &'a str,
    time_preset_aria_prefix: &'a str,
    today_aria: &'a str,
    plus_day_aria: &'a str,
    plus_week_aria: &'a str,
    plus_month_aria: &'a str,
    clear_aria: &'a str,
}

#[allow(clippy::too_many_arguments)]
fn render_batch_schedule_subsection(
    ui: &mut Ui<'_>,
    palette: &Palette,
    kind: ScheduleKind,
    labels: &BatchScheduleLabels<'_>,
    draft: &mut String,
    was_focused: &mut bool,
    field_value: &BatchFieldValue<Option<FloatingLocalDateTime>>,
    any_set: bool,
    now_local: NaiveDateTime,
    default_times: DefaultTimes,
    actions: &mut Vec<BatchInspectorAction>,
) {
    let today = now_local.date();
    let uniform_dt = field_value.uniform().and_then(|opt| opt.as_ref());

    ui.column().w_fill().gap(4).children(|ui| {
        // Heading + uniform / mixed badge
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .gap(6)
            .children(|ui| {
                batch_section_heading(ui, palette, labels.heading);
                match field_value {
                    BatchFieldValue::Uniform(Some(dt)) => {
                        ui.text(format_inspector_schedule(dt))
                            .text_size(11)
                            .mono()
                            .text_color(palette.text_secondary);
                    }
                    BatchFieldValue::Uniform(None) => {
                        ui.text("无").text_size(11).text_color(palette.text_muted);
                    }
                    BatchFieldValue::Mixed => {
                        mixed_indicator_pill(ui, palette, "多项不同");
                    }
                }
            });

        // Smart natural-language date TextInput + Calendar & Time Preset Popover
        let placeholder = if field_value.is_mixed() {
            "多项不同（如 下周一 / +3d）"
        } else {
            "无（如 明天 / 下周一 / +3d）"
        };

        ui.row().w_fill().gap(6).items_center().children(|ui| {
            let input_resp = ui
                .text_input(draft)
                .small()
                .placeholder(placeholder)
                .aria_label(labels.input_aria)
                .w_fill()
                .response();
            *was_focused = input_resp.focused();

            if input_resp.submitted() {
                match parse_schedule_input_with_defaults(draft, kind, now_local, default_times) {
                    Ok(parsed) => {
                        *draft = parsed
                            .as_ref()
                            .map(format_inspector_schedule)
                            .unwrap_or_default();
                        emit_batch_schedule_set(kind, parsed, actions);
                    }
                    Err(msg) => {
                        actions.push(BatchInspectorAction::ReportValidationError(msg));
                    }
                }
            }

            let cal_btn = ui
                .button("选择日期")
                .icon(IconName::Calendar)
                .icon_only()
                .outline()
                .small()
                .aria_label(labels.calendar_aria)
                .tooltip("打开日历批量设置日期与时刻")
                .response();

            ui.popover(&cal_btn).align(Align::End).children(|ui| {
                ui.column().gap(6).children(|ui| {
                    let mut picked_date = uniform_dt.and_then(to_cpui_date);
                    if ui.calendar(&mut picked_date).changed()
                        && let Some(date) = picked_date
                    {
                        match date_from_calendar(date, uniform_dt, kind, default_times) {
                            Ok(dt) => {
                                *draft = format_inspector_schedule(&dt);
                                emit_batch_schedule_set(kind, Some(dt), actions);
                                ui.close_popover();
                            }
                            Err(err) => {
                                actions.push(BatchInspectorAction::ReportValidationError(
                                    err.to_string(),
                                ));
                            }
                        }
                    }

                    batch_card_divider(ui, palette);

                    if let Some(updated) = render_calendar_time_preset_bar(
                        ui,
                        palette,
                        kind,
                        uniform_dt,
                        today,
                        labels.time_preset_aria_prefix,
                        default_times,
                    ) {
                        *draft = format_inspector_schedule(&updated);
                        emit_batch_schedule_set(kind, Some(updated), actions);
                    }
                });
            });
        });

        // Live natural-language parsing preview (`OPT-06`)
        match preview_schedule_input(draft, kind, now_local, default_times) {
            ScheduleInputPreview::Hidden => {}
            ScheduleInputPreview::Resolved { preview, .. } => {
                ui.text(&preview)
                    .text_size(11)
                    .text_color(palette.text_muted)
                    .truncate();
            }
            ScheduleInputPreview::Invalid(err_hint) => {
                ui.text(&err_hint)
                    .text_size(11)
                    .text_color(palette.overdue)
                    .truncate();
            }
        }

        // 5-segment quick offset bar: `今天 | +1 天 | +1 周 | +1 个月 | ✕`
        batch_quick_date_offset_bar(ui, palette, kind, labels, any_set, actions);
    });
}

#[allow(clippy::too_many_arguments)]
fn render_batch_planned_subsection(
    ui: &mut Ui<'_>,
    palette: &Palette,
    labels: &BatchScheduleLabels<'_>,
    draft: &mut String,
    was_focused: &mut bool,
    field_value: &BatchFieldValue<Option<FloatingLocalDateTime>>,
    any_set: bool,
    now_local: NaiveDateTime,
    default_times: DefaultTimes,
    actions: &mut Vec<BatchInspectorAction>,
    planned_actions: &mut Vec<BatchPlannedAction>,
) {
    let today = now_local.date();
    let uniform_dt = field_value.uniform().and_then(|opt| opt.as_ref());

    ui.column().w_fill().gap(4).children(|ui| {
        // Heading + uniform / mixed badge
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .gap(6)
            .children(|ui| {
                batch_section_heading(ui, palette, labels.heading);
                match field_value {
                    BatchFieldValue::Uniform(Some(dt)) => {
                        ui.text(format_inspector_schedule(dt))
                            .text_size(11)
                            .mono()
                            .text_color(palette.text_secondary);
                    }
                    BatchFieldValue::Uniform(None) => {
                        ui.text("无").text_size(11).text_color(palette.text_muted);
                    }
                    BatchFieldValue::Mixed => {
                        mixed_indicator_pill(ui, palette, "多项不同");
                    }
                }
            });

        // Smart natural-language date TextInput + Calendar & Time Preset Popover
        let placeholder = if field_value.is_mixed() {
            "多项不同（如 明天 / 周五 / +2d）"
        } else {
            "无（如 明天 / 周五 / +2d）"
        };

        ui.row().w_fill().gap(6).items_center().children(|ui| {
            let input_resp = ui
                .text_input(draft)
                .small()
                .placeholder(placeholder)
                .aria_label(labels.input_aria)
                .w_fill()
                .response();
            *was_focused = input_resp.focused();

            if input_resp.submitted() {
                match parse_planned_schedule_input_at(draft, now_local, default_times) {
                    Ok(parsed) => {
                        *draft = parsed
                            .as_ref()
                            .map(format_inspector_schedule)
                            .unwrap_or_default();
                        planned_actions.push(BatchPlannedAction::SetPlanned(parsed));
                    }
                    Err(msg) => {
                        actions.push(BatchInspectorAction::ReportValidationError(msg));
                    }
                }
            }

            let cal_btn = ui
                .button("选择日期")
                .icon(IconName::Calendar)
                .icon_only()
                .outline()
                .small()
                .aria_label(labels.calendar_aria)
                .tooltip("打开日历批量设置计划日期与时刻")
                .response();

            ui.popover(&cal_btn).align(Align::End).children(|ui| {
                ui.column().gap(6).children(|ui| {
                    let mut picked_date = uniform_dt.and_then(to_cpui_date);
                    if ui.calendar(&mut picked_date).changed()
                        && let Some(date) = picked_date
                    {
                        match planned_date_from_calendar(date, uniform_dt, default_times) {
                            Ok(dt) => {
                                *draft = format_inspector_schedule(&dt);
                                planned_actions.push(BatchPlannedAction::SetPlanned(Some(dt)));
                                ui.close_popover();
                            }
                            Err(err) => {
                                actions.push(BatchInspectorAction::ReportValidationError(
                                    err.to_string(),
                                ));
                            }
                        }
                    }

                    batch_card_divider(ui, palette);

                    if let Some(updated) = render_planned_time_preset_bar(
                        ui,
                        palette,
                        uniform_dt,
                        today,
                        labels.time_preset_aria_prefix,
                        default_times,
                    ) {
                        *draft = format_inspector_schedule(&updated);
                        planned_actions.push(BatchPlannedAction::SetPlanned(Some(updated)));
                    }
                });
            });
        });

        // Live natural-language parsing preview (`OPT-06` + `OPT-17`)
        match preview_planned_schedule_input(draft, now_local, default_times) {
            ScheduleInputPreview::Hidden => {}
            ScheduleInputPreview::Resolved { preview, .. } => {
                ui.text(&preview)
                    .text_size(11)
                    .text_color(palette.text_muted)
                    .truncate();
            }
            ScheduleInputPreview::Invalid(err_hint) => {
                ui.text(&err_hint)
                    .text_size(11)
                    .text_color(palette.overdue)
                    .truncate();
            }
        }

        // 5-segment quick offset bar: `今天 | +1 天 | +1 周 | +1 个月 | ✕`
        batch_planned_quick_date_offset_bar(ui, palette, labels, any_set, planned_actions);
    });
}

fn batch_planned_quick_date_offset_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    labels: &BatchScheduleLabels<'_>,
    any_set: bool,
    planned_actions: &mut Vec<BatchPlannedAction>,
) {
    let items: [(&str, ScheduleQuickOffset, &str, &str); 4] = [
        (
            "今天",
            ScheduleQuickOffset::Today,
            labels.today_aria,
            "批量设为今天",
        ),
        (
            "+1 天",
            ScheduleQuickOffset::PlusDays(1),
            labels.plus_day_aria,
            "批量延后 1 天",
        ),
        (
            "+1 周",
            ScheduleQuickOffset::PlusWeeks(1),
            labels.plus_week_aria,
            "批量延后 1 周",
        ),
        (
            "+1 个月",
            ScheduleQuickOffset::PlusMonths(1),
            labels.plus_month_aria,
            "批量延后 1 个月",
        ),
    ];

    ui.row()
        .w_fill()
        .h(26)
        .p(1)
        .bg(palette.inspector_field_bg)
        .rounded(6)
        .items_center()
        .children(|ui| {
            for (idx, &(text, offset, aria, tip)) in items.iter().enumerate() {
                if idx > 0 {
                    ui.container(
                        Style::default()
                            .w(1)
                            .h(12)
                            .bg(palette.inspector_seg_divider),
                    );
                }
                if batch_segment_text_button(ui, palette, text, aria, tip) {
                    planned_actions.push(BatchPlannedAction::OffsetPlanned(offset));
                }
            }

            ui.container(
                Style::default()
                    .w(1)
                    .h(12)
                    .bg(palette.inspector_seg_divider),
            );

            if batch_quick_clear_button(
                ui,
                palette,
                labels.clear_aria,
                "批量清除计划日期",
                !any_set,
            ) {
                planned_actions.push(BatchPlannedAction::SetPlanned(None));
            }
        });
}

fn emit_batch_schedule_set(
    kind: ScheduleKind,
    value: Option<FloatingLocalDateTime>,
    actions: &mut Vec<BatchInspectorAction>,
) {
    match kind {
        ScheduleKind::Defer => actions.push(BatchInspectorAction::SetDefer(value)),
        ScheduleKind::Due => actions.push(BatchInspectorAction::SetDue(value)),
        // Planned dates have their own subsection, which queues `BatchPlannedAction`s.
        ScheduleKind::Planned => {}
    }
}

fn emit_batch_schedule_offset(
    kind: ScheduleKind,
    offset: ScheduleQuickOffset,
    actions: &mut Vec<BatchInspectorAction>,
) {
    match kind {
        ScheduleKind::Defer => actions.push(BatchInspectorAction::OffsetDefer(offset)),
        ScheduleKind::Due => actions.push(BatchInspectorAction::OffsetDue(offset)),
        // Planned dates have their own subsection, which queues `BatchPlannedAction`s.
        ScheduleKind::Planned => {}
    }
}

fn batch_quick_date_offset_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    kind: ScheduleKind,
    labels: &BatchScheduleLabels<'_>,
    any_set: bool,
    actions: &mut Vec<BatchInspectorAction>,
) {
    let items: [(&str, ScheduleQuickOffset, &str, &str); 4] = [
        (
            "今天",
            ScheduleQuickOffset::Today,
            labels.today_aria,
            "批量设为今天",
        ),
        (
            "+1 天",
            ScheduleQuickOffset::PlusDays(1),
            labels.plus_day_aria,
            "批量延后 1 天",
        ),
        (
            "+1 周",
            ScheduleQuickOffset::PlusWeeks(1),
            labels.plus_week_aria,
            "批量延后 1 周",
        ),
        (
            "+1 个月",
            ScheduleQuickOffset::PlusMonths(1),
            labels.plus_month_aria,
            "批量延后 1 个月",
        ),
    ];

    ui.row()
        .w_fill()
        .h(26)
        .p(1)
        .bg(palette.inspector_field_bg)
        .rounded(6)
        .items_center()
        .children(|ui| {
            for (idx, &(text, offset, aria, tip)) in items.iter().enumerate() {
                if idx > 0 {
                    ui.container(
                        Style::default()
                            .w(1)
                            .h(12)
                            .bg(palette.inspector_seg_divider),
                    );
                }
                if batch_segment_text_button(ui, palette, text, aria, tip) {
                    emit_batch_schedule_offset(kind, offset, actions);
                }
            }

            ui.container(
                Style::default()
                    .w(1)
                    .h(12)
                    .bg(palette.inspector_seg_divider),
            );

            if batch_quick_clear_button(ui, palette, labels.clear_aria, "批量清除日期", !any_set)
            {
                emit_batch_schedule_set(kind, None, actions);
            }
        });
}

/// Card 5b: Structured Outline clipboard export & batch import (`OPT-21`).
fn render_outline_clipboard_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    actions: &mut Vec<BatchInspectorAction>,
) {
    ui.column()
        .w_fill()
        .p(10)
        .gap(6)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            batch_section_heading(ui, palette, "大纲剪贴板");
            ui.flow().w_fill().gap(6).children(|ui| {
                if ui
                    .button("复制为 Markdown 清单")
                    .outline()
                    .small()
                    .aria_label("批量复制为 Markdown 清单")
                    .clicked()
                {
                    actions.push(BatchInspectorAction::CopySelectedAsMarkdown);
                }
                if ui
                    .button("复制为 TaskPaper")
                    .outline()
                    .small()
                    .aria_label("批量复制为 TaskPaper")
                    .clicked()
                {
                    actions.push(BatchInspectorAction::CopySelectedAsTaskPaper);
                }
                if ui
                    .button("粘贴导入大纲清单…")
                    .ghost()
                    .small()
                    .aria_label("粘贴导入大纲清单")
                    .clicked()
                {
                    actions.push(BatchInspectorAction::OpenOutlineImport);
                }
            });
        });
}

/// Card 6: Bottom danger card with red `[批量删除这 N 项任务]` button and `Ctrl+Z` recovery hint.
fn render_danger_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    count: usize,
    actions: &mut Vec<BatchInspectorAction>,
) {
    let border = palette
        .overdue
        .alpha(if palette.is_dark { 0.34 } else { 0.24 });
    let btn_label = format!("批量删除这 {count} 项任务");

    ui.column()
        .w_fill()
        .p(10)
        .gap(6)
        .bg(palette.inspector_card_bg)
        .border(1, border)
        .rounded(8)
        .children(|ui| {
            let resp = focusable_button_canvas(ui, Sizing::FILL, 32, &[Key::Space, Key::Enter])
                .aria_role(Role::Button)
                .aria_label("批量删除选中任务")
                .aria_value(&btn_label)
                .rounded(6)
                .paint(|p| {
                    let (w, h) = p.size();
                    let w = if w > 1.0 { w } else { 220.0 };
                    let h = if h > 1.0 { h } else { 32.0 };
                    let hovered = p.response().hovered();
                    let pressed = p.response().pressed();
                    let bg = if pressed {
                        palette.overdue.mix(COLOR_BLACK, 0.16)
                    } else if hovered {
                        palette.overdue.mix(COLOR_WHITE, 0.08)
                    } else {
                        palette.overdue
                    };
                    p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);

                    let font = Font::ui(12.0).weight(FontWeight::SEMIBOLD);
                    let tw = p.measure(font, &btn_label);
                    let content_w = 14.0 + 6.0 + tw;
                    let start_x = ((w - content_w) / 2.0).max(8.0);
                    p.icon(
                        IconName::Trash,
                        Rect::new(start_x, (h - 14.0) / 2.0, 14.0, 14.0),
                        COLOR_WHITE,
                    );
                    p.text(
                        font,
                        (start_x + 20.0, (h - 14.0) / 2.0),
                        &btn_label,
                        COLOR_WHITE,
                    );
                });

            if resp.hovered() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            ui.tooltip(&resp, "删除所有已选任务（可随时按 Ctrl+Z 撤销恢复）");
            if canvas_activated(ui, &resp, false) {
                actions.push(BatchInspectorAction::DeleteSelected);
            }

            ui.text("删除后可随时按 Ctrl+Z 撤销恢复")
                .text_size(11)
                .text_color(palette.text_muted);
        });
}

// ---------------------------------------------------------------------------
// 5. Styled Micro-Widgets (Zero `request_repaint`, Light & Dark Palette Native)
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum BatchButtonTone {
    Neutral,
    Subtle,
    ActiveAccent,
}

fn batch_section_heading(ui: &mut Ui<'_>, palette: &Palette, title: &str) {
    ui.text(title)
        .text_size(12)
        .font_semibold()
        .text_color(palette.text_primary);
}

fn batch_card_divider(ui: &mut Ui<'_>, palette: &Palette) {
    ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));
}

fn mixed_indicator_pill(ui: &mut Ui<'_>, palette: &Palette, text: &str) {
    ui.row()
        .px(6)
        .py(1)
        .bg(palette.inspector_field_bg)
        .border(1, palette.inspector_border)
        .rounded(999)
        .children(|ui| {
            ui.text(text).text_size(10.5).text_color(palette.text_muted);
        });
}

fn mixed_flag_indicator_pill(ui: &mut Ui<'_>, palette: &Palette, text: &str) {
    ui.row()
        .px(6)
        .py(1)
        .bg(palette.flag_inherited_bg)
        .border(1, palette.flag_inherited_border)
        .rounded(999)
        .children(|ui| {
            ui.text(text)
                .text_size(10.5)
                .font_medium()
                .text_color(palette.flag_active);
        });
}

#[allow(clippy::too_many_arguments)]
fn batch_compact_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    width: f32,
    height: f32,
    tone: BatchButtonTone,
) -> bool {
    let resp = focusable_button_canvas(ui, width, height, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .rounded(6)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let (bg, fg) = resolve_batch_button_colors(palette, tone, hovered, pressed);
            p.rounded(Rect::new(0.0, 0.0, width, height), 6.0, bg);
            let font = Font::ui(11.5).weight(FontWeight::MEDIUM);
            let tw = p.measure(font, label);
            let tx = ((width - tw) / 2.0).max(4.0);
            let ty = ((height - 13.0) / 2.0).max(2.0);
            p.text(font, (tx, ty), label, fg);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

fn batch_flex_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    tone: BatchButtonTone,
) -> bool {
    let resp = focusable_button_canvas(ui, Sizing::FILL, 28, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if tone == BatchButtonTone::ActiveAccent {
            "已统一"
        } else {
            label
        })
        .rounded(6)
        .paint(|p| {
            let (w, h) = p.size();
            let w = if w > 1.0 { w } else { 72.0 };
            let h = if h > 1.0 { h } else { 28.0 };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let (bg, fg) = resolve_batch_button_colors(palette, tone, hovered, pressed);
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);
            let font = if tone == BatchButtonTone::ActiveAccent {
                Font::ui(11.5).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.5).weight(FontWeight::MEDIUM)
            };
            let tw = p.measure(font, label);
            let tx = ((w - tw) / 2.0).max(3.0);
            let ty = ((h - 13.0) / 2.0).max(2.0);
            p.text(font, (tx, ty), label, fg);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

fn resolve_batch_button_colors(
    palette: &Palette,
    tone: BatchButtonTone,
    hovered: bool,
    pressed: bool,
) -> (Color, Color) {
    match tone {
        BatchButtonTone::ActiveAccent => {
            let base = palette.toolbar_active_bg;
            let bg = if pressed {
                base.mix(palette.toolbar_active_fg, 0.22)
            } else if hovered {
                base.mix(palette.toolbar_active_fg, 0.12)
            } else {
                base
            };
            (bg, palette.toolbar_active_fg)
        }
        BatchButtonTone::Neutral => {
            let bg = if pressed {
                palette.inspector_seg_pressed_bg
            } else if hovered {
                palette.inspector_seg_hover_bg
            } else {
                palette.inspector_field_bg
            };
            (bg, palette.text_primary)
        }
        BatchButtonTone::Subtle => {
            let bg = if pressed {
                palette.inspector_seg_pressed_bg
            } else if hovered {
                palette.inspector_seg_hover_bg
            } else {
                palette.inspector_pill_bg
            };
            (bg, palette.text_secondary)
        }
    }
}

fn batch_flag_action_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    is_set_flag: bool,
    is_active: bool,
) -> bool {
    let resp = focusable_button_canvas(ui, Sizing::FILL, 28, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if is_active { "当前状态" } else { label })
        .rounded(6)
        .paint(|p| {
            let (w, h) = p.size();
            let w = if w > 1.0 { w } else { 100.0 };
            let h = if h > 1.0 { h } else { 28.0 };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            let (bg, fg, icon_solid) = if is_set_flag && is_active {
                let bg = if pressed {
                    palette.flag_active.mix(COLOR_BLACK, 0.14)
                } else if hovered {
                    palette.flag_active.mix(COLOR_WHITE, 0.10)
                } else {
                    palette.flag_active
                };
                (bg, COLOR_WHITE, true)
            } else if !is_set_flag && is_active {
                let bg = if pressed {
                    palette.inspector_seg_pressed_bg
                } else if hovered {
                    palette.inspector_seg_hover_bg
                } else {
                    palette
                        .inspector_seg_active_bg
                        .alpha(if palette.is_dark { 0.45 } else { 0.28 })
                };
                (bg, palette.text_primary, false)
            } else {
                let bg = if pressed {
                    palette.inspector_seg_pressed_bg
                } else if hovered {
                    palette.inspector_seg_hover_bg
                } else {
                    palette.inspector_field_bg
                };
                let fg = if is_set_flag && hovered {
                    palette.flag_active
                } else {
                    palette.text_primary
                };
                (bg, fg, false)
            };

            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);
            let font = Font::ui(11.5).weight(FontWeight::MEDIUM);
            let tw = p.measure(font, label);
            let content_w = 13.0 + 5.0 + tw;
            let start_x = ((w - content_w) / 2.0).max(6.0);
            let icon_rect = Rect::new(start_x, (h - 13.0) / 2.0, 13.0, 13.0);
            if icon_solid {
                paint_solid_flag(p, icon_rect, COLOR_WHITE);
            } else {
                let icon_color = if is_set_flag {
                    palette.flag_active
                } else {
                    palette.text_muted
                };
                p.icon(IconName::Flag, icon_rect, icon_color);
            }
            p.text(font, (start_x + 18.0, (h - 13.0) / 2.0), label, fg);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

/// Solid capsule pill for a tag common to ALL selected tasks, with inline `×` remove button.
fn batch_common_tag_pill(ui: &mut Ui<'_>, palette: &Palette, title: &str) -> bool {
    let mut removed = false;
    ui.row()
        .pl(7)
        .pr(3)
        .py(3)
        .gap(4)
        .items_center()
        .bg(palette.inspector_pill_bg)
        .border(1, palette.inspector_border)
        .rounded(6)
        .children(|ui| {
            ui.icon(IconName::Tag).size(11).text_color(COLOR_TAGS);
            ui.text(title)
                .text_size(12)
                .text_color(palette.text_primary);

            let close_aria = format!("批量移除标签：{title}");
            let resp = focusable_button_canvas(ui, 16, 16, &[Key::Space, Key::Enter])
                .aria_role(Role::Button)
                .aria_label(&close_aria)
                .rounded(4)
                .paint(|p| {
                    let hovered = p.response().hovered();
                    if hovered {
                        p.rounded(
                            Rect::new(0.0, 0.0, 16.0, 16.0),
                            4.0,
                            palette.overdue.alpha(0.15),
                        );
                    }
                    let color = if hovered {
                        palette.overdue
                    } else {
                        palette.text_muted
                    };
                    p.icon(IconName::Close, Rect::new(3.0, 3.0, 10.0, 10.0), color);
                });
            if resp.hovered() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            ui.tooltip(&resp, "从全部已选任务移除此标签");
            if canvas_activated(ui, &resp, false) {
                removed = true;
            }
        });
    removed
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum PartialTagPillAction {
    None,
    ApplyToAll,
    RemoveFromAll,
}

/// Soft dashed-style `"部分"` capsule pill for a tag attached to only SOME selected tasks.
/// Clicking the pill body applies it to all selected tasks; clicking `×` removes it from all.
fn batch_partial_tag_pill(
    ui: &mut Ui<'_>,
    palette: &Palette,
    title: &str,
    attached_count: usize,
    total_count: usize,
) -> PartialTagPillAction {
    let mut action = PartialTagPillAction::None;
    let tint_bg = COLOR_TAGS.alpha(if palette.is_dark { 0.12 } else { 0.07 });
    let tint_border = COLOR_TAGS.alpha(if palette.is_dark { 0.42 } else { 0.34 });
    let partial_badge = format!("部分 {attached_count}/{total_count}");
    let apply_aria = format!("批量补齐标签：{title}");
    let remove_aria = format!("批量移除部分标签：{title}");

    ui.row()
        .pl(6)
        .pr(3)
        .py(2)
        .gap(4)
        .items_center()
        .bg(tint_bg)
        .border(1, tint_border)
        .rounded(6)
        .children(|ui| {
            // Clickable body to unify (attach to all selected tasks)
            let est_w = (20.0
                + title.chars().count() as f32 * 11.5
                + partial_badge.chars().count() as f32 * 7.5)
                .clamp(78.0, 210.0);
            let body_resp = focusable_button_canvas(ui, est_w, 20, &[Key::Space, Key::Enter])
                .aria_role(Role::Button)
                .aria_label(&apply_aria)
                .aria_value(&partial_badge)
                .rounded(4)
                .paint(|p| {
                    let (w, h) = p.size();
                    let w = if w > 1.0 { w } else { est_w };
                    let h = if h > 1.0 { h } else { 20.0 };
                    if p.response().hovered() {
                        p.rounded(
                            Rect::new(0.0, 0.0, w, h),
                            4.0,
                            COLOR_TAGS.alpha(if palette.is_dark { 0.18 } else { 0.12 }),
                        );
                    }
                    // Paint subtle dashed underline hint signifying partial coverage
                    let dash_y = h - 1.5;
                    let mut x = 2.0;
                    while x + 4.0 <= w - 2.0 {
                        p.line((x, dash_y), (x + 3.5, dash_y), 1.0, tint_border);
                        x += 6.5;
                    }

                    p.icon(
                        IconName::Tag,
                        Rect::new(1.0, (h - 11.0) / 2.0, 11.0, 11.0),
                        COLOR_TAGS.alpha(0.75),
                    );
                    let title_font = Font::ui(11.5);
                    p.text(title_font, (16.0, 3.0), title, palette.text_secondary);

                    let title_w = p.measure(title_font, title);
                    let badge_font = Font::ui(10.0);
                    let bx = (16.0 + title_w + 5.0).min(w - 42.0).max(20.0);
                    p.text(badge_font, (bx, 4.0), &partial_badge, palette.text_muted);
                });
            if body_resp.hovered() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            ui.tooltip(
                &body_resp,
                format!(
                    "仅 {attached_count}/{total_count} 项包含此标签 · 点击一键补齐到全部已选任务"
                ),
            );
            if canvas_activated(ui, &body_resp, false) {
                action = PartialTagPillAction::ApplyToAll;
            }

            let close_resp = focusable_button_canvas(ui, 16, 16, &[Key::Space, Key::Enter])
                .aria_role(Role::Button)
                .aria_label(&remove_aria)
                .rounded(4)
                .paint(|p| {
                    let hovered = p.response().hovered();
                    if hovered {
                        p.rounded(
                            Rect::new(0.0, 0.0, 16.0, 16.0),
                            4.0,
                            palette.overdue.alpha(0.15),
                        );
                    }
                    let color = if hovered {
                        palette.overdue
                    } else {
                        palette.text_muted
                    };
                    p.icon(IconName::Close, Rect::new(3.0, 3.0, 10.0, 10.0), color);
                });
            if close_resp.hovered() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            ui.tooltip(&close_resp, "从全部已选任务移除此标签");
            if canvas_activated(ui, &close_resp, false) {
                action = PartialTagPillAction::RemoveFromAll;
            }
        });

    action
}

#[allow(clippy::too_many_arguments)]
fn popover_option_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    key: impl std::hash::Hash,
    label: &str,
    aria_label: &str,
    icon: IconName,
    icon_color: Color,
    selected: bool,
    trailing_badge: Option<&str>,
) -> bool {
    let resp = ui.key(key, |ui| {
        focusable_button_canvas(ui, Sizing::FILL, 26, &[Key::Space, Key::Enter])
            .aria_role(Role::Button)
            .aria_label(aria_label)
            .aria_value(if selected { "已选中" } else { label })
            .rounded(5)
            .paint(|p| {
                let (w, h) = p.size();
                let w = if w > 1.0 { w } else { 220.0 };
                let h = if h > 1.0 { h } else { 26.0 };
                let hovered = p.response().hovered();
                let pressed = p.response().pressed();
                if selected {
                    let bg = if pressed {
                        palette.outline_selected_bg.mix(COLOR_PROJECTS, 0.16)
                    } else if hovered {
                        palette.outline_selected_bg.mix(COLOR_PROJECTS, 0.08)
                    } else {
                        palette.outline_selected_bg
                    };
                    p.rounded(Rect::new(0.0, 0.0, w, h), 5.0, bg);
                } else if pressed {
                    p.rounded(Rect::new(0.0, 0.0, w, h), 5.0, palette.toolbar_pressed);
                } else if hovered {
                    p.rounded(Rect::new(0.0, 0.0, w, h), 5.0, palette.outline_hover);
                }

                p.icon(
                    icon,
                    Rect::new(8.0, (h - 12.0) / 2.0, 12.0, 12.0),
                    icon_color,
                );

                let font = if selected {
                    Font::ui(12.0).weight(FontWeight::SEMIBOLD)
                } else {
                    Font::ui(12.0)
                };
                let max_chars = (((w - 86.0).max(48.0)) / 12.0).floor() as usize;
                let truncated = truncate_label(label, max_chars.max(4));
                p.text(
                    font,
                    (26.0, (h - 14.0) / 2.0),
                    &truncated,
                    palette.text_primary,
                );

                if let Some(badge) = trailing_badge {
                    let bfont = Font::ui(10.0);
                    let bw = p.measure(bfont, badge);
                    p.text(
                        bfont,
                        ((w - bw - 8.0).max(120.0), (h - 12.0) / 2.0),
                        badge,
                        palette.text_muted,
                    );
                }
            })
    });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

fn batch_segment_text_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    text: &str,
    aria_label: &str,
    tooltip: &str,
) -> bool {
    let resp = focusable_button_canvas(ui, Sizing::FILL, 24, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(text)
        .rounded(5)
        .paint(|p| {
            let (w, h) = p.size();
            let w = if w > 1.0 { w } else { 46.0 };
            let h = if h > 1.0 { h } else { 24.0 };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            if pressed {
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
            let font = Font::ui(11.0).weight(FontWeight::MEDIUM);
            let tw = p.measure(font, text);
            let tx = ((w - tw) / 2.0).max(2.0);
            let ty = ((h - 13.0) / 2.0).max(2.0);
            p.text(font, (tx, ty), text, palette.text_primary);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

fn batch_quick_clear_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    aria_label: &str,
    tooltip: &str,
    disabled: bool,
) -> bool {
    const W: f32 = 30.0;
    const H: f32 = 24.0;
    let resp = focusable_button_canvas(ui, W, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if disabled { "禁用" } else { "清除" })
        .rounded(5)
        .paint(|p| {
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            if pressed {
                p.rounded(Rect::new(0.0, 0.0, W, H), 5.0, palette.overdue.alpha(0.22));
            } else if hovered {
                p.rounded(Rect::new(0.0, 0.0, W, H), 5.0, palette.overdue.alpha(0.12));
            }
            let color = if disabled {
                palette.toolbar_icon_muted
            } else if hovered || pressed {
                palette.overdue
            } else {
                palette.text_secondary
            };
            let bx = (W - 13.0) / 2.0;
            let by = (H - 13.0) / 2.0;
            p.rounded(Rect::new(bx, by, 13.0, 13.0), 2.5, color.alpha(0.32));
            let inner_bg = if pressed {
                palette.inspector_field_bg.mix(palette.overdue, 0.16)
            } else if hovered {
                palette.inspector_field_bg.mix(palette.overdue, 0.08)
            } else {
                palette.inspector_field_bg
            };
            p.rounded(Rect::new(bx + 1.1, by + 1.1, 10.8, 10.8), 1.8, inner_bg);
            p.icon(
                IconName::Close,
                Rect::new(bx + 2.5, by + 2.5, 8.0, 8.0),
                color,
            );
        });
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &resp,
        if disabled {
            "当前均未设置"
        } else {
            tooltip
        },
    );
    canvas_activated(ui, &resp, disabled)
}

fn truncate_label(text: &str, max_chars: usize) -> String {
    if text.chars().count() <= max_chars {
        return text.to_string();
    }
    let keep = max_chars.saturating_sub(1);
    let mut out: String = text.chars().take(keep).collect();
    out.push('…');
    out
}

// ---------------------------------------------------------------------------
// 6. Unit & Headless CPUI Offscreen Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Input, Key, Locale, Offscreen, Shortcut, Theme, Ui};
    use fovea_core::{
        EffectiveTaskAttributes, FloatingLocalDateTime, OrderMode, Project, ProjectStatus,
        ProjectSummary, ProjectType, ScheduleKind, ScheduleQuickOffset, Tag, TagStatus, TagSummary,
        Task, TaskAvailability, TaskItemView, TaskLifecycleStatus, UtcTimestamp,
        normalize_defer_at, normalize_due_at,
    };
    use uuid::Uuid;

    use super::*;
    use crate::theme::{Palette, fovea_dark_theme, fovea_light_theme};

    // -----------------------------------------------------------------------
    // Test Fixtures
    // -----------------------------------------------------------------------

    fn sample_ts() -> UtcTimestamp {
        UtcTimestamp::parse("2026-12-01T00:00:00.000Z").unwrap()
    }

    fn make_project(title: &str, status: ProjectStatus) -> ProjectSummary {
        let ts = sample_ts();
        ProjectSummary {
            project: Project {
                id: Uuid::new_v4(),
                title: title.to_string(),
                note: None,
                folder_id: None,
                sort_key: "a0".to_string(),
                project_type: ProjectType::Parallel,
                status,
                auto_complete: false,
                flagged: false,
                defer_at: None,
                planned_at: None,
                due_at: None,
                review_interval_days: Some(7),
                last_reviewed_at: None,
                next_review_at: None,
                created_at: ts.clone(),
                modified_at: ts,
                completed_at: None,
                dropped_at: None,
                deleted_at: None,
            },
            remaining_task_count: 2,
            due_soon_days: 2,
        }
    }

    fn make_tag(title: &str, status: TagStatus) -> TagSummary {
        let ts = sample_ts();
        TagSummary {
            tag: Tag {
                id: Uuid::new_v4(),
                title: title.to_string(),
                parent_tag_id: None,
                sort_key: "a0".to_string(),
                status,
                children_mutually_exclusive: false,
                created_at: ts.clone(),
                modified_at: ts,
                deleted_at: None,
            },
            active_task_count: 1,
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn make_task_item(
        title: &str,
        status: TaskLifecycleStatus,
        flagged: bool,
        project: Option<&ProjectSummary>,
        tags: Vec<Tag>,
        defer_at: Option<&str>,
        due_at: Option<&str>,
    ) -> TaskItemView {
        let ts = sample_ts();
        let defer = defer_at.map(|s| normalize_defer_at(s).unwrap());
        let due = due_at.map(|s| normalize_due_at(s).unwrap());
        let (completed_at, dropped_at) = match status {
            TaskLifecycleStatus::Active => (None, None),
            TaskLifecycleStatus::Completed => (Some(ts.clone()), None),
            TaskLifecycleStatus::Dropped => (None, Some(ts.clone())),
        };
        let task = Task {
            id: Uuid::new_v4(),
            title: title.to_string(),
            note: None,
            project_id: project.map(|p| p.project.id),
            parent_task_id: None,
            sort_key: "a0".to_string(),
            order_mode: OrderMode::Parallel,
            flagged,
            defer_at: defer.clone(),
            planned_at: None,
            due_at: due.clone(),
            estimated_minutes: None,
            repeat_rule: None,
            notification_offsets_json: None,
            created_at: ts.clone(),
            modified_at: ts,
            completed_at,
            dropped_at,
            deleted_at: None,
        };
        TaskItemView {
            task,
            project_title: project.map(|p| p.project.title.clone()),
            project_type: project.map(|p| p.project.project_type),
            project_status: project.map(|p| p.project.status),
            has_closed_ancestor: false,
            tags,
            effective: EffectiveTaskAttributes {
                effective_defer_at: defer,
                effective_due_at: due,
                effective_flagged: flagged,
                ..Default::default()
            },
            due_soon_days: 2,
            availability: TaskAvailability::Available,
            block_reason: None,
            is_next_action: true,
            subtask_count: 0,
            completed_subtask_count: 0,
            depth: 0,
        }
    }

    struct BatchInspectorHarness {
        tasks: Vec<TaskItemView>,
        projects: Vec<ProjectSummary>,
        tags: Vec<TagSummary>,
        now_local: NaiveDateTime,
        default_times: DefaultTimes,
        state: BatchInspectorState,
        actions: Vec<BatchInspectorAction>,
        width: f32,
        height: f32,
    }

    impl BatchInspectorHarness {
        fn new(
            tasks: Vec<TaskItemView>,
            projects: Vec<ProjectSummary>,
            tags: Vec<TagSummary>,
            now_local: NaiveDateTime,
            width: f32,
            height: f32,
        ) -> Self {
            Self {
                tasks,
                projects,
                tags,
                now_local,
                default_times: DefaultTimes::FACTORY,
                state: BatchInspectorState::new(),
                actions: Vec::new(),
                width,
                height,
            }
        }
    }

    impl App for BatchInspectorHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let palette = Palette::from_theme(&ui.theme());
            let refs: Vec<&TaskItemView> = self.tasks.iter().collect();
            let ctx = BatchInspectorContext {
                selected_tasks: &refs,
                all_projects: &self.projects,
                all_tags: &self.tags,
                now_local: self.now_local,
                default_times: self.default_times,
            };
            ui.column().w(self.width).h(self.height).children(|ui| {
                let emitted = render_batch_inspector(ui, &palette, &mut self.state, &ctx);
                self.actions.extend(emitted);
            });
        }
    }

    fn new_headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
        ctx.set_locale(Locale::zh_cn());
        ctx
    }

    fn settle_frames(ctx: &mut Context, target: &mut Offscreen, app: &mut BatchInspectorHarness) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        for _ in 0..4 {
            let out = ctx.frame(target, app);
            assert!(out.drawn);
            if !out.repaint {
                break;
            }
        }
    }

    fn find_node_bounds(ctx: &Context, role: Role, label: &str) -> Option<AccessRect> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == role && node.label() == Some(label))
            .and_then(|(_, node)| node.bounds())
    }

    fn has_label_containing(ctx: &Context, needle: &str) -> bool {
        let tree = ctx.accessibility();
        tree.nodes.iter().any(|(_, node)| {
            node.role() == Role::Label && node.value().is_some_and(|v| v.contains(needle))
        })
    }

    fn click_node(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut BatchInspectorHarness,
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
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        assert!(ctx.frame(target, app).drawn);
    }

    // -----------------------------------------------------------------------
    // Part A: MultiSelectState State Machine Unit Tests
    // -----------------------------------------------------------------------

    #[test]
    fn plain_click_selects_single_item_and_updates_anchor_and_primary() {
        let ids: Vec<Uuid> = (0..4).map(|_| Uuid::new_v4()).collect();
        let mut ms = MultiSelectState::new();
        assert!(ms.is_empty());
        assert!(!ms.is_multi_select());
        assert_eq!(ms.primary_id(), None);
        assert_eq!(ms.anchor_id(), None);

        ms.handle_click(ids[1], &ids, ClickModifiers::plain());
        assert_eq!(ms.len(), 1);
        assert!(!ms.is_multi_select());
        assert_eq!(ms.primary_id(), Some(ids[1]));
        assert_eq!(ms.anchor_id(), Some(ids[1]));
        assert!(ms.is_selected(ids[1]));
        assert!(ms.is_primary(ids[1]));

        // Plain click on another row replaces selection cleanly.
        ms.handle_click(ids[3], &ids, ClickModifiers::plain());
        assert_eq!(ms.selected_ids(), &[ids[3]]);
        assert_eq!(ms.primary_id(), Some(ids[3]));
        assert_eq!(ms.anchor_id(), Some(ids[3]));
        assert!(!ms.is_selected(ids[1]));
    }

    #[test]
    fn ctrl_click_toggles_discrete_items_and_updates_primary_when_deselected() {
        let ids: Vec<Uuid> = (0..5).map(|_| Uuid::new_v4()).collect();
        let mut ms = MultiSelectState::single(ids[0]);

        // Ctrl+Click adds ids[2] and ids[4]
        ms.handle_click(ids[2], &ids, ClickModifiers::ctrl());
        assert!(ms.is_multi_select());
        assert_eq!(ms.len(), 2);
        assert_eq!(ms.primary_id(), Some(ids[2]));
        assert_eq!(ms.anchor_id(), Some(ids[2]));

        ms.handle_click(ids[4], &ids, ClickModifiers::ctrl());
        assert_eq!(ms.selected_ids(), &[ids[0], ids[2], ids[4]]);
        assert_eq!(ms.primary_id(), Some(ids[4]));

        // Ctrl+Click on current primary (ids[4]) removes it and shifts primary to nearest visible (ids[2])
        ms.handle_click(ids[4], &ids, ClickModifiers::ctrl());
        assert_eq!(ms.selected_ids(), &[ids[0], ids[2]]);
        assert_eq!(ms.primary_id(), Some(ids[2]));
        assert_eq!(ms.anchor_id(), Some(ids[2]));

        // Deselecting remaining items cleanly empties primary and anchor.
        ms.toggle_select_in(ids[2], &ids);
        assert_eq!(ms.selected_ids(), &[ids[0]]);
        assert!(!ms.is_multi_select());
        assert_eq!(ms.primary_id(), Some(ids[0]));

        ms.toggle_select_in(ids[0], &ids);
        assert!(ms.is_empty());
        assert_eq!(ms.primary_id(), None);
        assert_eq!(ms.anchor_id(), None);
    }

    #[test]
    fn shift_click_selects_forward_and_backward_contiguous_ranges_preserving_anchor() {
        let ids: Vec<Uuid> = (0..6).map(|_| Uuid::new_v4()).collect();
        let mut ms = MultiSelectState::new();

        // Start at index 2
        ms.handle_click(ids[2], &ids, ClickModifiers::plain());
        assert_eq!(ms.anchor_id(), Some(ids[2]));

        // Forward Shift+Click to index 5 -> selects [2, 3, 4, 5], keeps anchor=2, primary=5
        ms.handle_click(ids[5], &ids, ClickModifiers::shift());
        assert_eq!(ms.selected_ids(), &ids[2..=5]);
        assert_eq!(ms.anchor_id(), Some(ids[2]));
        assert_eq!(ms.primary_id(), Some(ids[5]));

        // Backward Shift+Click to index 0 -> pivots around anchor=2 -> selects [0, 1, 2], primary=0
        ms.handle_click(ids[0], &ids, ClickModifiers::shift());
        assert_eq!(ms.selected_ids(), &ids[0..=2]);
        assert_eq!(ms.anchor_id(), Some(ids[2]));
        assert_eq!(ms.primary_id(), Some(ids[0]));

        // Shift+Click when no prior selection falls back to single select.
        let mut empty = MultiSelectState::new();
        empty.handle_click(ids[3], &ids, ClickModifiers::shift());
        assert_eq!(empty.selected_ids(), &[ids[3]]);
        assert_eq!(empty.anchor_id(), Some(ids[3]));
        assert_eq!(empty.primary_id(), Some(ids[3]));
    }

    #[test]
    fn ctrl_shift_click_adds_contiguous_range_to_existing_selection() {
        let ids: Vec<Uuid> = (0..6).map(|_| Uuid::new_v4()).collect();
        let mut ms = MultiSelectState::single(ids[0]);

        // Ctrl+Click ids[3] (anchor becomes 3, selection is {0, 3})
        ms.handle_click(ids[3], &ids, ClickModifiers::ctrl());
        // Ctrl+Shift+Click ids[5] adds [3, 4, 5] while keeping ids[0]!
        ms.handle_click(ids[5], &ids, ClickModifiers::ctrl_shift());
        assert_eq!(
            ms.selected_in_visible_order(&ids),
            vec![ids[0], ids[3], ids[4], ids[5]]
        );
        assert_eq!(ms.anchor_id(), Some(ids[3]));
        assert_eq!(ms.primary_id(), Some(ids[5]));
    }

    #[test]
    fn shift_arrow_up_and_down_extends_and_contracts_range_smoothly() {
        let ids: Vec<Uuid> = (0..5).map(|_| Uuid::new_v4()).collect();
        let mut ms = MultiSelectState::single(ids[2]);

        // Shift+Down twice: [2, 3] -> [2, 3, 4]
        assert_eq!(ms.extend_down(&ids), Some(ids[3]));
        assert_eq!(ms.selected_ids(), &[ids[2], ids[3]]);
        assert_eq!(ms.extend_down(&ids), Some(ids[4]));
        assert_eq!(ms.selected_ids(), &[ids[2], ids[3], ids[4]]);
        // At bottom boundary, stays clamped on ids[4]
        assert_eq!(ms.extend_down(&ids), Some(ids[4]));
        assert_eq!(ms.selected_ids(), &[ids[2], ids[3], ids[4]]);

        // Shift+Up contracts back to [2, 3], then [2], then expands upward to [1, 2] -> [0, 1, 2]
        assert_eq!(ms.extend_up(&ids), Some(ids[3]));
        assert_eq!(ms.selected_ids(), &[ids[2], ids[3]]);
        assert_eq!(ms.extend_up(&ids), Some(ids[2]));
        assert_eq!(ms.selected_ids(), &[ids[2]]);
        assert_eq!(ms.extend_up(&ids), Some(ids[1]));
        assert_eq!(ms.selected_ids(), &[ids[1], ids[2]]);
        assert_eq!(ms.extend_up(&ids), Some(ids[0]));
        assert_eq!(ms.selected_ids(), &[ids[0], ids[1], ids[2]]);
        assert_eq!(ms.anchor_id(), Some(ids[2]));
        assert_eq!(ms.primary_id(), Some(ids[0]));

        // Empty list returns None safely
        assert_eq!(ms.extend_down(&[]), None);
    }

    #[test]
    fn ctrl_a_selects_all_visible_and_escape_collapses_back_to_single_primary() {
        let ids: Vec<Uuid> = (0..4).map(|_| Uuid::new_v4()).collect();
        let mut ms = MultiSelectState::single(ids[2]);

        // Escape on single selection is a no-op returning false.
        assert!(!ms.collapse_to_primary());
        assert_eq!(ms.selected_ids(), &[ids[2]]);

        // Ctrl+A selects all 4 visible tasks while preserving primary_id = ids[2].
        assert_eq!(ms.select_all(&ids), 4);
        assert!(ms.is_multi_select());
        assert_eq!(ms.selected_ids(), &ids[..]);
        assert_eq!(ms.primary_id(), Some(ids[2]));

        // Escape collapses back to primary_id (ids[2]) and returns true.
        assert!(ms.collapse_to_primary());
        assert!(!ms.is_multi_select());
        assert_eq!(ms.selected_ids(), &[ids[2]]);
        assert_eq!(ms.primary_id(), Some(ids[2]));
        assert_eq!(ms.anchor_id(), Some(ids[2]));

        // Ctrl+A on empty list clears cleanly.
        assert_eq!(ms.select_all(&[]), 0);
        assert!(ms.is_empty());
    }

    #[test]
    fn prune_to_visible_and_sync_from_primary_keep_invariants_intact() {
        let ids: Vec<Uuid> = (0..4).map(|_| Uuid::new_v4()).collect();
        let mut ms = MultiSelectState::new();
        ms.select_all(&ids);
        ms.handle_click(ids[3], &ids, ClickModifiers::shift());
        assert_eq!(ms.primary_id(), Some(ids[3]));

        // Prune away ids[0] and ids[3] (leaving ids[1], ids[2]): primary updates cleanly.
        assert!(ms.prune_to_visible(&[ids[1], ids[2]]));
        assert_eq!(ms.selected_ids(), &[ids[1], ids[2]]);
        assert_eq!(ms.primary_id(), Some(ids[1]));
        assert_eq!(ms.anchor_id(), Some(ids[1]));
        // Second prune with identical visible slice reports no change.
        assert!(!ms.prune_to_visible(&[ids[1], ids[2]]));

        // sync_from_primary preserves multi-select when primary matches, resets otherwise.
        ms.sync_from_primary(Some(ids[1]));
        assert_eq!(ms.len(), 2);
        ms.sync_from_primary(Some(ids[0]));
        assert_eq!(ms.selected_ids(), &[ids[0]]);
        ms.sync_from_primary(None);
        assert!(ms.is_empty());
    }

    #[test]
    fn detect_multi_select_key_action_respects_text_editor_and_modal_guards() {
        let mut input = Input::default();
        input.shortcuts.push(Shortcut::command('a'));
        assert_eq!(
            detect_multi_select_key_action(&input, false, false, false),
            Some(MultiSelectKeyAction::SelectAll)
        );
        // Active text editor MUST suppress global SelectAll.
        assert_eq!(
            detect_multi_select_key_action(&input, false, true, false),
            None
        );
        // Blocking modal MUST suppress global SelectAll.
        assert_eq!(
            detect_multi_select_key_action(&input, false, false, true),
            None
        );

        let mut shift_down = Input::default();
        shift_down.shift = true;
        shift_down.keys.push(Key::Down);
        assert_eq!(
            detect_multi_select_key_action(&shift_down, false, false, false),
            Some(MultiSelectKeyAction::ExtendDown)
        );

        let mut shift_up_shortcut = Input::default();
        shift_up_shortcut
            .shortcuts
            .push(Shortcut::new(Key::Up).shift());
        assert_eq!(
            detect_multi_select_key_action(&shift_up_shortcut, false, false, false),
            Some(MultiSelectKeyAction::ExtendUp)
        );

        let mut esc = Input::default();
        esc.keys.push(Key::Escape);
        assert_eq!(
            detect_multi_select_key_action(&esc, false, false, false),
            None
        );
        assert_eq!(
            detect_multi_select_key_action(&esc, true, false, false),
            Some(MultiSelectKeyAction::CollapseToSingle)
        );
    }

    // -----------------------------------------------------------------------
    // Part B: BatchSelectionSummary Pure Aggregation Tests
    // -----------------------------------------------------------------------

    #[test]
    fn batch_summary_detects_uniform_attributes_across_tasks() {
        let proj = make_project("核心迭代", ProjectStatus::Active);
        let tag_urgent = make_tag("紧急", TagStatus::Active);
        let tag_dev = make_tag("研发", TagStatus::Active);

        let t1 = make_task_item(
            "接口联调",
            TaskLifecycleStatus::Active,
            true,
            Some(&proj),
            vec![tag_urgent.tag.clone(), tag_dev.tag.clone()],
            Some("2026-12-09 09:00"),
            Some("2026-12-12 18:00"),
        );
        let t2 = make_task_item(
            "补充测试",
            TaskLifecycleStatus::Active,
            true,
            Some(&proj),
            vec![tag_dev.tag.clone(), tag_urgent.tag.clone()],
            Some("2026-12-09 09:00"),
            Some("2026-12-12 18:00"),
        );

        let summary = summarize_batch_selection(
            &[&t1, &t2],
            std::slice::from_ref(&proj),
            &[tag_urgent.clone(), tag_dev.clone()],
        );
        assert_eq!(summary.count, 2);
        assert_eq!(
            summary.status,
            BatchFieldValue::Uniform(TaskLifecycleStatus::Active)
        );
        assert_eq!(summary.own_flagged, BatchFieldValue::Uniform(true));
        assert_eq!(summary.flagged_count, 2);
        assert_eq!(
            summary.project_id,
            BatchFieldValue::Uniform(Some(proj.project.id))
        );
        assert_eq!(summary.project_display_label, "核心迭代");
        assert_eq!(summary.common_tags.len(), 2);
        assert!(summary.partial_tags.is_empty());
        assert_eq!(
            summary.defer_at,
            BatchFieldValue::Uniform(Some(normalize_defer_at("2026-12-09 09:00").unwrap()))
        );
        assert_eq!(
            summary.due_at,
            BatchFieldValue::Uniform(Some(normalize_due_at("2026-12-12 18:00").unwrap()))
        );
        assert!(summary.any_defer_set);
        assert!(summary.any_due_set);
    }

    #[test]
    fn batch_summary_detects_mixed_project_flag_tags_and_schedules() {
        let proj_a = make_project("工作项目", ProjectStatus::Active);
        let proj_b = make_project("个人项目", ProjectStatus::Active);
        let tag_common = make_tag("共有标签", TagStatus::Active);
        let tag_partial = make_tag("部分标签", TagStatus::Active);

        let t1 = make_task_item(
            "任务一",
            TaskLifecycleStatus::Active,
            true,
            Some(&proj_a),
            vec![tag_common.tag.clone(), tag_partial.tag.clone()],
            Some("2026-12-09 09:00"),
            Some("2026-12-10 23:59"),
        );
        let t2 = make_task_item(
            "任务二",
            TaskLifecycleStatus::Completed,
            false,
            Some(&proj_b),
            vec![tag_common.tag.clone()],
            None,
            Some("2026-12-15 23:59"),
        );
        let t3 = make_task_item(
            "任务三",
            TaskLifecycleStatus::Active,
            true,
            None,
            vec![tag_common.tag.clone(), tag_partial.tag.clone()],
            None,
            None,
        );

        let summary = summarize_batch_selection(
            &[&t1, &t2, &t3],
            &[proj_a, proj_b],
            &[tag_common.clone(), tag_partial.clone()],
        );
        assert_eq!(summary.count, 3);
        assert_eq!(summary.status, BatchFieldValue::Mixed);
        assert_eq!(summary.active_count, 2);
        assert_eq!(summary.completed_count, 1);
        assert_eq!(summary.own_flagged, BatchFieldValue::Mixed);
        assert_eq!(summary.flagged_count, 2);
        assert_eq!(summary.project_id, BatchFieldValue::Mixed);
        assert_eq!(summary.project_display_label, "多项不同");
        assert_eq!(summary.common_tags.len(), 1);
        assert_eq!(summary.common_tags[0].tag_id, tag_common.tag.id);
        assert_eq!(summary.partial_tags.len(), 1);
        assert_eq!(summary.partial_tags[0].tag_id, tag_partial.tag.id);
        assert_eq!(summary.partial_tags[0].attached_count, 2);
        assert_eq!(summary.partial_tags[0].total_count, 3);
        assert_eq!(summary.defer_at, BatchFieldValue::Mixed);
        assert_eq!(summary.due_at, BatchFieldValue::Mixed);
        assert!(summary.any_defer_set);
        assert!(summary.any_due_set);

        // Quick offset helper respects individual task dates
        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let shifted = resolve_batch_quick_offset(
            t1.task.due_at.as_ref(),
            today,
            ScheduleQuickOffset::PlusWeeks(1),
            ScheduleKind::Due,
            DefaultTimes::FACTORY,
        )
        .unwrap();
        assert_eq!(shifted.as_str(), "2026-12-17T23:59");

        // A task with no date yet takes the configured default time of the shifted kind.
        let custom = DefaultTimes {
            defer: fovea_core::TimeOfDay::new(8, 0).unwrap(),
            planned: fovea_core::TimeOfDay::new(9, 30).unwrap(),
            due: fovea_core::TimeOfDay::new(18, 45).unwrap(),
        };
        for (kind, expected) in [
            (ScheduleKind::Defer, "2026-12-09T08:00"),
            (ScheduleKind::Planned, "2026-12-09T09:30"),
            (ScheduleKind::Due, "2026-12-09T18:45"),
        ] {
            assert_eq!(
                resolve_batch_quick_offset(
                    None,
                    today,
                    ScheduleQuickOffset::PlusDays(1),
                    kind,
                    custom
                )
                .unwrap()
                .as_str(),
                expected
            );
        }
        assert_eq!(
            resolve_batch_quick_offset(
                None,
                today,
                ScheduleQuickOffset::Today,
                ScheduleKind::Due,
                DefaultTimes::FACTORY,
            )
            .unwrap()
            .as_str(),
            "2026-12-08T17:00"
        );
    }

    // -----------------------------------------------------------------------
    // Part C: Headless CPUI Offscreen Batch Inspector Tests
    // -----------------------------------------------------------------------

    #[test]
    fn batch_inspector_offscreen_emits_clear_status_flag_and_delete_actions() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let proj = make_project("产品路线图", ProjectStatus::Active);
        let t1 = make_task_item(
            "调研方案",
            TaskLifecycleStatus::Active,
            true,
            Some(&proj),
            Vec::new(),
            None,
            None,
        );
        let t2 = make_task_item(
            "撰写评审稿",
            TaskLifecycleStatus::Completed,
            false,
            None,
            Vec::new(),
            None,
            None,
        );

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(340.0, 960.0, 1.0).expect("offscreen init");
        let mut app =
            BatchInspectorHarness::new(vec![t1, t2], vec![proj], Vec::new(), now, 340.0, 960.0);
        settle_frames(&mut ctx, &mut target, &mut app);

        assert!(has_label_containing(&ctx, "已选中 2 项任务"));
        assert!(has_label_containing(&ctx, "多项不同（1/2 已标旗）"));

        // Click [取消多选], [全部完成], [全部放弃], [重新激活], [全部标旗], [取消旗标], [批量删除]
        for (aria, expected) in [
            ("取消多选", BatchInspectorAction::ClearMultiSelect),
            (
                "批量设为已完成",
                BatchInspectorAction::SetStatus(TaskLifecycleStatus::Completed),
            ),
            (
                "批量设为已放弃",
                BatchInspectorAction::SetStatus(TaskLifecycleStatus::Dropped),
            ),
            (
                "批量重新激活",
                BatchInspectorAction::SetStatus(TaskLifecycleStatus::Active),
            ),
            ("批量全部标旗", BatchInspectorAction::SetFlagged(true)),
            ("批量取消旗标", BatchInspectorAction::SetFlagged(false)),
            ("批量删除选中任务", BatchInspectorAction::DeleteSelected),
        ] {
            app.actions.clear();
            click_node(&mut ctx, &mut target, &mut app, Role::Button, aria);
            assert_eq!(
                app.actions,
                vec![expected],
                "clicking '{aria}' should emit exact batch action"
            );
        }
    }

    #[test]
    fn batch_inspector_offscreen_project_popover_assigns_project_and_inbox() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let proj_alpha = make_project("阿尔法发布", ProjectStatus::Active);
        let proj_beta = make_project("贝塔重构", ProjectStatus::Active);
        let t1 = make_task_item(
            "任务甲",
            TaskLifecycleStatus::Active,
            false,
            Some(&proj_alpha),
            Vec::new(),
            None,
            None,
        );
        let t2 = make_task_item(
            "任务乙",
            TaskLifecycleStatus::Active,
            false,
            None,
            Vec::new(),
            None,
            None,
        );

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(340.0, 960.0, 1.0).expect("offscreen init");
        let mut app = BatchInspectorHarness::new(
            vec![t1, t2],
            vec![proj_alpha.clone(), proj_beta.clone()],
            Vec::new(),
            now,
            340.0,
            960.0,
        );
        settle_frames(&mut ctx, &mut target, &mut app);

        // Open project popover, filter for "贝塔", click it -> AssignProject(Some(proj_beta.id))
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量选择所属项目",
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::TextInput,
            "批量筛选所属项目",
        );
        ctx.input.text.push_str("贝塔");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(find_node_bounds(&ctx, Role::Button, "批量项目选项：阿尔法发布").is_none());

        app.actions.clear();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量项目选项：贝塔重构",
        );
        assert_eq!(
            app.actions,
            vec![BatchInspectorAction::AssignProject(Some(
                proj_beta.project.id
            ))]
        );

        // Re-open project popover and click "移回收件箱" -> AssignProject(None)
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量选择所属项目",
        );
        app.actions.clear();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量项目选项：移回收件箱",
        );
        assert_eq!(app.actions, vec![BatchInspectorAction::AssignProject(None)]);
    }

    #[test]
    fn batch_inspector_offscreen_tags_common_partial_and_popover_create() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let tag_common = make_tag("办公", TagStatus::Active);
        let tag_partial = make_tag("高优", TagStatus::Active);
        let tag_extra = make_tag("等待", TagStatus::Active);

        let t1 = make_task_item(
            "任务一",
            TaskLifecycleStatus::Active,
            false,
            None,
            vec![tag_common.tag.clone(), tag_partial.tag.clone()],
            None,
            None,
        );
        let t2 = make_task_item(
            "任务二",
            TaskLifecycleStatus::Active,
            false,
            None,
            vec![tag_common.tag.clone()],
            None,
            None,
        );

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(340.0, 960.0, 1.0).expect("offscreen init");
        let mut app = BatchInspectorHarness::new(
            vec![t1, t2],
            Vec::new(),
            vec![tag_common.clone(), tag_partial.clone(), tag_extra.clone()],
            now,
            340.0,
            960.0,
        );
        settle_frames(&mut ctx, &mut target, &mut app);

        // 1. Click `×` on common tag -> RemoveTag
        app.actions.clear();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量移除标签：办公",
        );
        assert_eq!(
            app.actions,
            vec![BatchInspectorAction::RemoveTag {
                tag_id: tag_common.tag.id
            }]
        );

        // 2. Click body of partial tag -> AddTag (unifies across all selected tasks)
        app.actions.clear();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量补齐标签：高优",
        );
        assert_eq!(
            app.actions,
            vec![BatchInspectorAction::AddTag {
                tag_id: tag_partial.tag.id
            }]
        );

        // 3. Click `×` on partial tag -> RemoveTag
        app.actions.clear();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量移除部分标签：高优",
        );
        assert_eq!(
            app.actions,
            vec![BatchInspectorAction::RemoveTag {
                tag_id: tag_partial.tag.id
            }]
        );

        // 4. Open [+ 添加标签] popover, pick existing tag "等待", then type novel tag & create
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量添加标签",
        );
        app.actions.clear();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量标签选项：等待",
        );
        assert_eq!(
            app.actions,
            vec![BatchInspectorAction::AddTag {
                tag_id: tag_extra.tag.id
            }]
        );

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::TextInput,
            "批量搜索或新建标签",
        );
        ctx.input.text.push_str("新标签X");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        app.actions.clear();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量新建并添加标签",
        );
        assert_eq!(
            app.actions,
            vec![BatchInspectorAction::CreateAndAddTag {
                title: "新标签X".to_string()
            }]
        );
    }

    #[test]
    fn batch_inspector_offscreen_schedule_smart_input_quick_offsets_and_calendar_presets() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 15, 0)
            .unwrap();
        let t1 = make_task_item(
            "排期一",
            TaskLifecycleStatus::Active,
            false,
            None,
            Vec::new(),
            Some("2026-12-09 00:00"),
            Some("2026-12-10 23:59"),
        );
        let t2 = make_task_item(
            "排期二",
            TaskLifecycleStatus::Active,
            false,
            None,
            Vec::new(),
            None,
            Some("2026-12-11 23:59"),
        );

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(340.0, 1020.0, 1.0).expect("offscreen init");
        let mut app =
            BatchInspectorHarness::new(vec![t1, t2], Vec::new(), Vec::new(), now, 340.0, 1020.0);
        settle_frames(&mut ctx, &mut target, &mut app);

        // 1. Smart natural-language due input: type "下周一" -> live preview -> Enter -> SetDue
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::TextInput,
            "批量截止日期输入",
        );
        ctx.input.text.push_str("下周一");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            has_label_containing(&ctx, "→ 2026-12-14 周一 17:00"),
            "natural-language preview for 下周一 should appear beneath batch due input"
        );
        app.actions.clear();
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.actions,
            vec![BatchInspectorAction::SetDue(Some(
                normalize_due_at("2026-12-14T17:00").unwrap()
            ))]
        );

        // 2. Quick offset bars (Defer +1 周, Due +1 天, Defer ✕ 清除)
        app.actions.clear();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量推迟：+1 周",
        );
        assert_eq!(
            app.actions,
            vec![BatchInspectorAction::OffsetDefer(
                ScheduleQuickOffset::PlusWeeks(1)
            )]
        );

        app.actions.clear();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量截止：+1 天",
        );
        assert_eq!(
            app.actions,
            vec![BatchInspectorAction::OffsetDue(
                ScheduleQuickOffset::PlusDays(1)
            )]
        );

        app.actions.clear();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量清除推迟",
        );
        assert_eq!(app.actions, vec![BatchInspectorAction::SetDefer(None)]);

        // 3. Open Due calendar popover and click 18:00 wall-clock preset
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量选择截止日期",
        );
        app.actions.clear();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量截止时刻：18:00",
        );
        assert_eq!(
            app.actions,
            vec![BatchInspectorAction::SetDue(Some(
                FloatingLocalDateTime::from_date_and_time(now.date(), 18, 0).unwrap()
            ))]
        );
    }

    #[test]
    fn batch_inspector_offscreen_date_only_input_uses_configured_default_times() {
        use super::BatchPlannedAction;
        use fovea_core::TimeOfDay;

        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 15, 0)
            .unwrap();
        let blank = |title: &str| {
            make_task_item(
                title,
                TaskLifecycleStatus::Active,
                false,
                None,
                Vec::new(),
                None,
                None,
            )
        };

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(340.0, 1020.0, 1.0).expect("offscreen init");
        let mut app = BatchInspectorHarness::new(
            vec![blank("默认时刻一"), blank("默认时刻二")],
            Vec::new(),
            Vec::new(),
            now,
            340.0,
            1020.0,
        );
        app.default_times = DefaultTimes {
            defer: TimeOfDay::new(8, 15).unwrap(),
            planned: TimeOfDay::new(10, 45).unwrap(),
            due: TimeOfDay::new(18, 40).unwrap(),
        };
        settle_frames(&mut ctx, &mut target, &mut app);
        let local = |raw: &str| FloatingLocalDateTime::parse_datetime(raw).unwrap();

        // Due: bare date previews and submits with the configured default due time.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::TextInput,
            "批量截止日期输入",
        );
        ctx.input.text.push_str("明天");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(has_label_containing(&ctx, "→ 2026-12-09 周三 18:40"));
        app.actions.clear();
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.actions,
            vec![BatchInspectorAction::SetDue(Some(local(
                "2026-12-09T18:40"
            )))]
        );

        // Defer: a typed time still wins over the configured default.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::TextInput,
            "批量推迟日期输入",
        );
        ctx.input.text.push_str("12/20 06:30");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        app.actions.clear();
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.actions,
            vec![BatchInspectorAction::SetDefer(Some(local(
                "2026-12-20T06:30"
            )))]
        );

        // Planned: bare date submits with the configured default planned time.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::TextInput,
            "批量计划日期输入",
        );
        ctx.input.text.push_str("+3d");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let _ = app.state.take_planned_actions();
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.state.take_planned_actions(),
            vec![BatchPlannedAction::SetPlanned(Some(local(
                "2026-12-11T10:45"
            )))]
        );

        // The calendar popover's time pills carry the configured default due time.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量选择截止日期",
        );
        assert!(find_node_bounds(&ctx, Role::Button, "批量截止时刻：18:40").is_some());
        assert!(find_node_bounds(&ctx, Role::Button, "批量截止时刻：23:59").is_none());
    }

    #[test]
    fn batch_inspector_offscreen_150_dpi_light_dark_and_30_frame_zero_idle_repaint() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(11, 30, 0)
            .unwrap();
        let proj = make_project("年度复盘", ProjectStatus::Active);
        let tag_a = make_tag("重点", TagStatus::Active);
        let tag_b = make_tag("跟进", TagStatus::Active);

        for theme in [fovea_light_theme(), fovea_dark_theme()] {
            let t1 = make_task_item(
                "复盘一",
                TaskLifecycleStatus::Active,
                true,
                Some(&proj),
                vec![tag_a.tag.clone(), tag_b.tag.clone()],
                Some("2026-12-09 09:00"),
                Some("2026-12-12 23:59"),
            );
            let t2 = make_task_item(
                "复盘二",
                TaskLifecycleStatus::Active,
                false,
                None,
                vec![tag_a.tag.clone()],
                None,
                Some("2026-12-14 18:00"),
            );

            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(320.0, 960.0, 1.5).expect("150% DPI offscreen init");
            let mut app = BatchInspectorHarness::new(
                vec![t1, t2],
                vec![proj.clone()],
                vec![tag_a.clone(), tag_b.clone()],
                now,
                320.0,
                960.0,
            );
            settle_frames(&mut ctx, &mut target, &mut app);

            // Key controls must sit strictly within the 320px inspector width with zero overflow.
            for aria in [
                "取消多选",
                "批量设为已完成",
                "批量全部标旗",
                "批量选择所属项目",
                "批量添加标签",
                "批量删除选中任务",
            ] {
                let bounds = find_node_bounds(&ctx, Role::Button, aria)
                    .unwrap_or_else(|| panic!("missing button '{aria}' at 150% DPI"));
                assert!(
                    bounds.x0 >= 0.0 && bounds.x1 <= 320.5,
                    "button '{aria}' overflowed 320px inspector width: {bounds:?}"
                );
            }

            // 30 consecutive idle steady-state frames MUST all report repaint == false!
            for frame_idx in 0..30 {
                let out = ctx.frame(&mut target, &mut app);
                assert!(out.drawn);
                assert!(
                    !out.repaint,
                    "frame #{frame_idx} (dark={}): idle Batch Inspector must NEVER request repaint",
                    theme.is_dark()
                );
            }
        }
    }

    #[test]
    fn opt17_batch_summary_planned_at_uniform_mixed_and_offset() {
        use super::resolve_batch_planned_quick_offset;

        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let mut t1 = make_task_item(
            "计划一",
            TaskLifecycleStatus::Active,
            false,
            None,
            Vec::new(),
            None,
            None,
        );
        let mut t2 = make_task_item(
            "计划二",
            TaskLifecycleStatus::Active,
            false,
            None,
            Vec::new(),
            None,
            None,
        );

        let dt_a = FloatingLocalDateTime::from_date_and_time(today, 9, 0).unwrap();
        let dt_b = FloatingLocalDateTime::from_date_and_time(
            NaiveDate::from_ymd_opt(2026, 12, 10).unwrap(),
            9,
            0,
        )
        .unwrap();

        t1.task.planned_at = Some(dt_a.clone());
        t2.task.planned_at = Some(dt_a.clone());
        let uniform = summarize_batch_selection(&[&t1, &t2], &[], &[]);
        assert_eq!(
            uniform.planned_at,
            BatchFieldValue::Uniform(Some(dt_a.clone()))
        );
        assert!(uniform.any_planned_set);

        t2.task.planned_at = Some(dt_b);
        let mixed = summarize_batch_selection(&[&t1, &t2], &[], &[]);
        assert_eq!(mixed.planned_at, BatchFieldValue::Mixed);
        assert!(mixed.any_planned_set);

        let shifted = resolve_batch_planned_quick_offset(
            Some(&dt_a),
            today,
            ScheduleQuickOffset::PlusDays(2),
            DefaultTimes::FACTORY,
        )
        .unwrap();
        assert_eq!(shifted.as_str(), "2026-12-10T09:00");
        let defaulted = resolve_batch_planned_quick_offset(
            None,
            today,
            ScheduleQuickOffset::Today,
            DefaultTimes::FACTORY,
        )
        .unwrap();
        assert_eq!(defaulted.as_str(), "2026-12-08T00:00");
    }

    #[test]
    fn opt17_batch_inspector_planned_controls_and_30_frame_steady_repaint() {
        use super::BatchPlannedAction;

        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(11, 30, 0)
            .unwrap();
        let mut t1 = make_task_item(
            "批量计划甲",
            TaskLifecycleStatus::Active,
            false,
            None,
            Vec::new(),
            None,
            None,
        );
        let mut t2 = make_task_item(
            "批量计划乙",
            TaskLifecycleStatus::Active,
            false,
            None,
            Vec::new(),
            None,
            None,
        );
        t1.task.planned_at =
            Some(FloatingLocalDateTime::from_date_and_time(now.date(), 9, 0).unwrap());
        t2.task.planned_at = None;

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(320.0, 1280.0, 1.0).expect("offscreen");
        let mut app =
            BatchInspectorHarness::new(vec![t1, t2], Vec::new(), Vec::new(), now, 320.0, 1280.0);
        settle_frames(&mut ctx, &mut target, &mut app);

        // Verify 3-stage vertical ordering: 推迟至 < 计划于 < 截止于.
        let defer_rect =
            find_node_bounds(&ctx, Role::TextInput, "批量推迟日期输入").expect("batch defer input");
        let planned_rect = find_node_bounds(&ctx, Role::TextInput, "批量计划日期输入")
            .expect("batch planned input");
        let due_rect =
            find_node_bounds(&ctx, Role::TextInput, "批量截止日期输入").expect("batch due input");
        assert!(defer_rect.y0 < planned_rect.y0 && planned_rect.y0 < due_rect.y0);

        // Click `批量计划：今天`, `批量计划：+1 周`, and `批量清除计划`.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量计划：今天",
        );
        assert_eq!(
            app.state.take_planned_actions(),
            vec![BatchPlannedAction::OffsetPlanned(
                ScheduleQuickOffset::Today
            )]
        );

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量计划：+1 周",
        );
        assert_eq!(
            app.state.take_planned_actions(),
            vec![BatchPlannedAction::OffsetPlanned(
                ScheduleQuickOffset::PlusWeeks(1)
            )]
        );

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "批量清除计划",
        );
        assert_eq!(
            app.state.take_planned_actions(),
            vec![BatchPlannedAction::SetPlanned(None)]
        );

        // 30 idle frames maintain repaint == false.
        settle_frames(&mut ctx, &mut target, &mut app);
        for frame_idx in 0..30 {
            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn);
            assert!(
                !out.repaint,
                "frame #{frame_idx}: steady-state Batch Inspector with 计划于 must not request repaint"
            );
        }
    }
}
