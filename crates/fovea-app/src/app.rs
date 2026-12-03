//! CPUI immediate-mode application state and OmniFocus 4-inspired desktop shell.
//!
//! All SQLite reads and writes happen strictly on initialization, explicit CRUD mutations,
//! view/filter/search transitions, or manual refresh. [`App::ui`] renders solely from cached
//! in-memory view models so every frame performs zero SQLite I/O.

use std::path::Path;

use chrono::{Datelike, Local, NaiveDateTime};
use cpui::{App, Color, CursorIcon, IconName, Key, Response, Style, Ui};
use fovea_core::{
    CoreResult, CreateTaskInput, ProjectSummary, Storage, TagSummary, TaskItemView,
    TaskLifecycleStatus, WorkspaceCounts,
};
use uuid::Uuid;

use crate::error::AppResult;
use crate::theme::{
    COLOR_PROJECTS, Palette, first_note_line, format_compact_schedule, is_task_overdue,
};
use crate::views::{AppCommand, BuiltInView};
use crate::widgets::{
    ICON_RAIL_WIDTH, TOP_TOOLBAR_HEIGHT, canvas_activated, completion_circle_button, flag_button,
    meta_inline_item, note_indicator_icon, rail_nav_item, stage_action_icon_button, toolbar_button,
    toolbar_history_control, toolbar_quick_entry_button,
};

/// Logical pixel width of CPUI's resizable divider handle (`HANDLE` in `cpui::ui::resizable`).
const DIVIDER_WIDTH: f32 = 5.0;

/// Minimum logical width of the central pure-white task stage.
const STAGE_MIN_WIDTH: f32 = 260.0;

/// Default logical width of the right-hand inspector panel.
const INSPECTOR_DEFAULT_WIDTH: f32 = 300.0;

/// Minimum logical width of the right-hand inspector panel (matches [`STAGE_MIN_WIDTH`]).
const INSPECTOR_MIN_WIDTH: f32 = 260.0;

/// Default title assigned when creating a task via `+ 新建动作` with an empty quick-capture draft.
const DEFAULT_NEW_ACTION_TITLE: &str = "新建动作";

/// Deferred row-level interaction emitted during task list rendering and executed right after
/// exiting the scroll closure.
enum TaskRowAction {
    Select(Uuid),
    ToggleComplete(Uuid),
    ToggleFlag(Uuid),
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
    projects: Vec<ProjectSummary>,
    tags: Vec<TagSummary>,
    selected_task_id: Option<Uuid>,
    selected_project_id: Option<Uuid>,
    selected_tag_id: Option<Uuid>,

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
            projects: Vec::new(),
            tags: Vec::new(),
            selected_task_id: None,
            selected_project_id: None,
            selected_tag_id: None,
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

    /// Returns the ID of the currently selected task, if any.
    pub const fn selected_task_id(&self) -> Option<Uuid> {
        self.selected_task_id
    }

    /// Returns the currently selected hydrated [`TaskItemView`], if present in the cached list.
    pub fn selected_task(&self) -> Option<&TaskItemView> {
        let id = self.selected_task_id?;
        self.tasks.iter().find(|item| item.task.id == id)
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
            self.reload_current_view_recording_error();
        }
    }

    /// Navigates forward in view history if possible.
    pub fn go_forward(&mut self) {
        if self.history_index + 1 < self.view_history.len() {
            self.history_index += 1;
            self.active_view = self.view_history[self.history_index];
            self.clear_search_buffers();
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
            self.reload_current_view_recording_error();
        } else if was_searching {
            self.reload_current_view_recording_error();
        }
    }

    fn clear_search_buffers(&mut self) {
        self.search_query.clear();
        self.last_synced_search_query.clear();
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
            Err(err) => self.last_error = Some(err.to_string()),
        }
    }

    fn reload_current_view_recording_error(&mut self) {
        match self.load_current_view() {
            Ok(()) => self.last_error = None,
            Err(err) => self.last_error = Some(err.to_string()),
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
                self.projects = self.storage.list_projects(self.include_closed)?;
                let valid_project = self.selected_project_id.filter(|pid| {
                    self.projects
                        .iter()
                        .any(|summary| summary.project.id == *pid)
                });
                self.selected_project_id =
                    valid_project.or_else(|| self.projects.first().map(|s| s.project.id));
                self.tasks = match self.selected_project_id {
                    Some(pid) => self.storage.list_project_tasks(pid, self.include_closed)?,
                    None => Vec::new(),
                };
            }
            BuiltInView::Tags => {
                self.tags = self.storage.list_tags(self.include_closed)?;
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
        } else if ui.key_pressed(Key::Escape) && self.is_searching() {
            self.clear_search();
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
            "搜索结果"
        } else {
            view.label()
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
        } else {
            let display_count = match view {
                BuiltInView::Projects => self.projects.len(),
                BuiltInView::Tags => self.tags.len(),
                BuiltInView::Inbox | BuiltInView::Flagged => self.tasks.len(),
            };
            view.count_subtitle(display_count, self.include_closed)
        };

        let has_selected_task = self.selected_task().is_some();
        let can_move_up = self.can_move_selected_up();
        let can_move_down = self.can_move_selected_down();

        let mut move_up_clicked = false;
        let mut move_down_clicked = false;
        let mut delete_clicked = false;
        let mut clear_search_clicked = false;
        let mut new_project_selection: Option<Uuid> = None;
        let mut new_tag_selection: Option<Uuid> = None;

        ui.column().fill().bg(palette.stage_bg).children(|ui| {
            // Stage header: large themed bold title + muted count subtitle + selected-task actions
            ui.row()
                .w_fill()
                .px(24)
                .pt(16)
                .pb(10)
                .gap(12)
                .items_center()
                .children(|ui| {
                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.text(heading_title)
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

            // Inline quick-capture bar (always accessible for fast real SQLite entry)
            let quick_placeholder = if searching {
                "快速收集新任务到收件箱… 按 Enter 创建"
            } else {
                match view {
                    BuiltInView::Inbox => "快速收集到收件箱… 输入标题按 Enter 立即创建",
                    BuiltInView::Flagged => "快速添加已标注任务… 按 Enter 立即创建",
                    BuiltInView::Projects if self.selected_project_id.is_some() => {
                        "快速添加任务到当前项目… 按 Enter 立即创建"
                    }
                    BuiltInView::Tags if self.selected_tag_id.is_some() => {
                        "快速添加带当前标签的任务… 按 Enter 立即创建"
                    }
                    BuiltInView::Projects | BuiltInView::Tags => {
                        "快速收集新任务到收件箱… 按 Enter 立即创建"
                    }
                }
            };

            let mut quick_submitted = false;
            ui.column().w_fill().px(24).pb(10).gap(8).children(|ui| {
                let qc_resp = ui
                    .text_input(&mut self.quick_capture_draft)
                    .icon(IconName::Plus)
                    .placeholder(quick_placeholder)
                    .clearable()
                    .aria_label("快速收集任务标题")
                    .response();

                if std::mem::take(&mut self.focus_quick_capture_requested) {
                    ui.focus(&qc_resp);
                }
                if qc_resp.submitted() {
                    quick_submitted = true;
                }

                if let Some(err) = &self.last_error {
                    ui.alert(err).danger().title("操作异常");
                }
            });

            if quick_submitted && self.submit_quick_capture().is_some() {
                ui.request_repaint();
            }

            // Optional lightweight container selector strip when browsing Projects or Tags in Stage 2
            if !searching && view == BuiltInView::Projects && !self.projects.is_empty() {
                ui.flow()
                    .w_fill()
                    .px(24)
                    .pb(8)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        for summary in &self.projects {
                            let active = self.selected_project_id == Some(summary.project.id);
                            let chip_label = format!(
                                "{} ({})",
                                summary.project.title, summary.remaining_task_count
                            );
                            let btn = ui.button(&chip_label).small();
                            let clicked = if active {
                                btn.primary().clicked()
                            } else {
                                btn.outline().clicked()
                            };
                            if clicked {
                                new_project_selection = Some(summary.project.id);
                            }
                        }
                    });
            } else if !searching && view == BuiltInView::Tags && !self.tags.is_empty() {
                ui.flow()
                    .w_fill()
                    .px(24)
                    .pb(8)
                    .gap(6)
                    .items_center()
                    .children(|ui| {
                        for summary in &self.tags {
                            let active = self.selected_tag_id == Some(summary.tag.id);
                            let chip_label =
                                format!("{} ({})", summary.tag.title, summary.active_task_count);
                            let btn = ui.button(&chip_label).small();
                            let clicked = if active {
                                btn.primary().clicked()
                            } else {
                                btn.outline().clicked()
                            };
                            if clicked {
                                new_tag_selection = Some(summary.tag.id);
                            }
                        }
                    });
            }

            // Scrollable main task list (pure white canvas with OmniFocus fluid selected cards)
            let mut row_action: Option<TaskRowAction> = None;
            let mut empty_clear_search = false;

            ui.scroll().fill().children(|ui| {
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

            // Execute deferred actions cleanly outside scroll/item borrows.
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

        if clear_search_clicked {
            self.clear_search();
        }
        if let Some(pid) = new_project_selection {
            self.selected_project_id = Some(pid);
            self.reload_current_view_recording_error();
        }
        if let Some(tid) = new_tag_selection {
            self.selected_tag_id = Some(tid);
            self.reload_current_view_recording_error();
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

            // 2. Main horizontal shell: optional narrow icon rail + stage (+ optional inspector)
            ui.row().fill().children(|ui| {
                if self.show_sidebar {
                    self.render_icon_rail(ui, &palette, view_switched);
                    ui.container(Style::default().w(1).h_fill().bg(palette.rail_divider));
                }

                ui.column().fill().overflow_hidden().children(|ui| {
                    let rest_width = ui.available_width();
                    self.render_stage_and_inspector(ui, &palette, rest_width, now_local);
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
        CreateProjectInput, CreateTagInput, CreateTaskInput, SCHEMA_VERSION, Storage,
        TaskLifecycleStatus, normalize_defer_at, normalize_due_at,
    };
    use uuid::Uuid;

    use super::{
        DIVIDER_WIDTH, FoveaApp, INSPECTOR_DEFAULT_WIDTH, INSPECTOR_MIN_WIDTH, STAGE_MIN_WIDTH,
        compute_inspector_max_width, compute_stage_max_width, compute_stage_width,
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
}
