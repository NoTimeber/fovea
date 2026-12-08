//! OmniFocus 4-inspired Custom Perspectives secondary outline and virtualized grouped main stage
//! (`F-53`).
//!
//! Renders strictly from an in-memory [`PerspectiveUiModel`] with zero SQLite I/O and emits typed
//! [`PerspectiveUiAction`] events for the enclosing desktop shell to persist. Supports:
//!
//! - A pinned built-in **「今天可做」** perspective at the top of the outline (non-deletable,
//!   live matched count, cyan-teal signature accent, one-click duplicate-as-custom template).
//! - User-saved custom perspectives in deterministic `sort_key` order with live match counts,
//!   `↑`/`↓` reordering, `✎` rule editing, deletion, quick starter presets when empty, and smooth
//!   220 ms entrance animations for newly created perspectives.
//! - A grouped, collapsible, viewport-virtualized main stage capable of smoothly rendering 5,000+
//!   tasks across multiple groups with a strict constant AccessKit node bound and globally unique
//!   per-group/per-row CPUI & AccessKit IDs (safe even when tag grouping shows one task under
//!   multiple tag sections simultaneously).

use std::collections::{HashMap, HashSet};
use std::ops::Range;
use std::time::Duration;

use chrono::{Datelike, NaiveDateTime, TimeZone};
use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, Rect, Response, Style, Ui};
use fovea_core::{
    BlockReason, CoreResult, CreatePerspectiveInput, DOABLE_TODAY_TITLE, DateBucket, DateCondition,
    EstimateCondition, FloatingLocalDateTime, InheritanceSource, InsertPosition, Perspective,
    PerspectiveContext, PerspectiveGroup, PerspectiveGroupBy, PerspectiveGroupKey,
    PerspectiveResult, PerspectiveRule, PerspectiveSortBy, PerspectiveSpec, ProjectCondition,
    RepeatRule, SortOrder, StatusCondition, TagCondition, TaskAvailability, TaskDateField,
    TaskItemView, TaskLifecycleStatus, TaskUrgency, evaluate_perspective,
};
use uuid::Uuid;

use crate::appear::{AppearEntity, AppearSpec, AppearTracker, appear_motion, appear_reveal};
use crate::context_menu::{ContextMenuState, PerspectiveTarget, Point, context_menu_trigger_point};
use crate::rail_and_archive::{
    PinnedPerspectiveId, PinnedRailState, render_perspective_pin_star_button,
};
use crate::repeat_ui::{RepeatRuleSpec, format_repeat_chip_label};
use crate::theme::{
    Palette, first_note_line, format_compact_schedule, format_duration_short, task_urgency,
};
use crate::widgets::{
    StatusCircleSpec, canvas_activated, chevron_toggle_button, completion_circle_button_with_spec,
    due_soon_schedule_chip, focusable_button_canvas, inherited_flag_chip, meta_inline_item,
    note_indicator_icon, paint_solid_flag,
};

/// Signature cyan-blue accent for custom perspectives in Light theme (`#0BA5EC`).
pub const COLOR_PERSPECTIVE: Color = Color::hex(0x0BA5EC);
/// Signature teal accent for the built-in「今天可做」perspective in Light theme (`#0E9384`).
pub const COLOR_PERSPECTIVE_TEAL: Color = Color::hex(0x0E9384);
/// Signature sky-cyan accent for custom perspectives in Dark theme (`#38BDF8`).
pub const COLOR_PERSPECTIVE_DARK: Color = Color::hex(0x38BDF8);
/// Signature bright teal accent for the built-in「今天可做」perspective in Dark theme (`#2DD4BF`).
pub const COLOR_PERSPECTIVE_TEAL_DARK: Color = Color::hex(0x2DD4BF);

const DEFAULT_GROUP_HEADER_H: f32 = 36.0;
const DEFAULT_UNSELECTED_ROW_H: f32 = 56.0;
const DEFAULT_SELECTED_ROW_H: f32 = 104.0;
const VIRTUAL_OVERSCAN_ROWS: usize = 6;
const OUTLINE_APPEAR_PENDING_TTL: Duration = Duration::from_millis(250);

/// Returns the primary custom perspective accent color adapted for Light or Dark mode.
pub const fn perspective_accent(dark: bool) -> Color {
    if dark {
        COLOR_PERSPECTIVE_DARK
    } else {
        COLOR_PERSPECTIVE
    }
}

/// Returns the built-in「今天可做」teal accent color adapted for Light or Dark mode.
pub const fn built_in_today_accent(dark: bool) -> Color {
    if dark {
        COLOR_PERSPECTIVE_TEAL_DARK
    } else {
        COLOR_PERSPECTIVE_TEAL
    }
}

/// Identifies which perspective is currently active in the Perspective view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PerspectiveSelection {
    /// Pinned built-in「今天可做」perspective (`PerspectiveSpec::doable_today()`).
    #[default]
    BuiltInTodayDoable,
    /// User-saved custom perspective identified by its database UUID.
    Custom(Uuid),
}

impl PerspectiveSelection {
    /// Returns the custom perspective UUID when [`Self::Custom`] is selected.
    pub const fn custom_id(self) -> Option<Uuid> {
        match self {
            Self::BuiltInTodayDoable => None,
            Self::Custom(id) => Some(id),
        }
    }

    /// Returns `true` when the pinned built-in「今天可做」perspective is selected.
    pub const fn is_built_in(self) -> bool {
        matches!(self, Self::BuiltInTodayDoable)
    }
}

/// One-click starter templates offered in the empty outline state and built-in「今天可做」header.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PerspectivePresetKind {
    /// Available tasks estimated at 15 minutes or less, grouped by project and sorted by duration.
    QuickActions15m,
    /// Available tasks that are effectively flagged, grouped by due bucket and sorted by due date.
    HighPriorityFlagged,
    /// Remaining tasks overdue or due within the next 7 days, grouped by due bucket.
    DueSoon,
    /// Editable custom copy initialized from the built-in「今天可做」specification.
    DoableTodayCopy,
}

impl PerspectivePresetKind {
    /// Starter presets displayed when the user has not yet created any custom perspectives.
    pub const QUICK_STARTERS: [Self; 3] = [
        Self::QuickActions15m,
        Self::HighPriorityFlagged,
        Self::DueSoon,
    ];

    /// Simplified Chinese display title for the preset.
    pub const fn title(self) -> &'static str {
        match self {
            Self::QuickActions15m => "快速行动 ≤15m",
            Self::HighPriorityFlagged => "高优旗标待办",
            Self::DueSoon => "近期截止",
            Self::DoableTodayCopy => "今天可做（自定义）",
        }
    }

    /// Concise Simplified Chinese description shown beneath the preset button.
    pub const fn description(self) -> &'static str {
        match self {
            Self::QuickActions15m => "可执行且预计时长 ≤ 15 分钟 · 按项目分组",
            Self::HighPriorityFlagged => "可执行且已标注旗标 · 按截止日期分组",
            Self::DueSoon => "剩余且已逾期或未来 7 天内截止 · 按截止日期分组",
            Self::DoableTodayCopy => "基于内置「今天可做」规则创建可自由编辑的透视",
        }
    }

    /// Optional short icon badge stored on perspectives created from this preset.
    pub const fn icon(self) -> &'static str {
        match self {
            Self::QuickActions15m => "⚡",
            Self::HighPriorityFlagged => "⚑",
            Self::DueSoon => "⏰",
            Self::DoableTodayCopy => "✦",
        }
    }

    /// Builds the corresponding validated `fovea-core` [`PerspectiveSpec`].
    pub fn spec(self) -> PerspectiveSpec {
        match self {
            Self::QuickActions15m => PerspectiveSpec {
                rule: PerspectiveRule::all([
                    PerspectiveRule::Status(StatusCondition::Available),
                    PerspectiveRule::Estimate(EstimateCondition::AtMost(15)),
                ]),
                group_by: PerspectiveGroupBy::Project,
                sort_by: PerspectiveSortBy::Estimate,
                sort_order: SortOrder::Asc,
            },
            Self::HighPriorityFlagged => PerspectiveSpec {
                rule: PerspectiveRule::all([
                    PerspectiveRule::Status(StatusCondition::Available),
                    PerspectiveRule::Flagged(true),
                ]),
                group_by: PerspectiveGroupBy::Due,
                sort_by: PerspectiveSortBy::Due,
                sort_order: SortOrder::Asc,
            },
            Self::DueSoon => PerspectiveSpec {
                rule: PerspectiveRule::all([
                    PerspectiveRule::Status(StatusCondition::Remaining),
                    PerspectiveRule::any([
                        PerspectiveRule::date(TaskDateField::Due, DateCondition::Overdue),
                        PerspectiveRule::date(TaskDateField::Due, DateCondition::NextDays(7)),
                    ]),
                ]),
                group_by: PerspectiveGroupBy::Due,
                sort_by: PerspectiveSortBy::Due,
                sort_order: SortOrder::Asc,
            },
            Self::DoableTodayCopy => PerspectiveSpec::doable_today(),
        }
    }

    /// Converts this preset directly into a validated [`CreatePerspectiveInput`] ready for
    /// [`fovea_core::Storage::create_perspective`].
    pub fn to_create_input(self) -> CoreResult<CreatePerspectiveInput> {
        let spec = self.spec();
        Ok(CreatePerspectiveInput {
            title: self.title().to_string(),
            icon: Some(self.icon().to_string()),
            filter_rules_json: spec.filter_rules_json()?,
            group_by: spec.group_by.to_column().map(str::to_string),
            sort_by: spec.sort_by.to_column().map(str::to_string),
            sort_order: spec.sort_order,
            position: InsertPosition::Back,
        })
    }
}

/// Summary row for a user-saved custom perspective shown in [`render_perspective_outline`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerspectiveOutlineItem {
    pub id: Uuid,
    pub title: String,
    pub icon: Option<String>,
    pub sort_key: String,
    pub matched_count: usize,
    /// Concise human-readable layout/rule preview shown beneath the title.
    pub summary: String,
}

/// Lightweight display model for one task row inside a grouped perspective result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerspectiveTaskRow {
    pub task_id: Uuid,
    pub title: String,
    pub note: Option<String>,
    pub project_id: Option<Uuid>,
    /// Human-readable project path (e.g. `"工作 / Q4 冲刺"` or `"Q4 冲刺"`), `None` for Inbox.
    pub project_path: Option<String>,
    pub tag_titles: Vec<String>,
    pub effective_due_at: Option<FloatingLocalDateTime>,
    pub effective_planned_at: Option<FloatingLocalDateTime>,
    pub effective_defer_at: Option<FloatingLocalDateTime>,
    pub estimated_minutes: Option<u32>,
    pub repeat_rule: Option<RepeatRule>,
    pub lifecycle_status: TaskLifecycleStatus,
    pub availability: TaskAvailability,
    pub block_reason: Option<BlockReason>,
    pub is_next_action: bool,
    pub flagged: bool,
    pub inherited_flagged: bool,
    pub flag_inheritance_source: Option<InheritanceSource>,
    pub urgency: TaskUrgency,
    pub is_action_group: bool,
}

impl PerspectiveTaskRow {
    /// Constructs a [`PerspectiveTaskRow`] from a hydrated `fovea-core` [`TaskItemView`].
    pub fn from_task_item(
        item: &TaskItemView,
        project_path: Option<String>,
        now_local: NaiveDateTime,
        due_soon_days: u32,
    ) -> Self {
        let resolved_project_path = project_path.or_else(|| item.project_title.clone());
        Self {
            task_id: item.task.id,
            title: item.task.title.clone(),
            note: item.task.note.clone(),
            project_id: item.task.project_id,
            project_path: resolved_project_path,
            tag_titles: item.tags.iter().map(|tag| tag.title.clone()).collect(),
            effective_due_at: item.effective.effective_due_at.clone(),
            effective_planned_at: item.effective.effective_planned_at.clone(),
            effective_defer_at: item.effective.effective_defer_at.clone(),
            estimated_minutes: item.task.estimated_minutes,
            repeat_rule: item.task.repeat_rule.clone(),
            lifecycle_status: item.task.lifecycle_status(),
            availability: item.availability,
            block_reason: item.block_reason,
            is_next_action: item.is_next_action,
            flagged: item.task.flagged,
            inherited_flagged: item.effective.inherited_flagged,
            flag_inheritance_source: item.effective.flag_inheritance_source,
            urgency: task_urgency(item, now_local, due_soon_days),
            is_action_group: item.subtask_count > 0,
        }
    }

    /// Returns whether this row is effectively flagged (directly or inherited).
    pub const fn effective_flagged(&self) -> bool {
        self.flagged || self.inherited_flagged
    }

    /// Returns whether this row has a configured repeat rule.
    pub const fn is_repeating(&self) -> bool {
        self.repeat_rule.is_some()
    }

    /// Builds the unified [`StatusCircleSpec`] for this Perspective task row (`OPT-09`).
    pub(crate) const fn status_circle_spec(&self) -> StatusCircleSpec {
        StatusCircleSpec::new(
            self.lifecycle_status,
            self.urgency,
            self.effective_flagged(),
            self.is_repeating(),
            self.is_action_group,
        )
    }
}

/// One non-empty display group rendered inside the Perspective main stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerspectiveGroupView {
    /// Deterministic globally unique string identifier derived from [`Self::key`].
    pub group_id: String,
    pub key: PerspectiveGroupKey,
    pub title: String,
    pub tasks: Vec<PerspectiveTaskRow>,
}

impl PerspectiveGroupView {
    /// Builds a [`PerspectiveGroupView`] from a `fovea-core` [`PerspectiveGroup`].
    pub fn from_core_group(
        group: &PerspectiveGroup,
        tasks: &[TaskItemView],
        project_paths: &HashMap<Uuid, String>,
        now_local: NaiveDateTime,
        due_soon_days: u32,
    ) -> Self {
        let rows = group
            .task_indices
            .iter()
            .filter_map(|&idx| tasks.get(idx))
            .map(|item| {
                let path = item
                    .task
                    .project_id
                    .and_then(|pid| project_paths.get(&pid).cloned());
                PerspectiveTaskRow::from_task_item(item, path, now_local, due_soon_days)
            })
            .collect();
        Self {
            group_id: perspective_group_id(&group.key),
            key: group.key.clone(),
            title: group.title.clone(),
            tasks: rows,
        }
    }
}

/// Flattened virtual row produced from [`PerspectiveGroupView`]s for inspection and virtualization.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum VirtualPerspectiveRow<'a> {
    GroupHeader {
        group_id: &'a str,
        key: &'a PerspectiveGroupKey,
        title: &'a str,
        task_count: usize,
        collapsed: bool,
        group_index: usize,
    },
    TaskRow {
        group_id: &'a str,
        group_title: &'a str,
        key: &'a PerspectiveGroupKey,
        group_index: usize,
        row_in_group: usize,
        row: &'a PerspectiveTaskRow,
        next_is_task: bool,
        next_is_selected: bool,
    },
}

/// Flattens `groups` into a linear sequence of headers and expanded task rows.
pub fn flatten_perspective_rows<'a>(
    groups: &'a [PerspectiveGroupView],
    collapsed_groups: &HashSet<String>,
    selected_task_id: Option<Uuid>,
) -> Vec<VirtualPerspectiveRow<'a>> {
    let mut rows = Vec::new();
    for (group_index, group) in groups.iter().enumerate() {
        let collapsed = collapsed_groups.contains(&group.group_id);
        rows.push(VirtualPerspectiveRow::GroupHeader {
            group_id: &group.group_id,
            key: &group.key,
            title: &group.title,
            task_count: group.tasks.len(),
            collapsed,
            group_index,
        });
        if collapsed {
            continue;
        }
        for (row_in_group, row) in group.tasks.iter().enumerate() {
            let next = group.tasks.get(row_in_group + 1);
            rows.push(VirtualPerspectiveRow::TaskRow {
                group_id: &group.group_id,
                group_title: &group.title,
                key: &group.key,
                group_index,
                row_in_group,
                row,
                next_is_task: next.is_some(),
                next_is_selected: next.is_some_and(|n| selected_task_id == Some(n.task_id)),
            });
        }
    }
    rows
}

/// Complete read-only view model driving [`render_perspective_outline`] and
/// [`render_perspective_stage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerspectiveUiModel {
    pub now_local: NaiveDateTime,
    pub active_selection: PerspectiveSelection,
    pub active_title: String,
    pub active_icon: Option<String>,
    pub active_spec: PerspectiveSpec,
    /// Human-readable Simplified Chinese description of [`Self::active_spec`]'s filter rule tree.
    pub rule_summary: String,
    /// Human-readable Simplified Chinese description of grouping and sorting settings.
    pub layout_summary: String,
    /// Live matched task count for the pinned built-in「今天可做」perspective.
    pub built_in_today_count: usize,
    /// User-saved custom perspectives in sidebar `sort_key` display order.
    pub custom_perspectives: Vec<PerspectiveOutlineItem>,
    /// Distinct matching task count for the active perspective (`PerspectiveResult::len()`).
    pub total_matched_tasks: usize,
    /// Evaluated non-empty groups for the active perspective.
    pub groups: Vec<PerspectiveGroupView>,
    pub selected_task_id: Option<Uuid>,
}

impl PerspectiveUiModel {
    /// Builds a [`PerspectiveUiModel`] directly from a pre-evaluated `fovea-core`
    /// [`PerspectiveResult`] and task slice.
    #[allow(clippy::too_many_arguments)]
    pub fn from_evaluation(
        active_selection: PerspectiveSelection,
        active_title: impl Into<String>,
        active_icon: Option<String>,
        active_spec: PerspectiveSpec,
        result: &PerspectiveResult,
        tasks: &[TaskItemView],
        built_in_today_count: usize,
        custom_perspectives: Vec<PerspectiveOutlineItem>,
        project_paths: &HashMap<Uuid, String>,
        tag_names: &HashMap<Uuid, String>,
        now_local: NaiveDateTime,
        due_soon_days: u32,
        selected_task_id: Option<Uuid>,
    ) -> Self {
        let groups = result
            .groups
            .iter()
            .map(|group| {
                PerspectiveGroupView::from_core_group(
                    group,
                    tasks,
                    project_paths,
                    now_local,
                    due_soon_days,
                )
            })
            .collect();
        let rule_summary = format_rule_summary_zh(&active_spec.rule, project_paths, tag_names);
        let layout_summary = format_spec_layout_summary_zh(&active_spec);

        Self {
            now_local,
            active_selection,
            active_title: active_title.into(),
            active_icon,
            active_spec,
            rule_summary,
            layout_summary,
            built_in_today_count,
            custom_perspectives,
            total_matched_tasks: result.len(),
            groups,
            selected_task_id,
        }
    }

    /// One-stop workspace bridge: evaluates built-in「今天可做」, all saved custom perspectives
    /// (ordered by `sort_key`), and the currently selected perspective against hydrated workspace
    /// `tasks` at `ctx`.
    ///
    /// If `active_selection` points to a custom perspective that no longer exists, falls back
    /// cleanly to [`PerspectiveSelection::BuiltInTodayDoable`].
    pub fn evaluate_workspace<Tz: TimeZone>(
        perspectives: &[Perspective],
        active_selection: PerspectiveSelection,
        tasks: &[TaskItemView],
        ctx: &PerspectiveContext<Tz>,
        project_paths: &HashMap<Uuid, String>,
        tag_names: &HashMap<Uuid, String>,
        selected_task_id: Option<Uuid>,
    ) -> CoreResult<Self> {
        let today_spec = PerspectiveSpec::doable_today();
        let today_result = evaluate_perspective(&today_spec, tasks, ctx)?;
        let built_in_today_count = today_result.len();

        let mut ordered: Vec<&Perspective> = perspectives
            .iter()
            .filter(|p| p.deleted_at.is_none())
            .collect();
        ordered.sort_by(|a, b| {
            a.sort_key
                .cmp(&b.sort_key)
                .then_with(|| a.created_at.cmp(&b.created_at))
                .then_with(|| a.id.cmp(&b.id))
        });

        let mut outline_items = Vec::with_capacity(ordered.len());
        let mut active_custom: Option<(&Perspective, PerspectiveSpec, PerspectiveResult)> = None;

        for perspective in ordered {
            match PerspectiveSpec::from_perspective(perspective) {
                Ok(spec) => {
                    let eval = evaluate_perspective(&spec, tasks, ctx)?;
                    let matched_count = eval.len();
                    let summary = format_spec_layout_summary_zh(&spec);
                    outline_items.push(PerspectiveOutlineItem {
                        id: perspective.id,
                        title: perspective.title.clone(),
                        icon: perspective.icon.clone(),
                        sort_key: perspective.sort_key.clone(),
                        matched_count,
                        summary,
                    });
                    if active_selection == PerspectiveSelection::Custom(perspective.id) {
                        active_custom = Some((perspective, spec, eval));
                    }
                }
                Err(_) => {
                    outline_items.push(PerspectiveOutlineItem {
                        id: perspective.id,
                        title: perspective.title.clone(),
                        icon: perspective.icon.clone(),
                        sort_key: perspective.sort_key.clone(),
                        matched_count: 0,
                        summary: "规则配置无效，请编辑修复".to_string(),
                    });
                }
            }
        }

        if let Some((perspective, spec, result)) = active_custom {
            Ok(Self::from_evaluation(
                PerspectiveSelection::Custom(perspective.id),
                perspective.title.clone(),
                perspective.icon.clone(),
                spec,
                &result,
                tasks,
                built_in_today_count,
                outline_items,
                project_paths,
                tag_names,
                ctx.now_local,
                ctx.due_soon_days,
                selected_task_id,
            ))
        } else {
            Ok(Self::from_evaluation(
                PerspectiveSelection::BuiltInTodayDoable,
                DOABLE_TODAY_TITLE,
                None,
                today_spec,
                &today_result,
                tasks,
                built_in_today_count,
                outline_items,
                project_paths,
                tag_names,
                ctx.now_local,
                ctx.due_soon_days,
                selected_task_id,
            ))
        }
    }

    /// Returns the total number of display groups in the active perspective.
    pub fn group_count(&self) -> usize {
        self.groups.len()
    }
}

/// Deferred user interactions emitted by [`render_perspective_outline`] and
/// [`render_perspective_stage`].
#[derive(Debug, Clone, PartialEq)]
pub enum PerspectiveUiAction {
    /// Switch to the pinned built-in「今天可做」perspective.
    SelectBuiltInTodayDoable,
    /// Switch to a user-saved custom perspective.
    SelectPerspective(Uuid),
    /// Open the rule editor modal/drawer to create a brand-new custom perspective.
    OpenCreateEditor,
    /// Create a new custom perspective directly from one of the built-in quick presets.
    CreateFromPreset(PerspectivePresetKind),
    /// Open the rule editor for an existing custom perspective.
    OpenEditEditor(Uuid),
    /// Move a custom perspective one slot upward in sidebar `sort_key` order.
    MovePerspectiveUp(Uuid),
    /// Move a custom perspective one slot downward in sidebar `sort_key` order.
    MovePerspectiveDown(Uuid),
    /// Soft-delete a user-saved custom perspective.
    DeletePerspective(Uuid),
    /// Emitted when a group header's collapsed state is toggled.
    ///
    /// Note: [`render_perspective_stage`] already updates [`PerspectiveUiState`]'s internal
    /// `collapsed_groups` set in place before emitting this action, so host shells should not
    /// toggle `state` a second time.
    ToggleGroupCollapsed(String),
    /// Emitted when「全部展开」expands every group in [`PerspectiveUiState`].
    ExpandAllGroups,
    /// Emitted when「全部折叠」collapses every group in [`PerspectiveUiState`].
    CollapseAllGroups,
    /// Select a task row in the perspective main stage.
    SelectTask(Uuid),
    /// Toggle completion status of a task row.
    ToggleTaskComplete(Uuid),
    /// Toggle flag status of a task row.
    ToggleTaskFlag(Uuid),
    /// Open the desktop right-click context menu for a task row in the perspective stage (`OPT-03`).
    ContextMenuTask { task_id: Uuid, anchor: Point },
    /// Open the desktop right-click context menu for a perspective row in the outline (`OPT-03`).
    ContextMenuPerspective {
        target: PerspectiveTarget,
        anchor: Point,
    },
    /// Toggle pinning a built-in or custom perspective to the left narrow colored icon rail (`OPT-16`).
    TogglePinPerspective(PinnedPerspectiveId),
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum OutlineAppearPhase {
    Pending,
    Animating,
}

#[derive(Debug, Clone, Copy)]
struct OutlineAppearEntry {
    phase: OutlineAppearPhase,
    created_at: Duration,
    last_seen_pass: u64,
    last_progress: f32,
}

/// Transient UI-only collapse, viewport virtualization, and entrance-animation state for the
/// Perspective outline and main stage.
#[derive(Debug, Clone)]
pub struct PerspectiveUiState {
    collapsed_groups: HashSet<String>,
    viewport_rect: Rect,
    content_rect: Rect,
    last_scroll_y: f32,
    last_selection: Option<PerspectiveSelection>,
    scroll_epoch: u64,
    header_slot_h: f32,
    unselected_row_h: f32,
    selected_row_h: f32,
    last_rendered_range: Range<usize>,
    last_total_rows: usize,
    appearing_perspectives: HashMap<Uuid, OutlineAppearEntry>,
    outline_pass_seq: u64,
    outline_now_elapsed: Duration,
}

impl Default for PerspectiveUiState {
    fn default() -> Self {
        Self {
            collapsed_groups: HashSet::new(),
            viewport_rect: Rect::default(),
            content_rect: Rect::default(),
            last_scroll_y: 0.0,
            last_selection: None,
            scroll_epoch: 0,
            header_slot_h: DEFAULT_GROUP_HEADER_H,
            unselected_row_h: DEFAULT_UNSELECTED_ROW_H,
            selected_row_h: DEFAULT_SELECTED_ROW_H,
            last_rendered_range: 0..0,
            last_total_rows: 0,
            appearing_perspectives: HashMap::new(),
            outline_pass_seq: 0,
            outline_now_elapsed: Duration::ZERO,
        }
    }
}

impl PerspectiveUiState {
    /// Resets cached scroll geometry and advances the scroll container key so the stage starts
    /// cleanly at the top (e.g. after switching perspectives).
    pub fn reset_scroll(&mut self) {
        self.content_rect = Rect::default();
        self.last_scroll_y = 0.0;
        self.scroll_epoch = self.scroll_epoch.wrapping_add(1);
    }

    /// Returns `true` when `group_id` is currently collapsed.
    pub fn is_group_collapsed(&self, group_id: &str) -> bool {
        self.collapsed_groups.contains(group_id)
    }

    /// Sets the collapsed state of `group_id`.
    pub fn set_group_collapsed(&mut self, group_id: impl Into<String>, collapsed: bool) {
        let key = group_id.into();
        if collapsed {
            self.collapsed_groups.insert(key);
        } else {
            self.collapsed_groups.remove(&key);
        }
    }

    /// Toggles `group_id` and returns its new collapsed state (`true` = collapsed).
    pub fn toggle_group_collapsed(&mut self, group_id: &str) -> bool {
        if self.collapsed_groups.remove(group_id) {
            false
        } else {
            self.collapsed_groups.insert(group_id.to_string());
            true
        }
    }

    /// Expands all groups in the active perspective.
    pub fn expand_all_groups(&mut self) {
        self.collapsed_groups.clear();
    }

    /// Collapses every group ID yielded by `group_ids`.
    pub fn collapse_all_groups(&mut self, group_ids: impl IntoIterator<Item = String>) {
        self.collapsed_groups.extend(group_ids);
    }

    /// Returns the number of currently collapsed group IDs.
    pub fn collapsed_group_count(&self) -> usize {
        self.collapsed_groups.len()
    }

    /// Returns a read-only view of all currently collapsed group IDs.
    pub fn collapsed_groups(&self) -> &HashSet<String> {
        &self.collapsed_groups
    }

    /// Marks a newly created custom perspective so its outline row plays a 220 ms fade-and-expand
    /// entrance animation on first render.
    pub fn mark_new_perspective(&mut self, id: Uuid) {
        self.appearing_perspectives.insert(
            id,
            OutlineAppearEntry {
                phase: OutlineAppearPhase::Pending,
                created_at: self.outline_now_elapsed,
                last_seen_pass: self.outline_pass_seq,
                last_progress: 0.0,
            },
        );
    }

    /// Removes `id` from the entrance-animation map (e.g. on soft deletion).
    pub fn remove_appearing_perspective(&mut self, id: Uuid) {
        self.appearing_perspectives.remove(&id);
    }

    /// Returns the latest sampled entrance progress for `id` if it is still pending or animating.
    pub fn perspective_appear_progress(&self, id: Uuid) -> Option<f32> {
        self.appearing_perspectives
            .get(&id)
            .map(|entry| entry.last_progress)
    }

    /// Number of virtual rows (group headers + task rows) materialized on the most recent frame.
    pub const fn last_rendered_rows(&self) -> usize {
        self.last_rendered_range
            .end
            .saturating_sub(self.last_rendered_range.start)
    }

    /// Index range of flattened virtual rows materialized on the most recent frame.
    pub fn last_rendered_range(&self) -> Range<usize> {
        self.last_rendered_range.clone()
    }

    /// Total number of flattened virtual rows (headers + expanded tasks) on the most recent frame.
    pub const fn last_total_rows(&self) -> usize {
        self.last_total_rows
    }

    /// Most recently measured viewport rectangle of the virtualized stage list.
    pub const fn viewport_rect(&self) -> Rect {
        self.viewport_rect
    }

    /// Most recently measured vertical scroll offset of the stage list in logical pixels.
    pub const fn last_scroll_y(&self) -> f32 {
        self.last_scroll_y
    }

    fn begin_outline_appear_pass(&mut self, now_elapsed: Duration) {
        self.outline_pass_seq = self.outline_pass_seq.wrapping_add(1);
        self.outline_now_elapsed = now_elapsed;
        self.appearing_perspectives
            .retain(|_, entry| match entry.phase {
                OutlineAppearPhase::Pending => {
                    now_elapsed.saturating_sub(entry.created_at) <= OUTLINE_APPEAR_PENDING_TTL
                }
                OutlineAppearPhase::Animating => true,
            });
    }

    fn drive_outline_appear_progress(&mut self, ui: &mut Ui<'_>, id: Uuid) -> f32 {
        let Some(entry) = self.appearing_perspectives.get_mut(&id) else {
            return 1.0;
        };
        entry.last_seen_pass = self.outline_pass_seq;
        let motion = appear_motion();
        if entry.phase == OutlineAppearPhase::Pending {
            let _ = ui.animate_with("appear", 0.0, motion);
            entry.phase = OutlineAppearPhase::Animating;
        }
        let t = ui.animate_with("appear", 1.0, motion).clamp(0.0, 1.0);
        entry.last_progress = t;
        if t >= 1.0 {
            self.appearing_perspectives.remove(&id);
            return 1.0;
        }
        t
    }

    fn end_outline_appear_pass(&mut self) {
        let pass = self.outline_pass_seq;
        let now = self.outline_now_elapsed;
        self.appearing_perspectives
            .retain(|_, entry| match entry.phase {
                OutlineAppearPhase::Pending => {
                    now.saturating_sub(entry.created_at) <= OUTLINE_APPEAR_PENDING_TTL
                }
                OutlineAppearPhase::Animating => entry.last_seen_pass == pass,
            });
    }
}

/// Returns a deterministic, globally unique string identifier for a [`PerspectiveGroupKey`].
pub fn perspective_group_id(key: &PerspectiveGroupKey) -> String {
    match key {
        PerspectiveGroupKey::All => "all".to_string(),
        PerspectiveGroupKey::Inbox => "inbox".to_string(),
        PerspectiveGroupKey::Project(id) => format!("project:{id}"),
        PerspectiveGroupKey::Tag(id) => format!("tag:{id}"),
        PerspectiveGroupKey::Untagged => "untagged".to_string(),
        PerspectiveGroupKey::Due(bucket) => format!("due:{}", bucket.as_str()),
        PerspectiveGroupKey::Planned(bucket) => format!("planned:{}", bucket.as_str()),
        PerspectiveGroupKey::Defer(bucket) => format!("defer:{}", bucket.as_str()),
        PerspectiveGroupKey::Flagged(true) => "flagged:true".to_string(),
        PerspectiveGroupKey::Flagged(false) => "flagged:false".to_string(),
        PerspectiveGroupKey::Status(availability) => {
            let tag = match availability {
                TaskAvailability::Available => "available",
                TaskAvailability::Blocked => "blocked",
                TaskAvailability::Completed => "completed",
                TaskAvailability::Dropped => "dropped",
            };
            format!("status:{tag}")
        }
    }
}

/// Simplified Chinese display label for [`SortOrder`].
pub const fn sort_order_label_zh(order: SortOrder) -> &'static str {
    match order {
        SortOrder::Asc => "升序",
        SortOrder::Desc => "降序",
    }
}

/// Formats grouping and sorting settings of `spec` in concise Simplified Chinese,
/// e.g. `按截止日期 · 按截止日期升序`.
pub fn format_spec_layout_summary_zh(spec: &PerspectiveSpec) -> String {
    let group_label = spec.group_by.label_zh();
    let sort_label = match spec.sort_by {
        PerspectiveSortBy::Manual => spec.sort_by.label_zh().to_string(),
        other => format!(
            "按{}{}",
            other.label_zh(),
            sort_order_label_zh(spec.sort_order)
        ),
    };
    format!("{group_label} · {sort_label}")
}

/// Formats a [`PerspectiveRule`] tree into a concise, human-readable Simplified Chinese summary.
pub fn format_rule_summary_zh(
    rule: &PerspectiveRule,
    project_names: &HashMap<Uuid, String>,
    tag_names: &HashMap<Uuid, String>,
) -> String {
    format_rule_node_zh(rule, project_names, tag_names, 0)
}

fn format_rule_node_zh(
    rule: &PerspectiveRule,
    project_names: &HashMap<Uuid, String>,
    tag_names: &HashMap<Uuid, String>,
    depth: usize,
) -> String {
    match rule {
        PerspectiveRule::All(children) => {
            if children.is_empty() {
                "匹配全部任务".to_string()
            } else if children.len() == 1 {
                format_rule_node_zh(&children[0], project_names, tag_names, depth)
            } else {
                let parts: Vec<String> = children
                    .iter()
                    .map(|c| format_rule_node_zh(c, project_names, tag_names, depth + 1))
                    .collect();
                let joined = parts.join(" 且 ");
                if depth > 0 {
                    format!("（{joined}）")
                } else {
                    joined
                }
            }
        }
        PerspectiveRule::Any(children) => {
            if children.is_empty() {
                "不匹配任何任务".to_string()
            } else if children.len() == 1 {
                format_rule_node_zh(&children[0], project_names, tag_names, depth)
            } else {
                let parts: Vec<String> = children
                    .iter()
                    .map(|c| format_rule_node_zh(c, project_names, tag_names, depth + 1))
                    .collect();
                let joined = parts.join(" 或 ");
                if depth > 0 {
                    format!("（{joined}）")
                } else {
                    joined
                }
            }
        }
        PerspectiveRule::Not(child) => {
            let inner = format_rule_node_zh(child, project_names, tag_names, depth + 1);
            format!("非 {inner}")
        }
        PerspectiveRule::Status(status) => format!("状态：{}", status.label_zh()),
        PerspectiveRule::Tags(condition) => match condition {
            TagCondition::Untagged => condition.label_zh().to_string(),
            TagCondition::AnyOf(ids) | TagCondition::AllOf(ids) | TagCondition::NoneOf(ids) => {
                format!(
                    "{}（{}）",
                    condition.label_zh(),
                    format_id_list_zh(ids, tag_names, "个标签")
                )
            }
        },
        PerspectiveRule::Project(condition) => match condition {
            ProjectCondition::Inbox => condition.label_zh().to_string(),
            ProjectCondition::AnyOf(ids) => {
                format!(
                    "{}（{}）",
                    condition.label_zh(),
                    format_id_list_zh(ids, project_names, "个项目")
                )
            }
        },
        PerspectiveRule::Flagged(true) => "已标注旗标".to_string(),
        PerspectiveRule::Flagged(false) => "未标注旗标".to_string(),
        PerspectiveRule::Estimate(condition) => condition.describe_zh(),
        PerspectiveRule::Date { field, condition } => {
            format!("{}{}", field.label_zh(), condition.describe_zh())
        }
    }
}

fn format_id_list_zh(ids: &[Uuid], names: &HashMap<Uuid, String>, unit: &str) -> String {
    if ids.is_empty() {
        return format!("0 {unit}");
    }
    let resolved: Vec<&str> = ids
        .iter()
        .filter_map(|id| names.get(id).map(String::as_str))
        .collect();
    if resolved.is_empty() {
        return format!("{} {unit}", ids.len());
    }
    if resolved.len() <= 2 && resolved.len() == ids.len() {
        resolved.join("、")
    } else if resolved.len() <= 2 {
        format!("{} 等 {} {unit}", resolved.join("、"), ids.len())
    } else {
        format!("{}、{} 等 {} {unit}", resolved[0], resolved[1], ids.len())
    }
}

// ===========================================================================
// 1. Secondary Perspective Outline Sidebar
// ===========================================================================

/// Renders the secondary Perspectives outline sidebar featuring the pinned built-in「今天可做」
/// item, user-saved custom perspectives in `sort_key` order (with match badges, `↑`/`↓` reorder,
/// `✎` edit, delete, and entrance animation support), quick starter presets when empty, and the
/// primary `+ 新建透视` button.
pub fn render_perspective_outline(
    ui: &mut Ui<'_>,
    model: &PerspectiveUiModel,
    state: &mut PerspectiveUiState,
    width: f32,
) -> Vec<PerspectiveUiAction> {
    render_perspective_outline_with_appear_hook(ui, model, state, width, |_, _| 1.0)
}

/// Renders the Perspectives outline sidebar while additionally consulting an external
/// `appear_progress(ui, perspective_id) -> f32` hook (e.g. bridged to `AppearTracker`) alongside
/// [`PerspectiveUiState::mark_new_perspective`].
pub fn render_perspective_outline_with_appear_hook<F>(
    ui: &mut Ui<'_>,
    model: &PerspectiveUiModel,
    state: &mut PerspectiveUiState,
    width: f32,
    appear_progress: F,
) -> Vec<PerspectiveUiAction>
where
    F: FnMut(&mut Ui<'_>, Uuid) -> f32,
{
    render_perspective_outline_with_drag_drop(
        ui,
        model,
        state,
        width,
        None,
        None,
        None,
        appear_progress,
    )
}

/// Crate-internal Perspectives outline renderer with optional [`crate::drag_drop::DragDropState`]
/// integration for dragging custom perspectives to reorder them (`F-13`), optional
/// [`ContextMenuState`] right-click menu triggers (`OPT-03`), and optional [`PinnedRailState`]
/// star-pin toggles (`OPT-16`).
#[allow(clippy::too_many_arguments)]
pub(crate) fn render_perspective_outline_with_drag_drop<F>(
    ui: &mut Ui<'_>,
    model: &PerspectiveUiModel,
    state: &mut PerspectiveUiState,
    width: f32,
    mut drag_drop: Option<&mut crate::drag_drop::DragDropState>,
    context_menu: Option<&ContextMenuState>,
    pinned_rail: Option<&PinnedRailState>,
    mut appear_progress: F,
) -> Vec<PerspectiveUiAction>
where
    F: FnMut(&mut Ui<'_>, Uuid) -> f32,
{
    let theme = ui.theme();
    let palette = Palette::from_theme(&theme);
    let accent = perspective_accent(palette.is_dark);
    let today_accent = built_in_today_accent(palette.is_dark);
    let mut actions = Vec::new();

    state.begin_outline_appear_pass(ui.elapsed());

    ui.column()
        .w(width)
        .h_fill()
        .bg(palette.outline_bg)
        .overflow_hidden()
        .children(|ui| {
            // Outline header: icon + title + primary "+ 新建透视" button
            ui.column()
                .w_fill()
                .px(10)
                .py(10)
                .gap(8)
                .bg(palette.outline_header_bg)
                .children(|ui| {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::Layers).size(15).text_color(accent);
                        ui.text("透视")
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_secondary)
                            .w_fill()
                            .truncate();

                        if !model.custom_perspectives.is_empty() {
                            ui.row()
                                .px(6)
                                .py(1)
                                .bg(accent.alpha(if palette.is_dark { 0.22 } else { 0.13 }))
                                .rounded(999)
                                .children(|ui| {
                                    ui.text(format!("{} 自定义", model.custom_perspectives.len()))
                                        .text_size(10)
                                        .font_semibold()
                                        .text_color(accent);
                                });
                        }
                    });

                    if render_new_perspective_button(ui, &palette, accent) {
                        actions.push(PerspectiveUiAction::OpenCreateEditor);
                    }
                });

            ui.container(Style::default().w_fill().h(1).bg(palette.outline_divider));

            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().px(6).py(8).gap(6).children(|ui| {
                    // Section 1: Pinned built-in perspective "今天可做"
                    ui.row().w_fill().px(4).items_center().children(|ui| {
                        ui.text("内置透视")
                            .text_size(10)
                            .font_semibold()
                            .text_color(palette.text_muted);
                    });

                    ui.key("perspective_outline_builtin_today", |ui| {
                        let is_pinned = pinned_rail
                            .is_some_and(|rail| rail.is_pinned(PinnedPerspectiveId::BuiltInToday));
                        let (clicked, star_clicked, resp) = render_built_in_today_outline_row(
                            ui,
                            &palette,
                            today_accent,
                            model.built_in_today_count,
                            model.active_selection == PerspectiveSelection::BuiltInTodayDoable,
                            is_pinned,
                        );
                        let drag_active = drag_drop
                            .as_deref()
                            .is_some_and(|dd| dd.is_dragging());
                        if let Some(cm) = context_menu
                            && let Some(anchor) =
                                context_menu_trigger_point(ui, &resp, cm, drag_active)
                        {
                            actions.push(PerspectiveUiAction::ContextMenuPerspective {
                                target: PerspectiveTarget::BuiltInTodayDoable,
                                anchor,
                            });
                        } else if star_clicked && !drag_active {
                            actions.push(PerspectiveUiAction::TogglePinPerspective(
                                PinnedPerspectiveId::BuiltInToday,
                            ));
                        } else if clicked {
                            actions.push(PerspectiveUiAction::SelectBuiltInTodayDoable);
                        }
                    });

                    ui.row().w_fill().px(4).pt(4).items_center().children(|ui| {
                        ui.text("自定义透视")
                            .text_size(10)
                            .font_semibold()
                            .text_color(palette.text_muted);
                    });

                    if model.custom_perspectives.is_empty() {
                        render_outline_quick_presets_section(ui, &palette, accent, &mut actions);
                    } else {
                        let total = model.custom_perspectives.len();
                        ui.column().w_fill().gap(4).children(|ui| {
                            for (idx, item) in model.custom_perspectives.iter().enumerate() {
                                let selected =
                                    model.active_selection == PerspectiveSelection::Custom(item.id);
                                let can_move_up = idx > 0;
                                let can_move_down = idx + 1 < total;

                                ui.key(("perspective_outline_custom", item.id), |ui| {
                                    let internal_t =
                                        state.drive_outline_appear_progress(ui, item.id);
                                    let external_t = appear_progress(ui, item.id).clamp(0.0, 1.0);
                                    let progress = internal_t.min(external_t);

                                    appear_reveal(
                                        ui,
                                        progress,
                                        AppearSpec::OUTLINE_ROW,
                                        |ui, _anim| {
                                            let is_being_dragged = drag_drop
                                                .as_deref()
                                                .is_some_and(|dd| dd.is_dragging_id(item.id));
                                            let is_pinned = pinned_rail.is_some_and(|rail| {
                                                rail.is_pinned(PinnedPerspectiveId::Custom(item.id))
                                            });
                                            let (row_action, resp, btns_resp) =
                                                render_custom_perspective_outline_row(
                                                    ui,
                                                    &palette,
                                                    accent,
                                                    item,
                                                    selected,
                                                    is_pinned,
                                                    can_move_up,
                                                    can_move_down,
                                                    is_being_dragged,
                                                );
                                            if let Some(dd) = drag_drop.as_deref_mut() {
                                                if !dd.is_idle() {
                                                    dd.register_drop_zone(
                                                        resp.rect(),
                                                        crate::drag_drop::DropZoneKind::PerspectiveOutlineRow {
                                                            perspective_id: item.id,
                                                            title: item.title.clone(),
                                                            list_index: idx,
                                                        },
                                                    );
                                                }
                                                dd.track_draggable_excluding(
                                                    ui,
                                                    &resp,
                                                    &[&btns_resp],
                                                    || crate::drag_drop::DragPayload::Perspective {
                                                        id: item.id,
                                                        title: item.title.clone(),
                                                    },
                                                );
                                            }
                                            let drag_active = drag_drop
                                                .as_deref()
                                                .is_some_and(|dd| dd.is_dragging());
                                            if let Some(cm) = context_menu
                                                && let Some(anchor) = context_menu_trigger_point(
                                                    ui,
                                                    &resp,
                                                    cm,
                                                    drag_active,
                                                )
                                            {
                                                actions.push(
                                                    PerspectiveUiAction::ContextMenuPerspective {
                                                        target: PerspectiveTarget::Custom(item.id),
                                                        anchor,
                                                    },
                                                );
                                            } else if let Some(action) = row_action
                                                && !drag_active
                                            {
                                                actions.push(action);
                                            }
                                            ((), resp.rect().h)
                                        },
                                    );
                                });
                            }
                        });
                    }
                });
            });
        });

    state.end_outline_appear_pass();
    actions
}

fn render_new_perspective_button(ui: &mut Ui<'_>, palette: &Palette, accent: Color) -> bool {
    let label = "新建透视";
    let resp = focusable_button_canvas(ui, cpui::Sizing::FILL, 30.0, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label("新建透视")
        .rounded(7)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { 196.0 };
            let h = if raw_h > 1.0 { raw_h } else { 30.0 };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            let bg = if pressed {
                palette
                    .outline_header_bg
                    .mix(accent, if palette.is_dark { 0.34 } else { 0.24 })
            } else if hovered {
                palette
                    .outline_header_bg
                    .mix(accent, if palette.is_dark { 0.26 } else { 0.16 })
            } else {
                palette
                    .outline_header_bg
                    .mix(accent, if palette.is_dark { 0.18 } else { 0.11 })
            };
            p.rounded(
                Rect::new(0.0, 0.0, w, h),
                7.0,
                palette.outline_header_bg.mix(accent, 0.42),
            );
            p.rounded(Rect::new(1.0, 1.0, w - 2.0, h - 2.0), 6.0, bg);

            let font = Font::ui(12.0).weight(FontWeight::SEMIBOLD);
            let tw = p.measure(font, label);
            let total_w = 13.0 + 5.0 + tw;
            let start_x = ((w - total_w) / 2.0).max(8.0);
            p.icon(
                IconName::Plus,
                Rect::new(start_x, (h - 13.0) / 2.0, 13.0, 13.0),
                accent,
            );
            p.text(font, (start_x + 18.0, (h - 14.0) / 2.0), label, accent);
        });
    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, "创建自定义透视规则、分组与排序视图");
    canvas_activated(ui, &resp, false)
}

fn render_built_in_today_outline_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    count: usize,
    selected: bool,
    is_pinned: bool,
) -> (bool, bool, Response) {
    let selected_bg = accent.alpha(if palette.is_dark { 0.24 } else { 0.13 });
    let mut star_clicked = false;
    let (_, resp) = ui
        .column()
        .w_fill()
        .px(8)
        .py(8)
        .gap(3)
        .rounded(8)
        .when(selected, |s| {
            s.bg(selected_bg).border(1, accent.alpha(0.38))
        })
        .when(!selected, |s| {
            s.border(1, palette.outline_divider.alpha(0.7))
                .hover(|h| h.bg(palette.outline_hover))
        })
        .children_with_response(|ui| {
            ui.row().w_fill().gap(4).items_center().children(|ui| {
                ui.icon(IconName::CalendarCheck).size(15).text_color(accent);

                ui.text(DOABLE_TODAY_TITLE)
                    .text_size(13)
                    .when(selected, |t| t.font_semibold())
                    .text_color(if selected {
                        accent
                    } else {
                        palette.text_primary
                    })
                    .w_fill()
                    .truncate();

                if render_perspective_pin_star_button(
                    ui,
                    palette,
                    PinnedPerspectiveId::BuiltInToday,
                    DOABLE_TODAY_TITLE,
                    is_pinned,
                ) {
                    star_clicked = true;
                }

                outline_count_pill(ui, palette, accent, count, selected);
            });

            ui.text("可执行 · 逾期 / 今日截止 / 今日推迟 / 旗标")
                .text_size(10)
                .text_color(palette.text_muted)
                .truncate();
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &resp,
        "内置「今天可做」透视（不可删除，可点击星标固定到左侧图标轨或复制为自定义透视）",
    );
    (!star_clicked && resp.clicked(), star_clicked, resp)
}

#[allow(clippy::too_many_arguments)]
fn render_custom_perspective_outline_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    item: &PerspectiveOutlineItem,
    selected: bool,
    is_pinned: bool,
    can_move_up: bool,
    can_move_down: bool,
    is_being_dragged: bool,
) -> (Option<PerspectiveUiAction>, Response, Response) {
    let selected_bg = accent.alpha(if palette.is_dark { 0.24 } else { 0.13 });
    let mut row_action: Option<PerspectiveUiAction> = None;

    let (btns_resp, resp) = ui
        .column()
        .w_fill()
        .px(8)
        .py(7)
        .gap(4)
        .rounded(8)
        .when(is_being_dragged, |s| s.opacity(0.45))
        .when(selected, |s| {
            s.bg(selected_bg).border(1, accent.alpha(0.35))
        })
        .when(!selected, |s| s.hover(|h| h.bg(palette.outline_hover)))
        .children_with_response(|ui| {
            // Line 1: icon + title + matched count bubble
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                if let Some(icon_text) = item.icon.as_deref().filter(|s| !s.trim().is_empty()) {
                    ui.text(icon_text).text_size(13).text_color(if selected {
                        accent
                    } else {
                        palette.text_secondary
                    });
                } else {
                    ui.icon(IconName::Filter).size(14).text_color(if selected {
                        accent
                    } else {
                        palette.text_secondary
                    });
                }

                ui.text(&item.title)
                    .text_size(13)
                    .when(selected, |t| t.font_semibold())
                    .text_color(palette.text_primary)
                    .w_fill()
                    .truncate();

                outline_count_pill(ui, palette, accent, item.matched_count, selected);
            });

            // Line 2: compact layout summary + pin star (★/☆), reorder (↑/↓), edit (✎), delete buttons
            ui.row().w_fill().gap(4).items_center().children(|ui| {
                ui.text(&item.summary)
                    .text_size(10)
                    .text_color(palette.text_muted)
                    .w_fill()
                    .truncate();

                let (_, btns_resp) = ui.row().gap(2).items_center().children_with_response(|ui| {
                    if render_perspective_pin_star_button(
                        ui,
                        palette,
                        PinnedPerspectiveId::Custom(item.id),
                        &item.title,
                        is_pinned,
                    ) {
                        row_action = Some(PerspectiveUiAction::TogglePinPerspective(
                            PinnedPerspectiveId::Custom(item.id),
                        ));
                    }

                    if ui.key(("persp_up", item.id), |ui| {
                        mini_outline_action_button(
                            ui,
                            palette,
                            IconName::ArrowUp,
                            &format!("上移透视：{}", item.title),
                            "上移自定义透视顺序",
                            !can_move_up,
                            false,
                        )
                    }) {
                        row_action = Some(PerspectiveUiAction::MovePerspectiveUp(item.id));
                    }

                    if ui.key(("persp_down", item.id), |ui| {
                        mini_outline_action_button(
                            ui,
                            palette,
                            IconName::ArrowDown,
                            &format!("下移透视：{}", item.title),
                            "下移自定义透视顺序",
                            !can_move_down,
                            false,
                        )
                    }) {
                        row_action = Some(PerspectiveUiAction::MovePerspectiveDown(item.id));
                    }

                    if ui.key(("persp_edit", item.id), |ui| {
                        mini_outline_action_button(
                            ui,
                            palette,
                            IconName::Edit,
                            &format!("编辑透视：{}", item.title),
                            "编辑此透视的过滤规则、分组与排序",
                            false,
                            false,
                        )
                    }) {
                        row_action = Some(PerspectiveUiAction::OpenEditEditor(item.id));
                    }

                    if ui.key(("persp_del", item.id), |ui| {
                        mini_outline_action_button(
                            ui,
                            palette,
                            IconName::Trash,
                            &format!("删除透视：{}", item.title),
                            "删除此自定义透视",
                            false,
                            true,
                        )
                    }) {
                        row_action = Some(PerspectiveUiAction::DeletePerspective(item.id));
                    }
                });
                btns_resp
            })
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    if row_action.is_none() && resp.clicked() {
        row_action = Some(PerspectiveUiAction::SelectPerspective(item.id));
    }
    (row_action, resp, btns_resp)
}

fn outline_count_pill(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    count: usize,
    selected: bool,
) {
    let text = if count > 999 {
        "999+".to_string()
    } else {
        count.to_string()
    };
    ui.row()
        .px(6)
        .py(1)
        .bg(if selected {
            accent.alpha(if palette.is_dark { 0.28 } else { 0.18 })
        } else {
            palette.outline_badge_bg
        })
        .rounded(999)
        .children(|ui| {
            ui.text(&text)
                .text_size(10)
                .when(selected, |t| t.font_semibold())
                .text_color(if selected { accent } else { palette.text_muted });
        });
}

fn mini_outline_action_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    aria_label: &str,
    tooltip: &str,
    disabled: bool,
    danger: bool,
) -> bool {
    const SIZE: f32 = 20.0;
    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .rounded(4)
        .paint(|p| {
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let bg: Option<Color> = if pressed {
                Some(if danger {
                    palette.overdue.alpha(0.22)
                } else {
                    palette.toolbar_pressed
                })
            } else if hovered {
                Some(if danger {
                    palette.overdue.alpha(0.14)
                } else {
                    palette.toolbar_hover
                })
            } else {
                None
            };
            if let Some(fill) = bg {
                p.rounded(Rect::new(0.0, 0.0, SIZE, SIZE), 4.0, fill);
            }
            let color = if disabled {
                palette.toolbar_icon_muted
            } else if danger && (hovered || pressed) {
                palette.overdue
            } else {
                palette.text_secondary
            };
            p.icon(icon, Rect::new(4.0, 4.0, 12.0, 12.0), color);
        });
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

fn render_outline_quick_presets_section(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    actions: &mut Vec<PerspectiveUiAction>,
) {
    ui.column()
        .w_fill()
        .px(6)
        .py(8)
        .gap(6)
        .bg(palette
            .stage_bg
            .alpha(if palette.is_dark { 0.35 } else { 0.7 }))
        .border(1, palette.outline_divider)
        .rounded(8)
        .children(|ui| {
            ui.text("还没有自定义透视")
                .text_size(12)
                .font_semibold()
                .text_color(palette.text_primary);
            ui.text("点击下方常用模板一键创建，或点击顶部「新建透视」自由组合规则：")
                .text_size(11)
                .text_color(palette.text_muted);

            for preset in PerspectivePresetKind::QUICK_STARTERS {
                ui.key(("persp_preset", preset), |ui| {
                    let (_, resp) = ui
                        .column()
                        .w_fill()
                        .px(8)
                        .py(6)
                        .gap(2)
                        .rounded(6)
                        .bg(palette.outline_bg)
                        .border(1, palette.outline_divider)
                        .hover(|h| h.bg(palette.outline_hover))
                        .children_with_response(|ui| {
                            ui.row().w_fill().gap(5).items_center().children(|ui| {
                                ui.text(preset.icon()).text_size(12).text_color(accent);
                                ui.text(preset.title())
                                    .text_size(12)
                                    .font_medium()
                                    .text_color(palette.text_primary)
                                    .w_fill()
                                    .truncate();
                                ui.icon(IconName::Plus).size(12).text_color(accent);
                            });
                            ui.text(preset.description())
                                .text_size(10)
                                .text_color(palette.text_muted)
                                .truncate();
                        });

                    if resp.hovered() {
                        ui.set_cursor(CursorIcon::Pointer);
                    }
                    ui.tooltip(&resp, format!("一键创建「{}」透视", preset.title()));
                    if resp.clicked() {
                        actions.push(PerspectiveUiAction::CreateFromPreset(preset));
                    }
                });
            }
        });
}

// ===========================================================================
// 2. Perspective Main Stage & O(log G) Virtualized Grouped List
// ===========================================================================

/// Computed viewport slice for the virtualized grouped perspective list.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct PerspectiveVirtualSlice {
    pub start_idx: usize,
    pub end_idx: usize,
    pub top_spacer_h: f32,
    pub bottom_spacer_h: f32,
    pub total_height: f32,
    pub total_rows: usize,
}

#[derive(Debug, Clone)]
struct GroupSpan {
    group_index: usize,
    first_flat_row: usize,
    row_count: usize,
    top_y: f32,
    height: f32,
    /// Indices of selected tasks within this group (`0` or `1` in normal evaluation).
    selected_positions: Vec<usize>,
    collapsed: bool,
}

impl GroupSpan {
    fn row_offset_y(
        &self,
        local_row: usize,
        header_h: f32,
        unselected_h: f32,
        selected_h: f32,
    ) -> f32 {
        if local_row == 0 {
            return 0.0;
        }
        let task_rows_before = local_row - 1;
        let selected_before = self
            .selected_positions
            .partition_point(|&pos| pos < task_rows_before);
        header_h
            + (task_rows_before - selected_before) as f32 * unselected_h
            + selected_before as f32 * selected_h
    }

    fn local_row_at_y(
        &self,
        local_y: f32,
        header_h: f32,
        unselected_h: f32,
        selected_h: f32,
    ) -> usize {
        if self.row_count <= 1 || local_y < header_h {
            return 0;
        }
        let task_y = local_y - header_h;
        let task_count = self.row_count - 1;
        let task_idx = if self.selected_positions.is_empty() {
            (task_y / unselected_h).floor() as usize
        } else if self.selected_positions.len() == 1 {
            let sel = self.selected_positions[0];
            let sel_top = sel as f32 * unselected_h;
            let sel_bottom = sel_top + selected_h;
            if task_y < sel_top {
                (task_y / unselected_h).floor() as usize
            } else if task_y < sel_bottom {
                sel
            } else {
                sel + 1 + ((task_y - sel_bottom) / unselected_h).floor() as usize
            }
        } else {
            // General binary search fallback if a custom caller passes duplicate task IDs in one group.
            let mut lo = 0usize;
            let mut hi = task_count;
            while lo < hi {
                let mid = lo + (hi - lo) / 2;
                let top = self.row_offset_y(mid + 1, header_h, unselected_h, selected_h) - header_h;
                let row_h = if self.selected_positions.binary_search(&mid).is_ok() {
                    selected_h
                } else {
                    unselected_h
                };
                if top + row_h <= task_y {
                    lo = mid + 1;
                } else {
                    hi = mid;
                }
            }
            lo
        };
        1 + task_idx.min(task_count.saturating_sub(1))
    }
}

struct GroupedVirtualIndex {
    spans: Vec<GroupSpan>,
    total_rows: usize,
    total_height: f32,
    header_h: f32,
    unselected_h: f32,
    selected_h: f32,
}

impl GroupedVirtualIndex {
    fn build(
        groups: &[PerspectiveGroupView],
        collapsed_groups: &HashSet<String>,
        selected_task_id: Option<Uuid>,
        header_h: f32,
        unselected_h: f32,
        selected_h: f32,
    ) -> Self {
        let header_h = header_h.max(20.0);
        let unselected_h = unselected_h.max(20.0);
        let selected_h = selected_h.max(unselected_h);

        let mut spans = Vec::with_capacity(groups.len());
        let mut flat_cursor = 0usize;
        let mut y_cursor = 0.0f32;

        for (group_index, group) in groups.iter().enumerate() {
            let collapsed = collapsed_groups.contains(&group.group_id);
            let (row_count, selected_positions, height) = if collapsed {
                (1usize, Vec::new(), header_h)
            } else {
                let selected_positions: Vec<usize> = match selected_task_id {
                    Some(sel_id) => group
                        .tasks
                        .iter()
                        .enumerate()
                        .filter_map(|(i, row)| (row.task_id == sel_id).then_some(i))
                        .collect(),
                    None => Vec::new(),
                };
                let task_count = group.tasks.len();
                let sel_count = selected_positions.len();
                let h = header_h
                    + (task_count - sel_count) as f32 * unselected_h
                    + sel_count as f32 * selected_h;
                (1 + task_count, selected_positions, h)
            };

            spans.push(GroupSpan {
                group_index,
                first_flat_row: flat_cursor,
                row_count,
                top_y: y_cursor,
                height,
                selected_positions,
                collapsed,
            });
            flat_cursor += row_count;
            y_cursor += height;
        }

        Self {
            spans,
            total_rows: flat_cursor,
            total_height: y_cursor,
            header_h,
            unselected_h,
            selected_h,
        }
    }

    fn row_top_y(&self, flat_idx: usize) -> f32 {
        if flat_idx == 0 || self.spans.is_empty() {
            return 0.0;
        }
        if flat_idx >= self.total_rows {
            return self.total_height;
        }
        let span_idx = self
            .spans
            .partition_point(|s| s.first_flat_row <= flat_idx)
            .saturating_sub(1);
        let span = &self.spans[span_idx];
        let local_row = flat_idx - span.first_flat_row;
        span.top_y + span.row_offset_y(local_row, self.header_h, self.unselected_h, self.selected_h)
    }

    fn flat_index_at_y(&self, y: f32) -> usize {
        if self.total_rows == 0 || y <= 0.0 {
            return 0;
        }
        if y >= self.total_height {
            return self.total_rows - 1;
        }
        let span_idx = self
            .spans
            .partition_point(|s| s.top_y + s.height <= y)
            .min(self.spans.len() - 1);
        let span = &self.spans[span_idx];
        let local_y = (y - span.top_y).max(0.0);
        let local_row =
            span.local_row_at_y(local_y, self.header_h, self.unselected_h, self.selected_h);
        (span.first_flat_row + local_row).min(self.total_rows - 1)
    }

    fn compute_slice(
        &self,
        scroll_y: f32,
        viewport_h: f32,
        overscan: usize,
    ) -> PerspectiveVirtualSlice {
        if self.total_rows == 0 {
            return PerspectiveVirtualSlice {
                start_idx: 0,
                end_idx: 0,
                top_spacer_h: 0.0,
                bottom_spacer_h: 0.0,
                total_height: 0.0,
                total_rows: 0,
            };
        }
        let viewport_h = viewport_h.max(self.unselected_h);
        let max_scroll = (self.total_height - viewport_h).max(0.0);
        let vis_start = scroll_y.clamp(0.0, max_scroll);
        let vis_end = (vis_start + viewport_h).min(self.total_height);

        let first_vis = self.flat_index_at_y(vis_start);
        let last_vis = if vis_end <= vis_start {
            first_vis
        } else {
            self.flat_index_at_y((vis_end - 0.5).max(0.0))
        };

        let start_idx = first_vis.saturating_sub(overscan);
        let end_idx = (last_vis + 1 + overscan).min(self.total_rows);
        let top_spacer_h = self.row_top_y(start_idx);
        let end_y = self.row_top_y(end_idx);
        let bottom_spacer_h = (self.total_height - end_y).max(0.0);

        PerspectiveVirtualSlice {
            start_idx,
            end_idx,
            top_spacer_h,
            bottom_spacer_h,
            total_height: self.total_height,
            total_rows: self.total_rows,
        }
    }

    /// Resolves a flat row index in `[0..total_rows)` into `(group_index, local_row_in_group)`
    /// where `local_row == 0` is the group header and `local_row >= 1` is task `local_row - 1`.
    fn resolve(&self, flat_idx: usize) -> Option<(usize, usize, bool)> {
        if flat_idx >= self.total_rows || self.spans.is_empty() {
            return None;
        }
        let span_idx = self
            .spans
            .partition_point(|s| s.first_flat_row <= flat_idx)
            .saturating_sub(1);
        let span = &self.spans[span_idx];
        Some((
            span.group_index,
            flat_idx - span.first_flat_row,
            span.collapsed,
        ))
    }
}

/// Computes the visible virtual window `[start_idx..end_idx)` and exact top/bottom spacer heights
/// for `groups` without allocating a full flat row vector.
#[allow(clippy::too_many_arguments)]
pub fn compute_perspective_virtual_slice(
    groups: &[PerspectiveGroupView],
    collapsed_groups: &HashSet<String>,
    selected_task_id: Option<Uuid>,
    scroll_offset_px: f32,
    viewport_h: f32,
    header_h: f32,
    unselected_h: f32,
    selected_h: f32,
    overscan: usize,
) -> PerspectiveVirtualSlice {
    let index = GroupedVirtualIndex::build(
        groups,
        collapsed_groups,
        selected_task_id,
        header_h,
        unselected_h,
        selected_h,
    );
    index.compute_slice(scroll_offset_px, viewport_h, overscan)
}

/// Renders the Perspective main stage with themed header, human-readable rule/grouping/sorting
/// summary bar, quick actions, and a viewport-virtualized collapsible grouped task list.
pub fn render_perspective_stage(
    ui: &mut Ui<'_>,
    model: &PerspectiveUiModel,
    state: &mut PerspectiveUiState,
) -> Vec<PerspectiveUiAction> {
    render_perspective_stage_with_appear(ui, model, state, None, None)
}

/// Renders the Perspective main stage while optionally playing [`AppearTracker`] 220 ms entrance
/// animations for newly created tasks and detecting right-click context menu triggers (`OPT-03`).
pub(crate) fn render_perspective_stage_with_appear(
    ui: &mut Ui<'_>,
    model: &PerspectiveUiModel,
    state: &mut PerspectiveUiState,
    appear: Option<&mut AppearTracker>,
    context_menu: Option<&ContextMenuState>,
) -> Vec<PerspectiveUiAction> {
    let theme = ui.theme();
    let palette = Palette::from_theme(&theme);
    let accent = if model.active_selection.is_built_in() {
        built_in_today_accent(palette.is_dark)
    } else {
        perspective_accent(palette.is_dark)
    };
    let mut actions = Vec::new();

    if state.last_selection != Some(model.active_selection) {
        if state.last_selection.is_some() {
            state.reset_scroll();
            state.expand_all_groups();
        }
        state.last_selection = Some(model.active_selection);
    }

    ui.column().fill().bg(palette.stage_bg).children(|ui| {
        // 1. Perspective header + counts + quick actions + rule/layout summary strip
        render_perspective_header(ui, &palette, accent, model, state, &mut actions);

        ui.container(Style::default().w_fill().h(1).bg(palette.row_divider));

        // 2. Virtualized grouped task list (or friendly empty state)
        render_perspective_grouped_list(
            ui,
            &palette,
            accent,
            model,
            state,
            appear,
            context_menu,
            &mut actions,
        );
    });

    actions
}

fn render_perspective_header(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &PerspectiveUiModel,
    state: &mut PerspectiveUiState,
    actions: &mut Vec<PerspectiveUiAction>,
) {
    let is_built_in = model.active_selection.is_built_in();
    let counts_subtitle = if model.total_matched_tasks == 0 {
        "0 项匹配任务".to_string()
    } else if model.groups.len() <= 1 {
        format!("{} 项匹配任务", model.total_matched_tasks)
    } else {
        format!(
            "{} 项匹配任务 · {} 个分组",
            model.total_matched_tasks,
            model.groups.len()
        )
    };
    let all_collapsed = !model.groups.is_empty()
        && model
            .groups
            .iter()
            .all(|g| state.is_group_collapsed(&g.group_id));
    let any_collapsed = model
        .groups
        .iter()
        .any(|g| state.is_group_collapsed(&g.group_id));

    ui.column()
        .w_fill()
        .px(24)
        .pt(16)
        .pb(12)
        .gap(10)
        .children(|ui| {
            // Title row + quick action controls
            ui.row().w_fill().gap(12).items_center().children(|ui| {
                ui.column().w_fill().gap(3).children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        if let Some(icon_text) = model
                            .active_icon
                            .as_deref()
                            .filter(|s| !s.trim().is_empty())
                        {
                            ui.text(icon_text).text_size(20).text_color(accent);
                        } else if is_built_in {
                            ui.icon(IconName::CalendarCheck).size(20).text_color(accent);
                        } else {
                            ui.icon(IconName::Layers).size(20).text_color(accent);
                        }

                        ui.text(&model.active_title)
                            .text_size(24)
                            .font_bold()
                            .text_color(accent)
                            .truncate();

                        if is_built_in {
                            ui.row()
                                .px(7)
                                .py(2)
                                .bg(accent.alpha(if palette.is_dark { 0.22 } else { 0.12 }))
                                .border(1, accent.alpha(0.35))
                                .rounded(999)
                                .children(|ui| {
                                    ui.text("内置透视")
                                        .text_size(10)
                                        .font_semibold()
                                        .text_color(accent);
                                });
                        }
                    });

                    ui.text(&counts_subtitle)
                        .text_size(12)
                        .text_color(palette.text_muted)
                        .truncate();
                });

                // Right-aligned quick actions
                ui.row().gap(6).items_center().children(|ui| {
                    if !model.groups.is_empty() {
                        if any_collapsed
                            && ui
                                .button("全部展开")
                                .ghost()
                                .small()
                                .aria_label("展开全部透视分组")
                                .clicked()
                        {
                            state.expand_all_groups();
                            actions.push(PerspectiveUiAction::ExpandAllGroups);
                        }
                        if !all_collapsed
                            && ui
                                .button("全部折叠")
                                .ghost()
                                .small()
                                .aria_label("折叠全部透视分组")
                                .clicked()
                        {
                            state.collapse_all_groups(
                                model.groups.iter().map(|g| g.group_id.clone()),
                            );
                            actions.push(PerspectiveUiAction::CollapseAllGroups);
                        }
                    }

                    match model.active_selection {
                        PerspectiveSelection::Custom(id) => {
                            if render_stage_accent_button(
                                ui,
                                palette,
                                accent,
                                IconName::Edit,
                                "编辑规则",
                                "编辑当前透视规则",
                                "打开规则编辑器调整过滤条件、分组与排序",
                                98.0,
                            ) {
                                actions.push(PerspectiveUiAction::OpenEditEditor(id));
                            }
                        }
                        PerspectiveSelection::BuiltInTodayDoable => {
                            if render_stage_accent_button(
                                ui,
                                palette,
                                accent,
                                IconName::Plus,
                                "以此为模板新建透视",
                                "以今天可做为模板新建透视",
                                "基于「今天可做」规则创建一个可自由编辑的自定义透视",
                                156.0,
                            ) {
                                actions.push(PerspectiveUiAction::CreateFromPreset(
                                    PerspectivePresetKind::DoableTodayCopy,
                                ));
                            }
                        }
                    }
                });
            });

            // Human-readable rule + grouping + sorting summary strip
            ui.row()
                .w_fill()
                .px(10)
                .py(6)
                .gap(8)
                .items_center()
                .bg(accent.alpha(if palette.is_dark { 0.14 } else { 0.07 }))
                .border(1, accent.alpha(if palette.is_dark { 0.28 } else { 0.20 }))
                .rounded(8)
                .children(|ui| {
                    ui.icon(IconName::Filter).size(13).text_color(accent);
                    ui.text(&model.rule_summary)
                        .text_size(12)
                        .font_medium()
                        .text_color(palette.text_primary)
                        .w_fill()
                        .truncate();

                    ui.row()
                        .px(7)
                        .py(2)
                        .bg(palette
                            .stage_bg
                            .alpha(if palette.is_dark { 0.55 } else { 0.85 }))
                        .border(1, palette.inspector_border)
                        .rounded(999)
                        .children(|ui| {
                            ui.text(&model.layout_summary)
                                .text_size(11)
                                .font_medium()
                                .text_color(palette.text_secondary);
                        });
                });
        });
}

#[allow(clippy::too_many_arguments)]
fn render_stage_accent_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    icon: IconName,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    width: f32,
) -> bool {
    const H: f32 = 28.0;
    let resp = focusable_button_canvas(ui, width, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .rounded(7)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let bg = if pressed {
                palette
                    .stage_bg
                    .mix(accent, if palette.is_dark { 0.34 } else { 0.22 })
            } else if hovered {
                palette
                    .stage_bg
                    .mix(accent, if palette.is_dark { 0.26 } else { 0.16 })
            } else {
                palette
                    .stage_bg
                    .mix(accent, if palette.is_dark { 0.18 } else { 0.10 })
            };
            p.rounded(
                Rect::new(0.0, 0.0, width, H),
                7.0,
                palette.stage_bg.mix(accent, 0.38),
            );
            p.rounded(Rect::new(1.0, 1.0, width - 2.0, H - 2.0), 6.0, bg);

            let font = Font::ui(12.0).weight(FontWeight::MEDIUM);
            let tw = p.measure(font, label);
            let total_w = 13.0 + 5.0 + tw;
            let start_x = ((width - total_w) / 2.0).max(6.0);
            p.icon(
                icon,
                Rect::new(start_x, (H - 13.0) / 2.0, 13.0, 13.0),
                accent,
            );
            p.text(font, (start_x + 18.0, (H - 14.0) / 2.0), label, accent);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

#[allow(clippy::too_many_arguments)]
fn render_perspective_grouped_list(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &PerspectiveUiModel,
    state: &mut PerspectiveUiState,
    mut appear: Option<&mut AppearTracker>,
    context_menu: Option<&ContextMenuState>,
    actions: &mut Vec<PerspectiveUiAction>,
) {
    if model.groups.is_empty() {
        state.last_total_rows = 0;
        state.last_rendered_range = 0..0;
        render_perspective_empty_state(ui, palette, accent, model, actions);
        return;
    }

    let (_, window_h) = ui.window_size();
    let prev_viewport = state.viewport_rect;
    let prev_content = state.content_rect;
    let viewport_h = if prev_viewport.h > 1.0 {
        prev_viewport.h
    } else {
        (window_h - 140.0).max(240.0)
    };
    let pointer_in_viewport = ui
        .pointer()
        .is_some_and(|(px, py)| prev_viewport.h > 1.0 && prev_viewport.contains(px, py));
    let wheel_dy = if pointer_in_viewport {
        ui.input().scroll
    } else {
        0.0
    };

    let virtual_index = GroupedVirtualIndex::build(
        &model.groups,
        &state.collapsed_groups,
        model.selected_task_id,
        state.header_slot_h.max(28.0),
        state.unselected_row_h.max(36.0),
        state.selected_row_h.max(64.0),
    );
    state.last_total_rows = virtual_index.total_rows;

    let mut measured_header_h: Option<f32> = None;
    let mut measured_unselected_h: Option<f32> = None;
    let mut measured_selected_h: Option<f32> = None;
    let mut rendered_range = 0..0;
    let mut toggled_groups: Vec<String> = Vec::new();

    let (content_rect, viewport_resp) = ui.column().fill().children_with_response(|ui| {
        ui.key(
            (
                "perspective_stage_scroll",
                model.active_selection,
                state.scroll_epoch,
            ),
            |ui| {
                let (content_rect, _scroll_resp) =
                    ui.scroll().fill().children_with_response(|ui| {
                        // Live scroll probe matching Fovea's zero-blank-frame virtualized lists.
                        let (_, anchor_resp) =
                            ui.column().w_fill().h(0).children_with_response(|_| {});
                        let anchor_rect = anchor_resp.rect();
                        let raw_scroll_y = if prev_viewport.h > 1.0 && anchor_rect.w > 0.0 {
                            (prev_viewport.y - anchor_rect.y).max(0.0)
                        } else if prev_viewport.h > 1.0 && prev_content.h > 1.0 {
                            (prev_viewport.y - prev_content.y).max(0.0)
                        } else {
                            0.0
                        };
                        state.last_scroll_y = raw_scroll_y;

                        let effective_scroll_y = (raw_scroll_y + wheel_dy).max(0.0);
                        let slice = virtual_index.compute_slice(
                            effective_scroll_y,
                            viewport_h,
                            VIRTUAL_OVERSCAN_ROWS,
                        );
                        rendered_range = slice.start_idx..slice.end_idx;

                        let (_, content_resp) = ui
                            .column()
                            .w_fill()
                            .px(16)
                            .pt(4)
                            .pb(24)
                            .children_with_response(|ui| {
                                if slice.top_spacer_h > 0.0 {
                                    ui.container(Style::default().w_fill().h(slice.top_spacer_h));
                                }

                                for flat_idx in slice.start_idx..slice.end_idx {
                                    let Some((group_index, local_row, collapsed)) =
                                        virtual_index.resolve(flat_idx)
                                    else {
                                        continue;
                                    };
                                    let group = &model.groups[group_index];

                                    if local_row == 0 {
                                        let resp = ui.key(
                                            ("perspective_group_hdr", &group.group_id),
                                            |ui| {
                                                let (toggled, hdr_resp) = render_group_header(
                                                    ui, palette, accent, group, collapsed,
                                                );
                                                if toggled {
                                                    toggled_groups.push(group.group_id.clone());
                                                }
                                                hdr_resp
                                            },
                                        );
                                        let h = resp.rect().h;
                                        if h.is_finite() && (24.0..=80.0).contains(&h) {
                                            measured_header_h = Some(h);
                                        }
                                    } else {
                                        let row_in_group = local_row - 1;
                                        let row = &group.tasks[row_in_group];
                                        let selected = model.selected_task_id == Some(row.task_id);
                                        let next_row = group.tasks.get(row_in_group + 1);
                                        let next_is_task = next_row.is_some();
                                        let next_is_selected = next_row.is_some_and(|n| {
                                            model.selected_task_id == Some(n.task_id)
                                        });
                                        let appear_progress =
                                            appear.as_deref_mut().map_or(1.0, |tracker| {
                                                tracker.progress(ui, AppearEntity::Task(row.task_id))
                                            });
                                        let spec = if selected {
                                            AppearSpec::TASK_SELECTED
                                        } else {
                                            AppearSpec::TASK_UNSELECTED
                                        };

                                        // Key combines group_id + row_in_group + task_id so a task
                                        // appearing in multiple tag groups gets completely distinct
                                        // CPUI & AccessKit node IDs for every control.
                                        let resp = ui.key(
                                            (
                                                "perspective_task_row",
                                                &group.group_id,
                                                row_in_group,
                                                row.task_id,
                                            ),
                                            |ui| {
                                                appear_reveal(
                                                    ui,
                                                    appear_progress,
                                                    spec,
                                                    |ui, _anim| {
                                                        let (_, slot_resp) = ui
                                                            .column()
                                                            .w_fill()
                                                            .children_with_response(|ui| {
                                                                render_perspective_task_row(
                                                                    ui,
                                                                    palette,
                                                                    accent,
                                                                    &group.group_id,
                                                                    row_in_group,
                                                                    row,
                                                                    selected,
                                                                    model.now_local,
                                                                    context_menu,
                                                                    actions,
                                                                );
                                                                if !selected
                                                                    && next_is_task
                                                                    && !next_is_selected
                                                                {
                                                                    ui.row()
                                                                        .w_fill()
                                                                        .px(14)
                                                                        .children(|ui| {
                                                                            ui.container(
                                                                                Style::default()
                                                                                    .w_fill()
                                                                                    .h(1)
                                                                                    .bg(palette
                                                                                        .row_divider),
                                                                            );
                                                                        });
                                                                } else if next_is_task {
                                                                    ui.container(
                                                                        Style::default()
                                                                            .w_fill()
                                                                            .h(3),
                                                                    );
                                                                }
                                                            });
                                                        let h = slot_resp.rect().h;
                                                        (slot_resp, h)
                                                    },
                                                )
                                            },
                                        );
                                        let h = resp.rect().h;
                                        if h.is_finite() && h > 10.0 {
                                            if selected && (54.0..=260.0).contains(&h) {
                                                measured_selected_h = Some(h);
                                            } else if !selected && (24.0..=140.0).contains(&h) {
                                                measured_unselected_h = Some(h);
                                            }
                                        }
                                    }
                                }

                                if slice.bottom_spacer_h > 0.0 {
                                    ui.container(
                                        Style::default().w_fill().h(slice.bottom_spacer_h),
                                    );
                                }
                            });
                        content_resp.rect()
                    });
                content_rect
            },
        )
    });

    for group_id in toggled_groups {
        state.toggle_group_collapsed(&group_id);
        actions.push(PerspectiveUiAction::ToggleGroupCollapsed(group_id));
    }

    state.viewport_rect = viewport_resp.rect();
    state.content_rect = content_rect;
    state.last_rendered_range = rendered_range;
    if let Some(h) = measured_header_h
        && (h - state.header_slot_h).abs() > 1.0
    {
        state.header_slot_h = h;
    }
    if let Some(h) = measured_unselected_h
        && (h - state.unselected_row_h).abs() > 1.0
    {
        state.unselected_row_h = h;
    }
    if let Some(h) = measured_selected_h
        && (h - state.selected_row_h).abs() > 1.0
    {
        state.selected_row_h = h;
    }
}

fn group_accent_color(
    palette: &Palette,
    default_accent: Color,
    key: &PerspectiveGroupKey,
) -> Color {
    match key {
        PerspectiveGroupKey::Due(DateBucket::Past) => palette.overdue,
        PerspectiveGroupKey::Due(DateBucket::Today) => default_accent,
        PerspectiveGroupKey::Planned(_) => {
            if palette.is_dark {
                Color::hex(0x38BDF8)
            } else {
                Color::hex(0x0284C7)
            }
        }
        PerspectiveGroupKey::Flagged(true) => palette.flag_active,
        PerspectiveGroupKey::Status(TaskAvailability::Blocked) => palette.text_muted,
        PerspectiveGroupKey::Status(TaskAvailability::Completed) => palette.status_completed,
        PerspectiveGroupKey::Status(TaskAvailability::Dropped) => palette.status_dropped,
        _ => default_accent,
    }
}

fn render_group_header(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    group: &PerspectiveGroupView,
    collapsed: bool,
) -> (bool, Response) {
    let header_color = group_accent_color(palette, accent, &group.key);
    let aria = format!("折叠或展开分组：{}", group.title);
    let count_text = format!("{} 项", group.tasks.len());

    let (chevron_clicked, resp) = ui
        .row()
        .w_fill()
        .px(10)
        .pt(10)
        .pb(6)
        .gap(6)
        .items_center()
        .rounded(6)
        .hover(|h| h.bg(palette.row_hover))
        .children_with_response(|ui| {
            let chev = ui.key(("perspective_group_chev", &group.group_id), |ui| {
                chevron_toggle_button(ui, palette, collapsed, &aria)
            });

            ui.text(&group.title)
                .text_size(13)
                .font_bold()
                .text_color(header_color)
                .truncate();

            ui.text(&count_text)
                .text_size(11)
                .font_medium()
                .text_color(palette.text_muted);

            ui.spacer();
            chev
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &resp,
        if collapsed {
            format!(
                "点击展开「{}」（{} 项任务）",
                group.title,
                group.tasks.len()
            )
        } else {
            format!("点击折叠「{}」", group.title)
        },
    );
    (chevron_clicked || resp.clicked(), resp)
}

#[allow(clippy::too_many_arguments)]
fn render_perspective_task_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    group_id: &str,
    row_in_group: usize,
    row: &PerspectiveTaskRow,
    selected: bool,
    now_local: NaiveDateTime,
    context_menu: Option<&ContextMenuState>,
    actions: &mut Vec<PerspectiveUiAction>,
) {
    let is_closed = row.lifecycle_status.is_closed();
    let is_blocked = !is_closed && row.availability == TaskAvailability::Blocked;
    let has_note = first_note_line(row.note.as_deref()).is_some();
    let ref_year = now_local.year();
    let mut row_action: Option<PerspectiveUiAction> = None;

    if selected {
        let (bubble_clicked, card_resp) = ui.key(
            ("persp_selected_card", group_id, row_in_group, row.task_id),
            |ui| {
                ui.column()
                    .w_fill()
                    .px(14)
                    .py(10)
                    .gap(6)
                    .bg(palette.selected_card_bg)
                    .rounded(10)
                    .children_with_response(|ui| {
                        let mut bubble = false;

                        // Row 1: completion circle, title, availability badge, note indicator, flag
                        ui.row().w_fill().gap(10).items_center().children(|ui| {
                            if ui.key(
                                ("persp_complete", group_id, row_in_group, row.task_id),
                                |ui| {
                                    completion_circle_button_with_spec(
                                        ui,
                                        (group_id, row_in_group, row.task_id),
                                        &row.title,
                                        row.status_circle_spec(),
                                        palette,
                                    )
                                    .0
                                },
                            ) {
                                row_action =
                                    Some(PerspectiveUiAction::ToggleTaskComplete(row.task_id));
                            }

                            ui.text(&row.title)
                                .text_size(14)
                                .font_medium()
                                .text_color(if is_closed {
                                    palette.selected_meta_fg
                                } else {
                                    palette.selected_card_fg
                                })
                                .w_fill()
                                .truncate();

                            render_availability_badge(ui, palette, accent, row);

                            if !row.flagged && row.inherited_flagged {
                                bubble |= inherited_flag_chip(
                                    ui,
                                    palette,
                                    true,
                                    row.flag_inheritance_source,
                                );
                            }

                            if has_note
                                && ui.key(
                                    ("persp_note_icon", group_id, row_in_group, row.task_id),
                                    |ui| note_indicator_icon(ui, palette, true, true),
                                )
                            {
                                bubble = true;
                            }

                            if ui.key(("persp_flag", group_id, row_in_group, row.task_id), |ui| {
                                perspective_flag_button(ui, palette, row)
                            }) {
                                row_action = Some(PerspectiveUiAction::ToggleTaskFlag(row.task_id));
                            }
                        });

                        // Row 2: inline project path, tag capsules, defer/due, estimate, repeat
                        ui.flow()
                            .w_fill()
                            .pl(32)
                            .gap_x(8)
                            .gap_y(4)
                            .items_center()
                            .children(|ui| {
                                let proj_label = row.project_path.as_deref().unwrap_or("收件箱");
                                let proj_color = if row.project_path.is_some() {
                                    palette.selected_meta_fg
                                } else {
                                    palette.selected_placeholder_fg
                                };
                                bubble |= meta_inline_item(
                                    ui,
                                    IconName::Folders,
                                    proj_label,
                                    proj_color,
                                    false,
                                );

                                for tag in row.tag_titles.iter().take(4) {
                                    render_tag_capsule(ui, palette, tag, true);
                                }
                                if row.tag_titles.len() > 4 {
                                    render_tag_capsule(
                                        ui,
                                        palette,
                                        &format!("+{}", row.tag_titles.len() - 4),
                                        true,
                                    );
                                }

                                if let Some(defer) = &row.effective_defer_at {
                                    let label = format!(
                                        "推迟 {}",
                                        format_compact_schedule(defer, "00:00", ref_year)
                                    );
                                    bubble |= meta_inline_item(
                                        ui,
                                        IconName::Clock,
                                        &label,
                                        palette.selected_meta_fg,
                                        false,
                                    );
                                }

                                if let Some(planned) = &row.effective_planned_at {
                                    let label = format!(
                                        "计划 {}",
                                        format_compact_schedule(planned, "00:00", ref_year)
                                    );
                                    let planned_color = if palette.is_dark {
                                        Color::hex(0x38BDF8)
                                    } else {
                                        Color::hex(0x0284C7)
                                    };
                                    bubble |= meta_inline_item(
                                        ui,
                                        IconName::Calendar,
                                        &label,
                                        planned_color,
                                        false,
                                    );
                                }

                                if let Some(due) = &row.effective_due_at {
                                    let compact = format_compact_schedule(due, "23:59", ref_year);
                                    if !is_closed && row.urgency == TaskUrgency::DueSoon {
                                        bubble |= due_soon_schedule_chip(
                                            ui, palette, &compact, true, true,
                                        );
                                    } else {
                                        let label = format!("截止 {compact}");
                                        let color = match row.urgency {
                                            TaskUrgency::Overdue => palette.overdue,
                                            TaskUrgency::DueSoon => palette.due_soon,
                                            TaskUrgency::None => palette.selected_meta_fg,
                                        };
                                        bubble |= meta_inline_item(
                                            ui,
                                            IconName::Calendar,
                                            &label,
                                            color,
                                            row.urgency != TaskUrgency::None,
                                        );
                                    }
                                }

                                if let Some(mins) = row.estimated_minutes {
                                    bubble |= meta_inline_item(
                                        ui,
                                        IconName::Timer,
                                        &format_duration_short(mins),
                                        palette.selected_meta_fg,
                                        false,
                                    );
                                }

                                if let Some(repeat_rule) = &row.repeat_rule {
                                    let spec = RepeatRuleSpec::from_core_rule(repeat_rule);
                                    let chip = format_repeat_chip_label(&spec);
                                    bubble |= meta_inline_item(
                                        ui,
                                        IconName::Repeat,
                                        &chip,
                                        accent,
                                        false,
                                    );
                                }
                            });

                        // Row 3: note preview line
                        if let Some(preview) = first_note_line(row.note.as_deref()) {
                            ui.row().w_fill().pl(32).children(|ui| {
                                ui.text(preview)
                                    .text_size(12)
                                    .text_color(palette.selected_meta_fg)
                                    .truncate();
                            });
                        }

                        bubble
                    })
            },
        );

        if let Some(cm) = context_menu
            && let Some(anchor) = context_menu_trigger_point(ui, &card_resp, cm, false)
        {
            row_action = Some(PerspectiveUiAction::ContextMenuTask {
                task_id: row.task_id,
                anchor,
            });
        } else if row_action.is_none() && (card_resp.clicked() || bubble_clicked) {
            row_action = Some(PerspectiveUiAction::SelectTask(row.task_id));
        }
    } else {
        let has_secondary_meta = row.project_path.is_some()
            || !row.tag_titles.is_empty()
            || row.effective_defer_at.is_some()
            || row.effective_due_at.is_some()
            || row.estimated_minutes.is_some()
            || row.repeat_rule.is_some();

        let (bubble_clicked, row_resp) = ui.key(
            ("persp_row_body", group_id, row_in_group, row.task_id),
            |ui| {
                ui.column()
                    .w_fill()
                    .px(14)
                    .py(8)
                    .gap(3)
                    .rounded(8)
                    .hover(|s| s.bg(palette.row_hover))
                    .children_with_response(|ui| {
                        let mut bubble = false;

                        // Line 1: completion circle + title + availability badge + flag button
                        ui.row().w_fill().gap(10).items_center().children(|ui| {
                            if ui.key(
                                ("persp_complete", group_id, row_in_group, row.task_id),
                                |ui| {
                                    completion_circle_button_with_spec(
                                        ui,
                                        (group_id, row_in_group, row.task_id),
                                        &row.title,
                                        row.status_circle_spec(),
                                        palette,
                                    )
                                    .0
                                },
                            ) {
                                row_action =
                                    Some(PerspectiveUiAction::ToggleTaskComplete(row.task_id));
                            }

                            ui.text(&row.title)
                                .text_size(14)
                                .text_color(if is_closed || is_blocked {
                                    palette.text_muted
                                } else {
                                    palette.text_primary
                                })
                                .w_fill()
                                .truncate();

                            render_availability_badge(ui, palette, accent, row);

                            if !row.flagged && row.inherited_flagged {
                                bubble |= inherited_flag_chip(
                                    ui,
                                    palette,
                                    false,
                                    row.flag_inheritance_source,
                                );
                            }

                            if ui.key(("persp_flag", group_id, row_in_group, row.task_id), |ui| {
                                perspective_flag_button(ui, palette, row)
                            }) {
                                row_action = Some(PerspectiveUiAction::ToggleTaskFlag(row.task_id));
                            }
                        });

                        // Line 2: compact inline metadata (kept DOM-lean for 5,000-row a11y budget)
                        if has_secondary_meta {
                            ui.row()
                                .w_fill()
                                .pl(32)
                                .gap(8)
                                .items_center()
                                .children(|ui| {
                                    if let Some(proj) = &row.project_path {
                                        ui.text(proj)
                                            .text_size(11)
                                            .text_color(palette.text_muted)
                                            .truncate();
                                    }

                                    if !row.tag_titles.is_empty() {
                                        let visible_tags = if row.tag_titles.len() <= 2 {
                                            row.tag_titles.join(" · ")
                                        } else {
                                            format!(
                                                "{} · {} +{}",
                                                row.tag_titles[0],
                                                row.tag_titles[1],
                                                row.tag_titles.len() - 2
                                            )
                                        };
                                        render_tag_capsule(ui, palette, &visible_tags, false);
                                    }

                                    if let Some(defer) = &row.effective_defer_at {
                                        ui.text(format!(
                                            "推迟 {}",
                                            format_compact_schedule(defer, "00:00", ref_year)
                                        ))
                                        .text_size(11)
                                        .text_color(palette.text_muted);
                                    }

                                    if let Some(planned) = &row.effective_planned_at {
                                        let planned_color = if palette.is_dark {
                                            Color::hex(0x38BDF8)
                                        } else {
                                            Color::hex(0x0284C7)
                                        };
                                        ui.text(format!(
                                            "计划 {}",
                                            format_compact_schedule(planned, "00:00", ref_year)
                                        ))
                                        .text_size(11)
                                        .text_color(planned_color);
                                    }

                                    if let Some(due) = &row.effective_due_at {
                                        let compact =
                                            format_compact_schedule(due, "23:59", ref_year);
                                        if !is_closed && row.urgency == TaskUrgency::DueSoon {
                                            ui.text(format!("即将到期 {compact}"))
                                                .text_size(11)
                                                .font_semibold()
                                                .text_color(palette.due_soon);
                                        } else {
                                            let color = match row.urgency {
                                                TaskUrgency::Overdue => palette.overdue,
                                                TaskUrgency::DueSoon => palette.due_soon,
                                                TaskUrgency::None => palette.text_muted,
                                            };
                                            ui.text(format!("截止 {compact}"))
                                                .text_size(11)
                                                .when(row.urgency != TaskUrgency::None, |t| {
                                                    t.font_semibold()
                                                })
                                                .text_color(color);
                                        }
                                    }

                                    if let Some(mins) = row.estimated_minutes {
                                        ui.text(format_duration_short(mins))
                                            .text_size(11)
                                            .text_color(palette.text_muted);
                                    }

                                    if let Some(repeat_rule) = &row.repeat_rule {
                                        let spec = RepeatRuleSpec::from_core_rule(repeat_rule);
                                        ui.text(format!("↻ {}", format_repeat_chip_label(&spec)))
                                            .text_size(11)
                                            .text_color(accent);
                                    }
                                });
                        }

                        bubble
                    })
            },
        );

        if row_resp.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        if let Some(cm) = context_menu
            && let Some(anchor) = context_menu_trigger_point(ui, &row_resp, cm, false)
        {
            row_action = Some(PerspectiveUiAction::ContextMenuTask {
                task_id: row.task_id,
                anchor,
            });
        } else if row_action.is_none() && (row_resp.clicked() || bubble_clicked) {
            row_action = Some(PerspectiveUiAction::SelectTask(row.task_id));
        }
    }

    if let Some(action) = row_action {
        actions.push(action);
    }
}

fn render_tag_capsule(ui: &mut Ui<'_>, palette: &Palette, text: &str, selected: bool) {
    let tag_accent = if palette.is_dark {
        Color::hex(0xA47FFF)
    } else {
        Color::hex(0x7A5AF8)
    };
    let bg = if selected {
        tag_accent.alpha(if palette.is_dark { 0.24 } else { 0.14 })
    } else {
        tag_accent.alpha(if palette.is_dark { 0.16 } else { 0.09 })
    };
    ui.row().px(6).py(1).bg(bg).rounded(999).children(|ui| {
        ui.text(text).text_size(10).text_color(tag_accent);
    });
}

fn render_availability_badge(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    row: &PerspectiveTaskRow,
) {
    if row.lifecycle_status.is_closed() {
        return;
    }
    if row.is_next_action {
        ui.row()
            .px(6)
            .py(1)
            .bg(accent.alpha(if palette.is_dark { 0.24 } else { 0.12 }))
            .border(1, accent.alpha(0.35))
            .rounded(999)
            .children(|ui| {
                ui.text("下一步")
                    .text_size(10)
                    .font_semibold()
                    .text_color(accent);
            });
    } else if row.availability == TaskAvailability::Blocked {
        let (_, resp) = ui
            .row()
            .px(6)
            .py(1)
            .bg(palette.outline_badge_bg)
            .rounded(999)
            .children_with_response(|ui| {
                ui.text("受阻塞")
                    .text_size(10)
                    .text_color(palette.text_muted);
            });
        if let Some(reason) = row.block_reason {
            ui.tooltip(&resp, reason.label_zh());
        }
    }
}

fn perspective_flag_button(ui: &mut Ui<'_>, palette: &Palette, row: &PerspectiveTaskRow) -> bool {
    const SIZE: f32 = 24.0;
    let value_label = if row.flagged {
        "自身旗标"
    } else if row.inherited_flagged {
        "继承旗标"
    } else {
        "未标注"
    };

    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(format!("切换旗标：{}", row.title))
        .aria_value(value_label)
        .rounded(6)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            if pressed {
                p.rounded(
                    Rect::new(0.0, 0.0, SIZE, SIZE),
                    6.0,
                    palette.flag_active.alpha(0.22),
                );
            } else if hovered {
                p.rounded(
                    Rect::new(0.0, 0.0, SIZE, SIZE),
                    6.0,
                    palette.flag_active.alpha(0.12),
                );
            } else if !row.flagged && row.inherited_flagged {
                p.rounded(
                    Rect::new(1.0, 1.0, SIZE - 2.0, SIZE - 2.0),
                    6.0,
                    palette.flag_inherited_bg,
                );
            }

            if row.flagged {
                paint_solid_flag(p, Rect::new(3.5, 3.5, 17.0, 17.0), palette.flag_active);
            } else if row.inherited_flagged {
                let color = if hovered {
                    palette.flag_active
                } else {
                    palette.flag_inherited
                };
                p.icon(IconName::Flag, Rect::new(4.5, 4.5, 15.0, 15.0), color);
            } else {
                let color = if hovered {
                    palette.flag_active
                } else {
                    palette.flag_inactive
                };
                p.icon(IconName::Flag, Rect::new(4.5, 4.5, 15.0, 15.0), color);
            }
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

fn render_perspective_empty_state(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &PerspectiveUiModel,
    actions: &mut Vec<PerspectiveUiAction>,
) {
    let (title, description) = match model.active_selection {
        PerspectiveSelection::BuiltInTodayDoable => (
            "今天暂无需要立即处理的任务".to_string(),
            "当前没有满足「可执行且逾期、今日截止、今日推迟或已标注旗标」条件的待办，享受清爽的一天。"
                .to_string(),
        ),
        PerspectiveSelection::Custom(_) => (
            format!("透视「{}」当前没有匹配任务", model.active_title),
            "当前过滤规则下共有 0 条匹配任务，可调整透视过滤条件或切换其他透视查看。".to_string(),
        ),
    };

    ui.column()
        .fill()
        .justify_center()
        .items_center()
        .px(24)
        .children(|ui| {
            ui.empty(&title)
                .icon(if model.active_selection.is_built_in() {
                    IconName::CalendarCheck
                } else {
                    IconName::Filter
                })
                .description(&description)
                .children(|ui| {
                    ui.flow()
                        .gap(8)
                        .items_center()
                        .children(|ui| match model.active_selection {
                            PerspectiveSelection::Custom(id) => {
                                if ui
                                    .button("编辑透视规则")
                                    .primary()
                                    .small()
                                    .aria_label("空态编辑透视规则")
                                    .clicked()
                                {
                                    actions.push(PerspectiveUiAction::OpenEditEditor(id));
                                }
                            }
                            PerspectiveSelection::BuiltInTodayDoable => {
                                if ui
                                    .button("以此为模板新建透视")
                                    .outline()
                                    .small()
                                    .aria_label("空态以今天可做为模板新建透视")
                                    .clicked()
                                {
                                    actions.push(PerspectiveUiAction::CreateFromPreset(
                                        PerspectivePresetKind::DoableTodayCopy,
                                    ));
                                }
                            }
                        });
                });

            // Subtle rule reminder beneath empty state
            ui.column().pt(6).children(|ui| {
                ui.row()
                    .px(10)
                    .py(4)
                    .bg(accent.alpha(if palette.is_dark { 0.12 } else { 0.06 }))
                    .rounded(999)
                    .children(|ui| {
                        ui.text(format!("当前规则：{}", model.rule_summary))
                            .text_size(11)
                            .text_color(palette.text_muted);
                    });
            });
        });
}

#[cfg(test)]
mod tests {
    use std::collections::{HashMap, HashSet};

    use chrono::{FixedOffset, NaiveDate};
    use cpui::accesskit::{NodeId, Rect as AccessRect, Role};
    use cpui::{App, Context, Locale, Offscreen, Theme, Ui};
    use fovea_core::{
        BlockReason, CreateProjectInput, CreateTaskInput, DOABLE_TODAY_TITLE, DateBucket,
        EstimateCondition, InheritanceSource, PerspectiveContext, PerspectiveGroupBy,
        PerspectiveGroupKey, PerspectiveRule, PerspectiveSortBy, PerspectiveSpec, ProjectCondition,
        RepeatAnchor, RepeatRule, RepeatUnit, SortOrder, StatusCondition, Storage, TagCondition,
        TaskAvailability, TaskLifecycleStatus, TaskUrgency, evaluate_perspective,
        normalize_defer_at, normalize_due_at,
    };
    use uuid::Uuid;

    use super::{
        PerspectiveGroupView, PerspectiveOutlineItem, PerspectivePresetKind, PerspectiveSelection,
        PerspectiveTaskRow, PerspectiveUiAction, PerspectiveUiModel, PerspectiveUiState,
        VirtualPerspectiveRow, compute_perspective_virtual_slice, flatten_perspective_rows,
        format_rule_summary_zh, format_spec_layout_summary_zh, perspective_group_id,
        render_perspective_outline, render_perspective_outline_with_appear_hook,
        render_perspective_stage,
    };

    struct PerspectiveHarness {
        model: PerspectiveUiModel,
        state: PerspectiveUiState,
        actions: Vec<PerspectiveUiAction>,
        show_outline: bool,
        show_stage: bool,
        external_appear: Option<f32>,
    }

    impl PerspectiveHarness {
        fn full(model: PerspectiveUiModel) -> Self {
            Self {
                model,
                state: PerspectiveUiState::default(),
                actions: Vec::new(),
                show_outline: true,
                show_stage: true,
                external_appear: None,
            }
        }

        fn stage_only(model: PerspectiveUiModel) -> Self {
            Self {
                model,
                state: PerspectiveUiState::default(),
                actions: Vec::new(),
                show_outline: false,
                show_stage: true,
                external_appear: None,
            }
        }
    }

    impl App for PerspectiveHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.row().fill().children(|ui| {
                if self.show_outline {
                    let outline_actions = if let Some(ext_t) = self.external_appear {
                        render_perspective_outline_with_appear_hook(
                            ui,
                            &self.model,
                            &mut self.state,
                            240.0,
                            |_, _| ext_t,
                        )
                    } else {
                        render_perspective_outline(ui, &self.model, &mut self.state, 240.0)
                    };
                    self.actions.extend(outline_actions);
                }
                if self.show_stage {
                    let stage_actions = render_perspective_stage(ui, &self.model, &mut self.state);
                    self.actions.extend(stage_actions);
                }
            });
        }
    }

    fn headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
        ctx.set_locale(Locale::zh_cn());
        ctx
    }

    fn sample_today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 5).unwrap()
    }

    fn sample_now() -> chrono::NaiveDateTime {
        sample_today().and_hms_opt(10, 30, 0).unwrap()
    }

    fn sample_ctx() -> PerspectiveContext<FixedOffset> {
        let tz = FixedOffset::east_opt(8 * 3600).unwrap();
        PerspectiveContext::new(sample_now(), tz)
    }

    fn find_node_bounds(ctx: &Context, role: Role, label: &str) -> Option<AccessRect> {
        ctx.accessibility()
            .nodes
            .iter()
            .find(|(_, node)| node.role() == role && node.label() == Some(label))
            .and_then(|(_, node)| node.bounds())
    }

    fn find_text_bounds(ctx: &Context, text: &str) -> Option<AccessRect> {
        ctx.accessibility()
            .nodes
            .iter()
            .find(|(_, node)| node.label() == Some(text) || node.value() == Some(text))
            .and_then(|(_, node)| node.bounds())
    }

    fn has_text(ctx: &Context, needle: &str) -> bool {
        ctx.accessibility().nodes.iter().any(|(_, node)| {
            node.label().is_some_and(|s| s.contains(needle))
                || node.value().is_some_and(|s| s.contains(needle))
        })
    }

    fn click_bounds(
        ctx: &mut Context,
        target: &mut Offscreen,
        harness: &mut PerspectiveHarness,
        bounds: AccessRect,
    ) {
        let center = (
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(target, harness).drawn);
        ctx.input.pressed = false;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(target, harness).drawn);
        ctx.input.released = false;
    }

    fn sample_task_row(task_id: Uuid, title: &str) -> PerspectiveTaskRow {
        PerspectiveTaskRow {
            task_id,
            title: title.to_string(),
            note: Some("核对透视展示与交互细节".to_string()),
            project_id: Some(Uuid::new_v4()),
            project_path: Some("研发 / Fovea v0.3".to_string()),
            tag_titles: vec!["办公室".to_string(), "专注".to_string()],
            effective_due_at: Some(normalize_due_at("2026-12-05T18:00").unwrap()),
            effective_planned_at: None,
            effective_defer_at: Some(normalize_defer_at("2026-12-05T09:00").unwrap()),
            estimated_minutes: Some(15),
            repeat_rule: None,
            lifecycle_status: TaskLifecycleStatus::Active,
            availability: TaskAvailability::Available,
            block_reason: None,
            is_next_action: true,
            flagged: false,
            inherited_flagged: false,
            flag_inheritance_source: None,
            urgency: TaskUrgency::DueSoon,
            is_action_group: false,
        }
    }

    fn sample_outline_item(
        id: Uuid,
        title: &str,
        sort_key: &str,
        count: usize,
    ) -> PerspectiveOutlineItem {
        PerspectiveOutlineItem {
            id,
            title: title.to_string(),
            icon: None,
            sort_key: sort_key.to_string(),
            matched_count: count,
            summary: "按项目 · 按截止日期升序".to_string(),
        }
    }

    #[test]
    fn formats_rule_and_layout_summaries_in_chinese() {
        let proj_id = Uuid::new_v4();
        let tag_a = Uuid::new_v4();
        let tag_b = Uuid::new_v4();
        let project_names = HashMap::from([(proj_id, "桌面端发布".to_string())]);
        let tag_names = HashMap::from([(tag_a, "办公室".to_string()), (tag_b, "紧急".to_string())]);

        let today_spec = PerspectiveSpec::doable_today();
        let today_rule_summary =
            format_rule_summary_zh(&today_spec.rule, &project_names, &tag_names);
        assert!(today_rule_summary.contains("状态：可执行"));
        assert!(today_rule_summary.contains("截止日期已逾期"));
        assert!(today_rule_summary.contains("已标注旗标"));
        assert_eq!(
            format_spec_layout_summary_zh(&today_spec),
            "按截止日期 · 按截止日期升序"
        );

        let custom_rule = PerspectiveRule::all([
            PerspectiveRule::Project(ProjectCondition::AnyOf(vec![proj_id])),
            PerspectiveRule::Tags(TagCondition::AnyOf(vec![tag_a, tag_b])),
            PerspectiveRule::Estimate(EstimateCondition::AtMost(15)),
            PerspectiveRule::negate(PerspectiveRule::Status(StatusCondition::Completed)),
        ]);
        let summary = format_rule_summary_zh(&custom_rule, &project_names, &tag_names);
        assert!(summary.contains("桌面端发布"));
        assert!(summary.contains("办公室、紧急"));
        assert!(summary.contains("预计时长不超过 15 分钟"));
        assert!(summary.contains("非 状态：已完成"));

        // Stable canonical group IDs
        assert_eq!(perspective_group_id(&PerspectiveGroupKey::All), "all");
        assert_eq!(perspective_group_id(&PerspectiveGroupKey::Inbox), "inbox");
        assert_eq!(
            perspective_group_id(&PerspectiveGroupKey::Tag(tag_a)),
            format!("tag:{tag_a}")
        );
        assert_eq!(
            perspective_group_id(&PerspectiveGroupKey::Due(DateBucket::Today)),
            "due:today"
        );
        assert_eq!(
            perspective_group_id(&PerspectiveGroupKey::Flagged(true)),
            "flagged:true"
        );
    }

    #[test]
    fn preset_specs_validate_and_persist_into_core_storage() {
        let mut storage = Storage::open_in_memory().unwrap();
        let all_presets = [
            PerspectivePresetKind::QuickActions15m,
            PerspectivePresetKind::HighPriorityFlagged,
            PerspectivePresetKind::DueSoon,
            PerspectivePresetKind::DoableTodayCopy,
        ];
        for preset in all_presets {
            preset.spec().validate().expect("preset spec must be valid");
            let input = preset
                .to_create_input()
                .expect("preset should serialize to CreatePerspectiveInput");
            let created = storage
                .create_perspective(input)
                .expect("storage should accept preset perspective");
            assert_eq!(created.title, preset.title());
            let decoded = PerspectiveSpec::from_perspective(&created)
                .expect("stored preset perspective should decode back cleanly");
            assert_eq!(decoded, preset.spec());
        }
        assert_eq!(storage.list_perspectives().unwrap().len(), 4);
    }

    #[test]
    fn evaluate_workspace_bridge_builds_sorted_outline_and_grouped_results() {
        let mut storage = Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "核心引擎".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "优化虚拟滚动指标".to_string(),
                project_id: Some(proj.id),
                estimated_minutes: Some(15),
                flagged: true,
                due_at: Some(normalize_due_at("2026-12-05T18:00").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let tag_focus = storage
            .ensure_and_attach_tag_to_task(t1.id, "专注", None)
            .unwrap();

        let _t2 = storage
            .create_task(CreateTaskInput {
                title: "撰写长篇设计文档".to_string(),
                project_id: Some(proj.id),
                estimated_minutes: Some(90),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let p_quick = storage
            .create_perspective(
                PerspectivePresetKind::QuickActions15m
                    .to_create_input()
                    .unwrap(),
            )
            .unwrap();
        let p_flagged = storage
            .create_perspective(
                PerspectivePresetKind::HighPriorityFlagged
                    .to_create_input()
                    .unwrap(),
            )
            .unwrap();

        let perspectives = storage.list_perspectives().unwrap();
        let tasks = storage.list_workspace_tasks_at(sample_now()).unwrap();
        let ctx = sample_ctx();
        let project_paths = HashMap::from([(proj.id, "工作 / 核心引擎".to_string())]);
        let tag_names = HashMap::from([(tag_focus.id, "专注".to_string())]);

        let model = PerspectiveUiModel::evaluate_workspace(
            &perspectives,
            PerspectiveSelection::Custom(p_quick.id),
            &tasks,
            &ctx,
            &project_paths,
            &tag_names,
            Some(t1.id),
        )
        .unwrap();

        assert_eq!(
            model.active_selection,
            PerspectiveSelection::Custom(p_quick.id)
        );
        assert_eq!(model.active_title, "快速行动 ≤15m");
        assert_eq!(model.built_in_today_count, 1);
        assert_eq!(model.custom_perspectives.len(), 2);
        assert_eq!(model.custom_perspectives[0].id, p_quick.id);
        assert_eq!(model.custom_perspectives[0].matched_count, 1);
        assert_eq!(model.custom_perspectives[1].id, p_flagged.id);
        assert_eq!(model.custom_perspectives[1].matched_count, 1);
        assert_eq!(model.total_matched_tasks, 1);
        assert_eq!(model.groups.len(), 1);
        assert_eq!(model.groups[0].title, "核心引擎");
        assert_eq!(
            model.groups[0].tasks[0].project_path.as_deref(),
            Some("工作 / 核心引擎")
        );
    }

    #[test]
    fn headless_outline_selects_reorders_edits_deletes_and_opens_create_editor() {
        let p1_id = Uuid::new_v4();
        let p2_id = Uuid::new_v4();
        let task_id = Uuid::new_v4();

        let model = PerspectiveUiModel {
            now_local: sample_now(),
            active_selection: PerspectiveSelection::Custom(p1_id),
            active_title: "高优冲刺".to_string(),
            active_icon: None,
            active_spec: PerspectivePresetKind::HighPriorityFlagged.spec(),
            rule_summary: "状态：可执行 且 已标注旗标".to_string(),
            layout_summary: "按截止日期 · 按截止日期升序".to_string(),
            built_in_today_count: 3,
            custom_perspectives: vec![
                sample_outline_item(p1_id, "高优冲刺", "a0", 2),
                sample_outline_item(p2_id, "十五分钟快办", "a1", 5),
            ],
            total_matched_tasks: 1,
            groups: vec![PerspectiveGroupView {
                group_id: "due:today".to_string(),
                key: PerspectiveGroupKey::Due(DateBucket::Today),
                title: "今天".to_string(),
                tasks: vec![sample_task_row(task_id, "完成透视模块验收")],
            }],
            selected_task_id: None,
        };

        let mut harness = PerspectiveHarness::full(model);
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert!(has_text(&ctx, DOABLE_TODAY_TITLE));
        assert!(has_text(&ctx, "高优冲刺"));
        assert!(has_text(&ctx, "十五分钟快办"));

        // 1. Click pinned built-in "今天可做"
        let today_bounds = find_text_bounds(&ctx, DOABLE_TODAY_TITLE).expect("built-in today row");
        click_bounds(&mut ctx, &mut target, &mut harness, today_bounds);
        assert!(
            harness
                .actions
                .contains(&PerspectiveUiAction::SelectBuiltInTodayDoable)
        );

        // 2. Click second custom perspective row
        harness.actions.clear();
        let p2_bounds = find_text_bounds(&ctx, "十五分钟快办").expect("second perspective row");
        click_bounds(&mut ctx, &mut target, &mut harness, p2_bounds);
        assert!(
            harness
                .actions
                .contains(&PerspectiveUiAction::SelectPerspective(p2_id))
        );

        // 3. First item's Up button is disabled (emits nothing), Down button emits MovePerspectiveDown
        harness.actions.clear();
        let p1_up = find_node_bounds(&ctx, Role::Button, "上移透视：高优冲刺").expect("p1 up");
        click_bounds(&mut ctx, &mut target, &mut harness, p1_up);
        assert!(
            !harness
                .actions
                .contains(&PerspectiveUiAction::MovePerspectiveUp(p1_id))
        );

        let p1_down = find_node_bounds(&ctx, Role::Button, "下移透视：高优冲刺").expect("p1 down");
        click_bounds(&mut ctx, &mut target, &mut harness, p1_down);
        assert_eq!(
            harness.actions,
            vec![PerspectiveUiAction::MovePerspectiveDown(p1_id)]
        );

        // 4. Second item's Up button emits MovePerspectiveUp without firing SelectPerspective
        harness.actions.clear();
        let p2_up = find_node_bounds(&ctx, Role::Button, "上移透视：十五分钟快办").expect("p2 up");
        click_bounds(&mut ctx, &mut target, &mut harness, p2_up);
        assert_eq!(
            harness.actions,
            vec![PerspectiveUiAction::MovePerspectiveUp(p2_id)]
        );

        // 5. Edit button emits OpenEditEditor
        harness.actions.clear();
        let p2_edit =
            find_node_bounds(&ctx, Role::Button, "编辑透视：十五分钟快办").expect("p2 edit");
        click_bounds(&mut ctx, &mut target, &mut harness, p2_edit);
        assert_eq!(
            harness.actions,
            vec![PerspectiveUiAction::OpenEditEditor(p2_id)]
        );

        // 6. Delete button emits DeletePerspective
        harness.actions.clear();
        let p2_del =
            find_node_bounds(&ctx, Role::Button, "删除透视：十五分钟快办").expect("p2 delete");
        click_bounds(&mut ctx, &mut target, &mut harness, p2_del);
        assert_eq!(
            harness.actions,
            vec![PerspectiveUiAction::DeletePerspective(p2_id)]
        );

        // 7. "+ 新建透视" button emits OpenCreateEditor
        harness.actions.clear();
        let create_btn = find_node_bounds(&ctx, Role::Button, "新建透视").expect("new perspective");
        click_bounds(&mut ctx, &mut target, &mut harness, create_btn);
        assert_eq!(harness.actions, vec![PerspectiveUiAction::OpenCreateEditor]);
    }

    #[test]
    fn headless_outline_shows_quick_presets_when_empty_and_builtin_template_cta_works() {
        let model = PerspectiveUiModel {
            now_local: sample_now(),
            active_selection: PerspectiveSelection::BuiltInTodayDoable,
            active_title: DOABLE_TODAY_TITLE.to_string(),
            active_icon: None,
            active_spec: PerspectiveSpec::doable_today(),
            rule_summary: "状态：可执行 且 （截止日期已逾期 或 截止日期今天）".to_string(),
            layout_summary: "按截止日期 · 按截止日期升序".to_string(),
            built_in_today_count: 1,
            custom_perspectives: Vec::new(),
            total_matched_tasks: 1,
            groups: vec![PerspectiveGroupView {
                group_id: "due:today".to_string(),
                key: PerspectiveGroupKey::Due(DateBucket::Today),
                title: "今天".to_string(),
                tasks: vec![sample_task_row(Uuid::new_v4(), "今日核心事项")],
            }],
            selected_task_id: None,
        };

        let mut harness = PerspectiveHarness::full(model);
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 720.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert!(has_text(&ctx, "快速行动 ≤15m"));
        assert!(has_text(&ctx, "高优旗标待办"));
        assert!(has_text(&ctx, "近期截止"));

        // Clicking a quick preset emits CreateFromPreset
        let preset_bounds = find_text_bounds(&ctx, "快速行动 ≤15m").expect("quick preset card");
        click_bounds(&mut ctx, &mut target, &mut harness, preset_bounds);
        assert!(
            harness
                .actions
                .contains(&PerspectiveUiAction::CreateFromPreset(
                    PerspectivePresetKind::QuickActions15m
                ))
        );

        // Built-in stage header button "以此为模板新建透视" emits CreateFromPreset(DoableTodayCopy)
        harness.actions.clear();
        let dup_btn = find_node_bounds(&ctx, Role::Button, "以今天可做为模板新建透视")
            .expect("duplicate built-in button");
        click_bounds(&mut ctx, &mut target, &mut harness, dup_btn);
        assert!(
            harness
                .actions
                .contains(&PerspectiveUiAction::CreateFromPreset(
                    PerspectivePresetKind::DoableTodayCopy
                ))
        );
    }

    #[test]
    fn headless_outline_newly_created_perspective_supports_appear_transition_and_hook() {
        let new_id = Uuid::new_v4();
        let model = PerspectiveUiModel {
            now_local: sample_now(),
            active_selection: PerspectiveSelection::Custom(new_id),
            active_title: "新建渐显透视".to_string(),
            active_icon: Some("✨".to_string()),
            active_spec: PerspectivePresetKind::QuickActions15m.spec(),
            rule_summary: "状态：可执行".to_string(),
            layout_summary: "按项目 · 按预计时长升序".to_string(),
            built_in_today_count: 0,
            custom_perspectives: vec![sample_outline_item(new_id, "新建渐显透视", "a0", 0)],
            total_matched_tasks: 0,
            groups: Vec::new(),
            selected_task_id: None,
        };

        let mut harness = PerspectiveHarness::full(model);
        harness.state.mark_new_perspective(new_id);
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1080.0, 700.0, 1.0).unwrap();

        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "新建渐显透视"));
        // External AppearTracker hook override (mid-animation progress 0.4) also renders cleanly.
        harness.external_appear = Some(0.4);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "新建渐显透视"));
    }

    #[test]
    fn headless_multi_tag_grouped_task_has_distinct_accesskit_ids_and_independent_clicks() {
        let mut storage = Storage::open_in_memory().unwrap();
        let shared_task = storage
            .create_task(CreateTaskInput {
                title: "双标签跨分组测试任务".to_string(),
                flagged: true,
                ..CreateTaskInput::default()
            })
            .unwrap();
        let tag_office = storage
            .ensure_and_attach_tag_to_task(shared_task.id, "办公室", None)
            .unwrap();
        let tag_urgent = storage
            .ensure_and_attach_tag_to_task(shared_task.id, "紧急", None)
            .unwrap();

        let tasks = storage.list_workspace_tasks_at(sample_now()).unwrap();
        let ctx_eval = sample_ctx();
        let spec = PerspectiveSpec {
            rule: PerspectiveRule::Status(StatusCondition::Available),
            group_by: PerspectiveGroupBy::Tag,
            sort_by: PerspectiveSortBy::Manual,
            sort_order: SortOrder::Asc,
        };
        let eval_result = evaluate_perspective(&spec, &tasks, &ctx_eval).unwrap();
        assert_eq!(eval_result.len(), 1);
        assert_eq!(eval_result.groups.len(), 2);

        let model = PerspectiveUiModel::from_evaluation(
            PerspectiveSelection::Custom(Uuid::new_v4()),
            "按标签透视",
            None,
            spec,
            &eval_result,
            &tasks,
            0,
            Vec::new(),
            &HashMap::new(),
            &HashMap::from([
                (tag_office.id, "办公室".to_string()),
                (tag_urgent.id, "紧急".to_string()),
            ]),
            sample_now(),
            2,
            None,
        );

        let mut harness = PerspectiveHarness::stage_only(model);
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(960.0, 720.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let check_label = "完成状态：双标签跨分组测试任务";
        let mut check_nodes: Vec<(NodeId, AccessRect)> = ctx
            .accessibility()
            .nodes
            .iter()
            .filter_map(|(id, node)| {
                (node.role() == Role::CheckBox && node.label() == Some(check_label))
                    .then(|| node.bounds().map(|b| (*id, b)))
                    .flatten()
            })
            .collect();
        check_nodes.sort_by(|a, b| a.1.y0.total_cmp(&b.1.y0));
        assert_eq!(
            check_nodes.len(),
            2,
            "same task in 2 tag groups must emit 2 completion checkboxes"
        );
        assert_ne!(
            check_nodes[0].0, check_nodes[1].0,
            "completion checkboxes across tag groups must have strictly distinct AccessKit NodeIds"
        );
        assert!(
            check_nodes[0].1.y1 < check_nodes[1].1.y0,
            "completion checkboxes must occupy distinct vertical slots"
        );

        let flag_label = "切换旗标：双标签跨分组测试任务";
        let mut flag_nodes: Vec<(NodeId, AccessRect)> = ctx
            .accessibility()
            .nodes
            .iter()
            .filter_map(|(id, node)| {
                (node.role() == Role::Button && node.label() == Some(flag_label))
                    .then(|| node.bounds().map(|b| (*id, b)))
                    .flatten()
            })
            .collect();
        flag_nodes.sort_by(|a, b| a.1.y0.total_cmp(&b.1.y0));
        assert_eq!(
            flag_nodes.len(),
            2,
            "same task in 2 tag groups must emit 2 flag buttons"
        );
        assert_ne!(
            flag_nodes[0].0, flag_nodes[1].0,
            "flag buttons across tag groups must have strictly distinct AccessKit NodeIds"
        );
        assert!(flag_nodes[0].1.y1 < flag_nodes[1].1.y0);

        // Clicking EACH completion checkbox independently triggers ToggleTaskComplete
        for (_, bounds) in check_nodes {
            harness.actions.clear();
            click_bounds(&mut ctx, &mut target, &mut harness, bounds);
            assert_eq!(
                harness.actions,
                vec![PerspectiveUiAction::ToggleTaskComplete(shared_task.id)]
            );
        }

        // Clicking EACH flag button independently triggers ToggleTaskFlag
        for (_, bounds) in flag_nodes {
            harness.actions.clear();
            click_bounds(&mut ctx, &mut target, &mut harness, bounds);
            assert_eq!(
                harness.actions,
                vec![PerspectiveUiAction::ToggleTaskFlag(shared_task.id)]
            );
        }

        // Selecting the shared task keeps both selected-card checkboxes & flags distinct too!
        harness.model.selected_task_id = Some(shared_task.id);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let selected_check_ids: HashSet<NodeId> = ctx
            .accessibility()
            .nodes
            .iter()
            .filter_map(|(id, node)| {
                (node.role() == Role::CheckBox && node.label() == Some(check_label)).then_some(*id)
            })
            .collect();
        assert_eq!(selected_check_ids.len(), 2);
        let selected_flag_ids: HashSet<NodeId> = ctx
            .accessibility()
            .nodes
            .iter()
            .filter_map(|(id, node)| {
                (node.role() == Role::Button && node.label() == Some(flag_label)).then_some(*id)
            })
            .collect();
        assert_eq!(selected_flag_ids.len(), 2);
    }

    #[test]
    fn headless_toggles_group_collapse_expand_and_batch_controls() {
        let model = PerspectiveUiModel {
            now_local: sample_now(),
            active_selection: PerspectiveSelection::BuiltInTodayDoable,
            active_title: DOABLE_TODAY_TITLE.to_string(),
            active_icon: None,
            active_spec: PerspectiveSpec::doable_today(),
            rule_summary: "状态：可执行".to_string(),
            layout_summary: "按截止日期 · 按截止日期升序".to_string(),
            built_in_today_count: 2,
            custom_perspectives: Vec::new(),
            total_matched_tasks: 2,
            groups: vec![
                PerspectiveGroupView {
                    group_id: "due:past".to_string(),
                    key: PerspectiveGroupKey::Due(DateBucket::Past),
                    title: "过去".to_string(),
                    tasks: vec![sample_task_row(Uuid::new_v4(), "逾期账单处理")],
                },
                PerspectiveGroupView {
                    group_id: "due:today".to_string(),
                    key: PerspectiveGroupKey::Due(DateBucket::Today),
                    title: "今天".to_string(),
                    tasks: vec![sample_task_row(Uuid::new_v4(), "今日发布确认")],
                },
            ],
            selected_task_id: None,
        };

        let mut harness = PerspectiveHarness::stage_only(model);
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(960.0, 680.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "逾期账单处理"));
        assert!(has_text(&ctx, "今日发布确认"));

        // Collapse "过去" group
        let past_chev =
            find_node_bounds(&ctx, Role::Button, "折叠或展开分组：过去").expect("past chevron");
        click_bounds(&mut ctx, &mut target, &mut harness, past_chev);
        assert!(
            harness
                .actions
                .contains(&PerspectiveUiAction::ToggleGroupCollapsed(
                    "due:past".to_string()
                ))
        );
        assert!(harness.state.is_group_collapsed("due:past"));

        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(!has_text(&ctx, "逾期账单处理"));
        assert!(has_text(&ctx, "今日发布确认"));

        // Click "全部折叠" -> both groups collapse
        harness.actions.clear();
        let collapse_all =
            find_node_bounds(&ctx, Role::Button, "折叠全部透视分组").expect("collapse all");
        click_bounds(&mut ctx, &mut target, &mut harness, collapse_all);
        assert!(
            harness
                .actions
                .contains(&PerspectiveUiAction::CollapseAllGroups)
        );
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(!has_text(&ctx, "逾期账单处理"));
        assert!(!has_text(&ctx, "今日发布确认"));

        // Click "全部展开" -> both groups expand again
        harness.actions.clear();
        let expand_all =
            find_node_bounds(&ctx, Role::Button, "展开全部透视分组").expect("expand all");
        click_bounds(&mut ctx, &mut target, &mut harness, expand_all);
        assert!(
            harness
                .actions
                .contains(&PerspectiveUiAction::ExpandAllGroups)
        );
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "逾期账单处理"));
        assert!(has_text(&ctx, "今日发布确认"));
    }

    #[test]
    fn headless_renders_empty_state_with_edit_cta_in_light_and_dark_themes() {
        let custom_id = Uuid::new_v4();
        let make_model = || PerspectiveUiModel {
            now_local: sample_now(),
            active_selection: PerspectiveSelection::Custom(custom_id),
            active_title: "空结果透视".to_string(),
            active_icon: None,
            active_spec: PerspectiveSpec::new(PerspectiveRule::Flagged(true)),
            rule_summary: "已标注旗标".to_string(),
            layout_summary: "不分组 · 手动顺序".to_string(),
            built_in_today_count: 0,
            custom_perspectives: vec![sample_outline_item(custom_id, "空结果透视", "a0", 0)],
            total_matched_tasks: 0,
            groups: Vec::new(),
            selected_task_id: None,
        };

        for theme in [Theme::light(), Theme::dark()] {
            let mut harness = PerspectiveHarness::full(make_model());
            let mut ctx = headless_context(theme);
            let mut target = Offscreen::new(1040.0, 680.0, 1.0).unwrap();
            assert!(ctx.frame(&mut target, &mut harness).drawn);
            assert!(has_text(&ctx, "空结果透视"));
            assert!(has_text(&ctx, "当前没有匹配任务"));

            let edit_btn = find_node_bounds(&ctx, Role::Button, "空态编辑透视规则")
                .expect("empty state edit button");
            click_bounds(&mut ctx, &mut target, &mut harness, edit_btn);
            assert!(
                harness
                    .actions
                    .contains(&PerspectiveUiAction::OpenEditEditor(custom_id))
            );
        }
    }

    #[test]
    fn headless_renders_dark_theme_selected_card_repeating_blocked_and_inherited_badges() {
        let t_sel = Uuid::new_v4();
        let t_blk = Uuid::new_v4();
        let mut selected_row = sample_task_row(t_sel, "每周架构复盘");
        selected_row.repeat_rule = Some(RepeatRule {
            anchor: RepeatAnchor::FixedSchedule,
            unit: RepeatUnit::Weeks,
            interval: 1,
            weekdays: Vec::new(),
            anchor_day: None,
            ..RepeatRule::default()
        });
        selected_row.flagged = false;
        selected_row.inherited_flagged = true;
        selected_row.flag_inheritance_source = Some(InheritanceSource::Project);

        let mut blocked_row = sample_task_row(t_blk, "等待联调后部署");
        blocked_row.availability = TaskAvailability::Blocked;
        blocked_row.block_reason = Some(BlockReason::SequentialOrder);
        blocked_row.is_next_action = false;
        blocked_row.urgency = TaskUrgency::Overdue;

        let model = PerspectiveUiModel {
            now_local: sample_now(),
            active_selection: PerspectiveSelection::BuiltInTodayDoable,
            active_title: DOABLE_TODAY_TITLE.to_string(),
            active_icon: None,
            active_spec: PerspectiveSpec::doable_today(),
            rule_summary: "状态：可执行".to_string(),
            layout_summary: "按截止日期 · 按截止日期升序".to_string(),
            built_in_today_count: 2,
            custom_perspectives: Vec::new(),
            total_matched_tasks: 2,
            groups: vec![PerspectiveGroupView {
                group_id: "due:today".to_string(),
                key: PerspectiveGroupKey::Due(DateBucket::Today),
                title: "今天".to_string(),
                tasks: vec![selected_row, blocked_row],
            }],
            selected_task_id: Some(t_sel),
        };

        let mut harness = PerspectiveHarness::stage_only(model);
        let mut ctx = headless_context(Theme::dark());
        let mut target = Offscreen::new(980.0, 720.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert!(has_text(&ctx, "每周架构复盘"));
        assert!(has_text(&ctx, "下一步"));
        assert!(has_text(&ctx, "继承自项目"));
        assert!(has_text(&ctx, "15m"));
        assert!(has_text(&ctx, "核对透视展示与交互细节"));
        assert!(has_text(&ctx, "等待联调后部署"));
        assert!(has_text(&ctx, "受阻塞"));

        // Clicking unselected blocked row selects it
        let blk_bounds = find_text_bounds(&ctx, "等待联调后部署").expect("blocked task title");
        click_bounds(&mut ctx, &mut target, &mut harness, blk_bounds);
        assert!(
            harness
                .actions
                .contains(&PerspectiveUiAction::SelectTask(t_blk))
        );
    }

    #[test]
    fn virtual_slice_math_handles_collapsed_groups_and_selected_rows_accurately() {
        let sel_id = Uuid::new_v4();
        let groups = vec![
            PerspectiveGroupView {
                group_id: "g0".to_string(),
                key: PerspectiveGroupKey::Inbox,
                title: "收件箱".to_string(),
                tasks: vec![
                    sample_task_row(Uuid::new_v4(), "G0-0"),
                    sample_task_row(sel_id, "G0-1"),
                    sample_task_row(Uuid::new_v4(), "G0-2"),
                ],
            },
            PerspectiveGroupView {
                group_id: "g1".to_string(),
                key: PerspectiveGroupKey::Untagged,
                title: "无标签".to_string(),
                tasks: vec![
                    sample_task_row(Uuid::new_v4(), "G1-0"),
                    sample_task_row(Uuid::new_v4(), "G1-1"),
                ],
            },
        ];

        // With g1 collapsed: g0 has 1 header + 3 tasks (1 selected), g1 has 1 header only -> 5 rows
        let collapsed = HashSet::from(["g1".to_string()]);
        let flat = flatten_perspective_rows(&groups, &collapsed, Some(sel_id));
        assert_eq!(flat.len(), 5);
        assert!(matches!(
            flat[4],
            VirtualPerspectiveRow::GroupHeader {
                group_id: "g1",
                collapsed: true,
                task_count: 2,
                ..
            }
        ));

        // Total height = 2 headers (36*2) + 2 unselected (50*2) + 1 selected (100) = 272
        let slice = compute_perspective_virtual_slice(
            &groups,
            &collapsed,
            Some(sel_id),
            0.0,
            600.0,
            36.0,
            50.0,
            100.0,
            6,
        );
        assert_eq!(slice.total_rows, 5);
        assert_eq!(slice.start_idx, 0);
        assert_eq!(slice.end_idx, 5);
        assert!((slice.total_height - 272.0).abs() < 1e-3);
        assert_eq!(slice.top_spacer_h, 0.0);
        assert_eq!(slice.bottom_spacer_h, 0.0);
    }

    #[test]
    fn headless_virtualizes_5000_tasks_across_multiple_groups_under_350_a11y_nodes_and_scrolls() {
        const NUM_GROUPS: usize = 10;
        const TASKS_PER_GROUP: usize = 500;
        let total_tasks = NUM_GROUPS * TASKS_PER_GROUP;

        let mut groups = Vec::with_capacity(NUM_GROUPS);
        for g in 0..NUM_GROUPS {
            let pid = Uuid::new_v4();
            let group_title = format!("分组项目 #{g:02}");
            let mut tasks = Vec::with_capacity(TASKS_PER_GROUP);
            for i in 0..TASKS_PER_GROUP {
                let global_idx = g * TASKS_PER_GROUP + i;
                tasks.push(PerspectiveTaskRow {
                    task_id: Uuid::new_v4(),
                    title: format!("海量透视任务 #{global_idx:04}"),
                    note: None,
                    project_id: Some(pid),
                    project_path: Some(group_title.clone()),
                    tag_titles: vec!["常规".to_string()],
                    effective_due_at: Some(normalize_due_at("2026-12-10").unwrap()),
                    effective_planned_at: None,
                    effective_defer_at: None,
                    estimated_minutes: Some(15),
                    repeat_rule: None,
                    lifecycle_status: TaskLifecycleStatus::Active,
                    availability: TaskAvailability::Available,
                    block_reason: None,
                    is_next_action: i == 0,
                    flagged: false,
                    inherited_flagged: false,
                    flag_inheritance_source: None,
                    urgency: TaskUrgency::None,
                    is_action_group: false,
                });
            }
            groups.push(PerspectiveGroupView {
                group_id: perspective_group_id(&PerspectiveGroupKey::Project(pid)),
                key: PerspectiveGroupKey::Project(pid),
                title: group_title,
                tasks,
            });
        }

        let model = PerspectiveUiModel {
            now_local: sample_now(),
            active_selection: PerspectiveSelection::Custom(Uuid::new_v4()),
            active_title: "5000 任务压力透视".to_string(),
            active_icon: None,
            active_spec: PerspectiveSpec {
                rule: PerspectiveRule::Status(StatusCondition::Available),
                group_by: PerspectiveGroupBy::Project,
                sort_by: PerspectiveSortBy::Manual,
                sort_order: SortOrder::Asc,
            },
            rule_summary: "状态：可执行".to_string(),
            layout_summary: "按项目 · 手动顺序".to_string(),
            built_in_today_count: 5_000,
            custom_perspectives: Vec::new(),
            total_matched_tasks: total_tasks,
            groups,
            selected_task_id: None,
        };

        let mut harness = PerspectiveHarness::stage_only(model);
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(980.0, 700.0, 1.0).unwrap();

        // Settle viewport & measured row height over 2 frames.
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert_eq!(harness.state.last_total_rows(), total_tasks + NUM_GROUPS);
        assert!(
            harness.state.last_rendered_rows() <= 36,
            "virtualized row window must stay strictly bounded, rendered {}",
            harness.state.last_rendered_rows()
        );
        let initial_nodes = ctx.accessibility().nodes.len();
        assert!(
            initial_nodes < 350,
            "AccessKit node count for 5,000 grouped tasks must stay < 350, got {initial_nodes}"
        );
        assert!(has_text(&ctx, "分组项目 #00"));
        assert!(has_text(&ctx, "海量透视任务 #0000"));
        assert!(!has_text(&ctx, "海量透视任务 #0800"));

        // Wheel-scroll far downward across multiple groups so a new group & its tasks enter viewport.
        let vp = harness.state.viewport_rect();
        assert!(vp.h > 200.0, "expected measured stage viewport, got {vp:?}");
        ctx.input.pointer = Some((vp.x + vp.w * 0.5, vp.y + vp.h * 0.5));
        // Scroll right onto the boundary of group #01 (~500 tasks * row height) so a new group
        // header AND its tasks enter the viewport cleanly.
        let group1_scroll_y = harness.state.unselected_row_h * (TASKS_PER_GROUP as f32)
            + harness.state.header_slot_h
            - 40.0;
        ctx.input.scroll = group1_scroll_y;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        ctx.input.scroll = 0.0;
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let scrolled_range = harness.state.last_rendered_range();
        assert!(
            scrolled_range.start > 200,
            "wheel scroll should advance virtualized window past row 200, got {scrolled_range:?}"
        );
        let scrolled_nodes = ctx.accessibility().nodes.len();
        assert!(
            scrolled_nodes < 350,
            "AccessKit node count after wheel scroll must stay < 350, got {scrolled_nodes}"
        );
        assert!(
            find_node_bounds(&ctx, Role::Button, "折叠或展开分组：分组项目 #00").is_none(),
            "group #00 header should have scrolled out of the virtual window"
        );
        assert!(
            find_node_bounds(&ctx, Role::Button, "折叠或展开分组：分组项目 #01").is_some(),
            "new group #01 header must become visible after wheel scrolling"
        );

        // Pick a task safely inside the scrolled viewport and click both its completion checkbox and flag!
        let flat = flatten_perspective_rows(
            &harness.model.groups,
            harness.state.collapsed_groups(),
            harness.model.selected_task_id,
        );
        let mid_idx = (scrolled_range.start + scrolled_range.end) / 2;
        let (target_task_id, target_title) = (mid_idx..scrolled_range.end)
            .chain((scrolled_range.start..mid_idx).rev())
            .find_map(|idx| match flat.get(idx) {
                Some(VirtualPerspectiveRow::TaskRow { row, .. }) => {
                    Some((row.task_id, row.title.clone()))
                }
                _ => None,
            })
            .expect("expected a visible task row inside scrolled range");

        assert!(
            has_text(&ctx, &target_title),
            "revealed scrolled task '{target_title}' must appear in accessibility tree"
        );
        let check_label = format!("完成状态：{target_title}");
        let check_bounds = find_node_bounds(&ctx, Role::CheckBox, &check_label)
            .expect("revealed scrolled task completion checkbox");
        assert!(
            check_bounds.y0 >= vp.y as f64 && check_bounds.y1 <= (vp.y + vp.h) as f64,
            "checkbox {check_bounds:?} should lie within viewport {vp:?}"
        );
        harness.actions.clear();
        click_bounds(&mut ctx, &mut target, &mut harness, check_bounds);
        assert!(
            harness
                .actions
                .contains(&PerspectiveUiAction::ToggleTaskComplete(target_task_id))
        );

        let flag_label = format!("切换旗标：{target_title}");
        let flag_bounds = find_node_bounds(&ctx, Role::Button, &flag_label)
            .expect("revealed scrolled task flag button");
        harness.actions.clear();
        click_bounds(&mut ctx, &mut target, &mut harness, flag_bounds);
        assert!(
            harness
                .actions
                .contains(&PerspectiveUiAction::ToggleTaskFlag(target_task_id))
        );

        // Switching to built-in perspective must reset scroll offset back to top.
        harness.model.active_selection = PerspectiveSelection::BuiltInTodayDoable;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert_eq!(harness.state.last_rendered_range().start, 0);
        assert!(harness.state.last_scroll_y() <= 1.0);
    }

    #[test]
    fn evaluate_workspace_falls_back_to_builtin_when_selected_custom_perspective_missing() {
        let mut storage = Storage::open_in_memory().unwrap();
        let _ = storage
            .create_task(CreateTaskInput {
                title: "今日旗标回退测试".to_string(),
                flagged: true,
                ..CreateTaskInput::default()
            })
            .unwrap();
        let tasks = storage.list_workspace_tasks_at(sample_now()).unwrap();
        let ctx = sample_ctx();

        let model = PerspectiveUiModel::evaluate_workspace(
            &[],
            PerspectiveSelection::Custom(Uuid::new_v4()),
            &tasks,
            &ctx,
            &HashMap::new(),
            &HashMap::new(),
            None,
        )
        .unwrap();

        assert_eq!(
            model.active_selection,
            PerspectiveSelection::BuiltInTodayDoable
        );
        assert_eq!(model.active_title, DOABLE_TODAY_TITLE);
        assert_eq!(model.total_matched_tasks, 1);
    }
}
