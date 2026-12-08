//! OmniFocus 4-inspired "检查" (Project Review) secondary outline and workbench (`F-52`).
//!
//! Renders strictly from an in-memory [`ReviewUiModel`] with zero SQLite I/O and emits typed
//! [`ReviewUiAction`] events. Follows the GTD periodic review loop: step through due projects in
//! review-date order, diagnose active projects lacking an executable next action, adjust review
//! cadence or project lifecycle status, add inline next actions, and click `✓ 标记已检查` to
//! advance smoothly to the next project in queue.

use std::collections::{HashMap, HashSet};
use std::ops::Range;

use chrono::{Datelike, Duration as ChronoDuration, Local, NaiveDate, NaiveDateTime, TimeZone};
use cpui::accesskit::Role;
use cpui::{
    Align, Color, CursorIcon, Date, Font, FontWeight, IconName, Key, KeyCode, Rect, Sizing, Style,
    Ui,
};
use fovea_core::{
    DefaultClockPolicy, DefaultTimes, EffectiveTaskAttributes, FloatingLocalDateTime,
    InheritanceSource, OrderMode, ProjectStatus, ProjectSummary, ProjectType, ScheduleKind,
    ScheduleQuickOffset, Tag, TagStatus, TagSummary, Task, TaskAvailability, TaskItemView,
    TaskLifecycleStatus, TaskUrgency, UtcTimestamp, apply_quick_offset,
    format_smart_datetime_preview, parse_smart_datetime,
};
use uuid::Uuid;

use crate::appear::{AppearEntity, AppearSpec, AppearTracker, appear_reveal};
use crate::cleanup_grace::{
    CleanUpGraceState, CleanUpUiAction, GraceEntry, grace_row_style_with_palette,
    render_cleanup_bar_pill_with_palette, render_grace_row_controls_with_palette,
    render_grace_title_with_palette,
};
use crate::context_menu::{ContextMenuState, Point, context_menu_trigger_point};
use crate::display_popover::RowFieldVisibility;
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
use crate::subtask_tree::{
    SubtaskTreeState, TreeKeyDirection, render_subtask_disclosure_chevron_with_title,
    render_subtask_progress_pill,
};
use crate::theme::{
    Palette, first_note_line, format_compact_schedule_for_kind, format_duration_short,
    project_status_icon, project_type_short_label, task_urgency,
};
use crate::widgets::{
    StatusCircleSpec, canvas_activated, completion_circle_button_with_spec,
    focusable_button_canvas, inherited_flag_chip, meta_inline_item, note_indicator_icon,
    paint_solid_flag,
};

/// Semantic Review purple-blue accent in Light theme (`#6172F3`).
pub const COLOR_REVIEW: Color = Color::hex(0x6172F3);
/// Deeper indigo companion accent for pressed states and high-contrast highlights (`#4E5BA6`).
pub const COLOR_REVIEW_DEEP: Color = Color::hex(0x4E5BA6);
/// Semantic Review periwinkle accent in Dark theme.
pub const COLOR_REVIEW_DARK: Color = Color::hex(0x8098F9);

const COLOR_WHITE: Color = Color::hex(0xFFFFFF);
const COLOR_TRANSPARENT: Color = Color::hex(0x000000).alpha(0.0);

/// Quick review cadence presets displayed in the review workbench segmented bar.
pub const REVIEW_INTERVAL_PRESETS: [(u32, &str); 4] = [
    (3, "每 3 天"),
    (7, "每 1 周"),
    (14, "每 2 周"),
    (30, "每 1 个月"),
];

/// Sentinel value for [`ReviewProjectItem::review_interval_days`] indicating that periodic review
/// is disabled (`review_interval_days = None` in `fovea-core`).
pub const REVIEW_CADENCE_DISABLED: u32 = 0;

/// Maximum custom review cadence in days (10 years) to guard against malformed input.
const MAX_REVIEW_INTERVAL_DAYS: u32 = 3650;

const DEFAULT_REVIEW_UNSELECTED_ROW_H: f32 = 42.0;
const DEFAULT_REVIEW_SELECTED_ROW_H: f32 = 96.0;
const REVIEW_VIRTUAL_OVERSCAN_ROWS: usize = 6;
const OUTLINE_VIRTUAL_THRESHOLD: usize = 64;
const OUTLINE_ROW_SLOT_H: f32 = 47.0;
const OUTLINE_VIRTUAL_OVERSCAN_ROWS: usize = 8;

/// Formats a UTC timestamp as a `YYYY-MM-DD` calendar date in the supplied timezone.
pub fn format_utc_timestamp_in_tz<Tz: TimeZone>(ts: &UtcTimestamp, tz: &Tz) -> String {
    ts.to_datetime()
        .with_timezone(tz)
        .date_naive()
        .format("%Y-%m-%d")
        .to_string()
}

/// Returns the Review view accent color adapted for Light or Dark mode.
pub const fn review_accent(dark: bool) -> Color {
    if dark {
        COLOR_REVIEW_DARK
    } else {
        COLOR_REVIEW
    }
}

/// Filter mode for the secondary Review outline sidebar.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ReviewOutlineMode {
    /// Only projects whose `next_review_date <= today` (`is_due == true`).
    #[default]
    DueOnly,
    /// All reviewable projects ordered by upcoming `next_review_date`.
    AllReviewable,
}

impl ReviewOutlineMode {
    /// Toggles between [`Self::DueOnly`] and [`Self::AllReviewable`].
    pub const fn toggled(self) -> Self {
        match self {
            Self::DueOnly => Self::AllReviewable,
            Self::AllReviewable => Self::DueOnly,
        }
    }
}

/// Review metadata and health counters for a single project in the Review queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewProjectItem {
    pub project_id: Uuid,
    pub title: String,
    pub note: Option<String>,
    /// Root-to-parent folder path breadcrumbs (empty when project is at root level).
    pub folder_path: Vec<String>,
    pub status: ProjectStatus,
    pub project_type: ProjectType,
    pub flagged: bool,
    pub last_reviewed_at: Option<UtcTimestamp>,
    /// Periodic review cadence in days (`0` / [`REVIEW_CADENCE_DISABLED`] means periodic review is
    /// disabled for this project).
    pub review_interval_days: u32,
    pub next_review_date: NaiveDate,
    /// `true` when `next_review_date` comes from an explicit `project.next_review_at` override
    /// rather than `last_reviewed_at + review_interval_days` (`OPT-29`).
    pub has_explicit_next_review: bool,
    pub is_due: bool,
    pub remaining_task_count: usize,
    pub available_next_count: usize,
}

impl ReviewProjectItem {
    /// Constructs a [`ReviewProjectItem`] from optional core review cadence fields, encoding a
    /// disabled cadence (`None` or `Some(0)`) with [`REVIEW_CADENCE_DISABLED`] and `is_due = false`.
    #[allow(clippy::too_many_arguments)]
    pub fn with_optional_cadence(
        project_id: Uuid,
        title: String,
        note: Option<String>,
        folder_path: Vec<String>,
        status: ProjectStatus,
        project_type: ProjectType,
        flagged: bool,
        last_reviewed_at: Option<UtcTimestamp>,
        review_interval_days: Option<u32>,
        next_review_date: Option<NaiveDate>,
        is_due: bool,
        remaining_task_count: usize,
        available_next_count: usize,
        today: NaiveDate,
    ) -> Self {
        let interval = review_interval_days
            .filter(|&days| days > 0)
            .unwrap_or(REVIEW_CADENCE_DISABLED);
        let has_cadence = interval > 0;
        Self {
            project_id,
            title,
            note,
            folder_path,
            status,
            project_type,
            flagged,
            last_reviewed_at,
            review_interval_days: interval,
            next_review_date: next_review_date.unwrap_or(today),
            has_explicit_next_review: false,
            is_due: has_cadence && is_due,
            remaining_task_count,
            available_next_count,
        }
    }

    /// Marks whether this project currently uses an explicit `next_review_at` override (`OPT-29`).
    pub const fn with_explicit_next_review(mut self, has_explicit: bool) -> Self {
        self.has_explicit_next_review = has_explicit;
        self
    }

    /// Returns `true` when this project has an active periodic review cadence (`>= 1` day).
    pub const fn has_review_cadence(&self) -> bool {
        self.review_interval_days > 0
    }

    /// Returns `true` when this project has a scheduled next review date (either periodic cadence
    /// or an explicit `next_review_at` override).
    pub const fn has_scheduled_review(&self) -> bool {
        self.has_review_cadence() || self.has_explicit_next_review
    }

    /// Returns `true` when this project both has periodic/explicit review enabled and is currently due.
    pub const fn is_effectively_due(&self) -> bool {
        self.has_scheduled_review() && self.is_due
    }

    /// Returns the next scheduled review date when periodic review (or explicit override) is enabled,
    /// or `None` when review scheduling is disabled.
    pub const fn effective_next_review_date(&self) -> Option<NaiveDate> {
        if self.has_scheduled_review() {
            Some(self.next_review_date)
        } else {
            None
        }
    }

    /// Signed days past `next_review_date` relative to `today` (`> 0` overdue, `0` due today,
    /// `< 0` scheduled in the future). Returns `0` when review scheduling is disabled.
    pub fn overdue_days(&self, today: NaiveDate) -> i64 {
        if !self.has_scheduled_review() {
            return 0;
        }
        (today - self.next_review_date).num_days()
    }

    /// Formats a concise Simplified Chinese review due hint (`未开启检查` / `已超期 3 天` /
    /// `今日待检查` / `5 天后`).
    pub fn due_status_label(&self, today: NaiveDate) -> String {
        if !self.has_scheduled_review() {
            return "未开启检查".to_string();
        }
        let delta = self.overdue_days(today);
        if delta > 0 {
            format!("已超期 {delta} 天")
        } else if delta == 0 {
            "今日待检查".to_string()
        } else if delta == -1 {
            "明天待检查".to_string()
        } else {
            format!("{} 天后", -delta)
        }
    }

    /// Returns `true` when an active project currently has zero executable next actions and should
    /// trigger the GTD health diagnostic warning banner.
    pub const fn needs_next_action_warning(&self) -> bool {
        matches!(self.status, ProjectStatus::Active) && self.available_next_count == 0
    }

    /// Formats `last_reviewed_at` as a short `YYYY-MM-DD` label in `tz` (or `从未检查`).
    pub fn last_reviewed_label_in_tz<Tz: TimeZone>(&self, tz: &Tz) -> String {
        match &self.last_reviewed_at {
            Some(ts) => format_utc_timestamp_in_tz(ts, tz),
            None => "从未检查".to_string(),
        }
    }

    /// Formats `last_reviewed_at` as a short `YYYY-MM-DD` label in the local timezone (or `从未检查`).
    pub fn last_reviewed_label(&self) -> String {
        self.last_reviewed_label_in_tz(&Local)
    }
}

/// Lightweight task row displayed inside the currently reviewed project on the workbench stage.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewTaskRow {
    pub task_id: Uuid,
    pub title: String,
    pub note: Option<String>,
    pub tag_titles: Vec<String>,
    pub effective_due_at: Option<FloatingLocalDateTime>,
    pub effective_planned_at: Option<FloatingLocalDateTime>,
    pub effective_defer_at: Option<FloatingLocalDateTime>,
    pub estimated_minutes: Option<u32>,
    pub lifecycle_status: TaskLifecycleStatus,
    pub flagged: bool,
    pub inherited_flagged: bool,
    pub flag_inheritance_source: Option<InheritanceSource>,
    pub urgency: TaskUrgency,
    pub is_available: bool,
    pub is_next_action: bool,
    pub is_repeating: bool,
    pub is_action_group: bool,
    /// Optional direct parent action-group task ID for outline hierarchy (`OPT-25`).
    pub parent_task_id: Option<Uuid>,
    /// Zero-based outline nesting depth (`0` for top-level tasks, `OPT-25`).
    pub depth: u32,
    /// Total subtask count owned by this action group (`OPT-25`).
    pub subtask_count: u32,
    /// Completed subtask count rendered inside the `m/n` progress pill (`OPT-25`).
    pub completed_subtask_count: u32,
}

impl ReviewTaskRow {
    /// Constructs a [`ReviewTaskRow`] from a hydrated `fovea-core` [`TaskItemView`].
    pub fn from_task_item(
        item: &TaskItemView,
        is_available: bool,
        is_next_action: bool,
        now_local: NaiveDateTime,
        due_soon_days: u32,
    ) -> Self {
        let urgency = task_urgency(item, now_local, due_soon_days);
        Self {
            task_id: item.task.id,
            title: item.task.title.clone(),
            note: item.task.note.clone(),
            tag_titles: item.tags.iter().map(|t| t.title.clone()).collect(),
            effective_due_at: item.effective.effective_due_at.clone(),
            effective_planned_at: item.effective.effective_planned_at.clone(),
            effective_defer_at: item.effective.effective_defer_at.clone(),
            estimated_minutes: item.task.estimated_minutes,
            lifecycle_status: item.task.lifecycle_status(),
            flagged: item.task.flagged,
            inherited_flagged: item.effective.inherited_flagged,
            flag_inheritance_source: item.effective.flag_inheritance_source,
            urgency,
            is_available,
            is_next_action,
            is_repeating: item.task.repeat_rule.is_some(),
            is_action_group: item.subtask_count > 0,
            parent_task_id: item.task.parent_task_id,
            depth: item.depth,
            subtask_count: item.subtask_count,
            completed_subtask_count: item.completed_subtask_count,
        }
    }

    /// Compatible builder for a flat top-level [`ReviewTaskRow`] (depth `0`, no subtasks).
    pub fn new_flat(
        task_id: Uuid,
        title: impl Into<String>,
        is_available: bool,
        is_next_action: bool,
    ) -> Self {
        Self {
            task_id,
            title: title.into(),
            note: None,
            tag_titles: Vec::new(),
            effective_due_at: None,
            effective_planned_at: None,
            effective_defer_at: None,
            estimated_minutes: None,
            lifecycle_status: TaskLifecycleStatus::Active,
            flagged: false,
            inherited_flagged: false,
            flag_inheritance_source: None,
            urgency: TaskUrgency::None,
            is_available,
            is_next_action,
            is_repeating: false,
            is_action_group: false,
            parent_task_id: None,
            depth: 0,
            subtask_count: 0,
            completed_subtask_count: 0,
        }
    }

    /// Attaches parent/depth/subtask progress metadata for hierarchical action-group display (`OPT-25`).
    pub const fn with_hierarchy(
        mut self,
        parent_task_id: Option<Uuid>,
        depth: u32,
        subtask_count: u32,
        completed_subtask_count: u32,
    ) -> Self {
        self.parent_task_id = parent_task_id;
        self.depth = depth;
        self.subtask_count = subtask_count;
        self.completed_subtask_count = completed_subtask_count;
        self.is_action_group = subtask_count > 0;
        self
    }

    /// Returns whether this row is effectively flagged (directly or inherited).
    pub const fn effective_flagged(&self) -> bool {
        self.flagged || self.inherited_flagged
    }

    /// Builds the unified [`StatusCircleSpec`] for this Review task row (`OPT-09`).
    pub(crate) const fn status_circle_spec(&self) -> StatusCircleSpec {
        StatusCircleSpec::new(
            self.lifecycle_status,
            self.urgency,
            self.effective_flagged(),
            self.is_repeating,
            self.is_action_group || self.subtask_count > 0,
        )
    }

    /// Builds a fallback [`TaskItemView`] when the host did not supply a hydrated `task_items`
    /// slice, enabling Fluid Outline inline editing (`OPT-24`) in standalone tests.
    fn fallback_task_item_view(
        &self,
        project_id: Uuid,
        project_title: &str,
        all_tags: &[TagSummary],
        due_soon_days: u32,
    ) -> TaskItemView {
        let now_utc = UtcTimestamp::now();
        let completed_at =
            (self.lifecycle_status == TaskLifecycleStatus::Completed).then(|| now_utc.clone());
        let dropped_at =
            (self.lifecycle_status == TaskLifecycleStatus::Dropped).then(|| now_utc.clone());
        let resolved_tags: Vec<Tag> = self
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
                        parent_tag_id: None,
                        status: TagStatus::Active,
                        sort_key: String::new(),
                        children_mutually_exclusive: false,
                        created_at: now_utc.clone(),
                        modified_at: now_utc.clone(),
                        deleted_at: None,
                    })
            })
            .collect();

        TaskItemView {
            task: Task {
                id: self.task_id,
                title: self.title.clone(),
                note: self.note.clone(),
                project_id: Some(project_id),
                parent_task_id: self.parent_task_id,
                order_mode: OrderMode::Parallel,
                sort_key: String::new(),
                flagged: self.flagged,
                defer_at: self.effective_defer_at.clone(),
                planned_at: self.effective_planned_at.clone(),
                due_at: self.effective_due_at.clone(),
                estimated_minutes: self.estimated_minutes,
                repeat_rule: None,
                notification_offsets_json: None,
                completed_at,
                dropped_at,
                created_at: now_utc.clone(),
                modified_at: now_utc,
                deleted_at: None,
            },
            project_title: Some(project_title.to_string()),
            project_type: None,
            project_status: None,
            has_closed_ancestor: false,
            tags: resolved_tags,
            effective: EffectiveTaskAttributes {
                effective_defer_at: self.effective_defer_at.clone(),
                effective_planned_at: self.effective_planned_at.clone(),
                effective_due_at: self.effective_due_at.clone(),
                effective_flagged: self.effective_flagged(),
                inherited_flagged: self.inherited_flagged,
                flag_inheritance_source: self.flag_inheritance_source,
                ..EffectiveTaskAttributes::default()
            },
            due_soon_days,
            availability: if self.lifecycle_status == TaskLifecycleStatus::Completed {
                TaskAvailability::Completed
            } else if self.lifecycle_status == TaskLifecycleStatus::Dropped {
                TaskAvailability::Dropped
            } else if self.is_available {
                TaskAvailability::Available
            } else {
                TaskAvailability::Blocked
            },
            block_reason: None,
            is_next_action: self.is_next_action,
            subtask_count: self.subtask_count,
            completed_subtask_count: self.completed_subtask_count,
            depth: self.depth,
        }
    }
}

/// Complete read-only view model driving [`render_review_outline`] and [`render_review_stage`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ReviewUiModel {
    pub today: NaiveDate,
    pub now_local: NaiveDateTime,
    pub outline_mode: ReviewOutlineMode,
    pub projects: Vec<ReviewProjectItem>,
    pub selected_project_id: Option<Uuid>,
    pub selected_project_tasks: Vec<ReviewTaskRow>,
    pub selected_task_id: Option<Uuid>,
}

impl ReviewUiModel {
    /// Returns all due projects sorted deterministically by `next_review_date` ascending, then
    /// title, then `project_id`. Projects with disabled cadence (`review_interval_days == 0`) are
    /// excluded.
    pub fn due_projects(&self) -> Vec<&ReviewProjectItem> {
        let mut list: Vec<&ReviewProjectItem> = self
            .projects
            .iter()
            .filter(|p| p.is_effectively_due())
            .collect();
        sort_review_projects(&mut list);
        list
    }

    /// Returns all projects visible in the outline sidebar under the active [`ReviewOutlineMode`],
    /// sorted by `next_review_date` ascending (due items first, disabled-cadence items last).
    pub fn visible_outline_projects(&self) -> Vec<&ReviewProjectItem> {
        let mut list: Vec<&ReviewProjectItem> = match self.outline_mode {
            ReviewOutlineMode::DueOnly => self
                .projects
                .iter()
                .filter(|p| p.is_effectively_due())
                .collect(),
            ReviewOutlineMode::AllReviewable => self.projects.iter().collect(),
        };
        sort_review_projects(&mut list);
        list
    }

    /// Returns the currently selected [`ReviewProjectItem`], if present in `projects`.
    pub fn selected_project(&self) -> Option<&ReviewProjectItem> {
        let id = self.selected_project_id?;
        self.projects.iter().find(|p| p.project_id == id)
    }

    /// Computes the next due project ID to auto-select immediately after marking `reviewed_id` as
    /// reviewed in the queue.
    pub fn next_due_project_after(&self, reviewed_id: Uuid) -> Option<Uuid> {
        let due = self.due_projects();
        if due.is_empty() {
            return None;
        }
        if let Some(pos) = due.iter().position(|p| p.project_id == reviewed_id) {
            due.get(pos + 1)
                .or_else(|| pos.checked_sub(1).and_then(|prev| due.get(prev)))
                .map(|p| p.project_id)
        } else {
            due.first().map(|p| p.project_id)
        }
    }
}

fn sort_review_projects(list: &mut [&ReviewProjectItem]) {
    list.sort_by(|a, b| {
        b.is_effectively_due()
            .cmp(&a.is_effectively_due())
            .then_with(|| b.has_review_cadence().cmp(&a.has_review_cadence()))
            .then_with(|| a.next_review_date.cmp(&b.next_review_date))
            .then_with(|| a.title.cmp(&b.title))
            .then_with(|| a.project_id.cmp(&b.project_id))
    });
}

/// Deferred user actions emitted by [`render_review_outline`] and [`render_review_stage`].
#[derive(Debug, Clone, PartialEq)]
pub enum ReviewUiAction {
    /// Select a project in the review outline sidebar.
    SelectProject(Uuid),
    /// Switch between `待检查` (`DueOnly`) and `全部计划` (`AllReviewable`).
    ToggleOutlineMode,
    /// Update a project's periodic review interval in days.
    SetReviewInterval { project_id: Uuid, days: u32 },
    /// Mark `project_id` as reviewed now (enclosing shell updates `last_reviewed_at` and advances
    /// selection via [`ReviewUiModel::next_due_project_after`]).
    MarkReviewed(Uuid),
    /// Change a project's lifecycle status (`Active`, `OnHold`, `Completed`, `Dropped`).
    SetProjectStatus {
        project_id: Uuid,
        status: ProjectStatus,
    },
    /// Inline-create a new next action directly inside `project_id`.
    CreateNextActionInProject { project_id: Uuid, title: String },
    /// Select a task row inside the reviewed project.
    SelectTask(Uuid),
    /// Toggle completion status of a task inside the reviewed project.
    ToggleTaskComplete(Uuid),
    /// Toggle flag status of a task inside the reviewed project.
    ToggleTaskFlag(Uuid),
    /// Open the desktop right-click context menu for a task row in the Review workbench (`OPT-03`).
    ContextMenuTask { task_id: Uuid, anchor: Point },
}

/// Quick offset presets inside the Review summary card's "修改下次检查日期" popover (`OPT-29`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NextReviewQuickOffset {
    /// Tomorrow (`today + 1d` at `00:00`).
    Tomorrow,
    /// Three days from today (`today + 3d` at `00:00`).
    PlusThreeDays,
    /// One week from today (`today + 7d` at `00:00`).
    PlusOneWeek,
    /// One calendar month from today (month-end clamped, `00:00`).
    PlusOneMonth,
    /// Clear explicit override (`next_review_at = None`) to resume periodic calculation.
    ResetToCadence,
}

impl NextReviewQuickOffset {
    /// Display order inside the popover quick-offset bar (`OPT-29`).
    pub const ALL: [Self; 5] = [
        Self::Tomorrow,
        Self::PlusThreeDays,
        Self::PlusOneWeek,
        Self::PlusOneMonth,
        Self::ResetToCadence,
    ];

    /// Concise Simplified Chinese button label.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Tomorrow => "明天",
            Self::PlusThreeDays => "+3 天",
            Self::PlusOneWeek => "+1 周",
            Self::PlusOneMonth => "+1 个月",
            Self::ResetToCadence => "恢复按周期计算",
        }
    }

    /// Accessibility button label.
    pub const fn aria_label(self) -> &'static str {
        match self {
            Self::Tomorrow => "下次检查日期设为明天",
            Self::PlusThreeDays => "下次检查日期设为 3 天后",
            Self::PlusOneWeek => "下次检查日期设为 1 周后",
            Self::PlusOneMonth => "下次检查日期设为 1 个月后",
            Self::ResetToCadence => "恢复按周期计算下次检查日期",
        }
    }
}

/// Computes the target local `Option<NaiveDateTime>` for a [`NextReviewQuickOffset`] preset relative
/// to `today` (`OPT-29`).
pub fn compute_next_review_quick_date(
    today: NaiveDate,
    offset: NextReviewQuickOffset,
) -> Option<NaiveDateTime> {
    let target_date = match offset {
        NextReviewQuickOffset::Tomorrow => today.checked_add_signed(ChronoDuration::days(1))?,
        NextReviewQuickOffset::PlusThreeDays => {
            today.checked_add_signed(ChronoDuration::days(3))?
        }
        NextReviewQuickOffset::PlusOneWeek => today.checked_add_signed(ChronoDuration::days(7))?,
        NextReviewQuickOffset::PlusOneMonth => apply_quick_offset(
            None,
            today,
            ScheduleQuickOffset::PlusMonths(1),
            ScheduleKind::Defer,
        )
        .ok()?
        .date(),
        NextReviewQuickOffset::ResetToCadence => return None,
    };
    target_date.and_hms_opt(0, 0, 0)
}

/// Parses a smart/natural-language or ISO date string for the Review workbench's Next Review Date
/// picker (`OPT-29`). Supports inputs such as `"2026-12-20"`, `"下周五"`, `"+2w"`, `"明天"`,
/// `"+3d"`, `"12/25"`. Empty input resolves to `Ok(None)` (restore periodic calculation).
pub fn parse_next_review_date_input(
    raw: &str,
    now_local: NaiveDateTime,
) -> Result<Option<NaiveDateTime>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    parse_smart_datetime(trimmed, now_local, DefaultClockPolicy::DeferStartOfDay)
        .map(|dt| Some(dt.to_naive()))
        .map_err(|_| {
            "无法识别日期，支持 YYYY-MM-DD 或简写（如 下周五、+2w、明天、+3d、12/25）。".to_string()
        })
}

/// O(N) pre-order visible row filter for the Review project task checklist under `subtask_tree`
/// (`OPT-25`). Descendants of collapsed parents present in `tasks` are pruned; orphan subtasks
/// whose collapsed parent is absent remain safely visible.
pub fn filter_visible_review_task_indices(
    tasks: &[ReviewTaskRow],
    subtask_tree: &SubtaskTreeState,
) -> Vec<usize> {
    if tasks.is_empty() {
        return Vec::new();
    }
    if subtask_tree.collapsed_count() == 0 {
        return (0..tasks.len()).collect();
    }

    let mut out = Vec::with_capacity(tasks.len());
    let mut hidden_ancestor_of: Option<HashMap<Uuid, Uuid>> = None;

    for (idx, row) in tasks.iter().enumerate() {
        let hidden_by = row.parent_task_id.and_then(|pid| {
            hidden_ancestor_of
                .as_ref()
                .and_then(|map| map.get(&pid).copied())
        });
        if let Some(ancestor_id) = hidden_by {
            if let Some(map) = hidden_ancestor_of.as_mut() {
                map.insert(row.task_id, ancestor_id);
            }
            continue;
        }

        out.push(idx);
        if subtask_tree.is_collapsed(row.task_id) {
            hidden_ancestor_of
                .get_or_insert_with(HashMap::new)
                .insert(row.task_id, row.task_id);
        }
    }

    out
}

/// Extended cross-view & OPT-29 user actions emitted by [`render_review_stage_enhanced`].
#[derive(Debug, Clone, PartialEq)]
pub enum ReviewEnhancedAction {
    /// Task row clicked with pointer selection modifiers (`Ctrl/Cmd+Click`, `Shift+Click`, plain, `OPT-23`).
    SelectTaskWithModifiers {
        task_id: Uuid,
        modifiers: ClickModifiers,
    },
    /// User clicked the row-end `[撤回]` micro-capsule on a post-completion grace row (`OPT-23`).
    RevertGraceTask(Uuid),
    /// User clicked the header Clean Up capsule (`清理 (N) · Ctrl+K`, `OPT-23`).
    CleanUpGraceNow,
    /// Fluid Outline in-place title, note, project, tag, due, or defer commit (`OPT-24`).
    InlineCommit(InlineEditCommit),
    /// Fluid Outline in-place planned-date commit (`OPT-24` / `OPT-17`).
    InlinePlannedCommit(InlinePlannedCommit),
    /// Toggle inline expanded multiline note reading card for `task_id` (`OPT-24`).
    ToggleExpandedNote(Uuid),
    /// Open a validated `http://` / `https://` hyperlink capsule extracted from a task note (`OPT-24`).
    OpenNoteUrl(String),
    /// Toggle action-group collapse/expand state (`▸/▾` button, `m/n` pill, or `Left`/`Right`, `OPT-25`).
    ToggleSubtaskCollapse(Uuid),
    /// Move focus via `Left`/`Right` outline keyboard navigation to parent or first child (`OPT-25`).
    SelectTaskFromTreeKey(Uuid),
    /// Directly set (`Some(dt)`) or clear (`None` = restore periodic calculation) a project's explicit
    /// `next_review_at` override from the Review summary card (`OPT-29`).
    SetNextReviewDate {
        project_id: Uuid,
        next_review_at: Option<NaiveDateTime>,
    },
}

/// Combined frame output returned by [`render_review_stage_enhanced`].
#[derive(Debug, Clone, Default, PartialEq)]
pub struct ReviewStageOutput {
    /// Legacy/base review stage actions (100% compatible with [`render_review_stage`]).
    pub actions: Vec<ReviewUiAction>,
    /// Enhanced cross-view & OPT-29 actions (`OPT-23/24/25/29`).
    pub enhanced_actions: Vec<ReviewEnhancedAction>,
}

/// Optional borrowed workspace UI state passed into [`render_review_stage_enhanced`] to light up
/// multi-select highlights, Clean Up grace rows, Fluid Outline inline editing, note expansion &
/// URL pills, row field visibility, and action-group hierarchy (`OPT-23/24/25/29`).
pub struct ReviewStageEnhancedCtx<'a> {
    /// Multi-selected task IDs for main-stage-consistent blue highlight & fine border (`OPT-23`).
    pub selected_task_ids: Option<&'a HashSet<Uuid>>,
    /// Post-completion Clean Up grace buffer for dimmed strikethrough rows + `[撤回]` pill (`OPT-23`).
    pub cleanup_grace: Option<&'a CleanUpGraceState>,
    /// Shared Fluid Outline inline editing state machine (`OPT-24`).
    pub inline_edit: Option<&'a mut InlineOutlineState>,
    /// Workspace projects slice for inline Project chip picker (`OPT-24`).
    pub projects: &'a [ProjectSummary],
    /// Workspace tags slice for inline Tags chip picker (`OPT-24`).
    pub tags: &'a [TagSummary],
    /// Hydrated workspace [`TaskItemView`] slice for accurate own-vs-inherited inline editing (`OPT-24`).
    pub task_items: &'a [TaskItemView],
    /// Due-soon highlight threshold in days (default `2`).
    pub due_soon_days: u32,
    /// Shared expanded multiline note reading state (`OPT-24`).
    pub expanded_notes: Option<&'a ExpandedNotesState>,
    /// Optional unselected row field visibility overrides (`OPT-24` / `OPT-11`).
    pub row_field_visibility: Option<RowFieldVisibility>,
    /// Shared action-group collapse/expand tree state (`OPT-25`).
    pub subtask_tree: Option<&'a SubtaskTreeState>,
    /// User-configured default wall-clock times folded in compact schedule chips.
    pub default_times: DefaultTimes,
}

impl Default for ReviewStageEnhancedCtx<'_> {
    fn default() -> Self {
        Self {
            selected_task_ids: None,
            cleanup_grace: None,
            inline_edit: None,
            projects: &[],
            tags: &[],
            task_items: &[],
            due_soon_days: 2,
            expanded_notes: None,
            row_field_visibility: None,
            subtask_tree: None,
            default_times: DefaultTimes::FACTORY,
        }
    }
}

impl<'a> ReviewStageEnhancedCtx<'a> {
    /// Creates an empty enhanced context with `due_soon_days = 2`.
    pub fn new() -> Self {
        Self::default()
    }

    /// Attaches the active multi-selection set (`OPT-23`).
    pub fn with_selected_task_ids(mut self, ids: &'a HashSet<Uuid>) -> Self {
        self.selected_task_ids = Some(ids);
        self
    }

    /// Attaches the post-completion Clean Up grace state (`OPT-23`).
    pub fn with_cleanup_grace(mut self, grace: &'a CleanUpGraceState) -> Self {
        self.cleanup_grace = Some(grace);
        self
    }

    /// Attaches Fluid Outline inline editing state and reference slices (`OPT-24`).
    pub fn with_inline_edit(
        mut self,
        inline_edit: &'a mut InlineOutlineState,
        projects: &'a [ProjectSummary],
        tags: &'a [TagSummary],
        task_items: &'a [TaskItemView],
        due_soon_days: u32,
    ) -> Self {
        self.inline_edit = Some(inline_edit);
        self.projects = projects;
        self.tags = tags;
        self.task_items = task_items;
        self.due_soon_days = due_soon_days;
        self
    }

    /// Attaches the inline expanded notes state (`OPT-24`).
    pub fn with_expanded_notes(mut self, expanded_notes: &'a ExpandedNotesState) -> Self {
        self.expanded_notes = Some(expanded_notes);
        self
    }

    /// Attaches custom unselected row field visibility settings (`OPT-24`).
    pub const fn with_row_field_visibility(mut self, visibility: RowFieldVisibility) -> Self {
        self.row_field_visibility = Some(visibility);
        self
    }

    /// Attaches the shared action-group collapse/expand tree state (`OPT-25`).
    pub fn with_subtask_tree(mut self, subtask_tree: &'a SubtaskTreeState) -> Self {
        self.subtask_tree = Some(subtask_tree);
        self
    }

    /// Sets the active user [`DefaultTimes`] folded in compact schedule chips.
    pub const fn with_default_times(mut self, default_times: DefaultTimes) -> Self {
        self.default_times = default_times;
        self
    }
}

/// Transient UI-only draft and viewport virtualization state for [`render_review_stage`].
#[derive(Debug, Clone)]
pub struct ReviewUiState {
    /// Inline `+ 为此项目添加下一步动作…` input buffer.
    pub new_action_draft: String,
    /// Custom review interval days input buffer.
    pub custom_interval_draft: String,
    /// Tracks which project `custom_interval_draft` was synced from so switching projects resets it.
    custom_interval_project_id: Option<Uuid>,
    /// Last observed `review_interval_days` for the selected project so external cadence toggles
    /// (e.g. disabling cadence in the Inspector) immediately refresh `custom_interval_draft`.
    synced_interval_days: Option<u32>,
    /// Inline validation feedback when a custom interval entry is invalid.
    pub custom_interval_error: Option<String>,
    /// Whether the Next Review Date picker popover is currently open (`OPT-29`).
    next_review_popover_open: bool,
    /// Editable smart date input buffer inside the Next Review Date popover (`OPT-29`).
    pub next_review_date_draft: String,
    /// Inline validation error inside the Next Review Date popover (`OPT-29`).
    pub next_review_date_error: Option<String>,
    /// Requests initial keyboard focus for the Next Review Date input when the popover opens.
    next_review_focus_requested: bool,
    /// Local fallback subtask collapse state used when the caller does not pass an external
    /// [`SubtaskTreeState`] (`OPT-25`).
    local_subtask_tree: SubtaskTreeState,
    /// Whether any Review workbench `TextInput` or inline editor held focus on the most recent pass (`OPT-01`).
    pub has_focused_input: bool,
    viewport_rect: Rect,
    tasks_anchor_rect: Rect,
    last_scroll_y: f32,
    scroll_epoch: u64,
    unselected_row_h: f32,
    selected_row_h: f32,
    last_rendered_range: Range<usize>,
    last_total_tasks: usize,
}

impl Default for ReviewUiState {
    fn default() -> Self {
        Self {
            new_action_draft: String::new(),
            custom_interval_draft: String::new(),
            custom_interval_project_id: None,
            synced_interval_days: None,
            custom_interval_error: None,
            next_review_popover_open: false,
            next_review_date_draft: String::new(),
            next_review_date_error: None,
            next_review_focus_requested: false,
            local_subtask_tree: SubtaskTreeState::new(),
            has_focused_input: false,
            viewport_rect: Rect::default(),
            tasks_anchor_rect: Rect::default(),
            last_scroll_y: 0.0,
            scroll_epoch: 0,
            unselected_row_h: DEFAULT_REVIEW_UNSELECTED_ROW_H,
            selected_row_h: DEFAULT_REVIEW_SELECTED_ROW_H,
            last_rendered_range: 0..0,
            last_total_tasks: 0,
        }
    }
}

impl ReviewUiState {
    /// Resets cached scroll geometry and advances the scroll container key so the review stage
    /// starts cleanly from the top (e.g. when switching projects).
    pub fn reset_scroll(&mut self) {
        self.tasks_anchor_rect = Rect::default();
        self.last_scroll_y = 0.0;
        self.scroll_epoch = self.scroll_epoch.wrapping_add(1);
    }

    /// Returns whether the Next Review Date popover is currently open (`OPT-29`).
    pub const fn is_next_review_popover_open(&self) -> bool {
        self.next_review_popover_open
    }

    /// Number of project task rows materialized during the most recent render pass.
    pub const fn last_rendered_tasks(&self) -> usize {
        self.last_rendered_range
            .end
            .saturating_sub(self.last_rendered_range.start)
    }

    /// Index range of project task rows materialized during the most recent render pass.
    pub fn last_rendered_range(&self) -> Range<usize> {
        self.last_rendered_range.clone()
    }

    /// Total number of visible task rows in the selected project during the most recent render pass.
    pub const fn last_total_tasks(&self) -> usize {
        self.last_total_tasks
    }

    /// Most recently measured scroll viewport rectangle of the review stage body.
    pub const fn viewport_rect(&self) -> Rect {
        self.viewport_rect
    }

    /// Most recently measured vertical scroll offset of the review stage body in logical pixels.
    pub const fn last_scroll_y(&self) -> f32 {
        self.last_scroll_y
    }

    fn sync_project(&mut self, project: &ReviewProjectItem) {
        let project_changed = self.custom_interval_project_id != Some(project.project_id);
        let interval_changed = self.synced_interval_days != Some(project.review_interval_days);
        if project_changed {
            self.custom_interval_project_id = Some(project.project_id);
            self.new_action_draft.clear();
            self.next_review_popover_open = false;
            self.next_review_date_draft.clear();
            self.next_review_date_error = None;
            self.next_review_focus_requested = false;
            self.reset_scroll();
        }
        if project_changed || interval_changed {
            self.synced_interval_days = Some(project.review_interval_days);
            self.custom_interval_draft = if project.has_review_cadence() {
                project.review_interval_days.to_string()
            } else {
                String::new()
            };
            self.custom_interval_error = None;
        }
    }
}

/// Renders the secondary "检查" (Review) outline sidebar with `待检查 (N)` | `全部计划` mode
/// switcher, sorted project queue, due-date badges, and zero-due celebration state.
pub fn render_review_outline(
    ui: &mut Ui<'_>,
    model: &ReviewUiModel,
    width: f32,
) -> Vec<ReviewUiAction> {
    let theme = ui.theme();
    let palette = Palette::from_theme(&theme);
    let accent = review_accent(palette.is_dark);
    let mut actions = Vec::new();

    let due_count = model.due_projects().len();
    let visible = model.visible_outline_projects();

    ui.column()
        .w(width)
        .h_fill()
        .bg(palette.outline_bg)
        .overflow_hidden()
        .children(|ui| {
            // Outline header: purple-blue coffee cup + title + mode toggle capsule
            let (_, header_resp) = ui
                .column()
                .w_fill()
                .px(10)
                .py(10)
                .gap(8)
                .bg(palette.outline_header_bg)
                .children_with_response(|ui| {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        ui.icon(IconName::Coffee).size(15).text_color(accent);
                        ui.text("定期检查")
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_secondary)
                            .w_fill()
                            .truncate();
                        if due_count > 0 {
                            ui.row()
                                .px(6)
                                .py(1)
                                .bg(accent.alpha(if palette.is_dark { 0.24 } else { 0.14 }))
                                .rounded(999)
                                .children(|ui| {
                                    ui.text(format!("{due_count} 待查"))
                                        .text_size(10)
                                        .font_semibold()
                                        .text_color(accent);
                                });
                        }
                    });

                    // Mode toggle capsule: 待检查 (N) | 全部计划
                    if render_outline_mode_capsule(
                        ui,
                        &palette,
                        accent,
                        model.outline_mode,
                        due_count,
                    ) {
                        actions.push(ReviewUiAction::ToggleOutlineMode);
                    }
                });

            ui.container(Style::default().w_fill().h(1).bg(palette.outline_divider));

            // Scrollable review project queue (windowed automatically for large project lists)
            let (_, window_h) = ui.window_size();
            let header_rect = header_resp.rect();
            let viewport_top = if header_rect.h > 0.0 {
                header_rect.y + header_rect.h + 1.0
            } else {
                0.0
            };
            let viewport_h = (window_h - viewport_top).max(200.0);

            ui.scroll().fill().children(|ui| {
                if visible.is_empty() {
                    render_outline_empty_state(ui, &palette, accent, model, &mut actions);
                    return;
                }

                if visible.len() > OUTLINE_VIRTUAL_THRESHOLD {
                    let (_, anchor_resp) = ui.column().w_fill().h(0).children_with_response(|_| {});
                    let anchor_rect = anchor_resp.rect();
                    let pointer_in_outline = ui.pointer().is_some_and(|(px, py)| {
                        header_rect.h > 0.0
                            && px >= header_rect.x
                            && px <= header_rect.x + width
                            && py >= viewport_top
                    });
                    let wheel_dy = if pointer_in_outline {
                        ui.input().scroll
                    } else {
                        0.0
                    };
                    let raw_scroll_y = if header_rect.h > 0.0 && anchor_rect.w > 0.0 {
                        (viewport_top - anchor_rect.y + wheel_dy).max(0.0)
                    } else {
                        wheel_dy.max(0.0)
                    };
                    let slice = compute_review_virtual_slice(
                        visible.len(),
                        None,
                        raw_scroll_y,
                        viewport_h,
                        OUTLINE_ROW_SLOT_H,
                        OUTLINE_ROW_SLOT_H,
                        OUTLINE_VIRTUAL_OVERSCAN_ROWS,
                    );
                    ui.column().w_fill().px(6).py(6).children(|ui| {
                        if slice.top_spacer_h > 0.0 {
                            ui.container(Style::default().w_fill().h(slice.top_spacer_h));
                        }
                        for project in &visible[slice.start_idx..slice.end_idx] {
                            let selected = model.selected_project_id == Some(project.project_id);
                            ui.key(("review_outline_proj", project.project_id), |ui| {
                                ui.column().w_fill().pb(3).children(|ui| {
                                    if render_outline_project_row(
                                        ui,
                                        &palette,
                                        accent,
                                        project,
                                        model.today,
                                        selected,
                                    ) {
                                        actions.push(ReviewUiAction::SelectProject(
                                            project.project_id,
                                        ));
                                    }
                                });
                            });
                        }
                        if slice.bottom_spacer_h > 0.0 {
                            ui.container(Style::default().w_fill().h(slice.bottom_spacer_h));
                        }
                    });
                } else {
                    ui.column().w_fill().px(6).py(6).gap(3).children(|ui| {
                        for project in &visible {
                            let selected = model.selected_project_id == Some(project.project_id);
                            ui.key(("review_outline_proj", project.project_id), |ui| {
                                if render_outline_project_row(
                                    ui,
                                    &palette,
                                    accent,
                                    project,
                                    model.today,
                                    selected,
                                ) {
                                    actions.push(ReviewUiAction::SelectProject(project.project_id));
                                }
                            });
                        }
                    });
                }
            });
        });

    actions
}

fn render_outline_mode_capsule(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    mode: ReviewOutlineMode,
    due_count: usize,
) -> bool {
    let due_label = format!("待检查 ({due_count})");
    let mut toggled = false;

    ui.row()
        .w_fill()
        .h(28)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .items_center()
        .children(|ui| {
            let due_active = mode == ReviewOutlineMode::DueOnly;
            if segmented_pill_canvas(
                ui,
                palette,
                accent,
                &due_label,
                "检查队列模式：待检查",
                due_active,
            ) && !due_active
            {
                toggled = true;
            }

            let all_active = mode == ReviewOutlineMode::AllReviewable;
            if segmented_pill_canvas(
                ui,
                palette,
                accent,
                "全部计划",
                "检查队列模式：全部计划",
                all_active,
            ) && !all_active
            {
                toggled = true;
            }
        });

    toggled
}

fn segmented_pill_canvas(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    label: &str,
    aria_label: &str,
    active: bool,
) -> bool {
    let resp = focusable_button_canvas(ui, Sizing::FILL, 24.0, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if active { "已选中" } else { "未选中" })
        .rounded(5)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { 96.0 };
            let h = if raw_h > 1.0 { raw_h } else { 24.0 };
            let hovered = p.response().hovered();
            if active {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    if palette.is_dark {
                        accent.alpha(0.32)
                    } else {
                        palette.stage_bg
                    },
                );
            } else if hovered {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    5.0,
                    palette.inspector_seg_hover_bg,
                );
            }
            let font = if active {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0)
            };
            let fg = if active {
                accent
            } else {
                palette.text_secondary
            };
            let tw = p.measure(font, label);
            p.text(
                font,
                (((w - tw) / 2.0).max(4.0), (h - 13.0) / 2.0),
                label,
                fg,
            );
        });
    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

fn render_outline_project_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    project: &ReviewProjectItem,
    today: NaiveDate,
    selected: bool,
) -> bool {
    let status_color = palette.project_status_color(project.status);
    let has_cadence = project.has_review_cadence();
    let is_due = project.is_effectively_due();
    let overdue_days = if has_cadence {
        project.overdue_days(today)
    } else {
        0
    };
    let due_hint = project.due_status_label(today);
    let due_hint_color = if !has_cadence {
        palette.text_muted
    } else if overdue_days > 0 {
        palette.overdue
    } else if is_due {
        accent
    } else {
        palette.text_muted
    };
    let selected_bg = accent.alpha(if palette.is_dark { 0.24 } else { 0.13 });
    let needs_warn = project.needs_next_action_warning();

    let (_, resp) = ui
        .row()
        .w_fill()
        .px(8)
        .py(7)
        .gap(7)
        .items_center()
        .rounded(7)
        .when(selected, |s| s.bg(selected_bg))
        .when(!selected, |s| s.hover(|h| h.bg(palette.outline_hover)))
        .children_with_response(|ui| {
            ui.icon(project_status_icon(project.status))
                .size(13)
                .text_color(status_color);

            ui.column().w_fill().gap(2).children(|ui| {
                ui.row().w_fill().gap(4).items_center().children(|ui| {
                    ui.text(&project.title)
                        .text_size(13)
                        .when(selected, |t| t.font_semibold())
                        .text_color(palette.text_primary)
                        .w_fill()
                        .truncate();
                    if needs_warn {
                        ui.icon(IconName::Warning)
                            .size(12)
                            .text_color(palette.due_soon);
                    }
                });

                ui.text(&due_hint)
                    .text_size(11)
                    .when(is_due, |t| t.font_medium())
                    .text_color(due_hint_color)
                    .truncate();
            });

            ui.row()
                .px(6)
                .py(1)
                .bg(palette.outline_badge_bg)
                .rounded(999)
                .children(|ui| {
                    ui.text(project.remaining_task_count)
                        .text_size(10)
                        .text_color(palette.text_muted);
                });
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    resp.clicked()
}

fn render_outline_empty_state(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &ReviewUiModel,
    actions: &mut Vec<ReviewUiAction>,
) {
    ui.column()
        .w_fill()
        .px(14)
        .py(22)
        .gap(8)
        .items_center()
        .children(|ui| {
            ui.icon(IconName::Coffee).size(26).text_color(accent);
            if model.outline_mode == ReviewOutlineMode::DueOnly {
                ui.text("所有项目均已按期检查完毕 ☕")
                    .text_size(13)
                    .font_semibold()
                    .text_color(palette.text_primary);
                ui.text("待检查队列已清空，保持清晰的定期回顾习惯。")
                    .text_size(11)
                    .text_color(palette.text_muted);
                if !model.projects.is_empty()
                    && ui
                        .button("查看全部计划")
                        .outline()
                        .small()
                        .aria_label("侧栏切换至全部检查计划")
                        .clicked()
                {
                    actions.push(ReviewUiAction::ToggleOutlineMode);
                }
            } else {
                ui.text("暂无可检查项目")
                    .text_size(13)
                    .font_semibold()
                    .text_color(palette.text_primary);
                ui.text("在「项目」视图创建活跃或搁置项目后，即可在此统一定期检查。")
                    .text_size(11)
                    .text_color(palette.text_muted);
            }
        });
}

/// Renders the main-stage "检查" (Review) workbench for the currently selected project, including
/// progress banner, `✓ 标记已检查` CTA, review cadence selector, project status switcher, GTD
/// zero-next-action health warning banner, inline next-action quick input, and project tasks.
pub fn render_review_stage(
    ui: &mut Ui<'_>,
    model: &ReviewUiModel,
    state: &mut ReviewUiState,
) -> Vec<ReviewUiAction> {
    render_review_stage_with_appear(ui, model, state, None, None)
}

/// Renders the Review workbench while optionally playing [`AppearTracker`] 220ms entrance
/// animations for newly created tasks and detecting right-click context menu triggers (`OPT-03`).
pub(crate) fn render_review_stage_with_appear(
    ui: &mut Ui<'_>,
    model: &ReviewUiModel,
    state: &mut ReviewUiState,
    appear: Option<&mut AppearTracker>,
    context_menu: Option<&ContextMenuState>,
) -> Vec<ReviewUiAction> {
    render_review_stage_internal(ui, model, state, appear, context_menu, None).actions
}

/// Enhanced Review workbench stage entry point integrating multi-select + Clean Up grace (`OPT-23`),
/// Fluid Outline inline editing + note expansion/URL pills + `RowFieldVisibility` (`OPT-24`),
/// hierarchical subtask folding + `m/n` progress pills (`OPT-25`), and clickable direct editing of
/// "下次检查日期" (`OPT-29`).
pub fn render_review_stage_enhanced(
    ui: &mut Ui<'_>,
    model: &ReviewUiModel,
    state: &mut ReviewUiState,
    enhanced: &mut ReviewStageEnhancedCtx<'_>,
) -> ReviewStageOutput {
    render_review_stage_internal(ui, model, state, None, None, Some(enhanced))
}

/// Crate-internal enhanced Review workbench stage entry point accepting [`AppearTracker`],
/// [`ContextMenuState`], and [`ReviewStageEnhancedCtx`] for one-step `app.rs` integration.
#[allow(dead_code)]
pub(crate) fn render_review_stage_with_appear_and_enhanced(
    ui: &mut Ui<'_>,
    model: &ReviewUiModel,
    state: &mut ReviewUiState,
    appear: Option<&mut AppearTracker>,
    context_menu: Option<&ContextMenuState>,
    enhanced: &mut ReviewStageEnhancedCtx<'_>,
) -> ReviewStageOutput {
    render_review_stage_internal(ui, model, state, appear, context_menu, Some(enhanced))
}

fn render_review_stage_internal(
    ui: &mut Ui<'_>,
    model: &ReviewUiModel,
    state: &mut ReviewUiState,
    appear: Option<&mut AppearTracker>,
    context_menu: Option<&ContextMenuState>,
    mut enhanced: Option<&mut ReviewStageEnhancedCtx<'_>>,
) -> ReviewStageOutput {
    let theme = ui.theme();
    let palette = Palette::from_theme(&theme);
    let accent = review_accent(palette.is_dark);
    let mut actions = Vec::new();
    let mut enhanced_actions = Vec::new();
    state.has_focused_input = false;

    let cleanup_grace = enhanced.as_deref().and_then(|e| e.cleanup_grace);

    ui.column().fill().bg(palette.stage_bg).children(|ui| {
        let Some(project) = model.selected_project() else {
            state.last_rendered_range = 0..0;
            state.last_total_tasks = 0;
            render_stage_celebration_or_empty(ui, &palette, accent, model, &mut actions);
            return;
        };

        state.sync_project(project);

        // 1. Top purple-blue Review progress banner + optional Clean Up pill + primary "✓ 标记已检查" button
        render_review_header_banner(
            ui,
            &palette,
            accent,
            model,
            project,
            cleanup_grace,
            &mut actions,
            &mut enhanced_actions,
        );

        ui.container(Style::default().w_fill().h(1).bg(palette.row_divider));

        // Scrollable workbench body (summary card + health diagnostic + quick add + virtualized task list)
        let (_, window_h) = ui.window_size();
        let prev_viewport = state.viewport_rect;
        let prev_tasks_anchor = state.tasks_anchor_rect;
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

        let mut live_scroll_y = state.last_scroll_y;
        let mut new_tasks_anchor_rect = Rect::default();
        let mut rendered_range = 0..0;
        let mut visible_total_tasks = 0usize;
        let mut measured_unselected_h: Option<f32> = None;
        let mut measured_selected_h: Option<f32> = None;

        let ((), viewport_resp) = ui.column().fill().children_with_response(|ui| {
            ui.key(
                (
                    "review_stage_scroll",
                    project.project_id,
                    state.scroll_epoch,
                ),
                |ui| {
                    ui.scroll().fill().children(|ui| {
                        // Top probe for live scroll offset (tracks both wheel & scrollbar drags).
                        let (_, top_anchor_resp) =
                            ui.column().w_fill().h(0).children_with_response(|_| {});
                        let top_anchor_rect = top_anchor_resp.rect();
                        if prev_viewport.h > 1.0 && top_anchor_rect.w > 0.0 {
                            live_scroll_y = (prev_viewport.y - top_anchor_rect.y).max(0.0);
                        }

                        ui.column()
                            .w_fill()
                            .px(24)
                            .pt(14)
                            .pb(24)
                            .gap(12)
                            .children(|ui| {
                                // 2. Project review summary card (last reviewed, clickable next review date,
                                // interval presets + custom, status)
                                render_review_summary_card(
                                    ui,
                                    &palette,
                                    accent,
                                    model.today,
                                    model.now_local,
                                    project,
                                    state,
                                    &mut actions,
                                    &mut enhanced_actions,
                                );

                                // 3. GTD next-action health diagnostic banner (when active & available_next == 0)
                                if project.needs_next_action_warning() {
                                    render_next_action_warning_banner(
                                        ui,
                                        &palette,
                                        project,
                                        &mut actions,
                                    );
                                }

                                // 4. Inline "+ 为此项目添加下一步动作…" quick input
                                render_inline_next_action_bar(
                                    ui,
                                    &palette,
                                    accent,
                                    project,
                                    state,
                                    &mut actions,
                                );

                                // 5. Virtualized hierarchical project task checklist
                                let metrics = render_review_project_tasks(
                                    ui,
                                    &palette,
                                    accent,
                                    model,
                                    project,
                                    state,
                                    ReviewTaskListVirtualCtx {
                                        prev_viewport,
                                        prev_tasks_anchor,
                                        viewport_h,
                                        wheel_dy,
                                        unselected_row_h: state.unselected_row_h.max(28.0),
                                        selected_row_h: state.selected_row_h.max(56.0),
                                    },
                                    appear,
                                    context_menu,
                                    enhanced.as_deref_mut(),
                                    &mut actions,
                                    &mut enhanced_actions,
                                );
                                new_tasks_anchor_rect = metrics.tasks_anchor_rect;
                                rendered_range = metrics.rendered_range;
                                visible_total_tasks = metrics.visible_total_tasks;
                                measured_unselected_h = metrics.measured_unselected_h;
                                measured_selected_h = metrics.measured_selected_h;
                            });
                    });
                },
            );
        });

        state.viewport_rect = viewport_resp.rect();
        state.tasks_anchor_rect = new_tasks_anchor_rect;
        state.last_scroll_y = live_scroll_y;
        state.last_rendered_range = rendered_range;
        state.last_total_tasks = visible_total_tasks;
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
    });

    if let Some(ie) = enhanced.as_deref().and_then(|e| e.inline_edit.as_deref()) {
        state.has_focused_input |= ie.has_active_text_editor();
    }

    ReviewStageOutput {
        actions,
        enhanced_actions,
    }
}

fn render_stage_celebration_or_empty(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &ReviewUiModel,
    actions: &mut Vec<ReviewUiAction>,
) {
    let due_count = model.due_projects().len();
    let subtitle = if due_count == 0 {
        "待检查队列已清空 · 所有项目均处于最新回顾状态".to_string()
    } else {
        format!("还有 {due_count} 个项目等待检查 · 请在左侧队列中选择项目开始")
    };

    ui.row()
        .w_fill()
        .px(24)
        .pt(16)
        .pb(10)
        .items_center()
        .children(|ui| {
            ui.column().w_fill().gap(2).children(|ui| {
                ui.text("检查").text_size(24).font_bold().text_color(accent);
                ui.text(&subtitle)
                    .text_size(12)
                    .text_color(palette.text_muted);
            });
        });

    ui.container(Style::default().w_fill().h(1).bg(palette.row_divider));

    ui.column()
        .fill()
        .justify_center()
        .items_center()
        .children(|ui| {
            if due_count == 0 {
                ui.empty("所有项目均已按期检查完毕 ☕")
                    .icon(IconName::Coffee)
                    .description(
                        "做得太棒了！每个项目都已完成定期回顾，接下来只需专注执行你的下一步行动。",
                    )
                    .children(|ui| {
                        if model.outline_mode == ReviewOutlineMode::DueOnly
                            && !model.projects.is_empty()
                            && ui
                                .button("查看全部检查计划")
                                .outline()
                                .small()
                                .aria_label("主舞台切换至全部检查计划")
                                .clicked()
                        {
                            actions.push(ReviewUiAction::ToggleOutlineMode);
                        }
                    });
            } else {
                ui.empty("选择一个项目开始检查")
                    .icon(IconName::Coffee)
                    .description(
                        "在左侧检查队列中点击任意项目，确认下一步行动、更新检查周期并标记已检查。",
                    );
            }
        });
}

#[allow(clippy::too_many_arguments)]
fn render_review_header_banner(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &ReviewUiModel,
    project: &ReviewProjectItem,
    cleanup_grace: Option<&CleanUpGraceState>,
    actions: &mut Vec<ReviewUiAction>,
    enhanced_actions: &mut Vec<ReviewEnhancedAction>,
) {
    let visible = model.visible_outline_projects();
    let queue_position = visible
        .iter()
        .position(|p| p.project_id == project.project_id)
        .map(|i| i + 1);
    let queue_banner = match (model.outline_mode, queue_position) {
        (ReviewOutlineMode::DueOnly, Some(pos)) => {
            format!("待检查队列：第 {pos} / {} 个项目", visible.len())
        }
        (ReviewOutlineMode::DueOnly, None) => {
            format!("待检查队列：共 {} 个项目", visible.len())
        }
        (ReviewOutlineMode::AllReviewable, Some(pos)) => {
            format!("全部检查计划：第 {pos} / {} 个项目", visible.len())
        }
        (ReviewOutlineMode::AllReviewable, None) => {
            format!("全部检查计划：共 {} 个项目", visible.len())
        }
    };

    ui.column()
        .w_fill()
        .px(24)
        .pt(14)
        .pb(12)
        .gap(8)
        .children(|ui| {
            // Purple-blue progress strip
            ui.row()
                .w_fill()
                .px(10)
                .py(6)
                .gap(8)
                .items_center()
                .rounded(8)
                .bg(accent.alpha(if palette.is_dark { 0.18 } else { 0.09 }))
                .children(|ui| {
                    ui.icon(IconName::Coffee).size(14).text_color(accent);
                    ui.text("检查").text_size(12).font_bold().text_color(accent);
                    ui.text("·").text_size(12).text_color(accent.alpha(0.6));
                    ui.text(&queue_banner)
                        .text_size(12)
                        .font_medium()
                        .text_color(accent)
                        .w_fill()
                        .truncate();
                });

            // Project breadcrumb + bold title + optional Clean Up pill + primary "✓ 标记已检查" CTA
            ui.row().w_fill().gap(12).items_center().children(|ui| {
                ui.column().w_fill().gap(3).children(|ui| {
                    if !project.folder_path.is_empty() {
                        ui.row().gap(5).items_center().children(|ui| {
                            ui.icon(IconName::Folder)
                                .size(12)
                                .text_color(palette.text_muted);
                            ui.text(project.folder_path.join(" / "))
                                .text_size(11)
                                .text_color(palette.text_muted)
                                .truncate();
                        });
                    }

                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text(&project.title)
                            .text_size(24)
                            .font_bold()
                            .text_color(accent)
                            .truncate();

                        ui.row()
                            .px(7)
                            .py(2)
                            .bg(palette.outline_badge_bg)
                            .rounded(999)
                            .children(|ui| {
                                ui.text(project_type_short_label(project.project_type))
                                    .text_size(11)
                                    .font_medium()
                                    .text_color(palette.text_secondary);
                            });
                    });
                });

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
                        enhanced_actions.push(ReviewEnhancedAction::CleanUpGraceNow);
                    }

                    if render_mark_reviewed_button(ui, palette, accent) {
                        actions.push(ReviewUiAction::MarkReviewed(project.project_id));
                    }
                });
            });
        });
}

fn render_mark_reviewed_button(ui: &mut Ui<'_>, palette: &Palette, accent: Color) -> bool {
    const W: f32 = 128.0;
    const H: f32 = 34.0;
    let label = "标记已检查";

    let resp = focusable_button_canvas(ui, W, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(label)
        .rounded(8)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let bg = if pressed {
                COLOR_REVIEW_DEEP
            } else if hovered {
                accent.mix(COLOR_REVIEW_DEEP, 0.25)
            } else {
                accent
            };
            if !palette.is_dark {
                p.rounded(
                    Rect::new(0.0, 0.0, W, H),
                    8.0,
                    accent.mix(COLOR_REVIEW_DEEP, 0.40),
                );
                p.rounded(Rect::new(1.0, 1.0, W - 2.0, H - 2.0), 7.0, bg);
            } else {
                p.rounded(Rect::new(0.0, 0.0, W, H), 8.0, bg);
            }

            let font = Font::ui(13.0).weight(FontWeight::SEMIBOLD);
            let tw = p.measure(font, label);
            let total_w = 14.0 + 6.0 + tw;
            let start_x = ((W - total_w) / 2.0).max(8.0);
            p.icon(
                IconName::Check,
                Rect::new(start_x, (H - 14.0) / 2.0, 14.0, 14.0),
                COLOR_WHITE,
            );
            p.text(font, (start_x + 20.0, (H - 15.0) / 2.0), label, COLOR_WHITE);
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, "标记当前项目已检查，并自动前进至下一个待检查项目");
    canvas_activated(ui, &resp, false)
}

#[allow(clippy::too_many_arguments)]
fn render_review_summary_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    today: NaiveDate,
    now_local: NaiveDateTime,
    project: &ReviewProjectItem,
    state: &mut ReviewUiState,
    actions: &mut Vec<ReviewUiAction>,
    enhanced_actions: &mut Vec<ReviewEnhancedAction>,
) {
    let last_reviewed = project.last_reviewed_label();
    let has_cadence = project.has_review_cadence();
    let has_scheduled = project.has_scheduled_review();
    let is_due = project.is_effectively_due();
    let next_review_meta = if has_scheduled {
        let due_hint = project.due_status_label(today);
        let next_date_str = project.next_review_date.format("%Y-%m-%d").to_string();
        if project.has_explicit_next_review {
            format!("下次检查：{next_date_str}（{due_hint} · 已自定义）")
        } else {
            format!("下次检查：{next_date_str}（{due_hint}）")
        }
    } else {
        "无下次检查计划".to_string()
    };
    let next_review_color = if !has_scheduled {
        palette.text_muted
    } else if project.overdue_days(today) > 0 {
        palette.overdue
    } else if is_due {
        accent
    } else {
        palette.text_secondary
    };
    let cadence_heading = if has_cadence {
        format!("检查周期（当前每 {} 天）", project.review_interval_days)
    } else {
        "检查周期（未设置检查周期）".to_string()
    };

    ui.column()
        .w_fill()
        .p(14)
        .gap(12)
        .bg(palette.inspector_bg)
        .border(1, palette.inspector_border)
        .rounded(10)
        .children(|ui| {
            // Row 1: Review metadata summary (with clickable Next Review Date capsule + popover, OPT-29)
            ui.flow()
                .w_fill()
                .gap_x(16)
                .gap_y(6)
                .items_center()
                .children(|ui| {
                    let _ = meta_inline_item(
                        ui,
                        IconName::Clock,
                        &format!("上次检查：{last_reviewed}"),
                        palette.text_secondary,
                        false,
                    );
                    render_next_review_date_picker_capsule(
                        ui,
                        palette,
                        accent,
                        today,
                        now_local,
                        project,
                        &next_review_meta,
                        next_review_color,
                        is_due,
                        state,
                        enhanced_actions,
                    );
                    let _ = meta_inline_item(
                        ui,
                        IconName::SquareCheck,
                        &format!(
                            "剩余 {} 项 · 可执行下一步 {} 项",
                            project.remaining_task_count, project.available_next_count
                        ),
                        if project.needs_next_action_warning() {
                            palette.due_soon
                        } else {
                            palette.text_secondary
                        },
                        project.needs_next_action_warning(),
                    );
                });

            ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

            // Row 2: Review cadence segmented control + custom days input
            ui.column().w_fill().gap(6).children(|ui| {
                ui.text(cadence_heading)
                    .text_size(12)
                    .font_semibold()
                    .text_color(palette.text_secondary);

                ui.flow()
                    .w_fill()
                    .gap_x(8)
                    .gap_y(6)
                    .items_center()
                    .children(|ui| {
                        // 4-way quick cadence segmented bar
                        ui.row()
                            .h(30)
                            .p(2)
                            .bg(palette.inspector_field_bg)
                            .rounded(7)
                            .items_center()
                            .children(|ui| {
                                for (idx, &(days, label)) in
                                    REVIEW_INTERVAL_PRESETS.iter().enumerate()
                                {
                                    if idx > 0 {
                                        let prev_active = REVIEW_INTERVAL_PRESETS[idx - 1].0
                                            == project.review_interval_days;
                                        let this_active = days == project.review_interval_days;
                                        let div_color = if prev_active || this_active {
                                            COLOR_TRANSPARENT
                                        } else {
                                            palette.inspector_seg_divider
                                        };
                                        ui.container(Style::default().w(1).h(14).bg(div_color));
                                    }

                                    let active = project.review_interval_days == days;
                                    let aria = format!("检查周期：{label}");
                                    if cadence_segment_button(
                                        ui, palette, accent, label, &aria, active,
                                    ) && !active
                                    {
                                        state.custom_interval_draft = days.to_string();
                                        state.custom_interval_error = None;
                                        actions.push(ReviewUiAction::SetReviewInterval {
                                            project_id: project.project_id,
                                            days,
                                        });
                                    }
                                }
                            });

                        // Custom days input + apply button
                        ui.row().gap(6).items_center().children(|ui| {
                            let input_resp = ui
                                .text_input(&mut state.custom_interval_draft)
                                .small()
                                .placeholder("天数")
                                .aria_label("自定义检查周期天数")
                                .w(72)
                                .response();
                            state.has_focused_input |= input_resp.focused();

                            let apply_clicked = ui
                                .button("应用天数")
                                .outline()
                                .small()
                                .aria_label("应用自定义检查周期")
                                .clicked();

                            if input_resp.submitted() || apply_clicked {
                                match parse_custom_interval_days(&state.custom_interval_draft) {
                                    Ok(days) => {
                                        state.custom_interval_error = None;
                                        state.custom_interval_draft = days.to_string();
                                        actions.push(ReviewUiAction::SetReviewInterval {
                                            project_id: project.project_id,
                                            days,
                                        });
                                    }
                                    Err(msg) => {
                                        state.custom_interval_error = Some(msg);
                                    }
                                }
                            }
                        });
                    });

                if let Some(err) = &state.custom_interval_error {
                    ui.text(err).text_size(11).text_color(palette.overdue);
                }
            });

            ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));

            // Row 3: Project status switcher (活跃 | 搁置 | 已完成 | 已放弃)
            ui.row().w_fill().gap(10).items_center().children(|ui| {
                ui.text("项目状态")
                    .text_size(12)
                    .font_semibold()
                    .text_color(palette.text_secondary);

                ui.row()
                    .h(30)
                    .p(2)
                    .bg(palette.inspector_field_bg)
                    .rounded(7)
                    .items_center()
                    .children(|ui| {
                        const STATUSES: [(ProjectStatus, &str); 4] = [
                            (ProjectStatus::Active, "活跃"),
                            (ProjectStatus::OnHold, "搁置"),
                            (ProjectStatus::Completed, "已完成"),
                            (ProjectStatus::Dropped, "已放弃"),
                        ];
                        for (idx, &(status, label)) in STATUSES.iter().enumerate() {
                            if idx > 0 {
                                let prev_active = STATUSES[idx - 1].0 == project.status;
                                let this_active = status == project.status;
                                let div_color = if prev_active || this_active {
                                    COLOR_TRANSPARENT
                                } else {
                                    palette.inspector_seg_divider
                                };
                                ui.container(Style::default().w(1).h(14).bg(div_color));
                            }
                            let active = project.status == status;
                            let aria = format!("检查项目状态：{label}");
                            if cadence_segment_button(
                                ui,
                                palette,
                                palette.project_status_color(status),
                                label,
                                &aria,
                                active,
                            ) && !active
                            {
                                actions.push(ReviewUiAction::SetProjectStatus {
                                    project_id: project.project_id,
                                    status,
                                });
                            }
                        }
                    });
            });
        });
}

fn estimate_review_capsule_width(label: &str, min_width: f32) -> f32 {
    let text_px: f32 = label
        .chars()
        .map(|ch| {
            if ch.is_ascii() {
                7.2
            } else if ch == '·' {
                6.5
            } else {
                12.5
            }
        })
        .sum();
    // Left pad (9) + calendar icon (13) + gap (5) + text + gap (5) + chevron (10) + right pad (9)
    (text_px + 54.0).ceil().max(min_width)
}

#[allow(clippy::too_many_arguments)]
fn render_next_review_date_picker_capsule(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    today: NaiveDate,
    now_local: NaiveDateTime,
    project: &ReviewProjectItem,
    next_review_meta: &str,
    next_review_color: Color,
    is_due: bool,
    state: &mut ReviewUiState,
    enhanced_actions: &mut Vec<ReviewEnhancedAction>,
) {
    const CAPSULE_H: f32 = 24.0;
    let width = estimate_review_capsule_width(next_review_meta, 128.0);
    let open_now = state.next_review_popover_open;
    let label_owned = next_review_meta.to_string();
    let is_explicit = project.has_explicit_next_review;

    let trigger = ui.key(("review_next_date_capsule", project.project_id), |ui| {
        focusable_button_canvas(ui, width, CAPSULE_H, &[Key::Space, Key::Enter])
            .aria_role(Role::Button)
            .aria_label("修改下次检查日期")
            .aria_value(&label_owned)
            .rounded(999)
            .paint(move |p| {
                let (raw_w, raw_h) = p.size();
                let w = if raw_w > 1.0 { raw_w } else { width };
                let h = if raw_h > 1.0 { raw_h } else { CAPSULE_H };
                let radius = h / 2.0;
                let hovered = p.response().hovered();
                let pressed = p.response().pressed();

                let border = if open_now || pressed {
                    accent.alpha(if palette.is_dark { 0.72 } else { 0.58 })
                } else if hovered {
                    accent.alpha(if palette.is_dark { 0.52 } else { 0.42 })
                } else if is_explicit || is_due {
                    next_review_color.alpha(if palette.is_dark { 0.44 } else { 0.32 })
                } else {
                    palette.inspector_border
                };
                let bg = if open_now || pressed {
                    accent.alpha(if palette.is_dark { 0.24 } else { 0.14 })
                } else if hovered {
                    accent.alpha(if palette.is_dark { 0.16 } else { 0.09 })
                } else if is_explicit {
                    accent.alpha(if palette.is_dark { 0.12 } else { 0.07 })
                } else {
                    palette.inspector_field_bg
                };

                p.rounded(Rect::new(0.0, 0.0, w, h), radius, border);
                p.rounded(
                    Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                    (radius - 1.0).max(1.0),
                    bg,
                );

                let icon_y = ((h - 12.0) / 2.0).max(1.0);
                p.icon(
                    IconName::Calendar,
                    Rect::new(9.0, icon_y, 12.0, 12.0),
                    next_review_color,
                );

                let font = if is_due || is_explicit {
                    Font::ui(12.0).weight(FontWeight::SEMIBOLD)
                } else {
                    Font::ui(12.0)
                };
                let text_x = 26.0;
                let text_y = ((h - 14.0) / 2.0).max(1.0);
                p.text(font, (text_x, text_y), &label_owned, next_review_color);

                let chev_x = (w - 18.0).max(text_x + 12.0);
                let chev_y = ((h - 10.0) / 2.0).max(1.0);
                p.icon(
                    IconName::ChevronDown,
                    Rect::new(chev_x, chev_y, 10.0, 10.0),
                    next_review_color.alpha(0.75),
                );
            })
    });

    if trigger.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &trigger,
        "点击修改下次检查日期（可点选日历、输入「下周五」「+2w」或恢复按周期计算）",
    );

    let mut should_close = false;
    let native_open = ui
        .popover(&trigger)
        .w(316.0)
        .align(Align::Start)
        .children(|ui| {
            if !state.next_review_popover_open {
                state.next_review_popover_open = true;
                state.next_review_date_draft = project
                    .effective_next_review_date()
                    .map(|d| d.format("%Y-%m-%d").to_string())
                    .unwrap_or_default();
                state.next_review_date_error = None;
                state.next_review_focus_requested = true;
            }

            ui.column().w_fill().gap(8).children(|ui| {
                // Header
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .gap(6)
                    .children(|ui| {
                        ui.text("修改下次检查日期")
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_primary);
                        if project.has_explicit_next_review {
                            ui.row()
                                .px(6)
                                .py(1)
                                .bg(accent.alpha(if palette.is_dark { 0.24 } else { 0.13 }))
                                .rounded(999)
                                .children(|ui| {
                                    ui.text("已自定义")
                                        .text_size(10)
                                        .font_semibold()
                                        .text_color(accent);
                                });
                        }
                    });

                // Smart date input + Apply button
                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    let mut input_el = ui
                        .text_input(&mut state.next_review_date_draft)
                        .small()
                        .placeholder("YYYY-MM-DD 或 下周五 / +2w…")
                        .aria_label("下次检查日期输入")
                        .w_fill();
                    if state.next_review_focus_requested {
                        input_el = input_el.autofocus();
                    }
                    let input_resp = input_el.response();
                    if std::mem::take(&mut state.next_review_focus_requested) {
                        ui.focus(&input_resp);
                    }
                    state.has_focused_input |= input_resp.focused();
                    if input_resp.changed() {
                        state.next_review_date_error = None;
                    }

                    let apply_clicked = ui
                        .button("应用")
                        .primary()
                        .small()
                        .aria_label("应用下次检查日期")
                        .clicked();

                    if input_resp.submitted() || apply_clicked {
                        match parse_next_review_date_input(&state.next_review_date_draft, now_local)
                        {
                            Ok(parsed) => {
                                state.next_review_date_error = None;
                                enhanced_actions.push(ReviewEnhancedAction::SetNextReviewDate {
                                    project_id: project.project_id,
                                    next_review_at: parsed,
                                });
                                should_close = true;
                            }
                            Err(msg) => {
                                state.next_review_date_error = Some(msg);
                            }
                        }
                    }
                });

                if should_close {
                    ui.close_popover();
                    return;
                }

                // Live smart-date preview or validation error
                if let Some(err) = &state.next_review_date_error {
                    ui.text(err)
                        .text_size(11)
                        .text_color(palette.overdue)
                        .truncate();
                } else {
                    let trimmed = state.next_review_date_draft.trim();
                    if !trimmed.is_empty()
                        && let Ok(Some(preview_dt)) =
                            parse_next_review_date_input(trimmed, now_local)
                    {
                        let preview_text = format_smart_datetime_preview(preview_dt, now_local);
                        ui.text(format!("→ {preview_text}"))
                            .text_size(11)
                            .text_color(accent)
                            .truncate();
                    }
                }

                // Quick buttons: 明天 | +3 天 | +1 周 | +1 个月 | 恢复按周期计算
                ui.flow()
                    .w_fill()
                    .gap_x(5)
                    .gap_y(5)
                    .items_center()
                    .children(|ui| {
                        for offset in NextReviewQuickOffset::ALL {
                            let clicked = ui.key(("review_quick_next", offset), |ui| {
                                ui.button(offset.label())
                                    .outline()
                                    .small()
                                    .aria_label(offset.aria_label())
                                    .clicked()
                            });
                            if clicked {
                                let target_dt = compute_next_review_quick_date(today, offset);
                                enhanced_actions.push(ReviewEnhancedAction::SetNextReviewDate {
                                    project_id: project.project_id,
                                    next_review_at: target_dt,
                                });
                                should_close = true;
                            }
                        }
                    });

                if should_close {
                    ui.close_popover();
                    return;
                }

                // Embedded CPUI Calendar
                let current_date = project.effective_next_review_date().unwrap_or(today);
                let mut picked = Date::new(
                    current_date.year(),
                    u8::try_from(current_date.month()).unwrap_or(1),
                    u8::try_from(current_date.day()).unwrap_or(1),
                );
                ui.row().w_fill().justify_center().children(|ui| {
                    if ui.calendar(&mut picked).changed()
                        && let Some(date) = picked
                        && let Some(naive) = NaiveDate::from_ymd_opt(
                            date.year(),
                            u32::from(date.month()),
                            u32::from(date.day()),
                        )
                        && let Some(dt) = naive.and_hms_opt(0, 0, 0)
                    {
                        enhanced_actions.push(ReviewEnhancedAction::SetNextReviewDate {
                            project_id: project.project_id,
                            next_review_at: Some(dt),
                        });
                        should_close = true;
                    }
                });

                if should_close {
                    ui.close_popover();
                }
            });
        })
        .is_some();

    if should_close || !native_open {
        state.next_review_popover_open = false;
        if !native_open {
            state.next_review_date_error = None;
        }
    }
}

fn cadence_segment_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    label: &str,
    aria_label: &str,
    active: bool,
) -> bool {
    let width = (label.chars().count() as f32 * 11.0 + 22.0).max(58.0);
    let resp = focusable_button_canvas(ui, width, 26.0, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if active { "已选中" } else { "未选中" })
        .rounded(5)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            if active {
                let fill = if palette.is_dark {
                    palette.inspector_field_bg.mix(accent, 0.30)
                } else {
                    palette.stage_bg
                };
                p.rounded(
                    Rect::new(0.0, 0.0, width, 26.0),
                    5.0,
                    palette.inspector_field_bg.mix(accent, 0.45),
                );
                p.rounded(Rect::new(1.0, 1.0, width - 2.0, 24.0), 4.0, fill);
            } else if pressed {
                p.rounded(
                    Rect::new(0.0, 0.0, width, 26.0),
                    5.0,
                    palette.inspector_seg_pressed_bg,
                );
            } else if hovered {
                p.rounded(
                    Rect::new(0.0, 0.0, width, 26.0),
                    5.0,
                    palette.inspector_seg_hover_bg,
                );
            }

            let font = if active {
                Font::ui(12.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(12.0)
            };
            let fg = if active { accent } else { palette.text_primary };
            let tw = p.measure(font, label);
            p.text(font, (((width - tw) / 2.0).max(4.0), 5.5), label, fg);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

fn render_next_action_warning_banner(
    ui: &mut Ui<'_>,
    palette: &Palette,
    project: &ReviewProjectItem,
    actions: &mut Vec<ReviewUiAction>,
) {
    ui.row()
        .w_fill()
        .px(14)
        .py(10)
        .gap(10)
        .items_center()
        .bg(palette.due_soon_bg)
        .border(1, palette.due_soon_border)
        .rounded(9)
        .children(|ui| {
            ui.icon(IconName::Warning)
                .size(16)
                .text_color(palette.due_soon);

            ui.text("⚠ 此活跃项目当前没有可执行的下一步行动，建议添加具体下一步或将项目设为搁置")
                .text_size(12)
                .font_medium()
                .text_color(palette.due_soon)
                .w_fill();

            if ui
                .button("设为搁置")
                .outline()
                .small()
                .aria_label("将无下一步项目设为搁置")
                .clicked()
            {
                actions.push(ReviewUiAction::SetProjectStatus {
                    project_id: project.project_id,
                    status: ProjectStatus::OnHold,
                });
            }
        });
}

fn render_inline_next_action_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    project: &ReviewProjectItem,
    state: &mut ReviewUiState,
    actions: &mut Vec<ReviewUiAction>,
) {
    ui.row().w_fill().gap(8).items_center().children(|ui| {
        let input_resp = ui
            .text_input(&mut state.new_action_draft)
            .icon(IconName::Plus)
            .placeholder("+ 为此项目添加下一步动作…")
            .clearable()
            .aria_label("为此项目添加下一步动作")
            .w_fill()
            .response();
        state.has_focused_input |= input_resp.focused();

        let add_clicked = ui
            .button("添加动作")
            .primary()
            .small()
            .aria_label("确认添加下一步动作")
            .clicked();

        if input_resp.submitted() || add_clicked {
            let title = state.new_action_draft.trim().to_string();
            if !title.is_empty() {
                state.new_action_draft.clear();
                actions.push(ReviewUiAction::CreateNextActionInProject {
                    project_id: project.project_id,
                    title,
                });
            }
        }
    });

    if let Some(note_preview) = first_note_line(project.note.as_deref()) {
        ui.row()
            .w_fill()
            .px(10)
            .py(6)
            .gap(6)
            .items_center()
            .bg(accent.alpha(if palette.is_dark { 0.10 } else { 0.05 }))
            .rounded(6)
            .children(|ui| {
                ui.icon(IconName::FileText)
                    .size(12)
                    .text_color(palette.text_muted);
                ui.text(note_preview)
                    .text_size(12)
                    .text_color(palette.text_secondary)
                    .truncate();
            });
    }
}

#[derive(Debug, Clone, Copy)]
struct ReviewVirtualSlice {
    start_idx: usize,
    end_idx: usize,
    top_spacer_h: f32,
    bottom_spacer_h: f32,
}

#[derive(Debug, Clone, Copy)]
struct ReviewTaskListVirtualCtx {
    prev_viewport: Rect,
    prev_tasks_anchor: Rect,
    viewport_h: f32,
    wheel_dy: f32,
    unselected_row_h: f32,
    selected_row_h: f32,
}

#[derive(Debug, Clone)]
struct ReviewTaskListMetrics {
    tasks_anchor_rect: Rect,
    rendered_range: Range<usize>,
    visible_total_tasks: usize,
    measured_unselected_h: Option<f32>,
    measured_selected_h: Option<f32>,
}

fn is_review_f2_pressed(ui: &Ui<'_>) -> bool {
    ui.input().keys.contains(&Key::F2)
        || ui.input().shortcuts.iter().any(|s| {
            s.key == KeyCode::Named(Key::F2)
                && !s.mods.ctrl
                && !s.mods.cmd
                && !s.mods.alt
                && !s.mods.shift
        })
}

fn detect_review_tree_key_direction(ui: &Ui<'_>) -> Option<TreeKeyDirection> {
    let input = ui.input();
    if input.command || input.shift {
        return None;
    }
    for &key in &[Key::Left, Key::Right] {
        let has_mod = input.shortcuts.iter().any(|s| {
            s.key == KeyCode::Named(key)
                && (s.mods.ctrl || s.mods.cmd || s.mods.alt || s.mods.shift)
        });
        if !has_mod && input.keys.contains(&key) {
            return TreeKeyDirection::from_cpui_key(key);
        }
    }
    None
}

fn handle_review_horizontal_tree_key(
    tasks: &[ReviewTaskRow],
    visible_indices: &[usize],
    tree: &SubtaskTreeState,
    selected_task_id: Uuid,
    direction: TreeKeyDirection,
    local_toggles: &mut Vec<Uuid>,
    enhanced_actions: &mut Vec<ReviewEnhancedAction>,
) {
    let Some(vis_pos) = visible_indices
        .iter()
        .position(|&raw_i| tasks[raw_i].task_id == selected_task_id)
    else {
        return;
    };
    let raw_idx = visible_indices[vis_pos];
    let selected = &tasks[raw_idx];

    match direction {
        TreeKeyDirection::Left => {
            if selected.subtask_count > 0 && !tree.is_collapsed(selected_task_id) {
                let has_present_child = tasks[raw_idx + 1..]
                    .iter()
                    .any(|r| r.parent_task_id == Some(selected_task_id));
                if has_present_child {
                    local_toggles.push(selected_task_id);
                    enhanced_actions.push(ReviewEnhancedAction::ToggleSubtaskCollapse(
                        selected_task_id,
                    ));
                    return;
                }
            }
            if let Some(parent_id) = selected.parent_task_id
                && visible_indices
                    .iter()
                    .any(|&i| tasks[i].task_id == parent_id)
            {
                enhanced_actions.push(ReviewEnhancedAction::SelectTaskFromTreeKey(parent_id));
            }
        }
        TreeKeyDirection::Right => {
            if selected.subtask_count > 0 {
                if tree.is_collapsed(selected_task_id) {
                    local_toggles.push(selected_task_id);
                    enhanced_actions.push(ReviewEnhancedAction::ToggleSubtaskCollapse(
                        selected_task_id,
                    ));
                } else if let Some(&next_raw) = visible_indices.get(vis_pos + 1)
                    && tasks[next_raw].parent_task_id == Some(selected_task_id)
                {
                    enhanced_actions.push(ReviewEnhancedAction::SelectTaskFromTreeKey(
                        tasks[next_raw].task_id,
                    ));
                }
            }
        }
    }
}

fn review_row_top_y(
    idx: usize,
    selected_idx: Option<usize>,
    unselected_h: f32,
    selected_h: f32,
) -> f32 {
    match selected_idx {
        Some(sel) if idx > sel => (idx - 1) as f32 * unselected_h + selected_h,
        _ => idx as f32 * unselected_h,
    }
}

fn review_row_index_at_y(
    y: f32,
    total: usize,
    selected_idx: Option<usize>,
    unselected_h: f32,
    selected_h: f32,
) -> usize {
    if total == 0 || y <= 0.0 {
        return 0;
    }
    let idx = match selected_idx {
        Some(sel) if sel < total => {
            let sel_top = sel as f32 * unselected_h;
            let sel_bottom = sel_top + selected_h;
            if y < sel_top {
                (y / unselected_h).floor() as usize
            } else if y < sel_bottom {
                sel
            } else {
                sel + 1 + ((y - sel_bottom) / unselected_h).floor() as usize
            }
        }
        _ => (y / unselected_h).floor() as usize,
    };
    idx.min(total - 1)
}

/// Computes the visible index slice `[start_idx..end_idx]` and exact top/bottom spacer heights in
/// strictly O(1) time and O(1) space. `list_scroll_y_signed` may be negative while header cards
/// above the list still occupy part of the viewport.
fn compute_review_virtual_slice(
    total: usize,
    selected_idx: Option<usize>,
    list_scroll_y_signed: f32,
    viewport_h: f32,
    unselected_h: f32,
    selected_h: f32,
    overscan: usize,
) -> ReviewVirtualSlice {
    if total == 0 {
        return ReviewVirtualSlice {
            start_idx: 0,
            end_idx: 0,
            top_spacer_h: 0.0,
            bottom_spacer_h: 0.0,
        };
    }

    let selected_idx = selected_idx.filter(|&i| i < total);
    let unselected_h = unselected_h.max(1.0);
    let selected_h = selected_h.max(unselected_h);
    let viewport_h = viewport_h.max(unselected_h);
    let total_h = review_row_top_y(total, selected_idx, unselected_h, selected_h);

    let max_scroll = (total_h - viewport_h).max(0.0);
    let vis_start = list_scroll_y_signed.clamp(0.0, max_scroll);
    let vis_end = (list_scroll_y_signed + viewport_h).clamp(vis_start, total_h);

    let first_vis = review_row_index_at_y(vis_start, total, selected_idx, unselected_h, selected_h);
    let last_vis = if vis_end <= vis_start {
        first_vis
    } else {
        review_row_index_at_y(
            (vis_end - 0.5).max(0.0),
            total,
            selected_idx,
            unselected_h,
            selected_h,
        )
    };

    let start_idx = first_vis.saturating_sub(overscan);
    let end_idx = (last_vis + 1 + overscan).min(total);
    let top_spacer_h = review_row_top_y(start_idx, selected_idx, unselected_h, selected_h);
    let end_y = review_row_top_y(end_idx, selected_idx, unselected_h, selected_h);
    let bottom_spacer_h = (total_h - end_y).max(0.0);

    ReviewVirtualSlice {
        start_idx,
        end_idx,
        top_spacer_h,
        bottom_spacer_h,
    }
}

#[allow(clippy::too_many_arguments)]
fn render_review_project_tasks(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &ReviewUiModel,
    project: &ReviewProjectItem,
    state: &mut ReviewUiState,
    vctx: ReviewTaskListVirtualCtx,
    mut appear: Option<&mut AppearTracker>,
    context_menu: Option<&ContextMenuState>,
    mut enhanced: Option<&mut ReviewStageEnhancedCtx<'_>>,
    actions: &mut Vec<ReviewUiAction>,
    enhanced_actions: &mut Vec<ReviewEnhancedAction>,
) -> ReviewTaskListMetrics {
    let mut metrics = ReviewTaskListMetrics {
        tasks_anchor_rect: Rect::default(),
        rendered_range: 0..0,
        visible_total_tasks: 0,
        measured_unselected_h: None,
        measured_selected_h: None,
    };

    let has_external_tree = enhanced
        .as_deref()
        .is_some_and(|e| e.subtask_tree.is_some());
    let active_tree: &SubtaskTreeState = enhanced
        .as_deref()
        .and_then(|e| e.subtask_tree)
        .unwrap_or(&state.local_subtask_tree);
    let visible_indices =
        filter_visible_review_task_indices(&model.selected_project_tasks, active_tree);
    let has_any_hierarchy = model
        .selected_project_tasks
        .iter()
        .any(|r| r.subtask_count > 0 || r.depth > 0);
    let mut local_toggles: Vec<Uuid> = Vec::new();

    // Keyboard Left/Right outline folding when no text editor is focused (`OPT-25`).
    let inline_editor_active = enhanced
        .as_deref()
        .and_then(|e| e.inline_edit.as_deref())
        .is_some_and(InlineOutlineState::has_active_text_editor);
    if has_any_hierarchy
        && !state.has_focused_input
        && !inline_editor_active
        && let Some(sel_id) = model.selected_task_id
        && let Some(dir) = detect_review_tree_key_direction(ui)
    {
        handle_review_horizontal_tree_key(
            &model.selected_project_tasks,
            &visible_indices,
            active_tree,
            sel_id,
            dir,
            &mut local_toggles,
            enhanced_actions,
        );
    }

    let collapsed_snapshot: HashSet<Uuid> = active_tree.collapsed_ids().clone();

    ui.column().w_fill().gap(4).children(|ui| {
        ui.row()
            .w_fill()
            .px(4)
            .py(2)
            .gap(8)
            .items_center()
            .children(|ui| {
                ui.text("项目任务清单")
                    .text_size(12)
                    .font_semibold()
                    .text_color(palette.text_secondary);
                ui.row()
                    .px(6)
                    .py(1)
                    .bg(palette.outline_badge_bg)
                    .rounded(999)
                    .children(|ui| {
                        ui.text(model.selected_project_tasks.len())
                            .text_size(10)
                            .text_color(palette.text_muted);
                    });
            });

        if model.selected_project_tasks.is_empty() {
            ui.column()
                .w_fill()
                .p(18)
                .gap(4)
                .items_center()
                .bg(palette.row_hover)
                .rounded(8)
                .children(|ui| {
                    ui.text(format!("「{}」当前暂无待办任务", project.title))
                        .text_size(13)
                        .font_medium()
                        .text_color(palette.text_secondary);
                    ui.text(
                        "可在上方快速输入框直接补充新的下一步行动，或调整项目状态为搁置/已完成。",
                    )
                    .text_size(11)
                    .text_color(palette.text_muted);
                });
            return;
        }

        // Probe the task list's live top Y inside the scroll container BEFORE computing the
        // virtual slice. On scrollbar drag frames, CPUI updates layout before settle pass 2 so
        // `tasks_anchor_rect.y` already reflects the live scroll offset with zero blank frames.
        let (_, tasks_anchor_resp) = ui.column().w_fill().h(0).children_with_response(|_| {});
        let tasks_anchor_rect = tasks_anchor_resp.rect();
        metrics.tasks_anchor_rect = tasks_anchor_rect;

        let list_scroll_y_signed = if vctx.prev_viewport.h > 1.0 && tasks_anchor_rect.w > 0.0 {
            vctx.prev_viewport.y - tasks_anchor_rect.y + vctx.wheel_dy
        } else if vctx.prev_viewport.h > 1.0 && vctx.prev_tasks_anchor.w > 0.0 {
            vctx.prev_viewport.y - vctx.prev_tasks_anchor.y + vctx.wheel_dy
        } else {
            vctx.wheel_dy
        };

        let total = visible_indices.len();
        metrics.visible_total_tasks = total;
        let selected_idx = model.selected_task_id.and_then(|sel_id| {
            visible_indices
                .iter()
                .position(|&raw_i| model.selected_project_tasks[raw_i].task_id == sel_id)
        });
        let slice = compute_review_virtual_slice(
            total,
            selected_idx,
            list_scroll_y_signed,
            vctx.viewport_h,
            vctx.unselected_row_h,
            vctx.selected_row_h,
            REVIEW_VIRTUAL_OVERSCAN_ROWS,
        );
        metrics.rendered_range = slice.start_idx..slice.end_idx;

        // Render inside a gap-free column so exact spacer + row heights preserve scroll geometry.
        ui.column().w_fill().children(|ui| {
            if slice.top_spacer_h > 0.0 {
                ui.container(Style::default().w_fill().h(slice.top_spacer_h));
            }

            for vis_idx in slice.start_idx..slice.end_idx {
                let raw_idx = visible_indices[vis_idx];
                let row = &model.selected_project_tasks[raw_idx];
                let selected = model.selected_task_id == Some(row.task_id);
                let next_selected = visible_indices.get(vis_idx + 1).is_some_and(|&next_raw| {
                    model.selected_task_id == Some(model.selected_project_tasks[next_raw].task_id)
                });
                let is_subtask_collapsed = collapsed_snapshot.contains(&row.task_id);
                let appear_progress = appear.as_deref_mut().map_or(1.0, |tracker| {
                    tracker.progress(ui, AppearEntity::Task(row.task_id))
                });
                let spec = if selected {
                    AppearSpec::TASK_SELECTED
                } else {
                    AppearSpec::TASK_UNSELECTED
                };

                let slot_h = ui.key(("review_task", row.task_id), |ui| {
                    appear_reveal(ui, appear_progress, spec, |ui, _anim| {
                        let (_, row_resp) = ui.column().w_fill().children_with_response(|ui| {
                            render_review_task_row(
                                ui,
                                palette,
                                accent,
                                project,
                                row,
                                selected,
                                has_any_hierarchy,
                                is_subtask_collapsed,
                                model.now_local,
                                context_menu,
                                enhanced.as_deref_mut(),
                                &mut local_toggles,
                                actions,
                                enhanced_actions,
                            );
                            if !selected && vis_idx + 1 < total && !next_selected {
                                ui.row().w_fill().px(12).children(|ui| {
                                    ui.container(
                                        Style::default().w_fill().h(1).bg(palette.row_divider),
                                    );
                                });
                            } else if vis_idx + 1 < total {
                                ui.container(Style::default().w_fill().h(3));
                            }
                        });
                        let h = row_resp.rect().h;
                        (h, h)
                    })
                });
                if slot_h.is_finite() && slot_h > 10.0 {
                    if selected && (54.0..=360.0).contains(&slot_h) {
                        metrics.measured_selected_h = Some(slot_h);
                    } else if !selected && (24.0..=160.0).contains(&slot_h) {
                        metrics.measured_unselected_h = Some(slot_h);
                    }
                }
            }

            if slice.bottom_spacer_h > 0.0 {
                ui.container(Style::default().w_fill().h(slice.bottom_spacer_h));
            }
        });
    });

    if !has_external_tree {
        for tid in local_toggles {
            state.local_subtask_tree.toggle(tid);
        }
    }

    metrics
}

#[allow(clippy::too_many_arguments)]
fn render_review_task_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    project: &ReviewProjectItem,
    row: &ReviewTaskRow,
    selected: bool,
    show_hierarchy_gutter: bool,
    is_subtask_collapsed: bool,
    now_local: NaiveDateTime,
    context_menu: Option<&ContextMenuState>,
    mut enhanced: Option<&mut ReviewStageEnhancedCtx<'_>>,
    local_toggles: &mut Vec<Uuid>,
    actions: &mut Vec<ReviewUiAction>,
    enhanced_actions: &mut Vec<ReviewEnhancedAction>,
) {
    let is_closed = row.lifecycle_status.is_closed();
    let is_blocked = !is_closed && !row.is_available;
    let has_note = first_note_line(row.note.as_deref()).is_some();
    let indent_px = (row.depth.min(8) as f32) * 18.0;

    let is_enhanced = enhanced.is_some();
    let selected_task_ids = enhanced.as_deref().and_then(|e| e.selected_task_ids);
    let is_multi_selected = selected_task_ids.is_some_and(|set| {
        (set.len() >= 2 && set.contains(&row.task_id)) || (!selected && set.contains(&row.task_id))
    });
    let grace_entry: Option<&GraceEntry> = enhanced
        .as_deref()
        .and_then(|e| e.cleanup_grace)
        .and_then(|g| g.get(row.task_id));
    let expanded_notes_enabled = enhanced
        .as_deref()
        .is_some_and(|e| e.expanded_notes.is_some());
    let is_note_expanded = enhanced
        .as_deref()
        .and_then(|e| e.expanded_notes)
        .is_some_and(|notes| notes.is_expanded(row.task_id));
    let row_field_visibility = enhanced.as_deref().and_then(|e| e.row_field_visibility);
    let default_times = enhanced
        .as_deref()
        .map_or(DefaultTimes::FACTORY, |e| e.default_times);

    let multi_select_border =
        palette
            .toolbar_active_fg
            .alpha(if palette.is_dark { 0.45 } else { 0.32 });

    let mut row_action: Option<ReviewUiAction> = None;
    let mut interacted_control = false;

    if selected {
        let resolved_item: Option<TaskItemView> = enhanced
            .as_deref()
            .filter(|e| e.inline_edit.is_some())
            .map(|e| {
                e.task_items
                    .iter()
                    .find(|it| it.task.id == row.task_id)
                    .cloned()
                    .unwrap_or_else(|| {
                        row.fallback_task_item_view(
                            project.project_id,
                            &project.title,
                            e.tags,
                            e.due_soon_days,
                        )
                    })
            });

        // Handle `F2` in-place title editing when selected and no text editor is active (`OPT-24`).
        if grace_entry.is_none()
            && let Some(e) = enhanced.as_deref_mut()
            && let Some(ie) = e.inline_edit.as_deref_mut()
            && !ie.has_active_text_editor()
            && is_review_f2_pressed(ui)
        {
            for commit in ie.handle_f2_shortcut(row.task_id, row.title.clone()) {
                enhanced_actions.push(ReviewEnhancedAction::InlineCommit(commit));
            }
        }

        let row2_pl = if show_hierarchy_gutter { 52.0 } else { 32.0 };
        let note_extra_pl = if show_hierarchy_gutter { 20.0 } else { 0.0 };

        let (bubble_clicked, card_resp) = ui
            .column()
            .w_fill()
            .pl(14.0 + indent_px)
            .pr(14)
            .py(10)
            .gap(6)
            .bg(palette.selected_card_bg)
            .when(is_multi_selected, |s| s.border(1, multi_select_border))
            .rounded(10)
            .children_with_response(|ui| {
                let mut bubble = false;
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    if show_hierarchy_gutter {
                        let (chev_toggled, _) = render_subtask_disclosure_chevron_with_title(
                            ui,
                            row.task_id,
                            &row.title,
                            row.subtask_count > 0,
                            is_subtask_collapsed,
                            palette,
                        );
                        if chev_toggled {
                            interacted_control = true;
                            local_toggles.push(row.task_id);
                            enhanced_actions
                                .push(ReviewEnhancedAction::ToggleSubtaskCollapse(row.task_id));
                        }
                    }

                    if completion_circle_button_with_spec(
                        ui,
                        row.task_id,
                        &row.title,
                        row.status_circle_spec(),
                        palette,
                    )
                    .0
                    {
                        interacted_control = true;
                        row_action = Some(ReviewUiAction::ToggleTaskComplete(row.task_id));
                    }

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
                    } else if let (Some(e), Some(item_view)) =
                        (enhanced.as_deref_mut(), resolved_item.as_ref())
                        && let Some(ie) = e.inline_edit.as_deref_mut()
                    {
                        let title_res = render_inline_title_slot(
                            ui, palette, ie, item_view, is_closed, is_blocked,
                        );
                        for commit in title_res.commits {
                            enhanced_actions.push(ReviewEnhancedAction::InlineCommit(commit));
                        }
                        if title_res.editing || title_res.double_clicked {
                            interacted_control = true;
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

                    if row.subtask_count > 0
                        && render_subtask_progress_pill(
                            ui,
                            row.completed_subtask_count,
                            row.subtask_count,
                            is_subtask_collapsed,
                            palette,
                        )
                    {
                        interacted_control = true;
                        local_toggles.push(row.task_id);
                        enhanced_actions
                            .push(ReviewEnhancedAction::ToggleSubtaskCollapse(row.task_id));
                    }

                    if let Some(entry) = grace_entry {
                        let (grace_act, _) = render_grace_row_controls_with_palette(
                            ui, palette, entry, &row.title, true,
                        );
                        if matches!(grace_act, Some(CleanUpUiAction::RevertTask(_))) {
                            interacted_control = true;
                            enhanced_actions
                                .push(ReviewEnhancedAction::RevertGraceTask(row.task_id));
                        }
                    } else {
                        render_task_availability_pill(ui, palette, accent, row);
                    }

                    if expanded_notes_enabled {
                        let (note_toggled, _) = note_expand_toggle_button(
                            ui,
                            palette,
                            row.task_id,
                            has_note,
                            is_note_expanded,
                            true,
                            false,
                        );
                        if note_toggled {
                            interacted_control = true;
                            enhanced_actions
                                .push(ReviewEnhancedAction::ToggleExpandedNote(row.task_id));
                        }
                    } else if note_indicator_icon(ui, palette, has_note, true) {
                        bubble = true;
                    }

                    if review_flag_button(ui, palette, row) {
                        interacted_control = true;
                        row_action = Some(ReviewUiAction::ToggleTaskFlag(row.task_id));
                    }
                });

                // Row 2: Fluid Outline interactive metadata chips (when inline_edit is wired)
                // or legacy static metadata row.
                ui.flow()
                    .w_fill()
                    .pl(row2_pl)
                    .gap_x(10)
                    .gap_y(4)
                    .items_center()
                    .children(|ui| {
                        if let (Some(e), Some(item_view)) =
                            (enhanced.as_deref_mut(), resolved_item.as_ref())
                            && let Some(ie) = e.inline_edit.as_deref_mut()
                        {
                            let inline_ctx = InlineEditContext::new(
                                e.projects,
                                e.tags,
                                now_local,
                                e.due_soon_days,
                            );
                            let chips_res = render_inline_meta_chips(
                                ui,
                                palette,
                                ie,
                                item_view,
                                &inline_ctx,
                                row.urgency,
                            );
                            if chips_res.any_clicked {
                                interacted_control = true;
                            }
                            for commit in chips_res.commits {
                                enhanced_actions.push(ReviewEnhancedAction::InlineCommit(commit));
                            }
                            for planned_commit in ie.take_planned_commits() {
                                enhanced_actions.push(ReviewEnhancedAction::InlinePlannedCommit(
                                    planned_commit,
                                ));
                            }
                        } else {
                            if !row.tag_titles.is_empty() {
                                bubble |= meta_inline_item(
                                    ui,
                                    IconName::Tag,
                                    &row.tag_titles.join(" · "),
                                    palette.selected_meta_fg,
                                    false,
                                );
                            }
                            let ref_year = now_local.year();
                            if let Some(due) = &row.effective_due_at {
                                let label = format!(
                                    "截止 {}",
                                    format_compact_schedule_for_kind(
                                        due,
                                        ScheduleKind::Due,
                                        default_times,
                                        ref_year
                                    )
                                );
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
                            if let Some(planned) = &row.effective_planned_at {
                                let label = format!(
                                    "计划 {}",
                                    format_compact_schedule_for_kind(
                                        planned,
                                        ScheduleKind::Planned,
                                        default_times,
                                        ref_year
                                    )
                                );
                                bubble |= meta_inline_item(
                                    ui,
                                    IconName::Calendar,
                                    &label,
                                    palette.selected_meta_fg,
                                    false,
                                );
                            }
                            if let Some(defer) = &row.effective_defer_at {
                                let label = format!(
                                    "推迟 {}",
                                    format_compact_schedule_for_kind(
                                        defer,
                                        ScheduleKind::Defer,
                                        default_times,
                                        ref_year
                                    )
                                );
                                bubble |= meta_inline_item(
                                    ui,
                                    IconName::Clock,
                                    &label,
                                    palette.selected_meta_fg,
                                    false,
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
                    });

                // Row 3: Fluid Outline in-place multiline note editor or single-line preview
                let mut is_editing_note = false;
                if let (Some(e), Some(item_view)) =
                    (enhanced.as_deref_mut(), resolved_item.as_ref())
                    && let Some(ie) = e.inline_edit.as_deref_mut()
                {
                    let note_res =
                        ui.row().w_fill().pl(note_extra_pl).children(|ui| {
                            render_inline_note_slot(ui, palette, ie, item_view, false)
                        });
                    for commit in note_res.commits {
                        enhanced_actions.push(ReviewEnhancedAction::InlineCommit(commit));
                    }
                    is_editing_note = note_res.editing;
                    if note_res.editing || note_res.response.clicked() {
                        interacted_control = true;
                    }
                } else if let Some(preview) = first_note_line(row.note.as_deref()) {
                    ui.row().w_fill().pl(row2_pl).children(|ui| {
                        ui.text(preview)
                            .text_size(12)
                            .text_color(palette.selected_meta_fg)
                            .truncate();
                    });
                }

                // Row 3B: Clickable URL hyperlink capsules on selected card (`OPT-24` / `OPT-08`)
                if is_enhanced && !is_note_expanded {
                    let active_note_text = enhanced
                        .as_deref()
                        .and_then(|e| e.inline_edit.as_deref())
                        .and_then(|ie| ie.note_session())
                        .filter(|s| s.task_id == row.task_id)
                        .map(|s| s.draft.as_str())
                        .or(row.note.as_deref());
                    let note_urls = active_note_text.map(extract_note_urls).unwrap_or_default();
                    if !note_urls.is_empty() {
                        ui.row().w_fill().pl(row2_pl).children(|ui| {
                            let pills = render_note_link_pills_with_palette(
                                ui,
                                palette,
                                ("review_selected_note_links", row.task_id),
                                &note_urls,
                                true,
                                false,
                            );
                            if let Some(url) = pills.clicked_url {
                                interacted_control = true;
                                enhanced_actions.push(ReviewEnhancedAction::OpenNoteUrl(url));
                            }
                        });
                    }
                }

                // Row 4: Expanded multiline note reading card when toggled via note icon
                if is_note_expanded
                    && !is_editing_note
                    && let Some(note_text) = row.note.as_deref().filter(|s| !s.trim().is_empty())
                {
                    let card_res = render_inline_expanded_note_card_with_palette(
                        ui,
                        palette,
                        row.task_id,
                        note_text,
                        true,
                        note_extra_pl + DEFAULT_EXPANDED_NOTE_INDENT,
                        false,
                    );
                    if card_res.card_response.clicked() || card_res.action.is_some() {
                        interacted_control = true;
                    }
                    if let Some(note_act) = card_res.action {
                        match note_act {
                            ExpandedNoteCardAction::OpenUrl(url) => {
                                enhanced_actions.push(ReviewEnhancedAction::OpenNoteUrl(url));
                            }
                            ExpandedNoteCardAction::Collapse(tid) => {
                                enhanced_actions
                                    .push(ReviewEnhancedAction::ToggleExpandedNote(tid));
                            }
                            ExpandedNoteCardAction::EditNote(tid) => {
                                if let Some(e) = enhanced.as_deref_mut()
                                    && let Some(ie) = e.inline_edit.as_deref_mut()
                                {
                                    for commit in ie.begin_note_edit(tid, row.note.as_deref()) {
                                        enhanced_actions
                                            .push(ReviewEnhancedAction::InlineCommit(commit));
                                    }
                                }
                                enhanced_actions
                                    .push(ReviewEnhancedAction::ToggleExpandedNote(tid));
                            }
                        }
                    }
                }

                bubble
            });

        if let Some(cm) = context_menu
            && !interacted_control
            && let Some(anchor) = context_menu_trigger_point(ui, &card_resp, cm, false)
        {
            row_action = Some(ReviewUiAction::ContextMenuTask {
                task_id: row.task_id,
                anchor,
            });
        } else if row_action.is_none()
            && !interacted_control
            && (card_resp.clicked() || bubble_clicked)
        {
            if is_enhanced {
                let modifiers = ClickModifiers {
                    ctrl_or_cmd: ui.input().command,
                    shift: ui.input().shift,
                };
                enhanced_actions.push(ReviewEnhancedAction::SelectTaskWithModifiers {
                    task_id: row.task_id,
                    modifiers,
                });
            } else {
                row_action = Some(ReviewUiAction::SelectTask(row.task_id));
            }
        }
    } else {
        let grace_tint = grace_entry.map(|entry| {
            grace_row_style_with_palette(palette, entry.closed_status, false).row_tint
        });
        let multi_select_bg = is_multi_selected.then_some(palette.selected_card_bg);
        let row_bg = multi_select_bg.or(grace_tint);

        let (bubble_clicked, row_resp) = ui
            .column()
            .w_fill()
            .pl(14.0 + indent_px)
            .pr(14)
            .py(9)
            .rounded(8)
            .when_some(row_bg, |s, bg| s.bg(bg))
            .when(is_multi_selected, |s| s.border(1, multi_select_border))
            .when(!is_multi_selected, |s| s.hover(|h| h.bg(palette.row_hover)))
            .children_with_response(|ui| {
                let mut bubble = false;
                ui.row().w_fill().gap(8).items_center().children(|ui| {
                    if show_hierarchy_gutter {
                        let (chev_toggled, _) = render_subtask_disclosure_chevron_with_title(
                            ui,
                            row.task_id,
                            &row.title,
                            row.subtask_count > 0,
                            is_subtask_collapsed,
                            palette,
                        );
                        if chev_toggled {
                            interacted_control = true;
                            local_toggles.push(row.task_id);
                            enhanced_actions
                                .push(ReviewEnhancedAction::ToggleSubtaskCollapse(row.task_id));
                        }
                    }

                    if completion_circle_button_with_spec(
                        ui,
                        row.task_id,
                        &row.title,
                        row.status_circle_spec(),
                        palette,
                    )
                    .0
                    {
                        interacted_control = true;
                        row_action = Some(ReviewUiAction::ToggleTaskComplete(row.task_id));
                    }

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
                            .text_color(if is_closed || !row.is_available {
                                palette.text_muted
                            } else {
                                palette.text_primary
                            })
                            .w_fill()
                            .truncate();
                    }

                    if row.subtask_count > 0
                        && render_subtask_progress_pill(
                            ui,
                            row.completed_subtask_count,
                            row.subtask_count,
                            is_subtask_collapsed,
                            palette,
                        )
                    {
                        interacted_control = true;
                        local_toggles.push(row.task_id);
                        enhanced_actions
                            .push(ReviewEnhancedAction::ToggleSubtaskCollapse(row.task_id));
                    }

                    if let Some(entry) = grace_entry {
                        let (grace_act, _) = render_grace_row_controls_with_palette(
                            ui, palette, entry, &row.title, false,
                        );
                        if matches!(grace_act, Some(CleanUpUiAction::RevertTask(_))) {
                            interacted_control = true;
                            enhanced_actions
                                .push(ReviewEnhancedAction::RevertGraceTask(row.task_id));
                        }
                    } else {
                        render_task_availability_pill(ui, palette, accent, row);

                        if let Some(vis) = row_field_visibility {
                            if vis.show_tags && !row.tag_titles.is_empty() {
                                let label = if row.tag_titles.len() <= 2 {
                                    row.tag_titles.join(" · ")
                                } else {
                                    format!(
                                        "{} · {} +{}",
                                        row.tag_titles[0],
                                        row.tag_titles[1],
                                        row.tag_titles.len() - 2
                                    )
                                };
                                ui.row()
                                    .px(5)
                                    .py(1)
                                    .bg(palette.outline_badge_bg)
                                    .rounded(999)
                                    .children(|ui| {
                                        ui.text(&label)
                                            .text_size(10.5)
                                            .text_color(palette.text_secondary);
                                    });
                            }
                            if vis.show_estimated_minutes
                                && let Some(mins) = row.estimated_minutes
                            {
                                ui.text(format_duration_short(mins))
                                    .text_size(11)
                                    .text_color(palette.text_muted);
                            }
                            if vis.show_defer_date
                                && let Some(defer) = &row.effective_defer_at
                            {
                                ui.text(format!(
                                    "推迟 {}",
                                    format_compact_schedule_for_kind(
                                        defer,
                                        ScheduleKind::Defer,
                                        default_times,
                                        now_local.year()
                                    )
                                ))
                                .text_size(11)
                                .text_color(palette.text_muted);
                            }
                        }

                        if !is_closed && let Some(due) = &row.effective_due_at {
                            let formatted = format_compact_schedule_for_kind(
                                due,
                                ScheduleKind::Due,
                                default_times,
                                now_local.year(),
                            );
                            let color = match row.urgency {
                                TaskUrgency::Overdue => palette.overdue,
                                TaskUrgency::DueSoon => palette.due_soon,
                                TaskUrgency::None => palette.text_muted,
                            };
                            ui.text(&formatted)
                                .text_size(12)
                                .when(row.urgency != TaskUrgency::None, |t| t.font_semibold())
                                .text_color(color);
                        }
                    }

                    if !row.flagged && row.inherited_flagged {
                        bubble |=
                            inherited_flag_chip(ui, palette, false, row.flag_inheritance_source);
                    }
                    if has_note {
                        if expanded_notes_enabled {
                            let (note_toggled, _) = note_expand_toggle_button(
                                ui,
                                palette,
                                row.task_id,
                                true,
                                is_note_expanded,
                                false,
                                false,
                            );
                            if note_toggled {
                                interacted_control = true;
                                enhanced_actions
                                    .push(ReviewEnhancedAction::ToggleExpandedNote(row.task_id));
                            }
                        } else if note_indicator_icon(ui, palette, true, false) {
                            bubble = true;
                        }
                    }
                    if review_flag_button(ui, palette, row) {
                        interacted_control = true;
                        row_action = Some(ReviewUiAction::ToggleTaskFlag(row.task_id));
                    }
                });

                // Inline expanded multiline note reading card on unselected row (`OPT-24` / `OPT-08`)
                if is_note_expanded
                    && let Some(note_text) = row.note.as_deref().filter(|s| !s.trim().is_empty())
                {
                    let card_res = render_inline_expanded_note_card_with_palette(
                        ui,
                        palette,
                        row.task_id,
                        note_text,
                        false,
                        if show_hierarchy_gutter {
                            DEFAULT_EXPANDED_NOTE_INDENT + 20.0
                        } else {
                            DEFAULT_EXPANDED_NOTE_INDENT
                        },
                        false,
                    );
                    if card_res.card_response.clicked() || card_res.action.is_some() {
                        interacted_control = true;
                    }
                    if let Some(note_act) = card_res.action {
                        match note_act {
                            ExpandedNoteCardAction::OpenUrl(url) => {
                                enhanced_actions.push(ReviewEnhancedAction::OpenNoteUrl(url));
                            }
                            ExpandedNoteCardAction::Collapse(tid) => {
                                enhanced_actions
                                    .push(ReviewEnhancedAction::ToggleExpandedNote(tid));
                            }
                            ExpandedNoteCardAction::EditNote(tid) => {
                                if let Some(e) = enhanced
                                    && let Some(ie) = e.inline_edit.as_deref_mut()
                                {
                                    for commit in ie.begin_note_edit(tid, row.note.as_deref()) {
                                        enhanced_actions
                                            .push(ReviewEnhancedAction::InlineCommit(commit));
                                    }
                                }
                                enhanced_actions.push(
                                    ReviewEnhancedAction::SelectTaskWithModifiers {
                                        task_id: tid,
                                        modifiers: ClickModifiers::plain(),
                                    },
                                );
                                enhanced_actions
                                    .push(ReviewEnhancedAction::ToggleExpandedNote(tid));
                            }
                        }
                    }
                }

                bubble
            });

        if row_resp.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        if let Some(cm) = context_menu
            && !interacted_control
            && let Some(anchor) = context_menu_trigger_point(ui, &row_resp, cm, false)
        {
            row_action = Some(ReviewUiAction::ContextMenuTask {
                task_id: row.task_id,
                anchor,
            });
        } else if row_action.is_none()
            && !interacted_control
            && (row_resp.clicked() || bubble_clicked)
        {
            if is_enhanced {
                let modifiers = ClickModifiers {
                    ctrl_or_cmd: ui.input().command,
                    shift: ui.input().shift,
                };
                enhanced_actions.push(ReviewEnhancedAction::SelectTaskWithModifiers {
                    task_id: row.task_id,
                    modifiers,
                });
            } else {
                row_action = Some(ReviewUiAction::SelectTask(row.task_id));
            }
        }
    }

    if let Some(action) = row_action {
        actions.push(action);
    }
}

fn render_task_availability_pill(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    row: &ReviewTaskRow,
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
    } else if !row.is_available {
        ui.row()
            .px(6)
            .py(1)
            .bg(palette.outline_badge_bg)
            .rounded(999)
            .children(|ui| {
                ui.text("受阻塞")
                    .text_size(10)
                    .text_color(palette.text_muted);
            });
    }
}

fn review_flag_button(ui: &mut Ui<'_>, palette: &Palette, row: &ReviewTaskRow) -> bool {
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
            }
            if row.flagged {
                paint_solid_flag(p, Rect::new(3.5, 3.5, 17.0, 17.0), palette.flag_active);
            } else if row.inherited_flagged {
                p.icon(
                    IconName::Flag,
                    Rect::new(4.5, 4.5, 15.0, 15.0),
                    if hovered {
                        palette.flag_active
                    } else {
                        palette.flag_inherited
                    },
                );
            } else {
                p.icon(
                    IconName::Flag,
                    Rect::new(4.5, 4.5, 15.0, 15.0),
                    if hovered {
                        palette.flag_active
                    } else {
                        palette.flag_inactive
                    },
                );
            }
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

fn parse_custom_interval_days(raw: &str) -> Result<u32, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Err("请输入大于 0 的检查周期天数。".to_string());
    }
    let parsed: u32 = trimmed
        .parse()
        .map_err(|_| "检查周期必须为正整数（天数）。".to_string())?;
    if parsed == 0 || parsed > MAX_REVIEW_INTERVAL_DAYS {
        return Err(format!(
            "检查周期需在 1 ~ {MAX_REVIEW_INTERVAL_DAYS} 天之间。"
        ));
    }
    Ok(parsed)
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;

    use chrono::{Duration, NaiveDate};
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Key, Locale, Offscreen, Style, Theme, Ui};
    use fovea_core::{
        CreateProjectInput, CreateTaskInput, ProjectStatus, ProjectType, Storage,
        TaskLifecycleStatus, TaskUrgency, TaskViewFilter, UtcTimestamp, normalize_due_at,
    };
    use uuid::Uuid;

    use super::{
        CleanUpGraceState, ClickModifiers, ExpandedNotesState, GraceEntry, InlineEditCommit,
        InlineOutlineState, NextReviewQuickOffset, ReviewEnhancedAction, ReviewOutlineMode,
        ReviewProjectItem, ReviewStageEnhancedCtx, ReviewTaskRow, ReviewUiAction, ReviewUiModel,
        ReviewUiState, RowFieldVisibility, SubtaskTreeState, compute_next_review_quick_date,
        filter_visible_review_task_indices, parse_next_review_date_input, render_review_outline,
        render_review_stage, render_review_stage_enhanced,
    };

    struct ReviewHarness {
        model: ReviewUiModel,
        state: ReviewUiState,
        actions: Vec<ReviewUiAction>,
    }

    impl App for ReviewHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.row().fill().children(|ui| {
                let outline_actions = render_review_outline(ui, &self.model, 240.0);
                self.actions.extend(outline_actions);
                ui.container(Style::default().w(1).h_fill());
                let stage_actions = render_review_stage(ui, &self.model, &mut self.state);
                self.actions.extend(stage_actions);
            });
        }
    }

    fn headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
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
        harness: &mut ReviewHarness,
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

    #[allow(clippy::too_many_arguments)]
    fn sample_project(
        title: &str,
        status: ProjectStatus,
        project_type: ProjectType,
        interval_days: u32,
        next_review_date: NaiveDate,
        is_due: bool,
        remaining: usize,
        available_next: usize,
    ) -> ReviewProjectItem {
        ReviewProjectItem {
            project_id: Uuid::new_v4(),
            title: title.to_string(),
            note: Some("每周核查关键里程碑与阻塞项".to_string()),
            folder_path: vec!["工作".to_string(), "Q4 冲刺".to_string()],
            status,
            project_type,
            flagged: false,
            last_reviewed_at: Some(UtcTimestamp::parse("2026-11-27T08:00:00.000Z").unwrap()),
            review_interval_days: interval_days,
            next_review_date,
            has_explicit_next_review: false,
            is_due,
            remaining_task_count: remaining,
            available_next_count: available_next,
        }
    }

    fn sample_task(title: &str, is_available: bool, is_next_action: bool) -> ReviewTaskRow {
        ReviewTaskRow {
            task_id: Uuid::new_v4(),
            title: title.to_string(),
            note: Some("确认接口文档已更新".to_string()),
            tag_titles: vec!["电脑".to_string()],
            effective_due_at: Some(normalize_due_at("2026-12-06").unwrap()),
            effective_planned_at: None,
            effective_defer_at: None,
            estimated_minutes: Some(25),
            lifecycle_status: TaskLifecycleStatus::Active,
            flagged: false,
            inherited_flagged: false,
            flag_inheritance_source: None,
            urgency: TaskUrgency::DueSoon,
            is_available,
            is_next_action,
            is_repeating: false,
            is_action_group: false,
            parent_task_id: None,
            depth: 0,
            subtask_count: 0,
            completed_subtask_count: 0,
        }
    }

    #[test]
    fn sorts_review_queue_formats_due_labels_and_advances_after_mark_reviewed() {
        let today = sample_today();
        let overdue_p = sample_project(
            "桌面端发布",
            ProjectStatus::Active,
            ProjectType::Sequential,
            7,
            today - Duration::days(3),
            true,
            4,
            1,
        );
        let today_p = sample_project(
            "论文实验整理",
            ProjectStatus::Active,
            ProjectType::Parallel,
            14,
            today,
            true,
            2,
            0,
        );
        let future_p = sample_project(
            "年度阅读书单",
            ProjectStatus::OnHold,
            ProjectType::SingleActions,
            30,
            today + Duration::days(5),
            false,
            8,
            0,
        );

        assert_eq!(overdue_p.due_status_label(today), "已超期 3 天");
        assert_eq!(today_p.due_status_label(today), "今日待检查");
        assert_eq!(future_p.due_status_label(today), "5 天后");
        assert!(today_p.needs_next_action_warning());
        assert!(!overdue_p.needs_next_action_warning());
        assert!(!future_p.needs_next_action_warning());

        let overdue_id = overdue_p.project_id;
        let today_id = today_p.project_id;
        let model = ReviewUiModel {
            today,
            now_local: today.and_hms_opt(10, 0, 0).unwrap(),
            outline_mode: ReviewOutlineMode::DueOnly,
            projects: vec![future_p, today_p, overdue_p],
            selected_project_id: Some(overdue_id),
            selected_project_tasks: Vec::new(),
            selected_task_id: None,
        };

        let visible = model.visible_outline_projects();
        assert_eq!(visible.len(), 2);
        assert_eq!(visible[0].project_id, overdue_id);
        assert_eq!(visible[1].project_id, today_id);
        assert_eq!(model.next_due_project_after(overdue_id), Some(today_id));
        assert_eq!(model.next_due_project_after(today_id), Some(overdue_id));
    }

    #[test]
    fn headless_toggles_outline_mode_and_selects_project() {
        let today = sample_today();
        let p_due = sample_project(
            "上线前检查清单",
            ProjectStatus::Active,
            ProjectType::Sequential,
            7,
            today,
            true,
            3,
            1,
        );
        let p_future = sample_project(
            "季度复盘归档",
            ProjectStatus::Active,
            ProjectType::Parallel,
            14,
            today + Duration::days(6),
            false,
            5,
            2,
        );
        let p_due_id = p_due.project_id;
        let p_future_id = p_future.project_id;

        let mut harness = ReviewHarness {
            model: ReviewUiModel {
                today,
                now_local: today.and_hms_opt(10, 0, 0).unwrap(),
                outline_mode: ReviewOutlineMode::DueOnly,
                projects: vec![p_due, p_future],
                selected_project_id: Some(p_due_id),
                selected_project_tasks: Vec::new(),
                selected_task_id: None,
            },
            state: ReviewUiState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1080.0, 720.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert!(has_text(&ctx, "上线前检查清单"));
        assert!(!has_text(&ctx, "季度复盘归档"));
        assert!(has_text(&ctx, "待检查队列：第 1 / 1 个项目"));

        // Click "全部计划" mode toggle button
        let all_btn =
            find_node_bounds(&ctx, Role::Button, "检查队列模式：全部计划").expect("all mode pill");
        click_bounds(&mut ctx, &mut target, &mut harness, all_btn);
        assert!(harness.actions.contains(&ReviewUiAction::ToggleOutlineMode));

        // Switch mode to AllReviewable and click the future project row
        harness.model.outline_mode = ReviewOutlineMode::AllReviewable;
        harness.actions.clear();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "季度复盘归档"));
        assert!(has_text(&ctx, "6 天后"));

        let future_row = find_text_bounds(&ctx, "季度复盘归档").expect("future project row");
        click_bounds(&mut ctx, &mut target, &mut harness, future_row);
        assert!(
            harness
                .actions
                .contains(&ReviewUiAction::SelectProject(p_future_id))
        );
    }

    #[test]
    fn headless_shows_zero_next_action_warning_and_allows_setting_project_on_hold() {
        let today = sample_today();
        let stalled = sample_project(
            "无下一步阻塞项目",
            ProjectStatus::Active,
            ProjectType::Sequential,
            7,
            today - Duration::days(2),
            true,
            2,
            0,
        );
        let project_id = stalled.project_id;

        let mut harness = ReviewHarness {
            model: ReviewUiModel {
                today,
                now_local: today.and_hms_opt(10, 0, 0).unwrap(),
                outline_mode: ReviewOutlineMode::DueOnly,
                projects: vec![stalled],
                selected_project_id: Some(project_id),
                selected_project_tasks: vec![sample_task("等待外部审批", false, false)],
                selected_task_id: None,
            },
            state: ReviewUiState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1080.0, 720.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert!(has_text(
            &ctx,
            "此活跃项目当前没有可执行的下一步行动，建议添加具体下一步或将项目设为搁置"
        ));
        assert!(has_text(&ctx, "受阻塞"));

        // Click "设为搁置" directly inside the warning banner
        let hold_btn = find_node_bounds(&ctx, Role::Button, "将无下一步项目设为搁置")
            .expect("warning banner on-hold button");
        click_bounds(&mut ctx, &mut target, &mut harness, hold_btn);
        assert!(harness.actions.contains(&ReviewUiAction::SetProjectStatus {
            project_id,
            status: ProjectStatus::OnHold,
        }));

        // Once switched to OnHold, warning banner disappears
        harness.model.projects[0].status = ProjectStatus::OnHold;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(!has_text(&ctx, "此活跃项目当前没有可执行的下一步行动"));
    }

    #[test]
    fn headless_changes_review_interval_via_preset_and_custom_days_and_marks_reviewed() {
        let today = sample_today();
        let project = sample_project(
            "年度产品路线图",
            ProjectStatus::Active,
            ProjectType::Parallel,
            7,
            today,
            true,
            3,
            1,
        );
        let project_id = project.project_id;

        let mut harness = ReviewHarness {
            model: ReviewUiModel {
                today,
                now_local: today.and_hms_opt(14, 0, 0).unwrap(),
                outline_mode: ReviewOutlineMode::DueOnly,
                projects: vec![project],
                selected_project_id: Some(project_id),
                selected_project_tasks: vec![sample_task("撰写 Q1 目标草案", true, true)],
                selected_task_id: None,
            },
            state: ReviewUiState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 760.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // 1. Click "每 2 周" preset -> SetReviewInterval { days: 14 }
        let two_weeks_btn =
            find_node_bounds(&ctx, Role::Button, "检查周期：每 2 周").expect("2-week preset");
        click_bounds(&mut ctx, &mut target, &mut harness, two_weeks_btn);
        assert!(
            harness
                .actions
                .contains(&ReviewUiAction::SetReviewInterval {
                    project_id,
                    days: 14,
                })
        );

        // 2. Apply custom review interval (21 days)
        harness.actions.clear();
        harness.state.custom_interval_draft = "21".to_string();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let apply_btn = find_node_bounds(&ctx, Role::Button, "应用自定义检查周期")
            .expect("apply custom interval button");
        click_bounds(&mut ctx, &mut target, &mut harness, apply_btn);
        assert!(
            harness
                .actions
                .contains(&ReviewUiAction::SetReviewInterval {
                    project_id,
                    days: 21,
                })
        );

        // 3. Click primary "✓ 标记已检查" button -> MarkReviewed(project_id)
        harness.actions.clear();
        let mark_btn =
            find_node_bounds(&ctx, Role::Button, "标记已检查").expect("mark reviewed button");
        click_bounds(&mut ctx, &mut target, &mut harness, mark_btn);
        assert!(
            harness
                .actions
                .contains(&ReviewUiAction::MarkReviewed(project_id))
        );
    }

    #[test]
    fn headless_inline_creates_next_action_and_handles_task_row_interactions() {
        let today = sample_today();
        let project = sample_project(
            "核心渲染重构",
            ProjectStatus::Active,
            ProjectType::Sequential,
            7,
            today,
            true,
            1,
            1,
        );
        let project_id = project.project_id;
        let task = sample_task("补全基准测试套件", true, true);
        let task_id = task.task_id;

        let mut harness = ReviewHarness {
            model: ReviewUiModel {
                today,
                now_local: today.and_hms_opt(15, 0, 0).unwrap(),
                outline_mode: ReviewOutlineMode::DueOnly,
                projects: vec![project],
                selected_project_id: Some(project_id),
                selected_project_tasks: vec![task],
                selected_task_id: None,
            },
            state: ReviewUiState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 760.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Focus inline "+ 为此项目添加下一步动作…" input, type title, press Enter
        let input_bounds = find_node_bounds(&ctx, Role::TextInput, "为此项目添加下一步动作")
            .expect("inline next action input");
        click_bounds(&mut ctx, &mut target, &mut harness, input_bounds);
        ctx.input.text = "梳理字体缓存命中率".to_string();
        ctx.input.keys.push(Key::Enter);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(
            harness
                .actions
                .contains(&ReviewUiAction::CreateNextActionInProject {
                    project_id,
                    title: "梳理字体缓存命中率".to_string(),
                })
        );
        assert!(harness.state.new_action_draft.is_empty());

        // Click task completion circle & flag button
        harness.actions.clear();
        let check_bounds = find_node_bounds(&ctx, Role::CheckBox, "完成状态：补全基准测试套件")
            .expect("task completion checkbox");
        click_bounds(&mut ctx, &mut target, &mut harness, check_bounds);
        assert!(
            harness
                .actions
                .contains(&ReviewUiAction::ToggleTaskComplete(task_id))
        );

        harness.actions.clear();
        let flag_bounds = find_node_bounds(&ctx, Role::Button, "切换旗标：补全基准测试套件")
            .expect("task flag button");
        click_bounds(&mut ctx, &mut target, &mut harness, flag_bounds);
        assert!(
            harness
                .actions
                .contains(&ReviewUiAction::ToggleTaskFlag(task_id))
        );

        // Click task title -> SelectTask(task_id)
        harness.actions.clear();
        let title_bounds = find_text_bounds(&ctx, "补全基准测试套件").expect("task title bounds");
        click_bounds(&mut ctx, &mut target, &mut harness, title_bounds);
        assert!(
            harness
                .actions
                .contains(&ReviewUiAction::SelectTask(task_id))
        );
    }

    #[test]
    fn headless_renders_all_reviewed_celebration_in_light_and_dark_themes() {
        let today = sample_today();
        let future_p = sample_project(
            "下周才需检查的项目",
            ProjectStatus::Active,
            ProjectType::Parallel,
            7,
            today + Duration::days(7),
            false,
            2,
            1,
        );

        for theme in [Theme::light(), Theme::dark()] {
            let mut harness = ReviewHarness {
                model: ReviewUiModel {
                    today,
                    now_local: today.and_hms_opt(16, 0, 0).unwrap(),
                    outline_mode: ReviewOutlineMode::DueOnly,
                    projects: vec![future_p.clone()],
                    selected_project_id: None,
                    selected_project_tasks: Vec::new(),
                    selected_task_id: None,
                },
                state: ReviewUiState::default(),
                actions: Vec::new(),
            };
            let mut ctx = headless_context(theme);
            let mut target = Offscreen::new(1020.0, 680.0, 1.0).unwrap();
            assert!(ctx.frame(&mut target, &mut harness).drawn);
            assert!(has_text(&ctx, "所有项目均已按期检查完毕 ☕"));

            // Clicking stage CTA switches outline mode to AllReviewable
            let switch_btn = find_node_bounds(&ctx, Role::Button, "主舞台切换至全部检查计划")
                .expect("switch to all reviewable button");
            click_bounds(&mut ctx, &mut target, &mut harness, switch_btn);
            assert!(harness.actions.contains(&ReviewUiAction::ToggleOutlineMode));
        }
    }

    #[test]
    fn rejects_zero_or_non_numeric_custom_review_interval_without_emitting_action() {
        let today = sample_today();
        let project = sample_project(
            "校验周期项目",
            ProjectStatus::Active,
            ProjectType::Parallel,
            7,
            today,
            true,
            1,
            1,
        );
        let project_id = project.project_id;

        let mut harness = ReviewHarness {
            model: ReviewUiModel {
                today,
                now_local: today.and_hms_opt(12, 0, 0).unwrap(),
                outline_mode: ReviewOutlineMode::DueOnly,
                projects: vec![project],
                selected_project_id: Some(project_id),
                selected_project_tasks: Vec::new(),
                selected_task_id: None,
            },
            state: ReviewUiState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 760.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        harness.state.custom_interval_draft = "0".to_string();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let apply_btn = find_node_bounds(&ctx, Role::Button, "应用自定义检查周期")
            .expect("apply custom interval button");
        click_bounds(&mut ctx, &mut target, &mut harness, apply_btn);
        assert!(harness.actions.is_empty());
        assert!(harness.state.custom_interval_error.is_some());
    }

    #[test]
    fn headless_switches_project_status_and_renders_selected_task_card_from_core_item() {
        let today = sample_today();
        let now = today.and_hms_opt(12, 0, 0).unwrap();

        let mut storage = fovea_core::Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(fovea_core::CreateProjectInput {
                title: "核心库直连检查项目".to_string(),
                ..fovea_core::CreateProjectInput::default()
            })
            .unwrap();
        let created = storage
            .create_task(fovea_core::CreateTaskInput {
                title: "核对版本发布说明".to_string(),
                project_id: Some(proj.id),
                note: Some("检查版本号与更新日志".to_string()),
                ..fovea_core::CreateTaskInput::default()
            })
            .unwrap();
        let items = storage.list_project_tasks(proj.id, false).unwrap();
        let hydrated = items
            .iter()
            .find(|item| item.task.id == created.id)
            .expect("hydrated project task");
        let task_row = ReviewTaskRow::from_task_item(hydrated, true, true, now, 2);

        let review_proj = sample_project(
            "核心库直连检查项目",
            ProjectStatus::Active,
            ProjectType::Parallel,
            7,
            today,
            true,
            1,
            1,
        );
        let project_id = review_proj.project_id;

        let mut harness = ReviewHarness {
            model: ReviewUiModel {
                today,
                now_local: now,
                outline_mode: ReviewOutlineMode::DueOnly,
                projects: vec![review_proj],
                selected_project_id: Some(project_id),
                selected_project_tasks: vec![task_row],
                selected_task_id: Some(created.id),
            },
            state: ReviewUiState::default(),
            actions: Vec::new(),
        };
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 760.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Selected blue card displays note preview and next-action badge
        assert!(has_text(&ctx, "检查版本号与更新日志"));
        assert!(has_text(&ctx, "下一步"));

        // Click "已完成" in the review summary status bar
        let done_btn = find_node_bounds(&ctx, Role::Button, "检查项目状态：已完成")
            .expect("completed status segment");
        click_bounds(&mut ctx, &mut target, &mut harness, done_btn);
        assert!(harness.actions.contains(&ReviewUiAction::SetProjectStatus {
            project_id,
            status: ProjectStatus::Completed,
        }));
    }

    #[test]
    fn formats_last_reviewed_at_in_target_timezone_instead_of_utc() {
        use chrono::{FixedOffset, Local};

        let today = sample_today();
        let mut project = sample_project(
            "跨时区检查项目",
            ProjectStatus::Active,
            ProjectType::Parallel,
            7,
            today + Duration::days(4),
            false,
            1,
            1,
        );
        // 2026-11-30T18:00:00Z is 2026-12-01 02:00:00 in Asia/Shanghai (UTC+8).
        project.last_reviewed_at = Some(UtcTimestamp::parse("2026-11-30T18:00:00Z").unwrap());
        let shanghai = FixedOffset::east_opt(8 * 3600).unwrap();
        let new_york = FixedOffset::west_opt(5 * 3600).unwrap();

        assert_eq!(project.last_reviewed_label_in_tz(&shanghai), "2026-12-01");
        assert_eq!(project.last_reviewed_label_in_tz(&new_york), "2026-11-30");
        assert_eq!(
            project.last_reviewed_label(),
            project.last_reviewed_label_in_tz(&Local)
        );

        // 2026-12-01T02:00:00Z is 2026-11-30 21:00:00 in UTC-5.
        project.last_reviewed_at = Some(UtcTimestamp::parse("2026-12-01T02:00:00Z").unwrap());
        assert_eq!(project.last_reviewed_label_in_tz(&new_york), "2026-11-30");
        assert_eq!(project.last_reviewed_label_in_tz(&shanghai), "2026-12-01");

        project.last_reviewed_at = None;
        assert_eq!(project.last_reviewed_label_in_tz(&shanghai), "从未检查");
        assert_eq!(project.last_reviewed_label(), "从未检查");
    }

    #[test]
    fn headless_disabled_review_cadence_hides_default_interval_and_due_badges() {
        let today = sample_today();
        let disabled_id = Uuid::new_v4();
        let disabled_project = ReviewProjectItem::with_optional_cadence(
            disabled_id,
            "关闭周期的长期参考项目".to_string(),
            None,
            vec!["参考".to_string()],
            ProjectStatus::Active,
            ProjectType::SingleActions,
            false,
            Some(UtcTimestamp::parse("2026-11-20T09:00:00Z").unwrap()),
            None,
            None,
            true, // intentionally passed true to verify disabled cadence forces is_due = false
            2,
            1,
            today,
        );
        assert!(!disabled_project.has_review_cadence());
        assert!(!disabled_project.is_effectively_due());
        assert_eq!(disabled_project.effective_next_review_date(), None);
        assert_eq!(disabled_project.due_status_label(today), "未开启检查");
        assert_eq!(disabled_project.overdue_days(today), 0);

        let mut harness = ReviewHarness {
            model: ReviewUiModel {
                today,
                now_local: today.and_hms_opt(11, 0, 0).unwrap(),
                outline_mode: ReviewOutlineMode::AllReviewable,
                projects: vec![disabled_project],
                selected_project_id: Some(disabled_id),
                selected_project_tasks: vec![sample_task("整理归档资料", true, true)],
                selected_task_id: None,
            },
            state: ReviewUiState::default(),
            actions: Vec::new(),
        };
        assert!(harness.model.due_projects().is_empty());
        assert_eq!(harness.model.visible_outline_projects().len(), 1);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 760.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert!(has_text(&ctx, "未开启检查"));
        assert!(has_text(&ctx, "未设置检查周期"));
        assert!(has_text(&ctx, "无下次检查计划"));
        assert!(!has_text(&ctx, "每 7 天"));
        assert!(!has_text(&ctx, "每 0 天"));
        assert!(!has_text(&ctx, "今日待检查"));
        assert!(!has_text(&ctx, "已超期"));
        assert!(harness.state.custom_interval_draft.is_empty());

        // User can still enable a weekly review cadence via the preset pill
        let week_btn =
            find_node_bounds(&ctx, Role::Button, "检查周期：每 1 周").expect("weekly preset");
        click_bounds(&mut ctx, &mut target, &mut harness, week_btn);
        assert!(
            harness
                .actions
                .contains(&ReviewUiAction::SetReviewInterval {
                    project_id: disabled_id,
                    days: 7,
                })
        );

        // And can still manually mark the project reviewed
        harness.actions.clear();
        let mark_btn =
            find_node_bounds(&ctx, Role::Button, "标记已检查").expect("mark reviewed button");
        click_bounds(&mut ctx, &mut target, &mut harness, mark_btn);
        assert!(
            harness
                .actions
                .contains(&ReviewUiAction::MarkReviewed(disabled_id))
        );
    }

    #[test]
    fn headless_virtualizes_5000_review_tasks_with_strict_a11y_bound_and_scroll_click() {
        let today = sample_today();
        let huge_proj = sample_project(
            "超大规模 5000 任务待检项目",
            ProjectStatus::Active,
            ProjectType::Parallel,
            7,
            today,
            true,
            5_000,
            5_000,
        );
        let huge_proj_id = huge_proj.project_id;
        let other_proj = sample_project(
            "切换测试项目 B",
            ProjectStatus::Active,
            ProjectType::Sequential,
            7,
            today,
            true,
            20,
            1,
        );
        let other_proj_id = other_proj.project_id;

        let tasks: Vec<ReviewTaskRow> = (0..5_000usize)
            .map(|i| ReviewTaskRow {
                task_id: Uuid::new_v4(),
                title: format!("检查清单大规模任务 #{i:04}"),
                note: None,
                tag_titles: Vec::new(),
                effective_due_at: None,
                effective_planned_at: None,
                effective_defer_at: None,
                estimated_minutes: None,
                lifecycle_status: TaskLifecycleStatus::Active,
                flagged: false,
                inherited_flagged: false,
                flag_inheritance_source: None,
                urgency: TaskUrgency::None,
                is_available: true,
                is_next_action: i == 0,
                is_repeating: false,
                is_action_group: false,
                parent_task_id: None,
                depth: 0,
                subtask_count: 0,
                completed_subtask_count: 0,
            })
            .collect();

        let mut harness = ReviewHarness {
            model: ReviewUiModel {
                today,
                now_local: today.and_hms_opt(10, 0, 0).unwrap(),
                outline_mode: ReviewOutlineMode::DueOnly,
                projects: vec![huge_proj, other_proj],
                selected_project_id: Some(huge_proj_id),
                selected_project_tasks: tasks,
                selected_task_id: None,
            },
            state: ReviewUiState::default(),
            actions: Vec::new(),
        };

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 760.0, 1.0).unwrap();

        // Settle initial viewport & row height measurement over 2 frames.
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert_eq!(harness.state.last_total_tasks(), 5_000);
        assert!(
            harness.state.last_rendered_tasks() <= 35,
            "virtualized task window must stay tightly bounded, rendered {}",
            harness.state.last_rendered_tasks()
        );
        let initial_nodes = ctx.accessibility().nodes.len();
        assert!(
            initial_nodes < 350,
            "AccessKit node count for 5,000 review tasks must stay < 350, got {initial_nodes}"
        );
        assert!(has_text(&ctx, "检查清单大规模任务 #0000"));
        assert!(!has_text(&ctx, "检查清单大规模任务 #0500"));

        // Wheel-scroll downward inside the review stage viewport to reveal a far-down slice.
        let vp = harness.state.viewport_rect();
        assert!(vp.h > 200.0, "expected measured stage viewport, got {vp:?}");
        ctx.input.pointer = Some((vp.x + vp.w * 0.5, vp.y + vp.h * 0.5));
        ctx.input.scroll = 4_500.0;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        ctx.input.scroll = 0.0;
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let scrolled_range = harness.state.last_rendered_range();
        assert!(
            scrolled_range.start > 50,
            "wheel scroll should advance virtualized task window past row 50, got {scrolled_range:?}"
        );
        let scrolled_nodes = ctx.accessibility().nodes.len();
        assert!(
            scrolled_nodes < 350,
            "AccessKit node count after wheel scroll must stay < 350, got {scrolled_nodes}"
        );

        // Pick a task safely inside the visible scrolled viewport and click its completion box.
        let mid_idx = (scrolled_range.start + scrolled_range.end) / 2;
        let revealed_task_id = harness.model.selected_project_tasks[mid_idx].task_id;
        let revealed_title = harness.model.selected_project_tasks[mid_idx].title.clone();
        assert!(
            has_text(&ctx, &revealed_title),
            "expected revealed task '{revealed_title}' in accessibility tree"
        );
        let checkbox_label = format!("完成状态：{revealed_title}");
        let check_bounds = find_node_bounds(&ctx, Role::CheckBox, &checkbox_label)
            .expect("revealed scrolled task completion checkbox");
        assert!(
            check_bounds.y0 >= vp.y as f64 && check_bounds.y1 <= (vp.y + vp.h) as f64,
            "target checkbox {check_bounds:?} should lie inside viewport {vp:?}"
        );
        harness.actions.clear();
        click_bounds(&mut ctx, &mut target, &mut harness, check_bounds);
        assert!(
            harness
                .actions
                .contains(&ReviewUiAction::ToggleTaskComplete(revealed_task_id))
        );

        // Switching to another project must automatically reset scroll back to the top.
        harness.model.selected_project_id = Some(other_proj_id);
        harness.model.selected_project_tasks = (0..20usize)
            .map(|i| sample_task(&format!("项目 B 动作 #{i:02}"), true, i == 0))
            .collect();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert_eq!(harness.state.last_rendered_range().start, 0);
        assert!(
            harness.state.last_scroll_y() <= 1.0,
            "project switch should reset scroll offset to 0, got {}",
            harness.state.last_scroll_y()
        );
        assert!(has_text(&ctx, "项目 B 动作 #00"));
    }

    // -----------------------------------------------------------------------
    // OPT-23 / OPT-24 / OPT-25 / OPT-29 Enhanced Review Workbench Tests
    // -----------------------------------------------------------------------

    struct EnhancedReviewHarness {
        model: ReviewUiModel,
        state: ReviewUiState,
        selected_task_ids: HashSet<Uuid>,
        cleanup_grace: CleanUpGraceState,
        inline_edit: InlineOutlineState,
        projects: Vec<fovea_core::ProjectSummary>,
        tags: Vec<fovea_core::TagSummary>,
        task_items: Vec<fovea_core::TaskItemView>,
        expanded_notes: ExpandedNotesState,
        row_field_visibility: Option<RowFieldVisibility>,
        subtask_tree: SubtaskTreeState,
        actions: Vec<ReviewUiAction>,
        enhanced_actions: Vec<ReviewEnhancedAction>,
    }

    impl EnhancedReviewHarness {
        fn new(model: ReviewUiModel) -> Self {
            Self {
                model,
                state: ReviewUiState::default(),
                selected_task_ids: HashSet::new(),
                cleanup_grace: CleanUpGraceState::default(),
                inline_edit: InlineOutlineState::new(),
                projects: Vec::new(),
                tags: Vec::new(),
                task_items: Vec::new(),
                expanded_notes: ExpandedNotesState::new(),
                row_field_visibility: None,
                subtask_tree: SubtaskTreeState::new(),
                actions: Vec::new(),
                enhanced_actions: Vec::new(),
            }
        }
    }

    impl App for EnhancedReviewHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let mut ctx = ReviewStageEnhancedCtx::new()
                .with_selected_task_ids(&self.selected_task_ids)
                .with_cleanup_grace(&self.cleanup_grace)
                .with_inline_edit(
                    &mut self.inline_edit,
                    &self.projects,
                    &self.tags,
                    &self.task_items,
                    2,
                )
                .with_expanded_notes(&self.expanded_notes)
                .with_subtask_tree(&self.subtask_tree);
            if let Some(vis) = self.row_field_visibility {
                ctx = ctx.with_row_field_visibility(vis);
            }
            let out = render_review_stage_enhanced(ui, &self.model, &mut self.state, &mut ctx);
            self.actions.extend(out.actions);
            self.enhanced_actions.extend(out.enhanced_actions);
        }
    }

    fn click_review_enhanced_with_mods(
        ctx: &mut Context,
        target: &mut Offscreen,
        harness: &mut EnhancedReviewHarness,
        bounds: AccessRect,
        command: bool,
        shift: bool,
    ) {
        let center = (
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        ctx.input.command = command;
        ctx.input.shift = shift;
        ctx.input.pointer = Some(center);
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
    }

    fn double_click_review_enhanced(
        ctx: &mut Context,
        target: &mut Offscreen,
        harness: &mut EnhancedReviewHarness,
        bounds: AccessRect,
    ) {
        let center = (
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        for _ in 0..2 {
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
    }

    #[test]
    fn next_review_date_smart_parser_and_quick_offsets_unit_checks() {
        // 2026-12-04 is Friday.
        let today = NaiveDate::from_ymd_opt(2026, 12, 4).unwrap();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        // Smart natural language inputs (`OPT-29`)
        assert_eq!(
            parse_next_review_date_input("下周五", now).unwrap(),
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 11)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            )
        );
        assert_eq!(
            parse_next_review_date_input("+2w", now).unwrap(),
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 18)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            )
        );
        assert_eq!(
            parse_next_review_date_input("2026-12-25", now).unwrap(),
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 25)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            )
        );
        assert_eq!(parse_next_review_date_input("   ", now).unwrap(), None);
        assert!(parse_next_review_date_input("不是合法日期", now).is_err());

        // Quick offset presets
        assert_eq!(
            compute_next_review_quick_date(today, NextReviewQuickOffset::Tomorrow),
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 5)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            )
        );
        assert_eq!(
            compute_next_review_quick_date(today, NextReviewQuickOffset::PlusThreeDays),
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 7)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            )
        );
        assert_eq!(
            compute_next_review_quick_date(today, NextReviewQuickOffset::PlusOneWeek),
            Some(
                NaiveDate::from_ymd_opt(2026, 12, 11)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            )
        );
        assert_eq!(
            compute_next_review_quick_date(today, NextReviewQuickOffset::PlusOneMonth),
            Some(
                NaiveDate::from_ymd_opt(2027, 1, 4)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            )
        );
        assert_eq!(
            compute_next_review_quick_date(today, NextReviewQuickOffset::ResetToCadence),
            None
        );

        // Month-end clamping: Jan 31 + 1 month -> Feb 28
        let jan31 = NaiveDate::from_ymd_opt(2026, 1, 31).unwrap();
        assert_eq!(
            compute_next_review_quick_date(jan31, NextReviewQuickOffset::PlusOneMonth),
            Some(
                NaiveDate::from_ymd_opt(2026, 2, 28)
                    .unwrap()
                    .and_hms_opt(0, 0, 0)
                    .unwrap()
            )
        );
    }

    #[test]
    fn review_subtask_tree_pruning_and_from_task_item_hierarchy_unit_checks() {
        let p_id = Uuid::new_v4();
        let c1_id = Uuid::new_v4();
        let gc_id = Uuid::new_v4();
        let missing_p = Uuid::new_v4();
        let orphan_id = Uuid::new_v4();

        let rows = vec![
            ReviewTaskRow::new_flat(p_id, "父行动组", true, false).with_hierarchy(None, 0, 2, 1),
            ReviewTaskRow::new_flat(c1_id, "子行动 1", true, true).with_hierarchy(
                Some(p_id),
                1,
                1,
                0,
            ),
            ReviewTaskRow::new_flat(gc_id, "孙行动 1-1", true, true).with_hierarchy(
                Some(c1_id),
                2,
                0,
                0,
            ),
            ReviewTaskRow::new_flat(orphan_id, "父缺席孤儿", true, true).with_hierarchy(
                Some(missing_p),
                1,
                0,
                0,
            ),
        ];

        let mut tree = SubtaskTreeState::new();
        tree.collapse(p_id);
        tree.collapse(missing_p);
        assert_eq!(filter_visible_review_task_indices(&rows, &tree), vec![0, 3]);

        // Hydrated storage task preserves depth, parent_task_id, subtask_count, completed_subtask_count
        let mut storage = Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "层级检查项目".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let parent = storage
            .create_task(CreateTaskInput {
                title: "核心交付组".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let c1 = storage
            .create_task(CreateTaskInput {
                title: "子项完成".to_string(),
                project_id: Some(proj.id),
                parent_task_id: Some(parent.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        storage
            .set_task_status(c1.id, TaskLifecycleStatus::Completed)
            .unwrap();
        let c2 = storage
            .create_task(CreateTaskInput {
                title: "子项未完成".to_string(),
                project_id: Some(proj.id),
                parent_task_id: Some(parent.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let now = sample_today().and_hms_opt(10, 0, 0).unwrap();
        let items = storage
            .list_project_tasks_filtered(proj.id, TaskViewFilter::All, now)
            .unwrap();
        let p_item = items.iter().find(|it| it.task.id == parent.id).unwrap();
        let c2_item = items.iter().find(|it| it.task.id == c2.id).unwrap();
        let p_row = ReviewTaskRow::from_task_item(p_item, true, false, now, 2);
        let c2_row = ReviewTaskRow::from_task_item(c2_item, true, true, now, 2);

        assert_eq!(p_row.depth, 0);
        assert_eq!(p_row.subtask_count, 2);
        assert_eq!(p_row.completed_subtask_count, 1);
        assert!(p_row.is_action_group);
        assert_eq!(c2_row.parent_task_id, Some(parent.id));
        assert_eq!(c2_row.depth, 1);
    }

    #[test]
    fn headless_review_multi_select_modifiers_and_grace_undo() {
        let today = sample_today();
        let project = sample_project(
            "多选与缓冲验证项目",
            ProjectStatus::Active,
            ProjectType::Parallel,
            7,
            today,
            true,
            3,
            2,
        );
        let pid = project.project_id;
        let t1 = sample_task("检查任务一", true, true);
        let t2 = sample_task("检查任务二", true, false);
        let mut t_done = sample_task("刚完成的检查任务", true, false);
        t_done.lifecycle_status = TaskLifecycleStatus::Completed;
        let t1_id = t1.task_id;
        let t2_id = t2.task_id;
        let done_id = t_done.task_id;

        let model = ReviewUiModel {
            today,
            now_local: today.and_hms_opt(10, 0, 0).unwrap(),
            outline_mode: ReviewOutlineMode::DueOnly,
            projects: vec![project],
            selected_project_id: Some(pid),
            selected_project_tasks: vec![t1, t2, t_done],
            selected_task_id: Some(t1_id),
        };

        let mut harness = EnhancedReviewHarness::new(model);
        harness.selected_task_ids.insert(t1_id);
        harness.selected_task_ids.insert(t2_id);
        harness.cleanup_grace.record_closed(
            GraceEntry::new(
                done_id,
                TaskLifecycleStatus::Completed,
                std::time::Instant::now(),
            ),
            TaskViewFilter::Remaining,
        );

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1020.0, 720.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Ctrl+Click on task 2 emits SelectTaskWithModifiers { ctrl_or_cmd: true }
        let t2_bounds = find_text_bounds(&ctx, "检查任务二").expect("task 2");
        harness.enhanced_actions.clear();
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            t2_bounds,
            true,
            false,
        );
        assert!(harness.enhanced_actions.contains(
            &ReviewEnhancedAction::SelectTaskWithModifiers {
                task_id: t2_id,
                modifiers: ClickModifiers::ctrl(),
            }
        ));

        // Shift+Click on task 2 emits SelectTaskWithModifiers { shift: true }
        harness.enhanced_actions.clear();
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            t2_bounds,
            false,
            true,
        );
        assert!(harness.enhanced_actions.contains(
            &ReviewEnhancedAction::SelectTaskWithModifiers {
                task_id: t2_id,
                modifiers: ClickModifiers::shift(),
            }
        ));

        // Grace row `[撤回]` button emits RevertGraceTask(done_id)
        let undo_bounds = find_node_bounds(&ctx, Role::Button, "撤回：刚完成的检查任务")
            .expect("review grace undo button");
        harness.enhanced_actions.clear();
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            undo_bounds,
            false,
            false,
        );
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::RevertGraceTask(done_id))
        );

        // Header Clean Up pill emits CleanUpGraceNow
        let cleanup_bounds =
            find_node_bounds(&ctx, Role::Button, "清理已完成项 (1)").expect("header cleanup pill");
        harness.enhanced_actions.clear();
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            cleanup_bounds,
            false,
            false,
        );
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::CleanUpGraceNow)
        );
    }

    #[test]
    fn headless_review_inline_edit_title_note_and_chips() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let mut storage = Storage::open_in_memory().unwrap();
        let p_main = storage
            .create_project(CreateProjectInput {
                title: "检查内联项目".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let p_other = storage
            .create_project(CreateProjectInput {
                title: "改派目标项目".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let created = storage
            .create_task(CreateTaskInput {
                title: "检查台可内联任务".to_string(),
                note: Some("检查台初始备注".to_string()),
                project_id: Some(p_main.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let items = storage
            .list_project_tasks_filtered(p_main.id, TaskViewFilter::Remaining, now)
            .unwrap();
        let all_projects = storage.list_projects(false).unwrap();
        let all_tags = storage.list_tags(true).unwrap();

        let ui_proj = ReviewProjectItem::with_optional_cadence(
            p_main.id,
            p_main.title.clone(),
            None,
            Vec::new(),
            ProjectStatus::Active,
            ProjectType::Parallel,
            false,
            None,
            Some(7),
            Some(today),
            true,
            1,
            1,
            today,
        );
        let row = ReviewTaskRow::from_task_item(&items[0], true, true, now, 2);

        let model = ReviewUiModel {
            today,
            now_local: now,
            outline_mode: ReviewOutlineMode::DueOnly,
            projects: vec![ui_proj],
            selected_project_id: Some(p_main.id),
            selected_project_tasks: vec![row],
            selected_task_id: Some(created.id),
        };

        let mut harness = EnhancedReviewHarness::new(model);
        harness.projects = all_projects;
        harness.tags = all_tags;
        harness.task_items = items;

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1040.0, 740.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // 1. Double-click title -> inline TextInput -> Enter commits Title
        let title_bounds = find_text_bounds(&ctx, "检查台可内联任务").expect("selected title");
        double_click_review_enhanced(&mut ctx, &mut target, &mut harness, title_bounds);
        assert!(harness.inline_edit.is_editing_title(created.id));
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(harness.state.has_focused_input);

        harness.inline_edit.title_session_mut().unwrap().draft = "检查台已重命名任务".to_string();
        harness.enhanced_actions.clear();
        ctx.input.keys.push(Key::Enter);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        ctx.input.keys.clear();
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::InlineCommit(
                    InlineEditCommit::Title {
                        task_id: created.id,
                        title: "检查台已重命名任务".to_string(),
                    }
                ))
        );

        // 2. Click note preview -> inline Textarea -> 完成 commits Note
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let note_bounds = find_text_bounds(&ctx, "检查台初始备注").expect("collapsed note");
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            note_bounds,
            false,
            false,
        );
        assert!(harness.inline_edit.is_editing_note(created.id));
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        harness.inline_edit.note_session_mut().unwrap().draft =
            "更新后的多行检查备注\n附：确认部署窗".to_string();
        let done_btn = find_node_bounds(&ctx, Role::Button, "完成行内备注编辑")
            .expect("inline note done button");
        harness.enhanced_actions.clear();
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            done_btn,
            false,
            false,
        );
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::InlineCommit(
                    InlineEditCommit::Note {
                        task_id: created.id,
                        note: "更新后的多行检查备注\n附：确认部署窗".to_string(),
                    }
                ))
        );

        // 3. Click inline Project chip -> choose target project -> emits InlineCommit::Project
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let proj_chip =
            find_node_bounds(&ctx, Role::Button, "行内编辑所属项目").expect("project chip");
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            proj_chip,
            false,
            false,
        );
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let proj_opt =
            find_node_bounds(&ctx, Role::Button, "选择项目：改派目标项目").expect("project opt");
        harness.enhanced_actions.clear();
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            proj_opt,
            false,
            false,
        );
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::InlineCommit(
                    InlineEditCommit::Project {
                        task_id: created.id,
                        project_id: Some(p_other.id),
                    }
                ))
        );
    }

    #[test]
    fn headless_review_note_expand_reading_card_and_url_pill() {
        let today = sample_today();
        let project = sample_project(
            "备注链接检查项目",
            ProjectStatus::Active,
            ProjectType::Parallel,
            7,
            today,
            true,
            1,
            1,
        );
        let pid = project.project_id;
        let mut row = sample_task("核对架构设计稿", true, true);
        row.note = Some("设计地址：https://docs.rs/cpui\n重点核对虚拟列表".to_string());
        row.tag_titles = vec!["设计".to_string()];
        row.estimated_minutes = Some(45);
        let tid = row.task_id;

        let model = ReviewUiModel {
            today,
            now_local: today.and_hms_opt(10, 0, 0).unwrap(),
            outline_mode: ReviewOutlineMode::DueOnly,
            projects: vec![project],
            selected_project_id: Some(pid),
            selected_project_tasks: vec![row],
            selected_task_id: None,
        };

        let mut harness = EnhancedReviewHarness::new(model);
        harness.row_field_visibility = Some(RowFieldVisibility::default());

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1020.0, 720.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert!(has_text(&ctx, "设计"));
        assert!(has_text(&ctx, "45m"));

        // Click note expand toggle button -> emits ToggleExpandedNote(tid)
        let toggle_btn =
            find_node_bounds(&ctx, Role::Button, "展开行内备注").expect("note expand button");
        harness.enhanced_actions.clear();
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            toggle_btn,
            false,
            false,
        );
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::ToggleExpandedNote(tid))
        );

        // Expand note -> full multiline note & clickable URL pill appear
        harness.expanded_notes.expand(tid);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(has_text(&ctx, "重点核对虚拟列表"));
        let link_bounds = find_node_bounds(&ctx, Role::Link, "打开链接：docs.rs/cpui")
            .expect("review URL link pill");
        harness.enhanced_actions.clear();
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            link_bounds,
            false,
            false,
        );
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::OpenNoteUrl(
                    "https://docs.rs/cpui".to_string()
                ))
        );
    }

    #[test]
    fn headless_review_subtask_hierarchy_indent_chevron_collapse_keyboard_and_progress_pill() {
        let today = sample_today();
        let project = sample_project(
            "多层级行动组检查项目",
            ProjectStatus::Active,
            ProjectType::Parallel,
            7,
            today,
            true,
            3,
            1,
        );
        let pid = project.project_id;
        let p_id = Uuid::new_v4();
        let c_id = Uuid::new_v4();
        let gc_id = Uuid::new_v4();

        let parent = ReviewTaskRow::new_flat(p_id, "里程碑父行动组", true, false)
            .with_hierarchy(None, 0, 5, 2);
        let child = ReviewTaskRow::new_flat(c_id, "二级子行动组", true, false).with_hierarchy(
            Some(p_id),
            1,
            2,
            1,
        );
        let grandchild = ReviewTaskRow::new_flat(gc_id, "三级叶子动作", true, true).with_hierarchy(
            Some(c_id),
            2,
            0,
            0,
        );

        let model = ReviewUiModel {
            today,
            now_local: today.and_hms_opt(10, 0, 0).unwrap(),
            outline_mode: ReviewOutlineMode::DueOnly,
            projects: vec![project],
            selected_project_id: Some(pid),
            selected_project_tasks: vec![parent, child, grandchild],
            selected_task_id: Some(p_id),
        };

        let mut harness = EnhancedReviewHarness::new(model);
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1040.0, 740.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Progress pill `2/5` and `1/2` render cleanly.
        assert!(has_text(&ctx, "2/5"));
        assert!(has_text(&ctx, "1/2"));

        // Verify progressive 18px horizontal indentation via completion checkboxes.
        let p_cb = find_node_bounds(&ctx, Role::CheckBox, "完成状态：里程碑父行动组")
            .expect("parent checkbox");
        let c_cb = find_node_bounds(&ctx, Role::CheckBox, "完成状态：二级子行动组")
            .expect("child checkbox");
        let gc_cb = find_node_bounds(&ctx, Role::CheckBox, "完成状态：三级叶子动作")
            .expect("grandchild checkbox");
        assert!(
            c_cb.x0 - p_cb.x0 >= 16.0,
            "child should be indented ~18px past parent: parent={p_cb:?}, child={c_cb:?}"
        );
        assert!(
            gc_cb.x0 - c_cb.x0 >= 16.0,
            "grandchild should be indented ~18px past child: child={c_cb:?}, gc={gc_cb:?}"
        );

        // Clicking disclosure chevron emits ToggleSubtaskCollapse(p_id).
        let chev = find_node_bounds(&ctx, Role::Button, "折叠子任务：里程碑父行动组")
            .expect("parent chevron");
        harness.enhanced_actions.clear();
        click_review_enhanced_with_mods(&mut ctx, &mut target, &mut harness, chev, false, false);
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::ToggleSubtaskCollapse(p_id))
        );

        // Collapsing parent in SubtaskTreeState prunes both child and grandchild.
        harness.subtask_tree.collapse(p_id);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert_eq!(harness.state.last_total_tasks(), 1);
        assert!(has_text(&ctx, "2/5"));
        assert!(!has_text(&ctx, "二级子行动组"));
        assert!(!has_text(&ctx, "三级叶子动作"));

        // Pressing Right arrow on collapsed parent emits ToggleSubtaskCollapse(p_id) to expand.
        harness.enhanced_actions.clear();
        ctx.input.keys.push(Key::Right);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        ctx.input.keys.clear();
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::ToggleSubtaskCollapse(p_id))
        );

        // Expanding again and pressing Left arrow emits ToggleSubtaskCollapse(p_id) to collapse.
        harness.subtask_tree.expand(p_id);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert_eq!(harness.state.last_total_tasks(), 3);
        harness.enhanced_actions.clear();
        ctx.input.keys.push(Key::Left);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        ctx.input.keys.clear();
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::ToggleSubtaskCollapse(p_id))
        );
    }

    #[test]
    fn headless_review_virtualizes_5000_hierarchical_tasks_with_subtask_collapse() {
        let today = sample_today();
        let huge_proj = sample_project(
            "5000 层级任务虚拟化检查",
            ProjectStatus::Active,
            ProjectType::Parallel,
            7,
            today,
            true,
            5_000,
            500,
        );
        let pid = huge_proj.project_id;

        // Build 50 action groups × 100 rows (1 parent + 99 subtasks each) = 5,000 rows.
        let mut tasks = Vec::with_capacity(5_000);
        let mut first_parent_id = Uuid::nil();
        for g in 0..50usize {
            let parent_id = Uuid::new_v4();
            if g == 0 {
                first_parent_id = parent_id;
            }
            tasks.push(
                ReviewTaskRow::new_flat(parent_id, format!("海量行动组 #{g:02}"), true, false)
                    .with_hierarchy(None, 0, 99, 20),
            );
            for c in 0..99usize {
                tasks.push(
                    ReviewTaskRow::new_flat(
                        Uuid::new_v4(),
                        format!("海量行动组 #{g:02}-子任务 #{c:02}"),
                        true,
                        c == 0,
                    )
                    .with_hierarchy(Some(parent_id), 1, 0, 0),
                );
            }
        }

        let model = ReviewUiModel {
            today,
            now_local: today.and_hms_opt(10, 0, 0).unwrap(),
            outline_mode: ReviewOutlineMode::DueOnly,
            projects: vec![huge_proj],
            selected_project_id: Some(pid),
            selected_project_tasks: tasks,
            selected_task_id: None,
        };

        let mut harness = EnhancedReviewHarness::new(model);
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1040.0, 740.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        assert_eq!(harness.state.last_total_tasks(), 5_000);
        assert!(
            ctx.accessibility().nodes.len() < 350,
            "5,000 hierarchical review tasks must stay < 350 AccessKit nodes, got {}",
            ctx.accessibility().nodes.len()
        );
        assert!(has_text(&ctx, "20/99"));
        assert!(has_text(&ctx, "海量行动组 #00-子任务 #00"));

        // Collapse first action group -> 99 descendants pruned, group #01 immediately rises into view!
        harness.subtask_tree.collapse(first_parent_id);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert_eq!(harness.state.last_total_tasks(), 4_901);
        assert!(!has_text(&ctx, "海量行动组 #00-子任务 #00"));
        assert!(has_text(&ctx, "海量行动组 #01"));
        assert!(ctx.accessibility().nodes.len() < 350);
    }

    #[test]
    fn headless_review_next_review_date_popover_smart_input_quick_offsets_and_reset() {
        let today = sample_today(); // Friday 2026-12-04
        let now = today.and_hms_opt(10, 0, 0).unwrap();
        let project = sample_project(
            "灵活改期检查项目",
            ProjectStatus::Active,
            ProjectType::Parallel,
            7,
            today,
            true,
            2,
            1,
        )
        .with_explicit_next_review(true);
        let pid = project.project_id;

        let model = ReviewUiModel {
            today,
            now_local: now,
            outline_mode: ReviewOutlineMode::DueOnly,
            projects: vec![project],
            selected_project_id: Some(pid),
            selected_project_tasks: vec![sample_task("示例下一步", true, true)],
            selected_task_id: None,
        };

        let mut harness = EnhancedReviewHarness::new(model);
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1040.0, 760.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // 1. Click Next Review Date capsule -> popover opens -> enter "下周五" -> Apply
        let capsule = find_node_bounds(&ctx, Role::Button, "修改下次检查日期")
            .expect("clickable next review date capsule");
        click_review_enhanced_with_mods(&mut ctx, &mut target, &mut harness, capsule, false, false);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(harness.state.is_next_review_popover_open());
        assert!(has_text(&ctx, "修改下次检查日期"));

        harness.state.next_review_date_draft = "下周五".to_string();
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let apply_btn = find_node_bounds(&ctx, Role::Button, "应用下次检查日期")
            .expect("apply next review date button");
        harness.enhanced_actions.clear();
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            apply_btn,
            false,
            false,
        );
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::SetNextReviewDate {
                    project_id: pid,
                    next_review_at: Some(
                        NaiveDate::from_ymd_opt(2026, 12, 11)
                            .unwrap()
                            .and_hms_opt(0, 0, 0)
                            .unwrap()
                    ),
                }),
            "expected 下周五 -> 2026-12-11, got {:?}",
            harness.enhanced_actions
        );

        // 2. Re-open popover -> enter "+2w" -> Apply
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let capsule =
            find_node_bounds(&ctx, Role::Button, "修改下次检查日期").expect("capsule reopen 1");
        click_review_enhanced_with_mods(&mut ctx, &mut target, &mut harness, capsule, false, false);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        harness.state.next_review_date_draft = "+2w".to_string();
        let apply_btn =
            find_node_bounds(&ctx, Role::Button, "应用下次检查日期").expect("apply button +2w");
        harness.enhanced_actions.clear();
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            apply_btn,
            false,
            false,
        );
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::SetNextReviewDate {
                    project_id: pid,
                    next_review_at: Some(
                        NaiveDate::from_ymd_opt(2026, 12, 18)
                            .unwrap()
                            .and_hms_opt(0, 0, 0)
                            .unwrap()
                    ),
                })
        );

        // 3. Re-open popover -> click "+3 天" quick button
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let capsule =
            find_node_bounds(&ctx, Role::Button, "修改下次检查日期").expect("capsule reopen 2");
        click_review_enhanced_with_mods(&mut ctx, &mut target, &mut harness, capsule, false, false);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let plus3_btn = find_node_bounds(&ctx, Role::Button, "下次检查日期设为 3 天后")
            .expect("+3 天 quick button");
        harness.enhanced_actions.clear();
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            plus3_btn,
            false,
            false,
        );
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::SetNextReviewDate {
                    project_id: pid,
                    next_review_at: Some(
                        NaiveDate::from_ymd_opt(2026, 12, 7)
                            .unwrap()
                            .and_hms_opt(0, 0, 0)
                            .unwrap()
                    ),
                })
        );

        // 4. Re-open popover -> click "恢复按周期计算" -> emits next_review_at: None
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let capsule =
            find_node_bounds(&ctx, Role::Button, "修改下次检查日期").expect("capsule reopen 3");
        click_review_enhanced_with_mods(&mut ctx, &mut target, &mut harness, capsule, false, false);
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let reset_btn = find_node_bounds(&ctx, Role::Button, "恢复按周期计算下次检查日期")
            .expect("reset to cadence button");
        harness.enhanced_actions.clear();
        click_review_enhanced_with_mods(
            &mut ctx,
            &mut target,
            &mut harness,
            reset_btn,
            false,
            false,
        );
        assert!(
            harness
                .enhanced_actions
                .contains(&ReviewEnhancedAction::SetNextReviewDate {
                    project_id: pid,
                    next_review_at: None,
                })
        );
    }

    #[test]
    fn headless_review_enhanced_150dpi_light_dark_and_30_frame_zero_repaint() {
        let today = sample_today();
        let now = today.and_hms_opt(10, 0, 0).unwrap();

        for theme in [Theme::light(), Theme::dark()] {
            let project = sample_project(
                "150% DPI 稳态检查项目",
                ProjectStatus::Active,
                ProjectType::Parallel,
                7,
                today,
                true,
                3,
                1,
            )
            .with_explicit_next_review(true);
            let pid = project.project_id;
            let p_id = Uuid::new_v4();
            let c_id = Uuid::new_v4();
            let g_id = Uuid::new_v4();

            let mut parent = ReviewTaskRow::new_flat(p_id, "稳态检查行动组", true, false)
                .with_hierarchy(None, 0, 5, 2);
            parent.note = Some("参考链接 https://omnigroup.com/omnifocus\n第二行".to_string());
            let child = ReviewTaskRow::new_flat(c_id, "稳态检查子动作", true, true).with_hierarchy(
                Some(p_id),
                1,
                0,
                0,
            );
            let mut grace = ReviewTaskRow::new_flat(g_id, "缓冲完成动作", true, false);
            grace.lifecycle_status = TaskLifecycleStatus::Completed;

            let model = ReviewUiModel {
                today,
                now_local: now,
                outline_mode: ReviewOutlineMode::DueOnly,
                projects: vec![project],
                selected_project_id: Some(pid),
                selected_project_tasks: vec![parent, child, grace],
                selected_task_id: Some(p_id),
            };

            let mut harness = EnhancedReviewHarness::new(model);
            harness.selected_task_ids.insert(p_id);
            harness.selected_task_ids.insert(c_id);
            harness.expanded_notes.expand(p_id);
            harness.cleanup_grace.record_closed(
                GraceEntry::new(
                    g_id,
                    TaskLifecycleStatus::Completed,
                    std::time::Instant::now(),
                ),
                TaskViewFilter::Remaining,
            );

            let mut ctx = headless_context(theme);
            let mut target = Offscreen::new(1080.0, 760.0, 1.5).unwrap();
            for _ in 0..4 {
                assert!(ctx.frame(&mut target, &mut harness).drawn);
            }
            ctx.input.pointer = None;
            for frame_idx in 0..30 {
                let out = ctx.frame(&mut target, &mut harness);
                assert!(
                    !out.repaint,
                    "expected repaint == false on steady-state review frame {frame_idx}"
                );
            }
        }
    }
}
