//! OmniFocus 4-inspired "检查" (Project Review) secondary outline and workbench (`F-52`).
//!
//! Renders strictly from an in-memory [`ReviewUiModel`] with zero SQLite I/O and emits typed
//! [`ReviewUiAction`] events. Follows the GTD periodic review loop: step through due projects in
//! review-date order, diagnose active projects lacking an executable next action, adjust review
//! cadence or project lifecycle status, add inline next actions, and click `✓ 标记已检查` to
//! advance smoothly to the next project in queue.

use std::ops::Range;

use chrono::{Datelike, Local, NaiveDate, NaiveDateTime, TimeZone};
use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, Rect, Sizing, Style, Ui};
use fovea_core::{
    FloatingLocalDateTime, InheritanceSource, ProjectStatus, ProjectType, TaskItemView,
    TaskLifecycleStatus, TaskUrgency, UtcTimestamp,
};
use uuid::Uuid;

use crate::appear::{AppearEntity, AppearSpec, AppearTracker, appear_reveal};
use crate::context_menu::{ContextMenuState, Point, context_menu_trigger_point};
use crate::theme::{
    Palette, first_note_line, format_compact_schedule, format_duration_short, project_status_icon,
    project_type_short_label, task_urgency,
};
use crate::widgets::{
    canvas_activated, focusable_button_canvas, inherited_flag_chip, meta_inline_item,
    note_indicator_icon, paint_solid_flag,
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
            next_review_date: if has_cadence {
                next_review_date.unwrap_or(today)
            } else {
                today
            },
            is_due: has_cadence && is_due,
            remaining_task_count,
            available_next_count,
        }
    }

    /// Returns `true` when this project has an active periodic review cadence (`>= 1` day).
    pub const fn has_review_cadence(&self) -> bool {
        self.review_interval_days > 0
    }

    /// Returns `true` when this project both has periodic review enabled and is currently due.
    pub const fn is_effectively_due(&self) -> bool {
        self.has_review_cadence() && self.is_due
    }

    /// Returns the next scheduled review date when periodic review is enabled, or `None` when
    /// periodic review is disabled.
    pub const fn effective_next_review_date(&self) -> Option<NaiveDate> {
        if self.has_review_cadence() {
            Some(self.next_review_date)
        } else {
            None
        }
    }

    /// Signed days past `next_review_date` relative to `today` (`> 0` overdue, `0` due today,
    /// `< 0` scheduled in the future). Returns `0` when periodic review is disabled.
    pub fn overdue_days(&self, today: NaiveDate) -> i64 {
        if !self.has_review_cadence() {
            return 0;
        }
        (today - self.next_review_date).num_days()
    }

    /// Formats a concise Simplified Chinese review due hint (`未开启检查` / `已超期 3 天` /
    /// `今日待检查` / `5 天后`).
    pub fn due_status_label(&self, today: NaiveDate) -> String {
        if !self.has_review_cadence() {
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
    pub effective_defer_at: Option<FloatingLocalDateTime>,
    pub estimated_minutes: Option<u32>,
    pub lifecycle_status: TaskLifecycleStatus,
    pub flagged: bool,
    pub inherited_flagged: bool,
    pub flag_inheritance_source: Option<InheritanceSource>,
    pub urgency: TaskUrgency,
    pub is_available: bool,
    pub is_next_action: bool,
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
            effective_defer_at: item.effective.effective_defer_at.clone(),
            estimated_minutes: item.task.estimated_minutes,
            lifecycle_status: item.task.lifecycle_status(),
            flagged: item.task.flagged,
            inherited_flagged: item.effective.inherited_flagged,
            flag_inheritance_source: item.effective.flag_inheritance_source,
            urgency,
            is_available,
            is_next_action,
        }
    }

    /// Returns whether this row is effectively flagged (directly or inherited).
    pub const fn effective_flagged(&self) -> bool {
        self.flagged || self.inherited_flagged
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
    /// Whether any Review workbench `TextInput` held focus on the most recent pass (`OPT-01`).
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

    /// Total number of task rows in the selected project during the most recent render pass.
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
    let theme = ui.theme();
    let palette = Palette::from_theme(&theme);
    let accent = review_accent(palette.is_dark);
    let mut actions = Vec::new();
    state.has_focused_input = false;

    ui.column().fill().bg(palette.stage_bg).children(|ui| {
        let Some(project) = model.selected_project() else {
            state.last_rendered_range = 0..0;
            state.last_total_tasks = 0;
            render_stage_celebration_or_empty(ui, &palette, accent, model, &mut actions);
            return;
        };

        state.sync_project(project);

        // 1. Top purple-blue Review progress banner + primary "✓ 标记已检查" button
        render_review_header_banner(ui, &palette, accent, model, project, &mut actions);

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
                                // 2. Project review summary card (last reviewed, interval presets + custom, status)
                                render_review_summary_card(
                                    ui,
                                    &palette,
                                    accent,
                                    model.today,
                                    project,
                                    state,
                                    &mut actions,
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

                                // 5. Virtualized project task checklist
                                let metrics = render_review_project_tasks(
                                    ui,
                                    &palette,
                                    accent,
                                    model,
                                    project,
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
                                    &mut actions,
                                );
                                new_tasks_anchor_rect = metrics.tasks_anchor_rect;
                                rendered_range = metrics.rendered_range;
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
        state.last_total_tasks = model.selected_project_tasks.len();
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

    actions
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

fn render_review_header_banner(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    model: &ReviewUiModel,
    project: &ReviewProjectItem,
    actions: &mut Vec<ReviewUiAction>,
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

            // Project breadcrumb + bold title + primary "✓ 标记已检查" CTA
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

                if render_mark_reviewed_button(ui, palette, accent) {
                    actions.push(ReviewUiAction::MarkReviewed(project.project_id));
                }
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

fn render_review_summary_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    today: NaiveDate,
    project: &ReviewProjectItem,
    state: &mut ReviewUiState,
    actions: &mut Vec<ReviewUiAction>,
) {
    let last_reviewed = project.last_reviewed_label();
    let has_cadence = project.has_review_cadence();
    let is_due = project.is_effectively_due();
    let next_review_meta = if has_cadence {
        let due_hint = project.due_status_label(today);
        let next_date_str = project.next_review_date.format("%Y-%m-%d").to_string();
        format!("下次检查：{next_date_str}（{due_hint}）")
    } else {
        "无下次检查计划".to_string()
    };
    let next_review_color = if !has_cadence {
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
            // Row 1: Review metadata summary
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
                    let _ = meta_inline_item(
                        ui,
                        IconName::Calendar,
                        &next_review_meta,
                        next_review_color,
                        is_due,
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
    measured_unselected_h: Option<f32>,
    measured_selected_h: Option<f32>,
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
    vctx: ReviewTaskListVirtualCtx,
    mut appear: Option<&mut AppearTracker>,
    context_menu: Option<&ContextMenuState>,
    actions: &mut Vec<ReviewUiAction>,
) -> ReviewTaskListMetrics {
    let mut metrics = ReviewTaskListMetrics {
        tasks_anchor_rect: Rect::default(),
        rendered_range: 0..0,
        measured_unselected_h: None,
        measured_selected_h: None,
    };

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

        let total = model.selected_project_tasks.len();
        let selected_idx = model.selected_task_id.and_then(|sel_id| {
            model
                .selected_project_tasks
                .iter()
                .position(|r| r.task_id == sel_id)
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

            for idx in slice.start_idx..slice.end_idx {
                let row = &model.selected_project_tasks[idx];
                let selected = model.selected_task_id == Some(row.task_id);
                let next_selected = model
                    .selected_project_tasks
                    .get(idx + 1)
                    .is_some_and(|next| model.selected_task_id == Some(next.task_id));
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
                                row,
                                selected,
                                model.now_local,
                                context_menu,
                                actions,
                            );
                            if !selected && idx + 1 < total && !next_selected {
                                ui.row().w_fill().px(12).children(|ui| {
                                    ui.container(
                                        Style::default().w_fill().h(1).bg(palette.row_divider),
                                    );
                                });
                            } else if idx + 1 < total {
                                ui.container(Style::default().w_fill().h(3));
                            }
                        });
                        let h = row_resp.rect().h;
                        (h, h)
                    })
                });
                if slot_h.is_finite() && slot_h > 10.0 {
                    if selected && (54.0..=240.0).contains(&slot_h) {
                        metrics.measured_selected_h = Some(slot_h);
                    } else if !selected && (24.0..=120.0).contains(&slot_h) {
                        metrics.measured_unselected_h = Some(slot_h);
                    }
                }
            }

            if slice.bottom_spacer_h > 0.0 {
                ui.container(Style::default().w_fill().h(slice.bottom_spacer_h));
            }
        });
    });

    metrics
}

#[allow(clippy::too_many_arguments)]
fn render_review_task_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    row: &ReviewTaskRow,
    selected: bool,
    now_local: NaiveDateTime,
    context_menu: Option<&ContextMenuState>,
    actions: &mut Vec<ReviewUiAction>,
) {
    let is_closed = row.lifecycle_status.is_closed();
    let has_note = first_note_line(row.note.as_deref()).is_some();
    let mut row_action: Option<ReviewUiAction> = None;

    if selected {
        let (bubble_clicked, card_resp) = ui
            .column()
            .w_fill()
            .px(14)
            .py(10)
            .gap(6)
            .bg(palette.selected_card_bg)
            .rounded(10)
            .children_with_response(|ui| {
                let mut bubble = false;
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    if review_completion_circle(ui, palette, row) {
                        row_action = Some(ReviewUiAction::ToggleTaskComplete(row.task_id));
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

                    render_task_availability_pill(ui, palette, accent, row);

                    if note_indicator_icon(ui, palette, has_note, true) {
                        bubble = true;
                    }
                    if review_flag_button(ui, palette, row) {
                        row_action = Some(ReviewUiAction::ToggleTaskFlag(row.task_id));
                    }
                });

                ui.flow()
                    .w_fill()
                    .pl(32)
                    .gap_x(10)
                    .gap_y(4)
                    .items_center()
                    .children(|ui| {
                        if !row.tag_titles.is_empty() {
                            bubble |= meta_inline_item(
                                ui,
                                IconName::Tag,
                                &row.tag_titles.join(" · "),
                                palette.selected_meta_fg,
                                false,
                            );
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
                        let ref_year = now_local.year();
                        if let Some(due) = &row.effective_due_at {
                            let label =
                                format!("截止 {}", format_compact_schedule(due, "23:59", ref_year));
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
                    });

                if let Some(preview) = first_note_line(row.note.as_deref()) {
                    ui.row().w_fill().pl(32).children(|ui| {
                        ui.text(preview)
                            .text_size(12)
                            .text_color(palette.selected_meta_fg)
                            .truncate();
                    });
                }

                bubble
            });

        if let Some(cm) = context_menu
            && let Some(anchor) = context_menu_trigger_point(ui, &card_resp, cm, false)
        {
            row_action = Some(ReviewUiAction::ContextMenuTask {
                task_id: row.task_id,
                anchor,
            });
        } else if row_action.is_none() && (card_resp.clicked() || bubble_clicked) {
            row_action = Some(ReviewUiAction::SelectTask(row.task_id));
        }
    } else {
        let (bubble_clicked, row_resp) = ui
            .column()
            .w_fill()
            .px(14)
            .py(9)
            .rounded(8)
            .hover(|s| s.bg(palette.row_hover))
            .children_with_response(|ui| {
                let mut bubble = false;
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    if review_completion_circle(ui, palette, row) {
                        row_action = Some(ReviewUiAction::ToggleTaskComplete(row.task_id));
                    }

                    ui.text(&row.title)
                        .text_size(14)
                        .text_color(if is_closed || !row.is_available {
                            palette.text_muted
                        } else {
                            palette.text_primary
                        })
                        .w_fill()
                        .truncate();

                    render_task_availability_pill(ui, palette, accent, row);

                    if !is_closed && let Some(due) = &row.effective_due_at {
                        let formatted = format_compact_schedule(due, "23:59", now_local.year());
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

                    if !row.flagged && row.inherited_flagged {
                        bubble |=
                            inherited_flag_chip(ui, palette, false, row.flag_inheritance_source);
                    }
                    if has_note && note_indicator_icon(ui, palette, true, false) {
                        bubble = true;
                    }
                    if review_flag_button(ui, palette, row) {
                        row_action = Some(ReviewUiAction::ToggleTaskFlag(row.task_id));
                    }
                });
                bubble
            });

        if row_resp.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        if let Some(cm) = context_menu
            && let Some(anchor) = context_menu_trigger_point(ui, &row_resp, cm, false)
        {
            row_action = Some(ReviewUiAction::ContextMenuTask {
                task_id: row.task_id,
                anchor,
            });
        } else if row_action.is_none() && (row_resp.clicked() || bubble_clicked) {
            row_action = Some(ReviewUiAction::SelectTask(row.task_id));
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

fn review_completion_circle(ui: &mut Ui<'_>, palette: &Palette, row: &ReviewTaskRow) -> bool {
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
                    p.rounded(
                        Rect::new(3.0, 3.0, 16.0, 16.0),
                        8.0,
                        palette.circle_done_fill,
                    );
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
    use chrono::{Duration, NaiveDate};
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Key, Locale, Offscreen, Style, Theme, Ui};
    use fovea_core::{
        ProjectStatus, ProjectType, TaskLifecycleStatus, TaskUrgency, UtcTimestamp,
        normalize_due_at,
    };
    use uuid::Uuid;

    use super::{
        ReviewOutlineMode, ReviewProjectItem, ReviewTaskRow, ReviewUiAction, ReviewUiModel,
        ReviewUiState, render_review_outline, render_review_stage,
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
            effective_defer_at: None,
            estimated_minutes: Some(25),
            lifecycle_status: TaskLifecycleStatus::Active,
            flagged: false,
            inherited_flagged: false,
            flag_inheritance_source: None,
            urgency: TaskUrgency::DueSoon,
            is_available,
            is_next_action,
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
                effective_defer_at: None,
                estimated_minutes: None,
                lifecycle_status: TaskLifecycleStatus::Active,
                flagged: false,
                inherited_flagged: false,
                flag_inheritance_source: None,
                urgency: TaskUrgency::None,
                is_available: true,
                is_next_action: i == 0,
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
}
