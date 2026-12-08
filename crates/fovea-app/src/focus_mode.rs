//! OmniFocus Pro-inspired global Focus (`聚焦`) mode (`OPT-14`).
//!
//! Provides a pure, cycle-safe hierarchical scope model plus two ready-to-embed CPUI UI
//! components (top-bar Focus picker popover & main-stage Focus banner):
//!
//! 1. **Focus Scope & Recursive Resolution ([`FocusScope`], [`FocusState`])**:
//!    - Supports focusing one or multiple [`FocusTarget`] entries (`Folder(Uuid)` or
//!      `Project(Uuid)`).
//!    - [`resolve_focused_project_ids`] recursively expands focused folders across arbitrary
//!      nested subfolder hierarchies with strict cycle protection (`HashSet<Uuid>` visited guard)
//!      while ignoring soft-deleted folders/projects.
//!    - Unified view predicates:
//!      - [`FocusScope::allows_project`] — filters project lists and outline leaves;
//!      - [`FocusScope::allows_folder`] — keeps focused subtrees and ancestor chains visible in
//!        the Projects outline while hiding unrelated branches;
//!      - [`FocusScope::allows_task_project`] — filters tasks across Tags, Forecast, Flagged,
//!        Review, Perspectives, and Global Search (Inbox tasks with `None` are excluded while
//!        Focus is active);
//!      - [`FocusScope::summary_label`] — generates concise Chinese banner titles such as
//!        `"工作"`, `"Q4 冲刺"`, or `"工作 等 2 项"`.
//! 2. **Interactive Focus UI**:
//!    - [`toolbar_focus_button_response`] — OmniFocus-styled top toolbar `聚焦` button with a
//!      crisp painted target/bullseye icon.
//!    - [`render_focus_picker_popover`] — searchable hierarchical folder & project checklist
//!      popover with one-click「聚焦当前所选」and「退出聚焦」actions, viewport edge clamping,
//!      and clean `Escape` / outside-click dismissal.
//!    - [`render_focus_banner`] — full-width main-stage accent banner displaying
//!      `正在聚焦：<名称>（共 N 个项目）` with `[更改范围]` and `[退出聚焦]` controls, adapting
//!      cleanly to both Light and Dark [`Palette`] themes.
//!
//! Design guarantees for CPUI 0.1.3:
//! - **Zero inactive overhead**: closed picker and inactive banner declare zero nodes.
//! - **Zero steady-state repaint churn**: 30+ consecutive idle frames maintain `repaint == false`.
//! - **Viewport & 150% HiDPI safety**: popover and banner stay bounded inside logical viewport
//!   edges with UTF-8 safe ellipsis truncation.

use std::collections::{HashMap, HashSet};

use cpui::accesskit::Role;
use cpui::{
    Color, CursorIcon, Font, FontWeight, IconName, Input, Key, KeyCode, Painter, Place, Rect,
    Response, Sizing, Style, Ui,
};
use fovea_core::{Folder, ProjectStatus, ProjectSummary};
use uuid::Uuid;

use crate::outline::{ProjectOutlineRowKind, flatten_project_outline, folder_breadcrumb_path};
use crate::theme::{COLOR_PROJECTS, Palette, project_status_icon, project_status_label};
use crate::widgets::{canvas_activated, focusable_button_canvas, outline_icon_button};

// ---------------------------------------------------------------------------
// 1. Constants
// ---------------------------------------------------------------------------

/// Default logical width of the top-bar Focus range picker popover.
pub const FOCUS_PICKER_WIDTH: f32 = 336.0;

/// Minimum logical margin kept between the Focus picker popover and window edges.
pub const FOCUS_PICKER_VIEWPORT_MARGIN: f32 = 10.0;

/// Maximum logical height of the scrollable folder/project checklist inside the Focus picker.
pub const FOCUS_PICKER_LIST_MAX_HEIGHT: f32 = 252.0;

/// Fixed logical height of the main-stage top Focus banner.
pub const FOCUS_BANNER_HEIGHT: f32 = 38.0;

/// Height of each selectable folder or project row inside the Focus picker tree.
const PICKER_ROW_HEIGHT: f32 = 30.0;

/// Slate folder icon tint in Light mode.
const COLOR_FOLDER_LIGHT: Color = Color::hex(0x64748B);

/// Slate folder icon tint in Dark mode.
const COLOR_FOLDER_DARK: Color = Color::hex(0x94A3B8);

// ---------------------------------------------------------------------------
// 2. Focus Target, Scope & Recursive Resolution
// ---------------------------------------------------------------------------

/// A single focusable container target in the workspace hierarchy.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum FocusTarget {
    /// Focus directly on a single project.
    Project(Uuid),
    /// Focus on a folder and all projects contained recursively inside its subfolder subtree.
    Folder(Uuid),
}

/// Resolves the complete set of non-deleted project IDs covered by `targets`.
///
/// - [`FocusTarget::Project`] includes the project ID when present and not soft-deleted.
/// - [`FocusTarget::Folder`] recursively expands all non-deleted descendant subfolders with
///   explicit cycle protection (`visited: HashSet<Uuid>`) and collects every non-deleted project
///   residing in the target folder or any descendant subfolder.
pub fn resolve_focused_project_ids(
    targets: &[FocusTarget],
    all_folders: &[Folder],
    all_projects: &[ProjectSummary],
) -> HashSet<Uuid> {
    if targets.is_empty() {
        return HashSet::new();
    }

    let active_folders: Vec<&Folder> = all_folders
        .iter()
        .filter(|f| f.deleted_at.is_none())
        .collect();
    let active_folder_ids: HashSet<Uuid> = active_folders.iter().map(|f| f.id).collect();

    let mut child_folders: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for folder in &active_folders {
        if let Some(pid) = folder.parent_folder_id
            && pid != folder.id
            && active_folder_ids.contains(&pid)
        {
            child_folders.entry(pid).or_default().push(folder.id);
        }
    }

    let mut active_project_ids: HashSet<Uuid> = HashSet::with_capacity(all_projects.len());
    let mut projects_by_folder: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for summary in all_projects {
        if summary.project.deleted_at.is_some() {
            continue;
        }
        let pid = summary.project.id;
        active_project_ids.insert(pid);
        if let Some(fid) = summary.project.folder_id
            && active_folder_ids.contains(&fid)
        {
            projects_by_folder.entry(fid).or_default().push(pid);
        }
    }

    let mut resolved = HashSet::new();
    let mut visited_folders = HashSet::new();
    let mut stack = Vec::new();

    for &target in targets {
        match target {
            FocusTarget::Project(pid) => {
                if active_project_ids.contains(&pid) {
                    resolved.insert(pid);
                }
            }
            FocusTarget::Folder(fid) => {
                if active_folder_ids.contains(&fid) && visited_folders.insert(fid) {
                    stack.push(fid);
                }
            }
        }
    }

    while let Some(fid) = stack.pop() {
        if let Some(pids) = projects_by_folder.get(&fid) {
            resolved.extend(pids.iter().copied());
        }
        if let Some(children) = child_folders.get(&fid) {
            for &child_id in children {
                if visited_folders.insert(child_id) {
                    stack.push(child_id);
                }
            }
        }
    }

    resolved
}

/// Resolves all non-deleted folder IDs that belong to focused subtrees or ancestor chains of
/// focused folders/projects (cycle-safe), keeping the Projects outline tree cleanly navigable.
pub fn resolve_visible_folder_ids(
    targets: &[FocusTarget],
    all_folders: &[Folder],
    all_projects: &[ProjectSummary],
) -> HashSet<Uuid> {
    if targets.is_empty() {
        return HashSet::new();
    }

    let active_folders: Vec<&Folder> = all_folders
        .iter()
        .filter(|f| f.deleted_at.is_none())
        .collect();
    let folder_by_id: HashMap<Uuid, &Folder> = active_folders.iter().map(|f| (f.id, *f)).collect();

    let mut child_folders: HashMap<Uuid, Vec<Uuid>> = HashMap::new();
    for folder in &active_folders {
        if let Some(pid) = folder.parent_folder_id
            && pid != folder.id
            && folder_by_id.contains_key(&pid)
        {
            child_folders.entry(pid).or_default().push(folder.id);
        }
    }

    let project_folder_by_id: HashMap<Uuid, Option<Uuid>> = all_projects
        .iter()
        .filter(|s| s.project.deleted_at.is_none())
        .map(|s| (s.project.id, s.project.folder_id))
        .collect();

    let mut visible = HashSet::new();

    // Helper: walk up the parent chain with strict cycle protection.
    let add_ancestors = |start_folder: Uuid, out: &mut HashSet<Uuid>| {
        let mut seen = HashSet::new();
        let mut cursor = Some(start_folder);
        while let Some(fid) = cursor {
            if !seen.insert(fid) {
                break;
            }
            let Some(folder) = folder_by_id.get(&fid) else {
                break;
            };
            out.insert(fid);
            cursor = folder.parent_folder_id;
        }
    };

    // 1. Add focused folders, all of their recursive descendants, and their ancestor chains.
    // 2. Add ancestor chains for directly focused projects.
    let mut subtree_stack = Vec::new();
    let mut subtree_visited = HashSet::new();

    for &target in targets {
        match target {
            FocusTarget::Folder(fid) => {
                if folder_by_id.contains_key(&fid) {
                    add_ancestors(fid, &mut visible);
                    if subtree_visited.insert(fid) {
                        subtree_stack.push(fid);
                    }
                }
            }
            FocusTarget::Project(pid) => {
                if let Some(Some(fid)) = project_folder_by_id.get(&pid) {
                    add_ancestors(*fid, &mut visible);
                }
            }
        }
    }

    while let Some(fid) = subtree_stack.pop() {
        visible.insert(fid);
        if let Some(children) = child_folders.get(&fid) {
            for &child_id in children {
                if subtree_visited.insert(child_id) {
                    subtree_stack.push(child_id);
                }
            }
        }
    }

    visible
}

/// Pure global Focus scope model tracking active targets and their resolved project set.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct FocusScope {
    targets: Vec<FocusTarget>,
    focused_project_ids: HashSet<Uuid>,
}

impl FocusScope {
    /// Creates an inactive (global) [`FocusScope`].
    pub fn empty() -> Self {
        Self::default()
    }

    /// Builds a [`FocusScope`] from `targets`, deduplicating entries in insertion order and
    /// immediately resolving [`Self::focused_project_ids`].
    pub fn from_targets(
        targets: impl IntoIterator<Item = FocusTarget>,
        all_folders: &[Folder],
        all_projects: &[ProjectSummary],
    ) -> Self {
        let mut scope = Self::empty();
        scope.set_targets(targets, all_folders, all_projects);
        scope
    }

    /// Convenience constructor focusing a single [`FocusTarget`].
    pub fn single(
        target: FocusTarget,
        all_folders: &[Folder],
        all_projects: &[ProjectSummary],
    ) -> Self {
        Self::from_targets([target], all_folders, all_projects)
    }

    /// Convenience constructor focusing a single project.
    pub fn project(
        project_id: Uuid,
        all_folders: &[Folder],
        all_projects: &[ProjectSummary],
    ) -> Self {
        Self::single(FocusTarget::Project(project_id), all_folders, all_projects)
    }

    /// Convenience constructor focusing a single folder (and its recursive subtree).
    pub fn folder(
        folder_id: Uuid,
        all_folders: &[Folder],
        all_projects: &[ProjectSummary],
    ) -> Self {
        Self::single(FocusTarget::Folder(folder_id), all_folders, all_projects)
    }

    /// Returns `true` when global Focus mode is currently active (at least one target selected).
    pub fn is_active(&self) -> bool {
        !self.targets.is_empty()
    }

    /// Returns the ordered deduplicated list of active [`FocusTarget`]s.
    pub fn targets(&self) -> &[FocusTarget] {
        &self.targets
    }

    /// Returns the cached resolved set of project IDs covered by [`Self::targets`].
    pub fn focused_project_ids(&self) -> &HashSet<Uuid> {
        &self.focused_project_ids
    }

    /// Returns the number of resolved projects currently inside the Focus scope.
    pub fn focused_project_count(&self) -> usize {
        self.focused_project_ids.len()
    }

    /// Returns `true` when `target` is explicitly selected in [`Self::targets`].
    pub fn contains_target(&self, target: FocusTarget) -> bool {
        self.targets.contains(&target)
    }

    /// Replaces active targets (deduplicated) and recomputes [`Self::focused_project_ids`].
    pub fn set_targets(
        &mut self,
        targets: impl IntoIterator<Item = FocusTarget>,
        all_folders: &[Folder],
        all_projects: &[ProjectSummary],
    ) {
        self.targets.clear();
        for target in targets {
            if !self.targets.contains(&target) {
                self.targets.push(target);
            }
        }
        self.refresh(all_folders, all_projects);
    }

    /// Toggles `target` in or out of [`Self::targets`] and recomputes [`Self::focused_project_ids`].
    pub fn toggle_target(
        &mut self,
        target: FocusTarget,
        all_folders: &[Folder],
        all_projects: &[ProjectSummary],
    ) {
        if let Some(pos) = self.targets.iter().position(|&t| t == target) {
            self.targets.remove(pos);
        } else {
            self.targets.push(target);
        }
        self.refresh(all_folders, all_projects);
    }

    /// Recomputes [`Self::focused_project_ids`] from the latest cached folders and projects.
    pub fn refresh(&mut self, all_folders: &[Folder], all_projects: &[ProjectSummary]) {
        self.focused_project_ids =
            resolve_focused_project_ids(&self.targets, all_folders, all_projects);
    }

    /// Exits Focus mode, clearing all targets and resolved project IDs.
    pub fn clear(&mut self) {
        self.targets.clear();
        self.focused_project_ids.clear();
    }

    /// Returns `true` when `project_id` is visible under the current Focus scope.
    ///
    /// Always returns `true` when Focus mode is inactive.
    pub fn allows_project(&self, project_id: Uuid) -> bool {
        !self.is_active() || self.focused_project_ids.contains(&project_id)
    }

    /// Returns `true` when `folder_id` should remain visible in the Projects outline:
    /// - Always `true` when Focus mode is inactive;
    /// - When active, `true` iff `folder_id` is a focused folder, lies inside a focused folder
    ///   subtree, or lies on the ancestor chain of any focused folder or focused project.
    pub fn allows_folder(
        &self,
        folder_id: Uuid,
        all_folders: &[Folder],
        all_projects: &[ProjectSummary],
    ) -> bool {
        if !self.is_active() {
            return true;
        }
        resolve_visible_folder_ids(&self.targets, all_folders, all_projects).contains(&folder_id)
    }

    /// Unified task predicate across Tags, Forecast, Flagged, Review, Perspectives, and Global
    /// Search:
    /// - When Focus mode is inactive: returns `true` for all tasks (including Inbox `None`).
    /// - When Focus mode is active: returns `true` only when `task_project_id` is `Some(pid)` and
    ///   `pid` belongs to the focused project set (`None` Inbox tasks are excluded).
    pub fn allows_task_project(&self, task_project_id: Option<Uuid>) -> bool {
        if !self.is_active() {
            return true;
        }
        task_project_id.is_some_and(|pid| self.focused_project_ids.contains(&pid))
    }

    /// Formats an elegant Simplified Chinese banner title summarizing the active Focus scope:
    /// - Inactive: `""`
    /// - Single folder or project: `"工作"` or `"Q4 冲刺"`
    /// - Multiple targets (`N >= 2`): `"工作 等 2 项"`
    pub fn summary_label(&self, folders: &[Folder], projects: &[ProjectSummary]) -> String {
        let Some(&first) = self.targets.first() else {
            return String::new();
        };
        let first_name = target_display_name(first, folders, projects);
        if self.targets.len() == 1 {
            first_name
        } else {
            format!("{first_name} 等 {} 项", self.targets.len())
        }
    }
}

/// Resolves the human-readable title of a single [`FocusTarget`].
pub fn target_display_name(
    target: FocusTarget,
    folders: &[Folder],
    projects: &[ProjectSummary],
) -> String {
    match target {
        FocusTarget::Folder(fid) => folders
            .iter()
            .find(|f| f.id == fid && f.deleted_at.is_none())
            .map(|f| f.title.clone())
            .unwrap_or_else(|| "已删文件夹".to_string()),
        FocusTarget::Project(pid) => projects
            .iter()
            .find(|s| s.project.id == pid && s.project.deleted_at.is_none())
            .map(|s| s.project.title.clone())
            .unwrap_or_else(|| "已删项目".to_string()),
    }
}

// ---------------------------------------------------------------------------
// 3. Focus UI State & Action Contracts
// ---------------------------------------------------------------------------

/// Semantic action emitted by Focus UI components ([`render_focus_picker_popover`] &
/// [`render_focus_banner`]).
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum FocusUiAction {
    /// Active focus targets changed (single or multi-select).
    SetTargets(Vec<FocusTarget>),
    /// Exit Focus mode and restore the full global workspace.
    ExitFocus,
    /// User clicked「更改范围」on the main-stage banner to open the Focus range picker.
    OpenPicker,
    /// Focus range picker closed via `Escape`, close button,「完成」, or outside click.
    ClosePicker,
}

/// Borrowed in-memory context passed to [`render_focus_picker_popover`] (zero SQLite I/O).
pub struct FocusRenderContext<'a> {
    /// Cached workspace folders.
    pub folders: &'a [Folder],
    /// Cached workspace project summaries.
    pub projects: &'a [ProjectSummary],
    /// Optional currently selected folder or project in the active outline, powering the
    /// one-click「聚焦当前所选」shortcut inside the Focus picker.
    pub current_selection: Option<FocusTarget>,
}

impl<'a> FocusRenderContext<'a> {
    /// Creates a [`FocusRenderContext`] from borrowed in-memory slices.
    pub const fn new(
        folders: &'a [Folder],
        projects: &'a [ProjectSummary],
        current_selection: Option<FocusTarget>,
    ) -> Self {
        Self {
            folders,
            projects,
            current_selection,
        }
    }
}

/// Complete runtime state for global Focus mode, pairing [`FocusScope`] with picker UI state.
#[derive(Debug, Clone, Default)]
pub struct FocusState {
    /// Active Focus scope and cached resolved project IDs.
    pub scope: FocusScope,
    /// Whether the top-bar Focus range picker popover is currently open.
    pub picker_open: bool,
    /// Live search query inside the Focus picker popover.
    pub search_query: String,
    /// Requests automatic focus on the Focus picker search input when opened.
    pub focus_search_requested: bool,
    /// Collapsed folder IDs inside the Focus picker hierarchy tree.
    pub collapsed_folders: HashSet<Uuid>,
    /// Guards against same-frame outside-click dismissal on the exact frame the picker opens.
    just_opened: bool,
    /// Tracks pointer presses outside the popover for crisp click-outside dismissal.
    outside_pressed: bool,
    /// Most recently measured logical rectangle of the Focus picker popover.
    picker_rect: Rect,
    /// Most recently measured logical rectangle of the main-stage Focus banner.
    banner_rect: Rect,
    /// Whether the Focus picker search input held keyboard focus on the most recent frame.
    search_was_focused: bool,
}

impl FocusState {
    /// Creates a new inactive [`FocusState`] with picker closed.
    pub fn new() -> Self {
        Self::default()
    }

    /// Returns `true` when global Focus mode is currently active.
    pub fn is_active(&self) -> bool {
        self.scope.is_active()
    }

    /// Returns the ordered list of active [`FocusTarget`]s.
    pub fn targets(&self) -> &[FocusTarget] {
        self.scope.targets()
    }

    /// Returns the cached resolved focused project ID set.
    pub fn focused_project_ids(&self) -> &HashSet<Uuid> {
        self.scope.focused_project_ids()
    }

    /// Returns the count of resolved projects currently in focus.
    pub fn focused_project_count(&self) -> usize {
        self.scope.focused_project_count()
    }

    /// Returns `true` if `target` is explicitly selected in the Focus scope.
    pub fn contains_target(&self, target: FocusTarget) -> bool {
        self.scope.contains_target(target)
    }

    /// Focuses exclusively on a single `target` and refreshes resolved project IDs.
    pub fn focus_single(
        &mut self,
        target: FocusTarget,
        all_folders: &[Folder],
        all_projects: &[ProjectSummary],
    ) {
        self.scope.set_targets([target], all_folders, all_projects);
    }

    /// Convenience helper focusing a single folder and its recursive subtree.
    pub fn focus_folder(
        &mut self,
        folder_id: Uuid,
        all_folders: &[Folder],
        all_projects: &[ProjectSummary],
    ) {
        self.focus_single(FocusTarget::Folder(folder_id), all_folders, all_projects);
    }

    /// Convenience helper focusing a single project.
    pub fn focus_project(
        &mut self,
        project_id: Uuid,
        all_folders: &[Folder],
        all_projects: &[ProjectSummary],
    ) {
        self.focus_single(FocusTarget::Project(project_id), all_folders, all_projects);
    }

    /// Sets the active targets and refreshes resolved project IDs.
    pub fn set_targets(
        &mut self,
        targets: impl IntoIterator<Item = FocusTarget>,
        all_folders: &[Folder],
        all_projects: &[ProjectSummary],
    ) {
        self.scope.set_targets(targets, all_folders, all_projects);
    }

    /// Toggles `target` in or out of the Focus scope and refreshes resolved project IDs.
    pub fn toggle_target(
        &mut self,
        target: FocusTarget,
        all_folders: &[Folder],
        all_projects: &[ProjectSummary],
    ) {
        self.scope.toggle_target(target, all_folders, all_projects);
    }

    /// Recomputes resolved project IDs from updated workspace folders and projects.
    pub fn refresh(&mut self, all_folders: &[Folder], all_projects: &[ProjectSummary]) {
        self.scope.refresh(all_folders, all_projects);
    }

    /// Exits Focus mode cleanly, restoring global visibility.
    pub fn clear(&mut self) {
        self.scope.clear();
    }

    /// Delegates to [`FocusScope::allows_project`].
    pub fn allows_project(&self, project_id: Uuid) -> bool {
        self.scope.allows_project(project_id)
    }

    /// Delegates to [`FocusScope::allows_folder`].
    pub fn allows_folder(
        &self,
        folder_id: Uuid,
        all_folders: &[Folder],
        all_projects: &[ProjectSummary],
    ) -> bool {
        self.scope
            .allows_folder(folder_id, all_folders, all_projects)
    }

    /// Delegates to [`FocusScope::allows_task_project`].
    pub fn allows_task_project(&self, task_project_id: Option<Uuid>) -> bool {
        self.scope.allows_task_project(task_project_id)
    }

    /// Delegates to [`FocusScope::summary_label`].
    pub fn summary_label(&self, folders: &[Folder], projects: &[ProjectSummary]) -> String {
        self.scope.summary_label(folders, projects)
    }

    /// Opens the Focus range picker popover and schedules focus on its search input.
    pub fn open_picker(&mut self) {
        self.picker_open = true;
        self.search_query.clear();
        self.focus_search_requested = true;
        self.just_opened = true;
        self.outside_pressed = false;
        self.picker_rect = Rect::default();
    }

    /// Closes the Focus range picker popover and clears transient search state.
    pub fn close_picker(&mut self) {
        self.picker_open = false;
        self.search_query.clear();
        self.focus_search_requested = false;
        self.just_opened = false;
        self.outside_pressed = false;
        self.picker_rect = Rect::default();
        self.search_was_focused = false;
    }

    /// Toggles the Focus range picker popover open or closed.
    pub fn toggle_picker(&mut self) {
        if self.picker_open {
            self.close_picker();
        } else {
            self.open_picker();
        }
    }

    /// Returns `true` when the Focus picker's search input is focused or awaiting focus.
    pub const fn has_focused_text_input(&self) -> bool {
        self.picker_open && (self.search_was_focused || self.focus_search_requested)
    }

    /// Returns the most recently measured logical bounding rectangle of the Focus picker popover.
    pub const fn picker_rect(&self) -> Rect {
        self.picker_rect
    }

    /// Returns the most recently measured logical bounding rectangle of the Focus banner.
    pub const fn banner_rect(&self) -> Rect {
        self.banner_rect
    }
}

// ---------------------------------------------------------------------------
// 4. Toolbar Focus Button Helper
// ---------------------------------------------------------------------------

/// Top toolbar Focus (`聚焦`) button matching OmniFocus Pro's concentric target/bullseye icon
/// beside `快速入口`, returning its [`Response`] so [`render_focus_picker_popover`] can anchor
/// directly to it.
pub fn toolbar_focus_button_response(
    ui: &mut Ui<'_>,
    palette: &Palette,
    active: bool,
    tooltip: &str,
) -> Response {
    const WIDTH: f32 = 48.0;
    const HEIGHT: f32 = 44.0;
    const LABEL: &str = "聚焦";
    let palette = *palette;

    let resp = focusable_button_canvas(ui, WIDTH, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(LABEL)
        .aria_value(if active {
            "聚焦已开启"
        } else {
            "未开启"
        })
        .rounded(6)
        .paint(move |p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let bg: Option<Color> = if active {
                Some(if pressed {
                    palette
                        .toolbar_active_bg
                        .mix(palette.toolbar_active_fg, 0.16)
                } else if hovered {
                    palette
                        .toolbar_active_bg
                        .mix(palette.toolbar_active_fg, 0.08)
                } else {
                    palette.toolbar_active_bg
                })
            } else if pressed {
                Some(palette.toolbar_pressed)
            } else if hovered {
                Some(palette.toolbar_hover)
            } else {
                None
            };
            if let Some(fill) = bg {
                p.rounded(Rect::new(0.0, 0.0, WIDTH, HEIGHT), 6.0, fill);
            }

            let fg = if active {
                palette.toolbar_active_fg
            } else {
                palette.toolbar_icon
            };
            paint_focus_target_icon(p, (WIDTH * 0.5, 13.5), 7.5, fg, active);

            let font = if active {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            } else {
                Font::ui(11.0)
            };
            let label_color = if active {
                palette.toolbar_active_fg
            } else {
                palette.toolbar_label
            };
            let text_w = p.measure(font, LABEL);
            let text_x = ((WIDTH - text_w) * 0.5).max(2.0);
            p.text(font, (text_x, 28.0), LABEL, label_color);
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    resp
}

// ---------------------------------------------------------------------------
// 5. Top-Bar Focus Picker Popover (`render_focus_picker_popover`)
// ---------------------------------------------------------------------------

/// Computes clamped popover coordinates so the Focus picker stays strictly inside the logical
/// viewport at any DPI scale or anchor position.
fn compute_picker_geometry(win_w: f32, win_h: f32, anchor: Rect) -> (f32, f32, f32, f32) {
    let margin = FOCUS_PICKER_VIEWPORT_MARGIN;
    let safe_w = win_w.max(280.0);
    let safe_h = win_h.max(240.0);

    let width = FOCUS_PICKER_WIDTH.min((safe_w - margin * 2.0).max(240.0));
    let max_card_h = (safe_h - margin * 2.0).max(180.0);
    // Reserve ~164px for header, quick actions, search input, and footer.
    let list_max_h = (max_card_h - 164.0).clamp(84.0, FOCUS_PICKER_LIST_MAX_HEIGHT);
    let est_h = (list_max_h + 164.0).min(max_card_h);

    let desired_x = if anchor.w > 0.0 {
        anchor.x + (anchor.w - width) * 0.5
    } else {
        (safe_w - width) * 0.5
    };
    let max_x = (safe_w - margin - width).max(margin);
    let x = desired_x.clamp(margin, max_x).round();

    let desired_y = if anchor.h > 0.0 {
        anchor.bottom() + 6.0
    } else {
        56.0
    };
    let max_y = (safe_h - margin - est_h).max(margin);
    let y = desired_y.clamp(margin, max_y).round();

    (x, y, width, list_max_h)
}

/// Renders the top-bar Focus range selection popover (`OPT-14`), deriving Fovea's [`Palette`]
/// from the active CPUI [`cpui::Theme`].
///
/// Returns `None` immediately when `!state.picker_open` (zero nodes declared, zero repaints).
pub fn render_focus_picker_popover(
    ui: &mut Ui<'_>,
    state: &mut FocusState,
    ctx: &FocusRenderContext<'_>,
    anchor: Rect,
) -> Option<FocusUiAction> {
    if !state.picker_open {
        return None;
    }
    let palette = Palette::from_theme(&ui.theme());
    render_focus_picker_popover_with_palette(ui, &palette, state, ctx, anchor)
}

/// Renders the top-bar Focus range selection popover reusing an already-resolved [`Palette`].
pub fn render_focus_picker_popover_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut FocusState,
    ctx: &FocusRenderContext<'_>,
    anchor: Rect,
) -> Option<FocusUiAction> {
    if !state.picker_open {
        return None;
    }

    let (win_w, win_h) = ui.window_size();
    let (px, py, width, list_max_h) = compute_picker_geometry(win_w, win_h, anchor);
    let shadow_color = Color::hex(0x000000).alpha(if palette.is_dark { 0.55 } else { 0.18 });

    let input_pointer = ui.input().pointer;
    let input_pressed = ui.input().pressed;
    let input_released = ui.input().released;
    let input_down = ui.input().down;
    let escape_pressed = is_escape_pressed(ui.input());
    let just_opened = state.just_opened;

    let mut emitted_action: Option<FocusUiAction> = None;
    let mut toggled_target: Option<FocusTarget> = None;
    let mut focus_current_clicked = false;
    let mut exit_focus_clicked = false;
    let mut close_clicked = false;
    let mut search_focused_now = false;

    // Filter out soft-deleted folders and projects once per frame (purely in-memory).
    let active_folders: Vec<Folder> = ctx
        .folders
        .iter()
        .filter(|f| f.deleted_at.is_none())
        .cloned()
        .collect();
    let active_projects: Vec<ProjectSummary> = ctx
        .projects
        .iter()
        .filter(|p| p.project.deleted_at.is_none())
        .cloned()
        .collect();

    let folder_by_id: HashMap<Uuid, &Folder> = active_folders.iter().map(|f| (f.id, f)).collect();
    let project_by_id: HashMap<Uuid, &ProjectSummary> =
        active_projects.iter().map(|s| (s.project.id, s)).collect();

    let panel_resp = ui.key("fovea-focus-picker-popover", |ui| {
        let (_, resp) = ui
            .overlay(Place::At(px, py))
            .w(width)
            .bg(palette.inspector_card_bg)
            .border(1, palette.inspector_border)
            .rounded(11)
            .shadow(22, 8, shadow_color)
            .p(12)
            .gap(8)
            .children_with_response(|ui| {
                // --- 1. Header ---
                let status_badge = if state.is_active() {
                    format!("已选 {} 项", state.targets().len())
                } else {
                    "全局视图".to_string()
                };
                ui.row().w_fill().items_center().gap(6).children(|ui| {
                    let accent = palette.toolbar_active_fg;
                    let active = state.is_active();
                    ui.canvas(16.0, 16.0).paint(move |p| {
                        paint_focus_target_icon(p, (8.0, 8.0), 6.5, accent, active);
                    });
                    ui.text("聚焦范围")
                        .text_size(13)
                        .font_semibold()
                        .text_color(palette.text_primary);
                    ui.row()
                        .px(6)
                        .py(2)
                        .bg(if state.is_active() {
                            palette.toolbar_active_bg
                        } else {
                            palette.outline_badge_bg
                        })
                        .rounded(999)
                        .children(|ui| {
                            ui.text(&status_badge)
                                .text_size(10)
                                .font_medium()
                                .text_color(if state.is_active() {
                                    palette.toolbar_active_fg
                                } else {
                                    palette.text_secondary
                                });
                        });
                    ui.spacer();
                    if outline_icon_button(
                        ui,
                        palette,
                        IconName::Close,
                        "关闭聚焦选择弹层",
                        "关闭聚焦选择弹层 (Esc)",
                        false,
                        false,
                        false,
                    ) {
                        close_clicked = true;
                    }
                });

                // --- 2. Quick Contextual Actions (聚焦当前所选 / 退出聚焦) ---
                if ctx.current_selection.is_some() || state.is_active() {
                    ui.row().w_fill().gap(6).items_center().children(|ui| {
                        if let Some(current_target) = ctx.current_selection {
                            let target_name =
                                target_display_name(current_target, ctx.folders, ctx.projects);
                            let label = format!("聚焦当前：{target_name}");
                            let already_only_this = state.targets() == [current_target];
                            if ui
                                .button(&label)
                                .primary()
                                .small()
                                .disabled(already_only_this)
                                .aria_label("聚焦当前所选")
                                .tooltip("一键聚焦当前选中的项目或文件夹")
                                .clicked()
                            {
                                focus_current_clicked = true;
                            }
                        }
                        if state.is_active()
                            && ui
                                .button("退出聚焦")
                                .outline()
                                .small()
                                .aria_label("弹层退出聚焦")
                                .tooltip("清除聚焦范围并恢复全局视图")
                                .clicked()
                        {
                            exit_focus_clicked = true;
                        }
                    });
                }

                // --- 3. Search Filter Input ---
                let search_resp = ui
                    .text_input(&mut state.search_query)
                    .small()
                    .icon(IconName::Search)
                    .placeholder("搜索文件夹或项目…")
                    .clearable()
                    .aria_label("搜索聚焦范围")
                    .w_fill()
                    .response();
                let just_focused = std::mem::take(&mut state.focus_search_requested);
                if just_focused {
                    ui.focus(&search_resp);
                }
                search_focused_now = search_resp.focused() || just_focused;

                // --- 4. Scrollable Hierarchical Folder & Project Checklist ---
                let query_trimmed = state.search_query.trim().to_lowercase();
                let tree_rows = build_focus_picker_rows(
                    &active_folders,
                    &active_projects,
                    &folder_by_id,
                    &project_by_id,
                    &query_trimmed,
                );

                if tree_rows.is_empty() {
                    ui.column()
                        .w_fill()
                        .py(18)
                        .items_center()
                        .gap(4)
                        .children(|ui| {
                            ui.text(if active_folders.is_empty() && active_projects.is_empty() {
                                "暂无可聚焦的文件夹或项目"
                            } else {
                                "未找到匹配的文件夹或项目"
                            })
                            .text_size(12)
                            .text_color(palette.text_muted);
                        });
                } else {
                    ui.scroll().w_fill().max_h(list_max_h).children(|ui| {
                        ui.column().w_fill().gap(2).children(|ui| {
                            for row in &tree_rows {
                                let directly_checked = state.contains_target(row.target);
                                let inherited_checked = match row.target {
                                    FocusTarget::Project(pid) => {
                                        !directly_checked
                                            && state.is_active()
                                            && state.allows_project(pid)
                                    }
                                    FocusTarget::Folder(_) => false,
                                };
                                let clicked = ui.key(("focus_pick_row", row.target), |ui| {
                                    render_focus_picker_row(
                                        ui,
                                        palette,
                                        row,
                                        directly_checked,
                                        inherited_checked,
                                    )
                                });
                                if clicked {
                                    toggled_target = Some(row.target);
                                }
                            }
                        });
                    });
                }

                // Hairline divider above footer
                ui.row()
                    .w_fill()
                    .h(1)
                    .bg(palette.inspector_divider)
                    .children(|_| {});

                // --- 5. Footer Summary & Done Button ---
                let footer_summary = if state.is_active() {
                    format!("共覆盖 {} 个项目", state.focused_project_count())
                } else {
                    "勾选文件夹或项目开启聚焦".to_string()
                };
                ui.row().w_fill().items_center().gap(6).children(|ui| {
                    ui.text(&footer_summary)
                        .text_size(11)
                        .text_color(palette.text_muted)
                        .truncate();
                    ui.spacer();
                    if ui
                        .button("完成")
                        .ghost()
                        .small()
                        .aria_label("完成聚焦选择")
                        .clicked()
                    {
                        close_clicked = true;
                    }
                });
            });
        resp
    });

    if panel_resp.rect().w > 0.0 && panel_resp.rect().h > 0.0 {
        state.picker_rect = panel_resp.rect();
    } else {
        state.picker_rect = Rect::new(px, py, width, list_max_h + 164.0);
    }
    state.search_was_focused = search_focused_now;
    state.just_opened = false;

    // --- Event Resolution ---
    if !just_opened && escape_pressed {
        state.close_picker();
        return Some(FocusUiAction::ClosePicker);
    }

    if exit_focus_clicked {
        state.clear();
        state.close_picker();
        return Some(FocusUiAction::ExitFocus);
    }

    if focus_current_clicked && let Some(target) = ctx.current_selection {
        state.focus_single(target, ctx.folders, ctx.projects);
        let next_targets = state.targets().to_vec();
        state.close_picker();
        return Some(FocusUiAction::SetTargets(next_targets));
    }

    if let Some(target) = toggled_target {
        state.toggle_target(target, ctx.folders, ctx.projects);
        let next_targets = state.targets().to_vec();
        emitted_action = if next_targets.is_empty() {
            Some(FocusUiAction::ExitFocus)
        } else {
            Some(FocusUiAction::SetTargets(next_targets))
        };
    }

    if close_clicked {
        state.close_picker();
        return emitted_action.or(Some(FocusUiAction::ClosePicker));
    }

    if emitted_action.is_some() {
        return emitted_action;
    }

    // Outside-click dismissal (clicking outside both popover and toolbar anchor closes cleanly).
    if !just_opened && state.picker_rect.w > 0.0 {
        let outside = input_pointer.is_some_and(|(mx, my)| {
            !state.picker_rect.contains(mx, my) && !anchor.contains(mx, my)
        });
        if input_pressed && outside {
            state.outside_pressed = !input_released;
            state.close_picker();
            return Some(FocusUiAction::ClosePicker);
        } else if input_released && state.outside_pressed {
            state.outside_pressed = false;
            if outside {
                state.close_picker();
                return Some(FocusUiAction::ClosePicker);
            }
        } else if !input_down {
            state.outside_pressed = false;
        }
    }

    None
}

struct FocusPickerRow {
    target: FocusTarget,
    depth: usize,
    title: String,
    subtitle: Option<String>,
    trailing_badge: Option<String>,
    icon: IconName,
    accent_is_folder: bool,
    status_color: Option<Color>,
    aria_label: String,
}

fn build_focus_picker_rows(
    active_folders: &[Folder],
    active_projects: &[ProjectSummary],
    folder_by_id: &HashMap<Uuid, &Folder>,
    project_by_id: &HashMap<Uuid, &ProjectSummary>,
    query_lower: &str,
) -> Vec<FocusPickerRow> {
    let empty_collapsed = HashSet::new();
    let flat = flatten_project_outline(active_folders, active_projects, &empty_collapsed);
    let mut rows = Vec::with_capacity(flat.len());

    for outline_row in flat {
        match outline_row.kind {
            ProjectOutlineRowKind::Folder {
                folder_id,
                project_count,
                ..
            } => {
                let Some(folder) = folder_by_id.get(&folder_id) else {
                    continue;
                };
                let breadcrumb = folder_breadcrumb_path(active_folders, folder.parent_folder_id);
                let subtitle = (!breadcrumb.is_empty()).then(|| breadcrumb.join(" / "));
                if !query_lower.is_empty()
                    && !folder.title.to_lowercase().contains(query_lower)
                    && !subtitle
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(query_lower))
                {
                    continue;
                }
                rows.push(FocusPickerRow {
                    target: FocusTarget::Folder(folder_id),
                    depth: if query_lower.is_empty() {
                        outline_row.depth
                    } else {
                        0
                    },
                    title: folder.title.clone(),
                    subtitle: if query_lower.is_empty() {
                        None
                    } else {
                        subtitle
                    },
                    trailing_badge: Some(format!("{project_count} 项")),
                    icon: IconName::Folder,
                    accent_is_folder: true,
                    status_color: None,
                    aria_label: format!("聚焦文件夹：{}", folder.title),
                });
            }
            ProjectOutlineRowKind::Project { project_id } => {
                let Some(summary) = project_by_id.get(&project_id) else {
                    continue;
                };
                let project = &summary.project;
                let breadcrumb = folder_breadcrumb_path(active_folders, project.folder_id);
                let subtitle = (!breadcrumb.is_empty()).then(|| breadcrumb.join(" / "));
                if !query_lower.is_empty()
                    && !project.title.to_lowercase().contains(query_lower)
                    && !subtitle
                        .as_deref()
                        .is_some_and(|s| s.to_lowercase().contains(query_lower))
                {
                    continue;
                }
                let badge = (project.status != ProjectStatus::Active)
                    .then(|| project_status_label(project.status).to_string());
                rows.push(FocusPickerRow {
                    target: FocusTarget::Project(project_id),
                    depth: if query_lower.is_empty() {
                        outline_row.depth
                    } else {
                        0
                    },
                    title: project.title.clone(),
                    subtitle: if query_lower.is_empty() {
                        None
                    } else {
                        subtitle
                    },
                    trailing_badge: badge,
                    icon: project_status_icon(project.status),
                    accent_is_folder: false,
                    status_color: Some(if project.status == ProjectStatus::Active {
                        COLOR_PROJECTS
                    } else {
                        Color::hex(0x9CA3AF)
                    }),
                    aria_label: format!("聚焦项目：{}", project.title),
                });
            }
        }
    }

    rows
}

fn render_focus_picker_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    row: &FocusPickerRow,
    directly_checked: bool,
    inherited_checked: bool,
) -> bool {
    let title = row.title.clone();
    let subtitle = row.subtitle.clone();
    let badge = row.trailing_badge.clone();
    let depth = row.depth.min(5);
    let icon = row.icon;
    let accent = if row.accent_is_folder {
        if palette.is_dark {
            COLOR_FOLDER_DARK
        } else {
            COLOR_FOLDER_LIGHT
        }
    } else {
        row.status_color.unwrap_or(COLOR_PROJECTS)
    };
    let palette = *palette;

    let aria_val = if directly_checked {
        "已聚焦"
    } else if inherited_checked {
        "由上级文件夹聚焦"
    } else {
        "未聚焦"
    };

    let resp = focusable_button_canvas(
        ui,
        Sizing::FILL,
        PICKER_ROW_HEIGHT,
        &[Key::Space, Key::Enter],
    )
    .aria_role(Role::CheckBox)
    .aria_label(&row.aria_label)
    .aria_value(aria_val)
    .rounded(6)
    .paint(move |p| {
        let (raw_w, raw_h) = p.size();
        let w = if raw_w > 1.0 { raw_w } else { 300.0 };
        let h = if raw_h > 1.0 {
            raw_h
        } else {
            PICKER_ROW_HEIGHT
        };
        let hovered = p.response().hovered();
        let pressed = p.response().pressed();

        if directly_checked {
            let bg = if pressed {
                palette
                    .outline_selected_bg
                    .mix(palette.toolbar_active_fg, 0.16)
            } else if hovered {
                palette
                    .outline_selected_bg
                    .mix(palette.toolbar_active_fg, 0.08)
            } else {
                palette.outline_selected_bg
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);
        } else if inherited_checked {
            let bg = if hovered {
                palette.outline_selected_bg.alpha(0.75)
            } else {
                palette.outline_selected_bg.alpha(0.45)
            };
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, bg);
        } else if pressed {
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, palette.toolbar_pressed);
        } else if hovered {
            p.rounded(Rect::new(0.0, 0.0, w, h), 6.0, palette.outline_hover);
        }

        let indent_x = 8.0 + (depth as f32) * 14.0;
        let box_size = 14.0;
        let box_y = ((h - box_size) * 0.5).round();

        // Checkbox indicator
        if directly_checked {
            p.rounded(
                Rect::new(indent_x, box_y, box_size, box_size),
                3.5,
                palette.toolbar_active_fg,
            );
            p.icon(
                IconName::Check,
                Rect::new(indent_x + 2.0, box_y + 2.0, 10.0, 10.0),
                Color::hex(0xFFFFFF),
            );
        } else if inherited_checked {
            p.rounded(
                Rect::new(indent_x, box_y, box_size, box_size),
                3.5,
                palette.toolbar_active_fg.alpha(0.32),
            );
            p.icon(
                IconName::Check,
                Rect::new(indent_x + 2.0, box_y + 2.0, 10.0, 10.0),
                palette.toolbar_active_fg,
            );
        } else {
            p.rounded(
                Rect::new(indent_x, box_y, box_size, box_size),
                3.5,
                palette.inspector_border,
            );
            p.rounded(
                Rect::new(indent_x + 1.1, box_y + 1.1, box_size - 2.2, box_size - 2.2),
                2.5,
                palette.inspector_card_bg,
            );
        }

        // Folder / Project semantic icon
        let icon_x = indent_x + box_size + 7.0;
        let icon_y = ((h - 13.0) * 0.5).round();
        p.icon(icon, Rect::new(icon_x, icon_y, 13.0, 13.0), accent);

        // Trailing badge (e.g. `3 项` for folder, or non-active project status)
        let mut right_edge = (w - 8.0).max(icon_x + 24.0);
        if let Some(ref b) = badge {
            let bf = Font::ui(10.0).weight(FontWeight::MEDIUM);
            let bw = p.measure(bf, b);
            let pill_w = bw + 10.0;
            let pill_h = 17.0;
            if right_edge - pill_w >= icon_x + 36.0 {
                let bx = right_edge - pill_w;
                let by = ((h - pill_h) * 0.5).round();
                p.rounded(
                    Rect::new(bx, by, pill_w, pill_h),
                    pill_h * 0.5,
                    palette.outline_badge_bg,
                );
                p.text(bf, (bx + 5.0, by + 2.5), b, palette.text_secondary);
                right_edge = bx - 6.0;
            }
        }

        let text_x = icon_x + 18.0;
        let avail_w = (right_edge - text_x).max(16.0);
        let font = if directly_checked {
            Font::ui(12.0).weight(FontWeight::SEMIBOLD)
        } else {
            Font::ui(12.0)
        };
        let display_text = match &subtitle {
            Some(bc) => format!("{title} · {bc}"),
            None => title.clone(),
        };
        let shown = fit_text_with_ellipsis(p, font, &display_text, avail_w);
        p.text(
            font,
            (text_x, ((h - 14.0) * 0.5).round()),
            &shown,
            palette.text_primary,
        );
    });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

// ---------------------------------------------------------------------------
// 6. Main-Stage Top Focus Banner (`render_focus_banner`)
// ---------------------------------------------------------------------------

/// Renders the prominent main-stage Focus banner (`🎯 正在聚焦：<名称>（共 N 个项目）`) when
/// `state.is_active()`, deriving Fovea's [`Palette`] from the active CPUI [`cpui::Theme`].
///
/// Returns `None` immediately without declaring any nodes when Focus mode is inactive.
pub fn render_focus_banner(
    ui: &mut Ui<'_>,
    state: &mut FocusState,
    folders: &[Folder],
    projects: &[ProjectSummary],
) -> Option<FocusUiAction> {
    if !state.is_active() {
        state.banner_rect = Rect::default();
        return None;
    }
    let palette = Palette::from_theme(&ui.theme());
    render_focus_banner_with_palette(ui, &palette, state, folders, projects)
}

/// Renders the main-stage Focus banner reusing an already-resolved [`Palette`].
pub fn render_focus_banner_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    state: &mut FocusState,
    folders: &[Folder],
    projects: &[ProjectSummary],
) -> Option<FocusUiAction> {
    if !state.is_active() {
        state.banner_rect = Rect::default();
        return None;
    }

    let summary = state.summary_label(folders, projects);
    let project_count = state.focused_project_count();
    let headline = format!("正在聚焦：{summary}（共 {project_count} 个项目）");

    let accent = palette.toolbar_active_fg;
    let banner_bg = if palette.is_dark {
        palette.toolbar_active_bg.mix(palette.stage_bg, 0.25)
    } else {
        palette.toolbar_active_bg.mix(palette.stage_bg, 0.30)
    };
    let banner_border = accent.alpha(if palette.is_dark { 0.42 } else { 0.34 });

    let mut action: Option<FocusUiAction> = None;

    let (_, banner_resp) = ui.column().w_fill().children_with_response(|ui| {
        ui.row()
            .w_fill()
            .h(FOCUS_BANNER_HEIGHT - 1.0)
            .bg(banner_bg)
            .items_center()
            .children(|ui| {
                // Left signature 3px accent bar
                ui.container(
                    Style::default()
                        .w(3)
                        .h(FOCUS_BANNER_HEIGHT - 1.0)
                        .bg(accent),
                );

                ui.row()
                    .w_fill()
                    .px(12)
                    .gap(8)
                    .items_center()
                    .children(|ui| {
                        // Custom crisp target/bullseye icon
                        ui.canvas(18.0, 18.0).paint(move |p| {
                            paint_focus_target_icon(p, (9.0, 9.0), 7.2, accent, true);
                        });

                        // Truncating summary headline (safe on 840px @ 150% DPI)
                        ui.text(&headline)
                            .text_size(12)
                            .font_semibold()
                            .text_color(if palette.is_dark {
                                palette.text_primary
                            } else {
                                palette.toolbar_active_fg.mix(palette.text_primary, 0.35)
                            })
                            .w_fill()
                            .truncate();

                        // Right-side controls: [更改范围] and [退出聚焦]
                        if banner_pill_button(
                            ui,
                            palette,
                            "更改范围",
                            "更改聚焦范围",
                            "打开聚焦范围选择器调整当前聚焦目标",
                            false,
                        ) {
                            action = Some(FocusUiAction::OpenPicker);
                        }

                        if banner_pill_button(
                            ui,
                            palette,
                            "退出聚焦",
                            "退出聚焦",
                            "退出聚焦模式并恢复全局视图",
                            true,
                        ) {
                            action = Some(FocusUiAction::ExitFocus);
                        }
                    });
            });

        // Crisp 1px bottom hairline divider separating banner from stage content.
        ui.container(Style::default().w_fill().h(1).bg(banner_border));
    });

    state.banner_rect = banner_resp.rect();
    action
}

fn banner_pill_button(
    ui: &mut Ui<'_>,
    palette: &Palette,
    label: &str,
    aria_label: &str,
    tooltip: &str,
    emphasized: bool,
) -> bool {
    const H: f32 = 24.0;
    let w = (estimate_text_width(label, 11.5) + 18.0).clamp(62.0, 110.0);
    let label_owned = label.to_string();
    let palette = *palette;

    let resp = focusable_button_canvas(ui, w, H, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .rounded(6)
        .paint(move |p| {
            let (raw_w, raw_h) = p.size();
            let cw = if raw_w > 1.0 { raw_w } else { w };
            let ch = if raw_h > 1.0 { raw_h } else { H };
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            if emphasized {
                let base = palette.toolbar_active_fg;
                let fill = if pressed {
                    base.mix(Color::hex(0x000000), 0.16)
                } else if hovered {
                    base.mix(Color::hex(0xFFFFFF), 0.10)
                } else {
                    base
                };
                p.rounded(Rect::new(0.0, 0.0, cw, ch), 6.0, fill);
                let font = Font::ui(11.5).weight(FontWeight::MEDIUM);
                let tw = p.measure(font, &label_owned);
                p.text(
                    font,
                    (((cw - tw) * 0.5).max(3.0), ((ch - 13.5) * 0.5).max(1.0)),
                    &label_owned,
                    Color::hex(0xFFFFFF),
                );
            } else {
                let border =
                    palette
                        .toolbar_active_fg
                        .alpha(if palette.is_dark { 0.50 } else { 0.38 });
                let base_bg =
                    palette
                        .inspector_card_bg
                        .alpha(if palette.is_dark { 0.70 } else { 0.85 });
                let fill = if pressed {
                    base_bg.mix(palette.toolbar_active_fg, 0.18)
                } else if hovered {
                    base_bg.mix(palette.toolbar_active_fg, 0.09)
                } else {
                    base_bg
                };
                p.rounded(Rect::new(0.0, 0.0, cw, ch), 6.0, border);
                p.rounded(
                    Rect::new(1.0, 1.0, (cw - 2.0).max(0.0), (ch - 2.0).max(0.0)),
                    5.0,
                    fill,
                );
                let font = Font::ui(11.5).weight(FontWeight::MEDIUM);
                let tw = p.measure(font, &label_owned);
                p.text(
                    font,
                    (((cw - tw) * 0.5).max(3.0), ((ch - 13.5) * 0.5).max(1.0)),
                    &label_owned,
                    palette.toolbar_active_fg,
                );
            }
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, tooltip);
    canvas_activated(ui, &resp, false)
}

// ---------------------------------------------------------------------------
// 7. Painted Target Icon & Text Helpers
// ---------------------------------------------------------------------------

/// Paints a crisp concentric bullseye/target Focus icon matching OmniFocus Pro's Focus glyph.
fn paint_focus_target_icon(
    p: &mut Painter<'_>,
    center: (f32, f32),
    outer_r: f32,
    color: Color,
    filled_center: bool,
) {
    let (cx, cy) = center;
    p.circle((cx, cy), outer_r, 1.45, color);
    p.circle((cx, cy), outer_r * 0.56, 1.2, color.alpha(0.85));
    let dot_r = (outer_r * 0.24).max(1.4);
    if filled_center {
        p.rounded(
            Rect::new(cx - dot_r, cy - dot_r, dot_r * 2.0, dot_r * 2.0),
            dot_r,
            color,
        );
    } else {
        p.circle((cx, cy), dot_r, 1.1, color);
    }
}

fn is_escape_pressed(input: &Input) -> bool {
    input.keys.contains(&Key::Escape)
        || input
            .shortcuts
            .iter()
            .any(|s| s.key == KeyCode::Named(Key::Escape))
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

fn fit_text_with_ellipsis(p: &Painter<'_>, font: Font, text: &str, max_width: f32) -> String {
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
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    use chrono::{TimeZone, Utc};
    use cpui::accesskit::Role;
    use cpui::{App, Context, Key, Offscreen, Rect, Theme, Ui};
    use fovea_core::{Folder, Project, ProjectStatus, ProjectSummary, ProjectType, UtcTimestamp};
    use uuid::Uuid;

    use super::{
        FOCUS_BANNER_HEIGHT, FOCUS_PICKER_VIEWPORT_MARGIN, FocusRenderContext, FocusScope,
        FocusState, FocusTarget, FocusUiAction, render_focus_banner, render_focus_picker_popover,
        resolve_focused_project_ids, toolbar_focus_button_response,
    };
    use crate::theme::{Palette, fovea_dark_theme, fovea_light_theme};

    fn ts() -> UtcTimestamp {
        UtcTimestamp::from_datetime(Utc.with_ymd_and_hms(2026, 12, 8, 9, 0, 0).unwrap()).unwrap()
    }

    fn make_folder(id: Uuid, title: &str, parent_folder_id: Option<Uuid>) -> Folder {
        let now = ts();
        Folder {
            id,
            title: title.to_string(),
            parent_folder_id,
            sort_key: "a0".to_string(),
            created_at: now.clone(),
            modified_at: now,
            deleted_at: None,
        }
    }

    fn make_project(
        id: Uuid,
        title: &str,
        folder_id: Option<Uuid>,
        status: ProjectStatus,
    ) -> ProjectSummary {
        let now = ts();
        ProjectSummary {
            project: Project {
                id,
                title: title.to_string(),
                note: None,
                folder_id,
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
            remaining_task_count: 4,
            due_soon_days: 2,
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

    struct FocusHarness {
        state: FocusState,
        folders: Vec<Folder>,
        projects: Vec<ProjectSummary>,
        current_selection: Option<FocusTarget>,
        actions: Vec<FocusUiAction>,
        anchor_rect: Rect,
    }

    impl FocusHarness {
        fn new(
            folders: Vec<Folder>,
            projects: Vec<ProjectSummary>,
            current_selection: Option<FocusTarget>,
        ) -> Self {
            Self {
                state: FocusState::new(),
                folders,
                projects,
                current_selection,
                actions: Vec::new(),
                anchor_rect: Rect::default(),
            }
        }
    }

    impl App for FocusHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let palette = Palette::from_theme(&ui.theme());
            let mut open_picker_from_banner = false;
            let mut exit_from_banner = false;

            ui.column().w_fill().h_fill().children(|ui| {
                // Simulated top toolbar with Focus button
                ui.row()
                    .w_fill()
                    .h(52)
                    .px(16)
                    .bg(palette.toolbar_bg)
                    .items_center()
                    .children(|ui| {
                        ui.spacer();
                        let btn = toolbar_focus_button_response(
                            ui,
                            &palette,
                            self.state.is_active(),
                            "切换全局聚焦范围",
                        );
                        self.anchor_rect = btn.rect();
                        if btn.clicked() {
                            self.state.toggle_picker();
                        }
                        ui.spacer();
                    });

                // Main-stage top Focus banner
                if let Some(banner_action) =
                    render_focus_banner(ui, &mut self.state, &self.folders, &self.projects)
                {
                    match &banner_action {
                        FocusUiAction::OpenPicker => open_picker_from_banner = true,
                        FocusUiAction::ExitFocus => exit_from_banner = true,
                        _ => {}
                    }
                    self.actions.push(banner_action);
                }
            });

            if open_picker_from_banner {
                self.state.open_picker();
            }
            if exit_from_banner {
                self.state.clear();
            }

            let ctx =
                FocusRenderContext::new(&self.folders, &self.projects, self.current_selection);
            if let Some(picker_action) =
                render_focus_picker_popover(ui, &mut self.state, &ctx, self.anchor_rect)
            {
                self.actions.push(picker_action);
            }
        }
    }

    // -----------------------------------------------------------------------
    // Pure Model, Recursive Resolution & Cycle-Protection Unit Tests
    // -----------------------------------------------------------------------

    #[test]
    fn unit_recursive_folder_expansion_across_multiple_nested_levels() {
        let f_work = Uuid::new_v4();
        let f_eng = Uuid::new_v4();
        let f_q4 = Uuid::new_v4();
        let f_personal = Uuid::new_v4();

        let p_work_direct = Uuid::new_v4();
        let p_eng = Uuid::new_v4();
        let p_q4 = Uuid::new_v4();
        let p_personal = Uuid::new_v4();
        let p_root = Uuid::new_v4();

        let folders = vec![
            make_folder(f_work, "工作", None),
            make_folder(f_eng, "研发部", Some(f_work)),
            make_folder(f_q4, "Q4 冲刺", Some(f_eng)),
            make_folder(f_personal, "个人", None),
        ];
        let projects = vec![
            make_project(
                p_work_direct,
                "年度规划",
                Some(f_work),
                ProjectStatus::Active,
            ),
            make_project(p_eng, "架构升级", Some(f_eng), ProjectStatus::Active),
            make_project(p_q4, "客户端发布", Some(f_q4), ProjectStatus::Active),
            make_project(
                p_personal,
                "健身计划",
                Some(f_personal),
                ProjectStatus::Active,
            ),
            make_project(p_root, "根级杂项", None, ProjectStatus::Active),
        ];

        let resolved =
            resolve_focused_project_ids(&[FocusTarget::Folder(f_work)], &folders, &projects);
        assert_eq!(
            resolved,
            HashSet::from([p_work_direct, p_eng, p_q4]),
            "focusing top folder must recursively include all projects in nested subfolders"
        );

        let sub_resolved =
            resolve_focused_project_ids(&[FocusTarget::Folder(f_q4)], &folders, &projects);
        assert_eq!(sub_resolved, HashSet::from([p_q4]));
    }

    #[test]
    fn unit_cycle_protection_and_soft_deleted_exclusion() {
        let f_self = Uuid::new_v4();
        let f_a = Uuid::new_v4();
        let f_b = Uuid::new_v4();
        let f_c = Uuid::new_v4();
        let f_deleted = Uuid::new_v4();

        let p_self = Uuid::new_v4();
        let p_a = Uuid::new_v4();
        let p_c = Uuid::new_v4();
        let p_deleted_proj = Uuid::new_v4();
        let p_in_deleted_folder = Uuid::new_v4();

        let mut deleted_folder = make_folder(f_deleted, "已删文件夹", Some(f_a));
        deleted_folder.deleted_at = Some(ts());

        // Deliberate self-loop (`f_self -> f_self`) and 3-cycle (`f_a -> f_b -> f_c -> f_a`).
        let folders = vec![
            make_folder(f_self, "自环目录", Some(f_self)),
            make_folder(f_a, "环节点A", Some(f_c)),
            make_folder(f_b, "环节点B", Some(f_a)),
            make_folder(f_c, "环节点C", Some(f_b)),
            deleted_folder,
        ];

        let mut deleted_proj =
            make_project(p_deleted_proj, "已删项目", Some(f_a), ProjectStatus::Active);
        deleted_proj.project.deleted_at = Some(ts());

        let projects = vec![
            make_project(p_self, "自环内项目", Some(f_self), ProjectStatus::Active),
            make_project(p_a, "A内项目", Some(f_a), ProjectStatus::Active),
            make_project(p_c, "C内项目", Some(f_c), ProjectStatus::Active),
            deleted_proj,
            make_project(
                p_in_deleted_folder,
                "已删文件夹下的项目",
                Some(f_deleted),
                ProjectStatus::Active,
            ),
        ];

        let resolved = resolve_focused_project_ids(
            &[FocusTarget::Folder(f_self), FocusTarget::Folder(f_a)],
            &folders,
            &projects,
        );
        assert_eq!(
            resolved,
            HashSet::from([p_self, p_a, p_c]),
            "cycle-safe resolution must terminate cleanly and ignore soft-deleted entities"
        );
    }

    #[test]
    fn unit_predicates_project_folder_ancestors_and_inbox_task_exclusion() {
        let f_work = Uuid::new_v4();
        let f_q4 = Uuid::new_v4();
        let f_empty_sub = Uuid::new_v4();
        let f_other = Uuid::new_v4();

        let p_q4 = Uuid::new_v4();
        let p_other = Uuid::new_v4();

        let folders = vec![
            make_folder(f_work, "工作", None),
            make_folder(f_q4, "Q4 冲刺", Some(f_work)),
            make_folder(f_empty_sub, "空子目录", Some(f_q4)),
            make_folder(f_other, "生活", None),
        ];
        let projects = vec![
            make_project(p_q4, "桌面端优化", Some(f_q4), ProjectStatus::Active),
            make_project(p_other, "周末采买", Some(f_other), ProjectStatus::Active),
        ];

        // 1. Inactive scope allows everything, including Inbox tasks (`None`).
        let inactive = FocusScope::empty();
        assert!(!inactive.is_active());
        assert!(inactive.allows_project(p_q4));
        assert!(inactive.allows_project(p_other));
        assert!(inactive.allows_folder(f_other, &folders, &projects));
        assert!(inactive.allows_task_project(None));
        assert!(inactive.allows_task_project(Some(p_other)));
        assert_eq!(inactive.summary_label(&folders, &projects), "");

        // 2. Focusing `f_q4` keeps ancestor `f_work`, self `f_q4`, and descendant `f_empty_sub`,
        //    hides unrelated `f_other`, allows `p_q4`, rejects `p_other` & Inbox `None`.
        let scope_folder = FocusScope::folder(f_q4, &folders, &projects);
        assert!(scope_folder.is_active());
        assert!(scope_folder.allows_project(p_q4));
        assert!(!scope_folder.allows_project(p_other));
        assert!(scope_folder.allows_folder(f_work, &folders, &projects));
        assert!(scope_folder.allows_folder(f_q4, &folders, &projects));
        assert!(scope_folder.allows_folder(f_empty_sub, &folders, &projects));
        assert!(!scope_folder.allows_folder(f_other, &folders, &projects));
        assert!(scope_folder.allows_task_project(Some(p_q4)));
        assert!(!scope_folder.allows_task_project(Some(p_other)));
        assert!(!scope_folder.allows_task_project(None));

        // 3. Focusing single project `p_q4` keeps ancestor chain `f_work` & `f_q4`, hides `f_empty_sub`.
        let scope_proj = FocusScope::project(p_q4, &folders, &projects);
        assert!(scope_proj.allows_folder(f_work, &folders, &projects));
        assert!(scope_proj.allows_folder(f_q4, &folders, &projects));
        assert!(!scope_proj.allows_folder(f_empty_sub, &folders, &projects));
        assert!(!scope_proj.allows_folder(f_other, &folders, &projects));
        assert!(!scope_proj.allows_task_project(None));
    }

    #[test]
    fn unit_summary_label_single_and_multi_target_formatting() {
        let f_work = Uuid::new_v4();
        let f_q4 = Uuid::new_v4();
        let p_release = Uuid::new_v4();

        let folders = vec![
            make_folder(f_work, "工作", None),
            make_folder(f_q4, "Q4 冲刺", Some(f_work)),
        ];
        let projects = vec![make_project(
            p_release,
            "桌面端发布",
            Some(f_q4),
            ProjectStatus::Active,
        )];

        let one_folder = FocusScope::folder(f_work, &folders, &projects);
        assert_eq!(one_folder.summary_label(&folders, &projects), "工作");

        let one_sub = FocusScope::folder(f_q4, &folders, &projects);
        assert_eq!(one_sub.summary_label(&folders, &projects), "Q4 冲刺");

        let one_proj = FocusScope::project(p_release, &folders, &projects);
        assert_eq!(one_proj.summary_label(&folders, &projects), "桌面端发布");

        let multi = FocusScope::from_targets(
            [FocusTarget::Folder(f_work), FocusTarget::Project(p_release)],
            &folders,
            &projects,
        );
        assert_eq!(multi.summary_label(&folders, &projects), "工作 等 2 项");
    }

    // -----------------------------------------------------------------------
    // CPUI Offscreen Tests
    // -----------------------------------------------------------------------

    #[test]
    fn offscreen_focus_picker_search_toggle_current_selection_and_banner_exit() {
        let f_work = Uuid::new_v4();
        let f_personal = Uuid::new_v4();
        let p_app = Uuid::new_v4();
        let p_gym = Uuid::new_v4();

        let folders = vec![
            make_folder(f_work, "工作", None),
            make_folder(f_personal, "个人", None),
        ];
        let projects = vec![
            make_project(p_app, "Fovea 客户端", Some(f_work), ProjectStatus::Active),
            make_project(p_gym, "每周跑步", Some(f_personal), ProjectStatus::Active),
        ];

        let mut target = Offscreen::new(980.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut app = FocusHarness::new(folders, projects, Some(FocusTarget::Project(p_app)));

        let mut t = Instant::now();
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.is_active());
        assert_eq!(app.state.banner_rect().h, 0.0);

        // 1. Click top toolbar `聚焦` button to open the Focus picker popover.
        t += Duration::from_millis(40);
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "聚焦", t);
        assert!(app.state.picker_open);
        assert!(find_node_bounds(&ctx, Role::CheckBox, "聚焦文件夹：工作").is_some());
        assert!(find_node_bounds(&ctx, Role::CheckBox, "聚焦项目：每周跑步").is_some());

        // 2. Search filters down to matching entries ("工作").
        app.state.search_query = "工作".to_string();
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(find_node_bounds(&ctx, Role::CheckBox, "聚焦文件夹：工作").is_some());
        assert!(find_node_bounds(&ctx, Role::CheckBox, "聚焦项目：每周跑步").is_none());

        // 3. Toggle folder "工作" -> activates Focus mode covering `p_app` and renders banner.
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::CheckBox,
            "聚焦文件夹：工作",
            t,
        );
        assert!(app.state.is_active());
        assert_eq!(app.state.targets(), &[FocusTarget::Folder(f_work)]);
        assert!(app.state.allows_project(p_app));
        assert!(!app.state.allows_project(p_gym));
        assert_eq!(app.state.banner_rect().h, FOCUS_BANNER_HEIGHT);

        // 4. Click one-click「聚焦当前所选」-> switches focus directly to `p_app` and closes picker.
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "聚焦当前所选",
            t,
        );
        assert!(!app.state.picker_open);
        assert_eq!(app.state.targets(), &[FocusTarget::Project(p_app)]);

        // 5. Click banner「更改范围」reopens picker; press Escape closes picker.
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "更改聚焦范围",
            t,
        );
        assert!(app.state.picker_open);

        ctx.input.push_key(Key::Escape);
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.state.picker_open);

        // 6. Click banner「退出聚焦」clears Focus mode and hides banner.
        t += Duration::from_millis(40);
        click_node(&mut ctx, &mut target, &mut app, Role::Button, "退出聚焦", t);
        assert!(!app.state.is_active());
        assert!(app.state.allows_task_project(None));
        assert_eq!(app.state.banner_rect().h, 0.0);
        assert_eq!(app.actions.last(), Some(&FocusUiAction::ExitFocus));
    }

    #[test]
    fn offscreen_picker_outside_click_dismisses_and_preserves_scope() {
        let f_work = Uuid::new_v4();
        let p_app = Uuid::new_v4();
        let folders = vec![make_folder(f_work, "工作", None)];
        let projects = vec![make_project(
            p_app,
            "架构演进",
            Some(f_work),
            ProjectStatus::Active,
        )];

        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_dark_theme());
        let mut app = FocusHarness::new(folders.clone(), projects.clone(), None);

        app.state.focus_folder(f_work, &folders, &projects);
        app.state.open_picker();
        let mut t = Instant::now();
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);
        assert!(app.state.picker_open);

        // Click bottom-left corner far outside picker popover and toolbar anchor.
        let outside = (24.0, 600.0);
        assert!(!app.state.picker_rect().contains(outside.0, outside.1));
        t += Duration::from_millis(40);
        click_point(&mut ctx, &mut target, &mut app, outside, t);

        assert!(!app.state.picker_open);
        assert!(
            app.state.is_active(),
            "dismissing picker via outside click must keep the active focus scope intact"
        );
        assert_eq!(app.actions.last(), Some(&FocusUiAction::ClosePicker));
    }

    #[test]
    fn offscreen_light_dark_150_dpi_and_30_idle_frames_zero_repaint() {
        let f_root = Uuid::new_v4();
        let f_sub = Uuid::new_v4();
        let p_long = Uuid::new_v4();
        let folders = vec![
            make_folder(f_root, "企业级桌面端核心研发与持续交付事业部", None),
            make_folder(f_sub, "2026 第四季度原生渲染体验升级专项", Some(f_root)),
        ];
        let projects = vec![make_project(
            p_long,
            "超长项目标题验证浅深主题与150%高DPI横幅及聚焦选择弹层防溢出布局",
            Some(f_sub),
            ProjectStatus::Active,
        )];

        // 1. Light/Dark + 100%/150% DPI viewport clamping & banner geometry invariants.
        let cases = [
            ("light-100", fovea_light_theme(), 1120.0, 740.0, 1.0),
            ("dark-100", fovea_dark_theme(), 840.0, 560.0, 1.0),
            ("light-150", fovea_light_theme(), 840.0, 560.0, 1.5),
            ("dark-150", fovea_dark_theme(), 1120.0, 740.0, 1.5),
        ];

        for (label, theme, vw, vh, scale) in cases {
            let mut target = Offscreen::new(vw, vh, scale).expect("offscreen");
            let mut ctx = new_headless_context(theme);
            let mut app = FocusHarness::new(
                folders.clone(),
                projects.clone(),
                Some(FocusTarget::Project(p_long)),
            );
            app.state.focus_folder(f_root, &folders, &projects);
            app.state.open_picker();

            let _ = ctx.frame(&mut target, &mut app);
            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn, "{label}: expected drawn frame");

            let banner = app.state.banner_rect();
            assert!(
                banner.w > 200.0
                    && (banner.h - FOCUS_BANNER_HEIGHT).abs() <= 1.0
                    && banner.right() <= vw + 1.0,
                "{label}: Focus banner {banner:?} exceeded viewport width {vw}"
            );

            let exit_bounds = find_node_bounds(&ctx, Role::Button, "退出聚焦")
                .unwrap_or_else(|| panic!("{label}: missing banner 退出聚焦 button"));
            assert!(
                exit_bounds.x1 <= f64::from(vw) + 1.0,
                "{label}: banner 退出聚焦 button overflowed right edge: {exit_bounds:?}"
            );

            let picker = app.state.picker_rect();
            assert!(
                picker.x >= FOCUS_PICKER_VIEWPORT_MARGIN - 1.0
                    && picker.y >= FOCUS_PICKER_VIEWPORT_MARGIN - 1.0
                    && picker.right() <= vw - FOCUS_PICKER_VIEWPORT_MARGIN + 1.0
                    && picker.bottom() <= vh - FOCUS_PICKER_VIEWPORT_MARGIN + 1.0,
                "{label}: Focus picker {picker:?} overflowed viewport ({vw}x{vh})"
            );
        }

        // 2. Real animated theme: 30 consecutive idle frames maintain `repaint == false`
        //    when inactive, active banner only, and active banner + open picker.
        let mut target = Offscreen::new(960.0, 640.0, 1.5).expect("offscreen");
        let mut ctx = Context::new(fovea_dark_theme());
        let mut app = FocusHarness::new(
            folders.clone(),
            projects.clone(),
            Some(FocusTarget::Folder(f_sub)),
        );
        let mut now = Instant::now();

        let assert_30_idle = |label: &str,
                              ctx: &mut Context,
                              target: &mut Offscreen,
                              app: &mut FocusHarness,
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

        assert_30_idle("inactive", &mut ctx, &mut target, &mut app, &mut now);

        app.state.focus_folder(f_root, &folders, &projects);
        assert_30_idle("active-banner", &mut ctx, &mut target, &mut app, &mut now);

        app.state.open_picker();
        assert_30_idle(
            "active-banner-and-picker",
            &mut ctx,
            &mut target,
            &mut app,
            &mut now,
        );
    }

    #[test]
    fn unit_multi_target_toggle_dedup_and_refresh_after_project_move() {
        let f_work = Uuid::new_v4();
        let f_life = Uuid::new_v4();
        let p_alpha = Uuid::new_v4();
        let p_beta = Uuid::new_v4();

        let folders = vec![
            make_folder(f_work, "工作", None),
            make_folder(f_life, "生活", None),
        ];
        let mut projects = vec![
            make_project(p_alpha, "核心项目", Some(f_work), ProjectStatus::Active),
            make_project(p_beta, "迁移项目", Some(f_life), ProjectStatus::Active),
        ];

        let mut state = FocusState::new();
        state.set_targets(
            [
                FocusTarget::Folder(f_work),
                FocusTarget::Folder(f_work),
                FocusTarget::Project(p_beta),
            ],
            &folders,
            &projects,
        );
        assert_eq!(
            state.targets(),
            &[FocusTarget::Folder(f_work), FocusTarget::Project(p_beta)]
        );
        assert_eq!(state.focused_project_count(), 2);

        // Toggle `p_beta` off -> only `f_work` remains.
        state.toggle_target(FocusTarget::Project(p_beta), &folders, &projects);
        assert_eq!(state.targets(), &[FocusTarget::Folder(f_work)]);
        assert!(!state.allows_project(p_beta));

        // Move `p_beta` into `f_work` and call `refresh` -> automatically enters focus set!
        projects[1].project.folder_id = Some(f_work);
        state.refresh(&folders, &projects);
        assert!(state.allows_project(p_beta));
        assert_eq!(state.focused_project_count(), 2);
    }

    #[test]
    fn unit_empty_focused_folder_and_missing_target_fallback_labels() {
        let f_parent = Uuid::new_v4();
        let f_empty = Uuid::new_v4();
        let p_unrelated = Uuid::new_v4();
        let missing_folder = Uuid::new_v4();
        let missing_project = Uuid::new_v4();

        let folders = vec![
            make_folder(f_parent, "归档大类", None),
            make_folder(f_empty, "空目录", Some(f_parent)),
        ];
        let projects = vec![make_project(
            p_unrelated,
            "其他项目",
            None,
            ProjectStatus::Active,
        )];

        let scope = FocusScope::folder(f_empty, &folders, &projects);
        assert!(scope.is_active());
        assert_eq!(scope.focused_project_count(), 0);
        assert!(!scope.allows_project(p_unrelated));
        assert!(!scope.allows_task_project(Some(p_unrelated)));
        assert!(!scope.allows_task_project(None));
        assert!(scope.allows_folder(f_empty, &folders, &projects));
        assert!(scope.allows_folder(f_parent, &folders, &projects));
        assert_eq!(scope.summary_label(&folders, &projects), "空目录");

        let deleted_folder_scope = FocusScope::folder(missing_folder, &folders, &projects);
        assert_eq!(
            deleted_folder_scope.summary_label(&folders, &projects),
            "已删文件夹"
        );
        let deleted_proj_scope = FocusScope::project(missing_project, &folders, &projects);
        assert_eq!(
            deleted_proj_scope.summary_label(&folders, &projects),
            "已删项目"
        );
    }

    #[test]
    fn offscreen_picker_multi_select_and_uncheck_last_target_exits_focus() {
        let f_work = Uuid::new_v4();
        let p_in_work = Uuid::new_v4();
        let p_root = Uuid::new_v4();

        let folders = vec![make_folder(f_work, "工作", None)];
        let projects = vec![
            make_project(p_in_work, "工作子项目", Some(f_work), ProjectStatus::Active),
            make_project(p_root, "独立项目", None, ProjectStatus::Active),
        ];

        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut app = FocusHarness::new(folders.clone(), projects.clone(), None);

        let mut t = Instant::now();
        app.state.open_picker();
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        // Check folder "工作" AND independent project "独立项目".
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::CheckBox,
            "聚焦文件夹：工作",
            t,
        );
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::CheckBox,
            "聚焦项目：独立项目",
            t,
        );
        assert_eq!(app.state.summary_label(&folders, &projects), "工作 等 2 项");
        assert_eq!(app.state.focused_project_count(), 2);

        // Uncheck both -> last uncheck emits ExitFocus and restores global scope.
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::CheckBox,
            "聚焦文件夹：工作",
            t,
        );
        assert!(app.state.is_active());
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::CheckBox,
            "聚焦项目：独立项目",
            t,
        );
        assert!(!app.state.is_active());
        assert_eq!(app.actions.last(), Some(&FocusUiAction::ExitFocus));
    }

    #[test]
    fn offscreen_picker_exit_button_and_done_button_flow() {
        let f_work = Uuid::new_v4();
        let p_app = Uuid::new_v4();
        let folders = vec![make_folder(f_work, "工作", None)];
        let projects = vec![make_project(
            p_app,
            "桌面客户端",
            Some(f_work),
            ProjectStatus::Active,
        )];

        let mut target = Offscreen::new(960.0, 640.0, 1.0).expect("offscreen");
        let mut ctx = new_headless_context(fovea_dark_theme());
        let mut app = FocusHarness::new(folders.clone(), projects.clone(), None);

        let mut t = Instant::now();
        app.state.focus_folder(f_work, &folders, &projects);
        app.state.open_picker();
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        // Clicking「完成」closes picker while preserving active Focus scope.
        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "完成聚焦选择",
            t,
        );
        assert!(!app.state.picker_open);
        assert!(app.state.is_active());

        // Reopen picker and click「弹层退出聚焦」-> clears Focus scope and closes picker.
        app.state.open_picker();
        t += Duration::from_millis(20);
        ctx.input.time = Some(t);
        let _ = ctx.frame(&mut target, &mut app);

        t += Duration::from_millis(40);
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "弹层退出聚焦",
            t,
        );
        assert!(!app.state.picker_open);
        assert!(!app.state.is_active());
        assert_eq!(app.actions.last(), Some(&FocusUiAction::ExitFocus));
    }
}
