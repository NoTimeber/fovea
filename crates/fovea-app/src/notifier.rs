//! Zero-idle-overhead due notification scheduler, anti-storm in-app banner, and toggleable
//! non-blocking desktop notification bridge (`F-60`).
//!
//! Normal render and scroll frames call [`DueNotificationScheduler::should_poll`] or
//! [`DueNotificationScheduler::poll_if_due`] in `O(1)` time without executing any SQLite query or
//! system call. Scans run strictly when data has changed, once per throttle interval (default 30s),
//! immediately upon crossing a calendar minute boundary (including local midnight `00:00`), or
//! when a snoozed reminder expires.

use std::collections::{HashMap, HashSet};
use std::sync::Mutex;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};

use chrono::{DateTime, Datelike, NaiveDate, NaiveDateTime, TimeDelta, Timelike, Utc};
use cpui::accesskit::Role;
use cpui::{Color, CursorIcon, Font, FontWeight, IconName, Key, Rect, Style, Ui};
use fovea_core::{
    DefaultTimes, ReminderNotification, ReminderTriggerKind, ScheduleKind, TaskItemView,
    TaskUrgency,
};
use uuid::Uuid;

use crate::theme::{Palette, format_compact_schedule_for_kind};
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
    /// urgency relative to `now_local` is [`TaskUrgency::Overdue`] or [`TaskUrgency::DueSoon`],
    /// folding [`DefaultTimes::FACTORY`].
    pub fn from_task_view(
        item: &TaskItemView,
        now_local: NaiveDateTime,
        due_soon_days: u32,
    ) -> Option<Self> {
        Self::from_task_view_with_default_times(
            item,
            now_local,
            due_soon_days,
            DefaultTimes::FACTORY,
        )
    }

    /// Constructs an [`ActiveDueToast`] from a hydrated [`TaskItemView`], folding the user's
    /// configured [`DefaultTimes`] in `due_label`.
    pub fn from_task_view_with_default_times(
        item: &TaskItemView,
        now_local: NaiveDateTime,
        due_soon_days: u32,
        default_times: DefaultTimes,
    ) -> Option<Self> {
        let urgency = item.urgency_with_threshold(now_local, due_soon_days);
        let kind = match urgency {
            TaskUrgency::Overdue => DueAlertKind::Overdue,
            TaskUrgency::DueSoon => DueAlertKind::DueSoon,
            TaskUrgency::None => return None,
        };
        let due = item.effective.effective_due_at.as_ref()?;
        let due_label = format_compact_schedule_for_kind(
            due,
            ScheduleKind::Due,
            default_times,
            now_local.year(),
        );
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

impl<T: SystemNotifier + ?Sized> SystemNotifier for std::sync::Arc<T> {
    fn is_enabled(&self) -> bool {
        (**self).is_enabled()
    }

    fn notify(&self, notification: &DesktopNotification) {
        (**self).notify(notification);
    }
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

/// Encodes `text` into a fixed-capacity NUL-terminated UTF-16 buffer `dst`.
///
/// Guarantees:
/// - Embedded NUL characters (`'\0'`) are replaced with spaces so Win32 never truncates early.
/// - Complete Unicode scalar values (including UTF-16 surrogate pairs such as Emoji) are never
///   split across the capacity boundary.
/// - Every unused slot and the final slot (`dst[N - 1]`) are zeroed (`0`).
pub(crate) fn encode_utf16_fixed<const N: usize>(text: &str, dst: &mut [u16; N]) -> usize {
    dst.fill(0);
    if N <= 1 {
        return 0;
    }

    let max_units = N - 1;
    let mut written = 0usize;
    let mut buf = [0u16; 2];

    for ch in text.chars() {
        let sanitized = if ch == '\0' { ' ' } else { ch };
        let encoded = sanitized.encode_utf16(&mut buf);
        if written + encoded.len() > max_units {
            break;
        }
        for &unit in encoded.iter() {
            dst[written] = unit;
            written += 1;
        }
    }

    dst[written] = 0;
    written
}

fn env_flag_enabled(var_name: &str) -> bool {
    std::env::var_os(var_name).is_some_and(|val| {
        let s = val.to_string_lossy();
        let trimmed = s.trim();
        !trimmed.is_empty()
            && !trimmed.eq_ignore_ascii_case("0")
            && !trimmed.eq_ignore_ascii_case("false")
            && !trimmed.eq_ignore_ascii_case("no")
            && !trimmed.eq_ignore_ascii_case("off")
    })
}

#[cfg(target_os = "windows")]
fn os_notifications_disabled_by_env() -> bool {
    env_flag_enabled("FOVEA_DISABLE_OS_NOTIFICATIONS")
}

#[cfg(target_os = "windows")]
#[allow(unsafe_code)]
mod win32_notifier {
    use std::ffi::c_void;
    use std::fmt;
    use std::mem::{size_of, zeroed};
    use std::ptr::{null, null_mut, without_provenance, without_provenance_mut};
    use std::sync::atomic::{AtomicBool, AtomicU32, AtomicUsize, Ordering};
    use std::sync::{Arc, Mutex, mpsc};
    use std::thread::{self, JoinHandle};

    use super::{
        DesktopNotification, DueAlertKind, SystemNotifier, encode_utf16_fixed, env_flag_enabled,
        os_notifications_disabled_by_env,
    };

    type Bool = i32;
    type Dword = u32;
    type Uint = u32;
    type Atom = u16;
    type Handle = *mut c_void;
    type Hwnd = Handle;
    type Hinstance = Handle;
    type Hicon = Handle;
    type Hcursor = Handle;
    type Hbrush = Handle;
    type Hmenu = Handle;
    type Wparam = usize;
    type Lparam = isize;
    type Lresult = isize;
    type WndProc = unsafe extern "system" fn(Hwnd, Uint, Wparam, Lparam) -> Lresult;

    const NIM_ADD: Dword = 0x0000_0000;
    const NIM_MODIFY: Dword = 0x0000_0001;
    const NIM_DELETE: Dword = 0x0000_0002;

    const NIF_ICON: Uint = 0x0000_0002;
    const NIF_TIP: Uint = 0x0000_0004;
    const NIF_INFO: Uint = 0x0000_0010;

    const NIIF_INFO: Dword = 0x0000_0001;
    const NIIF_WARNING: Dword = 0x0000_0002;

    const ERROR_CLASS_ALREADY_EXISTS: Dword = 1410;
    const IDI_INFORMATION_ID: usize = 32516;

    static NEXT_ICON_ID: AtomicU32 = AtomicU32::new(1);

    fn hwnd_message() -> Hwnd {
        without_provenance_mut((-3isize) as usize)
    }

    fn idi_information() -> *const u16 {
        without_provenance(IDI_INFORMATION_ID)
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct NotifyIconDataW {
        pub(super) cb_size: Dword,
        pub(super) h_wnd: Hwnd,
        pub(super) u_id: Uint,
        pub(super) u_flags: Uint,
        pub(super) u_callback_message: Uint,
        pub(super) h_icon: Hicon,
        pub(super) sz_tip: [u16; 128],
        pub(super) dw_state: Dword,
        pub(super) dw_state_mask: Dword,
        pub(super) sz_info: [u16; 256],
        pub(super) u_timeout_or_version: Uint,
        pub(super) sz_info_title: [u16; 64],
        pub(super) dw_info_flags: Dword,
        guid_item: Guid,
        h_balloon_icon: Hicon,
    }

    #[repr(C)]
    struct WndClassW {
        style: Uint,
        lpfn_wnd_proc: Option<WndProc>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: Hinstance,
        h_icon: Hicon,
        h_cursor: Hcursor,
        hbr_background: Hbrush,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
        fn GetLastError() -> Dword;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
        fn DefWindowProcW(h_wnd: Hwnd, msg: Uint, w_param: Wparam, l_param: Lparam) -> Lresult;
        fn RegisterClassW(lp_wnd_class: *const WndClassW) -> Atom;
        fn CreateWindowExW(
            dw_ex_style: Dword,
            lp_class_name: *const u16,
            lp_window_name: *const u16,
            dw_style: Dword,
            x: i32,
            y: i32,
            n_width: i32,
            n_height: i32,
            h_wnd_parent: Hwnd,
            h_menu: Hmenu,
            h_instance: Hinstance,
            lp_param: *mut c_void,
        ) -> Hwnd;
        fn DestroyWindow(h_wnd: Hwnd) -> Bool;
        fn LoadIconW(h_instance: Hinstance, lp_icon_name: *const u16) -> Hicon;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn Shell_NotifyIconW(dw_message: Dword, lp_data: *mut NotifyIconDataW) -> Bool;
    }

    unsafe extern "system" fn notifier_wnd_proc(
        hwnd: Hwnd,
        msg: Uint,
        wparam: Wparam,
        lparam: Lparam,
    ) -> Lresult {
        // SAFETY: Delegates all window messages for the hidden message-only window to Win32's
        // default window procedure.
        unsafe { DefWindowProcW(hwnd, msg, wparam, lparam) }
    }

    pub(super) fn build_notify_icon_data(
        hwnd: Hwnd,
        icon_id: u32,
        h_icon: Hicon,
        notification: &DesktopNotification,
    ) -> NotifyIconDataW {
        // SAFETY: `NotifyIconDataW` is a `#[repr(C)]` plain-old-data Win32 struct where all-zero
        // bit patterns are valid.
        let mut nid: NotifyIconDataW = unsafe { zeroed() };
        nid.cb_size = size_of::<NotifyIconDataW>() as Dword;
        nid.h_wnd = hwnd;
        nid.u_id = icon_id;
        nid.u_flags = NIF_TIP | NIF_INFO | if h_icon.is_null() { 0 } else { NIF_ICON };
        nid.h_icon = h_icon;

        encode_utf16_fixed("Fovea", &mut nid.sz_tip);

        let title_text = if notification.title.trim().is_empty() {
            "Fovea"
        } else {
            notification.title.as_str()
        };
        encode_utf16_fixed(title_text, &mut nid.sz_info_title);

        // Win32 `Shell_NotifyIconW` suppresses the balloon if `szInfo` is empty; fall back to
        // the title so notifications are never silently dropped.
        let body_text = if notification.body.trim().is_empty() {
            title_text
        } else {
            notification.body.as_str()
        };
        encode_utf16_fixed(body_text, &mut nid.sz_info);

        nid.dw_info_flags = match notification.kind {
            DueAlertKind::Overdue => NIIF_WARNING,
            DueAlertKind::DueSoon => NIIF_INFO,
        };
        nid
    }

    struct Win32ShellSession {
        hwnd: Hwnd,
        h_icon: Hicon,
        owned_icon: Option<crate::app_icon::OwnedHicon>,
        icon_id: u32,
        icon_added: bool,
    }

    impl Win32ShellSession {
        fn create(icon_id: u32) -> Option<Self> {
            let mut class_name = [0u16; 64];
            encode_utf16_fixed("FoveaDesktopNotifierMsgWindow", &mut class_name);
            let mut window_name = [0u16; 32];
            encode_utf16_fixed("Fovea Notifier", &mut window_name);

            // SAFETY: Calling `GetModuleHandleW(null)` returns the current executable's module
            // handle without transferring ownership.
            let h_instance = unsafe { GetModuleHandleW(null()) };

            let wc = WndClassW {
                style: 0,
                lpfn_wnd_proc: Some(notifier_wnd_proc),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance,
                h_icon: null_mut(),
                h_cursor: null_mut(),
                hbr_background: null_mut(),
                lpsz_menu_name: null(),
                lpsz_class_name: class_name.as_ptr(),
            };

            // SAFETY: `wc` and `class_name` remain alive and valid for the duration of
            // `RegisterClassW`. Duplicate class registration in the same process is tolerated via
            // `ERROR_CLASS_ALREADY_EXISTS`.
            let atom = unsafe { RegisterClassW(&wc) };
            if atom == 0 {
                // SAFETY: `GetLastError` is always safe to call after a failed Win32 API call.
                let err = unsafe { GetLastError() };
                if err != ERROR_CLASS_ALREADY_EXISTS {
                    return None;
                }
            }

            // SAFETY: `class_name` and `window_name` are valid NUL-terminated UTF-16 buffers.
            // Prefer a message-only window (`HWND_MESSAGE`), falling back to a hidden top-level
            // window if needed.
            let mut hwnd = unsafe {
                CreateWindowExW(
                    0,
                    class_name.as_ptr(),
                    window_name.as_ptr(),
                    0,
                    0,
                    0,
                    0,
                    0,
                    hwnd_message(),
                    null_mut(),
                    h_instance,
                    null_mut(),
                )
            };
            if hwnd.is_null() {
                // SAFETY: Fallback hidden top-level window with identical NUL-terminated strings.
                hwnd = unsafe {
                    CreateWindowExW(
                        0,
                        class_name.as_ptr(),
                        window_name.as_ptr(),
                        0,
                        0,
                        0,
                        0,
                        0,
                        null_mut(),
                        null_mut(),
                        h_instance,
                        null_mut(),
                    )
                };
            }
            if hwnd.is_null() {
                return None;
            }

            let (h_icon, owned_icon) = match crate::app_icon::create_fovea_small_hicon() {
                Some(owned) => (owned.raw(), Some(owned)),
                None => {
                    // SAFETY: Loading a predefined shared system icon (`IDI_INFORMATION`) with null
                    // `hInstance` returns a shared handle that does not require `DestroyIcon`.
                    (unsafe { LoadIconW(null_mut(), idi_information()) }, None)
                }
            };

            Some(Self {
                hwnd,
                h_icon,
                owned_icon,
                icon_id,
                icon_added: false,
            })
        }

        fn deliver(&mut self, notification: &DesktopNotification) -> bool {
            let mut nid =
                build_notify_icon_data(self.hwnd, self.icon_id, self.h_icon, notification);
            if !self.icon_added {
                // SAFETY: `nid` has `cb_size == size_of::<NotifyIconDataW>()` and valid UTF-16
                // buffers plus live `hwnd` owned by this worker thread.
                let ok = unsafe { Shell_NotifyIconW(NIM_ADD, &mut nid) } != 0;
                if ok {
                    self.icon_added = true;
                }
                ok
            } else {
                // SAFETY: `nid` is initialized with valid size, handle, and NUL-terminated strings.
                let mut ok = unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut nid) } != 0;
                if !ok {
                    // Explorer may have restarted and dropped existing tray entries; retry NIM_ADD.
                    // SAFETY: Same valid `nid` buffer.
                    ok = unsafe { Shell_NotifyIconW(NIM_ADD, &mut nid) } != 0;
                    self.icon_added = ok;
                }
                ok
            }
        }
    }

    impl Drop for Win32ShellSession {
        fn drop(&mut self) {
            if self.icon_added {
                // SAFETY: Zeroed `NotifyIconDataW` with valid `cb_size`, `h_wnd`, and `u_id` is
                // the exact payload expected by `Shell_NotifyIconW(NIM_DELETE, ...)`.
                let mut nid: NotifyIconDataW = unsafe { zeroed() };
                nid.cb_size = size_of::<NotifyIconDataW>() as Dword;
                nid.h_wnd = self.hwnd;
                nid.u_id = self.icon_id;
                // SAFETY: Best-effort icon cleanup on shutdown; failure is harmless.
                unsafe {
                    let _ = Shell_NotifyIconW(NIM_DELETE, &mut nid);
                }
                self.icon_added = false;
            }
            if !self.hwnd.is_null() {
                // SAFETY: `hwnd` was created on this worker thread and is destroyed once on drop.
                unsafe {
                    let _ = DestroyWindow(self.hwnd);
                }
                self.hwnd = null_mut();
            }
            self.h_icon = null_mut();
            self.owned_icon = None;
        }
    }

    /// Production Windows desktop [`SystemNotifier`] backed by a non-blocking background worker
    /// thread and Win32 `Shell_NotifyIconW` (`shell32.dll` / `user32.dll` / `kernel32.dll`).
    ///
    /// Calling [`SystemNotifier::notify`] on the UI thread performs only an `mpsc::Sender::send`
    /// (`< 1 µs`), never blocking rendering or opening focus-stealing modal dialogs. Dropping the
    /// notifier gracefully shuts down the worker thread and deletes any registered tray icon via
    /// `Shell_NotifyIconW(NIM_DELETE, ...)`.
    pub struct WindowsSystemNotifier {
        enabled: AtomicBool,
        sender: Mutex<Option<mpsc::Sender<DesktopNotification>>>,
        worker: Mutex<Option<JoinHandle<()>>>,
        delivered_count: Arc<AtomicUsize>,
        error_count: Arc<AtomicUsize>,
    }

    impl Default for WindowsSystemNotifier {
        fn default() -> Self {
            Self::new()
        }
    }

    impl fmt::Debug for WindowsSystemNotifier {
        fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
            f.debug_struct("WindowsSystemNotifier")
                .field("enabled", &self.enabled.load(Ordering::Relaxed))
                .field("delivered_count", &self.delivered_count())
                .field("error_count", &self.error_count())
                .finish()
        }
    }

    impl WindowsSystemNotifier {
        /// Starts a lightweight background worker thread for non-blocking native Windows desktop
        /// notifications.
        pub fn new() -> Self {
            let (tx, rx) = mpsc::channel::<DesktopNotification>();
            let delivered_count = Arc::new(AtomicUsize::new(0));
            let error_count = Arc::new(AtomicUsize::new(0));
            let delivered_ref = Arc::clone(&delivered_count);
            let error_ref = Arc::clone(&error_count);
            let icon_id = NEXT_ICON_ID.fetch_add(1, Ordering::Relaxed);

            // In production binaries (`!cfg!(test)`), deliver directly to the Windows Shell unless
            // explicitly suppressed via `FOVEA_DISABLE_OS_NOTIFICATIONS`. Under `cargo test`, the
            // full worker thread and `NOTIFYICONDATAW` payload builder still execute without
            // popping up real desktop balloons unless `FOVEA_ENABLE_OS_NOTIFICATIONS_IN_TESTS=1`.
            let suppress_shell_popup = os_notifications_disabled_by_env()
                || (cfg!(test) && !env_flag_enabled("FOVEA_ENABLE_OS_NOTIFICATIONS_IN_TESTS"));

            let worker = thread::Builder::new()
                .name("fovea-win-notifier".to_string())
                .spawn(move || {
                    let mut session: Option<Win32ShellSession> = None;

                    while let Ok(notification) = rx.recv() {
                        if suppress_shell_popup || os_notifications_disabled_by_env() {
                            let _ = build_notify_icon_data(
                                null_mut(),
                                icon_id,
                                null_mut(),
                                &notification,
                            );
                            delivered_ref.fetch_add(1, Ordering::Relaxed);
                            continue;
                        }

                        // While Fovea's tray icon is resident (`crate::tray`), show the balloon on
                        // it: the user must never see two Fovea icons. Any icon of our own from
                        // before the tray started is removed by dropping the session.
                        if let Some(target) = crate::tray::shared_icon_target() {
                            session = None;
                            if crate::tray::show_balloon(target, &notification) {
                                delivered_ref.fetch_add(1, Ordering::Relaxed);
                            } else {
                                error_ref.fetch_add(1, Ordering::Relaxed);
                            }
                            continue;
                        }

                        if session.is_none() {
                            session = Win32ShellSession::create(icon_id);
                        }

                        if let Some(shell) = session.as_mut() {
                            if shell.deliver(&notification) {
                                delivered_ref.fetch_add(1, Ordering::Relaxed);
                            } else {
                                error_ref.fetch_add(1, Ordering::Relaxed);
                            }
                        } else {
                            error_ref.fetch_add(1, Ordering::Relaxed);
                        }
                    }

                    // Explicit drop ensures `NIM_DELETE` and `DestroyWindow` complete before
                    // the worker thread exits.
                    drop(session);
                })
                .ok();

            let sender = if worker.is_some() { Some(tx) } else { None };
            if worker.is_none() {
                error_count.fetch_add(1, Ordering::Relaxed);
            }

            Self {
                enabled: AtomicBool::new(true),
                sender: Mutex::new(sender),
                worker: Mutex::new(worker),
                delivered_count,
                error_count,
            }
        }

        /// Enables or disables delivery at runtime.
        pub fn set_enabled(&self, enabled: bool) {
            self.enabled.store(enabled, Ordering::Relaxed);
        }

        /// Returns the number of notifications processed/delivered by the background worker.
        pub fn delivered_count(&self) -> usize {
            self.delivered_count.load(Ordering::Relaxed)
        }

        /// Returns the number of Win32 delivery or channel errors safely absorbed without panic.
        pub fn error_count(&self) -> usize {
            self.error_count.load(Ordering::Relaxed)
        }
    }

    impl SystemNotifier for WindowsSystemNotifier {
        fn is_enabled(&self) -> bool {
            self.enabled.load(Ordering::Relaxed)
        }

        fn notify(&self, notification: &DesktopNotification) {
            if !self.is_enabled() {
                return;
            }
            let guard = self
                .sender
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if let Some(tx) = guard.as_ref() {
                if tx.send(notification.clone()).is_err() {
                    self.error_count.fetch_add(1, Ordering::Relaxed);
                }
            } else {
                self.error_count.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    impl Drop for WindowsSystemNotifier {
        fn drop(&mut self) {
            // Close the channel first so the worker thread breaks out of `rx.recv()` immediately
            // and runs `Win32ShellSession::drop` (`NIM_DELETE` + `DestroyWindow`).
            self.sender
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take();

            if let Some(handle) = self
                .worker
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .take()
            {
                let _ = handle.join();
            }
        }
    }
}

#[cfg(target_os = "windows")]
pub use win32_notifier::WindowsSystemNotifier;

struct FnSystemNotifier<F>(F);

impl<F> SystemNotifier for FnSystemNotifier<F>
where
    F: Fn(&DesktopNotification) + Send + Sync,
{
    fn notify(&self, notification: &DesktopNotification) {
        (self.0)(notification);
    }
}

/// Production-safe, zero-dependency, non-blocking desktop notifier.
///
/// Guarantees that no focus-stealing modal dialog (e.g. Win32 `MessageBoxW`) is ever shown. On
/// Windows, [`SafeDesktopNotifier::new(true)`](Self::new) automatically attaches a background
/// [`WindowsSystemNotifier`] (unless suppressed via `FOVEA_DISABLE_OS_NOTIFICATIONS`) while still
/// allowing callers to attach custom non-blocking handlers via [`Self::with_handler`] or
/// [`Self::with_system_notifier`].
pub struct SafeDesktopNotifier {
    enabled: AtomicBool,
    handler: Option<Box<dyn SystemNotifier>>,
}

impl Default for SafeDesktopNotifier {
    fn default() -> Self {
        Self::new(true)
    }
}

impl SafeDesktopNotifier {
    /// Creates a non-blocking desktop notifier.
    ///
    /// On Windows, passing `enabled = true` initializes a real background
    /// [`WindowsSystemNotifier`] unless `FOVEA_DISABLE_OS_NOTIFICATIONS` is set. Passing
    /// `enabled = false` creates an inert notifier with no background thread or platform handler.
    pub fn new(enabled: bool) -> Self {
        #[cfg(target_os = "windows")]
        let handler: Option<Box<dyn SystemNotifier>> =
            if enabled && !os_notifications_disabled_by_env() {
                Some(Box::new(WindowsSystemNotifier::new()))
            } else {
                None
            };

        #[cfg(not(target_os = "windows"))]
        let handler: Option<Box<dyn SystemNotifier>> = None;

        Self {
            enabled: AtomicBool::new(enabled),
            handler,
        }
    }

    /// Creates an enabled notifier backed directly by `notifier` without initializing any
    /// platform OS notification worker.
    pub fn from_system_notifier<N>(notifier: N) -> Self
    where
        N: SystemNotifier + 'static,
    {
        Self {
            enabled: AtomicBool::new(true),
            handler: Some(Box::new(notifier)),
        }
    }

    /// Returns `true` when a backing platform or custom notification handler is attached.
    pub fn has_system_handler(&self) -> bool {
        self.handler.is_some()
    }

    /// Attaches a custom [`SystemNotifier`] implementation, replacing any default platform bridge.
    pub fn with_system_notifier<N>(mut self, notifier: N) -> Self
    where
        N: SystemNotifier + 'static,
    {
        self.handler = Some(Box::new(notifier));
        self
    }

    /// Attaches an optional non-blocking platform sink callback.
    pub fn with_handler<F>(mut self, handler: F) -> Self
    where
        F: Fn(&DesktopNotification) + Send + Sync + 'static,
    {
        self.handler = Some(Box::new(FnSystemNotifier(handler)));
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
        if let Some(handler) = &self.handler
            && handler.is_enabled()
        {
            handler.notify(notification);
        }
    }
}

fn reminder_schedule_kind(trigger_kind: ReminderTriggerKind) -> ScheduleKind {
    match trigger_kind {
        ReminderTriggerKind::DueOrOverdue | ReminderTriggerKind::BeforeDue { .. } => {
            ScheduleKind::Due
        }
        ReminderTriggerKind::DeferAvailable => ScheduleKind::Defer,
        ReminderTriggerKind::PlannedArrived => ScheduleKind::Planned,
    }
}

/// Formats a fine-grained [`ReminderNotification`] into a rich Simplified Chinese
/// [`DesktopNotification`] (`OPT-28`), folding [`DefaultTimes::FACTORY`].
pub fn format_reminder_desktop_notification(
    reminder: &ReminderNotification,
    reference_year: i32,
) -> DesktopNotification {
    format_reminder_desktop_notification_with_default_times(
        reminder,
        reference_year,
        DefaultTimes::FACTORY,
    )
}

/// Formats a fine-grained [`ReminderNotification`] into a rich Simplified Chinese
/// [`DesktopNotification`] (`OPT-28`), folding the user's active [`DefaultTimes`].
pub fn format_reminder_desktop_notification_with_default_times(
    reminder: &ReminderNotification,
    reference_year: i32,
    default_times: DefaultTimes,
) -> DesktopNotification {
    let time_label = format_compact_schedule_for_kind(
        &reminder.trigger_time,
        reminder_schedule_kind(reminder.trigger_kind),
        default_times,
        reference_year,
    );
    let scope = reminder.project_title.as_deref().unwrap_or("收件箱");
    let phase = match reminder.trigger_kind {
        ReminderTriggerKind::DueOrOverdue | ReminderTriggerKind::BeforeDue { .. } => "截止",
        ReminderTriggerKind::DeferAvailable => "推迟生效",
        ReminderTriggerKind::PlannedArrived => "计划",
    };
    let kind = match reminder.trigger_kind {
        ReminderTriggerKind::DueOrOverdue => DueAlertKind::Overdue,
        ReminderTriggerKind::BeforeDue { .. }
        | ReminderTriggerKind::DeferAvailable
        | ReminderTriggerKind::PlannedArrived => DueAlertKind::DueSoon,
    };

    DesktopNotification {
        task_id: Some(reminder.task_id),
        title: reminder.trigger_kind.headline_zh(&reminder.task_title),
        body: format!("{scope} · {phase} {time_label}"),
        kind,
    }
}

/// Converts a fine-grained [`ReminderNotification`] into a backwards-compatible [`ActiveDueToast`]
/// suitable for the non-blocking top banner (`OPT-28`), folding [`DefaultTimes::FACTORY`].
pub fn active_toast_from_reminder(
    reminder: &ReminderNotification,
    reference_year: i32,
) -> ActiveDueToast {
    active_toast_from_reminder_with_default_times(reminder, reference_year, DefaultTimes::FACTORY)
}

/// Converts a fine-grained [`ReminderNotification`] into an [`ActiveDueToast`], folding the
/// user's active [`DefaultTimes`].
pub fn active_toast_from_reminder_with_default_times(
    reminder: &ReminderNotification,
    reference_year: i32,
    default_times: DefaultTimes,
) -> ActiveDueToast {
    let time_label = format_compact_schedule_for_kind(
        &reminder.trigger_time,
        reminder_schedule_kind(reminder.trigger_kind),
        default_times,
        reference_year,
    );
    let kind = match reminder.trigger_kind {
        ReminderTriggerKind::DueOrOverdue => DueAlertKind::Overdue,
        ReminderTriggerKind::BeforeDue { .. }
        | ReminderTriggerKind::DeferAvailable
        | ReminderTriggerKind::PlannedArrived => DueAlertKind::DueSoon,
    };
    let due_label = match reminder.trigger_kind {
        ReminderTriggerKind::BeforeDue { lead_minutes } => format!(
            "提前 {} · {time_label}",
            fovea_core::format_reminder_lead_short(lead_minutes)
        ),
        ReminderTriggerKind::DueOrOverdue => time_label,
        ReminderTriggerKind::DeferAvailable => format!("推迟到达 · {time_label}"),
        ReminderTriggerKind::PlannedArrived => format!("今日计划 · {time_label}"),
    };
    ActiveDueToast {
        task_id: reminder.task_id,
        title: reminder.task_title.clone(),
        project_name: reminder.project_title.clone(),
        kind,
        due_label,
        due_key: reminder.fingerprint.clone(),
    }
}

/// Dispatches fine-grained [`ReminderNotification`]s to `notifier` with anti-storm batching
/// (up to [`MAX_INDIVIDUAL_TOASTS`] individual rich cards; larger batches collapse into a calm
/// summary card, `OPT-28`), folding [`DefaultTimes::FACTORY`].
pub fn dispatch_reminder_notifications(
    notifier: &dyn SystemNotifier,
    reminders: &[ReminderNotification],
    reference_year: i32,
) {
    dispatch_reminder_notifications_with_default_times(
        notifier,
        reminders,
        reference_year,
        DefaultTimes::FACTORY,
    );
}

/// Dispatches fine-grained [`ReminderNotification`]s to `notifier` with anti-storm batching,
/// folding the user's active [`DefaultTimes`].
pub fn dispatch_reminder_notifications_with_default_times(
    notifier: &dyn SystemNotifier,
    reminders: &[ReminderNotification],
    reference_year: i32,
    default_times: DefaultTimes,
) {
    if reminders.is_empty() || !notifier.is_enabled() {
        return;
    }
    if reminders.len() <= MAX_INDIVIDUAL_TOASTS {
        for reminder in reminders {
            notifier.notify(&format_reminder_desktop_notification_with_default_times(
                reminder,
                reference_year,
                default_times,
            ));
        }
        return;
    }

    let lead = &reminders[0];
    let total = reminders.len();
    let overdue_count = reminders
        .iter()
        .filter(|r| r.trigger_kind == ReminderTriggerKind::DueOrOverdue)
        .count();
    let before_due_count = reminders
        .iter()
        .filter(|r| matches!(r.trigger_kind, ReminderTriggerKind::BeforeDue { .. }))
        .count();
    let defer_count = reminders
        .iter()
        .filter(|r| r.trigger_kind == ReminderTriggerKind::DeferAvailable)
        .count();
    let planned_count = reminders
        .iter()
        .filter(|r| r.trigger_kind == ReminderTriggerKind::PlannedArrived)
        .count();

    let mut breakdown = Vec::new();
    if overdue_count > 0 {
        breakdown.push(format!("{overdue_count} 项已到期"));
    }
    if before_due_count > 0 {
        breakdown.push(format!("{before_due_count} 项即将截止"));
    }
    if defer_count > 0 {
        breakdown.push(format!("{defer_count} 项已达推迟时间"));
    }
    if planned_count > 0 {
        breakdown.push(format!("{planned_count} 项计划到达"));
    }

    let kind = if overdue_count > 0 {
        DueAlertKind::Overdue
    } else {
        DueAlertKind::DueSoon
    };
    notifier.notify(&DesktopNotification {
        task_id: Some(lead.task_id),
        title: format!("🔔 “{}”等 {} 项提醒已到达", lead.task_title, total),
        body: breakdown.join(" · "),
        kind,
    });
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct NotifiedRecord {
    due_key: String,
    kind: DueAlertKind,
}

/// Throttled due-notification scheduler with minute-boundary precision, midnight date-rollover
/// detection, snooze expiry tracking, and anti-storm deduplication.
///
/// Designed for immediate-mode UI loops: ordinary frames pay only an `O(1)` timestamp comparison
/// (`should_poll` / `should_poll_at`) with zero SQLite reads and zero syscalls.
#[derive(Debug, Clone)]
pub struct DueNotificationScheduler {
    poll_interval: Duration,
    snooze_duration: Duration,
    last_poll_at: Option<Instant>,
    last_polled_local: Option<NaiveDateTime>,
    last_checked_date: Option<NaiveDate>,
    dirty: bool,
    midnight_rollover_pending: bool,
    next_scheduled_reminder_at: Option<NaiveDateTime>,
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
            last_polled_local: None,
            last_checked_date: None,
            dirty: true,
            midnight_rollover_pending: false,
            next_scheduled_reminder_at: None,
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

    /// Returns `true` when `now_local`'s minute granularity `(year, month, day, hour, minute)`
    /// differs from the most recent poll timestamp.
    pub fn has_minute_changed(&self, now_local: NaiveDateTime) -> bool {
        self.last_polled_local
            .is_some_and(|prev| minute_bucket(prev) != minute_bucket(now_local))
    }

    /// Returns `true` when at least one snoozed notification has reached or passed its expiry
    /// timestamp (`snoozed_until <= now_local`).
    pub fn has_expired_snooze(&self, now_local: NaiveDateTime) -> bool {
        self.snoozed_until.values().any(|&until| until <= now_local)
    }

    /// Updates the earliest known future fine-grained reminder trigger timestamp (`OPT-28`,
    /// e.g. from `Storage::next_reminder_trigger_at`) so [`Self::should_poll_at`] and
    /// [`Self::next_wakeup_at`] wake at minute-level precision right when the reminder arrives.
    pub fn set_next_scheduled_reminder_at(&mut self, next_at: Option<NaiveDateTime>) {
        self.next_scheduled_reminder_at = next_at;
    }

    /// Returns the currently tracked earliest future fine-grained reminder trigger timestamp.
    pub const fn next_scheduled_reminder_at(&self) -> Option<NaiveDateTime> {
        self.next_scheduled_reminder_at
    }

    /// Returns `true` when the tracked next fine-grained reminder timestamp has been reached
    /// (`next_scheduled_reminder_at <= Some(now_local)`).
    pub fn has_due_scheduled_reminder(&self, now_local: NaiveDateTime) -> bool {
        self.next_scheduled_reminder_at
            .is_some_and(|next_at| next_at <= now_local)
    }

    fn has_wall_interval_elapsed(&self, now_local: NaiveDateTime) -> bool {
        let Some(prev) = self.last_polled_local else {
            return false;
        };
        let Ok(interval) = TimeDelta::from_std(self.poll_interval) else {
            return false;
        };
        now_local.signed_duration_since(prev) >= interval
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

    /// Combined `O(1)` guard returning `true` when any polling admission condition is met:
    /// - Marked dirty after a local mutation;
    /// - Never polled yet (initial launch);
    /// - Elapsed time since last poll reached `poll_interval` (default `30s`, never blocked by
    ///   being within the same calendar minute);
    /// - Calendar minute `(year, month, day, hour, minute)` entered a new minute (including local
    ///   midnight rollover);
    /// - At least one snoozed notification has expired (`earliest_snoozed_until <= Some(now_local)`);
    /// - A tracked fine-grained reminder trigger timestamp has arrived (`OPT-28`).
    pub fn should_poll_at(&self, now_monotonic: Instant, now_local: NaiveDateTime) -> bool {
        self.should_poll(now_monotonic)
            || self.has_wall_interval_elapsed(now_local)
            || self.has_date_changed(now_local)
            || self.has_minute_changed(now_local)
            || self.has_expired_snooze(now_local)
            || self.has_due_scheduled_reminder(now_local)
    }

    /// Computes the earliest future timestamp when the host window loop should wake from idle to
    /// re-check due and fine-grained reminders:
    /// `min(next_minute_boundary + 20ms, last_polled_at + poll_interval, earliest_snoozed_until, next_scheduled_reminder_at + 20ms)`.
    ///
    /// Always returns a timestamp strictly greater than `now` (lower-bounded by `now + 50ms` to
    /// prevent zero-delay wake spin).
    pub fn next_wakeup_at(&self, now: DateTime<Utc>) -> DateTime<Utc> {
        self.next_wakeup_at_with_reminder(now, self.next_scheduled_reminder_at)
    }

    /// Like [`Self::next_wakeup_at`], additionally incorporating an explicit future fine-grained
    /// reminder trigger timestamp (`OPT-28`) computed from `Storage::next_reminder_trigger_at`.
    pub fn next_wakeup_at_with_reminder(
        &self,
        now: DateTime<Utc>,
        next_reminder_local: Option<NaiveDateTime>,
    ) -> DateTime<Utc> {
        let min_wakeup = now + TimeDelta::milliseconds(50);
        if self.dirty {
            return min_wakeup;
        }
        let Some(last_polled) = self.last_polled_local else {
            return min_wakeup;
        };

        let now_naive = now.naive_utc();
        if minute_bucket(now_naive) != minute_bucket(last_polled) {
            return min_wakeup;
        }

        let truncated_minute = now
            .with_second(0)
            .and_then(|dt| dt.with_nanosecond(0))
            .unwrap_or(now);
        let next_minute_wakeup =
            truncated_minute + TimeDelta::seconds(60) + TimeDelta::milliseconds(20);

        let mut earliest = next_minute_wakeup;

        if let Ok(interval) = TimeDelta::from_std(self.poll_interval)
            && let Some(interval_wakeup) = last_polled.checked_add_signed(interval)
        {
            earliest = earliest.min(interval_wakeup.and_utc());
        }

        for &snooze_until in self.snoozed_until.values() {
            earliest = earliest.min(snooze_until.and_utc());
        }

        if let Some(reminder_at) = next_reminder_local {
            let reminder_wakeup = reminder_at.and_utc() + TimeDelta::milliseconds(20);
            earliest = earliest.min(reminder_wakeup);
        }

        earliest.max(min_wakeup)
    }

    /// Returns the scheduled snooze expiry timestamp for `task_id`, if currently snoozed.
    pub fn snoozed_until_for(&self, task_id: Uuid) -> Option<DateTime<Utc>> {
        self.snoozed_until.get(&task_id).map(|dt| dt.and_utc())
    }

    /// Removes and returns all task IDs whose snooze window has expired at or before `now`
    /// (`snoozed_until <= now`), ordered chronologically by expiry timestamp (then UUID).
    ///
    /// Clears deduplication records for expired tasks and marks the scheduler dirty when at least
    /// one snooze expired so the next poll immediately re-surfaces them.
    pub fn take_expired_snoozes(&mut self, now: DateTime<Utc>) -> Vec<Uuid> {
        let now_naive = now.naive_utc();
        let mut expired: Vec<(NaiveDateTime, Uuid)> = self
            .snoozed_until
            .iter()
            .filter_map(|(&id, &until)| (until <= now_naive).then_some((until, id)))
            .collect();
        expired.sort_by(|a, b| a.0.cmp(&b.0).then_with(|| a.1.cmp(&b.1)));
        let ids: Vec<Uuid> = expired.into_iter().map(|(_, id)| id).collect();
        for id in &ids {
            self.snoozed_until.remove(id);
            self.notified_records.remove(id);
        }
        if !ids.is_empty() {
            self.dirty = true;
        }
        ids
    }

    /// Reconciles active in-app banners, deduplication memory, and snooze entries against the
    /// caller's authoritative snapshot of currently valid due/due-soon tasks
    /// (`(task_id, kind, title, due_at)`).
    ///
    /// - Removes stale banners, dedup records, and snoozes for tasks whose deadline was cleared,
    ///   completed/dropped, or rescheduled outside the due window.
    /// - Updates renamed titles, changed deadlines, and urgency changes (including `DueSoon` ->
    ///   `Overdue` escalation) on surviving active banners.
    /// - Re-surfaces previously dismissed tasks whose urgency escalated (unless currently snoozed).
    pub fn reconcile_with_valid_candidates(
        &mut self,
        valid_task_alerts: &[(Uuid, DueAlertKind, String, DateTime<Utc>)],
    ) {
        let mut valid_map: HashMap<Uuid, (DueAlertKind, &str, DateTime<Utc>)> =
            HashMap::with_capacity(valid_task_alerts.len());
        for (task_id, kind, title, due_at) in valid_task_alerts {
            valid_map
                .entry(*task_id)
                .and_modify(|existing| {
                    if *kind >= existing.0 {
                        *existing = (*kind, title.as_str(), *due_at);
                    }
                })
                .or_insert((*kind, title.as_str(), *due_at));
        }

        self.active_toasts
            .retain(|toast| valid_map.contains_key(&toast.task_id));
        self.notified_records
            .retain(|task_id, _| valid_map.contains_key(task_id));
        self.snoozed_until
            .retain(|task_id, _| valid_map.contains_key(task_id));

        let mut active_ids: HashSet<Uuid> = HashSet::with_capacity(self.active_toasts.len());
        for toast in &mut self.active_toasts {
            active_ids.insert(toast.task_id);
            if let Some(&(new_kind, new_title, new_due_at)) = valid_map.get(&toast.task_id) {
                let new_due_key = format_utc_due_key(new_due_at);
                if toast.due_key != new_due_key {
                    toast.due_key = new_due_key;
                    toast.due_label = format_utc_due_label(new_due_at, self.last_checked_date);
                }
                toast.title = new_title.to_string();
                toast.kind = new_kind;

                // Intentionally leave `notified_records` untouched here: reconciliation never
                // dispatches desktop notifications, so `notified_records` must continue reflecting
                // only the last `(due_key, kind)` actually delivered via `poll_if_due*`. Otherwise
                // a pre-poll reconcile would silently swallow a pending `DueSoon -> Overdue`
                // desktop notification escalation.
            }
        }

        for (task_id, &(new_kind, new_title, new_due_at)) in &valid_map {
            if active_ids.contains(task_id) || self.snoozed_until.contains_key(task_id) {
                continue;
            }
            let escalated = self
                .notified_records
                .get(task_id)
                .is_some_and(|prev| new_kind > prev.kind);
            if escalated {
                let new_due_key = format_utc_due_key(new_due_at);
                let new_due_label = format_utc_due_label(new_due_at, self.last_checked_date);
                // Re-surface the in-app banner, while preserving `notified_records` at its last
                // actually delivered `(due_key, kind)` so the next poll still dispatches the
                // escalated desktop notification.
                self.active_toasts.push(ActiveDueToast {
                    task_id: *task_id,
                    title: new_title.to_string(),
                    project_name: None,
                    kind: new_kind,
                    due_label: new_due_label,
                    due_key: new_due_key,
                });
            }
        }

        sort_toasts_by_priority(&mut self.active_toasts);
    }

    /// Executes `scan` only when polling is due (first run, after [`Self::mark_dirty`], after
    /// `poll_interval` elapsed, upon crossing a calendar minute or midnight boundary, or when a
    /// snoozed reminder expires).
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
        self.poll_if_due_with_authoritative_new(now_monotonic, now_local, system_notifier, || {
            (scan(), HashSet::new())
        })
    }

    /// Like [`Self::poll_if_due`], except `scan` additionally returns the set of `task_id`s that
    /// the authoritative persistence layer (e.g. `Storage::poll_due_notifications`) newly triggered
    /// on this poll (such as a fresh `DueSoon -> Overdue` fingerprint or an expired persistent
    /// snooze).
    ///
    /// Every candidate whose `task_id` is in `authoritative_new_ids` is unconditionally delivered
    /// to `system_notifier` and updated in `active_toasts`, even if an in-memory banner for the
    /// same `task_id` is already open.
    pub fn poll_if_due_with_authoritative_new<F>(
        &mut self,
        now_monotonic: Instant,
        now_local: NaiveDateTime,
        system_notifier: Option<&dyn SystemNotifier>,
        scan: F,
    ) -> DuePollOutcome
    where
        F: FnOnce() -> (Vec<ActiveDueToast>, HashSet<Uuid>),
    {
        if !self.should_poll_at(now_monotonic, now_local) {
            return DuePollOutcome::default();
        }

        let date_changed = self.has_date_changed(now_local);
        if date_changed {
            self.midnight_rollover_pending = true;
        }
        self.last_poll_at = Some(now_monotonic);
        self.last_polled_local = Some(now_local);
        self.last_checked_date = Some(now_local.date());
        self.dirty = false;

        let (candidates, authoritative_new_ids) = scan();
        let newly_triggered = self.ingest_candidates(
            candidates,
            &authoritative_new_ids,
            now_local,
            system_notifier,
        );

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
        authoritative_new_ids: &HashSet<Uuid>,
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
            let is_authoritative_new = authoritative_new_ids.contains(&candidate.task_id);
            if is_authoritative_new {
                self.snoozed_until.remove(&candidate.task_id);
            } else if self
                .snoozed_until
                .get(&candidate.task_id)
                .is_some_and(|&until| now_local < until)
            {
                continue;
            }

            let already_notified = !is_authoritative_new
                && self
                    .notified_records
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

fn minute_bucket(dt: NaiveDateTime) -> (i32, u32, u32, u32, u32) {
    (dt.year(), dt.month(), dt.day(), dt.hour(), dt.minute())
}

fn format_utc_due_key(due_at: DateTime<Utc>) -> String {
    due_at.format("%Y-%m-%dT%H:%M").to_string()
}

fn format_utc_due_label(due_at: DateTime<Utc>, reference_date: Option<NaiveDate>) -> String {
    let ref_year = reference_date
        .map(|d| d.year())
        .unwrap_or_else(|| due_at.year());
    if due_at.year() == ref_year {
        format!(
            "{}/{} {:02}:{:02}",
            due_at.month(),
            due_at.day(),
            due_at.hour(),
            due_at.minute()
        )
    } else {
        format!(
            "{}/{}/{} {:02}:{:02}",
            due_at.year(),
            due_at.month(),
            due_at.day(),
            due_at.hour(),
            due_at.minute()
        )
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

    use chrono::{DateTime, NaiveDate, NaiveDateTime, TimeDelta, Utc};
    use cpui::accesskit::{Rect as AccessRect, Role};
    use cpui::{App, Context, Locale, Offscreen, Theme, Ui};
    use fovea_core::{
        EffectiveTaskAttributes, OrderMode, ProjectStatus, Task, TaskItemView, UtcTimestamp,
        normalize_due_at,
    };
    use uuid::Uuid;

    use super::{
        ActiveDueToast, DEFAULT_DUE_POLL_INTERVAL, DesktopNotification, DueAlertKind,
        DueBannerDisplay, DueNotificationScheduler, NotificationUiAction, RecordingSystemNotifier,
        SafeDesktopNotifier, SystemNotifier, encode_utf16_fixed, render_due_notification_banner,
        summarize_due_toasts,
    };

    fn utc(iso: &str) -> DateTime<Utc> {
        DateTime::parse_from_rfc3339(iso)
            .expect("valid RFC3339 test timestamp")
            .with_timezone(&Utc)
    }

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
                planned_at: None,
                due_at: Some(due.clone()),
                flagged: false,
                estimated_minutes: None,
                repeat_rule: None,
                notification_offsets_json: None,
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

    #[test]
    fn windows_safe_desktop_notifier_has_system_handler_and_utf16_truncation_is_surrogate_safe() {
        #[cfg(target_os = "windows")]
        {
            if !super::os_notifications_disabled_by_env() {
                let enabled = SafeDesktopNotifier::new(true);
                assert!(
                    enabled.has_system_handler(),
                    "SafeDesktopNotifier::new(true) must attach WindowsSystemNotifier on Windows"
                );
                assert!(enabled.is_enabled());
            }

            let disabled = SafeDesktopNotifier::new(false);
            assert!(
                !disabled.has_system_handler(),
                "SafeDesktopNotifier::new(false) must not attach a platform handler"
            );
            assert!(!disabled.is_enabled());

            // Verify exact Win32 NOTIFYICONDATAW ABI size and payload fields.
            #[cfg(target_pointer_width = "64")]
            assert_eq!(
                std::mem::size_of::<super::win32_notifier::NotifyIconDataW>(),
                976
            );
            #[cfg(target_pointer_width = "32")]
            assert_eq!(
                std::mem::size_of::<super::win32_notifier::NotifyIconDataW>(),
                956
            );

            let sample = DesktopNotification {
                task_id: Some(Uuid::new_v4()),
                title: "已逾期：发布评审🚀🔥".repeat(12),
                body: "核心项目 · 截止 12/4 12:54 🎯📌".repeat(25),
                kind: DueAlertKind::Overdue,
            };
            let nid = super::win32_notifier::build_notify_icon_data(
                std::ptr::null_mut(),
                1,
                std::ptr::null_mut(),
                &sample,
            );
            assert_eq!(
                nid.cb_size as usize,
                std::mem::size_of::<super::win32_notifier::NotifyIconDataW>()
            );
            assert_eq!(nid.sz_info_title[63], 0);
            assert_eq!(nid.sz_info[255], 0);
            let title_len = nid
                .sz_info_title
                .iter()
                .position(|&u| u == 0)
                .expect("szInfoTitle must be NUL-terminated");
            let body_len = nid
                .sz_info
                .iter()
                .position(|&u| u == 0)
                .expect("szInfo must be NUL-terminated");
            assert!(String::from_utf16(&nid.sz_info_title[..title_len]).is_ok());
            assert!(String::from_utf16(&nid.sz_info[..body_len]).is_ok());
        }

        // Exact surrogate-pair boundary test for 64-unit title buffer (`max_units = 63`):
        // 62 BMP chars ('中') + 1 Emoji ('🚀' = 2 UTF-16 units) would need 64 units > 63.
        // Encoder must stop at 62 units instead of writing an unpaired high surrogate!
        let mut title_buf = [0xFFFFu16; 64];
        let boundary_title = format!("{}🚀额外内容", "中".repeat(62));
        let title_written = encode_utf16_fixed(&boundary_title, &mut title_buf);
        assert_eq!(title_written, 62);
        assert_eq!(title_buf[62], 0);
        assert_eq!(title_buf[63], 0);
        let decoded_title = String::from_utf16(&title_buf[..title_written])
            .expect("truncated UTF-16 title must never split a surrogate pair");
        assert_eq!(decoded_title, "中".repeat(62));

        // Exact surrogate-pair boundary test for 256-unit body buffer (`max_units = 255`):
        // 254 BMP chars ('待') + 1 Emoji ('🎯' = 2 UTF-16 units) + trailing text.
        let mut body_buf = [0xFFFFu16; 256];
        let boundary_body = format!("{}🎯溢出正文", "待".repeat(254));
        let body_written = encode_utf16_fixed(&boundary_body, &mut body_buf);
        assert_eq!(body_written, 254);
        assert_eq!(body_buf[254], 0);
        assert_eq!(body_buf[255], 0);
        let decoded_body = String::from_utf16(&body_buf[..body_written])
            .expect("truncated UTF-16 body must never split a surrogate pair");
        assert_eq!(decoded_body, "待".repeat(254));

        // Embedded NUL sanitization check.
        let mut nul_buf = [0u16; 32];
        let nul_written = encode_utf16_fixed("Fovea\0提醒🚀", &mut nul_buf);
        assert_eq!(nul_buf[nul_written], 0);
        assert!(!nul_buf[..nul_written].contains(&0));
        assert_eq!(
            String::from_utf16(&nul_buf[..nul_written]).unwrap(),
            "Fovea 提醒🚀"
        );
    }

    #[test]
    fn scheduler_minute_boundary_same_minute_30s_and_steady_frames_zero_triggers() {
        let mut scheduler = DueNotificationScheduler::new();
        let base_mono = Instant::now();
        let mut scan_calls = 0usize;

        // 1. First poll at 12:53:58Z triggers immediately.
        let t0 = utc("2026-12-04T12:53:58Z");
        let first = scheduler.poll_if_due(base_mono, t0.naive_utc(), None, || {
            scan_calls += 1;
            Vec::new()
        });
        assert!(first.polled);
        assert_eq!(scan_calls, 1);

        // Next wakeup should target 12:54:00.020Z (next whole minute + 20ms, earlier than +30s).
        assert_eq!(
            scheduler.next_wakeup_at(t0),
            utc("2026-12-04T12:54:00.020Z")
        );

        // 2. Only 2 seconds later at 12:54:00Z, crossing into a new minute triggers immediately!
        let t1 = utc("2026-12-04T12:54:00Z");
        assert!(scheduler.has_minute_changed(t1.naive_utc()));
        assert!(scheduler.should_poll_at(base_mono + Duration::from_secs(2), t1.naive_utc()));
        let cross_min = scheduler.poll_if_due(
            base_mono + Duration::from_secs(2),
            t1.naive_utc(),
            None,
            || {
                scan_calls += 1;
                Vec::new()
            },
        );
        assert!(cross_min.polled);
        assert!(!cross_min.date_changed);
        assert_eq!(scan_calls, 2);

        // Next wakeup after 12:54:00Z poll should target 12:54:30Z (+30s, earlier than 12:55:00.020Z).
        assert_eq!(scheduler.next_wakeup_at(t1), utc("2026-12-04T12:54:30Z"));

        // 3. 30 consecutive steady frames across 12:54:00.100Z..=12:54:00.900Z -> 0 triggers!
        for i in 0..30u64 {
            let offset_ms = 100 + (i * 800) / 29;
            let frame_utc = t1 + TimeDelta::milliseconds(offset_ms as i64);
            let frame_mono = base_mono + Duration::from_millis(2_000 + offset_ms);
            assert!(
                !scheduler.should_poll_at(frame_mono, frame_utc.naive_utc()),
                "steady frame {i} at +{offset_ms}ms must stay throttled"
            );
            let out = scheduler.poll_if_due(frame_mono, frame_utc.naive_utc(), None, || {
                scan_calls += 1;
                Vec::new()
            });
            assert!(
                !out.polled,
                "steady frame {i} must not invoke scan callback"
            );
        }
        assert_eq!(scan_calls, 2, "30 steady frames must invoke 0 scans");

        // 4. Same minute (12:54) at 12:54:30Z (full 30s elapsed) -> allowed, NOT blocked!
        let t2 = utc("2026-12-04T12:54:30Z");
        let same_min_30s = scheduler.poll_if_due(
            base_mono + Duration::from_secs(32),
            t2.naive_utc(),
            None,
            || {
                scan_calls += 1;
                Vec::new()
            },
        );
        assert!(
            same_min_30s.polled,
            "30s poll within the same calendar minute must not be blocked"
        );
        assert_eq!(scan_calls, 3);

        // Near-boundary wakeup stays strictly > now with >= 50ms floor to avoid zero-delay spin.
        let near_edge = utc("2026-12-04T12:54:59.980Z");
        let wakeup = scheduler.next_wakeup_at(near_edge);
        assert!(wakeup >= near_edge + TimeDelta::milliseconds(50));
    }

    #[test]
    fn scheduler_snooze_suppresses_for_15_minutes_and_releases_on_minute_16() {
        let mut scheduler = DueNotificationScheduler::new();
        let sink = RecordingSystemNotifier::new(true);
        let task_id = Uuid::new_v4();
        let toast = ActiveDueToast {
            task_id,
            title: "提交版本发布单".to_string(),
            project_name: Some("v0.2 联调".to_string()),
            kind: DueAlertKind::Overdue,
            due_label: "12/4 12:50".to_string(),
            due_key: "2026-12-04T12:50".to_string(),
        };

        let base_mono = Instant::now();
        let t0 = utc("2026-12-04T12:54:20Z");
        let first = scheduler.poll_if_due(base_mono, t0.naive_utc(), Some(&sink), || {
            vec![toast.clone()]
        });
        assert_eq!(first.newly_triggered, 1);
        assert_eq!(scheduler.active_count(), 1);
        assert_eq!(sink.count(), 1);

        // Snooze for default 15 minutes -> expires at 13:09:20Z.
        scheduler.snooze(task_id, t0.naive_utc());
        assert_eq!(scheduler.active_count(), 0);
        let expected_expiry = utc("2026-12-04T13:09:20Z");
        assert_eq!(scheduler.snoozed_until_for(task_id), Some(expected_expiry));

        // Within 15 minutes (at 13:08:59Z / 13:09:00Z): still suppressed, 0 expired snoozes.
        let t_min14 = utc("2026-12-04T13:08:59Z");
        assert!(scheduler.take_expired_snoozes(t_min14).is_empty());
        let suppressed = scheduler.poll_if_due(
            base_mono + Duration::from_secs(14 * 60 + 39),
            t_min14.naive_utc(),
            Some(&sink),
            || vec![toast.clone()],
        );
        assert!(suppressed.polled);
        assert_eq!(suppressed.newly_triggered, 0);
        assert_eq!(scheduler.active_count(), 0);

        // Poll at 13:09:00Z (20s before snooze expires): next_wakeup_at must pick 13:09:20Z!
        let t_before_expiry = utc("2026-12-04T13:09:00Z");
        let before_out = scheduler.poll_if_due(
            base_mono + Duration::from_secs(14 * 60 + 40),
            t_before_expiry.naive_utc(),
            Some(&sink),
            || vec![toast.clone()],
        );
        assert!(before_out.polled);
        assert_eq!(before_out.newly_triggered, 0);
        assert_eq!(
            scheduler.next_wakeup_at(t_before_expiry),
            expected_expiry,
            "next_wakeup_at must wake on earliest snooze expiry before 30s/minute boundary"
        );

        // Same minute (13:09) and only 20s since 13:09:00Z (< 30s): exact snooze expiry at
        // 13:09:20Z must immediately admit polling via condition (d)!
        assert!(!scheduler.should_poll_at(
            base_mono + Duration::from_secs(14 * 60 + 59),
            utc("2026-12-04T13:09:19Z").naive_utc()
        ));
        assert!(scheduler.should_poll_at(
            base_mono + Duration::from_secs(15 * 60),
            expected_expiry.naive_utc()
        ));

        // Minute 16 (13:10:00Z): `take_expired_snoozes` returns the task and next poll re-alerts.
        let t_min16 = utc("2026-12-04T13:10:00Z");
        let expired = scheduler.take_expired_snoozes(t_min16);
        assert_eq!(expired, vec![task_id]);
        assert_eq!(scheduler.snoozed_until_for(task_id), None);

        let retriggered = scheduler.poll_if_due(
            base_mono + Duration::from_secs(15 * 60 + 40),
            t_min16.naive_utc(),
            Some(&sink),
            || vec![toast],
        );
        assert!(retriggered.polled);
        assert_eq!(retriggered.newly_triggered, 1);
        assert_eq!(scheduler.active_count(), 1);
        assert_eq!(sink.count(), 2);
    }

    #[test]
    fn reconcile_with_valid_candidates_clears_removed_due_date_and_syncs_updates_and_escalations() {
        let mut scheduler = DueNotificationScheduler::new();
        let overdue_id = Uuid::new_v4();
        let due_soon_id = Uuid::new_v4();
        let dismissed_id = Uuid::new_v4();

        let overdue_toast = ActiveDueToast {
            task_id: overdue_id,
            title: "已清除截止的旧逾期任务".to_string(),
            project_name: Some("收件箱".to_string()),
            kind: DueAlertKind::Overdue,
            due_label: "12/3 18:00".to_string(),
            due_key: "2026-12-03T18:00".to_string(),
        };
        let due_soon_toast = ActiveDueToast {
            task_id: due_soon_id,
            title: "原始标题".to_string(),
            project_name: Some("核心项目".to_string()),
            kind: DueAlertKind::DueSoon,
            due_label: "12/4 18:00".to_string(),
            due_key: "2026-12-04T18:00".to_string(),
        };
        let dismissed_toast = ActiveDueToast {
            task_id: dismissed_id,
            title: "曾忽略的即将到期任务".to_string(),
            project_name: None,
            kind: DueAlertKind::DueSoon,
            due_label: "12/4 14:00".to_string(),
            due_key: "2026-12-04T14:00".to_string(),
        };

        let base = Instant::now();
        let now = utc("2026-12-04T13:00:00Z");
        let _ = scheduler.poll_if_due(base, now.naive_utc(), None, || {
            vec![overdue_toast, due_soon_toast, dismissed_toast]
        });
        assert_eq!(scheduler.active_count(), 3);

        // User dismisses `dismissed_id` while it is DueSoon.
        scheduler.dismiss(dismissed_id);
        assert_eq!(scheduler.active_count(), 2);

        // Reconcile against authoritative DB snapshot:
        // - `overdue_id` cleared its due_at (absent from snapshot -> stale Overdue banner removed!)
        // - `due_soon_id` renamed & escalated to Overdue
        // - `dismissed_id` escalated from DueSoon -> Overdue (re-surfaces!)
        scheduler.reconcile_with_valid_candidates(&[
            (
                due_soon_id,
                DueAlertKind::Overdue,
                "重命名且已逾期".to_string(),
                utc("2026-12-04T12:30:00Z"),
            ),
            (
                dismissed_id,
                DueAlertKind::Overdue,
                "曾忽略的即将到期任务".to_string(),
                utc("2026-12-04T14:00:00Z"),
            ),
        ]);

        assert!(
            !scheduler
                .active_toasts()
                .iter()
                .any(|t| t.task_id == overdue_id),
            "cleared due_at task must be removed from active banners immediately"
        );
        assert_eq!(scheduler.active_count(), 2);

        let updated = scheduler
            .active_toasts()
            .iter()
            .find(|t| t.task_id == due_soon_id)
            .expect("surviving task should remain active");
        assert_eq!(updated.title, "重命名且已逾期");
        assert_eq!(updated.kind, DueAlertKind::Overdue);
        assert_eq!(updated.due_key, "2026-12-04T12:30");

        let resurfaced = scheduler
            .active_toasts()
            .iter()
            .find(|t| t.task_id == dismissed_id)
            .expect("escalated dismissed task should re-surface");
        assert_eq!(resurfaced.kind, DueAlertKind::Overdue);

        // Clearing all valid candidates empties active banners immediately.
        scheduler.reconcile_with_valid_candidates(&[]);
        assert!(!scheduler.has_active_toasts());
    }

    #[test]
    fn reconcile_before_poll_never_swallows_due_soon_to_overdue_desktop_notification() {
        let mut scheduler = DueNotificationScheduler::new();
        let sink = RecordingSystemNotifier::new(true);
        let task_id = Uuid::new_v4();
        let due_utc = utc("2026-12-04T10:01:00Z");

        let t0_mono = Instant::now();
        let t0_local = utc("2026-12-04T10:00:00Z").naive_utc();
        let due_soon_toast = ActiveDueToast {
            task_id,
            title: "提交审批".to_string(),
            project_name: Some("收件箱".to_string()),
            kind: DueAlertKind::DueSoon,
            due_label: "12/4 10:01".to_string(),
            due_key: "2026-12-04T10:01".to_string(),
        };

        // 1. Initial poll emits DueSoon desktop notification; keep banner open.
        let first = scheduler.poll_if_due(t0_mono, t0_local, Some(&sink), || {
            vec![due_soon_toast.clone()]
        });
        assert!(first.polled);
        assert_eq!(first.newly_triggered, 1);
        assert_eq!(
            sink.recorded().iter().map(|n| n.kind).collect::<Vec<_>>(),
            vec![DueAlertKind::DueSoon]
        );

        // 2. Even if reconcile_with_valid_candidates runs BEFORE poll after crossing due_at,
        //    the subsequent poll must STILL deliver the escalated Overdue desktop notification.
        scheduler.reconcile_with_valid_candidates(&[(
            task_id,
            DueAlertKind::Overdue,
            "提交审批".to_string(),
            due_utc,
        )]);
        assert_eq!(scheduler.active_toasts()[0].kind, DueAlertKind::Overdue);

        let overdue_toast = ActiveDueToast {
            kind: DueAlertKind::Overdue,
            ..due_soon_toast
        };
        let t1_mono = t0_mono + Duration::from_secs(65);
        let t1_local = utc("2026-12-04T10:01:05Z").naive_utc();
        let second = scheduler.poll_if_due(t1_mono, t1_local, Some(&sink), || {
            vec![overdue_toast.clone()]
        });
        assert!(second.polled);
        assert_eq!(second.newly_triggered, 1);
        assert_eq!(
            sink.recorded().iter().map(|n| n.kind).collect::<Vec<_>>(),
            vec![DueAlertKind::DueSoon, DueAlertKind::Overdue]
        );

        // 3. Subsequent poll on the next minute does NOT emit a 3rd duplicate notification.
        let t2_mono = t1_mono + Duration::from_secs(60);
        let t2_local = utc("2026-12-04T10:02:05Z").naive_utc();
        let third = scheduler.poll_if_due(t2_mono, t2_local, Some(&sink), || vec![overdue_toast]);
        assert!(third.polled);
        assert_eq!(third.newly_triggered, 0);
        assert_eq!(sink.count(), 2);
    }

    #[test]
    fn opt28_format_reminder_desktop_notifications_chinese_headlines_and_anti_storm() {
        use fovea_core::{
            ReminderNotification, ReminderTriggerKind, normalize_defer_at, normalize_due_at,
        };

        use super::{
            active_toast_from_reminder, dispatch_reminder_notifications,
            format_reminder_desktop_notification,
        };

        let r_15m = ReminderNotification {
            task_id: Uuid::new_v4(),
            task_title: "提交发版清单".to_string(),
            project_title: Some("Q4 冲刺".to_string()),
            trigger_time: normalize_due_at("2026-12-08T18:00").unwrap(),
            trigger_kind: ReminderTriggerKind::BeforeDue { lead_minutes: 15 },
            fingerprint: "fp1".to_string(),
        };
        let n_15m = format_reminder_desktop_notification(&r_15m, 2026);
        assert_eq!(n_15m.title, "⏰ 15 分钟后截止：提交发版清单");
        assert!(n_15m.body.contains("Q4 冲刺") && n_15m.body.contains("截止"));
        assert_eq!(n_15m.kind, DueAlertKind::DueSoon);

        let r_defer = ReminderNotification {
            task_id: Uuid::new_v4(),
            task_title: "跟进审批邮件".to_string(),
            project_title: None,
            trigger_time: normalize_defer_at("2026-12-08T09:00").unwrap(),
            trigger_kind: ReminderTriggerKind::DeferAvailable,
            fingerprint: "fp2".to_string(),
        };
        let n_defer = format_reminder_desktop_notification(&r_defer, 2026);
        assert_eq!(n_defer.title, "🟢 已达推迟时间，现在可做：跟进审批邮件");
        assert!(n_defer.body.contains("收件箱") && n_defer.body.contains("推迟生效"));

        let r_planned = ReminderNotification {
            task_id: Uuid::new_v4(),
            task_title: "撰写架构评审文档".to_string(),
            project_title: Some("架构组".to_string()),
            trigger_time: normalize_defer_at("2026-12-08T10:00").unwrap(),
            trigger_kind: ReminderTriggerKind::PlannedArrived,
            fingerprint: "fp3".to_string(),
        };
        let n_planned = format_reminder_desktop_notification(&r_planned, 2026);
        assert_eq!(n_planned.title, "📅 今日计划事项：撰写架构评审文档");
        assert!(n_planned.body.contains("架构组") && n_planned.body.contains("计划"));

        let toast = active_toast_from_reminder(&r_planned, 2026);
        assert_eq!(toast.due_key, "fp3");
        assert!(toast.due_label.contains("今日计划"));

        // Batch of 4 triggers collapses into 1 anti-storm summary desktop notification.
        let r_due = ReminderNotification {
            task_id: Uuid::new_v4(),
            task_title: "截止任务".to_string(),
            project_title: None,
            trigger_time: normalize_due_at("2026-12-08T12:00").unwrap(),
            trigger_kind: ReminderTriggerKind::DueOrOverdue,
            fingerprint: "fp4".to_string(),
        };
        let sink = RecordingSystemNotifier::new(true);
        dispatch_reminder_notifications(&sink, &[r_due, r_15m, r_defer, r_planned], 2026);
        assert_eq!(sink.count(), 1);
        let summary = &sink.recorded()[0];
        assert!(summary.title.contains("4 项提醒已到达"));
        assert_eq!(summary.kind, DueAlertKind::Overdue);
    }

    #[test]
    fn opt28_scheduler_next_wakeup_at_precision_with_scheduled_reminders() {
        let mut scheduler = DueNotificationScheduler::with_interval(Duration::from_secs(300));
        let t0_mono = Instant::now();
        let t0_utc = utc("2026-12-08T10:00:10Z");
        let t0_local = t0_utc.naive_utc();
        let _ = scheduler.poll_if_due(t0_mono, t0_local, None, Vec::new);

        // Schedule a reminder 25 seconds later (at 10:00:35) — earlier than the next minute boundary
        // (10:01:00) and earlier than the 300s poll interval!
        let reminder_local = utc("2026-12-08T10:00:35Z").naive_utc();
        scheduler.set_next_scheduled_reminder_at(Some(reminder_local));
        assert_eq!(scheduler.next_scheduled_reminder_at(), Some(reminder_local));
        assert!(!scheduler.has_due_scheduled_reminder(t0_local));

        let wakeup = scheduler.next_wakeup_at(t0_utc);
        assert_eq!(
            wakeup,
            reminder_local.and_utc() + TimeDelta::milliseconds(20),
            "next_wakeup_at must wake right at the earliest scheduled reminder + 20ms"
        );

        // Once clock reaches 10:00:35, should_poll_at immediately returns true!
        assert!(scheduler.has_due_scheduled_reminder(reminder_local));
        assert!(scheduler.should_poll_at(t0_mono + Duration::from_secs(25), reminder_local));
    }
}
