//! OmniFocus 4-inspired "预测" (Forecast) stage view (`F-51`, `OPT-15`).
//!
//! Renders strictly from an in-memory [`ForecastUiModel`] with zero SQLite I/O and emits typed
//! [`ForecastUiAction`] / [`ForecastAdvancedAction`] events for the enclosing application shell to
//! execute. Supports smooth virtualized scrolling over thousands of scheduled items, date-strip
//! filtering (`过去 / 今天 / 未来 N 天 / 未来`), deferred-availability toggle, Forecast Tag &
//! Flagged today-focus coordination popover (`OPT-15`), direct task-row-to-date-tile drag-and-drop
//! rescheduling (`OPT-15`), and selected blue task cards matching Fovea's desktop visual language.

use std::borrow::Cow;
use std::collections::{BTreeMap, HashSet};

use chrono::{Datelike, Duration, NaiveDate, NaiveDateTime, Weekday};
use cpui::accesskit::Role;
use cpui::{
    Align, Color, CursorIcon, Font, FontWeight, IconName, Key, KeyCode, Rect, Response, Style, Ui,
};
use fovea_core::storage::forecast::{
    ForecastAnchorSnapshot, ForecastCalendarDayCount, ForecastMonthDayCounts,
    mini_calendar_grid_dates,
};
use fovea_core::{
    DefaultTimes, EffectiveTaskAttributes, FloatingLocalDateTime,
    ForecastEntryKind as CoreForecastEntryKind, ForecastFocusItem, ForecastFocusReason,
    ForecastSnapshot, InheritanceSource, OrderMode, ProjectSummary, ScheduleKind, Tag, TagStatus,
    TagSummary, Task, TaskAvailability, TaskItemView, TaskLifecycleStatus, TaskUrgency,
    UtcTimestamp,
};
use uuid::Uuid;

use crate::appear::{AppearEntity, AppearSpec, AppearTracker, appear_reveal};
use crate::cleanup_grace::{
    CleanUpGraceState, CleanUpUiAction, GraceEntry, grace_row_style_with_palette,
    merge_grace_tasks_into_visible, render_cleanup_bar_pill_with_palette,
    render_grace_row_controls_with_palette, render_grace_title_with_palette,
};
use crate::context_menu::{ContextMenuState, Point, context_menu_trigger_point};
use crate::display_popover::{
    RowFieldVisibility, render_unselected_row_meta_chips_with_palette_and_defaults,
};
use crate::drag_drop::{
    ContainerTargetId, DragDropState, DragPayload, DropZoneKind, ForecastDateKind,
    drop_container_highlight_colors,
};
use crate::inline_edit::{
    InlineEditCommit, InlineEditContext, InlineOutlineState, InlinePlannedCommit,
    render_inline_meta_chips, render_inline_note_slot, render_inline_title_slot,
};
use crate::multi_select::ClickModifiers;
use crate::note_links::{
    DEFAULT_EXPANDED_NOTE_INDENT, ExpandedNoteCardAction, ExpandedNotesState, extract_note_urls,
    note_expand_toggle_button, render_inline_expanded_note_card_with_palette,
    render_note_link_pills_with_palette,
};
use crate::theme::{
    Palette, first_note_line, format_compact_schedule_for_kind, format_duration_short,
    schedule_matches_default_time, task_urgency,
};
use crate::widgets::{
    StatusCircleSpec, canvas_activated, clickable_meta_inline_item,
    completion_circle_button_with_spec, focusable_button_canvas, inherited_flag_chip,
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

/// Distinct violet accent for Forecast Tag badges and Today focus coordination headers (`OPT-15`).
const COLOR_FORECAST_TAG_LIGHT: Color = Color::hex(0x7F56D9);
const COLOR_FORECAST_TAG_DARK: Color = Color::hex(0xB692F6);

/// Soft cyan-blue accent used for Planned Date (`计划日期`, `OPT-17`) capsules and section headers
/// so planned commitments stay calm and distinct from red/amber deadline urgency.
const COLOR_PLANNED_LIGHT: Color = Color::hex(0x0284C7);
const COLOR_PLANNED_DARK: Color = Color::hex(0x38BDF8);

const fn planned_accent(dark: bool) -> Color {
    if dark {
        COLOR_PLANNED_DARK
    } else {
        COLOR_PLANNED_LIGHT
    }
}

/// SQLite `settings` key persisting the Forecast "添加或拖拽时设置" choice: the date field
/// ([`ForecastDateKind`]) assigned when a task is added from or dropped onto a Forecast day.
pub const SETTING_FORECAST_ASSIGN_DATE_KIND: &str = "forecast_assign_date_kind";

/// Default number of individual day tiles displayed in the Forecast date strip (today + next 8 days).
pub const DEFAULT_DATE_STRIP_DAYS: usize = 9;
/// Default number of future days grouped individually before folding into the `未来` section.
pub const DEFAULT_FORECAST_HORIZON_DAYS: usize = 14;

const DEFAULT_HEADER_SLOT_H: f32 = 38.0;
const DEFAULT_FOCUS_SUBHEADER_H: f32 = 30.0;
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
    /// Task planned for a past calendar date (`effective_planned_at < today`, `OPT-17`); shown softly
    /// without red overdue warning.
    PastPlanned,
    /// Task planned for the bucket's calendar date (`effective_planned_at`, `OPT-17`).
    PlannedOnDate,
    /// Flexible task surfaced under Today via Forecast Tag and/or Flagged (`OPT-15`).
    TodayFocus,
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

    /// Returns `true` when this entry represents a standalone planned-date item (`OPT-17`).
    pub const fn is_planned_related(self) -> bool {
        matches!(self, Self::PastPlanned | Self::PlannedOnDate)
    }

    /// Returns `true` when this entry belongs to Today's Forecast Tag / Flagged focus sub-list.
    pub const fn is_today_focus(self) -> bool {
        matches!(self, Self::TodayFocus)
    }
}

/// Selectable active tag option shown inside the Forecast Options popover (`OPT-15`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForecastTagOption {
    pub id: Uuid,
    pub title: String,
}

/// Configuration driving the Forecast Options popover and Today focus sub-section (`OPT-15`, `OPT-17`).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForecastOptionsConfig {
    /// Currently selected Forecast Tag UUID (`settings.forecast_tag_id`).
    pub forecast_tag_id: Option<Uuid>,
    /// Optional resolved display title for `forecast_tag_id`.
    pub forecast_tag_title: Option<String>,
    /// Whether effectively flagged tasks are surfaced under Today (`settings.forecast_show_flagged`).
    pub show_flagged: bool,
    /// Whether tasks with an effective planned date are shown in Forecast (`settings.forecast_show_planned`, default `true`).
    pub show_planned: bool,
    /// Date field assigned when adding a task from, or dropping one onto, a Forecast day
    /// (`settings.forecast_assign_date_kind`, default due).
    pub assign_date_kind: ForecastDateKind,
    /// Active non-on-hold tags available to pick as the Forecast Tag.
    pub available_tags: Vec<ForecastTagOption>,
}

impl Default for ForecastOptionsConfig {
    fn default() -> Self {
        Self {
            forecast_tag_id: None,
            forecast_tag_title: None,
            show_flagged: false,
            show_planned: true,
            assign_date_kind: ForecastDateKind::default(),
            available_tags: Vec::new(),
        }
    }
}

impl ForecastOptionsConfig {
    /// Returns the display title of the active Forecast Tag, resolving from `available_tags`
    /// if `forecast_tag_title` was not pre-populated.
    pub fn active_tag_title(&self) -> Option<&str> {
        if let Some(title) = self.forecast_tag_title.as_deref()
            && !title.trim().is_empty()
        {
            return Some(title);
        }
        let target_id = self.forecast_tag_id?;
        self.available_tags
            .iter()
            .find(|tag| tag.id == target_id)
            .map(|tag| tag.title.as_str())
    }

    /// Returns `true` when either a Forecast Tag is selected or `show_flagged` is enabled.
    pub const fn is_active(&self) -> bool {
        self.forecast_tag_id.is_some() || self.show_flagged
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
    /// Number of standalone planned-on-date entries in this bucket (`OPT-17`).
    pub planned_count: usize,
    /// Number of overdue entries in this bucket.
    pub overdue_count: usize,
    /// Number of flexible Today focus items (Forecast Tag / Flagged) surfaced in Today (`OPT-15`).
    pub focus_count: usize,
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
            planned_count: 0,
            overdue_count: 0,
            focus_count: 0,
            has_due_soon: false,
        }
    }

    /// Returns the total badge count shown on this tile given the current `show_deferred` toggle.
    pub const fn visible_count(&self, show_deferred: bool) -> usize {
        if show_deferred {
            self.overdue_count
                + self.due_count
                + self.deferred_count
                + self.planned_count
                + self.focus_count
        } else {
            self.overdue_count + self.due_count + self.planned_count + self.focus_count
        }
    }
}

/// Lightweight display model for a task row rendered inside the Forecast timeline.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ForecastTaskRow {
    pub task_id: Uuid,
    pub project_id: Option<Uuid>,
    pub parent_task_id: Option<Uuid>,
    pub title: String,
    pub note: Option<String>,
    pub project_title: Option<String>,
    pub tag_titles: Vec<String>,
    pub effective_due_at: Option<FloatingLocalDateTime>,
    pub effective_planned_at: Option<FloatingLocalDateTime>,
    pub effective_defer_at: Option<FloatingLocalDateTime>,
    pub estimated_minutes: Option<u32>,
    pub entry_kind: ForecastEntryKind,
    /// Whether this Forecast entry carries an effective planned date badge (`OPT-17`), including
    /// coalesced due+planned or past-due+past-planned items.
    pub has_planned: bool,
    /// Calendar date under which this entry is bucketed (for overdue tasks, the due date).
    pub schedule_date: NaiveDate,
    pub lifecycle_status: TaskLifecycleStatus,
    pub flagged: bool,
    pub inherited_flagged: bool,
    pub flag_inheritance_source: Option<InheritanceSource>,
    pub urgency: TaskUrgency,
    pub is_repeating: bool,
    pub is_action_group: bool,
    /// Whether this task carries the currently configured Forecast Tag (`OPT-15`).
    pub has_forecast_tag: bool,
    /// Classification when this row belongs to Today's Forecast Tag / Flagged focus sub-list.
    pub focus_reason: Option<ForecastFocusReason>,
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
        Self::from_task_item_with_forecast_tag(
            item,
            entry_kind,
            schedule_date,
            now_local,
            due_soon_days,
            None,
        )
    }

    /// Constructs a [`ForecastTaskRow`] from a hydrated [`TaskItemView`], marking
    /// [`Self::has_forecast_tag`] when the task carries `forecast_tag_id` (`OPT-15`).
    pub fn from_task_item_with_forecast_tag(
        item: &TaskItemView,
        entry_kind: ForecastEntryKind,
        schedule_date: NaiveDate,
        now_local: NaiveDateTime,
        due_soon_days: u32,
        forecast_tag_id: Option<Uuid>,
    ) -> Self {
        let urgency = task_urgency(item, now_local, due_soon_days);
        let has_forecast_tag =
            forecast_tag_id.is_some_and(|ft_id| item.tags.iter().any(|tag| tag.id == ft_id));
        Self {
            task_id: item.task.id,
            project_id: item.task.project_id,
            parent_task_id: item.task.parent_task_id,
            title: item.task.title.clone(),
            note: item.task.note.clone(),
            project_title: item.project_title.clone(),
            tag_titles: item.tags.iter().map(|tag| tag.title.clone()).collect(),
            effective_due_at: item.effective.effective_due_at.clone(),
            effective_planned_at: item.effective.effective_planned_at.clone(),
            effective_defer_at: item.effective.effective_defer_at.clone(),
            estimated_minutes: item.task.estimated_minutes,
            entry_kind,
            has_planned: entry_kind.is_planned_related(),
            schedule_date,
            lifecycle_status: item.task.lifecycle_status(),
            flagged: item.task.flagged,
            inherited_flagged: item.effective.inherited_flagged,
            flag_inheritance_source: item.effective.flag_inheritance_source,
            urgency,
            is_repeating: item.task.repeat_rule.is_some(),
            is_action_group: item.subtask_count > 0,
            has_forecast_tag,
            focus_reason: None,
        }
    }

    /// Constructs a Today focus [`ForecastTaskRow`] from a `fovea-core` [`ForecastFocusItem`] (`OPT-15`).
    pub fn from_focus_item(
        focus: &ForecastFocusItem,
        today: NaiveDate,
        now_local: NaiveDateTime,
        due_soon_days: u32,
    ) -> Self {
        let mut row = Self::from_task_item(
            &focus.task,
            ForecastEntryKind::TodayFocus,
            today,
            now_local,
            due_soon_days,
        );
        row.has_forecast_tag = focus.reason.has_forecast_tag();
        row.focus_reason = Some(focus.reason);
        row
    }

    /// Returns whether this row is effectively flagged (directly or inherited).
    pub const fn effective_flagged(&self) -> bool {
        self.flagged || self.inherited_flagged
    }

    /// Builds the unified [`StatusCircleSpec`] for this Forecast task row (`OPT-09`).
    pub(crate) const fn status_circle_spec(&self) -> StatusCircleSpec {
        self.status_circle_spec_with_status(self.lifecycle_status)
    }

    /// Builds the unified [`StatusCircleSpec`] with an explicit lifecycle status override
    /// (used for Clean Up grace rows so checked-off tasks render filled immediately, `OPT-23`).
    pub(crate) const fn status_circle_spec_with_status(
        &self,
        status: TaskLifecycleStatus,
    ) -> StatusCircleSpec {
        StatusCircleSpec::new(
            status,
            self.urgency,
            self.effective_flagged(),
            self.is_repeating,
            self.is_action_group,
        )
    }

    /// Synthesizes a fallback [`TaskItemView`] when the caller did not supply a hydrated
    /// `TaskItemView` in [`ForecastParityContext::task_views`], enabling Fluid Outline inline
    /// editing and unselected metadata chips to work cleanly even on lightweight models (`OPT-24`).
    pub(crate) fn to_fallback_task_item_view(
        &self,
        all_tags: &[TagSummary],
        due_soon_days: u32,
    ) -> TaskItemView {
        let epoch = UtcTimestamp::from_datetime(chrono::DateTime::UNIX_EPOCH)
            .expect("valid UNIX epoch timestamp");
        let completed_at =
            (self.lifecycle_status == TaskLifecycleStatus::Completed).then(|| epoch.clone());
        let dropped_at =
            (self.lifecycle_status == TaskLifecycleStatus::Dropped).then(|| epoch.clone());
        let tags: Vec<Tag> = self
            .tag_titles
            .iter()
            .map(|title| {
                all_tags
                    .iter()
                    .find(|summary| summary.tag.title == *title)
                    .map(|summary| summary.tag.clone())
                    .unwrap_or_else(|| Tag {
                        id: Uuid::nil(),
                        title: title.clone(),
                        sort_key: String::new(),
                        parent_tag_id: None,
                        status: TagStatus::Active,
                        children_mutually_exclusive: false,
                        created_at: epoch.clone(),
                        modified_at: epoch.clone(),
                        deleted_at: None,
                    })
            })
            .collect();
        let effective = EffectiveTaskAttributes {
            effective_defer_at: self.effective_defer_at.clone(),
            effective_planned_at: self.effective_planned_at.clone(),
            effective_due_at: self.effective_due_at.clone(),
            due_inherited: false,
            defer_inheritance_source: None,
            planned_inheritance_source: None,
            due_inheritance_source: None,
            own_flagged: self.flagged,
            inherited_flagged: self.inherited_flagged,
            flag_inheritance_source: self.flag_inheritance_source,
            effective_flagged: self.effective_flagged(),
        };
        let task = Task {
            id: self.task_id,
            title: self.title.clone(),
            note: self.note.clone(),
            project_id: self.project_id,
            parent_task_id: self.parent_task_id,
            order_mode: OrderMode::Parallel,
            sort_key: String::new(),
            defer_at: self.effective_defer_at.clone(),
            planned_at: self.effective_planned_at.clone(),
            due_at: self.effective_due_at.clone(),
            flagged: self.flagged,
            estimated_minutes: self.estimated_minutes,
            repeat_rule: None,
            notification_offsets_json: None,
            completed_at,
            dropped_at,
            created_at: epoch.clone(),
            modified_at: epoch,
            deleted_at: None,
        };
        TaskItemView {
            task,
            project_title: self.project_title.clone(),
            project_type: None,
            project_status: None,
            has_closed_ancestor: false,
            tags,
            effective,
            due_soon_days,
            availability: TaskAvailability::Available,
            block_reason: None,
            is_next_action: false,
            subtask_count: u32::from(self.is_action_group),
            completed_subtask_count: 0,
            depth: 0,
        }
    }
}

/// Complete read-only view model driving [`render_forecast_stage`] and [`render_forecast_stage_advanced`].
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
    /// Open tasks whose `effective_planned_at` is in the past (`OPT-17`); kept distinct from
    /// `overdue_tasks` so they are rendered softly without red overdue alerts.
    pub past_planned_tasks: Vec<ForecastTaskRow>,
    pub scheduled_tasks: Vec<ForecastTaskRow>,
    /// Forecast Tag & Flagged popover options (`OPT-15`).
    pub options: ForecastOptionsConfig,
    /// Deduplicated flexible tasks surfaced in Today's coordination sub-list (`OPT-15`).
    pub today_focus_tasks: Vec<ForecastTaskRow>,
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

    /// Builds a [`ForecastUiModel`] directly from a `fovea-core` [`ForecastSnapshot`] (`OPT-15`),
    /// preserving Forecast Tag badges on scheduled rows and hydrating `today_focus_tasks`.
    #[allow(clippy::too_many_arguments)]
    pub fn from_snapshot(
        snapshot: &ForecastSnapshot,
        available_tags: Vec<ForecastTagOption>,
        now_local: NaiveDateTime,
        due_soon_days: u32,
        filter: ForecastFilterSelection,
        show_deferred: bool,
        selected_task_id: Option<Uuid>,
    ) -> Self {
        let mut rows = Vec::new();
        for item in &snapshot.view.past_overdue {
            let mut row = ForecastTaskRow::from_task_item_with_forecast_tag(
                &item.task,
                ForecastEntryKind::Overdue,
                item.bucket_time.date(),
                now_local,
                due_soon_days,
                snapshot.forecast_tag_id,
            );
            row.has_planned = item.has_planned;
            rows.push(row);
        }
        for item in &snapshot.view.past_planned {
            let mut row = ForecastTaskRow::from_task_item_with_forecast_tag(
                &item.task,
                ForecastEntryKind::PastPlanned,
                item.bucket_time.date(),
                now_local,
                due_soon_days,
                snapshot.forecast_tag_id,
            );
            row.has_planned = true;
            rows.push(row);
        }
        for bucket in &snapshot.view.days {
            for item in &bucket.items {
                let kind = match item.kind {
                    CoreForecastEntryKind::Due => ForecastEntryKind::DueOnDate,
                    CoreForecastEntryKind::DeferredAvailable => ForecastEntryKind::DeferredOnDate,
                    CoreForecastEntryKind::DeferredAndDue => ForecastEntryKind::BothDueAndDeferred,
                };
                let mut row = ForecastTaskRow::from_task_item_with_forecast_tag(
                    &item.task,
                    kind,
                    bucket.date,
                    now_local,
                    due_soon_days,
                    snapshot.forecast_tag_id,
                );
                row.has_planned = item.has_planned;
                rows.push(row);
            }
            for item in &bucket.planned_items {
                let mut row = ForecastTaskRow::from_task_item_with_forecast_tag(
                    &item.task,
                    ForecastEntryKind::PlannedOnDate,
                    bucket.date,
                    now_local,
                    due_soon_days,
                    snapshot.forecast_tag_id,
                );
                row.has_planned = true;
                rows.push(row);
            }
        }
        for item in &snapshot.view.future {
            let kind = match item.kind {
                CoreForecastEntryKind::Due => ForecastEntryKind::DueOnDate,
                CoreForecastEntryKind::DeferredAvailable => ForecastEntryKind::DeferredOnDate,
                CoreForecastEntryKind::DeferredAndDue => ForecastEntryKind::BothDueAndDeferred,
            };
            let mut row = ForecastTaskRow::from_task_item_with_forecast_tag(
                &item.task,
                kind,
                item.bucket_time.date(),
                now_local,
                due_soon_days,
                snapshot.forecast_tag_id,
            );
            row.has_planned = item.has_planned;
            rows.push(row);
        }
        for item in &snapshot.view.future_planned {
            let mut row = ForecastTaskRow::from_task_item_with_forecast_tag(
                &item.task,
                ForecastEntryKind::PlannedOnDate,
                item.bucket_time.date(),
                now_local,
                due_soon_days,
                snapshot.forecast_tag_id,
            );
            row.has_planned = true;
            rows.push(row);
        }

        let focus_rows: Vec<ForecastTaskRow> = snapshot
            .today_focus_items
            .iter()
            .map(|focus| {
                ForecastTaskRow::from_focus_item(
                    focus,
                    snapshot.view.today,
                    now_local,
                    due_soon_days,
                )
            })
            .collect();

        let forecast_tag_title = snapshot.forecast_tag_id.and_then(|id| {
            available_tags
                .iter()
                .find(|tag| tag.id == id)
                .map(|tag| tag.title.clone())
        });

        let options = ForecastOptionsConfig {
            forecast_tag_id: snapshot.forecast_tag_id,
            forecast_tag_title,
            show_flagged: snapshot.include_flagged,
            show_planned: snapshot.include_planned,
            // Not part of the core snapshot; the shell applies it via `with_assign_date_kind`.
            assign_date_kind: ForecastDateKind::default(),
            available_tags,
        };

        let horizon_days = (snapshot.view.horizon_days as usize).max(DEFAULT_DATE_STRIP_DAYS);
        Self::from_rows_with_horizon(
            snapshot.view.today,
            now_local,
            rows,
            filter,
            show_deferred,
            selected_task_id,
            DEFAULT_DATE_STRIP_DAYS,
            horizon_days,
        )
        .with_options_and_focus(options, focus_rows)
    }

    /// Attaches OPT-15 Forecast Options and Today focus rows to an existing [`ForecastUiModel`],
    /// defensively deduplicating against `overdue_tasks` and Today's regular scheduled tasks and
    /// updating Today's `focus_count`.
    pub fn with_options_and_focus(
        mut self,
        options: ForecastOptionsConfig,
        focus_tasks: Vec<ForecastTaskRow>,
    ) -> Self {
        let active_tag_title = options.active_tag_title().map(str::to_string);
        if let Some(tag_title) = active_tag_title.as_deref() {
            for row in self
                .overdue_tasks
                .iter_mut()
                .chain(self.past_planned_tasks.iter_mut())
                .chain(self.scheduled_tasks.iter_mut())
            {
                if row.tag_titles.iter().any(|t| t == tag_title) {
                    row.has_forecast_tag = true;
                }
            }
        }

        let mut existing_today_or_overdue: HashSet<Uuid> = self
            .overdue_tasks
            .iter()
            .chain(self.past_planned_tasks.iter())
            .map(|row| row.task_id)
            .collect();
        for row in &self.scheduled_tasks {
            if row.schedule_date == self.today {
                existing_today_or_overdue.insert(row.task_id);
            }
        }

        let mut seen_focus: HashSet<Uuid> = HashSet::new();
        let mut deduped_focus = Vec::new();
        for mut row in focus_tasks {
            if existing_today_or_overdue.contains(&row.task_id) || !seen_focus.insert(row.task_id) {
                continue;
            }
            row.entry_kind = ForecastEntryKind::TodayFocus;
            row.schedule_date = self.today;
            deduped_focus.push(row);
        }

        if let Some(today_summary) = self.day_summaries.first_mut() {
            today_summary.focus_count = deduped_focus.len();
        }
        self.options = options;
        self.today_focus_tasks = deduped_focus;
        self
    }

    /// Sets the date field that Forecast "add" controls and day drops assign
    /// ([`SETTING_FORECAST_ASSIGN_DATE_KIND`]).
    pub const fn with_assign_date_kind(mut self, kind: ForecastDateKind) -> Self {
        self.options.assign_date_kind = kind;
        self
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
        let mut past_planned_tasks = Vec::new();
        let mut scheduled_tasks = Vec::new();
        let mut today_focus_tasks = Vec::new();

        for row in rows {
            if row.entry_kind == ForecastEntryKind::Overdue {
                past_summary.overdue_count += 1;
                overdue_tasks.push(row);
                continue;
            }
            if row.entry_kind == ForecastEntryKind::PastPlanned {
                past_summary.planned_count += 1;
                past_planned_tasks.push(row);
                continue;
            }
            if row.entry_kind == ForecastEntryKind::TodayFocus {
                today_focus_tasks.push(row);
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

        if let Some(today_summary) = day_summaries.first_mut() {
            today_summary.focus_count = today_focus_tasks.len();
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
            past_planned_tasks,
            scheduled_tasks,
            options: ForecastOptionsConfig::default(),
            today_focus_tasks,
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

    /// Returns the number of standalone planned items scheduled for today (`OPT-17`).
    pub fn today_planned_count(&self) -> usize {
        self.day_summaries.first().map_or(0, |s| s.planned_count)
    }

    /// Returns the number of flexible Today focus items (Forecast Tag / Flagged) (`OPT-15`).
    pub fn today_focus_count(&self) -> usize {
        self.today_focus_tasks.len()
    }

    /// Returns the target date used when clicking the header `+ 新建当日…` quick-add button.
    pub fn quick_add_target_date(&self) -> NaiveDate {
        match self.filter {
            ForecastFilterSelection::Day(date) => date,
            ForecastFilterSelection::All
            | ForecastFilterSelection::PastOverdue
            | ForecastFilterSelection::Future => self.today,
        }
    }

    /// Returns `true` if `task_id` exists anywhere in this Forecast model (overdue, past planned,
    /// scheduled, or Today focus), regardless of the active date-strip filter.
    pub fn contains_task(&self, task_id: Uuid) -> bool {
        self.overdue_tasks.iter().any(|r| r.task_id == task_id)
            || self.past_planned_tasks.iter().any(|r| r.task_id == task_id)
            || self.scheduled_tasks.iter().any(|r| r.task_id == task_id)
            || self.today_focus_tasks.iter().any(|r| r.task_id == task_id)
    }

    /// Builds a [`ForecastUiModel`] from a [`ForecastAnchorSnapshot`] (`OPT-26`), ensuring all
    /// tasks scheduled on `anchor.anchor_date` (even when `anchor_date` lies beyond the default
    /// 14-day horizon or in the past) are available for rendering when filtered to that day.
    #[allow(clippy::too_many_arguments)]
    pub fn from_anchor_snapshot(
        anchor: &ForecastAnchorSnapshot,
        available_tags: Vec<ForecastTagOption>,
        now_local: NaiveDateTime,
        due_soon_days: u32,
        filter: ForecastFilterSelection,
        show_deferred: bool,
        selected_task_id: Option<Uuid>,
    ) -> Self {
        let mut model = Self::from_snapshot(
            &anchor.snapshot,
            available_tags,
            now_local,
            due_soon_days,
            filter,
            show_deferred,
            selected_task_id,
        );

        let anchor_date = anchor.anchor_date;
        let forecast_tag_id = anchor.snapshot.forecast_tag_id;
        let mut present_on_anchor: HashSet<Uuid> = model
            .overdue_tasks
            .iter()
            .chain(model.past_planned_tasks.iter())
            .chain(model.scheduled_tasks.iter())
            .filter(|row| row.schedule_date == anchor_date)
            .map(|row| row.task_id)
            .collect();

        for item in &anchor.anchor_bucket.items {
            if !present_on_anchor.insert(item.task.task.id) {
                continue;
            }
            let kind = if !item.task.is_effectively_closed()
                && matches!(
                    item.kind,
                    CoreForecastEntryKind::Due | CoreForecastEntryKind::DeferredAndDue
                )
                && item.bucket_time.to_naive() < now_local
            {
                ForecastEntryKind::Overdue
            } else {
                match item.kind {
                    CoreForecastEntryKind::Due => ForecastEntryKind::DueOnDate,
                    CoreForecastEntryKind::DeferredAvailable => ForecastEntryKind::DeferredOnDate,
                    CoreForecastEntryKind::DeferredAndDue => ForecastEntryKind::BothDueAndDeferred,
                }
            };
            let mut row = ForecastTaskRow::from_task_item_with_forecast_tag(
                &item.task,
                kind,
                anchor_date,
                now_local,
                due_soon_days,
                forecast_tag_id,
            );
            row.has_planned = item.has_planned;
            if kind == ForecastEntryKind::Overdue {
                model.overdue_tasks.push(row);
            } else {
                model.scheduled_tasks.push(row);
            }
        }
        for item in &anchor.anchor_bucket.planned_items {
            if !present_on_anchor.insert(item.task.task.id) {
                continue;
            }
            let kind = if anchor_date < model.today {
                ForecastEntryKind::PastPlanned
            } else {
                ForecastEntryKind::PlannedOnDate
            };
            let mut row = ForecastTaskRow::from_task_item_with_forecast_tag(
                &item.task,
                kind,
                anchor_date,
                now_local,
                due_soon_days,
                forecast_tag_id,
            );
            row.has_planned = true;
            if kind == ForecastEntryKind::PastPlanned {
                model.past_planned_tasks.push(row);
            } else {
                model.scheduled_tasks.push(row);
            }
        }

        model
    }

    /// Merges recently-closed grace tasks from `grace` back into their corresponding Forecast
    /// buckets so checked-off tasks remain dimmed in-place with a `[撤回]` button (`OPT-23`).
    pub fn merge_grace_tasks<F>(
        &mut self,
        grace: &CleanUpGraceState,
        due_soon_days: u32,
        mut lookup: F,
    ) where
        F: FnMut(Uuid) -> Option<TaskItemView>,
    {
        if grace.is_empty() {
            return;
        }

        // First, sync lifecycle_status for any grace task already present in the model.
        for row in self
            .overdue_tasks
            .iter_mut()
            .chain(self.past_planned_tasks.iter_mut())
            .chain(self.scheduled_tasks.iter_mut())
            .chain(self.today_focus_tasks.iter_mut())
        {
            if let Some(entry) = grace.get(row.task_id) {
                row.lifecycle_status = entry.closed_status;
            }
        }

        // Classify any missing grace entries into their corresponding Forecast bucket.
        let mut missing_overdue: Vec<Uuid> = Vec::new();
        let mut missing_past_planned: Vec<Uuid> = Vec::new();
        let mut missing_scheduled: Vec<(Uuid, ForecastTaskRow)> = Vec::new();
        let mut missing_focus: Vec<(Uuid, ForecastTaskRow)> = Vec::new();
        let mut resolved_map: std::collections::HashMap<Uuid, ForecastTaskRow> =
            std::collections::HashMap::new();

        for entry in grace.entries() {
            if self.contains_task(entry.task_id) {
                continue;
            }
            let Some(item) = lookup(entry.task_id) else {
                continue;
            };
            let due = item.effective.effective_due_at.clone();
            let defer = item.effective.effective_defer_at.clone();
            let planned = if self.options.show_planned {
                item.effective.effective_planned_at.clone()
            } else {
                None
            };

            let (kind, schedule_date, has_planned) = if let Some(due_dt) = &due {
                let d_date = due_dt.date();
                let same_planned = planned.as_ref().is_some_and(|p| p.date() == d_date);
                if due_dt.to_naive() < self.now_local {
                    (
                        ForecastEntryKind::Overdue,
                        d_date,
                        planned.as_ref().is_some_and(|p| p.date() < self.today),
                    )
                } else if defer.as_ref().is_some_and(|df| df.date() == d_date) {
                    (ForecastEntryKind::BothDueAndDeferred, d_date, same_planned)
                } else {
                    (ForecastEntryKind::DueOnDate, d_date, same_planned)
                }
            } else if let Some(planned_dt) = &planned {
                let p_date = planned_dt.date();
                if p_date < self.today {
                    (ForecastEntryKind::PastPlanned, p_date, true)
                } else {
                    (ForecastEntryKind::PlannedOnDate, p_date, true)
                }
            } else if let Some(defer_dt) = &defer
                && defer_dt.date() >= self.today
            {
                (ForecastEntryKind::DeferredOnDate, defer_dt.date(), false)
            } else {
                (ForecastEntryKind::TodayFocus, self.today, false)
            };

            let mut row = ForecastTaskRow::from_task_item_with_forecast_tag(
                &item,
                kind,
                schedule_date,
                self.now_local,
                due_soon_days,
                self.options.forecast_tag_id,
            );
            row.lifecycle_status = entry.closed_status;
            row.has_planned = has_planned;

            match kind {
                ForecastEntryKind::Overdue => {
                    missing_overdue.push(entry.task_id);
                    resolved_map.insert(entry.task_id, row);
                }
                ForecastEntryKind::PastPlanned => {
                    missing_past_planned.push(entry.task_id);
                    resolved_map.insert(entry.task_id, row);
                }
                ForecastEntryKind::TodayFocus => {
                    missing_focus.push((entry.task_id, row));
                }
                ForecastEntryKind::DueOnDate
                | ForecastEntryKind::DeferredOnDate
                | ForecastEntryKind::BothDueAndDeferred
                | ForecastEntryKind::PlannedOnDate => {
                    missing_scheduled.push((entry.task_id, row));
                }
            }
        }

        if !missing_overdue.is_empty() {
            let overdue_ids: HashSet<Uuid> = missing_overdue.into_iter().collect();
            let existing = std::mem::take(&mut self.overdue_tasks);
            self.overdue_tasks = merge_grace_tasks_into_visible(
                grace,
                existing,
                |r| r.task_id,
                |id| {
                    overdue_ids
                        .contains(&id)
                        .then(|| resolved_map.get(&id).cloned())
                        .flatten()
                },
            );
        }
        if !missing_past_planned.is_empty() {
            let pp_ids: HashSet<Uuid> = missing_past_planned.into_iter().collect();
            let existing = std::mem::take(&mut self.past_planned_tasks);
            self.past_planned_tasks = merge_grace_tasks_into_visible(
                grace,
                existing,
                |r| r.task_id,
                |id| {
                    pp_ids
                        .contains(&id)
                        .then(|| resolved_map.get(&id).cloned())
                        .flatten()
                },
            );
        }
        if !missing_scheduled.is_empty() {
            let sched_map: std::collections::HashMap<Uuid, ForecastTaskRow> =
                missing_scheduled.into_iter().collect();
            let existing = std::mem::take(&mut self.scheduled_tasks);
            self.scheduled_tasks = merge_grace_tasks_into_visible(
                grace,
                existing,
                |r| r.task_id,
                |id| sched_map.get(&id).cloned(),
            );
        }
        if !missing_focus.is_empty() {
            let focus_map: std::collections::HashMap<Uuid, ForecastTaskRow> =
                missing_focus.into_iter().collect();
            let existing = std::mem::take(&mut self.today_focus_tasks);
            self.today_focus_tasks = merge_grace_tasks_into_visible(
                grace,
                existing,
                |r| r.task_id,
                |id| focus_map.get(&id).cloned(),
            );
        }
    }

    /// Returns the ordered deduplicated visible task UUIDs matching the current timeline filter
    /// (for `Shift+Click` range selection and `Ctrl+A` select-all, `OPT-23`).
    pub fn visible_task_ids(&self) -> Vec<Uuid> {
        let strip_days = self.strip_days.clamp(7, 10);
        let horizon_days = self.horizon_days.max(strip_days);
        let strip_end_exclusive = self.today + Duration::days(strip_days as i64);
        let horizon_end_exclusive = self.today + Duration::days(horizon_days as i64);

        let mut ids = Vec::new();
        let mut seen = HashSet::new();
        let mut push_id = |id: Uuid| {
            if seen.insert(id) {
                ids.push(id);
            }
        };

        let include_overdue = matches!(
            self.filter,
            ForecastFilterSelection::All | ForecastFilterSelection::PastOverdue
        );
        if include_overdue {
            for row in &self.overdue_tasks {
                push_id(row.task_id);
            }
            if self.options.show_planned {
                for row in &self.past_planned_tasks {
                    push_id(row.task_id);
                }
            }
        }

        let mut by_day: BTreeMap<NaiveDate, Vec<Uuid>> = BTreeMap::new();
        let mut future_ids: Vec<Uuid> = Vec::new();

        if let ForecastFilterSelection::Day(target_date) = self.filter {
            for row in &self.overdue_tasks {
                if row.schedule_date == target_date {
                    by_day.entry(target_date).or_default().push(row.task_id);
                }
            }
            if self.options.show_planned {
                for row in &self.past_planned_tasks {
                    if row.schedule_date == target_date {
                        by_day.entry(target_date).or_default().push(row.task_id);
                    }
                }
            }
        }

        for row in &self.scheduled_tasks {
            if !self.show_deferred && row.entry_kind == ForecastEntryKind::DeferredOnDate {
                continue;
            }
            if !self.options.show_planned && row.entry_kind == ForecastEntryKind::PlannedOnDate {
                continue;
            }
            match self.filter {
                ForecastFilterSelection::PastOverdue => continue,
                ForecastFilterSelection::Day(target_date) => {
                    if row.schedule_date == target_date {
                        by_day.entry(target_date).or_default().push(row.task_id);
                    }
                }
                ForecastFilterSelection::Future => {
                    if row.schedule_date >= strip_end_exclusive {
                        future_ids.push(row.task_id);
                    }
                }
                ForecastFilterSelection::All => {
                    if row.schedule_date < horizon_end_exclusive {
                        by_day
                            .entry(row.schedule_date)
                            .or_default()
                            .push(row.task_id);
                    } else {
                        future_ids.push(row.task_id);
                    }
                }
            }
        }

        let include_today_focus = !self.today_focus_tasks.is_empty()
            && (self.filter == ForecastFilterSelection::All
                || self.filter == ForecastFilterSelection::Day(self.today));
        if include_today_focus {
            by_day.entry(self.today).or_default();
        }

        for (date, group) in by_day {
            for id in group {
                push_id(id);
            }
            if date == self.today && include_today_focus {
                for row in &self.today_focus_tasks {
                    push_id(row.task_id);
                }
            }
        }

        for id in future_ids {
            push_id(id);
        }

        ids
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
        if include_overdue
            && (self.overdue_tasks.iter().any(|r| r.task_id == task_id)
                || (self.options.show_planned
                    && self.past_planned_tasks.iter().any(|r| r.task_id == task_id)))
        {
            return true;
        }
        if let ForecastFilterSelection::Day(target_date) = self.filter
            && (self
                .overdue_tasks
                .iter()
                .any(|r| r.task_id == task_id && r.schedule_date == target_date)
                || (self.options.show_planned
                    && self
                        .past_planned_tasks
                        .iter()
                        .any(|r| r.task_id == task_id && r.schedule_date == target_date)))
        {
            return true;
        }
        if self.filter == ForecastFilterSelection::PastOverdue {
            return false;
        }
        let include_today_focus = self.filter == ForecastFilterSelection::All
            || self.filter == ForecastFilterSelection::Day(self.today);
        if include_today_focus && self.today_focus_tasks.iter().any(|r| r.task_id == task_id) {
            return true;
        }
        self.scheduled_tasks.iter().any(|row| {
            if row.task_id != task_id {
                return false;
            }
            if !self.show_deferred && row.entry_kind == ForecastEntryKind::DeferredOnDate {
                return false;
            }
            if !self.options.show_planned && row.entry_kind == ForecastEntryKind::PlannedOnDate {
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
        if self.overdue_tasks.iter().any(|r| r.task_id == task_id)
            || (self.options.show_planned
                && self.past_planned_tasks.iter().any(|r| r.task_id == task_id))
        {
            return Some(ForecastFilterSelection::PastOverdue);
        }
        if self.today_focus_tasks.iter().any(|r| r.task_id == task_id) {
            return Some(ForecastFilterSelection::Day(self.today));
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
        let today_planned = self.today_planned_count();
        let today_def = self.today_deferred_count();
        let today_focus = self.today_focus_count();

        let mut parts = Vec::with_capacity(5);
        if overdue > 0 {
            parts.push(format!("{overdue} 项已逾期"));
        }
        if today_due > 0 {
            parts.push(format!("今天 {today_due} 项截止"));
        }
        if self.options.show_planned && today_planned > 0 {
            parts.push(format!("{today_planned} 项今日计划"));
        }
        if self.show_deferred && today_def > 0 {
            parts.push(format!("{today_def} 项今日生效"));
        }
        if today_focus > 0 {
            parts.push(format!("{today_focus} 项今日统筹"));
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
        ForecastEntryKind::PastPlanned | ForecastEntryKind::PlannedOnDate => {
            summary.planned_count += 1;
        }
        ForecastEntryKind::TodayFocus => {
            summary.focus_count += 1;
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
    /// Create a new task whose `kind` date field is set to the given local date.
    CreateTaskOnDate {
        date: NaiveDate,
        kind: ForecastDateKind,
    },
    /// Open the right-hand inspector and focus a specific field for `task_id`.
    OpenInspectorField {
        task_id: Uuid,
        field: ForecastInspectorField,
    },
    /// Open the desktop right-click context menu for a Forecast task row (`OPT-03`).
    ContextMenuTask { task_id: Uuid, anchor: Point },
}

/// Extended OPT-15 user actions emitted by [`render_forecast_stage_advanced`].
///
/// Kept as a companion enum to [`ForecastUiAction`] so existing callers matching
/// [`ForecastUiAction`] remain source-compatible while integration shells handle Forecast Tag,
/// Flagged inclusion, and drag-to-date-tile date assignment cleanly.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForecastAdvancedAction {
    /// Select or clear the persistent Forecast Tag (`settings.forecast_tag_id`).
    SetForecastTag(Option<Uuid>),
    /// Toggle surfacing effectively flagged tasks under Today (`settings.forecast_show_flagged`).
    SetShowFlagged(bool),
    /// Toggle displaying tasks with an effective planned date (`settings.forecast_show_planned`, `OPT-17`).
    SetShowPlanned(bool),
    /// Choose the date field that adding or dropping a task on a Forecast day assigns
    /// (`settings.forecast_assign_date_kind`).
    SetAssignDateKind(ForecastDateKind),
    /// Move a task's `kind` date field to `target_date` after dropping it onto a Forecast date
    /// tile (`OPT-15`).
    AssignTaskDate {
        task_id: Uuid,
        target_date: NaiveDate,
        kind: ForecastDateKind,
    },
}

/// Combined frame output emitted by [`render_forecast_stage_advanced`] (`OPT-15`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ForecastStageOutput {
    /// Core Forecast stage interactions.
    pub actions: Vec<ForecastUiAction>,
    /// OPT-15 Forecast Options and drag-reschedule interactions.
    pub advanced_actions: Vec<ForecastAdvancedAction>,
}

/// Optional lookup callback hydrating recently-closed Clean Up grace tasks (`OPT-23`).
pub type ForecastGraceLookupFn<'a> = &'a dyn Fn(Uuid) -> Option<TaskItemView>;

/// Enhanced Forecast rendering context aligning Forecast with `OPT-23` (multi-select & Clean Up
/// grace buffer) and `OPT-24` (Fluid Outline inline editing, inline note expansion/URL pills,
/// and configurable unselected row display fields).
pub struct ForecastParityContext<'a> {
    /// Multi-selected task UUIDs (`OPT-23`). When empty or `len() <= 1`, renders as single-select.
    pub selected_task_ids: &'a HashSet<Uuid>,
    /// Active post-completion Clean Up grace buffer (`OPT-23`).
    pub cleanup_grace: Option<&'a CleanUpGraceState>,
    /// Optional lookup callback hydrating grace entries absent from the filtered Forecast model.
    pub grace_task_lookup: Option<ForecastGraceLookupFn<'a>>,
    /// Hydrated `TaskItemView` records for inline editing & row metadata chips (falls back cleanly
    /// to synthesizing from [`ForecastTaskRow`] when absent).
    pub task_views: &'a [TaskItemView],
    /// Fluid Outline inline editing state machine (`OPT-24` / `OPT-05`).
    pub inline_edit: Option<&'a mut InlineOutlineState>,
    /// Cached project summaries for inline Project chip popovers (`OPT-24`).
    pub all_projects: &'a [ProjectSummary],
    /// Cached tag summaries for inline Tags chip popovers (`OPT-24`).
    pub all_tags: &'a [TagSummary],
    /// Due-soon highlight threshold in days (`settings.due_soon_days`, default `2`).
    pub due_soon_days: u32,
    /// Inline expanded full-note reading state (`OPT-24` / `OPT-08`).
    pub expanded_notes: Option<&'a ExpandedNotesState>,
    /// Unselected task row metadata field visibility configuration (`OPT-24` / `OPT-11`).
    pub row_field_visibility: RowFieldVisibility,
    /// User-configured default wall-clock times folded in compact schedule chips.
    pub default_times: DefaultTimes,
}

impl<'a> ForecastParityContext<'a> {
    /// Creates a [`ForecastParityContext`] with sensible defaults (`RowFieldVisibility::default()`,
    /// `due_soon_days = 2`) ready for chaining builder methods.
    pub fn new(selected_task_ids: &'a HashSet<Uuid>) -> Self {
        Self {
            selected_task_ids,
            cleanup_grace: None,
            grace_task_lookup: None,
            task_views: &[],
            inline_edit: None,
            all_projects: &[],
            all_tags: &[],
            due_soon_days: 2,
            expanded_notes: None,
            row_field_visibility: RowFieldVisibility::default(),
            default_times: DefaultTimes::FACTORY,
        }
    }

    /// Attaches the active [`CleanUpGraceState`] (`OPT-23`).
    pub const fn with_cleanup_grace(mut self, grace: &'a CleanUpGraceState) -> Self {
        self.cleanup_grace = Some(grace);
        self
    }

    /// Attaches an optional lookup callback for hydrating grace tasks into Forecast buckets (`OPT-23`).
    pub fn with_grace_task_lookup(mut self, lookup: ForecastGraceLookupFn<'a>) -> Self {
        self.grace_task_lookup = Some(lookup);
        self
    }

    /// Attaches hydrated [`TaskItemView`] records for the active view (`OPT-24`).
    pub const fn with_task_views(mut self, task_views: &'a [TaskItemView]) -> Self {
        self.task_views = task_views;
        self
    }

    /// Attaches the Fluid Outline [`InlineOutlineState`] state machine (`OPT-24`).
    pub fn with_inline_edit(mut self, inline_edit: &'a mut InlineOutlineState) -> Self {
        self.inline_edit = Some(inline_edit);
        self
    }

    /// Attaches cached project and tag summaries for inline metadata chip popovers (`OPT-24`).
    pub const fn with_projects_and_tags(
        mut self,
        all_projects: &'a [ProjectSummary],
        all_tags: &'a [TagSummary],
    ) -> Self {
        self.all_projects = all_projects;
        self.all_tags = all_tags;
        self
    }

    /// Sets the active `due_soon_days` threshold.
    pub const fn with_due_soon_days(mut self, due_soon_days: u32) -> Self {
        self.due_soon_days = due_soon_days;
        self
    }

    /// Attaches the [`ExpandedNotesState`] for inline note expansion & URL pills (`OPT-24`).
    pub const fn with_expanded_notes(mut self, expanded_notes: &'a ExpandedNotesState) -> Self {
        self.expanded_notes = Some(expanded_notes);
        self
    }

    /// Sets the active unselected row metadata [`RowFieldVisibility`] (`OPT-24`).
    pub const fn with_row_field_visibility(mut self, visibility: RowFieldVisibility) -> Self {
        self.row_field_visibility = visibility;
        self
    }

    /// Sets the active user [`DefaultTimes`] folded in compact schedule chips.
    pub const fn with_default_times(mut self, default_times: DefaultTimes) -> Self {
        self.default_times = default_times;
        self
    }
}

/// Extended `OPT-23` / `OPT-24` user interactions emitted by [`render_forecast_stage_parity`].
#[derive(Debug, Clone, PartialEq)]
pub enum ForecastParityAction {
    /// Task row clicked with desktop selection modifiers (`Ctrl/Cmd+Click`, `Shift+Click`, plain).
    SelectTaskWithModifiers {
        task_id: Uuid,
        modifiers: ClickModifiers,
    },
    /// User activated the header `清理 (N) · Ctrl+K` pill to clean up buffered closed tasks (`OPT-23`).
    CleanUpGraceNow,
    /// User activated the row-end `[撤回]` button to restore a buffered closed task (`OPT-23`).
    RevertGraceTask(Uuid),
    /// User toggled inline full-note reading expansion via the note icon or card「收起」(`OPT-24`).
    ToggleExpandedNote(Uuid),
    /// User clicked「编辑」on an expanded inline note reading card (`OPT-24`).
    EditExpandedNote(Uuid),
    /// User clicked a validated `http://` / `https://` hyperlink capsule in a note (`OPT-24`).
    OpenNoteUrl(String),
    /// Fluid Outline inline edit commit (title, note, project, tags, due, defer) (`OPT-24`).
    InlineCommit(InlineEditCommit),
    /// Fluid Outline inline planned-date commit (`OPT-24` / `OPT-17`).
    InlinePlannedCommit(InlinePlannedCommit),
}

/// Complete frame output emitted by [`render_forecast_stage_parity`] (`OPT-23` + `OPT-24`).
#[derive(Debug, Clone, PartialEq, Default)]
pub struct ForecastParityOutput {
    /// Core Forecast stage interactions.
    pub actions: Vec<ForecastUiAction>,
    /// OPT-15 / OPT-17 Forecast Options & drag-reschedule interactions.
    pub advanced_actions: Vec<ForecastAdvancedAction>,
    /// OPT-23 / OPT-24 multi-select, Clean Up grace, inline edit, and note expand/URL actions.
    pub parity_actions: Vec<ForecastParityAction>,
    /// Ordered deduplicated visible task UUIDs for `Shift+Click` range selection & `Ctrl+A`.
    pub visible_task_order: Vec<Uuid>,
}

/// In-memory UI state for the Forecast left secondary sidebar mini month calendar (`OPT-26`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForecastMiniCalendarState {
    /// Currently displayed calendar year (e.g. `2026`).
    pub display_year: i32,
    /// Currently displayed calendar month (`1..=12`).
    pub display_month: u32,
    /// Currently selected Forecast filter bucket or specific calendar date.
    pub selected_filter: ForecastFilterSelection,
}

impl ForecastMiniCalendarState {
    /// Initializes mini calendar state focused on `today`'s month with `All` filter.
    pub fn for_today(today: NaiveDate) -> Self {
        Self {
            display_year: today.year(),
            display_month: today.month(),
            selected_filter: ForecastFilterSelection::All,
        }
    }

    /// Creates mini calendar state for an explicit `(year, month)` and active filter.
    pub fn new(year: i32, month: u32, selected_filter: ForecastFilterSelection) -> Self {
        Self {
            display_year: year,
            display_month: month.clamp(1, 12),
            selected_filter,
        }
    }

    /// Navigates the displayed calendar backward by one month (wrapping January -> December).
    pub fn prev_month(&mut self) {
        if self.display_month <= 1 {
            self.display_year = self.display_year.saturating_sub(1);
            self.display_month = 12;
        } else {
            self.display_month -= 1;
        }
    }

    /// Navigates the displayed calendar forward by one month (wrapping December -> January).
    pub fn next_month(&mut self) {
        if self.display_month >= 12 {
            self.display_year = self.display_year.saturating_add(1);
            self.display_month = 1;
        } else {
            self.display_month += 1;
        }
    }

    /// Jumps both the displayed month and selected filter to `date`.
    pub fn jump_to_date(&mut self, date: NaiveDate) {
        self.display_year = date.year();
        self.display_month = date.month();
        self.selected_filter = ForecastFilterSelection::Day(date);
    }

    /// Jumps the displayed month to `today` and selects `ForecastFilterSelection::Day(today)`.
    pub fn jump_to_today(&mut self, today: NaiveDate) {
        self.jump_to_date(today);
    }

    /// Synchronizes state from an external filter change (e.g. top date strip click or history nav).
    pub fn sync_from_filter(&mut self, filter: ForecastFilterSelection) {
        self.selected_filter = filter;
        if let ForecastFilterSelection::Day(date) = filter {
            self.display_year = date.year();
            self.display_month = date.month();
        }
    }

    /// Formats the compact Chinese month title (`YYYY年M月`, e.g. `2026年12月`).
    pub fn month_title(&self) -> String {
        format!("{}年{}月", self.display_year, self.display_month)
    }

    /// Returns all 42 consecutive [`NaiveDate`] cells (Mon..Sun × 6 rows) for the displayed month.
    pub fn grid_dates(&self) -> Vec<NaiveDate> {
        mini_calendar_grid_dates(self.display_year, self.display_month)
    }
}

/// User interaction emitted by [`render_forecast_mini_calendar_sidebar`] (`OPT-26`).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForecastMiniCalendarAction {
    /// Displayed month changed via `<`, `>`, `今天`, or clicking an adjacent-month cell; host
    /// shell should refresh [`ForecastMonthDayCounts`] for `(year, month)`.
    MonthChanged { year: i32, month: u32 },
    /// User selected a shortcut overview slot (`PastOverdue`, `Day(today)`, `Future`, `All`) or a
    /// concrete calendar date (`Day(date)` — including dates beyond the default 14-day horizon).
    SelectFilter(ForecastFilterSelection),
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
    focus_subheader_h: f32,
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
            focus_subheader_h: DEFAULT_FOCUS_SUBHEADER_H,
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
    PastPlanned,
    Day(NaiveDate),
    TodayFocus,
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
    FocusSubHeader {
        title: String,
        count: usize,
        accent: Color,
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
    render_forecast_stage_internal(ui, model, state, appear, context_menu, None, None, false)
        .actions
}

/// Renders the full OPT-15 Forecast stage with:
/// - Topbar compact "预测选项" popover for choosing a Forecast Tag and toggling Flagged inclusion
/// - Today's deduplicated Forecast Tag / Flagged focus sub-section
/// - Direct task-row-to-date-tile drag-and-drop rescheduling wired to `drag_drop`
///
/// The enclosing host shell owns `drag_drop.begin_frame(ui)` before rendering and
/// `drag_drop.end_frame_with_forecast(ui)` + `render_drag_ghost_overlay` afterward so dragging
/// works consistently across both Forecast date tiles and workspace sidebar targets.
pub fn render_forecast_stage_advanced(
    ui: &mut Ui<'_>,
    model: &ForecastUiModel,
    state: &mut ForecastUiState,
    appear: Option<&mut AppearTracker>,
    context_menu: Option<&ContextMenuState>,
    drag_drop: Option<&mut DragDropState>,
) -> ForecastStageOutput {
    let out = render_forecast_stage_internal(
        ui,
        model,
        state,
        appear,
        context_menu,
        drag_drop,
        None,
        true,
    );
    ForecastStageOutput {
        actions: out.actions,
        advanced_actions: out.advanced_actions,
    }
}

/// Renders the full parity Forecast stage (`OPT-15` + `OPT-17` + `OPT-23` + `OPT-24`) with:
/// - Multi-selection (`Ctrl/Cmd+Click`, `Shift+Click`, consistent blue highlight across selected rows)
/// - Post-completion Clean Up grace buffer (header `清理 (N) · Ctrl+K` pill + dimmed strikethrough + `[撤回]`)
/// - Fluid Outline inline editing (double-click / `F2` title, inline multiline note, anchored project/tags/due/defer/planned popovers)
/// - Inline note reading card toggle + clickable `🔗` URL hyperlink pills
/// - Configurable unselected task row metadata chips (`RowFieldVisibility`)
/// - Direct task-row-to-date-tile / mini-calendar drag-and-drop rescheduling
pub fn render_forecast_stage_parity(
    ui: &mut Ui<'_>,
    model: &ForecastUiModel,
    state: &mut ForecastUiState,
    appear: Option<&mut AppearTracker>,
    context_menu: Option<&ContextMenuState>,
    drag_drop: Option<&mut DragDropState>,
    parity: &mut ForecastParityContext<'_>,
) -> ForecastParityOutput {
    render_forecast_stage_internal(
        ui,
        model,
        state,
        appear,
        context_menu,
        drag_drop,
        Some(parity),
        true,
    )
}

/// Renders the Forecast left secondary sidebar "迷你月历" (Mini Month Calendar, `OPT-26`) with:
/// - Compact top month navigation bar (`<`, `YYYY年M月`, `今天`, `>`)
/// - Shortcut overview slots (`过去 / 逾期`, `今天`, `未来`) with count pills
/// - Standard 7-column (一..日) × 6-row calendar grid highlighting Today, selected date,
///   due/overdue red/amber dots, and planned/deferred cyan/slate micro-dots
/// - Cross-week / cross-month drag-and-drop rescheduling: every concrete date cell registers
///   [`DropZoneKind::ForecastDateTile`] and renders a crisp drop highlight border on hover.
pub fn render_forecast_mini_calendar_sidebar(
    ui: &mut Ui<'_>,
    model: &ForecastUiModel,
    cal_state: &mut ForecastMiniCalendarState,
    month_counts: Option<&ForecastMonthDayCounts>,
    width: f32,
    mut drag_drop: Option<&mut DragDropState>,
) -> Vec<ForecastMiniCalendarAction> {
    let theme = ui.theme();
    let palette = Palette::from_theme(&theme);
    let accent = forecast_accent(palette.is_dark);
    let drag_active = drag_drop.as_deref().is_some_and(DragDropState::is_dragging);
    let mut actions = Vec::new();

    // Keep selected_filter synchronized with the authoritative Forecast model filter.
    cal_state.selected_filter = model.filter;
    let active_filter = model.filter;

    let past_planned_visible = if model.options.show_planned {
        month_counts.map_or(model.past_summary.planned_count, |mc| {
            mc.total_past_planned_count
        })
    } else {
        0
    };
    let past_overdue_count = month_counts.map_or(model.past_summary.overdue_count, |mc| {
        mc.total_overdue_count
    });
    let past_total = past_overdue_count + past_planned_visible;

    let today_count = model.day_summaries.first().map_or(0, |summary| {
        let base = summary.visible_count(model.show_deferred);
        if model.options.show_planned {
            base
        } else {
            base.saturating_sub(summary.planned_count)
        }
    });
    let future_count = {
        let base = model.future_summary.visible_count(model.show_deferred);
        if model.options.show_planned {
            base
        } else {
            base.saturating_sub(model.future_summary.planned_count)
        }
    };

    let fallback_counts = if month_counts.is_none() {
        Some(build_fallback_calendar_counts(model))
    } else {
        None
    };

    let grid_dates = cal_state.grid_dates();
    let sidebar_w = width.max(204.0);
    let inner_w = (sidebar_w - 20.0).max(168.0);
    let cell_w = ((inner_w - 6.0 * 2.0) / 7.0).floor().max(22.0);

    ui.column()
        .w(sidebar_w)
        .h_fill()
        .bg(palette.outline_bg)
        .overflow_hidden()
        .children(|ui| {
            // 1. Sidebar header
            ui.row()
                .w_fill()
                .px(12)
                .py(10)
                .gap(6)
                .items_center()
                .bg(palette.outline_header_bg)
                .children(|ui| {
                    ui.icon(IconName::Calendar).size(14).text_color(accent);
                    ui.text("预测日历")
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_secondary)
                        .w_fill()
                        .truncate();
                    if active_filter != ForecastFilterSelection::All
                        && ui
                            .button("全部")
                            .ghost()
                            .small()
                            .aria_label("迷你月历显示全部时间轴")
                            .clicked()
                    {
                        cal_state.selected_filter = ForecastFilterSelection::All;
                        actions.push(ForecastMiniCalendarAction::SelectFilter(
                            ForecastFilterSelection::All,
                        ));
                    }
                });

            ui.container(Style::default().w_fill().h(1).bg(palette.row_divider));

            // 2. Shortcut overview slots: 过去 / 逾期, 今天, 未来
            ui.column()
                .w_fill()
                .px(10)
                .pt(8)
                .pb(8)
                .gap(3)
                .children(|ui| {
                    let past_badge_color = if past_overdue_count > 0 {
                        palette.overdue
                    } else if past_planned_visible > 0 {
                        planned_accent(palette.is_dark)
                    } else {
                        palette.text_muted
                    };
                    let (past_clicked, _) = render_mini_cal_shortcut_row(
                        ui,
                        &palette,
                        accent,
                        inner_w,
                        MiniCalShortcutSpec {
                            aria_label: "迷你月历快捷：过去与逾期",
                            icon: IconName::Alert,
                            label: "过去 / 逾期",
                            count: past_total,
                            badge_color: past_badge_color,
                            selected: active_filter == ForecastFilterSelection::PastOverdue,
                            drop_hovered: false,
                        },
                    );
                    if past_clicked && !drag_active {
                        let next =
                            toggle_filter(active_filter, ForecastFilterSelection::PastOverdue);
                        cal_state.selected_filter = next;
                        actions.push(ForecastMiniCalendarAction::SelectFilter(next));
                    }

                    let today_drop_hovered = drag_drop.as_deref().is_some_and(|dd| {
                        dd.is_container_highlighted(ContainerTargetId::ForecastDateTile(
                            model.today,
                        ))
                    });
                    let (today_clicked, today_resp) = render_mini_cal_shortcut_row(
                        ui,
                        &palette,
                        accent,
                        inner_w,
                        MiniCalShortcutSpec {
                            aria_label: "迷你月历快捷：今天",
                            icon: IconName::Calendar,
                            label: "今天",
                            count: today_count,
                            badge_color: if today_count > 0 {
                                accent
                            } else {
                                palette.text_muted
                            },
                            selected: active_filter == ForecastFilterSelection::Day(model.today),
                            drop_hovered: today_drop_hovered,
                        },
                    );
                    if let Some(dd) = drag_drop.as_deref_mut() {
                        dd.register_drop_zone(
                            today_resp.rect(),
                            DropZoneKind::ForecastDateTile {
                                date: model.today,
                                assign: model.options.assign_date_kind,
                            },
                        );
                    }
                    if today_clicked && !drag_active {
                        let next =
                            toggle_filter(active_filter, ForecastFilterSelection::Day(model.today));
                        let prev_ym = (cal_state.display_year, cal_state.display_month);
                        cal_state.selected_filter = next;
                        if next == ForecastFilterSelection::Day(model.today) {
                            cal_state.display_year = model.today.year();
                            cal_state.display_month = model.today.month();
                            if (cal_state.display_year, cal_state.display_month) != prev_ym {
                                actions.push(ForecastMiniCalendarAction::MonthChanged {
                                    year: cal_state.display_year,
                                    month: cal_state.display_month,
                                });
                            }
                        }
                        actions.push(ForecastMiniCalendarAction::SelectFilter(next));
                    }

                    let (future_clicked, _) = render_mini_cal_shortcut_row(
                        ui,
                        &palette,
                        accent,
                        inner_w,
                        MiniCalShortcutSpec {
                            aria_label: "迷你月历快捷：未来",
                            icon: IconName::Clock,
                            label: "未来",
                            count: future_count,
                            badge_color: if future_count > 0 {
                                palette.text_secondary
                            } else {
                                palette.text_muted
                            },
                            selected: active_filter == ForecastFilterSelection::Future,
                            drop_hovered: false,
                        },
                    );
                    if future_clicked && !drag_active {
                        let next = toggle_filter(active_filter, ForecastFilterSelection::Future);
                        cal_state.selected_filter = next;
                        actions.push(ForecastMiniCalendarAction::SelectFilter(next));
                    }
                });

            ui.container(Style::default().w_fill().h(1).bg(palette.row_divider));

            // 3. Compact Month Navigation Bar: < | YYYY年M月 | 今天 | >
            let month_title = cal_state.month_title();
            ui.row()
                .w_fill()
                .px(10)
                .pt(10)
                .pb(6)
                .gap(4)
                .items_center()
                .children(|ui| {
                    if render_mini_cal_nav_icon_button(
                        ui,
                        &palette,
                        IconName::ChevronLeft,
                        "上个月",
                        "切换到上一个月",
                    ) && !drag_active
                    {
                        cal_state.prev_month();
                        actions.push(ForecastMiniCalendarAction::MonthChanged {
                            year: cal_state.display_year,
                            month: cal_state.display_month,
                        });
                    }

                    ui.row()
                        .w_fill()
                        .justify_center()
                        .items_center()
                        .children(|ui| {
                            ui.text(&month_title)
                                .text_size(12.5)
                                .font_semibold()
                                .text_color(palette.text_primary)
                                .truncate();
                        });

                    if render_mini_cal_today_button(ui, &palette, accent) && !drag_active {
                        let prev_ym = (cal_state.display_year, cal_state.display_month);
                        cal_state.jump_to_today(model.today);
                        if (cal_state.display_year, cal_state.display_month) != prev_ym {
                            actions.push(ForecastMiniCalendarAction::MonthChanged {
                                year: cal_state.display_year,
                                month: cal_state.display_month,
                            });
                        }
                        actions.push(ForecastMiniCalendarAction::SelectFilter(
                            ForecastFilterSelection::Day(model.today),
                        ));
                    }

                    if render_mini_cal_nav_icon_button(
                        ui,
                        &palette,
                        IconName::ChevronRight,
                        "下个月",
                        "切换到下一个月",
                    ) && !drag_active
                    {
                        cal_state.next_month();
                        actions.push(ForecastMiniCalendarAction::MonthChanged {
                            year: cal_state.display_year,
                            month: cal_state.display_month,
                        });
                    }
                });

            // 4. Weekday header row (一..日)
            const WEEKDAYS: [&str; 7] = ["一", "二", "三", "四", "五", "六", "日"];
            ui.row()
                .w_fill()
                .px(10)
                .pb(4)
                .gap(2)
                .items_center()
                .children(|ui| {
                    for (col_idx, wd) in WEEKDAYS.iter().enumerate() {
                        let is_weekend = col_idx >= 5;
                        ui.row()
                            .w(cell_w)
                            .justify_center()
                            .items_center()
                            .children(|ui| {
                                ui.text(*wd).text_size(10.5).font_medium().text_color(
                                    if is_weekend {
                                        palette.text_muted.alpha(0.75)
                                    } else {
                                        palette.text_muted
                                    },
                                );
                            });
                    }
                });

            // 5. Standard 7-column × 6-row compact calendar grid (42 concrete drop zones)
            ui.column().w_fill().px(10).gap(2).children(|ui| {
                for week in 0..6 {
                    ui.row().w_fill().gap(2).items_center().children(|ui| {
                        for col in 0..7 {
                            let idx = week * 7 + col;
                            let Some(&date) = grid_dates.get(idx) else {
                                continue;
                            };
                            let in_current_month = date.year() == cal_state.display_year
                                && date.month() == cal_state.display_month;
                            let is_today = date == model.today;
                            let is_selected = active_filter == ForecastFilterSelection::Day(date);
                            let drop_hovered = drag_drop.as_deref().is_some_and(|dd| {
                                dd.is_container_highlighted(ContainerTargetId::ForecastDateTile(
                                    date,
                                ))
                            });
                            let day_count = month_counts
                                .and_then(|mc| mc.counts_for(date).copied())
                                .or_else(|| {
                                    fallback_counts
                                        .as_ref()
                                        .and_then(|map| map.get(&date).copied())
                                })
                                .unwrap_or(ForecastCalendarDayCount {
                                    date,
                                    ..ForecastCalendarDayCount::default()
                                });

                            let (cell_clicked, cell_resp) =
                                ui.key(("forecast_mini_cal_cell", date), |ui| {
                                    render_mini_cal_day_cell(
                                        ui,
                                        &palette,
                                        accent,
                                        cell_w,
                                        MiniCalDayCellSpec {
                                            date,
                                            today: model.today,
                                            in_current_month,
                                            is_today,
                                            is_selected,
                                            drop_hovered,
                                            counts: day_count,
                                            show_deferred: model.show_deferred,
                                            show_planned: model.options.show_planned,
                                        },
                                    )
                                });

                            // Register every concrete calendar cell as a ForecastDateTile drop zone.
                            if let Some(dd) = drag_drop.as_deref_mut() {
                                dd.register_drop_zone(
                                    cell_resp.rect(),
                                    DropZoneKind::ForecastDateTile {
                                        date,
                                        assign: model.options.assign_date_kind,
                                    },
                                );
                            }

                            if cell_clicked && !drag_active {
                                let prev_ym = (cal_state.display_year, cal_state.display_month);
                                if !in_current_month {
                                    cal_state.display_year = date.year();
                                    cal_state.display_month = date.month();
                                    if (cal_state.display_year, cal_state.display_month) != prev_ym
                                    {
                                        actions.push(ForecastMiniCalendarAction::MonthChanged {
                                            year: cal_state.display_year,
                                            month: cal_state.display_month,
                                        });
                                    }
                                }
                                let next = toggle_filter(
                                    active_filter,
                                    ForecastFilterSelection::Day(date),
                                );
                                cal_state.selected_filter = next;
                                actions.push(ForecastMiniCalendarAction::SelectFilter(next));
                            }
                        }
                    });
                }
            });

            // 6. Compact legend & cross-month drag hint
            ui.column()
                .w_fill()
                .px(12)
                .pt(10)
                .pb(10)
                .gap(4)
                .children(|ui| {
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        render_mini_cal_legend_dot(ui, &palette, accent, "截止/逾期");
                        if model.options.show_planned {
                            render_mini_cal_legend_dot(
                                ui,
                                &palette,
                                planned_accent(palette.is_dark),
                                "计划",
                            );
                        }
                        if model.show_deferred {
                            render_mini_cal_legend_dot(
                                ui,
                                &palette,
                                deferred_accent(palette.is_dark),
                                "推迟",
                            );
                        }
                    });
                    ui.text("拖放任务至任意日期可跨月改期")
                        .text_size(10.5)
                        .text_color(palette.text_muted.alpha(0.85))
                        .truncate();
                });
        });

    actions
}

struct MiniCalShortcutSpec {
    aria_label: &'static str,
    icon: IconName,
    label: &'static str,
    count: usize,
    badge_color: Color,
    selected: bool,
    drop_hovered: bool,
}

fn render_mini_cal_shortcut_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    width: f32,
    spec: MiniCalShortcutSpec,
) -> (bool, Response) {
    const H: f32 = 28.0;
    let count_str = if spec.count > 99 {
        "99+".to_string()
    } else {
        spec.count.to_string()
    };

    let resp = focusable_button_canvas(ui, width, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(spec.aria_label)
        .aria_value(&count_str)
        .rounded(7)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { width };
            let h = if raw_h > 1.0 { raw_h } else { H };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let drop_hl = drop_container_highlight_colors(palette.is_dark);

            let (bg, border) = if spec.drop_hovered {
                (
                    palette
                        .outline_bg
                        .mix(drop_hl.accent, if palette.is_dark { 0.28 } else { 0.14 }),
                    Some((2.0, drop_hl.border)),
                )
            } else if spec.selected {
                (
                    palette
                        .outline_bg
                        .mix(accent, if palette.is_dark { 0.24 } else { 0.12 }),
                    Some((1.0, accent.alpha(0.45))),
                )
            } else if pressed {
                (palette.toolbar_pressed, None)
            } else if hovered {
                (palette.row_hover, None)
            } else {
                (Color::hex(0x000000).alpha(0.0), None)
            };

            if let Some((bw, border_col)) = border {
                p.rounded(Rect::new(0.0, 0.0, w, h), 7.0, border_col);
                p.rounded(
                    Rect::new(bw, bw, (w - bw * 2.0).max(0.0), (h - bw * 2.0).max(0.0)),
                    (7.0 - bw).max(1.0),
                    bg,
                );
            } else {
                p.rounded(Rect::new(0.0, 0.0, w, h), 7.0, bg);
            }

            let fg = if spec.drop_hovered {
                drop_hl.accent
            } else if spec.selected {
                accent
            } else {
                palette.text_primary
            };
            let icon_color = if spec.drop_hovered {
                drop_hl.accent
            } else if spec.selected {
                accent
            } else if spec.count > 0 {
                spec.badge_color
            } else {
                palette.text_muted
            };
            p.icon(
                spec.icon,
                Rect::new(8.0, (h - 13.0) * 0.5, 13.0, 13.0),
                icon_color,
            );
            let font = if spec.selected || spec.drop_hovered {
                Font::ui(12.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(12.0)
            };
            p.text(font, (27.0, (h - 14.0) * 0.5), spec.label, fg);

            // Right count capsule
            let badge_font = Font::ui(10.5).weight(FontWeight::SEMIBOLD);
            let num_w = p.measure(badge_font, &count_str);
            let pill_w = (num_w + 10.0).max(20.0);
            let pill_h = 17.0;
            let pill_x = (w - pill_w - 6.0).max(28.0);
            let pill_y = (h - pill_h) * 0.5;
            let pill_bg = if spec.count > 0 {
                spec.badge_color
                    .alpha(if palette.is_dark { 0.24 } else { 0.13 })
            } else {
                palette.outline_badge_bg
            };
            let pill_fg = if spec.count > 0 {
                spec.badge_color
            } else {
                palette.text_muted
            };
            p.rounded(Rect::new(pill_x, pill_y, pill_w, pill_h), 8.5, pill_bg);
            p.text(
                badge_font,
                (pill_x + (pill_w - num_w) * 0.5, pill_y + 2.0),
                &count_str,
                pill_fg,
            );
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    (canvas_activated(ui, &resp, false), resp)
}

fn render_mini_cal_nav_icon_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    icon: IconName,
    aria_label: &str,
    tooltip: &str,
) -> bool {
    const SIZE: f32 = 24.0;
    let resp = focusable_button_canvas(ui, SIZE, SIZE, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .rounded(6)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            if pressed {
                p.rounded(
                    Rect::new(0.0, 0.0, SIZE, SIZE),
                    6.0,
                    palette.toolbar_pressed,
                );
            } else if hovered {
                p.rounded(Rect::new(0.0, 0.0, SIZE, SIZE), 6.0, palette.toolbar_hover);
            }
            let fg = if hovered || pressed {
                palette.text_primary
            } else {
                palette.text_secondary
            };
            p.icon(icon, Rect::new(5.0, 5.0, 14.0, 14.0), fg);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

fn render_mini_cal_today_button(ui: &mut Ui<'_>, palette: &Palette, accent: Color) -> bool {
    const W: f32 = 38.0;
    const H: f32 = 22.0;
    let resp = focusable_button_canvas(ui, W, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label("回到今天")
        .rounded(6)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let bg = if pressed {
                accent.alpha(if palette.is_dark { 0.30 } else { 0.18 })
            } else if hovered {
                accent.alpha(if palette.is_dark { 0.22 } else { 0.12 })
            } else {
                accent.alpha(if palette.is_dark { 0.14 } else { 0.08 })
            };
            p.rounded(Rect::new(0.0, 0.0, W, H), 6.0, accent.alpha(0.35));
            p.rounded(Rect::new(1.0, 1.0, W - 2.0, H - 2.0), 5.0, bg);
            let font = Font::ui(11.0).weight(FontWeight::SEMIBOLD);
            let tw = p.measure(font, "今天");
            p.text(font, (((W - tw) * 0.5).max(2.0), 4.0), "今天", accent);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, "快速回到今天所在月份并选中今日");
    canvas_activated(ui, &resp, false)
}

struct MiniCalDayCellSpec {
    date: NaiveDate,
    today: NaiveDate,
    in_current_month: bool,
    is_today: bool,
    is_selected: bool,
    drop_hovered: bool,
    counts: ForecastCalendarDayCount,
    show_deferred: bool,
    show_planned: bool,
}

fn render_mini_cal_day_cell(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    cell_w: f32,
    spec: MiniCalDayCellSpec,
) -> (bool, Response) {
    const CELL_H: f32 = 32.0;
    let day_num = spec.date.day().to_string();
    let aria_label = format!("迷你月历日期：{}", spec.date.format("%Y-%m-%d"));
    let visible_total = spec
        .counts
        .visible_count(spec.show_deferred, spec.show_planned);
    let aria_value = if visible_total == 0 {
        "无安排".to_string()
    } else {
        format!("{visible_total} 项安排")
    };

    let mut dots: Vec<Color> = Vec::with_capacity(3);
    if spec.counts.overdue_count > 0 {
        dots.push(palette.overdue);
    } else if spec.counts.due_count > 0 {
        dots.push(if spec.is_today {
            palette.due_soon
        } else {
            accent
        });
    }
    if spec.show_planned && spec.counts.planned_count > 0 {
        dots.push(planned_accent(palette.is_dark));
    }
    if spec.show_deferred && spec.counts.deferred_count > 0 {
        dots.push(deferred_accent(palette.is_dark));
    }

    let resp = focusable_button_canvas(ui, cell_w, CELL_H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(&aria_label)
        .aria_value(&aria_value)
        .rounded(6)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { cell_w };
            let h = if raw_h > 1.0 { raw_h } else { CELL_H };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let drop_hl = drop_container_highlight_colors(palette.is_dark);

            let bg = if spec.drop_hovered {
                palette
                    .outline_bg
                    .mix(drop_hl.accent, if palette.is_dark { 0.32 } else { 0.16 })
            } else if spec.is_selected {
                palette
                    .outline_bg
                    .mix(accent, if palette.is_dark { 0.28 } else { 0.14 })
            } else if pressed {
                palette.toolbar_pressed
            } else if hovered {
                palette.row_hover
            } else if spec.is_today {
                palette
                    .outline_bg
                    .mix(accent, if palette.is_dark { 0.14 } else { 0.08 })
            } else {
                Color::hex(0x000000).alpha(0.0)
            };

            let border = if spec.drop_hovered {
                Some((2.0, drop_hl.border))
            } else if spec.is_selected {
                Some((
                    1.5,
                    if palette.is_dark {
                        accent
                    } else {
                        COLOR_FORECAST_ROSE
                    },
                ))
            } else if spec.is_today {
                Some((1.0, accent.alpha(0.55)))
            } else {
                None
            };

            if let Some((bw, b_col)) = border {
                p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, b_col);
                p.rounded(
                    Rect::new(bw, bw, (w - bw * 2.0).max(0.0), (h - bw * 2.0).max(0.0)),
                    (6.0 - bw).max(1.0),
                    bg,
                );
            } else {
                p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);
            }

            let num_font = if spec.is_today || spec.is_selected || spec.drop_hovered {
                Font::ui(11.5).weight(FontWeight::BOLD)
            } else {
                Font::ui(11.5)
            };
            let num_color = if spec.drop_hovered {
                drop_hl.accent
            } else if spec.is_today {
                accent
            } else if spec.is_selected || spec.in_current_month {
                palette.text_primary
            } else {
                palette.text_muted.alpha(0.52)
            };
            let num_w = p.measure(num_font, &day_num);
            p.text(
                num_font,
                (((w - num_w) * 0.5).max(1.0), 5.0),
                &day_num,
                num_color,
            );

            // Micro-dots centered below day number
            if !dots.is_empty() {
                let dot_d = 4.0;
                let dot_gap = 2.5;
                let total_w =
                    (dots.len() as f32) * dot_d + ((dots.len().saturating_sub(1)) as f32) * dot_gap;
                let mut cur_x = ((w - total_w) * 0.5).max(2.0);
                let dot_y = h - 7.5;
                for &dot_col in &dots {
                    let effective_col = if spec.in_current_month || spec.drop_hovered {
                        dot_col
                    } else {
                        dot_col.alpha(0.60)
                    };
                    p.rounded(
                        Rect::new(cur_x, dot_y, dot_d, dot_d),
                        dot_d * 0.5,
                        effective_col,
                    );
                    cur_x += dot_d + dot_gap;
                }
            }
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    let tooltip = format!(
        "{} · {} 逾期 / {} 截止 / {} 计划 / {} 推迟（可拖入任务改期）",
        format_day_heading(spec.date, spec.today),
        spec.counts.overdue_count,
        spec.counts.due_count,
        spec.counts.planned_count,
        spec.counts.deferred_count,
    );
    ui.tooltip(&resp, &tooltip);
    (canvas_activated(ui, &resp, false), resp)
}

fn render_mini_cal_legend_dot(ui: &mut Ui<'_>, palette: &Palette, color: Color, label: &str) {
    ui.row().gap(4).items_center().children(|ui| {
        ui.canvas(6, 6).paint(move |p| {
            p.rounded(Rect::new(0.5, 0.5, 5.0, 5.0), 2.5, color);
        });
        ui.text(label)
            .text_size(10.5)
            .text_color(palette.text_muted);
    });
}

fn build_fallback_calendar_counts(
    model: &ForecastUiModel,
) -> BTreeMap<NaiveDate, ForecastCalendarDayCount> {
    let mut map: BTreeMap<NaiveDate, ForecastCalendarDayCount> = BTreeMap::new();
    for row in &model.overdue_tasks {
        let entry = map
            .entry(row.schedule_date)
            .or_insert(ForecastCalendarDayCount {
                date: row.schedule_date,
                ..ForecastCalendarDayCount::default()
            });
        entry.overdue_count += 1;
        if row.has_planned {
            entry.planned_count += 1;
        }
    }
    for row in &model.past_planned_tasks {
        let entry = map
            .entry(row.schedule_date)
            .or_insert(ForecastCalendarDayCount {
                date: row.schedule_date,
                ..ForecastCalendarDayCount::default()
            });
        entry.planned_count += 1;
    }
    for row in &model.scheduled_tasks {
        let entry = map
            .entry(row.schedule_date)
            .or_insert(ForecastCalendarDayCount {
                date: row.schedule_date,
                ..ForecastCalendarDayCount::default()
            });
        match row.entry_kind {
            ForecastEntryKind::Overdue => entry.overdue_count += 1,
            ForecastEntryKind::DueOnDate => entry.due_count += 1,
            ForecastEntryKind::DeferredOnDate => entry.deferred_count += 1,
            ForecastEntryKind::BothDueAndDeferred => {
                entry.due_count += 1;
                entry.deferred_count += 1;
            }
            ForecastEntryKind::PastPlanned | ForecastEntryKind::PlannedOnDate => {
                entry.planned_count += 1;
            }
            ForecastEntryKind::TodayFocus => {}
        }
        if row.has_planned && !row.entry_kind.is_planned_related() {
            entry.planned_count += 1;
        }
    }
    map
}

#[allow(clippy::too_many_arguments)]
fn render_forecast_stage_internal(
    ui: &mut Ui<'_>,
    model: &ForecastUiModel,
    state: &mut ForecastUiState,
    appear: Option<&mut AppearTracker>,
    context_menu: Option<&ContextMenuState>,
    mut drag_drop: Option<&mut DragDropState>,
    parity: Option<&mut ForecastParityContext<'_>>,
    enable_options_popover: bool,
) -> ForecastParityOutput {
    let theme = ui.theme();
    let palette = Palette::from_theme(&theme);
    let accent = forecast_accent(palette.is_dark);
    let mut actions = Vec::new();
    let mut advanced_actions = Vec::new();
    let mut parity_actions = Vec::new();

    // If Clean Up grace holds recently-closed tasks not yet merged into `model`, transparently
    // merge them into their corresponding Forecast buckets via `grace_task_lookup` / `task_views`.
    let effective_model: Cow<'_, ForecastUiModel> = if let Some(pctx) = parity.as_deref()
        && let Some(grace) = pctx.cleanup_grace
        && !grace.is_empty()
    {
        let needs_merge = grace.entries().iter().any(|entry| {
            !model.contains_task(entry.task_id)
                || model
                    .overdue_tasks
                    .iter()
                    .chain(model.past_planned_tasks.iter())
                    .chain(model.scheduled_tasks.iter())
                    .chain(model.today_focus_tasks.iter())
                    .any(|r| {
                        r.task_id == entry.task_id && r.lifecycle_status != entry.closed_status
                    })
        });
        if needs_merge {
            let mut merged = model.clone();
            merged.merge_grace_tasks(grace, pctx.due_soon_days, |id| {
                pctx.grace_task_lookup
                    .and_then(|lookup| lookup(id))
                    .or_else(|| pctx.task_views.iter().find(|v| v.task.id == id).cloned())
            });
            Cow::Owned(merged)
        } else {
            Cow::Borrowed(model)
        }
    } else {
        Cow::Borrowed(model)
    };

    let visible_task_order = effective_model.visible_task_ids();

    ui.column().fill().bg(palette.stage_bg).children(|ui| {
        // 1. Large red Forecast stage header + stats subtitle + Clean Up pill + Forecast Options + deferred toggle & quick add
        render_forecast_header(
            ui,
            &palette,
            accent,
            &effective_model,
            enable_options_popover,
            parity.as_deref().and_then(|p| p.cleanup_grace),
            &mut actions,
            &mut advanced_actions,
            &mut parity_actions,
        );

        // 2. Horizontal OmniFocus Forecast Date Strip (concrete date tiles accept dragged tasks)
        render_forecast_date_strip(
            ui,
            &palette,
            accent,
            &effective_model,
            drag_drop.as_deref_mut(),
            &mut actions,
        );

        // Subtle divider between date strip and timeline list
        ui.container(Style::default().w_fill().h(1).bg(palette.row_divider));

        // Active filter status pill bar when narrowed to a single tile
        if effective_model.filter != ForecastFilterSelection::All {
            render_active_filter_bar(ui, &palette, accent, &effective_model, &mut actions);
        }

        // 3. Virtualized grouped schedule task list
        render_forecast_timeline(
            ui,
            &palette,
            accent,
            &effective_model,
            state,
            appear,
            context_menu,
            drag_drop,
            parity,
            &mut actions,
            &mut parity_actions,
        );
    });

    ForecastParityOutput {
        actions,
        advanced_actions,
        parity_actions,
        visible_task_order,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_forecast_header(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &ForecastUiModel,
    enable_options_popover: bool,
    cleanup_grace: Option<&CleanUpGraceState>,
    actions: &mut Vec<ForecastUiAction>,
    advanced_actions: &mut Vec<ForecastAdvancedAction>,
    parity_actions: &mut Vec<ForecastParityAction>,
) {
    let subtitle = model.header_subtitle();
    let quick_date = model.quick_add_target_date();
    let quick_kind = model.options.assign_date_kind;
    let quick_add_label = if quick_date == model.today {
        format!("新建今日{}", quick_kind.short_label())
    } else {
        format!(
            "新建 {}/{} {}",
            quick_date.month(),
            quick_date.day(),
            quick_kind.short_label()
        )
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

            // Right-aligned Clean Up pill + Forecast Options popover + deferred toggle + quick add CTA
            ui.row().gap(8).items_center().children(|ui| {
                if let Some(grace) = cleanup_grace
                    && grace.pending_count() > 0
                    && matches!(
                        render_cleanup_bar_pill_with_palette(
                            ui,
                            palette,
                            grace.pending_count(),
                            grace.mode(),
                        ),
                        Some(CleanUpUiAction::CleanUpNow)
                    )
                {
                    parity_actions.push(ForecastParityAction::CleanUpGraceNow);
                }

                if enable_options_popover {
                    render_forecast_options_control(ui, palette, &model.options, advanced_actions);
                }

                if render_deferred_toggle_pill(ui, palette, model.show_deferred) {
                    actions.push(ForecastUiAction::ToggleShowDeferred);
                }

                if render_quick_add_button(ui, palette, accent, &quick_add_label, quick_kind) {
                    actions.push(ForecastUiAction::CreateTaskOnDate {
                        date: quick_date,
                        kind: quick_kind,
                    });
                }
            });
        });
}

fn render_forecast_options_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    options: &ForecastOptionsConfig,
    advanced_actions: &mut Vec<ForecastAdvancedAction>,
) {
    let tag_accent = forecast_tag_accent(palette.is_dark);
    let active = options.is_active();
    let active_tag_title = options.active_tag_title();
    let button_text = match (active_tag_title, options.show_flagged) {
        (Some(title), true) => format!("{} · 旗标", truncate_chars(title, 6)),
        (Some(title), false) => truncate_chars(title, 8),
        (None, true) => "已标注已开".to_string(),
        (None, false) => "预测选项".to_string(),
    };
    let aria_value = match (active_tag_title, options.show_flagged) {
        (Some(title), true) => format!("预测标签：{title}，已开启显示已标注"),
        (Some(title), false) => format!("预测标签：{title}"),
        (None, true) => "已开启显示已标注".to_string(),
        (None, false) => "未设置预测标签".to_string(),
    };
    let pill_w = if active_tag_title.is_some() && options.show_flagged {
        132.0
    } else if active_tag_title.is_some() || options.show_flagged {
        110.0
    } else {
        92.0
    };

    let trigger_resp = focusable_button_canvas(ui, pill_w, 28.0, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label("预测选项")
        .aria_value(&aria_value)
        .rounded(999)
        .paint(|p| {
            let (w, h) = p.size();
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let active_tint = if active_tag_title.is_some() {
                tag_accent
            } else {
                palette.flag_active
            };
            let bg = if active {
                if pressed {
                    active_tint.alpha(if palette.is_dark { 0.34 } else { 0.22 })
                } else if hovered {
                    active_tint.alpha(if palette.is_dark { 0.28 } else { 0.17 })
                } else {
                    active_tint.alpha(if palette.is_dark { 0.22 } else { 0.11 })
                }
            } else if pressed {
                palette.toolbar_pressed
            } else if hovered {
                palette.toolbar_hover
            } else {
                palette.row_hover
            };
            let border = if active {
                active_tint.alpha(0.48)
            } else {
                palette.inspector_border
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), h * 0.5, border);
            p.rounded(Rect::new(1.0, 1.0, w - 2.0, h - 2.0), (h - 2.0) * 0.5, bg);

            let fg = if active {
                active_tint
            } else {
                palette.text_secondary
            };
            let font = if active {
                Font::ui(12.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(12.0)
            };
            let text_w = p.measure(font, &button_text);
            let total_w = 12.0 + 5.0 + text_w;
            let start_x = ((w - total_w) * 0.5).max(8.0);
            let icon = if active_tag_title.is_some() || !options.show_flagged {
                IconName::Tag
            } else {
                IconName::Flag
            };
            p.icon(icon, Rect::new(start_x, (h - 12.0) * 0.5, 12.0, 12.0), fg);
            p.text(font, (start_x + 17.0, (h - 14.0) * 0.5), &button_text, fg);
        });

    if trigger_resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &trigger_resp,
        "预测选项：配置「预测专属标签」、在今日并入已标注（旗标）任务，以及添加或拖拽时设置的日期",
    );

    ui.popover(&trigger_resp)
        .w(284)
        .align(Align::End)
        .children(|ui| {
            render_forecast_options_popover_body(ui, palette, options, advanced_actions);
        });
}

fn render_forecast_options_popover_body(
    ui: &mut Ui<'_>,
    palette: &Palette,
    options: &ForecastOptionsConfig,
    advanced_actions: &mut Vec<ForecastAdvancedAction>,
) {
    let tag_accent = forecast_tag_accent(palette.is_dark);

    ui.column().w_fill().min_w(0).p(10).gap(10).children(|ui| {
        // Popover title row
        ui.row()
            .w_fill()
            .min_w(0)
            .justify_between()
            .items_center()
            .gap(8)
            .children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.icon(IconName::Tag).size(14).text_color(tag_accent);
                    ui.text("预测选项")
                        .text_size(13)
                        .font_semibold()
                        .text_color(palette.text_primary);
                });
                if let Some(tag_title) = options.active_tag_title() {
                    ui.row()
                        .px(6)
                        .py(1)
                        .bg(tag_accent.alpha(if palette.is_dark { 0.24 } else { 0.12 }))
                        .rounded(999)
                        .children(|ui| {
                            ui.text(truncate_chars(tag_title, 10))
                                .text_size(11)
                                .font_semibold()
                                .text_color(tag_accent);
                        });
                }
            });

        // Section 1: Forecast Tag selector
        ui.column().w_fill().min_w(0).gap(6).children(|ui| {
            ui.row()
                .w_fill()
                .min_w(0)
                .justify_between()
                .items_center()
                .gap(6)
                .children(|ui| {
                    ui.text("预测专属标签")
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_primary);
                    if options.forecast_tag_id.is_some()
                        && ui
                            .button("清除")
                            .ghost()
                            .small()
                            .aria_label("清除预测标签")
                            .clicked()
                    {
                        advanced_actions.push(ForecastAdvancedAction::SetForecastTag(None));
                        ui.close_popover();
                    }
                });

            ui.text("选中标签的未完成任务将自动并入「今天」统筹，无需设置假截止日期。")
                .w_fill()
                .text_size(11)
                .text_color(palette.text_muted);

            if options.available_tags.is_empty() {
                ui.row()
                    .w_fill()
                    .px(8)
                    .py(7)
                    .bg(palette.inspector_pill_bg)
                    .border(1, palette.inspector_border)
                    .rounded(6)
                    .children(|ui| {
                        ui.text("暂无活跃标签，请先在标签视图创建。")
                            .text_size(11)
                            .text_color(palette.text_muted);
                    });
            } else {
                ui.column().w_fill().gap(4).children(|ui| {
                    for tag in &options.available_tags {
                        let is_selected = options.forecast_tag_id == Some(tag.id);
                        let aria_label = format!("选择预测标签：{}", tag.title);
                        let tag_title = tag.title.clone();
                        let row_resp = ui.key(("forecast_opt_tag", tag.id), |ui| {
                            let resp =
                                focusable_button_canvas(ui, 260.0, 28.0, &[Key::Space, Key::Enter])
                                    .aria_role(Role::Button)
                                    .aria_label(&aria_label)
                                    .aria_value(if is_selected {
                                        "已选中"
                                    } else {
                                        "未选中"
                                    })
                                    .rounded(6)
                                    .paint(|p| {
                                        let (w, h) = p.size();
                                        let hovered = p.response().hovered();
                                        let bg = if is_selected {
                                            tag_accent.alpha(if palette.is_dark {
                                                0.24
                                            } else {
                                                0.12
                                            })
                                        } else if hovered {
                                            palette.row_hover
                                        } else {
                                            palette.inspector_card_bg
                                        };
                                        let border = if is_selected {
                                            tag_accent.alpha(0.55)
                                        } else {
                                            palette.row_divider
                                        };
                                        p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, border);
                                        p.rounded(Rect::new(1.0, 1.0, w - 2.0, h - 2.0), 5.0, bg);
                                        p.icon(
                                            IconName::Tag,
                                            Rect::new(8.0, (h - 12.0) * 0.5, 12.0, 12.0),
                                            if is_selected {
                                                tag_accent
                                            } else {
                                                palette.text_muted
                                            },
                                        );
                                        let font = if is_selected {
                                            Font::ui(12.0).weight(FontWeight::SEMIBOLD)
                                        } else {
                                            Font::ui(12.0)
                                        };
                                        let display_name = truncate_chars(&tag_title, 18);
                                        p.text(
                                            font,
                                            (26.0, (h - 14.0) * 0.5),
                                            &display_name,
                                            if is_selected {
                                                tag_accent
                                            } else {
                                                palette.text_primary
                                            },
                                        );
                                        if is_selected {
                                            p.icon(
                                                IconName::Check,
                                                Rect::new(w - 22.0, (h - 13.0) * 0.5, 13.0, 13.0),
                                                tag_accent,
                                            );
                                        }
                                    });
                            if resp.hovered() {
                                ui.set_cursor(CursorIcon::Pointer);
                            }
                            resp
                        });
                        if canvas_activated(ui, &row_resp, false) {
                            let next = if is_selected { None } else { Some(tag.id) };
                            advanced_actions.push(ForecastAdvancedAction::SetForecastTag(next));
                            ui.close_popover();
                        }
                    }
                });
            }
        });

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // Section 2: Include flagged tasks in Today
        ui.column().w_fill().min_w(0).gap(4).children(|ui| {
            let show_flagged = options.show_flagged;
            let flag_resp = focusable_button_canvas(ui, 260.0, 32.0, &[Key::Space, Key::Enter])
                .aria_role(Role::CheckBox)
                .aria_label("在今日并入已标注任务")
                .aria_value(if show_flagged {
                    "已开启"
                } else {
                    "已关闭"
                })
                .rounded(7)
                .paint(|p| {
                    let (w, h) = p.size();
                    let hovered = p.response().hovered();
                    let bg = if show_flagged {
                        palette
                            .flag_active
                            .alpha(if palette.is_dark { 0.20 } else { 0.10 })
                    } else if hovered {
                        palette.row_hover
                    } else {
                        palette.inspector_card_bg
                    };
                    let border = if show_flagged {
                        palette.flag_active.alpha(0.48)
                    } else {
                        palette.inspector_border
                    };
                    p.rounded(Rect::new(0.0, 0.0, w, h), 7.0, border);
                    p.rounded(Rect::new(1.0, 1.0, w - 2.0, h - 2.0), 6.0, bg);

                    p.icon(
                        IconName::Flag,
                        Rect::new(8.0, (h - 13.0) * 0.5, 13.0, 13.0),
                        if show_flagged {
                            palette.flag_active
                        } else {
                            palette.text_muted
                        },
                    );
                    let font = if show_flagged {
                        Font::ui(12.0).weight(FontWeight::SEMIBOLD)
                    } else {
                        Font::ui(12.0)
                    };
                    p.text(
                        font,
                        (26.0, (h - 14.0) * 0.5),
                        "在今日并入已标注任务",
                        if show_flagged {
                            palette.flag_active
                        } else {
                            palette.text_primary
                        },
                    );

                    // Compact right-hand checkbox indicator
                    let box_x = w - 22.0;
                    let box_y = (h - 14.0) * 0.5;
                    if show_flagged {
                        p.rounded(
                            Rect::new(box_x, box_y, 14.0, 14.0),
                            4.0,
                            palette.flag_active,
                        );
                        p.icon(
                            IconName::Check,
                            Rect::new(box_x + 1.5, box_y + 1.5, 11.0, 11.0),
                            Color::hex(0xFFFFFF),
                        );
                    } else {
                        p.rounded(
                            Rect::new(box_x, box_y, 14.0, 14.0),
                            4.0,
                            palette.inspector_border,
                        );
                        p.rounded(
                            Rect::new(box_x + 1.2, box_y + 1.2, 11.6, 11.6),
                            3.0,
                            palette.stage_bg,
                        );
                    }
                });
            if flag_resp.hovered() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            if canvas_activated(ui, &flag_resp, false) {
                advanced_actions.push(ForecastAdvancedAction::SetShowFlagged(!show_flagged));
            }
            ui.text("已按今日截止、逾期或推迟生效自动去重，绝不重复出现。")
                .w_fill()
                .text_size(11)
                .text_color(palette.text_muted);
        });

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // Section 3: Include planned date items (`OPT-17`, default enabled)
        ui.column().w_fill().min_w(0).gap(4).children(|ui| {
            let show_planned = options.show_planned;
            let plan_accent = planned_accent(palette.is_dark);
            let planned_resp = focusable_button_canvas(ui, 260.0, 32.0, &[Key::Space, Key::Enter])
                .aria_role(Role::CheckBox)
                .aria_label("显示计划日期项")
                .aria_value(if show_planned {
                    "已开启"
                } else {
                    "已关闭"
                })
                .rounded(7)
                .paint(|p| {
                    let (w, h) = p.size();
                    let hovered = p.response().hovered();
                    let bg = if show_planned {
                        plan_accent.alpha(if palette.is_dark { 0.20 } else { 0.10 })
                    } else if hovered {
                        palette.row_hover
                    } else {
                        palette.inspector_card_bg
                    };
                    let border = if show_planned {
                        plan_accent.alpha(0.48)
                    } else {
                        palette.inspector_border
                    };
                    p.rounded(Rect::new(0.0, 0.0, w, h), 7.0, border);
                    p.rounded(Rect::new(1.0, 1.0, w - 2.0, h - 2.0), 6.0, bg);

                    p.icon(
                        IconName::Calendar,
                        Rect::new(8.0, (h - 13.0) * 0.5, 13.0, 13.0),
                        if show_planned {
                            plan_accent
                        } else {
                            palette.text_muted
                        },
                    );
                    let font = if show_planned {
                        Font::ui(12.0).weight(FontWeight::SEMIBOLD)
                    } else {
                        Font::ui(12.0)
                    };
                    p.text(
                        font,
                        (26.0, (h - 14.0) * 0.5),
                        "显示计划日期项",
                        if show_planned {
                            plan_accent
                        } else {
                            palette.text_primary
                        },
                    );

                    let box_x = w - 22.0;
                    let box_y = (h - 14.0) * 0.5;
                    if show_planned {
                        p.rounded(Rect::new(box_x, box_y, 14.0, 14.0), 4.0, plan_accent);
                        p.icon(
                            IconName::Check,
                            Rect::new(box_x + 1.5, box_y + 1.5, 11.0, 11.0),
                            Color::hex(0xFFFFFF),
                        );
                    } else {
                        p.rounded(
                            Rect::new(box_x, box_y, 14.0, 14.0),
                            4.0,
                            palette.inspector_border,
                        );
                        p.rounded(
                            Rect::new(box_x + 1.2, box_y + 1.2, 11.6, 11.6),
                            3.0,
                            palette.stage_bg,
                        );
                    }
                });
            if planned_resp.hovered() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            if canvas_activated(ui, &planned_resp, false) {
                advanced_actions.push(ForecastAdvancedAction::SetShowPlanned(!show_planned));
            }
            ui.text("按计划日期在对应日历格呈现；过去计划项仅柔和提醒，绝不标红逾期。")
                .w_fill()
                .text_size(11)
                .text_color(palette.text_muted);
        });

        ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

        // Section 4: Date field assigned by Forecast add controls and day drops
        ui.column().w_fill().min_w(0).gap(6).children(|ui| {
            ui.text("添加或拖拽时设置")
                .text_size(12)
                .font_semibold()
                .text_color(palette.text_primary);
            ui.row().w_fill().gap(4).items_center().children(|ui| {
                for kind in ForecastDateKind::ALL {
                    let is_selected = options.assign_date_kind == kind;
                    let kind_accent = match kind {
                        ForecastDateKind::Due => forecast_accent(palette.is_dark),
                        ForecastDateKind::Defer => deferred_accent(palette.is_dark),
                        ForecastDateKind::Planned => planned_accent(palette.is_dark),
                    };
                    let aria_label = format!("添加或拖拽时设置：{}", kind.label());
                    let cell_resp = ui.key(("forecast_opt_assign_kind", kind.as_str()), |ui| {
                        // Three cells plus two 4px gaps fit the popover's 232px content width.
                        let resp =
                            focusable_button_canvas(ui, 74.0, 28.0, &[Key::Space, Key::Enter])
                                .aria_role(Role::Button)
                                .aria_label(&aria_label)
                                .aria_value(if is_selected {
                                    "已选中"
                                } else {
                                    "未选中"
                                })
                                .rounded(6)
                                .paint(|p| {
                                    let (w, h) = p.size();
                                    let hovered = p.response().hovered();
                                    // Opaque fills: the inner fill is painted over the border
                                    // rect, so a translucent tint would show the border through.
                                    let bg = if is_selected {
                                        palette.inspector_card_bg.mix(
                                            kind_accent,
                                            if palette.is_dark { 0.24 } else { 0.12 },
                                        )
                                    } else if hovered {
                                        palette.row_hover
                                    } else {
                                        palette.inspector_card_bg
                                    };
                                    let border = if is_selected {
                                        palette.inspector_card_bg.mix(kind_accent, 0.55)
                                    } else {
                                        palette.row_divider
                                    };
                                    p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, border);
                                    p.rounded(Rect::new(1.0, 1.0, w - 2.0, h - 2.0), 5.0, bg);
                                    let font = if is_selected {
                                        Font::ui(12.0).weight(FontWeight::SEMIBOLD)
                                    } else {
                                        Font::ui(12.0)
                                    };
                                    let text_w = p.measure(font, kind.label());
                                    p.text(
                                        font,
                                        (((w - text_w) * 0.5).max(4.0), (h - 14.0) * 0.5),
                                        kind.label(),
                                        if is_selected {
                                            kind_accent
                                        } else {
                                            palette.text_primary
                                        },
                                    );
                                });
                        if resp.hovered() {
                            ui.set_cursor(CursorIcon::Pointer);
                        }
                        resp
                    });
                    if canvas_activated(ui, &cell_resp, false) && !is_selected {
                        advanced_actions.push(ForecastAdvancedAction::SetAssignDateKind(kind));
                    }
                }
            });
            ui.text(
                "新建或把任务拖到某一天时写入这一日期；拖拽时按住 Ctrl 改设截止、Alt 改设推迟、Shift 改设计划。",
            )
            .w_fill()
            .text_size(11)
            .text_color(palette.text_muted);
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

/// Header quick-add button creating a task whose `kind` date field is the selected day.
fn render_quick_add_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    label: &str,
    kind: ForecastDateKind,
) -> bool {
    let aria_label = format!("新建当日{}动作", kind.short_label());
    let resp = focusable_button_canvas(ui, 114.0, 28.0, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(&aria_label)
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
    let tooltip = match kind {
        ForecastDateKind::Due => "创建一条截止于当前选定日期的新动作",
        ForecastDateKind::Defer => "创建一条推迟至当前选定日期的新动作",
        ForecastDateKind::Planned => "创建一条计划于当前选定日期的新动作",
    };
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

fn render_forecast_date_strip(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &ForecastUiModel,
    mut drag_drop: Option<&mut DragDropState>,
    actions: &mut Vec<ForecastUiAction>,
) {
    let strip_days = model.strip_days.clamp(7, 10);
    let drag_active = drag_drop.as_deref().is_some_and(|dd| dd.is_dragging());

    ui.flow()
        .w_fill()
        .px(24)
        .pb(12)
        .gap_x(6)
        .gap_y(6)
        .items_center()
        .children(|ui| {
            // Tile 1: Past (Overdue + soft Past Planned) — intentionally NOT a single-day drop target
            let past_planned_visible = if model.options.show_planned {
                model.past_summary.planned_count
            } else {
                0
            };
            let past_count = model.past_summary.overdue_count + past_planned_visible;
            let past_has_overdue = model.past_summary.overdue_count > 0;
            let (past_clicked, _past_resp) = render_date_strip_tile(
                ui,
                palette,
                accent,
                DateStripTileSpec {
                    aria_label: "预测日期：过去".to_string(),
                    top_label: "过去".to_string(),
                    main_label: if past_has_overdue || past_planned_visible == 0 {
                        "逾期".to_string()
                    } else {
                        "计划".to_string()
                    },
                    count: past_count,
                    dot_color: if past_has_overdue {
                        Some(palette.overdue)
                    } else if past_planned_visible > 0 {
                        Some(planned_accent(palette.is_dark))
                    } else {
                        None
                    },
                    is_today: false,
                    is_overdue_tile: past_has_overdue,
                    selected: model.filter == ForecastFilterSelection::PastOverdue,
                    drop_hovered: false,
                    tooltip: if past_planned_visible > 0 {
                        format!(
                            "过去：{} 项逾期 · {} 项过去计划（不标红逾期）",
                            model.past_summary.overdue_count, past_planned_visible
                        )
                    } else {
                        format!(
                            "过去（已逾期）：{} 项逾期任务",
                            model.past_summary.overdue_count
                        )
                    },
                },
            );
            if past_clicked && !drag_active {
                let next = toggle_filter(model.filter, ForecastFilterSelection::PastOverdue);
                actions.push(ForecastUiAction::SetFilter(next));
            }

            // Tiles 2..N: Today + upcoming consecutive concrete dates (each is a ForecastDateTile drop zone)
            for offset in 0..strip_days {
                let date = model.today + Duration::days(offset as i64);
                let is_today = offset == 0;
                let summary = model.day_summaries.get(offset).cloned().unwrap_or_else(|| {
                    ForecastDaySummary::empty(ForecastFilterSelection::Day(date))
                });
                let visible_count = if model.options.show_planned {
                    summary.visible_count(model.show_deferred)
                } else {
                    summary
                        .visible_count(model.show_deferred)
                        .saturating_sub(summary.planned_count)
                };
                let dot_color = if summary.overdue_count > 0 {
                    Some(palette.overdue)
                } else if summary.due_count > 0 && (is_today || summary.has_due_soon) {
                    Some(palette.due_soon)
                } else if summary.due_count > 0 {
                    Some(accent)
                } else if model.options.show_planned && summary.planned_count > 0 {
                    Some(planned_accent(palette.is_dark))
                } else if model.show_deferred && summary.deferred_count > 0 {
                    Some(deferred_accent(palette.is_dark))
                } else if summary.focus_count > 0 {
                    Some(forecast_tag_accent(palette.is_dark))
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
                let tooltip = if summary.focus_count > 0 {
                    format!(
                        "{} · {} 项截止，{} 项推迟生效，{} 项今日统筹（可拖入任务改期）",
                        format_day_heading(date, model.today),
                        summary.due_count,
                        summary.deferred_count,
                        summary.focus_count
                    )
                } else {
                    format!(
                        "{} · {} 项截止，{} 项推迟生效",
                        format_day_heading(date, model.today),
                        summary.due_count,
                        summary.deferred_count
                    )
                };

                let drop_hovered = drag_drop.as_deref().is_some_and(|dd| {
                    dd.is_container_highlighted(ContainerTargetId::ForecastDateTile(date))
                });

                let bucket = ForecastFilterSelection::Day(date);
                let (tile_clicked, tile_resp) = render_date_strip_tile(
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
                        drop_hovered,
                        tooltip,
                    },
                );
                if let Some(dd) = drag_drop.as_deref_mut() {
                    dd.register_drop_zone(
                        tile_resp.rect(),
                        DropZoneKind::ForecastDateTile {
                            date,
                            assign: model.options.assign_date_kind,
                        },
                    );
                }
                if tile_clicked && !drag_active {
                    let next = toggle_filter(model.filter, bucket);
                    actions.push(ForecastUiAction::SetFilter(next));
                }
            }

            // Final tile: Future beyond strip — intentionally NOT a single-day drop target
            let future_count = if model.options.show_planned {
                model.future_summary.visible_count(model.show_deferred)
            } else {
                model
                    .future_summary
                    .visible_count(model.show_deferred)
                    .saturating_sub(model.future_summary.planned_count)
            };
            let future_dot = if model.future_summary.due_count > 0 {
                Some(palette.text_muted)
            } else if model.options.show_planned && model.future_summary.planned_count > 0 {
                Some(planned_accent(palette.is_dark))
            } else if model.show_deferred && model.future_summary.deferred_count > 0 {
                Some(deferred_accent(palette.is_dark))
            } else {
                None
            };
            let (future_clicked, _future_resp) = render_date_strip_tile(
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
                    drop_hovered: false,
                    tooltip: format!("未来（{} 天以后）：{} 项排期", strip_days, future_count),
                },
            );
            if future_clicked && !drag_active {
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
    drop_hovered: bool,
    tooltip: String,
}

fn render_date_strip_tile(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    spec: DateStripTileSpec,
) -> (bool, Response) {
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
            let drop_hl = drop_container_highlight_colors(palette.is_dark);

            let tile_accent = if spec.drop_hovered {
                drop_hl.accent
            } else if spec.is_overdue_tile && spec.count > 0 {
                palette.overdue
            } else {
                accent
            };

            let bg = if spec.drop_hovered {
                palette
                    .stage_bg
                    .mix(drop_hl.accent, if palette.is_dark { 0.28 } else { 0.14 })
            } else if spec.selected {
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

            let border_color = if spec.drop_hovered {
                drop_hl.border
            } else if spec.selected {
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

            let bw = if spec.drop_hovered {
                2.0
            } else if spec.selected {
                1.5
            } else {
                1.0
            };
            p.rounded(Rect::new(0.0, 0.0, W, H), 9.0, border_color);
            p.rounded(Rect::new(bw, bw, W - bw * 2.0, H - bw * 2.0), 9.0 - bw, bg);

            // Top micro-label (weekday / 过去 / 今天 / 未来)
            let top_font = if spec.drop_hovered || spec.selected || spec.is_today {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0)
            };
            let top_color = if spec.drop_hovered || spec.selected || spec.is_today {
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
            let main_color = if spec.drop_hovered {
                drop_hl.accent
            } else if spec.selected {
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
    let activated = canvas_activated(ui, &resp, false);
    (activated, resp)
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
    multi_selected_ids: Option<&HashSet<Uuid>>,
) -> Vec<ForecastFlatItem<'a>> {
    let mut items = Vec::new();
    let strip_days = model.strip_days.clamp(7, 10);
    let horizon_days = model.horizon_days.max(strip_days);
    let strip_end_exclusive = model.today + Duration::days(strip_days as i64);
    let horizon_end_exclusive = model.today + Duration::days(horizon_days as i64);
    let is_row_selected = |task_id: Uuid| -> bool {
        model.selected_task_id == Some(task_id)
            || multi_selected_ids.is_some_and(|set| set.len() > 1 && set.contains(&task_id))
    };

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
            &is_row_selected,
        );
    }

    // 1b. Past planned section (`OPT-17`): soft cyan-blue, NEVER red overdue!
    if include_overdue && model.options.show_planned && !model.past_planned_tasks.is_empty() {
        push_section(
            &mut items,
            ForecastSectionKey::PastPlanned,
            "过去计划".to_string(),
            planned_accent(palette.is_dark),
            false,
            None,
            &model.past_planned_tasks,
            &is_row_selected,
        );
    }

    // 2. Day-grouped & Future sections
    let mut by_day: BTreeMap<NaiveDate, Vec<&'a ForecastTaskRow>> = BTreeMap::new();
    let mut future_rows: Vec<&'a ForecastTaskRow> = Vec::new();

    // When narrowed to a specific calendar date (including past dates picked in the mini calendar),
    // also surface overdue and past-planned items scheduled on that exact date (`OPT-26`).
    if let ForecastFilterSelection::Day(target_date) = model.filter {
        for row in &model.overdue_tasks {
            if row.schedule_date == target_date {
                by_day.entry(target_date).or_default().push(row);
            }
        }
        if model.options.show_planned {
            for row in &model.past_planned_tasks {
                if row.schedule_date == target_date {
                    by_day.entry(target_date).or_default().push(row);
                }
            }
        }
    }

    for row in &model.scheduled_tasks {
        if !model.show_deferred && row.entry_kind == ForecastEntryKind::DeferredOnDate {
            continue;
        }
        if !model.options.show_planned && row.entry_kind == ForecastEntryKind::PlannedOnDate {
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

    let include_today_focus = !model.today_focus_tasks.is_empty()
        && (model.filter == ForecastFilterSelection::All
            || model.filter == ForecastFilterSelection::Day(model.today));
    if include_today_focus {
        by_day.entry(model.today).or_default();
    }

    for (date, group) in by_day {
        let heading = format_day_heading(date, model.today);
        let section_accent = if date == model.today {
            accent
        } else {
            palette.text_primary
        };
        let is_today_with_focus = date == model.today && include_today_focus;
        let total_count = if is_today_with_focus {
            group.len() + model.today_focus_tasks.len()
        } else {
            group.len()
        };
        items.push(ForecastFlatItem::SectionHeader {
            key: ForecastSectionKey::Day(date),
            title: heading,
            count: total_count,
            accent: section_accent,
            is_overdue: false,
            action_date: Some(date),
        });
        for (idx, row) in group.iter().enumerate() {
            let next = group.get(idx + 1).copied();
            items.push(ForecastFlatItem::Task {
                section: ForecastSectionKey::Day(date),
                row_index: idx,
                row,
                next_is_task: next.is_some(),
                next_is_selected: next.is_some_and(|n| is_row_selected(n.task_id)),
            });
        }
        if is_today_with_focus {
            items.push(ForecastFlatItem::FocusSubHeader {
                title: format_today_focus_subheading(model),
                count: model.today_focus_tasks.len(),
                accent: forecast_tag_accent(palette.is_dark),
            });
            for (idx, row) in model.today_focus_tasks.iter().enumerate() {
                let next = model.today_focus_tasks.get(idx + 1);
                items.push(ForecastFlatItem::Task {
                    section: ForecastSectionKey::TodayFocus,
                    row_index: idx,
                    row,
                    next_is_task: next.is_some(),
                    next_is_selected: next.is_some_and(|n| is_row_selected(n.task_id)),
                });
            }
        }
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
            &is_row_selected,
        );
    }

    items
}

#[allow(clippy::too_many_arguments)]
fn push_section<'a, F: Fn(Uuid) -> bool>(
    out: &mut Vec<ForecastFlatItem<'a>>,
    key: ForecastSectionKey,
    title: String,
    accent: Color,
    is_overdue: bool,
    action_date: Option<NaiveDate>,
    rows: &'a [ForecastTaskRow],
    is_row_selected: &F,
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
        is_row_selected,
    );
}

#[allow(clippy::too_many_arguments)]
fn push_section_refs<'a, F: Fn(Uuid) -> bool>(
    out: &mut Vec<ForecastFlatItem<'a>>,
    key: ForecastSectionKey,
    title: String,
    accent: Color,
    is_overdue: bool,
    action_date: Option<NaiveDate>,
    rows: &[&'a ForecastTaskRow],
    is_row_selected: &F,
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
            next_is_selected: next.is_some_and(|n| is_row_selected(n.task_id)),
        });
    }
}

#[allow(clippy::too_many_arguments)]
fn compute_virtual_slice(
    items: &[ForecastFlatItem<'_>],
    selected_task_id: Option<Uuid>,
    expanded_notes: Option<&ExpandedNotesState>,
    editing_note_task_id: Option<Uuid>,
    scroll_y: f32,
    viewport_h: f32,
    header_h: f32,
    focus_subheader_h: f32,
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
            ForecastFlatItem::FocusSubHeader { .. } => focus_subheader_h,
            ForecastFlatItem::Task { row, .. } => {
                let mut base = if selected_task_id == Some(row.task_id) {
                    selected_h
                } else {
                    unselected_h
                };
                if editing_note_task_id == Some(row.task_id) {
                    base += 116.0;
                } else if expanded_notes.is_some_and(|e| e.is_expanded(row.task_id)) {
                    base += 96.0;
                }
                base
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
    mut drag_drop: Option<&mut DragDropState>,
    mut parity: Option<&mut ForecastParityContext<'_>>,
    actions: &mut Vec<ForecastUiAction>,
    parity_actions: &mut Vec<ForecastParityAction>,
) {
    let flat_items = build_flat_timeline(
        model,
        palette,
        accent,
        parity.as_deref().map(|p| p.selected_task_ids),
    );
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
    let mut measured_focus_subheader_h: Option<f32> = None;
    let mut measured_unselected_h: Option<f32> = None;
    let mut measured_selected_h: Option<f32> = None;
    let mut rendered_count = 0usize;
    let active_forecast_tag_title = model.options.active_tag_title();
    let mut inline_used_for_selected = false;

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

                        let expanded_notes_ref = parity.as_deref().and_then(|p| p.expanded_notes);
                        let editing_note_task_id = parity
                            .as_deref()
                            .and_then(|p| p.inline_edit.as_deref())
                            .and_then(|ie| ie.note_session())
                            .map(|s| s.task_id);

                        let effective_scroll_y = (raw_scroll_y + wheel_dy).max(0.0);
                        let (start_idx, end_idx, top_spacer_h, bottom_spacer_h, _) =
                            compute_virtual_slice(
                                &flat_items,
                                model.selected_task_id,
                                expanded_notes_ref,
                                editing_note_task_id,
                                effective_scroll_y,
                                viewport_h,
                                state.header_slot_h.max(28.0),
                                state.focus_subheader_h.max(22.0),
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
                                                    action_date.map(|date| {
                                                        (date, model.options.assign_date_kind)
                                                    }),
                                                    actions,
                                                )
                                            });
                                            let h = resp.rect().h;
                                            if h.is_finite() && (24.0..=80.0).contains(&h) {
                                                measured_header_h = Some(h);
                                            }
                                        }
                                        ForecastFlatItem::FocusSubHeader {
                                            title,
                                            count,
                                            accent: focus_accent,
                                        } => {
                                            let resp =
                                                ui.key("forecast_today_focus_subhdr", |ui| {
                                                    render_focus_subheader(
                                                        ui,
                                                        palette,
                                                        title,
                                                        *count,
                                                        *focus_accent,
                                                    )
                                                });
                                            let h = resp.rect().h;
                                            if h.is_finite() && (18.0..=64.0).contains(&h) {
                                                measured_focus_subheader_h = Some(h);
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
                                            let is_multi_selected =
                                                parity.as_deref().is_some_and(|p| {
                                                    p.selected_task_ids.len() > 1
                                                        && p.selected_task_ids
                                                            .contains(&row.task_id)
                                                });
                                            let is_expanded_note_row = parity
                                                .as_deref()
                                                .and_then(|p| p.expanded_notes)
                                                .is_some_and(|e| e.is_expanded(row.task_id));
                                            let is_editing_note_row = parity
                                                .as_deref()
                                                .and_then(|p| p.inline_edit.as_deref())
                                                .is_some_and(|ie| ie.is_editing_note(row.task_id));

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
                                                                    is_multi_selected,
                                                                    model.now_local,
                                                                    active_forecast_tag_title,
                                                                    context_menu,
                                                                    drag_drop.as_deref_mut(),
                                                                    parity.as_deref_mut(),
                                                                    &mut inline_used_for_selected,
                                                                    actions,
                                                                    parity_actions,
                                                                );
                                                                if !selected
                                                                    && !is_multi_selected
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
                                            if h.is_finite()
                                                && h > 10.0
                                                && !is_expanded_note_row
                                                && !is_editing_note_row
                                            {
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
    if let Some(h) = measured_focus_subheader_h
        && (h - state.focus_subheader_h).abs() > 1.0
    {
        state.focus_subheader_h = h;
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

fn format_today_focus_subheading(model: &ForecastUiModel) -> String {
    let has_tag_items = model.today_focus_tasks.iter().any(|r| r.has_forecast_tag);
    let has_flagged_items = model.today_focus_tasks.iter().any(|r| {
        r.focus_reason
            .is_some_and(ForecastFocusReason::is_flagged_match)
    });

    let tag_part = if has_tag_items || model.options.forecast_tag_id.is_some() {
        let title = model.options.active_tag_title().unwrap_or("今日重点");
        Some(format!("🏷 {title}（预测标签）"))
    } else {
        None
    };
    let flag_part = if has_flagged_items || model.options.show_flagged {
        Some("🚩 已标注".to_string())
    } else {
        None
    };

    match (tag_part, flag_part) {
        (Some(tag), Some(flag)) => format!("{tag} / {flag}"),
        (Some(tag), None) => tag,
        (None, Some(flag)) => format!("{flag}（今日统筹）"),
        (None, None) => "今日统筹".to_string(),
    }
}

fn render_focus_subheader(
    ui: &mut Ui<'_>,
    palette: &Palette,
    title: &str,
    count: usize,
    accent: Color,
) -> Response {
    let (_, resp) = ui
        .row()
        .w_fill()
        .px(14)
        .pt(8)
        .pb(4)
        .gap(6)
        .items_center()
        .children_with_response(|ui| {
            ui.text(title)
                .text_size(12)
                .font_semibold()
                .text_color(accent);

            ui.row()
                .px(6)
                .py(1)
                .bg(accent.alpha(if palette.is_dark { 0.22 } else { 0.10 }))
                .rounded(999)
                .children(|ui| {
                    ui.text(count)
                        .text_size(10.5)
                        .font_semibold()
                        .text_color(accent);
                });
        });
    resp
}

#[allow(clippy::too_many_arguments)]
fn render_section_header(
    ui: &mut Ui<'_>,
    palette: &Palette,
    title: &str,
    count: usize,
    accent: Color,
    is_overdue: bool,
    add_action: Option<(NaiveDate, ForecastDateKind)>,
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

            if let Some((date, kind)) = add_action {
                let aria = format!(
                    "在 {} 新建{}任务",
                    date.format("%Y-%m-%d"),
                    kind.short_label()
                );
                if ui
                    .button("+ 添加")
                    .ghost()
                    .small()
                    .aria_label(&aria)
                    .clicked()
                {
                    actions.push(ForecastUiAction::CreateTaskOnDate { date, kind });
                }
            }
        });
    resp
}

fn is_f2_key_pressed(ui: &Ui<'_>) -> bool {
    let input = ui.input();
    input.keys.contains(&Key::F2)
        || input.shortcuts.iter().any(|s| {
            s.key == KeyCode::Named(Key::F2)
                && !s.mods.ctrl
                && !s.mods.cmd
                && !s.mods.alt
                && !s.mods.shift
        })
}

fn resolve_task_item_view<'a>(
    row: &ForecastTaskRow,
    parity: &'a ForecastParityContext<'_>,
) -> Cow<'a, TaskItemView> {
    if let Some(found) = parity.task_views.iter().find(|v| v.task.id == row.task_id) {
        Cow::Borrowed(found)
    } else {
        Cow::Owned(row.to_fallback_task_item_view(parity.all_tags, parity.due_soon_days))
    }
}

#[allow(clippy::too_many_arguments)]
fn render_forecast_task_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    row_key: ForecastRowKey,
    row: &ForecastTaskRow,
    selected: bool,
    is_multi_selected: bool,
    now_local: NaiveDateTime,
    active_forecast_tag_title: Option<&str>,
    context_menu: Option<&ContextMenuState>,
    drag_drop: Option<&mut DragDropState>,
    mut parity: Option<&mut ForecastParityContext<'_>>,
    inline_used_for_selected: &mut bool,
    actions: &mut Vec<ForecastUiAction>,
    parity_actions: &mut Vec<ForecastParityAction>,
) {
    let grace_entry: Option<&GraceEntry> = parity
        .as_deref()
        .and_then(|p| p.cleanup_grace)
        .and_then(|g| g.get(row.task_id));
    let default_times = parity
        .as_deref()
        .map_or(DefaultTimes::FACTORY, |p| p.default_times);
    let effective_status = grace_entry.map_or(row.lifecycle_status, |e| e.closed_status);
    let is_closed = effective_status.is_closed();
    let has_note = first_note_line(row.note.as_deref()).is_some();
    let is_note_expanded = parity
        .as_deref()
        .and_then(|p| p.expanded_notes)
        .is_some_and(|e| e.is_expanded(row.task_id));
    let mut row_action: Option<ForecastUiAction> = None;
    let mut parity_row_action: Option<ForecastParityAction> = None;
    let is_being_dragged = drag_drop
        .as_deref()
        .is_some_and(|dd| dd.is_dragging_id(row.task_id));
    let drag_active = drag_drop.as_deref().is_some_and(|dd| dd.is_dragging());
    let multi_select_border =
        palette
            .toolbar_active_fg
            .alpha(if palette.is_dark { 0.45 } else { 0.32 });

    if selected {
        if let Some(pctx) = parity.as_deref_mut() {
            let task_view = resolve_task_item_view(row, pctx).into_owned();
            let is_blocked = task_view.availability == TaskAvailability::Blocked;
            let use_inline =
                pctx.inline_edit.is_some() && !*inline_used_for_selected && grace_entry.is_none();
            if use_inline {
                *inline_used_for_selected = true;
                if let Some(inline_state) = pctx.inline_edit.as_deref_mut()
                    && !inline_state.has_active_text_editor()
                    && is_f2_key_pressed(ui)
                {
                    for commit in inline_state.handle_f2_shortcut(row.task_id, row.title.clone()) {
                        parity_actions.push(ForecastParityAction::InlineCommit(commit));
                    }
                }
            }

            let inline_ctx = InlineEditContext::new(
                pctx.all_projects,
                pctx.all_tags,
                now_local,
                pctx.due_soon_days,
            )
            .with_drag_active(drag_active);

            let (
                (
                    bubble_clicked,
                    complete_resp,
                    title_edit_resp,
                    note_toggle_resp,
                    flag_resp,
                    grace_resp,
                    meta_resp,
                    chip_responses,
                    note_resp,
                    link_pill_responses,
                    expanded_card_resp,
                    expanded_control_responses,
                    subcontrol_interacted,
                ),
                card_resp,
            ) = ui.key(("forecast_selected_card", row_key), |ui| {
                ui.column()
                    .w_fill()
                    .px(14)
                    .py(10)
                    .gap(6)
                    .bg(palette.selected_card_bg)
                    .rounded(10)
                    .when(is_multi_selected, |c| c.border(1, multi_select_border))
                    .when(is_being_dragged, |c| c.opacity(0.48))
                    .children_with_response(|ui| {
                        let mut bubble = false;
                        let mut complete_r = None;
                        let mut title_edit_r: Option<Response> = None;
                        let mut note_toggle_r: Option<Response> = None;
                        let mut flag_r = None;
                        let mut grace_r: Option<Response> = None;
                        let mut interacted = false;

                        // Row 1: completion circle, Fluid Outline title (or grace title), grace controls, note toggle, flag
                        ui.row().w_fill().gap(10).items_center().children(|ui| {
                            let (c_clicked, c_resp) =
                                ui.key(("forecast_complete", row_key), |ui| {
                                    completion_circle_button_with_spec(
                                        ui,
                                        row_key,
                                        &row.title,
                                        row.status_circle_spec_with_status(effective_status),
                                        palette,
                                    )
                                });
                            if c_clicked {
                                row_action = Some(ForecastUiAction::ToggleComplete(row.task_id));
                            }
                            complete_r = Some(c_resp);

                            if let Some(entry) = grace_entry {
                                let title_resp = render_grace_title_with_palette(
                                    ui,
                                    palette,
                                    &row.title,
                                    entry.closed_status,
                                    true,
                                    true,
                                );
                                if title_resp.clicked() {
                                    bubble = true;
                                }
                            } else if use_inline
                                && let Some(inline_state) = pctx.inline_edit.as_deref_mut()
                            {
                                let title_res = render_inline_title_slot(
                                    ui,
                                    palette,
                                    inline_state,
                                    &task_view,
                                    is_closed,
                                    is_blocked,
                                );
                                for commit in title_res.commits {
                                    parity_actions.push(ForecastParityAction::InlineCommit(commit));
                                }
                                if title_res.editing {
                                    title_edit_r = Some(title_res.response);
                                    interacted = true;
                                } else if title_res.double_clicked {
                                    interacted = true;
                                } else if title_res.clicked {
                                    bubble = true;
                                }
                            } else {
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
                            }

                            if let Some(entry) = grace_entry {
                                let (grace_act, g_resp) = render_grace_row_controls_with_palette(
                                    ui, palette, entry, &row.title, true,
                                );
                                grace_r = Some(g_resp);
                                if matches!(grace_act, Some(CleanUpUiAction::RevertTask(_))) {
                                    parity_row_action =
                                        Some(ForecastParityAction::RevertGraceTask(row.task_id));
                                }
                            }

                            if pctx.expanded_notes.is_some() {
                                let (toggled, n_resp) =
                                    ui.key(("forecast_note_icon", row_key), |ui| {
                                        note_expand_toggle_button(
                                            ui,
                                            palette,
                                            row.task_id,
                                            has_note,
                                            is_note_expanded,
                                            true,
                                            drag_active,
                                        )
                                    });
                                note_toggle_r = Some(n_resp);
                                if toggled {
                                    parity_row_action =
                                        Some(ForecastParityAction::ToggleExpandedNote(row.task_id));
                                }
                            } else if ui.key(("forecast_note_icon", row_key), |ui| {
                                note_indicator_icon(ui, palette, has_note, true)
                            }) {
                                row_action = Some(ForecastUiAction::OpenInspectorField {
                                    task_id: row.task_id,
                                    field: ForecastInspectorField::Note,
                                });
                            }

                            let (f_clicked, f_resp) = ui.key(("forecast_flag", row_key), |ui| {
                                forecast_flag_button(ui, palette, row)
                            });
                            if f_clicked {
                                row_action = Some(ForecastUiAction::ToggleFlag(row.task_id));
                            }
                            flag_r = Some(f_resp);
                        });

                        // Row 2: Fluid Outline interactive metadata chips (with anchored popovers) + duration + Forecast pills
                        let ((chip_responses, chips_any_clicked), meta_resp) = ui
                            .flow()
                            .w_fill()
                            .pl(32)
                            .gap_x(8)
                            .gap_y(4)
                            .items_center()
                            .children_with_response(|ui| {
                                let mut c_resps = Vec::new();
                                let mut c_clicked = false;
                                if use_inline
                                    && let Some(inline_state) = pctx.inline_edit.as_deref_mut()
                                {
                                    let chips_res = render_inline_meta_chips(
                                        ui,
                                        palette,
                                        inline_state,
                                        &task_view,
                                        &inline_ctx,
                                        row.urgency,
                                    );
                                    for commit in chips_res.commits {
                                        parity_actions
                                            .push(ForecastParityAction::InlineCommit(commit));
                                    }
                                    for planned_commit in inline_state.take_planned_commits() {
                                        parity_actions.push(
                                            ForecastParityAction::InlinePlannedCommit(
                                                planned_commit,
                                            ),
                                        );
                                    }
                                    c_clicked |= chips_res.any_clicked;
                                    c_resps = chips_res.responses;
                                } else {
                                    let proj_label =
                                        row.project_title.as_deref().unwrap_or("收件箱");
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

                                if !use_inline
                                    && ui.key(("forecast_pills", row_key), |ui| {
                                        render_entry_schedule_pills(
                                            ui,
                                            palette,
                                            accent,
                                            row,
                                            true,
                                            now_local,
                                            active_forecast_tag_title,
                                            default_times,
                                        )
                                    })
                                {
                                    row_action = Some(ForecastUiAction::OpenInspectorField {
                                        task_id: row.task_id,
                                        field: ForecastInspectorField::Schedule,
                                    });
                                } else if use_inline && row.has_forecast_tag {
                                    let tag_color = forecast_tag_accent(palette.is_dark);
                                    let tag_label = active_forecast_tag_title.unwrap_or("预测标签");
                                    bubble |= schedule_capsule_pill(
                                        ui,
                                        IconName::Tag,
                                        &truncate_chars(tag_label, 12),
                                        tag_color,
                                        tag_color.alpha(0.22),
                                        tag_color.alpha(0.42),
                                    );
                                }

                                (c_resps, c_clicked)
                            });
                        interacted |= chips_any_clicked;

                        // Row 3: Fluid Outline in-place multiline note editor or collapsed note row
                        let is_editing_note_now;
                        let note_resp = if use_inline
                            && let Some(inline_state) = pctx.inline_edit.as_deref_mut()
                        {
                            let note_res = render_inline_note_slot(
                                ui,
                                palette,
                                inline_state,
                                &task_view,
                                drag_active,
                            );
                            for commit in note_res.commits {
                                parity_actions.push(ForecastParityAction::InlineCommit(commit));
                            }
                            is_editing_note_now = note_res.editing;
                            if note_res.editing || note_res.response.clicked() {
                                interacted = true;
                            }
                            note_res.response
                        } else {
                            is_editing_note_now = false;
                            let (_, n_resp) = ui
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
                            if n_resp.hovered() {
                                ui.set_cursor(CursorIcon::Pointer);
                            }
                            if n_resp.clicked() && row_action.is_none() && !drag_active {
                                row_action = Some(ForecastUiAction::OpenInspectorField {
                                    task_id: row.task_id,
                                    field: ForecastInspectorField::Note,
                                });
                            }
                            n_resp
                        };

                        // Row 3B: Clickable note URL hyperlink pills (`OPT-08` / `OPT-24`)
                        let active_note_text = pctx
                            .inline_edit
                            .as_deref()
                            .and_then(|ie| ie.note_session())
                            .filter(|s| s.task_id == row.task_id)
                            .map(|s| s.draft.as_str())
                            .or(row.note.as_deref());
                        let note_urls = active_note_text.map(extract_note_urls).unwrap_or_default();
                        let mut link_pill_responses = Vec::new();
                        if !note_urls.is_empty() && !is_note_expanded {
                            ui.row().w_fill().pl(32).children(|ui| {
                                let pills = render_note_link_pills_with_palette(
                                    ui,
                                    palette,
                                    ("forecast_selected_note_links", row_key),
                                    &note_urls,
                                    true,
                                    drag_active,
                                );
                                if let Some(url) = pills.clicked_url {
                                    interacted = true;
                                    parity_row_action =
                                        Some(ForecastParityAction::OpenNoteUrl(url));
                                }
                                link_pill_responses = pills.responses;
                            });
                        }

                        // Row 3C: Expanded full multiline note reading card when toggled via note icon
                        let mut expanded_card_resp: Option<Response> = None;
                        let mut expanded_control_responses: Vec<Response> = Vec::new();
                        if is_note_expanded
                            && !is_editing_note_now
                            && let Some(note_text) =
                                row.note.as_deref().filter(|s| !s.trim().is_empty())
                        {
                            let card_res = render_inline_expanded_note_card_with_palette(
                                ui,
                                palette,
                                row.task_id,
                                note_text,
                                true,
                                DEFAULT_EXPANDED_NOTE_INDENT,
                                drag_active,
                            );
                            if let Some(card_act) = card_res.action {
                                interacted = true;
                                match card_act {
                                    ExpandedNoteCardAction::OpenUrl(url) => {
                                        parity_row_action =
                                            Some(ForecastParityAction::OpenNoteUrl(url));
                                    }
                                    ExpandedNoteCardAction::Collapse(id) => {
                                        parity_row_action =
                                            Some(ForecastParityAction::ToggleExpandedNote(id));
                                    }
                                    ExpandedNoteCardAction::EditNote(id) => {
                                        parity_row_action =
                                            Some(ForecastParityAction::EditExpandedNote(id));
                                    }
                                }
                            } else if card_res.card_response.clicked() {
                                interacted = true;
                            }
                            expanded_card_resp = Some(card_res.card_response);
                            expanded_control_responses = card_res.control_responses;
                        }

                        (
                            bubble,
                            complete_r.expect("complete response"),
                            title_edit_r,
                            note_toggle_r,
                            flag_r.expect("flag response"),
                            grace_r,
                            meta_resp,
                            chip_responses,
                            note_resp,
                            link_pill_responses,
                            expanded_card_resp,
                            expanded_control_responses,
                            interacted,
                        )
                    })
            });

            if let Some(dd) = drag_drop {
                let mut excluded: Vec<&Response> =
                    vec![&complete_resp, &flag_resp, &meta_resp, &note_resp];
                if let Some(ref t_resp) = title_edit_resp {
                    excluded.push(t_resp);
                }
                if let Some(ref nt_resp) = note_toggle_resp {
                    excluded.push(nt_resp);
                }
                if let Some(ref g_resp) = grace_resp {
                    excluded.push(g_resp);
                }
                for c_resp in &chip_responses {
                    excluded.push(c_resp);
                }
                for l_resp in &link_pill_responses {
                    excluded.push(l_resp);
                }
                if let Some(ref ec_resp) = expanded_card_resp {
                    excluded.push(ec_resp);
                }
                for ctrl_resp in &expanded_control_responses {
                    excluded.push(ctrl_resp);
                }
                dd.track_draggable_excluding(ui, &card_resp, &excluded, || DragPayload::Task {
                    id: row.task_id,
                    title: row.title.clone(),
                    current_project_id: row.project_id,
                    parent_task_id: row.parent_task_id,
                });
            }

            if let Some(cm) = context_menu
                && row_action.is_none()
                && parity_row_action.is_none()
                && !subcontrol_interacted
                && let Some(anchor) = context_menu_trigger_point(ui, &card_resp, cm, drag_active)
            {
                row_action = Some(ForecastUiAction::ContextMenuTask {
                    task_id: row.task_id,
                    anchor,
                });
            } else if !drag_active
                && row_action.is_none()
                && parity_row_action.is_none()
                && !subcontrol_interacted
                && (card_resp.clicked() || bubble_clicked)
            {
                let modifiers = ClickModifiers {
                    ctrl_or_cmd: ui.input().command,
                    shift: ui.input().shift,
                };
                parity_row_action = Some(ForecastParityAction::SelectTaskWithModifiers {
                    task_id: row.task_id,
                    modifiers,
                });
            }
        } else {
            let ((bubble_clicked, complete_resp, flag_resp, note_resp), card_resp) =
                ui.key(("forecast_selected_card", row_key), |ui| {
                    ui.column()
                        .w_fill()
                        .px(14)
                        .py(10)
                        .gap(6)
                        .bg(palette.selected_card_bg)
                        .rounded(10)
                        .when(is_being_dragged, |c| c.opacity(0.48))
                        .children_with_response(|ui| {
                            let mut bubble = false;
                            let mut complete_r = None;
                            let mut flag_r = None;

                            // Row 1: completion circle, bold title, note indicator, flag
                            ui.row().w_fill().gap(10).items_center().children(|ui| {
                                let (c_clicked, c_resp) =
                                    ui.key(("forecast_complete", row_key), |ui| {
                                        completion_circle_button_with_spec(
                                            ui,
                                            row_key,
                                            &row.title,
                                            row.status_circle_spec(),
                                            palette,
                                        )
                                    });
                                if c_clicked {
                                    row_action =
                                        Some(ForecastUiAction::ToggleComplete(row.task_id));
                                }
                                complete_r = Some(c_resp);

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

                                let (f_clicked, f_resp) = ui
                                    .key(("forecast_flag", row_key), |ui| {
                                        forecast_flag_button(ui, palette, row)
                                    });
                                if f_clicked {
                                    row_action = Some(ForecastUiAction::ToggleFlag(row.task_id));
                                }
                                flag_r = Some(f_resp);
                            });

                            // Row 2: project, tags, duration, and explicit Due vs. Deferred / Focus capsules
                            ui.flow()
                                .w_fill()
                                .pl(32)
                                .gap_x(10)
                                .gap_y(4)
                                .items_center()
                                .children(|ui| {
                                    let proj_label =
                                        row.project_title.as_deref().unwrap_or("收件箱");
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
                                            ui,
                                            palette,
                                            accent,
                                            row,
                                            true,
                                            now_local,
                                            active_forecast_tag_title,
                                            default_times,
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
                            if note_resp.clicked() && row_action.is_none() && !drag_active {
                                row_action = Some(ForecastUiAction::OpenInspectorField {
                                    task_id: row.task_id,
                                    field: ForecastInspectorField::Note,
                                });
                            }

                            (
                                bubble,
                                complete_r.expect("complete response"),
                                flag_r.expect("flag response"),
                                note_resp,
                            )
                        })
                });

            if let Some(dd) = drag_drop {
                dd.track_draggable_excluding(
                    ui,
                    &card_resp,
                    &[&complete_resp, &flag_resp, &note_resp],
                    || DragPayload::Task {
                        id: row.task_id,
                        title: row.title.clone(),
                        current_project_id: row.project_id,
                        parent_task_id: row.parent_task_id,
                    },
                );
            }

            if let Some(cm) = context_menu
                && let Some(anchor) = context_menu_trigger_point(ui, &card_resp, cm, drag_active)
            {
                row_action = Some(ForecastUiAction::ContextMenuTask {
                    task_id: row.task_id,
                    anchor,
                });
            } else if !drag_active
                && row_action.is_none()
                && (card_resp.clicked() || bubble_clicked)
            {
                row_action = Some(ForecastUiAction::SelectTask(row.task_id));
            }
        }
    } else if let Some(pctx) = parity.as_deref() {
        let task_view = resolve_task_item_view(row, pctx);
        let grace_tint = grace_entry.map(|entry| {
            grace_row_style_with_palette(palette, entry.closed_status, false).row_tint
        });
        let multi_select_bg = is_multi_selected.then_some(palette.selected_card_bg);
        let row_bg = multi_select_bg.or(grace_tint);

        let (
            (
                bubble_clicked,
                complete_resp,
                note_toggle_resp,
                flag_resp,
                grace_resp,
                expanded_card_resp,
                expanded_control_responses,
                expanded_interacted,
            ),
            row_resp,
        ) = ui.key(("forecast_row_body", row_key), |ui| {
            ui.column()
                .w_fill()
                .px(14)
                .py(9)
                .rounded(8)
                .when_some(row_bg, |c, tint| c.bg(tint))
                .when(is_multi_selected, |c| c.border(1, multi_select_border))
                .when(!is_multi_selected, |c| c.hover(|s| s.bg(palette.row_hover)))
                .when(is_being_dragged, |c| c.opacity(0.48))
                .children_with_response(|ui| {
                    let mut bubble = false;
                    let mut complete_r = None;
                    let mut note_toggle_r: Option<Response> = None;
                    let mut flag_r = None;
                    let mut grace_r: Option<Response> = None;

                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        let (c_clicked, c_resp) = ui.key(("forecast_complete", row_key), |ui| {
                            completion_circle_button_with_spec(
                                ui,
                                row_key,
                                &row.title,
                                row.status_circle_spec_with_status(effective_status),
                                palette,
                            )
                        });
                        if c_clicked {
                            row_action = Some(ForecastUiAction::ToggleComplete(row.task_id));
                        }
                        complete_r = Some(c_resp);

                        if let Some(entry) = grace_entry {
                            let title_resp = render_grace_title_with_palette(
                                ui,
                                palette,
                                &row.title,
                                entry.closed_status,
                                false,
                                false,
                            );
                            if title_resp.clicked() {
                                bubble = true;
                            }
                        } else {
                            ui.text(&row.title)
                                .text_size(14)
                                .text_color(if is_closed {
                                    palette.text_muted
                                } else {
                                    palette.text_primary
                                })
                                .w_fill()
                                .truncate();
                        }

                        // Configurable unselected row metadata chips (`OPT-11` / `OPT-24`):
                        // project, tags, estimated duration (`15m`), optional defer chip.
                        if grace_entry.is_none() {
                            bubble |= render_unselected_row_meta_chips_with_palette_and_defaults(
                                ui,
                                palette,
                                &task_view,
                                pctx.row_field_visibility,
                                true,
                                now_local.year(),
                                default_times,
                            );
                        }

                        if let Some(entry) = grace_entry {
                            let (grace_act, g_resp) = render_grace_row_controls_with_palette(
                                ui, palette, entry, &row.title, false,
                            );
                            grace_r = Some(g_resp);
                            if matches!(grace_act, Some(CleanUpUiAction::RevertTask(_))) {
                                parity_row_action =
                                    Some(ForecastParityAction::RevertGraceTask(row.task_id));
                            }
                        } else {
                            bubble |= ui.key(("forecast_pills", row_key), |ui| {
                                render_entry_schedule_pills(
                                    ui,
                                    palette,
                                    accent,
                                    row,
                                    false,
                                    now_local,
                                    active_forecast_tag_title,
                                    default_times,
                                )
                            });
                        }

                        if !row.flagged && row.inherited_flagged {
                            bubble |= inherited_flag_chip(
                                ui,
                                palette,
                                false,
                                row.flag_inheritance_source,
                            );
                        }

                        if has_note {
                            if pctx.expanded_notes.is_some() {
                                let (toggled, n_resp) =
                                    ui.key(("forecast_note_icon", row_key), |ui| {
                                        note_expand_toggle_button(
                                            ui,
                                            palette,
                                            row.task_id,
                                            true,
                                            is_note_expanded,
                                            false,
                                            drag_active,
                                        )
                                    });
                                note_toggle_r = Some(n_resp);
                                if toggled {
                                    parity_row_action =
                                        Some(ForecastParityAction::ToggleExpandedNote(row.task_id));
                                }
                            } else if ui.key(("forecast_note_icon", row_key), |ui| {
                                note_indicator_icon(ui, palette, true, false)
                            }) {
                                bubble = true;
                            }
                        }

                        let (f_clicked, f_resp) = ui.key(("forecast_flag", row_key), |ui| {
                            forecast_flag_button(ui, palette, row)
                        });
                        if f_clicked {
                            row_action = Some(ForecastUiAction::ToggleFlag(row.task_id));
                        }
                        flag_r = Some(f_resp);
                    });

                    // Expanded multiline note reading card + clickable URL pills (`OPT-08` / `OPT-24`)
                    let mut expanded_card_resp: Option<Response> = None;
                    let mut expanded_control_responses: Vec<Response> = Vec::new();
                    let mut expanded_interacted = false;
                    if is_note_expanded
                        && let Some(note_text) =
                            row.note.as_deref().filter(|s| !s.trim().is_empty())
                    {
                        let card_res = render_inline_expanded_note_card_with_palette(
                            ui,
                            palette,
                            row.task_id,
                            note_text,
                            false,
                            DEFAULT_EXPANDED_NOTE_INDENT,
                            drag_active,
                        );
                        if let Some(card_act) = card_res.action {
                            expanded_interacted = true;
                            match card_act {
                                ExpandedNoteCardAction::OpenUrl(url) => {
                                    parity_row_action =
                                        Some(ForecastParityAction::OpenNoteUrl(url));
                                }
                                ExpandedNoteCardAction::Collapse(id) => {
                                    parity_row_action =
                                        Some(ForecastParityAction::ToggleExpandedNote(id));
                                }
                                ExpandedNoteCardAction::EditNote(id) => {
                                    parity_row_action =
                                        Some(ForecastParityAction::EditExpandedNote(id));
                                }
                            }
                        } else if card_res.card_response.clicked() {
                            expanded_interacted = true;
                        }
                        expanded_card_resp = Some(card_res.card_response);
                        expanded_control_responses = card_res.control_responses;
                    }

                    (
                        bubble,
                        complete_r.expect("complete response"),
                        note_toggle_r,
                        flag_r.expect("flag response"),
                        grace_r,
                        expanded_card_resp,
                        expanded_control_responses,
                        expanded_interacted,
                    )
                })
        });

        if let Some(dd) = drag_drop {
            let mut excluded: Vec<&Response> = vec![&complete_resp, &flag_resp];
            if let Some(ref nt_resp) = note_toggle_resp {
                excluded.push(nt_resp);
            }
            if let Some(ref g_resp) = grace_resp {
                excluded.push(g_resp);
            }
            if let Some(ref ec_resp) = expanded_card_resp {
                excluded.push(ec_resp);
            }
            for ctrl_resp in &expanded_control_responses {
                excluded.push(ctrl_resp);
            }
            dd.track_draggable_excluding(ui, &row_resp, &excluded, || DragPayload::Task {
                id: row.task_id,
                title: row.title.clone(),
                current_project_id: row.project_id,
                parent_task_id: row.parent_task_id,
            });
        }

        if row_resp.hovered() && !drag_active {
            ui.set_cursor(CursorIcon::Pointer);
        }
        if let Some(cm) = context_menu
            && row_action.is_none()
            && parity_row_action.is_none()
            && !expanded_interacted
            && let Some(anchor) = context_menu_trigger_point(ui, &row_resp, cm, drag_active)
        {
            row_action = Some(ForecastUiAction::ContextMenuTask {
                task_id: row.task_id,
                anchor,
            });
        } else if !drag_active
            && row_action.is_none()
            && parity_row_action.is_none()
            && !expanded_interacted
            && (row_resp.clicked() || bubble_clicked)
        {
            let modifiers = ClickModifiers {
                ctrl_or_cmd: ui.input().command,
                shift: ui.input().shift,
            };
            parity_row_action = Some(ForecastParityAction::SelectTaskWithModifiers {
                task_id: row.task_id,
                modifiers,
            });
        }
    } else {
        let ((bubble_clicked, complete_resp, flag_resp), row_resp) =
            ui.key(("forecast_row_body", row_key), |ui| {
                ui.column()
                    .w_fill()
                    .px(14)
                    .py(9)
                    .rounded(8)
                    .hover(|s| s.bg(palette.row_hover))
                    .when(is_being_dragged, |c| c.opacity(0.48))
                    .children_with_response(|ui| {
                        let mut bubble = false;
                        let mut complete_r = None;
                        let mut flag_r = None;
                        ui.row().w_fill().gap(10).items_center().children(|ui| {
                            let (c_clicked, c_resp) =
                                ui.key(("forecast_complete", row_key), |ui| {
                                    completion_circle_button_with_spec(
                                        ui,
                                        row_key,
                                        &row.title,
                                        row.status_circle_spec(),
                                        palette,
                                    )
                                });
                            if c_clicked {
                                row_action = Some(ForecastUiAction::ToggleComplete(row.task_id));
                            }
                            complete_r = Some(c_resp);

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
                                render_entry_schedule_pills(
                                    ui,
                                    palette,
                                    accent,
                                    row,
                                    false,
                                    now_local,
                                    active_forecast_tag_title,
                                    default_times,
                                )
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

                            let (f_clicked, f_resp) = ui.key(("forecast_flag", row_key), |ui| {
                                forecast_flag_button(ui, palette, row)
                            });
                            if f_clicked {
                                row_action = Some(ForecastUiAction::ToggleFlag(row.task_id));
                            }
                            flag_r = Some(f_resp);
                        });
                        (
                            bubble,
                            complete_r.expect("complete response"),
                            flag_r.expect("flag response"),
                        )
                    })
            });

        if let Some(dd) = drag_drop {
            dd.track_draggable_excluding(ui, &row_resp, &[&complete_resp, &flag_resp], || {
                DragPayload::Task {
                    id: row.task_id,
                    title: row.title.clone(),
                    current_project_id: row.project_id,
                    parent_task_id: row.parent_task_id,
                }
            });
        }

        if row_resp.hovered() && !drag_active {
            ui.set_cursor(CursorIcon::Pointer);
        }
        if let Some(cm) = context_menu
            && let Some(anchor) = context_menu_trigger_point(ui, &row_resp, cm, drag_active)
        {
            row_action = Some(ForecastUiAction::ContextMenuTask {
                task_id: row.task_id,
                anchor,
            });
        } else if !drag_active && row_action.is_none() && (row_resp.clicked() || bubble_clicked) {
            row_action = Some(ForecastUiAction::SelectTask(row.task_id));
        }
    }

    if let Some(action) = row_action {
        actions.push(action);
    }
    if let Some(p_action) = parity_row_action {
        parity_actions.push(p_action);
    }
}

/// Renders crisp capsule pills distinguishing `截止` / `逾期`, `计划`, `推迟生效`, and Forecast Tag badges.
#[allow(clippy::too_many_arguments)]
fn render_entry_schedule_pills(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    row: &ForecastTaskRow,
    selected: bool,
    now_local: NaiveDateTime,
    active_forecast_tag_title: Option<&str>,
    default_times: DefaultTimes,
) -> bool {
    let mut clicked = false;
    let ref_year = now_local.year();

    if row.has_forecast_tag {
        let tag_color = forecast_tag_accent(palette.is_dark);
        let tag_label = active_forecast_tag_title.unwrap_or("预测标签");
        let bg = tag_color.alpha(if selected {
            0.22
        } else if palette.is_dark {
            0.20
        } else {
            0.10
        });
        clicked |= schedule_capsule_pill(
            ui,
            IconName::Tag,
            &truncate_chars(tag_label, 12),
            tag_color,
            bg,
            tag_color.alpha(0.42),
        );
    } else if row.entry_kind == ForecastEntryKind::TodayFocus
        && row.focus_reason == Some(ForecastFocusReason::Flagged)
    {
        let flag_color = palette.flag_active;
        let bg = flag_color.alpha(if selected {
            0.22
        } else if palette.is_dark {
            0.20
        } else {
            0.10
        });
        clicked |= schedule_capsule_pill(
            ui,
            IconName::Flag,
            "已标注",
            flag_color,
            bg,
            flag_color.alpha(0.40),
        );
    }

    if row.entry_kind.is_deferred_related() {
        let defer_text = match &row.effective_defer_at {
            Some(dt) if !schedule_matches_default_time(dt, default_times.defer) => {
                format!("推迟生效 {}", dt.time_part())
            }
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

    if row.entry_kind.is_planned_related() || row.has_planned {
        let planned_text = if row.entry_kind == ForecastEntryKind::PastPlanned {
            match &row.effective_planned_at {
                Some(dt) => format!(
                    "计划 {}",
                    format_compact_schedule_for_kind(
                        dt,
                        ScheduleKind::Planned,
                        default_times,
                        ref_year
                    )
                ),
                None => "过去计划".to_string(),
            }
        } else {
            match &row.effective_planned_at {
                Some(dt) if !schedule_matches_default_time(dt, default_times.planned) => {
                    format!("计划 {}", dt.time_part())
                }
                _ => "计划".to_string(),
            }
        };
        let color = planned_accent(palette.is_dark);
        let bg = color.alpha(if selected {
            0.18
        } else if palette.is_dark {
            0.20
        } else {
            0.10
        });
        clicked |= schedule_capsule_pill(
            ui,
            IconName::Calendar,
            &planned_text,
            color,
            bg,
            color.alpha(0.38),
        );
    }

    if row.entry_kind.is_due_related() {
        let (label, fg, bg, border) = match row.entry_kind {
            ForecastEntryKind::Overdue => {
                let text = match &row.effective_due_at {
                    Some(dt) => format!(
                        "逾期 {}",
                        format_compact_schedule_for_kind(
                            dt,
                            ScheduleKind::Due,
                            default_times,
                            ref_year
                        )
                    ),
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
                    Some(dt) if !schedule_matches_default_time(dt, default_times.due) => {
                        format!("截止 {}", dt.time_part())
                    }
                    _ => "截止".to_string(),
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
            ForecastEntryKind::DeferredOnDate
            | ForecastEntryKind::PastPlanned
            | ForecastEntryKind::PlannedOnDate
            | ForecastEntryKind::TodayFocus => unreachable!(),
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

fn forecast_flag_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    row: &ForecastTaskRow,
) -> (bool, Response) {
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
    let activated = canvas_activated(ui, &resp, false);
    (activated, resp)
}

fn render_forecast_empty_state(
    ui: &mut Ui<'_>,
    model: &ForecastUiModel,
    actions: &mut Vec<ForecastUiAction>,
) {
    let add_kind = model.options.assign_date_kind;
    let (title, description, cta_date) = match model.filter {
        ForecastFilterSelection::PastOverdue => (
            "暂无已逾期任务".to_string(),
            "所有已设截止时间的事项均按时推进，继续保持清爽节奏。".to_string(),
            None,
        ),
        ForecastFilterSelection::Day(date) => (
            format!("{} 暂无安排", format_day_heading(date, model.today)),
            format!(
                "点击下方按钮为此日快速规划{}动作，或点击上方日期格切换查看其他日期。",
                add_kind.short_label()
            ),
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
                        .button(format!("新建{}动作", add_kind.short_label()))
                        .primary()
                        .small()
                        .aria_label(format!("空态新建{}动作", add_kind.short_label()))
                        .clicked()
                {
                    actions.push(ForecastUiAction::CreateTaskOnDate {
                        date,
                        kind: add_kind,
                    });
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

const fn forecast_tag_accent(dark: bool) -> Color {
    if dark {
        COLOR_FORECAST_TAG_DARK
    } else {
        COLOR_FORECAST_TAG_LIGHT
    }
}

fn truncate_chars(text: &str, max_chars: usize) -> String {
    let mut chars = text.chars();
    let prefix: String = chars.by_ref().take(max_chars).collect();
    if chars.next().is_some() {
        format!("{prefix}…")
    } else {
        prefix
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
    use chrono::{Datelike, Duration, NaiveDate};
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Locale, Offscreen, Theme, Ui};
    use fovea_core::{TaskLifecycleStatus, TaskUrgency, normalize_defer_at, normalize_due_at};
    use uuid::Uuid;

    use super::{
        ForecastDateKind, ForecastEntryKind, ForecastFilterSelection, ForecastInspectorField,
        ForecastTaskRow, ForecastUiAction, ForecastUiModel, ForecastUiState, format_day_heading,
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
            project_id: None,
            parent_task_id: None,
            title: title.to_string(),
            note: Some("核对实验数据与提交清单".to_string()),
            project_title: Some("Q4 冲刺".to_string()),
            tag_titles: vec!["办公室".to_string()],
            effective_due_at: due.map(|s| normalize_due_at(s).unwrap()),
            effective_planned_at: None,
            effective_defer_at: defer.map(|s| normalize_defer_at(s).unwrap()),
            estimated_minutes: Some(30),
            entry_kind,
            has_planned: entry_kind.is_planned_related(),
            schedule_date,
            lifecycle_status: TaskLifecycleStatus::Active,
            flagged: false,
            inherited_flagged: false,
            flag_inheritance_source: None,
            urgency,
            is_repeating: false,
            is_action_group: false,
            has_forecast_tag: false,
            focus_reason: None,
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

        // Click header quick add -> emits CreateTaskOnDate for target_day and the default due field
        let add_bounds =
            find_node_bounds(&ctx, Role::Button, "新建当日截止动作").expect("quick add button");
        click_bounds(&mut ctx, &mut target, &mut harness, add_bounds);
        assert!(
            harness
                .actions
                .contains(&ForecastUiAction::CreateTaskOnDate {
                    date: target_day,
                    kind: ForecastDateKind::Due,
                })
        );
    }

    #[test]
    fn headless_add_controls_follow_assign_date_kind_in_label_and_action() {
        let today = sample_today();
        let now = today.and_hms_opt(9, 0, 0).unwrap();
        let target_day = today + Duration::days(3);
        let rows = vec![sample_row(
            "今日已有安排",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T18:00"),
            None,
            TaskUrgency::DueSoon,
        )];

        for (kind, short) in [
            (ForecastDateKind::Due, "截止"),
            (ForecastDateKind::Defer, "推迟"),
            (ForecastDateKind::Planned, "计划"),
        ] {
            let mut harness = ForecastHarness {
                model: ForecastUiModel::from_rows(
                    today,
                    now,
                    rows.clone(),
                    ForecastFilterSelection::All,
                    true,
                    None,
                )
                .with_assign_date_kind(kind),
                state: ForecastUiState::default(),
                actions: Vec::new(),
            };
            let mut ctx = headless_context();
            let mut target = Offscreen::new(900.0, 620.0, 1.0).unwrap();
            assert!(ctx.frame(&mut target, &mut harness).drawn);

            // Header quick add names the field and creates on today's date with that field.
            let quick_label = format!("新建当日{short}动作");
            let quick_bounds = find_node_bounds(&ctx, Role::Button, &quick_label)
                .unwrap_or_else(|| panic!("quick add button `{quick_label}`"));
            click_bounds(&mut ctx, &mut target, &mut harness, quick_bounds);
            assert_eq!(
                harness.actions,
                vec![ForecastUiAction::CreateTaskOnDate { date: today, kind }]
            );

            // Day section header `+ 添加` follows the same field.
            harness.actions.clear();
            let section_label = format!("在 {} 新建{short}任务", today.format("%Y-%m-%d"));
            let section_bounds = find_node_bounds(&ctx, Role::Button, &section_label)
                .unwrap_or_else(|| panic!("section add button `{section_label}`"));
            click_bounds(&mut ctx, &mut target, &mut harness, section_bounds);
            assert_eq!(
                harness.actions,
                vec![ForecastUiAction::CreateTaskOnDate { date: today, kind }]
            );

            // Empty-state call to action on a day without entries follows it too.
            harness.model.filter = ForecastFilterSelection::Day(target_day);
            harness.actions.clear();
            assert!(ctx.frame(&mut target, &mut harness).drawn);
            let empty_label = format!("空态新建{short}动作");
            let empty_bounds = find_node_bounds(&ctx, Role::Button, &empty_label)
                .unwrap_or_else(|| panic!("empty-state add button `{empty_label}`"));
            click_bounds(&mut ctx, &mut target, &mut harness, empty_bounds);
            assert_eq!(
                harness.actions,
                vec![ForecastUiAction::CreateTaskOnDate {
                    date: target_day,
                    kind,
                }]
            );
        }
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
            project_id: None,
            parent_task_id: None,
            title: title.to_string(),
            note: Some("00:00 推迟生效、00:01 截止".to_string()),
            project_title: Some("日常核查".to_string()),
            tag_titles: vec!["紧急".to_string()],
            effective_due_at: Some(normalize_due_at("2026-12-04T00:01").unwrap()),
            effective_planned_at: None,
            effective_defer_at: Some(normalize_defer_at("2026-12-04T00:00").unwrap()),
            estimated_minutes: Some(15),
            entry_kind: ForecastEntryKind::Overdue,
            has_planned: false,
            schedule_date: today,
            lifecycle_status: TaskLifecycleStatus::Active,
            flagged: false,
            inherited_flagged: false,
            flag_inheritance_source: None,
            urgency: TaskUrgency::Overdue,
            is_repeating: false,
            is_action_group: false,
            has_forecast_tag: false,
            focus_reason: None,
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

    struct AdvancedForecastHarness {
        model: ForecastUiModel,
        state: ForecastUiState,
        drag_drop: crate::drag_drop::DragDropState,
        actions: Vec<ForecastUiAction>,
        advanced_actions: Vec<super::ForecastAdvancedAction>,
        drop_outcomes: Vec<crate::drag_drop::DropReleaseOutcome>,
        ghost_rendered: bool,
    }

    impl AdvancedForecastHarness {
        fn new(model: ForecastUiModel) -> Self {
            Self {
                model,
                state: ForecastUiState::default(),
                drag_drop: crate::drag_drop::DragDropState::new(),
                actions: Vec::new(),
                advanced_actions: Vec::new(),
                drop_outcomes: Vec::new(),
                ghost_rendered: false,
            }
        }
    }

    impl App for AdvancedForecastHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let is_dark = ui.theme().is_dark();
            self.drag_drop.begin_frame(ui);
            let out = super::render_forecast_stage_advanced(
                ui,
                &self.model,
                &mut self.state,
                None,
                None,
                Some(&mut self.drag_drop),
            );
            self.actions.extend(out.actions);
            self.advanced_actions.extend(out.advanced_actions);
            if let Some(drop) = self.drag_drop.end_frame_with_forecast(ui) {
                self.drop_outcomes.push(drop);
            }
            self.ghost_rendered =
                crate::drag_drop::render_drag_ghost_overlay(ui, &self.drag_drop, is_dark);
        }
    }

    fn click_bounds_advanced(
        ctx: &mut Context,
        target: &mut Offscreen,
        harness: &mut AdvancedForecastHarness,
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

    #[test]
    fn opt15_from_snapshot_hydrates_focus_sublist_deduplicates_and_updates_today_count() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        let mut storage = fovea_core::Storage::open_in_memory().unwrap();
        let focus_tag = storage
            .create_tag(fovea_core::CreateTagInput {
                title: "今日重点".to_string(),
                ..fovea_core::CreateTagInput::default()
            })
            .unwrap();
        let hard_due_today = storage
            .create_task(fovea_core::CreateTaskInput {
                title: "今日硬截止兼重点".to_string(),
                due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
                tag_ids: vec![focus_tag.id],
                ..fovea_core::CreateTaskInput::default()
            })
            .unwrap();
        let flex_tag_task = storage
            .create_task(fovea_core::CreateTaskInput {
                title: "柔性预测标签任务".to_string(),
                tag_ids: vec![focus_tag.id],
                ..fovea_core::CreateTaskInput::default()
            })
            .unwrap();
        let flex_flag_task = storage
            .create_task(fovea_core::CreateTaskInput {
                title: "柔性已标注任务".to_string(),
                flagged: true,
                ..fovea_core::CreateTaskInput::default()
            })
            .unwrap();

        storage.set_forecast_tag_id(Some(focus_tag.id)).unwrap();
        storage.set_forecast_show_flagged(true).unwrap();

        let snap = storage
            .get_forecast_snapshot_from_settings(
                today,
                14,
                fovea_core::TaskViewFilter::Remaining,
                now,
            )
            .unwrap();
        let model = ForecastUiModel::from_snapshot(
            &snap,
            vec![super::ForecastTagOption {
                id: focus_tag.id,
                title: focus_tag.title.clone(),
            }],
            now,
            2,
            ForecastFilterSelection::All,
            true,
            None,
        );

        assert_eq!(model.today_due_count(), 1);
        assert_eq!(model.today_focus_count(), 2);
        assert_eq!(model.day_summaries[0].focus_count, 2);
        assert_eq!(model.day_summaries[0].visible_count(false), 3);
        assert!(model.header_subtitle().contains("2 项今日统筹"));

        // Hard-due today task carries Forecast Tag badge and is NOT duplicated in today_focus_tasks
        let hard_row = model
            .scheduled_tasks
            .iter()
            .find(|r| r.task_id == hard_due_today.id)
            .expect("hard due today row");
        assert!(hard_row.has_forecast_tag);
        assert!(
            !model
                .today_focus_tasks
                .iter()
                .any(|r| r.task_id == hard_due_today.id)
        );
        assert!(model.contains_visible_task(flex_tag_task.id));
        assert!(model.contains_visible_task(flex_flag_task.id));
        assert_eq!(
            model.first_date_for_task(flex_tag_task.id),
            Some(ForecastFilterSelection::Day(today))
        );
    }

    #[test]
    fn opt15_offscreen_options_popover_selects_forecast_tag_toggles_flagged_and_clears() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let tag_focus_id = Uuid::new_v4();
        let tag_office_id = Uuid::new_v4();

        let options = super::ForecastOptionsConfig {
            forecast_tag_id: None,
            forecast_tag_title: None,
            show_flagged: false,
            show_planned: true,
            assign_date_kind: ForecastDateKind::Due,
            available_tags: vec![
                super::ForecastTagOption {
                    id: tag_focus_id,
                    title: "今日重点".to_string(),
                },
                super::ForecastTagOption {
                    id: tag_office_id,
                    title: "办公室".to_string(),
                },
            ],
        };
        let model = ForecastUiModel::from_rows(
            today,
            now,
            Vec::new(),
            ForecastFilterSelection::All,
            true,
            None,
        )
        .with_options_and_focus(options, Vec::new());

        let mut harness = AdvancedForecastHarness::new(model);
        let mut ctx = headless_context();
        let mut target = Offscreen::new(980.0, 680.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // 1. Open "预测选项" popover and select "今日重点"
        let opts_btn =
            find_node_bounds(&ctx, Role::Button, "预测选项").expect("forecast options button");
        click_bounds_advanced(&mut ctx, &mut target, &mut harness, opts_btn);
        assert!(has_text(&ctx, "预测专属标签"));

        let tag_btn = find_node_bounds(&ctx, Role::Button, "选择预测标签：今日重点")
            .expect("forecast tag choice");
        click_bounds_advanced(&mut ctx, &mut target, &mut harness, tag_btn);
        assert!(
            harness
                .advanced_actions
                .contains(&super::ForecastAdvancedAction::SetForecastTag(Some(
                    tag_focus_id
                )))
        );

        // Apply selection to model, re-open popover, and toggle "在今日并入已标注任务"
        harness.model.options.forecast_tag_id = Some(tag_focus_id);
        harness.model.options.forecast_tag_title = Some("今日重点".to_string());
        harness.advanced_actions.clear();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let opts_btn2 =
            find_node_bounds(&ctx, Role::Button, "预测选项").expect("forecast options button");
        click_bounds_advanced(&mut ctx, &mut target, &mut harness, opts_btn2);

        let flag_toggle = find_node_bounds(&ctx, Role::CheckBox, "在今日并入已标注任务")
            .expect("show flagged checkbox");
        click_bounds_advanced(&mut ctx, &mut target, &mut harness, flag_toggle);
        assert!(
            harness
                .advanced_actions
                .contains(&super::ForecastAdvancedAction::SetShowFlagged(true))
        );

        // 3. Clear Forecast Tag via "清除预测标签" button inside popover
        harness.advanced_actions.clear();
        let clear_btn = find_node_bounds(&ctx, Role::Button, "清除预测标签")
            .expect("clear forecast tag button");
        click_bounds_advanced(&mut ctx, &mut target, &mut harness, clear_btn);
        assert!(
            harness
                .advanced_actions
                .contains(&super::ForecastAdvancedAction::SetForecastTag(None))
        );
    }

    #[test]
    fn offscreen_options_popover_picks_add_or_drag_assign_date_kind() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let model = ForecastUiModel::from_rows(
            today,
            now,
            Vec::new(),
            ForecastFilterSelection::All,
            true,
            None,
        );
        assert_eq!(model.options.assign_date_kind, ForecastDateKind::Due);

        let mut harness = AdvancedForecastHarness::new(model);
        let mut ctx = headless_context();
        let mut target = Offscreen::new(980.0, 760.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let opts_btn =
            find_node_bounds(&ctx, Role::Button, "预测选项").expect("forecast options button");
        click_bounds_advanced(&mut ctx, &mut target, &mut harness, opts_btn);
        assert!(has_text(&ctx, "添加或拖拽时设置"));

        let selected_value = |ctx: &Context, kind: ForecastDateKind| {
            let label = format!("添加或拖拽时设置：{}", kind.label());
            ctx.accessibility()
                .nodes
                .iter()
                .find(|(_, node)| node.role() == Role::Button && node.label() == Some(&label))
                .and_then(|(_, node)| node.value().map(str::to_string))
        };
        // Default: 截止日期 is the selected option of the three.
        assert_eq!(
            selected_value(&ctx, ForecastDateKind::Due).as_deref(),
            Some("已选中")
        );
        assert_eq!(
            selected_value(&ctx, ForecastDateKind::Defer).as_deref(),
            Some("未选中")
        );
        assert_eq!(
            selected_value(&ctx, ForecastDateKind::Planned).as_deref(),
            Some("未选中")
        );

        // Clicking the already-selected option emits nothing.
        let due_btn =
            find_node_bounds(&ctx, Role::Button, "添加或拖拽时设置：截止日期").expect("due option");
        click_bounds_advanced(&mut ctx, &mut target, &mut harness, due_btn);
        assert!(harness.advanced_actions.is_empty());

        // Clicking 计划日期 emits the setting change; the popover stays open and, once the shell
        // applies it, shows the new selection.
        let planned_btn = find_node_bounds(&ctx, Role::Button, "添加或拖拽时设置：计划日期")
            .expect("planned option");
        click_bounds_advanced(&mut ctx, &mut target, &mut harness, planned_btn);
        assert_eq!(
            harness.advanced_actions,
            vec![super::ForecastAdvancedAction::SetAssignDateKind(
                ForecastDateKind::Planned
            )]
        );
        harness.model.options.assign_date_kind = ForecastDateKind::Planned;
        harness.advanced_actions.clear();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert_eq!(
            selected_value(&ctx, ForecastDateKind::Planned).as_deref(),
            Some("已选中")
        );
        assert_eq!(
            selected_value(&ctx, ForecastDateKind::Due).as_deref(),
            Some("未选中")
        );

        let defer_btn = find_node_bounds(&ctx, Role::Button, "添加或拖拽时设置：推迟日期")
            .expect("defer option");
        click_bounds_advanced(&mut ctx, &mut target, &mut harness, defer_btn);
        assert_eq!(
            harness.advanced_actions,
            vec![super::ForecastAdvancedAction::SetAssignDateKind(
                ForecastDateKind::Defer
            )]
        );
    }

    #[test]
    fn opt15_offscreen_renders_today_focus_subsection_without_duplicating_hard_due_tasks() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let focus_tag_id = Uuid::new_v4();

        let mut hard_due = sample_row(
            "今日硬截止发版",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T18:00"),
            None,
            TaskUrgency::DueSoon,
        );
        hard_due.tag_titles = vec!["今日重点".to_string()];

        // Intentionally pass a duplicate of hard_due inside focus_rows to verify defensive dedup
        let dup_attempt = hard_due.clone();

        let mut flex_tag = sample_row(
            "打磨预测交互细节",
            ForecastEntryKind::TodayFocus,
            today,
            None,
            None,
            TaskUrgency::None,
        );
        flex_tag.has_forecast_tag = true;
        flex_tag.focus_reason = Some(fovea_core::ForecastFocusReason::ForecastTag);

        let mut flex_flag = sample_row(
            "回访重要客户反馈",
            ForecastEntryKind::TodayFocus,
            today,
            None,
            None,
            TaskUrgency::None,
        );
        flex_flag.flagged = true;
        flex_flag.focus_reason = Some(fovea_core::ForecastFocusReason::Flagged);

        let options = super::ForecastOptionsConfig {
            forecast_tag_id: Some(focus_tag_id),
            forecast_tag_title: Some("今日重点".to_string()),
            show_flagged: true,
            show_planned: true,
            assign_date_kind: ForecastDateKind::Due,
            available_tags: vec![super::ForecastTagOption {
                id: focus_tag_id,
                title: "今日重点".to_string(),
            }],
        };

        let model = ForecastUiModel::from_rows(
            today,
            now,
            vec![hard_due],
            ForecastFilterSelection::All,
            true,
            None,
        )
        .with_options_and_focus(options, vec![dup_attempt, flex_tag, flex_flag]);

        let mut harness = AdvancedForecastHarness::new(model);
        let mut ctx = headless_context();
        let mut target = Offscreen::new(980.0, 680.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Today focus subheader and flexible items render cleanly
        assert!(has_text(&ctx, "🏷 今日重点（预测标签） / 🚩 已标注"));
        assert!(has_text(&ctx, "打磨预测交互细节"));
        assert!(has_text(&ctx, "回访重要客户反馈"));

        // Hard-due today task appears strictly ONCE (never duplicated!)
        let hard_due_checkbox_count = ctx
            .accessibility()
            .nodes
            .iter()
            .filter(|(_, node)| {
                node.role() == Role::CheckBox && node.label() == Some("完成状态：今日硬截止发版")
            })
            .count();
        assert_eq!(
            hard_due_checkbox_count, 1,
            "hard-due task must appear exactly once, never duplicated in Today focus"
        );
    }

    #[test]
    fn opt15_offscreen_drag_forecast_task_to_date_tile_highlights_and_emits_reschedule() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let tomorrow = today + Duration::days(1);

        let task = sample_row(
            "待拖拽改期的今日任务",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T18:00"),
            None,
            TaskUrgency::DueSoon,
        );
        let task_id = task.task_id;

        let model = ForecastUiModel::from_rows(
            today,
            now,
            vec![task],
            ForecastFilterSelection::All,
            true,
            None,
        );
        let mut harness = AdvancedForecastHarness::new(model);
        let mut ctx = headless_context();
        let mut target = Offscreen::new(980.0, 680.0, 1.0).unwrap();

        // Frame 0: layout populates date tiles and task row
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let task_bounds = find_text_bounds(&ctx, "待拖拽改期的今日任务").expect("task bounds");
        let tomorrow_bounds =
            find_node_bounds(&ctx, Role::Button, "预测日期：2026-12-05").expect("tomorrow tile");
        let past_bounds =
            find_node_bounds(&ctx, Role::Button, "预测日期：过去").expect("past tile");
        let future_bounds =
            find_node_bounds(&ctx, Role::Button, "预测日期：未来").expect("future tile");

        let start = (
            ((task_bounds.x0 + task_bounds.x1) * 0.5) as f32,
            ((task_bounds.y0 + task_bounds.y1) * 0.5) as f32,
        );
        let tomorrow_center = (
            ((tomorrow_bounds.x0 + tomorrow_bounds.x1) * 0.5) as f32,
            ((tomorrow_bounds.y0 + tomorrow_bounds.y1) * 0.5) as f32,
        );
        let past_center = (
            ((past_bounds.x0 + past_bounds.x1) * 0.5) as f32,
            ((past_bounds.y0 + past_bounds.y1) * 0.5) as f32,
        );
        let future_center = (
            ((future_bounds.x0 + future_bounds.x1) * 0.5) as f32,
            ((future_bounds.y0 + future_bounds.y1) * 0.5) as f32,
        );

        // Press task row -> Pending (not active yet)
        ctx.input.pointer = Some(start);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(harness.drag_drop.is_pending());

        // Drag onto "过去" tile -> NOT a valid single-day reschedule target
        ctx.input.pointer = Some(past_center);
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(harness.drag_drop.is_dragging());
        assert_eq!(harness.drag_drop.hovered_forecast_date(), None);

        // Drag onto "未来" tile -> NOT a valid single-day reschedule target
        ctx.input.pointer = Some(future_center);
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert_eq!(harness.drag_drop.hovered_forecast_date(), None);

        // Drag onto tomorrow tile -> highlights tile and renders ghost
        ctx.input.pointer = Some(tomorrow_center);
        ctx.input.down = true;
        let drag_out = ctx.frame(&mut target, &mut harness);
        assert!(harness.drag_drop.is_dragging());
        assert!(harness.ghost_rendered);
        assert_eq!(drag_out.cursor, cpui::CursorIcon::Grabbing);
        assert!(harness.drag_drop.is_container_highlighted(
            crate::drag_drop::ContainerTargetId::ForecastDateTile(tomorrow)
        ));
        assert_eq!(harness.drag_drop.hovered_forecast_date(), Some(tomorrow));

        // Release over tomorrow tile -> emits AssignTaskDate (default due field) and does NOT
        // trigger SetFilter
        harness.actions.clear();
        ctx.input.pointer = Some(tomorrow_center);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(harness.drag_drop.is_idle());
        assert_eq!(
            harness.drop_outcomes,
            vec![crate::drag_drop::DropReleaseOutcome::Forecast(
                crate::drag_drop::ForecastDropCommand::AssignTaskDate {
                    task_id,
                    target_date: tomorrow,
                    kind: ForecastDateKind::Due,
                }
            )]
        );
        assert!(
            !harness
                .actions
                .iter()
                .any(|a| matches!(a, ForecastUiAction::SetFilter(_))),
            "dropping a task onto a date tile must not toggle date-strip filter"
        );
    }

    #[test]
    fn opt15_offscreen_right_click_cancels_forecast_task_drag_without_reschedule() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let target_day = today + Duration::days(2);

        let task = sample_row(
            "右键取消拖拽任务",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T15:00"),
            None,
            TaskUrgency::DueSoon,
        );
        let model = ForecastUiModel::from_rows(
            today,
            now,
            vec![task],
            ForecastFilterSelection::All,
            true,
            None,
        );
        let mut harness = AdvancedForecastHarness::new(model);
        let mut ctx = headless_context();
        let mut target = Offscreen::new(980.0, 680.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let task_bounds = find_text_bounds(&ctx, "右键取消拖拽任务").expect("task bounds");
        let day2_bounds =
            find_node_bounds(&ctx, Role::Button, "预测日期：2026-12-06").expect("day+2 tile");

        let start = (
            ((task_bounds.x0 + task_bounds.x1) * 0.5) as f32,
            ((task_bounds.y0 + task_bounds.y1) * 0.5) as f32,
        );
        let day2_center = (
            ((day2_bounds.x0 + day2_bounds.x1) * 0.5) as f32,
            ((day2_bounds.y0 + day2_bounds.y1) * 0.5) as f32,
        );

        // Start drag and hover over day+2 tile
        ctx.input.pointer = Some(start);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        ctx.input.pointer = Some(day2_center);
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert_eq!(harness.drag_drop.hovered_forecast_date(), Some(target_day));

        // Right-click cancels active drag immediately
        ctx.input.pointer = Some(day2_center);
        ctx.input.secondary = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(harness.drag_drop.is_idle());
        assert!(!harness.ghost_rendered);

        // Subsequent release emits nothing
        ctx.input.pointer = Some(day2_center);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(harness.drop_outcomes.is_empty());
    }

    #[test]
    fn opt15_offscreen_150_dpi_and_30_frame_steady_state_no_repaint() {
        let today = sample_today();
        let now = today.and_hms_opt(11, 0, 0).unwrap();
        let tag_id = Uuid::new_v4();

        let due_row = sample_row(
            "高分屏截止任务",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T19:00"),
            None,
            TaskUrgency::DueSoon,
        );
        let mut focus_row = sample_row(
            "高分屏今日重点统筹项",
            ForecastEntryKind::TodayFocus,
            today,
            None,
            None,
            TaskUrgency::None,
        );
        focus_row.has_forecast_tag = true;
        focus_row.focus_reason = Some(fovea_core::ForecastFocusReason::ForecastTag);

        let options = super::ForecastOptionsConfig {
            forecast_tag_id: Some(tag_id),
            forecast_tag_title: Some("今日重点".to_string()),
            show_flagged: true,
            show_planned: true,
            assign_date_kind: ForecastDateKind::Due,
            available_tags: vec![super::ForecastTagOption {
                id: tag_id,
                title: "今日重点".to_string(),
            }],
        };

        let model = ForecastUiModel::from_rows(
            today,
            now,
            vec![due_row],
            ForecastFilterSelection::All,
            true,
            None,
        )
        .with_options_and_focus(options, vec![focus_row]);

        let mut harness = AdvancedForecastHarness::new(model);
        let mut ctx = headless_context();
        let mut target = Offscreen::new(980.0, 680.0, 1.5).unwrap();

        // Warm-up frames settle layout & virtualized viewport measurement at 150% DPI
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "高分屏截止任务"));
        assert!(has_text(&ctx, "高分屏今日重点统筹项"));
        assert!(has_text(&ctx, "今日重点"));

        // 30 consecutive steady-state frames must maintain repaint == false
        for frame_idx in 0..30 {
            let out = ctx.frame(&mut target, &mut harness);
            assert!(
                !out.repaint,
                "150% DPI steady-state frame #{frame_idx} must keep repaint == false"
            );
        }
    }

    // -----------------------------------------------------------------------
    // OPT-26 + OPT-23 + OPT-24 Unit & Headless Offscreen Tests
    // -----------------------------------------------------------------------

    struct ParityForecastHarness {
        model: ForecastUiModel,
        state: ForecastUiState,
        cal_state: super::ForecastMiniCalendarState,
        month_counts: Option<fovea_core::storage::forecast::ForecastMonthDayCounts>,
        show_mini_calendar: bool,
        drag_drop: crate::drag_drop::DragDropState,
        selected_ids: std::collections::HashSet<Uuid>,
        cleanup_grace: crate::cleanup_grace::CleanUpGraceState,
        grace_lookup_map: std::collections::HashMap<Uuid, fovea_core::TaskItemView>,
        task_views: Vec<fovea_core::TaskItemView>,
        inline_edit: crate::inline_edit::InlineOutlineState,
        all_projects: Vec<fovea_core::ProjectSummary>,
        all_tags: Vec<fovea_core::TagSummary>,
        expanded_notes: crate::note_links::ExpandedNotesState,
        row_field_visibility: crate::display_popover::RowFieldVisibility,
        ui_actions: Vec<ForecastUiAction>,
        advanced_actions: Vec<super::ForecastAdvancedAction>,
        parity_actions: Vec<super::ForecastParityAction>,
        mini_cal_actions: Vec<super::ForecastMiniCalendarAction>,
        drop_outcomes: Vec<crate::drag_drop::DropReleaseOutcome>,
        last_visible_order: Vec<Uuid>,
    }

    impl ParityForecastHarness {
        fn new(model: ForecastUiModel) -> Self {
            let cal_state = super::ForecastMiniCalendarState::for_today(model.today);
            Self {
                model,
                state: ForecastUiState::default(),
                cal_state,
                month_counts: None,
                show_mini_calendar: false,
                drag_drop: crate::drag_drop::DragDropState::new(),
                selected_ids: std::collections::HashSet::new(),
                cleanup_grace: crate::cleanup_grace::CleanUpGraceState::default(),
                grace_lookup_map: std::collections::HashMap::new(),
                task_views: Vec::new(),
                inline_edit: crate::inline_edit::InlineOutlineState::new(),
                all_projects: Vec::new(),
                all_tags: Vec::new(),
                expanded_notes: crate::note_links::ExpandedNotesState::new(),
                row_field_visibility: crate::display_popover::RowFieldVisibility::default(),
                ui_actions: Vec::new(),
                advanced_actions: Vec::new(),
                parity_actions: Vec::new(),
                mini_cal_actions: Vec::new(),
                drop_outcomes: Vec::new(),
                last_visible_order: Vec::new(),
            }
        }
    }

    impl App for ParityForecastHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            self.drag_drop.begin_frame(ui);
            let grace_map = &self.grace_lookup_map;
            let lookup = |id: Uuid| grace_map.get(&id).cloned();

            ui.row().fill().children(|ui| {
                if self.show_mini_calendar {
                    let cal_acts = super::render_forecast_mini_calendar_sidebar(
                        ui,
                        &self.model,
                        &mut self.cal_state,
                        self.month_counts.as_ref(),
                        244.0,
                        Some(&mut self.drag_drop),
                    );
                    self.mini_cal_actions.extend(cal_acts);
                }

                let mut parity = super::ForecastParityContext::new(&self.selected_ids)
                    .with_cleanup_grace(&self.cleanup_grace)
                    .with_grace_task_lookup(&lookup)
                    .with_task_views(&self.task_views)
                    .with_inline_edit(&mut self.inline_edit)
                    .with_projects_and_tags(&self.all_projects, &self.all_tags)
                    .with_due_soon_days(2)
                    .with_expanded_notes(&self.expanded_notes)
                    .with_row_field_visibility(self.row_field_visibility);

                let out = super::render_forecast_stage_parity(
                    ui,
                    &self.model,
                    &mut self.state,
                    None,
                    None,
                    Some(&mut self.drag_drop),
                    &mut parity,
                );
                self.ui_actions.extend(out.actions);
                self.advanced_actions.extend(out.advanced_actions);
                self.parity_actions.extend(out.parity_actions);
                self.last_visible_order = out.visible_task_order;
            });

            if let Some(outcome) = self.drag_drop.end_frame_with_forecast(ui) {
                self.drop_outcomes.push(outcome);
            }
        }
    }

    fn click_point_parity(
        ctx: &mut Context,
        target: &mut Offscreen,
        harness: &mut ParityForecastHarness,
        pt: (f32, f32),
        command: bool,
        shift: bool,
    ) {
        ctx.input.pointer = Some(pt);
        ctx.input.command = command;
        ctx.input.shift = shift;
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(target, harness).drawn);
        ctx.input.pressed = false;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(target, harness).drawn);
        ctx.input.released = false;
        ctx.input.command = false;
        ctx.input.shift = false;
        ctx.input.pointer = None;
        assert!(ctx.frame(target, harness).drawn);
    }

    fn click_bounds_parity(
        ctx: &mut Context,
        target: &mut Offscreen,
        harness: &mut ParityForecastHarness,
        bounds: AccessRect,
        command: bool,
        shift: bool,
    ) {
        let center = (
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        click_point_parity(ctx, target, harness, center, command, shift);
    }

    #[test]
    fn opt26_mini_calendar_state_month_navigation_and_jump_to_today() {
        let today = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let mut st = super::ForecastMiniCalendarState::for_today(today);
        assert_eq!(st.month_title(), "2026年12月");
        assert_eq!(st.grid_dates().len(), 42);

        st.next_month();
        assert_eq!((st.display_year, st.display_month), (2027, 1));
        assert_eq!(st.month_title(), "2027年1月");

        st.prev_month();
        assert_eq!((st.display_year, st.display_month), (2026, 12));
        st.prev_month();
        assert_eq!((st.display_year, st.display_month), (2026, 11));

        let far = NaiveDate::from_ymd_opt(2027, 3, 20).unwrap();
        st.sync_from_filter(ForecastFilterSelection::Day(far));
        assert_eq!((st.display_year, st.display_month), (2027, 3));
        assert_eq!(st.selected_filter, ForecastFilterSelection::Day(far));

        st.jump_to_today(today);
        assert_eq!((st.display_year, st.display_month), (2026, 12));
        assert_eq!(st.selected_filter, ForecastFilterSelection::Day(today));
    }

    #[test]
    fn opt26_offscreen_mini_calendar_month_flip_today_reset_and_day_select() {
        let today = sample_today(); // 2026-12-04
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let model = ForecastUiModel::from_rows(
            today,
            now,
            vec![sample_row(
                "今日待办",
                ForecastEntryKind::DueOnDate,
                today,
                Some("2026-12-04T18:00"),
                None,
                TaskUrgency::DueSoon,
            )],
            ForecastFilterSelection::All,
            true,
            None,
        );
        let mut harness = ParityForecastHarness::new(model);
        harness.show_mini_calendar = true;

        let mut ctx = headless_context();
        let mut target = Offscreen::new(1120.0, 760.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "2026年12月"));

        // 1. Click '>' next month -> switches to 2027年1月
        let next_btn = find_node_bounds(&ctx, Role::Button, "下个月").expect("next month button");
        click_bounds_parity(&mut ctx, &mut target, &mut harness, next_btn, false, false);
        assert_eq!(
            harness.mini_cal_actions.last(),
            Some(&super::ForecastMiniCalendarAction::MonthChanged {
                year: 2027,
                month: 1,
            })
        );
        assert!(has_text(&ctx, "2027年1月"));

        // 2. Click specific date 2027-01-15 in mini calendar
        let jan15_btn = find_node_bounds(&ctx, Role::Button, "迷你月历日期：2027-01-15")
            .expect("2027-01-15 cell");
        click_bounds_parity(&mut ctx, &mut target, &mut harness, jan15_btn, false, false);
        let jan15 = NaiveDate::from_ymd_opt(2027, 1, 15).unwrap();
        assert_eq!(
            harness.mini_cal_actions.last(),
            Some(&super::ForecastMiniCalendarAction::SelectFilter(
                ForecastFilterSelection::Day(jan15)
            ))
        );
        harness.model.filter = ForecastFilterSelection::Day(jan15);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // 3. Click '今天' quick return -> resets month to 2026年12月 & selects today
        harness.mini_cal_actions.clear();
        let today_btn = find_node_bounds(&ctx, Role::Button, "回到今天").expect("today button");
        click_bounds_parity(&mut ctx, &mut target, &mut harness, today_btn, false, false);
        assert!(harness.mini_cal_actions.contains(
            &super::ForecastMiniCalendarAction::MonthChanged {
                year: 2026,
                month: 12,
            }
        ));
        assert!(harness.mini_cal_actions.contains(
            &super::ForecastMiniCalendarAction::SelectFilter(ForecastFilterSelection::Day(today))
        ));
        assert!(has_text(&ctx, "2026年12月"));
    }

    #[test]
    fn opt26_offscreen_far_future_anchor_date_renders_tasks_beyond_14_days() {
        let mut storage = fovea_core::Storage::open_in_memory().unwrap();
        let today = sample_today(); // 2026-12-04
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let far_date = NaiveDate::from_ymd_opt(2027, 1, 15).unwrap(); // 42 days ahead

        storage
            .create_task(fovea_core::CreateTaskInput {
                title: "跨月远期截止任务".to_string(),
                due_at: Some(normalize_due_at("2027-01-15T18:00").unwrap()),
                ..fovea_core::CreateTaskInput::default()
            })
            .unwrap();
        storage
            .create_task(fovea_core::CreateTaskInput {
                title: "跨月远期计划任务".to_string(),
                planned_at: Some(normalize_defer_at("2027-01-15T09:00").unwrap()),
                ..fovea_core::CreateTaskInput::default()
            })
            .unwrap();
        storage
            .create_task(fovea_core::CreateTaskInput {
                title: "跨月远期推迟生效".to_string(),
                defer_at: Some(normalize_defer_at("2027-01-15T08:00").unwrap()),
                ..fovea_core::CreateTaskInput::default()
            })
            .unwrap();
        storage
            .create_task(fovea_core::CreateTaskInput {
                title: "今日无关任务".to_string(),
                due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
                ..fovea_core::CreateTaskInput::default()
            })
            .unwrap();

        let anchor = storage
            .get_forecast_snapshot_at_anchor(
                today,
                far_date,
                14,
                fovea_core::TaskViewFilter::Remaining,
                now,
                fovea_core::ForecastQueryOptions::default(),
            )
            .unwrap();
        let model = ForecastUiModel::from_anchor_snapshot(
            &anchor,
            Vec::new(),
            now,
            2,
            ForecastFilterSelection::Day(far_date),
            true,
            None,
        );
        let mut harness = ParityForecastHarness::new(model);
        harness.show_mini_calendar = true;
        harness
            .cal_state
            .sync_from_filter(ForecastFilterSelection::Day(far_date));
        harness.month_counts = Some(
            storage
                .get_forecast_month_day_counts(
                    2027,
                    1,
                    fovea_core::TaskViewFilter::Remaining,
                    now,
                    fovea_core::ForecastQueryOptions::default(),
                )
                .unwrap(),
        );

        let mut ctx = headless_context();
        let mut target = Offscreen::new(1120.0, 760.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert!(has_text(&ctx, "2027年1月15日"));
        assert!(has_text(&ctx, "跨月远期截止任务"));
        assert!(has_text(&ctx, "跨月远期计划任务"));
        assert!(has_text(&ctx, "跨月远期推迟生效"));
        assert!(!has_text(&ctx, "今日无关任务"));
    }

    #[test]
    fn opt26_offscreen_drag_task_to_mini_calendar_cross_month_date_triggers_reschedule() {
        let today = sample_today(); // 2026-12-04
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let target_date = NaiveDate::from_ymd_opt(2027, 1, 15).unwrap();

        let row = sample_row(
            "跨月拖拽待改期任务",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T18:00"),
            None,
            TaskUrgency::DueSoon,
        );
        let task_id = row.task_id;
        let model = ForecastUiModel::from_rows(
            today,
            now,
            vec![row],
            ForecastFilterSelection::All,
            true,
            None,
        );
        let mut harness = ParityForecastHarness::new(model);
        harness.show_mini_calendar = true;
        // Navigate mini calendar to next month (Jan 2027) while Forecast timeline still shows Today!
        harness.cal_state.next_month();

        let mut ctx = headless_context();
        let mut target = Offscreen::new(1180.0, 760.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let row_bounds = find_text_bounds(&ctx, "跨月拖拽待改期任务").expect("task row bounds");
        let jan15_bounds = find_node_bounds(&ctx, Role::Button, "迷你月历日期：2027-01-15")
            .expect("2027-01-15 mini calendar cell");

        let start = (
            ((row_bounds.x0 + row_bounds.x1) / 2.0) as f32,
            ((row_bounds.y0 + row_bounds.y1) / 2.0) as f32,
        );
        let dest = (
            ((jan15_bounds.x0 + jan15_bounds.x1) / 2.0) as f32,
            ((jan15_bounds.y0 + jan15_bounds.y1) / 2.0) as f32,
        );

        // Press on task row
        ctx.input.pointer = Some(start);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(harness.drag_drop.is_pending());

        // Move across into next-month mini calendar cell
        ctx.input.pressed = false;
        ctx.input.pointer = Some(dest);
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(harness.drag_drop.is_dragging());
        assert_eq!(harness.drag_drop.hovered_forecast_date(), Some(target_date));
        assert!(harness.drag_drop.is_container_highlighted(
            crate::drag_drop::ContainerTargetId::ForecastDateTile(target_date)
        ));

        // Release -> emits ForecastDropCommand::AssignTaskDate for the default due field
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        ctx.input.released = false;
        assert_eq!(
            harness.drop_outcomes,
            vec![crate::drag_drop::DropReleaseOutcome::Forecast(
                crate::drag_drop::ForecastDropCommand::AssignTaskDate {
                    task_id,
                    target_date,
                    kind: ForecastDateKind::Due,
                }
            )]
        );
    }

    #[test]
    fn offscreen_every_forecast_day_target_registers_the_configured_assign_date_kind() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let strip_day = today + Duration::days(2);
        let calendar_day = NaiveDate::from_ymd_opt(2026, 12, 20).unwrap();

        // (drop target accessibility label, date it stands for)
        let targets = [
            (
                format!("预测日期：{}", strip_day.format("%Y-%m-%d")),
                strip_day,
            ),
            (
                format!("迷你月历日期：{}", calendar_day.format("%Y-%m-%d")),
                calendar_day,
            ),
            ("迷你月历快捷：今天".to_string(), today),
        ];

        for kind in ForecastDateKind::ALL {
            for (label, date) in &targets {
                let row = sample_row(
                    "按设置改期的任务",
                    ForecastEntryKind::DueOnDate,
                    today,
                    Some("2026-12-04T18:00"),
                    None,
                    TaskUrgency::DueSoon,
                );
                let task_id = row.task_id;
                let model = ForecastUiModel::from_rows(
                    today,
                    now,
                    vec![row],
                    ForecastFilterSelection::All,
                    true,
                    None,
                )
                .with_assign_date_kind(kind);
                let mut harness = ParityForecastHarness::new(model);
                harness.show_mini_calendar = true;

                let mut ctx = headless_context();
                let mut target = Offscreen::new(1180.0, 760.0, 1.0).unwrap();
                assert!(ctx.frame(&mut target, &mut harness).drawn);
                assert!(ctx.frame(&mut target, &mut harness).drawn);

                let row_bounds = find_text_bounds(&ctx, "按设置改期的任务").expect("task row");
                let dest_bounds = find_node_bounds(&ctx, Role::Button, label)
                    .unwrap_or_else(|| panic!("drop target `{label}`"));
                let start = (
                    ((row_bounds.x0 + row_bounds.x1) / 2.0) as f32,
                    ((row_bounds.y0 + row_bounds.y1) / 2.0) as f32,
                );
                let dest = (
                    ((dest_bounds.x0 + dest_bounds.x1) / 2.0) as f32,
                    ((dest_bounds.y0 + dest_bounds.y1) / 2.0) as f32,
                );

                ctx.input.pointer = Some(start);
                ctx.input.pressed = true;
                ctx.input.down = true;
                assert!(ctx.frame(&mut target, &mut harness).drawn);
                ctx.input.pressed = false;
                ctx.input.pointer = Some(dest);
                assert!(ctx.frame(&mut target, &mut harness).drawn);
                assert_eq!(
                    harness.drag_drop.hovered_forecast_date_kind(),
                    Some(kind),
                    "hover over `{label}` with setting {kind:?}"
                );
                assert_eq!(
                    harness.drag_drop.action_hint(),
                    Some(format!(
                        "{} → {}月{}日",
                        kind.short_label(),
                        date.month(),
                        date.day()
                    ))
                );

                ctx.input.released = true;
                ctx.input.down = false;
                assert!(ctx.frame(&mut target, &mut harness).drawn);
                assert_eq!(
                    harness.drop_outcomes,
                    vec![crate::drag_drop::DropReleaseOutcome::Forecast(
                        crate::drag_drop::ForecastDropCommand::AssignTaskDate {
                            task_id,
                            target_date: *date,
                            kind,
                        }
                    )],
                    "drop on `{label}` with setting {kind:?}"
                );
            }
        }
    }

    #[test]
    fn opt23_offscreen_forecast_ctrl_and_shift_click_multi_select_and_highlight() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let r1 = sample_row(
            "多选任务一",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T15:00"),
            None,
            TaskUrgency::DueSoon,
        );
        let r2 = sample_row(
            "多选任务二",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T16:00"),
            None,
            TaskUrgency::DueSoon,
        );
        let r3 = sample_row(
            "多选任务三",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T17:00"),
            None,
            TaskUrgency::DueSoon,
        );
        let (id1, id2, id3) = (r1.task_id, r2.task_id, r3.task_id);

        let model = ForecastUiModel::from_rows(
            today,
            now,
            vec![r1, r2, r3],
            ForecastFilterSelection::All,
            true,
            Some(id1),
        );
        let mut harness = ParityForecastHarness::new(model);
        harness.selected_ids.insert(id1);

        let mut ctx = headless_context();
        let mut target = Offscreen::new(980.0, 680.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert_eq!(harness.last_visible_order, vec![id1, id2, id3]);

        // Ctrl+Click task 3 -> captures ClickModifiers::ctrl()
        let b3 = find_text_bounds(&ctx, "多选任务三").expect("row 3 bounds");
        click_bounds_parity(&mut ctx, &mut target, &mut harness, b3, true, false);
        assert!(harness.parity_actions.contains(
            &super::ForecastParityAction::SelectTaskWithModifiers {
                task_id: id3,
                modifiers: crate::multi_select::ClickModifiers::ctrl(),
            }
        ));
        assert!(harness.ui_actions.is_empty());

        // Shift+Click task 2 -> captures ClickModifiers::shift()
        harness.parity_actions.clear();
        let b2 = find_text_bounds(&ctx, "多选任务二").expect("row 2 bounds");
        click_bounds_parity(&mut ctx, &mut target, &mut harness, b2, false, true);
        assert!(harness.parity_actions.contains(
            &super::ForecastParityAction::SelectTaskWithModifiers {
                task_id: id2,
                modifiers: crate::multi_select::ClickModifiers::shift(),
            }
        ));

        // Render with all 3 tasks highlighted as multi-selected
        harness.selected_ids.insert(id2);
        harness.selected_ids.insert(id3);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "多选任务一"));
        assert!(has_text(&ctx, "多选任务二"));
        assert!(has_text(&ctx, "多选任务三"));
    }

    #[test]
    fn opt23_offscreen_forecast_cleanup_grace_keeps_completed_row_and_reverts() {
        let mut storage = fovea_core::Storage::open_in_memory().unwrap();
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        let keep = storage
            .create_task(fovea_core::CreateTaskInput {
                title: "今日保留未完成任务".to_string(),
                due_at: Some(normalize_due_at("2026-12-04T18:00").unwrap()),
                ..fovea_core::CreateTaskInput::default()
            })
            .unwrap();
        let done = storage
            .create_task(fovea_core::CreateTaskInput {
                title: "刚刚勾选的缓冲任务".to_string(),
                due_at: Some(normalize_due_at("2026-12-04T17:00").unwrap()),
                ..fovea_core::CreateTaskInput::default()
            })
            .unwrap();
        storage
            .set_task_status(done.id, TaskLifecycleStatus::Completed)
            .unwrap();

        // Reload snapshot under Remaining -> `done` is filtered out by DB query!
        let snap = storage
            .get_forecast_snapshot(
                today,
                14,
                fovea_core::TaskViewFilter::Remaining,
                now,
                fovea_core::ForecastQueryOptions::default(),
            )
            .unwrap();
        let model = ForecastUiModel::from_snapshot(
            &snap,
            Vec::new(),
            now,
            2,
            ForecastFilterSelection::All,
            true,
            None,
        );
        assert!(model.contains_task(keep.id));
        assert!(!model.contains_task(done.id));

        // Fetch full TaskItemView for `done` under All so grace lookup can hydrate it.
        let all_snap = storage
            .get_forecast_snapshot(
                today,
                14,
                fovea_core::TaskViewFilter::All,
                now,
                fovea_core::ForecastQueryOptions::default(),
            )
            .unwrap();
        let done_view = all_snap
            .view
            .days
            .iter()
            .flat_map(|b| b.all_items())
            .find(|it| it.task.task.id == done.id)
            .expect("done view")
            .task
            .clone();

        let mut harness = ParityForecastHarness::new(model);
        harness.grace_lookup_map.insert(done.id, done_view);
        harness.cleanup_grace.record_closed(
            crate::cleanup_grace::GraceEntry::new(
                done.id,
                TaskLifecycleStatus::Completed,
                std::time::Instant::now(),
            ),
            fovea_core::TaskViewFilter::Remaining,
        );

        let mut ctx = headless_context();
        let mut target = Offscreen::new(1020.0, 680.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Grace row remains visible in-place with status badge, undo pill, and header Clean Up pill!
        assert!(has_text(&ctx, "刚刚勾选的缓冲任务"));
        assert!(has_text(&ctx, "已完成"));
        let undo_btn = find_node_bounds(&ctx, Role::Button, "撤回：刚刚勾选的缓冲任务")
            .expect("row undo button");
        click_bounds_parity(&mut ctx, &mut target, &mut harness, undo_btn, false, false);
        assert!(
            harness
                .parity_actions
                .contains(&super::ForecastParityAction::RevertGraceTask(done.id))
        );

        // Clicking header Clean Up pill emits CleanUpGraceNow
        harness.parity_actions.clear();
        let cleanup_btn =
            find_node_bounds(&ctx, Role::Button, "清理已完成项 (1)").expect("cleanup pill");
        click_bounds_parity(
            &mut ctx,
            &mut target,
            &mut harness,
            cleanup_btn,
            false,
            false,
        );
        assert!(
            harness
                .parity_actions
                .contains(&super::ForecastParityAction::CleanUpGraceNow)
        );
    }

    #[test]
    fn opt24_offscreen_forecast_double_click_and_f2_inline_title_edit_commits() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let row = sample_row(
            "原预测标题",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T18:00"),
            None,
            TaskUrgency::DueSoon,
        );
        let task_id = row.task_id;
        let model = ForecastUiModel::from_rows(
            today,
            now,
            vec![row],
            ForecastFilterSelection::All,
            true,
            Some(task_id),
        );
        let mut harness = ParityForecastHarness::new(model);

        let mut ctx = headless_context();
        let mut target = Offscreen::new(980.0, 680.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // 1. Double-click title (two quick clicks 80ms apart) enters inline title editing
        let title_bounds = find_text_bounds(&ctx, "原预测标题").expect("title bounds");
        let pt = (
            ((title_bounds.x0 + title_bounds.x1) / 2.0) as f32,
            ((title_bounds.y0 + title_bounds.y1) / 2.0) as f32,
        );
        let t0 = std::time::Instant::now();
        for offset_ms in [0u64, 80u64] {
            let at = t0 + std::time::Duration::from_millis(offset_ms);
            ctx.input.time = Some(at);
            ctx.input.pointer = Some(pt);
            ctx.input.pressed = true;
            ctx.input.down = true;
            assert!(ctx.frame(&mut target, &mut harness).drawn);
            ctx.input.time = Some(at + std::time::Duration::from_millis(16));
            ctx.input.pressed = false;
            ctx.input.released = true;
            ctx.input.down = false;
            assert!(ctx.frame(&mut target, &mut harness).drawn);
            ctx.input.released = false;
        }
        ctx.input.pointer = None;
        assert!(harness.inline_edit.is_editing_title(task_id));

        // 2. Edit draft and submit via Enter -> emits InlineEditCommit::Title
        harness
            .inline_edit
            .title_session_mut()
            .expect("title session")
            .draft = "原地更新后的预测标题".to_string();
        ctx.input.time = Some(t0 + std::time::Duration::from_millis(140));
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        ctx.input.push_key(cpui::Key::Enter);
        ctx.input.time = Some(t0 + std::time::Duration::from_millis(180));
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        ctx.input.time = None;
        assert!(!harness.inline_edit.is_editing_title(task_id));
        assert!(
            harness
                .parity_actions
                .contains(&super::ForecastParityAction::InlineCommit(
                    crate::inline_edit::InlineEditCommit::Title {
                        task_id,
                        title: "原地更新后的预测标题".to_string(),
                    }
                ))
        );

        // 3. Pressing F2 re-enters inline title editing cleanly
        ctx.input.push_key(cpui::Key::F2);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(harness.inline_edit.is_editing_title(task_id));
    }

    #[test]
    fn opt24_offscreen_forecast_inline_note_and_chip_popovers_work_in_place() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let mut row = sample_row(
            "芯片与备注原地编辑",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T18:00"),
            None,
            TaskUrgency::DueSoon,
        );
        row.note = None;
        let task_id = row.task_id;
        let model = ForecastUiModel::from_rows(
            today,
            now,
            vec![row],
            ForecastFilterSelection::All,
            true,
            Some(task_id),
        );
        let mut harness = ParityForecastHarness::new(model);

        let mut ctx = headless_context();
        let mut target = Offscreen::new(1020.0, 720.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Verify all 5 inline metadata chips are rendered on the selected Forecast card
        assert!(find_node_bounds(&ctx, Role::Button, "行内编辑所属项目").is_some());
        assert!(find_node_bounds(&ctx, Role::Button, "行内编辑标签").is_some());
        assert!(find_node_bounds(&ctx, Role::Button, "行内编辑截止日期").is_some());
        assert!(find_node_bounds(&ctx, Role::Button, "行内编辑推迟日期").is_some());
        assert!(find_node_bounds(&ctx, Role::Button, "行内编辑计划日期").is_some());

        // Click Row 3 "添加备注" to open inline multiline textarea
        let add_note = find_text_bounds(&ctx, "添加备注").expect("add note row");
        click_bounds_parity(&mut ctx, &mut target, &mut harness, add_note, false, false);
        assert!(harness.inline_edit.is_editing_note(task_id));

        harness
            .inline_edit
            .note_session_mut()
            .expect("note session")
            .draft = "第一行备注\n第二行备注".to_string();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let done_btn =
            find_node_bounds(&ctx, Role::Button, "完成行内备注编辑").expect("note done button");
        click_bounds_parity(&mut ctx, &mut target, &mut harness, done_btn, false, false);
        assert!(!harness.inline_edit.is_editing_note(task_id));
        assert!(
            harness
                .parity_actions
                .contains(&super::ForecastParityAction::InlineCommit(
                    crate::inline_edit::InlineEditCommit::Note {
                        task_id,
                        note: "第一行备注\n第二行备注".to_string(),
                    }
                ))
        );

        // Open Planned Date chip popover and click "今天" quick offset -> emits InlinePlannedCommit
        harness.parity_actions.clear();
        harness.inline_edit.open_chip_popover(
            task_id,
            crate::inline_edit::InlineChipKind::PlannedDate,
            None,
        );
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let today_offset_btn = find_node_bounds(&ctx, Role::Button, "行内计划：今天")
            .expect("planned quick offset today button");
        click_bounds_parity(
            &mut ctx,
            &mut target,
            &mut harness,
            today_offset_btn,
            false,
            false,
        );
        assert!(harness.parity_actions.iter().any(|act| matches!(
            act,
            super::ForecastParityAction::InlinePlannedCommit(commit)
                if commit.task_id == task_id
                    && commit.planned_at.as_ref().map(|d| d.date()) == Some(today)
        )));
    }

    #[test]
    fn opt24_offscreen_forecast_note_expand_toggle_and_url_pill_click() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let mut row = sample_row(
            "带链接备注任务",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T18:00"),
            None,
            TaskUrgency::DueSoon,
        );
        row.note =
            Some("参考文档第一行\n详见 https://omnigroup.com/omnifocus 获取细节。".to_string());
        let task_id = row.task_id;

        let model = ForecastUiModel::from_rows(
            today,
            now,
            vec![row],
            ForecastFilterSelection::All,
            true,
            None,
        );
        let mut harness = ParityForecastHarness::new(model);

        let mut ctx = headless_context();
        let mut target = Offscreen::new(1020.0, 680.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // 1. Click note toggle icon on unselected row -> emits ToggleExpandedNote
        let toggle_btn =
            find_node_bounds(&ctx, Role::Button, "展开行内备注").expect("note expand button");
        click_bounds_parity(
            &mut ctx,
            &mut target,
            &mut harness,
            toggle_btn,
            false,
            false,
        );
        assert_eq!(
            harness.parity_actions,
            vec![super::ForecastParityAction::ToggleExpandedNote(task_id)]
        );

        // 2. Apply expansion -> full multiline note & clickable URL pill appear
        harness.parity_actions.clear();
        harness.expanded_notes.toggle(task_id);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "参考文档第一行"));

        let link_btn = find_node_bounds(&ctx, Role::Link, "打开链接：omnigroup.com/omnifocus")
            .expect("URL pill link");
        click_bounds_parity(&mut ctx, &mut target, &mut harness, link_btn, false, false);
        assert_eq!(
            harness.parity_actions,
            vec![super::ForecastParityAction::OpenNoteUrl(
                "https://omnigroup.com/omnifocus".to_string()
            )]
        );
    }

    #[test]
    fn opt24_offscreen_forecast_unselected_row_shows_duration_tags_project_and_defer() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let mut row = sample_row(
            "行字段展示任务",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T18:00"),
            Some("2026-12-03T09:00"),
            TaskUrgency::DueSoon,
        );
        row.project_title = Some("Q4 发布".to_string());
        row.tag_titles = vec![
            "深度工作".to_string(),
            "设计".to_string(),
            "评审".to_string(),
        ];
        row.estimated_minutes = Some(15);

        let model = ForecastUiModel::from_rows(
            today,
            now,
            vec![row],
            ForecastFilterSelection::All,
            true,
            None,
        );
        let mut harness = ParityForecastHarness::new(model);
        harness.row_field_visibility = crate::display_popover::RowFieldVisibility {
            show_project_in_cross_views: true,
            show_project_always: false,
            show_tags: true,
            show_estimated_minutes: true,
            show_defer_date: true,
        };

        let mut ctx = headless_context();
        let mut target = Offscreen::new(1120.0, 680.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert!(has_text(&ctx, "Q4 发布"));
        assert!(has_text(&ctx, "深度工作"));
        assert!(has_text(&ctx, "设计"));
        assert!(has_text(&ctx, "+1"));
        assert!(has_text(&ctx, "15m"));
        assert!(has_text(&ctx, "推迟 "));

        // Toggling visibility off hides tags and estimated duration immediately
        harness.row_field_visibility.show_tags = false;
        harness.row_field_visibility.show_estimated_minutes = false;
        harness.row_field_visibility.show_defer_date = false;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "Q4 发布"));
        assert!(!has_text(&ctx, "深度工作"));
        assert!(!has_text(&ctx, "15m"));
    }

    #[test]
    fn opt26_opt23_opt24_offscreen_150_dpi_and_30_frame_steady_state_no_repaint() {
        let today = sample_today();
        let now = today.and_hms_opt(11, 0, 0).unwrap();

        let mut selected_row = sample_row(
            "选中行内编辑任务",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T18:00"),
            None,
            TaskUrgency::DueSoon,
        );
        selected_row.project_title = Some("核心路线".to_string());
        selected_row.tag_titles = vec!["重点".to_string()];
        selected_row.estimated_minutes = Some(30);
        selected_row.note = Some("查看 https://omnigroup.com/omnifocus 进度".to_string());
        let selected_id = selected_row.task_id;

        let mut expanded_row = sample_row(
            "未选中展开备注与字段任务",
            ForecastEntryKind::PlannedOnDate,
            today + Duration::days(1),
            None,
            None,
            TaskUrgency::None,
        );
        expanded_row.effective_planned_at = Some(normalize_defer_at("2026-12-05T09:00").unwrap());
        expanded_row.has_planned = true;
        expanded_row.project_title = Some("文档".to_string());
        expanded_row.tag_titles = vec!["阅读".to_string()];
        expanded_row.estimated_minutes = Some(15);
        expanded_row.note = Some("第一行\nhttps://example.com/guide".to_string());
        let expanded_id = expanded_row.task_id;

        let mut grace_row = sample_row(
            "缓冲完成任务",
            ForecastEntryKind::DueOnDate,
            today,
            Some("2026-12-04T19:00"),
            None,
            TaskUrgency::DueSoon,
        );
        grace_row.lifecycle_status = TaskLifecycleStatus::Completed;
        let grace_id = grace_row.task_id;

        for (label, theme) in [("light", Theme::light()), ("dark", Theme::dark())] {
            let model = ForecastUiModel::from_rows(
                today,
                now,
                vec![
                    selected_row.clone(),
                    expanded_row.clone(),
                    grace_row.clone(),
                ],
                ForecastFilterSelection::All,
                true,
                Some(selected_id),
            );
            let mut harness = ParityForecastHarness::new(model);
            harness.show_mini_calendar = true;
            harness.selected_ids.insert(selected_id);
            harness.selected_ids.insert(expanded_id);
            harness.expanded_notes.expand(expanded_id);
            harness.cleanup_grace.record_closed(
                crate::cleanup_grace::GraceEntry::new(
                    grace_id,
                    TaskLifecycleStatus::Completed,
                    std::time::Instant::now(),
                ),
                fovea_core::TaskViewFilter::Remaining,
            );

            let mut ctx = Context::new(theme);
            ctx.set_locale(Locale::zh_cn());
            let mut target = Offscreen::new(1240.0, 760.0, 1.5).unwrap();

            // Settle layout & virtualization at 150% DPI
            assert!(ctx.frame(&mut target, &mut harness).drawn);
            assert!(ctx.frame(&mut target, &mut harness).drawn);
            assert!(ctx.frame(&mut target, &mut harness).drawn);

            assert!(has_text(&ctx, "2026年12月"));
            assert!(has_text(&ctx, "选中行内编辑任务"));
            assert!(has_text(&ctx, "未选中展开备注与字段任务"));
            assert!(has_text(&ctx, "缓冲完成任务"));
            assert!(has_text(&ctx, "15m"));

            // 30 consecutive idle frames must strictly satisfy repaint == false
            for frame_idx in 0..30 {
                let out = ctx.frame(&mut target, &mut harness);
                assert!(
                    !out.repaint,
                    "[{label}] 150% DPI steady-state frame #{frame_idx} must keep repaint == false"
                );
            }
        }
    }
}
