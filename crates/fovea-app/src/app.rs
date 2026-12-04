//! CPUI immediate-mode application state and OmniFocus 4-inspired desktop shell.
//!
//! All SQLite reads and writes happen strictly on initialization, explicit CRUD mutations,
//! view/filter/search transitions, or manual refresh. [`App::ui`] renders solely from cached
//! in-memory view models so every frame performs zero SQLite I/O.

use std::collections::{HashMap, HashSet};
use std::path::{Path, PathBuf};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, Local, NaiveDate, NaiveDateTime, TimeDelta, TimeZone, Utc};
use cpui::{
    Align, App, Color, CursorIcon, IconName, Key, Rect, Response, Style, Ui, Waker, Window,
};
use fovea_core::{
    BlockReason, CoreError, CoreResult, CreateFolderInput, CreateProjectInput, CreateTagInput,
    CreateTaskInput, DAILY_BACKUP_RETENTION, DueNotification, DueNotificationKind, ExportSummary,
    FloatingLocalDateTime, Folder, ForecastEntryKind as CoreForecastEntryKind, ImportReport,
    MAX_HIERARCHY_DEPTH, OrderMode, ProjectStatus, ProjectSummary, ProjectType, RepeatRule,
    Storage, TagStatus, TagSummary, TaskAvailability, TaskItemView, TaskLifecycleStatus,
    TaskUrgency, TaskViewFilter, UpdateFolderInput, UpdateProjectInput, UpdateTagInput,
    UpdateTaskInput, UtcTimestamp, WorkspaceCounts, normalize_due_at,
};
use uuid::Uuid;

use crate::appear::{AppearEntity, AppearSpec, AppearTracker, appear_reveal};
use crate::data_transfer::{
    DailyBackupStatus, DataPanelAction, DataTransferNotice, EXPORT_DIALOG_KEY, IMPORT_DIALOG_KEY,
    export_file_dialog, export_notice, format_daily_backup_error, format_export_error,
    format_import_error, import_file_dialog, import_notice, render_data_transfer_panel,
    resolve_export_destination,
};
use crate::display_popover::{
    AvailabilityBadgeKind, DisplayOptionsState, DisplayPanelAction, ViewAvailabilityFilter,
    render_availability_badge_with_palette, render_display_options_panel_with_palette,
};
use crate::error::AppResult;
use crate::forecast_ui::{
    DEFAULT_FORECAST_HORIZON_DAYS, ForecastEntryKind, ForecastFilterSelection,
    ForecastInspectorField, ForecastTaskRow, ForecastUiAction, ForecastUiModel, ForecastUiState,
    render_forecast_stage_with_appear,
};
use crate::inspector::{
    InspectorAction, InspectorDirtySkip, InspectorFocusRequest, InspectorRenderContext,
    InspectorState, render_inspector_panel,
};
use crate::notifier::{
    ActiveDueToast, DueAlertKind, DueNotificationScheduler, DuePollOutcome, NotificationUiAction,
    SafeDesktopNotifier, render_due_notification_banner,
};
use crate::outline::{
    ProjectOutlineRowKind, flatten_project_outline, flatten_tag_outline, folder_breadcrumb_path,
    folder_sibling_neighbors, format_core_error, project_sibling_neighbors,
    tag_ancestor_breadcrumb_path, tag_sibling_neighbors,
};
use crate::repeat_ui::{RepeatRuleSpec, render_repeat_chip_with_palette};
use crate::review_ui::{
    ReviewOutlineMode, ReviewProjectItem as ReviewUiProjectItem, ReviewTaskRow, ReviewUiAction,
    ReviewUiModel, ReviewUiState, render_review_outline, render_review_stage_with_appear,
};
use crate::search_ui::{
    GlobalSearchViewModel, SearchProjectHit, SearchScope, SearchStageScrollState, SearchTagHit,
    SearchTaskHit, SearchUiAction, render_global_search_stage_with_palette,
};
use crate::text_edit::{CloseInputItem, TextEditEvent, TextEditTracker, TextFieldKey};
use crate::theme::{
    COLOR_PROJECTS, Palette, first_note_line, format_compact_schedule, format_duration_short,
    project_status_icon, project_status_label, project_urgency, tag_status_label, task_urgency,
};
use crate::views::{AppCommand, BuiltInView};
use crate::widgets::{
    ICON_RAIL_WIDTH, TOP_TOOLBAR_HEIGHT, canvas_activated, chevron_toggle_button,
    clickable_meta_inline_item, completion_circle_button, due_soon_schedule_chip, flag_button,
    inherited_flag_chip, meta_inline_item, mini_solid_flag_indicator, note_indicator_icon,
    outline_icon_button, project_flag_button, rail_nav_item, stage_action_icon_button,
    toolbar_button, toolbar_button_response, toolbar_history_control, toolbar_quick_entry_button,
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

/// Default estimated logical height of one compact unselected task row slot (row + divider/spacing).
const DEFAULT_UNSELECTED_TASK_SLOT_H: f32 = 45.0;

/// Default estimated logical height of one expanded selected blue task card slot.
const DEFAULT_SELECTED_TASK_SLOT_H: f32 = 92.0;

/// Extra off-screen task rows rendered above and below the scroll viewport for smooth scrolling.
const TASK_LIST_OVERSCAN_ROWS: usize = 4;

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
    /// Snapshot of the text when the editor opened; untouched rename editors never write back.
    opened_snapshot: String,
    /// Monotonic edit sequence for resolving the latest truth across competing project title editors.
    edit_seq: u64,
}

/// Optional target field excluded from pre-flush right before explicitly persisting a new value
/// to that same `(entity, field)` (so all *other* dirty drafts still flush atomically first).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum FlushSkip {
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
    FolderTitle(Uuid),
    TagTitle(Uuid),
}

impl FlushSkip {
    const fn to_inspector_skip(self) -> InspectorDirtySkip {
        match self {
            Self::TaskTitle(id) => InspectorDirtySkip::TaskTitle(id),
            Self::TaskDefer(id) => InspectorDirtySkip::TaskDefer(id),
            Self::TaskDue(id) => InspectorDirtySkip::TaskDue(id),
            Self::TaskRepeat(id) => InspectorDirtySkip::TaskRepeat(id),
            Self::TaskEstimate(id) => InspectorDirtySkip::TaskEstimate(id),
            Self::TaskNote(id) => InspectorDirtySkip::TaskNote(id),
            Self::TaskPendingTag(id) => InspectorDirtySkip::TaskPendingTag(id),
            Self::TaskPendingTagAttach(task_id, tag_id) => {
                InspectorDirtySkip::TaskPendingTagAttach(task_id, tag_id)
            }
            Self::ProjectTitle(id) => InspectorDirtySkip::ProjectTitle(id),
            Self::ProjectDefer(id) => InspectorDirtySkip::ProjectDefer(id),
            Self::ProjectDue(id) => InspectorDirtySkip::ProjectDue(id),
            Self::ProjectNote(id) => InspectorDirtySkip::ProjectNote(id),
            Self::None | Self::FolderTitle(_) | Self::TagTitle(_) => InspectorDirtySkip::None,
        }
    }
}

/// Outcome of persisting a single dirty draft field to SQLite.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum DraftSaveOutcome {
    /// Persisted cleanly to SQLite.
    Saved,
    /// Target entity no longer exists in SQLite (`CoreError::NotFound`, e.g., soft-deleted
    /// concurrently by another connection); the obsolete draft was cleared and caches refreshed.
    EntityDeleted,
    /// Transient or recoverable storage error (e.g., `database is locked`); draft and error must
    /// be preserved and the caller must abort switching/closing.
    Failed,
}

/// Deferred shell interaction collected while building widgets that precede the right-hand
/// inspector (toolbar, icon rail, secondary outline, stage) and executed at the end of
/// [`FoveaApp::ui`] strictly AFTER every `TextInput` on the frame has consumed same-frame text/IME
/// events.
enum DeferredShellAction {
    ToggleSidebar,
    GoBack,
    GoForward,
    SetViewFilter(TaskViewFilter),
    SetDueSoonDays(u32),
    ReportError(String),
    /// Ask where to save a JSON export (`F-70`).
    RequestDataExport,
    /// Ask which JSON export to import and merge (`F-71`).
    RequestDataImport,
    CreateNewAction,
    RequestFocusQuickEntry,
    ToggleInspector,
    SyncSearchQuery,
    NavigateView(BuiltInView),
    Refresh,
    OpenOutlineEditor(OutlineEditorMode),
    SubmitOutlineEditor,
    CancelOutlineEditor,
    MoveFolderUp(Uuid),
    MoveFolderDown(Uuid),
    DeleteFolder(Uuid),
    ToggleProjectFlag(Uuid),
    MoveProjectUp(Uuid),
    MoveProjectDown(Uuid),
    DeleteProject(Uuid),
    ProjectOutline(ProjectOutlineAction),
    ToggleTagStatus(Uuid),
    MoveTagUp(Uuid),
    MoveTagDown(Uuid),
    DeleteTag(Uuid),
    TagOutline(TagOutlineAction),
    SubmitQuickCapture,
    TaskRow(TaskRowAction),
    ClearSearch,
    SetSearchScope(SearchScope),
    Forecast(ForecastUiAction),
    Review(ReviewUiAction),
    Search(SearchUiAction),
    Notification(NotificationUiAction),
    InspectProject,
    StartEditProjectTitle(Uuid),
    CommitProjectTitle(Uuid),
    CancelProjectTitle,
    StartEditProjectNote(Uuid),
    CommitProjectNote(Uuid),
    CancelProjectNote,
    SetProjectStatus(Uuid, ProjectStatus),
    CtaCreateProject(Option<Uuid>),
    CtaCreateFolder(Option<Uuid>),
    CtaCreateRootTag,
    MoveSelectedTaskUp,
    MoveSelectedTaskDown,
    DeleteSelectedTask,
}

/// Deferred row-level interaction emitted during task list rendering and executed right after
/// exiting the scroll closure.
enum TaskRowAction {
    Select(Uuid),
    OpenInspectorField(Uuid, InspectorFocusRequest),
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

/// Shared wakeup state coordinated between [`FoveaApp::ui`] and the desktop background wake
/// timer thread in `lib.rs` (unused by headless `cpui::Offscreen` tests).
#[derive(Default)]
pub(crate) struct WakeScheduleState {
    pub next_wakeup_at: Option<DateTime<Utc>>,
    pub waker: Option<Waker>,
    pub stopped: bool,
}

fn local_naive_to_utc(
    local: NaiveDateTime,
    fallback_ref: Option<(NaiveDateTime, DateTime<Utc>)>,
) -> DateTime<Utc> {
    if let Some(dt) = Local
        .from_local_datetime(&local)
        .earliest()
        .or_else(|| Local.from_local_datetime(&local).latest())
    {
        return dt.with_timezone(&Utc);
    }
    if let Some((ref_local, ref_utc)) = fallback_ref {
        return ref_utc + local.signed_duration_since(ref_local);
    }
    let now_utc = Utc::now();
    let now_local = now_utc.with_timezone(&Local).naive_local();
    now_utc + local.signed_duration_since(now_local)
}

/// In-memory bookkeeping for the daily automatic backups (`F-72`).
struct DailyBackupState {
    /// Local calendar day of the most recent attempt. A day is attempted once, whether or not
    /// it succeeded, so a full disk cannot turn every frame into a failing backup.
    last_attempt_date: Option<NaiveDate>,
    /// Snapshot of the backup directory taken after the most recent attempt.
    status: DailyBackupStatus,
}

/// Main CPUI application holding Fovea's in-process SQLite storage and cached view state.
pub struct FoveaApp {
    storage: Storage,
    active_view: BuiltInView,
    view_history: Vec<BuiltInView>,
    history_index: usize,
    view_filter: TaskViewFilter,
    display_options: DisplayOptionsState,
    search_query: String,
    last_synced_search_query: String,
    search_scope: SearchScope,
    global_search_model: GlobalSearchViewModel,
    search_scroll_state: SearchStageScrollState,

    // Cached v0.2 Forecast (`F-51`), Review (`F-52`), and Due Notification (`F-60`) state.
    forecast_model: ForecastUiModel,
    forecast_ui_state: ForecastUiState,
    forecast_filter: ForecastFilterSelection,
    forecast_show_deferred: bool,
    review_model: ReviewUiModel,
    review_ui_state: ReviewUiState,
    review_outline_mode: ReviewOutlineMode,
    selected_review_project_id: Option<Uuid>,
    due_scheduler: DueNotificationScheduler,
    desktop_notifier: SafeDesktopNotifier,
    /// Local calendar date at the most recent view/data load (for zero-SQL midnight rollover checks).
    last_loaded_local_date: Option<NaiveDate>,
    /// Earliest strictly-future UTC instant when a task's availability/urgency or a project's
    /// review status changes (e.g. intra-day `defer_at`, `due_at`, `due_soon`, or local midnight).
    next_temporal_boundary_at: Option<DateTime<Utc>>,
    /// Optional shared wake schedule slot connected to the desktop wake timer thread in `lib.rs`.
    wake_slot: Option<Arc<(Mutex<WakeScheduleState>, Condvar)>>,
    /// Deterministic UTC wall-clock override for headless tests (`None` in production).
    test_clock_utc: Option<DateTime<Utc>>,

    show_sidebar: bool,
    show_inspector: bool,
    inspector_width: f32,

    // Cached read models populated only on init, mutations, view/filter switches, or refresh.
    counts: WorkspaceCounts,
    journal_mode: String,
    due_soon_days: u32,
    tasks: Vec<TaskItemView>,
    folders: Vec<Folder>,
    /// All non-soft-deleted projects (active, on-hold, completed, dropped) for inspector dropdowns.
    all_projects: Vec<ProjectSummary>,
    projects: Vec<ProjectSummary>,
    tags: Vec<TagSummary>,
    collapsed_folder_ids: HashSet<Uuid>,
    collapsed_tag_ids: HashSet<Uuid>,
    selected_task_id: Option<Uuid>,
    selected_folder_id: Option<Uuid>,
    selected_project_id: Option<Uuid>,
    selected_tag_id: Option<Uuid>,

    // In-memory inspector & inline editor states (no SQLite I/O on idle frames).
    inspector: InspectorState,
    outline_editor: Option<OutlineEditorState>,
    outline_editor_was_focused: bool,
    focus_outline_editor_requested: bool,
    editing_project_title: Option<Uuid>,
    project_title_draft: String,
    project_title_opened_snapshot: String,
    project_title_edit_seq: u64,
    project_title_was_focused: bool,
    focus_project_title_requested: bool,
    editing_project_note: Option<Uuid>,
    project_note_draft: String,
    project_note_opened_snapshot: String,
    project_note_edit_seq: u64,
    project_note_was_focused: bool,
    focus_project_note_requested: bool,
    /// Strictly increasing counter assigned to every live project draft text edit so competing
    /// editors for the same `(project_id, field)` converge on the single latest truth.
    next_edit_seq: u64,

    quick_capture_draft: String,
    inbox_quick_entry_mode: bool,
    focus_quick_capture_requested: bool,
    focus_search_requested: bool,
    sync_rail_focus_requested: bool,
    /// Unified focus, cursor/selection mirror, same-frame blur replay, and cross-input click
    /// isolation across all editable text inputs in the shell.
    text_edit: TextEditTracker,
    /// Actions emitted by toolbar/rail/outline/stage widgets during [`FoveaApp::ui`] and executed
    /// after all text inputs (including the inspector) have processed same-frame input.
    deferred_shell_actions: Vec<DeferredShellAction>,
    /// Set by [`App::close_requested`] when a live text input holds focus so CPUI runs one redraw
    /// frame (`runner.rs:360-365`) to consume any queued text/IME commit before flushing & closing
    /// via [`Ui::close_window`].
    pending_close_window: bool,
    last_error: Option<String>,
    /// Outcome of the most recent successful JSON export or import in this session.
    last_data_transfer_notice: Option<DataTransferNotice>,
    /// Daily automatic backups (`F-72`); `None` until [`FoveaApp::enable_daily_backups`].
    daily_backup: Option<DailyBackupState>,
    /// Tracks the most recently observed logical window width for outline visibility checks.
    last_window_w: f32,
    /// Virtualized main-stage task list viewport & inner content rects from the last layout pass.
    task_list_viewport_rect: Rect,
    task_list_content_rect: Rect,
    last_task_list_scroll_y: f32,
    task_list_unselected_h: f32,
    task_list_selected_h: f32,
    pending_scroll_to_task: Option<Uuid>,
    pending_scroll_to_project_outline: Option<AppearEntity>,
    pending_scroll_to_tag_outline: Option<Uuid>,
    /// Tracks newly created tasks, projects, folders, and tags currently playing their smooth
    /// CPUI entrance transition (startup items and view switches bypass animation completely).
    appear: AppearTracker,
    /// Monotonic counter of SQLite query/mutation batches executed by [`FoveaApp`].
    sqlite_io_count: u64,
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
        // Keep SQLite busy_timeout bounded on UI connections so an external writer lock fails
        // promptly and preserves user drafts instead of stalling the UI thread for seconds.
        if let Ok(current_timeout_ms) =
            storage
                .connection()
                .pragma_query_value(None, "busy_timeout", |row| row.get::<_, i64>(0))
            && current_timeout_ms > 100
        {
            let _ = storage
                .connection()
                .busy_timeout(Duration::from_millis(100));
        }

        let now_utc = Utc::now();
        let now_local = now_utc.with_timezone(&Local).naive_local();
        let today = now_local.date();
        let counts = storage.get_workspace_counts_filtered_at(
            now_local,
            now_utc,
            TaskViewFilter::Remaining,
        )?;
        let journal_mode = storage.journal_mode()?.to_ascii_uppercase();
        let due_soon_days = storage.get_due_soon_days()?;
        let mut app = Self {
            storage,
            active_view: BuiltInView::Inbox,
            view_history: vec![BuiltInView::Inbox],
            history_index: 0,
            view_filter: TaskViewFilter::Remaining,
            display_options: DisplayOptionsState::new(
                ViewAvailabilityFilter::Remaining,
                due_soon_days,
            ),
            search_query: String::new(),
            last_synced_search_query: String::new(),
            search_scope: SearchScope::CurrentView,
            global_search_model: GlobalSearchViewModel::default(),
            search_scroll_state: SearchStageScrollState::default(),
            forecast_model: ForecastUiModel::from_rows(
                today,
                now_local,
                Vec::new(),
                ForecastFilterSelection::All,
                true,
                None,
            ),
            forecast_ui_state: ForecastUiState::default(),
            forecast_filter: ForecastFilterSelection::All,
            forecast_show_deferred: true,
            review_model: ReviewUiModel {
                today,
                now_local,
                outline_mode: ReviewOutlineMode::DueOnly,
                projects: Vec::new(),
                selected_project_id: None,
                selected_project_tasks: Vec::new(),
                selected_task_id: None,
            },
            review_ui_state: ReviewUiState::default(),
            review_outline_mode: ReviewOutlineMode::DueOnly,
            selected_review_project_id: None,
            due_scheduler: DueNotificationScheduler::new(),
            desktop_notifier: SafeDesktopNotifier::new(true),
            last_loaded_local_date: None,
            next_temporal_boundary_at: None,
            wake_slot: None,
            test_clock_utc: None,
            show_sidebar: true,
            show_inspector: true,
            inspector_width: INSPECTOR_DEFAULT_WIDTH,
            counts,
            journal_mode,
            due_soon_days,
            tasks: Vec::new(),
            folders: Vec::new(),
            all_projects: Vec::new(),
            projects: Vec::new(),
            tags: Vec::new(),
            collapsed_folder_ids: HashSet::new(),
            collapsed_tag_ids: HashSet::new(),
            selected_task_id: None,
            selected_folder_id: None,
            selected_project_id: None,
            selected_tag_id: None,
            inspector: InspectorState::default(),
            outline_editor: None,
            outline_editor_was_focused: false,
            focus_outline_editor_requested: false,
            editing_project_title: None,
            project_title_draft: String::new(),
            project_title_opened_snapshot: String::new(),
            project_title_edit_seq: 0,
            project_title_was_focused: false,
            focus_project_title_requested: false,
            editing_project_note: None,
            project_note_draft: String::new(),
            project_note_opened_snapshot: String::new(),
            project_note_edit_seq: 0,
            project_note_was_focused: false,
            focus_project_note_requested: false,
            next_edit_seq: 1,
            quick_capture_draft: String::new(),
            inbox_quick_entry_mode: false,
            focus_quick_capture_requested: false,
            focus_search_requested: false,
            sync_rail_focus_requested: false,
            text_edit: TextEditTracker::default(),
            deferred_shell_actions: Vec::new(),
            pending_close_window: false,
            last_error: None,
            last_data_transfer_notice: None,
            daily_backup: None,
            last_window_w: 1120.0,
            task_list_viewport_rect: Rect::default(),
            task_list_content_rect: Rect::default(),
            last_task_list_scroll_y: 0.0,
            task_list_unselected_h: DEFAULT_UNSELECTED_TASK_SLOT_H,
            task_list_selected_h: DEFAULT_SELECTED_TASK_SLOT_H,
            pending_scroll_to_task: None,
            pending_scroll_to_project_outline: None,
            pending_scroll_to_tag_outline: None,
            appear: AppearTracker::default(),
            sqlite_io_count: 1,
        };
        app.load_current_view_at(now_local, now_utc)?;
        let _ = app.poll_due_notifications_internal(Instant::now(), now_local);
        Ok(app)
    }

    /// Attaches a shared wakeup schedule slot used by the desktop runner in `lib.rs` to wake a
    /// resting native window at the next temporal or notification boundary.
    pub(crate) fn attach_desktop_wake_slot(&mut self) -> Arc<(Mutex<WakeScheduleState>, Condvar)> {
        let now_utc = self.now_utc();
        let initial_wakeup = self.next_wakeup_at(now_utc);
        let slot = Arc::new((
            Mutex::new(WakeScheduleState {
                next_wakeup_at: Some(initial_wakeup),
                waker: None,
                stopped: false,
            }),
            Condvar::new(),
        ));
        self.wake_slot = Some(Arc::clone(&slot));
        slot
    }

    /// Sets or clears a deterministic UTC clock override for headless tests.
    ///
    /// Pass `None` to restore the real system clock (`Utc::now()`).
    pub fn set_test_clock(&mut self, now_utc: Option<DateTime<Utc>>) {
        self.test_clock_utc = now_utc;
    }

    fn now_utc(&self) -> DateTime<Utc> {
        self.test_clock_utc.unwrap_or_else(Utc::now)
    }

    fn now_local(&self) -> NaiveDateTime {
        self.now_utc().with_timezone(&Local).naive_local()
    }

    /// Computes the earliest strictly-future UTC instant when a resting desktop window should wake
    /// to evaluate due notifications, intra-day `defer_at`/`due_at` unlocks, or local midnight.
    pub fn next_wakeup_at(&self, now_utc: DateTime<Utc>) -> DateTime<Utc> {
        let min_wakeup = now_utc + TimeDelta::milliseconds(50);
        let now_local = now_utc.with_timezone(&Local).naive_local();

        // `DueNotificationScheduler` tracks `last_polled_local` and `snoozed_until` in local wall
        // clock; pass `now_local.and_utc()` so both share the exact same clock epoch, then map the
        // resulting relative delay back onto `now_utc`.
        let now_local_epoch = now_local.and_utc();
        let sched_wake_epoch = self.due_scheduler.next_wakeup_at(now_local_epoch);
        let sched_delta = sched_wake_epoch
            .signed_duration_since(now_local_epoch)
            .max(TimeDelta::milliseconds(50));
        let mut earliest = now_utc + sched_delta;

        if let Some(boundary_utc) = self.next_temporal_boundary_at {
            if boundary_utc > now_utc {
                earliest = earliest.min(boundary_utc);
            } else {
                earliest = earliest.min(min_wakeup);
            }
        }

        if let Some(next_date) = now_local.date().succ_opt()
            && let Some(next_midnight_local) = next_date.and_hms_opt(0, 0, 0)
        {
            let next_midnight_utc =
                local_naive_to_utc(next_midnight_local, Some((now_local, now_utc)));
            if next_midnight_utc > now_utc {
                earliest = earliest.min(next_midnight_utc);
            }
        }

        earliest.max(min_wakeup)
    }

    fn publish_desktop_wakeup(&self, ui: &Ui<'_>, now_utc: DateTime<Utc>) {
        let Some(slot) = &self.wake_slot else {
            return;
        };
        let target = self.next_wakeup_at(now_utc);
        let (lock, cvar) = &**slot;
        let mut state = lock.lock().unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.waker.is_none() {
            state.waker = Some(ui.waker());
        }
        if state.next_wakeup_at != Some(target) {
            state.next_wakeup_at = Some(target);
            cvar.notify_one();
        }
    }

    /// Returns the cached next temporal boundary (for diagnostics and deterministic tests).
    pub const fn next_temporal_boundary_at(&self) -> Option<DateTime<Utc>> {
        self.next_temporal_boundary_at
    }

    /// Replaces the desktop notification backend (useful for headless tests with
    /// [`crate::notifier::RecordingSystemNotifier`] or custom host integrations).
    pub fn set_desktop_notifier(&mut self, notifier: SafeDesktopNotifier) {
        self.desktop_notifier = notifier;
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

    /// Returns the active [`TaskViewFilter`] (`AvailableOnly` | `Remaining` | `All`).
    pub const fn view_filter(&self) -> TaskViewFilter {
        self.view_filter
    }

    /// Returns whether completed and dropped tasks are currently included in views and search.
    pub const fn include_closed(&self) -> bool {
        matches!(self.view_filter, TaskViewFilter::All)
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
        if !self.flush_pending_edits() {
            return;
        }
        self.search_query = query.into();
        self.last_synced_search_query = self.search_query.clone();
        self.reset_task_list_scroll_cache();
        self.appear.clear_tasks();
        self.reload_current_view_recording_error();
    }

    /// Clears the active search query and reloads the current built-in view.
    pub fn clear_search(&mut self) {
        if self.search_query.is_empty() && self.last_synced_search_query.is_empty() {
            return;
        }
        if !self.flush_pending_edits() {
            return;
        }
        self.search_query.clear();
        self.last_synced_search_query.clear();
        self.global_search_model = GlobalSearchViewModel::default();
        self.search_scroll_state.reset();
        self.reset_task_list_scroll_cache();
        self.appear.clear_tasks();
        self.reload_current_view_recording_error();
    }

    /// Returns the currently active search scope (`CurrentView` vs `Everywhere`).
    pub const fn search_scope(&self) -> SearchScope {
        self.search_scope
    }

    /// Switches the search scope (`CurrentView` vs `Everywhere`) and reloads cached results when
    /// a search query is active.
    pub fn set_search_scope(&mut self, scope: SearchScope) {
        if self.search_scope == scope {
            return;
        }
        if !self.flush_pending_edits() {
            return;
        }
        self.search_scope = scope;
        self.search_scroll_state.reset();
        self.reset_task_list_scroll_cache();
        self.appear.clear_tasks();
        if self.is_searching() {
            self.reload_current_view_recording_error();
        }
    }

    /// Returns the cached cross-view global search results for `SearchScope::Everywhere`.
    pub fn global_search_model(&self) -> &GlobalSearchViewModel {
        &self.global_search_model
    }

    /// Returns the cached Forecast view model (`F-51`).
    pub fn forecast_model(&self) -> &ForecastUiModel {
        &self.forecast_model
    }

    /// Returns the cached Review view model (`F-52`).
    pub fn review_model(&self) -> &ReviewUiModel {
        &self.review_model
    }

    /// Returns the currently selected project ID in the Review view, if any.
    pub const fn selected_review_project_id(&self) -> Option<Uuid> {
        self.selected_review_project_id
    }

    /// Returns the currently active in-app due notification toasts (`F-60`).
    pub fn active_due_toasts(&self) -> &[ActiveDueToast] {
        self.due_scheduler.active_toasts()
    }

    /// Polls due/due-soon notifications at explicit deterministic clocks (`now_monotonic`,
    /// `now_local`), respecting the 30s throttle and triggering a full workspace cache reload when
    /// local midnight (`00:00`) or a scheduled temporal boundary is crossed.
    pub fn poll_due_notifications_at(
        &mut self,
        now_monotonic: Instant,
        now_local: NaiveDateTime,
    ) -> DuePollOutcome {
        let now_utc = local_naive_to_utc(now_local, None);
        let outcome = self.poll_due_notifications_internal(now_monotonic, now_local);
        let boundary_crossed = self
            .next_temporal_boundary_at
            .is_some_and(|ts| now_utc >= ts);
        let date_rolled = self
            .last_loaded_local_date
            .is_some_and(|prev| prev != now_local.date());
        if outcome.date_changed
            || self.due_scheduler.take_daily_refresh_flag()
            || date_rolled
            || boundary_crossed
        {
            self.reload_all_at_recording_error(now_local, now_utc);
        }
        outcome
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

    /// Returns whether the top toolbar `快速入口` (`F-01`) Inbox-capture mode is currently active.
    pub const fn is_inbox_quick_entry_mode(&self) -> bool {
        self.inbox_quick_entry_mode
    }

    /// Returns a shared reference to the underlying [`Storage`].
    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    /// Returns a mutable reference to the underlying [`Storage`].
    pub fn storage_mut(&mut self) -> &mut Storage {
        &mut self.storage
    }

    /// Returns all cached non-soft-deleted projects (including closed projects) used by inspector
    /// selectors.
    pub fn all_projects(&self) -> &[ProjectSummary] {
        &self.all_projects
    }

    /// Returns the total number of SQLite query/mutation batches executed by [`FoveaApp`].
    /// Used in tests to assert strictly zero SQLite I/O on idle rendering frames.
    pub const fn sqlite_io_count(&self) -> u64 {
        self.sqlite_io_count
    }

    /// Returns the currently cached configurable "Due Soon" threshold in days (`settings.due_soon_days`).
    pub const fn due_soon_days(&self) -> u32 {
        self.due_soon_days
    }

    /// Persists a new positive `due_soon_days` threshold to SQLite `settings` and reloads cached
    /// views so main-stage and inspector urgency highlights update immediately.
    pub fn set_due_soon_days(&mut self, days: u32) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        match self.storage.set_due_soon_days(days) {
            Ok(saved) => {
                self.due_soon_days = saved;
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Re-queries [`WorkspaceCounts`], SQLite `journal_mode`, `settings.due_soon_days`, and the
    /// current view from [`Storage`].
    pub fn refresh(&mut self) -> CoreResult<()> {
        if !self.flush_pending_edits() {
            return Err(CoreError::Storage(
                self.last_error
                    .clone()
                    .unwrap_or_else(|| "无法保存当前修改".to_string()),
            ));
        }
        self.appear.clear();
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

    /// Outcome of the most recent successful JSON export or import in this session.
    pub fn last_data_transfer_notice(&self) -> Option<&DataTransferNotice> {
        self.last_data_transfer_notice.as_ref()
    }

    /// Exports the whole workspace as JSON to `destination` (`F-70`).
    ///
    /// Pending drafts are saved first so the file matches what is on screen. Returns `None` and
    /// records a user-facing error when a draft cannot be saved or the file cannot be written.
    pub fn export_data_to(&mut self, destination: impl AsRef<Path>) -> Option<ExportSummary> {
        if !self.flush_pending_edits() {
            return None;
        }
        self.sqlite_io_count += 1;
        match self.storage.export_json_to_file(destination) {
            Ok(summary) => {
                self.last_error = None;
                self.last_data_transfer_notice = Some(export_notice(&summary));
                Some(summary)
            }
            Err(err) => {
                self.last_error = Some(format_export_error(&err));
                None
            }
        }
    }

    /// Imports the JSON export at `source` and merges it into the workspace (`F-71`), then
    /// reloads every cached view.
    ///
    /// Pending drafts are saved first so they take part in the merge with their real
    /// modification time. Returns `None` and records a user-facing error when a draft cannot be
    /// saved or the file is rejected; a rejected file leaves the database untouched.
    pub fn import_data_from(&mut self, source: impl AsRef<Path>) -> Option<ImportReport> {
        if !self.flush_pending_edits() {
            return None;
        }
        self.sqlite_io_count += 1;
        match self.storage.import_json_from_file(source) {
            Ok(report) => {
                // Imported rows may rename, move, or delete anything on screen.
                self.cancel_all_inline_editors();
                self.appear.clear();
                self.reload_all_recording_error();
                self.last_data_transfer_notice = Some(import_notice(&report));
                Some(report)
            }
            Err(err) => {
                self.last_error = Some(format_import_error(&err));
                None
            }
        }
    }

    /// Turns on daily automatic backups into `backup_dir` (`F-72`) and takes today's snapshot
    /// right away if the day does not have one yet.
    ///
    /// From then on a snapshot is also taken the first time a frame runs on a new local
    /// calendar day, and only the newest [`DAILY_BACKUP_RETENTION`] snapshots are kept. Returns
    /// `false` and records a user-facing error when today's snapshot could not be ensured; the
    /// app keeps working either way.
    pub fn enable_daily_backups(&mut self, backup_dir: impl Into<PathBuf>) -> bool {
        self.daily_backup = Some(DailyBackupState {
            last_attempt_date: None,
            status: DailyBackupStatus {
                directory: backup_dir.into(),
                latest: None,
                snapshot_count: 0,
            },
        });
        self.run_daily_backup_if_due(self.now_local().date())
    }

    /// Current state of the daily automatic backups, or `None` when they are not enabled.
    pub fn daily_backup_status(&self) -> Option<&DailyBackupStatus> {
        self.daily_backup.as_ref().map(|state| &state.status)
    }

    /// Ensures `today` has a snapshot unless this session already tried for that day.
    ///
    /// Costs one date comparison on every other call, so it is safe to call each frame. Returns
    /// `false` only when an attempt was made and failed.
    fn run_daily_backup_if_due(&mut self, today: NaiveDate) -> bool {
        let Some(state) = self.daily_backup.as_mut() else {
            return true;
        };
        if state.last_attempt_date == Some(today) {
            return true;
        }
        state.last_attempt_date = Some(today);
        let directory = state.status.directory.clone();

        self.sqlite_io_count += 1;
        let outcome = self
            .storage
            .run_daily_backup(&directory, today, DAILY_BACKUP_RETENTION);
        // Refresh what the data panel shows from the directory itself, so it is accurate after
        // a failed attempt too.
        let snapshots = fovea_core::list_daily_backups(&directory).unwrap_or_default();
        if let Some(state) = self.daily_backup.as_mut() {
            state.status.latest = snapshots.first().map(|snapshot| snapshot.date);
            state.status.snapshot_count = snapshots.len();
        }
        match outcome {
            Ok(_) => true,
            Err(err) => {
                self.last_error = Some(format_daily_backup_error(&err));
                false
            }
        }
    }

    /// Opens the system "save as" dialog for a JSON export once pending drafts are saved.
    fn request_data_export(&mut self, ui: &mut Ui<'_>) {
        if !self.flush_pending_edits() {
            return;
        }
        ui.show_file_dialog(EXPORT_DIALOG_KEY, export_file_dialog(self.now_local()));
    }

    /// Opens the system "open file" dialog for a JSON import once pending drafts are saved.
    fn request_data_import(&mut self, ui: &mut Ui<'_>) {
        if !self.flush_pending_edits() {
            return;
        }
        ui.show_file_dialog(IMPORT_DIALOG_KEY, import_file_dialog());
    }

    /// Runs the export or import whose file dialog was answered on this frame.
    fn handle_data_transfer_dialog_results(&mut self, ui: &mut Ui<'_>) {
        let picked = |ui: &Ui<'_>, key: &str| -> Option<PathBuf> {
            ui.file_dialog_result(key)
                .and_then(|paths| paths.first().cloned())
        };

        let notice = if let Some(path) = picked(ui, EXPORT_DIALOG_KEY) {
            match resolve_export_destination(&path) {
                Ok(destination) => self.export_data_to(destination).is_some(),
                Err(message) => {
                    self.last_error = Some(message);
                    false
                }
            }
        } else if let Some(path) = picked(ui, IMPORT_DIALOG_KEY) {
            self.import_data_from(path).is_some()
        } else {
            return;
        };

        if notice && let Some(notice) = &self.last_data_transfer_notice {
            ui.toast(&notice.title)
                .description(&notice.detail)
                .success();
        }
        ui.request_repaint();
    }

    /// Toggles visibility of the left narrow colored icon rail.
    pub fn toggle_sidebar(&mut self) {
        self.show_sidebar = !self.show_sidebar;
    }

    /// Toggles visibility of the right-hand inspector panel.
    pub fn toggle_inspector(&mut self) {
        if self.show_inspector && !self.flush_pending_edits() {
            return;
        }
        self.show_inspector = !self.show_inspector;
        if !self.show_inspector {
            self.inspector.clear_focus_flags();
        }
    }

    /// Sets the active view-level [`TaskViewFilter`] (`F-56`) and reloads cached views from SQLite.
    pub fn set_view_filter(&mut self, filter: TaskViewFilter) {
        if self.view_filter == filter {
            self.display_options.sync_from(
                ViewAvailabilityFilter::from_core(filter),
                self.due_soon_days,
            );
            return;
        }
        if !self.flush_pending_edits() {
            return;
        }
        self.view_filter = filter;
        self.display_options.sync_from(
            ViewAvailabilityFilter::from_core(filter),
            self.due_soon_days,
        );
        self.reset_task_list_scroll_cache();
        self.appear.clear();
        self.reload_current_view_recording_error();
    }

    /// Cycles the active view filter (`Remaining -> AvailableOnly -> NextOnly -> All -> Remaining`)
    /// via shortcut (`Ctrl+Shift+H`).
    pub fn cycle_view_filter(&mut self) {
        let next = match self.view_filter {
            TaskViewFilter::Remaining => TaskViewFilter::AvailableOnly,
            TaskViewFilter::AvailableOnly => TaskViewFilter::NextOnly,
            TaskViewFilter::NextOnly => TaskViewFilter::All,
            TaskViewFilter::All => TaskViewFilter::Remaining,
        };
        self.set_view_filter(next);
    }

    /// Toggles `include_closed` (`All` vs `Remaining`) and reloads the view.
    pub fn toggle_include_closed(&mut self) {
        let next = if self.include_closed() {
            TaskViewFilter::Remaining
        } else {
            TaskViewFilter::All
        };
        self.set_view_filter(next);
    }

    /// Navigates backward in view history if possible.
    pub fn go_back(&mut self) {
        if self.history_index > 0 {
            if !self.flush_pending_edits() {
                return;
            }
            self.history_index -= 1;
            self.active_view = self.view_history[self.history_index];
            self.inspector.inspect_project_override = false;
            self.inbox_quick_entry_mode = false;
            self.reset_task_list_scroll_cache();
            self.appear.clear();
            self.clear_search_buffers();
            self.cancel_all_inline_editors();
            self.reload_current_view_recording_error();
        }
    }

    /// Navigates forward in view history if possible.
    pub fn go_forward(&mut self) {
        if self.history_index + 1 < self.view_history.len() {
            if !self.flush_pending_edits() {
                return;
            }
            self.history_index += 1;
            self.active_view = self.view_history[self.history_index];
            self.inspector.inspect_project_override = false;
            self.inbox_quick_entry_mode = false;
            self.reset_task_list_scroll_cache();
            self.appear.clear();
            self.clear_search_buffers();
            self.cancel_all_inline_editors();
            self.reload_current_view_recording_error();
        }
    }

    /// Navigates to `view`, pushing onto view history when changing view, exiting active search,
    /// and reloading the view cache from SQLite.
    fn navigate_to_view(&mut self, view: BuiltInView) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        let was_searching = self.is_searching();
        self.clear_search_buffers();
        self.inbox_quick_entry_mode = false;
        if self.active_view != view {
            self.view_history.truncate(self.history_index + 1);
            self.view_history.push(view);
            self.history_index = self.view_history.len() - 1;
            self.active_view = view;
            self.inspector.inspect_project_override = false;
            self.reset_task_list_scroll_cache();
            self.appear.clear();
            self.cancel_all_inline_editors();
            self.reload_current_view_recording_error();
        } else if was_searching {
            self.reset_task_list_scroll_cache();
            self.appear.clear_tasks();
            self.reload_current_view_recording_error();
        }
        true
    }

    fn reset_task_list_scroll_cache(&mut self) {
        self.task_list_content_rect = Rect::default();
        self.last_task_list_scroll_y = 0.0;
        self.pending_scroll_to_task = None;
    }

    fn is_projects_outline_visible(&self) -> bool {
        self.active_view == BuiltInView::Projects
            && self.active_outline_width(self.last_window_w).is_some()
    }

    fn is_tags_outline_visible(&self) -> bool {
        self.active_view == BuiltInView::Tags
            && self.active_outline_width(self.last_window_w).is_some()
    }

    fn clear_search_buffers(&mut self) {
        self.search_query.clear();
        self.last_synced_search_query.clear();
    }

    fn clear_project_title_inline_editor(&mut self) {
        self.editing_project_title = None;
        self.project_title_draft.clear();
        self.project_title_opened_snapshot.clear();
        self.project_title_edit_seq = 0;
        self.project_title_was_focused = false;
        self.focus_project_title_requested = false;
    }

    fn clear_project_note_inline_editor(&mut self) {
        self.editing_project_note = None;
        self.project_note_draft.clear();
        self.project_note_opened_snapshot.clear();
        self.project_note_edit_seq = 0;
        self.project_note_was_focused = false;
        self.focus_project_note_requested = false;
    }

    fn cancel_project_inline_editors(&mut self) {
        self.clear_project_title_inline_editor();
        self.clear_project_note_inline_editor();
    }

    fn cancel_outline_editor(&mut self) {
        self.outline_editor = None;
        self.outline_editor_was_focused = false;
        self.focus_outline_editor_requested = false;
    }

    fn cancel_all_inline_editors(&mut self) {
        self.cancel_outline_editor();
        self.cancel_project_inline_editors();
    }

    fn bump_edit_seq(&mut self) -> u64 {
        let seq = self.next_edit_seq;
        self.next_edit_seq = self.next_edit_seq.wrapping_add(1).max(1);
        seq
    }

    /// Propagates a live edit of `project_id`'s title from any editor (inspector, main stage, or
    /// outline rename) to every other open editor bound to the same project title with a strictly
    /// increasing `edit_seq`.
    fn sync_live_project_title(&mut self, project_id: Uuid, new_draft: String) {
        let seq = self.bump_edit_seq();
        if self.inspector.project_drafts.project_id == Some(project_id) {
            self.inspector
                .project_drafts
                .sync_external_title_draft(project_id, &new_draft, seq);
        }
        if self.editing_project_title == Some(project_id) {
            self.project_title_draft = new_draft.clone();
            self.project_title_edit_seq = seq;
        }
        if let Some(editor) = self.outline_editor.as_mut()
            && editor.mode == (OutlineEditorMode::RenameProject { project_id })
        {
            editor.draft = new_draft;
            editor.edit_seq = seq;
        }
    }

    /// Propagates a live edit of `project_id`'s note between the inspector and main-stage editor
    /// with a strictly increasing `edit_seq`.
    fn sync_live_project_note(&mut self, project_id: Uuid, new_draft: String) {
        let seq = self.bump_edit_seq();
        if self.inspector.project_drafts.project_id == Some(project_id) {
            self.inspector
                .project_drafts
                .sync_external_note_draft(project_id, &new_draft, seq);
        }
        if self.editing_project_note == Some(project_id) {
            self.project_note_draft = new_draft;
            self.project_note_edit_seq = seq;
        }
    }

    /// Marks every open editor bound to `project_id`'s title as cleanly synced to `saved_title`
    /// right after SQLite persists a title change from any entry point.
    fn mark_all_project_title_editors_saved(&mut self, project_id: Uuid, saved_title: &str) {
        self.inspector
            .project_drafts
            .mark_title_saved(project_id, saved_title);
        if self.editing_project_title == Some(project_id) {
            self.project_title_draft = saved_title.to_string();
            self.project_title_opened_snapshot = saved_title.to_string();
        }
        if let Some(editor) = self.outline_editor.as_mut()
            && editor.mode == (OutlineEditorMode::RenameProject { project_id })
        {
            editor.draft = saved_title.to_string();
            editor.opened_snapshot = saved_title.to_string();
        }
    }

    /// Marks every open editor bound to `project_id`'s note as cleanly synced to `saved_note`
    /// right after SQLite persists a note change from any entry point.
    fn mark_all_project_note_editors_saved(&mut self, project_id: Uuid, saved_note: &str) {
        self.inspector
            .project_drafts
            .mark_note_saved(project_id, saved_note);
        if self.editing_project_note == Some(project_id) {
            self.project_note_draft = saved_note.to_string();
            self.project_note_opened_snapshot = saved_note.to_string();
        }
    }

    /// Returns the latest live title draft and persisted baseline for `project_id` across all
    /// currently open editors, ensuring newly opened editors start from the single latest truth.
    fn current_project_title_draft_and_baseline(&self, project_id: Uuid) -> (String, String, u64) {
        let base = self
            .all_projects
            .iter()
            .find(|s| s.project.id == project_id)
            .map(|s| s.project.title.clone())
            .unwrap_or_default();
        let mut best: Option<(u64, String)> = None;
        if self.inspector.project_drafts.project_id == Some(project_id)
            && self.inspector.project_drafts.is_title_dirty()
        {
            best = Some((
                self.inspector.project_drafts.title_edit_seq,
                self.inspector.project_drafts.title.clone(),
            ));
        }
        if self.editing_project_title == Some(project_id)
            && self.project_title_draft != self.project_title_opened_snapshot
            && best
                .as_ref()
                .is_none_or(|(seq, _)| self.project_title_edit_seq >= *seq)
        {
            best = Some((
                self.project_title_edit_seq,
                self.project_title_draft.clone(),
            ));
        }
        if let Some(editor) = &self.outline_editor
            && editor.mode == (OutlineEditorMode::RenameProject { project_id })
            && editor.draft != editor.opened_snapshot
            && best.as_ref().is_none_or(|(seq, _)| editor.edit_seq >= *seq)
        {
            best = Some((editor.edit_seq, editor.draft.clone()));
        }
        match best {
            Some((seq, draft)) => (draft, base, seq),
            None => (base.clone(), base, 0),
        }
    }

    /// Returns the latest live note draft and persisted baseline for `project_id`.
    fn current_project_note_draft_and_baseline(&self, project_id: Uuid) -> (String, String, u64) {
        let base = self
            .all_projects
            .iter()
            .find(|s| s.project.id == project_id)
            .and_then(|s| s.project.note.clone())
            .unwrap_or_default();
        let mut best: Option<(u64, String)> = None;
        if self.inspector.project_drafts.project_id == Some(project_id)
            && self.inspector.project_drafts.is_note_dirty()
        {
            best = Some((
                self.inspector.project_drafts.note_edit_seq,
                self.inspector.project_drafts.note.clone(),
            ));
        }
        if self.editing_project_note == Some(project_id)
            && self.project_note_draft != self.project_note_opened_snapshot
            && best
                .as_ref()
                .is_none_or(|(seq, _)| self.project_note_edit_seq >= *seq)
        {
            best = Some((self.project_note_edit_seq, self.project_note_draft.clone()));
        }
        match best {
            Some((seq, draft)) => (draft, base, seq),
            None => (base.clone(), base, 0),
        }
    }

    fn discard_deleted_task_drafts(&mut self, task_id: Uuid) {
        if self.inspector.task_drafts.task_id == Some(task_id) {
            self.inspector.task_drafts.clear();
        }
        self.text_edit.remove_entity(task_id);
    }

    fn discard_deleted_project_drafts(&mut self, project_id: Uuid) {
        if self.inspector.project_drafts.project_id == Some(project_id) {
            self.inspector.project_drafts.clear();
        }
        if self.editing_project_title == Some(project_id) {
            self.clear_project_title_inline_editor();
        }
        if self.editing_project_note == Some(project_id) {
            self.clear_project_note_inline_editor();
        }
        if self
            .outline_editor
            .as_ref()
            .is_some_and(|e| e.mode == OutlineEditorMode::RenameProject { project_id })
        {
            self.cancel_outline_editor();
        }
        self.text_edit.remove_entity(project_id);
    }

    fn discard_deleted_folder_drafts(&mut self, folder_id: Uuid) {
        if self
            .outline_editor
            .as_ref()
            .is_some_and(|e| e.mode == OutlineEditorMode::RenameFolder { folder_id })
        {
            self.cancel_outline_editor();
        }
    }

    fn discard_deleted_tag_drafts(&mut self, tag_id: Uuid) {
        if self
            .outline_editor
            .as_ref()
            .is_some_and(|e| e.mode == OutlineEditorMode::RenameTag { tag_id })
        {
            self.cancel_outline_editor();
        }
    }

    fn start_edit_project_title(&mut self, project_id: Uuid) {
        if self.editing_project_title == Some(project_id) {
            self.focus_project_title_requested = true;
            return;
        }
        let (draft, baseline, edit_seq) = self.current_project_title_draft_and_baseline(project_id);
        self.editing_project_title = Some(project_id);
        self.project_title_draft = draft;
        self.project_title_opened_snapshot = baseline;
        self.project_title_edit_seq = edit_seq;
        self.focus_project_title_requested = true;
    }

    fn start_edit_project_note(&mut self, project_id: Uuid) {
        if self.editing_project_note == Some(project_id) {
            self.focus_project_note_requested = true;
            return;
        }
        let (draft, baseline, edit_seq) = self.current_project_note_draft_and_baseline(project_id);
        self.editing_project_note = Some(project_id);
        self.project_note_draft = draft;
        self.project_note_opened_snapshot = baseline;
        self.project_note_edit_seq = edit_seq;
        self.focus_project_note_requested = true;
    }

    fn cancel_stage_project_title_edit(&mut self) {
        if let Some(pid) = self.editing_project_title {
            let baseline = self.project_title_opened_snapshot.clone();
            let seq = self.project_title_edit_seq;
            if self.inspector.project_drafts.project_id == Some(pid)
                && self.inspector.project_drafts.title_edit_seq <= seq
            {
                self.inspector.project_drafts.reset_title(&baseline);
            }
            if let Some(editor) = self.outline_editor.as_mut()
                && editor.mode == (OutlineEditorMode::RenameProject { project_id: pid })
                && editor.edit_seq <= seq
            {
                editor.draft = baseline;
            }
        }
        self.clear_project_title_inline_editor();
    }

    fn cancel_stage_project_note_edit(&mut self) {
        if let Some(pid) = self.editing_project_note {
            let baseline = self.project_note_opened_snapshot.clone();
            let seq = self.project_note_edit_seq;
            if self.inspector.project_drafts.project_id == Some(pid)
                && self.inspector.project_drafts.note_edit_seq <= seq
            {
                self.inspector
                    .project_drafts
                    .mark_note_saved(pid, &baseline);
            }
        }
        self.clear_project_note_inline_editor();
    }

    /// Returns whether any editable draft text input currently holds focus and its bound entity
    /// still exists in SQLite. Used by [`App::close_requested`] to defer window closing by one
    /// redraw frame so CPUI drains any queued IME/text commit before flushing to SQLite.
    fn has_live_focused_text_input(&self) -> bool {
        if self.show_inspector {
            if self.inspector.task_drafts.has_focused_input()
                && let Some(tid) = self.inspector.task_drafts.task_id
                && self.storage.get_task(tid).ok().flatten().is_some()
            {
                return true;
            }
            if self.inspector.project_drafts.has_focused_input()
                && let Some(pid) = self.inspector.project_drafts.project_id
                && self.storage.get_project(pid).ok().flatten().is_some()
            {
                return true;
            }
        }
        if self.project_title_was_focused
            && let Some(pid) = self.editing_project_title
            && self.storage.get_project(pid).ok().flatten().is_some()
        {
            return true;
        }
        if self.project_note_was_focused
            && let Some(pid) = self.editing_project_note
            && self.storage.get_project(pid).ok().flatten().is_some()
        {
            return true;
        }
        if self.outline_editor_was_focused
            && let Some(editor) = &self.outline_editor
        {
            let alive = match editor.mode {
                OutlineEditorMode::RenameFolder { folder_id } => self
                    .storage
                    .list_active_folders()
                    .ok()
                    .is_some_and(|fs| fs.iter().any(|f| f.id == folder_id)),
                OutlineEditorMode::RenameProject { project_id } => self
                    .storage
                    .get_project(project_id)
                    .ok()
                    .flatten()
                    .is_some(),
                OutlineEditorMode::RenameTag { tag_id } => self
                    .storage
                    .list_tags(true)
                    .ok()
                    .is_some_and(|ts| ts.iter().any(|s| s.tag.id == tag_id)),
                OutlineEditorMode::CreateFolder { .. }
                | OutlineEditorMode::CreateProject { .. }
                | OutlineEditorMode::CreateTag { .. } => false,
            };
            if alive {
                return true;
            }
        }
        false
    }

    /// Formats a storage mutation error and, when SQLite reports `NotFound` (e.g., an entity was
    /// soft-deleted concurrently by another connection), refreshes in-memory caches immediately
    /// while preserving the user-facing error message.
    fn handle_mutation_error(&mut self, err: CoreError) {
        let should_reload = matches!(err, CoreError::NotFound(_));
        let err_msg = format_core_error(&err);
        if should_reload {
            let _ = self.reload_all();
        }
        self.last_error = Some(err_msg);
    }

    fn collect_folder_subtree_ids(&self, root_folder_id: Uuid) -> HashSet<Uuid> {
        let mut ids = HashSet::new();
        let mut stack = vec![root_folder_id];
        while let Some(fid) = stack.pop() {
            if ids.insert(fid) {
                for folder in &self.folders {
                    if folder.parent_folder_id == Some(fid) {
                        stack.push(folder.id);
                    }
                }
            }
        }
        ids
    }

    fn compute_next_temporal_boundary_at(
        &self,
        now_local: NaiveDateTime,
        now_utc: DateTime<Utc>,
    ) -> Option<DateTime<Utc>> {
        let mut earliest: Option<DateTime<Utc>> = None;
        let mut consider_utc = |ts: DateTime<Utc>| {
            if ts > now_utc {
                earliest = Some(match earliest {
                    Some(prev) => prev.min(ts),
                    None => ts,
                });
            }
        };

        // 1. Next local midnight (`00:00:00`) boundary.
        if let Some(next_date) = now_local.date().succ_opt()
            && let Some(next_midnight_local) = next_date.and_hms_opt(0, 0, 0)
        {
            consider_utc(local_naive_to_utc(
                next_midnight_local,
                Some((now_local, now_utc)),
            ));
        }

        // 2. Active/on-hold project periodic review boundaries (`next_review_at > now_utc`).
        for summary in &self.all_projects {
            if matches!(
                summary.project.status,
                ProjectStatus::Active | ProjectStatus::OnHold
            ) && let Some(next_rev) = summary.project.next_review_at()
            {
                consider_utc(next_rev.to_datetime());
            }
        }

        // 3. Single lightweight SQL query for earliest strictly-future `defer_at`, `due_at`, and
        //    `due_at - due_soon_days` across active non-deleted tasks and active/on-hold projects.
        let now_str = now_local.format("%Y-%m-%dT%H:%M").to_string();
        let due_soon_delta = TimeDelta::try_days(i64::from(self.due_soon_days));
        let due_soon_cutoff_str = due_soon_delta
            .and_then(|d| now_local.checked_add_signed(d))
            .filter(|dt| dt.year() <= 9999)
            .map(|dt| dt.format("%Y-%m-%dT%H:%M").to_string())
            .unwrap_or_else(|| "9999-12-31T23:59".to_string());

        let query_res: Result<[Option<String>; 6], _> = self.storage.connection().query_row(
            "SELECT
                (SELECT MIN(defer_at) FROM tasks
                 WHERE deleted_at IS NULL AND completed_at IS NULL AND dropped_at IS NULL
                   AND defer_at IS NOT NULL AND defer_at > ?1),
                (SELECT MIN(due_at) FROM tasks
                 WHERE deleted_at IS NULL AND completed_at IS NULL AND dropped_at IS NULL
                   AND due_at IS NOT NULL AND due_at > ?1),
                (SELECT MIN(due_at) FROM tasks
                 WHERE deleted_at IS NULL AND completed_at IS NULL AND dropped_at IS NULL
                   AND due_at IS NOT NULL AND due_at > ?2),
                (SELECT MIN(defer_at) FROM projects
                 WHERE deleted_at IS NULL AND status IN ('active', 'on_hold')
                   AND defer_at IS NOT NULL AND defer_at > ?1),
                (SELECT MIN(due_at) FROM projects
                 WHERE deleted_at IS NULL AND status IN ('active', 'on_hold')
                   AND due_at IS NOT NULL AND due_at > ?1),
                (SELECT MIN(due_at) FROM projects
                 WHERE deleted_at IS NULL AND status IN ('active', 'on_hold')
                   AND due_at IS NOT NULL AND due_at > ?2)",
            (&now_str, &due_soon_cutoff_str),
            |row| {
                Ok([
                    row.get(0)?,
                    row.get(1)?,
                    row.get(2)?,
                    row.get(3)?,
                    row.get(4)?,
                    row.get(5)?,
                ])
            },
        );

        if let Ok([t_defer, t_due, t_due_soon, p_defer, p_due, p_due_soon]) = query_res {
            for raw in [t_defer, t_due, p_defer, p_due].into_iter().flatten() {
                if let Ok(dt) = NaiveDateTime::parse_from_str(&raw, "%Y-%m-%dT%H:%M") {
                    consider_utc(local_naive_to_utc(dt, Some((now_local, now_utc))));
                }
            }
            if let Some(delta) = due_soon_delta {
                for raw in [t_due_soon, p_due_soon].into_iter().flatten() {
                    if let Ok(dt) = NaiveDateTime::parse_from_str(&raw, "%Y-%m-%dT%H:%M")
                        && let Some(trigger_local) = dt.checked_sub_signed(delta)
                    {
                        consider_utc(local_naive_to_utc(
                            trigger_local,
                            Some((now_local, now_utc)),
                        ));
                    }
                }
            }
        }

        earliest
    }

    fn reload_all(&mut self) -> CoreResult<()> {
        let now_utc = self.now_utc();
        let now_local = now_utc.with_timezone(&Local).naive_local();
        self.reload_all_at(now_local, now_utc)
    }

    fn reload_all_at(
        &mut self,
        now_local: NaiveDateTime,
        now_utc: DateTime<Utc>,
    ) -> CoreResult<()> {
        self.sqlite_io_count += 1;
        self.journal_mode = self.storage.journal_mode()?.to_ascii_uppercase();
        self.load_current_view_at(now_local, now_utc)?;
        // Poll due notifications BEFORE reconciling stale banners so crossing a deadline boundary
        // delivers any newly escalated `DueSoon -> Overdue` desktop notification first, and then
        // `poll_due_notifications_internal` reconciles active banners against the fresh snapshot.
        self.due_scheduler.mark_dirty();
        let _ = self.poll_due_notifications_internal(Instant::now(), now_local);
        Ok(())
    }

    fn reload_all_recording_error(&mut self) {
        let now_utc = self.now_utc();
        let now_local = now_utc.with_timezone(&Local).naive_local();
        self.reload_all_at_recording_error(now_local, now_utc);
    }

    fn reload_all_at_recording_error(&mut self, now_local: NaiveDateTime, now_utc: DateTime<Utc>) {
        match self.reload_all_at(now_local, now_utc) {
            Ok(()) => self.last_error = None,
            Err(err) => self.last_error = Some(format_core_error(&err)),
        }
    }

    fn reload_current_view_recording_error(&mut self) {
        let now_utc = self.now_utc();
        let now_local = now_utc.with_timezone(&Local).naive_local();
        match self.load_current_view_at(now_local, now_utc) {
            Ok(()) => self.last_error = None,
            Err(err) => self.last_error = Some(format_core_error(&err)),
        }
    }

    fn load_current_view_at(
        &mut self,
        now_local: NaiveDateTime,
        now_utc: DateTime<Utc>,
    ) -> CoreResult<()> {
        self.sqlite_io_count += 1;
        self.due_soon_days = self.storage.get_due_soon_days()?;
        self.counts =
            self.storage
                .get_workspace_counts_filtered_at(now_local, now_utc, self.view_filter)?;
        self.display_options.sync_from(
            ViewAvailabilityFilter::from_core(self.view_filter),
            self.due_soon_days,
        );
        self.folders = self.storage.list_active_folders()?;
        self.all_projects = self.storage.list_projects(true)?;
        let include_closed = self.include_closed();
        self.projects = if include_closed {
            self.all_projects.clone()
        } else {
            self.all_projects
                .iter()
                .filter(|s| {
                    matches!(
                        s.project.status,
                        ProjectStatus::Active | ProjectStatus::OnHold
                    )
                })
                .cloned()
                .collect()
        };
        self.tags = self.storage.list_tags(true)?;

        // Clean up any dangling drafts bound to entities that have been soft-deleted in SQLite
        // (preserving drafts for projects/tasks that still exist in `all_projects` / DB even when
        // hidden by the current `view_filter`).
        if let Some(pid) = self.inspector.project_drafts.project_id
            && !self.all_projects.iter().any(|s| s.project.id == pid)
        {
            self.inspector.project_drafts.clear();
        }
        if let Some(pid) = self.editing_project_title
            && !self.all_projects.iter().any(|s| s.project.id == pid)
        {
            self.clear_project_title_inline_editor();
        }
        if let Some(pid) = self.editing_project_note
            && !self.all_projects.iter().any(|s| s.project.id == pid)
        {
            self.clear_project_note_inline_editor();
        }
        if let Some(editor) = &self.outline_editor {
            let deleted = match editor.mode {
                OutlineEditorMode::RenameFolder { folder_id } => {
                    !self.folders.iter().any(|f| f.id == folder_id)
                }
                OutlineEditorMode::RenameProject { project_id } => {
                    !self.all_projects.iter().any(|s| s.project.id == project_id)
                }
                OutlineEditorMode::RenameTag { tag_id } => {
                    !self.tags.iter().any(|s| s.tag.id == tag_id)
                }
                OutlineEditorMode::CreateFolder { .. }
                | OutlineEditorMode::CreateProject { .. }
                | OutlineEditorMode::CreateTag { .. } => false,
            };
            if deleted {
                self.cancel_outline_editor();
            }
        }

        let today = now_local.date();
        self.last_loaded_local_date = Some(today);
        self.next_temporal_boundary_at = self.compute_next_temporal_boundary_at(now_local, now_utc);

        let search = self.search_query.trim().to_string();
        if !search.is_empty() && self.search_scope == SearchScope::Everywhere {
            let res = self
                .storage
                .search_workspace(&search, self.view_filter, now_local)?;
            let project_paths: HashMap<Uuid, String> = self
                .all_projects
                .iter()
                .map(|summary| {
                    let mut crumbs =
                        folder_breadcrumb_path(&self.folders, summary.project.folder_id);
                    crumbs.push(summary.project.title.clone());
                    (summary.project.id, crumbs.join(" / "))
                })
                .collect();

            let matched_projects: Vec<SearchProjectHit> = res
                .projects
                .iter()
                .map(|hit| {
                    let folder_path =
                        folder_breadcrumb_path(&self.folders, hit.summary.project.folder_id);
                    SearchProjectHit::from_summary(&hit.summary, folder_path, &search, 72)
                })
                .collect();
            let matched_tags: Vec<SearchTagHit> = res
                .tags
                .iter()
                .map(|summary| {
                    let ancestors = tag_ancestor_breadcrumb_path(&self.tags, summary.tag.id);
                    SearchTagHit::from_summary(summary, ancestors)
                })
                .collect();
            let matched_tasks: Vec<SearchTaskHit> = res
                .tasks
                .iter()
                .cloned()
                .map(|view| {
                    let project_path = view
                        .task
                        .project_id
                        .and_then(|pid| project_paths.get(&pid).cloned())
                        .or_else(|| view.project_title.clone());
                    let availability = view.availability;
                    let is_next = view.is_next_action;
                    let urgency = task_urgency(&view, now_local, self.due_soon_days);
                    SearchTaskHit::from_task_view(
                        view,
                        project_path,
                        availability,
                        is_next,
                        urgency,
                        &search,
                        72,
                    )
                })
                .collect();

            self.tasks = res.tasks;
            self.global_search_model = GlobalSearchViewModel {
                query: res.query,
                scope: SearchScope::Everywhere,
                current_view_label: Some(self.active_view.label().to_string()),
                include_closed,
                matched_projects,
                matched_tags,
                matched_tasks,
            };
            self.reconcile_selected_task();
            return Ok(());
        }

        match self.active_view {
            BuiltInView::Inbox => {
                self.tasks = self
                    .storage
                    .list_inbox_tasks_filtered(self.view_filter, now_local)?;
            }
            BuiltInView::Flagged => {
                self.tasks = self
                    .storage
                    .list_flagged_tasks_filtered(self.view_filter, now_local)?;
            }
            BuiltInView::Projects => {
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
                    self.clear_project_title_inline_editor();
                }
                if self.editing_project_note != self.selected_project_id {
                    self.clear_project_note_inline_editor();
                }
                self.tasks = match self.selected_project_id {
                    Some(pid) => self.storage.list_project_tasks_filtered(
                        pid,
                        self.view_filter,
                        now_local,
                    )?,
                    None if !search.is_empty() => {
                        if let Some(fid) = self.selected_folder_id {
                            let subtree = self.collect_folder_subtree_ids(fid);
                            let mut combined = Vec::new();
                            for summary in &self.projects {
                                if summary
                                    .project
                                    .folder_id
                                    .is_some_and(|f| subtree.contains(&f))
                                {
                                    combined.extend(self.storage.list_project_tasks_filtered(
                                        summary.project.id,
                                        self.view_filter,
                                        now_local,
                                    )?);
                                }
                            }
                            combined
                        } else {
                            Vec::new()
                        }
                    }
                    None => Vec::new(),
                };
            }
            BuiltInView::Tags => {
                let valid_tag = self
                    .selected_tag_id
                    .filter(|tid| self.tags.iter().any(|summary| summary.tag.id == *tid));
                self.selected_tag_id = valid_tag.or_else(|| self.tags.first().map(|s| s.tag.id));
                self.tasks = match self.selected_tag_id {
                    Some(tid) => {
                        self.storage
                            .list_tag_tasks_filtered(tid, self.view_filter, now_local)?
                    }
                    None => Vec::new(),
                };
            }
            BuiltInView::Forecast => {
                let forecast = self.storage.get_forecast_view(
                    today,
                    DEFAULT_FORECAST_HORIZON_DAYS as u32,
                    self.view_filter,
                    now_local,
                )?;
                let mut rows = Vec::new();
                let mut seen_task_ids = HashSet::new();
                let mut unique_tasks = Vec::new();

                for item in forecast.past_overdue {
                    if seen_task_ids.insert(item.task.task.id) {
                        unique_tasks.push(item.task.clone());
                    }
                    rows.push(ForecastTaskRow::from_task_item(
                        &item.task,
                        ForecastEntryKind::Overdue,
                        item.bucket_time.date(),
                        now_local,
                        self.due_soon_days,
                    ));
                }
                for bucket in forecast.days {
                    for item in bucket.items {
                        if seen_task_ids.insert(item.task.task.id) {
                            unique_tasks.push(item.task.clone());
                        }
                        let kind = match item.kind {
                            CoreForecastEntryKind::Due => ForecastEntryKind::DueOnDate,
                            CoreForecastEntryKind::DeferredAvailable => {
                                ForecastEntryKind::DeferredOnDate
                            }
                            CoreForecastEntryKind::DeferredAndDue => {
                                ForecastEntryKind::BothDueAndDeferred
                            }
                        };
                        rows.push(ForecastTaskRow::from_task_item(
                            &item.task,
                            kind,
                            bucket.date,
                            now_local,
                            self.due_soon_days,
                        ));
                    }
                }
                for item in forecast.future {
                    if seen_task_ids.insert(item.task.task.id) {
                        unique_tasks.push(item.task.clone());
                    }
                    let kind = match item.kind {
                        CoreForecastEntryKind::Due => ForecastEntryKind::DueOnDate,
                        CoreForecastEntryKind::DeferredAvailable => {
                            ForecastEntryKind::DeferredOnDate
                        }
                        CoreForecastEntryKind::DeferredAndDue => {
                            ForecastEntryKind::BothDueAndDeferred
                        }
                    };
                    rows.push(ForecastTaskRow::from_task_item(
                        &item.task,
                        kind,
                        item.bucket_time.date(),
                        now_local,
                        self.due_soon_days,
                    ));
                }

                self.tasks = unique_tasks;
                if !search.is_empty() {
                    self.tasks = self
                        .storage
                        .filter_tasks_by_query(std::mem::take(&mut self.tasks), &search)?;
                }
                self.reconcile_selected_task();
                self.forecast_model = ForecastUiModel::from_rows(
                    today,
                    now_local,
                    rows,
                    self.forecast_filter,
                    self.forecast_show_deferred,
                    self.selected_task_id,
                );
                return Ok(());
            }
            BuiltInView::Review => {
                let core_projects = self
                    .storage
                    .list_review_projects_at(false, now_local, now_utc)?;
                let ui_projects: Vec<ReviewUiProjectItem> = core_projects
                    .into_iter()
                    .map(|item| {
                        let folder_path =
                            folder_breadcrumb_path(&self.folders, item.project.folder_id);
                        let next_review_date = item
                            .next_review_at
                            .as_ref()
                            .map(|ts| ts.to_datetime().with_timezone(&Local).date_naive());
                        ReviewUiProjectItem::with_optional_cadence(
                            item.project.id,
                            item.project.title,
                            item.project.note,
                            folder_path,
                            item.project.status,
                            item.project.project_type,
                            item.project.flagged,
                            item.project.last_reviewed_at,
                            item.project.review_interval_days,
                            next_review_date,
                            item.is_due_for_review,
                            item.remaining_task_count as usize,
                            item.next_action_count as usize,
                            today,
                        )
                    })
                    .collect();

                let probe_model = ReviewUiModel {
                    today,
                    now_local,
                    outline_mode: self.review_outline_mode,
                    projects: ui_projects,
                    selected_project_id: self.selected_review_project_id,
                    selected_project_tasks: Vec::new(),
                    selected_task_id: None,
                };
                let visible_ids: Vec<Uuid> = probe_model
                    .visible_outline_projects()
                    .into_iter()
                    .map(|p| p.project_id)
                    .collect();
                let valid_selected = self
                    .selected_review_project_id
                    .filter(|pid| visible_ids.contains(pid));
                self.selected_review_project_id =
                    valid_selected.or_else(|| visible_ids.first().copied());

                self.tasks = match self.selected_review_project_id {
                    Some(pid) => self.storage.list_project_tasks_filtered(
                        pid,
                        self.view_filter,
                        now_local,
                    )?,
                    None => Vec::new(),
                };
                if !search.is_empty() {
                    self.tasks = self
                        .storage
                        .filter_tasks_by_query(std::mem::take(&mut self.tasks), &search)?;
                }
                self.reconcile_selected_task();
                let selected_project_tasks: Vec<ReviewTaskRow> = self
                    .tasks
                    .iter()
                    .map(|item| {
                        ReviewTaskRow::from_task_item(
                            item,
                            item.availability == TaskAvailability::Available,
                            item.is_next_action,
                            now_local,
                            self.due_soon_days,
                        )
                    })
                    .collect();

                self.review_model = ReviewUiModel {
                    today,
                    now_local,
                    outline_mode: self.review_outline_mode,
                    projects: probe_model.projects,
                    selected_project_id: self.selected_review_project_id,
                    selected_project_tasks,
                    selected_task_id: self.selected_task_id,
                };
                return Ok(());
            }
        }

        if !search.is_empty() {
            self.tasks = self
                .storage
                .filter_tasks_by_query(std::mem::take(&mut self.tasks), &search)?;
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
        if let Some(tid) = self.inspector.task_drafts.task_id
            && !self.tasks.iter().any(|item| item.task.id == tid)
        {
            // Never silently discard uncommitted dirty drafts (e.g. a task temporarily left
            // search results after another field changed, or while a write lock blocked flush).
            // Only clear when the task was soft-deleted in SQLite or all drafts are clean.
            let exists_in_db = self.storage.get_task(tid).ok().flatten().is_some();
            if !exists_in_db || !self.inspector.task_drafts.has_dirty_edits() {
                self.inspector.task_drafts.clear();
            }
        }
    }

    // -----------------------------------------------------------------------
    // Folder, Project, and Tag outline selection & CRUD actions
    // -----------------------------------------------------------------------

    /// Selects `folder_id` in the Projects outline sidebar (clearing any active project selection).
    pub fn select_folder(&mut self, folder_id: Uuid) {
        if !self.flush_pending_edits() {
            return;
        }
        self.clear_search_buffers();
        self.inbox_quick_entry_mode = false;
        self.cancel_project_inline_editors();
        self.selected_folder_id = Some(folder_id);
        self.selected_project_id = None;
        self.selected_task_id = None;
        self.inspector.inspect_project_override = false;
        self.reset_task_list_scroll_cache();
        self.appear.clear_tasks();
        self.reload_current_view_recording_error();
    }

    /// Selects `project_id` in the Projects outline sidebar and loads its task list from SQLite.
    pub fn select_project(&mut self, project_id: Uuid) {
        if !self.flush_pending_edits() {
            return;
        }
        self.clear_search_buffers();
        self.inbox_quick_entry_mode = false;
        if self.selected_project_id != Some(project_id) {
            self.cancel_project_inline_editors();
        }
        self.selected_folder_id = None;
        self.selected_project_id = Some(project_id);
        self.selected_task_id = None;
        self.inspector.inspect_project_override = false;
        self.reset_task_list_scroll_cache();
        self.appear.clear_tasks();
        self.reload_current_view_recording_error();
    }

    /// Selects `tag_id` in the Tags outline sidebar and loads its associated tasks from SQLite.
    pub fn select_tag(&mut self, tag_id: Uuid) {
        if !self.flush_pending_edits() {
            return;
        }
        self.clear_search_buffers();
        self.inbox_quick_entry_mode = false;
        self.selected_tag_id = Some(tag_id);
        self.inspector.inspect_project_override = false;
        self.reset_task_list_scroll_cache();
        self.appear.clear_tasks();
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

    fn open_outline_editor(&mut self, mode: OutlineEditorMode) {
        // Re-clicking the rename/create button for the exact same open editor must NEVER clobber
        // the user's already-typed draft; simply refocus the active input.
        if self.outline_editor.as_ref().is_some_and(|e| e.mode == mode) {
            self.focus_outline_editor_requested = true;
            return;
        }
        // Switching to a different outline editor flushes any prior pending edits first.
        if self.outline_editor.is_some() && !self.flush_pending_edits() {
            return;
        }
        let (draft, opened_snapshot, edit_seq) = match mode {
            OutlineEditorMode::CreateFolder { .. }
            | OutlineEditorMode::CreateProject { .. }
            | OutlineEditorMode::CreateTag { .. } => (String::new(), String::new(), 0),
            OutlineEditorMode::RenameFolder { folder_id } => {
                let title = self
                    .folders
                    .iter()
                    .find(|f| f.id == folder_id)
                    .map(|f| f.title.clone())
                    .unwrap_or_default();
                (title.clone(), title, 0)
            }
            OutlineEditorMode::RenameProject { project_id } => {
                self.current_project_title_draft_and_baseline(project_id)
            }
            OutlineEditorMode::RenameTag { tag_id } => {
                let title = self
                    .tags
                    .iter()
                    .find(|s| s.tag.id == tag_id)
                    .map(|s| s.tag.title.clone())
                    .unwrap_or_default();
                (title.clone(), title, 0)
            }
        };
        self.outline_editor = Some(OutlineEditorState {
            mode,
            opened_snapshot,
            draft,
            edit_seq,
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
        if !self.flush_pending_edits() {
            return None;
        }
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
                self.reset_task_list_scroll_cache();
                if self.is_projects_outline_visible() {
                    self.appear.mark_new(AppearEntity::Folder(folder.id));
                    self.pending_scroll_to_project_outline = Some(AppearEntity::Folder(folder.id));
                }
                self.reload_all_recording_error();
                Some(folder.id)
            }
            Err(err) => {
                self.handle_mutation_error(err);
                None
            }
        }
    }

    fn save_folder_title_draft(&mut self, folder_id: Uuid, new_title: String) -> DraftSaveOutcome {
        match self.storage.update_folder(
            folder_id,
            UpdateFolderInput {
                title: Some(new_title),
                parent_folder_id: None,
            },
        ) {
            Ok(_) => {
                self.reload_all_recording_error();
                DraftSaveOutcome::Saved
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.discard_deleted_folder_drafts(folder_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    DraftSaveOutcome::EntityDeleted
                } else {
                    DraftSaveOutcome::Failed
                }
            }
        }
    }

    /// Renames `folder_id` in SQLite and refreshes cached folders.
    pub fn rename_folder(&mut self, folder_id: Uuid, new_title: String) -> bool {
        if !self.flush_pending_edits_except(FlushSkip::FolderTitle(folder_id)) {
            return false;
        }
        self.save_folder_title_draft(folder_id, new_title) == DraftSaveOutcome::Saved
    }

    /// Moves `folder_id` up one slot among siblings sharing the same `parent_folder_id`.
    pub fn move_folder_up(&mut self, folder_id: Uuid) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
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
        if !self.flush_pending_edits() {
            return false;
        }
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
        if !self.flush_pending_edits() {
            return false;
        }
        match self.storage.soft_delete_folder(folder_id) {
            Ok(_) => {
                self.collapsed_folder_ids.remove(&folder_id);
                self.appear.remove(AppearEntity::Folder(folder_id));
                if self.selected_folder_id == Some(folder_id) {
                    self.selected_folder_id = None;
                }
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Creates a new project in SQLite (root or inside `folder_id`), expands its ancestors,
    /// selects the newly created project, and refreshes cached view data.
    pub fn create_project(&mut self, title: String, folder_id: Option<Uuid>) -> Option<Uuid> {
        if !self.flush_pending_edits() {
            return None;
        }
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
                self.reset_task_list_scroll_cache();
                if self.is_projects_outline_visible() {
                    self.appear.mark_new(AppearEntity::Project(project.id));
                    self.pending_scroll_to_project_outline =
                        Some(AppearEntity::Project(project.id));
                }
                self.reload_all_recording_error();
                Some(project.id)
            }
            Err(err) => {
                self.handle_mutation_error(err);
                None
            }
        }
    }

    fn save_project_title_draft(
        &mut self,
        project_id: Uuid,
        new_title: String,
    ) -> DraftSaveOutcome {
        match self.storage.update_project(
            project_id,
            UpdateProjectInput {
                title: Some(new_title),
                ..UpdateProjectInput::default()
            },
        ) {
            Ok(updated) => {
                self.mark_all_project_title_editors_saved(project_id, &updated.title);
                self.reload_all_recording_error();
                DraftSaveOutcome::Saved
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.discard_deleted_project_drafts(project_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    DraftSaveOutcome::EntityDeleted
                } else {
                    DraftSaveOutcome::Failed
                }
            }
        }
    }

    /// Renames `project_id` in SQLite and refreshes cached projects/tasks.
    pub fn rename_project(&mut self, project_id: Uuid, new_title: String) -> bool {
        if !self.flush_pending_edits_except(FlushSkip::ProjectTitle(project_id)) {
            return false;
        }
        self.save_project_title_draft(project_id, new_title) == DraftSaveOutcome::Saved
    }

    fn save_project_note_draft(&mut self, project_id: Uuid, note: String) -> DraftSaveOutcome {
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
            Ok(updated) => {
                let saved_note = updated.note.as_deref().unwrap_or_default();
                self.mark_all_project_note_editors_saved(project_id, saved_note);
                self.reload_current_view_recording_error();
                DraftSaveOutcome::Saved
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.discard_deleted_project_drafts(project_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    DraftSaveOutcome::EntityDeleted
                } else {
                    DraftSaveOutcome::Failed
                }
            }
        }
    }

    /// Updates `project_id`'s optional note text in SQLite (empty/whitespace clears the note).
    pub fn update_project_note(&mut self, project_id: Uuid, note: String) -> bool {
        if !self.flush_pending_edits_except(FlushSkip::ProjectNote(project_id)) {
            return false;
        }
        self.save_project_note_draft(project_id, note) == DraftSaveOutcome::Saved
    }

    /// Switches `project_id`'s lifecycle status (`Active | OnHold | Completed | Dropped`).
    pub fn set_project_status(&mut self, project_id: Uuid, status: ProjectStatus) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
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
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Toggles `project_id`'s own `flagged` boolean in SQLite and refreshes counts & inherited
    /// task flags immediately.
    pub fn toggle_project_flagged(&mut self, project_id: Uuid) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        let current = self
            .all_projects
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
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Switches `project_id`'s execution type (`Sequential | Parallel | SingleActions`).
    pub fn set_project_type(&mut self, project_id: Uuid, project_type: ProjectType) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        match self.storage.update_project(
            project_id,
            UpdateProjectInput {
                project_type: Some(project_type),
                ..UpdateProjectInput::default()
            },
        ) {
            Ok(_) => {
                self.reload_current_view_recording_error();
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Updates `project_id`'s `auto_complete` flag (`F-24`) in SQLite and refreshes caches.
    pub fn set_project_auto_complete(&mut self, project_id: Uuid, auto_complete: bool) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        match self.storage.update_project(
            project_id,
            UpdateProjectInput {
                auto_complete: Some(auto_complete),
                ..UpdateProjectInput::default()
            },
        ) {
            Ok(_) => {
                self.reload_current_view_recording_error();
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Moves `project_id` to `folder_id` (`None` = root) and expands any ancestor folders.
    pub fn assign_project_folder(&mut self, project_id: Uuid, folder_id: Option<Uuid>) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        match self.storage.update_project(
            project_id,
            UpdateProjectInput {
                folder_id: Some(folder_id),
                ..UpdateProjectInput::default()
            },
        ) {
            Ok(_) => {
                self.expand_folder_ancestors(folder_id);
                self.reload_current_view_recording_error();
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    fn save_project_defer_draft(
        &mut self,
        project_id: Uuid,
        defer_at: Option<FloatingLocalDateTime>,
    ) -> DraftSaveOutcome {
        match self.storage.update_project(
            project_id,
            UpdateProjectInput {
                defer_at: Some(defer_at),
                ..UpdateProjectInput::default()
            },
        ) {
            Ok(updated) => {
                self.inspector
                    .project_drafts
                    .mark_defer_saved(project_id, updated.defer_at.as_ref());
                self.reload_all_recording_error();
                DraftSaveOutcome::Saved
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.discard_deleted_project_drafts(project_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    DraftSaveOutcome::EntityDeleted
                } else {
                    DraftSaveOutcome::Failed
                }
            }
        }
    }

    /// Updates `project_id`'s project-level defer schedule and refreshes child task inheritance.
    pub fn set_project_defer_at(
        &mut self,
        project_id: Uuid,
        defer_at: Option<FloatingLocalDateTime>,
    ) -> bool {
        if !self.flush_pending_edits_except(FlushSkip::ProjectDefer(project_id)) {
            return false;
        }
        self.save_project_defer_draft(project_id, defer_at) == DraftSaveOutcome::Saved
    }

    fn save_project_due_draft(
        &mut self,
        project_id: Uuid,
        due_at: Option<FloatingLocalDateTime>,
    ) -> DraftSaveOutcome {
        match self.storage.update_project(
            project_id,
            UpdateProjectInput {
                due_at: Some(due_at),
                ..UpdateProjectInput::default()
            },
        ) {
            Ok(updated) => {
                self.inspector
                    .project_drafts
                    .mark_due_saved(project_id, updated.due_at.as_ref());
                self.reload_all_recording_error();
                DraftSaveOutcome::Saved
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.discard_deleted_project_drafts(project_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    DraftSaveOutcome::EntityDeleted
                } else {
                    DraftSaveOutcome::Failed
                }
            }
        }
    }

    /// Updates `project_id`'s project-level due schedule and refreshes child task inheritance.
    pub fn set_project_due_at(
        &mut self,
        project_id: Uuid,
        due_at: Option<FloatingLocalDateTime>,
    ) -> bool {
        if !self.flush_pending_edits_except(FlushSkip::ProjectDue(project_id)) {
            return false;
        }
        self.save_project_due_draft(project_id, due_at) == DraftSaveOutcome::Saved
    }

    /// Moves `project_id` up one slot among sibling projects sharing the same `folder_id`.
    pub fn move_project_up(&mut self, project_id: Uuid) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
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
        if !self.flush_pending_edits() {
            return false;
        }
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
        if !self.flush_pending_edits() {
            return false;
        }
        match self.storage.soft_delete_project(project_id) {
            Ok(_) => {
                self.appear.remove(AppearEntity::Project(project_id));
                if self.selected_project_id == Some(project_id) {
                    self.selected_project_id = None;
                    self.cancel_project_inline_editors();
                }
                self.reset_task_list_scroll_cache();
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Creates a new root or child tag in SQLite, handling duplicate-name validation cleanly
    /// via `last_error` without crashing.
    pub fn create_tag(&mut self, title: String, parent_tag_id: Option<Uuid>) -> Option<Uuid> {
        if !self.flush_pending_edits() {
            return None;
        }
        match self.storage.create_tag(CreateTagInput {
            title,
            parent_tag_id,
            ..CreateTagInput::default()
        }) {
            Ok(tag) => {
                self.expand_tag_ancestors(parent_tag_id);
                self.selected_tag_id = Some(tag.id);
                self.selected_task_id = None;
                self.reset_task_list_scroll_cache();
                if self.is_tags_outline_visible() {
                    self.appear.mark_new(AppearEntity::Tag(tag.id));
                    self.pending_scroll_to_tag_outline = Some(tag.id);
                }
                self.reload_all_recording_error();
                Some(tag.id)
            }
            Err(err) => {
                self.handle_mutation_error(err);
                None
            }
        }
    }

    fn save_tag_title_draft(&mut self, tag_id: Uuid, new_title: String) -> DraftSaveOutcome {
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
                DraftSaveOutcome::Saved
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.discard_deleted_tag_drafts(tag_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    DraftSaveOutcome::EntityDeleted
                } else {
                    DraftSaveOutcome::Failed
                }
            }
        }
    }

    /// Renames `tag_id` in SQLite, reporting duplicate-name validation errors gracefully.
    pub fn rename_tag(&mut self, tag_id: Uuid, new_title: String) -> bool {
        if !self.flush_pending_edits_except(FlushSkip::TagTitle(tag_id)) {
            return false;
        }
        self.save_tag_title_draft(tag_id, new_title) == DraftSaveOutcome::Saved
    }

    /// Toggles `tag_id`'s status between [`TagStatus::Active`] and [`TagStatus::OnHold`].
    pub fn toggle_tag_status(&mut self, tag_id: Uuid) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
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
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Moves `tag_id` up one slot among sibling tags sharing the same `parent_tag_id`.
    pub fn move_tag_up(&mut self, tag_id: Uuid) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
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
        if !self.flush_pending_edits() {
            return false;
        }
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
        if !self.flush_pending_edits() {
            return false;
        }
        match self.storage.soft_delete_tag(tag_id) {
            Ok(_) => {
                self.collapsed_tag_ids.remove(&tag_id);
                self.appear.remove(AppearEntity::Tag(tag_id));
                if self.selected_tag_id == Some(tag_id) {
                    self.selected_tag_id = None;
                }
                self.reset_task_list_scroll_cache();
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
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
    /// list cache, and selects the newly created task (or silently adds to Inbox in `F-01` Quick
    /// Entry mode when viewing another perspective).
    pub fn submit_quick_capture(&mut self) -> Option<Uuid> {
        if !self.flush_pending_edits() {
            return None;
        }
        let trimmed = self.quick_capture_draft.trim().to_string();
        if trimmed.is_empty() {
            return None;
        }
        let created = if self.inbox_quick_entry_mode {
            self.create_inbox_task_via_quick_entry(trimmed)
        } else {
            self.create_task_in_context(trimmed)
        };
        if created.is_some() {
            self.quick_capture_draft.clear();
            self.inbox_quick_entry_mode = false;
        }
        created
    }

    /// Creates a new task strictly in the current view context (using `quick_capture_draft` if
    /// non-empty, otherwise `"新建动作"`) and automatically selects it.
    ///
    /// Explicit `Ctrl+N` / `+ 新建动作` actions always exit Inbox Quick Entry mode and belong to
    /// the current perspective/project/tag context — never hijacked into Inbox.
    pub fn create_new_action(&mut self) -> Option<Uuid> {
        if !self.flush_pending_edits() {
            return None;
        }
        self.inbox_quick_entry_mode = false;
        let trimmed = self.quick_capture_draft.trim().to_string();
        let (title, used_draft) = if !trimmed.is_empty() {
            (trimmed, true)
        } else {
            (DEFAULT_NEW_ACTION_TITLE.to_string(), false)
        };
        let created = self.create_task_in_context(title);
        if created.is_some() && used_draft {
            self.quick_capture_draft.clear();
        }
        created
    }

    /// `F-01` Quick Entry capture: always creates an unassigned Inbox task (`project_id = None`,
    /// no view tags, unflagged) without switching away from the currently active view.
    fn create_inbox_task_via_quick_entry(&mut self, title: String) -> Option<Uuid> {
        let input = CreateTaskInput {
            title,
            ..CreateTaskInput::default()
        };
        match self.storage.create_task(input) {
            Ok(task) => {
                let id = task.id;
                let viewing_inbox = self.active_view == BuiltInView::Inbox && !self.is_searching();
                if viewing_inbox {
                    self.selected_task_id = Some(id);
                    self.inspector.inspect_project_override = false;
                    self.appear.mark_new(AppearEntity::Task(id));
                    self.pending_scroll_to_task = Some(id);
                }
                self.reload_all_recording_error();
                if viewing_inbox && self.tasks.iter().any(|item| item.task.id == id) {
                    self.selected_task_id = Some(id);
                }
                Some(id)
            }
            Err(err) => {
                self.handle_mutation_error(err);
                None
            }
        }
    }

    fn create_task_in_context(&mut self, title: String) -> Option<Uuid> {
        if !self.flush_pending_edits() {
            return None;
        }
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
                BuiltInView::Forecast => {
                    let target_date = self.forecast_model.quick_add_target_date();
                    if let Ok(due) = normalize_due_at(&target_date.format("%Y-%m-%d").to_string()) {
                        input.due_at = Some(due);
                    }
                }
                BuiltInView::Review => {
                    if let Some(pid) = self.selected_review_project_id {
                        input.project_id = Some(pid);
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
                self.inspector.inspect_project_override = false;
                self.reload_all_recording_error();
                if self.tasks.iter().any(|item| item.task.id == id) {
                    self.selected_task_id = Some(id);
                    self.appear.mark_new(AppearEntity::Task(id));
                    self.pending_scroll_to_task = Some(id);
                }
                Some(id)
            }
            Err(err) => {
                self.handle_mutation_error(err);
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
            self.appear.clear();
        }
    }

    fn save_task_title_draft(&mut self, task_id: Uuid, new_title: String) -> DraftSaveOutcome {
        match self.storage.update_task(
            task_id,
            UpdateTaskInput {
                title: Some(new_title),
                ..UpdateTaskInput::default()
            },
        ) {
            Ok(updated) => {
                self.inspector
                    .task_drafts
                    .mark_title_saved(task_id, &updated.title);
                self.reload_all_recording_error();
                DraftSaveOutcome::Saved
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.discard_deleted_task_drafts(task_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    DraftSaveOutcome::EntityDeleted
                } else {
                    DraftSaveOutcome::Failed
                }
            }
        }
    }

    /// Updates `task_id`'s title in SQLite and refreshes caches.
    pub fn update_task_title(&mut self, task_id: Uuid, new_title: String) -> bool {
        if !self.flush_pending_edits_except(FlushSkip::TaskTitle(task_id)) {
            return false;
        }
        self.save_task_title_draft(task_id, new_title) == DraftSaveOutcome::Saved
    }

    fn sync_specialized_view_selection(&mut self, reveal_task_id: Option<Uuid>) {
        if self.active_view == BuiltInView::Forecast {
            if let Some(tid) = reveal_task_id {
                if self.forecast_model.select_and_reveal_task(tid) {
                    self.forecast_filter = self.forecast_model.filter;
                    self.forecast_show_deferred = self.forecast_model.show_deferred;
                    self.selected_task_id = Some(tid);
                    self.forecast_model.selected_task_id = Some(tid);
                } else {
                    self.selected_task_id = None;
                    self.forecast_model.selected_task_id = None;
                }
            } else {
                if let Some(tid) = self.selected_task_id
                    && !self.forecast_model.contains_task(tid)
                {
                    self.selected_task_id = None;
                }
                self.forecast_model.selected_task_id = self.selected_task_id;
            }
        } else if self.active_view == BuiltInView::Review {
            self.review_model.selected_task_id = self.selected_task_id;
        }
    }

    /// Sets `task_id`'s lifecycle status (`Active | Completed | Dropped`) in SQLite,
    /// spawns the next occurrence for repeating tasks (`F-42`/`F-43`), handles project
    /// auto-completion (`F-24`), and immediately synchronizes workspace counts and visible task rows.
    pub fn set_task_status(&mut self, task_id: Uuid, status: TaskLifecycleStatus) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        let current_idx = self.tasks.iter().position(|item| item.task.id == task_id);
        let was_selected = self.selected_task_id == Some(task_id);
        let now_local = self.now_local();
        match self.storage.set_task_status_at(task_id, status, now_local) {
            Ok(outcome) => {
                let spawned_id = outcome.spawned_next_task.as_ref().map(|d| d.task.id);
                self.reload_all_recording_error();
                if let Some(next_id) = spawned_id
                    && self.tasks.iter().any(|item| item.task.id == next_id)
                {
                    self.appear.mark_new(AppearEntity::Task(next_id));
                    self.pending_scroll_to_task = Some(next_id);
                    if was_selected {
                        self.selected_task_id = Some(next_id);
                        self.inspector.inspect_project_override = false;
                        self.sync_specialized_view_selection(Some(next_id));
                    } else {
                        self.sync_specialized_view_selection(None);
                    }
                } else {
                    if was_selected && self.selected_task_id.is_none() {
                        self.select_neighbor_at(current_idx);
                    }
                    self.sync_specialized_view_selection(None);
                }
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Switches `task_id`'s action-group child ordering mode (`Parallel | Sequential`, `F-12`).
    pub fn set_task_order_mode(&mut self, task_id: Uuid, order_mode: OrderMode) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        match self.storage.update_task(
            task_id,
            UpdateTaskInput {
                order_mode: Some(order_mode),
                ..UpdateTaskInput::default()
            },
        ) {
            Ok(_) => {
                self.reload_current_view_recording_error();
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Creates a new subtask beneath `parent_task_id`, triggers smooth `AppearTracker` entrance
    /// animation when visible, and selects the newly created subtask (`F-12`).
    pub fn add_subtask(&mut self, parent_task_id: Uuid, title: Option<String>) -> Option<Uuid> {
        if !self.flush_pending_edits() {
            return None;
        }
        let resolved_title = title
            .map(|t| t.trim().to_string())
            .filter(|t| !t.is_empty())
            .unwrap_or_else(|| "新建子动作".to_string());
        let mut input = CreateTaskInput {
            title: resolved_title,
            parent_task_id: Some(parent_task_id),
            ..CreateTaskInput::default()
        };
        if !self.is_searching()
            && self.active_view == BuiltInView::Tags
            && let Some(tid) = self.selected_tag_id
        {
            input.tag_ids.push(tid);
        }
        match self.storage.create_task(input) {
            Ok(subtask) => {
                let id = subtask.id;
                self.selected_task_id = Some(id);
                self.inspector.inspect_project_override = false;
                self.reload_all_recording_error();
                if self.tasks.iter().any(|item| item.task.id == id) {
                    self.selected_task_id = Some(id);
                    self.appear.mark_new(AppearEntity::Task(id));
                    self.pending_scroll_to_task = Some(id);
                }
                Some(id)
            }
            Err(err) => {
                self.handle_mutation_error(err);
                None
            }
        }
    }

    /// Indents `task_id` beneath its immediately preceding visible sibling under the active view
    /// filter (`F-12`).
    pub fn indent_task(&mut self, task_id: Uuid) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        let now_local = self.now_local();
        match self
            .storage
            .indent_task_with_filter(task_id, self.view_filter, now_local)
        {
            Ok(_) => {
                self.reload_all_recording_error();
                if self.tasks.iter().any(|item| item.task.id == task_id) {
                    self.selected_task_id = Some(task_id);
                    self.pending_scroll_to_task = Some(task_id);
                }
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Outdents (promotes) `task_id` one level up among its former parent's siblings (`F-12`).
    pub fn outdent_task(&mut self, task_id: Uuid) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        match self.storage.outdent_task(task_id) {
            Ok(_) => {
                self.reload_all_recording_error();
                if self.tasks.iter().any(|item| item.task.id == task_id) {
                    self.selected_task_id = Some(task_id);
                    self.pending_scroll_to_task = Some(task_id);
                }
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    fn save_task_repeat_draft(
        &mut self,
        task_id: Uuid,
        repeat_rule: Option<RepeatRule>,
    ) -> DraftSaveOutcome {
        match self.storage.update_task(
            task_id,
            UpdateTaskInput {
                repeat_rule: Some(repeat_rule),
                ..UpdateTaskInput::default()
            },
        ) {
            Ok(updated) => {
                self.inspector.task_drafts.mark_repeat_saved(&updated);
                self.reload_current_view_recording_error();
                DraftSaveOutcome::Saved
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.discard_deleted_task_drafts(task_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    DraftSaveOutcome::EntityDeleted
                } else {
                    DraftSaveOutcome::Failed
                }
            }
        }
    }

    /// Updates `task_id`'s repeat rule (`None` clears repeating) and refreshes caches.
    pub fn set_task_repeat_rule(&mut self, task_id: Uuid, repeat_rule: Option<RepeatRule>) -> bool {
        if !self.flush_pending_edits_except(FlushSkip::TaskRepeat(task_id)) {
            return false;
        }
        self.save_task_repeat_draft(task_id, repeat_rule) == DraftSaveOutcome::Saved
    }

    /// Skips the current occurrence of repeating `task_id` (marking it `Dropped` and spawning
    /// the next occurrence atomically), registering the new occurrence for smooth `AppearTracker`
    /// entrance animation and selecting it when visible.
    pub fn skip_task_repeat_occurrence(&mut self, task_id: Uuid) -> Option<Uuid> {
        if !self.flush_pending_edits() {
            return None;
        }
        let current_idx = self.tasks.iter().position(|item| item.task.id == task_id);
        let was_selected = self.selected_task_id == Some(task_id);
        let now_local = self.now_local();
        match self
            .storage
            .skip_repeating_occurrence_at(task_id, now_local)
        {
            Ok(outcome) => {
                let spawned_id = outcome.spawned_next_task.as_ref().map(|d| d.task.id);
                self.reload_all_recording_error();
                if let Some(next_id) = spawned_id
                    && self.tasks.iter().any(|item| item.task.id == next_id)
                {
                    self.selected_task_id = Some(next_id);
                    self.inspector.inspect_project_override = false;
                    self.appear.mark_new(AppearEntity::Task(next_id));
                    self.pending_scroll_to_task = Some(next_id);
                    self.sync_specialized_view_selection(Some(next_id));
                } else {
                    if was_selected && self.selected_task_id.is_none() {
                        self.select_neighbor_at(current_idx);
                    }
                    self.sync_specialized_view_selection(None);
                }
                spawned_id
            }
            Err(err) => {
                self.handle_mutation_error(err);
                None
            }
        }
    }

    /// Assigns `task_id` to `project_id` (`None` moves it back to Inbox) and immediately refreshes
    /// Inbox/Project counts and cached task rows.
    pub fn assign_task_project(&mut self, task_id: Uuid, project_id: Option<Uuid>) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        let current_idx = self.tasks.iter().position(|item| item.task.id == task_id);
        let was_selected = self.selected_task_id == Some(task_id);
        match self.storage.update_task(
            task_id,
            UpdateTaskInput {
                project_id: Some(project_id),
                ..UpdateTaskInput::default()
            },
        ) {
            Ok(_) => {
                self.reload_all_recording_error();
                if was_selected && self.selected_task_id.is_none() {
                    self.select_neighbor_at(current_idx);
                }
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Minimally relaxes `self.view_filter` when `task_id` would otherwise be hidden under the
    /// active filter (e.g. a future-deferred overdue task jumped to from a due banner while
    /// viewing `AvailableOnly` or `NextOnly`, or a closed task/project while viewing `Remaining`).
    fn relax_view_filter_for_task(&mut self, task_id: Uuid, now_local: NaiveDateTime) {
        let Some(detail) = self
            .storage
            .get_task_detail_at(task_id, now_local)
            .ok()
            .flatten()
        else {
            return;
        };
        let project_is_closed = detail.task.project_id.is_some_and(|pid| {
            self.all_projects
                .iter()
                .find(|s| s.project.id == pid)
                .is_some_and(|s| s.project.status.is_closed())
        });
        let is_effectively_closed = detail.task.lifecycle_status().is_closed()
            || matches!(
                detail.availability,
                TaskAvailability::Completed | TaskAvailability::Dropped
            );
        let visible_now = !project_is_closed
            && self.view_filter.matches(
                detail.availability,
                detail.is_next_action,
                is_effectively_closed,
            );
        if visible_now {
            return;
        }
        self.view_filter = if project_is_closed || is_effectively_closed {
            TaskViewFilter::All
        } else {
            TaskViewFilter::Remaining
        };
        self.display_options.sync_from(
            ViewAvailabilityFilter::from_core(self.view_filter),
            self.due_soon_days,
        );
    }

    /// Navigates to the `Projects` view, expands ancestor folders, selects `project_id`, and
    /// focuses `task_id`.
    pub fn jump_to_task_project(&mut self, project_id: Uuid, task_id: Uuid) {
        if !self.flush_pending_edits() {
            return;
        }
        self.clear_search_buffers();
        self.inbox_quick_entry_mode = false;
        self.cancel_all_inline_editors();

        let now_local = self.now_local();
        self.relax_view_filter_for_task(task_id, now_local);

        if let Some(folder_id) = self
            .all_projects
            .iter()
            .find(|s| s.project.id == project_id)
            .and_then(|s| s.project.folder_id)
        {
            self.expand_folder_ancestors(Some(folder_id));
        }

        self.push_view_history(BuiltInView::Projects);
        self.appear.clear();
        self.reset_task_list_scroll_cache();
        self.selected_folder_id = None;
        self.selected_project_id = Some(project_id);
        self.selected_task_id = Some(task_id);
        self.pending_scroll_to_task = Some(task_id);
        self.pending_scroll_to_project_outline = Some(AppearEntity::Project(project_id));
        self.inspector.inspect_project_override = false;
        self.reload_current_view_recording_error();
    }

    /// Creates a new task due on `date` (used by the Forecast view `+ 新建当日截止` button) with
    /// an entrance animation and focuses the inspector title editor.
    pub fn create_task_due_on(&mut self, date: NaiveDate) -> Option<Uuid> {
        if !self.flush_pending_edits() {
            return None;
        }
        let due_at = match normalize_due_at(&date.format("%Y-%m-%d").to_string()) {
            Ok(dt) => dt,
            Err(err) => {
                self.handle_mutation_error(err);
                return None;
            }
        };
        match self.storage.create_task(CreateTaskInput {
            title: DEFAULT_NEW_ACTION_TITLE.to_string(),
            due_at: Some(due_at),
            ..CreateTaskInput::default()
        }) {
            Ok(task) => {
                let id = task.id;
                if matches!(
                    self.forecast_filter,
                    ForecastFilterSelection::PastOverdue | ForecastFilterSelection::Future
                ) {
                    self.forecast_filter = ForecastFilterSelection::Day(date);
                }
                self.selected_task_id = Some(id);
                self.show_inspector = true;
                self.inspector.inspect_project_override = false;
                self.inspector.focus_request = Some(InspectorFocusRequest::Title);
                self.appear.mark_new(AppearEntity::Task(id));
                self.reload_all_recording_error();
                self.selected_task_id = Some(id);
                self.forecast_model.selected_task_id = Some(id);
                Some(id)
            }
            Err(err) => {
                self.handle_mutation_error(err);
                None
            }
        }
    }

    /// Creates a new next action directly inside `project_id` from the Review workbench (`F-52`),
    /// placing it ahead of any deferred/blocked siblings in sequential projects so it immediately
    /// becomes an executable next action, triggering the 220ms `AppearTracker` entrance animation,
    /// and clearing the zero-next-action health warning.
    pub fn create_next_action_in_project(
        &mut self,
        project_id: Uuid,
        title: String,
    ) -> Option<Uuid> {
        if !self.flush_pending_edits() {
            return None;
        }
        let now_local = self.now_local();
        match self
            .storage
            .create_project_next_action_at(project_id, &title, now_local)
        {
            Ok(view) => {
                let id = view.task.id;
                self.selected_task_id = Some(id);
                self.inspector.inspect_project_override = false;
                self.appear.mark_new(AppearEntity::Task(id));
                self.reload_all_recording_error();
                self.selected_task_id = Some(id);
                self.review_model.selected_task_id = Some(id);
                Some(id)
            }
            Err(err) => {
                self.handle_mutation_error(err);
                None
            }
        }
    }

    /// Updates a project's periodic review cadence (`review_interval_days`) in SQLite and reloads
    /// workspace counts and cached views.
    pub fn set_project_review_interval(
        &mut self,
        project_id: Uuid,
        review_interval_days: Option<u32>,
    ) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        match self.storage.update_project(
            project_id,
            UpdateProjectInput {
                review_interval_days: Some(review_interval_days),
                ..UpdateProjectInput::default()
            },
        ) {
            Ok(_) => {
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Marks `project_id` as reviewed now (`Storage::mark_project_reviewed_at`), advances the
    /// Review view selection to the next due project in queue, and refreshes workspace badges.
    pub fn mark_project_reviewed(&mut self, project_id: Uuid) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        let next_due = if self.active_view == BuiltInView::Review {
            self.review_model.next_due_project_after(project_id)
        } else {
            None
        };
        match self
            .storage
            .mark_project_reviewed_at(project_id, UtcTimestamp::now())
        {
            Ok(_) => {
                if self.active_view == BuiltInView::Review {
                    self.selected_review_project_id = next_due;
                    self.selected_task_id = None;
                    self.inspector.inspect_project_override = false;
                }
                self.reload_all_recording_error();
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Navigates from Global Search directly to `Projects` view and selects `project_id`.
    pub fn jump_to_project(&mut self, project_id: Uuid) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        self.clear_search_buffers();
        self.inbox_quick_entry_mode = false;
        self.cancel_all_inline_editors();

        let project_is_closed = self
            .all_projects
            .iter()
            .find(|s| s.project.id == project_id)
            .is_some_and(|s| s.project.status.is_closed());
        if project_is_closed && self.view_filter != TaskViewFilter::All {
            self.view_filter = TaskViewFilter::All;
        }
        if let Some(folder_id) = self
            .all_projects
            .iter()
            .find(|s| s.project.id == project_id)
            .and_then(|s| s.project.folder_id)
        {
            self.expand_folder_ancestors(Some(folder_id));
        }

        self.push_view_history(BuiltInView::Projects);
        self.appear.clear();
        self.reset_task_list_scroll_cache();
        self.selected_folder_id = None;
        self.selected_project_id = Some(project_id);
        self.selected_task_id = None;
        self.pending_scroll_to_project_outline = Some(AppearEntity::Project(project_id));
        self.inspector.inspect_project_override = false;
        self.reload_current_view_recording_error();
        true
    }

    /// Navigates from Global Search directly to `Tags` view and selects `tag_id`.
    pub fn jump_to_tag(&mut self, tag_id: Uuid) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        self.clear_search_buffers();
        self.inbox_quick_entry_mode = false;
        self.cancel_all_inline_editors();
        self.expand_tag_ancestors(Some(tag_id));
        self.push_view_history(BuiltInView::Tags);
        self.appear.clear();
        self.reset_task_list_scroll_cache();
        self.selected_tag_id = Some(tag_id);
        self.selected_task_id = None;
        self.pending_scroll_to_tag_outline = Some(tag_id);
        self.inspector.inspect_project_override = false;
        self.reload_current_view_recording_error();
        true
    }

    /// Navigates directly to a task's owning project (or Inbox when unassigned), minimally
    /// relaxing the active view filter if hidden, selects it, expands the inspector, and scrolls
    /// it into view.
    pub fn jump_to_task_context(&mut self, task_id: Uuid) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        let now_local = self.now_local();
        let Some(detail) = self
            .storage
            .get_task_detail_at(task_id, now_local)
            .ok()
            .flatten()
        else {
            return false;
        };

        self.show_inspector = true;
        if let Some(project_id) = detail.task.project_id {
            self.jump_to_task_project(project_id, task_id);
            return true;
        }

        // Unassigned task -> navigate to Inbox and select it.
        self.clear_search_buffers();
        self.inbox_quick_entry_mode = false;
        self.cancel_all_inline_editors();
        self.relax_view_filter_for_task(task_id, now_local);
        self.push_view_history(BuiltInView::Inbox);
        self.appear.clear();
        self.reset_task_list_scroll_cache();
        self.selected_task_id = Some(task_id);
        self.pending_scroll_to_task = Some(task_id);
        self.inspector.inspect_project_override = false;
        self.reload_current_view_recording_error();
        true
    }

    fn due_notification_to_toast(n: DueNotification, reference_year: i32) -> ActiveDueToast {
        let kind = match n.kind {
            DueNotificationKind::DueOrOverdue => DueAlertKind::Overdue,
            DueNotificationKind::DueSoon => DueAlertKind::DueSoon,
        };
        let due_label = format_compact_schedule(&n.effective_due_at, "23:59", reference_year);
        let due_key = n.effective_due_at.as_str().to_string();
        ActiveDueToast {
            task_id: n.task_id,
            title: n.task_title,
            project_name: n.project_title,
            kind,
            due_label,
            due_key,
        }
    }

    fn due_notifications_to_reconcile_tuples(
        candidates: &[DueNotification],
    ) -> Vec<(Uuid, DueAlertKind, String, DateTime<Utc>)> {
        candidates
            .iter()
            .map(|n| {
                let kind = match n.kind {
                    DueNotificationKind::DueOrOverdue => DueAlertKind::Overdue,
                    DueNotificationKind::DueSoon => DueAlertKind::DueSoon,
                };
                (
                    n.task_id,
                    kind,
                    n.task_title.clone(),
                    n.effective_due_at.to_naive().and_utc(),
                )
            })
            .collect()
    }

    /// Handles a user action emitted by the non-blocking due notification banner (`F-60`),
    /// persisting snooze deadlines into SQLite so snoozed alerts re-surface cleanly on expiry.
    pub fn handle_notification_action(
        &mut self,
        action: NotificationUiAction,
        now_local: NaiveDateTime,
    ) {
        match action {
            NotificationUiAction::InspectTask(task_id) => {
                let _ = self.jump_to_task_context(task_id);
            }
            NotificationUiAction::Snooze(task_id) => {
                self.due_scheduler.snooze(task_id, now_local);
                if let Some(until) = self.due_scheduler.snoozed_until_for(task_id) {
                    let _ = self
                        .storage
                        .snooze_due_notification(task_id, until.naive_utc());
                }
            }
            NotificationUiAction::SnoozeAll => {
                let ids: Vec<Uuid> = self
                    .due_scheduler
                    .active_toasts()
                    .iter()
                    .map(|t| t.task_id)
                    .collect();
                self.due_scheduler.snooze_all(now_local);
                for task_id in ids {
                    if let Some(until) = self.due_scheduler.snoozed_until_for(task_id) {
                        let _ = self
                            .storage
                            .snooze_due_notification(task_id, until.naive_utc());
                    }
                }
            }
            other => {
                self.due_scheduler.apply_action(other, now_local);
            }
        }
    }

    fn poll_due_notifications_internal(
        &mut self,
        now_monotonic: Instant,
        now_local: NaiveDateTime,
    ) -> DuePollOutcome {
        if !self.due_scheduler.should_poll_at(now_monotonic, now_local) {
            return DuePollOutcome::default();
        }

        let existing_active: Vec<ActiveDueToast> = self.due_scheduler.active_toasts().to_vec();
        let storage = &mut self.storage;
        let sqlite_io_count = &mut self.sqlite_io_count;
        let desktop_notifier = &self.desktop_notifier;
        let due_soon_days = self.due_soon_days;
        let reference_year = now_local.year();
        let mut valid_snapshot: Option<Vec<DueNotification>> = None;

        let outcome = self.due_scheduler.poll_if_due_with_authoritative_new(
            now_monotonic,
            now_local,
            Some(desktop_notifier),
            || {
                *sqlite_io_count += 1;
                // Single-SQL authoritative snapshot of all currently valid active due/due-soon
                // tasks (eliminating N+1 `get_task` loops even with 5,000+ active banners).
                let valid_all = if existing_active.is_empty() {
                    Vec::new()
                } else {
                    storage
                        .list_active_due_candidates_at(now_local, due_soon_days)
                        .unwrap_or_default()
                };
                let newly = storage
                    .poll_due_notifications(now_local)
                    .unwrap_or_default();
                let mut candidates: Vec<ActiveDueToast> = newly
                    .into_iter()
                    .map(|n| Self::due_notification_to_toast(n, reference_year))
                    .collect();
                let newly_ids: HashSet<Uuid> = candidates.iter().map(|c| c.task_id).collect();

                if !existing_active.is_empty() {
                    let valid_by_id: HashMap<Uuid, &DueNotification> =
                        valid_all.iter().map(|n| (n.task_id, n)).collect();
                    for toast in existing_active {
                        if newly_ids.contains(&toast.task_id) {
                            continue;
                        }
                        if let Some(valid) = valid_by_id.get(&toast.task_id) {
                            candidates.push(Self::due_notification_to_toast(
                                (*valid).clone(),
                                reference_year,
                            ));
                        }
                    }
                    valid_snapshot = Some(valid_all);
                }
                (candidates, newly_ids)
            },
        );

        if let Some(valid_all) = valid_snapshot {
            let tuples = Self::due_notifications_to_reconcile_tuples(&valid_all);
            self.due_scheduler.reconcile_with_valid_candidates(&tuples);
        }

        outcome
    }

    /// Runs `O(1)` wall-clock checks at the start of every frame (zero SQL on steady-state
    /// frames) and automatically refreshes views, counts, and due notifications whenever:
    /// - The local calendar date crossed midnight;
    /// - An intra-day temporal boundary (`defer_at`, `due_at`, `due_soon`, or review cadence) was
    ///   reached; or
    /// - The due notification scheduler became eligible (dirty, 30s interval, new calendar minute,
    ///   or snooze expiry).
    ///
    /// Returns `true` when cached UI data or banners changed on this frame.
    fn maybe_refresh_temporal_and_due_on_frame(
        &mut self,
        now_local: NaiveDateTime,
        now_utc: DateTime<Utc>,
    ) -> bool {
        let prev_task_len = self.tasks.len();
        let prev_banner_len = self.due_scheduler.active_count();

        let date_rolled = self
            .last_loaded_local_date
            .is_some_and(|prev| prev != now_local.date());
        let boundary_crossed = self
            .next_temporal_boundary_at
            .is_some_and(|ts| now_utc >= ts);

        if date_rolled || boundary_crossed {
            self.reload_all_at_recording_error(now_local, now_utc);
            let _ = self.due_scheduler.take_daily_refresh_flag();
            return prev_task_len != self.tasks.len()
                || prev_banner_len != self.due_scheduler.active_count()
                || date_rolled
                || boundary_crossed;
        }

        let now_monotonic = Instant::now();
        if !self.due_scheduler.should_poll_at(now_monotonic, now_local) {
            return false;
        }
        let outcome = self.poll_due_notifications_internal(now_monotonic, now_local);
        if outcome.date_changed || self.due_scheduler.take_daily_refresh_flag() {
            self.reload_all_at_recording_error(now_local, now_utc);
            return true;
        }
        prev_banner_len != self.due_scheduler.active_count() || outcome.newly_triggered > 0
    }

    fn save_task_pending_tag_attach(&mut self, task_id: Uuid, tag_id: Uuid) -> DraftSaveOutcome {
        match self.storage.add_task_tag(task_id, tag_id) {
            Ok(_) => {
                self.inspector
                    .task_drafts
                    .remove_pending_attach_tag(task_id, tag_id);
                self.reload_all_recording_error();
                DraftSaveOutcome::Saved
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.inspector
                        .task_drafts
                        .remove_pending_attach_tag(task_id, tag_id);
                    if self.storage.get_task(task_id).ok().flatten().is_none() {
                        self.discard_deleted_task_drafts(task_id);
                    }
                } else {
                    self.inspector
                        .task_drafts
                        .record_pending_attach_tag(task_id, tag_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    DraftSaveOutcome::EntityDeleted
                } else {
                    DraftSaveOutcome::Failed
                }
            }
        }
    }

    /// Attaches an existing active tag to `task_id` and refreshes counts and hydrated tasks.
    pub fn add_task_tag(&mut self, task_id: Uuid, tag_id: Uuid) -> bool {
        if !self.flush_pending_edits_except(FlushSkip::TaskPendingTagAttach(task_id, tag_id)) {
            self.inspector
                .task_drafts
                .record_pending_attach_tag(task_id, tag_id);
            return false;
        }
        matches!(
            self.save_task_pending_tag_attach(task_id, tag_id),
            DraftSaveOutcome::Saved
        )
    }

    /// Removes an attached tag from `task_id` (soft-deleting the `task_tags` link) and refreshes
    /// counts and hydrated tasks.
    pub fn remove_task_tag(&mut self, task_id: Uuid, tag_id: Uuid) -> bool {
        self.inspector
            .task_drafts
            .remove_pending_attach_tag(task_id, tag_id);
        if !self.flush_pending_edits() {
            return false;
        }
        let current_idx = self.tasks.iter().position(|item| item.task.id == task_id);
        let was_selected = self.selected_task_id == Some(task_id);
        match self.storage.remove_task_tag(task_id, tag_id) {
            Ok(_) => {
                self.reload_all_recording_error();
                if was_selected && self.selected_task_id.is_none() {
                    self.select_neighbor_at(current_idx);
                }
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    fn save_task_pending_tag_draft(
        &mut self,
        task_id: Uuid,
        title: String,
    ) -> (DraftSaveOutcome, Option<Uuid>) {
        let trimmed = title.trim().to_string();
        if trimmed.is_empty() {
            if self.inspector.task_drafts.task_id == Some(task_id) {
                self.inspector.task_drafts.pending_tag_attach = None;
            }
            return (DraftSaveOutcome::Failed, None);
        }
        let known_ids: HashSet<Uuid> = self.tags.iter().map(|s| s.tag.id).collect();
        match self
            .storage
            .ensure_and_attach_tag_to_task(task_id, &trimmed, None)
        {
            Ok(tag) => {
                self.inspector.task_drafts.mark_pending_tag_saved(task_id);
                if !known_ids.contains(&tag.id) && self.is_tags_outline_visible() {
                    self.appear.mark_new(AppearEntity::Tag(tag.id));
                    self.pending_scroll_to_tag_outline = Some(tag.id);
                }
                self.reload_all_recording_error();
                (DraftSaveOutcome::Saved, Some(tag.id))
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.discard_deleted_task_drafts(task_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    (DraftSaveOutcome::EntityDeleted, None)
                } else {
                    (DraftSaveOutcome::Failed, None)
                }
            }
        }
    }

    /// Atomically finds an existing active tag with `title` (or creates a new root tag if absent
    /// in SQLite) and attaches it to `task_id` inside a single SQLite transaction, avoiding
    /// cross-connection stale-cache and duplicate-name races.
    pub fn create_and_attach_tag(&mut self, task_id: Uuid, title: String) -> Option<Uuid> {
        if !self.flush_pending_edits_except(FlushSkip::TaskPendingTag(task_id)) {
            return None;
        }
        self.save_task_pending_tag_draft(task_id, title).1
    }

    fn save_task_defer_draft(
        &mut self,
        task_id: Uuid,
        defer_at: Option<FloatingLocalDateTime>,
    ) -> DraftSaveOutcome {
        match self.storage.update_task(
            task_id,
            UpdateTaskInput {
                defer_at: Some(defer_at),
                ..UpdateTaskInput::default()
            },
        ) {
            Ok(updated) => {
                self.inspector
                    .task_drafts
                    .mark_defer_saved(task_id, updated.defer_at.as_ref());
                self.reload_all_recording_error();
                DraftSaveOutcome::Saved
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.discard_deleted_task_drafts(task_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    DraftSaveOutcome::EntityDeleted
                } else {
                    DraftSaveOutcome::Failed
                }
            }
        }
    }

    /// Updates `task_id`'s own defer date/time (`None` clears it) and refreshes caches.
    pub fn set_task_defer_at(
        &mut self,
        task_id: Uuid,
        defer_at: Option<FloatingLocalDateTime>,
    ) -> bool {
        if !self.flush_pending_edits_except(FlushSkip::TaskDefer(task_id)) {
            return false;
        }
        self.save_task_defer_draft(task_id, defer_at) == DraftSaveOutcome::Saved
    }

    fn save_task_due_draft(
        &mut self,
        task_id: Uuid,
        due_at: Option<FloatingLocalDateTime>,
    ) -> DraftSaveOutcome {
        match self.storage.update_task(
            task_id,
            UpdateTaskInput {
                due_at: Some(due_at),
                ..UpdateTaskInput::default()
            },
        ) {
            Ok(updated) => {
                self.inspector
                    .task_drafts
                    .mark_due_saved(task_id, updated.due_at.as_ref());
                self.reload_all_recording_error();
                DraftSaveOutcome::Saved
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.discard_deleted_task_drafts(task_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    DraftSaveOutcome::EntityDeleted
                } else {
                    DraftSaveOutcome::Failed
                }
            }
        }
    }

    /// Updates `task_id`'s own due date/time (`None` clears it) and refreshes caches.
    pub fn set_task_due_at(
        &mut self,
        task_id: Uuid,
        due_at: Option<FloatingLocalDateTime>,
    ) -> bool {
        if !self.flush_pending_edits_except(FlushSkip::TaskDue(task_id)) {
            return false;
        }
        self.save_task_due_draft(task_id, due_at) == DraftSaveOutcome::Saved
    }

    fn save_task_estimate_draft(
        &mut self,
        task_id: Uuid,
        minutes: Option<u32>,
    ) -> DraftSaveOutcome {
        match self.storage.update_task(
            task_id,
            UpdateTaskInput {
                estimated_minutes: Some(minutes),
                ..UpdateTaskInput::default()
            },
        ) {
            Ok(updated) => {
                self.inspector
                    .task_drafts
                    .mark_estimate_saved(task_id, updated.estimated_minutes);
                self.reload_current_view_recording_error();
                DraftSaveOutcome::Saved
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.discard_deleted_task_drafts(task_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    DraftSaveOutcome::EntityDeleted
                } else {
                    DraftSaveOutcome::Failed
                }
            }
        }
    }

    /// Updates `task_id`'s estimated duration in minutes (`None` clears it) and refreshes caches.
    pub fn set_task_estimated_minutes(&mut self, task_id: Uuid, minutes: Option<u32>) -> bool {
        if !self.flush_pending_edits_except(FlushSkip::TaskEstimate(task_id)) {
            return false;
        }
        self.save_task_estimate_draft(task_id, minutes) == DraftSaveOutcome::Saved
    }

    fn save_task_note_draft(&mut self, task_id: Uuid, note: String) -> DraftSaveOutcome {
        let normalized = if note.trim().is_empty() {
            None
        } else {
            Some(note)
        };
        match self.storage.update_task(
            task_id,
            UpdateTaskInput {
                note: Some(normalized),
                ..UpdateTaskInput::default()
            },
        ) {
            Ok(updated) => {
                let saved_note = updated.note.as_deref().unwrap_or_default();
                self.inspector
                    .task_drafts
                    .mark_note_saved(task_id, saved_note);
                self.reload_current_view_recording_error();
                DraftSaveOutcome::Saved
            }
            Err(err) => {
                let is_not_found = matches!(err, CoreError::NotFound(_));
                if is_not_found {
                    self.discard_deleted_task_drafts(task_id);
                }
                self.handle_mutation_error(err);
                if is_not_found {
                    DraftSaveOutcome::EntityDeleted
                } else {
                    DraftSaveOutcome::Failed
                }
            }
        }
    }

    /// Updates `task_id`'s multiline note (`empty/whitespace` clears it in SQLite) and refreshes
    /// caches so the main stage blue card preview updates immediately.
    pub fn update_task_note(&mut self, task_id: Uuid, note: String) -> bool {
        if !self.flush_pending_edits_except(FlushSkip::TaskNote(task_id)) {
            return false;
        }
        self.save_task_note_draft(task_id, note) == DraftSaveOutcome::Saved
    }

    /// Ensures that if multiple editors target the same project's title or note, the editor with
    /// the highest `edit_seq` propagates its draft to all siblings before flushing.
    fn reconcile_competing_project_drafts_by_edit_seq(&mut self) {
        let mut title_pids: Vec<Uuid> = Vec::new();
        if let Some(pid) = self.inspector.project_drafts.project_id {
            title_pids.push(pid);
        }
        if let Some(pid) = self.editing_project_title
            && !title_pids.contains(&pid)
        {
            title_pids.push(pid);
        }
        if let Some(editor) = &self.outline_editor
            && let OutlineEditorMode::RenameProject { project_id } = editor.mode
            && !title_pids.contains(&project_id)
        {
            title_pids.push(project_id);
        }

        for pid in title_pids {
            let mut winner: Option<(u64, String)> = None;
            if self.inspector.project_drafts.project_id == Some(pid)
                && self.inspector.project_drafts.is_title_dirty()
            {
                winner = Some((
                    self.inspector.project_drafts.title_edit_seq,
                    self.inspector.project_drafts.title.clone(),
                ));
            }
            if self.editing_project_title == Some(pid)
                && self.project_title_draft != self.project_title_opened_snapshot
                && winner
                    .as_ref()
                    .is_none_or(|(seq, _)| self.project_title_edit_seq > *seq)
            {
                winner = Some((
                    self.project_title_edit_seq,
                    self.project_title_draft.clone(),
                ));
            }
            if let Some(editor) = &self.outline_editor
                && editor.mode == (OutlineEditorMode::RenameProject { project_id: pid })
                && editor.draft != editor.opened_snapshot
                && winner
                    .as_ref()
                    .is_none_or(|(seq, _)| editor.edit_seq > *seq)
            {
                winner = Some((editor.edit_seq, editor.draft.clone()));
            }
            if let Some((seq, draft)) = winner {
                if self.inspector.project_drafts.project_id == Some(pid) {
                    self.inspector.project_drafts.title = draft.clone();
                    self.inspector.project_drafts.title_edit_seq = seq;
                }
                if self.editing_project_title == Some(pid) {
                    self.project_title_draft = draft.clone();
                    self.project_title_edit_seq = seq;
                }
                if let Some(editor) = self.outline_editor.as_mut()
                    && editor.mode == (OutlineEditorMode::RenameProject { project_id: pid })
                {
                    editor.draft = draft;
                    editor.edit_seq = seq;
                }
            }
        }

        let mut note_pids: Vec<Uuid> = Vec::new();
        if let Some(pid) = self.inspector.project_drafts.project_id {
            note_pids.push(pid);
        }
        if let Some(pid) = self.editing_project_note
            && !note_pids.contains(&pid)
        {
            note_pids.push(pid);
        }
        for pid in note_pids {
            let mut winner: Option<(u64, String)> = None;
            if self.inspector.project_drafts.project_id == Some(pid)
                && self.inspector.project_drafts.is_note_dirty()
            {
                winner = Some((
                    self.inspector.project_drafts.note_edit_seq,
                    self.inspector.project_drafts.note.clone(),
                ));
            }
            if self.editing_project_note == Some(pid)
                && self.project_note_draft != self.project_note_opened_snapshot
                && winner
                    .as_ref()
                    .is_none_or(|(seq, _)| self.project_note_edit_seq > *seq)
            {
                winner = Some((self.project_note_edit_seq, self.project_note_draft.clone()));
            }
            if let Some((seq, draft)) = winner {
                if self.inspector.project_drafts.project_id == Some(pid) {
                    self.inspector.project_drafts.note = draft.clone();
                    self.inspector.project_drafts.note_edit_seq = seq;
                }
                if self.editing_project_note == Some(pid) {
                    self.project_note_draft = draft;
                    self.project_note_edit_seq = seq;
                }
            }
        }
    }

    /// Flushes all dirty unsaved drafts (task/project inspector fields, pending tag submissions,
    /// inline project title & note editors, and inline outline rename editors) to SQLite using
    /// each draft's own bound entity ID before switching selection, mutating status/attributes,
    /// creating new items, navigating views, or closing the window.
    ///
    /// Returns `true` when every live dirty draft persisted cleanly (or any obsolete draft whose
    /// target entity was already deleted concurrently with `CoreError::NotFound` was discarded and
    /// caches refreshed). Returns `false` strictly on transient/recoverable storage errors (such
    /// as `database is locked`), in which case failed drafts and `last_error` are preserved and
    /// the caller must abort switching/closing.
    pub fn flush_pending_edits(&mut self) -> bool {
        self.flush_pending_edits_internal(FlushSkip::None, false)
    }

    /// Flushes all dirty unsaved drafts EXCEPT the specific `(entity, field)` in `skip` that the
    /// caller is about to persist explicitly.
    fn flush_pending_edits_except(&mut self, skip: FlushSkip) -> bool {
        self.flush_pending_edits_internal(skip, false)
    }

    fn flush_pending_edits_internal(
        &mut self,
        skip: FlushSkip,
        keep_focused_inline_editors_open: bool,
    ) -> bool {
        let mut all_ok = true;
        let mut preserved_error: Option<String> = None;

        self.reconcile_competing_project_drafts_by_edit_seq();

        let pending = self
            .inspector
            .collect_all_dirty_actions_except(skip.to_inspector_skip());
        if !pending.is_empty() {
            let (_, persisted_ok) = self.apply_inspector_actions(pending, true);
            if !persisted_ok {
                all_ok = false;
                if preserved_error.is_none() {
                    preserved_error = self.last_error.clone();
                }
            }
        }

        if let Some(pid) = self.editing_project_title
            && skip != FlushSkip::ProjectTitle(pid)
        {
            let keep_open = keep_focused_inline_editors_open && self.project_title_was_focused;
            if self.project_title_draft == self.project_title_opened_snapshot {
                if !keep_open {
                    self.clear_project_title_inline_editor();
                }
            } else {
                let trimmed = self.project_title_draft.trim().to_string();
                if trimmed.is_empty() {
                    if keep_open {
                        self.project_title_draft = self.project_title_opened_snapshot.clone();
                    } else {
                        self.clear_project_title_inline_editor();
                    }
                    self.last_error = Some("项目标题不能为空，已恢复原标题。".to_string());
                } else {
                    match self.save_project_title_draft(pid, trimmed) {
                        DraftSaveOutcome::Saved => {
                            if !keep_open {
                                self.clear_project_title_inline_editor();
                            }
                        }
                        DraftSaveOutcome::EntityDeleted => {
                            self.clear_project_title_inline_editor();
                        }
                        DraftSaveOutcome::Failed => {
                            all_ok = false;
                            if preserved_error.is_none() {
                                preserved_error = self.last_error.clone();
                            }
                        }
                    }
                }
            }
        }

        if let Some(pid) = self.editing_project_note
            && skip != FlushSkip::ProjectNote(pid)
        {
            let keep_open = keep_focused_inline_editors_open && self.project_note_was_focused;
            if self.project_note_draft == self.project_note_opened_snapshot {
                if !keep_open {
                    self.clear_project_note_inline_editor();
                }
            } else {
                let draft = self.project_note_draft.clone();
                match self.save_project_note_draft(pid, draft) {
                    DraftSaveOutcome::Saved => {
                        if !keep_open {
                            self.clear_project_note_inline_editor();
                        }
                    }
                    DraftSaveOutcome::EntityDeleted => {
                        self.clear_project_note_inline_editor();
                    }
                    DraftSaveOutcome::Failed => {
                        all_ok = false;
                        if preserved_error.is_none() {
                            preserved_error = self.last_error.clone();
                        }
                    }
                }
            }
        }

        if let Some(editor) = self.outline_editor.clone()
            && matches!(
                editor.mode,
                OutlineEditorMode::RenameFolder { .. }
                    | OutlineEditorMode::RenameProject { .. }
                    | OutlineEditorMode::RenameTag { .. }
            )
        {
            let skip_outline = match editor.mode {
                OutlineEditorMode::RenameFolder { folder_id } => {
                    skip == FlushSkip::FolderTitle(folder_id)
                }
                OutlineEditorMode::RenameProject { project_id } => {
                    skip == FlushSkip::ProjectTitle(project_id)
                }
                OutlineEditorMode::RenameTag { tag_id } => skip == FlushSkip::TagTitle(tag_id),
                OutlineEditorMode::CreateFolder { .. }
                | OutlineEditorMode::CreateProject { .. }
                | OutlineEditorMode::CreateTag { .. } => false,
            };
            if !skip_outline {
                let keep_open = keep_focused_inline_editors_open && self.outline_editor_was_focused;
                if editor.draft == editor.opened_snapshot {
                    if !keep_open {
                        self.cancel_outline_editor();
                    }
                } else {
                    let trimmed = editor.draft.trim().to_string();
                    match editor.mode {
                        OutlineEditorMode::RenameFolder { folder_id } => {
                            if trimmed.is_empty() {
                                if keep_open {
                                    if let Some(ed) = self.outline_editor.as_mut() {
                                        ed.draft = ed.opened_snapshot.clone();
                                    }
                                } else {
                                    self.cancel_outline_editor();
                                }
                                self.last_error = Some("名称不能为空，已恢复原名称。".to_string());
                            } else {
                                match self.save_folder_title_draft(folder_id, trimmed.clone()) {
                                    DraftSaveOutcome::Saved => {
                                        if keep_open {
                                            if let Some(ed) = self.outline_editor.as_mut() {
                                                ed.draft = trimmed.clone();
                                                ed.opened_snapshot = trimmed;
                                            }
                                        } else {
                                            self.cancel_outline_editor();
                                        }
                                    }
                                    DraftSaveOutcome::EntityDeleted => {
                                        self.cancel_outline_editor();
                                    }
                                    DraftSaveOutcome::Failed => {
                                        all_ok = false;
                                        if preserved_error.is_none() {
                                            preserved_error = self.last_error.clone();
                                        }
                                    }
                                }
                            }
                        }
                        OutlineEditorMode::RenameProject { project_id } => {
                            if trimmed.is_empty() {
                                if keep_open {
                                    if let Some(ed) = self.outline_editor.as_mut() {
                                        ed.draft = ed.opened_snapshot.clone();
                                    }
                                } else {
                                    self.cancel_outline_editor();
                                }
                                self.last_error =
                                    Some("项目标题不能为空，已恢复原标题。".to_string());
                            } else {
                                match self.save_project_title_draft(project_id, trimmed) {
                                    DraftSaveOutcome::Saved => {
                                        if !keep_open {
                                            self.cancel_outline_editor();
                                        }
                                    }
                                    DraftSaveOutcome::EntityDeleted => {
                                        self.cancel_outline_editor();
                                    }
                                    DraftSaveOutcome::Failed => {
                                        all_ok = false;
                                        if preserved_error.is_none() {
                                            preserved_error = self.last_error.clone();
                                        }
                                    }
                                }
                            }
                        }
                        OutlineEditorMode::RenameTag { tag_id } => {
                            if trimmed.is_empty() {
                                if keep_open {
                                    if let Some(ed) = self.outline_editor.as_mut() {
                                        ed.draft = ed.opened_snapshot.clone();
                                    }
                                } else {
                                    self.cancel_outline_editor();
                                }
                                self.last_error = Some("名称不能为空，已恢复原名称。".to_string());
                            } else {
                                match self.save_tag_title_draft(tag_id, trimmed.clone()) {
                                    DraftSaveOutcome::Saved => {
                                        if keep_open {
                                            if let Some(ed) = self.outline_editor.as_mut() {
                                                ed.draft = trimmed.clone();
                                                ed.opened_snapshot = trimmed;
                                            }
                                        } else {
                                            self.cancel_outline_editor();
                                        }
                                    }
                                    DraftSaveOutcome::EntityDeleted => {
                                        self.cancel_outline_editor();
                                    }
                                    DraftSaveOutcome::Failed => {
                                        all_ok = false;
                                        if preserved_error.is_none() {
                                            preserved_error = self.last_error.clone();
                                        }
                                    }
                                }
                            }
                        }
                        OutlineEditorMode::CreateFolder { .. }
                        | OutlineEditorMode::CreateProject { .. }
                        | OutlineEditorMode::CreateTag { .. } => {}
                    }
                }
            }
        }

        if all_ok
            && self.inspector.task_drafts.task_id != self.selected_task_id
            && !self.inspector.task_drafts.has_dirty_edits()
        {
            self.inspector.task_drafts.clear();
        }

        if !all_ok && self.last_error.is_none() {
            self.last_error = preserved_error;
        }
        all_ok
    }

    /// Executes deferred actions emitted by the right-hand inspector and returns
    /// `(needs_repaint, all_persisted)`.
    ///
    /// Draft `last_synced_*` baselines are updated strictly AFTER SQLite returns `Ok` so any
    /// write failure preserves the user's unsaved text and keeps the draft dirty for retry.
    /// When `from_flush` is `false`, every field-saving action first flushes all *other* dirty
    /// pending drafts so an edit that removes a task from search/filter results never drops
    /// uncommitted edits on sibling fields or clears a lock error.
    fn apply_inspector_actions(
        &mut self,
        actions: Vec<InspectorAction>,
        from_flush: bool,
    ) -> (bool, bool) {
        let mut needs_repaint = false;
        let mut all_persisted = true;
        let mut preserved_error: Option<String> = None;
        for action in actions {
            let prev_persisted = all_persisted;
            match action {
                InspectorAction::SwitchToTaskMode => {
                    if self.flush_pending_edits() {
                        self.inspector.inspect_project_override = false;
                    } else {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::SwitchToProjectMode => {
                    if self.flush_pending_edits() {
                        self.inspector.inspect_project_override = true;
                    } else {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::UpdateTaskTitle { task_id, title } => {
                    if !from_flush
                        && !self.flush_pending_edits_except(FlushSkip::TaskTitle(task_id))
                    {
                        all_persisted = false;
                    } else {
                        match self.save_task_title_draft(task_id, title) {
                            DraftSaveOutcome::Saved | DraftSaveOutcome::EntityDeleted => {}
                            DraftSaveOutcome::Failed => {
                                all_persisted = false;
                            }
                        }
                    }
                    needs_repaint = true;
                }
                InspectorAction::RevertEmptyTaskTitle => {
                    self.last_error = Some("任务标题不能为空，已恢复原标题。".to_string());
                    needs_repaint = true;
                }
                InspectorAction::SetTaskStatus { task_id, status } => {
                    if !self.set_task_status(task_id, status) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::ToggleTaskFlagged { task_id } => {
                    if !self.toggle_task_flagged(task_id) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::AssignTaskProject {
                    task_id,
                    project_id,
                } => {
                    if !self.assign_task_project(task_id, project_id) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::JumpToTaskProject {
                    project_id,
                    task_id,
                } => {
                    if self.flush_pending_edits() {
                        self.jump_to_task_project(project_id, task_id);
                    } else {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::AddTaskTag { task_id, tag_id } => {
                    if !from_flush
                        && !self.flush_pending_edits_except(FlushSkip::TaskPendingTagAttach(
                            task_id, tag_id,
                        ))
                    {
                        self.inspector
                            .task_drafts
                            .record_pending_attach_tag(task_id, tag_id);
                        all_persisted = false;
                    } else {
                        match self.save_task_pending_tag_attach(task_id, tag_id) {
                            DraftSaveOutcome::Saved | DraftSaveOutcome::EntityDeleted => {}
                            DraftSaveOutcome::Failed => {
                                all_persisted = false;
                            }
                        }
                    }
                    needs_repaint = true;
                }
                InspectorAction::RemoveTaskTag { task_id, tag_id } => {
                    if !self.remove_task_tag(task_id, tag_id) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::CreateAndAttachTag { task_id, title } => {
                    if !from_flush
                        && !self.flush_pending_edits_except(FlushSkip::TaskPendingTag(task_id))
                    {
                        all_persisted = false;
                    } else {
                        match self.save_task_pending_tag_draft(task_id, title).0 {
                            DraftSaveOutcome::Saved | DraftSaveOutcome::EntityDeleted => {}
                            DraftSaveOutcome::Failed => {
                                all_persisted = false;
                            }
                        }
                    }
                    needs_repaint = true;
                }
                InspectorAction::SetTaskDefer { task_id, defer_at } => {
                    if !from_flush
                        && !self.flush_pending_edits_except(FlushSkip::TaskDefer(task_id))
                    {
                        all_persisted = false;
                    } else {
                        match self.save_task_defer_draft(task_id, defer_at) {
                            DraftSaveOutcome::Saved | DraftSaveOutcome::EntityDeleted => {}
                            DraftSaveOutcome::Failed => {
                                all_persisted = false;
                            }
                        }
                    }
                    needs_repaint = true;
                }
                InspectorAction::SetTaskDue { task_id, due_at } => {
                    if !from_flush && !self.flush_pending_edits_except(FlushSkip::TaskDue(task_id))
                    {
                        all_persisted = false;
                    } else {
                        match self.save_task_due_draft(task_id, due_at) {
                            DraftSaveOutcome::Saved | DraftSaveOutcome::EntityDeleted => {}
                            DraftSaveOutcome::Failed => {
                                all_persisted = false;
                            }
                        }
                    }
                    needs_repaint = true;
                }
                InspectorAction::SetTaskEstimatedMinutes { task_id, minutes } => {
                    if !from_flush
                        && !self.flush_pending_edits_except(FlushSkip::TaskEstimate(task_id))
                    {
                        all_persisted = false;
                    } else {
                        match self.save_task_estimate_draft(task_id, minutes) {
                            DraftSaveOutcome::Saved | DraftSaveOutcome::EntityDeleted => {}
                            DraftSaveOutcome::Failed => {
                                all_persisted = false;
                            }
                        }
                    }
                    needs_repaint = true;
                }
                InspectorAction::SetTaskRepeatRule {
                    task_id,
                    repeat_rule,
                } => {
                    if !from_flush
                        && !self.flush_pending_edits_except(FlushSkip::TaskRepeat(task_id))
                    {
                        all_persisted = false;
                    } else {
                        match self.save_task_repeat_draft(task_id, repeat_rule) {
                            DraftSaveOutcome::Saved | DraftSaveOutcome::EntityDeleted => {}
                            DraftSaveOutcome::Failed => {
                                all_persisted = false;
                            }
                        }
                    }
                    needs_repaint = true;
                }
                InspectorAction::SkipTaskRepeatOccurrence { task_id } => {
                    if self.skip_task_repeat_occurrence(task_id).is_none() {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::SetTaskOrderMode {
                    task_id,
                    order_mode,
                } => {
                    if !self.set_task_order_mode(task_id, order_mode) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::AddSubtask { parent_task_id } => {
                    if self.add_subtask(parent_task_id, None).is_none() {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::IndentTask { task_id } => {
                    if !self.indent_task(task_id) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::OutdentTask { task_id } => {
                    if !self.outdent_task(task_id) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::UpdateTaskNote { task_id, note } => {
                    if !from_flush && !self.flush_pending_edits_except(FlushSkip::TaskNote(task_id))
                    {
                        all_persisted = false;
                    } else {
                        match self.save_task_note_draft(task_id, note) {
                            DraftSaveOutcome::Saved | DraftSaveOutcome::EntityDeleted => {}
                            DraftSaveOutcome::Failed => {
                                all_persisted = false;
                            }
                        }
                    }
                    needs_repaint = true;
                }
                InspectorAction::UpdateProjectTitle { project_id, title } => {
                    if !from_flush
                        && !self.flush_pending_edits_except(FlushSkip::ProjectTitle(project_id))
                    {
                        all_persisted = false;
                    } else {
                        match self.save_project_title_draft(project_id, title) {
                            DraftSaveOutcome::Saved | DraftSaveOutcome::EntityDeleted => {}
                            DraftSaveOutcome::Failed => {
                                all_persisted = false;
                            }
                        }
                    }
                    needs_repaint = true;
                }
                InspectorAction::RevertEmptyProjectTitle => {
                    self.last_error = Some("项目标题不能为空，已恢复原标题。".to_string());
                    needs_repaint = true;
                }
                InspectorAction::SetProjectType {
                    project_id,
                    project_type,
                } => {
                    if !self.set_project_type(project_id, project_type) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::SetProjectAutoComplete {
                    project_id,
                    auto_complete,
                } => {
                    if !self.set_project_auto_complete(project_id, auto_complete) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::SetProjectStatus { project_id, status } => {
                    if !self.set_project_status(project_id, status) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::ToggleProjectFlagged { project_id } => {
                    if !self.toggle_project_flagged(project_id) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::AssignProjectFolder {
                    project_id,
                    folder_id,
                } => {
                    if !self.assign_project_folder(project_id, folder_id) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::SetProjectDefer {
                    project_id,
                    defer_at,
                } => {
                    if !from_flush
                        && !self.flush_pending_edits_except(FlushSkip::ProjectDefer(project_id))
                    {
                        all_persisted = false;
                    } else {
                        match self.save_project_defer_draft(project_id, defer_at) {
                            DraftSaveOutcome::Saved | DraftSaveOutcome::EntityDeleted => {}
                            DraftSaveOutcome::Failed => {
                                all_persisted = false;
                            }
                        }
                    }
                    needs_repaint = true;
                }
                InspectorAction::SetProjectDue { project_id, due_at } => {
                    if !from_flush
                        && !self.flush_pending_edits_except(FlushSkip::ProjectDue(project_id))
                    {
                        all_persisted = false;
                    } else {
                        match self.save_project_due_draft(project_id, due_at) {
                            DraftSaveOutcome::Saved | DraftSaveOutcome::EntityDeleted => {}
                            DraftSaveOutcome::Failed => {
                                all_persisted = false;
                            }
                        }
                    }
                    needs_repaint = true;
                }
                InspectorAction::SetProjectReviewInterval {
                    project_id,
                    review_interval_days,
                } => {
                    if !self.set_project_review_interval(project_id, review_interval_days) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::MarkProjectReviewed { project_id } => {
                    if !self.mark_project_reviewed(project_id) {
                        all_persisted = false;
                    }
                    needs_repaint = true;
                }
                InspectorAction::UpdateProjectNote { project_id, note } => {
                    if !from_flush
                        && !self.flush_pending_edits_except(FlushSkip::ProjectNote(project_id))
                    {
                        all_persisted = false;
                    } else {
                        match self.save_project_note_draft(project_id, note) {
                            DraftSaveOutcome::Saved | DraftSaveOutcome::EntityDeleted => {}
                            DraftSaveOutcome::Failed => {
                                all_persisted = false;
                            }
                        }
                    }
                    needs_repaint = true;
                }
                InspectorAction::ReportValidationError(msg) => {
                    self.last_error = Some(msg);
                    needs_repaint = true;
                }
            }
            if prev_persisted && !all_persisted && preserved_error.is_none() {
                preserved_error = self.last_error.clone();
            }
        }
        if !all_persisted && self.last_error.is_none() {
            self.last_error = preserved_error;
        }
        (needs_repaint, all_persisted)
    }

    /// Toggles `Completed` / `Active` status for `task_id` in SQLite and refreshes caches.
    pub fn toggle_task_completion(&mut self, task_id: Uuid) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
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
        self.set_task_status(task_id, next_status)
    }

    /// Toggles `flagged` for `task_id` in SQLite and refreshes caches.
    pub fn toggle_task_flagged(&mut self, task_id: Uuid) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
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
                self.handle_mutation_error(err);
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
        if !self.flush_pending_edits() {
            return false;
        }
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
                self.pending_scroll_to_task = Some(id);
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Moves the currently selected task down one slot among its visible same-container siblings.
    pub fn move_selected_task_down(&mut self) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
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
                self.pending_scroll_to_task = Some(id);
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
                false
            }
        }
    }

    /// Soft-deletes the currently selected task in SQLite, selects an adjacent remaining task,
    /// and refreshes cached workspace counts and task rows.
    pub fn soft_delete_selected_task(&mut self) -> bool {
        if !self.flush_pending_edits() {
            return false;
        }
        let Some(id) = self.selected_task_id else {
            return false;
        };
        let deleted_idx = self.tasks.iter().position(|item| item.task.id == id);
        match self.storage.soft_delete_task(id) {
            Ok(_) => {
                self.appear.remove(AppearEntity::Task(id));
                self.selected_task_id = None;
                self.reload_all_recording_error();
                self.select_neighbor_at(deleted_idx);
                self.sync_specialized_view_selection(None);
                true
            }
            Err(err) => {
                self.handle_mutation_error(err);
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
        if !self.flush_pending_edits() {
            return;
        }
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
        let next_id = self.tasks[next_idx].task.id;
        self.selected_task_id = Some(next_id);
        self.forecast_model.selected_task_id = Some(next_id);
        self.review_model.selected_task_id = Some(next_id);
        self.pending_scroll_to_task = Some(next_id);
        self.inspector.inspect_project_override = false;
    }

    fn handle_commands(&mut self, ui: &mut Ui<'_>) {
        let mut view_switched = false;
        if ui.action(AppCommand::ViewInbox) {
            view_switched = self.navigate_to_view(BuiltInView::Inbox);
        } else if ui.action(AppCommand::ViewProjects) {
            view_switched = self.navigate_to_view(BuiltInView::Projects);
        } else if ui.action(AppCommand::ViewTags) {
            view_switched = self.navigate_to_view(BuiltInView::Tags);
        } else if ui.action(AppCommand::ViewFlagged) {
            view_switched = self.navigate_to_view(BuiltInView::Flagged);
        } else if ui.action(AppCommand::ViewForecast) {
            view_switched = self.navigate_to_view(BuiltInView::Forecast);
        } else if ui.action(AppCommand::ViewReview) {
            view_switched = self.navigate_to_view(BuiltInView::Review);
        } else if ui.action(AppCommand::PrevView) {
            view_switched = self.navigate_to_view(self.active_view.prev());
        } else if ui.action(AppCommand::NextView) {
            view_switched = self.navigate_to_view(self.active_view.next());
        } else if ui.action(AppCommand::NavBack) {
            let prev = self.active_view;
            self.go_back();
            view_switched = self.active_view != prev;
        } else if ui.action(AppCommand::NavForward) {
            let prev = self.active_view;
            self.go_forward();
            view_switched = self.active_view != prev;
        }
        if view_switched {
            self.sync_rail_focus_requested = true;
            ui.request_repaint();
        }

        if ui.action(AppCommand::NewTask) {
            let _ = self.create_new_action();
            ui.request_repaint();
        }
        if ui.action(AppCommand::FocusQuickEntry) {
            self.request_focus_quick_entry();
            ui.request_repaint();
        }
        if ui.action(AppCommand::FocusSearch) {
            self.focus_search_requested = true;
            ui.request_repaint();
        }
        if ui.action(AppCommand::FocusGlobalSearch) {
            self.set_search_scope(SearchScope::Everywhere);
            self.focus_search_requested = true;
            ui.request_repaint();
        }
        if ui.action(AppCommand::ToggleSidebar) {
            self.toggle_sidebar();
            ui.request_repaint();
        }
        if ui.action(AppCommand::ToggleInspector) {
            self.toggle_inspector();
            ui.request_repaint();
        }
        if ui.action(AppCommand::ToggleIncludeClosed) {
            self.cycle_view_filter();
            ui.request_repaint();
        }
        if ui.action(AppCommand::MoveTaskUp) {
            let _ = self.move_selected_task_up();
            ui.request_repaint();
        }
        if ui.action(AppCommand::MoveTaskDown) {
            let _ = self.move_selected_task_down();
            ui.request_repaint();
        }
        if ui.action(AppCommand::IndentTask)
            && let Some(task_id) = self.selected_task_id
        {
            let _ = self.indent_task(task_id);
            ui.request_repaint();
        }
        if ui.action(AppCommand::OutdentTask)
            && let Some(task_id) = self.selected_task_id
        {
            let _ = self.outdent_task(task_id);
            ui.request_repaint();
        }
        if ui.action(AppCommand::Refresh) {
            let _ = self.refresh();
            ui.request_repaint();
        }

        // Unclaimed keyboard shortcuts (automatically ignored while TextInput or rail has focus).
        if ui.key_pressed(Key::Delete) {
            let _ = self.soft_delete_selected_task();
            ui.request_repaint();
        } else if ui.key_pressed(Key::Down) && !self.tasks.is_empty() {
            self.select_adjacent_task(1);
            ui.request_repaint();
        } else if ui.key_pressed(Key::Up) && !self.tasks.is_empty() {
            self.select_adjacent_task(-1);
            ui.request_repaint();
        } else if ui.key_pressed(Key::Escape) {
            if self.inbox_quick_entry_mode {
                self.inbox_quick_entry_mode = false;
                ui.request_repaint();
            } else if self.outline_editor.is_some()
                || self.editing_project_title.is_some()
                || self.editing_project_note.is_some()
            {
                self.cancel_all_inline_editors();
                ui.request_repaint();
            } else if self.is_searching() {
                self.clear_search();
                ui.request_repaint();
            }
        }
    }

    fn request_focus_quick_entry(&mut self) {
        if !self.flush_pending_edits() {
            return;
        }
        self.inbox_quick_entry_mode = true;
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
                        self.deferred_shell_actions
                            .push(DeferredShellAction::ToggleSidebar);
                    }

                    let (back_clicked, forward_clicked) = toolbar_history_control(
                        ui,
                        palette,
                        self.can_go_back(),
                        self.can_go_forward(),
                    );
                    if back_clicked {
                        self.deferred_shell_actions
                            .push(DeferredShellAction::GoBack);
                    } else if forward_clicked {
                        self.deferred_shell_actions
                            .push(DeferredShellAction::GoForward);
                    }

                    let filter_label =
                        ViewAvailabilityFilter::from_core(self.view_filter).label();
                    let display_tip = format!(
                        "显示选项：当前「{filter_label}」· 即将到期 {} 天内 (Ctrl+Shift+H 切换过滤)",
                        self.due_soon_days
                    );
                    let display_resp = toolbar_button_response(
                        ui,
                        palette,
                        IconName::Eye,
                        "显示",
                        44.0,
                        self.view_filter != TaskViewFilter::Remaining,
                        false,
                        &display_tip,
                    );
                    let display_popover_open = ui
                        .popover(&display_resp)
                        .w(324)
                        .align(Align::Start)
                        .children(|ui| {
                            let actions = render_display_options_panel_with_palette(
                                ui,
                                palette,
                                &mut self.display_options,
                            );
                            for action in actions {
                                match action {
                                    DisplayPanelAction::SetViewFilter(filter) => {
                                        self.deferred_shell_actions.push(
                                            DeferredShellAction::SetViewFilter(filter.to_core()),
                                        );
                                    }
                                    DisplayPanelAction::SetDueSoonDays(days) => {
                                        self.deferred_shell_actions
                                            .push(DeferredShellAction::SetDueSoonDays(days));
                                    }
                                    DisplayPanelAction::ReportValidationError(msg) => {
                                        self.deferred_shell_actions
                                            .push(DeferredShellAction::ReportError(msg));
                                    }
                                }
                            }
                        })
                        .is_some();
                    if !display_popover_open {
                        self.display_options.due_soon_was_focused = false;
                    }

                    let data_resp = toolbar_button_response(
                        ui,
                        palette,
                        IconName::Database,
                        "数据",
                        44.0,
                        false,
                        false,
                        "导出全部数据为 JSON，或从 JSON 导入并合并",
                    );
                    ui.popover(&data_resp)
                        .w(300)
                        .align(Align::Start)
                        .children(|ui| {
                            let action = render_data_transfer_panel(
                                ui,
                                palette,
                                self.last_data_transfer_notice.as_ref(),
                                self.daily_backup.as_ref().map(|state| &state.status),
                            );
                            if let Some(action) = action {
                                self.deferred_shell_actions.push(match action {
                                    DataPanelAction::Export => {
                                        DeferredShellAction::RequestDataExport
                                    }
                                    DataPanelAction::Import => {
                                        DeferredShellAction::RequestDataImport
                                    }
                                });
                                ui.close_popover();
                            }
                        });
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
                    ) {
                        self.deferred_shell_actions
                            .push(DeferredShellAction::CreateNewAction);
                    }

                    if toolbar_quick_entry_button(
                        ui,
                        palette,
                        self.inbox_quick_entry_mode,
                        "快速入口：直接收集新任务到收件箱 (Ctrl+Shift+N)",
                    ) {
                        self.deferred_shell_actions
                            .push(DeferredShellAction::RequestFocusQuickEntry);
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
                            let search_placeholder = match self.search_scope {
                                SearchScope::CurrentView => "搜索此处",
                                SearchScope::Everywhere => "搜索全部内容",
                            };
                            let search_out = self.text_edit.show(
                                ui,
                                TextFieldKey::Search,
                                &mut self.search_query,
                                false,
                                |ui, buf| {
                                    ui.text_input(buf)
                                        .small()
                                        .icon(IconName::Search)
                                        .placeholder(search_placeholder)
                                        .clearable()
                                        .aria_label("搜索此处")
                                        .w(search_w)
                                        .response()
                                },
                            );

                            if std::mem::take(&mut self.focus_search_requested) {
                                ui.focus(&search_out.response);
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
                        self.deferred_shell_actions
                            .push(DeferredShellAction::ToggleInspector);
                    }
                });
            });

        // Defer live search query sync until after all inputs on the frame (including the
        // inspector) have consumed same-frame text/IME events.
        if self.search_query != self.last_synced_search_query {
            self.deferred_shell_actions
                .push(DeferredShellAction::SyncSearchQuery);
        }
    }

    fn render_icon_rail(&mut self, ui: &mut Ui<'_>, palette: &Palette) {
        let searching = self.is_searching();
        let nav_command_active = ui.action(AppCommand::ViewInbox)
            || ui.action(AppCommand::ViewProjects)
            || ui.action(AppCommand::ViewTags)
            || ui.action(AppCommand::ViewForecast)
            || ui.action(AppCommand::ViewFlagged)
            || ui.action(AppCommand::ViewReview)
            || ui.action(AppCommand::PrevView)
            || ui.action(AppCommand::NextView)
            || ui.action(AppCommand::NavBack)
            || ui.action(AppCommand::NavForward);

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
                    self.deferred_shell_actions
                        .push(DeferredShellAction::NavigateView(view));
                }

                // Preserve focused-rail Up/Down/Home/End keyboard navigation while preventing
                // double-stepping when Alt+Up/Alt+Down switches views in `handle_commands`.
                let sync_focus = std::mem::take(&mut self.sync_rail_focus_requested);
                if let Some(idx) = focused_idx {
                    if sync_focus {
                        let active_idx = self.active_view.index();
                        if active_idx != idx {
                            ui.focus(&item_responses[active_idx]);
                        }
                    } else if !nav_command_active {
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
                        if let Some(target_idx) = target_idx
                            && self.navigate_to_view(BuiltInView::ALL[target_idx])
                        {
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
                    self.deferred_shell_actions
                        .push(DeferredShellAction::Refresh);
                }
            });
    }

    fn active_outline_width(&self, window_w: f32) -> Option<f32> {
        if !matches!(
            self.active_view,
            BuiltInView::Projects | BuiltInView::Tags | BuiltInView::Review
        ) {
            return None;
        }
        compute_outline_width(window_w, self.show_sidebar, self.show_inspector)
    }

    fn render_secondary_outline(&mut self, ui: &mut Ui<'_>, palette: &Palette, width: f32) {
        match self.active_view {
            BuiltInView::Projects => self.render_projects_outline(ui, palette, width),
            BuiltInView::Tags => self.render_tags_outline(ui, palette, width),
            BuiltInView::Review => {
                for action in render_review_outline(ui, &self.review_model, width) {
                    self.deferred_shell_actions
                        .push(DeferredShellAction::Review(action));
                }
            }
            BuiltInView::Inbox | BuiltInView::Forecast | BuiltInView::Flagged => {}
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
                } else {
                    self.outline_editor_was_focused = false;
                }

                // Flatten after the inline editor so newly created folders/projects render and
                // start their entrance animation on the very same pass they are submitted.
                let rows = flatten_project_outline(
                    &self.folders,
                    &self.projects,
                    &self.collapsed_folder_ids,
                );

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
                                    let Some(folder_idx) =
                                        self.folders.iter().position(|f| f.id == folder_id)
                                    else {
                                        continue;
                                    };
                                    let selected = self.selected_folder_id == Some(folder_id);
                                    let mut chevron_clicked = false;
                                    let resp = ui.key(("folder", folder_id), |ui| {
                                        let progress = self
                                            .appear
                                            .progress(ui, AppearEntity::Folder(folder_id));
                                        let folder = &self.folders[folder_idx];
                                        appear_reveal(
                                            ui,
                                            progress,
                                            AppearSpec::OUTLINE_ROW,
                                            |ui, anim| {
                                                let (_, resp) = ui
                                                    .row()
                                                    .w_fill()
                                                    .pl(6.0 + indent)
                                                    .pr(8)
                                                    .py(anim.py)
                                                    .gap(4)
                                                    .items_center()
                                                    .rounded(6)
                                                    .when(anim.animating, |s| {
                                                        s.offset(0.0, anim.offset_y)
                                                    })
                                                    .when(selected, |s| {
                                                        s.bg(palette.outline_selected_bg)
                                                    })
                                                    .when(!selected, |s| {
                                                        s.hover(|h| h.bg(palette.outline_hover))
                                                    })
                                                    .children_with_response(|ui| {
                                                        if has_children {
                                                            let toggle_label = if collapsed {
                                                                format!(
                                                                    "展开文件夹：{}",
                                                                    folder.title
                                                                )
                                                            } else {
                                                                format!(
                                                                    "折叠文件夹：{}",
                                                                    folder.title
                                                                )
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
                                                            ui.container(
                                                                Style::default().w(18).h(18),
                                                            );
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
                                                                        .text_color(
                                                                            palette.text_muted,
                                                                        );
                                                                });
                                                        }
                                                    });
                                                let row_h = resp.rect().h;
                                                (resp, row_h)
                                            },
                                        )
                                    });
                                    if resp.hovered() {
                                        ui.set_cursor(CursorIcon::Pointer);
                                    }
                                    if self.pending_scroll_to_project_outline
                                        == Some(AppearEntity::Folder(folder_id))
                                    {
                                        ui.scroll_into_view(&resp);
                                        if self
                                            .appear
                                            .current_progress(AppearEntity::Folder(folder_id))
                                            .is_none()
                                            && resp.rect().h > 0.0
                                        {
                                            self.pending_scroll_to_project_outline = None;
                                        }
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
                                    let Some(project_idx) = self
                                        .projects
                                        .iter()
                                        .position(|s| s.project.id == project_id)
                                    else {
                                        continue;
                                    };
                                    let selected = self.selected_project_id == Some(project_id);
                                    let mut flag_icon_clicked = false;
                                    let resp = ui.key(("project", project_id), |ui| {
                                        let progress = self
                                            .appear
                                            .progress(ui, AppearEntity::Project(project_id));
                                        let summary = &self.projects[project_idx];
                                        let project = &summary.project;
                                        let status_color =
                                            palette.project_status_color(project.status);
                                        let is_dimmed = matches!(
                                            project.status,
                                            ProjectStatus::OnHold
                                                | ProjectStatus::Completed
                                                | ProjectStatus::Dropped
                                        );
                                        appear_reveal(
                                            ui,
                                            progress,
                                            AppearSpec::OUTLINE_ROW,
                                            |ui, anim| {
                                                let (_, resp) = ui
                                                    .row()
                                                    .w_fill()
                                                    .pl(24.0 + indent)
                                                    .pr(8)
                                                    .py(anim.py)
                                                    .gap(6)
                                                    .items_center()
                                                    .rounded(6)
                                                    .when(anim.animating, |s| {
                                                        s.offset(0.0, anim.offset_y)
                                                    })
                                                    .when(selected, |s| {
                                                        s.bg(palette.outline_selected_bg)
                                                    })
                                                    .when(!selected, |s| {
                                                        s.hover(|h| h.bg(palette.outline_hover))
                                                    })
                                                    .children_with_response(|ui| {
                                                        ui.icon(project_status_icon(
                                                            project.status,
                                                        ))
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
                                                            && mini_solid_flag_indicator(
                                                                ui, palette,
                                                            )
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
                                                                    ui.text(
                                                                        summary
                                                                            .remaining_task_count,
                                                                    )
                                                                    .text_size(10)
                                                                    .text_color(palette.text_muted);
                                                                });
                                                        }
                                                    });
                                                let row_h = resp.rect().h;
                                                (resp, row_h)
                                            },
                                        )
                                    });
                                    if resp.hovered() {
                                        ui.set_cursor(CursorIcon::Pointer);
                                    }
                                    if self.pending_scroll_to_project_outline
                                        == Some(AppearEntity::Project(project_id))
                                    {
                                        ui.scroll_into_view(&resp);
                                        if self
                                            .appear
                                            .current_progress(AppearEntity::Project(project_id))
                                            .is_none()
                                            && resp.rect().h > 0.0
                                        {
                                            self.pending_scroll_to_project_outline = None;
                                        }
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

        // Enqueue outline interactions to run after all text inputs (including the inspector)
        // have consumed same-frame text/IME events.
        if open_new_project {
            let target_folder = self.default_target_folder_id();
            self.deferred_shell_actions
                .push(DeferredShellAction::OpenOutlineEditor(
                    OutlineEditorMode::CreateProject {
                        folder_id: target_folder,
                    },
                ));
        } else if open_new_folder {
            let target_folder = self.default_target_folder_id();
            self.deferred_shell_actions
                .push(DeferredShellAction::OpenOutlineEditor(
                    OutlineEditorMode::CreateFolder {
                        parent_folder_id: target_folder,
                    },
                ));
        } else if let Some((fid, _)) = open_rename_folder {
            self.deferred_shell_actions
                .push(DeferredShellAction::OpenOutlineEditor(
                    OutlineEditorMode::RenameFolder { folder_id: fid },
                ));
        } else if let Some((pid, _)) = open_rename_project {
            self.deferred_shell_actions
                .push(DeferredShellAction::OpenOutlineEditor(
                    OutlineEditorMode::RenameProject { project_id: pid },
                ));
        } else if let Some(fid) = move_up_folder {
            self.deferred_shell_actions
                .push(DeferredShellAction::MoveFolderUp(fid));
        } else if let Some(fid) = move_down_folder {
            self.deferred_shell_actions
                .push(DeferredShellAction::MoveFolderDown(fid));
        } else if let Some(fid) = delete_folder {
            self.deferred_shell_actions
                .push(DeferredShellAction::DeleteFolder(fid));
        } else if let Some(pid) = toggle_flag_project {
            self.deferred_shell_actions
                .push(DeferredShellAction::ToggleProjectFlag(pid));
        } else if let Some(pid) = move_up_project {
            self.deferred_shell_actions
                .push(DeferredShellAction::MoveProjectUp(pid));
        } else if let Some(pid) = move_down_project {
            self.deferred_shell_actions
                .push(DeferredShellAction::MoveProjectDown(pid));
        } else if let Some(pid) = delete_project {
            self.deferred_shell_actions
                .push(DeferredShellAction::DeleteProject(pid));
        } else if let Some(action) = row_action {
            self.deferred_shell_actions
                .push(DeferredShellAction::ProjectOutline(action));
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
                } else {
                    self.outline_editor_was_focused = false;
                }

                // Flatten after the inline editor so newly created tags render and start their
                // entrance animation on the very same pass they are submitted.
                let rows = flatten_tag_outline(&self.tags, &self.collapsed_tag_ids);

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
                            let tag_id = row.tag_id;
                            let Some(tag_idx) = self.tags.iter().position(|s| s.tag.id == tag_id)
                            else {
                                continue;
                            };
                            let selected = self.selected_tag_id == Some(tag_id);
                            let indent = (row.depth.min(5) as f32) * 14.0;
                            let mut chevron_clicked = false;

                            let resp = ui.key(("tag", tag_id), |ui| {
                                let progress = self.appear.progress(ui, AppearEntity::Tag(tag_id));
                                let summary = &self.tags[tag_idx];
                                let tag = &summary.tag;
                                let is_on_hold = tag.status == TagStatus::OnHold;
                                appear_reveal(ui, progress, AppearSpec::OUTLINE_ROW, |ui, anim| {
                                    let (_, resp) = ui
                                        .row()
                                        .w_fill()
                                        .pl(6.0 + indent)
                                        .pr(8)
                                        .py(anim.py)
                                        .gap(4)
                                        .items_center()
                                        .rounded(6)
                                        .when(anim.animating, |s| s.offset(0.0, anim.offset_y))
                                        .when(selected, |s| s.bg(palette.outline_selected_tags_bg))
                                        .when(!selected, |s| {
                                            s.hover(|h| h.bg(palette.outline_hover))
                                        })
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

                                            ui.icon(IconName::Tag).size(13).text_color(
                                                if is_on_hold {
                                                    palette.status_on_hold
                                                } else {
                                                    tag_accent
                                                },
                                            );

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
                                        });
                                    let row_h = resp.rect().h;
                                    (resp, row_h)
                                })
                            });
                            if resp.hovered() {
                                ui.set_cursor(CursorIcon::Pointer);
                            }
                            if self.pending_scroll_to_tag_outline == Some(tag_id) {
                                ui.scroll_into_view(&resp);
                                if self
                                    .appear
                                    .current_progress(AppearEntity::Tag(tag_id))
                                    .is_none()
                                    && resp.rect().h > 0.0
                                {
                                    self.pending_scroll_to_tag_outline = None;
                                }
                            }
                            if chevron_clicked {
                                row_action = Some(TagOutlineAction::ToggleTagCollapsed(tag_id));
                            } else if resp.clicked() {
                                row_action = Some(TagOutlineAction::SelectTag(tag_id));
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

        // Enqueue tag outline interactions to run after all text inputs have consumed same-frame input.
        if open_new_root_tag {
            self.deferred_shell_actions
                .push(DeferredShellAction::OpenOutlineEditor(
                    OutlineEditorMode::CreateTag {
                        parent_tag_id: None,
                    },
                ));
        } else if open_new_child_tag {
            self.deferred_shell_actions
                .push(DeferredShellAction::OpenOutlineEditor(
                    OutlineEditorMode::CreateTag {
                        parent_tag_id: self.selected_tag_id,
                    },
                ));
        } else if let Some((tid, _)) = open_rename_tag {
            self.deferred_shell_actions
                .push(DeferredShellAction::OpenOutlineEditor(
                    OutlineEditorMode::RenameTag { tag_id: tid },
                ));
        } else if let Some(tid) = toggle_status_tag {
            self.deferred_shell_actions
                .push(DeferredShellAction::ToggleTagStatus(tid));
        } else if let Some(tid) = move_up_tag {
            self.deferred_shell_actions
                .push(DeferredShellAction::MoveTagUp(tid));
        } else if let Some(tid) = move_down_tag {
            self.deferred_shell_actions
                .push(DeferredShellAction::MoveTagDown(tid));
        } else if let Some(tid) = delete_tag {
            self.deferred_shell_actions
                .push(DeferredShellAction::DeleteTag(tid));
        } else if let Some(action) = row_action {
            self.deferred_shell_actions
                .push(DeferredShellAction::TagOutline(action));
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
        let mut edited_project_rename: Option<(Uuid, String)> = None;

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
                    let prev_draft = editor.draft.clone();
                    let out = self.text_edit.show(
                        ui,
                        TextFieldKey::OutlineEditor,
                        &mut editor.draft,
                        false,
                        |ui, buf| {
                            ui.text_input(buf)
                                .small()
                                .placeholder(placeholder)
                                .aria_label(input_label)
                                .response()
                        },
                    );
                    self.outline_editor_was_focused = out.focused;
                    if editor.draft != prev_draft
                        && let OutlineEditorMode::RenameProject { project_id } = editor.mode
                    {
                        edited_project_rename = Some((project_id, editor.draft.clone()));
                    }
                    if std::mem::take(&mut self.focus_outline_editor_requested) {
                        ui.focus(&out.response);
                    }
                    if out.submitted {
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

        if let Some((project_id, new_draft)) = edited_project_rename {
            self.sync_live_project_title(project_id, new_draft);
        }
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
        if submitted {
            self.deferred_shell_actions
                .push(DeferredShellAction::SubmitOutlineEditor);
        } else if cancelled {
            self.deferred_shell_actions
                .push(DeferredShellAction::CancelOutlineEditor);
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
            self.inspector.clear_focus_flags();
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

        // Specialized v0.2 full stages: Global Search (`Everywhere`), Forecast (`F-51`), Review (`F-52`).
        let is_global_search = searching && self.search_scope == SearchScope::Everywhere;
        let is_forecast = !searching && view == BuiltInView::Forecast;
        let is_review = !searching && view == BuiltInView::Review;
        if is_global_search || is_forecast || is_review {
            let mut dismiss_error = false;
            let mut quick_submitted = false;
            let mut exit_inbox_quick_entry = false;

            ui.column().fill().bg(palette.stage_bg).children(|ui| {
                // Non-blocking top due notification banner (`F-60`)
                if self.due_scheduler.has_active_toasts()
                    && let Some(act) =
                        render_due_notification_banner(ui, self.due_scheduler.active_toasts())
                {
                    self.deferred_shell_actions
                        .push(DeferredShellAction::Notification(act));
                }

                // Optional Quick Entry Inbox capture bar when triggered via toolbar / Ctrl+Shift+N
                if self.inbox_quick_entry_mode {
                    let inbox_accent = BuiltInView::Inbox.accent_color(palette.is_dark);
                    ui.column().w_fill().px(24).pt(10).pb(4).children(|ui| {
                        ui.row()
                            .w_fill()
                            .gap(6)
                            .items_center()
                            .p(3)
                            .rounded(8)
                            .bg(inbox_accent.alpha(0.08))
                            .border(1, inbox_accent.alpha(0.35))
                            .children(|ui| {
                                ui.row()
                                    .px(7)
                                    .py(3)
                                    .gap(4)
                                    .items_center()
                                    .bg(inbox_accent.alpha(0.16))
                                    .rounded(6)
                                    .children(|ui| {
                                        ui.icon(IconName::Inbox).size(12).text_color(inbox_accent);
                                        ui.text("收件箱快速入口")
                                            .text_size(11)
                                            .font_semibold()
                                            .text_color(inbox_accent);
                                    });
                                let qc_out = self.text_edit.show(
                                    ui,
                                    TextFieldKey::QuickCapture,
                                    &mut self.quick_capture_draft,
                                    false,
                                    |ui, buf| {
                                        ui.text_input(buf)
                                            .icon(IconName::Inbox)
                                            .placeholder(
                                                "快速收集到收件箱，回车保存（Esc 退出快速入口）…",
                                            )
                                            .clearable()
                                            .aria_label("快速收集任务标题")
                                            .w_fill()
                                            .response()
                                    },
                                );
                                if std::mem::take(&mut self.focus_quick_capture_requested) {
                                    ui.focus(&qc_out.response);
                                }
                                if qc_out.submitted {
                                    quick_submitted = true;
                                }
                                if ui.key_pressed_on(&qc_out.response, Key::Escape) {
                                    exit_inbox_quick_entry = true;
                                }
                                if ui
                                    .button("退出")
                                    .ghost()
                                    .small()
                                    .aria_label("退出收件箱快速入口")
                                    .clicked()
                                {
                                    exit_inbox_quick_entry = true;
                                }
                            });
                    });
                }

                if let Some(err) = &self.last_error {
                    ui.row()
                        .w_fill()
                        .px(24)
                        .pt(8)
                        .gap(6)
                        .items_center()
                        .children(|ui| {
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

                if is_global_search {
                    if let Some(act) = render_global_search_stage_with_palette(
                        ui,
                        palette,
                        &self.global_search_model,
                        self.selected_task_id,
                        now_local,
                        &mut self.search_scroll_state,
                    ) {
                        self.deferred_shell_actions
                            .push(DeferredShellAction::Search(act));
                    }
                } else if is_forecast {
                    for act in render_forecast_stage_with_appear(
                        ui,
                        &self.forecast_model,
                        &mut self.forecast_ui_state,
                        Some(&mut self.appear),
                    ) {
                        self.deferred_shell_actions
                            .push(DeferredShellAction::Forecast(act));
                    }
                } else if is_review {
                    for act in render_review_stage_with_appear(
                        ui,
                        &self.review_model,
                        &mut self.review_ui_state,
                        Some(&mut self.appear),
                    ) {
                        self.deferred_shell_actions
                            .push(DeferredShellAction::Review(act));
                    }
                }
            });

            if exit_inbox_quick_entry {
                self.inbox_quick_entry_mode = false;
            }
            if quick_submitted {
                self.deferred_shell_actions
                    .push(DeferredShellAction::SubmitQuickCapture);
            }
            if dismiss_error {
                self.last_error = None;
            }
            return;
        }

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

        let show_quick_capture = self.inbox_quick_entry_mode
            || searching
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
        let mut inspect_project_req = false;
        let mut toggle_tag_status_req: Option<Uuid> = None;
        let mut cta_create_project_in: Option<Option<Uuid>> = None;
        let mut cta_create_folder_in: Option<Option<Uuid>> = None;
        let mut cta_create_root_tag = false;
        let mut dismiss_error = false;
        let mut edited_stage_project_title: Option<(Uuid, String)> = None;
        let mut edited_stage_project_note: Option<(Uuid, String)> = None;
        let mut rendered_stage_project_title = false;
        let mut rendered_stage_project_note = false;

        ui.column().fill().bg(palette.stage_bg).children(|ui| {
            // Non-blocking top due notification banner (`F-60`)
            if self.due_scheduler.has_active_toasts()
                && let Some(act) =
                    render_due_notification_banner(ui, self.due_scheduler.active_toasts())
            {
                self.deferred_shell_actions
                    .push(DeferredShellAction::Notification(act));
            }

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
                                rendered_stage_project_title = true;
                                let prev_title = self.project_title_draft.clone();
                                let title_out = self.text_edit.show(
                                    ui,
                                    TextFieldKey::StageProjectTitle(project.id),
                                    &mut self.project_title_draft,
                                    false,
                                    |ui, buf| {
                                        ui.text_input(buf)
                                            .small()
                                            .placeholder("输入项目标题…")
                                            .aria_label("项目标题输入框")
                                            .response()
                                    },
                                );
                                self.project_title_was_focused = title_out.focused;
                                if self.project_title_draft != prev_title {
                                    edited_stage_project_title =
                                        Some((project.id, self.project_title_draft.clone()));
                                }
                                if std::mem::take(&mut self.focus_project_title_requested) {
                                    ui.focus(&title_out.response);
                                }
                                if title_out.submitted {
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

                            if outline_icon_button(
                                ui,
                                palette,
                                IconName::InfoLetter,
                                "检查当前项目",
                                "在右侧检查器中查看并编辑项目属性",
                                self.show_inspector
                                    && (self.selected_task_id.is_none()
                                        || self.inspector.inspect_project_override),
                                false,
                                false,
                            ) {
                                inspect_project_req = true;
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
                                    let due_urgency = project_urgency(
                                        project.status,
                                        Some(due),
                                        now_local,
                                        self.due_soon_days,
                                    );
                                    let compact = format_compact_schedule(due, "23:59", ref_year);
                                    let text = format!("截止 {compact}");
                                    match due_urgency {
                                        TaskUrgency::Overdue => {
                                            let _ = meta_inline_item(
                                                ui,
                                                IconName::Calendar,
                                                &text,
                                                palette.overdue,
                                                true,
                                            );
                                        }
                                        TaskUrgency::DueSoon => {
                                            let _ = due_soon_schedule_chip(
                                                ui, palette, &compact, false, true,
                                            );
                                        }
                                        TaskUrgency::None => {
                                            let _ = meta_inline_item(
                                                ui,
                                                IconName::Calendar,
                                                &text,
                                                palette.text_secondary,
                                                false,
                                            );
                                        }
                                    }
                                }

                                let count_label = match self.view_filter {
                                    TaskViewFilter::All => {
                                        format!("{} 个动作 · 含已完成/已放弃", self.tasks.len())
                                    }
                                    TaskViewFilter::AvailableOnly => {
                                        format!("{} 个可执行动作", self.tasks.len())
                                    }
                                    TaskViewFilter::NextOnly => {
                                        format!("{} 个下一步动作", self.tasks.len())
                                    }
                                    TaskViewFilter::Remaining => {
                                        format!("{} 个剩余动作", summary.remaining_task_count)
                                    }
                                };
                                ui.text(&count_label)
                                    .text_size(12)
                                    .text_color(palette.text_muted);
                            });

                        // Inline project note preview or multiline note editor
                        if self.editing_project_note == Some(project.id) {
                            rendered_stage_project_note = true;
                            ui.column().w_fill().gap(6).children(|ui| {
                                let prev_note = self.project_note_draft.clone();
                                let note_out = self.text_edit.show(
                                    ui,
                                    TextFieldKey::StageProjectNote(project.id),
                                    &mut self.project_note_draft,
                                    true,
                                    |ui, buf| {
                                        ui.textarea(buf)
                                            .multiline(2)
                                            .placeholder("输入项目备注（清空后保存可清除备注）…")
                                            .aria_label("项目备注输入框")
                                            .response()
                                    },
                                );
                                self.project_note_was_focused = note_out.focused;
                                if self.project_note_draft != prev_note {
                                    edited_stage_project_note =
                                        Some((project.id, self.project_note_draft.clone()));
                                }
                                if std::mem::take(&mut self.focus_project_note_requested) {
                                    ui.focus(&note_out.response);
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
                let count_subtitle = match self.view_filter {
                    TaskViewFilter::All => {
                        format!("{} 个关联任务 · 含已完成/已放弃", self.tasks.len())
                    }
                    TaskViewFilter::AvailableOnly => {
                        format!("{} 个关联可执行任务", self.tasks.len())
                    }
                    TaskViewFilter::NextOnly => {
                        format!("{} 个关联下一步任务", self.tasks.len())
                    }
                    TaskViewFilter::Remaining => {
                        format!("{} 个关联活跃任务", summary.active_task_count)
                    }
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
                    match self.view_filter {
                        TaskViewFilter::All => format!(
                            "找到 {} 个匹配任务（关键词：「{trimmed}」· 含已完成/已放弃）",
                            self.tasks.len()
                        ),
                        TaskViewFilter::AvailableOnly => format!(
                            "找到 {} 个匹配任务（关键词：「{trimmed}」· 仅可执行）",
                            self.tasks.len()
                        ),
                        TaskViewFilter::NextOnly => format!(
                            "找到 {} 个匹配任务（关键词：「{trimmed}」· 仅下一步）",
                            self.tasks.len()
                        ),
                        TaskViewFilter::Remaining => format!(
                            "找到 {} 个匹配任务（关键词：「{trimmed}」）",
                            self.tasks.len()
                        ),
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
                        BuiltInView::Inbox
                        | BuiltInView::Forecast
                        | BuiltInView::Flagged
                        | BuiltInView::Review => self.tasks.len(),
                    };
                    view.count_subtitle_for_filter(display_count, self.view_filter)
                };

                let mut switch_global_search = false;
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

                        if searching
                            && ui
                                .button("搜索全部内容")
                                .outline()
                                .small()
                                .aria_label("搜索范围：全部内容")
                                .clicked()
                        {
                            switch_global_search = true;
                        }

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
                if switch_global_search {
                    self.deferred_shell_actions
                        .push(DeferredShellAction::SetSearchScope(SearchScope::Everywhere));
                }
            }

            // ---------------------------------------------------------------
            // 2. Context-aware inline quick-capture bar & friendly error banner
            // ---------------------------------------------------------------
            if show_quick_capture || self.last_error.is_some() {
                let inbox_mode = self.inbox_quick_entry_mode;
                let quick_placeholder = if inbox_mode {
                    "快速收集到收件箱，回车保存（Esc 退出快速入口）…".to_string()
                } else if searching {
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
                        BuiltInView::Projects
                        | BuiltInView::Tags
                        | BuiltInView::Forecast
                        | BuiltInView::Review => {
                            "快速收集新任务到收件箱… 按 Enter 立即创建".to_string()
                        }
                    }
                };

                let mut exit_inbox_quick_entry = false;
                ui.column().w_fill().px(24).pb(10).gap(8).children(|ui| {
                    if show_quick_capture {
                        let inbox_accent = BuiltInView::Inbox.accent_color(palette.is_dark);
                        ui.row()
                            .w_fill()
                            .gap(6)
                            .items_center()
                            .when(inbox_mode, |r| {
                                r.p(3)
                                    .rounded(8)
                                    .bg(inbox_accent.alpha(0.08))
                                    .border(1, inbox_accent.alpha(0.35))
                            })
                            .children(|ui| {
                                if inbox_mode {
                                    ui.row()
                                        .px(7)
                                        .py(3)
                                        .gap(4)
                                        .items_center()
                                        .bg(inbox_accent.alpha(0.16))
                                        .rounded(6)
                                        .children(|ui| {
                                            ui.icon(IconName::Inbox)
                                                .size(12)
                                                .text_color(inbox_accent);
                                            ui.text("收件箱快速入口")
                                                .text_size(11)
                                                .font_semibold()
                                                .text_color(inbox_accent);
                                        });
                                }

                                let qc_out = self.text_edit.show(
                                    ui,
                                    TextFieldKey::QuickCapture,
                                    &mut self.quick_capture_draft,
                                    false,
                                    |ui, buf| {
                                        ui.text_input(buf)
                                            .icon(if inbox_mode {
                                                IconName::Inbox
                                            } else {
                                                IconName::Plus
                                            })
                                            .placeholder(&quick_placeholder)
                                            .clearable()
                                            .aria_label("快速收集任务标题")
                                            .w_fill()
                                            .response()
                                    },
                                );

                                if std::mem::take(&mut self.focus_quick_capture_requested) {
                                    ui.focus(&qc_out.response);
                                }
                                if qc_out.submitted {
                                    quick_submitted = true;
                                }
                                if inbox_mode && ui.key_pressed_on(&qc_out.response, Key::Escape) {
                                    exit_inbox_quick_entry = true;
                                }

                                if inbox_mode
                                    && ui
                                        .button("退出")
                                        .ghost()
                                        .small()
                                        .aria_label("退出收件箱快速入口")
                                        .clicked()
                                {
                                    exit_inbox_quick_entry = true;
                                }
                            });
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
                if exit_inbox_quick_entry {
                    self.inbox_quick_entry_mode = false;
                }
            }

            if quick_submitted {
                self.deferred_shell_actions
                    .push(DeferredShellAction::SubmitQuickCapture);
            }

            // ---------------------------------------------------------------
            // 3. Virtualized scrollable task list or contextual empty-state card
            // ---------------------------------------------------------------
            let mut row_action: Option<TaskRowAction> = None;
            let mut empty_clear_search = false;
            let mut measured_unselected_h: Option<f32> = None;
            let mut measured_selected_h: Option<f32> = None;

            let total = self.tasks.len();
            let selected_idx = self
                .selected_task_id
                .and_then(|id| self.tasks.iter().position(|item| item.task.id == id));
            let unit_h = self.task_list_unselected_h.max(24.0);
            let selected_h = self.task_list_selected_h.max(48.0);
            let (_, window_h) = ui.window_size();
            let prev_viewport = self.task_list_viewport_rect;
            let prev_content = self.task_list_content_rect;
            let viewport_h = if prev_viewport.h > 1.0 {
                prev_viewport.h
            } else {
                window_h
            };
            let total_h = total_content_height(total, selected_idx, unit_h, selected_h);
            let max_scroll = (total_h - viewport_h).max(0.0);

            let pointer_in_viewport = ui
                .pointer()
                .is_some_and(|(px, py)| prev_viewport.h > 1.0 && prev_viewport.contains(px, py));
            let wheel_dy = if pointer_in_viewport {
                ui.input().scroll
            } else {
                0.0
            };
            if wheel_dy.abs() > f32::EPSILON {
                self.pending_scroll_to_task = None;
            }

            let pending_target_idx = self.pending_scroll_to_task.and_then(|target_id| {
                self.tasks.iter().position(|item| item.task.id == target_id)
            });
            if pending_target_idx.is_none() && self.pending_scroll_to_task.is_some() {
                self.pending_scroll_to_task = None;
            }

            let ((content_rect, target_slot, scroll_resp), viewport_resp) =
                ui.column().fill().children_with_response(|ui| {
                    let ((content_rect, target_slot), scroll_resp) =
                        ui.scroll().fill().children_with_response(|ui| {
                            if !searching
                                && view == BuiltInView::Projects
                                && selected_project.is_none()
                            {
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
                                return (Rect::default(), None);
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
                                return (Rect::default(), None);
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
                                return (Rect::default(), None);
                            }

                            // Probe the scroll container's live top Y directly from CPUI's latest
                            // layout pass BEFORE computing the virtual slice. On scrollbar thumb
                            // drag frames, CPUI applies the drag in pass 1 and immediately runs
                            // settle pass 2, where `anchor_resp.rect().y` already equals
                            // `viewport.y - live_scroll_offset`, eliminating blank drag frames.
                            let (_, anchor_resp) =
                                ui.column().w_fill().h(0).children_with_response(|_| {});
                            let anchor_rect = anchor_resp.rect();
                            let raw_scroll_y = if prev_viewport.h > 1.0 && anchor_rect.w > 0.0 {
                                (prev_viewport.y - anchor_rect.y).max(0.0)
                            } else if prev_viewport.h > 1.0 && prev_content.h > 1.0 {
                                (prev_viewport.y - prev_content.y).max(0.0)
                            } else {
                                0.0
                            };
                            if (raw_scroll_y - self.last_task_list_scroll_y).abs() > 1.0
                                && ui.input().down
                            {
                                self.pending_scroll_to_task = None;
                            }
                            self.last_task_list_scroll_y = raw_scroll_y;

                            let mut effective_scroll_y =
                                (raw_scroll_y + wheel_dy).clamp(0.0, max_scroll);
                            let active_pending_idx = if self.pending_scroll_to_task.is_some() {
                                pending_target_idx
                            } else {
                                None
                            };
                            if let Some(target_idx) = active_pending_idx {
                                let target_top =
                                    row_top_y(target_idx, selected_idx, unit_h, selected_h);
                                let target_h =
                                    row_slot_height(target_idx, selected_idx, unit_h, selected_h);
                                let target_bot = target_top + target_h;
                                if target_top < effective_scroll_y {
                                    effective_scroll_y = (target_top - 8.0).clamp(0.0, max_scroll);
                                } else if target_bot > effective_scroll_y + viewport_h {
                                    effective_scroll_y =
                                        (target_bot - viewport_h + 24.0).clamp(0.0, max_scroll);
                                }
                            }

                            let virtual_window = compute_virtual_window(
                                total,
                                selected_idx,
                                effective_scroll_y,
                                viewport_h,
                                unit_h,
                                selected_h,
                                TASK_LIST_OVERSCAN_ROWS,
                            );

                            let mut target_slot: Option<(Response, f32)> = None;
                            let (_, content_resp) = ui
                                .column()
                                .w_fill()
                                .px(16)
                                .pt(2)
                                .pb(20)
                                .children_with_response(|ui| {
                                    if virtual_window.top_spacer_h > 0.0 {
                                        ui.container(
                                            Style::default()
                                                .w_fill()
                                                .h(virtual_window.top_spacer_h),
                                        );
                                    }

                                    for idx in virtual_window.start_idx..virtual_window.end_idx {
                                        let task_id = self.tasks[idx].task.id;
                                        let selected = self.selected_task_id == Some(task_id);
                                        let next_task_id =
                                            (idx + 1 < total).then(|| self.tasks[idx + 1].task.id);
                                        let next_selected = next_task_id.is_some()
                                            && self.selected_task_id == next_task_id;

                                        let (action, progress, slot_resp) = ui.key(task_id, |ui| {
                                            let progress = self
                                                .appear
                                                .progress(ui, AppearEntity::Task(task_id));
                                            let item = &self.tasks[idx];
                                            let (action, slot_resp) =
                                                ui.column().w_fill().children_with_response(|ui| {
                                                    let action = render_task_row(
                                                        ui,
                                                        palette,
                                                        item,
                                                        selected,
                                                        now_local,
                                                        self.due_soon_days,
                                                        progress,
                                                    );
                                                    if !selected
                                                        && !next_selected
                                                        && let Some(next_id) = next_task_id
                                                    {
                                                        let next_progress = self
                                                            .appear
                                                            .current_progress(AppearEntity::Task(
                                                                next_id,
                                                            ))
                                                            .unwrap_or(1.0);
                                                        let divider_alpha = progress
                                                            .min(next_progress)
                                                            .clamp(0.0, 1.0);
                                                        let divider_color =
                                                            palette.row_divider.alpha(
                                                                palette.row_divider.a
                                                                    * divider_alpha,
                                                            );
                                                        ui.row().w_fill().px(14).py(1).children(
                                                            |ui| {
                                                                ui.container(
                                                                    Style::default()
                                                                        .w_fill()
                                                                        .h(1)
                                                                        .bg(divider_color),
                                                                );
                                                            },
                                                        );
                                                    } else if next_task_id.is_some() {
                                                        ui.container(
                                                            Style::default().w_fill().h(2),
                                                        );
                                                    }
                                                    action
                                                });
                                            (action, progress, slot_resp)
                                        });
                                        if row_action.is_none() && action.is_some() {
                                            row_action = action;
                                        }

                                        let h = slot_resp.rect().h;
                                        if progress >= 1.0 && h.is_finite() && h > 10.0 {
                                            if selected && (50.0..=240.0).contains(&h) {
                                                measured_selected_h = Some(h);
                                            } else if !selected && (24.0..=120.0).contains(&h) {
                                                measured_unselected_h = Some(h);
                                            }
                                        }

                                        if pending_target_idx == Some(idx) {
                                            target_slot = Some((slot_resp, progress));
                                        }
                                    }

                                    if virtual_window.bottom_spacer_h > 0.0 {
                                        ui.container(
                                            Style::default()
                                                .w_fill()
                                                .h(virtual_window.bottom_spacer_h),
                                        );
                                    }
                                });
                            (content_resp.rect(), target_slot)
                        });
                    (content_rect, target_slot, scroll_resp)
                });

            self.task_list_viewport_rect = viewport_resp.rect();
            self.task_list_content_rect = content_rect;
            if let Some(h) = measured_unselected_h
                && (h - self.task_list_unselected_h).abs() > 1.0
            {
                self.task_list_unselected_h = h;
            }
            if let Some(h) = measured_selected_h
                && (h - self.task_list_selected_h).abs() > 1.0
            {
                self.task_list_selected_h = h;
            }

            if let Some((slot_resp, progress)) = target_slot {
                let r = slot_resp.rect();
                let vp = viewport_resp.rect();
                let visible_now = vp.h > 1.0
                    && r.h > 1.0
                    && r.y >= vp.y - 1.0
                    && r.y + r.h <= vp.y + vp.h + 1.0;
                if visible_now && progress >= 1.0 {
                    self.pending_scroll_to_task = None;
                } else if pending_target_idx.is_some_and(|i| i + 1 == total) {
                    ui.scroll_to_end(&scroll_resp);
                } else {
                    ui.scroll_into_view(&slot_resp);
                }
            }

            if empty_clear_search {
                clear_search_clicked = true;
            }

            // Enqueue task row actions to run after the inspector consumes same-frame input.
            if let Some(action) = row_action {
                self.deferred_shell_actions
                    .push(DeferredShellAction::TaskRow(action));
            }
        });

        if !rendered_stage_project_title {
            self.project_title_was_focused = false;
        }
        if !rendered_stage_project_note {
            self.project_note_was_focused = false;
        }
        if let Some((pid, new_title)) = edited_stage_project_title {
            self.sync_live_project_title(pid, new_title);
        }
        if let Some((pid, new_note)) = edited_stage_project_note {
            self.sync_live_project_note(pid, new_note);
        }

        // Enqueue stage header & CTA actions to run after the inspector consumes same-frame input.
        if dismiss_error {
            self.last_error = None;
        }
        if clear_search_clicked {
            self.deferred_shell_actions
                .push(DeferredShellAction::ClearSearch);
        }
        if inspect_project_req {
            self.deferred_shell_actions
                .push(DeferredShellAction::InspectProject);
        }
        if let Some((pid, _)) = start_edit_project_title {
            self.deferred_shell_actions
                .push(DeferredShellAction::StartEditProjectTitle(pid));
        }
        if let Some(pid) = commit_project_title {
            self.deferred_shell_actions
                .push(DeferredShellAction::CommitProjectTitle(pid));
        }
        if cancel_project_title {
            self.deferred_shell_actions
                .push(DeferredShellAction::CancelProjectTitle);
        }
        if let Some((pid, _)) = start_edit_project_note {
            self.deferred_shell_actions
                .push(DeferredShellAction::StartEditProjectNote(pid));
        }
        if let Some(pid) = commit_project_note {
            self.deferred_shell_actions
                .push(DeferredShellAction::CommitProjectNote(pid));
        }
        if cancel_project_note {
            self.deferred_shell_actions
                .push(DeferredShellAction::CancelProjectNote);
        }
        if let Some((pid, status)) = set_project_status_req {
            self.deferred_shell_actions
                .push(DeferredShellAction::SetProjectStatus(pid, status));
        }
        if let Some(pid) = toggle_project_flag_req {
            self.deferred_shell_actions
                .push(DeferredShellAction::ToggleProjectFlag(pid));
        }
        if let Some(tid) = toggle_tag_status_req {
            self.deferred_shell_actions
                .push(DeferredShellAction::ToggleTagStatus(tid));
        }
        if let Some(folder_opt) = cta_create_project_in {
            self.deferred_shell_actions
                .push(DeferredShellAction::CtaCreateProject(folder_opt));
        }
        if let Some(parent_opt) = cta_create_folder_in {
            self.deferred_shell_actions
                .push(DeferredShellAction::CtaCreateFolder(parent_opt));
        }
        if cta_create_root_tag {
            self.deferred_shell_actions
                .push(DeferredShellAction::CtaCreateRootTag);
        }
        if move_up_clicked {
            self.deferred_shell_actions
                .push(DeferredShellAction::MoveSelectedTaskUp);
        }
        if move_down_clicked {
            self.deferred_shell_actions
                .push(DeferredShellAction::MoveSelectedTaskDown);
        }
        if delete_clicked {
            self.deferred_shell_actions
                .push(DeferredShellAction::DeleteSelectedTask);
        }
    }

    fn render_inspector(&mut self, ui: &mut Ui<'_>, palette: &Palette, now_local: NaiveDateTime) {
        let context_project_id = {
            let selected_task = self
                .selected_task_id
                .and_then(|id| self.tasks.iter().find(|item| item.task.id == id));
            if let Some(item) = selected_task
                && let Some(pid) = item.task.project_id
            {
                self.all_projects
                    .iter()
                    .find(|s| s.project.id == pid)
                    .map(|s| s.project.id)
            } else if !self.is_searching() && self.active_view == BuiltInView::Projects {
                self.selected_project_id.and_then(|pid| {
                    self.projects
                        .iter()
                        .find(|s| s.project.id == pid)
                        .map(|s| s.project.id)
                })
            } else if !self.is_searching() && self.active_view == BuiltInView::Review {
                self.selected_review_project_id.and_then(|pid| {
                    self.all_projects
                        .iter()
                        .find(|s| s.project.id == pid)
                        .map(|s| s.project.id)
                })
            } else {
                None
            }
        };

        // If the inspector is binding to `context_project_id` for the first time while a
        // main-stage or outline inline editor already holds unsaved edits for that project,
        // initialize the inspector draft from that single latest truth.
        if let Some(pid) = context_project_id
            && self.inspector.project_drafts.project_id != Some(pid)
            && let Some(summary) = self.all_projects.iter().find(|s| s.project.id == pid)
        {
            let project = summary.project.clone();
            self.inspector.project_drafts.sync_from(&project);
            let (title_draft, _, title_seq) = self.current_project_title_draft_and_baseline(pid);
            if title_seq > 0 {
                self.inspector.project_drafts.sync_external_title_draft(
                    pid,
                    &title_draft,
                    title_seq,
                );
            }
            let (note_draft, _, note_seq) = self.current_project_note_draft_and_baseline(pid);
            if note_seq > 0 {
                self.inspector
                    .project_drafts
                    .sync_external_note_draft(pid, &note_draft, note_seq);
            }
        }

        let prev_proj_title = context_project_id
            .filter(|&pid| self.inspector.project_drafts.project_id == Some(pid))
            .map(|_| self.inspector.project_drafts.title.clone());
        let prev_proj_note = context_project_id
            .filter(|&pid| self.inspector.project_drafts.project_id == Some(pid))
            .map(|_| self.inspector.project_drafts.note.clone());

        let selected_task = self
            .selected_task_id
            .and_then(|id| self.tasks.iter().find(|item| item.task.id == id));
        let context_project = context_project_id
            .and_then(|pid| self.all_projects.iter().find(|s| s.project.id == pid));

        let (can_indent_selected_task, can_outdent_selected_task) = match selected_task {
            Some(item) => {
                let can_outdent = item.task.parent_task_id.is_some();
                let idx = self.tasks.iter().position(|t| t.task.id == item.task.id);
                let has_prev_sibling = idx.is_some_and(|i| {
                    self.tasks[..i].iter().any(|prev| {
                        prev.task.project_id == item.task.project_id
                            && prev.task.parent_task_id == item.task.parent_task_id
                    })
                });
                let can_indent = has_prev_sibling
                    && usize::try_from(item.depth).unwrap_or(usize::MAX) + 1 < MAX_HIERARCHY_DEPTH;
                (can_indent, can_outdent)
            }
            None => (false, false),
        };

        let ctx = InspectorRenderContext {
            selected_task,
            context_project,
            all_projects: &self.all_projects,
            folders: &self.folders,
            tags: &self.tags,
            counts: &self.counts,
            journal_mode: &self.journal_mode,
            now_local,
            due_soon_days: self.due_soon_days,
            can_indent_selected_task,
            can_outdent_selected_task,
        };
        let actions =
            render_inspector_panel(ui, palette, &mut self.inspector, &mut self.text_edit, &ctx);

        // Immediately propagate any live inspector edit of the project's title or note to all
        // competing inline editors (main stage / outline) with a strictly increasing `edit_seq`.
        if let Some(pid) = context_project_id
            && self.inspector.project_drafts.project_id == Some(pid)
        {
            if let Some(prev) = prev_proj_title
                && self.inspector.project_drafts.title != prev
            {
                let next_title = self.inspector.project_drafts.title.clone();
                self.sync_live_project_title(pid, next_title);
            }
            if let Some(prev) = prev_proj_note
                && self.inspector.project_drafts.note != prev
            {
                let next_note = self.inspector.project_drafts.note.clone();
                self.sync_live_project_note(pid, next_note);
            }
        }

        if !actions.is_empty() {
            let (needs_repaint, _) = self.apply_inspector_actions(actions, false);
            if needs_repaint {
                ui.request_repaint();
            }
        }
    }

    /// Executes deferred toolbar, rail, outline, and stage mouse/click actions strictly AFTER all
    /// inputs on the frame (including the right-hand inspector) have consumed same-frame text/IME
    /// events.
    fn execute_deferred_shell_actions(&mut self, ui: &mut Ui<'_>) {
        let actions = std::mem::take(&mut self.deferred_shell_actions);
        if actions.is_empty() {
            return;
        }
        for action in actions {
            match action {
                DeferredShellAction::ToggleSidebar => {
                    self.toggle_sidebar();
                }
                DeferredShellAction::GoBack => {
                    self.go_back();
                }
                DeferredShellAction::GoForward => {
                    self.go_forward();
                }
                DeferredShellAction::SetViewFilter(filter) => {
                    self.set_view_filter(filter);
                }
                DeferredShellAction::SetDueSoonDays(days) => {
                    let _ = self.set_due_soon_days(days);
                }
                DeferredShellAction::ReportError(msg) => {
                    self.last_error = Some(msg);
                }
                DeferredShellAction::RequestDataExport => {
                    self.request_data_export(ui);
                }
                DeferredShellAction::RequestDataImport => {
                    self.request_data_import(ui);
                }
                DeferredShellAction::CreateNewAction => {
                    let _ = self.create_new_action();
                }
                DeferredShellAction::RequestFocusQuickEntry => {
                    self.request_focus_quick_entry();
                }
                DeferredShellAction::ToggleInspector => {
                    self.toggle_inspector();
                }
                DeferredShellAction::SyncSearchQuery => {
                    if self.search_query != self.last_synced_search_query {
                        if self.flush_pending_edits() {
                            self.last_synced_search_query = self.search_query.clone();
                            self.reset_task_list_scroll_cache();
                            self.appear.clear_tasks();
                            self.reload_current_view_recording_error();
                        } else {
                            self.search_query = self.last_synced_search_query.clone();
                        }
                    }
                }
                DeferredShellAction::NavigateView(view) => {
                    let _ = self.navigate_to_view(view);
                }
                DeferredShellAction::Refresh => {
                    let _ = self.refresh();
                }
                DeferredShellAction::OpenOutlineEditor(mode) => {
                    self.open_outline_editor(mode);
                }
                DeferredShellAction::SubmitOutlineEditor => {
                    let _ = self.submit_outline_editor();
                }
                DeferredShellAction::CancelOutlineEditor => {
                    if let Some(editor) = &self.outline_editor
                        && let OutlineEditorMode::RenameProject { project_id } = editor.mode
                    {
                        let baseline = editor.opened_snapshot.clone();
                        let seq = editor.edit_seq;
                        if self.inspector.project_drafts.project_id == Some(project_id)
                            && self.inspector.project_drafts.title_edit_seq <= seq
                        {
                            self.inspector.project_drafts.reset_title(&baseline);
                        }
                        if self.editing_project_title == Some(project_id)
                            && self.project_title_edit_seq <= seq
                        {
                            self.project_title_draft = baseline;
                        }
                    }
                    self.cancel_outline_editor();
                    self.last_error = None;
                }
                DeferredShellAction::MoveFolderUp(fid) => {
                    let _ = self.move_folder_up(fid);
                }
                DeferredShellAction::MoveFolderDown(fid) => {
                    let _ = self.move_folder_down(fid);
                }
                DeferredShellAction::DeleteFolder(fid) => {
                    let _ = self.soft_delete_folder(fid);
                }
                DeferredShellAction::ToggleProjectFlag(pid) => {
                    let _ = self.toggle_project_flagged(pid);
                }
                DeferredShellAction::MoveProjectUp(pid) => {
                    let _ = self.move_project_up(pid);
                }
                DeferredShellAction::MoveProjectDown(pid) => {
                    let _ = self.move_project_down(pid);
                }
                DeferredShellAction::DeleteProject(pid) => {
                    let _ = self.soft_delete_project(pid);
                }
                DeferredShellAction::ProjectOutline(row_action) => match row_action {
                    ProjectOutlineAction::SelectFolder(fid) => self.select_folder(fid),
                    ProjectOutlineAction::SelectProject(pid) => self.select_project(pid),
                    ProjectOutlineAction::ToggleFolderCollapsed(fid) => {
                        self.toggle_folder_collapsed(fid);
                    }
                },
                DeferredShellAction::ToggleTagStatus(tid) => {
                    let _ = self.toggle_tag_status(tid);
                }
                DeferredShellAction::MoveTagUp(tid) => {
                    let _ = self.move_tag_up(tid);
                }
                DeferredShellAction::MoveTagDown(tid) => {
                    let _ = self.move_tag_down(tid);
                }
                DeferredShellAction::DeleteTag(tid) => {
                    let _ = self.soft_delete_tag(tid);
                }
                DeferredShellAction::TagOutline(row_action) => match row_action {
                    TagOutlineAction::SelectTag(tid) => self.select_tag(tid),
                    TagOutlineAction::ToggleTagCollapsed(tid) => self.toggle_tag_collapsed(tid),
                },
                DeferredShellAction::SubmitQuickCapture => {
                    let _ = self.submit_quick_capture();
                }
                DeferredShellAction::TaskRow(row_action) => match row_action {
                    TaskRowAction::Select(id) => {
                        if self.selected_task_id != Some(id) {
                            if self.flush_pending_edits() {
                                self.selected_task_id = Some(id);
                                self.inspector.inspect_project_override = false;
                            }
                        } else {
                            self.inspector.inspect_project_override = false;
                        }
                    }
                    TaskRowAction::OpenInspectorField(id, field) => {
                        let switched_ok = if self.selected_task_id != Some(id) {
                            if self.flush_pending_edits() {
                                self.selected_task_id = Some(id);
                                true
                            } else {
                                false
                            }
                        } else {
                            true
                        };
                        if switched_ok {
                            self.show_inspector = true;
                            self.inspector.inspect_project_override = false;
                            self.inspector.focus_request = Some(field);
                        }
                    }
                    TaskRowAction::ToggleComplete(id) => {
                        let _ = self.toggle_task_completion(id);
                    }
                    TaskRowAction::ToggleFlag(id) => {
                        let _ = self.toggle_task_flagged(id);
                    }
                },
                DeferredShellAction::ClearSearch => {
                    self.clear_search();
                }
                DeferredShellAction::SetSearchScope(scope) => {
                    self.set_search_scope(scope);
                }
                DeferredShellAction::Forecast(forecast_action) => match forecast_action {
                    ForecastUiAction::SetFilter(filter) => {
                        self.forecast_filter = filter;
                        self.forecast_model.filter = filter;
                        self.forecast_ui_state.reset_scroll();
                    }
                    ForecastUiAction::ToggleShowDeferred => {
                        self.forecast_show_deferred = !self.forecast_show_deferred;
                        self.forecast_model.show_deferred = self.forecast_show_deferred;
                    }
                    ForecastUiAction::SelectTask(id) => {
                        if self.selected_task_id != Some(id) {
                            if self.flush_pending_edits() {
                                self.selected_task_id = Some(id);
                                self.forecast_model.selected_task_id = Some(id);
                                self.inspector.inspect_project_override = false;
                            }
                        } else {
                            self.inspector.inspect_project_override = false;
                        }
                    }
                    ForecastUiAction::ToggleComplete(id) => {
                        let _ = self.toggle_task_completion(id);
                    }
                    ForecastUiAction::ToggleFlag(id) => {
                        let _ = self.toggle_task_flagged(id);
                    }
                    ForecastUiAction::CreateTaskDueOn(date) => {
                        let _ = self.create_task_due_on(date);
                    }
                    ForecastUiAction::OpenInspectorField { task_id, field } => {
                        let switched_ok = if self.selected_task_id != Some(task_id) {
                            if self.flush_pending_edits() {
                                self.selected_task_id = Some(task_id);
                                self.forecast_model.selected_task_id = Some(task_id);
                                true
                            } else {
                                false
                            }
                        } else {
                            true
                        };
                        if switched_ok {
                            self.show_inspector = true;
                            self.inspector.inspect_project_override = false;
                            self.inspector.focus_request = match field {
                                ForecastInspectorField::Title => Some(InspectorFocusRequest::Title),
                                ForecastInspectorField::Project => {
                                    Some(InspectorFocusRequest::Project)
                                }
                                ForecastInspectorField::Tags => Some(InspectorFocusRequest::Tags),
                                ForecastInspectorField::Note => Some(InspectorFocusRequest::Note),
                                ForecastInspectorField::Schedule => None,
                            };
                        }
                    }
                },
                DeferredShellAction::Review(review_action) => match review_action {
                    ReviewUiAction::SelectProject(pid) => {
                        if self.flush_pending_edits() {
                            self.selected_review_project_id = Some(pid);
                            self.selected_task_id = None;
                            self.inspector.inspect_project_override = false;
                            self.appear.clear_tasks();
                            self.reload_current_view_recording_error();
                        }
                    }
                    ReviewUiAction::ToggleOutlineMode => {
                        if self.flush_pending_edits() {
                            self.review_outline_mode = self.review_outline_mode.toggled();
                            self.review_model.outline_mode = self.review_outline_mode;
                            let visible_ids: Vec<Uuid> = self
                                .review_model
                                .visible_outline_projects()
                                .into_iter()
                                .map(|p| p.project_id)
                                .collect();
                            let needs_reload = self
                                .selected_review_project_id
                                .is_none_or(|pid| !visible_ids.contains(&pid));
                            if needs_reload {
                                self.selected_review_project_id = visible_ids.first().copied();
                                self.selected_task_id = None;
                                self.reload_current_view_recording_error();
                            }
                        }
                    }
                    ReviewUiAction::SetReviewInterval { project_id, days } => {
                        let _ = self
                            .set_project_review_interval(project_id, (days > 0).then_some(days));
                    }
                    ReviewUiAction::MarkReviewed(project_id) => {
                        let _ = self.mark_project_reviewed(project_id);
                    }
                    ReviewUiAction::SetProjectStatus { project_id, status } => {
                        let _ = self.set_project_status(project_id, status);
                    }
                    ReviewUiAction::CreateNextActionInProject { project_id, title } => {
                        let _ = self.create_next_action_in_project(project_id, title);
                    }
                    ReviewUiAction::SelectTask(task_id) => {
                        if self.selected_task_id != Some(task_id) {
                            if self.flush_pending_edits() {
                                self.selected_task_id = Some(task_id);
                                self.review_model.selected_task_id = Some(task_id);
                                self.inspector.inspect_project_override = false;
                            }
                        } else {
                            self.inspector.inspect_project_override = false;
                        }
                    }
                    ReviewUiAction::ToggleTaskComplete(task_id) => {
                        let _ = self.toggle_task_completion(task_id);
                    }
                    ReviewUiAction::ToggleTaskFlag(task_id) => {
                        let _ = self.toggle_task_flagged(task_id);
                    }
                },
                DeferredShellAction::Search(search_action) => match search_action {
                    SearchUiAction::SetScope(scope) => {
                        self.set_search_scope(scope);
                    }
                    SearchUiAction::ClearSearch => {
                        self.clear_search();
                    }
                    SearchUiAction::JumpToProject(pid) => {
                        let _ = self.jump_to_project(pid);
                    }
                    SearchUiAction::JumpToTag(tid) => {
                        let _ = self.jump_to_tag(tid);
                    }
                    SearchUiAction::SelectTask(tid) => {
                        if self.selected_task_id != Some(tid) {
                            if self.flush_pending_edits() {
                                self.selected_task_id = Some(tid);
                                self.inspector.inspect_project_override = false;
                            }
                        } else {
                            self.inspector.inspect_project_override = false;
                        }
                    }
                    SearchUiAction::JumpToTaskContext(tid) => {
                        let _ = self.jump_to_task_context(tid);
                    }
                    SearchUiAction::ToggleTaskComplete(tid) => {
                        let _ = self.toggle_task_completion(tid);
                    }
                    SearchUiAction::ToggleTaskFlag(tid) => {
                        let _ = self.toggle_task_flagged(tid);
                    }
                },
                DeferredShellAction::Notification(notif_action) => {
                    let now_local = self.now_local();
                    self.handle_notification_action(notif_action, now_local);
                }
                DeferredShellAction::InspectProject => {
                    if self.flush_pending_edits() {
                        self.show_inspector = true;
                        self.inspector.inspect_project_override = true;
                    }
                }
                DeferredShellAction::StartEditProjectTitle(pid) => {
                    self.start_edit_project_title(pid);
                }
                DeferredShellAction::CommitProjectTitle(pid) => {
                    let next_title = self.project_title_draft.trim().to_string();
                    if self.rename_project(pid, next_title) {
                        self.clear_project_title_inline_editor();
                    }
                }
                DeferredShellAction::CancelProjectTitle => {
                    self.cancel_stage_project_title_edit();
                }
                DeferredShellAction::StartEditProjectNote(pid) => {
                    self.start_edit_project_note(pid);
                }
                DeferredShellAction::CommitProjectNote(pid) => {
                    let next_note = self.project_note_draft.clone();
                    if self.update_project_note(pid, next_note) {
                        self.clear_project_note_inline_editor();
                    }
                }
                DeferredShellAction::CancelProjectNote => {
                    self.cancel_stage_project_note_edit();
                }
                DeferredShellAction::SetProjectStatus(pid, status) => {
                    let _ = self.set_project_status(pid, status);
                }
                DeferredShellAction::CtaCreateProject(folder_opt) => {
                    self.show_sidebar = true;
                    self.open_outline_editor(OutlineEditorMode::CreateProject {
                        folder_id: folder_opt,
                    });
                }
                DeferredShellAction::CtaCreateFolder(parent_opt) => {
                    self.show_sidebar = true;
                    self.open_outline_editor(OutlineEditorMode::CreateFolder {
                        parent_folder_id: parent_opt,
                    });
                }
                DeferredShellAction::CtaCreateRootTag => {
                    self.show_sidebar = true;
                    self.open_outline_editor(OutlineEditorMode::CreateTag {
                        parent_tag_id: None,
                    });
                }
                DeferredShellAction::MoveSelectedTaskUp => {
                    let _ = self.move_selected_task_up();
                }
                DeferredShellAction::MoveSelectedTaskDown => {
                    let _ = self.move_selected_task_down();
                }
                DeferredShellAction::DeleteSelectedTask => {
                    let _ = self.soft_delete_selected_task();
                }
            }
        }
        ui.request_repaint();
    }
}

fn task_availability_badge(item: &TaskItemView) -> Option<AvailabilityBadgeKind> {
    match item.availability {
        TaskAvailability::Completed | TaskAvailability::Dropped => None,
        TaskAvailability::Blocked => match item.block_reason {
            Some(BlockReason::Deferred) => item
                .effective
                .effective_defer_at
                .as_ref()
                .map(AvailabilityBadgeKind::deferred_from_schedule),
            Some(BlockReason::SequentialOrder) => Some(AvailabilityBadgeKind::WaitingOnPreceding),
            Some(BlockReason::ProjectOnHold) => Some(AvailabilityBadgeKind::ProjectOnHold),
            Some(BlockReason::TagOnHold) => Some(AvailabilityBadgeKind::TagOnHold),
            Some(BlockReason::HasIncompleteSubtasks) => {
                let remaining = item
                    .subtask_count
                    .saturating_sub(item.completed_subtask_count)
                    .max(1) as usize;
                Some(AvailabilityBadgeKind::ActionGroupContainer {
                    remaining_children: remaining,
                })
            }
            Some(BlockReason::ProjectClosed | BlockReason::AncestorClosed) | None => None,
        },
        TaskAvailability::Available => {
            if item.is_next_action
                && (item.task.project_id.is_some() || item.task.parent_task_id.is_some())
            {
                Some(AvailabilityBadgeKind::NextAction)
            } else {
                None
            }
        }
    }
}

fn render_task_row(
    ui: &mut Ui<'_>,
    palette: &Palette,
    item: &TaskItemView,
    selected: bool,
    now_local: NaiveDateTime,
    due_soon_days: u32,
    appear_progress: f32,
) -> Option<TaskRowAction> {
    let task = &item.task;
    let status = task.lifecycle_status();
    let is_closed = status != TaskLifecycleStatus::Active;
    let is_blocked = item.availability == TaskAvailability::Blocked;
    let urgency = task_urgency(item, now_local, due_soon_days);
    let has_note = first_note_line(task.note.as_deref()).is_some();
    let indent_px = (item.depth.min(8) as f32) * 18.0;
    let availability_badge = task_availability_badge(item);
    let repeat_spec = task
        .repeat_rule
        .as_ref()
        .map(RepeatRuleSpec::from_core_rule);

    let spec = if selected {
        AppearSpec::TASK_SELECTED
    } else {
        AppearSpec::TASK_UNSELECTED
    };

    appear_reveal(ui, appear_progress, spec, |ui, anim| {
        let mut action: Option<TaskRowAction> = None;

        if selected {
            let (bubble_clicked, card_resp) = ui
                .column()
                .w_fill()
                .pl(14.0 + indent_px)
                .pr(14)
                .py(anim.py)
                .gap(anim.gap)
                .bg(palette.selected_card_bg)
                .rounded(8)
                .when(anim.animating, |s| s.offset(0.0, anim.offset_y))
                .children_with_response(|ui| {
                    let mut bubble = false;

                    // Row 1: completion circle + bold title + availability badge + note indicator + flag button
                    ui.row().w_fill().gap(10).items_center().children(|ui| {
                        if completion_circle_button(
                            ui,
                            palette,
                            task,
                            item.effective.effective_flagged,
                            urgency,
                        ) {
                            action = Some(TaskRowAction::ToggleComplete(task.id));
                        }

                        let title_color = if is_closed {
                            palette.selected_placeholder_fg
                        } else if is_blocked {
                            palette.selected_meta_fg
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
                        } else if let Some(badge) = &availability_badge {
                            bubble |=
                                render_availability_badge_with_palette(ui, palette, badge, true);
                        }

                        if !task.flagged && item.effective.inherited_flagged {
                            bubble |= inherited_flag_chip(
                                ui,
                                palette,
                                true,
                                item.effective.flag_inheritance_source,
                            );
                        }

                        if note_indicator_icon(ui, palette, has_note, true) {
                            bubble = true;
                        }

                        if flag_button(ui, palette, task, &item.effective) {
                            action = Some(TaskRowAction::ToggleFlag(task.id));
                        }
                    });

                    // Row 2: inline compact metadata (project, tags, estimate, repeat, due/defer dates)
                    ui.flow()
                        .w_fill()
                        .pl(32)
                        .gap_x(10)
                        .gap_y(3)
                        .items_center()
                        .children(|ui| {
                            let (proj_label, proj_color) = match item.project_title.as_deref() {
                                Some(title) => (title, palette.selected_meta_fg),
                                None => ("项目", palette.selected_placeholder_fg),
                            };
                            if clickable_meta_inline_item(
                                ui,
                                palette,
                                IconName::Folders,
                                proj_label,
                                proj_color,
                                false,
                                "点击在右侧检查器中设置所属项目",
                            ) {
                                action = Some(TaskRowAction::OpenInspectorField(
                                    task.id,
                                    InspectorFocusRequest::Project,
                                ));
                            }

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
                            if clickable_meta_inline_item(
                                ui,
                                palette,
                                IconName::Tag,
                                &tags_label,
                                tags_color,
                                false,
                                "点击在右侧检查器中管理任务标签",
                            ) {
                                action = Some(TaskRowAction::OpenInspectorField(
                                    task.id,
                                    InspectorFocusRequest::Tags,
                                ));
                            }

                            if let Some(mins) = task.estimated_minutes {
                                let formatted = format_duration_short(mins);
                                bubble |= meta_inline_item(
                                    ui,
                                    IconName::Timer,
                                    &formatted,
                                    palette.selected_meta_fg,
                                    false,
                                );
                            }

                            if let Some(spec) = &repeat_spec {
                                bubble |= render_repeat_chip_with_palette(ui, palette, spec, true);
                            }

                            let ref_year = now_local.year();
                            if let Some(due) = &item.effective.effective_due_at {
                                let formatted = format_compact_schedule(due, "23:59", ref_year);
                                match urgency {
                                    TaskUrgency::Overdue => {
                                        bubble |= meta_inline_item(
                                            ui,
                                            IconName::Calendar,
                                            &formatted,
                                            palette.overdue,
                                            true,
                                        );
                                    }
                                    TaskUrgency::DueSoon => {
                                        bubble |= due_soon_schedule_chip(
                                            ui, palette, &formatted, true, true,
                                        );
                                    }
                                    TaskUrgency::None => {
                                        bubble |= meta_inline_item(
                                            ui,
                                            IconName::Calendar,
                                            &formatted,
                                            palette.selected_meta_fg,
                                            false,
                                        );
                                    }
                                }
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

                    // Row 3: clickable first note line preview or muted placeholder "添加备注"
                    let (_, note_row_resp) = ui
                        .row()
                        .w_fill()
                        .pl(32)
                        .pr(4)
                        .py(1)
                        .rounded(4)
                        .hover(|s| s.bg(palette.toolbar_active_fg.alpha(0.08)))
                        .children_with_response(|ui| {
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
                    if note_row_resp.hovered() {
                        ui.set_cursor(CursorIcon::Pointer);
                    }
                    ui.tooltip(&note_row_resp, "点击在右侧检查器中编辑备注");
                    if note_row_resp.clicked() && action.is_none() {
                        action = Some(TaskRowAction::OpenInspectorField(
                            task.id,
                            InspectorFocusRequest::Note,
                        ));
                    }

                    bubble
                });

            if action.is_none() && (card_resp.clicked() || bubble_clicked) {
                action = Some(TaskRowAction::Select(task.id));
            }
            let row_h = card_resp.rect().h;
            (action, row_h)
        } else {
            let (bubble_clicked, row_resp) = ui
                .column()
                .w_fill()
                .pl(14.0 + indent_px)
                .pr(14)
                .py(anim.py)
                .rounded(8)
                .when(anim.animating, |s| s.offset(0.0, anim.offset_y))
                .hover(|s| s.bg(palette.row_hover))
                .children_with_response(|ui| {
                    let mut bubble = false;
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        if completion_circle_button(
                            ui,
                            palette,
                            task,
                            item.effective.effective_flagged,
                            urgency,
                        ) {
                            action = Some(TaskRowAction::ToggleComplete(task.id));
                        }

                        let title_color = if is_closed || is_blocked {
                            palette.text_muted
                        } else {
                            palette.text_primary
                        };
                        ui.text(&task.title)
                            .text_size(14)
                            .text_color(title_color)
                            .w_fill()
                            .truncate();

                        if !is_closed && let Some(badge) = &availability_badge {
                            bubble |=
                                render_availability_badge_with_palette(ui, palette, badge, false);
                        }

                        if !is_closed && let Some(spec) = &repeat_spec {
                            bubble |= render_repeat_chip_with_palette(ui, palette, spec, false);
                        }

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
                            match urgency {
                                TaskUrgency::Overdue => {
                                    ui.text(&formatted)
                                        .text_size(12)
                                        .font_semibold()
                                        .text_color(palette.overdue);
                                }
                                TaskUrgency::DueSoon => {
                                    bubble |= due_soon_schedule_chip(
                                        ui, palette, &formatted, false, false,
                                    );
                                }
                                TaskUrgency::None => {
                                    ui.text(&formatted)
                                        .text_size(12)
                                        .text_color(palette.text_muted);
                                }
                            }
                        }

                        if !task.flagged && item.effective.inherited_flagged {
                            bubble |= inherited_flag_chip(
                                ui,
                                palette,
                                false,
                                item.effective.flag_inheritance_source,
                            );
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
            let row_h = row_resp.rect().h;
            (action, row_h)
        }
    })
}

/// Virtualized slice geometry for the main-stage task list.
#[derive(Debug, Clone, Copy, PartialEq)]
struct VirtualWindow {
    start_idx: usize,
    end_idx: usize,
    top_spacer_h: f32,
    bottom_spacer_h: f32,
}

fn row_slot_height(idx: usize, selected_idx: Option<usize>, unit_h: f32, selected_h: f32) -> f32 {
    if selected_idx == Some(idx) {
        selected_h
    } else {
        unit_h
    }
}

fn row_top_y(idx: usize, selected_idx: Option<usize>, unit_h: f32, selected_h: f32) -> f32 {
    match selected_idx {
        Some(s) if idx > s => (idx - 1) as f32 * unit_h + selected_h,
        _ => idx as f32 * unit_h,
    }
}

fn total_content_height(
    total: usize,
    selected_idx: Option<usize>,
    unit_h: f32,
    selected_h: f32,
) -> f32 {
    if total == 0 {
        return 0.0;
    }
    row_top_y(total, selected_idx, unit_h, selected_h)
}

fn index_at_y(
    y: f32,
    total: usize,
    selected_idx: Option<usize>,
    unit_h: f32,
    selected_h: f32,
) -> usize {
    if total == 0 || y <= 0.0 {
        return 0;
    }
    let unit_h = unit_h.max(1.0);
    let selected_h = selected_h.max(1.0);
    match selected_idx {
        Some(s) => {
            let sel_top = s as f32 * unit_h;
            let sel_bot = sel_top + selected_h;
            if y < sel_top {
                ((y / unit_h).floor() as usize).min(s)
            } else if y < sel_bot {
                s
            } else {
                let after = ((y - sel_bot) / unit_h).floor() as usize;
                (s + 1 + after).min(total.saturating_sub(1))
            }
        }
        None => ((y / unit_h).floor() as usize).min(total.saturating_sub(1)),
    }
}

fn compute_virtual_window(
    total: usize,
    selected_idx: Option<usize>,
    scroll_y: f32,
    viewport_h: f32,
    unit_h: f32,
    selected_h: f32,
    overscan: usize,
) -> VirtualWindow {
    if total == 0 {
        return VirtualWindow {
            start_idx: 0,
            end_idx: 0,
            top_spacer_h: 0.0,
            bottom_spacer_h: 0.0,
        };
    }
    let unit_h = unit_h.max(1.0);
    let selected_h = selected_h.max(1.0);
    let viewport_h = viewport_h.max(unit_h);
    let total_h = total_content_height(total, selected_idx, unit_h, selected_h);
    let clamped_scroll = scroll_y.clamp(0.0, (total_h - viewport_h).max(0.0));

    let first_vis = index_at_y(clamped_scroll, total, selected_idx, unit_h, selected_h);
    let last_vis = index_at_y(
        clamped_scroll + viewport_h,
        total,
        selected_idx,
        unit_h,
        selected_h,
    );

    let start_idx = first_vis.saturating_sub(overscan);
    let end_idx = (last_vis + 1 + overscan).min(total);
    let top_spacer_h = row_top_y(start_idx, selected_idx, unit_h, selected_h);
    let bottom_spacer_h = (total_h - row_top_y(end_idx, selected_idx, unit_h, selected_h)).max(0.0);

    VirtualWindow {
        start_idx,
        end_idx,
        top_spacer_h,
        bottom_spacer_h,
    }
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

impl FoveaApp {
    /// Applies a single unconsumed click from a minimized-close stream to `field`'s live draft
    /// inside its native CPUI `ShadowEditor` so subsequent post-click edits land at the exact
    /// clicked caret.
    fn apply_unconsumed_click_to_draft(
        &mut self,
        field: TextFieldKey,
        logical_pt: (f32, f32),
        shift: bool,
    ) {
        match field {
            TextFieldKey::Search => {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.search_query,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::QuickCapture => {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.quick_capture_draft,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::InspectorTaskTitle(tid)
                if self.show_inspector && self.inspector.task_drafts.task_id == Some(tid) =>
            {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.inspector.task_drafts.title,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::InspectorTaskDefer(tid)
                if self.show_inspector && self.inspector.task_drafts.task_id == Some(tid) =>
            {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.inspector.task_drafts.defer_text,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::InspectorTaskDue(tid)
                if self.show_inspector && self.inspector.task_drafts.task_id == Some(tid) =>
            {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.inspector.task_drafts.due_text,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::InspectorTaskEstimate(tid)
                if self.show_inspector && self.inspector.task_drafts.task_id == Some(tid) =>
            {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.inspector.task_drafts.estimate_text,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::InspectorTaskNote(tid)
                if self.show_inspector && self.inspector.task_drafts.task_id == Some(tid) =>
            {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.inspector.task_drafts.note,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::InspectorTaskTagInput(tid)
                if self.show_inspector && self.inspector.task_drafts.task_id == Some(tid) =>
            {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.inspector.task_drafts.new_tag_draft,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::InspectorProjectTitle(pid)
                if self.show_inspector && self.inspector.project_drafts.project_id == Some(pid) =>
            {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.inspector.project_drafts.title,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::InspectorProjectDefer(pid)
                if self.show_inspector && self.inspector.project_drafts.project_id == Some(pid) =>
            {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.inspector.project_drafts.defer_text,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::InspectorProjectDue(pid)
                if self.show_inspector && self.inspector.project_drafts.project_id == Some(pid) =>
            {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.inspector.project_drafts.due_text,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::InspectorProjectNote(pid)
                if self.show_inspector && self.inspector.project_drafts.project_id == Some(pid) =>
            {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.inspector.project_drafts.note,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::StageProjectTitle(pid) if self.editing_project_title == Some(pid) => {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.project_title_draft,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::StageProjectNote(pid) if self.editing_project_note == Some(pid) => {
                self.text_edit.apply_unconsumed_click_to_field(
                    field,
                    &mut self.project_note_draft,
                    logical_pt,
                    shift,
                );
            }
            TextFieldKey::OutlineEditor => {
                if let Some(editor) = self.outline_editor.as_mut() {
                    self.text_edit.apply_unconsumed_click_to_field(
                        field,
                        &mut editor.draft,
                        logical_pt,
                        shift,
                    );
                }
            }
            _ => {}
        }
    }

    /// Applies a contiguous batch of unconsumed edit events to `field`'s live draft through its
    /// native CPUI `ShadowEditor` and syncs any competing multi-editor project drafts.
    fn apply_unconsumed_events_to_draft(&mut self, field: TextFieldKey, events: &[TextEditEvent]) {
        if events.is_empty() {
            return;
        }
        match field {
            TextFieldKey::Search => {
                let _ = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.search_query,
                    events,
                );
            }
            TextFieldKey::QuickCapture => {
                let _ = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.quick_capture_draft,
                    events,
                );
            }
            TextFieldKey::InspectorTaskTitle(tid)
                if self.show_inspector && self.inspector.task_drafts.task_id == Some(tid) =>
            {
                let _ = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.inspector.task_drafts.title,
                    events,
                );
            }
            TextFieldKey::InspectorTaskDefer(tid)
                if self.show_inspector && self.inspector.task_drafts.task_id == Some(tid) =>
            {
                let _ = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.inspector.task_drafts.defer_text,
                    events,
                );
            }
            TextFieldKey::InspectorTaskDue(tid)
                if self.show_inspector && self.inspector.task_drafts.task_id == Some(tid) =>
            {
                let _ = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.inspector.task_drafts.due_text,
                    events,
                );
            }
            TextFieldKey::InspectorTaskEstimate(tid)
                if self.show_inspector && self.inspector.task_drafts.task_id == Some(tid) =>
            {
                let _ = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.inspector.task_drafts.estimate_text,
                    events,
                );
            }
            TextFieldKey::InspectorTaskNote(tid)
                if self.show_inspector && self.inspector.task_drafts.task_id == Some(tid) =>
            {
                let _ = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.inspector.task_drafts.note,
                    events,
                );
            }
            TextFieldKey::InspectorTaskTagInput(tid)
                if self.show_inspector && self.inspector.task_drafts.task_id == Some(tid) =>
            {
                let _ = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.inspector.task_drafts.new_tag_draft,
                    events,
                );
            }
            TextFieldKey::InspectorProjectTitle(pid)
                if self.show_inspector && self.inspector.project_drafts.project_id == Some(pid) =>
            {
                let changed = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.inspector.project_drafts.title,
                    events,
                );
                if changed {
                    let updated = self.inspector.project_drafts.title.clone();
                    self.sync_live_project_title(pid, updated);
                }
            }
            TextFieldKey::InspectorProjectDefer(pid)
                if self.show_inspector && self.inspector.project_drafts.project_id == Some(pid) =>
            {
                let _ = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.inspector.project_drafts.defer_text,
                    events,
                );
            }
            TextFieldKey::InspectorProjectDue(pid)
                if self.show_inspector && self.inspector.project_drafts.project_id == Some(pid) =>
            {
                let _ = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.inspector.project_drafts.due_text,
                    events,
                );
            }
            TextFieldKey::InspectorProjectNote(pid)
                if self.show_inspector && self.inspector.project_drafts.project_id == Some(pid) =>
            {
                let changed = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.inspector.project_drafts.note,
                    events,
                );
                if changed {
                    let updated = self.inspector.project_drafts.note.clone();
                    self.sync_live_project_note(pid, updated);
                }
            }
            TextFieldKey::StageProjectTitle(pid) if self.editing_project_title == Some(pid) => {
                let changed = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.project_title_draft,
                    events,
                );
                if changed {
                    let updated = self.project_title_draft.clone();
                    self.sync_live_project_title(pid, updated);
                }
            }
            TextFieldKey::StageProjectNote(pid) if self.editing_project_note == Some(pid) => {
                let changed = self.text_edit.apply_unconsumed_events_to_field(
                    field,
                    &mut self.project_note_draft,
                    events,
                );
                if changed {
                    let updated = self.project_note_draft.clone();
                    self.sync_live_project_note(pid, updated);
                }
            }
            TextFieldKey::OutlineEditor => {
                let mut renamed_project = None;
                if let Some(editor) = self.outline_editor.as_mut() {
                    let changed = self.text_edit.apply_unconsumed_events_to_field(
                        field,
                        &mut editor.draft,
                        events,
                    );
                    if changed && let OutlineEditorMode::RenameProject { project_id } = editor.mode
                    {
                        renamed_project = Some((project_id, editor.draft.clone()));
                    }
                }
                if let Some((pid, updated)) = renamed_project {
                    self.sync_live_project_title(pid, updated);
                }
            }
            _ => {}
        }
    }

    /// Replays the full chronological stream of unconsumed Win32 hook / queued key and click
    /// events that arrived since the last rendered UI pass before persisting on minimized window
    /// close (preserving both pre-click edits on the previously focused field and post-click edits
    /// on any newly clicked text input). Returns `true` iff the main window's pending input queue
    /// was completely drained.
    fn drain_unconsumed_focused_input(&mut self) -> bool {
        let (items, drained_completely) = self.text_edit.take_unconsumed_items_for_close();
        if items.is_empty() {
            return drained_completely;
        }
        let mut active_field = self.text_edit.focused_field();
        let mut batch: Vec<TextEditEvent> = Vec::new();
        for (item, _) in &items {
            match item {
                CloseInputItem::Edit(ev) => batch.push(ev.clone()),
                &CloseInputItem::LeftClick {
                    x,
                    y,
                    is_logical,
                    shift,
                } => {
                    if let Some(field) = active_field
                        && !batch.is_empty()
                    {
                        self.apply_unconsumed_events_to_draft(field, &batch);
                    }
                    batch.clear();
                    if let Some((target, logical_pt)) =
                        self.text_edit.hit_test_rendered_field(x, y, is_logical)
                    {
                        active_field = Some(target);
                        self.apply_unconsumed_click_to_draft(target, logical_pt, shift);
                    } else {
                        active_field = None;
                    }
                }
            }
        }
        if let Some(field) = active_field
            && !batch.is_empty()
        {
            self.apply_unconsumed_events_to_draft(field, &batch);
        }
        self.text_edit
            .record_predrained_close_items(&items, active_field);
        drained_completely
    }

    fn handle_close_requested(&mut self, window_minimized: bool) -> bool {
        if !window_minimized && self.has_live_focused_text_input() {
            // CPUI 0.1.3 (`src/app/runner.rs:356-365`) invokes `close_requested` before
            // `RedrawRequested` drains `view.ctx.input.text` (where `src/app/view.rs:683` queues
            // IME/key commits). Do NOT pre-flush here:
            // 1. A partially typed schedule (e.g. `"2028-01-0"` with `'8'` still queued) would
            //    fail parsing and roll back to empty/`NULL` before the redraw frame runs.
            // 2. Win32 dispatches repeated `WM_CLOSE` messages before `WM_PAINT`, so repeat calls
            //    while `pending_close_window` is already `true` must keep returning `false` until
            //    the redraw frame drains all queued input and flushes via `Ui::close_window`.
            self.pending_close_window = true;
            return false;
        }
        let drained_completely = if window_minimized {
            // While minimized (`IsIconic`), CPUI skips `App::ui` (`src/app/view.rs:306, 566`).
            // Replay any unconsumed trailing key/IME/click input captured since the last rendered
            // pass into the affected fields' `ShadowEditor`s before flushing to SQLite.
            self.drain_unconsumed_focused_input()
        } else {
            true
        };
        self.pending_close_window = false;
        if !drained_completely {
            // Never flush partial drafts or approve exiting while unconsumed user input remains in
            // the main window's Win32 queue (e.g. a partially typed date `"2028-01-0"` whose
            // trailing `'8'` has not been drained yet would fail schedule validation and roll back
            // to empty/`NULL`). Replay any non-input main-window messages set aside during draining
            // and keep `predrained_close` armed so subsequent retry/restore stays synced.
            self.text_edit.restore_preserved_close_messages();
            return false;
        }
        let flushed = self.flush_pending_edits();
        if flushed {
            self.text_edit.clear_predrained_close();
        } else {
            // Closing was rejected (e.g. SQLite write lock): replay any preserved main-window
            // messages such as `WM_SYSCOMMAND(SC_RESTORE)` or `WM_TIMER` that were moved aside
            // while draining input.
            self.text_edit.restore_preserved_close_messages();
        }
        flushed
    }
}

impl App for FoveaApp {
    fn ui(&mut self, ui: &mut Ui<'_>) {
        self.appear.begin_pass(ui.elapsed());
        self.text_edit.begin_pass(ui);
        self.deferred_shell_actions.clear();
        let (window_w, _) = ui.window_size();
        self.last_window_w = window_w;
        let theme = ui.theme();
        let palette = Palette::from_theme(&theme);
        let now_utc = self.now_utc();
        let now_local = now_utc.with_timezone(&Local).naive_local();
        let mut temporal_changed = self.maybe_refresh_temporal_and_due_on_frame(now_local, now_utc);
        if !self.run_daily_backup_if_due(now_local.date()) {
            // Repaint so the error banner for the failed backup shows without further input.
            temporal_changed = true;
        }

        ui.column().fill().bg(palette.stage_bg).children(|ui| {
            // 1. Unified OmniFocus 4 top toolbar
            self.render_toolbar(ui, &palette, window_w);
            ui.container(Style::default().w_fill().h(1).bg(palette.toolbar_divider));

            // 2. Main horizontal shell: optional narrow icon rail + optional secondary outline
            //    sidebar (Projects/Tags) + stage (+ optional inspector)
            ui.row().fill().children(|ui| {
                let rail_used = if self.show_sidebar {
                    self.render_icon_rail(ui, &palette);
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
                    self.outline_editor_was_focused = false;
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

        // Execute deferred mouse/click shell actions and global commands AFTER all UI inputs
        // (toolbar, outline, stage, and inspector) have consumed same-frame text/IME/paste events
        // into their draft buffers, so `flush_pending_edits()` never drops trailing text.
        self.execute_deferred_shell_actions(ui);
        self.handle_commands(ui);
        self.handle_data_transfer_dialog_results(ui);

        if temporal_changed {
            ui.request_repaint();
        }
        self.publish_desktop_wakeup(ui, self.now_utc());

        // Complete a deferred window close once all queued text/key input on this frame has been
        // drained into the focused editor and flushed to SQLite. Only wait for a follow-up pass or
        // frame when a non-Space key is on this pass, since CPUI's `Input::hold_later()` can hold
        // trailing text only behind a non-Space key.
        if self.pending_close_window {
            let has_held_key_risk = ui.input().keys.iter().any(|&k| k != Key::Space);
            if has_held_key_risk {
                ui.request_repaint();
            } else {
                self.pending_close_window = false;
                if self.flush_pending_edits() {
                    ui.close_window();
                } else {
                    ui.request_repaint();
                }
            }
        }

        self.text_edit.end_pass();
        self.appear.end_pass();
    }

    fn close_requested(&mut self, _window: Window) -> bool {
        self.handle_close_requested(crate::text_edit::is_main_window_minimized())
    }
}

#[cfg(test)]
mod tests {
    use std::collections::HashSet;
    use std::time::{Duration, Instant};

    use crate::forecast_ui::ForecastFilterSelection;
    use crate::notifier::NotificationUiAction;
    use crate::review_ui::ReviewOutlineMode;
    use crate::search_ui::SearchScope;
    use chrono::{Local, NaiveDate, TimeDelta, Utc};
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{Context, FrameOutput, Key, Locale, Offscreen, Shortcut, Theme};
    use fovea_core::{
        BlockReason, CreateFolderInput, CreateProjectInput, CreateTagInput, CreateTaskInput,
        FloatingLocalDateTime, OrderMode, ProjectStatus, ProjectType, RepeatRule, SCHEMA_VERSION,
        ScheduleKind, ScheduleQuickOffset, Storage, TagStatus, TaskAvailability,
        TaskLifecycleStatus, TaskUrgency, TaskViewFilter, UpdateProjectInput, UtcTimestamp,
        apply_quick_offset, normalize_defer_at, normalize_due_at,
    };
    use uuid::Uuid;

    use super::{
        DIVIDER_WIDTH, FoveaApp, INSPECTOR_DEFAULT_WIDTH, INSPECTOR_MIN_WIDTH,
        OUTLINE_COMPACT_WIDTH, OUTLINE_DEFAULT_WIDTH, STAGE_MIN_WIDTH, compute_inspector_max_width,
        compute_outline_width, compute_stage_max_width, compute_stage_width, local_naive_to_utc,
    };
    use crate::appear::AppearEntity;
    use crate::text_edit::{CloseInputItem, TextEditEvent};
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

    fn find_label_bounds(ctx: &Context, value: &str) -> Option<AccessRect> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Label && node.value() == Some(value))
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

    /// Simulates CPUI 0.1.3's native `Runner::window_event(CloseRequested)` (`runner.rs:356-365`)
    /// and `Runner::frame` (`runner.rs:209-213`): if `App::close_requested` returns `false` to
    /// request a redraw frame, drives redraw frames while requested and returns `close_window`.
    fn simulate_window_close(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut FoveaApp,
    ) -> bool {
        if cpui::App::close_requested(app, cpui::Window::MAIN) {
            return true;
        }
        for _ in 0..4 {
            let out = ctx.frame(target, app);
            assert!(out.drawn);
            if out.close_window {
                return true;
            }
            if !app.pending_close_window || !out.repaint {
                return false;
            }
        }
        false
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

        // 3. Click toolbar `显示` button to open the Display Options popover, switch to `全部`
        //    to reveal completed/dropped tasks, then un-complete it.
        let display_bounds =
            find_node_bounds(&ctx, Role::Button, "显示").expect("toolbar 显示 button should exist");
        click_bounds(&mut ctx, &mut target, &mut app, display_bounds);
        let filter_all_bounds = find_node_bounds(&ctx, Role::Button, "显示过滤：全部")
            .expect("Display popover should expose '显示过滤：全部' button");
        click_bounds(&mut ctx, &mut target, &mut app, filter_all_bounds);
        // Close popover by clicking `显示` again so underlying rows are unobstructed.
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
        assert_eq!(app.active_view(), BuiltInView::Review);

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
        assert_eq!(app.active_view(), BuiltInView::Review);

        ctx.input.push_key(Key::Home);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);

        ctx.input.push_key(Key::Up);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Review);

        // Alt+Down with simultaneous Key::Down must step once (Review -> Inbox).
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

    #[test]
    fn offscreen_inspector_assigns_inbox_task_to_project_updates_counts_and_jumps_to_project() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let project = storage
            .create_project(CreateProjectInput {
                title: "研发主线".to_string(),
                ..CreateProjectInput::default()
            })
            .expect("create target project");
        let task = storage
            .create_task(CreateTaskInput {
                title: "重构右侧检查器".to_string(),
                flagged: true,
                ..CreateTaskInput::default()
            })
            .expect("create inbox task");

        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut target = Offscreen::new(1120.0, 920.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Select the inbox task via click on its row text.
        let row_bounds = find_text_bounds(&ctx, "重构右侧检查器").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, row_bounds);
        assert_eq!(app.selected_task_id(), Some(task.id));
        assert_eq!(app.counts().inbox_tasks, 1);
        assert_eq!(
            app.all_projects()
                .iter()
                .find(|s| s.project.id == project.id)
                .unwrap()
                .remaining_task_count,
            0
        );

        // Jump button must be disabled while task is in Inbox.
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            find_node_value(&ctx, Role::Button, "跳转到所属项目").as_deref(),
            Some("不可用")
        );

        // Open Project Select dropdown and assign task to `研发主线`.
        let proj_select = find_node_bounds(&ctx, Role::ComboBox, "检查器归属项目")
            .expect("inspector project Select should exist");
        click_bounds(&mut ctx, &mut target, &mut app, proj_select);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let proj_option = find_node_bounds(&ctx, Role::ListBoxOption, "研发主线")
            .expect("project option '研发主线' should appear in dropdown");
        click_bounds(&mut ctx, &mut target, &mut app, proj_option);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Assert task moved out of Inbox into `研发主线` and both counts synchronized!
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().project_id,
            Some(project.id)
        );
        assert_eq!(app.counts().inbox_tasks, 0);
        assert!(
            app.tasks().is_empty(),
            "task moved to project must leave Inbox task list"
        );
        assert_eq!(
            app.all_projects()
                .iter()
                .find(|s| s.project.id == project.id)
                .unwrap()
                .remaining_task_count,
            1
        );

        // Switch to Flagged view, select the moved task, and click `↪` Jump-to-Project button!
        app.set_active_view(BuiltInView::Flagged);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let flagged_row = find_text_bounds(&ctx, "重构右侧检查器").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, flagged_row);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            find_node_value(&ctx, Role::Button, "跳转到所属项目").as_deref(),
            Some("可用")
        );

        let jump_btn = find_node_bounds(&ctx, Role::Button, "跳转到所属项目").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, jump_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Projects);
        assert_eq!(app.selected_project_id(), Some(project.id));
        assert_eq!(app.selected_task_id(), Some(task.id));

        // Move task back to Inbox by choosing `无` from the Project dropdown.
        let proj_select = find_node_bounds(&ctx, Role::ComboBox, "检查器归属项目").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, proj_select);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let none_option = find_node_bounds(&ctx, Role::ListBoxOption, "无")
            .expect("'无' option should return task to Inbox");
        click_bounds(&mut ctx, &mut target, &mut app, none_option);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().project_id,
            None
        );
        assert_eq!(app.counts().inbox_tasks, 1);
        assert_eq!(
            app.all_projects()
                .iter()
                .find(|s| s.project.id == project.id)
                .unwrap()
                .remaining_task_count,
            0
        );
    }

    #[test]
    fn offscreen_inspector_edits_title_tri_state_status_tags_estimate_note_and_stage_shortcuts() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let existing_tag = storage
            .create_tag(CreateTagInput {
                title: "深度工作".to_string(),
                ..CreateTagInput::default()
            })
            .expect("create seed tag");
        let task = storage
            .create_task(CreateTaskInput {
                title: "初始任务标题".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create inbox task");

        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        app.toggle_include_closed();
        app.selected_task_id = Some(task.id);

        let mut target = Offscreen::new(1120.0, 920.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Edit title via top white card (Enter commit + blur commit + empty rollback)!
        let title_bounds = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题")
            .expect("inspector title input should exist");
        click_bounds(&mut ctx, &mut target, &mut app, title_bounds);
        app.inspector.task_drafts.title.clear();
        ctx.input.text.push_str("更新后的任务标题");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().title,
            "更新后的任务标题"
        );
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            find_text_bounds(&ctx, "更新后的任务标题").is_some(),
            "main stage card must reflect updated title immediately"
        );

        // Verify blur-to-save (edit title without pressing Enter, then click outside).
        let title_bounds = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, title_bounds);
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str("（失焦保存）");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let stage_card_bounds = find_text_bounds(&ctx, "更新后的任务标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, stage_card_bounds);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().title,
            "更新后的任务标题（失焦保存）"
        );

        // Attempt saving whitespace-only title -> rolls back to previous title with friendly error.
        let title_bounds = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, title_bounds);
        app.inspector.task_drafts.title = "   ".to_string();
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().title,
            "更新后的任务标题（失焦保存）"
        );
        assert_eq!(
            app.inspector.task_drafts.title,
            "更新后的任务标题（失焦保存）"
        );
        assert!(
            app.last_error()
                .is_some_and(|msg| msg.contains("不能为空") && msg.contains("恢复")),
            "empty title must set friendly rollback hint, got: {:?}",
            app.last_error()
        );

        // 2. Tri-state lifecycle status transitions: Active -> Completed -> Dropped -> Active.
        let completed_btn = find_node_bounds(&ctx, Role::Button, "任务状态：已完成").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, completed_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let t_comp = app.storage().get_task(task.id).unwrap().unwrap();
        assert_eq!(t_comp.lifecycle_status(), TaskLifecycleStatus::Completed);
        assert!(t_comp.completed_at.is_some() && t_comp.dropped_at.is_none());
        assert_eq!(app.counts().inbox_tasks, 0);

        let dropped_btn = find_node_bounds(&ctx, Role::Button, "任务状态：已放弃").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, dropped_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let t_drop = app.storage().get_task(task.id).unwrap().unwrap();
        assert_eq!(t_drop.lifecycle_status(), TaskLifecycleStatus::Dropped);
        assert!(t_drop.completed_at.is_none() && t_drop.dropped_at.is_some());
        assert_eq!(app.counts().inbox_tasks, 0);

        let active_btn = find_node_bounds(&ctx, Role::Button, "任务状态：活跃").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, active_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let t_act = app.storage().get_task(task.id).unwrap().unwrap();
        assert_eq!(t_act.lifecycle_status(), TaskLifecycleStatus::Active);
        assert!(t_act.completed_at.is_none() && t_act.dropped_at.is_none());
        assert_eq!(app.counts().inbox_tasks, 1);

        // 3. Toggle own flag in inspector.
        let flag_btn = find_node_bounds(&ctx, Role::Button, "检查器切换旗标").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, flag_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(app.storage().get_task(task.id).unwrap().unwrap().flagged);
        assert_eq!(app.counts().flagged_tasks, 1);
        assert_eq!(
            find_node_value(&ctx, Role::Button, "检查器切换旗标").as_deref(),
            Some("已标注（任务自身旗标）")
        );

        // 4. Tags: open `+` Popover -> attach existing tag `深度工作`, create & attach new tag
        //    `高优先` via Enter, then remove `深度工作` via its pill `×` button!
        let add_tag_btn = find_node_bounds(&ctx, Role::Button, "添加任务标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, add_tag_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let existing_tag_row = find_node_bounds(&ctx, Role::Button, "选择标签：深度工作")
            .expect("existing tag row should appear in tag picker popover");
        click_bounds(&mut ctx, &mut target, &mut app, existing_tag_row);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.selected_task().unwrap().tags.len(), 1);
        assert_eq!(app.selected_task().unwrap().tags[0].id, existing_tag.id);

        // Create and attach brand-new tag `高优先` via popover input Enter!
        let tag_input = find_node_bounds(&ctx, Role::TextInput, "检查器标签输入")
            .expect("tag picker input should exist inside popover");
        click_bounds(&mut ctx, &mut target, &mut app, tag_input);
        ctx.input.text.push_str("高优先");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.counts().active_tags, 2);
        let tag_titles: Vec<&str> = app
            .selected_task()
            .unwrap()
            .tags
            .iter()
            .map(|t| t.title.as_str())
            .collect();
        assert_eq!(tag_titles, vec!["深度工作", "高优先"]);

        // Remove `深度工作` via inline pill `×` button.
        let remove_btn = find_node_bounds(&ctx, Role::Button, "移除标签：深度工作")
            .expect("attached tag pill should expose remove button");
        click_bounds(&mut ctx, &mut target, &mut app, remove_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let remaining_tags: Vec<&str> = app
            .selected_task()
            .unwrap()
            .tags
            .iter()
            .map(|t| t.title.as_str())
            .collect();
        assert_eq!(remaining_tags, vec!["高优先"]);

        // 5. Estimated duration: click `30m` preset -> verify SQLite & main stage `30m` chip,
        //    then edit manually to `45`, then clear via `✕`!
        let est_30 = find_node_bounds(&ctx, Role::Button, "预计时长：30m").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, est_30);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .estimated_minutes,
            Some(30)
        );
        assert!(
            find_text_bounds(&ctx, "30m").is_some(),
            "main stage selected blue card should display estimated duration chip '30m'"
        );

        let est_input = find_node_bounds(&ctx, Role::TextInput, "检查器预计时长分钟数").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, est_input);
        app.inspector.task_drafts.estimate_text = "45".to_string();
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .estimated_minutes,
            Some(45)
        );

        let clear_est = find_node_bounds(&ctx, Role::Button, "清除预计时长").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, clear_est);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .estimated_minutes,
            None
        );

        // 6. Multiline note Textarea -> live persistence & main stage card first-line preview!
        let note_bounds = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注")
            .expect("inspector multiline note Textarea should exist");
        click_bounds(&mut ctx, &mut target, &mut app, note_bounds);
        ctx.input.text.push_str("第一行备注预览");
        ctx.input.push_key(Key::Enter);
        ctx.input.text.push_str("第二行详细说明");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .note
                .as_deref(),
            Some("第一行备注预览\n第二行详细说明")
        );
        assert!(
            find_text_bounds(&ctx, "第一行备注预览").is_some(),
            "main stage blue card must live-preview first line of multiline note"
        );

        // 7. Clicking `项目`/`标签`/note on main stage blue card auto-expands hidden inspector!
        app.toggle_inspector();
        assert!(!app.show_inspector());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let stage_proj_chip = find_label_bounds(&ctx, "项目")
            .expect("selected blue card should show clickable '项目' placeholder");
        click_bounds(&mut ctx, &mut target, &mut app, stage_proj_chip);
        assert!(
            app.show_inspector(),
            "clicking '项目' on selected task card must auto-expand hidden inspector"
        );

        app.toggle_inspector();
        assert!(!app.show_inspector());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let stage_tag_chip = find_label_bounds(&ctx, "高优先")
            .expect("selected blue card should show clickable attached tag chip");
        click_bounds(&mut ctx, &mut target, &mut app, stage_tag_chip);
        assert!(
            app.show_inspector(),
            "clicking tags chip on selected task card must auto-expand hidden inspector"
        );

        app.toggle_inspector();
        assert!(!app.show_inspector());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let stage_note_row = find_label_bounds(&ctx, "第一行备注预览")
            .expect("selected blue card should show clickable note preview");
        click_bounds(&mut ctx, &mut target, &mut app, stage_note_row);
        assert!(
            app.show_inspector(),
            "clicking note preview on selected task card must auto-expand hidden inspector"
        );
    }

    #[test]
    fn offscreen_inspector_quick_date_bars_normalize_accumulate_and_clear_defer_and_due() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let task = storage
            .create_task(CreateTaskInput {
                title: "排期快捷按钮条测试".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create task");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        app.selected_task_id = Some(task.id);

        let mut target = Offscreen::new(1120.0, 920.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let today = Local::now().date_naive();

        // When unset, `✕` clear buttons must report disabled state and do nothing.
        assert_eq!(
            find_node_value(&ctx, Role::Button, "清除推迟").as_deref(),
            Some("禁用")
        );
        assert_eq!(
            find_node_value(&ctx, Role::Button, "清除截止").as_deref(),
            Some("禁用")
        );

        // 1. Defer quick bar: Today (00:00) -> +1 day -> +1 week (accumulates!) -> +1 month -> Clear.
        let defer_today_btn = find_node_bounds(&ctx, Role::Button, "推迟：今天").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, defer_today_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let expected_d0 =
            apply_quick_offset(None, today, ScheduleQuickOffset::Today, ScheduleKind::Defer)
                .unwrap();
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().defer_at,
            Some(expected_d0.clone())
        );
        assert_eq!(expected_d0.time_part(), "00:00");

        let defer_p1d_btn = find_node_bounds(&ctx, Role::Button, "推迟：+1 天").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, defer_p1d_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let expected_d1 = apply_quick_offset(
            Some(&expected_d0),
            today,
            ScheduleQuickOffset::PlusDays(1),
            ScheduleKind::Defer,
        )
        .unwrap();
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().defer_at,
            Some(expected_d1.clone())
        );

        let defer_p1w_btn = find_node_bounds(&ctx, Role::Button, "推迟：+1 周").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, defer_p1w_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let expected_d2 = apply_quick_offset(
            Some(&expected_d1),
            today,
            ScheduleQuickOffset::PlusWeeks(1),
            ScheduleKind::Defer,
        )
        .unwrap();
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().defer_at,
            Some(expected_d2.clone())
        );

        let defer_p1m_btn = find_node_bounds(&ctx, Role::Button, "推迟：+1 个月").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, defer_p1m_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let expected_d3 = apply_quick_offset(
            Some(&expected_d2),
            today,
            ScheduleQuickOffset::PlusMonths(1),
            ScheduleKind::Defer,
        )
        .unwrap();
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().defer_at,
            Some(expected_d3)
        );

        let defer_clear_btn = find_node_bounds(&ctx, Role::Button, "清除推迟").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, defer_clear_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().defer_at,
            None
        );

        // 2. Due quick bar: Today (23:59) -> +1 day -> +1 week -> +1 month -> Clear.
        let due_today_btn = find_node_bounds(&ctx, Role::Button, "截止：今天").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, due_today_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let expected_u0 =
            apply_quick_offset(None, today, ScheduleQuickOffset::Today, ScheduleKind::Due).unwrap();
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().due_at,
            Some(expected_u0.clone())
        );
        assert_eq!(expected_u0.time_part(), "23:59");

        let due_p1d_btn = find_node_bounds(&ctx, Role::Button, "截止：+1 天").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, due_p1d_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let expected_u1 = apply_quick_offset(
            Some(&expected_u0),
            today,
            ScheduleQuickOffset::PlusDays(1),
            ScheduleKind::Due,
        )
        .unwrap();
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().due_at,
            Some(expected_u1.clone())
        );

        let due_p1w_btn = find_node_bounds(&ctx, Role::Button, "截止：+1 周").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, due_p1w_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let expected_u2 = apply_quick_offset(
            Some(&expected_u1),
            today,
            ScheduleQuickOffset::PlusWeeks(1),
            ScheduleKind::Due,
        )
        .unwrap();
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().due_at,
            Some(expected_u2.clone())
        );

        let due_p1m_btn = find_node_bounds(&ctx, Role::Button, "截止：+1 个月").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, due_p1m_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let expected_u3 = apply_quick_offset(
            Some(&expected_u2),
            today,
            ScheduleQuickOffset::PlusMonths(1),
            ScheduleKind::Due,
        )
        .unwrap();
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().due_at,
            Some(expected_u3)
        );

        let due_clear_btn = find_node_bounds(&ctx, Role::Button, "清除截止").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, due_clear_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().due_at,
            None
        );

        // 3. Manual date-only entry normalizes Defer -> 00:00 and overdue Due -> 23:59 with badge.
        let defer_input = find_node_bounds(&ctx, Role::TextInput, "检查器推迟日期").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, defer_input);
        app.inspector.task_drafts.defer_text = "2026-12-20".to_string();
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .defer_at
                .as_ref()
                .map(|d| d.as_str()),
            Some("2026-12-20T00:00")
        );

        let due_input = find_node_bounds(&ctx, Role::TextInput, "检查器截止日期").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, due_input);
        app.inspector.task_drafts.due_text = "2020-01-05".to_string();
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .due_at
                .as_ref()
                .map(|d| d.as_str()),
            Some("2020-01-05T23:59")
        );
        assert!(
            find_text_bounds(&ctx, "已逾期 · 2020-01-05 23:59").is_some(),
            "overdue due date should display red overdue highlight in inspector"
        );

        // 4. Calendar popover picker selects a day and normalizes Due to 23:59!
        let cal_btn = find_node_bounds(&ctx, Role::Button, "选择截止日期")
            .expect("due calendar trigger button should exist");
        click_bounds(&mut ctx, &mut target, &mut app, cal_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let day_btn = find_node_bounds(&ctx, Role::Button, "2020-01-15")
            .expect("calendar popover should display selectable day button 2020-01-15");
        click_bounds(&mut ctx, &mut target, &mut app, day_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .due_at
                .as_ref()
                .map(|d| d.as_str()),
            Some("2020-01-15T23:59")
        );

        // 5. Invalid manual date reverts cleanly and reports friendly Chinese validation error.
        let due_input = find_node_bounds(&ctx, Role::TextInput, "检查器截止日期").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, due_input);
        app.inspector.task_drafts.due_text = "invalid-date".to_string();
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .due_at
                .as_ref()
                .map(|d| d.as_str()),
            Some("2020-01-15T23:59")
        );
        assert!(
            app.last_error()
                .is_some_and(|msg| msg.contains("日期格式无效")),
            "invalid date must surface friendly validation error, got: {:?}",
            app.last_error()
        );
    }

    #[test]
    fn offscreen_project_inspector_edits_attributes_and_propagates_effective_inheritance() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let folder = storage
            .create_folder(CreateFolderInput {
                title: "产品研发".to_string(),
                ..CreateFolderInput::default()
            })
            .expect("create folder");
        let project = storage
            .create_project(CreateProjectInput {
                title: "Q4 版本发布".to_string(),
                ..CreateProjectInput::default()
            })
            .expect("create project");
        let child_task = storage
            .create_task(CreateTaskInput {
                title: "执行发布清单".to_string(),
                project_id: Some(project.id),
                ..CreateTaskInput::default()
            })
            .expect("create child task");

        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        app.set_active_view(BuiltInView::Projects);
        app.select_project(project.id);

        let mut target = Offscreen::new(1120.0, 920.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Verify Project Inspector is shown automatically when project is selected with no task.
        assert!(
            find_text_bounds(&ctx, "项目属性").is_some(),
            "Project Inspector should render automatically when a project is selected with no task"
        );

        let today = Local::now().date_naive();

        // 1. Edit project title & switch project type (Sequential -> SingleActions).
        let proj_title = find_node_bounds(&ctx, Role::TextInput, "检查器项目标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, proj_title);
        app.inspector.project_drafts.title = "Q4 正式里程碑".to_string();
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_project(project.id)
                .unwrap()
                .unwrap()
                .title,
            "Q4 正式里程碑"
        );

        let seq_btn = find_node_bounds(&ctx, Role::Button, "项目类型：顺序项目").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, seq_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_project(project.id)
                .unwrap()
                .unwrap()
                .project_type,
            ProjectType::Sequential
        );

        let single_btn = find_node_bounds(&ctx, Role::Button, "项目类型：单项列表").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, single_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_project(project.id)
                .unwrap()
                .unwrap()
                .project_type,
            ProjectType::SingleActions
        );

        // 2. Assign folder via Project Inspector dropdown.
        let folder_select = find_node_bounds(&ctx, Role::ComboBox, "检查器项目文件夹").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, folder_select);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let folder_opt = find_node_bounds(&ctx, Role::ListBoxOption, "产品研发").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, folder_opt);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_project(project.id)
                .unwrap()
                .unwrap()
                .folder_id,
            Some(folder.id)
        );

        // 3. Set project-level Defer (+1 day), Due (+1 week), and Flag -> child task's effective
        //    inherited attributes must update immediately in memory & SQLite!
        let p_defer_btn = find_node_bounds(&ctx, Role::Button, "项目推迟：+1 天").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, p_defer_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let expected_defer = apply_quick_offset(
            None,
            today,
            ScheduleQuickOffset::PlusDays(1),
            ScheduleKind::Defer,
        )
        .unwrap();
        assert_eq!(
            app.storage()
                .get_project(project.id)
                .unwrap()
                .unwrap()
                .defer_at,
            Some(expected_defer.clone())
        );
        assert_eq!(
            app.tasks()[0].effective.effective_defer_at,
            Some(expected_defer.clone()),
            "child task must immediately inherit project defer_at"
        );

        let p_due_btn = find_node_bounds(&ctx, Role::Button, "项目截止：+1 周").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, p_due_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let expected_due = apply_quick_offset(
            None,
            today,
            ScheduleQuickOffset::PlusWeeks(1),
            ScheduleKind::Due,
        )
        .unwrap();
        assert_eq!(
            app.storage()
                .get_project(project.id)
                .unwrap()
                .unwrap()
                .due_at,
            Some(expected_due.clone())
        );
        assert_eq!(
            app.tasks()[0].effective.effective_due_at,
            Some(expected_due.clone()),
            "child task must immediately inherit project due_at"
        );

        let p_flag_btn = find_node_bounds(&ctx, Role::Button, "检查器切换项目旗标").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, p_flag_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            app.storage()
                .get_project(project.id)
                .unwrap()
                .unwrap()
                .flagged
        );
        assert_eq!(app.counts().flagged_tasks, 1);
        assert!(!app.tasks()[0].task.flagged);
        assert!(app.tasks()[0].effective.inherited_flagged);
        assert!(app.tasks()[0].effective.effective_flagged);

        // 4. Edit project multiline note.
        let p_note = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器项目备注").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, p_note);
        ctx.input.text.push_str("项目级备注内容");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_project(project.id)
                .unwrap()
                .unwrap()
                .note
                .as_deref(),
            Some("项目级备注内容")
        );

        // 5. Select child task -> verify Task Inspector shows inherited defer/due & inherited flag,
        //    and top mode switcher toggles cleanly back to Project Inspector!
        let child_row = find_text_bounds(&ctx, "执行发布清单").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, child_row);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.selected_task_id(), Some(child_task.id));
        assert_eq!(
            find_node_value(&ctx, Role::Button, "检查器切换旗标").as_deref(),
            Some("已标注（继承自项目）")
        );
        assert!(
            find_text_bounds(&ctx, "旗标继承自所属项目（点击旗标设为自身标注）").is_some(),
            "task inspector must render inherited flag hint"
        );

        let switch_to_proj = find_node_bounds(&ctx, Role::Button, "切换到项目检查器").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, switch_to_proj);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(find_text_bounds(&ctx, "项目属性").is_some());

        // 6. Change project status to OnHold from Project Inspector.
        let hold_btn = find_node_bounds(&ctx, Role::Button, "检查器项目状态：搁置").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, hold_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_project(project.id)
                .unwrap()
                .unwrap()
                .status,
            ProjectStatus::OnHold
        );
        assert_eq!(app.counts().active_projects, 0);
    }

    #[test]
    fn offscreen_idle_frames_with_task_and_project_inspectors_perform_zero_sqlite_io() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let tag = storage
            .create_tag(CreateTagInput {
                title: "聚焦".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();
        let project = storage
            .create_project(CreateProjectInput {
                title: "零 I/O 验证项目".to_string(),
                flagged: true,
                defer_at: Some(normalize_defer_at("2026-12-01").unwrap()),
                due_at: Some(normalize_due_at("2026-12-20").unwrap()),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let task = storage
            .create_task(CreateTaskInput {
                title: "空闲帧零 SQLite I/O 验证任务".to_string(),
                note: Some("备注内容".to_string()),
                project_id: Some(project.id),
                estimated_minutes: Some(30),
                tag_ids: vec![tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        app.set_active_view(BuiltInView::Projects);
        app.select_project(project.id);
        app.selected_task_id = Some(task.id);

        let mut target = Offscreen::new(1120.0, 920.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());

        // Warm-up frames for Task Inspector.
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let io_before_task = app.sqlite_io_count();
        let changes_before_task = app.storage().connection().total_changes();
        for step in 0..10 {
            ctx.input.pointer = Some((900.0, 100.0 + (step as f32) * 35.0));
            if step == 5 {
                ctx.set_theme(Theme::dark());
            }
            let _ = ctx.frame(&mut target, &mut app);
        }
        assert_eq!(
            app.sqlite_io_count(),
            io_before_task,
            "idle Task Inspector frames must execute zero SQLite queries/writes"
        );
        assert_eq!(
            app.storage().connection().total_changes(),
            changes_before_task
        );

        // Warm-up frames for Project Inspector.
        app.selected_task_id = None;
        ctx.set_theme(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let io_before_proj = app.sqlite_io_count();
        let changes_before_proj = app.storage().connection().total_changes();
        for step in 0..10 {
            ctx.input.pointer = Some((900.0, 120.0 + (step as f32) * 35.0));
            if step == 5 {
                ctx.set_theme(Theme::dark());
            }
            let _ = ctx.frame(&mut target, &mut app);
        }
        assert_eq!(
            app.sqlite_io_count(),
            io_before_proj,
            "idle Project Inspector frames must execute zero SQLite queries/writes"
        );
        assert_eq!(
            app.storage().connection().total_changes(),
            changes_before_proj
        );
    }

    fn frame_at(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut FoveaApp,
        now: Instant,
    ) -> FrameOutput {
        ctx.input.time = Some(now);
        let out = ctx.frame(target, app);
        assert!(out.drawn, "offscreen frame should draw");
        out
    }

    fn click_bounds_at(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut FoveaApp,
        bounds: AccessRect,
        now: &mut Instant,
    ) -> FrameOutput {
        let center = (
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        *now += Duration::from_millis(16);
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let _ = frame_at(ctx, target, app, *now);

        *now += Duration::from_millis(16);
        ctx.input.released = true;
        ctx.input.down = false;
        frame_at(ctx, target, app, *now)
    }

    /// Advances virtual time in 60 Hz (`16 ms`) steps for at least `total_ms` and returns every
    /// sampled [`FrameOutput`].
    fn step_virtual_frames(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut FoveaApp,
        now: &mut Instant,
        total_ms: u64,
    ) -> Vec<FrameOutput> {
        let steps = total_ms.div_ceil(16).max(1);
        let mut outputs = Vec::with_capacity(steps as usize);
        for _ in 0..steps {
            *now += Duration::from_millis(16);
            outputs.push(frame_at(ctx, target, app, *now));
        }
        outputs
    }

    #[test]
    fn offscreen_existing_items_and_view_switches_render_statically_without_repaint() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let folder = storage
            .create_folder(CreateFolderInput {
                title: "存量目录".to_string(),
                ..CreateFolderInput::default()
            })
            .expect("create folder");
        let project = storage
            .create_project(CreateProjectInput {
                title: "存量项目".to_string(),
                folder_id: Some(folder.id),
                flagged: true,
                ..CreateProjectInput::default()
            })
            .expect("create project");
        let tag = storage
            .create_tag(CreateTagInput {
                title: "存量标签".to_string(),
                ..CreateTagInput::default()
            })
            .expect("create tag");
        let _inbox_task = storage
            .create_task(CreateTaskInput {
                title: "存量收件箱任务".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create inbox task");
        let _project_task = storage
            .create_task(CreateTaskInput {
                title: "存量项目任务".to_string(),
                project_id: Some(project.id),
                tag_ids: vec![tag.id],
                ..CreateTaskInput::default()
            })
            .expect("create project task");

        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        let mut now = Instant::now();

        // 1. Pre-existing startup data renders statically with zero active animations and zero
        //    continuous repaint requests.
        let first = frame_at(&mut ctx, &mut target, &mut app, now);
        assert_eq!(app.appear.active_count(), 0);
        assert!(
            !first.repaint,
            "existing startup tasks must not trigger entrance animations or continuous repaints"
        );

        now += Duration::from_millis(16);
        let idle = frame_at(&mut ctx, &mut target, &mut app, now);
        assert!(!idle.repaint, "idle frame must keep repaint == false");
        assert_eq!(
            idle.damaged, 0.0,
            "idle frame with existing tasks must incur zero damage"
        );

        // 2. Switching across all built-in views and search filters never animates existing items.
        for digit in ['2', '3', '4', '1'] {
            now += Duration::from_millis(16);
            ctx.input.shortcuts.push(Shortcut::command(digit));
            let switched = frame_at(&mut ctx, &mut target, &mut app, now);
            assert_eq!(
                app.appear.active_count(),
                0,
                "view switch shortcut Ctrl+{digit} must not queue entrance animations"
            );
            assert!(
                !switched.repaint,
                "switching to view Ctrl+{digit} must settle immediately without repaint loop"
            );
        }

        // 3. Search filtering & clearing also renders statically with zero repaints.
        app.set_search_query("存量");
        now += Duration::from_millis(16);
        let search_frame = frame_at(&mut ctx, &mut target, &mut app, now);
        assert_eq!(app.appear.active_count(), 0);
        assert!(!search_frame.repaint);

        app.clear_search();
        now += Duration::from_millis(16);
        let cleared_frame = frame_at(&mut ctx, &mut target, &mut app, now);
        assert_eq!(app.appear.active_count(), 0);
        assert!(!cleared_frame.repaint);
    }

    #[test]
    fn offscreen_new_tasks_via_toolbar_shortcut_and_quick_capture_animate_and_settle() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let existing_task = storage
            .create_task(CreateTaskInput {
                title: "已有待办".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create existing task");

        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        let mut now = Instant::now();

        let warmup = frame_at(&mut ctx, &mut target, &mut app, now);
        assert!(!warmup.repaint);

        // 1. Click top toolbar `+ 新建动作` -> new task enters transition (< 1.0, repaint == true),
        //    existing task stays static, and advancing > 300ms converges cleanly to repaint == false.
        let new_btn = find_node_bounds(&ctx, Role::Button, "新建动作")
            .expect("toolbar 新建动作 button should exist");
        let created_frame = click_bounds_at(&mut ctx, &mut target, &mut app, new_btn, &mut now);
        let task_a = app.selected_task_id().expect("new task should be selected");
        assert_ne!(task_a, existing_task.id);
        assert_eq!(
            app.appear
                .current_progress(AppearEntity::Task(existing_task.id)),
            None,
            "existing task must remain static when creating a new task"
        );
        let initial_progress = app
            .appear
            .current_progress(AppearEntity::Task(task_a))
            .expect("newly created task must be animating on its first frame");
        assert!(
            (0.0..1.0).contains(&initial_progress),
            "first frame progress must be in [0.0, 1.0), got {initial_progress}"
        );
        assert!(
            created_frame.repaint,
            "first frame of newly created task must request subsequent animation frames"
        );
        let first_pixels = target.snapshot().pixels.clone();

        // Advance one mid-animation frame and confirm progress advances monotonically.
        now += Duration::from_millis(32);
        let mid_frame = frame_at(&mut ctx, &mut target, &mut app, now);
        let mid_progress = app
            .appear
            .current_progress(AppearEntity::Task(task_a))
            .expect("task should still be transitioning around 50ms");
        assert!(
            mid_progress > initial_progress && mid_progress < 1.0,
            "progress should advance smoothly (initial={initial_progress}, mid={mid_progress})"
        );
        assert!(mid_frame.repaint);
        assert_ne!(
            target.snapshot().pixels,
            first_pixels,
            "mid-animation pixels should visually differ from initial faded frame"
        );

        // Advance virtual time past 300ms -> animation settles completely and stops repainting.
        ctx.input.pointer = None;
        let tail = step_virtual_frames(&mut ctx, &mut target, &mut app, &mut now, 320);
        let settled = tail.last().expect("at least one stepped frame");
        assert_eq!(app.appear.active_count(), 0);
        assert!(
            !settled.repaint,
            "after >300ms the entrance animation must settle with repaint == false"
        );
        now += Duration::from_millis(16);
        let idle = frame_at(&mut ctx, &mut target, &mut app, now);
        assert!(!idle.repaint);
        assert_eq!(idle.damaged, 0.0);

        // 2. Shortcut Ctrl+N (`AppCommand::NewTask`) also plays smooth entrance and settles.
        now += Duration::from_millis(16);
        ctx.input.shortcuts.push(Shortcut::command('n'));
        let shortcut_frame = frame_at(&mut ctx, &mut target, &mut app, now);
        let task_b = app
            .selected_task_id()
            .expect("Ctrl+N task should be selected");
        assert_ne!(task_b, task_a);
        assert!(
            app.appear
                .current_progress(AppearEntity::Task(task_b))
                .is_some_and(|t| t < 1.0),
            "Ctrl+N task should start in transition state"
        );
        assert!(shortcut_frame.repaint);
        let tail_b = step_virtual_frames(&mut ctx, &mut target, &mut app, &mut now, 320);
        assert_eq!(app.appear.active_count(), 0);
        assert!(!tail_b.last().unwrap().repaint);

        // 3. Stage quick-capture Enter creates a task with entrance transition and settles cleanly.
        let qc_bounds = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题")
            .expect("quick capture input should exist");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, qc_bounds, &mut now);
        let _ = step_virtual_frames(&mut ctx, &mut target, &mut app, &mut now, 160);
        ctx.input.pointer = None;

        now += Duration::from_millis(16);
        ctx.input.text.push_str("快速收集渐显条目");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        let qc_frame = frame_at(&mut ctx, &mut target, &mut app, now);
        let task_c = app
            .selected_task_id()
            .expect("quick-captured task should be selected");
        assert_eq!(
            app.selected_task().map(|t| t.task.title.as_str()),
            Some("快速收集渐显条目")
        );
        assert!(
            app.appear
                .current_progress(AppearEntity::Task(task_c))
                .is_some_and(|t| t < 1.0),
            "quick-captured task should start in transition state"
        );
        assert!(qc_frame.repaint);
        let tail_c = step_virtual_frames(&mut ctx, &mut target, &mut app, &mut now, 320);
        assert_eq!(app.appear.active_count(), 0);
        assert!(!tail_c.last().unwrap().repaint);

        // 4. Reduced motion (`theme.motion == 0.0`) settles immediately without requesting repaints.
        let mut reduced_theme = Theme::light();
        reduced_theme.motion = 0.0;
        ctx.set_theme(reduced_theme);
        now += Duration::from_millis(16);
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);
        now += Duration::from_millis(16);
        ctx.input.shortcuts.push(Shortcut::command('n'));
        let reduced_frame = frame_at(&mut ctx, &mut target, &mut app, now);
        assert_eq!(app.appear.active_count(), 0);
        assert!(!reduced_frame.repaint);
    }

    #[test]
    fn offscreen_new_folder_project_and_tag_in_outlines_animate_and_settle() {
        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        let mut now = Instant::now();

        let _ = frame_at(&mut ctx, &mut target, &mut app, now);

        // 1. Switch to Projects view and create a Folder via the outline inline editor.
        now += Duration::from_millis(16);
        ctx.input.shortcuts.push(Shortcut::command('2'));
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);
        assert_eq!(app.active_view(), BuiltInView::Projects);

        let new_folder_btn = find_node_bounds(&ctx, Role::Button, "新建文件夹")
            .expect("Projects outline 新建文件夹 button should exist");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, new_folder_btn, &mut now);
        let folder_input = find_node_bounds(&ctx, Role::TextInput, "新建文件夹标题")
            .expect("folder inline input should appear");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, folder_input, &mut now);
        ctx.input.pointer = None;

        now += Duration::from_millis(16);
        ctx.input.text.push_str("动画目录");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        let folder_frame = frame_at(&mut ctx, &mut target, &mut app, now);
        let folder_id = app
            .selected_folder_id()
            .expect("newly created folder should be selected");
        assert!(
            app.appear
                .current_progress(AppearEntity::Folder(folder_id))
                .is_some_and(|t| t < 1.0),
            "newly created folder must enter transition state"
        );
        assert!(folder_frame.repaint);

        let folder_tail = step_virtual_frames(&mut ctx, &mut target, &mut app, &mut now, 320);
        assert_eq!(app.appear.active_count(), 0);
        assert!(!folder_tail.last().unwrap().repaint);

        // 2. Create a Project inside the folder -> project animates, existing folder stays static.
        let new_project_btn = find_node_bounds(&ctx, Role::Button, "新建项目")
            .expect("Projects outline 新建项目 button should exist");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, new_project_btn, &mut now);
        let proj_input = find_node_bounds(&ctx, Role::TextInput, "新建项目标题")
            .expect("project inline input should appear");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, proj_input, &mut now);
        ctx.input.pointer = None;

        now += Duration::from_millis(16);
        ctx.input.text.push_str("渐显项目");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        let project_frame = frame_at(&mut ctx, &mut target, &mut app, now);
        let project_id = app
            .selected_project_id()
            .expect("newly created project should be selected");
        assert!(
            app.appear
                .current_progress(AppearEntity::Project(project_id))
                .is_some_and(|t| t < 1.0),
            "newly created project must enter transition state"
        );
        assert_eq!(
            app.appear.current_progress(AppearEntity::Folder(folder_id)),
            None,
            "existing folder must not re-animate when creating a child project"
        );
        assert!(project_frame.repaint);

        let proj_tail = step_virtual_frames(&mut ctx, &mut target, &mut app, &mut now, 320);
        assert_eq!(app.appear.active_count(), 0);
        assert!(!proj_tail.last().unwrap().repaint);

        // 3. Switch to Tags view and create a root Tag + child Tag -> both animate and settle.
        now += Duration::from_millis(16);
        ctx.input.shortcuts.push(Shortcut::command('3'));
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);
        assert_eq!(app.active_view(), BuiltInView::Tags);
        assert_eq!(app.appear.active_count(), 0);

        let new_root_tag_btn = find_node_bounds(&ctx, Role::Button, "新建根标签")
            .expect("Tags outline 新建根标签 button should exist");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, new_root_tag_btn, &mut now);
        let tag_input = find_node_bounds(&ctx, Role::TextInput, "新建标签标题")
            .expect("tag inline input should appear");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, tag_input, &mut now);
        ctx.input.pointer = None;

        now += Duration::from_millis(16);
        ctx.input.text.push_str("场景");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        let root_tag_frame = frame_at(&mut ctx, &mut target, &mut app, now);
        let root_tag_id = app
            .selected_tag_id()
            .expect("newly created root tag should be selected");
        assert!(
            app.appear
                .current_progress(AppearEntity::Tag(root_tag_id))
                .is_some_and(|t| t < 1.0),
            "newly created root tag must enter transition state"
        );
        assert!(root_tag_frame.repaint);

        let root_tag_tail = step_virtual_frames(&mut ctx, &mut target, &mut app, &mut now, 320);
        assert_eq!(app.appear.active_count(), 0);
        assert!(!root_tag_tail.last().unwrap().repaint);

        // Child tag creation under `场景`
        let new_child_tag_btn = find_node_bounds(&ctx, Role::Button, "新建子标签")
            .expect("Tags outline 新建子标签 button should exist");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, new_child_tag_btn, &mut now);
        let child_tag_input = find_node_bounds(&ctx, Role::TextInput, "新建标签标题")
            .expect("child tag inline input should appear");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, child_tag_input, &mut now);
        ctx.input.pointer = None;

        now += Duration::from_millis(16);
        ctx.input.text.push_str("书房");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        let child_tag_frame = frame_at(&mut ctx, &mut target, &mut app, now);
        let child_tag_id = app
            .selected_tag_id()
            .expect("newly created child tag should be selected");
        assert_ne!(child_tag_id, root_tag_id);
        assert!(
            app.appear
                .current_progress(AppearEntity::Tag(child_tag_id))
                .is_some_and(|t| t < 1.0),
            "newly created child tag must enter transition state"
        );
        assert_eq!(
            app.appear.current_progress(AppearEntity::Tag(root_tag_id)),
            None,
            "existing parent tag must stay static when creating a child tag"
        );
        assert!(child_tag_frame.repaint);

        // Switching built-in view mid-animation clears active transitions cleanly without replay.
        now += Duration::from_millis(16);
        ctx.input.shortcuts.push(Shortcut::command('1'));
        let inbox_frame = frame_at(&mut ctx, &mut target, &mut app, now);
        assert_eq!(app.active_view(), BuiltInView::Inbox);
        assert_eq!(app.appear.active_count(), 0);
        assert!(!inbox_frame.repaint);
    }

    #[test]
    fn create_and_attach_tag_rolls_back_and_refreshes_cache_when_external_conn_deletes_task() {
        let dir = std::env::temp_dir().join(format!("fovea-app-atomic-tag-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("temp dir");
        let db_path = dir.join("fovea.db");

        let mut app = FoveaApp::open(&db_path).expect("open FoveaApp on WAL db");
        app.quick_capture_draft = "将被外部删除的任务".to_string();
        let task_id = app.submit_quick_capture().expect("task created");
        assert_eq!(app.selected_task_id(), Some(task_id));

        // Second SQLite connection soft-deletes the selected task behind the app's cached view.
        let mut second_conn = Storage::open(&db_path).expect("open second WAL connection");
        second_conn.soft_delete_task(task_id).unwrap();

        // App attempts inspector "create and attach new tag" -> fails atomically with 0 orphan tags
        // AND reloads UI caches so the deleted task is cleared from the list and selection.
        let res = app.create_and_attach_tag(task_id, "孤立标签".to_string());
        assert_eq!(res, None);
        assert!(
            app.last_error().is_some(),
            "user-visible error must be recorded after failed atomic attach"
        );
        assert!(
            app.tasks().is_empty(),
            "UI task cache should refresh and drop externally soft-deleted task"
        );
        assert_eq!(app.selected_task_id(), None);
        assert!(app.tags().is_empty());

        let db_tag_count: i64 = second_conn
            .connection()
            .query_row("SELECT COUNT(*) FROM tags", [], |row| row.get(0))
            .unwrap();
        assert_eq!(db_tag_count, 0, "database must have 0 orphan tags");

        drop(second_conn);
        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn closed_project_subtask_is_not_marked_overdue_when_include_closed_is_enabled() {
        let mut app = FoveaApp::with_storage(Storage::open_in_memory().expect("in-memory storage"))
            .expect("in-memory app");
        let proj = app
            .storage
            .create_project(CreateProjectInput {
                title: "已结束逾期项目".to_string(),
                flagged: true,
                due_at: Some(normalize_due_at("2026-12-01").unwrap()),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let task = app
            .storage
            .create_task(CreateTaskInput {
                title: "项目子任务".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        app.storage
            .update_project(
                proj.id,
                fovea_core::UpdateProjectInput {
                    status: Some(ProjectStatus::Completed),
                    ..fovea_core::UpdateProjectInput::default()
                },
            )
            .unwrap();

        app.toggle_include_closed();
        app.set_active_view(BuiltInView::Projects);
        app.select_project(proj.id);

        let now_local = chrono::NaiveDate::from_ymd_opt(2026, 12, 3)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        let view = app
            .tasks()
            .iter()
            .find(|item| item.task.id == task.id)
            .expect("task present in project view");
        assert!(!crate::theme::is_task_overdue(view, now_local));
        // Requirements line 113: effective_flagged remains logical OR (true) even on closed
        // projects, while active flagged view/counts exclude closed projects and urgency is None.
        assert!(view.effective.effective_flagged);
        assert!(view.effective.inherited_flagged);
        assert_eq!(app.counts().flagged_tasks, 0);
        assert!(app.storage().list_flagged_tasks(false).unwrap().is_empty());
        assert!(
            app.storage()
                .list_flagged_tasks(true)
                .unwrap()
                .iter()
                .any(|item| item.task.id == task.id)
        );
    }

    fn all_access_texts(ctx: &Context) -> Vec<String> {
        let tree = ctx.accessibility();
        let mut texts = Vec::new();
        for (_, node) in &tree.nodes {
            if let Some(label) = node.label() {
                texts.push(label.to_string());
            }
            if let Some(value) = node.value() {
                texts.push(value.to_string());
            }
        }
        texts
    }

    #[test]
    fn offscreen_inspector_title_draft_flushes_on_ctrl_n_without_blur() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let original = storage
            .create_task(CreateTaskInput {
                title: "原任务标题".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create original task");

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.selected_task_id = Some(original.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Focus the inspector task title input, select-all + type a new title WITHOUT pressing Enter or blurring.
        let title_input = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题")
            .expect("inspector task title input should exist");
        click_bounds(&mut ctx, &mut target, &mut app, title_input);
        ctx.input.push_key(Key::SelectAll);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str("已编辑未失焦标题");
        let after_typing = ctx.frame(&mut target, &mut app);
        assert!(after_typing.drawn);
        assert!(
            after_typing.ime,
            "inspector title input must remain focused before Ctrl+N"
        );

        // Trigger Ctrl+N while focus is still inside the inspector title input.
        ctx.input.shortcuts.push(Shortcut::command('n'));
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let new_id = app.selected_task_id().expect("new task should be selected");
        assert_ne!(new_id, original.id);

        // Both SQLite and cached view must reflect the flushed title on the original task.
        let persisted = app
            .storage()
            .list_inbox_tasks(false)
            .expect("query inbox tasks");
        let saved_original = persisted
            .iter()
            .find(|item| item.task.id == original.id)
            .expect("original task must still exist in SQLite");
        assert_eq!(saved_original.task.title, "已编辑未失焦标题");
        assert_eq!(
            app.tasks()
                .iter()
                .find(|item| item.task.id == original.id)
                .map(|item| item.task.title.as_str()),
            Some("已编辑未失焦标题")
        );

        // Whitespace-only draft before Ctrl+N must revert cleanly and never overwrite persisted title.
        let title_input2 = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题")
            .expect("inspector title input for second task");
        click_bounds(&mut ctx, &mut target, &mut app, title_input2);
        ctx.input.push_key(Key::SelectAll);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str("   ");
        assert!(ctx.frame(&mut target, &mut app).drawn);

        ctx.input.shortcuts.push(Shortcut::command('n'));
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let after_invalid = app
            .storage()
            .list_inbox_tasks(false)
            .expect("query inbox tasks");
        let second_task = after_invalid
            .iter()
            .find(|item| item.task.id == new_id)
            .expect("second task must remain valid");
        assert_eq!(second_task.task.title, "新建动作");
    }

    #[test]
    fn offscreen_close_requested_flushes_focused_inspector_draft_to_sqlite() {
        let dir = std::env::temp_dir().join(format!("fovea-close-flush-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        let task_id;
        {
            let mut app = FoveaApp::open(&db_path).expect("open file-backed FoveaApp");
            app.quick_capture_draft = "关窗前原标题".to_string();
            task_id = app.submit_quick_capture().expect("create task");

            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());
            assert!(ctx.frame(&mut target, &mut app).drawn);

            // Edit inspector title and keep focus (no Enter, no blur).
            let title_input = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题")
                .expect("inspector title input");
            click_bounds(&mut ctx, &mut target, &mut app, title_input);
            ctx.input.push_key(Key::SelectAll);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.text.push_str("关窗自动落盘新标题");
            let typed = ctx.frame(&mut target, &mut app);
            assert!(typed.drawn);
            assert!(typed.ime, "input should still hold focus prior to close");

            // Invoke native CPUI window close flow (including redraw frame when input is focused).
            assert!(
                simulate_window_close(&mut ctx, &mut target, &mut app),
                "window close should flush drafts and allow closing"
            );
        }

        // Reopen the same SQLite database and verify the draft was durably persisted.
        let reopened = FoveaApp::open(&db_path).expect("reopen FoveaApp");
        let persisted = reopened
            .tasks()
            .iter()
            .find(|item| item.task.id == task_id)
            .expect("task should exist after reopen");
        assert_eq!(persisted.task.title, "关窗自动落盘新标题");

        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offscreen_due_soon_highlight_inherited_due_badge_and_closed_project_exclusion() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let now_local = Local::now().naive_local();
        let tomorrow = (now_local.date() + chrono::TimeDelta::days(1))
            .format("%Y-%m-%d")
            .to_string();
        let far_future = (now_local.date() + chrono::TimeDelta::days(30))
            .format("%Y-%m-%d")
            .to_string();

        let due_soon_task = storage
            .create_task(CreateTaskInput {
                title: "明天截止任务".to_string(),
                due_at: Some(normalize_due_at(&tomorrow).unwrap()),
                ..CreateTaskInput::default()
            })
            .expect("create due-soon task");
        let future_task = storage
            .create_task(CreateTaskInput {
                title: "远期任务".to_string(),
                due_at: Some(normalize_due_at(&far_future).unwrap()),
                ..CreateTaskInput::default()
            })
            .expect("create future task");

        let overdue_project = storage
            .create_project(CreateProjectInput {
                title: "历史逾期项目".to_string(),
                due_at: Some(normalize_due_at("2020-01-01").unwrap()),
                ..CreateProjectInput::default()
            })
            .expect("create overdue project");
        let inherited_task = storage
            .create_task(CreateTaskInput {
                title: "子任务自身2030截止".to_string(),
                project_id: Some(overdue_project.id),
                due_at: Some(normalize_due_at("2030-01-01").unwrap()),
                ..CreateTaskInput::default()
            })
            .expect("create subtask with later own due");

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        // Dismiss workspace-wide startup due-notification banners so assertions below verify the
        // selected task card and inspector urgency badges in isolation.
        app.due_scheduler.dismiss_all();
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        // 1. DueSoon (tomorrow) shows amber warning badge in both selected card and inspector.
        app.selected_task_id = Some(due_soon_task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let due_soon_view = app
            .tasks()
            .iter()
            .find(|item| item.task.id == due_soon_task.id)
            .unwrap();
        let future_view = app
            .tasks()
            .iter()
            .find(|item| item.task.id == future_task.id)
            .unwrap();
        assert_eq!(
            crate::theme::task_urgency(due_soon_view, now_local, app.due_soon_days()),
            fovea_core::TaskUrgency::DueSoon
        );
        assert_eq!(
            crate::theme::task_urgency(future_view, now_local, app.due_soon_days()),
            fovea_core::TaskUrgency::None
        );

        let texts = all_access_texts(&ctx);
        assert!(
            texts.iter().any(|t| t == "即将到期"),
            "selected due-soon card should render 即将到期 badge; texts={texts:?}"
        );
        assert!(
            texts
                .iter()
                .any(|t| t.starts_with("即将到期 · ") && t.contains(&tomorrow)),
            "inspector should render 即将到期 badge with tomorrow's date; texts={texts:?}"
        );
        assert!(
            !texts.iter().any(|t| t.contains("已逾期")),
            "due-soon task must not show overdue text"
        );

        // Select the far-future task: inspector no longer shows 即将到期, while the unselected
        // tomorrow row still displays its compact 即将到期 highlight capsule!
        app.selected_task_id = Some(future_task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let texts_future = all_access_texts(&ctx);
        assert!(
            texts_future.iter().any(|t| t == "即将到期"),
            "unselected due-soon row should retain 即将到期 capsule"
        );
        assert!(
            !texts_future.iter().any(|t| t.starts_with("即将到期 · ")),
            "far-future task inspector must not display 即将到期 badge"
        );

        // 2. Project due 2020-01-01 + subtask own due 2030-01-01:
        //    Inspector badge MUST show effective inherited due (2020-01-01), NEVER "已逾期 · 2030-01-01".
        app.set_active_view(BuiltInView::Projects);
        app.select_project(overdue_project.id);
        app.selected_task_id = Some(inherited_task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let inherited_texts = all_access_texts(&ctx);
        assert!(
            inherited_texts
                .iter()
                .any(|t| t == "已逾期 · 继承截止 2020-01-01 23:59"),
            "inspector must display inherited overdue date 2020-01-01; texts={inherited_texts:?}"
        );
        assert!(
            !inherited_texts
                .iter()
                .any(|t| t.contains("已逾期 · 2030-01-01")),
            "inspector must NEVER display mismatched '已逾期 · 2030-01-01'"
        );
        assert_eq!(
            find_node_value(&ctx, Role::TextInput, "检查器截止日期").as_deref(),
            Some("2030-01-01 23:59"),
            "task's own due date input should remain independently editable"
        );

        // 3. Complete the owning project and turn on include_closed:
        //    Neither stage nor inspector may show 已逾期 or 即将到期 for the subtask.
        assert!(app.set_project_status(overdue_project.id, ProjectStatus::Completed));
        app.toggle_include_closed();
        app.select_project(overdue_project.id);
        app.selected_task_id = Some(inherited_task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let closed_texts = all_access_texts(&ctx);
        assert!(
            !closed_texts.iter().any(|t| t.contains("已逾期")),
            "subtask of completed project must not display 已逾期; texts={closed_texts:?}"
        );
        assert!(
            !closed_texts.iter().any(|t| t.contains("即将到期")),
            "subtask of completed project must not display 即将到期; texts={closed_texts:?}"
        );
    }

    #[test]
    fn offscreen_toolbar_quick_entry_always_captures_to_inbox_while_stage_capture_is_contextual() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let project = storage
            .create_project(CreateProjectInput {
                title: "敏捷迭代".to_string(),
                ..CreateProjectInput::default()
            })
            .expect("create project");

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.set_active_view(BuiltInView::Projects);
        app.select_project(project.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.counts().inbox_tasks, 0);
        assert!(app.tasks().is_empty());

        // 1. Click top toolbar `快速入口` -> type title -> Enter (no extra clicks).
        let qe_btn = find_node_bounds(&ctx, Role::Button, "快速入口")
            .expect("toolbar 快速入口 button should exist");
        click_bounds(&mut ctx, &mut target, &mut app, qe_btn);
        assert!(app.is_inbox_quick_entry_mode());

        ctx.input.text.push_str("直入收件箱事项");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(
            app.active_view(),
            BuiltInView::Projects,
            "toolbar Quick Entry must not hijack the currently browsed view"
        );
        assert_eq!(app.selected_project_id(), Some(project.id));
        assert_eq!(
            app.counts().inbox_tasks,
            1,
            "Inbox counter must immediately increment to 1"
        );
        assert!(
            app.tasks().is_empty(),
            "current project task count must remain 0"
        );
        assert!(
            !app.is_inbox_quick_entry_mode(),
            "inbox quick entry mode should reset after submit"
        );
        assert_eq!(
            app.appear.active_count(),
            0,
            "silent off-view Inbox capture must not queue stale appear animations"
        );

        let inbox_tasks = app
            .storage()
            .list_inbox_tasks(false)
            .expect("list inbox tasks");
        assert_eq!(inbox_tasks.len(), 1);
        assert_eq!(inbox_tasks[0].task.title, "直入收件箱事项");
        assert_eq!(inbox_tasks[0].task.project_id, None);

        // 2. Default stage quick-capture (without toolbar 快速入口) still assigns to the active project.
        let qc_input = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题")
            .expect("stage quick-capture input should exist");
        click_bounds(&mut ctx, &mut target, &mut app, qc_input);
        ctx.input.text.push_str("项目上下文事项");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.title, "项目上下文事项");
        assert_eq!(app.tasks()[0].task.project_id, Some(project.id));
        assert_eq!(
            app.counts().inbox_tasks,
            1,
            "contextual project task must not alter Inbox count"
        );
    }

    #[test]
    fn offscreen_virtualized_task_list_handles_5000_tasks_with_constant_a11y_nodes_and_scrolling() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        {
            let conn = storage.connection_mut();
            let tx = conn.transaction().expect("begin bulk insert tx");
            {
                let mut stmt = tx
                    .prepare(
                        "INSERT INTO tasks (id, title, order_mode, sort_key, flagged, created_at, modified_at)
                         VALUES (?1, ?2, 'parallel', ?3, 0, '2026-12-01T00:00:00Z', '2026-12-01T00:00:00Z')",
                    )
                    .expect("prepare bulk insert");
                for i in 1..=5_000_usize {
                    let id = Uuid::new_v4().to_string();
                    let title = format!("大列表任务 #{i:04}");
                    let sort_key = format!("a{i:06}");
                    stmt.execute([&id, &title, &sort_key])
                        .expect("insert bulk task");
                }
            }
            tx.commit().expect("commit 5000 tasks");
        }

        let mut app = FoveaApp::with_storage(storage).expect("init app with 5000 tasks");
        assert_eq!(app.tasks().len(), 5_000);

        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        // First frame + 3 hot frames.
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let top_node_count = ctx.accessibility().nodes.len();
        assert!(
            top_node_count < 600,
            "virtualized 5,000-task viewport must stay O(viewport) nodes, got {top_node_count}"
        );
        assert!(
            find_text_bounds(&ctx, "大列表任务 #0001").is_some(),
            "top row should be rendered at scroll=0"
        );
        assert!(
            find_text_bounds(&ctx, "大列表任务 #5000").is_none(),
            "off-screen row #5000 must not be built while scrolled at top"
        );

        let hot_start = Instant::now();
        for _ in 0..3 {
            assert!(ctx.frame(&mut target, &mut app).drawn);
        }
        let avg_hot_ms = hot_start.elapsed().as_secs_f64() * 1000.0 / 3.0;
        eprintln!(
            "[virtual-list-5000] top_a11y_nodes={top_node_count}, avg_hot_frame_ms={avg_hot_ms:.2}"
        );

        // Scroll all the way to the bottom via wheel input -> bottom task #5000 renders in view.
        ctx.input.pointer = Some((400.0, 400.0));
        ctx.input.scroll = 300_000.0;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let bottom_node_count = ctx.accessibility().nodes.len();
        assert!(
            bottom_node_count < 600,
            "scrolled 5,000-task viewport must stay O(viewport) nodes, got {bottom_node_count}"
        );
        let last_bounds = find_text_bounds(&ctx, "大列表任务 #5000")
            .expect("row #5000 must be rendered after scrolling to bottom");
        assert!(
            last_bounds.y0 >= 0.0 && last_bounds.y1 <= 740.0,
            "row #5000 should be visible inside the 740px window, got bounds={last_bounds:?}"
        );
        assert!(
            find_text_bounds(&ctx, "大列表任务 #0001").is_none(),
            "top row #0001 should be culled after scrolling to the bottom"
        );
    }

    #[test]
    fn offscreen_ctrl_n_on_long_list_scrolls_new_task_into_view_and_animates() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        for i in 1..=35 {
            storage
                .create_task(CreateTaskInput {
                    title: format!("既有任务 #{i:02}"),
                    ..CreateTaskInput::default()
                })
                .expect("create existing task");
        }

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());
        let mut now = Instant::now();

        let warmup = frame_at(&mut ctx, &mut target, &mut app, now);
        assert!(!warmup.repaint);
        assert!(
            find_text_bounds(&ctx, "既有任务 #01").is_some(),
            "list should start at top showing #01"
        );
        assert!(
            find_text_bounds(&ctx, "既有任务 #35").is_none(),
            "item #35 should start below the viewport"
        );

        // Press Ctrl+N while scrolled at the top -> new task appended at end MUST auto-scroll into view.
        now += Duration::from_millis(16);
        ctx.input.shortcuts.push(Shortcut::command('n'));
        let created_frame = frame_at(&mut ctx, &mut target, &mut app, now);
        let new_id = app.selected_task_id().expect("new task selected");

        assert!(
            created_frame.repaint,
            "new task should animate its 220ms entrance transition"
        );
        assert!(
            app.appear
                .current_progress(AppearEntity::Task(new_id))
                .is_some_and(|t| t < 1.0),
            "new task should be mid-appear on creation frame"
        );

        let new_bounds = find_label_bounds(&ctx, "新建动作")
            .expect("newly created task title label must be rendered inside viewport");
        assert!(
            new_bounds.y0 >= 100.0 && new_bounds.y1 <= 740.0,
            "newly created task must auto-scroll into the 740px visible viewport, got y=[{}, {}]",
            new_bounds.y0,
            new_bounds.y1
        );

        // Advance virtual time > 300ms -> animation settles to repaint == false, still visible in viewport.
        let tail = step_virtual_frames(&mut ctx, &mut target, &mut app, &mut now, 340);
        assert_eq!(app.appear.active_count(), 0);
        assert!(
            !tail.last().unwrap().repaint,
            "animation must converge to repaint == false after >300ms"
        );
        let settled_bounds = find_label_bounds(&ctx, "新建动作")
            .expect("settled new task title label must remain visible");
        assert!(
            settled_bounds.y0 >= 100.0 && settled_bounds.y1 <= 740.0,
            "settled new task must remain inside viewport, got y=[{}, {}]",
            settled_bounds.y0,
            settled_bounds.y1
        );
    }

    #[test]
    fn offscreen_hidden_sidebar_new_tag_does_not_replay_appear_after_60s() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let existing_tag = storage
            .create_tag(CreateTagInput {
                title: "初始标签".to_string(),
                ..CreateTagInput::default()
            })
            .expect("create initial tag");
        let task = storage
            .create_task(CreateTaskInput {
                title: "标签视图测试任务".to_string(),
                tag_ids: vec![existing_tag.id],
                ..CreateTaskInput::default()
            })
            .expect("create task");

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());
        let mut now = Instant::now();

        app.set_active_view(BuiltInView::Tags);
        app.select_tag(existing_tag.id);
        app.selected_task_id = Some(task.id);
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);

        // Hide sidebar with Ctrl+B and settle.
        now += Duration::from_millis(16);
        ctx.input.shortcuts.push(Shortcut::command('b'));
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);
        assert!(!app.show_sidebar());
        let _ = step_virtual_frames(&mut ctx, &mut target, &mut app, &mut now, 200);

        // Create and attach a new tag via the inspector '+' popover while the sidebar is hidden.
        let add_tag_btn = find_node_bounds(&ctx, Role::Button, "添加任务标签")
            .expect("inspector '+' add tag button should exist");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, add_tag_btn, &mut now);
        let tag_input = find_node_bounds(&ctx, Role::TextInput, "检查器标签输入")
            .expect("tag picker input should open");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, tag_input, &mut now);
        ctx.input.pointer = None;

        now += Duration::from_millis(16);
        ctx.input.text.push_str("隐藏时新建标签");
        ctx.input.shortcuts.push(Shortcut::new(Key::Enter));
        ctx.input.push_key(Key::Enter);
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);

        assert!(
            app.tags().iter().any(|s| s.tag.title == "隐藏时新建标签"),
            "new tag must be persisted and loaded"
        );
        assert_eq!(
            app.appear.active_count(),
            0,
            "creating a tag while sidebar is hidden must not enqueue an outline appear entry"
        );

        // Wait until settled (repaint == false).
        let settled_tail = step_virtual_frames(&mut ctx, &mut target, &mut app, &mut now, 240);
        assert!(!settled_tail.last().unwrap().repaint);

        // Advance virtual clock by 60 seconds and reopen sidebar with Ctrl+B -> MUST be static!
        now += Duration::from_secs(60);
        ctx.input.shortcuts.push(Shortcut::command('b'));
        let reopen_frame = frame_at(&mut ctx, &mut target, &mut app, now);
        assert!(app.show_sidebar());
        assert!(
            find_text_bounds(&ctx, "隐藏时新建标签").is_some(),
            "reopened Tags outline must render the tag created 60s ago"
        );
        assert_eq!(app.appear.active_count(), 0);
        assert!(
            !reopen_frame.repaint,
            "reopening sidebar 60s later must NOT replay stale appear animation (repaint must be false)"
        );
    }

    // -----------------------------------------------------------------------
    // Round-2 Review Regression Tests (Items 1..=9)
    // -----------------------------------------------------------------------

    /// Item 1: Opening main-stage inline project title / note editors (untouched) while modifying
    /// the same project in the right-hand inspector must never write back the stale initial values
    /// on `Ctrl+N` or `close_requested`.
    #[test]
    fn offscreen_dual_project_editors_do_not_clobber_inspector_edits() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let project = storage
            .create_project(CreateProjectInput {
                title: "initial title".to_string(),
                note: None,
                ..CreateProjectInput::default()
            })
            .expect("create project");

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());
        let mut now = Instant::now();

        app.set_active_view(BuiltInView::Projects);
        app.select_project(project.id);
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);

        // Open main-stage "编辑项目标题" and leave it untouched ("initial title").
        let edit_title_btn = find_node_bounds(&ctx, Role::Button, "编辑项目标题")
            .expect("main-stage edit project title button should exist");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, edit_title_btn, &mut now);
        assert_eq!(app.editing_project_title, Some(project.id));

        // Edit project title in the right-hand inspector (without blurring) and press Ctrl+N.
        let insp_title = find_node_bounds(&ctx, Role::TextInput, "检查器项目标题")
            .expect("inspector project title input should exist");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, insp_title, &mut now);
        ctx.input.pointer = None;

        now += Duration::from_millis(16);
        ctx.input.push_key(Key::SelectAll);
        ctx.input.text.push_str("inspector updated title");
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);

        now += Duration::from_millis(16);
        ctx.input.shortcuts.push(Shortcut::command('n'));
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);

        let persisted_after_ctrl_n = app
            .storage()
            .get_project(project.id)
            .unwrap()
            .expect("project exists");
        assert_eq!(
            persisted_after_ctrl_n.title, "inspector updated title",
            "untouched main-stage title editor must not overwrite inspector title on Ctrl+N"
        );

        // Now test project note: switch back to project inspector, open empty main-stage note
        // editor (untouched), type "latest note" in inspector note, and close the window.
        let inspect_proj_btn = find_node_bounds(&ctx, Role::Button, "检查当前项目")
            .expect("inspect current project button should exist");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, inspect_proj_btn, &mut now);

        let edit_note_btn = find_node_bounds(&ctx, Role::Button, "编辑项目备注")
            .expect("main-stage edit project note button should exist");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, edit_note_btn, &mut now);
        assert_eq!(app.editing_project_note, Some(project.id));

        let insp_note = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器项目备注")
            .expect("inspector project note textarea should exist");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, insp_note, &mut now);
        ctx.input.pointer = None;

        now += Duration::from_millis(16);
        ctx.input.text.push_str("latest note");
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);

        assert!(simulate_window_close(&mut ctx, &mut target, &mut app));
        let persisted_after_close = app
            .storage()
            .get_project(project.id)
            .unwrap()
            .expect("project exists after close");
        assert_eq!(
            persisted_after_close.note.as_deref(),
            Some("latest note"),
            "untouched empty main-stage note editor must not overwrite inspector note on close"
        );
    }

    /// Item 2: Text/IME input (`"TAIL"`) and `Ctrl+N` arriving in the same CPUI input queue before
    /// the next frame must append `"TAIL"` to the focused inspector draft and flush `"prefixTAIL"`
    /// to SQLite before creating and selecting the new default task.
    #[test]
    fn offscreen_same_frame_tail_text_and_ctrl_n_preserves_full_title() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let original = storage
            .create_task(CreateTaskInput {
                title: "prefix".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create prefix task");

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.selected_task_id = Some(original.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Focus inspector title input and place caret at end of "prefix".
        let title_input = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题")
            .expect("inspector title input should exist");
        click_bounds(&mut ctx, &mut target, &mut app, title_input);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Enqueue trailing text "TAIL" AND Ctrl+N in the exact same frame!
        ctx.input.text.push_str("TAIL");
        ctx.input.shortcuts.push(Shortcut::command('n'));
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let saved_original = app
            .storage()
            .get_task(original.id)
            .unwrap()
            .expect("original task exists");
        assert_eq!(
            saved_original.title, "prefixTAIL",
            "same-frame trailing text before Ctrl+N must be saved on the original task"
        );

        let new_id = app
            .selected_task_id()
            .expect("new task should be selected after Ctrl+N");
        assert_ne!(new_id, original.id);
        let new_task = app.storage().get_task(new_id).unwrap().unwrap();
        assert_eq!(new_task.title, "新建动作");
    }

    /// Item 3: When SQLite write fails (`database is locked` via external `BEGIN IMMEDIATE` or a
    /// failing UPDATE trigger), `close_requested` must return `false`, `Ctrl+N` must abort without
    /// switching selection or clearing the error, clicking another input must NOT revert the
    /// unsaved draft, and releasing the lock must allow retry & save on close.
    #[test]
    fn offscreen_write_lock_blocks_close_and_selection_switch_preserving_draft() {
        let dir = std::env::temp_dir().join(format!("fovea-lock-guard-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        let original_id = {
            let mut init = Storage::open(&db_path).expect("open init storage");
            init.create_task(CreateTaskInput {
                title: "old title".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create original task")
            .id
        };

        let mut app = FoveaApp::open(&db_path).expect("open app");
        app.storage()
            .connection()
            .busy_timeout(Duration::from_millis(0))
            .expect("zero busy_timeout for immediate lock test");
        let second_conn = Storage::open(&db_path).expect("open second connection");

        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.selected_task_id = Some(original_id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Focus inspector title and type "unsaved new title".
        let title_input = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题")
            .expect("inspector title input should exist");
        click_bounds(&mut ctx, &mut target, &mut app, title_input);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::SelectAll);
        ctx.input.text.push_str("unsaved new title");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            find_node_value(&ctx, Role::TextInput, "检查器任务标题").as_deref(),
            Some("unsaved new title")
        );

        // Second connection holds BEGIN IMMEDIATE write lock!
        second_conn
            .connection()
            .execute_batch("BEGIN IMMEDIATE;")
            .expect("acquire write lock on second conn");

        // 1. Window close must fail and stay open, preserving draft & error.
        assert!(
            !simulate_window_close(&mut ctx, &mut target, &mut app),
            "window close must stay blocked when flushing dirty draft fails on locked DB"
        );
        assert!(app.last_error().is_some());
        assert_eq!(app.inspector.task_drafts.title, "unsaved new title");
        assert_eq!(app.inspector.task_drafts.last_synced_title, "old title");

        // 2. Clicking another input (note textarea) triggers blur on title input -> fails on lock,
        //    and MUST NOT revert the title input text back to "old title"!
        let note_input = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注")
            .expect("inspector note textarea should exist");
        click_bounds(&mut ctx, &mut target, &mut app, note_input);
        ctx.input.pointer = None;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            find_node_value(&ctx, Role::TextInput, "检查器任务标题").as_deref(),
            Some("unsaved new title"),
            "blurring title after failed write must keep user's unsaved text instead of reverting"
        );
        assert!(app.last_error().is_some());

        // 3. Pressing Ctrl+N while write lock is held must abort without creating or switching.
        ctx.input.shortcuts.push(Shortcut::command('n'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.selected_task_id(), Some(original_id));
        assert_eq!(app.tasks().len(), 1);
        assert!(app.last_error().is_some());

        // Release write lock on second connection.
        second_conn
            .connection()
            .execute_batch("ROLLBACK;")
            .expect("release write lock");

        // 4. Simulate a trigger that rejects ONLY UPDATE on tasks (allowing INSERT): Ctrl+N must
        //    still abort, keep selected task, keep draft, and NOT clear last_error!
        app.storage()
            .connection()
            .execute_batch(
                "CREATE TEMP TRIGGER reject_task_title_update
                 BEFORE UPDATE OF title ON tasks
                 BEGIN
                     SELECT RAISE(ABORT, 'simulated update rejection');
                 END;",
            )
            .expect("install update rejection trigger");
        ctx.input.shortcuts.push(Shortcut::command('n'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.selected_task_id(), Some(original_id));
        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.inspector.task_drafts.title, "unsaved new title");
        assert!(
            app.last_error().is_some(),
            "failed flush must preserve error banner instead of creating a task and clearing it"
        );

        // Drop the simulated trigger and retry close_requested -> must succeed and persist!
        app.storage()
            .connection()
            .execute_batch("DROP TRIGGER reject_task_title_update;")
            .expect("drop trigger");
        assert!(
            simulate_window_close(&mut ctx, &mut target, &mut app),
            "window close must succeed once lock/error clears and persist dirty draft"
        );
        drop(app);
        drop(second_conn);

        let reopened = Storage::open(&db_path).expect("reopen db");
        let saved = reopened
            .get_task(original_id)
            .unwrap()
            .expect("task persisted");
        assert_eq!(saved.title, "unsaved new title");

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Item 4: Dragging the main task list scrollbar thumb continuously across 5,000 items at
    /// `1120x740` from `(810, 183)` through `y = 250, 330, 420, 520, 620, 727` must render visible
    /// task titles and non-blank stage pixels on EVERY SINGLE move frame while keeping O(1) nodes.
    #[test]
    fn offscreen_5000_tasks_scrollbar_thumb_drag_renders_visible_rows_every_frame() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        {
            let tx = storage.connection_mut().transaction().unwrap();
            let now_ts = "2026-12-03T10:00:00.000Z";
            let mut stmt = tx
                .prepare(
                    "INSERT INTO tasks (id, title, sort_key, order_mode, flagged, created_at, modified_at)
                     VALUES (?1, ?2, ?3, 'parallel', 0, ?4, ?4)",
                )
                .unwrap();
            for i in 0..5000_usize {
                let id = Uuid::new_v4().to_string();
                let title = format!("滑块压力任务 #{i:04}");
                let sort_key = format!("a{i:05}");
                stmt.execute((id, title, sort_key, now_ts)).unwrap();
            }
            drop(stmt);
            tx.commit().unwrap();
        }

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        assert_eq!(app.tasks().len(), 5000);

        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        // Warm up initial layout and hover stage so the scrollbar thumb becomes visible.
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = Some((810.0, 183.0));
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Press the scrollbar thumb at (810, 183).
        ctx.input.pointer = Some((810.0, 183.0));
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let stage_vp = app.task_list_viewport_rect;
        assert!(stage_vp.h > 400.0, "stage viewport should be laid out");

        let mut last_min_index: Option<usize> = None;
        for drag_y in [250.0_f32, 330.0, 420.0, 520.0, 620.0, 727.0] {
            ctx.input.pointer = Some((810.0, drag_y));
            ctx.input.down = true;
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let tree = ctx.accessibility();
            assert!(
                tree.nodes.len() < 350,
                "virtualized 5,000-task list must keep O(1) AccessKit nodes during drag at y={drag_y} (got {})",
                tree.nodes.len()
            );

            let mut visible_indices: Vec<usize> = Vec::new();
            for (_, node) in &tree.nodes {
                if node.role() == Role::Label
                    && let Some(val) = node.value()
                    && let Some(num_str) = val.strip_prefix("滑块压力任务 #")
                    && let Ok(idx) = num_str.parse::<usize>()
                    && let Some(b) = node.bounds()
                    && b.y1 > f64::from(stage_vp.y)
                    && b.y0 < f64::from(stage_vp.y + stage_vp.h)
                {
                    visible_indices.push(idx);
                }
            }
            assert!(
                !visible_indices.is_empty(),
                "scrollbar drag frame at y={drag_y} rendered 0 visible task titles (blank frame!)"
            );
            let min_idx = *visible_indices.iter().min().unwrap();
            if let Some(prev_min) = last_min_index {
                assert!(
                    min_idx > prev_min,
                    "continuous downward thumb drag should advance visible task indices (y={drag_y}: prev_min={prev_min}, min_idx={min_idx})"
                );
            }
            last_min_index = Some(min_idx);

            // Also inspect the actual rendered pixels in the central 500x450 region of the stage.
            let snap = target.snapshot();
            let snap_w = snap.width as usize;
            let snap_h = snap.height as usize;
            let x0 = (stage_vp.x as usize + 40).min(snap_w.saturating_sub(500));
            let y0 = (stage_vp.y as usize + 20).min(snap_h.saturating_sub(450));
            let first_px = snap.pixels[y0 * snap_w + x0];
            let mut has_contrast = false;
            'pixels: for py in y0..(y0 + 450).min(snap_h) {
                let row = &snap.pixels[py * snap_w..(py + 1) * snap_w];
                for &px in &row[x0..(x0 + 500).min(snap_w)] {
                    if px != first_px {
                        has_contrast = true;
                        break 'pixels;
                    }
                }
            }
            assert!(
                has_contrast,
                "stage middle 500x450 pixels at drag y={drag_y} must not be solid uniform blank color"
            );
        }

        // Release thumb cleanly.
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
    }

    /// Item 5: Typing a draft after opening toolbar Quick Entry and then explicitly invoking
    /// `Ctrl+N` or clicking `+ 新建动作` must create the task in the current project context (NOT
    /// hijacked to Inbox), while pressing Enter inside Quick Entry still captures to Inbox.
    #[test]
    fn offscreen_quick_entry_draft_with_ctrl_n_or_new_action_uses_current_project_context() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let project = storage
            .create_project(CreateProjectInput {
                title: "核心交付项目".to_string(),
                ..CreateProjectInput::default()
            })
            .expect("create project");

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.set_active_view(BuiltInView::Projects);
        app.select_project(project.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Open toolbar Quick Entry, type title, then press Ctrl+N -> belongs to current project!
        let qe_btn = find_node_bounds(&ctx, Role::Button, "快速入口")
            .expect("toolbar Quick Entry button should exist");
        click_bounds(&mut ctx, &mut target, &mut app, qe_btn);
        ctx.input.pointer = None;
        assert!(app.is_inbox_quick_entry_mode());

        ctx.input.text.push_str("上下文动作一");
        ctx.input.shortcuts.push(Shortcut::command('n'));
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert!(!app.is_inbox_quick_entry_mode());
        assert_eq!(app.counts().inbox_tasks, 0);
        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.title, "上下文动作一");
        assert_eq!(app.tasks()[0].task.project_id, Some(project.id));
        assert_eq!(app.selected_task_id(), Some(app.tasks()[0].task.id));

        // 2. Open toolbar Quick Entry again, type title, then click toolbar "+ 新建动作" -> belongs to current project!
        let qe_btn = find_node_bounds(&ctx, Role::Button, "快速入口").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, qe_btn);
        ctx.input.pointer = None;
        assert!(app.is_inbox_quick_entry_mode());

        ctx.input.text.push_str("上下文动作二");
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let new_action_btn = find_node_bounds(&ctx, Role::Button, "新建动作")
            .expect("toolbar 新建动作 button should exist");
        click_bounds(&mut ctx, &mut target, &mut app, new_action_btn);
        ctx.input.pointer = None;

        assert!(!app.is_inbox_quick_entry_mode());
        assert_eq!(app.counts().inbox_tasks, 0);
        assert_eq!(app.tasks().len(), 2);
        let second = app
            .tasks()
            .iter()
            .find(|item| item.task.title == "上下文动作二")
            .expect("second action created in project");
        assert_eq!(second.task.project_id, Some(project.id));
        assert_eq!(app.selected_task_id(), Some(second.task.id));

        // 3. Pressing Enter directly in Quick Entry still routes to Inbox.
        let qe_btn = find_node_bounds(&ctx, Role::Button, "快速入口").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, qe_btn);
        ctx.input.pointer = None;
        ctx.input.text.push_str("收件箱灵感");
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.counts().inbox_tasks, 1);
        assert_eq!(app.tasks().len(), 2);
    }

    /// Item 6: Cross-connection tag deletion, concurrent duplicate creation, and concurrent task
    /// deletion while the inspector tag popover is open must all resolve cleanly and keep caches
    /// synchronized with SQLite.
    #[test]
    fn offscreen_cross_connection_tag_delete_and_duplicate_races_resolve_atomically() {
        let dir = std::env::temp_dir().join(format!("fovea-tag-race-ui-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        let (task_id, deleted_tag_id) = {
            let mut init = Storage::open(&db_path).expect("init storage");
            let tag = init
                .create_tag(CreateTagInput {
                    title: "旧标签".to_string(),
                    ..CreateTagInput::default()
                })
                .unwrap();
            let task = init
                .create_task(CreateTaskInput {
                    title: "竞态测试任务".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap();
            (task.id, tag.id)
        };

        let mut app = FoveaApp::open(&db_path).expect("open app");
        let mut ext = Storage::open(&db_path).expect("open external storage");

        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.selected_task_id = Some(task_id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Case A: Open tag popover, external conn deletes "旧标签", UI types "旧标签" + Enter.
        let add_btn = find_node_bounds(&ctx, Role::Button, "添加任务标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, add_btn);
        let tag_input = find_node_bounds(&ctx, Role::TextInput, "检查器标签输入").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, tag_input);
        ctx.input.pointer = None;

        ext.soft_delete_tag(deleted_tag_id).unwrap();

        ctx.input.text.push_str("旧标签");
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert!(
            app.last_error().is_none(),
            "recreating concurrently deleted tag should succeed without error: {:?}",
            app.last_error()
        );
        assert_eq!(app.tags().len(), 1);
        assert_ne!(app.tags()[0].tag.id, deleted_tag_id);
        assert_eq!(app.selected_task().unwrap().tags.len(), 1);
        assert_eq!(app.selected_task().unwrap().tags[0].title, "旧标签");

        // Case B: External conn creates "外部并发标签", UI types "外部并发标签" + Enter -> reuses & attaches!
        let ext_tag = ext
            .create_tag(CreateTagInput {
                title: "外部并发标签".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();
        let add_btn = find_node_bounds(&ctx, Role::Button, "添加任务标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, add_btn);
        let tag_input = find_node_bounds(&ctx, Role::TextInput, "检查器标签输入").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, tag_input);
        ctx.input.pointer = None;

        ctx.input.text.push_str("外部并发标签");
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert!(
            app.last_error().is_none(),
            "concurrently created same-name tag must be reused & attached with zero error: {:?}",
            app.last_error()
        );
        assert_eq!(app.tags().len(), 2);
        assert_eq!(app.selected_task().unwrap().tags.len(), 2);
        assert!(
            app.selected_task()
                .unwrap()
                .tags
                .iter()
                .any(|t| t.id == ext_tag.id)
        );

        // Case C: External conn deletes the current task, UI types "任务已删标签" + Enter -> error + cache refreshed to 0!
        let add_btn = find_node_bounds(&ctx, Role::Button, "添加任务标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, add_btn);
        let tag_input = find_node_bounds(&ctx, Role::TextInput, "检查器标签输入").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, tag_input);
        ctx.input.pointer = None;

        ext.soft_delete_task(task_id).unwrap();

        ctx.input.text.push_str("任务已删标签");
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert!(app.last_error().is_some());
        assert_eq!(
            app.tasks().len(),
            0,
            "task cache must refresh immediately to 0 after NotFound"
        );
        assert_eq!(app.counts().inbox_tasks, 0);

        drop(app);
        drop(ext);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Item 7: An Inbox subtask inheriting a flag from its flagged parent task (`project_id = None`)
    /// must display `"继承自父任务"` / `"旗标继承自父任务"` in both the row and inspector — never
    /// claiming `"继承自项目"` or `"所属项目"`.
    #[test]
    fn offscreen_parent_task_inherited_flag_displays_parent_task_source_not_project() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let parent = storage
            .create_task(CreateTaskInput {
                title: "带旗父任务".to_string(),
                flagged: true,
                ..CreateTaskInput::default()
            })
            .expect("create flagged parent");
        let child = storage
            .create_task(CreateTaskInput {
                title: "继承父任务旗标子任务".to_string(),
                parent_task_id: Some(parent.id),
                flagged: false,
                ..CreateTaskInput::default()
            })
            .expect("create unflagged child");

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.selected_task_id = Some(child.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let texts = all_access_texts(&ctx);
        assert!(
            texts.iter().any(|t| t == "继承自父任务"),
            "task row chip must say 继承自父任务; texts={texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.contains("旗标继承自父任务")),
            "inspector hint must say 旗标继承自父任务; texts={texts:?}"
        );
        assert!(
            texts.iter().any(|t| t == "已标注（继承自父任务）"),
            "inspector flag button aria_value must say 已标注（继承自父任务）; texts={texts:?}"
        );
        assert!(
            !texts
                .iter()
                .any(|t| t == "继承自项目" || t.contains("旗标继承自所属项目")),
            "inbox subtask without a project must never display 项目 as its flag source; texts={texts:?}"
        );
    }

    /// Item 9: Configuring `settings.due_soon_days = 7` in SQLite must cause active tasks AND
    /// active projects due in 4 days to highlight as `DueSoon` (`即将到期`) in both the main stage
    /// and the right-hand inspector.
    #[test]
    fn offscreen_custom_due_soon_days_setting_highlights_task_and_project_in_stage_and_inspector() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let now_local = Local::now().naive_local();
        let in_4_days_date = (now_local.date() + chrono::Duration::days(4))
            .format("%Y-%m-%d")
            .to_string();
        let in_4_days = normalize_due_at(&in_4_days_date).expect("normalize +4d due");

        let project = storage
            .create_project(CreateProjectInput {
                title: "四日后截止项目".to_string(),
                due_at: Some(in_4_days.clone()),
                ..CreateProjectInput::default()
            })
            .expect("create project");
        let task = storage
            .create_task(CreateTaskInput {
                title: "四日后截止任务".to_string(),
                due_at: Some(in_4_days),
                ..CreateTaskInput::default()
            })
            .expect("create task");

        // Write settings.due_soon_days = 7 directly to SQLite settings table before opening app.
        storage
            .connection()
            .execute(
                "INSERT INTO settings (key, value_json, modified_at) VALUES ('due_soon_days', '7', '2026-12-03T00:00:00.000Z')",
                [],
            )
            .expect("insert due_soon_days=7");

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        assert_eq!(app.due_soon_days(), 7);

        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        // 1. Check active Inbox task due in 4 days in main stage & task inspector.
        app.selected_task_id = Some(task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let task_view = app
            .tasks()
            .iter()
            .find(|item| item.task.id == task.id)
            .unwrap();
        assert_eq!(
            crate::theme::task_urgency(task_view, now_local, app.due_soon_days()),
            fovea_core::TaskUrgency::DueSoon
        );
        let inbox_texts = all_access_texts(&ctx);
        assert!(
            inbox_texts.iter().any(|t| t == "即将到期"),
            "task stage card should render 即将到期 badge under due_soon_days=7; texts={inbox_texts:?}"
        );
        assert!(
            inbox_texts
                .iter()
                .any(|t| t.starts_with("即将到期 · ") && t.contains(&in_4_days_date)),
            "task inspector should render 即将到期 badge under due_soon_days=7; texts={inbox_texts:?}"
        );

        // 2. Check active Project due in 4 days in Projects stage header & project inspector.
        app.set_active_view(BuiltInView::Projects);
        app.select_project(project.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let proj_texts = all_access_texts(&ctx);
        assert!(
            proj_texts.iter().any(|t| t == "即将到期"),
            "project stage header should render 即将到期 chip under due_soon_days=7; texts={proj_texts:?}"
        );
        assert!(
            proj_texts
                .iter()
                .any(|t| t.starts_with("即将到期 · ") && t.contains(&in_4_days_date)),
            "project inspector should render 即将到期 badge under due_soon_days=7; texts={proj_texts:?}"
        );
    }

    // -----------------------------------------------------------------------
    // Round-3 Review Regression Tests (Items 1..=7)
    // -----------------------------------------------------------------------

    /// Round-3 Item 1: When TWO editors for the same project (stage title / stage note / outline
    /// rename vs right-hand inspector) are BOTH modified, the last actual edit MUST always win
    /// across `Ctrl+N`, blur-then-close, and direct close — in both directions!
    #[test]
    fn offscreen_competing_modified_project_editors_always_persist_latest_edit() {
        #[derive(Clone, Copy)]
        enum ExitPath {
            CtrlN,
            BlurThenClose,
            DirectClose,
        }

        #[derive(Clone, Copy)]
        enum EntryKind {
            StageTitle,
            StageNote,
            OutlineRename,
        }

        // Forward order: modify stage/outline first (`EARLIER_STAGE`), then inspector (`LATEST_INSPECTOR`).
        for kind in [
            EntryKind::StageTitle,
            EntryKind::StageNote,
            EntryKind::OutlineRename,
        ] {
            for exit in [
                ExitPath::CtrlN,
                ExitPath::BlurThenClose,
                ExitPath::DirectClose,
            ] {
                let mut storage = Storage::open_in_memory().expect("in-memory storage");
                let project = storage
                    .create_project(CreateProjectInput {
                        title: "initial".to_string(),
                        note: None,
                        ..CreateProjectInput::default()
                    })
                    .expect("create project");
                let mut app = FoveaApp::with_storage(storage).expect("init app");
                let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
                let mut ctx = headless_context(Theme::light());

                app.set_active_view(BuiltInView::Projects);
                app.select_project(project.id);
                assert!(ctx.frame(&mut target, &mut app).drawn);

                // Step 1: Type EARLIER_STAGE in stage title / stage note / outline rename.
                match kind {
                    EntryKind::StageTitle => {
                        let btn = find_node_bounds(&ctx, Role::Button, "编辑项目标题").unwrap();
                        click_bounds(&mut ctx, &mut target, &mut app, btn);
                        ctx.input.pointer = None;
                        ctx.input.push_key(Key::SelectAll);
                        ctx.input.text.push_str("EARLIER_STAGE");
                        assert!(ctx.frame(&mut target, &mut app).drawn);
                    }
                    EntryKind::StageNote => {
                        let btn = find_node_bounds(&ctx, Role::Button, "编辑项目备注").unwrap();
                        click_bounds(&mut ctx, &mut target, &mut app, btn);
                        ctx.input.pointer = None;
                        ctx.input.push_key(Key::SelectAll);
                        ctx.input.text.push_str("EARLIER_STAGE");
                        assert!(ctx.frame(&mut target, &mut app).drawn);
                    }
                    EntryKind::OutlineRename => {
                        let btn = find_node_bounds(&ctx, Role::Button, "重命名项目").unwrap();
                        click_bounds(&mut ctx, &mut target, &mut app, btn);
                        ctx.input.pointer = None;
                        ctx.input.push_key(Key::SelectAll);
                        ctx.input.text.push_str("EARLIER_STAGE");
                        assert!(ctx.frame(&mut target, &mut app).drawn);
                    }
                }

                // Step 2: Edit the exact same field in the right-hand inspector to LATEST_INSPECTOR.
                let (insp_role, insp_label, blur_role, blur_label) = match kind {
                    EntryKind::StageTitle | EntryKind::OutlineRename => (
                        Role::TextInput,
                        "检查器项目标题",
                        Role::MultilineTextInput,
                        "检查器项目备注",
                    ),
                    EntryKind::StageNote => (
                        Role::MultilineTextInput,
                        "检查器项目备注",
                        Role::TextInput,
                        "检查器项目标题",
                    ),
                };
                let insp_bounds = find_node_bounds(&ctx, insp_role, insp_label).unwrap();
                click_bounds(&mut ctx, &mut target, &mut app, insp_bounds);
                ctx.input.pointer = None;
                ctx.input.push_key(Key::SelectAll);
                ctx.input.text.push_str("LATEST_INSPECTOR");
                assert!(ctx.frame(&mut target, &mut app).drawn);

                // Step 3: Exit via Ctrl+N, blur-then-close, or direct close.
                match exit {
                    ExitPath::CtrlN => {
                        ctx.input.shortcuts.push(Shortcut::command('n'));
                        assert!(ctx.frame(&mut target, &mut app).drawn);
                    }
                    ExitPath::BlurThenClose => {
                        let other_bounds = find_node_bounds(&ctx, blur_role, blur_label).unwrap();
                        click_bounds(&mut ctx, &mut target, &mut app, other_bounds);
                        ctx.input.pointer = None;
                        let mid = app.storage().get_project(project.id).unwrap().unwrap();
                        match kind {
                            EntryKind::StageTitle | EntryKind::OutlineRename => {
                                assert_eq!(mid.title, "LATEST_INSPECTOR");
                            }
                            EntryKind::StageNote => {
                                assert_eq!(mid.note.as_deref(), Some("LATEST_INSPECTOR"));
                            }
                        }
                        assert!(simulate_window_close(&mut ctx, &mut target, &mut app));
                    }
                    ExitPath::DirectClose => {
                        assert!(simulate_window_close(&mut ctx, &mut target, &mut app));
                    }
                }

                let saved = app.storage().get_project(project.id).unwrap().unwrap();
                match kind {
                    EntryKind::StageTitle | EntryKind::OutlineRename => {
                        assert_eq!(
                            saved.title, "LATEST_INSPECTOR",
                            "latest inspector edit must beat earlier stage/outline edit"
                        );
                    }
                    EntryKind::StageNote => {
                        assert_eq!(
                            saved.note.as_deref(),
                            Some("LATEST_INSPECTOR"),
                            "latest inspector note must beat earlier stage note"
                        );
                    }
                }
            }
        }

        // Reverse order: edit inspector FIRST (`EARLIER_INSPECTOR`), then stage title (`LATEST_STAGE`),
        // then direct close -> SQLite must store `LATEST_STAGE`.
        {
            let mut storage = Storage::open_in_memory().expect("in-memory storage");
            let project = storage
                .create_project(CreateProjectInput {
                    title: "initial".to_string(),
                    ..CreateProjectInput::default()
                })
                .expect("create project");
            let mut app = FoveaApp::with_storage(storage).expect("init app");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.set_active_view(BuiltInView::Projects);
            app.select_project(project.id);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            // Open stage title editor, then edit inspector first, then edit stage title last.
            let edit_btn = find_node_bounds(&ctx, Role::Button, "编辑项目标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, edit_btn);
            let insp_title = find_node_bounds(&ctx, Role::TextInput, "检查器项目标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, insp_title);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::SelectAll);
            ctx.input.text.push_str("EARLIER_INSPECTOR");
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let stage_title = find_node_bounds(&ctx, Role::TextInput, "项目标题输入框").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, stage_title);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::SelectAll);
            ctx.input.text.push_str("LATEST_STAGE");
            assert!(ctx.frame(&mut target, &mut app).drawn);

            assert!(simulate_window_close(&mut ctx, &mut target, &mut app));
            let saved = app.storage().get_project(project.id).unwrap().unwrap();
            assert_eq!(saved.title, "LATEST_STAGE");
        }
    }

    /// Round-3 Item 2: Closing/completing/dropping a task or project MUST flush pending valid
    /// drafts FIRST so neither previously lock-failed task drafts nor live stage project title/note
    /// drafts are ever discarded when the item leaves the active list.
    #[test]
    fn offscreen_terminating_task_or_project_flushes_pending_drafts_first() {
        let dir = std::env::temp_dir().join(format!("fovea-term-flush-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        // Part A: Task inspector title edited while locked -> blurred -> lock released -> click
        // inspector "任务状态：已完成" -> reopen disk DB -> both title AND Completed persisted!
        let task_id = {
            let mut init = Storage::open(&db_path).expect("open init storage");
            init.create_task(CreateTaskInput {
                title: "新建动作".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create task")
            .id
        };

        {
            let mut app = FoveaApp::open(&db_path).expect("open app");
            app.storage()
                .connection()
                .busy_timeout(Duration::from_millis(0))
                .unwrap();
            let second_conn = Storage::open(&db_path).expect("second conn");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.selected_task_id = Some(task_id);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let title_input = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, title_input);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::SelectAll);
            ctx.input.text.push_str("锁后补写的新任务标题");
            assert!(ctx.frame(&mut target, &mut app).drawn);

            // Acquire external write lock and blur title input (clicks note textarea).
            second_conn
                .connection()
                .execute_batch("BEGIN IMMEDIATE;")
                .unwrap();
            let note_input =
                find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, note_input);
            ctx.input.pointer = None;
            assert!(app.last_error().is_some());
            assert_eq!(app.inspector.task_drafts.title, "锁后补写的新任务标题");

            // Release lock, then directly click inspector "任务状态：已完成".
            second_conn.connection().execute_batch("ROLLBACK;").unwrap();
            let done_btn = find_node_bounds(&ctx, Role::Button, "任务状态：已完成").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, done_btn);
            ctx.input.pointer = None;
            assert!(app.last_error().is_none());
            assert!(
                app.tasks().is_empty(),
                "completed task should leave active Inbox when include_closed is false"
            );
            assert!(simulate_window_close(&mut ctx, &mut target, &mut app));
        }

        let reopened = Storage::open(&db_path).expect("reopen disk db");
        let saved_task = reopened.get_task(task_id).unwrap().expect("task persisted");
        assert_eq!(saved_task.title, "锁后补写的新任务标题");
        assert_eq!(
            saved_task.lifecycle_status(),
            TaskLifecycleStatus::Completed
        );
        drop(reopened);
        let _ = std::fs::remove_dir_all(&dir);

        // Part B: Project stage inline title & note typed (no lock), then click main-stage "已完成"
        // and inspector "已放弃" -> title, note, and closed status ALL persist cleanly.
        {
            let mut storage = Storage::open_in_memory().expect("in-memory storage");
            let p1 = storage
                .create_project(CreateProjectInput {
                    title: "initial".to_string(),
                    note: None,
                    ..CreateProjectInput::default()
                })
                .unwrap();
            let p2 = storage
                .create_project(CreateProjectInput {
                    title: "initial_two".to_string(),
                    note: None,
                    ..CreateProjectInput::default()
                })
                .unwrap();

            let mut app = FoveaApp::with_storage(storage).expect("init app");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.set_active_view(BuiltInView::Projects);
            app.select_project(p1.id);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            // Type valid title + note in main stage, then click main-stage "项目状态：已完成".
            let edit_title = find_node_bounds(&ctx, Role::Button, "编辑项目标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, edit_title);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::SelectAll);
            ctx.input.text.push_str("主栏完工标题");
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let edit_note = find_node_bounds(&ctx, Role::Button, "编辑项目备注").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, edit_note);
            ctx.input.pointer = None;
            ctx.input.text.push_str("主栏完工备注");
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let complete_btn = find_node_bounds(&ctx, Role::Button, "项目状态：已完成").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, complete_btn);
            ctx.input.pointer = None;

            let saved_p1 = app.storage().get_project(p1.id).unwrap().unwrap();
            assert_eq!(saved_p1.status, ProjectStatus::Completed);
            assert_eq!(saved_p1.title, "主栏完工标题");
            assert_eq!(saved_p1.note.as_deref(), Some("主栏完工备注"));

            // Now on p2: type title + note in main stage, then click inspector "检查器项目状态：已放弃".
            app.select_project(p2.id);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let edit_title = find_node_bounds(&ctx, Role::Button, "编辑项目标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, edit_title);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::SelectAll);
            ctx.input.text.push_str("放弃前新标题");
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let edit_note = find_node_bounds(&ctx, Role::Button, "编辑项目备注").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, edit_note);
            ctx.input.pointer = None;
            ctx.input.text.push_str("放弃前新备注");
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let drop_btn = find_node_bounds(&ctx, Role::Button, "检查器项目状态：已放弃").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, drop_btn);
            ctx.input.pointer = None;

            let saved_p2 = app.storage().get_project(p2.id).unwrap().unwrap();
            assert_eq!(saved_p2.status, ProjectStatus::Dropped);
            assert_eq!(saved_p2.title, "放弃前新标题");
            assert_eq!(saved_p2.note.as_deref(), Some("放弃前新备注"));
        }
    }

    /// Round-3 Item 3: When another connection soft-deletes the ONLY project currently being edited
    /// in the inspector, `close_requested` must return `true` immediately without deadlocking, and
    /// `Ctrl+1` / `Ctrl+N` / `refresh` must all succeed cleanly without stalling on `NotFound`.
    #[test]
    fn offscreen_external_delete_of_only_edited_project_unblocks_close_switch_and_new_task() {
        let dir = std::env::temp_dir().join(format!("fovea-del-only-proj-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        // Case A: close_requested returns true immediately on the first call.
        {
            let pid = {
                let mut init = Storage::open(&db_path).expect("init storage");
                init.create_project(CreateProjectInput {
                    title: "唯一项目".to_string(),
                    ..CreateProjectInput::default()
                })
                .unwrap()
                .id
            };
            let mut app = FoveaApp::open(&db_path).expect("open app");
            let mut ext = Storage::open(&db_path).expect("open external conn");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.set_active_view(BuiltInView::Projects);
            app.select_project(pid);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let insp_title = find_node_bounds(&ctx, Role::TextInput, "检查器项目标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, insp_title);
            ctx.input.pointer = None;
            ctx.input.text.push_str("已编辑但被外部删除");
            assert!(ctx.frame(&mut target, &mut app).drawn);

            ext.soft_delete_project(pid).unwrap();

            assert!(
                cpui::App::close_requested(&mut app, cpui::Window::MAIN),
                "close_requested must return true when the only edited project was externally deleted"
            );
            assert!(app.projects().is_empty());
            assert!(app.inspector.project_drafts.project_id.is_none());
        }

        // Case B: Without closing, Ctrl+1 switches to Inbox, Ctrl+N creates a task, and refresh succeeds.
        {
            let pid = {
                let mut init = Storage::open(&db_path).expect("init storage");
                init.create_project(CreateProjectInput {
                    title: "唯一项目二".to_string(),
                    ..CreateProjectInput::default()
                })
                .unwrap()
                .id
            };
            let mut app = FoveaApp::open(&db_path).expect("open app");
            let mut ext = Storage::open(&db_path).expect("open external conn");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.set_active_view(BuiltInView::Projects);
            app.select_project(pid);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let insp_title = find_node_bounds(&ctx, Role::TextInput, "检查器项目标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, insp_title);
            ctx.input.pointer = None;
            ctx.input.text.push_str("外部删除后继续操作");
            assert!(ctx.frame(&mut target, &mut app).drawn);

            ext.soft_delete_project(pid).unwrap();

            // Press Ctrl+1 -> must switch cleanly to Inbox!
            ctx.input.shortcuts.push(Shortcut::command('1'));
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert_eq!(app.active_view(), BuiltInView::Inbox);
            assert!(app.projects().is_empty());

            // Press Ctrl+N -> must create a new task cleanly!
            ctx.input.shortcuts.push(Shortcut::command('n'));
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert_eq!(app.tasks().len(), 1);
            assert_eq!(app.tasks()[0].task.title, "新建动作");

            // Refresh must also succeed with Ok(()).
            assert!(app.refresh().is_ok());
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-3 Item 4: Same-frame trailing text `"TAIL"` paired with (A) mouse press on toolbar
    /// `+ 新建动作`, (B) combined press+release on toolbar `+ 新建动作`, and (C) `close_requested`
    /// before the next redraw frame must all preserve `"prefixTAIL"` in SQLite.
    #[test]
    fn offscreen_same_frame_tail_text_with_toolbar_new_action_and_close_preserves_full_title() {
        // Case A: "TAIL" + press-only frame on toolbar "新建动作", followed by release frame.
        {
            let mut storage = Storage::open_in_memory().expect("in-memory storage");
            let original = storage
                .create_task(CreateTaskInput {
                    title: "prefix".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap();
            let mut app = FoveaApp::with_storage(storage).expect("init app");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.selected_task_id = Some(original.id);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let title_input = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, title_input);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let new_btn = find_node_bounds(&ctx, Role::Button, "新建动作").unwrap();
            let btn_center = (
                ((new_btn.x0 + new_btn.x1) / 2.0) as f32,
                ((new_btn.y0 + new_btn.y1) / 2.0) as f32,
            );
            ctx.input.text.push_str("TAIL");
            ctx.input.pointer = Some(btn_center);
            ctx.input.pressed = true;
            ctx.input.down = true;
            assert!(ctx.frame(&mut target, &mut app).drawn);

            ctx.input.released = true;
            ctx.input.down = false;
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let saved_original = app.storage().get_task(original.id).unwrap().unwrap();
            assert_eq!(
                saved_original.title, "prefixTAIL",
                "press-only frame with TAIL + toolbar 新建动作 must preserve prefixTAIL"
            );
            let new_id = app.selected_task_id().unwrap();
            assert_ne!(new_id, original.id);
            assert_eq!(
                app.storage().get_task(new_id).unwrap().unwrap().title,
                "新建动作"
            );
        }

        // Case B: "TAIL" + press AND release combined in the same frame on toolbar "新建动作".
        {
            let mut storage = Storage::open_in_memory().expect("in-memory storage");
            let original = storage
                .create_task(CreateTaskInput {
                    title: "prefix".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap();
            let mut app = FoveaApp::with_storage(storage).expect("init app");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.selected_task_id = Some(original.id);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let title_input = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, title_input);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let new_btn = find_node_bounds(&ctx, Role::Button, "新建动作").unwrap();
            let btn_center = (
                ((new_btn.x0 + new_btn.x1) / 2.0) as f32,
                ((new_btn.y0 + new_btn.y1) / 2.0) as f32,
            );
            ctx.input.text.push_str("TAIL");
            ctx.input.pointer = Some(btn_center);
            ctx.input.pressed = true;
            ctx.input.released = true;
            ctx.input.down = false;
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let saved_original = app.storage().get_task(original.id).unwrap().unwrap();
            assert_eq!(
                saved_original.title, "prefixTAIL",
                "combined press+release frame with TAIL + toolbar 新建动作 must preserve prefixTAIL"
            );
            let new_id = app.selected_task_id().unwrap();
            assert_ne!(new_id, original.id);
            assert_eq!(
                app.storage().get_task(new_id).unwrap().unwrap().title,
                "新建动作"
            );
        }

        // Case C: "TAIL" queued in `ctx.input.text` before next frame, then `close_requested`
        // arrives -> returns `false` so CPUI Runner (`runner.rs:360`) draws one frame that
        // consumes `"TAIL"`, flushes `"prefixTAIL"`, and sets `FrameOutput::close_window == true`.
        {
            let mut storage = Storage::open_in_memory().expect("in-memory storage");
            let original = storage
                .create_task(CreateTaskInput {
                    title: "prefix".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap();
            let mut app = FoveaApp::with_storage(storage).expect("init app");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.selected_task_id = Some(original.id);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let title_input = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, title_input);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            // Queue IME/text commit before next redraw, then simulate `WindowEvent::CloseRequested`.
            ctx.input.text.push_str("TAIL");
            assert!(
                !cpui::App::close_requested(&mut app, cpui::Window::MAIN),
                "close_requested must defer one redraw frame while a live text input holds focus"
            );
            let redraw = ctx.frame(&mut target, &mut app);
            assert!(redraw.drawn);
            assert!(
                redraw.close_window,
                "redraw frame must consume queued TAIL, flush to SQLite, and emit close_window=true"
            );
            assert!(
                ctx.input.text.is_empty(),
                "queued TAIL must be consumed from ctx.input.text"
            );
            let saved = app.storage().get_task(original.id).unwrap().unwrap();
            assert_eq!(saved.title, "prefixTAIL");
        }
    }

    /// Round-3 Item 5: Clicking the outline "重命名项目" pencil button a second time while already
    /// renaming that same project must NOT reset the typed `PENDING` draft back to `initial`.
    #[test]
    fn offscreen_reclicking_outline_rename_pencil_preserves_pending_draft() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let project = storage
            .create_project(CreateProjectInput {
                title: "initial".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.set_active_view(BuiltInView::Projects);
        app.select_project(project.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let pencil = find_node_bounds(&ctx, Role::Button, "重命名项目").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, pencil);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::SelectAll);
        ctx.input.text.push_str("PENDING");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            find_node_value(&ctx, Role::TextInput, "重命名项目输入框").as_deref(),
            Some("PENDING")
        );

        // Click the exact same "重命名项目" pencil button again -> draft must stay "PENDING"!
        let pencil_again = find_node_bounds(&ctx, Role::Button, "重命名项目").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, pencil_again);
        ctx.input.pointer = None;
        assert_eq!(
            find_node_value(&ctx, Role::TextInput, "重命名项目输入框").as_deref(),
            Some("PENDING"),
            "re-clicking the same outline rename pencil must not clobber PENDING"
        );

        // Close window -> SQLite must persist "PENDING".
        assert!(simulate_window_close(&mut ctx, &mut target, &mut app));
        let saved = app.storage().get_project(project.id).unwrap().unwrap();
        assert_eq!(saved.title, "PENDING");
    }

    /// Round-3 Item 6: Failing to create/attach a tag in the inspector popover under a SQLite write
    /// lock (via both Enter and clicking "创建并添加新标签") must keep the popover open and preserve
    /// the typed tag draft so releasing the lock allows immediate retry without retyping.
    #[test]
    fn offscreen_tag_popover_preserves_draft_on_write_lock_and_retries_cleanly() {
        let dir = std::env::temp_dir().join(format!("fovea-tag-lock-draft-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        let task_id = {
            let mut init = Storage::open(&db_path).expect("init storage");
            init.create_task(CreateTaskInput {
                title: "标签锁重试任务".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap()
            .id
        };

        let mut app = FoveaApp::open(&db_path).expect("open app");
        app.storage()
            .connection()
            .busy_timeout(Duration::from_millis(0))
            .unwrap();
        let second_conn = Storage::open(&db_path).expect("second conn");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.selected_task_id = Some(task_id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Path A: Enter submit while locked.
        let add_btn = find_node_bounds(&ctx, Role::Button, "添加任务标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, add_btn);
        let tag_input = find_node_bounds(&ctx, Role::TextInput, "检查器标签输入").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, tag_input);
        ctx.input.pointer = None;
        ctx.input.text.push_str("review lock tag");
        assert!(ctx.frame(&mut target, &mut app).drawn);

        second_conn
            .connection()
            .execute_batch("BEGIN IMMEDIATE;")
            .unwrap();
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert!(app.last_error().is_some());
        assert_eq!(
            find_node_value(&ctx, Role::TextInput, "检查器标签输入").as_deref(),
            Some("review lock tag"),
            "failed Enter tag creation must keep popover open with draft preserved"
        );
        assert!(app.tags().is_empty());
        assert!(app.selected_task().unwrap().tags.is_empty());

        // Release lock and press Enter directly without retyping!
        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert!(
            app.last_error().is_none(),
            "retrying after lock release must succeed: {:?}",
            app.last_error()
        );
        assert_eq!(app.tags().len(), 1);
        assert_eq!(app.tags()[0].tag.title, "review lock tag");
        assert_eq!(app.selected_task().unwrap().tags.len(), 1);
        assert_eq!(
            app.selected_task().unwrap().tags[0].title,
            "review lock tag"
        );
        assert!(
            find_node_bounds(&ctx, Role::TextInput, "检查器标签输入").is_none(),
            "popover should close once tag creation succeeds"
        );

        // Path B: Mouse click on "创建并添加新标签" while locked.
        let add_btn = find_node_bounds(&ctx, Role::Button, "添加任务标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, add_btn);
        let tag_input = find_node_bounds(&ctx, Role::TextInput, "检查器标签输入").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, tag_input);
        ctx.input.pointer = None;
        ctx.input.text.push_str("review lock btn tag");
        assert!(ctx.frame(&mut target, &mut app).drawn);

        second_conn
            .connection()
            .execute_batch("BEGIN IMMEDIATE;")
            .unwrap();
        let create_btn = find_node_bounds(&ctx, Role::Button, "创建并添加新标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, create_btn);
        ctx.input.pointer = None;

        assert!(app.last_error().is_some());
        assert_eq!(
            find_node_value(&ctx, Role::TextInput, "检查器标签输入").as_deref(),
            Some("review lock btn tag"),
            "failed button tag creation must keep popover open with draft preserved"
        );
        assert_eq!(app.tags().len(), 1);

        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        let create_btn = find_node_bounds(&ctx, Role::Button, "创建并添加新标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, create_btn);
        ctx.input.pointer = None;

        assert!(app.last_error().is_none());
        assert_eq!(app.tags().len(), 2);
        assert_eq!(app.selected_task().unwrap().tags.len(), 2);

        drop(app);
        drop(second_conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-3 Item 7: Setting `due_soon_days = u32::MAX` via the public API must saturate cleanly
    /// instead of overflowing Chrono date arithmetic, preserving `DueSoon` highlights across all 4
    /// surfaces (task stage card, task inspector, project stage header, project inspector).
    #[test]
    fn offscreen_due_soon_days_u32_max_saturates_and_preserves_all_four_highlights() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let now_local = Local::now().naive_local();
        let in_4_days_date = (now_local.date() + chrono::Duration::days(4))
            .format("%Y-%m-%d")
            .to_string();
        let in_4_days = normalize_due_at(&in_4_days_date).expect("normalize +4d due");

        let project = storage
            .create_project(CreateProjectInput {
                title: "极大阈值项目".to_string(),
                due_at: Some(in_4_days.clone()),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let task = storage
            .create_task(CreateTaskInput {
                title: "极大阈值任务".to_string(),
                due_at: Some(in_4_days),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        assert!(app.set_due_soon_days(u32::MAX));
        assert_eq!(app.due_soon_days(), u32::MAX);

        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        // 1 & 2: Task stage card + Task inspector.
        app.selected_task_id = Some(task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let inbox_texts = all_access_texts(&ctx);
        assert!(
            inbox_texts.iter().any(|t| t == "即将到期"),
            "task stage card must stay DueSoon under due_soon_days=u32::MAX; texts={inbox_texts:?}"
        );
        assert!(
            inbox_texts
                .iter()
                .any(|t| t.starts_with("即将到期 · ") && t.contains(&in_4_days_date)),
            "task inspector must stay DueSoon under due_soon_days=u32::MAX; texts={inbox_texts:?}"
        );

        // 3 & 4: Project stage header + Project inspector.
        app.set_active_view(BuiltInView::Projects);
        app.select_project(project.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let proj_texts = all_access_texts(&ctx);
        assert!(
            proj_texts.iter().any(|t| t == "即将到期"),
            "project stage header must stay DueSoon under due_soon_days=u32::MAX; texts={proj_texts:?}"
        );
        assert!(
            proj_texts
                .iter()
                .any(|t| t.starts_with("即将到期 · ") && t.contains(&in_4_days_date)),
            "project inspector must stay DueSoon under due_soon_days=u32::MAX; texts={proj_texts:?}"
        );
    }

    /// Round-4 Item 1 (P1): When editing one field causes a task to leave search results, any
    /// uncommitted dirty sibling field on the same task (e.g. a note or title whose prior write
    /// failed under a SQLite write lock) must be flushed atomically instead of discarded on
    /// search deselection — verified in both forward (title matches) and reverse (note matches)
    /// directions across disk reopen.
    #[test]
    fn offscreen_search_deselect_flushes_sibling_dirty_drafts_both_directions() {
        let dir = std::env::temp_dir().join(format!("fovea-r4-search-deselect-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        // --- Forward case: title matches `needle`, note fails under lock, then title renamed ---
        let fwd_id = {
            let mut init = Storage::open(&db_path).expect("init storage");
            init.create_task(CreateTaskInput {
                title: "needle".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap()
            .id
        };

        {
            let mut app = FoveaApp::open(&db_path).expect("open app");
            app.storage()
                .connection()
                .busy_timeout(Duration::from_millis(0))
                .unwrap();
            let second_conn = Storage::open(&db_path).expect("second conn");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.set_search_query("needle");
            app.selected_task_id = Some(fwd_id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert_eq!(app.tasks().len(), 1);

            // Hold SQLite write lock and edit note -> fails, keeping "WAITING" on screen.
            second_conn
                .connection()
                .execute_batch("BEGIN IMMEDIATE;")
                .unwrap();
            let note_box = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注")
                .expect("task note box");
            click_bounds(&mut ctx, &mut target, &mut app, note_box);
            ctx.input.pointer = None;
            ctx.input.text.push_str("WAITING");
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let title_box =
                find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").expect("task title box");
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;

            assert!(app.last_error().is_some());
            assert_eq!(
                find_node_value(&ctx, Role::MultilineTextInput, "检查器任务备注").as_deref(),
                Some("WAITING")
            );

            // Release lock, rename title to "renamed" and press Enter -> task exits search results.
            second_conn.connection().execute_batch("ROLLBACK;").unwrap();
            ctx.input.push_key(Key::SelectAll);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.text.push_str("renamed");
            ctx.input.push_key(Key::Enter);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            assert!(app.tasks().is_empty());
            assert!(app.selected_task_id().is_none());
            assert!(app.last_error().is_none());
            assert!(simulate_window_close(&mut ctx, &mut target, &mut app));
        }

        // Reopen from disk and assert BOTH title and note persisted!
        {
            let reopened = Storage::open(&db_path).expect("reopen storage");
            let task = reopened.get_task(fwd_id).unwrap().expect("task exists");
            assert_eq!(task.title, "renamed");
            assert_eq!(task.note.as_deref(), Some("WAITING"));
        }

        // --- Reverse case: only note matches `needle`, title fails under lock, then note renamed ---
        let rev_id = {
            let mut init = Storage::open(&db_path).expect("reopen storage for rev");
            init.create_task(CreateTaskInput {
                title: "old".to_string(),
                note: Some("needle".to_string()),
                ..CreateTaskInput::default()
            })
            .unwrap()
            .id
        };

        {
            let mut app = FoveaApp::open(&db_path).expect("open app rev");
            app.storage()
                .connection()
                .busy_timeout(Duration::from_millis(0))
                .unwrap();
            let second_conn = Storage::open(&db_path).expect("second conn rev");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.set_search_query("needle");
            app.selected_task_id = Some(rev_id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert_eq!(app.tasks().len(), 1);

            // Hold SQLite write lock and edit title -> click note -> title save fails.
            let title_box =
                find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").expect("task title box");
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            second_conn
                .connection()
                .execute_batch("BEGIN IMMEDIATE;")
                .unwrap();
            ctx.input.push_key(Key::SelectAll);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.text.push_str("WAITING");
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let note_box = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注")
                .expect("task note box");
            click_bounds(&mut ctx, &mut target, &mut app, note_box);
            ctx.input.pointer = None;

            assert!(app.last_error().is_some());
            assert_eq!(
                find_node_value(&ctx, Role::TextInput, "检查器任务标题").as_deref(),
                Some("WAITING")
            );

            // Release lock and edit note to "renamed" -> task exits search results.
            second_conn.connection().execute_batch("ROLLBACK;").unwrap();
            ctx.input.push_key(Key::SelectAll);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.text.push_str("renamed");
            assert!(ctx.frame(&mut target, &mut app).drawn);

            assert!(app.tasks().is_empty());
            assert!(app.selected_task_id().is_none());
            assert!(app.last_error().is_none());
            assert!(simulate_window_close(&mut ctx, &mut target, &mut app));
        }

        {
            let reopened = Storage::open(&db_path).expect("reopen storage rev verify");
            let task = reopened.get_task(rev_id).unwrap().expect("rev task exists");
            assert_eq!(task.title, "WAITING");
            assert_eq!(task.note.as_deref(), Some("renamed"));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-4 Item 1 (P2): All 6 previously-bypassed mutation paths (task defer, task due,
    /// task estimate, project/folder/tag rename, and `set_due_soon_days`) must pre-flush pending
    /// dirty drafts, abort without clearing `last_error` under a write lock, and flush both the
    /// pending draft and the new mutation once the lock is released.
    #[test]
    fn offscreen_all_six_mutation_paths_pre_flush_and_never_clear_lock_error() {
        let dir = std::env::temp_dir().join(format!("fovea-r4-preflush-all6-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        let (task_id, folder_id, project_id, tag_id) = {
            let mut init = Storage::open(&db_path).expect("init storage");
            let task = init
                .create_task(CreateTaskInput {
                    title: "新建动作".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap();
            let folder = init
                .create_folder(CreateFolderInput {
                    title: "原文件夹".to_string(),
                    ..CreateFolderInput::default()
                })
                .unwrap();
            let project = init
                .create_project(CreateProjectInput {
                    title: "原项目".to_string(),
                    ..CreateProjectInput::default()
                })
                .unwrap();
            let tag = init
                .create_tag(CreateTagInput {
                    title: "原标签".to_string(),
                    ..CreateTagInput::default()
                })
                .unwrap();
            (task.id, folder.id, project.id, tag.id)
        };

        let mut app = FoveaApp::open(&db_path).expect("open app");
        app.storage()
            .connection()
            .busy_timeout(Duration::from_millis(0))
            .unwrap();
        let second_conn = Storage::open(&db_path).expect("second conn");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        let set_locked_title_draft = |app: &mut FoveaApp,
                                      ctx: &mut Context,
                                      target: &mut Offscreen,
                                      second_conn: &Storage,
                                      draft: &str| {
            app.selected_task_id = Some(task_id);
            assert!(ctx.frame(target, app).drawn);
            let title_box = find_node_bounds(ctx, Role::TextInput, "检查器任务标题").unwrap();
            click_bounds(ctx, target, app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::SelectAll);
            assert!(ctx.frame(target, app).drawn);
            ctx.input.text.push_str(draft);
            assert!(ctx.frame(target, app).drawn);
            second_conn
                .connection()
                .execute_batch("BEGIN IMMEDIATE;")
                .unwrap();
            let note_box =
                find_node_bounds(ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
            click_bounds(ctx, target, app, note_box);
            ctx.input.pointer = None;
            assert!(app.last_error().is_some());
            assert_eq!(
                find_node_value(ctx, Role::TextInput, "检查器任务标题").as_deref(),
                Some(draft)
            );
        };

        // 1. Lock + dirty title "WAIT": while locked, all 6 mutation paths must fail & keep error.
        set_locked_title_draft(&mut app, &mut ctx, &mut target, &second_conn, "WAIT");

        let due_today_btn = find_node_bounds(&ctx, Role::Button, "截止：今天").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, due_today_btn);
        assert!(app.last_error().is_some());
        assert!(
            app.storage()
                .get_task(task_id)
                .unwrap()
                .unwrap()
                .due_at
                .is_none()
        );

        let defer_plus_btn = find_node_bounds(&ctx, Role::Button, "推迟：+1 天").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, defer_plus_btn);
        assert!(app.last_error().is_some());
        assert!(
            app.storage()
                .get_task(task_id)
                .unwrap()
                .unwrap()
                .defer_at
                .is_none()
        );

        let est_30m_btn = find_node_bounds(&ctx, Role::Button, "预计时长：30m").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, est_30m_btn);
        assert!(app.last_error().is_some());
        assert_eq!(
            app.storage()
                .get_task(task_id)
                .unwrap()
                .unwrap()
                .estimated_minutes,
            None
        );

        assert!(!app.set_due_soon_days(5));
        assert!(app.last_error().is_some());
        assert_eq!(app.due_soon_days(), 2);

        assert!(!app.rename_project(project_id, "改名项目".to_string()));
        assert!(app.last_error().is_some());
        assert!(!app.rename_folder(folder_id, "改名文件夹".to_string()));
        assert!(app.last_error().is_some());
        assert!(!app.rename_tag(tag_id, "改名标签".to_string()));
        assert!(app.last_error().is_some());
        assert_eq!(
            app.storage().get_task(task_id).unwrap().unwrap().title,
            "新建动作"
        );

        // 2. Release lock -> clicking "截止：今天" flushes BOTH "WAIT" and due date!
        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        let due_today_btn = find_node_bounds(&ctx, Role::Button, "截止：今天").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, due_today_btn);
        ctx.input.pointer = None;
        assert!(app.last_error().is_none());
        let saved = app.storage().get_task(task_id).unwrap().unwrap();
        assert_eq!(saved.title, "WAIT");
        assert!(saved.due_at.is_some());

        // 3. Release lock -> clicking "推迟：+1 天" flushes BOTH "WAIT2" and defer date!
        set_locked_title_draft(&mut app, &mut ctx, &mut target, &second_conn, "WAIT2");
        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        let defer_plus_btn = find_node_bounds(&ctx, Role::Button, "推迟：+1 天").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, defer_plus_btn);
        ctx.input.pointer = None;
        assert!(app.last_error().is_none());
        let saved = app.storage().get_task(task_id).unwrap().unwrap();
        assert_eq!(saved.title, "WAIT2");
        assert!(saved.defer_at.is_some());

        // 4. Release lock -> clicking "预计时长：30m" flushes BOTH "WAIT3" and estimate!
        set_locked_title_draft(&mut app, &mut ctx, &mut target, &second_conn, "WAIT3");
        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        let est_30m_btn = find_node_bounds(&ctx, Role::Button, "预计时长：30m").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, est_30m_btn);
        ctx.input.pointer = None;
        assert!(app.last_error().is_none());
        let saved = app.storage().get_task(task_id).unwrap().unwrap();
        assert_eq!(saved.title, "WAIT3");
        assert_eq!(saved.estimated_minutes, Some(30));

        // 5. Release lock -> `set_due_soon_days(5)` flushes BOTH "WAIT4" and due_soon_days!
        set_locked_title_draft(&mut app, &mut ctx, &mut target, &second_conn, "WAIT4");
        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        assert!(app.set_due_soon_days(5));
        assert!(app.last_error().is_none());
        assert_eq!(app.due_soon_days(), 5);
        assert_eq!(
            app.storage().get_task(task_id).unwrap().unwrap().title,
            "WAIT4"
        );

        // 6. Release lock -> rename_project / rename_folder / rename_tag each pre-flush dirty title!
        set_locked_title_draft(&mut app, &mut ctx, &mut target, &second_conn, "WAIT5");
        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        assert!(app.rename_project(project_id, "改名项目".to_string()));
        assert_eq!(
            app.storage().get_task(task_id).unwrap().unwrap().title,
            "WAIT5"
        );
        assert_eq!(
            app.storage()
                .get_project(project_id)
                .unwrap()
                .unwrap()
                .title,
            "改名项目"
        );

        set_locked_title_draft(&mut app, &mut ctx, &mut target, &second_conn, "WAIT6");
        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        assert!(app.rename_folder(folder_id, "改名文件夹".to_string()));
        assert_eq!(
            app.storage().get_task(task_id).unwrap().unwrap().title,
            "WAIT6"
        );

        set_locked_title_draft(&mut app, &mut ctx, &mut target, &second_conn, "WAIT7");
        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        assert!(app.rename_tag(tag_id, "改名标签".to_string()));
        assert_eq!(
            app.storage().get_task(task_id).unwrap().unwrap().title,
            "WAIT7"
        );

        drop(app);
        drop(second_conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-4 Item 2 (P2): After submitting a new tag in the tag popover under a SQLite write
    /// lock, `Ctrl+2`, `Ctrl+N`, and window close must all be intercepted while locked, and must
    /// automatically create & attach the submitted tag to the original task once unlocked.
    #[test]
    fn offscreen_pending_tag_attach_blocks_under_lock_and_flushes_on_view_switch_new_task_and_close()
     {
        let dir = std::env::temp_dir().join(format!("fovea-r4-pending-tag-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        let task_id = {
            let mut init = Storage::open(&db_path).expect("init storage");
            init.create_task(CreateTaskInput {
                title: "待补写标签任务".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap()
            .id
        };

        let mut app = FoveaApp::open(&db_path).expect("open app");
        app.storage()
            .connection()
            .busy_timeout(Duration::from_millis(0))
            .unwrap();
        let second_conn = Storage::open(&db_path).expect("second conn");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        let submit_tag_under_lock = |app: &mut FoveaApp,
                                     ctx: &mut Context,
                                     target: &mut Offscreen,
                                     second_conn: &Storage,
                                     tag_name: &str| {
            app.set_active_view(BuiltInView::Inbox);
            app.selected_task_id = Some(task_id);
            assert!(ctx.frame(target, app).drawn);
            let add_btn = find_node_bounds(ctx, Role::Button, "添加任务标签").unwrap();
            click_bounds(ctx, target, app, add_btn);
            let tag_input = find_node_bounds(ctx, Role::TextInput, "检查器标签输入").unwrap();
            click_bounds(ctx, target, app, tag_input);
            ctx.input.pointer = None;
            ctx.input.text.push_str(tag_name);
            assert!(ctx.frame(target, app).drawn);

            second_conn
                .connection()
                .execute_batch("BEGIN IMMEDIATE;")
                .unwrap();
            ctx.input.push_key(Key::Enter);
            assert!(ctx.frame(target, app).drawn);
            assert!(app.last_error().is_some());
            assert_eq!(
                find_node_value(ctx, Role::TextInput, "检查器标签输入").as_deref(),
                Some(tag_name)
            );
        };

        // Case 1: Lock -> Ctrl+2 blocked, close blocked -> Unlock -> Ctrl+2 flushes & switches!
        submit_tag_under_lock(&mut app, &mut ctx, &mut target, &second_conn, "pending tag");
        ctx.input.shortcuts.push(Shortcut::command('2'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.active_view(),
            BuiltInView::Inbox,
            "Ctrl+2 must be blocked while submitted pending tag cannot flush"
        );
        assert!(app.tags().is_empty());
        assert!(
            !simulate_window_close(&mut ctx, &mut target, &mut app),
            "close_requested + redraw must be refused while submitted pending tag cannot flush"
        );
        assert!(!app.pending_close_window);

        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        ctx.input.shortcuts.push(Shortcut::command('2'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Projects);
        assert_eq!(app.tags().len(), 1);
        assert_eq!(app.tags()[0].tag.title, "pending tag");
        let hydrated = app
            .storage()
            .list_inbox_tasks(true)
            .unwrap()
            .into_iter()
            .find(|i| i.task.id == task_id)
            .unwrap();
        assert_eq!(hydrated.tags.len(), 1);
        assert_eq!(hydrated.tags[0].title, "pending tag");

        // Case 2: Lock -> Ctrl+N blocked -> Unlock -> Ctrl+N flushes pending tag then creates task!
        submit_tag_under_lock(
            &mut app,
            &mut ctx,
            &mut target,
            &second_conn,
            "pending tag ctrl-n",
        );
        ctx.input.shortcuts.push(Shortcut::command('n'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.selected_task_id(),
            Some(task_id),
            "Ctrl+N must be blocked while submitted pending tag cannot flush"
        );
        assert_eq!(app.tags().len(), 1);

        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        ctx.input.shortcuts.push(Shortcut::command('n'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_ne!(app.selected_task_id(), Some(task_id));
        assert_eq!(app.tags().len(), 2);
        let hydrated = app
            .storage()
            .list_inbox_tasks(true)
            .unwrap()
            .into_iter()
            .find(|i| i.task.id == task_id)
            .unwrap();
        assert!(
            hydrated
                .tags
                .iter()
                .any(|t| t.title == "pending tag ctrl-n")
        );

        // Case 3: Lock -> close blocked -> Unlock -> close_requested flushes pending tag & closes!
        submit_tag_under_lock(
            &mut app,
            &mut ctx,
            &mut target,
            &second_conn,
            "pending tag close",
        );
        assert!(!simulate_window_close(&mut ctx, &mut target, &mut app));
        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        assert!(simulate_window_close(&mut ctx, &mut target, &mut app));
        let hydrated = app
            .storage()
            .list_inbox_tasks(true)
            .unwrap()
            .into_iter()
            .find(|i| i.task.id == task_id)
            .unwrap();
        assert!(hydrated.tags.iter().any(|t| t.title == "pending tag close"));

        drop(app);
        drop(second_conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-4 Item 4 (P2): Same-frame queued text / editing keys + pointer press across all
    /// editors (main-stage project title/note, outline folder/project/tag rename, inspector task
    /// title) with mid-caret insert, `SelectAll` replace, `Backspace`, and cross-input click
    /// isolation (Quick Capture / Task Note must never receive another input's queued edits).
    #[test]
    fn offscreen_same_frame_text_editing_keys_and_cross_input_click_matrix() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let folder = storage
            .create_folder(CreateFolderInput {
                title: "初始目录".to_string(),
                ..CreateFolderInput::default()
            })
            .unwrap();
        let project = storage
            .create_project(CreateProjectInput {
                title: "初始项目".to_string(),
                folder_id: Some(folder.id),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let tag = storage
            .create_tag(CreateTagInput {
                title: "初始标签".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();
        let inbox_task = storage
            .create_task(CreateTaskInput {
                title: "ABCD".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        let click_same_frame = |ctx: &mut Context,
                                target: &mut Offscreen,
                                app: &mut FoveaApp,
                                bounds: AccessRect,
                                text: &str,
                                keys: &[Key]| {
            let center = (
                ((bounds.x0 + bounds.x1) / 2.0) as f32,
                ((bounds.y0 + bounds.y1) / 2.0) as f32,
            );
            ctx.input.pointer = Some(center);
            ctx.input.pressed = true;
            ctx.input.down = true;
            if !text.is_empty() {
                ctx.input.text.push_str(text);
            }
            for &k in keys {
                ctx.input.push_key(k);
            }
            assert!(ctx.frame(target, app).drawn);
            ctx.input.released = true;
            ctx.input.down = false;
            assert!(ctx.frame(target, app).drawn);
            ctx.input.pointer = None;
        };

        // --- Part A: Main-stage project title, project note, and outline rename + toolbar/rail ---
        // A1: Stage project title + toolbar "新建动作" & rail "收件箱"
        for (idx, target_btn_label, target_role) in
            [(1, "新建动作", Role::Button), (2, "收件箱", Role::Link)]
        {
            app.set_active_view(BuiltInView::Projects);
            app.select_project(project.id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let edit_btn = find_node_bounds(&ctx, Role::Button, "编辑项目标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, edit_btn);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::SelectAll);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let prefix = format!("stage_title_{idx}");
            ctx.input.text.push_str(&prefix);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let btn = find_node_bounds(&ctx, target_role, target_btn_label).unwrap();
            click_same_frame(&mut ctx, &mut target, &mut app, btn, "尾", &[]);
            assert_eq!(
                app.storage()
                    .get_project(project.id)
                    .unwrap()
                    .unwrap()
                    .title,
                format!("{prefix}尾")
            );
        }

        // A2: Stage project note + toolbar "新建动作" & rail "收件箱"
        for (idx, target_btn_label, target_role) in
            [(1, "新建动作", Role::Button), (2, "收件箱", Role::Link)]
        {
            app.set_active_view(BuiltInView::Projects);
            app.select_project(project.id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let edit_btn = find_node_bounds(&ctx, Role::Button, "编辑项目备注").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, edit_btn);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::SelectAll);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let prefix = format!("stage_note_{idx}");
            ctx.input.text.push_str(&prefix);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let btn = find_node_bounds(&ctx, target_role, target_btn_label).unwrap();
            click_same_frame(&mut ctx, &mut target, &mut app, btn, "尾", &[]);
            assert_eq!(
                app.storage()
                    .get_project(project.id)
                    .unwrap()
                    .unwrap()
                    .note
                    .as_deref(),
                Some(format!("{prefix}尾").as_str())
            );
        }

        // A3: Outline project rename + toolbar "新建动作" & rail "收件箱"
        for (idx, target_btn_label, target_role) in
            [(1, "新建动作", Role::Button), (2, "收件箱", Role::Link)]
        {
            app.set_active_view(BuiltInView::Projects);
            app.select_project(project.id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let rename_btn = find_node_bounds(&ctx, Role::Button, "重命名项目").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, rename_btn);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::SelectAll);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let prefix = format!("outline_proj_{idx}");
            ctx.input.text.push_str(&prefix);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let btn = find_node_bounds(&ctx, target_role, target_btn_label).unwrap();
            click_same_frame(&mut ctx, &mut target, &mut app, btn, "尾", &[]);
            assert_eq!(
                app.storage()
                    .get_project(project.id)
                    .unwrap()
                    .unwrap()
                    .title,
                format!("{prefix}尾")
            );
        }

        // A4: Outline folder rename + toolbar "新建动作" & rail "收件箱"
        for (idx, target_btn_label, target_role) in
            [(1, "新建动作", Role::Button), (2, "收件箱", Role::Link)]
        {
            app.set_active_view(BuiltInView::Projects);
            app.select_folder(folder.id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let rename_btn = find_node_bounds(&ctx, Role::Button, "重命名文件夹").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, rename_btn);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::SelectAll);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let prefix = format!("outline_folder_{idx}");
            ctx.input.text.push_str(&prefix);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let btn = find_node_bounds(&ctx, target_role, target_btn_label).unwrap();
            click_same_frame(&mut ctx, &mut target, &mut app, btn, "尾", &[]);
            let saved_folder = app
                .storage()
                .list_active_folders()
                .unwrap()
                .into_iter()
                .find(|f| f.id == folder.id)
                .unwrap();
            assert_eq!(saved_folder.title, format!("{prefix}尾"));
        }

        // A5: Outline tag rename + toolbar "新建动作" & rail "收件箱"
        for (idx, target_btn_label, target_role) in
            [(1, "新建动作", Role::Button), (2, "收件箱", Role::Link)]
        {
            app.set_active_view(BuiltInView::Tags);
            app.select_tag(tag.id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let rename_btn = find_node_bounds(&ctx, Role::Button, "重命名标签").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, rename_btn);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::SelectAll);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let prefix = format!("outline_tag_{idx}");
            ctx.input.text.push_str(&prefix);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let btn = find_node_bounds(&ctx, target_role, target_btn_label).unwrap();
            click_same_frame(&mut ctx, &mut target, &mut app, btn, "尾", &[]);
            let saved_tag = app
                .storage()
                .list_tags(true)
                .unwrap()
                .into_iter()
                .find(|s| s.tag.id == tag.id)
                .unwrap()
                .tag;
            assert_eq!(saved_tag.title, format!("{prefix}尾"));
        }

        // --- Part B: Inspector task title mid-caret insert, SelectAll replace, Backspace ---
        let reset_and_focus_abcd =
            |app: &mut FoveaApp, ctx: &mut Context, target: &mut Offscreen| {
                app.set_active_view(BuiltInView::Inbox);
                assert!(app.update_task_title(inbox_task.id, "ABCD".to_string()));
                app.selected_task_id = Some(inbox_task.id);
                assert!(ctx.frame(target, app).drawn);
                let title_box = find_node_bounds(ctx, Role::TextInput, "检查器任务标题").unwrap();
                click_bounds(ctx, target, app, title_box);
                ctx.input.pointer = None;
            };

        // B1: Caret left 2 (`AB|CD`) + same-frame "尾" + toolbar "新建动作" -> "AB尾CD"
        reset_and_focus_abcd(&mut app, &mut ctx, &mut target);
        ctx.input.push_key(Key::Left);
        ctx.input.push_key(Key::Left);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let new_btn = find_node_bounds(&ctx, Role::Button, "新建动作").unwrap();
        click_same_frame(&mut ctx, &mut target, &mut app, new_btn, "尾", &[]);
        assert_eq!(
            app.storage()
                .get_task(inbox_task.id)
                .unwrap()
                .unwrap()
                .title,
            "AB尾CD"
        );

        // B2: Ctrl+A (`[ABCD]`) + same-frame "ZZ" + toolbar "新建动作" -> "ZZ"
        reset_and_focus_abcd(&mut app, &mut ctx, &mut target);
        ctx.input.push_key(Key::SelectAll);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let new_btn = find_node_bounds(&ctx, Role::Button, "新建动作").unwrap();
        click_same_frame(&mut ctx, &mut target, &mut app, new_btn, "ZZ", &[]);
        assert_eq!(
            app.storage()
                .get_task(inbox_task.id)
                .unwrap()
                .unwrap()
                .title,
            "ZZ"
        );

        // B3: Caret before 'D' (`ABC|D`) + same-frame Backspace + toolbar "新建动作" -> "ABD"
        reset_and_focus_abcd(&mut app, &mut ctx, &mut target);
        ctx.input.push_key(Key::Left);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let new_btn = find_node_bounds(&ctx, Role::Button, "新建动作").unwrap();
        click_same_frame(
            &mut ctx,
            &mut target,
            &mut app,
            new_btn,
            "",
            &[Key::Backspace],
        );
        assert_eq!(
            app.storage()
                .get_task(inbox_task.id)
                .unwrap()
                .unwrap()
                .title,
            "ABD"
        );

        // --- Part C: Cross-input click isolation (zero leakage, zero double-write) ---
        // C1: Inspector task title `[ABCD]` + same-frame "ZZ" + click Quick Capture -> title "ZZ", QC ""
        reset_and_focus_abcd(&mut app, &mut ctx, &mut target);
        ctx.input.push_key(Key::SelectAll);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let qc_box = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题").unwrap();
        click_same_frame(&mut ctx, &mut target, &mut app, qc_box, "ZZ", &[]);
        assert_eq!(
            app.storage()
                .get_task(inbox_task.id)
                .unwrap()
                .unwrap()
                .title,
            "ZZ"
        );
        assert_eq!(
            app.quick_capture_draft(),
            "",
            "Quick Capture must NOT receive queued text meant for blurred inspector title"
        );

        // C2: Inspector task title `[ABCD]` + same-frame "ZZ" + click Task Note -> title "ZZ", note None/""
        reset_and_focus_abcd(&mut app, &mut ctx, &mut target);
        ctx.input.push_key(Key::SelectAll);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let note_box = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
        click_same_frame(&mut ctx, &mut target, &mut app, note_box, "ZZ", &[]);
        let saved_task = app.storage().get_task(inbox_task.id).unwrap().unwrap();
        assert_eq!(saved_task.title, "ZZ");
        assert_eq!(
            saved_task.note, None,
            "Task Note must NOT receive queued text meant for blurred inspector title"
        );
        assert_eq!(app.inspector.task_drafts.note, "");

        // C3: Main-stage project title "prefix" + same-frame "尾" + click Quick Capture -> stage "prefix尾", QC ""
        app.set_active_view(BuiltInView::Projects);
        app.select_project(project.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let edit_btn = find_node_bounds(&ctx, Role::Button, "编辑项目标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, edit_btn);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::SelectAll);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str("prefix");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let qc_box = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题").unwrap();
        click_same_frame(&mut ctx, &mut target, &mut app, qc_box, "尾", &[]);
        assert_eq!(app.project_title_draft, "prefix尾");
        assert_eq!(
            app.quick_capture_draft(),
            "",
            "Quick Capture must NOT receive trailing text from blurred stage project title"
        );
        assert!(app.flush_pending_edits());
        assert_eq!(
            app.storage()
                .get_project(project.id)
                .unwrap()
                .unwrap()
                .title,
            "prefix尾"
        );

        // C4: Combined press+release in ONE frame on Quick Capture while task title is `[ABCD]`
        //     with "ZZ" queued -> task title saves "ZZ" and Quick Capture remains empty!
        reset_and_focus_abcd(&mut app, &mut ctx, &mut target);
        ctx.input.push_key(Key::SelectAll);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let qc_box = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题").unwrap();
        ctx.input.pointer = Some((
            ((qc_box.x0 + qc_box.x1) / 2.0) as f32,
            ((qc_box.y0 + qc_box.y1) / 2.0) as f32,
        ));
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.input.text.push_str("ZZ");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;
        assert_eq!(
            app.storage()
                .get_task(inbox_task.id)
                .unwrap()
                .unwrap()
                .title,
            "ZZ"
        );
        assert_eq!(app.quick_capture_draft(), "");
    }

    /// Round-4/Round-5 close contract: minimized `close_requested` flushes immediately on the
    /// first `WM_CLOSE` (and clears `pending_close_window` under write lock), while non-minimized
    /// `close_requested` with a live focused input keeps deferring across repeated `WM_CLOSE` calls
    /// until the redraw frame drains queued input, flushes, and closes (or refuses under lock and
    /// clears `pending_close_window`).
    #[test]
    fn offscreen_minimized_and_reentrant_close_requested_flushes_immediately_without_stalling() {
        let dir = std::env::temp_dir().join(format!("fovea-r4-min-close-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        let task_id = {
            let mut init = Storage::open(&db_path).expect("init storage");
            init.create_task(CreateTaskInput {
                title: "新建动作".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap()
            .id
        };

        let mut app = FoveaApp::open(&db_path).expect("open app");
        app.storage()
            .connection()
            .busy_timeout(Duration::from_millis(0))
            .unwrap();
        let second_conn = Storage::open(&db_path).expect("second conn");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.selected_task_id = Some(task_id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::SelectAll);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str("prefixtail");
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Minimized window (`window_minimized = true`): saves & approves close on FIRST WM_CLOSE!
        assert!(
            app.handle_close_requested(true),
            "minimized window with focused draft must flush and approve close on first WM_CLOSE"
        );
        assert!(!app.pending_close_window);
        assert_eq!(
            app.storage().get_task(task_id).unwrap().unwrap().title,
            "prefixtail"
        );

        // 2. Under write lock:
        //    - Minimized `handle_close_requested(true)` fails immediately with `!pending_close_window`.
        //    - Non-minimized `handle_close_requested(false)` defers to the redraw frame, where
        //      `flush_pending_edits()` fails under lock, resets `pending_close_window = false`,
        //      and keeps the window open with error preserved.
        ctx.input.push_key(Key::SelectAll);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str("locked_tail");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        second_conn
            .connection()
            .execute_batch("BEGIN IMMEDIATE;")
            .unwrap();
        assert!(!app.handle_close_requested(true));
        assert!(!app.pending_close_window);
        assert!(app.last_error().is_some());

        assert!(!app.handle_close_requested(false));
        assert!(app.pending_close_window);
        let locked_redraw = ctx.frame(&mut target, &mut app);
        assert!(locked_redraw.drawn);
        assert!(!locked_redraw.close_window);
        assert!(!app.pending_close_window);
        assert!(app.last_error().is_some());

        // 3. After releasing lock, repeated non-minimized `WM_CLOSE` before `WM_PAINT` must keep
        //    returning `false` so queued tail text is drained on the redraw frame before closing.
        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        assert!(!app.handle_close_requested(false));
        assert!(app.pending_close_window);
        assert!(!app.handle_close_requested(false));
        assert!(app.pending_close_window);
        let close_frame = ctx.frame(&mut target, &mut app);
        assert!(close_frame.drawn);
        assert!(close_frame.close_window);
        assert!(!app.pending_close_window);
        assert_eq!(
            app.storage().get_task(task_id).unwrap().unwrap().title,
            "locked_tail"
        );

        drop(app);
        drop(second_conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    fn measure_ui_text_width(target: &mut Offscreen, theme: Theme, small: bool, text: &str) -> f32 {
        struct Probe {
            small: bool,
            text: String,
            width: f32,
        }
        impl cpui::App for Probe {
            fn ui(&mut self, ui: &mut cpui::Ui<'_>) {
                let t = ui.theme();
                let size = if self.small {
                    t.font_size_sm
                } else {
                    t.font_size
                };
                self.width = ui.font_system().measure(cpui::Font::ui(size), &self.text);
            }
        }
        let mut probe_ctx = headless_context(theme);
        let mut probe = Probe {
            small,
            text: text.to_string(),
            width: 0.0,
        };
        let _ = probe_ctx.frame(target, &mut probe);
        probe.width
    }

    /// Round-5 Item 1 (P2): Non-minimized `close_requested` with a focused editor must never
    /// pre-flush a partial date (e.g. `"2028-01-0"` + queued `'8'`) into rollback/`NULL`, and
    /// repeated `WM_CLOSE` messages arriving before `WM_PAINT` must keep deferring so queued
    /// `"8"` / `"tail"` characters are fully consumed and persisted on the redraw frame.
    #[test]
    fn offscreen_round5_deferred_close_preserves_partial_due_date_and_repeat_wm_close_tail() {
        let dir = std::env::temp_dir().join(format!("fovea-r5-close-drain-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        let (due_task_id, title_task_id) = {
            let mut init = Storage::open(&db_path).expect("init storage");
            let t1 = init
                .create_task(CreateTaskInput {
                    title: "日期尾字任务".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap();
            let t2 = init
                .create_task(CreateTaskInput {
                    title: "初始标题".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap();
            (t1.id, t2.id)
        };

        // Case A: Due input has "2028-01-0" focused; '8' is queued in input.text; two WM_CLOSE
        // calls arrive before WM_PAINT -> single redraw frame saves "2028-01-08T23:59" & closes!
        {
            let mut app = FoveaApp::open(&db_path).expect("open app case A");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.selected_task_id = Some(due_task_id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let due_box = find_node_bounds(&ctx, Role::TextInput, "检查器截止日期").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, due_box);
            ctx.input.pointer = None;
            ctx.input.text.push_str("2028-01-0");
            assert!(ctx.frame(&mut target, &mut app).drawn);

            // Queue trailing '8', then deliver two WM_CLOSE calls with NO redraw between them.
            ctx.input.text.push('8');
            assert!(
                !app.handle_close_requested(false),
                "first WM_CLOSE must defer without pre-flushing partial '2028-01-0'"
            );
            assert!(
                !app.handle_close_requested(false),
                "second WM_CLOSE before WM_PAINT must still defer"
            );
            assert_eq!(app.inspector.task_drafts.due_text, "2028-01-0");

            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn);
            assert!(
                out.close_window,
                "single redraw frame must consume '8', persist 2028-01-08, and close window"
            );
        }

        // Case B: Title input has "prefix" focused; "tail" is queued; two WM_CLOSE calls arrive
        // before WM_PAINT -> single redraw frame saves "prefixtail" & closes!
        {
            let mut app = FoveaApp::open(&db_path).expect("open app case B");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.selected_task_id = Some(title_task_id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::SelectAll);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.text.push_str("prefix");
            assert!(ctx.frame(&mut target, &mut app).drawn);

            ctx.input.text.push_str("tail");
            assert!(!app.handle_close_requested(false));
            assert!(!app.handle_close_requested(false));

            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn);
            assert!(out.close_window);
        }

        // Reopen DB from disk and verify both durable values!
        {
            let reopened = Storage::open(&db_path).expect("reopen storage");
            let t1 = reopened.get_task(due_task_id).unwrap().unwrap();
            assert_eq!(
                t1.due_at.as_ref().map(|d| d.as_str()),
                Some("2028-01-08T23:59"),
                "queued '8' before WM_CLOSE must persist 2028-01-08T23:59 instead of NULL"
            );
            let t2 = reopened.get_task(title_task_id).unwrap().unwrap();
            assert_eq!(
                t2.title, "prefixtail",
                "repeat WM_CLOSE before WM_PAINT must preserve queued 'tail'"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-5 Item 2 (P2): Pointer click caret placement, mouse drag selection replacement, CJK
    /// word boundaries, and combining-mark backspace on same-frame blur replay must match CPUI's
    /// native split-frame `Editor` results identically.
    #[test]
    fn offscreen_round5_pointer_click_drag_cjk_word_and_combining_grapheme_blur_replay() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let task = storage
            .create_task(CreateTaskInput {
                title: "ABCD".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let theme = Theme::light();
        let pad_x = theme.spacing * 1.75 * 10.0 / 14.0;
        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(theme);

        app.selected_task_id = Some(task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let w_a = measure_ui_text_width(&mut target, theme, false, "A");
        let w_ab = measure_ui_text_width(&mut target, theme, false, "AB");
        let w_abc = measure_ui_text_width(&mut target, theme, false, "ABC");

        let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
        let qc_box = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题").unwrap();
        let qc_center = (
            ((qc_box.x0 + qc_box.x1) / 2.0) as f32,
            ((qc_box.y0 + qc_box.y1) / 2.0) as f32,
        );
        let title_y = ((title_box.y0 + title_box.y1) / 2.0) as f32;

        // 1. Click between 'B' and 'C' in "ABCD", then same-frame type "x" + click QuickCapture
        //    -> Title persists as "ABxCD", QuickCapture stays empty!
        let click_bc = (title_box.x0 as f32 + pad_x + w_ab, title_y);
        ctx.input.pointer = Some(click_bc);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);

        ctx.input.text.push('x');
        ctx.input.pointer = Some(qc_center);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;

        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().title,
            "ABxCD",
            "same-frame blur replay after pointer click between B and C must insert at B|C"
        );
        assert_eq!(app.quick_capture_draft(), "");

        // 2. Reset to "ABCD", drag-select "BC" (press at A|B, drag to C|D, release), then
        //    same-frame type "x" + click QuickCapture -> Title persists as "AxD"!
        assert!(app.update_task_title(task.id, "ABCD".to_string()));
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let pos_ab = (title_box.x0 as f32 + pad_x + w_a, title_y);
        let pos_cd = (title_box.x0 as f32 + pad_x + w_abc, title_y);
        ctx.input.pointer = Some(pos_ab);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = Some(pos_cd);
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = Some(pos_cd);
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);

        ctx.input.text.push('x');
        ctx.input.pointer = Some(qc_center);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;

        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().title,
            "AxD",
            "same-frame blur replay after drag-selecting BC must replace BC with x"
        );
        assert_eq!(app.quick_capture_draft(), "");

        // 3. CJK word boundary: compare native split-frame CPUI Editor vs same-frame blur replay
        //    on "管理软件测试" and mixed "项目ABC123测试".
        for (initial, word_lefts, insert_str) in [
            ("管理软件测试", 1usize, "X"),
            ("项目ABC123测试", 3usize, "Z"),
        ] {
            // Split-frame native CPUI Editor ground truth:
            assert!(app.update_task_title(task.id, initial.to_string()));
            assert!(ctx.frame(&mut target, &mut app).drawn);
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            for _ in 0..word_lefts {
                ctx.input.push_key(Key::WordLeft);
            }
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.text.push_str(insert_str);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            click_bounds(&mut ctx, &mut target, &mut app, qc_box);
            ctx.input.pointer = None;
            let expected = app.storage().get_task(task.id).unwrap().unwrap().title;

            // Same-frame blur replay:
            assert!(app.update_task_title(task.id, initial.to_string()));
            assert!(ctx.frame(&mut target, &mut app).drawn);
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            for _ in 0..word_lefts {
                ctx.input.push_key(Key::WordLeft);
            }
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.text.push_str(insert_str);
            ctx.input.pointer = Some(qc_center);
            ctx.input.pressed = true;
            ctx.input.released = true;
            ctx.input.down = false;
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.pointer = None;
            let actual = app.storage().get_task(task.id).unwrap().unwrap().title;

            assert_eq!(
                actual, expected,
                "CJK/mixed WordLeft blur replay must match native CPUI Editor for '{initial}'"
            );
            assert_eq!(app.quick_capture_draft(), "");
        }

        // 4. Combining mark backspace ("Cafe\u{0301}"): compare native split-frame vs same-frame
        //    blur replay -> both must delete the entire "e\u{0301}" grapheme leaving "Caf"!
        let combining = "Cafe\u{0301}";
        assert!(app.update_task_title(task.id, combining.to_string()));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.push_key(Key::Backspace);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, qc_box);
        ctx.input.pointer = None;
        let expected_combining = app.storage().get_task(task.id).unwrap().unwrap().title;
        assert_eq!(expected_combining, "Caf");

        assert!(app.update_task_title(task.id, combining.to_string()));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.push_key(Key::Backspace);
        ctx.input.pointer = Some(qc_center);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;
        let actual_combining = app.storage().get_task(task.id).unwrap().unwrap().title;
        assert_eq!(
            actual_combining, expected_combining,
            "combining character backspace blur replay must delete whole grapheme cluster"
        );
    }

    /// Round-5 Item 3 (P2): Same-frame "click blank note (press+release) BEFORE typing 'x'",
    /// followed by 'z' on the next frame, must keep title `"BASE"` and deliver `"xz"` to the note;
    /// conversely, typing 'x' BEFORE clicking the blank note must keep `"BASEx"` in title and `""`
    /// in note.
    #[test]
    fn offscreen_round5_same_frame_press_before_edits_routes_first_char_to_clicked_input() {
        use crate::text_edit::FramePressInputOrder;

        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let task = storage
            .create_task(CreateTaskInput {
                title: "BASE".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.selected_task_id = Some(task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
        let note_box = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
        let note_center = (
            ((note_box.x0 + note_box.x1) / 2.0) as f32,
            ((note_box.y0 + note_box.y1) / 2.0) as f32,
        );

        // Case A: Click Note FIRST (press + release), THEN type 'x' in the same frame, then 'z'
        // on the next frame -> Title stays "BASE", Note becomes "xz"!
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        app.text_edit
            .set_next_press_order_for_test(FramePressInputOrder::PressBeforeEdits);
        ctx.input.pointer = Some(note_center);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.input.text.push('x');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;

        ctx.input.text.push('z');
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let saved_a = app.storage().get_task(task.id).unwrap().unwrap();
        assert_eq!(
            saved_a.title, "BASE",
            "post-click 'x' must NOT leak back into previously focused title"
        );
        assert_eq!(
            saved_a.note.as_deref(),
            Some("xz"),
            "post-click 'x' followed by 'z' must land intact in newly clicked note"
        );

        // Case B (converse): Type 'x' FIRST, THEN click blank Note in the same frame -> Title
        // becomes "BASEx", Note stays empty!
        assert!(app.update_task_note(task.id, String::new()));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        app.text_edit
            .set_next_press_order_for_test(FramePressInputOrder::EditsBeforePress);
        ctx.input.pointer = Some(note_center);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.input.text.push('x');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;

        let saved_b = app.storage().get_task(task.id).unwrap().unwrap();
        assert_eq!(saved_b.title, "BASEx");
        assert_eq!(saved_b.note.as_deref().unwrap_or(""), "");
    }

    /// Round-5 Item 4 (P2): After a failed tag creation under a write lock, editing the tag
    /// popover search text to a filter prefix (e.g. "研") without submitting must abandon the old
    /// `pending_tag_attach` so unlocking and clicking an existing tag ("研发项目") attaches ONLY
    /// "研发项目" and never creates "研" or the abandoned failed tag.
    #[test]
    fn offscreen_round5_tag_search_prefix_after_lock_failure_never_creates_prefix_tag() {
        let dir = std::env::temp_dir().join(format!("fovea-r5-tag-prefix-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        let task_id = {
            let mut init = Storage::open(&db_path).expect("init storage");
            init.create_tag(CreateTagInput {
                title: "研发项目".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();
            init.create_task(CreateTaskInput {
                title: "标签筛选测试任务".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap()
            .id
        };

        {
            let mut app = FoveaApp::open(&db_path).expect("open app");
            app.storage()
                .connection()
                .busy_timeout(Duration::from_millis(0))
                .unwrap();
            let second_conn = Storage::open(&db_path).expect("second conn");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.selected_task_id = Some(task_id);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            // Open tag popover and fail submitting "待建标签" under write lock.
            let add_btn = find_node_bounds(&ctx, Role::Button, "添加任务标签").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, add_btn);
            let tag_input = find_node_bounds(&ctx, Role::TextInput, "检查器标签输入").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, tag_input);
            ctx.input.pointer = None;
            ctx.input.text.push_str("待建标签");
            assert!(ctx.frame(&mut target, &mut app).drawn);

            second_conn
                .connection()
                .execute_batch("BEGIN IMMEDIATE;")
                .unwrap();
            ctx.input.push_key(Key::Enter);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert!(app.last_error().is_some());
            assert_eq!(
                app.inspector.task_drafts.pending_tag_attach.as_deref(),
                Some("待建标签")
            );

            // Now change the popover text to "研" (without Enter) to filter for "研发项目".
            ctx.input.push_key(Key::SelectAll);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.text.push('研');
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert_eq!(
                app.inspector.task_drafts.pending_tag_attach, None,
                "editing search text without submitting must clear failed pending_tag_attach"
            );

            // Unlock and click the existing matching row "研发项目", then close window.
            second_conn.connection().execute_batch("ROLLBACK;").unwrap();
            let existing_row = find_node_bounds(&ctx, Role::Button, "选择标签：研发项目")
                .expect("filtered existing tag row should be visible");
            click_bounds(&mut ctx, &mut target, &mut app, existing_row);
            ctx.input.pointer = None;
            assert!(app.last_error().is_none());
            assert!(simulate_window_close(&mut ctx, &mut target, &mut app));

            drop(app);
            drop(second_conn);
        }

        // Reopen database and verify ONLY "研发项目" exists and is attached!
        {
            let reopened = Storage::open(&db_path).expect("reopen storage");
            let all_tags = reopened.list_tags(true).unwrap();
            let tag_titles: Vec<&str> = all_tags.iter().map(|s| s.tag.title.as_str()).collect();
            assert_eq!(
                tag_titles,
                vec!["研发项目"],
                "neither filter prefix '研' nor abandoned '待建标签' may be created"
            );
            let hydrated = reopened
                .list_inbox_tasks(true)
                .unwrap()
                .into_iter()
                .find(|i| i.task.id == task_id)
                .unwrap();
            let attached: Vec<&str> = hydrated.tags.iter().map(|t| t.title.as_str()).collect();
            assert_eq!(attached, vec!["研发项目"]);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-5 Item 5 (P2): Clicking an existing matching tag row while SQLite holds a write lock
    /// must record a pending tag attachment that blocks task switch, `Ctrl+2`, `Ctrl+N`, and window
    /// close while locked, and automatically attaches the tag to the original task once unlocked.
    #[test]
    fn offscreen_round5_locked_existing_tag_click_blocks_leaving_and_retries_after_unlock() {
        let dir =
            std::env::temp_dir().join(format!("fovea-r5-existing-tag-lock-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        let (task_a_id, task_b_id, tag_id) = {
            let mut init = Storage::open(&db_path).expect("init storage");
            let tag = init
                .create_tag(CreateTagInput {
                    title: "研发项目".to_string(),
                    ..CreateTagInput::default()
                })
                .unwrap();
            let t1 = init
                .create_task(CreateTaskInput {
                    title: "任务甲".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap();
            let t2 = init
                .create_task(CreateTaskInput {
                    title: "任务乙".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap();
            (t1.id, t2.id, tag.id)
        };

        let mut app = FoveaApp::open(&db_path).expect("open app");
        app.storage()
            .connection()
            .busy_timeout(Duration::from_millis(0))
            .unwrap();
        let mut second_conn = Storage::open(&db_path).expect("second conn");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        // Case 1: Lock -> click existing tag "研发项目" on 任务甲 -> task switch, Ctrl+2, Ctrl+N,
        // and close are ALL blocked; Unlock -> close flushes attachment to 任务甲!
        app.selected_task_id = Some(task_a_id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let add_btn = find_node_bounds(&ctx, Role::Button, "添加任务标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, add_btn);
        ctx.input.pointer = None;

        second_conn
            .connection()
            .execute_batch("BEGIN IMMEDIATE;")
            .unwrap();
        let tag_row = find_node_bounds(&ctx, Role::Button, "选择标签：研发项目").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, tag_row);
        ctx.input.pointer = None;

        assert!(app.last_error().is_some());
        assert_eq!(
            app.inspector.task_drafts.pending_attach_tag_ids,
            vec![tag_id]
        );

        // Task switch blocked (dismiss popover on 1st click, click 任务乙 row on 2nd click):
        let row_b = ctx
            .accessibility()
            .nodes
            .iter()
            .find(|(_, n)| n.label() == Some("任务乙") || n.value() == Some("任务乙"))
            .and_then(|(_, n)| n.bounds())
            .expect("second task row text node should be rendered");
        click_bounds(&mut ctx, &mut target, &mut app, row_b);
        click_bounds(&mut ctx, &mut target, &mut app, row_b);
        ctx.input.pointer = None;
        assert_eq!(
            app.selected_task_id(),
            Some(task_a_id),
            "clicking another task row must be blocked while pending existing-tag attach cannot flush"
        );
        // Ctrl+2 view switch blocked:
        ctx.input.shortcuts.push(Shortcut::command('2'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Inbox);
        // Ctrl+N new task blocked:
        let count_before = app.tasks().len();
        ctx.input.shortcuts.push(Shortcut::command('n'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.tasks().len(), count_before);
        // Window close blocked:
        assert!(!simulate_window_close(&mut ctx, &mut target, &mut app));

        // Unlock -> window close succeeds AND attaches "研发项目" to 任务甲!
        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        assert!(simulate_window_close(&mut ctx, &mut target, &mut app));
        let hydrated_a = app
            .storage()
            .list_inbox_tasks(true)
            .unwrap()
            .into_iter()
            .find(|i| i.task.id == task_a_id)
            .unwrap();
        assert_eq!(hydrated_a.tags.len(), 1);
        assert_eq!(hydrated_a.tags[0].id, tag_id);

        // Case 2: Lock -> click existing tag "研发项目" on 任务乙 -> Unlock -> direct Ctrl+2 view
        // switch flushes attachment to 任务乙 and switches to Projects!
        app.selected_task_id = Some(task_b_id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let add_btn = find_node_bounds(&ctx, Role::Button, "添加任务标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, add_btn);
        ctx.input.pointer = None;

        second_conn
            .connection()
            .execute_batch("BEGIN IMMEDIATE;")
            .unwrap();
        let tag_row = find_node_bounds(&ctx, Role::Button, "选择标签：研发项目").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, tag_row);
        ctx.input.pointer = None;
        assert!(app.last_error().is_some());

        second_conn.connection().execute_batch("ROLLBACK;").unwrap();
        ctx.input.shortcuts.push(Shortcut::command('2'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Projects);
        let hydrated_b = app
            .storage()
            .list_inbox_tasks(true)
            .unwrap()
            .into_iter()
            .find(|i| i.task.id == task_b_id)
            .unwrap();
        assert_eq!(hydrated_b.tags.len(), 1);
        assert_eq!(hydrated_b.tags[0].id, tag_id);

        // Case 3: Pending tag deleted externally (`NotFound`) clears stale queue instead of
        // deadlocking navigation/close.
        app.set_active_view(BuiltInView::Inbox);
        assert!(app.remove_task_tag(task_b_id, tag_id));
        app.selected_task_id = Some(task_b_id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let add_btn = find_node_bounds(&ctx, Role::Button, "添加任务标签").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, add_btn);
        ctx.input.pointer = None;
        second_conn
            .connection()
            .execute_batch("BEGIN IMMEDIATE;")
            .unwrap();
        let tag_row = find_node_bounds(&ctx, Role::Button, "选择标签：研发项目").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, tag_row);
        ctx.input.pointer = None;
        assert_eq!(
            app.inspector.task_drafts.pending_attach_tag_ids,
            vec![tag_id]
        );
        second_conn.connection().execute_batch("ROLLBACK;").unwrap();

        // External connection soft-deletes the tag before flush.
        second_conn.soft_delete_tag(tag_id).unwrap();
        assert!(
            simulate_window_close(&mut ctx, &mut target, &mut app),
            "externally deleted pending tag must clear cleanly instead of deadlocking close"
        );
        assert!(app.inspector.task_drafts.pending_attach_tag_ids.is_empty());

        drop(app);
        drop(second_conn);
        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-6 Item 1 (P2): Same-frame mixed pre-click + click + post-click input (`"a"` before
    /// clicking blank note, `"b"` after clicking blank note), followed by `"z"` on the next frame,
    /// must split strictly into title `"BASEa"` and note `"bz"` (and also suppress CPUI
    /// `hold_later()` Pass-2 tails cleanly when a non-Space key precedes text).
    #[test]
    fn offscreen_round6_mixed_pre_and_post_click_segments_split_between_title_and_note() {
        use crate::text_edit::TextEditEvent;

        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let task = storage
            .create_task(CreateTaskInput {
                title: "BASE".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.selected_task_id = Some(task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
        let note_box = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
        let note_center = (
            ((note_box.x0 + note_box.x1) / 2.0) as f32,
            ((note_box.y0 + note_box.y1) / 2.0) as f32,
        );

        // Case A: Title "BASE" focused at end -> same frame: 'a', click+release blank note, 'b'
        // -> next frame: 'z' -> Title == "BASEa", Note == "bz".
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        app.text_edit.set_next_frame_segments_for_test(
            vec![TextEditEvent::Text("a".to_string())],
            vec![TextEditEvent::Text("b".to_string())],
        );
        ctx.input.text.push_str("ab");
        ctx.input.pointer = Some(note_center);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;

        ctx.input.text.push('z');
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let saved = app.storage().get_task(task.id).unwrap().unwrap();
        assert_eq!(
            saved.title, "BASEa",
            "only pre-click 'a' may land in the blurred title"
        );
        assert_eq!(
            saved.note.as_deref(),
            Some("bz"),
            "post-click 'b' followed by next-frame 'z' must land in the newly clicked note"
        );

        // Case B: Non-Space key before text triggers CPUI's `Input::hold_later()` Pass 2:
        // Title "BASE" focused at end -> same frame: [Backspace, 'a'], click blank note, ['b']
        // -> next frame: 'z' -> Title == "BASa", Note == "bz" (zero Pass-2 duplication!).
        assert!(app.update_task_title(task.id, "BASE".to_string()));
        assert!(app.update_task_note(task.id, String::new()));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        app.text_edit.set_next_frame_segments_for_test(
            vec![
                TextEditEvent::Key {
                    key: Key::Backspace,
                    shift: false,
                },
                TextEditEvent::Text("a".to_string()),
            ],
            vec![TextEditEvent::Text("b".to_string())],
        );
        ctx.input.push_key(Key::Backspace);
        ctx.input.text.push_str("ab");
        ctx.input.pointer = Some(note_center);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;

        ctx.input.text.push('z');
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let saved_b = app.storage().get_task(task.id).unwrap().unwrap();
        assert_eq!(saved_b.title, "BASa");
        assert_eq!(saved_b.note.as_deref(), Some("bz"));
    }

    /// Round-6 Item 2 (P2): After a same-frame edit + click that places the caret after `'B'` in
    /// `"BASE"`, typing `'z'` on the next frame must insert at index 1 using the authoritative
    /// `ShadowEditor` caret:
    /// - Case 2A (cross-field): Note `"abc"` + click Title after `'B'` -> next frame `'z'` =>
    ///   Title `"BzASE"`, Note `"abc"`.
    /// - Case 2B (same-field): Title `"BASE"` end `'a'` + click Title after `'B'` -> next frame
    ///   `'z'` => Title `"BzASEa"`.
    #[test]
    fn offscreen_round6_same_frame_click_caret_stays_authoritative_on_next_frame() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let task = storage
            .create_task(CreateTaskInput {
                title: "BASE".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let theme = Theme::light();
        let pad_x = theme.spacing * 1.75 * 10.0 / 14.0;
        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(theme);

        app.selected_task_id = Some(task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let w_b = measure_ui_text_width(&mut target, theme, false, "B");
        let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
        let note_box = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
        let qc_box = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题").unwrap();
        let after_b = (
            title_box.x0 as f32 + pad_x + w_b,
            ((title_box.y0 + title_box.y1) / 2.0) as f32,
        );

        // Case 2A: Focus Note -> same-frame type "abc" + click Title after 'B' -> next frame 'z'
        click_bounds(&mut ctx, &mut target, &mut app, note_box);
        ctx.input.pointer = None;

        ctx.input.text.push_str("abc");
        ctx.input.pointer = Some(after_b);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;

        ctx.input.text.push('z');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, qc_box);
        ctx.input.pointer = None;

        let saved_a = app.storage().get_task(task.id).unwrap().unwrap();
        assert_eq!(
            saved_a.title, "BzASE",
            "next-frame 'z' must insert at B|ASE instead of polluted end-of-string BASEz"
        );
        assert_eq!(saved_a.note.as_deref(), Some("abc"));

        // Case 2B: Reset Title to "BASE", focus at end -> same-frame type 'a' + click after 'B'
        // -> next frame 'z' -> Title must be "BzASEa"!
        assert!(app.update_task_title(task.id, "BASE".to_string()));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        ctx.input.text.push('a');
        ctx.input.pointer = Some(after_b);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;

        ctx.input.text.push('z');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, qc_box);
        ctx.input.pointer = None;

        let saved_b = app.storage().get_task(task.id).unwrap().unwrap();
        assert_eq!(
            saved_b.title, "BzASEa",
            "same-field pre-click 'a' + click after 'B' + next-frame 'z' must produce BzASEa"
        );
    }

    /// Round-6 Item 3 (P2): Selecting `"Beta"` in `"Alpha Beta"` and sending `Key::Cut` + clicking
    /// Quick Capture in the same frame must persist `"Alpha "` AND emit `Some("Beta")` in
    /// `FrameOutput::clipboard`, matching split-frame CPUI output identically.
    #[test]
    fn offscreen_round6_same_frame_cut_and_blur_emits_clipboard_output() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let task = storage
            .create_task(CreateTaskInput {
                title: "Alpha Beta".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.selected_task_id = Some(task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
        let qc_box = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题").unwrap();
        let qc_center = (
            ((qc_box.x0 + qc_box.x1) / 2.0) as f32,
            ((qc_box.y0 + qc_box.y1) / 2.0) as f32,
        );

        // Split-frame baseline:
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.shift = true;
        ctx.input.push_key(Key::WordLeft);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.shift = false;
        ctx.input.push_key(Key::Cut);
        let split_cut = ctx.frame(&mut target, &mut app);
        assert_eq!(split_cut.clipboard.as_deref(), Some("Beta"));
        assert_eq!(app.inspector.task_drafts.title, "Alpha ");
        click_bounds(&mut ctx, &mut target, &mut app, qc_box);
        ctx.input.pointer = None;
        let expected_title = app.storage().get_task(task.id).unwrap().unwrap().title;
        assert_eq!(expected_title, "Alpha");

        // Same-frame Cut + click Quick Capture:
        assert!(app.update_task_title(task.id, "Alpha Beta".to_string()));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.shift = true;
        ctx.input.push_key(Key::WordLeft);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.shift = false;

        ctx.input.push_key(Key::Cut);
        ctx.input.pointer = Some(qc_center);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        let same_frame_cut = ctx.frame(&mut target, &mut app);
        ctx.input.pointer = None;

        assert_eq!(
            same_frame_cut.clipboard, split_cut.clipboard,
            "same-frame Cut + blur must forward Some(\"Beta\") to FrameOutput::clipboard"
        );
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().title,
            expected_title
        );
        assert_eq!(app.quick_capture_draft(), "");
    }

    /// Round-6 Item 4 (P2): Tamil spacing-combining grapheme (`abகி`), Hebrew/Latin BiDi `Left`
    /// navigation, and multiline Chinese-parenthesis soft-wrapping `Home` must match split-frame
    /// native CPUI `TextInput` / `Textarea` byte-for-byte on same-frame blur replay.
    #[test]
    fn offscreen_round6_tamil_grapheme_hebrew_bidi_and_cjk_bracket_wrap_match_native_cpui() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let task = storage
            .create_task(CreateTaskInput {
                title: "init".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.selected_task_id = Some(task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
        let note_box = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
        let qc_box = find_node_bounds(&ctx, Role::TextInput, "快速收集任务标题").unwrap();
        let qc_center = (
            ((qc_box.x0 + qc_box.x1) / 2.0) as f32,
            ((qc_box.y0 + qc_box.y1) / 2.0) as f32,
        );

        // 4A: Tamil spacing combining mark (`abகி` = "ab\u{0B95}\u{0BBF}") -> Backspace + blur
        let tamil = "ab\u{0B95}\u{0BBF}";
        assert!(app.update_task_title(task.id, tamil.to_string()));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.push_key(Key::Backspace);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, qc_box);
        ctx.input.pointer = None;
        let expected_tamil = app.storage().get_task(task.id).unwrap().unwrap().title;
        assert_eq!(expected_tamil, "ab");

        assert!(app.update_task_title(task.id, tamil.to_string()));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.push_key(Key::Backspace);
        ctx.input.pointer = Some(qc_center);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;
        let actual_tamil = app.storage().get_task(task.id).unwrap().unwrap().title;
        assert_eq!(actual_tamil, expected_tamil);

        // 4B: Hebrew + Latin BiDi (`Left` then insert `'X'`) -> compare split-frame vs same-frame
        for (sample, left_presses) in [
            ("abשלוםcd", 1usize),
            ("abשלוםcd", 3),
            ("שלום123", 1),
            ("שלום123", 2),
        ] {
            // Split-frame native ground truth:
            assert!(app.update_task_title(task.id, sample.to_string()));
            assert!(ctx.frame(&mut target, &mut app).drawn);
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            for _ in 0..left_presses {
                ctx.input.push_key(Key::Left);
            }
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.text.push('X');
            assert!(ctx.frame(&mut target, &mut app).drawn);
            click_bounds(&mut ctx, &mut target, &mut app, qc_box);
            ctx.input.pointer = None;
            let expected = app.storage().get_task(task.id).unwrap().unwrap().title;

            // Same-frame blur replay:
            assert!(app.update_task_title(task.id, sample.to_string()));
            assert!(ctx.frame(&mut target, &mut app).drawn);
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            for _ in 0..left_presses {
                ctx.input.push_key(Key::Left);
            }
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.text.push('X');
            ctx.input.pointer = Some(qc_center);
            ctx.input.pressed = true;
            ctx.input.released = true;
            ctx.input.down = false;
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.pointer = None;
            let actual = app.storage().get_task(task.id).unwrap().unwrap().title;

            assert_eq!(
                actual, expected,
                "BiDi Left({left_presses}) + insert blur replay must match native CPUI for '{sample}'"
            );
        }

        // 4C: Multiline note with Chinese parentheses wrapping across multiple lines + `Home` +
        // same-frame insert `'X'` + click Quick Capture -> byte-for-byte match with native CPUI!
        let wrapped_cjk = "这是一段用于测试中文括号自动折行行为的长备注（包含左括号与右括号的连续中文内容）需要跨越第一行并在第二行继续显示";

        // Split-frame native ground truth:
        assert!(app.update_task_note(task.id, wrapped_cjk.to_string()));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, note_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::Down);
        ctx.input.push_key(Key::Down);
        ctx.input.push_key(Key::Down);
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.push_key(Key::Home);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push('X');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, qc_box);
        ctx.input.pointer = None;
        let expected_note = app
            .storage()
            .get_task(task.id)
            .unwrap()
            .unwrap()
            .note
            .unwrap_or_default();
        assert!(
            !expected_note.starts_with('X'),
            "test string must soft-wrap onto multiple lines so Home lands on a wrapped line start"
        );

        // Same-frame blur replay:
        assert!(app.update_task_note(task.id, wrapped_cjk.to_string()));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, note_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::Down);
        ctx.input.push_key(Key::Down);
        ctx.input.push_key(Key::Down);
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.push_key(Key::Home);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push('X');
        ctx.input.pointer = Some(qc_center);
        ctx.input.pressed = true;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = None;
        let actual_note = app
            .storage()
            .get_task(task.id)
            .unwrap()
            .unwrap()
            .note
            .unwrap_or_default();

        assert_eq!(
            actual_note, expected_note,
            "Chinese-bracket wrapped multiline Home + insert blur replay must match native CPUI"
        );
    }

    /// Round-6 Item 5 (P2): When trailing characters (`"tail"`) arrive right before `SC_MINIMIZE`
    /// and `WM_CLOSE` (so CPUI skips `App::ui`), minimized `handle_close_requested(true)` must
    /// drain the unconsumed hook events through the focused field's `ShadowEditor` before flushing,
    /// persisting `"新建动作prefixtail"` on disk (and never duplicating on retry after a lock).
    #[test]
    fn offscreen_round6_minimized_close_drains_unconsumed_tail_to_sqlite() {
        use crate::text_edit::TextEditEvent;

        let dir = std::env::temp_dir().join(format!("fovea-r6-min-tail-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        let task_id = {
            let mut init = Storage::open(&db_path).expect("init storage");
            init.create_task(CreateTaskInput {
                title: "新建动作".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap()
            .id
        };

        // 1. Type "prefix" in focused title, inject unconsumed "tail", close while minimized ->
        //    immediately approves close and persists "新建动作prefixtail".
        {
            let mut app = FoveaApp::open(&db_path).expect("open app");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.selected_task_id = Some(task_id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.text.push_str("prefix");
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert_eq!(app.inspector.task_drafts.title, "新建动作prefix");

            // Simulate `tail` + `SC_MINIMIZE` + `WM_CLOSE` arriving in one batch (no redraw!).
            app.text_edit
                .set_unconsumed_close_events_for_test(vec![TextEditEvent::Text(
                    "tail".to_string(),
                )]);
            assert!(
                app.handle_close_requested(true),
                "minimized close must drain unconsumed 'tail', flush to SQLite, and return true"
            );
            assert!(!app.pending_close_window);
        }

        // Reopen DB from disk and verify durable "新建动作prefixtail"!
        {
            let reopened = Storage::open(&db_path).expect("reopen storage");
            assert_eq!(
                reopened.get_task(task_id).unwrap().unwrap().title,
                "新建动作prefixtail"
            );
        }

        // 2. Under SQLite write lock: first minimized close drains "more" into draft and refuses
        //    close; after unlock, second minimized close flushes "新建动作prefixtailmore" ONCE!
        {
            let mut app = FoveaApp::open(&db_path).expect("open app 2");
            app.storage()
                .connection()
                .busy_timeout(Duration::from_millis(0))
                .unwrap();
            let second_conn = Storage::open(&db_path).expect("second conn");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.selected_task_id = Some(task_id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            second_conn
                .connection()
                .execute_batch("BEGIN IMMEDIATE;")
                .unwrap();
            app.text_edit
                .set_unconsumed_close_events_for_test(vec![TextEditEvent::Text(
                    "more".to_string(),
                )]);
            assert!(
                !app.handle_close_requested(true),
                "write lock must block minimized close while keeping drained 'more' in draft"
            );
            assert_eq!(app.inspector.task_drafts.title, "新建动作prefixtailmore");

            second_conn.connection().execute_batch("ROLLBACK;").unwrap();
            assert!(
                app.handle_close_requested(true),
                "unlocked retry must succeed without duplicating 'more'"
            );
            drop(app);
            drop(second_conn);
        }

        {
            let reopened = Storage::open(&db_path).expect("reopen storage 2");
            assert_eq!(
                reopened.get_task(task_id).unwrap().unwrap().title,
                "新建动作prefixtailmore"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-7 Item 1 (P2): Typing `Backspace`, `'a'`, and clicking an empty note in the same
    /// frame (where CPUI's `Input::hold_later()` holds `'a'` for Pass 2) must keep BOTH
    /// `Backspace` and `'a'` in the previously focused title (`"BASa"`), leave the clicked note
    /// empty, and let next-frame `'z'` land cleanly in the note (`"z"`).
    #[test]
    fn offscreen_round7_backspace_then_char_and_cross_field_click_keeps_char_in_title() {
        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let task = storage
            .create_task(CreateTaskInput {
                title: "BASE".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());

        app.selected_task_id = Some(task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
        let note_box = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
        let note_center = (
            ((note_box.x0 + note_box.x1) / 2.0) as f32,
            ((note_box.y0 + note_box.y1) / 2.0) as f32,
        );

        // Split-frame baseline: Backspace -> 'a' -> click blank note -> 'z' => "BASa" / "z".
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.push_key(Key::Backspace);
        ctx.input.text.push('a');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, note_box);
        ctx.input.pointer = None;
        ctx.input.text.push('z');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let baseline = app.storage().get_task(task.id).unwrap().unwrap();
        assert_eq!(baseline.title, "BASa");
        assert_eq!(baseline.note.as_deref(), Some("z"));

        // Same-frame reproduction (repeated twice as in review):
        for _ in 0..2 {
            assert!(app.update_task_title(task.id, "BASE".to_string()));
            assert!(app.update_task_note(task.id, String::new()));
            assert!(ctx.frame(&mut target, &mut app).drawn);
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            // Simulate Win32 pre_click = [Backspace, 'a'], saw_click = true, post_click = []
            // paired with CPUI's `push_key(Backspace)` + `text.push('a')` which triggers
            // `Input::hold_later()` holding `'a'` onto Pass 2!
            app.text_edit.set_next_frame_segments_for_test(
                vec![
                    TextEditEvent::Key {
                        key: Key::Backspace,
                        shift: false,
                    },
                    TextEditEvent::Text("a".to_string()),
                ],
                Vec::new(),
            );
            ctx.input.push_key(Key::Backspace);
            ctx.input.text.push('a');
            ctx.input.pointer = Some(note_center);
            ctx.input.pressed = true;
            ctx.input.released = true;
            ctx.input.down = false;
            assert!(ctx.frame(&mut target, &mut app).drawn);
            ctx.input.pointer = None;

            assert_eq!(app.inspector.task_drafts.title, "BASa");
            assert_eq!(
                app.inspector.task_drafts.note, "",
                "held-back pre-click 'a' must never leak into the newly clicked note"
            );

            ctx.input.text.push('z');
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let saved = app.storage().get_task(task.id).unwrap().unwrap();
            assert_eq!(saved.title, "BASa");
            assert_eq!(saved.note.as_deref(), Some("z"));
        }
    }

    /// Round-7 Item 2 (P2): Typing `'a'` at the end of title `"BASE"`, clicking the empty note,
    /// and typing `'b'` right before minimizing and closing (`WM_CLOSE` with no intervening
    /// redraw) must replay all segments in order and persist BOTH `"BASEa"` and `"b"` to SQLite.
    #[test]
    fn offscreen_round7_cross_field_click_and_type_before_minimized_close_persists_both_fields() {
        let dir = std::env::temp_dir().join(format!("fovea-r7-min-cross-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        let task_id = {
            let mut init = Storage::open(&db_path).expect("init storage");
            init.create_task(CreateTaskInput {
                title: "BASE".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap()
            .id
        };

        // Test at 1.5x DPI to also verify physical -> logical coordinate conversion on click!
        let scale = 1.5_f32;
        {
            let mut app = FoveaApp::open(&db_path).expect("open app");
            let mut target = Offscreen::new(1120.0, 740.0, scale).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.selected_task_id = Some(task_id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
            let note_box =
                find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
            let note_center_phys = (
                (((note_box.x0 + note_box.x1) / 2.0) as f32) * scale,
                (((note_box.y0 + note_box.y1) / 2.0) as f32) * scale,
            );

            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            // Simulate `'a'`, physical click on note, `'b'`, then `SC_MINIMIZE` + `WM_CLOSE`.
            app.text_edit.set_unconsumed_close_items_for_test(vec![
                CloseInputItem::Edit(TextEditEvent::Text("a".to_string())),
                CloseInputItem::LeftClick {
                    x: note_center_phys.0,
                    y: note_center_phys.1,
                    is_logical: false,
                    shift: false,
                },
                CloseInputItem::Edit(TextEditEvent::Text("b".to_string())),
            ]);
            assert!(
                app.handle_close_requested(true),
                "minimized close must drain pre-click 'a' and post-click 'b' and approve close"
            );
        }

        let reopened = Storage::open(&db_path).expect("reopen storage");
        let saved = reopened.get_task(task_id).unwrap().unwrap();
        assert_eq!(saved.title, "BASEa");
        assert_eq!(saved.note.as_deref(), Some("b"));

        // Also verify clicking outside all inputs blurs cleanly so trailing chars don't corrupt title.
        {
            let mut app = FoveaApp::open(&db_path).expect("open app 2");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.selected_task_id = Some(task_id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            app.text_edit.set_unconsumed_close_items_for_test(vec![
                CloseInputItem::Edit(TextEditEvent::Text("!".to_string())),
                CloseInputItem::LeftClick {
                    x: 4.0,
                    y: 4.0,
                    is_logical: true,
                    shift: false,
                },
                CloseInputItem::Edit(TextEditEvent::Text("IGNORED".to_string())),
            ]);
            assert!(app.handle_close_requested(true));
        }

        let reopened2 = Storage::open(&db_path).expect("reopen storage 2");
        assert_eq!(
            reopened2.get_task(task_id).unwrap().unwrap().title,
            "BASEa!"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-7 Item 3 (P2): When a SQLite write lock rejects a minimized close that already
    /// drained `"tail"` into drafts, restoring the window (where CPUI's `view.ctx.input.text`
    /// still carries the buffered `"tail"` prefix) and typing `"z"` before closing must persist
    /// `"BASEtailz"` — never `"BASEtailtailz"`.
    #[test]
    fn offscreen_round7_lock_rejected_minimized_close_then_restore_never_duplicates_tail() {
        let dir = std::env::temp_dir().join(format!("fovea-r7-min-restore-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        // Test both restore paths:
        // (a) restore frame carries buffered `"tail"`, next frame carries `"z"`;
        // (b) restore frame carries combined `"tailz"` in the very same frame.
        for same_frame_z in [false, true] {
            let task_id = {
                let mut init = Storage::open(&db_path).expect("init storage");
                init.create_task(CreateTaskInput {
                    title: "BASE".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap()
                .id
            };

            {
                let mut app = FoveaApp::open(&db_path).expect("open app");
                app.storage()
                    .connection()
                    .busy_timeout(Duration::from_millis(0))
                    .unwrap();
                let second_conn = Storage::open(&db_path).expect("second conn");
                let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
                let mut ctx = headless_context(Theme::light());

                app.selected_task_id = Some(task_id);
                assert!(ctx.frame(&mut target, &mut app).drawn);
                let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
                click_bounds(&mut ctx, &mut target, &mut app, title_box);
                ctx.input.pointer = None;
                ctx.input.push_key(Key::End);
                assert!(ctx.frame(&mut target, &mut app).drawn);

                // Hold write lock and deliver `"tail"` + minimize + `WM_CLOSE`.
                second_conn
                    .connection()
                    .execute_batch("BEGIN IMMEDIATE;")
                    .unwrap();
                app.text_edit
                    .set_unconsumed_close_events_for_test(vec![TextEditEvent::Text(
                        "tail".to_string(),
                    )]);
                assert!(
                    !app.handle_close_requested(true),
                    "write lock must refuse minimized close while preserving window alive"
                );
                assert_eq!(app.inspector.task_drafts.title, "BASEtail");

                // Release write lock and simulate window restore: CPUI finally runs `App::ui`
                // with `"tail"` still sitting in `ctx.input.text`!
                second_conn.connection().execute_batch("ROLLBACK;").unwrap();
                if same_frame_z {
                    ctx.input.text.push_str("tailz");
                    assert!(ctx.frame(&mut target, &mut app).drawn);
                } else {
                    ctx.input.text.push_str("tail");
                    assert!(ctx.frame(&mut target, &mut app).drawn);
                    assert_eq!(app.inspector.task_drafts.title, "BASEtail");
                    ctx.input.text.push('z');
                    assert!(ctx.frame(&mut target, &mut app).drawn);
                }
                assert_eq!(
                    app.inspector.task_drafts.title, "BASEtailz",
                    "restoring after lock-rejected minimized close must never duplicate 'tail'"
                );

                // Close cleanly on the restored window.
                assert!(!app.handle_close_requested(false));
                let close_out = ctx.frame(&mut target, &mut app);
                assert!(close_out.close_window);
                drop(app);
                drop(second_conn);
            }

            let reopened = Storage::open(&db_path).expect("reopen storage");
            assert_eq!(
                reopened.get_task(task_id).unwrap().unwrap().title,
                "BASEtailz",
                "same_frame_z={same_frame_z}: persisted title must be BASEtailz"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Finds the horizontal center (in physical pixels) of the accent-colored vertical caret bar
    /// painted inside `bounds` in `snapshot`.
    fn find_painted_caret_x(
        snapshot: &cpui::Snapshot,
        bounds: AccessRect,
        scale: f32,
        accent: cpui::Color,
    ) -> Option<f32> {
        let target_r = (accent.r * 255.0).round() as i32;
        let target_g = (accent.g * 255.0).round() as i32;
        let target_b = (accent.b * 255.0).round() as i32;
        let x0 = ((bounds.x0 as f32 + 2.0) * scale).floor().max(0.0) as usize;
        let x1 = ((bounds.x1 as f32 - 2.0) * scale)
            .ceil()
            .min(snapshot.width as f32) as usize;
        let y0 = ((bounds.y0 as f32 + 4.0) * scale).floor().max(0.0) as usize;
        let y1 = ((bounds.y1 as f32 - 4.0) * scale)
            .ceil()
            .min(snapshot.height as f32) as usize;
        let mut best_col: Option<(usize, usize)> = None;
        for x in x0..x1 {
            let mut hits = 0usize;
            for y in y0..y1 {
                let px = snapshot.pixels[y * (snapshot.width as usize) + x];
                let r = ((px >> 16) & 0xFF) as i32;
                let g = ((px >> 8) & 0xFF) as i32;
                let b = (px & 0xFF) as i32;
                if (r - target_r).abs() <= 40
                    && (g - target_g).abs() <= 40
                    && (b - target_b).abs() <= 40
                {
                    hits += 1;
                }
            }
            if hits >= (6.0 * scale).round() as usize
                && best_col.is_none_or(|(_, best_hits)| hits > best_hits)
            {
                best_col = Some((x, hits));
            }
        }
        best_col.map(|(x, _)| x as f32 / scale)
    }

    /// Round-7 Item 4 (P2): Typing `'a'` at the end of `"BASE"` and clicking after `'B'` in the
    /// same frame must realign BOTH the main window's painted vertical caret bar and
    /// `FrameOutput::ime_area` to the exact split-frame baseline coordinate across all 4 DPI
    /// scales (`1.0×, 1.25×, 1.5×, 2.0×`), on both the conflict frame and a subsequent idle frame.
    #[test]
    fn offscreen_round7_same_frame_edit_and_click_realigns_visible_caret_and_ime_all_scales() {
        let theme = Theme::light();
        let pad_x = theme.spacing * 1.75 * 10.0 / 14.0;

        for scale in [1.0_f32, 1.25, 1.5, 2.0] {
            let mut storage = Storage::open_in_memory().expect("in-memory storage");
            let task = storage
                .create_task(CreateTaskInput {
                    title: "BASE".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap();

            let mut app = FoveaApp::with_storage(storage).expect("init app");
            let mut target = Offscreen::new(1120.0, 740.0, scale).expect("offscreen");
            let mut ctx = headless_context(theme);

            app.selected_task_id = Some(task.id);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let w_b = measure_ui_text_width(&mut target, theme, false, "B");
            let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
            let after_b = (
                title_box.x0 as f32 + pad_x + w_b,
                ((title_box.y0 + title_box.y1) / 2.0) as f32,
            );

            // 1. Split-frame baseline: type 'a' -> click after 'B' -> idle frame.
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            ctx.input.text.push('a');
            assert!(ctx.frame(&mut target, &mut app).drawn);

            ctx.input.pointer = Some(after_b);
            ctx.input.pressed = true;
            ctx.input.released = true;
            ctx.input.down = false;
            let baseline_click = ctx.frame(&mut target, &mut app);
            ctx.input.pointer = None;
            let baseline_ime = baseline_click
                .ime_area
                .expect("baseline click frame must report ime_area");
            let baseline_caret_x =
                find_painted_caret_x(target.snapshot(), title_box, scale, theme.accent)
                    .expect("baseline click frame must paint visible caret bar");

            let baseline_idle = ctx.frame(&mut target, &mut app);
            let baseline_idle_ime = baseline_idle
                .ime_area
                .expect("baseline idle frame must report ime_area");

            // 2. Same-frame conflict: reset to "BASE", focus at end, type 'a' + click after 'B'.
            assert!(app.update_task_title(task.id, "BASE".to_string()));
            assert!(ctx.frame(&mut target, &mut app).drawn);
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            ctx.input.text.push('a');
            ctx.input.pointer = Some(after_b);
            ctx.input.pressed = true;
            ctx.input.released = true;
            ctx.input.down = false;
            let same_frame = ctx.frame(&mut target, &mut app);
            ctx.input.pointer = None;
            let same_ime = same_frame
                .ime_area
                .expect("same-frame conflict must report ime_area");
            let same_caret_x =
                find_painted_caret_x(target.snapshot(), title_box, scale, theme.accent)
                    .expect("same-frame conflict must paint visible caret bar");

            assert!(
                (same_ime.x - baseline_ime.x).abs() < 0.05,
                "scale={scale}: conflict frame IME x ({}) must match split-frame baseline ({})",
                same_ime.x,
                baseline_ime.x
            );
            assert!(
                (same_caret_x - baseline_caret_x).abs() <= 1.0 / scale + 0.05,
                "scale={scale}: painted caret x ({same_caret_x}) must match baseline ({baseline_caret_x})"
            );

            // 3. Idle frame after conflict: IME and painted caret must remain exact!
            let idle_after = ctx.frame(&mut target, &mut app);
            let idle_ime = idle_after
                .ime_area
                .expect("idle frame after conflict must report ime_area");
            let idle_caret_x =
                find_painted_caret_x(target.snapshot(), title_box, scale, theme.accent)
                    .expect("idle frame after conflict must paint visible caret bar");
            assert!(
                (idle_ime.x - baseline_idle_ime.x).abs() < 0.05,
                "scale={scale}: idle IME x ({}) must match baseline ({})",
                idle_ime.x,
                baseline_idle_ime.x
            );
            assert!(
                (idle_caret_x - baseline_caret_x).abs() <= 1.0 / scale + 0.05,
                "scale={scale}: idle painted caret x ({idle_caret_x}) must match baseline ({baseline_caret_x})"
            );

            // 4. Next-frame typing `'z'` still inserts at index 1 -> `"BzASEa"`.
            ctx.input.text.push('z');
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert_eq!(app.inspector.task_drafts.title, "BzASEa");
        }
    }

    /// Round-7 Item 5 (P2): Once the clearable `×` button appears and stabilizes on horizontally
    /// scrolled `QuickCapture` and `Search` inputs, clicking near the left visible text edge and
    /// same-frame typing `'~'` + clicking another box must insert `'~'` at the exact same UTF-8
    /// byte offset as the split-frame native CPUI baseline across an 8-case width/scale matrix.
    #[test]
    fn offscreen_round7_clearable_search_and_quick_capture_horizontal_scroll_click_matrix() {
        let matrix: [(f32, f32); 8] = [
            (880.0, 1.0),
            (880.0, 1.25),
            (880.0, 1.5),
            (880.0, 2.0),
            (1120.0, 1.0),
            (1120.0, 1.5),
            (960.0, 1.0),
            (1280.0, 2.0),
        ];
        // ~440-byte mixed ASCII + CJK text guaranteed to horizontally overflow both Search and
        // QuickCapture at every matrix width while exposing multi-byte UTF-8 boundaries.
        let long_text: String = (0..22)
            .map(|i| format!("item{i:02}测试文本abcdef_"))
            .collect();

        for (win_w, scale) in matrix {
            for is_search in [false, true] {
                let target_label = if is_search {
                    "搜索此处"
                } else {
                    "快速收集任务标题"
                };
                let other_label = if is_search {
                    "快速收集任务标题"
                } else {
                    "搜索此处"
                };

                let run_case = |same_frame_blur: bool| -> usize {
                    let mut storage = Storage::open_in_memory().expect("in-memory storage");
                    let task = storage
                        .create_task(CreateTaskInput {
                            title: "anchor".to_string(),
                            ..CreateTaskInput::default()
                        })
                        .unwrap();
                    let mut app = FoveaApp::with_storage(storage).expect("init app");
                    let mut target = Offscreen::new(win_w, 740.0, scale).expect("offscreen");
                    let mut ctx = headless_context(Theme::light());
                    app.selected_task_id = Some(task.id);
                    assert!(ctx.frame(&mut target, &mut app).drawn);

                    // 1. Click empty input -> type long text so clearable `×` button appears ->
                    //    render stabilization frames so layout & scroll settle.
                    let field_box_empty =
                        find_node_bounds(&ctx, Role::TextInput, target_label).unwrap();
                    click_bounds(&mut ctx, &mut target, &mut app, field_box_empty);
                    ctx.input.pointer = None;
                    ctx.input.text.push_str(&long_text);
                    assert!(ctx.frame(&mut target, &mut app).drawn);
                    assert!(ctx.frame(&mut target, &mut app).drawn);
                    assert!(ctx.frame(&mut target, &mut app).drawn);

                    // 2. Click near the left edge of the stabilized visible text area.
                    let field_box = find_node_bounds(&ctx, Role::TextInput, target_label).unwrap();
                    let other_box = find_node_bounds(&ctx, Role::TextInput, other_label).unwrap();
                    let left_edge_pt = (
                        field_box.x0 as f32 + 6.0,
                        ((field_box.y0 + field_box.y1) / 2.0) as f32,
                    );
                    let other_center = (
                        ((other_box.x0 + other_box.x1) / 2.0) as f32,
                        ((other_box.y0 + other_box.y1) / 2.0) as f32,
                    );
                    ctx.input.pointer = Some(left_edge_pt);
                    ctx.input.pressed = true;
                    ctx.input.released = true;
                    ctx.input.down = false;
                    assert!(ctx.frame(&mut target, &mut app).drawn);
                    ctx.input.pointer = None;

                    // 3. Type `'~'` and click the other input (split-frame vs same-frame).
                    if same_frame_blur {
                        ctx.input.text.push('~');
                        ctx.input.pointer = Some(other_center);
                        ctx.input.pressed = true;
                        ctx.input.released = true;
                        ctx.input.down = false;
                        assert!(ctx.frame(&mut target, &mut app).drawn);
                        ctx.input.pointer = None;
                    } else {
                        ctx.input.text.push('~');
                        assert!(ctx.frame(&mut target, &mut app).drawn);
                        click_bounds(&mut ctx, &mut target, &mut app, other_box);
                        ctx.input.pointer = None;
                    }

                    let value = if is_search {
                        app.search_query().to_string()
                    } else {
                        app.quick_capture_draft().to_string()
                    };
                    value
                        .find('~')
                        .expect("inserted '~' must be present in field text")
                };

                let expected_byte = run_case(false);
                let actual_byte = run_case(true);
                assert!(
                    expected_byte > 0 && expected_byte < long_text.len(),
                    "field={target_label} w={win_w} scale={scale}: test must scroll horizontally (got byte {expected_byte})"
                );
                assert_eq!(
                    actual_byte, expected_byte,
                    "field={target_label} w={win_w} scale={scale}: same-frame '~' insertion byte ({actual_byte}) must match split-frame baseline ({expected_byte})"
                );
            }
        }
    }

    /// Round-7 Item 6 (P3): Creating a task, focusing its 512-byte note, and deleting it 128
    /// times must evict every deleted task's `ShadowField` so the shadow table size remains
    /// bounded at O(visible fields) with zero leaked editors or note buffers.
    #[test]
    fn offscreen_round7_deleting_128_tasks_after_focusing_notes_evicts_shadow_editors() {
        let storage = Storage::open_in_memory().expect("in-memory storage");
        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(Theme::light());
        let note_512 = "N".repeat(512);

        for i in 0..128 {
            let task = app
                .storage
                .create_task(CreateTaskInput {
                    title: format!("Task {i}"),
                    note: Some(note_512.clone()),
                    ..CreateTaskInput::default()
                })
                .unwrap();
            app.refresh().unwrap();
            app.selected_task_id = Some(task.id);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            let note_box = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注")
                .expect("inspector task note must render");
            click_bounds(&mut ctx, &mut target, &mut app, note_box);
            ctx.input.pointer = None;
            assert!(app.text_edit.shadow_count() >= 1);

            assert!(app.soft_delete_selected_task());
            assert!(ctx.frame(&mut target, &mut app).drawn);

            if i == 15 || i == 127 {
                assert!(
                    app.text_edit.shadow_count() <= 4,
                    "after {} deletions, shadow table must evict deleted editors (got {})",
                    i + 1,
                    app.text_edit.shadow_count()
                );
            }
        }
        assert_eq!(
            app.text_edit.shadow_count(),
            0,
            "with no live focused inputs remaining, all 128 deleted task shadow editors must be freed"
        );
    }

    /// Round-8 Item 1 (P2): When a SQLite write lock rejects a minimized close that replayed
    /// `'a'` in Title `"BASE"` followed by clicking Note and typing `'b'`, unlocking and
    /// restoring the window must sync main-window CPUI focus and `FrameOutput::ime_area` to the
    /// Note field (not back to Title) so subsequently typing `'z'` and closing persists Title
    /// `"BASEa"` and Note `"bz"`. Also verifies that clicking blank space before a lock-rejected
    /// minimized close restores unfocused (`ime_area == None`).
    #[test]
    fn offscreen_round8_lock_rejected_cross_field_minimized_close_syncs_restore_focus_and_ime() {
        let dir = std::env::temp_dir().join(format!("fovea-r8-min-focus-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        // Test all three restore input shapes:
        // 0 = empty restore frame (Win32 `PeekMessageW` already drained queue), then next-frame `'z'`
        // 1 = buffered `"ab"` + stale click on restore frame, then next-frame `'z'`
        // 2 = empty buffered prefix, `'z'` arrives on the restore frame itself
        for mode in 0..3u8 {
            let task_id = {
                let mut init = Storage::open(&db_path).expect("init storage");
                init.create_task(CreateTaskInput {
                    title: "BASE".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap()
                .id
            };

            {
                let mut app = FoveaApp::open(&db_path).expect("open app");
                app.storage()
                    .connection()
                    .busy_timeout(Duration::from_millis(0))
                    .unwrap();
                let second_conn = Storage::open(&db_path).expect("second conn");
                let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
                let mut ctx = headless_context(Theme::light());

                app.selected_task_id = Some(task_id);
                assert!(ctx.frame(&mut target, &mut app).drawn);
                let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
                let note_box =
                    find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
                let note_center = (
                    ((note_box.x0 + note_box.x1) / 2.0) as f32,
                    ((note_box.y0 + note_box.y1) / 2.0) as f32,
                );

                // Focus Title at End before minimizing.
                click_bounds(&mut ctx, &mut target, &mut app, title_box);
                ctx.input.pointer = None;
                ctx.input.push_key(Key::End);
                assert!(ctx.frame(&mut target, &mut app).drawn);

                // Hold SQLite write lock and replay `'a' -> click Note -> 'b'` on minimized close.
                second_conn
                    .connection()
                    .execute_batch("BEGIN IMMEDIATE;")
                    .unwrap();
                app.text_edit.set_unconsumed_close_items_for_test(vec![
                    CloseInputItem::Edit(TextEditEvent::Text("a".to_string())),
                    CloseInputItem::LeftClick {
                        x: note_center.0,
                        y: note_center.1,
                        is_logical: true,
                        shift: false,
                    },
                    CloseInputItem::Edit(TextEditEvent::Text("b".to_string())),
                ]);
                assert!(
                    !app.handle_close_requested(true),
                    "mode={mode}: write lock must refuse minimized close"
                );
                assert_eq!(app.inspector.task_drafts.title, "BASEa");
                assert_eq!(app.inspector.task_drafts.note, "b");

                // Release write lock and restore window.
                second_conn.connection().execute_batch("ROLLBACK;").unwrap();
                let restore_out = match mode {
                    0 => ctx.frame(&mut target, &mut app),
                    1 => {
                        ctx.input.text.push_str("ab");
                        ctx.input.pointer = Some(note_center);
                        ctx.input.pressed = true;
                        ctx.input.released = true;
                        ctx.input.down = false;
                        let out = ctx.frame(&mut target, &mut app);
                        ctx.input.pointer = None;
                        out
                    }
                    _ => {
                        ctx.input.text.push('z');
                        ctx.frame(&mut target, &mut app)
                    }
                };
                assert!(restore_out.drawn);
                let ime = restore_out
                    .ime_area
                    .expect("restored frame must report ime_area on the newly focused Note");
                assert!(
                    ime.y >= note_box.y0 as f32 && ime.y <= note_box.y1 as f32,
                    "mode={mode}: restored IME y ({}) must be inside Note box ({}..{}), not Title ({}..{})",
                    ime.y,
                    note_box.y0,
                    note_box.y1,
                    title_box.y0,
                    title_box.y1
                );
                assert!(
                    ime.x > note_box.x0 as f32,
                    "mode={mode}: restored IME x ({}) must sit after typed note text inside Note box ({})",
                    ime.x,
                    note_box.x0
                );

                if mode != 2 {
                    ctx.input.text.push('z');
                    assert!(ctx.frame(&mut target, &mut app).drawn);
                }
                assert_eq!(app.inspector.task_drafts.title, "BASEa");
                assert_eq!(app.inspector.task_drafts.note, "bz");

                assert!(!app.handle_close_requested(false));
                let close_out = ctx.frame(&mut target, &mut app);
                assert!(close_out.close_window);
                drop(app);
                drop(second_conn);
            }

            let reopened = Storage::open(&db_path).expect("reopen storage");
            let saved = reopened.get_task(task_id).unwrap().unwrap();
            assert_eq!(saved.title, "BASEa", "mode={mode}: title must stay BASEa");
            assert_eq!(
                saved.note.as_deref(),
                Some("bz"),
                "mode={mode}: note must persist bz"
            );
        }

        // Also verify clicking blank space before lock-rejected minimized close restores unfocused.
        {
            let task_id = {
                let mut init = Storage::open(&db_path).expect("init storage blur");
                init.create_task(CreateTaskInput {
                    title: "BASE".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap()
                .id
            };
            let mut app = FoveaApp::open(&db_path).expect("open app blur");
            app.storage()
                .connection()
                .busy_timeout(Duration::from_millis(0))
                .unwrap();
            let second_conn = Storage::open(&db_path).expect("second conn blur");
            let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
            let mut ctx = headless_context(Theme::light());

            app.selected_task_id = Some(task_id);
            assert!(ctx.frame(&mut target, &mut app).drawn);
            let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            second_conn
                .connection()
                .execute_batch("BEGIN IMMEDIATE;")
                .unwrap();
            app.text_edit.set_unconsumed_close_items_for_test(vec![
                CloseInputItem::Edit(TextEditEvent::Text("a".to_string())),
                CloseInputItem::LeftClick {
                    x: 4.0,
                    y: 4.0,
                    is_logical: true,
                    shift: false,
                },
            ]);
            assert!(!app.handle_close_requested(true));
            second_conn.connection().execute_batch("ROLLBACK;").unwrap();

            let restore_out = ctx.frame(&mut target, &mut app);
            assert!(
                restore_out.ime_area.is_none(),
                "clicking blank space during lock-rejected minimized close must restore unfocused (got {:?})",
                restore_out.ime_area
            );
            ctx.input.text.push('z');
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert_eq!(app.inspector.task_drafts.title, "BASEa");
            drop(app);
            drop(second_conn);
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-8 Item 2 (P2): Typing `'a'` at the end of `"Alpha Beta"` in the same frame as
    /// pressing and holding the mouse after `"Al"` (`pressed = true, down = true, released = false`)
    /// must keep both CPUI's `ctx.active` and the `ShadowField` drag anchor alive so dragging
    /// across `"pha "` on the next frame selects `"pha "`, `Key::Copy` outputs `Some("pha ")`,
    /// and releasing + typing `'z'` persists `"AlzBetaa"`.
    #[test]
    fn offscreen_round8_same_frame_type_and_drag_hold_preserves_cross_frame_selection_and_copy() {
        let theme = Theme::light();
        let pad_x = theme.spacing * 1.75 * 10.0 / 14.0;

        let mut storage = Storage::open_in_memory().expect("in-memory storage");
        let task = storage
            .create_task(CreateTaskInput {
                title: "Alpha Beta".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).expect("init app");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
        let mut ctx = headless_context(theme);

        app.selected_task_id = Some(task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
        let note_box = find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
        let mid_y = ((title_box.y0 + title_box.y1) / 2.0) as f32;
        let w_al = measure_ui_text_width(&mut target, theme, false, "Al");
        let w_alpha_sp = measure_ui_text_width(&mut target, theme, false, "Alpha ");
        let after_al = (title_box.x0 as f32 + pad_x + w_al, mid_y);
        let after_alpha_sp = (title_box.x0 as f32 + pad_x + w_alpha_sp, mid_y);

        // 1. Split-frame baseline: type `'a'`, press after `"Al"`, drag to `"Alpha "`, copy, release, type `'z'` -> `"AlzBetaa"`.
        click_bounds(&mut ctx, &mut target, &mut app, title_box);
        ctx.input.pointer = None;
        ctx.input.push_key(Key::End);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push('a');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = Some(after_al);
        ctx.input.pressed = true;
        ctx.input.released = false;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = Some(after_alpha_sp);
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.pointer = Some(after_alpha_sp);
        ctx.input.pressed = false;
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.input.push_key(Key::Copy);
        let baseline_copy = ctx.frame(&mut target, &mut app);
        assert_eq!(baseline_copy.clipboard.as_deref(), Some("pha "));
        ctx.input.pointer = None;
        ctx.input.text.push('z');
        assert!(ctx.frame(&mut target, &mut app).drawn);
        click_bounds(&mut ctx, &mut target, &mut app, note_box);
        ctx.input.pointer = None;
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().title,
            "AlzBetaa"
        );

        // 2. Same-frame reproduction (repeated twice: once copying while dragging, once after release):
        for copy_during_drag in [true, false] {
            assert!(app.update_task_title(task.id, "Alpha Beta".to_string()));
            assert!(ctx.frame(&mut target, &mut app).drawn);
            click_bounds(&mut ctx, &mut target, &mut app, title_box);
            ctx.input.pointer = None;
            ctx.input.push_key(Key::End);
            assert!(ctx.frame(&mut target, &mut app).drawn);

            // Frame 1: type `'a'` AND press mouse down after `"Al"` without releasing!
            ctx.input.text.push('a');
            ctx.input.pointer = Some(after_al);
            ctx.input.pressed = true;
            ctx.input.released = false;
            ctx.input.down = true;
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert_eq!(app.inspector.task_drafts.title, "Alpha Betaa");

            // Frame 2: drag across `"pha "` while keeping mouse held down!
            ctx.input.pointer = Some(after_alpha_sp);
            ctx.input.pressed = false;
            ctx.input.released = false;
            ctx.input.down = true;
            if copy_during_drag {
                ctx.input.push_key(Key::Copy);
            }
            let drag_out = ctx.frame(&mut target, &mut app);
            if copy_during_drag {
                assert_eq!(
                    drag_out.clipboard.as_deref(),
                    Some("pha "),
                    "Key::Copy during cross-frame drag after same-frame type+press must copy \"pha \""
                );
            }

            // Frame 3: release mouse button (and verify Key::Copy on released selection).
            ctx.input.pointer = Some(after_alpha_sp);
            ctx.input.pressed = false;
            ctx.input.released = true;
            ctx.input.down = false;
            let _ = ctx.frame(&mut target, &mut app);
            ctx.input.pointer = None;

            ctx.input.push_key(Key::Copy);
            let copy_after_release = ctx.frame(&mut target, &mut app);
            assert_eq!(
                copy_after_release.clipboard.as_deref(),
                Some("pha "),
                "copy_during_drag={copy_during_drag}: Key::Copy after releasing drag must copy \"pha \""
            );

            // Frame 4: type `'z'` -> must replace `"pha "` producing `"AlzBetaa"`!
            ctx.input.text.push('z');
            assert!(ctx.frame(&mut target, &mut app).drawn);
            assert_eq!(
                app.inspector.task_drafts.title, "AlzBetaa",
                "copy_during_drag={copy_during_drag}: typing 'z' must replace dragged selection \"pha \""
            );

            // Blur to commit and verify SQLite persistence.
            click_bounds(&mut ctx, &mut target, &mut app, note_box);
            ctx.input.pointer = None;
            assert_eq!(
                app.storage().get_task(task.id).unwrap().unwrap().title,
                "AlzBetaa"
            );
        }
    }

    /// Round-9 Items 1 & 4 (P2):
    /// 1. When a SQLite write lock blocks a minimized close that replayed `'a' -> click Note -> 'b'`,
    ///    unlocking and directly retrying minimized close (without restoring) must persist exact
    ///    Title `"BASEa"` and Note `"b"` across repeated runs (never `"bb"`).
    /// 2. When minimized close draining reports `drained_completely == false` (queue still has
    ///    remaining input beyond safety cap), `handle_close_requested(true)` must flush the
    ///    drained prefix yet return `false` (refusing exit) until a subsequent drain finishes.
    #[test]
    fn offscreen_round9_minimized_retry_close_and_incomplete_drain_refusal() {
        let dir = std::env::temp_dir().join(format!("fovea-r9-min-close-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        // 1. Direct minimized retry close after SQLite write lock release (repeated 5x).
        for run in 0..5 {
            let task_id = {
                let mut init = Storage::open(&db_path).expect("init storage");
                init.create_task(CreateTaskInput {
                    title: "BASE".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap()
                .id
            };
            {
                let mut app = FoveaApp::open(&db_path).expect("open app");
                app.storage()
                    .connection()
                    .busy_timeout(Duration::from_millis(0))
                    .unwrap();
                let second_conn = Storage::open(&db_path).expect("second conn");
                let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
                let mut ctx = headless_context(Theme::light());

                app.selected_task_id = Some(task_id);
                assert!(ctx.frame(&mut target, &mut app).drawn);
                let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
                let note_box =
                    find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
                let note_center = (
                    ((note_box.x0 + note_box.x1) / 2.0) as f32,
                    ((note_box.y0 + note_box.y1) / 2.0) as f32,
                );

                click_bounds(&mut ctx, &mut target, &mut app, title_box);
                ctx.input.pointer = None;
                ctx.input.push_key(Key::End);
                assert!(ctx.frame(&mut target, &mut app).drawn);

                second_conn
                    .connection()
                    .execute_batch("BEGIN IMMEDIATE;")
                    .unwrap();
                app.text_edit.set_unconsumed_close_items_for_test(vec![
                    CloseInputItem::Edit(TextEditEvent::Text("a".to_string())),
                    CloseInputItem::LeftClick {
                        x: note_center.0,
                        y: note_center.1,
                        is_logical: true,
                        shift: false,
                    },
                    CloseInputItem::Edit(TextEditEvent::Text("b".to_string())),
                ]);
                assert!(
                    !app.handle_close_requested(true),
                    "run={run}: write lock must refuse 1st minimized close"
                );
                assert_eq!(app.inspector.task_drafts.title, "BASEa");
                assert_eq!(app.inspector.task_drafts.note, "b");

                // Unlock and retry minimized close directly without restoring!
                second_conn.connection().execute_batch("ROLLBACK;").unwrap();
                assert!(
                    app.handle_close_requested(true),
                    "run={run}: direct minimized retry close must succeed after unlock"
                );
                drop(app);
                drop(second_conn);
            }

            let reopened = Storage::open(&db_path).expect("reopen storage");
            let saved = reopened.get_task(task_id).unwrap().unwrap();
            assert_eq!(saved.title, "BASEa", "run={run}: title must stay BASEa");
            assert_eq!(
                saved.note.as_deref(),
                Some("b"),
                "run={run}: note must persist single b (never bb)"
            );
        }

        // 2. Incomplete drain refusal: 1st minimized close drains 100 `'a'`s with
        //    `drained_completely == false` -> flushes 100 `'a'`s yet returns `false`; 2nd close
        //    drains the remaining 50 `'a'`s with `drained_completely == true` -> returns `true`
        //    and persists all 150 `'a'`s!
        {
            let task_id = {
                let mut init = Storage::open(&db_path).expect("init storage backlog");
                init.create_task(CreateTaskInput {
                    title: "BASE".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap()
                .id
            };
            {
                let mut app = FoveaApp::open(&db_path).expect("open app backlog");
                let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
                let mut ctx = headless_context(Theme::light());

                app.selected_task_id = Some(task_id);
                assert!(ctx.frame(&mut target, &mut app).drawn);
                let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
                click_bounds(&mut ctx, &mut target, &mut app, title_box);
                ctx.input.pointer = None;
                ctx.input.push_key(Key::End);
                assert!(ctx.frame(&mut target, &mut app).drawn);

                let first_chunk: Vec<CloseInputItem> = (0..100)
                    .map(|_| CloseInputItem::Edit(TextEditEvent::Text("a".to_string())))
                    .collect();
                app.text_edit
                    .set_incomplete_unconsumed_close_items_for_test(first_chunk);
                assert!(
                    !app.handle_close_requested(true),
                    "incomplete drain must refuse exit without prematurely flushing partial drafts"
                );
                assert_eq!(
                    app.inspector.task_drafts.title,
                    format!("BASE{}", "a".repeat(100)),
                    "drained prefix must remain intact in the live draft"
                );
                assert_eq!(
                    app.storage().get_task(task_id).unwrap().unwrap().title,
                    "BASE",
                    "incomplete drain must not flush partial drafts to SQLite prematurely"
                );

                let second_chunk: Vec<CloseInputItem> = (0..50)
                    .map(|_| CloseInputItem::Edit(TextEditEvent::Text("a".to_string())))
                    .collect();
                app.text_edit
                    .set_unconsumed_close_items_for_test(second_chunk);
                assert!(
                    app.handle_close_requested(true),
                    "follow-up complete drain must approve exit"
                );
                drop(app);
            }

            let reopened = Storage::open(&db_path).expect("reopen storage backlog");
            let saved = reopened.get_task(task_id).unwrap().unwrap();
            assert_eq!(saved.title, format!("BASE{}", "a".repeat(150)));
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-10 Items 1 & 2 (P2):
    /// 1. After a SQLite write lock rejects a minimized close that replayed `'a' -> click Note -> 'b'`,
    ///    unlocking and immediately typing `'a'`, `'b'`, or `'z'` on the **very first restore frame**
    ///    (both when CPUI buffered `"ab"+click` and when Win32 `PeekMessageW` already emptied
    ///    CPUI's buffer) must persist Title `"BASEa"` and Note `"ba"` / `"bb"` / `"bz"` (never
    ///    swallowing the same-letter `'a'`).
    /// 2. When a minimized close drain returns `drained_completely == false` while a due-date draft
    ///    is partially typed (`"2028-01-0"`), `handle_close_requested(true)` must NOT prematurely
    ///    call `flush_pending_edits()` (which would fail schedule validation and roll `due_text`
    ///    back to `""`/`NULL`); delivering the trailing `'8'` on the subsequent complete drain
    ///    must persist `due_at == Some("2028-01-08T23:59")`.
    #[test]
    fn offscreen_round10_restore_same_char_and_incomplete_due_date_regression() {
        let dir = std::env::temp_dir().join(format!("fovea-r10-regression-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        // --- Item 1: Restore first frame typing 'a', 'b', 'z' across both CPUI buffer shapes ---
        for buffered_in_cpui in [false, true] {
            for typed_ch in ['a', 'b', 'z'] {
                let task_id = {
                    let mut init = Storage::open(&db_path).expect("init storage");
                    init.create_task(CreateTaskInput {
                        title: "BASE".to_string(),
                        ..CreateTaskInput::default()
                    })
                    .unwrap()
                    .id
                };
                {
                    let mut app = FoveaApp::open(&db_path).expect("open app");
                    app.storage()
                        .connection()
                        .busy_timeout(Duration::from_millis(0))
                        .unwrap();
                    let second_conn = Storage::open(&db_path).expect("second conn");
                    let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
                    let mut ctx = headless_context(Theme::light());

                    app.selected_task_id = Some(task_id);
                    assert!(ctx.frame(&mut target, &mut app).drawn);
                    let title_box =
                        find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
                    let note_box =
                        find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
                    let note_center = (
                        ((note_box.x0 + note_box.x1) / 2.0) as f32,
                        ((note_box.y0 + note_box.y1) / 2.0) as f32,
                    );

                    click_bounds(&mut ctx, &mut target, &mut app, title_box);
                    ctx.input.pointer = None;
                    ctx.input.push_key(Key::End);
                    assert!(ctx.frame(&mut target, &mut app).drawn);

                    // Hold SQLite write lock and replay `'a' -> click Note -> 'b'` on minimized close.
                    second_conn
                        .connection()
                        .execute_batch("BEGIN IMMEDIATE;")
                        .unwrap();
                    app.text_edit.set_unconsumed_close_items_for_test(vec![
                        CloseInputItem::Edit(TextEditEvent::Text("a".to_string())),
                        CloseInputItem::LeftClick {
                            x: note_center.0,
                            y: note_center.1,
                            is_logical: true,
                            shift: false,
                        },
                        CloseInputItem::Edit(TextEditEvent::Text("b".to_string())),
                    ]);
                    assert!(!app.handle_close_requested(true));
                    assert_eq!(app.inspector.task_drafts.title, "BASEa");
                    assert_eq!(app.inspector.task_drafts.note, "b");

                    // Unlock and immediately type `typed_ch` on the very first restore frame!
                    second_conn.connection().execute_batch("ROLLBACK;").unwrap();
                    if buffered_in_cpui {
                        ctx.input.text.push_str("ab");
                        ctx.input.text.push(typed_ch);
                        ctx.input.pointer = Some(note_center);
                        ctx.input.pressed = true;
                        ctx.input.released = true;
                        ctx.input.down = false;
                        assert!(ctx.frame(&mut target, &mut app).drawn);
                        ctx.input.pointer = None;
                    } else {
                        ctx.input.text.push(typed_ch);
                        assert!(ctx.frame(&mut target, &mut app).drawn);
                    }

                    let expected_note = format!("b{typed_ch}");
                    assert_eq!(
                        app.inspector.task_drafts.title, "BASEa",
                        "buffered={buffered_in_cpui}, ch={typed_ch}: title must stay BASEa"
                    );
                    assert_eq!(
                        app.inspector.task_drafts.note, expected_note,
                        "buffered={buffered_in_cpui}, ch={typed_ch}: restore first-frame char must never be swallowed"
                    );

                    assert!(!app.handle_close_requested(false));
                    let close_out = ctx.frame(&mut target, &mut app);
                    assert!(close_out.close_window);
                    drop(app);
                    drop(second_conn);
                }

                let reopened = Storage::open(&db_path).expect("reopen storage");
                let saved = reopened.get_task(task_id).unwrap().unwrap();
                assert_eq!(saved.title, "BASEa");
                assert_eq!(
                    saved.note.as_deref(),
                    Some(format!("b{typed_ch}").as_str()),
                    "buffered={buffered_in_cpui}, ch={typed_ch}: SQLite must persist exact note"
                );
            }
        }

        // --- Item 2: Incomplete drain on half-typed due date `"2028-01-0"` must NOT roll back ---
        {
            let task_id = {
                let mut init = Storage::open(&db_path).expect("init storage due");
                init.create_task(CreateTaskInput {
                    title: "Schedule Task".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap()
                .id
            };
            {
                let mut app = FoveaApp::open(&db_path).expect("open app due");
                let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
                let mut ctx = headless_context(Theme::light());

                app.selected_task_id = Some(task_id);
                assert!(ctx.frame(&mut target, &mut app).drawn);
                let due_box = find_node_bounds(&ctx, Role::TextInput, "检查器截止日期").unwrap();
                click_bounds(&mut ctx, &mut target, &mut app, due_box);
                ctx.input.pointer = None;
                ctx.input.text.push_str("2028-01-0");
                assert!(ctx.frame(&mut target, &mut app).drawn);
                assert_eq!(app.inspector.task_drafts.due_text, "2028-01-0");

                // 1st minimized close stops incomplete (`drained_completely == false`) before `'8'`.
                app.text_edit
                    .set_incomplete_unconsumed_close_items_for_test(Vec::new());
                assert!(
                    !app.handle_close_requested(true),
                    "incomplete drain must refuse minimized close"
                );
                assert_eq!(
                    app.inspector.task_drafts.due_text, "2028-01-0",
                    "incomplete drain must NOT flush and roll back partial due_text to empty/NULL"
                );

                // 2nd minimized close drains the trailing `'8'` completely -> persists 2028-01-08T23:59!
                app.text_edit
                    .set_unconsumed_close_items_for_test(vec![CloseInputItem::Edit(
                        TextEditEvent::Text("8".to_string()),
                    )]);
                assert!(
                    app.handle_close_requested(true),
                    "complete drain after trailing '8' must flush and approve close"
                );
                drop(app);
            }

            let reopened = Storage::open(&db_path).expect("reopen storage due");
            let saved = reopened.get_task(task_id).unwrap().unwrap();
            assert_eq!(
                saved.due_at.as_ref().map(|d| d.as_str()),
                Some("2028-01-08T23:59"),
                "due_at must persist 2028-01-08T23:59 without NULL rollback"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    /// Round-11 Item 1 (P2): After a SQLite write lock rejects a minimized close that replayed
    /// `'a' -> click Note -> 'b'` from Title `"BASE"`, restoring the window when CPUI's unrendered
    /// `view.ctx.input` still carries a stale `pressed = true` (with empty `input.text` or buffered
    /// `"ab"`, and stale pointer over blank space, Title, or Note's left edge index `0`) must NOT
    /// cancel `pending_restore_focus` or reset Note's caret to `0`. Subsequent `'z'` typing and
    /// closing must persist Title `"BASEa"` and Note `"bz"` (never `"b"` or `"zb"`).
    #[test]
    fn offscreen_round11_stale_restore_mouse_press_preserves_focus_and_note_caret() {
        let dir = std::env::temp_dir().join(format!("fovea-r11-stale-press-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create temp dir");
        let db_path = dir.join("fovea.db");

        // Mode 0: stale `pressed = true` with `input.text == ""` and pointer over blank space
        //         (mirrors Scenario 1A where focus was dropped -> missed 'z' -> "BASEa / b").
        // Mode 1: stale `pressed = true` with `input.text == ""` and pointer over Note's left edge
        //         (mirrors Scenario 1B where Note caret reset to 0 -> "BASEa / zb").
        // Mode 2: stale `pressed = true` with `input.text == ""` and pointer over Title
        //         (verifies non-target Title cannot steal focus via stale press).
        // Mode 3: stale `pressed = true` with buffered `input.text == "ab"` and pointer over Note's
        //         left edge (verifies prefix strip + stale press ignore both keep caret at 1).
        for mode in 0..4u8 {
            let task_id = {
                let mut init = Storage::open(&db_path).expect("init storage");
                init.create_task(CreateTaskInput {
                    title: "BASE".to_string(),
                    ..CreateTaskInput::default()
                })
                .unwrap()
                .id
            };
            {
                let mut app = FoveaApp::open(&db_path).expect("open app");
                app.storage()
                    .connection()
                    .busy_timeout(Duration::from_millis(0))
                    .unwrap();
                let second_conn = Storage::open(&db_path).expect("second conn");
                let mut target = Offscreen::new(1120.0, 740.0, 1.0).expect("offscreen");
                let mut ctx = headless_context(Theme::light());

                app.selected_task_id = Some(task_id);
                assert!(ctx.frame(&mut target, &mut app).drawn);
                let title_box = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题").unwrap();
                let note_box =
                    find_node_bounds(&ctx, Role::MultilineTextInput, "检查器任务备注").unwrap();
                let title_center = (
                    ((title_box.x0 + title_box.x1) / 2.0) as f32,
                    ((title_box.y0 + title_box.y1) / 2.0) as f32,
                );
                let note_center = (
                    ((note_box.x0 + note_box.x1) / 2.0) as f32,
                    ((note_box.y0 + note_box.y1) / 2.0) as f32,
                );
                let note_left_edge = (
                    (note_box.x0 as f32) + 2.0,
                    ((note_box.y0 + note_box.y1) / 2.0) as f32,
                );

                // Focus Title at End before minimizing.
                click_bounds(&mut ctx, &mut target, &mut app, title_box);
                ctx.input.pointer = None;
                ctx.input.push_key(Key::End);
                assert!(ctx.frame(&mut target, &mut app).drawn);

                // Hold SQLite write lock and replay `'a' -> click Note -> 'b'` on minimized close.
                second_conn
                    .connection()
                    .execute_batch("BEGIN IMMEDIATE;")
                    .unwrap();
                app.text_edit.set_unconsumed_close_items_for_test(vec![
                    CloseInputItem::Edit(TextEditEvent::Text("a".to_string())),
                    CloseInputItem::LeftClick {
                        x: note_center.0,
                        y: note_center.1,
                        is_logical: true,
                        shift: false,
                    },
                    CloseInputItem::Edit(TextEditEvent::Text("b".to_string())),
                ]);
                assert!(
                    !app.handle_close_requested(true),
                    "mode={mode}: write lock must refuse minimized close"
                );
                assert_eq!(app.inspector.task_drafts.title, "BASEa");
                assert_eq!(app.inspector.task_drafts.note, "b");

                // Unlock and restore with stale CPUI mouse press (zero new typing on restore frame).
                second_conn.connection().execute_batch("ROLLBACK;").unwrap();
                match mode {
                    0 => {
                        ctx.input.pointer = Some((4.0, 4.0));
                        ctx.input.pressed = true;
                        ctx.input.released = true;
                        ctx.input.down = false;
                    }
                    1 => {
                        ctx.input.pointer = Some(note_left_edge);
                        ctx.input.pressed = true;
                        ctx.input.released = true;
                        ctx.input.down = false;
                    }
                    2 => {
                        ctx.input.pointer = Some(title_center);
                        ctx.input.pressed = true;
                        ctx.input.released = true;
                        ctx.input.down = false;
                    }
                    _ => {
                        ctx.input.text.push_str("ab");
                        ctx.input.pointer = Some(note_left_edge);
                        ctx.input.pressed = true;
                        ctx.input.released = true;
                        ctx.input.down = false;
                    }
                }
                let restore_out = ctx.frame(&mut target, &mut app);
                ctx.input.pointer = None;
                assert!(restore_out.drawn);
                let ime = restore_out.ime_area.expect(
                    "mode={mode}: restored frame must keep Note focused despite stale input.pressed",
                );
                assert!(
                    ime.y >= note_box.y0 as f32 && ime.y <= note_box.y1 as f32,
                    "mode={mode}: restored IME y ({}) must remain inside Note ({}..{})",
                    ime.y,
                    note_box.y0,
                    note_box.y1
                );

                // Subsequent typing `'z'` after restore must append after `'b'` -> `"bz"`!
                ctx.input.text.push('z');
                assert!(ctx.frame(&mut target, &mut app).drawn);
                assert_eq!(
                    app.inspector.task_drafts.title, "BASEa",
                    "mode={mode}: title must stay BASEa"
                );
                assert_eq!(
                    app.inspector.task_drafts.note, "bz",
                    "mode={mode}: note must become bz (never b or zb)"
                );

                assert!(!app.handle_close_requested(false));
                let close_out = ctx.frame(&mut target, &mut app);
                assert!(close_out.close_window);
                drop(app);
                drop(second_conn);
            }

            let reopened = Storage::open(&db_path).expect("reopen storage");
            let saved = reopened.get_task(task_id).unwrap().unwrap();
            assert_eq!(
                saved.title, "BASEa",
                "mode={mode}: SQLite title must stay BASEa"
            );
            assert_eq!(
                saved.note.as_deref(),
                Some("bz"),
                "mode={mode}: SQLite note must persist bz"
            );
        }

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offscreen_v02_availability_filter_hides_deferred_and_sequential_blocked_then_unblocks() {
        let mut storage = Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "顺序发布项目".to_string(),
                project_type: ProjectType::Sequential,
                ..CreateProjectInput::default()
            })
            .unwrap();
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "第一步：准备环境".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let t2 = storage
            .create_task(CreateTaskInput {
                title: "第二步：执行构建".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let t3 = storage
            .create_task(CreateTaskInput {
                title: "第三步：上线验证".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let future_date = (Local::now().date_naive() + chrono::Duration::days(5))
            .format("%Y-%m-%d")
            .to_string();
        let deferred = storage
            .create_task(CreateTaskInput {
                title: "未来推迟任务".to_string(),
                defer_at: Some(fovea_core::normalize_defer_at(&future_date).unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let ready_inbox = storage
            .create_task(CreateTaskInput {
                title: "立即可做收件箱任务".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 920.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Inbox in default Remaining mode shows both ready and future-deferred task with badge.
        assert_eq!(app.view_filter(), TaskViewFilter::Remaining);
        assert_eq!(app.tasks().len(), 2);
        assert!(app.tasks().iter().any(|item| item.task.id == deferred.id));

        // 2. Open topbar `显示` popover and switch to `仅可执行` (`AvailableOnly`).
        let display_btn = find_node_bounds(&ctx, Role::Button, "显示").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, display_btn);
        let avail_btn = find_node_bounds(&ctx, Role::Button, "显示过滤：仅可执行")
            .expect("Display popover should show '显示过滤：仅可执行'");
        click_bounds(&mut ctx, &mut target, &mut app, avail_btn);
        // Close popover.
        click_bounds(&mut ctx, &mut target, &mut app, display_btn);

        assert_eq!(app.view_filter(), TaskViewFilter::AvailableOnly);
        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.id, ready_inbox.id);

        // 3. Navigate to Projects view -> Sequential project shows ONLY Task 1 under `AvailableOnly`.
        app.set_active_view(BuiltInView::Projects);
        app.select_project(proj.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.id, t1.id);
        assert!(app.tasks()[0].is_next_action);
        assert!(
            find_text_bounds(&ctx, "下一步").is_some(),
            "first sequential task must render '下一步' availability badge"
        );

        // 4. Complete Task 1 -> Task 2 immediately unblocks and appears as the new Next Action!
        let t1_circle =
            find_node_bounds(&ctx, Role::CheckBox, "完成状态：第一步：准备环境").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, t1_circle);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.id, t2.id);
        assert_eq!(app.tasks()[0].availability, TaskAvailability::Available);
        assert!(app.tasks()[0].is_next_action);

        // 5. Switch back to `剩余` -> Task 2 (`下一步`) and Task 3 (`等待前序动作`) both show.
        let display_btn = find_node_bounds(&ctx, Role::Button, "显示").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, display_btn);
        let rem_btn = find_node_bounds(&ctx, Role::Button, "显示过滤：剩余").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, rem_btn);
        click_bounds(&mut ctx, &mut target, &mut app, display_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.view_filter(), TaskViewFilter::Remaining);
        assert_eq!(app.tasks().len(), 2);
        assert_eq!(app.tasks()[0].task.id, t2.id);
        assert_eq!(app.tasks()[1].task.id, t3.id);
        assert_eq!(
            app.tasks()[1].block_reason,
            Some(BlockReason::SequentialOrder)
        );
        assert!(
            find_text_bounds(&ctx, "等待前序动作").is_some(),
            "blocked sequential sibling must display '等待前序动作' badge"
        );

        // 6. `Ctrl+Shift+H` cycles filter Remaining -> AvailableOnly -> NextOnly -> All -> Remaining.
        app.cycle_view_filter();
        assert_eq!(app.view_filter(), TaskViewFilter::AvailableOnly);
        app.cycle_view_filter();
        assert_eq!(app.view_filter(), TaskViewFilter::NextOnly);
        app.cycle_view_filter();
        assert_eq!(app.view_filter(), TaskViewFilter::All);
        assert_eq!(app.tasks().len(), 3);
        app.cycle_view_filter();
        assert_eq!(app.view_filter(), TaskViewFilter::Remaining);
    }

    #[test]
    fn offscreen_v02_project_auto_complete_triggers_on_last_task_and_disables_for_single_actions() {
        let mut storage = Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "自动收尾项目".to_string(),
                project_type: ProjectType::Parallel,
                auto_complete: false,
                ..CreateProjectInput::default()
            })
            .unwrap();
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "任务一".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let t2 = storage
            .create_task(CreateTaskInput {
                title: "任务二".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let single_proj = storage
            .create_project(CreateProjectInput {
                title: "零散杂项".to_string(),
                project_type: ProjectType::SingleActions,
                auto_complete: false,
                ..CreateProjectInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.set_active_view(BuiltInView::Projects);
        app.select_project(proj.id);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 920.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Toggle auto_complete ON in Project Inspector via `render_project_execution_card`.
        let auto_switch = find_node_bounds(&ctx, Role::Switch, "完成最后一个动作时自动完成项目")
            .expect("project execution card should expose auto_complete switch");
        click_bounds(&mut ctx, &mut target, &mut app, auto_switch);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            app.storage()
                .get_project(proj.id)
                .unwrap()
                .unwrap()
                .auto_complete,
            "auto_complete must persist as true in SQLite"
        );

        // 2. Completing Task 1 leaves Task 2 active -> project remains Active.
        let c1 = find_node_bounds(&ctx, Role::CheckBox, "完成状态：任务一").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, c1);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage().get_project(proj.id).unwrap().unwrap().status,
            ProjectStatus::Active
        );
        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.id, t2.id);

        // 3. Completing the final task (Task 2) automatically completes the project (`F-24`).
        let c2 = find_node_bounds(&ctx, Role::CheckBox, "完成状态：任务二").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, c2);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let finished_proj = app.storage().get_project(proj.id).unwrap().unwrap();
        assert_eq!(finished_proj.status, ProjectStatus::Completed);
        assert!(finished_proj.completed_at.is_some());
        assert_eq!(app.counts().active_projects, 1);

        // 4. On a `SingleActions` project, the auto_complete switch is disabled and ignores clicks.
        app.select_project(single_proj.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            find_node_value(&ctx, Role::Switch, "完成最后一个动作时自动完成项目").as_deref(),
            Some("已禁用")
        );
        let disabled_switch =
            find_node_bounds(&ctx, Role::Switch, "完成最后一个动作时自动完成项目").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, disabled_switch);
        assert!(
            !app.storage()
                .get_project(single_proj.id)
                .unwrap()
                .unwrap()
                .auto_complete,
            "disabled auto_complete switch on SingleActions project must not mutate SQLite"
        );
        let _ = t1;
    }

    #[test]
    fn offscreen_v02_fixed_repeat_config_completion_spawns_next_with_appear_animation_and_chip() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = Local::now().date_naive();
        let due_str = today.format("%Y-%m-%d").to_string();
        let task = storage
            .create_task(CreateTaskInput {
                title: "每周例会复盘".to_string(),
                due_at: Some(fovea_core::normalize_due_at(&due_str).unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.selected_task_id = Some(task.id);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 980.0, 1.0).unwrap();
        let mut now = Instant::now();
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);

        // 1. Enable Fixed Schedule repeat -> every 2 days via Inspector Repeat card.
        let fixed_btn = find_node_bounds(&ctx, Role::Button, "重复模式：固定周期")
            .expect("repeat card should expose 固定周期 mode button");
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, fixed_btn, &mut now);
        now += Duration::from_millis(16);
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);

        let plus_btn = find_node_bounds(&ctx, Role::Button, "增加重复间隔").unwrap();
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, plus_btn, &mut now);
        now += Duration::from_millis(16);
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);

        let saved_rule = app
            .storage()
            .get_task(task.id)
            .unwrap()
            .unwrap()
            .repeat_rule
            .expect("repeat_rule must persist in SQLite");
        assert_eq!(saved_rule.anchor, fovea_core::RepeatAnchor::FixedSchedule);
        assert_eq!(saved_rule.unit, fovea_core::RepeatUnit::Days);
        assert_eq!(saved_rule.interval, 2);

        // Main-stage selected task card should render the compact repeat chip (`每 2 天`).
        assert!(
            find_text_bounds(&ctx, "每 2 天").is_some(),
            "task card must display compact repeat chip '每 2 天'"
        );

        // 2. Click completion circle -> original task completes and next occurrence spawns + animates!
        let circle = find_node_bounds(&ctx, Role::CheckBox, "完成状态：每周例会复盘").unwrap();
        let _ = click_bounds_at(&mut ctx, &mut target, &mut app, circle, &mut now);

        assert_eq!(
            app.storage()
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .lifecycle_status(),
            TaskLifecycleStatus::Completed
        );
        assert_eq!(app.tasks().len(), 1);
        let spawned_id = app.tasks()[0].task.id;
        assert_ne!(
            spawned_id, task.id,
            "next occurrence must have a fresh UUID"
        );
        assert_eq!(app.selected_task_id(), Some(spawned_id));
        let expected_next_due = (today + chrono::Duration::days(2))
            .format("%Y-%m-%dT23:59")
            .to_string();
        assert_eq!(
            app.tasks()[0].task.due_at.as_ref().unwrap().as_str(),
            expected_next_due
        );

        // Verify AppearTracker registered and plays the 220ms entrance transition for the spawned task.
        assert!(
            app.appear
                .current_progress(AppearEntity::Task(spawned_id))
                .is_some(),
            "spawned next occurrence should be registered in AppearTracker"
        );
        now += Duration::from_millis(16);
        let _ = frame_at(&mut ctx, &mut target, &mut app, now);
        let tail = step_virtual_frames(&mut ctx, &mut target, &mut app, &mut now, 320);
        let settled = tail.last().expect("at least one stepped frame");
        assert!(
            !settled.repaint,
            "spawned task entrance animation should settle cleanly after 320ms"
        );
        assert!(
            app.appear
                .current_progress(AppearEntity::Task(spawned_id))
                .is_none(),
            "spawned task should leave AppearTracker once settled"
        );
    }

    #[test]
    fn offscreen_v02_after_completion_monthly_end_repeat_skip_occurrence_and_clear() {
        let mut storage = Storage::open_in_memory().unwrap();
        let task = storage
            .create_task(CreateTaskInput {
                title: "月末账单核对".to_string(),
                due_at: Some(fovea_core::normalize_due_at("2026-12-31").unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.selected_task_id = Some(task.id);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 1080.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Configure `完成后` + `月` + `月末对齐`.
        let after_btn = find_node_bounds(&ctx, Role::Button, "重复模式：完成后").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, after_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let month_btn = find_node_bounds(&ctx, Role::Button, "重复单位：月").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, month_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let month_end_sw =
            find_node_bounds(&ctx, Role::Switch, "月末对齐（每月最后一天）").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, month_end_sw);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let persisted = app
            .storage()
            .get_task(task.id)
            .unwrap()
            .unwrap()
            .repeat_rule
            .expect("monthly after-completion rule must persist");
        assert_eq!(persisted.anchor, fovea_core::RepeatAnchor::AfterCompletion);
        assert_eq!(persisted.unit, fovea_core::RepeatUnit::Months);
        assert_eq!(persisted.anchor_day, Some(31));

        // 2. Click `跳过本次` -> drops current occurrence and spawns & selects next occurrence!
        let skip_btn = find_node_bounds(&ctx, Role::Button, "跳过本次重复")
            .expect("persisted repeat rule must show '跳过本次' button");
        click_bounds(&mut ctx, &mut target, &mut app, skip_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(
            app.storage()
                .get_task(task.id)
                .unwrap()
                .unwrap()
                .lifecycle_status(),
            TaskLifecycleStatus::Dropped
        );
        assert_eq!(app.tasks().len(), 1);
        let next_id = app.tasks()[0].task.id;
        assert_ne!(next_id, task.id);
        assert_eq!(app.selected_task_id(), Some(next_id));
        assert!(
            app.appear
                .current_progress(AppearEntity::Task(next_id))
                .is_some(),
            "skipped repeating task's next occurrence must trigger AppearTracker animation"
        );

        // 3. Click `清除重复` on the newly spawned occurrence -> removes repeat_rule in SQLite.
        let clear_btn = find_node_bounds(&ctx, Role::Button, "清除重复规则").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, clear_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_task(next_id)
                .unwrap()
                .unwrap()
                .repeat_rule,
            None
        );
    }

    #[test]
    fn offscreen_v02_subtask_creation_indent_outdent_order_mode_and_visual_depth() {
        let mut storage = Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "行动组测试项目".to_string(),
                project_type: ProjectType::Parallel,
                ..CreateProjectInput::default()
            })
            .unwrap();
        let task_a = storage
            .create_task(CreateTaskInput {
                title: "父行动组 A".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let task_b = storage
            .create_task(CreateTaskInput {
                title: "兄弟任务 B".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.set_active_view(BuiltInView::Projects);
        app.select_project(proj.id);
        app.selected_task_id = Some(task_a.id);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 1180.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let parent_circle_x = find_node_bounds(&ctx, Role::CheckBox, "完成状态：父行动组 A")
            .unwrap()
            .x0;

        // 1. Click `+ 添加子动作` in Task Inspector -> creates child subtask with depth=1 & animation.
        let add_sub_btn = find_node_bounds(&ctx, Role::Button, "添加子动作")
            .expect("Subtask control bar should expose '添加子动作'");
        click_bounds(&mut ctx, &mut target, &mut app, add_sub_btn);

        let child_id = app
            .selected_task_id()
            .expect("new subtask should be selected");
        assert_ne!(child_id, task_a.id);
        assert_eq!(
            app.storage()
                .get_task(child_id)
                .unwrap()
                .unwrap()
                .parent_task_id,
            Some(task_a.id)
        );
        assert!(
            app.appear
                .current_progress(AppearEntity::Task(child_id))
                .is_some(),
            "newly added subtask should trigger AppearTracker animation"
        );
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Verify child row is visually indented to the right of parent task (`depth == 1`).
        let child_circle_x = find_node_bounds(&ctx, Role::CheckBox, "完成状态：新建子动作")
            .unwrap()
            .x0;
        assert!(
            child_circle_x >= parent_circle_x + 17.0,
            "subtask (x={child_circle_x}) must be visually indented by ~18px relative to parent (x={parent_circle_x})"
        );

        // Parent task A now shows action-group badge (`行动组 · 1 项`).
        assert!(
            find_text_bounds(&ctx, "行动组 · 1 项").is_some(),
            "parent task with incomplete subtask must display '行动组 · 1 项' badge"
        );

        // 2. Select Task B and click `缩进为子动作` -> nests Task B under Task A!
        app.selected_task_id = Some(task_b.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let indent_btn = find_node_bounds(&ctx, Role::Button, "缩进为子动作").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, indent_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_task(task_b.id)
                .unwrap()
                .unwrap()
                .parent_task_id,
            Some(task_a.id)
        );

        // 3. Select Task A and switch child order mode to `顺序子任务` -> Task B becomes blocked!
        app.selected_task_id = Some(task_a.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let seq_sub_btn = find_node_bounds(&ctx, Role::Button, "子任务顺序：顺序子任务").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, seq_sub_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_task(task_a.id)
                .unwrap()
                .unwrap()
                .order_mode,
            OrderMode::Sequential
        );
        let b_view = app
            .tasks()
            .iter()
            .find(|item| item.task.id == task_b.id)
            .unwrap();
        assert_eq!(b_view.availability, TaskAvailability::Blocked);
        assert_eq!(b_view.block_reason, Some(BlockReason::SequentialOrder));

        // 4. Select Task B and click `提升层级` -> promotes Task B back to depth 0!
        app.selected_task_id = Some(task_b.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let outdent_btn = find_node_bounds(&ctx, Role::Button, "提升层级").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, outdent_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_task(task_b.id)
                .unwrap()
                .unwrap()
                .parent_task_id,
            None
        );
        let b_promoted = app
            .tasks()
            .iter()
            .find(|item| item.task.id == task_b.id)
            .unwrap();
        assert_eq!(b_promoted.depth, 0);
        assert_eq!(b_promoted.availability, TaskAvailability::Available);
    }

    #[test]
    fn offscreen_v02_display_popover_due_soon_days_persists_and_refreshes_highlight_live() {
        let mut storage = Storage::open_in_memory().unwrap();
        let in_five_days = (Local::now().date_naive() + chrono::Duration::days(5))
            .format("%Y-%m-%d")
            .to_string();
        let task = storage
            .create_task(CreateTaskInput {
                title: "五天后截止的评审任务".to_string(),
                due_at: Some(fovea_core::normalize_due_at(&in_five_days).unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.selected_task_id = Some(task.id);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 920.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Under default 2-day window, a task due in 5 days is NOT due soon.
        assert_eq!(app.due_soon_days(), 2);
        let now_local = Local::now().naive_local();
        assert_eq!(app.tasks()[0].urgency(now_local), TaskUrgency::None);
        assert!(find_text_bounds(&ctx, "即将到期").is_none());

        // Open topbar `显示` popover and click `7 天` preset.
        let display_btn = find_node_bounds(&ctx, Role::Button, "显示").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, display_btn);
        let seven_days_btn = find_node_bounds(&ctx, Role::Button, "即将到期预设：7 天")
            .expect("Display popover should expose '即将到期预设：7 天'");
        click_bounds(&mut ctx, &mut target, &mut app, seven_days_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.due_soon_days(), 7);
        assert_eq!(app.storage().get_due_soon_days().unwrap(), 7);
        assert_eq!(app.tasks()[0].urgency(now_local), TaskUrgency::DueSoon);
        assert!(
            find_text_bounds(&ctx, "即将到期").is_some(),
            "inspector and stage must immediately highlight task as 即将到期 after changing threshold to 7 days"
        );

        // Increment custom stepper `+` -> persists 8 days in SQLite.
        let inc_btn = find_node_bounds(&ctx, Role::Button, "增加即将到期天数").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, inc_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.due_soon_days(), 8);
        assert_eq!(app.storage().get_due_soon_days().unwrap(), 8);
    }

    #[test]
    fn offscreen_v02_on_hold_badges_filter_and_zero_sqlite_io_on_idle_frames() {
        let mut storage = Storage::open_in_memory().unwrap();
        let hold_proj = storage
            .create_project(CreateProjectInput {
                title: "暂缓研发项目".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        storage
            .update_project(
                hold_proj.id,
                UpdateProjectInput {
                    status: Some(ProjectStatus::OnHold),
                    ..UpdateProjectInput::default()
                },
            )
            .unwrap();
        let proj_task = storage
            .create_task(CreateTaskInput {
                title: "项目搁置中的任务".to_string(),
                project_id: Some(hold_proj.id),
                repeat_rule: Some(
                    RepeatRule::new(
                        fovea_core::RepeatAnchor::FixedSchedule,
                        fovea_core::RepeatUnit::Weeks,
                        1,
                    )
                    .unwrap(),
                ),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let hold_tag = storage
            .create_tag(CreateTagInput {
                title: "等待外部审批".to_string(),
                status: TagStatus::OnHold,
                ..CreateTagInput::default()
            })
            .unwrap();
        let tag_task = storage
            .create_task(CreateTaskInput {
                title: "标签搁置中的收件箱任务".to_string(),
                tag_ids: vec![hold_tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.selected_task_id = Some(tag_task.id);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 920.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Inbox task blocked by OnHold tag shows `标签已搁置` badge in Remaining mode.
        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].block_reason, Some(BlockReason::TagOnHold));
        assert!(
            find_text_bounds(&ctx, "标签已搁置").is_some(),
            "task with OnHold tag must display '标签已搁置' badge"
        );

        // Switch to Projects -> OnHold project task shows `项目已搁置` badge and `每周` repeat chip.
        app.set_active_view(BuiltInView::Projects);
        app.select_project(hold_proj.id);
        app.selected_task_id = Some(proj_task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.tasks()[0].block_reason,
            Some(BlockReason::ProjectOnHold)
        );
        assert!(find_text_bounds(&ctx, "项目已搁置").is_some());
        assert!(find_text_bounds(&ctx, "每周").is_some());

        // Verify strictly zero SQLite I/O across 5 consecutive idle frames with repeat + badges + subtask cards visible.
        let io_before = app.sqlite_io_count();
        for _ in 0..5 {
            assert!(ctx.frame(&mut target, &mut app).drawn);
        }
        assert_eq!(
            app.sqlite_io_count(),
            io_before,
            "idle frames must perform strictly zero SQLite I/O"
        );

        // Switching to `AvailableOnly` hides the OnHold project's blocked task completely.
        app.set_view_filter(TaskViewFilter::AvailableOnly);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(app.tasks().is_empty());
    }

    #[test]
    fn offscreen_v02_repeat_and_auto_complete_mutations_flush_pending_drafts_and_persist_weekdays()
    {
        let mut storage = Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "草稿保护项目".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let task = storage
            .create_task(CreateTaskInput {
                title: "原始周例会".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.set_active_view(BuiltInView::Projects);
        app.select_project(proj.id);
        app.selected_task_id = Some(task.id);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 1080.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Edit task title draft without pressing Enter, then directly click Fixed Schedule -> Weekly -> Mon & Thu.
        app.inspector.task_drafts.title = "已刷新周例会".to_string();
        let fixed_btn = find_node_bounds(&ctx, Role::Button, "重复模式：固定周期").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, fixed_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Title draft must have been flushed cleanly before persisting repeat rule!
        assert_eq!(
            app.storage().get_task(task.id).unwrap().unwrap().title,
            "已刷新周例会"
        );

        let week_btn = find_node_bounds(&ctx, Role::Button, "重复单位：周").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, week_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let mon_btn = find_node_bounds(&ctx, Role::Button, "重复星期：周一").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, mon_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let thu_btn = find_node_bounds(&ctx, Role::Button, "重复星期：周四").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, thu_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let rule = app
            .storage()
            .get_task(task.id)
            .unwrap()
            .unwrap()
            .repeat_rule
            .expect("weekly repeat rule should persist");
        assert_eq!(rule.unit, fovea_core::RepeatUnit::Weeks);
        assert_eq!(
            rule.weekdays,
            vec![
                fovea_core::RepeatWeekday::Mon,
                fovea_core::RepeatWeekday::Thu
            ]
        );
        assert!(
            find_text_bounds(&ctx, "每周一、四").is_some(),
            "task card should show compact weekly weekday chip '每周一、四'"
        );

        // 2. Switch to Project Inspector, dirty the project title draft, and toggle auto_complete -> title flushes first!
        app.inspector.inspect_project_override = true;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        app.inspector.project_drafts.title = "已保存草稿项目".to_string();
        let auto_sw =
            find_node_bounds(&ctx, Role::Switch, "完成最后一个动作时自动完成项目").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, auto_sw);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let saved_proj = app.storage().get_project(proj.id).unwrap().unwrap();
        assert_eq!(saved_proj.title, "已保存草稿项目");
        assert!(saved_proj.auto_complete);
    }

    // -----------------------------------------------------------------------
    // Stage 3 full v0.2 integration tests: Forecast, Review, Global Search,
    // Due Notifications, Midnight Rollover, and Zero-SQL / Zero-Repaint Redline
    // -----------------------------------------------------------------------

    #[test]
    fn offscreen_v02_rail_and_shortcuts_switch_forecast_and_review_with_live_badges() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = Local::now().date_naive();
        let yesterday_str = (today - chrono::TimeDelta::days(1))
            .format("%Y-%m-%d")
            .to_string();
        let today_str = today.format("%Y-%m-%d").to_string();
        let next_week_str = (today + chrono::TimeDelta::days(5))
            .format("%Y-%m-%d")
            .to_string();

        // 1 overdue task + 1 due today task -> Forecast badge should be 2 (future task excluded).
        storage
            .create_task(CreateTaskInput {
                title: "昨日逾期动作".to_string(),
                due_at: Some(normalize_due_at(&yesterday_str).unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        storage
            .create_task(CreateTaskInput {
                title: "今日截止动作".to_string(),
                due_at: Some(normalize_due_at(&today_str).unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        storage
            .create_task(CreateTaskInput {
                title: "五天后远期动作".to_string(),
                due_at: Some(normalize_due_at(&next_week_str).unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // 1 due review project (last_reviewed_at 10 days ago, interval 7 days) + 1 fresh project.
        let due_proj = storage
            .create_project(CreateProjectInput {
                title: "待定期回顾项目".to_string(),
                review_interval_days: Some(7),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let ten_days_ago = UtcTimestamp::parse(
            &(Utc::now() - chrono::TimeDelta::days(10))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        )
        .unwrap();
        storage
            .mark_project_reviewed_at(due_proj.id, ten_days_ago)
            .unwrap();
        storage
            .create_project(CreateProjectInput {
                title: "刚检查过的项目".to_string(),
                review_interval_days: Some(7),
                ..CreateProjectInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        assert_eq!(app.counts().forecast_due_tasks, 2);
        assert_eq!(app.counts().due_review_projects, 1);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1280.0, 800.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Verify all 6 rail links appear in OmniFocus 4 order (vertical y ascending) with live badge values.
        let expected_order = ["收件箱", "项目", "标签", "预测", "已标注", "检查"];
        let mut prev_y = -1.0_f64;
        for label in expected_order {
            let bounds = find_node_bounds(&ctx, Role::Link, label)
                .unwrap_or_else(|| panic!("rail link '{label}' should exist"));
            assert!(
                bounds.y0 > prev_y,
                "rail link '{label}' should be ordered below previous item"
            );
            prev_y = bounds.y0;
        }
        assert_eq!(
            find_node_value(&ctx, Role::Link, "预测").as_deref(),
            Some("2")
        );
        assert_eq!(
            find_node_value(&ctx, Role::Link, "检查").as_deref(),
            Some("1")
        );

        // Ctrl+5 -> Forecast, Ctrl+6 -> Review, Alt+Left -> back to Forecast, Alt+Right -> forward to Review.
        ctx.input.shortcuts.push(Shortcut::command('5'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Forecast);

        ctx.input.shortcuts.push(Shortcut::command('6'));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Review);

        ctx.input.shortcuts.push(Shortcut::new(Key::Left).alt());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Forecast);

        ctx.input.shortcuts.push(Shortcut::new(Key::Right).alt());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Review);
    }

    #[test]
    fn offscreen_v02_forecast_view_buckets_filter_complete_repeat_and_inspector_sync() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = Local::now().date_naive();
        let yesterday = today - chrono::TimeDelta::days(1);
        let tomorrow = today + chrono::TimeDelta::days(1);
        let far_future = today + chrono::TimeDelta::days(20);

        let overdue_task = storage
            .create_task(CreateTaskInput {
                title: "逾期财务对账".to_string(),
                due_at: Some(normalize_due_at(&yesterday.format("%Y-%m-%d").to_string()).unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let repeat_today = storage
            .create_task(CreateTaskInput {
                title: "每日晨会同步".to_string(),
                due_at: Some(normalize_due_at(&today.format("%Y-%m-%d").to_string()).unwrap()),
                repeat_rule: Some(fovea_core::RepeatRule {
                    anchor: fovea_core::RepeatAnchor::FixedSchedule,
                    interval: 1,
                    unit: fovea_core::RepeatUnit::Days,
                    weekdays: Vec::new(),
                    anchor_day: None,
                }),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let _tomorrow_task = storage
            .create_task(CreateTaskInput {
                title: "明日需求评审".to_string(),
                due_at: Some(normalize_due_at(&tomorrow.format("%Y-%m-%d").to_string()).unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let _future_task = storage
            .create_task(CreateTaskInput {
                title: "下月季度总结".to_string(),
                due_at: Some(normalize_due_at(&far_future.format("%Y-%m-%d").to_string()).unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.due_scheduler.dismiss_all();
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1280.0, 840.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Click Forecast rail icon -> Forecast view opens without secondary outline.
        let forecast_rail = find_node_bounds(&ctx, Role::Link, "预测").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, forecast_rail);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Forecast);
        assert!(app.active_outline_width(1280.0).is_none());
        assert_eq!(app.forecast_model().past_summary.overdue_count, 1);
        assert_eq!(app.forecast_model().today_due_count(), 1);
        assert!(app.forecast_model().future_summary.due_count >= 1);

        // 2. Click "过去" tile -> filters strictly to PastOverdue.
        let past_tile = find_node_bounds(&ctx, Role::Button, "预测日期：过去").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, past_tile);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.forecast_model().filter,
            ForecastFilterSelection::PastOverdue
        );
        let texts = all_access_texts(&ctx);
        assert!(texts.iter().any(|t| t == "逾期财务对账"));
        assert!(!texts.iter().any(|t| t == "明日需求评审"));

        // 3. Click "今天" tile -> filters to today, select repeating task -> inspector syncs title.
        let today_tile = find_node_bounds(&ctx, Role::Button, "预测日期：今天").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, today_tile);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.forecast_model().filter,
            ForecastFilterSelection::Day(today)
        );

        let today_row = find_text_bounds(&ctx, "每日晨会同步").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, today_row);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.selected_task_id(), Some(repeat_today.id));
        assert_eq!(
            find_node_value(&ctx, Role::TextInput, "检查器任务标题").as_deref(),
            Some("每日晨会同步")
        );

        // 4. Complete the repeating task directly in Forecast -> completes original & spawns next day occurrence!
        let complete_btn =
            find_node_bounds(&ctx, Role::CheckBox, "完成状态：每日晨会同步").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, complete_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_task(repeat_today.id)
                .unwrap()
                .unwrap()
                .lifecycle_status(),
            TaskLifecycleStatus::Completed
        );
        // Reset filter to All and verify next occurrence spawned on tomorrow.
        let reset_btn = find_node_bounds(&ctx, Role::Button, "重置预测日期筛选").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, reset_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.forecast_model().filter, ForecastFilterSelection::All);
        assert!(
            app.forecast_model()
                .scheduled_tasks
                .iter()
                .any(|r| r.title == "每日晨会同步" && r.schedule_date == tomorrow),
            "completing daily repeating task in Forecast must spawn next day occurrence"
        );

        // 5. Toggle flag on overdue task & click `+ 新建当日截止` -> triggers AppearTracker animation.
        let flag_btn = find_node_bounds(&ctx, Role::Button, "切换旗标：逾期财务对账").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, flag_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            app.storage()
                .get_task(overdue_task.id)
                .unwrap()
                .unwrap()
                .flagged
        );

        let quick_due_btn = find_node_bounds(&ctx, Role::Button, "新建当日截止动作").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, quick_due_btn);
        assert!(
            app.appear.active_count() >= 1,
            "newly created Forecast due-today task must register with AppearTracker"
        );
        let new_id = app.selected_task_id().expect("new task should be selected");
        let saved_new = app.storage().get_task(new_id).unwrap().unwrap();
        assert_eq!(saved_new.due_at.as_ref().map(|d| d.date()), Some(today));
    }

    #[test]
    fn offscreen_v02_review_view_due_queue_health_warning_inline_add_and_mark_reviewed() {
        let mut storage = Storage::open_in_memory().unwrap();
        let ten_days_ago = UtcTimestamp::parse(
            &(Utc::now() - chrono::TimeDelta::days(10))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        )
        .unwrap();
        let eight_days_ago = UtcTimestamp::parse(
            &(Utc::now() - chrono::TimeDelta::days(8))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        )
        .unwrap();

        // Active due project with 0 tasks -> must show zero-next-action GTD health warning!
        let active_due = storage
            .create_project(CreateProjectInput {
                title: "季度产品发布".to_string(),
                review_interval_days: Some(7),
                ..CreateProjectInput::default()
            })
            .unwrap();
        storage
            .mark_project_reviewed_at(active_due.id, ten_days_ago.clone())
            .unwrap();

        // On-hold due project -> included in Review queue!
        let on_hold_due = storage
            .create_project(CreateProjectInput {
                title: "暂缓调研课题".to_string(),
                review_interval_days: Some(7),
                ..CreateProjectInput::default()
            })
            .unwrap();
        storage
            .update_project(
                on_hold_due.id,
                UpdateProjectInput {
                    status: Some(ProjectStatus::OnHold),
                    ..UpdateProjectInput::default()
                },
            )
            .unwrap();
        storage
            .mark_project_reviewed_at(on_hold_due.id, eight_days_ago)
            .unwrap();

        // Completed project -> MUST be excluded from Review queue!
        let completed_proj = storage
            .create_project(CreateProjectInput {
                title: "已完结旧项目".to_string(),
                review_interval_days: Some(7),
                ..CreateProjectInput::default()
            })
            .unwrap();
        storage
            .mark_project_reviewed_at(completed_proj.id, ten_days_ago)
            .unwrap();
        storage
            .update_project(
                completed_proj.id,
                UpdateProjectInput {
                    status: Some(ProjectStatus::Completed),
                    ..UpdateProjectInput::default()
                },
            )
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        assert_eq!(app.counts().due_review_projects, 2);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1280.0, 960.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Switch to Review via left icon rail.
        let review_rail = find_node_bounds(&ctx, Role::Link, "检查").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, review_rail);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Review);
        assert_eq!(app.selected_review_project_id(), Some(active_due.id));

        // Verify completed project excluded, active + on-hold due projects present, and zero-next-action warning visible.
        assert_eq!(app.review_model().projects.len(), 2);
        assert!(
            !app.review_model()
                .projects
                .iter()
                .any(|p| p.project_id == completed_proj.id),
            "completed project must never appear in Review queue"
        );
        let texts = all_access_texts(&ctx);
        assert!(texts.iter().any(|t| t == "季度产品发布"));
        assert!(texts.iter().any(|t| t == "暂缓调研课题"));
        assert!(!texts.iter().any(|t| t == "已完结旧项目"));
        assert!(
            texts
                .iter()
                .any(|t| t.contains("此活跃项目当前没有可执行的下一步行动")),
            "active project with 0 next actions must display GTD health warning; texts={texts:?}"
        );

        // 2. Inline add a next action inside the reviewed project -> AppearTracker animates & warning disappears!
        let inline_input = find_node_bounds(&ctx, Role::TextInput, "为此项目添加下一步动作")
            .expect("inline next action input should exist");
        click_bounds(&mut ctx, &mut target, &mut app, inline_input);
        ctx.input.text.push_str("起草发布清单");
        ctx.input.push_key(Key::Enter);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(
            app.appear.active_count() >= 1,
            "inline next action in Review should trigger AppearTracker animation"
        );
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let texts_after_add = all_access_texts(&ctx);
        assert!(texts_after_add.iter().any(|t| t == "起草发布清单"));
        assert!(
            !texts_after_add
                .iter()
                .any(|t| t.contains("此活跃项目当前没有可执行的下一步行动")),
            "GTD zero-next-action warning must disappear once a next action is added"
        );

        // 3. Click `✓ 标记已检查` -> marks active_due reviewed, auto-advances to on_hold_due, decrements rail badge to 1!
        let mark_btn = find_node_bounds(&ctx, Role::Button, "标记已检查").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, mark_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.selected_review_project_id(), Some(on_hold_due.id));
        assert_eq!(app.counts().due_review_projects, 1);
        assert_eq!(
            find_node_value(&ctx, Role::Link, "检查").as_deref(),
            Some("1")
        );

        // 4. Mark the second project reviewed -> queue empties, badge drops to 0, celebration state shows!
        let mark_btn_2 = find_node_bounds(&ctx, Role::Button, "标记已检查").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, mark_btn_2);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.counts().due_review_projects, 0);
        assert_eq!(app.selected_review_project_id(), None);
        let final_texts = all_access_texts(&ctx);
        assert!(
            final_texts
                .iter()
                .any(|t| t.contains("所有项目均已按期检查完毕")),
            "empty due queue must show celebration state"
        );
    }

    #[test]
    fn offscreen_v02_review_outline_mode_and_project_inspector_cadence_edit() {
        let mut storage = Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "年度知识库维护".to_string(),
                review_interval_days: Some(7),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let ten_days_ago = UtcTimestamp::parse(
            &(Utc::now() - chrono::TimeDelta::days(10))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        )
        .unwrap();
        storage
            .mark_project_reviewed_at(proj.id, ten_days_ago)
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.set_active_view(BuiltInView::Review);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1280.0, 1080.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Right-hand Project Inspector displays current review cadence and last reviewed date.
        let texts = all_access_texts(&ctx);
        assert!(
            texts.iter().any(|t| t == "检查周期（每 7 天）"),
            "project inspector must display review cadence; texts={texts:?}"
        );
        assert!(
            texts.iter().any(|t| t.starts_with("上次检查：")),
            "project inspector must display last reviewed date"
        );

        // Change review cadence to 14 days from the Project Inspector.
        let two_weeks_btn = find_node_bounds(&ctx, Role::Button, "项目检查周期：每 2 周").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, two_weeks_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.storage()
                .get_project(proj.id)
                .unwrap()
                .unwrap()
                .review_interval_days,
            Some(14)
        );
        // Since it was reviewed 10 days ago and interval is now 14 days, it is no longer due!
        assert_eq!(app.counts().due_review_projects, 0);

        // Switch Review secondary outline to `全部计划` -> project reappears for inspection.
        let all_plan_btn = find_node_bounds(&ctx, Role::Button, "检查队列模式：全部计划").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, all_plan_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(
            app.review_model().outline_mode,
            ReviewOutlineMode::AllReviewable
        );
        assert_eq!(app.selected_review_project_id(), Some(proj.id));
    }

    #[test]
    fn offscreen_v02_global_search_matches_cjk_projects_tags_tasks_and_jumps() {
        let mut storage = Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "星辰计划重构".to_string(),
                note: Some("核心架构升级与性能调优".to_string()),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let tag = storage
            .create_tag(CreateTagInput {
                title: "星辰专项".to_string(),
                ..CreateTagInput::default()
            })
            .unwrap();
        let task = storage
            .create_task(CreateTaskInput {
                title: "星辰里程碑验收".to_string(),
                project_id: Some(proj.id),
                tag_ids: vec![tag.id],
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1280.0, 840.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Trigger global search via Ctrl+Shift+F and type Chinese keyword "星辰".
        ctx.input.shortcuts.push(Shortcut::command('f').shift());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.search_scope(), SearchScope::Everywhere);

        ctx.input.text.push_str("星辰");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert_eq!(app.global_search_model().matched_projects.len(), 1);
        assert_eq!(app.global_search_model().matched_tags.len(), 1);
        assert_eq!(app.global_search_model().matched_tasks.len(), 1);

        // 2. Click matched project jump button -> navigates to Projects view and selects `proj`.
        let jump_proj_btn =
            find_node_bounds(&ctx, Role::Button, "跳转到项目：星辰计划重构").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, jump_proj_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Projects);
        assert_eq!(app.selected_project_id(), Some(proj.id));
        assert!(!app.is_searching());

        // 3. Re-enter global search and click matched tag jump button -> navigates to Tags view and selects `tag`.
        app.set_search_scope(SearchScope::Everywhere);
        app.set_search_query("星辰");
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let jump_tag_btn = find_node_bounds(&ctx, Role::Button, "跳转到标签：星辰专项").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, jump_tag_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Tags);
        assert_eq!(app.selected_tag_id(), Some(tag.id));

        // 4. Re-enter global search, select task hit (inspector binds), and jump to its owning project context!
        app.set_search_scope(SearchScope::Everywhere);
        app.set_search_query("星辰");
        assert!(ctx.frame(&mut target, &mut app).drawn);

        let task_row = find_text_bounds(&ctx, "星辰里程碑验收").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, task_row);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.selected_task_id(), Some(task.id));
        assert_eq!(
            find_node_value(&ctx, Role::TextInput, "检查器任务标题").as_deref(),
            Some("星辰里程碑验收")
        );

        let jump_ctx_btn =
            find_node_bounds(&ctx, Role::Button, "在所属项目中打开：星辰里程碑验收").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, jump_ctx_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Projects);
        assert_eq!(app.selected_project_id(), Some(proj.id));
        assert_eq!(app.selected_task_id(), Some(task.id));
    }

    #[test]
    fn offscreen_v02_search_scope_toggle_from_current_view_to_everywhere() {
        let mut storage = Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "火箭发射筹备".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        storage
            .create_task(CreateTaskInput {
                title: "检查推进器参数".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1280.0, 800.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Default scope is CurrentView for backward compatibility.
        assert_eq!(app.search_scope(), SearchScope::CurrentView);
        app.set_search_query("火箭");
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Click "搜索全部内容" button in the search header to switch to Everywhere global search.
        let expand_btn = find_node_bounds(&ctx, Role::Button, "搜索范围：全部内容").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, expand_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.search_scope(), SearchScope::Everywhere);
        assert_eq!(app.global_search_model().matched_projects.len(), 1);
        assert!(find_text_bounds(&ctx, "火箭发射筹备").is_some());
    }

    #[test]
    fn offscreen_v02_due_notification_banner_inspect_dismiss_and_no_duplicate_repoll() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = Local::now().date_naive();
        let yesterday_str = (today - chrono::TimeDelta::days(1))
            .format("%Y-%m-%d")
            .to_string();

        let proj = storage
            .create_project(CreateProjectInput {
                title: "紧急客户交付".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let overdue_task = storage
            .create_task(CreateTaskInput {
                title: "发送验收报告".to_string(),
                project_id: Some(proj.id),
                due_at: Some(normalize_due_at(&yesterday_str).unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        assert_eq!(app.active_due_toasts().len(), 1);
        assert_eq!(app.active_due_toasts()[0].task_id, overdue_task.id);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1280.0, 800.0, 1.0).unwrap();
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // 1. Banner renders at top of stage; clicking "查看动作" jumps to task's project & opens inspector!
        app.show_inspector = false;
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let inspect_btn = find_node_bounds(&ctx, Role::Button, "查看动作：发送验收报告").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, inspect_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert_eq!(app.active_view(), BuiltInView::Projects);
        assert_eq!(app.selected_project_id(), Some(proj.id));
        assert_eq!(app.selected_task_id(), Some(overdue_task.id));
        assert!(app.show_inspector());

        // 2. Clicking "× 知道了" dismisses the banner cleanly.
        let dismiss_btn = find_node_bounds(&ctx, Role::Button, "知道了：发送验收报告").unwrap();
        click_bounds(&mut ctx, &mut target, &mut app, dismiss_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(app.active_due_toasts().is_empty());
        assert!(find_node_bounds(&ctx, Role::Button, "查看动作：发送验收报告").is_none());

        // 3. Re-polling at the same deadline (even after marking dirty / 60s later) must NOT re-trigger duplicate!
        app.due_scheduler.mark_dirty();
        let outcome = app.poll_due_notifications_at(
            Instant::now() + Duration::from_secs(60),
            Local::now().naive_local(),
        );
        assert!(outcome.polled);
        assert_eq!(outcome.newly_triggered, 0);
        assert!(app.active_due_toasts().is_empty());
    }

    #[test]
    fn offscreen_v02_due_notification_throttle_and_midnight_rollover_refresh() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = Local::now().date_naive();
        let tomorrow = today + chrono::TimeDelta::days(1);

        let deferred_task = storage
            .create_task(CreateTaskInput {
                title: "次日解锁任务".to_string(),
                defer_at: Some(
                    fovea_core::normalize_defer_at(&tomorrow.format("%Y-%m-%d").to_string())
                        .unwrap(),
                ),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        let t0 = Instant::now();
        let before_midnight = today.and_hms_opt(23, 59, 0).unwrap();
        app.due_scheduler.mark_dirty();
        let init_outcome = app.poll_due_notifications_at(t0, before_midnight);
        assert!(init_outcome.polled);

        // Within 30s throttle window on same date -> O(1) skip with ZERO SQLite queries!
        let io_before = app.sqlite_io_count();
        let throttled =
            app.poll_due_notifications_at(t0 + Duration::from_secs(10), before_midnight);
        assert!(!throttled.polled);
        assert!(!throttled.date_changed);
        assert_eq!(app.sqlite_io_count(), io_before);

        // Crossing midnight (00:00 next day) -> date_changed == true & triggers full cache refresh!
        let after_midnight = tomorrow.and_hms_opt(0, 0, 5).unwrap();
        let rollover = app.poll_due_notifications_at(t0 + Duration::from_secs(15), after_midnight);
        assert!(rollover.polled);
        assert!(rollover.date_changed);
        assert!(app.sqlite_io_count() > io_before);
        assert!(app.storage().get_task(deferred_task.id).unwrap().is_some());
    }

    #[test]
    fn offscreen_v02_steady_frames_zero_repaint_and_zero_sqlite_io_across_forecast_review_search_and_inspectors()
     {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = Local::now().date_naive();
        let ten_days_ago = UtcTimestamp::parse(
            &(Utc::now() - chrono::TimeDelta::days(10))
                .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
        )
        .unwrap();

        let proj = storage
            .create_project(CreateProjectInput {
                title: "性能零开销项目".to_string(),
                review_interval_days: Some(7),
                ..CreateProjectInput::default()
            })
            .unwrap();
        storage
            .mark_project_reviewed_at(proj.id, ten_days_ago)
            .unwrap();
        let task = storage
            .create_task(CreateTaskInput {
                title: "性能零开销任务".to_string(),
                project_id: Some(proj.id),
                due_at: Some(normalize_due_at(&today.format("%Y-%m-%d").to_string()).unwrap()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1280.0, 900.0, 1.0).unwrap();

        // 1. Forecast view + task inspector: settle 2 frames, then 30 steady frames -> 0 repaint, 0 SQL.
        app.set_active_view(BuiltInView::Forecast);
        app.selected_task_id = Some(task.id);
        app.forecast_model.selected_task_id = Some(task.id);
        let _ = ctx.frame(&mut target, &mut app);
        let _ = ctx.frame(&mut target, &mut app);
        let io_forecast = app.sqlite_io_count();
        for frame_idx in 0..30 {
            let out = ctx.frame(&mut target, &mut app);
            assert!(
                !out.repaint,
                "Forecast steady frame {frame_idx} must not request repaint"
            );
            assert_eq!(
                app.sqlite_io_count(),
                io_forecast,
                "Forecast steady frame {frame_idx} must perform 0 SQLite queries"
            );
        }

        // 2. Review view + project inspector: settle 2 frames, then 30 steady frames -> 0 repaint, 0 SQL.
        app.set_active_view(BuiltInView::Review);
        app.selected_task_id = None;
        app.review_model.selected_task_id = None;
        let _ = ctx.frame(&mut target, &mut app);
        let _ = ctx.frame(&mut target, &mut app);
        let io_review_proj = app.sqlite_io_count();
        for frame_idx in 0..30 {
            let out = ctx.frame(&mut target, &mut app);
            assert!(
                !out.repaint,
                "Review (project inspector) steady frame {frame_idx} must not request repaint"
            );
            assert_eq!(
                app.sqlite_io_count(),
                io_review_proj,
                "Review (project inspector) steady frame {frame_idx} must perform 0 SQLite queries"
            );
        }

        // 3. Review view + task inspector: settle 2 frames, then 30 steady frames -> 0 repaint, 0 SQL.
        app.selected_task_id = Some(task.id);
        app.review_model.selected_task_id = Some(task.id);
        let _ = ctx.frame(&mut target, &mut app);
        let _ = ctx.frame(&mut target, &mut app);
        let io_review_task = app.sqlite_io_count();
        for frame_idx in 0..30 {
            let out = ctx.frame(&mut target, &mut app);
            assert!(
                !out.repaint,
                "Review (task inspector) steady frame {frame_idx} must not request repaint"
            );
            assert_eq!(
                app.sqlite_io_count(),
                io_review_task,
                "Review (task inspector) steady frame {frame_idx} must perform 0 SQLite queries"
            );
        }

        // 4. Global Search (`Everywhere`) + task inspector: settle 2 frames, then 30 steady frames -> 0 repaint, 0 SQL.
        app.set_search_scope(SearchScope::Everywhere);
        app.set_search_query("性能");
        app.selected_task_id = Some(task.id);
        let _ = ctx.frame(&mut target, &mut app);
        let _ = ctx.frame(&mut target, &mut app);
        let io_search = app.sqlite_io_count();
        for frame_idx in 0..30 {
            let out = ctx.frame(&mut target, &mut app);
            assert!(
                !out.repaint,
                "Global Search steady frame {frame_idx} must not request repaint"
            );
            assert_eq!(
                app.sqlite_io_count(),
                io_search,
                "Global Search steady frame {frame_idx} must perform 0 SQLite queries"
            );
        }
    }

    // =========================================================================
    // v0.2 Review Fixes End-to-End `cpui::Offscreen` Regression Test Suite
    // =========================================================================

    #[test]
    fn offscreen_e2e_intraday_defer_unlock_and_midnight_rollover_auto_refresh_without_f5() {
        let mut storage = Storage::open_in_memory().unwrap();
        let base_date = Local::now().date_naive();
        let t0_local = base_date.and_hms_opt(12, 44, 50).unwrap();
        let t0_utc = local_naive_to_utc(t0_local, None);
        let t1_utc = t0_utc + TimeDelta::seconds(15); // 12:45:05 (> 12:45:00)
        let tomorrow_local = base_date.succ_opt().unwrap().and_hms_opt(0, 0, 5).unwrap();
        let tomorrow_utc = local_naive_to_utc(tomorrow_local, Some((t0_local, t0_utc)));

        let intraday_defer = FloatingLocalDateTime::from_date_and_time(base_date, 12, 45).unwrap();
        let tomorrow_defer =
            FloatingLocalDateTime::from_date_and_time(base_date.succ_opt().unwrap(), 0, 0).unwrap();

        let t_intraday = storage
            .create_task(CreateTaskInput {
                title: "日内到点解锁动作".to_string(),
                defer_at: Some(intraday_defer),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let t_tomorrow = storage
            .create_task(CreateTaskInput {
                title: "跨午夜解锁动作".to_string(),
                defer_at: Some(tomorrow_defer),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.set_test_clock(Some(t0_utc));
        app.set_view_filter(TaskViewFilter::AvailableOnly);
        app.reload_all_at_recording_error(t0_local, t0_utc);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).unwrap();
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.tasks().len(),
            0,
            "before 12:45:00, intra-day deferred task must be hidden in AvailableOnly"
        );
        assert!(
            app.next_temporal_boundary_at().is_some(),
            "next temporal boundary must be armed for 12:45:00"
        );

        // Advance clock past 12:45:00 without pressing F5 -> next normal frame auto-refreshes!
        app.set_test_clock(Some(t1_utc));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.tasks().len(),
            1,
            "crossing 12:45:00 must auto-refresh AvailableOnly list without F5"
        );
        assert_eq!(app.tasks()[0].task.id, t_intraday.id);

        // Advance clock across local midnight without pressing F5 -> tomorrow's task enters!
        app.set_test_clock(Some(tomorrow_utc));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.tasks().len(),
            2,
            "crossing local midnight must auto-refresh tomorrow's deferred task without F5"
        );
        let ids: HashSet<Uuid> = app.tasks().iter().map(|t| t.task.id).collect();
        assert!(ids.contains(&t_intraday.id));
        assert!(ids.contains(&t_tomorrow.id));
    }

    #[test]
    fn offscreen_e2e_current_view_search_is_strictly_scoped_and_supports_multi_token() {
        let mut storage = Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "交付项目".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let inbox_task = storage
            .create_task(CreateTaskInput {
                title: "收件箱验收确认".to_string(),
                note: Some("核对尾款付款进度".to_string()),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let proj_task = storage
            .create_task(CreateTaskInput {
                title: "项目验收签收".to_string(),
                note: Some("确认客户付款单号".to_string()),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        assert_eq!(app.active_view(), BuiltInView::Inbox);
        assert_eq!(app.search_scope(), SearchScope::CurrentView);

        // Single token in Inbox CurrentView -> strictly Inbox only!
        app.set_search_query("验收");
        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.id, inbox_task.id);

        // Multi-token spanning title + note in Inbox CurrentView -> strictly Inbox only!
        app.set_search_query("验收 付款");
        assert_eq!(app.tasks().len(), 1);
        assert_eq!(app.tasks()[0].task.id, inbox_task.id);

        // Switch to Everywhere -> returns both Inbox and Project tasks!
        app.set_search_scope(SearchScope::Everywhere);
        assert_eq!(app.tasks().len(), 2);
        let ids: HashSet<Uuid> = app.tasks().iter().map(|t| t.task.id).collect();
        assert!(ids.contains(&inbox_task.id));
        assert!(ids.contains(&proj_task.id));
    }

    #[test]
    fn offscreen_e2e_indent_under_remaining_skips_completed_middle_sibling() {
        let mut storage = Storage::open_in_memory().unwrap();
        let jia = storage
            .create_task(CreateTaskInput {
                title: "甲".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let yi = storage
            .create_task(CreateTaskInput {
                title: "乙".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let bing = storage
            .create_task(CreateTaskInput {
                title: "丙".to_string(),
                ..CreateTaskInput::default()
            })
            .unwrap();
        storage
            .set_task_status(yi.id, TaskLifecycleStatus::Completed)
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        assert_eq!(app.view_filter(), TaskViewFilter::Remaining);
        assert_eq!(app.tasks().len(), 2);

        assert!(app.indent_task(bing.id));
        let refreshed_bing = app.storage().get_task(bing.id).unwrap().unwrap();
        assert_eq!(
            refreshed_bing.parent_task_id,
            Some(jia.id),
            "indent under Remaining must nest 丙 beneath visible 甲 instead of hidden completed 乙"
        );
        assert_eq!(app.tasks().len(), 2);
        let ids: Vec<Uuid> = app.tasks().iter().map(|t| t.task.id).collect();
        assert_eq!(ids, vec![jia.id, bing.id]);
    }

    #[test]
    fn offscreen_e2e_topbar_display_popover_supports_four_level_filter_including_next_only() {
        let mut storage = Storage::open_in_memory().unwrap();
        let proj = storage
            .create_project(CreateProjectInput {
                title: "并行四档项目".to_string(),
                project_type: ProjectType::Parallel,
                ..CreateProjectInput::default()
            })
            .unwrap();
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "可执行甲".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let t2 = storage
            .create_task(CreateTaskInput {
                title: "可执行乙".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let future_defer = FloatingLocalDateTime::from_date_and_time(
            Local::now().date_naive() + TimeDelta::days(5),
            0,
            0,
        )
        .unwrap();
        let _t3 = storage
            .create_task(CreateTaskInput {
                title: "推迟丙".to_string(),
                project_id: Some(proj.id),
                defer_at: Some(future_defer),
                ..CreateTaskInput::default()
            })
            .unwrap();
        let t4 = storage
            .create_task(CreateTaskInput {
                title: "已完成丁".to_string(),
                project_id: Some(proj.id),
                ..CreateTaskInput::default()
            })
            .unwrap();
        storage
            .set_task_status(t4.id, TaskLifecycleStatus::Completed)
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.set_active_view(BuiltInView::Projects);
        app.select_project(proj.id);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).unwrap();
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.tasks().len(), 3); // Remaining: t1, t2, t3

        // Open topbar `显示` popover and click `仅下一步`
        let display_btn = find_node_bounds(&ctx, Role::Button, "显示").expect("显示 button");
        click_bounds(&mut ctx, &mut target, &mut app, display_btn);
        let _ = ctx.frame(&mut target, &mut app);

        let next_only_btn = find_node_bounds(&ctx, Role::Button, "显示过滤：仅下一步")
            .expect("显示过滤：仅下一步 button");
        click_bounds(&mut ctx, &mut target, &mut app, next_only_btn);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.view_filter(), TaskViewFilter::NextOnly);
        assert_eq!(
            app.tasks().len(),
            1,
            "Parallel project under NextOnly must show only the first executable action"
        );
        assert_eq!(app.tasks()[0].task.id, t1.id);

        // Click `仅可执行` -> shows t1 & t2
        let avail_btn = find_node_bounds(&ctx, Role::Button, "显示过滤：仅可执行")
            .expect("显示过滤：仅可执行 button");
        click_bounds(&mut ctx, &mut target, &mut app, avail_btn);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.view_filter(), TaskViewFilter::AvailableOnly);
        assert_eq!(app.tasks().len(), 2);
        assert_eq!(app.tasks()[0].task.id, t1.id);
        assert_eq!(app.tasks()[1].task.id, t2.id);

        // Click `全部` -> shows all 4 tasks
        let all_btn =
            find_node_bounds(&ctx, Role::Button, "显示过滤：全部").expect("显示过滤：全部 button");
        click_bounds(&mut ctx, &mut target, &mut app, all_btn);
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.view_filter(), TaskViewFilter::All);
        assert_eq!(app.tasks().len(), 4);
    }

    #[test]
    fn offscreen_e2e_inspector_repeat_interval_edit_preserves_anchor_day_across_february() {
        let mut storage = Storage::open_in_memory().unwrap();
        let jan30 = FloatingLocalDateTime::parse_datetime("2026-01-30T23:59").unwrap();
        let rule = RepeatRule {
            anchor: fovea_core::RepeatAnchor::FixedSchedule,
            unit: fovea_core::RepeatUnit::Months,
            interval: 1,
            weekdays: Vec::new(),
            anchor_day: None,
        };
        let t1 = storage
            .create_task(CreateTaskInput {
                title: "月末账单".to_string(),
                due_at: Some(jan30),
                repeat_rule: Some(rule),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // Complete Jan 30 -> spawns Feb 28 with anchor_day = Some(30).
        let jan_now = NaiveDate::from_ymd_opt(2026, 1, 30)
            .unwrap()
            .and_hms_opt(10, 0, 0)
            .unwrap();
        let res1 = storage
            .set_task_status_at(t1.id, TaskLifecycleStatus::Completed, jan_now)
            .unwrap();
        let feb_task = res1.spawned_next_task.expect("Feb occurrence spawned").task;
        assert_eq!(
            feb_task.due_at.as_ref().unwrap().as_str(),
            "2026-02-28T23:59"
        );
        assert_eq!(feb_task.repeat_rule.as_ref().unwrap().anchor_day, Some(30));

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.set_test_clock(Some(local_naive_to_utc(
            NaiveDate::from_ymd_opt(2026, 2, 28)
                .unwrap()
                .and_hms_opt(10, 0, 0)
                .unwrap(),
            None,
        )));
        app.selected_task_id = Some(feb_task.id);

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1280.0, 960.0, 1.0).unwrap();
        let _ = ctx.frame(&mut target, &mut app);
        let _ = ctx.frame(&mut target, &mut app);

        // Increment repeat interval from 1 to 2 via Inspector repeat card stepper (`增加重复间隔`).
        let plus_btn = find_node_bounds(&ctx, Role::Button, "增加重复间隔")
            .expect("repeat interval + stepper button in inspector");
        click_bounds(&mut ctx, &mut target, &mut app, plus_btn);
        let _ = ctx.frame(&mut target, &mut app);

        let updated_feb = app.storage().get_task(feb_task.id).unwrap().unwrap();
        let updated_rule = updated_feb.repeat_rule.as_ref().unwrap();
        assert_eq!(updated_rule.interval, 2);
        assert_eq!(
            updated_rule.anchor_day,
            Some(30),
            "editing interval in Inspector must preserve anchor_day = Some(30)"
        );

        // Complete Feb 28 -> next occurrence must land on April 30 (NOT April 28)!
        assert!(app.set_task_status(feb_task.id, TaskLifecycleStatus::Completed));
        let apr_task = app
            .tasks()
            .iter()
            .find(|v| v.task.title == "月末账单" && v.task.id != feb_task.id)
            .expect("April occurrence spawned");
        assert_eq!(
            apr_task.task.due_at.as_ref().unwrap().as_str(),
            "2026-04-30T23:59",
            "Feb 28 + 2 months with preserved anchor_day=30 must produce 2026-04-30"
        );
    }

    #[test]
    fn offscreen_e2e_due_banner_snooze_rewakes_clear_due_dismisses_and_inspect_relaxes_filter() {
        let mut storage = Storage::open_in_memory().unwrap();
        let base_date = Local::now().date_naive();
        let t0_local = base_date.and_hms_opt(10, 0, 0).unwrap();
        let t0_utc = local_naive_to_utc(t0_local, None);
        let past_due = FloatingLocalDateTime::from_date_and_time(base_date, 9, 0).unwrap();

        let t_snooze = storage
            .create_task(CreateTaskInput {
                title: "稍后提醒测试任务".to_string(),
                due_at: Some(past_due.clone()),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.set_test_clock(Some(t0_utc));
        let t0_mono = Instant::now();
        app.due_scheduler.mark_dirty();
        let _ = app.poll_due_notifications_at(t0_mono, t0_local);
        assert_eq!(app.active_due_toasts().len(), 1);
        assert_eq!(app.active_due_toasts()[0].task_id, t_snooze.id);

        // 1. Snooze -> banner hides immediately, then re-surfaces after 16 minutes!
        app.handle_notification_action(NotificationUiAction::Snooze(t_snooze.id), t0_local);
        assert!(app.active_due_toasts().is_empty());

        let t_16m_local = t0_local + TimeDelta::minutes(16);
        let t_16m_mono = t0_mono + Duration::from_secs(16 * 60);
        let outcome = app.poll_due_notifications_at(t_16m_mono, t_16m_local);
        assert!(outcome.polled);
        assert_eq!(
            app.active_due_toasts().len(),
            1,
            "snoozed due banner must re-surface after 15-minute snooze expires"
        );
        assert_eq!(app.active_due_toasts()[0].task_id, t_snooze.id);

        // 2. Clearing due_at in Inspector immediately removes the stale overdue banner!
        assert!(app.set_task_due_at(t_snooze.id, None));
        assert!(
            app.active_due_toasts().is_empty(),
            "clearing due_at must immediately dismiss the stale overdue banner"
        );

        // 3. Clicking `查看动作` on an overdue task blocked by a future defer_at auto-relaxes
        //    filter from AvailableOnly -> Remaining, jumps to its project, and selects it!
        let proj = app
            .storage_mut()
            .create_project(CreateProjectInput {
                title: "受阻逾期项目".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        let future_defer =
            FloatingLocalDateTime::from_date_and_time(base_date + TimeDelta::days(3), 0, 0)
                .unwrap();
        let blocked_overdue = app
            .storage_mut()
            .create_task(CreateTaskInput {
                title: "推迟中已逾期任务".to_string(),
                project_id: Some(proj.id),
                defer_at: Some(future_defer),
                due_at: Some(past_due),
                ..CreateTaskInput::default()
            })
            .unwrap();

        app.set_active_view(BuiltInView::Inbox);
        app.set_view_filter(TaskViewFilter::AvailableOnly);
        app.due_scheduler.mark_dirty();
        let _ = app.poll_due_notifications_at(t_16m_mono + Duration::from_secs(40), t_16m_local);
        assert_eq!(app.active_due_toasts().len(), 1);
        assert_eq!(app.active_due_toasts()[0].task_id, blocked_overdue.id);

        app.handle_notification_action(
            NotificationUiAction::InspectTask(blocked_overdue.id),
            t_16m_local,
        );
        assert_eq!(app.active_view(), BuiltInView::Projects);
        assert_eq!(app.selected_project_id(), Some(proj.id));
        assert_eq!(
            app.view_filter(),
            TaskViewFilter::Remaining,
            "inspecting a blocked overdue task from AvailableOnly must auto-relax filter to Remaining"
        );
        assert_eq!(app.selected_task_id(), Some(blocked_overdue.id));
        assert!(app.tasks().iter().any(|v| v.task.id == blocked_overdue.id));
    }

    #[test]
    fn offscreen_e2e_5000_active_due_banners_reconcile_in_constant_sql_statements() {
        use std::ffi::c_void;
        use std::sync::atomic::{AtomicUsize, Ordering};

        const SQLITE_TRACE_STMT: u32 = 0x01;
        unsafe extern "C" {
            fn sqlite3_trace_v2(
                db: *mut c_void,
                u_mask: u32,
                x_callback: Option<
                    unsafe extern "C" fn(u32, *mut c_void, *mut c_void, *mut c_void) -> i32,
                >,
                p_ctx: *mut c_void,
            ) -> i32;
        }
        unsafe extern "C" fn count_stmt(
            _mask: u32,
            ctx: *mut c_void,
            _p: *mut c_void,
            _x: *mut c_void,
        ) -> i32 {
            // SAFETY: `ctx` points to our live `AtomicUsize` on the test stack.
            let counter = unsafe { &*(ctx as *const AtomicUsize) };
            counter.fetch_add(1, Ordering::Relaxed);
            0
        }

        let mut storage = Storage::open_in_memory().unwrap();
        let base_date = Local::now().date_naive();
        let created = UtcTimestamp::now();
        let due_str = FloatingLocalDateTime::from_date_and_time(base_date, 8, 0)
            .unwrap()
            .as_str()
            .to_string();
        {
            let tx = storage.connection_mut().transaction().unwrap();
            let mut stmt = tx
                .prepare(
                    "INSERT INTO tasks (id, title, sort_key, due_at, created_at, modified_at)
                     VALUES (?1, ?2, ?3, ?4, ?5, ?5)",
                )
                .unwrap();
            for i in 0..5_000usize {
                stmt.execute((
                    Uuid::new_v4().to_string(),
                    format!("批量到期-{i}"),
                    format!("a{i:05}"),
                    &due_str,
                    created.as_str(),
                ))
                .unwrap();
            }
            drop(stmt);
            tx.commit().unwrap();
        }

        let t0_local = base_date.and_hms_opt(10, 0, 0).unwrap();
        let t0_utc = local_naive_to_utc(t0_local, None);
        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.set_test_clock(Some(t0_utc));
        let t0_mono = Instant::now();
        app.due_scheduler.mark_dirty();
        let _ = app.poll_due_notifications_at(t0_mono, t0_local);
        assert_eq!(app.active_due_toasts().len(), 5_000);

        // Instrument sqlite3_trace_v2 and run 3 eligible polls across 3 consecutive minutes.
        let stmt_counter = AtomicUsize::new(0);
        // SAFETY: `handle()` is valid for the lifetime of `app`, and we detach before returning.
        unsafe {
            sqlite3_trace_v2(
                app.storage().connection().handle().cast::<c_void>(),
                SQLITE_TRACE_STMT,
                Some(count_stmt),
                (&stmt_counter as *const AtomicUsize)
                    .cast_mut()
                    .cast::<c_void>(),
            );
        }

        for step in 1..=3u64 {
            stmt_counter.store(0, Ordering::SeqCst);
            let poll_mono = t0_mono + Duration::from_secs(step * 60);
            let poll_local = t0_local + TimeDelta::minutes(step as i64);
            let outcome = app.poll_due_notifications_at(poll_mono, poll_local);
            assert!(outcome.polled, "poll #{step} must execute");
            let executed = stmt_counter.load(Ordering::SeqCst);
            assert!(
                executed <= 10,
                "poll #{step} with 5,000 active banners executed {executed} SQL statements (expected <= 10, zero N+1)"
            );
            assert_eq!(app.active_due_toasts().len(), 5_000);
        }

        // SAFETY: Detach trace callback before `stmt_counter` leaves scope.
        unsafe {
            sqlite3_trace_v2(
                app.storage().connection().handle().cast::<c_void>(),
                0,
                None,
                std::ptr::null_mut(),
            );
        }
    }

    #[test]
    fn offscreen_e2e_review_inline_add_next_action_and_disabled_cadence_display() {
        let mut storage = Storage::open_in_memory().unwrap();
        let future_defer = FloatingLocalDateTime::from_date_and_time(
            Local::now().date_naive() + TimeDelta::days(5),
            0,
            0,
        )
        .unwrap();

        let seq_proj = storage
            .create_project(CreateProjectInput {
                title: "顺序无下一步项目".to_string(),
                project_type: ProjectType::Sequential,
                review_interval_days: Some(7),
                ..CreateProjectInput::default()
            })
            .unwrap();
        // Force seq_proj due for review.
        storage
            .connection()
            .execute(
                "UPDATE projects SET last_reviewed_at = ?1 WHERE id = ?2",
                (
                    (Utc::now() - TimeDelta::days(10))
                        .to_rfc3339_opts(chrono::SecondsFormat::Millis, true),
                    seq_proj.id.to_string(),
                ),
            )
            .unwrap();
        let _deferred_only = storage
            .create_task(CreateTaskInput {
                title: "未来推迟步骤".to_string(),
                project_id: Some(seq_proj.id),
                defer_at: Some(future_defer),
                ..CreateTaskInput::default()
            })
            .unwrap();

        // Project with disabled review cadence (`review_interval_days = None`).
        let no_cadence_proj = storage
            .create_project(CreateProjectInput {
                title: "关闭检查周期项目".to_string(),
                review_interval_days: None,
                ..CreateProjectInput::default()
            })
            .unwrap();
        storage
            .update_project(
                no_cadence_proj.id,
                UpdateProjectInput {
                    review_interval_days: Some(None),
                    ..UpdateProjectInput::default()
                },
            )
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.set_active_view(BuiltInView::Review);

        // 1. Sequential project with only 1 future-deferred task triggers zero-next-action warning.
        let seq_item_before = app
            .review_model()
            .projects
            .iter()
            .find(|p| p.project_id == seq_proj.id)
            .expect("seq_proj in review model");
        assert!(seq_item_before.needs_next_action_warning());
        assert_eq!(seq_item_before.available_next_count, 0);

        // 2. Inline `create_next_action_in_project` places `"可以先做"` first so it immediately
        //    becomes Available + Next Action and clears the warning!
        let added_id = app
            .create_next_action_in_project(seq_proj.id, "可以先做".to_string())
            .expect("inline next action created");
        let seq_item_after = app
            .review_model()
            .projects
            .iter()
            .find(|p| p.project_id == seq_proj.id)
            .expect("seq_proj after inline add");
        assert!(!seq_item_after.needs_next_action_warning());
        assert_eq!(seq_item_after.available_next_count, 1);
        let added_detail = app.storage().get_task_detail(added_id).unwrap().unwrap();
        assert_eq!(added_detail.availability, TaskAvailability::Available);
        assert!(added_detail.is_next_action);

        // 3. Disabled review cadence shows `未开启检查` (never fabricated `每 7 天` / `今日待检查`).
        let disabled_item = app
            .review_model()
            .projects
            .iter()
            .find(|p| p.project_id == no_cadence_proj.id)
            .expect("disabled cadence project in review model");
        assert!(!disabled_item.has_review_cadence());
        assert!(!disabled_item.is_effectively_due());
        assert_eq!(
            disabled_item.due_status_label(app.review_model().today),
            "未开启检查"
        );

        app.review_outline_mode = ReviewOutlineMode::AllReviewable;
        app.selected_review_project_id = Some(no_cadence_proj.id);
        app.reload_current_view_recording_error();

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).unwrap();
        let _ = ctx.frame(&mut target, &mut app);
        assert!(
            find_text_bounds(&ctx, "未开启检查").is_some(),
            "disabled review cadence must render '未开启检查'"
        );
        assert!(
            find_text_bounds(&ctx, "无下次检查计划").is_some(),
            "disabled review cadence must render '无下次检查计划'"
        );
    }

    #[test]
    fn offscreen_e2e_forecast_completing_selected_weekly_repeat_keeps_selection_synchronized() {
        let mut storage = Storage::open_in_memory().unwrap();
        let today = Local::now().date_naive();
        let today_due = FloatingLocalDateTime::from_date_and_time(today, 18, 0).unwrap();
        let rule = RepeatRule {
            anchor: fovea_core::RepeatAnchor::FixedSchedule,
            unit: fovea_core::RepeatUnit::Weeks,
            interval: 1,
            weekdays: Vec::new(),
            anchor_day: None,
        };
        let t = storage
            .create_task(CreateTaskInput {
                title: "每周例会".to_string(),
                due_at: Some(today_due),
                repeat_rule: Some(rule),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.set_active_view(BuiltInView::Forecast);
        app.forecast_filter = ForecastFilterSelection::Day(today);
        app.forecast_model.filter = ForecastFilterSelection::Day(today);
        app.selected_task_id = Some(t.id);
        app.forecast_model.selected_task_id = Some(t.id);

        assert!(app.toggle_task_completion(t.id));
        let next_id = app
            .selected_task_id()
            .expect("next weekly occurrence must be selected");
        assert_ne!(next_id, t.id);
        assert_eq!(
            app.forecast_model().selected_task_id,
            Some(next_id),
            "app.selected_task_id and forecast_model.selected_task_id must remain strictly equal"
        );
        assert!(
            app.forecast_model().contains_visible_task(next_id),
            "forecast view must reveal the newly spawned next occurrence in the timeline"
        );
    }

    #[test]
    fn offscreen_e2e_forecast_badge_matches_on_hold_filter_and_30_idle_frames_zero_sql_zero_repaint()
     {
        let mut storage = Storage::open_in_memory().unwrap();
        let yesterday = Local::now().date_naive() - TimeDelta::days(1);
        let overdue = FloatingLocalDateTime::from_date_and_time(yesterday, 18, 0).unwrap();
        let on_hold = storage
            .create_project(CreateProjectInput {
                title: "搁置中的项目".to_string(),
                ..CreateProjectInput::default()
            })
            .unwrap();
        storage
            .update_project(
                on_hold.id,
                UpdateProjectInput {
                    status: Some(ProjectStatus::OnHold),
                    ..UpdateProjectInput::default()
                },
            )
            .unwrap();
        let _task = storage
            .create_task(CreateTaskInput {
                title: "搁置项目逾期项".to_string(),
                project_id: Some(on_hold.id),
                due_at: Some(overdue),
                ..CreateTaskInput::default()
            })
            .unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        app.set_active_view(BuiltInView::Forecast);

        // Under Remaining: both Forecast overdue list and left-rail badge equal 1.
        assert_eq!(app.view_filter(), TaskViewFilter::Remaining);
        assert_eq!(app.counts().forecast_due_tasks, 1);
        assert_eq!(app.forecast_model().overdue_tasks.len(), 1);

        // Under AvailableOnly: both Forecast overdue list and left-rail badge equal 0.
        app.set_view_filter(TaskViewFilter::AvailableOnly);
        assert_eq!(app.counts().forecast_due_tasks, 0);
        assert_eq!(app.forecast_model().overdue_tasks.len(), 0);

        // 30 consecutive steady-state frames: strictly 0 SQL & repaint == false.
        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).unwrap();
        let _ = ctx.frame(&mut target, &mut app);
        let _ = ctx.frame(&mut target, &mut app);
        let io_steady = app.sqlite_io_count();
        for idx in 0..30 {
            let out = ctx.frame(&mut target, &mut app);
            assert!(
                !out.repaint,
                "steady frame {idx} must keep repaint == false"
            );
            assert_eq!(
                app.sqlite_io_count(),
                io_steady,
                "steady frame {idx} must perform 0 SQLite queries"
            );
        }
    }

    #[test]
    fn offscreen_e2e_open_due_soon_banner_escalates_and_delivers_overdue_system_notification() {
        use std::sync::Arc;

        use crate::notifier::{DueAlertKind, RecordingSystemNotifier, SafeDesktopNotifier};

        let storage = Storage::open_in_memory().unwrap();
        let base_date = Local::now().date_naive();
        let t0_local = base_date.and_hms_opt(10, 0, 0).unwrap();
        let t0_utc = local_naive_to_utc(t0_local, None);
        let due_in_one_min = FloatingLocalDateTime::from_date_and_time(base_date, 10, 1).unwrap();

        let mut app = FoveaApp::with_storage(storage).unwrap();
        let sink = Arc::new(RecordingSystemNotifier::new(true));
        app.set_desktop_notifier(SafeDesktopNotifier::from_system_notifier(Arc::clone(&sink)));
        app.set_test_clock(Some(t0_utc));

        let task = app
            .storage_mut()
            .create_task(CreateTaskInput {
                title: "一分钟后截止任务".to_string(),
                due_at: Some(due_in_one_min),
                ..CreateTaskInput::default()
            })
            .unwrap();
        app.load_current_view_at(t0_local, t0_utc).unwrap();
        app.due_scheduler.mark_dirty();

        let mut ctx = headless_context(Theme::light());
        let mut target = Offscreen::new(1120.0, 740.0, 1.0).unwrap();

        // 1. First normal frame triggers DueSoon banner & 1st desktop notification; keep banner open.
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.active_due_toasts().len(), 1);
        assert_eq!(app.active_due_toasts()[0].task_id, task.id);
        assert_eq!(app.active_due_toasts()[0].kind, DueAlertKind::DueSoon);
        assert_eq!(
            sink.recorded().iter().map(|n| n.kind).collect::<Vec<_>>(),
            vec![DueAlertKind::DueSoon],
            "first frame must deliver exactly 1 DueSoon system notification"
        );
        assert!(
            app.next_temporal_boundary_at().is_some(),
            "temporal boundary must be armed for due_at crossing"
        );

        // 2. Advance clock +65s past due_at WITHOUT dismissing the in-app banner -> next normal
        //    UI frame crosses the boundary, upgrades the banner to Overdue, and delivers the 2nd
        //    (Overdue) system notification!
        let t1_utc = t0_utc + TimeDelta::seconds(65);
        app.set_test_clock(Some(t1_utc));
        let _ = ctx.frame(&mut target, &mut app);

        assert_eq!(app.active_due_toasts().len(), 1);
        assert_eq!(app.active_due_toasts()[0].task_id, task.id);
        assert_eq!(
            app.active_due_toasts()[0].kind,
            DueAlertKind::Overdue,
            "open DueSoon banner must escalate to Overdue after crossing due_at"
        );
        assert_eq!(
            sink.recorded().iter().map(|n| n.kind).collect::<Vec<_>>(),
            vec![DueAlertKind::DueSoon, DueAlertKind::Overdue],
            "crossing due_at with an open DueSoon banner must still deliver the Overdue system notification"
        );

        // 3. Subsequent steady-state frames (including crossing into the next minute) must NOT
        //    emit a 3rd duplicate system notification.
        for _ in 0..3 {
            let _ = ctx.frame(&mut target, &mut app);
        }
        app.set_test_clock(Some(t1_utc + TimeDelta::seconds(65)));
        for _ in 0..2 {
            let _ = ctx.frame(&mut target, &mut app);
        }
        assert_eq!(app.active_due_toasts().len(), 1);
        assert_eq!(app.active_due_toasts()[0].kind, DueAlertKind::Overdue);
        assert_eq!(
            sink.count(),
            2,
            "steady frames after escalation must never send a 3rd duplicate notification"
        );
    }

    /// Clicks `bounds` and returns the file dialog the app asked CPUI to open, if any.
    fn click_for_file_dialog(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut FoveaApp,
        bounds: AccessRect,
    ) -> Option<(cpui::Id, cpui::FileDialog)> {
        let center = (
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        let pressed = ctx.frame(target, app);
        assert!(pressed.drawn);
        ctx.input.released = true;
        ctx.input.down = false;
        let released = ctx.frame(target, app);
        assert!(released.drawn);
        pressed.file_dialog.or(released.file_dialog)
    }

    /// Opens the toolbar "数据" popover and clicks the button labelled `button_label` in it.
    fn open_data_popover_and_click(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut FoveaApp,
        button_label: &str,
    ) -> Option<(cpui::Id, cpui::FileDialog)> {
        let data_btn = find_node_bounds(ctx, Role::Button, "数据")
            .expect("toolbar must expose the 数据 button");
        click_bounds(ctx, target, app, data_btn);
        assert!(ctx.frame(target, app).drawn);
        let button = find_node_bounds(ctx, Role::Button, button_label)
            .unwrap_or_else(|| panic!("data popover must show the {button_label} button"));
        let dialog = click_for_file_dialog(ctx, target, app, button);
        assert!(ctx.frame(target, app).drawn);
        assert!(
            find_node_bounds(ctx, Role::Button, button_label).is_none(),
            "the data popover must close once a transfer is requested"
        );
        dialog
    }

    #[test]
    fn offscreen_toolbar_data_popover_exports_and_imports_json_through_file_dialogs() {
        let dir = std::env::temp_dir().join(format!("fovea-app-transfer-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create isolated test temp dir");
        let export_path = dir.join("workspace.json");

        // ---- Device A: export through the toolbar popover and the system save dialog ----
        let mut storage_a = Storage::open_in_memory().expect("in-memory storage should initialize");
        storage_a
            .create_task(CreateTaskInput {
                title: "来自设备甲的任务".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create exported task");
        let mut app_a = FoveaApp::with_storage(storage_a).expect("FoveaApp should initialize");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app_a).drawn);

        let (save_id, save_dialog) =
            open_data_popover_and_click(&mut ctx, &mut target, &mut app_a, "导出为 JSON 文件…")
                .expect("clicking export must ask CPUI for a save dialog");
        assert_eq!(save_dialog.kind, cpui::FileDialogKind::SaveFile);
        let suggested = save_dialog.file_name.clone().expect("suggested file name");
        assert!(
            suggested.starts_with("fovea-export-") && suggested.ends_with(".json"),
            "unexpected suggested name: {suggested}"
        );

        // Cancelling the dialog (no paths) writes nothing and reports nothing.
        ctx.input.file_dialog = Some((save_id, Vec::new()));
        assert!(ctx.frame(&mut target, &mut app_a).drawn);
        assert!(!export_path.exists());
        assert!(app_a.last_data_transfer_notice().is_none());
        assert!(app_a.last_error().is_none());

        // Choosing a file writes the export and announces it.
        let (save_id, _) =
            open_data_popover_and_click(&mut ctx, &mut target, &mut app_a, "导出为 JSON 文件…")
                .expect("export can be requested again after a cancel");
        ctx.input.file_dialog = Some((save_id, vec![export_path.clone()]));
        assert!(ctx.frame(&mut target, &mut app_a).drawn);
        assert!(export_path.is_file(), "export file must be written");
        assert!(app_a.last_error().is_none(), "{:?}", app_a.last_error());
        let notice = app_a
            .last_data_transfer_notice()
            .expect("successful export must leave a notice");
        assert_eq!(notice.kind, crate::data_transfer::DataTransferKind::Export);
        assert!(ctx.frame(&mut target, &mut app_a).drawn);
        let texts = all_access_texts(&ctx);
        assert!(
            texts.iter().any(|t| t.contains("导出完成")),
            "a success toast must announce the export; texts={texts:?}"
        );
        let exported = std::fs::read_to_string(&export_path).expect("read export file");
        assert!(exported.contains("\"schema_version\""));
        assert!(exported.contains("来自设备甲的任务"));

        // ---- Device B: import through the popover and the system open dialog ----
        let mut storage_b = Storage::open_in_memory().expect("in-memory storage should initialize");
        storage_b
            .create_task(CreateTaskInput {
                title: "设备乙本地的任务".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create local task");
        let mut app_b = FoveaApp::with_storage(storage_b).expect("FoveaApp should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app_b).drawn);
        assert_eq!(app_b.counts().inbox_tasks, 1);

        let (open_id, open_dialog) = open_data_popover_and_click(
            &mut ctx,
            &mut target,
            &mut app_b,
            "从 JSON 文件导入并合并…",
        )
        .expect("clicking import must ask CPUI for an open dialog");
        assert_eq!(open_dialog.kind, cpui::FileDialogKind::OpenFile);

        ctx.input.file_dialog = Some((open_id, vec![export_path.clone()]));
        assert!(ctx.frame(&mut target, &mut app_b).drawn);
        assert!(app_b.last_error().is_none(), "{:?}", app_b.last_error());
        assert_eq!(
            app_b.counts().inbox_tasks,
            2,
            "imported task must merge next to the local one"
        );
        let mut titles: Vec<&str> = app_b
            .tasks()
            .iter()
            .map(|t| t.task.title.as_str())
            .collect();
        titles.sort_unstable();
        assert_eq!(titles, vec!["来自设备甲的任务", "设备乙本地的任务"]);
        let notice = app_b
            .last_data_transfer_notice()
            .expect("successful import must leave a notice");
        assert_eq!(notice.kind, crate::data_transfer::DataTransferKind::Import);
        assert!(
            notice.detail.contains("新增 1 条"),
            "detail: {}",
            notice.detail
        );
        assert!(ctx.frame(&mut target, &mut app_b).drawn);
        let texts = all_access_texts(&ctx);
        assert!(
            texts.iter().any(|t| t.contains("来自设备甲的任务")),
            "imported task must render in the Inbox; texts={texts:?}"
        );

        // Importing the same file again changes nothing.
        let report = app_b
            .import_data_from(&export_path)
            .expect("re-import must succeed");
        assert!(report.is_noop());
        assert_eq!(app_b.counts().inbox_tasks, 2);

        // ---- A file that is not a Fovea export is rejected without touching local data ----
        let garbage_path = dir.join("garbage.json");
        std::fs::write(&garbage_path, "this is not json").expect("write garbage file");
        let (open_id, _) = open_data_popover_and_click(
            &mut ctx,
            &mut target,
            &mut app_b,
            "从 JSON 文件导入并合并…",
        )
        .expect("import can be requested again");
        ctx.input.file_dialog = Some((open_id, vec![garbage_path]));
        assert!(ctx.frame(&mut target, &mut app_b).drawn);
        let err = app_b
            .last_error()
            .expect("rejected import must surface an error");
        assert!(err.contains("导入失败"), "unexpected error: {err}");
        assert_eq!(app_b.counts().inbox_tasks, 2);
        assert!(ctx.frame(&mut target, &mut app_b).drawn);
        let texts = all_access_texts(&ctx);
        assert!(
            texts.iter().any(|t| t.contains("导入失败")),
            "the error banner must explain the rejected import; texts={texts:?}"
        );

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offscreen_export_without_extension_appends_json_and_never_replaces_unconfirmed_files() {
        let dir = std::env::temp_dir().join(format!("fovea-app-transfer-ext-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create isolated test temp dir");

        let storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // A bare name typed into the save dialog gains the `.json` extension.
        let (save_id, _) =
            open_data_popover_and_click(&mut ctx, &mut target, &mut app, "导出为 JSON 文件…")
                .expect("save dialog requested");
        ctx.input.file_dialog = Some((save_id, vec![dir.join("备份")]));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(app.last_error().is_none(), "{:?}", app.last_error());
        assert!(dir.join("备份.json").is_file());
        assert!(!dir.join("备份").exists());

        // The same bare name again would land on a file the dialog never asked about.
        let before = std::fs::read(dir.join("备份.json")).unwrap();
        std::fs::write(dir.join("备份.json"), b"precious").unwrap();
        let (save_id, _) =
            open_data_popover_and_click(&mut ctx, &mut target, &mut app, "导出为 JSON 文件…")
                .expect("save dialog requested");
        ctx.input.file_dialog = Some((save_id, vec![dir.join("备份")]));
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let err = app
            .last_error()
            .expect("unconfirmed overwrite must be refused");
        assert!(err.contains("已存在"), "unexpected error: {err}");
        assert_eq!(std::fs::read(dir.join("备份.json")).unwrap(), b"precious");
        assert!(!before.is_empty());

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offscreen_export_flushes_pending_inspector_draft_first() {
        let dir = std::env::temp_dir().join(format!("fovea-app-transfer-draft-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create isolated test temp dir");
        let export_path = dir.join("with-draft.json");

        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        let task = storage
            .create_task(CreateTaskInput {
                title: "原标题".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create task");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        app.selected_task_id = Some(task.id);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Retitle the task in the inspector without pressing Enter or blurring, then export
        // straight away.
        let title_input = find_node_bounds(&ctx, Role::TextInput, "检查器任务标题")
            .expect("inspector task title input should exist");
        click_bounds(&mut ctx, &mut target, &mut app, title_input);
        ctx.input.push_key(Key::SelectAll);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        ctx.input.text.push_str("未失焦的新标题");
        assert!(ctx.frame(&mut target, &mut app).drawn);

        assert!(app.export_data_to(&export_path).is_some());
        let exported = std::fs::read_to_string(&export_path).expect("read export file");
        assert!(
            exported.contains("未失焦的新标题"),
            "export must include the unsaved draft; file={exported}"
        );
        assert!(!exported.contains("原标题"));
        let persisted = app
            .storage()
            .list_inbox_tasks(false)
            .expect("query inbox tasks");
        assert_eq!(persisted[0].task.title, "未失焦的新标题");

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offscreen_daily_backup_runs_on_enable_once_per_day_and_again_after_midnight() {
        let dir = std::env::temp_dir().join(format!("fovea-app-daily-backup-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create isolated test temp dir");
        let db_path = dir.join("fovea.db");
        let backup_dir = crate::paths::backup_dir_for_database(&db_path).expect("backup dir");
        assert_eq!(backup_dir, dir.join("backups"));

        let mut app = FoveaApp::open(&db_path).expect("open file-backed app");
        app.storage_mut()
            .create_task(CreateTaskInput {
                title: "第一天的任务".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create task");

        // Noon local time, so adding 24 hours always lands on the next local calendar day.
        let day1_local = NaiveDate::from_ymd_opt(2026, 12, 4)
            .unwrap()
            .and_hms_opt(12, 0, 0)
            .unwrap();
        let day1_utc = local_naive_to_utc(day1_local, None);
        app.set_test_clock(Some(day1_utc));
        let day1 = day1_utc.with_timezone(&Local).date_naive();

        assert!(app.daily_backup_status().is_none());
        assert!(app.enable_daily_backups(&backup_dir));
        let day1_file = backup_dir.join(fovea_core::daily_backup_file_name(day1));
        assert!(day1_file.is_file(), "enabling must take today's snapshot");
        let status = app.daily_backup_status().expect("status after enabling");
        assert_eq!(status.directory, backup_dir);
        assert_eq!(status.latest, Some(day1));
        assert_eq!(status.snapshot_count, 1);
        assert!(app.last_error().is_none(), "{:?}", app.last_error());

        // The snapshot is a real database holding the data as of the backup.
        {
            let snapshot = Storage::open(&day1_file).expect("snapshot opens");
            let titles: Vec<String> = snapshot
                .list_inbox_tasks(true)
                .unwrap()
                .into_iter()
                .map(|item| item.task.title)
                .collect();
            assert_eq!(titles, vec!["第一天的任务"]);
        }

        // Frames later on the same day never touch SQLite or the backup again.
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let snapshot_bytes = std::fs::read(&day1_file).unwrap();
        let io_before = app.sqlite_io_count();
        for _ in 0..3 {
            let _ = ctx.frame(&mut target, &mut app);
        }
        assert_eq!(
            app.sqlite_io_count(),
            io_before,
            "idle same-day frames must not run another backup"
        );
        // Later the same day (the due-reminder scheduler may poll, the backup must not rerun).
        app.set_test_clock(Some(day1_utc + TimeDelta::hours(1)));
        for _ in 0..3 {
            let _ = ctx.frame(&mut target, &mut app);
        }
        assert_eq!(std::fs::read(&day1_file).unwrap(), snapshot_bytes);
        assert_eq!(app.daily_backup_status().unwrap().snapshot_count, 1);

        // The data panel reports the backup.
        let data_btn = find_node_bounds(&ctx, Role::Button, "数据").expect("数据 button");
        click_bounds(&mut ctx, &mut target, &mut app, data_btn);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let texts = all_access_texts(&ctx);
        let expected = format!("最近一次：{} · 共 1 份", day1.format("%Y-%m-%d"));
        assert!(
            texts.iter().any(|t| t == &expected),
            "data panel must show the backup status; texts={texts:?}"
        );
        assert!(texts.iter().any(|t| t.contains("保留最近 7 份")));
        ctx.input.push_key(Key::Escape);
        assert!(ctx.frame(&mut target, &mut app).drawn);

        // Crossing local midnight while the app stays open takes the next day's snapshot.
        app.storage_mut()
            .create_task(CreateTaskInput {
                title: "第二天前新增的任务".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create task");
        let day2_utc = day1_utc + TimeDelta::hours(24);
        let day2 = day2_utc.with_timezone(&Local).date_naive();
        assert_ne!(day2, day1);
        app.set_test_clock(Some(day2_utc));
        let _ = ctx.frame(&mut target, &mut app);

        let day2_file = backup_dir.join(fovea_core::daily_backup_file_name(day2));
        assert!(day2_file.is_file(), "a new day must get its own snapshot");
        assert!(day1_file.is_file());
        let status = app.daily_backup_status().unwrap();
        assert_eq!(status.latest, Some(day2));
        assert_eq!(status.snapshot_count, 2);
        {
            let snapshot = Storage::open(&day2_file).expect("snapshot opens");
            assert_eq!(snapshot.list_inbox_tasks(true).unwrap().len(), 2);
        }

        drop(app);
        let _ = std::fs::remove_dir_all(&dir);
    }

    #[test]
    fn offscreen_failed_daily_backup_is_reported_once_and_never_blocks_the_app() {
        let dir = std::env::temp_dir().join(format!("fovea-app-backup-fail-{}", Uuid::new_v4()));
        std::fs::create_dir_all(&dir).expect("create isolated test temp dir");
        // A regular file sits where the backup directory should be.
        let blocked_dir = dir.join("backups");
        std::fs::write(&blocked_dir, "not a directory").unwrap();

        let mut storage = Storage::open_in_memory().expect("in-memory storage should initialize");
        storage
            .create_task(CreateTaskInput {
                title: "照常可用的任务".to_string(),
                ..CreateTaskInput::default()
            })
            .expect("create task");
        let mut app = FoveaApp::with_storage(storage).expect("FoveaApp should initialize");

        assert!(!app.enable_daily_backups(&blocked_dir));
        let err = app
            .last_error()
            .expect("failure must be surfaced")
            .to_string();
        assert!(err.starts_with("自动备份失败"), "unexpected error: {err}");
        let status = app
            .daily_backup_status()
            .expect("status is still available");
        assert_eq!(status.latest, None);
        assert_eq!(status.snapshot_count, 0);
        assert_eq!(
            std::fs::read_to_string(&blocked_dir).unwrap(),
            "not a directory"
        );

        // The app renders and works normally, shows the failure, and does not retry every frame.
        let mut target = Offscreen::new(1120.0, 740.0, 1.0)
            .expect("offscreen software renderer should initialize");
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut app).drawn);
        let texts = all_access_texts(&ctx);
        assert!(
            texts.iter().any(|t| t.contains("自动备份失败")),
            "error banner must explain the failed backup; texts={texts:?}"
        );
        assert!(texts.iter().any(|t| t.contains("照常可用的任务")));

        let io_before = app.sqlite_io_count();
        for _ in 0..3 {
            let _ = ctx.frame(&mut target, &mut app);
        }
        assert_eq!(
            app.sqlite_io_count(),
            io_before,
            "a failed backup must not be retried on every frame"
        );
        assert!(app.create_new_action().is_some());

        let _ = std::fs::remove_dir_all(&dir);
    }
}
