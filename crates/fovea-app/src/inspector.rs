//! OmniFocus 4-inspired grouped card inspector for editing tasks and projects.
//!
//! Renders strictly from cached in-memory read models (`TaskItemView`, `ProjectSummary`,
//! `Folder`, `TagSummary`, `WorkspaceCounts`) with zero SQLite I/O during frame rendering.
//! Every user interaction emits a typed [`InspectorAction`] executed by [`crate::FoveaApp`]
//! right after exiting the UI layout closures.

use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeZone, Timelike};
use cpui::accesskit::Role;
use cpui::{
    Align, Color, CursorIcon, Date, Font, FontWeight, IconName, Key, Rect, Sizing, Style, Ui,
};
use fovea_core::{
    CoreError, CoreResult, DefaultClockPolicy, DefaultTimes, FloatingLocalDateTime, Folder,
    InheritanceSource, OrderMode, Project, ProjectStatus, ProjectSummary, ProjectType, RepeatRule,
    STANDARD_REMINDER_LEAD_MINUTES, ScheduleKind, ScheduleQuickOffset, TagSummary, Task,
    TaskItemView, TaskLifecycleStatus, TaskNotificationConfig, TaskUrgency, TimeOfDay,
    UtcTimestamp, WorkspaceCounts, apply_quick_offset_with_default, format_reminder_lead_short,
    format_reminder_lead_zh, format_smart_datetime_preview, parse_smart_datetime,
};
use uuid::Uuid;

use crate::display_popover::{
    ProjectExecutionAction, ProjectExecutionState, SubtaskControlAction, SubtaskControlState,
    render_project_execution_card_with_palette, render_subtask_control_bar_with_palette,
};
use crate::note_links::{extract_note_urls, render_note_link_pills_with_palette};
use crate::outline::{flatten_project_outline, folder_breadcrumb_path};
use crate::repeat_ui::{
    RepeatDraftState, RepeatModeUi, RepeatRuleSpec, RepeatUiAction, parse_repeat_interval_input,
    render_repeat_inspector_card_with_palette,
};
use crate::text_edit::{TextEditTracker, TextFieldKey};
use crate::theme::{
    Palette, format_duration_long, format_inspector_schedule, project_status_label,
    project_urgency, tag_status_label, task_status_label, task_urgency,
};
use crate::widgets::{canvas_activated, focusable_button_canvas, paint_solid_flag};

/// Quick estimated-duration presets rendered in the inspector's 5-segment capsule bar.
const QUICK_DURATION_PRESETS: [u32; 4] = [5, 15, 30, 60];

/// Common wall-clock presets `(hour, minute)` for Defer schedule calendar popovers, shown next
/// to the configured default time for defer dates.
pub const DEFER_TIME_PRESETS: [(u32, u32); 4] = [(9, 0), (12, 0), (14, 0), (18, 0)];

/// Common wall-clock presets `(hour, minute)` for Planned schedule calendar popovers (`OPT-17`),
/// shown next to the configured default time for planned dates.
pub const PLANNED_TIME_PRESETS: [(u32, u32); 4] = [(9, 0), (12, 0), (14, 0), (18, 0)];

/// Common wall-clock presets `(hour, minute)` for Due schedule calendar popovers, shown next to
/// the configured default time for due dates.
pub const DUE_TIME_PRESETS: [(u32, u32); 4] = [(9, 0), (12, 0), (18, 0), (21, 0)];

/// Returns the calendar popover wall-clock presets for `kind`: its common times plus the
/// configured default time for that kind (see [`time_presets_with_default`]).
pub fn schedule_time_presets(kind: ScheduleKind, default_times: DefaultTimes) -> Vec<TimeOfDay> {
    let common: &[(u32, u32)] = match kind {
        ScheduleKind::Defer => &DEFER_TIME_PRESETS,
        ScheduleKind::Planned => &PLANNED_TIME_PRESETS,
        ScheduleKind::Due => &DUE_TIME_PRESETS,
    };
    time_presets_with_default(common, default_times.for_kind(kind))
}

/// Merges `common` wall-clock presets with `default_time` (the configured default time of the
/// field being edited) into chronological order without duplicates, so the default is always
/// one click away whatever the user set it to.
pub fn time_presets_with_default(common: &[(u32, u32)], default_time: TimeOfDay) -> Vec<TimeOfDay> {
    let mut presets: Vec<TimeOfDay> = common
        .iter()
        .filter_map(|&(hour, minute)| TimeOfDay::new(hour, minute))
        .collect();
    presets.push(default_time);
    presets.sort_unstable();
    presets.dedup();
    presets
}

/// Maximum accepted manual estimate in minutes (supports multi-week budgets while preventing typos).
const MAX_ESTIMATED_MINUTES: u32 = 99_999;

const COLOR_TRANSPARENT: Color = Color::hex(0x000000).alpha(0.0);
const COLOR_WHITE: Color = Color::hex(0xFFFFFF);
const COLOR_BLACK: Color = Color::hex(0x000000);

/// Requested focus target when expanding the inspector from a main-stage card shortcut.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorFocusRequest {
    Title,
    Project,
    Tags,
    Note,
}

/// Which entity the right-hand inspector currently targets.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorTarget {
    Task(Uuid),
    Project(Uuid),
    Empty,
}

/// Optional field excluded when collecting dirty inspector drafts right before explicitly writing
/// a new value to that same `(entity, field)`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum InspectorDirtySkip {
    None,
    TaskTitle(Uuid),
    TaskDefer(Uuid),
    TaskDue(Uuid),
    TaskRepeat(Uuid),
    TaskEstimate(Uuid),
    TaskNote(Uuid),
    TaskPendingTag(Uuid),
    TaskPendingTagAttach(Uuid, Uuid),
    ProjectTitle(Uuid),
    ProjectDefer(Uuid),
    ProjectDue(Uuid),
    ProjectNote(Uuid),
}

/// Deferred CRUD or navigation action emitted by the inspector during a frame.
#[derive(Debug, Clone)]
pub enum InspectorAction {
    SwitchToTaskMode,
    SwitchToProjectMode,

    // Task editing actions
    UpdateTaskTitle {
        task_id: Uuid,
        title: String,
    },
    RevertEmptyTaskTitle,
    SetTaskStatus {
        task_id: Uuid,
        status: TaskLifecycleStatus,
    },
    ToggleTaskFlagged {
        task_id: Uuid,
    },
    AssignTaskProject {
        task_id: Uuid,
        project_id: Option<Uuid>,
    },
    JumpToTaskProject {
        project_id: Uuid,
        task_id: Uuid,
    },
    AddTaskTag {
        task_id: Uuid,
        tag_id: Uuid,
    },
    RemoveTaskTag {
        task_id: Uuid,
        tag_id: Uuid,
    },
    CreateAndAttachTag {
        task_id: Uuid,
        title: String,
    },
    SetTaskDefer {
        task_id: Uuid,
        defer_at: Option<FloatingLocalDateTime>,
    },
    SetTaskDue {
        task_id: Uuid,
        due_at: Option<FloatingLocalDateTime>,
    },
    SetTaskEstimatedMinutes {
        task_id: Uuid,
        minutes: Option<u32>,
    },
    SetTaskRepeatRule {
        task_id: Uuid,
        repeat_rule: Option<RepeatRule>,
    },
    SkipTaskRepeatOccurrence {
        task_id: Uuid,
    },
    SetTaskOrderMode {
        task_id: Uuid,
        order_mode: OrderMode,
    },
    AddSubtask {
        parent_task_id: Uuid,
    },
    IndentTask {
        task_id: Uuid,
    },
    OutdentTask {
        task_id: Uuid,
    },
    UpdateTaskNote {
        task_id: Uuid,
        note: String,
    },

    // Project editing actions
    UpdateProjectTitle {
        project_id: Uuid,
        title: String,
    },
    RevertEmptyProjectTitle,
    SetProjectType {
        project_id: Uuid,
        project_type: ProjectType,
    },
    SetProjectAutoComplete {
        project_id: Uuid,
        auto_complete: bool,
    },
    SetProjectStatus {
        project_id: Uuid,
        status: ProjectStatus,
    },
    ToggleProjectFlagged {
        project_id: Uuid,
    },
    AssignProjectFolder {
        project_id: Uuid,
        folder_id: Option<Uuid>,
    },
    SetProjectDefer {
        project_id: Uuid,
        defer_at: Option<FloatingLocalDateTime>,
    },
    SetProjectDue {
        project_id: Uuid,
        due_at: Option<FloatingLocalDateTime>,
    },
    SetProjectReviewInterval {
        project_id: Uuid,
        review_interval_days: Option<u32>,
    },
    MarkProjectReviewed {
        project_id: Uuid,
    },
    UpdateProjectNote {
        project_id: Uuid,
        note: String,
    },

    /// Open a validated `http://` or `https://` hyperlink extracted from task/project notes (`OPT-08`).
    OpenNoteUrl(String),

    /// Friendly Chinese validation message surfaced in the stage alert banner.
    ReportValidationError(String),
}

/// Setting key storing persisted inspector section visibility preferences (`OPT-29`).
#[allow(dead_code)]
pub const SETTING_INSPECTOR_VISIBLE_SECTIONS: &str = "inspector_visible_sections";

/// Configurable visibility toggles for inspector sections controlled by the bottom-right `...`
/// customizer menu (`OPT-29`). Defaults to all sections visible so existing workflows and tests
/// stay 100% intact.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct InspectorVisibleSections {
    pub schedule: bool,
    pub repeat: bool,
    pub estimate: bool,
    pub reminder: bool,
    pub note: bool,
    pub subtasks: bool,
    pub review: bool,
}

impl Default for InspectorVisibleSections {
    fn default() -> Self {
        Self {
            schedule: true,
            repeat: true,
            estimate: true,
            reminder: true,
            note: true,
            subtasks: true,
            review: true,
        }
    }
}

impl InspectorVisibleSections {
    /// Lossily deserializes from `settings.inspector_visible_sections` JSON, defaulting missing or
    /// malformed keys to visible (`true`).
    #[allow(dead_code)]
    pub fn from_json_str(raw: &str) -> Self {
        let mut out = Self::default();
        let trimmed = raw.trim();
        let Some(inner) = trimmed.strip_prefix('{').and_then(|s| s.strip_suffix('}')) else {
            return out;
        };
        for pair in inner.split(',') {
            let Some((raw_k, raw_v)) = pair.split_once(':') else {
                continue;
            };
            let key = raw_k.trim().trim_matches('"');
            let val = match raw_v.trim() {
                "true" => true,
                "false" => false,
                _ => continue,
            };
            match key {
                "schedule" => out.schedule = val,
                "repeat" => out.repeat = val,
                "estimate" => out.estimate = val,
                "reminder" => out.reminder = val,
                "note" => out.note = val,
                "subtasks" => out.subtasks = val,
                "review" => out.review = val,
                _ => {}
            }
        }
        out
    }

    /// Serializes to compact JSON suitable for `Storage::set_setting_string`.
    #[allow(dead_code)]
    pub fn to_json_string(self) -> String {
        format!(
            "{{\"schedule\":{},\"repeat\":{},\"estimate\":{},\"reminder\":{},\"note\":{},\"subtasks\":{},\"review\":{}}}",
            self.schedule,
            self.repeat,
            self.estimate,
            self.reminder,
            self.note,
            self.subtasks,
            self.review
        )
    }

    /// Counts how many optional inspector sections are currently hidden.
    pub const fn hidden_count(&self) -> usize {
        (!self.schedule as usize)
            + (!self.repeat as usize)
            + (!self.estimate as usize)
            + (!self.reminder as usize)
            + (!self.note as usize)
            + (!self.subtasks as usize)
            + (!self.review as usize)
    }

    /// Restores every optional section back to visible.
    pub fn show_all(&mut self) {
        *self = Self::default();
    }
}

/// Typed mutation for the third schedule tier (`计划` / `planned_at`, `OPT-17`).
///
/// Emitted into [`InspectorState::pending_planned_actions`] and drained via
/// [`InspectorState::take_planned_actions`] so existing [`InspectorAction`] consumers compile
/// without breaking while integration wires `planned_at` persistence in one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InspectorPlannedAction {
    SetTaskPlanned {
        task_id: Uuid,
        planned_at: Option<FloatingLocalDateTime>,
    },
    SetProjectPlanned {
        project_id: Uuid,
        planned_at: Option<FloatingLocalDateTime>,
    },
}

/// Extended inspector mutations introduced for `OPT-28` and `OPT-29`.
///
/// Emitted into [`InspectorState::pending_ext_actions`] and drained via
/// [`InspectorState::take_ext_actions`] so existing [`InspectorAction`] matches compile
/// unchanged while Wave 4C wires persistence in `app.rs`.
#[derive(Debug, Clone, PartialEq, Eq)]
#[allow(clippy::enum_variant_names)]
pub enum InspectorExtAction {
    /// Persist per-task reminder overrides (`None` = follow global defaults, `Some(json)` = custom/muted).
    SetTaskNotificationOffsets {
        task_id: Uuid,
        notification_offsets_json: Option<String>,
    },
    /// Directly override (`Some(utc)`) or clear (`None`, resume cadence) a project's next review date.
    SetProjectNextReviewAt {
        project_id: Uuid,
        next_review_at: Option<UtcTimestamp>,
    },
    /// Persist updated inspector visible-section preferences under [`SETTING_INSPECTOR_VISIBLE_SECTIONS`].
    SetVisibleSections(InspectorVisibleSections),
}

/// In-memory editable draft buffers for the currently inspected task (zero SQLite I/O on typing).
#[derive(Debug, Clone, Default)]
pub struct TaskInspectorDrafts {
    pub task_id: Option<Uuid>,

    pub title: String,
    pub last_synced_title: String,
    pub title_was_focused: bool,

    pub defer_text: String,
    pub last_synced_defer: Option<FloatingLocalDateTime>,
    pub defer_was_focused: bool,

    pub planned_text: String,
    pub last_synced_planned: Option<FloatingLocalDateTime>,
    pub planned_was_focused: bool,

    pub due_text: String,
    pub last_synced_due: Option<FloatingLocalDateTime>,
    pub due_was_focused: bool,

    pub estimate_text: String,
    pub last_synced_estimate: Option<u32>,
    pub estimate_was_focused: bool,

    pub note: String,
    pub last_synced_note: String,
    pub note_was_focused: bool,

    pub new_tag_draft: String,
    pub tag_input_was_focused: bool,
    /// Non-empty tag title explicitly submitted by the user (Enter or create button) that has not
    /// yet persisted to SQLite (e.g. transient write lock) and must be retried on flush.
    pub pending_tag_attach: Option<String>,
    /// Existing tag IDs explicitly clicked to attach to `task_id` that failed to persist due to a
    /// recoverable storage error (e.g. transient write lock) and must block navigation/close until
    /// retried and persisted on flush.
    pub pending_attach_tag_ids: Vec<Uuid>,
    /// Deferred close flag set strictly after `CreateAndAttachTag` persists cleanly to SQLite.
    pub close_tag_popover_requested: bool,

    /// In-memory draft state for the repeat rule inspector card (`F-42` / `F-43`).
    pub repeat: RepeatDraftState,

    /// Most recent local clock snapshot injected into [`render_inspector_panel`], used when
    /// flushing dirty natural-language date drafts outside of frame rendering.
    pub last_now_local: Option<NaiveDateTime>,
    /// Most recent default times for date-only input injected into [`render_inspector_panel`],
    /// used alongside [`Self::last_now_local`] when flushing dirty date drafts.
    pub default_times: DefaultTimes,
}

impl TaskInspectorDrafts {
    /// Returns whether any editable task inspector text input held focus on the previous pass.
    pub const fn has_focused_input(&self) -> bool {
        self.title_was_focused
            || self.defer_was_focused
            || self.planned_was_focused
            || self.due_was_focused
            || self.estimate_was_focused
            || self.note_was_focused
            || self.tag_input_was_focused
            || self.repeat.has_focused_input()
    }

    /// Clears all per-field focus tracking flags (e.g. when the task inspector is not rendered).
    pub fn clear_focus_flags(&mut self) {
        self.title_was_focused = false;
        self.defer_was_focused = false;
        self.planned_was_focused = false;
        self.due_was_focused = false;
        self.estimate_was_focused = false;
        self.note_was_focused = false;
        self.tag_input_was_focused = false;
        self.repeat.clear_focus_flags();
    }

    /// Returns whether any field (including an uncommitted `pending_tag_attach`) differs from its
    /// last persisted SQLite baseline.
    pub fn has_dirty_edits(&self) -> bool {
        if self.task_id.is_none() {
            return false;
        }
        let synced_defer_str = self
            .last_synced_defer
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        let synced_planned_str = self
            .last_synced_planned
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        let synced_due_str = self
            .last_synced_due
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        let synced_est_str = self
            .last_synced_estimate
            .map(|m| m.to_string())
            .unwrap_or_default();
        let repeat_interval_dirty = self.repeat.mode != RepeatModeUi::None
            && self.repeat.interval_text != self.repeat.interval.to_string();
        self.title != self.last_synced_title
            || self.defer_text != synced_defer_str
            || self.planned_text != synced_planned_str
            || self.due_text != synced_due_str
            || self.estimate_text != synced_est_str
            || self.note != self.last_synced_note
            || self.pending_tag_attach.is_some()
            || !self.pending_attach_tag_ids.is_empty()
            || repeat_interval_dirty
    }

    /// Records an existing tag ID whose attachment to `task_id` failed due to a transient storage
    /// error so subsequent flushes retry it and block leaving/closing until it succeeds.
    pub fn record_pending_attach_tag(&mut self, task_id: Uuid, tag_id: Uuid) {
        if self.task_id == Some(task_id) && !self.pending_attach_tag_ids.contains(&tag_id) {
            self.pending_attach_tag_ids.push(tag_id);
        }
    }

    /// Removes `tag_id` from the pending existing-tag attachment queue for `task_id`.
    pub fn remove_pending_attach_tag(&mut self, task_id: Uuid, tag_id: Uuid) {
        if self.task_id == Some(task_id) {
            self.pending_attach_tag_ids.retain(|&id| id != tag_id);
        }
    }

    /// Marks `pending_tag_attach` as cleanly persisted to SQLite, clearing the popover input and
    /// requesting popover dismissal.
    pub fn mark_pending_tag_saved(&mut self, task_id: Uuid) {
        if self.task_id == Some(task_id) {
            self.pending_tag_attach = None;
            self.new_tag_draft.clear();
            self.close_tag_popover_requested = true;
        }
    }

    /// Synchronizes draft buffers with `task` without clobbering actively focused fields.
    pub fn sync_from(&mut self, task: &Task) {
        let anchor_weekday = task
            .due_at
            .as_ref()
            .or(task.defer_at.as_ref())
            .map(|dt| dt.date().weekday());
        let repeat_spec = task
            .repeat_rule
            .as_ref()
            .map(RepeatRuleSpec::from_core_rule);
        if self.task_id != Some(task.id) {
            self.task_id = Some(task.id);
            self.title = task.title.clone();
            self.last_synced_title = task.title.clone();
            self.title_was_focused = false;

            self.defer_text = task
                .defer_at
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            self.last_synced_defer = task.defer_at.clone();
            self.defer_was_focused = false;

            self.planned_text = task
                .planned_at
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            self.last_synced_planned = task.planned_at.clone();
            self.planned_was_focused = false;

            self.due_text = task
                .due_at
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            self.last_synced_due = task.due_at.clone();
            self.due_was_focused = false;

            self.estimate_text = task
                .estimated_minutes
                .map(|m| m.to_string())
                .unwrap_or_default();
            self.last_synced_estimate = task.estimated_minutes;
            self.estimate_was_focused = false;

            let note = task.note.clone().unwrap_or_default();
            self.note = note.clone();
            self.last_synced_note = note;
            self.note_was_focused = false;

            self.new_tag_draft.clear();
            self.tag_input_was_focused = false;
            self.pending_tag_attach = None;
            self.pending_attach_tag_ids.clear();
            self.close_tag_popover_requested = false;
            self.repeat = RepeatDraftState::from_rule(Some(task.id), repeat_spec, anchor_weekday);
            return;
        }

        self.repeat
            .sync_from_rule(task.id, repeat_spec, anchor_weekday);

        if !self.title_was_focused
            && self.title == self.last_synced_title
            && self.last_synced_title != task.title
        {
            self.title = task.title.clone();
            self.last_synced_title = task.title.clone();
        }
        let synced_defer_str = self
            .last_synced_defer
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        if !self.defer_was_focused
            && self.defer_text == synced_defer_str
            && self.last_synced_defer != task.defer_at
        {
            self.defer_text = task
                .defer_at
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            self.last_synced_defer = task.defer_at.clone();
        }
        let synced_planned_str = self
            .last_synced_planned
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        if !self.planned_was_focused
            && self.planned_text == synced_planned_str
            && self.last_synced_planned != task.planned_at
        {
            self.planned_text = task
                .planned_at
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            self.last_synced_planned = task.planned_at.clone();
        }
        let synced_due_str = self
            .last_synced_due
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        if !self.due_was_focused
            && self.due_text == synced_due_str
            && self.last_synced_due != task.due_at
        {
            self.due_text = task
                .due_at
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            self.last_synced_due = task.due_at.clone();
        }
        let synced_est_str = self
            .last_synced_estimate
            .map(|m| m.to_string())
            .unwrap_or_default();
        if !self.estimate_was_focused
            && self.estimate_text == synced_est_str
            && self.last_synced_estimate != task.estimated_minutes
        {
            self.estimate_text = task
                .estimated_minutes
                .map(|m| m.to_string())
                .unwrap_or_default();
            self.last_synced_estimate = task.estimated_minutes;
        }
        let persisted_note = task.note.clone().unwrap_or_default();
        if !self.note_was_focused
            && self.note == self.last_synced_note
            && self.last_synced_note != persisted_note
        {
            self.note = persisted_note.clone();
            self.last_synced_note = persisted_note;
        }
    }

    /// Records a successfully persisted title in SQLite, advancing the saved baseline.
    pub fn mark_title_saved(&mut self, task_id: Uuid, title: &str) {
        if self.task_id == Some(task_id) {
            self.title = title.to_string();
            self.last_synced_title = title.to_string();
        }
    }

    /// Records a successfully persisted defer schedule in SQLite, advancing the saved baseline.
    pub fn mark_defer_saved(&mut self, task_id: Uuid, defer_at: Option<&FloatingLocalDateTime>) {
        if self.task_id == Some(task_id) {
            self.reset_defer(defer_at);
        }
    }

    /// Records a successfully persisted planned schedule in SQLite, advancing the saved baseline (`OPT-17`).
    #[allow(dead_code)]
    pub fn mark_planned_saved(
        &mut self,
        task_id: Uuid,
        planned_at: Option<&FloatingLocalDateTime>,
    ) {
        if self.task_id == Some(task_id) {
            self.reset_planned(planned_at);
        }
    }

    /// Records a successfully persisted due schedule in SQLite, advancing the saved baseline.
    pub fn mark_due_saved(&mut self, task_id: Uuid, due_at: Option<&FloatingLocalDateTime>) {
        if self.task_id == Some(task_id) {
            self.reset_due(due_at);
        }
    }

    /// Records a successfully persisted estimated duration in SQLite, advancing the saved baseline.
    pub fn mark_estimate_saved(&mut self, task_id: Uuid, minutes: Option<u32>) {
        if self.task_id == Some(task_id) {
            self.reset_estimate(minutes);
        }
    }

    /// Records a successfully persisted note in SQLite, advancing the saved baseline.
    pub fn mark_note_saved(&mut self, task_id: Uuid, note: &str) {
        if self.task_id == Some(task_id) {
            let normalized = if note.trim().is_empty() {
                String::new()
            } else {
                note.to_string()
            };
            self.note = normalized.clone();
            self.last_synced_note = normalized;
        }
    }

    /// Records a successfully persisted repeat rule in SQLite, updating the draft baseline.
    pub fn mark_repeat_saved(&mut self, task: &Task) {
        if self.task_id == Some(task.id) {
            let anchor_weekday = task
                .due_at
                .as_ref()
                .or(task.defer_at.as_ref())
                .map(|dt| dt.date().weekday());
            let spec = task
                .repeat_rule
                .as_ref()
                .map(RepeatRuleSpec::from_core_rule);
            self.repeat = RepeatDraftState::from_rule(Some(task.id), spec, anchor_weekday);
        }
    }

    /// Forces the title draft back to `title` (used after rejecting empty input).
    pub fn reset_title(&mut self, title: &str) {
        self.title = title.to_string();
        self.last_synced_title = title.to_string();
    }

    /// Forces the defer draft to match `defer_at`.
    pub fn reset_defer(&mut self, defer_at: Option<&FloatingLocalDateTime>) {
        self.defer_text = defer_at.map(format_inspector_schedule).unwrap_or_default();
        self.last_synced_defer = defer_at.cloned();
    }

    /// Forces the planned draft to match `planned_at` (`OPT-17`).
    #[allow(dead_code)]
    pub fn reset_planned(&mut self, planned_at: Option<&FloatingLocalDateTime>) {
        self.planned_text = planned_at
            .map(format_inspector_schedule)
            .unwrap_or_default();
        self.last_synced_planned = planned_at.cloned();
    }

    /// Collects a dirty task planned-date draft commit without advancing `last_synced_planned`
    /// until SQLite persistence succeeds (`OPT-17`).
    #[allow(dead_code)]
    pub fn collect_dirty_planned_action(
        &mut self,
        skip_task_id: Option<Uuid>,
    ) -> (Option<InspectorPlannedAction>, Option<InspectorAction>) {
        let Some(task_id) = self.task_id else {
            return (None, None);
        };
        if skip_task_id == Some(task_id) {
            return (None, None);
        }
        let synced_planned_str = self
            .last_synced_planned
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        if self.planned_text == synced_planned_str {
            return (None, None);
        }
        let now_local = self
            .last_now_local
            .unwrap_or_else(|| chrono::Local::now().naive_local());
        match parse_planned_schedule_input_at(&self.planned_text, now_local, self.default_times) {
            Ok(parsed) => {
                self.planned_text = parsed
                    .as_ref()
                    .map(format_inspector_schedule)
                    .unwrap_or_default();
                if parsed != self.last_synced_planned {
                    (
                        Some(InspectorPlannedAction::SetTaskPlanned {
                            task_id,
                            planned_at: parsed,
                        }),
                        None,
                    )
                } else {
                    (None, None)
                }
            }
            Err(msg) => {
                self.planned_text = synced_planned_str;
                (None, Some(InspectorAction::ReportValidationError(msg)))
            }
        }
    }

    /// Forces the due draft to match `due_at`.
    pub fn reset_due(&mut self, due_at: Option<&FloatingLocalDateTime>) {
        self.due_text = due_at.map(format_inspector_schedule).unwrap_or_default();
        self.last_synced_due = due_at.cloned();
    }

    /// Forces the estimate draft to match `minutes`.
    pub fn reset_estimate(&mut self, minutes: Option<u32>) {
        self.estimate_text = minutes.map(|m| m.to_string()).unwrap_or_default();
        self.last_synced_estimate = minutes;
    }

    /// Collects pending dirty draft commits without advancing `last_synced_*` baselines until
    /// SQLite persistence actually succeeds, optionally skipping one field that the caller is
    /// about to write explicitly.
    pub fn collect_dirty_actions_except(
        &mut self,
        skip: InspectorDirtySkip,
    ) -> Vec<InspectorAction> {
        let Some(task_id) = self.task_id else {
            return Vec::new();
        };
        let mut actions = Vec::new();

        if skip != InspectorDirtySkip::TaskTitle(task_id) && self.title != self.last_synced_title {
            let trimmed = self.title.trim().to_string();
            if trimmed.is_empty() {
                self.title = self.last_synced_title.clone();
                actions.push(InspectorAction::RevertEmptyTaskTitle);
            } else if trimmed != self.last_synced_title {
                actions.push(InspectorAction::UpdateTaskTitle {
                    task_id,
                    title: trimmed,
                });
            } else {
                self.title = self.last_synced_title.clone();
            }
        }

        let now_local = self
            .last_now_local
            .unwrap_or_else(|| chrono::Local::now().naive_local());
        let default_times = self.default_times;
        let parse_with_clock = |raw: &str, kind: ScheduleKind| {
            parse_schedule_input_with_defaults(raw, kind, now_local, default_times)
        };

        let synced_defer_str = self
            .last_synced_defer
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        if skip != InspectorDirtySkip::TaskDefer(task_id) && self.defer_text != synced_defer_str {
            match parse_with_clock(&self.defer_text, ScheduleKind::Defer) {
                Ok(parsed) => {
                    self.defer_text = parsed
                        .as_ref()
                        .map(format_inspector_schedule)
                        .unwrap_or_default();
                    if parsed != self.last_synced_defer {
                        actions.push(InspectorAction::SetTaskDefer {
                            task_id,
                            defer_at: parsed,
                        });
                    }
                }
                Err(msg) => {
                    self.defer_text = synced_defer_str;
                    actions.push(InspectorAction::ReportValidationError(msg));
                }
            }
        }

        let synced_due_str = self
            .last_synced_due
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        if skip != InspectorDirtySkip::TaskDue(task_id) && self.due_text != synced_due_str {
            match parse_with_clock(&self.due_text, ScheduleKind::Due) {
                Ok(parsed) => {
                    self.due_text = parsed
                        .as_ref()
                        .map(format_inspector_schedule)
                        .unwrap_or_default();
                    if parsed != self.last_synced_due {
                        actions.push(InspectorAction::SetTaskDue {
                            task_id,
                            due_at: parsed,
                        });
                    }
                }
                Err(msg) => {
                    self.due_text = synced_due_str;
                    actions.push(InspectorAction::ReportValidationError(msg));
                }
            }
        }

        let synced_est_str = self
            .last_synced_estimate
            .map(|m| m.to_string())
            .unwrap_or_default();
        if skip != InspectorDirtySkip::TaskEstimate(task_id) && self.estimate_text != synced_est_str
        {
            match parse_estimated_minutes_input(&self.estimate_text) {
                Ok(parsed) => {
                    if parsed != self.last_synced_estimate {
                        actions.push(InspectorAction::SetTaskEstimatedMinutes {
                            task_id,
                            minutes: parsed,
                        });
                    } else {
                        self.estimate_text = synced_est_str;
                    }
                }
                Err(msg) => {
                    self.estimate_text = synced_est_str;
                    actions.push(InspectorAction::ReportValidationError(msg));
                }
            }
        }

        if skip != InspectorDirtySkip::TaskNote(task_id) && self.note != self.last_synced_note {
            actions.push(InspectorAction::UpdateTaskNote {
                task_id,
                note: self.note.clone(),
            });
        }

        if skip != InspectorDirtySkip::TaskPendingTag(task_id)
            && let Some(pending_tag) = self.pending_tag_attach.clone()
        {
            let trimmed = pending_tag.trim().to_string();
            if trimmed.is_empty() {
                self.pending_tag_attach = None;
            } else {
                actions.push(InspectorAction::CreateAndAttachTag {
                    task_id,
                    title: trimmed,
                });
            }
        }

        for tag_id in self.pending_attach_tag_ids.clone() {
            if skip != InspectorDirtySkip::TaskPendingTagAttach(task_id, tag_id) {
                actions.push(InspectorAction::AddTaskTag { task_id, tag_id });
            }
        }

        if skip != InspectorDirtySkip::TaskRepeat(task_id)
            && self.repeat.mode != RepeatModeUi::None
            && self.repeat.interval_text != self.repeat.interval.to_string()
        {
            match parse_repeat_interval_input(&self.repeat.interval_text) {
                Ok(parsed) => {
                    self.repeat.interval_text = parsed.to_string();
                    if parsed != self.repeat.interval {
                        self.repeat.interval = parsed;
                        if let Some(spec) = self.repeat.current_rule() {
                            match spec.to_core_rule() {
                                Ok(rule) => actions.push(InspectorAction::SetTaskRepeatRule {
                                    task_id,
                                    repeat_rule: rule,
                                }),
                                Err(msg) => {
                                    actions.push(InspectorAction::ReportValidationError(msg));
                                }
                            }
                        }
                    }
                }
                Err(msg) => {
                    self.repeat.interval_text = self.repeat.interval.to_string();
                    actions.push(InspectorAction::ReportValidationError(msg));
                }
            }
        }

        actions
    }

    /// Clears cached task drafts when no task is selected.
    pub fn clear(&mut self) {
        *self = Self::default();
    }
}

/// In-memory editable draft buffers for the currently inspected project.
#[derive(Debug, Clone, Default)]
pub struct ProjectInspectorDrafts {
    pub project_id: Option<Uuid>,

    pub title: String,
    pub last_synced_title: String,
    pub title_was_focused: bool,
    pub title_edit_seq: u64,

    pub defer_text: String,
    pub last_synced_defer: Option<FloatingLocalDateTime>,
    pub defer_was_focused: bool,

    pub planned_text: String,
    pub last_synced_planned: Option<FloatingLocalDateTime>,
    pub planned_was_focused: bool,

    pub due_text: String,
    pub last_synced_due: Option<FloatingLocalDateTime>,
    pub due_was_focused: bool,

    pub note: String,
    pub last_synced_note: String,
    pub note_was_focused: bool,
    pub note_edit_seq: u64,

    /// Editable draft for explicit `project.next_review_at` date (`YYYY-MM-DD`, `OPT-29`).
    pub next_review_text: String,
    pub last_synced_next_review: Option<UtcTimestamp>,
    pub next_review_was_focused: bool,

    /// Most recent local clock snapshot injected into [`render_inspector_panel`], used when
    /// flushing dirty natural-language date drafts outside of frame rendering.
    pub last_now_local: Option<NaiveDateTime>,
    /// Most recent default times for date-only input injected into [`render_inspector_panel`],
    /// used alongside [`Self::last_now_local`] when flushing dirty date drafts.
    pub default_times: DefaultTimes,
}

impl ProjectInspectorDrafts {
    /// Returns whether any editable project inspector text input held focus on the previous pass.
    pub const fn has_focused_input(&self) -> bool {
        self.title_was_focused
            || self.defer_was_focused
            || self.planned_was_focused
            || self.due_was_focused
            || self.note_was_focused
            || self.next_review_was_focused
    }

    /// Clears all per-field focus tracking flags (e.g. when the project inspector is not rendered).
    pub fn clear_focus_flags(&mut self) {
        self.title_was_focused = false;
        self.defer_was_focused = false;
        self.planned_was_focused = false;
        self.due_was_focused = false;
        self.note_was_focused = false;
        self.next_review_was_focused = false;
    }

    /// Clears cached project drafts when the bound project is removed or deleted.
    pub fn clear(&mut self) {
        *self = Self::default();
    }

    /// Propagates a newer title draft edited in the main-stage or outline inline editor for the
    /// same project so all editors share a single latest truth.
    pub fn sync_external_title_draft(&mut self, project_id: Uuid, draft: &str, edit_seq: u64) {
        if self.project_id == Some(project_id) && edit_seq >= self.title_edit_seq {
            self.title = draft.to_string();
            self.title_edit_seq = edit_seq;
        }
    }

    /// Propagates a newer note draft edited in the main-stage inline editor for the same project
    /// so all editors share a single latest truth.
    pub fn sync_external_note_draft(&mut self, project_id: Uuid, draft: &str, edit_seq: u64) {
        if self.project_id == Some(project_id) && edit_seq >= self.note_edit_seq {
            self.note = draft.to_string();
            self.note_edit_seq = edit_seq;
        }
    }

    /// Synchronizes draft buffers with `project` without clobbering actively focused fields.
    pub fn sync_from(&mut self, project: &Project) {
        if self.project_id != Some(project.id) {
            self.project_id = Some(project.id);
            self.title = project.title.clone();
            self.last_synced_title = project.title.clone();
            self.title_was_focused = false;
            self.title_edit_seq = 0;

            self.defer_text = project
                .defer_at
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            self.last_synced_defer = project.defer_at.clone();
            self.defer_was_focused = false;

            self.planned_text = project
                .planned_at
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            self.last_synced_planned = project.planned_at.clone();
            self.planned_was_focused = false;

            self.due_text = project
                .due_at
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            self.last_synced_due = project.due_at.clone();
            self.due_was_focused = false;

            let note = project.note.clone().unwrap_or_default();
            self.note = note.clone();
            self.last_synced_note = note;
            self.note_was_focused = false;
            self.note_edit_seq = 0;

            let effective_next = project.next_review_at();
            self.next_review_text = effective_next
                .as_ref()
                .map(format_utc_review_date_input)
                .unwrap_or_default();
            self.last_synced_next_review = effective_next;
            self.next_review_was_focused = false;
            return;
        }

        if !self.title_was_focused
            && self.title == self.last_synced_title
            && self.last_synced_title != project.title
        {
            self.title = project.title.clone();
            self.last_synced_title = project.title.clone();
        }
        let synced_defer_str = self
            .last_synced_defer
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        if !self.defer_was_focused
            && self.defer_text == synced_defer_str
            && self.last_synced_defer != project.defer_at
        {
            self.defer_text = project
                .defer_at
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            self.last_synced_defer = project.defer_at.clone();
        }
        let synced_planned_str = self
            .last_synced_planned
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        if !self.planned_was_focused
            && self.planned_text == synced_planned_str
            && self.last_synced_planned != project.planned_at
        {
            self.planned_text = project
                .planned_at
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            self.last_synced_planned = project.planned_at.clone();
        }
        let synced_due_str = self
            .last_synced_due
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        if !self.due_was_focused
            && self.due_text == synced_due_str
            && self.last_synced_due != project.due_at
        {
            self.due_text = project
                .due_at
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            self.last_synced_due = project.due_at.clone();
        }
        let persisted_note = project.note.clone().unwrap_or_default();
        if !self.note_was_focused
            && self.note == self.last_synced_note
            && self.last_synced_note != persisted_note
        {
            self.note = persisted_note.clone();
            self.last_synced_note = persisted_note;
        }
        let effective_next = project.next_review_at();
        let synced_next_str = self
            .last_synced_next_review
            .as_ref()
            .map(format_utc_review_date_input)
            .unwrap_or_default();
        if !self.next_review_was_focused
            && self.next_review_text == synced_next_str
            && self.last_synced_next_review != effective_next
        {
            self.next_review_text = effective_next
                .as_ref()
                .map(format_utc_review_date_input)
                .unwrap_or_default();
            self.last_synced_next_review = effective_next;
        }
    }

    /// Returns whether the project title draft currently differs from its last saved value.
    pub fn is_title_dirty(&self) -> bool {
        self.title != self.last_synced_title
    }

    /// Returns whether the project note draft currently differs from its last saved value.
    pub fn is_note_dirty(&self) -> bool {
        self.note != self.last_synced_note
    }

    /// Records a successfully persisted project title in SQLite, advancing the saved baseline.
    pub fn mark_title_saved(&mut self, project_id: Uuid, title: &str) {
        if self.project_id == Some(project_id) {
            self.title = title.to_string();
            self.last_synced_title = title.to_string();
        }
    }

    /// Records a successfully persisted project defer schedule in SQLite.
    pub fn mark_defer_saved(&mut self, project_id: Uuid, defer_at: Option<&FloatingLocalDateTime>) {
        if self.project_id == Some(project_id) {
            self.reset_defer(defer_at);
        }
    }

    /// Records a successfully persisted project planned schedule in SQLite (`OPT-17`).
    #[allow(dead_code)]
    pub fn mark_planned_saved(
        &mut self,
        project_id: Uuid,
        planned_at: Option<&FloatingLocalDateTime>,
    ) {
        if self.project_id == Some(project_id) {
            self.reset_planned(planned_at);
        }
    }

    /// Records a successfully persisted project due schedule in SQLite.
    pub fn mark_due_saved(&mut self, project_id: Uuid, due_at: Option<&FloatingLocalDateTime>) {
        if self.project_id == Some(project_id) {
            self.reset_due(due_at);
        }
    }

    /// Records a successfully persisted project note in SQLite, advancing the saved baseline.
    pub fn mark_note_saved(&mut self, project_id: Uuid, note: &str) {
        if self.project_id == Some(project_id) {
            let normalized = if note.trim().is_empty() {
                String::new()
            } else {
                note.to_string()
            };
            self.note = normalized.clone();
            self.last_synced_note = normalized;
        }
    }

    /// Records a successfully persisted project next-review override in SQLite (`OPT-29`).
    #[allow(dead_code)]
    pub fn mark_next_review_saved(
        &mut self,
        project_id: Uuid,
        effective_next_review: Option<&UtcTimestamp>,
    ) {
        if self.project_id == Some(project_id) {
            self.next_review_text = effective_next_review
                .map(format_utc_review_date_input)
                .unwrap_or_default();
            self.last_synced_next_review = effective_next_review.cloned();
        }
    }

    /// Forces the title draft back to `title`.
    pub fn reset_title(&mut self, title: &str) {
        self.title = title.to_string();
        self.last_synced_title = title.to_string();
    }

    /// Forces the defer draft to match `defer_at`.
    pub fn reset_defer(&mut self, defer_at: Option<&FloatingLocalDateTime>) {
        self.defer_text = defer_at.map(format_inspector_schedule).unwrap_or_default();
        self.last_synced_defer = defer_at.cloned();
    }

    /// Forces the planned draft to match `planned_at` (`OPT-17`).
    #[allow(dead_code)]
    pub fn reset_planned(&mut self, planned_at: Option<&FloatingLocalDateTime>) {
        self.planned_text = planned_at
            .map(format_inspector_schedule)
            .unwrap_or_default();
        self.last_synced_planned = planned_at.cloned();
    }

    /// Collects a dirty project planned-date draft commit without advancing `last_synced_planned`
    /// until SQLite persistence succeeds (`OPT-17`).
    #[allow(dead_code)]
    pub fn collect_dirty_planned_action(
        &mut self,
        skip_project_id: Option<Uuid>,
    ) -> (Option<InspectorPlannedAction>, Option<InspectorAction>) {
        let Some(project_id) = self.project_id else {
            return (None, None);
        };
        if skip_project_id == Some(project_id) {
            return (None, None);
        }
        let synced_planned_str = self
            .last_synced_planned
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        if self.planned_text == synced_planned_str {
            return (None, None);
        }
        let now_local = self
            .last_now_local
            .unwrap_or_else(|| chrono::Local::now().naive_local());
        match parse_planned_schedule_input_at(&self.planned_text, now_local, self.default_times) {
            Ok(parsed) => {
                self.planned_text = parsed
                    .as_ref()
                    .map(format_inspector_schedule)
                    .unwrap_or_default();
                if parsed != self.last_synced_planned {
                    (
                        Some(InspectorPlannedAction::SetProjectPlanned {
                            project_id,
                            planned_at: parsed,
                        }),
                        None,
                    )
                } else {
                    (None, None)
                }
            }
            Err(msg) => {
                self.planned_text = synced_planned_str;
                (None, Some(InspectorAction::ReportValidationError(msg)))
            }
        }
    }

    /// Forces the due draft to match `due_at`.
    pub fn reset_due(&mut self, due_at: Option<&FloatingLocalDateTime>) {
        self.due_text = due_at.map(format_inspector_schedule).unwrap_or_default();
        self.last_synced_due = due_at.cloned();
    }

    /// Collects pending dirty draft commits without advancing `last_synced_*` baselines until
    /// SQLite persistence actually succeeds, optionally skipping one field that the caller is
    /// about to write explicitly.
    pub fn collect_dirty_actions_except(
        &mut self,
        skip: InspectorDirtySkip,
    ) -> Vec<InspectorAction> {
        let Some(project_id) = self.project_id else {
            return Vec::new();
        };
        let mut actions = Vec::new();

        if skip != InspectorDirtySkip::ProjectTitle(project_id)
            && self.title != self.last_synced_title
        {
            let trimmed = self.title.trim().to_string();
            if trimmed.is_empty() {
                self.title = self.last_synced_title.clone();
                actions.push(InspectorAction::RevertEmptyProjectTitle);
            } else if trimmed != self.last_synced_title {
                actions.push(InspectorAction::UpdateProjectTitle {
                    project_id,
                    title: trimmed,
                });
            } else {
                self.title = self.last_synced_title.clone();
            }
        }

        let now_local = self
            .last_now_local
            .unwrap_or_else(|| chrono::Local::now().naive_local());

        let synced_defer_str = self
            .last_synced_defer
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        if skip != InspectorDirtySkip::ProjectDefer(project_id)
            && self.defer_text != synced_defer_str
        {
            match parse_schedule_input_with_defaults(
                &self.defer_text,
                ScheduleKind::Defer,
                now_local,
                self.default_times,
            ) {
                Ok(parsed) => {
                    self.defer_text = parsed
                        .as_ref()
                        .map(format_inspector_schedule)
                        .unwrap_or_default();
                    if parsed != self.last_synced_defer {
                        actions.push(InspectorAction::SetProjectDefer {
                            project_id,
                            defer_at: parsed,
                        });
                    }
                }
                Err(msg) => {
                    self.defer_text = synced_defer_str;
                    actions.push(InspectorAction::ReportValidationError(msg));
                }
            }
        }

        let synced_due_str = self
            .last_synced_due
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        if skip != InspectorDirtySkip::ProjectDue(project_id) && self.due_text != synced_due_str {
            match parse_schedule_input_with_defaults(
                &self.due_text,
                ScheduleKind::Due,
                now_local,
                self.default_times,
            ) {
                Ok(parsed) => {
                    self.due_text = parsed
                        .as_ref()
                        .map(format_inspector_schedule)
                        .unwrap_or_default();
                    if parsed != self.last_synced_due {
                        actions.push(InspectorAction::SetProjectDue {
                            project_id,
                            due_at: parsed,
                        });
                    }
                }
                Err(msg) => {
                    self.due_text = synced_due_str;
                    actions.push(InspectorAction::ReportValidationError(msg));
                }
            }
        }

        if skip != InspectorDirtySkip::ProjectNote(project_id) && self.note != self.last_synced_note
        {
            actions.push(InspectorAction::UpdateProjectNote {
                project_id,
                note: self.note.clone(),
            });
        }

        actions
    }
}

/// Complete in-memory state owned by [`crate::FoveaApp`] for the right-hand inspector.
#[derive(Debug, Clone, Default)]
pub struct InspectorState {
    /// When `true` and a context project exists alongside a selected task, shows Project Inspector.
    pub inspect_project_override: bool,
    /// One-shot focus target triggered by clicking `项目`/`标签`/`添加备注` on the blue task card,
    /// or by the `F2` edit-title command (which also focuses a shown project's title).
    pub focus_request: Option<InspectorFocusRequest>,
    pub task_drafts: TaskInspectorDrafts,
    pub project_drafts: ProjectInspectorDrafts,
    /// Pending planned-date schedule mutations (`OPT-17`) drained via [`Self::take_planned_actions`].
    pub pending_planned_actions: Vec<InspectorPlannedAction>,
    /// Persisted visibility flags for optional inspector sections (`OPT-29`).
    pub visible_sections: InspectorVisibleSections,
    /// Pending `OPT-28`/`OPT-29` mutations drained via [`Self::take_ext_actions`].
    pub pending_ext_actions: Vec<InspectorExtAction>,
}

impl InspectorState {
    /// Drains all pending planned-date mutations queued during [`render_inspector_panel`] (`OPT-17`).
    #[allow(dead_code)]
    pub fn take_planned_actions(&mut self) -> Vec<InspectorPlannedAction> {
        std::mem::take(&mut self.pending_planned_actions)
    }

    /// Drains all pending `OPT-28` / `OPT-29` extended inspector mutations queued during
    /// [`render_inspector_panel`].
    #[allow(dead_code)]
    pub fn take_ext_actions(&mut self) -> Vec<InspectorExtAction> {
        std::mem::take(&mut self.pending_ext_actions)
    }

    /// Synchronizes persisted inspector section visibility preferences from `settings` (`OPT-29`).
    #[allow(dead_code)]
    pub fn sync_visible_sections(&mut self, sections: InspectorVisibleSections) {
        self.visible_sections = sections;
    }

    /// Collects all dirty pending draft commits across both task and project inspectors,
    /// optionally skipping one field that the caller is about to write explicitly.
    pub fn collect_all_dirty_actions_except(
        &mut self,
        skip: InspectorDirtySkip,
    ) -> Vec<InspectorAction> {
        let mut actions = self.task_drafts.collect_dirty_actions_except(skip);
        actions.extend(self.project_drafts.collect_dirty_actions_except(skip));
        actions
    }

    /// Collects any dirty planned-date draft commits across both task and project inspectors
    /// (`OPT-17`), returning `(planned_actions, validation_errors)`.
    #[allow(dead_code)]
    pub fn collect_all_dirty_planned_actions(
        &mut self,
        skip_task: Option<Uuid>,
        skip_project: Option<Uuid>,
    ) -> (Vec<InspectorPlannedAction>, Vec<InspectorAction>) {
        let mut planned = Vec::new();
        let mut errors = Vec::new();
        let (task_p, task_err) = self.task_drafts.collect_dirty_planned_action(skip_task);
        if let Some(act) = task_p {
            planned.push(act);
        }
        if let Some(err) = task_err {
            errors.push(err);
        }
        let (proj_p, proj_err) = self
            .project_drafts
            .collect_dirty_planned_action(skip_project);
        if let Some(act) = proj_p {
            planned.push(act);
        }
        if let Some(err) = proj_err {
            errors.push(err);
        }
        (planned, errors)
    }

    /// Clears focus tracking flags across both task and project inspectors.
    pub fn clear_focus_flags(&mut self) {
        self.task_drafts.clear_focus_flags();
        self.project_drafts.clear_focus_flags();
    }
}

/// Read-only cached context passed into [`render_inspector_panel`] on every frame.
pub struct InspectorRenderContext<'a> {
    pub selected_task: Option<&'a TaskItemView>,
    pub context_project: Option<&'a ProjectSummary>,
    pub all_projects: &'a [ProjectSummary],
    pub folders: &'a [Folder],
    pub tags: &'a [TagSummary],
    pub counts: &'a WorkspaceCounts,
    pub journal_mode: &'a str,
    pub now_local: NaiveDateTime,
    pub due_soon_days: u32,
    /// Default times added to date-only defer / planned / due input (Preferences「日期与时间」).
    pub default_times: DefaultTimes,
    pub can_indent_selected_task: bool,
    pub can_outdent_selected_task: bool,
}

/// Resolves which entity should currently be inspected given the selected task, associated/selected
/// project, and the user's explicit project-inspect override flag.
pub fn resolve_inspector_target(
    selected_task: Option<&TaskItemView>,
    context_project: Option<&ProjectSummary>,
    inspect_project_override: bool,
) -> InspectorTarget {
    match (selected_task, context_project) {
        (Some(_), Some(proj)) if inspect_project_override => {
            InspectorTarget::Project(proj.project.id)
        }
        (Some(item), _) => InspectorTarget::Task(item.task.id),
        (None, Some(proj)) => InspectorTarget::Project(proj.project.id),
        (None, None) => InspectorTarget::Empty,
    }
}

/// Renders the entire right-hand grouped card inspector panel and returns any deferred actions.
pub fn render_inspector_panel(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut InspectorState,
    text_edit: &mut TextEditTracker,
    ctx: &InspectorRenderContext<'_>,
) -> Vec<InspectorAction> {
    let mut actions = Vec::new();
    state.task_drafts.last_now_local = Some(ctx.now_local);
    state.project_drafts.last_now_local = Some(ctx.now_local);
    state.task_drafts.default_times = ctx.default_times;
    state.project_drafts.default_times = ctx.default_times;
    let target = resolve_inspector_target(
        ctx.selected_task,
        ctx.context_project,
        state.inspect_project_override,
    );
    let can_switch_mode = ctx.selected_task.is_some() && ctx.context_project.is_some();

    ui.column().fill().bg(palette.inspector_bg).children(|ui| {
        ui.scroll().fill().children(|ui| {
            ui.column().w_fill().px(12).py(6).gap(3).children(|ui| {
                if can_switch_mode {
                    let is_project_mode = matches!(target, InspectorTarget::Project(_));
                    render_inspector_mode_switcher(
                        ui,
                        palette,
                        is_project_mode,
                        ctx.context_project
                            .map(|p| p.project.title.as_str())
                            .unwrap_or("项目"),
                        &mut actions,
                    );
                }

                let sections = state.visible_sections;
                match target {
                    InspectorTarget::Task(_) => {
                        state.project_drafts.clear_focus_flags();
                        if let Some(item) = ctx.selected_task {
                            state.task_drafts.sync_from(&item.task);
                            ui.key(("inspector_task", item.task.id), |ui| {
                                render_task_inspector(
                                    ui,
                                    palette,
                                    &mut state.task_drafts,
                                    &mut state.focus_request,
                                    text_edit,
                                    item,
                                    ctx.all_projects,
                                    ctx.tags,
                                    ctx.now_local,
                                    ctx.due_soon_days,
                                    ctx.can_indent_selected_task,
                                    ctx.can_outdent_selected_task,
                                    sections,
                                    &mut actions,
                                    &mut state.pending_planned_actions,
                                    &mut state.pending_ext_actions,
                                );
                            });
                        }
                    }
                    InspectorTarget::Project(_) => {
                        state.task_drafts.clear_focus_flags();
                        if let Some(summary) = ctx.context_project {
                            state.project_drafts.sync_from(&summary.project);
                            ui.key(("inspector_project", summary.project.id), |ui| {
                                render_project_inspector(
                                    ui,
                                    palette,
                                    &mut state.project_drafts,
                                    &mut state.focus_request,
                                    text_edit,
                                    summary,
                                    ctx.folders,
                                    ctx.now_local,
                                    ctx.due_soon_days,
                                    sections,
                                    &mut actions,
                                    &mut state.pending_planned_actions,
                                    &mut state.pending_ext_actions,
                                );
                            });
                        }
                    }
                    InspectorTarget::Empty => {
                        state.clear_focus_flags();
                        render_empty_inspector(ui, palette, ctx.counts, ctx.journal_mode);
                    }
                }
            });
        });

        // Bottom inspector footer bar with right-aligned `...` section customizer (`OPT-29`)
        render_inspector_footer_bar(
            ui,
            palette,
            target,
            &mut state.visible_sections,
            &mut state.pending_ext_actions,
        );
    });

    actions
}

// ---------------------------------------------------------------------------
// Task Inspector (Sections 1..=7 matching OmniFocus 4 reference screenshot)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_task_inspector(
    ui: &mut Ui<'_>,
    palette: &Palette,
    drafts: &mut TaskInspectorDrafts,
    focus_request: &mut Option<InspectorFocusRequest>,
    text_edit: &mut TextEditTracker,
    item: &TaskItemView,
    all_projects: &[ProjectSummary],
    all_tags: &[TagSummary],
    now_local: NaiveDateTime,
    due_soon_days: u32,
    can_indent: bool,
    can_outdent: bool,
    visible_sections: InspectorVisibleSections,
    actions: &mut Vec<InspectorAction>,
    planned_actions: &mut Vec<InspectorPlannedAction>,
    ext_actions: &mut Vec<InspectorExtAction>,
) {
    let task = &item.task;
    let task_id = task.id;
    let status = task.lifecycle_status();
    let due_urgency = task_urgency(item, now_local, due_soon_days);

    // -----------------------------------------------------------------------
    // 1. Top white rounded adaptive multiline title editing card (`OPT-29`)
    // -----------------------------------------------------------------------
    ui.column()
        .w_fill()
        .p(6)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            let title_rows = estimate_inspector_title_rows(&drafts.title);
            let esc_pressed = drafts.title_was_focused && ui.input().keys.contains(&Key::Escape);
            let out = text_edit.show(
                ui,
                TextFieldKey::InspectorTaskTitle(task_id),
                &mut drafts.title,
                false,
                |ui, buf| {
                    let mut el = ui
                        .text_input(buf)
                        .placeholder("输入任务标题…")
                        .aria_label("检查器任务标题")
                        .w_fill();
                    if title_rows > 1 {
                        el = el.multiline(title_rows);
                    }
                    el.response()
                },
            );
            if *focus_request == Some(InspectorFocusRequest::Title) {
                *focus_request = None;
                ui.focus(&out.response);
            }
            if esc_pressed {
                drafts.reset_title(&task.title);
                drafts.title_was_focused = false;
            } else {
                let newline_submitted = if title_rows > 1
                    && (drafts.title.contains('\n') || drafts.title.contains('\r'))
                {
                    drafts.title = drafts.title.replace(['\r', '\n'], "");
                    true
                } else {
                    false
                };
                drafts.title_was_focused = out.focused && !newline_submitted;

                if out.submitted || newline_submitted || out.blurred {
                    commit_task_title(task, drafts, actions);
                }
            }
        });

    inspector_divider(ui, palette);

    // -----------------------------------------------------------------------
    // 2. `状态` section: 3-segment capsule (Active | Completed | Dropped) + Flag
    // -----------------------------------------------------------------------
    ui.column().w_fill().gap(3).children(|ui| {
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .children(|ui| {
                section_heading(ui, palette, "状态");
                ui.text(task_status_label(status))
                    .text_size(12)
                    .text_color(palette.text_secondary);
            });

        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if let Some(next_status) = task_status_segmented_control(ui, palette, status)
                && next_status != status
            {
                actions.push(InspectorAction::SetTaskStatus {
                    task_id,
                    status: next_status,
                });
            }

            if inspector_task_flag_button(
                ui,
                palette,
                task.flagged,
                item.effective.inherited_flagged,
                item.effective.flag_inheritance_source,
            ) {
                actions.push(InspectorAction::ToggleTaskFlagged { task_id });
            }
        });

        if !task.flagged && item.effective.inherited_flagged {
            let flag_hint = match item.effective.flag_inheritance_source {
                Some(InheritanceSource::ParentTask) => "旗标继承自父任务（点击旗标设为自身标注）",
                Some(InheritanceSource::Project) | None => {
                    "旗标继承自所属项目（点击旗标设为自身标注）"
                }
            };
            ui.row().w_fill().gap(4).items_center().children(|ui| {
                ui.icon(IconName::Flag)
                    .size(11)
                    .text_color(palette.flag_active);
                ui.text(flag_hint)
                    .text_size(11)
                    .text_color(palette.flag_active)
                    .truncate();
            });
        }
    });

    inspector_divider(ui, palette);

    // -----------------------------------------------------------------------
    // 3. `项目` section: Select dropdown (`无` + all projects) + Jump button `↪`
    // -----------------------------------------------------------------------
    ui.column().w_fill().gap(3).children(|ui| {
        section_heading(ui, palette, "项目");
        let project_options = build_project_select_options(all_projects);
        let mut selected_project = task.project_id;

        ui.row().w_fill().gap(8).items_center().children(|ui| {
            let select_resp = ui
                .select(&mut selected_project, &project_options)
                .small()
                .w_fill()
                .aria_label("检查器归属项目")
                .response();
            if *focus_request == Some(InspectorFocusRequest::Project) {
                *focus_request = None;
                ui.focus(&select_resp);
            }
            if select_resp.changed() && selected_project != task.project_id {
                actions.push(InspectorAction::AssignTaskProject {
                    task_id,
                    project_id: selected_project,
                });
            }

            let can_jump = task.project_id.is_some();
            if jump_to_project_button(ui, palette, !can_jump)
                && let Some(project_id) = task.project_id
            {
                actions.push(InspectorAction::JumpToTaskProject {
                    project_id,
                    task_id,
                });
            }
        });
    });

    inspector_divider(ui, palette);

    // -----------------------------------------------------------------------
    // 4. `标签` section: white rounded card with inline tag pills (`×`) + `+` Popover
    // -----------------------------------------------------------------------
    ui.column().w_fill().gap(3).children(|ui| {
        section_heading(ui, palette, "标签");

        ui.column()
            .w_fill()
            .p(6)
            .min_h(34)
            .bg(palette.inspector_card_bg)
            .border(1, palette.inspector_border)
            .rounded(8)
            .children(|ui| {
                let plus_resp = ui.flow().w_fill().gap(6).items_center().children(|ui| {
                    for tag in &item.tags {
                        if tag_pill_chip(ui, palette, &tag.title) {
                            actions.push(InspectorAction::RemoveTaskTag {
                                task_id,
                                tag_id: tag.id,
                            });
                        }
                    }

                    let resp = ui
                        .button("添加标签")
                        .icon(IconName::Plus)
                        .icon_only()
                        .outline()
                        .small()
                        .aria_label("添加任务标签")
                        .tooltip("选择已有标签或输入新建标签")
                        .response();
                    if *focus_request == Some(InspectorFocusRequest::Tags) {
                        *focus_request = None;
                        ui.focus(&resp);
                    }
                    resp
                });

                let popover_open = ui
                    .popover(&plus_resp)
                    .w(244)
                    .align(Align::Start)
                    .children(|ui| {
                        render_tag_picker_popover(
                            ui, palette, drafts, text_edit, item, all_tags, actions,
                        );
                    })
                    .is_some();
                if !popover_open {
                    drafts.tag_input_was_focused = false;
                    drafts.close_tag_popover_requested = false;
                }
            });
    });

    // -----------------------------------------------------------------------
    // 5..6. Schedule sections (`推迟 / 计划 / 截止`), gated by `visible_sections.schedule`
    // -----------------------------------------------------------------------
    if visible_sections.schedule {
        inspector_divider(ui, palette);

        // 5. `推迟` (Defer) section: input + calendar + 5-segment quick bar
        let defer_inherited_hint = (item.effective.effective_defer_at != task.defer_at)
            .then_some(item.effective.effective_defer_at.as_ref())
            .flatten()
            .map(|eff| {
                let source_label = match item.effective.defer_inheritance_source {
                    Some(InheritanceSource::ParentTask) => "父任务",
                    Some(InheritanceSource::Project) | None => "所属项目",
                };
                if task.defer_at.is_none() {
                    format!(
                        "有效继承推迟：{}（来自{source_label}）",
                        format_inspector_schedule(eff)
                    )
                } else {
                    format!(
                        "有效继承推迟：{}（{source_label}推迟更晚）",
                        format_inspector_schedule(eff)
                    )
                }
            });

        let defer_labels = ScheduleSectionLabels {
            heading: "推迟",
            input_aria: "检查器推迟日期",
            calendar_aria: "选择推迟日期",
            time_preset_aria_prefix: "推迟时刻",
            today_aria: "推迟：今天",
            plus_day_aria: "推迟：+1 天",
            plus_week_aria: "推迟：+1 周",
            plus_month_aria: "推迟：+1 个月",
            clear_aria: "清除推迟",
        };

        if let Some(next_defer) = render_schedule_section(
            ui,
            palette,
            ScheduleKind::Defer,
            &defer_labels,
            text_edit,
            TextFieldKey::InspectorTaskDefer(task_id),
            &mut drafts.defer_text,
            &mut drafts.defer_was_focused,
            task.defer_at.as_ref(),
            item.effective.effective_defer_at.as_ref(),
            false,
            defer_inherited_hint.as_deref(),
            TaskUrgency::None,
            now_local,
            drafts.default_times,
            actions,
        ) {
            actions.push(InspectorAction::SetTaskDefer {
                task_id,
                defer_at: next_defer,
            });
        }

        inspector_divider(ui, palette);

        // 5B. `计划` (Planned) section (`OPT-17`, between 推迟 and 截止 matching ui-target.jpg)
        let planned_inherited_hint = (item.effective.effective_planned_at != task.planned_at)
            .then_some(item.effective.effective_planned_at.as_ref())
            .flatten()
            .map(|eff| {
                let source_label = match item.effective.planned_inheritance_source {
                    Some(InheritanceSource::ParentTask) => "父任务",
                    Some(InheritanceSource::Project) | None => "所属项目",
                };
                format!(
                    "有效继承计划：{}（来自{source_label}）",
                    format_inspector_schedule(eff)
                )
            });

        let planned_labels = ScheduleSectionLabels {
            heading: "计划",
            input_aria: "检查器计划日期",
            calendar_aria: "选择计划日期",
            time_preset_aria_prefix: "计划时刻",
            today_aria: "计划：今天",
            plus_day_aria: "计划：+1 天",
            plus_week_aria: "计划：+1 周",
            plus_month_aria: "计划：+1 个月",
            clear_aria: "清除计划",
        };

        if let Some(next_planned) = render_planned_schedule_section(
            ui,
            palette,
            ("inspector_task_planned", task_id),
            &planned_labels,
            &mut drafts.planned_text,
            &mut drafts.planned_was_focused,
            task.planned_at.as_ref(),
            planned_inherited_hint.as_deref(),
            now_local,
            drafts.default_times,
            actions,
        ) {
            planned_actions.push(InspectorPlannedAction::SetTaskPlanned {
                task_id,
                planned_at: next_planned,
            });
        }

        inspector_divider(ui, palette);

        // 6. `截止` (Due) section: input + calendar + overdue/due-soon highlight + quick bar
        let due_inherited_hint = item
            .effective
            .due_inherited
            .then_some(item.effective.effective_due_at.as_ref())
            .flatten()
            .map(|eff| {
                let source_label = match item.effective.due_inheritance_source {
                    Some(InheritanceSource::ParentTask) => "父任务",
                    Some(InheritanceSource::Project) | None => "所属项目",
                };
                if task.due_at.is_none() {
                    format!(
                        "有效继承截止：{}（来自{source_label}）",
                        format_inspector_schedule(eff)
                    )
                } else {
                    format!(
                        "有效继承截止：{}（{source_label}截止更早）",
                        format_inspector_schedule(eff)
                    )
                }
            });

        let due_labels = ScheduleSectionLabels {
            heading: "截止",
            input_aria: "检查器截止日期",
            calendar_aria: "选择截止日期",
            time_preset_aria_prefix: "截止时刻",
            today_aria: "截止：今天",
            plus_day_aria: "截止：+1 天",
            plus_week_aria: "截止：+1 周",
            plus_month_aria: "截止：+1 个月",
            clear_aria: "清除截止",
        };

        if let Some(next_due) = render_schedule_section(
            ui,
            palette,
            ScheduleKind::Due,
            &due_labels,
            text_edit,
            TextFieldKey::InspectorTaskDue(task_id),
            &mut drafts.due_text,
            &mut drafts.due_was_focused,
            task.due_at.as_ref(),
            item.effective.effective_due_at.as_ref(),
            item.effective.due_inherited,
            due_inherited_hint.as_deref(),
            due_urgency,
            now_local,
            drafts.default_times,
            actions,
        ) {
            actions.push(InspectorAction::SetTaskDue {
                task_id,
                due_at: next_due,
            });
        }
    } else {
        drafts.defer_was_focused = false;
        drafts.planned_was_focused = false;
        drafts.due_was_focused = false;
    }

    // -----------------------------------------------------------------------
    // 6B. `重复` (Repeat) section (`F-42` fixed schedule & `F-43` after completion)
    // -----------------------------------------------------------------------
    if visible_sections.repeat {
        inspector_divider(ui, palette);
        for repeat_action in
            render_repeat_inspector_card_with_palette(ui, palette, &mut drafts.repeat)
        {
            match repeat_action {
                RepeatUiAction::ChangeRule(spec) => match spec.to_core_rule() {
                    Ok(repeat_rule) => actions.push(InspectorAction::SetTaskRepeatRule {
                        task_id,
                        repeat_rule,
                    }),
                    Err(msg) => actions.push(InspectorAction::ReportValidationError(msg)),
                },
                RepeatUiAction::ClearRule => actions.push(InspectorAction::SetTaskRepeatRule {
                    task_id,
                    repeat_rule: None,
                }),
                RepeatUiAction::SkipCurrentOccurrence => {
                    actions.push(InspectorAction::SkipTaskRepeatOccurrence { task_id });
                }
                RepeatUiAction::ReportValidationError(msg) => {
                    actions.push(InspectorAction::ReportValidationError(msg));
                }
            }
        }
    } else {
        drafts.repeat.clear_focus_flags();
    }

    // -----------------------------------------------------------------------
    // 7A. `预计时长` section: inline label + minutes input + quick presets (5m|15m|30m|60m|✕)
    // -----------------------------------------------------------------------
    if visible_sections.estimate {
        inspector_divider(ui, palette);
        ui.column().w_fill().gap(2).children(|ui| {
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                ui.text("预计时长")
                    .text_size(12)
                    .font_semibold()
                    .text_color(palette.text_primary);
                let out = text_edit.show(
                    ui,
                    TextFieldKey::InspectorTaskEstimate(task_id),
                    &mut drafts.estimate_text,
                    false,
                    |ui, buf| {
                        ui.text_input(buf)
                            .small()
                            .placeholder("如 30")
                            .aria_label("检查器预计时长分钟数")
                            .w_fill()
                            .response()
                    },
                );
                drafts.estimate_was_focused = out.focused;

                if out.submitted || out.blurred {
                    commit_task_estimate(task, drafts, actions);
                }

                let suffix = task
                    .estimated_minutes
                    .map(format_duration_long)
                    .unwrap_or_else(|| "分钟".to_string());
                ui.text(&suffix)
                    .text_size(11)
                    .text_color(palette.text_muted);
            });

            if let Some(next_minutes) = quick_duration_bar(ui, palette, task.estimated_minutes) {
                actions.push(InspectorAction::SetTaskEstimatedMinutes {
                    task_id,
                    minutes: next_minutes,
                });
            }
        });
    } else {
        drafts.estimate_was_focused = false;
    }

    // -----------------------------------------------------------------------
    // 7B. `备注` section: white rounded multiline Textarea
    // -----------------------------------------------------------------------
    if visible_sections.note {
        inspector_divider(ui, palette);
        ui.column().w_fill().gap(3).children(|ui| {
            section_heading(ui, palette, "备注");
            ui.column()
                .w_fill()
                .p(6)
                .bg(palette.inspector_card_bg)
                .border(1, palette.inspector_border)
                .rounded(8)
                .children(|ui| {
                    let out = text_edit.show(
                        ui,
                        TextFieldKey::InspectorTaskNote(task_id),
                        &mut drafts.note,
                        true,
                        |ui, buf| {
                            ui.textarea(buf)
                                .multiline(3)
                                .placeholder("添加备注…")
                                .aria_label("检查器任务备注")
                                .w_fill()
                                .response()
                        },
                    );
                    if *focus_request == Some(InspectorFocusRequest::Note) {
                        *focus_request = None;
                        ui.focus(&out.response);
                    }
                    drafts.note_was_focused = out.focused;

                    if out.changed || (out.blurred && drafts.note != drafts.last_synced_note) {
                        actions.push(InspectorAction::UpdateTaskNote {
                            task_id,
                            note: drafts.note.clone(),
                        });
                    }

                    let note_urls = extract_note_urls(&drafts.note);
                    if !note_urls.is_empty() {
                        ui.row().w_fill().pt(6).children(|ui| {
                            let pills = render_note_link_pills_with_palette(
                                ui,
                                palette,
                                ("inspector_task_note_links", task_id),
                                &note_urls,
                                false,
                                false,
                            );
                            if let Some(url) = pills.clicked_url {
                                actions.push(InspectorAction::OpenNoteUrl(url));
                            }
                        });
                    }
                });
        });
    } else {
        drafts.note_was_focused = false;
    }

    // -----------------------------------------------------------------------
    // 7C. `提醒` (Per-task fine-grained reminder override card, `OPT-28`)
    // -----------------------------------------------------------------------
    if visible_sections.reminder {
        inspector_divider(ui, palette);
        render_task_reminders_card(ui, palette, task, ext_actions);
    }

    // -----------------------------------------------------------------------
    // 8. `行动组与子动作` section (`F-12` parallel/sequential subtasks & indent/outdent)
    // -----------------------------------------------------------------------
    if visible_sections.subtasks {
        inspector_divider(ui, palette);
        let mut subtask_state = SubtaskControlState {
            order_mode: task.order_mode,
            child_count: item.subtask_count as usize,
            can_indent,
            can_outdent,
        };
        for subtask_action in
            render_subtask_control_bar_with_palette(ui, palette, &mut subtask_state)
        {
            match subtask_action {
                SubtaskControlAction::SetOrderMode(order_mode) => {
                    actions.push(InspectorAction::SetTaskOrderMode {
                        task_id,
                        order_mode,
                    });
                }
                SubtaskControlAction::AddSubtask => {
                    actions.push(InspectorAction::AddSubtask {
                        parent_task_id: task_id,
                    });
                }
                SubtaskControlAction::IndentTask => {
                    actions.push(InspectorAction::IndentTask { task_id });
                }
                SubtaskControlAction::OutdentTask => {
                    actions.push(InspectorAction::OutdentTask { task_id });
                }
            }
        }
    }
}

// ---------------------------------------------------------------------------
// Project Inspector (Full project attribute editing & quick date bars)
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn render_project_inspector(
    ui: &mut Ui<'_>,
    palette: &Palette,
    drafts: &mut ProjectInspectorDrafts,
    focus_request: &mut Option<InspectorFocusRequest>,
    text_edit: &mut TextEditTracker,
    summary: &ProjectSummary,
    folders: &[Folder],
    now_local: NaiveDateTime,
    due_soon_days: u32,
    visible_sections: InspectorVisibleSections,
    actions: &mut Vec<InspectorAction>,
    planned_actions: &mut Vec<InspectorPlannedAction>,
    ext_actions: &mut Vec<InspectorExtAction>,
) {
    let project = &summary.project;
    let project_id = project.id;
    let due_urgency = project_urgency(
        project.status,
        project.due_at.as_ref(),
        now_local,
        due_soon_days,
    );

    // -----------------------------------------------------------------------
    // 1. Top white rounded adaptive multiline project title card (`OPT-29`)
    // -----------------------------------------------------------------------
    ui.column()
        .w_fill()
        .p(8)
        .gap(4)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            ui.row()
                .w_fill()
                .justify_between()
                .items_center()
                .children(|ui| {
                    ui.row().gap(4).items_center().children(|ui| {
                        ui.icon(IconName::Folders)
                            .size(12)
                            .text_color(palette.status_active);
                        ui.text("项目属性")
                            .text_size(11)
                            .font_medium()
                            .text_color(palette.status_active);
                    });
                    ui.text(format!("{} 个剩余动作", summary.remaining_task_count))
                        .text_size(11)
                        .text_color(palette.text_muted);
                });

            let title_rows = estimate_inspector_title_rows(&drafts.title);
            let esc_pressed = drafts.title_was_focused && ui.input().keys.contains(&Key::Escape);
            let out = text_edit.show(
                ui,
                TextFieldKey::InspectorProjectTitle(project_id),
                &mut drafts.title,
                false,
                |ui, buf| {
                    let mut el = ui
                        .text_input(buf)
                        .placeholder("输入项目标题…")
                        .aria_label("检查器项目标题")
                        .w_fill();
                    if title_rows > 1 {
                        el = el.multiline(title_rows);
                    }
                    el.response()
                },
            );
            // `F2` asks for the title of whatever the inspector shows, a project included.
            if *focus_request == Some(InspectorFocusRequest::Title) {
                *focus_request = None;
                ui.focus(&out.response);
            }
            if esc_pressed {
                drafts.reset_title(&project.title);
                drafts.title_was_focused = false;
            } else {
                let newline_submitted = if title_rows > 1
                    && (drafts.title.contains('\n') || drafts.title.contains('\r'))
                {
                    drafts.title = drafts.title.replace(['\r', '\n'], "");
                    true
                } else {
                    false
                };
                drafts.title_was_focused = out.focused && !newline_submitted;

                if out.submitted || newline_submitted || out.blurred {
                    commit_project_title(project, drafts, actions);
                }
            }
        });

    inspector_divider(ui, palette);

    // -----------------------------------------------------------------------
    // 2. Project execution ordering (`F-22`) & auto-complete (`F-24`) card
    // -----------------------------------------------------------------------
    let mut exec_state = ProjectExecutionState {
        project_type: project.project_type,
        completed_by_children: project.auto_complete,
    };
    for exec_action in render_project_execution_card_with_palette(ui, palette, &mut exec_state) {
        match exec_action {
            ProjectExecutionAction::SetProjectType(project_type) => {
                actions.push(InspectorAction::SetProjectType {
                    project_id,
                    project_type,
                });
            }
            ProjectExecutionAction::SetCompletedByChildren(auto_complete) => {
                actions.push(InspectorAction::SetProjectAutoComplete {
                    project_id,
                    auto_complete,
                });
            }
        }
    }

    inspector_divider(ui, palette);

    // -----------------------------------------------------------------------
    // 3. `状态` + Project Flag section
    // -----------------------------------------------------------------------
    ui.column().w_fill().gap(5).children(|ui| {
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .children(|ui| {
                section_heading(ui, palette, "状态");
                ui.text(project_status_label(project.status))
                    .text_size(12)
                    .text_color(palette.text_secondary);
            });

        ui.row().w_fill().gap(8).items_center().children(|ui| {
            if let Some(next_status) = project_status_segmented_control(ui, palette, project.status)
                && next_status != project.status
            {
                actions.push(InspectorAction::SetProjectStatus {
                    project_id,
                    status: next_status,
                });
            }

            if inspector_project_flag_button(ui, palette, project.flagged) {
                actions.push(InspectorAction::ToggleProjectFlagged { project_id });
            }
        });
    });

    inspector_divider(ui, palette);

    // -----------------------------------------------------------------------
    // 4. `文件夹` section: folder selector dropdown
    // -----------------------------------------------------------------------
    ui.column().w_fill().gap(5).children(|ui| {
        section_heading(ui, palette, "文件夹");
        let folder_options = build_folder_select_options(folders);
        let mut selected_folder = project.folder_id;
        let resp = ui
            .select(&mut selected_folder, &folder_options)
            .small()
            .w_fill()
            .aria_label("检查器项目文件夹")
            .response();
        if resp.changed() && selected_folder != project.folder_id {
            actions.push(InspectorAction::AssignProjectFolder {
                project_id,
                folder_id: selected_folder,
            });
        }
    });

    // -----------------------------------------------------------------------
    // 5..6. Project-level Schedule (`推迟 / 计划 / 截止`), gated by `visible_sections.schedule`
    // -----------------------------------------------------------------------
    if visible_sections.schedule {
        inspector_divider(ui, palette);

        let defer_labels = ScheduleSectionLabels {
            heading: "推迟",
            input_aria: "检查器项目推迟日期",
            calendar_aria: "选择项目推迟日期",
            time_preset_aria_prefix: "项目推迟时刻",
            today_aria: "项目推迟：今天",
            plus_day_aria: "项目推迟：+1 天",
            plus_week_aria: "项目推迟：+1 周",
            plus_month_aria: "项目推迟：+1 个月",
            clear_aria: "清除项目推迟",
        };

        if let Some(next_defer) = render_schedule_section(
            ui,
            palette,
            ScheduleKind::Defer,
            &defer_labels,
            text_edit,
            TextFieldKey::InspectorProjectDefer(project_id),
            &mut drafts.defer_text,
            &mut drafts.defer_was_focused,
            project.defer_at.as_ref(),
            project.defer_at.as_ref(),
            false,
            None,
            TaskUrgency::None,
            now_local,
            drafts.default_times,
            actions,
        ) {
            actions.push(InspectorAction::SetProjectDefer {
                project_id,
                defer_at: next_defer,
            });
        }

        inspector_divider(ui, palette);

        let planned_labels = ScheduleSectionLabels {
            heading: "计划",
            input_aria: "检查器项目计划日期",
            calendar_aria: "选择项目计划日期",
            time_preset_aria_prefix: "项目计划时刻",
            today_aria: "项目计划：今天",
            plus_day_aria: "项目计划：+1 天",
            plus_week_aria: "项目计划：+1 周",
            plus_month_aria: "项目计划：+1 个月",
            clear_aria: "清除项目计划",
        };

        if let Some(next_planned) = render_planned_schedule_section(
            ui,
            palette,
            ("inspector_project_planned", project_id),
            &planned_labels,
            &mut drafts.planned_text,
            &mut drafts.planned_was_focused,
            project.planned_at.as_ref(),
            None,
            now_local,
            drafts.default_times,
            actions,
        ) {
            planned_actions.push(InspectorPlannedAction::SetProjectPlanned {
                project_id,
                planned_at: next_planned,
            });
        }

        inspector_divider(ui, palette);

        let due_labels = ScheduleSectionLabels {
            heading: "截止",
            input_aria: "检查器项目截止日期",
            calendar_aria: "选择项目截止日期",
            time_preset_aria_prefix: "项目截止时刻",
            today_aria: "项目截止：今天",
            plus_day_aria: "项目截止：+1 天",
            plus_week_aria: "项目截止：+1 周",
            plus_month_aria: "项目截止：+1 个月",
            clear_aria: "清除项目截止",
        };

        if let Some(next_due) = render_schedule_section(
            ui,
            palette,
            ScheduleKind::Due,
            &due_labels,
            text_edit,
            TextFieldKey::InspectorProjectDue(project_id),
            &mut drafts.due_text,
            &mut drafts.due_was_focused,
            project.due_at.as_ref(),
            project.due_at.as_ref(),
            false,
            Some("项目排期（推迟 / 计划 / 截止）会自动向下继承至子任务"),
            due_urgency,
            now_local,
            drafts.default_times,
            actions,
        ) {
            actions.push(InspectorAction::SetProjectDue {
                project_id,
                due_at: next_due,
            });
        }
    } else {
        drafts.defer_was_focused = false;
        drafts.planned_was_focused = false;
        drafts.due_was_focused = false;
    }

    // -----------------------------------------------------------------------
    // 7. Project `备注` multiline Textarea
    // -----------------------------------------------------------------------
    if visible_sections.note {
        inspector_divider(ui, palette);
        ui.column().w_fill().gap(5).children(|ui| {
            section_heading(ui, palette, "备注");
            ui.column()
                .w_fill()
                .p(6)
                .bg(palette.inspector_card_bg)
                .border(1, palette.inspector_border)
                .rounded(8)
                .children(|ui| {
                    let out = text_edit.show(
                        ui,
                        TextFieldKey::InspectorProjectNote(project_id),
                        &mut drafts.note,
                        true,
                        |ui, buf| {
                            ui.textarea(buf)
                                .multiline(3)
                                .placeholder("添加项目备注…")
                                .aria_label("检查器项目备注")
                                .w_fill()
                                .response()
                        },
                    );
                    drafts.note_was_focused = out.focused;

                    if out.changed || (out.blurred && drafts.note != drafts.last_synced_note) {
                        actions.push(InspectorAction::UpdateProjectNote {
                            project_id,
                            note: drafts.note.clone(),
                        });
                    }

                    let note_urls = extract_note_urls(&drafts.note);
                    if !note_urls.is_empty() {
                        ui.row().w_fill().pt(6).children(|ui| {
                            let pills = render_note_link_pills_with_palette(
                                ui,
                                palette,
                                ("inspector_project_note_links", project_id),
                                &note_urls,
                                false,
                                false,
                            );
                            if let Some(url) = pills.clicked_url {
                                actions.push(InspectorAction::OpenNoteUrl(url));
                            }
                        });
                    }
                });
        });
    } else {
        drafts.note_was_focused = false;
    }

    // -----------------------------------------------------------------------
    // 8. Project `定期检查` (Review cadence, direct next_review_at edit & Mark Reviewed)
    // -----------------------------------------------------------------------
    if visible_sections.review {
        inspector_divider(ui, palette);
        render_project_review_section(
            ui,
            palette,
            drafts,
            project,
            now_local,
            actions,
            ext_actions,
        );
    } else {
        drafts.next_review_was_focused = false;
    }
}

// ---------------------------------------------------------------------------
// Project Review Cadence & Direct Next Review Date Editor (`F-52`, `OPT-29`)
// ---------------------------------------------------------------------------

pub(crate) fn format_utc_review_date_input(ts: &UtcTimestamp) -> String {
    ts.to_datetime()
        .with_timezone(&chrono::Local)
        .format("%Y-%m-%d")
        .to_string()
}

/// Parses a user-entered next review date string (`YYYY-MM-DD` or natural language such as
/// `明天`, `+7d`, `下周一`) into `Option<UtcTimestamp>` (empty -> `None` = resume cadence).
pub fn parse_project_next_review_input_at(
    raw: &str,
    now_local: NaiveDateTime,
) -> Result<Option<UtcTimestamp>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let parsed_local =
        parse_smart_datetime(trimmed, now_local, DefaultClockPolicy::DeferStartOfDay).map_err(
            |_| "无法识别下次检查日期，支持格式如 2026-12-20、明天、+7d 或 下周一。".to_string(),
        )?;
    let utc_dt = chrono::Local
        .from_local_datetime(&parsed_local.to_naive())
        .earliest()
        .map(|dt| dt.with_timezone(&chrono::Utc))
        .unwrap_or_else(|| parsed_local.to_naive().and_utc());
    let ts = UtcTimestamp::from_datetime(utc_dt).map_err(|err| err.to_string())?;
    Ok(Some(ts))
}

pub(crate) fn format_project_review_dates_in_tz<Tz: chrono::TimeZone>(
    project: &Project,
    tz: &Tz,
) -> (String, Option<String>) {
    let last_reviewed_label = match &project.last_reviewed_at {
        Some(ts) => format!(
            "上次检查：{}",
            crate::review_ui::format_utc_timestamp_in_tz(ts, tz)
        ),
        None => "上次检查：从未检查".to_string(),
    };
    let next_review_hint = project.next_review_at().map(|ts| {
        format!(
            "下次检查：{}",
            crate::review_ui::format_utc_timestamp_in_tz(&ts, tz)
        )
    });
    (last_reviewed_label, next_review_hint)
}

#[allow(clippy::too_many_arguments)]
fn render_project_review_section(
    ui: &mut Ui<'_>,
    palette: &Palette,
    drafts: &mut ProjectInspectorDrafts,
    project: &Project,
    now_local: NaiveDateTime,
    actions: &mut Vec<InspectorAction>,
    ext_actions: &mut Vec<InspectorExtAction>,
) {
    const PRESETS: [(u32, &str, &str); 4] = [
        (3, "3天", "项目检查周期：每 3 天"),
        (7, "1周", "项目检查周期：每 1 周"),
        (14, "2周", "项目检查周期：每 2 周"),
        (30, "1月", "项目检查周期：每 1 个月"),
    ];

    let project_id = project.id;
    let (last_reviewed_label, next_review_hint) =
        format_project_review_dates_in_tz(project, &chrono::Local);
    let cadence_label = match project.review_interval_days {
        Some(days) => format!("检查周期（每 {days} 天）"),
        None => "检查周期（已关闭）".to_string(),
    };

    ui.column().w_fill().gap(5).children(|ui| {
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .gap(6)
            .children(|ui| {
                section_heading(ui, palette, &cadence_label);
                ui.text(&last_reviewed_label)
                    .text_size(11)
                    .text_color(palette.text_muted)
                    .truncate();
            });

        // 5-segment cadence bar: 3天 | 1周 | 2周 | 1月 | ✕ (关闭)
        ui.row()
            .w_fill()
            .h(26)
            .p(1)
            .bg(palette.inspector_field_bg)
            .rounded(6)
            .items_center()
            .children(|ui| {
                for (idx, &(days, label, aria)) in PRESETS.iter().enumerate() {
                    if idx > 0 {
                        let prev_active = project.review_interval_days == Some(PRESETS[idx - 1].0);
                        let this_active = project.review_interval_days == Some(days);
                        let div_color = if prev_active || this_active {
                            COLOR_TRANSPARENT
                        } else {
                            palette.inspector_seg_divider
                        };
                        ui.container(Style::default().w(1).h(12).bg(div_color));
                    }
                    let active = project.review_interval_days == Some(days);
                    if segment_text_button(
                        ui,
                        palette,
                        label,
                        aria,
                        &format!("每 {days} 天检查一次"),
                        active,
                        false,
                        46.0,
                        24.0,
                    ) && !active
                    {
                        actions.push(InspectorAction::SetProjectReviewInterval {
                            project_id,
                            review_interval_days: Some(days),
                        });
                    }
                }

                ui.container(
                    Style::default()
                        .w(1)
                        .h(12)
                        .bg(palette.inspector_seg_divider),
                );
                if quick_clear_segment_button(
                    ui,
                    palette,
                    "关闭项目定期检查",
                    "关闭定期检查",
                    project.review_interval_days.is_none(),
                ) {
                    actions.push(InspectorAction::SetProjectReviewInterval {
                        project_id,
                        review_interval_days: None,
                    });
                }
            });

        // Interactive `下次检查日期` selector + calendar picker + `[恢复按周期推算]` (`OPT-29`)
        if !project.status.is_closed() {
            ui.row().w_fill().gap(6).items_center().children(|ui| {
                ui.text("下次检查")
                    .text_size(11.5)
                    .font_medium()
                    .text_color(palette.text_secondary);

                let resp = ui.key(("inspector_project_next_review", project_id), |ui| {
                    ui.text_input(&mut drafts.next_review_text)
                        .small()
                        .w_fill()
                        .placeholder("YYYY-MM-DD / +7d")
                        .aria_label("检查器项目下次检查日期")
                        .response()
                });
                let focused = resp.focused();
                let blurred = drafts.next_review_was_focused && !focused;
                drafts.next_review_was_focused = focused;

                if resp.submitted() || blurred {
                    match parse_project_next_review_input_at(&drafts.next_review_text, now_local) {
                        Ok(parsed) => {
                            let canonical = parsed
                                .as_ref()
                                .map(format_utc_review_date_input)
                                .unwrap_or_default();
                            drafts.next_review_text = canonical;
                            if parsed != project.next_review_at {
                                ext_actions.push(InspectorExtAction::SetProjectNextReviewAt {
                                    project_id,
                                    next_review_at: parsed,
                                });
                            }
                        }
                        Err(msg) => {
                            drafts.next_review_text = project
                                .next_review_at()
                                .as_ref()
                                .map(format_utc_review_date_input)
                                .unwrap_or_default();
                            actions.push(InspectorAction::ReportValidationError(msg));
                        }
                    }
                }

                let cal_btn = ui
                    .button("选择下次检查日期")
                    .icon(IconName::Calendar)
                    .icon_only()
                    .outline()
                    .small()
                    .aria_label("选择项目下次检查日期")
                    .tooltip("打开日历直接修改下次检查日期")
                    .response();

                ui.popover(&cal_btn).align(Align::End).children(|ui| {
                    let mut picked = project.next_review_at().and_then(|ts| {
                        let local = ts.to_datetime().with_timezone(&chrono::Local).date_naive();
                        Date::new(local.year(), local.month() as u8, local.day() as u8)
                    });
                    if ui.calendar(&mut picked).changed()
                        && let Some(cdate) = picked
                        && let Some(nd) = NaiveDate::from_ymd_opt(
                            cdate.year(),
                            u32::from(cdate.month()),
                            u32::from(cdate.day()),
                        )
                    {
                        let local_dt = nd.and_hms_opt(0, 0, 0).unwrap_or(now_local);
                        let utc_dt = chrono::Local
                            .from_local_datetime(&local_dt)
                            .earliest()
                            .map(|dt| dt.with_timezone(&chrono::Utc))
                            .unwrap_or_else(|| local_dt.and_utc());
                        if let Ok(ts) = UtcTimestamp::from_datetime(utc_dt) {
                            drafts.next_review_text = format_utc_review_date_input(&ts);
                            ext_actions.push(InspectorExtAction::SetProjectNextReviewAt {
                                project_id,
                                next_review_at: Some(ts),
                            });
                            ui.close_popover();
                        }
                    }
                });
            });

            if project.next_review_at.is_some() {
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .gap(6)
                    .children(|ui| {
                        ui.text("已手动覆盖下次检查日期")
                            .text_size(11)
                            .text_color(palette.toolbar_active_fg)
                            .truncate();
                        if ui
                            .button("恢复按周期推算")
                            .outline()
                            .small()
                            .aria_label("恢复按周期推算下次检查日期")
                            .clicked()
                        {
                            ext_actions.push(InspectorExtAction::SetProjectNextReviewAt {
                                project_id,
                                next_review_at: None,
                            });
                        }
                    });
            }
        }

        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .gap(6)
            .children(|ui| {
                if let Some(hint) = &next_review_hint {
                    ui.text(hint)
                        .text_size(11)
                        .text_color(palette.text_secondary)
                        .truncate();
                } else {
                    ui.text("已关闭该项目的定期检查提醒")
                        .text_size(11)
                        .text_color(palette.text_muted)
                        .truncate();
                }

                if !project.status.is_closed()
                    && ui
                        .button("标记已检查")
                        .outline()
                        .small()
                        .aria_label("检查器标记项目已检查")
                        .clicked()
                {
                    actions.push(InspectorAction::MarkProjectReviewed { project_id });
                }
            });
    });
}

// ---------------------------------------------------------------------------
// Adaptive Multiline Title Sizing, Per-Task Reminders Card & Bottom `...` Footer (`OPT-28`, `OPT-29`)
// ---------------------------------------------------------------------------

/// Estimates how many display lines the inspector's top title box needs (`1..=4`).
///
/// Short titles (`<= 32` narrow display columns, roughly 16 CJK or 32 ASCII chars) stay compact on
/// a single row (`Role::TextInput`), while longer titles automatically expand to `2..=4` wrapped
/// lines so the full title remains visible without horizontal truncation (`OPT-29`).
pub fn estimate_inspector_title_rows(title: &str) -> u32 {
    let mut cols: u32 = 0;
    for ch in title.chars() {
        if ch == '\n' || ch == '\r' {
            continue;
        }
        cols += if ch.is_ascii() { 1 } else { 2 };
    }
    if cols <= 32 {
        1
    } else {
        cols.div_ceil(28).clamp(2, 4)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TaskReminderModeUi {
    FollowGlobal,
    Custom,
    Muted,
}

impl TaskReminderModeUi {
    const ALL: [Self; 3] = [Self::FollowGlobal, Self::Custom, Self::Muted];

    const fn label(self) -> &'static str {
        match self {
            Self::FollowGlobal => "跟随默认",
            Self::Custom => "自定义",
            Self::Muted => "静音",
        }
    }
}

fn render_task_reminders_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    task: &Task,
    ext_actions: &mut Vec<InspectorExtAction>,
) {
    let task_id = task.id;
    let parsed_cfg =
        TaskNotificationConfig::from_json_opt(task.notification_offsets_json.as_deref());
    let mode = match &parsed_cfg {
        None => TaskReminderModeUi::FollowGlobal,
        Some(cfg) if cfg.muted => TaskReminderModeUi::Muted,
        Some(_) => TaskReminderModeUi::Custom,
    };
    let status_text = match &parsed_cfg {
        None => "跟随全局默认".to_string(),
        Some(cfg) => cfg.summary_zh(),
    };
    let accent = palette.toolbar_active_fg;

    ui.column()
        .w_fill()
        .p(8)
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
                    ui.row().gap(5).items_center().children(|ui| {
                        ui.icon(IconName::Bell).size(13).text_color(match mode {
                            TaskReminderModeUi::Custom => accent,
                            TaskReminderModeUi::FollowGlobal => palette.text_secondary,
                            TaskReminderModeUi::Muted => palette.text_muted,
                        });
                        ui.text("提醒")
                            .text_size(13)
                            .font_semibold()
                            .text_color(palette.text_primary);
                    });
                    ui.text(&status_text)
                        .text_size(11)
                        .font_medium()
                        .text_color(match mode {
                            TaskReminderModeUi::Custom => accent,
                            TaskReminderModeUi::FollowGlobal => palette.text_muted,
                            TaskReminderModeUi::Muted => palette.text_muted,
                        })
                        .truncate();
                });

            // 3-segment mode capsule: `跟随默认 | 自定义 | 静音`
            ui.row()
                .w_fill()
                .h(26)
                .p(1)
                .bg(palette.inspector_field_bg)
                .rounded(6)
                .items_center()
                .children(|ui| {
                    for (idx, &seg) in TaskReminderModeUi::ALL.iter().enumerate() {
                        if idx > 0 {
                            let prev_active = TaskReminderModeUi::ALL[idx - 1] == mode;
                            let this_active = seg == mode;
                            let div_color = if prev_active || this_active {
                                COLOR_TRANSPARENT
                            } else {
                                palette.inspector_seg_divider
                            };
                            ui.container(Style::default().w(1).h(12).bg(div_color));
                        }
                        let aria = match seg {
                            TaskReminderModeUi::FollowGlobal => "任务提醒：跟随全局默认",
                            TaskReminderModeUi::Custom => "任务提醒：自定义",
                            TaskReminderModeUi::Muted => "任务提醒：静音",
                        };
                        let tip = match seg {
                            TaskReminderModeUi::FollowGlobal => "跟随偏好设置中的全局默认提醒策略",
                            TaskReminderModeUi::Custom => "为当前任务单独指定提醒偏移与时机",
                            TaskReminderModeUi::Muted => "静音此任务的所有本地提醒",
                        };
                        if segment_text_button(
                            ui,
                            palette,
                            seg.label(),
                            aria,
                            tip,
                            seg == mode,
                            false,
                            68.0,
                            24.0,
                        ) && seg != mode
                        {
                            let next_json = match seg {
                                TaskReminderModeUi::FollowGlobal => None,
                                TaskReminderModeUi::Custom => {
                                    TaskNotificationConfig::default().to_json_string().ok()
                                }
                                TaskReminderModeUi::Muted => {
                                    TaskNotificationConfig::muted().to_json_string().ok()
                                }
                            };
                            ext_actions.push(InspectorExtAction::SetTaskNotificationOffsets {
                                task_id,
                                notification_offsets_json: next_json,
                            });
                        }
                    }
                });

            if let Some(cfg) = parsed_cfg
                && !cfg.muted
            {
                ui.flow().w_fill().gap(5).children(|ui| {
                    for &lead in &STANDARD_REMINDER_LEAD_MINUTES {
                        let short = format_reminder_lead_short(lead);
                        let zh = format_reminder_lead_zh(lead);
                        let label = format!("+{short}");
                        let aria = format!("任务提醒：提前 {zh}");
                        let tip = format!("在截止前 {zh} 提醒此任务");
                        let active = cfg.has_before_due_lead(lead);
                        if reminder_toggle_pill(ui, palette, accent, &label, &aria, &tip, active) {
                            let mut next = cfg.clone();
                            next.toggle_before_due_lead(lead);
                            if let Ok(json) = next.to_json_string() {
                                ext_actions.push(InspectorExtAction::SetTaskNotificationOffsets {
                                    task_id,
                                    notification_offsets_json: Some(json),
                                });
                            }
                        }
                    }

                    if reminder_toggle_pill(
                        ui,
                        palette,
                        accent,
                        "推迟到达",
                        "任务提醒：推迟到达",
                        "当此任务到达推迟时间变为可执行时触发提醒",
                        cfg.notify_on_defer,
                    ) {
                        let mut next = cfg.clone();
                        next.notify_on_defer = !next.notify_on_defer;
                        if let Ok(json) = next.to_json_string() {
                            ext_actions.push(InspectorExtAction::SetTaskNotificationOffsets {
                                task_id,
                                notification_offsets_json: Some(json),
                            });
                        }
                    }

                    if reminder_toggle_pill(
                        ui,
                        palette,
                        accent,
                        "计划到达",
                        "任务提醒：计划到达",
                        "当此任务到达计划日期时触发提醒",
                        cfg.notify_on_planned,
                    ) {
                        let mut next = cfg.clone();
                        next.notify_on_planned = !next.notify_on_planned;
                        if let Ok(json) = next.to_json_string() {
                            ext_actions.push(InspectorExtAction::SetTaskNotificationOffsets {
                                task_id,
                                notification_offsets_json: Some(json),
                            });
                        }
                    }
                });
            }
        });
}

fn reminder_toggle_pill(
    ui: &mut Ui<'_>,
    palette: &Palette,
    accent: Color,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    active: bool,
) -> bool {
    const HEIGHT: f32 = 22.0;
    let est_w = (label.chars().count() as f32 * 9.5 + 16.0).clamp(44.0, 120.0);
    let resp = focusable_button_canvas(ui, est_w, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if active { "已开启" } else { "未开启" })
        .rounded(999)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { est_w };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let (bg, border, fg) = if active {
                let fill = if pressed {
                    accent.mix(COLOR_BLACK, 0.14)
                } else if hovered {
                    accent.mix(COLOR_WHITE, 0.10)
                } else {
                    accent
                };
                (fill, accent, COLOR_WHITE)
            } else {
                let fill = if pressed {
                    palette.inspector_seg_pressed_bg
                } else if hovered {
                    palette.inspector_seg_hover_bg
                } else {
                    palette.inspector_pill_bg
                };
                (fill, palette.inspector_border, palette.text_secondary)
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), h / 2.0, border);
            p.rounded(
                Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                (h - 2.0) / 2.0,
                bg,
            );
            let font = if active {
                Font::ui(10.5).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(10.5).weight(FontWeight::MEDIUM)
            };
            let tw = p.measure(font, label);
            let tx = ((w - tw) / 2.0).max(4.0);
            let ty = ((h - 12.0) / 2.0).max(2.0);
            p.text(font, (tx, ty), label, fg);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

fn render_inspector_footer_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    target: InspectorTarget,
    visible_sections: &mut InspectorVisibleSections,
    ext_actions: &mut Vec<InspectorExtAction>,
) {
    let hidden_count = visible_sections.hidden_count();
    let status_hint = if hidden_count > 0 {
        format!("已隐藏 {hidden_count} 个区段")
    } else {
        match target {
            InspectorTarget::Task(_) => "任务检查器".to_string(),
            InspectorTarget::Project(_) => "项目检查器".to_string(),
            InspectorTarget::Empty => "检查器".to_string(),
        }
    };

    inspector_divider(ui, palette);

    ui.row()
        .w_fill()
        .h(30)
        .px(10)
        .justify_between()
        .items_center()
        .bg(palette.inspector_bg)
        .children(|ui| {
            ui.text(&status_hint)
                .text_size(11)
                .text_color(if hidden_count > 0 {
                    palette.toolbar_active_fg
                } else {
                    palette.text_muted
                })
                .truncate();

            let more_resp = focusable_button_canvas(ui, 28, 22, &[Key::Space, Key::Enter])
                .aria_role(Role::Button)
                .aria_label("定制检查器显示区段")
                .aria_value(if hidden_count > 0 {
                    "部分区段已隐藏"
                } else {
                    "全部区段已显示"
                })
                .rounded(5)
                .paint(|p| {
                    let hovered = p.response().hovered();
                    let pressed = p.response().pressed();
                    let bg = if pressed {
                        palette.inspector_seg_pressed_bg
                    } else if hovered {
                        palette.inspector_seg_hover_bg
                    } else {
                        COLOR_TRANSPARENT
                    };
                    p.rounded(Rect::new(0.0, 0.0, 28.0, 22.0), 5.0, bg);
                    let dot_color = if hidden_count > 0 {
                        palette.toolbar_active_fg
                    } else if hovered {
                        palette.text_primary
                    } else {
                        palette.text_secondary
                    };
                    for dx in [8.0_f32, 14.0, 20.0] {
                        p.rounded(Rect::new(dx - 1.5, 9.5, 3.0, 3.0), 1.5, dot_color);
                    }
                });
            if more_resp.hovered() {
                ui.set_cursor(CursorIcon::Pointer);
            }
            ui.tooltip(&more_resp, "自定义显示或隐藏检查器区段");

            ui.popover(&more_resp)
                .w(212)
                .align(Align::End)
                .children(|ui| {
                    ui.column().w_fill().gap(4).children(|ui| {
                        ui.text("自定义检查器区段")
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_primary);

                        type SectionToggleItem = (
                            &'static str,
                            &'static str,
                            bool,
                            fn(&mut InspectorVisibleSections),
                        );
                        let items: [SectionToggleItem; 7] = [
                            (
                                "排期（推迟 / 计划 / 截止）",
                                "检查器区段：排期",
                                visible_sections.schedule,
                                |s| s.schedule = !s.schedule,
                            ),
                            (
                                "重复",
                                "检查器区段：重复",
                                visible_sections.repeat,
                                |s| s.repeat = !s.repeat,
                            ),
                            (
                                "预计时长",
                                "检查器区段：预计时长",
                                visible_sections.estimate,
                                |s| s.estimate = !s.estimate,
                            ),
                            (
                                "提醒",
                                "检查器区段：提醒",
                                visible_sections.reminder,
                                |s| s.reminder = !s.reminder,
                            ),
                            (
                                "备注",
                                "检查器区段：备注",
                                visible_sections.note,
                                |s| s.note = !s.note,
                            ),
                            (
                                "行动组与子动作",
                                "检查器区段：行动组",
                                visible_sections.subtasks,
                                |s| s.subtasks = !s.subtasks,
                            ),
                            (
                                "项目定期检查",
                                "检查器区段：定期检查",
                                visible_sections.review,
                                |s| s.review = !s.review,
                            ),
                        ];

                        for (label, aria, checked, toggle_fn) in items {
                            if inspector_section_toggle_row(ui, palette, label, aria, checked) {
                                toggle_fn(visible_sections);
                                ext_actions.push(InspectorExtAction::SetVisibleSections(
                                    *visible_sections,
                                ));
                            }
                        }

                        if visible_sections.hidden_count() > 0 {
                            inspector_divider(ui, palette);
                            if ui
                                .button("全部显示")
                                .outline()
                                .small()
                                .w_fill()
                                .aria_label("恢复显示全部检查器区段")
                                .clicked()
                            {
                                visible_sections.show_all();
                                ext_actions.push(InspectorExtAction::SetVisibleSections(
                                    *visible_sections,
                                ));
                            }
                        }
                    });
                });
        });
}

fn inspector_section_toggle_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    label: &str,
    aria_label: &str,
    checked: bool,
) -> bool {
    let resp = focusable_button_canvas(ui, Sizing::FILL, 24, &[Key::Space, Key::Enter])
        .aria_role(Role::CheckBox)
        .aria_label(aria_label)
        .aria_value(if checked { "已显示" } else { "已隐藏" })
        .rounded(5)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { 196.0 };
            let h = if raw_h > 1.0 { raw_h } else { 24.0 };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            if pressed {
                p.rounded(Rect::new(0.0, 0.0, w, h), 5.0, palette.toolbar_pressed);
            } else if hovered {
                p.rounded(Rect::new(0.0, 0.0, w, h), 5.0, palette.outline_hover);
            }

            let box_rect = Rect::new(6.0, (h - 13.0) / 2.0, 13.0, 13.0);
            if checked {
                p.rounded(box_rect, 3.5, palette.toolbar_active_fg);
                p.icon(
                    IconName::Check,
                    Rect::new(7.5, (h - 10.0) / 2.0, 10.0, 10.0),
                    COLOR_WHITE,
                );
            } else {
                p.rounded(box_rect, 3.5, palette.inspector_border);
                p.rounded(
                    Rect::new(7.0, (h - 11.0) / 2.0, 11.0, 11.0),
                    2.5,
                    palette.inspector_card_bg,
                );
            }

            let font = Font::ui(11.5);
            let fg = if checked {
                palette.text_primary
            } else {
                palette.text_muted
            };
            p.text(font, (25.0, (h - 13.5) / 2.0), label, fg);
        });
    if resp.rect().w <= 0.0 {
        ui.request_repaint();
    }
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

// ---------------------------------------------------------------------------
// Empty Inspector (Workspace overview when neither task nor project selected)
// ---------------------------------------------------------------------------

fn render_empty_inspector(
    ui: &mut Ui<'_>,
    palette: &Palette,
    counts: &WorkspaceCounts,
    journal_mode: &str,
) {
    ui.column()
        .w_fill()
        .p(14)
        .gap(6)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            ui.text("检查器")
                .text_size(14)
                .font_semibold()
                .text_color(palette.text_primary);
            ui.text("选中任意任务或项目后，可在此直接编辑标题、状态、归属、标签、排期、预计时长与备注。")
                .text_size(12)
                .text_color(palette.text_secondary);
        });

    ui.column()
        .w_fill()
        .p(12)
        .gap(6)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            ui.text("工作区概览")
                .text_size(12)
                .font_semibold()
                .text_color(palette.text_secondary);
            summary_kv_row(ui, palette, "收件箱活跃任务", counts.inbox_tasks);
            summary_kv_row(ui, palette, "活跃项目", counts.active_projects);
            summary_kv_row(ui, palette, "活跃标签", counts.active_tags);
            summary_kv_row(ui, palette, "已标注任务", counts.flagged_tasks);
            summary_kv_row(
                ui,
                palette,
                "本地存储",
                format_args!("SQLite {journal_mode} · v{}", counts.schema_version),
            );
        });
}

// ---------------------------------------------------------------------------
// Shared Inspector Widgets & Helpers
// ---------------------------------------------------------------------------

fn render_inspector_mode_switcher(
    ui: &mut Ui<'_>,
    palette: &Palette,
    is_project_mode: bool,
    project_title: &str,
    actions: &mut Vec<InspectorAction>,
) {
    ui.row()
        .w_fill()
        .h(26)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .items_center()
        .children(|ui| {
            if segment_text_button(
                ui,
                palette,
                "任务属性",
                "切换到任务检查器",
                "查看并编辑当前选中任务的属性",
                !is_project_mode,
                false,
                110.0,
                22.0,
            ) && is_project_mode
            {
                actions.push(InspectorAction::SwitchToTaskMode);
            }

            if segment_text_button(
                ui,
                palette,
                "检查项目",
                "切换到项目检查器",
                &format!("查看并编辑所属项目「{project_title}」的属性"),
                is_project_mode,
                false,
                110.0,
                22.0,
            ) && !is_project_mode
            {
                actions.push(InspectorAction::SwitchToProjectMode);
            }
        });
}

fn section_heading(ui: &mut Ui<'_>, palette: &Palette, title: &str) {
    ui.text(title)
        .text_size(13)
        .font_semibold()
        .text_color(palette.text_primary);
}

fn inspector_divider(ui: &mut Ui<'_>, palette: &Palette) {
    ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));
}

fn summary_kv_row(ui: &mut Ui<'_>, palette: &Palette, label: &str, value: impl std::fmt::Display) {
    ui.row()
        .w_fill()
        .gap(8)
        .justify_between()
        .items_center()
        .children(|ui| {
            ui.text(label).text_size(12).text_color(palette.text_muted);
            ui.text(value)
                .text_size(12)
                .mono()
                .text_color(palette.text_secondary)
                .truncate();
        });
}

fn commit_task_title(
    task: &Task,
    drafts: &mut TaskInspectorDrafts,
    actions: &mut Vec<InspectorAction>,
) {
    let trimmed = drafts.title.trim().to_string();
    if trimmed.is_empty() {
        drafts.reset_title(&task.title);
        actions.push(InspectorAction::RevertEmptyTaskTitle);
    } else if trimmed != task.title {
        actions.push(InspectorAction::UpdateTaskTitle {
            task_id: task.id,
            title: trimmed,
        });
    } else {
        drafts.reset_title(&task.title);
    }
}

fn commit_task_estimate(
    task: &Task,
    drafts: &mut TaskInspectorDrafts,
    actions: &mut Vec<InspectorAction>,
) {
    match parse_estimated_minutes_input(&drafts.estimate_text) {
        Ok(parsed) => {
            if parsed != task.estimated_minutes {
                actions.push(InspectorAction::SetTaskEstimatedMinutes {
                    task_id: task.id,
                    minutes: parsed,
                });
            } else {
                drafts.reset_estimate(task.estimated_minutes);
            }
        }
        Err(msg) => {
            drafts.reset_estimate(task.estimated_minutes);
            actions.push(InspectorAction::ReportValidationError(msg));
        }
    }
}

fn commit_project_title(
    project: &Project,
    drafts: &mut ProjectInspectorDrafts,
    actions: &mut Vec<InspectorAction>,
) {
    let trimmed = drafts.title.trim().to_string();
    if trimmed.is_empty() {
        drafts.reset_title(&project.title);
        actions.push(InspectorAction::RevertEmptyProjectTitle);
    } else if trimmed != project.title {
        actions.push(InspectorAction::UpdateProjectTitle {
            project_id: project.id,
            title: trimmed,
        });
    } else {
        drafts.reset_title(&project.title);
    }
}

/// Tag picker popover content: search/create input + scrollable toggleable tag list.
fn render_tag_picker_popover(
    ui: &mut Ui<'_>,
    palette: &Palette,
    drafts: &mut TaskInspectorDrafts,
    text_edit: &mut TextEditTracker,
    item: &TaskItemView,
    all_tags: &[TagSummary],
    actions: &mut Vec<InspectorAction>,
) {
    if std::mem::take(&mut drafts.close_tag_popover_requested) {
        drafts.tag_input_was_focused = false;
        ui.close_popover();
        return;
    }

    let task_id = item.task.id;
    let input_out = text_edit.show(
        ui,
        TextFieldKey::InspectorTaskTagInput(task_id),
        &mut drafts.new_tag_draft,
        false,
        |ui, buf| {
            ui.text_input(buf)
                .small()
                .placeholder("搜索或输入新标签名回车…")
                .aria_label("检查器标签输入")
                .w_fill()
                .response()
        },
    );
    drafts.tag_input_was_focused = input_out.focused;

    let trimmed = drafts.new_tag_draft.trim().to_string();
    // Modifying the tag search/filter text abandons any previously failed create submission so a
    // search prefix (e.g. "研" typed to locate an existing tag) is never mistaken for a submitted
    // new-tag creation request.
    if input_out.changed && !input_out.submitted {
        drafts.pending_tag_attach = None;
    }

    let needle = trimmed.to_lowercase();
    let exact_existing = all_tags.iter().find(|s| s.tag.title == trimmed);

    // Always route Enter submit through the single-transaction SQLite `ensure_and_attach_tag_to_task`
    // path so concurrent tag deletion or creation from another connection resolves atomically.
    // Record `pending_tag_attach` immediately on explicit submission and never clear `new_tag_draft`
    // or close the popover until SQLite confirms persistence, so transient write locks preserve the
    // submitted tag for retry on flush, view switches, Ctrl+N, or window close.
    if input_out.submitted && !trimmed.is_empty() {
        drafts.pending_tag_attach = Some(trimmed.clone());
        actions.push(InspectorAction::CreateAndAttachTag {
            task_id,
            title: trimmed,
        });
        return;
    }

    if !trimmed.is_empty()
        && exact_existing.is_none()
        && ui
            .button(format!("创建并贴上「{trimmed}」"))
            .primary()
            .small()
            .w_fill()
            .aria_label("创建并添加新标签")
            .clicked()
    {
        drafts.pending_tag_attach = Some(trimmed.clone());
        actions.push(InspectorAction::CreateAndAttachTag {
            task_id,
            title: trimmed,
        });
        return;
    }

    let matching: Vec<&TagSummary> = all_tags
        .iter()
        .filter(|s| needle.is_empty() || s.tag.title.to_lowercase().contains(&needle))
        .collect();

    if matching.is_empty() {
        ui.text(if all_tags.is_empty() {
            "暂无标签，输入名称按回车立即创建。"
        } else {
            "无匹配标签，按回车即可新建并贴上。"
        })
        .text_size(11)
        .text_color(palette.text_muted);
        return;
    }

    ui.scroll().w_fill().max_h(176).children(|ui| {
        ui.column().w_fill().gap(2).children(|ui| {
            for summary in matching {
                let tag = &summary.tag;
                let attached = item.tags.iter().any(|t| t.id == tag.id);
                let is_on_hold = tag.status == fovea_core::TagStatus::OnHold;
                let exclusive_badge =
                    crate::tag_inspector::tag_summary_exclusive_badge(tag, all_tags, attached);
                let row_aria = format!("选择标签：{}", tag.title);
                let aria_val = match (attached, exclusive_badge) {
                    (true, Some(_)) => "已贴上（互斥单选）",
                    (false, Some(_)) => "未贴上（互斥单选）",
                    (true, None) => "已贴上",
                    (false, None) => "未贴上",
                };
                let resp = ui.key(("tag_pick", tag.id), |ui| {
                    focusable_button_canvas(ui, Sizing::FILL, 26, &[Key::Space, Key::Enter])
                        .aria_role(Role::Button)
                        .aria_label(&row_aria)
                        .aria_value(aria_val)
                        .rounded(5)
                        .paint(|p| {
                            let (raw_w, raw_h) = p.size();
                            let w = if raw_w > 1.0 { raw_w } else { 210.0 };
                            let h = if raw_h > 1.0 { raw_h } else { 26.0 };
                            let hovered = p.response().hovered();
                            let pressed = p.response().pressed();
                            if attached {
                                let bg = if pressed {
                                    palette
                                        .outline_selected_tags_bg
                                        .mix(crate::theme::COLOR_TAGS, 0.14)
                                } else if hovered {
                                    palette
                                        .outline_selected_tags_bg
                                        .mix(crate::theme::COLOR_TAGS, 0.08)
                                } else {
                                    palette.outline_selected_tags_bg
                                };
                                p.rounded(Rect::new(0.0, 0.0, w, h), 5.0, bg);
                            } else if pressed {
                                p.rounded(Rect::new(0.0, 0.0, w, h), 5.0, palette.toolbar_pressed);
                            } else if hovered {
                                p.rounded(Rect::new(0.0, 0.0, w, h), 5.0, palette.outline_hover);
                            }

                            let icon = if attached {
                                IconName::Check
                            } else {
                                IconName::Tag
                            };
                            let icon_color = if attached {
                                crate::theme::COLOR_TAGS
                            } else if is_on_hold {
                                palette.status_on_hold
                            } else {
                                palette.text_muted
                            };
                            p.icon(
                                icon,
                                Rect::new(8.0, (h - 12.0) / 2.0, 12.0, 12.0),
                                icon_color,
                            );

                            let font = if attached {
                                Font::ui(12.0).weight(FontWeight::SEMIBOLD)
                            } else {
                                Font::ui(12.0)
                            };
                            p.text(
                                font,
                                (26.0, (h - 14.0) / 2.0),
                                &tag.title,
                                palette.text_primary,
                            );

                            let mut right_edge = w - 8.0;
                            if is_on_hold {
                                let hold_label = tag_status_label(tag.status);
                                let hold_font = Font::ui(10.0);
                                let hw = p.measure(hold_font, hold_label);
                                right_edge = (right_edge - hw).max(120.0);
                                p.text(
                                    hold_font,
                                    (right_edge, (h - 12.0) / 2.0),
                                    hold_label,
                                    palette.status_on_hold,
                                );
                                right_edge -= 6.0;
                            }
                            if let Some(radio) = exclusive_badge {
                                let ex_label = format!("{radio} 单选");
                                let ex_font = Font::ui(10.0);
                                let ew = p.measure(ex_font, &ex_label);
                                let ex_x = (right_edge - ew).max(110.0);
                                p.text(
                                    ex_font,
                                    (ex_x, (h - 12.0) / 2.0),
                                    &ex_label,
                                    crate::theme::COLOR_TAGS,
                                );
                            }
                        })
                });
                if resp.rect().w <= 0.0 {
                    ui.request_repaint();
                }
                if resp.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                if canvas_activated(ui, &resp, false) {
                    if attached {
                        drafts.remove_pending_attach_tag(task_id, tag.id);
                        actions.push(InspectorAction::RemoveTaskTag {
                            task_id,
                            tag_id: tag.id,
                        });
                    } else {
                        actions.push(InspectorAction::AddTaskTag {
                            task_id,
                            tag_id: tag.id,
                        });
                    }
                }
            }
        });
    });
}

/// Tag capsule pill with inline `×` remove button inside the white Tags card.
fn tag_pill_chip(ui: &mut Ui<'_>, palette: &Palette, title: &str) -> bool {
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
            ui.icon(IconName::Tag)
                .size(11)
                .text_color(crate::theme::COLOR_TAGS);
            ui.text(title)
                .text_size(12)
                .text_color(palette.text_primary);

            let close_label = format!("移除标签：{title}");
            let resp = focusable_button_canvas(ui, 16, 16, &[Key::Space, Key::Enter])
                .aria_role(Role::Button)
                .aria_label(&close_label)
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
            ui.tooltip(&resp, "移除此标签");
            if canvas_activated(ui, &resp, false) {
                removed = true;
            }
        });
    removed
}

/// 3-segment OmniFocus capsule for Task lifecycle status (`活跃 | 完成 | 放弃`).
fn task_status_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: TaskLifecycleStatus,
) -> Option<TaskLifecycleStatus> {
    const SEGMENTS: [(TaskLifecycleStatus, &str, &str); 3] = [
        (TaskLifecycleStatus::Active, "任务状态：活跃", "设为活跃"),
        (
            TaskLifecycleStatus::Completed,
            "任务状态：已完成",
            "设为已完成",
        ),
        (
            TaskLifecycleStatus::Dropped,
            "任务状态：已放弃",
            "设为已放弃",
        ),
    ];

    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(30)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .items_center()
        .children(|ui| {
            for (idx, &(status, aria, tip)) in SEGMENTS.iter().enumerate() {
                if idx > 0 {
                    let prev_active = SEGMENTS[idx - 1].0 == current;
                    let this_active = status == current;
                    let div_color = if prev_active || this_active {
                        COLOR_TRANSPARENT
                    } else {
                        palette.inspector_seg_divider
                    };
                    ui.container(Style::default().w(1).h(14).bg(div_color));
                }

                let active = status == current;
                let resp = focusable_button_canvas(ui, Sizing::FILL, 26, &[Key::Space, Key::Enter])
                    .aria_role(Role::Button)
                    .aria_label(aria)
                    .aria_value(if active { "已选中" } else { "未选中" })
                    .rounded(5)
                    .paint(|p| {
                        let (raw_w, raw_h) = p.size();
                        let w = if raw_w > 1.0 { raw_w } else { 70.0 };
                        let h = if raw_h > 1.0 { raw_h } else { 26.0 };
                        let hovered = p.response().hovered();
                        let pressed = p.response().pressed();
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

                        let fg = if active {
                            palette.inspector_seg_active_fg
                        } else {
                            palette.text_primary
                        };
                        let cx = w / 2.0;
                        let cy = h / 2.0;
                        match status {
                            TaskLifecycleStatus::Active => {
                                paint_play_circle_icon(p, cx, cy, fg);
                            }
                            TaskLifecycleStatus::Completed => {
                                p.icon(
                                    IconName::Success,
                                    Rect::new(cx - 7.5, cy - 7.5, 15.0, 15.0),
                                    fg,
                                );
                            }
                            TaskLifecycleStatus::Dropped => {
                                p.icon(
                                    IconName::MinusCircle,
                                    Rect::new(cx - 7.5, cy - 7.5, 15.0, 15.0),
                                    fg,
                                );
                            }
                        }
                    });
                if resp.rect().w <= 0.0 {
                    ui.request_repaint();
                }
                if resp.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                ui.tooltip(&resp, tip);
                if canvas_activated(ui, &resp, false) {
                    chosen = Some(status);
                }
            }
        });
    chosen
}

/// 4-segment OmniFocus capsule for Project status (`进行中 | 搁置 | 已完成 | 已放弃`).
fn project_status_segmented_control(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: ProjectStatus,
) -> Option<ProjectStatus> {
    const SEGMENTS: [(ProjectStatus, &str, &str); 4] = [
        (
            ProjectStatus::Active,
            "检查器项目状态：进行中",
            "设为进行中",
        ),
        (ProjectStatus::OnHold, "检查器项目状态：搁置", "设为搁置"),
        (
            ProjectStatus::Completed,
            "检查器项目状态：已完成",
            "设为已完成",
        ),
        (
            ProjectStatus::Dropped,
            "检查器项目状态：已放弃",
            "设为已放弃",
        ),
    ];

    let mut chosen = None;
    ui.row()
        .w_fill()
        .h(30)
        .p(2)
        .bg(palette.inspector_field_bg)
        .rounded(7)
        .items_center()
        .children(|ui| {
            for (idx, &(status, aria, tip)) in SEGMENTS.iter().enumerate() {
                if idx > 0 {
                    let prev_active = SEGMENTS[idx - 1].0 == current;
                    let this_active = status == current;
                    let div_color = if prev_active || this_active {
                        COLOR_TRANSPARENT
                    } else {
                        palette.inspector_seg_divider
                    };
                    ui.container(Style::default().w(1).h(14).bg(div_color));
                }

                let active = status == current;
                let resp = focusable_button_canvas(ui, Sizing::FILL, 26, &[Key::Space, Key::Enter])
                    .aria_role(Role::Button)
                    .aria_label(aria)
                    .aria_value(if active { "已选中" } else { "未选中" })
                    .rounded(5)
                    .paint(|p| {
                        let (raw_w, raw_h) = p.size();
                        let w = if raw_w > 1.0 { raw_w } else { 52.0 };
                        let h = if raw_h > 1.0 { raw_h } else { 26.0 };
                        let hovered = p.response().hovered();
                        let pressed = p.response().pressed();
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

                        let fg = if active {
                            palette.inspector_seg_active_fg
                        } else {
                            palette.text_primary
                        };
                        let cx = w / 2.0;
                        let cy = h / 2.0;
                        match status {
                            ProjectStatus::Active => paint_play_circle_icon(p, cx, cy, fg),
                            ProjectStatus::OnHold => {
                                p.icon(
                                    IconName::Pause,
                                    Rect::new(cx - 7.0, cy - 7.0, 14.0, 14.0),
                                    fg,
                                );
                            }
                            ProjectStatus::Completed => {
                                p.icon(
                                    IconName::Success,
                                    Rect::new(cx - 7.5, cy - 7.5, 15.0, 15.0),
                                    fg,
                                );
                            }
                            ProjectStatus::Dropped => {
                                p.icon(
                                    IconName::MinusCircle,
                                    Rect::new(cx - 7.5, cy - 7.5, 15.0, 15.0),
                                    fg,
                                );
                            }
                        }
                    });
                if resp.rect().w <= 0.0 {
                    ui.request_repaint();
                }
                if resp.hovered() {
                    ui.set_cursor(CursorIcon::Pointer);
                }
                ui.tooltip(&resp, tip);
                if canvas_activated(ui, &resp, false) {
                    chosen = Some(status);
                }
            }
        });
    chosen
}

/// Standalone rounded inspector flag button for tasks (distinguishing own vs inherited flag).
fn inspector_task_flag_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    own_flagged: bool,
    inherited_flagged: bool,
    flag_source: Option<InheritanceSource>,
) -> bool {
    const W: f32 = 38.0;
    const H: f32 = 30.0;

    let aria_val = if own_flagged {
        "已标注（任务自身旗标）"
    } else if inherited_flagged {
        match flag_source {
            Some(InheritanceSource::ParentTask) => "已标注（继承自父任务）",
            Some(InheritanceSource::Project) | None => "已标注（继承自项目）",
        }
    } else {
        "未标注旗标"
    };

    let resp = focusable_button_canvas(ui, W, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label("检查器切换旗标")
        .aria_value(aria_val)
        .rounded(7)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let rect = Rect::new(0.0, 0.0, W, H);
            if own_flagged {
                let bg = if pressed {
                    palette.flag_active.mix(COLOR_BLACK, 0.14)
                } else if hovered {
                    palette.flag_active.mix(COLOR_WHITE, 0.1)
                } else {
                    palette.flag_active
                };
                p.rounded(rect, 7.0, bg);
                paint_solid_flag(p, Rect::new(10.5, 6.5, 17.0, 17.0), COLOR_WHITE);
            } else if inherited_flagged {
                // Draw subtle orange border frame around light-orange tinted background.
                p.rounded(rect, 7.0, palette.flag_active);
                let fill = if pressed {
                    palette.flag_active.alpha(0.24)
                } else if hovered {
                    palette.flag_active.alpha(0.18)
                } else {
                    palette.inspector_card_bg.mix(palette.flag_active, 0.12)
                };
                p.rounded(Rect::new(1.5, 1.5, W - 3.0, H - 3.0), 5.5, fill);
                p.icon(
                    IconName::Flag,
                    Rect::new(11.5, 7.5, 15.0, 15.0),
                    palette.flag_active,
                );
            } else {
                let bg = if pressed {
                    palette.inspector_seg_pressed_bg
                } else if hovered {
                    palette.inspector_seg_hover_bg
                } else {
                    palette.inspector_field_bg
                };
                p.rounded(rect, 7.0, bg);
                let icon_color = if hovered {
                    palette.flag_active
                } else {
                    palette.text_primary
                };
                p.icon(IconName::Flag, Rect::new(11.5, 7.5, 15.0, 15.0), icon_color);
            }
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    let tip = if own_flagged {
        "任务自身已标注旗标 · 点击取消"
    } else if inherited_flagged {
        match flag_source {
            Some(InheritanceSource::ParentTask) => "继承自父任务旗标 · 点击为任务自身添加橙色旗标",
            Some(InheritanceSource::Project) | None => {
                "继承自所属项目旗标 · 点击为任务自身添加橙色旗标"
            }
        }
    } else {
        "为任务添加旗标"
    };
    ui.tooltip(&resp, tip);
    canvas_activated(ui, &resp, false)
}

/// Standalone rounded inspector flag button for projects.
fn inspector_project_flag_button(ui: &mut Ui<'_>, palette: &Palette, flagged: bool) -> bool {
    const W: f32 = 38.0;
    const H: f32 = 30.0;

    let resp = focusable_button_canvas(ui, W, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label("检查器切换项目旗标")
        .aria_value(if flagged { "已标注" } else { "未标注" })
        .rounded(7)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let rect = Rect::new(0.0, 0.0, W, H);
            if flagged {
                let bg = if pressed {
                    palette.flag_active.mix(COLOR_BLACK, 0.14)
                } else if hovered {
                    palette.flag_active.mix(COLOR_WHITE, 0.1)
                } else {
                    palette.flag_active
                };
                p.rounded(rect, 7.0, bg);
                paint_solid_flag(p, Rect::new(10.5, 6.5, 17.0, 17.0), COLOR_WHITE);
            } else {
                let bg = if pressed {
                    palette.inspector_seg_pressed_bg
                } else if hovered {
                    palette.inspector_seg_hover_bg
                } else {
                    palette.inspector_field_bg
                };
                p.rounded(rect, 7.0, bg);
                let icon_color = if hovered {
                    palette.flag_active
                } else {
                    palette.text_primary
                };
                p.icon(IconName::Flag, Rect::new(11.5, 7.5, 15.0, 15.0), icon_color);
            }
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &resp,
        if flagged {
            "取消项目旗标（子任务继承也将解除）"
        } else {
            "为项目添加旗标（所有子任务自动继承）"
        },
    );
    canvas_activated(ui, &resp, false)
}

/// Standalone rounded Jump-to-Project button `↪` placed beside the Project dropdown.
fn jump_to_project_button(ui: &mut Ui<'_>, palette: &Palette, disabled: bool) -> bool {
    const W: f32 = 38.0;
    const H: f32 = 28.0;

    let resp = focusable_button_canvas(ui, W, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label("跳转到所属项目")
        .aria_value(if disabled { "不可用" } else { "可用" })
        .rounded(7)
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
            p.rounded(Rect::new(0.0, 0.0, W, H), 7.0, bg);

            let fg = if disabled {
                palette.toolbar_icon_muted
            } else if hovered {
                palette.toolbar_active_fg
            } else {
                palette.text_secondary
            };
            // Crisp `↪` curved jump-forward arrow matching the OmniFocus reference icon.
            let mid_y = H / 2.0;
            p.line((12.0, mid_y + 4.0), (12.0, mid_y - 1.5), 1.6, fg);
            p.line((12.0, mid_y - 1.5), (24.5, mid_y - 1.5), 1.6, fg);
            p.line((20.5, mid_y - 5.2), (24.8, mid_y - 1.5), 1.6, fg);
            p.line((20.5, mid_y + 2.2), (24.8, mid_y - 1.5), 1.6, fg);
        });
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &resp,
        if disabled {
            "当前任务在收件箱中，尚未归属项目"
        } else {
            "跳转到「项目」视图并定位该项目与任务"
        },
    );
    canvas_activated(ui, &resp, disabled)
}

/// Accessible labels for a reusable schedule section (`推迟` or `截止`).
struct ScheduleSectionLabels<'a> {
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

/// Reusable schedule editing section featuring a natural-language & shorthand text input
/// (with live parsed preview underneath), a CPUI `Calendar` popover picker with common wall-clock
/// time presets, optional inheritance hint, and the 5-segment quick offset bar
/// (`今天 | +1 天 | +1 周 | +1 个月 | ✕`).
///
/// Returns `Some(new_value)` when the user modified or cleared the schedule this frame.
#[allow(clippy::too_many_arguments)]
fn render_schedule_section(
    ui: &mut Ui<'_>,
    palette: &Palette,
    kind: ScheduleKind,
    labels: &ScheduleSectionLabels<'_>,
    text_edit: &mut TextEditTracker,
    field_key: TextFieldKey,
    draft: &mut String,
    was_focused: &mut bool,
    own_value: Option<&FloatingLocalDateTime>,
    effective_value: Option<&FloatingLocalDateTime>,
    inherited: bool,
    hint: Option<&str>,
    urgency: TaskUrgency,
    now_local: NaiveDateTime,
    default_times: DefaultTimes,
    actions: &mut Vec<InspectorAction>,
) -> Option<Option<FloatingLocalDateTime>> {
    let mut result: Option<Option<FloatingLocalDateTime>> = None;
    let today = now_local.date();

    ui.column().w_fill().gap(2).children(|ui| {
        // Optional urgency badge row (only rendered for Overdue / DueSoon to keep inspector compact)
        match urgency {
            TaskUrgency::Overdue => {
                let badge = match (effective_value, inherited) {
                    (Some(dt), true) => {
                        format!("已逾期 · 继承截止 {}", format_inspector_schedule(dt))
                    }
                    (Some(dt), false) => {
                        format!("已逾期 · {}", format_inspector_schedule(dt))
                    }
                    (None, _) => "已逾期".to_string(),
                };
                ui.row().w_fill().justify_end().children(|ui| {
                    ui.text(&badge)
                        .text_size(11)
                        .font_semibold()
                        .text_color(palette.overdue)
                        .truncate();
                });
            }
            TaskUrgency::DueSoon => {
                let badge = match (effective_value, inherited) {
                    (Some(dt), true) => {
                        format!("即将到期 · 继承截止 {}", format_inspector_schedule(dt))
                    }
                    (Some(dt), false) => {
                        format!("即将到期 · {}", format_inspector_schedule(dt))
                    }
                    (None, _) => "即将到期".to_string(),
                };
                ui.row().w_fill().justify_end().children(|ui| {
                    ui.row()
                        .px(6)
                        .py(1)
                        .bg(palette.due_soon_bg)
                        .border(1, palette.due_soon_border)
                        .rounded(999)
                        .children(|ui| {
                            ui.text(&badge)
                                .text_size(11)
                                .font_semibold()
                                .text_color(palette.due_soon)
                                .truncate();
                        });
                });
            }
            TaskUrgency::None => {}
        }

        // Inline label (`推迟` / `截止`) + Date text input (`无` placeholder) + Calendar Popover trigger.
        // Keyed stably so transitioning `urgency` (`None` -> `DueSoon` / `Overdue`) never resets
        // `cal_btn`'s widget identity or closes an open calendar popover.
        ui.key(("sched_input_row", labels.input_aria), |ui| {
            ui.row()
                .w_fill()
                .gap(6)
                .items_center()
                .when(urgency == TaskUrgency::Overdue, |r| {
                    r.p(1)
                        .rounded(6)
                        .border(1, palette.overdue.alpha(0.65))
                        .bg(palette.overdue.alpha(0.06))
                })
                .when(urgency == TaskUrgency::DueSoon, |r| {
                    r.p(1)
                        .rounded(6)
                        .border(1, palette.due_soon_border)
                        .bg(palette.due_soon_bg.alpha(0.55))
                })
                .children(|ui| {
                    ui.text(labels.heading)
                        .text_size(12)
                        .font_semibold()
                        .text_color(palette.text_primary)
                        .w(28);
                    let out = text_edit.show(ui, field_key, draft, false, |ui, buf| {
                        ui.text_input(buf)
                            .small()
                            .placeholder("无")
                            .aria_label(labels.input_aria)
                            .w_fill()
                            .response()
                    });
                    *was_focused = out.focused;

                    if out.submitted || out.blurred {
                        match parse_schedule_input_with_defaults(
                            draft,
                            kind,
                            now_local,
                            default_times,
                        ) {
                            Ok(parsed) => {
                                *draft = parsed
                                    .as_ref()
                                    .map(format_inspector_schedule)
                                    .unwrap_or_default();
                                if parsed.as_ref() != own_value {
                                    result = Some(parsed);
                                }
                            }
                            Err(msg) => {
                                *draft =
                                    own_value.map(format_inspector_schedule).unwrap_or_default();
                                actions.push(InspectorAction::ReportValidationError(msg));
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
                        .tooltip("打开日历选择日期与时刻")
                        .response();

                    ui.popover(&cal_btn).align(Align::End).children(|ui| {
                        ui.column().gap(6).children(|ui| {
                            let mut picked_date = own_value.and_then(to_cpui_date);
                            if ui.calendar(&mut picked_date).changed()
                                && let Some(date) = picked_date
                            {
                                match date_from_calendar(date, own_value, kind, default_times) {
                                    Ok(dt) => {
                                        result = Some(Some(dt));
                                        ui.close_popover();
                                    }
                                    Err(err) => {
                                        actions.push(InspectorAction::ReportValidationError(
                                            err.to_string(),
                                        ));
                                    }
                                }
                            }

                            inspector_divider(ui, palette);

                            if let Some(updated) = render_calendar_time_preset_bar(
                                ui,
                                palette,
                                kind,
                                own_value,
                                today,
                                labels.time_preset_aria_prefix,
                                default_times,
                            ) {
                                result = Some(Some(updated));
                            }
                        });
                    });
                });
        });

        // Live natural-language / shorthand parsing preview beneath the date input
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

        // Optional inherited schedule or propagation micro-hint
        if let Some(hint_text) = hint {
            let hint_color = match urgency {
                TaskUrgency::Overdue => palette.overdue,
                TaskUrgency::DueSoon => palette.due_soon,
                TaskUrgency::None => palette.text_muted,
            };
            ui.text(hint_text)
                .text_size(11)
                .text_color(hint_color)
                .truncate();
        }

        // 5-segment OmniFocus quick offset bar: `今天 | +1 天 | +1 周 | +1 个月 | ✕`
        if let Some(quick_result) = quick_date_offset_bar(
            ui,
            palette,
            own_value,
            today,
            default_times.for_kind(kind),
            labels,
            actions,
        ) {
            result = Some(quick_result);
        }
    });

    result
}

/// Reusable planned-date schedule section (`计划`, `OPT-17`) placed between `推迟` and `截止`.
///
/// Supports `OPT-06` natural-language shorthands (filling date-only inputs with the configured
/// default time for planned dates), live gray parsing preview, `ui.calendar` popover with
/// `PLANNED_TIME_PRESETS`, inherited planned-date hints, and the 5-segment quick offset bar
/// (`今天 | +1 天 | +1 周 | +1 个月 | ✕`). Never renders red overdue warnings.
#[allow(clippy::too_many_arguments)]
fn render_planned_schedule_section(
    ui: &mut Ui<'_>,
    palette: &Palette,
    input_key: impl std::hash::Hash,
    labels: &ScheduleSectionLabels<'_>,
    draft: &mut String,
    was_focused: &mut bool,
    own_value: Option<&FloatingLocalDateTime>,
    hint: Option<&str>,
    now_local: NaiveDateTime,
    default_times: DefaultTimes,
    actions: &mut Vec<InspectorAction>,
) -> Option<Option<FloatingLocalDateTime>> {
    let mut result: Option<Option<FloatingLocalDateTime>> = None;
    let today = now_local.date();

    ui.column().w_fill().gap(2).children(|ui| {
        // Inline label (`计划`) + Date text input (`无` placeholder) + Calendar Popover trigger button
        ui.row().w_fill().gap(6).items_center().children(|ui| {
            ui.text(labels.heading)
                .text_size(12)
                .font_semibold()
                .text_color(palette.text_primary)
                .w(28);
            let resp = ui.key(input_key, |ui| {
                ui.text_input(draft)
                    .small()
                    .placeholder("无")
                    .aria_label(labels.input_aria)
                    .w_fill()
                    .response()
            });
            let focused = resp.focused();
            let blurred = *was_focused && !focused;
            *was_focused = focused;

            if resp.submitted() || blurred {
                match parse_planned_schedule_input_at(draft, now_local, default_times) {
                    Ok(parsed) => {
                        *draft = parsed
                            .as_ref()
                            .map(format_inspector_schedule)
                            .unwrap_or_default();
                        if parsed.as_ref() != own_value {
                            result = Some(parsed);
                        }
                    }
                    Err(msg) => {
                        *draft = own_value.map(format_inspector_schedule).unwrap_or_default();
                        actions.push(InspectorAction::ReportValidationError(msg));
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
                .tooltip("打开日历选择计划日期与时刻")
                .response();

            ui.popover(&cal_btn).align(Align::End).children(|ui| {
                ui.column().gap(6).children(|ui| {
                    let mut picked_date = own_value.and_then(to_cpui_date);
                    if ui.calendar(&mut picked_date).changed()
                        && let Some(date) = picked_date
                    {
                        match planned_date_from_calendar(date, own_value, default_times) {
                            Ok(dt) => {
                                result = Some(Some(dt));
                                ui.close_popover();
                            }
                            Err(err) => {
                                actions
                                    .push(InspectorAction::ReportValidationError(err.to_string()));
                            }
                        }
                    }

                    inspector_divider(ui, palette);

                    if let Some(updated) = render_planned_time_preset_bar(
                        ui,
                        palette,
                        own_value,
                        today,
                        labels.time_preset_aria_prefix,
                        default_times,
                    ) {
                        result = Some(Some(updated));
                    }
                });
            });
        });

        // Live natural-language / shorthand parsing preview beneath the date input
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

        // Optional inherited schedule or propagation micro-hint
        if let Some(hint_text) = hint {
            ui.text(hint_text)
                .text_size(11)
                .text_color(palette.text_muted)
                .truncate();
        }

        // 5-segment OmniFocus quick offset bar: `今天 | +1 天 | +1 周 | +1 个月 | ✕`
        if let Some(quick_result) = quick_date_offset_bar(
            ui,
            palette,
            own_value,
            today,
            default_times.planned,
            labels,
            actions,
        ) {
            result = Some(quick_result);
        }
    });

    result
}

/// Renders the compact wall-clock preset capsule strip for Planned calendar popovers (`OPT-17`):
/// the configured default time for planned dates plus `09:00 | 12:00 | 14:00 | 18:00`.
pub fn render_planned_time_preset_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    aria_prefix: &str,
    default_times: DefaultTimes,
) -> Option<FloatingLocalDateTime> {
    render_calendar_time_preset_bar(
        ui,
        palette,
        ScheduleKind::Planned,
        current,
        today,
        aria_prefix,
        default_times,
    )
}

/// Renders the compact wall-clock preset capsule strip at the bottom of a calendar popover: the
/// configured default time for `kind` merged chronologically with its common times
/// (Defer / Planned: `09:00 | 12:00 | 14:00 | 18:00`; Due: `09:00 | 12:00 | 18:00 | 21:00`).
///
/// Clicking any preset updates the field's wall-clock time immediately (retaining `current`'s date
/// if set, or defaulting to `today` when unset).
pub fn render_calendar_time_preset_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    kind: ScheduleKind,
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    aria_prefix: &str,
    default_times: DefaultTimes,
) -> Option<FloatingLocalDateTime> {
    let presets = schedule_time_presets(kind, default_times);
    let current_hm = current.map(|dt| {
        let t = dt.time();
        (t.hour(), t.minute())
    });
    let mut chosen = None;

    ui.column().w_fill().gap(4).children(|ui| {
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .children(|ui| {
                ui.text("时刻预设")
                    .text_size(11)
                    .font_medium()
                    .text_color(palette.text_secondary);
                if let Some(dt) = current {
                    ui.text(dt.time_part())
                        .text_size(11)
                        .mono()
                        .text_color(palette.text_muted);
                }
            });

        ui.row()
            .w_fill()
            .h(26)
            .p(1)
            .bg(palette.inspector_field_bg)
            .rounded(6)
            .items_center()
            .children(|ui| {
                for (idx, preset) in presets.iter().enumerate() {
                    let (hour, minute) = preset.hour_minute();
                    let label = preset.to_string();
                    if idx > 0 {
                        let prev_active = current_hm == Some(presets[idx - 1].hour_minute());
                        let this_active = current_hm == Some((hour, minute));
                        let div_color = if prev_active || this_active {
                            COLOR_TRANSPARENT
                        } else {
                            palette.inspector_seg_divider
                        };
                        ui.container(Style::default().w(1).h(12).bg(div_color));
                    }

                    let active = current_hm == Some((hour, minute));
                    let aria = format!("{aria_prefix}：{label}");
                    let tip = format!("将时刻设为 {label}");
                    if segment_text_button(
                        ui, palette, &label, &aria, &tip, active, false, 44.0, 24.0,
                    ) && let Ok(dt) = apply_time_preset(current, today, hour, minute)
                    {
                        chosen = Some(dt);
                    }
                }
            });
    });

    chosen
}

/// 5-segment quick schedule adjustment bar matching the reference screenshot:
/// `今天 | +1 天 | +1 周 | +1 个月 | ✕`.
fn quick_date_offset_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    default_time: TimeOfDay,
    labels: &ScheduleSectionLabels<'_>,
    actions: &mut Vec<InspectorAction>,
) -> Option<Option<FloatingLocalDateTime>> {
    let items: [(&str, ScheduleQuickOffset, &str, &str); 4] = [
        (
            "今天",
            ScheduleQuickOffset::Today,
            labels.today_aria,
            "设为今天",
        ),
        (
            "+1 天",
            ScheduleQuickOffset::PlusDays(1),
            labels.plus_day_aria,
            "延后 1 天",
        ),
        (
            "+1 周",
            ScheduleQuickOffset::PlusWeeks(1),
            labels.plus_week_aria,
            "延后 1 周",
        ),
        (
            "+1 个月",
            ScheduleQuickOffset::PlusMonths(1),
            labels.plus_month_aria,
            "延后 1 个月",
        ),
    ];

    let mut next_value: Option<Option<FloatingLocalDateTime>> = None;
    let has_value = current.is_some();

    ui.row()
        .w_fill()
        .h(22)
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
                            .h(10)
                            .bg(palette.inspector_seg_divider),
                    );
                }
                if segment_text_button(ui, palette, text, aria, tip, false, false, 50.0, 20.0) {
                    match apply_quick_offset_with_default(current, today, offset, default_time) {
                        Ok(dt) => next_value = Some(Some(dt)),
                        Err(err) => {
                            actions.push(InspectorAction::ReportValidationError(err.to_string()));
                        }
                    }
                }
            }

            ui.container(
                Style::default()
                    .w(1)
                    .h(10)
                    .bg(palette.inspector_seg_divider),
            );

            if quick_clear_segment_button(ui, palette, labels.clear_aria, "清除日期", !has_value)
            {
                next_value = Some(None);
            }
        });

    next_value
}

/// 5-segment quick estimated-duration capsule bar: `5m | 15m | 30m | 60m | ✕`.
fn quick_duration_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: Option<u32>,
) -> Option<Option<u32>> {
    let mut next_value: Option<Option<u32>> = None;

    ui.row()
        .w_fill()
        .h(22)
        .p(1)
        .bg(palette.inspector_field_bg)
        .rounded(6)
        .items_center()
        .children(|ui| {
            for (idx, &mins) in QUICK_DURATION_PRESETS.iter().enumerate() {
                if idx > 0 {
                    let prev_active = current == Some(QUICK_DURATION_PRESETS[idx - 1]);
                    let this_active = current == Some(mins);
                    let div_color = if prev_active || this_active {
                        COLOR_TRANSPARENT
                    } else {
                        palette.inspector_seg_divider
                    };
                    ui.container(Style::default().w(1).h(10).bg(div_color));
                }

                let label = format!("{mins}m");
                let aria = format!("预计时长：{mins}m");
                let tip = format!("将预计时长设为 {mins} 分钟");
                let active = current == Some(mins);
                if segment_text_button(ui, palette, &label, &aria, &tip, active, false, 48.0, 20.0)
                {
                    next_value = Some(Some(mins));
                }
            }

            let last_active = current == Some(*QUICK_DURATION_PRESETS.last().unwrap());
            ui.container(Style::default().w(1).h(10).bg(if last_active {
                COLOR_TRANSPARENT
            } else {
                palette.inspector_seg_divider
            }));

            if quick_clear_segment_button(
                ui,
                palette,
                "清除预计时长",
                "清除预计时长",
                current.is_none(),
            ) {
                next_value = Some(None);
            }
        });

    next_value
}

/// Clickable flexible text segment inside an inspector pill bar.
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

/// Trailing `✕` clear segment inside a 5-segment quick offset or duration bar.
fn quick_clear_segment_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    aria_label: &str,
    tooltip: &str,
    disabled: bool,
) -> bool {
    const W: f32 = 30.0;
    const H: f32 = 20.0;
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

            // Subtle boxed `✕` glyph matching the OmniFocus reference screenshot.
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
    ui.tooltip(&resp, if disabled { "当前未设置" } else { tooltip });
    canvas_activated(ui, &resp, disabled)
}

/// Paints a crisp circle containing a centered play triangle (matching OmniFocus's Active icon).
fn paint_play_circle_icon(p: &mut cpui::Painter<'_>, cx: f32, cy: f32, color: Color) {
    p.circle((cx, cy), 6.5, 1.4, color);
    // Centered play triangle inside the circle.
    let left_x = cx - 2.0;
    let right_x = cx + 3.2;
    let top_y = cy - 3.0;
    let bot_y = cy + 3.0;
    p.line((left_x, top_y), (left_x, bot_y), 1.35, color);
    p.line((left_x, top_y), (right_x, cy), 1.35, color);
    p.line((left_x, bot_y), (right_x, cy), 1.35, color);
}

// ---------------------------------------------------------------------------
// Pure parsing, date conversion, and dropdown option builders
// ---------------------------------------------------------------------------

/// Live preview state for an in-progress natural-language or shorthand schedule draft.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ScheduleInputPreview {
    /// Draft is empty or already formatted as canonical `YYYY-MM-DD HH:MM`.
    Hidden,
    /// Draft parses cleanly into a concrete schedule timestamp with a compact preview label
    /// (e.g. `"→ 2026-12-09 周三 18:00"`).
    Resolved {
        parsed: FloatingLocalDateTime,
        preview: String,
    },
    /// Draft is non-empty and cannot currently be parsed; surfaces a gentle non-blocking hint.
    Invalid(String),
}

/// Parses a user-typed defer / planned / due schedule string relative to `now` using the smart
/// natural-language and shorthand parser (`""` -> `Ok(None)`), filling date-only input with the
/// configured default time for `kind`. A time typed by the user always wins.
pub fn parse_schedule_input_with_defaults(
    raw: &str,
    kind: ScheduleKind,
    now: NaiveDateTime,
    default_times: DefaultTimes,
) -> Result<Option<FloatingLocalDateTime>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    parse_smart_datetime(trimmed, now, default_times.clock_policy(kind))
        .map(Some)
        .map_err(|_| match kind {
            ScheduleKind::Planned => {
                "计划日期格式无效，支持 YYYY-MM-DD HH:MM 或简写（如 明天、周五、+2d、12/20）。"
                    .to_string()
            }
            ScheduleKind::Defer | ScheduleKind::Due => {
                "日期格式无效，支持 YYYY-MM-DD HH:MM 或简写（如 明天 18:00、+3d、下周一、12/20）。"
                    .to_string()
            }
        })
}

/// Parses a user-typed defer/due schedule string relative to `now` with the factory default
/// times (`""` -> `Ok(None)`).
///
/// Kept with this exact signature for [`crate::inline_edit::ScheduleParserFn`] callbacks; callers
/// that have the user's preference at hand use [`parse_schedule_input_with_defaults`].
pub fn parse_schedule_input_at(
    raw: &str,
    kind: ScheduleKind,
    now: NaiveDateTime,
) -> Result<Option<FloatingLocalDateTime>, String> {
    parse_schedule_input_with_defaults(raw, kind, now, DefaultTimes::FACTORY)
}

/// Parses a user-typed planned schedule string relative to `now` using the smart natural-language
/// parser, filling date-only input with the configured default time for planned dates (`OPT-17`).
pub fn parse_planned_schedule_input_at(
    raw: &str,
    now: NaiveDateTime,
    default_times: DefaultTimes,
) -> Result<Option<FloatingLocalDateTime>, String> {
    parse_schedule_input_with_defaults(raw, ScheduleKind::Planned, now, default_times)
}

/// Computes the live parsing preview for an in-progress planned-date text draft (`OPT-17`).
pub fn preview_planned_schedule_input(
    draft: &str,
    now: NaiveDateTime,
    default_times: DefaultTimes,
) -> ScheduleInputPreview {
    preview_schedule_input(draft, ScheduleKind::Planned, now, default_times)
}

/// Applies a quick schedule offset (`今天` / `+1 天` / `+1 周` / `+1 个月`) to a planned date
/// (`OPT-17`), preserving existing custom `HH:MM` or using the configured default time for
/// planned dates.
pub fn apply_planned_quick_offset(
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    offset: ScheduleQuickOffset,
    default_times: DefaultTimes,
) -> CoreResult<FloatingLocalDateTime> {
    apply_quick_offset_with_default(current, today, offset, default_times.planned)
}

/// Converts a `cpui::Date` selected from a calendar popup into a planned [`FloatingLocalDateTime`]
/// (`OPT-17`), preserving existing custom `HH:MM` or using the configured default time for
/// planned dates.
pub fn planned_date_from_calendar(
    cpui_date: Date,
    current: Option<&FloatingLocalDateTime>,
    default_times: DefaultTimes,
) -> CoreResult<FloatingLocalDateTime> {
    date_from_calendar(cpui_date, current, ScheduleKind::Planned, default_times)
}

/// Computes the live parsing preview shown beneath a schedule text input as the user types,
/// resolving date-only drafts with the configured default time for `kind`.
///
/// Returns [`ScheduleInputPreview::Hidden`] when the input is blank or already matches the
/// canonical `YYYY-MM-DD HH:MM` display format so settled values stay visually uncluttered.
pub fn preview_schedule_input(
    draft: &str,
    kind: ScheduleKind,
    now: NaiveDateTime,
    default_times: DefaultTimes,
) -> ScheduleInputPreview {
    let trimmed = draft.trim();
    if trimmed.is_empty() {
        return ScheduleInputPreview::Hidden;
    }
    match parse_smart_datetime(trimmed, now, default_times.clock_policy(kind)) {
        Ok(parsed) => {
            if trimmed == format_inspector_schedule(&parsed) {
                ScheduleInputPreview::Hidden
            } else {
                let preview = format_smart_datetime_preview(parsed.to_naive(), now);
                ScheduleInputPreview::Resolved { parsed, preview }
            }
        }
        Err(_) => ScheduleInputPreview::Invalid(match kind {
            ScheduleKind::Planned => "无法识别日期，支持：明天、周五、+2d、12/20".to_string(),
            ScheduleKind::Defer | ScheduleKind::Due => {
                "无法识别日期，支持：明天 18:00、+3d、下周一、12/20".to_string()
            }
        }),
    }
}

/// Applies a wall-clock `(hour, minute)` preset to `current`, preserving its date when set
/// or defaulting to `today` when `current` is `None`.
pub fn apply_time_preset(
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    hour: u32,
    minute: u32,
) -> CoreResult<FloatingLocalDateTime> {
    let date = current.map(FloatingLocalDateTime::date).unwrap_or(today);
    FloatingLocalDateTime::from_date_and_time(date, hour, minute)
}

/// Converts a `cpui::Date` selected from a calendar popup into a [`FloatingLocalDateTime`],
/// preserving any existing custom `HH:MM` or falling back to the configured default time for
/// `kind`.
pub fn date_from_calendar(
    cpui_date: Date,
    current: Option<&FloatingLocalDateTime>,
    kind: ScheduleKind,
    default_times: DefaultTimes,
) -> CoreResult<FloatingLocalDateTime> {
    let naive = NaiveDate::from_ymd_opt(
        cpui_date.year(),
        u32::from(cpui_date.month()),
        u32::from(cpui_date.day()),
    )
    .ok_or_else(|| CoreError::Validation(format!("invalid calendar date: {cpui_date}")))?;
    let (hour, minute) = match current {
        Some(existing) => {
            let t = existing.time();
            (t.hour(), t.minute())
        }
        None => default_times.for_kind(kind).hour_minute(),
    };
    FloatingLocalDateTime::from_date_and_time(naive, hour, minute)
}

/// Converts a [`FloatingLocalDateTime`]'s date part to a [`cpui::Date`] for calendar pre-selection.
pub fn to_cpui_date(dt: &FloatingLocalDateTime) -> Option<Date> {
    let d = dt.date();
    let month = u8::try_from(d.month()).ok()?;
    let day = u8::try_from(d.day()).ok()?;
    Date::new(d.year(), month, day)
}

/// Parses a manual estimated-minutes input string (`""` or `"0"` -> `None`, positive integer -> `Some`).
pub fn parse_estimated_minutes_input(raw: &str) -> Result<Option<u32>, String> {
    let trimmed = raw.trim();
    if trimmed.is_empty() {
        return Ok(None);
    }
    let cleaned = trimmed
        .strip_suffix("分钟")
        .or_else(|| trimmed.strip_suffix('分'))
        .or_else(|| trimmed.strip_suffix('m'))
        .or_else(|| trimmed.strip_suffix('M'))
        .unwrap_or(trimmed)
        .trim();
    let parsed: u32 = cleaned
        .parse()
        .map_err(|_| "预计时长请输入正整数分钟数（如 15、30）。".to_string())?;
    if parsed == 0 {
        return Ok(None);
    }
    if parsed > MAX_ESTIMATED_MINUTES {
        return Err(format!("预计时长不能超过 {MAX_ESTIMATED_MINUTES} 分钟。"));
    }
    Ok(Some(parsed))
}

/// Builds `(Option<Uuid>, String)` options for the Task Inspector's Project selector dropdown.
pub fn build_project_select_options(
    all_projects: &[ProjectSummary],
) -> Vec<(Option<Uuid>, String)> {
    let mut options = Vec::with_capacity(all_projects.len() + 1);
    options.push((None, "无".to_string()));
    for summary in all_projects {
        let project = &summary.project;
        let label = match project.status {
            ProjectStatus::Active => project.title.clone(),
            other => format!("{}（{}）", project.title, project_status_label(other)),
        };
        options.push((Some(project.id), label));
    }
    options
}

/// Builds `(Option<Uuid>, String)` options for the Project Inspector's Folder selector dropdown,
/// ordered hierarchically with full breadcrumb labels for nested folders.
pub fn build_folder_select_options(folders: &[Folder]) -> Vec<(Option<Uuid>, String)> {
    let mut options = Vec::with_capacity(folders.len() + 1);
    options.push((None, "无（根目录）".to_string()));

    let flat_rows = flatten_project_outline(folders, &[], &std::collections::HashSet::new());
    for row in flat_rows {
        if let crate::outline::ProjectOutlineRowKind::Folder { folder_id, .. } = row.kind {
            let path = folder_breadcrumb_path(folders, Some(folder_id));
            let label = if path.is_empty() {
                "文件夹".to_string()
            } else {
                path.join(" / ")
            };
            options.push((Some(folder_id), label));
        }
    }
    options
}

#[cfg(test)]
mod tests {
    use chrono::NaiveDate;
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Date, Key, Locale, Offscreen, Shortcut, Theme, Ui};
    use fovea_core::{
        DefaultTimes, EffectiveTaskAttributes, FloatingLocalDateTime, OrderMode, Project,
        ProjectStatus, ProjectSummary, ProjectType, ScheduleKind, Task, TaskAvailability,
        TaskItemView, TimeOfDay, UtcTimestamp, WorkspaceCounts, normalize_defer_at,
        normalize_due_at,
    };
    use uuid::Uuid;

    use crate::text_edit::TextEditTracker;
    use crate::theme::{Palette, fovea_dark_theme, fovea_light_theme};

    use super::{
        DEFER_TIME_PRESETS, DUE_TIME_PRESETS, InspectorAction, InspectorRenderContext,
        InspectorState, ScheduleInputPreview, apply_time_preset, date_from_calendar,
        parse_estimated_minutes_input, parse_schedule_input_at, parse_schedule_input_with_defaults,
        preview_schedule_input, render_inspector_panel, schedule_time_presets,
        time_presets_with_default, to_cpui_date,
    };

    /// Non-factory default times used to prove that the preference, not a constant, is applied.
    fn custom_default_times() -> DefaultTimes {
        DefaultTimes {
            defer: TimeOfDay::new(8, 0).unwrap(),
            planned: TimeOfDay::new(9, 30).unwrap(),
            due: TimeOfDay::new(18, 45).unwrap(),
        }
    }

    #[test]
    fn parses_schedule_inputs_with_defer_and_due_default_times() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 15, 0)
            .unwrap();
        let parse = |raw: &str, kind: ScheduleKind| parse_schedule_input_at(raw, kind, now);

        assert_eq!(parse("", ScheduleKind::Defer).unwrap(), None);
        assert_eq!(parse("   ", ScheduleKind::Due).unwrap(), None);
        assert_eq!(
            parse("2026-12-10", ScheduleKind::Defer)
                .unwrap()
                .unwrap()
                .as_str(),
            "2026-12-10T00:00"
        );
        assert_eq!(
            parse("2026-12-10", ScheduleKind::Due)
                .unwrap()
                .unwrap()
                .as_str(),
            "2026-12-10T17:00"
        );
        assert_eq!(
            parse("2026-12-10 14:30", ScheduleKind::Due)
                .unwrap()
                .unwrap()
                .as_str(),
            "2026-12-10T14:30"
        );
        assert_eq!(
            parse("2026/12/10", ScheduleKind::Defer)
                .unwrap()
                .unwrap()
                .as_str(),
            "2026-12-10T00:00"
        );
        assert!(
            parse("not-a-date", ScheduleKind::Due)
                .unwrap_err()
                .contains("日期格式无效")
        );
        assert!(parse("2026-02-30", ScheduleKind::Defer).is_err());
    }

    #[test]
    fn date_only_schedule_inputs_use_the_configured_default_time_of_each_kind() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 15, 0)
            .unwrap();
        let times = custom_default_times();
        let parse = |raw: &str, kind: ScheduleKind| {
            parse_schedule_input_with_defaults(raw, kind, now, times)
                .unwrap()
                .unwrap()
                .as_str()
                .to_string()
        };

        for (kind, time) in [
            (ScheduleKind::Defer, "08:00"),
            (ScheduleKind::Planned, "09:30"),
            (ScheduleKind::Due, "18:45"),
        ] {
            assert_eq!(parse("明天", kind), format!("2026-12-09T{time}"));
            assert_eq!(parse("12/20", kind), format!("2026-12-20T{time}"));
            assert_eq!(parse("+3d", kind), format!("2026-12-11T{time}"));
            assert_eq!(parse("2026-12-20", kind), format!("2026-12-20T{time}"));
            // A time typed by the user always wins.
            assert_eq!(parse("明天 07:15", kind), "2026-12-09T07:15");
            assert_eq!(parse("2026-12-20 23:59", kind), "2026-12-20T23:59");
            assert_eq!(parse("12/20 00:00", kind), "2026-12-20T00:00");

            // Live preview resolves with the same default.
            assert_eq!(
                preview_schedule_input("+3d", kind, now, times),
                ScheduleInputPreview::Resolved {
                    parsed: FloatingLocalDateTime::parse_datetime(&format!("2026-12-11T{time}"))
                        .unwrap(),
                    preview: format!("→ 2026-12-11 周五 {time}"),
                }
            );

            // Picking a day in the calendar popover on an empty field uses it too...
            let picked = Date::new(2026, 12, 20).unwrap();
            assert_eq!(
                date_from_calendar(picked, None, kind, times)
                    .unwrap()
                    .as_str(),
                format!("2026-12-20T{time}")
            );
            // ...while an existing value keeps its own time.
            let existing = normalize_due_at("2026-12-05T09:15").unwrap();
            assert_eq!(
                date_from_calendar(picked, Some(&existing), kind, times)
                    .unwrap()
                    .as_str(),
                "2026-12-20T09:15"
            );
        }

        // Kind-specific validation hints survive the unified parser.
        assert!(
            parse_schedule_input_with_defaults("无效", ScheduleKind::Planned, now, times)
                .unwrap_err()
                .contains("计划日期格式无效")
        );
        assert!(
            parse_schedule_input_with_defaults("无效", ScheduleKind::Due, now, times)
                .unwrap_err()
                .starts_with("日期格式无效")
        );
    }

    #[test]
    fn time_preset_pills_always_include_the_configured_default_time() {
        let labels = |presets: Vec<TimeOfDay>| -> Vec<String> {
            presets.iter().map(ToString::to_string).collect()
        };

        // Factory defaults: defer / planned 00:00, due 17:00.
        let factory = DefaultTimes::FACTORY;
        assert_eq!(
            labels(schedule_time_presets(ScheduleKind::Defer, factory)),
            ["00:00", "09:00", "12:00", "14:00", "18:00"]
        );
        assert_eq!(
            labels(schedule_time_presets(ScheduleKind::Planned, factory)),
            ["00:00", "09:00", "12:00", "14:00", "18:00"]
        );
        assert_eq!(
            labels(schedule_time_presets(ScheduleKind::Due, factory)),
            ["09:00", "12:00", "17:00", "18:00", "21:00"]
        );

        // A configured default is merged chronologically...
        let custom = custom_default_times();
        assert_eq!(
            labels(schedule_time_presets(ScheduleKind::Defer, custom)),
            ["08:00", "09:00", "12:00", "14:00", "18:00"]
        );
        assert_eq!(
            labels(schedule_time_presets(ScheduleKind::Planned, custom)),
            ["09:00", "09:30", "12:00", "14:00", "18:00"]
        );
        assert_eq!(
            labels(schedule_time_presets(ScheduleKind::Due, custom)),
            ["09:00", "12:00", "18:00", "18:45", "21:00"]
        );

        // ...an end-of-day due default restores the classic 23:59 pill...
        let end_of_day = factory.with_kind(ScheduleKind::Due, TimeOfDay::new(23, 59).unwrap());
        assert_eq!(
            labels(schedule_time_presets(ScheduleKind::Due, end_of_day)),
            ["09:00", "12:00", "18:00", "21:00", "23:59"]
        );

        // ...and a default equal to a common time is not duplicated.
        assert_eq!(
            labels(time_presets_with_default(
                &DUE_TIME_PRESETS,
                TimeOfDay::new(18, 0).unwrap()
            )),
            ["09:00", "12:00", "18:00", "21:00"]
        );
        assert_eq!(DEFER_TIME_PRESETS.len(), 4);
    }

    #[test]
    fn smart_schedule_preview_and_time_preset_helpers() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 15, 0)
            .unwrap();

        let factory = DefaultTimes::FACTORY;
        assert_eq!(
            preview_schedule_input("", ScheduleKind::Due, now, factory),
            ScheduleInputPreview::Hidden
        );
        assert_eq!(
            preview_schedule_input("2026-12-09 18:00", ScheduleKind::Due, now, factory),
            ScheduleInputPreview::Hidden
        );
        assert_eq!(
            preview_schedule_input("明天 18:00", ScheduleKind::Due, now, factory),
            ScheduleInputPreview::Resolved {
                parsed: normalize_due_at("2026-12-09T18:00").unwrap(),
                preview: "→ 2026-12-09 周三 18:00".to_string(),
            }
        );
        assert_eq!(
            preview_schedule_input("+3d", ScheduleKind::Due, now, factory),
            ScheduleInputPreview::Resolved {
                parsed: normalize_due_at("2026-12-11T17:00").unwrap(),
                preview: "→ 2026-12-11 周五 17:00".to_string(),
            }
        );
        assert!(matches!(
            preview_schedule_input("明天 25:99", ScheduleKind::Due, now, factory),
            ScheduleInputPreview::Invalid(_)
        ));
        assert_eq!(
            parse_schedule_input_at("+3d", ScheduleKind::Defer, now)
                .unwrap()
                .unwrap()
                .as_str(),
            "2026-12-11T00:00"
        );

        let today = now.date();
        let fresh = apply_time_preset(None, today, 18, 0).unwrap();
        assert_eq!(fresh.as_str(), "2026-12-08T18:00");

        let existing = normalize_due_at("2026-12-20T09:15").unwrap();
        let updated = apply_time_preset(Some(&existing), today, 21, 0).unwrap();
        assert_eq!(updated.as_str(), "2026-12-20T21:00");
    }

    struct InspectorHarness {
        palette: Palette,
        state: InspectorState,
        text_edit: TextEditTracker,
        task_item: Option<TaskItemView>,
        project_summary: Option<ProjectSummary>,
        now_local: chrono::NaiveDateTime,
        counts: WorkspaceCounts,
        actions: Vec<InspectorAction>,
    }

    impl InspectorHarness {
        fn with_task(theme: &Theme, now_local: chrono::NaiveDateTime) -> Self {
            let ts = UtcTimestamp::parse("2026-12-01T00:00:00.000Z").unwrap();
            let task = Task {
                id: Uuid::new_v4(),
                title: "智能排期测试任务".to_string(),
                note: None,
                project_id: None,
                parent_task_id: None,
                sort_key: "a0".to_string(),
                order_mode: OrderMode::Parallel,
                flagged: false,
                defer_at: None,
                planned_at: None,
                due_at: None,
                estimated_minutes: None,
                repeat_rule: None,
                notification_offsets_json: None,
                created_at: ts.clone(),
                modified_at: ts,
                completed_at: None,
                dropped_at: None,
                deleted_at: None,
            };
            let task_item = TaskItemView {
                task,
                project_title: None,
                project_type: None,
                project_status: None,
                has_closed_ancestor: false,
                tags: Vec::new(),
                effective: EffectiveTaskAttributes::default(),
                due_soon_days: 2,
                availability: TaskAvailability::Available,
                block_reason: None,
                is_next_action: true,
                subtask_count: 0,
                completed_subtask_count: 0,
                depth: 0,
            };
            Self {
                palette: Palette::from_theme(theme),
                state: InspectorState::default(),
                text_edit: TextEditTracker::default(),
                task_item: Some(task_item),
                project_summary: None,
                now_local,
                counts: WorkspaceCounts {
                    inbox_tasks: 1,
                    active_projects: 0,
                    active_tags: 0,
                    flagged_tasks: 0,
                    forecast_due_tasks: 0,
                    due_review_projects: 0,
                    schema_version: 1,
                },
                actions: Vec::new(),
            }
        }

        fn with_project(theme: &Theme, now_local: chrono::NaiveDateTime) -> Self {
            let ts = UtcTimestamp::parse("2026-12-01T00:00:00.000Z").unwrap();
            let project = Project {
                id: Uuid::new_v4(),
                title: "智能排期测试项目".to_string(),
                note: None,
                folder_id: None,
                sort_key: "a0".to_string(),
                project_type: ProjectType::Parallel,
                status: ProjectStatus::Active,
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
            };
            let summary = ProjectSummary {
                project,
                remaining_task_count: 0,
                due_soon_days: 2,
            };
            Self {
                palette: Palette::from_theme(theme),
                state: InspectorState::default(),
                text_edit: TextEditTracker::default(),
                task_item: None,
                project_summary: Some(summary),
                now_local,
                counts: WorkspaceCounts {
                    inbox_tasks: 0,
                    active_projects: 1,
                    active_tags: 0,
                    flagged_tasks: 0,
                    forecast_due_tasks: 0,
                    due_review_projects: 0,
                    schema_version: 1,
                },
                actions: Vec::new(),
            }
        }

        fn apply_emitted(&mut self, emitted: &[InspectorAction]) {
            for action in emitted {
                match action {
                    InspectorAction::SetTaskDefer { task_id, defer_at } => {
                        if let Some(item) = &mut self.task_item
                            && item.task.id == *task_id
                        {
                            item.task.defer_at = defer_at.clone();
                            item.effective.effective_defer_at = defer_at.clone();
                            self.state
                                .task_drafts
                                .mark_defer_saved(*task_id, defer_at.as_ref());
                        }
                    }
                    InspectorAction::SetTaskDue { task_id, due_at } => {
                        if let Some(item) = &mut self.task_item
                            && item.task.id == *task_id
                        {
                            item.task.due_at = due_at.clone();
                            item.effective.effective_due_at = due_at.clone();
                            self.state
                                .task_drafts
                                .mark_due_saved(*task_id, due_at.as_ref());
                        }
                    }
                    InspectorAction::SetProjectDefer {
                        project_id,
                        defer_at,
                    } => {
                        if let Some(summary) = &mut self.project_summary
                            && summary.project.id == *project_id
                        {
                            summary.project.defer_at = defer_at.clone();
                            self.state
                                .project_drafts
                                .mark_defer_saved(*project_id, defer_at.as_ref());
                        }
                    }
                    InspectorAction::SetProjectDue { project_id, due_at } => {
                        if let Some(summary) = &mut self.project_summary
                            && summary.project.id == *project_id
                        {
                            summary.project.due_at = due_at.clone();
                            self.state
                                .project_drafts
                                .mark_due_saved(*project_id, due_at.as_ref());
                        }
                    }
                    _ => {}
                }
            }
        }

        fn task_defer(&self) -> Option<&FloatingLocalDateTime> {
            self.task_item.as_ref()?.task.defer_at.as_ref()
        }

        fn task_due(&self) -> Option<&FloatingLocalDateTime> {
            self.task_item.as_ref()?.task.due_at.as_ref()
        }

        fn project_due(&self) -> Option<&FloatingLocalDateTime> {
            self.project_summary.as_ref()?.project.due_at.as_ref()
        }
    }

    impl App for InspectorHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let ctx = InspectorRenderContext {
                selected_task: self.task_item.as_ref(),
                context_project: self.project_summary.as_ref(),
                all_projects: &[],
                folders: &[],
                tags: &[],
                counts: &self.counts,
                journal_mode: "wal",
                now_local: self.now_local,
                due_soon_days: 2,
                default_times: DefaultTimes::FACTORY,
                can_indent_selected_task: false,
                can_outdent_selected_task: false,
            };
            let emitted = render_inspector_panel(
                ui,
                &self.palette,
                &mut self.state,
                &mut self.text_edit,
                &ctx,
            );
            self.apply_emitted(&emitted);
            self.actions.extend(emitted);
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

    fn settle_frames(ctx: &mut Context, target: &mut Offscreen, app: &mut InspectorHarness) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        for _ in 0..8 {
            let out = ctx.frame(target, app);
            assert!(out.drawn);
            if !out.repaint {
                break;
            }
        }
    }

    fn click_node(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut InspectorHarness,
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

    #[test]
    fn offscreen_smart_date_input_live_preview_and_submit_normalization() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 15, 0)
            .unwrap();
        let theme = fovea_light_theme();
        let mut ctx = new_headless_context(theme);
        let mut target = Offscreen::new(340.0, 900.0, 1.0).expect("offscreen init");
        let mut app = InspectorHarness::with_task(&theme, now);
        settle_frames(&mut ctx, &mut target, &mut app);

        // 1. Typing `明天 18:00` shows live preview before pressing Enter.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::TextInput,
            "检查器截止日期",
        );
        ctx.input.text.push_str("明天 18:00");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            has_label_text(&ctx, "→ 2026-12-09 周三 18:00"),
            "live preview should appear beneath due input while typing natural language"
        );
        assert_eq!(app.task_due(), None);

        // 2. Pressing Enter commits normalized `2026-12-09 18:00` and hides preview.
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.task_due().map(FloatingLocalDateTime::as_str),
            Some("2026-12-09T18:00")
        );
        assert_eq!(app.state.task_drafts.due_text, "2026-12-09 18:00");
        assert!(
            !has_label_text(&ctx, "→ 2026-12-09 周三 18:00"),
            "preview should hide once draft normalizes to canonical YYYY-MM-DD HH:MM"
        );

        // 3. Typing `+3d` in Defer input previews `00:00` and commits normalized value.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::TextInput,
            "检查器推迟日期",
        );
        ctx.input.text.push_str("+3d");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            has_label_text(&ctx, "→ 2026-12-11 周五 00:00"),
            "defer shorthand `+3d` should preview start-of-day 00:00"
        );
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.task_defer().map(FloatingLocalDateTime::as_str),
            Some("2026-12-11T00:00")
        );
        assert_eq!(app.state.task_drafts.defer_text, "2026-12-11 00:00");

        // 4. Invalid in-progress draft shows soft error hint without dropping typed characters.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::TextInput,
            "检查器截止日期",
        );
        app.state.task_drafts.due_text = "明年啥时候".to_string();
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(has_label_text(
            &ctx,
            "无法识别日期，支持：明天 18:00、+3d、下周一、12/20"
        ));
        assert_eq!(app.state.task_drafts.due_text, "明年啥时候");

        // 5. Project inspector due input also supports shorthand preview + submit normalization.
        let mut proj_ctx = new_headless_context(theme);
        let mut proj_app = InspectorHarness::with_project(&theme, now);
        settle_frames(&mut proj_ctx, &mut target, &mut proj_app);
        click_node(
            &mut proj_ctx,
            &mut target,
            &mut proj_app,
            Role::TextInput,
            "检查器项目截止日期",
        );
        proj_ctx.input.text.push_str("+3d");
        assert!(proj_ctx.frame(&mut target, &mut proj_app).drawn);
        assert!(has_label_text(&proj_ctx, "→ 2026-12-11 周五 17:00"));
        proj_ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        proj_ctx.input.push_key(Key::Enter);
        assert!(proj_ctx.frame(&mut target, &mut proj_app).drawn);
        assert!(proj_ctx.frame(&mut target, &mut proj_app).drawn);
        assert_eq!(
            proj_app.project_due().map(FloatingLocalDateTime::as_str),
            Some("2026-12-11T17:00")
        );
        assert_eq!(proj_app.state.project_drafts.due_text, "2026-12-11 17:00");
    }

    #[test]
    fn offscreen_calendar_popover_time_presets_and_preserve_custom_time() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 15, 0)
            .unwrap();
        let theme = fovea_light_theme();
        let mut ctx = new_headless_context(theme);
        let mut target = Offscreen::new(360.0, 960.0, 1.0).expect("offscreen init");
        let mut app = InspectorHarness::with_task(&theme, now);
        settle_frames(&mut ctx, &mut target, &mut app);

        // 1. Open Due calendar popover and verify all 5 Due time presets exist (the factory
        //    default 17:00 merged with the common times).
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "选择截止日期",
        );
        for label in ["09:00", "12:00", "17:00", "18:00", "21:00"] {
            assert!(
                find_node_bounds(&ctx, Role::Button, &format!("截止时刻：{label}")).is_some(),
                "expected due time preset button {label}"
            );
        }

        // 2. Clicking `18:00` when unset defaults date to today (2026-12-08) + 18:00 and activates pill.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "截止时刻：18:00",
        );
        assert_eq!(
            app.task_due().map(FloatingLocalDateTime::as_str),
            Some("2026-12-08T18:00")
        );
        assert_eq!(
            find_node_value(&ctx, Role::Button, "截止时刻：18:00").as_deref(),
            Some("已选中")
        );

        // 3. Picking day `2026-12-20` on the calendar preserves custom time `18:00`!
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "2026-12-20");
        assert_eq!(
            app.task_due().map(FloatingLocalDateTime::as_str),
            Some("2026-12-20T18:00")
        );

        // 4. Open Defer calendar popover, verify all 5 Defer presets, and click `09:00`.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "选择推迟日期",
        );
        for label in ["00:00", "09:00", "12:00", "14:00", "18:00"] {
            assert!(
                find_node_bounds(&ctx, Role::Button, &format!("推迟时刻：{label}")).is_some(),
                "expected defer time preset button {label}"
            );
        }
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "推迟时刻：09:00",
        );
        assert_eq!(
            app.task_defer().map(FloatingLocalDateTime::as_str),
            Some("2026-12-08T09:00")
        );
        assert_eq!(
            find_node_value(&ctx, Role::Button, "推迟时刻：09:00").as_deref(),
            Some("已选中")
        );
    }

    #[test]
    fn offscreen_inspector_light_dark_and_30_frame_steady_state_no_repaint() {
        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 15, 0)
            .unwrap();

        for (name, theme) in [("light", fovea_light_theme()), ("dark", fovea_dark_theme())] {
            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(360.0, 960.0, 1.0).expect("offscreen init");
            let mut app = InspectorHarness::with_task(&theme, now);

            // Phase 1: Base inspector steady state (30 consecutive frames, repaint == false)
            settle_frames(&mut ctx, &mut target, &mut app);
            for frame_idx in 0..30 {
                let out = ctx.frame(&mut target, &mut app);
                assert!(
                    !out.repaint,
                    "[{name}] base inspector requested repaint on steady frame {frame_idx}"
                );
            }

            // Phase 2: Live preview visible steady state (30 consecutive frames, repaint == false)
            app.state.task_drafts.due_text = "明天 18:00".to_string();
            settle_frames(&mut ctx, &mut target, &mut app);
            assert!(has_label_text(&ctx, "→ 2026-12-09 周三 18:00"));
            for frame_idx in 0..30 {
                let out = ctx.frame(&mut target, &mut app);
                assert!(
                    !out.repaint,
                    "[{name}] live preview requested repaint on steady frame {frame_idx}"
                );
            }

            // Phase 3: Calendar popover with time preset bar open (30 frames, repaint == false)
            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "选择截止日期",
            );
            assert!(find_node_bounds(&ctx, Role::Button, "截止时刻：18:00").is_some());
            settle_frames(&mut ctx, &mut target, &mut app);
            for frame_idx in 0..30 {
                let out = ctx.frame(&mut target, &mut app);
                assert!(
                    !out.repaint,
                    "[{name}] calendar popover requested repaint on steady frame {frame_idx}"
                );
            }
        }
    }

    #[test]
    fn calendar_conversion_preserves_custom_time_or_applies_kind_default() {
        let picked = Date::new(2026, 12, 20).unwrap();
        let factory = DefaultTimes::FACTORY;
        let fresh_defer = date_from_calendar(picked, None, ScheduleKind::Defer, factory).unwrap();
        assert_eq!(fresh_defer.as_str(), "2026-12-20T00:00");
        assert_eq!(to_cpui_date(&fresh_defer), Some(picked));

        let fresh_due = date_from_calendar(picked, None, ScheduleKind::Due, factory).unwrap();
        assert_eq!(fresh_due.as_str(), "2026-12-20T17:00");

        let existing = normalize_due_at("2026-12-05T09:15").unwrap();
        let moved =
            date_from_calendar(picked, Some(&existing), ScheduleKind::Due, factory).unwrap();
        assert_eq!(moved.as_str(), "2026-12-20T09:15");

        let existing_defer = normalize_defer_at("2026-12-05T08:30").unwrap();
        let moved_defer =
            date_from_calendar(picked, Some(&existing_defer), ScheduleKind::Defer, factory)
                .unwrap();
        assert_eq!(moved_defer.as_str(), "2026-12-20T08:30");
    }

    #[test]
    fn parses_estimated_minutes_and_rejects_invalid_values() {
        assert_eq!(parse_estimated_minutes_input("").unwrap(), None);
        assert_eq!(parse_estimated_minutes_input("0").unwrap(), None);
        assert_eq!(parse_estimated_minutes_input("30").unwrap(), Some(30));
        assert_eq!(parse_estimated_minutes_input("45m").unwrap(), Some(45));
        assert_eq!(parse_estimated_minutes_input("60 分钟").unwrap(), Some(60));
        assert!(parse_estimated_minutes_input("-10").is_err());
        assert!(parse_estimated_minutes_input("abc").is_err());
        assert!(parse_estimated_minutes_input("100000").is_err());
    }

    #[test]
    fn project_review_dates_use_local_timezone_consistently_with_review_workbench() {
        use chrono::FixedOffset;
        use fovea_core::{Project, ProjectStatus, ProjectType, UtcTimestamp};
        use uuid::Uuid;

        use super::format_project_review_dates_in_tz;

        let tz_plus8 = FixedOffset::east_opt(8 * 3600).expect("+08:00 offset");
        let last_reviewed = UtcTimestamp::parse("2026-11-30T18:00:00Z").expect("valid UTC");
        let project = Project {
            id: Uuid::new_v4(),
            title: "跨午夜检查项目".to_string(),
            note: None,
            folder_id: None,
            sort_key: "a0".to_string(),
            project_type: ProjectType::Parallel,
            status: ProjectStatus::Active,
            auto_complete: false,
            flagged: false,
            defer_at: None,
            planned_at: None,
            due_at: None,
            review_interval_days: Some(7),
            last_reviewed_at: Some(last_reviewed.clone()),
            next_review_at: None,
            created_at: last_reviewed.clone(),
            modified_at: last_reviewed.clone(),
            completed_at: None,
            dropped_at: None,
            deleted_at: None,
        };

        let (inspector_last, inspector_next) =
            format_project_review_dates_in_tz(&project, &tz_plus8);
        assert_eq!(inspector_last, "上次检查：2026-12-01");
        assert_eq!(inspector_next.as_deref(), Some("下次检查：2026-12-08"));

        // Verify exact consistency with the Review workbench timezone formatter.
        let next_date = project
            .next_review_at()
            .map(|ts| ts.to_datetime().with_timezone(&tz_plus8).date_naive());
        let review_item = crate::review_ui::ReviewProjectItem::with_optional_cadence(
            project.id,
            project.title.clone(),
            None,
            Vec::new(),
            project.status,
            project.project_type,
            project.flagged,
            project.last_reviewed_at.clone(),
            project.review_interval_days,
            next_date,
            false,
            0,
            0,
            chrono::NaiveDate::from_ymd_opt(2026, 12, 1).unwrap(),
        );
        assert_eq!(
            format!(
                "上次检查：{}",
                review_item.last_reviewed_label_in_tz(&tz_plus8)
            ),
            inspector_last
        );
        assert_eq!(
            review_item
                .effective_next_review_date()
                .map(|d| format!("下次检查：{}", d.format("%Y-%m-%d"))),
            inspector_next
        );
    }

    #[test]
    fn opt17_planned_schedule_smart_parser_preview_and_quick_offsets() {
        use super::{
            PLANNED_TIME_PRESETS, apply_planned_quick_offset, parse_planned_schedule_input_at,
            planned_date_from_calendar, preview_planned_schedule_input,
        };
        use fovea_core::ScheduleQuickOffset;

        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 15, 0)
            .unwrap();
        let today = now.date();
        let factory = DefaultTimes::FACTORY;

        assert_eq!(
            parse_planned_schedule_input_at("", now, factory).unwrap(),
            None
        );
        assert_eq!(
            parse_planned_schedule_input_at("明天", now, factory)
                .unwrap()
                .unwrap()
                .as_str(),
            "2026-12-09T00:00"
        );
        assert_eq!(
            parse_planned_schedule_input_at("+2d", now, factory)
                .unwrap()
                .unwrap()
                .as_str(),
            "2026-12-10T00:00"
        );
        assert_eq!(
            parse_planned_schedule_input_at("周五 09:30", now, factory)
                .unwrap()
                .unwrap()
                .as_str(),
            "2026-12-11T09:30"
        );
        assert!(parse_planned_schedule_input_at("无效日期xyz", now, factory).is_err());

        // Live preview shows resolved date for shorthand and hides when already canonical.
        assert_eq!(
            preview_planned_schedule_input("2026-12-09 00:00", now, factory),
            ScheduleInputPreview::Hidden
        );
        assert!(matches!(
            preview_planned_schedule_input("明天", now, factory),
            ScheduleInputPreview::Resolved { ref parsed, .. } if parsed.as_str() == "2026-12-09T00:00"
        ));

        // Quick offset preserves custom HH:MM or defaults to 00:00.
        let preset_today =
            apply_planned_quick_offset(None, today, ScheduleQuickOffset::Today, factory).unwrap();
        assert_eq!(preset_today.as_str(), "2026-12-08T00:00");
        let with_custom = normalize_defer_at("2026-12-08T09:30").unwrap();
        let plus_week = apply_planned_quick_offset(
            Some(&with_custom),
            today,
            ScheduleQuickOffset::PlusWeeks(1),
            factory,
        )
        .unwrap();
        assert_eq!(plus_week.as_str(), "2026-12-15T09:30");

        let cal_dt = planned_date_from_calendar(
            Date::new(2026, 12, 20).unwrap(),
            Some(&with_custom),
            factory,
        )
        .unwrap();
        assert_eq!(cal_dt.as_str(), "2026-12-20T09:30");
        assert_eq!(PLANNED_TIME_PRESETS.len(), 4);

        // The configured default time for planned dates replaces the factory 00:00.
        let custom = custom_default_times();
        assert_eq!(
            parse_planned_schedule_input_at("明天", now, custom)
                .unwrap()
                .unwrap()
                .as_str(),
            "2026-12-09T09:30"
        );
        assert!(matches!(
            preview_planned_schedule_input("明天", now, custom),
            ScheduleInputPreview::Resolved { ref parsed, .. } if parsed.as_str() == "2026-12-09T09:30"
        ));
        assert_eq!(
            apply_planned_quick_offset(None, today, ScheduleQuickOffset::PlusDays(1), custom)
                .unwrap()
                .as_str(),
            "2026-12-09T09:30"
        );
        assert_eq!(
            planned_date_from_calendar(Date::new(2026, 12, 20).unwrap(), None, custom)
                .unwrap()
                .as_str(),
            "2026-12-20T09:30"
        );
    }

    #[test]
    fn opt17_task_inspector_three_stage_schedule_and_30_frame_steady_repaint() {
        use super::InspectorPlannedAction;

        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let theme = fovea_light_theme();
        let mut ctx = new_headless_context(theme);
        let mut target = Offscreen::new(340.0, 1200.0, 1.0).expect("offscreen");
        let mut app = InspectorHarness::with_task(&theme, now);
        let task_id = app.task_item.as_ref().unwrap().task.id;

        settle_frames(&mut ctx, &mut target, &mut app);

        // Verify exact 3-stage vertical ordering: 推迟 < 计划 < 截止.
        let defer_rect = find_node_bounds(&ctx, Role::TextInput, "检查器推迟日期")
            .expect("defer input must exist");
        let planned_rect = find_node_bounds(&ctx, Role::TextInput, "检查器计划日期")
            .expect("planned input must exist");
        let due_rect = find_node_bounds(&ctx, Role::TextInput, "检查器截止日期")
            .expect("due input must exist");
        assert!(
            defer_rect.y0 < planned_rect.y0 && planned_rect.y0 < due_rect.y0,
            "expected vertical order 推迟 < 计划 < 截止, got defer={defer_rect:?}, planned={planned_rect:?}, due={due_rect:?}"
        );

        // Clicking `计划：今天` emits InspectorPlannedAction::SetTaskPlanned.
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "计划：今天");
        let emitted = app.state.take_planned_actions();
        assert_eq!(
            emitted,
            vec![InspectorPlannedAction::SetTaskPlanned {
                task_id,
                planned_at: Some(normalize_defer_at("2026-12-08T00:00").unwrap()),
            }]
        );

        // Apply planned_at to task model and verify `清除计划` clears it.
        if let Some(item) = app.task_item.as_mut() {
            item.task.planned_at = Some(normalize_defer_at("2026-12-08T00:00").unwrap());
            item.effective.effective_planned_at = item.task.planned_at.clone();
        }
        settle_frames(&mut ctx, &mut target, &mut app);

        click_node(&mut ctx, &mut target, &mut app, Role::Button, "清除计划");
        let cleared = app.state.take_planned_actions();
        assert_eq!(
            cleared,
            vec![InspectorPlannedAction::SetTaskPlanned {
                task_id,
                planned_at: None,
            }]
        );

        // 30 consecutive steady-state frames must maintain repaint == false.
        settle_frames(&mut ctx, &mut target, &mut app);
        for frame_idx in 0..30 {
            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn);
            assert!(
                !out.repaint,
                "frame #{frame_idx}: steady-state Task Inspector with 计划 section must not request repaint"
            );
        }
    }

    #[test]
    fn opt17_project_inspector_planned_schedule_and_dirty_draft_flush() {
        use super::InspectorPlannedAction;

        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let theme = fovea_dark_theme();
        let mut ctx = new_headless_context(theme);
        let mut target = Offscreen::new(340.0, 1200.0, 1.0).expect("offscreen");
        let mut app = InspectorHarness::with_project(&theme, now);
        let project_id = app.project_summary.as_ref().unwrap().project.id;

        settle_frames(&mut ctx, &mut target, &mut app);

        let defer_rect = find_node_bounds(&ctx, Role::TextInput, "检查器项目推迟日期")
            .expect("project defer input");
        let planned_rect = find_node_bounds(&ctx, Role::TextInput, "检查器项目计划日期")
            .expect("project planned input");
        let due_rect = find_node_bounds(&ctx, Role::TextInput, "检查器项目截止日期")
            .expect("project due input");
        assert!(defer_rect.y0 < planned_rect.y0 && planned_rect.y0 < due_rect.y0);

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "项目计划：+1 天",
        );
        let emitted = app.state.take_planned_actions();
        assert_eq!(
            emitted,
            vec![InspectorPlannedAction::SetProjectPlanned {
                project_id,
                planned_at: Some(normalize_defer_at("2026-12-09T00:00").unwrap()),
            }]
        );

        // Dirty draft flush collects natural-language planned date cleanly.
        app.state.project_drafts.planned_text = "明天 09:00".to_string();
        let (flushed, errs) = app.state.collect_all_dirty_planned_actions(None, None);
        assert!(errs.is_empty());
        assert_eq!(
            flushed,
            vec![InspectorPlannedAction::SetProjectPlanned {
                project_id,
                planned_at: Some(normalize_defer_at("2026-12-09T09:00").unwrap()),
            }]
        );

        // 30 idle frames maintain repaint == false.
        settle_frames(&mut ctx, &mut target, &mut app);
        for frame_idx in 0..30 {
            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn);
            assert!(
                !out.repaint,
                "frame #{frame_idx}: steady-state Project Inspector must not request repaint"
            );
        }
    }

    #[test]
    fn opt28_inspector_task_reminders_card_follow_custom_mute_offscreen() {
        use fovea_core::{REMINDER_LEAD_1H, TaskNotificationConfig};

        use super::InspectorExtAction;

        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let theme = fovea_light_theme();
        let mut ctx = new_headless_context(theme);
        let mut target = Offscreen::new(340.0, 1400.0, 1.0).expect("offscreen");
        let mut app = InspectorHarness::with_task(&theme, now);
        let task_id = app.task_item.as_ref().unwrap().task.id;

        settle_frames(&mut ctx, &mut target, &mut app);
        assert!(has_label_text(&ctx, "跟随全局默认"));

        // 1. Switch to `自定义` -> emits JSON config.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "任务提醒：自定义",
        );
        let acts = app.state.take_ext_actions();
        let custom_json = match acts.last() {
            Some(InspectorExtAction::SetTaskNotificationOffsets {
                task_id: tid,
                notification_offsets_json: Some(json),
            }) => {
                assert_eq!(*tid, task_id);
                json.clone()
            }
            other => panic!("expected custom SetTaskNotificationOffsets, got {other:?}"),
        };
        app.task_item
            .as_mut()
            .unwrap()
            .task
            .notification_offsets_json = Some(custom_json);
        settle_frames(&mut ctx, &mut target, &mut app);

        // 2. Toggle `+1h` & `计划到达` inside custom card.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "任务提醒：提前 1 小时",
        );
        let acts2 = app.state.take_ext_actions();
        let json2 = match acts2.last() {
            Some(InspectorExtAction::SetTaskNotificationOffsets {
                notification_offsets_json: Some(json),
                ..
            }) => json.clone(),
            other => panic!("expected updated json, got {other:?}"),
        };
        let cfg2 = TaskNotificationConfig::from_json_opt(Some(&json2)).unwrap();
        assert!(cfg2.has_before_due_lead(REMINDER_LEAD_1H));
        app.task_item
            .as_mut()
            .unwrap()
            .task
            .notification_offsets_json = Some(json2);
        settle_frames(&mut ctx, &mut target, &mut app);

        // 3. Switch to `静音` -> emits muted config.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "任务提醒：静音",
        );
        let acts3 = app.state.take_ext_actions();
        let json3 = match acts3.last() {
            Some(InspectorExtAction::SetTaskNotificationOffsets {
                notification_offsets_json: Some(json),
                ..
            }) => json.clone(),
            other => panic!("expected muted json, got {other:?}"),
        };
        assert!(
            TaskNotificationConfig::from_json_opt(Some(&json3))
                .unwrap()
                .muted
        );
    }

    #[test]
    fn opt29_project_inspector_direct_edit_next_review_at_and_reset_offscreen() {
        use super::InspectorExtAction;

        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let theme = fovea_light_theme();
        let mut ctx = new_headless_context(theme);
        let mut target = Offscreen::new(340.0, 1400.0, 1.0).expect("offscreen");
        let mut app = InspectorHarness::with_project(&theme, now);
        let project_id = app.project_summary.as_ref().unwrap().project.id;

        settle_frames(&mut ctx, &mut target, &mut app);

        // 1. Type `2026-12-25` in the direct next-review date input and submit with Enter.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::TextInput,
            "检查器项目下次检查日期",
        );
        ctx.input.keys.push(Key::SelectAll);
        ctx.input.keys.push(Key::Backspace);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str("2026-12-25");
        ctx.input.keys.push(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        settle_frames(&mut ctx, &mut target, &mut app);

        let emitted = app.state.take_ext_actions();
        let set_ts = match emitted.last() {
            Some(InspectorExtAction::SetProjectNextReviewAt {
                project_id: pid,
                next_review_at: Some(ts),
            }) => {
                assert_eq!(*pid, project_id);
                ts.clone()
            }
            other => panic!("expected SetProjectNextReviewAt(Some), got {other:?}"),
        };
        assert_eq!(super::format_utc_review_date_input(&set_ts), "2026-12-25");

        // 2. Persist explicit override onto model -> `[恢复按周期推算]` button appears and clears it.
        app.project_summary.as_mut().unwrap().project.next_review_at = Some(set_ts.clone());
        app.state
            .project_drafts
            .mark_next_review_saved(project_id, Some(&set_ts));
        settle_frames(&mut ctx, &mut target, &mut app);

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "恢复按周期推算下次检查日期",
        );
        let reset_acts = app.state.take_ext_actions();
        assert_eq!(
            reset_acts.last(),
            Some(&InspectorExtAction::SetProjectNextReviewAt {
                project_id,
                next_review_at: None,
            })
        );
    }

    #[test]
    fn opt29_inspector_adaptive_multiline_title_enter_commit_and_esc_revert_offscreen() {
        use super::estimate_inspector_title_rows;

        assert_eq!(estimate_inspector_title_rows("短标题"), 1);
        let long_title =
            "这是一个非常长的季度发布前全链路灰度验收与跨团队沟通对齐任务标题需要自动换行完整展示";
        assert!(
            estimate_inspector_title_rows(long_title) >= 2,
            "long title must expand to multiple lines"
        );

        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let theme = fovea_light_theme();
        let mut ctx = new_headless_context(theme);
        let mut target = Offscreen::new(340.0, 960.0, 1.0).expect("offscreen");
        let mut app = InspectorHarness::with_task(&theme, now);
        app.task_item.as_mut().unwrap().task.title = long_title.to_string();
        settle_frames(&mut ctx, &mut target, &mut app);

        // Long title renders as MultilineTextInput (wrapping cleanly without truncation).
        let multi_bounds = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务标题")
            .expect("long title must render as MultilineTextInput");
        assert!(
            multi_bounds.height() > 42.0,
            "multiline title box should be taller than single-line input, got {:.1}",
            multi_bounds.height()
        );

        // 1. Focus, type suffix, press Esc -> reverts to persisted long_title with zero UpdateTaskTitle.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::MultilineTextInput,
            "检查器任务标题",
        );
        ctx.input.text.push_str("（草稿）");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        app.actions.clear();
        ctx.input.push_key(Key::Escape);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.state.task_drafts.title, long_title);
        assert!(
            !app.actions
                .iter()
                .any(|a| matches!(a, InspectorAction::UpdateTaskTitle { .. })),
            "Esc must revert without emitting UpdateTaskTitle"
        );

        // 2. Focus, select all, type updated long title, press Enter -> commits WITHOUT newline!
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::MultilineTextInput,
            "检查器任务标题",
        );
        let updated_long_title = format!("{long_title}（已确认）");
        ctx.input.push_key(Key::SelectAll);
        ctx.input.push_key(Key::Backspace);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str(&updated_long_title);
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            !app.state.task_drafts.title.contains('\n'),
            "Enter must never leave a newline character in task title"
        );
        let committed = app.actions.iter().find_map(|a| match a {
            InspectorAction::UpdateTaskTitle { title, .. } => Some(title.clone()),
            _ => None,
        });
        assert_eq!(committed.as_deref(), Some(updated_long_title.as_str()));
    }

    #[test]
    fn opt29_inspector_bottom_ellipsis_section_visibility_persist_150dpi_and_30_frame_steady() {
        use super::{
            InspectorExtAction, InspectorVisibleSections, SETTING_INSPECTOR_VISIBLE_SECTIONS,
        };

        assert_eq!(
            SETTING_INSPECTOR_VISIBLE_SECTIONS,
            "inspector_visible_sections"
        );
        let custom = InspectorVisibleSections {
            repeat: false,
            reminder: false,
            ..InspectorVisibleSections::default()
        };
        assert_eq!(custom.hidden_count(), 2);
        let json = custom.to_json_string();
        assert_eq!(InspectorVisibleSections::from_json_str(&json), custom);

        let now = NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        for theme in [fovea_light_theme(), fovea_dark_theme()] {
            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(340.0, 960.0, 1.5).expect("150% DPI offscreen");
            let mut app = InspectorHarness::with_task(&theme, now);
            settle_frames(&mut ctx, &mut target, &mut app);

            // Default: all sections visible (estimate input exists).
            assert!(
                find_node_bounds(&ctx, Role::TextInput, "检查器预计时长分钟数").is_some(),
                "estimate section should be visible by default"
            );

            // Click bottom-right `...` button to open section visibility customizer popover.
            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "定制检查器显示区段",
            );
            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::CheckBox,
                "检查器区段：预计时长",
            );
            let acts = app.state.take_ext_actions();
            assert!(matches!(
                acts.last(),
                Some(InspectorExtAction::SetVisibleSections(s)) if !s.estimate
            ));
            assert!(
                find_node_bounds(&ctx, Role::TextInput, "检查器预计时长分钟数").is_none(),
                "estimate section must hide immediately when unchecked"
            );

            // Restore all via `恢复显示全部检查器区段` and sync_visible_sections.
            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "恢复显示全部检查器区段",
            );
            let restore_acts = app.state.take_ext_actions();
            assert!(matches!(
                restore_acts.last(),
                Some(InspectorExtAction::SetVisibleSections(s)) if s.hidden_count() == 0
            ));
            app.state
                .sync_visible_sections(InspectorVisibleSections::default());

            // Close popover with Escape (avoiding focusing any TextInput) and verify 30 steady-state frames at 150% DPI.
            ctx.input.push_key(Key::Escape);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            settle_frames(&mut ctx, &mut target, &mut app);
            for frame_idx in 0..30 {
                let out = ctx.frame(&mut target, &mut app);
                assert!(out.drawn);
                assert!(
                    !out.repaint,
                    "frame #{frame_idx}: Inspector at 150% DPI must settle with repaint == false"
                );
            }
        }
    }
}
