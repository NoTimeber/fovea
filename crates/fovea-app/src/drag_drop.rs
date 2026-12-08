//! Mouse drag-and-drop state machine, drop-zone hit-testing, and visual feedback (`F-13`).
//!
//! Designed for CPUI 0.1.3's immediate-mode, multi-pass frame pipeline:
//! - **Click & text-selection safety**: primary press enters [`DragPhase::Pending`] and only
//!   promotes to [`DragPhase::Active`] once pointer travel reaches [`DRAG_THRESHOLD_PX`] (`6.0px`),
//!   with explicit child-widget exclusion (`track_draggable_excluding`) so clicks, completion
//!   circles, double-click edits, and `TextInput` drag selections are never hijacked.
//! - **Zero-flicker double-buffered bounds**: drop zones from the previous pass resolve
//!   highlighting during [`DragDropState::begin_frame`], while fresh bounds registered during the
//!   current pass resolve final drop commands and overlays in [`DragDropState::end_frame`].
//! - **Zero idle overhead**: when `!state.is_dragging()`, no overlays are declared, no `HashMap`
//!   writes occur, and `ui.request_repaint()` is never called — keeping resting 30-frame runs at
//!   `repaint == false` and zero SQLite I/O.

use std::collections::{HashMap, HashSet};

use chrono::{Datelike, NaiveDate, NaiveDateTime, NaiveTime};
use cpui::{Color, CursorIcon, Font, IconName, Key, Place, Rect, Response, Style, Ui};
use fovea_core::{Folder, ScheduleKind};
use uuid::Uuid;

/// Minimum Euclidean pointer travel (in logical pixels) required to promote a press into an
/// active drag, separating deliberate drags from clicks, double-clicks, and micro-jitter.
pub const DRAG_THRESHOLD_PX: f32 = 6.0;

/// Signature indigo drop indicator accent in light mode (`#635BFF`).
pub const DROP_ACCENT_LIGHT: Color = Color::hex(0x635BFF);

/// Signature indigo drop indicator accent in dark mode (`#818CF8`).
pub const DROP_ACCENT_DARK: Color = Color::hex(0x818CF8);

/// Fraction of a folder outline row's top and bottom edges that trigger sibling reordering
/// (`Before` / `After`), leaving the middle 50% for nesting a dragged folder inside it.
pub const FOLDER_EDGE_ZONE_RATIO: f32 = 0.25;

/// Horizontal and vertical cursor offset (in logical pixels) placing the ghost card cleanly to
/// the bottom-right of the pointer so it neither obscures the drop target nor steals hover.
const GHOST_CURSOR_OFFSET: (f32, f32) = (14.0, 14.0);

/// Estimated logical size of the ghost card used only for window-edge flip avoidance.
const GHOST_ESTIMATED_SIZE: (f32, f32) = (232.0, 48.0);

/// Maximum character length rendered for an item title inside the drag ghost capsule.
const GHOST_TITLE_MAX_CHARS: usize = 24;

/// Payload describing the entity currently being dragged or queued in a pending press.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DragPayload {
    /// A task row dragged from the main list (reorder within list or drop onto project/inbox).
    Task {
        id: Uuid,
        title: String,
        current_project_id: Option<Uuid>,
        parent_task_id: Option<Uuid>,
    },
    /// A project row dragged within the secondary outline (reorder or move into a folder).
    Project {
        id: Uuid,
        title: String,
        current_folder_id: Option<Uuid>,
    },
    /// A folder row dragged within the secondary outline (reorder or nest into another folder).
    Folder {
        id: Uuid,
        title: String,
        current_parent_folder_id: Option<Uuid>,
    },
    /// A tag row dragged within the tags secondary outline (sibling reorder).
    Tag {
        id: Uuid,
        title: String,
        current_parent_tag_id: Option<Uuid>,
    },
    /// A custom perspective row dragged within the perspectives secondary outline (reorder).
    Perspective { id: Uuid, title: String },
}

impl DragPayload {
    /// Returns the dragged entity's primary UUID.
    pub const fn id(&self) -> Uuid {
        match self {
            Self::Task { id, .. }
            | Self::Project { id, .. }
            | Self::Folder { id, .. }
            | Self::Tag { id, .. }
            | Self::Perspective { id, .. } => *id,
        }
    }

    /// Returns the human-readable title displayed in the drag ghost card.
    pub fn title(&self) -> &str {
        match self {
            Self::Task { title, .. }
            | Self::Project { title, .. }
            | Self::Folder { title, .. }
            | Self::Tag { title, .. }
            | Self::Perspective { title, .. } => title.as_str(),
        }
    }

    /// Returns a concise Chinese entity kind label for fallback display when a title is blank.
    pub const fn kind_label(&self) -> &'static str {
        match self {
            Self::Task { .. } => "任务",
            Self::Project { .. } => "项目",
            Self::Folder { .. } => "文件夹",
            Self::Tag { .. } => "标签",
            Self::Perspective { .. } => "透视",
        }
    }

    /// Returns the semantic stroke icon shown inside the drag ghost capsule.
    pub const fn icon(&self) -> IconName {
        match self {
            Self::Task { .. } => IconName::Check,
            Self::Project { .. } => IconName::Folders,
            Self::Folder { .. } => IconName::Folder,
            Self::Tag { .. } => IconName::Tag,
            Self::Perspective { .. } => IconName::Layers,
        }
    }
}

/// Real-time insertion placement computed when dragging a task over a visible task row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TaskDropPlacement {
    /// Insert immediately before `target_task_id` (pointer in upper half of target row).
    Before(Uuid),
    /// Insert immediately after `target_task_id` (pointer in lower half of target row).
    After(Uuid),
}

impl TaskDropPlacement {
    /// Returns the target task UUID this placement is anchored to.
    pub const fn target_id(self) -> Uuid {
        match self {
            Self::Before(id) | Self::After(id) => id,
        }
    }

    /// Returns `true` for [`Self::After`] and `false` for [`Self::Before`].
    pub const fn place_after(self) -> bool {
        matches!(self, Self::After(_))
    }
}

/// Semantic command produced on mouse release when a valid drop target is hovered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropCommand {
    /// Reorder a task relative to a sibling task in the same `(project_id, parent_task_id)`.
    ReorderTask {
        dragged_id: Uuid,
        target_id: Uuid,
        place_after: bool,
    },
    /// Move a task into `Some(project_id)` or back into the Inbox (`None`).
    MoveTaskToProject {
        task_id: Uuid,
        project_id: Option<Uuid>,
    },
    /// Reorder a project relative to a sibling project in the same folder.
    ReorderProject {
        dragged_id: Uuid,
        target_id: Uuid,
        place_after: bool,
    },
    /// Reorder a folder relative to a sibling folder sharing the same parent folder.
    ReorderFolder {
        dragged_id: Uuid,
        target_id: Uuid,
        place_after: bool,
    },
    /// Reorder a tag relative to a sibling tag sharing the same parent tag.
    ReorderTag {
        dragged_id: Uuid,
        target_id: Uuid,
        place_after: bool,
    },
    /// Reorder a custom perspective relative to another custom perspective.
    ReorderPerspective {
        dragged_id: Uuid,
        target_id: Uuid,
        place_after: bool,
    },
    /// Move a project into `Some(folder_id)` or promote it to root level (`None`).
    MoveProjectToFolder {
        project_id: Uuid,
        folder_id: Option<Uuid>,
    },
    /// Move a folder under `Some(parent_folder_id)` or promote it to root level (`None`).
    MoveFolderToParent {
        folder_id: Uuid,
        parent_folder_id: Option<Uuid>,
    },
}

impl DropCommand {
    /// Converts a sibling reorder command into `(prev_id, next_id)` arguments matching
    /// `fovea_core::Storage::reorder_*` (`place_after == false` -> `(None, Some(target_id))`,
    /// `place_after == true` -> `(Some(target_id), None)`).
    pub const fn reorder_neighbors(&self) -> Option<(Option<Uuid>, Option<Uuid>)> {
        match *self {
            Self::ReorderTask {
                target_id,
                place_after,
                ..
            }
            | Self::ReorderProject {
                target_id,
                place_after,
                ..
            }
            | Self::ReorderFolder {
                target_id,
                place_after,
                ..
            }
            | Self::ReorderTag {
                target_id,
                place_after,
                ..
            }
            | Self::ReorderPerspective {
                target_id,
                place_after,
                ..
            } => {
                if place_after {
                    Some((Some(target_id), None))
                } else {
                    Some((None, Some(target_id)))
                }
            }
            Self::MoveTaskToProject { .. }
            | Self::MoveProjectToFolder { .. }
            | Self::MoveFolderToParent { .. } => None,
        }
    }
}

/// Which of a task's three date fields a Forecast day assigns when a task is dropped on it or
/// added from it (OmniFocus 4 Forecast setting "Add or Drag to Assign").
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum ForecastDateKind {
    /// Due date (`due_at`), the OmniFocus default.
    #[default]
    Due,
    /// Defer date (`defer_at`).
    Defer,
    /// Planned date (`planned_at`).
    Planned,
}

impl ForecastDateKind {
    /// All kinds in settings display order (`截止日期 / 推迟日期 / 计划日期`).
    pub const ALL: [Self; 3] = [Self::Due, Self::Defer, Self::Planned];

    /// Canonical wire string persisted in the SQLite `settings` table.
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::Due => "due",
            Self::Defer => "defer",
            Self::Planned => "planned",
        }
    }

    /// Strict case-insensitive parser for the canonical wire strings.
    pub fn from_str_strict(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "due" => Some(Self::Due),
            "defer" => Some(Self::Defer),
            "planned" => Some(Self::Planned),
            _ => None,
        }
    }

    /// Parser for persisted settings that falls back to [`ForecastDateKind::Due`] on empty or
    /// unrecognized strings.
    pub fn from_persisted_lossy(raw: &str) -> Self {
        Self::from_str_strict(raw).unwrap_or_default()
    }

    /// Full Simplified Chinese name of the date field (`截止日期`).
    pub const fn label(self) -> &'static str {
        match self {
            Self::Due => "截止日期",
            Self::Defer => "推迟日期",
            Self::Planned => "计划日期",
        }
    }

    /// Short Simplified Chinese name of the date field for compact hints and buttons (`截止`).
    pub const fn short_label(self) -> &'static str {
        match self {
            Self::Due => "截止",
            Self::Defer => "推迟",
            Self::Planned => "计划",
        }
    }

    /// The core schedule field this kind assigns.
    pub const fn schedule_kind(self) -> ScheduleKind {
        match self {
            Self::Due => ScheduleKind::Due,
            Self::Defer => ScheduleKind::Defer,
            Self::Planned => ScheduleKind::Planned,
        }
    }

    /// Factory default `(hour, minute)` wall-clock time for this kind. Hosts that know the
    /// user's configured default times pass an explicit time instead (see
    /// [`apply_forecast_drop_date`]).
    pub const fn default_time(self) -> (u32, u32) {
        self.schedule_kind().default_time()
    }
}

/// Modifier keys held while a drag is in progress.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub struct DropModifiers {
    /// Ctrl (Command on macOS).
    pub ctrl: bool,
    /// Alt (Option on macOS).
    pub alt: bool,
    /// Shift.
    pub shift: bool,
}

/// Resolves which date field a Forecast day drop assigns: a held modifier overrides the
/// configured `setting` (`Ctrl` = due, `Alt` = defer, `Shift` = planned, matching OmniFocus 4's
/// Command / Option / Shift). When several modifiers are held the first in that order wins.
pub const fn resolve_forecast_drop_kind(
    setting: ForecastDateKind,
    modifiers: DropModifiers,
) -> ForecastDateKind {
    if modifiers.ctrl {
        ForecastDateKind::Due
    } else if modifiers.alt {
        ForecastDateKind::Defer
    } else if modifiers.shift {
        ForecastDateKind::Planned
    } else {
        setting
    }
}

/// Companion drag-and-drop command enum for Forecast date-tile drops (`OPT-15`).
///
/// Kept alongside [`DropCommand`] so existing exhaustive callers of [`DropCommand`] remain
/// source-compatible while [`DragDropState::end_frame_with_forecast`] delivers both standard and
/// Forecast commands via [`DropReleaseOutcome`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ForecastDropCommand {
    /// Move `task_id`'s `kind` date field to `target_date`, leaving its other dates untouched
    /// (the time of day comes from [`apply_forecast_drop_date`]).
    AssignTaskDate {
        task_id: Uuid,
        target_date: NaiveDate,
        kind: ForecastDateKind,
    },
}

/// Unified command outcome emitted on drag release by [`DragDropState::end_frame_with_forecast`]
/// and [`DragDropState::on_pointer_up_with_forecast`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropReleaseOutcome {
    /// Standard workspace reorder or cross-container move command (`F-13`).
    Standard(DropCommand),
    /// Forecast date-tile date assignment command (`OPT-15`).
    Forecast(ForecastDropCommand),
}

/// Computes the new local timestamp of the `kind` date field when a task is dropped onto a
/// Forecast date tile (`OPT-15`).
///
/// - When `existing` (the task's current value of that same field) is `Some(dt)`, preserves its
///   time-of-day (`HH:MM:SS`, e.g. `18:00`) and replaces only the calendar date with `target_date`.
/// - When `existing` is `None`, uses `target_date` at [`ForecastDateKind::default_time`].
pub fn apply_forecast_drop_date(
    existing: Option<NaiveDateTime>,
    target_date: NaiveDate,
    kind: ForecastDateKind,
) -> NaiveDateTime {
    let time = existing.map(|dt| dt.time()).unwrap_or_else(|| {
        let (hour, minute) = kind.default_time();
        NaiveTime::from_hms_opt(hour, minute, 0).unwrap_or(NaiveTime::MIN)
    });
    target_date.and_time(time)
}

/// Stable identifier for a container drop target so UI rows can query highlight state cleanly.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum ContainerTargetId {
    /// Left icon rail Inbox button or outline Inbox drop zone (`project_id = None`).
    Inbox,
    /// A project row or project drop container receiving a dragged task.
    Project(Uuid),
    /// A folder row receiving a dragged project or subfolder.
    Folder(Uuid),
    /// Root-level outline container promoting a dragged project or folder out of its parent folder.
    OutlineRoot,
    /// A specific calendar date tile in the Forecast view's top horizontal date strip (`OPT-15`).
    ForecastDateTile(NaiveDate),
}

/// Semantics of a registered drop zone rectangle.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DropZoneKind {
    /// A visible task row in the central task list.
    TaskRow {
        task_id: Uuid,
        project_id: Option<Uuid>,
        parent_task_id: Option<Uuid>,
        list_index: usize,
    },
    /// Dedicated container drop zone for a project (accepts dragged tasks).
    ProjectContainer { project_id: Uuid, title: String },
    /// Container drop zone for the Inbox (left rail Inbox icon or outline Inbox entry).
    InboxContainer,
    /// A project row in the secondary outline: accepts dragged tasks as a container AND accepts
    /// sibling projects for before/after reordering.
    ProjectOutlineRow {
        project_id: Uuid,
        title: String,
        folder_id: Option<Uuid>,
        list_index: usize,
    },
    /// A folder row in the secondary outline: accepts dragged projects, accepts dragged folders
    /// (top/bottom 25% reorder, middle 50% nest with cycle prevention).
    FolderOutlineRow {
        folder_id: Uuid,
        title: String,
        parent_folder_id: Option<Uuid>,
        list_index: usize,
    },
    /// Root-level container target in the Projects/Folders outline (promotes to top level).
    OutlineRootContainer,
    /// A tag row in the Tags secondary outline (sibling reorder).
    TagOutlineRow {
        tag_id: Uuid,
        title: String,
        parent_tag_id: Option<Uuid>,
        list_index: usize,
    },
    /// A custom perspective row in the Perspectives secondary outline (reorder).
    PerspectiveOutlineRow {
        perspective_id: Uuid,
        title: String,
        list_index: usize,
    },
    /// A specific calendar day in Forecast (date-strip tile, mini-calendar cell or the `今天`
    /// shortcut row; `OPT-15`, accepts dragged tasks). `assign` is the configured date field a
    /// drop sets when no modifier key overrides it.
    ForecastDateTile {
        date: NaiveDate,
        assign: ForecastDateKind,
    },
}

/// A logical-pixel hit region registered during a frame's UI pass.
#[derive(Debug, Clone, PartialEq)]
pub struct DropZone {
    pub rect: Rect,
    pub kind: DropZoneKind,
}

/// Geometry of the horizontal indigo insertion indicator line in logical window coordinates.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DropInsertionLine {
    /// Left edge of the insertion line (typically the target row's `rect.x`).
    pub x: f32,
    /// Vertical center of the 2px insertion bar (target row's `y` or `bottom()`).
    pub y: f32,
    /// Horizontal span of the insertion line (typically the target row's `rect.w`).
    pub width: f32,
}

/// Resolved drop target currently hovered during an active drag.
#[derive(Debug, Clone, PartialEq)]
pub enum ActiveDropTarget {
    /// List/outline insertion bar indicating exact before/after reorder placement.
    InsertionLine {
        line: DropInsertionLine,
        task_placement: Option<TaskDropPlacement>,
        command: DropCommand,
    },
    /// Highlighted container row/icon receiving a cross-container move.
    Container {
        container: ContainerTargetId,
        rect: Rect,
        label: String,
        command: DropCommand,
    },
    /// Highlighted Forecast date tile receiving a dragged task to set one of its dates (`OPT-15`).
    ForecastDateTile {
        date: NaiveDate,
        rect: Rect,
        label: String,
        command: ForecastDropCommand,
    },
}

impl ActiveDropTarget {
    /// Returns the standard [`DropCommand`] if releasing here produces one.
    pub const fn command(&self) -> Option<&DropCommand> {
        match self {
            Self::InsertionLine { command, .. } | Self::Container { command, .. } => Some(command),
            Self::ForecastDateTile { .. } => None,
        }
    }

    /// Returns the [`ForecastDropCommand`] if releasing here assigns a Forecast date tile's date.
    pub const fn forecast_command(&self) -> Option<&ForecastDropCommand> {
        match self {
            Self::ForecastDateTile { command, .. } => Some(command),
            Self::InsertionLine { .. } | Self::Container { .. } => None,
        }
    }

    /// Returns the unified [`DropReleaseOutcome`] that will be emitted if the user releases here.
    pub fn release_outcome(&self) -> DropReleaseOutcome {
        match self {
            Self::InsertionLine { command, .. } | Self::Container { command, .. } => {
                DropReleaseOutcome::Standard(command.clone())
            }
            Self::ForecastDateTile { command, .. } => DropReleaseOutcome::Forecast(command.clone()),
        }
    }

    /// Formats the real-time Simplified Chinese action hint displayed inside the drag ghost card.
    pub fn action_hint(&self) -> String {
        match self {
            Self::InsertionLine { .. } => "↕ 调整顺序".to_string(),
            Self::Container { label, command, .. } => match command {
                DropCommand::MoveTaskToProject {
                    project_id: None, ..
                } => "→ 移回收件箱".to_string(),
                DropCommand::MoveTaskToProject {
                    project_id: Some(_),
                    ..
                } => format!("→ 移入项目「{}」", truncate_chars(label, 18)),
                DropCommand::MoveProjectToFolder {
                    folder_id: Some(_), ..
                }
                | DropCommand::MoveFolderToParent {
                    parent_folder_id: Some(_),
                    ..
                } => format!("→ 移入文件夹「{}」", truncate_chars(label, 18)),
                DropCommand::MoveProjectToFolder {
                    folder_id: None, ..
                }
                | DropCommand::MoveFolderToParent {
                    parent_folder_id: None,
                    ..
                } => "→ 移至顶层".to_string(),
                _ => "↕ 调整顺序".to_string(),
            },
            Self::ForecastDateTile { label, command, .. } => {
                let ForecastDropCommand::AssignTaskDate { kind, .. } = command;
                format!("{} → {label}", kind.short_label())
            }
        }
    }
}

/// Press captured on a draggable item before pointer movement exceeds [`DRAG_THRESHOLD_PX`].
#[derive(Debug, Clone, PartialEq)]
pub struct PendingDrag {
    pub payload: DragPayload,
    pub origin_pos: (f32, f32),
}

/// Active drag session after pointer movement exceeded [`DRAG_THRESHOLD_PX`].
#[derive(Debug, Clone, PartialEq)]
pub struct ActiveDrag {
    pub payload: DragPayload,
    pub origin_pos: (f32, f32),
    pub current_pos: (f32, f32),
    pub hovered_target: Option<ActiveDropTarget>,
}

/// Lifecycle phase of [`DragDropState`].
#[derive(Debug, Clone, PartialEq, Default)]
pub enum DragPhase {
    /// No press or drag in progress (zero idle overhead).
    #[default]
    Idle,
    /// Primary button pressed on a draggable item, waiting to pass [`DRAG_THRESHOLD_PX`].
    Pending(PendingDrag),
    /// Actively dragging a payload across registered drop zones.
    Active(ActiveDrag),
}

/// Immediate-mode drag-and-drop controller for Fovea task lists and outline sidebars (`F-13`).
#[derive(Debug, Clone, Default)]
pub struct DragDropState {
    phase: DragPhase,
    /// Drop zones committed at the end of the previous pass (used by `begin_frame` for 0-lag
    /// container highlights during widget declaration).
    last_frame_zones: Vec<DropZone>,
    /// Drop zones being accumulated during the current pass.
    current_frame_zones: Vec<DropZone>,
    /// Authoritative `folder_id -> parent_folder_id` lookup for cycle prevention even when
    /// intermediate folders are collapsed or scrolled off-screen.
    folder_parents: HashMap<Uuid, Option<Uuid>>,
    /// Most recent known pointer coordinates (logical pixels).
    last_pointer: Option<(f32, f32)>,
    /// Modifier keys held during the current drag; they pick the date field a Forecast day drop
    /// assigns (see [`resolve_forecast_drop_kind`]).
    held_modifiers: DropModifiers,
    /// Replaces the OS Alt-key probe when set (see [`Self::set_alt_held_override`]).
    alt_held_override: Option<bool>,
}

impl DragDropState {
    /// Creates an idle [`DragDropState`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns the current state machine phase.
    pub const fn phase(&self) -> &DragPhase {
        &self.phase
    }

    /// Returns `true` when neither a pending press nor an active drag is in progress.
    pub const fn is_idle(&self) -> bool {
        matches!(self.phase, DragPhase::Idle)
    }

    /// Returns `true` when a press was captured but movement has not reached [`DRAG_THRESHOLD_PX`].
    pub const fn is_pending(&self) -> bool {
        matches!(self.phase, DragPhase::Pending(_))
    }

    /// Returns `true` only while an active drag is underway (threshold exceeded).
    pub const fn is_dragging(&self) -> bool {
        matches!(self.phase, DragPhase::Active(_))
    }

    /// Returns the pending drag details if in [`DragPhase::Pending`].
    pub const fn pending_drag(&self) -> Option<&PendingDrag> {
        match &self.phase {
            DragPhase::Pending(pending) => Some(pending),
            _ => None,
        }
    }

    /// Returns the active drag details if in [`DragPhase::Active`].
    pub const fn active_drag(&self) -> Option<&ActiveDrag> {
        match &self.phase {
            DragPhase::Active(active) => Some(active),
            _ => None,
        }
    }

    /// Returns the payload of the currently active drag (returns `None` while `Pending` or `Idle`).
    pub const fn dragged_payload(&self) -> Option<&DragPayload> {
        match &self.phase {
            DragPhase::Active(active) => Some(&active.payload),
            _ => None,
        }
    }

    /// Returns `true` when `id` is the entity currently being actively dragged.
    pub fn is_dragging_id(&self, id: Uuid) -> bool {
        self.dragged_payload()
            .is_some_and(|payload| payload.id() == id)
    }

    /// Returns the currently hovered valid drop target during an active drag.
    pub fn hovered_target(&self) -> Option<&ActiveDropTarget> {
        self.active_drag()
            .and_then(|active| active.hovered_target.as_ref())
    }

    /// Returns the active horizontal insertion line geometry if the hovered drop target is a
    /// list/outline reorder placement.
    pub fn active_insertion_line(&self) -> Option<DropInsertionLine> {
        match self.hovered_target()? {
            ActiveDropTarget::InsertionLine { line, .. } => Some(*line),
            ActiveDropTarget::Container { .. } | ActiveDropTarget::ForecastDateTile { .. } => None,
        }
    }

    /// Returns the active [`TaskDropPlacement`] if dragging a task over a valid task-row slot.
    pub fn active_task_placement(&self) -> Option<TaskDropPlacement> {
        match self.hovered_target()? {
            ActiveDropTarget::InsertionLine { task_placement, .. } => *task_placement,
            ActiveDropTarget::Container { .. } | ActiveDropTarget::ForecastDateTile { .. } => None,
        }
    }

    /// Returns `true` when `container` is the currently highlighted drop target.
    pub fn is_container_highlighted(&self, container: ContainerTargetId) -> bool {
        match self.hovered_target() {
            Some(ActiveDropTarget::Container { container: hit, .. }) => *hit == container,
            Some(ActiveDropTarget::ForecastDateTile { date, .. }) => {
                container == ContainerTargetId::ForecastDateTile(*date)
            }
            _ => false,
        }
    }

    /// Returns the hovered Forecast date tile's [`NaiveDate`] during an active drag (`OPT-15`).
    pub fn hovered_forecast_date(&self) -> Option<NaiveDate> {
        match self.hovered_target()? {
            ActiveDropTarget::ForecastDateTile { date, .. } => Some(*date),
            _ => None,
        }
    }

    /// Returns the date field that releasing over the hovered Forecast date tile would assign,
    /// with the held modifier keys already applied.
    pub fn hovered_forecast_date_kind(&self) -> Option<ForecastDateKind> {
        match self.hovered_target()?.forecast_command()? {
            ForecastDropCommand::AssignTaskDate { kind, .. } => Some(*kind),
        }
    }

    /// Returns the modifier keys recorded for the current drag.
    pub const fn held_modifiers(&self) -> DropModifiers {
        self.held_modifiers
    }

    /// Records the held modifier keys and refreshes the hovered drop target (for headless
    /// callers and unit tests; [`Self::begin_frame`] and [`Self::end_frame_with_forecast`] read
    /// them from the live input on every pass of a pending or active drag).
    pub fn set_held_modifiers(&mut self, modifiers: DropModifiers) {
        self.held_modifiers = modifiers;
        self.refresh_active_target();
    }

    /// Overrides whether Alt counts as held instead of asking the OS (`None` restores the OS
    /// probe). CPUI 0.1.3's `Input` reports only Shift and Ctrl/Cmd as held state, so headless
    /// hosts and tests inject Alt here.
    pub fn set_alt_held_override(&mut self, alt_held: Option<bool>) {
        self.alt_held_override = alt_held;
    }

    /// Returns the live Simplified Chinese action hint for the active drag ghost card.
    pub fn action_hint(&self) -> Option<String> {
        let active = self.active_drag()?;
        Some(match &active.hovered_target {
            Some(target) => target.action_hint(),
            None => "拖动到目标位置释放（Esc 取消）".to_string(),
        })
    }

    /// Cancels any pending or active drag immediately without emitting a [`DropCommand`].
    ///
    /// Returns `true` if a pending or active drag was cleared.
    pub fn cancel(&mut self) -> bool {
        let was_active = !matches!(self.phase, DragPhase::Idle);
        self.phase = DragPhase::Idle;
        was_active
    }

    /// Cancels any pending or active drag when the application window loses focus (`focused == false`).
    ///
    /// Returns `true` if a drag was cancelled.
    pub fn handle_window_focus(&mut self, focused: bool) -> bool {
        if !focused { self.cancel() } else { false }
    }

    /// Synchronizes the authoritative folder parent hierarchy from cached [`Folder`] records so
    /// cycle checks catch descendants even inside collapsed or scrolled-out folders.
    pub fn sync_folder_parents(&mut self, folders: &[Folder]) {
        self.folder_parents.clear();
        self.folder_parents.reserve(folders.len());
        for folder in folders {
            self.folder_parents
                .insert(folder.id, folder.parent_folder_id);
        }
    }

    /// Replaces the folder parent map directly (useful for lightweight callers and unit tests).
    pub fn set_folder_parent_map(&mut self, parents: HashMap<Uuid, Option<Uuid>>) {
        self.folder_parents = parents;
    }

    /// Clears all registered drop zones across both buffers.
    pub fn clear_drop_zones(&mut self) {
        self.current_frame_zones.clear();
        self.last_frame_zones.clear();
    }

    /// Registers a drop zone rectangle for the current pass, skipping empty/unlaid-out rects.
    pub fn register_drop_zone(&mut self, rect: Rect, kind: DropZoneKind) {
        if rect.w <= 0.0 || rect.h <= 0.0 {
            return;
        }
        self.current_frame_zones.push(DropZone { rect, kind });
    }

    /// Commits zones accumulated in the current pass into the active hit-test buffer and
    /// refreshes `hovered_target` if a drag is active.
    pub fn commit_registered_zones(&mut self) {
        std::mem::swap(&mut self.last_frame_zones, &mut self.current_frame_zones);
        self.current_frame_zones.clear();
        self.refresh_active_target();
    }

    /// Enters [`DragPhase::Pending`] for `payload` anchored at `origin_pos`.
    pub fn begin_pending(&mut self, payload: DragPayload, origin_pos: (f32, f32)) {
        self.last_pointer = Some(origin_pos);
        self.phase = DragPhase::Pending(PendingDrag {
            payload,
            origin_pos,
        });
    }

    /// Observes a draggable widget's [`Response`] on the current CPUI pass and enters
    /// [`DragPhase::Pending`] when the primary button is freshly pressed on it.
    ///
    /// Returns `true` if this call entered [`DragPhase::Pending`].
    pub fn track_draggable(
        &mut self,
        ui: &Ui<'_>,
        response: &Response,
        payload: impl FnOnce() -> DragPayload,
    ) -> bool {
        self.track_draggable_excluding(ui, response, &[], payload)
    }

    /// Like [`Self::track_draggable`], but suppresses drag initiation whenever any interactive
    /// child widget in `excluded` (such as a completion circle, flag button, or inline
    /// `TextInput`) owns the pointer press/hover — guaranteeing clicks and text selection inside
    /// row controls are never disturbed.
    pub fn track_draggable_excluding(
        &mut self,
        ui: &Ui<'_>,
        response: &Response,
        excluded: &[&Response],
        payload: impl FnOnce() -> DragPayload,
    ) -> bool {
        let input = ui.input();
        if !input.pressed || input.secondary || input.cancel {
            return false;
        }
        if !self.is_idle() || !response.pressed() {
            return false;
        }
        if excluded
            .iter()
            .any(|child| child.pressed() || child.hovered())
        {
            return false;
        }
        let Some(origin_pos) = input.pointer else {
            return false;
        };
        if !response.rect().contains(origin_pos.0, origin_pos.1) {
            return false;
        }
        self.begin_pending(payload(), origin_pos);
        true
    }

    /// Begins a CPUI UI pass: clears the per-pass zone accumulator and updates drag phase against
    /// the previous pass's committed drop zones so container highlights render with zero lag.
    ///
    /// When idle, performs minimal work and never requests a repaint.
    pub fn begin_frame(&mut self, ui: &Ui<'_>) {
        self.current_frame_zones.clear();

        let input = ui.input();
        if let Some(pos) = input.pointer {
            self.last_pointer = Some(pos);
        }

        if self.is_idle() {
            return;
        }

        // Escape, system cancel, or right-click cancels any pending/active drag immediately.
        if input.cancel || input.secondary || input.keys.contains(&Key::Escape) {
            self.cancel();
            return;
        }

        // Guard against missed mouse-up outside the window (stale drag recovery).
        if !input.down && !input.released && !input.pressed {
            self.cancel();
            return;
        }

        self.held_modifiers = self.read_held_modifiers(ui);
        if let Some(pos) = input.pointer {
            self.advance_pointer_position(pos);
        } else {
            self.refresh_active_target();
        }
    }

    /// Finishes a CPUI UI pass: commits newly registered drop zones, refreshes the active drop
    /// target, updates the cursor icon while actively dragging, and returns `Some(DropCommand)`
    /// once when the primary mouse button is released over a standard drop target.
    pub fn end_frame(&mut self, ui: &mut Ui<'_>) -> Option<DropCommand> {
        match self.end_frame_with_forecast(ui)? {
            DropReleaseOutcome::Standard(cmd) => Some(cmd),
            DropReleaseOutcome::Forecast(_) => None,
        }
    }

    /// Finishes a CPUI UI pass while surfacing both standard workspace [`DropCommand`]s and
    /// Forecast date-tile [`ForecastDropCommand`]s via [`DropReleaseOutcome`] (`OPT-15`).
    pub fn end_frame_with_forecast(&mut self, ui: &mut Ui<'_>) -> Option<DropReleaseOutcome> {
        std::mem::swap(&mut self.last_frame_zones, &mut self.current_frame_zones);
        self.current_frame_zones.clear();

        if self.is_idle() {
            return None;
        }

        let input = ui.input();
        let cancel_requested = input.cancel || input.secondary || input.keys.contains(&Key::Escape);
        let released = input.released;
        let down = input.down;
        let pressed = input.pressed;
        let pointer = input.pointer.or(self.last_pointer);

        if cancel_requested {
            self.cancel();
            return None;
        }

        // Read the modifiers before resolving the target so a release on this pass assigns the
        // date field chosen by the keys held at drop time.
        self.held_modifiers = self.read_held_modifiers(ui);
        if let Some(pos) = pointer {
            self.advance_pointer_position(pos);
        } else {
            self.refresh_active_target();
        }

        if released {
            return self.take_release_outcome();
        }

        if !down && !pressed {
            self.cancel();
            return None;
        }

        if self.is_dragging() {
            ui.set_cursor(CursorIcon::Grabbing);
        }

        None
    }

    /// Pure coordinate-driven pointer move handler (for headless callers and unit tests).
    ///
    /// Promotes [`DragPhase::Pending`] to [`DragPhase::Active`] once Euclidean travel reaches
    /// [`DRAG_THRESHOLD_PX`], updates `current_pos`, and recomputes `hovered_target`.
    pub fn on_pointer_move(&mut self, pos: (f32, f32), primary_down: bool) {
        self.last_pointer = Some(pos);
        if self.is_idle() {
            return;
        }
        if !primary_down {
            self.cancel();
            return;
        }
        self.advance_pointer_position(pos);
    }

    /// Pure coordinate-driven pointer release handler (for headless callers and unit tests).
    ///
    /// Resolves the final drop target at `pos`, resets state to [`DragPhase::Idle`], and returns
    /// `Some(DropCommand)` only when an active drag ends over a valid standard drop target.
    pub fn on_pointer_up(&mut self, pos: (f32, f32)) -> Option<DropCommand> {
        match self.on_pointer_up_with_forecast(pos)? {
            DropReleaseOutcome::Standard(cmd) => Some(cmd),
            DropReleaseOutcome::Forecast(_) => None,
        }
    }

    /// Pure coordinate-driven pointer release handler surfacing both standard [`DropCommand`]s
    /// and [`ForecastDropCommand`]s (`OPT-15`).
    pub fn on_pointer_up_with_forecast(&mut self, pos: (f32, f32)) -> Option<DropReleaseOutcome> {
        self.last_pointer = Some(pos);
        if self.is_idle() {
            return None;
        }
        if matches!(self.phase, DragPhase::Active(_)) {
            self.advance_pointer_position(pos);
        }
        self.take_release_outcome()
    }

    /// Pure keyboard Escape handler: cancels any pending/active drag without side effects.
    pub fn on_escape_key(&mut self) -> bool {
        self.cancel()
    }

    /// Reads the modifier keys held on this pass: Ctrl/Cmd and Shift from CPUI's input, Alt from
    /// [`Self::set_alt_held_override`] or else the OS.
    fn read_held_modifiers(&self, ui: &Ui<'_>) -> DropModifiers {
        let input = ui.input();
        DropModifiers {
            ctrl: input.command,
            alt: self.alt_held_override.unwrap_or_else(os_alt_key_held),
            shift: input.shift,
        }
    }

    fn active_zones(&self) -> &[DropZone] {
        if !self.current_frame_zones.is_empty() {
            &self.current_frame_zones
        } else {
            &self.last_frame_zones
        }
    }

    fn advance_pointer_position(&mut self, pos: (f32, f32)) {
        match &self.phase {
            DragPhase::Idle => {}
            DragPhase::Pending(pending) => {
                if pointer_distance(pending.origin_pos, pos) >= DRAG_THRESHOLD_PX {
                    let payload = pending.payload.clone();
                    let origin_pos = pending.origin_pos;
                    let hovered_target = self.resolve_drop_target(&payload, pos);
                    self.phase = DragPhase::Active(ActiveDrag {
                        payload,
                        origin_pos,
                        current_pos: pos,
                        hovered_target,
                    });
                }
            }
            DragPhase::Active(active) => {
                let payload = active.payload.clone();
                let hovered_target = self.resolve_drop_target(&payload, pos);
                if let DragPhase::Active(state) = &mut self.phase {
                    state.current_pos = pos;
                    state.hovered_target = hovered_target;
                }
            }
        }
    }

    fn refresh_active_target(&mut self) {
        let Some((payload, pos)) = (match &self.phase {
            DragPhase::Active(active) => Some((active.payload.clone(), active.current_pos)),
            _ => None,
        }) else {
            return;
        };
        let hovered_target = self.resolve_drop_target(&payload, pos);
        if let DragPhase::Active(active) = &mut self.phase {
            active.hovered_target = hovered_target;
        }
    }

    fn take_release_outcome(&mut self) -> Option<DropReleaseOutcome> {
        let phase = std::mem::take(&mut self.phase);
        match phase {
            DragPhase::Active(active) => active.hovered_target.map(|t| t.release_outcome()),
            DragPhase::Idle | DragPhase::Pending(_) => None,
        }
    }

    fn resolve_drop_target(
        &self,
        payload: &DragPayload,
        pos: (f32, f32),
    ) -> Option<ActiveDropTarget> {
        let zones = self.active_zones();
        match payload {
            DragPayload::Task {
                id,
                current_project_id,
                parent_task_id,
                ..
            } => self.resolve_task_drop(zones, *id, *current_project_id, *parent_task_id, pos),
            DragPayload::Project {
                id,
                current_folder_id,
                ..
            } => self.resolve_project_drop(zones, *id, *current_folder_id, pos),
            DragPayload::Folder {
                id,
                current_parent_folder_id,
                ..
            } => self.resolve_folder_drop(zones, *id, *current_parent_folder_id, pos),
            DragPayload::Tag {
                id,
                current_parent_tag_id,
                ..
            } => self.resolve_tag_drop(zones, *id, *current_parent_tag_id, pos),
            DragPayload::Perspective { id, .. } => self.resolve_perspective_drop(zones, *id, pos),
        }
    }

    fn resolve_task_drop(
        &self,
        zones: &[DropZone],
        dragged_id: Uuid,
        current_project_id: Option<Uuid>,
        parent_task_id: Option<Uuid>,
        pos: (f32, f32),
    ) -> Option<ActiveDropTarget> {
        // 1. Container drop targets (Inbox rail/outline & Project rows/containers) take priority.
        for zone in zones {
            if !zone.rect.contains(pos.0, pos.1) {
                continue;
            }
            match &zone.kind {
                DropZoneKind::InboxContainer => {
                    current_project_id?;
                    return Some(ActiveDropTarget::Container {
                        container: ContainerTargetId::Inbox,
                        rect: zone.rect,
                        label: "收件箱".to_string(),
                        command: DropCommand::MoveTaskToProject {
                            task_id: dragged_id,
                            project_id: None,
                        },
                    });
                }
                DropZoneKind::ProjectContainer { project_id, title }
                | DropZoneKind::ProjectOutlineRow {
                    project_id, title, ..
                } => {
                    if current_project_id == Some(*project_id) {
                        return None;
                    }
                    return Some(ActiveDropTarget::Container {
                        container: ContainerTargetId::Project(*project_id),
                        rect: zone.rect,
                        label: title.clone(),
                        command: DropCommand::MoveTaskToProject {
                            task_id: dragged_id,
                            project_id: Some(*project_id),
                        },
                    });
                }
                DropZoneKind::ForecastDateTile {
                    date: target_date,
                    assign,
                } => {
                    return Some(ActiveDropTarget::ForecastDateTile {
                        date: *target_date,
                        rect: zone.rect,
                        label: format!("{}月{}日", target_date.month(), target_date.day()),
                        command: ForecastDropCommand::AssignTaskDate {
                            task_id: dragged_id,
                            target_date: *target_date,
                            kind: resolve_forecast_drop_kind(*assign, self.held_modifiers),
                        },
                    });
                }
                _ => {}
            }
        }

        // 2. Same-sibling task list reorder (upper half = Before, lower half = After).
        let dragged_index = zones.iter().find_map(|z| match z.kind {
            DropZoneKind::TaskRow {
                task_id,
                project_id,
                parent_task_id: row_parent,
                list_index,
            } if task_id == dragged_id
                && project_id == current_project_id
                && row_parent == parent_task_id =>
            {
                Some(list_index)
            }
            _ => None,
        });

        for zone in zones {
            let DropZoneKind::TaskRow {
                task_id: target_id,
                project_id,
                parent_task_id: row_parent,
                list_index: target_index,
            } = zone.kind
            else {
                continue;
            };
            if !zone.rect.contains(pos.0, pos.1) {
                continue;
            }
            if project_id != current_project_id || row_parent != parent_task_id {
                return None;
            }
            let place_after = pos.1 >= zone.rect.y + zone.rect.h * 0.5;
            if is_noop_reorder(
                dragged_id,
                dragged_index,
                target_id,
                target_index,
                place_after,
            ) {
                return None;
            }
            let placement = if place_after {
                TaskDropPlacement::After(target_id)
            } else {
                TaskDropPlacement::Before(target_id)
            };
            let line_y = if place_after {
                zone.rect.bottom()
            } else {
                zone.rect.y
            };
            return Some(ActiveDropTarget::InsertionLine {
                line: DropInsertionLine {
                    x: zone.rect.x,
                    y: line_y,
                    width: zone.rect.w,
                },
                task_placement: Some(placement),
                command: DropCommand::ReorderTask {
                    dragged_id,
                    target_id,
                    place_after,
                },
            });
        }

        None
    }

    fn resolve_project_drop(
        &self,
        zones: &[DropZone],
        dragged_id: Uuid,
        current_folder_id: Option<Uuid>,
        pos: (f32, f32),
    ) -> Option<ActiveDropTarget> {
        // 1. Dropping onto a folder moves the project into that folder.
        for zone in zones {
            if !zone.rect.contains(pos.0, pos.1) {
                continue;
            }
            match &zone.kind {
                DropZoneKind::FolderOutlineRow {
                    folder_id, title, ..
                } => {
                    if current_folder_id == Some(*folder_id) {
                        return None;
                    }
                    return Some(ActiveDropTarget::Container {
                        container: ContainerTargetId::Folder(*folder_id),
                        rect: zone.rect,
                        label: title.clone(),
                        command: DropCommand::MoveProjectToFolder {
                            project_id: dragged_id,
                            folder_id: Some(*folder_id),
                        },
                    });
                }
                DropZoneKind::OutlineRootContainer => {
                    current_folder_id?;
                    return Some(ActiveDropTarget::Container {
                        container: ContainerTargetId::OutlineRoot,
                        rect: zone.rect,
                        label: "顶层".to_string(),
                        command: DropCommand::MoveProjectToFolder {
                            project_id: dragged_id,
                            folder_id: None,
                        },
                    });
                }
                _ => {}
            }
        }

        // 2. Sibling project reorder within the same folder.
        let dragged_index = zones.iter().find_map(|z| match z.kind {
            DropZoneKind::ProjectOutlineRow {
                project_id,
                folder_id,
                list_index,
                ..
            } if project_id == dragged_id && folder_id == current_folder_id => Some(list_index),
            _ => None,
        });

        for zone in zones {
            let DropZoneKind::ProjectOutlineRow {
                project_id: target_id,
                folder_id,
                list_index: target_index,
                ..
            } = zone.kind
            else {
                continue;
            };
            if !zone.rect.contains(pos.0, pos.1) {
                continue;
            }
            if folder_id != current_folder_id {
                return None;
            }
            let place_after = pos.1 >= zone.rect.y + zone.rect.h * 0.5;
            if is_noop_reorder(
                dragged_id,
                dragged_index,
                target_id,
                target_index,
                place_after,
            ) {
                return None;
            }
            let line_y = if place_after {
                zone.rect.bottom()
            } else {
                zone.rect.y
            };
            return Some(ActiveDropTarget::InsertionLine {
                line: DropInsertionLine {
                    x: zone.rect.x,
                    y: line_y,
                    width: zone.rect.w,
                },
                task_placement: None,
                command: DropCommand::ReorderProject {
                    dragged_id,
                    target_id,
                    place_after,
                },
            });
        }

        None
    }

    fn resolve_folder_drop(
        &self,
        zones: &[DropZone],
        dragged_id: Uuid,
        current_parent_folder_id: Option<Uuid>,
        pos: (f32, f32),
    ) -> Option<ActiveDropTarget> {
        let dragged_index = zones.iter().find_map(|z| match z.kind {
            DropZoneKind::FolderOutlineRow {
                folder_id,
                parent_folder_id,
                list_index,
                ..
            } if folder_id == dragged_id && parent_folder_id == current_parent_folder_id => {
                Some(list_index)
            }
            _ => None,
        });

        for zone in zones {
            if !zone.rect.contains(pos.0, pos.1) {
                continue;
            }
            match &zone.kind {
                DropZoneKind::OutlineRootContainer => {
                    current_parent_folder_id?;
                    return Some(ActiveDropTarget::Container {
                        container: ContainerTargetId::OutlineRoot,
                        rect: zone.rect,
                        label: "顶层".to_string(),
                        command: DropCommand::MoveFolderToParent {
                            folder_id: dragged_id,
                            parent_folder_id: None,
                        },
                    });
                }
                DropZoneKind::FolderOutlineRow {
                    folder_id: target_id,
                    title,
                    parent_folder_id: target_parent,
                    list_index: target_index,
                } => {
                    if *target_id == dragged_id {
                        return None;
                    }
                    let rel_y = (pos.1 - zone.rect.y) / zone.rect.h.max(f32::EPSILON);
                    let in_top_edge = rel_y < FOLDER_EDGE_ZONE_RATIO;
                    let in_bottom_edge = rel_y > (1.0 - FOLDER_EDGE_ZONE_RATIO);

                    if (in_top_edge || in_bottom_edge) && *target_parent == current_parent_folder_id
                    {
                        let place_after = in_bottom_edge;
                        if is_noop_reorder(
                            dragged_id,
                            dragged_index,
                            *target_id,
                            *target_index,
                            place_after,
                        ) {
                            return None;
                        }
                        let line_y = if place_after {
                            zone.rect.bottom()
                        } else {
                            zone.rect.y
                        };
                        return Some(ActiveDropTarget::InsertionLine {
                            line: DropInsertionLine {
                                x: zone.rect.x,
                                y: line_y,
                                width: zone.rect.w,
                            },
                            task_placement: None,
                            command: DropCommand::ReorderFolder {
                                dragged_id,
                                target_id: *target_id,
                                place_after,
                            },
                        });
                    }

                    // Middle band (or non-sibling folder): attempt nesting with cycle guard.
                    if current_parent_folder_id == Some(*target_id) {
                        return None;
                    }
                    if self.would_create_folder_cycle(zones, dragged_id, *target_id) {
                        return None;
                    }
                    return Some(ActiveDropTarget::Container {
                        container: ContainerTargetId::Folder(*target_id),
                        rect: zone.rect,
                        label: title.clone(),
                        command: DropCommand::MoveFolderToParent {
                            folder_id: dragged_id,
                            parent_folder_id: Some(*target_id),
                        },
                    });
                }
                _ => {}
            }
        }

        None
    }

    fn resolve_tag_drop(
        &self,
        zones: &[DropZone],
        dragged_id: Uuid,
        current_parent_tag_id: Option<Uuid>,
        pos: (f32, f32),
    ) -> Option<ActiveDropTarget> {
        let dragged_index = zones.iter().find_map(|z| match z.kind {
            DropZoneKind::TagOutlineRow {
                tag_id,
                parent_tag_id,
                list_index,
                ..
            } if tag_id == dragged_id && parent_tag_id == current_parent_tag_id => Some(list_index),
            _ => None,
        });

        for zone in zones {
            let DropZoneKind::TagOutlineRow {
                tag_id: target_id,
                parent_tag_id,
                list_index: target_index,
                ..
            } = zone.kind
            else {
                continue;
            };
            if !zone.rect.contains(pos.0, pos.1) {
                continue;
            }
            if parent_tag_id != current_parent_tag_id {
                return None;
            }
            let place_after = pos.1 >= zone.rect.y + zone.rect.h * 0.5;
            if is_noop_reorder(
                dragged_id,
                dragged_index,
                target_id,
                target_index,
                place_after,
            ) {
                return None;
            }
            let line_y = if place_after {
                zone.rect.bottom()
            } else {
                zone.rect.y
            };
            return Some(ActiveDropTarget::InsertionLine {
                line: DropInsertionLine {
                    x: zone.rect.x,
                    y: line_y,
                    width: zone.rect.w,
                },
                task_placement: None,
                command: DropCommand::ReorderTag {
                    dragged_id,
                    target_id,
                    place_after,
                },
            });
        }

        None
    }

    fn resolve_perspective_drop(
        &self,
        zones: &[DropZone],
        dragged_id: Uuid,
        pos: (f32, f32),
    ) -> Option<ActiveDropTarget> {
        let dragged_index = zones.iter().find_map(|z| match z.kind {
            DropZoneKind::PerspectiveOutlineRow {
                perspective_id,
                list_index,
                ..
            } if perspective_id == dragged_id => Some(list_index),
            _ => None,
        });

        for zone in zones {
            let DropZoneKind::PerspectiveOutlineRow {
                perspective_id: target_id,
                list_index: target_index,
                ..
            } = zone.kind
            else {
                continue;
            };
            if !zone.rect.contains(pos.0, pos.1) {
                continue;
            }
            let place_after = pos.1 >= zone.rect.y + zone.rect.h * 0.5;
            if is_noop_reorder(
                dragged_id,
                dragged_index,
                target_id,
                target_index,
                place_after,
            ) {
                return None;
            }
            let line_y = if place_after {
                zone.rect.bottom()
            } else {
                zone.rect.y
            };
            return Some(ActiveDropTarget::InsertionLine {
                line: DropInsertionLine {
                    x: zone.rect.x,
                    y: line_y,
                    width: zone.rect.w,
                },
                task_placement: None,
                command: DropCommand::ReorderPerspective {
                    dragged_id,
                    target_id,
                    place_after,
                },
            });
        }

        None
    }

    fn would_create_folder_cycle(
        &self,
        zones: &[DropZone],
        dragged_folder_id: Uuid,
        target_parent_id: Uuid,
    ) -> bool {
        if dragged_folder_id == target_parent_id {
            return true;
        }
        let mut visited = HashSet::new();
        let mut cursor = Some(target_parent_id);
        while let Some(current) = cursor {
            if current == dragged_folder_id {
                return true;
            }
            if !visited.insert(current) {
                // Defensive break on already-cyclic input data.
                return true;
            }
            cursor = self
                .folder_parents
                .get(&current)
                .copied()
                .unwrap_or_else(|| {
                    zones.iter().find_map(|z| match z.kind {
                        DropZoneKind::FolderOutlineRow {
                            folder_id,
                            parent_folder_id,
                            ..
                        } if folder_id == current => Some(parent_folder_id),
                        _ => None,
                    })?
                });
        }
        false
    }
}

/// Checks whether moving `dragged_folder_id` under `target_parent_id` would create a cycle
/// (either self-parenting or nesting a folder inside one of its own descendants).
pub fn folder_would_create_cycle(
    dragged_folder_id: Uuid,
    target_parent_id: Uuid,
    folder_parents: &HashMap<Uuid, Option<Uuid>>,
) -> bool {
    if dragged_folder_id == target_parent_id {
        return true;
    }
    let mut visited = HashSet::new();
    let mut cursor = Some(target_parent_id);
    while let Some(current) = cursor {
        if current == dragged_folder_id {
            return true;
        }
        if !visited.insert(current) {
            return true;
        }
        cursor = folder_parents.get(&current).copied().flatten();
    }
    false
}

/// Returns the indigo drag-drop accent color (`#635BFF` light / `#818CF8` dark).
pub const fn drop_accent_color(is_dark: bool) -> Color {
    if is_dark {
        DROP_ACCENT_DARK
    } else {
        DROP_ACCENT_LIGHT
    }
}

/// Resolved translucent indigo highlight tokens for a hovered container drop target.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct DropHighlightColors {
    pub bg: Color,
    pub border: Color,
    pub ring: Color,
    pub accent: Color,
}

/// Returns translucent indigo highlight colors for a hovered project/folder/inbox drop container.
pub const fn drop_container_highlight_colors(is_dark: bool) -> DropHighlightColors {
    let accent = drop_accent_color(is_dark);
    if is_dark {
        DropHighlightColors {
            bg: accent.alpha(0.18),
            border: accent.alpha(0.85),
            ring: accent.alpha(0.22),
            accent,
        }
    } else {
        DropHighlightColors {
            bg: accent.alpha(0.12),
            border: accent.alpha(0.75),
            ring: accent.alpha(0.18),
            accent,
        }
    }
}

/// Decorates a container [`Style`] with a soft translucent indigo background, crisp indigo
/// border, and subtle outer halo when a dragged item hovers over it as a valid drop target.
pub fn drop_container_highlight_style(base: Style, is_dark: bool) -> Style {
    let hl = drop_container_highlight_colors(is_dark);
    base.bg(hl.bg).border(1.5, hl.border).ring(2.0, hl.ring)
}

/// Renders the 2px indigo horizontal insertion indicator bar with a crisp left ring endpoint
/// whenever `state` is actively hovering a reorder insertion slot.
///
/// Does nothing and returns `false` when `!state.is_dragging()` or no insertion line is active.
pub fn render_drop_insertion_line(ui: &mut Ui<'_>, state: &DragDropState, is_dark: bool) -> bool {
    let Some(line) = state.active_insertion_line() else {
        return false;
    };
    let width = line.width.max(24.0);
    const STRIP_H: f32 = 10.0;
    let accent = drop_accent_color(is_dark);
    let ring_center_fill = if is_dark {
        Color::hex(0x121318)
    } else {
        Color::hex(0xFFFFFF)
    };
    let origin_y = (line.y - STRIP_H * 0.5).max(0.0);

    ui.key("fovea-drag-insertion-line", |ui| {
        ui.overlay(Place::At(line.x, origin_y)).children(|ui| {
            ui.canvas(width, STRIP_H).paint(|p| {
                let (w, h) = p.size();
                let cy = h * 0.5;
                let dot_cx = 4.5;
                let bar_x = dot_cx + 3.5;
                let bar_w = (w - bar_x - 2.0).max(4.0);

                // 2px crisp indigo horizontal indicator bar.
                p.rounded(Rect::new(bar_x, cy - 1.0, bar_w, 2.0), 1.0, accent);

                // Left hollow ring endpoint matching macOS / OmniFocus 4 insertion cues.
                p.rounded(
                    Rect::new(dot_cx - 3.0, cy - 3.0, 6.0, 6.0),
                    3.0,
                    ring_center_fill,
                );
                p.circle((dot_cx, cy), 3.0, 1.8, accent);
            });
        });
    });

    true
}

/// Renders the translucent rounded shadow capsule card following the cursor during an active drag,
/// displaying the dragged item's title and live action hint (`↕ 调整顺序`,
/// `→ 移入项目「…」`, `→ 移回收件箱`, etc.).
///
/// Does nothing and returns `false` when `!state.is_dragging()`.
pub fn render_drag_ghost_overlay(ui: &mut Ui<'_>, state: &DragDropState, is_dark: bool) -> bool {
    let Some(active) = state.active_drag() else {
        return false;
    };
    let accent = drop_accent_color(is_dark);
    let (win_w, win_h) = ui.window_size();
    let (px, py) = active.current_pos;

    // Default to bottom-right of cursor; flip away from window edges so the ghost never sits
    // directly underneath the pointer coordinate.
    let mut ghost_x = px + GHOST_CURSOR_OFFSET.0;
    if ghost_x + GHOST_ESTIMATED_SIZE.0 > win_w - 8.0 {
        ghost_x = (px - GHOST_ESTIMATED_SIZE.0 - 12.0).max(8.0);
    }
    let mut ghost_y = py + GHOST_CURSOR_OFFSET.1;
    if ghost_y + GHOST_ESTIMATED_SIZE.1 > win_h - 8.0 {
        ghost_y = (py - GHOST_ESTIMATED_SIZE.1 - 12.0).max(8.0);
    }

    let raw_title = active.payload.title().trim();
    let display_title = if raw_title.is_empty() {
        format!("未命名{}", active.payload.kind_label())
    } else {
        truncate_chars(raw_title, GHOST_TITLE_MAX_CHARS)
    };
    let hint = state
        .action_hint()
        .unwrap_or_else(|| "拖动到目标位置释放（Esc 取消）".to_string());
    let has_valid_target = active.hovered_target.is_some();

    let (card_bg, title_fg, muted_fg, border_color, shadow_color) = if is_dark {
        (
            Color::hex(0x1E2028).alpha(0.94),
            Color::hex(0xF3F4F6),
            Color::hex(0x9BA2B0),
            accent.alpha(if has_valid_target { 0.80 } else { 0.45 }),
            Color::hex(0x000000).alpha(0.45),
        )
    } else {
        (
            Color::hex(0xFFFFFF).alpha(0.94),
            Color::hex(0x111827),
            Color::hex(0x6B7280),
            accent.alpha(if has_valid_target { 0.72 } else { 0.38 }),
            Color::hex(0x0F172A).alpha(0.16),
        )
    };
    let hint_fg = if has_valid_target { accent } else { muted_fg };
    let icon = active.payload.icon();

    ui.key("fovea-drag-ghost-overlay", |ui| {
        ui.overlay(Place::At(ghost_x, ghost_y))
            .px(12)
            .py(7)
            .gap(3)
            .max_w(260)
            .bg(card_bg)
            .border(1.25, border_color)
            .rounded(12)
            .shadow(14, 4, shadow_color)
            .opacity(0.95)
            .children(|ui| {
                ui.row().gap(6).items_center().children(|ui| {
                    ui.canvas(14, 14).paint(|p| {
                        p.icon(icon, Rect::new(0.0, 0.0, 14.0, 14.0), accent);
                    });
                    ui.text(&display_title)
                        .text_size(12.5)
                        .font_semibold()
                        .text_color(title_fg)
                        .truncate();
                });
                ui.canvas(216, 15).paint(|p| {
                    let font = if has_valid_target {
                        Font::ui(11.0).bold()
                    } else {
                        Font::ui(11.0)
                    };
                    p.text(font, (0.0, 1.0), &hint, hint_fg);
                });
            });
    });

    true
}

fn pointer_distance(a: (f32, f32), b: (f32, f32)) -> f32 {
    (b.0 - a.0).hypot(b.1 - a.1)
}

/// Returns whether the Alt key is currently held, asking the OS because CPUI 0.1.3's `Input`
/// reports only Shift and Ctrl/Cmd as held state.
///
/// Compiled out of unit tests so they never depend on the physical keyboard.
#[cfg(all(target_os = "windows", not(test)))]
fn os_alt_key_held() -> bool {
    const VK_MENU: i32 = 0x12;

    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetKeyState(n_virt_key: i32) -> i16;
    }

    // SAFETY: `GetKeyState` takes a plain virtual-key code and only reads the calling (UI)
    // thread's keyboard state.
    unsafe { GetKeyState(VK_MENU) < 0 }
}

/// Alt cannot be observed on this target, so an Alt-drop falls back to the configured date field.
#[cfg(not(all(target_os = "windows", not(test))))]
fn os_alt_key_held() -> bool {
    false
}

fn is_noop_reorder(
    dragged_id: Uuid,
    dragged_index: Option<usize>,
    target_id: Uuid,
    target_index: usize,
    place_after: bool,
) -> bool {
    if dragged_id == target_id {
        return true;
    }
    let Some(dragged_idx) = dragged_index else {
        return false;
    };
    if place_after {
        target_index + 1 == dragged_idx
    } else {
        dragged_idx + 1 == target_index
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

#[cfg(test)]
mod tests {
    use std::collections::HashMap;

    use cpui::{App, Color, Context, CursorIcon, Key, Offscreen, Rect, Style, Theme, Ui};
    use fovea_core::{CreateFolderInput, Storage};
    use uuid::Uuid;

    use super::{
        ActiveDropTarget, ContainerTargetId, DRAG_THRESHOLD_PX, DROP_ACCENT_DARK,
        DROP_ACCENT_LIGHT, DragDropState, DragPayload, DragPhase, DropCommand, DropModifiers,
        DropZoneKind, ForecastDateKind, TaskDropPlacement, drop_accent_color,
        drop_container_highlight_colors, drop_container_highlight_style, folder_would_create_cycle,
        render_drag_ghost_overlay, render_drop_insertion_line, resolve_forecast_drop_kind,
    };

    fn task_payload(id: Uuid, title: &str, project_id: Option<Uuid>) -> DragPayload {
        DragPayload::Task {
            id,
            title: title.to_string(),
            current_project_id: project_id,
            parent_task_id: None,
        }
    }

    /// Forecast day drop zone whose configured "添加或拖拽时设置" field is `assign`.
    fn forecast_tile(date: chrono::NaiveDate, assign: ForecastDateKind) -> DropZoneKind {
        DropZoneKind::ForecastDateTile { date, assign }
    }

    const NO_MODIFIERS: DropModifiers = DropModifiers {
        ctrl: false,
        alt: false,
        shift: false,
    };
    const CTRL: DropModifiers = DropModifiers {
        ctrl: true,
        ..NO_MODIFIERS
    };
    const ALT: DropModifiers = DropModifiers {
        alt: true,
        ..NO_MODIFIERS
    };
    const SHIFT: DropModifiers = DropModifiers {
        shift: true,
        ..NO_MODIFIERS
    };

    fn register_three_task_rows(
        state: &mut DragDropState,
        ids: [Uuid; 3],
        project_id: Option<Uuid>,
    ) {
        for (idx, task_id) in ids.into_iter().enumerate() {
            state.register_drop_zone(
                Rect::new(200.0, 20.0 + idx as f32 * 40.0, 400.0, 40.0),
                DropZoneKind::TaskRow {
                    task_id,
                    project_id,
                    parent_task_id: None,
                    list_index: idx,
                },
            );
        }
    }

    #[test]
    fn threshold_guards_against_accidental_clicks_below_six_pixels() {
        let mut state = DragDropState::new();
        let ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        register_three_task_rows(&mut state, ids, None);

        // Press on row 3 center `(300, 120)` and jitter 5px (`hypot(3, 4) == 5.0 < 6.0`).
        state.begin_pending(task_payload(ids[2], "任务三", None), (300.0, 120.0));
        assert!(state.is_pending());
        assert!(!state.is_dragging());

        state.on_pointer_move((303.0, 124.0), true);
        assert!(
            state.is_pending(),
            "movement < {DRAG_THRESHOLD_PX}px must remain Pending"
        );
        assert!(!state.is_dragging());

        // Releasing before reaching threshold produces no command and resets to Idle.
        let cmd = state.on_pointer_up((303.0, 124.0));
        assert_eq!(cmd, None);
        assert!(state.is_idle());

        // Moving exactly 6.0px activates drag immediately.
        state.begin_pending(task_payload(ids[2], "任务三", None), (300.0, 120.0));
        state.on_pointer_move((306.0, 120.0), true);
        assert!(state.is_dragging());
        assert!(state.is_dragging_id(ids[2]));
    }

    #[test]
    fn task_reorder_before_after_and_self_noop() {
        let mut state = DragDropState::new();
        let t1 = Uuid::new_v4();
        let t2 = Uuid::new_v4();
        let t3 = Uuid::new_v4();
        register_three_task_rows(&mut state, [t1, t2, t3], None);

        // Case 1: Drag row 3 (index 2) to row 1 (index 0) upper half (`y = 28` inside `[20, 60)`).
        state.begin_pending(task_payload(t3, "任务三", None), (300.0, 120.0));
        state.on_pointer_move((300.0, 28.0), true);
        assert_eq!(
            state.active_task_placement(),
            Some(TaskDropPlacement::Before(t1))
        );
        assert_eq!(state.action_hint().as_deref(), Some("↕ 调整顺序"));
        let line = state.active_insertion_line().expect("insertion line");
        assert!((line.y - 20.0).abs() < f32::EPSILON);

        let cmd_before = state.on_pointer_up((300.0, 28.0));
        assert_eq!(
            cmd_before,
            Some(DropCommand::ReorderTask {
                dragged_id: t3,
                target_id: t1,
                place_after: false,
            })
        );
        assert_eq!(
            cmd_before.as_ref().and_then(DropCommand::reorder_neighbors),
            Some((None, Some(t1)))
        );

        // Case 2: Drag row 1 (index 0) to row 2 (index 1) lower half (`y = 92` inside `[60, 100)`).
        state.begin_pending(task_payload(t1, "任务一", None), (300.0, 40.0));
        state.on_pointer_move((300.0, 92.0), true);
        assert_eq!(
            state.active_task_placement(),
            Some(TaskDropPlacement::After(t2))
        );
        let line = state.active_insertion_line().expect("insertion line");
        assert!((line.y - 100.0).abs() < f32::EPSILON);

        let cmd_after = state.on_pointer_up((300.0, 92.0));
        assert_eq!(
            cmd_after,
            Some(DropCommand::ReorderTask {
                dragged_id: t1,
                target_id: t2,
                place_after: true,
            })
        );
        assert_eq!(
            cmd_after.as_ref().and_then(DropCommand::reorder_neighbors),
            Some((Some(t2), None))
        );

        // Case 3: Drag row 3 away and back onto row 3 (itself) -> None.
        state.begin_pending(task_payload(t3, "任务三", None), (300.0, 120.0));
        state.on_pointer_move((300.0, 30.0), true);
        state.on_pointer_move((300.0, 115.0), true);
        assert_eq!(state.active_task_placement(), None);
        assert_eq!(state.on_pointer_up((300.0, 115.0)), None);

        // Case 4: Drag row 3 onto row 2 lower half (its exact current slot) -> None.
        state.begin_pending(task_payload(t3, "任务三", None), (300.0, 120.0));
        state.on_pointer_move((300.0, 90.0), true);
        assert_eq!(state.active_task_placement(), None);
        assert_eq!(state.on_pointer_up((300.0, 90.0)), None);

        // Case 5: Dragging a task over a row belonging to a different project does not reorder.
        let other_project = Uuid::new_v4();
        state.begin_pending(
            task_payload(t3, "异项目任务", Some(other_project)),
            (300.0, 120.0),
        );
        state.on_pointer_move((300.0, 28.0), true);
        assert_eq!(state.on_pointer_up((300.0, 28.0)), None);
    }

    #[test]
    fn task_drop_to_project_and_inbox_containers_with_priority_and_noop() {
        let mut state = DragDropState::new();
        let t1 = Uuid::new_v4();
        let project_id = Uuid::new_v4();

        // Register Inbox rail button, sidebar project row, and a task row.
        state.register_drop_zone(
            Rect::new(0.0, 10.0, 72.0, 60.0),
            DropZoneKind::InboxContainer,
        );
        state.register_drop_zone(
            Rect::new(72.0, 60.0, 200.0, 32.0),
            DropZoneKind::ProjectOutlineRow {
                project_id,
                title: "课程论文".to_string(),
                folder_id: None,
                list_index: 0,
            },
        );
        state.register_drop_zone(
            Rect::new(280.0, 20.0, 400.0, 40.0),
            DropZoneKind::TaskRow {
                task_id: t1,
                project_id: None,
                parent_task_id: None,
                list_index: 0,
            },
        );

        // Drag Inbox task onto sidebar project "课程论文".
        state.begin_pending(task_payload(t1, "整理参考文献", None), (350.0, 40.0));
        state.on_pointer_move((150.0, 75.0), true);
        assert!(state.is_container_highlighted(ContainerTargetId::Project(project_id)));
        assert!(!state.is_container_highlighted(ContainerTargetId::Inbox));
        assert_eq!(
            state.action_hint().as_deref(),
            Some("→ 移入项目「课程论文」")
        );
        assert_eq!(
            state.on_pointer_up((150.0, 75.0)),
            Some(DropCommand::MoveTaskToProject {
                task_id: t1,
                project_id: Some(project_id),
            })
        );

        // Dropping an Inbox task back onto Inbox is a no-op.
        state.begin_pending(task_payload(t1, "整理参考文献", None), (350.0, 40.0));
        state.on_pointer_move((36.0, 40.0), true);
        assert!(!state.is_container_highlighted(ContainerTargetId::Inbox));
        assert_eq!(state.on_pointer_up((36.0, 40.0)), None);

        // Drag project task onto Inbox icon -> MoveTaskToProject { project_id: None }.
        state.begin_pending(
            task_payload(t1, "整理参考文献", Some(project_id)),
            (350.0, 40.0),
        );
        state.on_pointer_move((36.0, 40.0), true);
        assert!(state.is_container_highlighted(ContainerTargetId::Inbox));
        assert_eq!(state.action_hint().as_deref(), Some("→ 移回收件箱"));
        assert_eq!(
            state.on_pointer_up((36.0, 40.0)),
            Some(DropCommand::MoveTaskToProject {
                task_id: t1,
                project_id: None,
            })
        );

        // Dropping a project task onto its own project is a no-op.
        state.begin_pending(
            task_payload(t1, "整理参考文献", Some(project_id)),
            (350.0, 40.0),
        );
        state.on_pointer_move((150.0, 75.0), true);
        assert_eq!(state.on_pointer_up((150.0, 75.0)), None);
    }

    #[test]
    fn container_drop_zone_takes_priority_over_overlapping_task_row() {
        let mut state = DragDropState::new();
        let t1 = Uuid::new_v4();
        let t2 = Uuid::new_v4();
        let project_id = Uuid::new_v4();

        // Register a task row first, then an overlapping project container.
        state.register_drop_zone(
            Rect::new(100.0, 40.0, 300.0, 40.0),
            DropZoneKind::TaskRow {
                task_id: t2,
                project_id: None,
                parent_task_id: None,
                list_index: 1,
            },
        );
        state.register_drop_zone(
            Rect::new(100.0, 40.0, 300.0, 40.0),
            DropZoneKind::ProjectContainer {
                project_id,
                title: "季度计划".to_string(),
            },
        );

        state.begin_pending(task_payload(t1, "拆解里程碑", None), (50.0, 50.0));
        state.on_pointer_move((150.0, 55.0), true);
        assert!(matches!(
            state.hovered_target(),
            Some(ActiveDropTarget::Container {
                container: ContainerTargetId::Project(pid),
                ..
            }) if *pid == project_id
        ));
        assert_eq!(
            state.on_pointer_up((150.0, 55.0)),
            Some(DropCommand::MoveTaskToProject {
                task_id: t1,
                project_id: Some(project_id),
            })
        );
    }

    #[test]
    fn escape_key_and_window_focus_loss_cancel_without_side_effects() {
        let mut state = DragDropState::new();
        let ids = [Uuid::new_v4(), Uuid::new_v4(), Uuid::new_v4()];
        register_three_task_rows(&mut state, ids, None);

        // Escape during active drag cancels immediately and prevents release command.
        state.begin_pending(task_payload(ids[2], "任务三", None), (300.0, 120.0));
        state.on_pointer_move((300.0, 28.0), true);
        assert!(state.is_dragging());
        assert!(state.on_escape_key());
        assert_eq!(state.phase(), &DragPhase::Idle);
        assert_eq!(state.on_pointer_up((300.0, 28.0)), None);

        // Window focus gain does not cancel; focus loss cancels immediately.
        state.begin_pending(task_payload(ids[2], "任务三", None), (300.0, 120.0));
        state.on_pointer_move((300.0, 28.0), true);
        assert!(!state.handle_window_focus(true));
        assert!(state.is_dragging());
        assert!(state.handle_window_focus(false));
        assert!(state.is_idle());
        assert_eq!(state.on_pointer_up((300.0, 28.0)), None);
    }

    #[test]
    fn folder_cycle_prevention_blocks_self_and_descendant_nesting() {
        let mut storage = Storage::open_in_memory().expect("open in-memory storage");
        let root = storage
            .create_folder(CreateFolderInput {
                title: "工作".to_string(),
                ..CreateFolderInput::default()
            })
            .expect("create root folder");
        let child = storage
            .create_folder(CreateFolderInput {
                title: "产品研发".to_string(),
                parent_folder_id: Some(root.id),
                ..CreateFolderInput::default()
            })
            .expect("create child folder");
        let grandchild = storage
            .create_folder(CreateFolderInput {
                title: "桌面端".to_string(),
                parent_folder_id: Some(child.id),
                ..CreateFolderInput::default()
            })
            .expect("create grandchild folder");
        let other = storage
            .create_folder(CreateFolderInput {
                title: "生活".to_string(),
                ..CreateFolderInput::default()
            })
            .expect("create sibling folder");

        let folders = storage.list_active_folders().expect("list folders");

        // Pure helper checks.
        let parent_map: HashMap<Uuid, Option<Uuid>> =
            folders.iter().map(|f| (f.id, f.parent_folder_id)).collect();
        assert!(folder_would_create_cycle(root.id, root.id, &parent_map));
        assert!(folder_would_create_cycle(root.id, child.id, &parent_map));
        assert!(folder_would_create_cycle(
            root.id,
            grandchild.id,
            &parent_map
        ));
        assert!(!folder_would_create_cycle(root.id, other.id, &parent_map));
        assert!(!folder_would_create_cycle(
            grandchild.id,
            root.id,
            &parent_map
        ));

        // State machine check even if intermediate `child` folder is NOT registered as a drop zone
        // (simulating a collapsed or scrolled-out ancestor).
        let mut state = DragDropState::new();
        state.sync_folder_parents(&folders);
        state.register_drop_zone(
            Rect::new(0.0, 0.0, 200.0, 32.0),
            DropZoneKind::FolderOutlineRow {
                folder_id: root.id,
                title: root.title.clone(),
                parent_folder_id: None,
                list_index: 0,
            },
        );
        state.register_drop_zone(
            Rect::new(0.0, 32.0, 200.0, 32.0),
            DropZoneKind::FolderOutlineRow {
                folder_id: grandchild.id,
                title: grandchild.title.clone(),
                parent_folder_id: Some(child.id),
                list_index: 1,
            },
        );
        state.register_drop_zone(
            Rect::new(0.0, 64.0, 200.0, 32.0),
            DropZoneKind::FolderOutlineRow {
                folder_id: other.id,
                title: other.title.clone(),
                parent_folder_id: None,
                list_index: 2,
            },
        );

        let root_payload = DragPayload::Folder {
            id: root.id,
            title: root.title.clone(),
            current_parent_folder_id: None,
        };

        // Self-nesting blocked.
        state.begin_pending(root_payload.clone(), (100.0, 16.0));
        state.on_pointer_move((100.0, 48.0), true);
        assert!(
            state.hovered_target().is_none(),
            "dropping folder onto its own descendant must be rejected"
        );
        assert_eq!(state.on_pointer_up((100.0, 48.0)), None);

        // Moving `root` into unrelated sibling `other` (middle 50% of `[64, 96)`) succeeds!
        state.begin_pending(root_payload, (100.0, 16.0));
        state.on_pointer_move((100.0, 80.0), true);
        assert!(state.is_container_highlighted(ContainerTargetId::Folder(other.id)));
        assert_eq!(state.action_hint().as_deref(), Some("→ 移入文件夹「生活」"));
        assert_eq!(
            state.on_pointer_up((100.0, 80.0)),
            Some(DropCommand::MoveFolderToParent {
                folder_id: root.id,
                parent_folder_id: Some(other.id),
            })
        );
    }

    #[test]
    fn outline_reorder_for_projects_folders_tags_and_perspectives() {
        let mut state = DragDropState::new();
        let f1 = Uuid::new_v4();
        let f2 = Uuid::new_v4();
        let p1 = Uuid::new_v4();
        let p2 = Uuid::new_v4();
        let tag1 = Uuid::new_v4();
        let tag2 = Uuid::new_v4();
        let persp1 = Uuid::new_v4();
        let persp2 = Uuid::new_v4();

        state.register_drop_zone(
            Rect::new(0.0, 0.0, 200.0, 24.0),
            DropZoneKind::OutlineRootContainer,
        );
        state.register_drop_zone(
            Rect::new(0.0, 24.0, 200.0, 32.0),
            DropZoneKind::FolderOutlineRow {
                folder_id: f1,
                title: "工作".to_string(),
                parent_folder_id: None,
                list_index: 0,
            },
        );
        state.register_drop_zone(
            Rect::new(0.0, 56.0, 200.0, 32.0),
            DropZoneKind::FolderOutlineRow {
                folder_id: f2,
                title: "学习".to_string(),
                parent_folder_id: None,
                list_index: 1,
            },
        );
        state.register_drop_zone(
            Rect::new(0.0, 88.0, 200.0, 32.0),
            DropZoneKind::ProjectOutlineRow {
                project_id: p1,
                title: "项目甲".to_string(),
                folder_id: Some(f1),
                list_index: 0,
            },
        );
        state.register_drop_zone(
            Rect::new(0.0, 120.0, 200.0, 32.0),
            DropZoneKind::ProjectOutlineRow {
                project_id: p2,
                title: "项目乙".to_string(),
                folder_id: Some(f1),
                list_index: 1,
            },
        );
        state.register_drop_zone(
            Rect::new(0.0, 160.0, 200.0, 28.0),
            DropZoneKind::TagOutlineRow {
                tag_id: tag1,
                title: "电脑".to_string(),
                parent_tag_id: None,
                list_index: 0,
            },
        );
        state.register_drop_zone(
            Rect::new(0.0, 188.0, 200.0, 28.0),
            DropZoneKind::TagOutlineRow {
                tag_id: tag2,
                title: "外出".to_string(),
                parent_tag_id: None,
                list_index: 1,
            },
        );
        state.register_drop_zone(
            Rect::new(0.0, 220.0, 200.0, 28.0),
            DropZoneKind::PerspectiveOutlineRow {
                perspective_id: persp1,
                title: "深度专注".to_string(),
                list_index: 0,
            },
        );
        state.register_drop_zone(
            Rect::new(0.0, 248.0, 200.0, 28.0),
            DropZoneKind::PerspectiveOutlineRow {
                perspective_id: persp2,
                title: "本周截止".to_string(),
                list_index: 1,
            },
        );

        // 1. Folder sibling reorder (drag f2 to top 25% of f1: `y = 26` inside `[24, 56)`).
        state.begin_pending(
            DragPayload::Folder {
                id: f2,
                title: "学习".to_string(),
                current_parent_folder_id: None,
            },
            (80.0, 72.0),
        );
        state.on_pointer_move((80.0, 26.0), true);
        assert_eq!(
            state.on_pointer_up((80.0, 26.0)),
            Some(DropCommand::ReorderFolder {
                dragged_id: f2,
                target_id: f1,
                place_after: false,
            })
        );

        // 2. Project sibling reorder (drag p2 before p1).
        state.begin_pending(
            DragPayload::Project {
                id: p2,
                title: "项目乙".to_string(),
                current_folder_id: Some(f1),
            },
            (80.0, 136.0),
        );
        state.on_pointer_move((80.0, 94.0), true);
        assert_eq!(
            state.on_pointer_up((80.0, 94.0)),
            Some(DropCommand::ReorderProject {
                dragged_id: p2,
                target_id: p1,
                place_after: false,
            })
        );

        // 3. Project moved into folder f2.
        state.begin_pending(
            DragPayload::Project {
                id: p1,
                title: "项目甲".to_string(),
                current_folder_id: Some(f1),
            },
            (80.0, 100.0),
        );
        state.on_pointer_move((80.0, 70.0), true);
        assert_eq!(
            state.on_pointer_up((80.0, 70.0)),
            Some(DropCommand::MoveProjectToFolder {
                project_id: p1,
                folder_id: Some(f2),
            })
        );

        // 4. Project promoted to root level via OutlineRootContainer.
        state.begin_pending(
            DragPayload::Project {
                id: p1,
                title: "项目甲".to_string(),
                current_folder_id: Some(f1),
            },
            (80.0, 100.0),
        );
        state.on_pointer_move((80.0, 12.0), true);
        assert_eq!(state.action_hint().as_deref(), Some("→ 移至顶层"));
        assert_eq!(
            state.on_pointer_up((80.0, 12.0)),
            Some(DropCommand::MoveProjectToFolder {
                project_id: p1,
                folder_id: None,
            })
        );

        // 5. Tag reorder (drag tag2 before tag1).
        state.begin_pending(
            DragPayload::Tag {
                id: tag2,
                title: "外出".to_string(),
                current_parent_tag_id: None,
            },
            (80.0, 200.0),
        );
        state.on_pointer_move((80.0, 166.0), true);
        assert_eq!(
            state.on_pointer_up((80.0, 166.0)),
            Some(DropCommand::ReorderTag {
                dragged_id: tag2,
                target_id: tag1,
                place_after: false,
            })
        );

        // 6. Perspective reorder (drag persp2 before persp1).
        state.begin_pending(
            DragPayload::Perspective {
                id: persp2,
                title: "本周截止".to_string(),
            },
            (80.0, 260.0),
        );
        state.on_pointer_move((80.0, 226.0), true);
        assert_eq!(
            state.on_pointer_up((80.0, 226.0)),
            Some(DropCommand::ReorderPerspective {
                dragged_id: persp2,
                target_id: persp1,
                place_after: false,
            })
        );
    }

    #[test]
    fn visual_highlight_style_light_and_dark_tokens() {
        assert_eq!(drop_accent_color(false), DROP_ACCENT_LIGHT);
        assert_eq!(drop_accent_color(true), DROP_ACCENT_DARK);

        let light_colors = drop_container_highlight_colors(false);
        let dark_colors = drop_container_highlight_colors(true);
        assert_eq!(light_colors.accent, Color::hex(0x635BFF));
        assert_eq!(dark_colors.accent, Color::hex(0x818CF8));
        assert!(light_colors.bg.a > 0.0 && light_colors.bg.a < 0.5);
        assert!(dark_colors.bg.a > 0.0 && dark_colors.bg.a < 0.5);

        let styled = drop_container_highlight_style(Style::row().rounded(6), false);
        assert_eq!(styled.background, Some(light_colors.bg));
        assert_eq!(styled.border, Some((1.5, light_colors.border)));
        assert_eq!(styled.ring, Some((2.0, light_colors.ring)));
    }

    /// Minimal CPUI harness exercising real `Offscreen` layout, pointer events, hit-testing,
    /// overlay rendering, and steady-state `repaint == false` guarantees.
    struct DragHarnessApp {
        drag_drop: DragDropState,
        tasks: Vec<(Uuid, String, Option<Uuid>)>,
        project: (Uuid, String),
        emitted: Vec<DropCommand>,
        inbox_rect: Rect,
        project_rect: Rect,
        task_rects: Vec<Rect>,
        insertion_rendered: bool,
        ghost_rendered: bool,
        inline_text: String,
        inline_button_clicks: usize,
        with_excluded_controls: bool,
        text_input_rect: Rect,
        check_button_rect: Rect,
    }

    impl DragHarnessApp {
        fn new(with_excluded_controls: bool) -> Self {
            let project_id = Uuid::new_v4();
            Self {
                drag_drop: DragDropState::new(),
                tasks: vec![
                    (Uuid::new_v4(), "任务一：起草提纲".to_string(), None),
                    (Uuid::new_v4(), "任务二：整理实验数据".to_string(), None),
                    (Uuid::new_v4(), "任务三：润色结论".to_string(), None),
                ],
                project: (project_id, "课程论文".to_string()),
                emitted: Vec::new(),
                inbox_rect: Rect::default(),
                project_rect: Rect::default(),
                task_rects: Vec::new(),
                insertion_rendered: false,
                ghost_rendered: false,
                inline_text: "行内编辑草稿内容".to_string(),
                inline_button_clicks: 0,
                with_excluded_controls,
                text_input_rect: Rect::default(),
                check_button_rect: Rect::default(),
            }
        }

        fn apply_command(&mut self, cmd: &DropCommand) {
            match *cmd {
                DropCommand::ReorderTask {
                    dragged_id,
                    target_id,
                    place_after,
                } => {
                    if let Some(from) = self.tasks.iter().position(|(id, _, _)| *id == dragged_id) {
                        let item = self.tasks.remove(from);
                        if let Some(to) = self.tasks.iter().position(|(id, _, _)| *id == target_id)
                        {
                            let insert_at = if place_after { to + 1 } else { to };
                            self.tasks.insert(insert_at, item);
                        } else {
                            self.tasks.push(item);
                        }
                    }
                }
                DropCommand::MoveTaskToProject {
                    task_id,
                    project_id,
                } => {
                    if let Some(entry) = self.tasks.iter_mut().find(|(id, _, _)| *id == task_id) {
                        entry.2 = project_id;
                    }
                }
                _ => {}
            }
        }
    }

    impl App for DragHarnessApp {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let is_dark = ui.theme().is_dark();
            self.drag_drop.begin_frame(ui);
            self.task_rects.clear();

            ui.row().fill().children(|ui| {
                // Left rail with Inbox drop container.
                ui.column()
                    .w(72)
                    .h_fill()
                    .p(8)
                    .bg(Color::hex(0xECEEF2))
                    .children(|ui| {
                        let hl = self
                            .drag_drop
                            .is_container_highlighted(ContainerTargetId::Inbox);
                        let base = Style::row()
                            .w(56)
                            .h(48)
                            .center()
                            .rounded(8)
                            .bg(Color::hex(0xE0E4EC));
                        let style = if hl {
                            drop_container_highlight_style(base, is_dark)
                        } else {
                            base
                        };
                        let (_, resp) = ui.container(style).children_with_response(|ui| {
                            ui.text("收件箱").text_size(11);
                        });
                        self.inbox_rect = resp.rect();
                        self.drag_drop
                            .register_drop_zone(resp.rect(), DropZoneKind::InboxContainer);
                    });

                // Sidebar with target Project row.
                ui.column()
                    .w(180)
                    .h_fill()
                    .p(10)
                    .bg(Color::hex(0xF7F8FA))
                    .children(|ui| {
                        let (pid, ref ptitle) = self.project;
                        let hl = self
                            .drag_drop
                            .is_container_highlighted(ContainerTargetId::Project(pid));
                        let base = Style::row()
                            .w_fill()
                            .h(36)
                            .px(10)
                            .items_center()
                            .rounded(6)
                            .bg(Color::hex(0xFFFFFF));
                        let style = if hl {
                            drop_container_highlight_style(base, is_dark)
                        } else {
                            base
                        };
                        let (_, resp) = ui.container(style).children_with_response(|ui| {
                            ui.text(ptitle).text_size(13);
                        });
                        self.project_rect = resp.rect();
                        self.drag_drop.register_drop_zone(
                            resp.rect(),
                            DropZoneKind::ProjectOutlineRow {
                                project_id: pid,
                                title: ptitle.clone(),
                                folder_id: None,
                                list_index: 0,
                            },
                        );
                    });

                // Main task stage with draggable rows.
                ui.column()
                    .w_fill()
                    .h_fill()
                    .p(16)
                    .gap(0)
                    .bg(Color::hex(0xFFFFFF))
                    .children(|ui| {
                        let snapshot: Vec<(Uuid, String, Option<Uuid>)> = self.tasks.clone();
                        for (idx, (task_id, title, proj_id)) in snapshot.into_iter().enumerate() {
                            ui.key(("task", task_id), |ui| {
                                let ((check_resp, input_resp), row_resp) = ui
                                    .row()
                                    .w_fill()
                                    .h(44)
                                    .px(12)
                                    .gap(8)
                                    .items_center()
                                    .rounded(6)
                                    .bg(Color::hex(0xF9FAFB))
                                    .children_with_response(|ui| {
                                        if self.with_excluded_controls && idx == 0 {
                                            let c_resp = ui.button("完成").small().response();
                                            if c_resp.clicked() {
                                                self.inline_button_clicks += 1;
                                            }
                                            let i_resp =
                                                ui.text_input(&mut self.inline_text).response();
                                            (Some(c_resp), Some(i_resp))
                                        } else {
                                            ui.text(&title).text_size(13);
                                            (None, None)
                                        }
                                    });

                                if let Some(c) = check_resp {
                                    self.check_button_rect = c.rect();
                                }
                                if let Some(i) = input_resp {
                                    self.text_input_rect = i.rect();
                                }

                                let mut excluded: Vec<&cpui::Response> = Vec::new();
                                if let Some(ref c) = check_resp {
                                    excluded.push(c);
                                }
                                if let Some(ref i) = input_resp {
                                    excluded.push(i);
                                }

                                self.drag_drop.track_draggable_excluding(
                                    ui,
                                    &row_resp,
                                    &excluded,
                                    || DragPayload::Task {
                                        id: task_id,
                                        title: title.clone(),
                                        current_project_id: proj_id,
                                        parent_task_id: None,
                                    },
                                );
                                self.task_rects.push(row_resp.rect());
                                self.drag_drop.register_drop_zone(
                                    row_resp.rect(),
                                    DropZoneKind::TaskRow {
                                        task_id,
                                        project_id: proj_id,
                                        parent_task_id: None,
                                        list_index: idx,
                                    },
                                );
                            });
                        }
                    });
            });

            if let Some(cmd) = self.drag_drop.end_frame(ui) {
                self.apply_command(&cmd);
                self.emitted.push(cmd);
            }

            self.insertion_rendered = render_drop_insertion_line(ui, &self.drag_drop, is_dark);
            self.ghost_rendered = render_drag_ghost_overlay(ui, &self.drag_drop, is_dark);
        }
    }

    fn rect_center(rect: Rect) -> (f32, f32) {
        (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5)
    }

    fn count_accent_pixels(target: &Offscreen, accent: Color) -> usize {
        let snap = target.snapshot();
        let target_r = (accent.r * 255.0).round() as i32;
        let target_g = (accent.g * 255.0).round() as i32;
        let target_b = (accent.b * 255.0).round() as i32;
        snap.pixels
            .iter()
            .filter(|&&px| {
                let r = ((px >> 16) & 0xFF) as i32;
                let g = ((px >> 8) & 0xFF) as i32;
                let b = (px & 0xFF) as i32;
                (r - target_r).abs() <= 14
                    && (g - target_g).abs() <= 14
                    && (b - target_b).abs() <= 14
            })
            .count()
    }

    #[test]
    fn offscreen_drag_task_reorder_full_pointer_lifecycle_and_idle_steady_state() {
        let mut target = Offscreen::new(760.0, 320.0, 1.0).expect("create offscreen target");
        let mut ctx = Context::new(Theme::light());
        let mut app = DragHarnessApp::new(false);
        let original_ids = [app.tasks[0].0, app.tasks[1].0, app.tasks[2].0];

        // Frame 0: initial layout populates widget rects and settles idle.
        let out0 = ctx.frame(&mut target, &mut app);
        assert!(out0.drawn);
        assert!(!out0.repaint);
        assert_eq!(app.task_rects.len(), 3);
        let row1_rect = app.task_rects[0];
        let row3_rect = app.task_rects[2];
        assert!(row1_rect.h > 0.0 && row3_rect.h > 0.0);
        let baseline_accent_px = count_accent_pixels(&target, DROP_ACCENT_LIGHT);

        // Frame 1: pointer_down on row 3 -> Pending only (no drag overlays yet).
        let start_pos = rect_center(row3_rect);
        ctx.input.pointer = Some(start_pos);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let out1 = ctx.frame(&mut target, &mut app);
        assert!(out1.drawn);
        assert!(app.drag_drop.is_pending());
        assert!(!app.drag_drop.is_dragging());
        assert!(!app.insertion_rendered);
        assert!(!app.ghost_rendered);

        // Frame 2: small 4px jitter -> stays Pending, still no overlays.
        ctx.input.pointer = Some((start_pos.0 + 3.0, start_pos.1 - 2.5));
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.drag_drop.is_pending());
        assert!(!app.ghost_rendered);

        // Frame 3: pointer_move into row 1 upper half -> ActiveDrag, insertion line + ghost card!
        let drop_pos = (row1_rect.x + row1_rect.w * 0.5, row1_rect.y + 8.0);
        ctx.input.pointer = Some(drop_pos);
        ctx.input.down = true;
        let out3 = ctx.frame(&mut target, &mut app);
        assert!(out3.drawn);
        assert!(app.drag_drop.is_dragging());
        assert_eq!(out3.cursor, CursorIcon::Grabbing);
        assert_eq!(
            app.drag_drop.active_task_placement(),
            Some(TaskDropPlacement::Before(original_ids[0]))
        );
        assert!(app.insertion_rendered);
        assert!(app.ghost_rendered);
        let drag_accent_px = count_accent_pixels(&target, DROP_ACCENT_LIGHT);
        assert!(
            drag_accent_px > baseline_accent_px + 20,
            "expected indigo insertion bar & ghost pixels during active drag (baseline={baseline_accent_px}, drag={drag_accent_px})"
        );

        // Frame 4: pointer_up -> emits ReorderTask, reorders rows, returns cleanly to Idle.
        ctx.input.pointer = Some(drop_pos);
        ctx.input.released = true;
        ctx.input.down = false;
        let out4 = ctx.frame(&mut target, &mut app);
        assert!(out4.drawn);
        assert!(!out4.repaint);
        assert!(app.drag_drop.is_idle());
        assert_eq!(out4.cursor, CursorIcon::Default);
        assert!(!app.insertion_rendered);
        assert!(!app.ghost_rendered);
        assert_eq!(
            app.emitted,
            vec![DropCommand::ReorderTask {
                dragged_id: original_ids[2],
                target_id: original_ids[0],
                place_after: false,
            }]
        );
        assert_eq!(
            app.tasks.iter().map(|(id, _, _)| *id).collect::<Vec<_>>(),
            vec![original_ids[2], original_ids[0], original_ids[1]]
        );

        // Frames 5..34: 30 steady idle frames must maintain `repaint == false`.
        for frame_idx in 0..30 {
            let idle_out = ctx.frame(&mut target, &mut app);
            assert!(
                !idle_out.repaint,
                "idle steady-state frame #{frame_idx} must not request repaint"
            );
        }
    }

    #[test]
    fn offscreen_drag_task_to_sidebar_project_and_back_to_inbox() {
        let mut target = Offscreen::new(760.0, 320.0, 1.0).expect("create offscreen target");
        let mut ctx = Context::new(Theme::dark());
        let mut app = DragHarnessApp::new(false);
        let task_id = app.tasks[0].0;
        let project_id = app.project.0;

        // Initial layout frame.
        let _ = ctx.frame(&mut target, &mut app);
        let row1_center = rect_center(app.task_rects[0]);
        let project_center = rect_center(app.project_rect);
        let inbox_center = rect_center(app.inbox_rect);

        // 1. Drag task 1 from main list onto sidebar project "课程论文".
        ctx.input.pointer = Some(row1_center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);

        ctx.input.pointer = Some(project_center);
        ctx.input.down = true;
        let drag_out = ctx.frame(&mut target, &mut app);
        assert!(app.drag_drop.is_dragging());
        assert!(
            app.drag_drop
                .is_container_highlighted(ContainerTargetId::Project(project_id))
        );
        assert!(!app.insertion_rendered);
        assert!(app.ghost_rendered);
        assert_eq!(drag_out.cursor, CursorIcon::Grabbing);

        ctx.input.pointer = Some(project_center);
        ctx.input.released = true;
        ctx.input.down = false;
        let drop_out = ctx.frame(&mut target, &mut app);
        assert!(!drop_out.repaint);
        assert!(app.drag_drop.is_idle());
        assert_eq!(app.tasks[0].2, Some(project_id));
        assert_eq!(
            app.emitted.last(),
            Some(&DropCommand::MoveTaskToProject {
                task_id,
                project_id: Some(project_id),
            })
        );

        // 2. Drag the same task onto the left rail Inbox button -> returns to Inbox (`None`).
        ctx.input.pointer = Some(row1_center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);

        ctx.input.pointer = Some(inbox_center);
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(
            app.drag_drop
                .is_container_highlighted(ContainerTargetId::Inbox)
        );

        ctx.input.pointer = Some(inbox_center);
        ctx.input.released = true;
        ctx.input.down = false;
        let drop_inbox_out = ctx.frame(&mut target, &mut app);
        assert!(!drop_inbox_out.repaint);
        assert_eq!(app.tasks[0].2, None);
        assert_eq!(
            app.emitted.last(),
            Some(&DropCommand::MoveTaskToProject {
                task_id,
                project_id: None,
            })
        );
    }

    #[test]
    fn offscreen_escape_cancels_active_drag_and_restores_idle() {
        let mut target = Offscreen::new(760.0, 320.0, 1.0).expect("create offscreen target");
        let mut ctx = Context::new(Theme::light());
        let mut app = DragHarnessApp::new(false);

        let _ = ctx.frame(&mut target, &mut app);
        let row3_center = rect_center(app.task_rects[2]);
        let row1_upper = (
            app.task_rects[0].x + app.task_rects[0].w * 0.5,
            app.task_rects[0].y + 8.0,
        );

        // Start active drag.
        ctx.input.pointer = Some(row3_center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);

        ctx.input.pointer = Some(row1_upper);
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.drag_drop.is_dragging());

        // Press Escape while primary button is still held -> cancels cleanly.
        ctx.input.pointer = Some(row1_upper);
        ctx.input.down = true;
        ctx.input.push_key(Key::Escape);
        let esc_out = ctx.frame(&mut target, &mut app);
        assert!(app.drag_drop.is_idle());
        assert!(!app.ghost_rendered);
        assert!(!app.insertion_rendered);
        assert_eq!(esc_out.cursor, CursorIcon::Default);

        // Subsequent mouse release produces no DropCommand and settles with `repaint == false`.
        ctx.input.pointer = Some(row1_upper);
        ctx.input.released = true;
        ctx.input.down = false;
        let rel_out = ctx.frame(&mut target, &mut app);
        assert!(!rel_out.repaint);
        assert!(app.emitted.is_empty());
    }

    #[test]
    fn offscreen_excluded_child_widget_click_and_text_selection_do_not_start_drag() {
        let mut target = Offscreen::new(760.0, 320.0, 1.0).expect("create offscreen target");
        let mut ctx = Context::new(Theme::light());
        let mut app = DragHarnessApp::new(true);

        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.check_button_rect.w > 0.0 && app.text_input_rect.w > 0.0);

        // 1. Clicking completion button triggers click and never starts a drag.
        let btn_center = rect_center(app.check_button_rect);
        ctx.input.pointer = Some(btn_center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.drag_drop.is_idle());

        ctx.input.pointer = Some(btn_center);
        ctx.input.released = true;
        ctx.input.down = false;
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.inline_button_clicks, 1);
        assert!(app.drag_drop.is_idle());

        // 2. Pressing and dragging 40px horizontally across TextInput selects text without dragging row.
        let input_start = (
            app.text_input_rect.x + 12.0,
            app.text_input_rect.y + app.text_input_rect.h * 0.5,
        );
        let input_end = (input_start.0 + 40.0, input_start.1);

        ctx.input.pointer = Some(input_start);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.drag_drop.is_idle());

        ctx.input.pointer = Some(input_end);
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(
            app.drag_drop.is_idle(),
            "dragging inside a TextInput to select text must never initiate row drag"
        );

        ctx.input.pointer = Some(input_end);
        ctx.input.released = true;
        ctx.input.down = false;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.emitted.is_empty());
    }

    #[test]
    fn forecast_date_kind_wire_strings_round_trip_and_unknown_values_fall_back_to_due() {
        assert_eq!(ForecastDateKind::default(), ForecastDateKind::Due);
        for kind in ForecastDateKind::ALL {
            assert_eq!(ForecastDateKind::from_str_strict(kind.as_str()), Some(kind));
            assert_eq!(ForecastDateKind::from_persisted_lossy(kind.as_str()), kind);
        }
        assert_eq!(
            ForecastDateKind::from_str_strict("  Planned "),
            Some(ForecastDateKind::Planned)
        );
        assert_eq!(ForecastDateKind::from_str_strict("someday"), None);
        assert_eq!(
            ForecastDateKind::from_persisted_lossy(""),
            ForecastDateKind::Due
        );
        assert_eq!(
            ForecastDateKind::from_persisted_lossy("someday"),
            ForecastDateKind::Due
        );
        assert_eq!(
            ForecastDateKind::ALL.map(ForecastDateKind::label),
            ["截止日期", "推迟日期", "计划日期"]
        );
        assert_eq!(
            ForecastDateKind::ALL.map(ForecastDateKind::short_label),
            ["截止", "推迟", "计划"]
        );
    }

    #[test]
    fn forecast_drop_kind_resolution_covers_every_setting_and_modifier() {
        use ForecastDateKind::{Defer, Due, Planned};

        for setting in ForecastDateKind::ALL {
            // No modifier: the configured "添加或拖拽时设置" field.
            assert_eq!(resolve_forecast_drop_kind(setting, NO_MODIFIERS), setting);
            // A single modifier overrides the setting: Ctrl = due, Alt = defer, Shift = planned.
            assert_eq!(resolve_forecast_drop_kind(setting, CTRL), Due);
            assert_eq!(resolve_forecast_drop_kind(setting, ALT), Defer);
            assert_eq!(resolve_forecast_drop_kind(setting, SHIFT), Planned);
            // Several modifiers: the first of Ctrl, Alt, Shift wins.
            let ctrl_alt = DropModifiers { alt: true, ..CTRL };
            let ctrl_shift = DropModifiers {
                shift: true,
                ..CTRL
            };
            let alt_shift = DropModifiers { shift: true, ..ALT };
            let all = DropModifiers {
                ctrl: true,
                alt: true,
                shift: true,
            };
            assert_eq!(resolve_forecast_drop_kind(setting, ctrl_alt), Due);
            assert_eq!(resolve_forecast_drop_kind(setting, ctrl_shift), Due);
            assert_eq!(resolve_forecast_drop_kind(setting, alt_shift), Defer);
            assert_eq!(resolve_forecast_drop_kind(setting, all), Due);
        }
    }

    #[test]
    fn opt15_apply_forecast_drop_date_preserves_existing_time_and_uses_kind_default_time() {
        use chrono::NaiveDate;
        use fovea_core::ScheduleKind;

        let target_date = NaiveDate::from_ymd_opt(2026, 12, 6).unwrap();
        let existing_1800 = NaiveDate::from_ymd_opt(2026, 12, 4)
            .unwrap()
            .and_hms_opt(18, 0, 0)
            .unwrap();
        let existing_0930 = NaiveDate::from_ymd_opt(2026, 12, 3)
            .unwrap()
            .and_hms_opt(9, 30, 15)
            .unwrap();

        for kind in ForecastDateKind::ALL {
            // Preserves the existing time component of the field being set, whatever the kind.
            assert_eq!(
                super::apply_forecast_drop_date(Some(existing_1800), target_date, kind),
                target_date.and_hms_opt(18, 0, 0).unwrap()
            );
            assert_eq!(
                super::apply_forecast_drop_date(Some(existing_0930), target_date, kind),
                target_date.and_hms_opt(9, 30, 15).unwrap()
            );

            // An empty field gets the kind's default time.
            let (hour, minute) = kind.default_time();
            assert_eq!(
                super::apply_forecast_drop_date(None, target_date, kind),
                target_date.and_hms_opt(hour, minute, 0).unwrap()
            );
        }

        // Default times come from the core schedule defaults; planned shares the defer default.
        assert_eq!(
            ForecastDateKind::Due.default_time(),
            ScheduleKind::Due.default_time()
        );
        assert_eq!(
            ForecastDateKind::Defer.default_time(),
            ScheduleKind::Defer.default_time()
        );
        assert_eq!(
            ForecastDateKind::Planned.default_time(),
            ScheduleKind::Defer.default_time()
        );
        assert_ne!(
            ForecastDateKind::Due.default_time(),
            ForecastDateKind::Defer.default_time()
        );
    }

    #[test]
    fn forecast_tile_drop_assigns_configured_kind_and_held_modifiers_override_it_live() {
        use ForecastDateKind::{Defer, Due, Planned};
        use chrono::NaiveDate;

        let day = NaiveDate::from_ymd_opt(2026, 12, 10).unwrap();
        let task_id = Uuid::new_v4();
        let tile_pos = (130.0, 50.0);
        let release = |setting: ForecastDateKind, modifiers: DropModifiers| {
            let mut state = DragDropState::new();
            state.register_drop_zone(
                Rect::new(100.0, 20.0, 62.0, 62.0),
                forecast_tile(day, setting),
            );
            state.commit_registered_zones();
            state.begin_pending(task_payload(task_id, "按类型改期", None), (200.0, 200.0));
            state.on_pointer_move(tile_pos, true);
            // Modifiers pressed after the pointer already rests on the tile still apply.
            state.set_held_modifiers(modifiers);
            let hint = state.action_hint();
            let hovered_kind = state.hovered_forecast_date_kind();
            (
                state.on_pointer_up_with_forecast(tile_pos),
                hint,
                hovered_kind,
            )
        };
        let expect = |kind: ForecastDateKind| {
            Some(super::DropReleaseOutcome::Forecast(
                super::ForecastDropCommand::AssignTaskDate {
                    task_id,
                    target_date: day,
                    kind,
                },
            ))
        };

        for (setting, modifiers, kind, hint) in [
            (Due, NO_MODIFIERS, Due, "截止 → 12月10日"),
            (Defer, NO_MODIFIERS, Defer, "推迟 → 12月10日"),
            (Planned, NO_MODIFIERS, Planned, "计划 → 12月10日"),
            (Planned, CTRL, Due, "截止 → 12月10日"),
            (Due, ALT, Defer, "推迟 → 12月10日"),
            (Due, SHIFT, Planned, "计划 → 12月10日"),
        ] {
            let (outcome, shown_hint, hovered_kind) = release(setting, modifiers);
            assert_eq!(outcome, expect(kind), "{setting:?} + {modifiers:?}");
            assert_eq!(shown_hint.as_deref(), Some(hint));
            assert_eq!(hovered_kind, Some(kind));
        }

        // Releasing the modifier before the drop returns to the configured field.
        let mut state = DragDropState::new();
        state.register_drop_zone(
            Rect::new(100.0, 20.0, 62.0, 62.0),
            forecast_tile(day, ForecastDateKind::Due),
        );
        state.commit_registered_zones();
        state.begin_pending(task_payload(task_id, "按类型改期", None), (200.0, 200.0));
        state.set_held_modifiers(SHIFT);
        state.on_pointer_move(tile_pos, true);
        assert_eq!(
            state.hovered_forecast_date_kind(),
            Some(ForecastDateKind::Planned)
        );
        assert_eq!(state.held_modifiers(), SHIFT);
        state.set_held_modifiers(NO_MODIFIERS);
        assert_eq!(state.action_hint().as_deref(), Some("截止 → 12月10日"));
        assert_eq!(
            state.on_pointer_up_with_forecast(tile_pos),
            expect(ForecastDateKind::Due)
        );
    }

    #[test]
    fn opt15_drag_task_to_forecast_date_tile_highlights_and_emits_assign_command() {
        use chrono::NaiveDate;

        let tomorrow = NaiveDate::from_ymd_opt(2026, 12, 5).unwrap();
        let next_week = NaiveDate::from_ymd_opt(2026, 12, 11).unwrap();
        let task_id = Uuid::new_v4();

        let mut state = DragDropState::new();
        state.register_drop_zone(
            Rect::new(100.0, 20.0, 62.0, 62.0),
            forecast_tile(tomorrow, ForecastDateKind::Due),
        );
        state.register_drop_zone(
            Rect::new(170.0, 20.0, 62.0, 62.0),
            forecast_tile(next_week, ForecastDateKind::Due),
        );
        state.commit_registered_zones();

        state.begin_pending(task_payload(task_id, "改期测试任务", None), (200.0, 200.0));
        // Small movement below 6px stays Pending
        state.on_pointer_move((203.0, 198.0), true);
        assert!(state.is_pending());
        assert!(!state.is_container_highlighted(ContainerTargetId::ForecastDateTile(tomorrow)));

        // Move onto tomorrow tile -> highlights & sets action hint
        state.on_pointer_move((130.0, 50.0), true);
        assert!(state.is_dragging());
        assert!(state.is_container_highlighted(ContainerTargetId::ForecastDateTile(tomorrow)));
        assert!(!state.is_container_highlighted(ContainerTargetId::ForecastDateTile(next_week)));
        assert_eq!(state.hovered_forecast_date(), Some(tomorrow));
        assert_eq!(
            state.hovered_forecast_date_kind(),
            Some(ForecastDateKind::Due)
        );
        assert_eq!(state.action_hint().as_deref(), Some("截止 → 12月5日"));

        // Release over tomorrow tile -> emits ForecastDropCommand::AssignTaskDate
        let outcome = state.on_pointer_up_with_forecast((130.0, 50.0));
        assert_eq!(
            outcome,
            Some(super::DropReleaseOutcome::Forecast(
                super::ForecastDropCommand::AssignTaskDate {
                    task_id,
                    target_date: tomorrow,
                    kind: ForecastDateKind::Due,
                }
            ))
        );
        assert!(state.is_idle());
    }

    #[test]
    fn opt15_non_task_payload_ignores_forecast_date_tile_drop_zone() {
        use chrono::NaiveDate;

        let tomorrow = NaiveDate::from_ymd_opt(2026, 12, 5).unwrap();
        let mut state = DragDropState::new();
        state.register_drop_zone(
            Rect::new(100.0, 20.0, 62.0, 62.0),
            forecast_tile(tomorrow, ForecastDateKind::Due),
        );
        state.commit_registered_zones();

        state.begin_pending(
            DragPayload::Project {
                id: Uuid::new_v4(),
                title: "项目A".to_string(),
                current_folder_id: None,
            },
            (200.0, 200.0),
        );
        state.on_pointer_move((130.0, 50.0), true);
        assert!(state.is_dragging());
        assert!(!state.is_container_highlighted(ContainerTargetId::ForecastDateTile(tomorrow)));
        assert_eq!(state.hovered_forecast_date(), None);
        assert_eq!(state.on_pointer_up_with_forecast((130.0, 50.0)), None);
    }

    #[test]
    fn opt15_escape_cancels_forecast_date_tile_drag_cleanly() {
        use chrono::NaiveDate;

        let tomorrow = NaiveDate::from_ymd_opt(2026, 12, 5).unwrap();
        let mut state = DragDropState::new();
        state.register_drop_zone(
            Rect::new(100.0, 20.0, 62.0, 62.0),
            forecast_tile(tomorrow, ForecastDateKind::Due),
        );
        state.commit_registered_zones();

        state.begin_pending(
            task_payload(Uuid::new_v4(), "取消改期任务", None),
            (200.0, 200.0),
        );
        state.on_pointer_move((130.0, 50.0), true);
        assert!(state.is_container_highlighted(ContainerTargetId::ForecastDateTile(tomorrow)));

        assert!(state.on_escape_key());
        assert!(state.is_idle());
        assert!(!state.is_container_highlighted(ContainerTargetId::ForecastDateTile(tomorrow)));
        assert_eq!(state.on_pointer_up_with_forecast((130.0, 50.0)), None);
    }

    /// Minimal CPUI app with one Forecast day tile and one draggable task row.
    struct ForecastTileDropHarness {
        task_id: Uuid,
        target_date: chrono::NaiveDate,
        /// Configured "添加或拖拽时设置" field the tile registers with.
        assign: ForecastDateKind,
        drag_drop: DragDropState,
        tile_rect: Rect,
        row_rect: Rect,
        outcomes: Vec<super::DropReleaseOutcome>,
        ghost_rendered: bool,
    }

    impl ForecastTileDropHarness {
        fn new(task_id: Uuid, target_date: chrono::NaiveDate, assign: ForecastDateKind) -> Self {
            Self {
                task_id,
                target_date,
                assign,
                drag_drop: DragDropState::new(),
                tile_rect: Rect::default(),
                row_rect: Rect::default(),
                outcomes: Vec::new(),
                ghost_rendered: false,
            }
        }
    }

    impl App for ForecastTileDropHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let is_dark = ui.theme().is_dark();
            self.drag_drop.begin_frame(ui);

            ui.column().fill().p(16).gap(16).children(|ui| {
                let highlighted =
                    self.drag_drop
                        .is_container_highlighted(ContainerTargetId::ForecastDateTile(
                            self.target_date,
                        ));
                let base = Style::default().w(80).h(62).rounded(9);
                let tile_style = if highlighted {
                    drop_container_highlight_style(base, is_dark)
                } else {
                    base.bg(Color::hex(0xF8FAFC))
                };
                let (_, tile_resp) = ui.container(tile_style).children_with_response(|_| {});
                self.tile_rect = tile_resp.rect();
                self.drag_drop.register_drop_zone(
                    self.tile_rect,
                    forecast_tile(self.target_date, self.assign),
                );

                let (_, row_resp) = ui
                    .row()
                    .w(320)
                    .h(42)
                    .px(12)
                    .items_center()
                    .bg(Color::hex(0xFFFFFF))
                    .rounded(8)
                    .children_with_response(|ui| {
                        ui.text("拖到顶部改期的预测任务");
                    });
                self.row_rect = row_resp.rect();
                let task_id = self.task_id;
                self.drag_drop.track_draggable(ui, &row_resp, || {
                    task_payload(task_id, "拖到顶部改期的预测任务", None)
                });
            });

            if let Some(outcome) = self.drag_drop.end_frame_with_forecast(ui) {
                self.outcomes.push(outcome);
            }
            self.ghost_rendered = render_drag_ghost_overlay(ui, &self.drag_drop, is_dark);
        }
    }

    #[test]
    fn offscreen_forecast_tile_drop_reads_ctrl_alt_shift_at_release_time() {
        use chrono::NaiveDate;

        use ForecastDateKind::{Defer, Due, Planned};

        let target_date = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        // (configured field, modifiers held at release) -> field the drop assigns
        let cases = [
            (Due, NO_MODIFIERS, Due),
            (Planned, NO_MODIFIERS, Planned),
            (Planned, CTRL, Due),
            (Due, ALT, Defer),
            (Due, SHIFT, Planned),
            (Defer, SHIFT, Planned),
        ];

        for (assign, mods, expected) in cases {
            let task_id = Uuid::new_v4();
            let mut harness = ForecastTileDropHarness::new(task_id, target_date, assign);
            let mut target = Offscreen::new(640.0, 320.0, 1.0).unwrap();
            let mut ctx = Context::new(Theme::light());
            assert!(ctx.frame(&mut target, &mut harness).drawn);
            let row_center = rect_center(harness.row_rect);
            let tile_center = rect_center(harness.tile_rect);

            // Press and drag onto the tile with no modifier held: the configured field shows.
            ctx.input.pointer = Some(row_center);
            ctx.input.pressed = true;
            ctx.input.down = true;
            assert!(ctx.frame(&mut target, &mut harness).drawn);
            ctx.input.pointer = Some(tile_center);
            ctx.input.down = true;
            assert!(ctx.frame(&mut target, &mut harness).drawn);
            assert_eq!(harness.drag_drop.hovered_forecast_date_kind(), Some(assign));

            // The modifier goes down only now, while the pointer rests on the tile: the live
            // hint follows it on the next frame.
            ctx.input.command = mods.ctrl;
            ctx.input.shift = mods.shift;
            harness.drag_drop.set_alt_held_override(Some(mods.alt));
            ctx.input.pointer = Some(tile_center);
            ctx.input.down = true;
            assert!(ctx.frame(&mut target, &mut harness).drawn);
            assert_eq!(harness.drag_drop.held_modifiers(), mods);
            assert_eq!(
                harness.drag_drop.hovered_forecast_date_kind(),
                Some(expected),
                "live hint for {assign:?} + {mods:?}"
            );
            assert_eq!(
                harness.drag_drop.action_hint(),
                Some(format!("{} → 12月7日", expected.short_label()))
            );

            // Release with the modifier still held.
            ctx.input.pointer = Some(tile_center);
            ctx.input.released = true;
            ctx.input.down = false;
            let _ = ctx.frame(&mut target, &mut harness);
            assert!(harness.drag_drop.is_idle());
            assert_eq!(
                harness.outcomes,
                vec![super::DropReleaseOutcome::Forecast(
                    super::ForecastDropCommand::AssignTaskDate {
                        task_id,
                        target_date,
                        kind: expected,
                    }
                )],
                "drop for {assign:?} + {mods:?}"
            );
        }
    }

    #[test]
    fn opt15_offscreen_end_frame_with_forecast_emits_assign_and_settles_30_idle_frames() {
        use chrono::NaiveDate;

        let target_date = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        let task_id = Uuid::new_v4();
        let mut harness = ForecastTileDropHarness::new(task_id, target_date, ForecastDateKind::Due);
        let mut target = Offscreen::new(640.0, 320.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());

        // Frame 0: initial layout
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let row_center = rect_center(harness.row_rect);
        let tile_center = rect_center(harness.tile_rect);

        // Press task row
        ctx.input.pointer = Some(row_center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert!(harness.drag_drop.is_pending());

        // Drag onto date tile
        ctx.input.pointer = Some(tile_center);
        ctx.input.down = true;
        let drag_out = ctx.frame(&mut target, &mut harness);
        assert!(harness.drag_drop.is_dragging());
        assert!(harness.ghost_rendered);
        assert_eq!(drag_out.cursor, CursorIcon::Grabbing);
        assert!(
            harness
                .drag_drop
                .is_container_highlighted(ContainerTargetId::ForecastDateTile(target_date))
        );

        // Release -> emits AssignTaskDate for the configured (due) field
        ctx.input.pointer = Some(tile_center);
        ctx.input.released = true;
        ctx.input.down = false;
        let drop_out = ctx.frame(&mut target, &mut harness);
        assert!(!drop_out.repaint);
        assert!(harness.drag_drop.is_idle());
        assert_eq!(
            harness.outcomes,
            vec![super::DropReleaseOutcome::Forecast(
                super::ForecastDropCommand::AssignTaskDate {
                    task_id,
                    target_date,
                    kind: ForecastDateKind::Due,
                }
            )]
        );

        // 30 idle steady-state frames: repaint == false
        for i in 0..30 {
            let idle = ctx.frame(&mut target, &mut harness);
            assert!(!idle.repaint, "idle frame {i} must not request repaint");
        }
    }

    #[test]
    fn begin_frame_refreshes_modifier_hint_even_without_pointer_motion() {
        use chrono::NaiveDate;

        let target_date = NaiveDate::from_ymd_opt(2026, 12, 7).unwrap();
        let task_id = Uuid::new_v4();
        let mut harness = ForecastTileDropHarness::new(task_id, target_date, ForecastDateKind::Due);
        let mut target = Offscreen::new(640.0, 320.0, 1.0).unwrap();
        let mut ctx = Context::new(Theme::light());
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let row_center = rect_center(harness.row_rect);
        let tile_center = rect_center(harness.tile_rect);

        // Start dragging over the Forecast tile with no modifiers held.
        ctx.input.pointer = Some(row_center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        ctx.input.pointer = Some(tile_center);
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert_eq!(
            harness.drag_drop.hovered_forecast_date_kind(),
            Some(ForecastDateKind::Due)
        );

        // Toggle Shift while `pointer` is `None` (keyboard-only modifier frame with no mouse move):
        // `begin_frame` must still refresh the active target so the hint updates immediately.
        ctx.input.pointer = None;
        ctx.input.down = true;
        ctx.input.shift = true;
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        assert_eq!(
            harness.drag_drop.hovered_forecast_date_kind(),
            Some(ForecastDateKind::Planned)
        );
        assert_eq!(
            harness.drag_drop.action_hint(),
            Some("计划 → 12月7日".to_string())
        );
    }
}
