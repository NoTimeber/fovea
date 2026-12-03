//! CPUI immediate-mode application state and OmniFocus 4-inspired desktop shell.
//!
//! All SQLite reads and writes happen strictly on initialization, explicit CRUD mutations,
//! view/filter/search transitions, or manual refresh. [`App::ui`] renders solely from cached
//! in-memory view models so every frame performs zero SQLite I/O.

use std::collections::HashSet;
use std::path::Path;

use chrono::{Datelike, Local, NaiveDateTime};
use cpui::{App, Color, CursorIcon, IconName, Key, Response, Style, Ui};
use fovea_core::{
    CoreResult, CreateFolderInput, CreateProjectInput, CreateTagInput, CreateTaskInput, Folder,
    ProjectStatus, ProjectSummary, Storage, TagStatus, TagSummary, TaskItemView,
    TaskLifecycleStatus, UpdateFolderInput, UpdateProjectInput, UpdateTagInput, WorkspaceCounts,
};
use uuid::Uuid;

use crate::error::AppResult;
use crate::outline::{
    ProjectOutlineRowKind, flatten_project_outline, flatten_tag_outline, folder_breadcrumb_path,
    folder_sibling_neighbors, format_core_error, project_sibling_neighbors,
    tag_ancestor_breadcrumb_path, tag_sibling_neighbors,
};
use crate::theme::{
    COLOR_PROJECTS, Palette, first_note_line, format_compact_schedule, is_task_overdue,
    project_status_icon, project_status_label, tag_status_label,
};
use crate::views::{AppCommand, BuiltInView};
use crate::widgets::{
    ICON_RAIL_WIDTH, TOP_TOOLBAR_HEIGHT, canvas_activated, chevron_toggle_button,
    completion_circle_button, flag_button, inherited_flag_chip, meta_inline_item,
    mini_solid_flag_indicator, note_indicator_icon, outline_icon_button, project_flag_button,
    rail_nav_item, stage_action_icon_button, toolbar_button, toolbar_history_control,
    toolbar_quick_entry_button,
};

/// Logical pixel width of CPUI's resizable divider handle (`HANDLE` in `cpui::ui::resizable`).
const DIVIDER_WIDTH: f32 = 5.0;

/// Default logical width of the secondary Projects/Tags outline sidebar on wide viewports.
const OUTLINE_DEFAULT_WIDTH: f32 = 232.0;

/// Compact logical width of the secondary outline sidebar at the 840px minimum desktop window.
const OUTLINE_COMPACT_WIDTH: f32 = 196.0;

/// Minimum logical width required to display the secondary outline sidebar without crowding
/// the central stage or right-hand inspector.
const OUTLINE_MIN_WIDTH: f32 = 176.0;

/// Minimum logical width of the central pure-white task stage.
const STAGE_MIN_WIDTH: f32 = 260.0;

/// Default logical width of the right-hand inspector panel.
const INSPECTOR_DEFAULT_WIDTH: f32 = 300.0;

/// Minimum logical width of the right-hand inspector panel (matches [`STAGE_MIN_WIDTH`]).
const INSPECTOR_MIN_WIDTH: f32 = 260.0;

/// Default title assigned when creating a task via `+ 新建动作` with an empty quick-capture draft.
const DEFAULT_NEW_ACTION_TITLE: &str = "新建动作";

/// All selectable project lifecycle statuses in display order.
const PROJECT_STATUSES: [ProjectStatus; 4] = [
    ProjectStatus::Active,
    ProjectStatus::OnHold,
    ProjectStatus::Completed,
    ProjectStatus::Dropped,
];

/// Active inline creation or rename operation inside the Projects/Tags secondary outline sidebar.
#[derive(Debug, Clone, PartialEq, Eq)]
enum OutlineEditorMode {
    CreateFolder { parent_folder_id: Option<Uuid> },
    CreateProject { folder_id: Option<Uuid> },
    RenameFolder { folder_id: Uuid },
    RenameProject { project_id: Uuid },
    CreateTag { parent_tag_id: Option<Uuid> },
    RenameTag { tag_id: Uuid },
}

/// In-memory draft state for the outline sidebar's inline creation/rename bar (zero SQLite I/O
/// while typing).
#[derive(Debug, Clone)]
struct OutlineEditorState {
    mode: OutlineEditorMode,
    draft: String,
}

/// Deferred row-level interaction emitted during task list rendering and executed right after
/// exiting the scroll closure.
enum TaskRowAction {
    Select(Uuid),
    ToggleComplete(Uuid),
    ToggleFlag(Uuid),
}

/// Deferred interaction emitted during Projects/Folders outline rendering.
enum ProjectOutlineAction {
    SelectFolder(Uuid),
    SelectProject(Uuid),
    ToggleFolderCollapsed(Uuid),
}

/// Deferred interaction emitted during Tags outline rendering.
enum TagOutlineAction {
    SelectTag(Uuid),
    ToggleTagCollapsed(Uuid),
}

/// Main CPUI application holding Fovea's in-process SQLite storage and cached view state.
pub struct FoveaApp {
    storage: Storage,
    active_view: BuiltInView,
    view_history: Vec<BuiltInView>,
    history_index: usize,
    include_closed: bool,
    search_query: String,
    last_synced_search_query: String,

    show_sidebar: bool,
    show_inspector: bool,
    inspector_width: f32,

    // Cached read models populated only on init, mutations, view/filter switches, or refresh.
    counts: WorkspaceCounts,
    journal_mode: String,
    tasks: Vec<TaskItemView>,
    folders: Vec<Folder>,
    projects: Vec<ProjectSummary>,
    tags: Vec<TagSummary>,
    collapsed_folder_ids: HashSet<Uuid>,
    collapsed_tag_ids: HashSet<Uuid>,
    selected_task_id: Option<Uuid>,
    selected_folder_id: Option<Uuid>,
    selected_project_id: Option<Uuid>,
    selected_tag_id: Option<Uuid>,

    // In-memory inline editor states (no SQLite I/O on keystrokes).
    outline_editor: Option<OutlineEditorState>,
    focus_outline_editor_requested: bool,
    editing_project_title: Option<Uuid>,
    project_title_draft: String,
    focus_project_title_requested: bool,
    editing_project_note: Option<Uuid>,
    project_note_draft: String,
    focus_project_note_requested: bool,

    quick_capture_draft: String,
    focus_quick_capture_requested: bool,
    focus_search_requested: bool,
    last_error: Option<String>,
}

impl FoveaApp {
    /// Opens a file-backed SQLite WAL database at `path` (creating parent directories if needed)
    /// and initializes [`FoveaApp`] with live workspace counts and cached Inbox tasks.
    ///
    /// Before opening or creating `path`, verifies that no orphaned `-wal` / `-shm` sidecars exist
    /// alongside a missing main database file.
    pub fn open(path: impl AsRef<Path>) -> AppResult<Self> {
        let path = path.as_ref();
        let _ = crate::probe_target_database_without_orphan_sidecars(path)?;
        let storage = Storage::open(path)?;
        Ok(Self::with_storage(storage)?)
    }

    /// Creates [`FoveaApp`] directly from an already-opened [`Storage`] handle.
    ///
    /// Intended for headless `cpui::Offscreen` tests using [`Storage::open_in_memory`].
    pub fn with_storage(storage: Storage) -> CoreResult<Self> {
        let counts = storage.get_workspace_counts()?;
        let journal_mode = storage.journal_mode()?.to_ascii_uppercase();
        let mut app = Self {
            storage,
            active_view: BuiltInView::Inbox,
            view_history: vec![BuiltInView::Inbox],
            history_index: 0,
            include_closed: false,
            search_query: String::new(),
            last_synced_search_query: String::new(),
            show_sidebar: true,
            show_inspector: true,
            inspector_width: INSPECTOR_DEFAULT_WIDTH,
            counts,
            journal_mode,
            tasks: Vec::new(),
            folders: Vec::new(),
            projects: Vec::new(),
            tags: Vec::new(),
            collapsed_folder_ids: HashSet::new(),
            collapsed_tag_ids: HashSet::new(),
            selected_task_id: None,
            selected_folder_id: None,
            selected_project_id: None,
            selected_tag_id: None,
            outline_editor: None,
            focus_outline_editor_requested: false,
            editing_project_title: None,
            project_title_draft: String::new(),
            focus_project_title_requested: false,
            editing_project_note: None,
            project_note_draft: String::new(),
            focus_project_note_requested: false,
            quick_capture_draft: String::new(),
            focus_quick_capture_requested: false,
            focus_search_requested: false,
            last_error: None,
        };
        app.load_current_view()?;
        Ok(app)
    }

    /// Returns the currently selected built-in navigation view.
    pub const fn active_view(&self) -> BuiltInView {
        self.active_view
    }

    /// Switches the active built-in navigation view, recording navigation history and reloading
    /// cached items from SQLite.
    pub fn set_active_view(&mut self, view: BuiltInView) {
        self.navigate_to_view(view);
    }

    /// Returns whether the left narrow colored icon rail is currently visible.
    pub const fn show_sidebar(&self) -> bool {
        self.show_sidebar
    }

    /// Returns whether the right-hand inspector panel is currently visible.
    pub const fn show_inspector(&self) -> bool {
        self.show_inspector
    }

    /// Returns whether completed and dropped tasks are currently included in views and search.
    pub const fn include_closed(&self) -> bool {
        self.include_closed
    }

    /// Returns whether backward view-history navigation is available.
    pub const fn can_go_back(&self) -> bool {
        self.history_index > 0
    }

    /// Returns whether forward view-history navigation is available.
    pub fn can_go_forward(&self) -> bool {
        self.history_index + 1 < self.view_history.len()
    }

    /// Returns the current toolbar search input text.
    pub fn search_query(&self) -> &str {
        &self.search_query
    }

    /// Returns `true` when a non-empty search filter is active.
    pub fn is_searching(&self) -> bool {
        !self.search_query.trim().is_empty()
    }

    /// Updates the search query and reloads matching tasks from SQLite immediately.
    pub fn set_search_query(&mut self, query: impl Into<String>) {
        self.search_query = query.into();
        self.last_synced_search_query = self.search_query.clone();
        self.reload_current_view_recording_error();
    }

    /// Clears the active search query and reloads the current built-in view.
    pub fn clear_search(&mut self) {
        if self.search_query.is_empty() && self.last_synced_search_query.is_empty() {
            return;
        }
        self.search_query.clear();
        self.last_synced_search_query.clear();
        self.reload_current_view_recording_error();
    }

    /// Returns the latest synchronized workspace navigation counts.
    pub const fn counts(&self) -> &WorkspaceCounts {
        &self.counts
    }

    /// Returns the currently cached task rows for the active view or search query.
    pub fn tasks(&self) -> &[TaskItemView] {
        &self.tasks
    }

    /// Returns the currently cached active folders for the Projects outline sidebar.
    pub fn folders(&self) -> &[Folder] {
        &self.folders
    }

    /// Returns the currently cached project summaries for the Projects outline sidebar.
    pub fn projects(&self) -> &[ProjectSummary] {
        &self.projects
    }

    /// Returns the currently cached tag summaries for the Tags outline sidebar.
    pub fn tags(&self) -> &[TagSummary] {
        &self.tags
    }

    /// Returns the ID of the currently selected task, if any.
    pub const fn selected_task_id(&self) -> Option<Uuid> {
        self.selected_task_id
    }

    /// Returns the ID of the currently selected folder in the Projects outline, if any.
    pub const fn selected_folder_id(&self) -> Option<Uuid> {
        self.selected_folder_id
    }

    /// Returns the ID of the currently selected project in the Projects outline, if any.
    pub const fn selected_project_id(&self) -> Option<Uuid> {
        self.selected_project_id
    }

    /// Returns the ID of the currently selected tag in the Tags outline, if any.
    pub const fn selected_tag_id(&self) -> Option<Uuid> {
        self.selected_tag_id
    }

    /// Returns the currently selected hydrated [`TaskItemView`], if present in the cached list.
    pub fn selected_task(&self) -> Option<&TaskItemView> {
        let id = self.selected_task_id?;
        self.tasks.iter().find(|item| item.task.id == id)
    }

    /// Returns the currently selected [`Folder`], if present in the cached folder list.
    pub fn selected_folder(&self) -> Option<&Folder> {
        let id = self.selected_folder_id?;
        self.folders.iter().find(|folder| folder.id == id)
    }

    /// Returns the currently selected [`ProjectSummary`], if present in the cached project list.
    pub fn selected_project(&self) -> Option<&ProjectSummary> {
        let id = self.selected_project_id?;
        self.projects
            .iter()
            .find(|summary| summary.project.id == id)
    }

    /// Returns the currently selected [`TagSummary`], if present in the cached tag list.
    pub fn selected_tag(&self) -> Option<&TagSummary> {
        let id = self.selected_tag_id?;
        self.tags.iter().find(|summary| summary.tag.id == id)
    }

    /// Returns the latest user-facing error banner message, if any.
    pub fn last_error(&self) -> Option<&str> {
        self.last_error.as_deref()
    }

    /// Returns the uppercase SQLite journal mode reported by the open storage (e.g. `"WAL"`).
    pub fn journal_mode(&self) -> &str {
        &self.journal_mode
    }

    /// Returns the current text inside the quick-capture draft input.
    pub fn quick_capture_draft(&self) -> &str {
        &self.quick_capture_draft
    }

    /// Returns a shared reference to the underlying [`Storage`].
    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    /// Returns a mutable reference to the underlying [`Storage`].
    pub fn storage_mut(&mut self) -> &mut Storage {
        &mut self.storage
    }

    /// Re-queries [`WorkspaceCounts`], SQLite `journal_mode`, and the current view from [`Storage`].
    pub fn refresh(&mut self) -> CoreResult<()> {
        match self.reload_all() {
            Ok(()) => {
                self.last_error = None;
                Ok(())
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
                Err(err)
            }
        }
    }

    /// Toggles visibility of the left narrow colored icon rail.
    pub fn toggle_sidebar(&mut self) {
        self.show_sidebar = !self.show_sidebar;
    }

    /// Toggles visibility of the right-hand inspector panel.
    pub fn toggle_inspector(&mut self) {
        self.show_inspector = !self.show_inspector;
    }

    /// Toggles `include_closed` (whether completed/dropped items are shown) and reloads the view.
    pub fn toggle_include_closed(&mut self) {
        self.include_closed = !self.include_closed;
        self.reload_current_view_recording_error();
    }

    /// Navigates backward in view history if possible.
    pub fn go_back(&mut self) {
        if self.history_index > 0 {
            self.history_index -= 1;
            self.active_view = self.view_history[self.history_index];
            self.clear_search_buffers();
            self.cancel_all_inline_editors();
            self.reload_current_view_recording_error();
        }
    }

    /// Navigates forward in view history if possible.
    pub fn go_forward(&mut self) {
        if self.history_index + 1 < self.view_history.len() {
            self.history_index += 1;
            self.active_view = self.view_history[self.history_index];
            self.clear_search_buffers();
            self.cancel_all_inline_editors();
            self.reload_current_view_recording_error();
        }
    }

    /// Navigates to `view`, pushing onto view history when changing view, exiting active search,
    /// and reloading the view cache from SQLite.
    fn navigate_to_view(&mut self, view: BuiltInView) {
        let was_searching = self.is_searching();
        self.clear_search_buffers();
        if self.active_view != view {
            self.view_history.truncate(self.history_index + 1);
            self.view_history.push(view);
            self.history_index = self.view_history.len() - 1;
            self.active_view = view;
            self.cancel_all_inline_editors();
            self.reload_current_view_recording_error();
        } else if was_searching {
            self.reload_current_view_recording_error();
        }
    }

    fn clear_search_buffers(&mut self) {
        self.search_query.clear();
        self.last_synced_search_query.clear();
    }

    fn cancel_project_inline_editors(&mut self) {
        self.editing_project_title = None;
        self.project_title_draft.clear();
        self.focus_project_title_requested = false;
        self.editing_project_note = None;
        self.project_note_draft.clear();
        self.focus_project_note_requested = false;
    }

    fn cancel_outline_editor(&mut self) {
        self.outline_editor = None;
        self.focus_outline_editor_requested = false;
    }

    fn cancel_all_inline_editors(&mut self) {
        self.cancel_outline_editor();
        self.cancel_project_inline_editors();
    }

    fn reload_all(&mut self) -> CoreResult<()> {
        self.counts = self.storage.get_workspace_counts()?;
        self.journal_mode = self.storage.journal_mode()?.to_ascii_uppercase();
        self.load_current_view()?;
        Ok(())
    }

    fn reload_all_recording_error(&mut self) {
        match self.reload_all() {
            Ok(()) => self.last_error = None,
            Err(err) => self.last_error = Some(format_core_error(&err)),
        }
    }

    fn reload_current_view_recording_error(&mut self) {
        match self.load_current_view() {
            Ok(()) => self.last_error = None,
            Err(err) => self.last_error = Some(format_core_error(&err)),
        }
    }

    fn load_current_view(&mut self) -> CoreResult<()> {
        let search = self.search_query.trim();
        if !search.is_empty() {
            self.tasks = self.storage.search_tasks(search, self.include_closed)?;
            self.reconcile_selected_task();
            return Ok(());
        }

        match self.active_view {
            BuiltInView::Inbox => {
                self.tasks = self.storage.list_inbox_tasks(self.include_closed)?;
            }
            BuiltInView::Flagged => {
                self.tasks = self.storage.list_flagged_tasks(self.include_closed)?;
            }
            BuiltInView::Projects => {
                self.folders = self.storage.list_active_folders()?;
                self.projects = self.storage.list_projects(self.include_closed)?;
                if let Some(fid) = self.selected_folder_id
                    && !self.folders.iter().any(|folder| folder.id == fid)
                {
                    self.selected_folder_id = None;
                }
                if let Some(pid) = self.selected_project_id
                    && !self
                        .projects
                        .iter()
                        .any(|summary| summary.project.id == pid)
                {
                    self.selected_project_id = None;
                }
                if self.selected_folder_id.is_none() && self.selected_project_id.is_none() {
                    self.selected_project_id = self.projects.first().map(|s| s.project.id);
                }
                if self.editing_project_title != self.selected_project_id {
                    self.editing_project_title = None;
                    self.project_title_draft.clear();
                }
                if self.editing_project_note != self.selected_project_id {
                    self.editing_project_note = None;
                    self.project_note_draft.clear();
                }
                self.tasks = match self.selected_project_id {
                    Some(pid) => self.storage.list_project_tasks(pid, self.include_closed)?,
                    None => Vec::new(),
                };
            }
            BuiltInView::Tags => {
                self.tags = self.storage.list_tags(true)?;
                let valid_tag = self
                    .selected_tag_id
                    .filter(|tid| self.tags.iter().any(|summary| summary.tag.id == *tid));
                self.selected_tag_id = valid_tag.or_else(|| self.tags.first().map(|s| s.tag.id));
                self.tasks = match self.selected_tag_id {
                    Some(tid) => self.storage.list_tag_tasks(tid, self.include_closed)?,
                    None => Vec::new(),
                };
            }
        }
        self.reconcile_selected_task();
        Ok(())
    }

    fn reconcile_selected_task(&mut self) {
        if let Some(id) = self.selected_task_id
            && !self.tasks.iter().any(|item| item.task.id == id)
        {
            self.selected_task_id = None;
        }
    }

    // -----------------------------------------------------------------------
    // Folder, Project, and Tag outline selection & CRUD actions
    // -----------------------------------------------------------------------

    /// Selects `folder_id` in the Projects outline sidebar (clearing any active project selection).
    pub fn select_folder(&mut self, folder_id: Uuid) {
        self.clear_search_buffers();
        self.cancel_project_inline_editors();
        self.selected_folder_id = Some(folder_id);
        self.selected_project_id = None;
        self.selected_task_id = None;
        self.reload_current_view_recording_error();
    }

    /// Selects `project_id` in the Projects outline sidebar and loads its task list from SQLite.
    pub fn select_project(&mut self, project_id: Uuid) {
        self.clear_search_buffers();
        if self.selected_project_id != Some(project_id) {
            self.cancel_project_inline_editors();
        }
        self.selected_folder_id = None;
        self.selected_project_id = Some(project_id);
        self.reload_current_view_recording_error();
    }

    /// Selects `tag_id` in the Tags outline sidebar and loads its associated tasks from SQLite.
    pub fn select_tag(&mut self, tag_id: Uuid) {
        self.clear_search_buffers();
        self.selected_tag_id = Some(tag_id);
        self.reload_current_view_recording_error();
    }

    /// Toggles collapsed/expanded state for `folder_id` in the Projects outline tree.
    pub fn toggle_folder_collapsed(&mut self, folder_id: Uuid) {
        if !self.collapsed_folder_ids.remove(&folder_id) {
            self.collapsed_folder_ids.insert(folder_id);
        }
    }

    /// Toggles collapsed/expanded state for `tag_id` in the Tags outline tree.
    pub fn toggle_tag_collapsed(&mut self, tag_id: Uuid) {
        if !self.collapsed_tag_ids.remove(&tag_id) {
            self.collapsed_tag_ids.insert(tag_id);
        }
    }

    /// Returns the default parent folder for creating a new folder or project based on current
    /// Projects outline selection (selected folder, or selected project's containing folder).
    fn default_target_folder_id(&self) -> Option<Uuid> {
        if let Some(fid) = self.selected_folder_id {
            return Some(fid);
        }
        self.selected_project().and_then(|s| s.project.folder_id)
    }

    fn open_outline_editor(&mut self, mode: OutlineEditorMode, initial_draft: String) {
        self.outline_editor = Some(OutlineEditorState {
            mode,
            draft: initial_draft,
        });
        self.focus_outline_editor_requested = true;
        self.last_error = None;
    }

    fn expand_folder_ancestors(&mut self, folder_id: Option<Uuid>) {
        let mut cursor = folder_id;
        let mut visited = HashSet::new();
        while let Some(fid) = cursor {
            if !visited.insert(fid) {
                break;
            }
            self.collapsed_folder_ids.remove(&fid);
            cursor = self
                .folders
                .iter()
                .find(|f| f.id == fid)
                .and_then(|f| f.parent_folder_id);
        }
    }

    fn expand_tag_ancestors(&mut self, tag_id: Option<Uuid>) {
        let mut cursor = tag_id;
        let mut visited = HashSet::new();
        while let Some(tid) = cursor {
            if !visited.insert(tid) {
                break;
            }
            self.collapsed_tag_ids.remove(&tid);
            cursor = self
                .tags
                .iter()
                .find(|s| s.tag.id == tid)
                .and_then(|s| s.tag.parent_tag_id);
        }
    }

    /// Creates a new folder in SQLite (root or nested under `parent_folder_id`), expands its
    /// ancestors, selects the newly created folder, and refreshes cached view data.
    pub fn create_folder(&mut self, title: String, parent_folder_id: Option<Uuid>) -> Option<Uuid> {
        match self.storage.create_folder(CreateFolderInput {
            title,
            parent_folder_id,
            ..CreateFolderInput::default()
        }) {
            Ok(folder) => {
                self.expand_folder_ancestors(parent_folder_id);
                self.cancel_project_inline_editors();
                self.selected_folder_id = Some(folder.id);
                self.selected_project_id = None;
                self.selected_task_id = None;
                self.reload_all_recording_error();
                Some(folder.id)
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                None
            }
        }
    }

    /// Renames `folder_id` in SQLite and refreshes cached folders.
    pub fn rename_folder(&mut self, folder_id: Uuid, new_title: String) -> bool {
        match self.storage.update_folder(
            folder_id,
            UpdateFolderInput {
                title: Some(new_title),
                parent_folder_id: None,
            },
        ) {
            Ok(_) => {
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Moves `folder_id` up one slot among siblings sharing the same `parent_folder_id`.
    pub fn move_folder_up(&mut self, folder_id: Uuid) -> bool {
        let (prev_id, _) = folder_sibling_neighbors(&self.folders, folder_id);
        let Some(above_id) = prev_id else {
            return false;
        };
        match self.storage.reorder_folder(folder_id, None, Some(above_id)) {
            Ok(_) => {
                self.reload_current_view_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Moves `folder_id` down one slot among siblings sharing the same `parent_folder_id`.
    pub fn move_folder_down(&mut self, folder_id: Uuid) -> bool {
        let (_, next_id) = folder_sibling_neighbors(&self.folders, folder_id);
        let Some(below_id) = next_id else {
            return false;
        };
        match self.storage.reorder_folder(folder_id, Some(below_id), None) {
            Ok(_) => {
                self.reload_current_view_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Soft-deletes `folder_id` in SQLite (promoting child folders and projects per `fovea-core`).
    pub fn soft_delete_folder(&mut self, folder_id: Uuid) -> bool {
        match self.storage.soft_delete_folder(folder_id) {
            Ok(_) => {
                self.collapsed_folder_ids.remove(&folder_id);
                if self.selected_folder_id == Some(folder_id) {
                    self.selected_folder_id = None;
                }
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Creates a new project in SQLite (root or inside `folder_id`), expands its ancestors,
    /// selects the newly created project, and refreshes cached view data.
    pub fn create_project(&mut self, title: String, folder_id: Option<Uuid>) -> Option<Uuid> {
        match self.storage.create_project(CreateProjectInput {
            title,
            folder_id,
            ..CreateProjectInput::default()
        }) {
            Ok(project) => {
                self.expand_folder_ancestors(folder_id);
                self.cancel_project_inline_editors();
                self.selected_folder_id = None;
                self.selected_project_id = Some(project.id);
                self.selected_task_id = None;
                self.reload_all_recording_error();
                Some(project.id)
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                None
            }
        }
    }

    /// Renames `project_id` in SQLite and refreshes cached projects/tasks.
    pub fn rename_project(&mut self, project_id: Uuid, new_title: String) -> bool {
        match self.storage.update_project(
            project_id,
            UpdateProjectInput {
                title: Some(new_title),
                ..UpdateProjectInput::default()
            },
        ) {
            Ok(_) => {
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Updates `project_id`'s optional note text in SQLite (empty/whitespace clears the note).
    pub fn update_project_note(&mut self, project_id: Uuid, note: String) -> bool {
        let normalized = if note.trim().is_empty() {
            None
        } else {
            Some(note)
        };
        match self.storage.update_project(
            project_id,
            UpdateProjectInput {
                note: Some(normalized),
                ..UpdateProjectInput::default()
            },
        ) {
            Ok(_) => {
                self.reload_current_view_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Switches `project_id`'s lifecycle status (`Active | OnHold | Completed | Dropped`).
    pub fn set_project_status(&mut self, project_id: Uuid, status: ProjectStatus) -> bool {
        match self.storage.update_project(
            project_id,
            UpdateProjectInput {
                status: Some(status),
                ..UpdateProjectInput::default()
            },
        ) {
            Ok(_) => {
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Toggles `project_id`'s own `flagged` boolean in SQLite and refreshes counts & inherited
    /// task flags immediately.
    pub fn toggle_project_flagged(&mut self, project_id: Uuid) -> bool {
        let current = self
            .projects
            .iter()
            .find(|s| s.project.id == project_id)
            .map(|s| s.project.flagged)
            .unwrap_or(false);
        match self.storage.update_project(
            project_id,
            UpdateProjectInput {
                flagged: Some(!current),
                ..UpdateProjectInput::default()
            },
        ) {
            Ok(_) => {
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Moves `project_id` up one slot among sibling projects sharing the same `folder_id`.
    pub fn move_project_up(&mut self, project_id: Uuid) -> bool {
        let (prev_id, _) = project_sibling_neighbors(&self.projects, project_id);
        let Some(above_id) = prev_id else {
            return false;
        };
        match self
            .storage
            .reorder_project(project_id, None, Some(above_id))
        {
            Ok(_) => {
                self.reload_current_view_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Moves `project_id` down one slot among sibling projects sharing the same `folder_id`.
    pub fn move_project_down(&mut self, project_id: Uuid) -> bool {
        let (_, next_id) = project_sibling_neighbors(&self.projects, project_id);
        let Some(below_id) = next_id else {
            return false;
        };
        match self
            .storage
            .reorder_project(project_id, Some(below_id), None)
        {
            Ok(_) => {
                self.reload_current_view_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Soft-deletes `project_id` in SQLite (cascading its tasks) and reconciles selection.
    pub fn soft_delete_project(&mut self, project_id: Uuid) -> bool {
        match self.storage.soft_delete_project(project_id) {
            Ok(_) => {
                if self.selected_project_id == Some(project_id) {
                    self.selected_project_id = None;
                    self.cancel_project_inline_editors();
                }
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Creates a new root or child tag in SQLite, handling duplicate-name validation cleanly
    /// via `last_error` without crashing.
    pub fn create_tag(&mut self, title: String, parent_tag_id: Option<Uuid>) -> Option<Uuid> {
        match self.storage.create_tag(CreateTagInput {
            title,
            parent_tag_id,
            ..CreateTagInput::default()
        }) {
            Ok(tag) => {
                self.expand_tag_ancestors(parent_tag_id);
                self.selected_tag_id = Some(tag.id);
                self.selected_task_id = None;
                self.reload_all_recording_error();
                Some(tag.id)
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                None
            }
        }
    }

    /// Renames `tag_id` in SQLite, reporting duplicate-name validation errors gracefully.
    pub fn rename_tag(&mut self, tag_id: Uuid, new_title: String) -> bool {
        match self.storage.update_tag(
            tag_id,
            UpdateTagInput {
                title: Some(new_title),
                parent_tag_id: None,
                status: None,
            },
        ) {
            Ok(_) => {
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Toggles `tag_id`'s status between [`TagStatus::Active`] and [`TagStatus::OnHold`].
    pub fn toggle_tag_status(&mut self, tag_id: Uuid) -> bool {
        let current = self
            .tags
            .iter()
            .find(|s| s.tag.id == tag_id)
            .map(|s| s.tag.status)
            .unwrap_or(TagStatus::Active);
        let next = match current {
            TagStatus::Active => TagStatus::OnHold,
            TagStatus::OnHold => TagStatus::Active,
        };
        match self.storage.update_tag(
            tag_id,
            UpdateTagInput {
                title: None,
                parent_tag_id: None,
                status: Some(next),
            },
        ) {
            Ok(_) => {
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Moves `tag_id` up one slot among sibling tags sharing the same `parent_tag_id`.
    pub fn move_tag_up(&mut self, tag_id: Uuid) -> bool {
        let (prev_id, _) = tag_sibling_neighbors(&self.tags, tag_id);
        let Some(above_id) = prev_id else {
            return false;
        };
        match self.storage.reorder_tag(tag_id, None, Some(above_id)) {
            Ok(_) => {
                self.reload_current_view_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Moves `tag_id` down one slot among sibling tags sharing the same `parent_tag_id`.
    pub fn move_tag_down(&mut self, tag_id: Uuid) -> bool {
        let (_, next_id) = tag_sibling_neighbors(&self.tags, tag_id);
        let Some(below_id) = next_id else {
            return false;
        };
        match self.storage.reorder_tag(tag_id, Some(below_id), None) {
            Ok(_) => {
                self.reload_current_view_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Soft-deletes `tag_id` in SQLite (promoting child tags and soft-deleting `task_tags` links).
    pub fn soft_delete_tag(&mut self, tag_id: Uuid) -> bool {
        match self.storage.soft_delete_tag(tag_id) {
            Ok(_) => {
                self.collapsed_tag_ids.remove(&tag_id);
                if self.selected_tag_id == Some(tag_id) {
                    self.selected_tag_id = None;
                }
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.last_error = Some(format_core_error(&err));
                false
            }
        }
    }

    /// Submits the currently active outline inline creation/rename editor.
    ///
    /// Keeps the editor open if validation fails (e.g., duplicate tag title or empty name) so
    /// the user can immediately correct the input alongside the friendly error notice.
    fn submit_outline_editor(&mut self) -> bool {
        let Some(editor) = self.outline_editor.clone() else {
            return false;
        };
        let draft = editor.draft.trim().to_string();
        let succeeded = match editor.mode {
            OutlineEditorMode::CreateFolder { parent_folder_id } => {
                self.create_folder(draft, parent_folder_id).is_some()
            }
            OutlineEditorMode::CreateProject { folder_id } => {
                self.create_project(draft, folder_id).is_some()
            }
            OutlineEditorMode::RenameFolder { folder_id } => self.rename_folder(folder_id, draft),
            OutlineEditorMode::RenameProject { project_id } => {
                self.rename_project(project_id, draft)
            }
            OutlineEditorMode::CreateTag { parent_tag_id } => {
                self.create_tag(draft, parent_tag_id).is_some()
            }
            OutlineEditorMode::RenameTag { tag_id } => self.rename_tag(tag_id, draft),
        };
        if succeeded {
            self.cancel_outline_editor();
        }
        succeeded
    }

    /// Creates a real SQLite task from `quick_capture_draft`, clears the draft, reloads counts &
    /// list cache, and selects the newly created task.
    pub fn submit_quick_capture(&mut self) -> Option<Uuid> {
        let trimmed = self.quick_capture_draft.trim().to_string();
        if trimmed.is_empty() {
            return None;
        }
        let created = self.create_task_in_context(trimmed);
        if created.is_some() {
            self.quick_capture_draft.clear();
        }
        created
    }

    /// Creates a new task in the current view context (using `quick_capture_draft` if non-empty,
    /// otherwise `"新建动作"`) and automatically selects it.
    pub fn create_new_action(&mut self) -> Option<Uuid> {
        if !self.quick_capture_draft.trim().is_empty() {
            return self.submit_quick_capture();
        }
        self.create_task_in_context(DEFAULT_NEW_ACTION_TITLE.to_string())
    }

    fn create_task_in_context(&mut self, title: String) -> Option<Uuid> {
        let mut input = CreateTaskInput {
            title,
            ..CreateTaskInput::default()
        };

        if self.is_searching() {
            self.clear_search_buffers();
            if self.active_view != BuiltInView::Inbox {
                self.push_view_history(BuiltInView::Inbox);
            }
        } else {
            match self.active_view {
                BuiltInView::Inbox => {}
                BuiltInView::Flagged => {
                    input.flagged = true;
                }
                BuiltInView::Projects => {
                    if let Some(pid) = self.selected_project_id {
                        input.project_id = Some(pid);
                    } else {
                        self.push_view_history(BuiltInView::Inbox);
                    }
                }
                BuiltInView::Tags => {
                    if let Some(tid) = self.selected_tag_id {
                        input.tag_ids.push(tid);
                    } else {
                        self.push_view_history(BuiltInView::Inbox);
                    }
                }
            }
        }

        match self.storage.create_task(input) {
            Ok(task) => {
                let id = task.id;
                self.selected_task_id = Some(id);
                self.reload_all_recording_error();
                if self.tasks.iter().any(|item| item.task.id == id) {
                    self.selected_task_id = Some(id);
                }
                Some(id)
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
                None
            }
        }
    }

    fn push_view_history(&mut self, view: BuiltInView) {
        if self.active_view != view {
            self.view_history.truncate(self.history_index + 1);
            self.view_history.push(view);
            self.history_index = self.view_history.len() - 1;
            self.active_view = view;
        }
    }

    /// Toggles `Completed` / `Active` status for `task_id` in SQLite and refreshes caches.
    pub fn toggle_task_completion(&mut self, task_id: Uuid) -> bool {
        let current_idx = self.tasks.iter().position(|item| item.task.id == task_id);
        let current_status = current_idx
            .map(|idx| self.tasks[idx].task.lifecycle_status())
            .unwrap_or(TaskLifecycleStatus::Active);
        let next_status = match current_status {
            TaskLifecycleStatus::Active => TaskLifecycleStatus::Completed,
            TaskLifecycleStatus::Completed | TaskLifecycleStatus::Dropped => {
                TaskLifecycleStatus::Active
            }
        };

        let was_selected = self.selected_task_id == Some(task_id);
        match self.storage.set_task_status(task_id, next_status) {
            Ok(_) => {
                self.reload_all_recording_error();
                if was_selected && self.selected_task_id.is_none() {
                    self.select_neighbor_at(current_idx);
                }
                true
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
                false
            }
        }
    }

    /// Toggles `flagged` for `task_id` in SQLite and refreshes caches.
    pub fn toggle_task_flagged(&mut self, task_id: Uuid) -> bool {
        let current_idx = self.tasks.iter().position(|item| item.task.id == task_id);
        let was_selected = self.selected_task_id == Some(task_id);
        match self.storage.toggle_task_flagged(task_id) {
            Ok(_) => {
                self.reload_all_recording_error();
                if was_selected && self.selected_task_id.is_none() {
                    self.select_neighbor_at(current_idx);
                }
                true
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
                false
            }
        }
    }

    /// Returns whether the currently selected task can be moved up among visible same-container siblings.
    pub fn can_move_selected_up(&self) -> bool {
        let Some(id) = self.selected_task_id else {
            return false;
        };
        let Some(idx) = self.tasks.iter().position(|item| item.task.id == id) else {
            return false;
        };
        if idx == 0 {
            return false;
        }
        same_task_container(&self.tasks[idx - 1], &self.tasks[idx])
    }

    /// Returns whether the currently selected task can be moved down among visible same-container siblings.
    pub fn can_move_selected_down(&self) -> bool {
        let Some(id) = self.selected_task_id else {
            return false;
        };
        let Some(idx) = self.tasks.iter().position(|item| item.task.id == id) else {
            return false;
        };
        if idx + 1 >= self.tasks.len() {
            return false;
        }
        same_task_container(&self.tasks[idx], &self.tasks[idx + 1])
    }

    /// Moves the currently selected task up one slot among its visible same-container siblings.
    pub fn move_selected_task_up(&mut self) -> bool {
        let Some(id) = self.selected_task_id else {
            return false;
        };
        let Some(idx) = self.tasks.iter().position(|item| item.task.id == id) else {
            return false;
        };
        if idx == 0 || !same_task_container(&self.tasks[idx - 1], &self.tasks[idx]) {
            return false;
        }
        let above_id = self.tasks[idx - 1].task.id;
        match self.storage.reorder_task(id, None, Some(above_id)) {
            Ok(_) => {
                self.reload_current_view_recording_error();
                self.selected_task_id = Some(id);
                true
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
                false
            }
        }
    }

    /// Moves the currently selected task down one slot among its visible same-container siblings.
    pub fn move_selected_task_down(&mut self) -> bool {
        let Some(id) = self.selected_task_id else {
            return false;
        };
        let Some(idx) = self.tasks.iter().position(|item| item.task.id == id) else {
            return false;
        };
        if idx + 1 >= self.tasks.len()
            || !same_task_container(&self.tasks[idx], &self.tasks[idx + 1])
        {
            return false;
        }
        let below_id = self.tasks[idx + 1].task.id;
        match self.storage.reorder_task(id, Some(below_id), None) {
            Ok(_) => {
                self.reload_current_view_recording_error();
                self.selected_task_id = Some(id);
                true
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
                false
            }
        }
    }

    /// Soft-deletes the currently selected task in SQLite, selects an adjacent remaining task,
    /// and refreshes cached workspace counts and task rows.
    pub fn soft_delete_selected_task(&mut self) -> bool {
        let Some(id) = self.selected_task_id else {
            return false;
        };
        let deleted_idx = self.tasks.iter().position(|item| item.task.id == id);
        match self.storage.soft_delete_task(id) {
            Ok(_) => {
                self.selected_task_id = None;
                self.reload_all_recording_error();
                self.select_neighbor_at(deleted_idx);
                true
            }
            Err(err) => {
                self.last_error = Some(err.to_string());
                false
            }
        }
    }

    fn select_neighbor_at(&mut self, former_idx: Option<usize>) {
        if self.tasks.is_empty() {
            self.selected_task_id = None;
            return;
        }
        let idx = former_idx.unwrap_or(0).min(self.tasks.len() - 1);
        self.selected_task_id = Some(self.tasks[idx].task.id);
    }

    fn select_adjacent_task(&mut self, delta: isize) {
        if self.tasks.is_empty() {
            self.selected_task_id = None;
            return;
        }
        let next_idx = match self
            .selected_task_id
            .and_then(|id| self.tasks.iter().position(|item| item.task.id == id))
        {
            Some(cur) => {
                let target = cur as isize + delta;
                target.clamp(0, (self.tasks.len() - 1) as isize) as usize
            }
            None => {
                if delta >= 0 {
                    0
                } else {
                    self.tasks.len() - 1
                }
            }
        };
        self.selected_task_id = Some(self.tasks[next_idx].task.id);
    }

    fn handle_commands(&mut self, ui: &mut Ui<'_>) -> bool {
        let mut view_switched = false;
        if ui.action(AppCommand::ViewInbox) {
            self.navigate_to_view(BuiltInView::Inbox);
            view_switched = true;
        } else if ui.action(AppCommand::ViewProjects) {
            self.navigate_to_view(BuiltInView::Projects);
            view_switched = true;
        } else if ui.action(AppCommand::ViewTags) {
            self.navigate_to_view(BuiltInView::Tags);
            view_switched = true;
        } else if ui.action(AppCommand::ViewFlagged) {
            self.navigate_to_view(BuiltInView::Flagged);
            view_switched = true;
        } else if ui.action(AppCommand::PrevView) {
            self.navigate_to_view(self.active_view.prev());
            view_switched = true;
        } else if ui.action(AppCommand::NextView) {
            self.navigate_to_view(self.active_view.next());
            view_switched = true;
        } else if ui.action(AppCommand::NavBack) {
            self.go_back();
            view_switched = true;
        } else if ui.action(AppCommand::NavForward) {
            self.go_forward();
            view_switched = true;
        }

        if ui.action(AppCommand::NewTask) && self.create_new_action().is_some() {
            ui.request_repaint();
        }
        if ui.action(AppCommand::FocusQuickEntry) {
            self.request_focus_quick_entry();
        }
        if ui.action(AppCommand::FocusSearch) {
            self.focus_search_requested = true;
        }
        if ui.action(AppCommand::ToggleSidebar) {
            self.toggle_sidebar();
        }
        if ui.action(AppCommand::ToggleInspector) {
            self.toggle_inspector();
        }
        if ui.action(AppCommand::ToggleIncludeClosed) {
            self.toggle_include_closed();
        }
        if ui.action(AppCommand::MoveTaskUp) {
            let _ = self.move_selected_task_up();
        }
        if ui.action(AppCommand::MoveTaskDown) {
            let _ = self.move_selected_task_down();
        }
        if ui.action(AppCommand::Refresh) {
            let _ = self.refresh();
        }

        // Unclaimed keyboard shortcuts (automatically ignored while TextInput or rail has focus).
        if ui.key_pressed(Key::Delete) && self.soft_delete_selected_task() {
            ui.request_repaint();
        } else if ui.key_pressed(Key::Down) && !self.tasks.is_empty() {
            self.select_adjacent_task(1);
        } else if ui.key_pressed(Key::Up) && !self.tasks.is_empty() {
            self.select_adjacent_task(-1);
        } else if ui.key_pressed(Key::Escape) {
            if self.outline_editor.is_some()
                || self.editing_project_title.is_some()
                || self.editing_project_note.is_some()
            {
                self.cancel_all_inline_editors();
            } else if self.is_searching() {
                self.clear_search();
            }
        }

        view_switched
    }

    fn request_focus_quick_entry(&mut self) {
        if self.is_searching() {
            self.clear_search();
        }
        if matches!(self.active_view, BuiltInView::Projects) && self.selected_project_id.is_none()
            || matches!(self.active_view, BuiltInView::Tags) && self.selected_tag_id.is_none()
        {
            self.navigate_to_view(BuiltInView::Inbox);
        }
        self.focus_quick_capture_requested = true;
    }

    fn render_toolbar(&mut self, ui: &mut Ui<'_>, palette: &Palette, window_w: f32) {
        let search_w = if window_w < 620.0 {
            (window_w * 0.2).clamp(80.0, 140.0)
        } else {
            (window_w * 0.22).clamp(160.0, 260.0)
        };

        ui.row()
            .w_fill()
            .h(TOP_TOOLBAR_HEIGHT)
            .px(12)
            .gap(8)
            .items_center()
            .bg(palette.toolbar_bg)
            .overflow_hidden()
            .children(|ui| {
                // Left group: Sidebar toggle, Back/Forward history, Display (include closed)
                ui.row().gap(4).items_center().children(|ui| {
                    let sidebar_icon = if self.show_sidebar {
                        IconName::Sidebar
                    } else {
                        IconName::SidebarCollapsed
                    };
                    if toolbar_button(
                        ui,
                        palette,
                        sidebar_icon,
                        "边栏",
                        44.0,
                        false,
                        false,
                        "显示或隐藏左侧图标轨 (Ctrl+B)",
                    ) {
                        self.toggle_sidebar();
                    }

                    let (back_clicked, forward_clicked) = toolbar_history_control(
                        ui,
                        palette,
                        self.can_go_back(),
                        self.can_go_forward(),
                    );
                    if back_clicked {
                        self.go_back();
                    } else if forward_clicked {
                        self.go_forward();
                    }

                    let display_tip = if self.include_closed {
                        "显示：已包含已完成/已放弃任务，点击仅看活跃项"
                    } else {
                        "显示：当前仅显示活跃任务，点击包含已完成/已放弃项"
                    };
                    if toolbar_button(
                        ui,
                        palette,
                        IconName::Eye,
                        "显示",
                        44.0,
                        self.include_closed,
                        false,
                        display_tip,
                    ) {
                        self.toggle_include_closed();
                    }
                });

                ui.spacer();

                // Center group: + New Action, Quick Entry
                ui.row().gap(6).items_center().children(|ui| {
                    if toolbar_button(
                        ui,
                        palette,
                        IconName::Plus,
                        "新建动作",
                        58.0,
                        false,
                        false,
                        "在当前视图新建一条动作并选中 (Ctrl+N)",
                    ) && self.create_new_action().is_some()
                    {
                        ui.request_repaint();
                    }

                    if toolbar_quick_entry_button(ui, palette, "聚焦快速收集输入框 (Ctrl+Shift+N)")
                    {
                        self.request_focus_quick_entry();
                    }
                });

                ui.spacer();

                // Right group: Search input + micro-label, Inspector toggle
                ui.row().gap(10).items_center().children(|ui| {
                    ui.column()
                        .h(44)
                        .items_center()
                        .justify_start()
                        .pt(2)
                        .gap(2)
                        .children(|ui| {
                            let search_resp = ui
                                .text_input(&mut self.search_query)
                                .small()
                                .icon(IconName::Search)
                                .placeholder("搜索此处")
                                .clearable()
                                .aria_label("搜索此处")
                                .w(search_w)
                                .response();

                            if std::mem::take(&mut self.focus_search_requested) {
                                ui.focus(&search_resp);
                            }

                            ui.text("搜索")
                                .text_size(11)
                                .text_color(palette.toolbar_label);
                        });

                    if toolbar_button(
                        ui,
                        palette,
                        IconName::InfoLetter,
                        "检查器",
                        48.0,
                        false,
                        false,
                        "显示或隐藏右侧检查器 (Ctrl+I)",
                    ) {
                        self.toggle_inspector();
                    }
                });
            });

        // Sync live search query changes (typing or clicking clearable X) immediately on the
        // same frame before rendering the stage so search results appear with zero frame lag.
        if self.search_query != self.last_synced_search_query {
            self.last_synced_search_query = self.search_query.clone();
            self.reload_current_view_recording_error();
        }
    }

    fn render_icon_rail(
        &mut self,
        ui: &mut Ui<'_>,
        palette: &Palette,
        view_switched_by_command: bool,
    ) {
        let searching = self.is_searching();

        ui.column()
            .w(ICON_RAIL_WIDTH)
            .h_fill()
            .bg(palette.rail_bg)
            .pt(8)
            .pb(10)
            .gap(4)
            .items_center()
            .children(|ui| {
                let mut focused_idx: Option<usize> = None;
                let mut clicked_view: Option<BuiltInView> = None;
                let mut item_responses: Vec<Response> = Vec::with_capacity(BuiltInView::ALL.len());

                for (idx, &view) in BuiltInView::all().iter().enumerate() {
                    let count = view.count(&self.counts);
                    let selected = !searching && self.active_view == view;
                    let tooltip = match ui.key_for(view.command()) {
                        Some(key) => format!("{} ({key})", view.label()),
                        None => view.label().to_string(),
                    };

                    let resp = rail_nav_item(ui, palette, view, count, selected, &tooltip);
                    if canvas_activated(ui, &resp, false) {
                        clicked_view = Some(view);
                    }
                    if resp.focused() {
                        focused_idx = Some(idx);
                    }
                    item_responses.push(resp);
                }

                if let Some(view) = clicked_view {
                    self.navigate_to_view(view);
                }

                // Preserve focused-rail Up/Down/Home/End keyboard navigation while preventing
                // double-stepping when Alt+Up/Alt+Down already switched views in `handle_commands`.
                if let Some(idx) = focused_idx {
                    if view_switched_by_command {
                        let active_idx = self.active_view.index();
                        if active_idx != idx {
                            ui.focus(&item_responses[active_idx]);
                        }
                    } else {
                        let target_idx = if ui.key_pressed_on(&item_responses[idx], Key::Down) {
                            Some((idx + 1) % BuiltInView::ALL.len())
                        } else if ui.key_pressed_on(&item_responses[idx], Key::Up) {
                            Some((idx + BuiltInView::ALL.len() - 1) % BuiltInView::ALL.len())
                        } else if ui.key_pressed_on(&item_responses[idx], Key::Home) {
                            Some(0)
                        } else if ui.key_pressed_on(&item_responses[idx], Key::End) {
                            Some(BuiltInView::ALL.len() - 1)
                        } else {
                            None
                        };
                        if let Some(target_idx) = target_idx {
                            self.navigate_to_view(BuiltInView::ALL[target_idx]);
                            ui.focus(&item_responses[target_idx]);
                        }
                    }
                }

                ui.spacer();

                if stage_action_icon_button(
                    ui,
                    palette,
                    IconName::Refresh,
                    "刷新工作区",
                    "刷新工作区计数与任务列表 (F5)",
                    false,
                    false,
                ) {
                    let _ = self.refresh();
                }
            });
    }

    fn active_outline_width(&self, window_w: f32) -> Option<f32> {
        if !matches!(self.active_view, BuiltInView::Projects | BuiltInView::Tags) {
            return None;
        }
        compute_outline_width(window_w, self.show_sidebar, self.show_inspector)
    }

    fn render_secondary_outline(&mut self, ui: &mut Ui<'_>, palette: &Palette, width: f32) {
        match self.active_view {
            BuiltInView::Projects => self.render_projects_outline(ui, palette, width),
            BuiltInView::Tags => self.render_tags_outline(ui, palette, width),
            BuiltInView::Inbox | BuiltInView::Flagged => {}
        }
    }

    fn render_projects_outline(&mut self, ui: &mut Ui<'_>, palette: &Palette, width: f32) {
        let mut open_new_project = false;
        let mut open_new_folder = false;
        let mut open_rename_folder: Option<(Uuid, String)> = None;
        let mut open_rename_project: Option<(Uuid, String)> = None;
        let mut move_up_folder: Option<Uuid> = None;
        let mut move_down_folder: Option<Uuid> = None;
        let mut delete_folder: Option<Uuid> = None;
        let mut toggle_flag_project: Option<Uuid> = None;
        let mut move_up_project: Option<Uuid> = None;
        let mut move_down_project: Option<Uuid> = None;
        let mut delete_project: Option<Uuid> = None;
        let mut row_action: Option<ProjectOutlineAction> = None;

        let rows =
            flatten_project_outline(&self.folders, &self.projects, &self.collapsed_folder_ids);
        let project_accent = BuiltInView::Projects.accent_color(palette.is_dark);

        ui.column()
            .w(width)
            .h_fill()
            .bg(palette.outline_bg)
            .overflow_hidden()
            .children(|ui| {
                // Outline header: title + "+ 新建项目" & "+ 新建文件夹"
                ui.row()
                    .w_fill()
                    .px(12)
                    .py(10)
                    .gap(4)
                    .items_center()
                    .bg(palette.outline_header_bg)
                    .children(|ui| {
                        ui.text("项目大纲")
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_secondary)
                            .w_fill()
                            .truncate();

                        if outline_icon_button(
                            ui,
                            palette,
                            IconName::Plus,
                            "新建项目",
                            "新建项目（在选中文件夹内或根级）",
                            matches!(
                                self.outline_editor.as_ref().map(|e| &e.mode),
                                Some(OutlineEditorMode::CreateProject { .. })
                            ),
                            false,
                            false,
                        ) {
                            open_new_project = true;
                        }
                        if outline_icon_button(
                            ui,
                            palette,
                            IconName::FolderPlus,
                            "新建文件夹",
                            "新建文件夹（在选中文件夹内或根级）",
                            matches!(
                                self.outline_editor.as_ref().map(|e| &e.mode),
                                Some(OutlineEditorMode::CreateFolder { .. })
                            ),
                            false,
                            false,
                        ) {
                            open_new_folder = true;
                        }
                    });
                ui.container(Style::default().w_fill().h(1).bg(palette.outline_divider));

                // Optional inline create/rename form for folders & projects
                if matches!(
                    self.outline_editor.as_ref().map(|e| &e.mode),
                    Some(
                        OutlineEditorMode::CreateFolder { .. }
                            | OutlineEditorMode::CreateProject { .. }
                            | OutlineEditorMode::RenameFolder { .. }
                            | OutlineEditorMode::RenameProject { .. }
                    )
                ) {
                    self.render_outline_inline_editor(ui, palette);
                    ui.container(Style::default().w_fill().h(1).bg(palette.outline_divider));
                }

                // Scrollable hierarchical folder -> project tree
                ui.scroll().fill().children(|ui| {
                    if rows.is_empty() {
                        ui.column().w_fill().p(14).gap(6).children(|ui| {
                            ui.text("暂无文件夹或项目")
                                .text_size(12)
                                .font_medium()
                                .text_color(palette.text_secondary);
                            ui.text("点击上方 + 新建项目或新建文件夹，按目录组织多步骤工作。")
                                .text_size(11)
                                .text_color(palette.text_muted);
                        });
                        return;
                    }

                    ui.column().w_fill().px(6).py(6).gap(2).children(|ui| {
                        for row in &rows {
                            let indent = (row.depth.min(5) as f32) * 14.0;
                            match row.kind {
                                ProjectOutlineRowKind::Folder {
                                    folder_id,
                                    has_children,
                                    collapsed,
                                    project_count,
                                } => {
                                    let Some(folder) =
                                        self.folders.iter().find(|f| f.id == folder_id)
                                    else {
                                        continue;
                                    };
                                    let selected = self.selected_folder_id == Some(folder_id);
                                    let mut chevron_clicked = false;
                                    let (_, resp) = ui.key(("folder", folder_id), |ui| {
                                        ui.row()
                                            .w_fill()
                                            .pl(6.0 + indent)
                                            .pr(8)
                                            .py(5)
                                            .gap(4)
                                            .items_center()
                                            .rounded(6)
                                            .when(selected, |s| s.bg(palette.outline_selected_bg))
                                            .when(!selected, |s| {
                                                s.hover(|h| h.bg(palette.outline_hover))
                                            })
                                            .children_with_response(|ui| {
                                                if has_children {
                                                    let toggle_label = if collapsed {
                                                        format!("展开文件夹：{}", folder.title)
                                                    } else {
                                                        format!("折叠文件夹：{}", folder.title)
                                                    };
                                                    if chevron_toggle_button(
                                                        ui,
                                                        palette,
                                                        collapsed,
                                                        &toggle_label,
                                                    ) {
                                                        chevron_clicked = true;
                                                    }
                                                } else {
                                                    ui.container(Style::default().w(18).h(18));
                                                }

                                                let folder_icon = if collapsed {
                                                    IconName::Folder
                                                } else {
                                                    IconName::FolderOpen
                                                };
                                                ui.icon(folder_icon).size(14).text_color(
                                                    if selected {
                                                        project_accent
                                                    } else {
                                                        palette.text_secondary
                                                    },
                                                );

                                                ui.text(&folder.title)
                                                    .text_size(13)
                                                    .when(selected, |t| t.font_semibold())
                                                    .text_color(palette.text_primary)
                                                    .w_fill()
                                                    .truncate();

                                                if project_count > 0 {
                                                    ui.row()
                                                        .px(5)
                                                        .py(1)
                                                        .bg(palette.outline_badge_bg)
                                                        .rounded(999)
                                                        .children(|ui| {
                                                            ui.text(project_count)
                                                                .text_size(10)
                                                                .text_color(palette.text_muted);
                                                        });
                                                }
                                            })
                                    });
                                    if resp.hovered() {
                                        ui.set_cursor(CursorIcon::Pointer);
                                    }
                                    if chevron_clicked {
                                        row_action = Some(
                                            ProjectOutlineAction::ToggleFolderCollapsed(folder_id),
                                        );
                                    } else if resp.clicked() {
                                        row_action =
                                            Some(ProjectOutlineAction::SelectFolder(folder_id));
                                    }
                                }
                                ProjectOutlineRowKind::Project { project_id } => {
                                    let Some(summary) =
                                        self.projects.iter().find(|s| s.project.id == project_id)
                                    else {
                                        continue;
                                    };
                                    let project = &summary.project;
                                    let selected = self.selected_project_id == Some(project_id);
                                    let status_color = palette.project_status_color(project.status);
                                    let is_dimmed = matches!(
                                        project.status,
                                        ProjectStatus::OnHold
                                            | ProjectStatus::Completed
                                            | ProjectStatus::Dropped
                                    );
                                    let mut flag_icon_clicked = false;
                                    let (_, resp) = ui.key(("project", project_id), |ui| {
                                        ui.row()
                                            .w_fill()
                                            .pl(24.0 + indent)
                                            .pr(8)
                                            .py(5)
                                            .gap(6)
                                            .items_center()
                                            .rounded(6)
                                            .when(selected, |s| s.bg(palette.outline_selected_bg))
                                            .when(!selected, |s| {
                                                s.hover(|h| h.bg(palette.outline_hover))
                                            })
                                            .children_with_response(|ui| {
                                                ui.icon(project_status_icon(project.status))
                                                    .size(13)
                                                    .text_color(status_color);

                                                ui.text(&project.title)
                                                    .text_size(13)
                                                    .when(selected, |t| t.font_semibold())
                                                    .text_color(if is_dimmed && !selected {
                                                        palette.text_muted
                                                    } else {
                                                        palette.text_primary
                                                    })
                                                    .w_fill()
                                                    .truncate();

                                                if project.flagged
                                                    && mini_solid_flag_indicator(ui, palette)
                                                {
                                                    flag_icon_clicked = true;
                                                }

                                                if summary.remaining_task_count > 0 {
                                                    ui.row()
                                                        .px(5)
                                                        .py(1)
                                                        .bg(palette.outline_badge_bg)
                                                        .rounded(999)
                                                        .children(|ui| {
                                                            ui.text(summary.remaining_task_count)
                                                                .text_size(10)
                                                                .text_color(palette.text_muted);
                                                        });
                                                }
                                            })
                                    });
                                    if resp.hovered() {
                                        ui.set_cursor(CursorIcon::Pointer);
                                    }
                                    if resp.clicked() || flag_icon_clicked {
                                        row_action =
                                            Some(ProjectOutlineAction::SelectProject(project_id));
                                    }
                                }
                            }
                        }
                    });
                });

                // Contextual footer action bar for the currently selected folder or project
                if let Some(folder) = self.selected_folder().cloned() {
                    let (prev_sib, next_sib) = folder_sibling_neighbors(&self.folders, folder.id);
                    ui.container(Style::default().w_fill().h(1).bg(palette.outline_divider));
                    ui.column()
                        .w_fill()
                        .px(10)
                        .py(8)
                        .gap(6)
                        .bg(palette.outline_header_bg)
                        .children(|ui| {
                            ui.text(format!("文件夹：{}", folder.title))
                                .text_size(11)
                                .font_medium()
                                .text_color(palette.text_secondary)
                                .truncate();
                            ui.row().w_fill().gap(2).items_center().children(|ui| {
                                if outline_icon_button(
                                    ui,
                                    palette,
                                    IconName::Edit,
                                    "重命名文件夹",
                                    "重命名当前选中文件夹",
                                    false,
                                    false,
                                    false,
                                ) {
                                    open_rename_folder = Some((folder.id, folder.title.clone()));
                                }
                                if outline_icon_button(
                                    ui,
                                    palette,
                                    IconName::ArrowUp,
                                    "上移文件夹",
                                    "在同级目录中上移该文件夹",
                                    false,
                                    prev_sib.is_none(),
                                    false,
                                ) {
                                    move_up_folder = Some(folder.id);
                                }
                                if outline_icon_button(
                                    ui,
                                    palette,
                                    IconName::ArrowDown,
                                    "下移文件夹",
                                    "在同级目录中下移该文件夹",
                                    false,
                                    next_sib.is_none(),
                                    false,
                                ) {
                                    move_down_folder = Some(folder.id);
                                }
                                ui.spacer();
                                if outline_icon_button(
                                    ui,
                                    palette,
                                    IconName::Trash,
                                    "删除文件夹",
                                    "软删除文件夹（子文件夹和子项目会自动上提至上级目录）",
                                    false,
                                    false,
                                    true,
                                ) {
                                    delete_folder = Some(folder.id);
                                }
                            });
                        });
                } else if let Some(summary) = self.selected_project().cloned() {
                    let project = &summary.project;
                    let (prev_sib, next_sib) =
                        project_sibling_neighbors(&self.projects, project.id);
                    ui.container(Style::default().w_fill().h(1).bg(palette.outline_divider));
                    ui.column()
                        .w_fill()
                        .px(10)
                        .py(8)
                        .gap(6)
                        .bg(palette.outline_header_bg)
                        .children(|ui| {
                            ui.text(format!(
                                "项目：{} · {}",
                                project.title,
                                project_status_label(project.status)
                            ))
                            .text_size(11)
                            .font_medium()
                            .text_color(palette.text_secondary)
                            .truncate();
                            ui.row().w_fill().gap(2).items_center().children(|ui| {
                                if project_flag_button(
                                    ui,
                                    palette,
                                    project.flagged,
                                    &project.title,
                                    "切换项目旗标",
                                ) {
                                    toggle_flag_project = Some(project.id);
                                }
                                if outline_icon_button(
                                    ui,
                                    palette,
                                    IconName::Edit,
                                    "重命名项目",
                                    "重命名当前选中项目",
                                    false,
                                    false,
                                    false,
                                ) {
                                    open_rename_project = Some((project.id, project.title.clone()));
                                }
                                if outline_icon_button(
                                    ui,
                                    palette,
                                    IconName::ArrowUp,
                                    "上移项目",
                                    "在同级目录中上移该项目",
                                    false,
                                    prev_sib.is_none(),
                                    false,
                                ) {
                                    move_up_project = Some(project.id);
                                }
                                if outline_icon_button(
                                    ui,
                                    palette,
                                    IconName::ArrowDown,
                                    "下移项目",
                                    "在同级目录中下移该项目",
                                    false,
                                    next_sib.is_none(),
                                    false,
                                ) {
                                    move_down_project = Some(project.id);
                                }
                                ui.spacer();
                                if outline_icon_button(
                                    ui,
                                    palette,
                                    IconName::Trash,
                                    "删除项目",
                                    "软删除该项目及其任务",
                                    false,
                                    false,
                                    true,
                                ) {
                                    delete_project = Some(project.id);
                                }
                            });
                        });
                }
            });

        // Execute deferred outline interactions cleanly after layout closure.
        if open_new_project {
            let target_folder = self.default_target_folder_id();
            self.open_outline_editor(
                OutlineEditorMode::CreateProject {
                    folder_id: target_folder,
                },
                String::new(),
            );
            ui.request_repaint();
        } else if open_new_folder {
            let target_folder = self.default_target_folder_id();
            self.open_outline_editor(
                OutlineEditorMode::CreateFolder {
                    parent_folder_id: target_folder,
                },
                String::new(),
            );
            ui.request_repaint();
        } else if let Some((fid, title)) = open_rename_folder {
            self.open_outline_editor(OutlineEditorMode::RenameFolder { folder_id: fid }, title);
            ui.request_repaint();
        } else if let Some((pid, title)) = open_rename_project {
            self.open_outline_editor(OutlineEditorMode::RenameProject { project_id: pid }, title);
            ui.request_repaint();
        } else if let Some(fid) = move_up_folder {
            let _ = self.move_folder_up(fid);
        } else if let Some(fid) = move_down_folder {
            let _ = self.move_folder_down(fid);
        } else if let Some(fid) = delete_folder {
            if self.soft_delete_folder(fid) {
                ui.request_repaint();
            }
        } else if let Some(pid) = toggle_flag_project {
            if self.toggle_project_flagged(pid) {
                ui.request_repaint();
            }
        } else if let Some(pid) = move_up_project {
            let _ = self.move_project_up(pid);
        } else if let Some(pid) = move_down_project {
            let _ = self.move_project_down(pid);
        } else if let Some(pid) = delete_project {
            if self.soft_delete_project(pid) {
                ui.request_repaint();
            }
        } else if let Some(action) = row_action {
            match action {
                ProjectOutlineAction::SelectFolder(fid) => self.select_folder(fid),
                ProjectOutlineAction::SelectProject(pid) => self.select_project(pid),
                ProjectOutlineAction::ToggleFolderCollapsed(fid) => {
                    self.toggle_folder_collapsed(fid);
                }
            }
        }
    }

    fn render_tags_outline(&mut self, ui: &mut Ui<'_>, palette: &Palette, width: f32) {
        let mut open_new_root_tag = false;
        let mut open_new_child_tag = false;
        let mut open_rename_tag: Option<(Uuid, String)> = None;
        let mut toggle_status_tag: Option<Uuid> = None;
        let mut move_up_tag: Option<Uuid> = None;
        let mut move_down_tag: Option<Uuid> = None;
        let mut delete_tag: Option<Uuid> = None;
        let mut row_action: Option<TagOutlineAction> = None;

        let rows = flatten_tag_outline(&self.tags, &self.collapsed_tag_ids);
        let tag_accent = BuiltInView::Tags.accent_color(palette.is_dark);
        let has_selected_tag = self.selected_tag_id.is_some();

        ui.column()
            .w(width)
            .h_fill()
            .bg(palette.outline_bg)
            .overflow_hidden()
            .children(|ui| {
                // Outline header: title + "+ 新建根标签" & "+ 新建子标签"
                ui.row()
                    .w_fill()
                    .px(12)
                    .py(10)
                    .gap(4)
                    .items_center()
                    .bg(palette.outline_header_bg)
                    .children(|ui| {
                        ui.text("标签树")
                            .text_size(12)
                            .font_semibold()
                            .text_color(palette.text_secondary)
                            .w_fill()
                            .truncate();

                        if outline_icon_button(
                            ui,
                            palette,
                            IconName::Plus,
                            "新建根标签",
                            "新建根级标签",
                            matches!(
                                self.outline_editor.as_ref().map(|e| &e.mode),
                                Some(OutlineEditorMode::CreateTag {
                                    parent_tag_id: None
                                })
                            ),
                            false,
                            false,
                        ) {
                            open_new_root_tag = true;
                        }
                        if outline_icon_button(
                            ui,
                            palette,
                            IconName::ListTree,
                            "新建子标签",
                            "在当前选中标签下新建子标签",
                            matches!(
                                self.outline_editor.as_ref().map(|e| &e.mode),
                                Some(OutlineEditorMode::CreateTag {
                                    parent_tag_id: Some(_)
                                })
                            ),
                            !has_selected_tag,
                            false,
                        ) {
                            open_new_child_tag = true;
                        }
                    });
                ui.container(Style::default().w_fill().h(1).bg(palette.outline_divider));

                // Optional inline create/rename form for tags
                if matches!(
                    self.outline_editor.as_ref().map(|e| &e.mode),
                    Some(OutlineEditorMode::CreateTag { .. } | OutlineEditorMode::RenameTag { .. })
                ) {
                    self.render_outline_inline_editor(ui, palette);
                    ui.container(Style::default().w_fill().h(1).bg(palette.outline_divider));
                }

                // Scrollable hierarchical tag tree
                ui.scroll().fill().children(|ui| {
                    if rows.is_empty() {
                        ui.column().w_fill().p(14).gap(6).children(|ui| {
                            ui.text("暂无标签")
                                .text_size(12)
                                .font_medium()
                                .text_color(palette.text_secondary);
                            ui.text("点击上方 + 新建根标签，按场景、人物或精力横向归类任务。")
                                .text_size(11)
                                .text_color(palette.text_muted);
                        });
                        return;
                    }

                    ui.column().w_fill().px(6).py(6).gap(2).children(|ui| {
                        for row in &rows {
                            let Some(summary) = self.tags.iter().find(|s| s.tag.id == row.tag_id)
                            else {
                                continue;
                            };
                            let tag = &summary.tag;
                            let selected = self.selected_tag_id == Some(tag.id);
                            let is_on_hold = tag.status == TagStatus::OnHold;
                            let indent = (row.depth.min(5) as f32) * 14.0;
                            let mut chevron_clicked = false;

                            let (_, resp) = ui.key(("tag", tag.id), |ui| {
                                ui.row()
                                    .w_fill()
                                    .pl(6.0 + indent)
                                    .pr(8)
                                    .py(5)
                                    .gap(4)
                                    .items_center()
                                    .rounded(6)
                                    .when(selected, |s| s.bg(palette.outline_selected_tags_bg))
                                    .when(!selected, |s| s.hover(|h| h.bg(palette.outline_hover)))
                                    .children_with_response(|ui| {
                                        if row.has_children {
                                            let toggle_label = if row.collapsed {
                                                format!("展开标签：{}", tag.title)
                                            } else {
                                                format!("折叠标签：{}", tag.title)
                                            };
                                            if chevron_toggle_button(
                                                ui,
                                                palette,
                                                row.collapsed,
                                                &toggle_label,
                                            ) {
                                                chevron_clicked = true;
                                            }
                                        } else {
                                            ui.container(Style::default().w(18).h(18));
                                        }

                                        ui.icon(IconName::Tag).size(13).text_color(if is_on_hold {
                                            palette.status_on_hold
                                        } else {
                                            tag_accent
                                        });

                                        ui.text(&tag.title)
                                            .text_size(13)
                                            .when(selected, |t| t.font_semibold())
                                            .text_color(if is_on_hold && !selected {
                                                palette.text_muted
                                            } else {
                                                palette.text_primary
                                            })
                                            .w_fill()
                                            .truncate();

                                        if is_on_hold {
                                            ui.row()
                                                .px(4)
                                                .py(1)
                                                .bg(palette.status_on_hold.alpha(0.16))
                                                .rounded(4)
                                                .children(|ui| {
                                                    ui.text("搁置")
                                                        .text_size(10)
                                                        .text_color(palette.status_on_hold);
                                                });
                                        }

                                        if summary.active_task_count > 0 {
                                            ui.row()
                                                .px(5)
                                                .py(1)
                                                .bg(palette.outline_badge_bg)
                                                .rounded(999)
                                                .children(|ui| {
                                                    ui.text(summary.active_task_count)
                                                        .text_size(10)
                                                        .text_color(palette.text_muted);
                                                });
                                        }
                                    })
                            });
                            if resp.hovered() {
                                ui.set_cursor(CursorIcon::Pointer);
                            }
                            if chevron_clicked {
                                row_action = Some(TagOutlineAction::ToggleTagCollapsed(tag.id));
                            } else if resp.clicked() {
                                row_action = Some(TagOutlineAction::SelectTag(tag.id));
                            }
                        }
                    });
                });

                // Contextual footer action bar for the currently selected tag
                if let Some(summary) = self.selected_tag().cloned() {
                    let tag = &summary.tag;
                    let is_on_hold = tag.status == TagStatus::OnHold;
                    let (prev_sib, next_sib) = tag_sibling_neighbors(&self.tags, tag.id);
                    ui.container(Style::default().w_fill().h(1).bg(palette.outline_divider));
                    ui.column()
                        .w_fill()
                        .px(10)
                        .py(8)
                        .gap(6)
                        .bg(palette.outline_header_bg)
                        .children(|ui| {
                            ui.text(format!(
                                "标签：{} · {}",
                                tag.title,
                                tag_status_label(tag.status)
                            ))
                            .text_size(11)
                            .font_medium()
                            .text_color(palette.text_secondary)
                            .truncate();
                            ui.row().w_fill().gap(2).items_center().children(|ui| {
                                if outline_icon_button(
                                    ui,
                                    palette,
                                    IconName::Edit,
                                    "重命名标签",
                                    "重命名当前选中标签",
                                    false,
                                    false,
                                    false,
                                ) {
                                    open_rename_tag = Some((tag.id, tag.title.clone()));
                                }
                                if outline_icon_button(
                                    ui,
                                    palette,
                                    if is_on_hold {
                                        IconName::Play
                                    } else {
                                        IconName::Pause
                                    },
                                    "切换标签状态",
                                    if is_on_hold {
                                        "恢复标签为活跃状态"
                                    } else {
                                        "将标签切换为搁置状态"
                                    },
                                    is_on_hold,
                                    false,
                                    false,
                                ) {
                                    toggle_status_tag = Some(tag.id);
                                }
                                if outline_icon_button(
                                    ui,
                                    palette,
                                    IconName::ArrowUp,
                                    "上移标签",
                                    "在同级标签中上移",
                                    false,
                                    prev_sib.is_none(),
                                    false,
                                ) {
                                    move_up_tag = Some(tag.id);
                                }
                                if outline_icon_button(
                                    ui,
                                    palette,
                                    IconName::ArrowDown,
                                    "下移标签",
                                    "在同级标签中下移",
                                    false,
                                    next_sib.is_none(),
                                    false,
                                ) {
                                    move_down_tag = Some(tag.id);
                                }
                                ui.spacer();
                                if outline_icon_button(
                                    ui,
                                    palette,
                                    IconName::Trash,
                                    "删除标签",
                                    "软删除该标签（子标签自动上提，任务关联同步清理）",
                                    false,
                                    false,
                                    true,
                                ) {
                                    delete_tag = Some(tag.id);
                                }
                            });
                        });
                }
            });

        // Execute deferred tag outline actions cleanly after layout closure.
        if open_new_root_tag {
            self.open_outline_editor(
                OutlineEditorMode::CreateTag {
                    parent_tag_id: None,
                },
                String::new(),
            );
            ui.request_repaint();
        } else if open_new_child_tag {
            self.open_outline_editor(
                OutlineEditorMode::CreateTag {
                    parent_tag_id: self.selected_tag_id,
                },
                String::new(),
            );
            ui.request_repaint();
        } else if let Some((tid, title)) = open_rename_tag {
            self.open_outline_editor(OutlineEditorMode::RenameTag { tag_id: tid }, title);
            ui.request_repaint();
        } else if let Some(tid) = toggle_status_tag {
            if self.toggle_tag_status(tid) {
                ui.request_repaint();
            }
        } else if let Some(tid) = move_up_tag {
            let _ = self.move_tag_up(tid);
        } else if let Some(tid) = move_down_tag {
            let _ = self.move_tag_down(tid);
        } else if let Some(tid) = delete_tag {
            if self.soft_delete_tag(tid) {
                ui.request_repaint();
            }
        } else if let Some(action) = row_action {
            match action {
                TagOutlineAction::SelectTag(tid) => self.select_tag(tid),
                TagOutlineAction::ToggleTagCollapsed(tid) => self.toggle_tag_collapsed(tid),
            }
        }
    }

    fn render_outline_inline_editor(&mut self, ui: &mut Ui<'_>, palette: &Palette) {
        let Some(mode) = self.outline_editor.as_ref().map(|e| e.mode.clone()) else {
            return;
        };

        let default_folder = self.default_target_folder_id();
        let folder_name_of = |fid: Uuid| -> String {
            self.folders
                .iter()
                .find(|f| f.id == fid)
                .map(|f| f.title.clone())
                .unwrap_or_else(|| "文件夹".to_string())
        };
        let tag_name_of = |tid: Uuid| -> String {
            self.tags
                .iter()
                .find(|s| s.tag.id == tid)
                .map(|s| s.tag.title.clone())
                .unwrap_or_else(|| "标签".to_string())
        };

        let (heading, input_label, placeholder, confirm_label, scope_toggle) = match &mode {
            OutlineEditorMode::CreateFolder { parent_folder_id } => {
                let heading = match parent_folder_id {
                    Some(fid) => format!("在「{}」下新建文件夹", folder_name_of(*fid)),
                    None => "新建根级文件夹".to_string(),
                };
                let toggle = match (parent_folder_id, default_folder) {
                    (Some(_), _) => Some(("改为根级", None)),
                    (None, Some(fid)) => Some(("放入当前目录", Some(fid))),
                    (None, None) => None,
                };
                (heading, "新建文件夹标题", "输入文件夹名称…", "创建", toggle)
            }
            OutlineEditorMode::CreateProject { folder_id } => {
                let heading = match folder_id {
                    Some(fid) => format!("在「{}」下新建项目", folder_name_of(*fid)),
                    None => "新建根级项目".to_string(),
                };
                let toggle = match (folder_id, default_folder) {
                    (Some(_), _) => Some(("改为根级", None)),
                    (None, Some(fid)) => Some(("放入当前目录", Some(fid))),
                    (None, None) => None,
                };
                (heading, "新建项目标题", "输入项目名称…", "创建", toggle)
            }
            OutlineEditorMode::RenameFolder { .. } => (
                "重命名文件夹".to_string(),
                "重命名文件夹输入框",
                "输入新的文件夹名称…",
                "保存",
                None,
            ),
            OutlineEditorMode::RenameProject { .. } => (
                "重命名项目".to_string(),
                "重命名项目输入框",
                "输入新的项目名称…",
                "保存",
                None,
            ),
            OutlineEditorMode::CreateTag { parent_tag_id } => {
                let heading = match parent_tag_id {
                    Some(tid) => format!("在「{}」下新建子标签", tag_name_of(*tid)),
                    None => "新建根标签".to_string(),
                };
                (heading, "新建标签标题", "输入标签名称…", "创建", None)
            }
            OutlineEditorMode::RenameTag { .. } => (
                "重命名标签".to_string(),
                "重命名标签输入框",
                "输入新的标签名称…",
                "保存",
                None,
            ),
        };

        let mut submitted = false;
        let mut cancelled = false;
        let mut next_scope: Option<Option<Uuid>> = None;

        ui.column()
            .w_fill()
            .px(10)
            .py(8)
            .gap(6)
            .bg(palette.stage_bg)
            .children(|ui| {
                ui.row()
                    .w_fill()
                    .gap(4)
                    .items_center()
                    .justify_between()
                    .children(|ui| {
                        ui.text(&heading)
                            .text_size(11)
                            .font_semibold()
                            .text_color(palette.text_secondary)
                            .w_fill()
                            .truncate();

                        if let Some((toggle_text, target_opt)) = scope_toggle
                            && ui
                                .button(toggle_text)
                                .ghost()
                                .small()
                                .aria_label("切换创建位置")
                                .clicked()
                        {
                            next_scope = Some(target_opt);
                        }
                    });

                if let Some(editor) = self.outline_editor.as_mut() {
                    let resp = ui
                        .text_input(&mut editor.draft)
                        .small()
                        .placeholder(placeholder)
                        .aria_label(input_label)
                        .response();
                    if std::mem::take(&mut self.focus_outline_editor_requested) {
                        ui.focus(&resp);
                    }
                    if resp.submitted() {
                        submitted = true;
                    }
                }

                ui.row().w_fill().gap(6).items_center().children(|ui| {
                    if ui
                        .button(confirm_label)
                        .primary()
                        .small()
                        .aria_label("确认大纲编辑")
                        .clicked()
                    {
                        submitted = true;
                    }
                    if ui
                        .button("取消")
                        .outline()
                        .small()
                        .aria_label("取消大纲编辑")
                        .clicked()
                    {
                        cancelled = true;
                    }
                });
            });

        if let Some(target_parent) = next_scope
            && let Some(editor) = self.outline_editor.as_mut()
        {
            match &mut editor.mode {
                OutlineEditorMode::CreateFolder { parent_folder_id } => {
                    *parent_folder_id = target_parent;
                }
                OutlineEditorMode::CreateProject { folder_id } => {
                    *folder_id = target_parent;
                }
                _ => {}
            }
        }
        if submitted && self.submit_outline_editor() {
            ui.request_repaint();
        } else if cancelled {
            self.cancel_outline_editor();
            self.last_error = None;
        }
    }

    fn render_stage_and_inspector(
        &mut self,
        ui: &mut Ui<'_>,
        palette: &Palette,
        available_width: f32,
        now_local: NaiveDateTime,
    ) {
        if !self.show_inspector {
            self.render_stage(ui, palette, now_local);
            return;
        }

        let max_stage = compute_stage_max_width(available_width);
        let initial_stage_width = compute_stage_width(available_width, self.inspector_width);
        let mut stage_width = initial_stage_width;

        // `STAGE_MIN_WIDTH == INSPECTOR_MIN_WIDTH` keeps CPUI's symmetric `Resizable` clamp exact
        // across every viewport width (including 2K/4K widescreen), preventing pointer-release jump.
        ui.resizable(&mut stage_width)
            .min(STAGE_MIN_WIDTH)
            .max(max_stage)
            .first(|ui| {
                self.render_stage(ui, palette, now_local);
            })
            .second(|ui| {
                self.render_inspector(ui, palette, now_local);
            });

        if (stage_width - initial_stage_width).abs() > f32::EPSILON
            && available_width >= STAGE_MIN_WIDTH + DIVIDER_WIDTH + INSPECTOR_MIN_WIDTH
        {
            let max_inspector = compute_inspector_max_width(available_width);
            self.inspector_width = (available_width - DIVIDER_WIDTH - stage_width)
                .clamp(INSPECTOR_MIN_WIDTH, max_inspector);
        }
    }

    fn render_stage(&mut self, ui: &mut Ui<'_>, palette: &Palette, now_local: NaiveDateTime) {
        let searching = self.is_searching();
        let view = self.active_view;
        let selected_project = (!searching && view == BuiltInView::Projects)
            .then(|| self.selected_project().cloned())
            .flatten();
        let selected_folder =
            (!searching && view == BuiltInView::Projects && selected_project.is_none())
                .then(|| self.selected_folder().cloned())
                .flatten();
        let selected_tag = (!searching && view == BuiltInView::Tags)
            .then(|| self.selected_tag().cloned())
            .flatten();

        let show_quick_capture = searching
            || matches!(view, BuiltInView::Inbox | BuiltInView::Flagged)
            || selected_project.is_some()
            || selected_tag.is_some();

        let has_selected_task = self.selected_task().is_some();
        let can_move_up = self.can_move_selected_up();
        let can_move_down = self.can_move_selected_down();

        let mut move_up_clicked = false;
        let mut move_down_clicked = false;
        let mut delete_clicked = false;
        let mut clear_search_clicked = false;
        let mut quick_submitted = false;

        // Deferred project & tag stage header actions
        let mut start_edit_project_title: Option<(Uuid, String)> = None;
        let mut commit_project_title: Option<Uuid> = None;
        let mut cancel_project_title = false;
        let mut start_edit_project_note: Option<(Uuid, String)> = None;
        let mut commit_project_note: Option<Uuid> = None;
        let mut cancel_project_note = false;
        let mut set_project_status_req: Option<(Uuid, ProjectStatus)> = None;
        let mut toggle_project_flag_req: Option<Uuid> = None;
        let mut toggle_tag_status_req: Option<Uuid> = None;
        let mut cta_create_project_in: Option<Option<Uuid>> = None;
        let mut cta_create_folder_in: Option<Option<Uuid>> = None;
        let mut cta_create_root_tag = false;
        let mut dismiss_error = false;

        ui.column().fill().bg(palette.stage_bg).children(|ui| {
            // ---------------------------------------------------------------
            // 1. Contextual stage header
            // ---------------------------------------------------------------
            if let Some(summary) = &selected_project {
                let project = &summary.project;
                let project_accent = BuiltInView::Projects.accent_color(palette.is_dark);
                let breadcrumb = folder_breadcrumb_path(&self.folders, project.folder_id);
                let breadcrumb_text = if breadcrumb.is_empty() {
                    "根目录".to_string()
                } else {
                    breadcrumb.join(" / ")
                };

                ui.column()
                    .w_fill()
                    .px(24)
                    .pt(14)
                    .pb(10)
                    .gap(8)
                    .children(|ui| {
                        // Breadcrumb path
                        ui.row().w_fill().gap(5).items_center().children(|ui| {
                            ui.icon(IconName::Folder)
                                .size(12)
                                .text_color(palette.text_muted);
                            ui.text(&breadcrumb_text)
                                .text_size(11)
                                .text_color(palette.text_muted)
                                .truncate();
                        });

                        // Blue project title (or inline title editor) + project flag & task controls
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            if self.editing_project_title == Some(project.id) {
                                let title_resp = ui
                                    .text_input(&mut self.project_title_draft)
                                    .small()
                                    .placeholder("输入项目标题…")
                                    .aria_label("项目标题输入框")
                                    .response();
                                if std::mem::take(&mut self.focus_project_title_requested) {
                                    ui.focus(&title_resp);
                                }
                                if title_resp.submitted() {
                                    commit_project_title = Some(project.id);
                                }
                                if ui
                                    .button("保存")
                                    .primary()
                                    .small()
                                    .aria_label("保存项目标题")
                                    .clicked()
                                {
                                    commit_project_title = Some(project.id);
                                }
                                if ui
                                    .button("取消")
                                    .outline()
                                    .small()
                                    .aria_label("取消编辑项目标题")
                                    .clicked()
                                {
                                    cancel_project_title = true;
                                }
                            } else {
                                let title_resp = ui
                                    .text(&project.title)
                                    .text_size(24)
                                    .font_bold()
                                    .text_color(project_accent)
                                    .w_fill()
                                    .truncate()
                                    .response();
                                if title_resp.double_clicked() {
                                    start_edit_project_title =
                                        Some((project.id, project.title.clone()));
                                }

                                if outline_icon_button(
                                    ui,
                                    palette,
                                    IconName::Edit,
                                    "编辑项目标题",
                                    "就地编辑项目标题",
                                    false,
                                    false,
                                    false,
                                ) {
                                    start_edit_project_title =
                                        Some((project.id, project.title.clone()));
                                }
                            }

                            if project_flag_button(
                                ui,
                                palette,
                                project.flagged,
                                &project.title,
                                "切换当前项目旗标",
                            ) {
                                toggle_project_flag_req = Some(project.id);
                            }

                            if has_selected_task {
                                ui.row().gap(2).items_center().children(|ui| {
                                    if stage_action_icon_button(
                                        ui,
                                        palette,
                                        IconName::ArrowUp,
                                        "上移任务",
                                        "上移当前选中任务 (Ctrl+Shift+Up)",
                                        !can_move_up,
                                        false,
                                    ) {
                                        move_up_clicked = true;
                                    }
                                    if stage_action_icon_button(
                                        ui,
                                        palette,
                                        IconName::ArrowDown,
                                        "下移任务",
                                        "下移当前选中任务 (Ctrl+Shift+Down)",
                                        !can_move_down,
                                        false,
                                    ) {
                                        move_down_clicked = true;
                                    }
                                    if stage_action_icon_button(
                                        ui,
                                        palette,
                                        IconName::Trash,
                                        "删除任务",
                                        "删除当前选中任务 (Delete)",
                                        false,
                                        true,
                                    ) {
                                        delete_clicked = true;
                                    }
                                });
                            }
                        });

                        // Project status switcher + defer/due schedule summary + count
                        ui.flow()
                            .w_fill()
                            .gap_x(8)
                            .gap_y(6)
                            .items_center()
                            .children(|ui| {
                                for status in PROJECT_STATUSES {
                                    let active = project.status == status;
                                    let label = project_status_label(status);
                                    let aria = format!("项目状态：{label}");
                                    let btn = ui.button(label).small().aria_label(&aria);
                                    let clicked = if active {
                                        btn.primary().clicked()
                                    } else {
                                        btn.outline().clicked()
                                    };
                                    if clicked && !active {
                                        set_project_status_req = Some((project.id, status));
                                    }
                                }

                                let ref_year = now_local.year();
                                if let Some(defer) = &project.defer_at {
                                    let text = format!(
                                        "推迟 {}",
                                        format_compact_schedule(defer, "00:00", ref_year)
                                    );
                                    let _ = meta_inline_item(
                                        ui,
                                        IconName::Clock,
                                        &text,
                                        palette.text_secondary,
                                        false,
                                    );
                                }
                                if let Some(due) = &project.due_at {
                                    let overdue = matches!(
                                        project.status,
                                        ProjectStatus::Active | ProjectStatus::OnHold
                                    ) && due.to_naive() < now_local;
                                    let text = format!(
                                        "截止 {}",
                                        format_compact_schedule(due, "23:59", ref_year)
                                    );
                                    let _ = meta_inline_item(
                                        ui,
                                        IconName::Calendar,
                                        &text,
                                        if overdue {
                                            palette.overdue
                                        } else {
                                            palette.text_secondary
                                        },
                                        overdue,
                                    );
                                }

                                let count_label = if self.include_closed {
                                    format!("{} 个动作 · 含已完成/已放弃", self.tasks.len())
                                } else {
                                    format!("{} 个剩余动作", summary.remaining_task_count)
                                };
                                ui.text(&count_label)
                                    .text_size(12)
                                    .text_color(palette.text_muted);
                            });

                        // Inline project note preview or multiline note editor
                        if self.editing_project_note == Some(project.id) {
                            ui.column().w_fill().gap(6).children(|ui| {
                                let note_resp = ui
                                    .textarea(&mut self.project_note_draft)
                                    .multiline(2)
                                    .placeholder("输入项目备注（清空后保存可清除备注）…")
                                    .aria_label("项目备注输入框")
                                    .response();
                                if std::mem::take(&mut self.focus_project_note_requested) {
                                    ui.focus(&note_resp);
                                }
                                ui.row().gap(6).items_center().children(|ui| {
                                    if ui
                                        .button("保存备注")
                                        .primary()
                                        .small()
                                        .aria_label("保存项目备注")
                                        .clicked()
                                    {
                                        commit_project_note = Some(project.id);
                                    }
                                    if ui
                                        .button("取消")
                                        .outline()
                                        .small()
                                        .aria_label("取消编辑项目备注")
                                        .clicked()
                                    {
                                        cancel_project_note = true;
                                    }
                                });
                            });
                        } else {
                            let note_preview = project
                                .note
                                .as_deref()
                                .map(str::trim)
                                .filter(|s| !s.is_empty());
                            ui.row()
                                .w_fill()
                                .px(10)
                                .py(6)
                                .gap(8)
                                .items_center()
                                .bg(palette.row_hover)
                                .rounded(6)
                                .children(|ui| {
                                    ui.icon(IconName::FileText)
                                        .size(13)
                                        .text_color(palette.text_muted);
                                    match note_preview {
                                        Some(text) => {
                                            ui.text(text)
                                                .text_size(12)
                                                .text_color(palette.text_secondary)
                                                .w_fill()
                                                .truncate();
                                        }
                                        None => {
                                            ui.text("添加项目备注…")
                                                .text_size(12)
                                                .text_color(palette.text_muted)
                                                .w_fill()
                                                .truncate();
                                        }
                                    }
                                    if ui
                                        .button(if note_preview.is_some() {
                                            "编辑备注"
                                        } else {
                                            "添加备注"
                                        })
                                        .ghost()
                                        .small()
                                        .aria_label("编辑项目备注")
                                        .clicked()
                                    {
                                        start_edit_project_note = Some((
                                            project.id,
                                            project.note.clone().unwrap_or_default(),
                                        ));
                                    }
                                });
                        }
                    });
            } else if let Some(summary) = &selected_tag {
                let tag = &summary.tag;
                let tag_accent = BuiltInView::Tags.accent_color(palette.is_dark);
                let ancestors = tag_ancestor_breadcrumb_path(&self.tags, tag.id);
                let is_on_hold = tag.status == TagStatus::OnHold;
                let count_subtitle = if self.include_closed {
                    format!("{} 个关联任务 · 含已完成/已放弃", self.tasks.len())
                } else {
                    format!("{} 个关联活跃任务", summary.active_task_count)
                };

                ui.column()
                    .w_fill()
                    .px(24)
                    .pt(14)
                    .pb(10)
                    .gap(4)
                    .children(|ui| {
                        if !ancestors.is_empty() {
                            ui.row().w_fill().gap(5).items_center().children(|ui| {
                                ui.icon(IconName::Tag)
                                    .size(12)
                                    .text_color(palette.text_muted);
                                ui.text(ancestors.join(" / "))
                                    .text_size(11)
                                    .text_color(palette.text_muted)
                                    .truncate();
                            });
                        }

                        ui.row().w_fill().gap(10).items_center().children(|ui| {
                            ui.column().w_fill().gap(2).children(|ui| {
                                ui.row().w_fill().gap(8).items_center().children(|ui| {
                                    ui.text(&tag.title)
                                        .text_size(24)
                                        .font_bold()
                                        .text_color(tag_accent)
                                        .truncate();
                                    let status_btn_label = if is_on_hold {
                                        "状态：搁置"
                                    } else {
                                        "状态：活跃"
                                    };
                                    let btn = ui
                                        .button(status_btn_label)
                                        .small()
                                        .aria_label("切换当前标签状态");
                                    let clicked = if is_on_hold {
                                        btn.outline().clicked()
                                    } else {
                                        btn.ghost().clicked()
                                    };
                                    if clicked {
                                        toggle_tag_status_req = Some(tag.id);
                                    }
                                });
                                ui.text(&count_subtitle)
                                    .text_size(12)
                                    .text_color(palette.text_muted)
                                    .truncate();
                            });

                            if has_selected_task {
                                ui.row().gap(2).items_center().children(|ui| {
                                    if stage_action_icon_button(
                                        ui,
                                        palette,
                                        IconName::ArrowUp,
                                        "上移任务",
                                        "上移当前选中任务 (Ctrl+Shift+Up)",
                                        !can_move_up,
                                        false,
                                    ) {
                                        move_up_clicked = true;
                                    }
                                    if stage_action_icon_button(
                                        ui,
                                        palette,
                                        IconName::ArrowDown,
                                        "下移任务",
                                        "下移当前选中任务 (Ctrl+Shift+Down)",
                                        !can_move_down,
                                        false,
                                    ) {
                                        move_down_clicked = true;
                                    }
                                    if stage_action_icon_button(
                                        ui,
                                        palette,
                                        IconName::Trash,
                                        "删除任务",
                                        "删除当前选中任务 (Delete)",
                                        false,
                                        true,
                                    ) {
                                        delete_clicked = true;
                                    }
                                });
                            }
                        });
                    });
            } else {
                // Default stage header (Inbox, Flagged, Search, or Projects/Tags without active leaf)
                let heading_color = if searching {
                    if palette.is_dark {
                        Color::hex(0x53A8FF)
                    } else {
                        COLOR_PROJECTS
                    }
                } else {
                    view.accent_color(palette.is_dark)
                };
                let heading_title = if searching {
                    "搜索结果".to_string()
                } else if let Some(folder) = &selected_folder {
                    folder.title.clone()
                } else {
                    view.label().to_string()
                };
                let subtitle = if searching {
                    let trimmed = self.search_query.trim();
                    if self.include_closed {
                        format!(
                            "找到 {} 个匹配任务（关键词：「{trimmed}」· 含已完成/已放弃）",
                            self.tasks.len()
                        )
                    } else {
                        format!(
                            "找到 {} 个匹配任务（关键词：「{trimmed}」）",
                            self.tasks.len()
                        )
                    }
                } else if let Some(folder) = &selected_folder {
                    let path = folder_breadcrumb_path(&self.folders, Some(folder.id));
                    let direct_projects = self
                        .projects
                        .iter()
                        .filter(|s| s.project.folder_id == Some(folder.id))
                        .count();
                    format!("文件夹路径：{} · 直接包含 {direct_projects} 个项目", path.join(" / "))
                } else {
                    let display_count = match view {
                        BuiltInView::Projects => self.projects.len(),
                        BuiltInView::Tags => self.tags.len(),
                        BuiltInView::Inbox | BuiltInView::Flagged => self.tasks.len(),
                    };
                    view.count_subtitle(display_count, self.include_closed)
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
                            ui.text(&heading_title)
                                .text_size(24)
                                .font_bold()
                                .text_color(heading_color)
                                .truncate();
                            ui.text(&subtitle)
                                .text_size(12)
                                .text_color(palette.text_muted)
                                .truncate();
                        });

                        if searching && ui.button("清除搜索").outline().small().clicked() {
                            clear_search_clicked = true;
                        }

                        if has_selected_task {
                            ui.row().gap(2).items_center().children(|ui| {
                                if stage_action_icon_button(
                                    ui,
                                    palette,
                                    IconName::ArrowUp,
                                    "上移任务",
                                    "上移当前选中任务 (Ctrl+Shift+Up)",
                                    !can_move_up,
                                    false,
                                ) {
                                    move_up_clicked = true;
                                }
                                if stage_action_icon_button(
                                    ui,
                                    palette,
                                    IconName::ArrowDown,
                                    "下移任务",
                                    "下移当前选中任务 (Ctrl+Shift+Down)",
                                    !can_move_down,
                                    false,
                                ) {
                                    move_down_clicked = true;
                                }
                                if stage_action_icon_button(
                                    ui,
                                    palette,
                                    IconName::Trash,
                                    "删除任务",
                                    "删除当前选中任务 (Delete)",
                                    false,
                                    true,
                                ) {
                                    delete_clicked = true;
                                }
                            });
                        }
                    });
            }

            // ---------------------------------------------------------------
            // 2. Context-aware inline quick-capture bar & friendly error banner
            // ---------------------------------------------------------------
            if show_quick_capture || self.last_error.is_some() {
                let quick_placeholder = if searching {
                    "快速收集新任务到收件箱… 按 Enter 创建".to_string()
                } else if let Some(summary) = &selected_project {
                    format!(
                        "快速添加动作到「{}」… 输入标题按 Enter 立即创建",
                        summary.project.title
                    )
                } else if let Some(summary) = &selected_tag {
                    format!(
                        "快速添加带「{}」标签的动作… 按 Enter 立即创建",
                        summary.tag.title
                    )
                } else {
                    match view {
                        BuiltInView::Inbox => {
                            "快速收集到收件箱… 输入标题按 Enter 立即创建".to_string()
                        }
                        BuiltInView::Flagged => {
                            "快速添加已标注动作… 按 Enter 立即创建（默认带旗标）".to_string()
                        }
                        BuiltInView::Projects | BuiltInView::Tags => {
                            "快速收集新任务到收件箱… 按 Enter 立即创建".to_string()
                        }
                    }
                };

                ui.column().w_fill().px(24).pb(10).gap(8).children(|ui| {
                    if show_quick_capture {
                        let qc_resp = ui
                            .text_input(&mut self.quick_capture_draft)
                            .icon(IconName::Plus)
                            .placeholder(&quick_placeholder)
                            .clearable()
                            .aria_label("快速收集任务标题")
                            .response();

                        if std::mem::take(&mut self.focus_quick_capture_requested) {
                            ui.focus(&qc_resp);
                        }
                        if qc_resp.submitted() {
                            quick_submitted = true;
                        }
                    }

                    if let Some(err) = &self.last_error {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            ui.column().w_fill().children(|ui| {
                                ui.alert(err).danger().title("操作提示");
                            });
                            if outline_icon_button(
                                ui,
                                palette,
                                IconName::Close,
                                "关闭错误提示",
                                "关闭提示",
                                false,
                                false,
                                false,
                            ) {
                                dismiss_error = true;
                            }
                        });
                    }
                });
            }

            if quick_submitted && self.submit_quick_capture().is_some() {
                ui.request_repaint();
            }

            // ---------------------------------------------------------------
            // 3. Scrollable task list or contextual empty-state card
            // ---------------------------------------------------------------
            let mut row_action: Option<TaskRowAction> = None;
            let mut empty_clear_search = false;

            ui.scroll().fill().children(|ui| {
                if !searching && view == BuiltInView::Projects && selected_project.is_none() {
                    if let Some(folder) = &selected_folder {
                        ui.empty(format!("文件夹「{}」", folder.title))
                            .icon(IconName::FolderOpen)
                            .description(
                                "在左侧项目大纲中选择子项目查看任务，或直接在此文件夹下创建新项目或子文件夹。",
                            )
                            .children(|ui| {
                                ui.flow().gap(8).items_center().children(|ui| {
                                    if ui
                                        .button("在此文件夹新建项目")
                                        .primary()
                                        .small()
                                        .aria_label("在此文件夹新建项目")
                                        .clicked()
                                    {
                                        cta_create_project_in = Some(Some(folder.id));
                                    }
                                    if ui
                                        .button("新建子文件夹")
                                        .outline()
                                        .small()
                                        .aria_label("在此文件夹新建子文件夹")
                                        .clicked()
                                    {
                                        cta_create_folder_in = Some(Some(folder.id));
                                    }
                                });
                            });
                    } else {
                        ui.empty("开始创建你的首个项目")
                            .icon(IconName::Folders)
                            .description(
                                "项目按文件夹组织多步骤目标，项目的截止日期与旗标会自动向下继承至子任务。",
                            )
                            .children(|ui| {
                                ui.flow().gap(8).items_center().children(|ui| {
                                    if ui
                                        .button("新建首个项目")
                                        .primary()
                                        .small()
                                        .aria_label("新建首个项目")
                                        .clicked()
                                    {
                                        cta_create_project_in = Some(None);
                                    }
                                    if ui
                                        .button("新建文件夹")
                                        .outline()
                                        .small()
                                        .aria_label("新建首个文件夹")
                                        .clicked()
                                    {
                                        cta_create_folder_in = Some(None);
                                    }
                                });
                            });
                    }
                    return;
                }

                if !searching && view == BuiltInView::Tags && selected_tag.is_none() {
                    ui.empty("创建你的首个标签")
                        .icon(IconName::Tag)
                        .description(
                            "标签支持层级树结构，可用于按场景、人物或精力横向归类与筛选任务。",
                        )
                        .children(|ui| {
                            if ui
                                .button("新建首个标签")
                                .primary()
                                .small()
                                .aria_label("新建首个标签")
                                .clicked()
                            {
                                cta_create_root_tag = true;
                            }
                        });
                    return;
                }

                if self.tasks.is_empty() {
                    if searching {
                        ui.empty("未找到匹配任务")
                            .icon(IconName::Search)
                            .description(
                                "尝试更换关键词，或点击顶部「显示」按钮包含已完成/已放弃任务。",
                            )
                            .children(|ui| {
                                if ui.button("清除搜索").outline().small().clicked() {
                                    empty_clear_search = true;
                                }
                            });
                    } else if let Some(summary) = &selected_project {
                        ui.empty(format!("「{}」暂无动作", summary.project.title))
                            .icon(IconName::Folders)
                            .description(
                                "在上方快速收集栏输入标题按回车，或点击顶部「新建动作」(Ctrl+N) 自动归属到本项目。",
                            );
                    } else if let Some(summary) = &selected_tag {
                        ui.empty(format!("标签「{}」暂无关联任务", summary.tag.title))
                            .icon(IconName::Tag)
                            .description(
                                "在上方快速收集栏输入标题按回车，或点击顶部「新建动作」(Ctrl+N) 自动打上该标签。",
                            );
                    } else {
                        ui.empty(view.empty_title())
                            .icon(view.icon())
                            .description(view.empty_description());
                    }
                    return;
                }

                ui.column()
                    .w_fill()
                    .px(16)
                    .pt(2)
                    .pb(20)
                    .gap(2)
                    .children(|ui| {
                        let total = self.tasks.len();
                        for idx in 0..total {
                            let item = &self.tasks[idx];
                            let selected = self.selected_task_id == Some(item.task.id);
                            let next_selected = idx + 1 < total
                                && self.selected_task_id == Some(self.tasks[idx + 1].task.id);

                            let action = ui.key(item.task.id, |ui| {
                                render_task_row(ui, palette, item, selected, now_local)
                            });
                            if row_action.is_none() && action.is_some() {
                                row_action = action;
                            }

                            if !selected && !next_selected && idx + 1 < total {
                                ui.row().w_fill().px(14).children(|ui| {
                                    ui.container(
                                        Style::default().w_fill().h(1).bg(palette.row_divider),
                                    );
                                });
                            }
                        }
                    });
            });

            if empty_clear_search {
                clear_search_clicked = true;
            }

            // Execute deferred task row actions cleanly outside scroll/item borrows.
            if let Some(action) = row_action {
                match action {
                    TaskRowAction::Select(id) => {
                        self.selected_task_id = Some(id);
                    }
                    TaskRowAction::ToggleComplete(id) => {
                        if self.toggle_task_completion(id) {
                            ui.request_repaint();
                        }
                    }
                    TaskRowAction::ToggleFlag(id) => {
                        if self.toggle_task_flagged(id) {
                            ui.request_repaint();
                        }
                    }
                }
            }
        });

        // Execute deferred stage header & CTA actions.
        if dismiss_error {
            self.last_error = None;
        }
        if clear_search_clicked {
            self.clear_search();
        }
        if let Some((pid, current_title)) = start_edit_project_title {
            self.editing_project_title = Some(pid);
            self.project_title_draft = current_title;
            self.focus_project_title_requested = true;
            ui.request_repaint();
        }
        if let Some(pid) = commit_project_title {
            let next_title = self.project_title_draft.trim().to_string();
            if self.rename_project(pid, next_title) {
                self.editing_project_title = None;
                self.project_title_draft.clear();
                ui.request_repaint();
            }
        }
        if cancel_project_title {
            self.editing_project_title = None;
            self.project_title_draft.clear();
        }
        if let Some((pid, current_note)) = start_edit_project_note {
            self.editing_project_note = Some(pid);
            self.project_note_draft = current_note;
            self.focus_project_note_requested = true;
            ui.request_repaint();
        }
        if let Some(pid) = commit_project_note {
            let next_note = self.project_note_draft.clone();
            if self.update_project_note(pid, next_note) {
                self.editing_project_note = None;
                self.project_note_draft.clear();
                ui.request_repaint();
            }
        }
        if cancel_project_note {
            self.editing_project_note = None;
            self.project_note_draft.clear();
        }
        if let Some((pid, status)) = set_project_status_req
            && self.set_project_status(pid, status)
        {
            ui.request_repaint();
        }
        if let Some(pid) = toggle_project_flag_req
            && self.toggle_project_flagged(pid)
        {
            ui.request_repaint();
        }
        if let Some(tid) = toggle_tag_status_req
            && self.toggle_tag_status(tid)
        {
            ui.request_repaint();
        }
        if let Some(folder_opt) = cta_create_project_in {
            self.show_sidebar = true;
            self.open_outline_editor(
                OutlineEditorMode::CreateProject {
                    folder_id: folder_opt,
                },
                String::new(),
            );
            ui.request_repaint();
        }
        if let Some(parent_opt) = cta_create_folder_in {
            self.show_sidebar = true;
            self.open_outline_editor(
                OutlineEditorMode::CreateFolder {
                    parent_folder_id: parent_opt,
                },
                String::new(),
            );
            ui.request_repaint();
        }
        if cta_create_root_tag {
            self.show_sidebar = true;
            self.open_outline_editor(
                OutlineEditorMode::CreateTag {
                    parent_tag_id: None,
                },
                String::new(),
            );
            ui.request_repaint();
        }
        if move_up_clicked {
            let _ = self.move_selected_task_up();
        }
        if move_down_clicked {
            let _ = self.move_selected_task_down();
        }
        if delete_clicked && self.soft_delete_selected_task() {
            ui.request_repaint();
        }
    }

    fn render_inspector(&self, ui: &mut Ui<'_>, palette: &Palette, now_local: NaiveDateTime) {
        ui.column().fill().bg(palette.inspector_bg).children(|ui| {
            ui.scroll().fill().children(|ui| {
                ui.column().w_fill().p(14).gap(12).children(|ui| {
                    if let Some(item) = self.selected_task() {
                        render_selected_task_inspector(ui, palette, item, now_local);
                    } else {
                        render_empty_inspector(ui, palette, &self.counts, &self.journal_mode);
                    }
                });
            });
        });
    }
}

fn render_task_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    item: &TaskItemView,
    selected: bool,
    now_local: NaiveDateTime,
) -> Option<TaskRowAction> {
    let task = &item.task;
    let status = task.lifecycle_status();
    let is_closed = status != TaskLifecycleStatus::Active;
    let overdue = is_task_overdue(task, item.effective.effective_due_at.as_ref(), now_local);
    let has_note = first_note_line(task.note.as_deref()).is_some();

    let mut action: Option<TaskRowAction> = None;

    if selected {
        let (bubble_clicked, card_resp) = ui
            .column()
            .w_fill()
            .px(14)
            .py(10)
            .gap(5)
            .bg(palette.selected_card_bg)
            .rounded(8)
            .children_with_response(|ui| {
                let mut bubble = false;

                // Row 1: completion circle + bold title + note indicator + flag button
                ui.row().w_fill().gap(10).items_center().children(|ui| {
                    if completion_circle_button(
                        ui,
                        palette,
                        task,
                        item.effective.effective_flagged,
                        overdue,
                    ) {
                        action = Some(TaskRowAction::ToggleComplete(task.id));
                    }

                    let title_color = if is_closed {
                        palette.selected_placeholder_fg
                    } else {
                        palette.selected_card_fg
                    };
                    ui.text(&task.title)
                        .text_size(14)
                        .font_bold()
                        .text_color(title_color)
                        .w_fill()
                        .truncate();

                    if is_closed {
                        let status_chip = match status {
                            TaskLifecycleStatus::Completed => "已完成",
                            TaskLifecycleStatus::Dropped => "已放弃",
                            TaskLifecycleStatus::Active => "",
                        };
                        ui.text(status_chip)
                            .text_size(11)
                            .text_color(palette.selected_placeholder_fg);
                    }

                    if !task.flagged && item.effective.inherited_flagged {
                        bubble |= inherited_flag_chip(ui, palette, true);
                    }

                    if note_indicator_icon(ui, palette, has_note, true) {
                        bubble = true;
                    }

                    if flag_button(ui, palette, task, &item.effective) {
                        action = Some(TaskRowAction::ToggleFlag(task.id));
                    }
                });

                // Row 2: inline compact metadata (project, tags, due/defer dates)
                ui.flow()
                    .w_fill()
                    .pl(32)
                    .gap_x(12)
                    .gap_y(3)
                    .items_center()
                    .children(|ui| {
                        let (proj_label, proj_color) = match item.project_title.as_deref() {
                            Some(title) => (title, palette.selected_meta_fg),
                            None => ("项目", palette.selected_placeholder_fg),
                        };
                        bubble |=
                            meta_inline_item(ui, IconName::Folders, proj_label, proj_color, false);

                        let (tags_label, tags_color) = if item.tags.is_empty() {
                            ("标签".to_string(), palette.selected_placeholder_fg)
                        } else {
                            let joined = item
                                .tags
                                .iter()
                                .map(|t| t.title.as_str())
                                .collect::<Vec<_>>()
                                .join("、");
                            (joined, palette.selected_meta_fg)
                        };
                        bubble |=
                            meta_inline_item(ui, IconName::Tag, &tags_label, tags_color, false);

                        let ref_year = now_local.year();
                        if let Some(due) = &item.effective.effective_due_at {
                            let formatted = format_compact_schedule(due, "23:59", ref_year);
                            let (due_color, due_bold) = if overdue {
                                (palette.overdue, true)
                            } else {
                                (palette.selected_meta_fg, false)
                            };
                            bubble |= meta_inline_item(
                                ui,
                                IconName::Calendar,
                                &formatted,
                                due_color,
                                due_bold,
                            );
                        }
                        if let Some(defer) = &item.effective.effective_defer_at {
                            let formatted = format!(
                                "推迟 {}",
                                format_compact_schedule(defer, "00:00", ref_year)
                            );
                            bubble |= meta_inline_item(
                                ui,
                                IconName::Clock,
                                &formatted,
                                palette.selected_meta_fg,
                                false,
                            );
                        }
                        if item.effective.effective_due_at.is_none()
                            && item.effective.effective_defer_at.is_none()
                        {
                            bubble |= meta_inline_item(
                                ui,
                                IconName::Calendar,
                                "无排期",
                                palette.selected_placeholder_fg,
                                false,
                            );
                        }
                    });

                // Row 3: first note line preview or muted placeholder "添加备注"
                ui.row().w_fill().pl(32).children(|ui| {
                    if let Some(preview) = first_note_line(task.note.as_deref()) {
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

                bubble
            });

        if action.is_none() && (card_resp.clicked() || bubble_clicked) {
            action = Some(TaskRowAction::Select(task.id));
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
                    if completion_circle_button(
                        ui,
                        palette,
                        task,
                        item.effective.effective_flagged,
                        overdue,
                    ) {
                        action = Some(TaskRowAction::ToggleComplete(task.id));
                    }

                    let title_color = if is_closed {
                        palette.text_muted
                    } else {
                        palette.text_primary
                    };
                    ui.text(&task.title)
                        .text_size(14)
                        .text_color(title_color)
                        .w_fill()
                        .truncate();

                    if is_closed {
                        let status_chip = match status {
                            TaskLifecycleStatus::Completed => "已完成",
                            TaskLifecycleStatus::Dropped => "已放弃",
                            TaskLifecycleStatus::Active => "",
                        };
                        ui.text(status_chip)
                            .text_size(11)
                            .text_color(palette.text_muted);
                    } else if let Some(due) = &item.effective.effective_due_at {
                        let formatted = format_compact_schedule(due, "23:59", now_local.year());
                        let due_color = if overdue {
                            palette.overdue
                        } else {
                            palette.text_muted
                        };
                        ui.text(&formatted)
                            .text_size(12)
                            .text_color(due_color)
                            .when(overdue, |t| t.font_semibold());
                    }

                    if !task.flagged && item.effective.inherited_flagged {
                        bubble |= inherited_flag_chip(ui, palette, false);
                    }

                    if has_note && note_indicator_icon(ui, palette, true, false) {
                        bubble = true;
                    }

                    if flag_button(ui, palette, task, &item.effective) {
                        action = Some(TaskRowAction::ToggleFlag(task.id));
                    }
                });
                bubble
            });

        if row_resp.hovered() {
            ui.set_cursor(CursorIcon::Pointer);
        }
        if action.is_none() && (row_resp.clicked() || bubble_clicked) {
            action = Some(TaskRowAction::Select(task.id));
        }
    }

    action
}

fn render_selected_task_inspector(
    ui: &mut Ui<'_>,
    palette: &Palette,
    item: &TaskItemView,
    now_local: NaiveDateTime,
) {
    let task = &item.task;
    let status = task.lifecycle_status();
    let overdue = is_task_overdue(task, item.effective.effective_due_at.as_ref(), now_local);

    // Top white title card matching OmniFocus 4 inspector header
    ui.column()
        .w_fill()
        .p(12)
        .min_h(56)
        .bg(palette.inspector_card_bg)
        .border(1, palette.inspector_border)
        .rounded(8)
        .children(|ui| {
            ui.text(&task.title)
                .text_size(15)
                .font_semibold()
                .text_color(palette.text_primary);
        });

    inspector_divider(ui, palette);

    // Status & Flag section
    ui.column().w_fill().gap(6).children(|ui| {
        let status_label = match status {
            TaskLifecycleStatus::Active => "活跃",
            TaskLifecycleStatus::Completed => "已完成",
            TaskLifecycleStatus::Dropped => "已放弃",
        };
        ui.row()
            .w_fill()
            .justify_between()
            .items_center()
            .children(|ui| {
                ui.text("状态")
                    .text_size(13)
                    .font_semibold()
                    .text_color(palette.text_primary);
                ui.text(status_label)
                    .text_size(12)
                    .text_color(palette.text_secondary);
            });

        ui.row()
            .w_fill()
            .px(10)
            .py(7)
            .gap(8)
            .items_center()
            .bg(palette.inspector_field_bg)
            .rounded(6)
            .children(|ui| {
                ui.text(if item.effective.effective_flagged {
                    if task.flagged {
                        "已标注（任务自身旗标）"
                    } else {
                        "已标注（继承自项目）"
                    }
                } else {
                    "未标注旗标"
                })
                .text_size(12)
                .text_color(if item.effective.effective_flagged {
                    palette.flag_active
                } else {
                    palette.text_secondary
                });
            });
    });

    inspector_divider(ui, palette);

    // Project section
    inspector_field_summary(
        ui,
        palette,
        "项目",
        item.project_title.as_deref().unwrap_or("无（收件箱）"),
        item.project_title.is_some(),
        false,
    );

    // Tags section
    ui.column().w_fill().gap(6).children(|ui| {
        ui.text("标签")
            .text_size(13)
            .font_semibold()
            .text_color(palette.text_primary);
        ui.flow()
            .w_fill()
            .p(10)
            .gap(6)
            .bg(palette.inspector_card_bg)
            .border(1, palette.inspector_border)
            .rounded(8)
            .children(|ui| {
                if item.tags.is_empty() {
                    ui.text("无标签")
                        .text_size(12)
                        .text_color(palette.text_muted);
                } else {
                    for tag in &item.tags {
                        ui.badge(&tag.title);
                    }
                }
            });
    });

    inspector_divider(ui, palette);

    // Schedule summary (Defer & Due)
    let defer_display = item
        .effective
        .effective_defer_at
        .as_ref()
        .map(|dt| format!("{} {}", dt.date_part(), dt.time_part()));
    inspector_field_summary(
        ui,
        palette,
        "推迟",
        defer_display.as_deref().unwrap_or("无"),
        defer_display.is_some(),
        false,
    );

    let due_display = item
        .effective
        .effective_due_at
        .as_ref()
        .map(|dt| format!("{} {}", dt.date_part(), dt.time_part()));
    inspector_field_summary(
        ui,
        palette,
        "截止",
        due_display.as_deref().unwrap_or("无"),
        due_display.is_some(),
        overdue,
    );

    inspector_divider(ui, palette);

    // Note preview section
    ui.column().w_fill().gap(6).children(|ui| {
        ui.text("备注")
            .text_size(13)
            .font_semibold()
            .text_color(palette.text_primary);
        ui.column()
            .w_fill()
            .p(10)
            .min_h(52)
            .bg(palette.inspector_card_bg)
            .border(1, palette.inspector_border)
            .rounded(8)
            .children(|ui| match task.note.as_deref() {
                Some(note) if !note.trim().is_empty() => {
                    ui.text(note)
                        .text_size(12)
                        .text_color(palette.text_secondary);
                }
                _ => {
                    ui.text("暂无备注")
                        .text_size(12)
                        .text_color(palette.text_muted);
                }
            });
    });
}

fn inspector_field_summary(
    ui: &mut Ui<'_>,
    palette: &Palette,
    heading: &str,
    value: &str,
    has_value: bool,
    danger: bool,
) {
    ui.column().w_fill().gap(5).children(|ui| {
        ui.text(heading)
            .text_size(13)
            .font_semibold()
            .text_color(palette.text_primary);
        ui.row()
            .w_fill()
            .px(10)
            .py(7)
            .bg(palette.inspector_field_bg)
            .rounded(6)
            .children(|ui| {
                let color = if danger {
                    palette.overdue
                } else if has_value {
                    palette.text_primary
                } else {
                    palette.text_muted
                };
                ui.text(value)
                    .text_size(12)
                    .text_color(color)
                    .when(danger, |t| t.font_semibold())
                    .truncate();
            });
    });
}

fn inspector_divider(ui: &mut Ui<'_>, palette: &Palette) {
    ui.container(Style::default().w_fill().h(1).bg(palette.inspector_divider));
}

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
            ui.text("在中间任务列表中点击任意任务，可在此查看标题、状态、归属项目、标签、排期与备注摘要。")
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

fn same_task_container(a: &TaskItemView, b: &TaskItemView) -> bool {
    a.task.project_id == b.task.project_id && a.task.parent_task_id == b.task.parent_task_id
}

fn compute_outline_width(window_w: f32, show_sidebar: bool, show_inspector: bool) -> Option<f32> {
    if !show_sidebar {
        return None;
    }
    let avail_after_rail = window_w - ICON_RAIL_WIDTH - 1.0;
    let min_stage_and_inspector = if show_inspector {
        STAGE_MIN_WIDTH + DIVIDER_WIDTH + INSPECTOR_MIN_WIDTH
    } else {
        STAGE_MIN_WIDTH
    };
    let room_for_outline = avail_after_rail - 1.0 - min_stage_and_inspector;
    if room_for_outline < OUTLINE_MIN_WIDTH {
        return None;
    }
    let t = ((window_w - 840.0) / 280.0).clamp(0.0, 1.0);
    let preferred = OUTLINE_COMPACT_WIDTH + (OUTLINE_DEFAULT_WIDTH - OUTLINE_COMPACT_WIDTH) * t;
    Some(
        preferred
            .min(room_for_outline)
            .max(OUTLINE_MIN_WIDTH)
            .round(),
    )
}

fn compute_stage_max_width(available_width: f32) -> f32 {
    (available_width - DIVIDER_WIDTH - INSPECTOR_MIN_WIDTH).max(STAGE_MIN_WIDTH)
}

fn compute_inspector_max_width(available_width: f32) -> f32 {
    (available_width - DIVIDER_WIDTH - STAGE_MIN_WIDTH).max(INSPECTOR_MIN_WIDTH)
}

fn compute_stage_width(available_width: f32, inspector_width: f32) -> f32 {
    let max_stage = compute_stage_max_width(available_width);
    let desired = available_width - DIVIDER_WIDTH - inspector_width;
    desired.clamp(STAGE_MIN_WIDTH, max_stage)
}

impl App for FoveaApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        let view_switched = self.handle_commands(ui);
        let theme = ui.theme();
        let palette = Palette::from_theme(&theme);
        let (window_w, _) = ui.window_size();
        let now_local = Local::now().naive_local();

        ui.column().fill().bg(palette.stage_bg).children(|ui| {
            // 1. Unified OmniFocus 4 top toolbar
            self.render_toolbar(ui, &palette, window_w);
            ui.container(Style::default().w_fill().h(1).bg(palette.toolbar_divider));

            // 2. Main horizontal shell: optional narrow icon rail + optional secondary outline
            //    sidebar (Projects/Tags) + stage (+ optional inspector)
            ui.row().fill().children(|ui| {
                let rail_used = if self.show_sidebar {
                    self.render_icon_rail(ui, &palette, view_switched);
                    ui.container(Style::default().w(1).h_fill().bg(palette.rail_divider));
                    ICON_RAIL_WIDTH + 1.0
                } else {
                    0.0
                };

                let outline_used = if let Some(outline_w) = self.active_outline_width(window_w) {
                    self.render_secondary_outline(ui, &palette, outline_w);
                    ui.container(Style::default().w(1).h_fill().bg(palette.outline_divider));
                    outline_w + 1.0
                } else {
                    0.0
                };

                let exact_rest_width = (window_w - rail_used - outline_used).max(0.0);
                ui.key("stage_inspector_shell", |ui| {
                    ui.column().fill().overflow_hidden().children(|ui| {
                        self.render_stage_and_inspector(ui, &palette, exact_rest_width, now_local);
                    });
                });
            });
        });
    }
}

#[cfg(test)]
mod tests {
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{Context, Key, Locale, Offscreen, Shortcut, Theme};
    use fovea_core::{
        CreateFolderInput, CreateProjectInput, CreateTagInput, CreateTaskInput, ProjectStatus,
        SCHEMA_VERSION, Storage, TagStatus, TaskLifecycleStatus, normalize_defer_at,
        normalize_due_at,
    };
    use uuid::Uuid;

    use super::{
        DIVIDER_WIDTH, FoveaApp, INSPECTOR_DEFAULT_WIDTH, INSPECTOR_MIN_WIDTH,
        OUTLINE_COMPACT_WIDTH, OUTLINE_DEFAULT_WIDTH, STAGE_MIN_WIDTH, compute_inspector_max_width,
        compute_outline_width, compute_stage_max_width, compute_stage_width,
    };
    use crate::views::{BuiltInView, default_keymap};
    use crate::widgets::ICON_RAIL_WIDTH;

    fn headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
        ctx.set_locale(Locale::zh_cn());
        ctx.set_keymap(default_keymap());
        ctx
    }

    fn splitter_bounds(ctx: &Context) -> Vec<AccessRect> {
        let tree = ctx.accessibility();
        let mut bounds: Vec<AccessRect> = tree
            .nodes
            .iter()
            .filter(|(_, node)| node.role() == Role::Splitter)
            .filter_map(|(_, node)| node.bounds())
            .collect();
        bounds.sort_by(|a, b| a.x0.total_cmp(&b.x0));
        bounds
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

    fn find_text_bounds(ctx: &Context, text: &str) -> Option<AccessRect> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.label() == Some(text) || node.value() == Some(text))
            .and_then(|(_, node)| node.bounds())
    }

    fn click_bounds(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut FoveaApp,
        bounds: AccessRect,
    ) {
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
    }

    #[test]
    fn offscreen_first_frame_renders_omnifocus_shell_in_light_and_dark_themes() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");

        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());

        let first = ctx.frame(&mut target, &mut app);
        assert!(first.drawn, "first offscreen frame should draw");
        assert!(!first.quit, "first frame must not request quit");

        let snapshot = target.snapshot();
        assert_eq!((snapshot.width, snapshot.height), (1120, 740));
        assert_eq!(snapshot.pixels.len(), 1120 * 740);
        let first_pixel = snapshot.pixels[0];
        assert!(
            snapshot.pixels.iter().any(|&px| px != first_pixel),
            "rendered shell frame should contain non-uniform painted pixels"
        );

        // Verify narrow icon rail links and key toolbar controls exist on first frame.
        for rail_label in ["收件箱", "项目", "标签", "已标注"] {
            let bounds = find_node_bounds(&ctx, Role::Link, rail_label)
                .unwrap_or_else(|| panic!("narrow rail item '{rail_label}' should exist"));
            assert!(
                bounds.x1 <= f64::from(ICON_RAIL_WIDTH + 1.0),
                "rail item '{rail_label}' should stay inside narrow {ICON_RAIL_WIDTH}px rail (x1={})",
                bounds.x1
            );
        }
        for btn_label in [
            "边栏",
            "后退",
            "前进",
            "显示",
            "新建动作",
            "快速入口",
            "检查器",
        ] {
            assert!(
                find_node_bounds(&ctx, Role::Button, btn_label).is_some(),
                "toolbar button '{btn_label}' should exist in accessibility tree"
            );
        }
        assert!(
            find_node_bounds(&ctx, Role::TextInput, "搜索此处").is_some(),
            "toolbar search input should exist"
        );

        // Verify dark theme renders cleanly without panic.
        ctx.set_theme(Theme::dark());
        let dark_frame = ctx.frame(&mut target, &mut app);
        assert!(dark_frame.drawn, "dark theme frame should draw cleanly");
    }

    #[test]
    fn switching_views_and_refreshing_counts_syncs_with_in_memory_sqlite() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        assert_eq!(app.active_view(), BuiltInView::Inbox);
        assert_eq!(app.counts().inbox_tasks, 0);
        assert_eq!(app.counts().active_projects, 0);
        assert_eq!(app.counts().active_tags, 0);
        assert_eq!(app.counts().flagged_tasks, 0);
        assert_eq!(app.counts().schema_version, SCHEMA_VERSION);

        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        ctx.frame(&mut target, &mut app);

        for (digit, expected) in [
            ('2', BuiltInView::Projects),
            ('3', BuiltInView::Tags),
            ('4', BuiltInView::Flagged),
            ('1', BuiltInView::Inbox),
        ] {
            ctx.input.shortcuts.push(Shortcut::command(digit));
            let output = ctx.frame(&mut target, &mut app);
            assert!(output.drawn);
            assert_eq!(app.active_view(), expected);
        }

        // Insert live GTD records directly into SQLite (including inherited project flag and
        // soft-deleted task) and verify F5 refresh synchronizes both counts and cached rows.
        let project = app
            .storage_mut()
            .create_project(CreateProjectInput {
                title: "CPUI 迁移".to_string(),
                flagged: true,
                ..CreateProjectInput::default()
            })
            .expect("create flagged project");
        let _inbox = app
            .storage_mut()
            .create_task(CreateTaskInput {
                title: "整理收件箱".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create inbox task");
        let _inherited = app
            .storage_mut()
            .create_task(CreateTaskInput {
                title: "验证三栏布局".to_string(),
                project_id: Some(project.id),
                ..CreateTaskInput::default()
            })
            .expect("create project task inheriting flag");
        let deleted = app
            .storage_mut()
            .create_task(CreateTaskInput {
                title: "已删除任务".to_string(),
                flagged: true,
                ..CreateTaskInput::default()
            })
            .expect("create task to delete");
        app.storage_mut()
            .soft_delete_task(deleted.id)
            .expect("soft-delete task");
        let _tag = app
            .storage_mut()
            .create_tag(CreateTagInput {
                title: "电脑前".to_string(),
                ..CreateTagInput::default()
            })
            .expect("create active tag");

        ctx.input.shortcuts.push(Shortcut::new(Key::F5));
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.counts().inbox_tasks, 1);
        assert_eq!(app.counts().active_projects, 1);
        assert_eq!(app.counts().active_tags, 1);
        assert_eq!(app.counts().flagged_tasks, 1);
        assert_eq!(app.counts().schema_version, SCHEMA_VERSION);
        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.title, "整理收件箱");
    }

    #[test]
    fn quick_capture_enter_creates_real_sqlite_task_updates_counts_and_renders_selected_card() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");

        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Focus quick-capture TextInput via real pointer click.
        let input_bounds = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题")
            .expect("quick-capture TextInput should exist");
        click_bounds(&mut ctx, &mut target, &mut app, input_bounds);

        // Typing '2' while focused must enter input buffer without switching views.
        ctx.input.shortcuts.push(Shortcut::new('2'));
        ctx.input.text.push('2');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);
        assert_eq!(app.quick_capture_draft(), "2");

        // Append Chinese task title and submit via Enter.
        ctx.input.text.push_str(" 号收件箱待办");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.quick_capture_draft(), "2 号收件箱待办");

        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Task is now persisted in SQLite, draft is cleared, counts refreshed, and task selected!
        assert!(app.quick_capture_draft().is_empty());
        assert_eq!(app.counts().inbox_tasks, 1);
        assert_eq!(app.tasks().len(), 1);
        let created_id = app.tasks()[0].task.id;
        assert_eq!(app.selected_task_id(), Some(created_id));
        let persisted = app
            .storage()
            .get_task(created_id)
            .expect("query created task")
            .expect("created task must exist in SQLite");
        assert_eq!(persisted.title, "2 号收件箱待办");

        // Render follow-up frame so the left rail badge and selected fluid card are painted.
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            find_text_bounds(&ctx, "1 个收件箱项").is_some(),
            "stage subtitle should reflect live inbox count"
        );
        assert!(
            find_text_bounds(&ctx, "添加备注").is_some(),
            "selected fluid card should display inline '添加备注' placeholder"
        );
        assert!(
            find_text_bounds(&ctx, "项目").is_some() && find_text_bounds(&ctx, "标签").is_some(),
            "selected fluid card should display inline metadata placeholders"
        );
    }

    #[test]
    fn selected_fluid_card_displays_project_tags_overdue_due_date_and_note_preview() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let tag = storage
            .create_tag(CreateTagInput {
                title: "深度工作".to_string(),
                ..CreateTagInput::default()
            })
            .expect("create tag");
        let task = storage
            .create_task(CreateTaskInput {
                title: "转化毒理学 课程论文".to_string(),
                note: Some("先整理文献综述\n再核对图表".to_string()),
                defer_at: Some(normalize_defer_at("2026-12-01").unwrap()),
                due_at: Some(normalize_due_at("2020-01-04").unwrap()),
                flagged: true,
                tag_ids: vec![tag.id],
                ..CreateTaskInput::default()
            })
            .expect("create rich inbox task");

        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        app.selected_task_id = Some(task.id);

        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert!(
            find_text_bounds(&ctx, "转化毒理学 课程论文").is_some(),
            "selected card title should render"
        );
        assert!(
            find_text_bounds(&ctx, "深度工作").is_some(),
            "selected card should render attached tag title"
        );
        assert!(
            find_text_bounds(&ctx, "1/4/20").is_some(),
            "selected card should render compact overdue date"
        );
        assert!(
            find_text_bounds(&ctx, "先整理文献综述").is_some(),
            "selected card should render first line note preview"
        );
        assert!(
            find_text_bounds(&ctx, "已标注（任务自身旗标）").is_some(),
            "inspector should synchronize selected task summary"
        );
    }

    #[test]
    fn clicking_completion_circle_flag_button_and_toolbar_toggles_updates_sqlite_and_ui() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let task = storage
            .create_task(CreateTaskInput {
                title: "撰写阶段二测试报告".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create inbox task");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");

        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Click the flag button to flag the task and verify persistence + counts.
        let flag_bounds = find_node_bounds(&ctx, Role::Button, "切换旗标：撰写阶段二测试报告")
            .expect("task row flag button should exist");
        click_bounds(&mut ctx, &mut target, &mut app, flag_bounds);
        assert_eq!(app.counts().flagged_tasks, 1);
        assert!(
            app.storage().get_task(task.id).unwrap().unwrap().flagged,
            "flag click must persist flagged=true in SQLite"
        );

        // 2. Click the completion circle to complete the task -> disappears when include_closed=false.
        let circle_bounds = find_node_bounds(&ctx, Role::CheckBox, "完成状态：撰写阶段二测试报告")
            .expect("task row completion circle should exist");
        click_bounds(&mut ctx, &mut target, &mut app, circle_bounds);
        assert_eq!(app.counts().inbox_tasks, 0);
        assert!(app.tasks().is_empty());
        assert_eq!(
            app.storage()
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .lifecycle_status(),
            TaskLifecycleStatus::Completed
        );

        // 3. Click toolbar `显示` button to reveal completed/dropped tasks, then un-complete it.
        let display_bounds =
            find_node_bounds(&ctx, Role::Button, "显示").expect("toolbar 显示 button should exist");
        click_bounds(&mut ctx, &mut target, &mut app, display_bounds);
        assert!(app.include_closed());
        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.id, task.id);

        // Render a frame with completed task visible, then click completion circle to restore Active.
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let circle_again = find_node_bounds(&ctx, Role::CheckBox, "完成状态：撰写阶段二测试报告")
            .expect("completed task circle should be clickable");
        click_bounds(&mut ctx, &mut target, &mut app, circle_again);
        assert_eq!(app.counts().inbox_tasks, 1);
        assert_eq!(
            app.storage()
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .lifecycle_status(),
            TaskLifecycleStatus::Active
        );

        // 4. Test toolbar `边栏` and `检查器` toggles.
        assert!(app.show_sidebar());
        assert_eq!(splitter_bounds(&ctx).len(), 1);
        let sidebar_btn =
            find_node_bounds(&ctx, Role::Button, "边栏").expect("toolbar 边栏 button should exist");
        click_bounds(&mut ctx, &mut target, &mut app, sidebar_btn);
        assert!(!app.show_sidebar());
        assert!(
            find_node_bounds(&ctx, Role::Link, "收件箱").is_none(),
            "hiding sidebar must hide left icon rail links"
        );
        click_bounds(&mut ctx, &mut target, &mut app, sidebar_btn);
        assert!(app.show_sidebar());
        assert!(find_node_bounds(&ctx, Role::Link, "收件箱").is_some());

        let inspector_btn = find_node_bounds(&ctx, Role::Button, "检查器")
            .expect("toolbar 检查器 button should exist");
        click_bounds(&mut ctx, &mut target, &mut app, inspector_btn);
        assert!(!app.show_inspector());
        assert!(
            splitter_bounds(&ctx).is_empty(),
            "hiding inspector must remove stage/inspector splitter"
        );
        click_bounds(&mut ctx, &mut target, &mut app, inspector_btn);
        assert!(app.show_inspector());
        assert_eq!(splitter_bounds(&ctx).len(), 1);
    }

    #[test]
    fn toolbar_history_new_action_quick_entry_and_live_search_filter_work_end_to_end() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        storage
            .create_task(CreateTaskInput {
                title: "购买咖啡豆".to_string(),
                note: Some("耶加雪菲中浅烘".to_string()),
                ..CreateTaskInput::default()
            })
            .expect("create coffee task");
        storage
            .create_task(CreateTaskInput {
                title: "准备季度复盘".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create review task");

        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Navigate Inbox -> Projects -> Flagged, then verify toolbar `<` and `>` history.
        let projects_link = find_node_bounds(&ctx, Role::Link, "项目").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, projects_link);
        assert_eq!(app.active_view(), BuiltInView::Projects);

        let flagged_link = find_node_bounds(&ctx, Role::Link, "已标注").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, flagged_link);
        assert_eq!(app.active_view(), BuiltInView::Flagged);
        assert!(app.can_go_back());
        assert!(!app.can_go_forward());

        let back_btn = find_node_bounds(&ctx, Role::Button, "后退").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, back_btn);
        assert_eq!(app.active_view(), BuiltInView::Projects);
        assert!(app.can_go_forward());

        click_bounds(&mut ctx, &mut target, &mut app, back_btn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);
        assert!(!app.can_go_back());

        let fwd_btn = find_node_bounds(&ctx, Role::Button, "前进").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, fwd_btn);
        assert_eq!(app.active_view(), BuiltInView::Projects);

        click_bounds(&mut ctx, &mut target, &mut app, back_btn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        // 2. Click `+ 新建动作` -> creates a new task and auto-selects it.
        let new_btn = find_node_bounds(&ctx, Role::Button, "新建动作").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, new_btn);
        assert_eq!(app.counts().inbox_tasks, 3);
        assert_eq!(
            app.selected_task().map(|t| t.task.title.as_str()),
            Some("新建动作")
        );

        // Ctrl+N / Mod+N also creates a new task and auto-selects it.
        ctx.input.shortcuts.push(Shortcut::command('n'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.counts().inbox_tasks, 4);

        // 3. Click `快速入口` -> focuses quick-capture TextInput (IME enabled).
        let qe_btn = find_node_bounds(&ctx, Role::Button, "快速入口").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, qe_btn);
        let after_qe = ctx.frame(&mut target, &mut app);
        assert!(
            after_qe.ime,
            "clicking 快速入口 should focus quick-capture input"
        );

        // 4. Focus toolbar `搜索此处` and type Chinese query -> live Storage::search_tasks filter!
        let search_bounds = find_node_bounds(&ctx, Role::TextInput, "搜索此处")
            .expect("toolbar search input should exist");
        click_bounds(&mut ctx, &mut target, &mut app, search_bounds);
        ctx.input.text.push_str("咖啡");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(app.is_searching());
        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.title, "购买咖啡豆");

        // Click clear button inside search box (or `清除搜索` button) -> restores full Inbox list.
        let clear_btn = find_node_bounds(&ctx, Role::Button, "清除搜索")
            .expect("clear search button should exist while searching");
        click_bounds(&mut ctx, &mut target, &mut app, clear_btn);
        assert!(!app.is_searching());
        assert_eq!(app.tasks().len(), 4);
    }

    #[test]
    fn reordering_and_soft_deleting_selected_task_persists_and_selects_neighbor() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "第一项".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let t2 = storage
            .create_task(CreateTaskInput {
                title: "第二项".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let t3 = storage
            .create_task(CreateTaskInput {
                title: "第三项".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Select second task via real pointer click on its row label.
        let t2_bounds = find_text_bounds(&ctx, "第二项").expect("second task row should exist");
        click_bounds(&mut ctx, &mut target, &mut app, t2_bounds);
        assert_eq!(app.selected_task_id(), Some(t2.id));

        // Click `上移任务` -> order becomes [t2, t1, t3].
        let up_btn = find_node_bounds(&ctx, Role::Button, "上移任务")
            .expect("move up button should appear when task selected");
        click_bounds(&mut ctx, &mut target, &mut app, up_btn);
        let order_after_up: Vec<Uuid> = app.tasks().iter().map(|i| i.task.id).collect();
        assert_eq!(order_after_up, vec![t2.id, t1.id, t3.id]);
        assert_eq!(app.selected_task_id(), Some(t2.id));

        // Click `下移任务` -> order returns to [t1, t2, t3].
        let down_btn = find_node_bounds(&ctx, Role::Button, "下移任务")
            .expect("move down button should appear when task selected");
        click_bounds(&mut ctx, &mut target, &mut app, down_btn);
        let order_after_down: Vec<Uuid> = app.tasks().iter().map(|i| i.task.id).collect();
        assert_eq!(order_after_down, vec![t1.id, t2.id, t3.id]);
        assert_eq!(app.selected_task_id(), Some(t2.id));

        // Click `删除任务` -> soft-deletes t2, refreshes counts to 2, auto-selects neighbor t3.
        let del_btn = find_node_bounds(&ctx, Role::Button, "删除任务")
            .expect("delete button should appear when task selected");
        click_bounds(&mut ctx, &mut target, &mut app, del_btn);
        assert_eq!(app.counts().inbox_tasks, 2);
        let remaining: Vec<Uuid> = app.tasks().iter().map(|i| i.task.id).collect();
        assert_eq!(remaining, vec![t1.id, t3.id]);
        assert_eq!(app.selected_task_id(), Some(t3.id));
        assert!(
            app.storage().get_task(t2.id).unwrap().is_none(),
            "deleted task must be soft-deleted in SQLite"
        );
    }

    #[test]
    fn offscreen_extreme_window_sizes_and_splitter_drag_render_cleanly_without_jump() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        for idx in 1..=6 {
            storage
                .create_task(CreateTaskInput {
                    title: format!("多窗口布局验证任务 {idx}"),
                    note: Some("备注预览内容".to_string()),
                    ..CreateTaskInput::default()
                })
                .unwrap();
        }
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        app.selected_task_id = Some(app.tasks()[0].task.id);
        let mut ctx = headless_context(Theme::light());

        // 1. Minimum desktop window (840x560): toolbar, rail, stage, and inspector all stay in bounds.
        let mut min_target =
            Offscreen::new(840.0, 560.0, 1.0).expect("840x560 offscreen should initialize");
        assert!(ctx.frame(&mut min_target, &mut app).drawn);
        let min_splitters = splitter_bounds(&ctx);
        assert_eq!(min_splitters.len(), 1, "expected stage/inspector splitter");
        let min_splitter = min_splitters[0];
        let min_stage_w = (min_splitter.x0 as f32) - (ICON_RAIL_WIDTH + 1.0);
        let min_inspector_w = 840.0 - min_splitter.x1 as f32;
        assert!(
            min_stage_w >= STAGE_MIN_WIDTH - 0.5,
            "840px window stage width must be >= {STAGE_MIN_WIDTH}, got {min_stage_w}"
        );
        assert!(
            min_inspector_w >= INSPECTOR_MIN_WIDTH - 0.5,
            "840px window inspector width must be >= {INSPECTOR_MIN_WIDTH}, got {min_inspector_w}"
        );
        let inspector_btn = find_node_bounds(&ctx, Role::Button, "检查器").unwrap();
        assert!(
            inspector_btn.x1 <= 840.5,
            "far-right toolbar button must stay within 840px width (got x1={})",
            inspector_btn.x1
        );

        // 2. Ultra-small defensive window (320x240) must render cleanly without panicking.
        let mut tiny_target =
            Offscreen::new(320.0, 240.0, 1.0).expect("320x240 offscreen should initialize");
        assert!(ctx.frame(&mut tiny_target, &mut app).drawn);

        // 3. 2K widescreen (2560x1440): excess width belongs to stage, inspector stays compact,
        //    and dragging splitter left 900px has zero snap-back jump on release.
        let mut wide_target =
            Offscreen::new(2560.0, 1440.0, 1.0).expect("2560x1440 offscreen should initialize");
        assert!(ctx.frame(&mut wide_target, &mut app).drawn);
        let initial_splitter = splitter_bounds(&ctx)[0];
        let rendered_stage_w = (initial_splitter.x0 as f32) - (ICON_RAIL_WIDTH + 1.0);
        let rendered_inspector_w = 2560.0 - initial_splitter.x1 as f32;
        assert!(
            rendered_stage_w > 2000.0,
            "2K widescreen should give excess width to stage (>2000px), got {rendered_stage_w}"
        );
        assert!(
            (rendered_inspector_w - INSPECTOR_DEFAULT_WIDTH).abs() <= 1.0,
            "2K widescreen default inspector should stay at {INSPECTOR_DEFAULT_WIDTH}, got {rendered_inspector_w}"
        );

        let grab = (
            ((initial_splitter.x0 + initial_splitter.x1) / 2.0) as f32,
            ((initial_splitter.y0 + initial_splitter.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(grab);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut wide_target, &mut app).drawn);

        ctx.input.pointer = Some((grab.0 - 900.0, grab.1));
        ctx.input.down = true;
        assert!(ctx.frame(&mut wide_target, &mut app).drawn);
        let held_splitter = splitter_bounds(&ctx)[0];

        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut wide_target, &mut app).drawn);
        let released_splitter = splitter_bounds(&ctx)[0];
        assert!(
            (released_splitter.x0 - held_splitter.x0).abs() <= 0.5,
            "splitter jumped on release: held x0={}, released x0={}",
            held_splitter.x0,
            released_splitter.x0
        );
    }

    #[test]
    fn offscreen_shortcuts_and_focused_rail_arrows_navigate_without_breaking_text_input() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");

        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        // 1. Removed printable Alt+1..4 aliases must NOT trigger view switching.
        for digit in ['2', '3', '4', '1'] {
            ctx.input.shortcuts.push(Shortcut::new(digit).alt());
            let _ = ctx.frame(&mut target, &mut app);
            assert_eq!(app.active_view(), BuiltInView::Inbox);
        }

        // 2. Alt+Down / Alt+Up cycle views with wrap-around.
        ctx.input.shortcuts.push(Shortcut::new(Key::Down).alt());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Projects);

        ctx.input.shortcuts.push(Shortcut::new(Key::Up).alt());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        ctx.input.shortcuts.push(Shortcut::new(Key::Up).alt());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Flagged);

        // 3. Removed Alt+R must NOT refresh, while standard Mod+R refreshes counts.
        app.storage_mut()
            .create_task(CreateTaskInput {
                title: "Mod+R 刷新测试任务".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("insert inbox task");
        ctx.input.shortcuts.push(Shortcut::new('r').alt());
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.counts().inbox_tasks, 0);

        ctx.input.shortcuts.push(Shortcut::command('r'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.counts().inbox_tasks, 1);

        // 4. Focusing a rail item enables Up/Down/Home/End navigation across views.
        let inbox_bounds =
            find_node_bounds(&ctx, Role::Link, "收件箱").expect("Inbox rail item should exist");
        click_bounds(&mut ctx, &mut target, &mut app, inbox_bounds);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        ctx.input.push_key(Key::Down);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Projects);

        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Flagged);

        ctx.input.push_key(Key::Home);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        ctx.input.push_key(Key::Up);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Flagged);

        // Alt+Down with simultaneous Key::Down must step once (Flagged -> Inbox).
        ctx.input.shortcuts.push(Shortcut::new(Key::Down).alt());
        ctx.input.push_key(Key::Down);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        // 5. Focusing quick-capture TextInput keeps arrows and Alt+Up/Down from hijacking views.
        let input_bounds = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, input_bounds);

        ctx.input.text.push_str("输入测试");
        ctx.input.push_key(Key::Home);
        ctx.input.push_key(Key::End);
        ctx.input.push_key(Key::Down);
        ctx.input.push_key(Key::Up);
        ctx.input.shortcuts.push(Shortcut::new(Key::Down).alt());
        ctx.input.shortcuts.push(Shortcut::new(Key::Up).alt());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);
        assert_eq!(app.quick_capture_draft(), "输入测试");
    }

    #[test]
    fn focused_quick_capture_input_blocks_alt_char_actions_and_keeps_shortcuts_clean() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");

        assert!(ctx.frame(&mut target, &mut app).drawn);
        let input_bounds = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, input_bounds);

        app.storage_mut()
            .create_task(CreateTaskInput {
                title: "快捷键防泄漏任务".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("insert inbox task");

        ctx.input.text.push_str("草稿");
        assert!(ctx.frame(&mut target, &mut app).drawn);

        ctx.input.shortcuts.push(Shortcut::new('2').alt());
        ctx.input.text.push('2');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);
        assert_eq!(app.quick_capture_draft(), "草稿2");

        ctx.input.shortcuts.push(Shortcut::new('r').alt());
        ctx.input.text.push('r');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);
        assert_eq!(app.counts().inbox_tasks, 0);
        assert_eq!(app.quick_capture_draft(), "草稿2r");

        // Standard desktop shortcuts switch views / refresh cleanly without leaking into draft.
        app.quick_capture_draft = "无泄漏草稿".to_string();
        for (digit, expected) in [
            ('2', BuiltInView::Projects),
            ('3', BuiltInView::Tags),
            ('4', BuiltInView::Flagged),
            ('1', BuiltInView::Inbox),
        ] {
            ctx.input.shortcuts.push(Shortcut::command(digit));
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert_eq!(app.active_view(), expected);
            assert_eq!(app.quick_capture_draft(), "无泄漏草稿");
        }

        ctx.input.shortcuts.push(Shortcut::command('r'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.counts().inbox_tasks, 1);
        assert_eq!(app.quick_capture_draft(), "无泄漏草稿");
    }

    #[test]
    fn stage_and_inspector_layout_math_handles_minimum_and_4k_windows() {
        let avail_4k = 3840.0 - ICON_RAIL_WIDTH - 1.0;
        let max_stage_4k = compute_stage_max_width(avail_4k);
        assert_eq!(max_stage_4k, avail_4k - DIVIDER_WIDTH - INSPECTOR_MIN_WIDTH);
        let max_inspector_4k = compute_inspector_max_width(avail_4k);
        assert_eq!(max_inspector_4k, avail_4k - DIVIDER_WIDTH - STAGE_MIN_WIDTH);
        let stage_4k = compute_stage_width(avail_4k, INSPECTOR_DEFAULT_WIDTH);
        let inspector_4k = avail_4k - DIVIDER_WIDTH - stage_4k;
        assert!((inspector_4k - INSPECTOR_DEFAULT_WIDTH).abs() < 0.01);
        assert!(stage_4k > STAGE_MIN_WIDTH);
    }

    #[test]
    fn search_input_inline_clear_button_and_keyboard_task_shortcuts_respect_text_focus() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "阿尔法任务".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let t2 = storage
            .create_task(CreateTaskInput {
                title: "贝塔任务".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Type into toolbar search box and clear via its built-in right-side clear button.
        let search_bounds = find_node_bounds(&ctx, Role::TextInput, "搜索此处").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, search_bounds);
        ctx.input.text.push_str("贝塔");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.id, t2.id);

        let clear_label = Locale::zh_cn().clear;
        let inline_clear = find_node_bounds(&ctx, Role::Button, clear_label)
            .expect("search input should render its built-in inline clear button");
        click_bounds(&mut ctx, &mut target, &mut app, inline_clear);
        assert!(!app.is_searching());
        assert_eq!(app.tasks().len(), 2);

        // 2. Select second task by clicking row; focus quick-capture and press Delete ->
        //    must NOT soft-delete the selected task while TextInput owns keyboard focus!
        let t2_bounds = find_text_bounds(&ctx, "贝塔任务").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, t2_bounds);
        assert_eq!(app.selected_task_id(), Some(t2.id));

        let qc_bounds = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, qc_bounds);
        ctx.input.push_key(Key::Delete);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.counts().inbox_tasks,
            2,
            "Delete while TextInput is focused must not delete selected task"
        );

        // 3. Click task row again (blurring TextInput), reorder with Ctrl+Shift+Up,
        //    then soft-delete via Delete key.
        let t2_bounds = find_text_bounds(&ctx, "贝塔任务").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, t2_bounds);
        ctx.input.shortcuts.push(Shortcut::command(Key::Up).shift());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.tasks()[0].task.id, t2.id);
        assert_eq!(app.tasks()[1].task.id, t1.id);

        ctx.input.push_key(Key::Delete);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.counts().inbox_tasks, 1);
        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.id, t1.id);
        assert_eq!(app.selected_task_id(), Some(t1.id));
    }

    #[test]
    fn offscreen_projects_view_folder_project_hierarchy_crud_and_context_aware_capture() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Switch to Projects view -> clean onboarding empty state when no project exists.
        let projects_link = find_node_bounds(&ctx, Role::Link, "项目").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, projects_link);
        assert_eq!(app.active_view(), BuiltInView::Projects);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            find_text_bounds(&ctx, "开始创建你的首个项目").is_some(),
            "empty Projects stage should show first-project onboarding card"
        );
        assert!(
            find_text_bounds(&ctx, "项目大纲").is_some(),
            "Projects secondary outline sidebar should render"
        );

        // 2. Create a folder via the outline `+ 新建文件夹` button.
        let new_folder_btn = find_node_bounds(&ctx, Role::Button, "新建文件夹").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, new_folder_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let folder_input = find_node_bounds(&ctx, Role::TextInput, "新建文件夹标题")
            .expect("folder creation input should appear");
        click_bounds(&mut ctx, &mut target, &mut app, folder_input);
        ctx.input.text.push_str("研发目录");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.folders().len(), 1);
        let folder_id = app.folders()[0].id;
        assert_eq!(app.folders()[0].title, "研发目录");
        assert_eq!(app.selected_folder_id(), Some(folder_id));

        // 3. With folder selected, click `+ 新建项目` -> creates child project inside `研发目录`.
        let new_project_btn = find_node_bounds(&ctx, Role::Button, "新建项目").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, new_project_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let proj_input = find_node_bounds(&ctx, Role::TextInput, "新建项目标题")
            .expect("project creation input should appear");
        click_bounds(&mut ctx, &mut target, &mut app, proj_input);
        ctx.input.text.push_str("Fovea 桌面端");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.projects().len(), 1);
        let project_id = app.projects()[0].project.id;
        assert_eq!(app.projects()[0].project.title, "Fovea 桌面端");
        assert_eq!(app.projects()[0].project.folder_id, Some(folder_id));
        assert_eq!(app.selected_project_id(), Some(project_id));
        assert_eq!(app.counts().active_projects, 1);

        // Render next frame -> breadcrumb path + blue project heading should be visible.
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            find_text_bounds(&ctx, "研发目录").is_some(),
            "selected project stage header should show parent folder path"
        );
        assert!(
            find_text_bounds(&ctx, "Fovea 桌面端").is_some(),
            "selected project title should render"
        );

        // 4. Quick-capture inside selected project -> task auto-assigned to `project_id`!
        let qc_bounds = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题")
            .expect("quick capture should appear for selected project");
        click_bounds(&mut ctx, &mut target, &mut app, qc_bounds);
        ctx.input.text.push_str("实现大纲树交互");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.title, "实现大纲树交互");
        assert_eq!(
            app.tasks()[0].task.project_id,
            Some(project_id),
            "quick capture in selected project must assign project_id automatically"
        );
        assert_eq!(app.counts().inbox_tasks, 0);
        assert_eq!(app.projects()[0].remaining_task_count, 1);

        // 5. Toolbar `+ 新建动作` (Ctrl+N) in selected project also assigns `project_id`!
        ctx.input.shortcuts.push(Shortcut::command('n'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.tasks().len(), 2);
        assert!(
            app.tasks()
                .iter()
                .all(|item| item.task.project_id == Some(project_id)),
            "Ctrl+N in selected project must assign project_id automatically"
        );
        assert_eq!(app.projects()[0].remaining_task_count, 2);

        // 6. Inline edit project title and note, toggle project flag, switch status, and verify SQLite.
        let edit_title_btn = find_node_bounds(&ctx, Role::Button, "编辑项目标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, edit_title_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        app.project_title_draft = "Fovea v0.1 MVP".to_string();
        let save_title_btn = find_node_bounds(&ctx, Role::Button, "保存项目标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, save_title_btn);
        assert_eq!(
            app.storage()
                .get_project(project_id)
                .unwrap()
                .unwrap()
                .title,
            "Fovea v0.1 MVP"
        );

        let edit_note_btn = find_node_bounds(&ctx, Role::Button, "编辑项目备注").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, edit_note_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        app.project_note_draft = "纯 Rust CPUI 桌面端".to_string();
        let save_note_btn = find_node_bounds(&ctx, Role::Button, "保存项目备注").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, save_note_btn);
        assert_eq!(
            app.storage()
                .get_project(project_id)
                .unwrap()
                .unwrap()
                .note
                .as_deref(),
            Some("纯 Rust CPUI 桌面端")
        );

        // Toggle project flag -> both project tasks inherit flag immediately!
        let proj_flag_btn = find_node_bounds(&ctx, Role::Button, "切换当前项目旗标").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, proj_flag_btn);
        assert!(
            app.storage()
                .get_project(project_id)
                .unwrap()
                .unwrap()
                .flagged
        );
        assert_eq!(app.counts().flagged_tasks, 2);
        assert!(
            app.tasks()
                .iter()
                .all(|item| !item.task.flagged && item.effective.inherited_flagged)
        );

        // Switch project status to `搁置` (OnHold) via stage status button.
        let hold_btn = find_node_bounds(&ctx, Role::Button, "项目状态：搁置").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, hold_btn);
        assert_eq!(
            app.storage()
                .get_project(project_id)
                .unwrap()
                .unwrap()
                .status,
            ProjectStatus::OnHold
        );
        assert_eq!(app.counts().active_projects, 0);

        // Folder collapse/expand hides and restores nested project row in outline.
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let collapse_btn = find_node_bounds(&ctx, Role::Button, "折叠文件夹：研发目录")
            .expect("folder with child project should show collapse chevron");
        click_bounds(&mut ctx, &mut target, &mut app, collapse_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            find_node_bounds(&ctx, Role::Button, "展开文件夹：研发目录").is_some(),
            "collapsed folder should show expand chevron"
        );

        // Create second sibling project in same folder, reorder up, then soft-delete folder -> promotes projects!
        let second_proj = app
            .create_project("第二子项目".to_string(), Some(folder_id))
            .expect("create second sibling project");
        assert!(app.move_project_up(second_proj));
        assert_eq!(app.projects()[0].project.id, second_proj);
        assert!(app.soft_delete_folder(folder_id));
        assert!(app.folders().is_empty());
        assert_eq!(
            app.storage()
                .get_project(project_id)
                .unwrap()
                .unwrap()
                .folder_id,
            None,
            "soft-deleting parent folder must promote child projects to root"
        );
    }

    #[test]
    fn offscreen_tags_view_hierarchy_duplicate_error_status_and_context_aware_capture() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Switch to Tags view -> empty onboarding card appears.
        let tags_link = find_node_bounds(&ctx, Role::Link, "标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, tags_link);
        assert_eq!(app.active_view(), BuiltInView::Tags);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(find_text_bounds(&ctx, "创建你的首个标签").is_some());
        assert!(find_text_bounds(&ctx, "标签树").is_some());

        // 2. Create root tag `地点` via outline `+ 新建根标签` button.
        let new_root_btn = find_node_bounds(&ctx, Role::Button, "新建根标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, new_root_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let tag_input = find_node_bounds(&ctx, Role::TextInput, "新建标签标题")
            .expect("tag creation input should appear");
        click_bounds(&mut ctx, &mut target, &mut app, tag_input);
        ctx.input.text.push_str("地点");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.tags().len(), 1);
        let root_tag_id = app.tags()[0].tag.id;
        assert_eq!(app.selected_tag_id(), Some(root_tag_id));
        assert_eq!(app.counts().active_tags, 1);

        // 3. Create child tag `办公室` under `地点` via `+ 新建子标签`.
        let new_child_btn = find_node_bounds(&ctx, Role::Button, "新建子标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, new_child_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let child_input = find_node_bounds(&ctx, Role::TextInput, "新建标签标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, child_input);
        ctx.input.text.push_str("办公室");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.tags().len(), 2);
        let child_tag_id = app.selected_tag_id().expect("child tag should be selected");
        assert_ne!(child_tag_id, root_tag_id);
        let child_tag = app.storage().get_tag(child_tag_id).unwrap().unwrap();
        assert_eq!(child_tag.title, "办公室");
        assert_eq!(child_tag.parent_tag_id, Some(root_tag_id));

        // 4. Duplicate tag name must show friendly validation error without crashing!
        let new_root_again = find_node_bounds(&ctx, Role::Button, "新建根标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, new_root_again);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let dup_input = find_node_bounds(&ctx, Role::TextInput, "新建标签标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, dup_input);
        ctx.input.text.push_str("办公室");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            app.last_error()
                .is_some_and(|msg| msg.contains("办公室") && msg.contains("已存在")),
            "duplicate tag must produce friendly Chinese validation error, got: {:?}",
            app.last_error()
        );
        let cancel_btn = find_node_bounds(&ctx, Role::Button, "取消大纲编辑").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, cancel_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 5. Quick-capture inside selected tag `办公室` -> task automatically tagged!
        let qc_bounds = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, qc_bounds);
        ctx.input.text.push_str("打印评审材料");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.title, "打印评审材料");
        assert_eq!(app.tasks()[0].tags.len(), 1);
        assert_eq!(app.tasks()[0].tags[0].id, child_tag_id);

        // 6. Toolbar `+ 新建动作` in selected tag also automatically attaches `child_tag_id`!
        let new_action_btn = find_node_bounds(&ctx, Role::Button, "新建动作").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, new_action_btn);
        assert_eq!(app.tasks().len(), 2);
        assert!(
            app.tasks()
                .iter()
                .all(|item| item.tags.iter().any(|tg| tg.id == child_tag_id)),
            "+ 新建动作 in Tags view must attach selected tag automatically"
        );

        // 7. Toggle tag status to `搁置` (OnHold) -> visible with `搁置` badge, active_tags drops to 1.
        let toggle_status_btn = find_node_bounds(&ctx, Role::Button, "切换标签状态").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, toggle_status_btn);
        assert_eq!(
            app.storage().get_tag(child_tag_id).unwrap().unwrap().status,
            TagStatus::OnHold
        );
        assert_eq!(app.counts().active_tags, 1);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            find_text_bounds(&ctx, "搁置").is_some(),
            "on-hold tag should remain visible with a '搁置' badge in the Tags outline"
        );

        // 8. Soft-delete selected child tag -> removed cleanly from SQLite and outline.
        let delete_tag_btn = find_node_bounds(&ctx, Role::Button, "删除标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, delete_tag_btn);
        assert!(app.storage().get_tag(child_tag_id).unwrap().is_none());
        assert_eq!(app.tags().len(), 1);
        assert_eq!(app.selected_tag_id(), Some(root_tag_id));
    }

    #[test]
    fn offscreen_flagged_view_distinguishes_own_and_inherited_flags_and_defaults_new_tasks_flagged()
    {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let flagged_project = storage
            .create_project(CreateProjectInput {
                title: "季度发布".to_string(),
                flagged: true,
                ..CreateProjectInput::default()
            })
            .expect("create flagged project");
        let inherited_task = storage
            .create_task(CreateTaskInput {
                title: "审核发布说明".to_string(),
                project_id: Some(flagged_project.id),
                flagged: false,
                ..CreateTaskInput::default()
            })
            .expect("create project-inherited flagged task");
        let _unflagged = storage
            .create_task(CreateTaskInput {
                title: "普通收件箱待办".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create unflagged inbox task");

        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Switch to Flagged view -> displays project-inherited flagged task with distinct hint.
        let flagged_link = find_node_bounds(&ctx, Role::Link, "已标注").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, flagged_link);
        assert_eq!(app.active_view(), BuiltInView::Flagged);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.id, inherited_task.id);
        assert!(!app.tasks()[0].task.flagged);
        assert!(app.tasks()[0].effective.inherited_flagged);
        assert!(
            find_text_bounds(&ctx, "继承自项目").is_some(),
            "inherited-only flagged task should display '继承自项目' badge"
        );
        assert_eq!(
            find_node_value(&ctx, Role::Button, "切换旗标：审核发布说明").as_deref(),
            Some("继承自项目")
        );

        // 2. Quick-capture in Flagged view -> defaults `flagged = true` (own solid orange flag)!
        let qc_bounds = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, qc_bounds);
        ctx.input.text.push_str("紧急修复脚本");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let own_item = app
            .tasks()
            .iter()
            .find(|item| item.task.title == "紧急修复脚本")
            .expect("new flagged task should appear in Flagged view");
        let own_task_id = own_item.task.id;
        assert!(
            own_item.task.flagged,
            "quick capture in Flagged view must default flagged=true"
        );
        assert!(
            app.storage()
                .get_task(own_task_id)
                .unwrap()
                .unwrap()
                .flagged
        );
        assert_eq!(
            find_node_value(&ctx, Role::Button, "切换旗标：紧急修复脚本").as_deref(),
            Some("自身旗标")
        );

        // 3. Toolbar `+ 新建动作` in Flagged view also defaults `flagged = true`!
        let new_btn = find_node_bounds(&ctx, Role::Button, "新建动作").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, new_btn);
        assert_eq!(app.tasks().len(), 3);
        let created_action = app.selected_task().expect("new action should be selected");
        assert!(
            created_action.task.flagged,
            "+ 新建动作 in Flagged view must default flagged=true"
        );

        // 4. Clicking own-flagged task's flag button unflags it and removes it from Flagged list.
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let own_flag_btn = find_node_bounds(&ctx, Role::Button, "切换旗标：紧急修复脚本").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, own_flag_btn);
        assert!(
            !app.storage()
                .get_task(own_task_id)
                .unwrap()
                .unwrap()
                .flagged
        );
        assert!(
            !app.tasks().iter().any(|item| item.task.id == own_task_id),
            "unflagging an own-flagged task should remove it from Flagged view"
        );

        // 5. Clicking inherited task's flag promotes it to own flag; clicking again returns to inherited.
        let inherited_flag_btn =
            find_node_bounds(&ctx, Role::Button, "切换旗标：审核发布说明").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, inherited_flag_btn);
        assert!(
            app.storage()
                .get_task(inherited_task.id)
                .unwrap()
                .unwrap()
                .flagged
        );
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            find_node_value(&ctx, Role::Button, "切换旗标：审核发布说明").as_deref(),
            Some("自身旗标")
        );
    }

    #[test]
    fn offscreen_projects_and_tags_secondary_outlines_render_cleanly_at_840x560_and_2560x1440() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let folder = storage
            .create_folder(CreateFolderInput {
                title: "核心产品".to_string(),
                ..CreateFolderInput::default()
            })
            .unwrap();
        let project = storage
            .create_project(CreateProjectInput {
                title: "v0.1 里程碑".to_string(),
                folder_id: Some(folder.id),
                flagged: true,
                ..CreateProjectInput::default()
            })
            .unwrap();
        let tag = storage
            .create_tag(CreateTagInput {
                title: "深度专注".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();
        storage
            .create_task(CreateTaskInput {
                title: "验证窄窗与宽屏二级目录栏".to_string(),
                project_id: Some(project.id),
                tag_ids: vec![tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut ctx = headless_context(Theme::light());

        // Verify adaptive outline width math across breakpoints.
        assert_eq!(
            compute_outline_width(840.0, true, true),
            Some(OUTLINE_COMPACT_WIDTH)
        );
        assert_eq!(
            compute_outline_width(2560.0, true, true),
            Some(OUTLINE_DEFAULT_WIDTH)
        );
        assert_eq!(compute_outline_width(840.0, false, true), None);
        assert_eq!(compute_outline_width(320.0, true, true), None);

        // 1. 840x560 minimum desktop window: Projects & Tags secondary outline + stage + inspector all fit!
        let mut min_target =
            Offscreen::new(840.0, 560.0, 1.0).expect("840x560 offscreen should initialize");
        for (view, outline_heading) in [
            (BuiltInView::Projects, "项目大纲"),
            (BuiltInView::Tags, "标签树"),
        ] {
            app.set_active_view(view);
            assert!(ctx.frame(&mut min_target, &mut app).drawn);
            let outline_title = find_text_bounds(&ctx, outline_heading).unwrap_or_else(|| {
                panic!("expected outline heading '{outline_heading}' at 840x560")
            });
            assert!(
                outline_title.x0 >= f64::from(ICON_RAIL_WIDTH),
                "secondary outline should start right of icon rail"
            );
            let splitters = splitter_bounds(&ctx);
            assert_eq!(splitters.len(), 1);
            let stage_left = ICON_RAIL_WIDTH + 1.0 + OUTLINE_COMPACT_WIDTH + 1.0;
            let stage_w = (splitters[0].x0 as f32) - stage_left;
            let inspector_w = 840.0 - splitters[0].x1 as f32;
            assert!(
                stage_w >= STAGE_MIN_WIDTH - 0.5,
                "840x560 {view:?} stage width must stay >= {STAGE_MIN_WIDTH}, got {stage_w}"
            );
            assert!(
                inspector_w >= INSPECTOR_MIN_WIDTH - 0.5,
                "840x560 {view:?} inspector width must stay >= {INSPECTOR_MIN_WIDTH}, got {inspector_w}"
            );
            let inspector_btn = find_node_bounds(&ctx, Role::Button, "检查器").unwrap();
            assert!(inspector_btn.x1 <= 840.5);
        }

        // Toggling `边栏` at 840x560 hides both icon rail and secondary outline together.
        let sidebar_btn = find_node_bounds(&ctx, Role::Button, "边栏").unwrap();
        click_bounds(&mut ctx, &mut min_target, &mut app, sidebar_btn);
        assert!(!app.show_sidebar());
        assert!(find_text_bounds(&ctx, "标签树").is_none());
        click_bounds(&mut ctx, &mut min_target, &mut app, sidebar_btn);
        assert!(app.show_sidebar());
        assert!(find_text_bounds(&ctx, "标签树").is_some());

        // 2. Defensive tiny window (320x240) renders both Projects and Tags without panicking.
        let mut tiny_target =
            Offscreen::new(320.0, 240.0, 1.0).expect("320x240 offscreen should initialize");
        for view in [BuiltInView::Projects, BuiltInView::Tags] {
            app.set_active_view(view);
            assert!(ctx.frame(&mut tiny_target, &mut app).drawn);
        }

        // 3. 2560x1440 widescreen (light & dark): outline stays compact, stage receives excess width.
        let mut wide_target =
            Offscreen::new(2560.0, 1440.0, 1.0).expect("2560x1440 offscreen should initialize");
        for theme in [Theme::light(), Theme::dark()] {
            ctx.set_theme(theme);
            for (view, outline_heading) in [
                (BuiltInView::Projects, "项目大纲"),
                (BuiltInView::Tags, "标签树"),
            ] {
                app.set_active_view(view);
                assert!(ctx.frame(&mut wide_target, &mut app).drawn);
                assert!(find_text_bounds(&ctx, outline_heading).is_some());
                let splitters = splitter_bounds(&ctx);
                assert_eq!(splitters.len(), 1);
                let stage_left = ICON_RAIL_WIDTH + 1.0 + OUTLINE_DEFAULT_WIDTH + 1.0;
                let stage_w = (splitters[0].x0 as f32) - stage_left;
                let inspector_w = 2560.0 - splitters[0].x1 as f32;
                assert!(
                    stage_w > 1900.0,
                    "2560x1440 {view:?} stage should get excess width (>1900px), got {stage_w}"
                );
                assert!(
                    (inspector_w - INSPECTOR_DEFAULT_WIDTH).abs() <= 1.0,
                    "2560x1440 {view:?} inspector should stay at {INSPECTOR_DEFAULT_WIDTH}, got {inspector_w}"
                );
            }
        }
    }
}
