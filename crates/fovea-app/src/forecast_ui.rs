//! OmniFocus 4-inspired "预测" (Forecast) stage view (`F-51`).
//!
//! Renders strictly from an in-memory [`ForecastUiModel`] with zero SQLite I/O and emits typed
//! [`ForecastUiAction`] events for the enclosing application shell to execute. Supports smooth
//! virtualized scrolling over thousands of scheduled items, date-strip filtering (`过去 / 今天 /
//! 未来 N 天 / 未来`), deferred-availability toggle, and selected blue task cards matching Fovea's
//! desktop visual language.

use std::collections::BTreeMap;

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Weekday};
use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, Rect, Response, Style, Ui};
use fovea_core::{
    FloatingLocalDateTime, InheritanceSource, TaskItemView, TaskLifecycleStatus, TaskUrgency,
};
use uuid::Uuid;

use crate::appear::{AppearEntity, AppearSpec, AppearTracker, appear_reveal};
use crate::context_menu::{ContextMenuState, Point, context_menu_trigger_point};
use crate::theme::{
    Palette, first_note_line, format_compact_schedule, format_duration_short, task_urgency,
};
use crate::widgets::{
    canvas_activated, clickable_meta_inline_item, focusable_button_canvas, inherited_flag_chip,
    meta_inline_item, note_indicator_icon, paint_solid_flag,
};

/// Semantic Forecast red accent in Light theme (OmniFocus 4 calendar red `#F04438`).
pub const COLOR_FORECAST: Color = Color::hex(0xF04438);
/// Secondary rose-red accent for Forecast pressed/border states (`#E11D48`).
pub const COLOR_FORECAST_ROSE: Color = Color::hex(0xE11D48);
/// Semantic Forecast coral-red accent in Dark theme.
pub const COLOR_FORECAST_DARK: Color = Color::hex(0xF97066);

/// Cool slate-indigo accent used for "推迟生效" capsules to distinguish deferred-available tasks
/// visually from red/amber deadline capsules.
const COLOR_DEFERRED_LIGHT: Color = Color::hex(0x4E5BA6);
const COLOR_DEFERRED_DARK: Color = Color::hex(0x9BA9F8);

/// Default number of individual day tiles displayed in the Forecast date strip (today + next 8 days).
pub const DEFAULT_DATE_STRIP_DAYS: usize = 9;
/// Default number of future days grouped individually before folding into the `未来` section.
pub const DEFAULT_FORECAST_HORIZON_DAYS: usize = 14;

const DEFAULT_HEADER_SLOT_H: f32 = 38.0;
const DEFAULT_UNSELECTED_ROW_H: f32 = 46.0;
const DEFAULT_SELECTED_ROW_H: f32 = 96.0;
const VIRTUAL_OVERSCAN_ROWS: usize = 5;

/// Returns the Forecast view accent color adapted for Light or Dark mode.
pub const fn forecast_accent(dark: bool) -> Color {
    if dark {
        COLOR_FORECAST_DARK
    } else {
        COLOR_FORECAST
    }
}

/// Classification of how a task appears on a Forecast day bucket.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForecastEntryKind {
    /// Past-due task whose effective deadline is earlier than `now_local`.
    Overdue,
    /// Task due on the bucket's calendar date.
    DueOnDate,
    /// Task whose effective defer date starts on the bucket's calendar date.
    DeferredOnDate,
    /// Task that both becomes available (defer) and is due on the same calendar date.
    BothDueAndDeferred,
}

impl ForecastEntryKind {
    /// Returns `true` when this entry represents a due or overdue commitment.
    pub const fn is_due_related(self) -> bool {
        matches!(
            self,
            Self::Overdue | Self::DueOnDate | Self::BothDueAndDeferred
        )
    }

    /// Returns `true` when this entry carries a deferred-availability marker on its date.
    pub const fn is_deferred_related(self) -> bool {
        matches!(self, Self::DeferredOnDate | Self::BothDueAndDeferred)
    }
}

/// Active date-strip filter in the Forecast view.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ForecastFilterSelection {
    /// Full chronological timeline (Overdue -> Today -> Upcoming days -> Future).
    #[default]
    All,
    /// Only past-due items.
    PastOverdue,
    /// Only items scheduled on a specific calendar date.
    Day(NaiveDate),
    /// Only items beyond the date strip / horizon window.
    Future,
}

/// Inspector field requested when clicking a shortcut chip on a selected Forecast task card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ForecastInspectorField {
    Title,
    Project,
    Tags,
    Schedule,
    Note,
}

/// Summary counters rendered on a single tile of the Forecast date strip.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForecastDaySummary {
    /// Target bucket represented by this tile (`PastOverdue`, `Day(date)`, or `Future`).
    pub bucket: ForecastFilterSelection,
    /// Number of due (or both-due-and-deferred) entries in this bucket.
    pub due_count: usize,
    /// Number of purely deferred-on-date entries in this bucket.
    pub deferred_count: usize,
    /// Number of overdue entries in this bucket.
    pub overdue_count: usize,
    /// Whether any task in this bucket has `TaskUrgency::DueSoon`.
    pub has_due_soon: bool,
}

impl ForecastDaySummary {
    /// Creates an empty summary for `bucket`.
    pub const fn empty(bucket: ForecastFilterSelection) -> Self {
        Self {
            bucket,
            due_count: 0,
            deferred_count: 0,
            overdue_count: 0,
            has_due_soon: false,
        }
    }

    /// Returns the total badge count shown on this tile given the current `show_deferred` toggle.
    pub const fn visible_count(&self, show_deferred: bool) -> usize {
        if show_deferred {
            self.overdue_count + self.due_count + self.deferred_count
        } else {
            self.overdue_count + self.due_count
        }
    }
}

/// Lightweight display model for a task row rendered inside the Forecast timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForecastTaskRow {
    pub task_id: Uuid,
    pub title: String,
    pub note: Option<String>,
    pub project_title: Option<String>,
    pub tag_titles: Vec<String>,
    pub effective_due_at: Option<FloatingLocalDateTime>,
    pub effective_defer_at: Option<FloatingLocalDateTime>,
    pub estimated_minutes: Option<u32>,
    pub entry_kind: ForecastEntryKind,
    /// Calendar date under which this entry is bucketed (for overdue tasks, the due date).
    pub schedule_date: NaiveDate,
    pub lifecycle_status: TaskLifecycleStatus,
    pub flagged: bool,
    pub inherited_flagged: bool,
    pub flag_inheritance_source: Option<InheritanceSource>,
    pub urgency: TaskUrgency,
}

impl ForecastTaskRow {
    /// Constructs a [`ForecastTaskRow`] from a hydrated `fovea-core` [`TaskItemView`].
    pub fn from_task_item(
        item: &TaskItemView,
        entry_kind: ForecastEntryKind,
        schedule_date: NaiveDate,
        now_local: NaiveDateTime,
        due_soon_days: u32,
    ) -> Self {
        let urgency = task_urgency(item, now_local, due_soon_days);
        Self {
            task_id: item.task.id,
            title: item.task.title.clone(),
            note: item.task.note.clone(),
            project_title: item.project_title.clone(),
            tag_titles: item.tags.iter().map(|tag| tag.title.clone()).collect(),
            effective_due_at: item.effective.effective_due_at.clone(),
            effective_defer_at: item.effective.effective_defer_at.clone(),
            estimated_minutes: item.task.estimated_minutes,
            entry_kind,
            schedule_date,
            lifecycle_status: item.task.lifecycle_status(),
            flagged: item.task.flagged,
            inherited_flagged: item.effective.inherited_flagged,
            flag_inheritance_source: item.effective.flag_inheritance_source,
            urgency,
        }
    }

    /// Returns whether this row is effectively flagged (directly or inherited).
    pub const fn effective_flagged(&self) -> bool {
        self.flagged || self.inherited_flagged
    }
}

/// Complete read-only view model driving [`render_forecast_stage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForecastUiModel {
    pub today: NaiveDate,
    pub now_local: NaiveDateTime,
    /// Number of individual days shown in the horizontal date strip (including `today`, clamped to 7..=10).
    pub strip_days: usize,
    /// Number of individual days grouped in the timeline before folding into `未来`.
    pub horizon_days: usize,
    pub filter: ForecastFilterSelection,
    pub show_deferred: bool,
    pub selected_task_id: Option<Uuid>,
    pub past_summary: ForecastDaySummary,
    /// Daily summaries starting at `today` (typically 14 days covering both strip and horizon).
    pub day_summaries: Vec<ForecastDaySummary>,
    pub future_summary: ForecastDaySummary,
    pub overdue_tasks: Vec<ForecastTaskRow>,
    pub scheduled_tasks: Vec<ForecastTaskRow>,
}

impl ForecastUiModel {
    /// Builds a [`ForecastUiModel`] automatically from a flat list of [`ForecastTaskRow`]s,
    /// partitioning overdue vs. scheduled entries and computing all date-strip summaries.
    pub fn from_rows(
        today: NaiveDate,
        now_local: NaiveDateTime,
        rows: Vec<ForecastTaskRow>,
        filter: ForecastFilterSelection,
        show_deferred: bool,
        selected_task_id: Option<Uuid>,
    ) -> Self {
        Self::from_rows_with_horizon(
            today,
            now_local,
            rows,
            filter,
            show_deferred,
            selected_task_id,
            DEFAULT_DATE_STRIP_DAYS,
            DEFAULT_FORECAST_HORIZON_DAYS,
        )
    }

    /// Builds a [`ForecastUiModel`] with custom date-strip and horizon lengths.
    #[allow(clippy::too_many_arguments)]
    pub fn from_rows_with_horizon(
        today: NaiveDate,
        now_local: NaiveDateTime,
        rows: Vec<ForecastTaskRow>,
        filter: ForecastFilterSelection,
        show_deferred: bool,
        selected_task_id: Option<Uuid>,
        strip_days: usize,
        horizon_days: usize,
    ) -> Self {
        let strip_days = strip_days.clamp(7, 10);
        let horizon_days = horizon_days.max(strip_days);
        let strip_end_exclusive = today + Duration::days(strip_days as i64);

        let mut past_summary = ForecastDaySummary::empty(ForecastFilterSelection::PastOverdue);
        let mut day_summaries: Vec<ForecastDaySummary> = (0..horizon_days)
            .map(|offset| {
                let date = today + Duration::days(offset as i64);
                ForecastDaySummary::empty(ForecastFilterSelection::Day(date))
            })
            .collect();
        let mut future_summary = ForecastDaySummary::empty(ForecastFilterSelection::Future);

        let mut overdue_tasks = Vec::new();
        let mut scheduled_tasks = Vec::new();

        for row in rows {
            if row.entry_kind == ForecastEntryKind::Overdue {
                past_summary.overdue_count += 1;
                overdue_tasks.push(row);
                continue;
            }

            let offset = (row.schedule_date - today).num_days();
            if offset >= 0 && (offset as usize) < horizon_days {
                let summary = &mut day_summaries[offset as usize];
                record_entry_into_summary(summary, &row);
            }
            if row.schedule_date >= strip_end_exclusive {
                record_entry_into_summary(&mut future_summary, &row);
            }
            scheduled_tasks.push(row);
        }

        Self {
            today,
            now_local,
            strip_days,
            horizon_days,
            filter,
            show_deferred,
            selected_task_id,
            past_summary,
            day_summaries,
            future_summary,
            overdue_tasks,
            scheduled_tasks,
        }
    }

    /// Returns the number of items due today (including `BothDueAndDeferred`).
    pub fn today_due_count(&self) -> usize {
        self.day_summaries.first().map_or(0, |s| s.due_count)
    }

    /// Returns the number of purely deferred-available items starting today.
    pub fn today_deferred_count(&self) -> usize {
        self.day_summaries.first().map_or(0, |s| s.deferred_count)
    }

    /// Returns the target date used when clicking `+ 新建当日截止`.
    pub fn quick_add_target_date(&self) -> NaiveDate {
        match self.filter {
            ForecastFilterSelection::Day(date) => date,
            ForecastFilterSelection::All
            | ForecastFilterSelection::PastOverdue
            | ForecastFilterSelection::Future => self.today,
        }
    }

    /// Returns `true` if `task_id` exists anywhere in this Forecast model (overdue or scheduled),
    /// regardless of the active date-strip filter.
    pub fn contains_task(&self, task_id: Uuid) -> bool {
        self.overdue_tasks.iter().any(|r| r.task_id == task_id)
            || self.scheduled_tasks.iter().any(|r| r.task_id == task_id)
    }

    /// Returns `true` if `task_id` is currently visible in the timeline under the active
    /// [`Self::filter`] and [`Self::show_deferred`] settings.
    pub fn contains_visible_task(&self, task_id: Uuid) -> bool {
        let strip_days = self.strip_days.clamp(7, 10);
        let strip_end_exclusive = self.today + Duration::days(strip_days as i64);

        let include_overdue = matches!(
            self.filter,
            ForecastFilterSelection::All | ForecastFilterSelection::PastOverdue
        );
        if include_overdue && self.overdue_tasks.iter().any(|r| r.task_id == task_id) {
            return true;
        }
        if self.filter == ForecastFilterSelection::PastOverdue {
            return false;
        }
        self.scheduled_tasks.iter().any(|row| {
            if row.task_id != task_id {
                return false;
            }
            if !self.show_deferred && row.entry_kind == ForecastEntryKind::DeferredOnDate {
                return false;
            }
            match self.filter {
                ForecastFilterSelection::All => true,
                ForecastFilterSelection::PastOverdue => false,
                ForecastFilterSelection::Day(target_date) => row.schedule_date == target_date,
                ForecastFilterSelection::Future => row.schedule_date >= strip_end_exclusive,
            }
        })
    }

    /// Returns the first chronological date-strip bucket (`PastOverdue`, `Day(date)`, or `Future`)
    /// containing `task_id`, or `None` if `task_id` is not present in this Forecast model.
    pub fn first_date_for_task(&self, task_id: Uuid) -> Option<ForecastFilterSelection> {
        if self.overdue_tasks.iter().any(|r| r.task_id == task_id) {
            return Some(ForecastFilterSelection::PastOverdue);
        }

        let earliest_visible = self
            .scheduled_tasks
            .iter()
            .filter(|r| {
                r.task_id == task_id
                    && (self.show_deferred || r.entry_kind != ForecastEntryKind::DeferredOnDate)
            })
            .map(|r| r.schedule_date)
            .min();
        let earliest = earliest_visible.or_else(|| {
            self.scheduled_tasks
                .iter()
                .filter(|r| r.task_id == task_id)
                .map(|r| r.schedule_date)
                .min()
        })?;

        let strip_days = self.strip_days.clamp(7, 10);
        let strip_end_exclusive = self.today + Duration::days(strip_days as i64);
        if earliest >= strip_end_exclusive {
            Some(ForecastFilterSelection::Future)
        } else {
            Some(ForecastFilterSelection::Day(earliest))
        }
    }

    /// Selects `task_id` and, when the current single-bucket filter hides it (for example after
    /// completing a repeating task whose next occurrence lands on next week), switches
    /// [`Self::filter`] to the bucket containing `task_id` so the blue selection card stays
    /// synchronized with the inspector. Returns `true` when `task_id` is present and visible.
    pub fn select_and_reveal_task(&mut self, task_id: Uuid) -> bool {
        self.selected_task_id = Some(task_id);
        if self.contains_visible_task(task_id) {
            return true;
        }
        let Some(target_bucket) = self.first_date_for_task(task_id) else {
            return false;
        };
        if self.filter != ForecastFilterSelection::All {
            self.filter = target_bucket;
        }
        if !self.contains_visible_task(task_id) {
            self.show_deferred = true;
        }
        self.contains_visible_task(task_id)
    }

    /// Formats the dynamic header summary subtitle beneath the red `预测` title.
    pub fn header_subtitle(&self) -> String {
        let overdue = self.past_summary.overdue_count;
        let today_due = self.today_due_count();
        let today_def = self.today_deferred_count();

        let mut parts = Vec::with_capacity(3);
        if overdue > 0 {
            parts.push(format!("{overdue} 项已逾期"));
        }
        if today_due > 0 {
            parts.push(format!("今天 {today_due} 项截止"));
        }
        if self.show_deferred && today_def > 0 {
            parts.push(format!("{today_def} 项今日生效"));
        }
        if parts.is_empty() {
            "今日暂无紧迫截止项 · 按日期从容推进计划".to_string()
        } else {
            parts.join(" · ")
        }
    }
}

fn record_entry_into_summary(summary: &mut ForecastDaySummary, row: &ForecastTaskRow) {
    match row.entry_kind {
        ForecastEntryKind::Overdue => {
            summary.overdue_count += 1;
        }
        ForecastEntryKind::DueOnDate | ForecastEntryKind::BothDueAndDeferred => {
            summary.due_count += 1;
            if row.urgency == TaskUrgency::DueSoon {
                summary.has_due_soon = true;
            }
        }
        ForecastEntryKind::DeferredOnDate => {
            summary.deferred_count += 1;
        }
    }
}

/// Deferred user interactions emitted by [`render_forecast_stage`].
#[derive(Debug, Clone, PartialEq)]
pub enum ForecastUiAction {
    /// Switch the active date-strip filter (clicking the already-selected tile resets to `All`).
    SetFilter(ForecastFilterSelection),
    /// Toggle whether purely deferred-availability entries (`DeferredOnDate`) are visible.
    ToggleShowDeferred,
    /// Select a task row in the Forecast timeline.
    SelectTask(Uuid),
    /// Toggle completion status of a task.
    ToggleComplete(Uuid),
    /// Toggle flag status of a task.
    ToggleFlag(Uuid),
    /// Create a new task due on the given local date.
    CreateTaskDueOn(NaiveDate),
    /// Open the right-hand inspector and focus a specific field for `task_id`.
    OpenInspectorField {
        task_id: Uuid,
        field: ForecastInspectorField,
    },
    /// Open the desktop right-click context menu for a Forecast task row (`OPT-03`).
    ContextMenuTask { task_id: Uuid, anchor: Point },
}

/// Transient UI-only virtualization state for [`render_forecast_stage`].
#[derive(Debug, Clone)]
pub struct ForecastUiState {
    viewport_rect: Rect,
    content_rect: Rect,
    last_scroll_y: f32,
    last_filter: Option<ForecastFilterSelection>,
    scroll_epoch: u64,
    header_slot_h: f32,
    unselected_row_h: f32,
    selected_row_h: f32,
    last_rendered_items: usize,
    last_total_items: usize,
}

impl Default for ForecastUiState {
    fn default() -> Self {
        Self {
            viewport_rect: Rect::default(),
            content_rect: Rect::default(),
            last_scroll_y: 0.0,
            last_filter: None,
            scroll_epoch: 0,
            header_slot_h: DEFAULT_HEADER_SLOT_H,
            unselected_row_h: DEFAULT_UNSELECTED_ROW_H,
            selected_row_h: DEFAULT_SELECTED_ROW_H,
            last_rendered_items: 0,
            last_total_items: 0,
        }
    }
}

impl ForecastUiState {
    /// Resets cached scroll geometry (e.g. after switching filter or refreshing data).
    pub fn reset_scroll(&mut self) {
        self.content_rect = Rect::default();
        self.last_scroll_y = 0.0;
        self.scroll_epoch = self.scroll_epoch.wrapping_add(1);
    }

    /// Number of flattened timeline entries actually materialized on the most recent render pass.
    pub const fn last_rendered_items(&self) -> usize {
        self.last_rendered_items
    }

    /// Total number of flattened timeline entries (headers + tasks) in the current filtered view.
    pub const fn last_total_items(&self) -> usize {
        self.last_total_items
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum ForecastSectionKey {
    Overdue,
    Day(NaiveDate),
    Future,
}

/// Unique identity for a single rendered Forecast task row and its interactive child controls.
///
/// Encoding `section`, `schedule_date`, `entry_kind`, `task_id`, and `row_index` guarantees that
/// a task appearing in two buckets on the same calendar date (e.g. both Overdue and DeferredOnDate
/// today) receives completely independent CPUI & AccessKit node IDs.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
struct ForecastRowKey {
    section: ForecastSectionKey,
    schedule_date: NaiveDate,
    entry_kind: ForecastEntryKind,
    task_id: Uuid,
    row_index: usize,
}

enum ForecastFlatItem<'a> {
    SectionHeader {
        key: ForecastSectionKey,
        title: String,
        count: usize,
        accent: Color,
        is_overdue: bool,
        action_date: Option<NaiveDate>,
    },
    Task {
        section: ForecastSectionKey,
        row_index: usize,
        row: &'a ForecastTaskRow,
        next_is_task: bool,
        next_is_selected: bool,
    },
}

/// Renders the complete OmniFocus 4-styled "预测" (Forecast) main stage and returns any user
/// actions emitted during this frame.
pub fn render_forecast_stage(
    ui: &mut Ui<'_>,
    model: &ForecastUiModel,
    state: &mut ForecastUiState,
) -> Vec<ForecastUiAction> {
    render_forecast_stage_with_appear(ui, model, state, None, None)
}

/// Renders the Forecast stage while optionally playing [`AppearTracker`] 220ms entrance
/// animations for newly created tasks and detecting right-click context menu triggers (`OPT-03`).
pub(crate) fn render_forecast_stage_with_appear(
    ui: &mut Ui<'_>,
    model: &ForecastUiModel,
    state: &mut ForecastUiState,
    appear: Option<&mut AppearTracker>,
    context_menu: Option<&ContextMenuState>,
) -> Vec<ForecastUiAction> {
    let theme = ui.theme();
    let palette = Palette::from_theme(&theme);
    let accent = forecast_accent(palette.is_dark);
    let mut actions = Vec::new();

    ui.column().fill().bg(palette.stage_bg).children(|ui| {
        // 1. Large red Forecast stage header + stats subtitle + deferred toggle & quick add
        render_forecast_header(ui, &palette, accent, model, &mut actions);

        // 2. Horizontal OmniFocus Forecast Date Strip
        render_forecast_date_strip(ui, &palette, accent, model, &mut actions);

        // Subtle divider between date strip and timeline list
        ui.container(Style::default().w_fill().h(1).bg(palette.row_divider));

        // Active filter status pill bar when narrowed to a single tile
        if model.filter != ForecastFilterSelection::All {
            render_active_filter_bar(ui, &palette, accent, model, &mut actions);
        }

        // 3. Virtualized grouped schedule task list
        render_forecast_timeline(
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

fn render_forecast_header(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &ForecastUiModel,
    actions: &mut Vec<ForecastUiAction>,
) {
    let subtitle = model.header_subtitle();
    let quick_date = model.quick_add_target_date();
    let quick_add_label = if quick_date == model.today {
        "新建今日截止".to_string()
    } else {
        format!("新建 {}/{} 截止", quick_date.month(), quick_date.day())
    };

    ui.row()
        .w_fill()
        .px(24)
        .pt(16)
        .pb(10)
        .gap(12)
        .items_center()
        .children(|ui| {
            ui.column().w_fill().gap(2).children(|ui| {
                ui.row().gap(8).items_center().children(|ui| {
                    ui.text("预测").text_size(24).font_bold().text_color(accent);
                });
                ui.text(&subtitle)
                    .text_size(12)
                    .text_color(palette.text_muted)
                    .truncate();
            });

            // Right-aligned capsule toggle for deferred-available tasks + quick add CTA
            ui.row().gap(8).items_center().children(|ui| {
                if render_deferred_toggle_pill(ui, palette, model.show_deferred) {
                    actions.push(ForecastUiAction::ToggleShowDeferred);
                }

                if render_quick_due_button(ui, palette, accent, &quick_add_label) {
                    actions.push(ForecastUiAction::CreateTaskDueOn(quick_date));
                }
            });
        });
}

fn render_deferred_toggle_pill(ui: &mut Ui<'_>, palette: &Palette, active: bool) -> bool {
    let deferred_color = deferred_accent(palette.is_dark);
    let label = "显示推迟生效项";
    let (icon_clicked, resp) = ui
        .row()
        .px(10)
        .py(5)
        .gap(5)
        .items_center()
        .rounded(999)
        .bg(if active {
            deferred_color.alpha(if palette.is_dark { 0.24 } else { 0.12 })
        } else {
            palette.row_hover
        })
        .border(
            1,
            if active {
                deferred_color.alpha(0.45)
            } else {
                palette.inspector_border
            },
        )
        .hover(|h| {
            h.bg(if active {
                deferred_color.alpha(if palette.is_dark { 0.3 } else { 0.18 })
            } else {
                palette.toolbar_hover
            })
        })
        .children_with_response(|ui| {
            let ic = ui
                .canvas(13, 13)
                .aria_role(Role::Button)
                .aria_label(label)
                .aria_value(if active { "已开启" } else { "已关闭" })
                .paint(|p| {
                    p.icon(
                        IconName::Clock,
                        Rect::new(0.5, 0.5, 12.0, 12.0),
                        if active {
                            deferred_color
                        } else {
                            palette.text_muted
                        },
                    );
                })
                .clicked();
            ui.text(label)
                .text_size(12)
                .when(active, |t| t.font_semibold())
                .text_color(if active {
                    deferred_color
                } else {
                    palette.text_secondary
                });
            ic
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &resp,
        if active {
            "当前已显示当日推迟生效任务，点击隐藏"
        } else {
            "当前仅显示截止任务，点击同时显示当日推迟生效项"
        },
    );
    icon_clicked || resp.clicked()
}

fn render_quick_due_button(ui: &mut Ui<'_>, palette: &Palette, accent: Color, label: &str) -> bool {
    let resp = focusable_button_canvas(ui, 114.0, 28.0, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label("新建当日截止动作")
        .rounded(7)
        .paint(|p| {
            let (w, h) = p.size();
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
                Rect::new(0.0, 0.0, w, h),
                7.0,
                palette.stage_bg.mix(accent, 0.35),
            );
            p.rounded(Rect::new(1.0, 1.0, w - 2.0, h - 2.0), 6.0, bg);

            let font = Font::ui(12.0).weight(FontWeight::MEDIUM);
            let text_w = p.measure(font, label);
            let total_w = 13.0 + 4.0 + text_w;
            let start_x = ((w - total_w) / 2.0).max(6.0);
            p.icon(
                IconName::Plus,
                Rect::new(start_x, (h - 13.0) / 2.0, 13.0, 13.0),
                accent,
            );
            p.text(font, (start_x + 17.0, (h - 14.0) / 2.0), label, accent);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, "创建一条截止于当前选定日期的新动作");
    canvas_activated(ui, &resp, false)
}

fn render_forecast_date_strip(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &ForecastUiModel,
    actions: &mut Vec<ForecastUiAction>,
) {
    let strip_days = model.strip_days.clamp(7, 10);

    ui.flow()
        .w_fill()
        .px(24)
        .pb(12)
        .gap_x(6)
        .gap_y(6)
        .items_center()
        .children(|ui| {
            // Tile 1: Past (Overdue)
            if render_date_strip_tile(
                ui,
                palette,
                accent,
                DateStripTileSpec {
                    aria_label: "预测日期：过去".to_string(),
                    top_label: "过去".to_string(),
                    main_label: "逾期".to_string(),
                    count: model.past_summary.overdue_count,
                    dot_color: if model.past_summary.overdue_count > 0 {
                        Some(palette.overdue)
                    } else {
                        None
                    },
                    is_today: false,
                    is_overdue_tile: true,
                    selected: model.filter == ForecastFilterSelection::PastOverdue,
                    tooltip: format!(
                        "过去（已逾期）：{} 项逾期任务",
                        model.past_summary.overdue_count
                    ),
                },
            ) {
                let next = toggle_filter(model.filter, ForecastFilterSelection::PastOverdue);
                actions.push(ForecastUiAction::SetFilter(next));
            }

            // Tiles 2..N: Today + upcoming consecutive days
            for offset in 0..strip_days {
                let date = model.today + Duration::days(offset as i64);
                let is_today = offset == 0;
                let summary = model.day_summaries.get(offset).cloned().unwrap_or_else(|| {
                    ForecastDaySummary::empty(ForecastFilterSelection::Day(date))
                });
                let visible_count = summary.visible_count(model.show_deferred);
                let dot_color = if summary.overdue_count > 0 {
                    Some(palette.overdue)
                } else if summary.due_count > 0 && (is_today || summary.has_due_soon) {
                    Some(palette.due_soon)
                } else if summary.due_count > 0 {
                    Some(accent)
                } else if model.show_deferred && summary.deferred_count > 0 {
                    Some(deferred_accent(palette.is_dark))
                } else {
                    None
                };

                let top_label = if is_today {
                    "今天".to_string()
                } else {
                    weekday_zh(date.weekday()).to_string()
                };
                let main_label = if date.day() == 1 && !is_today {
                    format!("{}月1", date.month())
                } else {
                    date.day().to_string()
                };
                let aria_label = if is_today {
                    "预测日期：今天".to_string()
                } else {
                    format!("预测日期：{}", date.format("%Y-%m-%d"))
                };
                let tooltip = format!(
                    "{} · {} 项截止，{} 项推迟生效",
                    format_day_heading(date, model.today),
                    summary.due_count,
                    summary.deferred_count
                );

                let bucket = ForecastFilterSelection::Day(date);
                if render_date_strip_tile(
                    ui,
                    palette,
                    accent,
                    DateStripTileSpec {
                        aria_label,
                        top_label,
                        main_label,
                        count: visible_count,
                        dot_color,
                        is_today,
                        is_overdue_tile: false,
                        selected: model.filter == bucket,
                        tooltip,
                    },
                ) {
                    let next = toggle_filter(model.filter, bucket);
                    actions.push(ForecastUiAction::SetFilter(next));
                }
            }

            // Final tile: Future beyond strip
            let future_count = model.future_summary.visible_count(model.show_deferred);
            let future_dot = if model.future_summary.due_count > 0 {
                Some(palette.text_muted)
            } else if model.show_deferred && model.future_summary.deferred_count > 0 {
                Some(deferred_accent(palette.is_dark))
            } else {
                None
            };
            if render_date_strip_tile(
                ui,
                palette,
                accent,
                DateStripTileSpec {
                    aria_label: "预测日期：未来".to_string(),
                    top_label: "未来".to_string(),
                    main_label: "更远".to_string(),
                    count: future_count,
                    dot_color: future_dot,
                    is_today: false,
                    is_overdue_tile: false,
                    selected: model.filter == ForecastFilterSelection::Future,
                    tooltip: format!("未来（{} 天以后）：{} 项排期", strip_days, future_count),
                },
            ) {
                let next = toggle_filter(model.filter, ForecastFilterSelection::Future);
                actions.push(ForecastUiAction::SetFilter(next));
            }
        });
}

fn toggle_filter(
    current: ForecastFilterSelection,
    clicked: ForecastFilterSelection,
) -> ForecastFilterSelection {
    if current == clicked {
        ForecastFilterSelection::All
    } else {
        clicked
    }
}

struct DateStripTileSpec {
    aria_label: String,
    top_label: String,
    main_label: String,
    count: usize,
    dot_color: Option<Color>,
    is_today: bool,
    is_overdue_tile: bool,
    selected: bool,
    tooltip: String,
}

fn render_date_strip_tile(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    spec: DateStripTileSpec,
) -> bool {
    const W: f32 = 62.0;
    const H: f32 = 62.0;

    let count_str = if spec.count > 99 {
        "99+".to_string()
    } else {
        spec.count.to_string()
    };

    let resp = focusable_button_canvas(ui, W, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(&spec.aria_label)
        .aria_value(&count_str)
        .rounded(9)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            let tile_accent = if spec.is_overdue_tile && spec.count > 0 {
                palette.overdue
            } else {
                accent
            };

            let bg = if spec.selected {
                palette
                    .stage_bg
                    .mix(tile_accent, if palette.is_dark { 0.24 } else { 0.12 })
            } else if pressed {
                palette.toolbar_pressed
            } else if hovered {
                palette.row_hover
            } else if spec.is_today {
                palette
                    .stage_bg
                    .mix(accent, if palette.is_dark { 0.12 } else { 0.06 })
            } else {
                palette.inspector_card_bg
            };

            let border_color = if spec.selected {
                if palette.is_dark {
                    tile_accent
                } else {
                    COLOR_FORECAST_ROSE
                }
            } else if spec.is_today {
                palette.stage_bg.mix(accent, 0.48)
            } else if hovered {
                palette.inspector_border
            } else {
                palette.row_divider
            };

            let bw = if spec.selected { 1.5 } else { 1.0 };
            p.rounded(Rect::new(0.0, 0.0, W, H), 9.0, border_color);
            p.rounded(Rect::new(bw, bw, W - bw * 2.0, H - bw * 2.0), 9.0 - bw, bg);

            // Top micro-label (weekday / 过去 / 今天 / 未来)
            let top_font = if spec.selected || spec.is_today {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0)
            };
            let top_color = if spec.selected || spec.is_today {
                tile_accent
            } else if spec.is_overdue_tile && spec.count > 0 {
                palette.overdue
            } else {
                palette.text_muted
            };
            let top_w = p.measure(top_font, &spec.top_label);
            p.text(
                top_font,
                (((W - top_w) / 2.0).max(2.0), 7.0),
                &spec.top_label,
                top_color,
            );

            // Center day number or semantic caption
            let main_font = if spec.main_label.chars().all(|c| c.is_ascii_digit()) {
                Font::ui(16.0).bold()
            } else {
                Font::ui(13.0).weight(FontWeight::SEMIBOLD)
            };
            let main_color = if spec.selected {
                palette.text_primary
            } else if spec.is_overdue_tile && spec.count > 0 {
                palette.overdue
            } else if spec.is_today {
                accent
            } else {
                palette.text_primary
            };
            let main_w = p.measure(main_font, &spec.main_label);
            let main_y = if spec.main_label.chars().all(|c| c.is_ascii_digit()) {
                22.0
            } else {
                24.0
            };
            p.text(
                main_font,
                (((W - main_w) / 2.0).max(2.0), main_y),
                &spec.main_label,
                main_color,
            );

            // Bottom indicator: dot + count or subtle dash when empty
            if spec.count > 0 {
                let dot_color = spec.dot_color.unwrap_or(palette.text_muted);
                let num_font = Font::ui(10.0).weight(FontWeight::SEMIBOLD);
                let num_w = p.measure(num_font, &count_str);
                let dot_r = 3.0;
                let total_w = dot_r * 2.0 + 4.0 + num_w;
                let start_x = ((W - total_w) / 2.0).max(4.0);
                p.rounded(
                    Rect::new(start_x, 46.5, dot_r * 2.0, dot_r * 2.0),
                    dot_r,
                    dot_color,
                );
                p.text(
                    num_font,
                    (start_x + dot_r * 2.0 + 4.0, 43.5),
                    &count_str,
                    dot_color,
                );
            } else {
                let dash_font = Font::ui(10.0);
                let dash_w = p.measure(dash_font, "·");
                p.text(
                    dash_font,
                    ((W - dash_w) / 2.0, 43.0),
                    "·",
                    palette.text_muted.alpha(0.55),
                );
            }
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, &spec.tooltip);
    canvas_activated(ui, &resp, false)
}

fn render_active_filter_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &ForecastUiModel,
    actions: &mut Vec<ForecastUiAction>,
) {
    let filter_desc = match model.filter {
        ForecastFilterSelection::All => return,
        ForecastFilterSelection::PastOverdue => "仅看过去已逾期".to_string(),
        ForecastFilterSelection::Day(date) => {
            format!("筛选日期：{}", format_day_heading(date, model.today))
        }
        ForecastFilterSelection::Future => "仅看远期排期".to_string(),
    };

    ui.row()
        .w_fill()
        .px(24)
        .py(6)
        .gap(8)
        .items_center()
        .bg(accent.alpha(if palette.is_dark { 0.12 } else { 0.05 }))
        .children(|ui| {
            ui.icon(IconName::Filter).size(12).text_color(accent);
            ui.text(&filter_desc)
                .text_size(12)
                .font_medium()
                .text_color(accent)
                .w_fill()
                .truncate();

            if ui
                .button("查看全部时间轴")
                .ghost()
                .small()
                .aria_label("重置预测日期筛选")
                .clicked()
            {
                actions.push(ForecastUiAction::SetFilter(ForecastFilterSelection::All));
            }
        });
}

fn build_flat_timeline<'a>(
    model: &'a ForecastUiModel,
    palette: &Palette,
    accent: Color,
) -> Vec<ForecastFlatItem<'a>> {
    let mut items = Vec::new();
    let strip_days = model.strip_days.clamp(7, 10);
    let horizon_days = model.horizon_days.max(strip_days);
    let strip_end_exclusive = model.today + Duration::days(strip_days as i64);
    let horizon_end_exclusive = model.today + Duration::days(horizon_days as i64);

    // 1. Overdue section
    let include_overdue = matches!(
        model.filter,
        ForecastFilterSelection::All | ForecastFilterSelection::PastOverdue
    );
    if include_overdue && !model.overdue_tasks.is_empty() {
        push_section(
            &mut items,
            ForecastSectionKey::Overdue,
            "已逾期".to_string(),
            palette.overdue,
            true,
            None,
            &model.overdue_tasks,
            model.selected_task_id,
        );
    }

    // 2. Day-grouped & Future sections
    let mut by_day: BTreeMap<NaiveDate, Vec<&'a ForecastTaskRow>> = BTreeMap::new();
    let mut future_rows: Vec<&'a ForecastTaskRow> = Vec::new();

    for row in &model.scheduled_tasks {
        if !model.show_deferred && row.entry_kind == ForecastEntryKind::DeferredOnDate {
            continue;
        }
        match model.filter {
            ForecastFilterSelection::PastOverdue => continue,
            ForecastFilterSelection::Day(target_date) => {
                if row.schedule_date == target_date {
                    by_day.entry(target_date).or_default().push(row);
                }
            }
            ForecastFilterSelection::Future => {
                if row.schedule_date >= strip_end_exclusive {
                    future_rows.push(row);
                }
            }
            ForecastFilterSelection::All => {
                if row.schedule_date < horizon_end_exclusive {
                    by_day.entry(row.schedule_date).or_default().push(row);
                } else {
                    future_rows.push(row);
                }
            }
        }
    }

    for (date, group) in by_day {
        let heading = format_day_heading(date, model.today);
        let section_accent = if date == model.today {
            accent
        } else {
            palette.text_primary
        };
        push_section_refs(
            &mut items,
            ForecastSectionKey::Day(date),
            heading,
            section_accent,
            false,
            Some(date),
            &group,
            model.selected_task_id,
        );
    }

    if !future_rows.is_empty() {
        push_section_refs(
            &mut items,
            ForecastSectionKey::Future,
            "未来".to_string(),
            palette.text_secondary,
            false,
            None,
            &future_rows,
            model.selected_task_id,
        );
    }

    items
}

#[allow(clippy::too_many_arguments)]
fn push_section<'a>(
    out: &mut Vec<ForecastFlatItem<'a>>,
    key: ForecastSectionKey,
    title: String,
    accent: Color,
    is_overdue: bool,
    action_date: Option<NaiveDate>,
    rows: &'a [ForecastTaskRow],
    selected_task_id: Option<Uuid>,
) {
    let refs: Vec<&'a ForecastTaskRow> = rows.iter().collect();
    push_section_refs(
        out,
        key,
        title,
        accent,
        is_overdue,
        action_date,
        &refs,
        selected_task_id,
    );
}

#[allow(clippy::too_many_arguments)]
fn push_section_refs<'a>(
    out: &mut Vec<ForecastFlatItem<'a>>,
    key: ForecastSectionKey,
    title: String,
    accent: Color,
    is_overdue: bool,
    action_date: Option<NaiveDate>,
    rows: &[&'a ForecastTaskRow],
    selected_task_id: Option<Uuid>,
) {
    out.push(ForecastFlatItem::SectionHeader {
        key,
        title,
        count: rows.len(),
        accent,
        is_overdue,
        action_date,
    });
    for (idx, row) in rows.iter().enumerate() {
        let next = rows.get(idx + 1).copied();
        out.push(ForecastFlatItem::Task {
            section: key,
            row_index: idx,
            row,
            next_is_task: next.is_some(),
            next_is_selected: next.is_some_and(|n| selected_task_id == Some(n.task_id)),
        });
    }
}

fn compute_virtual_slice(
    items: &[ForecastFlatItem<'_>],
    selected_task_id: Option<Uuid>,
    scroll_y: f32,
    viewport_h: f32,
    header_h: f32,
    unselected_h: f32,
    selected_h: f32,
) -> (usize, usize, f32, f32, f32) {
    if items.is_empty() {
        return (0, 0, 0.0, 0.0, 0.0);
    }

    let mut offsets = Vec::with_capacity(items.len() + 1);
    offsets.push(0.0f32);
    let mut acc = 0.0f32;
    for item in items {
        let h = match item {
            ForecastFlatItem::SectionHeader { .. } => header_h,
            ForecastFlatItem::Task { row, .. } => {
                if selected_task_id == Some(row.task_id) {
                    selected_h
                } else {
                    unselected_h
                }
            }
        };
        acc += h;
        offsets.push(acc);
    }

    let total_h = acc;
    let viewport_h = viewport_h.max(unselected_h);
    let clamped_scroll = scroll_y.clamp(0.0, (total_h - viewport_h).max(0.0));
    let visible_end_y = clamped_scroll + viewport_h;

    let first_vis = offsets
        .partition_point(|&y| y <= clamped_scroll)
        .saturating_sub(1)
        .min(items.len() - 1);
    let last_vis = offsets
        .partition_point(|&y| y < visible_end_y)
        .min(items.len() - 1);

    let start_idx = first_vis.saturating_sub(VIRTUAL_OVERSCAN_ROWS);
    let end_idx = (last_vis + 1 + VIRTUAL_OVERSCAN_ROWS).min(items.len());
    let top_spacer_h = offsets[start_idx];
    let bottom_spacer_h = (total_h - offsets[end_idx]).max(0.0);
    (start_idx, end_idx, top_spacer_h, bottom_spacer_h, total_h)
}

#[allow(clippy::too_many_arguments)]
fn render_forecast_timeline(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &ForecastUiModel,
    state: &mut ForecastUiState,
    mut appear: Option<&mut AppearTracker>,
    context_menu: Option<&ContextMenuState>,
    actions: &mut Vec<ForecastUiAction>,
) {
    let flat_items = build_flat_timeline(model, palette, accent);
    state.last_total_items = flat_items.len();
    if state.last_filter != Some(model.filter) {
        if state.last_filter.is_some() {
            state.reset_scroll();
        }
        state.last_filter = Some(model.filter);
    }

    let (_, window_h) = ui.window_size();
    let prev_viewport = state.viewport_rect;
    let prev_content = state.content_rect;
    let viewport_h = if prev_viewport.h > 1.0 {
        prev_viewport.h
    } else {
        (window_h - 150.0).max(240.0)
    };
    let pointer_in_viewport = ui
        .pointer()
        .is_some_and(|(px, py)| prev_viewport.h > 1.0 && prev_viewport.contains(px, py));
    let wheel_dy = if pointer_in_viewport {
        ui.input().scroll
    } else {
        0.0
    };

    let mut measured_header_h: Option<f32> = None;
    let mut measured_unselected_h: Option<f32> = None;
    let mut measured_selected_h: Option<f32> = None;
    let mut rendered_count = 0usize;

    let (content_rect, viewport_resp) = ui.column().fill().children_with_response(|ui| {
        ui.key(
            ("forecast_timeline_scroll", model.filter, state.scroll_epoch),
            |ui| {
                let (content_rect, _scroll_resp) =
                    ui.scroll().fill().children_with_response(|ui| {
                        if flat_items.is_empty() {
                            render_forecast_empty_state(ui, model, actions);
                            return Rect::default();
                        }

                        // Live scroll probe matching Fovea's zero-blank-frame virtualized list technique.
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
                        let (start_idx, end_idx, top_spacer_h, bottom_spacer_h, _) =
                            compute_virtual_slice(
                                &flat_items,
                                model.selected_task_id,
                                effective_scroll_y,
                                viewport_h,
                                state.header_slot_h.max(28.0),
                                state.unselected_row_h.max(28.0),
                                state.selected_row_h.max(56.0),
                            );
                        rendered_count = end_idx.saturating_sub(start_idx);

                        let (_, content_resp) = ui
                            .column()
                            .w_fill()
                            .px(16)
                            .pt(4)
                            .pb(24)
                            .children_with_response(|ui| {
                                if top_spacer_h > 0.0 {
                                    ui.container(Style::default().w_fill().h(top_spacer_h));
                                }

                                for item in &flat_items[start_idx..end_idx] {
                                    match item {
                                        ForecastFlatItem::SectionHeader {
                                            key,
                                            title,
                                            count,
                                            accent: sec_accent,
                                            is_overdue,
                                            action_date,
                                        } => {
                                            let resp = ui.key(("forecast_sec", *key), |ui| {
                                                render_section_header(
                                                    ui,
                                                    palette,
                                                    title,
                                                    *count,
                                                    *sec_accent,
                                                    *is_overdue,
                                                    *action_date,
                                                    actions,
                                                )
                                            });
                                            let h = resp.rect().h;
                                            if h.is_finite() && (24.0..=80.0).contains(&h) {
                                                measured_header_h = Some(h);
                                            }
                                        }
                                        ForecastFlatItem::Task {
                                            section,
                                            row_index,
                                            row,
                                            next_is_task,
                                            next_is_selected,
                                        } => {
                                            let selected =
                                                model.selected_task_id == Some(row.task_id);
                                            let appear_progress =
                                                appear.as_deref_mut().map_or(1.0, |tracker| {
                                                    tracker.progress(
                                                        ui,
                                                        AppearEntity::Task(row.task_id),
                                                    )
                                                });
                                            let spec = if selected {
                                                AppearSpec::TASK_SELECTED
                                            } else {
                                                AppearSpec::TASK_UNSELECTED
                                            };
                                            let row_key = ForecastRowKey {
                                                section: *section,
                                                schedule_date: row.schedule_date,
                                                entry_kind: row.entry_kind,
                                                task_id: row.task_id,
                                                row_index: *row_index,
                                            };
                                            let resp = ui.key(("forecast_task", row_key), |ui| {
                                                appear_reveal(
                                                    ui,
                                                    appear_progress,
                                                    spec,
                                                    |ui, _anim| {
                                                        let (_, slot_resp) = ui
                                                            .column()
                                                            .w_fill()
                                                            .children_with_response(|ui| {
                                                                render_forecast_task_row(
                                                                    ui,
                                                                    palette,
                                                                    accent,
                                                                    row_key,
                                                                    row,
                                                                    selected,
                                                                    model.now_local,
                                                                    context_menu,
                                                                    actions,
                                                                );
                                                                if !selected
                                                                    && *next_is_task
                                                                    && !*next_is_selected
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
                                                                } else if *next_is_task {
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
                                            });
                                            let h = resp.rect().h;
                                            if h.is_finite() && h > 10.0 {
                                                if selected && (54.0..=240.0).contains(&h) {
                                                    measured_selected_h = Some(h);
                                                } else if !selected && (24.0..=120.0).contains(&h) {
                                                    measured_unselected_h = Some(h);
                                                }
                                            }
                                        }
                                    }
                                }

                                if bottom_spacer_h > 0.0 {
                                    ui.container(Style::default().w_fill().h(bottom_spacer_h));
                                }
                            });
                        content_resp.rect()
                    });
                content_rect
            },
        )
    });

    state.viewport_rect = viewport_resp.rect();
    state.content_rect = content_rect;
    state.last_rendered_items = rendered_count;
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

#[allow(clippy::too_many_arguments)]
fn render_section_header(
    ui: &mut Ui<'_>,
    palette: &Palette,
    title: &str,
    count: usize,
    accent: Color,
    is_overdue: bool,
    action_date: Option<NaiveDate>,
    actions: &mut Vec<ForecastUiAction>,
) -> Response {
    let (_, resp) = ui
        .row()
        .w_fill()
        .px(10)
        .pt(12)
        .pb(6)
        .gap(8)
        .items_center()
        .children_with_response(|ui| {
            if is_overdue {
                ui.icon(IconName::Alert).size(14).text_color(accent);
            } else {
                ui.icon(IconName::Calendar).size(14).text_color(accent);
            }

            ui.text(title).text_size(13).font_bold().text_color(accent);

            ui.row()
                .px(6)
                .py(1)
                .bg(if is_overdue {
                    palette.overdue.alpha(0.14)
                } else {
                    palette.outline_badge_bg
                })
                .rounded(999)
                .children(|ui| {
                    ui.text(count)
                        .text_size(11)
                        .font_medium()
                        .text_color(if is_overdue {
                            palette.overdue
                        } else {
                            palette.text_secondary
                        });
                });

            ui.spacer();

            if let Some(date) = action_date {
                let aria = format!("在 {} 新建截止任务", date.format("%Y-%m-%d"));
                if ui
                    .button("+ 添加")
                    .ghost()
                    .small()
                    .aria_label(&aria)
                    .clicked()
                {
                    actions.push(ForecastUiAction::CreateTaskDueOn(date));
                }
            }
        });
    resp
}

#[allow(clippy::too_many_arguments)]
fn render_forecast_task_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    row_key: ForecastRowKey,
    row: &ForecastTaskRow,
    selected: bool,
    now_local: NaiveDateTime,
    context_menu: Option<&ContextMenuState>,
    actions: &mut Vec<ForecastUiAction>,
) {
    let is_closed = row.lifecycle_status.is_closed();
    let has_note = first_note_line(row.note.as_deref()).is_some();
    let mut row_action: Option<ForecastUiAction> = None;

    if selected {
        let (bubble_clicked, card_resp) = ui.key(("forecast_selected_card", row_key), |ui| {
            ui.column()
                .w_fill()
                .px(14)
                .py(10)
                .gap(6)
                .bg(palette.selected_card_bg)
                .rounded(10)
                .children_with_response(|ui| {
                    let mut bubble = false;

                    // Row 1: completion circle, bold title, note indicator, flag
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        if ui.key(("forecast_complete", row_key), |ui| {
                            forecast_completion_circle(ui, palette, row)
                        }) {
                            row_action = Some(ForecastUiAction::ToggleComplete(row.task_id));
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

                        if ui.key(("forecast_note_icon", row_key), |ui| {
                            note_indicator_icon(ui, palette, has_note, true)
                        }) {
                            row_action = Some(ForecastUiAction::OpenInspectorField {
                                task_id: row.task_id,
                                field: ForecastInspectorField::Note,
                            });
                        }

                        if ui.key(("forecast_flag", row_key), |ui| {
                            forecast_flag_button(ui, palette, row)
                        }) {
                            row_action = Some(ForecastUiAction::ToggleFlag(row.task_id));
                        }
                    });

                    // Row 2: project, tags, duration, and explicit Due vs. Deferred capsules
                    ui.flow()
                        .w_fill()
                        .pl(32)
                        .gap_x(10)
                        .gap_y(4)
                        .items_center()
                        .children(|ui| {
                            let proj_label = row.project_title.as_deref().unwrap_or("收件箱");
                            let proj_color = if row.project_title.is_some() {
                                palette.selected_meta_fg
                            } else {
                                palette.selected_placeholder_fg
                            };
                            if clickable_meta_inline_item(
                                ui,
                                palette,
                                IconName::Folders,
                                proj_label,
                                proj_color,
                                false,
                                "在右侧检查器修改所属项目",
                            ) {
                                row_action = Some(ForecastUiAction::OpenInspectorField {
                                    task_id: row.task_id,
                                    field: ForecastInspectorField::Project,
                                });
                            }

                            let tags_label = if row.tag_titles.is_empty() {
                                "标签".to_string()
                            } else {
                                row.tag_titles.join(" · ")
                            };
                            let tags_color = if row.tag_titles.is_empty() {
                                palette.selected_placeholder_fg
                            } else {
                                palette.selected_meta_fg
                            };
                            if clickable_meta_inline_item(
                                ui,
                                palette,
                                IconName::Tag,
                                &tags_label,
                                tags_color,
                                false,
                                "在右侧检查器管理标签",
                            ) {
                                row_action = Some(ForecastUiAction::OpenInspectorField {
                                    task_id: row.task_id,
                                    field: ForecastInspectorField::Tags,
                                });
                            }

                            if let Some(mins) = row.estimated_minutes {
                                let dur = format_duration_short(mins);
                                bubble |= meta_inline_item(
                                    ui,
                                    IconName::Timer,
                                    &dur,
                                    palette.selected_meta_fg,
                                    false,
                                );
                            }

                            if ui.key(("forecast_pills", row_key), |ui| {
                                render_entry_schedule_pills(
                                    ui, palette, accent, row, true, now_local,
                                )
                            }) {
                                row_action = Some(ForecastUiAction::OpenInspectorField {
                                    task_id: row.task_id,
                                    field: ForecastInspectorField::Schedule,
                                });
                            }
                        });

                    // Row 3: clickable note preview or "添加备注"
                    let (_, note_resp) = ui
                        .row()
                        .w_fill()
                        .pl(32)
                        .pr(4)
                        .py(1)
                        .rounded(4)
                        .hover(|s| s.bg(palette.toolbar_active_fg.alpha(0.08)))
                        .children_with_response(|ui| {
                            if let Some(preview) = first_note_line(row.note.as_deref()) {
                                ui.text(preview)
                                    .text_size(12)
                                    .text_color(palette.selected_meta_fg)
                                    .truncate();
                            } else {
                                ui.text("添加备注")
                                    .text_size(12)
                                    .text_color(palette.selected_placeholder_fg)
                                    .truncate();
                            }
                        });
                    if note_resp.hovered() {
                        ui.set_cursor(CursorIcon::Pointer);
                    }
                    if note_resp.clicked() && row_action.is_none() {
                        row_action = Some(ForecastUiAction::OpenInspectorField {
                            task_id: row.task_id,
                            field: ForecastInspectorField::Note,
                        });
                    }

                    bubble
                })
        });

        if let Some(cm) = context_menu
            && let Some(anchor) = context_menu_trigger_point(ui, &card_resp, cm, false)
        {
            row_action = Some(ForecastUiAction::ContextMenuTask {
                task_id: row.task_id,
                anchor,
            });
        } else if row_action.is_none() && (card_resp.clicked() || bubble_clicked) {
            row_action = Some(ForecastUiAction::SelectTask(row.task_id));
        }
    } else {
        let (bubble_clicked, row_resp) = ui.key(("forecast_row_body", row_key), |ui| {
            ui.column()
                .w_fill()
                .px(14)
                .py(9)
                .rounded(8)
                .hover(|s| s.bg(palette.row_hover))
                .children_with_response(|ui| {
                    let mut bubble = false;
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        if ui.key(("forecast_complete", row_key), |ui| {
                            forecast_completion_circle(ui, palette, row)
                        }) {
                            row_action = Some(ForecastUiAction::ToggleComplete(row.task_id));
                        }

                        ui.column().w_fill().gap(1).children(|ui| {
                            ui.text(&row.title)
                                .text_size(14)
                                .text_color(if is_closed {
                                    palette.text_muted
                                } else {
                                    palette.text_primary
                                })
                                .w_fill()
                                .truncate();

                            if let Some(proj) = &row.project_title {
                                ui.text(proj)
                                    .text_size(11)
                                    .text_color(palette.text_muted)
                                    .truncate();
                            }
                        });

                        bubble |= ui.key(("forecast_pills", row_key), |ui| {
                            render_entry_schedule_pills(ui, palette, accent, row, false, now_local)
                        });

                        if !row.flagged && row.inherited_flagged {
                            bubble |= inherited_flag_chip(
                                ui,
                                palette,
                                false,
                                row.flag_inheritance_source,
                            );
                        }

                        if has_note
                            && ui.key(("forecast_note_icon", row_key), |ui| {
                                note_indicator_icon(ui, palette, true, false)
                            })
                        {
                            bubble = true;
                        }

                        if ui.key(("forecast_flag", row_key), |ui| {
                            forecast_flag_button(ui, palette, row)
                        }) {
                            row_action = Some(ForecastUiAction::ToggleFlag(row.task_id));
                        }
                    });
                    bubble
                })
        });

        if row_resp.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        if let Some(cm) = context_menu
            && let Some(anchor) = context_menu_trigger_point(ui, &row_resp, cm, false)
        {
            row_action = Some(ForecastUiAction::ContextMenuTask {
                task_id: row.task_id,
                anchor,
            });
        } else if row_action.is_none() && (row_resp.clicked() || bubble_clicked) {
            row_action = Some(ForecastUiAction::SelectTask(row.task_id));
        }
    }

    if let Some(action) = row_action {
        actions.push(action);
    }
}

/// Renders crisp capsule pills distinguishing `截止 HH:MM` / `逾期` from `推迟生效`.
fn render_entry_schedule_pills(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    row: &ForecastTaskRow,
    selected: bool,
    now_local: NaiveDateTime,
) -> bool {
    let mut clicked = false;
    let ref_year = now_local.year();

    if row.entry_kind.is_deferred_related() {
        let defer_text = match &row.effective_defer_at {
            Some(dt) if dt.time_part() != "00:00" => format!("推迟生效 {}", dt.time_part()),
            _ => "推迟生效".to_string(),
        };
        let color = deferred_accent(palette.is_dark);
        let bg = color.alpha(if selected {
            0.18
        } else if palette.is_dark {
            0.20
        } else {
            0.10
        });
        clicked |= schedule_capsule_pill(
            ui,
            IconName::Clock,
            &defer_text,
            color,
            bg,
            color.alpha(0.38),
        );
    }

    if row.entry_kind.is_due_related() {
        let (label, fg, bg, border) = match row.entry_kind {
            ForecastEntryKind::Overdue => {
                let text = match &row.effective_due_at {
                    Some(dt) => format!("逾期 {}", format_compact_schedule(dt, "23:59", ref_year)),
                    None => "已逾期".to_string(),
                };
                (
                    text,
                    palette.overdue,
                    palette
                        .overdue
                        .alpha(if palette.is_dark { 0.22 } else { 0.12 }),
                    palette.overdue.alpha(0.45),
                )
            }
            ForecastEntryKind::DueOnDate | ForecastEntryKind::BothDueAndDeferred => {
                let text = match &row.effective_due_at {
                    Some(dt) => format!("截止 {}", dt.time_part()),
                    None => "截止 23:59".to_string(),
                };
                match row.urgency {
                    TaskUrgency::Overdue => (
                        text,
                        palette.overdue,
                        palette.overdue.alpha(0.14),
                        palette.overdue.alpha(0.45),
                    ),
                    TaskUrgency::DueSoon => (
                        text,
                        palette.due_soon,
                        if selected {
                            palette.due_soon_selected_bg
                        } else {
                            palette.due_soon_bg
                        },
                        palette.due_soon_border,
                    ),
                    TaskUrgency::None => (
                        text,
                        accent,
                        accent.alpha(if palette.is_dark { 0.18 } else { 0.09 }),
                        accent.alpha(0.32),
                    ),
                }
            }
            ForecastEntryKind::DeferredOnDate => unreachable!(),
        };

        clicked |= schedule_capsule_pill(ui, IconName::Calendar, &label, fg, bg, border);
    }

    clicked
}

fn schedule_capsule_pill(
    ui: &mut Ui<'_>,
    icon: IconName,
    text: &str,
    fg: Color,
    bg: Color,
    border: Color,
) -> bool {
    let (icon_clicked, resp) = ui
        .row()
        .px(7)
        .py(2)
        .gap(4)
        .items_center()
        .bg(bg)
        .border(1, border)
        .rounded(999)
        .children_with_response(|ui| {
            let ic = ui
                .canvas(11, 11)
                .paint(|p| {
                    p.icon(icon, Rect::new(0.0, 0.0, 11.0, 11.0), fg);
                })
                .clicked();
            ui.text(text).text_size(11).font_semibold().text_color(fg);
            ic
        });
    icon_clicked || resp.clicked()
}

fn forecast_completion_circle(ui: &mut Ui<'_>, palette: &Palette, row: &ForecastTaskRow) -> bool {
    const SIZE: f32 = 22.0;
    let status = row.lifecycle_status;
    let status_text = match status {
        TaskLifecycleStatus::Active => "活跃",
        TaskLifecycleStatus::Completed => "已完成",
        TaskLifecycleStatus::Dropped => "已放弃",
    };

    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::CheckBox)
        .aria_label(format!("完成状态：{}", row.title))
        .aria_value(status_text)
        .rounded(11)
        .paint(|p| {
            let hovered = p.response().hovered();
            let center = (SIZE / 2.0, SIZE / 2.0);
            match status {
                TaskLifecycleStatus::Completed => {
                    let fill = if hovered {
                        palette
                            .circle_done_fill
                            .mix(palette.circle_done_check, 0.14)
                    } else {
                        palette.circle_done_fill
                    };
                    p.rounded(Rect::new(3.0, 3.0, 16.0, 16.0), 8.0, fill);
                    p.icon(
                        IconName::Check,
                        Rect::new(6.0, 6.0, 10.0, 10.0),
                        palette.circle_done_check,
                    );
                }
                TaskLifecycleStatus::Dropped => {
                    p.rounded(
                        Rect::new(3.0, 3.0, 16.0, 16.0),
                        8.0,
                        palette.text_muted.alpha(0.32),
                    );
                    p.icon(
                        IconName::Minus,
                        Rect::new(6.0, 6.0, 10.0, 10.0),
                        palette.text_secondary,
                    );
                }
                TaskLifecycleStatus::Active => {
                    if hovered {
                        p.rounded(
                            Rect::new(3.0, 3.0, 16.0, 16.0),
                            8.0,
                            palette.circle_hover_fill,
                        );
                    }
                    let ring_color = match row.urgency {
                        TaskUrgency::Overdue => palette.overdue,
                        TaskUrgency::DueSoon => palette.due_soon,
                        TaskUrgency::None => {
                            if row.effective_flagged() {
                                palette.flag_active
                            } else if hovered {
                                palette.toolbar_active_fg
                            } else {
                                palette.circle_stroke
                            }
                        }
                    };
                    p.circle(center, 7.5, 1.6, ring_color);
                }
            }
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

fn forecast_flag_button(ui: &mut Ui<'_>, palette: &Palette, row: &ForecastTaskRow) -> bool {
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

fn render_forecast_empty_state(
    ui: &mut Ui<'_>,
    model: &ForecastUiModel,
    actions: &mut Vec<ForecastUiAction>,
) {
    let (title, description, cta_date) = match model.filter {
        ForecastFilterSelection::PastOverdue => (
            "暂无已逾期任务".to_string(),
            "所有已设截止时间的事项均按时推进，继续保持清爽节奏。".to_string(),
            None,
        ),
        ForecastFilterSelection::Day(date) => (
            format!("{} 暂无安排", format_day_heading(date, model.today)),
            "点击下方按钮为此日快速规划截止动作，或点击上方日期格切换查看其他日期。".to_string(),
            Some(date),
        ),
        ForecastFilterSelection::Future => (
            "远期暂无排期任务".to_string(),
            "超过近期日历范围的截止或推迟任务会自动汇总在此处。".to_string(),
            None,
        ),
        ForecastFilterSelection::All => (
            "近期暂无排期任务".to_string(),
            "为任务设置截止日期或推迟日期后，预测视图会按时间轴清晰呈现每天的重点安排。"
                .to_string(),
            Some(model.today),
        ),
    };

    ui.empty(title)
        .icon(IconName::CalendarCheck)
        .description(description)
        .children(|ui| {
            ui.flow().gap(8).items_center().children(|ui| {
                if let Some(date) = cta_date
                    && ui
                        .button("新建截止动作")
                        .primary()
                        .small()
                        .aria_label("空态新建截止动作")
                        .clicked()
                {
                    actions.push(ForecastUiAction::CreateTaskDueOn(date));
                }
                if model.filter != ForecastFilterSelection::All
                    && ui
                        .button("返回全部时间轴")
                        .outline()
                        .small()
                        .aria_label("空态返回全部时间轴")
                        .clicked()
                {
                    actions.push(ForecastUiAction::SetFilter(ForecastFilterSelection::All));
                }
            });
        });
}

const fn deferred_accent(dark: bool) -> Color {
    if dark {
        COLOR_DEFERRED_DARK
    } else {
        COLOR_DEFERRED_LIGHT
    }
}

/// Formats a weekday into concise Simplified Chinese (`周一`..`周日`).
pub const fn weekday_zh(weekday: Weekday) -> &'static str {
    match weekday {
        Weekday::Mon => "周一",
        Weekday::Tue => "周二",
        Weekday::Wed => "周三",
        Weekday::Thu => "周四",
        Weekday::Fri => "周五",
        Weekday::Sat => "周六",
        Weekday::Sun => "周日",
    }
}

/// Formats a section heading date relative to `today` (e.g. `今天 · 12月4日 周五`).
pub fn format_day_heading(date: NaiveDate, today: NaiveDate) -> String {
    let wd = weekday_zh(date.weekday());
    let md = if date.year() == today.year() {
        format!("{}月{}日 {}", date.month(), date.day(), wd)
    } else {
        format!("{}年{}月{}日 {}", date.year(), date.month(), date.day(), wd)
    };
    let delta = (date - today).num_days();
    match delta {
        0 => format!("今天 · {md}"),
        1 => format!("明天 · {md}"),
        2 => format!("后天 · {md}"),
        _ => md,
    }
}

#[cfg(test)]
mod tests {
    use chrono::{Duration, NaiveDate};
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Locale, Offscreen, Theme, Ui};
    use fovea_core::{TaskLifecycleStatus, TaskUrgency, normalize_defer_at, normalize_due_at};
    use uuid::Uuid;

    use super::{
        ForecastEntryKind, ForecastFilterSelection, ForecastInspectorField, ForecastTaskRow,
        ForecastUiAction, ForecastUiModel, ForecastUiState, format_day_heading,
        render_forecast_stage,
    };

    struct ForecastHarness {
        model: ForecastUiModel,
        state: ForecastUiState,
        actions: Vec<ForecastUiAction>,
    }

    impl App for ForecastHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let emitted = render_forecast_stage(ui, &self.model, &mut self.state);
            self.actions.extend(emitted);
        }
    }

    fn headless_context() -> Context {
        let mut ctx = Context::new(Theme::light());
        ctx.set_locale(Locale::zh_cn());
        ctx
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
        harness: &mut ForecastHarness,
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
    }

    fn sample_today() -> NaiveDate {
        NaiveDate::from_ymd_opt(2026, 12, 4).unwrap()
    }

    fn sample_row(
        title: &str,
        entry_kind: ForecastEntryKind,
        schedule_date: NaiveDate,
        due: Option<&str>,
        defer: Option<&str>,
        urgency: TaskUrgency,
    ) -> ForecastTaskRow {
        ForecastTaskRow {
            task_id: Uuid::new_v4(),
            title: title.to_string(),
            note: Some("核对实验数据与提交清单".to_string()),
            project_title: Some("Q4 冲刺".to_string()),
            tag_titles: vec!["办公室".to_string()],
            effective_due_at: due.map(|s| normalize_due_at(s).unwrap()),
            effective_defer_at: defer.map(|s| normalize_defer_at(s).unwrap()),
            estimated_minutes: Some(30),
            entry_kind,
            schedule_date,
            lifecycle_status: TaskLifecycleStatus::Active,
            flagged: false,
            inherited_flagged: false,
            flag_inheritance_source: None,
            urgency,
        }
    }

    #[test]
    fn builds_forecast_summaries_and_header_subtitle_accurately() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let yesterday = today - Duration::days(1);
        let tomorrow = today + Duration::days(1);
        let far_future = today + Duration::days(20);

        let rows = vec![
            sample_row(
                "补交财务报销",
                ForecastEntryKind::Overdue,
                yesterday,
                Some("2026-12-03T18:00"),
                None,
                TaskUrgency::Overdue,
            ),
            sample_row(
                "提交课程论文终稿",
                ForecastEntryKind::DueOnDate,
                today,
                Some("2026-12-04T17:30"),
                None,
                TaskUrgency::DueSoon,
            ),
            sample_row(
                "整理下周演示文稿",
                ForecastEntryKind::DeferredOnDate,
                today,
                None,
                Some("2026-12-04T09:00"),
                TaskUrgency::None,
            ),
            sample_row(
                "预约牙医复诊",
                ForecastEntryKind::BothDueAndDeferred,
                tomorrow,
                Some("2026-12-05T15:00"),
                Some("2026-12-05T08:00"),
                TaskUrgency::DueSoon,
            ),
            sample_row(
                "准备年度总结",
                ForecastEntryKind::DueOnDate,
                far_future,
                Some("2026-12-24"),
                None,
                TaskUrgency::None,
            ),
        ];

        let model =
            ForecastUiModel::from_rows(today, now, rows, ForecastFilterSelection::All, true, None);

        assert_eq!(model.past_summary.overdue_count, 1);
        assert_eq!(model.today_due_count(), 1);
        assert_eq!(model.today_deferred_count(), 1);
        assert_eq!(model.day_summaries[0].visible_count(true), 2);
        assert_eq!(model.day_summaries[0].visible_count(false), 1);
        assert_eq!(model.day_summaries[1].due_count, 1);
        assert_eq!(model.future_summary.due_count, 1);
        assert_eq!(
            model.header_subtitle(),
            "1 项已逾期 · 今天 1 项截止 · 1 项今日生效"
        );
        assert_eq!(format_day_heading(today, today), "今天 · 12月4日 周五");
        assert_eq!(format_day_heading(tomorrow, today), "明天 · 12月5日 周六");
    }

    #[test]
    fn headless_renders_date_strip_groups_and_clicking_day_tile_toggles_filter() {
        let today = sample_today();
        let now = today.and_hms_opt(11, 0, 0).unwrap();
        let yesterday = today - Duration::days(1);
        let tomorrow = today + Duration::days(1);

        let rows = vec![
            sample_row(
                "已逾期账单核对",
                ForecastEntryKind::Overdue,
                yesterday,
                Some("2026-12-03"),
                None,
                TaskUrgency::Overdue,
            ),
            sample_row(
                "今日发布评审",
                ForecastEntryKind::DueOnDate,
                today,
                Some("2026-12-04T18:00"),
                None,
                TaskUrgency::DueSoon,
            ),
            sample_row(
                "今日推迟生效调研",
                ForecastEntryKind::DeferredOnDate,
                today,
                None,
                Some("2026-12-04"),
                TaskUrgency::None,
            ),
            sample_row(
                "明日上线检查",
                ForecastEntryKind::DueOnDate,
                tomorrow,
                Some("2026-12-05T14:00"),
                None,
                TaskUrgency::DueSoon,
            ),
        ];

        let mut harness = ForecastHarness {
            model: ForecastUiModel::from_rows(
                today,
                now,
                rows,
                ForecastFilterSelection::All,
                true,
                None,
            ),
            state: ForecastUiState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context();
        let mut target = Offscreen::new(920.0, 680.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Verify themed heading, section headers, and distinct Due vs. Deferred pills
        assert!(has_text(&ctx, "预测"));
        assert!(has_text(&ctx, "已逾期"));
        assert!(has_text(&ctx, "今天 · 12月4日 周五"));
        assert!(has_text(&ctx, "明天 · 12月5日 周六"));
        assert!(has_text(&ctx, "截止 18:00"));
        assert!(has_text(&ctx, "推迟生效"));

        // Click the "明天" date tile -> emits SetFilter(Day(tomorrow))
        let tomorrow_bounds =
            find_node_bounds(&ctx, Role::Button, "预测日期：2026-12-05").expect("tomorrow tile");
        click_bounds(&mut ctx, &mut target, &mut harness, tomorrow_bounds);
        assert_eq!(
            harness.actions.last(),
            Some(&ForecastUiAction::SetFilter(ForecastFilterSelection::Day(
                tomorrow
            )))
        );

        // Apply filter & re-render: only tomorrow's task should remain visible
        harness.model.filter = ForecastFilterSelection::Day(tomorrow);
        harness.actions.clear();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "明日上线检查"));
        assert!(!has_text(&ctx, "已逾期账单核对"));
        assert!(!has_text(&ctx, "今日发布评审"));

        // Clicking the already-selected tomorrow tile toggles back to full timeline (`All`)
        let tomorrow_bounds_again =
            find_node_bounds(&ctx, Role::Button, "预测日期：2026-12-05").expect("tomorrow tile");
        click_bounds(&mut ctx, &mut target, &mut harness, tomorrow_bounds_again);
        assert_eq!(
            harness.actions.last(),
            Some(&ForecastUiAction::SetFilter(ForecastFilterSelection::All))
        );
    }

    #[test]
    fn headless_selects_task_toggles_complete_flag_and_opens_inspector_note() {
        let today = sample_today();
        let now = today.and_hms_opt(9, 30, 0).unwrap();
        let task = sample_row(
            "审阅架构设计稿",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T16:00"),
            None,
            TaskUrgency::DueSoon,
        );
        let task_id = task.task_id;

        let mut harness = ForecastHarness {
            model: ForecastUiModel::from_rows(
                today,
                now,
                vec![task],
                ForecastFilterSelection::All,
                true,
                None,
            ),
            state: ForecastUiState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context();
        let mut target = Offscreen::new(900.0, 620.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // 1. Click task title -> SelectTask
        let title_bounds = find_text_bounds(&ctx, "审阅架构设计稿").expect("task title bounds");
        click_bounds(&mut ctx, &mut target, &mut harness, title_bounds);
        assert!(
            harness
                .actions
                .contains(&ForecastUiAction::SelectTask(task_id))
        );

        // 2. Click completion circle -> ToggleComplete
        harness.actions.clear();
        let check_bounds = find_node_bounds(&ctx, Role::CheckBox, "完成状态：审阅架构设计稿")
            .expect("completion checkbox");
        click_bounds(&mut ctx, &mut target, &mut harness, check_bounds);
        assert!(
            harness
                .actions
                .contains(&ForecastUiAction::ToggleComplete(task_id))
        );

        // 3. Click flag button -> ToggleFlag
        harness.actions.clear();
        let flag_bounds =
            find_node_bounds(&ctx, Role::Button, "切换旗标：审阅架构设计稿").expect("flag button");
        click_bounds(&mut ctx, &mut target, &mut harness, flag_bounds);
        assert!(
            harness
                .actions
                .contains(&ForecastUiAction::ToggleFlag(task_id))
        );

        // 4. Select task so expanded blue card renders, then click note preview -> OpenInspectorField(Note)
        harness.model.selected_task_id = Some(task_id);
        harness.actions.clear();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let note_bounds =
            find_text_bounds(&ctx, "核对实验数据与提交清单").expect("selected card note preview");
        click_bounds(&mut ctx, &mut target, &mut harness, note_bounds);
        assert!(
            harness
                .actions
                .contains(&ForecastUiAction::OpenInspectorField {
                    task_id,
                    field: ForecastInspectorField::Note,
                })
        );
    }

    #[test]
    fn headless_toggles_deferred_visibility_and_emits_quick_add_due_on_selected_day() {
        let today = sample_today();
        let now = today.and_hms_opt(9, 0, 0).unwrap();
        let target_day = today + Duration::days(3);

        let rows = vec![sample_row(
            "推迟到今日的可选调研",
            ForecastEntryKind::DeferredOnDate,
            today,
            None,
            Some("2026-12-04"),
            TaskUrgency::None,
        )];

        let mut harness = ForecastHarness {
            model: ForecastUiModel::from_rows(
                today,
                now,
                rows,
                ForecastFilterSelection::All,
                true,
                None,
            ),
            state: ForecastUiState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context();
        let mut target = Offscreen::new(900.0, 620.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "推迟到今日的可选调研"));

        // Click "显示推迟生效项" capsule toggle
        let toggle_bounds =
            find_node_bounds(&ctx, Role::Button, "显示推迟生效项").expect("deferred toggle");
        click_bounds(&mut ctx, &mut target, &mut harness, toggle_bounds);
        assert!(
            harness
                .actions
                .contains(&ForecastUiAction::ToggleShowDeferred)
        );

        // Turn off show_deferred -> deferred-only row hides and empty state appears
        harness.model.show_deferred = false;
        harness.model.filter = ForecastFilterSelection::Day(target_day);
        harness.actions.clear();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(!has_text(&ctx, "推迟到今日的可选调研"));
        assert!(has_text(&ctx, "暂无安排"));

        // Click header quick add -> emits CreateTaskDueOn(target_day)
        let add_bounds =
            find_node_bounds(&ctx, Role::Button, "新建当日截止动作").expect("quick add button");
        click_bounds(&mut ctx, &mut target, &mut harness, add_bounds);
        assert!(
            harness
                .actions
                .contains(&ForecastUiAction::CreateTaskDueOn(target_day))
        );
    }

    #[test]
    fn headless_virtualizes_large_2400_item_forecast_list_with_bounded_nodes() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        let mut rows = Vec::with_capacity(2_400);
        for i in 0..2_400usize {
            let day_offset = (i % 12) as i64;
            let date = today + Duration::days(day_offset);
            let due_str = date.format("%Y-%m-%d").to_string();
            rows.push(sample_row(
                &format!("大规模排期任务 #{i:04}"),
                ForecastEntryKind::DueOnDate,
                date,
                Some(&due_str),
                None,
                if day_offset <= 2 {
                    TaskUrgency::DueSoon
                } else {
                    TaskUrgency::None
                },
            ));
        }

        let mut harness = ForecastHarness {
            model: ForecastUiModel::from_rows(
                today,
                now,
                rows,
                ForecastFilterSelection::All,
                true,
                None,
            ),
            state: ForecastUiState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context();
        let mut target = Offscreen::new(920.0, 680.0, 1.0).unwrap();

        // Run two frames so measured viewport height settles cleanly.
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert!(
            harness.state.last_total_items() >= 2_400,
            "expected >= 2400 flattened items, got {}",
            harness.state.last_total_items()
        );
        assert!(
            harness.state.last_rendered_items() <= 40,
            "virtualized slice must stay tightly bounded (rendered {} of {} items)",
            harness.state.last_rendered_items(),
            harness.state.last_total_items()
        );

        let a11y_nodes = ctx.accessibility().nodes.len();
        assert!(
            a11y_nodes < 500,
            "accessibility tree must stay bounded for 2400 tasks, got {a11y_nodes} nodes"
        );
    }

    #[test]
    fn headless_renders_dark_mode_and_both_due_and_deferred_capsules() {
        let today = sample_today();
        let now = today.and_hms_opt(8, 30, 0).unwrap();
        let row = sample_row(
            "同日推迟且截止事项",
            ForecastEntryKind::BothDueAndDeferred,
            today,
            Some("2026-12-04T20:00"),
            Some("2026-12-04T09:00"),
            TaskUrgency::DueSoon,
        );

        let mut harness = ForecastHarness {
            model: ForecastUiModel::from_rows(
                today,
                now,
                vec![row],
                ForecastFilterSelection::All,
                false,
                None,
            ),
            state: ForecastUiState::default(),
            actions: Vec::new(),
        };
        let mut ctx = Context::new(Theme::dark());
        ctx.set_locale(Locale::zh_cn());
        let mut target = Offscreen::new(900.0, 620.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Even with show_deferred == false, BothDueAndDeferred stays visible because it is due!
        assert!(has_text(&ctx, "同日推迟且截止事项"));
        assert!(has_text(&ctx, "推迟生效 09:00"));
        assert!(has_text(&ctx, "截止 20:00"));
    }

    #[test]
    fn headless_filters_past_overdue_and_future_tiles_and_hydrates_from_core_task_item() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let yesterday = today - Duration::days(1);
        let far_future = today + Duration::days(20);

        let mut storage = fovea_core::Storage::open_in_memory().unwrap();
        let created = storage
            .create_task(fovea_core::CreateTaskInput {
                title: "核心库直连逾期任务".to_string(),
                due_at: Some(normalize_due_at("2026-12-03T12:00").unwrap()),
                ..fovea_core::CreateTaskInput::default()
            })
            .unwrap();
        let items = storage.list_inbox_tasks(false).unwrap();
        let hydrated = items
            .iter()
            .find(|item| item.task.id == created.id)
            .expect("hydrated core task");
        let overdue_row = ForecastTaskRow::from_task_item(
            hydrated,
            ForecastEntryKind::Overdue,
            yesterday,
            now,
            2,
        );
        assert_eq!(overdue_row.urgency, TaskUrgency::Overdue);

        let future_row = sample_row(
            "远期年度汇报",
            ForecastEntryKind::DueOnDate,
            far_future,
            Some("2026-12-24"),
            None,
            TaskUrgency::None,
        );

        let mut harness = ForecastHarness {
            model: ForecastUiModel::from_rows(
                today,
                now,
                vec![overdue_row, future_row],
                ForecastFilterSelection::All,
                true,
                None,
            ),
            state: ForecastUiState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context();
        let mut target = Offscreen::new(920.0, 680.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Click "过去" tile
        let past_btn =
            find_node_bounds(&ctx, Role::Button, "预测日期：过去").expect("past tile bounds");
        click_bounds(&mut ctx, &mut target, &mut harness, past_btn);
        assert_eq!(
            harness.actions.last(),
            Some(&ForecastUiAction::SetFilter(
                ForecastFilterSelection::PastOverdue
            ))
        );
        harness.model.filter = ForecastFilterSelection::PastOverdue;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "核心库直连逾期任务"));
        assert!(!has_text(&ctx, "远期年度汇报"));

        // Click "未来" tile
        let future_btn =
            find_node_bounds(&ctx, Role::Button, "预测日期：未来").expect("future tile bounds");
        click_bounds(&mut ctx, &mut target, &mut harness, future_btn);
        assert_eq!(
            harness.actions.last(),
            Some(&ForecastUiAction::SetFilter(
                ForecastFilterSelection::Future
            ))
        );
        harness.model.filter = ForecastFilterSelection::Future;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "远期年度汇报"));
        assert!(!has_text(&ctx, "核心库直连逾期任务"));
    }

    #[test]
    fn headless_same_day_overdue_and_deferred_rows_have_distinct_a11y_buttons() {
        let today = sample_today();
        let now = today.and_hms_opt(14, 0, 0).unwrap();
        let shared_task_id = Uuid::new_v4();
        let title = "同日推迟且逾期任务";

        let overdue_row = ForecastTaskRow {
            task_id: shared_task_id,
            title: title.to_string(),
            note: Some("00:00 推迟生效、00:01 截止".to_string()),
            project_title: Some("日常核查".to_string()),
            tag_titles: vec!["紧急".to_string()],
            effective_due_at: Some(normalize_due_at("2026-12-04T00:01").unwrap()),
            effective_defer_at: Some(normalize_defer_at("2026-12-04T00:00").unwrap()),
            estimated_minutes: Some(15),
            entry_kind: ForecastEntryKind::Overdue,
            schedule_date: today,
            lifecycle_status: TaskLifecycleStatus::Active,
            flagged: false,
            inherited_flagged: false,
            flag_inheritance_source: None,
            urgency: TaskUrgency::Overdue,
        };
        let deferred_row = ForecastTaskRow {
            entry_kind: ForecastEntryKind::DeferredOnDate,
            urgency: TaskUrgency::None,
            ..overdue_row.clone()
        };

        let mut harness = ForecastHarness {
            model: ForecastUiModel::from_rows(
                today,
                now,
                vec![overdue_row, deferred_row],
                ForecastFilterSelection::All,
                true,
                None,
            ),
            state: ForecastUiState::default(),
            actions: Vec::new(),
        };

        let mut ctx = headless_context();
        let mut target = Offscreen::new(1800.0, 1600.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let check_label = format!("完成状态：{title}");
        let mut check_nodes: Vec<(cpui::accesskit::NodeId, AccessRect)> = ctx
            .accessibility()
            .nodes
            .iter()
            .filter_map(|(id, node)| {
                (node.role() == Role::CheckBox && node.label() == Some(check_label.as_str()))
                    .then(|| node.bounds().map(|b| (*id, b)))
                    .flatten()
            })
            .collect();
        check_nodes.sort_by(|a, b| a.1.y0.total_cmp(&b.1.y0));
        assert_eq!(
            check_nodes.len(),
            2,
            "expected 2 distinct completion checkboxes for overdue + deferred rows, got {}",
            check_nodes.len()
        );
        assert_ne!(
            check_nodes[0].0, check_nodes[1].0,
            "completion checkboxes must have distinct AccessKit NodeIds"
        );
        assert!(
            check_nodes[0].1.y1 < check_nodes[1].1.y0,
            "completion checkboxes must occupy distinct vertical rows: {:?} vs {:?}",
            check_nodes[0].1,
            check_nodes[1].1
        );

        let flag_label = format!("切换旗标：{title}");
        let mut flag_nodes: Vec<(cpui::accesskit::NodeId, AccessRect)> = ctx
            .accessibility()
            .nodes
            .iter()
            .filter_map(|(id, node)| {
                (node.role() == Role::Button && node.label() == Some(flag_label.as_str()))
                    .then(|| node.bounds().map(|b| (*id, b)))
                    .flatten()
            })
            .collect();
        flag_nodes.sort_by(|a, b| a.1.y0.total_cmp(&b.1.y0));
        assert_eq!(
            flag_nodes.len(),
            2,
            "expected 2 distinct flag buttons for overdue + deferred rows, got {}",
            flag_nodes.len()
        );
        assert_ne!(flag_nodes[0].0, flag_nodes[1].0);

        // Clicking each completion checkbox independently dispatches ToggleComplete(shared_task_id).
        for (_, bounds) in check_nodes {
            harness.actions.clear();
            click_bounds(&mut ctx, &mut target, &mut harness, bounds);
            assert!(
                harness
                    .actions
                    .contains(&ForecastUiAction::ToggleComplete(shared_task_id)),
                "clicking completion checkbox at {bounds:?} should emit ToggleComplete"
            );
        }

        // Clicking each flag button independently dispatches ToggleFlag(shared_task_id).
        for (_, bounds) in flag_nodes {
            harness.actions.clear();
            click_bounds(&mut ctx, &mut target, &mut harness, bounds);
            assert!(
                harness
                    .actions
                    .contains(&ForecastUiAction::ToggleFlag(shared_task_id)),
                "clicking flag button at {bounds:?} should emit ToggleFlag"
            );
        }

        // Selecting the shared task keeps both rows' controls distinct in the selected-card branch too.
        harness.model.selected_task_id = Some(shared_task_id);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let selected_check_count = ctx
            .accessibility()
            .nodes
            .iter()
            .filter(|(_, node)| {
                node.role() == Role::CheckBox && node.label() == Some(check_label.as_str())
            })
            .count();
        assert_eq!(selected_check_count, 2);
    }

    #[test]
    fn selection_helpers_reveal_spawned_recurring_task_and_highlight_blue_card() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let next_week = today + Duration::days(7);
        let far_future = today + Duration::days(21);

        let mut next_occ = sample_row(
            "每周例会复盘",
            ForecastEntryKind::DueOnDate,
            next_week,
            Some("2026-12-11T10:00"),
            None,
            TaskUrgency::None,
        );
        next_occ.note = Some("下一期自动派生的重复任务备注".to_string());
        let next_id = next_occ.task_id;

        let future_row = sample_row(
            "月度预算复核",
            ForecastEntryKind::DueOnDate,
            far_future,
            Some("2026-12-25T18:00"),
            None,
            TaskUrgency::None,
        );
        let future_id = future_row.task_id;
        let missing_id = Uuid::new_v4();

        // Filter is narrowed to today when the previous occurrence is completed and next_id lands on next_week.
        let mut model = ForecastUiModel::from_rows(
            today,
            now,
            vec![next_occ, future_row],
            ForecastFilterSelection::Day(today),
            false,
            None,
        );

        assert!(model.contains_task(next_id));
        assert!(!model.contains_visible_task(next_id));
        assert_eq!(
            model.first_date_for_task(next_id),
            Some(ForecastFilterSelection::Day(next_week))
        );
        assert_eq!(
            model.first_date_for_task(future_id),
            Some(ForecastFilterSelection::Future)
        );
        assert!(!model.contains_task(missing_id));
        assert_eq!(model.first_date_for_task(missing_id), None);

        assert!(model.select_and_reveal_task(next_id));
        assert_eq!(model.selected_task_id, Some(next_id));
        assert_eq!(model.filter, ForecastFilterSelection::Day(next_week));
        assert!(model.contains_visible_task(next_id));

        let mut harness = ForecastHarness {
            model,
            state: ForecastUiState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context();
        let mut target = Offscreen::new(960.0, 680.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "每周例会复盘"));
        // Expanded selected blue card renders the note preview line.
        assert!(has_text(&ctx, "下一期自动派生的重复任务备注"));
    }
}
