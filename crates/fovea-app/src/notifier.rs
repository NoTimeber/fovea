//! Zero-idle-overhead due notification scheduler, anti-storm in-app banner, and toggleable
//! non-blocking desktop notification bridge (`F-60`).
//!
//! Normal render and scroll frames call [`DueNotificationScheduler::should_poll`] or
//! [`DueNotificationScheduler::poll_if_due`] in `O(1)` time without executing any SQLite query or
//! system call. Scans run strictly when data has changed, once per throttle interval (default 30s),
//! or immediately upon crossing local midnight (`00:00` / wake from sleep on a new date).

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::{Datelike, NaiveDate, NaiveDateTime, TimeDelta};
use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, Rect, Style, Ui};
use fovea_core::{TaskItemView, TaskUrgency};
use uuid::Uuid;

use crate::theme::{Palette, format_compact_schedule};
use crate::widgets::{canvas_activated, focusable_button_canvas};

/// Default minimum interval between background due-task scans (`30` seconds).
pub const DEFAULT_DUE_POLL_INTERVAL: Duration = Duration::from_secs(30);

/// Default snooze window applied when the user clicks `"稍后提醒"` (`15` minutes).
pub const DEFAULT_SNOOZE_DURATION: Duration = Duration::from_secs(15 * 60);

/// Maximum number of individual toast cards rendered simultaneously before collapsing into a
/// single anti-storm summary banner.
pub const MAX_INDIVIDUAL_TOASTS: usize = 3;

/// Urgency classification for a due notification banner item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord, Hash)]
pub enum DueAlertKind {
    /// Approaching deadline within the configured due-soon threshold (`即将到期`).
    DueSoon,
    /// Deadline has already passed (`已逾期`; prioritized above `DueSoon`).
    Overdue,
}

impl DueAlertKind {
    /// Simplified Chinese badge label for the alert severity.
    pub const fn label(self) -> &'static str {
        match self {
            Self::DueSoon => "即将到期",
            Self::Overdue => "已逾期",
        }
    }
}

/// Active in-app due notification queued for display in the non-blocking top banner.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ActiveDueToast {
    pub task_id: Uuid,
    pub title: String,
    pub project_name: Option<String>,
    pub kind: DueAlertKind,
    /// Compact human-readable deadline label (e.g. `"12/4 14:30"`).
    pub due_label: String,
    /// Canonical schedule fingerprint (e.g. `"2026-12-04T14:30"`) used to re-notify cleanly if the
    /// task is rescheduled to a different deadline.
    pub due_key: String,
}

impl ActiveDueToast {
    /// Constructs an [`ActiveDueToast`] from a hydrated [`TaskItemView`] when its orthogonal
    /// urgency relative to `now_local` is [`TaskUrgency::Overdue`] or [`TaskUrgency::DueSoon`].
    pub fn from_task_view(
        item: &TaskItemView,
        now_local: NaiveDateTime,
        due_soon_days: u32,
    ) -> Option<Self> {
        let urgency = item.urgency_with_threshold(now_local, due_soon_days);
        let kind = match urgency {
            TaskUrgency::Overdue => DueAlertKind::Overdue,
            TaskUrgency::DueSoon => DueAlertKind::DueSoon,
            TaskUrgency::None => return None,
        };
        let due = item.effective.effective_due_at.as_ref()?;
        let due_label = format_compact_schedule(due, "23:59", now_local.year());
        let due_key = due.as_str().to_string();
        Some(Self {
            task_id: item.task.id,
            title: item.task.title.clone(),
            project_name: item.project_title.clone(),
            kind,
            due_label,
            due_key,
        })
    }
}

/// Anti-storm presentation model derived from the active notification queue.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DueBannerDisplay {
    /// Between `1` and [`MAX_INDIVIDUAL_TOASTS`] individual items, sorted with `Overdue` first.
    Individual(Vec<ActiveDueToast>),
    /// More than [`MAX_INDIVIDUAL_TOASTS`] items collapsed into one calm summary card.
    Summarized {
        lead: ActiveDueToast,
        total_count: usize,
        overdue_count: usize,
        due_soon_count: usize,
        /// Merged summary title, e.g. `"“撰写周报”等 5 项动作已到期"`.
        headline: String,
        /// Breakdown subtitle, e.g. `"含 3 项已逾期 · 2 项即将到期"`.
        detail: String,
    },
}

/// Converts a slice of [`ActiveDueToast`] items into either individual cards (up to
/// [`MAX_INDIVIDUAL_TOASTS`]) or a single anti-storm summary.
pub fn summarize_due_toasts(toasts: &[ActiveDueToast]) -> Option<DueBannerDisplay> {
    if toasts.is_empty() {
        return None;
    }

    let mut ordered = toasts.to_vec();
    sort_toasts_by_priority(&mut ordered);

    if ordered.len() <= MAX_INDIVIDUAL_TOASTS {
        return Some(DueBannerDisplay::Individual(ordered));
    }

    let total_count = ordered.len();
    let overdue_count = ordered
        .iter()
        .filter(|t| t.kind == DueAlertKind::Overdue)
        .count();
    let due_soon_count = total_count - overdue_count;
    let lead = ordered.into_iter().next()?;

    let headline = if overdue_count > 0 {
        format!("“{}”等 {} 项动作已到期", lead.title, total_count)
    } else {
        format!("“{}”等 {} 项动作即将到期", lead.title, total_count)
    };

    let detail = match (overdue_count, due_soon_count) {
        (o, s) if o > 0 && s > 0 => format!("含 {o} 项已逾期 · {s} 项即将到期"),
        (o, 0) => format!("共 {o} 项已逾期"),
        (0, s) => format!("共 {s} 项即将到期"),
        _ => String::new(),
    };

    Some(DueBannerDisplay::Summarized {
        lead,
        total_count,
        overdue_count,
        due_soon_count,
        headline,
        detail,
    })
}

fn sort_toasts_by_priority(toasts: &mut [ActiveDueToast]) {
    // Stable sort keeps existing relative order within the same severity tier while placing
    // Overdue items ahead of DueSoon items.
    toasts.sort_by_key(|a| std::cmp::Reverse(a.kind));
}

/// Interactive action emitted by [`render_due_notification_banner`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NotificationUiAction {
    /// Navigate to and inspect the referenced due task.
    InspectTask(Uuid),
    /// Temporarily snooze a single due notification.
    Snooze(Uuid),
    /// Temporarily snooze all currently visible due notifications.
    SnoozeAll,
    /// Acknowledge and dismiss a single due notification.
    Dismiss(Uuid),
    /// Acknowledge and dismiss all currently visible due notifications.
    DismissAll,
}

/// Result summary returned by [`DueNotificationScheduler::poll_if_due`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct DuePollOutcome {
    /// `true` when the scan callback actually ran; `false` on O(1) throttled frames.
    pub polled: bool,
    /// `true` when local calendar date changed (`last_checked_date != now_local.date()`),
    /// signaling the host to refresh urgency badges, forecast dates, and newly unblocked tasks.
    pub date_changed: bool,
    /// Count of newly triggered (or escalated/rescheduled) due notifications surfaced by this poll.
    pub newly_triggered: usize,
}

/// Non-blocking payload dispatched to a [`SystemNotifier`] backend.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DesktopNotification {
    pub task_id: Option<Uuid>,
    pub title: String,
    pub body: String,
    pub kind: DueAlertKind,
}

/// Toggleable, non-blocking abstraction for platform desktop notifications.
///
/// Implementations must never block the UI thread or open focus-stealing modal dialogs.
pub trait SystemNotifier: Send + Sync {
    /// Returns whether desktop notifications are currently enabled.
    fn is_enabled(&self) -> bool {
        true
    }

    /// Delivers a non-blocking desktop notification.
    fn notify(&self, notification: &DesktopNotification);
}

/// Silent in-memory [`SystemNotifier`] that records dispatched notifications for unit and
/// headless `Offscreen` test assertions.
#[derive(Debug, Default)]
pub struct RecordingSystemNotifier {
    enabled: AtomicBool,
    records: Mutex<Vec<DesktopNotification>>,
}

impl RecordingSystemNotifier {
    /// Creates a new recording notifier with the given initial enabled state.
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            records: Mutex::new(Vec::new()),
        }
    }

    /// Enables or disables recording at runtime.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }

    /// Returns a snapshot of all recorded notifications in delivery order.
    pub fn recorded(&self) -> Vec<DesktopNotification> {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Returns the number of recorded notifications.
    pub fn count(&self) -> usize {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    /// Clears all recorded notifications.
    pub fn clear(&self) {
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
    }
}

impl SystemNotifier for RecordingSystemNotifier {
    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn notify(&self, notification: &DesktopNotification) {
        if !self.is_enabled() {
            return;
        }
        self.records
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .push(notification.clone());
    }
}

type DesktopNotificationHook = Box<dyn Fn(&DesktopNotification) + Send + Sync>;

/// Production-safe, zero-dependency, non-blocking desktop notifier.
///
/// Guarantees that no focus-stealing modal dialog (e.g. Win32 `MessageBoxW`) is ever shown while
/// allowing future platform toast bridges to attach an optional non-blocking handler hook.
pub struct SafeDesktopNotifier {
    enabled: AtomicBool,
    handler: Option<DesktopNotificationHook>,
}

impl Default for SafeDesktopNotifier {
    fn default() -> Self {
        Self::new(true)
    }
}

impl SafeDesktopNotifier {
    /// Creates a silent, non-blocking notifier suitable for desktop shells and headless runs.
    pub fn new(enabled: bool) -> Self {
        Self {
            enabled: AtomicBool::new(enabled),
            handler: None,
        }
    }

    /// Attaches an optional non-blocking platform sink callback.
    pub fn with_handler<F>(mut self, handler: F) -> Self
    where
        F: Fn(&DesktopNotification) + Send + Sync + 'static,
    {
        self.handler = Some(Box::new(handler));
        self
    }

    /// Enables or disables desktop notification dispatch at runtime.
    pub fn set_enabled(&self, enabled: bool) {
        self.enabled.store(enabled, Ordering::Relaxed);
    }
}

impl SystemNotifier for SafeDesktopNotifier {
    fn is_enabled(&self) -> bool {
        self.enabled.load(Ordering::Relaxed)
    }

    fn notify(&self, notification: &DesktopNotification) {
        if !self.is_enabled() {
            return;
        }
        if let Some(handler) = &self.handler {
            handler(notification);
        }
    }
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NotifiedRecord {
    due_key: String,
    kind: DueAlertKind,
}

/// Throttled due-notification scheduler with midnight date-rollover detection and anti-storm
/// deduplication.
///
/// Designed for immediate-mode UI loops: ordinary frames pay only an `O(1)` timestamp comparison
/// (`should_poll`) with zero SQLite reads and zero syscalls.
#[derive(Debug, Clone)]
pub struct DueNotificationScheduler {
    poll_interval: Duration,
    snooze_duration: Duration,
    last_poll_at: Option<Instant>,
    last_checked_date: Option<NaiveDate>,
    dirty: bool,
    midnight_rollover_pending: bool,
    notified_records: HashMap<Uuid, NotifiedRecord>,
    snoozed_until: HashMap<Uuid, NaiveDateTime>,
    active_toasts: Vec<ActiveDueToast>,
}

impl Default for DueNotificationScheduler {
    fn default() -> Self {
        Self::new()
    }
}

impl DueNotificationScheduler {
    /// Creates a new scheduler with the default `30`-second poll throttle and `15`-minute snooze.
    pub fn new() -> Self {
        Self::with_interval(DEFAULT_DUE_POLL_INTERVAL)
    }

    /// Creates a new scheduler with a custom minimum poll interval.
    pub fn with_interval(poll_interval: Duration) -> Self {
        Self {
            poll_interval,
            snooze_duration: DEFAULT_SNOOZE_DURATION,
            last_poll_at: None,
            last_checked_date: None,
            dirty: true,
            midnight_rollover_pending: false,
            notified_records: HashMap::new(),
            snoozed_until: HashMap::new(),
            active_toasts: Vec::new(),
        }
    }

    /// Configures the snooze duration used by [`Self::snooze`] and [`Self::snooze_all`].
    pub fn with_snooze_duration(mut self, snooze_duration: Duration) -> Self {
        self.snooze_duration = snooze_duration;
        self
    }

    /// Returns the configured minimum poll interval.
    pub const fn poll_interval(&self) -> Duration {
        self.poll_interval
    }

    /// Returns the most recently observed local calendar date, if any poll has occurred.
    pub const fn last_checked_date(&self) -> Option<NaiveDate> {
        self.last_checked_date
    }

    /// Marks the scheduler dirty after a task or project mutation so the next frame polls
    /// immediately without waiting for the 30-second throttle window.
    pub fn mark_dirty(&mut self) {
        self.dirty = true;
    }

    /// Returns `true` if a local calendar day rollover (`00:00` or sleep wake on a new day)
    /// occurred and the caller has not yet consumed the refresh flag.
    pub const fn needs_daily_refresh(&self) -> bool {
        self.midnight_rollover_pending
    }

    /// Consumes and clears the pending midnight-rollover refresh flag.
    pub fn take_daily_refresh_flag(&mut self) -> bool {
        std::mem::take(&mut self.midnight_rollover_pending)
    }

    /// Returns `true` when `now_local`'s calendar date differs from `last_checked_date`.
    pub fn has_date_changed(&self, now_local: NaiveDateTime) -> bool {
        self.last_checked_date
            .is_some_and(|prev_date| prev_date != now_local.date())
    }

    /// `O(1)` throttle guard checked on every render/scroll frame.
    ///
    /// Returns `false` on normal idle or scrolling frames inside the 30-second throttle window,
    /// guaranteeing zero SQLite queries and zero OS syscalls on regular frames.
    pub fn should_poll(&self, now: Instant) -> bool {
        self.dirty
            || self
                .last_poll_at
                .is_none_or(|prev| now.saturating_duration_since(prev) >= self.poll_interval)
    }

    /// Combined `O(1)` guard returning `true` when either [`Self::should_poll`] is due or the
    /// local calendar date crossed midnight (`last_checked_date != now_local.date()`).
    pub fn should_poll_at(&self, now_monotonic: Instant, now_local: NaiveDateTime) -> bool {
        self.should_poll(now_monotonic) || self.has_date_changed(now_local)
    }

    /// Executes `scan` only when polling is due (first run, after [`Self::mark_dirty`], after
    /// `poll_interval` elapsed, or upon crossing midnight).
    ///
    /// On throttled frames, returns [`DuePollOutcome::default()`] (`polled: false`) in `O(1)`
    /// without invoking `scan`.
    pub fn poll_if_due<F>(
        &mut self,
        now_monotonic: Instant,
        now_local: NaiveDateTime,
        system_notifier: Option<&dyn SystemNotifier>,
        scan: F,
    ) -> DuePollOutcome
    where
        F: FnOnce() -> Vec<ActiveDueToast>,
    {
        if !self.should_poll_at(now_monotonic, now_local) {
            return DuePollOutcome::default();
        }

        let date_changed = self.has_date_changed(now_local);
        if date_changed {
            self.midnight_rollover_pending = true;
        }
        self.last_poll_at = Some(now_monotonic);
        self.last_checked_date = Some(now_local.date());
        self.dirty = false;

        let candidates = scan();
        let newly_triggered = self.ingest_candidates(candidates, now_local, system_notifier);

        DuePollOutcome {
            polled: true,
            date_changed,
            newly_triggered,
        }
    }

    /// Returns the currently active in-app due notifications ordered by priority (`Overdue` first).
    pub fn active_toasts(&self) -> &[ActiveDueToast] {
        &self.active_toasts
    }

    /// Returns the number of active in-app due notifications.
    pub fn active_count(&self) -> usize {
        self.active_toasts.len()
    }

    /// Returns `true` when at least one due notification is queued for banner display.
    pub fn has_active_toasts(&self) -> bool {
        !self.active_toasts.is_empty()
    }

    /// Builds the current anti-storm banner display model, or `None` when empty.
    pub fn banner_display(&self) -> Option<DueBannerDisplay> {
        summarize_due_toasts(&self.active_toasts)
    }

    /// Dismisses a single active notification without re-triggering it until its deadline changes
    /// or its urgency escalates.
    pub fn dismiss(&mut self, task_id: Uuid) {
        self.active_toasts.retain(|toast| toast.task_id != task_id);
        self.snoozed_until.remove(&task_id);
    }

    /// Dismisses all currently active notifications.
    pub fn dismiss_all(&mut self) {
        self.active_toasts.clear();
        self.snoozed_until.clear();
    }

    /// Snoozes a single notification until `now_local + snooze_duration`.
    pub fn snooze(&mut self, task_id: Uuid, now_local: NaiveDateTime) {
        self.active_toasts.retain(|toast| toast.task_id != task_id);
        self.notified_records.remove(&task_id);
        if let Some(until) = add_duration_to_local(now_local, self.snooze_duration) {
            self.snoozed_until.insert(task_id, until);
        }
    }

    /// Snoozes all currently active notifications until `now_local + snooze_duration`.
    pub fn snooze_all(&mut self, now_local: NaiveDateTime) {
        let ids: Vec<Uuid> = self.active_toasts.iter().map(|t| t.task_id).collect();
        self.active_toasts.clear();
        let until = add_duration_to_local(now_local, self.snooze_duration);
        for id in ids {
            self.notified_records.remove(&id);
            if let Some(ts) = until {
                self.snoozed_until.insert(id, ts);
            }
        }
    }

    /// Applies a [`NotificationUiAction`] returned by [`render_due_notification_banner`].
    ///
    /// Note: [`NotificationUiAction::InspectTask`] leaves queue removal to the caller (or lets the
    /// user explicitly dismiss after reviewing), while `Snooze*` and `Dismiss*` update internal
    /// state immediately.
    pub fn apply_action(&mut self, action: NotificationUiAction, now_local: NaiveDateTime) {
        match action {
            NotificationUiAction::InspectTask(_) => {}
            NotificationUiAction::Snooze(id) => self.snooze(id, now_local),
            NotificationUiAction::SnoozeAll => self.snooze_all(now_local),
            NotificationUiAction::Dismiss(id) => self.dismiss(id),
            NotificationUiAction::DismissAll => self.dismiss_all(),
        }
    }

    fn ingest_candidates(
        &mut self,
        candidates: Vec<ActiveDueToast>,
        now_local: NaiveDateTime,
        system_notifier: Option<&dyn SystemNotifier>,
    ) -> usize {
        // Expire completed snooze windows.
        self.snoozed_until.retain(|_, &mut until| now_local < until);

        let live_ids: HashSet<Uuid> = candidates.iter().map(|c| c.task_id).collect();

        // Automatically clear resolved/completed/rescheduled tasks from active banners & memory.
        self.active_toasts
            .retain(|toast| live_ids.contains(&toast.task_id));
        self.notified_records.retain(|id, _| live_ids.contains(id));

        let mut newly_triggered = Vec::new();

        for candidate in candidates {
            if self
                .snoozed_until
                .get(&candidate.task_id)
                .is_some_and(|&until| now_local < until)
            {
                continue;
            }

            let already_notified =
                self.notified_records
                    .get(&candidate.task_id)
                    .is_some_and(|prev| {
                        prev.due_key == candidate.due_key && prev.kind >= candidate.kind
                    });

            if already_notified {
                // Keep live metadata (renamed title / project) fresh without re-alerting.
                if let Some(existing) = self
                    .active_toasts
                    .iter_mut()
                    .find(|t| t.task_id == candidate.task_id)
                {
                    existing.title = candidate.title;
                    existing.project_name = candidate.project_name;
                    existing.due_label = candidate.due_label;
                }
                continue;
            }

            self.notified_records.insert(
                candidate.task_id,
                NotifiedRecord {
                    due_key: candidate.due_key.clone(),
                    kind: candidate.kind,
                },
            );

            if let Some(existing) = self
                .active_toasts
                .iter_mut()
                .find(|t| t.task_id == candidate.task_id)
            {
                *existing = candidate.clone();
            } else {
                self.active_toasts.push(candidate.clone());
            }

            newly_triggered.push(candidate);
        }

        sort_toasts_by_priority(&mut self.active_toasts);

        let triggered_count = newly_triggered.len();
        if triggered_count > 0
            && let Some(notifier) = system_notifier
            && notifier.is_enabled()
        {
            dispatch_desktop_notifications(notifier, &newly_triggered);
        }

        triggered_count
    }
}

fn add_duration_to_local(now_local: NaiveDateTime, duration: Duration) -> Option<NaiveDateTime> {
    let delta = TimeDelta::from_std(duration).ok()?;
    now_local.checked_add_signed(delta)
}

fn dispatch_desktop_notifications(notifier: &dyn SystemNotifier, triggered: &[ActiveDueToast]) {
    let Some(display) = summarize_due_toasts(triggered) else {
        return;
    };

    match display {
        DueBannerDisplay::Individual(items) => {
            for item in items {
                let body = match item.project_name.as_deref() {
                    Some(project) => format!("{project} · 截止 {}", item.due_label),
                    None => format!("收件箱 · 截止 {}", item.due_label),
                };
                notifier.notify(&DesktopNotification {
                    task_id: Some(item.task_id),
                    title: format!("{}：{}", item.kind.label(), item.title),
                    body,
                    kind: item.kind,
                });
            }
        }
        DueBannerDisplay::Summarized {
            lead,
            headline,
            detail,
            overdue_count,
            ..
        } => {
            let kind = if overdue_count > 0 {
                DueAlertKind::Overdue
            } else {
                DueAlertKind::DueSoon
            };
            notifier.notify(&DesktopNotification {
                task_id: Some(lead.task_id),
                title: headline,
                body: detail,
                kind,
            });
        }
    }
}

/// Renders a refined, restrained non-modal due notification banner strip at the top of a stage.
///
/// Automatically resolves colors from `ui.theme()` via Fovea's [`Palette`]. Emits zero widgets
/// when `toasts` is empty, renders up to 3 compact individual cards, and automatically collapses
/// larger batches into an anti-storm summary banner (`"“<title>”等 N 项动作已到期"`).
pub fn render_due_notification_banner(
    ui: &mut Ui<'_>,
    toasts: &[ActiveDueToast],
) -> Option<NotificationUiAction> {
    let display = summarize_due_toasts(toasts)?;
    let theme = ui.theme();
    let palette = Palette::from_theme(&theme);
    render_due_notification_banner_with_palette(ui, &palette, &display)
}

pub(crate) fn render_due_notification_banner_with_palette(
    ui: &mut Ui<'_>,
    palette: &Palette,
    display: &DueBannerDisplay,
) -> Option<NotificationUiAction> {
    let mut action: Option<NotificationUiAction> = None;

    ui.column()
        .w_fill()
        .px(18)
        .pt(8)
        .pb(4)
        .gap(6)
        .children(|ui| match display {
            DueBannerDisplay::Individual(items) => {
                for toast in items {
                    let act = ui.key(("due-toast", toast.task_id), |ui| {
                        render_single_due_card(ui, palette, toast)
                    });
                    if action.is_none() && act.is_some() {
                        action = act;
                    }
                }
            }
            DueBannerDisplay::Summarized {
                lead,
                overdue_count,
                headline,
                detail,
                ..
            } => {
                let kind = if *overdue_count > 0 {
                    DueAlertKind::Overdue
                } else {
                    DueAlertKind::DueSoon
                };
                action = render_summarized_due_card(ui, palette, lead, kind, headline, detail);
            }
        });

    action
}

fn banner_colors(palette: &Palette, kind: DueAlertKind) -> (Color, Color, Color) {
    match kind {
        DueAlertKind::Overdue => {
            let accent = palette.overdue;
            let bg = if palette.is_dark {
                accent.alpha(0.14)
            } else {
                accent.alpha(0.08)
            };
            let border = accent.alpha(if palette.is_dark { 0.48 } else { 0.38 });
            (accent, bg, border)
        }
        DueAlertKind::DueSoon => {
            let accent = palette.due_soon;
            let bg = palette.due_soon_bg;
            let border = palette.due_soon_border;
            (accent, bg, border)
        }
    }
}

fn render_single_due_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    toast: &ActiveDueToast,
) -> Option<NotificationUiAction> {
    let (accent, bg, border) = banner_colors(palette, toast.kind);
    let icon = match toast.kind {
        DueAlertKind::Overdue => IconName::Alert,
        DueAlertKind::DueSoon => IconName::Bell,
    };
    let mut action: Option<NotificationUiAction> = None;

    ui.row()
        .w_fill()
        .bg(bg)
        .border(1, border)
        .rounded(8)
        .items_center()
        .children(|ui| {
            // Crisp left vertical severity accent stripe
            ui.container(Style::default().w(3).h(44).bg(accent).rounded(2));

            ui.row()
                .w_fill()
                .px(10)
                .py(7)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.icon(icon).size(15).text_color(accent);

                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.row().w_fill().gap(6).items_center().children(|ui| {
                            // Severity badge pill
                            ui.row()
                                .px(5)
                                .py(1)
                                .bg(accent.alpha(if palette.is_dark { 0.22 } else { 0.14 }))
                                .rounded(999)
                                .children(|ui| {
                                    ui.text(toast.kind.label())
                                        .text_size(10)
                                        .font_semibold()
                                        .text_color(accent);
                                });

                            ui.text(&toast.title)
                                .text_size(12.5)
                                .font_semibold()
                                .text_color(palette.text_primary)
                                .w_fill()
                                .truncate();
                        });

                        let subtitle = match toast.project_name.as_deref() {
                            Some(proj) => format!("{proj} · 截止 {}", toast.due_label),
                            None => format!("收件箱 · 截止 {}", toast.due_label),
                        };
                        ui.text(&subtitle)
                            .text_size(11)
                            .text_color(palette.text_secondary)
                            .truncate();
                    });

                    // Action buttons: 查看动作 | 稍后提醒 | × 知道了
                    if render_banner_action_pill(
                        ui,
                        palette,
                        "查看动作",
                        &format!("查看动作：{}", toast.title),
                        accent,
                        true,
                        60.0,
                    ) {
                        action = Some(NotificationUiAction::InspectTask(toast.task_id));
                    }

                    if render_banner_action_pill(
                        ui,
                        palette,
                        "稍后提醒",
                        &format!("稍后提醒：{}", toast.title),
                        palette.text_secondary,
                        false,
                        60.0,
                    ) && action.is_none()
                    {
                        action = Some(NotificationUiAction::Snooze(toast.task_id));
                    }

                    if render_banner_action_pill(
                        ui,
                        palette,
                        "× 知道了",
                        &format!("知道了：{}", toast.title),
                        palette.text_secondary,
                        false,
                        64.0,
                    ) && action.is_none()
                    {
                        action = Some(NotificationUiAction::Dismiss(toast.task_id));
                    }
                });
        });

    action
}

fn render_summarized_due_card(
    ui: &mut Ui<'_>,
    palette: &Palette,
    lead: &ActiveDueToast,
    kind: DueAlertKind,
    headline: &str,
    detail: &str,
) -> Option<NotificationUiAction> {
    let (accent, bg, border) = banner_colors(palette, kind);
    let icon = match kind {
        DueAlertKind::Overdue => IconName::Alert,
        DueAlertKind::DueSoon => IconName::Bell,
    };
    let mut action: Option<NotificationUiAction> = None;

    ui.row()
        .w_fill()
        .bg(bg)
        .border(1, border)
        .rounded(8)
        .items_center()
        .children(|ui| {
            ui.container(Style::default().w(3).h(48).bg(accent).rounded(2));

            ui.row()
                .w_fill()
                .px(10)
                .py(8)
                .gap(8)
                .items_center()
                .children(|ui| {
                    ui.icon(icon).size(16).text_color(accent);

                    ui.column().w_fill().gap(2).children(|ui| {
                        ui.text(headline)
                            .text_size(13)
                            .font_semibold()
                            .text_color(palette.text_primary)
                            .truncate();

                        let secondary = match lead.project_name.as_deref() {
                            Some(proj) => format!("{detail} · 首项来自「{proj}」"),
                            None => detail.to_string(),
                        };
                        ui.text(&secondary)
                            .text_size(11)
                            .text_color(palette.text_secondary)
                            .truncate();
                    });

                    if render_banner_action_pill(
                        ui,
                        palette,
                        "查看动作",
                        "查看首个到期动作",
                        accent,
                        true,
                        60.0,
                    ) {
                        action = Some(NotificationUiAction::InspectTask(lead.task_id));
                    }

                    if render_banner_action_pill(
                        ui,
                        palette,
                        "稍后提醒",
                        "稍后提醒全部到期动作",
                        palette.text_secondary,
                        false,
                        60.0,
                    ) && action.is_none()
                    {
                        action = Some(NotificationUiAction::SnoozeAll);
                    }

                    if render_banner_action_pill(
                        ui,
                        palette,
                        "× 知道了",
                        "忽略全部到期提醒",
                        palette.text_secondary,
                        false,
                        64.0,
                    ) && action.is_none()
                    {
                        action = Some(NotificationUiAction::DismissAll);
                    }
                });
        });

    action
}

fn render_banner_action_pill(
    ui: &mut Ui<'_>,
    palette: &Palette,
    label: &str,
    aria_label: &str,
    accent: Color,
    emphasized: bool,
    width: f32,
) -> bool {
    const HEIGHT: f32 = 24.0;
    let resp = focusable_button_canvas(ui, width, HEIGHT, &[Key::Space, Key::Enter])
        .aria_role(Role::Button)
        .aria_label(aria_label)
        .rounded(5)
        .paint(|p| {
            let hovered = p.response().hovered();
            let pressed = p.response().pressed();
            let fill = if emphasized {
                if pressed {
                    accent.alpha(0.28)
                } else if hovered {
                    accent.alpha(0.20)
                } else {
                    accent.alpha(if palette.is_dark { 0.18 } else { 0.12 })
                }
            } else if pressed {
                palette.toolbar_pressed
            } else if hovered {
                palette.toolbar_hover
            } else {
                palette
                    .stage_bg
                    .alpha(if palette.is_dark { 0.45 } else { 0.72 })
            };
            p.rounded(Rect::new(0.0, 0.0, width, HEIGHT), 5.0, fill);

            let fg = if emphasized {
                accent
            } else if hovered || pressed {
                palette.text_primary
            } else {
                palette.text_secondary
            };
            let font = if emphasized {
                Font::ui(11.0).weight(FontWeight::SEMIBOLD)
            } else {
                Font::ui(11.0).weight(FontWeight::MEDIUM)
            };
            let text_w = p.measure(font, label);
            let tx = ((width - text_w) / 2.0).max(3.0);
            p.text(font, (tx, 5.0), label, fg);
        });
    if resp.hovered() {
        ui.set_cursor(CursorIcon::Pointer);
    }
    canvas_activated(ui, &resp, false)
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::time::{Duration, Instant};

    use chrono::{NaiveDate, NaiveDateTime};
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Locale, Offscreen, Theme, Ui};
    use fovea_core::{
        EffectiveTaskAttributes, OrderMode, ProjectStatus, Task, TaskItemView, UtcTimestamp,
        normalize_due_at,
    };
    use uuid::Uuid;

    use super::{
        ActiveDueToast, DEFAULT_DUE_POLL_INTERVAL, DueAlertKind, DueBannerDisplay,
        DueNotificationScheduler, NotificationUiAction, RecordingSystemNotifier,
        SafeDesktopNotifier, SystemNotifier, render_due_notification_banner, summarize_due_toasts,
    };

    fn dt(year: i32, month: u32, day: u32, h: u32, m: u32) -> NaiveDateTime {
        NaiveDate::from_ymd_opt(year, month, day)
            .unwrap()
            .and_hms_opt(h, m, 0)
            .unwrap()
    }

    fn make_toast(
        title: &str,
        project: Option<&str>,
        kind: DueAlertKind,
        due_label: &str,
        due_key: &str,
    ) -> ActiveDueToast {
        ActiveDueToast {
            task_id: Uuid::new_v4(),
            title: title.to_string(),
            project_name: project.map(str::to_string),
            kind,
            due_label: due_label.to_string(),
            due_key: due_key.to_string(),
        }
    }

    struct BannerHarness {
        scheduler: DueNotificationScheduler,
        now_local: NaiveDateTime,
        actions: Vec<NotificationUiAction>,
    }

    impl App for BannerHarness {
        fn ui(&mut self, ui: &mut Ui<'_>) {
            if let Some(act) = render_due_notification_banner(ui, self.scheduler.active_toasts()) {
                self.scheduler.apply_action(act, self.now_local);
                self.actions.push(act);
            }
        }
    }

    fn headless_context(theme: Theme) -> Context {
        let mut ctx = Context::new(theme);
        ctx.set_locale(Locale::zh_cn());
        ctx
    }

    fn find_button_bounds(ctx: &Context, label: &str) -> Option<AccessRect> {
        let tree = ctx.accessibility();
        tree.nodes
            .iter()
            .find(|(_, node)| node.role() == Role::Button && node.label() == Some(label))
            .and_then(|(_, node)| node.bounds())
    }

    fn click_bounds(
        ctx: &mut Context,
        target: &mut Offscreen,
        app: &mut BannerHarness,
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
    fn scheduler_throttles_100_frames_to_single_scan_within_30_second_window() {
        let mut scheduler = DueNotificationScheduler::new();
        assert_eq!(scheduler.poll_interval(), DEFAULT_DUE_POLL_INTERVAL);

        let base = Instant::now();
        let now_local = dt(2026, 12, 4, 10, 0);
        let mut scan_calls = 0usize;

        // Simulate 100 consecutive frames spaced 16ms apart (~1.6 seconds total < 30s).
        for frame in 0..100u64 {
            let now = base + Duration::from_millis(frame * 16);
            if frame == 0 {
                assert!(scheduler.should_poll(now));
            } else {
                assert!(
                    !scheduler.should_poll(now),
                    "frame {frame} inside 30s window must return false in O(1)"
                );
            }
            let outcome = scheduler.poll_if_due(now, now_local, None, || {
                scan_calls += 1;
                Vec::new()
            });
            assert_eq!(outcome.polled, frame == 0);
        }
        assert_eq!(scan_calls, 1, "only the first frame should trigger a scan");

        // At +29.9s still throttled; at +30.0s eligible again.
        assert!(!scheduler.should_poll(base + Duration::from_millis(29_900)));
        assert!(scheduler.should_poll(base + Duration::from_secs(30)));

        let second = scheduler.poll_if_due(base + Duration::from_secs(30), now_local, None, || {
            scan_calls += 1;
            Vec::new()
        });
        assert!(second.polled);
        assert_eq!(scan_calls, 2);

        // Mutation marks scheduler dirty -> immediate scan on the very next frame.
        scheduler.mark_dirty();
        assert!(scheduler.should_poll(base + Duration::from_secs(30)));
        let dirty_poll = scheduler.poll_if_due(
            base + Duration::from_millis(30_016),
            now_local,
            None,
            || {
                scan_calls += 1;
                Vec::new()
            },
        );
        assert!(dirty_poll.polled);
        assert_eq!(scan_calls, 3);
    }

    #[test]
    fn scheduler_detects_midnight_rollover_and_flags_daily_refresh_even_inside_throttle() {
        let mut scheduler = DueNotificationScheduler::new();
        let base = Instant::now();
        let before_midnight = dt(2026, 12, 4, 23, 59);

        let initial = scheduler.poll_if_due(base, before_midnight, None, Vec::new);
        assert!(initial.polled);
        assert!(!initial.date_changed);
        assert!(!scheduler.needs_daily_refresh());
        assert_eq!(
            scheduler.last_checked_date(),
            Some(NaiveDate::from_ymd_opt(2026, 12, 4).unwrap())
        );

        // 5 seconds later the clock crosses 00:00 into 2026-12-05 (still inside 30s throttle!).
        let after_midnight = dt(2026, 12, 5, 0, 0);
        let t1 = base + Duration::from_secs(5);
        assert!(!scheduler.should_poll(t1));
        assert!(scheduler.has_date_changed(after_midnight));
        assert!(scheduler.should_poll_at(t1, after_midnight));

        let rollover = scheduler.poll_if_due(t1, after_midnight, None, Vec::new);
        assert!(rollover.polled);
        assert!(rollover.date_changed);
        assert!(scheduler.needs_daily_refresh());
        assert!(scheduler.take_daily_refresh_flag());
        assert!(!scheduler.needs_daily_refresh());
        assert_eq!(
            scheduler.last_checked_date(),
            Some(NaiveDate::from_ymd_opt(2026, 12, 5).unwrap())
        );
    }

    #[test]
    fn summarizes_more_than_three_due_toasts_to_prevent_notification_storms() {
        let t1 = make_toast(
            "撰写周报",
            Some("团队管理"),
            DueAlertKind::Overdue,
            "12/4 09:00",
            "2026-12-04T09:00",
        );
        let t2 = make_toast(
            "提交报销单",
            None,
            DueAlertKind::Overdue,
            "12/4 10:00",
            "2026-12-04T10:00",
        );
        let t3 = make_toast(
            "准备分享稿",
            Some("技术沙龙"),
            DueAlertKind::DueSoon,
            "12/5 14:00",
            "2026-12-05T14:00",
        );
        let t4 = make_toast(
            "核对合同条款",
            Some("法务"),
            DueAlertKind::DueSoon,
            "12/5 18:00",
            "2026-12-05T18:00",
        );
        let t5 = make_toast(
            "归档测试报告",
            Some("发布专项"),
            DueAlertKind::Overdue,
            "12/3 23:59",
            "2026-12-03T23:59",
        );

        // Up to 3 stays individual, with Overdue sorted ahead of DueSoon.
        let three = summarize_due_toasts(&[t3.clone(), t1.clone(), t2.clone()]).unwrap();
        match three {
            DueBannerDisplay::Individual(list) => {
                assert_eq!(list.len(), 3);
                assert_eq!(list[0].kind, DueAlertKind::Overdue);
                assert_eq!(list[1].kind, DueAlertKind::Overdue);
                assert_eq!(list[2].kind, DueAlertKind::DueSoon);
            }
            other => panic!("expected Individual for 3 items, got {other:?}"),
        }

        // 5 items collapse into a single summary headline and a single desktop notification.
        let five = vec![t1.clone(), t2, t3, t4, t5];
        let summary = summarize_due_toasts(&five).unwrap();
        match summary {
            DueBannerDisplay::Summarized {
                lead,
                total_count,
                overdue_count,
                due_soon_count,
                headline,
                detail,
            } => {
                assert_eq!(lead.title, "撰写周报");
                assert_eq!(total_count, 5);
                assert_eq!(overdue_count, 3);
                assert_eq!(due_soon_count, 2);
                assert_eq!(headline, "“撰写周报”等 5 项动作已到期");
                assert_eq!(detail, "含 3 项已逾期 · 2 项即将到期");
            }
            other => panic!("expected Summarized for 5 items, got {other:?}"),
        }

        // SystemNotifier receives 1 summarized notification instead of 5 separate alerts.
        let sink = RecordingSystemNotifier::new(true);
        let mut scheduler = DueNotificationScheduler::new();
        let outcome =
            scheduler.poll_if_due(Instant::now(), dt(2026, 12, 4, 11, 0), Some(&sink), || {
                five.clone()
            });
        assert_eq!(outcome.newly_triggered, 5);
        assert_eq!(sink.count(), 1);
        assert_eq!(sink.recorded()[0].title, "“撰写周报”等 5 项动作已到期");
    }

    #[test]
    fn deduplicates_dismissed_toasts_and_resurfaces_after_snooze_or_escalation() {
        let mut scheduler =
            DueNotificationScheduler::new().with_snooze_duration(Duration::from_secs(10 * 60));
        let sink = RecordingSystemNotifier::new(true);
        let task_id = Uuid::new_v4();
        let mut toast = ActiveDueToast {
            task_id,
            title: "发布评审".to_string(),
            project_name: Some("v0.2".to_string()),
            kind: DueAlertKind::DueSoon,
            due_label: "12/4 12:00".to_string(),
            due_key: "2026-12-04T12:00".to_string(),
        };

        let base = Instant::now();
        let t0_local = dt(2026, 12, 4, 11, 0);
        let first = scheduler.poll_if_due(base, t0_local, Some(&sink), || vec![toast.clone()]);
        assert_eq!(first.newly_triggered, 1);
        assert_eq!(scheduler.active_count(), 1);
        assert_eq!(sink.count(), 1);

        // Dismissing keeps it quiet on subsequent polls with the same due_key & severity.
        scheduler.dismiss(task_id);
        assert_eq!(scheduler.active_count(), 0);
        let second = scheduler.poll_if_due(
            base + Duration::from_secs(35),
            dt(2026, 12, 4, 11, 1),
            Some(&sink),
            || vec![toast.clone()],
        );
        assert_eq!(second.newly_triggered, 0);
        assert_eq!(scheduler.active_count(), 0);

        // Escalating from DueSoon -> Overdue re-triggers the alert!
        toast.kind = DueAlertKind::Overdue;
        let escalated = scheduler.poll_if_due(
            base + Duration::from_secs(70),
            dt(2026, 12, 4, 12, 1),
            Some(&sink),
            || vec![toast.clone()],
        );
        assert_eq!(escalated.newly_triggered, 1);
        assert_eq!(scheduler.active_count(), 1);
        assert_eq!(sink.count(), 2);

        // Snoozing hides it for 10 minutes, then re-surfaces after snooze expires.
        scheduler.snooze(task_id, dt(2026, 12, 4, 12, 1));
        assert_eq!(scheduler.active_count(), 0);
        let still_snoozed = scheduler.poll_if_due(
            base + Duration::from_secs(120),
            dt(2026, 12, 4, 12, 5),
            Some(&sink),
            || vec![toast.clone()],
        );
        assert_eq!(still_snoozed.newly_triggered, 0);
        assert_eq!(scheduler.active_count(), 0);

        let after_snooze = scheduler.poll_if_due(
            base + Duration::from_secs(180),
            dt(2026, 12, 4, 12, 12),
            Some(&sink),
            || vec![toast.clone()],
        );
        assert_eq!(after_snooze.newly_triggered, 1);
        assert_eq!(scheduler.active_count(), 1);
        assert_eq!(sink.count(), 3);
    }

    #[test]
    fn active_due_toast_from_task_view_and_safe_desktop_notifier_toggle_work_cleanly() {
        let now_utc = UtcTimestamp::parse("2026-12-04T02:00:00.000Z").unwrap();
        let due = normalize_due_at("2026-12-04T09:30").unwrap();
        let item = TaskItemView {
            task: Task {
                id: Uuid::new_v4(),
                title: "提交预算审批".to_string(),
                note: None,
                project_id: Some(Uuid::new_v4()),
                parent_task_id: None,
                order_mode: OrderMode::Parallel,
                sort_key: "a0".to_string(),
                defer_at: None,
                due_at: Some(due.clone()),
                flagged: false,
                estimated_minutes: None,
                repeat_rule: None,
                completed_at: None,
                dropped_at: None,
                created_at: now_utc.clone(),
                modified_at: now_utc,
                deleted_at: None,
            },
            project_title: Some("财务 Q4".to_string()),
            project_type: Some(fovea_core::ProjectType::Parallel),
            project_status: Some(ProjectStatus::Active),
            has_closed_ancestor: false,
            tags: Vec::new(),
            effective: EffectiveTaskAttributes {
                effective_due_at: Some(due),
                ..Default::default()
            },
            due_soon_days: 2,
            availability: fovea_core::TaskAvailability::Available,
            block_reason: None,
            is_next_action: true,
            subtask_count: 0,
            completed_subtask_count: 0,
            depth: 0,
        };

        let toast = ActiveDueToast::from_task_view(&item, dt(2026, 12, 4, 10, 0), 2)
            .expect("overdue task should yield ActiveDueToast");
        assert_eq!(toast.kind, DueAlertKind::Overdue);
        assert_eq!(toast.due_label, "12/4 09:30");
        assert_eq!(toast.project_name.as_deref(), Some("财务 Q4"));

        // SafeDesktopNotifier honors runtime enable/disable toggle without blocking.
        let calls = Arc::new(AtomicUsize::new(0));
        let calls_ref = Arc::clone(&calls);
        let notifier = SafeDesktopNotifier::new(false).with_handler(move |_| {
            calls_ref.fetch_add(1, Ordering::Relaxed);
        });
        assert!(!notifier.is_enabled());
        let mut scheduler = DueNotificationScheduler::new();
        let _ = scheduler.poll_if_due(
            Instant::now(),
            dt(2026, 12, 4, 10, 0),
            Some(&notifier),
            || vec![toast.clone()],
        );
        assert_eq!(calls.load(Ordering::Relaxed), 0);

        notifier.set_enabled(true);
        assert!(notifier.is_enabled());
        let mut scheduler2 = DueNotificationScheduler::new();
        let _ = scheduler2.poll_if_due(
            Instant::now(),
            dt(2026, 12, 4, 10, 0),
            Some(&notifier),
            || vec![toast],
        );
        assert_eq!(calls.load(Ordering::Relaxed), 1);
    }

    #[test]
    fn offscreen_due_banner_inspect_snooze_and_dismiss_interactions() {
        let t1 = make_toast(
            "撰写周报",
            Some("团队管理"),
            DueAlertKind::Overdue,
            "12/4 09:00",
            "2026-12-04T09:00",
        );
        let t2 = make_toast(
            "确认上线清单",
            Some("发布专项"),
            DueAlertKind::DueSoon,
            "12/5 18:00",
            "2026-12-05T18:00",
        );
        let t1_id = t1.task_id;
        let t2_id = t2.task_id;

        let mut scheduler = DueNotificationScheduler::new();
        let now_local = dt(2026, 12, 4, 11, 0);
        let _ = scheduler.poll_if_due(Instant::now(), now_local, None, || vec![t1, t2]);

        let mut harness = BannerHarness {
            scheduler,
            now_local,
            actions: Vec::new(),
        };

        let mut target = Offscreen::new(920.0, 260.0, 1.0).unwrap();
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        // Click "查看动作" on t1 -> InspectTask(t1_id)
        let inspect_btn =
            find_button_bounds(&ctx, "查看动作：撰写周报").expect("inspect button should exist");
        click_bounds(&mut ctx, &mut target, &mut harness, inspect_btn);
        assert_eq!(
            harness.actions.last(),
            Some(&NotificationUiAction::InspectTask(t1_id))
        );

        // Click "× 知道了" on t1 -> Dismiss(t1_id), leaving only t2
        let dismiss_btn =
            find_button_bounds(&ctx, "知道了：撰写周报").expect("dismiss button should exist");
        click_bounds(&mut ctx, &mut target, &mut harness, dismiss_btn);
        assert_eq!(
            harness.actions.last(),
            Some(&NotificationUiAction::Dismiss(t1_id))
        );
        assert_eq!(harness.scheduler.active_count(), 1);

        // Click "稍后提醒" on t2 -> Snooze(t2_id), banner clears to 0
        let snooze_btn =
            find_button_bounds(&ctx, "稍后提醒：确认上线清单").expect("snooze button should exist");
        click_bounds(&mut ctx, &mut target, &mut harness, snooze_btn);
        assert_eq!(
            harness.actions.last(),
            Some(&NotificationUiAction::Snooze(t2_id))
        );
        assert!(!harness.scheduler.has_active_toasts());
    }

    #[test]
    fn offscreen_summarized_due_banner_inspect_and_dismiss_all_in_dark_theme() {
        let toasts: Vec<ActiveDueToast> = (0..5)
            .map(|i| {
                make_toast(
                    if i == 0 {
                        "撰写周报"
                    } else {
                        "批量到期任务"
                    },
                    Some("核心项目"),
                    if i < 3 {
                        DueAlertKind::Overdue
                    } else {
                        DueAlertKind::DueSoon
                    },
                    "12/4 09:00",
                    "2026-12-04T09:00",
                )
            })
            .collect();
        let lead_id = toasts[0].task_id;

        let mut scheduler = DueNotificationScheduler::new();
        let now_local = dt(2026, 12, 4, 11, 0);
        let _ = scheduler.poll_if_due(Instant::now(), now_local, None, || toasts);

        let mut harness = BannerHarness {
            scheduler,
            now_local,
            actions: Vec::new(),
        };

        let mut target = Offscreen::new(920.0, 200.0, 1.0).unwrap();
        let mut ctx = headless_context(Theme::dark());
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let inspect_lead =
            find_button_bounds(&ctx, "查看首个到期动作").expect("summary inspect button");
        click_bounds(&mut ctx, &mut target, &mut harness, inspect_lead);
        assert_eq!(
            harness.actions.last(),
            Some(&NotificationUiAction::InspectTask(lead_id))
        );

        let dismiss_all =
            find_button_bounds(&ctx, "忽略全部到期提醒").expect("summary dismiss-all button");
        click_bounds(&mut ctx, &mut target, &mut harness, dismiss_all);
        assert_eq!(
            harness.actions.last(),
            Some(&NotificationUiAction::DismissAll)
        );
        assert!(!harness.scheduler.has_active_toasts());
    }

    #[test]
    fn resolved_tasks_clear_active_banner_and_rescheduled_due_key_retriggers() {
        let mut scheduler = DueNotificationScheduler::new();
        let sink = RecordingSystemNotifier::new(true);
        let task_id = Uuid::new_v4();
        let mut toast = ActiveDueToast {
            task_id,
            title: "跟进客户需求".to_string(),
            project_name: Some("商务合作".to_string()),
            kind: DueAlertKind::DueSoon,
            due_label: "12/4 18:00".to_string(),
            due_key: "2026-12-04T18:00".to_string(),
        };

        let base = Instant::now();
        let _ = scheduler.poll_if_due(base, dt(2026, 12, 4, 10, 0), Some(&sink), || {
            vec![toast.clone()]
        });
        assert_eq!(scheduler.active_count(), 1);
        assert_eq!(sink.count(), 1);

        // Rescheduling to a different due_key re-triggers notification cleanly.
        scheduler.dismiss(task_id);
        toast.due_label = "12/5 10:00".to_string();
        toast.due_key = "2026-12-05T10:00".to_string();
        scheduler.mark_dirty();
        let rescheduled = scheduler.poll_if_due(
            base + Duration::from_secs(1),
            dt(2026, 12, 4, 10, 1),
            Some(&sink),
            || vec![toast.clone()],
        );
        assert_eq!(rescheduled.newly_triggered, 1);
        assert_eq!(scheduler.active_count(), 1);
        assert_eq!(sink.count(), 2);

        // Completing/removing task from candidates automatically clears the active banner.
        scheduler.mark_dirty();
        let cleared = scheduler.poll_if_due(
            base + Duration::from_secs(2),
            dt(2026, 12, 4, 10, 2),
            Some(&sink),
            Vec::new,
        );
        assert_eq!(cleared.newly_triggered, 0);
        assert!(!scheduler.has_active_toasts());
    }

    #[test]
    fn offscreen_empty_banner_renders_zero_buttons_and_snooze_all_clears_summary() {
        let scheduler = DueNotificationScheduler::new();
        let now_local = dt(2026, 12, 4, 11, 0);
        let mut harness = BannerHarness {
            scheduler,
            now_local,
            actions: Vec::new(),
        };
        let mut target = Offscreen::new(920.0, 200.0, 1.0).unwrap();
        let mut ctx = headless_context(Theme::light());
        assert!(ctx.frame(&mut target, &mut harness).drawn);
        let button_count = ctx
            .accessibility()
            .nodes
            .iter()
            .filter(|(_, node)| node.role() == Role::Button)
            .count();
        assert_eq!(button_count, 0, "empty toast queue must emit zero buttons");

        // Populate 4 DueSoon items -> summarized banner with SnoozeAll button.
        let batch: Vec<ActiveDueToast> = (0..4)
            .map(|i| {
                make_toast(
                    &format!("即将到期事项 #{i}"),
                    None,
                    DueAlertKind::DueSoon,
                    "12/5 23:59",
                    "2026-12-05T23:59",
                )
            })
            .collect();
        let _ = harness
            .scheduler
            .poll_if_due(Instant::now(), now_local, None, || batch);
        assert!(ctx.frame(&mut target, &mut harness).drawn);

        let snooze_all_btn =
            find_button_bounds(&ctx, "稍后提醒全部到期动作").expect("summary snooze-all button");
        click_bounds(&mut ctx, &mut target, &mut harness, snooze_all_btn);
        assert_eq!(
            harness.actions.last(),
            Some(&NotificationUiAction::SnoozeAll)
        );
        assert!(!harness.scheduler.has_active_toasts());
    }
}
