//! System tray residency for the Windows desktop shell (`F-05`).
//!
//! With tray mode on (opt-in, enabled only from [`crate::run`]), closing the main window flushes
//! drafts exactly as closing always did and then hides the window instead of ending the process.
//! The notification-area icon brings it back with a left click (or double click, or a click on a
//! due-date balloon) and offers `显示 Fovea` / `退出` on right click.
//!
//! How CPUI 0.1.3 behaves while the window is hidden, read from its source:
//! - A hidden window gets no `WM_PAINT`: `RedrawWindow(RDW_INTERNALPAINT)`, which is what winit's
//!   `request_redraw` calls, does nothing for an invisible window. So no frame, layout or paint
//!   runs, and `App::ui` is not called at all.
//! - The `softbuffer` presentation buffer is released 2 s after the last present
//!   (`cpui-render` `present/soft.rs`, `RELEASE_IDLE`), scheduled from the runner's
//!   `about_to_wait`. This is an idle release, not a hidden-window one, but it means the canvas
//!   memory goes away shortly after hiding.
//! - The runner's 60 Hz animation timer asks for at most one more redraw (a no-op), after which the
//!   event loop waits in `MsgWaitForMultipleObjectsEx` with no timeout: 0 % CPU.
//!
//! Because `App::ui` no longer runs, due-date notifications, temporal refreshes and the daily
//! backup would stall as well. The desktop wake timer thread therefore goes through the tray host
//! window: while the main window is visible it just asks for a redraw, as CPUI's own waker did;
//! while it is hidden or minimized it delivers a background tick by sending `WM_CLOSE` with
//! [`TraySignals::request_background_tick`] set. `App::close_requested` is the only CPUI callback
//! that reaches the app without drawing; `FoveaApp` recognises the marker, runs the housekeeping
//! and keeps the window. The marker is set and consumed synchronously on the UI thread, so a real
//! close request is never mistaken for a tick.
//!
//! Due-date balloons from [`crate::notifier`] are shown on this icon while it exists (see
//! `shared_icon_target`) so the user never sees two Fovea icons.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
#[cfg(not(windows))]
use std::sync::{Condvar, Mutex};

#[cfg(not(windows))]
use crate::app::WakeScheduleState;

/// Tooltip of the tray icon.
pub(crate) const TRAY_TOOLTIP: &str = "Fovea";

/// Tray menu item that brings the main window back.
pub(crate) const MENU_SHOW_LABEL: &str = "显示 Fovea";

/// Tray menu item that flushes drafts and ends the process.
pub(crate) const MENU_EXIT_LABEL: &str = "退出";

/// Command identifier of [`MENU_SHOW_LABEL`] (`TrackPopupMenuEx` returns it).
pub(crate) const MENU_ID_SHOW: u32 = 1;

/// Command identifier of [`MENU_EXIT_LABEL`].
pub(crate) const MENU_ID_EXIT: u32 = 2;

const WM_APP: u32 = 0x8000;

/// Callback message of the tray icon (`NOTIFYICONDATAW::uCallbackMessage`).
pub(crate) const WM_TRAY_CALLBACK: u32 = WM_APP + 0x0A50;

/// Posted to the tray host window by a second launch (see `single_instance`) to bring the running
/// instance's main window forward.
pub(crate) const WM_FOVEA_ACTIVATE: u32 = WM_APP + 0x0A51;

/// Posted to the tray host window by the desktop wake timer thread at a scheduled boundary.
pub(crate) const WM_FOVEA_WAKE: u32 = WM_APP + 0x0A52;

/// Window class of the tray host window for `instance_key` (see
/// `single_instance::instance_key_for_database`). A second launch finds the running instance by
/// this class, so it carries the same per-user, per-database key as the instance lock.
pub(crate) fn host_window_class(instance_key: &str) -> String {
    format!("{instance_key}.TrayHost")
}

/// Flags shared between the tray host window (UI thread, Win32 callbacks) and [`crate::FoveaApp`].
#[derive(Debug, Default)]
pub(crate) struct TraySignals {
    /// The tray menu's `退出` was chosen: the next close request really ends the process.
    exit_requested: AtomicBool,
    /// The next close request is a background tick from the wake timer, not a user close.
    background_tick: AtomicBool,
    /// The tray icon is currently registered with the shell, so a hidden window can come back.
    icon_visible: AtomicBool,
    /// A [`crate::FoveaApp`] in tray mode is listening; only then are background ticks sent,
    /// because an app outside tray mode would take the tick's `WM_CLOSE` as a real close.
    app_attached: AtomicBool,
}

impl TraySignals {
    /// Makes the next close request end the process instead of hiding the window.
    pub(crate) fn request_exit(&self) {
        self.exit_requested.store(true, Ordering::SeqCst);
    }

    /// Returns and clears the pending exit request.
    pub(crate) fn take_exit_request(&self) -> bool {
        self.exit_requested.swap(false, Ordering::SeqCst)
    }

    /// Marks the close request about to be sent as a background tick.
    pub(crate) fn request_background_tick(&self) {
        self.background_tick.store(true, Ordering::SeqCst);
    }

    /// Returns and clears the background tick marker.
    pub(crate) fn take_background_tick(&self) -> bool {
        self.background_tick.swap(false, Ordering::SeqCst)
    }

    /// Records whether the tray icon is registered with the shell.
    pub(crate) fn set_icon_visible(&self, visible: bool) {
        self.icon_visible.store(visible, Ordering::SeqCst);
    }

    /// Whether the tray icon is registered with the shell.
    pub(crate) fn icon_visible(&self) -> bool {
        self.icon_visible.load(Ordering::SeqCst)
    }

    /// Records that an app in tray mode now handles background ticks.
    pub(crate) fn mark_app_attached(&self) {
        self.app_attached.store(true, Ordering::SeqCst);
    }

    /// Whether an app in tray mode handles background ticks.
    pub(crate) fn app_attached(&self) -> bool {
        self.app_attached.load(Ordering::SeqCst)
    }
}

/// Native operations on Fovea's main window that tray mode needs, behind a trait so headless tests
/// can record them instead of touching real windows.
pub(crate) trait MainWindowControl: Send + Sync {
    /// Hides the main window (and its taskbar button) without closing it.
    fn hide(&self) -> bool;
    /// Shows the main window, restores it if minimized, and brings it to the foreground.
    fn show(&self) -> bool;
    /// Whether the main window exists but is hidden.
    fn is_hidden(&self) -> bool;
}

/// [`MainWindowControl`] over the real main window ([`show_main_window`] and friends).
pub(crate) struct NativeMainWindow;

impl MainWindowControl for NativeMainWindow {
    fn hide(&self) -> bool {
        hide_main_window()
    }

    fn show(&self) -> bool {
        show_main_window()
    }

    fn is_hidden(&self) -> bool {
        is_main_window_hidden()
    }
}

/// What [`crate::FoveaApp`] keeps in tray mode: the shared signals and the main window control.
pub(crate) struct TrayLink {
    signals: Arc<TraySignals>,
    window: Box<dyn MainWindowControl>,
}

impl TrayLink {
    pub(crate) fn new(signals: Arc<TraySignals>, window: Box<dyn MainWindowControl>) -> Self {
        Self { signals, window }
    }

    pub(crate) fn signals(&self) -> &TraySignals {
        &self.signals
    }

    pub(crate) fn window(&self) -> &dyn MainWindowControl {
        self.window.as_ref()
    }

    /// Decides what the close request being handled turns into, consuming a pending exit request.
    pub(crate) fn take_close_intent(&self) -> CloseIntent {
        decide_close_intent(
            self.signals.take_exit_request(),
            self.window.is_hidden(),
            self.signals.icon_visible(),
        )
    }
}

/// What a close request on the main window turns into.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum CloseIntent {
    /// Flush drafts and close the window, which ends the process: tray mode is off, or there is
    /// no tray icon to come back through.
    Close,
    /// Flush drafts, then hide the window to the tray; the process keeps running.
    HideToTray,
    /// The tray menu's `退出`: flush drafts, even while hidden, and end the process.
    Exit,
    /// A close request reached the already hidden window without an exit request, for example a
    /// stray `WM_CLOSE` from another program. The user cannot close a hidden window, so it stays
    /// hidden and only the background housekeeping runs.
    KeepHidden,
}

/// Pure close decision for tray mode.
pub(crate) fn decide_close_intent(
    exit_requested: bool,
    window_hidden: bool,
    icon_visible: bool,
) -> CloseIntent {
    if exit_requested {
        CloseIntent::Exit
    } else if window_hidden {
        CloseIntent::KeepHidden
    } else if icon_visible {
        CloseIntent::HideToTray
    } else {
        CloseIntent::Close
    }
}

/// Visibility of the main window as the wake timer sees it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct MainWindowState {
    /// `IsWindowVisible`: false once hidden to the tray.
    pub(crate) visible: bool,
    /// `IsIconic`.
    pub(crate) minimized: bool,
}

/// What a desktop wake timer boundary does.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum WakeAction {
    /// Ask CPUI for a frame; the frame runs the housekeeping and re-arms the timer.
    Redraw,
    /// No frame can run (hidden or minimized): run the housekeeping through a background tick.
    BackgroundTick,
    /// There is no main window yet; its first frame re-arms the timer.
    Nothing,
}

/// Pure wake decision. Background ticks are only sent to an app in tray mode, which knows them.
pub(crate) fn decide_wake_action(
    window: Option<MainWindowState>,
    app_attached: bool,
) -> WakeAction {
    match window {
        None => WakeAction::Nothing,
        Some(state) if state.visible && !state.minimized => WakeAction::Redraw,
        Some(_) if app_attached => WakeAction::BackgroundTick,
        Some(_) => WakeAction::Redraw,
    }
}

/// A user action on the tray icon.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum TrayEvent {
    /// Bring the main window back.
    Activate,
    /// Show the tray menu, at `anchor` (screen coordinates) or else at the cursor.
    ContextMenu { anchor: Option<(i32, i32)> },
}

const WM_CONTEXTMENU: u32 = 0x007B;
const WM_LBUTTONUP: u32 = 0x0202;
const WM_LBUTTONDBLCLK: u32 = 0x0203;
const WM_RBUTTONUP: u32 = 0x0205;
const NIN_SELECT: u32 = 0x0400;
const NIN_KEYSELECT: u32 = 0x0401;
const NIN_BALLOONUSERCLICK: u32 = 0x0405;

/// Decodes a [`WM_TRAY_CALLBACK`] message.
///
/// With `NOTIFYICON_VERSION_4` the event is in the low word of `lparam` and the anchor point in
/// `wparam`; a left click arrives as `NIN_SELECT`, the keyboard as `NIN_KEYSELECT` and a right
/// click (or the menu key) as `WM_CONTEXTMENU`. Without it (an old shell refused the version) the
/// raw mouse message is used instead. A click on a due-date balloon also brings the window back.
pub(crate) fn decode_tray_callback(
    wparam: usize,
    lparam: isize,
    version4: bool,
) -> Option<TrayEvent> {
    let event = (lparam as usize & 0xFFFF) as u32;
    match event {
        NIN_SELECT | NIN_KEYSELECT | WM_LBUTTONDBLCLK | NIN_BALLOONUSERCLICK => {
            Some(TrayEvent::Activate)
        }
        WM_LBUTTONUP if !version4 => Some(TrayEvent::Activate),
        WM_CONTEXTMENU if version4 => Some(TrayEvent::ContextMenu {
            anchor: Some((
                i32::from((wparam & 0xFFFF) as u16 as i16),
                i32::from(((wparam >> 16) & 0xFFFF) as u16 as i16),
            )),
        }),
        WM_RBUTTONUP if !version4 => Some(TrayEvent::ContextMenu { anchor: None }),
        _ => None,
    }
}

/// A chosen tray menu item.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum MenuCommand {
    Show,
    Exit,
}

/// Maps a `TrackPopupMenuEx` result to a menu command; `0` means dismissed.
pub(crate) fn menu_command(id: u32) -> Option<MenuCommand> {
    match id {
        MENU_ID_SHOW => Some(MenuCommand::Show),
        MENU_ID_EXIT => Some(MenuCommand::Exit),
        _ => None,
    }
}

/// Accent of the light theme (`0x2E90FA`, see [`crate::window_options`]) as `(r, g, b)`.
const ICON_ACCENT: (u8, u8, u8) = (0x2E, 0x90, 0xFA);

/// Renders the tray icon: an accent disc with a white ring around a centre dot, a focus point
/// ("fovea"), anti-aliased with 4×4 supersampling. Returns `size × size` straight-alpha BGRA
/// pixels, top row first. Drawn at the exact small-icon size of the display so it stays crisp at
/// any scale (`size` is clamped to `8..=256`).
pub(crate) fn render_tray_icon_bgra(size: u32) -> Vec<u8> {
    const SUB: u32 = 4;
    let size = size.clamp(8, 256);
    let side = size as usize;
    let mut pixels = vec![0u8; side * side * 4];
    let extent = size as f32;
    let centre = extent / 2.0;
    let outer = extent * 0.47;
    let ring_outer = extent * 0.31;
    let ring_inner = extent * 0.19;
    for y in 0..side {
        for x in 0..side {
            let mut inside = 0u32;
            let mut white = 0u32;
            for sy in 0..SUB {
                for sx in 0..SUB {
                    let fx = x as f32 + (sx as f32 + 0.5) / SUB as f32 - centre;
                    let fy = y as f32 + (sy as f32 + 0.5) / SUB as f32 - centre;
                    let distance = (fx * fx + fy * fy).sqrt();
                    if distance <= outer {
                        inside += 1;
                        if (ring_inner..=ring_outer).contains(&distance) {
                            white += 1;
                        }
                    }
                }
            }
            if inside == 0 {
                continue;
            }
            let mix = |accent: u8| -> u8 {
                ((u32::from(accent) * (inside - white) + 255 * white) / inside) as u8
            };
            let offset = (y * side + x) * 4;
            pixels[offset] = mix(ICON_ACCENT.2);
            pixels[offset + 1] = mix(ICON_ACCENT.1);
            pixels[offset + 2] = mix(ICON_ACCENT.0);
            pixels[offset + 3] = ((inside * 255 + SUB * SUB / 2) / (SUB * SUB)) as u8;
        }
    }
    pixels
}

/// Packs `size × size` BGRA pixels into the in-memory icon resource format that
/// `CreateIconFromResourceEx` reads: a `BITMAPINFOHEADER` of double height, the 32-bit colour
/// rows bottom-up, then the 1-bit AND mask bottom-up (set where fully transparent, for paths that
/// ignore alpha). `None` if `bgra` does not hold `size × size` pixels.
pub(crate) fn icon_resource_bytes(size: u32, bgra: &[u8]) -> Option<Vec<u8>> {
    let side = size as usize;
    if side == 0 || bgra.len() != side * side * 4 {
        return None;
    }
    let row_bytes = side * 4;
    let mask_stride = side.div_ceil(32) * 4;
    let image_bytes = bgra.len() + mask_stride * side;
    let mut out = Vec::with_capacity(40 + image_bytes);
    out.extend_from_slice(&40u32.to_le_bytes()); // biSize
    out.extend_from_slice(&i32::try_from(size).ok()?.to_le_bytes()); // biWidth
    out.extend_from_slice(&i32::try_from(size.checked_mul(2)?).ok()?.to_le_bytes()); // biHeight: colour + mask
    out.extend_from_slice(&1u16.to_le_bytes()); // biPlanes
    out.extend_from_slice(&32u16.to_le_bytes()); // biBitCount
    out.extend_from_slice(&0u32.to_le_bytes()); // biCompression = BI_RGB
    out.extend_from_slice(&u32::try_from(image_bytes).ok()?.to_le_bytes()); // biSizeImage
    out.extend_from_slice(&[0u8; 16]); // resolution and palette: unused
    for row in bgra.chunks_exact(row_bytes).rev() {
        out.extend_from_slice(row);
    }
    for row in bgra.chunks_exact(row_bytes).rev() {
        let mut bits = vec![0u8; mask_stride];
        for (x, pixel) in row.as_chunks::<4>().0.iter().enumerate() {
            if pixel[3] == 0 {
                bits[x / 8] |= 0x80 >> (x % 8);
            }
        }
        out.extend_from_slice(&bits);
    }
    Some(out)
}

/// Shows, restores (if minimized) and foregrounds Fovea's main window. Callable from any thread:
/// this is what the tray icon, the tray menu, a second launch and the global hotkey use to bring
/// the window back.
///
/// A hidden window is shown in its previous state (maximized stays maximized) and a minimized one
/// is restored. Returns `false` when there is no main window (headless tests, before the first
/// frame) or on other platforms.
pub(crate) fn show_main_window() -> bool {
    #[cfg(windows)]
    {
        win32::show_main_window()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Hides Fovea's main window and its taskbar button without closing it. Callable from any thread.
///
/// This does not flush drafts: the process and every in-memory draft stay alive, and the window
/// comes back with [`show_main_window`]. Closing the window in tray mode goes through
/// `FoveaApp::close_requested`, which flushes first and only then hides. Returns `false` when
/// there is no main window or on other platforms.
pub(crate) fn hide_main_window() -> bool {
    #[cfg(windows)]
    {
        win32::hide_main_window()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// Whether Fovea's main window exists and is hidden (to the tray). Callable from any thread.
pub(crate) fn is_main_window_hidden() -> bool {
    #[cfg(windows)]
    {
        win32::is_main_window_hidden()
    }
    #[cfg(not(windows))]
    {
        false
    }
}

/// The tray icon that due-date balloons should be shown on instead of a second icon.
#[cfg(windows)]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct SharedIconTarget {
    /// Host window of the icon, as an address.
    pub(crate) hwnd: usize,
    /// `uID` of the icon.
    pub(crate) uid: u32,
    /// Icon image (`HICON`, as an address) and callback message, so that a balloon raised before
    /// the shell has the icon can register it under this same identity: still one Fovea icon.
    pub(crate) hicon: usize,
    pub(crate) callback_message: u32,
}

#[cfg(windows)]
static SHARED_ICON: std::sync::Mutex<Option<SharedIconTarget>> = std::sync::Mutex::new(None);

/// The resident tray icon, from the moment the tray host starts until it is dropped (whether or
/// not the shell has accepted the icon yet). The notifier's worker thread shows due-date balloons
/// on it (see [`show_balloon`]) rather than adding an icon of its own.
#[cfg(windows)]
pub(crate) fn shared_icon_target() -> Option<SharedIconTarget> {
    *SHARED_ICON
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner)
}

#[cfg(windows)]
fn publish_shared_icon(target: SharedIconTarget) {
    *SHARED_ICON
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner) = Some(target);
}

/// Clears the shared icon only if it is still `target`, so a stale host never withdraws a newer
/// one.
#[cfg(windows)]
fn withdraw_shared_icon(target: SharedIconTarget) {
    let mut shared = SHARED_ICON
        .lock()
        .unwrap_or_else(std::sync::PoisonError::into_inner);
    if *shared == Some(target) {
        *shared = None;
    }
}

#[cfg(windows)]
pub(crate) use win32::{TrayHost, show_balloon};

/// Tray host stand-in for platforms without a tray yet: never starts, so tray mode stays off.
#[cfg(not(windows))]
pub(crate) struct TrayHost {
    _private: (),
}

#[cfg(not(windows))]
impl TrayHost {
    pub(crate) fn start(_instance_key: &str) -> Option<Self> {
        None
    }

    pub(crate) fn link(&self) -> TrayLink {
        TrayLink::new(Arc::default(), Box::new(NativeMainWindow))
    }

    pub(crate) fn install_background_waker(
        &self,
        _slot: &Arc<(Mutex<WakeScheduleState>, Condvar)>,
    ) {
    }
}

#[cfg(windows)]
#[allow(unsafe_code)]
mod win32 {
    use std::cell::Cell;
    use std::ffi::c_void;
    use std::mem::{size_of, zeroed};
    use std::ptr::{NonNull, null, null_mut, without_provenance, without_provenance_mut};
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::{Arc, Condvar, Mutex, PoisonError};

    use super::{
        MENU_EXIT_LABEL, MENU_ID_EXIT, MENU_ID_SHOW, MENU_SHOW_LABEL, MainWindowState, MenuCommand,
        NativeMainWindow, SharedIconTarget, TRAY_TOOLTIP, TrayEvent, TrayLink, TraySignals,
        WM_FOVEA_ACTIVATE, WM_FOVEA_WAKE, WM_TRAY_CALLBACK, WakeAction, decide_wake_action,
        decode_tray_callback, host_window_class, icon_resource_bytes, menu_command,
        publish_shared_icon, render_tray_icon_bgra, withdraw_shared_icon,
    };
    use crate::app::WakeScheduleState;
    use crate::notifier::{DesktopNotification, DueAlertKind, encode_utf16_fixed};

    type Bool = i32;
    type Dword = u32;
    type Uint = u32;
    type Atom = u16;
    type Handle = *mut c_void;
    type Hwnd = Handle;
    type Hinstance = Handle;
    type Hicon = Handle;
    type Hmenu = Handle;
    type Wparam = usize;
    type Lparam = isize;
    type Lresult = isize;
    type WndProc = unsafe extern "system" fn(Hwnd, Uint, Wparam, Lparam) -> Lresult;
    type EnumWindowsProc = unsafe extern "system" fn(Hwnd, Lparam) -> Bool;
    type FarProc = unsafe extern "system" fn() -> isize;
    type SetThreadDpiAwarenessContextFn = unsafe extern "system" fn(isize) -> isize;

    const WM_NULL: Uint = 0x0000;
    const WM_CLOSE: Uint = 0x0010;
    const WM_TIMER: Uint = 0x0113;

    const SW_HIDE: i32 = 0;
    const SW_SHOW: i32 = 5;
    const SW_RESTORE: i32 = 9;

    const WS_POPUP: Dword = 0x8000_0000;
    const WS_EX_TOOLWINDOW: Dword = 0x0000_0080;
    const GWLP_USERDATA: i32 = -21;
    const RDW_INTERNALPAINT: Uint = 0x0002;
    const MSGFLT_ALLOW: Dword = 1;

    const MF_STRING: Uint = 0x0000;
    const MF_SEPARATOR: Uint = 0x0800;
    const TPM_LEFTALIGN: Uint = 0x0000;
    const TPM_RIGHTBUTTON: Uint = 0x0002;
    const TPM_RIGHTALIGN: Uint = 0x0008;
    const TPM_BOTTOMALIGN: Uint = 0x0020;
    const TPM_NONOTIFY: Uint = 0x0080;
    const TPM_RETURNCMD: Uint = 0x0100;
    const SM_MENUDROPALIGNMENT: i32 = 40;
    const SM_CXSMICON: i32 = 49;

    const NIM_ADD: Dword = 0x0000_0000;
    const NIM_MODIFY: Dword = 0x0000_0001;
    const NIM_DELETE: Dword = 0x0000_0002;
    const NIM_SETVERSION: Dword = 0x0000_0004;
    const NIF_MESSAGE: Uint = 0x0000_0001;
    const NIF_ICON: Uint = 0x0000_0002;
    const NIF_TIP: Uint = 0x0000_0004;
    const NIF_INFO: Uint = 0x0000_0010;
    const NIF_SHOWTIP: Uint = 0x0000_0080;
    const NIIF_INFO: Dword = 0x0000_0001;
    const NIIF_WARNING: Dword = 0x0000_0002;
    const NOTIFYICON_VERSION_4: Uint = 4;

    const ERROR_CLASS_ALREADY_EXISTS: Dword = 1410;
    const IDI_APPLICATION_ID: usize = 32512;
    const ICON_RESOURCE_VERSION: Dword = 0x0003_0000;

    /// `DPI_AWARENESS_CONTEXT_PER_MONITOR_AWARE_V2` and `..._SYSTEM_AWARE`.
    const DPI_CONTEXT_PER_MONITOR_V2: isize = -4;
    const DPI_CONTEXT_SYSTEM_AWARE: isize = -2;

    /// `uID` of the single tray icon.
    const TRAY_ICON_ID: Uint = 1;
    /// Timer that retries adding the icon while the shell is not ready (for example at logon).
    const ICON_RETRY_TIMER_ID: usize = 1;
    const ICON_RETRY_INTERVAL_MS: Uint = 2_000;
    const ICON_RETRY_LIMIT: u32 = 30;

    /// Title of the hidden tray host window. Deliberately not `Fovea`, which identifies the main
    /// window (here and in `text_edit`'s main-window lookup).
    const HOST_WINDOW_TITLE: &str = "Fovea 托盘";
    /// winit 0.30's window class on Windows, and the main window's title (`window_options`).
    const WINIT_WINDOW_CLASS: &str = "Window Class";
    const MAIN_WINDOW_TITLE: &str = "Fovea";

    #[repr(C)]
    struct WndClassW {
        style: Uint,
        lpfn_wnd_proc: Option<WndProc>,
        cb_cls_extra: i32,
        cb_wnd_extra: i32,
        h_instance: Hinstance,
        h_icon: Hicon,
        h_cursor: Handle,
        hbr_background: Handle,
        lpsz_menu_name: *const u16,
        lpsz_class_name: *const u16,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    struct Guid {
        data1: u32,
        data2: u16,
        data3: u16,
        data4: [u8; 8],
    }

    /// `NOTIFYICONDATAW` (Vista and later layout).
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
    #[derive(Clone, Copy, Default)]
    struct Point {
        x: i32,
        y: i32,
    }

    #[cfg(test)]
    #[repr(C)]
    struct Msg {
        hwnd: Hwnd,
        message: Uint,
        w_param: Wparam,
        l_param: Lparam,
        time: Dword,
        pt: Point,
    }

    #[link(name = "kernel32")]
    unsafe extern "system" {
        fn GetModuleHandleW(lp_module_name: *const u16) -> Hinstance;
        fn GetProcAddress(h_module: Hinstance, lp_proc_name: *const u8) -> Option<FarProc>;
        fn GetLastError() -> Dword;
        fn GetCurrentProcessId() -> Dword;
        fn GetCurrentThreadId() -> Dword;
    }

    #[link(name = "user32")]
    unsafe extern "system" {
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
        fn DefWindowProcW(h_wnd: Hwnd, msg: Uint, w_param: Wparam, l_param: Lparam) -> Lresult;
        fn RegisterWindowMessageW(lp_string: *const u16) -> Uint;
        fn ChangeWindowMessageFilterEx(
            h_wnd: Hwnd,
            message: Uint,
            action: Dword,
            p_change_filter_struct: *mut c_void,
        ) -> Bool;
        fn PostMessageW(h_wnd: Hwnd, msg: Uint, w_param: Wparam, l_param: Lparam) -> Bool;
        fn SendMessageW(h_wnd: Hwnd, msg: Uint, w_param: Wparam, l_param: Lparam) -> Lresult;
        fn ShowWindow(h_wnd: Hwnd, n_cmd_show: i32) -> Bool;
        fn ShowWindowAsync(h_wnd: Hwnd, n_cmd_show: i32) -> Bool;
        fn IsWindow(h_wnd: Hwnd) -> Bool;
        fn IsWindowVisible(h_wnd: Hwnd) -> Bool;
        fn IsIconic(h_wnd: Hwnd) -> Bool;
        fn SetForegroundWindow(h_wnd: Hwnd) -> Bool;
        fn GetWindowThreadProcessId(h_wnd: Hwnd, lpdw_process_id: *mut Dword) -> Dword;
        fn EnumWindows(lp_enum_func: EnumWindowsProc, l_param: Lparam) -> Bool;
        fn GetClassNameW(h_wnd: Hwnd, lp_class_name: *mut u16, n_max_count: i32) -> i32;
        fn InternalGetWindowText(h_wnd: Hwnd, p_string: *mut u16, cch_max_count: i32) -> i32;
        fn RedrawWindow(
            h_wnd: Hwnd,
            lprc_update: *const c_void,
            hrgn_update: Handle,
            flags: Uint,
        ) -> Bool;
        fn CreatePopupMenu() -> Hmenu;
        fn AppendMenuW(
            h_menu: Hmenu,
            u_flags: Uint,
            u_id_new_item: usize,
            lp_new_item: *const u16,
        ) -> Bool;
        fn SetMenuDefaultItem(h_menu: Hmenu, u_item: Uint, f_by_pos: Uint) -> Bool;
        fn TrackPopupMenuEx(
            h_menu: Hmenu,
            u_flags: Uint,
            x: i32,
            y: i32,
            h_wnd: Hwnd,
            lptpm: *const c_void,
        ) -> Bool;
        fn DestroyMenu(h_menu: Hmenu) -> Bool;
        fn GetCursorPos(lp_point: *mut Point) -> Bool;
        fn GetSystemMetrics(n_index: i32) -> i32;
        fn CreateIconFromResourceEx(
            presbits: *const u8,
            dw_res_size: Dword,
            f_icon: Bool,
            dw_ver: Dword,
            cx_desired: i32,
            cy_desired: i32,
            flags: Uint,
        ) -> Hicon;
        fn DestroyIcon(h_icon: Hicon) -> Bool;
        fn LoadIconW(h_instance: Hinstance, lp_icon_name: *const u16) -> Hicon;
        fn SetTimer(
            h_wnd: Hwnd,
            n_id_event: usize,
            u_elapse: Uint,
            lp_timer_func: *const c_void,
        ) -> usize;
        fn KillTimer(h_wnd: Hwnd, u_id_event: usize) -> Bool;
    }

    #[cfg(target_pointer_width = "64")]
    #[link(name = "user32")]
    unsafe extern "system" {
        fn GetWindowLongPtrW(h_wnd: Hwnd, n_index: i32) -> isize;
        fn SetWindowLongPtrW(h_wnd: Hwnd, n_index: i32, dw_new_long: isize) -> isize;
    }

    // 32-bit `user32` has no `*LongPtr*` exports; the `LONG` versions are pointer-sized there.
    #[cfg(target_pointer_width = "32")]
    #[link(name = "user32")]
    unsafe extern "system" {
        #[link_name = "GetWindowLongW"]
        fn GetWindowLongPtrW(h_wnd: Hwnd, n_index: i32) -> isize;
        #[link_name = "SetWindowLongW"]
        fn SetWindowLongPtrW(h_wnd: Hwnd, n_index: i32, dw_new_long: isize) -> isize;
    }

    #[cfg(test)]
    #[link(name = "user32")]
    unsafe extern "system" {
        fn PeekMessageW(
            lp_msg: *mut Msg,
            h_wnd: Hwnd,
            w_msg_filter_min: Uint,
            w_msg_filter_max: Uint,
            w_remove_msg: Uint,
        ) -> Bool;
        fn DispatchMessageW(lp_msg: *const Msg) -> Lresult;
        fn SetWindowPos(
            h_wnd: Hwnd,
            h_wnd_insert_after: Hwnd,
            x: i32,
            y: i32,
            cx: i32,
            cy: i32,
            u_flags: Uint,
        ) -> Bool;
    }

    #[link(name = "shell32")]
    unsafe extern "system" {
        fn Shell_NotifyIconW(dw_message: Dword, lp_data: *mut NotifyIconDataW) -> Bool;
    }

    /// NUL-terminated UTF-16 with embedded NULs replaced, so Win32 never truncates early.
    fn wide(text: &str) -> Vec<u16> {
        text.encode_utf16()
            .map(|unit| if unit == 0 { u16::from(b' ') } else { unit })
            .chain(std::iter::once(0))
            .collect()
    }

    fn hwnd_from(address: usize) -> Hwnd {
        without_provenance_mut(address)
    }

    /// Runs the enclosed Win32 calls with a DPI-aware thread context, restoring the previous one on
    /// drop. The tray host is created before the event loop exists, and winit only makes the
    /// process DPI aware when it builds the loop: without this the host (and its menu) would be
    /// DPI-unaware and the small-icon metric would report 96 DPI, giving a blurry, upscaled icon.
    /// `SetThreadDpiAwarenessContext` (Windows 10 1607) is looked up at run time, so older
    /// systems still start, at 96 DPI.
    struct ThreadDpiScope {
        restore: Option<(SetThreadDpiAwarenessContextFn, isize)>,
    }

    impl ThreadDpiScope {
        fn enter() -> Self {
            let module = wide("user32.dll");
            // SAFETY: `module` is NUL-terminated; `user32.dll` is loaded in every GUI process and
            // the handle is not owned. The name is a NUL-terminated C string literal.
            let proc_address = unsafe {
                let user32 = GetModuleHandleW(module.as_ptr());
                if user32.is_null() {
                    return Self { restore: None };
                }
                GetProcAddress(user32, c"SetThreadDpiAwarenessContext".as_ptr().cast())
            };
            let Some(proc_address) = proc_address else {
                return Self { restore: None };
            };
            // SAFETY: the export named `SetThreadDpiAwarenessContext` has exactly this signature
            // (`DPI_AWARENESS_CONTEXT` is a pointer-sized handle, passed and returned by value).
            let set_context = unsafe {
                std::mem::transmute::<FarProc, SetThreadDpiAwarenessContextFn>(proc_address)
            };
            // SAFETY: the constants are the documented pseudo-handles; an unsupported one returns
            // 0 and changes nothing.
            let previous = unsafe {
                match set_context(DPI_CONTEXT_PER_MONITOR_V2) {
                    0 => set_context(DPI_CONTEXT_SYSTEM_AWARE),
                    previous => previous,
                }
            };
            Self {
                restore: (previous != 0).then_some((set_context, previous)),
            }
        }
    }

    impl Drop for ThreadDpiScope {
        fn drop(&mut self) {
            if let Some((set_context, previous)) = self.restore {
                // SAFETY: `previous` is the context this thread had before `enter`.
                unsafe {
                    let _ = set_context(previous);
                }
            }
        }
    }

    /// Last main window found, as an address; revalidated on every use.
    static MAIN_HWND: AtomicUsize = AtomicUsize::new(0);

    fn utf16_eq(units: &[u16], text: &str) -> bool {
        units.iter().copied().eq(text.encode_utf16())
    }

    /// How well `hwnd` matches Fovea's main window: 2 for a winit window of this process titled
    /// `Fovea`, 1 for another winit window of this process, 0 otherwise. Sends no messages
    /// (`InternalGetWindowText` reads the title directly), so it is safe from any thread even
    /// while the UI thread is busy.
    fn main_window_score(hwnd: Hwnd, pid: Dword) -> u8 {
        let mut class = [0u16; 64];
        let mut title = [0u16; 64];
        // SAFETY: `IsWindow` accepts any value; the buffers outlive the calls and their lengths
        // are passed.
        unsafe {
            if hwnd.is_null() || IsWindow(hwnd) == 0 {
                return 0;
            }
            let mut window_pid: Dword = 0;
            GetWindowThreadProcessId(hwnd, &mut window_pid);
            if window_pid != pid {
                return 0;
            }
            let class_len = GetClassNameW(hwnd, class.as_mut_ptr(), class.len() as i32);
            if class_len <= 0 || !utf16_eq(&class[..class_len as usize], WINIT_WINDOW_CLASS) {
                return 0;
            }
            let title_len = InternalGetWindowText(hwnd, title.as_mut_ptr(), title.len() as i32);
            if title_len > 0 && utf16_eq(&title[..title_len as usize], MAIN_WINDOW_TITLE) {
                2
            } else {
                1
            }
        }
    }

    /// Finds Fovea's main (winit) window among this process's top-level windows, hidden ones
    /// included.
    pub(super) fn find_main_window() -> Option<Hwnd> {
        struct Search {
            pid: Dword,
            best: Hwnd,
            best_score: u8,
        }

        unsafe extern "system" fn visit(hwnd: Hwnd, l_param: Lparam) -> Bool {
            // SAFETY: `l_param` is the `Search` that `find_main_window` keeps alive for the whole
            // synchronous `EnumWindows` call.
            let search = unsafe { &mut *(l_param as *mut Search) };
            let score = main_window_score(hwnd, search.pid);
            if score > search.best_score {
                search.best_score = score;
                search.best = hwnd;
            }
            Bool::from(search.best_score < 2)
        }

        // SAFETY: `GetCurrentProcessId` has no preconditions.
        let pid = unsafe { GetCurrentProcessId() };
        let cached = hwnd_from(MAIN_HWND.load(Ordering::Relaxed));
        if main_window_score(cached, pid) == 2 {
            return Some(cached);
        }
        let mut search = Search {
            pid,
            best: null_mut(),
            best_score: 0,
        };
        // SAFETY: `EnumWindows` calls `visit` synchronously with `search`, which outlives it.
        unsafe {
            let _ = EnumWindows(visit, (&mut search as *mut Search) as Lparam);
        }
        if search.best.is_null() {
            return None;
        }
        MAIN_HWND.store(search.best.addr(), Ordering::Relaxed);
        Some(search.best)
    }

    fn window_state(hwnd: Hwnd) -> MainWindowState {
        // SAFETY: both calls accept any window handle and only read state.
        unsafe {
            MainWindowState {
                visible: IsWindowVisible(hwnd) != 0,
                minimized: IsIconic(hwnd) != 0,
            }
        }
    }

    fn owned_by_current_thread(hwnd: Hwnd) -> bool {
        // SAFETY: plain queries; a null process id pointer is allowed.
        unsafe { GetWindowThreadProcessId(hwnd, null_mut()) == GetCurrentThreadId() }
    }

    /// `ShowWindow` on the window's own thread; `ShowWindowAsync` from any other thread, so a
    /// caller such as a hotkey thread never blocks on a busy UI thread.
    fn show_window_command(hwnd: Hwnd, command: i32) {
        // SAFETY: `hwnd` is a live window of this process; both calls accept any command value.
        unsafe {
            if owned_by_current_thread(hwnd) {
                let _ = ShowWindow(hwnd, command);
            } else {
                let _ = ShowWindowAsync(hwnd, command);
            }
        }
    }

    pub(super) fn show_main_window() -> bool {
        let Some(hwnd) = find_main_window() else {
            return false;
        };
        let state = window_state(hwnd);
        if !state.visible {
            // `SW_SHOW` keeps the window's previous placement, maximized included.
            show_window_command(hwnd, SW_SHOW);
        }
        if state.minimized {
            show_window_command(hwnd, SW_RESTORE);
        }
        // SAFETY: `hwnd` is a live window; the call only asks the system to activate it. It may
        // be refused by the foreground lock, in which case the taskbar button flashes instead.
        unsafe {
            let _ = SetForegroundWindow(hwnd);
        }
        true
    }

    pub(super) fn hide_main_window() -> bool {
        let Some(hwnd) = find_main_window() else {
            return false;
        };
        show_window_command(hwnd, SW_HIDE);
        true
    }

    pub(super) fn is_main_window_hidden() -> bool {
        find_main_window().is_some_and(|hwnd| !window_state(hwnd).visible)
    }

    fn base_icon_data(hwnd: Hwnd) -> NotifyIconDataW {
        // SAFETY: `NotifyIconDataW` is plain old data; all-zero is a valid empty value.
        let mut data: NotifyIconDataW = unsafe { zeroed() };
        data.cb_size = size_of::<NotifyIconDataW>() as Dword;
        data.h_wnd = hwnd;
        data.u_id = TRAY_ICON_ID;
        data
    }

    /// `NIM_MODIFY` payload that shows `notification` as a balloon (a toast on Windows 10 and
    /// later) on the tray icon `target`.
    pub(super) fn balloon_data(
        target: SharedIconTarget,
        notification: &DesktopNotification,
    ) -> NotifyIconDataW {
        let mut data = base_icon_data(hwnd_from(target.hwnd));
        data.u_id = target.uid;
        // Repeating the tip keeps the standard tooltip of a `NOTIFYICON_VERSION_4` icon.
        data.u_flags = NIF_INFO | NIF_TIP | NIF_SHOWTIP;
        encode_utf16_fixed(TRAY_TOOLTIP, &mut data.sz_tip);
        let title = if notification.title.trim().is_empty() {
            "Fovea"
        } else {
            notification.title.as_str()
        };
        encode_utf16_fixed(title, &mut data.sz_info_title);
        // The shell drops a balloon whose text is empty: fall back to the title.
        let body = if notification.body.trim().is_empty() {
            title
        } else {
            notification.body.as_str()
        };
        encode_utf16_fixed(body, &mut data.sz_info);
        data.dw_info_flags = match notification.kind {
            DueAlertKind::Overdue => NIIF_WARNING,
            DueAlertKind::DueSoon => NIIF_INFO,
        };
        data
    }

    /// Shows `notification` as a balloon on the resident tray icon `target`. Callable from any
    /// thread (the notifier's worker uses it).
    ///
    /// If the shell does not have the icon yet (Explorer started after Fovea, or is restarting),
    /// the icon is added together with the balloon under the tray's own identity, so there is
    /// still exactly one Fovea icon; the host adopts it on its next retry or `TaskbarCreated`.
    pub(crate) fn show_balloon(
        target: SharedIconTarget,
        notification: &DesktopNotification,
    ) -> bool {
        let mut data = balloon_data(target, notification);
        // SAFETY: `data` is a fully initialised `NOTIFYICONDATAW` with its size set.
        if unsafe { Shell_NotifyIconW(NIM_MODIFY, &mut data) } != 0 {
            return true;
        }
        let mut data = icon_registration_data(target, data);
        // SAFETY: as above; the icon handle stays valid until the host is dropped, which happens
        // only after the app (and so this notifier worker) has shut down.
        unsafe { Shell_NotifyIconW(NIM_ADD, &mut data) != 0 }
    }

    /// `balloon` extended with what `NIM_ADD` needs to register the tray icon itself.
    pub(super) fn icon_registration_data(
        target: SharedIconTarget,
        balloon: NotifyIconDataW,
    ) -> NotifyIconDataW {
        let mut data = balloon;
        data.u_flags |= NIF_MESSAGE | NIF_ICON;
        data.h_icon = hwnd_from(target.hicon);
        data.u_callback_message = target.callback_message;
        data
    }

    fn shared_target_of(hwnd: Hwnd, state: &HostState) -> SharedIconTarget {
        SharedIconTarget {
            hwnd: hwnd.addr(),
            uid: TRAY_ICON_ID,
            hicon: state.hicon.addr(),
            callback_message: WM_TRAY_CALLBACK,
        }
    }

    /// State of the tray host window, reached from its window procedure through `GWLP_USERDATA`.
    struct HostState {
        signals: Arc<TraySignals>,
        /// Whether this host shows a tray icon at all (tests create hosts without one).
        wants_icon: bool,
        hicon: Hicon,
        /// The icon was created here and must be destroyed (not a shared system icon).
        owns_icon: bool,
        /// `TaskbarCreated`, broadcast when Explorer (re)starts; 0 if it could not be registered.
        taskbar_created: Uint,
        /// The shell accepted `NOTIFYICON_VERSION_4`, which changes the callback format.
        version4: Cell<bool>,
        icon_retries: Cell<u32>,
        #[cfg(test)]
        activations: Cell<u32>,
    }

    /// The hidden window that owns the tray icon, receives its clicks, the wake timer's boundaries
    /// and second launches' activation requests. Lives on the UI thread, whose event loop (winit's)
    /// dispatches its messages; dropping it removes the icon.
    pub(crate) struct TrayHost {
        hwnd: Hwnd,
        state: NonNull<HostState>,
    }

    impl TrayHost {
        /// Creates the host window and adds the tray icon. Call on the UI thread before
        /// `cpui::run`. `None` only if the window cannot be created; an icon the shell does not
        /// accept yet is retried and re-added when Explorer starts, and until then closing the
        /// window exits as before.
        pub(crate) fn start(instance_key: &str) -> Option<Self> {
            Self::create(instance_key, true)
        }

        /// A host without a tray icon, for tests that must not touch the real notification area.
        #[cfg(test)]
        pub(crate) fn start_without_icon(instance_key: &str) -> Option<Self> {
            Self::create(instance_key, false)
        }

        fn create(instance_key: &str, wants_icon: bool) -> Option<Self> {
            let class_name = wide(&host_window_class(instance_key));
            let title = wide(HOST_WINDOW_TITLE);
            let _dpi = ThreadDpiScope::enter();
            // SAFETY: `GetModuleHandleW(null)` returns this executable's handle, not owned.
            let instance = unsafe { GetModuleHandleW(null()) };
            let class = WndClassW {
                style: 0,
                lpfn_wnd_proc: Some(host_wnd_proc),
                cb_cls_extra: 0,
                cb_wnd_extra: 0,
                h_instance: instance,
                h_icon: null_mut(),
                h_cursor: null_mut(),
                hbr_background: null_mut(),
                lpsz_menu_name: null(),
                lpsz_class_name: class_name.as_ptr(),
            };
            // SAFETY: `class` and `class_name` are valid for the call, and `GetLastError` is read
            // right after it fails. A class registered earlier in this process (a restarted host)
            // is reused.
            let registered = unsafe {
                RegisterClassW(&class) != 0 || GetLastError() == ERROR_CLASS_ALREADY_EXISTS
            };
            if !registered {
                return None;
            }
            // A hidden top-level tool window rather than a message-only one: only top-level
            // windows receive the `TaskbarCreated` broadcast, and `FindWindowW` (used by a second
            // launch) does not search message-only windows. It is never shown.
            // SAFETY: the strings are NUL-terminated and outlive the call.
            let hwnd = unsafe {
                CreateWindowExW(
                    WS_EX_TOOLWINDOW,
                    class_name.as_ptr(),
                    title.as_ptr(),
                    WS_POPUP,
                    0,
                    0,
                    0,
                    0,
                    null_mut(),
                    null_mut(),
                    instance,
                    null_mut(),
                )
            };
            if hwnd.is_null() {
                return None;
            }
            let taskbar_created_name = wide("TaskbarCreated");
            // SAFETY: `hwnd` is the live window just created; the name is NUL-terminated. Allowing
            // the messages through UIPI lets a non-elevated second launch (and Explorer) reach an
            // elevated instance.
            let taskbar_created = unsafe {
                let _ =
                    ChangeWindowMessageFilterEx(hwnd, WM_FOVEA_ACTIVATE, MSGFLT_ALLOW, null_mut());
                let message = RegisterWindowMessageW(taskbar_created_name.as_ptr());
                if message != 0 {
                    let _ = ChangeWindowMessageFilterEx(hwnd, message, MSGFLT_ALLOW, null_mut());
                }
                message
            };
            let (hicon, owns_icon) = if wants_icon {
                create_tray_icon()
            } else {
                (null_mut(), false)
            };
            let state = Box::new(HostState {
                signals: Arc::default(),
                wants_icon,
                hicon,
                owns_icon,
                taskbar_created,
                version4: Cell::new(false),
                icon_retries: Cell::new(0),
                #[cfg(test)]
                activations: Cell::new(0),
            });
            let state = NonNull::from(Box::leak(state));
            // SAFETY: `state` stays allocated until `Drop` clears this slot and frees it.
            unsafe {
                let _ = SetWindowLongPtrW(hwnd, GWLP_USERDATA, state.as_ptr() as isize);
            }
            let host = Self { hwnd, state };
            if wants_icon {
                // Published before the icon is even added: from now on due-date balloons use this
                // identity, so the notifier never creates an icon of its own (see `show_balloon`).
                publish_shared_icon(shared_target_of(hwnd, host.state()));
                if !add_icon(hwnd, host.state()) {
                    schedule_icon_retry(hwnd, host.state());
                }
            }
            Some(host)
        }

        fn state(&self) -> &HostState {
            // SAFETY: `state` is valid for the host's whole life and only shared references to
            // it are ever created (mutation goes through `Cell`s and atomics).
            unsafe { self.state.as_ref() }
        }

        /// The link that puts a [`crate::FoveaApp`] into tray mode with this host.
        pub(crate) fn link(&self) -> TrayLink {
            TrayLink::new(
                Arc::clone(&self.state().signals),
                Box::new(NativeMainWindow),
            )
        }

        /// Routes the desktop wake timer through this host window, so a boundary reached while
        /// the main window is hidden or minimized still runs the app's housekeeping (see the
        /// module docs). Replaces the CPUI waker the first frame would otherwise install; while
        /// the window is visible the host requests the same redraw that waker did.
        pub(crate) fn install_background_waker(
            &self,
            slot: &Arc<(Mutex<WakeScheduleState>, Condvar)>,
        ) {
            let host = self.hwnd.addr();
            let waker = cpui::Waker::new(move || {
                // SAFETY: posting is thread-safe and fails harmlessly once the window is gone.
                unsafe {
                    let _ = PostMessageW(hwnd_from(host), WM_FOVEA_WAKE, 0, 0);
                }
            });
            let (lock, _) = &**slot;
            lock.lock().unwrap_or_else(PoisonError::into_inner).waker = Some(waker);
        }

        #[cfg(test)]
        pub(crate) fn signals(&self) -> &TraySignals {
            &self.state().signals
        }

        #[cfg(test)]
        pub(crate) fn activation_count(&self) -> u32 {
            self.state().activations.get()
        }

        /// Dispatches this window's queued messages, as the event loop would.
        #[cfg(test)]
        pub(crate) fn pump_messages(&self) {
            const PM_REMOVE: Uint = 0x0001;
            // SAFETY: `Msg` is plain old data; the loop only reads messages for this window.
            unsafe {
                let mut message: Msg = zeroed();
                while PeekMessageW(&mut message, self.hwnd, 0, 0, PM_REMOVE) != 0 {
                    DispatchMessageW(&message);
                }
            }
        }

        #[cfg(test)]
        pub(crate) fn post_for_test(&self, message: u32) -> bool {
            // SAFETY: `hwnd` is this host's live window.
            unsafe { PostMessageW(self.hwnd, message, 0, 0) != 0 }
        }
    }

    impl Drop for TrayHost {
        fn drop(&mut self) {
            let state = self.state();
            withdraw_shared_icon(shared_target_of(self.hwnd, state));
            state.signals.set_icon_visible(false);
            // SAFETY: the window was created on this thread (`TrayHost` is not `Send`), so it can
            // be destroyed here. `NIM_DELETE` is harmless if the icon is already gone, and runs
            // even when adding seemed to fail, in case the shell added it after a timeout.
            unsafe {
                let _ = KillTimer(self.hwnd, ICON_RETRY_TIMER_ID);
                if state.wants_icon {
                    let mut data = base_icon_data(self.hwnd);
                    let _ = Shell_NotifyIconW(NIM_DELETE, &mut data);
                }
                let _ = SetWindowLongPtrW(self.hwnd, GWLP_USERDATA, 0);
                let _ = DestroyWindow(self.hwnd);
                if state.owns_icon {
                    let _ = DestroyIcon(state.hicon);
                }
            }
            // SAFETY: the window procedure can no longer reach the state (the slot was cleared
            // and the window destroyed), and it was created by `Box::leak` in `create`.
            drop(unsafe { Box::from_raw(self.state.as_ptr()) });
        }
    }

    /// Small-icon size at the system DPI (16 px at 100 %, 24 px at 150 %); needs the
    /// [`ThreadDpiScope`] to report more than 96 DPI.
    fn small_icon_size() -> u32 {
        // SAFETY: plain metric query.
        let size = unsafe { GetSystemMetrics(SM_CXSMICON) };
        u32::try_from(size)
            .ok()
            .filter(|&size| size > 0)
            .unwrap_or(16)
    }

    /// The Fovea tray icon at the current small-icon size, or the stock application icon if it
    /// cannot be created. Returns the icon and whether it must be destroyed.
    fn create_tray_icon() -> (Hicon, bool) {
        let size = small_icon_size();
        if let Some(bytes) = icon_resource_bytes(size, &render_tray_icon_bgra(size)) {
            // SAFETY: `bytes` is a complete icon resource of the given length and size.
            let icon = unsafe {
                CreateIconFromResourceEx(
                    bytes.as_ptr(),
                    bytes.len() as Dword,
                    1,
                    ICON_RESOURCE_VERSION,
                    size as i32,
                    size as i32,
                    0,
                )
            };
            if !icon.is_null() {
                return (icon, true);
            }
        }
        // SAFETY: a stock system icon; shared, never destroyed.
        let icon = unsafe { LoadIconW(null_mut(), without_provenance(IDI_APPLICATION_ID)) };
        (icon, false)
    }

    /// Registers the tray icon with the shell (or adopts it if a balloon already registered it)
    /// and switches it to `NOTIFYICON_VERSION_4`.
    fn add_icon(hwnd: Hwnd, state: &HostState) -> bool {
        let mut data = base_icon_data(hwnd);
        data.u_flags = NIF_MESSAGE | NIF_ICON | NIF_TIP | NIF_SHOWTIP;
        data.u_callback_message = WM_TRAY_CALLBACK;
        data.h_icon = state.hicon;
        encode_utf16_fixed(TRAY_TOOLTIP, &mut data.sz_tip);
        // SAFETY: `data` is fully initialised with its size set; `hwnd` is the live host window.
        let added = unsafe {
            Shell_NotifyIconW(NIM_ADD, &mut data) != 0
                || Shell_NotifyIconW(NIM_MODIFY, &mut data) != 0
        };
        if added {
            data.u_timeout_or_version = NOTIFYICON_VERSION_4;
            // SAFETY: as above; `NIM_SETVERSION` only reads `uVersion` and the identity.
            let version4 = unsafe { Shell_NotifyIconW(NIM_SETVERSION, &mut data) != 0 };
            state.version4.set(version4);
            // SAFETY: killing a timer that is not running is harmless.
            unsafe {
                let _ = KillTimer(hwnd, ICON_RETRY_TIMER_ID);
            }
        }
        state.signals.set_icon_visible(added);
        added
    }

    fn schedule_icon_retry(hwnd: Hwnd, state: &HostState) {
        state.icon_retries.set(0);
        // SAFETY: `hwnd` is the live host window; the timer posts `WM_TIMER` to it.
        unsafe {
            let _ = SetTimer(hwnd, ICON_RETRY_TIMER_ID, ICON_RETRY_INTERVAL_MS, null());
        }
    }

    fn retry_icon(hwnd: Hwnd, state: &HostState) {
        let attempts = state.icon_retries.get() + 1;
        state.icon_retries.set(attempts);
        if !add_icon(hwnd, state) && attempts >= ICON_RETRY_LIMIT {
            // Give up until Explorer announces itself with `TaskbarCreated`.
            // SAFETY: `hwnd` is the live host window.
            unsafe {
                let _ = KillTimer(hwnd, ICON_RETRY_TIMER_ID);
            }
        }
    }

    /// Runs a wake timer boundary on the UI thread (see the module docs).
    fn deliver_wake(state: &HostState) {
        let main = find_main_window();
        match decide_wake_action(main.map(window_state), state.signals.app_attached()) {
            WakeAction::Redraw => {
                if let Some(hwnd) = main {
                    // The same request as winit's `Window::request_redraw`: a `WM_PAINT` without
                    // invalidating anything, so CPUI still presents only what changed.
                    // SAFETY: `hwnd` is a live window of this process.
                    unsafe {
                        let _ = RedrawWindow(hwnd, null(), null_mut(), RDW_INTERNALPAINT);
                    }
                }
            }
            WakeAction::BackgroundTick => {
                if let Some(hwnd) = main {
                    state.signals.request_background_tick();
                    // Sent, not posted: `FoveaApp::close_requested` consumes the marker during
                    // this very call, so no real close request can be mistaken for the tick.
                    // SAFETY: `hwnd` is a live window of this process on this thread.
                    unsafe {
                        let _ = SendMessageW(hwnd, WM_CLOSE, 0, 0);
                    }
                    // Clear any leftover marker if `SendMessageW` failed so a subsequent real
                    // `WM_CLOSE` is never swallowed as a background tick.
                    let _ = state.signals.take_background_tick();
                }
            }
            WakeAction::Nothing => {}
        }
    }

    /// The tray menu's `退出`: the next close request exits, and one is posted right away.
    fn request_exit(state: &HostState) {
        state.signals.request_exit();
        if let Some(hwnd) = find_main_window() {
            // Posted rather than sent, so the window closes after this menu handler unwinds.
            // SAFETY: `hwnd` is a live window of this process.
            unsafe {
                let _ = PostMessageW(hwnd, WM_CLOSE, 0, 0);
            }
        }
    }

    fn show_context_menu(hwnd: Hwnd, state: &HostState, anchor: Option<(i32, i32)>) {
        let show_label = wide(MENU_SHOW_LABEL);
        let exit_label = wide(MENU_EXIT_LABEL);
        // SAFETY: the menu is created, shown and destroyed here; the labels outlive it. The host
        // is made foreground first and sent `WM_NULL` afterwards, as the shell requires for a
        // tray menu to close when the user clicks elsewhere.
        let chosen = unsafe {
            let menu = CreatePopupMenu();
            if menu.is_null() {
                return;
            }
            let _ = AppendMenuW(menu, MF_STRING, MENU_ID_SHOW as usize, show_label.as_ptr());
            let _ = AppendMenuW(menu, MF_SEPARATOR, 0, null());
            let _ = AppendMenuW(menu, MF_STRING, MENU_ID_EXIT as usize, exit_label.as_ptr());
            let _ = SetMenuDefaultItem(menu, MENU_ID_SHOW, 0);
            let (x, y) = anchor.unwrap_or_else(|| {
                let mut point = Point::default();
                let _ = GetCursorPos(&mut point);
                (point.x, point.y)
            });
            let align = if GetSystemMetrics(SM_MENUDROPALIGNMENT) != 0 {
                TPM_RIGHTALIGN
            } else {
                TPM_LEFTALIGN
            };
            let _ = SetForegroundWindow(hwnd);
            let chosen = TrackPopupMenuEx(
                menu,
                TPM_RETURNCMD | TPM_NONOTIFY | TPM_RIGHTBUTTON | TPM_BOTTOMALIGN | align,
                x,
                y,
                hwnd,
                null(),
            );
            let _ = PostMessageW(hwnd, WM_NULL, 0, 0);
            let _ = DestroyMenu(menu);
            chosen
        };
        match menu_command(u32::try_from(chosen).unwrap_or(0)) {
            Some(MenuCommand::Show) => {
                let _ = super::show_main_window();
            }
            Some(MenuCommand::Exit) => request_exit(state),
            None => {}
        }
    }

    unsafe extern "system" fn host_wnd_proc(
        hwnd: Hwnd,
        msg: Uint,
        w_param: Wparam,
        l_param: Lparam,
    ) -> Lresult {
        // SAFETY: the slot holds 0 or the `HostState` of the `TrayHost` that owns this window,
        // which clears the slot before freeing the state.
        let state =
            unsafe { (GetWindowLongPtrW(hwnd, GWLP_USERDATA) as *const HostState).as_ref() };
        let Some(state) = state else {
            // SAFETY: default handling for messages before the state is attached.
            return unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) };
        };
        match msg {
            WM_TRAY_CALLBACK => {
                match decode_tray_callback(w_param, l_param, state.version4.get()) {
                    Some(TrayEvent::Activate) => {
                        let _ = super::show_main_window();
                    }
                    Some(TrayEvent::ContextMenu { anchor }) => {
                        show_context_menu(hwnd, state, anchor)
                    }
                    None => {}
                }
                0
            }
            WM_FOVEA_ACTIVATE => {
                #[cfg(test)]
                state.activations.set(state.activations.get() + 1);
                let _ = super::show_main_window();
                0
            }
            WM_FOVEA_WAKE => {
                deliver_wake(state);
                0
            }
            WM_TIMER if w_param == ICON_RETRY_TIMER_ID => {
                retry_icon(hwnd, state);
                0
            }
            _ if state.taskbar_created != 0 && msg == state.taskbar_created => {
                // Explorer restarted and forgot every icon: add ours again.
                if state.wants_icon && !add_icon(hwnd, state) {
                    schedule_icon_retry(hwnd, state);
                }
                0
            }
            // SAFETY: default handling for everything else.
            _ => unsafe { DefWindowProcW(hwnd, msg, w_param, l_param) },
        }
    }

    #[cfg(test)]
    mod tests {
        use super::{
            DispatchMessageW, Msg, NotifyIconDataW, PeekMessageW, RDW_INTERNALPAINT, RedrawWindow,
            SW_HIDE, SetWindowPos, ShowWindow, TrayHost, balloon_data, icon_registration_data,
        };
        use crate::notifier::{DesktopNotification, DueAlertKind};
        use crate::tray::{SharedIconTarget, WM_TRAY_CALLBACK};

        /// The assumption behind "no rendering and 0 % CPU while hidden": winit's
        /// `request_redraw` is `RedrawWindow(RDW_INTERNALPAINT)`, and Windows delivers no
        /// `WM_PAINT` for it while the window is hidden, so CPUI never gets `RedrawRequested`.
        /// The positive control shows the window for a moment as a 1×1, never-activated tool
        /// window far off screen, so nothing appears on the shared desktop.
        #[test]
        fn hidden_windows_get_no_paint_requests_so_cpui_draws_nothing_while_hidden() {
            const WM_PAINT: u32 = 0x000F;
            const PM_REMOVE: u32 = 0x0001;
            const SWP_NOZORDER_NOACTIVATE_SHOWWINDOW: u32 = 0x0004 | 0x0010 | 0x0040;

            let key = format!("Fovea.test-{}", uuid::Uuid::new_v4().simple());
            let host = TrayHost::start_without_icon(&key).expect("create hidden window");
            let hwnd = host.hwnd;
            let paint_pending = || {
                // SAFETY: `Msg` is plain old data; only this test window's paint is removed, and
                // it is dispatched so `DefWindowProcW` validates the window (a paint message that
                // is only removed would be generated again forever).
                unsafe {
                    let mut message: Msg = std::mem::zeroed();
                    let found =
                        PeekMessageW(&mut message, hwnd, WM_PAINT, WM_PAINT, PM_REMOVE) != 0;
                    if found {
                        DispatchMessageW(&message);
                    }
                    found
                }
            };

            // SAFETY: `hwnd` is the live hidden test window on this thread.
            unsafe {
                let _ = RedrawWindow(
                    hwnd,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    RDW_INTERNALPAINT,
                );
            }
            assert!(
                !paint_pending(),
                "a hidden window must not be asked to paint"
            );

            // SAFETY: as above; the window is 1×1 at (-32000, -32000), never activated, then
            // hidden again before the assertions.
            let painted_when_shown = unsafe {
                let _ = SetWindowPos(
                    hwnd,
                    std::ptr::null_mut(),
                    -32_000,
                    -32_000,
                    1,
                    1,
                    SWP_NOZORDER_NOACTIVATE_SHOWWINDOW,
                );
                for _ in 0..16 {
                    if !paint_pending() {
                        break;
                    }
                }
                let _ = RedrawWindow(
                    hwnd,
                    std::ptr::null(),
                    std::ptr::null_mut(),
                    RDW_INTERNALPAINT,
                );
                let painted = paint_pending();
                let _ = ShowWindow(hwnd, SW_HIDE);
                painted
            };
            assert!(
                painted_when_shown,
                "control: a visible window does get the paint request"
            );
        }

        #[test]
        fn notify_icon_data_matches_the_win32_layout() {
            #[cfg(target_pointer_width = "64")]
            assert_eq!(std::mem::size_of::<NotifyIconDataW>(), 976);
            #[cfg(target_pointer_width = "32")]
            assert_eq!(std::mem::size_of::<NotifyIconDataW>(), 956);
        }

        #[test]
        fn balloons_go_to_the_shared_icon_with_the_due_severity() {
            let target = SharedIconTarget {
                hwnd: 0x1234,
                uid: 7,
                hicon: 0x5678,
                callback_message: WM_TRAY_CALLBACK,
            };
            let overdue = DesktopNotification {
                task_id: None,
                title: "已逾期：提交周报".to_string(),
                body: "截止 12/4 09:00".to_string(),
                kind: DueAlertKind::Overdue,
            };
            let data = balloon_data(target, &overdue);
            assert_eq!(
                data.cb_size as usize,
                std::mem::size_of::<NotifyIconDataW>()
            );
            assert_eq!(data.h_wnd.addr(), 0x1234);
            assert_eq!(data.u_id, 7);
            assert_eq!(
                data.u_flags,
                0x10 | 0x04 | 0x80,
                "NIF_INFO | NIF_TIP | NIF_SHOWTIP"
            );
            assert_eq!(data.u_flags & 0x02, 0, "a balloon never replaces the icon");
            assert_eq!(data.dw_info_flags, 0x02, "overdue uses the warning icon");
            let text = |units: &[u16]| {
                let len = units
                    .iter()
                    .position(|&unit| unit == 0)
                    .unwrap_or(units.len());
                String::from_utf16_lossy(&units[..len])
            };
            assert_eq!(text(&data.sz_tip), "Fovea");
            assert_eq!(text(&data.sz_info_title), "已逾期：提交周报");
            assert_eq!(text(&data.sz_info), "截止 12/4 09:00");

            // When the shell does not have the icon yet, the balloon registers it under the
            // tray's own identity (same window and id), never a second icon.
            let add = icon_registration_data(target, data);
            assert_eq!((add.h_wnd.addr(), add.u_id), (0x1234, 7));
            assert_eq!(
                add.u_flags,
                0x10 | 0x04 | 0x80 | 0x01 | 0x02,
                "plus MESSAGE | ICON"
            );
            assert_eq!(add.h_icon.addr(), 0x5678);
            assert_eq!(add.u_callback_message, WM_TRAY_CALLBACK);
            assert_eq!(text(&add.sz_info), "截止 12/4 09:00");

            let due_soon = DesktopNotification {
                task_id: None,
                title: "   ".to_string(),
                body: String::new(),
                kind: DueAlertKind::DueSoon,
            };
            let data = balloon_data(target, &due_soon);
            assert_eq!(data.dw_info_flags, 0x01, "due soon uses the info icon");
            assert_eq!(text(&data.sz_info_title), "Fovea");
            assert_eq!(
                text(&data.sz_info),
                "Fovea",
                "an empty body falls back to the title"
            );
        }
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use super::{
        CloseIntent, MENU_EXIT_LABEL, MENU_ID_EXIT, MENU_ID_SHOW, MENU_SHOW_LABEL, MainWindowState,
        MenuCommand, TRAY_TOOLTIP, TrayEvent, TrayLink, TraySignals, WakeAction,
        decide_close_intent, decide_wake_action, decode_tray_callback, host_window_class,
        icon_resource_bytes, menu_command, render_tray_icon_bgra,
    };

    #[test]
    fn close_intent_hides_to_tray_only_with_an_icon_and_exits_on_request() {
        // (exit_requested, window_hidden, icon_visible) -> intent
        let cases = [
            ((false, false, true), CloseIntent::HideToTray),
            ((false, false, false), CloseIntent::Close),
            ((true, false, true), CloseIntent::Exit),
            ((true, false, false), CloseIntent::Exit),
            ((true, true, true), CloseIntent::Exit),
            ((true, true, false), CloseIntent::Exit),
            ((false, true, true), CloseIntent::KeepHidden),
            ((false, true, false), CloseIntent::KeepHidden),
        ];
        for ((exit, hidden, icon), expected) in cases {
            assert_eq!(
                decide_close_intent(exit, hidden, icon),
                expected,
                "exit={exit} hidden={hidden} icon={icon}"
            );
        }
    }

    #[test]
    fn wake_redraws_a_visible_window_and_ticks_a_hidden_or_minimized_one() {
        let visible = MainWindowState {
            visible: true,
            minimized: false,
        };
        let hidden = MainWindowState {
            visible: false,
            minimized: false,
        };
        let minimized = MainWindowState {
            visible: true,
            minimized: true,
        };
        let hidden_minimized = MainWindowState {
            visible: false,
            minimized: true,
        };
        assert_eq!(decide_wake_action(None, true), WakeAction::Nothing);
        assert_eq!(decide_wake_action(Some(visible), true), WakeAction::Redraw);
        assert_eq!(decide_wake_action(Some(visible), false), WakeAction::Redraw);
        for state in [hidden, minimized, hidden_minimized] {
            assert_eq!(
                decide_wake_action(Some(state), true),
                WakeAction::BackgroundTick
            );
            // An app outside tray mode would take the tick's `WM_CLOSE` as a real close.
            assert_eq!(decide_wake_action(Some(state), false), WakeAction::Redraw);
        }
    }

    #[test]
    fn tray_callbacks_decode_for_version_4_and_legacy_shells() {
        let lparam = |event: u32| (event as isize) | (1 << 16);
        // Version 4: NIN_SELECT, NIN_KEYSELECT, double click and balloon click activate.
        for event in [0x0400, 0x0401, 0x0203, 0x0405] {
            assert_eq!(
                decode_tray_callback(0, lparam(event), true),
                Some(TrayEvent::Activate),
                "event {event:#x}"
            );
        }
        // Raw button-up messages are ignored with version 4 (NIN_SELECT / WM_CONTEXTMENU follow).
        assert_eq!(decode_tray_callback(0, lparam(0x0202), true), None);
        assert_eq!(decode_tray_callback(0, lparam(0x0205), true), None);
        // WM_CONTEXTMENU carries the anchor in wparam, as signed 16-bit coordinates.
        let anchor = (0xFFF6usize << 16) | 120; // x = 120, y = -10 (monitor above the primary)
        assert_eq!(
            decode_tray_callback(anchor, lparam(0x007B), true),
            Some(TrayEvent::ContextMenu {
                anchor: Some((120, -10))
            })
        );
        // Legacy shell: raw mouse messages.
        assert_eq!(
            decode_tray_callback(0, 0x0202, false),
            Some(TrayEvent::Activate)
        );
        assert_eq!(
            decode_tray_callback(0, 0x0205, false),
            Some(TrayEvent::ContextMenu { anchor: None })
        );
        assert_eq!(decode_tray_callback(0, 0x007B, false), None);
        // Mouse moves and hovers do nothing.
        assert_eq!(decode_tray_callback(0, lparam(0x0200), true), None);
        assert_eq!(decode_tray_callback(0, lparam(0x0406), true), None);
    }

    #[test]
    fn tray_menu_texts_and_commands_are_fixed() {
        assert_eq!(TRAY_TOOLTIP, "Fovea");
        assert_eq!(MENU_SHOW_LABEL, "显示 Fovea");
        assert_eq!(MENU_EXIT_LABEL, "退出");
        assert_eq!(menu_command(MENU_ID_SHOW), Some(MenuCommand::Show));
        assert_eq!(menu_command(MENU_ID_EXIT), Some(MenuCommand::Exit));
        assert_eq!(menu_command(0), None, "a dismissed menu does nothing");
        assert_eq!(menu_command(99), None);
        assert_eq!(host_window_class("Fovea.0123"), "Fovea.0123.TrayHost");
    }

    #[test]
    fn signals_are_one_shot_and_the_link_consumes_the_exit_request() {
        struct Hidden(bool);
        impl super::MainWindowControl for Hidden {
            fn hide(&self) -> bool {
                true
            }
            fn show(&self) -> bool {
                true
            }
            fn is_hidden(&self) -> bool {
                self.0
            }
        }

        let signals = Arc::new(TraySignals::default());
        assert!(!signals.take_background_tick());
        signals.request_background_tick();
        assert!(signals.take_background_tick());
        assert!(!signals.take_background_tick(), "a tick is consumed once");
        assert!(!signals.app_attached());
        signals.mark_app_attached();
        assert!(signals.app_attached());

        let link = TrayLink::new(Arc::clone(&signals), Box::new(Hidden(false)));
        assert_eq!(link.take_close_intent(), CloseIntent::Close, "no icon yet");
        signals.set_icon_visible(true);
        assert_eq!(link.take_close_intent(), CloseIntent::HideToTray);
        signals.request_exit();
        assert_eq!(link.take_close_intent(), CloseIntent::Exit);
        assert_eq!(
            link.take_close_intent(),
            CloseIntent::HideToTray,
            "the exit request is consumed by the close it answers"
        );

        let hidden = TrayLink::new(Arc::clone(&signals), Box::new(Hidden(true)));
        assert_eq!(hidden.take_close_intent(), CloseIntent::KeepHidden);
    }

    #[test]
    fn tray_icon_is_an_antialiased_accent_disc_with_a_white_ring() {
        for size in [16u32, 20, 24, 32, 48] {
            let pixels = render_tray_icon_bgra(size);
            let side = size as usize;
            assert_eq!(pixels.len(), side * side * 4);
            let at = |x: usize, y: usize| {
                let offset = (y * side + x) * 4;
                (
                    pixels[offset],
                    pixels[offset + 1],
                    pixels[offset + 2],
                    pixels[offset + 3],
                )
            };
            // Corners are fully transparent.
            for (x, y) in [(0, 0), (side - 1, 0), (0, side - 1), (side - 1, side - 1)] {
                assert_eq!(at(x, y).3, 0, "size {size} corner ({x}, {y})");
            }
            // The centre is opaque accent blue (BGRA).
            let centre = at(side / 2, side / 2);
            assert_eq!(centre, (0xFA, 0x90, 0x2E, 0xFF), "size {size} centre");
            // The ring, a quarter of the way out, is opaque white.
            let ring = at(side / 2 + side / 4, side / 2);
            assert_eq!(ring.3, 0xFF, "size {size} ring alpha");
            assert!(
                ring.0 > 0xE0 && ring.1 > 0xE0 && ring.2 > 0xE0,
                "size {size} ring should be white, got {ring:?}"
            );
            // The rim is anti-aliased: some partially transparent pixels exist.
            assert!(
                pixels
                    .as_chunks::<4>()
                    .0
                    .iter()
                    .any(|px| px[3] > 0 && px[3] < 0xFF),
                "size {size} rim should be anti-aliased"
            );
            // Symmetric left to right.
            for y in 0..side {
                for x in 0..side / 2 {
                    assert_eq!(at(x, y).3, at(side - 1 - x, y).3, "size {size} ({x}, {y})");
                }
            }
        }
        assert_eq!(
            render_tray_icon_bgra(0).len(),
            8 * 8 * 4,
            "sizes are clamped"
        );
    }

    #[test]
    fn icon_resource_has_a_double_height_header_bottom_up_rows_and_a_mask() {
        let size = 20u32;
        let pixels = render_tray_icon_bgra(size);
        let bytes = icon_resource_bytes(size, &pixels).expect("valid pixel buffer");
        let side = size as usize;
        let mask_stride = 4; // 20 bits round up to one 32-bit word
        assert_eq!(bytes.len(), 40 + side * side * 4 + mask_stride * side);
        let u32_at = |at: usize| u32::from_le_bytes(bytes[at..at + 4].try_into().unwrap());
        let u16_at = |at: usize| u16::from_le_bytes(bytes[at..at + 2].try_into().unwrap());
        assert_eq!(u32_at(0), 40, "biSize");
        assert_eq!(u32_at(4), 20, "biWidth");
        assert_eq!(u32_at(8), 40, "biHeight covers colour and mask");
        assert_eq!(u16_at(12), 1, "biPlanes");
        assert_eq!(u16_at(14), 32, "biBitCount");
        assert_eq!(u32_at(16), 0, "BI_RGB");
        // First stored colour row is the bottom image row.
        let bottom_row = &pixels[(side - 1) * side * 4..];
        assert_eq!(&bytes[40..40 + side * 4], bottom_row);
        // The mask marks transparent corners and leaves the opaque centre clear.
        let mask = &bytes[40 + side * side * 4..];
        assert_eq!(mask[0] & 0x80, 0x80, "bottom-left corner is transparent");
        let centre_row = &mask[(side / 2) * mask_stride..];
        assert_eq!(centre_row[(side / 2) / 8] & (0x80 >> ((side / 2) % 8)), 0);

        assert!(icon_resource_bytes(size, &pixels[4..]).is_none());
        assert!(icon_resource_bytes(0, &[]).is_none());
    }

    #[cfg(windows)]
    #[test]
    fn shared_icon_is_withdrawn_only_by_its_own_host() {
        use super::{
            SharedIconTarget, publish_shared_icon, shared_icon_target, withdraw_shared_icon,
        };

        // Restored afterwards: the registry is process-wide (notifier workers in tests never
        // deliver to the shell, so they do not read it).
        let previous = shared_icon_target();
        let first = SharedIconTarget {
            hwnd: 0xA0,
            uid: 1,
            hicon: 0xA1,
            callback_message: super::WM_TRAY_CALLBACK,
        };
        let second = SharedIconTarget {
            hwnd: 0xB0,
            ..first
        };
        publish_shared_icon(first);
        assert_eq!(shared_icon_target(), Some(first));
        publish_shared_icon(second);
        withdraw_shared_icon(first);
        assert_eq!(
            shared_icon_target(),
            Some(second),
            "a stale host must not withdraw the current icon"
        );
        withdraw_shared_icon(second);
        assert_eq!(shared_icon_target(), None);
        if let Some(previous) = previous {
            publish_shared_icon(previous);
        }
    }

    #[cfg(windows)]
    #[test]
    fn host_window_receives_wakes_and_activations_without_a_tray_icon() {
        use super::{TrayHost, WM_FOVEA_ACTIVATE, WM_FOVEA_WAKE};

        let key = format!("Fovea.test-{}", uuid::Uuid::new_v4().simple());
        let host = TrayHost::start_without_icon(&key).expect("create hidden tray host window");
        assert!(
            !host.signals().icon_visible(),
            "a host without an icon must not offer hiding to the tray"
        );

        // There is no main window in the test process: activation and wake are no-ops that must
        // not crash, and a wake must never send a background tick without a main window.
        host.signals().mark_app_attached();
        assert!(host.post_for_test(WM_FOVEA_ACTIVATE));
        assert!(host.post_for_test(WM_FOVEA_WAKE));
        host.pump_messages();
        assert_eq!(host.activation_count(), 1);
        assert!(!host.signals().take_background_tick());

        let slot = Arc::new((
            std::sync::Mutex::new(crate::app::WakeScheduleState::default()),
            std::sync::Condvar::new(),
        ));
        host.install_background_waker(&slot);
        let waker = slot
            .0
            .lock()
            .unwrap()
            .waker
            .clone()
            .expect("the host installs its waker");
        waker.wake();
        host.pump_messages();
        assert!(!host.signals().take_background_tick());
        drop(host);
        // Once the host is gone its waker fails harmlessly.
        waker.wake();
    }
}
