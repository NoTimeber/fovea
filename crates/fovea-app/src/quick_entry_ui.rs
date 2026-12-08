//! OmniFocus 4-inspired enhanced Quick Entry modal (`OPT-07`).
//!
//! Preserves Fovea's "1-second blind-type capture" primary path while layering an unobtrusive
//! optional metadata capsule bar and brainstorming continuous-capture mode directly inside a
//! centered floating modal card:
//!
//! 1. **Zero-friction primary path**: opening auto-focuses the top title `TextInput`; typing a
//!    title and pressing `Enter` immediately emits [`QuickEntryModalAction::SubmitAndClose`]
//!    (defaulting to Inbox with no metadata) and closes the modal.
//! 2. **Compact optional metadata capsule strip** (beneath the title input):
//!    - **Project capsule** (`📥 收件箱` default): toggles a filterable active-project picker.
//!    - **Tags capsule** (`+ 标签` default): toggles a multi-select tag picker supporting both
//!      existing tag toggles and on-the-fly new tag names submitted together in the payload.
//!    - **Due date capsule** (`+ 截止` default): toggles a lightweight schedule picker reusing
//!      [`crate::inspector::parse_schedule_input_with_defaults`] (natural-language / shorthand
//!      inputs such as `明天 18:00` or `+3d` with live preview), 5-segment quick offsets,
//!      `ui.calendar`, and wall-clock time preset capsules.
//!    - **Defer date capsule** (`+ 推迟` default): identical natural-language + calendar + quick
//!      offset + defer time preset workflow.
//!    - **Flag toggle capsule**: one-click orange flagged toggle.
//!    - **Note fold toggle** (`+ 备注`): expands/collapses a compact multiline `Textarea` directly
//!      below the capsule strip.
//! 3. **Continuous capture mode** (brainstorming):
//!    - Pressing `Ctrl+Enter` / `Cmd+Enter`, `Shift+Enter`, or clicking `[保存并继续]` emits
//!      [`QuickEntryModalAction::SubmitAndContinue`], clears title, note, and transient metadata
//!      (preserving or resetting the chosen context project according to
//!      [`QuickEntryModalState::preserve_project_on_continue`]), keeps the modal open, and
//!      automatically refocuses the title input on the next frame.
//!    - Pressing `Escape` dismisses an open sub-picker first (returning focus to the title input)
//!      or closes the modal cleanly; clicking the dimmed backdrop also closes the modal cleanly.
//!
//! Design guarantees for CPUI 0.1.3:
//! - **Zero closed overhead**: when `!state.is_open`, zero nodes or overlays are declared.
//! - **Zero steady-state repaint churn**: both closed and open resting frames maintain
//!   `repaint == false` across 30+ consecutive frames.
//! - **Viewport & 150% HiDPI safety**: centered card and embedded pickers stay strictly inside
//!   logical viewport bounds across Light & Dark palettes at 100% and 150% scale factors.

use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike};
use cpui::accesskit::Role;
use cpui::{
    Color, CursorIcon, Font, FontWeight, IconName, Input, Key, KeyCode, Place, Rect, Sizing, Style,
    Ui,
};
use fovea_core::{
    CreateTaskInput, DefaultTimes, FloatingLocalDateTime, ProjectStatus, ProjectSummary,
    ScheduleKind, ScheduleQuickOffset, TagStatus, TagSummary, TimeOfDay,
    apply_quick_offset_with_default,
};
use uuid::Uuid;

use crate::inline_edit::{
    filter_active_projects, filter_tags, inbox_project_option_matches, normalize_note_text,
};
use crate::inspector::{
    ScheduleInputPreview, apply_planned_quick_offset, apply_time_preset, date_from_calendar,
    parse_planned_schedule_input_at, parse_schedule_input_with_defaults,
    planned_date_from_calendar, preview_planned_schedule_input, preview_schedule_input,
    schedule_time_presets, to_cpui_date,
};
use crate::theme::{
    COLOR_INBOX, COLOR_PROJECTS, COLOR_TAGS, Palette, format_compact_schedule_for_kind,
    format_inspector_schedule, project_status_label, tag_status_label,
};
use crate::widgets::{
    canvas_activated, focusable_button_canvas, outline_icon_button, paint_solid_flag,
};

// ---------------------------------------------------------------------------
// 1. Constants
// ---------------------------------------------------------------------------

/// Maximum logical width of the centered Quick Entry modal card.
pub const QUICK_ENTRY_MAX_CARD_WIDTH: f32 = 592.0;

/// Minimum logical viewport margin kept around the centered Quick Entry card.
pub const QUICK_ENTRY_VIEWPORT_MARGIN: f32 = 12.0;

/// Placeholder text shown in the top title input.
pub const QUICK_ENTRY_TITLE_PLACEHOLDER: &str = "输入任务标题，按 Enter 立即保存…";

/// Placeholder text shown in the expandable multiline note textarea.
pub const QUICK_ENTRY_NOTE_PLACEHOLDER: &str = "添加备注（支持多行，Ctrl+Enter 保存并继续）…";

/// Height of each optional metadata capsule button.
const CAPSULE_HEIGHT: f32 = 26.0;

/// Maximum logical width of a single metadata capsule before ellipsis truncation.
const CAPSULE_MAX_WIDTH: f32 = 172.0;

/// Height of each selectable row inside Project / Tags sub-pickers.
const PICKER_ROW_HEIGHT: f32 = 28.0;

/// Maximum height of scrollable project / tag option lists inside sub-pickers.
const PICKER_LIST_MAX_HEIGHT: f32 = 168.0;

const COLOR_TRANSPARENT: Color = Color::hex(0x000000).alpha(0.0);

// ---------------------------------------------------------------------------
// 2. Public Model, Payload & Action Types
// ---------------------------------------------------------------------------

/// Which metadata sub-picker panel is currently expanded inside the Quick Entry modal.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuickEntryPickerKind {
    /// Filterable active-project picker (`收件箱` + active projects).
    Project,
    /// Multi-select tag toggle + on-the-fly new tag creation picker.
    Tags,
    /// Due date picker (natural language input + quick offsets + `ui.calendar` + time presets).
    DueDate,
    /// Planned date picker (natural language input + quick offsets + `ui.calendar` + time presets, `OPT-17`).
    PlannedDate,
    /// Defer date picker (natural language input + quick offsets + `ui.calendar` + time presets).
    DeferDate,
}

impl QuickEntryPickerKind {
    /// Human-readable Simplified Chinese panel title.
    pub const fn title(self) -> &'static str {
        match self {
            Self::Project => "选择所属项目",
            Self::Tags => "选择或新建标签",
            Self::DueDate => "设置截止日期",
            Self::PlannedDate => "设置计划日期",
            Self::DeferDate => "设置推迟日期",
        }
    }

    /// Corresponding [`ScheduleKind`] for due/defer date pickers.
    pub const fn schedule_kind(self) -> Option<ScheduleKind> {
        match self {
            Self::DueDate => Some(ScheduleKind::Due),
            Self::DeferDate => Some(ScheduleKind::Defer),
            Self::Project | Self::Tags | Self::PlannedDate => None,
        }
    }
}

/// Complete task creation draft emitted when the user submits Quick Entry.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct QuickEntryDraftPayload {
    /// Trimmed non-empty task title.
    pub title: String,
    /// Optional target project (`None` routes directly into Inbox).
    pub project_id: Option<Uuid>,
    /// Existing tag IDs to attach to the created task.
    pub tag_ids: Vec<Uuid>,
    /// Brand-new tag names typed on the fly to create and attach alongside `tag_ids`.
    pub new_tag_names: Vec<String>,
    /// Optional explicit due timestamp.
    pub due_at: Option<FloatingLocalDateTime>,
    /// Optional explicit planned timestamp (`OPT-17`).
    pub planned_at: Option<FloatingLocalDateTime>,
    /// Optional explicit defer timestamp.
    pub defer_at: Option<FloatingLocalDateTime>,
    /// Whether the created task should be flagged.
    pub flagged: bool,
    /// Normalized multiline note (`""` when blank or whitespace-only).
    pub note: String,
}

impl QuickEntryDraftPayload {
    /// Returns `true` when this payload captures a plain Inbox task with no optional metadata.
    pub fn is_plain_inbox_capture(&self) -> bool {
        self.project_id.is_none()
            && self.tag_ids.is_empty()
            && self.new_tag_names.is_empty()
            && self.due_at.is_none()
            && self.planned_at.is_none()
            && self.defer_at.is_none()
            && !self.flagged
            && self.note.is_empty()
    }

    /// Maps this Quick Entry payload into a [`CreateTaskInput`] carrying `defer_at`, `planned_at`,
    /// `due_at`, `project_id`, `flagged`, and `note` (`OPT-17`).
    pub fn to_create_task_input(&self) -> CreateTaskInput {
        let note = (!self.note.trim().is_empty()).then(|| self.note.clone());
        CreateTaskInput {
            title: self.title.trim().to_string(),
            note,
            project_id: self.project_id,
            defer_at: self.defer_at.clone(),
            planned_at: self.planned_at.clone(),
            due_at: self.due_at.clone(),
            flagged: self.flagged,
            ..CreateTaskInput::default()
        }
    }
}

/// Semantic outcome returned by [`render_quick_entry_modal_v2`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum QuickEntryModalAction {
    /// Create the task described by the payload and close the Quick Entry modal.
    SubmitAndClose(QuickEntryDraftPayload),
    /// Create the task described by the payload, reset transient fields, keep the modal open,
    /// and refocus the title input on the next frame for rapid continuous capture.
    SubmitAndContinue(QuickEntryDraftPayload),
    /// Dismiss the Quick Entry modal without creating a task.
    Close,
}

/// Read-only in-memory context passed to [`render_quick_entry_modal_v2`] (zero SQLite I/O).
pub struct QuickEntryRenderContext<'a> {
    /// Cached project summaries for the filterable Project capsule picker.
    pub projects: &'a [ProjectSummary],
    /// Cached tag summaries for the multi-select Tags capsule picker.
    pub tags: &'a [TagSummary],
    /// Current local wall-clock timestamp used for natural-language parsing and quick offsets.
    pub now_local: NaiveDateTime,
    /// Default times added to date-only defer / planned / due input (factory defaults unless
    /// set through [`Self::with_default_times`]).
    pub default_times: DefaultTimes,
}

impl<'a> QuickEntryRenderContext<'a> {
    /// Constructs a [`QuickEntryRenderContext`] from borrowed in-memory slices and wall clock.
    pub const fn new(
        projects: &'a [ProjectSummary],
        tags: &'a [TagSummary],
        now_local: NaiveDateTime,
    ) -> Self {
        Self {
            projects,
            tags,
            now_local,
            default_times: DefaultTimes::FACTORY,
        }
    }

    /// Sets the user's configured default times for date-only defer / planned / due input.
    pub const fn with_default_times(mut self, default_times: DefaultTimes) -> Self {
        self.default_times = default_times;
        self
    }
}

// ---------------------------------------------------------------------------
// 3. Quick Entry Modal State Machine
// ---------------------------------------------------------------------------

/// Self-contained state machine for Fovea's enhanced Quick Entry modal (`OPT-07`).
#[derive(Debug, Clone)]
pub struct QuickEntryModalState {
    /// Whether the Quick Entry modal is currently visible.
    pub is_open: bool,
    /// Live editable title draft.
    pub title: String,
    /// Selected destination project (`None` = Inbox).
    pub project_id: Option<Uuid>,
    /// Selected existing tag IDs (deduplicated in insertion order).
    pub tag_ids: Vec<Uuid>,
    /// Newly typed tag names to create and bind upon submission (deduplicated case-insensitively).
    pub new_tag_names: Vec<String>,
    /// Optional due date/time draft.
    pub due_at: Option<FloatingLocalDateTime>,
    /// Optional planned date/time draft (`OPT-17`).
    pub planned_at: Option<FloatingLocalDateTime>,
    /// Optional defer date/time draft.
    pub defer_at: Option<FloatingLocalDateTime>,
    /// Whether the draft task is flagged.
    pub flagged: bool,
    /// Live multiline note draft.
    pub note: String,
    /// Whether the compact multiline note `Textarea` is currently expanded.
    pub note_expanded: bool,
    /// Currently open metadata sub-picker panel, if any.
    pub active_picker: Option<QuickEntryPickerKind>,
    /// Search filter draft for the Project picker.
    pub project_filter: String,
    /// Search / create draft for the Tags picker.
    pub tag_filter: String,
    /// Natural-language or canonical schedule text draft for the active Due/Defer picker.
    pub schedule_input: String,
    /// Optional inline validation hint for the active Due/Defer picker.
    pub schedule_error: Option<String>,
    /// Whether `SubmitAndContinue` preserves the selected `project_id` context across consecutive
    /// captures (default `true`; title, note, tags, dates, and flag are always reset).
    pub preserve_project_on_continue: bool,
    /// Number of tasks already submitted during the current continuous-capture session.
    pub continued_count: usize,
    /// Requests automatic keyboard focus for the top title input on the next frame.
    pub focus_title_requested: bool,
    /// Requests automatic keyboard focus for the expanded note textarea on the next frame.
    pub focus_note_requested: bool,
    /// Requests automatic keyboard focus for the active sub-picker's text input on the next frame.
    pub focus_picker_input_requested: bool,
    /// Guards against same-frame backdrop dismissal on the exact frame the modal opens.
    just_opened: bool,
    /// Tracks whether a pointer press originated on the dimmed backdrop outside the modal card.
    backdrop_pressed: bool,
    /// Most recently measured bounding rectangle of the centered modal card.
    card_rect: Rect,
    /// Most recently measured bounding rectangle of the top title `TextInput`.
    title_input_rect: Rect,
    /// Whether the top title `TextInput` held focus on the most recent frame.
    title_was_focused: bool,
    /// Whether the multiline note `Textarea` held focus on the most recent frame.
    note_was_focused: bool,
    /// Whether a sub-picker's text input held focus on the most recent frame.
    picker_input_was_focused: bool,
}

impl Default for QuickEntryModalState {
    fn default() -> Self {
        Self::new()
    }
}

impl QuickEntryModalState {
    /// Creates a closed [`QuickEntryModalState`] with clean Inbox defaults.
    pub fn new() -> Self {
        Self {
            is_open: false,
            title: String::new(),
            project_id: None,
            tag_ids: Vec::new(),
            new_tag_names: Vec::new(),
            due_at: None,
            planned_at: None,
            defer_at: None,
            flagged: false,
            note: String::new(),
            note_expanded: false,
            active_picker: None,
            project_filter: String::new(),
            tag_filter: String::new(),
            schedule_input: String::new(),
            schedule_error: None,
            preserve_project_on_continue: true,
            continued_count: 0,
            focus_title_requested: false,
            focus_note_requested: false,
            focus_picker_input_requested: false,
            just_opened: false,
            backdrop_pressed: false,
            card_rect: Rect::default(),
            title_input_rect: Rect::default(),
            title_was_focused: false,
            note_was_focused: false,
            picker_input_was_focused: false,
        }
    }

    /// Opens the Quick Entry modal with a clean Inbox draft and schedules title auto-focus.
    pub fn open(&mut self) {
        self.open_with_project(None);
    }

    /// Opens the Quick Entry modal pre-targeted to `project_id` (`None` for Inbox) and schedules
    /// automatic focus on the top title input.
    pub fn open_with_project(&mut self, project_id: Option<Uuid>) {
        self.reset_draft();
        self.project_id = project_id;
        self.is_open = true;
        self.continued_count = 0;
        self.focus_title_requested = true;
        self.just_opened = true;
        self.backdrop_pressed = false;
        self.card_rect = Rect::default();
        self.title_input_rect = Rect::default();
    }

    /// Closes the Quick Entry modal and clears all transient draft and overlay state.
    pub fn close(&mut self) {
        self.is_open = false;
        self.reset_draft();
        self.continued_count = 0;
        self.focus_title_requested = false;
        self.focus_note_requested = false;
        self.focus_picker_input_requested = false;
        self.just_opened = false;
        self.backdrop_pressed = false;
        self.card_rect = Rect::default();
        self.title_input_rect = Rect::default();
        self.title_was_focused = false;
        self.note_was_focused = false;
        self.picker_input_was_focused = false;
    }

    /// Toggles the Quick Entry modal open or closed.
    pub fn toggle(&mut self) {
        if self.is_open {
            self.close();
        } else {
            self.open();
        }
    }

    /// Clears all draft fields (including `project_id`), collapses note, and closes any sub-picker.
    pub fn reset_draft(&mut self) {
        self.title.clear();
        self.project_id = None;
        self.tag_ids.clear();
        self.new_tag_names.clear();
        self.due_at = None;
        self.planned_at = None;
        self.defer_at = None;
        self.flagged = false;
        self.note.clear();
        self.note_expanded = false;
        self.close_picker();
    }

    /// Resets transient fields after a [`QuickEntryModalAction::SubmitAndContinue`] submission,
    /// keeping the modal open and scheduling title auto-focus for the very next frame.
    ///
    /// Preserves `project_id` when [`Self::preserve_project_on_continue`] is `true` so rapid
    /// brainstorming inside a chosen project does not force re-selecting the project on every item.
    pub fn prepare_next_capture(&mut self) {
        let kept_project = if self.preserve_project_on_continue {
            self.project_id
        } else {
            None
        };
        self.reset_draft();
        self.project_id = kept_project;
        self.is_open = true;
        self.continued_count = self.continued_count.saturating_add(1);
        self.focus_title_requested = true;
        self.focus_note_requested = false;
        self.focus_picker_input_requested = false;
        self.backdrop_pressed = false;
    }

    /// Returns `true` when the trimmed title is non-empty and ready for submission.
    pub fn can_submit(&self) -> bool {
        !self.title.trim().is_empty()
    }

    /// Builds a [`QuickEntryDraftPayload`] if the trimmed title is non-empty.
    pub fn build_payload(&self) -> Option<QuickEntryDraftPayload> {
        let trimmed_title = self.title.trim();
        if trimmed_title.is_empty() {
            return None;
        }
        Some(QuickEntryDraftPayload {
            title: trimmed_title.to_string(),
            project_id: self.project_id,
            tag_ids: self.tag_ids.clone(),
            new_tag_names: self.new_tag_names.clone(),
            due_at: self.due_at.clone(),
            planned_at: self.planned_at.clone(),
            defer_at: self.defer_at.clone(),
            flagged: self.flagged,
            note: normalize_note_text(&self.note),
        })
    }

    /// Toggles membership of an existing `tag_id` in the draft's selected tag list.
    pub fn toggle_tag(&mut self, tag_id: Uuid) {
        if let Some(pos) = self.tag_ids.iter().position(|&id| id == tag_id) {
            self.tag_ids.remove(pos);
        } else {
            self.tag_ids.push(tag_id);
        }
    }

    /// Adds a typed tag name to the draft:
    /// - If `raw_name` matches an existing tag in `existing_tags` (case-insensitive), selects that
    ///   existing tag ID instead of duplicating it.
    /// - Otherwise appends the trimmed unique name to [`Self::new_tag_names`].
    ///
    /// Returns `true` if the draft state changed.
    pub fn add_or_select_tag_name(&mut self, raw_name: &str, existing_tags: &[TagSummary]) -> bool {
        let trimmed = raw_name.trim();
        if trimmed.is_empty() {
            return false;
        }
        if let Some(existing) = existing_tags
            .iter()
            .find(|s| s.tag.title.trim().eq_ignore_ascii_case(trimmed))
        {
            if !self.tag_ids.contains(&existing.tag.id) {
                self.tag_ids.push(existing.tag.id);
                return true;
            }
            return false;
        }
        if self
            .new_tag_names
            .iter()
            .any(|name| name.trim().eq_ignore_ascii_case(trimmed))
        {
            return false;
        }
        self.new_tag_names.push(trimmed.to_string());
        true
    }

    /// Removes a pending on-the-fly new tag name (case-insensitive).
    pub fn remove_new_tag_name(&mut self, name: &str) -> bool {
        let trimmed = name.trim();
        if let Some(pos) = self
            .new_tag_names
            .iter()
            .position(|existing| existing.trim().eq_ignore_ascii_case(trimmed))
        {
            self.new_tag_names.remove(pos);
            true
        } else {
            false
        }
    }

    /// Total count of selected existing tags plus pending new tag names.
    pub fn total_selected_tag_count(&self) -> usize {
        self.tag_ids.len() + self.new_tag_names.len()
    }

    /// Opens the specified metadata sub-picker and pre-populates its input draft.
    pub fn open_picker(&mut self, kind: QuickEntryPickerKind) {
        self.active_picker = Some(kind);
        self.schedule_error = None;
        self.focus_picker_input_requested = true;
        match kind {
            QuickEntryPickerKind::Project => self.project_filter.clear(),
            QuickEntryPickerKind::Tags => self.tag_filter.clear(),
            QuickEntryPickerKind::DueDate => {
                self.schedule_input = self
                    .due_at
                    .as_ref()
                    .map(format_inspector_schedule)
                    .unwrap_or_default();
            }
            QuickEntryPickerKind::PlannedDate => {
                self.schedule_input = self
                    .planned_at
                    .as_ref()
                    .map(format_inspector_schedule)
                    .unwrap_or_default();
            }
            QuickEntryPickerKind::DeferDate => {
                self.schedule_input = self
                    .defer_at
                    .as_ref()
                    .map(format_inspector_schedule)
                    .unwrap_or_default();
            }
        }
    }

    /// Toggles `kind`: closes it if already open, otherwise opens `kind`.
    pub fn toggle_picker(&mut self, kind: QuickEntryPickerKind) {
        if self.active_picker == Some(kind) {
            self.close_picker();
            self.focus_title_requested = true;
        } else {
            self.open_picker(kind);
        }
    }

    /// Closes any currently open metadata sub-picker and clears its transient search/error fields.
    pub fn close_picker(&mut self) {
        self.active_picker = None;
        self.project_filter.clear();
        self.tag_filter.clear();
        self.schedule_input.clear();
        self.schedule_error = None;
        self.focus_picker_input_requested = false;
        self.picker_input_was_focused = false;
    }

    /// Toggles the expandable multiline note editor below the capsule strip.
    pub fn toggle_note_expanded(&mut self) {
        self.note_expanded = !self.note_expanded;
        if self.note_expanded {
            self.close_picker();
            self.focus_note_requested = true;
        } else {
            self.focus_note_requested = false;
            self.focus_title_requested = true;
        }
    }

    /// Parses [`Self::schedule_input`] relative to `now_local` via
    /// [`crate::inspector::parse_schedule_input_with_defaults`] (date-only input receives the
    /// `default_times` entry for `kind`) and updates `due_at`, `planned_at`, or `defer_at`.
    pub fn apply_schedule_input_at(
        &mut self,
        kind: ScheduleKind,
        now_local: NaiveDateTime,
        default_times: DefaultTimes,
    ) -> Result<Option<FloatingLocalDateTime>, String> {
        let parsed = parse_schedule_input_with_defaults(
            &self.schedule_input,
            kind,
            now_local,
            default_times,
        )?;
        self.set_schedule(kind, parsed.clone());
        self.schedule_input = parsed
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        self.schedule_error = None;
        Ok(parsed)
    }

    /// Parses [`Self::schedule_input`] relative to the system local wall clock (see
    /// [`Self::apply_schedule_input_at`]) and updates `due_at`, `planned_at`, or `defer_at`.
    pub fn apply_schedule_input(
        &mut self,
        kind: ScheduleKind,
        default_times: DefaultTimes,
    ) -> Result<Option<FloatingLocalDateTime>, String> {
        self.apply_schedule_input_at(kind, chrono::Local::now().naive_local(), default_times)
    }

    /// Parses [`Self::schedule_input`] relative to `now_local` via
    /// [`crate::inspector::parse_planned_schedule_input_at`] and updates `planned_at` (`OPT-17`).
    pub fn apply_planned_schedule_input_at(
        &mut self,
        now_local: NaiveDateTime,
        default_times: DefaultTimes,
    ) -> Result<Option<FloatingLocalDateTime>, String> {
        let parsed =
            parse_planned_schedule_input_at(&self.schedule_input, now_local, default_times)?;
        self.planned_at = parsed.clone();
        self.schedule_input = parsed
            .as_ref()
            .map(format_inspector_schedule)
            .unwrap_or_default();
        self.schedule_error = None;
        Ok(parsed)
    }

    /// Parses [`Self::schedule_input`] relative to the system local wall clock and updates
    /// `planned_at` (`OPT-17`).
    pub fn apply_planned_schedule_input(
        &mut self,
        default_times: DefaultTimes,
    ) -> Result<Option<FloatingLocalDateTime>, String> {
        self.apply_planned_schedule_input_at(chrono::Local::now().naive_local(), default_times)
    }

    /// Sets `due_at`, `planned_at`, or `defer_at` directly according to `kind`.
    pub fn set_schedule(&mut self, kind: ScheduleKind, value: Option<FloatingLocalDateTime>) {
        match kind {
            ScheduleKind::Due => self.due_at = value,
            ScheduleKind::Planned => self.planned_at = value,
            ScheduleKind::Defer => self.defer_at = value,
        }
    }

    /// Reads `due_at`, `planned_at`, or `defer_at` according to `kind`.
    pub fn schedule(&self, kind: ScheduleKind) -> Option<&FloatingLocalDateTime> {
        match kind {
            ScheduleKind::Due => self.due_at.as_ref(),
            ScheduleKind::Planned => self.planned_at.as_ref(),
            ScheduleKind::Defer => self.defer_at.as_ref(),
        }
    }

    /// Returns `true` when any text input inside the Quick Entry modal holds or awaits focus.
    pub const fn has_focused_text_input(&self) -> bool {
        self.is_open
            && (self.title_was_focused
                || self.note_was_focused
                || self.picker_input_was_focused
                || self.focus_title_requested
                || self.focus_note_requested
                || self.focus_picker_input_requested)
    }

    /// Returns `true` if the top title input held keyboard focus on the most recent rendered frame.
    pub const fn is_title_focused(&self) -> bool {
        self.title_was_focused
    }

    /// Returns the most recently measured logical bounding rectangle of the centered modal card.
    pub const fn card_rect(&self) -> Rect {
        self.card_rect
    }

    /// Returns the most recently measured logical bounding rectangle of the top title `TextInput`.
    pub const fn title_input_rect(&self) -> Rect {
        self.title_input_rect
    }
}

// ---------------------------------------------------------------------------
// 4. Centered Modal Renderer (`render_quick_entry_modal_v2`)
// ---------------------------------------------------------------------------

/// Layout metrics resolved deterministically for the centered Quick Entry card inside `(win_w, win_h)`.
#[derive(Debug, Clone, Copy, PartialEq)]
struct QuickEntryCardGeometry {
    x: f32,
    y: f32,
    width: f32,
    max_card_height: f32,
    max_body_height: f32,
}

fn compute_modal_geometry(
    win_w: f32,
    win_h: f32,
    picker_open: bool,
    note_expanded: bool,
) -> QuickEntryCardGeometry {
    let margin = QUICK_ENTRY_VIEWPORT_MARGIN;
    let safe_w = win_w.max(300.0);
    let safe_h = win_h.max(240.0);

    let max_card_w = (safe_w - margin * 2.0).max(260.0);
    let width = (safe_w - 48.0)
        .clamp(340.0, QUICK_ENTRY_MAX_CARD_WIDTH)
        .min(max_card_w);
    let x = ((safe_w - width) * 0.5).round().max(margin);

    let max_card_height = (safe_h - margin * 2.0).max(200.0);
    // Accurate budget for outer padding, header, title input, 1–2 capsule rows, divider, and footer.
    const CHROME_H: f32 = 224.0;
    let max_body_height = (max_card_height - CHROME_H).max(96.0);

    // Deterministically anchor upper-center when compact, shifting cleanly near top margin when a
    // calendar/picker is expanded so the card never oscillates or clips past the viewport edge.
    let estimated_card_h = if picker_open {
        max_card_height.min(CHROME_H + 340.0)
    } else if note_expanded {
        max_card_height.min(CHROME_H + 112.0)
    } else {
        max_card_height.min(CHROME_H)
    };

    let preferred_y = if picker_open {
        ((safe_h - estimated_card_h) * 0.5).clamp(margin, 44.0)
    } else {
        ((safe_h - estimated_card_h) * 0.34).clamp(margin, 148.0)
    };
    let max_y = (safe_h - margin - estimated_card_h).max(margin);
    let y = preferred_y.min(max_y).round();

    QuickEntryCardGeometry {
        x,
        y,
        width,
        max_card_height,
        max_body_height,
    }
}

/// Renders the enhanced Quick Entry modal (`OPT-07`), deriving Fovea's [`Palette`] from the
/// active CPUI [`cpui::Theme`].
///
/// Returns `None` immediately without declaring any nodes when `!state.is_open`.
pub fn render_quick_entry_modal_v2(
    ui: &mut Ui<'_>,
    state: &mut QuickEntryModalState,
    ctx: &QuickEntryRenderContext<'_>,
) -> Option<QuickEntryModalAction> {
    if !state.is_open {
        return None;
    }
    let palette = Palette::from_theme(&ui.theme());
    render_quick_entry_modal_v2_with_palette(ui, &palette, state, ctx)
}

/// Renders the enhanced Quick Entry modal (`OPT-07`) reusing an already-resolved [`Palette`].
pub fn render_quick_entry_modal_v2_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut QuickEntryModalState,
    ctx: &QuickEntryRenderContext<'_>,
) -> Option<QuickEntryModalAction> {
    if !state.is_open {
        return None;
    }

    let (win_w, win_h) = ui.window_size();
    let geom = compute_modal_geometry(
        win_w,
        win_h,
        state.active_picker.is_some(),
        state.note_expanded,
    );

    let scrim = if palette.is_dark {
        Color::hex(0x000000).alpha(0.54)
    } else {
        Color::hex(0x0F172A).alpha(0.26)
    };
    let shadow_color = Color::hex(0x000000).alpha(if palette.is_dark { 0.58 } else { 0.22 });
    let header_accent = if state.project_id.is_some() {
        COLOR_PROJECTS
    } else {
        COLOR_INBOX
    };

    // Snapshot per-frame input before rendering inner widgets.
    let input_pointer = ui.input().pointer;
    let input_pressed = ui.input().pressed;
    let input_released = ui.input().released;
    let input_down = ui.input().down;
    let escape_pressed_globally = is_escape_pressed(ui.input());
    let ctrl_or_cmd_enter = is_ctrl_or_cmd_enter(ui.input());
    let shift_enter = is_shift_enter(ui.input());
    let just_opened = state.just_opened;

    let mut submit_close_clicked = false;
    let mut submit_continue_clicked = false;
    let mut cancel_clicked = false;
    let mut title_submitted = false;
    let mut title_focused_now = false;
    let mut note_focused_now = false;
    let mut picker_input_focused_now = false;
    let mut measured_title_rect = Rect::default();

    // Layer 1: Full-window dimmed backdrop beneath the centered card.
    ui.key("fovea-quick-entry-v2-scrim", |ui| {
        let _ = ui
            .overlay(Place::Fill)
            .bg(scrim)
            .children_with_response(|_| {});
    });

    // Layer 2: Centered floating Quick Entry card.
    let card_resp = ui.key("fovea-quick-entry-v2-card", |ui| {
        let (_, resp) = ui
            .overlay(Place::At(geom.x, geom.y))
            .w(geom.width)
            .max_h(geom.max_card_height)
            .bg(palette.inspector_card_bg)
            .border(1, palette.inspector_border)
            .rounded(12)
            .shadow(28, 10, shadow_color)
            .p(16)
            .gap(10)
            .children_with_response(|ui| {
                // --- 1. Header Bar ---
                let header_badge_label = selected_project_title(ctx.projects, state.project_id)
                    .map(|name| format!("收集到「{name}」"))
                    .unwrap_or_else(|| "快速收集到收件箱".to_string());
                let header_icon = if state.project_id.is_some() {
                    IconName::Folders
                } else {
                    IconName::Inbox
                };

                ui.row().w_fill().items_center().gap(8).children(|ui| {
                    ui.row()
                        .px(8)
                        .py(4)
                        .gap(5)
                        .items_center()
                        .bg(header_accent.alpha(if palette.is_dark { 0.20 } else { 0.13 }))
                        .rounded(7)
                        .children(|ui| {
                            ui.icon(header_icon).size(14).text_color(header_accent);
                            ui.text(&header_badge_label)
                                .text_size(12)
                                .font_semibold()
                                .text_color(header_accent)
                                .truncate();
                        });

                    if state.continued_count > 0 {
                        let count_label = format!("已连续添加 {} 条", state.continued_count);
                        ui.row()
                            .px(7)
                            .py(3)
                            .bg(palette.status_completed.alpha(if palette.is_dark {
                                0.18
                            } else {
                                0.12
                            }))
                            .rounded(999)
                            .children(|ui| {
                                ui.text(&count_label)
                                    .text_size(11)
                                    .font_medium()
                                    .text_color(palette.status_completed);
                            });
                    }

                    ui.spacer();

                    if outline_icon_button(
                        ui,
                        palette,
                        IconName::Close,
                        "关闭快速入口",
                        "关闭快速入口 (Esc)",
                        false,
                        false,
                        false,
                    ) {
                        cancel_clicked = true;
                    }
                });

                // --- 2. Primary Title Input (1-second blind-type path) ---
                let title_resp = ui
                    .text_input(&mut state.title)
                    .icon(header_icon)
                    .placeholder(QUICK_ENTRY_TITLE_PLACEHOLDER)
                    .clearable()
                    .aria_label("快速收集任务标题")
                    .w_fill()
                    .response();
                measured_title_rect = title_resp.rect();

                let just_focused_title = std::mem::take(&mut state.focus_title_requested);
                if just_focused_title {
                    ui.focus(&title_resp);
                }
                title_focused_now = title_resp.focused() || just_focused_title;
                if title_resp.submitted() {
                    title_submitted = true;
                }

                // --- 3. Compact Optional Metadata Capsule Strip ---
                render_metadata_capsule_bar(ui, palette, state, ctx);

                // --- 4. Optional Expanded Sub-Picker Panel (Project / Tags / Due / Defer) ---
                if let Some(picker_kind) = state.active_picker {
                    let close_picker_now = render_active_picker_panel(
                        ui,
                        palette,
                        state,
                        ctx,
                        picker_kind,
                        geom.max_body_height,
                        &mut picker_input_focused_now,
                    );
                    if close_picker_now {
                        state.close_picker();
                        state.focus_title_requested = true;
                    }
                }

                // --- 5. Optional Collapsible Multiline Note Area ---
                if state.note_expanded {
                    ui.column()
                        .w_fill()
                        .p(8)
                        .gap(4)
                        .bg(palette.outline_header_bg)
                        .border(1, palette.inspector_border)
                        .rounded(8)
                        .children(|ui| {
                            ui.row()
                                .w_fill()
                                .justify_between()
                                .items_center()
                                .children(|ui| {
                                    ui.text("备注")
                                        .text_size(11)
                                        .font_semibold()
                                        .text_color(palette.text_secondary);
                                    if !state.note.trim().is_empty()
                                        && ui
                                            .button("清空")
                                            .ghost()
                                            .small()
                                            .aria_label("清空快速入口备注")
                                            .clicked()
                                    {
                                        state.note.clear();
                                    }
                                });

                            let note_resp = ui
                                .textarea(&mut state.note)
                                .multiline(3)
                                .placeholder(QUICK_ENTRY_NOTE_PLACEHOLDER)
                                .aria_label("快速入口备注内容")
                                .w_fill()
                                .response();
                            let just_focused_note = std::mem::take(&mut state.focus_note_requested);
                            if just_focused_note {
                                ui.focus(&note_resp);
                            }
                            note_focused_now = note_resp.focused() || just_focused_note;
                        });
                }

                // Hairline divider before footer.
                ui.row()
                    .w_fill()
                    .h(1)
                    .bg(palette.inspector_divider)
                    .children(|_| {});

                // --- 6. Footer Hints & Action Buttons ---
                let can_submit = state.can_submit();
                let primary_label = if state.project_id.is_some() {
                    "添加任务"
                } else {
                    "添加到收件箱"
                };

                ui.row().w_fill().items_center().gap(6).children(|ui| {
                    ui.text("Enter 保存 · Ctrl/Shift+Enter 保存并继续 · Esc 关闭")
                        .text_size(11)
                        .text_color(palette.text_muted)
                        .truncate();
                    ui.spacer();
                    if ui
                        .button("取消")
                        .ghost()
                        .small()
                        .aria_label("取消快速收集")
                        .clicked()
                    {
                        cancel_clicked = true;
                    }
                    if ui
                        .button("保存并继续")
                        .outline()
                        .small()
                        .disabled(!can_submit)
                        .aria_label("保存并继续")
                        .tooltip("保存当前任务并保留弹窗继续录入 (Ctrl+Enter / Shift+Enter)")
                        .clicked()
                    {
                        submit_continue_clicked = true;
                    }
                    if ui
                        .button(primary_label)
                        .primary()
                        .small()
                        .disabled(!can_submit)
                        .aria_label(primary_label)
                        .tooltip("保存当前任务并关闭快速入口 (Enter)")
                        .clicked()
                    {
                        submit_close_clicked = true;
                    }
                });
            });
        resp
    });

    // Record measured layout and focus state.
    if card_resp.rect().w > 0.0 && card_resp.rect().h > 0.0 {
        state.card_rect = card_resp.rect();
    } else {
        state.card_rect = Rect::new(geom.x, geom.y, geom.width, 180.0);
    }
    state.title_input_rect = measured_title_rect;
    state.title_was_focused = title_focused_now;
    state.note_was_focused = note_focused_now;
    state.picker_input_was_focused = picker_input_focused_now;
    state.just_opened = false;

    // --- Event Resolution Priority ---

    // 1. Escape closes an open sub-picker first; if no sub-picker is open, closes the modal.
    if !just_opened && escape_pressed_globally {
        if state.active_picker.is_some() {
            state.close_picker();
            state.focus_title_requested = true;
            return None;
        }
        state.close();
        return Some(QuickEntryModalAction::Close);
    }

    // 2. Explicit Cancel / Close button.
    if cancel_clicked {
        state.close();
        return Some(QuickEntryModalAction::Close);
    }

    // 3. Continuous-capture submit (`[保存并继续]` button, `Ctrl+Enter`, or `Shift+Enter` outside note/picker).
    let shortcut_continue =
        state.active_picker.is_none() && (ctrl_or_cmd_enter || (shift_enter && !note_focused_now));
    if (submit_continue_clicked || shortcut_continue)
        && let Some(payload) = state.build_payload()
    {
        state.prepare_next_capture();
        return Some(QuickEntryModalAction::SubmitAndContinue(payload));
    }

    // 4. Primary submit (`Enter` in title input without Ctrl/Shift, or primary button).
    let plain_title_submit =
        title_submitted && !ctrl_or_cmd_enter && !shift_enter && state.active_picker.is_none();
    if (submit_close_clicked || plain_title_submit)
        && let Some(payload) = state.build_payload()
    {
        state.close();
        return Some(QuickEntryModalAction::SubmitAndClose(payload));
    }

    // 5. Clicking on the dimmed backdrop outside the centered card dismisses cleanly.
    if !just_opened && state.card_rect.w > 0.0 {
        let outside_card = input_pointer.is_some_and(|(px, py)| !state.card_rect.contains(px, py));
        if input_pressed && outside_card {
            state.backdrop_pressed = !input_released;
            state.close();
            return Some(QuickEntryModalAction::Close);
        } else if input_released && state.backdrop_pressed {
            state.backdrop_pressed = false;
            if outside_card {
                state.close();
                return Some(QuickEntryModalAction::Close);
            }
        } else if !input_down {
            state.backdrop_pressed = false;
        }
    }

    None
}

// ---------------------------------------------------------------------------
// 5. Compact Metadata Capsule Strip
// ---------------------------------------------------------------------------

fn render_metadata_capsule_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut QuickEntryModalState,
    ctx: &QuickEntryRenderContext<'_>,
) {
    let ref_year = ctx.now_local.year();
    let project_label = selected_project_title(ctx.projects, state.project_id)
        .map(str::to_string)
        .unwrap_or_else(|| "收件箱".to_string());
    let project_set = state.project_id.is_some();

    let tag_count = state.total_selected_tag_count();
    let tag_label = format_selected_tags_label(ctx.tags, &state.tag_ids, &state.new_tag_names);

    let due_label = state
        .due_at
        .as_ref()
        .map(|dt| {
            format!(
                "截止 {}",
                format_compact_schedule_for_kind(
                    dt,
                    ScheduleKind::Due,
                    ctx.default_times,
                    ref_year
                )
            )
        })
        .unwrap_or_else(|| "+ 截止".to_string());

    let planned_label = state
        .planned_at
        .as_ref()
        .map(|dt| {
            format!(
                "计划 {}",
                format_compact_schedule_for_kind(
                    dt,
                    ScheduleKind::Planned,
                    ctx.default_times,
                    ref_year
                )
            )
        })
        .unwrap_or_else(|| "+ 计划".to_string());

    let defer_label = state
        .defer_at
        .as_ref()
        .map(|dt| {
            format!(
                "推迟 {}",
                format_compact_schedule_for_kind(
                    dt,
                    ScheduleKind::Defer,
                    ctx.default_times,
                    ref_year
                )
            )
        })
        .unwrap_or_else(|| "+ 推迟".to_string());

    let note_has_content = !state.note.trim().is_empty();
    let note_label = if state.note_expanded {
        "收起备注"
    } else if note_has_content {
        "备注 ●"
    } else {
        "+ 备注"
    };

    ui.flow()
        .w_fill()
        .gap_x(6)
        .gap_y(6)
        .items_center()
        .children(|ui| {
            // 1. Project capsule
            if metadata_capsule_button(
                ui,
                palette,
                CapsuleSpec {
                    icon: if project_set {
                        IconName::Folders
                    } else {
                        IconName::Inbox
                    },
                    use_solid_flag: false,
                    label: &project_label,
                    accent: if project_set {
                        COLOR_PROJECTS
                    } else {
                        COLOR_INBOX
                    },
                    filled: project_set,
                    open: state.active_picker == Some(QuickEntryPickerKind::Project),
                    aria_label: "快速入口选择项目",
                    aria_value: &project_label,
                    tooltip: "选择任务所属项目（默认入收件箱）",
                },
            ) {
                state.toggle_picker(QuickEntryPickerKind::Project);
            }

            // 2. Tags capsule
            if metadata_capsule_button(
                ui,
                palette,
                CapsuleSpec {
                    icon: IconName::Tag,
                    use_solid_flag: false,
                    label: &tag_label,
                    accent: COLOR_TAGS,
                    filled: tag_count > 0,
                    open: state.active_picker == Some(QuickEntryPickerKind::Tags),
                    aria_label: "快速入口选择标签",
                    aria_value: &tag_label,
                    tooltip: "多选已有标签或即时输入新建标签",
                },
            ) {
                state.toggle_picker(QuickEntryPickerKind::Tags);
            }

            // 3. Due date capsule
            if metadata_capsule_button(
                ui,
                palette,
                CapsuleSpec {
                    icon: IconName::Calendar,
                    use_solid_flag: false,
                    label: &due_label,
                    accent: if state.due_at.is_some() {
                        palette.due_soon
                    } else {
                        palette.toolbar_active_fg
                    },
                    filled: state.due_at.is_some(),
                    open: state.active_picker == Some(QuickEntryPickerKind::DueDate),
                    aria_label: "快速入口设置截止日期",
                    aria_value: &due_label,
                    tooltip: "设置截止日期（支持「明天 18:00」「+3d」与日历选择）",
                },
            ) {
                state.toggle_picker(QuickEntryPickerKind::DueDate);
            }

            // 3B. Planned date capsule (`OPT-17`)
            if metadata_capsule_button(
                ui,
                palette,
                CapsuleSpec {
                    icon: IconName::Calendar,
                    use_solid_flag: false,
                    label: &planned_label,
                    accent: palette.toolbar_active_fg,
                    filled: state.planned_at.is_some(),
                    open: state.active_picker == Some(QuickEntryPickerKind::PlannedDate),
                    aria_label: "快速入口设置计划日期",
                    aria_value: &planned_label,
                    tooltip: "设置计划日期（温和安排推进日，不会触发红色逾期）",
                },
            ) {
                state.toggle_picker(QuickEntryPickerKind::PlannedDate);
            }

            // 4. Defer date capsule
            if metadata_capsule_button(
                ui,
                palette,
                CapsuleSpec {
                    icon: IconName::Clock,
                    use_solid_flag: false,
                    label: &defer_label,
                    accent: COLOR_PROJECTS,
                    filled: state.defer_at.is_some(),
                    open: state.active_picker == Some(QuickEntryPickerKind::DeferDate),
                    aria_label: "快速入口设置推迟日期",
                    aria_value: &defer_label,
                    tooltip: "设置推迟日期（支持自然语言简写与日历选择）",
                },
            ) {
                state.toggle_picker(QuickEntryPickerKind::DeferDate);
            }

            // 5. Flag toggle capsule
            let flag_label = if state.flagged { "已标旗" } else { "旗标" };
            if metadata_capsule_button(
                ui,
                palette,
                CapsuleSpec {
                    icon: IconName::Flag,
                    use_solid_flag: state.flagged,
                    label: flag_label,
                    accent: palette.flag_active,
                    filled: state.flagged,
                    open: false,
                    aria_label: "快速入口切换旗标",
                    aria_value: if state.flagged {
                        "已开启"
                    } else {
                        "未开启"
                    },
                    tooltip: "一键切换任务旗标状态",
                },
            ) {
                state.flagged = !state.flagged;
            }

            // 6. Note fold toggle capsule
            if metadata_capsule_button(
                ui,
                palette,
                CapsuleSpec {
                    icon: IconName::FileText,
                    use_solid_flag: false,
                    label: note_label,
                    accent: palette.toolbar_active_fg,
                    filled: note_has_content,
                    open: state.note_expanded,
                    aria_label: "快速入口展开备注",
                    aria_value: if state.note_expanded {
                        "已展开"
                    } else {
                        "已折叠"
                    },
                    tooltip: "展开或收起多行备注输入框",
                },
            ) {
                state.toggle_note_expanded();
            }
        });
}

struct CapsuleSpec<'a> {
    icon: IconName,
    use_solid_flag: bool,
    label: &'a str,
    accent: Color,
    filled: bool,
    open: bool,
    aria_label: &'a str,
    aria_value: &'a str,
    tooltip: &'a str,
}

fn metadata_capsule_button(ui: &mut Ui<'_>, palette: &Palette, spec: CapsuleSpec<'_>) -> bool {
    const ICON_SIZE: f32 = 12.0;
    const ICON_GAP: f32 = 5.0;
    const PAD_X: f32 = 8.0;

    let width = estimate_text_width(spec.label, 11.5).max(24.0).add_clamped(
        ICON_SIZE + ICON_GAP + PAD_X * 2.0,
        56.0,
        CAPSULE_MAX_WIDTH,
    );
    let label_owned = spec.label.to_string();
    let accent = spec.accent;
    let filled = spec.filled;
    let open = spec.open;
    let icon = spec.icon;
    let use_solid_flag = spec.use_solid_flag;
    let palette = *palette;

    let resp = focusable_button_canvas(ui, width, CAPSULE_HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(spec.aria_label)
        .aria_value(spec.aria_value)
        .rounded(999)
        .paint(move |p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { width };
            let h = if raw_h > 1.0 { raw_h } else { CAPSULE_HEIGHT };
            let radius = h * 0.5;
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            let (border, bg, fg) = if open {
                let border_c = accent.alpha(0.75);
                let fill_c = accent.alpha(if palette.is_dark { 0.24 } else { 0.16 });
                (border_c, fill_c, accent)
            } else if filled {
                let border_c = accent.alpha(if palette.is_dark { 0.52 } else { 0.42 });
                let base_bg = accent.alpha(if palette.is_dark { 0.20 } else { 0.12 });
                let fill_c = if pressed {
                    base_bg.mix(accent, 0.18)
                } else if hovered {
                    base_bg.mix(accent, 0.10)
                } else {
                    base_bg
                };
                (border_c, fill_c, accent)
            } else {
                let border_c = if hovered || pressed {
                    palette.inspector_border.mix(palette.text_secondary, 0.28)
                } else {
                    palette.inspector_border
                };
                let fill_c = if pressed {
                    palette.toolbar_pressed
                } else if hovered {
                    palette.toolbar_hover
                } else {
                    palette.inspector_pill_bg
                };
                (border_c, fill_c, palette.text_secondary)
            };

            p.rounded(Rect::new(0.0, 0.0, w, h), radius, border);
            p.rounded(
                Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                (radius - 1.0).max(0.0),
                bg,
            );

            let icon_y = ((h - ICON_SIZE) * 0.5).round();
            if use_solid_flag {
                paint_solid_flag(p, Rect::new(PAD_X, icon_y, ICON_SIZE, ICON_SIZE), fg);
            } else {
                p.icon(icon, Rect::new(PAD_X, icon_y, ICON_SIZE, ICON_SIZE), fg);
            }

            let font = if filled || open {
                Font::ui(11.5).weight(FontWeight::MEDIUM)
            } else {
                Font::ui(11.5)
            };
            let text_x = PAD_X + ICON_SIZE + ICON_GAP;
            let text_budget = (w - text_x - PAD_X).max(10.0);
            let shown = fit_text_with_ellipsis(p, font, &label_owned, text_budget);
            p.text(font, (text_x, ((h - 13.5) * 0.5).max(1.0)), &shown, fg);
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, spec.tooltip);
    canvas_activated(ui, &resp, false)
}

// ---------------------------------------------------------------------------
// 6. Embedded Metadata Sub-Pickers (Project / Tags / Due / Defer)
// ---------------------------------------------------------------------------

/// Renders the currently active metadata sub-picker panel directly beneath the capsule bar.
/// Returns `true` when the sub-picker should collapse immediately.
fn render_active_picker_panel(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut QuickEntryModalState,
    ctx: &QuickEntryRenderContext<'_>,
    kind: QuickEntryPickerKind,
    max_height: f32,
    picker_input_focused_now: &mut bool,
) -> bool {
    let mut should_close = false;

    ui.key(("quick-entry-picker", kind), |ui| {
        ui.column()
            .w_fill()
            .max_h(max_height)
            .p(10)
            .gap(7)
            .bg(palette.outline_header_bg)
            .border(1, palette.inspector_border)
            .rounded(9)
            .children(|ui| {
                // Sub-picker header + Done/Close button
                ui.row()
                    .w_fill()
                    .justify_between()
                    .items_center()
                    .gap(6)
                    .children(|ui| {
                        ui.text(kind.title())
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_primary);
                        if ui
                            .button("完成")
                            .ghost()
                            .small()
                            .aria_label("收起元数据选择面板")
                            .clicked()
                        {
                            should_close = true;
                        }
                    });

                if should_close {
                    return;
                }

                let inner_max_h = (max_height - 54.0).max(80.0);
                ui.scroll().w_fill().max_h(inner_max_h).children(|ui| {
                    let closed = match kind {
                        QuickEntryPickerKind::Project => render_project_picker_body(
                            ui,
                            palette,
                            state,
                            ctx,
                            picker_input_focused_now,
                        ),
                        QuickEntryPickerKind::Tags => render_tags_picker_body(
                            ui,
                            palette,
                            state,
                            ctx,
                            picker_input_focused_now,
                        ),
                        QuickEntryPickerKind::DueDate => render_schedule_picker_body(
                            ui,
                            palette,
                            state,
                            ctx,
                            ScheduleKind::Due,
                            picker_input_focused_now,
                        ),
                        QuickEntryPickerKind::PlannedDate => render_planned_picker_body(
                            ui,
                            palette,
                            state,
                            ctx,
                            picker_input_focused_now,
                        ),
                        QuickEntryPickerKind::DeferDate => render_schedule_picker_body(
                            ui,
                            palette,
                            state,
                            ctx,
                            ScheduleKind::Defer,
                            picker_input_focused_now,
                        ),
                    };
                    if closed {
                        should_close = true;
                    }
                });
            });
    });

    should_close
}

fn render_project_picker_body(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut QuickEntryModalState,
    ctx: &QuickEntryRenderContext<'_>,
    picker_input_focused_now: &mut bool,
) -> bool {
    let mut should_close = false;

    ui.column().w_fill().gap(6).children(|ui| {
        let filter_resp = ui
            .text_input(&mut state.project_filter)
            .small()
            .icon(IconName::Search)
            .placeholder("过滤活跃项目…")
            .aria_label("快速入口项目筛选")
            .w_fill()
            .response();
        let just_focused = std::mem::take(&mut state.focus_picker_input_requested);
        if just_focused {
            ui.focus(&filter_resp);
        }
        *picker_input_focused_now = filter_resp.focused() || just_focused;

        let show_inbox = inbox_project_option_matches(&state.project_filter);
        let filtered =
            filter_active_projects(ctx.projects, state.project_id, &state.project_filter);

        if filter_resp.submitted() {
            if let Some(first) = filtered.first() {
                state.project_id = Some(first.project.id);
                should_close = true;
                return;
            } else if show_inbox {
                state.project_id = None;
                should_close = true;
                return;
            }
        }

        if !show_inbox && filtered.is_empty() {
            ui.text("没有匹配的活跃项目")
                .text_size(11)
                .text_color(palette.text_muted);
            return;
        }

        ui.scroll()
            .w_fill()
            .max_h(PICKER_LIST_MAX_HEIGHT)
            .children(|ui| {
                ui.column().w_fill().gap(2).children(|ui| {
                    if show_inbox
                        && picker_option_row(
                            ui,
                            palette,
                            "收件箱（默认）",
                            "快速入口项目：收件箱",
                            None,
                            IconName::Inbox,
                            COLOR_INBOX,
                            state.project_id.is_none(),
                            palette.outline_selected_bg,
                        )
                    {
                        state.project_id = None;
                        should_close = true;
                    }

                    for summary in filtered {
                        let proj = &summary.project;
                        let selected = state.project_id == Some(proj.id);
                        let aria = format!("快速入口项目：{}", proj.title);
                        let badge = (proj.status != ProjectStatus::Active)
                            .then(|| project_status_label(proj.status));
                        let clicked = ui.key(("qe_proj_opt", proj.id), |ui| {
                            picker_option_row(
                                ui,
                                palette,
                                &proj.title,
                                &aria,
                                badge,
                                IconName::Folders,
                                COLOR_PROJECTS,
                                selected,
                                palette.outline_selected_bg,
                            )
                        });
                        if clicked {
                            state.project_id = Some(proj.id);
                            should_close = true;
                        }
                    }
                });
            });
    });

    should_close
}

fn render_tags_picker_body(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut QuickEntryModalState,
    ctx: &QuickEntryRenderContext<'_>,
    picker_input_focused_now: &mut bool,
) -> bool {
    ui.column().w_fill().gap(6).children(|ui| {
        let filter_resp = ui
            .text_input(&mut state.tag_filter)
            .small()
            .icon(IconName::Search)
            .placeholder("搜索已有标签，或输入新标签名回车添加…")
            .aria_label("快速入口标签筛选或新建")
            .w_fill()
            .response();
        let just_focused = std::mem::take(&mut state.focus_picker_input_requested);
        if just_focused {
            ui.focus(&filter_resp);
        }
        *picker_input_focused_now = filter_resp.focused() || just_focused;

        if filter_resp.submitted() {
            let candidate = state.tag_filter.trim().to_string();
            if !candidate.is_empty() {
                state.add_or_select_tag_name(&candidate, ctx.tags);
                state.tag_filter.clear();
            }
        }

        let create_candidate =
            should_offer_quick_entry_new_tag(ctx.tags, &state.new_tag_names, &state.tag_filter);
        let filtered_tags = filter_tags(ctx.tags, &state.tag_filter);

        // Pending on-the-fly newly created tags shown cleanly at top for easy removal.
        if !state.new_tag_names.is_empty() {
            let mut to_remove: Option<String> = None;
            ui.flow().w_fill().gap_x(5).gap_y(4).children(|ui| {
                for name in &state.new_tag_names {
                    let chip_label = format!("+ {name} ×");
                    let aria = format!("移除待新建标签：{name}");
                    if ui
                        .button(&chip_label)
                        .outline()
                        .small()
                        .aria_label(&aria)
                        .clicked()
                    {
                        to_remove = Some(name.clone());
                    }
                }
            });
            if let Some(name) = to_remove {
                state.remove_new_tag_name(&name);
            }
        }

        if filtered_tags.is_empty() && state.new_tag_names.is_empty() {
            ui.text(if ctx.tags.is_empty() {
                "暂无已有标签，输入名称即可新建并一并提交。"
            } else {
                "无匹配标签，点击下方按钮新建并一并提交。"
            })
            .text_size(11)
            .text_color(palette.text_muted);
        } else if !filtered_tags.is_empty() {
            ui.scroll()
                .w_fill()
                .max_h(PICKER_LIST_MAX_HEIGHT)
                .children(|ui| {
                    ui.column().w_fill().gap(2).children(|ui| {
                        for summary in filtered_tags {
                            let tag = &summary.tag;
                            let attached = state.tag_ids.contains(&tag.id);
                            let aria = format!("快速入口切换标签：{}", tag.title);
                            let badge = (tag.status == TagStatus::OnHold)
                                .then(|| tag_status_label(tag.status));
                            let clicked = ui.key(("qe_tag_opt", tag.id), |ui| {
                                picker_option_row(
                                    ui,
                                    palette,
                                    &tag.title,
                                    &aria,
                                    badge,
                                    IconName::Tag,
                                    COLOR_TAGS,
                                    attached,
                                    palette.outline_selected_tags_bg,
                                )
                            });
                            if clicked {
                                state.toggle_tag(tag.id);
                            }
                        }
                    });
                });
        }

        if let Some(new_name) = create_candidate {
            let label = format!("+ 新建并添加标签「{new_name}」");
            if ui
                .button(&label)
                .primary()
                .small()
                .w_fill()
                .aria_label("快速入口新建标签")
                .clicked()
            {
                state.add_or_select_tag_name(&new_name, ctx.tags);
                state.tag_filter.clear();
            }
        }
    });

    // Keep multi-select tags picker open until the user clicks「完成」or presses Esc.
    false
}

fn render_schedule_picker_body(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut QuickEntryModalState,
    ctx: &QuickEntryRenderContext<'_>,
    kind: ScheduleKind,
    picker_input_focused_now: &mut bool,
) -> bool {
    let today = ctx.now_local.date();
    let current = state.schedule(kind).cloned();
    let (input_aria, prefix) = match kind {
        ScheduleKind::Due => ("快速入口截止日期输入", "截止"),
        ScheduleKind::Planned => ("快速入口计划日期输入", "计划"),
        ScheduleKind::Defer => ("快速入口推迟日期输入", "推迟"),
    };
    let mut should_close = false;

    ui.column().w_fill().gap(7).children(|ui| {
        // Natural-language / shorthand date text input
        let date_resp = ui
            .text_input(&mut state.schedule_input)
            .small()
            .placeholder("支持 明天 18:00、+3d、下周一、12/20，回车确认…")
            .aria_label(input_aria)
            .w_fill()
            .response();
        let just_focused = std::mem::take(&mut state.focus_picker_input_requested);
        if just_focused {
            ui.focus(&date_resp);
        }
        *picker_input_focused_now = date_resp.focused() || just_focused;
        if date_resp.changed() {
            state.schedule_error = None;
        }

        if date_resp.submitted() {
            match state.apply_schedule_input_at(kind, ctx.now_local, ctx.default_times) {
                Ok(_) => {
                    should_close = true;
                    return;
                }
                Err(msg) => {
                    state.schedule_error = Some(msg);
                }
            }
        }

        // Live natural-language parsing preview or validation hint
        if let Some(err) = &state.schedule_error {
            ui.text(err)
                .text_size(11)
                .text_color(palette.overdue)
                .truncate();
        } else {
            match preview_schedule_input(
                &state.schedule_input,
                kind,
                ctx.now_local,
                ctx.default_times,
            ) {
                ScheduleInputPreview::Hidden => {}
                ScheduleInputPreview::Resolved { preview, .. } => {
                    ui.text(&preview)
                        .text_size(11)
                        .text_color(palette.toolbar_active_fg)
                        .truncate();
                }
                ScheduleInputPreview::Invalid(hint) => {
                    ui.text(&hint)
                        .text_size(11)
                        .text_color(palette.overdue)
                        .truncate();
                }
            }
        }

        // 5-segment quick offset bar: `今天 | +1 天 | +1 周 | +1 个月 | 清除`
        if let Some(next_val) = quick_offset_bar(
            ui,
            palette,
            current.as_ref(),
            today,
            ctx.default_times.for_kind(kind),
            prefix,
        ) {
            state.set_schedule(kind, next_val.clone());
            state.schedule_input = next_val
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            state.schedule_error = None;
            should_close = true;
            return;
        }

        // Embedded CPUI Calendar
        let mut picked = current.as_ref().and_then(to_cpui_date);
        ui.row().w_fill().justify_center().children(|ui| {
            if ui.calendar(&mut picked).changed()
                && let Some(date) = picked
            {
                match date_from_calendar(date, current.as_ref(), kind, ctx.default_times) {
                    Ok(dt) => {
                        state.set_schedule(kind, Some(dt.clone()));
                        state.schedule_input = format_inspector_schedule(&dt);
                        state.schedule_error = None;
                        should_close = true;
                    }
                    Err(err) => {
                        state.schedule_error = Some(err.to_string());
                    }
                }
            }
        });
        if should_close {
            return;
        }

        // Wall-clock time-of-day preset strip
        if let Some(dt) = quick_time_preset_bar(
            ui,
            palette,
            current.as_ref(),
            today,
            kind,
            prefix,
            ctx.default_times,
        ) {
            state.set_schedule(kind, Some(dt.clone()));
            state.schedule_input = format_inspector_schedule(&dt);
            state.schedule_error = None;
            should_close = true;
        }
    });

    should_close
}

fn render_planned_picker_body(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut QuickEntryModalState,
    ctx: &QuickEntryRenderContext<'_>,
    picker_input_focused_now: &mut bool,
) -> bool {
    let today = ctx.now_local.date();
    let current = state.planned_at.clone();
    let mut should_close = false;

    ui.column().w_fill().gap(7).children(|ui| {
        // Natural-language / shorthand date text input
        let date_resp = ui
            .text_input(&mut state.schedule_input)
            .small()
            .placeholder("支持 明天、周五、+2d、12/20，回车确认…")
            .aria_label("快速入口计划日期输入")
            .w_fill()
            .response();
        let just_focused = std::mem::take(&mut state.focus_picker_input_requested);
        if just_focused {
            ui.focus(&date_resp);
        }
        *picker_input_focused_now = date_resp.focused() || just_focused;
        if date_resp.changed() {
            state.schedule_error = None;
        }

        if date_resp.submitted() {
            match state.apply_planned_schedule_input_at(ctx.now_local, ctx.default_times) {
                Ok(_) => {
                    should_close = true;
                    return;
                }
                Err(msg) => {
                    state.schedule_error = Some(msg);
                }
            }
        }

        // Live natural-language parsing preview or validation hint
        if let Some(err) = &state.schedule_error {
            ui.text(err)
                .text_size(11)
                .text_color(palette.overdue)
                .truncate();
        } else {
            match preview_planned_schedule_input(
                &state.schedule_input,
                ctx.now_local,
                ctx.default_times,
            ) {
                ScheduleInputPreview::Hidden => {}
                ScheduleInputPreview::Resolved { preview, .. } => {
                    ui.text(&preview)
                        .text_size(11)
                        .text_color(palette.toolbar_active_fg)
                        .truncate();
                }
                ScheduleInputPreview::Invalid(hint) => {
                    ui.text(&hint)
                        .text_size(11)
                        .text_color(palette.overdue)
                        .truncate();
                }
            }
        }

        // 5-segment quick offset bar: `今天 | +1 天 | +1 周 | +1 个月 | 清除`
        if let Some(next_val) =
            quick_planned_offset_bar(ui, palette, current.as_ref(), today, ctx.default_times)
        {
            state.planned_at = next_val.clone();
            state.schedule_input = next_val
                .as_ref()
                .map(format_inspector_schedule)
                .unwrap_or_default();
            state.schedule_error = None;
            should_close = true;
            return;
        }

        // Embedded CPUI Calendar
        let mut picked = current.as_ref().and_then(to_cpui_date);
        ui.row().w_fill().justify_center().children(|ui| {
            if ui.calendar(&mut picked).changed()
                && let Some(date) = picked
            {
                match planned_date_from_calendar(date, current.as_ref(), ctx.default_times) {
                    Ok(dt) => {
                        state.planned_at = Some(dt.clone());
                        state.schedule_input = format_inspector_schedule(&dt);
                        state.schedule_error = None;
                        should_close = true;
                    }
                    Err(err) => {
                        state.schedule_error = Some(err.to_string());
                    }
                }
            }
        });
        if should_close {
            return;
        }

        // Wall-clock time-of-day preset strip
        if let Some(dt) =
            quick_planned_time_preset_bar(ui, palette, current.as_ref(), today, ctx.default_times)
        {
            state.planned_at = Some(dt.clone());
            state.schedule_input = format_inspector_schedule(&dt);
            state.schedule_error = None;
            should_close = true;
        }
    });

    should_close
}

fn quick_planned_offset_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    default_times: DefaultTimes,
) -> Option<Option<FloatingLocalDateTime>> {
    let items: [(&str, ScheduleQuickOffset, &str); 4] = [
        ("今天", ScheduleQuickOffset::Today, "设为今天"),
        ("+1 天", ScheduleQuickOffset::PlusDays(1), "延后 1 天"),
        ("+1 周", ScheduleQuickOffset::PlusWeeks(1), "延后 1 周"),
        ("+1 个月", ScheduleQuickOffset::PlusMonths(1), "延后 1 个月"),
    ];
    let mut chosen: Option<Option<FloatingLocalDateTime>> = None;

    ui.row()
        .w_fill()
        .h(26)
        .p(1)
        .bg(palette.inspector_field_bg)
        .rounded(6)
        .items_center()
        .children(|ui| {
            for (idx, &(text, offset, tip)) in items.iter().enumerate() {
                if idx > 0 {
                    ui.container(
                        Style::default()
                            .w(1)
                            .h(12)
                            .bg(palette.inspector_seg_divider),
                    );
                }
                let aria = format!("快速入口计划：{text}");
                if segment_pill_button(ui, palette, text, &aria, tip, false, false, 48.0, 24.0)
                    && let Ok(dt) =
                        apply_planned_quick_offset(current, today, offset, default_times)
                {
                    chosen = Some(Some(dt));
                }
            }

            ui.container(
                Style::default()
                    .w(1)
                    .h(12)
                    .bg(palette.inspector_seg_divider),
            );

            if segment_pill_button(
                ui,
                palette,
                "清除",
                "快速入口计划：清除",
                "清除计划日期",
                false,
                current.is_none(),
                42.0,
                24.0,
            ) {
                chosen = Some(None);
            }
        });

    chosen
}

fn quick_planned_time_preset_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    default_times: DefaultTimes,
) -> Option<FloatingLocalDateTime> {
    let presets = schedule_time_presets(ScheduleKind::Planned, default_times);
    let current_hm = current.map(|dt| {
        let t = dt.time();
        (t.hour(), t.minute())
    });
    let mut chosen: Option<FloatingLocalDateTime> = None;

    ui.column().w_fill().gap(4).children(|ui| {
        ui.text("常用时刻")
            .text_size(11)
            .font_medium()
            .text_color(palette.text_secondary);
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
                    let active = current_hm == Some((hour, minute));
                    if idx > 0 {
                        let prev_active = current_hm == Some(presets[idx - 1].hour_minute());
                        let div_color = if prev_active || active {
                            COLOR_TRANSPARENT
                        } else {
                            palette.inspector_seg_divider
                        };
                        ui.container(Style::default().w(1).h(12).bg(div_color));
                    }
                    let aria = format!("快速入口计划时刻：{label}");
                    let tip = format!("将计划时刻设为 {label}");
                    if segment_pill_button(
                        ui, palette, &label, &aria, &tip, active, false, 48.0, 24.0,
                    ) && let Ok(dt) = apply_time_preset(current, today, hour, minute)
                    {
                        chosen = Some(dt);
                    }
                }
            });
    });

    chosen
}

fn quick_offset_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    default_time: TimeOfDay,
    prefix: &str,
) -> Option<Option<FloatingLocalDateTime>> {
    let items: [(&str, ScheduleQuickOffset, &str); 4] = [
        ("今天", ScheduleQuickOffset::Today, "设为今天"),
        ("+1 天", ScheduleQuickOffset::PlusDays(1), "延后 1 天"),
        ("+1 周", ScheduleQuickOffset::PlusWeeks(1), "延后 1 周"),
        ("+1 个月", ScheduleQuickOffset::PlusMonths(1), "延后 1 个月"),
    ];
    let mut chosen: Option<Option<FloatingLocalDateTime>> = None;

    ui.row()
        .w_fill()
        .h(26)
        .p(1)
        .bg(palette.inspector_field_bg)
        .rounded(6)
        .items_center()
        .children(|ui| {
            for (idx, &(text, offset, tip)) in items.iter().enumerate() {
                if idx > 0 {
                    ui.container(
                        Style::default()
                            .w(1)
                            .h(12)
                            .bg(palette.inspector_seg_divider),
                    );
                }
                let aria = format!("快速入口{prefix}：{text}");
                if segment_pill_button(ui, palette, text, &aria, tip, false, false, 48.0, 24.0)
                    && let Ok(dt) =
                        apply_quick_offset_with_default(current, today, offset, default_time)
                {
                    chosen = Some(Some(dt));
                }
            }

            ui.container(
                Style::default()
                    .w(1)
                    .h(12)
                    .bg(palette.inspector_seg_divider),
            );

            let clear_aria = format!("快速入口{prefix}：清除");
            if segment_pill_button(
                ui,
                palette,
                "清除",
                &clear_aria,
                "清除该日期",
                false,
                current.is_none(),
                42.0,
                24.0,
            ) {
                chosen = Some(None);
            }
        });

    chosen
}

fn quick_time_preset_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    kind: ScheduleKind,
    prefix: &str,
    default_times: DefaultTimes,
) -> Option<FloatingLocalDateTime> {
    let presets = schedule_time_presets(kind, default_times);
    let current_hm = current.map(|dt| {
        let t = dt.time();
        (t.hour(), t.minute())
    });
    let mut chosen: Option<FloatingLocalDateTime> = None;

    ui.column().w_fill().gap(4).children(|ui| {
        ui.text("常用时刻")
            .text_size(11)
            .font_medium()
            .text_color(palette.text_secondary);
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
                    let active = current_hm == Some((hour, minute));
                    if idx > 0 {
                        let prev_active = current_hm == Some(presets[idx - 1].hour_minute());
                        let div_color = if prev_active || active {
                            COLOR_TRANSPARENT
                        } else {
                            palette.inspector_seg_divider
                        };
                        ui.container(Style::default().w(1).h(12).bg(div_color));
                    }
                    let aria = format!("快速入口{prefix}时刻：{label}");
                    let tip = format!("将{prefix}时刻设为 {label}");
                    if segment_pill_button(
                        ui, palette, &label, &aria, &tip, active, false, 48.0, 24.0,
                    ) && let Ok(dt) = apply_time_preset(current, today, hour, minute)
                    {
                        chosen = Some(dt);
                    }
                }
            });
    });

    chosen
}

// ---------------------------------------------------------------------------
// 7. Low-Level Painted Rows, Segments & Pure Helpers
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn picker_option_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    label: &str,
    aria_label: &str,
    badge: Option<&str>,
    icon: IconName,
    accent: Color,
    selected: bool,
    selected_bg: Color,
) -> bool {
    let label_owned = label.to_string();
    let badge_owned = badge.map(str::to_string);
    let palette = *palette;

    let resp = focusable_button_canvas(
        ui,
        Sizing::FILL,
        PICKER_ROW_HEIGHT,
        &[Key::Space, Key::Enter],
    )
    .aria_role(Role::Button)
    .aria_label(aria_label)
    .aria_value(if selected { "已选中" } else { "未选中" })
    .rounded(5)
    .paint(move |p| {
        let (raw_w, raw_h) = p.size();
        let w = if raw_w > 1.0 { raw_w } else { 240.0 };
        let h = if raw_h > 1.0 {
            raw_h
        } else {
            PICKER_ROW_HEIGHT
        };
        let hovered = p.response().hovered();
        let pressed = p.response().pressed();

        if selected {
            let bg = if pressed {
                selected_bg.mix(accent, 0.16)
            } else if hovered {
                selected_bg.mix(accent, 0.08)
            } else {
                selected_bg
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), 5.0, bg);
        } else if pressed {
            p.rounded(Rect::new(0.0, 0.0, w, h), 5.0, palette.toolbar_pressed);
        } else if hovered {
            p.rounded(Rect::new(0.0, 0.0, w, h), 5.0, palette.outline_hover);
        }

        let leading_icon = if selected { IconName::Check } else { icon };
        let icon_color = if selected { accent } else { palette.text_muted };
        p.icon(
            leading_icon,
            Rect::new(8.0, (h - 13.0) * 0.5, 13.0, 13.0),
            icon_color,
        );

        let right_reserve = if let Some(b) = &badge_owned {
            let bf = Font::ui(10.0);
            let bw = p.measure(bf, b);
            p.text(
                bf,
                ((w - bw - 8.0).max(96.0), (h - 12.0) * 0.5),
                b,
                palette.status_on_hold,
            );
            bw + 14.0
        } else {
            8.0
        };

        let font = if selected {
            Font::ui(12.0).weight(FontWeight::SEMIBOLD)
        } else {
            Font::ui(12.0)
        };
        let text_budget = (w - 28.0 - right_reserve).max(20.0);
        let shown = fit_text_with_ellipsis(p, font, &label_owned, text_budget);
        p.text(font, (28.0, (h - 14.0) * 0.5), &shown, palette.text_primary);
    });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

#[allow(clippy::too_many_arguments)]
fn segment_pill_button(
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
    let text_owned = text.to_string();
    let palette = *palette;

    let resp = focusable_button_canvas(ui, Sizing::FILL, height, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .aria_value(if active { "已选中" } else { text })
        .rounded(5)
        .paint(move |p| {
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
            let tw = p.measure(font, &text_owned);
            let tx = ((w - tw) * 0.5).max(2.0);
            let ty = ((h - 13.0) * 0.5).max(2.0);
            p.text(font, (tx, ty), &text_owned, fg);
        });

    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

fn selected_project_title(projects: &[ProjectSummary], project_id: Option<Uuid>) -> Option<&str> {
    let pid = project_id?;
    projects
        .iter()
        .find(|s| s.project.id == pid)
        .map(|s| s.project.title.as_str())
}

fn format_selected_tags_label(
    existing_tags: &[TagSummary],
    tag_ids: &[Uuid],
    new_tag_names: &[String],
) -> String {
    let total = tag_ids.len() + new_tag_names.len();
    if total == 0 {
        return "+ 标签".to_string();
    }
    let first_name = tag_ids
        .first()
        .and_then(|id| {
            existing_tags
                .iter()
                .find(|s| s.tag.id == *id)
                .map(|s| s.tag.title.as_str())
        })
        .or_else(|| new_tag_names.first().map(String::as_str))
        .unwrap_or("标签");
    if total == 1 {
        first_name.to_string()
    } else {
        format!("{first_name} +{}", total - 1)
    }
}

fn should_offer_quick_entry_new_tag(
    existing_tags: &[TagSummary],
    pending_new_tags: &[String],
    query: &str,
) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    let exists_in_db = existing_tags
        .iter()
        .any(|s| s.tag.title.trim().eq_ignore_ascii_case(trimmed));
    let exists_in_pending = pending_new_tags
        .iter()
        .any(|name| name.trim().eq_ignore_ascii_case(trimmed));
    (!exists_in_db && !exists_in_pending).then(|| trimmed.to_string())
}

fn is_ctrl_or_cmd_enter(input: &Input) -> bool {
    let shortcut_match = input
        .shortcuts
        .iter()
        .any(|s| s.key == KeyCode::Named(Key::Enter) && (s.mods.ctrl || s.mods.cmd) && !s.mods.alt);
    let key_match = input.command && input.keys.contains(&Key::Enter);
    shortcut_match || key_match
}

fn is_shift_enter(input: &Input) -> bool {
    let shortcut_match = input.shortcuts.iter().any(|s| {
        s.key == KeyCode::Named(Key::Enter)
            && s.mods.shift
            && !s.mods.ctrl
            && !s.mods.cmd
            && !s.mods.alt
    });
    let key_match = input.shift && !input.command && input.keys.contains(&Key::Enter);
    shortcut_match || key_match
}

fn is_escape_pressed(input: &Input) -> bool {
    input.keys.contains(&Key::Escape)
        || input
            .shortcuts
            .iter()
            .any(|s| s.key == KeyCode::Named(Key::Escape))
}

trait ClampAdd {
    fn add_clamped(self, extra: f32, min_v: f32, max_v: f32) -> f32;
}

impl ClampAdd for f32 {
    fn add_clamped(self, extra: f32, min_v: f32, max_v: f32) -> f32 {
        (self + extra).clamp(min_v, max_v)
    }
}

fn estimate_text_width(text: &str, font_size: f32) -> f32 {
    text.chars()
        .map(|ch| {
            if ch.is_ascii() {
                font_size * 0.58
            } else {
                font_size * 1.02
            }
        })
        .sum::<f32>()
        .ceil()
}

fn fit_text_with_ellipsis(p: &cpui::Painter<'_>, font: Font, text: &str, max_width: f32) -> String {
    if max_width <= 0.0 || text.is_empty() {
        return String::new();
    }
    if p.measure(font, text) <= max_width {
        return text.to_string();
    }
    const ELLIPSIS: &str = "…";
    if p.measure(font, ELLIPSIS) > max_width {
        return String::new();
    }
    let char_indices: Vec<usize> = text.char_indices().map(|(i, _)| i).collect();
    let mut lo = 0usize;
    let mut hi = char_indices.len();
    while lo < hi {
        let mid = (lo + hi).div_ceil(2);
        let end_byte = char_indices.get(mid).copied().unwrap_or(text.len());
        let candidate = format!("{}{ELLIPSIS}", &text[..end_byte]);
        if p.measure(font, &candidate) <= max_width {
            lo = mid;
        } else {
            hi = mid - 1;
        }
    }
    let end_byte = char_indices.get(lo).copied().unwrap_or(text.len());
    format!("{}{ELLIPSIS}", &text[..end_byte])
}

// ---------------------------------------------------------------------------
// 8. Comprehensive Unit & CPUI Offscreen Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use chrono::{NaiveDate, TimeZone, Utc};
    use cpui::accesskit::Role;
    use cpui::{App, Context, Key, Offscreen, Rect, Shortcut, Theme, Ui};
    use fovea_core::{
        DefaultTimes, Project, ProjectStatus, ProjectSummary, ProjectType, ScheduleKind, Tag,
        TagStatus, TagSummary, UtcTimestamp, normalize_defer_at, normalize_due_at,
    };
    use uuid::Uuid;

    use super::{
        QUICK_ENTRY_VIEWPORT_MARGIN, QuickEntryDraftPayload, QuickEntryModalAction,
        QuickEntryModalState, QuickEntryPickerKind, QuickEntryRenderContext,
        render_quick_entry_modal_v2,
    };
    use crate::theme::{fovea_dark_theme, fovea_light_theme};

    fn sample_ts() -> UtcTimestamp {
        UtcTimestamp::from_datetime(Utc.with_ymd_and_hms(2026, 12, 8, 9, 0, 0).unwrap()).unwrap()
    }

    fn sample_now() -> chrono::NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap()
    }

    fn make_project(id: Uuid, title: &str, status: ProjectStatus) -> ProjectSummary {
        let now = sample_ts();
        ProjectSummary {
            project: Project {
                id,
                title: title.to_string(),
                note: None,
                folder_id: None,
                sort_key: "a0".to_string(),
                project_type: ProjectType::Parallel,
                status,
                flagged: false,
                defer_at: None,
                planned_at: None,
                due_at: None,
                completed_at: None,
                dropped_at: None,
                auto_complete: false,
                review_interval_days: None,
                last_reviewed_at: None,
                next_review_at: None,
                created_at: now.clone(),
                modified_at: now,
                deleted_at: None,
            },
            remaining_task_count: 3,
            due_soon_days: 2,
        }
    }

    fn make_tag(id: Uuid, title: &str, status: TagStatus) -> TagSummary {
        let now = sample_ts();
        TagSummary {
            tag: Tag {
                id,
                title: title.to_string(),
                parent_tag_id: None,
                sort_key: "a0".to_string(),
                status,
                children_mutually_exclusive: false,
                created_at: now.clone(),
                modified_at: now,
                deleted_at: None,
            },
            active_task_count: 1,
        }
    }

    fn new_headless_context(mut theme: Theme) -> Context {
        theme.motion = 0.0;
        Context::new(theme)
    }

    fn find_node_bounds(ctx: &Context, role: Role, label: &str) -> Option<cpui::accesskit::Rect> {
        let update = ctx.accessibility();
        update.nodes.iter().find_map(|(_, node)| {
            let matches_label = node.label() == Some(label) || node.value() == Some(label);
            if node.role() == role && matches_label {
                node.bounds()
            } else {
                None
            }
        })
    }

    fn click_point<A: App>(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut A,
        pt: (f32, f32),
        at: Instant,
    ) {
        ctx.input.pointer = Some(pt);
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.input.time = Some(at);
        let _ = ctx.frame(target, app);

        ctx.input.pointer = Some(pt);
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.input.time = Some(at + Duration::from_millis(16));
        let _ = ctx.frame(target, app);
    }

    fn click_node<A: App>(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut A,
        role: Role,
        label: &str,
        at: Instant,
    ) {
        let bounds = find_node_bounds(ctx, role, label)
            .unwrap_or_else(|| panic!("expected node role={role:?} label='{label}'"));
        let cx = ((bounds.x0 + bounds.x1) / 2.0) as f32;
        let cy = ((bounds.y0 + bounds.y1) / 2.0) as f32;
        click_point(ctx, target, app, (cx, cy), at);
    }

    struct QuickEntryHarness {
        state: QuickEntryModalState,
        projects: Vec<ProjectSummary>,
        tags: Vec<TagSummary>,
        now_local: chrono::NaiveDateTime,
        actions: Vec<QuickEntryModalAction>,
        under_btn_rect: Rect,
        under_btn_clicks: usize,
    }

    impl QuickEntryHarness {
        fn new(projects: Vec<ProjectSummary>, tags: Vec<TagSummary>) -> Self {
            Self {
                state: QuickEntryModalState::new(),
                projects,
                tags,
                now_local: sample_now(),
                actions: Vec::new(),
                under_btn_rect: Rect::default(),
                under_btn_clicks: 0,
            }
        }
    }

    impl App for QuickEntryHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            ui.column().w_fill().h_fill().p(12).children(|ui| {
                let under = ui.button("底层按钮").small().response();
                self.under_btn_rect = under.rect();
                if under.clicked() {
                    self.under_btn_clicks += 1;
                }
            });

            let ctx = QuickEntryRenderContext::new(&self.projects, &self.tags, self.now_local);
            if let Some(action) = render_quick_entry_modal_v2(ui, &mut self.state, &ctx) {
                self.actions.push(action);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Unit Tests
    // -----------------------------------------------------------------------

    #[test]
    fn unit_state_natural_language_schedule_tags_and_continue_reset() {
        let proj_id = Uuid::new_v4();
        let tag_existing = Uuid::new_v4();
        let tags = vec![make_tag(tag_existing, "办公室", TagStatus::Active)];
        let now = sample_now();

        let mut state = QuickEntryModalState::new();
        state.open();
        assert!(state.is_open);
        assert!(state.focus_title_requested);
        assert!(!state.can_submit());

        state.title = "  准备季度汇报  ".to_string();
        state.project_id = Some(proj_id);
        state.toggle_tag(tag_existing);
        // Case-insensitive duplicate existing tag does not create a duplicate new tag.
        assert!(!state.add_or_select_tag_name("办公室", &tags));
        assert!(state.add_or_select_tag_name("高优先级", &tags));
        assert!(!state.add_or_select_tag_name("高优先级", &tags));

        // Natural-language due and defer inputs reuse inspector::parse_schedule_input_at.
        state.schedule_input = "明天 18:00".to_string();
        let due = state
            .apply_schedule_input_at(ScheduleKind::Due, now, DefaultTimes::FACTORY)
            .expect("due parse")
            .expect("due present");
        assert_eq!(due, normalize_due_at("2026-12-09T18:00").unwrap());

        state.schedule_input = "+3d".to_string();
        let defer = state
            .apply_schedule_input_at(ScheduleKind::Defer, now, DefaultTimes::FACTORY)
            .expect("defer parse")
            .expect("defer present");
        assert_eq!(defer, normalize_defer_at("2026-12-11").unwrap());

        state.flagged = true;
        state.note = "第一行\n第二行".to_string();

        let payload = state.build_payload().expect("valid payload");
        assert_eq!(
            payload,
            QuickEntryDraftPayload {
                title: "准备季度汇报".to_string(),
                project_id: Some(proj_id),
                tag_ids: vec![tag_existing],
                new_tag_names: vec!["高优先级".to_string()],
                due_at: Some(due),
                planned_at: None,
                defer_at: Some(defer),
                flagged: true,
                note: "第一行\n第二行".to_string(),
            }
        );
        assert!(!payload.is_plain_inbox_capture());

        // Continuous capture resets title/note/tags/dates/flag while keeping project by default.
        state.prepare_next_capture();
        assert!(state.is_open);
        assert!(state.title.is_empty());
        assert!(state.note.is_empty());
        assert!(!state.note_expanded);
        assert!(state.tag_ids.is_empty());
        assert!(state.new_tag_names.is_empty());
        assert!(state.due_at.is_none());
        assert!(state.defer_at.is_none());
        assert!(!state.flagged);
        assert_eq!(state.project_id, Some(proj_id));
        assert_eq!(state.continued_count, 1);
        assert!(state.focus_title_requested);

        // When preserve_project_on_continue is disabled, project_id resets to Inbox too.
        state.preserve_project_on_continue = false;
        state.prepare_next_capture();
        assert_eq!(state.project_id, None);
        assert_eq!(state.continued_count, 2);
    }

    // -----------------------------------------------------------------------
    // CPUI Offscreen Tests
    // -----------------------------------------------------------------------

    #[test]
    fn offscreen_blind_type_enter_submits_to_inbox_and_closes() {
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut app = QuickEntryHarness::new(Vec::new(), Vec::new());

        let t0 = Instant::now();
        app.state.open();
        ctx.input.time = Some(t0);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_open);
        assert!(app.state.is_title_focused());

        // Blind-type a title directly into the auto-focused title box and hit Enter.
        ctx.input.text = "买咖啡豆".to_string();
        ctx.input.time = Some(t0 + Duration::from_millis(20));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.title, "买咖啡豆");

        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t0 + Duration::from_millis(40));
        let _ = ctx.frame(&mut target, &mut app);

        assert!(!app.state.is_open);
        assert_eq!(app.actions.len(), 1);
        match &app.actions[0] {
            QuickEntryModalAction::SubmitAndClose(payload) => {
                assert_eq!(payload.title, "买咖啡豆");
                assert!(payload.is_plain_inbox_capture());
            }
            other => panic!("expected SubmitAndClose, got {other:?}"),
        }
    }

    #[test]
    fn offscreen_ctrl_enter_shift_enter_and_button_continuous_capture_refocuses_title() {
        let proj_id = Uuid::new_v4();
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut app = QuickEntryHarness::new(
            vec![make_project(proj_id, "研发冲刺", ProjectStatus::Active)],
            Vec::new(),
        );

        let t0 = Instant::now();
        app.state.open_with_project(Some(proj_id));
        ctx.input.time = Some(t0);
        let _ = ctx.frame(&mut target, &mut app);

        // 1. Ctrl+Enter submits & continues, clears title/note, keeps modal open + refocuses title.
        app.state.title = "第一条想法".to_string();
        app.state.note = "附带上下文".to_string();
        app.state.note_expanded = true;
        ctx.input.time = Some(t0 + Duration::from_millis(20));
        let _ = ctx.frame(&mut target, &mut app);

        ctx.input.shortcuts.push(Shortcut::command(Key::Enter));
        ctx.input.command = true;
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t0 + Duration::from_millis(40));
        let _ = ctx.frame(&mut target, &mut app);

        assert!(app.state.is_open);
        assert!(app.state.title.is_empty());
        assert!(app.state.note.is_empty());
        assert!(!app.state.note_expanded);
        assert_eq!(app.state.project_id, Some(proj_id));
        assert_eq!(app.state.continued_count, 1);
        assert!(
            app.state.is_title_focused() || app.state.focus_title_requested,
            "continuous capture must immediately refocus or schedule refocus on the title input"
        );
        assert!(matches!(
            app.actions.last(),
            Some(QuickEntryModalAction::SubmitAndContinue(p))
                if p.title == "第一条想法" && p.note == "附带上下文" && p.project_id == Some(proj_id)
        ));

        // Next frame automatically focuses the title input so typing immediately lands in title.
        ctx.input.time = Some(t0 + Duration::from_millis(60));
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_title_focused());

        ctx.input.text = "第二条想法".to_string();
        ctx.input.time = Some(t0 + Duration::from_millis(80));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.title, "第二条想法");

        // 2. Shift+Enter also emits SubmitAndContinue.
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter).shift());
        ctx.input.shift = true;
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t0 + Duration::from_millis(100));
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_open);
        assert!(app.state.title.is_empty());
        assert_eq!(app.state.continued_count, 2);
        assert!(matches!(
            app.actions.last(),
            Some(QuickEntryModalAction::SubmitAndContinue(p)) if p.title == "第二条想法"
        ));

        // 3. Clicking `[保存并继续]` button also emits SubmitAndContinue and keeps modal open.
        ctx.input.time = Some(t0 + Duration::from_millis(120));
        let _ = ctx.frame(&mut target, &mut app);
        app.state.title = "第三条想法".to_string();
        ctx.input.time = Some(t0 + Duration::from_millis(140));
        let _ = ctx.frame(&mut target, &mut app);

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "保存并继续",
            t0 + Duration::from_millis(160),
        );
        assert!(app.state.is_open);
        assert!(app.state.title.is_empty());
        assert_eq!(app.state.continued_count, 3);
        assert!(matches!(
            app.actions.last(),
            Some(QuickEntryModalAction::SubmitAndContinue(p)) if p.title == "第三条想法"
        ));
    }

    #[test]
    fn offscreen_metadata_capsules_project_tags_dates_flag_and_note_flow() {
        let proj_a = Uuid::new_v4();
        let proj_b = Uuid::new_v4();
        let tag_a = Uuid::new_v4();
        let tag_b = Uuid::new_v4();

        let mut target = Offscreen::new(980.0, 680.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut app = QuickEntryHarness::new(
            vec![
                make_project(proj_a, "桌面端优化", ProjectStatus::Active),
                make_project(proj_b, "已搁置项目", ProjectStatus::OnHold),
            ],
            vec![
                make_tag(tag_a, "紧急", TagStatus::Active),
                make_tag(tag_b, "电脑", TagStatus::Active),
            ],
        );

        let mut t = Instant::now();
        app.state.open();
        app.state.title = "交付快速入口进阶版本".to_string();
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        // 1. Open Project capsule & pick active project "桌面端优化".
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口选择项目",
            t,
        );
        assert_eq!(app.state.active_picker, Some(QuickEntryPickerKind::Project));
        // OnHold project is excluded from active project list.
        assert!(find_node_bounds(&ctx, Role::Button, "快速入口项目：已搁置项目").is_none());

        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口项目：桌面端优化",
            t,
        );
        assert_eq!(app.state.project_id, Some(proj_a));
        assert_eq!(app.state.active_picker, None);

        // 2. Open Tags capsule, toggle "紧急", and create a brand-new tag "头脑风暴" on the fly.
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口选择标签",
            t,
        );
        assert_eq!(app.state.active_picker, Some(QuickEntryPickerKind::Tags));

        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口切换标签：紧急",
            t,
        );
        assert_eq!(app.state.tag_ids, vec![tag_a]);

        app.state.tag_filter = "头脑风暴".to_string();
        t += Duration::from_millis(40);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口新建标签",
            t,
        );
        assert_eq!(app.state.new_tag_names, vec!["头脑风暴".to_string()]);
        assert!(app.state.tag_filter.is_empty());

        // 3. Open Due Date capsule, enter natural language "明天 18:00" and submit.
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口设置截止日期",
            t,
        );
        assert_eq!(app.state.active_picker, Some(QuickEntryPickerKind::DueDate));
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        ctx.input.text = "明天 18:00".to_string();
        ctx.input.push_key(Key::Enter);
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.state.due_at,
            Some(normalize_due_at("2026-12-09T18:00").unwrap())
        );
        assert_eq!(app.state.active_picker, None);

        // 4. Open Defer Date capsule, click quick offset "+1 天", then reopen and pick time preset "09:00".
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口设置推迟日期",
            t,
        );
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口推迟：+1 天",
            t,
        );
        assert_eq!(
            app.state.defer_at,
            Some(normalize_defer_at("2026-12-09").unwrap())
        );

        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口设置推迟日期",
            t,
        );
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口推迟时刻：09:00",
            t,
        );
        assert_eq!(
            app.state.defer_at,
            Some(normalize_defer_at("2026-12-09T09:00").unwrap())
        );

        // 5. Toggle Flag capsule & expand Note textarea.
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口切换旗标",
            t,
        );
        assert!(app.state.flagged);

        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口展开备注",
            t,
        );
        assert!(app.state.note_expanded);
        app.state.note = "检查所有胶囊交互".to_string();
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        // 6. Click primary submit button "添加任务" and verify complete payload.
        t += Duration::from_millis(40);
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "添加任务", t);

        assert!(!app.state.is_open);
        assert_eq!(
            app.actions,
            vec![QuickEntryModalAction::SubmitAndClose(
                QuickEntryDraftPayload {
                    title: "交付快速入口进阶版本".to_string(),
                    project_id: Some(proj_a),
                    tag_ids: vec![tag_a],
                    new_tag_names: vec!["头脑风暴".to_string()],
                    due_at: Some(normalize_due_at("2026-12-09T18:00").unwrap()),
                    planned_at: None,
                    defer_at: Some(normalize_defer_at("2026-12-09T09:00").unwrap()),
                    flagged: true,
                    note: "检查所有胶囊交互".to_string(),
                }
            )]
        );
    }

    #[test]
    fn offscreen_escape_closes_picker_then_modal_and_backdrop_click_dismisses_cleanly() {
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut app = QuickEntryHarness::new(Vec::new(), Vec::new());

        let mut t = Instant::now();
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        let under_pt = (
            app.under_btn_rect.x + app.under_btn_rect.w * 0.5,
            app.under_btn_rect.y + app.under_btn_rect.h * 0.5,
        );

        // 1. Open modal + DueDate sub-picker -> first Escape closes sub-picker only.
        app.state.open();
        app.state.open_picker(QuickEntryPickerKind::DueDate);
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.active_picker, Some(QuickEntryPickerKind::DueDate));

        ctx.input.push_key(Key::Escape);
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_open);
        assert_eq!(app.state.active_picker, None);
        assert!(app.actions.is_empty());

        // 2. Second Escape closes modal cleanly.
        ctx.input.push_key(Key::Escape);
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.is_open);
        assert_eq!(app.actions, vec![QuickEntryModalAction::Close]);

        // 3. Reopen and click dimmed backdrop outside card -> closes without clicking underlying button.
        app.actions.clear();
        app.state.open();
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.card_rect().contains(under_pt.0, under_pt.1));

        click_point(
            &mut ctx,
            &mut target,
            &mut app,
            under_pt,
            t + Duration::from_millis(20),
        );
        assert!(!app.state.is_open);
        assert_eq!(app.actions, vec![QuickEntryModalAction::Close]);
        assert_eq!(
            app.under_btn_clicks, 0,
            "clicking dimmed backdrop must never pass through to underlying UI"
        );
    }

    #[test]
    fn offscreen_light_dark_150_dpi_and_30_idle_frames_zero_repaint() {
        let proj_id = Uuid::new_v4();
        let tag_id = Uuid::new_v4();
        let projects = vec![make_project(
            proj_id,
            "跨平台桌面客户端第四季度发布冲刺项目",
            ProjectStatus::Active,
        )];
        let tags = vec![make_tag(tag_id, "深度专注工作时段", TagStatus::Active)];

        // 1. Layout & viewport invariants across Light/Dark and 100%/150% DPI.
        let cases = [
            ("light-100", fovea_light_theme(), 1120.0, 740.0, 1.0),
            ("dark-100", fovea_dark_theme(), 840.0, 560.0, 1.0),
            ("light-150", fovea_light_theme(), 840.0, 560.0, 1.5),
            ("dark-150", fovea_dark_theme(), 1120.0, 740.0, 1.5),
        ];

        for (label, theme, vw, vh, scale) in cases {
            let mut target = Offscreen::new(vw, vh, scale).expect("offscreen");
            let mut ctx = new_headless_context(theme);
            let mut app = QuickEntryHarness::new(projects.clone(), tags.clone());

            app.state.open_with_project(Some(proj_id));
            app.state.title = "检查 150% DPI 浅深双主题与日历弹层边界".to_string();
            app.state.toggle_tag(tag_id);
            app.state.flagged = true;
            app.state.open_picker(QuickEntryPickerKind::DueDate);

            let _ = ctx.frame(&mut target, &mut app);
            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn, "{label}: expected drawn frame");

            let card = app.state.card_rect();
            assert!(
                card.x >= QUICK_ENTRY_VIEWPORT_MARGIN - 1.0
                    && card.y >= QUICK_ENTRY_VIEWPORT_MARGIN - 1.0
                    && card.right() <= vw - QUICK_ENTRY_VIEWPORT_MARGIN + 1.0
                    && card.bottom() <= vh - QUICK_ENTRY_VIEWPORT_MARGIN + 1.0,
                "{label}: Quick Entry card {card:?} overflowed viewport ({vw}x{vh})"
            );
        }

        // 2. Real animated theme: 30 consecutive idle frames maintain `repaint == false`
        //    in closed, open compact, open note, and open calendar sub-picker states.
        let mut target = Offscreen::new(960.0, 640.0, 1.5).expect("offscreen");
        let mut ctx = Context::new(fovea_light_theme());
        let mut app = QuickEntryHarness::new(projects, tags);
        let mut now = Instant::now();

        let assert_30_idle = |label: &str,
                              ctx: &mut Context,
                              target: &mut Offscreen,
                              app: &mut QuickEntryHarness,
                              now: &mut Instant| {
            for _ in 0..24 {
                *now += Duration::from_millis(32);
                ctx.input.time = Some(*now);
                let out = ctx.frame(target, app);
                assert!(out.drawn);
                if !out.repaint {
                    break;
                }
            }
            for frame_idx in 0..30 {
                *now += Duration::from_millis(16);
                ctx.input.time = Some(*now);
                let out = ctx.frame(target, app);
                assert!(
                    !out.repaint,
                    "{label}: idle frame #{frame_idx} must keep repaint == false"
                );
            }
        };

        assert_30_idle("closed", &mut ctx, &mut target, &mut app, &mut now);

        app.state.open();
        assert_30_idle("open-compact", &mut ctx, &mut target, &mut app, &mut now);

        app.state.toggle_note_expanded();
        assert_30_idle("open-note", &mut ctx, &mut target, &mut app, &mut now);

        app.state.open_picker(QuickEntryPickerKind::DueDate);
        assert_30_idle("open-due-picker", &mut ctx, &mut target, &mut app, &mut now);
    }

    #[test]
    fn unit_blank_title_invalid_schedule_and_whitespace_note_normalization() {
        let now = sample_now();
        let mut state = QuickEntryModalState::new();
        state.open();

        state.title = "   \t  ".to_string();
        assert!(!state.can_submit());
        assert_eq!(state.build_payload(), None);

        state.title = "有效任务".to_string();
        state.note = "   \n  \t ".to_string();
        let payload = state
            .build_payload()
            .expect("non-empty title builds payload");
        assert!(payload.note.is_empty());
        assert!(payload.is_plain_inbox_capture());

        state.schedule_input = "不可解析的乱码日期".to_string();
        let err = state
            .apply_schedule_input_at(ScheduleKind::Due, now, DefaultTimes::FACTORY)
            .expect_err("invalid date must return Err");
        assert!(!err.is_empty());
        assert!(state.due_at.is_none());

        // Blank schedule input clears any previously assigned schedule.
        state.schedule_input = "2026-12-20 15:00".to_string();
        let dt = state
            .apply_schedule_input(ScheduleKind::Due, DefaultTimes::FACTORY)
            .expect("canonical due date")
            .expect("some due");
        assert_eq!(dt, normalize_due_at("2026-12-20T15:00").unwrap());

        state.schedule_input.clear();
        assert_eq!(
            state
                .apply_schedule_input_at(ScheduleKind::Due, now, DefaultTimes::FACTORY)
                .expect("empty clears due"),
            None
        );
        assert!(state.due_at.is_none());
    }

    #[test]
    fn unit_tag_dedup_remove_and_capsule_summary_labels() {
        let t1 = Uuid::new_v4();
        let t2 = Uuid::new_v4();
        let tags = vec![
            make_tag(t1, "办公室", TagStatus::Active),
            make_tag(t2, "高优", TagStatus::Active),
        ];

        let mut state = QuickEntryModalState::new();
        assert_eq!(
            super::format_selected_tags_label(&tags, &state.tag_ids, &state.new_tag_names),
            "+ 标签"
        );

        assert!(state.add_or_select_tag_name("办公室", &tags));
        assert_eq!(state.tag_ids, vec![t1]);
        assert!(state.new_tag_names.is_empty());
        assert_eq!(
            super::format_selected_tags_label(&tags, &state.tag_ids, &state.new_tag_names),
            "办公室"
        );

        assert!(state.add_or_select_tag_name("新标签A", &tags));
        assert!(!state.add_or_select_tag_name("新标签a", &tags));
        state.toggle_tag(t2);
        assert_eq!(state.total_selected_tag_count(), 3);
        assert_eq!(
            super::format_selected_tags_label(&tags, &state.tag_ids, &state.new_tag_names),
            "办公室 +2"
        );

        assert!(state.remove_new_tag_name("新标签A"));
        assert!(!state.remove_new_tag_name("不存在"));
        assert_eq!(state.total_selected_tag_count(), 2);
    }

    #[test]
    fn offscreen_empty_title_blocks_enter_and_ctrl_enter() {
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut app = QuickEntryHarness::new(Vec::new(), Vec::new());

        let mut t = Instant::now();
        app.state.open();
        app.state.title = "   ".to_string();
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        t += Duration::from_millis(20);
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_open);
        assert!(app.actions.is_empty());

        t += Duration::from_millis(20);
        ctx.input.shortcuts.push(Shortcut::command(Key::Enter));
        ctx.input.command = true;
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_open);
        assert!(app.actions.is_empty());
    }

    #[test]
    fn offscreen_project_filter_enter_and_invalid_schedule_keeps_picker_open() {
        let proj_alpha = Uuid::new_v4();
        let proj_beta = Uuid::new_v4();
        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut app = QuickEntryHarness::new(
            vec![
                make_project(proj_alpha, "前端架构", ProjectStatus::Active),
                make_project(proj_beta, "财务年报", ProjectStatus::Active),
            ],
            Vec::new(),
        );

        let mut t = Instant::now();
        app.state.open();
        app.state.open_picker(QuickEntryPickerKind::Project);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        // Type filter query "财务" and press Enter -> selects "财务年报" and closes picker.
        t += Duration::from_millis(20);
        ctx.input.text = "财务".to_string();
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.project_id, Some(proj_beta));
        assert_eq!(app.state.active_picker, None);

        // Open DueDate picker and submit an invalid string -> picker stays open with error.
        app.state.open_picker(QuickEntryPickerKind::DueDate);
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        t += Duration::from_millis(20);
        ctx.input.text = "不是日期xyz".to_string();
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.active_picker, Some(QuickEntryPickerKind::DueDate));
        assert!(app.state.schedule_error.is_some());
        assert!(app.state.due_at.is_none());
    }

    #[test]
    fn offscreen_due_quick_offset_and_clear_roundtrip() {
        let mut target = Offscreen::new(960.0, 680.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_dark_theme());
        let mut app = QuickEntryHarness::new(Vec::new(), Vec::new());

        let mut t = Instant::now();
        app.state.open();
        app.state.open_picker(QuickEntryPickerKind::DueDate);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        // Quick offset "今天" sets due_at to 2026-12-08 23:59 and closes picker.
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口截止：今天",
            t,
        );
        assert_eq!(
            app.state.due_at,
            Some(normalize_due_at("2026-12-08").unwrap())
        );
        assert_eq!(app.state.active_picker, None);

        // Reopen Due picker and click "清除" -> clears due_at back to None.
        app.state.open_picker(QuickEntryPickerKind::DueDate);
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口截止：清除",
            t,
        );
        assert_eq!(app.state.due_at, None);
        assert_eq!(app.state.active_picker, None);
    }

    #[test]
    fn opt17_quick_entry_planned_capsule_payload_and_create_input() {
        let mut target = Offscreen::new(960.0, 680.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut app = QuickEntryHarness::new(Vec::new(), Vec::new());

        let mut t = Instant::now();
        app.state.open();
        app.state.title = "周三推进架构重构".to_string();
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        // Click `+ 计划` capsule to open PlannedDate picker.
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口设置计划日期",
            t,
        );
        assert_eq!(
            app.state.active_picker,
            Some(QuickEntryPickerKind::PlannedDate)
        );
        assert!(find_node_bounds(&ctx, Role::TextInput, "快速入口计划日期输入").is_some());

        // Click quick offset `+1 天` -> sets planned_at to 2026-12-09T00:00 and closes picker.
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "快速入口计划：+1 天",
            t,
        );
        let expected_planned = normalize_defer_at("2026-12-09T00:00").unwrap();
        assert_eq!(app.state.planned_at, Some(expected_planned.clone()));
        assert_eq!(app.state.active_picker, None);

        // Submit and verify QuickEntryDraftPayload & CreateTaskInput carry `planned_at`.
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "添加到收件箱",
            t,
        );
        assert_eq!(app.actions.len(), 1);
        match &app.actions[0] {
            QuickEntryModalAction::SubmitAndClose(payload) => {
                assert_eq!(payload.planned_at, Some(expected_planned.clone()));
                assert!(!payload.is_plain_inbox_capture());
                let create_input = payload.to_create_task_input();
                assert_eq!(create_input.planned_at, Some(expected_planned));
            }
            other => panic!("expected SubmitAndClose, got {other:?}"),
        }

        // prepare_next_capture clears planned_at cleanly.
        app.state.planned_at = Some(normalize_defer_at("2026-12-10T09:00").unwrap());
        app.state.prepare_next_capture();
        assert_eq!(app.state.planned_at, None);
    }

    #[test]
    fn opt17_quick_entry_with_planned_capsule_30_frame_steady_repaint() {
        let mut target = Offscreen::new(960.0, 680.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_dark_theme());
        let mut app = QuickEntryHarness::new(Vec::new(), Vec::new());

        let mut t = Instant::now();
        app.state.open();
        app.state.open_picker(QuickEntryPickerKind::PlannedDate);
        for _ in 0..3 {
            t += Duration::from_millis(16);
            ctx.input.time = Some(t);
            let _ = ctx.frame(&mut target, &mut app);
        }

        for frame_idx in 0..30 {
            t += Duration::from_millis(16);
            ctx.input.time = Some(t);
            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn);
            assert!(
                !out.repaint,
                "frame #{frame_idx}: open Quick Entry Planned picker must maintain repaint == false"
            );
        }
    }
}
