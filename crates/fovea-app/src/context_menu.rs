//! Desktop right-click context menu state machine, semantic action builders, and CPUI floating
//! overlay renderer (`OPT-03`).
//!
//! Provides a unified, zero-SQLite-I/O desktop context menu covering all 4 GTD entity categories:
//! - **Task rows**: status transitions, own/inherited flag toggling, quick due/defer submenus,
//!   hierarchy actions (sibling/subtask/indent/outdent), project transfer submenu, clipboard/inspector
//!   shortcuts, and destructive deletion.
//! - **Projects & Folders**: project creation/editing, status & execution-type submenus, periodic
//!   review completion, subfolder creation, folder status switching, and deletion.
//! - **Tags**: task creation under tag, child tag creation, rename, on-hold toggle, and deletion.
//! - **Perspectives**: rule editing, duplication, and deletion with built-in protection.
//!
//! Design guarantees for CPUI 0.1.3:
//! - **Zero closed overhead**: when `!state.is_open()`, zero widgets or overlays are declared and
//!   resting 30-frame runs stay strictly at `repaint == false`.
//! - **Viewport & HiDPI clamping**: root panels and flyout submenus clamp cleanly inside logical
//!   window bounds (including 150%+ DPI), automatically flipping away from right/bottom edges and
//!   bounding tall menus (such as 40+ projects in「移至项目」) inside a scrollable container.
//! - **Drag-drop safety**: integrates with [`DragDropState`] so right-clicking to cancel an active
//!   or pending drag never accidentally opens a context menu on the same frame.

use cpui::accesskit::Role;
use cpui::{
    Color, CursorIcon, Font, FontWeight, IconName, Key, Place, Rect, Response, Sizing, Style, Ui,
};
use fovea_core::{ProjectStatus, ProjectType, TagStatus, TaskLifecycleStatus};
use uuid::Uuid;

use crate::drag_drop::DragDropState;
use crate::theme::{Palette, project_status_icon, project_status_label};

// ---------------------------------------------------------------------------
// 1. Layout Constants & Pure Geometry Helpers
// ---------------------------------------------------------------------------

/// Minimum logical margin kept between any floating menu panel and window edges.
pub const CONTEXT_MENU_VIEWPORT_MARGIN: f32 = 8.0;

/// Default logical width for the primary context menu panel.
pub const CONTEXT_MENU_MIN_WIDTH: f32 = 236.0;

/// Maximum logical width for the primary context menu panel.
pub const CONTEXT_MENU_MAX_WIDTH: f32 = 288.0;

/// Logical width for nested flyout submenu panels (e.g.「快速设截止日」「移至项目」).
pub const CONTEXT_MENU_SUBMENU_WIDTH: f32 = 224.0;

/// Maximum logical height of a menu panel before internal scrolling takes over.
pub const CONTEXT_MENU_MAX_HEIGHT: f32 = 640.0;

/// Height of each clickable item or submenu trigger row in logical pixels.
pub const CONTEXT_MENU_ITEM_HEIGHT: f32 = 30.0;

/// Height of a horizontal divider row in logical pixels.
pub const CONTEXT_MENU_SEPARATOR_HEIGHT: f32 = 9.0;

/// Height of a quiet section header row in logical pixels.
pub const CONTEXT_MENU_HEADER_HEIGHT: f32 = 24.0;

/// Vertical inner padding (top and bottom) of a menu panel in logical pixels.
pub const CONTEXT_MENU_PADDING_Y: f32 = 5.0;

/// Horizontal inner padding (left and right) of a menu panel in logical pixels.
const CONTEXT_MENU_PADDING_X: f32 = 5.0;

/// Slight horizontal overlap (in logical pixels) between parent menu and flyout submenu.
const SUBMENU_OVERLAP_X: f32 = 4.0;

/// Keys intercepted by the menu focus trap while a context menu is open.
const MENU_INTERCEPTED_KEYS: [Key; 7] = [
    Key::Up,
    Key::Down,
    Key::Left,
    Key::Right,
    Key::Enter,
    Key::Space,
    Key::Escape,
];

/// Logical window coordinate `(x, y)` used to anchor desktop context menus.
#[derive(Debug, Clone, Copy, PartialEq, Default)]
pub struct Point {
    pub x: f32,
    pub y: f32,
}

impl Point {
    /// Creates a new logical coordinate point.
    pub const fn new(x: f32, y: f32) -> Self {
        Self { x, y }
    }
}

impl From<(f32, f32)> for Point {
    fn from((x, y): (f32, f32)) -> Self {
        Self { x, y }
    }
}

impl From<Point> for (f32, f32) {
    fn from(point: Point) -> Self {
        (point.x, point.y)
    }
}

/// Resolved viewport-clamped geometry for a root or submenu panel.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct ClampedMenuLayout {
    /// Top-left logical origin of the panel within the viewport.
    pub origin: Point,
    /// Panel width in logical pixels.
    pub width: f32,
    /// Maximum allowed panel height (including vertical padding and border).
    pub max_height: f32,
    /// Unclamped intrinsic content height (including vertical padding and border).
    pub content_height: f32,
    /// Whether `content_height` exceeds `max_height` and requires scrolling.
    pub scrollable: bool,
}

impl ClampedMenuLayout {
    /// Effective visible panel height in logical pixels.
    pub fn visible_height(self) -> f32 {
        self.content_height.min(self.max_height)
    }

    /// Bounding logical rectangle of the visible panel.
    pub fn rect(self) -> Rect {
        Rect::new(
            self.origin.x,
            self.origin.y,
            self.width,
            self.visible_height(),
        )
    }
}

/// Estimates the total logical height of a menu panel (including padding and 1px border)
/// for `entries`.
pub fn estimate_entries_height(entries: &[ContextMenuEntry]) -> f32 {
    let items_h: f32 = entries
        .iter()
        .map(|entry| match entry {
            ContextMenuEntry::Item(_) | ContextMenuEntry::Submenu(_) => CONTEXT_MENU_ITEM_HEIGHT,
            ContextMenuEntry::Separator => CONTEXT_MENU_SEPARATOR_HEIGHT,
            ContextMenuEntry::SectionHeader(_) => CONTEXT_MENU_HEADER_HEIGHT,
        })
        .sum();
    items_h + CONTEXT_MENU_PADDING_Y * 2.0 + 2.0
}

/// Computes a viewport-safe `(x, y)` origin and bounded height for a root context menu anchored
/// at `anchor` inside a logical window of `(viewport_w, viewport_h)`.
///
/// Flips horizontally left and/or vertically upward when opening near the right or bottom window
/// edge, then clamps strictly within [`CONTEXT_MENU_VIEWPORT_MARGIN`] on all sides.
pub fn clamp_menu_to_viewport(
    anchor: Point,
    menu_width: f32,
    content_height: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> ClampedMenuLayout {
    let margin = CONTEXT_MENU_VIEWPORT_MARGIN;
    let safe_vw = viewport_w.max(120.0);
    let safe_vh = viewport_h.max(CONTEXT_MENU_ITEM_HEIGHT + margin * 2.0);

    let max_width = (safe_vw - margin * 2.0).max(120.0);
    let width = menu_width.min(max_width);

    let min_height = CONTEXT_MENU_ITEM_HEIGHT + CONTEXT_MENU_PADDING_Y * 2.0;
    let max_height = (safe_vh - margin * 2.0).clamp(min_height, CONTEXT_MENU_MAX_HEIGHT);
    let content_height = content_height.max(min_height);
    let visible_h = content_height.min(max_height);
    let scrollable = content_height > max_height + 0.5;

    let raw_x = if anchor.x + width <= safe_vw - margin {
        anchor.x
    } else if anchor.x - width >= margin {
        anchor.x - width
    } else {
        safe_vw - margin - width
    };
    let max_x = (safe_vw - margin - width).max(margin);
    let x = raw_x.clamp(margin, max_x);

    let raw_y = if anchor.y + visible_h <= safe_vh - margin {
        anchor.y
    } else if anchor.y - visible_h >= margin {
        anchor.y - visible_h
    } else {
        safe_vh - margin - visible_h
    };
    let max_y = (safe_vh - margin - visible_h).max(margin);
    let y = raw_y.clamp(margin, max_y);

    ClampedMenuLayout {
        origin: Point::new(x.round(), y.round()),
        width,
        max_height,
        content_height,
        scrollable,
    }
}

/// Computes a viewport-safe `(x, y)` origin and bounded height for a flyout submenu attached to a
/// parent menu row at `item_row_y`.
///
/// Opens to the right of `parent_rect` when space permits; otherwise flips to the left of
/// `parent_rect`, clamping both axes within [`CONTEXT_MENU_VIEWPORT_MARGIN`].
pub fn clamp_submenu_to_viewport(
    parent_rect: Rect,
    item_row_y: f32,
    submenu_width: f32,
    content_height: f32,
    viewport_w: f32,
    viewport_h: f32,
) -> ClampedMenuLayout {
    let margin = CONTEXT_MENU_VIEWPORT_MARGIN;
    let safe_vw = viewport_w.max(120.0);
    let safe_vh = viewport_h.max(CONTEXT_MENU_ITEM_HEIGHT + margin * 2.0);

    let max_width = (safe_vw - margin * 2.0).max(120.0);
    let width = submenu_width.min(max_width);

    let min_height = CONTEXT_MENU_ITEM_HEIGHT + CONTEXT_MENU_PADDING_Y * 2.0;
    let max_height = (safe_vh - margin * 2.0).clamp(min_height, CONTEXT_MENU_MAX_HEIGHT);
    let content_height = content_height.max(min_height);
    let visible_h = content_height.min(max_height);
    let scrollable = content_height > max_height + 0.5;

    let right_x = parent_rect.right() - SUBMENU_OVERLAP_X;
    let left_x = parent_rect.x - width + SUBMENU_OVERLAP_X;
    let raw_x = if right_x + width <= safe_vw - margin {
        right_x
    } else if left_x >= margin {
        left_x
    } else {
        safe_vw - margin - width
    };
    let max_x = (safe_vw - margin - width).max(margin);
    let x = raw_x.clamp(margin, max_x);

    let preferred_y = item_row_y - CONTEXT_MENU_PADDING_Y;
    let max_y = (safe_vh - margin - visible_h).max(margin);
    let y = preferred_y.clamp(margin, max_y);

    ClampedMenuLayout {
        origin: Point::new(x.round(), y.round()),
        width,
        max_height,
        content_height,
        scrollable,
    }
}

// ---------------------------------------------------------------------------
// 2. Semantic Targets, Actions, Entries & Context Snapshots
// ---------------------------------------------------------------------------

/// Identifies a built-in or user-saved custom perspective target in context menus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum PerspectiveTarget {
    /// Pinned built-in「今天可做」perspective.
    BuiltInTodayDoable,
    /// User-saved custom perspective identified by UUID.
    Custom(Uuid),
}

/// Entity target for which a context menu is currently open.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ContextMenuTarget {
    Task(Uuid),
    Project(Uuid),
    Folder(Uuid),
    Tag(Uuid),
    Perspective(PerspectiveTarget),
}

impl ContextMenuTarget {
    /// Convenience constructor for the built-in「今天可做」perspective target.
    pub const fn builtin_perspective() -> Self {
        Self::Perspective(PerspectiveTarget::BuiltInTodayDoable)
    }

    /// Convenience constructor for a custom perspective target.
    pub const fn custom_perspective(id: Uuid) -> Self {
        Self::Perspective(PerspectiveTarget::Custom(id))
    }
}

/// Quick due-date schedule preset triggered from a task row context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuickDuePreset {
    Today,
    Tomorrow,
    NextWeek,
    Clear,
}

/// Quick defer-date schedule preset triggered from a task row context menu.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum QuickDeferPreset {
    Tomorrow,
    NextWeek,
    Clear,
}

/// Logical lifecycle status for folders surfaced in folder outline context menus.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum FolderStatus {
    #[default]
    Active,
    Dropped,
}

/// Typed command emitted when a user selects an enabled context menu item.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextMenuAction {
    // --- ① Task actions ---
    SetTaskStatus {
        task_id: Uuid,
        status: TaskLifecycleStatus,
    },
    ToggleTaskFlag {
        task_id: Uuid,
        flagged: bool,
    },
    QuickSetTaskDue {
        task_id: Uuid,
        preset: QuickDuePreset,
    },
    QuickSetTaskDefer {
        task_id: Uuid,
        preset: QuickDeferPreset,
    },
    CreateTaskBelow {
        task_id: Uuid,
    },
    AddSubtask {
        task_id: Uuid,
    },
    IndentTask {
        task_id: Uuid,
    },
    OutdentTask {
        task_id: Uuid,
    },
    MoveTaskToProject {
        task_id: Uuid,
        project_id: Option<Uuid>,
    },
    CopyTaskTitle {
        task_id: Uuid,
        title: String,
    },
    /// Deep-clone this task (and any descendant subtasks) immediately below it (`OPT-18`).
    DuplicateTask {
        task_id: Uuid,
    },
    /// Promote this task / action group into a top-level project (`OPT-19`).
    ConvertTaskToProject {
        task_id: Uuid,
    },
    /// Export this task (or current multi-selection) as a Markdown Checklist to clipboard (`OPT-21`).
    CopyTaskAsMarkdown {
        task_id: Uuid,
    },
    /// Export this task (or current multi-selection) as OmniFocus TaskPaper to clipboard (`OPT-21`).
    CopyTaskAsTaskPaper {
        task_id: Uuid,
    },
    /// Open the structured outline batch-import modal targeting this task's container (`OPT-21`).
    ImportOutlineToTaskContainer {
        task_id: Uuid,
    },
    EditTaskInInspector {
        task_id: Uuid,
    },
    JumpToTaskProject {
        task_id: Uuid,
        project_id: Uuid,
    },
    DeleteTask {
        task_id: Uuid,
    },

    // --- ② Project actions ---
    CreateTaskInProject {
        project_id: Uuid,
    },
    EditProjectInInspector {
        project_id: Uuid,
    },
    /// Deep-clone this project (or instantiate an `OnHold` template as `Active`, `OPT-18`).
    DuplicateProject {
        project_id: Uuid,
    },
    /// Demote this project into an action-group task inside Inbox (`OPT-19`).
    ConvertProjectToActionGroup {
        project_id: Uuid,
    },
    /// Export this project and its task hierarchy as a Markdown Checklist to clipboard (`OPT-21`).
    CopyProjectAsMarkdown {
        project_id: Uuid,
    },
    /// Export this project and its task hierarchy as OmniFocus TaskPaper to clipboard (`OPT-21`).
    CopyProjectAsTaskPaper {
        project_id: Uuid,
    },
    /// Open the structured outline batch-import modal targeting this project (`OPT-21`).
    ImportOutlineToProject {
        project_id: Uuid,
    },
    SetProjectStatus {
        project_id: Uuid,
        status: ProjectStatus,
    },
    SetProjectType {
        project_id: Uuid,
        project_type: ProjectType,
    },
    MarkProjectReviewed {
        project_id: Uuid,
    },
    FocusProject {
        project_id: Uuid,
    },
    DeleteProject {
        project_id: Uuid,
    },

    // --- ② Folder actions ---
    CreateProjectInFolder {
        folder_id: Uuid,
    },
    CreateSubfolder {
        folder_id: Uuid,
    },
    RenameFolder {
        folder_id: Uuid,
    },
    SetFolderStatus {
        folder_id: Uuid,
        status: FolderStatus,
    },
    FocusFolder {
        folder_id: Uuid,
    },
    ExitFocus,
    DeleteFolder {
        folder_id: Uuid,
    },

    // --- ③ Tag actions ---
    CreateTaskWithTag {
        tag_id: Uuid,
    },
    CreateChildTag {
        tag_id: Uuid,
    },
    /// Open the right-hand Tag Inspector focused on `tag_id` (`OPT-20`).
    EditTagInInspector {
        tag_id: Uuid,
    },
    RenameTag {
        tag_id: Uuid,
    },
    SetTagStatus {
        tag_id: Uuid,
        status: TagStatus,
    },
    DeleteTag {
        tag_id: Uuid,
    },

    // --- ④ Perspective actions ---
    TogglePinPerspective {
        target: PerspectiveTarget,
    },
    EditPerspective {
        target: PerspectiveTarget,
    },
    DuplicatePerspective {
        target: PerspectiveTarget,
    },
    DeletePerspective {
        target: PerspectiveTarget,
    },
}

/// Clickable leaf command inside a context menu or submenu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMenuItem {
    /// Stable identifier for keying and tests.
    pub id: String,
    /// Simplified Chinese display label.
    pub label: String,
    /// Optional leading stroke icon.
    pub icon: Option<IconName>,
    /// Optional right-aligned keyboard shortcut hint (e.g. `"Ctrl+D"`, `"Del"`).
    pub shortcut: Option<String>,
    /// Whether the item can be hovered, focused by keyboard, and activated.
    pub enabled: bool,
    /// Displays an accent checkmark (`✓`) indicating the currently active option.
    pub checked: bool,
    /// Highlights the item in destructive red styling.
    pub danger: bool,
    /// Semantic action emitted on activation.
    pub action: ContextMenuAction,
}

impl ContextMenuItem {
    /// Creates an enabled, non-destructive, unchecked [`ContextMenuItem`].
    pub fn new(id: impl Into<String>, label: impl Into<String>, action: ContextMenuAction) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            shortcut: None,
            enabled: true,
            checked: false,
            danger: false,
            action,
        }
    }

    /// Attaches a leading stroke icon.
    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    /// Attaches a right-aligned keyboard shortcut hint.
    pub fn shortcut(mut self, shortcut: impl Into<String>) -> Self {
        self.shortcut = Some(shortcut.into());
        self
    }

    /// Sets whether this item is enabled.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }

    /// Marks whether this item reflects the current active state (`✓`).
    pub fn checked(mut self, checked: bool) -> Self {
        self.checked = checked;
        self
    }

    /// Applies destructive red styling.
    pub fn danger(mut self) -> Self {
        self.danger = true;
        self
    }
}

/// Expandable submenu item that reveals nested [`ContextMenuEntry`] options in a flyout panel.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ContextMenuSubmenu {
    /// Stable identifier for keying and tests.
    pub id: String,
    /// Simplified Chinese display label (rendered with trailing `▸` chevron).
    pub label: String,
    /// Optional leading stroke icon.
    pub icon: Option<IconName>,
    /// Whether the submenu can be opened.
    pub enabled: bool,
    /// Child entries displayed when expanded.
    pub children: Vec<ContextMenuEntry>,
}

impl ContextMenuSubmenu {
    /// Creates an enabled [`ContextMenuSubmenu`].
    pub fn new(
        id: impl Into<String>,
        label: impl Into<String>,
        children: Vec<ContextMenuEntry>,
    ) -> Self {
        Self {
            id: id.into(),
            label: label.into(),
            icon: None,
            enabled: true,
            children,
        }
    }

    /// Attaches a leading stroke icon.
    pub fn icon(mut self, icon: IconName) -> Self {
        self.icon = Some(icon);
        self
    }

    /// Sets whether this submenu can be expanded.
    pub fn enabled(mut self, enabled: bool) -> Self {
        self.enabled = enabled;
        self
    }
}

/// Structural entry inside a context menu or flyout submenu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ContextMenuEntry {
    /// Clickable leaf command.
    Item(ContextMenuItem),
    /// Expandable nested submenu.
    Submenu(ContextMenuSubmenu),
    /// Horizontal visual divider (skipped during keyboard navigation).
    Separator,
    /// Quiet non-interactive heading label (skipped during keyboard navigation).
    SectionHeader(String),
}

impl ContextMenuEntry {
    /// Returns `true` when this entry can receive keyboard highlight and pointer interaction.
    pub fn is_navigable(&self) -> bool {
        match self {
            Self::Item(item) => item.enabled,
            Self::Submenu(sub) => sub.enabled,
            Self::Separator | Self::SectionHeader(_) => false,
        }
    }

    /// Returns the item reference if this entry is [`Self::Item`].
    pub fn as_item(&self) -> Option<&ContextMenuItem> {
        match self {
            Self::Item(item) => Some(item),
            _ => None,
        }
    }

    /// Returns the submenu reference if this entry is [`Self::Submenu`].
    pub fn as_submenu(&self) -> Option<&ContextMenuSubmenu> {
        match self {
            Self::Submenu(sub) => Some(sub),
            _ => None,
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Context Menu Builders for All 4 GTD Target Categories
// ---------------------------------------------------------------------------

/// Lightweight project entry used to populate the「移至项目 ▸」submenu.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectOption {
    pub id: Uuid,
    pub title: String,
    /// Optional folder path prefix (e.g. `"工作 / Q4"`) for disambiguating duplicate names.
    pub breadcrumb: Option<String>,
}

impl ProjectOption {
    /// Creates a top-level project option without a folder breadcrumb.
    pub fn new(id: Uuid, title: impl Into<String>) -> Self {
        Self {
            id,
            title: title.into(),
            breadcrumb: None,
        }
    }

    /// Attaches an optional folder breadcrumb prefix.
    pub fn with_breadcrumb(mut self, breadcrumb: impl Into<String>) -> Self {
        let trimmed = breadcrumb.into();
        if !trimmed.trim().is_empty() {
            self.breadcrumb = Some(trimmed);
        }
        self
    }

    /// Returns the concise display label shown inside the「移至项目」submenu.
    pub fn display_label(&self) -> String {
        match &self.breadcrumb {
            Some(prefix) if !prefix.trim().is_empty() => format!("{prefix} / {}", self.title),
            _ => self.title.clone(),
        }
    }
}

/// Context snapshot for building a task row context menu via [`build_task_context_menu`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TaskContextMenuInput {
    pub task_id: Uuid,
    pub title: String,
    pub status: TaskLifecycleStatus,
    /// Whether the task itself has `flagged == true`.
    pub own_flagged: bool,
    /// Whether the task inherits a flag from an ancestor task or owning project.
    pub inherited_flagged: bool,
    /// Whether the task currently has its own due date (controls `清除截止日期` enablement).
    pub has_due_at: bool,
    /// Whether the task currently has its own defer date (controls `清除推迟日期` enablement).
    pub has_defer_at: bool,
    /// Owning project ID (`None` for Inbox tasks).
    pub project_id: Option<Uuid>,
    /// `true` when the user is currently viewing `project_id` directly (hides `跳转到所属项目`).
    pub in_owning_project_view: bool,
    /// Whether the task has a preceding sibling and stays within max hierarchy depth.
    pub can_indent: bool,
    /// Whether the task currently has a parent task and can be promoted one level.
    pub can_outdent: bool,
    /// Active projects offered under「移至项目 ▸」in display order.
    pub active_projects: Vec<ProjectOption>,
}

/// Builds the full OmniFocus 4-styled right-click menu for a task row.
pub fn build_task_context_menu(input: &TaskContextMenuInput) -> Vec<ContextMenuEntry> {
    let task_id = input.task_id;
    let mut entries = Vec::with_capacity(16);

    // 1. Lifecycle status actions (`完成` / `重新激活` + `放弃任务` / `重新激活`)
    match input.status {
        TaskLifecycleStatus::Active => {
            entries.push(ContextMenuEntry::Item(
                ContextMenuItem::new(
                    "task.complete",
                    "完成",
                    ContextMenuAction::SetTaskStatus {
                        task_id,
                        status: TaskLifecycleStatus::Completed,
                    },
                )
                .icon(IconName::Check),
            ));
            entries.push(ContextMenuEntry::Item(
                ContextMenuItem::new(
                    "task.drop",
                    "放弃任务",
                    ContextMenuAction::SetTaskStatus {
                        task_id,
                        status: TaskLifecycleStatus::Dropped,
                    },
                )
                .icon(IconName::MinusCircle),
            ));
        }
        TaskLifecycleStatus::Completed => {
            entries.push(ContextMenuEntry::Item(
                ContextMenuItem::new(
                    "task.reactivate",
                    "重新激活",
                    ContextMenuAction::SetTaskStatus {
                        task_id,
                        status: TaskLifecycleStatus::Active,
                    },
                )
                .icon(IconName::RotateCcw),
            ));
            entries.push(ContextMenuEntry::Item(
                ContextMenuItem::new(
                    "task.drop",
                    "放弃任务",
                    ContextMenuAction::SetTaskStatus {
                        task_id,
                        status: TaskLifecycleStatus::Dropped,
                    },
                )
                .icon(IconName::MinusCircle),
            ));
        }
        TaskLifecycleStatus::Dropped => {
            entries.push(ContextMenuEntry::Item(
                ContextMenuItem::new(
                    "task.complete",
                    "完成",
                    ContextMenuAction::SetTaskStatus {
                        task_id,
                        status: TaskLifecycleStatus::Completed,
                    },
                )
                .icon(IconName::Check),
            ));
            entries.push(ContextMenuEntry::Item(
                ContextMenuItem::new(
                    "task.reactivate",
                    "重新激活",
                    ContextMenuAction::SetTaskStatus {
                        task_id,
                        status: TaskLifecycleStatus::Active,
                    },
                )
                .icon(IconName::RotateCcw),
            ));
        }
    }

    // Own vs inherited flag wording
    let (flag_label, next_flagged) = if input.own_flagged {
        ("取消旗标", false)
    } else if input.inherited_flagged {
        ("标上自身旗标", true)
    } else {
        ("标上旗标", true)
    };
    entries.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.toggle_flag",
            flag_label,
            ContextMenuAction::ToggleTaskFlag {
                task_id,
                flagged: next_flagged,
            },
        )
        .icon(IconName::Flag),
    ));

    // 2. Quick scheduling submenus
    entries.push(ContextMenuEntry::Separator);

    let due_children = vec![
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "task.due.today",
                "今天截止",
                ContextMenuAction::QuickSetTaskDue {
                    task_id,
                    preset: QuickDuePreset::Today,
                },
            )
            .icon(IconName::CalendarCheck),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "task.due.tomorrow",
                "明天截止",
                ContextMenuAction::QuickSetTaskDue {
                    task_id,
                    preset: QuickDuePreset::Tomorrow,
                },
            )
            .icon(IconName::Calendar),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "task.due.next_week",
                "下周截止",
                ContextMenuAction::QuickSetTaskDue {
                    task_id,
                    preset: QuickDuePreset::NextWeek,
                },
            )
            .icon(IconName::Calendar),
        ),
        ContextMenuEntry::Separator,
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "task.due.clear",
                "清除截止日期",
                ContextMenuAction::QuickSetTaskDue {
                    task_id,
                    preset: QuickDuePreset::Clear,
                },
            )
            .icon(IconName::Close)
            .enabled(input.has_due_at),
        ),
    ];
    entries.push(ContextMenuEntry::Submenu(
        ContextMenuSubmenu::new("task.quick_due", "快速设截止日", due_children)
            .icon(IconName::Calendar),
    ));

    let defer_children = vec![
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "task.defer.tomorrow",
                "推迟到明天",
                ContextMenuAction::QuickSetTaskDefer {
                    task_id,
                    preset: QuickDeferPreset::Tomorrow,
                },
            )
            .icon(IconName::Clock),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "task.defer.next_week",
                "推迟到下周",
                ContextMenuAction::QuickSetTaskDefer {
                    task_id,
                    preset: QuickDeferPreset::NextWeek,
                },
            )
            .icon(IconName::Clock),
        ),
        ContextMenuEntry::Separator,
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "task.defer.clear",
                "清除推迟日期",
                ContextMenuAction::QuickSetTaskDefer {
                    task_id,
                    preset: QuickDeferPreset::Clear,
                },
            )
            .icon(IconName::Close)
            .enabled(input.has_defer_at),
        ),
    ];
    entries.push(ContextMenuEntry::Submenu(
        ContextMenuSubmenu::new("task.quick_defer", "快速推迟", defer_children)
            .icon(IconName::Clock),
    ));

    // 3. Hierarchy & container organization
    entries.push(ContextMenuEntry::Separator);

    entries.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.create_below",
            "在下方新建动作",
            ContextMenuAction::CreateTaskBelow { task_id },
        )
        .icon(IconName::Plus),
    ));
    entries.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.add_subtask",
            "添加子动作",
            ContextMenuAction::AddSubtask { task_id },
        )
        .icon(IconName::ListTree),
    ));
    entries.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.indent",
            "缩进为子动作",
            ContextMenuAction::IndentTask { task_id },
        )
        .icon(IconName::Indent)
        .shortcut("Ctrl+]")
        .enabled(input.can_indent),
    ));
    entries.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.outdent",
            "提升层级",
            ContextMenuAction::OutdentTask { task_id },
        )
        .icon(IconName::Outdent)
        .shortcut("Ctrl+[")
        .enabled(input.can_outdent),
    ));

    let mut move_children = Vec::with_capacity(input.active_projects.len() + 2);
    move_children.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.move.inbox",
            "收件箱",
            ContextMenuAction::MoveTaskToProject {
                task_id,
                project_id: None,
            },
        )
        .icon(IconName::Inbox)
        .checked(input.project_id.is_none()),
    ));
    if !input.active_projects.is_empty() {
        move_children.push(ContextMenuEntry::Separator);
        for project in &input.active_projects {
            move_children.push(ContextMenuEntry::Item(
                ContextMenuItem::new(
                    format!("task.move.project.{}", project.id),
                    project.display_label(),
                    ContextMenuAction::MoveTaskToProject {
                        task_id,
                        project_id: Some(project.id),
                    },
                )
                .icon(IconName::Folders)
                .checked(input.project_id == Some(project.id)),
            ));
        }
    }
    entries.push(ContextMenuEntry::Submenu(
        ContextMenuSubmenu::new("task.move_to_project", "移至项目", move_children)
            .icon(IconName::Folders),
    ));

    // 4. Duplicate, Convert & Clipboard Outline (`OPT-18`, `OPT-19`, `OPT-21`)
    entries.push(ContextMenuEntry::Separator);

    entries.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.duplicate",
            "创建副本",
            ContextMenuAction::DuplicateTask { task_id },
        )
        .icon(IconName::Copy)
        .shortcut("Ctrl+D"),
    ));
    entries.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.convert_to_project",
            "转为项目",
            ContextMenuAction::ConvertTaskToProject { task_id },
        )
        .icon(IconName::Folders),
    ));

    entries.push(ContextMenuEntry::Separator);

    entries.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.copy_markdown",
            "复制为 Markdown 清单",
            ContextMenuAction::CopyTaskAsMarkdown { task_id },
        )
        .icon(IconName::FileText),
    ));
    entries.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.copy_taskpaper",
            "复制为 TaskPaper",
            ContextMenuAction::CopyTaskAsTaskPaper { task_id },
        )
        .icon(IconName::FileText),
    ));
    entries.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.import_outline",
            "粘贴导入大纲清单…",
            ContextMenuAction::ImportOutlineToTaskContainer { task_id },
        )
        .icon(IconName::Plus)
        .shortcut("Ctrl+Shift+V"),
    ));

    // 5. Utilities & destructive cleanup
    entries.push(ContextMenuEntry::Separator);

    entries.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.copy_title",
            "复制任务标题",
            ContextMenuAction::CopyTaskTitle {
                task_id,
                title: input.title.clone(),
            },
        )
        .icon(IconName::Copy),
    ));
    entries.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.edit_inspector",
            "在检查器中编辑",
            ContextMenuAction::EditTaskInInspector { task_id },
        )
        .icon(IconName::Edit),
    ));
    if let Some(project_id) = input.project_id
        && !input.in_owning_project_view
    {
        entries.push(ContextMenuEntry::Item(
            ContextMenuItem::new(
                "task.jump_to_project",
                "跳转到所属项目",
                ContextMenuAction::JumpToTaskProject {
                    task_id,
                    project_id,
                },
            )
            .icon(IconName::ArrowUpRight),
        ));
    }

    entries.push(ContextMenuEntry::Separator);
    entries.push(ContextMenuEntry::Item(
        ContextMenuItem::new(
            "task.delete",
            "删除任务",
            ContextMenuAction::DeleteTask { task_id },
        )
        .icon(IconName::Trash)
        .shortcut("Del")
        .danger(),
    ));

    entries
}

/// Context snapshot for building a project outline row menu via [`build_project_context_menu`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ProjectContextMenuInput {
    pub project_id: Uuid,
    pub title: String,
    pub status: ProjectStatus,
    pub project_type: ProjectType,
    /// Whether this project is already an active global Focus target (`OPT-14`).
    pub is_focused: bool,
}

/// Builds the right-click context menu for a project row in the Projects outline.
pub fn build_project_context_menu(input: &ProjectContextMenuInput) -> Vec<ContextMenuEntry> {
    let project_id = input.project_id;

    let status_children = [
        ProjectStatus::Active,
        ProjectStatus::OnHold,
        ProjectStatus::Completed,
        ProjectStatus::Dropped,
    ]
    .into_iter()
    .map(|status| {
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                format!("project.status.{}", status.as_str()),
                project_status_label(status),
                ContextMenuAction::SetProjectStatus { project_id, status },
            )
            .icon(project_status_icon(status))
            .checked(input.status == status),
        )
    })
    .collect();

    let type_children = [
        (ProjectType::Parallel, "并行", IconName::List),
        (ProjectType::Sequential, "顺序", IconName::ListOrdered),
        (ProjectType::SingleActions, "单项列表", IconName::Layers),
    ]
    .into_iter()
    .map(|(project_type, label, icon)| {
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                format!("project.type.{}", project_type.as_str()),
                label,
                ContextMenuAction::SetProjectType {
                    project_id,
                    project_type,
                },
            )
            .icon(icon)
            .checked(input.project_type == project_type),
        )
    })
    .collect();

    let focus_item = if input.is_focused {
        ContextMenuItem::new(
            "project.exit_focus",
            "退出聚焦",
            ContextMenuAction::ExitFocus,
        )
        .icon(IconName::Close)
    } else {
        ContextMenuItem::new(
            "project.focus",
            "聚焦此项目",
            ContextMenuAction::FocusProject { project_id },
        )
        .icon(IconName::Eye)
    };

    let duplicate_label = if input.status == ProjectStatus::OnHold {
        "从模板新建活跃项目"
    } else {
        "复制项目"
    };

    vec![
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "project.create_task",
                "在此新建动作",
                ContextMenuAction::CreateTaskInProject { project_id },
            )
            .icon(IconName::Plus),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "project.edit_inspector",
                "在检查器中编辑 / 重命名",
                ContextMenuAction::EditProjectInInspector { project_id },
            )
            .icon(IconName::Edit),
        ),
        ContextMenuEntry::Item(focus_item),
        ContextMenuEntry::Separator,
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "project.duplicate",
                duplicate_label,
                ContextMenuAction::DuplicateProject { project_id },
            )
            .icon(IconName::Copy)
            .shortcut("Ctrl+D"),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "project.convert_to_action_group",
                "转为行动组（移入收件箱）",
                ContextMenuAction::ConvertProjectToActionGroup { project_id },
            )
            .icon(IconName::ListTree),
        ),
        ContextMenuEntry::Separator,
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "project.copy_markdown",
                "复制为 Markdown 清单",
                ContextMenuAction::CopyProjectAsMarkdown { project_id },
            )
            .icon(IconName::FileText),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "project.copy_taskpaper",
                "复制为 TaskPaper",
                ContextMenuAction::CopyProjectAsTaskPaper { project_id },
            )
            .icon(IconName::FileText),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "project.import_outline",
                "粘贴导入大纲清单…",
                ContextMenuAction::ImportOutlineToProject { project_id },
            )
            .icon(IconName::Plus)
            .shortcut("Ctrl+Shift+V"),
        ),
        ContextMenuEntry::Separator,
        ContextMenuEntry::Submenu(
            ContextMenuSubmenu::new("project.status", "切换项目状态", status_children)
                .icon(project_status_icon(input.status)),
        ),
        ContextMenuEntry::Submenu(
            ContextMenuSubmenu::new("project.type", "执行类型", type_children).icon(IconName::List),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "project.mark_reviewed",
                "标记已完成定期检查",
                ContextMenuAction::MarkProjectReviewed { project_id },
            )
            .icon(IconName::CalendarCheck)
            .enabled(!input.status.is_closed()),
        ),
        ContextMenuEntry::Separator,
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "project.delete",
                "删除项目",
                ContextMenuAction::DeleteProject { project_id },
            )
            .icon(IconName::Trash)
            .shortcut("Del")
            .danger(),
        ),
    ]
}

/// Context snapshot for building a folder outline row menu via [`build_folder_context_menu`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct FolderContextMenuInput {
    pub folder_id: Uuid,
    pub title: String,
    pub status: FolderStatus,
    /// Whether this folder is already an active global Focus target (`OPT-14`).
    pub is_focused: bool,
}

/// Builds the right-click context menu for a folder row in the Projects outline.
pub fn build_folder_context_menu(input: &FolderContextMenuInput) -> Vec<ContextMenuEntry> {
    let folder_id = input.folder_id;

    let status_children = vec![
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "folder.status.active",
                "活跃",
                ContextMenuAction::SetFolderStatus {
                    folder_id,
                    status: FolderStatus::Active,
                },
            )
            .icon(IconName::Play)
            .checked(input.status == FolderStatus::Active),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "folder.status.dropped",
                "已放弃",
                ContextMenuAction::SetFolderStatus {
                    folder_id,
                    status: FolderStatus::Dropped,
                },
            )
            .icon(IconName::MinusCircle)
            .checked(input.status == FolderStatus::Dropped),
        ),
    ];

    let focus_item = if input.is_focused {
        ContextMenuItem::new(
            "folder.exit_focus",
            "退出聚焦",
            ContextMenuAction::ExitFocus,
        )
        .icon(IconName::Close)
    } else {
        ContextMenuItem::new(
            "folder.focus",
            "聚焦此文件夹",
            ContextMenuAction::FocusFolder { folder_id },
        )
        .icon(IconName::Eye)
    };

    vec![
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "folder.create_project",
                "在此新建项目",
                ContextMenuAction::CreateProjectInFolder { folder_id },
            )
            .icon(IconName::Plus),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "folder.create_subfolder",
                "新建子文件夹",
                ContextMenuAction::CreateSubfolder { folder_id },
            )
            .icon(IconName::FolderPlus),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "folder.rename",
                "重命名文件夹",
                ContextMenuAction::RenameFolder { folder_id },
            )
            .icon(IconName::Edit),
        ),
        ContextMenuEntry::Item(focus_item),
        ContextMenuEntry::Separator,
        ContextMenuEntry::Submenu(
            ContextMenuSubmenu::new("folder.status", "切换文件夹状态", status_children)
                .icon(IconName::Folder),
        ),
        ContextMenuEntry::Separator,
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "folder.delete",
                "删除文件夹",
                ContextMenuAction::DeleteFolder { folder_id },
            )
            .icon(IconName::Trash)
            .shortcut("Del")
            .danger(),
        ),
    ]
}

/// Context snapshot for building a tag outline row menu via [`build_tag_context_menu`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct TagContextMenuInput {
    pub tag_id: Uuid,
    pub title: String,
    pub status: TagStatus,
}

/// Builds the right-click context menu for a tag row in the Tags outline.
pub fn build_tag_context_menu(input: &TagContextMenuInput) -> Vec<ContextMenuEntry> {
    let tag_id = input.tag_id;

    let (status_id, status_label, status_icon, next_status) = match input.status {
        TagStatus::Active => (
            "tag.set_on_hold",
            "设为搁置",
            IconName::Pause,
            TagStatus::OnHold,
        ),
        TagStatus::OnHold => (
            "tag.resume_active",
            "恢复活跃",
            IconName::Play,
            TagStatus::Active,
        ),
    };

    vec![
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "tag.create_task",
                "在此标签下新建动作",
                ContextMenuAction::CreateTaskWithTag { tag_id },
            )
            .icon(IconName::Plus),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "tag.create_child",
                "新建子标签",
                ContextMenuAction::CreateChildTag { tag_id },
            )
            .icon(IconName::Tag),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "tag.edit_inspector",
                "在检查器中编辑",
                ContextMenuAction::EditTagInInspector { tag_id },
            )
            .icon(IconName::Edit),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "tag.rename",
                "重命名标签",
                ContextMenuAction::RenameTag { tag_id },
            )
            .icon(IconName::Edit),
        ),
        ContextMenuEntry::Separator,
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                status_id,
                status_label,
                ContextMenuAction::SetTagStatus {
                    tag_id,
                    status: next_status,
                },
            )
            .icon(status_icon),
        ),
        ContextMenuEntry::Separator,
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "tag.delete",
                "删除标签",
                ContextMenuAction::DeleteTag { tag_id },
            )
            .icon(IconName::Trash)
            .shortcut("Del")
            .danger(),
        ),
    ]
}

/// Context snapshot for building a perspective outline row menu via
/// [`build_perspective_context_menu`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PerspectiveContextMenuInput {
    pub target: PerspectiveTarget,
    pub title: String,
    /// When `true` (e.g. built-in「今天可做」), rule editing and deletion are disabled.
    pub is_builtin: bool,
    /// Whether this perspective is currently pinned to the left narrow colored icon rail (`OPT-16`).
    pub is_pinned: bool,
}

/// Builds the right-click context menu for a built-in or custom perspective row.
pub fn build_perspective_context_menu(
    input: &PerspectiveContextMenuInput,
) -> Vec<ContextMenuEntry> {
    let target = input.target;
    let mutable = !input.is_builtin;
    let pin_label = if input.is_pinned {
        "从左侧图标轨取消固定"
    } else {
        "固定到左侧图标轨"
    };

    vec![
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "perspective.toggle_pin",
                pin_label,
                ContextMenuAction::TogglePinPerspective { target },
            )
            .icon(IconName::Sidebar)
            .checked(input.is_pinned),
        ),
        ContextMenuEntry::Separator,
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "perspective.edit",
                "编辑透视规则...",
                ContextMenuAction::EditPerspective { target },
            )
            .icon(IconName::Edit)
            .enabled(mutable),
        ),
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "perspective.duplicate",
                "复制为新透视",
                ContextMenuAction::DuplicatePerspective { target },
            )
            .icon(IconName::Copy),
        ),
        ContextMenuEntry::Separator,
        ContextMenuEntry::Item(
            ContextMenuItem::new(
                "perspective.delete",
                "删除透视",
                ContextMenuAction::DeletePerspective { target },
            )
            .icon(IconName::Trash)
            .shortcut("Del")
            .enabled(mutable)
            .danger(),
        ),
    ]
}

// ---------------------------------------------------------------------------
// 4. ContextMenuState State Machine & Right-Click Trigger Detection
// ---------------------------------------------------------------------------

#[derive(Debug, Clone)]
struct OpenSubmenuState {
    parent_index: usize,
    highlighted_index: Option<usize>,
    scroll_y: f32,
    panel_rect: Rect,
    scroll_highlight_into_view: bool,
}

#[derive(Debug, Clone)]
struct OpenContextMenu {
    anchor: Point,
    target: ContextMenuTarget,
    entries: Vec<ContextMenuEntry>,
    highlighted_index: Option<usize>,
    open_submenu: Option<OpenSubmenuState>,
    scroll_y: f32,
    panel_rect: Rect,
    entry_rects: Vec<Rect>,
    just_opened: bool,
    scroll_highlight_into_view: bool,
    last_pointer_pos: Option<(f32, f32)>,
}

/// Immediate-mode desktop context menu state machine (`OPT-03`).
///
/// Closed state holds `open: None` with zero per-frame allocations, zero overlay declarations,
/// and zero repaints.
#[derive(Debug, Clone, Default)]
pub struct ContextMenuState {
    open: Option<OpenContextMenu>,
    generation: u64,
    suppress_secondary_for_drag: bool,
}

impl ContextMenuState {
    /// Creates a closed [`ContextMenuState`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Opens (or seamlessly replaces) the context menu at logical window coordinate `anchor`.
    pub fn open_at(
        &mut self,
        anchor: Point,
        target: ContextMenuTarget,
        entries: Vec<ContextMenuEntry>,
    ) {
        self.generation = self.generation.wrapping_add(1);
        let entry_count = entries.len();
        self.open = Some(OpenContextMenu {
            anchor,
            target,
            entries,
            highlighted_index: None,
            open_submenu: None,
            scroll_y: 0.0,
            panel_rect: Rect::default(),
            entry_rects: vec![Rect::default(); entry_count],
            just_opened: true,
            scroll_highlight_into_view: false,
            last_pointer_pos: Some((anchor.x, anchor.y)),
        });
    }

    /// Closes any currently open context menu and flyout submenu.
    pub fn close(&mut self) {
        self.open = None;
    }

    /// Returns `true` while a context menu is open.
    pub const fn is_open(&self) -> bool {
        self.open.is_some()
    }

    /// Returns the entity target of the currently open menu, if any.
    pub fn target(&self) -> Option<&ContextMenuTarget> {
        self.open.as_ref().map(|menu| &menu.target)
    }

    /// Returns the original logical anchor point of the currently open menu, if any.
    pub fn anchor(&self) -> Option<Point> {
        self.open.as_ref().map(|menu| menu.anchor)
    }

    /// Returns the root entries of the currently open menu (empty when closed).
    pub fn entries(&self) -> &[ContextMenuEntry] {
        self.open
            .as_ref()
            .map_or(&[], |menu| menu.entries.as_slice())
    }

    /// Returns the highlighted root entry index, if any.
    pub fn highlighted_index(&self) -> Option<usize> {
        self.open.as_ref().and_then(|menu| menu.highlighted_index)
    }

    /// Returns the parent entry index of the currently expanded submenu, if any.
    pub fn open_submenu_index(&self) -> Option<usize> {
        self.open
            .as_ref()
            .and_then(|menu| menu.open_submenu.as_ref().map(|sub| sub.parent_index))
    }

    /// Returns the highlighted child index inside the currently expanded submenu, if any.
    pub fn submenu_highlighted_index(&self) -> Option<usize> {
        self.open.as_ref().and_then(|menu| {
            menu.open_submenu
                .as_ref()
                .and_then(|sub| sub.highlighted_index)
        })
    }

    /// Returns the most recently computed/measured logical bounding rectangle of the root menu.
    pub fn panel_rect(&self) -> Option<Rect> {
        self.open
            .as_ref()
            .map(|menu| menu.panel_rect)
            .filter(|rect| rect.w > 0.0 && rect.h > 0.0)
    }

    /// Returns the most recently computed/measured logical bounding rectangle of the open submenu.
    pub fn submenu_panel_rect(&self) -> Option<Rect> {
        self.open
            .as_ref()
            .and_then(|menu| menu.open_submenu.as_ref().map(|sub| sub.panel_rect))
            .filter(|rect| rect.w > 0.0 && rect.h > 0.0)
    }

    /// Returns the most recently measured vertical scroll offset of the root menu.
    pub fn scroll_y(&self) -> f32 {
        self.open.as_ref().map_or(0.0, |menu| menu.scroll_y)
    }

    /// Returns the most recently measured vertical scroll offset of the open submenu.
    pub fn submenu_scroll_y(&self) -> f32 {
        self.open
            .as_ref()
            .and_then(|menu| menu.open_submenu.as_ref().map(|sub| sub.scroll_y))
            .unwrap_or(0.0)
    }

    /// Returns `true` when `point` falls inside either the open root menu panel or its open
    /// flyout submenu panel.
    pub fn contains_point(&self, point: Point) -> bool {
        let Some(menu) = &self.open else {
            return false;
        };
        let in_root = menu.panel_rect.w > 0.0
            && menu.panel_rect.h > 0.0
            && menu.panel_rect.contains(point.x, point.y);
        if in_root {
            return true;
        }
        menu.open_submenu.as_ref().is_some_and(|sub| {
            sub.panel_rect.w > 0.0
                && sub.panel_rect.h > 0.0
                && sub.panel_rect.contains(point.x, point.y)
        })
    }

    /// Synchronizes drag-and-drop state **before** calling [`DragDropState::begin_frame`].
    ///
    /// When a pending or active drag is underway:
    /// - Any open context menu is closed immediately;
    /// - If `ui.input().secondary` is set (the user right-clicked to cancel the drag), right-click
    ///   context menu triggers are suppressed for the remainder of this input frame even after
    ///   [`DragDropState::begin_frame`] resets the drag to `Idle`.
    pub fn sync_drag_state(&mut self, ui: &Ui<'_>, drag_drop: &DragDropState) {
        let drag_engaged = !drag_drop.is_idle();
        if drag_engaged {
            if self.is_open() {
                self.close();
            }
            if ui.input().secondary {
                self.suppress_secondary_for_drag = true;
            }
        } else if !ui.input().secondary {
            self.suppress_secondary_for_drag = false;
        }
    }

    /// Returns `true` when right-click context menu opening is suppressed because a drag is
    /// active or was just cancelled by right-click on this frame.
    pub const fn is_drag_suppressed(&self) -> bool {
        self.suppress_secondary_for_drag
    }

    /// Returns `true` if `open_at` was called during the current frame before `render_context_menu`.
    pub fn was_just_opened(&self) -> bool {
        self.open.as_ref().is_some_and(|menu| menu.just_opened)
    }

    /// Closes the menu if the window loses focus (`focused == false`).
    pub fn handle_window_focus(&mut self, focused: bool) -> bool {
        if !focused && self.is_open() {
            self.close();
            true
        } else {
            false
        }
    }

    /// Opens the submenu at root index `parent_index` if it is an enabled submenu.
    ///
    /// When `highlight_first` is `true`, automatically highlights the submenu's first navigable
    /// child entry (used by keyboard `ArrowRight` / `Enter`).
    pub fn open_submenu(&mut self, parent_index: usize, highlight_first: bool) -> bool {
        let Some(menu) = &mut self.open else {
            return false;
        };
        let Some(ContextMenuEntry::Submenu(sub)) = menu.entries.get(parent_index) else {
            return false;
        };
        if !sub.enabled {
            return false;
        }
        let initial_hl = if highlight_first {
            first_navigable_index(&sub.children)
        } else {
            None
        };
        let same_parent = menu
            .open_submenu
            .as_ref()
            .is_some_and(|existing| existing.parent_index == parent_index);
        if same_parent {
            if highlight_first
                && let Some(existing) = &mut menu.open_submenu
                && existing.highlighted_index.is_none()
            {
                existing.highlighted_index = initial_hl;
                existing.scroll_highlight_into_view = initial_hl.is_some();
            }
            return true;
        }
        menu.highlighted_index = Some(parent_index);
        menu.open_submenu = Some(OpenSubmenuState {
            parent_index,
            highlighted_index: initial_hl,
            scroll_y: 0.0,
            panel_rect: Rect::default(),
            scroll_highlight_into_view: initial_hl.is_some(),
        });
        true
    }

    /// Closes the currently open flyout submenu while keeping the root menu open.
    pub fn close_submenu(&mut self) -> bool {
        let Some(menu) = &mut self.open else {
            return false;
        };
        menu.open_submenu.take().is_some()
    }

    /// Processes a single desktop navigation key while the menu is open.
    ///
    /// - `ArrowDown` / `ArrowUp`: cycles through enabled entries (skipping separators, headers,
    ///   and disabled items) inside the active menu level.
    /// - `ArrowRight`: expands a highlighted enabled submenu and highlights its first enabled item.
    /// - `ArrowLeft`: collapses an open submenu back to its parent entry.
    /// - `Enter` / `Space`: executes the highlighted enabled item (closing the menu and returning
    ///   `Some(action)`), or expands a highlighted enabled submenu.
    /// - `Escape`: closes the entire context menu.
    pub fn handle_key(&mut self, key: Key) -> Option<ContextMenuAction> {
        let menu = self.open.as_mut()?;

        match key {
            Key::Escape => {
                self.open = None;
                None
            }
            Key::Down => {
                if let Some(sub) = &mut menu.open_submenu
                    && let Some(ContextMenuEntry::Submenu(def)) = menu.entries.get(sub.parent_index)
                {
                    sub.highlighted_index =
                        next_navigable_index(&def.children, sub.highlighted_index, true);
                    sub.scroll_highlight_into_view = sub.highlighted_index.is_some();
                } else {
                    menu.highlighted_index =
                        next_navigable_index(&menu.entries, menu.highlighted_index, true);
                    menu.scroll_highlight_into_view = menu.highlighted_index.is_some();
                }
                None
            }
            Key::Up => {
                if let Some(sub) = &mut menu.open_submenu
                    && let Some(ContextMenuEntry::Submenu(def)) = menu.entries.get(sub.parent_index)
                {
                    sub.highlighted_index =
                        next_navigable_index(&def.children, sub.highlighted_index, false);
                    sub.scroll_highlight_into_view = sub.highlighted_index.is_some();
                } else {
                    menu.highlighted_index =
                        next_navigable_index(&menu.entries, menu.highlighted_index, false);
                    menu.scroll_highlight_into_view = menu.highlighted_index.is_some();
                }
                None
            }
            Key::Right => {
                if menu.open_submenu.is_none()
                    && let Some(idx) = menu.highlighted_index
                {
                    let _ = self.open_submenu(idx, true);
                }
                None
            }
            Key::Left => {
                if let Some(sub) = menu.open_submenu.take() {
                    menu.highlighted_index = Some(sub.parent_index);
                    menu.scroll_highlight_into_view = true;
                }
                None
            }
            Key::Enter | Key::Space => {
                if let Some(sub) = &menu.open_submenu
                    && let Some(ContextMenuEntry::Submenu(def)) = menu.entries.get(sub.parent_index)
                {
                    if let Some(child_idx) = sub.highlighted_index
                        && let Some(ContextMenuEntry::Item(item)) = def.children.get(child_idx)
                        && item.enabled
                    {
                        let action = item.action.clone();
                        self.open = None;
                        return Some(action);
                    }
                    return None;
                }

                if let Some(idx) = menu.highlighted_index {
                    match menu.entries.get(idx) {
                        Some(ContextMenuEntry::Item(item)) if item.enabled => {
                            let action = item.action.clone();
                            self.open = None;
                            return Some(action);
                        }
                        Some(ContextMenuEntry::Submenu(sub)) if sub.enabled => {
                            let _ = self.open_submenu(idx, true);
                        }
                        _ => {}
                    }
                }
                None
            }
            _ => None,
        }
    }

    /// Convenience helper combining [`context_menu_trigger_point`] with [`Self::open_at`].
    ///
    /// Returns `true` if a right-click on `response` opened the context menu this pass.
    pub fn open_if_triggered(
        &mut self,
        ui: &Ui<'_>,
        response: &Response,
        drag_active: bool,
        build: impl FnOnce() -> (ContextMenuTarget, Vec<ContextMenuEntry>),
    ) -> bool {
        let Some(anchor) = context_menu_trigger_point(ui, response, self, drag_active) else {
            return false;
        };
        let (target, entries) = build();
        self.open_at(anchor, target, entries);
        true
    }
}

/// Detects whether a desktop secondary (right-button) click occurred on `response` and should open
/// a context menu at the returned logical [`Point`].
///
/// Guarantees:
/// - Never fires while `drag_active == true` or while `state.is_drag_suppressed()` is active
///   (preserving `drag_drop.rs`'s right-click drag cancellation without conflict).
/// - When no menu is open, matches both direct `response.secondary_clicked()` and container-level
///   `response.hovered() && ui.input().secondary` so right-clicking over child labels/icons inside
///   a row container reliably opens the row's menu while respecting scroll clipping and z-order.
/// - When a menu is already open, allows seamless right-click switching onto another row outside
///   the currently open menu panels (ignoring right-clicks inside the open menu itself).
pub fn context_menu_trigger_point(
    ui: &Ui<'_>,
    response: &Response,
    state: &ContextMenuState,
    drag_active: bool,
) -> Option<Point> {
    context_menu_trigger_point_excluding(ui, response, &[], state, drag_active)
}

/// Like [`context_menu_trigger_point`], additionally suppressing the trigger if any child widget
/// in `excluded` currently owns the hover or secondary click.
pub fn context_menu_trigger_point_excluding(
    ui: &Ui<'_>,
    response: &Response,
    excluded: &[&Response],
    state: &ContextMenuState,
    drag_active: bool,
) -> Option<Point> {
    if drag_active || state.is_drag_suppressed() {
        return None;
    }
    let input = ui.input();
    if !input.secondary || input.cancel {
        return None;
    }
    let (px, py) = input.pointer?;
    let point = Point::new(px, py);
    if state.was_just_opened() && state.anchor() == Some(point) {
        return None;
    }

    let rect = response.rect();
    if rect.w <= 0.0 || rect.h <= 0.0 {
        return None;
    }

    if excluded
        .iter()
        .any(|child| child.secondary_clicked() || child.hovered())
    {
        return None;
    }

    if state.is_open() {
        // Right-clicking inside an already-open menu panel never re-triggers underlying rows.
        if state.contains_point(point) {
            return None;
        }
        // Outside the open menu panel, allow seamless one-click switching to any row under cursor.
        let (win_w, win_h) = ui.window_size();
        if px >= 0.0 && py >= 0.0 && px <= win_w && py <= win_h && rect.contains(px, py) {
            return Some(point);
        }
        None
    } else if response.secondary_clicked() || (response.hovered() && rect.contains(px, py)) {
        Some(point)
    } else {
        None
    }
}

// ---------------------------------------------------------------------------
// 5. CPUI Floating Overlay Renderer
// ---------------------------------------------------------------------------

/// Renders the active desktop context menu (and any expanded flyout submenu) as top-level CPUI
/// floating overlays, returning `Some(ContextMenuAction)` when an enabled item is activated.
///
/// When `!state.is_open()`, returns `None` immediately with zero nodes declared and zero repaints.
pub fn render_context_menu(
    ui: &mut Ui<'_>,
    state: &mut ContextMenuState,
) -> Option<ContextMenuAction> {
    if !state.is_open() {
        return None;
    }
    let palette = Palette::from_theme(&ui.theme());
    render_context_menu_with_palette(ui, &palette, state)
}

/// Crate-internal helper reusing an already-resolved [`Palette`].
pub(crate) fn render_context_menu_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut ContextMenuState,
) -> Option<ContextMenuAction> {
    if !state.is_open() {
        return None;
    }

    let (win_w, win_h) = ui.window_size();
    let input_pressed = ui.input().pressed;
    let input_secondary = ui.input().secondary;
    let input_pointer = ui.input().pointer;
    let input_keys: Vec<Key> = ui.input().keys.clone();

    // 1. Handle outside-click / external right-click dismissal.
    //    CPUI may execute multiple layout-settle passes within a single frame while carrying the
    //    same opening `input_secondary` event; treat a repeated pass at the opening anchor as part
    //    of the opening frame so menus that flip away from right/bottom edges never self-dismiss.
    let same_opening_secondary = state.open.as_ref().is_some_and(|m| {
        m.just_opened && input_secondary && input_pointer == Some((m.anchor.x, m.anchor.y))
    });
    if !same_opening_secondary && (input_pressed || input_secondary) {
        let inside = input_pointer.is_some_and(|(px, py)| state.contains_point(Point::new(px, py)));
        if !inside {
            state.close();
            return None;
        }
    }

    // 2. Process keyboard navigation (`ArrowDown/Up/Left/Right`, `Enter`, `Space`, `Escape`).
    for key in input_keys {
        if let Some(action) = state.handle_key(key) {
            return Some(action);
        }
        if !state.is_open() {
            return None;
        }
    }

    let generation = state.generation;
    let menu = state.open.as_mut()?;
    menu.just_opened = same_opening_secondary;

    let pointer_moved = input_pointer != menu.last_pointer_pos;
    if input_pointer.is_some() {
        menu.last_pointer_pos = input_pointer;
    }

    // Compute viewport-clamped root layout.
    let root_content_h = estimate_entries_height(&menu.entries);
    let root_width = compute_panel_width(
        &menu.entries,
        CONTEXT_MENU_MIN_WIDTH,
        CONTEXT_MENU_MAX_WIDTH,
    );
    let root_layout = clamp_menu_to_viewport(menu.anchor, root_width, root_content_h, win_w, win_h);
    if menu.panel_rect.w <= 0.0 || menu.panel_rect.h <= 0.0 {
        menu.panel_rect = root_layout.rect();
    }

    let colors = MenuVisualTokens::from_palette(palette);
    let mut triggered_action: Option<ContextMenuAction> = None;
    let mut hover_root_item: Option<usize> = None;
    let mut hover_root_submenu: Option<usize> = None;
    let mut clicked_root_submenu: Option<usize> = None;
    let mut hover_sub_item: Option<usize> = None;

    // 3. Layer 1: Full-screen transparent scrim overlay intercepts clicks outside the menu so
    //    dismissing the menu never accidentally activates underlying widgets.
    ui.key(("fovea-context-menu-scrim", generation), |ui| {
        let _ = ui.overlay(Place::Fill).children_with_response(|_| {});
    });

    // 4. Layer 2: Root context menu panel overlay.
    let root_entries = menu.entries.clone();
    let root_highlighted = menu.highlighted_index;
    let root_open_sub = menu.open_submenu.as_ref().map(|s| s.parent_index);
    let root_scroll_into_view = menu.scroll_highlight_into_view;
    menu.scroll_highlight_into_view = false;

    let mut new_entry_rects = vec![Rect::default(); root_entries.len()];
    let mut measured_root_scroll_y = menu.scroll_y;
    let prev_root_panel_rect = menu.panel_rect;
    let body_max_h = (root_layout.max_height - 2.0).max(CONTEXT_MENU_ITEM_HEIGHT);

    let (root_anchor_rect, root_panel_resp) =
        ui.key(("fovea-context-menu-root", generation), |ui| {
            ui.overlay(Place::At(root_layout.origin.x, root_layout.origin.y))
                .w(root_layout.width)
                .bg(colors.panel_bg)
                .border(1, colors.panel_border)
                .rounded(10)
                .shadow(18, 6, colors.panel_shadow)
                .children_with_response(|ui| {
                    // Hidden 0x0 keyboard focus trap claims menu navigation keys so underlying views
                    // ignore Up/Down/Left/Right/Enter/Space/Escape while the menu is open.
                    let focus_trap = ui
                        .canvas(0, 0)
                        .focusable()
                        .keys(&MENU_INTERCEPTED_KEYS)
                        .aria_role(Role::Menu)
                        .aria_label("上下文菜单")
                        .paint(|_| {});
                    ui.focus(&focus_trap);

                    ui.scroll()
                        .w_fill()
                        .max_h(body_max_h)
                        .px(CONTEXT_MENU_PADDING_X)
                        .py(CONTEXT_MENU_PADDING_Y)
                        .children(|ui| {
                            let (_, anchor_resp) =
                                ui.column().w_fill().h(0).children_with_response(|_| {});
                            let has_any_icon = root_entries.iter().any(entry_has_icon);

                            for (idx, entry) in root_entries.iter().enumerate() {
                                match entry {
                                    ContextMenuEntry::Separator => {
                                        render_separator(ui, colors.separator);
                                    }
                                    ContextMenuEntry::SectionHeader(title) => {
                                        render_section_header(ui, title, colors.section_fg);
                                    }
                                    ContextMenuEntry::Item(item) => {
                                        let is_highlighted = root_highlighted == Some(idx);
                                        let resp = ui.key(("root-item", &item.id), |ui| {
                                            render_menu_item_row(
                                                ui,
                                                &colors,
                                                item,
                                                is_highlighted,
                                                has_any_icon,
                                            )
                                        });
                                        new_entry_rects[idx] = resp.rect();
                                        if is_highlighted && root_scroll_into_view {
                                            ui.scroll_into_view(&resp);
                                        }
                                        if item.enabled {
                                            if resp.hovered() {
                                                ui.set_cursor(CursorIcon::Pointer);
                                                if pointer_moved {
                                                    hover_root_item = Some(idx);
                                                }
                                            }
                                            if resp.clicked() {
                                                triggered_action = Some(item.action.clone());
                                            }
                                        }
                                    }
                                    ContextMenuEntry::Submenu(sub) => {
                                        let is_highlighted = root_highlighted == Some(idx)
                                            || root_open_sub == Some(idx);
                                        let resp = ui.key(("root-sub", &sub.id), |ui| {
                                            render_submenu_trigger_row(
                                                ui,
                                                &colors,
                                                sub,
                                                is_highlighted,
                                                has_any_icon,
                                            )
                                        });
                                        new_entry_rects[idx] = resp.rect();
                                        if is_highlighted && root_scroll_into_view {
                                            ui.scroll_into_view(&resp);
                                        }
                                        if sub.enabled {
                                            if resp.hovered() {
                                                ui.set_cursor(CursorIcon::Pointer);
                                                if pointer_moved {
                                                    hover_root_submenu = Some(idx);
                                                }
                                            }
                                            if resp.clicked() {
                                                clicked_root_submenu = Some(idx);
                                            }
                                        }
                                    }
                                }
                            }

                            anchor_resp.rect()
                        })
                })
        });

    if root_panel_resp.rect().w > 0.0 && root_panel_resp.rect().h > 0.0 {
        menu.panel_rect = root_panel_resp.rect();
    } else {
        menu.panel_rect = root_layout.rect();
    }
    let root_vp_y = if prev_root_panel_rect.h > 1.0 {
        prev_root_panel_rect.y
    } else {
        menu.panel_rect.y
    } + 1.0
        + CONTEXT_MENU_PADDING_Y;
    if root_anchor_rect.w > 0.0 {
        measured_root_scroll_y = (root_vp_y - root_anchor_rect.y).max(0.0);
    }
    menu.entry_rects = new_entry_rects;
    menu.scroll_y = measured_root_scroll_y;

    // Apply pointer hover / click transitions on root entries before rendering the submenu layer.
    if let Some(action) = triggered_action {
        state.close();
        return Some(action);
    }

    if let Some(sub_idx) = clicked_root_submenu {
        let _ = state.open_submenu(sub_idx, false);
    } else if let Some(sub_idx) = hover_root_submenu {
        let _ = state.open_submenu(sub_idx, false);
    } else if let Some(item_idx) = hover_root_item
        && let Some(menu_mut) = state.open.as_mut()
    {
        menu_mut.highlighted_index = Some(item_idx);
        menu_mut.open_submenu = None;
    }

    // 5. Layer 3: Expanded flyout submenu overlay (when open).
    let submenu_snapshot = state.open.as_ref().and_then(|m| {
        let sub = m.open_submenu.as_ref()?;
        let ContextMenuEntry::Submenu(def) = m.entries.get(sub.parent_index)? else {
            return None;
        };
        let row_y = m
            .entry_rects
            .get(sub.parent_index)
            .copied()
            .filter(|r| r.h > 0.0)
            .map_or(m.panel_rect.y + CONTEXT_MENU_PADDING_Y, |r| r.y);
        Some((
            sub.parent_index,
            def.id.clone(),
            def.children.clone(),
            sub.highlighted_index,
            sub.scroll_highlight_into_view,
            sub.scroll_y,
            m.panel_rect,
            row_y,
        ))
    });

    if let Some((
        parent_index,
        submenu_id,
        sub_children,
        sub_highlighted,
        sub_scroll_into_view,
        prev_sub_scroll_y,
        parent_rect,
        row_y,
    )) = submenu_snapshot
    {
        if let Some(sub_mut) = state.open.as_mut().and_then(|m| m.open_submenu.as_mut()) {
            sub_mut.scroll_highlight_into_view = false;
        }

        let sub_content_h = estimate_entries_height(&sub_children);
        let sub_width = compute_panel_width(
            &sub_children,
            CONTEXT_MENU_SUBMENU_WIDTH,
            CONTEXT_MENU_MAX_WIDTH,
        );
        let sub_layout =
            clamp_submenu_to_viewport(parent_rect, row_y, sub_width, sub_content_h, win_w, win_h);
        let sub_body_max_h = (sub_layout.max_height - 2.0).max(CONTEXT_MENU_ITEM_HEIGHT);
        let mut measured_sub_scroll_y = prev_sub_scroll_y;
        let prev_sub_panel_rect = state
            .open
            .as_ref()
            .and_then(|m| m.open_submenu.as_ref().map(|s| s.panel_rect))
            .unwrap_or_default();

        let (sub_anchor_rect, sub_panel_resp) = ui.key(
            (
                "fovea-context-menu-submenu",
                generation,
                parent_index,
                &submenu_id,
            ),
            |ui| {
                ui.overlay(Place::At(sub_layout.origin.x, sub_layout.origin.y))
                    .w(sub_layout.width)
                    .bg(colors.panel_bg)
                    .border(1, colors.panel_border)
                    .rounded(10)
                    .shadow(18, 6, colors.panel_shadow)
                    .children_with_response(|ui| {
                        ui.scroll()
                            .w_fill()
                            .max_h(sub_body_max_h)
                            .px(CONTEXT_MENU_PADDING_X)
                            .py(CONTEXT_MENU_PADDING_Y)
                            .children(|ui| {
                                let (_, anchor_resp) =
                                    ui.column().w_fill().h(0).children_with_response(|_| {});
                                let has_any_icon = sub_children.iter().any(entry_has_icon);

                                for (child_idx, child) in sub_children.iter().enumerate() {
                                    match child {
                                        ContextMenuEntry::Separator => {
                                            render_separator(ui, colors.separator);
                                        }
                                        ContextMenuEntry::SectionHeader(title) => {
                                            render_section_header(ui, title, colors.section_fg);
                                        }
                                        ContextMenuEntry::Item(item) => {
                                            let is_highlighted = sub_highlighted == Some(child_idx);
                                            let resp = ui.key(("sub-item", &item.id), |ui| {
                                                render_menu_item_row(
                                                    ui,
                                                    &colors,
                                                    item,
                                                    is_highlighted,
                                                    has_any_icon,
                                                )
                                            });
                                            if is_highlighted && sub_scroll_into_view {
                                                ui.scroll_into_view(&resp);
                                            }
                                            if item.enabled {
                                                if resp.hovered() {
                                                    ui.set_cursor(CursorIcon::Pointer);
                                                    if pointer_moved {
                                                        hover_sub_item = Some(child_idx);
                                                    }
                                                }
                                                if resp.clicked() {
                                                    triggered_action = Some(item.action.clone());
                                                }
                                            }
                                        }
                                        ContextMenuEntry::Submenu(nested) => {
                                            // Second-level submenus are displayed cleanly as
                                            // non-expanding headers/rows if ever supplied.
                                            let _ = ui.key(("sub-nested", &nested.id), |ui| {
                                                render_submenu_trigger_row(
                                                    ui,
                                                    &colors,
                                                    nested,
                                                    false,
                                                    has_any_icon,
                                                )
                                            });
                                        }
                                    }
                                }

                                anchor_resp.rect()
                            })
                    })
            },
        );

        if let Some(action) = triggered_action {
            state.close();
            return Some(action);
        }

        if let Some(sub_mut) = state.open.as_mut().and_then(|m| m.open_submenu.as_mut()) {
            if sub_panel_resp.rect().w > 0.0 && sub_panel_resp.rect().h > 0.0 {
                sub_mut.panel_rect = sub_panel_resp.rect();
            } else {
                sub_mut.panel_rect = sub_layout.rect();
            }
            let sub_vp_y = if prev_sub_panel_rect.h > 1.0 {
                prev_sub_panel_rect.y
            } else {
                sub_mut.panel_rect.y
            } + 1.0
                + CONTEXT_MENU_PADDING_Y;
            if sub_anchor_rect.w > 0.0 {
                measured_sub_scroll_y = (sub_vp_y - sub_anchor_rect.y).max(0.0);
            }
            sub_mut.scroll_y = measured_sub_scroll_y;
            if let Some(child_idx) = hover_sub_item {
                sub_mut.highlighted_index = Some(child_idx);
            }
        }
    }

    None
}

// ---------------------------------------------------------------------------
// 6. Visual Tokens & Row Canvas Painters
// ---------------------------------------------------------------------------

#[derive(Debug, Clone, Copy)]
struct MenuVisualTokens {
    panel_bg: Color,
    panel_border: Color,
    panel_shadow: Color,
    separator: Color,
    section_fg: Color,
    item_fg: Color,
    item_icon: Color,
    item_hover_bg: Color,
    item_hover_fg: Color,
    item_hover_icon: Color,
    item_shortcut_fg: Color,
    item_disabled_fg: Color,
    item_danger_fg: Color,
    item_danger_hover_bg: Color,
    item_check_accent: Color,
}

impl MenuVisualTokens {
    fn from_palette(palette: &Palette) -> Self {
        if palette.is_dark {
            Self {
                panel_bg: palette.inspector_card_bg,
                panel_border: palette.inspector_border,
                panel_shadow: Color::hex(0x000000).alpha(0.48),
                separator: palette.inspector_divider,
                section_fg: palette.text_muted,
                item_fg: palette.text_primary,
                item_icon: palette.text_secondary,
                item_hover_bg: palette.outline_selected_bg,
                item_hover_fg: palette.text_primary,
                item_hover_icon: palette.toolbar_active_fg,
                item_shortcut_fg: palette.text_muted,
                item_disabled_fg: palette.text_muted.alpha(0.55),
                item_danger_fg: palette.overdue,
                item_danger_hover_bg: palette.overdue.alpha(0.18),
                item_check_accent: palette.toolbar_active_fg,
            }
        } else {
            Self {
                panel_bg: palette.inspector_card_bg,
                panel_border: palette.inspector_border,
                panel_shadow: Color::hex(0x0F172A).alpha(0.16),
                separator: palette.inspector_divider,
                section_fg: palette.text_muted,
                item_fg: palette.text_primary,
                item_icon: palette.text_secondary,
                item_hover_bg: palette.outline_selected_bg,
                item_hover_fg: palette.text_primary,
                item_hover_icon: palette.toolbar_active_fg,
                item_shortcut_fg: palette.text_muted,
                item_disabled_fg: palette.text_muted.alpha(0.60),
                item_danger_fg: palette.overdue,
                item_danger_hover_bg: palette.overdue.alpha(0.12),
                item_check_accent: palette.toolbar_active_fg,
            }
        }
    }
}

fn render_separator(ui: &mut Ui<'_>, color: Color) {
    ui.column()
        .w_fill()
        .h(CONTEXT_MENU_SEPARATOR_HEIGHT)
        .justify_center()
        .px(8)
        .children(|ui| {
            ui.container(Style::default().w_fill().h(1).bg(color));
        });
}

fn render_section_header(ui: &mut Ui<'_>, title: &str, color: Color) {
    ui.row()
        .w_fill()
        .h(CONTEXT_MENU_HEADER_HEIGHT)
        .px(10)
        .items_center()
        .children(|ui| {
            ui.text(title)
                .text_size(11)
                .font_semibold()
                .text_color(color)
                .truncate();
        });
}

fn render_menu_item_row(
    ui: &mut Ui<'_>,
    colors: &MenuVisualTokens,
    item: &ContextMenuItem,
    highlighted: bool,
    reserve_icon_slot: bool,
) -> Response {
    let enabled = item.enabled;
    let danger = item.danger;
    let checked = item.checked;
    let icon = item.icon;
    let label = item.label.clone();
    let shortcut = item.shortcut.clone();
    let tokens = *colors;

    let mut canvas = ui
        .canvas(Sizing::FILL, CONTEXT_MENU_ITEM_HEIGHT)
        .rounded(6)
        .aria_role(Role::MenuItem)
        .aria_label(&label);
    if !enabled {
        canvas = canvas.aria_value("已禁用");
    } else if checked {
        canvas = canvas.aria_value("当前选中");
    }

    canvas.paint(move |p| {
        let (w, h) = p.size();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let lit = enabled && (highlighted || p.response().hovered());
        if lit {
            let bg = if danger {
                tokens.item_danger_hover_bg
            } else {
                tokens.item_hover_bg
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);
        }

        let (fg, icon_color) = if !enabled {
            (tokens.item_disabled_fg, tokens.item_disabled_fg)
        } else if danger {
            (tokens.item_danger_fg, tokens.item_danger_fg)
        } else if lit {
            (tokens.item_hover_fg, tokens.item_hover_icon)
        } else {
            (tokens.item_fg, tokens.item_icon)
        };

        let left_pad = 9.0;
        let icon_size = 14.0;
        if let Some(icon_name) = icon {
            let icon_y = ((h - icon_size) * 0.5).round();
            p.icon(
                icon_name,
                Rect::new(left_pad, icon_y, icon_size, icon_size),
                icon_color,
            );
        }

        let label_x = if reserve_icon_slot {
            left_pad + icon_size + 8.0
        } else {
            left_pad
        };

        let mut right_edge = w - 9.0;

        if checked {
            let check_size = 13.0;
            let check_x = (right_edge - check_size).max(label_x);
            let check_y = ((h - check_size) * 0.5).round();
            let check_color = if enabled {
                tokens.item_check_accent
            } else {
                tokens.item_disabled_fg
            };
            p.icon(
                IconName::Check,
                Rect::new(check_x, check_y, check_size, check_size),
                check_color,
            );
            right_edge = check_x - 6.0;
        }

        if let Some(ref sc) = shortcut {
            let sc_font = Font::ui(11.0);
            let sc_w = p.measure(sc_font, sc);
            let sc_x = (right_edge - sc_w).max(label_x);
            let sc_color = if !enabled {
                tokens.item_disabled_fg
            } else if danger {
                tokens.item_danger_fg.alpha(0.75)
            } else {
                tokens.item_shortcut_fg
            };
            p.text(sc_font, (sc_x, ((h - 13.0) * 0.5).round()), sc, sc_color);
            right_edge = sc_x - 8.0;
        }

        let label_font = if checked && enabled {
            Font::ui(12.5).weight(FontWeight::MEDIUM)
        } else {
            Font::ui(12.5)
        };
        let avail_w = (right_edge - label_x).max(0.0);
        let fitted = fit_text_to_width(p, label_font, &label, avail_w);
        p.text(
            label_font,
            (label_x, ((h - 15.0) * 0.5).round()),
            &fitted,
            fg,
        );
    })
}

fn render_submenu_trigger_row(
    ui: &mut Ui<'_>,
    colors: &MenuVisualTokens,
    sub: &ContextMenuSubmenu,
    highlighted: bool,
    reserve_icon_slot: bool,
) -> Response {
    let enabled = sub.enabled;
    let icon = sub.icon;
    let label = sub.label.clone();
    let tokens = *colors;

    let mut canvas = ui
        .canvas(Sizing::FILL, CONTEXT_MENU_ITEM_HEIGHT)
        .rounded(6)
        .aria_role(Role::MenuItem)
        .aria_label(&label);
    if !enabled {
        canvas = canvas.aria_value("已禁用");
    }

    canvas.paint(move |p| {
        let (w, h) = p.size();
        if w <= 0.0 || h <= 0.0 {
            return;
        }
        let lit = enabled && (highlighted || p.response().hovered());
        if lit {
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, tokens.item_hover_bg);
        }

        let (fg, icon_color) = if !enabled {
            (tokens.item_disabled_fg, tokens.item_disabled_fg)
        } else if lit {
            (tokens.item_hover_fg, tokens.item_hover_icon)
        } else {
            (tokens.item_fg, tokens.item_icon)
        };

        let left_pad = 9.0;
        let icon_size = 14.0;
        if let Some(icon_name) = icon {
            let icon_y = ((h - icon_size) * 0.5).round();
            p.icon(
                icon_name,
                Rect::new(left_pad, icon_y, icon_size, icon_size),
                icon_color,
            );
        }

        let label_x = if reserve_icon_slot {
            left_pad + icon_size + 8.0
        } else {
            left_pad
        };

        let chevron_size = 13.0;
        let chevron_x = (w - 8.0 - chevron_size).max(label_x);
        let chevron_y = ((h - chevron_size) * 0.5).round();
        let chevron_color = if enabled {
            tokens.item_shortcut_fg
        } else {
            tokens.item_disabled_fg
        };
        p.icon(
            IconName::ChevronRight,
            Rect::new(chevron_x, chevron_y, chevron_size, chevron_size),
            chevron_color,
        );

        let label_font = Font::ui(12.5);
        let avail_w = (chevron_x - 6.0 - label_x).max(0.0);
        let fitted = fit_text_to_width(p, label_font, &label, avail_w);
        p.text(
            label_font,
            (label_x, ((h - 15.0) * 0.5).round()),
            &fitted,
            fg,
        );
    })
}

// ---------------------------------------------------------------------------
// 7. Internal Navigation & Measurement Helpers
// ---------------------------------------------------------------------------

fn first_navigable_index(entries: &[ContextMenuEntry]) -> Option<usize> {
    entries.iter().position(ContextMenuEntry::is_navigable)
}

fn next_navigable_index(
    entries: &[ContextMenuEntry],
    current: Option<usize>,
    forward: bool,
) -> Option<usize> {
    let len = entries.len();
    if len == 0 {
        return None;
    }
    let start = match (current, forward) {
        (None, true) => 0,
        (None, false) => len - 1,
        (Some(idx), true) => (idx + 1) % len,
        (Some(idx), false) => (idx + len - 1) % len,
    };
    for step in 0..len {
        let candidate = if forward {
            (start + step) % len
        } else {
            (start + len - step) % len
        };
        if entries[candidate].is_navigable() {
            return Some(candidate);
        }
    }
    None
}

fn entry_has_icon(entry: &ContextMenuEntry) -> bool {
    match entry {
        ContextMenuEntry::Item(item) => item.icon.is_some(),
        ContextMenuEntry::Submenu(sub) => sub.icon.is_some(),
        ContextMenuEntry::Separator | ContextMenuEntry::SectionHeader(_) => false,
    }
}

fn compute_panel_width(entries: &[ContextMenuEntry], min_w: f32, max_w: f32) -> f32 {
    let mut est = min_w;
    for entry in entries {
        let (label_len, extra) = match entry {
            ContextMenuEntry::Item(item) => {
                let sc_extra = item
                    .shortcut
                    .as_ref()
                    .map_or(0.0, |s| s.chars().count() as f32 * 6.5 + 16.0);
                let check_extra = if item.checked { 20.0 } else { 0.0 };
                (item.label.chars().count(), sc_extra + check_extra)
            }
            ContextMenuEntry::Submenu(sub) => (sub.label.chars().count(), 22.0),
            ContextMenuEntry::SectionHeader(title) => (title.chars().count(), 0.0),
            ContextMenuEntry::Separator => (0, 0.0),
        };
        let char_w = label_len as f32 * 11.5;
        let row_est = 46.0 + char_w + extra;
        if row_est > est {
            est = row_est;
        }
    }
    est.clamp(min_w, max_w)
}

fn fit_text_to_width(painter: &cpui::Painter<'_>, font: Font, text: &str, max_w: f32) -> String {
    if max_w <= 0.0 || text.is_empty() {
        return String::new();
    }
    if painter.measure(font, text) <= max_w {
        return text.to_string();
    }
    let ellipsis = "…";
    let ellipsis_w = painter.measure(font, ellipsis);
    if ellipsis_w >= max_w {
        return String::new();
    }
    let mut out = String::new();
    for ch in text.chars() {
        let mut candidate = out.clone();
        candidate.push(ch);
        if painter.measure(font, &candidate) + ellipsis_w > max_w {
            break;
        }
        out.push(ch);
    }
    out.push('…');
    out
}

// ---------------------------------------------------------------------------
// 8. Unit & Headless CPUI Offscreen Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use cpui::{App, Color, Context, Key, Offscreen, Rect, Style, Theme, Ui};
    use fovea_core::{ProjectStatus, ProjectType, TagStatus, TaskLifecycleStatus};
    use uuid::Uuid;

    use crate::drag_drop::{DragDropState, DragPayload};

    use super::{
        CONTEXT_MENU_MAX_HEIGHT, CONTEXT_MENU_MIN_WIDTH, CONTEXT_MENU_SUBMENU_WIDTH,
        CONTEXT_MENU_VIEWPORT_MARGIN, ContextMenuAction, ContextMenuEntry, ContextMenuItem,
        ContextMenuState, ContextMenuSubmenu, ContextMenuTarget, FolderContextMenuInput,
        FolderStatus, PerspectiveContextMenuInput, PerspectiveTarget, Point,
        ProjectContextMenuInput, ProjectOption, QuickDeferPreset, QuickDuePreset,
        TagContextMenuInput, TaskContextMenuInput, build_folder_context_menu,
        build_perspective_context_menu, build_project_context_menu, build_tag_context_menu,
        build_task_context_menu, clamp_menu_to_viewport, clamp_submenu_to_viewport,
        context_menu_trigger_point, estimate_entries_height, render_context_menu,
    };

    fn find_item<'a>(entries: &'a [ContextMenuEntry], id: &str) -> Option<&'a ContextMenuItem> {
        entries.iter().find_map(|e| match e {
            ContextMenuEntry::Item(item) if item.id == id => Some(item),
            _ => None,
        })
    }

    fn find_submenu<'a>(
        entries: &'a [ContextMenuEntry],
        id: &str,
    ) -> Option<&'a ContextMenuSubmenu> {
        entries.iter().find_map(|e| match e {
            ContextMenuEntry::Submenu(sub) if sub.id == id => Some(sub),
            _ => None,
        })
    }

    fn rect_center(rect: Rect) -> (f32, f32) {
        (rect.x + rect.w * 0.5, rect.y + rect.h * 0.5)
    }

    fn sample_task_input(task_id: Uuid, project_id: Option<Uuid>) -> TaskContextMenuInput {
        let p1 = Uuid::new_v4();
        let p2 = Uuid::new_v4();
        TaskContextMenuInput {
            task_id,
            title: "撰写季度产品复盘".to_string(),
            status: TaskLifecycleStatus::Active,
            own_flagged: false,
            inherited_flagged: false,
            has_due_at: false,
            has_defer_at: false,
            project_id,
            in_owning_project_view: false,
            can_indent: false,
            can_outdent: false,
            active_projects: vec![
                ProjectOption::new(p1, "核心架构升级").with_breadcrumb("工作"),
                ProjectOption::new(p2, "家庭维护"),
            ],
        }
    }

    // -----------------------------------------------------------------------
    // Builder & Action Model Tests
    // -----------------------------------------------------------------------

    #[test]
    fn build_task_menu_active_first_row_disables_indent_outdent_and_clear_dates() {
        let task_id = Uuid::new_v4();
        let input = sample_task_input(task_id, None);
        let entries = build_task_context_menu(&input);

        let complete = find_item(&entries, "task.complete").expect("complete item");
        assert_eq!(complete.label, "完成");
        assert_eq!(
            complete.action,
            ContextMenuAction::SetTaskStatus {
                task_id,
                status: TaskLifecycleStatus::Completed,
            }
        );

        let drop_item = find_item(&entries, "task.drop").expect("drop item");
        assert_eq!(drop_item.label, "放弃任务");
        assert_eq!(
            drop_item.action,
            ContextMenuAction::SetTaskStatus {
                task_id,
                status: TaskLifecycleStatus::Dropped,
            }
        );

        let flag = find_item(&entries, "task.toggle_flag").expect("flag item");
        assert_eq!(flag.label, "标上旗标");
        assert_eq!(
            flag.action,
            ContextMenuAction::ToggleTaskFlag {
                task_id,
                flagged: true,
            }
        );

        let indent = find_item(&entries, "task.indent").expect("indent item");
        assert!(!indent.enabled);
        // The hints name the keymap keys of `IndentTask` / `OutdentTask`; `Tab` moves between
        // inline fields instead.
        assert_eq!(indent.shortcut.as_deref(), Some("Ctrl+]"));

        let outdent = find_item(&entries, "task.outdent").expect("outdent item");
        assert!(!outdent.enabled);
        assert_eq!(outdent.shortcut.as_deref(), Some("Ctrl+["));

        let due_sub = find_submenu(&entries, "task.quick_due").expect("quick due submenu");
        let clear_due = find_item(&due_sub.children, "task.due.clear").expect("clear due");
        assert!(!clear_due.enabled);

        let defer_sub = find_submenu(&entries, "task.quick_defer").expect("quick defer submenu");
        let clear_defer = find_item(&defer_sub.children, "task.defer.clear").expect("clear defer");
        assert!(!clear_defer.enabled);

        let move_sub = find_submenu(&entries, "task.move_to_project").expect("move submenu");
        let inbox = find_item(&move_sub.children, "task.move.inbox").expect("inbox option");
        assert!(inbox.checked);

        assert!(find_item(&entries, "task.jump_to_project").is_none());

        let delete = find_item(&entries, "task.delete").expect("delete item");
        assert!(delete.danger);
        assert_eq!(delete.shortcut.as_deref(), Some("Del"));
    }

    #[test]
    fn build_task_menu_completed_and_dropped_switch_labels_and_inherited_flag_copy() {
        let task_id = Uuid::new_v4();
        let proj_id = Uuid::new_v4();
        let mut completed_input = sample_task_input(task_id, Some(proj_id));
        completed_input.status = TaskLifecycleStatus::Completed;
        completed_input.own_flagged = true;
        completed_input.has_due_at = true;
        completed_input.has_defer_at = true;
        completed_input.can_indent = true;
        completed_input.can_outdent = true;
        completed_input
            .active_projects
            .push(ProjectOption::new(proj_id, "发布计划"));

        let entries = build_task_context_menu(&completed_input);
        let reactivate = find_item(&entries, "task.reactivate").expect("reactivate item");
        assert_eq!(reactivate.label, "重新激活");
        assert_eq!(
            reactivate.action,
            ContextMenuAction::SetTaskStatus {
                task_id,
                status: TaskLifecycleStatus::Active,
            }
        );

        let flag = find_item(&entries, "task.toggle_flag").expect("flag item");
        assert_eq!(flag.label, "取消旗标");
        assert_eq!(
            flag.action,
            ContextMenuAction::ToggleTaskFlag {
                task_id,
                flagged: false,
            }
        );

        assert!(find_item(&entries, "task.indent").unwrap().enabled);
        assert!(find_item(&entries, "task.outdent").unwrap().enabled);
        assert!(find_item(&entries, "task.jump_to_project").is_some());

        let due_sub = find_submenu(&entries, "task.quick_due").unwrap();
        assert!(
            find_item(&due_sub.children, "task.due.clear")
                .unwrap()
                .enabled
        );
        let move_sub = find_submenu(&entries, "task.move_to_project").unwrap();
        assert!(
            !find_item(&move_sub.children, "task.move.inbox")
                .unwrap()
                .checked
        );
        let current_proj =
            find_item(&move_sub.children, &format!("task.move.project.{proj_id}")).unwrap();
        assert!(current_proj.checked);

        // Dropped task with inherited flag while already viewing its owning project.
        let mut dropped_input = completed_input;
        dropped_input.status = TaskLifecycleStatus::Dropped;
        dropped_input.own_flagged = false;
        dropped_input.inherited_flagged = true;
        dropped_input.in_owning_project_view = true;

        let dropped_entries = build_task_context_menu(&dropped_input);
        assert!(find_item(&dropped_entries, "task.complete").is_some());
        assert!(find_item(&dropped_entries, "task.reactivate").is_some());
        assert_eq!(
            find_item(&dropped_entries, "task.toggle_flag")
                .unwrap()
                .label,
            "标上自身旗标"
        );
        assert!(find_item(&dropped_entries, "task.jump_to_project").is_none());
    }

    #[test]
    fn build_project_and_folder_menus_set_checkmarks_and_closed_review_state() {
        let project_id = Uuid::new_v4();
        let active_proj = build_project_context_menu(&ProjectContextMenuInput {
            project_id,
            title: "年度规划".to_string(),
            status: ProjectStatus::OnHold,
            project_type: ProjectType::Sequential,
            is_focused: false,
        });

        let status_sub = find_submenu(&active_proj, "project.status").unwrap();
        assert!(
            find_item(&status_sub.children, "project.status.on_hold")
                .unwrap()
                .checked
        );
        assert!(
            !find_item(&status_sub.children, "project.status.active")
                .unwrap()
                .checked
        );

        let type_sub = find_submenu(&active_proj, "project.type").unwrap();
        assert!(
            find_item(&type_sub.children, "project.type.sequential")
                .unwrap()
                .checked
        );
        assert!(
            !find_item(&type_sub.children, "project.type.parallel")
                .unwrap()
                .checked
        );
        assert!(
            find_item(&active_proj, "project.mark_reviewed")
                .unwrap()
                .enabled
        );
        assert!(find_item(&active_proj, "project.delete").unwrap().danger);

        let closed_proj = build_project_context_menu(&ProjectContextMenuInput {
            project_id,
            title: "已完结项目".to_string(),
            status: ProjectStatus::Completed,
            project_type: ProjectType::SingleActions,
            is_focused: true,
        });
        assert!(find_item(&closed_proj, "project.exit_focus").is_some());
        assert!(
            !find_item(&closed_proj, "project.mark_reviewed")
                .unwrap()
                .enabled
        );

        let folder_id = Uuid::new_v4();
        let folder_menu = build_folder_context_menu(&FolderContextMenuInput {
            folder_id,
            title: "工作".to_string(),
            status: FolderStatus::Dropped,
            is_focused: false,
        });
        assert!(find_item(&folder_menu, "folder.focus").is_some());
        assert!(find_item(&folder_menu, "folder.create_project").is_some());
        assert!(find_item(&folder_menu, "folder.create_subfolder").is_some());
        assert!(find_item(&folder_menu, "folder.rename").is_some());
        let folder_status_sub = find_submenu(&folder_menu, "folder.status").unwrap();
        assert!(
            find_item(&folder_status_sub.children, "folder.status.dropped")
                .unwrap()
                .checked
        );
        assert!(
            !find_item(&folder_status_sub.children, "folder.status.active")
                .unwrap()
                .checked
        );
        assert!(find_item(&folder_menu, "folder.delete").unwrap().danger);
    }

    #[test]
    fn build_tag_menu_switches_hold_and_resume_actions() {
        let tag_id = Uuid::new_v4();
        let active = build_tag_context_menu(&TagContextMenuInput {
            tag_id,
            title: "办公室".to_string(),
            status: TagStatus::Active,
        });
        let hold = find_item(&active, "tag.set_on_hold").expect("set on hold item");
        assert_eq!(hold.label, "设为搁置");
        assert_eq!(
            hold.action,
            ContextMenuAction::SetTagStatus {
                tag_id,
                status: TagStatus::OnHold,
            }
        );
        assert!(find_item(&active, "tag.delete").unwrap().danger);

        let on_hold = build_tag_context_menu(&TagContextMenuInput {
            tag_id,
            title: "等待回复".to_string(),
            status: TagStatus::OnHold,
        });
        let resume = find_item(&on_hold, "tag.resume_active").expect("resume active item");
        assert_eq!(resume.label, "恢复活跃");
        assert_eq!(
            resume.action,
            ContextMenuAction::SetTagStatus {
                tag_id,
                status: TagStatus::Active,
            }
        );
    }

    #[test]
    fn build_perspective_menu_guards_builtin_edit_and_delete() {
        let builtin = build_perspective_context_menu(&PerspectiveContextMenuInput {
            target: PerspectiveTarget::BuiltInTodayDoable,
            title: "今天可做".to_string(),
            is_builtin: true,
            is_pinned: false,
        });
        assert_eq!(
            find_item(&builtin, "perspective.toggle_pin").unwrap().label,
            "固定到左侧图标轨"
        );
        assert!(!find_item(&builtin, "perspective.edit").unwrap().enabled);
        assert!(
            find_item(&builtin, "perspective.duplicate")
                .unwrap()
                .enabled
        );
        assert!(!find_item(&builtin, "perspective.delete").unwrap().enabled);
        assert!(find_item(&builtin, "perspective.delete").unwrap().danger);

        let custom_id = Uuid::new_v4();
        let custom = build_perspective_context_menu(&PerspectiveContextMenuInput {
            target: PerspectiveTarget::Custom(custom_id),
            title: "高优任务".to_string(),
            is_builtin: false,
            is_pinned: true,
        });
        assert_eq!(
            find_item(&custom, "perspective.toggle_pin").unwrap().label,
            "从左侧图标轨取消固定"
        );
        assert!(find_item(&custom, "perspective.edit").unwrap().enabled);
        assert!(find_item(&custom, "perspective.duplicate").unwrap().enabled);
        assert!(find_item(&custom, "perspective.delete").unwrap().enabled);
    }

    // -----------------------------------------------------------------------
    // Viewport Clamping & Pure Keyboard Navigation Tests
    // -----------------------------------------------------------------------

    #[test]
    fn viewport_clamping_keeps_root_and_submenu_within_all_edges_and_caps_tall_menus() {
        let vw = 960.0;
        let vh = 640.0;
        let margin = CONTEXT_MENU_VIEWPORT_MARGIN;

        // Bottom-right corner anchor flips left and upward cleanly.
        let br = clamp_menu_to_viewport(Point::new(952.0, 634.0), 240.0, 320.0, vw, vh);
        assert!(br.origin.x >= margin);
        assert!(br.origin.y >= margin);
        assert!(br.origin.x + br.width <= vw - margin);
        assert!(br.origin.y + br.visible_height() <= vh - margin);
        assert!(!br.scrollable);

        // Top-left corner anchor stays clamped inside margin.
        let tl = clamp_menu_to_viewport(Point::new(0.0, 0.0), 240.0, 180.0, vw, vh);
        assert_eq!(tl.origin, Point::new(margin, margin));

        // Submenu flips to left of parent when parent is near right edge.
        let parent_right = Rect::new(720.0, 220.0, 232.0, 300.0);
        let sub_left = clamp_submenu_to_viewport(
            parent_right,
            480.0,
            CONTEXT_MENU_SUBMENU_WIDTH,
            260.0,
            vw,
            vh,
        );
        assert!(sub_left.origin.x < parent_right.x);
        assert!(sub_left.origin.x >= margin);
        assert!(sub_left.origin.y + sub_left.visible_height() <= vh - margin);

        // Very tall menu (50 projects) is capped at CONTEXT_MENU_MAX_HEIGHT and marked scrollable.
        let task_id = Uuid::new_v4();
        let mut many_projects_input = sample_task_input(task_id, None);
        many_projects_input.active_projects = (0..50)
            .map(|i| ProjectOption::new(Uuid::new_v4(), format!("项目 #{i:02}")))
            .collect();
        let entries = build_task_context_menu(&many_projects_input);
        let move_sub = find_submenu(&entries, "task.move_to_project").unwrap();
        let tall_h = estimate_entries_height(&move_sub.children);
        let clamped_tall = clamp_submenu_to_viewport(
            Rect::new(40.0, 40.0, CONTEXT_MENU_MIN_WIDTH, 320.0),
            200.0,
            CONTEXT_MENU_SUBMENU_WIDTH,
            tall_h,
            vw,
            vh,
        );
        assert!(clamped_tall.scrollable);
        assert!(clamped_tall.visible_height() <= CONTEXT_MENU_MAX_HEIGHT + 0.1);
        assert!(clamped_tall.origin.y + clamped_tall.visible_height() <= vh - margin);
    }

    #[test]
    fn keyboard_navigation_skips_separators_and_disabled_entries_and_navigates_submenus() {
        let task_id = Uuid::new_v4();
        let p_id = Uuid::new_v4();
        let entries = vec![
            ContextMenuEntry::SectionHeader("动作".to_string()),
            ContextMenuEntry::Item(ContextMenuItem::new(
                "a",
                "第一项",
                ContextMenuAction::EditTaskInInspector { task_id },
            )),
            ContextMenuEntry::Separator,
            ContextMenuEntry::Item(
                ContextMenuItem::new("b", "禁用项", ContextMenuAction::IndentTask { task_id })
                    .enabled(false),
            ),
            ContextMenuEntry::Submenu(ContextMenuSubmenu::new(
                "sub",
                "移至项目",
                vec![
                    ContextMenuEntry::Item(
                        ContextMenuItem::new(
                            "sub.disabled",
                            "不可选",
                            ContextMenuAction::MoveTaskToProject {
                                task_id,
                                project_id: None,
                            },
                        )
                        .enabled(false),
                    ),
                    ContextMenuEntry::Separator,
                    ContextMenuEntry::Item(ContextMenuItem::new(
                        "sub.ok",
                        "目标项目",
                        ContextMenuAction::MoveTaskToProject {
                            task_id,
                            project_id: Some(p_id),
                        },
                    )),
                ],
            )),
        ];

        let mut state = ContextMenuState::new();
        state.open_at(
            Point::new(100.0, 100.0),
            ContextMenuTarget::Task(task_id),
            entries,
        );

        // Down skips SectionHeader (0) -> highlights index 1 ("第一项")
        assert!(state.handle_key(Key::Down).is_none());
        assert_eq!(state.highlighted_index(), Some(1));

        // Down skips Separator (2) and disabled item (3) -> highlights index 4 (Submenu)
        assert!(state.handle_key(Key::Down).is_none());
        assert_eq!(state.highlighted_index(), Some(4));

        // Down wraps around to index 1
        assert!(state.handle_key(Key::Down).is_none());
        assert_eq!(state.highlighted_index(), Some(1));

        // Up wraps back to index 4 (Submenu)
        assert!(state.handle_key(Key::Up).is_none());
        assert_eq!(state.highlighted_index(), Some(4));

        // Right opens submenu and highlights first enabled child (index 2, skipping disabled + sep)
        assert!(state.handle_key(Key::Right).is_none());
        assert_eq!(state.open_submenu_index(), Some(4));
        assert_eq!(state.submenu_highlighted_index(), Some(2));

        // Left closes submenu and keeps parent highlighted
        assert!(state.handle_key(Key::Left).is_none());
        assert_eq!(state.open_submenu_index(), None);
        assert_eq!(state.highlighted_index(), Some(4));

        // Space on submenu opens it again; Enter activates enabled child and closes menu
        assert!(state.handle_key(Key::Space).is_none());
        assert_eq!(state.open_submenu_index(), Some(4));
        let action = state.handle_key(Key::Enter);
        assert_eq!(
            action,
            Some(ContextMenuAction::MoveTaskToProject {
                task_id,
                project_id: Some(p_id),
            })
        );
        assert!(!state.is_open());
    }

    // -----------------------------------------------------------------------
    // Headless CPUI Offscreen Integration Tests
    // -----------------------------------------------------------------------

    struct MenuHarnessApp {
        menu: ContextMenuState,
        drag_drop: DragDropState,
        task_a: Uuid,
        task_b: Uuid,
        project_id: Uuid,
        row_a_rect: Rect,
        row_b_rect: Rect,
        under_btn_rect: Rect,
        under_btn_clicks: usize,
        under_key_events: Vec<Key>,
        emitted: Vec<ContextMenuAction>,
        many_projects: bool,
        task_a_can_indent: bool,
    }

    impl MenuHarnessApp {
        fn new() -> Self {
            Self {
                menu: ContextMenuState::new(),
                drag_drop: DragDropState::new(),
                task_a: Uuid::new_v4(),
                task_b: Uuid::new_v4(),
                project_id: Uuid::new_v4(),
                row_a_rect: Rect::default(),
                row_b_rect: Rect::default(),
                under_btn_rect: Rect::default(),
                under_btn_clicks: 0,
                under_key_events: Vec::new(),
                emitted: Vec::new(),
                many_projects: false,
                task_a_can_indent: false,
            }
        }

        fn build_entries_for(&self, task_id: Uuid, title: &str) -> Vec<ContextMenuEntry> {
            let projects = if self.many_projects {
                (0..40)
                    .map(|i| ProjectOption::new(Uuid::new_v4(), format!("长列表项目 #{i:02}")))
                    .collect()
            } else {
                vec![ProjectOption::new(self.project_id, "核心发布")]
            };
            build_task_context_menu(&TaskContextMenuInput {
                task_id,
                title: title.to_string(),
                status: TaskLifecycleStatus::Active,
                own_flagged: false,
                inherited_flagged: false,
                has_due_at: false,
                has_defer_at: false,
                project_id: None,
                in_owning_project_view: false,
                can_indent: self.task_a_can_indent,
                can_outdent: false,
                active_projects: projects,
            })
        }
    }

    impl App for MenuHarnessApp {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            // Sync drag state BEFORE drag_drop.begin_frame so right-click drag cancellation
            // suppresses context menu triggering on the same pass.
            self.menu.sync_drag_state(ui, &self.drag_drop);
            self.drag_drop.begin_frame(ui);

            if ui.key_pressed(Key::Down) {
                self.under_key_events.push(Key::Down);
            }
            if ui.key_pressed(Key::Escape) {
                self.under_key_events.push(Key::Escape);
            }

            let drag_active = !self.drag_drop.is_idle();
            let task_a = self.task_a;
            let task_b = self.task_b;

            ui.column()
                .w_fill()
                .h_fill()
                .p(16)
                .gap(10)
                .bg(Color::hex(0xFFFFFF))
                .children(|ui| {
                    let (_, resp_a) = ui
                        .row()
                        .w_fill()
                        .h(40)
                        .px(12)
                        .items_center()
                        .bg(Color::hex(0xF3F4F6))
                        .rounded(6)
                        .children_with_response(|ui| {
                            ui.text("任务 A：架构评审").text_size(13);
                        });
                    self.row_a_rect = resp_a.rect();
                    self.drag_drop
                        .track_draggable(ui, &resp_a, || DragPayload::Task {
                            id: task_a,
                            title: "任务 A：架构评审".to_string(),
                            current_project_id: None,
                            parent_task_id: None,
                        });
                    if let Some(anchor) =
                        context_menu_trigger_point(ui, &resp_a, &self.menu, drag_active)
                    {
                        let entries = self.build_entries_for(task_a, "任务 A：架构评审");
                        self.menu
                            .open_at(anchor, ContextMenuTarget::Task(task_a), entries);
                    }

                    let (_, resp_b) = ui
                        .row()
                        .w_fill()
                        .h(40)
                        .px(12)
                        .items_center()
                        .bg(Color::hex(0xF3F4F6))
                        .rounded(6)
                        .children_with_response(|ui| {
                            ui.text("任务 B：发布说明").text_size(13);
                        });
                    self.row_b_rect = resp_b.rect();
                    if let Some(anchor) =
                        context_menu_trigger_point(ui, &resp_b, &self.menu, drag_active)
                    {
                        let entries = self.build_entries_for(task_b, "任务 B：发布说明");
                        self.menu
                            .open_at(anchor, ContextMenuTarget::Task(task_b), entries);
                    }

                    // Underlying button positioned far from row A/B for outside-click scrim tests.
                    ui.container(Style::default().h(120));
                    let btn_resp = ui.button("底层按钮").response();
                    self.under_btn_rect = btn_resp.rect();
                    if btn_resp.clicked() {
                        self.under_btn_clicks += 1;
                    }
                });

            let _ = self.drag_drop.end_frame(ui);

            if let Some(action) = render_context_menu(ui, &mut self.menu) {
                self.emitted.push(action);
            }
        }
    }

    fn entry_center_y(panel_rect: Rect, entries: &[ContextMenuEntry], target_id: &str) -> f32 {
        let mut y = panel_rect.y + 1.0 + super::CONTEXT_MENU_PADDING_Y;
        for entry in entries {
            match entry {
                ContextMenuEntry::Separator => y += super::CONTEXT_MENU_SEPARATOR_HEIGHT,
                ContextMenuEntry::SectionHeader(_) => y += super::CONTEXT_MENU_HEADER_HEIGHT,
                ContextMenuEntry::Item(item) => {
                    if item.id == target_id {
                        return y + super::CONTEXT_MENU_ITEM_HEIGHT * 0.5;
                    }
                    y += super::CONTEXT_MENU_ITEM_HEIGHT;
                }
                ContextMenuEntry::Submenu(sub) => {
                    if sub.id == target_id {
                        return y + super::CONTEXT_MENU_ITEM_HEIGHT * 0.5;
                    }
                    y += super::CONTEXT_MENU_ITEM_HEIGHT;
                }
            }
        }
        panic!("entry id '{target_id}' not found in menu");
    }

    #[test]
    fn offscreen_closed_menu_renders_zero_nodes_and_30_idle_frames_no_repaint() {
        let mut target = Offscreen::new(900.0, 620.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = MenuHarnessApp::new();

        let out0 = ctx.frame(&mut target, &mut app);
        assert!(out0.drawn);
        assert!(!out0.repaint);
        assert!(!app.menu.is_open());
        assert!(app.menu.panel_rect().is_none());

        for frame_idx in 0..30 {
            let out = ctx.frame(&mut target, &mut app);
            assert!(
                !out.repaint,
                "closed context menu frame #{frame_idx} must not request repaint"
            );
        }
    }

    #[test]
    fn offscreen_right_click_opens_and_clicking_enabled_item_executes_and_closes() {
        let mut target = Offscreen::new(900.0, 620.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = MenuHarnessApp::new();

        let _ = ctx.frame(&mut target, &mut app);
        let row_a_pt = rect_center(app.row_a_rect);

        // Right-click on task A -> menu opens.
        ctx.input.pointer = Some(row_a_pt);
        ctx.input.secondary = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.menu.is_open());
        assert_eq!(
            app.menu.target(),
            Some(&ContextMenuTarget::Task(app.task_a))
        );

        let panel_rect = app.menu.panel_rect().expect("panel rect laid out");
        let flag_y = entry_center_y(panel_rect, app.menu.entries(), "task.toggle_flag");
        let flag_pt = (panel_rect.x + panel_rect.w * 0.5, flag_y);

        // Hover -> Press -> Release on "标上旗标".
        ctx.input.pointer = Some(flag_pt);
        let _ = ctx.frame(&mut target, &mut app);

        ctx.input.pointer = Some(flag_pt);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);

        ctx.input.pointer = Some(flag_pt);
        ctx.input.released = true;
        ctx.input.down = false;
        let out = ctx.frame(&mut target, &mut app);
        assert!(!out.repaint);
        assert!(!app.menu.is_open());
        assert_eq!(
            app.emitted,
            vec![ContextMenuAction::ToggleTaskFlag {
                task_id: app.task_a,
                flagged: true,
            }]
        );
    }

    #[test]
    fn offscreen_clicking_disabled_item_does_not_close_or_emit_action() {
        let mut target = Offscreen::new(900.0, 620.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::dark());
        let mut app = MenuHarnessApp::new();
        app.task_a_can_indent = false;

        let _ = ctx.frame(&mut target, &mut app);
        let row_a_pt = rect_center(app.row_a_rect);

        ctx.input.pointer = Some(row_a_pt);
        ctx.input.secondary = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.menu.is_open());

        let panel_rect = app.menu.panel_rect().expect("panel rect");
        let indent_y = entry_center_y(panel_rect, app.menu.entries(), "task.indent");
        let indent_pt = (panel_rect.x + panel_rect.w * 0.5, indent_y);

        ctx.input.pointer = Some(indent_pt);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);

        ctx.input.pointer = Some(indent_pt);
        ctx.input.released = true;
        ctx.input.down = false;
        let _ = ctx.frame(&mut target, &mut app);

        assert!(
            app.menu.is_open(),
            "clicking disabled item must keep menu open"
        );
        assert!(app.emitted.is_empty());
    }

    #[test]
    fn offscreen_submenu_hover_and_click_moves_task_to_project() {
        let mut target = Offscreen::new(900.0, 620.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = MenuHarnessApp::new();

        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.pointer = Some((120.0, app.row_a_rect.y + 20.0));
        ctx.input.secondary = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.menu.is_open());

        let panel_rect = app.menu.panel_rect().expect("root panel rect");
        let move_y = entry_center_y(panel_rect, app.menu.entries(), "task.move_to_project");
        let move_pt = (panel_rect.x + panel_rect.w * 0.5, move_y);

        // Hover over「移至项目」to open its flyout submenu.
        ctx.input.pointer = Some(move_pt);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.menu.open_submenu_index().is_some());

        let sub_rect = app.menu.submenu_panel_rect().expect("submenu panel rect");
        let move_sub = find_submenu(app.menu.entries(), "task.move_to_project").unwrap();
        let proj_item_id = format!("task.move.project.{}", app.project_id);
        let proj_y = entry_center_y(sub_rect, &move_sub.children, &proj_item_id);
        let proj_pt = (sub_rect.x + sub_rect.w * 0.5, proj_y);

        ctx.input.pointer = Some(proj_pt);
        let _ = ctx.frame(&mut target, &mut app);

        ctx.input.pointer = Some(proj_pt);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);

        ctx.input.pointer = Some(proj_pt);
        ctx.input.released = true;
        ctx.input.down = false;
        let _ = ctx.frame(&mut target, &mut app);

        assert!(!app.menu.is_open());
        assert_eq!(
            app.emitted,
            vec![ContextMenuAction::MoveTaskToProject {
                task_id: app.task_a,
                project_id: Some(app.project_id),
            }]
        );
    }

    #[test]
    fn offscreen_outside_scrim_click_dismisses_without_activating_underlying_button() {
        let mut target = Offscreen::new(900.0, 620.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = MenuHarnessApp::new();

        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.pointer = Some((500.0, app.row_a_rect.y + 20.0));
        ctx.input.secondary = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.menu.is_open());

        let btn_pt = rect_center(app.under_btn_rect);
        assert!(
            !app.menu.contains_point(Point::from(btn_pt)),
            "underlying button must be outside the open menu panel"
        );

        // Press and release on underlying button outside menu -> scrim absorbs press & closes menu.
        ctx.input.pointer = Some(btn_pt);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.menu.is_open());

        ctx.input.pointer = Some(btn_pt);
        ctx.input.released = true;
        ctx.input.down = false;
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.under_btn_clicks, 0,
            "dismissing context menu on scrim must not click underlying widgets"
        );
        assert!(!app.menu.is_open());
    }

    #[test]
    fn offscreen_right_click_another_row_switches_target_and_empty_space_closes() {
        let mut target = Offscreen::new(900.0, 620.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = MenuHarnessApp::new();

        let _ = ctx.frame(&mut target, &mut app);

        // Open on Task A at x = 600.
        ctx.input.pointer = Some((600.0, app.row_a_rect.y + 20.0));
        ctx.input.secondary = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.menu.target(),
            Some(&ContextMenuTarget::Task(app.task_a))
        );

        // Seamlessly right-click on Task B at x = 100 (outside Task A's menu).
        ctx.input.pointer = Some((100.0, app.row_b_rect.y + 20.0));
        ctx.input.secondary = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.menu.is_open());
        assert_eq!(
            app.menu.target(),
            Some(&ContextMenuTarget::Task(app.task_b))
        );

        // Right-click on empty background area closes the menu.
        ctx.input.pointer = Some((800.0, 550.0));
        ctx.input.secondary = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.menu.is_open());
    }

    #[test]
    fn offscreen_full_keyboard_navigation_and_escape_interception() {
        let mut target = Offscreen::new(900.0, 620.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = MenuHarnessApp::new();

        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.pointer = Some((100.0, app.row_a_rect.y + 20.0));
        ctx.input.secondary = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.menu.is_open());

        // Navigate Down 4 times: 完成 (0) -> 放弃任务 (1) -> 标上旗标 (2) -> 快速设截止日 (4, skipping sep 3)
        for _ in 0..4 {
            ctx.input.push_key(Key::Down);
            let _ = ctx.frame(&mut target, &mut app);
        }
        assert_eq!(app.menu.highlighted_index(), Some(4));

        // Underlying app must not have seen Key::Down while the menu focus trap was active.
        assert!(
            app.under_key_events.is_empty(),
            "menu focus trap must claim Down/Escape from underlying views: {:?}",
            app.under_key_events
        );

        // Right opens「快速设截止日」submenu (index 0 = 今天截止), Down moves to 明天截止 (1), Enter triggers it!
        ctx.input.push_key(Key::Right);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.menu.open_submenu_index(), Some(4));
        assert_eq!(app.menu.submenu_highlighted_index(), Some(0));

        ctx.input.push_key(Key::Down);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.menu.submenu_highlighted_index(), Some(1));

        ctx.input.push_key(Key::Enter);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.menu.is_open());
        assert_eq!(
            app.emitted,
            vec![ContextMenuAction::QuickSetTaskDue {
                task_id: app.task_a,
                preset: QuickDuePreset::Tomorrow,
            }]
        );

        // Re-open and verify Escape closes cleanly without leaking to underlying views.
        ctx.input.pointer = Some((100.0, app.row_a_rect.y + 20.0));
        ctx.input.secondary = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.menu.is_open());

        ctx.input.push_key(Key::Escape);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.menu.is_open());
        assert!(app.under_key_events.is_empty());
    }

    #[test]
    fn offscreen_bottom_right_edge_and_150_percent_dpi_never_clip() {
        let vw = 880.0;
        let vh = 560.0;
        let mut target = Offscreen::new(vw, vh, 1.5).expect("150% DPI offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = MenuHarnessApp::new();

        let _ = ctx.frame(&mut target, &mut app);

        // Open directly at bottom-right corner at 150% DPI.
        let entries = app.build_entries_for(app.task_a, "边缘防裁切测试");
        app.menu.open_at(
            Point::new(vw - 4.0, vh - 4.0),
            ContextMenuTarget::Task(app.task_a),
            entries,
        );
        let out = ctx.frame(&mut target, &mut app);
        assert!(out.drawn);

        let root_rect = app.menu.panel_rect().expect("root rect at 150% DPI");
        assert!(root_rect.x >= CONTEXT_MENU_VIEWPORT_MARGIN - 0.5);
        assert!(root_rect.y >= CONTEXT_MENU_VIEWPORT_MARGIN - 0.5);
        assert!(root_rect.right() <= vw - CONTEXT_MENU_VIEWPORT_MARGIN + 0.5);
        assert!(root_rect.bottom() <= vh - CONTEXT_MENU_VIEWPORT_MARGIN + 0.5);

        // Open「快速设截止日」submenu -> must flip cleanly to the LEFT of root menu inside viewport.
        let due_idx = app
            .menu
            .entries()
            .iter()
            .position(|e| matches!(e, ContextMenuEntry::Submenu(s) if s.id == "task.quick_due"))
            .unwrap();
        assert!(app.menu.open_submenu(due_idx, true));
        let _ = ctx.frame(&mut target, &mut app);

        let sub_rect = app
            .menu
            .submenu_panel_rect()
            .expect("submenu rect at 150% DPI");
        assert!(
            sub_rect.x < root_rect.x,
            "submenu near right edge must flip left"
        );
        assert!(sub_rect.x >= CONTEXT_MENU_VIEWPORT_MARGIN - 0.5);
        assert!(sub_rect.y >= CONTEXT_MENU_VIEWPORT_MARGIN - 0.5);
        assert!(sub_rect.right() <= vw - CONTEXT_MENU_VIEWPORT_MARGIN + 0.5);
        assert!(sub_rect.bottom() <= vh - CONTEXT_MENU_VIEWPORT_MARGIN + 0.5);
    }

    #[test]
    fn offscreen_long_project_submenu_bounds_height_and_scrolls_smoothly() {
        let mut target = Offscreen::new(900.0, 560.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = MenuHarnessApp::new();
        app.many_projects = true;

        let _ = ctx.frame(&mut target, &mut app);
        let entries = app.build_entries_for(app.task_a, "多项目滚动测试");
        app.menu.open_at(
            Point::new(40.0, 40.0),
            ContextMenuTarget::Task(app.task_a),
            entries,
        );
        let _ = ctx.frame(&mut target, &mut app);

        let move_idx = app
            .menu
            .entries()
            .iter()
            .position(
                |e| matches!(e, ContextMenuEntry::Submenu(s) if s.id == "task.move_to_project"),
            )
            .unwrap();
        assert!(app.menu.open_submenu(move_idx, false));
        let _ = ctx.frame(&mut target, &mut app);

        let sub_rect = app.menu.submenu_panel_rect().expect("long submenu rect");
        assert!(
            sub_rect.h <= CONTEXT_MENU_MAX_HEIGHT + 2.0,
            "tall submenu height {} must stay bounded by CONTEXT_MENU_MAX_HEIGHT ({})",
            sub_rect.h,
            CONTEXT_MENU_MAX_HEIGHT
        );
        assert!(sub_rect.bottom() <= 560.0 - CONTEXT_MENU_VIEWPORT_MARGIN + 1.0);
        assert!(app.menu.submenu_scroll_y() <= 1.0);

        // Scroll downward over the submenu and verify scroll_y advances smoothly.
        ctx.input.pointer = Some(rect_center(sub_rect));
        ctx.input.scroll = 180.0;
        let _ = ctx.frame(&mut target, &mut app);
        ctx.input.scroll = 0.0;
        let _ = ctx.frame(&mut target, &mut app);

        assert!(
            app.menu.submenu_scroll_y() > 50.0,
            "expected submenu scroll_y > 50 after wheel scroll, got {}",
            app.menu.submenu_scroll_y()
        );
    }

    #[test]
    fn offscreen_right_click_cancelling_active_drag_does_not_open_context_menu() {
        let mut target = Offscreen::new(900.0, 620.0, 1.0).expect("offscreen");
        let mut ctx = Context::new(Theme::light());
        let mut app = MenuHarnessApp::new();

        let _ = ctx.frame(&mut target, &mut app);
        let start = rect_center(app.row_a_rect);

        // 1. Primary press on Task A -> DragPhase::Pending
        ctx.input.pointer = Some(start);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.drag_drop.is_pending());

        // 2. Move > 6px -> DragPhase::Active
        let moved = (start.0 + 20.0, start.1 + 10.0);
        ctx.input.pointer = Some(moved);
        ctx.input.down = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.drag_drop.is_dragging());

        // 3. Right-click while actively dragging -> cancels drag AND must NOT open context menu!
        ctx.input.pointer = Some(start);
        ctx.input.down = true;
        ctx.input.secondary = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.drag_drop.is_idle());
        assert!(
            !app.menu.is_open(),
            "right-click cancelling an active drag must never open a context menu"
        );

        // Release primary button and settle idle.
        ctx.input.pointer = Some(start);
        ctx.input.released = true;
        ctx.input.down = false;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.menu.is_open());

        // 4. Subsequent normal right-click while idle opens the context menu cleanly.
        ctx.input.pointer = Some(start);
        ctx.input.secondary = true;
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.menu.is_open());
        assert_eq!(
            app.menu.target(),
            Some(&ContextMenuTarget::Task(app.task_a))
        );
    }

    #[test]
    fn quick_defer_submenu_emits_expected_presets_and_window_blur_closes_menu() {
        let task_id = Uuid::new_v4();
        let entries = build_task_context_menu(&sample_task_input(task_id, None));
        let defer_sub = find_submenu(&entries, "task.quick_defer").unwrap();
        assert_eq!(
            find_item(&defer_sub.children, "task.defer.tomorrow")
                .unwrap()
                .action,
            ContextMenuAction::QuickSetTaskDefer {
                task_id,
                preset: QuickDeferPreset::Tomorrow,
            }
        );
        assert_eq!(
            find_item(&defer_sub.children, "task.defer.next_week")
                .unwrap()
                .action,
            ContextMenuAction::QuickSetTaskDefer {
                task_id,
                preset: QuickDeferPreset::NextWeek,
            }
        );

        let mut state = ContextMenuState::new();
        state.open_at(
            Point::new(50.0, 50.0),
            ContextMenuTarget::Task(task_id),
            entries,
        );
        assert!(!state.handle_window_focus(true));
        assert!(state.is_open());
        assert!(state.handle_window_focus(false));
        assert!(!state.is_open());
    }
}
