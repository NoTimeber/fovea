//! Refined multi-dimensional navigation history, toolbar toggle active-state helpers,
//! zero-churn SQLite layout preference persistence, and a draggable secondary sidebar
//! width resizer component (`OPT-12`).
//!
//! # Responsibilities
//! 1. **Multi-Dimensional Navigation History ([`NavigationLocation`], [`NavigationHistory`])**:
//!    - Captures both the primary [`BuiltInView`] and active sub-container context (`project_id`,
//!      `folder_id`, `tag_id`, `perspective_target`, `forecast_day_key`) so back/forward works
//!      accurately when switching between projects, tags, perspectives, forecast days, or via
//!      `Ctrl+O` Quick Open.
//!    - Deduplicates consecutive identical visits, truncates the forward branch on new navigation
//!      from mid-history, and evicts the oldest entries beyond [`MAX_NAV_HISTORY`] (`64`).
//!    - Self-heals stale targets via [`sanitize_location`] / [`NavigationHistory::go_back_sanitized`]
//!      / [`NavigationHistory::go_forward_sanitized`] so deleting a project, folder, tag, or custom
//!      perspective never leaves history stuck or pointing at a dangling blank container.
//! 2. **Layout Preference Persistence ([`WorkspaceLayoutPrefs`], [`LayoutPersistTracker`])**:
//!    - Persists `show_sidebar`, `show_inspector`, `sidebar_outline_width`, and `inspector_width`
//!      to SQLite `settings` with strict finite/range clamping (`180.0..=420.0` for the secondary
//!      outline sidebar, `260.0..=520.0` for the inspector).
//!    - Guarantees **zero SQL reads/writes** during active pointer dragging (`pointer_down == true`)
//!      and across idle steady-state frames: only discrete toggle flips or pointer-release width
//!      deltas `>= 0.5px` trigger a single `Storage::set_setting_string` call.
//! 3. **Toolbar Toggle Active-State Helpers ([`ToolbarPanelToggleStates`])**:
//!    - Computes immediate `active: bool` highlights for the top-bar `边栏` and `检查器` buttons
//!      from each drawer's target open intent (`target_open()` / `show_sidebar` / `show_inspector`)
//!      so the button lights up or extinguishes the instant it is clicked rather than lagging behind
//!      the slide animation.
//! 4. **Draggable Secondary Outline Resizer ([`render_sidebar_width_resizer`])**:
//!    - Compact vertical splitter (`Role::Splitter`, `CursorIcon::ResizeHorizontal`) with subtle
//!      hover/drag highlight, live horizontal drag clamping to `180.0..=420.0`, double-click reset
//!      to `236.0`, Escape/right-click drag cancel, keyboard arrow/Home/End adjustment, 150% HiDPI
//!      readiness, and zero steady-state repaint churn (`repaint == false` over 30+ idle frames).

use std::collections::HashSet;

use chrono::NaiveDate;
use cpui::accesskit::Role;
use cpui::{CursorIcon, Key, Rect, Response, Sizing, Ui};
use fovea_core::{CoreResult, Folder, Perspective, ProjectSummary, Storage, TagSummary};
use uuid::Uuid;

use crate::drawer::DrawerLayout;
use crate::forecast_ui::ForecastFilterSelection;
use crate::perspective_ui::PerspectiveSelection;
use crate::theme::Palette;
use crate::views::BuiltInView;
use crate::widgets::focusable_button_canvas;

// ---------------------------------------------------------------------------
// 1. Constants
// ---------------------------------------------------------------------------

/// Default maximum number of entries retained in [`NavigationHistory`].
pub const MAX_NAV_HISTORY: usize = 64;

/// SQLite `settings` key storing whether the left sidebar (icon rail + outline) is open.
pub const SETTING_UI_SHOW_SIDEBAR: &str = "ui_show_sidebar";

/// SQLite `settings` key storing whether the right inspector panel is open.
pub const SETTING_UI_SHOW_INSPECTOR: &str = "ui_show_inspector";

/// SQLite `settings` key storing the user-adjusted left secondary outline width (logical px).
pub const SETTING_UI_SIDEBAR_WIDTH: &str = "ui_sidebar_outline_width";

/// SQLite `settings` key storing the user-adjusted right inspector width (logical px).
pub const SETTING_UI_INSPECTOR_WIDTH: &str = "ui_inspector_width";

/// Default visibility of the left sidebar (`"true"`).
pub const DEFAULT_SHOW_SIDEBAR: bool = true;

/// Default visibility of the right inspector (`"true"`).
pub const DEFAULT_SHOW_INSPECTOR: bool = true;

/// Default logical width of the left secondary outline sidebar (`236.0px`).
pub const DEFAULT_SIDEBAR_OUTLINE_WIDTH: f32 = 236.0;

/// Minimum allowed logical width of the left secondary outline sidebar (`180.0px`).
pub const MIN_SIDEBAR_OUTLINE_WIDTH: f32 = 180.0;

/// Maximum allowed logical width of the left secondary outline sidebar (`420.0px`).
pub const MAX_SIDEBAR_OUTLINE_WIDTH: f32 = 420.0;

/// Default logical width of the right inspector panel (`310.0px`).
pub const DEFAULT_INSPECTOR_WIDTH: f32 = 310.0;

/// Minimum allowed logical width of the right inspector panel (`260.0px`).
pub const MIN_INSPECTOR_WIDTH: f32 = 260.0;

/// Maximum allowed logical width of the right inspector panel (`520.0px`).
pub const MAX_INSPECTOR_WIDTH: f32 = 520.0;

/// Minimum width delta (logical px) required before persisting a changed pane width to SQLite.
pub const WIDTH_PERSIST_EPSILON: f32 = 0.5;

/// Logical hit-area width of the vertical secondary sidebar width resizer handle.
pub const SIDEBAR_RESIZER_HANDLE_WIDTH: f32 = 6.0;

/// Keyboard step size (logical px) when adjusting sidebar width with Left/Right arrow keys.
pub const SIDEBAR_RESIZER_KEY_STEP: f32 = 16.0;

/// Serialized Forecast day key representing the overdue/past bucket.
pub const FORECAST_KEY_PAST: &str = "past";

/// Serialized Forecast day key representing the future bucket beyond the date strip.
pub const FORECAST_KEY_FUTURE: &str = "future";

// ---------------------------------------------------------------------------
// 2. Multi-Dimensional Navigation Location & Self-Healing History Stack
// ---------------------------------------------------------------------------

/// Perspective sub-target recorded inside [`NavigationLocation`] when visiting
/// [`BuiltInView::Perspectives`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum PerspectiveNavTarget {
    /// Pinned built-in「今天可做」perspective.
    #[default]
    BuiltInTodayDoable,
    /// User-defined custom perspective identified by its database UUID.
    Custom(Uuid),
}

impl PerspectiveNavTarget {
    /// Returns the custom perspective UUID when targeting [`Self::Custom`].
    pub const fn custom_id(self) -> Option<Uuid> {
        match self {
            Self::BuiltInTodayDoable => None,
            Self::Custom(id) => Some(id),
        }
    }

    /// Returns `true` when targeting the pinned built-in「今天可做」perspective.
    pub const fn is_built_in(self) -> bool {
        matches!(self, Self::BuiltInTodayDoable)
    }
}

impl From<PerspectiveSelection> for PerspectiveNavTarget {
    fn from(selection: PerspectiveSelection) -> Self {
        match selection {
            PerspectiveSelection::BuiltInTodayDoable => Self::BuiltInTodayDoable,
            PerspectiveSelection::Custom(id) => Self::Custom(id),
        }
    }
}

impl From<PerspectiveNavTarget> for PerspectiveSelection {
    fn from(target: PerspectiveNavTarget) -> Self {
        match target {
            PerspectiveNavTarget::BuiltInTodayDoable => Self::BuiltInTodayDoable,
            PerspectiveNavTarget::Custom(id) => Self::Custom(id),
        }
    }
}

/// Converts a [`ForecastFilterSelection`] into its canonical optional string key stored inside
/// [`NavigationLocation::forecast_day_key`].
pub fn forecast_filter_to_day_key(filter: ForecastFilterSelection) -> Option<String> {
    match filter {
        ForecastFilterSelection::All => None,
        ForecastFilterSelection::PastOverdue => Some(FORECAST_KEY_PAST.to_string()),
        ForecastFilterSelection::Day(date) => Some(date.format("%Y-%m-%d").to_string()),
        ForecastFilterSelection::Future => Some(FORECAST_KEY_FUTURE.to_string()),
    }
}

/// Parses an optional [`NavigationLocation::forecast_day_key`] back into a
/// [`ForecastFilterSelection`], defaulting safely to [`ForecastFilterSelection::All`] on `None`
/// or unrecognized keys.
pub fn forecast_day_key_to_filter(day_key: Option<&str>) -> ForecastFilterSelection {
    let Some(raw) = day_key.map(str::trim).filter(|s| !s.is_empty()) else {
        return ForecastFilterSelection::All;
    };
    if raw.eq_ignore_ascii_case(FORECAST_KEY_PAST) {
        return ForecastFilterSelection::PastOverdue;
    }
    if raw.eq_ignore_ascii_case(FORECAST_KEY_FUTURE) {
        return ForecastFilterSelection::Future;
    }
    if let Ok(date) = NaiveDate::parse_from_str(raw, "%Y-%m-%d") {
        return ForecastFilterSelection::Day(date);
    }
    ForecastFilterSelection::All
}

/// Complete navigation coordinate capturing both the top-level [`BuiltInView`] (or independent
///「已完成」Completed Archive view) and its active secondary sub-container context (project,
/// folder, tag, perspective, or forecast day tile).
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub struct NavigationLocation {
    /// Active top-level built-in view (ignored when `completed_archive == true`).
    pub view: BuiltInView,
    /// When `true`, targets the independent「已完成」Completed Archive stage (`OPT-16` / `F-55`).
    pub completed_archive: bool,
    /// Selected project UUID in [`BuiltInView::Projects`] or [`BuiltInView::Review`].
    pub project_id: Option<Uuid>,
    /// Selected folder UUID in [`BuiltInView::Projects`] (`None` when viewing all projects or a
    /// root project).
    pub folder_id: Option<Uuid>,
    /// Selected tag UUID in [`BuiltInView::Tags`] (`None` when viewing all tags).
    pub tag_id: Option<Uuid>,
    /// Selected built-in or custom perspective in [`BuiltInView::Perspectives`].
    pub perspective_target: Option<PerspectiveNavTarget>,
    /// Selected Forecast date-strip filter key in [`BuiltInView::Forecast`] (e.g. `"past"`,
    /// `"2026-12-08"`, `"future"`, or `None` for all).
    pub forecast_day_key: Option<String>,
}

impl Default for NavigationLocation {
    fn default() -> Self {
        Self::root(BuiltInView::Inbox)
    }
}

impl NavigationLocation {
    /// Constructs a root-level navigation location for `view` with no sub-container filter.
    pub const fn root(view: BuiltInView) -> Self {
        Self {
            view,
            completed_archive: false,
            project_id: None,
            folder_id: None,
            tag_id: None,
            perspective_target: None,
            forecast_day_key: None,
        }
    }

    /// Constructs a navigation location targeting the independent「已完成」Completed Archive stage.
    pub const fn for_completed_archive() -> Self {
        Self {
            view: BuiltInView::Inbox,
            completed_archive: true,
            project_id: None,
            folder_id: None,
            tag_id: None,
            perspective_target: None,
            forecast_day_key: None,
        }
    }

    /// Constructs a [`BuiltInView::Projects`] location targeting all projects.
    pub const fn for_all_projects() -> Self {
        Self::root(BuiltInView::Projects)
    }

    /// Constructs a [`BuiltInView::Projects`] location targeting a specific project.
    pub const fn for_project(project_id: Uuid) -> Self {
        Self {
            view: BuiltInView::Projects,
            completed_archive: false,
            project_id: Some(project_id),
            folder_id: None,
            tag_id: None,
            perspective_target: None,
            forecast_day_key: None,
        }
    }

    /// Constructs a [`BuiltInView::Projects`] location targeting a specific project while
    /// retaining its enclosing folder context for graceful fallback if the project is deleted.
    pub const fn for_project_in_folder(project_id: Uuid, folder_id: Option<Uuid>) -> Self {
        Self {
            view: BuiltInView::Projects,
            completed_archive: false,
            project_id: Some(project_id),
            folder_id,
            tag_id: None,
            perspective_target: None,
            forecast_day_key: None,
        }
    }

    /// Constructs a [`BuiltInView::Projects`] location targeting a specific folder.
    pub const fn for_folder(folder_id: Uuid) -> Self {
        Self {
            view: BuiltInView::Projects,
            completed_archive: false,
            project_id: None,
            folder_id: Some(folder_id),
            tag_id: None,
            perspective_target: None,
            forecast_day_key: None,
        }
    }

    /// Constructs a [`BuiltInView::Tags`] location targeting all tags.
    pub const fn for_all_tags() -> Self {
        Self::root(BuiltInView::Tags)
    }

    /// Constructs a [`BuiltInView::Tags`] location targeting a specific tag.
    pub const fn for_tag(tag_id: Uuid) -> Self {
        Self {
            view: BuiltInView::Tags,
            completed_archive: false,
            project_id: None,
            folder_id: None,
            tag_id: Some(tag_id),
            perspective_target: None,
            forecast_day_key: None,
        }
    }

    /// Constructs a [`BuiltInView::Perspectives`] location targeting `target`.
    pub const fn for_perspective(target: PerspectiveNavTarget) -> Self {
        Self {
            view: BuiltInView::Perspectives,
            completed_archive: false,
            project_id: None,
            folder_id: None,
            tag_id: None,
            perspective_target: Some(target),
            forecast_day_key: None,
        }
    }

    /// Constructs a [`BuiltInView::Forecast`] location targeting a specific day filter key.
    pub fn for_forecast_day(day_key: impl Into<String>) -> Self {
        let key = day_key.into();
        let trimmed = key.trim();
        Self {
            view: BuiltInView::Forecast,
            completed_archive: false,
            project_id: None,
            folder_id: None,
            tag_id: None,
            perspective_target: None,
            forecast_day_key: (!trimmed.is_empty()).then(|| trimmed.to_string()),
        }
    }

    /// Constructs a [`BuiltInView::Forecast`] location from a typed [`ForecastFilterSelection`].
    pub fn for_forecast_filter(filter: ForecastFilterSelection) -> Self {
        Self {
            view: BuiltInView::Forecast,
            completed_archive: false,
            project_id: None,
            folder_id: None,
            tag_id: None,
            perspective_target: None,
            forecast_day_key: forecast_filter_to_day_key(filter),
        }
    }

    /// Constructs a [`BuiltInView::Review`] location targeting a specific project under review.
    pub const fn for_review_project(project_id: Uuid) -> Self {
        Self {
            view: BuiltInView::Review,
            completed_archive: false,
            project_id: Some(project_id),
            folder_id: None,
            tag_id: None,
            perspective_target: None,
            forecast_day_key: None,
        }
    }

    /// Returns a canonicalized copy of this location where sub-container fields belonging to
    /// other [`BuiltInView`]s are cleared and blank forecast day keys are collapsed to `None`.
    pub fn normalized(&self) -> Self {
        if self.completed_archive {
            return Self::for_completed_archive();
        }
        match self.view {
            BuiltInView::Inbox | BuiltInView::Flagged => Self::root(self.view),
            BuiltInView::Projects => Self {
                view: BuiltInView::Projects,
                completed_archive: false,
                project_id: self.project_id,
                folder_id: self.folder_id,
                tag_id: None,
                perspective_target: None,
                forecast_day_key: None,
            },
            BuiltInView::Tags => Self {
                view: BuiltInView::Tags,
                completed_archive: false,
                project_id: None,
                folder_id: None,
                tag_id: self.tag_id,
                perspective_target: None,
                forecast_day_key: None,
            },
            BuiltInView::Forecast => {
                let forecast_day_key = self
                    .forecast_day_key
                    .as_deref()
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(ToOwned::to_owned);
                Self {
                    view: BuiltInView::Forecast,
                    completed_archive: false,
                    project_id: None,
                    folder_id: None,
                    tag_id: None,
                    perspective_target: None,
                    forecast_day_key,
                }
            }
            BuiltInView::Review => Self {
                view: BuiltInView::Review,
                completed_archive: false,
                project_id: self.project_id,
                folder_id: None,
                tag_id: None,
                perspective_target: None,
                forecast_day_key: None,
            },
            BuiltInView::Perspectives => Self {
                view: BuiltInView::Perspectives,
                completed_archive: false,
                project_id: None,
                folder_id: None,
                tag_id: None,
                perspective_target: self.perspective_target,
                forecast_day_key: None,
            },
        }
    }

    /// Returns the safe primary-view root fallback for this location.
    ///
    /// For [`BuiltInView::Perspectives`], falls back to the pinned built-in「今天可做」perspective
    /// so the user always lands on a valid view rather than an empty dangling selection.
    pub const fn fallback_root(&self) -> Self {
        if self.completed_archive {
            return Self::for_completed_archive();
        }
        match self.view {
            BuiltInView::Perspectives => {
                Self::for_perspective(PerspectiveNavTarget::BuiltInTodayDoable)
            }
            other => Self::root(other),
        }
    }

    /// Parses [`Self::forecast_day_key`] into a typed [`ForecastFilterSelection`].
    pub fn forecast_filter(&self) -> ForecastFilterSelection {
        forecast_day_key_to_filter(self.forecast_day_key.as_deref())
    }
}

/// Read-only existence registry used by [`sanitize_location`] and [`NavigationHistory`] to detect
/// deleted projects, folders, tags, and custom perspectives.
pub trait NavTargetRegistry {
    /// Returns `true` if a non-deleted project with `id` currently exists.
    fn has_project(&self, id: Uuid) -> bool;
    /// Returns `true` if a non-deleted folder with `id` currently exists.
    fn has_folder(&self, id: Uuid) -> bool;
    /// Returns `true` if a non-deleted tag with `id` currently exists.
    fn has_tag(&self, id: Uuid) -> bool;
    /// Returns `true` if a non-deleted custom perspective with `id` currently exists.
    fn has_perspective(&self, id: Uuid) -> bool;
}

/// In-memory snapshot of currently valid (non-deleted) workspace container UUIDs.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct NavTargetSnapshot {
    /// Valid non-deleted project UUIDs.
    pub projects: HashSet<Uuid>,
    /// Valid non-deleted folder UUIDs.
    pub folders: HashSet<Uuid>,
    /// Valid non-deleted tag UUIDs.
    pub tags: HashSet<Uuid>,
    /// Valid non-deleted custom perspective UUIDs.
    pub perspectives: HashSet<Uuid>,
}

impl NavTargetSnapshot {
    /// Creates an empty [`NavTargetSnapshot`].
    pub fn new() -> Self {
        Self::default()
    }

    /// Builds a [`NavTargetSnapshot`] directly from Fovea's cached workspace slices, automatically
    /// filtering out soft-deleted entries (`deleted_at.is_some()`).
    pub fn from_workspace(
        projects: &[ProjectSummary],
        folders: &[Folder],
        tags: &[TagSummary],
        perspectives: &[Perspective],
    ) -> Self {
        Self {
            projects: projects
                .iter()
                .filter(|p| p.project.deleted_at.is_none())
                .map(|p| p.project.id)
                .collect(),
            folders: folders
                .iter()
                .filter(|f| f.deleted_at.is_none())
                .map(|f| f.id)
                .collect(),
            tags: tags
                .iter()
                .filter(|t| t.tag.deleted_at.is_none())
                .map(|t| t.tag.id)
                .collect(),
            perspectives: perspectives
                .iter()
                .filter(|p| p.deleted_at.is_none())
                .map(|p| p.id)
                .collect(),
        }
    }

    /// Inserts a valid project UUID.
    pub fn with_project(mut self, id: Uuid) -> Self {
        self.projects.insert(id);
        self
    }

    /// Inserts a valid folder UUID.
    pub fn with_folder(mut self, id: Uuid) -> Self {
        self.folders.insert(id);
        self
    }

    /// Inserts a valid tag UUID.
    pub fn with_tag(mut self, id: Uuid) -> Self {
        self.tags.insert(id);
        self
    }

    /// Inserts a valid custom perspective UUID.
    pub fn with_perspective(mut self, id: Uuid) -> Self {
        self.perspectives.insert(id);
        self
    }
}

impl NavTargetRegistry for NavTargetSnapshot {
    fn has_project(&self, id: Uuid) -> bool {
        self.projects.contains(&id)
    }

    fn has_folder(&self, id: Uuid) -> bool {
        self.folders.contains(&id)
    }

    fn has_tag(&self, id: Uuid) -> bool {
        self.tags.contains(&id)
    }

    fn has_perspective(&self, id: Uuid) -> bool {
        self.perspectives.contains(&id)
    }
}

/// Validates and self-heals `loc` against `registry`.
///
/// - If a referenced project, folder, or tag UUID no longer exists, that field is cleared so the
///   location falls back smoothly to the surviving enclosing folder or the primary view root
///   ("全部项目" / "全部标签" / Review root).
/// - If a referenced [`PerspectiveNavTarget::Custom`] UUID no longer exists, it degrades cleanly
///   to [`PerspectiveNavTarget::BuiltInTodayDoable`] so the user never lands on a blank view.
/// - Sub-container fields unrelated to `loc.view` are normalized away.
pub fn sanitize_location(
    loc: &NavigationLocation,
    registry: &impl NavTargetRegistry,
) -> NavigationLocation {
    let mut cleaned = loc.normalized();
    if cleaned.completed_archive {
        return cleaned;
    }
    match cleaned.view {
        BuiltInView::Projects => {
            if let Some(pid) = cleaned.project_id
                && !registry.has_project(pid)
            {
                cleaned.project_id = None;
            }
            if let Some(fid) = cleaned.folder_id
                && !registry.has_folder(fid)
            {
                cleaned.folder_id = None;
            }
        }
        BuiltInView::Review => {
            if let Some(pid) = cleaned.project_id
                && !registry.has_project(pid)
            {
                cleaned.project_id = None;
            }
        }
        BuiltInView::Tags => {
            if let Some(tid) = cleaned.tag_id
                && !registry.has_tag(tid)
            {
                cleaned.tag_id = None;
            }
        }
        BuiltInView::Perspectives => {
            if let Some(PerspectiveNavTarget::Custom(pid)) = cleaned.perspective_target
                && !registry.has_perspective(pid)
            {
                cleaned.perspective_target = Some(PerspectiveNavTarget::BuiltInTodayDoable);
            }
        }
        BuiltInView::Inbox | BuiltInView::Forecast | BuiltInView::Flagged => {}
    }
    cleaned
}

/// Returns `true` when every entity UUID referenced by `loc` still exists in `registry`.
pub fn is_location_target_valid(
    loc: &NavigationLocation,
    registry: &impl NavTargetRegistry,
) -> bool {
    let normalized = loc.normalized();
    sanitize_location(&normalized, registry) == normalized
}

/// Bounded browser-style back/forward navigation history over [`NavigationLocation`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct NavigationHistory {
    entries: Vec<NavigationLocation>,
    cursor: usize,
    max_len: usize,
}

impl Default for NavigationHistory {
    fn default() -> Self {
        Self::new(NavigationLocation::default())
    }
}

impl NavigationHistory {
    /// Creates a new history stack initialized at `initial` with capacity [`MAX_NAV_HISTORY`].
    pub fn new(initial: NavigationLocation) -> Self {
        Self::with_capacity(initial, MAX_NAV_HISTORY)
    }

    /// Creates a new history stack initialized at `initial` with an explicit capacity (`>= 1`).
    pub fn with_capacity(initial: NavigationLocation, max_len: usize) -> Self {
        let cap = max_len.max(1);
        let mut entries = Vec::with_capacity(cap.min(MAX_NAV_HISTORY));
        entries.push(initial.normalized());
        Self {
            entries,
            cursor: 0,
            max_len: cap,
        }
    }

    /// Records a visit to `loc`.
    ///
    /// - Consecutive identical locations (after normalization) are deduplicated and return `false`.
    /// - Visiting a new location while positioned before the end truncates the forward branch.
    /// - When the stack exceeds `self.capacity()`, the oldest entries are evicted from the front.
    pub fn record_visit(&mut self, loc: NavigationLocation) -> bool {
        let normalized = loc.normalized();
        if self.entries[self.cursor] == normalized {
            return false;
        }
        self.entries.truncate(self.cursor + 1);
        self.entries.push(normalized);
        if self.entries.len() > self.max_len {
            let excess = self.entries.len() - self.max_len;
            self.entries.drain(0..excess);
        }
        self.cursor = self.entries.len() - 1;
        true
    }

    /// Replaces the current entry in-place (e.g. when healing a deleted target without pushing a
    /// new history step).
    pub fn replace_current(&mut self, loc: NavigationLocation) {
        self.entries[self.cursor] = loc.normalized();
    }

    /// Returns `true` when at least one earlier entry exists behind the cursor.
    pub const fn can_go_back(&self) -> bool {
        self.cursor > 0
    }

    /// Returns `true` when at least one forward entry exists ahead of the cursor.
    pub fn can_go_forward(&self) -> bool {
        self.cursor + 1 < self.entries.len()
    }

    /// Returns the currently active [`NavigationLocation`].
    pub fn current(&self) -> &NavigationLocation {
        &self.entries[self.cursor]
    }

    /// Steps backward by one entry, returning the new active location if possible.
    pub fn go_back(&mut self) -> Option<NavigationLocation> {
        if self.cursor == 0 {
            return None;
        }
        self.cursor -= 1;
        Some(self.entries[self.cursor].clone())
    }

    /// Steps forward by one entry, returning the new active location if possible.
    pub fn go_forward(&mut self) -> Option<NavigationLocation> {
        if self.cursor + 1 >= self.entries.len() {
            return None;
        }
        self.cursor += 1;
        Some(self.entries[self.cursor].clone())
    }

    /// Steps backward with self-healing against `registry`.
    ///
    /// Each candidate entry is healed via [`sanitize_location`]. If healing a stale entry
    /// collapses it to match the current location (for example `[Inbox, DeletedProjA, ProjectsRoot]`
    /// stepping back from `ProjectsRoot`), that redundant entry is automatically skipped so the
    /// user never gets stuck on a no-op back click; otherwise the healed location is stored
    /// in-place and returned (for example `[DeletedProjA, ProjB]` stepping back smoothly falls
    /// back to `ProjectsRoot`).
    pub fn go_back_sanitized(
        &mut self,
        registry: &impl NavTargetRegistry,
    ) -> Option<NavigationLocation> {
        if self.cursor == 0 {
            return None;
        }
        let origin = sanitize_location(&self.entries[self.cursor], registry);
        self.entries[self.cursor] = origin.clone();

        let mut idx = self.cursor;
        while idx > 0 {
            idx -= 1;
            let healed = sanitize_location(&self.entries[idx], registry);
            self.entries[idx] = healed.clone();
            if healed != origin {
                self.cursor = idx;
                return Some(healed);
            }
        }
        None
    }

    /// Steps forward with self-healing against `registry`, symmetrically mirroring
    /// [`Self::go_back_sanitized`].
    pub fn go_forward_sanitized(
        &mut self,
        registry: &impl NavTargetRegistry,
    ) -> Option<NavigationLocation> {
        if self.cursor + 1 >= self.entries.len() {
            return None;
        }
        let origin = sanitize_location(&self.entries[self.cursor], registry);
        self.entries[self.cursor] = origin.clone();

        let mut idx = self.cursor;
        while idx + 1 < self.entries.len() {
            idx += 1;
            let healed = sanitize_location(&self.entries[idx], registry);
            self.entries[idx] = healed.clone();
            if healed != origin {
                self.cursor = idx;
                return Some(healed);
            }
        }
        None
    }

    /// Sanitizes the current entry in-place against `registry` and returns the resulting location.
    pub fn sanitize_current(&mut self, registry: &impl NavTargetRegistry) -> NavigationLocation {
        let healed = sanitize_location(&self.entries[self.cursor], registry);
        self.entries[self.cursor] = healed.clone();
        healed
    }

    /// Sanitizes every entry in the history stack and collapses adjacent duplicates created by
    /// target fallback while preserving cursor alignment.
    pub fn sanitize_all(&mut self, registry: &impl NavTargetRegistry) {
        let mut compacted: Vec<NavigationLocation> = Vec::with_capacity(self.entries.len());
        let mut new_cursor = 0usize;
        for (i, entry) in self.entries.iter().enumerate() {
            let healed = sanitize_location(entry, registry);
            if compacted.last() != Some(&healed) {
                compacted.push(healed);
            }
            if i == self.cursor {
                new_cursor = compacted.len().saturating_sub(1);
            }
        }
        if compacted.is_empty() {
            compacted.push(NavigationLocation::default());
            new_cursor = 0;
        }
        self.entries = compacted;
        self.cursor = new_cursor;
    }

    /// Total number of recorded entries in the stack (always `>= 1`).
    pub fn len(&self) -> usize {
        self.entries.len()
    }

    /// Always returns `false` because a [`NavigationHistory`] always retains at least its current
    /// location.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Current zero-based cursor index within [`Self::entries`].
    pub const fn cursor(&self) -> usize {
        self.cursor
    }

    /// Configured maximum history capacity.
    pub const fn capacity(&self) -> usize {
        self.max_len
    }

    /// Read-only slice of all history entries from oldest to newest.
    pub fn entries(&self) -> &[NavigationLocation] {
        &self.entries
    }
}

// ---------------------------------------------------------------------------
// 3. Layout Preference Clamping, SQLite Persistence & Zero-Churn Tracker
// ---------------------------------------------------------------------------

/// Clamps a candidate secondary sidebar outline width into
/// `[MIN_SIDEBAR_OUTLINE_WIDTH, MAX_SIDEBAR_OUTLINE_WIDTH]`, falling back to
/// [`DEFAULT_SIDEBAR_OUTLINE_WIDTH`] for non-finite inputs (`NaN` / `±inf`).
pub fn clamp_sidebar_width(width: f32) -> f32 {
    if width.is_finite() {
        width.clamp(MIN_SIDEBAR_OUTLINE_WIDTH, MAX_SIDEBAR_OUTLINE_WIDTH)
    } else {
        DEFAULT_SIDEBAR_OUTLINE_WIDTH
    }
}

/// Clamps a candidate right inspector width into `[MIN_INSPECTOR_WIDTH, MAX_INSPECTOR_WIDTH]`,
/// falling back to [`DEFAULT_INSPECTOR_WIDTH`] for non-finite inputs (`NaN` / `±inf`).
pub fn clamp_inspector_width(width: f32) -> f32 {
    if width.is_finite() {
        width.clamp(MIN_INSPECTOR_WIDTH, MAX_INSPECTOR_WIDTH)
    } else {
        DEFAULT_INSPECTOR_WIDTH
    }
}

fn parse_bool_setting(raw: Option<&str>, default: bool) -> bool {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return default;
    };
    if s.eq_ignore_ascii_case("true")
        || s == "1"
        || s.eq_ignore_ascii_case("yes")
        || s.eq_ignore_ascii_case("on")
    {
        true
    } else if s.eq_ignore_ascii_case("false")
        || s == "0"
        || s.eq_ignore_ascii_case("no")
        || s.eq_ignore_ascii_case("off")
    {
        false
    } else {
        default
    }
}

fn parse_width_setting(raw: Option<&str>, clamp_fn: fn(f32) -> f32, default: f32) -> f32 {
    let Some(s) = raw.map(str::trim).filter(|s| !s.is_empty()) else {
        return default;
    };
    match s.parse::<f32>() {
        Ok(val) if val.is_finite() => clamp_fn(val),
        _ => default,
    }
}

fn format_bool_setting(value: bool) -> &'static str {
    if value { "true" } else { "false" }
}

fn format_width_setting(width: f32) -> String {
    format!("{width:.1}")
}

/// Persisted desktop shell layout preferences (panel toggles and dual-pane widths).
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct WorkspaceLayoutPrefs {
    /// Whether the left sidebar (icon rail + optional secondary outline) is open.
    pub show_sidebar: bool,
    /// Whether the right inspector panel is open.
    pub show_inspector: bool,
    /// Preferred logical width of the left secondary outline sidebar (`180.0..=420.0`).
    pub sidebar_outline_width: f32,
    /// Preferred logical width of the right inspector panel (`260.0..=520.0`).
    pub inspector_width: f32,
}

impl Default for WorkspaceLayoutPrefs {
    fn default() -> Self {
        Self {
            show_sidebar: DEFAULT_SHOW_SIDEBAR,
            show_inspector: DEFAULT_SHOW_INSPECTOR,
            sidebar_outline_width: DEFAULT_SIDEBAR_OUTLINE_WIDTH,
            inspector_width: DEFAULT_INSPECTOR_WIDTH,
        }
    }
}

impl WorkspaceLayoutPrefs {
    /// Returns a sanitized copy with both pane widths clamped to their safe finite ranges.
    pub fn sanitized(self) -> Self {
        Self {
            show_sidebar: self.show_sidebar,
            show_inspector: self.show_inspector,
            sidebar_outline_width: clamp_sidebar_width(self.sidebar_outline_width),
            inspector_width: clamp_inspector_width(self.inspector_width),
        }
    }
}

/// Loads persisted [`WorkspaceLayoutPrefs`] from SQLite `settings`, propagating database errors.
///
/// Missing keys, unparseable values, non-finite numbers, and out-of-range widths safely fall back
/// or clamp without error.
pub fn try_load_workspace_layout_prefs(storage: &Storage) -> CoreResult<WorkspaceLayoutPrefs> {
    let raw_sidebar = storage.get_setting_string(SETTING_UI_SHOW_SIDEBAR)?;
    let raw_inspector = storage.get_setting_string(SETTING_UI_SHOW_INSPECTOR)?;
    let raw_sidebar_w = storage.get_setting_string(SETTING_UI_SIDEBAR_WIDTH)?;
    let raw_inspector_w = storage.get_setting_string(SETTING_UI_INSPECTOR_WIDTH)?;

    Ok(WorkspaceLayoutPrefs {
        show_sidebar: parse_bool_setting(raw_sidebar.as_deref(), DEFAULT_SHOW_SIDEBAR),
        show_inspector: parse_bool_setting(raw_inspector.as_deref(), DEFAULT_SHOW_INSPECTOR),
        sidebar_outline_width: parse_width_setting(
            raw_sidebar_w.as_deref(),
            clamp_sidebar_width,
            DEFAULT_SIDEBAR_OUTLINE_WIDTH,
        ),
        inspector_width: parse_width_setting(
            raw_inspector_w.as_deref(),
            clamp_inspector_width,
            DEFAULT_INSPECTOR_WIDTH,
        ),
    })
}

/// Loads persisted [`WorkspaceLayoutPrefs`] from SQLite `settings`, falling back to
/// [`WorkspaceLayoutPrefs::default`] if a database read error occurs so startup never fails over
/// UI layout preferences.
pub fn load_workspace_layout_prefs(storage: &Storage) -> WorkspaceLayoutPrefs {
    try_load_workspace_layout_prefs(storage).unwrap_or_default()
}

/// Unconditionally saves all four [`WorkspaceLayoutPrefs`] keys to SQLite `settings` after
/// clamping both widths.
pub fn save_workspace_layout_prefs(
    storage: &mut Storage,
    prefs: WorkspaceLayoutPrefs,
) -> CoreResult<()> {
    let clean = prefs.sanitized();
    storage.set_setting_string(
        SETTING_UI_SHOW_SIDEBAR,
        format_bool_setting(clean.show_sidebar),
    )?;
    storage.set_setting_string(
        SETTING_UI_SHOW_INSPECTOR,
        format_bool_setting(clean.show_inspector),
    )?;
    storage.set_setting_string(
        SETTING_UI_SIDEBAR_WIDTH,
        &format_width_setting(clean.sidebar_outline_width),
    )?;
    storage.set_setting_string(
        SETTING_UI_INSPECTOR_WIDTH,
        &format_width_setting(clean.inspector_width),
    )?;
    Ok(())
}

/// Which individual layout preference keys need to be written on a given sync pass.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayoutPersistDiff {
    /// `SETTING_UI_SHOW_SIDEBAR` needs persistence.
    pub write_show_sidebar: bool,
    /// `SETTING_UI_SHOW_INSPECTOR` needs persistence.
    pub write_show_inspector: bool,
    /// `SETTING_UI_SIDEBAR_WIDTH` needs persistence.
    pub write_sidebar_width: bool,
    /// `SETTING_UI_INSPECTOR_WIDTH` needs persistence.
    pub write_inspector_width: bool,
}

impl LayoutPersistDiff {
    /// Total number of SQLite setting writes represented by this diff.
    pub const fn write_count(&self) -> usize {
        (self.write_show_sidebar as usize)
            + (self.write_show_inspector as usize)
            + (self.write_sidebar_width as usize)
            + (self.write_inspector_width as usize)
    }

    /// Returns `true` when zero SQLite writes are needed.
    pub const fn is_empty(&self) -> bool {
        self.write_count() == 0
    }
}

/// Summary returned by [`LayoutPersistTracker::sync`] and [`LayoutPersistTracker::flush`].
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LayoutPersistReport {
    /// Which keys were actually written to SQLite during this call.
    pub diff: LayoutPersistDiff,
    /// Total number of `Storage::set_setting_string` calls executed (`0` in steady state or while
    /// dragging).
    pub writes_performed: usize,
}

/// Deduplicating layout persistence controller guaranteeing zero SQL writes during active splitter
/// dragging and across idle steady-state frames.
///
/// - Discrete toggle flips (`show_sidebar`, `show_inspector`) persist immediately on change.
/// - Continuous pane-width drags (`sidebar_outline_width`, `inspector_width`) stay purely in
///   memory while `pointer_down == true`; once the pointer is released (`pointer_down == false`)
///   and the sanitized width differs from the last persisted snapshot by at least
///   [`WIDTH_PERSIST_EPSILON`] (`0.5px`), a single SQLite write is issued.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct LayoutPersistTracker {
    persisted: WorkspaceLayoutPrefs,
    total_writes: u64,
}

impl LayoutPersistTracker {
    /// Creates a tracker seeded with the already-persisted `initial` snapshot (sanitized).
    pub fn new(initial: WorkspaceLayoutPrefs) -> Self {
        Self {
            persisted: initial.sanitized(),
            total_writes: 0,
        }
    }

    /// Loads [`WorkspaceLayoutPrefs`] from `storage` and returns `(tracker, prefs)` ready for use.
    pub fn load(storage: &Storage) -> (Self, WorkspaceLayoutPrefs) {
        let prefs = load_workspace_layout_prefs(storage);
        (Self::new(prefs), prefs)
    }

    /// Returns the last snapshot known to be persisted in SQLite.
    pub const fn persisted(&self) -> WorkspaceLayoutPrefs {
        self.persisted
    }

    /// Cumulative number of `Storage::set_setting_string` writes issued by this tracker.
    pub const fn total_writes(&self) -> u64 {
        self.total_writes
    }

    /// Purely computes which setting keys would be persisted for `current` given `pointer_down`.
    pub fn pending_diff(
        &self,
        current: WorkspaceLayoutPrefs,
        pointer_down: bool,
    ) -> LayoutPersistDiff {
        let clean = current.sanitized();
        let write_show_sidebar = clean.show_sidebar != self.persisted.show_sidebar;
        let write_show_inspector = clean.show_inspector != self.persisted.show_inspector;
        let write_sidebar_width = !pointer_down
            && (clean.sidebar_outline_width - self.persisted.sidebar_outline_width).abs()
                >= WIDTH_PERSIST_EPSILON;
        let write_inspector_width = !pointer_down
            && (clean.inspector_width - self.persisted.inspector_width).abs()
                >= WIDTH_PERSIST_EPSILON;

        LayoutPersistDiff {
            write_show_sidebar,
            write_show_inspector,
            write_sidebar_width,
            write_inspector_width,
        }
    }

    /// Synchronizes `current` layout state to SQLite `storage` only for changed fields, deferring
    /// width writes while `pointer_down == true`.
    ///
    /// Executes **zero SQL queries or writes** whenever [`Self::pending_diff`] is empty.
    pub fn sync(
        &mut self,
        storage: &mut Storage,
        current: WorkspaceLayoutPrefs,
        pointer_down: bool,
    ) -> CoreResult<LayoutPersistReport> {
        let clean = current.sanitized();
        let diff = self.pending_diff(clean, pointer_down);
        if diff.is_empty() {
            return Ok(LayoutPersistReport {
                diff,
                writes_performed: 0,
            });
        }

        let mut writes = 0usize;
        if diff.write_show_sidebar {
            storage.set_setting_string(
                SETTING_UI_SHOW_SIDEBAR,
                format_bool_setting(clean.show_sidebar),
            )?;
            self.persisted.show_sidebar = clean.show_sidebar;
            writes += 1;
        }
        if diff.write_show_inspector {
            storage.set_setting_string(
                SETTING_UI_SHOW_INSPECTOR,
                format_bool_setting(clean.show_inspector),
            )?;
            self.persisted.show_inspector = clean.show_inspector;
            writes += 1;
        }
        if diff.write_sidebar_width {
            storage.set_setting_string(
                SETTING_UI_SIDEBAR_WIDTH,
                &format_width_setting(clean.sidebar_outline_width),
            )?;
            self.persisted.sidebar_outline_width = clean.sidebar_outline_width;
            writes += 1;
        }
        if diff.write_inspector_width {
            storage.set_setting_string(
                SETTING_UI_INSPECTOR_WIDTH,
                &format_width_setting(clean.inspector_width),
            )?;
            self.persisted.inspector_width = clean.inspector_width;
            writes += 1;
        }

        self.total_writes += writes as u64;
        Ok(LayoutPersistReport {
            diff,
            writes_performed: writes,
        })
    }

    /// Flushes any pending toggle or width differences immediately (ignoring `pointer_down`),
    /// suitable for graceful window shutdown.
    pub fn flush(
        &mut self,
        storage: &mut Storage,
        current: WorkspaceLayoutPrefs,
    ) -> CoreResult<LayoutPersistReport> {
        self.sync(storage, current, false)
    }
}

// ---------------------------------------------------------------------------
// 4. Toolbar Toggle Active-State Helpers
// ---------------------------------------------------------------------------

/// Lightweight wrapper holding a collapsible side drawer's immediate target open intent.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct DrawerToggleIntent {
    target_open: bool,
}

impl DrawerToggleIntent {
    /// Creates a new drawer intent initialized to `target_open`.
    pub const fn new(target_open: bool) -> Self {
        Self { target_open }
    }

    /// Returns the immediate target open state (`true` = open/opening, `false` = closed/closing).
    pub const fn target_open(&self) -> bool {
        self.target_open
    }

    /// Updates the target open intent explicitly.
    pub fn set_open(&mut self, open: bool) {
        self.target_open = open;
    }

    /// Flips the target open intent and returns the new value.
    pub fn toggle(&mut self) -> bool {
        self.target_open = !self.target_open;
        self.target_open
    }
}

/// Active highlight flags for the top-toolbar `边栏` and `检查器` buttons.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct ToolbarPanelToggleStates {
    /// `active` flag passed to `toolbar_button` for `边栏`.
    pub sidebar_active: bool,
    /// `active` flag passed to `toolbar_button` for `检查器`.
    pub inspector_active: bool,
}

/// Computes the immediate `active` highlight state for the top-toolbar `边栏` button based on
/// the sidebar drawer's target open intent (`sidebar_drawer.target_open()` / `show_sidebar`).
pub const fn toolbar_sidebar_button_active(sidebar_target_open: bool) -> bool {
    sidebar_target_open
}

/// Computes the immediate `active` highlight state for the top-toolbar `检查器` button based on
/// the inspector drawer's target open intent (`inspector_drawer.target_open()` / `show_inspector`).
pub const fn toolbar_inspector_button_active(inspector_target_open: bool) -> bool {
    inspector_target_open
}

/// Computes both top-toolbar panel toggle active states directly from each drawer's target open
/// intent so clicking either button lights up or extinguishes it immediately without waiting for
/// the slide animation to settle.
pub const fn toolbar_panel_toggle_states(
    sidebar_target_open: bool,
    inspector_target_open: bool,
) -> ToolbarPanelToggleStates {
    ToolbarPanelToggleStates {
        sidebar_active: toolbar_sidebar_button_active(sidebar_target_open),
        inspector_active: toolbar_inspector_button_active(inspector_target_open),
    }
}

/// Convenience helper computing [`ToolbarPanelToggleStates`] from [`WorkspaceLayoutPrefs`].
pub const fn toolbar_panel_toggle_states_from_prefs(
    prefs: &WorkspaceLayoutPrefs,
) -> ToolbarPanelToggleStates {
    toolbar_panel_toggle_states(prefs.show_sidebar, prefs.show_inspector)
}

/// Infers a drawer's target open intent from a non-zero-width [`DrawerLayout`]:
/// `true` when open or opening (`mounted && !closing`), `false` when closed or mid-closing.
pub const fn drawer_layout_target_open(layout: &DrawerLayout) -> bool {
    layout.mounted && !layout.closing
}

// ---------------------------------------------------------------------------
// 5. Left Secondary Outline Draggable Width Resizer Component
// ---------------------------------------------------------------------------

/// Ephemeral in-memory drag state for [`render_sidebar_width_resizer`].
#[derive(Debug, Clone, Copy, Default, PartialEq)]
pub struct SidebarResizerState {
    dragging: bool,
    drag_start_x: f32,
    drag_start_width: f32,
}

impl SidebarResizerState {
    /// Creates an idle [`SidebarResizerState`].
    pub const fn new() -> Self {
        Self {
            dragging: false,
            drag_start_x: 0.0,
            drag_start_width: DEFAULT_SIDEBAR_OUTLINE_WIDTH,
        }
    }

    /// Returns `true` while the user is actively dragging the sidebar resizer handle.
    pub const fn is_dragging(&self) -> bool {
        self.dragging
    }

    /// Cancels any active drag without modifying external state.
    pub fn cancel(&mut self) {
        self.dragging = false;
    }
}

/// Per-frame interaction outcome returned by [`render_sidebar_width_resizer`].
#[derive(Debug, Clone)]
pub struct SidebarResizerResult {
    /// Underlying CPUI widget [`Response`] for the vertical splitter handle.
    pub response: Response,
    /// Whether the user is currently holding and dragging the splitter handle.
    pub dragging: bool,
    /// Whether `*width` changed on this frame (drag move, double-click reset, or keyboard step).
    pub width_changed: bool,
    /// Whether a double-click reset `*width` to [`DEFAULT_SIDEBAR_OUTLINE_WIDTH`] (`236.0`).
    pub reset_to_default: bool,
    /// Whether an active drag gesture completed (pointer released) on this frame.
    pub drag_finished: bool,
}

/// Renders a compact, OmniFocus-inspired vertical width resizer handle between the left secondary
/// outline sidebar and the central task stage.
///
/// - Resting state draws a crisp 1px divider line matching `palette.outline_divider`.
/// - Hovering draws a soft accent highlight line and switches the cursor to
///   [`CursorIcon::ResizeHorizontal`].
/// - Dragging horizontally updates `*width` smoothly in real time, clamped to
///   `MIN_SIDEBAR_OUTLINE_WIDTH..=MAX_SIDEBAR_OUTLINE_WIDTH` (`180.0..=420.0`).
/// - Double-clicking resets `*width` back to [`DEFAULT_SIDEBAR_OUTLINE_WIDTH`] (`236.0`).
/// - Pressing `Escape` or right-clicking mid-drag cancels the drag and restores the starting width.
/// - Focused keyboard navigation supports `Left` / `Right` (`±16px`), `Home` (min), and `End` (max).
/// - Zero unconditional repaints: idle steady-state frames keep `repaint == false`.
pub fn render_sidebar_width_resizer(
    ui: &mut Ui<'_>,
    palette: &Palette,
    width: &mut f32,
    state: &mut SidebarResizerState,
) -> SidebarResizerResult {
    render_sidebar_width_resizer_with_bounds(
        ui,
        palette,
        width,
        state,
        MIN_SIDEBAR_OUTLINE_WIDTH,
        MAX_SIDEBAR_OUTLINE_WIDTH,
    )
}

/// Variant of [`render_sidebar_width_resizer`] accepting explicit `[min_width, max_width]` bounds
/// (still sanitized against [`MIN_SIDEBAR_OUTLINE_WIDTH`]..=[`MAX_SIDEBAR_OUTLINE_WIDTH`]).
pub fn render_sidebar_width_resizer_with_bounds(
    ui: &mut Ui<'_>,
    palette: &Palette,
    width: &mut f32,
    state: &mut SidebarResizerState,
    min_width: f32,
    max_width: f32,
) -> SidebarResizerResult {
    let min_w = clamp_sidebar_width(min_width);
    let max_w = clamp_sidebar_width(max_width).max(min_w);
    let prev_width = if width.is_finite() {
        width.clamp(min_w, max_w)
    } else {
        DEFAULT_SIDEBAR_OUTLINE_WIDTH.clamp(min_w, max_w)
    };
    if !width.is_finite() || (*width - prev_width).abs() > f32::EPSILON {
        *width = prev_width;
    }

    let input = ui.input();
    let pointer = input.pointer;
    let input_pressed = input.pressed;
    let input_down = input.down;
    let input_released = input.released;
    let input_secondary = input.secondary;
    let escape_pressed = input.keys.contains(&Key::Escape);

    let dragging_before = state.dragging;
    let divider_color = palette.outline_divider;
    let accent_color = palette.toolbar_active_fg;
    let hover_color = divider_color.mix(accent_color, 0.55);

    let resp = focusable_button_canvas(
        ui,
        SIDEBAR_RESIZER_HANDLE_WIDTH,
        Sizing::FILL,
        &[Key::Left, Key::Right, Key::Home, Key::End],
    )
    .aria_role(Role::Splitter)
    .aria_label("调整边栏宽度")
    .paint(move |p| {
        let size = p.size();
        let h = size.1.max(0.0);
        let w = size.0.max(1.0);
        let hovered = p.response().hovered();
        let active = (dragging_before && input_down) || p.response().pressed();
        let focused = p.response().focused();

        if active {
            let line_w = 2.0;
            let x = ((w - line_w) / 2.0).round();
            p.rect(Rect::new(x, 0.0, line_w, h), accent_color);
        } else if hovered || focused {
            let line_w = 2.0;
            let x = ((w - line_w) / 2.0).round();
            p.rect(Rect::new(x, 0.0, line_w, h), hover_color);
        } else {
            let line_w = 1.0;
            let x = ((w - line_w) / 2.0).floor();
            p.rect(Rect::new(x, 0.0, line_w, h), divider_color);
        }
    });

    let mut reset_to_default = false;
    let mut drag_finished = false;
    let double_clicked = resp.double_clicked();

    // 1. Double-click resets immediately to the default outline width (`236.0`).
    if double_clicked {
        state.dragging = false;
        *width = DEFAULT_SIDEBAR_OUTLINE_WIDTH.clamp(min_w, max_w);
        reset_to_default = true;
    } else if state.dragging {
        // 2. Active drag continuation, cancel, or release.
        if escape_pressed || input_secondary {
            *width = state.drag_start_width.clamp(min_w, max_w);
            state.dragging = false;
        } else if input_down && !input_released {
            if let Some((px, _)) = pointer {
                let delta_x = px - state.drag_start_x;
                *width = (state.drag_start_width + delta_x).clamp(min_w, max_w);
            }
        } else {
            if let Some((px, _)) = pointer {
                let delta_x = px - state.drag_start_x;
                *width = (state.drag_start_width + delta_x).clamp(min_w, max_w);
            }
            state.dragging = false;
            drag_finished = true;
        }
    } else if input_pressed
        && resp.hovered()
        && let Some((px, _)) = pointer
    {
        // 3. Begin drag on primary pointer press over the handle.
        state.dragging = true;
        state.drag_start_x = px;
        state.drag_start_width = *width;
    }

    // 4. Keyboard accessibility when the splitter holds focus.
    if !state.dragging && !double_clicked {
        if ui.key_pressed_on(&resp, Key::Left) {
            *width = (*width - SIDEBAR_RESIZER_KEY_STEP).clamp(min_w, max_w);
        }
        if ui.key_pressed_on(&resp, Key::Right) {
            *width = (*width + SIDEBAR_RESIZER_KEY_STEP).clamp(min_w, max_w);
        }
        if ui.key_pressed_on(&resp, Key::Home) {
            *width = min_w;
        }
        if ui.key_pressed_on(&resp, Key::End) {
            *width = max_w;
        }
    }

    if resp.hovered() || state.dragging {
        ui.set_cursor(CursorIcon::ResizeHorizontal);
    }
    if !state.dragging {
        ui.tooltip(&resp, "拖动调整边栏宽度 · 双击恢复默认");
    }

    let width_changed = (*width - prev_width).abs() > f32::EPSILON;
    SidebarResizerResult {
        response: resp,
        dragging: state.dragging,
        width_changed,
        reset_to_default,
        drag_finished,
    }
}

// ---------------------------------------------------------------------------
// 6. Unit & CPUI Offscreen Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::time::{Duration, Instant};

    use chrono::NaiveDate;
    use cpui::accesskit::Role;
    use cpui::{App, Context, CursorIcon, Key, Offscreen, Rect, Theme, Ui};
    use fovea_core::{
        Folder, Perspective, Project, ProjectStatus, ProjectSummary, ProjectType, SortOrder,
        Storage, Tag, TagStatus, TagSummary, UtcTimestamp,
    };
    use uuid::Uuid;

    use super::{
        DEFAULT_INSPECTOR_WIDTH, DEFAULT_SHOW_INSPECTOR, DEFAULT_SHOW_SIDEBAR,
        DEFAULT_SIDEBAR_OUTLINE_WIDTH, DrawerToggleIntent, FORECAST_KEY_FUTURE, FORECAST_KEY_PAST,
        LayoutPersistTracker, MAX_INSPECTOR_WIDTH, MAX_NAV_HISTORY, MAX_SIDEBAR_OUTLINE_WIDTH,
        MIN_INSPECTOR_WIDTH, MIN_SIDEBAR_OUTLINE_WIDTH, NavTargetSnapshot, NavigationHistory,
        NavigationLocation, PerspectiveNavTarget, SETTING_UI_INSPECTOR_WIDTH,
        SETTING_UI_SHOW_INSPECTOR, SETTING_UI_SHOW_SIDEBAR, SETTING_UI_SIDEBAR_WIDTH,
        SIDEBAR_RESIZER_HANDLE_WIDTH, SIDEBAR_RESIZER_KEY_STEP, SidebarResizerState,
        ToolbarPanelToggleStates, WorkspaceLayoutPrefs, clamp_inspector_width, clamp_sidebar_width,
        drawer_layout_target_open, forecast_day_key_to_filter, forecast_filter_to_day_key,
        is_location_target_valid, load_workspace_layout_prefs, render_sidebar_width_resizer,
        sanitize_location, save_workspace_layout_prefs, toolbar_inspector_button_active,
        toolbar_panel_toggle_states, toolbar_panel_toggle_states_from_prefs,
        toolbar_sidebar_button_active,
    };
    use crate::drawer::{DrawerLayout, DrawerSide};
    use crate::forecast_ui::ForecastFilterSelection;
    use crate::perspective_ui::PerspectiveSelection;
    use crate::theme::{Palette, fovea_dark_theme, fovea_light_theme};
    use crate::views::BuiltInView;

    // -----------------------------------------------------------------------
    // Navigation history tests
    // -----------------------------------------------------------------------

    #[test]
    fn nav_history_back_and_forward_within_same_view_projects_a_b_c() {
        let proj_a = Uuid::new_v4();
        let proj_b = Uuid::new_v4();
        let proj_c = Uuid::new_v4();

        let mut history = NavigationHistory::new(NavigationLocation::for_project(proj_a));
        assert!(!history.can_go_back());
        assert!(!history.can_go_forward());
        assert_eq!(history.current(), &NavigationLocation::for_project(proj_a));

        assert!(history.record_visit(NavigationLocation::for_project(proj_b)));
        assert!(history.record_visit(NavigationLocation::for_project(proj_c)));
        assert_eq!(history.len(), 3);
        assert!(history.can_go_back());
        assert!(!history.can_go_forward());

        // Step back: C -> B -> A -> None.
        assert_eq!(
            history.go_back(),
            Some(NavigationLocation::for_project(proj_b))
        );
        assert!(history.can_go_back());
        assert!(history.can_go_forward());
        assert_eq!(
            history.go_back(),
            Some(NavigationLocation::for_project(proj_a))
        );
        assert!(!history.can_go_back());
        assert!(history.can_go_forward());
        assert_eq!(history.go_back(), None);

        // Step forward: A -> B -> C -> None.
        assert_eq!(
            history.go_forward(),
            Some(NavigationLocation::for_project(proj_b))
        );
        assert_eq!(
            history.go_forward(),
            Some(NavigationLocation::for_project(proj_c))
        );
        assert!(!history.can_go_forward());
        assert_eq!(history.go_forward(), None);
    }

    #[test]
    fn nav_history_preserves_perspectives_tags_forecast_and_quick_open_jumps() {
        let persp_a = Uuid::new_v4();
        let persp_b = Uuid::new_v4();
        let tag_work = Uuid::new_v4();
        let folder_q4 = Uuid::new_v4();

        let mut history = NavigationHistory::default();
        assert_eq!(
            history.current(),
            &NavigationLocation::root(BuiltInView::Inbox)
        );

        // Perspective BuiltIn -> Custom A -> Custom B -> Quick Open jump to Tag -> Folder -> Forecast day.
        assert!(history.record_visit(NavigationLocation::for_perspective(
            PerspectiveNavTarget::BuiltInTodayDoable
        )));
        assert!(history.record_visit(NavigationLocation::for_perspective(
            PerspectiveNavTarget::Custom(persp_a)
        )));
        assert!(history.record_visit(NavigationLocation::for_perspective(
            PerspectiveNavTarget::Custom(persp_b)
        )));
        assert!(history.record_visit(NavigationLocation::for_tag(tag_work)));
        assert!(history.record_visit(NavigationLocation::for_folder(folder_q4)));
        assert!(history.record_visit(NavigationLocation::for_forecast_day("2026-12-08")));

        assert_eq!(history.len(), 7);
        assert_eq!(
            history.go_back(),
            Some(NavigationLocation::for_folder(folder_q4))
        );
        assert_eq!(
            history.go_back(),
            Some(NavigationLocation::for_tag(tag_work))
        );
        assert_eq!(
            history.go_back(),
            Some(NavigationLocation::for_perspective(
                PerspectiveNavTarget::Custom(persp_b)
            ))
        );
        assert_eq!(
            history.go_back(),
            Some(NavigationLocation::for_perspective(
                PerspectiveNavTarget::Custom(persp_a)
            ))
        );
        assert_eq!(
            history.go_back(),
            Some(NavigationLocation::for_perspective(
                PerspectiveNavTarget::BuiltInTodayDoable
            ))
        );
        assert_eq!(
            history.go_back(),
            Some(NavigationLocation::root(BuiltInView::Inbox))
        );

        // Verify PerspectiveNavTarget <-> PerspectiveSelection conversion symmetry.
        let sel = PerspectiveSelection::Custom(persp_a);
        let nav: PerspectiveNavTarget = sel.into();
        assert_eq!(nav.custom_id(), Some(persp_a));
        assert!(!nav.is_built_in());
        assert_eq!(PerspectiveSelection::from(nav), sel);
        assert!(PerspectiveNavTarget::BuiltInTodayDoable.is_built_in());
    }

    #[test]
    fn nav_history_truncates_forward_branch_on_new_visit() {
        let p1 = Uuid::new_v4();
        let p2 = Uuid::new_v4();
        let p3 = Uuid::new_v4();
        let p4 = Uuid::new_v4();

        let mut history = NavigationHistory::new(NavigationLocation::for_project(p1));
        history.record_visit(NavigationLocation::for_project(p2));
        history.record_visit(NavigationLocation::for_project(p3));
        assert_eq!(history.go_back(), Some(NavigationLocation::for_project(p2)));
        assert!(history.can_go_forward());

        // Visiting p4 from mid-history truncates p3.
        assert!(history.record_visit(NavigationLocation::for_project(p4)));
        assert!(!history.can_go_forward());
        assert_eq!(
            history.entries(),
            &[
                NavigationLocation::for_project(p1),
                NavigationLocation::for_project(p2),
                NavigationLocation::for_project(p4),
            ]
        );
    }

    #[test]
    fn nav_history_deduplicates_consecutive_identical_visits_after_normalization() {
        let proj = Uuid::new_v4();
        let stray_tag = Uuid::new_v4();

        let mut history = NavigationHistory::new(NavigationLocation::for_project(proj));
        assert!(!history.record_visit(NavigationLocation::for_project(proj)));
        // A location with stale unrelated fields normalizes to the same Projects coordinate.
        let noisy = NavigationLocation {
            view: BuiltInView::Projects,
            completed_archive: false,
            project_id: Some(proj),
            folder_id: None,
            tag_id: Some(stray_tag),
            perspective_target: Some(PerspectiveNavTarget::BuiltInTodayDoable),
            forecast_day_key: Some("  ".to_string()),
        };
        assert!(!history.record_visit(noisy));
        assert_eq!(history.len(), 1);

        // Blank forecast day key normalizes to Forecast root (`None`).
        assert!(history.record_visit(NavigationLocation::for_forecast_day("   ")));
        assert_eq!(
            history.current(),
            &NavigationLocation::root(BuiltInView::Forecast)
        );
        assert!(!history.record_visit(NavigationLocation::root(BuiltInView::Forecast)));
        assert_eq!(history.len(), 2);
    }

    #[test]
    fn nav_history_evicts_oldest_entries_beyond_capacity() {
        let mut history = NavigationHistory::default();
        assert_eq!(history.capacity(), MAX_NAV_HISTORY);

        let ids: Vec<Uuid> = (0..(MAX_NAV_HISTORY + 16))
            .map(|_| Uuid::new_v4())
            .collect();
        for &id in &ids {
            assert!(history.record_visit(NavigationLocation::for_project(id)));
        }

        assert_eq!(history.len(), MAX_NAV_HISTORY);
        assert_eq!(history.cursor(), MAX_NAV_HISTORY - 1);
        assert_eq!(
            history.current(),
            &NavigationLocation::for_project(*ids.last().unwrap())
        );
        // Oldest surviving entry is ids[16].
        assert_eq!(
            history.entries().first(),
            Some(&NavigationLocation::for_project(ids[16]))
        );

        let mut back_steps = 0;
        while history.go_back().is_some() {
            back_steps += 1;
        }
        assert_eq!(back_steps, MAX_NAV_HISTORY - 1);
        assert_eq!(history.current(), &NavigationLocation::for_project(ids[16]));
    }

    #[test]
    fn sanitize_location_and_self_healing_back_forward_recover_from_deleted_targets() {
        let proj_a = Uuid::new_v4();
        let proj_b = Uuid::new_v4();
        let folder_alive = Uuid::new_v4();
        let folder_dead = Uuid::new_v4();
        let tag_dead = Uuid::new_v4();
        let persp_dead = Uuid::new_v4();

        let registry = NavTargetSnapshot::new()
            .with_project(proj_b)
            .with_folder(folder_alive);

        // Deleted project without folder -> Projects root ("全部项目").
        assert_eq!(
            sanitize_location(&NavigationLocation::for_project(proj_a), &registry),
            NavigationLocation::for_all_projects()
        );
        assert!(!is_location_target_valid(
            &NavigationLocation::for_project(proj_a),
            &registry
        ));

        // Deleted project inside a still-living folder -> falls back to the surviving folder!
        assert_eq!(
            sanitize_location(
                &NavigationLocation::for_project_in_folder(proj_a, Some(folder_alive)),
                &registry
            ),
            NavigationLocation::for_folder(folder_alive)
        );

        // Deleted folder -> Projects root.
        assert_eq!(
            sanitize_location(&NavigationLocation::for_folder(folder_dead), &registry),
            NavigationLocation::for_all_projects()
        );

        // Deleted tag -> Tags root ("全部标签").
        assert_eq!(
            sanitize_location(&NavigationLocation::for_tag(tag_dead), &registry),
            NavigationLocation::for_all_tags()
        );

        // Deleted custom perspective -> BuiltInTodayDoable.
        assert_eq!(
            sanitize_location(
                &NavigationLocation::for_perspective(PerspectiveNavTarget::Custom(persp_dead)),
                &registry
            ),
            NavigationLocation::for_perspective(PerspectiveNavTarget::BuiltInTodayDoable)
        );

        // Case 1: `[DeletedProjA, ProjB]` -> stepping back from ProjB degrades cleanly to Projects root.
        let mut h1 = NavigationHistory::new(NavigationLocation::for_project(proj_a));
        h1.record_visit(NavigationLocation::for_project(proj_b));
        let landed = h1.go_back_sanitized(&registry);
        assert_eq!(landed, Some(NavigationLocation::for_all_projects()));
        assert_eq!(h1.current(), &NavigationLocation::for_all_projects());
        assert_eq!(
            h1.go_forward_sanitized(&registry),
            Some(NavigationLocation::for_project(proj_b))
        );

        // Case 2: `[Inbox, DeletedProjA, ProjectsRoot]` -> stepping back from ProjectsRoot skips
        // the degraded duplicate ProjectsRoot and lands directly on Inbox without stalling!
        let mut h2 = NavigationHistory::new(NavigationLocation::root(BuiltInView::Inbox));
        h2.record_visit(NavigationLocation::for_project(proj_a));
        h2.record_visit(NavigationLocation::for_all_projects());
        let jumped = h2.go_back_sanitized(&registry);
        assert_eq!(jumped, Some(NavigationLocation::root(BuiltInView::Inbox)));

        // Case 3: `sanitize_all` compacts duplicates and preserves cursor cleanly.
        let mut h3 = NavigationHistory::new(NavigationLocation::root(BuiltInView::Inbox));
        h3.record_visit(NavigationLocation::for_project(proj_a));
        h3.record_visit(NavigationLocation::for_folder(folder_dead));
        h3.record_visit(NavigationLocation::for_project(proj_b));
        h3.sanitize_all(&registry);
        assert_eq!(
            h3.entries(),
            &[
                NavigationLocation::root(BuiltInView::Inbox),
                NavigationLocation::for_all_projects(),
                NavigationLocation::for_project(proj_b),
            ]
        );
        assert_eq!(h3.current(), &NavigationLocation::for_project(proj_b));
    }

    #[test]
    fn nav_target_snapshot_from_workspace_ignores_soft_deleted_entities() {
        let now = UtcTimestamp::parse("2026-12-08T08:00:00.000Z").expect("valid utc timestamp");
        let active_proj_id = Uuid::new_v4();
        let deleted_proj_id = Uuid::new_v4();
        let active_folder_id = Uuid::new_v4();
        let deleted_folder_id = Uuid::new_v4();
        let active_tag_id = Uuid::new_v4();
        let deleted_tag_id = Uuid::new_v4();
        let active_persp_id = Uuid::new_v4();
        let deleted_persp_id = Uuid::new_v4();

        let make_proj = |id, deleted: Option<UtcTimestamp>| ProjectSummary {
            project: Project {
                id,
                title: "P".to_string(),
                note: None,
                folder_id: None,
                sort_key: "a0".to_string(),
                project_type: ProjectType::Parallel,
                status: ProjectStatus::Active,
                flagged: false,
                defer_at: None,
                planned_at: None,
                due_at: None,
                review_interval_days: None,
                last_reviewed_at: None,
                next_review_at: None,
                completed_at: None,
                dropped_at: None,
                auto_complete: false,
                created_at: now.clone(),
                modified_at: now.clone(),
                deleted_at: deleted,
            },
            remaining_task_count: 0,
            due_soon_days: 2,
        };
        let make_folder = |id, deleted: Option<UtcTimestamp>| Folder {
            id,
            title: "F".to_string(),
            parent_folder_id: None,
            sort_key: "a0".to_string(),
            created_at: now.clone(),
            modified_at: now.clone(),
            deleted_at: deleted,
        };
        let make_tag = |id, deleted: Option<UtcTimestamp>| TagSummary {
            tag: Tag {
                id,
                title: "T".to_string(),
                parent_tag_id: None,
                sort_key: "a0".to_string(),
                status: TagStatus::Active,
                children_mutually_exclusive: false,
                created_at: now.clone(),
                modified_at: now.clone(),
                deleted_at: deleted,
            },
            active_task_count: 0,
        };
        let make_persp = |id, deleted: Option<UtcTimestamp>| Perspective {
            id,
            title: "Persp".to_string(),
            icon: None,
            sort_key: "a0".to_string(),
            filter_rules_json: "{}".to_string(),
            group_by: None,
            sort_by: None,
            sort_order: SortOrder::Asc,
            created_at: now.clone(),
            modified_at: now.clone(),
            deleted_at: deleted,
        };

        let snapshot = NavTargetSnapshot::from_workspace(
            &[
                make_proj(active_proj_id, None),
                make_proj(deleted_proj_id, Some(now.clone())),
            ],
            &[
                make_folder(active_folder_id, None),
                make_folder(deleted_folder_id, Some(now.clone())),
            ],
            &[
                make_tag(active_tag_id, None),
                make_tag(deleted_tag_id, Some(now.clone())),
            ],
            &[
                make_persp(active_persp_id, None),
                make_persp(deleted_persp_id, Some(now.clone())),
            ],
        );

        assert!(is_location_target_valid(
            &NavigationLocation::for_project(active_proj_id),
            &snapshot
        ));
        assert!(!is_location_target_valid(
            &NavigationLocation::for_project(deleted_proj_id),
            &snapshot
        ));
        assert!(is_location_target_valid(
            &NavigationLocation::for_folder(active_folder_id),
            &snapshot
        ));
        assert!(!is_location_target_valid(
            &NavigationLocation::for_folder(deleted_folder_id),
            &snapshot
        ));
        assert!(is_location_target_valid(
            &NavigationLocation::for_tag(active_tag_id),
            &snapshot
        ));
        assert!(!is_location_target_valid(
            &NavigationLocation::for_tag(deleted_tag_id),
            &snapshot
        ));
        assert!(is_location_target_valid(
            &NavigationLocation::for_perspective(PerspectiveNavTarget::Custom(active_persp_id)),
            &snapshot
        ));
        assert!(!is_location_target_valid(
            &NavigationLocation::for_perspective(PerspectiveNavTarget::Custom(deleted_persp_id)),
            &snapshot
        ));
    }

    #[test]
    fn forecast_day_key_round_trips_all_filter_variants() {
        assert_eq!(
            forecast_filter_to_day_key(ForecastFilterSelection::All),
            None
        );
        assert_eq!(
            forecast_filter_to_day_key(ForecastFilterSelection::PastOverdue),
            Some(FORECAST_KEY_PAST.to_string())
        );
        assert_eq!(
            forecast_filter_to_day_key(ForecastFilterSelection::Future),
            Some(FORECAST_KEY_FUTURE.to_string())
        );
        let d = NaiveDate::from_ymd_opt(2026, 12, 8).unwrap();
        assert_eq!(
            forecast_filter_to_day_key(ForecastFilterSelection::Day(d)),
            Some("2026-12-08".to_string())
        );

        assert_eq!(
            forecast_day_key_to_filter(None),
            ForecastFilterSelection::All
        );
        assert_eq!(
            forecast_day_key_to_filter(Some("past")),
            ForecastFilterSelection::PastOverdue
        );
        assert_eq!(
            forecast_day_key_to_filter(Some("FUTURE")),
            ForecastFilterSelection::Future
        );
        assert_eq!(
            forecast_day_key_to_filter(Some("2026-12-08")),
            ForecastFilterSelection::Day(d)
        );
        assert_eq!(
            forecast_day_key_to_filter(Some("not-a-date")),
            ForecastFilterSelection::All
        );
    }

    // -----------------------------------------------------------------------
    // SQLite layout preference persistence & zero-churn tracker tests
    // -----------------------------------------------------------------------

    #[test]
    fn layout_prefs_sqlite_defaults_and_round_trip_persistence() {
        let mut storage = Storage::open_in_memory().expect("open in-memory storage");

        let defaults = load_workspace_layout_prefs(&storage);
        assert_eq!(defaults, WorkspaceLayoutPrefs::default());
        assert_eq!(defaults.show_sidebar, DEFAULT_SHOW_SIDEBAR);
        assert_eq!(defaults.show_inspector, DEFAULT_SHOW_INSPECTOR);
        assert_eq!(
            defaults.sidebar_outline_width,
            DEFAULT_SIDEBAR_OUTLINE_WIDTH
        );
        assert_eq!(defaults.inspector_width, DEFAULT_INSPECTOR_WIDTH);

        let custom = WorkspaceLayoutPrefs {
            show_sidebar: false,
            show_inspector: true,
            sidebar_outline_width: 312.5,
            inspector_width: 428.0,
        };
        save_workspace_layout_prefs(&mut storage, custom).expect("save layout prefs");

        let reloaded = load_workspace_layout_prefs(&storage);
        assert_eq!(reloaded, custom);
    }

    #[test]
    fn layout_prefs_clamps_invalid_corrupted_and_out_of_range_values() {
        let mut storage = Storage::open_in_memory().expect("open in-memory storage");

        // Case 1: Too small widths & invalid booleans -> safe clamp & default booleans.
        storage
            .set_setting_string(SETTING_UI_SHOW_SIDEBAR, "corrupted_bool")
            .unwrap();
        storage
            .set_setting_string(SETTING_UI_SHOW_INSPECTOR, "false")
            .unwrap();
        storage
            .set_setting_string(SETTING_UI_SIDEBAR_WIDTH, "42.0")
            .unwrap();
        storage
            .set_setting_string(SETTING_UI_INSPECTOR_WIDTH, "-999.0")
            .unwrap();

        let loaded1 = load_workspace_layout_prefs(&storage);
        assert!(loaded1.show_sidebar);
        assert!(!loaded1.show_inspector);
        assert_eq!(loaded1.sidebar_outline_width, MIN_SIDEBAR_OUTLINE_WIDTH);
        assert_eq!(loaded1.inspector_width, MIN_INSPECTOR_WIDTH);

        // Case 2: Huge widths -> clamped to max.
        storage
            .set_setting_string(SETTING_UI_SIDEBAR_WIDTH, "9999.0")
            .unwrap();
        storage
            .set_setting_string(SETTING_UI_INSPECTOR_WIDTH, "8888.0")
            .unwrap();
        let loaded2 = load_workspace_layout_prefs(&storage);
        assert_eq!(loaded2.sidebar_outline_width, MAX_SIDEBAR_OUTLINE_WIDTH);
        assert_eq!(loaded2.inspector_width, MAX_INSPECTOR_WIDTH);

        // Case 3: Non-finite / garbage strings -> fall back to defaults without panicking.
        storage
            .set_setting_string(SETTING_UI_SIDEBAR_WIDTH, "NaN")
            .unwrap();
        storage
            .set_setting_string(SETTING_UI_INSPECTOR_WIDTH, "inf")
            .unwrap();
        let loaded3 = load_workspace_layout_prefs(&storage);
        assert_eq!(loaded3.sidebar_outline_width, DEFAULT_SIDEBAR_OUTLINE_WIDTH);
        assert_eq!(loaded3.inspector_width, DEFAULT_INSPECTOR_WIDTH);

        // Direct clamp helper checks.
        assert_eq!(clamp_sidebar_width(f32::NAN), DEFAULT_SIDEBAR_OUTLINE_WIDTH);
        assert_eq!(
            clamp_sidebar_width(f32::INFINITY),
            DEFAULT_SIDEBAR_OUTLINE_WIDTH
        );
        assert_eq!(
            clamp_inspector_width(f32::NEG_INFINITY),
            DEFAULT_INSPECTOR_WIDTH
        );
    }

    #[test]
    fn layout_persist_tracker_skips_writes_during_drag_flushes_once_on_release_and_zero_sql_in_steady_state()
     {
        let mut storage = Storage::open_in_memory().expect("open in-memory storage");
        let (mut tracker, mut prefs) = LayoutPersistTracker::load(&storage);

        let changes_before_drag = storage.connection().total_changes();

        // Simulate 25 continuous drag frames with `pointer_down == true`: ZERO SQL writes allowed!
        for step in 1..=25 {
            prefs.sidebar_outline_width = DEFAULT_SIDEBAR_OUTLINE_WIDTH + (step as f32) * 3.0;
            prefs.inspector_width = DEFAULT_INSPECTOR_WIDTH + (step as f32) * 2.0;
            let report = tracker
                .sync(&mut storage, prefs, true)
                .expect("drag frame sync");
            assert_eq!(report.writes_performed, 0);
            assert!(report.diff.is_empty());
        }
        assert_eq!(
            storage.connection().total_changes(),
            changes_before_drag,
            "SQLite must observe zero writes while dragging"
        );
        assert_eq!(tracker.total_writes(), 0);

        // Pointer released -> single deduplicated write for each changed width.
        let release_report = tracker
            .sync(&mut storage, prefs, false)
            .expect("release sync");
        assert_eq!(release_report.writes_performed, 2);
        assert!(release_report.diff.write_sidebar_width);
        assert!(release_report.diff.write_inspector_width);
        assert!(!release_report.diff.write_show_sidebar);
        assert!(!release_report.diff.write_show_inspector);
        assert_eq!(tracker.total_writes(), 2);

        let changes_after_release = storage.connection().total_changes();
        assert_eq!(changes_after_release - changes_before_drag, 2);

        // Sub-threshold jitter (< 0.5px) must NOT trigger writes.
        let mut jittered = prefs;
        jittered.sidebar_outline_width += 0.25;
        jittered.inspector_width -= 0.4;
        let jitter_report = tracker
            .sync(&mut storage, jittered, false)
            .expect("jitter sync");
        assert_eq!(jitter_report.writes_performed, 0);

        // 30 consecutive steady-state frames -> literally 0 SQL writes.
        for _ in 0..30 {
            let idle_report = tracker.sync(&mut storage, prefs, false).expect("idle sync");
            assert_eq!(idle_report.writes_performed, 0);
        }
        assert_eq!(
            storage.connection().total_changes(),
            changes_after_release,
            "30 steady-state frames must produce 0 SQL writes"
        );

        // Verify persisted values survive reload.
        let reloaded = load_workspace_layout_prefs(&storage);
        assert_eq!(reloaded.sidebar_outline_width, 311.0);
        assert_eq!(reloaded.inspector_width, 360.0);
    }

    #[test]
    fn layout_persist_tracker_persists_toggles_immediately_and_deduplicates() {
        let mut storage = Storage::open_in_memory().expect("open in-memory storage");
        let (mut tracker, mut prefs) = LayoutPersistTracker::load(&storage);

        // Flip sidebar off -> single immediate write.
        prefs.show_sidebar = false;
        let r1 = tracker.sync(&mut storage, prefs, false).unwrap();
        assert_eq!(r1.writes_performed, 1);
        assert!(r1.diff.write_show_sidebar);

        // Calling sync again without changes -> 0 writes.
        let r2 = tracker.sync(&mut storage, prefs, false).unwrap();
        assert_eq!(r2.writes_performed, 0);

        // Flip inspector off while dragging -> discrete toggle still persists immediately,
        // while a concurrent width change stays deferred until release.
        prefs.show_inspector = false;
        prefs.sidebar_outline_width = 280.0;
        let r3 = tracker.sync(&mut storage, prefs, true).unwrap();
        assert_eq!(r3.writes_performed, 1);
        assert!(r3.diff.write_show_inspector);
        assert!(!r3.diff.write_sidebar_width);

        // Flush on shutdown writes the deferred width once.
        let r4 = tracker.flush(&mut storage, prefs).unwrap();
        assert_eq!(r4.writes_performed, 1);
        assert!(r4.diff.write_sidebar_width);

        let reloaded = load_workspace_layout_prefs(&storage);
        assert!(!reloaded.show_sidebar);
        assert!(!reloaded.show_inspector);
        assert_eq!(reloaded.sidebar_outline_width, 280.0);
    }

    // -----------------------------------------------------------------------
    // Toolbar active-state helper tests
    // -----------------------------------------------------------------------

    #[test]
    fn toolbar_panel_toggle_states_reflect_immediate_drawer_intent() {
        let mut sidebar = DrawerToggleIntent::new(true);
        let mut inspector = DrawerToggleIntent::new(true);

        assert_eq!(
            toolbar_panel_toggle_states(sidebar.target_open(), inspector.target_open()),
            ToolbarPanelToggleStates {
                sidebar_active: true,
                inspector_active: true,
            }
        );

        // Clicking inspector toggles intent immediately -> toolbar button extinguishes immediately
        // even while the closing drawer animation is still mid-flight (`progress == 0.65`).
        assert!(!inspector.toggle());
        let mid_closing =
            DrawerLayout::compute(0.65, inspector.target_open(), 310.0, DrawerSide::Right);
        assert!(mid_closing.mounted);
        assert!(mid_closing.closing);
        assert!(!drawer_layout_target_open(&mid_closing));
        assert!(!toolbar_inspector_button_active(inspector.target_open()));

        // Re-opening mid-flight lights up immediately even at `progress == 0.15`.
        inspector.set_open(true);
        let mid_opening =
            DrawerLayout::compute(0.15, inspector.target_open(), 310.0, DrawerSide::Right);
        assert!(mid_opening.mounted);
        assert!(!mid_opening.closing);
        assert!(drawer_layout_target_open(&mid_opening));
        assert!(toolbar_inspector_button_active(inspector.target_open()));

        // Toggling sidebar off immediately extinguishes sidebar button.
        assert!(!sidebar.toggle());
        assert!(!toolbar_sidebar_button_active(sidebar.target_open()));

        let prefs = WorkspaceLayoutPrefs {
            show_sidebar: false,
            show_inspector: true,
            ..WorkspaceLayoutPrefs::default()
        };
        assert_eq!(
            toolbar_panel_toggle_states_from_prefs(&prefs),
            ToolbarPanelToggleStates {
                sidebar_active: false,
                inspector_active: true,
            }
        );
    }

    // -----------------------------------------------------------------------
    // CPUI Offscreen tests for `render_sidebar_width_resizer`
    // -----------------------------------------------------------------------

    struct ResizerTestHarness {
        storage: Storage,
        tracker: LayoutPersistTracker,
        prefs: WorkspaceLayoutPrefs,
        resizer_state: SidebarResizerState,
        last_handle_rect: Rect,
        last_dragging: bool,
        frame_width_changed: bool,
        frame_reset_to_default: bool,
        frame_drag_finished: bool,
        frame_writes: usize,
    }

    impl ResizerTestHarness {
        fn new(initial_width: f32) -> Self {
            let mut storage = Storage::open_in_memory().expect("in-memory storage");
            let initial = WorkspaceLayoutPrefs {
                sidebar_outline_width: clamp_sidebar_width(initial_width),
                ..WorkspaceLayoutPrefs::default()
            };
            save_workspace_layout_prefs(&mut storage, initial).expect("seed prefs");
            let (tracker, prefs) = LayoutPersistTracker::load(&storage);
            Self {
                storage,
                tracker,
                prefs,
                resizer_state: SidebarResizerState::new(),
                last_handle_rect: Rect::default(),
                last_dragging: false,
                frame_width_changed: false,
                frame_reset_to_default: false,
                frame_drag_finished: false,
                frame_writes: 0,
            }
        }

        fn clear_frame_events(&mut self) {
            self.frame_width_changed = false;
            self.frame_reset_to_default = false;
            self.frame_drag_finished = false;
            self.frame_writes = 0;
        }

        fn handle_center(&self) -> (f32, f32) {
            (
                self.last_handle_rect.x + self.last_handle_rect.w / 2.0,
                self.last_handle_rect.y + self.last_handle_rect.h / 2.0,
            )
        }
    }

    impl App for ResizerTestHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            let palette = Palette::from_theme(&ui.theme());
            let mut resizer_out = None;

            ui.row().fill().bg(palette.stage_bg).children(|ui| {
                ui.column()
                    .w(self.prefs.sidebar_outline_width)
                    .h_fill()
                    .bg(palette.outline_bg)
                    .children(|ui| {
                        ui.text("项目大纲");
                    });

                resizer_out = Some(render_sidebar_width_resizer(
                    ui,
                    &palette,
                    &mut self.prefs.sidebar_outline_width,
                    &mut self.resizer_state,
                ));

                ui.column().fill().bg(palette.stage_bg).children(|ui| {
                    ui.text("主任务列表");
                });
            });

            if let Some(res) = resizer_out {
                self.last_handle_rect = res.response.rect();
                self.last_dragging = res.dragging;
                self.frame_width_changed |= res.width_changed;
                self.frame_reset_to_default |= res.reset_to_default;
                self.frame_drag_finished |= res.drag_finished;
            }

            let pointer_down = ui.input().down || self.resizer_state.is_dragging();
            let report = self
                .tracker
                .sync(&mut self.storage, self.prefs, pointer_down)
                .expect("tracker sync");
            self.frame_writes += report.writes_performed;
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

    #[test]
    fn offscreen_sidebar_resizer_drag_changes_width_clamps_and_persists_only_on_release() {
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(960.0, 600.0, 1.0).expect("offscreen init");
        let mut app = ResizerTestHarness::new(DEFAULT_SIDEBAR_OUTLINE_WIDTH);
        settle_frames(&mut ctx, &mut target, &mut app);

        // Accessibility role & handle geometry sanity.
        assert_eq!(app.last_handle_rect.w, SIDEBAR_RESIZER_HANDLE_WIDTH);
        let a11y = ctx.accessibility();
        assert!(
            a11y.nodes
                .iter()
                .any(|(_, n)| n.role() == Role::Splitter && n.label() == Some("调整边栏宽度"))
        );

        let t0 = Instant::now();
        let (hx, hy) = app.handle_center();

        // 1. Hover handle -> resize cursor.
        ctx.input.pointer = Some((hx, hy));
        ctx.input.time = Some(t0);
        let hover_out = ctx.frame(&mut target, &mut app);
        assert_eq!(hover_out.cursor, CursorIcon::ResizeHorizontal);
        assert!(!app.last_dragging);

        let changes_before_drag = app.storage.connection().total_changes();

        // 2. Press handle -> enters dragging state, zero SQL writes.
        app.clear_frame_events();
        ctx.input.pointer = Some((hx, hy));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.input.time = Some(t0 + Duration::from_millis(16));
        let press_out = ctx.frame(&mut target, &mut app);
        assert!(app.last_dragging);
        assert_eq!(press_out.cursor, CursorIcon::ResizeHorizontal);
        assert_eq!(app.frame_writes, 0);

        // 3. Drag +64px -> width updates live to 300.0, still zero SQL writes.
        app.clear_frame_events();
        ctx.input.pointer = Some((hx + 64.0, hy));
        ctx.input.down = true;
        ctx.input.time = Some(t0 + Duration::from_millis(32));
        let drag_out = ctx.frame(&mut target, &mut app);
        assert_eq!(app.prefs.sidebar_outline_width, 300.0);
        assert!(app.last_dragging);
        assert!(app.frame_width_changed);
        assert_eq!(drag_out.cursor, CursorIcon::ResizeHorizontal);
        assert_eq!(app.frame_writes, 0);

        // 4. Drag way past max -> clamped to 420.0.
        app.clear_frame_events();
        ctx.input.pointer = Some((hx + 500.0, hy));
        ctx.input.down = true;
        ctx.input.time = Some(t0 + Duration::from_millis(48));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.prefs.sidebar_outline_width, MAX_SIDEBAR_OUTLINE_WIDTH);
        assert_eq!(app.frame_writes, 0);

        // 5. Drag way below min -> clamped to 180.0.
        app.clear_frame_events();
        ctx.input.pointer = Some((hx - 500.0, hy));
        ctx.input.down = true;
        ctx.input.time = Some(t0 + Duration::from_millis(64));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.prefs.sidebar_outline_width, MIN_SIDEBAR_OUTLINE_WIDTH);
        assert_eq!(app.frame_writes, 0);

        // Verify SQLite still saw 0 writes across the entire drag!
        assert_eq!(
            app.storage.connection().total_changes(),
            changes_before_drag
        );

        // 6. Drag to +44px (280.0) and release -> single SQL write persists 280.0.
        app.clear_frame_events();
        ctx.input.pointer = Some((hx + 44.0, hy));
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.input.time = Some(t0 + Duration::from_millis(80));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.prefs.sidebar_outline_width, 280.0);
        assert!(!app.last_dragging);
        assert!(app.frame_drag_finished);
        assert_eq!(app.frame_writes, 1);
        assert_eq!(
            app.storage.connection().total_changes() - changes_before_drag,
            1
        );
        assert_eq!(
            load_workspace_layout_prefs(&app.storage).sidebar_outline_width,
            280.0
        );
    }

    #[test]
    fn offscreen_sidebar_resizer_double_click_resets_to_default_width() {
        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(960.0, 600.0, 1.0).expect("offscreen init");
        let mut app = ResizerTestHarness::new(340.0);
        settle_frames(&mut ctx, &mut target, &mut app);

        assert_eq!(app.prefs.sidebar_outline_width, 340.0);
        let pt = app.handle_center();
        let t0 = Instant::now();

        // Double-click the vertical splitter handle -> resets to 236.0 and persists once.
        app.clear_frame_events();
        click_point(&mut ctx, &mut target, &mut app, pt, t0);
        click_point(
            &mut ctx,
            &mut target,
            &mut app,
            pt,
            t0 + Duration::from_millis(80),
        );

        assert!(app.frame_reset_to_default);
        assert!(!app.last_dragging);
        assert_eq!(
            app.prefs.sidebar_outline_width,
            DEFAULT_SIDEBAR_OUTLINE_WIDTH
        );
        assert_eq!(app.frame_writes, 1);
        assert_eq!(
            load_workspace_layout_prefs(&app.storage).sidebar_outline_width,
            DEFAULT_SIDEBAR_OUTLINE_WIDTH
        );
    }

    #[test]
    fn offscreen_sidebar_resizer_escape_cancels_drag_and_keyboard_steps_work() {
        let mut ctx = new_headless_context(fovea_dark_theme());
        let mut target = Offscreen::new(960.0, 600.0, 1.0).expect("offscreen init");
        let mut app = ResizerTestHarness::new(250.0);
        settle_frames(&mut ctx, &mut target, &mut app);

        let t0 = Instant::now();
        let (hx, hy) = app.handle_center();

        // Start drag from 250.0 -> drag to 330.0 -> press Escape -> reverts to 250.0 with 0 writes.
        app.clear_frame_events();
        ctx.input.pointer = Some((hx, hy));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.input.time = Some(t0);
        let _ = ctx.frame(&mut target, &mut app);

        ctx.input.pointer = Some((hx + 80.0, hy));
        ctx.input.down = true;
        ctx.input.time = Some(t0 + Duration::from_millis(16));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.prefs.sidebar_outline_width, 330.0);

        ctx.input.pointer = Some((hx + 80.0, hy));
        ctx.input.down = true;
        ctx.input.keys.push(Key::Escape);
        ctx.input.time = Some(t0 + Duration::from_millis(32));
        let _ = ctx.frame(&mut target, &mut app);
        assert!(!app.last_dragging);
        assert_eq!(app.prefs.sidebar_outline_width, 250.0);

        // Release pointer cleanly; handle holds focus from the press -> test keyboard stepping.
        ctx.input.pointer = Some((hx, hy));
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.input.time = Some(t0 + Duration::from_millis(48));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.frame_writes, 0);

        // Focus splitter via click, then step Right (+16), Left (-16), End (420), Home (180).
        let center = app.handle_center();
        click_point(
            &mut ctx,
            &mut target,
            &mut app,
            center,
            t0 + Duration::from_millis(600),
        );

        ctx.input.keys.push(Key::Right);
        ctx.input.time = Some(t0 + Duration::from_millis(640));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(
            app.prefs.sidebar_outline_width,
            250.0 + SIDEBAR_RESIZER_KEY_STEP
        );

        ctx.input.keys.push(Key::Left);
        ctx.input.time = Some(t0 + Duration::from_millis(660));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.prefs.sidebar_outline_width, 250.0);

        ctx.input.keys.push(Key::End);
        ctx.input.time = Some(t0 + Duration::from_millis(680));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.prefs.sidebar_outline_width, MAX_SIDEBAR_OUTLINE_WIDTH);

        ctx.input.keys.push(Key::Home);
        ctx.input.time = Some(t0 + Duration::from_millis(700));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.prefs.sidebar_outline_width, MIN_SIDEBAR_OUTLINE_WIDTH);
    }

    #[test]
    fn offscreen_sidebar_resizer_150_dpi_and_30_frame_steady_state_zero_repaint() {
        let mut ctx = new_headless_context(fovea_light_theme());
        // 150% HiDPI scale factor.
        let mut target = Offscreen::new(960.0, 600.0, 1.5).expect("offscreen 150% DPI init");
        let mut app = ResizerTestHarness::new(DEFAULT_SIDEBAR_OUTLINE_WIDTH);
        settle_frames(&mut ctx, &mut target, &mut app);

        let t0 = Instant::now();
        let (hx, hy) = app.handle_center();

        // Drag at 150% DPI: +50 logical px -> 286.0.
        app.clear_frame_events();
        ctx.input.pointer = Some((hx, hy));
        ctx.input.pressed = true;
        ctx.input.down = true;
        ctx.input.time = Some(t0);
        let _ = ctx.frame(&mut target, &mut app);

        ctx.input.pointer = Some((hx + 50.0, hy));
        ctx.input.down = true;
        ctx.input.time = Some(t0 + Duration::from_millis(16));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.prefs.sidebar_outline_width, 286.0);
        assert_eq!(app.frame_writes, 0);

        ctx.input.pointer = Some((hx + 50.0, hy));
        ctx.input.released = true;
        ctx.input.down = false;
        ctx.input.time = Some(t0 + Duration::from_millis(32));
        let _ = ctx.frame(&mut target, &mut app);
        assert_eq!(app.prefs.sidebar_outline_width, 286.0);
        assert_eq!(app.frame_writes, 1);

        // Move pointer away to rest, settle, then verify 30 consecutive idle frames have
        // `repaint == false` AND zero SQLite writes.
        ctx.input.pointer = Some((700.0, 300.0));
        settle_frames(&mut ctx, &mut target, &mut app);
        let stable_changes = app.storage.connection().total_changes();
        let idle_start = Instant::now();

        for i in 0..30 {
            app.clear_frame_events();
            ctx.input.pointer = Some((700.0, 300.0));
            ctx.input.time = Some(idle_start + Duration::from_millis(16 * (i + 1)));
            let out = ctx.frame(&mut target, &mut app);
            assert!(
                !out.repaint,
                "steady-state idle frame {i} at 150% DPI must keep repaint == false"
            );
            assert_eq!(
                app.frame_writes, 0,
                "steady-state idle frame {i} must perform 0 SQL writes"
            );
        }
        assert_eq!(
            app.storage.connection().total_changes(),
            stable_changes,
            "30 steady-state frames at 150% DPI must produce 0 SQLite changes"
        );
    }
}
