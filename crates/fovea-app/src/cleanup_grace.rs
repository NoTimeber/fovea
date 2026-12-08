//! OmniFocus 4-inspired post-completion grace buffer and "Clean Up" (`清理`) mechanism (`OPT-02`).
//!
//! When a user checks off or drops a task inside a filtered view (`Remaining`, `AvailableOnly`,
//! `NextOnly`), immediately removing the row on the next frame disrupts visual focus and makes
//! accidental clicks frustrating to recover from. This module provides:
//!
//! 1. [`CleanUpMode`] persistence semantics (`SETTING_CLEANUP_MODE`, default
//!    [`CleanUpMode::ManualCleanUp`] as in OmniFocus, plus [`CleanUpMode::Immediate`] and the
//!    opt-in [`CleanUpMode::GraceWindow`] timer with [`DEFAULT_GRACE_DURATION`] = 3 s);
//! 2. [`CleanUpGraceState`] + [`GraceEntry`] state machine with slot-preserving
//!    [`merge_grace_tasks_into_visible`] merging and on-demand [`CleanUpGraceState::next_expiry_deadline`]
//!    scheduling (zero steady-state `request_repaint()` polling);
//! 3. Light/dark [`Palette`]-adapted CPUI widgets: [`render_cleanup_bar_pill`],
//!    [`render_grace_row_controls`], [`render_grace_undo_pill`], [`render_grace_title`], and
//!    [`grace_row_style`].
//!
//! All components render strictly from in-memory state with zero SQLite I/O and emit typed
//! [`CleanUpUiAction`] events for the host shell (`FoveaApp`) to apply.

use std::collections::{HashMap, HashSet};
use std::time::{Duration, Instant};

use cpui::accesskit::Role;
use cpui::{
    Color, CursorIcon, Font, FontWeight, IconName, Key, Painter, Rect, Response, Sizing, Theme, Ui,
};
use fovea_core::{CoreResult, Storage, TaskLifecycleStatus, TaskViewFilter};
use uuid::Uuid;

use crate::theme::{COLOR_PROJECTS, Palette};
use crate::widgets::{canvas_activated, focusable_button_canvas};

/// SQLite `settings` key persisting the user's preferred [`CleanUpMode`].
pub const SETTING_CLEANUP_MODE: &str = "cleanup_mode";

/// SQLite `settings` key persisting the Inbox clarification criteria (`OPT-29`).
pub const SETTING_INBOX_CLEANUP_CRITERIA: &str = "inbox_cleanup_criteria";

/// Default grace window duration before closed rows auto-clean in [`CleanUpMode::GraceWindow`].
pub const DEFAULT_GRACE_DURATION: Duration = Duration::from_millis(3000);

/// Semantic alias matching `fovea-core`'s task lifecycle status (`Active | Completed | Dropped`).
pub type TaskStatus = TaskLifecycleStatus;

/// Semantic alias matching `fovea-core`'s view visibility filter
/// (`NextOnly | AvailableOnly | Remaining | All`).
pub type VisibilityFilter = TaskViewFilter;

/// Returns `true` when `filter` normally hides closed (`Completed` / `Dropped`) tasks and
/// therefore benefits from the post-completion grace buffer.
///
/// [`TaskViewFilter::All`] already shows closed items natively, so grace buffering is skipped.
pub const fn filter_uses_cleanup_grace(filter: VisibilityFilter) -> bool {
    !matches!(filter, TaskViewFilter::All)
}

// ---------------------------------------------------------------------------
// 1. Clean-Up Mode & Persistence Semantics
// ---------------------------------------------------------------------------

/// Controls how completed or dropped tasks leave filtered views (`NextOnly`, `AvailableOnly`,
/// `Remaining`).
///
/// OmniFocus offers exactly two behaviors: resolved items leave either immediately, or when the
/// user changes perspective or runs Clean Up. It has no timer, so a database without a persisted
/// [`SETTING_CLEANUP_MODE`] starts in [`CleanUpMode::ManualCleanUp`]; [`CleanUpMode::GraceWindow`]
/// stays available as an opt-in Fovea extension.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum CleanUpMode {
    /// Opt-in timer: keep closed rows dimmed in-place for [`DEFAULT_GRACE_DURATION`] (3 s), or
    /// clean them immediately via `Ctrl+K`, the Clean Up pill, or switching views.
    GraceWindow,
    /// Default, as in OmniFocus: keep closed rows dimmed in-place indefinitely until the user
    /// invokes Clean Up (`Ctrl+K` / Clean Up pill) or switches views.
    #[default]
    ManualCleanUp,
    /// Traditional instant hide: immediately remove closed rows according to the active view filter.
    Immediate,
}

impl CleanUpMode {
    /// All modes in Preferences display order: the default first, then the other OmniFocus
    /// behavior, then the timer OmniFocus does not have.
    pub const ALL: [Self; 3] = [Self::ManualCleanUp, Self::Immediate, Self::GraceWindow];

    /// Canonical wire string persisted under [`SETTING_CLEANUP_MODE`].
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::GraceWindow => "grace_window",
            Self::ManualCleanUp => "manual_cleanup",
            Self::Immediate => "immediate",
        }
    }

    /// Strict case-insensitive parser accepting canonical strings and common aliases.
    pub fn from_str_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "grace_window" | "gracewindow" | "grace" | "auto" | "timed" => Some(Self::GraceWindow),
            "manual_cleanup" | "manualcleanup" | "manual" | "cleanup" | "omnifocus" => {
                Some(Self::ManualCleanUp)
            }
            "immediate" | "instant" | "none" | "off" => Some(Self::Immediate),
            _ => None,
        }
    }

    /// Lossless parser for persisted settings that gracefully falls back to the default
    /// [`CleanUpMode::ManualCleanUp`] on empty or unrecognized strings.
    pub fn from_persisted_lossy(raw: &str) -> Self {
        Self::from_str_loose(raw).unwrap_or_default()
    }

    /// Concise Simplified Chinese label for Preferences controls.
    pub const fn label(self) -> &'static str {
        match self {
            Self::GraceWindow => "3 秒缓冲撤回",
            Self::ManualCleanUp => "手动清理",
            Self::Immediate => "立即隐藏",
        }
    }

    /// Descriptive Simplified Chinese explanation for Preferences controls and tooltips.
    pub const fn description(self) -> &'static str {
        match self {
            Self::GraceWindow => {
                "勾选完成或放弃后原地保留淡化态 3 秒再自动收起，期间可点击撤回、按 Ctrl+K 立即清理或切换视图收起。"
            }
            Self::ManualCleanUp => {
                "默认，与 OmniFocus 一致：勾选后始终原地保留已勾选淡化态，直到按 Ctrl+K、点击「清理」或切换视图才隐藏。"
            }
            Self::Immediate => "勾选完成或放弃后立即按当前过滤视图规则隐藏，不保留原地缓冲。",
        }
    }

    /// Returns `true` when closed tasks should be buffered in filtered views.
    pub const fn uses_grace_buffer(self) -> bool {
        !matches!(self, Self::Immediate)
    }

    /// Returns `true` when buffered entries auto-expire after `grace_duration`.
    pub const fn auto_expires(self) -> bool {
        matches!(self, Self::GraceWindow)
    }
}

/// Criteria determining when an Inbox task is treated as clarified and held in-place awaiting
/// Clean Up (`Ctrl+K`, view switch, or grace expiry) (`OPT-29`).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default)]
pub enum InboxCleanUpCriteria {
    /// Default: assigning a project marks the Inbox task as clarified.
    #[default]
    AssignedProject,
    /// Assigning at least one tag marks the Inbox task as clarified.
    AssignedTag,
    /// Assigning either a project OR at least one tag marks the Inbox task as clarified.
    AssignedEither,
    /// Assigning both a project AND at least one tag marks the Inbox task as clarified.
    AssignedBoth,
}

impl InboxCleanUpCriteria {
    /// All supported Inbox clean-up criteria in Preferences display order.
    pub const ALL: [Self; 4] = [
        Self::AssignedProject,
        Self::AssignedTag,
        Self::AssignedEither,
        Self::AssignedBoth,
    ];

    /// Canonical wire string persisted under [`SETTING_INBOX_CLEANUP_CRITERIA`].
    pub const fn as_str(self) -> &'static str {
        match self {
            Self::AssignedProject => "assigned_project",
            Self::AssignedTag => "assigned_tag",
            Self::AssignedEither => "assigned_either",
            Self::AssignedBoth => "assigned_both",
        }
    }

    /// Strict case-insensitive parser accepting canonical values and concise aliases.
    pub fn from_str_loose(raw: &str) -> Option<Self> {
        match raw.trim().to_ascii_lowercase().as_str() {
            "assigned_project" | "project" | "has_project" => Some(Self::AssignedProject),
            "assigned_tag" | "tag" | "has_tag" => Some(Self::AssignedTag),
            "assigned_either" | "either" | "project_or_tag" => Some(Self::AssignedEither),
            "assigned_both" | "both" | "project_and_tag" => Some(Self::AssignedBoth),
            _ => None,
        }
    }

    /// Lossy parser gracefully falling back to [`Self::AssignedProject`] on invalid input.
    pub fn from_persisted_lossy(raw: &str) -> Self {
        Self::from_str_loose(raw).unwrap_or_default()
    }

    /// Concise Simplified Chinese label for Preferences controls.
    pub const fn label(self) -> &'static str {
        match self {
            Self::AssignedProject => "分配项目后",
            Self::AssignedTag => "添加标签后",
            Self::AssignedEither => "分配项目或标签后",
            Self::AssignedBoth => "同时分配项目与标签后",
        }
    }

    /// Descriptive Simplified Chinese explanation for Preferences controls and tooltips.
    pub const fn description(self) -> &'static str {
        match self {
            Self::AssignedProject => {
                "收件箱任务分配所属项目后视为已厘清，原地保留待清理，便于继续补充日期或备注。"
            }
            Self::AssignedTag => "收件箱任务打上任意标签后即视为已厘清，等待清理或切换视图时归位。",
            Self::AssignedEither => {
                "收件箱任务分配项目或添加任意标签即视为已厘清，原地保留待清理。"
            }
            Self::AssignedBoth => {
                "收件箱任务同时指定所属项目与至少一个标签后，才视为已厘清待清理。"
            }
        }
    }

    /// Evaluates whether an Inbox task with `has_project` / `has_tag` satisfies this clean-up criterion.
    pub const fn is_clarified(self, has_project: bool, has_tag: bool) -> bool {
        match self {
            Self::AssignedProject => has_project,
            Self::AssignedTag => has_tag,
            Self::AssignedEither => has_project || has_tag,
            Self::AssignedBoth => has_project && has_tag,
        }
    }

    /// Loads [`InboxCleanUpCriteria`] from SQLite `settings` under [`SETTING_INBOX_CLEANUP_CRITERIA`].
    pub fn load_from_storage(storage: &Storage) -> CoreResult<Self> {
        Ok(storage
            .get_setting_string(SETTING_INBOX_CLEANUP_CRITERIA)?
            .map(|raw| Self::from_persisted_lossy(&raw))
            .unwrap_or_default())
    }

    /// Persists [`InboxCleanUpCriteria`] to SQLite `settings` under [`SETTING_INBOX_CLEANUP_CRITERIA`].
    pub fn save_to_storage(self, storage: &mut Storage) -> CoreResult<()> {
        storage.set_setting_string(SETTING_INBOX_CLEANUP_CRITERIA, self.as_str())
    }
}

/// Semantic reason a task is currently held in-place inside [`CleanUpGraceState`] (`OPT-02` / `OPT-29`).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub enum GraceReason {
    /// Task was marked `Completed` or `Dropped` inside a filtered view (`OPT-02`).
    #[default]
    Closed,
    /// Inbox task was clarified (assigned a project and/or tag) and stays in-place inside Inbox
    /// so the user can finish setting dates/notes before Clean Up (`Ctrl+K`) or switching views (`OPT-29`).
    InboxClarified {
        /// Display title of the target project if one was assigned (e.g. `Some("Q4 冲刺")`).
        target_project_title: Option<String>,
    },
}

// ---------------------------------------------------------------------------
// 2. Grace State Machine & Visible List Merger
// ---------------------------------------------------------------------------

/// Metadata recorded for a task held in-place inside [`CleanUpGraceState`] (either recently
/// closed in a filtered view or clarified inside Inbox awaiting Clean Up).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct GraceEntry {
    /// Identifier of the buffered task.
    pub task_id: Uuid,
    /// Lifecycle status prior to closing (typically [`TaskLifecycleStatus::Active`]).
    pub previous_status: TaskStatus,
    /// Lifecycle status applied (`Completed` or `Dropped` for [`GraceReason::Closed`];
    /// `Active` for [`GraceReason::InboxClarified`]).
    pub closed_status: TaskStatus,
    /// Monotonic timestamp when the task entered the grace buffer.
    pub closed_at: Instant,
    /// Zero-based visual row index in the visible list right before buffering.
    pub original_index_hint: Option<usize>,
    /// Task ID immediately preceding this row before buffering, used as a stable anchor when
    /// reinserting into the filtered list without visual jump.
    pub anchor_after_task_id: Option<Uuid>,
    /// Next-occurrence task ID spawned by a repeating task completion, if any, so reverting
    /// during the grace window can roll back the spawned occurrence atomically.
    pub spawned_recurring_task_id: Option<Uuid>,
    /// Semantic reason for holding this task in the grace buffer (`Closed` vs `InboxClarified`).
    pub reason: GraceReason,
}

impl GraceEntry {
    /// Creates a new [`GraceEntry`] for a closed task, defaulting `previous_status` to
    /// [`TaskLifecycleStatus::Active`] and `reason` to [`GraceReason::Closed`].
    pub fn new(task_id: Uuid, closed_status: TaskStatus, closed_at: Instant) -> Self {
        Self {
            task_id,
            previous_status: TaskLifecycleStatus::Active,
            closed_status,
            closed_at,
            original_index_hint: None,
            anchor_after_task_id: None,
            spawned_recurring_task_id: None,
            reason: GraceReason::Closed,
        }
    }

    /// Creates a new [`GraceEntry`] for an Inbox task clarified by assigning a project/tag (`OPT-29`).
    pub fn new_inbox_clarified(
        task_id: Uuid,
        target_project_title: Option<String>,
        clarified_at: Instant,
    ) -> Self {
        Self {
            task_id,
            previous_status: TaskLifecycleStatus::Active,
            closed_status: TaskLifecycleStatus::Active,
            closed_at: clarified_at,
            original_index_hint: None,
            anchor_after_task_id: None,
            spawned_recurring_task_id: None,
            reason: GraceReason::InboxClarified {
                target_project_title,
            },
        }
    }

    /// Overrides the semantic [`GraceReason`] on this entry.
    pub fn with_reason(mut self, reason: GraceReason) -> Self {
        self.reason = reason;
        self
    }

    /// Returns `true` when this entry is holding a clarified Inbox task awaiting Clean Up (`OPT-29`).
    pub const fn is_inbox_clarified(&self) -> bool {
        matches!(self.reason, GraceReason::InboxClarified { .. })
    }

    /// Returns the target project title when this entry is [`GraceReason::InboxClarified`].
    pub fn clarified_project_title(&self) -> Option<&str> {
        match &self.reason {
            GraceReason::InboxClarified {
                target_project_title,
            } => target_project_title
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty()),
            GraceReason::Closed => None,
        }
    }

    /// Sets the task's prior status before closing.
    pub const fn with_previous_status(mut self, previous_status: TaskStatus) -> Self {
        self.previous_status = previous_status;
        self
    }

    /// Sets visual position hints (`original_index_hint`, `anchor_after_task_id`) used to keep
    /// the row in its original slot without jumping.
    pub const fn with_position_hint(
        mut self,
        original_index_hint: Option<usize>,
        anchor_after_task_id: Option<Uuid>,
    ) -> Self {
        self.original_index_hint = original_index_hint;
        self.anchor_after_task_id = anchor_after_task_id;
        self
    }

    /// Records the spawned recurring next-occurrence task ID for coordinated rollback on revert.
    pub const fn with_spawned_recurring_task_id(
        mut self,
        spawned_recurring_task_id: Option<Uuid>,
    ) -> Self {
        self.spawned_recurring_task_id = spawned_recurring_task_id;
        self
    }

    /// Captures visual position hints directly from the current rendered `visible` slice right
    /// before closing `task_id`.
    pub fn capture_from_visible<T, F>(
        visible: &[T],
        id_of: F,
        task_id: Uuid,
        previous_status: TaskStatus,
        closed_status: TaskStatus,
        closed_at: Instant,
        spawned_recurring_task_id: Option<Uuid>,
    ) -> Self
    where
        F: Fn(&T) -> Uuid,
    {
        let original_index_hint = visible.iter().position(|item| id_of(item) == task_id);
        let anchor_after_task_id = original_index_hint
            .and_then(|idx| idx.checked_sub(1))
            .and_then(|prev_idx| visible.get(prev_idx))
            .map(id_of);
        Self {
            task_id,
            previous_status,
            closed_status,
            closed_at,
            original_index_hint,
            anchor_after_task_id,
            spawned_recurring_task_id,
            reason: GraceReason::Closed,
        }
    }

    /// Captures visual position hints directly from the current rendered Inbox `visible` slice
    /// right before clarifying `task_id` (`OPT-29`).
    pub fn capture_inbox_clarified_from_visible<T, F>(
        visible: &[T],
        id_of: F,
        task_id: Uuid,
        target_project_title: Option<String>,
        clarified_at: Instant,
    ) -> Self
    where
        F: Fn(&T) -> Uuid,
    {
        let original_index_hint = visible.iter().position(|item| id_of(item) == task_id);
        let anchor_after_task_id = original_index_hint
            .and_then(|idx| idx.checked_sub(1))
            .and_then(|prev_idx| visible.get(prev_idx))
            .map(id_of);
        Self {
            task_id,
            previous_status: TaskLifecycleStatus::Active,
            closed_status: TaskLifecycleStatus::Active,
            closed_at: clarified_at,
            original_index_hint,
            anchor_after_task_id,
            spawned_recurring_task_id: None,
            reason: GraceReason::InboxClarified {
                target_project_title,
            },
        }
    }
}

/// In-memory state machine tracking recently closed tasks and clarified Inbox tasks awaiting
/// auto-expiry or manual Clean Up.
///
/// Designed for zero steady-state repaint overhead: callers query [`Self::next_expiry_deadline`]
/// (or [`Self::next_expiry_remaining`]) to arm the desktop background wake timer and call
/// [`Self::sweep_expired`] when waking or handling input, never polling `ui.request_repaint()`.
#[derive(Debug, Clone)]
pub struct CleanUpGraceState {
    mode: CleanUpMode,
    inbox_criteria: InboxCleanUpCriteria,
    grace_duration: Duration,
    entries: Vec<GraceEntry>,
}

impl Default for CleanUpGraceState {
    fn default() -> Self {
        Self::new(CleanUpMode::default())
    }
}

impl CleanUpGraceState {
    /// Creates a new grace state machine using `mode`, default [`InboxCleanUpCriteria::AssignedProject`],
    /// and [`DEFAULT_GRACE_DURATION`] (3 s).
    pub fn new(mode: CleanUpMode) -> Self {
        Self {
            mode,
            inbox_criteria: InboxCleanUpCriteria::default(),
            grace_duration: DEFAULT_GRACE_DURATION,
            entries: Vec::new(),
        }
    }

    /// Overrides the Inbox clarification criteria (`OPT-29`).
    pub const fn with_inbox_criteria(mut self, inbox_criteria: InboxCleanUpCriteria) -> Self {
        self.inbox_criteria = inbox_criteria;
        self
    }

    /// Overrides the grace window duration (useful for tests or custom user configurations).
    pub const fn with_grace_duration(mut self, grace_duration: Duration) -> Self {
        self.grace_duration = grace_duration;
        self
    }

    /// Returns the active [`CleanUpMode`].
    pub const fn mode(&self) -> CleanUpMode {
        self.mode
    }

    /// Returns the active [`InboxCleanUpCriteria`] (`OPT-29`).
    pub const fn inbox_criteria(&self) -> InboxCleanUpCriteria {
        self.inbox_criteria
    }

    /// Updates the active [`InboxCleanUpCriteria`] (`OPT-29`).
    pub fn set_inbox_criteria(&mut self, criteria: InboxCleanUpCriteria) {
        self.inbox_criteria = criteria;
    }

    /// Updates the active [`CleanUpMode`].
    ///
    /// Switching to [`CleanUpMode::Immediate`] immediately clears any buffered entries and returns
    /// `true` if entries were removed so the caller knows to refresh the visible list.
    pub fn set_mode(&mut self, mode: CleanUpMode) -> bool {
        self.mode = mode;
        if !mode.uses_grace_buffer() && !self.entries.is_empty() {
            self.entries.clear();
            return true;
        }
        false
    }

    /// Returns the configured grace window duration for [`CleanUpMode::GraceWindow`].
    pub const fn grace_duration(&self) -> Duration {
        self.grace_duration
    }

    /// Updates the grace window duration for [`CleanUpMode::GraceWindow`].
    pub fn set_grace_duration(&mut self, grace_duration: Duration) {
        self.grace_duration = grace_duration;
    }

    /// Returns `true` when there are no buffered closed tasks waiting to be cleaned up.
    pub fn is_empty(&self) -> bool {
        self.entries.is_empty()
    }

    /// Number of tasks (closed or Inbox-clarified) currently held in the grace buffer.
    pub fn pending_count(&self) -> usize {
        self.entries.len()
    }

    /// Number of buffered tasks held specifically for Inbox clarification (`OPT-29`).
    pub fn pending_inbox_clarified_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| entry.is_inbox_clarified())
            .count()
    }

    /// Number of buffered tasks held for completion/dropping (`OPT-02`).
    pub fn pending_closed_count(&self) -> usize {
        self.entries
            .iter()
            .filter(|entry| !entry.is_inbox_clarified())
            .count()
    }

    /// Returns `true` if `task_id` is currently held as an Inbox-clarified entry (`OPT-29`).
    pub fn is_inbox_clarified(&self, task_id: Uuid) -> bool {
        self.get(task_id)
            .is_some_and(GraceEntry::is_inbox_clarified)
    }

    /// Returns `true` if `task_id` is currently held in the grace buffer.
    pub fn contains(&self, task_id: Uuid) -> bool {
        self.entries.iter().any(|entry| entry.task_id == task_id)
    }

    /// Looks up the [`GraceEntry`] for `task_id`, if present.
    pub fn get(&self, task_id: Uuid) -> Option<&GraceEntry> {
        self.entries.iter().find(|entry| entry.task_id == task_id)
    }

    /// Returns a slice of all buffered [`GraceEntry`] records in insertion order.
    pub fn entries(&self) -> &[GraceEntry] {
        &self.entries
    }

    /// Records a newly closed (`Completed` or `Dropped`) task into the grace buffer when eligible.
    ///
    /// Returns `true` if the entry was buffered, or `false` when buffering was skipped:
    /// - `entry.closed_status == TaskLifecycleStatus::Active` (also removes any stale entry);
    /// - `self.mode == CleanUpMode::Immediate`;
    /// - `filter == TaskViewFilter::All` (already shows closed tasks natively).
    pub fn record_closed(&mut self, entry: GraceEntry, filter: VisibilityFilter) -> bool {
        if entry.closed_status == TaskLifecycleStatus::Active {
            self.remove(entry.task_id);
            return false;
        }
        if !self.mode.uses_grace_buffer() || !filter_uses_cleanup_grace(filter) {
            return false;
        }
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|item| item.task_id == entry.task_id)
        {
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
        true
    }

    /// Records an Inbox task that was just clarified (e.g. assigned a project/tag) so it stays
    /// pinned in-place inside the Inbox list until Clean Up (`Ctrl+K`), view switch, or grace
    /// window expiry (`OPT-29`).
    ///
    /// Returns `true` when buffered (in [`CleanUpMode::ManualCleanUp`] or
    /// [`CleanUpMode::GraceWindow`]), or `false` in [`CleanUpMode::Immediate`].
    pub fn record_inbox_clarified(&mut self, mut entry: GraceEntry) -> bool {
        if !self.mode.uses_grace_buffer() {
            return false;
        }
        if !entry.is_inbox_clarified() {
            entry.reason = GraceReason::InboxClarified {
                target_project_title: None,
            };
        }
        if let Some(existing) = self
            .entries
            .iter_mut()
            .find(|item| item.task_id == entry.task_id)
        {
            // Preserve the original visual slot if this task was already buffered in Inbox.
            if entry.original_index_hint.is_none() {
                entry.original_index_hint = existing.original_index_hint;
            }
            if entry.anchor_after_task_id.is_none() {
                entry.anchor_after_task_id = existing.anchor_after_task_id;
            }
            *existing = entry;
        } else {
            self.entries.push(entry);
        }
        true
    }

    /// Evaluates [`Self::inbox_criteria`] for an edited Inbox task:
    /// - When clarified (`criteria.is_clarified(has_project, has_tag)`), buffers or updates an
    ///   in-place [`GraceReason::InboxClarified`] entry (returning `true` if buffered);
    /// - When no longer clarified (e.g. user cleared the project back to Inbox), removes any
    ///   existing `InboxClarified` entry for `task_id` and returns `false`.
    #[allow(clippy::too_many_arguments)]
    pub fn sync_inbox_clarified(
        &mut self,
        task_id: Uuid,
        has_project: bool,
        has_tag: bool,
        target_project_title: Option<String>,
        original_index_hint: Option<usize>,
        anchor_after_task_id: Option<Uuid>,
        now: Instant,
    ) -> bool {
        if !self.inbox_criteria.is_clarified(has_project, has_tag) {
            if self.is_inbox_clarified(task_id) {
                self.remove(task_id);
            }
            return false;
        }
        let entry = GraceEntry::new_inbox_clarified(task_id, target_project_title, now)
            .with_position_hint(original_index_hint, anchor_after_task_id);
        self.record_inbox_clarified(entry)
    }

    /// Removes and returns the buffered [`GraceEntry`] for `task_id` (e.g., when the user clicks
    /// the completion circle again, activates the row `[撤回]` pill, or invokes `Ctrl+Z`).
    pub fn remove(&mut self, task_id: Uuid) -> Option<GraceEntry> {
        let pos = self
            .entries
            .iter()
            .position(|entry| entry.task_id == task_id)?;
        Some(self.entries.remove(pos))
    }

    /// Clears all buffered entries immediately (for `Ctrl+K`, Clean Up pill clicks, or switching
    /// main view / project / tag / perspective) and returns how many entries were cleared.
    pub fn clean_up_all(&mut self) -> usize {
        let count = self.entries.len();
        self.entries.clear();
        count
    }

    /// Synchronizes the buffer when the active [`VisibilityFilter`] changes.
    ///
    /// Switching to [`TaskViewFilter::All`] clears buffered [`GraceReason::Closed`] entries
    /// because `All` natively renders closed tasks, while preserving any in-place
    /// [`GraceReason::InboxClarified`] entries until explicit Clean Up or view switch.
    pub fn on_view_filter_changed(&mut self, next_filter: VisibilityFilter) -> usize {
        if !filter_uses_cleanup_grace(next_filter) {
            let before = self.entries.len();
            self.entries.retain(GraceEntry::is_inbox_clarified);
            before.saturating_sub(self.entries.len())
        } else {
            0
        }
    }

    /// Sweeps expired entries at monotonic timestamp `now`.
    ///
    /// - In [`CleanUpMode::GraceWindow`]: removes entries whose elapsed time since `closed_at`
    ///   has reached `self.grace_duration`.
    /// - In [`CleanUpMode::ManualCleanUp`]: never expires by time (always returns `false`).
    /// - In [`CleanUpMode::Immediate`]: clears any stray entries.
    ///
    /// Returns `true` if one or more entries were removed.
    pub fn sweep_expired(&mut self, now: Instant) -> bool {
        if self.entries.is_empty() {
            return false;
        }
        match self.mode {
            CleanUpMode::GraceWindow => {
                let before = self.entries.len();
                let limit = self.grace_duration;
                self.entries
                    .retain(|entry| now.saturating_duration_since(entry.closed_at) < limit);
                self.entries.len() != before
            }
            CleanUpMode::ManualCleanUp => false,
            CleanUpMode::Immediate => {
                self.entries.clear();
                true
            }
        }
    }

    /// Returns the earliest monotonic [`Instant`] when a buffered entry will expire, or `None`
    /// when no timed expiration is pending (empty buffer, [`CleanUpMode::ManualCleanUp`], or
    /// [`CleanUpMode::Immediate`]).
    ///
    /// Host window loops use this to schedule a one-shot background wakeup rather than calling
    /// `ui.request_repaint()` every frame.
    pub fn next_expiry_deadline(&self) -> Option<Instant> {
        if self.entries.is_empty() || !self.mode.auto_expires() {
            return None;
        }
        self.entries
            .iter()
            .filter_map(|entry| entry.closed_at.checked_add(self.grace_duration))
            .min()
    }

    /// Returns the remaining [`Duration`] until the earliest buffered entry expires relative to
    /// `now`, or `None` if no timed expiration is scheduled.
    pub fn next_expiry_remaining(&self, now: Instant) -> Option<Duration> {
        self.next_expiry_deadline()
            .map(|deadline| deadline.saturating_duration_since(now))
    }

    /// Returns the remaining grace [`Duration`] for `task_id` in [`CleanUpMode::GraceWindow`], or
    /// `None` if `task_id` is not buffered or mode does not auto-expire.
    pub fn remaining_for(&self, task_id: Uuid, now: Instant) -> Option<Duration> {
        if !self.mode.auto_expires() {
            return None;
        }
        let entry = self.get(task_id)?;
        let elapsed = now.saturating_duration_since(entry.closed_at);
        Some(self.grace_duration.saturating_sub(elapsed))
    }

    /// Merges still-active grace tasks back into `visible` at their original visual slots without
    /// duplicates. Convenience wrapper around [`merge_grace_tasks_into_visible`].
    pub fn merge_into_visible<T, FId, FLookup>(
        &self,
        visible: Vec<T>,
        id_of: FId,
        lookup: FLookup,
    ) -> Vec<T>
    where
        FId: Fn(&T) -> Uuid,
        FLookup: FnMut(Uuid) -> Option<T>,
    {
        merge_grace_tasks_into_visible(self, visible, id_of, lookup)
    }
}

/// Merges buffered grace tasks from `grace` back into the filtered `visible` task list while
/// keeping each task in its original visual slot and preventing duplicates.
///
/// Placement priority for each missing grace task (processed in ascending `original_index_hint`,
/// tie-broken by insertion order so chains of adjacent closed rows re-anchor cleanly):
/// 1. Directly after `anchor_after_task_id` (chaining behind any earlier grace entry that shared
///    the exact same anchor);
/// 2. Otherwise at `original_index_hint.min(merged.len())`;
/// 3. Otherwise appended to the end of `merged`.
///
/// Tasks already present in `visible` are never duplicated, and tasks whose `lookup(task_id)`
/// returns `None` (e.g., deleted or moved to another view) are skipped cleanly.
pub fn merge_grace_tasks_into_visible<T, FId, FLookup>(
    grace: &CleanUpGraceState,
    visible: Vec<T>,
    id_of: FId,
    mut lookup: FLookup,
) -> Vec<T>
where
    FId: Fn(&T) -> Uuid,
    FLookup: FnMut(Uuid) -> Option<T>,
{
    if grace.is_empty() {
        return visible;
    }

    let mut merged = visible;
    let mut present: HashSet<Uuid> = merged.iter().map(&id_of).collect();

    let mut missing: Vec<(usize, &GraceEntry)> = grace
        .entries()
        .iter()
        .enumerate()
        .filter(|(_, entry)| !present.contains(&entry.task_id))
        .collect();

    if missing.is_empty() {
        return merged;
    }

    missing.sort_by_key(|(seq, entry)| (entry.original_index_hint.unwrap_or(usize::MAX), *seq));

    // When multiple grace entries share the exact same `anchor_after_task_id`, chain later ones
    // behind the most recently inserted grace task for that anchor to preserve deterministic order.
    let mut anchor_tail: HashMap<Uuid, Uuid> = HashMap::new();

    for (_, entry) in missing {
        if present.contains(&entry.task_id) {
            continue;
        }
        let Some(item) = lookup(entry.task_id) else {
            continue;
        };

        let insert_idx =
            resolve_grace_insert_index(grace, entry, &merged, &id_of, &mut anchor_tail);

        present.insert(entry.task_id);
        merged.insert(insert_idx, item);
    }

    merged
}

fn resolve_grace_insert_index<T, FId>(
    grace: &CleanUpGraceState,
    entry: &GraceEntry,
    merged: &[T],
    id_of: &FId,
    anchor_tail: &mut HashMap<Uuid, Uuid>,
) -> usize
where
    FId: Fn(&T) -> Uuid,
{
    let mut fallback_hint = entry.original_index_hint;
    let mut cursor = entry.anchor_after_task_id;
    let mut visited = 0usize;
    let max_hops = grace.pending_count().saturating_add(1);

    while let Some(anchor_id) = cursor {
        if visited >= max_hops {
            break;
        }
        visited += 1;

        let effective_anchor = anchor_tail.get(&anchor_id).copied().unwrap_or(anchor_id);
        if let Some(pos) = merged.iter().position(|t| id_of(t) == effective_anchor) {
            anchor_tail.insert(anchor_id, entry.task_id);
            return pos + 1;
        }
        if let Some(pos) = merged.iter().position(|t| id_of(t) == anchor_id) {
            anchor_tail.insert(anchor_id, entry.task_id);
            return pos + 1;
        }

        if let Some(parent_entry) = grace.get(anchor_id) {
            if let Some(parent_hint) = parent_entry.original_index_hint {
                fallback_hint = Some(fallback_hint.map_or(parent_hint, |h| h.min(parent_hint)));
            }
            cursor = parent_entry.anchor_after_task_id;
        } else {
            break;
        }
    }

    fallback_hint.unwrap_or(merged.len()).min(merged.len())
}

// ---------------------------------------------------------------------------
// 3. UI Actions, Row Styling & Strikethrough Helpers
// ---------------------------------------------------------------------------

/// Typed user action emitted by Clean Up / Grace UI controls.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum CleanUpUiAction {
    /// User clicked the Clean Up capsule (`清理 (N) · Ctrl+K`) to archive/hide buffered items now.
    CleanUpNow,
    /// User clicked the row-end `[撤回]` micro-capsule to restore `task_id` to active.
    RevertTask(Uuid),
}

/// Resolved light/dark visual tokens for rendering a task row in post-completion grace state.
#[derive(Debug, Clone, Copy, PartialEq)]
pub struct GraceRowStyle {
    /// Soft muted title ink for closed tasks in grace state.
    pub title_color: Color,
    /// Subtle horizontal strikethrough line color matching the muted title.
    pub strikethrough_color: Color,
    /// Status badge foreground ink (`已完成` / `已放弃`).
    pub status_label_color: Color,
    /// Status badge background fill.
    pub status_badge_bg: Color,
    /// Status badge border color.
    pub status_badge_border: Color,
    /// Reduced-opacity ink for secondary metadata chips on grace rows.
    pub metadata_color: Color,
    /// Suggested opacity multiplier (`0.68`) for secondary metadata containers on grace rows.
    pub metadata_opacity: f32,
    /// Subtle translucent backdrop tint for unselected grace rows.
    pub row_tint: Color,
}

/// Concise Simplified Chinese status label for a closed grace task (`已完成` / `已放弃`).
pub const fn grace_status_label(closed_status: TaskStatus) -> &'static str {
    match closed_status {
        TaskLifecycleStatus::Completed => "已完成",
        TaskLifecycleStatus::Dropped => "已放弃",
        TaskLifecycleStatus::Active => "",
    }
}

/// Computes [`GraceRowStyle`] from the active CPUI [`Theme`].
pub fn grace_row_style(theme: &Theme, closed_status: TaskStatus, selected: bool) -> GraceRowStyle {
    let palette = Palette::from_theme(theme);
    grace_row_style_with_palette(&palette, closed_status, selected)
}

/// Crate-internal helper computing [`GraceRowStyle`] from an already-resolved [`Palette`].
pub(crate) fn grace_row_style_with_palette(
    palette: &Palette,
    closed_status: TaskStatus,
    selected: bool,
) -> GraceRowStyle {
    let accent = match closed_status {
        TaskLifecycleStatus::Completed => palette.circle_done_fill,
        TaskLifecycleStatus::Dropped | TaskLifecycleStatus::Active => palette.status_dropped,
    };

    if selected {
        let title_color = palette.selected_placeholder_fg;
        let strikethrough_color = title_color.alpha(if palette.is_dark { 0.72 } else { 0.65 });
        let status_label_color = palette.selected_meta_fg;
        let status_badge_bg = accent.alpha(if palette.is_dark { 0.22 } else { 0.14 });
        let status_badge_border = accent.alpha(if palette.is_dark { 0.45 } else { 0.34 });
        GraceRowStyle {
            title_color,
            strikethrough_color,
            status_label_color,
            status_badge_bg,
            status_badge_border,
            metadata_color: palette.selected_placeholder_fg.alpha(0.78),
            metadata_opacity: 0.72,
            row_tint: palette.selected_card_bg,
        }
    } else {
        let title_color = palette.text_muted;
        let strikethrough_color = title_color.alpha(if palette.is_dark { 0.68 } else { 0.62 });
        let status_label_color = match closed_status {
            TaskLifecycleStatus::Completed => {
                if palette.is_dark {
                    Color::hex(0x9DA6F2)
                } else {
                    palette.circle_done_fill
                }
            }
            TaskLifecycleStatus::Dropped | TaskLifecycleStatus::Active => palette.text_muted,
        };
        let status_badge_bg = accent.alpha(if palette.is_dark { 0.16 } else { 0.10 });
        let status_badge_border = accent.alpha(if palette.is_dark { 0.36 } else { 0.26 });
        let row_tint = accent.alpha(if palette.is_dark { 0.06 } else { 0.04 });
        GraceRowStyle {
            title_color,
            strikethrough_color,
            status_label_color,
            status_badge_bg,
            status_badge_border,
            metadata_color: palette.text_muted.alpha(0.72),
            metadata_opacity: 0.68,
            row_tint,
        }
    }
}

/// Paints single-line muted text with a crisp, subtle horizontal strikethrough line and UTF-8-safe
/// ellipsis truncation when the text exceeds `max_w`.
#[allow(clippy::too_many_arguments)]
pub fn paint_soft_strikethrough_text(
    p: &mut Painter<'_>,
    text: &str,
    font: Font,
    x: f32,
    y: f32,
    max_w: f32,
    text_color: Color,
    strike_color: Color,
) {
    if text.is_empty() || max_w <= 1.0 {
        return;
    }

    let (display, drawn_w) = fit_single_line_text(p, font, text, max_w);
    if display.is_empty() {
        return;
    }

    p.text(font, (x, y), &display, text_color);
    let strike_y = (y + font.size * 0.56).round() + 0.5;
    let line_end_x = (x + drawn_w).min(x + max_w);
    if line_end_x > x + 1.0 {
        p.line((x, strike_y), (line_end_x, strike_y), 1.1, strike_color);
    }
}

fn fit_single_line_text(p: &Painter<'_>, font: Font, text: &str, max_w: f32) -> (String, f32) {
    let full_w = p.measure(font, text);
    if full_w <= max_w {
        return (text.to_string(), full_w);
    }

    const ELLIPSIS: &str = "…";
    let ellipsis_w = p.measure(font, ELLIPSIS);
    if ellipsis_w >= max_w {
        return (ELLIPSIS.to_string(), ellipsis_w.min(max_w));
    }

    let budget = max_w - ellipsis_w;
    let mut best_end = 0usize;
    for (idx, ch) in text.char_indices() {
        let next_end = idx + ch.len_utf8();
        if p.measure(font, &text[..next_end]) <= budget {
            best_end = next_end;
        } else {
            break;
        }
    }

    let mut truncated = String::with_capacity(best_end + ELLIPSIS.len());
    truncated.push_str(&text[..best_end]);
    truncated.push_str(ELLIPSIS);
    let final_w = p.measure(font, &truncated);
    (truncated, final_w)
}

/// Renders a muted, subtly struck-through task title for rows currently in grace state.
///
/// Zero steady-state repaint overhead: never invokes `ui.request_repaint()`.
pub fn render_grace_title(
    ui: &mut Ui<'_>,
    title: &str,
    closed_status: TaskStatus,
    selected: bool,
    bold: bool,
) -> Response {
    let palette = Palette::from_theme(&ui.theme());
    render_grace_title_with_palette(ui, &palette, title, closed_status, selected, bold)
}

/// Crate-internal helper reusing an already-resolved [`Palette`] for [`render_grace_title`].
pub(crate) fn render_grace_title_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    title: &str,
    closed_status: TaskStatus,
    selected: bool,
    bold: bool,
) -> Response {
    const HEIGHT: f32 = 20.0;
    let style = grace_row_style_with_palette(palette, closed_status, selected);
    let font = if bold {
        Font::ui(14.0).bold()
    } else {
        Font::ui(14.0)
    };
    let status_text = grace_status_label(closed_status);

    ui.canvas(Sizing::FILL, HEIGHT)
        .aria_role(Role::Label)
        .aria_label(title)
        .aria_value(status_text)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { 0.0 };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            if w <= 1.0 {
                return;
            }
            let text_y = ((h - font.size) / 2.0 - 0.5).max(0.0);
            paint_soft_strikethrough_text(
                p,
                title,
                font,
                0.0,
                text_y,
                w,
                style.title_color,
                style.strikethrough_color,
            );
        })
}

// ---------------------------------------------------------------------------
// 4. Clean Up Header Capsule (`清理 (N) · Ctrl+K`) & Row Undo Micro-Capsule (`[撤回]`)
// ---------------------------------------------------------------------------

/// Formats the Clean Up header capsule label (`清理 (N) · Ctrl+K`).
pub fn format_cleanup_pill_label(pending_count: usize) -> String {
    format!("清理 ({pending_count}) · Ctrl+K")
}

/// Generously estimates the logical width of a single-line icon+text pill so labels never truncate
/// or clip at 100% or 150% DPI without needing multi-frame `request_repaint()` sizing passes.
fn estimate_icon_pill_width(
    label: &str,
    icon_size: f32,
    icon_gap: f32,
    horizontal_padding: f32,
    ascii_px: f32,
    wide_px: f32,
    min_width: f32,
) -> f32 {
    let text_px: f32 = label
        .chars()
        .map(|ch| {
            if ch.is_ascii() {
                ascii_px
            } else if ch == '·' {
                6.5
            } else {
                wide_px
            }
        })
        .sum();
    (text_px + icon_size + icon_gap + horizontal_padding)
        .ceil()
        .max(min_width)
}

/// Renders the compact Clean Up capsule button (`清理 (N) · Ctrl+K`) for stage headers or overlays.
///
/// Renders nothing and returns `None` when `pending_count == 0`. Clicking or activating via
/// `Space`/`Enter` emits `Some(CleanUpUiAction::CleanUpNow)`.
pub fn render_cleanup_bar_pill(
    ui: &mut Ui<'_>,
    pending_count: usize,
    mode: CleanUpMode,
) -> Option<CleanUpUiAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_cleanup_bar_pill_with_palette(ui, &palette, pending_count, mode)
}

/// Crate-internal helper reusing an already-resolved [`Palette`] for [`render_cleanup_bar_pill`].
pub(crate) fn render_cleanup_bar_pill_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    pending_count: usize,
    mode: CleanUpMode,
) -> Option<CleanUpUiAction> {
    render_cleanup_bar_pill_with_response(ui, palette, pending_count, mode).0
}

/// Crate-internal helper returning both the emitted action and underlying [`Response`].
pub(crate) fn render_cleanup_bar_pill_with_response(
    ui: &mut Ui<'_>,
    palette: &Palette,
    pending_count: usize,
    mode: CleanUpMode,
) -> (Option<CleanUpUiAction>, Option<Response>) {
    if pending_count == 0 {
        return (None, None);
    }

    const HEIGHT: f32 = 26.0;
    const ICON_SIZE: f32 = 12.0;
    const ICON_GAP: f32 = 5.0;

    let label = format_cleanup_pill_label(pending_count);
    let width = estimate_icon_pill_width(&label, ICON_SIZE, ICON_GAP, 22.0, 7.6, 13.0, 126.0);
    let accent = palette.toolbar_active_fg;
    let aria_label = format!("清理已完成项 ({pending_count})");

    let resp = focusable_button_canvas(ui, width, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(&aria_label)
        .aria_value(&label)
        .rounded(HEIGHT / 2.0)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { width };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let radius = h / 2.0;
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            let border = if pressed {
                accent.alpha(if palette.is_dark { 0.80 } else { 0.68 })
            } else if hovered {
                accent.alpha(if palette.is_dark { 0.65 } else { 0.52 })
            } else {
                accent.alpha(if palette.is_dark { 0.45 } else { 0.34 })
            };
            let bg = if pressed {
                accent.alpha(if palette.is_dark { 0.28 } else { 0.20 })
            } else if hovered {
                accent.alpha(if palette.is_dark { 0.20 } else { 0.13 })
            } else {
                accent.alpha(if palette.is_dark { 0.12 } else { 0.07 })
            };
            let fg = if palette.is_dark {
                Color::hex(0x9BC8FF)
            } else {
                accent
            };

            p.rounded(Rect::new(0.0, 0.0, w, h), radius, border);
            p.rounded(
                Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                (radius - 1.0).max(1.0),
                bg,
            );

            let font = Font::ui(11.5).weight(FontWeight::MEDIUM);
            let text_w = p.measure(font, &label);
            let content_w = ICON_SIZE + ICON_GAP + text_w;
            let start_x = ((w - content_w) / 2.0).max(7.0);
            let icon_y = ((h - ICON_SIZE) / 2.0).max(1.0);
            let text_y = ((h - font.size) / 2.0 - 0.5).max(1.0);

            p.icon(
                IconName::Check,
                Rect::new(start_x, icon_y, ICON_SIZE, ICON_SIZE),
                fg,
            );
            p.text(font, (start_x + ICON_SIZE + ICON_GAP, text_y), &label, fg);
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    let tip = match mode {
        CleanUpMode::GraceWindow => {
            format!(
                "立即清理 {pending_count} 项已勾选任务 (Ctrl+K)，未操作时将在缓冲期结束后自动收起"
            )
        }
        CleanUpMode::ManualCleanUp => {
            format!("立即清理 {pending_count} 项已勾选任务 (Ctrl+K)")
        }
        CleanUpMode::Immediate => {
            format!("立即清理 {pending_count} 项已勾选任务 (Ctrl+K)")
        }
    };
    ui.tooltip(&resp, &tip);

    let action = canvas_activated(ui, &resp, false).then_some(CleanUpUiAction::CleanUpNow);
    (action, Some(resp))
}

/// Renders the compact row-end `[撤回]` micro-capsule button for reverting a buffered closed task.
///
/// Clicking or activating via `Space`/`Enter` emits `Some(CleanUpUiAction::RevertTask(task_id))`.
pub fn render_grace_undo_pill(
    ui: &mut Ui<'_>,
    task_id: Uuid,
    task_title: &str,
    selected: bool,
) -> Option<CleanUpUiAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_grace_undo_pill_with_response(ui, &palette, task_id, task_title, selected).0
}

/// Crate-internal helper returning both the emitted action and underlying [`Response`] so host
/// task rows can exclude `[撤回]` from drag-drop hit detection.
pub(crate) fn render_grace_undo_pill_with_response(
    ui: &mut Ui<'_>,
    palette: &Palette,
    task_id: Uuid,
    task_title: &str,
    selected: bool,
) -> (Option<CleanUpUiAction>, Response) {
    const LABEL: &str = "撤回";
    const HEIGHT: f32 = 20.0;
    const ICON_SIZE: f32 = 10.5;
    const ICON_GAP: f32 = 3.5;

    let width = estimate_icon_pill_width(LABEL, ICON_SIZE, ICON_GAP, 16.0, 7.0, 12.5, 56.0);
    let accent = palette.toolbar_active_fg;
    let aria_label = format!("撤回：{task_title}");

    let resp = focusable_button_canvas(ui, width, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(&aria_label)
        .aria_value(LABEL)
        .rounded(HEIGHT / 2.0)
        .paint(|p| {
            let (raw_w, raw_h) = p.size();
            let w = if raw_w > 1.0 { raw_w } else { width };
            let h = if raw_h > 1.0 { raw_h } else { HEIGHT };
            let radius = h / 2.0;
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();

            let (border, bg, fg) = if selected {
                let border = if pressed {
                    accent.alpha(0.85)
                } else if hovered {
                    accent.alpha(0.68)
                } else {
                    accent.alpha(if palette.is_dark { 0.52 } else { 0.44 })
                };
                let bg = if pressed {
                    accent.alpha(if palette.is_dark { 0.34 } else { 0.24 })
                } else if hovered {
                    accent.alpha(if palette.is_dark { 0.24 } else { 0.16 })
                } else {
                    accent.alpha(if palette.is_dark { 0.15 } else { 0.10 })
                };
                let fg = if palette.is_dark {
                    Color::hex(0xB9DBFF)
                } else {
                    accent
                };
                (border, bg, fg)
            } else {
                let border = if pressed {
                    accent.alpha(0.75)
                } else if hovered {
                    accent.alpha(0.55)
                } else {
                    palette.inspector_border
                };
                let bg = if pressed {
                    accent.alpha(if palette.is_dark { 0.26 } else { 0.18 })
                } else if hovered {
                    accent.alpha(if palette.is_dark { 0.16 } else { 0.10 })
                } else {
                    palette.inspector_pill_bg
                };
                let fg = if hovered || pressed {
                    if palette.is_dark {
                        Color::hex(0x9BC8FF)
                    } else {
                        accent
                    }
                } else {
                    palette.text_secondary
                };
                (border, bg, fg)
            };

            p.rounded(Rect::new(0.0, 0.0, w, h), radius, border);
            p.rounded(
                Rect::new(1.0, 1.0, (w - 2.0).max(0.0), (h - 2.0).max(0.0)),
                (radius - 1.0).max(1.0),
                bg,
            );

            let font = Font::ui(11.0).weight(FontWeight::MEDIUM);
            let text_w = p.measure(font, LABEL);
            let content_w = ICON_SIZE + ICON_GAP + text_w;
            let start_x = ((w - content_w) / 2.0).max(5.0);
            let icon_y = ((h - ICON_SIZE) / 2.0).max(1.0);
            let text_y = ((h - font.size) / 2.0 - 0.5).max(1.0);

            p.icon(
                IconName::RotateCcw,
                Rect::new(start_x, icon_y, ICON_SIZE, ICON_SIZE),
                fg,
            );
            p.text(font, (start_x + ICON_SIZE + ICON_GAP, text_y), LABEL, fg);
        });

    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    ui.tooltip(&resp, "撤回此次勾选，立即恢复任务为活跃状态");

    let action = canvas_activated(ui, &resp, false).then_some(CleanUpUiAction::RevertTask(task_id));
    (action, resp)
}

/// Formats the soft row-end status capsule text for an Inbox-clarified task awaiting Clean Up
/// (`OPT-29`): `"↪ 已归入「<项目>」· 待清理"` (or `"↪ 已厘清 · 待清理"` when clarified without
/// a named project).
pub fn format_inbox_clarified_pill_label(target_project_title: Option<&str>) -> String {
    match target_project_title
        .map(str::trim)
        .filter(|title| !title.is_empty())
    {
        Some(project) => format!("↪ 已归入「{project}」· 待清理"),
        None => "↪ 已厘清 · 待清理".to_string(),
    }
}

/// Renders the soft row-end status capsule (`"↪ 已归入「<项目>」· 待清理"`) for an Inbox task
/// that was assigned a project/tag and is held in-place awaiting Clean Up (`OPT-29`), deriving
/// [`Palette`] from the active theme.
pub fn render_inbox_clarified_pill(
    ui: &mut Ui<'_>,
    target_project_title: Option<&str>,
    selected: bool,
) -> Response {
    let palette = Palette::from_theme(&ui.theme());
    render_inbox_clarified_pill_with_palette(ui, &palette, target_project_title, selected)
}

/// Renders the soft row-end Inbox-clarified status capsule reusing an already-resolved [`Palette`]
/// (`OPT-29`). Zero steady-state repaint overhead.
pub fn render_inbox_clarified_pill_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    target_project_title: Option<&str>,
    selected: bool,
) -> Response {
    let label = format_inbox_clarified_pill_label(target_project_title);
    let accent = if palette.is_dark {
        Color::hex(0x7CC4FF)
    } else {
        COLOR_PROJECTS
    };
    let bg = if selected {
        accent.alpha(if palette.is_dark { 0.24 } else { 0.14 })
    } else {
        accent.alpha(if palette.is_dark { 0.16 } else { 0.09 })
    };
    let border = accent.alpha(if selected {
        if palette.is_dark { 0.48 } else { 0.36 }
    } else if palette.is_dark {
        0.34
    } else {
        0.24
    });

    let (_, resp) = ui
        .row()
        .px(7)
        .py(2)
        .items_center()
        .bg(bg)
        .border(1, border)
        .rounded(999)
        .children_with_response(|ui| {
            ui.text(&label)
                .text_size(10.5)
                .font_medium()
                .text_color(accent);
        });

    ui.tooltip(
        &resp,
        "已厘清并原地保留，可继续补充日期或备注；按 Ctrl+K 或切换视图即可正式移出收件箱",
    );
    resp
}

/// Renders the row-end grace controls cluster:
/// - For [`GraceReason::Closed`]: a soft status badge (`已完成` / `已放弃`) paired with `[撤回]`;
/// - For [`GraceReason::InboxClarified`]: a soft `"↪ 已归入「<项目>」· 待清理"` capsule paired
///   with `[撤回]`.
pub fn render_grace_row_controls(
    ui: &mut Ui<'_>,
    entry: &GraceEntry,
    task_title: &str,
    selected: bool,
) -> Option<CleanUpUiAction> {
    let palette = Palette::from_theme(&ui.theme());
    render_grace_row_controls_with_palette(ui, &palette, entry, task_title, selected).0
}

/// Crate-internal helper reusing an already-resolved [`Palette`] and returning the cluster
/// [`Response`] for drag-drop exclusion.
pub(crate) fn render_grace_row_controls_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    entry: &GraceEntry,
    task_title: &str,
    selected: bool,
) -> (Option<CleanUpUiAction>, Response) {
    if let GraceReason::InboxClarified {
        target_project_title,
    } = &entry.reason
    {
        return ui
            .row()
            .gap(6)
            .items_center()
            .layout_priority(1.0)
            .children_with_response(|ui| {
                let _ = render_inbox_clarified_pill_with_palette(
                    ui,
                    palette,
                    target_project_title.as_deref(),
                    selected,
                );
                render_grace_undo_pill_with_response(
                    ui,
                    palette,
                    entry.task_id,
                    task_title,
                    selected,
                )
                .0
            });
    }

    let style = grace_row_style_with_palette(palette, entry.closed_status, selected);
    let status_label = grace_status_label(entry.closed_status);

    ui.row()
        .gap(6)
        .items_center()
        .layout_priority(1.0)
        .children_with_response(|ui| {
            if !status_label.is_empty() {
                ui.row()
                    .px(6)
                    .py(1)
                    .items_center()
                    .bg(style.status_badge_bg)
                    .border(1, style.status_badge_border)
                    .rounded(999)
                    .children(|ui| {
                        ui.text(status_label)
                            .text_size(10.5)
                            .font_medium()
                            .text_color(style.status_label_color);
                    });
            }

            render_grace_undo_pill_with_response(ui, palette, entry.task_id, task_title, selected).0
        })
}

// ---------------------------------------------------------------------------
// 5. Unit & CPUI Offscreen Interaction Tests
// ---------------------------------------------------------------------------

#[cfg(test)]
mod tests {
    use std::collections::HashMap;
    use std::time::{Duration, Instant};

    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Offscreen, Theme, Ui};
    use fovea_core::{TaskLifecycleStatus, TaskViewFilter};
    use uuid::Uuid;

    use super::{
        CleanUpGraceState, CleanUpMode, CleanUpUiAction, DEFAULT_GRACE_DURATION, GraceEntry,
        SETTING_CLEANUP_MODE, filter_uses_cleanup_grace, format_cleanup_pill_label,
        grace_row_style, grace_status_label, merge_grace_tasks_into_visible,
        render_cleanup_bar_pill, render_grace_row_controls, render_grace_title,
        render_grace_undo_pill,
    };
    use crate::theme::{fovea_dark_theme, fovea_light_theme};

    #[derive(Debug, Clone, PartialEq, Eq)]
    struct StubTask {
        id: Uuid,
        title: String,
        status: TaskLifecycleStatus,
    }

    impl StubTask {
        fn active(title: &str) -> Self {
            Self {
                id: Uuid::new_v4(),
                title: title.to_string(),
                status: TaskLifecycleStatus::Active,
            }
        }
    }

    fn new_headless_context(theme: Theme) -> Context {
        Context::new(theme)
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

    fn settle_frames<A: App>(ctx: &mut Context, target: &mut Offscreen, app: &mut A) {
        ctx.input.pointer = None;
        ctx.input.pressed = false;
        ctx.input.released = false;
        ctx.input.down = false;
        for _ in 0..3 {
            let out = ctx.frame(target, app);
            assert!(out.drawn);
        }
    }

    fn click_node<A: App>(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut A,
        role: Role,
        label: &str,
    ) {
        let bounds = find_node_bounds(ctx, role, label)
            .unwrap_or_else(|| panic!("expected node role={role:?} label='{label}' to exist"));
        let center = (
            ((bounds.x0 + bounds.x1) / 2.0) as f32,
            ((bounds.y0 + bounds.y1) / 2.0) as f32,
        );
        ctx.input.pointer = Some(center);
        ctx.input.pressed = true;
        ctx.input.down = true;
        assert!(ctx.frame(target, app).drawn);
        ctx.input.pressed = false;
        ctx.input.released = true;
        ctx.input.down = false;
        assert!(ctx.frame(target, app).drawn);
        ctx.input.released = false;
        settle_frames(ctx, target, app);
    }

    #[test]
    fn cleanup_mode_round_trip_and_lossy_fallback() {
        assert_eq!(SETTING_CLEANUP_MODE, "cleanup_mode");
        assert_eq!(DEFAULT_GRACE_DURATION, Duration::from_millis(3000));
        // OmniFocus has no timer: the default keeps resolved rows until Clean Up or a view switch.
        assert_eq!(CleanUpMode::default(), CleanUpMode::ManualCleanUp);
        assert_eq!(
            CleanUpGraceState::default().mode(),
            CleanUpMode::ManualCleanUp
        );
        assert_eq!(CleanUpMode::ALL[0], CleanUpMode::default());
        assert!(CleanUpMode::ALL.contains(&CleanUpMode::GraceWindow));
        assert!(CleanUpMode::ALL.contains(&CleanUpMode::Immediate));

        for mode in CleanUpMode::ALL {
            let wire = mode.as_str();
            assert_eq!(CleanUpMode::from_str_loose(wire), Some(mode));
            assert_eq!(CleanUpMode::from_persisted_lossy(wire), mode);
            assert_eq!(
                CleanUpMode::from_persisted_lossy(&format!("  {}  ", wire.to_uppercase())),
                mode
            );
            assert!(!mode.label().is_empty());
            assert!(!mode.description().is_empty());
        }

        // Common aliases & lossy fallback to default ManualCleanUp
        assert_eq!(
            CleanUpMode::from_persisted_lossy("manual"),
            CleanUpMode::ManualCleanUp
        );
        assert_eq!(
            CleanUpMode::from_persisted_lossy("instant"),
            CleanUpMode::Immediate
        );
        // A persisted timer choice survives the default change.
        assert_eq!(
            CleanUpMode::from_persisted_lossy("grace_window"),
            CleanUpMode::GraceWindow
        );
        assert_eq!(
            CleanUpMode::from_persisted_lossy(""),
            CleanUpMode::ManualCleanUp
        );
        assert_eq!(
            CleanUpMode::from_persisted_lossy("corrupted_value"),
            CleanUpMode::ManualCleanUp
        );

        assert!(CleanUpMode::GraceWindow.uses_grace_buffer());
        assert!(CleanUpMode::GraceWindow.auto_expires());
        assert!(CleanUpMode::ManualCleanUp.uses_grace_buffer());
        assert!(!CleanUpMode::ManualCleanUp.auto_expires());
        assert!(!CleanUpMode::Immediate.uses_grace_buffer());
        assert!(!CleanUpMode::Immediate.auto_expires());
    }

    #[test]
    fn filter_eligibility_skips_all_and_buffers_filtered_views() {
        assert!(!filter_uses_cleanup_grace(TaskViewFilter::All));
        assert!(filter_uses_cleanup_grace(TaskViewFilter::Remaining));
        assert!(filter_uses_cleanup_grace(TaskViewFilter::AvailableOnly));
        assert!(filter_uses_cleanup_grace(TaskViewFilter::NextOnly));

        let now = Instant::now();
        let mut grace = CleanUpGraceState::new(CleanUpMode::GraceWindow);

        // `All` filter must never buffer closed items.
        let t_all = Uuid::new_v4();
        assert!(!grace.record_closed(
            GraceEntry::new(t_all, TaskLifecycleStatus::Completed, now),
            TaskViewFilter::All,
        ));
        assert!(grace.is_empty());

        // Filtered views buffer both Completed and Dropped items.
        for (filter, status) in [
            (TaskViewFilter::Remaining, TaskLifecycleStatus::Completed),
            (TaskViewFilter::AvailableOnly, TaskLifecycleStatus::Dropped),
            (TaskViewFilter::NextOnly, TaskLifecycleStatus::Completed),
        ] {
            let id = Uuid::new_v4();
            assert!(grace.record_closed(GraceEntry::new(id, status, now), filter));
            assert!(grace.contains(id));
            assert_eq!(grace.get(id).unwrap().closed_status, status);
        }
        assert_eq!(grace.pending_count(), 3);

        // Recording Active removes any prior entry instead of buffering.
        let first_id = grace.entries()[0].task_id;
        assert!(!grace.record_closed(
            GraceEntry::new(first_id, TaskLifecycleStatus::Active, now),
            TaskViewFilter::Remaining,
        ));
        assert!(!grace.contains(first_id));
        assert_eq!(grace.pending_count(), 2);

        // Switching to Immediate clears existing entries and refuses new ones.
        assert!(grace.set_mode(CleanUpMode::Immediate));
        assert!(grace.is_empty());
        assert!(!grace.record_closed(
            GraceEntry::new(Uuid::new_v4(), TaskLifecycleStatus::Completed, now),
            TaskViewFilter::Remaining,
        ));
        assert!(grace.is_empty());
    }

    #[test]
    fn merge_grace_tasks_preserves_middle_slot_without_jumping_or_duplication() {
        let t0 = StubTask::active("第 1 项：整理收件箱");
        let mut t1 = StubTask::active("第 2 项：提交周报");
        let t2 = StubTask::active("第 3 项：同步接口文档");
        let t3 = StubTask::active("第 4 项：安排下周评审");

        let before_visible = vec![t0.clone(), t1.clone(), t2.clone(), t3.clone()];
        let now = Instant::now();
        let entry = GraceEntry::capture_from_visible(
            &before_visible,
            |t| t.id,
            t1.id,
            TaskLifecycleStatus::Active,
            TaskLifecycleStatus::Completed,
            now,
            None,
        );
        assert_eq!(entry.original_index_hint, Some(1));
        assert_eq!(entry.anchor_after_task_id, Some(t0.id));

        let mut grace = CleanUpGraceState::new(CleanUpMode::GraceWindow);
        assert!(grace.record_closed(entry, TaskViewFilter::Remaining));

        // Underlying filtered query no longer returns completed `t1`.
        t1.status = TaskLifecycleStatus::Completed;
        let mut all_tasks = HashMap::new();
        all_tasks.insert(t1.id, t1.clone());

        let filtered_after = vec![t0.clone(), t2.clone(), t3.clone()];
        let merged = merge_grace_tasks_into_visible(
            &grace,
            filtered_after,
            |t| t.id,
            |id| all_tasks.get(&id).cloned(),
        );
        let ids: Vec<Uuid> = merged.iter().map(|t| t.id).collect();
        assert_eq!(
            ids,
            vec![t0.id, t1.id, t2.id, t3.id],
            "completed middle task must stay pinned at row index 1 without jumping"
        );

        // If `t1` is already present in `visible`, merge must never duplicate it.
        let already_present = vec![t0.clone(), t1.clone(), t2.clone(), t3.clone()];
        let merged_no_dup =
            grace.merge_into_visible(already_present, |t| t.id, |id| all_tasks.get(&id).cloned());
        assert_eq!(merged_no_dup.len(), 4);
        assert_eq!(
            merged_no_dup.iter().filter(|t| t.id == t1.id).count(),
            1,
            "already-visible grace task must not be duplicated"
        );
    }

    #[test]
    fn merge_grace_tasks_handles_out_of_order_adjacent_closures_missing_anchor_and_recurring() {
        let mut t0 = StubTask::active("任务 A");
        let mut t1 = StubTask::active("任务 B");
        let mut t2 = StubTask::active("任务 C");
        let t3 = StubTask::active("任务 D");
        let spawned_next_id = Uuid::new_v4();

        let rendered = vec![t0.clone(), t1.clone(), t2.clone(), t3.clone()];
        let now = Instant::now();
        let mut grace = CleanUpGraceState::new(CleanUpMode::ManualCleanUp);

        // Close C (idx 2, anchor B), then B (idx 1, anchor A), then A (idx 0, anchor None).
        let e2 = GraceEntry::capture_from_visible(
            &rendered,
            |t| t.id,
            t2.id,
            TaskLifecycleStatus::Active,
            TaskLifecycleStatus::Completed,
            now,
            Some(spawned_next_id),
        );
        let e1 = GraceEntry::capture_from_visible(
            &rendered,
            |t| t.id,
            t1.id,
            TaskLifecycleStatus::Active,
            TaskLifecycleStatus::Dropped,
            now + Duration::from_millis(100),
            None,
        );
        let e0 = GraceEntry::capture_from_visible(
            &rendered,
            |t| t.id,
            t0.id,
            TaskLifecycleStatus::Active,
            TaskLifecycleStatus::Completed,
            now + Duration::from_millis(200),
            None,
        );

        grace.record_closed(e2, TaskViewFilter::AvailableOnly);
        grace.record_closed(e1, TaskViewFilter::AvailableOnly);
        grace.record_closed(e0, TaskViewFilter::AvailableOnly);

        t0.status = TaskLifecycleStatus::Completed;
        t1.status = TaskLifecycleStatus::Dropped;
        t2.status = TaskLifecycleStatus::Completed;

        let mut store = HashMap::new();
        store.insert(t0.id, t0.clone());
        store.insert(t1.id, t1.clone());
        store.insert(t2.id, t2.clone());

        let merged = merge_grace_tasks_into_visible(
            &grace,
            vec![t3.clone()],
            |t| t.id,
            |id| store.get(&id).cloned(),
        );
        assert_eq!(
            merged.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![t0.id, t1.id, t2.id, t3.id]
        );

        // Missing lookup (e.g. deleted task) is skipped gracefully without panicking.
        store.remove(&t1.id);
        let merged_missing = merge_grace_tasks_into_visible(
            &grace,
            vec![t3.clone()],
            |t| t.id,
            |id| store.get(&id).cloned(),
        );
        assert_eq!(
            merged_missing.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![t0.id, t2.id, t3.id]
        );

        // Reverting C returns its `spawned_recurring_task_id` so the caller can roll it back.
        let reverted = grace.remove(t2.id).expect("C should be in grace buffer");
        assert_eq!(reverted.previous_status, TaskLifecycleStatus::Active);
        assert_eq!(reverted.closed_status, TaskLifecycleStatus::Completed);
        assert_eq!(reverted.spawned_recurring_task_id, Some(spawned_next_id));
        assert_eq!(grace.pending_count(), 2);
    }

    #[test]
    fn grace_window_auto_expires_after_3_seconds_while_manual_cleanup_persists() {
        let t0 = Instant::now();
        let task_a = Uuid::new_v4();
        let task_b = Uuid::new_v4();

        let mut grace = CleanUpGraceState::new(CleanUpMode::GraceWindow);
        grace.record_closed(
            GraceEntry::new(task_a, TaskLifecycleStatus::Completed, t0),
            TaskViewFilter::Remaining,
        );
        grace.record_closed(
            GraceEntry::new(
                task_b,
                TaskLifecycleStatus::Dropped,
                t0 + Duration::from_millis(500),
            ),
            TaskViewFilter::Remaining,
        );

        assert_eq!(
            grace.next_expiry_deadline(),
            Some(t0 + DEFAULT_GRACE_DURATION)
        );
        assert_eq!(
            grace.next_expiry_remaining(t0 + Duration::from_millis(1000)),
            Some(Duration::from_millis(2000))
        );
        assert_eq!(
            grace.remaining_for(task_a, t0 + Duration::from_millis(1000)),
            Some(Duration::from_millis(2000))
        );

        // 2999 ms: neither entry has expired yet.
        assert!(!grace.sweep_expired(t0 + Duration::from_millis(2999)));
        assert_eq!(grace.pending_count(), 2);

        // 3000 ms: task_a expires, task_b remains with deadline t0 + 3500 ms.
        assert!(grace.sweep_expired(t0 + Duration::from_millis(3000)));
        assert!(!grace.contains(task_a));
        assert!(grace.contains(task_b));
        assert_eq!(
            grace.next_expiry_deadline(),
            Some(t0 + Duration::from_millis(3500))
        );

        // 3500 ms: task_b expires and no further wakeup deadline is needed.
        assert!(grace.sweep_expired(t0 + Duration::from_millis(3500)));
        assert!(grace.is_empty());
        assert_eq!(grace.next_expiry_deadline(), None);

        // ManualCleanUp mode never schedules timed expiry and never auto-sweeps.
        let mut manual = CleanUpGraceState::new(CleanUpMode::ManualCleanUp);
        manual.record_closed(
            GraceEntry::new(task_a, TaskLifecycleStatus::Completed, t0),
            TaskViewFilter::NextOnly,
        );
        assert_eq!(manual.next_expiry_deadline(), None);
        assert_eq!(manual.remaining_for(task_a, t0), None);
        assert!(!manual.sweep_expired(t0 + Duration::from_secs(3600)));
        assert_eq!(manual.pending_count(), 1);
    }

    #[test]
    fn clean_up_all_and_filter_change_behave_predictably() {
        let now = Instant::now();
        let mut grace = CleanUpGraceState::new(CleanUpMode::GraceWindow);
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        grace.record_closed(
            GraceEntry::new(id1, TaskLifecycleStatus::Completed, now),
            TaskViewFilter::Remaining,
        );
        grace.record_closed(
            GraceEntry::new(id2, TaskLifecycleStatus::Dropped, now),
            TaskViewFilter::AvailableOnly,
        );

        // Switching between filtered views preserves pending grace entries.
        assert_eq!(grace.on_view_filter_changed(TaskViewFilter::NextOnly), 0);
        assert_eq!(grace.pending_count(), 2);

        // Switching to `All` clears grace buffer (closed items are natively shown).
        assert_eq!(grace.on_view_filter_changed(TaskViewFilter::All), 2);
        assert!(grace.is_empty());

        // Re-populate and test explicit Ctrl+K / view-switch clean_up_all.
        grace.record_closed(
            GraceEntry::new(id1, TaskLifecycleStatus::Completed, now),
            TaskViewFilter::Remaining,
        );
        assert_eq!(grace.clean_up_all(), 1);
        assert!(grace.is_empty());
        assert_eq!(grace.clean_up_all(), 0);
    }

    #[test]
    fn grace_row_style_adapts_to_light_and_dark_themes_and_selection() {
        let light = fovea_light_theme();
        let dark = fovea_dark_theme();

        let light_unsel = grace_row_style(&light, TaskLifecycleStatus::Completed, false);
        let light_sel = grace_row_style(&light, TaskLifecycleStatus::Completed, true);
        let dark_unsel = grace_row_style(&dark, TaskLifecycleStatus::Dropped, false);
        let dark_sel = grace_row_style(&dark, TaskLifecycleStatus::Dropped, true);

        assert_ne!(light_unsel.title_color, light_sel.title_color);
        assert_ne!(light_unsel.status_badge_bg, dark_unsel.status_badge_bg);
        assert_ne!(light_sel.row_tint, dark_sel.row_tint);
        assert!(light_unsel.metadata_opacity < 1.0 && light_unsel.metadata_opacity > 0.5);
        assert!(dark_sel.metadata_opacity < 1.0 && dark_sel.metadata_opacity > 0.5);

        assert_eq!(grace_status_label(TaskLifecycleStatus::Completed), "已完成");
        assert_eq!(grace_status_label(TaskLifecycleStatus::Dropped), "已放弃");
        assert_eq!(grace_status_label(TaskLifecycleStatus::Active), "");
        assert_eq!(format_cleanup_pill_label(4), "清理 (4) · Ctrl+K");
    }

    #[test]
    fn offscreen_cleanup_bar_pill_renders_and_triggers_in_light_and_dark_themes() {
        struct PillHarness {
            grace: CleanUpGraceState,
            actions: Vec<CleanUpUiAction>,
        }

        impl App for PillHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.row().w(420).p(12).gap(8).items_center().children(|ui| {
                    ui.text("收件箱").text_size(20).font_bold().w_fill();
                    if let Some(action) =
                        render_cleanup_bar_pill(ui, self.grace.pending_count(), self.grace.mode())
                    {
                        self.actions.push(action);
                        if action == CleanUpUiAction::CleanUpNow {
                            self.grace.clean_up_all();
                        }
                    }
                });
            }
        }

        for (theme_name, theme) in [("light", fovea_light_theme()), ("dark", fovea_dark_theme())] {
            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(440.0, 120.0, 1.0).expect("offscreen init");
            let mut app = PillHarness {
                grace: CleanUpGraceState::new(CleanUpMode::GraceWindow),
                actions: Vec::new(),
            };

            // Hidden when pending_count == 0.
            settle_frames(&mut ctx, &mut target, &mut app);
            assert!(
                find_node_bounds(&ctx, Role::Button, "清理已完成项 (0)").is_none(),
                "{theme_name}: pill must stay hidden when pending_count == 0"
            );

            // Populate 3 buffered tasks -> pill appears with expected label.
            let now = Instant::now();
            for _ in 0..3 {
                app.grace.record_closed(
                    GraceEntry::new(Uuid::new_v4(), TaskLifecycleStatus::Completed, now),
                    TaskViewFilter::Remaining,
                );
            }
            settle_frames(&mut ctx, &mut target, &mut app);

            let label = "清理已完成项 (3)";
            assert_eq!(
                find_node_value(&ctx, Role::Button, label).as_deref(),
                Some("清理 (3) · Ctrl+K"),
                "{theme_name}: pill value should show count and Ctrl+K hint"
            );

            // Click pill -> triggers CleanUpNow and hides pill.
            click_node(&mut ctx, &mut target, &mut app, Role::Button, label);
            assert_eq!(app.actions, vec![CleanUpUiAction::CleanUpNow]);
            assert!(app.grace.is_empty());
            assert!(
                find_node_bounds(&ctx, Role::Button, label).is_none(),
                "{theme_name}: pill must disappear after CleanUpNow clears buffer"
            );
        }
    }

    #[test]
    fn offscreen_grace_row_undo_pill_reverts_task_in_light_dark_and_selected_states() {
        struct RowHarness {
            grace: CleanUpGraceState,
            tasks: Vec<(Uuid, String, bool)>,
            actions: Vec<CleanUpUiAction>,
        }

        impl App for RowHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().w(520).p(12).gap(8).children(|ui| {
                    for (id, title, selected) in &self.tasks {
                        if let Some(entry) = self.grace.get(*id).cloned() {
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                render_grace_title(
                                    ui,
                                    title,
                                    entry.closed_status,
                                    *selected,
                                    *selected,
                                );
                                if let Some(action) =
                                    render_grace_row_controls(ui, &entry, title, *selected)
                                {
                                    self.actions.push(action);
                                    if let CleanUpUiAction::RevertTask(tid) = action {
                                        self.grace.remove(tid);
                                    }
                                }
                            });
                        }
                    }
                });
            }
        }

        for (theme_name, theme) in [("light", fovea_light_theme()), ("dark", fovea_dark_theme())] {
            let now = Instant::now();
            let id_selected = Uuid::new_v4();
            let id_unselected = Uuid::new_v4();
            let mut grace = CleanUpGraceState::new(CleanUpMode::ManualCleanUp);
            grace.record_closed(
                GraceEntry::new(id_selected, TaskLifecycleStatus::Completed, now),
                TaskViewFilter::Remaining,
            );
            grace.record_closed(
                GraceEntry::new(id_unselected, TaskLifecycleStatus::Dropped, now),
                TaskViewFilter::Remaining,
            );

            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(560.0, 220.0, 1.0).expect("offscreen init");
            let mut app = RowHarness {
                grace,
                tasks: vec![
                    (id_selected, "准备季度总结".to_string(), true),
                    (id_unselected, "取消旧方案会议".to_string(), false),
                ],
                actions: Vec::new(),
            };
            settle_frames(&mut ctx, &mut target, &mut app);

            assert!(
                has_label_text(&ctx, "已完成"),
                "{theme_name}: completed grace badge should render"
            );
            assert!(
                has_label_text(&ctx, "已放弃"),
                "{theme_name}: dropped grace badge should render"
            );
            assert!(find_node_bounds(&ctx, Role::Label, "准备季度总结").is_some());
            assert!(find_node_bounds(&ctx, Role::Label, "取消旧方案会议").is_some());

            // Click `[撤回]` on the selected completed row -> reverts only that task.
            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "撤回：准备季度总结",
            );
            assert_eq!(app.actions, vec![CleanUpUiAction::RevertTask(id_selected)]);
            assert!(!app.grace.contains(id_selected));
            assert!(app.grace.contains(id_unselected));

            // Click `[撤回]` on the unselected dropped row -> reverts the second task as well.
            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "撤回：取消旧方案会议",
            );
            assert_eq!(
                app.actions,
                vec![
                    CleanUpUiAction::RevertTask(id_selected),
                    CleanUpUiAction::RevertTask(id_unselected),
                ]
            );
            assert!(app.grace.is_empty());
        }
    }

    #[test]
    fn offscreen_150_dpi_narrow_layout_no_truncation_or_overlap() {
        struct HiDpiHarness {
            pending_count: usize,
            entry: GraceEntry,
            title: String,
            actions: Vec<CleanUpUiAction>,
        }

        impl App for HiDpiHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().w(360).p(12).gap(10).children(|ui| {
                    // Header with title + Clean Up pill
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("收件箱")
                            .text_size(18)
                            .font_bold()
                            .w_fill()
                            .truncate();
                        if let Some(action) = render_cleanup_bar_pill(
                            ui,
                            self.pending_count,
                            CleanUpMode::GraceWindow,
                        ) {
                            self.actions.push(action);
                        }
                    });

                    // Compact row with struck-through title + standalone `[撤回]` pill
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        render_grace_title(ui, &self.title, self.entry.closed_status, false, false);
                        if let Some(action) =
                            render_grace_undo_pill(ui, self.entry.task_id, &self.title, false)
                        {
                            self.actions.push(action);
                        }
                    });
                });
            }
        }

        let task_id = Uuid::new_v4();
        let mut ctx = new_headless_context(fovea_light_theme());
        // 150% DPI scaling (`scale_factor = 1.5`)
        let mut target = Offscreen::new(380.0, 200.0, 1.5).expect("150% DPI offscreen init");
        let mut app = HiDpiHarness {
            pending_count: 12,
            entry: GraceEntry::new(task_id, TaskLifecycleStatus::Completed, Instant::now()),
            title: "高分屏下长标题任务测试确保不挤压右侧撤回按钮".to_string(),
            actions: Vec::new(),
        };
        settle_frames(&mut ctx, &mut target, &mut app);

        let pill_bounds = find_node_bounds(&ctx, Role::Button, "清理已完成项 (12)")
            .expect("150% DPI Clean Up pill must exist");
        let pill_w = pill_bounds.x1 - pill_bounds.x0;
        let pill_h = pill_bounds.y1 - pill_bounds.y0;
        assert!(
            pill_w >= 130.0,
            "Clean Up pill width ({pill_w}) must be wide enough for '清理 (12) · Ctrl+K' without clipping"
        );
        assert!(
            pill_h >= 25.0,
            "Clean Up pill height ({pill_h}) must preserve full 26px height"
        );
        assert!(
            pill_bounds.x1 <= 360.5,
            "Clean Up pill right edge ({}) must fit inside 360px container",
            pill_bounds.x1
        );

        let title_bounds = find_node_bounds(&ctx, Role::Label, &app.title)
            .expect("150% DPI grace title must exist");
        let undo_bounds = find_node_bounds(&ctx, Role::Button, &format!("撤回：{}", app.title))
            .expect("150% DPI undo pill must exist");
        let undo_w = undo_bounds.x1 - undo_bounds.x0;
        assert!(
            undo_w >= 55.0,
            "undo pill width ({undo_w}) must keep generous non-truncated width at 150% DPI"
        );
        assert!(
            title_bounds.x1 <= undo_bounds.x0 + 0.5,
            "title right edge ({}) must not overlap undo pill left edge ({})",
            title_bounds.x1,
            undo_bounds.x0
        );
        assert!(
            undo_bounds.x1 <= 360.5,
            "undo pill right edge ({}) must stay inside 360px container",
            undo_bounds.x1
        );

        // Both pills remain accurately clickable at 150% DPI.
        click_node(
            &mut ctx,
            &mut target,
            &mut app,
            Role::Button,
            "清理已完成项 (12)",
        );
        let undo_label = format!("撤回：{}", app.title);
        click_node(&mut ctx, &mut target, &mut app, Role::Button, &undo_label);
        assert_eq!(
            app.actions,
            vec![
                CleanUpUiAction::CleanUpNow,
                CleanUpUiAction::RevertTask(task_id),
            ]
        );
    }

    #[test]
    fn offscreen_30_idle_frames_zero_repaint_during_active_grace_display() {
        struct IdleGraceHarness {
            grace: CleanUpGraceState,
            tasks: Vec<(Uuid, String)>,
        }

        impl App for IdleGraceHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().w(560).p(14).gap(8).children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("收件箱").text_size(20).font_bold().w_fill();
                        let _ = render_cleanup_bar_pill(
                            ui,
                            self.grace.pending_count(),
                            self.grace.mode(),
                        );
                    });

                    for (idx, (id, title)) in self.tasks.iter().enumerate() {
                        if let Some(entry) = self.grace.get(*id) {
                            let selected = idx == 0;
                            ui.row().w_fill().gap(8).items_center().children(|ui| {
                                render_grace_title(
                                    ui,
                                    title,
                                    entry.closed_status,
                                    selected,
                                    selected,
                                );
                                let _ = render_grace_row_controls(ui, entry, title, selected);
                            });
                        }
                    }
                });
            }
        }

        let start = Instant::now();
        let id1 = Uuid::new_v4();
        let id2 = Uuid::new_v4();
        let mut grace = CleanUpGraceState::new(CleanUpMode::GraceWindow);
        grace.record_closed(
            GraceEntry::new(id1, TaskLifecycleStatus::Completed, start),
            TaskViewFilter::Remaining,
        );
        grace.record_closed(
            GraceEntry::new(id2, TaskLifecycleStatus::Dropped, start),
            TaskViewFilter::Remaining,
        );

        let mut ctx = new_headless_context(fovea_light_theme());
        let mut target = Offscreen::new(600.0, 240.0, 1.0).expect("offscreen init");
        let mut app = IdleGraceHarness {
            grace,
            tasks: vec![
                (id1, "稳态测试已完成任务".to_string()),
                (id2, "稳态测试已放弃任务".to_string()),
            ],
        };

        // Initial layout warm-up (at most 3 frames until settled).
        let mut now = start;
        for _ in 0..3 {
            now += Duration::from_millis(16);
            ctx.input.time = Some(now);
            let out = ctx.frame(&mut target, &mut app);
            assert!(out.drawn);
            if !out.repaint {
                break;
            }
        }

        // Confirm grace entries are actively rendered and scheduled for on-demand expiry.
        assert_eq!(app.grace.pending_count(), 2);
        assert_eq!(
            app.grace.next_expiry_deadline(),
            Some(start + DEFAULT_GRACE_DURATION)
        );
        assert!(find_node_bounds(&ctx, Role::Button, "清理已完成项 (2)").is_some());

        // 30 consecutive idle frames while in grace display state (total +480 ms < 3000 ms):
        // EVERY frame MUST report `repaint == false` (zero 60fps spin!).
        for frame_idx in 0..30 {
            now += Duration::from_millis(16);
            ctx.input.time = Some(now);
            assert!(
                !app.grace.sweep_expired(now),
                "grace entries must not expire before 3000 ms (frame #{frame_idx})"
            );
            let out = ctx.frame(&mut target, &mut app);
            assert!(
                !out.repaint,
                "active grace display idle frame #{frame_idx} must keep repaint == false"
            );
        }

        // Once the scheduled deadline arrives, sweeping removes both entries cleanly.
        let expired_now = start + DEFAULT_GRACE_DURATION;
        assert!(app.grace.sweep_expired(expired_now));
        assert!(app.grace.is_empty());
        assert_eq!(app.grace.next_expiry_deadline(), None);

        ctx.input.time = Some(expired_now);
        assert!(ctx.frame(&mut target, &mut app).drawn);
        assert!(find_node_bounds(&ctx, Role::Button, "清理已完成项 (2)").is_none());
    }

    // -----------------------------------------------------------------------
    // OPT-29: Inbox Clarified Clean Up Grace Buffer Tests
    // -----------------------------------------------------------------------

    #[test]
    fn inbox_cleanup_criteria_round_trip_persistence_and_evaluation() {
        use fovea_core::Storage;

        use super::{InboxCleanUpCriteria, SETTING_INBOX_CLEANUP_CRITERIA};

        assert_eq!(SETTING_INBOX_CLEANUP_CRITERIA, "inbox_cleanup_criteria");
        assert_eq!(
            InboxCleanUpCriteria::default(),
            InboxCleanUpCriteria::AssignedProject
        );

        for criteria in InboxCleanUpCriteria::ALL {
            let wire = criteria.as_str();
            assert_eq!(InboxCleanUpCriteria::from_str_loose(wire), Some(criteria));
            assert_eq!(InboxCleanUpCriteria::from_persisted_lossy(wire), criteria);
            assert!(!criteria.label().is_empty());
            assert!(!criteria.description().is_empty());
        }
        assert_eq!(
            InboxCleanUpCriteria::from_persisted_lossy("garbage"),
            InboxCleanUpCriteria::AssignedProject
        );

        // Truth table across all 4 clarification criteria
        assert!(InboxCleanUpCriteria::AssignedProject.is_clarified(true, false));
        assert!(!InboxCleanUpCriteria::AssignedProject.is_clarified(false, true));
        assert!(InboxCleanUpCriteria::AssignedTag.is_clarified(false, true));
        assert!(!InboxCleanUpCriteria::AssignedTag.is_clarified(true, false));
        assert!(InboxCleanUpCriteria::AssignedEither.is_clarified(true, false));
        assert!(InboxCleanUpCriteria::AssignedEither.is_clarified(false, true));
        assert!(!InboxCleanUpCriteria::AssignedEither.is_clarified(false, false));
        assert!(InboxCleanUpCriteria::AssignedBoth.is_clarified(true, true));
        assert!(!InboxCleanUpCriteria::AssignedBoth.is_clarified(true, false));
        assert!(!InboxCleanUpCriteria::AssignedBoth.is_clarified(false, true));

        // SQLite `settings` persistence round-trip
        let mut storage = Storage::open_in_memory().expect("in-memory sqlite");
        assert_eq!(
            InboxCleanUpCriteria::load_from_storage(&storage).unwrap(),
            InboxCleanUpCriteria::AssignedProject
        );
        InboxCleanUpCriteria::AssignedBoth
            .save_to_storage(&mut storage)
            .expect("save criteria");
        assert_eq!(
            InboxCleanUpCriteria::load_from_storage(&storage).unwrap(),
            InboxCleanUpCriteria::AssignedBoth
        );
    }

    #[test]
    fn inbox_clarified_holds_task_in_place_until_ctrl_k_or_view_switch() {
        use super::{GraceReason, format_inbox_clarified_pill_label};

        let t0 = StubTask::active("收件箱第 1 项：回复客户邮件");
        let t1 = StubTask::active("收件箱第 2 项：整理 Q4 规划");
        let t2 = StubTask::active("收件箱第 3 项：预订会议室");

        let before_inbox = vec![t0.clone(), t1.clone(), t2.clone()];
        let now = Instant::now();

        let entry = GraceEntry::capture_inbox_clarified_from_visible(
            &before_inbox,
            |t| t.id,
            t1.id,
            Some("Q4 冲刺".to_string()),
            now,
        );
        assert!(entry.is_inbox_clarified());
        assert_eq!(entry.clarified_project_title(), Some("Q4 冲刺"));
        assert_eq!(
            entry.reason,
            GraceReason::InboxClarified {
                target_project_title: Some("Q4 冲刺".to_string())
            }
        );
        assert_eq!(
            format_inbox_clarified_pill_label(entry.clarified_project_title()),
            "↪ 已归入「Q4 冲刺」· 待清理"
        );
        assert_eq!(format_inbox_clarified_pill_label(None), "↪ 已厘清 · 待清理");

        let mut grace = CleanUpGraceState::new(CleanUpMode::ManualCleanUp);
        assert!(grace.record_inbox_clarified(entry));
        assert_eq!(grace.pending_count(), 1);
        assert_eq!(grace.pending_inbox_clarified_count(), 1);
        assert_eq!(grace.pending_closed_count(), 0);
        assert!(grace.is_inbox_clarified(t1.id));

        // Underlying Inbox query (`project_id IS NULL`) no longer returns `t1` once project is assigned.
        let mut store = HashMap::new();
        store.insert(t1.id, t1.clone());
        let visible_after_assign = vec![t0.clone(), t2.clone()];
        let merged = merge_grace_tasks_into_visible(
            &grace,
            visible_after_assign.clone(),
            |t| t.id,
            |id| store.get(&id).cloned(),
        );
        assert_eq!(
            merged.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![t0.id, t1.id, t2.id],
            "clarified Inbox task must remain pinned at slot 1 without teleporting away"
        );

        // Switching view filter to `All` clears closed entries only, keeping InboxClarified intact.
        assert_eq!(grace.on_view_filter_changed(TaskViewFilter::All), 0);
        assert!(grace.is_inbox_clarified(t1.id));

        // Invoking Ctrl+K (`clean_up_all`) or switching views moves `t1` cleanly out of Inbox.
        assert_eq!(grace.clean_up_all(), 1);
        assert!(grace.is_empty());
        let after_cleanup = merge_grace_tasks_into_visible(
            &grace,
            visible_after_assign,
            |t| t.id,
            |id| store.get(&id).cloned(),
        );
        assert_eq!(
            after_cleanup.iter().map(|t| t.id).collect::<Vec<_>>(),
            vec![t0.id, t2.id]
        );
    }

    #[test]
    fn inbox_clarified_grace_window_expiry_and_sync_unclarified_removal() {
        use super::InboxCleanUpCriteria;

        let t0 = Instant::now();
        let task_id = Uuid::new_v4();
        let mut grace = CleanUpGraceState::new(CleanUpMode::GraceWindow)
            .with_inbox_criteria(InboxCleanUpCriteria::AssignedBoth);

        // Only project assigned when criteria is AssignedBoth -> not clarified yet
        assert!(!grace.sync_inbox_clarified(
            task_id,
            true,
            false,
            Some("项目 A".to_string()),
            Some(0),
            None,
            t0,
        ));
        assert!(grace.is_empty());

        // Both project and tag assigned -> buffered in-place
        assert!(grace.sync_inbox_clarified(
            task_id,
            true,
            true,
            Some("项目 A".to_string()),
            Some(0),
            None,
            t0,
        ));
        assert_eq!(grace.pending_inbox_clarified_count(), 1);
        assert_eq!(
            grace.next_expiry_deadline(),
            Some(t0 + DEFAULT_GRACE_DURATION)
        );

        // Reassigning to another project updates the label while preserving original slot hint
        assert!(grace.sync_inbox_clarified(
            task_id,
            true,
            true,
            Some("项目 B".to_string()),
            None,
            None,
            t0 + Duration::from_millis(500),
        ));
        let updated = grace.get(task_id).expect("still buffered");
        assert_eq!(updated.clarified_project_title(), Some("项目 B"));
        assert_eq!(updated.original_index_hint, Some(0));

        // Clearing project back to Inbox removes the InboxClarified buffer entry
        assert!(!grace.sync_inbox_clarified(
            task_id,
            false,
            true,
            None,
            None,
            None,
            t0 + Duration::from_millis(700),
        ));
        assert!(grace.is_empty());

        // Re-add and verify GraceWindow auto-expiry at 3000 ms
        assert!(grace.sync_inbox_clarified(
            task_id,
            true,
            true,
            Some("项目 B".to_string()),
            Some(0),
            None,
            t0,
        ));
        assert!(!grace.sweep_expired(t0 + Duration::from_millis(2999)));
        assert!(grace.sweep_expired(t0 + Duration::from_millis(3000)));
        assert!(grace.is_empty());

        // Immediate mode never buffers InboxClarified entries
        grace.set_mode(CleanUpMode::Immediate);
        assert!(!grace.sync_inbox_clarified(
            task_id,
            true,
            true,
            Some("项目 B".to_string()),
            Some(0),
            None,
            t0,
        ));
        assert!(grace.is_empty());
    }

    #[test]
    fn offscreen_inbox_clarified_pill_and_cleanup_150_dpi_light_dark_steady_state() {
        struct InboxClarifiedHarness {
            grace: CleanUpGraceState,
            task_id: Uuid,
            actions: Vec<CleanUpUiAction>,
        }

        impl App for InboxClarifiedHarness {
            fn ui(&mut self, ui: &mut Ui<'_>) {
                ui.column().w(560).p(12).gap(10).children(|ui| {
                    ui.row().w_fill().gap(8).items_center().children(|ui| {
                        ui.text("收件箱").text_size(20).font_bold().w_fill();
                        if let Some(act) = render_cleanup_bar_pill(
                            ui,
                            self.grace.pending_count(),
                            self.grace.mode(),
                        ) {
                            self.actions.push(act);
                            if act == CleanUpUiAction::CleanUpNow {
                                self.grace.clean_up_all();
                            }
                        }
                    });

                    if let Some(entry) = self.grace.get(self.task_id).cloned() {
                        ui.row().w_fill().gap(8).items_center().children(|ui| {
                            ui.text("规划发布清单").w_fill();
                            if let Some(act) =
                                render_grace_row_controls(ui, &entry, "规划发布清单", false)
                            {
                                self.actions.push(act);
                            }
                        });
                    }
                });
            }
        }

        for (theme_name, theme) in [("light", fovea_light_theme()), ("dark", fovea_dark_theme())] {
            let task_id = Uuid::new_v4();
            let mut grace = CleanUpGraceState::new(CleanUpMode::ManualCleanUp);
            grace.record_inbox_clarified(GraceEntry::new_inbox_clarified(
                task_id,
                Some("Q4 冲刺".to_string()),
                Instant::now(),
            ));

            let mut app = InboxClarifiedHarness {
                grace,
                task_id,
                actions: Vec::new(),
            };
            let mut ctx = new_headless_context(theme);
            let mut target = Offscreen::new(600.0, 200.0, 1.5).expect("150% DPI offscreen");

            for _ in 0..3 {
                assert!(ctx.frame(&mut target, &mut app).drawn);
            }

            assert!(
                has_label_text(&ctx, "↪ 已归入「Q4 冲刺」· 待清理"),
                "{theme_name}: expected soft InboxClarified status capsule"
            );
            assert!(
                find_node_bounds(&ctx, Role::Button, "清理已完成项 (1)").is_some(),
                "{theme_name}: expected Clean Up header pill"
            );

            // 30 consecutive steady-state frames at 150% DPI must keep `repaint == false`
            for frame_idx in 0..30 {
                let out = ctx.frame(&mut target, &mut app);
                assert!(
                    !out.repaint,
                    "{theme_name} 150% DPI InboxClarified steady-state frame #{frame_idx} must keep repaint == false"
                );
            }

            // Clicking Clean Up pill clears the clarified Inbox task
            click_node(
                &mut ctx,
                &mut target,
                &mut app,
                Role::Button,
                "清理已完成项 (1)",
            );
            assert!(app.grace.is_empty());
            assert!(app.actions.contains(&CleanUpUiAction::CleanUpNow));
            assert!(!has_label_text(&ctx, "↪ 已归入「Q4 冲刺」· 待清理"));
        }
    }
}
