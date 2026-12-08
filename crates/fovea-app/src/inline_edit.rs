//! OmniFocus 4 Fluid Outline in-place editing state machine and embeddable CPUI components (`OPT-05`).
//!
//! Enables editing a selected task's **title**, **multiline note**, and **metadata chips**
//! (project, tags, due date, defer date) directly inside the main outline card without forcing
//! the right-hand inspector open:
//!
//! 1. **In-place Title Session (`InlineTitleSession`)**: double-clicking the task title or
//!    pressing `F2` activates a focused inline `TextInput`. `Enter` or blur commits non-empty
//!    changes as [`InlineEditCommit::Title`]; whitespace-only input safely reverts to the original
//!    title; `Escape` cancels and returns to static display.
//! 2. **In-place Multiline Note Session (`InlineNoteSession`)**: clicking Row 3 ("添加备注" or
//!    note preview) expands a multiline `Textarea` directly inside the card. `Ctrl+Enter`, the
//!    compact「完成」button, or [`InlineOutlineState::flush_pending_edits`] commits
//!    [`InlineEditCommit::Note`]; `Escape` or「取消」discards edits and collapses the editor.
//! 3. **Anchored Metadata Chip Popovers (`InlineChipKind`)**: clicking any Row 2 capsule opens a
//!    lightweight anchored `Popover` directly at that chip (outside click or `Escape` dismisses):
//!    - **Project** (`InlineChipKind::Project`): searchable list with `收件箱（无所属项目）` +
//!      active projects (`✓` on current); click emits [`InlineEditCommit::Project`] and closes.
//!    - **Tags** (`InlineChipKind::Tags`): searchable multi-select list that stays open for rapid
//!      toggling ([`InlineEditCommit::ToggleTag`]), plus `+ 新建并绑定标签「...」`
//!      ([`InlineEditCommit::CreateAndAttachTag`]) when no exact match exists.
//!    - **Due / Defer Dates** (`InlineChipKind::DueDate` / `InlineChipKind::DeferDate`): combines
//!      a date text input (with pluggable [`ScheduleParserFn`] callback for seamless `OPT-06`
//!      natural-language date parsing), 5-segment quick offset bar (`今天 | +1 天 | +1 周 | +1 个月 | 清除`),
//!      `ui.calendar`, and 4 time-of-day preset capsules (the configured default time for the
//!      field plus `09:00 | 12:00 | 18:00` for due or `09:00 | 14:00 | 18:00` for defer).
//! 4. **Zero-loss Focus & Repaint Guarantees**:
//!    - [`InlineOutlineState::has_active_text_editor`] reports when any inline text field (title,
//!      note, or popover filter/date input) is actively editing so global `Ctrl+Z` and single-key
//!      shortcuts never hijack typing.
//!    - [`InlineOutlineState::flush_pending_edits`] losslessly extracts dirty drafts before task
//!      selection changes, view switches, drag starts, Undo/Redo, or window close.
//!    - Zero unconditional `request_repaint()` calls: both idle static rows and open resting
//!      editors/popovers maintain `repaint == false` across 30+ steady-state frames.
//! 5. **Keyboard Entry Flow (OmniFocus `Return` / `Tab`)**:
//!    - [`InlineNewRow`] tracks a row created with `Return`, `Shift+Return` or `Ctrl+N` until it
//!      is named: its title session starts empty, `Enter` on the empty title or `Escape` asks the
//!      owner to remove the row ([`InlineOutlineState::new_row_abandoned`]), and the undo step of
//!      its creation waits so that creating and naming it is one step.
//!    - [`InlineField`] names the row's fields in visual order.
//!      [`InlineOutlineState::leave_active_field`] and [`InlineOutlineState::enter_field`] move
//!      keyboard input between them for `Tab` / `Shift+Tab`; the `时长` / `重复` chips, whose
//!      popovers the row renderer hosts, join through [`InlineOutlineState::sync_card_chip`] and
//!      [`render_card_chip_overlay`].

use chrono::{Datelike, NaiveDate, NaiveDateTime, Timelike};
use cpui::accesskit::Role;
use cpui::{
    Align, Color, CursorIcon, Font, FontWeight, IconName, Input, Key, KeyCode, Painter, Place,
    Rect, Response, Side, Sizing, Style, Ui,
};
use fovea_core::{
    DefaultTimes, FloatingLocalDateTime, ProjectStatus, ProjectSummary, ScheduleKind,
    ScheduleQuickOffset, TagStatus, TagSummary, TaskAvailability, TaskItemView,
    TaskLifecycleStatus, TaskUrgency, TimeOfDay, apply_quick_offset_with_default,
};
use uuid::Uuid;

use crate::inspector::{
    apply_planned_quick_offset, date_from_calendar, parse_planned_schedule_input_at,
    parse_schedule_input_at, parse_schedule_input_with_defaults, planned_date_from_calendar,
    time_presets_with_default, to_cpui_date,
};
use crate::theme::{
    COLOR_PROJECTS, COLOR_TAGS, Palette, first_note_line, format_compact_schedule_for_kind,
    format_inspector_schedule, tag_status_label, task_urgency,
};
use crate::undo::UndoEntry;
use crate::widgets::{canvas_activated, focusable_button_canvas};

// ---------------------------------------------------------------------------
// 1. Constants & Pluggable Schedule Parser Callback
// ---------------------------------------------------------------------------

/// Default logical width of the inline Project selector popover.
pub const INLINE_PROJECT_POPOVER_WIDTH: f32 = 252.0;

/// Default logical width of the inline Tags multi-select popover.
pub const INLINE_TAGS_POPOVER_WIDTH: f32 = 260.0;

/// Default logical width of the inline Due / Defer schedule popover.
pub const INLINE_SCHEDULE_POPOVER_WIDTH: f32 = 288.0;

/// Maximum logical height of scrollable project / tag lists inside inline popovers.
const INLINE_LIST_MAX_HEIGHT: f32 = 204.0;

/// Height of each selectable row inside Project / Tags popovers.
const INLINE_OPTION_ROW_HEIGHT: f32 = 28.0;

/// Height of interactive metadata chips on Row 2 of the selected card.
const INLINE_CHIP_HEIGHT: f32 = 22.0;

/// Maximum logical width of a single metadata chip before ellipsis truncation.
const INLINE_CHIP_MAX_WIDTH: f32 = 186.0;

/// Common time-of-day quick preset capsules `(hour, minute)` for Due Date popovers, shown next
/// to the configured default time for due dates.
pub const DUE_TIME_PRESETS: [(u32, u32); 3] = [(9, 0), (12, 0), (18, 0)];

/// Common time-of-day quick preset capsules `(hour, minute)` for Defer Date popovers, shown next
/// to the configured default time for defer dates.
pub const DEFER_TIME_PRESETS: [(u32, u32); 3] = [(9, 0), (14, 0), (18, 0)];

/// Common time-of-day quick preset capsules `(hour, minute)` for Planned Date popovers
/// (`OPT-17`), shown next to the configured default time for planned dates.
pub const PLANNED_TIME_PRESETS: [(u32, u32); 3] = [(9, 0), (14, 0), (18, 0)];

const COLOR_TRANSPARENT: Color = Color::hex(0x000000).alpha(0.0);
const COLOR_WHITE: Color = Color::hex(0xFFFFFF);

/// Custom schedule parser callback signature enabling seamless integration with `OPT-06`'s
/// natural-language date parser.
///
/// Arguments: `(raw_input, kind, now_local)`.
/// - `Ok(None)` clears the schedule.
/// - `Ok(Some(dt))` resolves the target floating local timestamp.
/// - `Err(msg)` displays an inline Chinese validation hint without closing the popover.
pub type ScheduleParserFn =
    dyn Fn(&str, ScheduleKind, NaiveDateTime) -> Result<Option<FloatingLocalDateTime>, String>;

/// Factory-default schedule parser matching the [`ScheduleParserFn`] callback signature.
///
/// Delegates to [`crate::inspector::parse_schedule_input_at`] (supporting `""` -> `None`,
/// strict/relaxed dates, and `OPT-06` natural-language shorthands relative to `now_local`).
/// When [`InlineEditContext::schedule_parser`] is `None` the popovers use the same parser with
/// the configured default times of [`InlineOutlineState`] instead.
pub fn default_schedule_parser(
    raw: &str,
    kind: ScheduleKind,
    now_local: NaiveDateTime,
) -> Result<Option<FloatingLocalDateTime>, String> {
    parse_schedule_input_at(raw, kind, now_local)
}

// ---------------------------------------------------------------------------
// 2. Semantic Types, Commits & Core State Machine
// ---------------------------------------------------------------------------

/// Metadata capsule kinds that open anchored inline pickers on Row 2 of a selected task card.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InlineChipKind {
    /// Owning project picker (`收件箱（无所属项目）` + active projects).
    Project,
    /// Multi-select tag toggle + inline tag creation picker.
    Tags,
    /// Due date picker (`ui.calendar` + text input + 5-segment offset + due time presets).
    DueDate,
    /// Planned date picker (`ui.calendar` + text input + 5-segment offset + planned time presets, `OPT-17`).
    PlannedDate,
    /// Defer date picker (`ui.calendar` + text input + 5-segment offset + defer time presets).
    DeferDate,
}

impl InlineChipKind {
    /// Human-readable Simplified Chinese label for this chip kind.
    pub const fn label(self) -> &'static str {
        match self {
            Self::Project => "所属项目",
            Self::Tags => "标签",
            Self::DueDate => "截止日期",
            Self::PlannedDate => "计划日期",
            Self::DeferDate => "推迟日期",
        }
    }

    /// Corresponding [`ScheduleKind`] for due/defer schedule chip variants.
    pub const fn schedule_kind(self) -> Option<ScheduleKind> {
        match self {
            Self::DueDate => Some(ScheduleKind::Due),
            Self::DeferDate => Some(ScheduleKind::Defer),
            Self::Project | Self::Tags | Self::PlannedDate => None,
        }
    }

    /// Common time-of-day quick preset capsules for schedule chip variants (the configured
    /// default time for the field is added when the capsules are rendered).
    pub const fn time_presets(self) -> &'static [(u32, u32)] {
        match self {
            Self::DueDate => &DUE_TIME_PRESETS,
            Self::PlannedDate => &PLANNED_TIME_PRESETS,
            Self::DeferDate => &DEFER_TIME_PRESETS,
            Self::Project | Self::Tags => &[],
        }
    }
}

/// Inline fields of a selected task row, named in the order `Tab` walks them: the row's visual
/// order (title, the Row 2 chips left to right, then the note).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum InlineField {
    /// Row 1 in-place title editor.
    Title,
    /// `项目` chip popover.
    Project,
    /// `标签` chip popover.
    Tags,
    /// `截止` chip popover.
    DueDate,
    /// `推迟` chip popover.
    DeferDate,
    /// `计划` chip popover.
    PlannedDate,
    /// `时长` chip, hosted by the row renderer outside this module.
    Estimate,
    /// `重复` chip, hosted by the row renderer outside this module.
    Repeat,
    /// Row 3 in-place multiline note editor.
    Note,
}

impl InlineField {
    /// Every inline field of a main outline row in `Tab` order.
    pub const TAB_ORDER: [Self; 9] = [
        Self::Title,
        Self::Project,
        Self::Tags,
        Self::DueDate,
        Self::DeferDate,
        Self::PlannedDate,
        Self::Estimate,
        Self::Repeat,
        Self::Note,
    ];

    /// `Tab` order of rows that render no interactive `时长` / `重复` chips (Forecast, Review and
    /// Perspectives).
    pub const TAB_ORDER_WITHOUT_CARD_CHIPS: [Self; 7] = [
        Self::Title,
        Self::Project,
        Self::Tags,
        Self::DueDate,
        Self::DeferDate,
        Self::PlannedDate,
        Self::Note,
    ];

    /// The Row 2 chip popover editing this field, if it is one of [`InlineChipKind`].
    pub const fn chip_kind(self) -> Option<InlineChipKind> {
        match self {
            Self::Project => Some(InlineChipKind::Project),
            Self::Tags => Some(InlineChipKind::Tags),
            Self::DueDate => Some(InlineChipKind::DueDate),
            Self::DeferDate => Some(InlineChipKind::DeferDate),
            Self::PlannedDate => Some(InlineChipKind::PlannedDate),
            Self::Title | Self::Estimate | Self::Repeat | Self::Note => None,
        }
    }

    /// The field a Row 2 chip popover edits.
    pub const fn from_chip(kind: InlineChipKind) -> Self {
        match kind {
            InlineChipKind::Project => Self::Project,
            InlineChipKind::Tags => Self::Tags,
            InlineChipKind::DueDate => Self::DueDate,
            InlineChipKind::PlannedDate => Self::PlannedDate,
            InlineChipKind::DeferDate => Self::DeferDate,
        }
    }

    /// Whether the field is a chip whose popover the row renderer hosts itself (`时长`, `重复`).
    pub const fn is_card_chip(self) -> bool {
        matches!(self, Self::Estimate | Self::Repeat)
    }

    /// The field before (`backwards`) or after this one among `fields`; `None` past either end
    /// or when `fields` does not hold this field.
    pub fn neighbour(self, fields: &[Self], backwards: bool) -> Option<Self> {
        let idx = fields.iter().position(|field| *field == self)?;
        if backwards {
            idx.checked_sub(1).map(|prev| fields[prev])
        } else {
            fields.get(idx + 1).copied()
        }
    }
}

/// A row created from the keyboard (`Return`, `Shift+Return`, `Ctrl+N`) that has not been named
/// yet. SQLite holds it under a placeholder title while its in-place title editor starts empty.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineNewRow {
    /// Identifier of the never-named task.
    pub task_id: Uuid,
    /// Task to select again when the row is removed by an empty commit or `Escape`.
    pub restore_selection: Option<Uuid>,
    /// Undo step of the bare creation. It is recorded only once the row is kept, so creating and
    /// naming a row is a single step and removing an unnamed row leaves the undo stack alone.
    pub created: Option<UndoEntry>,
}

/// What `Tab` / `Shift+Tab` did to the field that held keyboard input, reported by
/// [`InlineOutlineState::leave_active_field`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineFieldLeave {
    /// The field closed; persist `commits` (and any queued planned commits) before entering its
    /// neighbour.
    Left { commits: Vec<InlineEditCommit> },
    /// The field's draft does not parse; it stays open showing its hint.
    Blocked,
    /// The empty title of a never-named new row was committed: the row is to be removed.
    AbandonedNewRow,
}

/// Keyboard state of a `时长` / `重复` chip, whose popover the row renderer hosts itself.
#[derive(Debug, Clone, PartialEq, Eq)]
struct InlineCardChipSession {
    task_id: Uuid,
    field: InlineField,
    /// Requests keyboard focus on the chip the next time it is rendered.
    focus_requested: bool,
    /// `Space` / `Enter` on the focused chip opened its popover as an anchored overlay.
    expanded: bool,
    /// Guards against outside-click dismissal on the pass the overlay opens.
    just_expanded: bool,
}

/// Typed planned-date commit emitted by the inline `计划` chip popover (`OPT-17`).
///
/// Queued on [`InlineOutlineState::pending_planned_commits`] and drained via
/// [`InlineOutlineState::take_planned_commits`] so existing [`InlineEditCommit`] consumers
/// compile without breaking while integration wires `planned_at` persistence in one step.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlinePlannedCommit {
    pub task_id: Uuid,
    pub planned_at: Option<FloatingLocalDateTime>,
}

/// Typed mutation emitted by inline outline editing for `FoveaApp` to persist and record in Undo.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InlineEditCommit {
    /// Committed non-empty task title change.
    Title { task_id: Uuid, title: String },
    /// Committed multiline task note change (empty string clears the note).
    Note { task_id: Uuid, note: String },
    /// Assigned task to a project (`Some(id)`) or returned it to Inbox (`None`).
    Project {
        task_id: Uuid,
        project_id: Option<Uuid>,
    },
    /// Toggled attachment of an existing tag on `task_id`.
    ToggleTag { task_id: Uuid, tag_id: Uuid },
    /// Created a brand-new tag named `name` and attached it to `task_id`.
    CreateAndAttachTag { task_id: Uuid, name: String },
    /// Updated or cleared `task.due_at`.
    DueAt {
        task_id: Uuid,
        due_at: Option<FloatingLocalDateTime>,
    },
    /// Updated or cleared `task.defer_at`.
    DeferAt {
        task_id: Uuid,
        defer_at: Option<FloatingLocalDateTime>,
    },
}

impl InlineEditCommit {
    /// Returns the target task UUID affected by this commit.
    pub const fn task_id(&self) -> Uuid {
        match self {
            Self::Title { task_id, .. }
            | Self::Note { task_id, .. }
            | Self::Project { task_id, .. }
            | Self::ToggleTag { task_id, .. }
            | Self::CreateAndAttachTag { task_id, .. }
            | Self::DueAt { task_id, .. }
            | Self::DeferAt { task_id, .. } => *task_id,
        }
    }
}

/// Active in-place title editing draft for a single task row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineTitleSession {
    /// Identifier of the task being renamed in-place.
    pub task_id: Uuid,
    /// Persisted title captured when editing started (used for no-op detection and empty fallback).
    pub original_title: String,
    /// Live editable title buffer bound to the inline `TextInput`.
    pub draft: String,
    /// Requests automatic keyboard focus on the next frame.
    pub focus_requested: bool,
    /// True once the inline `TextInput` has held keyboard focus, enabling clean blur-to-commit.
    pub was_focused: bool,
}

impl InlineTitleSession {
    /// Creates a new in-place title session pre-filled with `original_title` and marked to focus.
    pub fn new(task_id: Uuid, original_title: impl Into<String>) -> Self {
        let original = original_title.into();
        Self {
            task_id,
            draft: original.clone(),
            original_title: original,
            focus_requested: true,
            was_focused: false,
        }
    }

    /// Evaluates whether the current draft produces a valid title change.
    ///
    /// - Leading/trailing whitespace is trimmed.
    /// - Pure-whitespace or empty drafts safely revert (return `None`) so tasks never lose their
    ///   title or trigger empty-title errors.
    /// - Unchanged trimmed titles also return `None`.
    pub fn commit_if_changed(&self) -> Option<InlineEditCommit> {
        let trimmed = self.draft.trim();
        if trimmed.is_empty() || trimmed == self.original_title {
            None
        } else {
            Some(InlineEditCommit::Title {
                task_id: self.task_id,
                title: trimmed.to_string(),
            })
        }
    }

    /// Returns `true` when the trimmed draft is non-empty and differs from [`Self::original_title`].
    pub fn is_dirty(&self) -> bool {
        let trimmed = self.draft.trim();
        !trimmed.is_empty() && trimmed != self.original_title
    }
}

/// Active in-place multiline note expansion and editing draft for a single task row.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineNoteSession {
    /// Identifier of the task whose note is expanded inline.
    pub task_id: Uuid,
    /// Normalized persisted note captured when editing started.
    pub original_note: String,
    /// Live multiline draft bound to the expanded inline `Textarea`.
    pub draft: String,
    /// Requests automatic keyboard focus on the next frame.
    pub focus_requested: bool,
    /// True while the inline `Textarea` held focus on the previous frame.
    pub was_focused: bool,
}

impl InlineNoteSession {
    /// Creates a new in-place note editing session initialized from `original_note`.
    pub fn new(task_id: Uuid, original_note: Option<&str>) -> Self {
        let original = normalize_note_text(original_note.unwrap_or_default());
        Self {
            task_id,
            draft: original.clone(),
            original_note: original,
            focus_requested: true,
            was_focused: false,
        }
    }

    /// Evaluates whether the current multiline note draft differs from [`Self::original_note`].
    pub fn commit_if_changed(&self) -> Option<InlineEditCommit> {
        let normalized = normalize_note_text(&self.draft);
        if normalized == self.original_note {
            None
        } else {
            Some(InlineEditCommit::Note {
                task_id: self.task_id,
                note: normalized,
            })
        }
    }

    /// Returns `true` when the normalized draft differs from [`Self::original_note`].
    pub fn is_dirty(&self) -> bool {
        normalize_note_text(&self.draft) != self.original_note
    }
}

/// Active anchored metadata chip popover session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct InlineChipPopoverSession {
    /// Identifier of the task whose metadata chip popover is open.
    pub task_id: Uuid,
    /// Which metadata picker is currently open.
    pub kind: InlineChipKind,
    /// Search/filter draft for Project and Tags popovers.
    pub filter_query: String,
    /// Editable date/time text draft for DueDate and DeferDate popovers.
    pub schedule_text: String,
    /// Optional inline validation error displayed under the schedule text input.
    pub schedule_error: Option<String>,
    /// Requests focus for the popover's primary text input on first appearance.
    pub focus_requested: bool,
    /// True while a text input inside this popover held focus on the previous frame.
    pub input_was_focused: bool,
    /// True when opened via [`InlineOutlineState::open_chip_popover`] or keyboard activation
    /// rather than a pointer click on the chip trigger (rendered via anchored overlay).
    pub opened_programmatically: bool,
    /// Guards against same-frame outside-click dismissal on the exact frame a programmatic
    /// popover opens.
    just_opened: bool,
}

impl InlineChipPopoverSession {
    /// Creates a fresh popover session for `(task_id, kind)`.
    pub fn new(
        task_id: Uuid,
        kind: InlineChipKind,
        current_schedule: Option<&FloatingLocalDateTime>,
        opened_programmatically: bool,
    ) -> Self {
        let schedule_text = match kind {
            InlineChipKind::DueDate | InlineChipKind::PlannedDate | InlineChipKind::DeferDate => {
                current_schedule
                    .map(format_inspector_schedule)
                    .unwrap_or_default()
            }
            InlineChipKind::Project | InlineChipKind::Tags => String::new(),
        };
        Self {
            task_id,
            kind,
            filter_query: String::new(),
            schedule_text,
            schedule_error: None,
            focus_requested: true,
            input_was_focused: false,
            opened_programmatically,
            just_opened: opened_programmatically,
        }
    }

    /// Returns `true` when a text input inside this popover is focused or awaiting initial focus.
    pub const fn has_focused_text_input(&self) -> bool {
        self.input_was_focused || self.focus_requested
    }
}

/// Unified Fluid Outline inline editing state machine (`OPT-05`).
///
/// Invariants:
/// - At most one inline text draft session (`title_session` **or** `note_session`) is active at
///   any time. Starting a new text session losslessly flushes any prior dirty draft first.
/// - At most one anchored metadata chip popover (`popover`) is open at any time.
#[derive(Debug, Clone, Default)]
pub struct InlineOutlineState {
    title_session: Option<InlineTitleSession>,
    note_session: Option<InlineNoteSession>,
    popover: Option<InlineChipPopoverSession>,
    close_native_popover_requested: bool,
    /// Pending inline planned-date commits (`OPT-17`), drained via [`Self::take_planned_commits`].
    pub pending_planned_commits: Vec<InlinePlannedCommit>,
    /// Never-named row created from the keyboard, until it is named, kept or removed.
    new_row: Option<InlineNewRow>,
    /// The never-named row's empty title was committed with `Enter` / `Tab`, or cancelled with
    /// `Escape`: the owner removes the row.
    new_row_abandoned: bool,
    /// Keyboard state of the `时长` / `重复` chip that `Tab` stopped on.
    card_chip: Option<InlineCardChipSession>,
    /// A `时长` / `重复` popover opened with the pointer is showing.
    card_popover_open: bool,
    /// `Tab` stepped past either end of the row: the static title drops keyboard focus so plain
    /// keys reach the selected row again.
    release_focus_requested: bool,
    /// Default times added to date-only input in the schedule chip popovers (factory defaults
    /// until the host calls [`Self::set_default_times`]).
    default_times: DefaultTimes,
}

impl InlineOutlineState {
    /// Creates an idle [`InlineOutlineState`] with no active editors or popovers.
    pub fn new() -> Self {
        Self::default()
    }

    /// Starts naming `row`, a task just created from the keyboard: its title opens in place with
    /// an empty draft, after flushing any other active text draft and closing any chip popover.
    pub fn begin_new_row_title_edit(&mut self, row: InlineNewRow) -> Vec<InlineEditCommit> {
        let commits = self.flush_pending_edits();
        self.card_chip = None;
        self.new_row_abandoned = false;
        self.title_session = Some(InlineTitleSession::new(row.task_id, String::new()));
        self.new_row = Some(row);
        commits
    }

    /// Borrows the never-named new row, if one is waiting for its title.
    pub fn new_row(&self) -> Option<&InlineNewRow> {
        self.new_row.as_ref()
    }

    /// Returns `true` while `task_id` is the never-named new row.
    pub fn is_new_row(&self, task_id: Uuid) -> bool {
        self.new_row.as_ref().is_some_and(|r| r.task_id == task_id)
    }

    /// Returns `true` once the never-named row's empty title was committed or cancelled, which
    /// asks the owner to remove the row.
    pub fn new_row_abandoned(&self) -> bool {
        self.new_row.is_some() && self.new_row_abandoned
    }

    /// Stops tracking the never-named new row because it was named, kept or removed.
    pub fn take_new_row(&mut self) -> Option<InlineNewRow> {
        self.new_row_abandoned = false;
        self.new_row.take()
    }

    fn mark_new_row_abandoned(&mut self, task_id: Uuid) {
        if self.is_new_row(task_id) {
            self.new_row_abandoned = true;
        }
    }

    /// Sets the default times that the due / planned / defer chip popovers add to date-only
    /// input (typed dates, calendar picks, and quick offsets on an empty field).
    pub fn set_default_times(&mut self, default_times: DefaultTimes) {
        self.default_times = default_times;
    }

    /// Returns the default times currently applied to date-only input in chip popovers.
    pub const fn default_times(&self) -> DefaultTimes {
        self.default_times
    }

    /// Drains all pending inline planned-date commits queued during [`render_inline_meta_chips`]
    /// (`OPT-17`).
    pub fn take_planned_commits(&mut self) -> Vec<InlinePlannedCommit> {
        std::mem::take(&mut self.pending_planned_commits)
    }

    /// Starts in-place title editing for `task_id`, flushing any other active text draft and
    /// closing any open chip popover first.
    ///
    /// Calling this again for the already-active title session preserves the user's draft and
    /// re-requests keyboard focus without losing typed characters.
    pub fn begin_title_edit(
        &mut self,
        task_id: Uuid,
        current_title: impl Into<String>,
    ) -> Vec<InlineEditCommit> {
        if let Some(existing) = &mut self.title_session
            && existing.task_id == task_id
        {
            existing.focus_requested = true;
            self.close_chip_popover();
            return Vec::new();
        }
        let commits = self.flush_pending_edits();
        self.card_chip = None;
        // A never-named new row keeps its placeholder out of the editor.
        let initial = if self.is_new_row(task_id) {
            String::new()
        } else {
            current_title.into()
        };
        self.title_session = Some(InlineTitleSession::new(task_id, initial));
        commits
    }

    /// Handles the `F2` keyboard shortcut on the currently selected task by entering in-place
    /// title editing (no-op if already editing that task's title).
    pub fn handle_f2_shortcut(
        &mut self,
        task_id: Uuid,
        current_title: impl Into<String>,
    ) -> Vec<InlineEditCommit> {
        self.begin_title_edit(task_id, current_title)
    }

    /// Starts in-place multiline note editing for `task_id`, flushing any other active text draft
    /// and closing any open chip popover first.
    pub fn begin_note_edit(
        &mut self,
        task_id: Uuid,
        current_note: Option<&str>,
    ) -> Vec<InlineEditCommit> {
        if let Some(existing) = &mut self.note_session
            && existing.task_id == task_id
        {
            existing.focus_requested = true;
            self.close_chip_popover();
            return Vec::new();
        }
        let commits = self.flush_pending_edits();
        self.card_chip = None;
        self.note_session = Some(InlineNoteSession::new(task_id, current_note));
        commits
    }

    /// Opens the anchored metadata chip popover `(task_id, kind)` programmatically (e.g. via
    /// keyboard activation or tests), flushing any active title/note draft first so no edits are
    /// lost.
    pub fn open_chip_popover(
        &mut self,
        task_id: Uuid,
        kind: InlineChipKind,
        current_schedule: Option<&FloatingLocalDateTime>,
    ) -> Vec<InlineEditCommit> {
        let commits = self.flush_text_editors();
        if let Some(existing) = &self.popover
            && existing.task_id == task_id
            && existing.kind == kind
        {
            return commits;
        }
        if self.popover.is_some() {
            self.close_native_popover_requested = true;
        }
        self.card_chip = None;
        self.popover = Some(InlineChipPopoverSession::new(
            task_id,
            kind,
            current_schedule,
            true,
        ));
        commits
    }

    /// Closes any currently open metadata chip popover.
    pub fn close_chip_popover(&mut self) {
        if self.popover.take().is_some() {
            self.close_native_popover_requested = true;
        }
    }

    /// Cancels the active title editing session without emitting a commit.
    /// Returns `true` if a title session was cancelled.
    pub fn cancel_title_edit(&mut self) -> bool {
        self.title_session.take().is_some()
    }

    /// Cancels the active note editing session without emitting a commit.
    /// Returns `true` if a note session was cancelled.
    pub fn cancel_note_edit(&mut self) -> bool {
        self.note_session.take().is_some()
    }

    /// Cancels whichever inline editor or popover is currently active (popover first, then title,
    /// then note). Returns `true` if anything was cancelled.
    pub fn cancel_active_edit(&mut self) -> bool {
        if self.card_chip.as_ref().is_some_and(|chip| chip.expanded) {
            self.card_chip = None;
            return true;
        }
        if self.popover.is_some() {
            self.close_chip_popover();
            return true;
        }
        if let Some(task_id) = self.title_session.as_ref().map(|s| s.task_id) {
            self.cancel_title_edit();
            // Cancelling the title of a never-named new row gives the row up.
            self.mark_new_row_abandoned(task_id);
            return true;
        }
        self.cancel_note_edit()
    }

    /// Commits and closes the active title editing session if present.
    ///
    /// Empty or whitespace-only drafts safely revert (close session and return `None`).
    pub fn commit_title_edit(&mut self) -> Option<InlineEditCommit> {
        let session = self.title_session.take()?;
        session.commit_if_changed()
    }

    /// Commits and closes the active note editing session if present.
    pub fn commit_note_edit(&mut self) -> Option<InlineEditCommit> {
        let session = self.note_session.take()?;
        session.commit_if_changed()
    }

    /// Losslessly flushes only active text editors (title/note) without closing a chip popover.
    pub fn flush_text_editors(&mut self) -> Vec<InlineEditCommit> {
        let mut commits = Vec::new();
        if let Some(commit) = self.commit_title_edit() {
            commits.push(commit);
        }
        if let Some(commit) = self.commit_note_edit() {
            commits.push(commit);
        }
        commits
    }

    /// Losslessly flushes all pending unsaved inline drafts (title and/or note) and closes any
    /// open metadata popover.
    ///
    /// `FoveaApp` should call this before changing selected task, switching views, starting a
    /// drag, invoking global Undo/Redo, or closing the window so zero keystrokes are ever lost.
    pub fn flush_pending_edits(&mut self) -> Vec<InlineEditCommit> {
        let commits = self.flush_text_editors();
        self.close_chip_popover();
        commits
    }

    /// Convenience helper for task selection changes: if the active inline editor or popover
    /// targets a task different from `next_selected_task_id`, flushes pending edits and closes the
    /// old task's session.
    pub fn flush_if_task_changed(
        &mut self,
        next_selected_task_id: Option<Uuid>,
    ) -> Vec<InlineEditCommit> {
        let active_task = self
            .title_session
            .as_ref()
            .map(|s| s.task_id)
            .or_else(|| self.note_session.as_ref().map(|s| s.task_id))
            .or_else(|| self.popover.as_ref().map(|p| p.task_id));
        if active_task.is_some() && active_task != next_selected_task_id {
            self.flush_pending_edits()
        } else {
            Vec::new()
        }
    }

    /// Returns `true` when any inline text editor (in-place title `TextInput`, expanded multiline
    /// note `Textarea`, or a focused search/date `TextInput` inside an open chip popover) is
    /// actively capturing text input.
    ///
    /// Global shortcut dispatchers should check this to avoid hijacking `Ctrl+Z`, `Ctrl+Y`,
    /// `Delete`, or single-key shortcuts while the user is typing inline.
    pub fn has_active_text_editor(&self) -> bool {
        self.title_session.is_some()
            || self.note_session.is_some()
            || self
                .popover
                .as_ref()
                .is_some_and(InlineChipPopoverSession::has_focused_text_input)
    }

    /// Returns `true` when any metadata chip popover is currently open, including a `时长` /
    /// `重复` popover opened from the keyboard.
    pub fn has_open_popover(&self) -> bool {
        self.popover.is_some() || self.card_chip.as_ref().is_some_and(|chip| chip.expanded)
    }

    /// Returns `true` when any inline title editor, note editor, or chip popover is active.
    pub fn is_active(&self) -> bool {
        self.title_session.is_some() || self.note_session.is_some() || self.has_open_popover()
    }

    /// Returns `true` while a `时长` / `重复` popover of the selected row shows, however it was
    /// opened. The row renderer reports pointer-opened ones with [`Self::set_card_popover_open`].
    pub fn card_popover_open(&self) -> bool {
        self.card_popover_open || self.card_chip.as_ref().is_some_and(|chip| chip.expanded)
    }

    /// Records whether a pointer-opened `时长` / `重复` popover of the selected row is showing.
    pub fn set_card_popover_open(&mut self, open: bool) {
        self.card_popover_open = open;
    }

    /// Returns the task whose `时长` / `重复` chip holds keyboard state, if any.
    pub fn card_chip_task(&self) -> Option<Uuid> {
        self.card_chip.as_ref().map(|chip| chip.task_id)
    }

    /// Returns `true` while `Tab` rests on the `field` chip of `task_id` or the keyboard has its
    /// popover open, so the row renderer can outline the chip: CPUI shows no focus ring for
    /// focus that was moved programmatically.
    pub fn holds_card_chip(&self, task_id: Uuid, field: InlineField) -> bool {
        self.card_chip
            .as_ref()
            .is_some_and(|chip| chip.task_id == task_id && chip.field == field)
    }

    /// Drops the keyboard state of a `时长` / `重复` chip (its row lost the selection).
    pub fn close_card_chip(&mut self) {
        self.card_chip = None;
    }

    /// The inline field of `task_id` that takes keyboard input right now, which `Tab` steps away
    /// from. A `时长` / `重复` chip counts while it is focused, not while its popover is open:
    /// that popover is a form of its own, in which `Tab` moves between its controls.
    pub fn active_field(&self, task_id: Uuid) -> Option<InlineField> {
        if self.is_editing_title(task_id) {
            return Some(InlineField::Title);
        }
        if self.is_editing_note(task_id) {
            return Some(InlineField::Note);
        }
        if let Some(kind) = self.active_chip(task_id) {
            return Some(InlineField::from_chip(kind));
        }
        self.card_chip
            .as_ref()
            .filter(|chip| chip.task_id == task_id && !chip.expanded)
            .map(|chip| chip.field)
    }

    /// Commits the field of `item` that holds keyboard input and closes it, for `Tab` /
    /// `Shift+Tab`. Returns `None` when no inline field of `item` is active.
    ///
    /// A title or note commits like `Enter` / `Ctrl+Enter`. A date popover commits its text when
    /// it was edited, and stays open showing its hint when the text does not parse. Project and
    /// tag popovers apply every choice at once, so they just close.
    pub fn leave_active_field(
        &mut self,
        item: &TaskItemView,
        ctx: &InlineEditContext<'_>,
    ) -> Option<InlineFieldLeave> {
        let task_id = item.task.id;
        let field = self.active_field(task_id)?;
        let mut commits = Vec::new();
        match field {
            InlineField::Title => match self.commit_title_edit() {
                Some(commit) => commits.push(commit),
                None if self.is_new_row(task_id) => {
                    self.new_row_abandoned = true;
                    return Some(InlineFieldLeave::AbandonedNewRow);
                }
                None => {}
            },
            InlineField::Note => commits.extend(self.commit_note_edit()),
            InlineField::Project | InlineField::Tags => self.close_popover_session(),
            InlineField::DueDate | InlineField::DeferDate | InlineField::PlannedDate => {
                let current = match field {
                    InlineField::DueDate => item.task.due_at.as_ref(),
                    InlineField::DeferDate => item.task.defer_at.as_ref(),
                    _ => item.task.planned_at.as_ref(),
                };
                let opened_text = current.map(format_inspector_schedule).unwrap_or_default();
                let default_times = self.default_times;
                let session = self.popover.as_mut()?;
                if session.schedule_text.trim() != opened_text.trim() {
                    let parsed = match field {
                        InlineField::DueDate => ctx.parse_schedule(
                            &session.schedule_text,
                            ScheduleKind::Due,
                            default_times,
                        ),
                        InlineField::DeferDate => ctx.parse_schedule(
                            &session.schedule_text,
                            ScheduleKind::Defer,
                            default_times,
                        ),
                        _ => parse_planned_schedule_input_at(
                            &session.schedule_text,
                            ctx.now_local,
                            default_times,
                        ),
                    };
                    let value = match parsed {
                        Ok(value) => value,
                        Err(msg) => {
                            session.schedule_error = Some(msg);
                            session.focus_requested = true;
                            return Some(InlineFieldLeave::Blocked);
                        }
                    };
                    if value.as_ref() != current {
                        match field {
                            InlineField::DueDate => commits.push(InlineEditCommit::DueAt {
                                task_id,
                                due_at: value,
                            }),
                            InlineField::DeferDate => commits.push(InlineEditCommit::DeferAt {
                                task_id,
                                defer_at: value,
                            }),
                            _ => self.pending_planned_commits.push(InlinePlannedCommit {
                                task_id,
                                planned_at: value,
                            }),
                        }
                    }
                }
                self.close_popover_session();
            }
            InlineField::Estimate | InlineField::Repeat => self.card_chip = None,
        }
        Some(InlineFieldLeave::Left { commits })
    }

    /// Moves keyboard input to `field` of `item` (`Tab` / `Shift+Tab`): the title or note opens
    /// in place, a Row 2 chip opens its popover with the text input focused, and a `时长` /
    /// `重复` chip takes keyboard focus. Call after persisting what
    /// [`Self::leave_active_field`] returned, since saving flushes clean text sessions.
    pub fn enter_field(&mut self, item: &TaskItemView, field: InlineField) {
        let task_id = item.task.id;
        self.card_chip = None;
        match field {
            InlineField::Title => {
                let _ = self.begin_title_edit(task_id, item.task.title.clone());
            }
            InlineField::Note => {
                let _ = self.begin_note_edit(task_id, item.task.note.as_deref());
            }
            InlineField::Estimate | InlineField::Repeat => {
                self.card_chip = Some(InlineCardChipSession {
                    task_id,
                    field,
                    focus_requested: true,
                    expanded: false,
                    just_expanded: false,
                });
            }
            InlineField::Project
            | InlineField::Tags
            | InlineField::DueDate
            | InlineField::DeferDate
            | InlineField::PlannedDate => {
                let Some(kind) = field.chip_kind() else {
                    return;
                };
                let current = match kind {
                    InlineChipKind::DueDate => item.task.due_at.as_ref(),
                    InlineChipKind::DeferDate => item.task.defer_at.as_ref(),
                    InlineChipKind::PlannedDate => item.task.planned_at.as_ref(),
                    InlineChipKind::Project | InlineChipKind::Tags => None,
                };
                self.popover = Some(InlineChipPopoverSession::new(task_id, kind, current, true));
            }
        }
    }

    /// Asks the selected row's static title to drop keyboard focus on the next pass, after `Tab`
    /// stepped past either end of the row. CPUI moved focus to whatever widget follows in its own
    /// order; a button there would swallow `Space` / `Return` meant for the row.
    pub fn request_focus_release(&mut self) {
        self.release_focus_requested = true;
    }

    /// Drops a focus release the row did not consume (it was not rendered), so it cannot take
    /// focus away later. Call once per pass before handling `Tab`.
    pub fn expire_focus_release(&mut self) {
        self.release_focus_requested = false;
    }

    /// Takes a pending focus release for a selected row that shows no in-place title slot (a row
    /// lingering in the clean-up grace buffer); the caller focuses the row card instead.
    pub fn take_focus_release(&mut self) -> bool {
        std::mem::take(&mut self.release_focus_requested)
    }

    /// Closes the chip popover, asking a native popover to close only when one is showing.
    fn close_popover_session(&mut self) {
        if let Some(session) = self.popover.take()
            && !session.opened_programmatically
        {
            self.close_native_popover_requested = true;
        }
    }

    /// Keeps the keyboard state of a `时长` / `重复` chip in step with its `trigger`, for the row
    /// renderer that hosts the chip's popover. `native_open` tells whether the pointer-opened
    /// popover of the chip is showing.
    ///
    /// - A chip `Tab` stopped on takes keyboard focus here.
    /// - `Space` / `Enter` on the focused chip toggle its popover as an anchored overlay, which
    ///   [`render_card_chip_overlay`] draws while this returns `true`.
    /// - The state ends once focus leaves a chip whose overlay is closed, or once the pointer
    ///   opens the chip's own popover, in which CPUI's focus traversal applies as before.
    pub fn sync_card_chip(
        &mut self,
        ui: &mut Ui<'_>,
        trigger: &Response,
        task_id: Uuid,
        field: InlineField,
        native_open: bool,
    ) -> bool {
        let activated = !native_open
            && (ui.key_pressed_on(trigger, Key::Space) || ui.key_pressed_on(trigger, Key::Enter));
        let tracked = self
            .card_chip
            .as_ref()
            .is_some_and(|chip| chip.task_id == task_id && chip.field == field);
        if !tracked {
            if !activated {
                return false;
            }
            // The chip was reached with CPUI's own focus traversal and then activated.
            self.card_chip = Some(InlineCardChipSession {
                task_id,
                field,
                focus_requested: false,
                expanded: true,
                just_expanded: true,
            });
            return true;
        }
        let Some(chip) = self.card_chip.as_mut() else {
            return false;
        };
        if std::mem::take(&mut chip.focus_requested) {
            ui.focus(trigger);
        } else if activated {
            chip.expanded = !chip.expanded;
            chip.just_expanded = chip.expanded;
        } else if native_open || (!chip.expanded && !trigger.focused()) {
            // The pointer opened the chip's own popover, or focus moved elsewhere.
            self.card_chip = None;
            return false;
        }
        chip.expanded
    }

    /// Returns `true` if `task_id` is currently in in-place title edit mode.
    pub fn is_editing_title(&self, task_id: Uuid) -> bool {
        self.title_session
            .as_ref()
            .is_some_and(|s| s.task_id == task_id)
    }

    /// Returns `true` if `task_id` currently has its inline multiline note editor expanded.
    pub fn is_editing_note(&self, task_id: Uuid) -> bool {
        self.note_session
            .as_ref()
            .is_some_and(|s| s.task_id == task_id)
    }

    /// Returns the open [`InlineChipKind`] for `task_id`, if any.
    pub fn active_chip(&self, task_id: Uuid) -> Option<InlineChipKind> {
        self.popover
            .as_ref()
            .filter(|p| p.task_id == task_id)
            .map(|p| p.kind)
    }

    /// Borrows the active title editing session, if any.
    pub fn title_session(&self) -> Option<&InlineTitleSession> {
        self.title_session.as_ref()
    }

    /// Mutably borrows the active title editing session, if any.
    pub fn title_session_mut(&mut self) -> Option<&mut InlineTitleSession> {
        self.title_session.as_mut()
    }

    /// Borrows the active note editing session, if any.
    pub fn note_session(&self) -> Option<&InlineNoteSession> {
        self.note_session.as_ref()
    }

    /// Mutably borrows the active note editing session, if any.
    pub fn note_session_mut(&mut self) -> Option<&mut InlineNoteSession> {
        self.note_session.as_mut()
    }

    /// Borrows the active chip popover session, if any.
    pub fn popover_session(&self) -> Option<&InlineChipPopoverSession> {
        self.popover.as_ref()
    }

    /// Mutably borrows the active chip popover session, if any.
    pub fn popover_session_mut(&mut self) -> Option<&mut InlineChipPopoverSession> {
        self.popover.as_mut()
    }

    /// Clears transient per-frame focus flags (useful when the edited row is scrolled out of the
    /// virtualized list viewport).
    pub fn clear_focus_flags(&mut self) {
        if let Some(session) = &mut self.title_session {
            session.was_focused = false;
        }
        if let Some(session) = &mut self.note_session {
            session.was_focused = false;
        }
        if let Some(pop) = &mut self.popover {
            pop.input_was_focused = false;
        }
        self.card_popover_open = false;
    }

    /// Resets all inline editing state without emitting commits. A never-named new row stays
    /// tracked until its owner names, keeps or removes it.
    pub fn reset(&mut self) {
        self.title_session = None;
        self.note_session = None;
        self.close_chip_popover();
        self.card_chip = None;
        self.card_popover_open = false;
        self.release_focus_requested = false;
    }

    fn sync_native_popover_open(
        &mut self,
        task_id: Uuid,
        kind: InlineChipKind,
        current_schedule: Option<&FloatingLocalDateTime>,
    ) -> Vec<InlineEditCommit> {
        let already_same = self
            .popover
            .as_ref()
            .is_some_and(|p| p.task_id == task_id && p.kind == kind && !p.opened_programmatically);
        if already_same {
            return Vec::new();
        }
        let commits = self.flush_text_editors();
        self.popover = Some(InlineChipPopoverSession::new(
            task_id,
            kind,
            current_schedule,
            false,
        ));
        commits
    }
}

// ---------------------------------------------------------------------------
// 3. Pure Filtering, Normalization & Date/Time Helpers
// ---------------------------------------------------------------------------

/// Normalizes a multiline note string: whitespace-only notes collapse to `""`, while non-empty
/// notes preserve their multiline formatting verbatim.
pub fn normalize_note_text(raw: &str) -> String {
    if raw.trim().is_empty() {
        String::new()
    } else {
        raw.to_string()
    }
}

/// Applies a time-of-day preset `(hour, minute)` to `current`, preserving its calendar date when
/// already set or falling back to `today` when no date is assigned yet.
pub fn apply_time_preset(
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    hour: u32,
    minute: u32,
) -> Result<FloatingLocalDateTime, String> {
    let base_date = current.map(FloatingLocalDateTime::date).unwrap_or(today);
    FloatingLocalDateTime::from_date_and_time(base_date, hour, minute)
        .map_err(|err| format!("时间预设无效：{err}"))
}

/// Filters active projects (plus `current_project_id` even if non-active so the existing
/// assignment stays visible with `✓`) by a case-insensitive substring `query`.
pub fn filter_active_projects<'a>(
    projects: &'a [ProjectSummary],
    current_project_id: Option<Uuid>,
    query: &str,
) -> Vec<&'a ProjectSummary> {
    let needle = query.trim().to_lowercase();
    projects
        .iter()
        .filter(|summary| {
            let visible_status = summary.project.status == ProjectStatus::Active
                || Some(summary.project.id) == current_project_id;
            visible_status
                && (needle.is_empty() || summary.project.title.to_lowercase().contains(&needle))
        })
        .collect()
}

/// Returns whether the special `收件箱（无所属项目）` row matches `query`.
pub fn inbox_project_option_matches(query: &str) -> bool {
    let needle = query.trim().to_lowercase();
    needle.is_empty()
        || "收件箱（无所属项目）".contains(&needle)
        || "无项目".contains(&needle)
        || "inbox".contains(&needle)
}

/// Filters available tags by case-insensitive substring `query`.
pub fn filter_tags<'a>(tags: &'a [TagSummary], query: &str) -> Vec<&'a TagSummary> {
    let needle = query.trim().to_lowercase();
    tags.iter()
        .filter(|summary| needle.is_empty() || summary.tag.title.to_lowercase().contains(&needle))
        .collect()
}

/// Returns `Some(trimmed_name)` when `query` is non-empty and does not match any existing tag's
/// title (case-insensitive), indicating the Tags popover should offer `+ 新建并绑定标签「...」`.
pub fn should_offer_create_tag(tags: &[TagSummary], query: &str) -> Option<String> {
    let trimmed = query.trim();
    if trimmed.is_empty() {
        return None;
    }
    let exact_exists = tags
        .iter()
        .any(|summary| summary.tag.title.trim().eq_ignore_ascii_case(trimmed));
    (!exact_exists).then(|| trimmed.to_string())
}

fn is_ctrl_or_cmd_enter(input: &Input) -> bool {
    let shortcut_match = input
        .shortcuts
        .iter()
        .any(|s| s.key == KeyCode::Named(Key::Enter) && (s.mods.ctrl || s.mods.cmd) && !s.mods.alt);
    let key_match = input.command && input.keys.contains(&Key::Enter);
    shortcut_match || key_match
}

fn is_escape_pressed(ui: &Ui<'_>) -> bool {
    ui.input().keys.contains(&Key::Escape)
        || ui
            .input()
            .shortcuts
            .iter()
            .any(|s| s.key == KeyCode::Named(Key::Escape))
}

fn is_f2_pressed(ui: &Ui<'_>) -> bool {
    ui.input().keys.contains(&Key::F2)
        || ui.input().shortcuts.iter().any(|s| {
            s.key == KeyCode::Named(Key::F2)
                && !s.mods.ctrl
                && !s.mods.cmd
                && !s.mods.alt
                && !s.mods.shift
        })
}

// ---------------------------------------------------------------------------
// 4. Context & Render Result Contracts
// ---------------------------------------------------------------------------

/// Read-only in-memory context passed to inline metadata chip pickers (zero SQLite I/O).
pub struct InlineEditContext<'a> {
    /// Cached project summaries for the inline Project selector.
    pub projects: &'a [ProjectSummary],
    /// Cached tag summaries for the inline Tags picker.
    pub tags: &'a [TagSummary],
    /// Current local wall-clock timestamp used for urgency, compact formatting, and quick offsets.
    pub now_local: NaiveDateTime,
    /// Due-soon highlight threshold in days (`settings.due_soon_days`, default `2`).
    pub due_soon_days: u32,
    /// Whether a list drag-and-drop operation is currently active (suppresses accidental clicks).
    pub drag_active: bool,
    /// Optional custom date parser callback (e.g. `OPT-06` natural-language parser).
    /// When `None`, the built-in parser fills date-only input with the configured default
    /// times of [`InlineOutlineState`].
    pub schedule_parser: Option<&'a ScheduleParserFn>,
}

impl<'a> InlineEditContext<'a> {
    /// Creates an [`InlineEditContext`] using the default schedule parser and `drag_active = false`.
    pub fn new(
        projects: &'a [ProjectSummary],
        tags: &'a [TagSummary],
        now_local: NaiveDateTime,
        due_soon_days: u32,
    ) -> Self {
        Self {
            projects,
            tags,
            now_local,
            due_soon_days,
            drag_active: false,
            schedule_parser: None,
        }
    }

    /// Sets whether a drag-and-drop operation is currently active.
    pub const fn with_drag_active(mut self, drag_active: bool) -> Self {
        self.drag_active = drag_active;
        self
    }

    /// Attaches a custom schedule parser callback (for `OPT-06` natural-language dates).
    pub fn with_schedule_parser(mut self, parser: &'a ScheduleParserFn) -> Self {
        self.schedule_parser = Some(parser);
        self
    }

    fn parse_schedule(
        &self,
        raw: &str,
        kind: ScheduleKind,
        default_times: DefaultTimes,
    ) -> Result<Option<FloatingLocalDateTime>, String> {
        match self.schedule_parser {
            Some(parser) => parser(raw, kind, self.now_local),
            None => parse_schedule_input_with_defaults(raw, kind, self.now_local, default_times),
        }
    }
}

/// Result returned by [`render_inline_title_slot`].
#[derive(Debug)]
pub struct InlineTitleRenderResult {
    /// Commits produced this frame (e.g. title saved or previous draft flushed on entry).
    pub commits: Vec<InlineEditCommit>,
    /// Underlying widget [`Response`] (suitable for drag-drop hit exclusion).
    pub response: Response,
    /// True when the static title received a single click.
    pub clicked: bool,
    /// True when the static title received a double click and entered edit mode.
    pub double_clicked: bool,
    /// True when the task title is currently in inline `TextInput` edit mode after this frame.
    pub editing: bool,
}

/// Result returned by [`render_inline_meta_chips`].
#[derive(Debug)]
pub struct InlineChipsRenderResult {
    /// Commits produced by chip popover interactions (and any flushed text drafts).
    pub commits: Vec<InlineEditCommit>,
    /// True if any metadata chip trigger was clicked this frame.
    pub any_clicked: bool,
    /// Individual chip trigger [`Response`]s for drag-drop exclusion.
    pub responses: Vec<Response>,
}

/// Result returned by [`render_inline_note_slot`].
#[derive(Debug)]
pub struct InlineNoteRenderResult {
    /// Commits produced this frame (note saved or previous draft flushed on entry).
    pub commits: Vec<InlineEditCommit>,
    /// Underlying container or editor [`Response`] for drag-drop hit exclusion.
    pub response: Response,
    /// True when the inline multiline note editor is expanded after this frame.
    pub editing: bool,
}

/// Result returned by [`render_selected_task_inline_card`] and
/// [`render_selected_task_inline_card_with_palette`].
#[derive(Debug)]
pub struct InlineCardRenderResult {
    /// All inline commits produced across title, chips, and note this frame.
    pub commits: Vec<InlineEditCommit>,
    /// Outer blue selected card [`Response`].
    pub card_response: Response,
    /// Row 1 title slot [`Response`].
    pub title_response: Response,
    /// Row 2 metadata chip [`Response`]s.
    pub chip_responses: Vec<Response>,
    /// Row 3 note slot [`Response`].
    pub note_response: Response,
    /// True when the card background or static title was clicked.
    pub card_clicked: bool,
}

// ---------------------------------------------------------------------------
// 5. Embeddable Slot Renderers (Row 1 Title, Row 2 Chips, Row 3 Note)
// ---------------------------------------------------------------------------

/// Renders Row 1's title slot inside a selected task card: either a live in-place `TextInput`
/// (with first-frame autofocus, `Enter`/blur commit, empty-title safety fallback, and `Escape`
/// cancel) or a double-clickable static bold title.
pub fn render_inline_title_slot(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut InlineOutlineState,
    item: &TaskItemView,
    is_closed: bool,
    is_blocked: bool,
) -> InlineTitleRenderResult {
    let task = &item.task;
    let mut commits = Vec::new();

    if state.is_editing_title(task.id) {
        if is_escape_pressed(ui) {
            state.cancel_title_edit();
            state.mark_new_row_abandoned(task.id);
            let resp = render_static_title(ui, palette, &task.title, is_closed, is_blocked);
            return InlineTitleRenderResult {
                commits,
                response: resp,
                clicked: false,
                double_clicked: false,
                editing: false,
            };
        }

        let (resp, submitted, blurred) = ui.key(("inline_title", task.id), |ui| {
            let session = state
                .title_session
                .as_mut()
                .expect("checked is_editing_title");
            let mut input = ui
                .text_input(&mut session.draft)
                .small()
                .placeholder("输入任务标题…")
                .aria_label("行内编辑任务标题")
                .w_fill();
            if session.focus_requested {
                input = input.autofocus();
            }
            let resp = input.response();
            let just_focused = std::mem::take(&mut session.focus_requested);
            if just_focused {
                ui.focus(&resp);
            }
            let focused_now = resp.focused() || just_focused;
            let blurred = session.was_focused && !focused_now;
            session.was_focused = focused_now;
            (resp, resp.submitted(), blurred)
        });

        if submitted || blurred {
            match state.commit_title_edit() {
                Some(commit) => commits.push(commit),
                // `Enter` on the empty title of a never-named new row gives the row up. Losing
                // focus alone does not: the row stays until the selection moves on.
                None if submitted => state.mark_new_row_abandoned(task.id),
                None => {}
            }
            return InlineTitleRenderResult {
                commits,
                response: resp,
                clicked: false,
                double_clicked: false,
                editing: false,
            };
        }

        return InlineTitleRenderResult {
            commits,
            response: resp,
            clicked: false,
            double_clicked: false,
            editing: true,
        };
    }

    let resp = render_static_title(ui, palette, &task.title, is_closed, is_blocked);
    if std::mem::take(&mut state.release_focus_requested) {
        // The static title cannot take keys, so focusing it leaves no widget holding them.
        ui.focus(&resp);
    }
    let double_clicked = resp.double_clicked();
    let clicked = resp.clicked();
    if double_clicked {
        commits.extend(state.begin_title_edit(task.id, task.title.clone()));
    }

    InlineTitleRenderResult {
        commits,
        response: resp,
        clicked,
        double_clicked,
        editing: state.is_editing_title(task.id),
    }
}

fn render_static_title(
    ui: &mut Ui<'_>,
    palette: &Palette,
    title: &str,
    is_closed: bool,
    is_blocked: bool,
) -> Response {
    let title_color = if is_closed {
        palette.selected_placeholder_fg
    } else if is_blocked {
        palette.selected_meta_fg
    } else {
        palette.selected_card_fg
    };
    let (_, resp) = ui
        .row()
        .w_fill()
        .min_w(0)
        .rounded(4)
        .children_with_response(|ui| {
            ui.text(title)
                .text_size(14)
                .font_bold()
                .text_color(title_color)
                .w_fill()
                .truncate();
        });
    ui.tooltip(&resp, "双击或按 F2 原地编辑标题");
    resp
}

/// Renders Row 2's interactive metadata chips (`项目`, `标签`, `截止日期`, `推迟日期`) and their
/// anchored lightweight popovers.
pub fn render_inline_meta_chips(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut InlineOutlineState,
    item: &TaskItemView,
    ctx: &InlineEditContext<'_>,
    urgency: TaskUrgency,
) -> InlineChipsRenderResult {
    let task = &item.task;
    let mut commits = Vec::new();
    let mut responses = Vec::with_capacity(5);
    let mut any_clicked = false;
    let ref_year = ctx.now_local.year();
    let default_times = state.default_times;

    // 1. Project chip + anchored Project popover
    let (proj_label, proj_color, proj_value) = match item.project_title.as_deref() {
        Some(title) => (title, palette.selected_meta_fg, title),
        None => (
            "项目",
            palette.selected_placeholder_fg,
            "收件箱（无所属项目）",
        ),
    };
    let proj_active = state.active_chip(task.id) == Some(InlineChipKind::Project);
    let proj_resp = ui.key(("inline_chip_project", task.id), |ui| {
        inline_meta_chip_button(
            ui,
            palette,
            InlineChipStyle {
                icon: IconName::Folders,
                label: proj_label,
                fg: proj_color,
                bg: None,
                border: None,
                bold: false,
                active: proj_active,
                aria_label: "行内编辑所属项目",
                aria_value: proj_value,
                tooltip: "点击就地切换所属项目",
                disabled: ctx.drag_active,
            },
        )
    });
    any_clicked |= proj_resp.clicked();
    render_chip_popover_host(
        ui,
        palette,
        state,
        &proj_resp,
        task.id,
        InlineChipKind::Project,
        None,
        INLINE_PROJECT_POPOVER_WIDTH,
        &mut commits,
        |ui, palette, session, commits| {
            render_project_popover_body(ui, palette, session, item, ctx, commits)
        },
    );
    responses.push(proj_resp);

    // 2. Tags chip + anchored Tags multi-select popover
    let (tags_label, tags_color, tags_value) = if item.tags.is_empty() {
        (
            "标签".to_string(),
            palette.selected_placeholder_fg,
            "无标签".to_string(),
        )
    } else {
        let joined = item
            .tags
            .iter()
            .map(|t| t.title.as_str())
            .collect::<Vec<_>>()
            .join("、");
        (joined.clone(), palette.selected_meta_fg, joined)
    };
    let tags_active = state.active_chip(task.id) == Some(InlineChipKind::Tags);
    let tags_resp = ui.key(("inline_chip_tags", task.id), |ui| {
        inline_meta_chip_button(
            ui,
            palette,
            InlineChipStyle {
                icon: IconName::Tag,
                label: &tags_label,
                fg: tags_color,
                bg: None,
                border: None,
                bold: false,
                active: tags_active,
                aria_label: "行内编辑标签",
                aria_value: &tags_value,
                tooltip: "点击就地勾选或新建标签",
                disabled: ctx.drag_active,
            },
        )
    });
    any_clicked |= tags_resp.clicked();
    render_chip_popover_host(
        ui,
        palette,
        state,
        &tags_resp,
        task.id,
        InlineChipKind::Tags,
        None,
        INLINE_TAGS_POPOVER_WIDTH,
        &mut commits,
        |ui, palette, session, commits| {
            render_tags_popover_body(ui, palette, session, item, ctx, commits)
        },
    );
    responses.push(tags_resp);

    // 3. Due Date chip + anchored Due Date popover
    let (due_label, due_fg, due_bg, due_border, due_bold, due_value) = match &item
        .effective
        .effective_due_at
    {
        Some(due) => {
            let compact =
                format_compact_schedule_for_kind(due, ScheduleKind::Due, default_times, ref_year);
            let full = format_inspector_schedule(due);
            match urgency {
                TaskUrgency::Overdue => (
                    format!("截止 {compact}"),
                    palette.overdue,
                    Some(palette.overdue.alpha(0.12)),
                    Some(palette.overdue.alpha(0.45)),
                    true,
                    full,
                ),
                TaskUrgency::DueSoon => (
                    format!("即将到期 {compact}"),
                    palette.due_soon,
                    Some(palette.due_soon_selected_bg),
                    Some(palette.due_soon_border),
                    true,
                    full,
                ),
                TaskUrgency::None => (
                    format!("截止 {compact}"),
                    palette.selected_meta_fg,
                    None,
                    None,
                    false,
                    full,
                ),
            }
        }
        None => (
            "截止".to_string(),
            palette.selected_placeholder_fg,
            None,
            None,
            false,
            "未设置".to_string(),
        ),
    };
    let due_active = state.active_chip(task.id) == Some(InlineChipKind::DueDate);
    let due_resp = ui.key(("inline_chip_due", task.id), |ui| {
        inline_meta_chip_button(
            ui,
            palette,
            InlineChipStyle {
                icon: IconName::Calendar,
                label: &due_label,
                fg: due_fg,
                bg: due_bg,
                border: due_border,
                bold: due_bold,
                active: due_active,
                aria_label: "行内编辑截止日期",
                aria_value: &due_value,
                tooltip: "点击就地设置截止日期与时刻",
                disabled: ctx.drag_active,
            },
        )
    });
    any_clicked |= due_resp.clicked();
    render_chip_popover_host(
        ui,
        palette,
        state,
        &due_resp,
        task.id,
        InlineChipKind::DueDate,
        task.due_at.as_ref(),
        INLINE_SCHEDULE_POPOVER_WIDTH,
        &mut commits,
        |ui, palette, session, commits| {
            render_schedule_popover_body(
                ui,
                palette,
                session,
                item,
                ctx,
                InlineChipKind::DueDate,
                default_times,
                commits,
            )
        },
    );
    responses.push(due_resp);

    // 4. Defer Date chip + anchored Defer Date popover
    let (defer_label, defer_fg, defer_value) = match &item.effective.effective_defer_at {
        Some(defer) => {
            let compact = format_compact_schedule_for_kind(
                defer,
                ScheduleKind::Defer,
                default_times,
                ref_year,
            );
            (
                format!("推迟 {compact}"),
                palette.selected_meta_fg,
                format_inspector_schedule(defer),
            )
        }
        None => (
            "推迟".to_string(),
            palette.selected_placeholder_fg,
            "未设置".to_string(),
        ),
    };
    let defer_active = state.active_chip(task.id) == Some(InlineChipKind::DeferDate);
    let defer_resp = ui.key(("inline_chip_defer", task.id), |ui| {
        inline_meta_chip_button(
            ui,
            palette,
            InlineChipStyle {
                icon: IconName::Clock,
                label: &defer_label,
                fg: defer_fg,
                bg: None,
                border: None,
                bold: false,
                active: defer_active,
                aria_label: "行内编辑推迟日期",
                aria_value: &defer_value,
                tooltip: "点击就地设置推迟日期与时刻",
                disabled: ctx.drag_active,
            },
        )
    });
    any_clicked |= defer_resp.clicked();
    render_chip_popover_host(
        ui,
        palette,
        state,
        &defer_resp,
        task.id,
        InlineChipKind::DeferDate,
        task.defer_at.as_ref(),
        INLINE_SCHEDULE_POPOVER_WIDTH,
        &mut commits,
        |ui, palette, session, commits| {
            render_schedule_popover_body(
                ui,
                palette,
                session,
                item,
                ctx,
                InlineChipKind::DeferDate,
                default_times,
                commits,
            )
        },
    );
    responses.push(defer_resp);

    // 5. Planned Date chip + anchored Planned Date popover (`OPT-17`)
    let (planned_label, planned_fg, planned_value) = match &item.effective.effective_planned_at {
        Some(planned) => {
            let compact = format_compact_schedule_for_kind(
                planned,
                ScheduleKind::Planned,
                default_times,
                ref_year,
            );
            (
                format!("计划 {compact}"),
                palette.selected_meta_fg,
                format_inspector_schedule(planned),
            )
        }
        None => (
            "计划".to_string(),
            palette.selected_placeholder_fg,
            "未设置".to_string(),
        ),
    };
    let planned_active = state.active_chip(task.id) == Some(InlineChipKind::PlannedDate);
    let planned_resp = ui.key(("inline_chip_planned", task.id), |ui| {
        inline_meta_chip_button(
            ui,
            palette,
            InlineChipStyle {
                icon: IconName::Calendar,
                label: &planned_label,
                fg: planned_fg,
                bg: None,
                border: None,
                bold: false,
                active: planned_active,
                aria_label: "行内编辑计划日期",
                aria_value: &planned_value,
                tooltip: "点击就地设置计划日期与时刻（温和排期，不触发逾期红灯）",
                disabled: ctx.drag_active,
            },
        )
    });
    any_clicked |= planned_resp.clicked();
    let mut planned_commits = Vec::new();
    render_chip_popover_host(
        ui,
        palette,
        state,
        &planned_resp,
        task.id,
        InlineChipKind::PlannedDate,
        task.planned_at.as_ref(),
        INLINE_SCHEDULE_POPOVER_WIDTH,
        &mut commits,
        |ui, palette, session, _commits| {
            render_planned_popover_body(
                ui,
                palette,
                session,
                item,
                ctx,
                default_times,
                &mut planned_commits,
            )
        },
    );
    state.pending_planned_commits.extend(planned_commits);
    responses.push(planned_resp);

    InlineChipsRenderResult {
        commits,
        any_clicked,
        responses,
    }
}

/// Renders Row 3's note slot inside a selected task card: either an in-place expanded multiline
/// `Textarea` with compact「完成」/「取消」controls (`Ctrl+Enter` commits, `Escape` cancels) or a
/// clickable single-line note preview / `"添加备注"` placeholder that expands directly in place.
pub fn render_inline_note_slot(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut InlineOutlineState,
    item: &TaskItemView,
    drag_active: bool,
) -> InlineNoteRenderResult {
    let task = &item.task;
    let mut commits = Vec::new();

    if state.is_editing_note(task.id) {
        let ctrl_enter = state
            .note_session
            .as_ref()
            .is_some_and(|s| s.was_focused || s.focus_requested)
            && is_ctrl_or_cmd_enter(ui.input());
        if ctrl_enter {
            if let Some(commit) = state.commit_note_edit() {
                commits.push(commit);
            }
            let resp = render_collapsed_note_row(ui, palette, task.note.as_deref(), drag_active);
            return InlineNoteRenderResult {
                commits,
                response: resp,
                editing: false,
            };
        }
        if is_escape_pressed(ui) {
            state.cancel_note_edit();
            let resp = render_collapsed_note_row(ui, palette, task.note.as_deref(), drag_active);
            return InlineNoteRenderResult {
                commits,
                response: resp,
                editing: false,
            };
        }

        let ((done_clicked, cancel_clicked), container_resp) =
            ui.key(("inline_note_editor", task.id), |ui| {
                ui.column()
                    .w_fill()
                    .pl(32)
                    .pr(4)
                    .pt(2)
                    .pb(2)
                    .gap(6)
                    .children_with_response(|ui| {
                        let session = state
                            .note_session
                            .as_mut()
                            .expect("checked is_editing_note");
                        let mut ta = ui
                            .textarea(&mut session.draft)
                            .multiline(3)
                            .placeholder("输入多行备注（Ctrl+Enter 保存，Esc 取消）…")
                            .aria_label("行内任务备注")
                            .w_fill();
                        if session.focus_requested {
                            ta = ta.autofocus();
                        }
                        let ta_resp = ta.response();
                        let just_focused = std::mem::take(&mut session.focus_requested);
                        if just_focused {
                            ui.focus(&ta_resp);
                        }
                        session.was_focused = ta_resp.focused() || just_focused;

                        ui.row()
                            .w_fill()
                            .justify_between()
                            .items_center()
                            .gap(8)
                            .children(|ui| {
                                ui.text("Ctrl+Enter 保存 · Esc 取消")
                                    .text_size(11)
                                    .text_color(palette.selected_placeholder_fg)
                                    .truncate();

                                ui.row().gap(6).items_center().children(|ui| {
                                    let cancel = ui
                                        .button("取消")
                                        .ghost()
                                        .small()
                                        .aria_label("取消行内备注编辑")
                                        .clicked();
                                    let done = ui
                                        .button("完成")
                                        .primary()
                                        .small()
                                        .aria_label("完成行内备注编辑")
                                        .clicked();
                                    (done, cancel)
                                })
                            })
                    })
            });

        if done_clicked {
            if let Some(commit) = state.commit_note_edit() {
                commits.push(commit);
            }
            return InlineNoteRenderResult {
                commits,
                response: container_resp,
                editing: false,
            };
        }
        if cancel_clicked {
            state.cancel_note_edit();
            return InlineNoteRenderResult {
                commits,
                response: container_resp,
                editing: false,
            };
        }

        return InlineNoteRenderResult {
            commits,
            response: container_resp,
            editing: true,
        };
    }

    let note_row_resp = render_collapsed_note_row(ui, palette, task.note.as_deref(), drag_active);
    if note_row_resp.clicked() && !drag_active {
        commits.extend(state.begin_note_edit(task.id, task.note.as_deref()));
    }

    InlineNoteRenderResult {
        commits,
        response: note_row_resp,
        editing: state.is_editing_note(task.id),
    }
}

fn render_collapsed_note_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    note: Option<&str>,
    drag_active: bool,
) -> Response {
    let preview = first_note_line(note);
    let text = preview.unwrap_or("添加备注");
    let color = if preview.is_some() {
        palette.selected_meta_fg
    } else {
        palette.selected_placeholder_fg
    };
    let (_, resp) = ui
        .row()
        .w_fill()
        .pl(32)
        .pr(4)
        .py(2)
        .rounded(4)
        .hover(|s| s.bg(palette.toolbar_active_fg.alpha(0.10)))
        .children_with_response(|ui| {
            ui.text(text)
                .text_size(12)
                .text_color(color)
                .w_fill()
                .truncate();
        });
    if resp.hovered() && !drag_active {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(
        &resp,
        if preview.is_some() {
            "点击在卡片内原地展开编辑备注"
        } else {
            "点击在卡片内原地添加备注"
        },
    );
    resp
}

// ---------------------------------------------------------------------------
// 6. Composite Selected Task Inline Card Renderer
// ---------------------------------------------------------------------------

/// Renders a standalone OmniFocus 4 Fluid Outline 3-row selected task card using the current CPUI
/// theme's [`Palette`].
pub fn render_selected_task_inline_card(
    ui: &mut Ui<'_>,
    state: &mut InlineOutlineState,
    item: &TaskItemView,
    ctx: &InlineEditContext<'_>,
) -> InlineCardRenderResult {
    let palette = Palette::from_theme(&ui.theme());
    render_selected_task_inline_card_with_palette(ui, &palette, state, item, ctx)
}

/// Renders a standalone OmniFocus 4 Fluid Outline 3-row selected task card reusing an already
/// resolved [`Palette`].
///
/// Automatically handles `F2` (when no text editor is active) to enter in-place title editing,
/// double-click on title, Row 2 anchored metadata chip popovers, and Row 3 in-place multiline note
/// expansion.
pub fn render_selected_task_inline_card_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut InlineOutlineState,
    item: &TaskItemView,
    ctx: &InlineEditContext<'_>,
) -> InlineCardRenderResult {
    let task = &item.task;
    let status = task.lifecycle_status();
    let is_closed = status != TaskLifecycleStatus::Active;
    let is_blocked = item.availability == TaskAvailability::Blocked;
    let urgency = task_urgency(item, ctx.now_local, ctx.due_soon_days);
    let mut commits = Vec::new();

    if !state.has_active_text_editor() && is_f2_pressed(ui) {
        commits.extend(state.handle_f2_shortcut(task.id, task.title.clone()));
    }

    let ((title_res, chips_res, note_res), card_response) = ui
        .column()
        .w_fill()
        .px(14)
        .py(8)
        .gap(5)
        .bg(palette.selected_card_bg)
        .rounded(8)
        .children_with_response(|ui| {
            // Row 1: title slot (aligned with 32px left gutter for status circle)
            let title_res = ui.row().w_fill().pl(32).items_center().children(|ui| {
                render_inline_title_slot(ui, palette, state, item, is_closed, is_blocked)
            });

            // Row 2: metadata chips with anchored popovers
            let chips_res = ui
                .flow()
                .w_fill()
                .pl(32)
                .gap_x(8)
                .gap_y(4)
                .items_center()
                .children(|ui| render_inline_meta_chips(ui, palette, state, item, ctx, urgency));

            // Row 3: note preview or in-place multiline textarea
            let note_res = render_inline_note_slot(ui, palette, state, item, ctx.drag_active);

            (title_res, chips_res, note_res)
        });

    commits.extend(title_res.commits);
    commits.extend(chips_res.commits);
    commits.extend(note_res.commits);

    let card_clicked = !ctx.drag_active && (card_response.clicked() || title_res.clicked);

    InlineCardRenderResult {
        commits,
        card_response,
        title_response: title_res.response,
        chip_responses: chips_res.responses,
        note_response: note_res.response,
        card_clicked,
    }
}

// ---------------------------------------------------------------------------
// 7. Anchored Popover Host & Picker Bodies
// ---------------------------------------------------------------------------

struct InlineChipStyle<'a> {
    icon: IconName,
    label: &'a str,
    fg: Color,
    bg: Option<Color>,
    border: Option<Color>,
    bold: bool,
    active: bool,
    aria_label: &'a str,
    aria_value: &'a str,
    tooltip: &'a str,
    disabled: bool,
}

fn inline_meta_chip_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    style: InlineChipStyle<'_>,
) -> Response {
    const ICON_SIZE: f32 = 12.0;
    const ICON_GAP: f32 = 4.0;
    const PAD_X: f32 = 6.0;

    let width = estimate_chip_width(style.label, ICON_SIZE, ICON_GAP, PAD_X * 2.0, 46.0)
        .min(INLINE_CHIP_MAX_WIDTH);
    let label_owned = style.label.to_string();
    let fg = style.fg;
    let base_bg = style.bg;
    let base_border = style.border;
    let bold = style.bold;
    let active = style.active;
    let disabled = style.disabled;
    let icon = style.icon;
    let hover_tint = palette.toolbar_active_fg.alpha(0.14);
    let active_bg = palette
        .toolbar_active_bg
        .mix(palette.toolbar_active_fg, 0.14);
    let active_border = palette.toolbar_active_fg.alpha(0.55);

    let resp = focusable_button_canvas(ui, width, INLINE_CHIP_HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(style.aria_label)
        .aria_value(style.aria_value)
        .rounded(999)
        .paint(move |p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { width };
            let h = if raw_h > 1.0 {
                raw_h
            } else {
                INLINE_CHIP_HEIGHT
            };
            let hovered = !disabled && p.response().hovered();
            let pressed = !disabled && p.response().pressed();
            let radius = if base_bg.is_some() || active {
                h / 2.0
            } else {
                5.0
            };

            if active {
                p.rounded(Rect::new(0.0, 0.0, w, h), radius, active_border);
                p.rounded(
                    Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                    (radius - 1.0).max(0.0),
                    active_bg,
                );
            } else if let Some(border_color) = base_border {
                p.rounded(Rect::new(0.0, 0.0, w, h), radius, border_color);
                let inner_bg = base_bg.unwrap_or(COLOR_TRANSPARENT);
                let fill = if pressed {
                    inner_bg.mix(fg, 0.14)
                } else if hovered {
                    inner_bg.mix(fg, 0.07)
                } else {
                    inner_bg
                };
                p.rounded(
                    Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                    (radius - 1.0).max(0.0),
                    fill,
                );
            } else if pressed {
                p.rounded(
                    Rect::new(0.0, 0.0, w, h),
                    radius,
                    palette.toolbar_active_fg.alpha(0.22),
                );
            } else if hovered {
                p.rounded(Rect::new(0.0, 0.0, w, h), radius, hover_tint);
            } else if let Some(fill) = base_bg {
                p.rounded(Rect::new(0.0, 0.0, w, h), radius, fill);
            }

            let icon_y = ((h - ICON_SIZE) / 2.0).round();
            p.icon(icon, Rect::new(PAD_X, icon_y, ICON_SIZE, ICON_SIZE), fg);

            let font = if bold {
                Font::ui(12.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(12.0)
            };
            let text_x = PAD_X + ICON_SIZE + ICON_GAP;
            let text_budget = (w - text_x - PAD_X).max(10.0);
            let shown = fit_text_with_ellipsis(p, font, &label_owned, text_budget);
            let text_y = ((h - 14.0) / 2.0).max(1.0);
            p.text(font, (text_x, text_y), &shown, fg);
        });

    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, style.tooltip);
    resp
}

/// Hosts an anchored popover for `(task_id, kind)`.
///
/// - Pointer clicks on `trigger` drive CPUI's native [`Ui::popover`] (auto flip, outside-click
///   dismissal, `Escape` dismissal, focus restoration).
/// - Keyboard `Space`/`Enter` activation on `trigger` or programmatic
///   [`InlineOutlineState::open_chip_popover`] renders the identical picker body inside an
///   anchored [`Ui::overlay`] with matching `Escape` and outside-click dismissal.
#[allow(clippy::too_many_arguments)]
fn render_chip_popover_host<F>(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut InlineOutlineState,
    trigger: &Response,
    task_id: Uuid,
    kind: InlineChipKind,
    current_schedule: Option<&FloatingLocalDateTime>,
    width: f32,
    commits: &mut Vec<InlineEditCommit>,
    mut render_body: F,
) where
    F: FnMut(
        &mut Ui<'_>,
        &Palette,
        &mut InlineChipPopoverSession,
        &mut Vec<InlineEditCommit>,
    ) -> bool,
{
    let keyboard_toggled =
        ui.key_pressed_on(trigger, Key::Space) || ui.key_pressed_on(trigger, Key::Enter);
    if keyboard_toggled {
        if state.active_chip(task_id) == Some(kind) {
            state.close_chip_popover();
        } else {
            commits.extend(state.open_chip_popover(task_id, kind, current_schedule));
        }
    }

    let was_programmatic_same = state
        .popover
        .as_ref()
        .is_some_and(|p| p.task_id == task_id && p.kind == kind && p.opened_programmatically);

    // If a programmatic overlay was open for this chip and the user clicked the trigger chip,
    // treat that click as toggling it closed rather than reopening via native popover.
    if was_programmatic_same && trigger.clicked() {
        state.popover = None;
        state.close_native_popover_requested = true;
    }

    let mut should_close_after = false;
    let native_open = ui
        .popover(trigger)
        .w(width)
        .align(Align::Start)
        .children(|ui| {
            if std::mem::take(&mut state.close_native_popover_requested) {
                ui.close_popover();
                return;
            }
            commits.extend(state.sync_native_popover_open(task_id, kind, current_schedule));
            if let Some(session) = state.popover.as_mut()
                && session.task_id == task_id
                && session.kind == kind
            {
                let close_now = render_body(ui, palette, session, commits);
                if close_now {
                    should_close_after = true;
                    ui.close_popover();
                }
            }
        })
        .is_some();

    if should_close_after {
        state.popover = None;
        return;
    }

    if !native_open {
        // If this chip previously tracked a native popover and CPUI dismissed it (outside click
        // or Escape), synchronize `state.popover` cleanly to `None`.
        let was_native_same = state
            .popover
            .as_ref()
            .is_some_and(|p| p.task_id == task_id && p.kind == kind && !p.opened_programmatically);
        if was_native_same {
            state.popover = None;
            return;
        }

        // Programmatic / keyboard-opened fallback using `Place::Anchored`.
        let is_prog_same = state
            .popover
            .as_ref()
            .is_some_and(|p| p.task_id == task_id && p.kind == kind && p.opened_programmatically);
        if is_prog_same {
            if is_escape_pressed(ui) {
                state.popover = None;
                return;
            }
            let shadow_color =
                Color::hex(0x000000).alpha(if palette.is_dark { 0.45 } else { 0.16 });
            let anchor = trigger.rect();
            let (close_now, panel_resp) = ui.key(("inline_prog_popover", task_id, kind), |ui| {
                ui.overlay(Place::Anchored {
                    anchor,
                    side: Side::Bottom,
                    align: Align::Start,
                })
                .w(width)
                .p(10)
                .gap(8)
                .bg(palette.inspector_card_bg)
                .border(1, palette.inspector_border)
                .rounded(10)
                .shadow(16, 4, shadow_color)
                .children_with_response(|ui| {
                    if let Some(session) = state.popover.as_mut() {
                        render_body(ui, palette, session, commits)
                    } else {
                        true
                    }
                })
            });

            if close_now {
                state.popover = None;
                return;
            }

            let just_opened = state
                .popover
                .as_mut()
                .map(|p| std::mem::take(&mut p.just_opened))
                .unwrap_or(false);
            let input = ui.input();
            if !just_opened
                && input.pressed
                && panel_resp.rect().w > 0.0
                && let Some((px, py)) = input.pointer
                && !panel_resp.rect().contains(px, py)
                && !anchor.contains(px, py)
            {
                state.popover = None;
            }
        }
    }
}

/// Draws the popover of a `时长` / `重复` chip that the keyboard opened, as an overlay anchored
/// below `trigger`. Call while [`InlineOutlineState::sync_card_chip`] returns `true`.
///
/// `Escape` closes the overlay and returns keyboard focus to the chip, so `Tab` carries on along
/// the row; a press outside the overlay and the chip closes it.
#[allow(clippy::too_many_arguments)]
pub fn render_card_chip_overlay(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut InlineOutlineState,
    trigger: &Response,
    task_id: Uuid,
    field: InlineField,
    width: f32,
    body: impl FnOnce(&mut Ui<'_>),
) {
    if is_escape_pressed(ui) {
        if let Some(chip) = state.card_chip.as_mut() {
            chip.expanded = false;
            chip.focus_requested = true;
        }
        return;
    }
    let shadow_color = Color::hex(0x000000).alpha(if palette.is_dark { 0.45 } else { 0.16 });
    let anchor = trigger.rect();
    let (_, panel_resp) = ui.key(("inline_card_chip_overlay", task_id, field), |ui| {
        ui.overlay(Place::Anchored {
            anchor,
            side: Side::Bottom,
            align: Align::Start,
        })
        .w(width)
        .p(10)
        .gap(8)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(10)
        .shadow(16, 4, shadow_color)
        .children_with_response(body)
    });

    let just_expanded = state
        .card_chip
        .as_mut()
        .map(|chip| std::mem::take(&mut chip.just_expanded))
        .unwrap_or(false);
    let input = ui.input();
    if !just_expanded
        && input.pressed
        && panel_resp.rect().w > 0.0
        && let Some((px, py)) = input.pointer
        && !panel_resp.rect().contains(px, py)
        && !anchor.contains(px, py)
    {
        state.card_chip = None;
    }
}

/// Project selector popover body: filter input + `收件箱（无所属项目）` + active projects (`✓`).
/// Returns `true` when the popover should close immediately.
fn render_project_popover_body(
    ui: &mut Ui<'_>,
    palette: &Palette,
    session: &mut InlineChipPopoverSession,
    item: &TaskItemView,
    ctx: &InlineEditContext<'_>,
    commits: &mut Vec<InlineEditCommit>,
) -> bool {
    let task_id = item.task.id;
    let current_project_id = item.task.project_id;
    let mut should_close = false;

    ui.column().w_fill().gap(6).children(|ui| {
        ui.text("选择所属项目")
            .text_size(12)
            .font_semibold()
            .text_color(palette.text_primary);

        let mut filter_el = ui
            .text_input(&mut session.filter_query)
            .small()
            .placeholder("搜索项目…")
            .aria_label("行内项目筛选")
            .w_fill();
        if session.focus_requested {
            filter_el = filter_el.autofocus();
        }
        let filter_resp = filter_el.response();
        let just_focused = std::mem::take(&mut session.focus_requested);
        if just_focused {
            ui.focus(&filter_resp);
        }
        session.input_was_focused = filter_resp.focused() || just_focused;

        let show_inbox = inbox_project_option_matches(&session.filter_query);
        let filtered_projects =
            filter_active_projects(ctx.projects, current_project_id, &session.filter_query);

        // Enter in non-empty filter picks the first matching project (or Inbox if matched).
        if filter_resp.submitted() {
            if let Some(first) = filtered_projects.first() {
                let target = Some(first.project.id);
                if target != current_project_id {
                    commits.push(InlineEditCommit::Project {
                        task_id,
                        project_id: target,
                    });
                }
                should_close = true;
                return;
            } else if show_inbox {
                if current_project_id.is_some() {
                    commits.push(InlineEditCommit::Project {
                        task_id,
                        project_id: None,
                    });
                }
                should_close = true;
                return;
            }
        }

        if !show_inbox && filtered_projects.is_empty() {
            ui.text("没有匹配的活跃项目")
                .text_size(11)
                .text_color(palette.text_muted);
            return;
        }

        ui.scroll()
            .w_fill()
            .max_h(INLINE_LIST_MAX_HEIGHT)
            .children(|ui| {
                ui.column().w_fill().gap(2).children(|ui| {
                    if show_inbox {
                        let selected = current_project_id.is_none();
                        if inline_selectable_option_row(
                            ui,
                            palette,
                            "收件箱（无所属项目）",
                            "选择项目：收件箱（无所属项目）",
                            None,
                            IconName::Inbox,
                            COLOR_PROJECTS,
                            selected,
                            palette.outline_selected_bg,
                        ) {
                            if current_project_id.is_some() {
                                commits.push(InlineEditCommit::Project {
                                    task_id,
                                    project_id: None,
                                });
                            }
                            should_close = true;
                        }
                    }

                    for summary in filtered_projects {
                        let proj = &summary.project;
                        let selected = current_project_id == Some(proj.id);
                        let aria = format!("选择项目：{}", proj.title);
                        let badge = (proj.status != ProjectStatus::Active)
                            .then(|| crate::theme::project_status_label(proj.status));
                        let clicked = ui.key(("inline_proj_opt", proj.id), |ui| {
                            inline_selectable_option_row(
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
                            let target = Some(proj.id);
                            if target != current_project_id {
                                commits.push(InlineEditCommit::Project {
                                    task_id,
                                    project_id: target,
                                });
                            }
                            should_close = true;
                        }
                    }
                });
            });
    });

    should_close
}

/// Tags multi-select popover body: search input + checkable tag list (stays open!) +
/// `+ 新建并绑定标签「...」` footer when query does not match an existing tag.
/// Always returns `false` so users can toggle multiple tags without reopening.
fn render_tags_popover_body(
    ui: &mut Ui<'_>,
    palette: &Palette,
    session: &mut InlineChipPopoverSession,
    item: &TaskItemView,
    ctx: &InlineEditContext<'_>,
    commits: &mut Vec<InlineEditCommit>,
) -> bool {
    let task_id = item.task.id;

    ui.column().w_fill().gap(6).children(|ui| {
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .children(|ui| {
                ui.text("管理标签")
                    .text_size(12)
                    .font_semibold()
                    .text_color(palette.text_primary);
                ui.text(format!("已选 {}", item.tags.len()))
                    .text_size(11)
                    .text_color(palette.text_muted);
            });

        let mut filter_el = ui
            .text_input(&mut session.filter_query)
            .small()
            .placeholder("搜索或新建标签…")
            .aria_label("行内标签筛选")
            .w_fill();
        if session.focus_requested {
            filter_el = filter_el.autofocus();
        }
        let filter_resp = filter_el.response();
        let just_focused = std::mem::take(&mut session.focus_requested);
        if just_focused {
            ui.focus(&filter_resp);
        }
        session.input_was_focused = filter_resp.focused() || just_focused;

        let create_candidate = should_offer_create_tag(ctx.tags, &session.filter_query);
        let filtered_tags = filter_tags(ctx.tags, &session.filter_query);

        if filter_resp.submitted() {
            let trimmed = session.filter_query.trim();
            if !trimmed.is_empty() {
                if let Some(exact) = ctx
                    .tags
                    .iter()
                    .find(|s| s.tag.title.trim().eq_ignore_ascii_case(trimmed))
                {
                    commits.push(InlineEditCommit::ToggleTag {
                        task_id,
                        tag_id: exact.tag.id,
                    });
                    session.filter_query.clear();
                } else {
                    commits.push(InlineEditCommit::CreateAndAttachTag {
                        task_id,
                        name: trimmed.to_string(),
                    });
                    session.filter_query.clear();
                }
            }
        }

        if filtered_tags.is_empty() {
            ui.text(if ctx.tags.is_empty() {
                "暂无标签，输入名称即可新建并绑定。"
            } else {
                "无匹配标签，点击下方按钮新建并绑定。"
            })
            .text_size(11)
            .text_color(palette.text_muted);
        } else {
            ui.scroll()
                .w_fill()
                .max_h(INLINE_LIST_MAX_HEIGHT)
                .children(|ui| {
                    ui.column().w_fill().gap(2).children(|ui| {
                        for summary in filtered_tags {
                            let tag = &summary.tag;
                            let attached = item.tags.iter().any(|t| t.id == tag.id);
                            let aria = format!("切换标签：{}", tag.title);
                            let exclusive_badge = crate::tag_inspector::tag_summary_exclusive_badge(
                                tag, ctx.tags, attached,
                            );
                            let badge = match (tag.status == TagStatus::OnHold, exclusive_badge) {
                                (true, Some(radio)) => {
                                    Some(format!("{radio} {}", tag_status_label(tag.status)))
                                }
                                (true, None) => Some(tag_status_label(tag.status).to_string()),
                                (false, Some(radio)) => Some(format!("{radio} 单选")),
                                (false, None) => None,
                            };
                            let clicked = ui.key(("inline_tag_opt", tag.id), |ui| {
                                inline_selectable_option_row(
                                    ui,
                                    palette,
                                    &tag.title,
                                    &aria,
                                    badge.as_deref(),
                                    IconName::Tag,
                                    COLOR_TAGS,
                                    attached,
                                    palette.outline_selected_tags_bg,
                                )
                            });
                            if clicked {
                                commits.push(InlineEditCommit::ToggleTag {
                                    task_id,
                                    tag_id: tag.id,
                                });
                            }
                        }
                    });
                });
        }

        if let Some(new_name) = create_candidate {
            let label = format!("+ 新建并绑定标签「{new_name}」");
            if ui
                .button(&label)
                .primary()
                .small()
                .w_fill()
                .aria_label("新建并绑定标签")
                .clicked()
            {
                commits.push(InlineEditCommit::CreateAndAttachTag {
                    task_id,
                    name: new_name,
                });
                session.filter_query.clear();
            }
        }
    });

    // Keep open so users can toggle multiple tags consecutively.
    false
}

/// Due / Defer schedule popover body: text input (with custom parser callback + live preview),
/// 5-segment quick offset bar (`今天 | +1 天 | +1 周 | +1 个月 | 清除`), `ui.calendar`, and
/// 4 time-of-day preset capsules.
/// Returns `true` when a schedule commit closed the popover.
#[allow(clippy::too_many_arguments)]
fn render_schedule_popover_body(
    ui: &mut Ui<'_>,
    palette: &Palette,
    session: &mut InlineChipPopoverSession,
    item: &TaskItemView,
    ctx: &InlineEditContext<'_>,
    kind: InlineChipKind,
    default_times: DefaultTimes,
    commits: &mut Vec<InlineEditCommit>,
) -> bool {
    let task_id = item.task.id;
    let schedule_kind = kind
        .schedule_kind()
        .expect("schedule popover must use DueDate or DeferDate");
    let current = match schedule_kind {
        ScheduleKind::Due => item.task.due_at.as_ref(),
        ScheduleKind::Planned => item.task.planned_at.as_ref(),
        ScheduleKind::Defer => item.task.defer_at.as_ref(),
    };
    let effective = match schedule_kind {
        ScheduleKind::Due => item.effective.effective_due_at.as_ref(),
        ScheduleKind::Planned => item.effective.effective_planned_at.as_ref(),
        ScheduleKind::Defer => item.effective.effective_defer_at.as_ref(),
    };
    let today = ctx.now_local.date();
    let mut should_close = false;

    let emit_schedule = |commits: &mut Vec<InlineEditCommit>,
                         value: Option<FloatingLocalDateTime>| {
        match schedule_kind {
            ScheduleKind::Due => commits.push(InlineEditCommit::DueAt {
                task_id,
                due_at: value,
            }),
            ScheduleKind::Defer => commits.push(InlineEditCommit::DeferAt {
                task_id,
                defer_at: value,
            }),
            // Planned dates are edited by `render_planned_popover_body`, which queues
            // `InlinePlannedCommit`s; `InlineChipKind::schedule_kind` never yields `Planned`.
            ScheduleKind::Planned => {}
        }
    };

    ui.column().w_fill().gap(7).children(|ui| {
        // Header: title + current formatted value
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .gap(6)
            .children(|ui| {
                ui.text(kind.label())
                    .text_size(12)
                    .font_semibold()
                    .text_color(palette.text_primary);
                let current_label = current
                    .map(format_inspector_schedule)
                    .unwrap_or_else(|| "未设置".to_string());
                ui.text(&current_label)
                    .text_size(11)
                    .text_color(palette.text_muted);
            });

        if current != effective
            && let Some(eff) = effective
        {
            ui.text(format!(
                "继承有效{}：{}",
                kind.label(),
                format_inspector_schedule(eff)
            ))
            .text_size(11)
            .text_color(palette.text_muted)
            .truncate();
        }

        // Date text input supporting custom parser callback (OPT-06 natural language ready)
        let input_aria = match schedule_kind {
            ScheduleKind::Due => "行内截止日期输入",
            ScheduleKind::Planned => "行内计划日期输入",
            ScheduleKind::Defer => "行内推迟日期输入",
        };
        let mut date_el = ui
            .text_input(&mut session.schedule_text)
            .small()
            .placeholder("YYYY-MM-DD 或自然语言日期，回车确认…")
            .aria_label(input_aria)
            .w_fill();
        if session.focus_requested {
            date_el = date_el.autofocus();
        }
        let date_resp = date_el.response();
        let just_focused = std::mem::take(&mut session.focus_requested);
        if just_focused {
            ui.focus(&date_resp);
        }
        session.input_was_focused = date_resp.focused() || just_focused;
        if date_resp.changed() {
            session.schedule_error = None;
        }

        if date_resp.submitted() {
            match ctx.parse_schedule(&session.schedule_text, schedule_kind, default_times) {
                Ok(parsed) => {
                    session.schedule_error = None;
                    emit_schedule(commits, parsed);
                    should_close = true;
                    return;
                }
                Err(msg) => {
                    session.schedule_error = Some(msg);
                }
            }
        }

        // Inline live preview or validation error hint
        if let Some(err) = &session.schedule_error {
            ui.text(err)
                .text_size(11)
                .text_color(palette.overdue)
                .truncate();
        } else if !session.schedule_text.trim().is_empty()
            && let Ok(Some(preview_dt)) =
                ctx.parse_schedule(&session.schedule_text, schedule_kind, default_times)
        {
            ui.text(format!("→ {}", format_inspector_schedule(&preview_dt)))
                .text_size(11)
                .text_color(palette.toolbar_active_fg)
                .truncate();
        }

        // 5-segment quick offset capsule bar: `今天 | +1 天 | +1 周 | +1 个月 | 清除`
        if let Some(quick_val) =
            inline_quick_offset_bar(ui, palette, current, today, schedule_kind, default_times)
        {
            emit_schedule(commits, quick_val);
            should_close = true;
            return;
        }

        // Embedded CPUI Calendar
        let mut picked = current.and_then(to_cpui_date);
        ui.row().w_fill().justify_center().children(|ui| {
            if ui.calendar(&mut picked).changed()
                && let Some(date) = picked
            {
                match date_from_calendar(date, current, schedule_kind, default_times) {
                    Ok(dt) => {
                        emit_schedule(commits, Some(dt));
                        should_close = true;
                    }
                    Err(err) => {
                        session.schedule_error = Some(err.to_string());
                    }
                }
            }
        });
        if should_close {
            return;
        }

        // 4-segment time-of-day preset capsules
        ui.column().w_fill().gap(4).children(|ui| {
            ui.text("常用时刻")
                .text_size(11)
                .font_medium()
                .text_color(palette.text_secondary);
            if let Some(preset_dt) = inline_time_preset_bar(
                ui,
                palette,
                current,
                today,
                kind,
                default_times.for_kind(schedule_kind),
            ) {
                emit_schedule(commits, Some(preset_dt));
                should_close = true;
            }
        });
    });

    should_close
}

/// Planned schedule popover body (`OPT-17`): text input (`OPT-06` natural-language parser filling
/// date-only input with the configured default time for planned dates), 5-segment quick offset
/// bar (`今天 | +1 天 | +1 周 | +1 个月 | 清除`), `ui.calendar`, and 4 time-of-day preset capsules
/// (that default time plus `09:00 | 14:00 | 18:00`).
fn render_planned_popover_body(
    ui: &mut Ui<'_>,
    palette: &Palette,
    session: &mut InlineChipPopoverSession,
    item: &TaskItemView,
    ctx: &InlineEditContext<'_>,
    default_times: DefaultTimes,
    planned_commits: &mut Vec<InlinePlannedCommit>,
) -> bool {
    let task_id = item.task.id;
    let current = item.task.planned_at.as_ref();
    let effective = item.effective.effective_planned_at.as_ref();
    let today = ctx.now_local.date();
    let mut should_close = false;

    ui.column().w_fill().gap(7).children(|ui| {
        // Header: title + current formatted value
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .gap(6)
            .children(|ui| {
                ui.text(InlineChipKind::PlannedDate.label())
                    .text_size(12)
                    .font_semibold()
                    .text_color(palette.text_primary);
                let current_label = current
                    .map(format_inspector_schedule)
                    .unwrap_or_else(|| "未设置".to_string());
                ui.text(&current_label)
                    .text_size(11)
                    .text_color(palette.text_muted);
            });

        if current != effective
            && let Some(eff) = effective
        {
            ui.text(format!(
                "继承有效计划日期：{}",
                format_inspector_schedule(eff)
            ))
            .text_size(11)
            .text_color(palette.text_muted)
            .truncate();
        }

        // Date text input supporting OPT-06 natural language shorthands
        let mut date_el = ui
            .text_input(&mut session.schedule_text)
            .small()
            .placeholder("YYYY-MM-DD 或自然语言（如 明天、周五、+2d）…")
            .aria_label("行内计划日期输入")
            .w_fill();
        if session.focus_requested {
            date_el = date_el.autofocus();
        }
        let date_resp = date_el.response();
        let just_focused = std::mem::take(&mut session.focus_requested);
        if just_focused {
            ui.focus(&date_resp);
        }
        session.input_was_focused = date_resp.focused() || just_focused;
        if date_resp.changed() {
            session.schedule_error = None;
        }

        if date_resp.submitted() {
            match parse_planned_schedule_input_at(
                &session.schedule_text,
                ctx.now_local,
                default_times,
            ) {
                Ok(parsed) => {
                    session.schedule_error = None;
                    planned_commits.push(InlinePlannedCommit {
                        task_id,
                        planned_at: parsed,
                    });
                    should_close = true;
                    return;
                }
                Err(msg) => {
                    session.schedule_error = Some(msg);
                }
            }
        }

        // Inline live preview or validation error hint
        if let Some(err) = &session.schedule_error {
            ui.text(err)
                .text_size(11)
                .text_color(palette.overdue)
                .truncate();
        } else if !session.schedule_text.trim().is_empty()
            && let Ok(Some(preview_dt)) = parse_planned_schedule_input_at(
                &session.schedule_text,
                ctx.now_local,
                default_times,
            )
        {
            ui.text(format!("→ {}", format_inspector_schedule(&preview_dt)))
                .text_size(11)
                .text_color(palette.toolbar_active_fg)
                .truncate();
        }

        // 5-segment quick offset capsule bar: `今天 | +1 天 | +1 周 | +1 个月 | 清除`
        if let Some(quick_val) =
            inline_planned_quick_offset_bar(ui, palette, current, today, default_times)
        {
            planned_commits.push(InlinePlannedCommit {
                task_id,
                planned_at: quick_val,
            });
            should_close = true;
            return;
        }

        // Embedded CPUI Calendar
        let mut picked = current.and_then(to_cpui_date);
        ui.row().w_fill().justify_center().children(|ui| {
            if ui.calendar(&mut picked).changed()
                && let Some(date) = picked
            {
                match planned_date_from_calendar(date, current, default_times) {
                    Ok(dt) => {
                        planned_commits.push(InlinePlannedCommit {
                            task_id,
                            planned_at: Some(dt),
                        });
                        should_close = true;
                    }
                    Err(err) => {
                        session.schedule_error = Some(err.to_string());
                    }
                }
            }
        });
        if should_close {
            return;
        }

        // 4-segment time-of-day preset capsules
        ui.column().w_fill().gap(4).children(|ui| {
            ui.text("常用时刻")
                .text_size(11)
                .font_medium()
                .text_color(palette.text_secondary);
            if let Some(preset_dt) = inline_time_preset_bar(
                ui,
                palette,
                current,
                today,
                InlineChipKind::PlannedDate,
                default_times.planned,
            ) {
                planned_commits.push(InlinePlannedCommit {
                    task_id,
                    planned_at: Some(preset_dt),
                });
                should_close = true;
            }
        });
    });

    should_close
}

fn inline_planned_quick_offset_bar(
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
                let aria = format!("行内计划：{text}");
                if inline_segment_button(ui, palette, text, &aria, tip, false, false, 48.0, 24.0)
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

            if inline_segment_button(
                ui,
                palette,
                "清除",
                "行内计划：清除",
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

fn inline_quick_offset_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    kind: ScheduleKind,
    default_times: DefaultTimes,
) -> Option<Option<FloatingLocalDateTime>> {
    let prefix = match kind {
        ScheduleKind::Due => "截止",
        ScheduleKind::Planned => "计划",
        ScheduleKind::Defer => "推迟",
    };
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
                let aria = format!("行内{prefix}：{text}");
                if inline_segment_button(ui, palette, text, &aria, tip, false, false, 48.0, 24.0)
                    && let Ok(dt) = apply_quick_offset_with_default(
                        current,
                        today,
                        offset,
                        default_times.for_kind(kind),
                    )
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

            let clear_aria = format!("行内{prefix}：清除");
            if inline_segment_button(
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

fn inline_time_preset_bar(
    ui: &mut Ui<'_>,
    palette: &Palette,
    current: Option<&FloatingLocalDateTime>,
    today: NaiveDate,
    kind: InlineChipKind,
    default_time: TimeOfDay,
) -> Option<FloatingLocalDateTime> {
    let presets = time_presets_with_default(kind.time_presets(), default_time);
    let prefix = match kind {
        InlineChipKind::DueDate => "截止时刻",
        InlineChipKind::PlannedDate => "计划时刻",
        InlineChipKind::DeferDate => "推迟时刻",
        InlineChipKind::Project | InlineChipKind::Tags => return None,
    };
    let current_hm = current.map(|dt| {
        let t = dt.time();
        (t.hour(), t.minute())
    });
    let mut chosen: Option<FloatingLocalDateTime> = None;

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
                let aria = format!("行内{prefix}：{label}");
                let tip = format!("将{prefix}设为 {label}");
                if inline_segment_button(
                    ui, palette, &label, &aria, &tip, active, false, 56.0, 24.0,
                ) && let Ok(dt) = apply_time_preset(current, today, hour, minute)
                {
                    chosen = Some(dt);
                }
            }
        });

    chosen
}

// ---------------------------------------------------------------------------
// 8. Low-level Painted Controls & Text Measurement Helpers
// ---------------------------------------------------------------------------

#[allow(clippy::too_many_arguments)]
fn inline_selectable_option_row(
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
    let resp = focusable_button_canvas(
        ui,
        Sizing::FILL,
        INLINE_OPTION_ROW_HEIGHT,
        &[Key::Space, Key::Enter],
    )
    .aria_role(Role::Button)
    .aria_label(aria_label)
    .aria_value(if selected { "已选中" } else { "未选中" })
    .rounded(5)
    .paint(move |p| {
        let (raw_w, raw_h) = p.size();
        let w = if raw_w > 1.0 { raw_w } else { 220.0 };
        let h = if raw_h > 1.0 {
            raw_h
        } else {
            INLINE_OPTION_ROW_HEIGHT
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
            Rect::new(8.0, (h - 13.0) / 2.0, 13.0, 13.0),
            icon_color,
        );

        let right_reserve = if let Some(b) = &badge_owned {
            let bf = Font::ui(10.0);
            let bw = p.measure(bf, b);
            p.text(
                bf,
                ((w - bw - 8.0).max(110.0), (h - 12.0) / 2.0),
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
        p.text(font, (28.0, (h - 14.0) / 2.0), &shown, palette.text_primary);
    });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

#[allow(clippy::too_many_arguments)]
fn inline_segment_button(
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
                Font::ui(11.0)
            };
            let tw = p.measure(font, &text_owned);
            let tx = ((w - tw) / 2.0).max(2.0);
            let ty = ((h - 13.0) / 2.0).max(1.0);
            p.text(font, (tx, ty), &text_owned, fg);
        });
    if !disabled && resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, disabled)
}

fn estimate_chip_width(
    label: &str,
    icon_size: f32,
    icon_gap: f32,
    horizontal_pad: f32,
    min_width: f32,
) -> f32 {
    let text_w: f32 = label
        .chars()
        .map(|ch| {
            if ch.is_ascii_whitespace() {
                4.0
            } else if ch.is_ascii() {
                7.2
            } else {
                12.6
            }
        })
        .sum();
    (horizontal_pad + icon_size + icon_gap + text_w + 4.0)
        .ceil()
        .max(min_width)
}

fn fit_text_with_ellipsis(p: &Painter<'_>, font: Font, text: &str, max_width: f32) -> String {
    if p.measure(font, text) <= max_width {
        return text.to_string();
    }
    const ELLIPSIS: &str = "…";
    let ellipsis_w = p.measure(font, ELLIPSIS);
    let budget = (max_width - ellipsis_w).max(0.0);
    let mut end = 0;
    for (idx, ch) in text.char_indices() {
        let next_end = idx + ch.len_utf8();
        if p.measure(font, &text[..next_end]) <= budget {
            end = next_end;
        } else {
            break;
        }
    }
    if end == 0 {
        ELLIPSIS.to_string()
    } else {
        format!("{}{ELLIPSIS}", &text[..end])
    }
}

// Keep unused-import lints clean on helper color constants.
const _: Color = COLOR_WHITE;

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use chrono::{NaiveDate, NaiveDateTime};
    use cpui::accesskit::Role;
    use cpui::{App, Context, Key, Offscreen, Rect, Shortcut, Theme, Ui};
    use fovea_core::{
        DEFAULT_DUE_SOON_DAYS, EffectiveTaskAttributes, FloatingLocalDateTime, OrderMode, Project,
        ProjectStatus, ProjectSummary, ProjectType, ScheduleKind, Tag, TagStatus, TagSummary, Task,
        TaskAvailability, TaskItemView, UtcTimestamp, normalize_defer_at, normalize_due_at,
    };
    use uuid::Uuid;

    use super::InlinePlannedCommit;
    use super::{
        DEFER_TIME_PRESETS, DUE_TIME_PRESETS, InlineChipKind, InlineEditCommit, InlineEditContext,
        InlineField, InlineNewRow, InlineOutlineState, ScheduleParserFn, apply_time_preset,
        filter_active_projects, filter_tags, inbox_project_option_matches, normalize_note_text,
        render_selected_task_inline_card, should_offer_create_tag,
    };
    use crate::inspector::time_presets_with_default;
    use crate::theme::{fovea_dark_theme, fovea_light_theme};
    use fovea_core::domain::time::{DefaultTimes, TimeOfDay};

    fn sample_ts() -> UtcTimestamp {
        "2026-12-08T03:00:00.000Z"
            .parse()
            .expect("valid sample UTC timestamp")
    }

    fn sample_now() -> NaiveDateTime {
        NaiveDate::from_ymd_opt(2026, 12, 8)
            .unwrap()
            .and_hms_opt(11, 20, 0)
            .unwrap()
    }

    fn make_project_summary(id: Uuid, title: &str, status: ProjectStatus) -> ProjectSummary {
        let ts = sample_ts();
        ProjectSummary {
            project: Project {
                id,
                title: title.to_string(),
                note: None,
                folder_id: None,
                sort_key: "a0".to_string(),
                project_type: ProjectType::Parallel,
                status,
                defer_at: None,
                planned_at: None,
                due_at: None,
                flagged: false,
                auto_complete: false,
                review_interval_days: None,
                last_reviewed_at: None,
                next_review_at: None,
                completed_at: None,
                dropped_at: None,
                created_at: ts.clone(),
                modified_at: ts,
                deleted_at: None,
            },
            remaining_task_count: 2,
            due_soon_days: DEFAULT_DUE_SOON_DAYS,
        }
    }

    fn make_tag_summary(id: Uuid, title: &str, status: TagStatus) -> TagSummary {
        let ts = sample_ts();
        TagSummary {
            tag: Tag {
                id,
                title: title.to_string(),
                sort_key: "a0".to_string(),
                parent_tag_id: None,
                status,
                children_mutually_exclusive: false,
                created_at: ts.clone(),
                modified_at: ts,
                deleted_at: None,
            },
            active_task_count: 1,
        }
    }

    fn make_task_item(id: Uuid, title: &str) -> TaskItemView {
        let ts = sample_ts();
        TaskItemView {
            task: Task {
                id,
                title: title.to_string(),
                note: None,
                project_id: None,
                parent_task_id: None,
                order_mode: OrderMode::Parallel,
                sort_key: "a0".to_string(),
                defer_at: None,
                planned_at: None,
                due_at: None,
                flagged: false,
                estimated_minutes: None,
                repeat_rule: None,
                notification_offsets_json: None,
                completed_at: None,
                dropped_at: None,
                created_at: ts.clone(),
                modified_at: ts,
                deleted_at: None,
            },
            project_title: None,
            project_type: None,
            project_status: None,
            has_closed_ancestor: false,
            tags: Vec::new(),
            effective: EffectiveTaskAttributes::default(),
            due_soon_days: DEFAULT_DUE_SOON_DAYS,
            availability: TaskAvailability::Available,
            block_reason: None,
            is_next_action: true,
            subtask_count: 0,
            completed_subtask_count: 0,
            depth: 0,
        }
    }

    fn new_headless_context(mut theme: Theme) -> Context {
        theme.motion = 0.0;
        Context::new(theme)
    }

    fn settle_frames<A: App>(ctx: &mut Context, target: &mut Offscreen, app: &mut A) {
        let base = Instant::now();
        for i in 0..4 {
            ctx.input.time = Some(base + Duration::from_millis(16 * i));
            let out = ctx.frame(target, app);
            assert!(out.drawn);
            if !out.repaint {
                break;
            }
        }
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

    fn double_click_point<A: App>(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut A,
        pt: (f32, f32),
        at: Instant,
    ) {
        click_point(ctx, target, app, pt, at);
        click_point(ctx, target, app, pt, at + Duration::from_millis(80));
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

    struct InlineCardHarness {
        state: InlineOutlineState,
        item: TaskItemView,
        projects: Vec<ProjectSummary>,
        tags: Vec<TagSummary>,
        now_local: NaiveDateTime,
        commits: Vec<InlineEditCommit>,
        title_rect: Rect,
        note_rect: Rect,
        chip_rects: Vec<Rect>,
        card_width: f32,
        custom_parser: Option<&'static ScheduleParserFn>,
        auto_apply_commits: bool,
    }

    impl InlineCardHarness {
        fn new(item: TaskItemView) -> Self {
            Self {
                state: InlineOutlineState::new(),
                item,
                projects: Vec::new(),
                tags: Vec::new(),
                now_local: sample_now(),
                commits: Vec::new(),
                title_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
                note_rect: Rect::new(0.0, 0.0, 0.0, 0.0),
                chip_rects: Vec::new(),
                card_width: 560.0,
                custom_parser: None,
                auto_apply_commits: true,
            }
        }

        fn apply_commit_to_item(&mut self, commit: &InlineEditCommit) {
            match commit {
                InlineEditCommit::Title { title, .. } => {
                    self.item.task.title = title.clone();
                }
                InlineEditCommit::Note { note, .. } => {
                    self.item.task.note = if note.is_empty() {
                        None
                    } else {
                        Some(note.clone())
                    };
                }
                InlineEditCommit::Project { project_id, .. } => {
                    self.item.task.project_id = *project_id;
                    self.item.project_title = project_id.and_then(|pid| {
                        self.projects
                            .iter()
                            .find(|p| p.project.id == pid)
                            .map(|p| p.project.title.clone())
                    });
                }
                InlineEditCommit::ToggleTag { tag_id, .. } => {
                    if let Some(pos) = self.item.tags.iter().position(|t| t.id == *tag_id) {
                        self.item.tags.remove(pos);
                    } else if let Some(summary) = self.tags.iter().find(|t| t.tag.id == *tag_id) {
                        self.item.tags.push(summary.tag.clone());
                    }
                }
                InlineEditCommit::CreateAndAttachTag { name, .. } => {
                    let id = Uuid::new_v4();
                    let summary = make_tag_summary(id, name, TagStatus::Active);
                    self.item.tags.push(summary.tag.clone());
                    self.tags.push(summary);
                }
                InlineEditCommit::DueAt { due_at, .. } => {
                    self.item.task.due_at = due_at.clone();
                    self.item.effective.effective_due_at = due_at.clone();
                }
                InlineEditCommit::DeferAt { defer_at, .. } => {
                    self.item.task.defer_at = defer_at.clone();
                    self.item.effective.effective_defer_at = defer_at.clone();
                }
            }
        }
    }

    impl App for InlineCardHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let mut ctx = InlineEditContext::new(
                &self.projects,
                &self.tags,
                self.now_local,
                DEFAULT_DUE_SOON_DAYS,
            );
            if let Some(parser) = self.custom_parser {
                ctx = ctx.with_schedule_parser(parser);
            }
            let card_w = self.card_width;
            let res = ui.column().w(card_w).p(16).gap(8).children(|ui| {
                render_selected_task_inline_card(ui, &mut self.state, &self.item, &ctx)
            });
            self.title_rect = res.title_response.rect();
            self.note_rect = res.note_response.rect();
            self.chip_rects = res
                .chip_responses
                .iter()
                .map(cpui::Response::rect)
                .collect();
            for commit in res.commits {
                if self.auto_apply_commits {
                    self.apply_commit_to_item(&commit);
                }
                self.commits.push(commit);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Pure State Machine & Helper Unit Tests
    // -----------------------------------------------------------------------

    #[test]
    fn title_session_commit_cancel_and_blank_fallback_unit() {
        let task_id = Uuid::new_v4();
        let mut state = InlineOutlineState::new();
        assert!(!state.has_active_text_editor());
        assert!(!state.is_editing_title(task_id));

        let flushed = state.begin_title_edit(task_id, "原始任务标题");
        assert!(flushed.is_empty());
        assert!(state.is_editing_title(task_id));
        assert!(state.has_active_text_editor());

        // Trimmed change commits cleanly.
        state.title_session_mut().unwrap().draft = "  更新后的标题  ".to_string();
        assert_eq!(
            state.commit_title_edit(),
            Some(InlineEditCommit::Title {
                task_id,
                title: "更新后的标题".to_string(),
            })
        );
        assert!(!state.is_editing_title(task_id));
        assert!(!state.has_active_text_editor());

        // Whitespace-only draft safely reverts without emitting an error or empty commit.
        let _ = state.begin_title_edit(task_id, "不可清空标题");
        state.title_session_mut().unwrap().draft = "   \t\n  ".to_string();
        assert_eq!(state.commit_title_edit(), None);
        assert!(!state.is_editing_title(task_id));

        // Unchanged trimmed draft is a no-op.
        let _ = state.begin_title_edit(task_id, "保持不变");
        state.title_session_mut().unwrap().draft = "  保持不变 ".to_string();
        assert_eq!(state.commit_title_edit(), None);

        // Escape / cancel discards dirty draft.
        let _ = state.handle_f2_shortcut(task_id, "原标题");
        state.title_session_mut().unwrap().draft = "半途放弃的新标题".to_string();
        assert!(state.cancel_title_edit());
        assert!(!state.is_editing_title(task_id));
        assert!(!state.has_active_text_editor());
    }

    #[test]
    fn new_row_title_session_starts_empty_and_only_explicit_cancel_abandons_it_unit() {
        let task_id = Uuid::new_v4();
        let anchor = Uuid::new_v4();
        let new_row = || InlineNewRow {
            task_id,
            restore_selection: Some(anchor),
            created: None,
        };
        let mut state = InlineOutlineState::new();

        // The editor of a never-named row starts empty, however it is (re)opened.
        assert!(state.begin_new_row_title_edit(new_row()).is_empty());
        assert!(state.is_new_row(task_id) && state.is_editing_title(task_id));
        assert_eq!(state.title_session().unwrap().draft, "");
        assert!(state.cancel_title_edit());
        assert!(
            state.is_new_row(task_id) && !state.new_row_abandoned(),
            "a quiet close (flush, blur) keeps the row waiting"
        );
        let _ = state.handle_f2_shortcut(task_id, "新建动作");
        assert_eq!(state.title_session().unwrap().draft, "");

        // Any typed name commits as a title, even one equal to the placeholder.
        state.title_session_mut().unwrap().draft = " 新建动作 ".to_string();
        assert_eq!(
            state.commit_title_edit(),
            Some(InlineEditCommit::Title {
                task_id,
                title: "新建动作".to_string(),
            })
        );

        // Escape (`cancel_active_edit`) abandons the row; taking it clears the request.
        let _ = state.begin_title_edit(task_id, "新建动作");
        assert!(state.cancel_active_edit());
        assert!(state.new_row_abandoned());
        assert_eq!(state.take_new_row(), Some(new_row()));
        assert!(!state.new_row_abandoned() && state.new_row().is_none());

        // Cancelling the title of an ordinary row abandons nothing.
        let _ = state.begin_title_edit(anchor, "普通任务");
        assert!(state.cancel_active_edit());
        assert!(!state.new_row_abandoned());
    }

    #[test]
    fn inline_field_tab_order_follows_the_row_and_stops_at_both_ends_unit() {
        let all = &InlineField::TAB_ORDER;
        assert_eq!(
            InlineField::Title.neighbour(all, false),
            Some(InlineField::Project)
        );
        assert_eq!(
            InlineField::PlannedDate.neighbour(all, false),
            Some(InlineField::Estimate)
        );
        assert_eq!(
            InlineField::Note.neighbour(all, true),
            Some(InlineField::Repeat)
        );
        assert_eq!(InlineField::Note.neighbour(all, false), None);
        assert_eq!(InlineField::Title.neighbour(all, true), None);

        // Rows without interactive duration / repeat chips skip those two stops.
        let chips_only = &InlineField::TAB_ORDER_WITHOUT_CARD_CHIPS;
        assert_eq!(
            InlineField::PlannedDate.neighbour(chips_only, false),
            Some(InlineField::Note)
        );
        assert_eq!(
            InlineField::Note.neighbour(chips_only, true),
            Some(InlineField::PlannedDate)
        );
        assert_eq!(InlineField::Estimate.neighbour(chips_only, false), None);
        for field in InlineField::TAB_ORDER {
            assert_eq!(
                field.chip_kind().map(InlineField::from_chip),
                field.chip_kind().map(|_| field)
            );
            assert_eq!(
                field.is_card_chip(),
                matches!(field, InlineField::Estimate | InlineField::Repeat)
            );
        }
    }

    #[test]
    fn note_session_multiline_flush_and_task_switch_zero_loss_unit() {
        let task_a = Uuid::new_v4();
        let task_b = Uuid::new_v4();
        let mut state = InlineOutlineState::new();

        // Start multiline note edit on task A.
        assert!(state.begin_note_edit(task_a, Some("第一行")).is_empty());
        assert!(state.is_editing_note(task_a));
        assert!(state.has_active_text_editor());
        state.note_session_mut().unwrap().draft = "第一行\n第二行详情\n第三行".to_string();

        // Staying on task A does not flush.
        assert!(state.flush_if_task_changed(Some(task_a)).is_empty());
        assert!(state.is_editing_note(task_a));

        // Switching selection to task B losslessly flushes task A's multiline note!
        let flushed = state.flush_if_task_changed(Some(task_b));
        assert_eq!(
            flushed,
            vec![InlineEditCommit::Note {
                task_id: task_a,
                note: "第一行\n第二行详情\n第三行".to_string(),
            }]
        );
        assert!(!state.is_editing_note(task_a));
        assert!(!state.has_active_text_editor());

        // Starting title edit while note draft is dirty flushes note first (single active text draft invariant).
        let _ = state.begin_note_edit(task_b, None);
        state.note_session_mut().unwrap().draft = "临时记下的会议要点".to_string();
        let flushed_on_title = state.begin_title_edit(task_b, "会议准备");
        assert_eq!(
            flushed_on_title,
            vec![InlineEditCommit::Note {
                task_id: task_b,
                note: "临时记下的会议要点".to_string(),
            }]
        );
        assert!(state.is_editing_title(task_b));
        assert!(!state.is_editing_note(task_b));

        // Clearing an existing note to pure whitespace normalizes to empty string and commits.
        let _ = state.flush_pending_edits();
        let _ = state.begin_note_edit(task_a, Some("需要清除的旧备注"));
        state.note_session_mut().unwrap().draft = "   \n  ".to_string();
        assert_eq!(
            state.flush_pending_edits(),
            vec![InlineEditCommit::Note {
                task_id: task_a,
                note: String::new(),
            }]
        );
        assert_eq!(normalize_note_text("  \t\n "), "");
        assert_eq!(normalize_note_text("保留\n换行"), "保留\n换行");
    }

    #[test]
    fn filter_helpers_and_time_preset_unit() {
        let active_id = Uuid::new_v4();
        let hold_current_id = Uuid::new_v4();
        let hold_other_id = Uuid::new_v4();
        let done_id = Uuid::new_v4();
        let projects = vec![
            make_project_summary(active_id, "产品发布 v0.4", ProjectStatus::Active),
            make_project_summary(hold_current_id, "搁置但当前所属", ProjectStatus::OnHold),
            make_project_summary(hold_other_id, "其他搁置项目", ProjectStatus::OnHold),
            make_project_summary(done_id, "已完结项目", ProjectStatus::Completed),
        ];

        let filtered = filter_active_projects(&projects, Some(hold_current_id), "");
        assert_eq!(filtered.len(), 2);
        assert_eq!(filtered[0].project.id, active_id);
        assert_eq!(filtered[1].project.id, hold_current_id);

        let by_query = filter_active_projects(&projects, None, "V0.4");
        assert_eq!(by_query.len(), 1);
        assert_eq!(by_query[0].project.id, active_id);
        assert!(inbox_project_option_matches(""));
        assert!(inbox_project_option_matches("收件箱"));
        assert!(inbox_project_option_matches("INBOX"));
        assert!(!inbox_project_option_matches("发布"));

        let t1 = make_tag_summary(Uuid::new_v4(), "深度工作", TagStatus::Active);
        let t2 = make_tag_summary(Uuid::new_v4(), "Waiting", TagStatus::OnHold);
        let tags = vec![t1, t2];
        assert_eq!(filter_tags(&tags, "wait").len(), 1);
        assert_eq!(should_offer_create_tag(&tags, "waiting"), None);
        assert_eq!(should_offer_create_tag(&tags, "   "), None);
        assert_eq!(
            should_offer_create_tag(&tags, "  紧急  "),
            Some("紧急".to_string())
        );

        let today = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        let existing = normalize_due_at("2026-12-20T09:00").unwrap();
        let updated = apply_time_preset(Some(&existing), today, 18, 0).unwrap();
        assert_eq!(updated.as_str(), "2026-12-20T18:00");
        let from_none = apply_time_preset(None, today, 9, 0).unwrap();
        assert_eq!(from_none.as_str(), "2026-12-08T09:00");
        assert_eq!(DUE_TIME_PRESETS.len(), 3);
        assert_eq!(DEFER_TIME_PRESETS.len(), 3);
        let labels = |kind: InlineChipKind, default_time: TimeOfDay| -> Vec<String> {
            time_presets_with_default(kind.time_presets(), default_time)
                .iter()
                .map(ToString::to_string)
                .collect()
        };
        let factory = DefaultTimes::FACTORY;
        assert_eq!(
            labels(InlineChipKind::DueDate, factory.due),
            ["09:00", "12:00", "17:00", "18:00"]
        );
        assert_eq!(
            labels(InlineChipKind::DeferDate, factory.defer),
            ["00:00", "09:00", "14:00", "18:00"]
        );
        assert_eq!(
            labels(InlineChipKind::PlannedDate, TimeOfDay::new(9, 30).unwrap()),
            ["09:00", "09:30", "14:00", "18:00"]
        );
        assert_eq!(
            labels(InlineChipKind::DueDate, TimeOfDay::new(23, 59).unwrap()),
            ["09:00", "12:00", "18:00", "23:59"]
        );
    }

    // -----------------------------------------------------------------------
    // CPUI Offscreen Interactive Tests
    // -----------------------------------------------------------------------

    #[test]
    fn offscreen_double_click_title_enter_save_blank_revert_and_escape_cancel() {
        let task_id = Uuid::new_v4();
        let mut app = InlineCardHarness::new(make_task_item(task_id, "撰写周报"));
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(640.0, 420.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);

        assert!(!app.state.is_editing_title(task_id));
        assert!(!app.state.has_active_text_editor());

        // 1. Double-click title to enter in-place TextInput (auto-focused).
        let title_pt = (
            app.title_rect.x + 24.0,
            app.title_rect.y + app.title_rect.h / 2.0,
        );
        let t0 = Instant::now();
        double_click_point(&mut ctx, &mut target, &mut app, title_pt, t0);
        assert!(app.state.is_editing_title(task_id));
        assert!(app.state.has_active_text_editor());

        // Settle focus frame, type suffix, and press Enter to commit.
        ctx.input.time = Some(t0 + Duration::from_millis(120));
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.text.push_str("（Q4冲刺）");
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t0 + Duration::from_millis(160));
        let _ = ctx.frame(&mut target, &mut app);

        assert!(!app.state.is_editing_title(task_id));
        assert!(!app.state.has_active_text_editor());
        assert_eq!(
            app.commits,
            vec![InlineEditCommit::Title {
                task_id,
                title: "撰写周报（Q4冲刺）".to_string(),
            }]
        );
        assert_eq!(app.item.task.title, "撰写周报（Q4冲刺）");

        // 2. Enter via F2, clear draft to pure whitespace, press Enter -> safe revert (no empty commit).
        ctx.input.shortcuts.push(Shortcut::new(Key::F2));
        ctx.input.time = Some(t0 + Duration::from_millis(200));
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_editing_title(task_id));

        ctx.input.time = Some(t0 + Duration::from_millis(220));
        let _ = ctx.frame(&mut target, &mut app);
        app.state.title_session_mut().unwrap().draft = "   ".to_string();
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t0 + Duration::from_millis(240));
        let _ = ctx.frame(&mut target, &mut app);

        assert!(!app.state.is_editing_title(task_id));
        assert_eq!(
            app.commits.len(),
            1,
            "blank title must revert without emitting commit"
        );
        assert_eq!(app.item.task.title, "撰写周报（Q4冲刺）");

        // 3. Enter via F2, type edit, press Escape -> cancel cleanly.
        ctx.input.shortcuts.push(Shortcut::new(Key::F2));
        ctx.input.time = Some(t0 + Duration::from_millis(280));
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_editing_title(task_id));

        app.state.title_session_mut().unwrap().draft = "将被取消的修改".to_string();
        ctx.input.push_key(Key::Escape);
        ctx.input.time = Some(t0 + Duration::from_millis(320));
        let _ = ctx.frame(&mut target, &mut app);

        assert!(!app.state.is_editing_title(task_id));
        assert!(!app.state.has_active_text_editor());
        assert_eq!(app.commits.len(), 1);
        assert_eq!(app.item.task.title, "撰写周报（Q4冲刺）");
    }

    #[test]
    fn offscreen_title_blur_commits_non_empty_edit() {
        let task_id = Uuid::new_v4();
        let mut app = InlineCardHarness::new(make_task_item(task_id, "旧标题"));
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(640.0, 420.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);

        let t0 = Instant::now();
        ctx.input.shortcuts.push(Shortcut::new(Key::F2));
        ctx.input.time = Some(t0);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_editing_title(task_id));

        // Focus settles, edit title.
        ctx.input.time = Some(t0 + Duration::from_millis(20));
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.text.push_str("已修改");
        ctx.input.time = Some(t0 + Duration::from_millis(40));
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.is_editing_title(task_id));

        // Click well outside the card to blur the inline TextInput -> commits!
        click_point(
            &mut ctx,
            &mut target,
            &mut app,
            (600.0, 380.0),
            t0 + Duration::from_millis(80),
        );
        assert!(!app.state.is_editing_title(task_id));
        assert_eq!(
            app.commits,
            vec![InlineEditCommit::Title {
                task_id,
                title: "旧标题已修改".to_string(),
            }]
        );
    }

    #[test]
    fn offscreen_note_expand_multiline_ctrl_enter_done_button_and_escape_cancel() {
        let task_id = Uuid::new_v4();
        let mut app = InlineCardHarness::new(make_task_item(task_id, "架构评审"));
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(640.0, 460.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);

        let t0 = Instant::now();
        // 1. Click Row 3 ("添加备注") -> expands multiline Textarea directly inside card.
        let note_pt = (
            app.note_rect.x + 48.0,
            app.note_rect.y + app.note_rect.h / 2.0,
        );
        click_point(&mut ctx, &mut target, &mut app, note_pt, t0);
        assert!(app.state.is_editing_note(task_id));
        assert!(app.state.has_active_text_editor());

        // Settle focus, type line 1 + Enter (newline!) + line 2.
        ctx.input.time = Some(t0 + Duration::from_millis(40));
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.text.push_str("第一行结论");
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t0 + Duration::from_millis(60));
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.text.push_str("第二行待确认");
        ctx.input.time = Some(t0 + Duration::from_millis(80));
        let _ = ctx.frame(&mut target, &mut app);

        // Press Ctrl+Enter -> commits multiline note cleanly WITHOUT adding a stray trailing newline!
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter).ctrl());
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t0 + Duration::from_millis(110));
        let _ = ctx.frame(&mut target, &mut app);

        assert!(!app.state.is_editing_note(task_id));
        assert!(!app.state.has_active_text_editor());
        assert_eq!(
            app.commits,
            vec![InlineEditCommit::Note {
                task_id,
                note: "第一行结论\n第二行待确认".to_string(),
            }]
        );

        // 2. Click note preview again -> edit -> click compact「完成」button -> commits!
        let note_pt2 = (
            app.note_rect.x + 48.0,
            app.note_rect.y + app.note_rect.h / 2.0,
        );
        click_point(
            &mut ctx,
            &mut target,
            &mut app,
            note_pt2,
            t0 + Duration::from_millis(160),
        );
        assert!(app.state.is_editing_note(task_id));
        app.state.note_session_mut().unwrap().draft = "通过完成按钮保存的新备注".to_string();
        ctx.input.time = Some(t0 + Duration::from_millis(200));
        let _ = ctx.frame(&mut target, &mut app);

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "完成行内备注编辑",
            t0 + Duration::from_millis(240),
        );
        assert!(!app.state.is_editing_note(task_id));
        assert_eq!(
            app.commits.last(),
            Some(&InlineEditCommit::Note {
                task_id,
                note: "通过完成按钮保存的新备注".to_string(),
            })
        );

        // 3. Re-expand -> edit -> Escape discards and collapses without committing.
        click_point(
            &mut ctx,
            &mut target,
            &mut app,
            note_pt2,
            t0 + Duration::from_millis(300),
        );
        assert!(app.state.is_editing_note(task_id));
        app.state.note_session_mut().unwrap().draft = "放弃的草稿".to_string();
        ctx.input.push_key(Key::Escape);
        ctx.input.time = Some(t0 + Duration::from_millis(340));
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.is_editing_note(task_id));
        assert_eq!(app.commits.len(), 2);
    }

    #[test]
    fn offscreen_project_popover_search_select_and_return_to_inbox() {
        let task_id = Uuid::new_v4();
        let proj_work = Uuid::new_v4();
        let proj_home = Uuid::new_v4();
        let proj_hold = Uuid::new_v4();

        let mut app = InlineCardHarness::new(make_task_item(task_id, "准备季度汇报"));
        app.projects = vec![
            make_project_summary(proj_work, "核心研发冲刺", ProjectStatus::Active),
            make_project_summary(proj_home, "家庭财务整理", ProjectStatus::Active),
            make_project_summary(proj_hold, "搁置的旧项目", ProjectStatus::OnHold),
        ];

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(640.0, 520.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);

        let t0 = Instant::now();
        // Click Project chip -> opens anchored popover.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑所属项目",
            t0,
        );
        assert_eq!(
            app.state.active_chip(task_id),
            Some(InlineChipKind::Project)
        );
        // Inactive OnHold project is hidden.
        assert!(find_node_bounds(&ctx, Role::Button, "选择项目：搁置的旧项目").is_none());
        assert!(find_node_bounds(&ctx, Role::Button, "选择项目：收件箱（无所属项目）").is_some());

        // Filter to "冲刺" and click「核心研发冲刺」.
        app.state.popover_session_mut().unwrap().filter_query = "冲刺".to_string();
        ctx.input.time = Some(t0 + Duration::from_millis(50));
        let _ = ctx.frame(&mut target, &mut app);
        assert!(find_node_bounds(&ctx, Role::Button, "选择项目：家庭财务整理").is_none());

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "选择项目：核心研发冲刺",
            t0 + Duration::from_millis(90),
        );
        assert_eq!(app.state.active_chip(task_id), None);
        assert_eq!(
            app.commits,
            vec![InlineEditCommit::Project {
                task_id,
                project_id: Some(proj_work),
            }]
        );
        assert_eq!(app.item.project_title.as_deref(), Some("核心研发冲刺"));

        // Re-open Project popover and return task to Inbox (`project_id: None`).
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑所属项目",
            t0 + Duration::from_millis(160),
        );
        assert_eq!(
            app.state.active_chip(task_id),
            Some(InlineChipKind::Project)
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "选择项目：收件箱（无所属项目）",
            t0 + Duration::from_millis(210),
        );
        assert_eq!(app.state.active_chip(task_id), None);
        assert_eq!(
            app.commits.last(),
            Some(&InlineEditCommit::Project {
                task_id,
                project_id: None,
            })
        );
    }

    #[test]
    fn offscreen_tags_popover_multi_select_stays_open_and_create_new_tag() {
        let task_id = Uuid::new_v4();
        let tag_focus = Uuid::new_v4();
        let tag_office = Uuid::new_v4();

        let mut app = InlineCardHarness::new(make_task_item(task_id, "联系设计评审"));
        app.tags = vec![
            make_tag_summary(tag_focus, "深度专注", TagStatus::Active),
            make_tag_summary(tag_office, "办公室", TagStatus::Active),
        ];

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(640.0, 520.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);

        let t0 = Instant::now();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑标签",
            t0,
        );
        assert_eq!(app.state.active_chip(task_id), Some(InlineChipKind::Tags));

        // Toggle Tag 1 -> emits ToggleTag AND keeps popover OPEN!
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "切换标签：深度专注",
            t0 + Duration::from_millis(50),
        );
        assert_eq!(
            app.state.active_chip(task_id),
            Some(InlineChipKind::Tags),
            "Tags popover must remain open after toggling a tag for multi-select"
        );

        // Toggle Tag 2 consecutively without reopening!
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "切换标签：办公室",
            t0 + Duration::from_millis(100),
        );
        assert_eq!(app.state.active_chip(task_id), Some(InlineChipKind::Tags));

        // Type non-existent tag name -> bottom「+ 新建并绑定标签「紧急跟进」」button appears.
        app.state.popover_session_mut().unwrap().filter_query = "紧急跟进".to_string();
        ctx.input.time = Some(t0 + Duration::from_millis(140));
        let _ = ctx.frame(&mut target, &mut app);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "新建并绑定标签",
            t0 + Duration::from_millis(180),
        );

        assert_eq!(
            app.commits,
            vec![
                InlineEditCommit::ToggleTag {
                    task_id,
                    tag_id: tag_focus,
                },
                InlineEditCommit::ToggleTag {
                    task_id,
                    tag_id: tag_office,
                },
                InlineEditCommit::CreateAndAttachTag {
                    task_id,
                    name: "紧急跟进".to_string(),
                },
            ]
        );
        assert_eq!(app.item.tags.len(), 3);

        // Escape closes the Tags popover cleanly.
        ctx.input.push_key(Key::Escape);
        ctx.input.time = Some(t0 + Duration::from_millis(240));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.active_chip(task_id), None);
    }

    #[test]
    fn offscreen_due_date_popover_calendar_quick_offsets_and_time_presets() {
        let task_id = Uuid::new_v4();
        let mut item = make_task_item(task_id, "提交性能报告");
        let initial_due = normalize_due_at("2026-12-10T23:59").unwrap();
        item.task.due_at = Some(initial_due.clone());
        item.effective.effective_due_at = Some(initial_due);

        let mut app = InlineCardHarness::new(item);
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(680.0, 640.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);

        let t0 = Instant::now();
        // 1. Open Due Date popover and click calendar day 2026-12-15 -> commits 2026-12-15T23:59 & closes.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑截止日期",
            t0,
        );
        assert_eq!(
            app.state.active_chip(task_id),
            Some(InlineChipKind::DueDate)
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "2026-12-15",
            t0 + Duration::from_millis(60),
        );
        assert_eq!(app.state.active_chip(task_id), None);
        assert_eq!(
            app.commits.last(),
            Some(&InlineEditCommit::DueAt {
                task_id,
                due_at: Some(normalize_due_at("2026-12-15T23:59").unwrap()),
            })
        );

        // 2. Re-open and click `+1 天` quick offset -> advances to 2026-12-16T23:59 & closes.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑截止日期",
            t0 + Duration::from_millis(120),
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内截止：+1 天",
            t0 + Duration::from_millis(180),
        );
        assert_eq!(
            app.commits.last(),
            Some(&InlineEditCommit::DueAt {
                task_id,
                due_at: Some(normalize_due_at("2026-12-16T23:59").unwrap()),
            })
        );

        // 3. Re-open and click `18:00` time preset -> updates time to 2026-12-16T18:00 & closes.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑截止日期",
            t0 + Duration::from_millis(240),
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内截止时刻：18:00",
            t0 + Duration::from_millis(300),
        );
        assert_eq!(
            app.commits.last(),
            Some(&InlineEditCommit::DueAt {
                task_id,
                due_at: Some(normalize_due_at("2026-12-16T18:00").unwrap()),
            })
        );

        // 4. Re-open and click `清除` -> clears due_at to None & closes.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑截止日期",
            t0 + Duration::from_millis(360),
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内截止：清除",
            t0 + Duration::from_millis(420),
        );
        assert_eq!(
            app.commits.last(),
            Some(&InlineEditCommit::DueAt {
                task_id,
                due_at: None,
            })
        );
    }

    #[test]
    fn offscreen_schedule_popovers_apply_the_configured_default_times() {
        let task_id = Uuid::new_v4();
        let mut app = InlineCardHarness::new(make_task_item(task_id, "默认时刻行内任务"));
        app.state.set_default_times(DefaultTimes {
            defer: TimeOfDay::new(8, 15).unwrap(),
            planned: TimeOfDay::new(10, 45).unwrap(),
            due: TimeOfDay::new(18, 40).unwrap(),
        });
        assert_eq!(app.state.default_times().due.to_string(), "18:40");

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(680.0, 640.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);
        let t0 = Instant::now();
        let at = |ms: u64| t0 + Duration::from_millis(ms);
        let local = |raw: &str| FloatingLocalDateTime::parse_datetime(raw).unwrap();

        // 1. Due popover: the pills offer the configured default instead of 23:59, and the
        //    「今天」quick offset on an empty field lands on it (now = 2026-12-08).
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑截止日期",
            at(0),
        );
        assert!(find_node_bounds(&ctx, Role::Button, "行内截止时刻：18:40").is_some());
        assert!(find_node_bounds(&ctx, Role::Button, "行内截止时刻：23:59").is_none());
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内截止：今天",
            at(60),
        );
        assert_eq!(
            app.commits.last(),
            Some(&InlineEditCommit::DueAt {
                task_id,
                due_at: Some(local("2026-12-08T18:40")),
            })
        );

        // 2. Typing a bare date replaces it with that date at the default due time, while a
        //    typed time wins.
        for (offset_ms, typed, expected) in [
            (120, "12/20", "2026-12-20T18:40"),
            (240, "12/21 07:05", "2026-12-21T07:05"),
        ] {
            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "行内编辑截止日期",
                at(offset_ms),
            );
            ctx.input.time = Some(at(offset_ms + 40));
            let _ = ctx.frame(&mut target, &mut app);
            ctx.input.push_key(Key::SelectAll);
            ctx.input.time = Some(at(offset_ms + 55));
            let _ = ctx.frame(&mut target, &mut app);
            ctx.input.text.push_str(typed);
            ctx.input.push_key(Key::Enter);
            ctx.input.time = Some(at(offset_ms + 70));
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(
                app.commits.last(),
                Some(&InlineEditCommit::DueAt {
                    task_id,
                    due_at: Some(local(expected)),
                }),
                "typed due input {typed:?}"
            );
        }

        // 3. Defer popover: `+1 天` on an empty field uses the default defer time.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑推迟日期",
            at(360),
        );
        assert!(find_node_bounds(&ctx, Role::Button, "行内推迟时刻：08:15").is_some());
        assert!(find_node_bounds(&ctx, Role::Button, "行内推迟时刻：00:00").is_none());
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内推迟：+1 天",
            at(420),
        );
        assert_eq!(
            app.commits.last(),
            Some(&InlineEditCommit::DeferAt {
                task_id,
                defer_at: Some(local("2026-12-09T08:15")),
            })
        );

        // 4. Planned popover: typed bare date and the `+1 周` quick offset both use the default
        //    planned time.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑计划日期",
            at(480),
        );
        assert!(find_node_bounds(&ctx, Role::Button, "行内计划时刻：10:45").is_some());
        ctx.input.time = Some(at(520));
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.text.push_str("明天");
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(at(550));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.state.pending_planned_commits.last(),
            Some(&InlinePlannedCommit {
                task_id,
                planned_at: Some(local("2026-12-09T10:45")),
            })
        );

        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑计划日期",
            at(600),
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内计划：+1 周",
            at(660),
        );
        assert_eq!(
            app.state.pending_planned_commits.last(),
            Some(&InlinePlannedCommit {
                task_id,
                planned_at: Some(local("2026-12-15T10:45")),
            })
        );
    }

    #[test]
    fn offscreen_defer_date_popover_offsets_time_presets_and_outside_click_dismiss() {
        let task_id = Uuid::new_v4();
        let mut app = InlineCardHarness::new(make_task_item(task_id, "安排下周回访"));
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(680.0, 640.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);

        let t0 = Instant::now();
        // 1. Open Defer popover -> click「今天」-> 2026-12-08T00:00.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑推迟日期",
            t0,
        );
        assert_eq!(
            app.state.active_chip(task_id),
            Some(InlineChipKind::DeferDate)
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内推迟：今天",
            t0 + Duration::from_millis(60),
        );
        assert_eq!(app.state.active_chip(task_id), None);
        assert_eq!(
            app.commits.last(),
            Some(&InlineEditCommit::DeferAt {
                task_id,
                defer_at: Some(normalize_defer_at("2026-12-08T00:00").unwrap()),
            })
        );

        // 2. Re-open -> click defer time preset `14:00` -> 2026-12-08T14:00.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑推迟日期",
            t0 + Duration::from_millis(120),
        );
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内推迟时刻：14:00",
            t0 + Duration::from_millis(180),
        );
        assert_eq!(
            app.commits.last(),
            Some(&InlineEditCommit::DeferAt {
                task_id,
                defer_at: Some(normalize_defer_at("2026-12-08T14:00").unwrap()),
            })
        );

        // 3. Re-open -> click outside popover -> dismisses without emitting commit.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑推迟日期",
            t0 + Duration::from_millis(240),
        );
        assert_eq!(
            app.state.active_chip(task_id),
            Some(InlineChipKind::DeferDate)
        );
        click_point(
            &mut ctx,
            &mut target,
            &mut app,
            (650.0, 610.0),
            t0 + Duration::from_millis(300),
        );
        assert_eq!(app.state.active_chip(task_id), None);
        assert_eq!(app.commits.len(), 2);
    }

    #[test]
    fn offscreen_custom_schedule_parser_callback_supports_natural_language() {
        fn nl_parser(
            raw: &str,
            kind: ScheduleKind,
            now_local: NaiveDateTime,
        ) -> Result<Option<FloatingLocalDateTime>, String> {
            let trimmed = raw.trim();
            if trimmed.is_empty() {
                return Ok(None);
            }
            if trimmed == "明天 18:00" {
                let tomorrow = now_local.date().succ_opt().unwrap();
                return FloatingLocalDateTime::from_date_and_time(tomorrow, 18, 0)
                    .map(Some)
                    .map_err(|e| e.to_string());
            }
            if trimmed == "后天" {
                let d = now_local.date().succ_opt().unwrap().succ_opt().unwrap();
                let (h, m) = kind.default_time();
                return FloatingLocalDateTime::from_date_and_time(d, h, m)
                    .map(Some)
                    .map_err(|e| e.to_string());
            }
            Err("无法识别的自然语言日期".to_string())
        }

        let task_id = Uuid::new_v4();
        let mut app = InlineCardHarness::new(make_task_item(task_id, "自然语言排期联调"));
        app.custom_parser = Some(&nl_parser);

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(680.0, 640.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);

        let t0 = Instant::now();
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑截止日期",
            t0,
        );
        assert_eq!(
            app.state.active_chip(task_id),
            Some(InlineChipKind::DueDate)
        );

        // Invalid expression keeps popover open with inline validation error.
        ctx.input.time = Some(t0 + Duration::from_millis(40));
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.text.push_str("无效日期");
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t0 + Duration::from_millis(70));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.state.active_chip(task_id),
            Some(InlineChipKind::DueDate)
        );
        assert_eq!(
            app.state
                .popover_session()
                .and_then(|s| s.schedule_error.as_deref()),
            Some("无法识别的自然语言日期")
        );
        assert!(app.commits.is_empty());

        // Natural language `"明天 18:00"` resolves via callback and commits on Enter!
        app.state.popover_session_mut().unwrap().schedule_text = "明天 18:00".to_string();
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t0 + Duration::from_millis(120));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.state.active_chip(task_id), None);
        assert_eq!(
            app.commits,
            vec![InlineEditCommit::DueAt {
                task_id,
                due_at: Some(normalize_due_at("2026-12-09T18:00").unwrap()),
            }]
        );
    }

    #[test]
    fn offscreen_focus_coordination_has_active_text_editor_across_all_modes() {
        let task_id = Uuid::new_v4();
        let proj_id = Uuid::new_v4();
        let mut app = InlineCardHarness::new(make_task_item(task_id, "快捷键仲裁验证"));
        app.projects = vec![make_project_summary(
            proj_id,
            "默认项目",
            ProjectStatus::Active,
        )];

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(680.0, 560.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);

        let t0 = Instant::now();
        // 1. Static card: false.
        assert!(!app.state.has_active_text_editor());

        // 2. Title edit active: true.
        ctx.input.shortcuts.push(Shortcut::new(Key::F2));
        ctx.input.time = Some(t0);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.has_active_text_editor());

        // Escape returns to false.
        ctx.input.push_key(Key::Escape);
        ctx.input.time = Some(t0 + Duration::from_millis(40));
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.has_active_text_editor());

        // 3. Note editor expanded: true.
        let _ = app.state.begin_note_edit(task_id, None);
        ctx.input.time = Some(t0 + Duration::from_millis(80));
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.has_active_text_editor());

        // Flush returns to false.
        let _ = app.state.flush_pending_edits();
        assert!(!app.state.has_active_text_editor());

        // 4. Project popover search input focused: true -> Escape returns to false.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑所属项目",
            t0 + Duration::from_millis(120),
        );
        ctx.input.time = Some(t0 + Duration::from_millis(160));
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.has_open_popover());
        assert!(app.state.has_active_text_editor());

        ctx.input.push_key(Key::Escape);
        ctx.input.time = Some(t0 + Duration::from_millis(200));
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.has_open_popover());
        assert!(!app.state.has_active_text_editor());
    }

    #[test]
    fn offscreen_light_and_dark_themes_and_150_percent_dpi_layout() {
        let task_id = Uuid::new_v4();
        let proj_id = Uuid::new_v4();
        let tag_id = Uuid::new_v4();

        for (name, theme, scale) in [
            ("light-100", fovea_light_theme(), 1.0),
            ("dark-100", fovea_dark_theme(), 1.0),
            ("light-150", fovea_light_theme(), 1.5),
            ("dark-150", fovea_dark_theme(), 1.5),
        ] {
            let mut item = make_task_item(task_id, "高分屏浅深双主题流体大纲内联卡片检查");
            item.task.project_id = Some(proj_id);
            item.project_title = Some("核心版本迭代".to_string());
            item.task.due_at = Some(normalize_due_at("2026-12-09T18:00").unwrap());
            item.effective.effective_due_at = item.task.due_at.clone();
            item.task.defer_at = Some(normalize_defer_at("2026-12-08T09:00").unwrap());
            item.effective.effective_defer_at = item.task.defer_at.clone();
            let tag = make_tag_summary(tag_id, "高优先级", TagStatus::Active);
            item.tags.push(tag.tag.clone());

            let mut app = InlineCardHarness::new(item);
            app.projects = vec![make_project_summary(
                proj_id,
                "核心版本迭代",
                ProjectStatus::Active,
            )];
            app.tags = vec![tag];
            app.card_width = 520.0;

            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(560.0, 640.0, scale)
                .unwrap_or_else(|e| panic!("{name} offscreen init failed: {e}"));
            settle_frames(&mut ctx, &mut target, &mut app);

            // All 4 metadata chips must have crisp non-clipped bounds inside the card.
            assert_eq!(app.chip_rects.len(), 5, "{name}: expected 5 metadata chips");
            for (idx, rect) in app.chip_rects.iter().enumerate() {
                assert!(
                    rect.w >= 44.0 && rect.h >= 20.0,
                    "{name}: chip #{idx} rect too small: {rect:?}"
                );
                assert!(
                    rect.right() <= 520.5,
                    "{name}: chip #{idx} overflowed card width: {rect:?}"
                );
            }

            // Open Due Date popover and verify calendar + time presets stay strictly inside viewport.
            let t0 = Instant::now();
            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "行内编辑截止日期",
                t0,
            );
            assert_eq!(
                app.state.active_chip(task_id),
                Some(InlineChipKind::DueDate),
                "{name}: due date popover should open"
            );
            let preset_bounds = find_node_bounds(&ctx, Role::Button, "行内截止时刻：18:00")
                .unwrap_or_else(|| panic!("{name}: missing 18:00 preset button"));
            assert!(
                preset_bounds.x1 <= 560.5 && preset_bounds.y1 <= 640.5,
                "{name}: popover preset exceeded viewport: {preset_bounds:?}"
            );

            // Close popover, expand note editor, and verify textarea + Done button fit cleanly.
            ctx.input.push_key(Key::Escape);
            ctx.input.time = Some(t0 + Duration::from_millis(50));
            let _ = ctx.frame(&mut target, &mut app);
            let _ = app.state.begin_note_edit(task_id, Some("第一行备注"));
            ctx.input.time = Some(t0 + Duration::from_millis(90));
            let _ = ctx.frame(&mut target, &mut app);
            let done_bounds = find_node_bounds(&ctx, Role::Button, "完成行内备注编辑")
                .unwrap_or_else(|| panic!("{name}: missing note done button"));
            assert!(
                done_bounds.x1 <= 520.5 && (done_bounds.x1 - done_bounds.x0) >= 30.0,
                "{name}: note done button bounds invalid: {done_bounds:?}"
            );
        }
    }

    #[test]
    fn offscreen_30_idle_frames_zero_repaint_static_editors_and_popover() {
        let task_id = Uuid::new_v4();
        let proj_id = Uuid::new_v4();

        let assert_30_idle_zero_repaint =
            |label: &str,
             ctx: &mut Context,
             target: &mut Offscreen,
             app: &mut InlineCardHarness,
             now: &mut Instant| {
                // Allow at most 4 layout/focus warm-up frames.
                for _ in 0..4 {
                    *now += Duration::from_millis(16);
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

        let mut app = InlineCardHarness::new(make_task_item(task_id, "零空闲重绘稳态检查"));
        app.projects = vec![make_project_summary(
            proj_id,
            "核心项目",
            ProjectStatus::Active,
        )];

        // Test with real animated theme (default motion) to catch any accidental continuous repaint!
        let mut ctx = Context::new(fovea_light_theme());
        let mut target = Offscreen::new(680.0, 640.0, 1.0).expect("offscreen init");
        let mut now = Instant::now();

        // (a) Static resting selected card: 30 frames repaint == false.
        assert_30_idle_zero_repaint("static-card", &mut ctx, &mut target, &mut app, &mut now);

        // (b) Open inline Title TextInput: settle focus ring -> 30 frames repaint == false.
        let _ = app.state.begin_title_edit(task_id, "零空闲重绘稳态检查");
        for _ in 0..20 {
            now += Duration::from_millis(32);
            ctx.input.time = Some(now);
            let out = ctx.frame(&mut target, &mut app);
            if !out.repaint {
                break;
            }
        }
        assert!(app.state.is_editing_title(task_id));
        assert_30_idle_zero_repaint(
            "inline-title-open",
            &mut ctx,
            &mut target,
            &mut app,
            &mut now,
        );

        // (c) Open inline Note Textarea: settle -> 30 frames repaint == false.
        let _ = app.state.begin_note_edit(task_id, Some("多行备注稳态测试"));
        for _ in 0..20 {
            now += Duration::from_millis(32);
            ctx.input.time = Some(now);
            let out = ctx.frame(&mut target, &mut app);
            if !out.repaint {
                break;
            }
        }
        assert!(app.state.is_editing_note(task_id));
        assert_30_idle_zero_repaint(
            "inline-note-open",
            &mut ctx,
            &mut target,
            &mut app,
            &mut now,
        );

        // (d) Open anchored Due Date Popover (with ui.calendar): settle -> 30 frames repaint == false.
        let _ = app.state.flush_pending_edits();
        for _ in 0..10 {
            now += Duration::from_millis(32);
            ctx.input.time = Some(now);
            let _ = ctx.frame(&mut target, &mut app);
        }
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑截止日期",
            now + Duration::from_millis(32),
        );
        now += Duration::from_millis(64);
        assert_eq!(
            app.state.active_chip(task_id),
            Some(InlineChipKind::DueDate)
        );
        for _ in 0..20 {
            now += Duration::from_millis(32);
            ctx.input.time = Some(now);
            let out = ctx.frame(&mut target, &mut app);
            if !out.repaint {
                break;
            }
        }
        assert_30_idle_zero_repaint(
            "inline-due-popover-open",
            &mut ctx,
            &mut target,
            &mut app,
            &mut now,
        );
    }

    #[test]
    fn offscreen_programmatic_chip_popover_and_flush_closes_cleanly() {
        let task_id = Uuid::new_v4();
        let proj_id = Uuid::new_v4();
        let mut app = InlineCardHarness::new(make_task_item(task_id, "程序化弹层与刷写验证"));
        app.projects = vec![make_project_summary(
            proj_id,
            "自动化项目",
            ProjectStatus::Active,
        )];

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(680.0, 560.0, 1.0).expect("offscreen init");
        settle_frames(&mut ctx, &mut target, &mut app);

        let t0 = Instant::now();
        // Enter dirty title edit, then open Project chip programmatically -> title is flushed first!
        let _ = app.state.begin_title_edit(task_id, "程序化弹层与刷写验证");
        app.state.title_session_mut().unwrap().draft = "已刷写标题".to_string();
        let flushed = app
            .state
            .open_chip_popover(task_id, InlineChipKind::Project, None);
        assert_eq!(
            flushed,
            vec![InlineEditCommit::Title {
                task_id,
                title: "已刷写标题".to_string(),
            }]
        );
        assert!(!app.state.is_editing_title(task_id));
        assert_eq!(
            app.state.active_chip(task_id),
            Some(InlineChipKind::Project)
        );

        ctx.input.time = Some(t0);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(find_node_bounds(&ctx, Role::Button, "选择项目：自动化项目").is_some());

        // Selecting project closes programmatic popover and emits Project commit.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "选择项目：自动化项目",
            t0 + Duration::from_millis(50),
        );
        assert_eq!(app.state.active_chip(task_id), None);
        assert_eq!(
            app.commits,
            vec![InlineEditCommit::Project {
                task_id,
                project_id: Some(proj_id),
            }]
        );
    }

    #[test]
    fn opt17_inline_planned_chip_popover_commits_and_30_frame_steady_repaint() {
        use super::InlinePlannedCommit;

        let task_id = Uuid::new_v4();
        let mut item = make_task_item(task_id, "行内计划芯片验证");
        item.task.planned_at = Some(normalize_defer_at("2026-12-05T09:00").unwrap());
        item.effective.effective_planned_at = item.task.planned_at.clone();

        let mut target = Offscreen::new(760.0, 520.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut app = InlineCardHarness::new(item);

        let mut t = Instant::now();
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        // Planned chip renders and opens its anchored popover.
        assert!(find_node_bounds(&ctx, Role::Button, "行内编辑计划日期").is_some());
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内编辑计划日期",
            t + Duration::from_millis(40),
        );
        assert_eq!(
            app.state.active_chip(task_id),
            Some(InlineChipKind::PlannedDate)
        );
        assert!(find_node_bounds(&ctx, Role::TextInput, "行内计划日期输入").is_some());

        // Clicking `行内计划：今天` preserves 09:00 custom wall clock and emits InlinePlannedCommit.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "行内计划：今天",
            t + Duration::from_millis(80),
        );
        assert_eq!(app.state.active_chip(task_id), None);
        assert_eq!(
            app.state.take_planned_commits(),
            vec![InlinePlannedCommit {
                task_id,
                planned_at: Some(normalize_defer_at("2026-12-08T09:00").unwrap()),
            }]
        );

        // 30 consecutive idle frames must report repaint == false.
        t += Duration::from_millis(120);
        for frame_idx in 0..30 {
            t += Duration::from_millis(16);
            ctx.input.time = Some(t);
            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn);
            assert!(
                !out.repaint,
                "frame #{frame_idx}: steady-state inline card with Planned chip must not request repaint"
            );
        }
    }

    #[test]
    fn opt17_inline_planned_popover_natural_language_and_clear() {
        use super::InlinePlannedCommit;

        let task_id = Uuid::new_v4();
        let item = make_task_item(task_id, "自然语言计划输入");
        let mut target = Offscreen::new(760.0, 520.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_dark_theme());
        let mut app = InlineCardHarness::new(item);

        let mut t = Instant::now();
        app.state
            .open_chip_popover(task_id, InlineChipKind::PlannedDate, None);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        // Type shorthand "+2d" and press Enter -> resolves to 2026-12-10 00:00.
        t += Duration::from_millis(30);
        ctx.input.text = "+2d".to_string();
        ctx.input.push_key(Key::Enter);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        assert_eq!(app.state.active_chip(task_id), None);
        assert_eq!(
            app.state.take_planned_commits(),
            vec![InlinePlannedCommit {
                task_id,
                planned_at: Some(normalize_defer_at("2026-12-10T00:00").unwrap()),
            }]
        );
    }
}
